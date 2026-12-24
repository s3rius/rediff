//! The peek sheets: Ctrl/Cmd+click on a diff symbol resolves it through
//! the project's language servers and slides the answer in from the
//! right — a picker when several locations answer, the file itself
//! otherwise. The file renders as code under the diff viewer's own
//! highlighting, and a click inside it travels further: every hop stacks
//! another sheet on the stack. ESC or a click outside unwinds one sheet
//! at a time, the sheet beneath sliding back in.
//!
//! The stack lives on the screen — the window's sheet layer holds a
//! single active sheet, so going deeper closes the current one and slides
//! the next in, while the stack keeps every sheet beneath available for
//! the unwind. Each sheet's body is an entity view: the layer only
//! re-renders when the window state changes, so a query's answer lands
//! through the view's own notification.
//!
//! A query's open rides deferred: the click pushes the loading sheet and
//! dispatches, but the window stays clean until the answer decides — a
//! same-file jump or an empty answer never opens a sheet, and only an
//! answer carrying data slides the sheet in, its rows already drawn.

use std::ops::Range;
use std::path::PathBuf;

use futures::channel::oneshot;
use gpui_kit::{
    App, AppContext as _, ClickEvent, Context, DefiniteLength, Entity, HighlightStyle, IntoElement,
    Render, WeakEntity, Window,
    component::{
        ActiveTheme as _, WindowExt as _,
        diff::{
            Diff, DiffChangeIndicator, DiffFile, DiffLinePosition, DiffMode, DiffSide,
            DiffSpanHighlight, DiffState, DiffTextPosition,
        },
        highlighter::{HighlightTheme, Language, SyntaxHighlighter},
        scroll::ScrollableElement as _,
        sheet::Sheet,
        spinner::Spinner,
        v_flex,
    },
    div,
    prelude::*,
};
use ropey::Rope;

use crate::{
    app::Toast,
    entity,
    settings::UiSettings,
    ui,
    worker::{self, PeekContext, PeekKind, PeekLocation},
};

use super::{ReviewScreen, hover};

/// The fraction of the window a peek sheet covers: code needs width —
/// the sheet's 350px default fits a sentence, not a line of it.
const SHEET_FRACTION: f32 = 0.45;

// ----------------------------------------------------------------------
// The shapes the sheets carry
// ----------------------------------------------------------------------

/// Where a peek query landed in its file: the one-based line and the
/// symbol's span on it, in the LSP's UTF-16 units. The sheet converts
/// the span to the diff viewer's byte offsets once the content lands —
/// the file's text is what anchors the conversion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Landing {
    line: usize,
    start_char: usize,
    end_char: usize,
}

impl Landing {
    /// The landing spot a location's range marks: only a range that
    /// lives on the location's own line highlights — a multi-line range
    /// still jumps to its line, it just carries no span.
    fn from_location(location: &PeekLocation) -> Option<Self> {
        let (start_line, start_char, end_line, end_char) = location.range?;
        (start_line == end_line && start_line + 1 == location.line).then_some(Self {
            line: location.line,
            start_char,
            end_char,
        })
    }
}

/// What a peek sheet's body shows: the query in flight, its picker when
/// several locations answered, or one file's content.
pub(super) enum PeekBody {
    /// The query is in flight. The file the click came over and whether
    /// it came from a sheet's pane ride along: a same-file definition
    /// jumps in place — into the pane, or into the review diff —
    /// instead of opening a sheet.
    Loading {
        word: String,
        file: PathBuf,
        from_sheet: bool,
    },
    /// Several locations answered: the picker picks one.
    Picker {
        kind: PeekKind,
        word: String,
        rows: Vec<PickerRow>,
    },
    /// One file's pane.
    File(FileBody),
}

/// One picker row: the location the row opens, plus its preview — the
/// context lines split into highlighted fragments. The highlighting is
/// computed once, when the answer lands: the same tree-sitter engine
/// and theme colors the sheet's file pane colours with.
pub(super) struct PickerRow {
    location: PeekLocation,
    /// The preview's lines — `None` when the worker read no context,
    /// and the row shows its label alone.
    preview: Option<Vec<PreviewLine>>,
}

impl PickerRow {
    /// The row for a location: its location as the query answered it,
    /// its preview highlighted through `theme`.
    fn new(location: PeekLocation, theme: &HighlightTheme) -> Self {
        let preview = location.context.as_ref().map(|context| {
            // The window's lines as one text — the highlighter parses
            // the whole window at once, the way it parses a file.
            let text = context.lines.join("\n");
            let mut highlighter = SyntaxHighlighter::new(preview_language(&location.path));
            highlighter.update(None, &Rope::from_str(&text), None);
            let styles = highlighter.styles(&(0..text.len()), theme);
            preview_lines(context, location.line, &text, &styles)
        });
        Self { location, preview }
    }
}

/// One preview line: its number in the file, whether it is the hit's
/// own, and the fragments its text splits into.
pub(super) struct PreviewLine {
    number: usize,
    hit: bool,
    fragments: Vec<PreviewFragment>,
}

/// One styled run of a preview line's text.
pub(super) struct PreviewFragment {
    text: String,
    /// The highlighter's style — `None` where no style covers the run.
    style: Option<HighlightStyle>,
}

impl PreviewFragment {
    /// An unstyled run: the text as the checkout holds it.
    fn plain(text: &str) -> Self {
        Self {
            text: text.to_owned(),
            style: None,
        }
    }
}

/// The language a preview file's extension names — the mapping the diff
/// viewer applies to its files, so a preview colours like the sheet the
/// pick opens will. An extension the registry knows no name for falls
/// back to plain text: the highlighter never parses it, the row shows
/// the code uncoloured.
fn preview_language(path: &std::path::Path) -> &'static str {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_lowercase();
    let extension = match name.as_str() {
        "makefile" | "gnumakefile" => return "make",
        "cmakelists.txt" => return "cmake",
        _ => name
            .rsplit_once('.')
            .map_or("text", |(_, extension)| extension),
    };
    match extension {
        // The diff viewer's specials: extensions no registry alias covers.
        "jsx" | "mjs" | "cjs" => "javascript",
        "mts" | "cts" => "typescript",
        "cc" | "cxx" | "hpp" | "hxx" => "cpp",
        "h" => "c",
        "htm" => "html",
        "gql" => "graphql",
        "exs" => "elixir",
        // The grammars `highlight::register` adds to the registry:
        // Vue files and OpenTofu's Terraform-syntax HCL.
        "vue" => "vue",
        "tofu" => "terraform",
        // Everything else by name or alias — `rs` rides to `rust`,
        // `sh` to `bash`, and the unknown to plain text.
        other => Language::from_str(other).name(),
    }
}

/// The context's lines split into fragments: each highlighter style —
/// a byte range over the window's text, the lines joined with newlines —
/// cut across the lines it covers, the gaps between them unstyled. The
/// window's first line numbers from the hit's own line minus its place
/// in the window.
fn preview_lines(
    context: &PeekContext,
    line: usize,
    text: &str,
    styles: &[(Range<usize>, HighlightStyle)],
) -> Vec<PreviewLine> {
    // The styles arrive in the highlighter's order; sorting them keeps
    // the sweep below from cutting a line's fragments out of order.
    let mut sorted = styles.to_vec();
    sorted.sort_by_key(|(range, _)| range.start);
    let first = line.saturating_sub(context.index);
    let mut lines = Vec::with_capacity(context.lines.len());
    let mut offset = 0;
    for (ix, text_line) in context.lines.iter().enumerate() {
        let start = offset;
        let end = start + text_line.len();
        lines.push(PreviewLine {
            number: first + ix,
            hit: ix == context.index,
            fragments: fragments_in(text, start, end, &sorted),
        });
        // The newline between the lines: the next line's start.
        offset = end + 1;
    }
    lines
}

/// The fragments of `text[start..end]`: the styles cutting across it,
/// in order, the gaps between them plain.
fn fragments_in(
    text: &str,
    start: usize,
    end: usize,
    styles: &[(Range<usize>, HighlightStyle)],
) -> Vec<PreviewFragment> {
    let mut fragments = Vec::new();
    let mut cursor = start;
    for (range, style) in styles {
        // The style's cut across this line's edges: what falls outside
        // belongs to no fragment of this line.
        let from = range.start.clamp(start, end);
        let to = range.end.clamp(start, end);
        if from > cursor {
            fragments.push(PreviewFragment::plain(&text[cursor..from]));
        }
        if from < to {
            fragments.push(PreviewFragment {
                text: text[from..to].to_owned(),
                style: Some(*style),
            });
        }
        cursor = cursor.max(to);
    }
    if cursor < end {
        fragments.push(PreviewFragment::plain(&text[cursor..end]));
    }
    fragments
}

/// One file's pane of a peek sheet: the whole content as the checkout
/// holds it, rendered as code, with the query's landing spot highlighted
/// once the read lands.
pub(super) struct FileBody {
    path: PathBuf,
    /// The whole file — `None` while the read is in flight.
    content: Option<String>,
    /// The query's landing spot, when it named one.
    landing: Option<Landing>,
    /// A failed read's message: the pane shows it with the path.
    error: Option<String>,
    /// The hover underline the standing gesture draws — the word the
    /// pointer stands on, once the servers say it has a definition.
    /// The screen routes it through [`super::hover`]; `None` while no
    /// gesture stands in this pane.
    hover_underline: Option<DiffSpanHighlight>,
    /// The file's own diff state: the content rides in as a whole-file
    /// patch — every line an addition — so the diff viewer renders it
    /// with its highlighting, line numbers, and click hit-testing.
    diff_state: Entity<DiffState>,
}

impl FileBody {
    /// The pane while its read is in flight: no content yet, the
    /// landing spot waiting for the text that anchors it.
    const fn loading(
        path: PathBuf,
        landing: Option<Landing>,
        diff_state: Entity<DiffState>,
    ) -> Self {
        Self {
            path,
            content: None,
            landing,
            error: None,
            hover_underline: None,
            diff_state,
        }
    }

    /// A fresh unified diff state for the pane's file.
    fn new_diff_state(cx: &mut App) -> Entity<DiffState> {
        cx.new(|cx| DiffState::new(Vec::new(), cx).with_mode(DiffMode::Unified))
    }
}

// ----------------------------------------------------------------------
// The sheet view
// ----------------------------------------------------------------------

/// One peek sheet's content: the screen stacks these, the window's sheet
/// layer renders the top one. The request id stamps the query the sheet
/// answers — an answer lands only on the sheet that asked, and only
/// while it stands on top.
pub(super) struct PeekSheetView {
    weak_review: Option<WeakEntity<ReviewScreen>>,
    request: u64,
    body: PeekBody,
}

impl PeekSheetView {
    const fn new(
        weak_review: Option<WeakEntity<ReviewScreen>>,
        request: u64,
        body: PeekBody,
    ) -> Self {
        Self {
            weak_review,
            request,
            body,
        }
    }

    /// The word a loading sheet is looking up — the outcome toasts name
    /// it once the answer replaces the body.
    fn loading_word(&self) -> Option<&str> {
        match &self.body {
            PeekBody::Loading { word, .. } => Some(word),
            _ => None,
        }
    }

    /// The file a loading sheet's click came over: a definition landing
    /// in this very file jumps in place instead of opening a sheet.
    fn loading_file(&self) -> Option<&std::path::Path> {
        match &self.body {
            PeekBody::Loading { file, .. } => Some(file),
            _ => None,
        }
    }

    /// Whether a loading sheet's click came from a sheet's file pane —
    /// the jump then lands back in that pane rather than the diff.
    const fn loading_from_sheet(&self) -> bool {
        match &self.body {
            PeekBody::Loading { from_sheet, .. } => *from_sheet,
            _ => false,
        }
    }

    /// Whether the sheet's body is a file pane — the click that
    /// dispatched a query from the top sheet came over its code.
    const fn is_file_pane(&self) -> bool {
        matches!(self.body, PeekBody::File(_))
    }

    /// A same-file definition's jump within the pane: the landing spot
    /// becomes the pane's marked spot — the render marks it like any
    /// landing — and the diff state scrolls to it, unfolding its
    /// context if the line stands folded.
    fn jump_to(&mut self, location: &PeekLocation, cx: &mut Context<Self>) {
        let PeekBody::File(file) = &mut self.body else {
            return;
        };
        file.landing = Landing::from_location(location);
        let position = DiffLinePosition::new(
            file.path.to_string_lossy().as_ref(),
            DiffSide::Modified,
            location.line,
        );
        let diff_state = file.diff_state.clone();
        diff_state.update(cx, |state, cx| state.scroll_to_line(position, cx));
    }

    /// The picker row's location: the path and landing spot a pick opens.
    fn location_at(&self, index: usize) -> Option<(PathBuf, Option<Landing>)> {
        match &self.body {
            PeekBody::Picker { rows, .. } => {
                let row = rows.get(index)?;
                Some((
                    row.location.path.clone(),
                    Landing::from_location(&row.location),
                ))
            }
            _ => None,
        }
    }

    /// The hover underline the screen routes to this sheet's file pane:
    /// `None` lowers it. A body that is not a file pane — the loading
    /// spinner, the picker — carries no underline; nothing draws.
    pub(super) fn set_file_underline(
        &mut self,
        underline: Option<DiffSpanHighlight>,
        cx: &mut Context<Self>,
    ) {
        let PeekBody::File(file) = &mut self.body else {
            return;
        };
        file.hover_underline = underline;
        cx.notify();
    }
}

impl Render for PeekSheetView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let weak = self.weak_review.clone();
        let (highlight, wrap) = peek_settings(weak.as_ref(), cx);
        let header = self.header(cx);
        let body = match &self.body {
            PeekBody::Loading { word, .. } => loading_pane(word, cx),
            PeekBody::Picker { kind, word, rows } => {
                picker_pane(*kind, word, rows, highlight, weak.as_ref(), cx)
            }
            PeekBody::File(file) => file_pane(file, weak, highlight, wrap, cx),
        };
        v_flex()
            .size_full()
            .child(header)
            .child(div().flex_1().min_h_0().child(body))
            .into_any_element()
    }
}

/// The pane while the query is in flight: the spinner and the word
/// being looked up.
fn loading_pane(word: &str, cx: &gpui_kit::App) -> gpui_kit::AnyElement {
    ui::status::loading_pane(format!("Looking up `{word}`…"), cx)
}

/// The picker's list: one row per location — `path:line`, the name when
/// the server carried one, and a preview of the code around the spot —
/// each pick stacking the file's sheet. The preview colours through the
/// viewer's highlighting setting, the knob the file pane rides too.
fn picker_pane(
    kind: PeekKind,
    word: &str,
    rows: &[PickerRow],
    highlight: bool,
    weak: Option<&WeakEntity<ReviewScreen>>,
    cx: &gpui_kit::App,
) -> gpui_kit::AnyElement {
    let what = match kind {
        PeekKind::Definition => "Definitions",
        PeekKind::References => "References",
    };
    div()
        .size_full()
        .flex()
        .flex_col()
        .child(
            div()
                .flex_none()
                .px_3()
                .py_2()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(format!(
                    "{what} of `{word}` — {} {}",
                    rows.len(),
                    if rows.len() == 1 {
                        "location"
                    } else {
                        "locations"
                    }
                )),
        )
        .child(div().flex_1().min_h_0().overflow_y_scrollbar().children(
            rows.iter().enumerate().map(|(ix, row)| {
                let weak = weak.cloned();
                let mut label = div().flex().flex_row().child(format!(
                    "{}:{}",
                    row.location.path.display(),
                    row.location.line
                ));
                if let Some(name) = &row.location.name {
                    label = label.child(format!("  ·  {name}"));
                }
                let mut block = div()
                    .id(("peek-location", ix))
                    .debug_selector(|| format!("peek-location-{ix}"))
                    .px_3()
                    .py_2()
                    .cursor_pointer()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .on_click(move |_, window, cx| {
                        let Some(weak) = weak.clone() else {
                            return;
                        };
                        let swapped = entity::with_weak(Some(&weak), cx, |screen, cx| {
                            screen.peek_pick(ix, cx)
                        })
                        .unwrap_or(false);
                        if swapped {
                            replace_top_sheet(window, cx, Some(&weak));
                        }
                    })
                    .child(label);
                if let Some(preview) = &row.preview {
                    block = block.child(location_preview(preview, highlight, ix, cx));
                }
                block
            }),
        ))
        .into_any_element()
}

/// One picker row's preview: the checkout's lines around the location,
/// monospaced under muted line numbers, syntax-coloured while the
/// viewer's highlighting stands — the hit's own line tinted the way the
/// sheet marks its landing spot, so the eye finds the row before the
/// pick does.
fn location_preview(
    preview: &[PreviewLine],
    highlight: bool,
    ix: usize,
    cx: &gpui_kit::App,
) -> gpui_kit::AnyElement {
    let mono = cx.theme().mono_font_family.clone();
    let muted = cx.theme().muted_foreground;
    // The sheet's landing tint: the same fill the diff viewer paints the
    // query's span with once the file opens.
    let hit = cx.theme().warning.opacity(0.5);
    div()
        .debug_selector(|| format!("peek-location-{ix}-preview"))
        .flex()
        .flex_col()
        .text_xs()
        .font_family(mono)
        .overflow_hidden()
        .children(preview.iter().map(|line| {
            div()
                .flex()
                .flex_row()
                .w_full()
                .when(line.hit, |row| row.bg(hit))
                .child(
                    div()
                        .w_10()
                        .flex_none()
                        .pr_2()
                        .text_right()
                        .text_color(muted)
                        .child(line.number.to_string()),
                )
                .children(line.fragments.iter().map(|fragment| {
                    let mut span = div().child(fragment.text.clone());
                    // The setting off: the code rides plain, the way
                    // the file pane's does.
                    if highlight && let Some(style) = &fragment.style {
                        if let Some(color) = style.color {
                            span = span.text_color(color);
                        }
                        if let Some(weight) = style.font_weight {
                            span = span.font_weight(weight);
                        }
                        if let Some(background) = style.background_color {
                            span = span.bg(background);
                        }
                    }
                    span
                }))
        }))
        .into_any_element()
}

/// One file's pane: the read's error, its spinner, the emptiness of an
/// empty file, or the code itself — the diff viewer rendering the
/// whole-file patch, the landing spot highlighted, Ctrl/Cmd+click
/// traveling deeper.
fn file_pane(
    file: &FileBody,
    weak: Option<WeakEntity<ReviewScreen>>,
    highlight: bool,
    wrap: bool,
    cx: &gpui_kit::App,
) -> gpui_kit::AnyElement {
    match (&file.error, &file.content) {
        (Some(error), _) => centered_text_pane(error.clone(), cx),
        // The read is still in flight.
        (None, None) => ui::status::centered()
            .child(Spinner::new())
            .into_any_element(),
        // An empty file carries no code to read.
        (None, Some(content)) if content.is_empty() => {
            centered_text_pane("Empty file".to_owned(), cx)
        }
        (None, Some(content)) => {
            let mut highlights = file
                .landing
                .and_then(|landing| landing_highlight(content, &file.path, &landing))
                .into_iter()
                .collect::<Vec<_>>();
            // The hover underline the standing gesture draws — the
            // clickable proof, over the landing's own tint.
            if let Some(underline) = &file.hover_underline {
                highlights.push(underline.clone());
            }
            let weak_hover = weak.clone();
            div()
                .size_full()
                .child(
                    Diff::new(&file.diff_state)
                        .w_full()
                        .h_full()
                        .line_number(true)
                        .syntax_highlight(highlight)
                        .soft_wrap(wrap)
                        // A peeked file is code, not a change: no signs,
                        // no coloring, no header — just the file.
                        .change_indicator(DiffChangeIndicator::None)
                        .change_background(false)
                        .header_visible(false)
                        .span_highlights(highlights)
                        // Ctrl/Cmd+click inside the file travels further:
                        // the next sheet stacks on this one.
                        .on_text_click(move |hit, event, _window, cx| {
                            symbol_click(weak.as_ref(), hit, event, cx)
                        })
                        // Ctrl/Cmd+hover inside the file: the docs card
                        // and the underline — the gesture's home is this
                        // sheet, and the answer routes back to it.
                        .on_text_hover(move |hit, modifiers, window, cx| {
                            hover::symbol_hover(
                                weak_hover.as_ref(),
                                hit,
                                modifiers,
                                window,
                                cx,
                                hover::HoverGesture::Sheet,
                            );
                        }),
                )
                .into_any_element()
        }
    }
}

/// A centered muted-text pane: the peek sheets' errors and emptiness.
fn centered_text_pane(text: String, cx: &gpui_kit::App) -> gpui_kit::AnyElement {
    ui::status::centered()
        .px_4()
        .child(
            div()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(text),
        )
        .into_any_element()
}

impl PeekSheetView {
    /// The sheet's own header line: what the body shows — the word being
    /// looked up, the query's kind, or the file's path.
    fn header(&self, cx: &gpui_kit::App) -> gpui_kit::AnyElement {
        let label = match &self.body {
            PeekBody::Loading { word, .. } => format!("Looking up `{word}`…"),
            PeekBody::Picker { .. } => String::new(),
            PeekBody::File(file) => file.path.to_string_lossy().into_owned(),
        };
        div()
            .flex_none()
            .px_3()
            .py_2()
            .text_sm()
            .text_color(cx.theme().muted_foreground)
            .when(!label.is_empty(), |this| this.child(label))
            .into_any_element()
    }
}

// ----------------------------------------------------------------------
// The sheet plumbing: builder, open/replace, the click entry
// ----------------------------------------------------------------------

/// The window's sheet builder for a peek sheet: the stack's top view
/// rides as the body, and the close — ESC, the overlay, or the ✕ —
/// unwinds one sheet: the stack pops, and the sheet beneath slides back
/// in. A programmatic close (going deeper, the trip home) never reaches
/// this callback, so the unwind only ever runs for a real close.
fn peek_sheet_builder(
    weak: WeakEntity<ReviewScreen>,
) -> impl Fn(Sheet, &mut Window, &mut App) -> Sheet + 'static {
    Box::new(move |sheet: Sheet, _: &mut Window, cx: &mut App| {
        let weak_close = weak.clone();
        let body =
            entity::read_weak(Some(&weak), cx, |screen| screen.peek_hover.peek_top()).flatten();
        let sheet = sheet
            .size(DefiniteLength::Fraction(SHEET_FRACTION))
            .on_close(move |_, window, cx| {
                // The gesture that stood in the closing sheet dies with
                // it — the card and the underline lower.
                entity::with_weak(Some(&weak_close), cx, |screen, cx| {
                    screen.hover_stand_down(cx);
                });
                let more = entity::with_weak(Some(&weak_close), cx, |screen, _| {
                    screen.peek_hover.pop_peek_sheet();
                    !screen.peek_hover.peek_sheets().is_empty()
                });
                if more == Some(true) {
                    window.open_sheet(cx, peek_sheet_builder(weak_close.clone()));
                }
            });
        match body {
            Some(view) => sheet.child(view),
            None => sheet,
        }
    })
}

/// Swap the sheet out for the stack's new top: going deeper closes the
/// sheet beneath and slides the next in. The close is programmatic — it
/// does not fire the unwind callback, so the stack stands.
fn replace_top_sheet(window: &mut Window, cx: &mut App, weak: Option<&WeakEntity<ReviewScreen>>) {
    let Some(weak) = weak else { return };
    if window.has_active_sheet(cx) {
        window.close_sheet(cx);
    }
    window.open_sheet(cx, peek_sheet_builder(weak.clone()));
}

/// The Ctrl/Cmd+click handler the diff's text carries: resolve the
/// symbol under the pointer through the project's language servers and
/// slide the answer in as a peek sheet. Returns whether the click was
/// claimed — an unclaimed one (no modifier, no symbol) belongs to the
/// line handler and the selection.
pub(super) fn symbol_click(
    weak: Option<&WeakEntity<ReviewScreen>>,
    hit: &DiffTextPosition,
    event: &ClickEvent,
    cx: &mut App,
) -> bool {
    // The gesture: Ctrl (Cmd on macOS) held.
    let modifiers = event.modifiers();
    if !(modifiers.control || modifiers.platform) {
        return false;
    }
    // The old side's content is not on disk — the servers the query
    // rides cannot see it. The new side carries every line the diff
    // shares with the checkout.
    if hit.position().side() == DiffSide::Original {
        entity::with_weak(weak, cx, |screen, cx| {
            crate::app::toast(
                screen.weak.as_ref(),
                Toast::Error,
                "go to definition works on the new side of the diff",
                cx,
            );
        });
        return true;
    }
    // The symbol under the pointer: the word the offset stands in.
    let Some((word, start)) = word_at(hit.text(), hit.offset()) else {
        return false;
    };
    let line = hit.position().line();
    let character = utf16_offset(hit.text(), start);
    let path = hit.position().path().to_string();
    // The screen pushes the loading sheet and dispatches the query; the
    // window stays clean until the answer decides — a same-file jump or
    // an empty answer never opens a sheet, and an answer carrying data
    // slides the sheet in through the watcher, its rows already drawn.
    entity::with_weak(weak, cx, |screen, cx| {
        screen.peek_begin_query(&path, line, character, &word, cx);
    });
    true
}

// ----------------------------------------------------------------------
// The screen's peek side
// ----------------------------------------------------------------------

/// What a query's answer leaves for the window. The click deferred the
/// sheet's open until the data arrived: an answer the sheet keeps owes
/// the window that open, and everything else — a close, a jump in
/// place, a superseding query — leaves it clean, the loading sheet never
/// having stood in it.
enum PeekOutcomeAction {
    /// The window owes nothing: the sheet closed, jumped in place, or a
    /// newer query superseded it.
    Quiet,
    /// The sheet stands with its answer — the window owes it the open.
    Open,
}

impl ReviewScreen {
    /// The click's query: push the loading sheet and dispatch it. The
    /// answer lands through [`on_peek_outcome`](Self::on_peek_outcome);
    /// `None` when the worker is gone, otherwise whether a sheet stood
    /// beneath. The window does not show the loading sheet — the answer
    /// decides: only data slides the sheet in, through the watcher.
    pub(super) fn peek_begin_query(
        &mut self,
        file: &str,
        line: usize,
        character: usize,
        word: &str,
        cx: &mut Context<Self>,
    ) -> Option<bool> {
        // The click that opens the sheet moves the gesture: whatever
        // card or underline stood over the diff or the sheet beneath
        // lowers with the trip.
        self.hover_stand_down(cx);
        let (tx, rx) = oneshot::channel();
        if !self.worker.send(worker::Job::Peek {
            target: self.target.clone(),
            file: PathBuf::from(file),
            // The diff's line is one-based; the LSP counts from zero.
            // A file too long to count in u32 lines stands outside the
            // query's reach — the clamp keeps it there.
            line: u32::try_from(line.saturating_sub(1)).unwrap_or(u32::MAX),
            character: u32::try_from(character).unwrap_or(u32::MAX),
            reply: tx,
        }) {
            crate::app::toast(
                self.weak.as_ref(),
                Toast::Error,
                "the review worker is gone — restart the app",
                cx,
            );
            return None;
        }
        let deeper = !self.peek_hover.peek_sheets().is_empty();
        // The click's home while the stack still stands as the click
        // found it: a pane on top means the query was dispatched from
        // code in a sheet, and a same-file jump lands back in it.
        let from_sheet = self
            .peek_hover
            .peek_top()
            .is_some_and(|top| top.read(cx).is_file_pane());
        let id = self.peek_hover.bump_peek_generation();
        let view = cx.new(|_| {
            PeekSheetView::new(
                self.weak_self.clone(),
                id,
                PeekBody::Loading {
                    word: word.to_owned(),
                    file: PathBuf::from(file),
                    from_sheet,
                },
            )
        });
        self.peek_hover.push_peek_sheet(view);
        self.spawn_peek_watch(id, rx, cx);
        Some(deeper)
    }

    /// The picker's row pick: the chosen location's file stacks a sheet
    /// on the picker — the trip deeper. `false` when the top sheet is no
    /// picker or the row is gone.
    pub(super) fn peek_pick(&mut self, index: usize, cx: &mut Context<Self>) -> bool {
        let Some(top) = self.peek_hover.peek_top() else {
            return false;
        };
        let Some((path, landing)) = top.read(cx).location_at(index) else {
            return false;
        };
        // The pick travels deeper: the gesture that stood lowers with
        // the trip, as any sheet opening does.
        self.hover_stand_down(cx);
        let id = self.peek_hover.bump_peek_generation();
        let diff_state = FileBody::new_diff_state(cx);
        let view = cx.new(|_| {
            PeekSheetView::new(
                self.weak_self.clone(),
                id,
                PeekBody::File(FileBody::loading(path.clone(), landing, diff_state)),
            )
        });
        self.peek_hover.push_peek_sheet(view);
        self.peek_dispatch_file(path, id, cx);
        // The picker stood beneath — the caller swaps it out.
        true
    }

    /// Dispatch a file read for a peek sheet and watch its answer.
    fn peek_dispatch_file(&self, path: PathBuf, id: u64, cx: &mut Context<Self>) {
        let (tx, rx) = oneshot::channel();
        if !self.worker.send(worker::Job::PeekFile {
            target: self.target.clone(),
            path,
            reply: tx,
        }) {
            self.peek_set_file_error(id, "the review worker is gone — restart the app", cx);
            return;
        }
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let outcome = rx.await.ok();
            if let Some(screen) = this.upgrade() {
                screen.update(cx, |screen, cx| {
                    screen.on_peek_file_outcome(id, outcome, cx);
                });
            }
        })
        .detach();
    }

    /// Watch a query's answer: the outcome lands on its sheet, and the
    /// window follows only when the sheet stands with its answer — the
    /// open the click deferred until the data arrived. A close (nothing
    /// answered, the query failed), a jump in place, or a superseding
    /// query leaves the window clean: the loading sheet never stood in
    /// it. The window rides the handle from a spawned tick: key dispatch
    /// holds the window, a spawned tick is free to take it.
    fn spawn_peek_watch(
        &self,
        id: u64,
        rx: oneshot::Receiver<worker::Outcome>,
        cx: &Context<Self>,
    ) {
        let window_handle = self.window_handle;
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let outcome = rx.await.ok();
            let Some(screen) = this.upgrade() else {
                return;
            };
            // What the window owes after the answer: the sheet's open,
            // when the sheet stands with data. `None` — nothing owed.
            let mut open: Option<WeakEntity<Self>> = None;
            screen.update(cx, |screen, cx| {
                if matches!(
                    screen.on_peek_outcome(id, outcome, cx),
                    PeekOutcomeAction::Open
                ) {
                    open.clone_from(&screen.weak_self);
                }
            });
            if let Some(weak) = open {
                let _ = window_handle.update(cx, |_, window, cx| {
                    window.open_sheet(cx, peek_sheet_builder(weak));
                });
            }
        })
        .detach();
    }

    /// A query's answer: it belongs to the sheet that asked — and only
    /// while that sheet stands on top, a newer sheet having superseded
    /// it. What the answer leaves for the window: [`PeekOutcomeAction::Open`]
    /// when the sheet stands with its data — the open the click deferred
    /// until now — and [`PeekOutcomeAction::Quiet`] for everything else:
    /// a close (nothing answered, the query failed), a jump in place, or
    /// a supersession. A loading sheet never stood in the window, so a
    /// quiet answer owes the window nothing.
    fn on_peek_outcome(
        &mut self,
        id: u64,
        outcome: Option<worker::Outcome>,
        cx: &mut Context<Self>,
    ) -> PeekOutcomeAction {
        let Some(ix) = self
            .peek_hover
            .peek_sheets()
            .iter()
            .position(|view| view.read(cx).request == id)
        else {
            return PeekOutcomeAction::Quiet;
        };
        if ix + 1 != self.peek_hover.peek_sheets().len() {
            return PeekOutcomeAction::Quiet;
        }
        let view = self.peek_hover.peek_sheets()[ix].clone();
        // A same-file definition jumps in place: no sheet stands
        // between the reviewer and the spot — the view the click came
        // from scrolls to it and marks it, and the loading sheet leaves
        // the stack without ever having stood in the window.
        if let Some(worker::Outcome::Peek(Ok(result))) = outcome.as_ref() {
            let jumps = result.locations.len() == 1
                && result.kind == PeekKind::Definition
                && view
                    .read(cx)
                    .loading_file()
                    .is_some_and(|file| result.locations[0].path == *file);
            if jumps {
                let location = &result.locations[0];
                let from_sheet = view.read(cx).loading_from_sheet();
                self.peek_hover.remove_peek_sheet(ix);
                if from_sheet {
                    // The pane beneath the loading sheet stands again —
                    // the jump lands within it.
                    if let Some(pane) = self.peek_hover.peek_top() {
                        pane.update(cx, |view, cx| view.jump_to(location, cx));
                    }
                } else {
                    self.jump_in_diff(location, cx);
                }
                // The jump leaves the window clean: the loading sheet
                // never stood in it, and the pane beneath — when one
                // stands — is already the window's active sheet.
                return PeekOutcomeAction::Quiet;
            }
        }
        let close = match outcome {
            Some(worker::Outcome::Peek(Ok(result))) if result.locations.is_empty() => {
                // Nothing answered the spot: the sheet closes and the
                // toast says so — the word names what was asked for. An
                // outside-project definition is its own story: the symbol
                // lives where the checkout does not reach, and the
                // references search never ran over it.
                let word = view.read(cx).loading_word().unwrap_or_default().to_owned();
                let message = if result.outside_project {
                    format!("`{word}` is defined outside the project")
                } else {
                    format!("no definitions or references found for `{word}`")
                };
                crate::app::toast(self.weak.as_ref(), Toast::Info, message, cx);
                true
            }
            Some(worker::Outcome::Peek(Ok(result))) => {
                let word = view.read(cx).loading_word().unwrap_or_default().to_owned();
                if result.locations.len() == 1 {
                    // One location: straight to the file — the sheet's
                    // body becomes the file's pane while its read runs.
                    let location = result.locations.into_iter().next().expect("one location");
                    let landing = Landing::from_location(&location);
                    let diff_state = FileBody::new_diff_state(cx);
                    let body = PeekBody::File(FileBody::loading(
                        location.path.clone(),
                        landing,
                        diff_state,
                    ));
                    view.update(cx, |view, _| view.body = body);
                    self.peek_dispatch_file(location.path, id, cx);
                } else {
                    // The rows' previews highlight once, here: the
                    // theme's engine and colors — the same the sheet's
                    // file pane colours with — computed outside the
                    // update so the entity lock stays brief.
                    let theme = cx.theme().highlight_theme.clone();
                    let rows = result
                        .locations
                        .into_iter()
                        .map(|location| PickerRow::new(location, &theme))
                        .collect();
                    view.update(cx, |view, _| {
                        view.body = PeekBody::Picker {
                            kind: result.kind,
                            word,
                            rows,
                        };
                    });
                }
                cx.notify();
                false
            }
            Some(worker::Outcome::Peek(Err(err))) => {
                crate::app::toast(self.weak.as_ref(), Toast::Error, err, cx);
                true
            }
            // The reply was dropped — the worker's drain replaced the
            // job — or the variant does not belong here.
            _ => {
                crate::app::toast(
                    self.weak.as_ref(),
                    Toast::Error,
                    "the peek was lost — try again",
                    cx,
                );
                true
            }
        };
        if close {
            // The sheet leaves the stack with its close. The window owes
            // nothing: the loading sheet never stood in it.
            self.peek_hover.remove_peek_sheet(ix);
            PeekOutcomeAction::Quiet
        } else {
            // The sheet stands with its answer — the window owes it the
            // open the click deferred until the data arrived.
            PeekOutcomeAction::Open
        }
    }

    /// A same-file definition's jump over the review diff: the spot
    /// scrolls into view — unfolding its context if the line stands
    /// folded — and the definition's span marks it until the next jump
    /// replaces it or a new chunk installs. A line the installed diff
    /// does not carry toasts instead: there is nowhere to land.
    fn jump_in_diff(&mut self, location: &PeekLocation, cx: &mut Context<Self>) {
        let position = DiffLinePosition::new(
            location.path.to_string_lossy().as_ref(),
            DiffSide::Modified,
            location.line,
        );
        if !self.diff_view.diff_state().read(cx).has_line(&position) {
            crate::app::toast(
                self.weak.as_ref(),
                Toast::Info,
                format!(
                    "cannot jump to {}:{} — the diff does not carry that line",
                    location.path.display(),
                    location.line
                ),
                cx,
            );
            return;
        }
        let diff_state = self.diff_view.diff_state();
        diff_state.update(cx, |state, cx| state.scroll_to_line(position, cx));
        self.diff_view.set_jump_highlight(jump_highlight(location));
        cx.notify();
    }

    /// A file read's answer: the sheet's file pane takes the content —
    /// installed as a whole-file patch — or its error.
    fn on_peek_file_outcome(
        &self,
        id: u64,
        outcome: Option<worker::Outcome>,
        cx: &mut Context<Self>,
    ) {
        let Some(ix) = self
            .peek_hover
            .peek_sheets()
            .iter()
            .position(|view| view.read(cx).request == id)
        else {
            return;
        };
        if ix + 1 != self.peek_hover.peek_sheets().len() {
            return;
        }
        let view = self.peek_hover.peek_sheets()[ix].clone();
        match outcome {
            Some(worker::Outcome::PeekFile(Ok(file))) => {
                let path = file.path.to_string_lossy().into_owned();
                view.update(cx, |view, cx| {
                    let PeekBody::File(body) = &mut view.body else {
                        return;
                    };
                    body.error = None;
                    body.content = Some(file.content.clone());
                    if file.content.is_empty() {
                        // An empty file carries no patch — the pane
                        // shows the emptiness itself.
                        return;
                    }
                    let landing = body.landing;
                    let diff_state = body.diff_state.clone();
                    match DiffFile::parse(&file_patch(&path, &file.content)) {
                        Ok(files) => {
                            let files = crate::highlight::with_extra_languages(files);
                            diff_state.update(cx, |state, cx| {
                                // Unfolded: the whole file shows at once.
                                state.set_context_lines(None, cx);
                                state.set_files(files, cx);
                                if let Some(landing) = landing {
                                    state.scroll_to_line(
                                        DiffLinePosition::new(
                                            path.clone(),
                                            DiffSide::Modified,
                                            landing.line,
                                        ),
                                        cx,
                                    );
                                }
                            });
                        }
                        Err(err) => {
                            body.error =
                                Some(format!("cannot render {}: {err}", body.path.display()));
                        }
                    }
                });
                cx.notify();
            }
            Some(worker::Outcome::PeekFile(Err(err))) => {
                self.peek_set_file_error(id, &err, cx);
            }
            // The read was dropped or lost: the pane says so.
            _ => {
                self.peek_set_file_error(id, "the file could not be read — try again", cx);
            }
        }
    }

    /// A file pane's failure: the sheet keeps standing, the pane carries
    /// the message.
    fn peek_set_file_error(&self, id: u64, error: &str, cx: &mut Context<Self>) {
        let Some(view) = self
            .peek_hover
            .peek_sheets()
            .iter()
            .find(|view| view.read(cx).request == id)
            .cloned()
        else {
            return;
        };
        let error = error.to_owned();
        view.update(cx, |view, _| {
            if let PeekBody::File(body) = &mut view.body {
                body.error = Some(error);
            }
        });
        cx.notify();
    }

    /// The trip home clears the peek stack: the sheets are the review's
    /// — they go with the page. The close rides the window handle from
    /// a spawned tick: `go_back` runs inside key dispatch, which holds
    /// the window.
    pub(super) fn close_peek_sheets(&mut self, cx: &Context<Self>) {
        if self.peek_hover.peek_sheets().is_empty() {
            return;
        }
        self.peek_hover.clear_peek_sheets();
        let handle = self.window_handle;
        cx.spawn(async move |_: WeakEntity<Self>, cx| {
            let _ = handle.update(cx, |_, window, cx| {
                if window.has_active_sheet(cx) {
                    window.close_sheet(cx);
                }
            });
        })
        .detach();
    }
}

// ----------------------------------------------------------------------
// The pure text surgery
// ----------------------------------------------------------------------

/// The word the offset stands in: the contiguous run of word characters
/// (`alphanumeric`, `_`, `$`) around it. `None` when the offset stands
/// on no character or on punctuation — the click belongs to selection.
pub(super) fn word_at(line: &str, offset: usize) -> Option<(String, usize)> {
    let is_word = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
    // Snap the offset onto a character boundary — a pointer hit lands on
    // one, but the line's bytes are the unit the offsets count in.
    let mut start = offset.min(line.len());
    while start > 0 && !line.is_char_boundary(start) {
        start -= 1;
    }
    let standing = line.get(start..)?.chars().next()?;
    if !is_word(standing) {
        return None;
    }
    let mut begin = start;
    while begin > 0 {
        let Some(previous) = line[..begin].chars().next_back() else {
            break;
        };
        if !is_word(previous) {
            break;
        }
        begin -= previous.len_utf8();
    }
    let mut end = start;
    while let Some(next) = line[end..].chars().next() {
        if !is_word(next) {
            break;
        }
        end += next.len_utf8();
    }
    Some((line[begin..end].to_owned(), begin))
}

/// The UTF-16 code-unit index of `byte_offset` in `line` — the unit LSP
/// positions count in.
pub(super) fn utf16_offset(line: &str, byte_offset: usize) -> usize {
    let mut units = 0;
    for (ix, c) in line.char_indices() {
        if ix >= byte_offset {
            break;
        }
        // A scalar above the BMP rides as a surrogate pair: two units.
        units += usize::from(u32::from(c) > 0xFFFF) + 1;
    }
    units
}

/// The byte offset of the `utf16`-th UTF-16 code unit in `line` — the
/// unit the diff viewer's spans count in. `None` when the unit stands
/// past the line's end.
fn utf16_to_byte(line: &str, utf16: usize) -> Option<usize> {
    let mut units = 0;
    for (ix, c) in line.char_indices() {
        if units == utf16 {
            return Some(ix);
        }
        units += usize::from(u32::from(c) > 0xFFFF) + 1;
    }
    (units == utf16).then_some(line.len())
}

/// The landing spot's highlight: the query's span on its line, in the
/// diff viewer's byte offsets. `None` when the line or the span does
/// not fit the content — the jump still lands, just unmarked.
fn landing_highlight(
    content: &str,
    path: &std::path::Path,
    landing: &Landing,
) -> Option<DiffSpanHighlight> {
    let line = content.lines().nth(landing.line.saturating_sub(1))?;
    let start = utf16_to_byte(line, landing.start_char)?;
    let end = utf16_to_byte(line, landing.end_char).unwrap_or(line.len());
    let end = end.min(line.len());
    (start < end).then(|| {
        DiffSpanHighlight::new(
            DiffLinePosition::new(
                path.to_string_lossy().as_ref(),
                DiffSide::Modified,
                landing.line,
            ),
            start..end,
        )
    })
}

/// A diff jump's highlight: the definition's span on its line, in the
/// diff viewer's byte offsets — read against the worker's attached
/// context, the landing line's own text. `None` when no range, no
/// same-line span, or no context to read it against — the jump still
/// lands, just unmarked, like a sheet's landing.
fn jump_highlight(location: &PeekLocation) -> Option<DiffSpanHighlight> {
    let landing = Landing::from_location(location)?;
    let context = location.context.as_ref()?;
    let line = context.lines.get(context.index)?;
    let start = utf16_to_byte(line, landing.start_char)?;
    let end = utf16_to_byte(line, landing.end_char).unwrap_or(line.len());
    let end = end.min(line.len());
    (start < end).then(|| {
        DiffSpanHighlight::new(
            DiffLinePosition::new(
                location.path.to_string_lossy().as_ref(),
                DiffSide::Modified,
                landing.line,
            ),
            start..end,
        )
    })
}

/// The file's content as a whole-file patch: every line an addition,
/// the file standing alone against nothing. The diff viewer renders it
/// as code — highlighting, line numbers, click hit-testing — with the
/// change markers the peek pane switches off.
fn file_patch(path: &str, content: &str) -> String {
    use std::fmt::Write as _;
    let mut out = format!("diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n");
    let lines: Vec<&str> = content.lines().collect();
    writeln!(out, "@@ -0,0 +1,{} @@", lines.len()).expect("writing into a String");
    for line in lines {
        out.push('+');
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// The viewer settings a peek sheet reads at render time: highlighting
/// and wrapping, the same knobs the review's diff rides. The defaults
/// stand in while the root is gone.
fn peek_settings(weak: Option<&WeakEntity<ReviewScreen>>, cx: &gpui_kit::App) -> (bool, bool) {
    entity::read_weak(weak, cx, |screen| {
        entity::read_weak(screen.weak.as_ref(), cx, |root| {
            (root.ui.syntax_highlight, root.ui.wrap)
        })
    })
    .flatten()
    .unwrap_or_else(|| {
        let defaults = UiSettings::default();
        (defaults.syntax_highlight, defaults.wrap)
    })
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, rc::Rc};

    use gpui_kit::{Entity, Modifiers, base::NavStackState, component::WindowExt};

    use crate::worker::ReviewTarget;

    use super::*;

    #[test]
    fn the_word_extractor_reads_the_symbol_under_the_offset() {
        // Mid-word, at the start, at the end.
        assert_eq!(word_at("let value = 1;", 5), Some(("value".to_owned(), 4)));
        assert_eq!(word_at("let value = 1;", 4), Some(("value".to_owned(), 4)));
        assert_eq!(word_at("let value = 1;", 8), Some(("value".to_owned(), 4)));
        // Punctuation and whitespace stand on no symbol.
        assert_eq!(word_at("let value = 1;", 3), None);
        assert_eq!(word_at("a + b", 2), None);
        // Past the line's end: nothing stands there.
        assert_eq!(word_at("ab", 2), None);
        // Underscores and dollars are word characters.
        assert_eq!(word_at("foo_bar", 2), Some(("foo_bar".to_owned(), 0)));
        assert_eq!(word_at("$crate", 1), Some(("$crate".to_owned(), 0)));
        // Multibyte characters keep the offsets byte-true: `é` rides as
        // two bytes, so `time` stands at byte 6.
        assert_eq!(word_at("café time", 6), Some(("time".to_owned(), 6)));
    }

    #[test]
    fn the_utf16_conversions_round_trip() {
        // ASCII: bytes and units agree.
        assert_eq!(utf16_offset("hello", 3), 3);
        assert_eq!(utf16_to_byte("hello", 3), Some(3));
        // Multibyte: `é` is two bytes, one unit — byte 5 is the line's
        // end, four units in.
        assert_eq!(utf16_offset("café", 5), 4);
        assert_eq!(utf16_to_byte("café", 4), Some(5));
        assert_eq!(utf16_to_byte("café", 9), None);
        // A unit past the line's end has no byte.
        assert_eq!(utf16_to_byte("ab", 2), Some(2));
        assert_eq!(utf16_to_byte("ab", 3), None);
        // A scalar above the BMP: four bytes, two units — `b` stands at
        // unit 3, byte 5. A unit landing mid-pair has no byte offset.
        assert_eq!(utf16_to_byte("a𝄞b", 1), Some(1));
        assert_eq!(utf16_to_byte("a𝄞b", 3), Some(5));
        assert_eq!(utf16_to_byte("a𝄞b", 2), None);
    }

    /// The query position the pointer's spot earns, on the terrain
    /// where offsets drift: a tab-indented comment — a tab is one source
    /// byte however wide it paints, so the byte offset the diff hands
    /// over counts it as one — and multibyte characters before the
    /// word. The word and its UTF-16 character must land where the
    /// pointer stands, never where a painted width pushes them.
    #[test]
    fn the_query_positions_hold_on_tab_indented_comments() {
        // A tab-indented comment: `fix` stands at byte 11 — two tabs
        // (2 bytes), `// ` (3), `TODO: ` (6) — and the pointer landing
        // anywhere inside it reads the same word.
        let line = "\t\t// TODO: fix the widget";
        for offset in [11, 12, 13] {
            assert_eq!(
                word_at(line, offset),
                Some(("fix".to_owned(), 11)),
                "byte {offset} stands in the word"
            );
        }
        // All ASCII before the word: one byte per unit — the query's
        // character lands on the `f`.
        assert_eq!(utf16_offset(line, 11), 11);
        // The indent and the slashes stand on no symbol.
        assert!(word_at(line, 0).is_none(), "a tab claims no word");
        assert!(word_at(line, 2).is_none(), "punctuation claims none");

        // Multibyte characters before the word: `é` (two bytes, one
        // unit) and `—` (three bytes, one unit) — `fix` stands at byte
        // 14 but only eleven units in.
        let line = "\t// café — fix it";
        let (word, start) = word_at(line, 15).expect("a word stands there");
        assert_eq!((word.as_str(), start), ("fix", 14));
        assert_eq!(utf16_offset(line, start), 11);
    }

    #[test]
    fn the_file_patch_round_trips_through_the_parser() {
        let content = "fn main() {\n    println!(\"hi\");\n}\n";
        let patch = file_patch("src/main.rs", content);
        let files = DiffFile::parse(&patch).expect("the patch parses");
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path().as_str(), "src/main.rs");
        // Every line rides as an addition on the modified side, in order.
        let lines: Vec<&str> = content.lines().collect();
        let modified: Vec<&str> = files[0]
            .source_lines()
            .filter(|(position, _)| position.side() == DiffSide::Modified)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(modified, lines, "the file rides verbatim");
    }

    #[test]
    fn the_landing_highlight_spans_the_symbol_on_its_line() {
        let content = "fn helper() {}\nfn main() { helper(); }\n";
        // `helper` on line 2, columns 12..18 (0-based).
        let landing = Landing {
            line: 2,
            start_char: 12,
            end_char: 18,
        };
        let highlight =
            landing_highlight(content, std::path::Path::new("a.rs"), &landing).expect("a span");
        assert_eq!(highlight.position().line(), 2);
        // The span is the byte range of `helper` on that line.
        let line = content.lines().nth(1).expect("the line");
        assert_eq!(line.as_bytes()[12..18], *b"helper");
        // A line past the content carries no highlight.
        let past = Landing {
            line: 99,
            start_char: 0,
            end_char: 3,
        };
        assert!(landing_highlight(content, std::path::Path::new("a.rs"), &past).is_none());
    }

    /// The preview slices the highlighter's styles across the context's
    /// lines: each line's fragments carry the styles cutting across it,
    /// the gaps between them plain, the window numbering from the hit's
    /// own line.
    #[test]
    fn the_preview_slices_the_styles_across_its_lines() {
        use gpui_kit::Hsla;

        let context = PeekContext {
            lines: vec!["alpha".to_owned(), "beta".to_owned()],
            index: 1,
        };
        let text = context.lines.join("\n");
        let red = HighlightStyle {
            color: Some(Hsla {
                h: 0.0,
                ..Hsla::default()
            }),
            ..HighlightStyle::default()
        };
        let blue = HighlightStyle {
            color: Some(Hsla {
                h: 0.6,
                ..Hsla::default()
            }),
            ..HighlightStyle::default()
        };
        // Over "alpha\nbeta": "al" red, "et" blue — the rest plain.
        let styles = vec![(0..2, red), (7..9, blue)];
        let lines = preview_lines(&context, 5, &text, &styles);

        assert_eq!(lines.len(), 2);
        // The hit stands on the second line; the window numbers from 4.
        assert_eq!(lines[0].number, 4);
        assert!(!lines[0].hit);
        assert_eq!(lines[1].number, 5);
        assert!(lines[1].hit, "the hit's own line is marked");

        // Line one: "al" red, "pha" plain.
        assert_eq!(lines[0].fragments.len(), 2);
        assert_eq!(lines[0].fragments[0].text, "al");
        assert_eq!(lines[0].fragments[0].style, Some(red));
        assert_eq!(lines[0].fragments[1].text, "pha");
        assert_eq!(lines[0].fragments[1].style, None);

        // Line two: "b" plain, "et" blue, "a" plain.
        assert_eq!(lines[1].fragments.len(), 3);
        assert_eq!(lines[1].fragments[0].text, "b");
        assert_eq!(lines[1].fragments[0].style, None);
        assert_eq!(lines[1].fragments[1].text, "et");
        assert_eq!(lines[1].fragments[1].style, Some(blue));
        assert_eq!(lines[1].fragments[2].text, "a");
        assert_eq!(lines[1].fragments[2].style, None);
    }

    /// A style spanning the newline between two lines splits at the
    /// edge: each line carries its own piece, neither bleeds into the
    /// other.
    #[test]
    fn a_style_spanning_the_newline_splits_at_the_line_edge() {
        let context = PeekContext {
            lines: vec!["alpha".to_owned(), "beta".to_owned()],
            index: 0,
        };
        let text = context.lines.join("\n");
        let style = HighlightStyle::default();
        // 3..8 covers "ha\nbe" — the tail of line one, the head of two.
        let lines = preview_lines(&context, 1, &text, &[(3..8, style)]);

        assert_eq!(lines[0].fragments.len(), 2);
        assert_eq!(lines[0].fragments[0].text, "alp");
        assert_eq!(lines[0].fragments[0].style, None);
        assert_eq!(lines[0].fragments[1].text, "ha");
        assert_eq!(lines[0].fragments[1].style, Some(style));

        assert_eq!(lines[1].fragments.len(), 2);
        assert_eq!(lines[1].fragments[0].text, "be");
        assert_eq!(lines[1].fragments[0].style, Some(style));
        assert_eq!(lines[1].fragments[1].text, "ta");
        assert_eq!(lines[1].fragments[1].style, None);
    }

    /// The preview's language follows the file's extension — the names
    /// the registry resolves, aliases and specials included; an
    /// extension no grammar answers falls back to plain text.
    #[test]
    fn the_preview_language_follows_the_extension() {
        assert_eq!(
            preview_language(std::path::Path::new("src/main.rs")),
            "rust"
        );
        assert_eq!(
            preview_language(std::path::Path::new("app.jsx")),
            "javascript"
        );
        assert_eq!(preview_language(std::path::Path::new("Makefile")), "make");
        assert_eq!(preview_language(std::path::Path::new("script.sh")), "bash");
        assert_eq!(preview_language(std::path::Path::new("notes.txt")), "text");
        assert_eq!(preview_language(std::path::Path::new("Dockerfile")), "text");
        // The registry's own additions: Vue and OpenTofu's HCL.
        assert_eq!(preview_language(std::path::Path::new("App.vue")), "vue");
        assert_eq!(
            preview_language(std::path::Path::new("site.tofu")),
            "terraform"
        );
    }

    #[test]
    fn a_multi_line_range_lands_without_a_span() {
        let location = PeekLocation {
            path: PathBuf::from("a.rs"),
            line: 3,
            name: None,
            range: Some((1, 0, 2, 4)),
            context: None,
        };
        assert!(Landing::from_location(&location).is_none());
        // A same-line range lands with its span.
        let same = PeekLocation {
            path: PathBuf::from("a.rs"),
            line: 3,
            name: None,
            range: Some((2, 4, 2, 10)),
            context: None,
        };
        assert_eq!(
            Landing::from_location(&same),
            Some(Landing {
                line: 3,
                start_char: 4,
                end_char: 10
            })
        );
    }

    // ------------------------------------------------------------------
    // The sheet stack, over the real window: the harness roots the
    // screen in `base::Root`, which hosts the component's window state —
    // the sheet layer the peek sheets ride.
    // ------------------------------------------------------------------

    /// Run every pending task and draw: the sheet layer mounts and
    /// paints over frames, and a click only lands once its row exists.
    /// The visual context's own park drains the background executor
    /// alone — the `cx.spawn` tasks ride the foreground one — so the
    /// dispatcher's park, which ticks both, is what the peek flows need.
    fn settle(cx: &mut gpui_kit::VisualTestContext) {
        for _ in 0..3 {
            cx.cx.dispatcher.run_until_parked();
            cx.update(|window, cx| {
                _ = window.draw(cx);
            });
        }
    }

    /// Run the executor until `cond` holds: a worker's answer arrives
    /// from its own thread, and no single park is guaranteed to catch
    /// the wake-up it triggers.
    fn wait_for(
        cx: &mut gpui_kit::VisualTestContext,
        mut cond: impl FnMut(&mut gpui_kit::VisualTestContext) -> bool,
    ) {
        for _ in 0..200 {
            cx.cx.dispatcher.run_until_parked();
            cx.update(|window, cx| {
                _ = window.draw(cx);
            });
            if cond(cx) {
                return;
            }
        }
        cx.cx.dispatcher.run_until_parked();
    }

    /// A review screen on a real window root, ready to carry peek sheets.
    fn peek_over(
        cx: &mut gpui_kit::TestAppContext,
    ) -> (Entity<ReviewScreen>, &mut gpui_kit::VisualTestContext) {
        cx.update(gpui_kit::init);
        let worker = worker::spawn();
        let stack = cx.new(|_| NavStackState::new());
        let slot: Rc<RefCell<Option<Entity<ReviewScreen>>>> = Rc::new(RefCell::new(None));
        let (_, cx) = cx.add_window_view({
            let slot = slot.clone();
            move |window, cx| {
                let screen = cx.new(|cx| {
                    ReviewScreen::new(
                        None,
                        stack,
                        window.window_handle(),
                        worker.clone(),
                        None,
                        PathBuf::from("."),
                        ReviewTarget::WorkingTree,
                        DiffMode::Unified,
                        crate::comments::Reviewer::default(),
                        cx,
                    )
                });
                let weak = screen.downgrade();
                screen.update(cx, |screen, _| screen.set_weak_self(weak));
                *slot.borrow_mut() = Some(screen.clone());
                gpui_kit::base::Root::new(screen, window, cx)
            }
        });
        let screen = slot.borrow().clone().expect("the screen was built");
        settle(cx);
        (screen, cx)
    }

    /// The stack's depth — how many sheets the screen carries.
    fn sheet_count(screen: &Entity<ReviewScreen>, cx: &mut gpui_kit::VisualTestContext) -> usize {
        cx.update(|_window, cx| screen.read(cx).peek_hover.peek_sheets().len())
    }

    /// Whether the window carries an open sheet.
    fn sheet_open(cx: &mut gpui_kit::VisualTestContext) -> bool {
        cx.update(WindowExt::has_active_sheet)
    }

    /// The picker's row pick stacks the file sheet on the picker — the
    /// trip deeper — and ESC unwinds one sheet at a time: the file gives
    /// way to the picker, which stands again, and the next ESC closes the
    /// last sheet for good.
    #[gpui_kit::test]
    fn a_pick_stacks_its_sheet_and_esc_unwinds_one_at_a_time(cx: &mut gpui_kit::TestAppContext) {
        let (screen, cx) = peek_over(cx);
        // The worker is a real thread: its answer wakes the watching
        // task from there, and the test scheduler records such a wake
        // as non-determinism unless parking stands allowed — the
        // sanctioned mix of deterministic scheduling and real I/O.
        cx.cx.dispatcher.allow_parking();
        let locations = vec![
            PeekLocation {
                path: PathBuf::from("a.rs"),
                line: 3,
                name: Some("alpha".to_owned()),
                range: None,
                context: None,
            },
            PeekLocation {
                path: PathBuf::from("b.rs"),
                line: 7,
                name: None,
                range: None,
                context: None,
            },
        ];
        let screen_for_window = screen.clone();
        cx.update(|window, cx| {
            screen.update(cx, |screen, cx| {
                // The real picker rides a query's generation — stand the
                // counter where the click that produced it left it, so
                // the pick's own sheet carries a fresh id.
                screen.peek_hover.bump_peek_generation();
                let theme = cx.theme().highlight_theme.clone();
                let rows = locations
                    .into_iter()
                    .map(|location| PickerRow::new(location, &theme))
                    .collect();
                let view = cx.new(|_| {
                    PeekSheetView::new(
                        screen.weak_self.clone(),
                        screen.peek_hover.peek_generation(),
                        PeekBody::Picker {
                            kind: PeekKind::References,
                            word: "thing".to_owned(),
                            rows,
                        },
                    )
                });
                screen.peek_hover.push_peek_sheet(view);
            });
            window.open_sheet(cx, peek_sheet_builder(screen_for_window.downgrade()));
        });
        settle(cx);

        // The picker stands, both rows drawn.
        assert!(sheet_open(cx), "the picker sheet opened");
        assert!(
            cx.debug_bounds("peek-location-0").is_some(),
            "row one draws"
        );
        assert!(
            cx.debug_bounds("peek-location-1").is_some(),
            "row two draws"
        );

        // The pick: the file sheet stacks on the picker. No project is
        // open, so the read fails — the pane carries the message.
        let row = cx.debug_bounds("peek-location-1").expect("the row");
        cx.simulate_click(row.center(), Modifiers::default());
        let failed = |cx: &mut gpui_kit::VisualTestContext| {
            cx.update(|_window, cx| {
                matches!(
                    &screen.read(cx).peek_hover.peek_sheets()[1].read(cx).body,
                    PeekBody::File(file) if file.error.is_some()
                )
            })
        };
        wait_for(cx, failed);
        assert_eq!(
            sheet_count(&screen, cx),
            2,
            "the picked file stacked on the picker"
        );
        assert!(failed(cx), "the unreadable file's pane carries its error");

        // ESC closes the top sheet — the picker slides back in.
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        settle(cx);
        assert_eq!(sheet_count(&screen, cx), 1, "ESC unwound one sheet");
        assert!(sheet_open(cx), "the sheet beneath stands again");
        assert!(
            cx.debug_bounds("peek-location-0").is_some(),
            "the picker draws once more"
        );

        // The next ESC closes the last — nothing stands after.
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        settle(cx);
        assert_eq!(sheet_count(&screen, cx), 0, "the stack emptied");
        assert!(!sheet_open(cx), "no sheet stands open");
    }

    /// The picker's rows carry a preview of the code around their hit:
    /// the block draws under the row's label — the lines the query read,
    /// standing where the checkout holds them.
    #[gpui_kit::test]
    fn the_picker_rows_preview_the_code_around_their_hit(cx: &mut gpui_kit::TestAppContext) {
        let (screen, cx) = peek_over(cx);
        let locations = vec![PeekLocation {
            path: PathBuf::from("a.rs"),
            line: 3,
            name: None,
            range: None,
            context: Some(PeekContext {
                lines: vec![
                    "fn one() {}".to_owned(),
                    "fn two() {}".to_owned(),
                    "hit three".to_owned(),
                ],
                index: 2,
            }),
        }];
        let screen_for_window = screen.clone();
        cx.update(|window, cx| {
            screen.update(cx, |screen, cx| {
                screen.peek_hover.bump_peek_generation();
                let theme = cx.theme().highlight_theme.clone();
                let rows = locations
                    .into_iter()
                    .map(|location| PickerRow::new(location, &theme))
                    .collect();
                let view = cx.new(|_| {
                    PeekSheetView::new(
                        screen.weak_self.clone(),
                        screen.peek_hover.peek_generation(),
                        PeekBody::Picker {
                            kind: PeekKind::Definition,
                            word: "thing".to_owned(),
                            rows,
                        },
                    )
                });
                screen.peek_hover.push_peek_sheet(view);
            });
            window.open_sheet(cx, peek_sheet_builder(screen_for_window.downgrade()));
        });
        settle(cx);

        assert!(sheet_open(cx), "the picker sheet opened");
        assert!(
            cx.debug_bounds("peek-location-0").is_some(),
            "the row draws"
        );
        assert!(
            cx.debug_bounds("peek-location-0-preview").is_some(),
            "the row's preview draws under its label"
        );
    }

    /// A query the worker cannot answer — no project is open — leaves
    /// the window clean and its sheet off the stack: the click deferred
    /// the open until the data arrived, and a failed lookup brings no
    /// data, so no loading pane ever stands.
    #[gpui_kit::test]
    fn a_query_the_worker_cannot_answer_closes_its_sheet(cx: &mut gpui_kit::TestAppContext) {
        let (screen, cx) = peek_over(cx);
        // The worker is a real thread, its answer's wake allowed as in
        // the pick test above.
        cx.cx.dispatcher.allow_parking();
        cx.update(|_window, cx| {
            screen.update(cx, |screen, cx| {
                let began = screen.peek_begin_query("a.rs", 1, 0, "thing", cx);
                assert_eq!(began, Some(false), "no sheet stood beneath");
            });
        });
        // The query stands pending: the window stays clean while the
        // lookup runs — the loading pane never slides in.
        settle(cx);
        assert!(!sheet_open(cx), "the pending query opened no sheet");

        // The worker answers its failure; the sheet leaves the stack.
        let failed = |cx: &mut gpui_kit::VisualTestContext| sheet_count(&screen, cx) == 0;
        wait_for(cx, failed);
        assert!(!sheet_open(cx), "the window stands clean");
    }

    /// The click defers the sheet's open until the answer: a pending
    /// query shows nothing in the window, and an answer carrying data
    /// slides the sheet in through the watcher — its rows drawn, never
    /// a loading pane first.
    #[gpui_kit::test]
    fn the_answer_defers_the_sheets_open_until_data_arrives(cx: &mut gpui_kit::TestAppContext) {
        let (screen, cx) = peek_over(cx);
        // The query rides a fake reply channel: the test feeds the
        // answer, the watcher carries it to the window.
        let (tx, rx) = oneshot::channel();
        cx.update(|_window, cx| {
            screen.update(cx, |screen, cx| {
                screen.peek_hover.clear_peek_sheets();
                screen.peek_hover.bump_peek_generation();
                let id = screen.peek_hover.peek_generation();
                let view = cx.new(|_| {
                    PeekSheetView::new(
                        screen.weak_self.clone(),
                        id,
                        PeekBody::Loading {
                            word: "thing".to_owned(),
                            file: PathBuf::from("elsewhere.rs"),
                            from_sheet: false,
                        },
                    )
                });
                screen.peek_hover.push_peek_sheet(view);
                screen.spawn_peek_watch(id, rx, cx);
            });
        });
        // The query stands pending: the window stays clean until the
        // answer arrives.
        settle(cx);
        assert!(!sheet_open(cx), "the pending query opened no sheet");

        // The answer carries data: the watcher slides the sheet in.
        let location = |path: &str, line: usize| PeekLocation {
            path: PathBuf::from(path),
            line,
            name: Some("alpha".to_owned()),
            range: None,
            context: None,
        };
        assert!(
            tx.send(worker::Outcome::Peek(Ok(worker::PeekOutcome {
                kind: PeekKind::References,
                locations: vec![location("a.rs", 3), location("b.rs", 7)],
                outside_project: false,
            })))
            .is_ok(),
            "the watch takes the answer"
        );
        let opened = |cx: &mut gpui_kit::VisualTestContext| sheet_open(cx);
        wait_for(cx, opened);
        settle(cx);
        assert!(sheet_open(cx), "the answer opened the sheet");
        assert!(
            cx.debug_bounds("peek-location-0").is_some(),
            "the picker's first row draws — no loading pane stood first"
        );
    }

    /// A same-file definition's answer never opens a sheet: the jump
    /// lands in place over the diff and the window stays clean — the
    /// sheet the click deferred has no reason to stand.
    #[gpui_kit::test]
    fn a_jumped_answer_never_opens_a_sheet(cx: &mut gpui_kit::TestAppContext) {
        let (screen, cx) = peek_over(cx);
        // The installed diff carries the file the jump lands in.
        let patch = file_patch("a.rs", "fn alpha() {}\nlet x = alpha();\n");
        cx.update(|_window, cx| {
            screen.update(cx, |screen, cx| {
                let files = DiffFile::parse(&patch).expect("the patch parses");
                screen
                    .diff_view
                    .diff_state()
                    .update(cx, |state, cx| state.set_files(files, cx));
            });
        });
        // The query rides a fake reply channel: the test feeds the
        // answer, the watcher carries it.
        let (tx, rx) = oneshot::channel();
        cx.update(|_window, cx| {
            screen.update(cx, |screen, cx| {
                screen.peek_hover.clear_peek_sheets();
                screen.peek_hover.bump_peek_generation();
                let id = screen.peek_hover.peek_generation();
                let view = cx.new(|_| {
                    PeekSheetView::new(
                        screen.weak_self.clone(),
                        id,
                        PeekBody::Loading {
                            word: "alpha".to_owned(),
                            file: PathBuf::from("a.rs"),
                            from_sheet: false,
                        },
                    )
                });
                screen.peek_hover.push_peek_sheet(view);
                screen.spawn_peek_watch(id, rx, cx);
            });
        });
        settle(cx);
        assert!(!sheet_open(cx), "the pending query opened no sheet");

        // The answer: `alpha` defined on line 1, bytes 3..8 — the click's
        // own file. The jump lands; the sheet never stands.
        assert!(
            tx.send(worker::Outcome::Peek(Ok(worker::PeekOutcome {
                kind: PeekKind::Definition,
                locations: vec![PeekLocation {
                    path: PathBuf::from("a.rs"),
                    line: 1,
                    name: Some("alpha".to_owned()),
                    range: Some((0, 3, 0, 8)),
                    context: Some(PeekContext {
                        lines: vec!["fn alpha() {}".to_owned(), "let x = alpha();".to_owned()],
                        index: 0,
                    }),
                }],
                outside_project: false,
            })))
            .is_ok(),
            "the watch takes the answer"
        );
        let jumped = |cx: &mut gpui_kit::VisualTestContext| {
            cx.update(|_window, cx| screen.read(cx).diff_view.jump_highlight().is_some())
        };
        wait_for(cx, jumped);
        settle(cx);
        assert!(
            cx.update(|_window, cx| screen.read(cx).diff_view.jump_highlight().is_some()),
            "the jump landed in place"
        );
        assert!(!sheet_open(cx), "the jump opened no sheet");
        assert_eq!(
            sheet_count(&screen, cx),
            0,
            "the loading sheet left the stack"
        );
    }

    /// A loading sheet's answers, applied straight: one location takes
    /// the sheet to the file's pane (its read dispatched), several open
    /// the picker. The worker stays out of the transitions — the
    /// watcher feeds these outcomes directly.
    #[gpui_kit::test]
    fn the_answers_shape_the_sheets(cx: &mut gpui_kit::TestAppContext) {
        let (screen, cx) = peek_over(cx);
        // The single-location answer dispatches the file read — the
        // worker's answer is a real thread's, as in the tests above.
        cx.cx.dispatcher.allow_parking();

        let location = |line: usize, name: Option<&str>| PeekLocation {
            path: PathBuf::from("a.rs"),
            line,
            name: name.map(str::to_owned),
            range: Some((line - 1, 4, line - 1, 10)),
            context: None,
        };
        let outcome = |locations: Vec<PeekLocation>| {
            Some(worker::Outcome::Peek(Ok(worker::PeekOutcome {
                kind: PeekKind::Definition,
                locations,
                outside_project: false,
            })))
        };

        // One location: the sheet becomes the file's pane — loading,
        // the landing spot carried — while its read runs.
        let single = cx.update(|_window, cx| {
            screen.update(cx, |screen, cx| {
                screen.peek_hover.clear_peek_sheets();
                screen.peek_hover.bump_peek_generation();
                let id = screen.peek_hover.peek_generation();
                let view = cx.new(|_| {
                    PeekSheetView::new(
                        screen.weak_self.clone(),
                        id,
                        PeekBody::Loading {
                            word: "thing".to_owned(),
                            // The click's file stands elsewhere: these
                            // answers are not same-file jumps.
                            file: PathBuf::from("elsewhere.rs"),
                            from_sheet: false,
                        },
                    )
                });
                screen.peek_hover.push_peek_sheet(view);
                let action =
                    screen.on_peek_outcome(id, outcome(vec![location(3, Some("alpha"))]), cx);
                assert!(
                    matches!(action, PeekOutcomeAction::Open),
                    "one location keeps the sheet — the window owes its open"
                );
                matches!(
                    &screen.peek_hover.peek_sheets()[0].read(cx).body,
                    PeekBody::File(file)
                        if file.content.is_none()
                            && file.landing == Some(Landing { line: 3, start_char: 4, end_char: 10 })
                )
            })
        });
        assert!(single, "the single location became the file's loading pane");

        // Several locations: the picker takes the sheet, carrying them.
        let picked = cx.update(|_window, cx| {
            screen.update(cx, |screen, cx| {
                screen.peek_hover.clear_peek_sheets();
                screen.peek_hover.bump_peek_generation();
                let id = screen.peek_hover.peek_generation();
                let view = cx.new(|_| {
                    PeekSheetView::new(
                        screen.weak_self.clone(),
                        id,
                        PeekBody::Loading {
                            word: "thing".to_owned(),
                            // The click's file stands elsewhere: these
                            // answers are not same-file jumps.
                            file: PathBuf::from("elsewhere.rs"),
                            from_sheet: false,
                        },
                    )
                });
                screen.peek_hover.push_peek_sheet(view);
                let action = screen.on_peek_outcome(
                    id,
                    outcome(vec![location(3, None), location(7, None)]),
                    cx,
                );
                assert!(
                    matches!(action, PeekOutcomeAction::Open),
                    "the picker keeps the sheet — the window owes its open"
                );
                matches!(
                    &screen.peek_hover.peek_sheets()[0].read(cx).body,
                    PeekBody::Picker { kind, word, rows }
                        if *kind == PeekKind::Definition
                            && word == "thing"
                            && rows.len() == 2
                )
            })
        });
        assert!(picked, "several locations opened the picker");
    }

    /// An empty answer closes the sheet and takes it off the stack —
    /// the toast carries the emptiness; the window stays clean, the
    /// loading sheet never having stood in it.
    #[gpui_kit::test]
    fn an_empty_answer_closes_its_sheet(cx: &mut gpui_kit::TestAppContext) {
        let (screen, cx) = peek_over(cx);
        let closed = cx.update(|_window, cx| {
            screen.update(cx, |screen, cx| {
                screen.peek_hover.clear_peek_sheets();
                screen.peek_hover.bump_peek_generation();
                let id = screen.peek_hover.peek_generation();
                let view = cx.new(|_| {
                    PeekSheetView::new(
                        screen.weak_self.clone(),
                        id,
                        PeekBody::Loading {
                            word: "thing".to_owned(),
                            file: PathBuf::from("elsewhere.rs"),
                            from_sheet: false,
                        },
                    )
                });
                screen.peek_hover.push_peek_sheet(view);
                screen.on_peek_outcome(
                    id,
                    Some(worker::Outcome::Peek(Ok(worker::PeekOutcome {
                        kind: PeekKind::Definition,
                        locations: vec![],
                        outside_project: false,
                    }))),
                    cx,
                )
            })
        });
        assert!(
            matches!(closed, PeekOutcomeAction::Quiet),
            "an empty answer closes the sheet — the window owes nothing"
        );
        assert_eq!(
            cx.update(|_window, cx| screen.read(cx).peek_hover.peek_sheets().len()),
            0,
            "the closed sheet left the stack"
        );
    }

    /// An outside-project answer — the symbol defined where the checkout
    /// does not reach — closes its sheet the way an empty one does: the
    /// toast carries the different story, the stack the same emptiness.
    #[gpui_kit::test]
    fn an_outside_project_answer_closes_its_sheet(cx: &mut gpui_kit::TestAppContext) {
        let (screen, cx) = peek_over(cx);
        let outside = cx.update(|_window, cx| {
            screen.update(cx, |screen, cx| {
                screen.peek_hover.clear_peek_sheets();
                screen.peek_hover.bump_peek_generation();
                let id = screen.peek_hover.peek_generation();
                let view = cx.new(|_| {
                    PeekSheetView::new(
                        screen.weak_self.clone(),
                        id,
                        PeekBody::Loading {
                            word: "thing".to_owned(),
                            // The click's file stands elsewhere: these
                            // answers are not same-file jumps.
                            file: PathBuf::from("elsewhere.rs"),
                            from_sheet: false,
                        },
                    )
                });
                screen.peek_hover.push_peek_sheet(view);
                screen.on_peek_outcome(
                    id,
                    Some(worker::Outcome::Peek(Ok(worker::PeekOutcome {
                        kind: PeekKind::Definition,
                        locations: vec![],
                        outside_project: true,
                    }))),
                    cx,
                )
            })
        });
        assert!(
            matches!(outside, PeekOutcomeAction::Quiet),
            "an outside-project answer closes the sheet — the window owes nothing"
        );
        assert_eq!(
            cx.update(|_window, cx| screen.read(cx).peek_hover.peek_sheets().len()),
            0,
            "the closed sheet left the stack"
        );
    }

    /// A same-file definition jumps in place over the diff: the loading
    /// sheet leaves the stack without a file pane standing up, the spot
    /// scrolls into view, and the definition's span marks it.
    #[gpui_kit::test]
    fn a_same_file_definition_jumps_in_place(cx: &mut gpui_kit::TestAppContext) {
        let (screen, cx) = peek_over(cx);
        // The installed diff carries the file the jump lands in.
        let patch = file_patch("a.rs", "fn alpha() {}\nlet x = alpha();\n");
        cx.update(|_window, cx| {
            screen.update(cx, |screen, cx| {
                let files = DiffFile::parse(&patch).expect("the patch parses");
                screen
                    .diff_view
                    .diff_state()
                    .update(cx, |state, cx| state.set_files(files, cx));
            });
        });
        cx.update(|_window, cx| {
            screen.update(cx, |screen, cx| {
                screen.peek_hover.clear_peek_sheets();
                screen.peek_hover.bump_peek_generation();
                let id = screen.peek_hover.peek_generation();
                let view = cx.new(|_| {
                    PeekSheetView::new(
                        screen.weak_self.clone(),
                        id,
                        PeekBody::Loading {
                            word: "alpha".to_owned(),
                            file: PathBuf::from("a.rs"),
                            from_sheet: false,
                        },
                    )
                });
                screen.peek_hover.push_peek_sheet(view);
                // `alpha` defined on line 1, bytes 3..8 — the context
                // carries the line's own text.
                let location = PeekLocation {
                    path: PathBuf::from("a.rs"),
                    line: 1,
                    name: Some("alpha".to_owned()),
                    range: Some((0, 3, 0, 8)),
                    context: Some(PeekContext {
                        lines: vec!["fn alpha() {}".to_owned(), "let x = alpha();".to_owned()],
                        index: 0,
                    }),
                };
                let action = screen.on_peek_outcome(
                    id,
                    Some(worker::Outcome::Peek(Ok(worker::PeekOutcome {
                        kind: PeekKind::Definition,
                        locations: vec![location],
                        outside_project: false,
                    }))),
                    cx,
                );
                assert!(
                    matches!(action, PeekOutcomeAction::Quiet),
                    "the loading sheet leaves with the jump — the window owes nothing"
                );
                assert!(
                    screen.peek_hover.peek_sheets().is_empty(),
                    "no file pane stands up for an in-place jump"
                );
                let mark = screen.diff_view.jump_highlight().expect("the spot marks");
                assert_eq!(mark.span(), 3..8, "the definition's own bytes");
                assert_eq!(mark.position().line(), 1);
                assert_eq!(mark.position().path().as_str(), "a.rs");
            });
        });
    }

    /// A sheet gesture's same-file definition jumps within the pane:
    /// the loading sheet leaves, the pane beneath stands again, and its
    /// landing spot becomes the jump's mark.
    #[gpui_kit::test]
    fn a_sheet_gesture_jumps_within_its_own_pane(cx: &mut gpui_kit::TestAppContext) {
        let (screen, cx) = peek_over(cx);
        let marked = cx.update(|_window, cx| {
            screen.update(cx, |screen, cx| {
                screen.peek_hover.clear_peek_sheets();
                screen.peek_hover.bump_peek_generation();
                let id = screen.peek_hover.peek_generation();
                // The pane the click came over — beneath the loading one.
                let diff_state = FileBody::new_diff_state(cx);
                let pane = cx.new(|_| {
                    PeekSheetView::new(
                        screen.weak_self.clone(),
                        id.saturating_sub(1),
                        PeekBody::File(FileBody::loading(PathBuf::from("a.rs"), None, diff_state)),
                    )
                });
                screen.peek_hover.push_peek_sheet(pane);
                let loading = cx.new(|_| {
                    PeekSheetView::new(
                        screen.weak_self.clone(),
                        id,
                        PeekBody::Loading {
                            word: "beta".to_owned(),
                            file: PathBuf::from("a.rs"),
                            from_sheet: true,
                        },
                    )
                });
                screen.peek_hover.push_peek_sheet(loading);
                let location = PeekLocation {
                    path: PathBuf::from("a.rs"),
                    line: 2,
                    name: Some("beta".to_owned()),
                    range: Some((1, 4, 1, 8)),
                    context: None,
                };
                let action = screen.on_peek_outcome(
                    id,
                    Some(worker::Outcome::Peek(Ok(worker::PeekOutcome {
                        kind: PeekKind::Definition,
                        locations: vec![location],
                        outside_project: false,
                    }))),
                    cx,
                );
                assert!(
                    matches!(action, PeekOutcomeAction::Quiet),
                    "the loading sheet leaves with the jump — the window owes nothing"
                );
                assert_eq!(
                    screen.peek_hover.peek_sheets().len(),
                    1,
                    "the pane beneath stands"
                );
                matches!(
                    &screen.peek_hover.peek_sheets()[0].read(cx).body,
                    PeekBody::File(file)
                        if file.landing
                            == Some(Landing {
                                line: 2,
                                start_char: 4,
                                end_char: 8
                            })
                )
            })
        });
        assert!(marked, "the pane's landing spot became the jump's mark");
    }

    /// The jump's highlight reads the definition's span against the
    /// attached context: a same-line range carries its bytes; a
    /// multi-line range, missing context, or missing range leaves the
    /// jump unmarked.
    #[test]
    fn the_jump_highlight_reads_the_context_line() {
        let location = |range: Option<(usize, usize, usize, usize)>, context| PeekLocation {
            path: PathBuf::from("a.rs"),
            line: 2,
            name: None,
            range,
            context,
        };
        let context = || {
            Some(PeekContext {
                lines: vec!["fn one() {}".to_owned(), "let x = beta();".to_owned()],
                index: 1,
            })
        };
        // `beta` stands at units 8..12 of the attached line — ASCII, so
        // bytes and units agree.
        let mark = jump_highlight(&location(Some((1, 8, 1, 12)), context())).expect("marks");
        assert_eq!(mark.span(), 8..12);
        assert_eq!(mark.position().line(), 2);
        assert_eq!(mark.position().path().as_str(), "a.rs");
        // A multi-line range jumps but stays unmarked.
        assert!(jump_highlight(&location(Some((1, 8, 2, 2)), context())).is_none());
        // No context: nothing to read the span against.
        assert!(jump_highlight(&location(Some((1, 8, 1, 12)), None)).is_none());
        // No range at all.
        assert!(jump_highlight(&location(None, context())).is_none());
    }

    /// A file read's content installs as the pane's code: the whole-file
    /// patch lands in the pane's diff state, verbatim, with no error.
    #[gpui_kit::test]
    fn a_files_content_installs_as_the_panes_code(cx: &mut gpui_kit::TestAppContext) {
        let (screen, cx) = peek_over(cx);
        let content = "fn one() {}\nfn two() {}\n";
        cx.update(|_window, cx| {
            screen.update(cx, |screen, cx| {
                screen.peek_hover.bump_peek_generation();
                let id = screen.peek_hover.peek_generation();
                let diff_state = FileBody::new_diff_state(cx);
                let view = cx.new(|_| {
                    PeekSheetView::new(
                        screen.weak_self.clone(),
                        id,
                        PeekBody::File(FileBody::loading(PathBuf::from("a.rs"), None, diff_state)),
                    )
                });
                screen.peek_hover.push_peek_sheet(view);
                screen.on_peek_file_outcome(
                    id,
                    Some(worker::Outcome::PeekFile(Ok(worker::PeekFileOutcome {
                        path: PathBuf::from("a.rs"),
                        content: content.to_owned(),
                    }))),
                    cx,
                );
                screen.peek_hover.peek_sheets()[0].update(cx, |view, cx| {
                    let PeekBody::File(file) = &mut view.body else {
                        panic!("the pane stands");
                    };
                    assert_eq!(file.content.as_deref(), Some(content));
                    assert!(file.error.is_none());
                    let files = file.diff_state.read(cx).files();
                    assert_eq!(files.len(), 1, "the file installed");
                    assert_eq!(files[0].path().as_str(), "a.rs");
                });
            });
        });
    }

    /// The trip home clears the peek stack: the sheets are the review's
    /// — they go with the page, window included.
    #[gpui_kit::test]
    fn the_trip_home_closes_every_sheet(cx: &mut gpui_kit::TestAppContext) {
        let (screen, cx) = peek_over(cx);
        let screen_for_window = screen.clone();
        cx.update(|_window, cx| {
            screen.update(cx, |screen, cx| {
                for request in 1..=2 {
                    let view = cx.new(|_| {
                        PeekSheetView::new(
                            screen.weak_self.clone(),
                            request,
                            PeekBody::Loading {
                                word: "thing".to_owned(),
                                file: PathBuf::from("elsewhere.rs"),
                                from_sheet: false,
                            },
                        )
                    });
                    screen.peek_hover.push_peek_sheet(view);
                }
            });
        });
        cx.update(|window, cx| {
            window.open_sheet(cx, peek_sheet_builder(screen_for_window.downgrade()));
        });
        settle(cx);
        assert!(sheet_open(cx), "a sheet stands");

        cx.update(|_window, cx| {
            screen.update(cx, ReviewScreen::go_back);
        });
        cx.run_until_parked();
        settle(cx);
        assert_eq!(
            sheet_count(&screen, cx),
            0,
            "the trip home cleared the stack"
        );
        assert!(!sheet_open(cx), "the window stands clean");
    }

    /// A sheet gesture's answer: the underline routes to the sheet's
    /// file pane — the page the go-to-definition opened — and not to
    /// the diff beneath it. The screen's hover side owns the routing;
    /// the pane the underline lands on is the peek side's.
    #[gpui_kit::test]
    fn a_sheet_gesture_routes_the_underline_to_its_file_pane(cx: &mut gpui_kit::TestAppContext) {
        let (screen, cx) = peek_over(cx);
        cx.update(|_window, cx| {
            screen.update(cx, |screen, cx| {
                // The sheet the gesture stands in: a file pane of its own.
                let diff_state = FileBody::new_diff_state(cx);
                let sheet = cx.new(|_| {
                    PeekSheetView::new(
                        None,
                        0,
                        PeekBody::File(FileBody::loading(PathBuf::from("a.rs"), None, diff_state)),
                    )
                });
                // The dispatch the hover left behind: the stamp, the
                // home, and the word's span held back for the answer.
                screen.peek_hover.bump_hover_generation();
                screen.peek_hover.set_hover_sheet(Some(sheet.clone()));
                screen
                    .peek_hover
                    .set_hover_pending_underline(Some(DiffSpanHighlight::new(
                        DiffLinePosition::new("a.rs", DiffSide::Modified, 3),
                        4..9,
                    )));
                screen.on_hover_outcome(
                    1,
                    Some(worker::Outcome::Hover(Ok(worker::HoverOutcome {
                        docs: None,
                        defined: true,
                    }))),
                    cx,
                );
                // The answer landed on the sheet's pane...
                let PeekBody::File(file) = &sheet.read(cx).body else {
                    panic!("the sheet carries a file pane");
                };
                assert!(
                    file.hover_underline.is_some(),
                    "the definition's answer underlines the sheet's word"
                );
                // ...and not on the diff beneath it.
                assert!(
                    screen.peek_hover.hover_underline().is_none(),
                    "the diff stays plain"
                );
            });
        });
    }
}
