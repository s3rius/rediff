use std::{
    collections::{HashMap, HashSet},
    path::Path,
};

use diffy::{
    Line,
    patch_set::{FileOperation, ParseOptions, PatchKind, PatchSet},
};
use topological_sort::TopologicalSort;

use crate::{
    LSPClient,
    llm::GroupResponse,
    observer::{self, SplitEvent, SplitObserver},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct HunkId(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineRange {
    pub start: usize,
    pub len: usize,
}

impl LineRange {
    fn contains(&self, line: usize) -> bool {
        if self.len == 0 {
            line == self.start
        } else {
            line >= self.start && line < self.start + self.len
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    Created,
    Deleted,
    Modified,
    Renamed,
    Copied,
    Binary,
}

#[derive(Debug, Clone)]
pub struct FileChange {
    pub old_path: Option<String>,
    pub new_path: Option<String>,
    pub kind: FileKind,
    pub header: String,
    pub section: String,
    pub hunks: Vec<HunkId>,
}

#[derive(Debug, Clone)]
pub struct Hunk {
    pub id: HunkId,
    pub file: usize,
    pub old_range: LineRange,
    pub new_range: LineRange,
    pub func_context: Option<String>,
    pub symbols: Vec<String>,
    pub depends_on: Vec<HunkId>,
    pub raw: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Chunk {
    Group {
        title: String,
        hunks: Vec<HunkId>,
        test_hunks: Vec<HunkId>,
    },
    Mechanical {
        files: Vec<usize>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GroupingIssue {
    #[error("hunk #{0} does not exist; remove it")]
    UnknownHunk(u32),
    #[error("hunk #{0} appears in more than one chunk; keep it in exactly one")]
    DuplicateHunk(u32),
    #[error("hunk #{0} is missing; place it in a chunk")]
    MissingHunk(u32),
    #[error("patch {0} is empty; drop it or add hunks")]
    EmptyPatch(usize),
    #[error(
        "hunk {dependent} depends on hunk {dependency}: the chunk containing {dependency} must come before the chunk containing {dependent}"
    )]
    OrderViolation {
        dependency: HunkId,
        dependent: HunkId,
    },
}

impl std::fmt::Display for HunkId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "#{}", self.0)
    }
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum RearrangeError {
    #[error("cannot parse diff: {0}")]
    Parse(String),
}

struct Assembled {
    chunks: Vec<Chunk>,
    issues: Vec<GroupingIssue>,
    chunk_of: HashMap<HunkId, usize>,
}

pub struct DiffArranger {
    pub files: Vec<FileChange>,
    pub hunks: Vec<Hunk>,
}

impl DiffArranger {
    pub fn parse(diff: &str) -> Result<Self, RearrangeError> {
        // The only hand-written part: slice each `diff --git` section's
        // header (extended headers, modes, hashes). diffy discards
        // those, and render() needs them verbatim. Everything else —
        // file operations, hunks, ranges, lines — comes from
        // `PatchSet` below.
        let mut sections: Vec<(String, String)> = Vec::new();
        let mut in_hunks = false;
        for line in diff.split_inclusive('\n') {
            if line.starts_with("diff --git ") {
                sections.push((String::new(), String::new()));
                in_hunks = false;
            }
            match sections.last_mut() {
                Some((header, section)) => {
                    section.push_str(line);
                    if line.starts_with("@@ ") {
                        in_hunks = true;
                    } else if !in_hunks {
                        header.push_str(line);
                    }
                }
                None if !line.trim().is_empty() => {
                    return Err(RearrangeError::Parse(
                        "content before the first `diff --git` line".into(),
                    ));
                }
                None => {}
            }
        }

        let mut files: Vec<FileChange> = Vec::new();
        let mut hunks: Vec<Hunk> = Vec::new();
        let mut next_id = 0u32;
        let mut patches = PatchSet::parse(diff, ParseOptions::gitdiff());
        for (index, (header, section)) in sections.into_iter().enumerate() {
            let Some(result) = patches.next() else {
                return Err(RearrangeError::Parse(format!(
                    "section {index}: no patch found"
                )));
            };
            let file_patch =
                result.map_err(|e| RearrangeError::Parse(format!("section {index}: {e}")))?;
            let (old_path, new_path, kind) = match file_patch.operation() {
                FileOperation::Create(new) => {
                    (None, Some(strip_git_prefix(new)), FileKind::Created)
                }
                FileOperation::Delete(old) => {
                    (Some(strip_git_prefix(old)), None, FileKind::Deleted)
                }
                FileOperation::Modify { original, modified } => (
                    Some(strip_git_prefix(original)),
                    Some(strip_git_prefix(modified)),
                    FileKind::Modified,
                ),
                FileOperation::Rename { from, to } => (
                    Some(from.to_string()),
                    Some(to.to_string()),
                    FileKind::Renamed,
                ),
                FileOperation::Copy { from, to } => (
                    Some(from.to_string()),
                    Some(to.to_string()),
                    FileKind::Copied,
                ),
            };
            let binary = file_patch.patch().is_binary();

            let mut file_hunks = Vec::new();
            if let PatchKind::Text(text_patch) = file_patch.patch() {
                for hunk in text_patch.hunks() {
                    let id = HunkId(next_id);
                    next_id += 1;
                    file_hunks.push(id);
                    // Regenerate the hunk text from diffy's parsed
                    // ranges and lines, mirroring diffy's formatter:
                    // blank context lines carry no prefix, and a line
                    // without a trailing newline is followed by the
                    // `\\ No newline at end of file` marker.
                    let mut raw = format!("@@ -{} +{} @@", hunk.old_range(), hunk.new_range());
                    if let Some(ctx) = hunk.function_context() {
                        raw.push_str(&format!(" {ctx}"));
                    }
                    raw.push('\n');
                    for line in hunk.lines() {
                        let (sign, text) = match line {
                            Line::Context(text) => (' ', text),
                            Line::Delete(text) => ('-', text),
                            Line::Insert(text) => ('+', text),
                        };
                        if !(sign == ' ' && *text == "\n") {
                            raw.push(sign);
                        }
                        raw.push_str(text);
                        if !text.ends_with('\n') {
                            raw.push_str("\n\\ No newline at end of file\n");
                        }
                    }
                    hunks.push(Hunk {
                        id,
                        file: index,
                        old_range: LineRange {
                            start: hunk.old_range().start(),
                            len: hunk.old_range().len(),
                        },
                        new_range: LineRange {
                            start: hunk.new_range().start(),
                            len: hunk.new_range().len(),
                        },
                        func_context: hunk.function_context().map(ToString::to_string),
                        symbols: Vec::new(),
                        depends_on: Vec::new(),
                        raw,
                    });
                }
            }
            files.push(FileChange {
                old_path,
                new_path,
                kind: if binary { FileKind::Binary } else { kind },
                header,
                section,
                hunks: file_hunks,
            });
        }
        if patches.next().is_some() {
            return Err(RearrangeError::Parse("more patches than sections".into()));
        }
        Ok(Self { files, hunks })
    }

    pub async fn enrich(&mut self, lsp: &mut LSPClient, observer: Option<&dyn SplitObserver>) {
        // Files worth querying: they have a new path (not deleted)
        // and at least one hunk. Everything else never reaches the LSP.
        let worklist: Vec<(usize, String)> = self
            .files
            .iter()
            .enumerate()
            .filter(|(_, file)| !file.hunks.is_empty())
            .filter_map(|(index, file)| file.new_path.clone().map(|path| (index, path)))
            .collect();
        // (dependent, dependency) edges, applied after all queries.
        let mut edges: Vec<(HunkId, HunkId)> = Vec::new();
        for (done, (file_index, new_path)) in worklist.iter().enumerate() {
            edges.extend(self.enrich_file(lsp, *file_index, new_path).await);
            observer::report(
                observer,
                &SplitEvent::GettingLSPReferences {
                    current: new_path.clone(),
                    processed: done + 1,
                    total: worklist.len(),
                },
            );
        }
        for hunk in &mut self.hunks {
            let mut deps: Vec<HunkId> = edges
                .iter()
                .filter(|(dependent, _)| *dependent == hunk.id)
                .map(|(_, dependency)| *dependency)
                .collect::<HashSet<_>>()
                .into_iter()
                .collect();
            deps.sort_unstable();
            hunk.depends_on = deps;
        }
    }

    /// Enrich one file's hunks with symbols and dependency edges.
    /// Returns the (dependent, dependency) edges found in this file.
    async fn enrich_file(
        &mut self,
        lsp: &mut LSPClient,
        file_index: usize,
        new_path: &str,
    ) -> Vec<(HunkId, HunkId)> {
        let mut edges: Vec<(HunkId, HunkId)> = Vec::new();
        let definitions = match lsp.definitions_in_file(Path::new(new_path)).await {
            Ok(defs) => defs,
            Err(err) => {
                tracing::warn!("enrichment skipped for {new_path}: {err}");
                return edges;
            }
        };
        // (name -> 1-based definition lines) for this file.
        let mut by_name: HashMap<String, Vec<usize>> = HashMap::new();
        for def in &definitions {
            let Some(name) = &def.name else { continue };
            by_name
                .entry(name.clone())
                .or_default()
                .push(def.range.start.line as usize + 1);
        }
        if by_name.is_empty() {
            return edges;
        }
        for hunk in self.hunks.iter_mut().filter(|h| h.file == file_index) {
            for (name, lines) in &by_name {
                if lines.iter().any(|&line| hunk.new_range.contains(line)) {
                    hunk.symbols.push(name.clone());
                }
            }
        }
        // Resolve references for each distinct definition: hunks
        // containing a reference depend on the defining hunk.
        let mut seen_defs: HashSet<(String, u32, u32)> = HashSet::new();
        for def in &definitions {
            let Some(name) = &def.name else { continue };
            if !seen_defs.insert((
                name.clone(),
                def.range.start.line,
                def.range.start.character,
            )) {
                continue;
            }
            let def_line = def.range.start.line as usize + 1;
            let Some(defining) = self
                .hunks
                .iter()
                .find(|h| h.file == file_index && h.new_range.contains(def_line))
                .map(|h| h.id)
            else {
                continue;
            };
            let references = match lsp
                .find_references(Path::new(new_path), def.range.start)
                .await
            {
                Ok(refs) => refs,
                Err(err) => {
                    tracing::warn!("references for {name} in {new_path} unavailable: {err}");
                    continue;
                }
            };
            for reference in references {
                let Some(rel) = lsp.relative_path(&reference.uri) else {
                    continue;
                };
                let Some(ref_file) = self
                    .files
                    .iter()
                    .position(|f| f.new_path.as_deref() == Some(rel.to_string_lossy().as_ref()))
                else {
                    continue;
                };
                let ref_line = reference.range.start.line as usize + 1;
                for hunk in self
                    .hunks
                    .iter()
                    .filter(|h| h.file == ref_file && h.new_range.contains(ref_line))
                {
                    if hunk.id != defining {
                        edges.push((hunk.id, defining));
                    }
                }
            }
        }
        edges
    }

    pub fn summary(&self) -> String {
        let mut parent: Vec<usize> = (0..self.hunks.len()).collect();

        // Link hunks that share a symbol or touch the same function
        // in the same file. Without LSP enrichment only the second
        // link can fire — that is the documented fallback, not an
        // error.
        for (i, a) in self.hunks.iter().enumerate() {
            for (j, b) in self.hunks.iter().enumerate().skip(i + 1) {
                let linked = a.file == b.file
                    && (a.symbols.iter().any(|s| b.symbols.contains(s))
                        || matches!(
                            (&a.func_context, &b.func_context),
                            (Some(x), Some(y)) if x == y
                        ));
                if linked {
                    let (ra, rb) = (
                        find_cluster_root(&mut parent, i),
                        find_cluster_root(&mut parent, j),
                    );
                    if ra != rb {
                        parent[rb] = ra;
                    }
                }
            }
        }
        let mut clusters: Vec<Vec<HunkId>> = Vec::new();
        let mut by_root: HashMap<usize, usize> = HashMap::new();
        for (i, hunk) in self.hunks.iter().enumerate() {
            let root = find_cluster_root(&mut parent, i);
            let slot = *by_root.entry(root).or_insert_with(|| {
                clusters.push(Vec::new());
                clusters.len() - 1
            });
            clusters[slot].push(hunk.id);
        }
        // Present clusters and their hunks in dependency order —
        // foundations first — so the model sees what builds on what
        // before it has to decide the grouping.
        let edges: Vec<(usize, usize)> = self
            .hunks
            .iter()
            .flat_map(|h| {
                h.depends_on
                    .iter()
                    .map(move |dep| (dep.0 as usize, h.id.0 as usize))
            })
            .collect();
        let order = topological_order(self.hunks.len(), &edges);
        let mut rank = vec![0usize; self.hunks.len()];
        for (pos, &idx) in order.iter().enumerate() {
            rank[idx] = pos;
        }
        for cluster in &mut clusters {
            cluster.sort_by_key(|id| rank[id.0 as usize]);
        }
        clusters.sort_by_key(|c| c.first().map_or(usize::MAX, |id| rank[id.0 as usize]));

        // Mechanical files have no hunks to group; they are listed,
        // not clustered.
        let mechanical = self.mechanical_files();

        let mut out = String::new();
        out.push_str(&format!(
            "{} files, {} code hunks in {} cluster(s), {} mechanical file(s) set aside. \
             Clusters and hunks are listed in dependency order, foundations first.\n",
            self.files.len(),
            self.hunks.len(),
            clusters.len(),
            mechanical.len()
        ));
        for (n, cluster) in clusters.iter().enumerate() {
            out.push_str(&format!("\nCandidate {n}:\n"));
            for &id in cluster {
                let hunk = &self.hunks[id.0 as usize];
                let file = &self.files[hunk.file];
                let path = file.new_path.as_deref().unwrap_or("<deleted>");
                out.push_str(&format!(
                    "  #{} {path}:{}-{}",
                    id.0,
                    hunk.new_range.start,
                    hunk.new_range.start + hunk.new_range.len.saturating_sub(1)
                ));
                if let Some(ctx) = &hunk.func_context {
                    out.push_str(&format!(" {ctx}"));
                }
                if !hunk.symbols.is_empty() {
                    out.push_str(&format!(" [symbols: {}]", hunk.symbols.join(", ")));
                }
                out.push('\n');
            }
        }
        if !mechanical.is_empty() {
            out.push_str("\nMechanical (already grouped, do not assign):\n");
            for &index in &mechanical {
                let file = &self.files[index];
                let path = file
                    .new_path
                    .as_deref()
                    .or(file.old_path.as_deref())
                    .unwrap_or("?");
                out.push_str(&format!("  {path} ({:?})\n", file.kind));
            }
        }
        out
    }

    /// Check a proposed grouping without changing it.
    ///
    /// This is the retry-loop entry point: on `Err`, every detected
    /// problem is returned so the caller can feed them back to the
    /// model for a revision. On `Ok`, the grouping is returned
    /// exactly as proposed (plus the mechanical chunk). Never use
    /// this to force an invalid grouping through — that is what
    /// [`repair`](Self::repair) is for.
    pub fn validate(&self, response: &GroupResponse) -> Result<Vec<Chunk>, Vec<GroupingIssue>> {
        let assembled = self.assemble(response.patches.clone());
        if !assembled.issues.is_empty() {
            return Err(assembled.issues);
        }
        let mut order_issues = Vec::new();
        for hunk in &self.hunks {
            for dep in &hunk.depends_on {
                if let (Some(&dep_chunk), Some(&chunk)) = (
                    assembled.chunk_of.get(dep),
                    assembled.chunk_of.get(&hunk.id),
                ) && dep_chunk > chunk
                {
                    order_issues.push(GroupingIssue::OrderViolation {
                        dependency: *dep,
                        dependent: hunk.id,
                    });
                }
            }
        }
        if !order_issues.is_empty() {
            return Err(order_issues);
        }
        let mut chunks = assembled.chunks;
        let mechanical = self.mechanical_files();
        if !mechanical.is_empty() {
            chunks.push(Chunk::Mechanical { files: mechanical });
        }
        Ok(chunks)
    }

    /// Last resort after [`validate`](Self::validate) has failed
    /// repeatedly: never fails, mechanically forces a complete
    /// stack out of a bad grouping — unknown and duplicate ids are
    /// dropped (first occurrence wins), empty patches are dropped,
    /// missing hunks become singleton "Unassigned changes" chunks,
    /// and chunk order is fixed so dependencies come first. The
    /// output always contains every hunk exactly once, but it may
    /// not reflect the model's intent, so callers should only reach
    /// for this once revisions are exhausted.
    pub fn repair(&self, response: GroupResponse) -> Vec<Chunk> {
        let assembled = self.assemble(response.patches);
        let mut edges: Vec<(usize, usize)> = Vec::new();
        for (i, chunk) in assembled.chunks.iter().enumerate() {
            let Chunk::Group { hunks, .. } = chunk else {
                continue;
            };
            for &id in hunks {
                for dep in &self.hunks[id.0 as usize].depends_on {
                    if let Some(&dep_chunk) = assembled.chunk_of.get(dep)
                        && dep_chunk != i
                    {
                        edges.push((dep_chunk, i));
                    }
                }
            }
        }
        let mut ordered: Vec<Chunk> = topological_order(assembled.chunks.len(), &edges)
            .into_iter()
            .map(|i| assembled.chunks[i].clone())
            .collect();
        let mechanical = self.mechanical_files();
        if !mechanical.is_empty() {
            ordered.push(Chunk::Mechanical { files: mechanical });
        }
        ordered
    }

    /// Turn proposed patches into chunks, recording coverage issues
    /// instead of failing on the first one. Unknown and duplicate ids
    /// are dropped (first occurrence wins); unplaced hunks are both
    /// reported as missing and appended as singleton chunks — callers
    /// decide what to do with either half: [`validate`](Self::validate)
    /// rejects whenever `issues` is non-empty (so singletons never
    /// leak through), [`repair`](Self::repair) ignores them and keeps
    /// the singletons.
    fn assemble(&self, patches: Vec<crate::llm::GroupedPatch>) -> Assembled {
        let mut seen: HashSet<HunkId> = HashSet::new();
        let mut issues: Vec<GroupingIssue> = Vec::new();
        let mut chunks: Vec<Chunk> = Vec::new();
        for (patch_index, patch) in patches.into_iter().enumerate() {
            if patch.hunks.is_empty() {
                issues.push(GroupingIssue::EmptyPatch(patch_index));
                continue;
            }
            let mut members: Vec<HunkId> = Vec::with_capacity(patch.hunks.len());
            for raw_id in patch.hunks {
                let id = HunkId(raw_id);
                if id.0 as usize >= self.hunks.len() || self.hunks[id.0 as usize].id != id {
                    issues.push(GroupingIssue::UnknownHunk(raw_id));
                    continue;
                }
                if !seen.insert(id) {
                    issues.push(GroupingIssue::DuplicateHunk(raw_id));
                    continue;
                }
                members.push(id);
            }
            if members.is_empty() {
                continue;
            }
            let mut test_hunks: Vec<HunkId> = Vec::new();
            for raw_id in patch.test_hunks {
                let id = HunkId(raw_id);
                if members.contains(&id) && !test_hunks.contains(&id) {
                    test_hunks.push(id);
                }
            }
            chunks.push(Chunk::Group {
                title: patch.title,
                hunks: members,
                test_hunks,
            });
        }
        for hunk in &self.hunks {
            if !seen.contains(&hunk.id) {
                issues.push(GroupingIssue::MissingHunk(hunk.id.0));
                chunks.push(Chunk::Group {
                    title: "Unassigned changes".to_string(),
                    hunks: vec![hunk.id],
                    test_hunks: Vec::new(),
                });
            }
        }
        let mut chunk_of: HashMap<HunkId, usize> = HashMap::new();
        for (i, chunk) in chunks.iter().enumerate() {
            if let Chunk::Group { hunks, .. } = chunk {
                for &id in hunks {
                    chunk_of.insert(id, i);
                }
            }
        }
        Assembled {
            chunks,
            issues,
            chunk_of,
        }
    }

    /// Indices of files with no code hunks (binary, rename-only,
    /// empty) — the mechanical files grouped into one chunk.
    fn mechanical_files(&self) -> Vec<usize> {
        (0..self.files.len())
            .filter(|&i| self.files[i].hunks.is_empty())
            .collect()
    }

    /// The stack for a diff with no code hunks at all: a single
    /// mechanical chunk, or empty when there are no files either.
    pub(crate) fn mechanical_stack(&self) -> Vec<Chunk> {
        let mechanical = self.mechanical_files();
        if mechanical.is_empty() {
            Vec::new()
        } else {
            vec![Chunk::Mechanical { files: mechanical }]
        }
    }

    pub fn render(&self, stack: &[Chunk]) -> Vec<String> {
        stack
            .iter()
            .map(|chunk| match chunk {
                Chunk::Group { hunks, .. } => {
                    let mut out = String::new();
                    for file in &self.files {
                        let selected: Vec<&Hunk> = self
                            .hunks
                            .iter()
                            .filter(|h| file.hunks.contains(&h.id) && hunks.contains(&h.id))
                            .collect();
                        if selected.is_empty() {
                            continue;
                        }
                        out.push_str(&file.header);
                        if !file.header.ends_with('\n') {
                            out.push('\n');
                        }
                        for hunk in selected {
                            out.push_str(&hunk.raw);
                            if !hunk.raw.ends_with('\n') {
                                out.push('\n');
                            }
                        }
                    }
                    out
                }
                Chunk::Mechanical { files } => {
                    let mut out = String::new();
                    for &index in files {
                        out.push_str(&self.files[index].section);
                        if !self.files[index].section.ends_with('\n') {
                            out.push('\n');
                        }
                    }
                    out
                }
            })
            .collect()
    }
}

fn topological_order(count: usize, edges: &[(usize, usize)]) -> Vec<usize> {
    let mut ts = TopologicalSort::<usize>::new();
    for i in 0..count {
        ts.insert(i);
    }
    for &(prec, succ) in edges {
        if prec != succ {
            ts.add_dependency(prec, succ);
        }
    }
    let mut ordered: Vec<usize> = Vec::with_capacity(count);
    while ordered.len() < count {
        // Peek (don't pop) so only the emitted item unblocks its
        // successors; picking the smallest ready index keeps the
        // order stable.
        let ready: Vec<usize> = ts.peek_batch().copied().collect();
        if ready.is_empty() {
            tracing::warn!("dependency cycle; keeping remaining items in original order");
            let done: HashSet<usize> = ordered.iter().copied().collect();
            ordered.extend((0..count).filter(|i| !done.contains(i)));
            break;
        }
        let next = *ready.iter().min().expect("ready non-empty");
        ts.remove(&next);
        ordered.push(next);
    }
    ordered
}

const fn find_cluster_root(parent: &mut [usize], mut x: usize) -> usize {
    while parent[x] != x {
        parent[x] = parent[parent[x]];
        x = parent[x];
    }
    x
}

fn strip_git_prefix(path: &str) -> String {
    path.strip_prefix("a/")
        .or_else(|| path.strip_prefix("b/"))
        .unwrap_or(path)
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::GroupedPatch;

    fn parse_fixture(name: &str) -> DiffArranger {
        let path = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
        DiffArranger::parse(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    fn group(hunks: Vec<u32>, title: &str) -> GroupedPatch {
        GroupedPatch {
            hunks,
            test_hunks: vec![],
            title: title.to_string(),
        }
    }

    fn combined() -> String {
        std::fs::read_to_string(format!(
            "{}/tests/fixtures/combined.diff",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap()
    }

    #[test]
    fn parses_files_hunks_and_mechanical() {
        let arranger = parse_fixture("combined.diff");
        assert_eq!(arranger.files.len(), 5);
        assert_eq!(arranger.hunks.len(), 3);
        // Binary and empty-new-file sections have no hunks.
        assert_eq!(arranger.files[3].kind, FileKind::Binary);
        assert!(arranger.files[3].hunks.is_empty());
        assert!(arranger.files[4].hunks.is_empty());
        assert_eq!(arranger.files[1].new_path, None);
        assert_eq!(arranger.files[1].old_path.as_deref(), Some("gone.txt"));
    }

    #[test]
    fn rename_keeps_both_paths_unprefixed() {
        let arranger = parse_fixture("rename.diff");
        assert_eq!(arranger.files[0].kind, FileKind::Renamed);
        assert_eq!(arranger.files[0].old_path.as_deref(), Some("old.txt"));
        assert_eq!(arranger.files[0].new_path.as_deref(), Some("new.txt"));
    }

    #[test]
    fn identity_grouping_renders_the_input_back() {
        let raw = combined();
        let arranger = DiffArranger::parse(&raw).unwrap();
        // One chunk per file, mechanical files collected last.
        let response = GroupResponse {
            patches: arranger
                .files
                .iter()
                .filter(|f| !f.hunks.is_empty())
                .map(|f| {
                    group(
                        f.hunks.iter().map(|id| id.0).collect(),
                        &f.new_path.clone().or_else(|| f.old_path.clone()).unwrap(),
                    )
                })
                .collect(),
        };
        let stack = arranger.validate(&response).unwrap();
        assert_eq!(arranger.render(&stack).join(""), raw);
    }

    #[test]
    fn validate_reports_all_coverage_issues_at_once() {
        let arranger = DiffArranger::parse(&combined()).unwrap();
        let issues = arranger
            .validate(&GroupResponse {
                patches: vec![group(vec![0, 99], "x")],
            })
            .unwrap_err();
        assert!(issues.contains(&GroupingIssue::UnknownHunk(99)));
        assert!(issues.contains(&GroupingIssue::MissingHunk(1)));
        assert!(issues.contains(&GroupingIssue::MissingHunk(2)));

        let issues = arranger
            .validate(&GroupResponse {
                patches: vec![group(vec![0, 0], "x"), group(vec![1, 2], "y")],
            })
            .unwrap_err();
        assert_eq!(issues, vec![GroupingIssue::DuplicateHunk(0)]);
    }

    #[test]
    fn validate_keeps_a_large_coherent_chunk_together() {
        // Chunk size is the model's call: a 12-hunk chunk the model
        // judged coherent stays one chunk, not split by file.
        let mut raw = String::from("diff --git a/f.rs b/f.rs\n--- a/f.rs\n+++ b/f.rs\n");
        for i in 0..12 {
            raw.push_str(&format!("@@ -{i},1 +{i},1 @@\n-a{i}\n+b{i}\n"));
        }
        let arranger = DiffArranger::parse(&raw).unwrap();
        let stack = arranger
            .validate(&GroupResponse {
                patches: vec![group((0..12).collect(), "big")],
            })
            .unwrap();
        assert_eq!(stack.len(), 1);
        assert!(matches!(&stack[0], Chunk::Group { hunks, .. } if hunks.len() == 12));
    }

    #[test]
    fn validate_flags_chunks_that_precede_their_dependency() {
        let mut arranger = DiffArranger::parse(&combined()).unwrap();
        // Hunk 2 depends on hunk 0.
        arranger.hunks[2].depends_on = vec![HunkId(0)];
        let issues = arranger
            .validate(&GroupResponse {
                patches: vec![group(vec![2], "later"), group(vec![0, 1], "first")],
            })
            .unwrap_err();
        assert_eq!(
            issues,
            vec![GroupingIssue::OrderViolation {
                dependency: HunkId(0),
                dependent: HunkId(2),
            }]
        );
        // The same grouping, dependency first, validates.
        arranger
            .validate(&GroupResponse {
                patches: vec![group(vec![0, 1], "first"), group(vec![2], "later")],
            })
            .unwrap();
    }

    #[test]
    fn summary_lists_dependencies_before_dependents() {
        let mut arranger = DiffArranger::parse(&combined()).unwrap();
        arranger.hunks[2].depends_on = vec![HunkId(0)];
        let text = arranger.summary();
        assert!(text.find("#0 ").unwrap() < text.find("#2 ").unwrap());
    }

    #[test]
    fn repair_covers_every_hunk_and_orders_dependencies_first() {
        let mut arranger = DiffArranger::parse(&combined()).unwrap();
        arranger.hunks[2].depends_on = vec![HunkId(0)];
        // Missing hunk 1, and dependent chunk listed first.
        let stack = arranger.repair(GroupResponse {
            patches: vec![group(vec![2], "later"), group(vec![0], "first")],
        });
        let mut seen: Vec<u32> = stack
            .iter()
            .flat_map(|chunk| match chunk {
                Chunk::Group { hunks, .. } => hunks.iter().map(|id| id.0).collect(),
                Chunk::Mechanical { .. } => vec![],
            })
            .collect();
        seen.sort_unstable();
        assert_eq!(seen, vec![0, 1, 2]);
        // The chunk with hunk 0 precedes the chunk with hunk 2.
        let position = |id: u32| {
            stack
                .iter()
                .position(|chunk| matches!(chunk, Chunk::Group { hunks, .. } if hunks.contains(&HunkId(id))))
                .unwrap()
        };
        assert!(position(0) < position(2));
    }

    #[test]
    fn topological_order_is_dependency_first_and_tie_stable() {
        assert_eq!(topological_order(3, &[(2, 0)]), vec![1, 2, 0]);
        assert_eq!(topological_order(4, &[]), vec![0, 1, 2, 3]);
        // A cycle falls back to original order rather than dropping items.
        assert_eq!(topological_order(2, &[(0, 1), (1, 0)]), vec![0, 1]);
    }

    #[test]
    fn summary_excludes_mechanical_files() {
        let arranger = parse_fixture("combined.diff");
        let text = arranger.summary();
        assert!(text.contains("#0 f.txt"));
        assert!(text.contains("synth-bin.dat"));
        assert!(text.contains("Mechanical"));
    }

    #[test]
    fn mechanical_stack_renders_a_mechanical_only_diff_back() {
        let raw = std::fs::read_to_string(format!(
            "{}/tests/fixtures/binary-new.diff",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap();
        let arranger = parse_fixture("binary-new.diff");
        assert!(arranger.hunks.is_empty());
        assert_eq!(arranger.render(&arranger.mechanical_stack()).join(""), raw);
    }

    struct RecordingObserver {
        events: std::sync::Mutex<Vec<SplitEvent>>,
    }

    impl SplitObserver for RecordingObserver {
        fn on_event(&self, event: &SplitEvent) {
            self.events.lock().unwrap().push(event.clone());
        }
    }

    #[tokio::test]
    async fn enrich_reports_lsp_progress_once_per_queried_file() {
        let mut arranger = parse_fixture("combined.diff");
        // No servers configured: every query answers empty, but the
        // worklist (files with a new path and hunks) is still walked.
        let mut lsp = LSPClient::new(HashMap::new(), Path::new("/tmp"));
        let observer = RecordingObserver {
            events: std::sync::Mutex::new(Vec::new()),
        };
        arranger.enrich(&mut lsp, Some(&observer)).await;
        assert_eq!(
            *observer.events.lock().unwrap(),
            vec![
                SplitEvent::GettingLSPReferences {
                    current: "f.txt".to_string(),
                    processed: 1,
                    total: 2,
                },
                SplitEvent::GettingLSPReferences {
                    current: "synth-new.txt".to_string(),
                    processed: 2,
                    total: 2,
                },
            ]
        );
    }
}
