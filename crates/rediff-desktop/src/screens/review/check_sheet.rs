//! The checks sheet: the right-side drawer a completed Actions row
//! opens — the clicked check's own job log, fetched once at the open.
//!
//! The sheet stands the clicked check's logs alone — one job, not the
//! whole workflow run: the job GitHub carries behind the check, keyed
//! by the job ID the check's own page rides. The job's steps stand as
//! the outermost sections: every line rides the last step whose
//! length-carrying window starts at or behind its stamp — a
//! zero-length step (a skipped one, a post-job phase) carries no lines
//! and stands its header alone, so a failing step's tail-flush belongs
//! to the step whose output it is, not to the phase after it. Within a
//! step the log text stands as itself: its own structure — the runner's
//! `##[group]` / `##[endgroup]` and the workflows' `::group::` /
//! `::endgroup::`, and the runner's `##[start-action]` /
//! `##[end-action]` pairs — standing up collapsible sections, collapsed
//! by default, their content opening under the reviewer's own click;
//! every other line standing flat in the text's own order, blank lines
//! included, stamps, escapes, and the runner's `[command]` echoes
//! stripped on the way in. The list is virtualized: logs run huge, and
//! the list materializes only the rows it draws.
//!
//! The sheet is static by design (D7): the logs are fetched once, at
//! the open, and stand until the sheet closes — no polling, no
//! tailing, no refresh button; reopening refreshes. The status bar
//! carries the fetch from its start to its end, the sheet's one wait.
//! The screen it was opened from stands behind a weak handle only for
//! the liveness guard: a sheet whose screen is gone stands no content,
//! the review sheet's own posture for a screen that went underneath it.

use std::{collections::HashSet, path::PathBuf};

use gpui_kit::{
    ClipboardItem, Context, DefiniteLength, Entity, FontWeight, InteractiveElement as _,
    IntoElement, Render, StatefulInteractiveElement as _, WeakEntity, Window,
    base::SelectableText,
    component::{
        ActiveTheme as _, Placement, Sizable as _, WindowExt as _,
        button::{Button, ButtonVariants as _},
        h_flex,
        scroll::ScrollableElement as _,
        sheet::Sheet,
        spinner::Spinner,
        v_flex,
    },
    div,
    prelude::*,
    px, rems,
};
use rediff_core::github::{CheckRun, WorkflowJobLog, WorkflowJobStep};

use crate::{
    activity::{self, Activity},
    app::{self, RediffApp},
    cache, entity,
    worker::{self, WorkerHandle},
};

use super::{
    ReviewScreen,
    checks::{
        CheckClick, check_click, check_display, check_status_element, display_from, job_time_text,
        stamp_epoch_secs, strip_ansi,
    },
};

/// The fraction of the window the sheet covers: log lines need width —
/// the peek sheets' own fraction, for code-like content.
const SHEET_FRACTION: f32 = 0.45;

/// The indent one nesting depth of the log carries, in pixels: a
/// group's lines stand one step in from the group's header, GitHub's
/// own log look.
const DEPTH_INDENT: f32 = 12.0;

// ----------------------------------------------------------------------
// The parsed log model
// ----------------------------------------------------------------------

/// One block of the parsed log: a line, a group, or a step — the tree
/// the collapsible sections stand over. The steps are the outermost
/// sections: the job's own phases over the log's lines.
#[derive(Debug, Clone, PartialEq, Eq)]
enum LogBlock {
    /// A log line — its index into the delegate's flat lines.
    Line { ix: usize },
    /// A group — its index into the delegate's flat groups, its
    /// children nested beneath.
    Group { gid: usize, children: Vec<Self> },
    /// A step — its index into the parsed log's steps, its children
    /// nested beneath: the lines riding the step whose start stands
    /// nearest behind their stamp.
    Step { sid: usize, children: Vec<Self> },
}

/// One group of the log: the title the section header stands, in the
/// log's reading order.
#[derive(Debug, Clone, PartialEq, Eq)]
struct LogGroup {
    title: String,
}

/// One flattened row of the list: a step's or a group's section header,
/// or a log line — the rows standing in the text's own order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LogRow {
    /// A step's section header — the click flipping the step's stand.
    StepHeader { sid: usize, depth: usize },
    /// A group's section header — the click flipping the group's stand.
    GroupHeader { gid: usize, depth: usize },
    /// A log line — its index into the delegate's lines, indented by
    /// its nesting depth. Blank lines stand as rows of their own.
    Line { ix: usize, depth: usize },
}

/// The parsed log: the block tree, the lines flat in reading order,
/// the groups in reading order, the steps in reading order — four
/// standing answers over one text.
#[derive(Debug, Default)]
struct ParsedLog {
    blocks: Vec<LogBlock>,
    lines: Vec<String>,
    groups: Vec<LogGroup>,
    steps: Vec<WorkflowJobStep>,
}

/// Parse the log text into the job's steps and their content: the
/// steps standing as the outermost sections, the group commands
/// standing up collapsible groups within them, and everything else
/// standing as a plain line in the text's own order, blank lines
/// included. The runner's downloaded shape stands: the log's BOM
/// stripped, every line's timestamp cut — the log's own stamp ahead of
/// its content — and the escapes stripped before the commands read. The
/// raw text stands whole for the copy and the download; only the
/// display parses.
/// The step assignment reads the line's stamp against the steps'
/// starts: the line rides the last step whose length-carrying window
/// starts at or behind its stamp. A zero-length step — a skipped one, a
/// post-job phase — claims no lines: the runner flushes a step's tail
/// (a failing command's summary, its exit's complaint) after the API's
/// whole-second stamp already moved on, and those lines belong to the
/// step whose output they are, not to whatever phase begins in the same
/// second. A step standing no readable start claims nothing. A line
/// ahead of the first length-carrying step's start stands rootless; an
/// unstamped line — the runner's chunk boundary splitting a line in two
/// — rides the step the last stamped line rode.
/// Groups ride either spelling — the runner's `##[group]Title` /
/// `##[endgroup]` and the workflows' own `::group::Title` /
/// `::endgroup::`. Groups nest; a group the text never closes stands
/// closed at the text's end, and an endgroup with no group open stands
/// nothing. A group belongs to the step it opened in: the step moving,
/// the open groups close into it.
/// The runner's action markers stand sections too: `##[start-action]`
/// opens one under the action's `display=` name and `##[end-action]`
/// closes it, the action's output nesting beneath. The runner's
/// `[command]` echoes — the command line ahead of its own output —
/// stand no content and drop. The annotation commands — `##[error]`
/// and its kin — stand their message, the severity syntax dropped.
fn parse_log(text: &str, steps: &[WorkflowJobStep]) -> ParsedLog {
    let mut parsed = ParsedLog::default();
    // The download's byte-order mark stands ahead of the first line —
    // it reads no character.
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    // The start each step claims its lines by: `None` for a step
    // standing no readable start or no length — a skipped one, a
    // post-job phase — which claims none.
    let claims: Vec<Option<i64>> = steps
        .iter()
        .map(|step| {
            let start = step.started_at.as_deref().and_then(stamp_epoch_secs)?;
            let end = step.completed_at.as_deref().and_then(stamp_epoch_secs)?;
            (end > start).then_some(start)
        })
        .collect();
    // The steps' children, gathered per step in reading order.
    let mut step_children: Vec<Vec<LogBlock>> = vec![Vec::new(); steps.len()];
    // The root's children — the lines standing ahead of the first
    // length-carrying step's start.
    let mut root_children: Vec<LogBlock> = Vec::new();
    // The open groups, innermost last: the children gathered so far
    // and the group's own index.
    let mut open: Vec<(usize, Vec<LogBlock>)> = Vec::new();
    // The step the lines ride now — `None` for the root.
    let mut current: Option<usize> = None;
    for raw in strip_ansi(text).lines() {
        let trimmed = raw.trim_end();
        let line = strip_timestamp(trimmed);
        // The runner's command echo — `[command]...` — stands no
        // content of its own and places nothing in the timeline: the
        // command's output follows it, and the sections around it name
        // the phase. The echo drops.
        if line.starts_with("[command]") {
            continue;
        }
        // The step this line's stamp falls in: the last claiming step
        // whose start stands at or behind the stamp. An unstamped line
        // rides the step the last stamped line rode.
        let step = stamp_epoch_secs(trimmed)
            .and_then(|stamp| {
                (0..steps.len())
                    .rev()
                    .find(|&sid| claims[sid].is_some_and(|start| start <= stamp))
            })
            .or(current);
        if step != current {
            // The step moved: the groups open in the old context close
            // into it — a group belongs to the step it opened in.
            match current {
                Some(sid) => close_open_groups(&mut open, &mut step_children[sid]),
                None => close_open_groups(&mut open, &mut root_children),
            }
            current = step;
        }
        let context: &mut Vec<LogBlock> =
            current.map_or(&mut root_children, |sid| &mut step_children[sid]);
        if let Some(title) = command_arg(line, "group") {
            let gid = parsed.groups.len();
            parsed.groups.push(LogGroup {
                title: title.to_owned(),
            });
            open.push((gid, Vec::new()));
            continue;
        }
        if command_arg(line, "endgroup").is_some() {
            close_group(&mut open, context);
            continue;
        }
        // The runner's action markers stand sections too: the
        // start-action opens one under the action's own `display=`
        // name, the end-action closes it — the action's output nesting
        // beneath, groups within.
        if let Some(marker) = action_marker(line) {
            match marker {
                ActionMarker::Start(args) => {
                    let gid = parsed.groups.len();
                    parsed.groups.push(LogGroup {
                        title: action_title(args).to_owned(),
                    });
                    open.push((gid, Vec::new()));
                }
                ActionMarker::End => close_group(&mut open, context),
            }
            continue;
        }
        // The runner's annotation commands — error, warning, notice,
        // debug — stand their message: the marker is GitHub's severity
        // syntax, the message the log's content.
        let message = ["error", "warning", "notice", "debug"]
            .iter()
            .find_map(|cmd| command_arg(line, cmd))
            .unwrap_or(line);
        // Every line stands — the blank ones included, their emptiness
        // their own: the text's paragraph breaks stand as the sheet's.
        let ix = parsed.lines.len();
        parsed.lines.push(message.to_owned());
        match open.last_mut() {
            Some((_, children)) => children.push(LogBlock::Line { ix }),
            None => context.push(LogBlock::Line { ix }),
        }
    }
    // The groups the text never closed stand closed at its end — in
    // the context the last line rode.
    match current {
        Some(sid) => close_open_groups(&mut open, &mut step_children[sid]),
        None => close_open_groups(&mut open, &mut root_children),
    }
    // The blocks in reading order: the root's content first — the
    // lines standing ahead of the steps — then every step, the steps
    // carrying no lines standing their headers alone.
    parsed.blocks = root_children;
    parsed.blocks.extend(
        step_children
            .into_iter()
            .enumerate()
            .map(|(sid, children)| LogBlock::Step { sid, children }),
    );
    parsed.steps = steps.to_vec();
    parsed
}

/// Close every open group, innermost first: each one's children stand
/// as a group block under its parent — the context standing when no
/// group rides above.
fn close_open_groups(open: &mut Vec<(usize, Vec<LogBlock>)>, context: &mut Vec<LogBlock>) {
    while !open.is_empty() {
        close_group(open, context);
    }
}

/// The runner's timestamp prefix a downloaded log line carries:
/// `2026-12-22T09:38:52.2211392Z ` — the log's own stamp ahead of
/// every line's content, one whitespace character between the stamp
/// and the content. Cut for the display, which stands the log itself;
/// the raw text stands whole for the copy and the download. The cut
/// takes the stamp and the one separator only — the content's own
/// indentation stands after it. The stamp's zone stands required: a
/// line whose shape stops short of it stands whole, the cut never
/// hiding content behind a half stamp. A line standing nothing but the
/// stamp — the log's blank lines, the runner's own paragraph breaks —
/// stands empty after the cut.
fn strip_timestamp(line: &str) -> &str {
    let b = line.as_bytes();
    let digit = |ix: usize| b.get(ix).is_some_and(u8::is_ascii_digit);
    // The date and time: `YYYY-MM-DDThh:mm:ss` — nineteen characters,
    // the digits standing at these places.
    let stamp_shape = [0, 1, 2, 3, 5, 6, 8, 9, 11, 12, 14, 15, 17, 18]
        .iter()
        .all(|&ix| digit(ix))
        && b.get(4) == Some(&b'-')
        && b.get(7) == Some(&b'-')
        && b.get(10) == Some(&b'T')
        && b.get(13) == Some(&b':')
        && b.get(16) == Some(&b':');
    if !stamp_shape {
        return line;
    }
    let mut ix = 19;
    // The optional fraction: `.fffffffff`.
    if b.get(ix) == Some(&b'.') {
        let mut end = ix + 1;
        while digit(end) {
            end += 1;
        }
        if end > ix + 1 {
            ix = end;
        }
    }
    // The zone: `Z` — the runner's stamp always carries it. A line
    // whose shape stops short of the zone stands whole: the cut never
    // hides content behind a half stamp.
    if b.get(ix) != Some(&b'Z') {
        return line;
    }
    ix += 1;
    // The separator: the runner's one whitespace between stamp and
    // content — consumed when it stands. A stamp-only line carries
    // none: the cut ends at the stamp, and the line stands empty.
    if matches!(b.get(ix), Some(b' ' | b'\t')) {
        ix += 1;
    }
    &line[ix..]
}

/// Close the innermost open group: its children stand as a group block
/// under the parent — the root standing when no group rides above.
fn close_group(open: &mut Vec<(usize, Vec<LogBlock>)>, root: &mut Vec<LogBlock>) {
    let Some((gid, children)) = open.pop() else {
        return;
    };
    let block = LogBlock::Group { gid, children };
    match open.last_mut() {
        Some((_, parents)) => parents.push(block),
        None => root.push(block),
    }
}

/// Whether `line` stands the `command` workflow command and the
/// argument after it — the group's title. GitHub's logs carry the
/// runner's own spelling — `##[group]Title`, `##[endgroup]` — and the
/// workflows' own — `::group::Title`, `::endgroup::`; both read, the
/// command's name riding GitHub's own case-insensitive rule.
fn command_arg<'a>(line: &'a str, command: &str) -> Option<&'a str> {
    if let Some(rest) = line.strip_prefix("::") {
        let (name, arg) = rest.split_once("::")?;
        return name.eq_ignore_ascii_case(command).then(|| arg.trim());
    }
    if let Some(rest) = line.strip_prefix("##[") {
        let (name, arg) = rest.split_once(']')?;
        return name.eq_ignore_ascii_case(command).then(|| arg.trim());
    }
    None
}

/// One of the runner's action markers: the section opening under the
/// action's name — the arguments after the command stand for its
/// title — or the section closing.
enum ActionMarker<'a> {
    /// The action's section opens; the arguments stand for its title.
    Start(&'a str),
    /// The action's section closes.
    End,
}

/// The runner's action marker a line stands, or `None`:
/// `##[start-action ...]` and `##[end-action ...]`. The runner's own
/// brackets carry the command and its arguments — the `display=` and
/// `id=` pairs — inside them, so the line's content past the command's
/// name stands the arguments; the workflows' spelling carries no
/// action marker, so only the runner's reads.
fn action_marker(line: &str) -> Option<ActionMarker<'_>> {
    let rest = line.strip_prefix("##[")?;
    let (body, _) = rest.split_once(']')?;
    let (command, args) = match body.split_once(' ') {
        Some((command, args)) => (command, args),
        None => (body, ""),
    };
    if command.eq_ignore_ascii_case("start-action") {
        Some(ActionMarker::Start(args.trim()))
    } else if command.eq_ignore_ascii_case("end-action") {
        Some(ActionMarker::End)
    } else {
        None
    }
}

/// The title an action section stands under: the `display=` argument
/// the runner's `##[start-action]` carries — the action's own
/// human-readable name — ahead of the other `;`-separated arguments. A
/// start-action standing no `display=` falls back to its `id=`, and one
/// standing neither to a bare "Action".
fn action_title(arg: &str) -> &str {
    let mut id = None;
    for pair in arg.split(';') {
        let pair = pair.trim();
        if let Some(display) = pair.strip_prefix("display=") {
            let display = display.trim();
            if !display.is_empty() {
                return display;
            }
        } else if let Some(value) = pair.strip_prefix("id=") {
            id = Some(value.trim());
        }
    }
    id.filter(|value| !value.is_empty()).unwrap_or("Action")
}

/// The indent one nesting depth of the log carries, in pixels: a
/// group's lines stand one step in from the group's header, GitHub's
/// own log look. The cast stands here alone — depth is a nesting
/// count, never near a float's loss.
#[allow(clippy::cast_precision_loss)]
fn depth_indent(depth: usize) -> gpui_kit::Pixels {
    gpui_kit::px(DEPTH_INDENT * depth as f32)
}

/// Flatten the block tree into the list's rows: every step's and
/// group's header, the expanded sections' content nested beneath,
/// indented by their depth.
fn walk_blocks(
    blocks: &[LogBlock],
    expanded_groups: &HashSet<usize>,
    expanded_steps: &HashSet<usize>,
    depth: usize,
    rows: &mut Vec<LogRow>,
) {
    for block in blocks {
        match block {
            LogBlock::Line { ix } => rows.push(LogRow::Line { ix: *ix, depth }),
            LogBlock::Group { gid, children } => {
                rows.push(LogRow::GroupHeader { gid: *gid, depth });
                if expanded_groups.contains(gid) {
                    walk_blocks(children, expanded_groups, expanded_steps, depth + 1, rows);
                }
            }
            LogBlock::Step { sid, children } => {
                rows.push(LogRow::StepHeader { sid: *sid, depth });
                if expanded_steps.contains(sid) {
                    walk_blocks(children, expanded_groups, expanded_steps, depth + 1, rows);
                }
            }
        }
    }
}

// ----------------------------------------------------------------------
// The log model
// ----------------------------------------------------------------------

/// The sheet's log model: the job's log flattened into its rows —
/// every step's and group's section header, the expanded sections'
/// content nested beneath, indented by their depth. Collapse or expand
/// rebuilds the flattened rows; the view draws them as they stand. The
/// rows carry no heights of their own: the log's lines stand as
/// selectable text, wrapping to the sheet's width however long they
/// run — the sheet's own scroll stands over them, the component's
/// uniform-height list long since dropped for the wrapping.
struct LogModel {
    /// The parsed log: the tree, the lines flat, the groups and the
    /// steps in reading order — stood up once at the landing.
    parsed: ParsedLog,
    /// The expanded steps — every step stands collapsed unless it
    /// stands here: the job's sections reading as headers first, their
    /// content opening under the reviewer's own click.
    expanded_steps: HashSet<usize>,
    /// The expanded groups — every group stands collapsed unless it
    /// stands here: the log's sections reading as headers first, their
    /// content opening under the reviewer's own click.
    expanded_groups: HashSet<usize>,
    /// The flattened rows, rebuilt whenever a section's stand moves.
    rows: Vec<LogRow>,
}

impl LogModel {
    fn new() -> Self {
        Self {
            parsed: ParsedLog::default(),
            expanded_steps: HashSet::new(),
            expanded_groups: HashSet::new(),
            rows: Vec::new(),
        }
    }

    /// Stand the job's log up in the flattened model: the text parsed
    /// into its steps, groups, and lines — the job's steps standing as
    /// the outermost sections, every section standing collapsed — the
    /// rows materialize as they draw. A job without log text stands an
    /// empty model: the view's note body covers it.
    fn stand_up(&mut self, logs: &WorkflowJobLog) {
        self.parsed = logs
            .text
            .as_deref()
            .map_or_default(|text| parse_log(text, &logs.steps));
        self.expanded_steps.clear();
        self.expanded_groups.clear();
        self.rebuild();
    }

    /// Flip a step's stand and rebuild the flattened model.
    fn flip_step(&mut self, sid: usize) {
        if !self.expanded_steps.remove(&sid) {
            self.expanded_steps.insert(sid);
        }
        self.rebuild();
    }

    /// Flip a group's stand and rebuild the flattened model.
    fn flip_group(&mut self, gid: usize) {
        if !self.expanded_groups.remove(&gid) {
            self.expanded_groups.insert(gid);
        }
        self.rebuild();
    }

    /// Rebuild the flattened rows: every section's header, the expanded
    /// sections' content nested beneath — a collapsed section stands
    /// its header alone, its content dropping whole, nested sections
    /// included.
    fn rebuild(&mut self) {
        self.rows.clear();
        walk_blocks(
            &self.parsed.blocks,
            &self.expanded_groups,
            &self.expanded_steps,
            0,
            &mut self.rows,
        );
    }
}

// ----------------------------------------------------------------------
// The sheet view
// ----------------------------------------------------------------------

/// The checks sheet's body: the clicked check's job log — fetched once
/// at the open. The view owns everything it reads: the clicked check's
/// data, the repo root, the worker handle — the screen stands behind a
/// weak handle only for the liveness guard.
struct CheckSheetView {
    /// The clicked check: the fetch's keys — its ID and name — the
    /// title's fallback, and the header's icon and page.
    check: CheckRun,
    /// The screen the sheet was opened from — gone, the sheet stands no
    /// content.
    weak: Option<WeakEntity<ReviewScreen>>,
    /// The app's root handle — the status bar's log-fetch entry rides
    /// it, clearing through it should the sheet go before the answer
    /// lands.
    app_weak: Option<WeakEntity<RediffApp>>,
    /// The repo root the log fetch rides.
    repo_root: PathBuf,
    /// The worker handle the fetch dispatches through.
    worker: WorkerHandle,
    /// The fetch in flight.
    loading: bool,
    /// The job's logs, once the fetch lands.
    logs: Option<WorkflowJobLog>,
    /// The fetch's complaint, standing in the sheet's place.
    error: Option<String>,
    /// The flattened model over the job's log — the rows the sheet
    /// draws, the sections' stands the clicks flip.
    model: LogModel,
    /// The log's scroll handle — stood once, here, and re-tracked over
    /// the list every render: the list builder stands a fresh handle of
    /// its own each render, and a fresh handle stands the offset back to
    /// zero every frame — the wheel would move nothing. The retained
    /// handle keeps the offset across the frames, as the component
    /// library's own lists keep theirs.
    log_scroll: gpui_kit::component::VirtualListScrollHandle,
    /// The view's own handle — the section headers' clicks ride it back
    /// into the view: the handler outlives the render, and the virtual
    /// list's rows ride it too.
    self_weak: Option<WeakEntity<Self>>,
}

impl CheckSheetView {
    fn new(
        check: &CheckRun,
        weak: Option<WeakEntity<ReviewScreen>>,
        app_weak: Option<WeakEntity<RediffApp>>,
        repo_root: PathBuf,
        worker: WorkerHandle,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut view = Self {
            check: check.clone(),
            weak,
            app_weak: app_weak.clone(),
            repo_root,
            worker,
            loading: false,
            logs: None,
            error: None,
            model: LogModel::new(),
            log_scroll: gpui_kit::component::VirtualListScrollHandle::new(),
            self_weak: None,
        };
        // The stored logs stand up at once: the last fetched answer for
        // this check renders while the fresh fetch replaces it when it
        // lands — a cache remembers, it does not police. A miss stands
        // nothing: the fetch's spinner covers the wait.
        if let Some(cached) = cache::logs::lookup(
            cache::logs::default_dir().as_deref(),
            &view.repo_root,
            check.id,
        ) {
            view.logs = Some(cached.clone());
            view.model.stand_up(&cached);
        }
        // The fetch rides the sheet's own footing: its own oneshot,
        // drained here. Static by design (D7) — no timers, no polling;
        // reopening refreshes. The check's own page stands the job's
        // ID whole, the suite stands the chain behind it — a check
        // standing neither stands nothing to fetch: the complaint takes
        // the sheet's place, a stored answer standing over it.
        if view.logs.is_none() && check.html_url.is_none() && check.check_suite_id.is_none() {
            view.error = Some("this check carries nothing to read the logs of".to_owned());
            return view;
        }
        let repo = view.repo_root.clone();
        let (tx, rx) = futures::channel::oneshot::channel();
        if !view.worker.send(worker::Job::FetchCheckLogs {
            repo,
            check: view.check.clone(),
            reply: tx,
        }) {
            if view.logs.is_none() {
                view.error = Some("the review worker is gone — restart the app".to_owned());
            }
            return view;
        }
        // The status bar carries the fetch from its start to its end —
        // the one wait the sheet carries. A stored answer already
        // stands: the list renders it, the bar carries the refresh.
        activity::acquire(
            view.app_weak.as_ref(),
            Activity::CheckLogs,
            "Fetching logs…",
            cx,
        );
        view.loading = view.logs.is_none();
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let mut outcome = rx.await.ok();
            if outcome.is_none() {
                // The drain dropped the job behind a newer same-class
                // one — the fetch re-rides once.
                let retry = this
                    .upgrade()
                    .and_then(|view| view.update(cx, |view, _cx| view.resend_log_fetch()));
                if let Some(retry) = retry {
                    outcome = retry.await.ok();
                }
            }
            if let Some(view) = this.upgrade() {
                view.update(cx, |view, cx| view.land_fetch(outcome, cx));
            } else {
                // The sheet went before the answer landed: the status
                // bar's entry still clears through the root's handle.
                activity::clear(app_weak.as_ref(), Activity::CheckLogs, cx);
            }
        })
        .detach();
        view
    }

    /// The fetch's re-ride: the drain dropped the job behind a newer
    /// same-class one — the fetch re-rides once through the view's own
    /// footing; the retry queues behind whatever runs and lands when
    /// the worker frees. `None` when the worker is gone.
    fn resend_log_fetch(&self) -> Option<futures::channel::oneshot::Receiver<worker::Outcome>> {
        let (tx, rx) = futures::channel::oneshot::channel();
        let sent = self.worker.send(worker::Job::FetchCheckLogs {
            repo: self.repo_root.clone(),
            check: self.check.clone(),
            reply: tx,
        });
        sent.then_some(rx)
    }

    /// The fetch's landing: the fresh answer stands in the cache and in
    /// the sheet, the list standing it up; a failure stands over
    /// nothing already standing — the cache remembers, it does not
    /// police. The status bar's entry clears with the answer, whatever
    /// the answer was.
    fn land_fetch(&mut self, outcome: Option<worker::Outcome>, cx: &mut Context<Self>) {
        self.loading = false;
        activity::clear(self.app_weak.as_ref(), Activity::CheckLogs, cx);
        match outcome {
            Some(worker::Outcome::CheckLogs(Ok(logs))) => {
                // The fresh answer stands in the cache: the next open
                // renders it at once, this sheet's landing replacing it.
                cache::logs::store(
                    cache::logs::default_dir().as_deref(),
                    &self.repo_root,
                    self.check.id,
                    &logs,
                );
                self.logs = Some(logs.clone());
                self.model.stand_up(&logs);
            }
            Some(worker::Outcome::CheckLogs(Err(err))) => {
                // A stored answer stands over the failure — no complaint
                // displaces the last answer. With nothing standing, the
                // complaint takes the sheet's place.
                if self.logs.is_none() {
                    self.error = Some(err);
                }
            }
            // The job was dropped twice or the worker went away
            // mid-fetch: the sheet stands the complaint over whatever
            // stands — reopening retries it.
            _ => {
                if self.logs.is_none() {
                    self.error =
                        Some("the logs fetch was lost — reopen the sheet to retry".to_owned());
                }
            }
        }
        cx.notify();
    }

    /// The render tests' stand: a sheet view over logs already landed —
    /// the fetch's footing skipped, the landing's stand taken directly.
    /// The screen's weak handle rides for the liveness guard: a screen
    /// that stands dead would stand the sheet dead with it.
    #[cfg(test)]
    fn seeded(
        check: &CheckRun,
        logs: WorkflowJobLog,
        weak: Option<WeakEntity<ReviewScreen>>,
    ) -> Self {
        let mut view = Self {
            check: check.clone(),
            weak,
            app_weak: None,
            repo_root: PathBuf::from("/nonexistent-rediff-checks-test"),
            worker: crate::worker::spawn(),
            loading: false,
            logs: Some(logs),
            error: None,
            model: LogModel::new(),
            log_scroll: gpui_kit::component::VirtualListScrollHandle::new(),
            self_weak: None,
        };
        view.model
            .stand_up(view.logs.as_ref().expect("the seeded logs"));
        view
    }

    /// The view's own handle, set right after construction — the
    /// section headers' clicks ride it back into the view: the handler
    /// outlives the render, and the entity stands before the handle.
    fn set_self_weak(&mut self, weak: WeakEntity<Self>) {
        self.self_weak = Some(weak);
    }

    /// The sheet's header line: the clicked check's status icon, its
    /// title, the job's duration when the stamps stand, and the
    /// external-link button. The title resolves lazily: while loading
    /// it stands the check's bare name; once the logs land it reads
    /// `Workflow / job` — the job's own name under the run's workflow.
    fn header(&self, cx: &gpui_kit::App) -> gpui_kit::AnyElement {
        let display = check_display(&self.check);
        let muted = cx.theme().muted_foreground;
        let title = self.logs.as_ref().map_or_else(
            || self.check.name.clone(),
            |logs| {
                logs.workflow_name.as_deref().map_or_else(
                    || logs.name.clone(),
                    |workflow| format!("{workflow} / {}", logs.name),
                )
            },
        );
        // The job's duration: the stamps the fetch carried, read once
        // the logs land.
        let duration = self.logs.as_ref().and_then(|logs| {
            job_time_text(logs.started_at.as_deref(), logs.completed_at.as_deref())
        });
        let url = self.check.html_url.clone();
        // The log's copy and download stand over the log only: no text
        // standing, nothing to carry.
        let log_text = self.logs.as_ref().and_then(|logs| logs.text.clone());
        let suggested_name = self.logs.as_ref().map_or_else(
            || "logs.log".to_owned(),
            |logs| format!("{}.log", logs.name),
        );
        h_flex()
            .flex_none()
            .gap_2()
            .items_center()
            .px_3()
            .py_2()
            .border_b_1()
            .border_color(cx.theme().border)
            .debug_selector(|| "check-sheet-header".to_owned())
            .child(
                div()
                    .flex_none()
                    .text_sm()
                    .child(check_status_element(display, cx)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_sm()
                    .font_weight(FontWeight::MEDIUM)
                    .text_ellipsis()
                    .child(title),
            )
            .when_some(duration, |this, duration| {
                this.child(
                    div()
                        .flex_none()
                        .text_xs()
                        .text_color(muted)
                        .child(duration),
                )
            })
            .when_some(log_text, |this, text| {
                this.child(self.log_buttons(text, suggested_name.clone()))
            })
            .when_some(url, |this, url| {
                this.child(
                    Button::new("check-sheet-external-link")
                        .debug_selector(|| "check-sheet-external-link".to_owned())
                        .ghost()
                        .small()
                        .icon(gpui_kit::component::IconName::ExternalLink)
                        .tooltip("Open on GitHub")
                        .accessibility_label("Open the check's GitHub page")
                        .on_click(move |_, _, cx| {
                            cx.open_url(&url);
                        }),
                )
            })
            .into_any_element()
    }

    /// The log's copy and download: the raw text as GitHub served it —
    /// stamps and markers whole — into the clipboard and into a file of
    /// the reviewer's choosing. The display stands the parsed log;
    /// these stand the raw one, the log as an artifact.
    fn log_buttons(&self, text: String, suggested: String) -> gpui_kit::AnyElement {
        let app = self.app_weak.clone();
        h_flex()
            .gap_2()
            .items_center()
            .child(
                Button::new("check-sheet-copy")
                    .debug_selector(|| "check-sheet-copy".to_owned())
                    .ghost()
                    .small()
                    .icon(gpui_kit::assets::IconName::Copy)
                    .tooltip("Copy the raw log")
                    .accessibility_label("Copy the job's raw log text")
                    .on_click({
                        let text = text.clone();
                        let app = app.clone();
                        move |_, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
                            app::toast(app.as_ref(), app::Toast::Success, "Logs copied", cx);
                        }
                    }),
            )
            .child(
                Button::new("check-sheet-download")
                    .debug_selector(|| "check-sheet-download".to_owned())
                    .ghost()
                    .small()
                    .icon(gpui_kit::assets::IconName::Download)
                    .tooltip("Download the raw log")
                    .accessibility_label("Download the job's raw log text")
                    .on_click(move |_, _, cx| {
                        download_log(text.clone(), &suggested, app.clone(), cx);
                    }),
            )
            .into_any_element()
    }

    /// The note standing where the job's log would: what GitHub would
    /// not serve — the complaint truncated beside the words — or the
    /// placeholder of a job that has not finished. The routing gates on
    /// completed checks, so the placeholders stand defensive.
    fn note_body(logs: &WorkflowJobLog, cx: &gpui_kit::App) -> gpui_kit::AnyElement {
        let muted = cx.theme().muted_foreground;
        let (label, complaint) = if logs.status.eq_ignore_ascii_case("completed") {
            ("Logs not available", logs.error.as_deref())
        } else if logs.status.eq_ignore_ascii_case("in_progress") {
            ("Still running — logs appear once the job finishes", None)
        } else {
            ("Waiting", None)
        };
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_2()
            .px_4()
            .debug_selector(|| "check-sheet-note".to_owned())
            .child(div().text_sm().text_color(muted).child(label))
            .when_some(complaint, |this, error| {
                this.child(div().text_xs().text_color(muted).child(error.to_owned()))
            })
            .into_any_element()
    }
}

impl Render for CheckSheetView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // The screen the sheet was opened from: gone, the sheet stands
        // no content — the review sheet's own posture for a screen that
        // went underneath it.
        let alive = self
            .weak
            .as_ref()
            .is_some_and(|weak| weak.upgrade().is_some());
        if !alive {
            return div().into_any_element();
        }
        // The body: the fetch's spinner, its complaint, the job's log,
        // or the note standing where the log would — the four stand one
        // at a time.
        let body: gpui_kit::AnyElement = if self.loading {
            h_flex()
                .flex_1()
                .min_h_0()
                .justify_center()
                .child(Spinner::new())
                .into_any_element()
        } else if let Some(error) = self.error.as_deref() {
            // The complaint, standing in the sheet's place — no retry
            // button in v1 (D7): reopening refreshes.
            let muted = cx.theme().muted_foreground;
            div()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_2()
                .px_4()
                .debug_selector(|| "check-sheet-error".to_owned())
                .child(
                    div()
                        .text_sm()
                        .text_color(muted)
                        .child("The logs could not be loaded"),
                )
                .child(div().text_xs().text_color(muted).child(error.to_owned()))
                .child(
                    div()
                        .text_xs()
                        .text_color(muted.opacity(0.7))
                        .child("Reopen the sheet to try again"),
                )
                .into_any_element()
        } else if let Some(logs) = self.logs.as_ref() {
            if logs.text.is_some() {
                // The job's log in a variable-size virtual list: only
                // the visible range materializes — logs run huge — each
                // row's height estimated from the mono metrics, wrapped
                // lines included. The lines stand as selectable text.
                // The list rides the view's own entity; standing none
                // (defensive), the rows stand plain in a scroll column.
                if let Some(entity) = self.self_weak.as_ref().and_then(WeakEntity::upgrade) {
                    let item_sizes = self.row_sizes(window, cx);
                    gpui_kit::component::v_virtual_list(
                        entity,
                        "check-sheet-log",
                        item_sizes,
                        |view, range, _window, cx| view.rows_in(range, cx),
                    )
                    // The retained handle stands over the builder's own
                    // fresh one: the wheel's offset rides it frame to
                    // frame, instead of standing back to zero every
                    // render.
                    .track_scroll(&self.log_scroll)
                    .into_any_element()
                } else {
                    let rows = self.model.rows.clone();
                    div()
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scrollbar()
                        .debug_selector(|| "check-sheet-log".to_owned())
                        .children(
                            rows.into_iter()
                                .enumerate()
                                .map(|(row_ix, row)| self.row_element(row_ix, row, cx)),
                        )
                        .into_any_element()
                }
            } else {
                Self::note_body(logs, cx)
            }
        } else {
            div().into_any_element()
        };
        v_flex()
            .size_full()
            .debug_selector(|| "check-sheet".to_owned())
            .child(self.header(cx))
            .child(body)
            .into_any_element()
    }
}

impl CheckSheetView {
    /// One flattened row as the sheet draws it: a step's or a group's
    /// section header — the click flipping the section's stand — or a
    /// log line standing as selectable text.
    fn row_element(&self, row: usize, row_def: LogRow, cx: &gpui_kit::App) -> gpui_kit::AnyElement {
        match row_def {
            LogRow::StepHeader { sid, depth } => self.model.parsed.steps.get(sid).map_or_else(
                || div().into_any_element(),
                |step| self.step_header_element(row, sid, depth, step, cx),
            ),
            LogRow::GroupHeader { gid, depth } => self.model.parsed.groups.get(gid).map_or_else(
                || div().into_any_element(),
                |group| self.group_header_element(row, gid, depth, &group.title, cx),
            ),
            LogRow::Line { ix, depth } => self.model.parsed.lines.get(ix).map_or_else(
                || div().into_any_element(),
                |text| Self::line_element(row, text, depth, cx),
            ),
        }
    }

    /// One step's section header: the disclosure chevron, the step's
    /// status icon — the state folded exactly like a check run's — the
    /// step's name, indented by its nesting depth, and the click
    /// flipping the step's stand.
    fn step_header_element(
        &self,
        row: usize,
        sid: usize,
        depth: usize,
        step: &WorkflowJobStep,
        cx: &gpui_kit::App,
    ) -> gpui_kit::AnyElement {
        let muted = cx.theme().muted_foreground;
        let hover = cx.theme().list_hover;
        let display = display_from(&step.status, step.conclusion.as_deref());
        let expanded = self.model.expanded_steps.contains(&sid);
        // The handler outlives the render — the view's own handle rides
        // it.
        let weak = self.self_weak.clone();
        h_flex()
            .id(("check-sheet-step", sid))
            .debug_selector(move || format!("check-sheet-step-{row}"))
            .gap_2()
            .items_center()
            .min_w_0()
            .pl(depth_indent(depth))
            .cursor_pointer()
            .hover(move |this| this.bg(hover))
            .child(
                div()
                    .flex_none()
                    .text_sm()
                    .text_color(muted)
                    .child(if expanded {
                        gpui_kit::component::IconName::ChevronDown
                    } else {
                        gpui_kit::component::IconName::ChevronRight
                    }),
            )
            .child(
                div()
                    .flex_none()
                    .text_sm()
                    .child(check_status_element(display, cx)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_sm()
                    .font_weight(FontWeight::MEDIUM)
                    .text_ellipsis()
                    .child(step.name.clone()),
            )
            .on_click(move |_, _, cx| {
                entity::with_weak(weak.as_ref(), cx, move |view, cx| {
                    view.model.flip_step(sid);
                    cx.notify();
                });
            })
            .into_any_element()
    }

    /// One group's section header: the disclosure chevron, the group's
    /// title — indented by its nesting depth, the log's own — and the
    /// click flipping the group's stand.
    fn group_header_element(
        &self,
        row: usize,
        gid: usize,
        depth: usize,
        title: &str,
        cx: &gpui_kit::App,
    ) -> gpui_kit::AnyElement {
        let muted = cx.theme().muted_foreground;
        let hover = cx.theme().list_hover;
        let expanded = self.model.expanded_groups.contains(&gid);
        // The handler outlives the render — the view's own handle rides
        // it.
        let weak = self.self_weak.clone();
        h_flex()
            .id(("check-sheet-group", gid))
            .debug_selector(move || format!("check-sheet-group-{row}"))
            .gap_2()
            .items_center()
            .min_w_0()
            .pl(depth_indent(depth))
            .cursor_pointer()
            .hover(move |this| this.bg(hover))
            .child(
                div()
                    .flex_none()
                    .text_sm()
                    .text_color(muted)
                    .child(if expanded {
                        gpui_kit::component::IconName::ChevronDown
                    } else {
                        gpui_kit::component::IconName::ChevronRight
                    }),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_sm()
                    .font_weight(FontWeight::MEDIUM)
                    .text_ellipsis()
                    .child(title.to_owned()),
            )
            .on_click(move |_, _, cx| {
                entity::with_weak(weak.as_ref(), cx, move |view, cx| {
                    view.model.flip_group(gid);
                    cx.notify();
                });
            })
            .into_any_element()
    }

    /// One log line as the sheet draws it: monospace — the theme's own
    /// mono family, the diff viewer's and the peek previews' —
    /// indented by its nesting depth, the group's own, standing as
    /// selectable text: the line its own selection participant, ordered
    /// by its row, wrapping to the sheet's width however long it runs —
    /// the whole of it reads, and the reviewer's own drag across the
    /// lines selects them, Ctrl+C carrying the selection.
    fn line_element(
        row: usize,
        text: &str,
        depth: usize,
        cx: &gpui_kit::App,
    ) -> gpui_kit::AnyElement {
        let mono = cx.theme().mono_font_family.clone();
        let foreground = cx.theme().foreground;
        div()
            .w_full()
            .debug_selector(move || format!("check-sheet-line-{row}"))
            .pl(depth_indent(depth))
            .child(
                SelectableText::new(("check-sheet-line", row), text.to_owned())
                    .document_order(row as u64)
                    .text_style(gpui_kit::TextStyleRefinement {
                        font_family: Some(mono),
                        font_size: Some(rems(0.75).into()),
                        color: Some(foreground),
                        ..Default::default()
                    }),
            )
            .into_any_element()
    }

    /// The rows' estimated heights for the virtual list: the headers
    /// stand their fixed row height; the lines wrap to the sheet's
    /// width — the estimate read off the mono metrics at the log's font
    /// size, a line standing as many display lines as its length needs,
    /// each as tall as the style's own line height. The estimate stands
    /// exact against the row it sizes: the list tiles the rows on it,
    /// and a slot standing short would overlap the row beneath.
    // The casts stand here alone: depths and wrap counts are small
    // whole numbers, the metrics floats bounded by the screen — never
    // near a float's loss or an integer's overflow.
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )]
    fn row_sizes(
        &self,
        window: &Window,
        cx: &gpui_kit::App,
    ) -> std::rc::Rc<Vec<gpui_kit::Size<gpui_kit::Pixels>>> {
        // The sheet's width: the fraction of the window, the chrome
        // stood aside generously — the padding, the scrollbar, the
        // estimate's own slack.
        let avail = (window.bounds().size.width * SHEET_FRACTION - px(32.)).max(px(1.));
        let font_size = rems(0.75).to_pixels(window.rem_size());
        let text_system = window.text_system();
        let font_id = text_system.resolve_font(&gpui_kit::Font {
            family: cx.theme().mono_font_family.clone(),
            ..Default::default()
        });
        // The mono family stands one width for every character: the
        // advance of any one of them measures the line's fill.
        let char_width = text_system.layout_width(font_id, font_size, 'm');
        // The display line's height: the style's own line height — the
        // inherited default stands, the golden ratio of the font size,
        // snapped the way the text element snaps it — so the estimate
        // stands as tall as the row it sizes, display line for display
        // line. (Were an ancestor ever to set a line height of its own,
        // the estimate would drift with it; none stands in the tree.)
        let line_height = window.pixel_snap(font_size * std::f32::consts::GOLDEN_RATIO);
        std::rc::Rc::new(
            self.model
                .rows
                .iter()
                .map(|row| match row {
                    LogRow::StepHeader { .. } | LogRow::GroupHeader { .. } => {
                        gpui_kit::size(avail, px(24.))
                    }
                    LogRow::Line { ix, depth } => {
                        let indent = DEPTH_INDENT * (*depth) as f32;
                        let usable = (avail - px(indent)).max(px(1.));
                        let per_line =
                            (f32::from(usable) / f32::from(char_width)).floor().max(1.) as usize;
                        let wrapped = self.model.parsed.lines[*ix]
                            .chars()
                            .count()
                            .div_ceil(per_line)
                            .max(1);
                        gpui_kit::size(avail, px(f32::from(line_height) * wrapped as f32))
                    }
                })
                .collect::<Vec<_>>(),
        )
    }

    /// The visible rows for the virtual list: the model's rows within
    /// the range, each as the sheet draws it.
    fn rows_in(
        &self,
        range: std::ops::Range<usize>,
        cx: &gpui_kit::App,
    ) -> Vec<gpui_kit::AnyElement> {
        range
            .filter(|row| *row < self.model.rows.len())
            .map(|row| self.row_element(row, self.model.rows[row], cx))
            .collect()
    }
}

// ----------------------------------------------------------------------
// The screen's side: the open and the close
// ----------------------------------------------------------------------

impl ReviewScreen {
    /// Open the check `check_id`'s sheet: the log text of the job behind
    /// the clicked check, sliding in from the right. The routing gates
    /// on the check's own data (D6): only a completed Actions check
    /// carrying a suite stands a sheet; anything else stands none. A
    /// sheet already standing gives its place — the sheet layer keeps a
    /// single top, and the overlay keeps the list unreachable while one
    /// stands, so this is the belt to the overlay's braces.
    pub(super) fn open_check_sheet(
        &self,
        check_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The clicked check: the row was rendered from the standing
        // list — a check the list no longer carries opens no sheet.
        let Some(check) = self
            .checks
            .runs()
            .and_then(|checks| checks.iter().find(|run| run.id == check_id).cloned())
        else {
            return;
        };
        if check_click(&check) != CheckClick::Sheet {
            return;
        }
        close_check_sheet(window, cx);
        // The view stands up once, here — the builder reuses it. A view
        // built inside the builder itself lands outside the sheet's hit
        // tree: the builder runs per paint pass, and each fresh entity
        // draws without a hitbox of its own.
        let view = cx.new(|cx| {
            CheckSheetView::new(
                &check,
                self.weak_self.clone(),
                self.weak.clone(),
                self.repo_root.clone(),
                self.worker.clone(),
                cx,
            )
        });
        // The view's own handle rides in right after construction: the
        // section headers' clicks reach the view through it.
        let view_weak = view.downgrade();
        view.update(cx, |view, _| view.set_self_weak(view_weak));
        window.open_sheet_at(Placement::Right, cx, check_sheet_builder(view));
    }
}

/// Close the standing checks sheet, if one stands — the sheet layer
/// keeps a single top, so this clears whatever stands before the new
/// one opens. A free function: the sheet's standing belongs to the
/// window, not to any one screen's state.
fn close_check_sheet(window: &mut Window, cx: &mut gpui_kit::App) {
    if window.has_active_sheet(cx) {
        window.close_sheet(cx);
    }
}

/// The download's click: the save dialog stands over the home
/// directory, the log's own name suggested. A cancelled dialog stands
/// nothing; the written file carries the raw text; the write's own
/// failure toasts.
fn download_log(
    text: String,
    suggested: &str,
    app: Option<WeakEntity<RediffApp>>,
    cx: &gpui_kit::App,
) {
    let directory = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
    let rx = cx.prompt_for_new_path(&directory, Some(suggested));
    cx.spawn(async move |cx| {
        if let Ok(Ok(Some(path))) = rx.await {
            match std::fs::write(&path, text.as_bytes()) {
                Ok(()) => app::toast(app.as_ref(), app::Toast::Success, "Logs saved", cx),
                Err(err) => {
                    app::toast(
                        app.as_ref(),
                        app::Toast::Error,
                        format!("could not save the logs: {err}"),
                        cx,
                    );
                }
            }
        }
    })
    .detach();
}

/// The window's sheet builder for a checks sheet: the sheet's body is
/// the view entity — the view carries its own header line, the
/// liveness guard and all.
fn check_sheet_builder(
    view: Entity<CheckSheetView>,
) -> impl Fn(Sheet, &mut Window, &mut gpui_kit::App) -> Sheet + 'static {
    Box::new(move |sheet: Sheet, _: &mut Window, _: &mut gpui_kit::App| {
        // The builder rides `Fn`: every paint pass hands the sheet its
        // own handle to the one view, standing it up once.
        sheet
            .size(DefiniteLength::Fraction(SHEET_FRACTION))
            .child(view.clone())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::screens::review::SidebarSection;

    /// A job for the model tests: the fields the sheet reads, the rest
    /// standing default.
    fn job(text: Option<&str>) -> WorkflowJobLog {
        WorkflowJobLog {
            workflow_name: Some("CI".to_owned()),
            name: "build".to_owned(),
            status: "completed".to_owned(),
            conclusion: Some("success".to_owned()),
            started_at: Some("2026-12-24T10:00:00Z".to_owned()),
            completed_at: Some("2026-12-24T10:04:32Z".to_owned()),
            text: text.map(str::to_owned),
            error: None,
            steps: Vec::new(),
        }
    }

    /// One step of a job for the step tests: the name, the state, and
    /// the stamps' window. A skipped step or a post-job phase stands a
    /// zero-length window — its start and end the same second.
    fn step(name: &str, started_at: &str, completed_at: &str) -> WorkflowJobStep {
        WorkflowJobStep {
            name: name.to_owned(),
            status: "completed".to_owned(),
            conclusion: Some("success".to_owned()),
            started_at: Some(started_at.to_owned()),
            completed_at: Some(completed_at.to_owned()),
        }
    }

    /// The log text parses into its own structure: the group commands
    /// standing up collapsible sections, the lines between them nested
    /// — groups within groups — and everything else standing as a plain
    /// line, in the text's own order.
    #[test]
    fn the_log_text_parses_into_its_groups() {
        let parsed = parse_log(
            "top\n::group::Set up\ninner one\n::group::Deep\ninner two\n::endgroup::\ninner three\n::endgroup::\nbottom",
            &[],
        );
        assert_eq!(
            parsed.blocks,
            vec![
                LogBlock::Line { ix: 0 },
                LogBlock::Group {
                    gid: 0,
                    children: vec![
                        LogBlock::Line { ix: 1 },
                        LogBlock::Group {
                            gid: 1,
                            children: vec![LogBlock::Line { ix: 2 }],
                        },
                        LogBlock::Line { ix: 3 },
                    ],
                },
                LogBlock::Line { ix: 4 },
            ]
        );
        assert_eq!(
            parsed.lines,
            vec!["top", "inner one", "inner two", "inner three", "bottom"]
        );
        assert_eq!(
            parsed.groups,
            vec![
                LogGroup {
                    title: "Set up".to_owned()
                },
                LogGroup {
                    title: "Deep".to_owned()
                },
            ]
        );
    }

    /// The defensive edges: an `::endgroup::` with no group open stands
    /// nothing, a group the text never closed stands closed at its end,
    /// the commands' names ride GitHub's own case-insensitive rule, and
    /// the escapes stand stripped before the commands read.
    #[test]
    fn the_parser_defends_its_edges() {
        // An orphan endgroup stands nothing.
        let parsed = parse_log("x\n::endgroup::\ny", &[]);
        assert_eq!(
            parsed.blocks,
            vec![LogBlock::Line { ix: 0 }, LogBlock::Line { ix: 1 }],
            "the orphan endgroup stands nothing"
        );
        // The unclosed group closes at the text's end, its name read
        // case-insensitive.
        let parsed = parse_log("::GROUP::Title\ninner", &[]);
        assert_eq!(
            parsed.blocks,
            vec![LogBlock::Group {
                gid: 0,
                children: vec![LogBlock::Line { ix: 0 }],
            }]
        );
        // The escapes stand stripped before the commands read.
        let parsed = parse_log("\x1b[31m::group::Red\x1b[0m\nline", &[]);
        assert_eq!(
            parsed.groups,
            vec![LogGroup {
                title: "Red".to_owned()
            }],
            "the group command reads through the escapes"
        );
    }

    /// The runner's downloaded shape stands: the log's BOM stripped,
    /// every line's timestamp cut, and the groups riding the runner's
    /// own spelling — `##[group]Title` / `##[endgroup]` — where the
    /// workflows' `::group::` stands. The displayed lines carry the
    /// log's content alone; the stamps stand cut for the display, the
    /// raw text standing whole for the copy and the download.
    #[test]
    fn the_downloaded_log_shape_parses_its_groups() {
        let parsed = parse_log(
            "\u{feff}2026-12-22T09:38:52.2211392Z ##[group]Run actions/checkout@v4\n\
             2026-12-22T09:38:52.2220000Z with:\n\
             2026-12-22T09:38:52.2230000Z   repository: owner/repo\n\
             2026-12-22T09:38:52.2240000Z ##[endgroup]\n\
             2026-12-22T09:38:53.0000000Z plain line",
            &[],
        );
        assert_eq!(
            parsed.groups,
            vec![LogGroup {
                title: "Run actions/checkout@v4".to_owned()
            }],
            "the runner's spelling stands the group"
        );
        assert_eq!(
            parsed.lines,
            vec!["with:", "  repository: owner/repo", "plain line",],
            "the stamps stand cut, the content stands"
        );
        assert_eq!(
            parsed.blocks,
            vec![
                LogBlock::Group {
                    gid: 0,
                    children: vec![LogBlock::Line { ix: 0 }, LogBlock::Line { ix: 1 }],
                },
                LogBlock::Line { ix: 2 },
            ],
            "the group's lines nest beneath it, the plain line stands after"
        );
        // Both spellings ride one log: the runner's and the workflows'.
        let parsed = parse_log(
            "2026-12-22T09:38:52.0000000Z ##[group]Runner's\n\
             2026-12-22T09:38:52.1000000Z ::group::Workflows'\n\
             2026-12-22T09:38:52.2000000Z inner\n\
             2026-12-22T09:38:52.3000000Z ##[endgroup]\n\
             2026-12-22T09:38:52.4000000Z ##[endgroup]",
            &[],
        );
        assert_eq!(
            parsed.groups,
            vec![
                LogGroup {
                    title: "Runner's".to_owned()
                },
                LogGroup {
                    title: "Workflows'".to_owned()
                },
            ],
            "both spellings stand groups, nested"
        );
        assert_eq!(parsed.lines, vec!["inner"]);
    }

    /// The text's own paragraph breaks stand as the sheet's: the
    /// runner's blank lines — stamps carrying nothing but themselves —
    /// stand as empty lines of their own, in the text's own order, so
    /// the failure summary's spacing reads as the log wrote it. With no
    /// steps standing over the text, every line rides flat where the
    /// text stands it.
    #[test]
    fn the_text_stands_as_itself() {
        let parsed = parse_log(
            "2026-12-24T05:56:41.0750528Z test one ... ok\n\
             2026-12-24T05:56:41.0751004Z \n\
             2026-12-24T05:56:41.0751130Z failures:\n\
             2026-12-24T05:56:41.0751290Z \n\
             2026-12-24T05:56:41.0751625Z ---- the_failing_test stdout ----",
            &[],
        );
        assert_eq!(
            parsed.lines,
            vec![
                "test one ... ok",
                "",
                "failures:",
                "",
                "---- the_failing_test stdout ----"
            ],
            "the blank lines stand empty, the text's order whole"
        );
        assert_eq!(
            parsed.blocks,
            vec![
                LogBlock::Line { ix: 0 },
                LogBlock::Line { ix: 1 },
                LogBlock::Line { ix: 2 },
                LogBlock::Line { ix: 3 },
                LogBlock::Line { ix: 4 },
            ],
            "every line stands flat, in the text's own order"
        );
    }

    /// The runner's own command forms play their parts: the
    /// start/end-action markers stand sections under the action's
    /// `display=` name — the action's output nesting beneath, groups
    /// within — and the `[command]` echoes drop: the command's output
    /// stands in its place, the sections around it naming the phase.
    /// The annotation markers — `##[error]` and its kin — stand the
    /// message, their severity syntax dropped.
    #[test]
    fn the_runner_command_forms_play_their_parts() {
        let parsed = parse_log(
            "##[start-action display=rustc --version;id=a.run_1]\n\
             [command]/usr/bin/rustc --version\n\
             rustc 1.90.0\n\
             ##[group]Inner\n\
             deeper\n\
             ##[endgroup]\n\
             ##[end-action id=a.run_1;outcome=success]\n\
             after\n\
             ##[error]Process completed with exit code 101.",
            &[],
        );
        assert_eq!(
            parsed.groups,
            vec![
                LogGroup {
                    title: "rustc --version".to_owned()
                },
                LogGroup {
                    title: "Inner".to_owned()
                },
            ],
            "the action stands a section under its display name, the group nests within"
        );
        assert_eq!(
            parsed.lines,
            vec![
                "rustc 1.90.0",
                "deeper",
                "after",
                "Process completed with exit code 101."
            ],
            "the command echo drops, the annotation stands its message"
        );
        assert_eq!(
            parsed.blocks,
            vec![
                LogBlock::Group {
                    gid: 0,
                    children: vec![
                        LogBlock::Line { ix: 0 },
                        LogBlock::Group {
                            gid: 1,
                            children: vec![LogBlock::Line { ix: 1 }],
                        },
                    ],
                },
                LogBlock::Line { ix: 2 },
                LogBlock::Line { ix: 3 },
            ],
            "the action's output nests beneath its section, the rest stands after"
        );
        // The action standing no `display=` stands its `id=`; one
        // standing neither stands a bare "Action"; an end-action with
        // no action open stands nothing.
        let parsed = parse_log("##[start-action id=a.b]\nx\n##[end-action id=a.b]\ny", &[]);
        assert_eq!(parsed.groups[0].title, "a.b", "the id stands the title");
        let parsed = parse_log("##[start-action]\nx", &[]);
        assert_eq!(
            parsed.groups[0].title, "Action",
            "neither stands a bare title"
        );
        let parsed = parse_log("x\n##[end-action id=orphan]\ny", &[]);
        assert_eq!(
            parsed.blocks,
            vec![LogBlock::Line { ix: 0 }, LogBlock::Line { ix: 1 }],
            "the orphan end-action stands nothing"
        );
    }

    /// The job's steps stand as the outermost sections: every line
    /// rides the last step whose length-carrying window starts at or
    /// behind its stamp, the groups nesting within their steps. A
    /// zero-length step — a skipped one, a post-job phase — claims no
    /// lines: its header stands alone.
    #[test]
    fn the_steps_stand_their_sections_over_the_log() {
        let steps = vec![
            step("Set up job", "2026-12-22T09:38:52Z", "2026-12-22T09:38:54Z"),
            step("Run tests", "2026-12-22T09:38:54Z", "2026-12-22T09:39:10Z"),
            // The skipped step: a zero-length window claims no lines.
            step("Show logs", "2026-12-22T09:39:10Z", "2026-12-22T09:39:10Z"),
        ];
        let parsed = parse_log(
            "2026-12-22T09:38:52.2211392Z ##[group]GITHUB_TOKEN Permissions\n\
             2026-12-22T09:38:53.0000000Z Checks: write\n\
             2026-12-22T09:38:53.5000000Z ##[endgroup]\n\
             2026-12-22T09:38:55.0000000Z running pytest",
            &steps,
        );
        assert_eq!(
            parsed.blocks,
            vec![
                LogBlock::Step {
                    sid: 0,
                    children: vec![LogBlock::Group {
                        gid: 0,
                        children: vec![LogBlock::Line { ix: 0 }],
                    }],
                },
                LogBlock::Step {
                    sid: 1,
                    children: vec![LogBlock::Line { ix: 1 }],
                },
                LogBlock::Step {
                    sid: 2,
                    children: vec![],
                },
            ],
            "the lines ride their steps, the zero-length step stands its header alone"
        );
        assert_eq!(parsed.steps.len(), 3, "the steps stand in reading order");
    }

    /// A step owns the lines of its ending second: the runner flushes a
    /// failing command's tail — the failure summary, the exit's
    /// complaint — after the API's whole-second stamp already moved on,
    /// and those lines stand under the step whose output they are, not
    /// under the zero-length post-job steps starting in the same second.
    /// This stands the failing job's own shape: the Test step ending at
    /// a second, the post-job steps standing zero-length windows at that
    /// same second, the failure lines stamped past the window's last
    /// whole second.
    #[test]
    fn the_step_owns_its_ending_seconds_tail() {
        let mut test_step = step("Test", "2026-12-22T09:38:54Z", "2026-12-22T09:39:10Z");
        test_step.conclusion = Some("failure".to_owned());
        let steps = vec![
            test_step,
            step(
                "Coverage report",
                "2026-12-22T09:39:10Z",
                "2026-12-22T09:39:10Z",
            ),
            step(
                "Complete job",
                "2026-12-22T09:39:10Z",
                "2026-12-22T09:39:10Z",
            ),
        ];
        let parsed = parse_log(
            "2026-12-22T09:39:09.9900000Z test one ... ok\n\
             2026-12-22T09:39:10.0750000Z failures:\n\
             2026-12-22T09:39:10.1090000Z error: test failed",
            &steps,
        );
        assert_eq!(
            parsed.blocks,
            vec![
                LogBlock::Step {
                    sid: 0,
                    children: vec![
                        LogBlock::Line { ix: 0 },
                        LogBlock::Line { ix: 1 },
                        LogBlock::Line { ix: 2 },
                    ],
                },
                LogBlock::Step {
                    sid: 1,
                    children: vec![],
                },
                LogBlock::Step {
                    sid: 2,
                    children: vec![],
                },
            ],
            "the failure summary rides the step it came from, not the zero-length steps \
             starting in its ending second"
        );
    }

    /// The lines ahead of the first length-carrying step's start stand
    /// rootless; an unstamped line — the runner's chunk boundary
    /// splitting a line in two — rides the step the last stamped line
    /// rode.
    #[test]
    fn the_root_and_unstamped_lines_ride_the_last_step() {
        let steps = vec![step(
            "Run tests",
            "2026-12-22T09:38:54Z",
            "2026-12-22T09:39:10Z",
        )];
        let parsed = parse_log(
            "leading un stamped line\n\
             2026-12-22T09:38:55.0000000Z inside\n\
             continuation un stamped",
            &steps,
        );
        assert_eq!(
            parsed.blocks,
            vec![
                LogBlock::Line { ix: 0 },
                LogBlock::Step {
                    sid: 0,
                    children: vec![LogBlock::Line { ix: 1 }, LogBlock::Line { ix: 2 }],
                },
            ],
            "the leading line stands rootless, the continuation rides its step"
        );
    }

    /// The timestamp cut stands only the runner's stamp: the date's
    /// shape, the optional fraction, the zone, and the whitespace
    /// after it. A line standing no stamp stands whole; a line standing
    /// nothing but the stamp — the log's blank lines — stands empty.
    #[test]
    fn the_timestamp_cut_stands_only_the_stamps() {
        assert_eq!(
            strip_timestamp("2026-12-22T09:38:52.2211392Z ##[group]Set up"),
            "##[group]Set up",
            "the fraction and the zone stand cut"
        );
        assert_eq!(
            strip_timestamp("2026-12-22T09:38:52Z hello"),
            "hello",
            "a stamp without a fraction stands cut"
        );
        assert_eq!(
            strip_timestamp("2026-12-22T09:38:52.1234567Z\ttabbed"),
            "tabbed",
            "the tab after the stamp stands cut too"
        );
        assert_eq!(
            strip_timestamp("2026-12-22T09:38:52.2211392Zno-whitespace"),
            "no-whitespace",
            "a stamp riding no whitespace still stands cut, the content whole"
        );
        assert_eq!(
            strip_timestamp("2026-12-24T05:56:41.0751004Z"),
            "",
            "a line standing nothing but the stamp stands empty"
        );
        assert_eq!(
            strip_timestamp("plain line"),
            "plain line",
            "a line standing no stamp stands whole"
        );
        assert_eq!(
            strip_timestamp("2026-12-22T09:38:52"),
            "2026-12-22T09:38:52",
            "a stamp without its zone stands whole"
        );
    }

    /// The flattened model stands every group collapsed by default:
    /// the header alone over the plain lines, the group's lines
    /// opening under the reviewer's own click — nested groups riding
    /// their own stands. A job without log text stands an empty model:
    /// the view's note body covers it.
    #[test]
    fn the_flattened_model_stands_groups_collapsed_by_default() {
        let mut model = LogModel::new();
        model.stand_up(&job(Some("::group::Set up\none\ntwo\n::endgroup::\nafter")));
        // The group stands collapsed: its header alone, the plain line
        // after it.
        assert_eq!(
            model.rows,
            vec![
                LogRow::GroupHeader { gid: 0, depth: 0 },
                LogRow::Line { ix: 2, depth: 0 },
            ]
        );
        // Expanding the group stands its lines whole.
        model.flip_group(0);
        assert_eq!(
            model.rows,
            vec![
                LogRow::GroupHeader { gid: 0, depth: 0 },
                LogRow::Line { ix: 0, depth: 1 },
                LogRow::Line { ix: 1, depth: 1 },
                LogRow::Line { ix: 2, depth: 0 },
            ]
        );
        // Collapsing it again drops its lines whole.
        model.flip_group(0);
        assert_eq!(model.rows.len(), 2);
        // A nested group opens under its own click: the outer group's
        // stand carries the inner header, the inner group's own stand
        // carries its lines.
        let mut model = LogModel::new();
        model.stand_up(&job(Some(
            "::group::Outer\n::group::Inner\none\n::endgroup::\n::endgroup::",
        )));
        assert_eq!(
            model.rows,
            vec![LogRow::GroupHeader { gid: 0, depth: 0 }],
            "the outer group stands collapsed: its header alone"
        );
        model.flip_group(0);
        assert_eq!(
            model.rows,
            vec![
                LogRow::GroupHeader { gid: 0, depth: 0 },
                LogRow::GroupHeader { gid: 1, depth: 1 },
            ],
            "the outer group's stand carries the inner header, the inner group stays collapsed"
        );
        model.flip_group(1);
        assert_eq!(
            model.rows,
            vec![
                LogRow::GroupHeader { gid: 0, depth: 0 },
                LogRow::GroupHeader { gid: 1, depth: 1 },
                LogRow::Line { ix: 0, depth: 2 },
            ],
            "the inner group's own stand carries its lines"
        );
        // A job without log text stands an empty model.
        let mut model = LogModel::new();
        model.stand_up(&job(None));
        assert!(model.rows.is_empty(), "no text stands no rows");
    }

    /// The flattened model stands the job's steps collapsed by default —
    /// the outermost sections, their headers alone until the reviewer's
    /// own click opens them — the lines riding their steps beneath once
    /// opened.
    #[test]
    fn the_flattened_model_stands_steps_collapsed_by_default() {
        let mut logs = job(Some(
            "2026-12-22T09:38:53.0000000Z one\n\
             2026-12-22T09:38:55.0000000Z two",
        ));
        logs.steps = vec![
            step("Set up job", "2026-12-22T09:38:52Z", "2026-12-22T09:38:54Z"),
            step("Run tests", "2026-12-22T09:38:54Z", "2026-12-22T09:39:10Z"),
        ];
        let mut model = LogModel::new();
        model.stand_up(&logs);
        // Every step stands collapsed: the two headers alone.
        assert_eq!(
            model.rows,
            vec![
                LogRow::StepHeader { sid: 0, depth: 0 },
                LogRow::StepHeader { sid: 1, depth: 0 },
            ]
        );
        // Expanding the first step stands its line beneath.
        model.flip_step(0);
        assert_eq!(
            model.rows,
            vec![
                LogRow::StepHeader { sid: 0, depth: 0 },
                LogRow::Line { ix: 0, depth: 1 },
                LogRow::StepHeader { sid: 1, depth: 0 },
            ]
        );
    }

    // ------------------------------------------------------------------
    // The sheet's standing: the window-root fixture and the render tests
    // ------------------------------------------------------------------

    use std::{cell::RefCell, rc::Rc};

    use gpui_kit::{Modifiers, MouseButton, base::Root, component::WindowExt};

    use crate::worker::ReviewTarget;

    /// Park the executor and draw the window a few times: layout
    /// settles over frames, and the sheet only stands once the layer
    /// has drawn it.
    fn settle(cx: &mut gpui_kit::VisualTestContext) {
        for _ in 0..3 {
            cx.run_until_parked();
            cx.update(|window, cx| {
                _ = window.draw(cx);
            });
        }
    }

    /// Whether the window carries an open sheet.
    fn sheet_open(cx: &mut gpui_kit::VisualTestContext) -> bool {
        cx.update(WindowExt::has_active_sheet)
    }

    /// A check run for the render fixture: the fields the row and the
    /// sheet read, the stamps standing so the row carries its duration.
    fn check(
        id: u64,
        name: &str,
        status: &str,
        conclusion: Option<&str>,
        app_slug: Option<&str>,
        check_suite_id: Option<u64>,
    ) -> rediff_core::github::CheckRun {
        rediff_core::github::CheckRun {
            id,
            name: name.to_owned(),
            status: status.to_owned(),
            conclusion: conclusion.map(str::to_owned),
            html_url: Some(format!("https://github.com/o/r/check/{id}")),
            app_slug: app_slug.map(str::to_owned),
            check_suite_id,
            started_at: Some("2026-12-24T10:00:00Z".to_owned()),
            completed_at: Some("2026-12-24T10:04:32Z".to_owned()),
        }
    }

    /// A pull-request review screen on a window root that carries
    /// sheets: the Checks section open, seeded by the caller's stand —
    /// the checks, the fetch's footing, whatever the test reads. The
    /// repo root stands at a path no repository carries: any fetch
    /// fails on it deterministically, never reaching the network.
    fn checks_over(
        cx: &mut gpui_kit::TestAppContext,
        seed: impl FnOnce(&mut ReviewScreen),
    ) -> (Entity<ReviewScreen>, &mut gpui_kit::VisualTestContext) {
        cx.update(gpui_kit::init);
        // Reduced motion: the sheet's entrance animation settles on its
        // first frame — the review sheet's tests ride the same switch.
        cx.update(|cx| cx.set_reduce_motion(true));
        let worker = crate::worker::spawn();
        let stack = cx.new(|_| gpui_kit::base::NavStackState::new());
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
                        std::path::PathBuf::from("/nonexistent-rediff-checks-test"),
                        ReviewTarget::PullRequest {
                            number: 12,
                            title: "Add a thing".to_owned(),
                            base: "main".to_owned(),
                        },
                        gpui_kit::component::diff::DiffMode::Unified,
                        crate::comments::Reviewer::default(),
                        cx,
                    )
                });
                let weak = screen.downgrade();
                screen.update(cx, |screen, _| screen.set_weak_self(weak));
                *slot.borrow_mut() = Some(screen.clone());
                Root::new(screen, window, cx)
            }
        });
        let screen = slot.borrow().clone().expect("the screen was built");
        screen.update(cx, |screen, cx| {
            screen.session.finish_dispatch();
            screen.sidebar.toggle_section(SidebarSection::Checks);
            seed(screen);
            cx.notify();
        });
        settle(cx);
        (screen, cx)
    }

    /// A window root over a checks sheet view stood up over the given
    /// logs — the sheet's body without the sheet layer around it. The
    /// screen rides along alive: the view's liveness guard upgrades the
    /// screen's handle, and a screen that stands dead would stand the
    /// sheet dead with it.
    fn sheet_host(
        cx: &mut gpui_kit::TestAppContext,
        logs: WorkflowJobLog,
    ) -> &mut gpui_kit::VisualTestContext {
        cx.update(gpui_kit::init);
        let worker = crate::worker::spawn();
        let stack = cx.new(|_| gpui_kit::base::NavStackState::new());
        let check = check(
            1,
            "build",
            "completed",
            Some("success"),
            Some("github-actions"),
            Some(42),
        );
        // The root's own focus handle rides out: the fixture stands the
        // window focused as production's does once the reviewer's own
        // stroke lands — the copy action's dispatch path rides the focus.
        let focus_slot: Rc<RefCell<Option<gpui_kit::FocusHandle>>> = Rc::new(RefCell::new(None));
        let focus_ride = focus_slot.clone();
        let (_, cx) = cx.add_window_view(move |window, cx| {
            let screen = cx.new(|cx| {
                ReviewScreen::new(
                    None,
                    stack.clone(),
                    window.window_handle(),
                    worker.clone(),
                    None,
                    std::path::PathBuf::from("/nonexistent-rediff-checks-test"),
                    ReviewTarget::PullRequest {
                        number: 12,
                        title: "Add a thing".to_owned(),
                        base: "main".to_owned(),
                    },
                    gpui_kit::component::diff::DiffMode::Unified,
                    crate::comments::Reviewer::default(),
                    cx,
                )
            });
            let weak = screen.downgrade();
            screen.update(cx, |screen, _| screen.set_weak_self(weak.clone()));
            let view = cx.new(|_| CheckSheetView::seeded(&check, logs, Some(weak)));
            // The view's own handle rides in as production sets it: the
            // virtual list's rows and the headers' clicks ride it.
            let view_weak = view.downgrade();
            view.update(cx, |view, _| view.set_self_weak(view_weak));
            let focus = cx.focus_handle();
            *focus_ride.borrow_mut() = Some(focus.clone());
            SheetHost {
                _screen: screen,
                view,
                focus,
            }
        });
        settle(cx);
        // Stand the window focused on the root: the copy action's
        // dispatch path runs from the focused node up, and the root's
        // handler stands there.
        let focus = focus_slot
            .borrow()
            .clone()
            .expect("the root's focus handle");
        cx.update(|window, cx| focus.focus(window, cx));
        settle(cx);
        cx
    }

    /// A window root over a checks sheet view — the sheet's body
    /// without the sheet layer around it.
    struct SheetHost {
        _screen: Entity<ReviewScreen>,
        view: Entity<CheckSheetView>,
        focus: gpui_kit::FocusHandle,
    }

    impl Render for SheetHost {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            // The window's text-selection layer rides as the root's
            // first child, as the app mounts it: the log's lines take a
            // selection — and the root's copy action carries it with
            // Ctrl+C, as production wires it at the window root. The
            // root stands focusable, as the app's root does: the copy
            // action's dispatch path rides the focus.
            v_flex()
                .size_full()
                .track_focus(&self.focus)
                .on_action(app::copy_text_selection)
                .child(gpui_kit::base::TextSelectionLayer)
                .child(self.view.clone())
        }
    }

    /// The sheet draws the landed log as its body: the header over the
    /// job's groups and lines — the groups standing collapsed by
    /// default, their lines opening under the reviewer's own click —
    /// the view's whole render riding the landing's stand, the fetch's
    /// footing skipped for the determinism of the seed.
    #[gpui_kit::test]
    fn the_sheet_draws_the_landed_logs(cx: &mut gpui_kit::TestAppContext) {
        let cx = sheet_host(
            cx,
            job(Some("::group::Set up\none\ntwo\n::endgroup::\nafter")),
        );
        assert!(
            cx.debug_bounds("check-sheet-header").is_some(),
            "the sheet's header stands over the clicked check"
        );
        assert!(
            cx.debug_bounds("check-sheet-group-0").is_some(),
            "the group's section header stands"
        );
        assert!(
            cx.debug_bounds("check-sheet-line-1").is_some(),
            "the plain line stands after the group"
        );
        assert!(
            cx.debug_bounds("check-sheet-line-2").is_none(),
            "the group's lines stand collapsed until the click opens them"
        );
        assert!(
            cx.debug_bounds("check-sheet-copy").is_some(),
            "the log's copy button stands over the landed text"
        );
        assert!(
            cx.debug_bounds("check-sheet-download").is_some(),
            "the log's download button stands over the landed text"
        );
    }

    /// The sheet draws the log's text as it stands: the stamped lines
    /// stand cut, the blank lines stand as rows of their own, the text's
    /// order whole. This job stands no steps, so the lines ride flat in
    /// the text's own order.
    #[gpui_kit::test]
    fn the_sheet_draws_the_text_as_it_stands(cx: &mut gpui_kit::TestAppContext) {
        let cx = sheet_host(
            cx,
            job(Some(
                "2026-12-24T05:56:41.0750528Z test one ... ok\n\
                 2026-12-24T05:56:41.0751004Z \n\
                 2026-12-24T05:56:41.0751130Z failures:",
            )),
        );
        assert!(
            cx.debug_bounds("check-sheet-line-0").is_some(),
            "the first line stands"
        );
        assert!(
            cx.debug_bounds("check-sheet-line-1").is_some(),
            "the blank line stands as a row of its own"
        );
        assert!(
            cx.debug_bounds("check-sheet-line-2").is_some(),
            "the failure summary stands, in the text's own order"
        );
    }

    /// The sheet draws the job's steps as its log's outermost sections:
    /// the step headers stand collapsed by default — each carrying the
    /// step's status icon and name — the lines riding their steps
    /// beneath opening under the reviewer's own click.
    #[gpui_kit::test]
    fn the_sheet_draws_the_steps_over_the_log(cx: &mut gpui_kit::TestAppContext) {
        let mut logs = job(Some(
            "2026-12-24T05:51:23.0000000Z one\n\
             2026-12-24T05:56:40.0000000Z two",
        ));
        logs.steps = vec![
            step("Set up job", "2026-12-24T05:51:22Z", "2026-12-24T05:51:24Z"),
            step("Test", "2026-12-24T05:52:44Z", "2026-12-24T05:56:41Z"),
        ];
        let cx = sheet_host(cx, logs);
        assert!(
            cx.debug_bounds("check-sheet-step-0").is_some(),
            "the first step's header stands"
        );
        assert!(
            cx.debug_bounds("check-sheet-step-1").is_some(),
            "the second step's header stands"
        );
        assert!(
            cx.debug_bounds("check-sheet-line-0").is_none(),
            "the steps' lines stand collapsed until the click opens them"
        );
    }

    /// Drag across the log's rows: the press anchors at the first row's
    /// text start, the range extends past the second row's text end —
    /// the caret stands at the run's far edge, so both lines select
    /// whole. The press takes each run's start, not the row's middle:
    /// the row's own width runs past a short line's text.
    fn drag_across_rows(
        cx: &mut gpui_kit::VisualTestContext,
        from: &'static str,
        to: &'static str,
    ) {
        let first = cx.debug_bounds(from).expect("the line stands");
        let second = cx.debug_bounds(to).expect("the line stands");
        let start = gpui_kit::point(first.origin.x + px(1.), first.center().y);
        let end = gpui_kit::point(second.origin.x + px(200.), second.center().y);
        cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_move(end, MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::default());
        settle(cx);
    }

    /// Dragging across the log's lines selects them as one text: the
    /// lines stand as selectable runs over the window's selection
    /// layer, each ordered by its row — the drag anchors on the press
    /// and extends across the runs beneath, however many they be.
    #[gpui_kit::test]
    fn the_logs_selection_drags_across_the_lines(cx: &mut gpui_kit::TestAppContext) {
        let cx = sheet_host(cx, job(Some("alpha\nbeta\ngamma")));
        drag_across_rows(cx, "check-sheet-line-0", "check-sheet-line-1");
        let selected = cx.update(gpui_kit::base::TextSelection::selected_text);
        assert_eq!(
            selected, "alpha\nbeta",
            "the drag selects the lines whole, joined in document order"
        );
    }

    /// Ctrl+C carries the log's selection to the clipboard: the root's
    /// copy action — wired over the fixture's root as production wires
    /// it at the window root — reads the window's selection and writes
    /// it whole.
    #[gpui_kit::test]
    fn ctrl_c_carries_the_logs_selection(cx: &mut gpui_kit::TestAppContext) {
        let cx = sheet_host(cx, job(Some("alpha\nbeta\ngamma")));
        // The binding main.rs stands in production.
        cx.update(|_window, cx| {
            cx.bind_keys([gpui_kit::KeyBinding::new(
                "ctrl-c",
                gpui_kit::base::input::Copy,
                None,
            )]);
        });
        drag_across_rows(cx, "check-sheet-line-0", "check-sheet-line-1");
        cx.simulate_keystrokes("ctrl-c");
        settle(cx);
        let copied = cx.read_from_clipboard().and_then(|item| item.text());
        assert_eq!(
            copied.as_deref(),
            Some("alpha\nbeta"),
            "the copy carries the selection to the clipboard"
        );
    }

    /// The sheet stands the note where no log stands: a job GitHub
    /// would not serve stands the complaint in the sheet's place — the
    /// list never stands over no text, and the log's copy and download
    /// stand over no text either.
    #[gpui_kit::test]
    fn the_sheet_stands_the_note_where_no_log_stands(cx: &mut gpui_kit::TestAppContext) {
        let mut logs = job(None);
        logs.error = Some("GitHub would not serve the logs".to_owned());
        let cx = sheet_host(cx, logs);
        assert!(
            cx.debug_bounds("check-sheet-note").is_some(),
            "the note stands in the sheet's place"
        );
        assert!(
            cx.debug_bounds("check-sheet-log").is_none(),
            "the log stands over no text"
        );
        assert!(
            cx.debug_bounds("check-sheet-copy").is_none(),
            "no text stands, nothing to copy"
        );
        assert!(
            cx.debug_bounds("check-sheet-download").is_none(),
            "no text stands, nothing to download"
        );
    }

    /// The sidebar's Checks section lists the head's check runs: the
    /// section's header stands with its per-state mini-badges, and each
    /// check renders as a row over its status icon and name.
    #[gpui_kit::test]
    fn the_checks_section_lists_the_head_runs(cx: &mut gpui_kit::TestAppContext) {
        let (_screen, cx) = checks_over(cx, |screen| {
            screen.checks.stand_cached(vec![
                check(
                    1,
                    "build",
                    "completed",
                    Some("success"),
                    Some("github-actions"),
                    Some(42),
                ),
                check(
                    2,
                    "codecov/patch",
                    "in_progress",
                    None,
                    Some("codecov"),
                    None,
                ),
            ]);
        });
        assert!(
            cx.debug_bounds("sidebar-checks-toggle").is_some(),
            "the section's header stands"
        );
        assert!(
            cx.debug_bounds("checks-badge-Success").is_some(),
            "the settled state's mini-badge stands"
        );
        assert!(
            cx.debug_bounds("checks-badge-InProgress").is_some(),
            "the running state's mini-badge stands"
        );
        assert!(
            cx.debug_bounds("check-sidebar-row-1").is_some(),
            "the completed Actions check stands as a row"
        );
        assert!(
            cx.debug_bounds("check-sidebar-row-2").is_some(),
            "the running third-party check stands as a row"
        );
    }

    /// The section stands its own wait before an answer stands up: the
    /// loading row's spinner over its words — the section reads as a
    /// section fetching, never as an empty one.
    #[gpui_kit::test]
    fn the_checks_section_stands_its_wait_while_fetching(cx: &mut gpui_kit::TestAppContext) {
        let (_screen, cx) = checks_over(cx, |screen| {
            screen.checks.begin_fetch();
        });
        assert!(
            cx.debug_bounds("sidebar-checks-toggle").is_some(),
            "the section's header stands"
        );
        assert!(
            cx.debug_bounds("checks-loading-row").is_some(),
            "the loading row stands while the fetch rides"
        );
        assert!(
            cx.debug_bounds("check-sidebar-row-1").is_none(),
            "no check's row stands over no answer"
        );
    }

    /// The completed Actions row's click opens the log sheet: the sheet
    /// stands on the window, its header carrying the clicked check. The
    /// fetch rides the real worker against the fixture's
    /// repository-less root — whatever it lands, the sheet stands; the
    /// header is the same across the landing.
    #[gpui_kit::test]
    fn the_completed_actions_row_opens_its_sheet(cx: &mut gpui_kit::TestAppContext) {
        let (_screen, cx) = checks_over(cx, |screen| {
            screen.checks.stand_cached(vec![
                check(
                    1,
                    "build",
                    "completed",
                    Some("success"),
                    Some("github-actions"),
                    Some(42),
                ),
                check(
                    2,
                    "codecov/patch",
                    "in_progress",
                    None,
                    Some("codecov"),
                    None,
                ),
            ]);
        });
        // The fetch rides the real worker: its answer wakes the awaiting
        // task from the worker's own thread, and the test scheduler records
        // such a wake as non-determinism unless parking stands allowed. The
        // sheet stands on the click either way — the assertion reads no
        // state the landing reverts.
        cx.cx.dispatcher.allow_parking();
        let row = cx
            .debug_bounds("check-sidebar-row-1")
            .expect("the check's row stands in the sidebar");
        cx.simulate_click(row.center(), Modifiers::default());
        settle(cx);
        assert!(sheet_open(cx), "the row's click opened the sheet");
    }

    /// The wheel scrolls the log: the lines ride the scroll upward, and
    /// the ones scrolled past stand out of the rendered range — the
    /// offset keeps across the frames on the view's own handle, standing
    /// the list's builder from resetting it every render.
    #[gpui_kit::test]
    fn the_log_scrolls_under_the_wheel(cx: &mut gpui_kit::TestAppContext) {
        let text: String = (0..300)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let cx = sheet_host(cx, job(Some(&text)));
        let first = cx
            .debug_bounds("check-sheet-line-0")
            .expect("the first line stands");
        // The wheel up over the log: three hundred pixels of content.
        cx.simulate_event(gpui_kit::ScrollEvent {
            position: gpui_kit::point(first.center().x, first.center().y),
            delta: gpui_kit::ScrollDelta::Pixels(gpui_kit::point(px(0.), px(-300.))),
            modifiers: Modifiers::default(),
            touch_phase: gpui_kit::TouchPhase::Moved,
            source: gpui_kit::ScrollSource::Pointer,
        });
        settle(cx);
        assert!(
            cx.debug_bounds("check-sheet-line-0").is_none(),
            "the scrolled-past lines stand out of the rendered range"
        );
        let later = cx
            .debug_bounds("check-sheet-line-15")
            .expect("a line stands in the viewport");
        assert!(
            later.origin.y < first.origin.y,
            "the lines rode the scroll upward: {} after, {} before",
            later.origin.y,
            first.origin.y
        );
    }
}
