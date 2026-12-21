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

/// How a hunk touches a symbol, as shown to the model in
/// [`DiffArranger::summary`]: `+` added, `-` deleted, `~` modified
/// but still present.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SymbolChange {
    Added,
    Deleted,
    Modified,
}

impl SymbolChange {
    pub fn marker(self) -> &'static str {
        match self {
            SymbolChange::Added => "+",
            SymbolChange::Deleted => "-",
            SymbolChange::Modified => "~",
        }
    }
}

/// A symbol a hunk touches, with what the hunk does to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TouchedSymbol {
    pub name: String,
    pub change: SymbolChange,
}

impl TouchedSymbol {
    pub fn new(name: impl Into<String>, change: SymbolChange) -> Self {
        Self {
            name: name.into(),
            change,
        }
    }

    /// `+name`, `-name`, or `~name` — the summary's symbol spelling.
    pub fn render(&self) -> String {
        format!("{}{}", self.change.marker(), self.name)
    }
}

#[derive(Debug, Clone)]
pub struct Hunk {
    pub id: HunkId,
    pub file: usize,
    pub old_range: LineRange,
    pub new_range: LineRange,
    pub func_context: Option<String>,
    pub symbols: Vec<TouchedSymbol>,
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

        // Blank input reaches here only when there is no `diff --git`
        // section at all (non-blank preambles errored out above): an
        // empty diff is a valid, empty arranger, not a parse error.
        if sections.is_empty() {
            return Ok(Self {
                files: Vec::new(),
                hunks: Vec::new(),
            });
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
                    // diffy's `function_context` keeps the header line's
                    // trailing newline; strip it so `raw` (which adds its
                    // own) and `func_context` stay single-line.
                    let func_context = hunk
                        .function_context()
                        .map(|ctx| ctx.trim_end_matches('\n').to_string());
                    let mut raw = format!("@@ -{} +{} @@", hunk.old_range(), hunk.new_range());
                    if let Some(ctx) = &func_context {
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
                        func_context,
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

    /// Enrich hunks with LSP symbols and dependency edges. `old_contents`
    /// maps each old-side path to the file's pre-change text (the
    /// caller fetches it from the old ref); symbols defined there but
    /// gone from the new file are reported as deleted. Files whose old
    /// text is absent (created files, or a fetch that failed) simply
    /// contribute no deleted symbols.
    pub async fn enrich(
        &mut self,
        lsp: &mut LSPClient,
        observer: Option<&dyn SplitObserver>,
        old_contents: &HashMap<String, String>,
    ) {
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
            edges.extend(
                self.enrich_file(lsp, *file_index, new_path, old_contents)
                    .await,
            );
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
        old_contents: &HashMap<String, String>,
    ) -> Vec<(HunkId, HunkId)> {
        let mut edges: Vec<(HunkId, HunkId)> = Vec::new();
        let definitions = match lsp.definitions_in_file(Path::new(new_path)).await {
            Ok(defs) => defs,
            Err(err) => {
                tracing::warn!("enrichment skipped for {new_path}: {err}");
                return edges;
            }
        };
        if definitions.iter().all(|def| def.name.is_none()) {
            return edges;
        }
        let new_names: HashSet<&str> = definitions
            .iter()
            .filter_map(|def| def.name.as_deref())
            .collect();
        // Classify each new-side definition against each hunk of this
        // file from the hunk's own `+`/`-`/context lines: an inserted
        // definition line is an addition, a change inside a surviving
        // definition's span is a modification.
        for hunk in self.hunks.iter_mut().filter(|h| h.file == file_index) {
            let scan = scan_hunk_lines(hunk);
            for def in &definitions {
                let Some(name) = &def.name else { continue };
                if let Some(change) = classify_new_symbol(hunk, &scan, def)
                    && !hunk.symbols.iter().any(|symbol| symbol.name == *name)
                {
                    hunk.symbols.push(TouchedSymbol::new(name.clone(), change));
                }
            }
            hunk.symbols.sort_by(|a, b| a.name.cmp(&b.name));
        }
        // Deleted symbols: defined in the old text, absent from the
        // new file, and their old span is touched by this hunk.
        if let Some(old_path) = self.files[file_index].old_path.clone()
            && let Some(old_text) = old_contents.get(&old_path)
        {
            match lsp
                .definitions_in_content(Path::new(&old_path), old_text)
                .await
            {
                Ok(old_definitions) => {
                    for hunk in self.hunks.iter_mut().filter(|h| h.file == file_index) {
                        let scan = scan_hunk_lines(hunk);
                        for def in &old_definitions {
                            let Some(name) = &def.name else { continue };
                            if new_names.contains(name.as_str())
                                || hunk.symbols.iter().any(|s| s.name == *name)
                                || !touches_old_span(&scan, def)
                            {
                                continue;
                            }
                            hunk.symbols
                                .push(TouchedSymbol::new(name.clone(), SymbolChange::Deleted));
                        }
                        hunk.symbols.sort_by(|a, b| a.name.cmp(&b.name));
                    }
                }
                Err(err) => {
                    tracing::warn!("old-side definitions for {old_path} unavailable: {err}")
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
                    && (a
                        .symbols
                        .iter()
                        .any(|s| b.symbols.iter().any(|t| t.name == s.name))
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
                // Show the side that has lines: a deleted file has no
                // new path and a zero-length new range (`<deleted>:0-0`
                // told the model nothing), and a pure deletion in a
                // modified file likewise has no new lines. Prefer the
                // new side when it has content, else the old.
                let (path, range) = if hunk.new_range.len > 0 {
                    (file.new_path.as_deref().unwrap_or("?"), hunk.new_range)
                } else if hunk.old_range.len > 0 {
                    (file.old_path.as_deref().unwrap_or("?"), hunk.old_range)
                } else if file.new_path.is_some() {
                    (file.new_path.as_deref().unwrap_or("?"), hunk.new_range)
                } else {
                    (file.old_path.as_deref().unwrap_or("?"), hunk.old_range)
                };
                out.push_str(&format!("  #{} {path}:{}", id.0, format_range(range)));
                if let Some(ctx) = &hunk.func_context {
                    out.push_str(&format!(" {ctx}"));
                }
                if !hunk.symbols.is_empty() {
                    let rendered: Vec<String> = hunk
                        .symbols
                        .iter()
                        .map(|symbol| {
                            // A symbol on a created/deleted file is
                            // added/deleted by definition, whatever
                            // classification it was stored with.
                            match file.kind {
                                FileKind::Created => {
                                    format!("+{}", symbol.name)
                                }
                                FileKind::Deleted => {
                                    format!("-{}", symbol.name)
                                }
                                _ => symbol.render(),
                            }
                        })
                        .collect();
                    out.push_str(&format!(" [symbols: {}]", rendered.join(", ")));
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

    /// Render `stack` with the metadata the UI needs to drive the
    /// review: each chunk's title, its rendered diff, and the hunk ids
    /// it carries (and which of those are test hunks). Mechanical
    /// chunks carry no hunks and take the "Non-code changes" title.
    pub fn structured(&self, stack: &[Chunk]) -> Vec<crate::splitter::SplitChunk> {
        self.render(stack)
            .into_iter()
            .zip(stack.iter())
            .map(|(diff, chunk)| match chunk {
                Chunk::Group {
                    title,
                    hunks,
                    test_hunks,
                } => crate::splitter::SplitChunk {
                    title: title.clone(),
                    diff,
                    hunk_ids: hunks.iter().map(|id| id.0).collect(),
                    test_hunks: test_hunks.iter().map(|id| id.0).collect(),
                },
                Chunk::Mechanical { .. } => crate::splitter::SplitChunk {
                    title: "Non-code changes".to_owned(),
                    diff,
                    hunk_ids: Vec::new(),
                    test_hunks: Vec::new(),
                },
            })
            .collect()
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

/// `start-end` (1-based, inclusive) for a range with lines; a
/// zero-length range is a single insertion/deletion point, shown as
/// just its start.
fn format_range(range: LineRange) -> String {
    if range.len == 0 {
        range.start.to_string()
    } else {
        format!("{}-{}", range.start, range.start + range.len - 1)
    }
}

/// A hunk's body walked once, in 1-based line numbers: which new lines
/// are context vs insertions, which old lines are deleted, and how
/// context lines pair old and new numbers.
#[derive(Debug, Default)]
struct HunkScan {
    new_kind: HashMap<usize, char>, // ' ' context, '+' inserted
    changed_new: HashSet<usize>,
    changed_old: HashSet<usize>,
    new_to_old: HashMap<usize, usize>,
}

fn scan_hunk_lines(hunk: &Hunk) -> HunkScan {
    let mut scan = HunkScan::default();
    let mut old_line = hunk.old_range.start;
    let mut new_line = hunk.new_range.start;
    for line in hunk.raw.lines().skip(1) {
        // `\\ No newline at end of file` markers carry no line.
        if line.starts_with('\\') {
            continue;
        }
        match line.as_bytes().first() {
            Some(b'+') => {
                scan.new_kind.insert(new_line, '+');
                scan.changed_new.insert(new_line);
                new_line += 1;
            }
            Some(b'-') => {
                scan.changed_old.insert(old_line);
                old_line += 1;
            }
            // Context lines, including bare empty lines (the
            // regenerated form of a lone-space context prefix).
            _ => {
                scan.new_kind.insert(new_line, ' ');
                scan.new_to_old.insert(new_line, old_line);
                old_line += 1;
                new_line += 1;
            }
        }
    }
    scan
}

/// 1-based, inclusive span of an LSP definition range. An end at
/// column 0 belongs to the preceding line, not this one.
fn def_span(def: &crate::lsp::Definition) -> (usize, usize) {
    let start = def.range.start.line as usize + 1;
    let mut end = def.range.end.line as usize + 1;
    if end > start && def.range.end.character == 0 {
        end -= 1;
    }
    (start, end)
}

/// Classify a definition that still exists in the new file against
/// one hunk: an inserted definition line is an addition; a change
/// inside a surviving definition's span is a modification; a hunk
/// that only touches context around the definition is not a touch.
fn classify_new_symbol(
    hunk: &Hunk,
    scan: &HunkScan,
    def: &crate::lsp::Definition,
) -> Option<SymbolChange> {
    let (start, end) = def_span(def);
    if scan.new_kind.get(&start) == Some(&'+') {
        return Some(SymbolChange::Added);
    }
    if scan
        .changed_new
        .iter()
        .any(|line| *line >= start && *line <= end)
    {
        return Some(SymbolChange::Modified);
    }
    if let Some(old_start) = scan.new_to_old.get(&start) {
        let old_end = old_start + (end - start);
        if scan
            .changed_old
            .iter()
            .any(|line| line >= old_start && line <= &old_end)
        {
            return Some(SymbolChange::Modified);
        }
    } else {
        // Definition starts outside this hunk: fall back to the
        // header's old/new offset to place its old span.
        let offset = hunk.old_range.start as isize - hunk.new_range.start as isize;
        let old_start = start as isize + offset;
        if old_start > 0 {
            let old_start = old_start as usize;
            let old_end = old_start + (end - start);
            if scan
                .changed_old
                .iter()
                .any(|line| line >= &old_start && line <= &old_end)
            {
                return Some(SymbolChange::Modified);
            }
        }
    }
    None
}

/// Whether a definition from the old file is touched by this hunk:
/// some deleted line falls inside its old span.
fn touches_old_span(scan: &HunkScan, def: &crate::lsp::Definition) -> bool {
    let (start, end) = def_span(def);
    scan.changed_old
        .iter()
        .any(|line| *line >= start && *line <= end)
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
        // A self-dependency is ignored, not a cycle.
        assert_eq!(topological_order(2, &[(0, 0), (0, 1)]), vec![0, 1]);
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

    #[test]
    fn parse_rejects_content_before_the_first_diff_header() {
        assert!(matches!(
            DiffArranger::parse("some preamble\n\ndiff --git a/f.txt b/f.txt\n"),
            Err(RearrangeError::Parse(_))
        ));
        // A blank preamble is fine.
        let arranger = DiffArranger::parse("\n").unwrap();
        assert!(arranger.files.is_empty());
    }

    #[test]
    fn parse_round_trips_a_blank_context_line() {
        // A context line for an empty file line is a lone ` ` prefix;
        // its regenerated raw form must carry no prefix either.
        let diff = "diff --git a/f.txt b/f.txt\n--- a/f.txt\n+++ b/f.txt\n@@ -1,3 +1,3 @@\n ctx\n \n-old\n+new\n";
        let arranger = DiffArranger::parse(diff).unwrap();
        assert!(arranger.hunks[0].raw.contains("ctx\n\n-old\n"));
        let stack = arranger
            .validate(&GroupResponse {
                patches: vec![group(vec![0], "only")],
            })
            .unwrap();
        // Rendering normalizes the lone-space context line to a
        // bare empty line; everything else is byte-identical.
        assert_eq!(
            arranger.render(&stack).join(""),
            diff.replace(" ctx\n \n", " ctx\n\n")
        );
    }

    #[test]
    fn parse_rejects_a_malformed_hunk() {
        let diff = "diff --git a/f.txt b/f.txt\n--- a/f.txt\n+++ b/f.txt\n@@ bogus @@\n-a\n+b\n";
        assert!(matches!(
            DiffArranger::parse(diff),
            Err(RearrangeError::Parse(_))
        ));
    }

    #[test]
    fn parse_empty_diff_is_an_empty_arranger() {
        let arranger = DiffArranger::parse("").unwrap();
        assert!(arranger.files.is_empty() && arranger.hunks.is_empty());
        assert!(
            arranger
                .summary()
                .contains("0 files, 0 code hunks in 0 cluster(s)")
        );
        assert_eq!(
            arranger
                .validate(&GroupResponse { patches: vec![] })
                .unwrap(),
            vec![]
        );
        assert!(
            arranger
                .repair(GroupResponse { patches: vec![] })
                .is_empty()
        );
    }

    #[test]
    fn parse_reports_kind_and_paths_for_every_fixture_shape() {
        let arranger = parse_fixture("new-file.diff");
        assert_eq!(arranger.files[0].kind, FileKind::Created);
        assert_eq!(arranger.files[0].old_path, None);
        assert_eq!(arranger.files[0].new_path.as_deref(), Some("new.txt"));

        let arranger = parse_fixture("delete.diff");
        assert_eq!(arranger.files[0].kind, FileKind::Deleted);
        assert_eq!(arranger.files[0].new_path, None);
        assert_eq!(arranger.files[0].old_path.as_deref(), Some("gone.txt"));

        let arranger = parse_fixture("binary-new.diff");
        assert_eq!(arranger.files[0].kind, FileKind::Binary);
        assert!(arranger.hunks.is_empty());

        let arranger = parse_fixture("binary-modify.diff");
        assert_eq!(arranger.files[0].kind, FileKind::Binary);
        assert_eq!(arranger.files[0].old_path.as_deref(), Some("b.dat"));
        assert_eq!(arranger.files[0].new_path.as_deref(), Some("b.dat"));

        // A mode-only change is a modification with no hunks.
        let arranger = parse_fixture("mode-change.diff");
        assert_eq!(arranger.files[0].kind, FileKind::Modified);
        assert!(arranger.hunks.is_empty());

        let arranger = parse_fixture("space-path.diff");
        assert_eq!(arranger.files[0].new_path.as_deref(), Some("my file.txt"));
        assert_eq!(arranger.files[0].hunks.len(), 1);
    }

    #[test]
    fn parse_copy_keeps_both_paths_unprefixed() {
        let diff = "diff --git a/orig.txt b/copy.txt\nsimilarity index 90%\ncopy from orig.txt\ncopy to copy.txt\nindex 1111111..2222222 100644\n--- a/orig.txt\n+++ b/copy.txt\n@@ -1,2 +1,2 @@\n keep\n-old\n+new\n";
        let arranger = DiffArranger::parse(diff).unwrap();
        assert_eq!(arranger.files[0].kind, FileKind::Copied);
        assert_eq!(arranger.files[0].old_path.as_deref(), Some("orig.txt"));
        assert_eq!(arranger.files[0].new_path.as_deref(), Some("copy.txt"));
    }

    #[test]
    fn identity_grouping_round_trips_every_fixture() {
        for name in [
            "modify.diff",
            "new-file.diff",
            "delete.diff",
            "rename.diff",
            "space-path.diff",
            "no-newline-modify.diff",
            "no-trailing-newline.diff",
            "empty-new-file.diff",
            "mode-change.diff",
            "binary-new.diff",
            "binary-modify.diff",
        ] {
            let raw = std::fs::read_to_string(format!(
                "{}/tests/fixtures/{name}",
                env!("CARGO_MANIFEST_DIR")
            ))
            .unwrap();
            let arranger = DiffArranger::parse(&raw).unwrap();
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
            let stack = arranger
                .validate(&response)
                .unwrap_or_else(|issues| panic!("{name}: {issues:?}"));
            assert_eq!(arranger.render(&stack).join(""), raw, "{name}");
        }
    }

    #[test]
    fn hunk_id_displays_with_a_hash_prefix() {
        assert_eq!(HunkId(7).to_string(), "#7");
        assert_eq!(HunkId(0).to_string(), "#0");
    }

    #[test]
    fn line_range_contains_uses_half_open_bounds_and_zero_length_is_a_point() {
        let range = LineRange { start: 3, len: 4 };
        assert!(!range.contains(2));
        assert!(range.contains(3) && range.contains(6));
        assert!(!range.contains(7));
        let point = LineRange { start: 5, len: 0 };
        assert!(point.contains(5) && !point.contains(4) && !point.contains(6));
    }

    #[test]
    fn summary_clusters_same_file_hunks_by_func_context_or_shared_symbol() {
        let diff = "diff --git a/f.rs b/f.rs\n--- a/f.rs\n+++ b/f.rs\n@@ -1 +1 @@\n-a\n+b\n@@ -10 +10 @@\n-c\n+d\n\
                    diff --git a/g.rs b/g.rs\n--- a/g.rs\n+++ b/g.rs\n@@ -1 +1 @@\n-e\n+f\n@@ -10 +10 @@\n-g\n+h\n";
        let mut arranger = DiffArranger::parse(diff).unwrap();
        // f.rs hunks share a function; g.rs hunks share a symbol.
        arranger.hunks[0].func_context = Some("do_thing".into());
        arranger.hunks[1].func_context = Some("do_thing".into());
        arranger.hunks[2].symbols = vec![TouchedSymbol::new("shared", SymbolChange::Modified)];
        arranger.hunks[3].symbols = vec![TouchedSymbol::new("shared", SymbolChange::Modified)];
        let text = arranger.summary();
        assert!(
            text.contains("2 files, 4 code hunks in 2 cluster(s)"),
            "{text}"
        );
        let candidates: Vec<&str> = text.split("\nCandidate ").skip(1).collect();
        assert_eq!(candidates.len(), 2);
        assert!(
            candidates[0].starts_with("0:")
                && candidates[0].contains("#0 ")
                && candidates[0].contains("#1 ")
                && !candidates[0].contains("#2 "),
            "{text}"
        );
        assert!(
            candidates[1].starts_with("1:")
                && candidates[1].contains("#2 ")
                && candidates[1].contains("#3 "),
            "{text}"
        );
        assert!(text.contains("[symbols: ~shared]"));
    }

    #[test]
    fn summary_renders_deleted_files_and_symbols() {
        let mut arranger = parse_fixture("combined.diff");
        arranger.hunks[0].symbols = vec![
            TouchedSymbol::new("alpha", SymbolChange::Added),
            TouchedSymbol::new("beta", SymbolChange::Modified),
        ];
        // A symbol stored on the deleted-file hunk renders as
        // deleted whatever change it was stored with.
        arranger.hunks[1].symbols = vec![TouchedSymbol::new("gone", SymbolChange::Modified)];
        let text = arranger.summary();
        // Hunk #1 deleted gone.txt: shown from the old side, not as
        // `<deleted>:0-0`.
        assert!(text.contains("  #1 gone.txt:1-2"), "{text}");
        assert!(!text.contains("<deleted>"), "{text}");
        assert!(text.contains("[symbols: +alpha, ~beta]"), "{text}");
        assert!(text.contains("[symbols: -gone]"), "{text}");
    }

    #[test]
    fn summary_shows_created_and_pure_deletion_hunks_from_the_side_with_lines() {
        let arranger = parse_fixture("new-file.diff");
        assert!(
            arranger.summary().contains("  #0 new.txt:1-2"),
            "{}",
            arranger.summary()
        );
        // A hunk whose new side still has lines shows the new range.
        let diff = "diff --git a/f.txt b/f.txt\n--- a/f.txt\n+++ b/f.txt\n@@ -1,3 +1,2 @@\n keep\n-old\n keep2\n";
        let arranger = DiffArranger::parse(diff).unwrap();
        assert!(
            arranger.summary().contains("  #0 f.txt:1-2"),
            "{}",
            arranger.summary()
        );
        // A pure deletion has no new lines, so the old range is the
        // meaningful one.
        let diff = "diff --git a/f.txt b/f.txt\n--- a/f.txt\n+++ b/f.txt\n@@ -2 +1,0 @@\n-old\n";
        let arranger = DiffArranger::parse(diff).unwrap();
        assert!(
            arranger.summary().contains("  #0 f.txt:2-2"),
            "{}",
            arranger.summary()
        );
    }

    fn test_def(start: usize, end: usize) -> crate::lsp::Definition {
        use std::str::FromStr;
        crate::lsp::Definition {
            server: "test".to_string(),
            uri: lsp_types::Uri::from_str("file:///proj/f.rs").unwrap(),
            range: lsp_types::Range {
                start: lsp_types::Position {
                    line: (start - 1) as u32,
                    character: 0,
                },
                end: lsp_types::Position {
                    line: (end - 1) as u32,
                    character: 1,
                },
            },
            name: Some("sym".to_string()),
            kind: None,
        }
    }

    fn first_hunk(diff: &str) -> Hunk {
        DiffArranger::parse(diff)
            .unwrap()
            .hunks
            .into_iter()
            .next()
            .unwrap()
    }

    #[test]
    fn classify_new_symbol_distinguishes_added_modified_and_untouched() {
        // Inserted definition line: added, even though the span
        // also carries a new body line.
        let hunk = first_hunk(
            "diff --git a/f.rs b/f.rs\n--- a/f.rs\n+++ b/f.rs\n@@ -1 +1,2 @@\n-old\n+fn foo() {\n+}\n",
        );
        let scan = scan_hunk_lines(&hunk);
        assert_eq!(
            classify_new_symbol(&hunk, &scan, &test_def(1, 2)),
            Some(SymbolChange::Added)
        );
        // Context definition, body line replaced: modified.
        let hunk = first_hunk(
            "diff --git a/f.rs b/f.rs\n--- a/f.rs\n+++ b/f.rs\n@@ -1,3 +1,3 @@\n fn foo() {\n-old\n+new\n }\n",
        );
        let scan = scan_hunk_lines(&hunk);
        assert_eq!(
            classify_new_symbol(&hunk, &scan, &test_def(1, 3)),
            Some(SymbolChange::Modified)
        );
        // Context definition, only its old body deleted: modified.
        let hunk = first_hunk(
            "diff --git a/f.rs b/f.rs\n--- a/f.rs\n+++ b/f.rs\n@@ -1,3 +1,2 @@\n fn foo() {\n-old\n }\n",
        );
        let scan = scan_hunk_lines(&hunk);
        assert_eq!(
            classify_new_symbol(&hunk, &scan, &test_def(1, 2)),
            Some(SymbolChange::Modified)
        );
        // Changes fall outside the definition's span: not touched.
        let hunk = first_hunk(
            "diff --git a/f.rs b/f.rs\n--- a/f.rs\n+++ b/f.rs\n@@ -1,3 +1,3 @@\n fn foo() {\n }\n-old\n+new\n",
        );
        let scan = scan_hunk_lines(&hunk);
        assert_eq!(classify_new_symbol(&hunk, &scan, &test_def(1, 2)), None);
    }

    #[test]
    fn touches_old_span_matches_deleted_lines_inside_the_span_only() {
        let hunk = first_hunk(
            "diff --git a/f.rs b/f.rs\n--- a/f.rs\n+++ b/f.rs\n@@ -1,3 +1 @@\n fn foo() {\n-body\n-more\n",
        );
        let scan = scan_hunk_lines(&hunk);
        assert!(touches_old_span(&scan, &test_def(2, 3)));
        assert!(!touches_old_span(&scan, &test_def(1, 1)));
    }

    #[test]
    fn validate_reports_empty_and_unknown_only_patches() {
        let arranger = parse_fixture("combined.diff");
        let issues = arranger
            .validate(&GroupResponse {
                patches: vec![group(vec![], "empty"), group(vec![77], "unknown")],
            })
            .unwrap_err();
        assert!(issues.contains(&GroupingIssue::EmptyPatch(0)));
        assert!(issues.contains(&GroupingIssue::UnknownHunk(77)));
        assert_eq!(
            issues
                .iter()
                .filter(|i| matches!(i, GroupingIssue::MissingHunk(_)))
                .count(),
            3
        );
    }

    #[test]
    fn validate_keeps_only_test_hunks_belonging_to_their_chunk() {
        let arranger = parse_fixture("combined.diff");
        let stack = arranger
            .validate(&GroupResponse {
                patches: vec![
                    GroupedPatch {
                        hunks: vec![0, 1],
                        test_hunks: vec![1, 1, 2, 99], // 2 is in another chunk, 99 unknown
                        title: "first".into(),
                    },
                    group(vec![2], "second"),
                ],
            })
            .unwrap();
        assert!(matches!(&stack[0], Chunk::Group { test_hunks, .. } if test_hunks == &[HunkId(1)]));
    }

    #[test]
    fn validate_allows_dependency_in_the_same_chunk_and_appends_mechanical() {
        let mut arranger = parse_fixture("combined.diff");
        arranger.hunks[2].depends_on = vec![HunkId(0)];
        let stack = arranger
            .validate(&GroupResponse {
                patches: vec![group(vec![0, 2], "together"), group(vec![1], "alone")],
            })
            .unwrap();
        assert_eq!(stack.len(), 3);
        assert!(matches!(&stack[2], Chunk::Mechanical { files } if files == &[3, 4]));
    }

    #[test]
    fn repair_drops_unknown_duplicates_and_empty_patches() {
        let arranger = parse_fixture("combined.diff");
        let stack = arranger.repair(GroupResponse {
            patches: vec![
                group(vec![], "empty"),
                group(vec![0, 99, 0], "first"),
                group(vec![1, 2], "second"),
            ],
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
        assert!(
            stack
                .iter()
                .all(|chunk| !matches!(chunk, Chunk::Group { hunks, .. } if hunks.is_empty()))
        );
    }

    #[test]
    fn repair_terminates_on_a_dependency_cycle_with_every_hunk_once() {
        let mut arranger = parse_fixture("combined.diff");
        arranger.hunks[0].depends_on = vec![HunkId(2)];
        arranger.hunks[2].depends_on = vec![HunkId(0)];
        let stack = arranger.repair(GroupResponse {
            patches: vec![
                group(vec![0], "a"),
                group(vec![2], "b"),
                group(vec![1], "c"),
            ],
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
    }

    #[test]
    fn render_terminates_headers_and_hunks_without_newlines() {
        // Parsed hunks always end with `\n`; render still normalizes
        // hand-built ones rather than gluing lines together.
        let arranger = DiffArranger {
            files: vec![FileChange {
                old_path: None,
                new_path: Some("f.txt".into()),
                kind: FileKind::Modified,
                header: "diff --git a/f.txt b/f.txt".into(),
                section: String::new(),
                hunks: vec![HunkId(0)],
            }],
            hunks: vec![Hunk {
                id: HunkId(0),
                file: 0,
                old_range: LineRange { start: 1, len: 1 },
                new_range: LineRange { start: 1, len: 1 },
                func_context: None,
                symbols: vec![],
                depends_on: vec![],
                raw: "@@ -1 +1 @@\n-x\n+y".into(),
            }],
        };
        assert_eq!(
            arranger.render(&[Chunk::Group {
                title: "t".into(),
                hunks: vec![HunkId(0)],
                test_hunks: vec![],
            }]),
            vec!["diff --git a/f.txt b/f.txt\n@@ -1 +1 @@\n-x\n+y\n".to_string()]
        );
        assert_eq!(
            arranger.render(&[Chunk::Mechanical { files: vec![0] }]),
            vec!["\n".to_string()]
        );
    }

    #[test]
    fn render_selects_only_the_requested_hunks_of_a_file() {
        let diff = "diff --git a/f.txt b/f.txt\n--- a/f.txt\n+++ b/f.txt\n@@ -1 +1 @@\n-a\n+b\n@@ -10 +10 @@\n-c\n+d\n";
        let arranger = DiffArranger::parse(diff).unwrap();
        let rendered = arranger.render(&[Chunk::Group {
            title: "second only".into(),
            hunks: vec![HunkId(1)],
            test_hunks: vec![],
        }]);
        assert_eq!(
            rendered,
            vec![
                "diff --git a/f.txt b/f.txt\n--- a/f.txt\n+++ b/f.txt\n@@ -10 +10 @@\n-c\n+d\n"
                    .to_string()
            ]
        );
        assert!(arranger.render(&[]).is_empty());
    }

    #[tokio::test]
    async fn enrich_with_a_dead_server_leaves_hunks_unenriched() {
        let mut arranger = parse_fixture("combined.diff");
        let mut config: std::collections::HashMap<String, crate::config::LSPConfig> =
            std::collections::HashMap::new();
        config.insert(
            "dead".to_string(),
            crate::config::LSPConfig {
                cmd: vec!["rediff-no-such-lsp-binary".to_string()],
                file_extensions: vec!["txt".to_string()],
                root_markers: vec![],
                language_ids: std::collections::HashMap::new(),
            },
        );
        let mut lsp = LSPClient::new(config, Path::new("/tmp"));
        arranger.enrich(&mut lsp, None, &HashMap::new()).await;
        assert!(
            arranger
                .hunks
                .iter()
                .all(|h| h.symbols.is_empty() && h.depends_on.is_empty())
        );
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
        arranger
            .enrich(&mut lsp, Some(&observer), &HashMap::new())
            .await;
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
