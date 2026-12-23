use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    path::Path,
};

use crate::{
    LSPClient,
    config::ContextMode,
    llm::GroupResponse,
    observer::{self, SplitEvent, SplitObserver},
};
use diffy::{
    Line,
    patch_set::{FileOperation, ParseOptions, PatchKind, PatchSet},
};
use lsp_types::SymbolKind;
use topological_sort::TopologicalSort;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct HunkId(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineRange {
    pub start: usize,
    pub len: usize,
}

impl LineRange {
    const fn contains(&self, line: usize) -> bool {
        if self.len == 0 {
            line == self.start
        } else {
            line >= self.start && line < self.start + self.len
        }
    }

    /// A `@@` header range, diffy-style: a bare start for a single
    /// line, `start,len` otherwise (including `0,0` for an empty
    /// side).
    fn header(&self) -> String {
        if self.len == 1 {
            self.start.to_string()
        } else {
            format!("{},{}", self.start, self.len)
        }
    }

    /// `start-end` (1-based, inclusive) for a range with lines; a
    /// zero-length range is a single insertion/deletion point, shown
    /// as just its start.
    fn format(&self) -> String {
        if self.len == 0 {
            self.start.to_string()
        } else {
            format!("{}-{}", self.start, self.start + self.len - 1)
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
    /// The whole `diff --git` section, verbatim. The pre-`@@`
    /// header is a prefix of it (see [`Self::header_text`]).
    pub section: String,
    pub hunks: Vec<HunkId>,
}

impl FileChange {
    /// Old/new paths and kind from a diffy file operation.
    fn paths_and_kind(
        operation: &FileOperation<'_, str>,
    ) -> (Option<String>, Option<String>, FileKind) {
        match operation {
            FileOperation::Create(new) => (None, Some(strip_git_prefix(new)), FileKind::Created),
            FileOperation::Delete(old) => (Some(strip_git_prefix(old)), None, FileKind::Deleted),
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
        }
    }

    /// The pre-`@@` part of the section (extended headers, modes,
    /// hashes): everything before the first hunk, or the whole
    /// section for files without hunks.
    fn header_text(&self) -> &str {
        if self.section.starts_with("@@ ") {
            return "";
        }
        match self.section.find("\n@@ ") {
            Some(at) => &self.section[..=at],
            None => &self.section,
        }
    }

    /// Append the pre-`@@` header, ensuring it ends with a newline.
    fn push_header(&self, out: &mut String) {
        Self::push_text(out, self.header_text());
    }

    /// Append the whole `diff --git` section, ensuring it ends with
    /// a newline.
    fn push_section(&self, out: &mut String) {
        Self::push_text(out, &self.section);
    }

    fn push_text(out: &mut String, text: &str) {
        out.push_str(text);
        if !text.ends_with('\n') {
            out.push('\n');
        }
    }
}

/// How a hunk touches a symbol, as shown to the model in
/// [`DiffArranger::summary`]: `+` added, `-` deleted, `~` modified
/// but still present, ahead of the symbol's kind and name
/// (`~function name`, `+interface name`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SymbolChange {
    Added,
    Deleted,
    Modified,
}

impl SymbolChange {
    pub const fn marker(self) -> &'static str {
        match self {
            Self::Added => "+",
            Self::Deleted => "-",
            Self::Modified => "~",
        }
    }
}

/// A symbol a hunk touches, with what the hunk does to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TouchedSymbol {
    pub name: String,
    pub change: SymbolChange,
    /// LSP kind reported by the server, when it provided one. The
    /// summary renders it before the name (`~function name`); an
    /// absent or unrecognised kind renders as the bare name.
    pub kind: Option<SymbolKind>,
}

impl TouchedSymbol {
    pub fn new(name: impl Into<String>, change: SymbolChange, kind: Option<SymbolKind>) -> Self {
        Self {
            name: name.into(),
            change,
            kind,
        }
    }

    /// `~function name`, `+interface name`, or `~name` when the
    /// server reported no (recognised) kind — the summary's symbol
    /// spelling.
    pub fn render(&self) -> String {
        self.render_with_marker(self.change.marker())
    }

    /// As [`Self::render`], but a symbol on a created/deleted file
    /// is added/deleted by definition, whatever classification it
    /// was stored with. The kind, if any, is kept either way.
    pub fn render_for(&self, kind: FileKind) -> String {
        match kind {
            FileKind::Created => self.render_with_marker("+"),
            FileKind::Deleted => self.render_with_marker("-"),
            _ => self.render(),
        }
    }

    fn render_with_marker(&self, marker: &str) -> String {
        self.kind.and_then(kind_label).map_or_else(
            || format!("{marker}{}", self.name),
            |label| format!("{marker}{label} {}", self.name),
        )
    }
}

/// Lowercase label for an LSP symbol kind, as shown before the name
/// in the summary. `None` for values outside the known set (a newer
/// server may invent kinds this build predates), so the name renders
/// bare rather than with a made-up label.
const fn kind_label(kind: SymbolKind) -> Option<&'static str> {
    Some(match kind {
        SymbolKind::FILE => "file",
        SymbolKind::MODULE => "module",
        SymbolKind::NAMESPACE => "namespace",
        SymbolKind::PACKAGE => "package",
        SymbolKind::CLASS => "class",
        SymbolKind::METHOD => "method",
        SymbolKind::PROPERTY => "property",
        SymbolKind::FIELD => "field",
        SymbolKind::CONSTRUCTOR => "constructor",
        SymbolKind::ENUM => "enum",
        SymbolKind::INTERFACE => "interface",
        SymbolKind::FUNCTION => "function",
        SymbolKind::VARIABLE => "variable",
        SymbolKind::CONSTANT => "constant",
        SymbolKind::STRING => "string",
        SymbolKind::NUMBER => "number",
        SymbolKind::BOOLEAN => "boolean",
        SymbolKind::ARRAY => "array",
        SymbolKind::OBJECT => "object",
        SymbolKind::KEY => "key",
        SymbolKind::NULL => "null",
        SymbolKind::ENUM_MEMBER => "enum-member",
        SymbolKind::STRUCT => "struct",
        SymbolKind::EVENT => "event",
        SymbolKind::OPERATOR => "operator",
        SymbolKind::TYPE_PARAMETER => "type-parameter",
        _ => return None,
    })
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
    /// Index into `DiffArranger::full_hunks`: the whole `@@` hunk
    /// this cluster was cut from, kept for full-context display.
    pub parent: usize,
    /// This cluster's lines: only the change cluster plus a few
    /// context lines (see `FullHunk::split`).
    pub lines: Vec<DiffLine>,
    /// 1-based old/new line numbers of this cluster's deletions
    /// and insertions, for expanding the parent at render time.
    pub changed_old: Vec<usize>,
    pub changed_new: Vec<usize>,
}

/// A hunk's lines walked once, in 1-based line numbers: which new
/// lines are context vs insertions, which old lines are deleted, and
/// how context lines pair old and new numbers.
#[derive(Debug, Default)]
struct HunkScan {
    new_kind: HashMap<usize, char>, // ' ' context, '+' inserted
    changed_new: HashSet<usize>,
    changed_old: HashSet<usize>,
    new_to_old: HashMap<usize, usize>,
}

impl HunkScan {
    /// Whether a definition from the old file is touched by this
    /// hunk: some deleted line falls inside its old span.
    fn touches_old_span(&self, def: &crate::Definition) -> bool {
        let (start, end) = def.span();
        self.changed_old
            .iter()
            .any(|line| *line >= start && *line <= end)
    }
}

impl Hunk {
    /// Walk this hunk's lines into a [`HunkScan`].
    fn scan(&self) -> HunkScan {
        let mut scan = HunkScan::default();
        let (mut old_line, mut new_line) = (self.old_range.start, self.new_range.start);
        for line in &self.lines {
            match line {
                DiffLine::Insert(_) => {
                    scan.new_kind.insert(new_line, '+');
                    scan.changed_new.insert(new_line);
                    new_line += 1;
                }
                DiffLine::Delete(_) => {
                    scan.changed_old.insert(old_line);
                    old_line += 1;
                }
                DiffLine::Context(_) => {
                    scan.new_kind.insert(new_line, ' ');
                    scan.new_to_old.insert(new_line, old_line);
                    old_line += 1;
                    new_line += 1;
                }
            }
        }
        scan
    }

    /// Classify a definition that still exists in the new file
    /// against this hunk: an inserted definition line is an addition;
    /// a change inside a surviving definition's span is a modification;
    /// a hunk that only touches context around the definition is not
    /// a touch.
    fn classify_symbol(&self, scan: &HunkScan, def: &crate::Definition) -> Option<SymbolChange> {
        let (start, end) = def.span();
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
            let offset = self.old_range.start.cast_signed() - self.new_range.start.cast_signed();
            let old_start = start.cast_signed() + offset;
            if old_start > 0 {
                let old_start = old_start.cast_unsigned();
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

    /// The path and line range to show for this hunk: the side that
    /// has lines. A deleted file has no new path and a zero-length
    /// new range, and a pure deletion in a modified file likewise has
    /// no new lines — prefer the new side when it has content, else
    /// the old.
    fn display<'a>(&self, file: &'a FileChange) -> (&'a str, LineRange) {
        if self.new_range.len > 0 {
            (file.new_path.as_deref().unwrap_or("?"), self.new_range)
        } else if self.old_range.len > 0 {
            (file.old_path.as_deref().unwrap_or("?"), self.old_range)
        } else if file.new_path.is_some() {
            (file.new_path.as_deref().unwrap_or("?"), self.new_range)
        } else {
            (file.old_path.as_deref().unwrap_or("?"), self.old_range)
        }
    }
}

/// One body line of a `@@` hunk, as diffy parsed it. The text keeps
/// its trailing newline when the source line had one; a missing
/// newline is what makes the renderer append the
/// `\ No newline at end of file` marker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffLine {
    Context(String),
    Delete(String),
    Insert(String),
}

impl DiffLine {
    fn from_diffy(line: &Line<'_, str>) -> Self {
        match line {
            Line::Context(text) => Self::Context((*text).to_string()),
            Line::Delete(text) => Self::Delete((*text).to_string()),
            Line::Insert(text) => Self::Insert((*text).to_string()),
        }
    }

    fn text(&self) -> &str {
        match self {
            Self::Context(text) | Self::Delete(text) | Self::Insert(text) => text,
        }
    }

    const fn sign(&self) -> char {
        match self {
            Self::Context(_) => ' ',
            Self::Delete(_) => '-',
            Self::Insert(_) => '+',
        }
    }

    const fn is_change(&self) -> bool {
        !matches!(self, Self::Context(_))
    }

    /// Append this line, mirroring diffy's formatter: blank context
    /// lines carry no prefix, and a line without a trailing newline
    /// is followed by the `\\ No newline at end of file` marker.
    fn render_into(&self, out: &mut String) {
        if !(self.sign() == ' ' && self.text() == "\n") {
            out.push(self.sign());
        }
        out.push_str(self.text());
        if !self.text().ends_with('\n') {
            out.push_str("\n\\ No newline at end of file\n");
        }
    }
}

/// One `@@` hunk as diffy parsed it, before splitting into change
/// clusters. Kept so `render()` can show a selected cluster with
/// the full context the diff was requested with.
#[derive(Debug, Clone)]
pub struct FullHunk {
    pub file: usize,
    pub old_range: LineRange,
    pub new_range: LineRange,
    pub func_context: Option<String>,
    pub lines: Vec<DiffLine>,
}

impl FullHunk {
    /// Build from a diffy hunk, keeping its parsed lines as owned
    /// `DiffLine`s. diffy's `function_context` keeps the header
    /// line's trailing newline; strip it so `func_context` stays
    /// single-line.
    fn from_diffy(file: usize, hunk: &diffy::Hunk<'_, str>) -> Self {
        let func_context = hunk
            .function_context()
            .map(|ctx| ctx.trim_end_matches('\n').to_string());
        Self {
            file,
            old_range: LineRange {
                start: hunk.old_range().start(),
                len: hunk.old_range().len(),
            },
            new_range: LineRange {
                start: hunk.new_range().start(),
                len: hunk.new_range().len(),
            },
            func_context,
            lines: hunk.lines().iter().map(DiffLine::from_diffy).collect(),
        }
    }

    /// Cut this hunk into grouping clusters (see [`Self::split`]),
    /// assigning ids from `next_id`. Only the first cluster carries
    /// the hunk's function context; sharing it would link every
    /// cluster of the file into one candidate.
    fn into_clusters(self, parent: usize, next_id: &mut u32) -> Vec<Hunk> {
        self.split()
            .into_iter()
            .enumerate()
            .map(|(segment_index, segment)| {
                let id = HunkId(*next_id);
                *next_id += 1;
                Hunk {
                    id,
                    file: self.file,
                    old_range: LineRange {
                        start: segment.old_start,
                        len: segment.old_len,
                    },
                    new_range: LineRange {
                        start: segment.new_start,
                        len: segment.new_len,
                    },
                    func_context: if segment_index == 0 {
                        self.func_context.clone()
                    } else {
                        None
                    },
                    symbols: Vec::new(),
                    depends_on: Vec::new(),
                    parent,
                    lines: self.lines[segment.range].to_vec(),
                    changed_old: segment.changed_old,
                    changed_new: segment.changed_new,
                }
            })
            .collect()
    }

    /// Cut this hunk into change clusters: maximal runs of changes
    /// separated by at most `SPLIT_GAP` context lines, each padded
    /// with up to `SPLIT_CONTEXT` context lines. A hunk with no
    /// changes (not expected from git) stays a single segment.
    fn split(&self) -> Vec<HunkSegment> {
        let lines = &self.lines;
        if lines.is_empty() {
            return Vec::new();
        }
        let mut old_before = Vec::with_capacity(lines.len());
        let mut new_before = Vec::with_capacity(lines.len());
        let mut old_num: Vec<Option<usize>> = Vec::with_capacity(lines.len());
        let mut new_num: Vec<Option<usize>> = Vec::with_capacity(lines.len());
        let (mut old, mut new) = (self.old_range.start, self.new_range.start);
        for line in lines {
            old_before.push(old);
            new_before.push(new);
            match line {
                DiffLine::Context(_) => {
                    old_num.push(Some(old));
                    new_num.push(Some(new));
                    old += 1;
                    new += 1;
                }
                DiffLine::Delete(_) => {
                    old_num.push(Some(old));
                    new_num.push(None);
                    old += 1;
                }
                DiffLine::Insert(_) => {
                    old_num.push(None);
                    new_num.push(Some(new));
                    new += 1;
                }
            }
        }
        let change_indices: Vec<usize> = lines
            .iter()
            .enumerate()
            .filter_map(|(i, line)| line.is_change().then_some(i))
            .collect();
        let groups: Vec<(usize, usize)> = if change_indices.is_empty() {
            vec![(0, lines.len().saturating_sub(1))]
        } else {
            let mut groups = Vec::new();
            let mut first = change_indices[0];
            let mut prev = change_indices[0];
            for &idx in &change_indices[1..] {
                // Every line between two changes is context.
                if idx - prev - 1 > SPLIT_GAP {
                    groups.push((first, prev));
                    first = idx;
                }
                prev = idx;
            }
            groups.push((first, prev));
            groups
        };
        let mut segments = Vec::new();
        let mut prev_end = 0usize;
        for (g, &(first, last)) in groups.iter().enumerate() {
            let start = if g == 0 {
                first.saturating_sub(SPLIT_CONTEXT)
            } else {
                first.saturating_sub(SPLIT_CONTEXT).max(prev_end)
            };
            let end = match groups.get(g + 1) {
                Some(&(next_first, _)) => (last + 1 + SPLIT_CONTEXT)
                    .min(next_first.saturating_sub(SPLIT_CONTEXT).max(start + 1)),
                None => (last + 1 + SPLIT_CONTEXT).min(lines.len()),
            };
            let end = end.max(start + 1).min(lines.len());
            prev_end = end;
            let mut segment = HunkSegment {
                range: start..end,
                old_start: old_before[start],
                old_len: old_num[start..end].iter().filter(|n| n.is_some()).count(),
                new_start: new_before[start],
                new_len: new_num[start..end].iter().filter(|n| n.is_some()).count(),
                changed_old: Vec::new(),
                changed_new: Vec::new(),
            };
            for (i, line) in lines[start..end].iter().enumerate() {
                match line {
                    DiffLine::Delete(_) => segment.changed_old.push(old_num[start + i].unwrap()),
                    DiffLine::Insert(_) => segment.changed_new.push(new_num[start + i].unwrap()),
                    DiffLine::Context(_) => {}
                }
            }
            segments.push(segment);
        }
        segments
    }

    /// Render this hunk for the chunk whose edits are the line numbers
    /// in `changed_old`/`changed_new`. Those edits render as `-`/`+`;
    /// everything else renders as the file's *modified* content in
    /// plain context, so the chunk reads as the whole file in its final
    /// state with only this chunk's edits marked. An other chunk's
    /// inserted or replaced line already carries its new content, which
    /// becomes the context line on both sides; an other chunk's deleted
    /// line is absent from the modified file and drops out without
    /// punching a hole — the context around it simply meets. Nothing is
    /// dropped mid-hunk, so the kept lines are one contiguous run: a
    /// single whole-file `@@` section, and no change-free section (the
    /// empty hunk marker a file's clusters spread over chunks used to
    /// leave behind). Selecting every cluster transforms nothing and
    /// reproduces the full hunk exactly.
    fn expand(&self, changed_old: &HashSet<usize>, changed_new: &HashSet<usize>) -> String {
        // The lines this chunk renders, each with its old/new numbers
        // (a `-` carries no new number, a `+` no old one). Context and
        // the chunk's own edits pass through with their numbers; an
        // other chunk's insertion becomes a context line taking the
        // current numbers on both sides, and its deletion consumes
        // nothing.
        let mut rendered: Vec<(Cow<'_, DiffLine>, Option<usize>, Option<usize>)> = Vec::new();
        let (mut old_line, mut new_line) = (self.old_range.start, self.new_range.start);
        for line in &self.lines {
            match line {
                DiffLine::Context(_) => {
                    rendered.push((Cow::Borrowed(line), Some(old_line), Some(new_line)));
                    old_line += 1;
                    new_line += 1;
                }
                DiffLine::Delete(_) => {
                    // This chunk's deletion renders; another's is gone
                    // from the modified file and leaves no line behind.
                    if changed_old.contains(&old_line) {
                        rendered.push((Cow::Borrowed(line), Some(old_line), None));
                        old_line += 1;
                    }
                }
                DiffLine::Insert(text) => {
                    if changed_new.contains(&new_line) {
                        // This chunk's insertion renders as a `+`.
                        rendered.push((Cow::Borrowed(line), None, Some(new_line)));
                    } else {
                        // Another chunk's insertion/replacement: the
                        // modified file already carries this content,
                        // so it is context on both sides, taking the
                        // numbers the counters stand at.
                        rendered.push((
                            Cow::Owned(DiffLine::Context(text.clone())),
                            Some(old_line),
                            Some(new_line),
                        ));
                        old_line += 1;
                    }
                    new_line += 1;
                }
            }
        }
        if rendered.is_empty() {
            return String::new();
        }
        // The numbers are contiguous per side — every emitted line
        // advances the side it carries — so the header describes
        // exactly the lines the body holds. The new side counts the
        // modified file's true lines; the old side counts the
        // rendered sequence, which another chunk's vanished deletion
        // shifts — that line is absent from the modified file too.
        let old_header = LineRange {
            start: rendered
                .iter()
                .find_map(|(_, old, _)| *old)
                .unwrap_or(self.old_range.start),
            len: rendered.iter().filter(|(_, old, _)| old.is_some()).count(),
        }
        .header();
        let new_header = LineRange {
            start: rendered
                .iter()
                .find_map(|(_, _, new)| *new)
                .unwrap_or(self.new_range.start),
            len: rendered.iter().filter(|(_, _, new)| new.is_some()).count(),
        }
        .header();
        let mut section = format!("@@ -{old_header} +{new_header} @@");
        if let Some(ctx) = &self.func_context {
            section.push(' ');
            section.push_str(ctx);
        }
        section.push('\n');
        for (line, _, _) in &rendered {
            line.render_into(&mut section);
        }
        section
    }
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
    /// Change clusters: the units the model groups.
    pub hunks: Vec<Hunk>,
    /// The unsplit `@@` hunks the clusters were cut from.
    pub full_hunks: Vec<FullHunk>,
}

impl DiffArranger {
    /// Slice a diff into its `diff --git` sections, verbatim.
    /// diffy discards the extended headers (modes, hashes) that
    /// `render()` needs, so the raw text is kept per section.
    fn split_sections(diff: &str) -> Result<Vec<String>, RearrangeError> {
        let mut sections: Vec<String> = Vec::new();
        for line in diff.split_inclusive('\n') {
            if line.starts_with("diff --git ") {
                sections.push(String::new());
            }
            match sections.last_mut() {
                Some(section) => section.push_str(line),
                None if !line.trim().is_empty() => {
                    return Err(RearrangeError::Parse(
                        "content before the first `diff --git` line".into(),
                    ));
                }
                None => {}
            }
        }
        Ok(sections)
    }

    pub fn parse(diff: &str) -> Result<Self, RearrangeError> {
        let sections = Self::split_sections(diff)?;
        // Blank input reaches here only when there is no `diff --git`
        // section at all (non-blank preambles errored out above): an
        // empty diff is a valid, empty arranger, not a parse error.
        if sections.is_empty() {
            return Ok(Self {
                files: Vec::new(),
                hunks: Vec::new(),
                full_hunks: Vec::new(),
            });
        }

        let mut files: Vec<FileChange> = Vec::new();
        let mut hunks: Vec<Hunk> = Vec::new();
        let mut full_hunks: Vec<FullHunk> = Vec::new();
        let mut next_id = 0u32;
        let mut patches = PatchSet::parse(diff, ParseOptions::gitdiff());
        for (index, section) in sections.into_iter().enumerate() {
            let Some(result) = patches.next() else {
                return Err(RearrangeError::Parse(format!(
                    "section {index}: no patch found"
                )));
            };
            let file_patch =
                result.map_err(|e| RearrangeError::Parse(format!("section {index}: {e}")))?;
            let (old_path, new_path, kind) = FileChange::paths_and_kind(file_patch.operation());
            let binary = file_patch.patch().is_binary();

            let mut file_hunks = Vec::new();
            if let PatchKind::Text(text_patch) = file_patch.patch() {
                // A diff requested with a huge unified context
                // merges every change in a file into one hunk,
                // which the model could only ever take whole.
                // Cut it into change clusters so each one can be
                // grouped on its own; the full hunk is kept for
                // full-context display at render time.
                for hunk in text_patch.hunks() {
                    let full = FullHunk::from_diffy(index, hunk);
                    let parent = full_hunks.len();
                    let clusters = full.clone().into_clusters(parent, &mut next_id);
                    file_hunks.extend(clusters.iter().map(|h| h.id));
                    hunks.extend(clusters);
                    full_hunks.push(full);
                }
            }
            files.push(FileChange {
                old_path,
                new_path,
                kind: if binary { FileKind::Binary } else { kind },
                section,
                hunks: file_hunks,
            });
        }
        if patches.next().is_some() {
            return Err(RearrangeError::Parse("more patches than sections".into()));
        }
        Ok(Self {
            files,
            hunks,
            full_hunks,
        })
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
                self.enrich_file(lsp, *file_index, new_path, old_contents, observer)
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
        let mut by_dependent: HashMap<HunkId, HashSet<HunkId>> = HashMap::new();
        for (dependent, dependency) in edges {
            by_dependent
                .entry(dependent)
                .or_default()
                .insert(dependency);
        }
        for hunk in &mut self.hunks {
            let mut deps: Vec<HunkId> = by_dependent
                .remove(&hunk.id)
                .unwrap_or_default()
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
        observer: Option<&dyn SplitObserver>,
    ) -> Vec<(HunkId, HunkId)> {
        let edges: Vec<(HunkId, HunkId)> = Vec::new();
        let definitions = match lsp.definitions_in_file(Path::new(new_path), observer).await {
            Ok(defs) => defs,
            Err(err) => {
                tracing::warn!("enrichment skipped for {new_path}: {err}");
                return edges;
            }
        };
        if definitions.iter().all(|def| def.name.is_none()) {
            return edges;
        }
        self.enrich_symbols(lsp, file_index, &definitions, old_contents, observer)
            .await;
        let edges = self
            .reference_edges(lsp, file_index, new_path, &definitions, observer)
            .await;
        tracing::debug!(
            "enriched {new_path}: {} symbol(s), {} dependency edge(s)",
            definitions.len(),
            edges.len()
        );
        edges
    }

    /// Tag this file's hunks with the symbols they touch: definitions
    /// still present in the new file, classified from each hunk's own
    /// `+`/`-`/context lines, plus definitions defined in the old
    /// text but gone from the new file.
    async fn enrich_symbols(
        &mut self,
        lsp: &mut LSPClient,
        file_index: usize,
        definitions: &[crate::Definition],
        old_contents: &HashMap<String, String>,
        observer: Option<&dyn SplitObserver>,
    ) {
        // Walk each hunk's lines once; both passes below classify
        // against the cached scans.
        let scans: Vec<(usize, HunkScan)> = self
            .hunks
            .iter()
            .enumerate()
            .filter(|(_, hunk)| hunk.file == file_index)
            .map(|(index, hunk)| (index, hunk.scan()))
            .collect();
        for (index, scan) in &scans {
            let hunk = &mut self.hunks[*index];
            for def in definitions {
                let Some(name) = &def.name else { continue };
                if let Some(change) = hunk.classify_symbol(scan, def)
                    && !hunk.symbols.iter().any(|symbol| symbol.name == *name)
                {
                    hunk.symbols
                        .push(TouchedSymbol::new(name.clone(), change, def.kind));
                }
            }
            hunk.symbols.sort_by(|a, b| a.name.cmp(&b.name));
        }
        // Deleted symbols: defined in the old text, absent from the
        // new file, and their old span is touched by this hunk.
        let Some(old_path) = self.files[file_index].old_path.clone() else {
            return;
        };
        let Some(old_text) = old_contents.get(&old_path) else {
            return;
        };
        let new_names: HashSet<&str> = definitions
            .iter()
            .filter_map(|def| def.name.as_deref())
            .collect();
        match lsp
            .definitions_in_content(Path::new(&old_path), old_text, observer)
            .await
        {
            Ok(old_definitions) => {
                for (index, scan) in &scans {
                    let hunk = &mut self.hunks[*index];
                    for def in &old_definitions {
                        let Some(name) = &def.name else { continue };
                        if new_names.contains(name.as_str())
                            || hunk.symbols.iter().any(|s| s.name == *name)
                            || !scan.touches_old_span(def)
                        {
                            continue;
                        }
                        hunk.symbols.push(TouchedSymbol::new(
                            name.clone(),
                            SymbolChange::Deleted,
                            def.kind,
                        ));
                    }
                    hunk.symbols.sort_by(|a, b| a.name.cmp(&b.name));
                }
            }
            Err(err) => {
                tracing::warn!("old-side definitions for {old_path} unavailable: {err}");
            }
        }
    }

    /// Resolve references for each distinct definition: hunks
    /// containing a reference depend on the defining hunk.
    async fn reference_edges(
        &self,
        lsp: &mut LSPClient,
        file_index: usize,
        new_path: &str,
        definitions: &[crate::Definition],
        observer: Option<&dyn SplitObserver>,
    ) -> Vec<(HunkId, HunkId)> {
        let mut edges = Vec::new();
        let mut seen_defs: HashSet<(String, u32, u32)> = HashSet::new();
        for def in definitions {
            let Some(name) = &def.name else { continue };
            if !seen_defs.insert((
                name.clone(),
                def.range.start.line,
                def.range.start.character,
            )) {
                continue;
            }
            let Some(defining) = self.defining_hunk(file_index, def.span()) else {
                continue;
            };
            let references = match lsp
                .find_references(Path::new(new_path), def.range.start, observer)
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

    /// The defining cluster for a definition span: the one whose
    /// tight range holds the definition line, or whose changes fall
    /// inside the span (a body edit, whose definition line itself is
    /// unchanged context).
    fn defining_hunk(&self, file_index: usize, (start, end): (usize, usize)) -> Option<HunkId> {
        self.hunks
            .iter()
            .filter(|h| h.file == file_index)
            .find(|h| {
                h.new_range.contains(start)
                    || h.changed_new
                        .iter()
                        .any(|line| *line >= start && *line <= end)
            })
            .map(|h| h.id)
    }

    /// Candidate clusters for the model: hunks linked by a shared
    /// symbol or the same function in the same file, presented in
    /// dependency order — foundations first — so the model sees what
    /// builds on what before it has to decide the grouping.
    fn candidates(&self) -> Vec<Vec<HunkId>> {
        // Union each hunk with the first one seen for that key.
        // Without LSP enrichment only the function link can fire —
        // that is the documented fallback, not an error.
        let mut forest = ClusterForest::new(self.hunks.len());
        let mut first_by_symbol: HashMap<(usize, &str), usize> = HashMap::new();
        let mut first_by_context: HashMap<(usize, &str), usize> = HashMap::new();
        for (i, hunk) in self.hunks.iter().enumerate() {
            for symbol in &hunk.symbols {
                let first = *first_by_symbol
                    .entry((hunk.file, symbol.name.as_str()))
                    .or_insert(i);
                forest.link(i, first);
            }
            if let Some(context) = &hunk.func_context {
                let first = *first_by_context
                    .entry((hunk.file, context.as_str()))
                    .or_insert(i);
                forest.link(i, first);
            }
        }
        let mut clusters: Vec<Vec<HunkId>> = Vec::new();
        let mut by_root: HashMap<usize, usize> = HashMap::new();
        for (i, hunk) in self.hunks.iter().enumerate() {
            let root = forest.root(i);
            let slot = *by_root.entry(root).or_insert_with(|| {
                clusters.push(Vec::new());
                clusters.len() - 1
            });
            clusters[slot].push(hunk.id);
        }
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
        clusters
    }

    pub fn summary(&self, context_mode: ContextMode) -> String {
        use std::fmt::Write as _;

        let clusters = self.candidates();
        // Mechanical files have no hunks to group; they are listed,
        // not clustered.
        let mechanical = self.mechanical_files();

        let mut out = String::new();
        let _ = writeln!(
            out,
            "{} files, {} code hunks in {} cluster(s), {} mechanical file(s) set aside. \
             Clusters and hunks are listed in dependency order, foundations first.",
            self.files.len(),
            self.hunks.len(),
            clusters.len(),
            mechanical.len()
        );
        for (n, cluster) in clusters.iter().enumerate() {
            let _ = write!(out, "\nCandidate {n}:\n");
            for &id in cluster {
                let hunk = &self.hunks[id.0 as usize];
                let file = &self.files[hunk.file];
                let (path, range) = hunk.display(file);
                let _ = write!(out, "  #{} {path}:{}", id.0, range.format());
                if let Some(ctx) = &hunk.func_context {
                    out.push(' ');
                    out.push_str(ctx);
                }
                match context_mode {
                    ContextMode::Minimal => {
                        if !hunk.symbols.is_empty() {
                            let rendered: Vec<String> = hunk
                                .symbols
                                .iter()
                                .map(|symbol| symbol.render_for(file.kind))
                                .collect();
                            let _ = write!(out, " [symbols: {}]", rendered.join(", "));
                        }
                        out.push('\n');
                    }
                    ContextMode::Full => {
                        out.push('\n');
                        for line in &hunk.lines {
                            line.render_into(&mut out);
                        }
                    }
                }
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
                let _ = writeln!(out, "  {path} ({:?})", file.kind);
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
        Ok(self.with_mechanical(assembled.chunks))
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
        let ordered: Vec<Chunk> = topological_order(assembled.chunks.len(), &edges)
            .into_iter()
            .map(|i| assembled.chunks[i].clone())
            .collect();
        self.with_mechanical(ordered)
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

    /// Append the single mechanical chunk (files with no code hunks)
    /// when there are any.
    fn with_mechanical(&self, mut chunks: Vec<Chunk>) -> Vec<Chunk> {
        let mechanical = self.mechanical_files();
        if !mechanical.is_empty() {
            chunks.push(Chunk::Mechanical { files: mechanical });
        }
        chunks
    }

    /// The stack for a diff with no code hunks at all: a single
    /// mechanical chunk, or empty when there are no files either.
    pub(crate) fn mechanical_stack(&self) -> Vec<Chunk> {
        self.with_mechanical(Vec::new())
    }

    /// Render `stack` with the metadata the UI needs to drive the
    /// review: each chunk's title, its rendered diff, the Tests
    /// filter's sliced views of it, and the hunk ids it carries (and
    /// which of those are test hunks). Mechanical chunks carry no
    /// hunks and take the "Non-code changes" title.
    pub fn structured(&self, stack: &[Chunk]) -> Vec<crate::splitter::SplitChunk> {
        self.render(stack)
            .into_iter()
            .zip(stack.iter())
            .map(|(diff, chunk)| match chunk {
                Chunk::Group {
                    title,
                    hunks,
                    test_hunks,
                } => {
                    // The Tests filter's variants, rendered here while
                    // the arranger stands: `Without` renders the
                    // chunk's production hunks, `Only` its test hunks.
                    // A chunk without test hunks carries neither —
                    // `Without` is the whole diff and `Only` has
                    // nothing to show — so the common case stores no
                    // duplicate text.
                    let (diff_without_tests, diff_only_tests) = if test_hunks.is_empty() {
                        (String::new(), String::new())
                    } else {
                        let production: Vec<HunkId> = hunks
                            .iter()
                            .copied()
                            .filter(|id| !test_hunks.contains(id))
                            .collect();
                        (
                            self.render_group(&production),
                            self.render_group(test_hunks),
                        )
                    };
                    crate::splitter::SplitChunk {
                        title: title.clone(),
                        diff,
                        diff_without_tests,
                        diff_only_tests,
                        hunk_ids: hunks.iter().map(|id| id.0).collect(),
                        test_hunks: test_hunks.iter().map(|id| id.0).collect(),
                    }
                }
                Chunk::Mechanical { .. } => crate::splitter::SplitChunk {
                    title: "Non-code changes".to_owned(),
                    diff,
                    diff_without_tests: String::new(),
                    diff_only_tests: String::new(),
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
                Chunk::Group { hunks, .. } => self.render_group(hunks),
                Chunk::Mechanical { files } => self.render_mechanical(files),
            })
            .collect()
    }

    /// Render a group: one `@@` section per parent hunk it touches —
    /// the whole file in its modified state, only the selected
    /// clusters' changes marked.
    fn render_group(&self, hunks: &[HunkId]) -> String {
        let selected_ids: HashSet<HunkId> = hunks.iter().copied().collect();
        let mut out = String::new();
        for (file_index, file) in self.files.iter().enumerate() {
            let mut header_written = false;
            for (full_index, full) in self
                .full_hunks
                .iter()
                .enumerate()
                .filter(|(_, full)| full.file == file_index)
            {
                let selected: Vec<&Hunk> = self
                    .hunks
                    .iter()
                    .filter(|h| h.parent == full_index && selected_ids.contains(&h.id))
                    .collect();
                if selected.is_empty() {
                    continue;
                }
                if !header_written {
                    file.push_header(&mut out);
                    header_written = true;
                }
                let changed_old: HashSet<usize> = selected
                    .iter()
                    .flat_map(|h| h.changed_old.iter().copied())
                    .collect();
                let changed_new: HashSet<usize> = selected
                    .iter()
                    .flat_map(|h| h.changed_new.iter().copied())
                    .collect();
                out.push_str(&full.expand(&changed_old, &changed_new));
            }
        }
        out
    }

    /// Render a mechanical chunk: the sections verbatim.
    fn render_mechanical(&self, files: &[usize]) -> String {
        let mut out = String::new();
        for &index in files {
            self.files[index].push_section(&mut out);
        }
        out
    }
}

/// Context lines kept on each side of a change cluster when a hunk
/// is split; changes further apart than twice this are separate
/// clusters, mirroring git's `-U3` hunk separation.
const SPLIT_CONTEXT: usize = 3;
const SPLIT_GAP: usize = 2 * SPLIT_CONTEXT;

/// One change cluster cut from a full hunk by `FullHunk::split`.
#[derive(Debug, Clone)]
struct HunkSegment {
    /// Indices into the parent hunk's line slice.
    range: std::ops::Range<usize>,
    old_start: usize,
    old_len: usize,
    new_start: usize,
    new_len: usize,
    changed_old: Vec<usize>,
    changed_new: Vec<usize>,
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

/// Union-find over hunk indices, grouping hunks into clusters.
struct ClusterForest {
    parent: Vec<usize>,
}

impl ClusterForest {
    fn new(count: usize) -> Self {
        Self {
            parent: (0..count).collect(),
        }
    }

    fn root(&mut self, mut x: usize) -> usize {
        while self.parent[x] != x {
            self.parent[x] = self.parent[self.parent[x]];
            x = self.parent[x];
        }
        x
    }

    fn link(&mut self, a: usize, b: usize) {
        let (ra, rb) = (self.root(a), self.root(b));
        if ra != rb {
            self.parent[rb] = ra;
        }
    }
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

    /// The Tests filter's rendered variants over the reported shape: a
    /// chunk whose hunks spread over several clusters in one file —
    /// `api.py` carries two distant changes (clusters 0, 1), `cli.py`
    /// one (2), `test_api.py` two (3, 4). A file carrying several
    /// clusters renders as one whole-file `@@` section, so the chunk's
    /// two sections cannot map onto its four ids positionally — no
    /// text slice could tell the hunks apart. The core renders the
    /// filter's two views at split time instead: `Without` drops the
    /// test file whole, `Only` keeps just its hunks, and a chunk
    /// without test hunks stores no duplicate text.
    #[test]
    fn structured_renders_the_tests_filter_variants() {
        let file_a = "diff --git a/api.py b/api.py\n--- a/api.py\n+++ b/api.py\n@@ -1,10 +1,10 @@\n-old1\n+new1\n ctx2\n ctx3\n ctx4\n ctx5\n ctx6\n ctx7\n ctx8\n ctx9\n-old2\n+new2\n";
        let file_b = "diff --git a/cli.py b/cli.py\n--- a/cli.py\n+++ b/cli.py\n@@ -1,3 +1,3 @@\n ctx1\n-old3\n+new3\n ctx2\n";
        let file_c = "diff --git a/test_api.py b/test_api.py\n--- a/test_api.py\n+++ b/test_api.py\n@@ -1,10 +1,10 @@\n-t_old1\n+n_new1\n ctx2\n ctx3\n ctx4\n ctx5\n ctx6\n ctx7\n ctx8\n ctx9\n-t_old2\n+n_new2\n";
        let raw = format!("{file_a}{file_b}{file_c}");
        let arranger = DiffArranger::parse(&raw).unwrap();
        assert_eq!(
            arranger.hunks.len(),
            5,
            "two per file for a and c, one for b"
        );
        let stack = arranger
            .validate(&GroupResponse {
                patches: vec![
                    GroupedPatch {
                        hunks: vec![0, 1, 3, 4],
                        test_hunks: vec![3, 4],
                        title: "api".into(),
                    },
                    GroupedPatch {
                        hunks: vec![2],
                        test_hunks: vec![],
                        title: "cli".into(),
                    },
                ],
            })
            .unwrap();
        let chunks = arranger.structured(&stack);

        // The whole diff carries both code files, every edit marked —
        // two sections for four ids: the shape no positional slice
        // handles, and the reason the variants ride along.
        assert!(chunks[0].diff.contains("diff --git a/api.py"));
        assert!(chunks[0].diff.contains("diff --git a/test_api.py"));
        let sections = chunks[0]
            .diff
            .lines()
            .filter(|l| l.starts_with("@@ "))
            .count();
        assert_eq!(sections, 2);
        assert_eq!(chunks[0].hunk_ids.len(), 4);

        // Without: the test file drops out whole; both production
        // edits stand marked, the test edits nowhere in it.
        assert!(
            !chunks[0].diff_without_tests.contains("test_api.py"),
            "{}",
            chunks[0].diff_without_tests
        );
        assert!(chunks[0].diff_without_tests.contains("+new1\n"));
        assert!(chunks[0].diff_without_tests.contains("+new2\n"));
        assert!(!chunks[0].diff_without_tests.contains("+n_new1\n"));

        // Only: just the test hunks stand — the production file is
        // gone, its edits nowhere in it.
        assert!(!chunks[0].diff_only_tests.contains("diff --git a/api.py"));
        assert!(chunks[0].diff_only_tests.contains("+n_new1\n"));
        assert!(chunks[0].diff_only_tests.contains("+n_new2\n"));
        assert!(!chunks[0].diff_only_tests.contains("+new1\n"));

        // A chunk without test hunks stores no variants: `Without` is
        // the whole diff, `Only` has nothing to show.
        assert_eq!(chunks[1].test_hunks, Vec::<u32>::new());
        assert_eq!(chunks[1].diff_without_tests, "");
        assert_eq!(chunks[1].diff_only_tests, "");
    }

    #[test]
    fn parses_files_hunks_and_mechanical() {
        let arranger = parse_fixture("combined.diff");
        assert_eq!(arranger.files.len(), 5);
        assert_eq!(arranger.hunks.len(), 3);
        // Binary and empty-new-file sections have no hunks.
        assert_eq!(arranger.files[3].kind, FileKind::Binary);
        assert!(
            arranger.files[3].hunks.is_empty(),
            "the binary section carries no hunks"
        );
        assert!(
            arranger.files[4].hunks.is_empty(),
            "the empty-new-file section carries no hunks"
        );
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
        use std::fmt::Write as _;

        // Chunk size is the model's call: a 12-hunk chunk the model
        // judged coherent stays one chunk, not split by file.
        let mut raw = String::from("diff --git a/f.rs b/f.rs\n--- a/f.rs\n+++ b/f.rs\n");
        for i in 0..12 {
            let _ = write!(raw, "@@ -{i},1 +{i},1 @@\n-a{i}\n+b{i}\n");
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
        let text = arranger.summary(ContextMode::Minimal);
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
        let text = arranger.summary(ContextMode::Minimal);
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
                .summary(ContextMode::Minimal)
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
                .is_empty(),
            "an empty grouping has nothing to repair into"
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
        arranger.hunks[2].symbols =
            vec![TouchedSymbol::new("shared", SymbolChange::Modified, None)];
        arranger.hunks[3].symbols =
            vec![TouchedSymbol::new("shared", SymbolChange::Modified, None)];
        let text = arranger.summary(ContextMode::Minimal);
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
            TouchedSymbol::new("alpha", SymbolChange::Added, None),
            TouchedSymbol::new("beta", SymbolChange::Modified, None),
        ];
        // A symbol stored on the deleted-file hunk renders as
        // deleted whatever change it was stored with.
        arranger.hunks[1].symbols = vec![TouchedSymbol::new("gone", SymbolChange::Modified, None)];
        let text = arranger.summary(ContextMode::Minimal);
        // Hunk #1 deleted gone.txt: shown from the old side, not as
        // `<deleted>:0-0`.
        assert!(text.contains("  #1 gone.txt:1-2"), "{text}");
        assert!(!text.contains("<deleted>"), "{text}");
        assert!(text.contains("[symbols: +alpha, ~beta]"), "{text}");
        assert!(text.contains("[symbols: -gone]"), "{text}");
    }

    #[test]
    fn symbol_render_puts_kind_before_name() {
        assert_eq!(
            TouchedSymbol::new("shit", SymbolChange::Modified, Some(SymbolKind::FUNCTION)).render(),
            "~function shit"
        );
        assert_eq!(
            TouchedSymbol::new("piss", SymbolChange::Added, Some(SymbolKind::INTERFACE)).render(),
            "+interface piss"
        );
        assert_eq!(
            TouchedSymbol::new("Thing", SymbolChange::Deleted, Some(SymbolKind::STRUCT)).render(),
            "-struct Thing"
        );
        assert_eq!(
            TouchedSymbol::new("T", SymbolChange::Added, Some(SymbolKind::TYPE_PARAMETER)).render(),
            "+type-parameter T"
        );
        // No kind (or one this build predates): the bare name, as before.
        assert_eq!(
            TouchedSymbol::new("name", SymbolChange::Modified, None).render(),
            "~name"
        );
        let unknown: SymbolKind = serde_json::from_str("99").unwrap();
        assert_eq!(
            TouchedSymbol::new("name", SymbolChange::Modified, Some(unknown)).render(),
            "~name"
        );
        // render_for overrides the marker for created/deleted files
        // but keeps the kind.
        let symbol = TouchedSymbol::new("name", SymbolChange::Modified, Some(SymbolKind::FUNCTION));
        assert_eq!(symbol.render_for(FileKind::Created), "+function name");
        assert_eq!(symbol.render_for(FileKind::Deleted), "-function name");
        assert_eq!(symbol.render_for(FileKind::Modified), "~function name");
    }

    #[test]
    fn summary_renders_symbol_kinds_before_names() {
        let mut arranger = parse_fixture("combined.diff");
        arranger.hunks[0].symbols = vec![
            TouchedSymbol::new("shit", SymbolChange::Modified, Some(SymbolKind::FUNCTION)),
            TouchedSymbol::new("piss", SymbolChange::Added, Some(SymbolKind::INTERFACE)),
            TouchedSymbol::new("bare", SymbolChange::Deleted, None),
        ];
        let text = arranger.summary(ContextMode::Minimal);
        assert!(
            text.contains("[symbols: ~function shit, +interface piss, -bare]"),
            "{text}"
        );
    }

    #[test]
    fn summary_full_mode_carries_the_hunk_lines() {
        let diff = "diff --git a/f.txt b/f.txt\n--- a/f.txt\n+++ b/f.txt\n@@ -1,2 +1,2 @@\n keep\n-old\n+new\n";
        let arranger = DiffArranger::parse(diff).unwrap();
        // Full mode renders the cluster's diff lines into the prompt.
        let text = arranger.summary(ContextMode::Full);
        assert!(text.contains("#0 f.txt:1-2"), "{text}");
        assert!(text.contains("-old"), "{text}");
        assert!(text.contains("+new"), "{text}");
        // Minimal mode leaves them out — the range and symbols only.
        let minimal = arranger.summary(ContextMode::Minimal);
        assert!(!minimal.contains("-old"), "{minimal}");
        assert!(!minimal.contains("+new"), "{minimal}");
    }

    #[test]
    fn summary_shows_created_and_pure_deletion_hunks_from_the_side_with_lines() {
        let arranger = parse_fixture("new-file.diff");
        assert!(
            arranger
                .summary(ContextMode::Minimal)
                .contains("  #0 new.txt:1-2"),
            "{}",
            arranger.summary(ContextMode::Minimal)
        );
        // A hunk whose new side still has lines shows the new range.
        let diff = "diff --git a/f.txt b/f.txt\n--- a/f.txt\n+++ b/f.txt\n@@ -1,3 +1,2 @@\n keep\n-old\n keep2\n";
        let arranger = DiffArranger::parse(diff).unwrap();
        assert!(
            arranger
                .summary(ContextMode::Minimal)
                .contains("  #0 f.txt:1-2"),
            "{}",
            arranger.summary(ContextMode::Minimal)
        );
        // A pure deletion has no new lines, so the old range is the
        // meaningful one.
        let diff = "diff --git a/f.txt b/f.txt\n--- a/f.txt\n+++ b/f.txt\n@@ -2 +1,0 @@\n-old\n";
        let arranger = DiffArranger::parse(diff).unwrap();
        assert!(
            arranger
                .summary(ContextMode::Minimal)
                .contains("  #0 f.txt:2-2"),
            "{}",
            arranger.summary(ContextMode::Minimal)
        );
    }

    fn test_def(start: usize, end: usize) -> crate::Definition {
        use std::str::FromStr;
        crate::Definition {
            server: "test".to_string(),
            uri: lsp_types::Uri::from_str("file:///proj/f.rs").unwrap(),
            range: lsp_types::Range {
                start: lsp_types::Position {
                    line: u32::try_from(start - 1).expect("fixture line fits u32"),
                    character: 0,
                },
                end: lsp_types::Position {
                    line: u32::try_from(end - 1).expect("fixture line fits u32"),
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
        let scan = hunk.scan();
        assert_eq!(
            hunk.classify_symbol(&scan, &test_def(1, 2)),
            Some(SymbolChange::Added)
        );
        // Context definition, body line replaced: modified.
        let hunk = first_hunk(
            "diff --git a/f.rs b/f.rs\n--- a/f.rs\n+++ b/f.rs\n@@ -1,3 +1,3 @@\n fn foo() {\n-old\n+new\n }\n",
        );
        let scan = hunk.scan();
        assert_eq!(
            hunk.classify_symbol(&scan, &test_def(1, 3)),
            Some(SymbolChange::Modified)
        );
        // Context definition, only its old body deleted: modified.
        let hunk = first_hunk(
            "diff --git a/f.rs b/f.rs\n--- a/f.rs\n+++ b/f.rs\n@@ -1,3 +1,2 @@\n fn foo() {\n-old\n }\n",
        );
        let scan = hunk.scan();
        assert_eq!(
            hunk.classify_symbol(&scan, &test_def(1, 2)),
            Some(SymbolChange::Modified)
        );
        // Changes fall outside the definition's span: not touched.
        let hunk = first_hunk(
            "diff --git a/f.rs b/f.rs\n--- a/f.rs\n+++ b/f.rs\n@@ -1,3 +1,3 @@\n fn foo() {\n }\n-old\n+new\n",
        );
        let scan = hunk.scan();
        assert_eq!(hunk.classify_symbol(&scan, &test_def(1, 2)), None);
    }

    #[test]
    fn touches_old_span_matches_deleted_lines_inside_the_span_only() {
        let hunk = first_hunk(
            "diff --git a/f.rs b/f.rs\n--- a/f.rs\n+++ b/f.rs\n@@ -1,3 +1 @@\n fn foo() {\n-body\n-more\n",
        );
        let scan = hunk.scan();
        assert!(scan.touches_old_span(&test_def(2, 3)));
        assert!(!scan.touches_old_span(&test_def(1, 1)));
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
                section: "diff --git a/f.txt b/f.txt".into(),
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
                parent: 0,
                lines: vec![DiffLine::Delete("x\n".into()), DiffLine::Insert("y".into())],
                changed_old: vec![1],
                changed_new: vec![1],
            }],
            full_hunks: vec![FullHunk {
                file: 0,
                old_range: LineRange { start: 1, len: 1 },
                new_range: LineRange { start: 1, len: 1 },
                func_context: None,
                lines: vec![DiffLine::Delete("x\n".into()), DiffLine::Insert("y".into())],
            }],
        };
        // The inserted line has no trailing newline, so render
        // marks it the way a parsed diff would.
        assert_eq!(
            arranger.render(&[Chunk::Group {
                title: "t".into(),
                hunks: vec![HunkId(0)],
                test_hunks: vec![],
            }]),
            vec![
                "diff --git a/f.txt b/f.txt\n@@ -1 +1 @@\n-x\n+y\n\\ No newline at end of file\n"
                    .to_string()
            ]
        );
        assert_eq!(
            arranger.render(&[Chunk::Mechanical { files: vec![0] }]),
            vec!["diff --git a/f.txt b/f.txt\n".to_string()]
        );
    }

    fn mega_hunk_diff() -> String {
        use std::fmt::Write as _;

        let mut diff = String::from(
            "diff --git a/f.txt b/f.txt\n--- a/f.txt\n+++ b/f.txt\n@@ -1,10 +1,10 @@\n-old1\n+new1\n",
        );
        for i in 2..=9 {
            let _ = writeln!(diff, " ctx{i}");
        }
        diff.push_str("-old10\n+new10\n");
        diff
    }

    #[test]
    fn parse_splits_a_mega_hunk_into_change_clusters() {
        let arranger = DiffArranger::parse(&mega_hunk_diff()).unwrap();
        // One `@@` hunk from the diff, two grouping units.
        assert_eq!(arranger.full_hunks.len(), 1);
        assert_eq!(arranger.hunks.len(), 2);
        assert_eq!(arranger.files[0].hunks, vec![HunkId(0), HunkId(1)]);
        assert!(arranger.hunks.iter().all(|h| h.parent == 0));
        assert_eq!(arranger.hunks[0].changed_old, vec![1]);
        assert_eq!(arranger.hunks[0].changed_new, vec![1]);
        assert_eq!(arranger.hunks[1].changed_old, vec![10]);
        assert_eq!(arranger.hunks[1].changed_new, vec![10]);
        // Each cluster carries up to three padding context lines.
        assert_eq!(
            (
                arranger.hunks[0].old_range.start,
                arranger.hunks[0].old_range.len
            ),
            (1, 4)
        );
        assert_eq!(
            (
                arranger.hunks[1].old_range.start,
                arranger.hunks[1].old_range.len
            ),
            (7, 4)
        );
        let text = arranger.summary(ContextMode::Minimal);
        assert!(
            text.contains("1 files, 2 code hunks in 2 cluster(s)"),
            "{text}"
        );
        assert!(
            text.contains("#0 f.txt:1-4") && text.contains("#1 f.txt:7-10"),
            "{text}"
        );
    }

    #[test]
    fn parse_keeps_changes_separated_by_six_context_lines_together() {
        // Six context lines between changes is one cluster (git's
        // -U3 merge rule); seven separates them.
        let diff = |gap: usize| {
            use std::fmt::Write as _;

            let mut diff = format!(
                "diff --git a/f.txt b/f.txt\n--- a/f.txt\n+++ b/f.txt\n@@ -1,{n} +1,{n} @@\n-old1\n+new1\n",
                n = gap + 2
            );
            for i in 0..gap {
                let _ = writeln!(diff, " ctx{i}");
            }
            diff.push_str("-old9\n+new9\n");
            diff
        };
        assert_eq!(DiffArranger::parse(&diff(6)).unwrap().hunks.len(), 1);
        assert_eq!(DiffArranger::parse(&diff(7)).unwrap().hunks.len(), 2);
    }

    #[test]
    fn render_selected_cluster_keeps_full_context_but_only_its_change() {
        use std::fmt::Write as _;

        let raw = mega_hunk_diff();
        let arranger = DiffArranger::parse(&raw).unwrap();
        let rendered = arranger.render(&[Chunk::Group {
            title: "second only".into(),
            hunks: vec![HunkId(1)],
            test_hunks: vec![],
        }]);
        // The whole file in its modified state: the first cluster's
        // edit is no longer marked — its new content rides as
        // context — and only this cluster's change is a `-`/`+`. One
        // section carries it all.
        let mut expected = String::from(
            "diff --git a/f.txt b/f.txt\n--- a/f.txt\n+++ b/f.txt\n@@ -1,10 +1,10 @@\n new1\n",
        );
        for i in 2..=9 {
            let _ = writeln!(expected, " ctx{i}");
        }
        expected.push_str("-old10\n+new10\n");
        assert_eq!(rendered, vec![expected]);
        // Selecting both clusters reproduces the input exactly.
        assert_eq!(
            arranger.render(&[Chunk::Group {
                title: "both".into(),
                hunks: vec![HunkId(0), HunkId(1)],
                test_hunks: vec![],
            }]),
            vec![raw]
        );
    }

    /// A dropped cluster no longer breaks the hunk into runs: its
    /// insertion already carries the modified file's content, which
    /// rides as a context line on both sides, and its deletion is
    /// absent from that file and leaves nothing behind. The whole
    /// file renders as one `@@` section with its numbers intact —
    /// the change-free section a file's clusters spread over chunks
    /// used to leave between them (the empty hunk marker) cannot
    /// occur.
    #[test]
    fn expand_renders_one_hunk_with_a_dropped_cluster_as_context() {
        use std::fmt::Write as _;

        let mut raw = String::from(
            "diff --git a/f.txt b/f.txt\n--- a/f.txt\n+++ b/f.txt\n@@ -1,12 +1,12 @@\n-a1\n+b1\n",
        );
        for i in 1..=7 {
            let _ = writeln!(raw, " ctx{i}");
        }
        raw.push_str("-c2\n+d2\n");
        for i in 8..=10 {
            let _ = writeln!(raw, " ctx{i}");
        }
        let arranger = DiffArranger::parse(&raw).unwrap();
        // Two distant clusters in one parent hunk.
        assert_eq!(arranger.full_hunks.len(), 1);
        assert_eq!(arranger.hunks.len(), 2);

        // Only the first cluster: the second's replacement is no
        // longer marked — `d2` is the modified file's content at
        // line 9, where `c2` stood, so it rides as context, and the
        // deleted `c2` leaves no line behind. One section, the
        // file's numbers intact.
        let rendered = arranger.render(&[Chunk::Group {
            title: "first only".into(),
            hunks: vec![HunkId(0)],
            test_hunks: vec![],
        }]);
        let mut expected = String::from(
            "diff --git a/f.txt b/f.txt\n--- a/f.txt\n+++ b/f.txt\n@@ -1,12 +1,12 @@\n-a1\n+b1\n",
        );
        for i in 1..=7 {
            let _ = writeln!(expected, " ctx{i}");
        }
        expected.push_str(" d2\n");
        for i in 8..=10 {
            let _ = writeln!(expected, " ctx{i}");
        }
        assert_eq!(rendered, vec![expected]);

        // Both clusters: nothing transforms — the full hunk exactly.
        assert_eq!(
            arranger.render(&[Chunk::Group {
                title: "both".into(),
                hunks: vec![HunkId(0), HunkId(1)],
                test_hunks: vec![],
            }]),
            vec![raw]
        );
    }

    /// Lines past a dropped cluster keep their own side's numbers
    /// inside the single section: the change after the drop starts at
    /// the file's true line past it, not at a number merged into the
    /// drop — the drop leaves no hole to renumber across.
    #[test]
    fn expand_numbers_the_lines_past_a_dropped_change_from_their_own_side() {
        use std::fmt::Write as _;

        // Changes at lines 1, 9 and 17, seven context lines between.
        let mut raw = String::from(
            "diff --git a/f.txt b/f.txt\n--- a/f.txt\n+++ b/f.txt\n@@ -1,20 +1,20 @@\n-a1\n+b1\n",
        );
        for i in 1..=7 {
            let _ = writeln!(raw, " ctx{i}");
        }
        raw.push_str("-c2\n+d2\n");
        for i in 8..=14 {
            let _ = writeln!(raw, " ctx{i}");
        }
        raw.push_str("-e3\n+e3\n");
        for i in 15..=17 {
            let _ = writeln!(raw, " ctx{i}");
        }
        let arranger = DiffArranger::parse(&raw).unwrap();
        assert_eq!(arranger.hunks.len(), 3);

        // The first and last clusters, the middle dropped: one
        // section. The middle cluster's `d2` is the modified file's
        // content at line 9 and rides as context; the last change
        // starts at old/new line 17 — the file's true numbers past
        // the drop — and the trailing context at 18..=20.
        let rendered = arranger.render(&[Chunk::Group {
            title: "first and last".into(),
            hunks: vec![HunkId(0), HunkId(2)],
            test_hunks: vec![],
        }]);
        let mut expected = String::from(
            "diff --git a/f.txt b/f.txt\n--- a/f.txt\n+++ b/f.txt\n@@ -1,20 +1,20 @@\n-a1\n+b1\n",
        );
        for i in 1..=7 {
            let _ = writeln!(expected, " ctx{i}");
        }
        expected.push_str(" d2\n");
        for i in 8..=14 {
            let _ = writeln!(expected, " ctx{i}");
        }
        expected.push_str("-e3\n+e3\n");
        for i in 15..=17 {
            let _ = writeln!(expected, " ctx{i}");
        }
        assert_eq!(rendered, vec![expected]);
    }

    /// The review-viewer repro: a file whose changes the model
    /// spreads over chunks — a replacement at line 15 and the final
    /// line's lost newline at line 40, twenty-four context lines
    /// apart. Presenting either chunk renders the whole file as one
    /// `@@` section: the other chunk's edit rides as modified-content
    /// context, so no change-free section — the empty hunk marker —
    /// appears between them, and the `\ No newline at end of file`
    /// tail survives whichever side it lands on.
    #[test]
    fn expand_renders_clusters_scattered_over_a_file_as_one_hunk() {
        use std::fmt::Write as _;

        let mut raw = String::from(
            "diff --git a/Main.kt b/Main.kt\n--- a/Main.kt\n+++ b/Main.kt\n@@ -1,40 +1,40 @@\n",
        );
        for i in 1..=14 {
            let _ = writeln!(raw, " line {i}");
        }
        raw.push_str("-old-line-15\n+new-line-15\n");
        for i in 16..=39 {
            let _ = writeln!(raw, " line {i}");
        }
        // The final line loses its trailing newline: the `+` side
        // carries no newline, which the marker records.
        raw.push_str("-}\n+}");
        raw.push_str("\n\\ No newline at end of file\n");
        let arranger = DiffArranger::parse(&raw).unwrap();
        assert_eq!(arranger.full_hunks.len(), 1);
        assert_eq!(arranger.hunks.len(), 2);
        assert_eq!(arranger.hunks[0].changed_old, vec![15]);
        assert_eq!(arranger.hunks[0].changed_new, vec![15]);
        assert_eq!(arranger.hunks[1].changed_old, vec![40]);
        assert_eq!(arranger.hunks[1].changed_new, vec![40]);

        // Presenting the final-line chunk: the replacement at line 15
        // belongs to another chunk — its modified content rides as
        // context — and one section carries the whole file. This is
        // the regression: the pure-context run before the other
        // cluster used to render as its own change-free `@@` section.
        let rendered = arranger.render(&[Chunk::Group {
            title: "final line only".into(),
            hunks: vec![HunkId(1)],
            test_hunks: vec![],
        }]);
        let mut expected = String::from(
            "diff --git a/Main.kt b/Main.kt\n--- a/Main.kt\n+++ b/Main.kt\n@@ -1,40 +1,40 @@\n",
        );
        for i in 1..=14 {
            let _ = writeln!(expected, " line {i}");
        }
        let _ = writeln!(expected, " new-line-15");
        for i in 16..=39 {
            let _ = writeln!(expected, " line {i}");
        }
        expected.push_str("-}\n+}");
        expected.push_str("\n\\ No newline at end of file\n");
        assert_eq!(rendered, vec![expected]);
        assert_eq!(
            rendered[0].matches("@@ ").count(),
            1,
            "one section — no change-free marker between the clusters"
        );

        // Presenting the replacement's chunk: the mirror image — the
        // final line's lost newline belongs to another chunk, so its
        // modified content (the `}` without its newline) rides as
        // context, marker and all.
        let rendered = arranger.render(&[Chunk::Group {
            title: "replacement only".into(),
            hunks: vec![HunkId(0)],
            test_hunks: vec![],
        }]);
        let mut expected = String::from(
            "diff --git a/Main.kt b/Main.kt\n--- a/Main.kt\n+++ b/Main.kt\n@@ -1,40 +1,40 @@\n",
        );
        for i in 1..=14 {
            let _ = writeln!(expected, " line {i}");
        }
        expected.push_str("-old-line-15\n+new-line-15\n");
        for i in 16..=39 {
            let _ = writeln!(expected, " line {i}");
        }
        expected.push_str(" }");
        expected.push_str("\n\\ No newline at end of file\n");
        assert_eq!(rendered, vec![expected]);

        // Both clusters: nothing transforms — the full hunk exactly.
        assert_eq!(
            arranger.render(&[Chunk::Group {
                title: "both".into(),
                hunks: vec![HunkId(0), HunkId(1)],
                test_hunks: vec![],
            }]),
            vec![raw]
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
        assert!(
            arranger.render(&[]).is_empty(),
            "an empty selection renders nothing"
        );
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
        let mut lsp = LSPClient::new(
            config,
            crate::config::LspTimeouts::default(),
            Path::new("/tmp"),
        );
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
        let mut lsp = LSPClient::new(
            HashMap::new(),
            crate::config::LspTimeouts::default(),
            Path::new("/tmp"),
        );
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
