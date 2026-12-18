//! Chunk finalization: turn the LLM's hunk assignments into the ordered stack.
//!
//! The LLM's answer is structurally validated before it becomes a stack:
//! coverage is enforced — validate, append the violations as the next
//! conversation turn, then fall back deterministically — coarse groupings
//! get one chance to split ([`ensure_reviewable`]), dependency cycles are
//! merged, and the final order is a topological sort (the LLM's proposed
//! order is advisory only). Each chunk's diff is rebuilt from the verbatim
//! header/hunk texts the parser preserved, and the mechanical `Non-code
//! changes` chunk is appended last.

use std::collections::{BTreeSet, HashMap};

use crate::analysis::{Analysis, Link};
use crate::error::RediffError;
use crate::llm::{self, LlmChunking, LlmClient, Message};
use crate::model::DiffChunk;
use crate::parse::ParsedDiff;
use crate::progress::{SplitEvent, SplitObserver};
use crate::routing::FileRoute;

/// The hunk universe for coverage enforcement: every analyzed hunk id, its
/// file, and its component (candidate) membership. Mechanical hunks never
/// appear — they stay out of the LLM path entirely.
pub struct Universe {
    /// All hunk ids, ascending.
    ids: Vec<usize>,
    /// Hunk id → repo-relative path (the fallback chunk titles).
    paths: HashMap<usize, String>,
    /// Hunk id → the lines its diff spans (old side + new side) — the
    /// review-size signal [`ensure_reviewable`] measures chunks by.
    lines: HashMap<usize, usize>,
    /// One entry per candidate: its hunk ids, in id order.
    components: Vec<Vec<usize>>,
}

impl Universe {
    /// Collect the universe from the analysis: candidates' hunks are the
    /// ids the LLM may assign.
    pub fn new(analysis: &Analysis) -> Self {
        let mut ids = Vec::new();
        let mut paths = HashMap::new();
        let mut lines = HashMap::new();
        let components: Vec<Vec<usize>> = analysis
            .candidates
            .iter()
            .map(|candidate| {
                candidate
                    .hunks
                    .iter()
                    .map(|hunk| {
                        ids.push(hunk.id);
                        paths.insert(hunk.id, hunk.path.clone());
                        lines.insert(hunk.id, hunk.span.old_lines + hunk.span.new_lines);
                        hunk.id
                    })
                    .collect()
            })
            .collect();
        ids.sort_unstable();
        ids.dedup();
        Self {
            ids,
            paths,
            lines,
            components,
        }
    }

    fn path_of(&self, id: usize) -> Option<&str> {
        self.paths.get(&id).map(String::as_str)
    }

    /// The component (candidate) `id` belongs to.
    fn component_of(&self, id: usize) -> Option<&[usize]> {
        self.components
            .iter()
            .find(|component| component.contains(&id))
            .map(Vec::as_slice)
    }
}

/// Coverage violations: hunk ids missing from every chunk or claimed by
/// more than one.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Violations {
    /// Hunk ids no chunk claims, ascending.
    pub missing: Vec<usize>,
    /// Hunk ids claimed more than once, ascending.
    pub duplicated: Vec<usize>,
}

impl Violations {
    const fn is_empty(&self) -> bool {
        self.missing.is_empty() && self.duplicated.is_empty()
    }
}

/// Check coverage: every universe hunk id in exactly one chunk.
fn coverage_violations(chunking: &LlmChunking, universe: &Universe) -> Violations {
    let mut claims: HashMap<usize, usize> = HashMap::new();
    for chunk in &chunking.chunks {
        for &id in &chunk.hunks {
            *claims.entry(id).or_default() += 1;
        }
    }
    Violations {
        missing: universe
            .ids
            .iter()
            .copied()
            .filter(|id| !claims.contains_key(id))
            .collect(),
        duplicated: {
            let mut ids: Vec<usize> = claims
                .iter()
                .filter(|(_, count)| **count > 1)
                .map(|(id, _)| *id)
                .collect();
            ids.sort_unstable();
            ids
        },
    }
}

/// Deterministic coverage repair (the fallback): the first occurrence of a
/// duplicated id wins; unassigned hunks join the chunk holding the most of
/// their component-mates (ties go to the earliest chunk), or form their own
/// chunk — titled with their file — when their whole component was dropped.
fn repair(chunking: &LlmChunking, universe: &Universe) -> LlmChunking {
    // First occurrence wins; unknown ids (no such hunk) are dropped.
    let mut owner: HashMap<usize, usize> = HashMap::new();
    let mut kept: Vec<Vec<usize>> = Vec::new();
    for chunk in &chunking.chunks {
        let mut kept_chunk = Vec::new();
        for &id in &chunk.hunks {
            if universe.path_of(id).is_none() {
                tracing::warn!("chunk claims hunk #{id}, which is not in the diff — dropped");
                continue;
            }
            if owner.insert(id, kept.len()).is_none() {
                kept_chunk.push(id);
            }
        }
        kept.push(kept_chunk);
    }

    let mut chunks: Vec<crate::llm::LlmChunk> = chunking
        .chunks
        .iter()
        .zip(&kept)
        .map(|(chunk, hunks)| crate::llm::LlmChunk {
            hunks: hunks.clone(),
            // Markers ride along; ones for moved or dropped hunks are
            // filtered later, when the chunk takes shape.
            test_hunks: chunk.test_hunks.clone(),
            title: chunk.title.clone(),
        })
        .collect();

    // Unassigned hunks, ascending: component-mates decide their chunk.
    for &id in &universe.ids {
        if owner.contains_key(&id) {
            continue;
        }
        let Some(component) = universe.component_of(id) else {
            continue;
        };
        let mut best: Option<(usize, usize)> = None; // (mate count, chunk index)
        for (index, hunks) in kept.iter().enumerate() {
            let mates = hunks
                .iter()
                .filter(|other| **other != id && component.contains(other))
                .count();
            if mates > 0 && best.is_none_or(|(best_count, _)| mates > best_count) {
                best = Some((mates, index));
            }
        }
        if let Some((_, index)) = best {
            chunks[index].hunks.push(id);
            owner.insert(id, index);
        } else {
            // The whole component was dropped: its own chunk. The LLM never
            // marked a hunk it dropped, so none ride along.
            let title = universe.path_of(id).unwrap_or_default().to_owned();
            chunks.push(crate::llm::LlmChunk {
                hunks: vec![id],
                test_hunks: Vec::new(),
                title,
            });
            owner.insert(id, chunks.len() - 1);
        }
    }

    for chunk in &mut chunks {
        chunk.hunks.sort_unstable();
    }
    LlmChunking { chunks }
}

/// Enforce coverage: validate the answer, append the violations as the
/// next conversation turn, and fall back deterministically if the retry is
/// still invalid.
pub async fn ensure_coverage<C: LlmClient>(
    chunking: LlmChunking,
    universe: &Universe,
    conversation: &mut Vec<Message>,
    client: &mut C,
    observer: &dyn SplitObserver,
) -> Result<LlmChunking, RediffError> {
    let violations = coverage_violations(&chunking, universe);
    if violations.is_empty() {
        return Ok(chunking);
    }
    tracing::warn!(
        "coverage violated (missing: {:?}, duplicated: {:?}) — re-prompting once",
        violations.missing,
        violations.duplicated
    );
    observer.on_event(&SplitEvent::Note(
        "coverage violated — re-prompting the model".to_owned(),
    ));
    let retry = llm::ask(conversation, violation_turn(&violations), client, observer).await?;
    let violations = coverage_violations(&retry, universe);
    if violations.is_empty() {
        return Ok(retry);
    }
    tracing::warn!(
        "re-prompted answer still violates coverage (missing: {:?}, duplicated: {:?}) — \
         falling back deterministically",
        violations.missing,
        violations.duplicated
    );
    Ok(repair(&retry, universe))
}

/// The coverage re-prompt as a conversation turn: the violation list — the
/// conversation already carries the summaries and the bad answer, so the
/// model corrects its own grouping instead of starting over.
fn violation_turn(violations: &Violations) -> String {
    let mut sections = vec![
        "Your previous response broke the coverage rule: every hunk id must \
         appear in exactly one chunk."
            .to_owned(),
    ];
    if !violations.missing.is_empty() {
        sections.push(format!(
            "Missing hunk ids: {}",
            format_ids(&violations.missing)
        ));
    }
    if !violations.duplicated.is_empty() {
        sections.push(format!(
            "Duplicated hunk ids: {}",
            format_ids(&violations.duplicated)
        ));
    }
    sections.push("Respond again so that every hunk id appears in exactly one chunk.".to_owned());
    sections.join("\n\n")
}

fn format_ids(ids: &[usize]) -> String {
    ids.iter()
        .map(|id| format!("#{id}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Review-ergonomics limits: a chunk holding more than [`MAX_CHUNK_HUNKS`]
/// hunks — or spanning [`MAX_CHUNK_LINES`] lines — groups too much for one
/// review pass. Heuristics to iterate against real output; they only
/// trigger a re-prompt, never a mechanical cut.
const MAX_CHUNK_HUNKS: usize = 10;
const MAX_CHUNK_LINES: usize = 400;

/// One chunk too big to review as a single unit.
#[derive(Debug, PartialEq, Eq)]
struct Oversize {
    title: String,
    hunks: usize,
    files: usize,
    lines: usize,
}

/// `1 file` / `7 files` — the counts read better pluralized.
fn plural(count: usize, noun: &str) -> String {
    if count == 1 {
        noun.to_owned()
    } else {
        format!("{noun}s")
    }
}

/// The size clause describing one oversized chunk — `12 hunks across 3
/// files, 240 lines`. Shared by the warning and the re-prompt list so the
/// two renderings can never drift apart.
fn size_clause(entry: &Oversize) -> String {
    format!(
        "{} {} across {} {}, {} lines",
        entry.hunks,
        plural(entry.hunks, "hunk"),
        entry.files,
        plural(entry.files, "file"),
        entry.lines
    )
}

/// The chunks over the review limits: more than [`MAX_CHUNK_HUNKS`] hunks
/// or spanning [`MAX_CHUNK_LINES`] lines. Coverage-clean input only
/// (callers run coverage enforcement first), so the counts are exact.
fn oversize_chunks(chunking: &LlmChunking, universe: &Universe) -> Vec<Oversize> {
    chunking
        .chunks
        .iter()
        .filter_map(|chunk| {
            let hunks = chunk.hunks.len();
            let lines: usize = chunk
                .hunks
                .iter()
                .map(|id| universe.lines.get(id).copied().unwrap_or(0))
                .sum();
            if hunks <= MAX_CHUNK_HUNKS && lines <= MAX_CHUNK_LINES {
                return None;
            }
            let mut files: Vec<&str> = Vec::new();
            for &id in &chunk.hunks {
                if let Some(path) = universe.path_of(id)
                    && !files.contains(&path)
                {
                    files.push(path);
                }
            }
            Some(Oversize {
                title: chunk.title.clone(),
                hunks,
                files: files.len(),
                lines,
            })
        })
        .collect()
}

/// Push back on coarse groupings: a chunk over the limits holds several
/// changes, not one. Append the oversized chunks as the next conversation
/// turn; the retry is coverage-repaired if needed (the documented
/// deterministic fix — no further call), and kept only when it leaves fewer
/// oversized chunks. Splitting stays the model's call: an answer that will
/// not split ships with a warning rather than a mechanical cut (cutting at
/// hunk boundaries produces arbitrary pieces).
pub async fn ensure_reviewable<C: LlmClient>(
    chunking: LlmChunking,
    universe: &Universe,
    conversation: &mut Vec<Message>,
    client: &mut C,
    observer: &dyn SplitObserver,
) -> Result<LlmChunking, RediffError> {
    let oversize = oversize_chunks(&chunking, universe);
    if oversize.is_empty() {
        return Ok(chunking);
    }
    for entry in &oversize {
        tracing::warn!(
            "chunk {:?} is too big to review: {}",
            entry.title,
            size_clause(entry)
        );
    }
    observer.on_event(&SplitEvent::Note(format!(
        "{} chunk(s) too big to review — re-prompting the model",
        oversize.len()
    )));
    let retry = llm::ask(conversation, oversize_turn(&oversize), client, observer).await?;
    // A coverage-violating retry cannot be compared as-is; repair is the
    // deterministic fix and costs no extra call.
    let violations = coverage_violations(&retry, universe);
    let retry = if violations.is_empty() {
        retry
    } else {
        repair(&retry, universe)
    };
    let retry_oversize = oversize_chunks(&retry, universe);
    let (best, remaining) = if retry_oversize.len() < oversize.len() {
        (retry, retry_oversize)
    } else {
        (chunking, oversize)
    };
    if remaining.is_empty() {
        tracing::info!("the split re-prompt made every chunk reviewable");
    } else {
        tracing::warn!(
            "{} chunk(s) still too big to review after the split re-prompt — \
             shipping as-is",
            remaining.len()
        );
    }
    Ok(best)
}

/// The split re-prompt as a conversation turn: the oversized chunks listed,
/// so the model sees exactly what to take apart — its own grouping and the
/// summaries are already in the conversation.
fn oversize_turn(oversize: &[Oversize]) -> String {
    let listed = oversize
        .iter()
        .map(|entry| format!("- {:?}: {}", entry.title, size_clause(entry)))
        .collect::<Vec<_>>()
        .join("\n");
    [
        format!("Your previous grouping kept chunks too big to review:\n{listed}"),
        "Split each oversized chunk into smaller coherent chunks — one change \
         per chunk. Every hunk id must still appear in exactly one chunk, and \
         tests stay in the same chunk as the functionality they test."
            .to_owned(),
    ]
    .join("\n\n")
}

/// Assemble the final stack: order the chunks (cycle merge, topological
/// sort), reconstruct each diff from the verbatim texts, and append the
/// mechanical `Non-code changes` chunk last.
pub fn build_stack(
    assignments: &LlmChunking,
    analysis: &Analysis,
    diff: &ParsedDiff,
    routes: &[FileRoute],
) -> Vec<DiffChunk> {
    // Every hunk edge lives inside exactly one candidate (components are
    // connected by construction), so the candidates' links are the full
    // dependency graph, deduplicated.
    let links: Vec<Link> = analysis
        .candidates
        .iter()
        .flat_map(|candidate| candidate.links.clone())
        .collect();
    let ordered = order_chunks(assignments, &links);
    let index = hunk_index(diff);

    let mut stack: Vec<DiffChunk> = Vec::with_capacity(ordered.len());
    for chunk in &ordered {
        // The diff text emits hunks in id order (reconstruct sorts), so the
        // id list — ascending — aligns positionally with the `@@` sections.
        let mut hunk_ids = chunk.hunks.clone();
        hunk_ids.sort_unstable();
        stack.push(DiffChunk {
            title: chunk.title.clone(),
            diff: reconstruct(&hunk_ids, &index, diff),
            hunk_ids,
            test_hunks: chunk.test_hunks.clone(),
        });
    }
    if let Some(mechanical) = mechanical_chunk(diff, routes) {
        stack.push(mechanical);
    }
    for chunk in &stack {
        if !chunk.test_hunks.is_empty() {
            tracing::debug!("chunk {:?}: test hunks {:?}", chunk.title, chunk.test_hunks);
        }
    }
    stack
}

/// A chunk for graph and ordering work: its hunks, the test markers, title,
/// and the position the LLM proposed (advisory only).
#[derive(Default)]
struct StackChunk {
    hunks: Vec<usize>,
    /// The LLM's test markers restricted to `hunks`, sorted: they ride
    /// along to the output.
    test_hunks: Vec<usize>,
    title: String,
    origin: usize,
}

/// Order the chunks into the stack: drop empty chunks, contract hunk
/// dependencies into a chunk-level graph, merge every group caught in a
/// cycle, then topologically sort — lowest proposed position first among
/// the chunks whose dependencies are all placed.
fn order_chunks(assignments: &LlmChunking, links: &[Link]) -> Vec<StackChunk> {
    let mut chunks: Vec<StackChunk> = Vec::new();
    for (origin, chunk) in assignments.chunks.iter().enumerate() {
        if chunk.hunks.is_empty() {
            tracing::warn!("LLM chunk {:?} has no hunks — dropped", chunk.title);
            continue;
        }
        // Markers for hunks the chunk does not hold (dropped ids, foreign
        // ids) carry no meaning — restrict them to the chunk's hunks.
        let mut test_hunks: Vec<usize> = chunk
            .test_hunks
            .iter()
            .copied()
            .filter(|id| chunk.hunks.contains(id))
            .collect();
        test_hunks.sort_unstable();
        test_hunks.dedup();
        chunks.push(StackChunk {
            hunks: chunk.hunks.clone(),
            test_hunks,
            title: chunk.title.clone(),
            origin,
        });
    }
    if chunks.is_empty() {
        return chunks;
    }

    // Chunk-level edges: after coverage enforcement each hunk has exactly
    // one owner, so `link from → to` contracts to a single edge. Self-edges
    // (a chunk referencing its own hunks) carry no ordering information and
    // are dropped.
    let owner: HashMap<usize, usize> = chunks
        .iter()
        .enumerate()
        .flat_map(|(index, chunk)| chunk.hunks.iter().map(move |&id| (id, index)))
        .collect();
    let mut adjacency: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); chunks.len()];
    for link in links {
        let (Some(from), Some(to)) = (owner.get(&link.from), owner.get(&link.to)) else {
            continue;
        };
        if from != to {
            adjacency[*from].insert(*to);
        }
    }

    let (chunks, adjacency) = merge_cycle_groups(&chunks, &adjacency);
    topological_sort(chunks, &adjacency)
}

/// Merge every group of chunks caught in a dependency cycle: Tarjan's
/// strongly-connected components group them; a chunk that merely depends
/// on another is never merged. The combined chunk takes the union of hunks
/// (sorted), the combined title (duplicates dropped), and the earliest
/// proposed position.
fn merge_cycle_groups(
    chunks: &[StackChunk],
    adjacency: &[BTreeSet<usize>],
) -> (Vec<StackChunk>, Vec<BTreeSet<usize>>) {
    // Groups arrive sorted by their lowest member — deterministic.
    let groups = scc_groups(adjacency);

    let mut merged: Vec<StackChunk> = Vec::new();
    let mut new_index: HashMap<usize, usize> = HashMap::new();
    for members in groups {
        let mut hunks: Vec<usize> = members
            .iter()
            .flat_map(|&member| chunks[member].hunks.clone())
            .collect();
        hunks.sort_unstable();
        let mut test_hunks: Vec<usize> = members
            .iter()
            .flat_map(|&member| chunks[member].test_hunks.clone())
            .collect();
        test_hunks.sort_unstable();
        test_hunks.dedup();
        let mut titles: Vec<String> = Vec::new();
        for member in &members {
            let title = &chunks[*member].title;
            if !titles.iter().any(|existing| existing == title) {
                titles.push(title.clone());
            }
        }
        let origin = members
            .iter()
            .map(|&member| chunks[member].origin)
            .min()
            .expect("group has members");
        for member in &members {
            new_index.insert(*member, merged.len());
        }
        merged.push(StackChunk {
            hunks,
            test_hunks,
            title: titles.join(", "),
            origin,
        });
    }

    // Rebuild the adjacency on the merged chunks; edges inside a merged
    // chunk are gone with the merge.
    let mut merged_adjacency: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); merged.len()];
    for (from, deps) in adjacency.iter().enumerate() {
        let new_from = new_index[&from];
        for &to in deps {
            let new_to = new_index[&to];
            if new_from != new_to {
                merged_adjacency[new_from].insert(new_to);
            }
        }
    }
    (merged, merged_adjacency)
}

/// Tarjan's strongly-connected-components pass over the chunk graph: the
/// SCCs are exactly the groups caught in a dependency cycle (mutual
/// reachability); singletons pass through untouched. Each group comes back
/// with its members sorted, and the groups are ordered by their lowest
/// member — deterministic.
fn scc_groups(adjacency: &[BTreeSet<usize>]) -> Vec<Vec<usize>> {
    let mut scc = Scc {
        adjacency,
        index: vec![usize::MAX; adjacency.len()],
        low: vec![0; adjacency.len()],
        on_stack: vec![false; adjacency.len()],
        stack: Vec::new(),
        next: 0,
        groups: Vec::new(),
    };
    for node in 0..adjacency.len() {
        if scc.index[node] == usize::MAX {
            scc.visit(node);
        }
    }
    let mut groups = scc.groups;
    for group in &mut groups {
        group.sort_unstable();
    }
    // Tarjan emits SCCs in reverse completion order; the merge consumes
    // them ordered by lowest member — deterministic.
    groups.sort_unstable_by_key(|group| group.first().copied());
    groups
}

/// Mutable state of one [`scc_groups`] pass.
struct Scc<'a> {
    adjacency: &'a [BTreeSet<usize>],
    /// Discovery index per node; `usize::MAX` = unvisited.
    index: Vec<usize>,
    low: Vec<usize>,
    on_stack: Vec<bool>,
    stack: Vec<usize>,
    next: usize,
    groups: Vec<Vec<usize>>,
}

impl Scc<'_> {
    fn visit(&mut self, node: usize) {
        self.index[node] = self.next;
        self.low[node] = self.next;
        self.next += 1;
        self.on_stack[node] = true;
        self.stack.push(node);
        // Copy the neighbours first: the recursion below needs `&mut self`.
        let neighbours: Vec<usize> = self.adjacency[node].iter().copied().collect();
        for next in neighbours {
            if self.index[next] == usize::MAX {
                self.visit(next);
                self.low[node] = self.low[node].min(self.low[next]);
            } else if self.on_stack[next] {
                // Back edge: still on the stack, so same SCC.
                self.low[node] = self.low[node].min(self.index[next]);
            }
        }
        if self.low[node] == self.index[node] {
            // Root of an SCC: pop it off the stack.
            let mut group = Vec::new();
            while let Some(top) = self.stack.pop() {
                self.on_stack[top] = false;
                group.push(top);
                if top == node {
                    break;
                }
            }
            self.groups.push(group);
        }
    }
}

/// Kahn's algorithm over the merged (acyclic) graph: a chunk's edge
/// `i → j` means i depends on j, so j must precede i in the stack. Among
/// the chunks whose dependencies are all placed, the lowest proposed
/// position goes first (the LLM's order is advisory). The chunks are
/// consumed — the result moves them into stack order, no clones.
fn topological_sort(mut chunks: Vec<StackChunk>, adjacency: &[BTreeSet<usize>]) -> Vec<StackChunk> {
    // Unplaced dependencies per chunk (its out-edges), and who depends on
    // whom (the reverse edges).
    let mut remaining: Vec<usize> = adjacency.iter().map(BTreeSet::len).collect();
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); chunks.len()];
    for (chunk, deps) in adjacency.iter().enumerate() {
        for &dep in deps {
            dependents[dep].push(chunk);
        }
    }

    let mut ready: BTreeSet<usize> = (0..chunks.len()).filter(|&i| remaining[i] == 0).collect();
    let mut order: Vec<usize> = Vec::with_capacity(chunks.len());
    while !ready.is_empty() {
        let index = *ready
            .iter()
            .min_by_key(|&&candidate| chunks[candidate].origin)
            .expect("ready is non-empty");
        ready.remove(&index);
        order.push(index);
        for &dependent in &dependents[index] {
            remaining[dependent] -= 1;
            if remaining[dependent] == 0 {
                ready.insert(dependent);
            }
        }
    }

    // Post-merge the graph is acyclic; should a cycle survive (it cannot),
    // the remainder keeps its proposed order rather than vanishing.
    if order.len() < chunks.len() {
        let mut leftover: Vec<usize> = (0..chunks.len())
            .filter(|index| !order.contains(index))
            .collect();
        leftover.sort_by_key(|&index| chunks[index].origin);
        order.append(&mut leftover);
    }

    order
        .into_iter()
        .map(|index| std::mem::take(&mut chunks[index]))
        .collect()
}

/// Hunk id → `(file index, hunk position)`. Ids are assigned in file order
/// then hunk order (`parse.rs`), so the walk is the index.
fn hunk_index(diff: &ParsedDiff) -> HashMap<usize, (usize, usize)> {
    let mut index = HashMap::new();
    for (file_index, file) in diff.files.iter().enumerate() {
        for (position, hunk) in file.hunks.iter().enumerate() {
            index.insert(hunk.id, (file_index, position));
        }
    }
    index
}

/// Rebuild a chunk's git-diff text from its hunks: file headers and
/// hunk texts verbatim, in diff order. A file whose hunks land in different
/// chunks appears in each chunk with its own subset — still a valid,
/// applyable patch.
fn reconstruct(
    hunks: &[usize],
    index: &HashMap<usize, (usize, usize)>,
    diff: &ParsedDiff,
) -> String {
    let mut ordered: Vec<usize> = hunks.to_vec();
    ordered.sort_unstable();
    let mut out = String::new();
    let mut current_file = None;
    for id in ordered {
        if let Some(&(file_index, position)) = index.get(&id) {
            if current_file != Some(file_index) {
                out.push_str(&diff.files[file_index].header);
                current_file = Some(file_index);
            }
            out.push_str(&diff.files[file_index].hunks[position].raw);
        } else {
            tracing::warn!("chunk references hunk #{id}, which is not in the diff — skipped");
        }
    }
    out
}

/// The mechanical `Non-code changes` chunk: every Mechanical-routed file
/// verbatim, always last. `None` when nothing is mechanical.
fn mechanical_chunk(diff: &ParsedDiff, routes: &[FileRoute]) -> Option<DiffChunk> {
    let mut out = String::new();
    let mut any = false;
    for (index, file) in diff.files.iter().enumerate() {
        if matches!(routes.get(index), Some(FileRoute::Mechanical)) {
            any = true;
            out.push_str(&file.header);
            for hunk in &file.hunks {
                out.push_str(&hunk.raw);
            }
        }
    }
    any.then(|| DiffChunk {
        title: "Non-code changes".to_owned(),
        diff: out,
        // Mechanical files never reach the LLM pass: their text hunks have
        // no ids, and there are no markers.
        hunk_ids: Vec::new(),
        test_hunks: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;
    use crate::analysis::{Candidate, HunkRef};
    use crate::llm::{LlmChunk, LlmError};
    use crate::parse::{HunkSpan, ParsedFile, ParsedHunk};
    use crate::progress::NoopObserver;

    /// Canned-response mock: scripted answers, every history recorded.
    struct ScriptedLlm {
        answers: VecDeque<Result<LlmChunking, LlmError>>,
        calls: Vec<Vec<Message>>,
    }

    impl ScriptedLlm {
        fn new(answers: Vec<Result<LlmChunking, LlmError>>) -> Self {
            Self {
                answers: answers.into(),
                calls: Vec::new(),
            }
        }

        /// The history of the last call.
        fn last_call(&self) -> &[Message] {
            self.calls.last().map_or(&[], Vec::as_slice)
        }

        /// The new user turn of the last call: its last message.
        fn last_turn(&self) -> Option<&str> {
            match self.last_call().last() {
                Some(Message::User(text)) => Some(text),
                Some(Message::Assistant(_)) | None => None,
            }
        }
    }

    // The mock body is synchronous by design; the trait shape dictates
    // `async`.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    impl LlmClient for ScriptedLlm {
        async fn complete(&mut self, messages: &[Message]) -> Result<LlmChunking, LlmError> {
            self.calls.push(messages.to_vec());
            self.answers
                .pop_front()
                .expect("no canned answer left for the call")
        }
    }

    fn chunk(hunks: Vec<usize>, title: &str) -> LlmChunk {
        chunk_with_tests(hunks, Vec::new(), title)
    }

    fn chunk_with_tests(hunks: Vec<usize>, test_hunks: Vec<usize>, title: &str) -> LlmChunk {
        LlmChunk {
            hunks,
            test_hunks,
            title: title.to_owned(),
        }
    }

    fn candidate(hunks: &[(usize, &str)], links: Vec<Link>) -> Candidate {
        Candidate {
            hunks: hunks
                .iter()
                .map(|(id, path)| HunkRef {
                    id: *id,
                    path: (*path).to_owned(),
                    span: HunkSpan {
                        old_start: 1,
                        old_lines: 1,
                        new_start: 1,
                        new_lines: 1,
                    },
                    symbols: Vec::new(),
                })
                .collect(),
            links,
        }
    }

    fn file(path: &str, header: &str, hunks: Vec<(usize, &str)>) -> ParsedFile {
        ParsedFile {
            deleted: false,
            path: path.to_owned(),
            binary: false,
            header: header.to_owned(),
            hunks: hunks
                .into_iter()
                .map(|(id, raw)| ParsedHunk {
                    id,
                    span: HunkSpan {
                        old_start: 1,
                        old_lines: 1,
                        new_start: 1,
                        new_lines: 1,
                    },
                    lines: Vec::new(),
                    raw: raw.to_owned(),
                })
                .collect(),
        }
    }

    #[test]
    fn coverage_flags_missing_and_duplicated_ids() {
        let analysis = Analysis {
            candidates: vec![candidate(
                &[(0, "a.rs"), (1, "a.rs"), (2, "b.rs")],
                Vec::new(),
            )],
        };
        let universe = Universe::new(&analysis);

        let chunking = LlmChunking {
            chunks: vec![chunk(vec![0, 0], "Dup"), chunk(vec![1], "One")],
        };
        let violations = coverage_violations(&chunking, &universe);
        assert_eq!(violations.missing, vec![2]);
        assert_eq!(violations.duplicated, vec![0]);

        // Full coverage: no violations.
        let chunking = LlmChunking {
            chunks: vec![chunk(vec![0, 1], "AB"), chunk(vec![2], "C")],
        };
        assert!(coverage_violations(&chunking, &universe).is_empty());
    }

    #[test]
    fn repair_prefers_first_occurrence_and_component_mates() {
        // Components: {0, 1} in a.rs, standalones 2 (b.rs), 3 (c.rs),
        // 5 (d.rs).
        let analysis = Analysis {
            candidates: vec![
                candidate(&[(0, "a.rs"), (1, "a.rs")], Vec::new()),
                candidate(&[(2, "b.rs")], Vec::new()),
                candidate(&[(3, "c.rs")], Vec::new()),
                candidate(&[(5, "d.rs")], Vec::new()),
            ],
        };
        let universe = Universe::new(&analysis);

        // 0 claimed by both chunks (first wins), 1 and 5 missing.
        let chunking = LlmChunking {
            chunks: vec![chunk(vec![0, 2], "X"), chunk(vec![0, 3], "Y")],
        };
        let repaired = repair(&chunking, &universe);

        // X keeps 0 and 2 and gains 1 (its component-mate); Y loses the
        // duplicate 0 and keeps 3; 5's whole component was dropped, so it
        // forms its own chunk titled with its file.
        assert_eq!(
            repaired.chunks,
            vec![
                chunk(vec![0, 1, 2], "X"),
                chunk(vec![3], "Y"),
                chunk(vec![5], "d.rs"),
            ]
        );
    }

    #[tokio::test]
    async fn coverage_passes_through_a_valid_answer() {
        let analysis = Analysis {
            candidates: vec![candidate(&[(0, "a.rs"), (1, "b.rs")], Vec::new())],
        };
        let universe = Universe::new(&analysis);
        let mut client = ScriptedLlm::new(Vec::new());
        let mut conversation = Vec::new();
        let chunking = LlmChunking {
            chunks: vec![chunk(vec![0], "A"), chunk(vec![1], "B")],
        };

        let result = ensure_coverage(
            chunking.clone(),
            &universe,
            &mut conversation,
            &mut client,
            &NoopObserver,
        )
        .await
        .expect("pass");

        assert_eq!(result, chunking);
        assert_eq!(client.calls.len(), 0, "a valid answer needs no re-prompt");
        assert_eq!(
            conversation,
            Vec::<Message>::new(),
            "no turn appended for a valid answer"
        );
    }

    #[tokio::test]
    async fn coverage_re_prompts_once_listing_the_violations() {
        let analysis = Analysis {
            candidates: vec![candidate(&[(0, "a.rs"), (1, "b.rs")], Vec::new())],
        };
        let universe = Universe::new(&analysis);
        let mut client = ScriptedLlm::new(vec![
            // The re-prompt covers both hunks.
            Ok(LlmChunking {
                chunks: vec![chunk(vec![0], "A"), chunk(vec![1], "B")],
            }),
        ]);
        // The conversation as it stands: the summaries turn and the bad
        // answer — the violation turn corrects it in context.
        let mut conversation = vec![
            Message::User("Candidate 0\n  hunks:\n    #0 a.rs:1-1".to_owned()),
            Message::Assistant(r#"{"chunks":[{"hunks":[0],"title":"A"}]}"#.to_owned()),
        ];

        // The first answer drops hunk 1.
        let result = ensure_coverage(
            LlmChunking {
                chunks: vec![chunk(vec![0], "A")],
            },
            &universe,
            &mut conversation,
            &mut client,
            &NoopObserver,
        )
        .await
        .expect("re-prompt");

        assert_eq!(result.chunks.len(), 2);
        assert_eq!(client.calls.len(), 1);
        // The whole history went out; the new turn lists the violations.
        let turn = client.last_turn().expect("the re-prompt turn");
        assert!(turn.contains("Missing hunk ids: #1"), "{turn}");
        assert!(!turn.contains("Candidate 0"), "no rebuild: {turn}");
        // The conversation grew: violation turn + the retry's answer.
        assert_eq!(conversation.len(), 4);
    }

    #[tokio::test]
    async fn coverage_falls_back_when_the_re_prompt_is_still_invalid() {
        let analysis = Analysis {
            candidates: vec![candidate(&[(0, "a.rs"), (1, "a.rs")], Vec::new())],
        };
        let universe = Universe::new(&analysis);
        let mut client = ScriptedLlm::new(vec![
            // The re-prompt still drops 1, and now duplicates 0.
            Ok(LlmChunking {
                chunks: vec![chunk(vec![0, 0], "A")],
            }),
        ]);
        let mut conversation = Vec::new();

        let result = ensure_coverage(
            LlmChunking {
                chunks: vec![chunk(vec![0], "A")],
            },
            &universe,
            &mut conversation,
            &mut client,
            &NoopObserver,
        )
        .await
        .expect("fallback");

        // First-wins dedup, then 1 joins the chunk holding its component-mate.
        assert_eq!(result.chunks, vec![chunk(vec![0, 1], "A")]);
        assert_eq!(client.calls.len(), 1, "exactly one re-prompt");
    }

    /// A candidate whose hunks carry explicit changed-line counts — the
    /// review-size signal needs more than the default single line per side.
    fn sized_candidate(hunks: &[(usize, &str, usize)]) -> Candidate {
        Candidate {
            hunks: hunks
                .iter()
                .map(|(id, path, lines)| HunkRef {
                    id: *id,
                    path: (*path).to_owned(),
                    span: HunkSpan {
                        old_start: 1,
                        old_lines: *lines / 2,
                        new_start: 1,
                        new_lines: *lines - *lines / 2,
                    },
                    symbols: Vec::new(),
                })
                .collect(),
            links: Vec::new(),
        }
    }

    #[test]
    fn oversize_flags_chunks_over_the_review_limits() {
        // Twelve standalone hunks, two changed lines each: over the hunk
        // limit but far under the line limit.
        let hunks: Vec<(usize, &str, usize)> = (0..12).map(|id| (id, "a.rs", 2)).collect();
        let analysis = Analysis {
            candidates: vec![sized_candidate(&hunks)],
        };
        let universe = Universe::new(&analysis);

        let all_together = LlmChunking {
            chunks: vec![chunk((0..12).collect(), "The whole area")],
        };
        let oversize = oversize_chunks(&all_together, &universe);
        assert_eq!(oversize.len(), 1);
        assert_eq!(oversize[0].title, "The whole area");
        assert_eq!(oversize[0].hunks, 12);
        assert_eq!(oversize[0].lines, 24);

        // Split below the limit: nothing flagged.
        let split = LlmChunking {
            chunks: vec![
                chunk((0..6).collect(), "First half"),
                chunk((6..12).collect(), "Second half"),
            ],
        };
        assert_eq!(oversize_chunks(&split, &universe), Vec::<Oversize>::new());
    }

    #[test]
    fn oversize_flags_line_heavy_chunks_too() {
        // Three hunks, 450 changed lines: under the hunk limit, over the
        // line limit.
        let hunks = vec![(0, "big.rs", 150), (1, "big.rs", 150), (2, "big.rs", 150)];
        let analysis = Analysis {
            candidates: vec![sized_candidate(&hunks)],
        };
        let universe = Universe::new(&analysis);

        let chunking = LlmChunking {
            chunks: vec![chunk(vec![0, 1, 2], "One big change")],
        };
        let oversize = oversize_chunks(&chunking, &universe);
        assert_eq!(oversize.len(), 1);
        assert_eq!(oversize[0].hunks, 3);
        assert_eq!(oversize[0].files, 1);
        assert_eq!(oversize[0].lines, 450);
    }

    #[tokio::test]
    async fn reviewable_answers_pass_without_a_call() {
        let analysis = Analysis {
            candidates: vec![sized_candidate(&[(0, "a.rs", 2), (1, "b.rs", 2)])],
        };
        let universe = Universe::new(&analysis);
        let mut client = ScriptedLlm::new(Vec::new());
        let mut conversation = Vec::new();
        let chunking = LlmChunking {
            chunks: vec![chunk(vec![0], "A"), chunk(vec![1], "B")],
        };

        let result = ensure_reviewable(
            chunking.clone(),
            &universe,
            &mut conversation,
            &mut client,
            &NoopObserver,
        )
        .await
        .expect("pass");

        assert_eq!(result, chunking);
        assert!(
            client.calls.is_empty(),
            "a reviewable answer needs no re-prompt"
        );
    }

    #[tokio::test]
    async fn coarse_answers_get_one_chance_to_split() {
        let hunks: Vec<(usize, &str, usize)> = (0..12).map(|id| (id, "a.rs", 2)).collect();
        let analysis = Analysis {
            candidates: vec![sized_candidate(&hunks)],
        };
        let universe = Universe::new(&analysis);
        let mut client = ScriptedLlm::new(vec![Ok(LlmChunking {
            chunks: vec![
                chunk((0..6).collect(), "First half"),
                chunk((6..12).collect(), "Second half"),
            ],
        })]);
        let mut conversation = Vec::new();

        let result = ensure_reviewable(
            LlmChunking {
                chunks: vec![chunk((0..12).collect(), "The whole area")],
            },
            &universe,
            &mut conversation,
            &mut client,
            &NoopObserver,
        )
        .await
        .expect("split");

        assert_eq!(result.chunks.len(), 2);
        assert_eq!(client.calls.len(), 1);
        let turn = client.last_turn().expect("the split turn");
        assert!(turn.contains("\"The whole area\""), "{turn}");
        assert!(turn.contains("12 hunks"), "{turn}");
    }

    #[tokio::test]
    async fn a_retry_that_does_not_improve_loses() {
        let hunks: Vec<(usize, &str, usize)> = (0..12).map(|id| (id, "a.rs", 2)).collect();
        let analysis = Analysis {
            candidates: vec![sized_candidate(&hunks)],
        };
        let universe = Universe::new(&analysis);
        let mut client = ScriptedLlm::new(vec![Ok(LlmChunking {
            // Same single area-sized chunk, differently titled.
            chunks: vec![chunk((0..12).collect(), "Area, split in spirit")],
        })]);
        let mut conversation = Vec::new();

        let first = LlmChunking {
            chunks: vec![chunk((0..12).collect(), "The whole area")],
        };
        let result = ensure_reviewable(
            first.clone(),
            &universe,
            &mut conversation,
            &mut client,
            &NoopObserver,
        )
        .await
        .expect("keep");

        assert_eq!(result, first, "a retry with the same count loses");
    }

    #[tokio::test]
    async fn an_invalid_retry_is_repaired_before_it_is_compared() {
        let hunks: Vec<(usize, &str, usize)> = (0..12).map(|id| (id, "a.rs", 2)).collect();
        let analysis = Analysis {
            candidates: vec![sized_candidate(&hunks)],
        };
        let universe = Universe::new(&analysis);
        let mut client = ScriptedLlm::new(vec![Ok(LlmChunking {
            // Splits below the limit but drops hunks 0 and 11.
            chunks: vec![
                chunk((1..5).collect(), "First"),
                chunk((5..11).collect(), "Second"),
            ],
        })]);
        let mut conversation = Vec::new();

        let result = ensure_reviewable(
            LlmChunking {
                chunks: vec![chunk((0..12).collect(), "The whole area")],
            },
            &universe,
            &mut conversation,
            &mut client,
            &NoopObserver,
        )
        .await
        .expect("repair");

        // Coverage repaired (the dropped hunks rejoin), and the split wins.
        assert_eq!(result.chunks.len(), 2);
        assert_eq!(oversize_chunks(&result, &universe), Vec::<Oversize>::new());
        let violations = coverage_violations(&result, &universe);
        assert!(violations.is_empty(), "{violations:?}");
    }

    #[test]
    fn cyclic_chunks_merge_deterministically() {
        let assignments = LlmChunking {
            chunks: vec![
                chunk(vec![0], "First"),
                chunk(vec![2], "Second"),
                chunk(vec![1], "Third"),
            ],
        };
        // 0 ↔ 2 is a cycle; 1 is standalone.
        let links = vec![link(0, 2), link(2, 0)];

        let ordered = order_chunks(&assignments, &links);

        assert_eq!(ordered.len(), 2);
        // The cycle merges: union of hunks, combined title, earliest origin.
        assert_eq!(ordered[0].hunks, vec![0, 2]);
        assert_eq!(ordered[0].title, "First, Second");
        assert_eq!(ordered[0].origin, 0);
        assert_eq!(ordered[1].hunks, vec![1]);
    }

    #[test]
    fn within_chunk_references_do_not_merge_anything() {
        let assignments = LlmChunking {
            chunks: vec![chunk(vec![0, 1], "Together")],
        };
        // Mutual references inside one chunk: already together, no cycle to
        // merge across chunks.
        let links = vec![link(0, 1), link(1, 0)];

        let ordered = order_chunks(&assignments, &links);

        assert_eq!(ordered.len(), 1);
        assert_eq!(ordered[0].hunks, vec![0, 1]);
        assert_eq!(ordered[0].title, "Together");
    }

    #[test]
    fn topological_order_beats_the_proposed_one() {
        // The chunk calling hunk 0's symbol proposed first; the dependency
        // puts the defining chunk ahead of it (the proposed order is advisory).
        let assignments = LlmChunking {
            chunks: vec![chunk(vec![2], "Call"), chunk(vec![0, 1], "Define")],
        };
        let links = vec![link(2, 0)];

        let ordered = order_chunks(&assignments, &links);

        assert_eq!(
            ordered
                .iter()
                .map(|chunk| chunk.title.as_str())
                .collect::<Vec<_>>(),
            ["Define", "Call"]
        );
    }

    #[test]
    fn reconstruct_is_verbatim_and_splits_files_per_chunk() {
        let diff = ParsedDiff {
            files: vec![
                file(
                    "src/a.rs",
                    "diff --git a/src/a.rs b/src/a.rs\n--- a/src/a.rs\n+++ b/src/a.rs\n",
                    vec![(0, "@@ -1 +1 @@\n-a\n+b\n"), (1, "@@ -5 +5 @@\n-c\n+d\n")],
                ),
                file(
                    "src/b.rs",
                    "diff --git a/src/b.rs b/src/b.rs\n--- a/src/b.rs\n+++ b/src/b.rs\n",
                    vec![(2, "@@ -1 +1 @@\n-e\n+f\n")],
                ),
            ],
        };
        let index = hunk_index(&diff);

        // Hunks in proposal order come back in diff order.
        assert_eq!(
            reconstruct(&[1, 0], &index, &diff),
            "diff --git a/src/a.rs b/src/a.rs\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1 +1 @@\n-a\n+b\n@@ -5 +5 @@\n-c\n+d\n"
        );
        // A file split across chunks carries its header in each — both stay
        // valid, applyable patches.
        assert_eq!(
            reconstruct(&[0], &index, &diff),
            "diff --git a/src/a.rs b/src/a.rs\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1 +1 @@\n-a\n+b\n"
        );
        assert_eq!(
            reconstruct(&[2], &index, &diff),
            "diff --git a/src/b.rs b/src/b.rs\n--- a/src/b.rs\n+++ b/src/b.rs\n@@ -1 +1 @@\n-e\n+f\n"
        );
    }

    #[test]
    fn mechanical_chunk_collects_mechanical_files() {
        let diff = ParsedDiff {
            files: vec![
                file("src/a.rs", "header-a\n", vec![(0, "raw-a\n")]),
                file("README.md", "header-md\n", Vec::new()),
            ],
        };
        let routes = vec![
            FileRoute::Analyzed {
                entry: 0,
                root: "/repo".into(),
            },
            FileRoute::Mechanical,
        ];

        let mechanical = mechanical_chunk(&diff, &routes).expect("mechanical exists");
        assert_eq!(mechanical.title, "Non-code changes");
        assert_eq!(mechanical.diff, "header-md\n");

        // Nothing mechanical → no chunk.
        let routes = vec![
            FileRoute::Analyzed {
                entry: 0,
                root: "/repo".into(),
            },
            FileRoute::Deletion,
        ];
        assert!(mechanical_chunk(&diff, &routes).is_none());
    }

    #[test]
    fn build_stack_orders_chunks_and_appends_the_mechanical_chunk() {
        let diff = ParsedDiff {
            files: vec![
                file(
                    "src/a.rs",
                    "header-a\n",
                    vec![(0, "raw-0\n"), (1, "raw-1\n")],
                ),
                file("src/b.rs", "header-b\n", vec![(2, "raw-2\n")]),
                file("README.md", "header-md\n", Vec::new()),
            ],
        };
        let analysis = Analysis {
            candidates: vec![
                candidate(&[(0, "src/a.rs"), (2, "src/b.rs")], vec![link(2, 0)]),
                candidate(&[(1, "src/a.rs")], Vec::new()),
            ],
        };
        let routes = vec![
            FileRoute::Analyzed {
                entry: 0,
                root: "/repo".into(),
            },
            FileRoute::Analyzed {
                entry: 0,
                root: "/repo".into(),
            },
            FileRoute::Mechanical,
        ];
        // The LLM proposed "Call" first — the dependency puts "Define"
        // ahead of it.
        let assignments = LlmChunking {
            chunks: vec![chunk(vec![2], "Call"), chunk(vec![0, 1], "Define")],
        };

        let stack = build_stack(&assignments, &analysis, &diff, &routes);

        assert_eq!(
            stack
                .iter()
                .map(|chunk| chunk.title.as_str())
                .collect::<Vec<_>>(),
            ["Define", "Call", "Non-code changes"]
        );
        assert_eq!(stack[0].diff, "header-a\nraw-0\nraw-1\n");
        assert_eq!(stack[0].hunk_ids, vec![0, 1]);
        assert_eq!(stack[1].diff, "header-b\nraw-2\n");
        assert_eq!(stack[1].hunk_ids, vec![2]);
        assert_eq!(stack[2].diff, "header-md\n");
        assert_eq!(
            stack[2].hunk_ids,
            Vec::<usize>::new(),
            "mechanical hunks have no ids"
        );
    }

    #[test]
    fn test_markers_ride_to_the_output() {
        let diff = ParsedDiff {
            files: vec![file(
                "src/a.rs",
                "header-a\n",
                vec![(0, "raw-0\n"), (1, "raw-1\n")],
            )],
        };
        let analysis = Analysis {
            candidates: vec![candidate(&[(0, "src/a.rs"), (1, "src/a.rs")], Vec::new())],
        };
        let routes = vec![FileRoute::Analyzed {
            entry: 0,
            root: "/repo".into(),
        }];
        // Hunk 1 is a test change inside the chunk.
        let assignments = LlmChunking {
            chunks: vec![chunk_with_tests(vec![0, 1], vec![1], "Mixed")],
        };

        let stack = build_stack(&assignments, &analysis, &diff, &routes);

        assert_eq!(stack.len(), 1);
        assert_eq!(stack[0].test_hunks, vec![1]);
        assert_eq!(stack[0].hunk_ids, vec![0, 1], "ids align with diff order");
    }

    #[test]
    fn markers_for_foreign_ids_are_dropped() {
        let assignments = LlmChunking {
            chunks: vec![chunk_with_tests(vec![0, 1], vec![1, 7, 99], "Mixed")],
        };

        let ordered = order_chunks(&assignments, &[]);

        assert_eq!(ordered.len(), 1);
        assert_eq!(
            ordered[0].test_hunks,
            vec![1],
            "ids outside the chunk's hunks carry no meaning"
        );
    }

    #[test]
    fn cycle_merge_unions_the_markers() {
        let assignments = LlmChunking {
            chunks: vec![
                chunk_with_tests(vec![0], vec![0], "First"),
                chunk(vec![2], "Second"),
                chunk_with_tests(vec![1], vec![1], "Third"),
            ],
        };
        // 0 ↔ 2 is a cycle; 1 is standalone.
        let links = vec![link(0, 2), link(2, 0)];

        let ordered = order_chunks(&assignments, &links);

        assert_eq!(ordered.len(), 2);
        assert_eq!(
            ordered[0].test_hunks,
            vec![0],
            "the merged chunk keeps the markers"
        );
        assert_eq!(ordered[1].hunks, vec![1]);
        assert_eq!(ordered[1].test_hunks, vec![1]);
    }

    #[test]
    fn repair_keeps_the_markers() {
        let analysis = Analysis {
            candidates: vec![candidate(&[(0, "a.rs")], Vec::new())],
        };
        let universe = Universe::new(&analysis);

        // Chunk X claims 0 and 2 — 2 is not in the diff and drops out; the
        // marker on 0 rides along.
        let chunking = LlmChunking {
            chunks: vec![chunk_with_tests(vec![0, 2], vec![0], "X")],
        };
        let repaired = repair(&chunking, &universe);

        assert_eq!(repaired.chunks.len(), 1);
        assert_eq!(repaired.chunks[0].hunks, vec![0]);
        assert_eq!(repaired.chunks[0].test_hunks, vec![0]);
    }

    fn link(from: usize, to: usize) -> Link {
        Link {
            from,
            to,
            symbol: None,
            symbol_file: None,
        }
    }
}
