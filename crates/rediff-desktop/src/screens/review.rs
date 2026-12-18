//! The Review screen's entity (§5.2, §6.4): one review session — the
//! review target, its split iteration, the selection, the two sidebars,
//! and the retained diff state. The screen owns the whole session:
//! dispatch, outcome, chunk switching, list rebuilding, the repo watcher
//! that tells the reviewer when the split went stale (§ watcher), and
//! the re-split that answers it. The Project screen creates it and
//! pushes it; the page pops itself on its back button and picks the diff
//! mode up from Settings while covered.

use std::{collections::HashSet, fmt::Write as _, path::PathBuf, time::Duration};

use futures::StreamExt as _;
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Context, Entity, Focusable as _, Subscription, WeakEntity,
    Window,
    base::{NavMotion, NavStackState},
    component::{
        IndexPath,
        diff::{DiffFile, DiffMode, DiffSide, DiffState},
        input::{InputState, TextareaState},
        list::{ListEvent, ListState},
    },
};
use rediff_core::{DiffChunk, Iteration, RediffConfig, SplitEvent};

// The page's own action (§6.4): the composer's save key. The binding is
// registered with the page and handled on the composer itself — local to
// the comment, not at the app's root.
mod actions {
    #![allow(clippy::derive_partial_eq_without_eq)]
    gpui_kit::actions!(review, [SaveComment]);
}
pub use actions::SaveComment;

use crate::{
    app::RediffApp,
    chunk_display, comments, entity,
    screens::project::ProjectScreen,
    settings::{DiffModePref, TestsFilter},
    views::review_view::{ChunkListDelegate, FileListDelegate, FileRow},
    worker::{self, ChunkDisplay, Outcome, ReviewDescription, ReviewTarget, WorkerHandle},
};

/// The viewer's context setting while a chunk's diff shows (§6.4):
/// unchanged lines beyond it fold behind the disclosure buttons, which
/// step twenty lines at a time through the display patch's whole-file
/// context. The reveal clears folding; installing a chunk restores this.
const DIFF_CONTEXT_LINES: usize = 3;

/// How long the copy control's "Copied" bubble stays up (§6.4): two
/// seconds — long enough to read, short enough to clear itself.
const COPIED_FEEDBACK: Duration = Duration::from_secs(2);

/// A reviewer's comment on one diff range (§6.4): the file path, the
/// side, the one-based source lines it covers (inclusive — a single
/// line is a range of one), and the text. The card and the composer
/// ride the range's last line — [`DiffAnnotation::line`] takes one
/// position, so the range's end anchors it — and the copy control
/// lists every range. The store spans every chunk of the split: a
/// comment shows in whichever chunk's view carries its lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffComment {
    pub path: String,
    pub side: DiffSide,
    pub start: usize,
    pub end: usize,
    pub text: String,
}

/// The inline composer's draft (§6.4): the range being commented and
/// the box that collects the text. The composer rides the annotation
/// beneath the range's last line — a comment is written where it sits,
/// never in a popup.
pub struct DraftComment {
    pub path: String,
    pub side: DiffSide,
    pub start: usize,
    pub end: usize,
    pub input: Entity<TextareaState>,
}

/// A side's name as the clipboard and annotation ids spell it.
pub const fn side_name(side: DiffSide) -> &'static str {
    match side {
        DiffSide::Original => "original",
        DiffSide::Modified => "modified",
    }
}

/// Every comment as clipboard text with its position (§6.4): the path,
/// line and side on one line, the comment's lines under it, a blank
/// line between comments.
fn comments_clipboard(comments: &[DiffComment]) -> String {
    let mut out = String::new();
    for comment in comments {
        let position = if comment.start == comment.end {
            format!(
                "{}:{} ({})",
                comment.path,
                comment.start,
                side_name(comment.side)
            )
        } else {
            format!(
                "{}:{}-{} ({})",
                comment.path,
                comment.start,
                comment.end,
                side_name(comment.side)
            )
        };
        let _ = writeln!(out, "{position}");
        for line in comment.text.lines() {
            let _ = writeln!(out, "{line}");
        }
        out.push('\n');
    }
    out
}

/// The Review screen's state. Four independent flags each carry a single
/// bit of page state (`loading`, `outdated`, and the two pane-collapse
/// toggles); they are not a bundled mode, so they stay as they are.
#[expect(clippy::struct_excessive_bools)]
pub struct ReviewScreen {
    /// Toasts reach the root through it.
    pub(crate) weak: Option<WeakEntity<RediffApp>>,
    /// The navigation stack, shared with the root — the back button pops
    /// it directly.
    stack: Entity<NavStackState>,
    /// Set by the root right after construction; the sidebar delegates'
    /// row clicks come back through it.
    pub(crate) weak_self: Option<WeakEntity<Self>>,
    window_handle: AnyWindowHandle,
    worker: WorkerHandle,
    /// Stamps the dispatched job; a superseded result is ignored (§5.4).
    generation: u64,
    /// The diff mode last applied to the state: the persisted style
    /// preference resolved against the installed chunk's files (§6.6),
    /// picked up again while the page is covered.
    diff_mode: gpui_kit::component::diff::DiffMode,

    /// What this session reviews (§5.3): the working tree or a branch.
    pub target: ReviewTarget,
    /// The header breadcrumb the worker named (§6.4); `None` while the
    /// review runs.
    pub description: Option<ReviewDescription>,
    pub loading: bool,
    /// The last progress event the running dispatch's split reported: the
    /// page's loading line reads it (§ progress). `None` until the first
    /// event of the dispatch arrives.
    pub(crate) last_event: Option<SplitEvent>,
    pub iteration: Option<Iteration>,
    pub selected_chunk: usize,
    /// The chunk whose content is actually on screen — equals
    /// `selected_chunk` unless a switch failed to parse and was reverted.
    pub last_installed_chunk: usize,
    /// The repo-state fingerprint the split ran on (§ watcher): the
    /// branch tip SHA or the working tree digest the worker named with
    /// its result. `None` until the first result lands — or when the
    /// fingerprint could not be determined, which leaves the review
    /// unwatched.
    fingerprint: Option<String>,
    /// The repository moved under the session since the split ran (§
    /// watcher): the diff on screen is outdated. The banner stays until
    /// the reviewer re-splits or leaves the page.
    pub outdated: bool,
    /// Each chunk's display files (§6.4), parallel to the stack: one set
    /// per Tests filter state — its files carrying their whole file with
    /// only that state's hunks marked, synthesized by the worker.
    /// Installing a chunk uses its entry, so the fold disclosures can
    /// reveal the entire file whatever the filter shows while two chunks
    /// of one file still render their own hunks. An empty set (a failed
    /// synthesis) falls back to the chunk's own parsed diff.
    chunk_display: Vec<ChunkDisplay>,
    /// The file whose whole contents currently replace the chunk diff
    /// (§6.4), unfolded; `None` while the folded diff shows.
    pub revealed_file: Option<String>,
    /// The file whose copy control is showing the "Copied" bubble (§6.4):
    /// the control's click sets it, a timer clears it — a newer copy
    /// supersedes it.
    pub copied_file: Option<String>,
    /// What a re-generation re-dispatches with (§6.4): the repo root and
    /// config `start` ran the review with — kept because the re-generate
    /// control re-runs the same flow, possibly steered by a comment.
    repo: Option<PathBuf>,
    config: Option<RediffConfig>,
    pub diff_state: Entity<DiffState>,
    /// The review's comments (§6.4): one per diff position, spanning
    /// every chunk of the split — and every change lands on disk in the
    /// review's comments file ([`comment_path`](Self::comment_path)), so
    /// closing the app keeps them and reopening the same review reads
    /// them back.
    pub comments: Vec<DiffComment>,
    /// The file the comments ride (§6.4): derived from the repo and the
    /// target when the review starts, written on every change. `None`
    /// while the identity is unknown or the platform has no data
    /// directory — comments then live in memory alone.
    comment_path: Option<PathBuf>,
    /// The open inline composer (§6.4): at most one position being
    /// commented; the view draws its box beneath that line.
    pub draft: Option<DraftComment>,
    pub chunks_list: Option<Entity<ListState<ChunkListDelegate>>>,
    pub files_list: Option<Entity<ListState<FileListDelegate>>>,
    /// The files pane starts collapsed; its toggle opens it.
    pub files_collapsed: bool,
    pub chunks_collapsed: bool,
    /// The files whose detail card is open below their diff header (§6.4).
    /// The header's info toggle drives it; the view builds each card's
    /// content from the parsed files at render time. Cleared when a new
    /// chunk installs — `set_files` resets expansion for the same reason.
    pub expanded_files: HashSet<String>,
    /// Subscriptions to the sidebar lists; replaced with the lists.
    chunk_sub: Option<Subscription>,
    files_sub: Option<Subscription>,
}

impl ReviewScreen {
    pub fn new(
        weak: Option<WeakEntity<RediffApp>>,
        stack: Entity<NavStackState>,
        window_handle: AnyWindowHandle,
        worker: WorkerHandle,
        target: ReviewTarget,
        diff_mode: gpui_kit::component::diff::DiffMode,
        cx: &mut Context<Self>,
    ) -> Self {
        // The diff state lives for the whole review session: one retained
        // entity, `set_files` on every chunk change (§4.4).
        let diff_state = cx.new(|cx| DiffState::new(Vec::new(), cx).with_mode(diff_mode));
        // The composer's save key belongs to this page: the binding only
        // fires while the comment box holds the focus (§6.4).
        cx.bind_keys([
            gpui_kit::KeyBinding::new("ctrl-enter", SaveComment, Some("CommentComposer")),
            gpui_kit::KeyBinding::new("cmd-enter", SaveComment, Some("CommentComposer")),
        ]);
        // The watcher rides the page from birth: it wakes, finds the page
        // not on top yet (the push comes right after), and starts asking
        // once the result gives it a baseline (§ watcher).
        Self::spawn_repo_watch(cx);
        Self {
            weak,
            stack,
            weak_self: None,
            window_handle,
            worker,
            generation: 0,
            diff_mode,
            target,
            description: None,
            loading: true,
            last_event: None,
            iteration: None,
            selected_chunk: 0,
            last_installed_chunk: 0,
            fingerprint: None,
            outdated: false,
            chunk_display: Vec::new(),
            revealed_file: None,
            copied_file: None,
            repo: None,
            config: None,
            diff_state,
            comments: Vec::new(),
            comment_path: None,
            draft: None,
            chunks_list: None,
            files_list: None,
            files_collapsed: true,
            chunks_collapsed: false,
            expanded_files: HashSet::new(),
            chunk_sub: None,
            files_sub: None,
        }
    }

    /// The screen's own weak handle, set right after construction — the
    /// delegates need it before the first render.
    pub fn set_weak_self(&mut self, weak: WeakEntity<Self>) {
        self.weak_self = Some(weak);
    }

    /// The header's back button (§5.2): pop to the picker. The session's
    /// worktree goes with it — the review is over. The page underneath
    /// refreshes: the tree may have moved outside the app while this
    /// page was covered.
    pub fn go_back(&mut self, cx: &mut Context<Self>) {
        // Fire-and-forget: cleanup is best-effort, and a removal the
        // worker misses prunes at the next project open.
        if !self.worker.send(worker::Job::CleanupWorktree) {
            tracing::warn!(
                "the review worker is gone — its worktrees prune at the next project open"
            );
        }
        let stack = self.stack.clone();
        stack.update(cx, |stack, cx| {
            stack.pop(NavMotion::Immediate, cx);
            if let Some(project) = stack
                .current()
                .cloned()
                .and_then(|view| view.downcast::<ProjectScreen>().ok())
            {
                project.update(cx, ProjectScreen::refresh_branches);
            }
        });
        cx.notify();
    }

    // ------------------------------------------------------------------
    // The repo watcher (§ watcher)
    // ------------------------------------------------------------------

    /// The watcher loop: every [`REPO_WATCH_INTERVAL`](worker::REPO_WATCH_INTERVAL)
    /// it asks the worker for the target's current fingerprint and lets
    /// [`watch_tick`](Self::watch_tick) judge the answer. The loop rides
    /// the page's entity: once the reviewer leaves, the page sinks into
    /// the stack's forward branch and every tick finds it not on top and
    /// sleeps again; when the entity finally drops, the loop drops with
    /// it.
    fn spawn_repo_watch(cx: &Context<Self>) {
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            loop {
                cx.background_executor()
                    .timer(worker::REPO_WATCH_INTERVAL)
                    .await;
                let Some(screen) = this.upgrade() else {
                    return;
                };
                screen.update(cx, |screen, cx| {
                    // Worth watching only while the page shows: a
                    // covered page (the reviewer left for the picker or
                    // Settings) has nothing to keep current (§ watcher).
                    if screen.is_current_page(cx) {
                        screen.watch_tick(cx);
                    }
                });
            }
        })
        .detach();
    }

    /// One watcher tick (§ watcher): ask for the target's current
    /// fingerprint when there is something to compare — no dispatch
    /// running, no banner already up, a baseline to compare against —
    /// and raise the banner when the answer disagrees with it. A git
    /// failure keeps quiet: the next tick asks again.
    fn watch_tick(&self, cx: &Context<Self>) {
        // A running dispatch speaks for itself, and a raised banner
        // stands until the reviewer acts on it (§ watcher).
        if self.loading || self.outdated || self.fingerprint.is_none() {
            return;
        }
        let Some(repo) = self.repo.clone() else {
            return;
        };
        let generation = self.generation;
        let (tx, rx) = futures::channel::oneshot::channel();
        if !self.worker.send(worker::Job::RepoFingerprint {
            repo,
            target: self.target.clone(),
            generation,
            reply: tx,
        }) {
            return;
        }
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let outcome = rx.await.ok();
            if let Some(screen) = this.upgrade() {
                screen.update(cx, |screen, cx| {
                    // A newer dispatch took over (§5.4): its own
                    // baseline decides from here on.
                    if generation != screen.generation {
                        return;
                    }
                    let Some(Outcome::Fingerprint(Ok(current))) = outcome else {
                        // A git failure or a lost reply keeps quiet —
                        // the next tick asks again.
                        return;
                    };
                    // Compare against the baseline as it stands when the
                    // answer lands: a result that re-baselined meanwhile
                    // has already spoken for itself.
                    if screen.fingerprint.as_deref() != current.as_deref() {
                        screen.outdated = true;
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    /// Whether this screen is the page on top of the navigation stack:
    /// the watcher only queries for the page actually showing it (§
    /// watcher).
    fn is_current_page(&self, cx: &Context<Self>) -> bool {
        self.stack
            .read(cx)
            .current()
            .is_some_and(|view| view.entity_id() == cx.entity_id())
    }

    /// Dispatch the review job (§5.4) and wait for it on this screen.
    /// `false` when the worker is gone — the caller then unwinds the
    /// page's stack transition itself.
    pub fn start(&mut self, repo: PathBuf, config: RediffConfig, cx: &Context<Self>) -> bool {
        self.generation += 1;
        let generation = self.generation;
        // The re-generate control re-dispatches the same flow (§6.4) —
        // keep what the job took.
        self.repo = Some(repo.clone());
        self.config = Some(config.clone());
        // The stored comments of this review, read back once its
        // identity is known (§6.4). The page still shows the spinner —
        // the comments ride the first render of the diff.
        self.load_stored_comments();
        // The split reports its progress through a channel the worker
        // holds for the duration of the dispatch; the drain below feeds
        // the loading line with it (§ progress).
        self.last_event = None;
        let (progress_tx, progress_rx) = futures::channel::mpsc::unbounded();
        let (tx, rx) = futures::channel::oneshot::channel();
        if !self.worker.send(worker::Job::Review {
            repo,
            target: self.target.clone(),
            config,
            generation,
            reply: tx,
            progress: progress_tx,
        }) {
            return false;
        }
        // The spinner takes the page while the flow runs (§5.2) — a
        // re-split's dispatch lands here too, the page already showing
        // its previous result.
        self.loading = true;
        Self::drain_progress(progress_rx, generation, cx);
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let outcome = rx.await.ok();
            if let Some(screen) = this.upgrade() {
                screen.update(cx, |screen, cx| {
                    screen.on_review_outcome(generation, outcome, cx);
                });
            }
        })
        .detach();
        true
    }

    /// Drain a dispatch's progress channel into the loading line: every
    /// event lands on the screen until the dispatch is superseded (then
    /// the drain stops) or the screen dies. The generation stamp is the
    /// same one the outcome carries — a stale dispatch's events are not
    /// this screen's business.
    fn drain_progress(
        mut progress: futures::channel::mpsc::UnboundedReceiver<SplitEvent>,
        generation: u64,
        cx: &Context<Self>,
    ) {
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            while let Some(event) = progress.next().await {
                let Some(screen) = this.upgrade() else {
                    break;
                };
                let live = screen.update(cx, |screen, cx| {
                    if screen.generation != generation {
                        return false;
                    }
                    screen.last_event = Some(event);
                    cx.notify();
                    true
                });
                if !live {
                    break;
                }
            }
        })
        .detach();
    }

    fn on_review_outcome(
        &mut self,
        generation: u64,
        outcome: Option<Outcome>,
        cx: &mut Context<Self>,
    ) {
        // Stale results are ignored (§5.4): a newer branch took over.
        if generation != self.generation {
            return;
        }
        self.loading = false;
        match outcome {
            Some(Outcome::Review(Ok(result))) => {
                // The display files ride back with the iteration (§6.4):
                // per-chunk whole-file versions, one set per Tests
                // filter state, ready for the viewer. The worker also
                // named the breadcrumb the header shows.
                self.chunk_display = result.chunk_display;
                self.iteration = Some(result.iteration);
                self.description = Some(result.description);
                // The watcher baselines on the state this result was
                // fetched from (§ watcher); a previous banner — raised
                // for the split this one replaces — goes with it.
                self.fingerprint = result.fingerprint;
                self.outdated = false;
                // The selection lands on the first chunk the Tests filter
                // shows — chunk 0 may be filtered out.
                let visible = self.visible_chunk_indices(cx);
                self.selected_chunk = visible.first().copied().unwrap_or(0);
                self.install_chunk(cx);
                self.rebuild_chunks_list(cx);
            }
            Some(Outcome::Review(Err(err))) => crate::app::toast(self.weak.as_ref(), err, cx),
            _ => crate::app::toast(self.weak.as_ref(), "the review was lost — try again", cx),
        }
        cx.notify();
    }

    /// Parse the selected chunk's diff and install it into the retained
    /// [`DiffState`](gpui_kit::component::diff::DiffState); rebuild the
    /// files sidebar around it (§6.4). Parse errors notify; the review
    /// stays.
    fn install_chunk(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(chunk) = self
            .iteration
            .as_ref()
            .and_then(|iteration| iteration.stack.get(self.selected_chunk))
        else {
            return false;
        };
        // The Tests filter slices the chunk's diff by hunk (§6.4):
        // `Without` hides its test hunks, `Only` keeps just those. The
        // worker's display files mark every hunk of the chunk, so they
        // serve the unfiltered view alone.
        let filter = self.tests_filter(cx);
        let chunk_diff = match filter {
            TestsFilter::With => chunk.diff.clone(),
            TestsFilter::Without => {
                chunk_display::filter_hunks(&chunk.diff, &chunk.hunk_ids, |id| {
                    !chunk.test_hunks.contains(&id)
                })
            }
            TestsFilter::Only => chunk_display::filter_hunks(&chunk.diff, &chunk.hunk_ids, |id| {
                chunk.test_hunks.contains(&id)
            }),
        };
        let diff_state = self.diff_state.clone();

        let chunk_files = match DiffFile::parse(&chunk_diff) {
            Ok(files) => files,
            Err(err) => {
                crate::app::toast(
                    self.weak.as_ref(),
                    format!("cannot render the diff: {err}"),
                    cx,
                );
                return false;
            }
        };
        // The chunk's display files (§6.4): whole-file versions marking
        // only the hunks this filter keeps, synthesized by the worker —
        // the viewer's fold disclosures step through the file whatever
        // the filter shows, and two chunks of one file still render their
        // own hunks. An empty set (a failed synthesis) falls back to the
        // chunk's own parse.
        let files = self
            .selected_display(filter)
            .filter(|files| !files.is_empty())
            .cloned()
            .unwrap_or(chunk_files);
        // Installing a chunk always lands on the diff view: a revealed
        // file belongs to the chunk that was on screen when it opened.
        self.revealed_file = None;
        // The style resolves against the chunk's own files (§6.6):
        // Dynamic reads them, the explicit styles stand as they are.
        // With the root gone, the last applied mode stands.
        let pref = entity::read_weak(self.weak.as_ref(), cx, |root| {
            root.settings.read(cx).ui.diff_mode
        });
        let mode = pref.map_or(self.diff_mode, |pref| resolve_diff_style(pref, &files));
        self.diff_mode = mode;
        diff_state.update(cx, |state, cx| {
            state.set_mode(mode, cx);
            // Back to folded context — the reveal showed the file
            // unfolded; `set_files` keeps the setting, so restore it.
            state.set_context_lines(Some(DIFF_CONTEXT_LINES), cx);
            state.set_files(files, cx);
        });
        self.last_installed_chunk = self.selected_chunk;
        // The open detail cards belong to the previous chunk's files;
        // `set_files` resets expansion for the same reason.
        self.expanded_files.clear();

        self.rebuild_files_list(cx);
        true
    }

    /// (Re)build the chunk list: the chunks the Tests filter shows, in
    /// stack order — position number + title (§5.2). The list entity is
    /// created once and its rows swapped in place afterwards: replacing
    /// the `ListState` never reliably re-binds the pane's List element
    /// (the lesson the files sidebar is built on), and in-place mutation
    /// is safe even from inside this very list's confirm events.
    fn rebuild_chunks_list(&mut self, cx: &mut Context<Self>) {
        let visible = self.visible_chunk_indices(cx);
        let titles: Vec<String> = visible
            .iter()
            .filter_map(|&ix| {
                self.iteration
                    .as_ref()
                    .and_then(|iteration| iteration.stack.get(ix))
            })
            .map(|chunk| chunk.title.clone())
            .collect();
        // The highlight is a row of the filtered list, not a stack index —
        // `None` when the Tests filter hides the selected chunk.
        let selected_row = visible
            .iter()
            .position(|&stack| stack == self.selected_chunk);

        if let Some(list) = self.chunks_list.clone() {
            // Rows swap in place; the ListState repaints from the delegate.
            list.update(cx, |list, cx| {
                list.delegate_mut().set_titles(titles);
                cx.notify();
            });
            self.set_chunks_selection(selected_row, cx);
            return;
        }

        let delegate = ChunkListDelegate::new(
            self.weak_self.clone(),
            titles,
            selected_row.unwrap_or(usize::MAX),
        );
        let created = self.window_handle.update(cx, |_view, window, cx| {
            cx.new(|cx| ListState::new(delegate, window, cx))
        });
        if let Ok(list) = created {
            self.chunk_sub = Some(cx.subscribe(&list, |screen, _list, ev: &ListEvent, cx| {
                // Selection moves with arrow keys *and* clicks (Select),
                // Enter confirms (Confirm): both mean "review this
                // chunk" (§6.4), so both swap the diff and file list.
                match ev {
                    ListEvent::Confirm(ix) | ListEvent::Select(ix) => {
                        screen.select_chunk(ix.row, cx);
                    }
                    // ESC deselects; the reviewed chunk stays.
                    ListEvent::Cancel => {}
                }
            }));
            self.chunks_list = Some(list);
            // Highlight the chunk under review from the start (§6.4).
            self.set_chunks_selection(selected_row, cx);
        }
    }

    /// Move the chunks sidebar's highlight to `stack`'s row (§6.4);
    /// `None` drops the highlight — the Tests filter hides the selected
    /// chunk, so it has no row to light up. The List paints selection
    /// from its `selected_index` — it overrides each row's own `.selected`
    /// — so that is what must move; setting it needs a window, which the
    /// handle provides.
    fn set_chunks_selection(&self, row: Option<usize>, cx: &mut Context<Self>) {
        let Some(list) = self.chunks_list.clone() else {
            return;
        };
        let _ = self.window_handle.update(cx, move |_view, window, cx| {
            list.update(cx, |list, cx| {
                list.set_selected_index(row.map(IndexPath::new), window, cx);
                cx.notify();
            });
        });
    }

    /// (Re)build the files sidebar: the current chunk's parsed files
    /// (§6.4). Row click scrolls the diff to the file's header.
    fn rebuild_files_list(&mut self, cx: &mut Context<Self>) {
        let files: Vec<FileRow> = self
            .diff_state
            .read(cx)
            .files()
            .iter()
            .map(FileRow::from_diff_file)
            .collect();
        // Mutate the retained list in place. Swapping the `ListState`
        // entity never reliably re-bound the pane's List element (the
        // sidebar froze on the first chunk's files while every other pane
        // updated), whereas delegate mutation + notify repaints — the same
        // mechanism that keeps the chunk highlight in step.
        if let Some(list) = self.files_list.clone() {
            list.update(cx, |list, cx| {
                list.delegate_mut().set_files(files);
                cx.notify();
            });
            return;
        }
        let delegate = FileListDelegate::new(self.weak_self.clone(), files);
        let created = self.window_handle.update(cx, |_view, window, cx| {
            cx.new(|cx| ListState::new(delegate, window, cx))
        });
        if let Ok(list) = created {
            let sub = cx.subscribe(&list, |screen, _list, ev: &ListEvent, cx| {
                if let ListEvent::Confirm(ix) = ev
                    && let Some(path) = screen.file_path_at(ix.row, cx)
                {
                    screen.scroll_to_file(&path, cx);
                }
            });
            self.files_sub = Some(sub);
            self.files_list = Some(list);
        }
    }

    /// The file path at files-sidebar row `row`, if any.
    fn file_path_at(&self, row: usize, cx: &gpui_kit::App) -> Option<String> {
        self.files_list
            .as_ref()
            .and_then(|list| list.read(cx).delegate().path_at(row))
            .map(str::to_owned)
    }

    /// Select a chunks-sidebar row: map the row through the Tests filter
    /// to its stack index, then re-install that chunk's diff (§6.4).
    pub fn select_chunk(&mut self, row: usize, cx: &mut Context<Self>) {
        let visible = self.visible_chunk_indices(cx);
        let Some(&stack_index) = visible.get(row) else {
            return;
        };
        if stack_index == self.selected_chunk {
            return;
        }
        let previous_installed = self.last_installed_chunk;
        self.selected_chunk = stack_index;
        // Highlight in place — see `rebuild_chunks_list` for why the list
        // entity itself is not replaced here.
        self.set_chunks_selection(Some(row), cx);
        if !self.install_chunk(cx) {
            // The chunk's diff failed to parse: the notification already
            // fired, and §6.7 says stay put — so the highlight goes back
            // to the chunk whose content is on screen instead of pointing
            // at a chunk we could not install.
            self.selected_chunk = previous_installed;
            self.set_chunks_selection(
                visible
                    .iter()
                    .position(|&stack| stack == previous_installed),
                cx,
            );
        }
        cx.notify();
    }

    /// The stack indices of the chunks the Tests filter shows, in stack
    /// order — the rows of the chunks sidebar (§6.4).
    fn visible_chunk_indices(&self, cx: &gpui_kit::App) -> Vec<usize> {
        let filter = self.tests_filter(cx);
        self.iteration.as_ref().map_or_default(|iteration| {
            (0..iteration.stack.len())
                .filter(|&ix| chunk_visible(&iteration.stack[ix], filter))
                .collect()
        })
    }

    /// The Tests filter the Options menu holds right now (§6.4).
    fn tests_filter(&self, cx: &gpui_kit::App) -> TestsFilter {
        entity::read_weak(self.weak.as_ref(), cx, |root| {
            root.settings.read(cx).ui.tests_filter
        })
        .unwrap_or_default()
    }

    /// The display-files set the Tests filter shows for the selected
    /// chunk, if any (§6.4).
    fn selected_display(&self, filter: TestsFilter) -> Option<&Vec<DiffFile>> {
        self.chunk_display
            .get(self.selected_chunk)
            .map(|display| match filter {
                TestsFilter::With => &display.with,
                TestsFilter::Without => &display.without,
                TestsFilter::Only => &display.only,
            })
    }

    /// (total chunks, chunks the Tests filter shows) — the center pane
    /// tells "nothing to review" apart from "everything is filtered out".
    pub fn chunk_counts(&self, cx: &gpui_kit::App) -> (usize, usize) {
        let total = self
            .iteration
            .as_ref()
            .map_or(0, |iteration| iteration.stack.len());
        (total, self.visible_chunk_indices(cx).len())
    }

    /// The Options menu changed the Tests filter: recompute the visible
    /// chunks, move the selection onto a visible one when the current
    /// chunk is filtered out, and rebuild the sidebar around the new set.
    /// The installed chunk's hunks are sliced by the filter too, so the
    /// diff re-installs even when the selection survives.
    pub fn apply_tests_filter(&mut self, cx: &mut Context<Self>) {
        let visible = self.visible_chunk_indices(cx);
        if !visible.is_empty() {
            if !visible.contains(&self.selected_chunk) {
                self.selected_chunk = visible[0];
            }
            self.install_chunk(cx);
        }
        self.rebuild_chunks_list(cx);
        cx.notify();
    }

    /// A files-sidebar row: scroll the diff to that file's header (§6.4).
    pub fn scroll_to_file(&self, path: &str, cx: &mut Context<Self>) {
        let diff_state = self.diff_state.clone();
        let path = path.to_owned();
        diff_state.update(cx, move |state, cx| state.scroll_to_file(&path, cx));
    }

    /// Open or close the detail card below a file's diff header (§6.4).
    /// The card's content is built at render time from the parsed files;
    /// the screen only tracks which files have it open.
    pub fn toggle_file_details(&mut self, path: &str, cx: &mut Context<Self>) {
        if !self.expanded_files.remove(path) {
            self.expanded_files.insert(path.to_owned());
        }
        cx.notify();
    }

    /// A click on a file header's copy control (§6.4): the clipboard
    /// already carries the path; flag the file so its "Copied" bubble
    /// rides the control for [`COPIED_FEEDBACK`], then let the flag
    /// clear itself. A newer copy supersedes the flag — the comparison
    /// keeps an older timer from wiping fresh feedback.
    pub fn mark_copied(&mut self, path: String, cx: &mut Context<Self>) {
        self.copied_file = Some(path.clone());
        cx.notify();
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            cx.background_executor().timer(COPIED_FEEDBACK).await;
            let Some(screen) = this.upgrade() else {
                return;
            };
            screen.update(cx, |screen, cx| {
                if screen.copied_file.as_deref() == Some(path.as_str()) {
                    screen.copied_file = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Reveal a file unfolded, in place of the folded diff (§6.4): the
    /// version already installed — its display version, the file's whole
    /// diff against the review's ref — with folding cleared, so the
    /// entire file is on screen at once. The folded view's disclosures
    /// remain the way to step through the file twenty lines at a time;
    /// this is the all-at-once shortcut. A file the installed set does
    /// not carry notifies instead (§6.7).
    pub fn reveal_file_contents(&mut self, path: String, cx: &mut Context<Self>) {
        let file = self
            .diff_state
            .read(cx)
            .files()
            .iter()
            .find(|file| file.path().as_str() == path.as_str())
            .cloned();
        let Some(file) = file else {
            crate::app::toast(self.weak.as_ref(), format!("cannot reveal {path}"), cx);
            return;
        };
        self.revealed_file = Some(path);
        // The detail cards belong to the diff view being replaced.
        self.expanded_files.clear();
        let diff_state = self.diff_state.clone();
        diff_state.update(cx, |state, cx| {
            // Unfolded: every line shows, nothing left to click through.
            state.set_context_lines(None, cx);
            state.set_files([file], cx);
        });
        cx.notify();
    }

    /// Back to the chunk's diff from a revealed file (§6.4): re-installing
    /// the chunk restores the diff and clears the reveal — a chunk that
    /// fails to parse keeps the revealed view, the notification having
    /// already fired (§6.7).
    pub fn hide_file_contents(&mut self, cx: &mut Context<Self>) {
        self.install_chunk(cx);
    }

    pub fn toggle_files_collapsed(&mut self, cx: &mut Context<Self>) {
        self.files_collapsed = !self.files_collapsed;
        cx.notify();
    }

    pub fn toggle_chunks_collapsed(&mut self, cx: &mut Context<Self>) {
        self.chunks_collapsed = !self.chunks_collapsed;
        cx.notify();
    }

    /// Submit the re-generate dialog (§6.4): the trimmed comment — when
    /// there is one — steers the regrouping; empty means a plain re-run.
    /// The input entity belongs to the opening that captured it. The job
    /// carries the running generation: a branch switch supersedes it, and
    /// its outcome installs like any review's (§5.4).
    pub fn submit_reprompt(&mut self, input: &Entity<InputState>, cx: &mut Context<Self>) {
        let comment = input.read(cx).value().trim().to_owned();
        let comment = if comment.is_empty() {
            None
        } else {
            Some(comment)
        };
        let Some(repo) = self.repo.clone() else {
            crate::app::toast(self.weak.as_ref(), "the repository is unknown", cx);
            return;
        };
        let Some(config) = self.config.clone() else {
            crate::app::toast(
                self.weak.as_ref(),
                "the review configuration is unknown",
                cx,
            );
            return;
        };
        // The re-run replaces the diff view with the spinner (§5.4).
        self.loading = true;
        self.last_event = None;
        cx.notify();
        let generation = self.generation;
        let (progress_tx, progress_rx) = futures::channel::mpsc::unbounded();
        let (tx, rx) = futures::channel::oneshot::channel();
        if !self.worker.send(worker::Job::Regenerate {
            repo,
            target: self.target.clone(),
            config,
            comment,
            generation,
            reply: tx,
            progress: progress_tx,
        }) {
            self.loading = false;
            crate::app::toast(self.weak.as_ref(), "the review was lost — try again", cx);
            return;
        }
        Self::drain_progress(progress_rx, generation, cx);
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let outcome = rx.await.ok();
            if let Some(screen) = this.upgrade() {
                screen.update(cx, |screen, cx| {
                    screen.on_review_outcome(generation, outcome, cx);
                });
            }
        })
        .detach();
    }

    /// The outdated banner's re-split button (§ watcher): run the full
    /// review flow again over the target — the worker clears its
    /// worktrees, so the branch is re-materialized at its current tip
    /// and the diff fetched fresh. The banner goes with the click; a
    /// re-split that fails leaves the old result on screen, and the next
    /// watcher tick raises the banner again — the repository has not
    /// moved back.
    pub fn resplit(&mut self, cx: &mut Context<Self>) {
        let Some(repo) = self.repo.clone() else {
            crate::app::toast(self.weak.as_ref(), "the repository is unknown", cx);
            return;
        };
        let Some(config) = self.config.clone() else {
            crate::app::toast(
                self.weak.as_ref(),
                "the review configuration is unknown",
                cx,
            );
            return;
        };
        self.outdated = false;
        if !self.start(repo, config, cx) {
            // The worker is gone — nothing can re-split: put the banner
            // back rather than show the stale diff as current.
            self.outdated = true;
            crate::app::toast(
                self.weak.as_ref(),
                "the review worker is gone — restart the app",
                cx,
            );
        }
        cx.notify();
    }

    /// Apply a diff mode to the retained state (§6.6) — called when the
    /// setting changed in Settings while this page was covered.
    pub fn apply_diff_mode(
        &mut self,
        mode: gpui_kit::component::diff::DiffMode,
        cx: &mut Context<Self>,
    ) {
        self.diff_mode = mode;
        let diff_state = self.diff_state.clone();
        diff_state.update(cx, |state, cx| state.set_mode(mode, cx));
    }

    /// The style Dynamic resolves to for the files standing in the state
    /// now (§6.6): the Options menu's View row lands it on click; the
    /// explicit styles never need it.
    pub fn dynamic_diff_mode(&self, cx: &gpui_kit::App) -> DiffMode {
        resolve_diff_style(DiffModePref::Dynamic, self.diff_state.read(cx).files())
    }

    /// The comment covering a diff range, if any (§6.4): the composer
    /// pre-fills from it, and the card renders its text.
    pub fn comment_at(
        &self,
        path: &str,
        side: DiffSide,
        start: usize,
        end: usize,
    ) -> Option<&DiffComment> {
        self.comments.iter().find(|comment| {
            comment.path == path
                && comment.side == side
                && comment.start == start
                && comment.end == end
        })
    }

    /// Save the comment over a diff range (§6.4): the store's entry for
    /// it is replaced, a new one pushed; an empty text removes it. The
    /// store spans every chunk of the split — switching chunks keeps it,
    /// and each chunk's view renders the comments its lines carry.
    #[allow(clippy::too_many_arguments)]
    pub fn save_comment(
        &mut self,
        path: String,
        side: DiffSide,
        start: usize,
        end: usize,
        text: &str,
        cx: &mut Context<Self>,
    ) {
        let text = text.trim().to_owned();
        let same = |comment: &DiffComment| {
            comment.path == path
                && comment.side == side
                && comment.start == start
                && comment.end == end
        };
        match self.comments.iter().position(same) {
            Some(ix) if text.is_empty() => {
                self.comments.remove(ix);
            }
            Some(ix) => self.comments[ix].text = text,
            None if !text.is_empty() => {
                self.comments.push(DiffComment {
                    path,
                    side,
                    start,
                    end,
                    text,
                });
            }
            None => {}
        }
        // Every change lands on disk right away (§6.4): closing the app
        // keeps the comments.
        self.persist_comments(cx);
        cx.notify();
    }

    /// Read the review's stored comments back (§6.4): the file derives
    /// from the repo and the target, so reopening the same review reads
    /// the same comments. A re-dispatch of the same review keeps what
    /// is on screen — between loads the in-memory store is
    /// authoritative.
    fn load_stored_comments(&mut self) {
        let Some(repo) = self.repo.clone() else {
            return;
        };
        let Some(path) = comments::file_for(&repo, &self.target) else {
            return;
        };
        if self.comment_path.as_deref() == Some(path.as_path()) {
            return;
        }
        self.comment_path = Some(path);
        self.read_stored_comments();
    }

    /// Read the file at the screen's comment path into the store.
    fn read_stored_comments(&mut self) {
        let Some(path) = self.comment_path.clone() else {
            return;
        };
        self.comments = comments::load(&path);
    }

    /// Write the store to its file (§6.4). A failed write is surfaced:
    /// losing a comment silently is the one outcome this store exists
    /// to prevent. With no path — an unknown identity or no data
    /// directory — comments live in memory alone and nothing warns.
    fn persist_comments(&self, cx: &mut Context<Self>) {
        let Some(path) = self.comment_path.as_ref() else {
            return;
        };
        if !comments::save(path, &self.comments) {
            crate::app::toast(
                self.weak.as_ref(),
                "could not write the comments file — the comments will not survive closing the app",
                cx,
            );
        }
    }

    /// Every comment as clipboard text with its position (§6.4).
    pub fn all_comments_clipboard(&self) -> String {
        comments_clipboard(&self.comments)
    }

    /// Open the inline composer over a diff range (§6.4): the view draws
    /// its box beneath the range's last line. An existing comment over
    /// the same range pre-fills the box — editing is the composer again,
    /// never a popup. A draft standing elsewhere is replaced.
    #[allow(clippy::too_many_arguments)]
    pub fn start_comment(
        &mut self,
        path: String,
        side: DiffSide,
        start: usize,
        end: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let existing = self
            .comment_at(&path, side, start, end)
            .map_or_default(|comment| comment.text.clone());
        let input =
            cx.new(|cx| TextareaState::new(window, cx).placeholder("What should change here?"));
        if !existing.is_empty() {
            input.update(cx, |state, cx| {
                state.set_value(existing.as_str(), window, cx);
            });
        }
        input.focus_handle(cx).focus(window, cx);
        self.draft = Some(DraftComment {
            path,
            side,
            start,
            end,
            input,
        });
        cx.notify();
    }

    /// Save the draft (§6.4): the box's text replaces the store's entry
    /// for the range; an empty text discards the comment. The composer
    /// closes either way.
    pub fn save_draft(&mut self, cx: &mut Context<Self>) {
        let Some(draft) = self.draft.take() else {
            return;
        };
        let text = draft.input.read(cx).value().to_string();
        self.save_comment(draft.path, draft.side, draft.start, draft.end, &text, cx);
    }

    /// Discard the open composer without saving (§6.4).
    pub fn cancel_draft(&mut self, cx: &mut Context<Self>) {
        self.draft = None;
        cx.notify();
    }
}

impl gpui_kit::Render for ReviewScreen {
    fn render(
        &mut self,
        _window: &mut gpui_kit::Window,
        cx: &mut Context<Self>,
    ) -> impl gpui_kit::IntoElement {
        // The diff style may have changed in Settings while this page was
        // covered; pick the current setting up before rendering. Dynamic
        // resolves against the files standing in the state right now.
        let pref = entity::read_weak(self.weak.as_ref(), cx, |root| {
            root.settings.read(cx).ui.diff_mode
        });
        if let Some(pref) = pref {
            let mode = resolve_diff_style(pref, self.diff_state.read(cx).files());
            if self.diff_mode != mode {
                self.apply_diff_mode(mode, cx);
            }
        }
        crate::views::review_view::render(self, cx)
    }
}

/// Whether a chunk shows under the Tests filter (§6.4): `With` keeps
/// every chunk; `Without` hides its test hunks — the chunk drops out
/// when only test hunks remain; `Only` keeps a chunk's test hunks —
/// the chunk drops out when it carries none.
const fn chunk_visible(chunk: &DiffChunk, filter: TestsFilter) -> bool {
    match filter {
        TestsFilter::With => true,
        // `test_hunks` is restricted to the chunk's own hunks by
        // finalize, so the difference counts the production ones.
        TestsFilter::Without => chunk.hunk_ids.len() > chunk.test_hunks.len(),
        TestsFilter::Only => !chunk.test_hunks.is_empty(),
    }
}

/// The diff style as it lands (§6.6): the persisted preference resolved
/// against the chunk's files. Dynamic reads them — a chunk whose every
/// file carries only additions or only deletions renders unified, the
/// missing side would otherwise be a column of empty cells; anything
/// mixed keeps the split. An empty chunk stands at split, the default.
fn resolve_diff_style(pref: DiffModePref, files: &[DiffFile]) -> DiffMode {
    match pref {
        DiffModePref::Unified => DiffMode::Unified,
        DiffModePref::Split => DiffMode::Split,
        DiffModePref::Dynamic => {
            let pure = |file: &DiffFile| file.additions() == 0 || file.deletions() == 0;
            if !files.is_empty() && files.iter().all(pure) {
                DiffMode::Unified
            } else {
                DiffMode::Split
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(hunks: Vec<usize>, test_hunks: Vec<usize>) -> DiffChunk {
        DiffChunk {
            title: "chunk".to_owned(),
            diff: String::new(),
            hunk_ids: hunks,
            test_hunks,
        }
    }

    #[test]
    fn a_chunk_survives_without_when_a_production_hunk_remains() {
        // The reported case: hunks 0, 1, 2, 7 with tests 1, 2, 7 —
        // hunk 0 is production, so the chunk shows under `Without`.
        let mixed = chunk(vec![0, 1, 2, 7], vec![1, 2, 7]);
        assert!(chunk_visible(&mixed, TestsFilter::With));
        assert!(chunk_visible(&mixed, TestsFilter::Without));
        assert!(chunk_visible(&mixed, TestsFilter::Only));

        // A chunk of nothing but tests drops out of `Without`.
        let pure_test = chunk(vec![5, 6], vec![5, 6]);
        assert!(chunk_visible(&pure_test, TestsFilter::With));
        assert!(!chunk_visible(&pure_test, TestsFilter::Without));
        assert!(chunk_visible(&pure_test, TestsFilter::Only));

        // A chunk without tests drops out of `Only`.
        let pure_prod = chunk(vec![3], Vec::new());
        assert!(chunk_visible(&pure_prod, TestsFilter::With));
        assert!(chunk_visible(&pure_prod, TestsFilter::Without));
        assert!(!chunk_visible(&pure_prod, TestsFilter::Only));
    }

    const ADDED: &str = "diff --git a/new.txt b/new.txt\nnew file mode 100644\n\
--- /dev/null\n+++ b/new.txt\n@@ -0,0 +1,2 @@\n+one\n+two\n";
    const DELETED: &str = "diff --git a/gone.txt b/gone.txt\ndeleted file mode 100644\n\
--- a/gone.txt\n+++ /dev/null\n@@ -1,2 +0,0 @@\n-one\n-two\n";
    const MIXED: &str = "diff --git a/old.txt b/old.txt\n--- a/old.txt\n+++ b/old.txt\n\
@@ -1,2 +1,2 @@\n-gone\n+here\n keep\n";

    fn parsed(diff: &str) -> Vec<DiffFile> {
        DiffFile::parse(diff).expect("the fixture parses")
    }

    #[test]
    fn dynamic_style_reads_the_chunk_s_own_mix() {
        let added = parsed(ADDED);
        let deleted = parsed(DELETED);
        let mixed = parsed(MIXED);
        // The fixtures carry what their names say.
        assert_eq!(added[0].additions(), 2);
        assert_eq!(added[0].deletions(), 0);
        assert_eq!(deleted[0].deletions(), 2);
        assert_eq!(deleted[0].additions(), 0);
        assert!(mixed[0].additions() > 0 && mixed[0].deletions() > 0);

        // A chunk of nothing but pure files lands unified.
        assert_eq!(
            resolve_diff_style(DiffModePref::Dynamic, &added),
            DiffMode::Unified
        );
        assert_eq!(
            resolve_diff_style(DiffModePref::Dynamic, &deleted),
            DiffMode::Unified
        );
        assert_eq!(
            resolve_diff_style(
                DiffModePref::Dynamic,
                &[added[0].clone(), deleted[0].clone()]
            ),
            DiffMode::Unified
        );
        // One mixed file keeps the whole chunk split.
        assert_eq!(
            resolve_diff_style(DiffModePref::Dynamic, &[added[0].clone(), mixed[0].clone()]),
            DiffMode::Split
        );
        // An empty chunk stands at split, the default.
        assert_eq!(
            resolve_diff_style(DiffModePref::Dynamic, &[]),
            DiffMode::Split
        );
        // The explicit styles stand as they are, whatever the files carry.
        assert_eq!(
            resolve_diff_style(DiffModePref::Split, &added),
            DiffMode::Split
        );
        assert_eq!(
            resolve_diff_style(DiffModePref::Unified, &mixed),
            DiffMode::Unified
        );
    }

    #[test]
    fn comments_carry_their_positions_to_the_clipboard() {
        let comments = vec![
            DiffComment {
                path: "a.py".to_owned(),
                side: DiffSide::Modified,
                start: 10,
                end: 12,
                text: "keep tests together\nwith their prod change".to_owned(),
            },
            DiffComment {
                path: "b.py".to_owned(),
                side: DiffSide::Original,
                start: 3,
                end: 3,
                text: "use the shared client".to_owned(),
            },
        ];
        // A range reads as `start-end`, a single line as just its line.
        assert_eq!(
            comments_clipboard(&comments),
            "a.py:10-12 (modified)\n\
             keep tests together\n\
             with their prod change\n\
             \n\
             b.py:3 (original)\n\
             use the shared client\n\
             \n"
        );
    }

    // The comment feature's end-to-end tests. They drive the real
    // screen — `install_chunk`, `select_chunk`, the store, the render —
    // over the worker's real synthesis pipeline: the creation path, the
    // round trip between chunks, and the close-and-reopen the store
    // exists for.

    /// Park the executor and draw the window a few times: layout settles
    /// over frames, and an annotation's card only exists once its row
    /// has been measured and drawn.
    fn settle(cx: &mut gpui_kit::VisualTestContext) {
        for _ in 0..3 {
            cx.run_until_parked();
            cx.update(|window, cx| {
                _ = window.draw(cx);
            });
        }
    }

    /// A review screen on a window with `chunks` landed: every chunk's
    /// diff synthesized over `display` into its display files, the first
    /// chunk installed — what the review outcome produces, minus the
    /// dispatch. Everything downstream is real: `install_chunk`,
    /// `select_chunk`, the store, the render.
    fn review_over<'a>(
        cx: &'a mut gpui_kit::TestAppContext,
        mode: DiffMode,
        display: &str,
        chunks: &[String],
    ) -> (Entity<ReviewScreen>, &'a mut gpui_kit::VisualTestContext) {
        let worker = worker::spawn();
        let stack = cx.new(|_| NavStackState::new());
        let (screen, cx) = cx.add_window_view({
            move |window, cx| {
                ReviewScreen::new(
                    None,
                    stack.clone(),
                    window.window_handle(),
                    worker.clone(),
                    ReviewTarget::WorkingTree,
                    mode,
                    cx,
                )
            }
        });
        // The screen's own weak handle, set right after construction like
        // the picker does — every UI handler reaches the screen through it.
        let weak_self = screen.downgrade();
        screen.update(cx, |screen, _| screen.set_weak_self(weak_self));
        screen.update(cx, |screen, cx| {
            screen.loading = false;
            screen.iteration = Some(Iteration {
                comment: None,
                stack: chunks
                    .iter()
                    .enumerate()
                    .map(|(ix, diff)| DiffChunk {
                        title: format!("chunk {ix}"),
                        diff: diff.clone(),
                        hunk_ids: vec![0],
                        test_hunks: Vec::new(),
                    })
                    .collect(),
            });
            screen.chunk_display = chunks
                .iter()
                .map(|diff| ChunkDisplay {
                    with: DiffFile::parse(&chunk_display::synthesize(display, diff))
                        .expect("the synthesized view parses"),
                    without: Vec::new(),
                    only: Vec::new(),
                })
                .collect();
            screen.install_chunk(cx);
        });
        settle(cx);
        (screen, cx)
    }

    /// The baseline: one file, a replacement hunk per chunk, unified.
    /// The comment renders in its own chunk, folds away in the other
    /// one — and stands again once the reviewer comes back.
    #[gpui_kit::test]
    fn a_saved_comment_survives_a_chunk_round_trip(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let second = chunk_display::fixtures::chunk_patch(100, "HUNDRED");
        let (screen, cx) = review_over(cx, DiffMode::Unified, &display, &[first, second]);
        screen.update(cx, |screen, cx| {
            screen.save_comment(
                "f.txt".to_owned(),
                DiffSide::Modified,
                10,
                10,
                "check this",
                cx,
            );
        });
        settle(cx);
        assert!(
            cx.debug_bounds("comment-card").is_some(),
            "the saved comment renders under its line in its own chunk"
        );
        // Away to the other chunk: the comment's line folds there with
        // everything outside this chunk's hunks — the card must be gone.
        screen.update(cx, |screen, cx| screen.select_chunk(1, cx));
        settle(cx);
        let installed = cx.update(|_window, cx| screen.read(cx).last_installed_chunk);
        assert_eq!(installed, 1, "the trip to chunk B installed");
        assert!(
            cx.debug_bounds("comment-card").is_none(),
            "the comment folds away in the chunk that does not show its line"
        );
        // And back — the comment stands again under its line.
        screen.update(cx, |screen, cx| screen.select_chunk(0, cx));
        settle(cx);
        let installed = cx.update(|_window, cx| screen.read(cx).last_installed_chunk);
        assert_eq!(installed, 0, "the trip back installed chunk A");
        assert!(
            cx.debug_bounds("comment-card").is_some(),
            "the comment survives the round trip between chunks"
        );
    }

    /// The creation path end to end: the composer opens over the line,
    /// the reviewer types with real key events, Ctrl+Enter saves — the
    /// text must reach the store through the binding, the composer must
    /// close, and the card must render in its place.
    #[gpui_kit::test]
    fn typed_text_reaches_the_store_through_the_composer(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let second = chunk_display::fixtures::chunk_patch(100, "HUNDRED");
        let (screen, cx) = review_over(cx, DiffMode::Unified, &display, &[first, second]);
        // The reviewer points at the changed line: the composer opens
        // where the add button would have opened it.
        cx.update(|window, cx| {
            screen.update(cx, |screen, cx| {
                screen.start_comment("f.txt".to_owned(), DiffSide::Modified, 10, 10, window, cx);
            });
        });
        settle(cx);
        assert!(
            cx.debug_bounds("comment-composer").is_some(),
            "the composer renders beneath the line"
        );
        // Real typing: the keystrokes must land in the box.
        cx.simulate_input("check this");
        let typed = cx.update(|_window, cx| {
            screen
                .read(cx)
                .draft
                .as_ref()
                .map(|draft| draft.input.read(cx).value().to_string())
        });
        assert_eq!(
            typed.as_deref(),
            Some("check this"),
            "the keystrokes reach the box"
        );
        // Ctrl+Enter saves — the page's binding, the composer's handler,
        // the store.
        cx.simulate_keystrokes("ctrl-enter");
        settle(cx);
        let stored = cx.update(|_window, cx| screen.read(cx).comments.clone());
        assert_eq!(stored.len(), 1, "Ctrl+Enter saved the comment");
        assert_eq!(
            stored[0].text, "check this",
            "the saved text is the typed text"
        );
        assert_eq!(stored[0].start, 10);
        assert_eq!(stored[0].end, 10);
        let draft_gone = cx.update(|_window, cx| screen.read(cx).draft.is_none());
        assert!(draft_gone, "the composer closed after the save");
        assert!(
            cx.debug_bounds("comment-card").is_some(),
            "the card renders in place of the composer"
        );
    }

    /// The reviewer's exact complaint as a test: write a comment, close
    /// the app, reopen the same review — the comment must be back. The
    /// comments file is injected so the test never touches the
    /// machine's real data directory; the file's derivation is tested
    /// in `comments`.
    #[gpui_kit::test]
    fn a_comment_survives_closing_and_reopening_the_review(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("comments.json");
        let display = chunk_display::fixtures::display_patch();
        let first = chunk_display::fixtures::chunk_patch(10, "TEN");
        let second = chunk_display::fixtures::chunk_patch(100, "HUNDRED");

        // The first session: the comment is saved — and it lands on disk.
        let (screen, cx) = review_over(
            cx,
            DiffMode::Unified,
            &display,
            &[first.clone(), second.clone()],
        );
        screen.update(cx, |screen, _| screen.comment_path = Some(file.clone()));
        screen.update(cx, |screen, cx| {
            screen.save_comment(
                "f.txt".to_owned(),
                DiffSide::Modified,
                10,
                10,
                "check this",
                cx,
            );
        });
        let written = cx.update(|_window, _cx| {
            std::fs::read_to_string(&file).expect("the save wrote the file")
        });
        assert!(
            written.contains("check this"),
            "the comment is on disk: {written}"
        );

        // The second session: a fresh screen over the same file reads
        // the store back.
        let (screen, cx) = review_over(cx, DiffMode::Unified, &display, &[first, second]);
        screen.update(cx, |screen, _| screen.comment_path = Some(file));
        screen.update(cx, |screen, _| screen.read_stored_comments());
        let loaded = cx.update(|_window, cx| screen.read(cx).comments.clone());
        assert_eq!(loaded.len(), 1, "the reopened review carries the comment");
        assert_eq!(loaded[0].path, "f.txt");
        assert_eq!(loaded[0].side, DiffSide::Modified);
        assert_eq!(loaded[0].start, 10);
        assert_eq!(loaded[0].end, 10);
        assert_eq!(loaded[0].text, "check this");
    }
}
