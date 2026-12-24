//! The session side of the review screen: the session's standing
//! state, the worker dispatch and its outcome, the progress drain that
//! feeds the status bar, the repo watcher that raises the outdated
//! banner, regenerate/resplit, the banner's stage-all re-split, and the
//! diff-mode policy.

use std::rc::Rc;

use futures::StreamExt as _;
use gpui_kit::{Context, WeakEntity};
use rediff_core::{config::ContextMode, github::PullRequestUpdate, observer::SplitEvent};

use crate::{
    activity::{self, Activity},
    app::{RediffApp, Toast},
    autodownload::Notice,
    cache, dispatch,
    settings::DiffModePref,
    watcher,
    worker::{self, CancelToken, Outcome, ReviewProgress},
};

use super::ReviewScreen;

/// The session's standing state: the dispatch's identity and the page's
/// working state — the spinner and its mood, the failure and block
/// panes, the in-flight fetches and the stage, the split's first stand,
/// and the regenerate dialog's mode. Every access rides its interface —
/// the snapshots read, the operations write — and the dispatch's own
/// machinery (the worker's jobs, the drains, the toasts) stays the
/// screen's.
// The bools are the page's own working flags: the spinner, the base
// fetch's in-flight stand, the stage's in-flight stand, and the split's
// first stand — one bool apiece, the same shape the review screen's
// flags ride.
#[expect(clippy::struct_excessive_bools)]
pub(super) struct Session {
    /// Stamps the dispatched job; a superseded result is ignored.
    generation: u64,
    /// The running dispatch's cancel token: the CANCEL button and ESC
    /// fire it, the worker aborts the split with it. `None` outside a
    /// dispatch.
    cancel: Option<CancelToken>,
    /// The loading state takes the page while a dispatch runs. Read
    /// from outside (the Project screen's duplicate-click guard).
    loading: bool,
    /// A failed dispatch's message: the center pane renders it with a
    /// retry instead of falling through to an empty state. Mutually
    /// exclusive with `loading` — a dispatch in flight clears it.
    failed: Option<String>,
    /// A review blocked on a base branch the checkout has not fully
    /// fetched: the message and the branch's name. The center pane
    /// stands with the fetch button instead of a dead end — the
    /// reviewer's decision, made in-app — and the review re-runs on
    /// what the fetch lands. Mutually exclusive with `loading` and
    /// `failed` — a dispatch in flight clears both.
    blocked: Option<(String, String)>,
    /// The blocked pane's fetch is in flight: the button stands down
    /// until the answer lands — a second click would queue a
    /// duplicate fetch and a duplicate re-review.
    base_fetching: bool,
    /// A stage-all (`git add -A`) is in flight from the outdated
    /// banner: the button stands down until the answer lands, and a
    /// second click cannot queue a duplicate job — a superseded job's
    /// dropped reply would surface as a spurious complaint.
    staging: bool,
    /// The loading pane's fun line: picked when a dispatch starts,
    /// stood by the pane while it runs — the status bar carries the
    /// dispatch's phases; the bar is the source of truth of what runs,
    /// the pane stands on the mood.
    loading_mood: String,
    /// Whether the review job has been dispatched even once. Every
    /// review dispatches at once through [`start`](super::ReviewScreen::start) — a
    /// pull-request review's first open splits with the rest.
    split_started: bool,
    /// The re-generate dialog's one-time context-mode override: the
    /// dialog's mode rides the split alone; the config file is never
    /// touched. `None` while no dialog stands.
    regen_context_mode: Option<ContextMode>,
}

impl Default for Session {
    fn default() -> Self {
        Self {
            generation: 0,
            cancel: None,
            // The page stands on the spinner from the first paint —
            // the project screen dispatches the job behind it.
            loading: true,
            loading_mood: crate::app::fun_line(),
            failed: None,
            blocked: None,
            base_fetching: false,
            staging: false,
            split_started: false,
            regen_context_mode: None,
        }
    }
}

impl Session {
    // — The dispatch's identity —

    /// The stamp the dispatched job carries.
    pub(super) const fn generation(&self) -> u64 {
        self.generation
    }

    /// A new dispatch takes the stamp: the next generation.
    pub(super) const fn bump_generation(&mut self) -> u64 {
        self.generation += 1;
        self.generation
    }

    /// The cancel button and ESC take the token: fire it, the worker
    /// aborts the split with it.
    pub(super) const fn take_cancel(&mut self) -> Option<CancelToken> {
        self.cancel.take()
    }

    // — The page's working state —

    /// Whether a dispatch is on its way.
    pub(super) const fn loading(&self) -> bool {
        self.loading
    }

    /// The dispatch stands up: the spinner takes the page on a fresh
    /// mood, and the failure and block panes go with it — its fetch
    /// either landed or is about to be asked for again.
    pub(super) fn stand_dispatch(&mut self, cancel: CancelToken) {
        self.cancel = Some(cancel);
        self.loading = true;
        self.failed = None;
        self.blocked = None;
        self.loading_mood = crate::app::fun_line();
    }

    /// The dispatch is over: the spinner comes down, and its cancel
    /// token has no further use.
    pub(super) fn finish_dispatch(&mut self) {
        self.loading = false;
        self.cancel = None;
    }

    /// The loading pane's fun line, as the dispatch stood it.
    pub(super) fn loading_mood(&self) -> &str {
        &self.loading_mood
    }

    /// A failed dispatch's message, standing with its retry.
    pub(super) fn failed(&self) -> Option<&str> {
        self.failed.as_deref()
    }

    /// The failure pane carries the message.
    pub(super) fn note_failure(&mut self, message: String) {
        self.failed = Some(message);
    }

    /// The block's message and branch, standing with the fetch button.
    pub(super) const fn blocked(&self) -> Option<&(String, String)> {
        self.blocked.as_ref()
    }

    /// The block stands with the fetch button — the reviewer's
    /// decision, made in-app.
    pub(super) fn note_blocked(&mut self, message: String, base: String) {
        self.blocked = Some((message, base));
    }

    /// The blocked pane's fetch is in flight.
    pub(super) const fn base_fetching(&self) -> bool {
        self.base_fetching
    }

    /// The fetch stands up — the guard rides the read above: a second
    /// click while one runs would queue a duplicate fetch and
    /// re-review.
    pub(super) const fn stand_base_fetch(&mut self) {
        self.base_fetching = true;
    }

    /// The fetch's in-flight stand comes down, whatever the answer was.
    pub(super) const fn end_base_fetch(&mut self) {
        self.base_fetching = false;
    }

    /// A stage-all is in flight.
    pub(super) const fn staging(&self) -> bool {
        self.staging
    }

    /// The stage stands up: `false` when one is already in flight — a
    /// second click cannot queue a duplicate job.
    pub(super) const fn begin_staging(&mut self) -> bool {
        if self.staging {
            return false;
        }
        self.staging = true;
        true
    }

    /// The stage's in-flight stand comes down, whatever the answer was.
    pub(super) const fn end_staging(&mut self) {
        self.staging = false;
    }

    /// Whether the review job has been dispatched even once.
    pub(super) const fn split_started(&self) -> bool {
        self.split_started
    }

    /// The first dispatch stands the flag: every later open rides the
    /// fetches beside it no more.
    pub(super) const fn note_split_started(&mut self) {
        self.split_started = true;
    }

    /// The regenerate dialog's one-time context-mode override.
    pub(super) const fn regen_context_mode(&self) -> Option<ContextMode> {
        self.regen_context_mode
    }

    /// The dialog's mode lands — a one-time override of the configured
    /// mode; this split alone, the config file is never touched.
    pub(super) const fn set_regen_context_mode(&mut self, mode: Option<ContextMode>) {
        self.regen_context_mode = mode;
    }
}

impl ReviewScreen {
    /// Dispatch the review job and wait for it on this screen. `false`
    /// when the worker is gone — the caller then unwinds the page's stack
    /// transition itself. The worker holds the project's splitters;
    /// the screen only names the target.
    ///
    /// Every review splits at once — the page stands on the diff from
    /// its open. A pull-request review's first open rides the
    /// description's, the reviews', and the threads' fetches beside the
    /// split: the session stands the description's answer (rendered
    /// nowhere on the page) and the sidebar lists the reviews from the
    /// first answer on. Every later open — a re-split, a retry, the
    /// base's fetch — splits at once.
    pub fn start(&mut self, cx: &mut Context<Self>) -> bool {
        self.session.bump_generation();
        // The stored comments of this review, read back once its identity
        // is known. The page still shows the spinner — the comments ride
        // the first render of the diff.
        self.load_stored_comments();
        if self.is_pr_review() && !self.session.split_started() {
            // The description and the reviews ride the first open: the
            // fetches stand their answers up when they land, the poll
            // keeps the threads current from its next tick on, and the
            // watcher's refreshes keep them fresh after.
            self.fetch_discussion(cx);
            self.load_cached_reviews(cache::reviews::default_dir().as_deref(), cx);
            self.fetch_reviews(cx);
            // The review threads ride the open the same way: the cache
            // stands the last fetched answer up, the first fetch rides
            // behind it — and the poll keeps both current from its next
            // tick on.
            self.load_cached_threads(cache::threads::default_dir().as_deref(), cx);
            self.fetch_threads(cx);
            // The checks ride the open the same way: the cache stands
            // the last fetched answer up at once and the fetch replaces
            // it when it lands — the sidebar's Checks section renders
            // them from the first answer on. The runs awaiting approval
            // ride the same fetch: no cache — a waiting run is
            // fleeting — the section's own footing covers the wait.
            self.load_cached_checks(cache::checks::default_dir().as_deref(), cx);
            self.fetch_checks(cx);
            self.session.note_split_started();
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
        let generation = self.session.generation();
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
        self.session.stand_dispatch(cancel);
        self.begin_dispatch(generation, rx, progress_rx, notices_rx, cx);
        true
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
        if self.session.loading() {
            return;
        }
        let comment = input.read(cx).value().trim().to_owned();
        let comment = if comment.is_empty() {
            None
        } else {
            Some(comment)
        };
        let context_mode = self.session.regen_context_mode().unwrap_or_default();
        let generation = self.session.generation();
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
        self.session.stand_dispatch(cancel);
        self.begin_dispatch(generation, rx, progress_rx, notices_rx, cx);
    }

    /// The outdated banner's re-split button: run the full review flow
    /// again over the target. The banner goes with the click; a re-split
    /// that fails leaves the old result on screen, and the next watcher
    /// tick raises the banner again — the repository has not moved back.
    pub(super) fn resplit(&mut self, cx: &mut Context<Self>) {
        self.repo_watch.lower();
        if !self.start(cx) {
            // The worker is gone — nothing can re-split: put the banner
            // back rather than show the stale diff as current.
            self.repo_watch.raise();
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
        // down with the button.
        if !self.session.begin_staging() {
            return;
        }
        let repo = self.repo_root.clone();
        let (tx, rx) = futures::channel::oneshot::channel();
        let weak_root = self.weak.clone();
        let handle = self.worker.clone();
        dispatch::cross(
            cx,
            self,
            weak_root.as_ref(),
            &handle,
            worker::Job::StageAll { repo, reply: tx },
            rx,
            dispatch::Crossing {
                bar: Some((Activity::StageAll, "Staging changes…".to_owned())),
                on_gone: Some(Rc::new(|screen: &mut Self, cx| {
                    screen.session.end_staging();
                    crate::app::toast(
                        screen.weak.as_ref(),
                        Toast::Error,
                        "the review worker is gone — restart the app",
                        cx,
                    );
                })),
                on_outcome: Rc::new(|screen: &mut Self, outcome, cx| {
                    screen.session.end_staging();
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
                }),
            },
        );
    }

    /// The error pane's retry: re-run the review flow over the same
    /// target.
    pub(super) fn retry(&mut self, cx: &mut Context<Self>) {
        if !self.start(cx) {
            // The worker is gone: the pane stays up with the reason
            // rather than falling through to an empty state.
            self.session
                .note_failure("the review worker is gone — restart the app".to_owned());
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
        if self.session.base_fetching() {
            return;
        }
        let Some((_, base)) = self.session.blocked().cloned() else {
            return;
        };
        self.session.stand_base_fetch();
        cx.notify();
        let repo = self.repo_root.clone();
        let (tx, rx) = futures::channel::oneshot::channel();
        let weak_root = self.weak.clone();
        let handle = self.worker.clone();
        dispatch::cross(
            cx,
            self,
            weak_root.as_ref(),
            &handle,
            worker::Job::FetchPrBase {
                repo,
                base,
                reply: tx,
            },
            rx,
            dispatch::Crossing {
                bar: Some((Activity::BaseFetch, "Fetching the base branch…".to_owned())),
                on_gone: Some(Rc::new(|screen: &mut Self, cx| {
                    screen.session.end_base_fetch();
                    crate::app::toast(
                        screen.weak.as_ref(),
                        Toast::Error,
                        "the review worker is gone — restart the app",
                        cx,
                    );
                })),
                on_outcome: Rc::new(|screen: &mut Self, outcome, cx| {
                    // The fetch's business ends with the answer,
                    // whatever the answer was.
                    screen.session.end_base_fetch();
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
                }),
            },
        );
    }

    /// A dispatch is on its way: the spinner takes the page on its fun
    /// line, the progress drain feeds the status bar's split entry — the
    /// bar is what says what runs — the notice drain reports the
    /// auto-download's installs, and the outcome lands through the
    /// generation guard.
    fn begin_dispatch(
        &self,
        generation: u64,
        rx: futures::channel::oneshot::Receiver<Outcome>,
        progress: futures::channel::mpsc::UnboundedReceiver<ReviewProgress>,
        notices: futures::channel::mpsc::UnboundedReceiver<Notice>,
        cx: &mut Context<Self>,
    ) {
        // The state stood by [`stand_dispatch`](Session::stand_dispatch):
        // the spinner takes the page on its fresh mood, the failure and
        // block panes go with the new dispatch. The status bar carries
        // the dispatch's phases as they arrive.
        // A previous dispatch's download could have been orphaned —
        // its job dropped by the drain, its notice channel dead with
        // it — and the bar's entry never got its ending word. Start
        // clean: this dispatch's downloads set their own. The split
        // entry starts clean the same way: this dispatch's events set
        // their own, the first word standing until they do.
        activity::clear(self.weak.as_ref(), Activity::LspDownloads, cx);
        activity::acquire(self.weak.as_ref(), Activity::Split, "Reviewing…", cx);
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
                    activity::clear(root.as_ref(), Activity::Split, cx);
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
                    activity::clear(weak_root.as_ref(), Activity::Split, cx);
                    break;
                };
                let live = screen.update(cx, |screen, cx| {
                    if screen.session.generation() != generation {
                        return false;
                    }
                    // The split finished: the bar's entry goes — the
                    // outcome lands right behind it. Until then, the
                    // bar carries the dispatch's stages.
                    if matches!(event, ReviewProgress::Split(SplitEvent::Completed)) {
                        activity::clear(screen.weak.as_ref(), Activity::Split, cx);
                    } else if let Some(line) = super::view::progress_status_line(Some(&event)) {
                        activity::acquire(screen.weak.as_ref(), Activity::Split, &line, cx);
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
                                activity::acquire(
                                    screen.weak.as_ref(),
                                    Activity::LspDownloads,
                                    &text,
                                    cx,
                                );
                            }
                            // The install ended: the bar's entry goes,
                            // and the ending toasts.
                            notice => {
                                activity::clear(screen.weak.as_ref(), Activity::LspDownloads, cx);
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
                            activity::acquire(weak_root.as_ref(), Activity::LspDownloads, text, cx);
                        } else {
                            activity::clear(weak_root.as_ref(), Activity::LspDownloads, cx);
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
        if generation != self.session.generation() {
            return;
        }
        // The dispatch is over: the bar's split entry goes, whatever
        // the answer was — and wherever the page stands.
        activity::clear(self.weak.as_ref(), Activity::Split, cx);
        // The reviewer left the page mid-flight — a newer review took the
        // stack, or this one was abandoned. Its reply was either dropped
        // by the worker's latest-wins drain or belongs to a screen nobody
        // sees: applying it would mutate a hidden page and toast over
        // whatever is showing. Stay quiet.
        if !self.is_current_page(cx) {
            return;
        }
        self.session.finish_dispatch();
        match outcome {
            Some(Outcome::Review(Ok(result))) => {
                // The chunks ride back whole-file already.
                self.diff_view.set_chunks(Some(result.chunks));
                // The watcher baselines on the state this result was
                // fetched from; a previous banner — raised for the split
                // this one replaces — goes with it.
                self.repo_watch
                    .baseline_from_split(result.fingerprint, result.leftovers);
                // The selection lands on the first chunk the Tests filter
                // shows — chunk 0 may be filtered out.
                let visible = self.visible_chunk_indices(cx);
                self.diff_view
                    .set_selected_chunk(visible.first().copied().unwrap_or(0));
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
                self.session.note_failure(err.clone());
                crate::app::toast(self.weak.as_ref(), Toast::Error, err, cx);
            }
            Some(Outcome::ReviewBlocked { message, base }) => {
                // The block is recoverable in-app: the pane stands
                // with the fetch button — the reviewer's decision,
                // made on the spot — and the toast is the app-wide
                // surface for the message, the same as any failure.
                self.session.note_blocked(message.clone(), base);
                crate::app::toast(self.weak.as_ref(), Toast::Error, message, cx);
            }
            _ => {
                self.session
                    .note_failure("the review was lost — try again".to_owned());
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
    /// [`super::repo_watch::watch_verdict`] judge the answer: the
    /// index moved, or files stand outside the index that the split
    /// never baselined. A git failure keeps quiet: the next tick asks
    /// again.
    fn watch_tick(&self, cx: &Context<Self>) {
        // A running dispatch speaks for itself, and a raised banner
        // stands until the reviewer acts on it.
        if self.session.loading()
            || self.repo_watch.outdated()
            || self.repo_watch.fingerprint().is_none()
        {
            return;
        }
        let repo = self.repo_root.clone();
        let generation = self.session.generation();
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
                    if generation != screen.session.generation() {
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
                    if let Some((staged_moved, leftovers)) = super::repo_watch::watch_verdict(
                        screen.repo_watch.fingerprint(),
                        state.fingerprint.as_deref(),
                        screen.repo_watch.leftover_baseline(),
                        state.leftovers,
                    ) {
                        screen.repo_watch.raise_banner(staged_moved, leftovers);
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    /// The watcher's news as the page's own: only the page on top
    /// reacts, and only to the request it reviews — a head move raises
    /// the outdated banner, an update refreshes the discussion of the
    /// request the page reviews. Crate-visible: the page's own
    /// subscription callback (the review module's constructor) rides it.
    pub(super) fn on_watch_event(&mut self, ev: &watcher::Event, cx: &mut Context<Self>) {
        let watcher::Event::Updates(updates) = ev else {
            return;
        };
        if !self.is_current_page(cx) {
            return;
        }
        for update in updates {
            match update {
                PullRequestUpdate::HeadMoved { number } if self.pr_number() == Some(*number) => {
                    self.note_pr_head_moved(cx);
                }
                PullRequestUpdate::Updated { number } if self.pr_number() == Some(*number) => {
                    self.note_pr_request_updated(cx);
                }
                _ => {}
            }
        }
    }

    /// The watcher raised a head move for the request this
    /// page reviews: commits were pushed to it since the split ran —
    /// the diff on screen is outdated exactly like the repo-side move
    /// is, and the banner's re-split fetches the fresh head and re-runs
    /// the review on it. A banner already standing needs no second; a
    /// target that is no pull request has no head to move.
    pub fn note_pr_head_moved(&mut self, cx: &mut Context<Self>) {
        // The head moved: the Checks section re-reads the fresh
        // commit's checks and the runs awaiting approval on it — the
        // worker resolves the fresh head SHA once for both, so the new
        // commit's answers replace the old ones. A target that is no
        // pull request has no head to move (the fetch guards it
        // itself).
        self.fetch_checks_quiet(cx);
        if self.pr_number().is_none() || self.repo_watch.outdated() {
            return;
        }
        self.repo_watch.raise();
        cx.notify();
    }

    /// Whether this screen is the page on top of the navigation stack:
    /// the watcher only queries for the page actually showing it.
    pub(super) fn is_current_page(&self, cx: &Context<Self>) -> bool {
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
        self.diff_view.set_diff_mode(mode);
        let diff_state = self.diff_view.diff_state();
        diff_state.update(cx, |state, cx| state.set_mode(mode, cx));
    }

    /// The style Dynamic resolves to for the files standing in the state
    /// now: the sidebar's layout dropdown lands it on click; the explicit
    /// styles never need it.
    pub fn dynamic_diff_mode(&self, cx: &gpui_kit::App) -> gpui_kit::component::diff::DiffMode {
        super::resolve_diff_style(
            DiffModePref::Dynamic,
            self.diff_view.diff_state().read(cx).files(),
        )
    }
}
