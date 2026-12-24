//! The session side of the review screen: the worker dispatch and its
//! outcome, the progress drain that feeds the status bar, the repo
//! watcher that raises the outdated banner, regenerate/resplit, the
//! banner's stage-all re-split, and the diff-mode policy.

use futures::StreamExt as _;
use gpui_kit::{Context, WeakEntity};
use rediff_core::observer::SplitEvent;

use crate::{
    app::{self, RediffApp, Toast},
    autodownload::Notice,
    discussion_cache, reviews_cache,
    settings::DiffModePref,
    worker::{self, CancelToken, Outcome, ReviewProgress},
};

use super::ReviewScreen;

impl ReviewScreen {
    /// Dispatch the review job and wait for it on this screen. `false`
    /// when the worker is gone — the caller then unwinds the page's stack
    /// transition itself. The worker holds the project's splitters;
    /// the screen only names the target.
    ///
    /// Every review splits at once — the page stands on the diff from
    /// its open. A pull-request review's first open rides the
    /// conversation's and the reviews' cache reads and fetches beside
    /// the split: the header's verdict badge reads them on every page.
    /// With the tabs stood up ([`TABS_STAND`](super::TABS_STAND)) the
    /// conversation stands first instead and nothing is split — the
    /// review job waits for the Diff tab's click. Every later open — a
    /// re-split, a retry, the base's fetch — splits at once.
    pub fn start(&mut self, cx: &mut Context<Self>) -> bool {
        self.generation += 1;
        // The stored comments of this review, read back once its identity
        // is known. The page still shows the spinner — the comments ride
        // the first render of the diff.
        self.load_stored_comments();
        if self.is_pr_review() && !self.split_started {
            // The conversation and the reviews ride the first open
            // either way: the cache stands the last fetched answer up at
            // once, the fetch rides behind it and replaces it when it
            // lands. The header's verdict badge reads them on every
            // page, whatever the tabs carry.
            self.load_cached_discussion(discussion_cache::default_dir().as_deref());
            self.fetch_discussion(cx);
            self.load_cached_reviews(reviews_cache::default_dir().as_deref());
            self.fetch_reviews(cx);
            if super::TABS_STAND {
                // The tabs stand: the conversation stands first — the
                // split waits for the reviewer's Diff tab.
                cx.notify();
                return true;
            }
            // The tabs stand down: the page stands on the diff — the
            // split dispatches at once, like every other review's.
            self.split_started = true;
        }
        self.dispatch_review(cx)
    }

    /// Send the review job and stand the dispatch up: the spinner takes
    /// the page on its fun line, the progress drain feeds the status
    /// bar's split entry — the bar is what says what runs — the notice
    /// drain reports the auto-download's installs, and the outcome lands
    /// through the generation guard. `false` when the worker is gone —
    /// the caller toasts and unwinds.
    fn dispatch_review(&mut self, cx: &mut Context<Self>) -> bool {
        let generation = self.generation;
        let (progress_tx, progress_rx) = futures::channel::mpsc::unbounded();
        let (notices_tx, notices_rx) = futures::channel::mpsc::unbounded();
        let (tx, rx) = futures::channel::oneshot::channel();
        let cancel = CancelToken::new();
        if !self.worker.send(worker::Job::Review {
            target: self.target.clone(),
            reply: tx,
            progress: progress_tx,
            notices: notices_tx,
            cancel: cancel.clone(),
        }) {
            return false;
        }
        self.cancel = Some(cancel);
        self.begin_dispatch(generation, rx, progress_rx, notices_rx, cx);
        true
    }

    /// The deferred split: a pull-request review's Diff tab calls for
    /// the diff, and the review job rides then. The cache answers when
    /// the split has run before. A split already running or run stands;
    /// every other review splits at once through [`start`](Self::start).
    /// With [`TABS_STAND`](super::TABS_STAND) down the open dispatches
    /// the split itself, so the call stands idle — it rides for the tab
    /// bar's click alone.
    pub(super) fn ensure_split(&mut self, cx: &mut Context<Self>) {
        if !self.is_pr_review() || self.split_started {
            return;
        }
        self.split_started = true;
        if !self.dispatch_review(cx) {
            crate::app::toast(
                self.weak.as_ref(),
                Toast::Error,
                "the review worker is gone — restart the app",
                cx,
            );
        }
    }

    /// Submit the re-generate dialog: the trimmed comment — when there is
    /// one — steers the regrouping through the splitter's retained
    /// history; empty means a plain re-run. The dialog's context mode
    /// rides along as a one-time override of the configured mode — this
    /// split alone; the config file is never touched. The job carries the
    /// running generation: a branch switch supersedes it, and its
    /// outcome installs like any review's.
    pub(super) fn submit_reprompt(
        &mut self,
        input: &gpui_kit::Entity<gpui_kit::component::input::InputState>,
        cx: &mut Context<Self>,
    ) {
        // A dispatch already running speaks for itself; a second submit
        // would queue a job whose reply the worker's latest-wins drain
        // drops.
        if self.loading {
            return;
        }
        let comment = input.read(cx).value().trim().to_owned();
        let comment = if comment.is_empty() {
            None
        } else {
            Some(comment)
        };
        let context_mode = self.regen_context_mode.unwrap_or_default();
        let generation = self.generation;
        let (progress_tx, progress_rx) = futures::channel::mpsc::unbounded();
        let (notices_tx, notices_rx) = futures::channel::mpsc::unbounded();
        let (tx, rx) = futures::channel::oneshot::channel();
        let cancel = CancelToken::new();
        if !self.worker.send(worker::Job::Regenerate {
            target: self.target.clone(),
            comment,
            context_mode,
            reply: tx,
            progress: progress_tx,
            notices: notices_tx,
            cancel: cancel.clone(),
        }) {
            crate::app::toast(
                self.weak.as_ref(),
                Toast::Error,
                "the review was lost — try again",
                cx,
            );
            return;
        }
        self.cancel = Some(cancel);
        self.begin_dispatch(generation, rx, progress_rx, notices_rx, cx);
    }

    /// The outdated banner's re-split button: run the full review flow
    /// again over the target. The banner goes with the click; a re-split
    /// that fails leaves the old result on screen, and the next watcher
    /// tick raises the banner again — the repository has not moved back.
    pub(super) fn resplit(&mut self, cx: &mut Context<Self>) {
        self.outdated = false;
        if !self.start(cx) {
            // The worker is gone — nothing can re-split: put the banner
            // back rather than show the stale diff as current.
            self.outdated = true;
            crate::app::toast(
                self.weak.as_ref(),
                Toast::Error,
                "the review worker is gone — restart the app",
                cx,
            );
        }
        cx.notify();
    }

    /// The outdated banner's stage-all button — the staged review alone
    /// carries it: `git add -A` through the worker, then the re-split —
    /// the leftovers outside the index land in the index, and the fresh
    /// split reads them. The status bar's entry stands from the click
    /// through the answer; a failed stage leaves the banner standing and
    /// toasts the trouble.
    pub(super) fn stage_all_and_resplit(&mut self, cx: &mut Context<Self>) {
        // One stage at a time: a second click while one runs stands
        // down with the button — see [`staging`](Self::staging).
        if self.staging {
            return;
        }
        self.staging = true;
        let repo = self.repo_root.clone();
        crate::app::busy(
            self.weak.as_ref(),
            app::BUSY_STAGE_ALL,
            Some("Staging changes…"),
            cx,
        );
        let (tx, rx) = futures::channel::oneshot::channel();
        if !self.worker.send(worker::Job::StageAll { repo, reply: tx }) {
            self.staging = false;
            crate::app::busy(self.weak.as_ref(), app::BUSY_STAGE_ALL, None, cx);
            crate::app::toast(
                self.weak.as_ref(),
                Toast::Error,
                "the review worker is gone — restart the app",
                cx,
            );
            return;
        }
        // The root's handle rides along: should the screen go
        // mid-stage, the bar's entry still owes its ending word.
        let weak_root = self.weak.clone();
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let outcome = rx.await.ok();
            match this.upgrade() {
                Some(screen) => {
                    screen.update(cx, |screen, cx| {
                        screen.staging = false;
                        crate::app::busy(screen.weak.as_ref(), app::BUSY_STAGE_ALL, None, cx);
                        match outcome {
                            Some(Outcome::Staged(Ok(()))) => {
                                crate::app::toast(
                                    screen.weak.as_ref(),
                                    Toast::Success,
                                    "Staged the changes into the index",
                                    cx,
                                );
                                // The leftovers stand in the index: the
                                // re-split reads them.
                                screen.resplit(cx);
                            }
                            Some(Outcome::Staged(Err(err))) => {
                                crate::app::toast(
                                    screen.weak.as_ref(),
                                    Toast::Error,
                                    format!("cannot stage the changes: {err}"),
                                    cx,
                                );
                            }
                            // The job was dropped (a newer one took over)
                            // or the worker went away mid-job: nothing
                            // landed.
                            _ => {
                                crate::app::toast(
                                    screen.weak.as_ref(),
                                    Toast::Error,
                                    "the stage-all job was lost — try again",
                                    cx,
                                );
                            }
                        }
                    });
                }
                None => {
                    // The screen is gone: the bar's entry still owes its
                    // ending word.
                    crate::app::busy(weak_root.as_ref(), app::BUSY_STAGE_ALL, None, cx);
                }
            }
        })
        .detach();
    }

    /// The error pane's retry: re-run the review flow over the same
    /// target.
    pub(super) fn retry(&mut self, cx: &mut Context<Self>) {
        if !self.start(cx) {
            // The worker is gone: the pane stays up with the reason
            // rather than falling through to an empty state.
            self.failed = Some("the review worker is gone — restart the app".to_owned());
            cx.notify();
        }
    }

    /// The blocked pane's fetch button: `git fetch origin <base>`
    /// through the worker — the base branch's latest commits land,
    /// and the review re-runs on them at once. One fetch stands at a
    /// time: a second click while the first runs would queue a
    /// duplicate. The status bar carries the fetch from its start to
    /// its end. A fetch that fails toasts its complaint and leaves
    /// the pane standing — the button stays for another try.
    /// Crate-visible: the root's status-bar test fetches through it.
    pub(crate) fn fetch_base(&mut self, cx: &mut Context<Self>) {
        // One fetch at a time: the button stands down until the
        // answer lands.
        if self.base_fetching {
            return;
        }
        let Some((_, base)) = self.blocked.clone() else {
            return;
        };
        self.base_fetching = true;
        crate::app::busy(
            self.weak.as_ref(),
            app::BUSY_BASE_FETCH,
            Some("Fetching the base branch…"),
            cx,
        );
        cx.notify();
        let repo = self.repo_root.clone();
        let (tx, rx) = futures::channel::oneshot::channel();
        if !self.worker.send(worker::Job::FetchPrBase {
            repo,
            base,
            reply: tx,
        }) {
            self.base_fetching = false;
            crate::app::busy(self.weak.as_ref(), app::BUSY_BASE_FETCH, None, cx);
            crate::app::toast(
                self.weak.as_ref(),
                Toast::Error,
                "the review worker is gone — restart the app",
                cx,
            );
            return;
        }
        // The root's handle rides the fetch: should the page go before
        // the answer lands, the status bar's entry still clears.
        let root = self.weak.clone();
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let outcome = rx.await.ok();
            match this.upgrade() {
                Some(screen) => {
                    screen.update(cx, |screen, cx| {
                        // The fetch's business ends with the answer,
                        // whatever the answer was.
                        crate::app::busy(screen.weak.as_ref(), app::BUSY_BASE_FETCH, None, cx);
                        screen.base_fetching = false;
                        match outcome {
                            // The base landed: the review re-runs on it —
                            // the pane goes with the dispatch. A worker
                            // gone in between leaves the pane standing.
                            Some(Outcome::Fetched(Ok(()))) => {
                                if !screen.start(cx) {
                                    crate::app::toast(
                                        screen.weak.as_ref(),
                                        Toast::Error,
                                        "the review worker is gone — restart the app",
                                        cx,
                                    );
                                }
                            }
                            Some(Outcome::Fetched(Err(err))) => {
                                crate::app::toast(
                                    screen.weak.as_ref(),
                                    Toast::Error,
                                    format!("cannot fetch the base branch: {err}"),
                                    cx,
                                );
                            }
                            // The job was dropped or the worker went away
                            // mid-fetch: nothing landed.
                            _ => {
                                crate::app::toast(
                                    screen.weak.as_ref(),
                                    Toast::Error,
                                    "the base-branch fetch was lost — try again",
                                    cx,
                                );
                            }
                        }
                    });
                }
                None => {
                    // The page is gone: the bar's entry clears
                    // through the root.
                    crate::app::busy(root.as_ref(), app::BUSY_BASE_FETCH, None, cx);
                }
            }
        })
        .detach();
    }

    /// A dispatch is on its way: the spinner takes the page on its fun
    /// line, the progress drain feeds the status bar's split entry — the
    /// bar is what says what runs — the notice drain reports the
    /// auto-download's installs, and the outcome lands through the
    /// generation guard.
    fn begin_dispatch(
        &mut self,
        generation: u64,
        rx: futures::channel::oneshot::Receiver<Outcome>,
        progress: futures::channel::mpsc::UnboundedReceiver<ReviewProgress>,
        notices: futures::channel::mpsc::UnboundedReceiver<Notice>,
        cx: &mut Context<Self>,
    ) {
        self.loading = true;
        self.failed = None;
        // The block — if one stood — goes with the new dispatch: its
        // fetch either landed or is about to be asked for again.
        self.blocked = None;
        // The pane stands on a fresh mood; the status bar carries the
        // dispatch's phases as they arrive.
        self.loading_mood = crate::app::fun_line();
        // A previous dispatch's download could have been orphaned —
        // its job dropped by the drain, its notice channel dead with
        // it — and the bar's entry never got its ending word. Start
        // clean: this dispatch's downloads set their own. The split
        // entry starts clean the same way: this dispatch's events set
        // their own, the first word standing until they do.
        crate::app::busy(self.weak.as_ref(), app::BUSY_LSP_DOWNLOADS, None, cx);
        crate::app::busy(self.weak.as_ref(), app::BUSY_SPLIT, Some("Reviewing…"), cx);
        cx.notify();
        Self::drain_progress(progress, generation, self.weak.clone(), cx);
        Self::drain_notices(notices, self.weak.clone(), cx);
        // The root's handle rides the outcome: should the page go
        // before the answer lands, the bar's split entry still clears.
        let root = self.weak.clone();
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let outcome = rx.await.ok();
            match this.upgrade() {
                Some(screen) => {
                    screen.update(cx, |screen, cx| {
                        screen.on_review_outcome(generation, outcome, cx);
                    });
                }
                None => {
                    // The page is gone: the dispatch's business ends
                    // anyway — the bar's split entry clears through
                    // the root.
                    crate::app::busy(root.as_ref(), app::BUSY_SPLIT, None, cx);
                }
            }
        })
        .detach();
    }

    /// Drain a dispatch's progress channel into the status bar's split
    /// entry — the bar is the source of truth of what runs: every phase
    /// lands on it — until the dispatch is superseded (then the drain
    /// stops, leaving the entry to the dispatch that stands) or the
    /// screen dies (the entry clearing with it, the root's handle
    /// riding along for exactly that). The generation stamp is the same
    /// one the outcome carries — a stale dispatch's events are not this
    /// screen's business.
    fn drain_progress(
        mut progress: futures::channel::mpsc::UnboundedReceiver<ReviewProgress>,
        generation: u64,
        weak_root: Option<WeakEntity<RediffApp>>,
        cx: &Context<Self>,
    ) {
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            while let Some(event) = progress.next().await {
                let Some(screen) = this.upgrade() else {
                    // The page is gone: the bar's split entry is
                    // still this drain's to manage — it clears.
                    crate::app::busy(weak_root.as_ref(), app::BUSY_SPLIT, None, cx);
                    break;
                };
                let live = screen.update(cx, |screen, cx| {
                    if screen.generation != generation {
                        return false;
                    }
                    // The split finished: the bar's entry goes — the
                    // outcome lands right behind it. Until then, the
                    // bar carries the dispatch's stages.
                    if matches!(event, ReviewProgress::Split(SplitEvent::Completed)) {
                        crate::app::busy(screen.weak.as_ref(), app::BUSY_SPLIT, None, cx);
                    } else if let Some(line) = super::view::progress_status_line(Some(&event)) {
                        crate::app::busy(screen.weak.as_ref(), app::BUSY_SPLIT, Some(&line), cx);
                    }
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

    /// Drain a dispatch's notice channel into the status bar and
    /// toasts: the language-server auto-download reports its installs
    /// here — the download under way stands on the bar (`Busy`, no
    /// toast), its ending takes the bar's entry down and toasts (errors
    /// stick with the Copy action, infos fade). The root's handle rides
    /// along: a screen that died mid-download still owes the bar its
    /// ending word — the toast would land on a page nobody sees, and
    /// only the bar's entry is managed on. No generation guard: a
    /// superseded job's sender drops with the job, ending its drain on
    /// its own, and a toast is transient by nature.
    fn drain_notices(
        mut notices: futures::channel::mpsc::UnboundedReceiver<Notice>,
        weak_root: Option<WeakEntity<RediffApp>>,
        cx: &Context<Self>,
    ) {
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            while let Some(notice) = notices.next().await {
                match this.upgrade() {
                    Some(screen) => {
                        screen.update(cx, |screen, cx| match notice {
                            // Activity under way: the bar carries it —
                            // no toast, the bar says it.
                            Notice::Busy(text) => {
                                crate::app::busy(
                                    screen.weak.as_ref(),
                                    app::BUSY_LSP_DOWNLOADS,
                                    Some(&text),
                                    cx,
                                );
                            }
                            // The install ended: the bar's entry goes,
                            // and the ending toasts.
                            notice => {
                                crate::app::busy(
                                    screen.weak.as_ref(),
                                    app::BUSY_LSP_DOWNLOADS,
                                    None,
                                    cx,
                                );
                                let (toast, message) = if notice.is_error() {
                                    (Toast::Error, notice.message())
                                } else {
                                    (Toast::Info, notice.message())
                                };
                                crate::app::toast(screen.weak.as_ref(), toast, message, cx);
                            }
                        });
                    }
                    None => {
                        // The screen is gone: the bar's entry is still
                        // this notice's to manage — Busy stands it up,
                        // the ending takes it down.
                        if let Notice::Busy(text) = &notice {
                            crate::app::busy(
                                weak_root.as_ref(),
                                app::BUSY_LSP_DOWNLOADS,
                                Some(text.as_str()),
                                cx,
                            );
                        } else {
                            crate::app::busy(weak_root.as_ref(), app::BUSY_LSP_DOWNLOADS, None, cx);
                        }
                    }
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
        // Stale results are ignored: a newer branch took over — and the
        // newer dispatch owns the bar's split entry, so the stale
        // outcome leaves it alone.
        if generation != self.generation {
            return;
        }
        // The dispatch is over: the bar's split entry goes, whatever
        // the answer was — and wherever the page stands.
        crate::app::busy(self.weak.as_ref(), app::BUSY_SPLIT, None, cx);
        // The reviewer left the page mid-flight — a newer review took the
        // stack, or this one was abandoned. Its reply was either dropped
        // by the worker's latest-wins drain or belongs to a screen nobody
        // sees: applying it would mutate a hidden page and toast over
        // whatever is showing. Stay quiet.
        if !self.is_current_page(cx) {
            return;
        }
        self.loading = false;
        // The dispatch is over — its cancel token has no further use.
        self.cancel = None;
        match outcome {
            Some(Outcome::Review(Ok(result))) => {
                // The chunks ride back whole-file already.
                self.chunks = Some(result.chunks);
                // The watcher baselines on the state this result was
                // fetched from; a previous banner — raised for the split
                // this one replaces — goes with it.
                self.fingerprint = result.fingerprint;
                self.leftover_baseline = result.leftovers;
                self.outdated = false;
                // The selection lands on the first chunk the Tests filter
                // shows — chunk 0 may be filtered out.
                let visible = self.visible_chunk_indices(cx);
                self.selected_chunk = visible.first().copied().unwrap_or(0);
                self.install_chunk(cx);
                // The split is new: judge the stored comments against it —
                // lines that moved or read differently mark their comments
                // outdated.
                self.refresh_comment_outdated(cx);
            }
            Some(Outcome::Review(Err(err))) => {
                // The failure pane carries the message with its retry;
                // the toast is the app-wide surface for it — copyable,
                // fading.
                self.failed = Some(err.clone());
                crate::app::toast(self.weak.as_ref(), Toast::Error, err, cx);
            }
            Some(Outcome::ReviewBlocked { message, base }) => {
                // The block is recoverable in-app: the pane stands
                // with the fetch button — the reviewer's decision,
                // made on the spot — and the toast is the app-wide
                // surface for the message, the same as any failure.
                self.blocked = Some((message.clone(), base));
                crate::app::toast(self.weak.as_ref(), Toast::Error, message, cx);
            }
            _ => {
                self.failed = Some("the review was lost — try again".to_owned());
                crate::app::toast(
                    self.weak.as_ref(),
                    Toast::Error,
                    "the review was lost — try again",
                    cx,
                );
            }
        }
        cx.notify();
    }

    // ------------------------------------------------------------------
    // The repo watcher
    // ------------------------------------------------------------------

    /// The watcher loop: every
    /// [`REPO_WATCH_INTERVAL`](worker::REPO_WATCH_INTERVAL) it asks the
    /// worker for the target's current fingerprint and lets
    /// [`watch_tick`](Self::watch_tick) judge the answer.
    pub(super) fn spawn_repo_watch(cx: &Context<Self>) {
        crate::screens::spawn_repo_watch(cx, |screen, cx| {
            // Worth watching only while the page shows: a covered page
            // (the reviewer left for the picker or Settings) has nothing
            // to keep current.
            if screen.is_current_page(cx) {
                screen.watch_tick(cx);
            }
        });
    }

    /// One watcher tick: ask for the target's current repo state when
    /// there is something to compare — no dispatch running, no banner
    /// already up, a baseline to compare against — and let
    /// [`watch_verdict`] judge the answer: the index moved, or files
    /// stand outside the index that the split never baselined. A git
    /// failure keeps quiet: the next tick asks again.
    fn watch_tick(&self, cx: &Context<Self>) {
        // A running dispatch speaks for itself, and a raised banner
        // stands until the reviewer acts on it.
        if self.loading || self.outdated || self.fingerprint.is_none() {
            return;
        }
        let repo = self.repo_root.clone();
        let generation = self.generation;
        let (tx, rx) = futures::channel::oneshot::channel();
        if !self.worker.send(worker::Job::RepoFingerprint {
            repo,
            target: self.target.clone(),
            reply: tx,
        }) {
            return;
        }
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let outcome = rx.await.ok();
            if let Some(screen) = this.upgrade() {
                screen.update(cx, |screen, cx| {
                    // A newer dispatch took over: its own baseline
                    // decides from here on.
                    if generation != screen.generation {
                        return;
                    }
                    let Some(Outcome::Fingerprint(Ok(state))) = outcome else {
                        // A git failure or a lost reply keeps quiet —
                        // the next tick asks again.
                        return;
                    };
                    // Compare against the baselines as they stand when
                    // the answer lands: a result that re-baselined
                    // meanwhile has already spoken for itself.
                    if let Some((staged_moved, leftovers)) = watch_verdict(
                        screen.fingerprint.as_deref(),
                        state.fingerprint.as_deref(),
                        screen.leftover_baseline,
                        state.leftovers,
                    ) {
                        screen.staged_moved = staged_moved;
                        screen.leftovers = leftovers;
                        screen.outdated = true;
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    /// The root's PR watcher raised a head move for the request this
    /// page reviews: commits were pushed to it since the split ran —
    /// the diff on screen is outdated exactly like the repo-side move
    /// is, and the banner's re-split fetches the fresh head and re-runs
    /// the review on it. A banner already standing needs no second; a
    /// target that is no pull request has no head to move.
    pub fn note_pr_head_moved(&mut self, cx: &mut Context<Self>) {
        if self.pr_number().is_none() || self.outdated {
            return;
        }
        self.outdated = true;
        cx.notify();
    }

    /// Whether this screen is the page on top of the navigation stack:
    /// the watcher only queries for the page actually showing it.
    fn is_current_page(&self, cx: &Context<Self>) -> bool {
        self.stack
            .read(cx)
            .current()
            .is_some_and(|view| view.entity_id() == cx.entity_id())
    }

    // ------------------------------------------------------------------
    // The diff-mode policy
    // ------------------------------------------------------------------

    /// Apply a diff mode to the retained state — called when the setting
    /// changed in Settings while this page was covered.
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
    /// now: the sidebar's layout dropdown lands it on click; the explicit
    /// styles never need it.
    pub fn dynamic_diff_mode(&self, cx: &gpui_kit::App) -> gpui_kit::component::diff::DiffMode {
        super::resolve_diff_style(DiffModePref::Dynamic, self.diff_state.read(cx).files())
    }
}

/// Judge a watcher tick's answer against the baselines the split ran
/// on: `Some` when the banner stands, carrying what it carries —
/// whether the index moved and how many files stand outside it.
///
/// The banner stands on two kinds of news, and the escapes ride on
/// them: the index moved — the split is outdated, the re-split reads
/// the fresh index — or files stand outside the index that the split
/// never baselined: leftovers appeared or changed since it ran, while
/// some still stand, so there is something for the stage-all escape to
/// fold in. Leftovers that emptied away are no news — nothing stands
/// outside the index to fold in — and a baseline or a read that failed
/// keeps its dimension quiet.
pub(super) fn watch_verdict(
    staged_baseline: Option<&str>,
    staged_now: Option<&str>,
    leftover_baseline: Option<usize>,
    leftover_now: Option<usize>,
) -> Option<(bool, usize)> {
    // The index moved: the digest disagrees with the baseline — a read
    // that answers `None` against a standing baseline counts as the
    // move it is.
    let staged_moved = staged_baseline != staged_now;
    // Files stand outside the index that the split did not baseline:
    // the count moved away from the baseline while some still stand.
    let leftovers_stood = match (leftover_baseline, leftover_now) {
        (Some(baseline), Some(now)) => now > 0 && now != baseline,
        _ => false,
    };
    if staged_moved || leftovers_stood {
        Some((staged_moved, leftover_now.unwrap_or(0)))
    } else {
        None
    }
}
