//! Structural analysis: resolve hunks against language servers, build the
//! hunk dependency graph, and emit its connected components as candidates.
//!
//! Per queryable hunk:
//! - inserted lines map to the innermost enclosing `documentSymbol` — the
//!   hunk's touched symbols;
//! - `references` on each touched symbol link the symbol's hunk to whichever
//!   hunk's new-side span contains a reference location;
//! - inserted lines without an enclosing symbol (module-level statements)
//!   fall back to `definition`.
//!
//! Whole-file deletions and pure-deletion hunks are never queried — no
//! post-change content exists to resolve against — they enter as standalone
//! candidates. Mechanical files are excluded entirely.
//!
//! Failure policy: a server that fails to start — missing binary, crash
//! during the handshake, readiness past the fallback — costs that group's
//! structural analysis and keeps the run going: its hunks stand alone as
//! candidates, because most users won't have every configured server
//! installed. Transient single-query failures cost the edge plus a warning;
//! a dead stream mid-run still propagates — callers hard-fail, because a
//! stack assembled from fiction is worse than none.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use lsp_types::{Location, Position, Range, SymbolInformation, SymbolKind, Uri};
use serde::{Deserialize, Serialize};
use tokio::task::JoinSet;

use crate::config::RediffConfig;
use crate::error::RediffError;
use crate::lsp::{LspClient, LspServer, path_to_uri, uri_to_path};
use crate::parse::{HunkLine, HunkSpan, ParsedDiff, ParsedHunk};
use crate::progress::{SplitEvent, SplitObserver, SplitStage};
use crate::routing::{self, FileRoute};

/// Repo-relative path → `(hunk id, new_start, new_end exclusive)`, 1-based
/// lines. Maps server-reported locations back to hunks.
type SpanIndex = HashMap<String, Vec<(usize, usize, usize)>>;

/// The grouped analysis the summaries and finalization consume.
///
/// The serde derives exist for the CLI's cache, which stores the analysis
/// next to the split so a re-prompt skips the language servers entirely.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Analysis {
    /// Connected components of the hunk dependency graph, ordered by lowest
    /// hunk id. Every analyzed hunk lands in exactly one candidate —
    /// standalones included.
    pub candidates: Vec<Candidate>,
}

/// One connected component: a candidate set of changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Candidate {
    /// The candidate's hunks, sorted by id.
    pub hunks: Vec<HunkRef>,
    /// Dependency edges inside the candidate, sorted by `(from, to)`.
    pub links: Vec<Link>,
}

/// A hunk reference inside a candidate — carries everything the summary
/// renderer needs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HunkRef {
    pub id: usize,
    /// Repo-relative path of the hunk's file (new side).
    pub path: String,
    /// The hunk's line ranges on both sides — a pure deletion's only lines
    /// are its old-side range; its new-side range is empty.
    pub span: HunkSpan,
    /// Symbols the hunk touches, in deterministic order. Empty for hunks
    /// that are never queried.
    pub symbols: Vec<TouchedSymbol>,
}

/// A symbol a hunk touches, classified for summary rendering.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TouchedSymbol {
    pub name: String,
    pub kind: SymbolKind,
    /// True when the symbol's whole range is newly inserted by the hunk —
    /// the hunk added it; false when it modified pre-existing code.
    pub added: bool,
}

/// `from` depends on `to` through `symbol` — the rendering input for link
/// lines (`#8, #9 -> #7 (validate_user defined in validation.rs)`).
///
/// The order/identity derives serve the dedupe pass: links are collected
/// unsorted, then reduced to unique ones in a deterministic order.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Link {
    pub from: usize,
    pub to: usize,
    /// Name of the shared symbol, when known.
    pub symbol: Option<String>,
    /// Repo-relative path of the `to` file — where `symbol` is defined.
    pub symbol_file: Option<String>,
}

/// Per-hunk facts the analysis needs.
#[derive(Debug, Clone)]
struct HunkInfo {
    id: usize,
    /// Repo-relative path (new side).
    path: String,
    /// The hunk's line ranges on both sides.
    span: HunkSpan,
    /// `(1-based new-side line, line content)` for inserted lines — the
    /// positions per-line resolution queries. Empty for pure deletions.
    inserts: Vec<(usize, String)>,
    /// Whether the hunk may be queried at all.
    queryable: bool,
    /// Symbols the hunk touches, classified for summaries. Filled during
    /// resolution; empty for hunks never queried.
    symbols: Vec<TouchedSymbol>,
}

/// Run the structural analysis: one language server per `(entry, root)`
/// group — each group is a spawned task, so the servers index
/// concurrently — resolve every analyzed hunk, and emit the graph's
/// connected components.
pub async fn analyze(
    config: &RediffConfig,
    diff: &ParsedDiff,
    routes: &[FileRoute],
    repo: &Path,
    observer: Arc<dyn SplitObserver>,
) -> Result<Analysis, RediffError> {
    // --no-lsp: no servers at all — every hunk becomes a standalone
    // candidate and the LLM groups on file/line structure alone.
    if config.no_lsp {
        tracing::info!("LSP disabled — hunks stand alone, no servers started");
        let (hunks, _) = build_hunk_table(diff, routes);
        return Ok(Analysis {
            candidates: build_candidates(&hunks, &[]),
        });
    }

    // Canonicalize once: servers report `file://` URIs derived from their
    // canonicalized working directory (the OS `getcwd` resolves `..` and
    // symlinks), so every repo-relative comparison must line up with that.
    let repo = tokio::fs::canonicalize(repo).await.map_err(|err| {
        RediffError::Git(format!("cannot access repo `{}`: {err}", repo.display()))
    })?;

    let (mut hunks, spans) = build_hunk_table(diff, routes);
    let spans = Arc::new(spans);

    // One spawned task per group: the servers are separate processes, so
    // the groups index concurrently. Tasks own their plans — the hunk
    // table is only touched once the results merge back in. The progress
    // counter and observer ride along with every group: each file that
    // resolves ticks the shared counter, so the UI's `done/total` counts
    // the whole analysis across all groups.
    let plans = plan_groups(config, diff, routes, &hunks, &spans, &repo);
    let total = plans.iter().map(|plan| plan.files.len()).sum();
    let counter = Arc::new(AtomicUsize::new(0));
    let mut join_set = JoinSet::new();
    for plan in plans {
        join_set.spawn(resolve_group(
            plan,
            Arc::clone(&observer),
            Arc::clone(&counter),
            total,
        ));
    }

    // Drain as groups finish. Startup failures already degraded inside
    // `resolve_group`; a failure reaching here is mid-run — the remaining
    // tasks are cancelled and their servers die with them (`kill_on_drop`);
    // a stack assembled from fiction is worse than none. Groups contribute
    // disjoint hunk indices and independent link lists, so the merge can't
    // clash.
    let mut links: Vec<Link> = Vec::new();
    join_all(&mut join_set, "language-server task", |output| {
        links.extend(output.edges);
        for (index, symbols) in output.touched {
            hunks[index].symbols = symbols;
        }
    })
    .await?;

    Ok(Analysis {
        candidates: build_candidates(&hunks, &dedupe_links(links)),
    })
}

/// Drain a task set to completion: fold every task's result through
/// `merge`. The first failure decides the run — the remaining tasks are
/// cancelled with it — and a panicking task surfaces as an error labelled
/// `what`.
async fn join_all<T: 'static>(
    join_set: &mut JoinSet<Result<T, RediffError>>,
    what: &str,
    mut merge: impl FnMut(T),
) -> Result<(), RediffError> {
    let mut failure: Option<RediffError> = None;
    while let Some(joined) = join_set.join_next().await {
        match joined {
            Ok(Ok(value)) => merge(value),
            Ok(Err(err)) => {
                if failure.is_none() {
                    failure = Some(err);
                    join_set.abort_all();
                }
            }
            Err(err) => {
                // A panicking task — the first failure decides the run.
                if failure.is_none() {
                    failure = Some(RediffError::Lsp(format!("{what} failed: {err}")));
                    join_set.abort_all();
                }
            }
        }
    }
    failure.map_or(Ok(()), Err)
}

/// Group analyzed file indices by `(entry, root)` — one server per group.
fn group_analyzed_files(routes: &[FileRoute]) -> BTreeMap<(usize, std::path::PathBuf), Vec<usize>> {
    let mut groups: BTreeMap<(usize, std::path::PathBuf), Vec<usize>> = BTreeMap::new();
    for (index, route) in routes.iter().enumerate() {
        if let FileRoute::Analyzed { entry, root } = route {
            groups
                .entry((*entry, root.clone()))
                .or_default()
                .push(index);
        }
    }
    groups
}

/// One group's work order: everything its spawned task needs, owned —
/// servers are separate processes running concurrently, so a task borrows
/// nothing from `analyze`'s locals.
struct GroupPlan {
    /// The server command, cloned from the config.
    cmd: Vec<String>,
    /// The group's root directory.
    root: PathBuf,
    /// The canonicalized repo root.
    repo: PathBuf,
    /// The hunk span index, shared read-only via one `Arc` handle.
    spans: Arc<SpanIndex>,
    /// The group's files, in diff order.
    files: Vec<FilePlan>,
}

/// One file of a group: its path and its queryable hunks, cloned out of
/// the hunk table.
struct FilePlan {
    /// Repo-relative path (new side).
    path: String,
    /// The server's expected `languageId` for the file's extension — the
    /// entry's `language_ids` map decides. `None`: the server reads the
    /// tree itself and rediff never `didOpen`s.
    language_id: Option<String>,
    /// The file's queryable hunks: `(index in the caller's hunk table,
    /// hunk)` — the index is where the hunk's touched symbols land after
    /// the join.
    hunks: Vec<(usize, HunkInfo)>,
}

/// What one group's — or one file's — run contributes to the merged
/// analysis. The default is the degraded shape: no links, no symbols — the
/// hunks stand alone as candidates.
#[derive(Default)]
struct GroupOutput {
    /// The dependency links its files produced.
    edges: Vec<Link>,
    /// Its hunks' touched symbols, keyed by hunk-table index.
    touched: Vec<(usize, Vec<TouchedSymbol>)>,
}

/// Build one [`GroupPlan`] per `(entry, root)` group, in deterministic
/// group order.
fn plan_groups(
    config: &RediffConfig,
    diff: &ParsedDiff,
    routes: &[FileRoute],
    hunks: &[HunkInfo],
    spans: &Arc<SpanIndex>,
    repo: &Path,
) -> Vec<GroupPlan> {
    group_analyzed_files(routes)
        .into_iter()
        .map(|((entry, root), file_indices)| {
            let entry_config = &config.lsp[entry];
            GroupPlan {
                cmd: entry_config.cmd.clone(),
                root,
                repo: repo.to_path_buf(),
                spans: Arc::clone(spans),
                files: file_indices
                    .iter()
                    .map(|&file_index| {
                        let path = diff.files[file_index].path.clone();
                        FilePlan {
                            path: path.clone(),
                            language_id: routing::extension_of(&path)
                                .and_then(|ext| entry_config.language_ids.get(ext))
                                .cloned(),
                            hunks: queryable_hunks(hunks, &path),
                        }
                    })
                    .collect(),
            }
        })
        .collect()
}

/// The queryable hunks of one file, cloned from the hunk table with
/// their indices: what a group task resolves.
fn queryable_hunks(hunks: &[HunkInfo], path: &str) -> Vec<(usize, HunkInfo)> {
    hunks
        .iter()
        .enumerate()
        .filter(|(_, hunk)| hunk.path == path && hunk.queryable)
        .map(|(index, hunk)| (index, hunk.clone()))
        .collect()
}

/// One group's full run: spawn its server, wait for readiness, resolve
/// its files against it, shut the server down. A startup failure — missing
/// binary, crash, readiness timeout — degrades the group to standalone
/// candidates with a warning instead of failing the run; a stream that
/// dies mid-analysis still propagates. Spawned per group — the servers are
/// separate processes, so groups index concurrently; the files of one group
/// resolve in parallel too — the client pipelines requests, so a file's
/// queries interleave with its siblings' instead of queueing behind them.
async fn resolve_group(
    plan: GroupPlan,
    observer: Arc<dyn SplitObserver>,
    counter: Arc<AtomicUsize>,
    total: usize,
) -> Result<GroupOutput, RediffError> {
    tracing::info!(
        server = %plan.cmd.join(" "),
        root = %plan.root.display(),
        files = plan.files.len(),
        "starting language server"
    );
    let started = Instant::now();
    // Startup is best-effort by design: a server nobody installed must not
    // kill the run — the group's hunks stand alone and the rest proceeds.
    // The progress line hears about it either way: the degraded path is
    // exactly the kind of wait worth naming.
    let server = match LspServer::spawn(&plan.cmd, &plan.root).await {
        Ok(server) => Arc::new(server),
        Err(err) => {
            tracing::warn!(
                server = %plan.cmd.join(" "),
                root = %plan.root.display(),
                "language server failed to start — its files stand alone: {err}"
            );
            observer.on_event(&SplitEvent::Note(format!(
                "{} failed to start — its files stand alone",
                plan.cmd.join(" ")
            )));
            return Ok(GroupOutput::default());
        }
    };
    if let Err(err) = server.wait_ready().await {
        tracing::warn!(
            server = %plan.cmd.join(" "),
            root = %plan.root.display(),
            "language server never became ready — its files stand alone: {err}"
        );
        observer.on_event(&SplitEvent::Note(format!(
            "{} never became ready — its files stand alone",
            plan.cmd.join(" ")
        )));
        server.shutdown().await;
        return Ok(GroupOutput::default());
    }
    tracing::info!(
        server = %plan.cmd.join(" "),
        ready_ms = started.elapsed().as_millis(),
        "language server ready"
    );
    observer.on_event(&SplitEvent::Note(format!(
        "{} is ready",
        plan.cmd.join(" ")
    )));

    // One task per file: each owns its file's plan and returns what it
    // found; the group merges the findings once every file lands. Each
    // tick rides the shared counter and observer — concurrent groups all
    // feed the one progress line.
    let spans = Arc::clone(&plan.spans);
    let repo = plan.repo.clone();
    let mut join_set = JoinSet::new();
    for (position, file) in plan.files.into_iter().enumerate() {
        let server = Arc::clone(&server);
        let spans = Arc::clone(&spans);
        let repo = repo.clone();
        let observer = Arc::clone(&observer);
        let counter = Arc::clone(&counter);
        join_set.spawn(async move {
            tracing::info!(
                file = %file.path,
                index = position + 1,
                total,
                "indexing file"
            );
            let started = Instant::now();
            let output = resolve_file(&*server, &file, &spans, &repo).await?;
            tracing::debug!(
                file = %file.path,
                ms = started.elapsed().as_millis(),
                "hunks resolved"
            );
            let done = counter.fetch_add(1, Ordering::Relaxed) + 1;
            observer.on_event(&SplitEvent::Item {
                stage: SplitStage::Analyzing,
                done,
                total,
            });
            Ok::<_, RediffError>(output)
        });
    }

    // A file's failure is a server-level failure (the shared stream died):
    // the first one decides the run — siblings are cancelled, and their
    // in-flight queries die with the server at shutdown. The shutdown runs
    // whatever the drain produced: a dead stream takes the server with it
    // either way.
    let mut merged = GroupOutput::default();
    let drained = join_all(&mut join_set, "file resolution task", |output| {
        merged.edges.extend(output.edges);
        merged.touched.extend(output.touched);
    })
    .await;

    server.shutdown().await;
    drained?;
    Ok(merged)
}

/// Build the hunk table and the span index (path → hunk new-side spans) for
/// every file that reaches the analysis flow. Mechanical files are excluded
/// entirely.
fn build_hunk_table(diff: &ParsedDiff, routes: &[FileRoute]) -> (Vec<HunkInfo>, SpanIndex) {
    let mut hunks = Vec::new();
    let mut spans: SpanIndex = HashMap::new();

    for (index, file) in diff.files.iter().enumerate() {
        let Some(route) = routes.get(index) else {
            continue;
        };
        if !route.enters_candidate_flow() {
            continue;
        }

        for hunk in &file.hunks {
            let inserts = hunk_inserts(hunk);
            let queryable = matches!(route, FileRoute::Analyzed { .. }) && !inserts.is_empty();
            if hunk.span.new_lines > 0 {
                spans.entry(file.path.clone()).or_default().push((
                    hunk.id,
                    hunk.span.new_start,
                    hunk.span.new_start + hunk.span.new_lines,
                ));
            }
            hunks.push(HunkInfo {
                id: hunk.id,
                path: file.path.clone(),
                span: hunk.span,
                inserts,
                queryable,
                symbols: Vec::new(),
            });
        }
    }

    (hunks, spans)
}

/// Inserted lines with their new-side line numbers (1-based). The walk
/// mirrors how the hunk covers the new file: context and insertions consume
/// new-side lines, deletions don't — diff lines are 1-based.
fn hunk_inserts(hunk: &ParsedHunk) -> Vec<(usize, String)> {
    let mut inserts = Vec::new();
    if hunk.span.new_lines == 0 {
        // Pure deletion: no new-side lines exist.
        return inserts;
    }
    let mut new_line = hunk.span.new_start;
    for line in &hunk.lines {
        match line {
            HunkLine::Context(_) => new_line += 1,
            HunkLine::Insert(content) => {
                inserts.push((new_line, content.clone()));
                new_line += 1;
            }
            HunkLine::Delete(_) => {}
        }
    }
    inserts
}

/// One analyzed file's resolution state, shared across its hunks: the
/// file's URI and working-tree lines, the span index and repo root every
/// location mapping needs, plus the mutable accumulators — the reference
/// cache and the edge list — the per-hunk pass feeds.
struct FileResolution<'a> {
    uri: &'a Uri,
    spans: &'a SpanIndex,
    /// Working-tree lines for declaration positions; `None` when the file
    /// could not be read.
    lines: Option<&'a [&'a str]>,
    repo: &'a Path,
    /// References answers shared across the file's hunks: one query per
    /// distinct symbol, however many hunks touch it.
    ref_cache: HashMap<(String, u32, u32), Vec<Location>>,
    edges: &'a mut Vec<Link>,
}

/// Resolve one analyzed file's hunks into its [`GroupOutput`]: the links
/// plus each hunk's touched symbols keyed by its hunk-table index — groups
/// and files run concurrently, so neither the table nor a shared link list
/// is touched here; the caller merges what comes back. Transient
/// single-query failures cost the link plus a warning; a dead stream
/// propagates.
///
/// `Sync` lets the spawned file tasks share the client by reference: the
/// client pipelines, so many files query it at once.
async fn resolve_file<L: LspClient + Sync>(
    client: &L,
    file: &FilePlan,
    spans: &SpanIndex,
    repo: &Path,
) -> Result<GroupOutput, RediffError> {
    let uri = path_to_uri(&repo.join(&file.path))?;

    // The working-tree text serves two masters: position resolution needs
    // it (servers resolve positions against what they read from disk), and
    // document-store servers need it for `didOpen`. Read lazily: only when
    // a queryable hunk exists. A missing file degrades to coarse positions
    // with a warning; the run continues.
    let contents = if file.hunks.is_empty() {
        None
    } else {
        match tokio::fs::read_to_string(repo.join(&file.path)).await {
            Ok(text) => Some(text),
            Err(err) => {
                tracing::warn!("cannot read `{}` — links may be missing: {err}", file.path);
                None
            }
        }
    };

    // Document-store servers — the terraform-ls family — only answer
    // queries for files the client opened: register this one with the
    // languageId its entry maps, before any query. Entries without a
    // mapping leave the tree to the server — workspace-indexing servers
    // read it themselves and never see a `didOpen`. An unreadable file
    // cannot be opened either; its queries fail into the degrade paths
    // below.
    let opened = match (file.language_id.as_deref(), contents.as_deref()) {
        (Some(language_id), Some(text)) => {
            client.did_open(&uri, language_id, text).await?;
            true
        }
        _ => false,
    };

    // Symbols only feed the hunk loop: a file without queryable hunks has
    // nothing to place them on — don't spend a query (and a warning on
    // servers that need an open document) on it.
    let symbols = if file.hunks.is_empty() {
        Vec::new()
    } else {
        match client.document_symbol(&uri).await {
            Ok(symbols) => symbols,
            Err(err) => {
                if !client.stream_healthy() {
                    return Err(err);
                }
                tracing::warn!(
                    "documentSymbol failed for `{}` — its hunks will link by definition only: {err}",
                    file.path
                );
                Vec::new()
            }
        }
    };

    let lines: Option<Vec<&str>> = contents.as_deref().map(|text| text.lines().collect());

    // The file's queryable hunks, resolved one at a time; the indices let
    // the touched symbols land back on the caller's table after the join.
    // The resolution state (and its edge list) is file-local and scoped to
    // the hunk loop, so both move out with the results.
    let mut edges = Vec::new();
    let touched = {
        let mut resolution = FileResolution {
            uri: &uri,
            spans,
            lines: lines.as_deref(),
            repo,
            ref_cache: HashMap::new(),
            edges: &mut edges,
        };
        let mut touched = Vec::with_capacity(file.hunks.len());
        for (index, hunk) in &file.hunks {
            let touched_symbols = resolve_hunk(client, hunk, &symbols, &mut resolution).await?;
            touched.push((*index, touched_symbols));
        }
        touched
    };

    // Release the document once its hunks are resolved. A propagated error
    // above skips this: a dead stream takes the server with it anyway.
    if opened {
        client.did_close(&uri).await;
    }

    Ok(GroupOutput { edges, touched })
}

/// Resolve one queryable hunk: touched symbols via `documentSymbol` ranges,
/// edges via `references` from each symbol's declaration position, and a
/// definition walk for anonymous lines. Query positions must land on tokens
/// that resolve: keywords, doc comments, and attributes answer `null`, so
/// touched symbols are queried at their name and anonymous lines walk their
/// identifier tokens in order.
///
/// Returns the hunk's touched symbols for the summaries: a symbol whose
/// whole range the hunk inserted counts as added, one the hunk only
/// partially covers modified pre-existing code.
async fn resolve_hunk<L: LspClient + Sync>(
    client: &L,
    hunk: &HunkInfo,
    symbols: &[SymbolInformation],
    resolution: &mut FileResolution<'_>,
) -> Result<Vec<TouchedSymbol>, RediffError> {
    let mut touched: BTreeMap<(String, u32, u32), SymbolInformation> = BTreeMap::new();

    for (line, content) in &hunk.inserts {
        // Coordinates: diff lines are 1-based, LSP lines 0-based;
        // `character` counts UTF-16 code units. The checked walk also
        // rejects a 0 line — malformed input the parse boundary should
        // have caught — instead of underflowing.
        let lsp_line = line
            .checked_sub(1)
            .and_then(|line| u32::try_from(line).ok())
            .ok_or_else(|| {
                RediffError::Parse(format!(
                    "insert line {line} is outside LSP's addressable range"
                ))
            })?;

        match innermost_symbol(symbols, *line) {
            Some(symbol) => {
                let key = (
                    symbol.name.clone(),
                    symbol.location.range.start.line,
                    symbol.location.range.start.character,
                );
                touched.entry(key).or_insert_with(|| symbol.clone());
            }
            None => {
                // Definition fallback: module-level or otherwise anonymous
                // changes still carry dependency information. Keyword and
                // non-token positions answer `null`, so walk the line's
                // identifier tokens and query until one resolves.
                for (character, _) in identifier_tokens(content) {
                    let position = Position {
                        line: lsp_line,
                        character,
                    };
                    match client.definition(resolution.uri, position).await {
                        Ok(Some((target_uri, target_range))) => {
                            if let Some(edge) = definition_edge(
                                &target_uri,
                                target_range.start.line,
                                hunk.id,
                                resolution.spans,
                                resolution.repo,
                            ) {
                                resolution.edges.push(edge);
                            }
                            break; // The first resolving token wins.
                        }
                        Ok(None) => {} // Nothing here — try the next token.
                        Err(err) => {
                            if !client.stream_healthy() {
                                return Err(err);
                            }
                            tracing::warn!(
                                "definition failed at `{}:{line}` — a link may be missing: {err}",
                                hunk.path
                            );
                            break;
                        }
                    }
                }
            }
        }
    }

    // References per touched symbol: a reference landing inside another
    // hunk's new-side span means the hunks depend on each other.
    record_reference_edges(client, hunk, &touched, resolution).await?;

    // The hunk's touched symbols for the summaries. BTreeMap order keeps
    // the rendering deterministic.
    let inserted: HashSet<usize> = hunk.inserts.iter().map(|(line, _)| *line).collect();
    Ok(touched
        .into_values()
        .map(|symbol| TouchedSymbol {
            name: symbol.name.clone(),
            kind: symbol.kind,
            added: fully_inserted(&symbol.location.range, &inserted),
        })
        .collect())
}

/// Feed the resolution's edge list with `references` answers: a reference
/// landing inside another hunk's new-side span means the hunks depend on
/// each other. One query per distinct symbol — hunks sharing a symbol
/// reuse the cached answer instead of paying the round-trip again.
async fn record_reference_edges<L: LspClient + Sync>(
    client: &L,
    hunk: &HunkInfo,
    touched: &BTreeMap<(String, u32, u32), SymbolInformation>,
    resolution: &mut FileResolution<'_>,
) -> Result<(), RediffError> {
    for (key, symbol) in touched {
        let locations: Vec<Location> = if let Some(cached) = resolution.ref_cache.get(key) {
            cached.clone()
        } else {
            // Query at the symbol's name, not the range start: server ranges
            // begin at preceding doc comments and attributes, where positions
            // never resolve.
            let position = declaration_position(resolution.lines, symbol)
                .unwrap_or(symbol.location.range.start);
            match client.references(resolution.uri, position).await {
                Ok(locations) => {
                    resolution.ref_cache.insert(key.clone(), locations.clone());
                    locations
                }
                Err(err) => {
                    if !client.stream_healthy() {
                        return Err(err);
                    }
                    tracing::warn!(
                        "references failed for `{}` symbol `{}` — a link is missing: {err}",
                        hunk.path,
                        symbol.name
                    );
                    continue;
                }
            }
        };
        for location in locations {
            // The referencing side is `from`; the symbol's hunk is `to` —
            // links render pointing at the definition.
            let Some(target) = location_hunk(
                &location.uri,
                location.range.start.line,
                resolution.spans,
                resolution.repo,
            ) else {
                continue; // Outside the repo, or not inside any hunk.
            };
            if target == hunk.id {
                continue; // The declaration itself.
            }
            resolution.edges.push(Link {
                from: target,
                to: hunk.id,
                symbol: Some(symbol.name.clone()),
                symbol_file: Some(hunk.path.clone()),
            });
        }
    }
    Ok(())
}

/// True when every line of `range` (0-based, inclusive) is among the hunk's
/// inserted new-side lines (1-based `inserted`) — the symbol is an addition.
fn fully_inserted(range: &Range, inserted: &HashSet<usize>) -> bool {
    // LSP lines are 0-based; diff lines are 1-based.
    let Ok(first) = usize::try_from(range.start.line) else {
        return false;
    };
    let Ok(last) = usize::try_from(range.end.line) else {
        return false;
    };
    (first + 1..=last + 1).all(|line| inserted.contains(&line))
}

/// Map a definition target back to the hunk containing it.
fn definition_edge(
    target_uri: &Uri,
    target_line: u32,
    from: usize,
    spans: &SpanIndex,
    repo: &Path,
) -> Option<Link> {
    let path = relative_path(target_uri, repo)?;
    let to = hunk_at(spans, &path, target_line as usize + 1)?;
    if to == from {
        return None;
    }
    Some(Link {
        from,
        to,
        symbol: None,
        symbol_file: None,
    })
}

/// Map a reference location back to the hunk containing it, or `None` when
/// the location sits outside the repo or outside every hunk's span.
fn location_hunk(uri: &Uri, line: u32, spans: &SpanIndex, repo: &Path) -> Option<usize> {
    let path = relative_path(uri, repo)?;
    hunk_at(spans, &path, line as usize + 1)
}

/// Repo-relative path string for a URI inside `repo`.
fn relative_path(uri: &Uri, repo: &Path) -> Option<String> {
    let path = uri_to_path(uri)?;
    let relative = path.strip_prefix(repo).ok()?;
    Some(relative.to_str()?.to_string())
}

/// The hunk whose new-side span (1-based, exclusive end) covers `line`.
fn hunk_at(spans: &SpanIndex, path: &str, line: usize) -> Option<usize> {
    spans
        .get(path)?
        .iter()
        .find_map(|(id, start, end)| (*start <= line && line < *end).then_some(*id))
}

/// Rust keywords: positions on them never resolve to a symbol, so the
/// definition walk skips them (servers answer `null` outside real tokens).
/// Reserved words only — contextual ones still form queryable tokens.
const RUST_KEYWORDS: &[&str] = &[
    "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum", "extern",
    "false", "fn", "for", "gen", "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut",
    "pub", "ref", "return", "self", "Self", "static", "struct", "super", "trait", "true", "type",
    "union", "unsafe", "use", "where", "while",
];

/// Word-boundary identifier tokens of one source line, as `(UTF-16 column,
/// token)` — the positions the definition walk queries. Keywords are
/// skipped; tokens inside strings or comments may be yielded, but positions
/// there simply don't resolve and the walk moves on.
fn identifier_tokens(line: &str) -> Vec<(u32, &str)> {
    let bytes = line.as_bytes();
    let mut tokens = Vec::new();
    let mut cursor = 0;
    while cursor < bytes.len() {
        if bytes[cursor].is_ascii_alphabetic() || bytes[cursor] == b'_' {
            let start = cursor;
            cursor += 1;
            while cursor < bytes.len()
                && (bytes[cursor].is_ascii_alphanumeric() || bytes[cursor] == b'_')
            {
                cursor += 1;
            }
            let token = &line[start..cursor];
            if !RUST_KEYWORDS.contains(&token) {
                tokens.push((utf16_column(line, start), token));
            }
        } else {
            cursor += 1;
        }
    }
    tokens
}

/// First whole-word occurrence of `needle` in `line`, as a byte index.
/// Identifier characters form word boundaries, so `foo` matches `foo()`
/// but not `foobar`.
fn find_word(line: &str, needle: &str) -> Option<usize> {
    let mut from = 0;
    while let Some(offset) = line[from..].find(needle) {
        let start = from + offset;
        let end = start + needle.len();
        let before = line[..start]
            .chars()
            .next_back()
            .is_none_or(|ch| !is_identifier_char(ch));
        let after = line[end..]
            .chars()
            .next()
            .is_none_or(|ch| !is_identifier_char(ch));
        if before && after {
            return Some(start);
        }
        from = end;
    }
    None
}

fn is_identifier_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

/// UTF-16 code units before `byte_index` in `line`: LSP `character` counts
/// UTF-16 units, so astral characters count double.
fn utf16_column(line: &str, byte_index: usize) -> u32 {
    line[..byte_index]
        .chars()
        .map(|ch| u32::from(ch as u32 > 0xFFFF) + 1)
        .sum()
}

/// A position on a symbol's declaration: the first whole-word occurrence of
/// its name within the symbol's range, skipping comment lines. Server ranges
/// start at preceding doc comments and attributes, where positions never
/// resolve — the name is the reliable anchor. `None` without the
/// working-tree text or when the name is absent.
fn declaration_position(lines: Option<&[&str]>, symbol: &SymbolInformation) -> Option<Position> {
    let lines = lines?;
    let start = usize::try_from(symbol.location.range.start.line).ok()?;
    let end = usize::try_from(symbol.location.range.end.line).ok()?;
    for (index, text) in lines.iter().enumerate().skip(start) {
        if index > end {
            break;
        }
        if text.trim_start().starts_with('/') {
            continue; // Doc and line comments never resolve.
        }
        if let Some(byte_index) = find_word(text, &symbol.name) {
            return Some(Position {
                line: u32::try_from(index).ok()?,
                character: utf16_column(text, byte_index),
            });
        }
    }
    None
}

/// The innermost (narrowest) symbol whose range covers the 1-based `line`.
fn innermost_symbol(symbols: &[SymbolInformation], line: usize) -> Option<&SymbolInformation> {
    // 1-based → 0-based; diff lines always fit `u32` in practice — the
    // token gate bounds diff size.
    let line = u32::try_from(line.checked_sub(1)?).ok()?;
    symbols
        .iter()
        .filter(|symbol| {
            symbol.location.range.start.line <= line && line <= symbol.location.range.end.line
        })
        .min_by_key(|symbol| {
            i64::from(symbol.location.range.end.line) - i64::from(symbol.location.range.start.line)
        })
}

/// Connected components over the hunk graph: undirected adjacency, BFS from
/// ascending seeds — deterministic order, every hunk in exactly one
/// candidate (standalones included).
fn build_candidates(hunks: &[HunkInfo], links: &[Link]) -> Vec<Candidate> {
    let mut adjacency: HashMap<usize, BTreeSet<usize>> = HashMap::new();
    for hunk in hunks {
        adjacency.entry(hunk.id).or_default();
    }
    for link in links {
        adjacency.entry(link.from).or_default().insert(link.to);
        adjacency.entry(link.to).or_default().insert(link.from);
    }

    let hunk_by_id: HashMap<usize, &HunkInfo> = hunks.iter().map(|h| (h.id, h)).collect();

    let mut visited: HashSet<usize> = HashSet::new();
    let mut seeds: Vec<usize> = adjacency.keys().copied().collect();
    seeds.sort_unstable();

    let mut candidates = Vec::new();
    for seed in seeds {
        if !visited.insert(seed) {
            continue;
        }
        let mut component = vec![seed];
        let mut cursor = 0;
        while cursor < component.len() {
            let current = component[cursor];
            cursor += 1;
            if let Some(neighbors) = adjacency.get(&current) {
                for neighbor in neighbors {
                    if visited.insert(*neighbor) {
                        component.push(*neighbor);
                    }
                }
            }
        }
        component.sort_unstable();

        let in_component: HashSet<usize> = component.iter().copied().collect();
        let component_links: Vec<Link> = links
            .iter()
            .filter(|link| in_component.contains(&link.from) && in_component.contains(&link.to))
            .cloned()
            .collect();

        candidates.push(Candidate {
            hunks: component
                .iter()
                .map(|id| {
                    let info = hunk_by_id[id];
                    HunkRef {
                        id: *id,
                        path: info.path.clone(),
                        span: info.span,
                        symbols: info.symbols.clone(),
                    }
                })
                .collect(),
            links: component_links,
        });
    }

    candidates
}

/// Unique links in a deterministic `(from, to, …)` order.
fn dedupe_links(links: Vec<Link>) -> Vec<Link> {
    links
        .into_iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use tempfile::TempDir;

    use lsp_types::{Location, Range};

    use super::*;
    use crate::config::LspConfig;
    use crate::parse::ParsedFile;
    use crate::progress::NoopObserver;
    use crate::testutil::config;

    /// Canned-response mock: scripted results per uri/position, every call
    /// recorded. `healthy` models the distinction between transient query
    /// failures and a dead server stream. The trait is `&self`, so the call
    /// log rides a lock — the mock is driven from one thread at a time.
    #[derive(Default)]
    struct MockLsp {
        symbols: HashMap<String, Vec<SymbolInformation>>,
        references: HashMap<(String, u32), Result<Vec<Location>, String>>,
        definitions: HashMap<(String, u32), Option<(Uri, Range)>>,
        fail_document_symbol: bool,
        healthy: bool,
        calls: Mutex<Vec<String>>,
        /// `didOpen` payloads, by uri — for asserting what a file's open
        /// carried.
        opened: Mutex<HashMap<String, String>>,
    }

    impl MockLsp {
        fn new() -> Self {
            Self {
                healthy: true,
                ..Default::default()
            }
        }

        /// The recorded calls so far, for assertions.
        fn recorded(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    // Mock bodies are synchronous by design; the trait shape dictates
    // `async`.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    impl LspClient for MockLsp {
        async fn document_symbol(&self, uri: &Uri) -> Result<Vec<SymbolInformation>, RediffError> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("document_symbol:{}", uri.as_str()));
            if self.fail_document_symbol {
                return Err(RediffError::Lsp("mock: documentSymbol failed".to_string()));
            }
            Ok(self.symbols.get(uri.as_str()).cloned().unwrap_or_default())
        }

        async fn references(
            &self,
            uri: &Uri,
            position: Position,
        ) -> Result<Vec<Location>, RediffError> {
            self.calls.lock().unwrap().push(format!(
                "references:{}:{}:{}",
                uri.as_str(),
                position.line,
                position.character
            ));
            match self
                .references
                .get(&(uri.as_str().to_string(), position.line))
            {
                Some(Ok(locations)) => Ok(locations.clone()),
                Some(Err(message)) => Err(RediffError::Lsp(message.clone())),
                None => Ok(Vec::new()),
            }
        }

        async fn definition(
            &self,
            uri: &Uri,
            position: Position,
        ) -> Result<Option<(Uri, Range)>, RediffError> {
            self.calls.lock().unwrap().push(format!(
                "definition:{}:{}:{}",
                uri.as_str(),
                position.line,
                position.character
            ));
            Ok(self
                .definitions
                .get(&(uri.as_str().to_string(), position.line))
                .cloned()
                .flatten())
        }

        async fn did_open(
            &self,
            uri: &Uri,
            language_id: &str,
            text: &str,
        ) -> Result<(), RediffError> {
            self.opened
                .lock()
                .unwrap()
                .insert(uri.as_str().to_string(), text.to_string());
            self.calls
                .lock()
                .unwrap()
                .push(format!("did_open:{}:{}", uri.as_str(), language_id));
            Ok(())
        }

        async fn did_close(&self, uri: &Uri) {
            self.calls
                .lock()
                .unwrap()
                .push(format!("did_close:{}", uri.as_str()));
        }

        fn stream_healthy(&self) -> bool {
            self.healthy
        }
    }

    fn position(line: u32, character: u32) -> Position {
        Position { line, character }
    }

    fn range(start_line: u32, start_char: u32, end_line: u32, end_char: u32) -> Range {
        Range {
            start: position(start_line, start_char),
            end: position(end_line, end_char),
        }
    }

    #[allow(deprecated)] // `deprecated` is legacy in lsp-types; the literal needs it.
    fn symbol(uri: &Uri, name: &str, start_line: u32, end_line: u32) -> SymbolInformation {
        SymbolInformation {
            name: name.to_string(),
            kind: lsp_types::SymbolKind::FUNCTION,
            tags: None,
            deprecated: None,
            container_name: None,
            location: Location {
                uri: uri.clone(),
                range: range(start_line, 0, end_line, 1),
            },
        }
    }

    fn insert(content: &str) -> HunkLine {
        HunkLine::Insert(content.to_string())
    }

    fn context(content: &str) -> HunkLine {
        HunkLine::Context(content.to_string())
    }

    fn delete(content: &str) -> HunkLine {
        HunkLine::Delete(content.to_string())
    }

    fn hunk(id: usize, new_start: usize, new_lines: usize, lines: Vec<HunkLine>) -> ParsedHunk {
        ParsedHunk {
            id,
            span: HunkSpan {
                old_start: 1,
                old_lines: 1,
                new_start,
                new_lines,
            },
            lines,
            raw: String::new(),
        }
    }

    fn file(path: &str, deleted: bool, hunks: Vec<ParsedHunk>) -> ParsedFile {
        ParsedFile {
            deleted,
            path: path.to_string(),
            binary: false,
            header: String::new(),
            hunks,
        }
    }

    /// Resolve every file against the mock, exactly as `analyze` would for
    /// one server group: plan per file, resolve, merge the links and touched
    /// symbols back. Returns the links plus the filled hunk table.
    async fn resolve_all(
        mock: &MockLsp,
        diff: &ParsedDiff,
        routes: &[FileRoute],
        repo: &Path,
    ) -> Result<(Vec<Link>, Vec<HunkInfo>), RediffError> {
        let (mut hunks, spans) = build_hunk_table(diff, routes);
        let mut links = Vec::new();
        for (index, file) in diff.files.iter().enumerate() {
            if matches!(routes.get(index), Some(FileRoute::Analyzed { .. })) {
                let plan = FilePlan {
                    path: file.path.clone(),
                    language_id: None,
                    hunks: queryable_hunks(&hunks, &file.path),
                };
                let output = resolve_file(mock, &plan, &spans, repo).await?;
                links.extend(output.edges);
                for (hunk_index, symbols) in output.touched {
                    hunks[hunk_index].symbols = symbols;
                }
            }
        }
        Ok((links, hunks))
    }

    fn candidates_of(hunks: &[HunkInfo], links: Vec<Link>) -> Vec<Candidate> {
        build_candidates(hunks, &dedupe_links(links))
    }

    #[tokio::test]
    async fn no_lsp_makes_every_hunk_a_standalone_candidate() {
        // --no-lsp: analyze returns without touching a server — each hunk
        // its own candidate, ready for the LLM to group on file/line alone.
        let dir = TempDir::new().expect("temp dir");
        let diff = ParsedDiff {
            files: vec![
                file("src/a.rs", false, vec![hunk(0, 1, 1, vec![insert("a\n")])]),
                file("src/b.rs", false, vec![hunk(1, 1, 1, vec![insert("b\n")])]),
            ],
        };
        let routes = vec![
            FileRoute::Analyzed {
                entry: 0,
                root: dir.path().to_path_buf(),
            };
            2
        ];
        let mut config = config();
        config.no_lsp = true;

        let analysis = analyze(&config, &diff, &routes, dir.path(), Arc::new(NoopObserver))
            .await
            .expect("no-lsp analysis");

        assert_eq!(analysis.candidates.len(), 2);
        assert_eq!(analysis.candidates[0].hunks[0].id, 0);
        assert_eq!(analysis.candidates[1].hunks[0].id, 1);
        assert!(
            analysis
                .candidates
                .iter()
                .all(|candidate| candidate.links.is_empty())
        );
    }

    #[tokio::test]
    async fn references_link_hunks_into_one_candidate() {
        let dir = TempDir::new().expect("temp dir");
        let repo = dir.path();
        let uri_a = path_to_uri(&repo.join("src/a.rs")).expect("uri a");
        let uri_b = path_to_uri(&repo.join("src/b.rs")).expect("uri b");

        // Hunk 0 inserts `fn foo() {` at a.rs line 11 (span 10..13); hunk 1
        // inserts a call at b.rs line 20 (span 20..22). A reference to
        // `foo` landing in b.rs line 20 links them: 1 → 0.
        let diff = ParsedDiff {
            files: vec![
                file(
                    "src/a.rs",
                    false,
                    vec![hunk(
                        0,
                        10,
                        3,
                        vec![context("prev\n"), insert("fn foo() {\n"), context("}\n")],
                    )],
                ),
                file(
                    "src/b.rs",
                    false,
                    vec![hunk(1, 20, 2, vec![insert("foo();\n"), context("tail\n")])],
                ),
            ],
        };
        let routes = vec![
            FileRoute::Analyzed {
                entry: 0,
                root: repo.to_path_buf(),
            };
            2
        ];

        let mut mock = MockLsp::new();
        // `foo` spans 0-based lines 9..=12 → 1-based 10..=13, covering the
        // insert at line 11.
        mock.symbols.insert(
            uri_a.as_str().to_string(),
            vec![symbol(&uri_a, "foo", 9, 12)],
        );
        mock.references.insert(
            (uri_a.as_str().to_string(), 9),
            Ok(vec![Location {
                uri: uri_b.clone(),
                range: range(19, 0, 19, 5),
            }]),
        );

        let (edges, hunks) = resolve_all(&mock, &diff, &routes, repo)
            .await
            .expect("resolve");
        let candidates = candidates_of(&hunks, edges);

        assert_eq!(candidates.len(), 1);
        assert_eq!(
            candidates[0].hunks,
            vec![
                HunkRef {
                    id: 0,
                    path: "src/a.rs".to_string(),
                    span: HunkSpan {
                        old_start: 1,
                        old_lines: 1,
                        new_start: 10,
                        new_lines: 3,
                    },
                    // `foo`'s range (lines 10-13) is only partly inserted —
                    // the hunk modified it.
                    symbols: vec![TouchedSymbol {
                        name: "foo".to_string(),
                        kind: lsp_types::SymbolKind::FUNCTION,
                        added: false,
                    }],
                },
                HunkRef {
                    id: 1,
                    path: "src/b.rs".to_string(),
                    span: HunkSpan {
                        old_start: 1,
                        old_lines: 1,
                        new_start: 20,
                        new_lines: 2,
                    },
                    // b.rs has no symbols in the mock — nothing touched.
                    symbols: Vec::new(),
                },
            ]
        );
        assert_eq!(
            candidates[0].links,
            vec![Link {
                from: 1,
                to: 0,
                symbol: Some("foo".to_string()),
                symbol_file: Some("src/a.rs".to_string()),
            }]
        );
    }

    #[tokio::test]
    async fn shared_symbols_query_references_once_per_file() {
        let dir = TempDir::new().expect("temp dir");
        let repo = dir.path();
        let uri_a = path_to_uri(&repo.join("src/a.rs")).expect("uri a");
        let uri_b = path_to_uri(&repo.join("src/b.rs")).expect("uri b");

        // `foo` spans 1-based lines 10-35; two hunks of a.rs insert inside
        // it, so both touch the symbol. A reference to `foo` in b.rs links
        // to both — but the references query runs once for the file.
        let diff = ParsedDiff {
            files: vec![
                file(
                    "src/a.rs",
                    false,
                    vec![
                        hunk(0, 10, 3, vec![insert("x0\n")]),
                        hunk(1, 30, 2, vec![insert("x1\n")]),
                    ],
                ),
                file(
                    "src/b.rs",
                    false,
                    vec![hunk(2, 20, 2, vec![insert("foo()\n"), context("tail\n")])],
                ),
            ],
        };
        let routes = vec![
            FileRoute::Analyzed {
                entry: 0,
                root: repo.to_path_buf(),
            };
            2
        ];

        let mut mock = MockLsp::new();
        // `foo` spans 0-based lines 9..=34. No working-tree file on disk, so
        // query positions fall back to the range start (0-based line 9).
        mock.symbols.insert(
            uri_a.as_str().to_string(),
            vec![symbol(&uri_a, "foo", 9, 34)],
        );
        mock.references.insert(
            (uri_a.as_str().to_string(), 9),
            Ok(vec![Location {
                uri: uri_b.clone(),
                range: range(19, 0, 19, 5),
            }]),
        );

        let (edges, _hunks) = resolve_all(&mock, &diff, &routes, repo)
            .await
            .expect("resolve");

        let calls = mock.recorded();
        let references_calls = calls
            .iter()
            .filter(|call| call.starts_with("references:"))
            .count();
        assert_eq!(references_calls, 1, "one query per symbol: {calls:?}");
        // Both touching hunks receive the edge from the referencing hunk.
        let mut pairs: Vec<(usize, usize)> =
            edges.iter().map(|edge| (edge.from, edge.to)).collect();
        pairs.sort_unstable();
        assert_eq!(pairs, vec![(2, 0), (2, 1)]);
    }

    #[tokio::test]
    async fn unrelated_hunks_stay_separate_and_ordered() {
        let dir = TempDir::new().expect("temp dir");
        let repo = dir.path();

        let diff = ParsedDiff {
            files: vec![
                file("src/a.rs", false, vec![hunk(0, 1, 1, vec![insert("a\n")])]),
                file("src/b.rs", false, vec![hunk(1, 1, 1, vec![insert("b\n")])]),
            ],
        };
        let routes = vec![
            FileRoute::Analyzed {
                entry: 0,
                root: repo.to_path_buf(),
            };
            2
        ];

        let mock = MockLsp::new();
        let (edges, hunks) = resolve_all(&mock, &diff, &routes, repo)
            .await
            .expect("resolve");
        let candidates = candidates_of(&hunks, edges);

        assert_eq!(candidates.len(), 2);
        assert_eq!(candidates[0].hunks[0].id, 0);
        assert_eq!(candidates[1].hunks[0].id, 1);
    }

    #[tokio::test]
    async fn definition_fallback_links_anonymous_changes() {
        let dir = TempDir::new().expect("temp dir");
        let repo = dir.path();
        let uri_a = path_to_uri(&repo.join("src/a.rs")).expect("uri a");
        let uri_b = path_to_uri(&repo.join("src/b.rs")).expect("uri b");

        // A module-level `use` at a.rs line 5 has no enclosing symbol →
        // definition fallback. The target lands in b.rs hunk 1's span.
        let diff = ParsedDiff {
            files: vec![
                file(
                    "src/a.rs",
                    false,
                    vec![hunk(
                        0,
                        5,
                        2,
                        vec![insert("use crate::thing::Thing;\n"), context("x\n")],
                    )],
                ),
                file(
                    "src/b.rs",
                    false,
                    vec![hunk(1, 10, 2, vec![context("y\n"), insert("z\n")])],
                ),
            ],
        };
        let routes = vec![
            FileRoute::Analyzed {
                entry: 0,
                root: repo.to_path_buf(),
            };
            2
        ];

        let mut mock = MockLsp::new();
        // a.rs has no symbols at all (module level), so the insert line
        // (1-based 5 → 0-based 4, column 0) queries definition.
        mock.definitions.insert(
            (uri_a.as_str().to_string(), 4),
            Some((uri_b.clone(), range(9, 2, 9, 7))),
        );

        let (edges, hunks) = resolve_all(&mock, &diff, &routes, repo)
            .await
            .expect("resolve");
        let candidates = candidates_of(&hunks, edges);

        assert_eq!(candidates.len(), 1);
        assert_eq!(
            candidates[0].links,
            vec![Link {
                from: 0,
                to: 1,
                symbol: None,
                symbol_file: None,
            }]
        );
    }

    #[tokio::test]
    async fn deletions_are_standalone_and_never_queried() {
        let dir = TempDir::new().expect("temp dir");
        let repo = dir.path();

        let diff = ParsedDiff {
            files: vec![
                file("src/a.rs", false, vec![hunk(0, 1, 1, vec![insert("a\n")])]),
                file(
                    "src/gone.rs",
                    true,
                    vec![hunk(1, 0, 0, vec![delete("old\n"), delete("older\n")])],
                ),
            ],
        };
        let routes = vec![
            FileRoute::Analyzed {
                entry: 0,
                root: repo.to_path_buf(),
            },
            FileRoute::Deletion,
        ];

        let mock = MockLsp::new();
        let (_edges, hunks) = resolve_all(&mock, &diff, &routes, repo)
            .await
            .expect("resolve");

        // The deleted file is never touched by the client…
        let calls = mock.recorded();
        assert!(!calls.iter().any(|call| call.contains("gone")), "{calls:?}");
        // …but it is a graph node: two standalone candidates.
        let gone = hunks.iter().find(|h| h.id == 1).expect("gone hunk");
        assert!(!gone.queryable);
        assert_eq!(gone.inserts.len(), 0);
        let candidates = candidates_of(&hunks, Vec::new());
        assert_eq!(candidates.len(), 2);
    }

    #[tokio::test]
    async fn pure_deletion_hunks_are_never_queried() {
        let dir = TempDir::new().expect("temp dir");
        let repo = dir.path();

        // One analyzed file whose only hunk is a pure deletion.
        let diff = ParsedDiff {
            files: vec![file(
                "src/a.rs",
                false,
                vec![hunk(0, 5, 0, vec![delete("old\n"), delete("older\n")])],
            )],
        };
        let routes = vec![FileRoute::Analyzed {
            entry: 0,
            root: repo.to_path_buf(),
        }];

        let mock = MockLsp::new();
        resolve_all(&mock, &diff, &routes, repo)
            .await
            .expect("resolve");

        // The file's only hunk is a pure deletion: no queryable hunk means
        // nothing to place symbols on — not even the file-level
        // documentSymbol is spent (servers that need an open document must
        // not be queried for it either).
        let calls = mock.recorded();
        assert!(calls.is_empty(), "{calls:?}");
    }

    #[tokio::test]
    async fn transient_query_failures_cost_the_edge_and_continue() {
        let dir = TempDir::new().expect("temp dir");
        let repo = dir.path();
        let uri_a = path_to_uri(&repo.join("src/a.rs")).expect("uri a");

        let diff = ParsedDiff {
            files: vec![
                file(
                    "src/a.rs",
                    false,
                    vec![hunk(
                        0,
                        10,
                        3,
                        vec![context("prev\n"), insert("fn foo() {\n"), context("}\n")],
                    )],
                ),
                file(
                    "src/b.rs",
                    false,
                    vec![hunk(1, 20, 2, vec![insert("foo();\n"), context("tail\n")])],
                ),
            ],
        };
        let routes = vec![
            FileRoute::Analyzed {
                entry: 0,
                root: repo.to_path_buf(),
            };
            2
        ];

        let mut mock = MockLsp::new();
        mock.symbols.insert(
            uri_a.as_str().to_string(),
            vec![symbol(&uri_a, "foo", 9, 12)],
        );
        // The references call fails — transiently: warning, missing edge,
        // run continues.
        mock.references.insert(
            (uri_a.as_str().to_string(), 9),
            Err("mock: transient failure".to_string()),
        );

        let (edges, _hunks) = resolve_all(&mock, &diff, &routes, repo)
            .await
            .expect("resolve");
        assert_eq!(edges.len(), 0);
    }

    #[tokio::test]
    async fn dead_streams_propagate_as_hard_failures() {
        let dir = TempDir::new().expect("temp dir");
        let repo = dir.path();
        let uri_a = path_to_uri(&repo.join("src/a.rs")).expect("uri a");

        let diff = ParsedDiff {
            files: vec![file(
                "src/a.rs",
                false,
                vec![hunk(
                    0,
                    10,
                    3,
                    vec![context("prev\n"), insert("fn foo() {\n"), context("}\n")],
                )],
            )],
        };
        let routes = vec![FileRoute::Analyzed {
            entry: 0,
            root: repo.to_path_buf(),
        }];

        let mut mock = MockLsp::new();
        mock.symbols.insert(
            uri_a.as_str().to_string(),
            vec![symbol(&uri_a, "foo", 9, 12)],
        );
        mock.references.insert(
            (uri_a.as_str().to_string(), 9),
            Err("mock: the stream died".to_string()),
        );
        mock.healthy = false;

        let err = resolve_all(&mock, &diff, &routes, repo)
            .await
            .expect_err("dead stream must propagate");
        assert!(matches!(err, RediffError::Lsp(_)), "{err:?}");
    }

    #[tokio::test]
    async fn document_symbol_failure_is_transient() {
        let dir = TempDir::new().expect("temp dir");
        let repo = dir.path();

        let diff = ParsedDiff {
            files: vec![file(
                "src/a.rs",
                false,
                vec![hunk(0, 1, 1, vec![insert("a\n")])],
            )],
        };
        let routes = vec![FileRoute::Analyzed {
            entry: 0,
            root: repo.to_path_buf(),
        }];

        let mut mock = MockLsp::new();
        mock.fail_document_symbol = true;
        // Healthy stream → the failure degrades to "no symbols", not a fail.
        resolve_all(&mock, &diff, &routes, repo)
            .await
            .expect("transient");
    }

    #[tokio::test]
    async fn touched_symbols_classify_additions_vs_modifications() {
        let dir = TempDir::new().expect("temp dir");
        let repo = dir.path();
        let uri_a = path_to_uri(&repo.join("src/a.rs")).expect("uri a");

        // Hunk 0 inserts one line inside `existing_fn` (lines 1-3, where
        // line 1 is context): the symbol predates the hunk → modified. Hunk
        // 1 inserts a whole new function (lines 5-7): every line of its
        // range is new → added.
        let diff = ParsedDiff {
            files: vec![file(
                "src/a.rs",
                false,
                vec![
                    hunk(
                        0,
                        1,
                        3,
                        vec![
                            context("fn existing_fn() {\n"),
                            insert("    changed();\n"),
                            context("}\n"),
                        ],
                    ),
                    hunk(
                        1,
                        5,
                        3,
                        vec![
                            insert("fn added_fn() {\n"),
                            insert("    }\n"),
                            insert("}\n"),
                        ],
                    ),
                ],
            )],
        };
        let routes = vec![FileRoute::Analyzed {
            entry: 0,
            root: repo.to_path_buf(),
        }];

        let mut mock = MockLsp::new();
        // 0-based ranges: `existing_fn` spans lines 0..=2, `added_fn` 4..=6.
        mock.symbols.insert(
            uri_a.as_str().to_string(),
            vec![
                symbol(&uri_a, "existing_fn", 0, 2),
                symbol(&uri_a, "added_fn", 4, 6),
            ],
        );

        let (_edges, hunks) = resolve_all(&mock, &diff, &routes, repo)
            .await
            .expect("resolve");

        assert_eq!(
            hunks.iter().find(|h| h.id == 0).expect("hunk 0").symbols,
            vec![TouchedSymbol {
                name: "existing_fn".to_string(),
                kind: lsp_types::SymbolKind::FUNCTION,
                added: false,
            }]
        );
        assert_eq!(
            hunks.iter().find(|h| h.id == 1).expect("hunk 1").symbols,
            vec![TouchedSymbol {
                name: "added_fn".to_string(),
                kind: lsp_types::SymbolKind::FUNCTION,
                added: true,
            }]
        );
    }

    #[test]
    fn utf16_column_counts_astral_characters_double() {
        assert_eq!(utf16_column("    fn x()\n", 4), 4); // ASCII: byte == column.
        assert_eq!(utf16_column("\tfoo", 1), 1);
        // An emoji is two UTF-16 code units: `x` sits at byte 6 → column 4.
        assert_eq!(utf16_column("  🦀x\n", 6), 4);
        // 3-byte CJK characters count one unit each: byte 6 is the third char.
        assert_eq!(utf16_column("日本語\n", 6), 2);
        assert_eq!(utf16_column("", 0), 0);
    }

    #[test]
    fn identifier_tokens_skip_keywords_and_report_columns() {
        // `use` and `crate` are keywords; `thing`/`Thing` land on their columns.
        assert_eq!(
            identifier_tokens("    use crate::thing::Thing;\n"),
            vec![(15, "thing"), (22, "Thing")]
        );
        assert_eq!(
            identifier_tokens("let mut x = foo(1);\n"),
            vec![(8, "x"), (12, "foo")]
        );
        // Numbers are not tokens; `_`-prefixed names are.
        assert_eq!(identifier_tokens("42 _foo"), vec![(3, "_foo")]);
    }

    #[test]
    fn find_word_respects_identifier_boundaries() {
        assert_eq!(find_word("pub fn foo() {", "foo"), Some(7));
        assert_eq!(find_word("foobar", "foo"), None);
        // `_` continues a word, so the second occurrence is the match.
        assert_eq!(find_word("foo_bar foo", "foo"), Some(8));
        assert_eq!(find_word("", "foo"), None);
    }

    #[test]
    fn declaration_position_lands_on_the_name_past_comment_lines() {
        let uri: Uri = "file:///x.rs".parse().expect("uri");
        // Server-style range: starts at the doc comment (0-based).
        let foo = symbol(&uri, "foo", 0, 2);
        let lines = vec!["/// Doc mentions foo.", "pub fn foo() {", "}"];

        let position = declaration_position(Some(&lines), &foo).expect("position");
        assert_eq!(position.line, 1);
        assert_eq!(position.character, 7);

        // Without the working-tree text there is no better position.
        assert_eq!(declaration_position(None, &foo), None);
        // A name absent from the range falls through.
        let ghost = symbol(&uri, "ghost", 0, 2);
        assert_eq!(declaration_position(Some(&lines), &ghost), None);
    }

    #[tokio::test]
    async fn references_query_lands_on_the_name_not_the_doc_comment() {
        let dir = TempDir::new().expect("temp dir");
        let repo = dir.path();
        std::fs::create_dir_all(repo.join("src")).expect("src dir");
        std::fs::write(
            repo.join("src/a.rs"),
            "/// Doc for foo.\npub fn foo() {\n}\n/// Doc for bar.\nfn bar() {\n    foo();\n}\n",
        )
        .expect("write a.rs");
        let uri_a = path_to_uri(&repo.join("src/a.rs")).expect("uri a");

        // Hunk 0 inserts inside `foo` (1-based line 2); hunk 1 covers `bar`'s
        // body, where the reference to `foo` lives (1-based line 7).
        let diff = ParsedDiff {
            files: vec![file(
                "src/a.rs",
                false,
                vec![
                    hunk(
                        0,
                        1,
                        2,
                        vec![context("pub fn foo() {\n"), insert("    foo();\n")],
                    ),
                    hunk(
                        1,
                        6,
                        2,
                        vec![context("fn bar() {\n"), insert("    foo();\n")],
                    ),
                ],
            )],
        };
        let routes = vec![FileRoute::Analyzed {
            entry: 0,
            root: repo.to_path_buf(),
        }];

        let mut mock = MockLsp::new();
        // Server-style ranges: each starts at its doc comment line (0-based).
        mock.symbols.insert(
            uri_a.as_str().to_string(),
            vec![symbol(&uri_a, "foo", 0, 2), symbol(&uri_a, "bar", 4, 6)],
        );
        // `references` answers for `foo`'s declaration position; the hit in
        // hunk 1's span links the hunks.
        mock.references.insert(
            (uri_a.as_str().to_string(), 1),
            Ok(vec![Location {
                uri: uri_a.clone(),
                range: range(6, 4, 6, 9),
            }]),
        );

        let (edges, _hunks) = resolve_all(&mock, &diff, &routes, repo)
            .await
            .expect("resolve");

        assert_eq!(
            edges,
            vec![Link {
                from: 1,
                to: 0,
                symbol: Some("foo".to_string()),
                symbol_file: Some("src/a.rs".to_string()),
            }]
        );
        // The query landed on `foo` in `pub fn foo()` (line 1, column 7) —
        // not on the doc-comment range start (line 0), where servers answer
        // `null`.
        let calls = mock.recorded();
        assert!(
            calls.contains(&format!("references:{}:1:7", uri_a.as_str())),
            "{calls:?}"
        );
    }

    #[test]
    fn innermost_symbol_is_the_narrowest_containing_range() {
        let uri: Uri = "file:///x.rs".parse().expect("uri");
        let outer = symbol(&uri, "outer", 0, 20);
        let inner = symbol(&uri, "inner", 5, 8);
        let symbols = vec![outer, inner];

        // 1-based lines: 6 → 0-based 5, inside both.
        assert_eq!(
            innermost_symbol(&symbols, 6).map(|s| s.name.as_str()),
            Some("inner")
        );
        // 1-based 1 → 0-based 0: only the outer covers it.
        assert_eq!(
            innermost_symbol(&symbols, 1).map(|s| s.name.as_str()),
            Some("outer")
        );
        assert_eq!(innermost_symbol(&symbols, 100), None);
    }

    #[test]
    fn insert_lines_get_new_side_positions() {
        // Span 10..=13: context@10, delete (old side only), insert@11,
        // context@12, insert@13.
        let hunk = hunk(
            0,
            10,
            4,
            vec![
                context("c1\n"),
                delete("gone\n"),
                insert("new1\n"),
                context("c2\n"),
                insert("new2\n"),
            ],
        );
        assert_eq!(
            hunk_inserts(&hunk),
            vec![(11, "new1\n".to_string()), (13, "new2\n".to_string()),]
        );
    }

    #[test]
    fn groups_by_entry_and_root() {
        let routes = vec![
            FileRoute::Analyzed {
                entry: 0,
                root: "/a".into(),
            },
            FileRoute::Analyzed {
                entry: 0,
                root: "/a".into(),
            },
            FileRoute::Analyzed {
                entry: 1,
                root: "/b".into(),
            },
            FileRoute::Deletion,
            FileRoute::Mechanical,
        ];
        let groups = group_analyzed_files(&routes);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[&(0, "/a".into())], vec![0, 1]);
        assert_eq!(groups[&(1, "/b".into())], vec![2]);
    }

    #[test]
    fn plans_carry_each_groups_files_and_queryable_hunks() {
        let diff = ParsedDiff {
            files: vec![
                file("src/a.rs", false, vec![hunk(0, 1, 1, vec![insert("x\n")])]),
                file("src/b.py", false, vec![hunk(1, 1, 1, vec![insert("y\n")])]),
                file(
                    "src/gone.rs",
                    true,
                    vec![hunk(2, 0, 0, vec![delete("z\n")])],
                ),
            ],
        };
        let routes = vec![
            FileRoute::Analyzed {
                entry: 0,
                root: "/repo/a".into(),
            },
            FileRoute::Analyzed {
                entry: 1,
                root: "/repo/b".into(),
            },
            FileRoute::Deletion,
        ];
        let (hunks, spans) = build_hunk_table(&diff, &routes);
        let mut config = config();
        config.lsp = vec![
            LspConfig {
                cmd: vec!["rust-analyzer".to_string()],
                filetypes: vec!["rs".to_string()],
                root_markers: vec!["Cargo.toml".to_string()],
                language_ids: BTreeMap::from([("rs".to_string(), "rust".to_string())]),
            },
            LspConfig {
                cmd: vec!["pylsp".to_string()],
                filetypes: vec!["py".to_string()],
                root_markers: vec!["pyproject.toml".to_string()],
                language_ids: BTreeMap::new(),
            },
        ];

        let plans = plan_groups(
            &config,
            &diff,
            &routes,
            &hunks,
            &Arc::new(spans),
            Path::new("/repo"),
        );

        assert_eq!(plans.len(), 2);
        assert_eq!(plans[0].cmd, vec!["rust-analyzer".to_string()]);
        assert_eq!(plans[0].root, PathBuf::from("/repo/a"));
        assert_eq!(plans[0].files.len(), 1);
        assert_eq!(plans[0].files[0].path, "src/a.rs");
        // The queryable hunk carries its table index, so the touched
        // symbols land back on the right hunk after the join.
        assert_eq!(plans[0].files[0].hunks.len(), 1);
        assert_eq!(plans[0].files[0].hunks[0].0, 0);
        // The entry's language_ids map the filetype: the plan carries the
        // mapped languageId, and an entry without a mapping carries none.
        assert_eq!(plans[0].files[0].language_id.as_deref(), Some("rust"));
        assert_eq!(plans[1].cmd, vec!["pylsp".to_string()]);
        assert_eq!(plans[1].files[0].path, "src/b.py");
        assert_eq!(plans[1].files[0].language_id, None);
        // Deletion routes never reach a plan.
        assert!(
            plans
                .iter()
                .flat_map(|plan| &plan.files)
                .all(|file| file.path != "src/gone.rs")
        );
    }

    #[tokio::test]
    async fn mapped_files_are_opened_around_their_queries() {
        // Document-store servers — the terraform-ls family — only answer
        // queries for files the client opened: a file whose extension maps
        // a languageId gets `didOpen`ed with its working-tree text before
        // its first query and `didClose`d after its last. An unmapped file
        // never sees one: workspace-indexing servers read the tree
        // themselves.
        let dir = TempDir::new().expect("temp dir");
        let repo = dir.path();
        let text = "resource \"x\" \"y\" {}\n";
        std::fs::write(repo.join("main.tf"), text).expect("write");

        let uri = path_to_uri(&repo.join("main.tf")).expect("uri");
        let spans: SpanIndex = HashMap::new();
        let hunk = || {
            (
                0usize,
                HunkInfo {
                    id: 0,
                    path: "main.tf".to_string(),
                    span: HunkSpan {
                        old_start: 1,
                        old_lines: 0,
                        new_start: 1,
                        new_lines: 1,
                    },
                    inserts: vec![(1, text.to_string())],
                    queryable: true,
                    symbols: Vec::new(),
                },
            )
        };

        // Mapped: open → query → close, in that order, carrying the
        // working-tree text under the mapped languageId.
        let mock = MockLsp::new();
        let plan = FilePlan {
            path: "main.tf".to_string(),
            language_id: Some("terraform".to_string()),
            hunks: vec![hunk()],
        };
        resolve_file(&mock, &plan, &spans, repo)
            .await
            .expect("resolve");
        let calls = mock.recorded();
        let open = calls
            .iter()
            .position(|call| call.starts_with("did_open:"))
            .expect("did_open");
        let symbol = calls
            .iter()
            .position(|call| call.starts_with("document_symbol:"))
            .expect("document_symbol");
        let close = calls
            .iter()
            .position(|call| call.starts_with("did_close:"))
            .expect("did_close");
        assert!(open < symbol && symbol < close, "{calls:?}");
        assert_eq!(calls[open], format!("did_open:{}:terraform", uri.as_str()));
        assert_eq!(
            mock.opened.lock().unwrap().get(uri.as_str()),
            Some(&text.to_string())
        );

        // Unmapped: no lifecycle calls at all.
        let unmapped = MockLsp::new();
        let plan = FilePlan {
            path: "main.tf".to_string(),
            language_id: None,
            hunks: vec![hunk()],
        };
        resolve_file(&unmapped, &plan, &spans, repo)
            .await
            .expect("resolve");
        let calls = unmapped.recorded();
        assert!(
            calls.iter().all(|call| !call.starts_with("did_")),
            "{calls:?}"
        );
    }

    #[test]
    fn components_are_deterministic_and_complete() {
        let info = |id: usize, path: &str| HunkInfo {
            id,
            path: path.to_string(),
            span: HunkSpan {
                old_start: 1,
                old_lines: 1,
                new_start: 1,
                new_lines: 1,
            },
            inserts: vec![(1, "x\n".to_string())],
            queryable: true,
            symbols: Vec::new(),
        };
        let hunks = vec![
            info(0, "a.rs"),
            info(1, "b.rs"),
            info(2, "c.rs"),
            info(5, "e.rs"),
        ];
        let edges = vec![
            Link {
                from: 0,
                to: 1,
                symbol: None,
                symbol_file: None,
            },
            Link {
                from: 1,
                to: 2,
                symbol: None,
                symbol_file: None,
            },
            // Duplicate — deduped.
            Link {
                from: 0,
                to: 1,
                symbol: None,
                symbol_file: None,
            },
        ];

        let candidates = candidates_of(&hunks, edges);
        assert_eq!(candidates.len(), 2);
        assert_eq!(
            candidates[0].hunks.iter().map(|h| h.id).collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
        assert_eq!(candidates[1].hunks[0].id, 5);
        assert_eq!(candidates[0].links.len(), 2);
        assert_eq!(candidates[1].links.len(), 0);
    }

    /// A one-group plan running `cmd`, rooted at `dir`.
    fn plan_running(cmd: Vec<String>, dir: &Path) -> GroupPlan {
        GroupPlan {
            cmd,
            root: dir.to_path_buf(),
            repo: dir.to_path_buf(),
            spans: Arc::new(HashMap::new()),
            files: Vec::new(),
        }
    }

    #[tokio::test]
    async fn a_missing_server_degrades_the_group() {
        // Most users won't have every configured server installed: a
        // missing binary must not fail the run — the group contributes
        // nothing, and its hunks stand alone as candidates.
        let dir = TempDir::new().expect("temp dir");
        let plan = plan_running(
            vec!["rediff-no-such-language-server".to_owned()],
            dir.path(),
        );

        let output = resolve_group(
            plan,
            Arc::new(NoopObserver),
            Arc::new(AtomicUsize::new(0)),
            0,
        )
        .await
        .expect("degrades, not fails");

        assert_eq!(
            output.edges,
            Vec::new(),
            "a degraded group contributes no edges"
        );
        assert_eq!(
            output.touched,
            Vec::new(),
            "a degraded group contributes no symbols"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_server_that_dies_at_startup_degrades_the_group() {
        // The process exits before the handshake completes: the stream
        // dies — spawn or readiness fails — and the group degrades the
        // same way.
        let dir = TempDir::new().expect("temp dir");
        let plan = plan_running(
            vec!["sh".to_owned(), "-c".to_owned(), "exit 0".to_owned()],
            dir.path(),
        );

        let output = resolve_group(
            plan,
            Arc::new(NoopObserver),
            Arc::new(AtomicUsize::new(0)),
            0,
        )
        .await
        .expect("degrades, not fails");

        assert_eq!(
            output.edges,
            Vec::new(),
            "a degraded group contributes no edges"
        );
        assert_eq!(
            output.touched,
            Vec::new(),
            "a degraded group contributes no symbols"
        );
    }
}
