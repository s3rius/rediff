//! The pull request head's check runs: the fetch and the poll that keep
//! the sidebar's Checks section current, the display-state mapping the
//! rows and badges ride, and the sorting, time formatters, and ANSI
//! stripping they read.
//!
//! Every check GitHub carries on the PR's current head rides one
//! answer — Actions jobs and third-party checks alike (the Checks API's
//! `filter=latest`: the latest attempt per check) — read off the base
//! repository. The fetch stands on the session's open, the feedback
//! poll's cadence, and the head-move alike; the worker resolves the
//! head SHA once for both reads, so a moved head simply re-reads. A
//! failure stands the complaint inline — the section's own, never a
//! toast — and whatever the list held stands.
//!
//! The runs awaiting approval — the fork and first-time-contributor
//! gate — ride a second answer: a waiting run is a workflow run, not a
//! check run, so the Checks API never carries it and the Actions API
//! reads it off the head instead. Their rows stand above the check
//! runs, each over its Approve button; the approval posts, the run
//! leaves the list, and the section re-reads. No cache stands them: a
//! waiting run is fleeting.
//!
//! The re-run controls stand beneath the rows when the head has
//! settled and something went wrong: every check completed and an
//! Actions one failed or was cancelled — a pair re-runs every job of
//! the workflow runs behind those checks, or only their failed ones.
//! GitHub re-runs workflow runs, not checks: the runs stand behind the
//! checks' suites — the chain the log fetch rides — resolved at the
//! press, the re-run posted to each of them.
//!
//! The open's fetch stands the cached answer up at once
//! ([`crate::cache::checks`]) and replaces it when the fresh one lands;
//! the drain drops same-class jobs behind a newer one, so a dropped
//! fetch re-rides once. The open's fetch and the retry's click carry
//! the status bar's entry from their start to their end; the poll and
//! the head-move ride quiet — background reads carry no entry — while
//! the section stands its own wait: the loading row's spinner over its
//! words until an answer stands up.
//!
//! The rows sort by standing first (running, then the ones needing
//! attention, then the settled ones), alphabetical within each group,
//! each over its status icon, its bare name, and its time. The click
//! routes by the check's own data: a completed Actions check carrying
//! a suite opens the log sheet ([`super::check_sheet`]), every other
//! row carrying a page opens it in the browser, and a running Actions
//! row stands inert.

use gpui_kit::{
    Context, Hsla, InteractiveElement as _, WeakEntity,
    component::{
        ActiveTheme as _, Disableable as _, IconName, Sizable as _,
        button::{Button, ButtonVariants as _},
        h_flex,
        scroll::ScrollableElement as _,
        spinner::Spinner,
        v_flex,
    },
    div,
    prelude::*,
};
use rediff_core::github::{CheckRun, PendingWorkflowRun};

use crate::{
    activity::{self, Activity},
    cache, entity, ui, worker,
};

use super::ReviewScreen;

/// The Checks section's standing state: the head's check runs, the
/// runs awaiting approval on it, and the fetches' and the approval's
/// in-flight stands. The section's own footing — the fetches'
/// crossings ride the screen's dispatch machinery.
#[derive(Default)]
pub(super) struct Checks {
    /// The PR head's check runs: `None` until the first fetch lands,
    /// `Some` (possibly empty) after — the section reads the difference
    /// between "never fetched" and "no checks".
    runs: Option<Vec<CheckRun>>,
    /// The last fetch's complaint, standing inline until a fetch lands.
    error: Option<String>,
    /// The checks' fetch — the head's check runs and the runs awaiting
    /// approval on it — is in flight: the poll does not queue behind
    /// it, and a slow API never stacks polls.
    fetching: bool,
    /// The PR head's workflow runs awaiting approval — the fork and
    /// first-time-contributor gate. `None` until the first fetch lands,
    /// `Some` (possibly empty) after: a waiting run is a workflow run,
    /// not a check run, so the section stands its rows above the check
    /// runs, each over its Approve button.
    pending_runs: Option<Vec<PendingWorkflowRun>>,
    /// The last pending-runs fetch's complaint, standing inline until a
    /// fetch lands — the section's own, never a toast.
    pending_runs_error: Option<String>,
    /// The run whose approval is in flight: its row's Approve button
    /// stands the spinner and ignores its click until the answer lands.
    approving_run: Option<u64>,
    /// The re-run in flight: which of the pair the reviewer pressed —
    /// `Some` while one rides, carrying the failed-only mode so the
    /// pressed button stands the spinner and its sibling stands down.
    /// One re-run at a time.
    rerunning: Option<bool>,
}

impl Checks {
    /// The head's check runs, as the last landing stood them.
    pub(super) fn runs(&self) -> Option<&[CheckRun]> {
        self.runs.as_deref()
    }

    /// The last fetch's complaint, standing inline when one does.
    pub(super) fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// A fetch is in flight.
    pub(super) const fn fetching(&self) -> bool {
        self.fetching
    }

    /// The runs awaiting approval, as the last landing stood them.
    pub(super) fn pending_runs(&self) -> Option<&[PendingWorkflowRun]> {
        self.pending_runs.as_deref()
    }

    /// The last pending-runs fetch's complaint, standing inline when
    /// one does.
    pub(super) fn pending_runs_error(&self) -> Option<&str> {
        self.pending_runs_error.as_deref()
    }

    /// The run whose approval is in flight, when one is.
    pub(super) const fn approving_run(&self) -> Option<u64> {
        self.approving_run
    }

    /// A fetch stands up: `false` when one is already in flight — the
    /// poll does not queue behind it, and a slow API never stacks
    /// polls.
    pub(super) const fn begin_fetch(&mut self) -> bool {
        if self.fetching {
            return false;
        }
        self.fetching = true;
        true
    }

    /// The fetch's in-flight stand comes down, whatever the answer was.
    pub(super) const fn end_fetch(&mut self) {
        self.fetching = false;
    }

    /// A cached answer stands up at the open — `false` when an answer
    /// already stands: this session's fetch is fresher than the cache.
    pub(super) fn stand_cached(&mut self, checks: Vec<CheckRun>) -> bool {
        if self.runs.is_some() {
            return false;
        }
        self.runs = Some(checks);
        true
    }

    /// The fetch's answer lands: each read's answer stands over its own
    /// dimension — the runs over the list and the pending runs over
    /// theirs, a failed read's complaint standing inline until the next
    /// fetch lands. The lists stand as they were.
    pub(super) fn land(
        &mut self,
        checks: Result<Vec<CheckRun>, String>,
        pending: Result<Vec<PendingWorkflowRun>, String>,
    ) {
        match checks {
            Ok(checks) => {
                self.runs = Some(checks);
                self.error = None;
            }
            Err(err) => {
                // The complaint stands inline until a fetch lands; the
                // list stands as it was.
                self.error = Some(err);
            }
        }
        match pending {
            Ok(runs) => {
                self.pending_runs = Some(runs);
                self.pending_runs_error = None;
            }
            Err(err) => {
                self.pending_runs_error = Some(err);
            }
        }
    }

    /// An approval stands up: `false` when one is already in flight — a
    /// second click while the first runs would queue a duplicate.
    pub(super) const fn begin_approval(&mut self, run_id: u64) -> bool {
        if self.approving_run.is_some() {
            return false;
        }
        self.approving_run = Some(run_id);
        true
    }

    /// The approval's in-flight stand comes down, whatever the answer
    /// was.
    pub(super) const fn end_approval(&mut self) {
        self.approving_run = None;
    }

    /// The approved run leaves the pending list at once: the approval
    /// landed, and the re-reads replace it.
    pub(super) fn drop_approved_run(&mut self, run_id: u64) {
        if let Some(runs) = self.pending_runs.as_mut() {
            runs.retain(|run| run.id != run_id);
        }
    }

    /// The re-run in flight, when one is: the failed-only mode the
    /// pressed button carries.
    pub(super) const fn rerunning(&self) -> Option<bool> {
        self.rerunning
    }

    /// A re-run stands up: `false` when one is already in flight — a
    /// second press while the first runs would queue a duplicate.
    pub(super) const fn begin_rerun(&mut self, failed_only: bool) -> bool {
        if self.rerunning.is_some() {
            return false;
        }
        self.rerunning = Some(failed_only);
        true
    }

    /// The re-run's in-flight stand comes down, whatever the answer
    /// was.
    pub(super) const fn end_rerun(&mut self) {
        self.rerunning = None;
    }

    /// Whether the re-run controls stand: every check the head carries
    /// has completed — nothing queued or running — no run stands
    /// awaiting approval to start, the fetch stands no complaint, and
    /// at least one failed or cancelled Actions check carries a suite
    /// to re-run behind. The pair answers the reviewer's ask exactly
    /// when the head's CI has settled and something went wrong.
    pub(super) fn rerun_stands(&self) -> bool {
        if self.error.is_some() {
            return false;
        }
        let Some(checks) = self.runs.as_deref() else {
            return false;
        };
        if checks.is_empty()
            || self
                .pending_runs
                .as_deref()
                .is_some_and(|runs| !runs.is_empty())
        {
            return false;
        }
        checks
            .iter()
            .all(|run| run.status.eq_ignore_ascii_case("completed"))
            && !failed_or_cancelled_actions_checks(checks).is_empty()
    }
}

impl ReviewScreen {
    /// The checks' fetch, riding the status bar: the open's fetch and
    /// the retry's click carry the bar's entry from their start to
    /// their end. The poll's tick and the watcher's refreshes ride the
    /// quiet stand — [`fetch_checks_quiet`](Self::fetch_checks_quiet).
    pub(super) fn fetch_checks(&mut self, cx: &mut Context<Self>) {
        self.dispatch_checks(false, cx);
    }

    /// The checks' fetch, quiet: a background read carries no status-bar
    /// entry — the poll's tick and the head-move's refresh ride it. The
    /// section's own footing stands its progress.
    pub(super) fn fetch_checks_quiet(&mut self, cx: &mut Context<Self>) {
        self.dispatch_checks(true, cx);
    }

    /// The checks' fetch's body: the worker reads the pull request's
    /// head's check runs and the runs awaiting approval on it — the
    /// head SHA resolved once for both — and the answer stands up in
    /// the sidebar's Checks section. Guarded — a read already in
    /// flight is not queued behind, and a target that is no pull
    /// request has no checks to read. The landing drops when the
    /// screen's pull request changed meanwhile; each read's failure
    /// stands its own complaint inline — the section's, never a
    /// toast — and whatever the list held stands. The checks' answer
    /// lands in the cache: the next open stands it up at once. The
    /// runs awaiting approval stand without one — a waiting run is
    /// fleeting, approved or settled within the hour, and a cached
    /// stand would outlive it.
    ///
    /// The drain drops same-class jobs behind a newer one — the open's
    /// fetch rides behind the review's dispatch, the sheet's logs behind
    /// the poll's tick — so a dropped job re-rides once: the retry
    /// lands when the worker frees, and the reviewer's wait ends with
    /// the answer rather than the drop.
    fn dispatch_checks(&mut self, quiet: bool, cx: &mut Context<Self>) {
        let Some(number) = self.pr_number() else {
            return;
        };
        if !self.checks.begin_fetch() {
            return;
        }
        if !quiet {
            activity::acquire(self.weak.as_ref(), Activity::Checks, "Fetching checks…", cx);
        }
        let repo = self.repo_root.clone();
        let (tx, rx) = futures::channel::oneshot::channel();
        if !self.worker.send(worker::Job::FetchChecks {
            repo,
            number,
            reply: tx,
        }) {
            self.checks.end_fetch();
            if !quiet {
                activity::clear(self.weak.as_ref(), Activity::Checks, cx);
            }
            return;
        }
        // The fetch stands under way: the section renders with it.
        cx.notify();
        // The root's handle rides the fetch: should the page go before
        // the answer lands, the status bar's entry still clears.
        let root = self.weak.clone();
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let mut outcome = rx.await.ok();
            if outcome.is_none() {
                // The drain dropped the job — re-ride it once: the
                // retry queues behind whatever runs and lands when the
                // worker frees.
                let retry = this.upgrade().and_then(|screen| {
                    screen.update(cx, |screen, _cx| {
                        let (tx, rx) = futures::channel::oneshot::channel();
                        let sent = screen.worker.send(worker::Job::FetchChecks {
                            repo: screen.repo_root.clone(),
                            number,
                            reply: tx,
                        });
                        sent.then_some(rx)
                    })
                });
                if let Some(retry) = retry {
                    outcome = retry.await.ok();
                }
            }
            if let Some(screen) = this.upgrade() {
                screen.update(cx, |screen, cx| {
                    screen.checks.end_fetch();
                    if !quiet {
                        activity::clear(screen.weak.as_ref(), Activity::Checks, cx);
                    }
                    // The staleness guard: the answer stands only for
                    // the pull request it was fetched for — a screen
                    // that moved to another request in the window drops
                    // it whole. No answer at all — the job dropped
                    // twice or the worker went away — stands nothing:
                    // the next tick asks again.
                    if screen.pr_number() == Some(number)
                        && let Some(worker::Outcome::Checks(answer)) = outcome
                    {
                        // The checks' answer stands in the cache:
                        // the next open renders it at once, this
                        // session's fetch replacing it as it
                        // lands. The runs awaiting approval stand
                        // without one — a waiting run is
                        // fleeting.
                        if let Ok(checks) = &answer.checks {
                            cache::checks::store(
                                cache::checks::default_dir().as_deref(),
                                &screen.repo_root,
                                number,
                                checks,
                            );
                            tracing::debug!(
                                "the checks cache stands the fresh answer for pull request #{number} — the next open renders it at once"
                            );
                        }
                        // The answer stands over its own dimensions: the
                        // runs over the list and the pending runs over
                        // theirs; a failed read's complaint stands
                        // inline until the next fetch lands.
                        screen.checks.land(answer.checks, answer.pending);
                    }
                    cx.notify();
                });
            } else if !quiet {
                // The page is gone: the fetch's business ends anyway —
                // the status bar's entry clears through the root.
                activity::clear(root.as_ref(), Activity::Checks, cx);
            }
        })
        .detach();
    }

    /// Stand the cached checks up at the open: the last fetched answer
    /// renders at once and this session's fetch replaces it when it
    /// lands. A miss stands nothing — the section's own footing covers
    /// the wait. An answer already standing outranks the cache: this
    /// session's fetch is fresher than the last one stored.
    pub(super) fn load_cached_checks(
        &mut self,
        dir: Option<&std::path::Path>,
        cx: &mut Context<Self>,
    ) {
        let Some(number) = self.pr_number() else {
            return;
        };
        if self.checks.runs().is_some() {
            return;
        }
        if let Some(checks) = cache::checks::lookup(dir, &self.repo_root, number) {
            tracing::debug!(
                "the checks cache stood up for pull request #{number} — this session's fetch replaces it when it lands"
            );
            self.checks.stand_cached(checks);
            cx.notify();
        } else {
            tracing::debug!(
                "the checks cache holds nothing for pull request #{number} — the fetch stands the section up"
            );
        }
    }

    /// The run's approval: the row's Approve button fires it — the fork
    /// and first-time-contributor gate GitHub sets before a run from a
    /// public fork starts. One approval rides at a time: the in-flight
    /// run's button stands the spinner and ignores its click until the
    /// answer lands. The success stands the removal optimistically — the
    /// run leaves the list at once — toasts, and re-reads the section:
    /// the approved run starts, and its check runs ride the next
    /// fetches. GitHub's refusal toasts too — the reviewer asked for
    /// this one directly, unlike the background reads' standing
    /// complaints.
    pub(super) fn approve_workflow_run(&mut self, run_id: u64, cx: &mut Context<Self>) {
        if !self.checks.begin_approval(run_id) {
            return;
        }
        cx.notify();
        let repo = self.repo_root.clone();
        let (tx, rx) = futures::channel::oneshot::channel();
        if !self.worker.send(worker::Job::ApproveWorkflowRun {
            repo,
            run_id,
            reply: tx,
        }) {
            self.checks.end_approval();
            crate::app::toast(
                self.weak.as_ref(),
                crate::app::Toast::Error,
                "the review worker is gone — restart the app",
                cx,
            );
            cx.notify();
            return;
        }
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let outcome = rx.await.ok();
            if let Some(screen) = this.upgrade() {
                screen.update(cx, |screen, cx| {
                    screen.checks.end_approval();
                    match outcome {
                        Some(worker::Outcome::WorkflowRunApproved(Ok(id))) => {
                            // The run leaves the list at once: the
                            // approval landed, the re-reads replace it.
                            screen.checks.drop_approved_run(id);
                            crate::app::toast(
                                screen.weak.as_ref(),
                                crate::app::Toast::Success,
                                format!("Approved workflow run {id}"),
                                cx,
                            );
                            screen.fetch_checks_quiet(cx);
                        }
                        Some(worker::Outcome::WorkflowRunApproved(Err(err))) => {
                            crate::app::toast(
                                screen.weak.as_ref(),
                                crate::app::Toast::Error,
                                format!("could not approve the workflow run: {err}"),
                                cx,
                            );
                        }
                        // The job was dropped or the worker went away:
                        // the row stands as it was, the next click asks
                        // again.
                        _ => {}
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// The head's failed workflow runs re-run — the pair of buttons
    /// beneath the Checks section's rows fire it. Every job of the
    /// runs behind the failed or cancelled checks starts again
    /// (`failed_only` false), or only their failed jobs (true). One
    /// re-run rides at a time: the pressed button stands the spinner
    /// and its sibling stands down until the answer lands. The success
    /// toasts and re-reads the section — the runs start, and their
    /// fresh checks ride the next fetches; GitHub's refusal toasts too
    /// — the reviewer asked for this directly, unlike the background
    /// reads' standing complaints.
    pub(super) fn rerun_workflow_runs(&mut self, failed_only: bool, cx: &mut Context<Self>) {
        if !self.checks.begin_rerun(failed_only) {
            return;
        }
        // The scope: the failed or cancelled Actions checks' suites —
        // the runs standing behind them are what GitHub re-runs.
        let check_suite_ids: Vec<u64> = self
            .checks
            .runs()
            .into_iter()
            .flat_map(failed_or_cancelled_actions_checks)
            .filter_map(|run| run.check_suite_id)
            .collect();
        if check_suite_ids.is_empty() {
            // No failed or cancelled Actions check stands — the
            // controls never ride this road; stand down rather than
            // ask for nothing.
            self.checks.end_rerun();
            return;
        }
        cx.notify();
        let repo = self.repo_root.clone();
        let (tx, rx) = futures::channel::oneshot::channel();
        if !self.worker.send(worker::Job::RerunWorkflowRuns {
            repo,
            check_suite_ids,
            failed_only,
            reply: tx,
        }) {
            self.checks.end_rerun();
            crate::app::toast(
                self.weak.as_ref(),
                crate::app::Toast::Error,
                "the review worker is gone — restart the app",
                cx,
            );
            cx.notify();
            return;
        }
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let outcome = rx.await.ok();
            if let Some(screen) = this.upgrade() {
                screen.update(cx, |screen, cx| {
                    screen.checks.end_rerun();
                    match outcome {
                        Some(worker::Outcome::WorkflowRerun(Ok(()))) => {
                            crate::app::toast(
                                screen.weak.as_ref(),
                                crate::app::Toast::Success,
                                "Re-run started",
                                cx,
                            );
                            screen.fetch_checks_quiet(cx);
                        }
                        Some(worker::Outcome::WorkflowRerun(Err(err))) => {
                            crate::app::toast(
                                screen.weak.as_ref(),
                                crate::app::Toast::Error,
                                format!("could not re-run the workflow runs: {err}"),
                                cx,
                            );
                        }
                        // The job was dropped or the worker went away:
                        // the section stands as it was, the next press
                        // asks again.
                        _ => {}
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }
}

// ----------------------------------------------------------------------
// The display mapping
// ----------------------------------------------------------------------

/// The state a check's row and badge wear: GitHub's raw status and
/// conclusion folded into the display states the icons name. Unknown
/// spellings degrade to [`CheckDisplay::Unknown`] — the house posture:
/// one unspelled field never rejects the list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CheckDisplay {
    /// queued | waiting | requested | pending — the check has not
    /// started yet.
    Queued,
    /// `in_progress` — the check runs; the row's spinner rides it.
    InProgress,
    /// completed + success.
    Success,
    /// completed + `failure` | `timed_out`.
    Failed,
    /// completed + cancelled.
    Cancelled,
    /// completed + neutral.
    Neutral,
    /// completed + skipped.
    Skipped,
    /// completed + `action_required`.
    ActionRequired,
    /// completed + stale.
    Stale,
    /// Anything unspellable — a status or conclusion GitHub has not
    /// used yet stands here, quiet like the settled states.
    Unknown,
}

impl CheckDisplay {
    /// The sort group the display state belongs to (D4): the running
    /// checks first, then the ones needing attention, then the settled
    /// ones.
    const fn group(self) -> u8 {
        match self {
            Self::Queued | Self::InProgress => 0,
            Self::Failed | Self::ActionRequired => 1,
            Self::Success
            | Self::Cancelled
            | Self::Neutral
            | Self::Skipped
            | Self::Stale
            | Self::Unknown => 2,
        }
    }
}

/// A check run's display state: its raw status and conclusion folded.
#[must_use]
pub(super) fn check_display(run: &CheckRun) -> CheckDisplay {
    display_from(&run.status, run.conclusion.as_deref())
}

/// The display state raw status and conclusion fold into — the sheet's
/// job sections ride the same folding over their own jobs. The running
/// stands first; a completed check folds its conclusion; anything
/// unspellable stands [`CheckDisplay::Unknown`].
#[must_use]
pub(super) fn display_from(status: &str, conclusion: Option<&str>) -> CheckDisplay {
    if spelled(status, &["queued", "waiting", "requested", "pending"]) {
        return CheckDisplay::Queued;
    }
    if status.eq_ignore_ascii_case("in_progress") {
        return CheckDisplay::InProgress;
    }
    if status.eq_ignore_ascii_case("completed") {
        let Some(conclusion) = conclusion.map(str::trim).filter(|c| !c.is_empty()) else {
            return CheckDisplay::Unknown;
        };
        if conclusion.eq_ignore_ascii_case("success") {
            CheckDisplay::Success
        } else if spelled(conclusion, &["failure", "timed_out"]) {
            CheckDisplay::Failed
        } else if conclusion.eq_ignore_ascii_case("cancelled") {
            CheckDisplay::Cancelled
        } else if conclusion.eq_ignore_ascii_case("neutral") {
            CheckDisplay::Neutral
        } else if conclusion.eq_ignore_ascii_case("skipped") {
            CheckDisplay::Skipped
        } else if conclusion.eq_ignore_ascii_case("action_required") {
            CheckDisplay::ActionRequired
        } else if conclusion.eq_ignore_ascii_case("stale") {
            CheckDisplay::Stale
        } else {
            CheckDisplay::Unknown
        }
    } else {
        CheckDisplay::Unknown
    }
}

/// Whether `value` matches one of `spellings`, case and ASCII folded —
/// GitHub's own spellings stand exact, a fresh one degrades quietly.
fn spelled(value: &str, spellings: &[&str]) -> bool {
    spellings
        .iter()
        .any(|spelling| value.eq_ignore_ascii_case(spelling))
}

// ----------------------------------------------------------------------
// The re-run's scope
// ----------------------------------------------------------------------

/// The failed or cancelled Actions checks carrying a suite — the
/// re-run's scope: GitHub re-runs workflow runs, and an Actions job
/// stands behind every suite the Checks API carries one for. Settled
/// successes, running checks, third-party failures, and suite-less
/// rows all stand out — no run rides for them to re-run.
#[must_use]
pub(super) fn failed_or_cancelled_actions_checks(checks: &[CheckRun]) -> Vec<&CheckRun> {
    checks
        .iter()
        .filter(|run| {
            run.app_slug.as_deref() == Some("github-actions")
                && run.check_suite_id.is_some()
                && matches!(
                    check_display(run),
                    CheckDisplay::Failed | CheckDisplay::Cancelled
                )
        })
        .collect()
}

// ----------------------------------------------------------------------
// The sorting and the badges
// ----------------------------------------------------------------------

/// The check runs in the list's reading order (D4): the sort group
/// first — running, then the ones needing attention, then the settled
/// ones — alphabetical by name within each group. Duplicate bare
/// names stand as they are; the order between them is the list's own.
#[must_use]
pub(super) fn sorted_checks(checks: &[CheckRun]) -> Vec<&CheckRun> {
    let mut sorted: Vec<&CheckRun> = checks.iter().collect();
    sorted.sort_by(|a, b| {
        check_display(a)
            .group()
            .cmp(&check_display(b).group())
            .then_with(|| a.name.cmp(&b.name))
    });
    sorted
}

/// One mini-badge of the Checks section's header: a display state
/// present in the list, over how many checks wear it.
#[derive(Debug, Clone, Copy)]
pub(super) struct CheckBadge {
    /// The state the badge wears.
    pub display: CheckDisplay,
    /// How many checks wear it.
    pub count: usize,
}

/// The states' badge order (D5): sort-group order — running, then
/// attention, then settled — each group's states in declaration order.
const BADGE_ORDER: [CheckDisplay; 10] = [
    CheckDisplay::Queued,
    CheckDisplay::InProgress,
    CheckDisplay::Failed,
    CheckDisplay::ActionRequired,
    CheckDisplay::Success,
    CheckDisplay::Cancelled,
    CheckDisplay::Neutral,
    CheckDisplay::Skipped,
    CheckDisplay::Stale,
    CheckDisplay::Unknown,
];

/// The header's mini-badges (D5): one per display state present in the
/// list, in sort-group order; a state no check wears stands no badge.
#[must_use]
pub(super) fn check_badges(checks: &[CheckRun]) -> Vec<CheckBadge> {
    BADGE_ORDER
        .iter()
        .filter_map(|display| {
            let count = checks
                .iter()
                .filter(|run| check_display(run) == *display)
                .count();
            (count > 0).then_some(CheckBadge {
                display: *display,
                count,
            })
        })
        .collect()
}

// ----------------------------------------------------------------------
// The time formatters
// ----------------------------------------------------------------------

/// The row's time text (D3): a completed check carries its total
/// duration (`4m 32s`), a running one the elapsed time so far
/// (`running 3m`); a check missing the stamps the reading needs stands
/// no time — the row simply carries none.
#[must_use]
pub(super) fn check_time_text(run: &CheckRun) -> Option<String> {
    let started = run.started_at.as_deref().and_then(stamp_epoch_secs)?;
    Some(
        run.completed_at
            .as_deref()
            .and_then(stamp_epoch_secs)
            .map_or_else(
                || format_elapsed(elapsed_secs(started)),
                |completed| format_duration((completed - started).max(0).cast_unsigned()),
            ),
    )
}

/// A workflow job's time text for the sheet's section header: the total
/// duration once the job completed and both stamps stand; nothing while
/// the job runs or the stamps are missing.
#[must_use]
pub(super) fn job_time_text(
    started_at: Option<&str>,
    completed_at: Option<&str>,
) -> Option<String> {
    let started = started_at.and_then(stamp_epoch_secs)?;
    let completed = completed_at.and_then(stamp_epoch_secs)?;
    Some(format_duration(
        (completed - started).max(0).cast_unsigned(),
    ))
}

/// A completed check's total duration, compact: `42s` under a minute,
/// `4m 32s` under an hour, `1h 5m` beyond.
fn format_duration(secs: u64) -> String {
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3599 => format!("{}m {:02}s", secs / 60, secs % 60),
        _ => format!("{}h {}m", secs / 3600, (secs % 3600) / 60),
    }
}

/// A running check's elapsed time so far, at the minute's granularity:
/// `running` while it stands under a minute, `running 3m` beyond,
/// `running 1h 5m` past the hour.
fn format_elapsed(secs: u64) -> String {
    match secs {
        0..=59 => "running".to_owned(),
        60..=3599 => format!("running {}m", secs / 60),
        _ => format!("running {}h {}m", secs / 3600, (secs % 3600) / 60),
    }
}

/// The seconds elapsed since an epoch stamp, stood at none for a stamp
/// from the future.
fn elapsed_secs(started: i64) -> u64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs().cast_signed());
    (now - started).max(0).cast_unsigned()
}

/// The stamp's epoch seconds: the ISO 8601 shape both the API's stamps
/// and the runner's log stamps carry — `YYYY-MM-DDTHH:MM:SSZ`, the
/// log's own adding an optional `.fffffffff` fraction ahead of the
/// zone — read as UTC, the same hand-rolled calendar arithmetic the
/// conversation's relative times ride. A stamp that does not carry the
/// shape is `None`, and the reading stands nothing.
pub(super) fn stamp_epoch_secs(stamp: &str) -> Option<i64> {
    let bytes = stamp.as_bytes();
    if bytes.len() < 20
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b'T'
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let year: i64 = stamp.get(0..4)?.parse().ok()?;
    let month: i64 = stamp.get(5..7)?.parse().ok()?;
    let day: i64 = stamp.get(8..10)?.parse().ok()?;
    let hour: i64 = stamp.get(11..13)?.parse().ok()?;
    let minute: i64 = stamp.get(14..16)?.parse().ok()?;
    let second: i64 = stamp.get(17..19)?.parse().ok()?;
    // The zone: `Z`, optionally behind the log stamps' fraction — the
    // reading stands seconds, the fraction rides no weight.
    let mut ix = 19;
    if bytes.get(ix) == Some(&b'.') {
        ix += 1;
        while bytes.get(ix).is_some_and(u8::is_ascii_digit) {
            ix += 1;
        }
    }
    if bytes.get(ix) != Some(&b'Z') {
        return None;
    }
    Some(days_from_civil(year, month, day) * 86400 + hour * 3600 + minute * 60 + second)
}

/// Days from the civil epoch (1970-01-01) — Hinnant's algorithm, the
/// calendar arithmetic the time readings stand on.
const fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

// ----------------------------------------------------------------------
// The ANSI stripping
// ----------------------------------------------------------------------

/// Strip the terminal escape sequences from a log's text (D8): CSI
/// sequences (colors, cursor moves — `ESC [` through its final byte),
/// OSC sequences (window titles and friends — `ESC ]` through BEL, ST,
/// or the next control character), and the remaining two-byte escapes
/// (character sets and the like). Plain text stands through untouched;
/// a lone trailing ESC is dropped.
#[must_use]
pub(super) fn strip_ansi(text: &str) -> String {
    if !text.contains('\x1b') {
        return text.to_owned();
    }
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut ix = 0;
    while ix < bytes.len() {
        if bytes[ix] != 0x1b {
            // A run of plain text: ESC never stands inside a UTF-8
            // sequence, so the run carries whole characters.
            let start = ix;
            while ix < bytes.len() && bytes[ix] != 0x1b {
                ix += 1;
            }
            out.push_str(&text[start..ix]);
            continue;
        }
        ix += 1;
        let Some(&next) = bytes.get(ix) else {
            // A lone ESC at the very end: dropped.
            break;
        };
        match next {
            b'[' => {
                // CSI: parameter and intermediate bytes, then the final
                // byte. A truncated sequence stands dropped whole.
                ix += 1;
                while ix < bytes.len() && (0x20..=0x3f).contains(&bytes[ix]) {
                    ix += 1;
                }
                if ix < bytes.len() && (0x40..=0x7e).contains(&bytes[ix]) {
                    ix += 1;
                }
            }
            b']' => {
                // OSC: through BEL (inclusive), the two-byte ST, or the
                // next control character — which stands in the text.
                ix += 1;
                while ix < bytes.len() {
                    match bytes[ix] {
                        0x07 => {
                            ix += 1;
                            break;
                        }
                        0x1b => {
                            // The ST's backslash rides with it; any
                            // other ESC begins a new escape.
                            if bytes.get(ix + 1) == Some(&b'\\') {
                                ix += 2;
                            }
                            break;
                        }
                        control if control < 0x20 => break,
                        _ => ix += 1,
                    }
                }
            }
            _ => {
                // The remaining escapes: intermediate bytes, then one
                // final byte.
                while ix < bytes.len() && (0x20..=0x2f).contains(&bytes[ix]) {
                    ix += 1;
                }
                if ix < bytes.len() && (0x30..=0x7e).contains(&bytes[ix]) {
                    ix += 1;
                }
            }
        }
    }
    out
}

// ----------------------------------------------------------------------
// The click routing
// ----------------------------------------------------------------------

/// What a check row's click does (D6): the log sheet for a completed
/// Actions row carrying a suite to anchor the chain on, the check's
/// GitHub page for every other row that carries one, and nothing at
/// all for the rest — a running Actions row stands inert, and a check
/// without a page has nowhere to go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum CheckClick {
    /// Open the workflow run's log sheet.
    Sheet,
    /// Open the carried URL in the browser.
    Url(String),
    /// The row stands inert — no handler.
    Inert,
}

/// The clicked check's routing, read off the check's own data: the
/// status and the suite are already in the list, nothing else asked.
#[must_use]
pub(super) fn check_click(run: &CheckRun) -> CheckClick {
    let page = run
        .html_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(str::to_owned);
    if run.app_slug.as_deref() == Some("github-actions") {
        return match (
            run.status.eq_ignore_ascii_case("completed"),
            run.check_suite_id,
        ) {
            // The sheet needs the suite to anchor the log chain.
            (true, Some(_)) => CheckClick::Sheet,
            // A completed check without a suite (defensive — Actions
            // checks always carry one) degrades to its page alone.
            (true, None) => page.map_or(CheckClick::Inert, CheckClick::Url),
            // A running Actions row is inert: the sheet has no logs
            // to show yet.
            (false, _) => CheckClick::Inert,
        };
    }
    page.map_or(CheckClick::Inert, CheckClick::Url)
}

// ----------------------------------------------------------------------
// The sidebar's rows and the header's badge
// ----------------------------------------------------------------------

/// The Checks section's rows: the runs awaiting approval above the
/// head's check runs in the list's reading order, each over its status
/// icon, its bare name, and its time — the pending rows over their
/// Approve button. The error wins (D2): the fetch's complaint stands in
/// the list's place, its row's click retrying it — the error and the
/// empty line never stand together. While no answer stands and a fetch
/// rides, the section stands its own wait — the spinner over its words.
pub(super) fn check_rows(screen: &ReviewScreen, cx: &gpui_kit::App) -> gpui_kit::AnyElement {
    if let Some(error) = screen.checks.error() {
        return checks_error_row(screen, error, cx);
    }
    // The runs awaiting approval stand above the check runs: nothing on
    // the head starts until they are approved.
    let pending = screen.checks.pending_runs().unwrap_or_default();
    let pending_error = screen.checks.pending_runs_error();
    if pending.is_empty() && pending_error.is_none() {
        return checks_body(screen, cx);
    }
    // One scrollable list: the fetch's complaint first when one stands,
    // then the pending runs' rows, then the checks' rows in the reading
    // order, or the checks' footing — the spinner while a fetch rides,
    // the quiet line beneath.
    let mut list = v_flex()
        .flex_1()
        .min_h_0()
        .gap_1()
        .p_1()
        .overflow_y_scrollbar();
    if let Some(error) = pending_error {
        list = list.child(pending_error_row(error, cx));
    }
    list = list.children(pending.iter().map(|run| pending_run_row(screen, run, cx)));
    match screen.checks.runs() {
        Some(checks) if !checks.is_empty() => {
            list = list.children(
                sorted_checks(checks)
                    .into_iter()
                    .map(|run| check_row(screen, run, cx)),
            );
        }
        None if screen.checks.fetching() => {
            list = list.child(checks_loading_row(cx));
        }
        _ => {
            list = list.child(no_checks_row(cx));
        }
    }
    list.into_any_element()
}

/// The checks' own content: the head's check runs in the list's reading
/// order when an answer carrying checks stands, the fetch's spinner
/// while one rides and no answer stands, and the quiet line otherwise.
fn checks_body(screen: &ReviewScreen, cx: &gpui_kit::App) -> gpui_kit::AnyElement {
    // No answer standing yet: the fetch's spinner while one rides, the
    // quiet line standing the wait of a fetch that has not stood up.
    let Some(checks) = screen.checks.runs() else {
        return if screen.checks.fetching() {
            checks_loading_row(cx)
        } else {
            no_checks_row(cx)
        };
    };
    // An answer carrying no checks stands the quiet line.
    if checks.is_empty() {
        return no_checks_row(cx);
    }
    v_flex()
        .flex_1()
        .min_h_0()
        .gap_1()
        .p_1()
        .overflow_y_scrollbar()
        .children(
            sorted_checks(checks)
                .into_iter()
                .map(|run| check_row(screen, run, cx)),
        )
        .into_any_element()
}

/// The Checks section's wait: the fetch's spinner over its words — the
/// section stands its own progress while no answer stands up.
fn checks_loading_row(cx: &gpui_kit::App) -> gpui_kit::AnyElement {
    ui::status::loading_line("Fetching checks…", cx)
        .debug_selector(|| "checks-loading-row".to_owned())
        .into_any_element()
}

/// The Checks section's quiet line: no checks standing — an answer
/// that carries none, or none fetched yet and none fetching.
fn no_checks_row(cx: &gpui_kit::App) -> gpui_kit::AnyElement {
    ui::status::quiet_line("No checks yet", cx).into_any_element()
}

/// The Checks section's error row (D2): the fetch's complaint standing
/// inline — truncated, over the retry's hint — the row's click
/// dispatching the fetch again. No toasts: the section stands its own
/// complaint.
fn checks_error_row(
    screen: &ReviewScreen,
    error: &str,
    cx: &gpui_kit::App,
) -> gpui_kit::AnyElement {
    let muted = cx.theme().muted_foreground;
    // The row's handler outlives the render — own the handle it rides.
    let weak = screen.weak_self.clone();
    ui::row::Row::new("checks-error-row")
        .debug_selector("checks-error-row")
        // The tooltip in its literal words — the row's click retries.
        .tooltip("Click to retry")
        .on_click(move |_, _, cx| {
            let weak = weak.clone();
            entity::with_weak(weak.as_ref(), cx, |screen, cx| {
                screen.fetch_checks(cx);
            });
        })
        .child(
            h_flex()
                .gap_2()
                .items_center()
                .min_w_0()
                .child(div().flex_none().text_sm().child("Couldn't load checks"))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_xs()
                        .text_color(muted)
                        .text_ellipsis()
                        .child(error.to_owned()),
                ),
        )
        .into_any_element()
}

/// The pending-runs fetch's inline complaint: the section's own, never
/// a toast — a quiet line over the runs' rows, standing until a fetch
/// lands. The poll's next tick asks again; no retry click — the read
/// is background business, and the runs' rows need no hand to stand.
fn pending_error_row(error: &str, cx: &gpui_kit::App) -> gpui_kit::AnyElement {
    let muted = cx.theme().muted_foreground;
    ui::row::Row::new("pending-runs-error-row")
        .debug_selector("pending-runs-error-row")
        .child(
            h_flex()
                .gap_2()
                .items_center()
                .min_w_0()
                .child(
                    div()
                        .flex_none()
                        .text_sm()
                        .child("Couldn't load runs awaiting approval"),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_xs()
                        .text_color(muted)
                        .text_ellipsis()
                        .child(error.to_owned()),
                ),
        )
        .into_any_element()
}

/// One check as the sidebar's list draws it: the status icon, the bare
/// name (truncated), and the time — the row's click routes per D6.
fn check_row(screen: &ReviewScreen, run: &CheckRun, cx: &gpui_kit::App) -> gpui_kit::AnyElement {
    let muted = cx.theme().muted_foreground;
    let display = check_display(run);
    let time = check_time_text(run);
    // The row's handler outlives the render — own the handle it rides.
    let weak = screen.weak_self.clone();
    let check_id = run.id;
    let row_id = format!("check-sidebar-row-{check_id}");
    let mut row = ui::row::Row::new(row_id.clone()).debug_selector(row_id);
    // The clickable rows light up on hover and carry their click; the
    // inert ones stand still.
    match check_click(run) {
        CheckClick::Sheet => {
            row = row.on_click(move |_, window, cx| {
                let weak = weak.clone();
                entity::with_weak(weak.as_ref(), cx, move |screen, cx| {
                    screen.open_check_sheet(check_id, window, cx);
                });
            });
        }
        CheckClick::Url(url) => {
            row = row.on_click(move |_, _, cx| {
                cx.open_url(&url);
            });
        }
        CheckClick::Inert => {}
    }
    row.child(
        h_flex()
            .gap_2()
            .items_center()
            .min_w_0()
            // The icon slot sizes with the row's text.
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
                    .text_ellipsis()
                    .child(run.name.clone()),
            )
            .when_some(time, |this, time| {
                this.child(div().flex_none().text_xs().text_color(muted).child(time))
            }),
    )
    .into_any_element()
}

/// One workflow run awaiting approval as the sidebar's list draws it:
/// the action-required icon in the warning tint — the run waits on the
/// reviewer's hand — the run's name (truncated), and the Approve
/// button. The row's click opens the run's page when it carries one;
/// the button stops the propagation, so the approval never rides the
/// row's click. While the approval rides, the button stands the
/// spinner and ignores its click — one approval at a time.
fn pending_run_row(
    screen: &ReviewScreen,
    run: &PendingWorkflowRun,
    cx: &gpui_kit::App,
) -> gpui_kit::AnyElement {
    let run_id = run.id;
    let row_id = format!("pending-run-row-{run_id}");
    let mut row = ui::row::Row::new(row_id.clone()).debug_selector(row_id);
    // The row carries the run's page when it has one.
    if let Some(url) = run.html_url.clone() {
        row = row.on_click(move |_, _, cx| {
            cx.open_url(&url);
        });
    }
    let approving = screen.checks.approving_run() == Some(run_id);
    // The button's handler outlives the render — own the handle it rides.
    let weak_approve = screen.weak_self.clone();
    let approve = Button::new(format!("approve-workflow-run-{run_id}"))
        .debug_selector(move || format!("approve-workflow-run-{run_id}"))
        .small()
        .flex_none()
        .icon(IconName::Check)
        .label("Approve")
        .tooltip("Approve the workflow run — the fork's CI starts on the approval")
        .accessibility_label(format!("Approve workflow run {run_id}"))
        .disabled(approving)
        .loading(approving)
        .on_click(move |_, _, cx| {
            // The approval is the button's own business: the row's
            // click (the run's page) never rides it.
            cx.stop_propagation();
            let weak = weak_approve.clone();
            entity::with_weak(weak.as_ref(), cx, move |screen, cx| {
                screen.approve_workflow_run(run_id, cx);
            });
        });
    row.child(
        h_flex()
            .gap_2()
            .items_center()
            .min_w_0()
            // The icon slot sizes with the row's text.
            .child(
                div()
                    .flex_none()
                    .text_sm()
                    .child(check_status_element(CheckDisplay::ActionRequired, cx)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_sm()
                    .text_ellipsis()
                    .child(run.name.clone()),
            )
            .child(approve),
    )
    .into_any_element()
}

/// The re-run controls: the pair of buttons the Checks section stands
/// beneath its rows when every check has completed and an Actions one
/// failed or was cancelled — re-running every job of the workflow
/// runs behind those checks, or only their failed ones. While a re-run
/// rides, the pressed button stands the spinner and its sibling stands
/// down: one re-run at a time. The controls stand nowhere else — an
/// unsettled head, a clean one, or a third-party failure has no run
/// for them to re-run.
pub(super) fn rerun_strip(screen: &ReviewScreen) -> Option<gpui_kit::AnyElement> {
    if !screen.checks.rerun_stands() {
        return None;
    }
    let in_flight = screen.checks.rerunning();
    Some(
        div()
            .flex_none()
            .px_2()
            .py_1()
            .child(
                h_flex()
                    .gap_1()
                    .child(rerun_button(screen.weak_self.clone(), false, in_flight))
                    .child(rerun_button(screen.weak_self.clone(), true, in_flight)),
            )
            .into_any_element(),
    )
}

/// One of the re-run pair: `failed_only` picks the ask — every job of
/// the workflow runs behind the head's failed checks, or only the
/// failed ones. The label names the action; the tooltip names its
/// scope. While a re-run rides, both stand down and the pressed one
/// carries the spinner.
fn rerun_button(
    weak: Option<WeakEntity<ReviewScreen>>,
    failed_only: bool,
    in_flight: Option<bool>,
) -> Button {
    let id = if failed_only {
        "rerun-failed-jobs".to_owned()
    } else {
        "rerun-all-jobs".to_owned()
    };
    let (label, tooltip) = if failed_only {
        (
            "Re-run failed",
            "Re-run only the failed jobs of the workflow runs behind the head's failed or cancelled checks",
        )
    } else {
        (
            "Re-run all",
            "Re-run every job of the workflow runs behind the head's failed or cancelled checks",
        )
    };
    Button::new(id.clone())
        .debug_selector(move || id)
        .ghost()
        .small()
        .flex_1()
        .icon(IconName::RefreshCw)
        .label(label)
        .tooltip(tooltip)
        .disabled(in_flight.is_some())
        .loading(in_flight == Some(failed_only))
        .on_click(move |_, _, cx| {
            let weak = weak.clone();
            entity::with_weak(weak.as_ref(), cx, move |screen, cx| {
                screen.rerun_workflow_runs(failed_only, cx);
            });
        })
}

/// The Checks section's header badge (D5): the runs awaiting approval
/// first — the section's "something for you to do" signal, folded or
/// open, since a waiting run carries no check runs of its own and the
/// state badges alone would never name it — then one mini-badge per
/// display state present in the list, in sort-group order. Nothing
/// standing, no badge: the header stands as the count-less sections do.
pub(super) fn checks_header_badge(
    screen: &ReviewScreen,
    cx: &gpui_kit::App,
) -> Option<gpui_kit::AnyElement> {
    let mut children: Vec<gpui_kit::AnyElement> = Vec::new();
    if let Some(pending) = screen.checks.pending_runs()
        && !pending.is_empty()
    {
        children.push(pending_runs_badge(pending.len(), cx));
    }
    children.extend(
        check_badges(screen.checks.runs().unwrap_or_default())
            .into_iter()
            .map(|badge| check_badge(badge, cx)),
    );
    if children.is_empty() {
        return None;
    }
    Some(
        h_flex()
            .ml_auto()
            .gap_2()
            .items_center()
            .flex_none()
            .pl_2()
            .children(children)
            .into_any_element(),
    )
}

/// One mini-badge: the state's icon and count, tinted together — the
/// header's at-a-glance stand, whatever the state.
fn count_badge(
    status: gpui_kit::AnyElement,
    count: usize,
    color: Hsla,
    debug_selector: String,
) -> gpui_kit::AnyElement {
    h_flex()
        .gap_1()
        .items_center()
        .text_xs()
        .text_color(color)
        .debug_selector(move || debug_selector)
        .child(status)
        .child(count.to_string())
        .into_any_element()
}

/// The pending runs' header badge: the action-required icon and the
/// count, tinted the warning tint the rows tint them.
fn pending_runs_badge(count: usize, cx: &gpui_kit::App) -> gpui_kit::AnyElement {
    count_badge(
        check_status_element(CheckDisplay::ActionRequired, cx),
        count,
        cx.theme().colors.warning,
        "checks-badge-pending".to_owned(),
    )
}

/// One mini-badge: the state's icon and count, tinted together.
fn check_badge(badge: CheckBadge, cx: &gpui_kit::App) -> gpui_kit::AnyElement {
    let display = badge.display;
    count_badge(
        check_status_element(display, cx),
        badge.count,
        check_status_color(display, cx),
        format!("checks-badge-{display:?}"),
    )
}

/// The display state's icon element, tinted the way the rows tint it
/// (D5): the running state rides the spinner in the theme's blue, the
/// settled states the theme's own success, danger, and warning tints,
/// and the quiet states the muted foreground. The icon sizes with the
/// text style it stands in.
pub(super) fn check_status_element(
    display: CheckDisplay,
    cx: &gpui_kit::App,
) -> gpui_kit::AnyElement {
    if display == CheckDisplay::InProgress {
        return Spinner::new()
            .small()
            .color(cx.theme().colors.info)
            .into_any_element();
    }
    let icon = match display {
        CheckDisplay::Queued => gpui_kit::assets::IconName::Clock,
        CheckDisplay::Success => gpui_kit::assets::IconName::Check,
        CheckDisplay::Failed => gpui_kit::assets::IconName::X,
        CheckDisplay::Cancelled => gpui_kit::assets::IconName::CircleX,
        // The quiet dot stands for both the neutral and the unspellable
        // states: neither carries a spelling the icon could name.
        CheckDisplay::Neutral | CheckDisplay::Unknown => gpui_kit::assets::IconName::CircleDot,
        CheckDisplay::Skipped => gpui_kit::assets::IconName::CircleMinus,
        CheckDisplay::ActionRequired => gpui_kit::assets::IconName::TriangleAlert,
        CheckDisplay::Stale => gpui_kit::assets::IconName::Circle,
        // Stood above: the running state rides the spinner, no icon.
        CheckDisplay::InProgress => gpui_kit::assets::IconName::Loader,
    };
    div()
        .text_color(check_status_color(display, cx))
        .child(icon)
        .into_any_element()
}

/// The display state's theme color (D5): the theme's own tints, never
/// GitHub's hex — the running state's blue, success's green, failure's
/// red, action-required's orange, and the muted foreground for the
/// quiet states.
fn check_status_color(display: CheckDisplay, cx: &gpui_kit::App) -> Hsla {
    match display {
        CheckDisplay::Queued
        | CheckDisplay::Cancelled
        | CheckDisplay::Neutral
        | CheckDisplay::Skipped
        | CheckDisplay::Stale
        | CheckDisplay::Unknown => cx.theme().muted_foreground,
        CheckDisplay::InProgress => cx.theme().colors.info,
        CheckDisplay::Success => cx.theme().colors.success,
        CheckDisplay::Failed => cx.theme().colors.danger,
        CheckDisplay::ActionRequired => cx.theme().colors.warning,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A check run for the tests: the fields the readings read, the
    /// rest standing default.
    fn run(id: u64, name: &str, status: &str, conclusion: Option<&str>) -> CheckRun {
        CheckRun {
            id,
            name: name.to_owned(),
            status: status.to_owned(),
            conclusion: conclusion.map(str::to_owned),
            html_url: None,
            app_slug: None,
            check_suite_id: None,
            started_at: None,
            completed_at: None,
        }
    }

    /// An Actions check run for the re-run tests: the app slug and the
    /// suite the re-run's chain anchors on, over the readings' fields.
    fn actions_run(
        id: u64,
        name: &str,
        status: &str,
        conclusion: Option<&str>,
        check_suite_id: Option<u64>,
    ) -> CheckRun {
        CheckRun {
            app_slug: Some("github-actions".to_owned()),
            check_suite_id,
            ..run(id, name, status, conclusion)
        }
    }

    /// The re-run controls' stand: every check completed and a failed
    /// Actions one carrying a suite — and nothing about the head
    /// unsettled, unrerunnable, or unread stands them.
    #[test]
    fn the_rerun_controls_stand_when_the_head_settled_and_failed() {
        let mut checks = Checks::default();
        // Nothing fetched yet: no stand.
        assert!(
            !checks.rerun_stands(),
            "an unfetched section stands no controls"
        );

        // A settled head with nothing failed.
        checks.land(
            Ok(vec![actions_run(
                1,
                "build",
                "completed",
                Some("success"),
                Some(10),
            )]),
            Ok(vec![]),
        );
        assert!(
            !checks.rerun_stands(),
            "a clean settled head stands no controls"
        );

        // Every check completed and one failed: the pair stands.
        checks.land(
            Ok(vec![
                actions_run(1, "build", "completed", Some("success"), Some(10)),
                actions_run(2, "test", "completed", Some("failure"), Some(10)),
            ]),
            Ok(vec![]),
        );
        assert!(
            checks.rerun_stands(),
            "settled and failed — the pair stands"
        );

        // A check still running: the head has not settled.
        checks.land(
            Ok(vec![
                actions_run(1, "build", "completed", Some("success"), Some(10)),
                actions_run(2, "test", "in_progress", None, Some(10)),
            ]),
            Ok(vec![]),
        );
        assert!(!checks.rerun_stands(), "a running check unsettles the head");

        // Settled and failed again, but a run awaits approval: the
        // head's CI has not fully started.
        checks.land(
            Ok(vec![actions_run(
                2,
                "test",
                "completed",
                Some("failure"),
                Some(10),
            )]),
            Ok(vec![PendingWorkflowRun {
                id: 7,
                name: "CI".to_owned(),
                html_url: None,
            }]),
        );
        assert!(
            !checks.rerun_stands(),
            "a run awaiting approval stands the controls down"
        );

        // Settled, nothing pending — but the failure is a third-party
        // check: no workflow run rides for it to re-run.
        checks.land(
            Ok(vec![run(3, "codecov", "completed", Some("failure"))]),
            Ok(vec![]),
        );
        assert!(
            !checks.rerun_stands(),
            "a third-party failure re-runs no run"
        );

        // Settled and cancelled: a cancelled Actions check stands the
        // pair up too — its run is worth re-running all the same.
        checks.land(
            Ok(vec![
                actions_run(1, "build", "completed", Some("success"), Some(10)),
                actions_run(2, "test", "completed", Some("cancelled"), Some(10)),
            ]),
            Ok(vec![]),
        );
        assert!(
            checks.rerun_stands(),
            "settled and cancelled — the pair stands"
        );

        // The failed Actions check stands again, but the fetch's
        // complaint stands with it: the list reads stale.
        checks.land(
            Ok(vec![actions_run(
                2,
                "test",
                "completed",
                Some("failure"),
                Some(10),
            )]),
            Ok(vec![]),
        );
        checks.land(Err("the API refused".to_owned()), Ok(vec![]));
        assert!(
            !checks.rerun_stands(),
            "the fetch's complaint stands the controls down"
        );
    }

    /// The re-run's scope: the failed or cancelled Actions checks
    /// carrying a suite — settled successes, running checks,
    /// third-party failures, and suite-less rows all stand out.
    #[test]
    fn the_re_run_scope_is_the_failed_or_cancelled_actions_checks_carrying_a_suite() {
        let checks = vec![
            actions_run(1, "build", "completed", Some("success"), Some(10)),
            actions_run(2, "test", "completed", Some("failure"), Some(10)),
            actions_run(3, "lint", "completed", Some("timed_out"), None),
            run(4, "codecov", "completed", Some("failure")),
            actions_run(5, "flakey", "in_progress", None, Some(10)),
            actions_run(6, "deploy", "completed", Some("cancelled"), Some(11)),
        ];
        let scope = failed_or_cancelled_actions_checks(&checks);
        let ids: Vec<u64> = scope.iter().map(|run| run.id).collect();
        assert_eq!(
            ids,
            vec![2, 6],
            "only the failed or cancelled Actions checks with a suite stand in scope"
        );
    }

    /// The folding covers every spelling GitHub carries — and the
    /// unspellable ones degrade to `Unknown`, never fail.
    #[test]
    fn the_display_folding_covers_every_spelling() {
        for status in ["queued", "waiting", "requested", "pending"] {
            assert_eq!(
                display_from(status, None),
                CheckDisplay::Queued,
                "{status} stands queued"
            );
        }
        assert_eq!(display_from("in_progress", None), CheckDisplay::InProgress);
        assert_eq!(
            display_from("completed", Some("success")),
            CheckDisplay::Success
        );
        for conclusion in ["failure", "timed_out"] {
            assert_eq!(
                display_from("completed", Some(conclusion)),
                CheckDisplay::Failed,
                "{conclusion} stands failed"
            );
        }
        assert_eq!(
            display_from("completed", Some("cancelled")),
            CheckDisplay::Cancelled
        );
        assert_eq!(
            display_from("completed", Some("neutral")),
            CheckDisplay::Neutral
        );
        assert_eq!(
            display_from("completed", Some("skipped")),
            CheckDisplay::Skipped
        );
        assert_eq!(
            display_from("completed", Some("action_required")),
            CheckDisplay::ActionRequired
        );
        assert_eq!(
            display_from("completed", Some("stale")),
            CheckDisplay::Stale
        );
        // A completed check without a conclusion stands unknown.
        assert_eq!(display_from("completed", None), CheckDisplay::Unknown);
        assert_eq!(
            display_from("completed", Some("")),
            CheckDisplay::Unknown,
            "a blank conclusion stands unknown"
        );
        // The unspellable: an unknown status, an unknown conclusion,
        // and a conclusion standing on a running status.
        assert_eq!(
            display_from("brand_new_status", None),
            CheckDisplay::Unknown
        );
        assert_eq!(
            display_from("completed", Some("brand_new_conclusion")),
            CheckDisplay::Unknown
        );
        assert_eq!(
            display_from("in_progress", Some("success")),
            CheckDisplay::InProgress,
            "a running check's conclusion stands unread"
        );
        // The spellings stand case-folded — GitHub's own are exact, a
        // fresh spelling degrades quietly either way.
        assert_eq!(
            display_from("COMPLETED", Some("Success")),
            CheckDisplay::Success
        );
    }

    /// The list's reading order: the groups first — running, then
    /// attention, then settled — alphabetical by name within each.
    #[test]
    fn the_sort_walks_groups_then_names() {
        let checks = vec![
            run(1, "zebra", "completed", Some("success")),
            run(2, "alpha", "in_progress", None),
            run(3, "build", "completed", Some("failure")),
            run(4, "Beta", "queued", None),
            run(5, "codecov", "completed", Some("success")),
            run(6, "deploy", "completed", Some("action_required")),
            run(7, "lint", "completed", Some("skipped")),
        ];
        let sorted = sorted_checks(&checks);
        let order: Vec<(&str, CheckDisplay)> = sorted
            .iter()
            .map(|run| (run.name.as_str(), check_display(run)))
            .collect();
        assert_eq!(
            order,
            vec![
                // Running first, alphabetical within.
                ("Beta", CheckDisplay::Queued),
                ("alpha", CheckDisplay::InProgress),
                // Then the ones needing attention.
                ("build", CheckDisplay::Failed),
                ("deploy", CheckDisplay::ActionRequired),
                // Then the settled ones.
                ("codecov", CheckDisplay::Success),
                ("lint", CheckDisplay::Skipped),
                ("zebra", CheckDisplay::Success),
            ]
        );
    }

    /// The badges count the states present, in sort-group order; a
    /// state no check wears stands no badge.
    #[test]
    fn the_badges_count_the_states_present() {
        let checks = vec![
            run(1, "a", "in_progress", None),
            run(2, "b", "completed", Some("success")),
            run(3, "c", "completed", Some("success")),
            run(4, "d", "completed", Some("failure")),
            run(5, "e", "queued", None),
        ];
        let badges = check_badges(&checks);
        let counted: Vec<(CheckDisplay, usize)> = badges
            .iter()
            .map(|badge| (badge.display, badge.count))
            .collect();
        assert_eq!(
            counted,
            vec![
                (CheckDisplay::Queued, 1),
                (CheckDisplay::InProgress, 1),
                (CheckDisplay::Failed, 1),
                (CheckDisplay::Success, 2),
            ],
            "the present states stand in group order, the rest stand no badge"
        );
        // An empty list stands no badges at all.
        assert!(check_badges(&[]).is_empty());
    }

    /// The duration and elapsed formatters read their shapes: seconds
    /// under a minute, minutes and seconds under an hour, hours beyond.
    #[test]
    fn the_duration_and_elapsed_formatters_read_their_shapes() {
        assert_eq!(format_duration(0), "0s");
        assert_eq!(format_duration(42), "42s");
        assert_eq!(format_duration(59), "59s");
        assert_eq!(format_duration(60), "1m 00s");
        assert_eq!(format_duration(272), "4m 32s");
        assert_eq!(format_duration(3599), "59m 59s");
        assert_eq!(format_duration(3600), "1h 0m");
        assert_eq!(format_duration(3900), "1h 5m");
        assert_eq!(format_duration(86_400), "24h 0m");

        assert_eq!(format_elapsed(0), "running");
        assert_eq!(format_elapsed(59), "running");
        assert_eq!(format_elapsed(60), "running 1m");
        assert_eq!(format_elapsed(180), "running 3m");
        assert_eq!(format_elapsed(3599), "running 59m");
        assert_eq!(format_elapsed(3600), "running 1h 0m");
        assert_eq!(format_elapsed(3900), "running 1h 5m");
    }

    /// The row's time text reads the stamps: a completed check carries
    /// its duration, a running one its elapsed, and a check missing
    /// the stamps stands no time.
    #[test]
    fn the_time_text_reads_the_stamps() {
        let mut completed = run(1, "build", "completed", Some("success"));
        completed.started_at = Some("2026-12-24T10:00:00Z".to_owned());
        completed.completed_at = Some("2026-12-24T10:04:32Z".to_owned());
        assert_eq!(check_time_text(&completed).as_deref(), Some("4m 32s"));

        // A running check: the elapsed reads from its start — the
        // formatter's own shapes stand pinned above.
        let mut running = run(2, "test", "in_progress", None);
        running.started_at = Some("2026-12-24T10:00:00Z".to_owned());
        assert!(check_time_text(&running).is_some());

        // The missing stamps stand no time.
        let queued = run(3, "lint", "queued", None);
        assert_eq!(check_time_text(&queued), None);
        let half_stamp = run(4, "deploy", "completed", Some("success"));
        assert_eq!(check_time_text(&half_stamp), None, "no stamps, no time");
        completed.completed_at = None;
        completed.started_at = None;
        assert_eq!(check_time_text(&completed), None);
        // An unspellable stamp stands no time either.
        let mut odd_stamp = run(5, "odd", "completed", Some("success"));
        odd_stamp.started_at = Some("yesterday".to_owned());
        odd_stamp.completed_at = Some("today".to_owned());
        assert_eq!(check_time_text(&odd_stamp), None);
    }

    /// The job's time text stands the completed duration and nothing
    /// else.
    #[test]
    fn the_job_time_text_stands_the_completed_duration() {
        assert_eq!(
            job_time_text(Some("2026-12-24T10:00:00Z"), Some("2026-12-24T10:04:32Z")).as_deref(),
            Some("4m 32s")
        );
        assert_eq!(
            job_time_text(Some("2026-12-24T10:00:00Z"), None),
            None,
            "a running job stands no duration"
        );
        assert_eq!(job_time_text(None, None), None);
    }

    /// The stamp reading covers both shapes: the API's exact seconds
    /// and the runner's log stamps — the fraction riding ahead of the
    /// zone, the reading standing seconds, the fraction riding no
    /// weight. The shape still stands: a stamp without its zone stands
    /// nothing.
    #[test]
    fn the_stamp_reading_covers_the_log_stamps_fraction() {
        let plain = stamp_epoch_secs("2026-12-24T10:00:00Z").expect("the API's shape");
        let fractioned =
            stamp_epoch_secs("2026-12-24T10:00:00.2211392Z").expect("the log stamp's shape");
        assert_eq!(plain, fractioned, "the fraction rides no weight");
        assert_eq!(
            stamp_epoch_secs("2026-12-24T10:00:00.2211392"),
            None,
            "a stamp without its zone stands nothing"
        );
        assert_eq!(stamp_epoch_secs("2026-12-24T10:00:00"), None);
        assert_eq!(stamp_epoch_secs("yesterday"), None);
    }

    /// The ANSI stripper removes the escape sequences and stands the
    /// plain text through: SGR colors, CSI cursor moves, OSC titles
    /// (BEL- and ST-terminated), character-set escapes, and the lone
    /// trailing ESC.
    #[test]
    fn the_ansi_stripper_removes_the_escapes() {
        assert_eq!(strip_ansi("plain text"), "plain text");
        assert_eq!(strip_ansi(""), "");
        assert_eq!(
            strip_ansi("\x1b[31mred\x1b[0m and \x1b[1;34mblue\x1b[0m"),
            "red and blue"
        );
        assert_eq!(strip_ansi("\x1b[2J\x1b[1;1Hhello"), "hello");
        assert_eq!(strip_ansi("\x1b[?25lhidden\x1b[?25h"), "hidden");
        assert_eq!(strip_ansi("\x1b]0;Window title\x07after"), "after");
        assert_eq!(strip_ansi("\x1b]0;Window title\x1b\\after"), "after");
        assert_eq!(strip_ansi("\x1b(Bplain"), "plain");
        // Multi-line: the sequences stand out, the lines stand.
        assert_eq!(
            strip_ansi("line one\x1b[31m\r\nline two\x1b[0m\n"),
            "line one\r\nline two\n"
        );
        // A lone trailing ESC is dropped; an unterminated OSC stands
        // dropped whole.
        assert_eq!(strip_ansi("text\x1b"), "text");
        assert_eq!(strip_ansi("\x1b]0;unterminated"), "");
        // An ESC inside an OSC that is no ST begins a new escape: the
        // OSC scan ends and the new sequence strips.
        assert_eq!(strip_ansi("\x1b]0;title\x1b[31mred"), "red");
        // Plain text with no ESC at all stands through.
        assert_eq!(
            strip_ansi("no escapes here\nstill plain"),
            "no escapes here\nstill plain"
        );
    }

    /// The click routing follows the gates (D6): a completed Actions
    /// check carrying a suite opens the sheet; a running one stands
    /// inert; every other row opens its page when it carries one.
    #[test]
    fn the_click_routing_follows_the_gates() {
        let mut actions = run(1, "build", "completed", Some("success"));
        actions.app_slug = Some("github-actions".to_owned());
        actions.html_url = Some("https://github.com/o/r/actions/runs/1".to_owned());
        actions.check_suite_id = Some(42);
        assert_eq!(check_click(&actions), CheckClick::Sheet);

        // A running Actions row stands inert — page and all.
        let mut running = actions.clone();
        running.status = "in_progress".to_owned();
        running.check_suite_id = None;
        assert_eq!(check_click(&running), CheckClick::Inert);

        // A completed Actions check without a suite (defensive) degrades
        // to its page alone.
        let mut suiteless = actions.clone();
        suiteless.check_suite_id = None;
        assert_eq!(
            check_click(&suiteless),
            CheckClick::Url("https://github.com/o/r/actions/runs/1".to_owned())
        );
        let mut suiteless_blank = actions;
        suiteless_blank.check_suite_id = None;
        suiteless_blank.html_url = None;
        assert_eq!(check_click(&suiteless_blank), CheckClick::Inert);

        // A third-party check opens its page.
        let mut codecov = run(2, "codecov/patch", "completed", Some("success"));
        codecov.app_slug = Some("codecov".to_owned());
        codecov.html_url = Some("https://codecov.io/gh/o/r".to_owned());
        assert_eq!(
            check_click(&codecov),
            CheckClick::Url("https://codecov.io/gh/o/r".to_owned())
        );
        // A third-party check without a page stands inert.
        let mut pageless = codecov;
        pageless.html_url = None;
        assert_eq!(check_click(&pageless), CheckClick::Inert);
        // A check with no app at all routes by its page alone.
        let bare = run(3, "mystery", "completed", Some("success"));
        assert_eq!(check_click(&bare), CheckClick::Inert);
        let mut bare_with_page = bare;
        bare_with_page.html_url = Some("https://example.com/check".to_owned());
        assert_eq!(
            check_click(&bare_with_page),
            CheckClick::Url("https://example.com/check".to_owned())
        );
    }
}
