//! Structural analysis (PLAN.md §7 steps 3–4): route files, resolve hunks
//! against language servers, build the hunk dependency graph, and emit its
//! connected components as candidates.
//!
//! Per queryable hunk (§8 per-line resolution):
//! - inserted lines map to the innermost enclosing `documentSymbol` — the
//!   hunk's touched symbols;
//! - `references` on each touched symbol link the symbol's hunk to whichever
//!   hunk's new-side span contains a reference location;
//! - inserted lines without an enclosing symbol (module-level statements)
//!   fall back to `definition`.
//!
//! Whole-file deletions and pure-deletion hunks are never queried (§7 step
//! 4: no post-change content exists to resolve against) — they enter as
//! standalone candidates. Mechanical files are excluded entirely (§7 step
//! 3).
//!
//! Failure policy (§8): transient single-query failures cost the edge plus a
//! warning and the run continues; a dead server stream propagates — callers
//! hard-fail, because a stack assembled from fiction is worse than none.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::time::Instant;

use lsp_types::{Location, Position, Range, SymbolInformation, SymbolKind, Uri};

use crate::config::RediffConfig;
use crate::error::RediffError;
use crate::lsp::{LspClient, LspServer, path_to_uri, uri_to_path};
use crate::parse::{HunkLine, HunkSpan, ParsedDiff, ParsedFile, ParsedHunk};
use crate::routing::FileRoute;

/// Repo-relative path → `(hunk id, new_start, new_end exclusive)`, 1-based
/// lines. Maps server-reported locations back to hunks.
type SpanIndex = HashMap<String, Vec<(usize, usize, usize)>>;

/// The grouped analysis feeding §7 steps 5–7.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Analysis {
    /// Connected components of the hunk dependency graph, ordered by lowest
    /// hunk id. Every analyzed hunk lands in exactly one candidate —
    /// standalones included.
    pub candidates: Vec<Candidate>,
}

/// One connected component: a candidate set of changes (§7 step 4, §9).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    /// The candidate's hunks, sorted by id.
    pub hunks: Vec<HunkRef>,
    /// Dependency edges inside the candidate, sorted by `(from, to)`.
    pub links: Vec<Link>,
}

/// A hunk reference inside a candidate — carries everything the summary
/// renderer needs (PLAN.md §7 step 5, §9).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HunkRef {
    pub id: usize,
    /// Repo-relative path of the hunk's file (new side).
    pub path: String,
    /// The hunk's line ranges on both sides — a pure deletion's only lines
    /// are its old-side range (§7 step 4); its new-side range is empty.
    pub span: HunkSpan,
    /// Symbols the hunk touches (§7 step 5), in deterministic order. Empty
    /// for hunks that are never queried.
    pub symbols: Vec<TouchedSymbol>,
}

/// A symbol a hunk touches, classified for summary rendering (§7 step 5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TouchedSymbol {
    pub name: String,
    pub kind: SymbolKind,
    /// True when the symbol's whole range is newly inserted by the hunk —
    /// the hunk added it; false when it modified pre-existing code.
    pub added: bool,
}

/// `from` depends on `to` through `symbol` — the rendering input for §9's
/// link lines (`#8, #9 -> #7 (validate_user defined in validation.rs)`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    pub from: usize,
    pub to: usize,
    /// Name of the shared symbol, when known.
    pub symbol: Option<String>,
    /// Repo-relative path of the `to` file — where `symbol` is defined.
    pub symbol_file: Option<String>,
}

/// Internal dependency edge, before deduplication.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct Edge {
    from: usize,
    to: usize,
    symbol: Option<String>,
    symbol_file: Option<String>,
}

/// Per-hunk facts the analysis needs.
#[derive(Debug)]
struct HunkInfo {
    id: usize,
    /// Repo-relative path (new side).
    path: String,
    /// The hunk's line ranges on both sides.
    span: HunkSpan,
    /// `(1-based new-side line, line content)` for inserted lines — the
    /// positions §8 per-line resolution queries. Empty for pure deletions.
    inserts: Vec<(usize, String)>,
    /// Whether the hunk may be queried at all (§7 step 4).
    queryable: bool,
    /// Symbols the hunk touches, classified for summaries (§7 step 5).
    /// Filled during resolution; empty for hunks never queried.
    symbols: Vec<TouchedSymbol>,
}

/// Run the structural analysis: one language server per `(entry, root)`
/// group (§6: several servers may run; v1 processes groups sequentially —
/// indexing dominates the cost either way), resolve every analyzed hunk,
/// and emit the graph's connected components.
pub async fn analyze(
    config: &RediffConfig,
    diff: &ParsedDiff,
    routes: &[FileRoute],
    repo: &Path,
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
    let mut edges: Vec<Edge> = Vec::new();

    for ((entry, root), file_indices) in group_analyzed_files(routes) {
        let cmd = &config.lsp[entry].cmd;
        tracing::info!(
            server = %cmd.join(" "),
            root = %root.display(),
            files = file_indices.len(),
            "starting language server"
        );
        let started = Instant::now();
        let mut server = LspServer::spawn(cmd, &root).await?;
        // Server-level failure is a hard fail (§8): readiness past the
        // fallback would make the whole stack fiction.
        server.wait_ready().await?;
        tracing::info!(
            server = %cmd.join(" "),
            ready_ms = started.elapsed().as_millis(),
            "language server ready"
        );

        for (position, file_index) in file_indices.iter().enumerate() {
            tracing::info!(
                file = %diff.files[*file_index].path,
                index = position + 1,
                total = file_indices.len(),
                "indexing file"
            );
            let started = Instant::now();
            if let Err(err) = resolve_file(
                &mut server,
                &diff.files[*file_index],
                &mut hunks,
                &spans,
                &repo,
                &mut edges,
            )
            .await
            {
                server.shutdown().await;
                return Err(err);
            }
            tracing::debug!(
                file = %diff.files[*file_index].path,
                ms = started.elapsed().as_millis(),
                "hunks resolved"
            );
        }

        server.shutdown().await;
    }

    Ok(Analysis {
        candidates: build_candidates(&hunks, &dedupe_edges(edges)),
    })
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

/// Build the hunk table and the span index (path → hunk new-side spans) for
/// every file that reaches the analysis flow. Mechanical files are excluded
/// entirely (§7 step 3).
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
/// new-side lines, deletions don't (§8: diff lines are 1-based).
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

/// One analyzed file's resolution state (§8), shared across its hunks: the
/// file's URI and working-tree lines, the span index and repo root every
/// location mapping needs, plus the mutable accumulators — the reference
/// cache and the edge list — the per-hunk pass feeds.
struct FileResolution<'a> {
    uri: &'a Uri,
    spans: &'a SpanIndex,
    /// Working-tree lines for declaration positions (§8); `None` when the
    /// file could not be read.
    lines: Option<&'a [&'a str]>,
    repo: &'a Path,
    /// References answers shared across the file's hunks: one query per
    /// distinct symbol, however many hunks touch it.
    ref_cache: HashMap<(String, u32, u32), Vec<Location>>,
    edges: &'a mut Vec<Edge>,
}

/// Resolve one analyzed file's hunks into edges, recording each hunk's
/// touched symbols on the hunk table for the summaries (§7 step 5).
/// Transient single-query failures cost the edge plus a warning (§8); a dead
/// stream propagates.
async fn resolve_file<L: LspClient>(
    client: &mut L,
    file: &ParsedFile,
    hunks: &mut [HunkInfo],
    spans: &SpanIndex,
    repo: &Path,
    edges: &mut Vec<Edge>,
) -> Result<(), RediffError> {
    let uri = path_to_uri(&repo.join(&file.path))?;
    let symbols = match client.document_symbol(&uri).await {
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
    };

    // Position resolution needs the working-tree text: servers resolve
    // positions against what they read from disk (rediff never `didOpen`s),
    // and query positions must land on tokens that resolve — keywords, doc
    // comments, and the like answer `null` (§8). Read lazily: only when a
    // queryable hunk exists. A missing file degrades to coarse positions
    // with a warning; the run continues.
    let contents = if hunks.iter().any(|h| h.path == file.path && h.queryable) {
        match tokio::fs::read_to_string(repo.join(&file.path)).await {
            Ok(text) => Some(text),
            Err(err) => {
                tracing::warn!(
                    "cannot read `{}` for position resolution — links may be missing: {err}",
                    file.path
                );
                None
            }
        }
    } else {
        None
    };
    let lines: Option<Vec<&str>> = contents.as_deref().map(|text| text.lines().collect());

    // Queryable hunks of this file, resolved one at a time; the indices let
    // the touched symbols land back on the (mutably borrowed) table.
    let targets: Vec<usize> = hunks
        .iter()
        .enumerate()
        .filter(|(_, hunk)| hunk.path == file.path && hunk.queryable)
        .map(|(index, _)| index)
        .collect();

    let mut resolution = FileResolution {
        uri: &uri,
        spans,
        lines: lines.as_deref(),
        repo,
        ref_cache: HashMap::new(),
        edges,
    };
    for index in targets {
        let touched = resolve_hunk(client, &hunks[index], &symbols, &mut resolution).await?;
        hunks[index].symbols = touched;
    }

    Ok(())
}

/// Resolve one queryable hunk: touched symbols via `documentSymbol` ranges,
/// edges via `references` from each symbol's declaration position, and a
/// definition walk for anonymous lines. Query positions must land on tokens
/// that resolve (§8): keywords, doc comments, and attributes answer `null`,
/// so touched symbols are queried at their name and anonymous lines walk
/// their identifier tokens in order.
///
/// Returns the hunk's touched symbols for the §7 step 5 summaries: a symbol
/// whose whole range the hunk inserted counts as added, one the hunk only
/// partially covers modified pre-existing code.
async fn resolve_hunk<L: LspClient>(
    client: &mut L,
    hunk: &HunkInfo,
    symbols: &[SymbolInformation],
    resolution: &mut FileResolution<'_>,
) -> Result<Vec<TouchedSymbol>, RediffError> {
    let mut touched: BTreeMap<(String, u32, u32), SymbolInformation> = BTreeMap::new();

    for (line, content) in &hunk.inserts {
        // §8 coordinates: diff lines are 1-based, LSP lines 0-based;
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
                // non-token positions answer `null` (§8), so walk the line's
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

    // The hunk's touched symbols for the §7 step 5 summaries. BTreeMap order
    // keeps the rendering deterministic.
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

/// One `references` query per touched symbol, feeding the resolution's edge
/// list: a reference landing inside another hunk's new-side span means the
/// hunks depend on each other. One query per distinct symbol — hunks sharing
/// a symbol reuse the cached answer instead of paying the round-trip again.
async fn record_reference_edges<L: LspClient>(
    client: &mut L,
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
            // never resolve (§8).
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
            // The referencing side is `from`; the symbol's hunk is
            // `to` — §9 renders links pointing at the definition.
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
            resolution.edges.push(Edge {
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
    // LSP lines are 0-based; diff lines are 1-based (§8).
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
) -> Option<Edge> {
    let path = relative_path(target_uri, repo)?;
    let to = hunk_at(spans, &path, target_line as usize + 1)?;
    if to == from {
        return None;
    }
    Some(Edge {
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
/// definition walk skips them (§8 probe: servers answer `null` outside real
/// tokens). Reserved words only — contextual ones still form queryable
/// tokens.
const RUST_KEYWORDS: &[&str] = &[
    "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum", "extern",
    "false", "fn", "for", "gen", "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut",
    "pub", "ref", "return", "self", "Self", "static", "struct", "super", "trait", "true", "type",
    "union", "unsafe", "use", "where", "while",
];

/// Word-boundary identifier tokens of one source line, as `(UTF-16 column,
/// token)` — the positions the definition walk queries (§8). Keywords are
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
/// UTF-16 units (§8), so astral characters count double.
fn utf16_column(line: &str, byte_index: usize) -> u32 {
    line[..byte_index]
        .chars()
        .map(|ch| u32::from(ch as u32 > 0xFFFF) + 1)
        .sum()
}

/// A position on a symbol's declaration: the first whole-word occurrence of
/// its name within the symbol's range, skipping comment lines. Server ranges
/// start at preceding doc comments and attributes (§8 probe), where positions
/// never resolve — the name is the reliable anchor. `None` without the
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
    // 1-based → 0-based (§8); diff lines always fit `u32` in practice —
    // the token gate bounds diff size (§7 step 2).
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
fn build_candidates(hunks: &[HunkInfo], edges: &[Edge]) -> Vec<Candidate> {
    let mut adjacency: HashMap<usize, BTreeSet<usize>> = HashMap::new();
    for hunk in hunks {
        adjacency.entry(hunk.id).or_default();
    }
    for edge in edges {
        adjacency.entry(edge.from).or_default().insert(edge.to);
        adjacency.entry(edge.to).or_default().insert(edge.from);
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
        let links = edges
            .iter()
            .filter(|edge| in_component.contains(&edge.from) && in_component.contains(&edge.to))
            .map(|edge| Link {
                from: edge.from,
                to: edge.to,
                symbol: edge.symbol.clone(),
                symbol_file: edge.symbol_file.clone(),
            })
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
            links,
        });
    }

    candidates
}

/// First-occurrence dedup, then a deterministic `(from, to, …)` order.
fn dedupe_edges(edges: Vec<Edge>) -> Vec<Edge> {
    let mut seen: HashSet<Edge> = HashSet::with_capacity(edges.len());
    let mut unique: Vec<Edge> = Vec::with_capacity(edges.len());
    for edge in edges {
        if seen.insert(edge.clone()) {
            unique.push(edge);
        }
    }
    unique.sort();
    unique
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use lsp_types::{Location, Range};

    use super::*;
    use crate::parse::{FileChange, ParsedFile};
    use crate::testutil::config;

    /// Canned-response mock (§13): scripted results per uri/position, every
    /// call recorded. `healthy` models the §8 distinction between transient
    /// query failures and a dead server stream.
    #[derive(Default)]
    struct MockLsp {
        symbols: HashMap<String, Vec<SymbolInformation>>,
        references: HashMap<(String, u32), Result<Vec<Location>, String>>,
        definitions: HashMap<(String, u32), Option<(Uri, Range)>>,
        fail_document_symbol: bool,
        healthy: bool,
        calls: Vec<String>,
    }

    impl MockLsp {
        fn new() -> Self {
            Self {
                healthy: true,
                ..Default::default()
            }
        }
    }

    // Mock bodies are synchronous by design; the trait shape dictates
    // `async`.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    impl LspClient for MockLsp {
        async fn wait_ready(&mut self) -> Result<(), RediffError> {
            self.calls.push("wait_ready".to_string());
            Ok(())
        }

        async fn document_symbol(
            &mut self,
            uri: &Uri,
        ) -> Result<Vec<SymbolInformation>, RediffError> {
            self.calls.push(format!("document_symbol:{}", uri.as_str()));
            if self.fail_document_symbol {
                return Err(RediffError::Lsp("mock: documentSymbol failed".to_string()));
            }
            Ok(self.symbols.get(uri.as_str()).cloned().unwrap_or_default())
        }

        async fn references(
            &mut self,
            uri: &Uri,
            position: Position,
        ) -> Result<Vec<Location>, RediffError> {
            self.calls.push(format!(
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
            &mut self,
            uri: &Uri,
            position: Position,
        ) -> Result<Option<(Uri, Range)>, RediffError> {
            self.calls.push(format!(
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

        fn stream_healthy(&self) -> bool {
            self.healthy
        }

        async fn shutdown(&mut self) {
            self.calls.push("shutdown".to_string());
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
            context: None,
            lines,
            raw: String::new(),
        }
    }

    fn file(path: &str, change: FileChange, hunks: Vec<ParsedHunk>) -> ParsedFile {
        ParsedFile {
            change,
            path: path.to_string(),
            old_path: None,
            binary: false,
            header: String::new(),
            hunks,
        }
    }

    /// Resolve every file against the mock, exactly as `analyze` would for
    /// one server group. Returns the edges plus the hunk table with its
    /// touched symbols filled in (§7 step 5).
    async fn resolve_all(
        mock: &mut MockLsp,
        diff: &ParsedDiff,
        routes: &[FileRoute],
        repo: &Path,
    ) -> Result<(Vec<Edge>, Vec<HunkInfo>), RediffError> {
        let (mut hunks, spans) = build_hunk_table(diff, routes);
        let mut edges = Vec::new();
        for (index, file) in diff.files.iter().enumerate() {
            if matches!(routes.get(index), Some(FileRoute::Analyzed { .. })) {
                resolve_file(mock, file, &mut hunks, &spans, repo, &mut edges).await?;
            }
        }
        Ok((edges, hunks))
    }

    fn candidates_of(hunks: &[HunkInfo], edges: Vec<Edge>) -> Vec<Candidate> {
        build_candidates(hunks, &dedupe_edges(edges))
    }

    #[tokio::test]
    async fn no_lsp_makes_every_hunk_a_standalone_candidate() {
        // --no-lsp: analyze returns without touching a server — each hunk
        // its own candidate, ready for the LLM to group on file/line alone.
        let dir = TempDir::new().expect("temp dir");
        let diff = ParsedDiff {
            files: vec![
                file(
                    "src/a.rs",
                    FileChange::Modified,
                    vec![hunk(0, 1, 1, vec![insert("a\n")])],
                ),
                file(
                    "src/b.rs",
                    FileChange::Modified,
                    vec![hunk(1, 1, 1, vec![insert("b\n")])],
                ),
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

        let analysis = analyze(&config, &diff, &routes, dir.path())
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
                    FileChange::Modified,
                    vec![hunk(
                        0,
                        10,
                        3,
                        vec![context("prev\n"), insert("fn foo() {\n"), context("}\n")],
                    )],
                ),
                file(
                    "src/b.rs",
                    FileChange::Modified,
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

        let (edges, hunks) = resolve_all(&mut mock, &diff, &routes, repo)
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
                    FileChange::Modified,
                    vec![
                        hunk(0, 10, 3, vec![insert("x0\n")]),
                        hunk(1, 30, 2, vec![insert("x1\n")]),
                    ],
                ),
                file(
                    "src/b.rs",
                    FileChange::Modified,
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

        let (edges, _hunks) = resolve_all(&mut mock, &diff, &routes, repo)
            .await
            .expect("resolve");

        let references_calls = mock
            .calls
            .iter()
            .filter(|call| call.starts_with("references:"))
            .count();
        assert_eq!(
            references_calls, 1,
            "one query per symbol: {:?}",
            mock.calls
        );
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
                file(
                    "src/a.rs",
                    FileChange::Modified,
                    vec![hunk(0, 1, 1, vec![insert("a\n")])],
                ),
                file(
                    "src/b.rs",
                    FileChange::Modified,
                    vec![hunk(1, 1, 1, vec![insert("b\n")])],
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
        let (edges, hunks) = resolve_all(&mut mock, &diff, &routes, repo)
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
                    FileChange::Modified,
                    vec![hunk(
                        0,
                        5,
                        2,
                        vec![insert("use crate::thing::Thing;\n"), context("x\n")],
                    )],
                ),
                file(
                    "src/b.rs",
                    FileChange::Modified,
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

        let (edges, hunks) = resolve_all(&mut mock, &diff, &routes, repo)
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
                file(
                    "src/a.rs",
                    FileChange::Modified,
                    vec![hunk(0, 1, 1, vec![insert("a\n")])],
                ),
                file(
                    "src/gone.rs",
                    FileChange::Deleted,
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

        let mut mock = MockLsp::new();
        let (_edges, hunks) = resolve_all(&mut mock, &diff, &routes, repo)
            .await
            .expect("resolve");

        // The deleted file is never touched by the client…
        assert!(
            !mock.calls.iter().any(|call| call.contains("gone")),
            "{:?}",
            mock.calls
        );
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
                FileChange::Modified,
                vec![hunk(0, 5, 0, vec![delete("old\n"), delete("older\n")])],
            )],
        };
        let routes = vec![FileRoute::Analyzed {
            entry: 0,
            root: repo.to_path_buf(),
        }];

        let mut mock = MockLsp::new();
        resolve_all(&mut mock, &diff, &routes, repo)
            .await
            .expect("resolve");

        // File-level documentSymbol happens; no per-hunk queries follow.
        assert_eq!(mock.calls.len(), 1, "{:?}", mock.calls);
        assert!(mock.calls[0].starts_with("document_symbol:"));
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
                    FileChange::Modified,
                    vec![hunk(
                        0,
                        10,
                        3,
                        vec![context("prev\n"), insert("fn foo() {\n"), context("}\n")],
                    )],
                ),
                file(
                    "src/b.rs",
                    FileChange::Modified,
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
        // The references call fails — transiently (§8): warning, missing
        // edge, run continues.
        mock.references.insert(
            (uri_a.as_str().to_string(), 9),
            Err("mock: transient failure".to_string()),
        );

        let (edges, _hunks) = resolve_all(&mut mock, &diff, &routes, repo)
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
                FileChange::Modified,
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

        let err = resolve_all(&mut mock, &diff, &routes, repo)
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
                FileChange::Modified,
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
        resolve_all(&mut mock, &diff, &routes, repo)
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
                FileChange::Modified,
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

        let (_edges, hunks) = resolve_all(&mut mock, &diff, &routes, repo)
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
        // An emoji is two UTF-16 code units (§8): `x` sits at byte 6 → column 4.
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
        // Server-style range: starts at the doc comment (0-based), per the probe.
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
                FileChange::Modified,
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

        let (edges, _hunks) = resolve_all(&mut mock, &diff, &routes, repo)
            .await
            .expect("resolve");

        assert_eq!(
            edges,
            vec![Edge {
                from: 1,
                to: 0,
                symbol: Some("foo".to_string()),
                symbol_file: Some("src/a.rs".to_string()),
            }]
        );
        // The query landed on `foo` in `pub fn foo()` (line 1, column 7) —
        // not on the doc-comment range start (line 0), where servers answer
        // `null` (§8 probe).
        assert!(
            mock.calls
                .contains(&format!("references:{}:1:7", uri_a.as_str())),
            "{:?}",
            mock.calls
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
            FileRoute::Mechanical(crate::routing::MechanicalReason::Binary),
        ];
        let groups = group_analyzed_files(&routes);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[&(0, "/a".into())], vec![0, 1]);
        assert_eq!(groups[&(1, "/b".into())], vec![2]);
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
            Edge {
                from: 0,
                to: 1,
                symbol: None,
                symbol_file: None,
            },
            Edge {
                from: 1,
                to: 2,
                symbol: None,
                symbol_file: None,
            },
            // Duplicate — deduped.
            Edge {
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
}
