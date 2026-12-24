//! The pull-request watcher: the app's own poll of GitHub for the open
//! project's pull-request list. What it owns is the cadence, the
//! baseline the last fetched list stands on, the in-flight guard, and
//! the error streak; what it reports is semantic news — [`Event`]s the
//! screens subscribe to: `Updates` for what moved since the baseline,
//! `Fetched` for the fresh list itself, `Failed` for the streak's
//! first complaint.
//!
//! The watcher rides the root (its loop dies with the app) and answers
//! to nobody's render: the tick asks the root which repo stands to
//! watch, fetches over the worker seam, and emits its news — the root
//! toasts what moved, the project screen stands the fresh list up, the
//! review page on top reacts to the request it reviews. The open-time
//! fetch stays the project screen's (it rides the dispatch crossing);
//! the watcher only ever polls.
//!
//! The items stand `pub` inside the private module — the module's own
//! privacy is the crate's bound.

use std::path::PathBuf;

use gpui_kit::{App, Context, EventEmitter, WeakEntity};
use rediff_core::github::{PullRequest, PullRequestUpdate, diff_pull_requests};

use crate::{
    app::RediffApp,
    entity,
    worker::{self, Outcome, WorkerHandle},
};

/// What the watcher reports — semantic news, not plumbing. The root
/// toasts `Updates` and `Failed`; the project screen takes `Fetched`;
/// the review page on top reacts to `Updates` through its own
/// subscription.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// The fetch landed: the fresh open-request list. The project
    /// screen stands the picker's rows up on it — the cache follows
    /// the swap — and a list differing only in the head or the
    /// activity stamp leaves the picker undisturbed.
    Fetched(Vec<PullRequest>),
    /// What moved since the baseline: one entry per request. Only the
    /// fetches after the first are judged — what moved before the app
    /// opened is news the watcher never saw.
    Updates(Vec<PullRequestUpdate>),
    /// The fetch failed: the streak's first complaint. The rest of
    /// the streak stays quiet until one lands — a fetch that keeps
    /// failing would otherwise speak every tick.
    Failed(String),
}

/// The pull-request watcher: one per app, standing under the root. It
/// owns the poll whole — cadence, baseline, in-flight guard, error
/// streak — and reports what it learns as [`Event`]s.
pub struct Watcher {
    /// The baseline: the last fetched open pull-request list. The
    /// first fetch stands it up without speaking — what moved before
    /// the app opened is news the watcher never saw — and every fetch
    /// after it is judged against this. `None` until the first fetch
    /// lands, and again whenever the project changes or the
    /// integration falls away.
    baseline: Option<Vec<PullRequest>>,
    /// The repo of the pull-request fetch in flight: a tick with one
    /// standing skips — the replies must not interleave, and a slow
    /// API must not queue polls behind it. The repo rides so a reply
    /// that lands after the project changed is no longer this
    /// project's news.
    in_flight: Option<PathBuf>,
    /// The streak's first complaint spoken: a fetch that keeps failing
    /// stays quiet until one lands — the streak's complaint would
    /// otherwise re-speak every tick.
    error_toasted: bool,
    worker: WorkerHandle,
    /// The root, for the tick's ask: which repo stands to watch. The
    /// watcher reads it per wake — the tick judges "nothing to watch"
    /// itself, without the root poking it at every project change.
    root: Option<WeakEntity<RediffApp>>,
}

impl EventEmitter<Event> for Watcher {}

impl Watcher {
    /// A watcher standing under `root` (a harness without a root
    /// stands `None`: the tick finds nothing to watch and sleeps).
    /// Inert until [`spawn_loop`](Self::spawn_loop) rides it — the
    /// loop is a separate stand so tests drive the state directly.
    pub const fn new(worker: WorkerHandle, root: Option<WeakEntity<RediffApp>>) -> Self {
        Self {
            baseline: None,
            in_flight: None,
            error_toasted: false,
            worker,
            root,
        }
    }

    /// The watcher's loop: every [`PR_WATCH_INTERVAL`](worker::PR_WATCH_INTERVAL)
    /// it wakes, upgrades its handle, and lets
    /// [`tick`](Self::tick) judge whether a project stands to watch.
    /// The loop rides the watcher entity: it dies with the watcher —
    /// and the app with it — and a tick with nothing to watch simply
    /// sleeps again.
    pub fn spawn_loop(cx: &Context<Self>) {
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            loop {
                cx.background_executor()
                    .timer(worker::PR_WATCH_INTERVAL)
                    .await;
                let Some(watcher) = this.upgrade() else {
                    return;
                };
                watcher.update(cx, |watcher, cx| {
                    // The tick judges the watch and stands the
                    // fetch's waiter — the update's context rides it,
                    // read-and-spawn only.
                    watcher.tick(cx);
                });
            }
        })
        .detach();
    }

    /// One watcher tick: fetch the open project's pull-request list —
    /// when a project stands and no fetch is already in flight — and
    /// let [`on_outcome`](Self::on_outcome) judge the answer. The
    /// fetch rides the same job the picker's open-time fetch does; the
    /// watcher simply asks on its own cadence, and its answer is its
    /// own — the status bar's entry stays the screen's.
    fn tick(&mut self, cx: &Context<Self>) {
        // No project open, or one standing up: nothing to watch yet.
        let app_cx: &App = cx;
        let target = entity::read_weak(self.root.as_ref(), app_cx, |app| {
            app.pr_watch_target(app_cx)
        })
        .flatten();
        let Some(repo) = target else {
            return;
        };
        // A fetch in flight speaks for itself: the replies must not
        // interleave, and a slow API must not queue polls behind it.
        if self.in_flight.is_some() {
            return;
        }
        self.in_flight = Some(repo.clone());
        let (tx, rx) = futures::channel::oneshot::channel();
        if !self.worker.send(worker::Job::FetchPullRequests {
            repo: repo.clone(),
            reply: tx,
        }) {
            self.in_flight = None;
            return;
        }
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let outcome = rx.await.ok();
            let Some(watcher) = this.upgrade() else {
                return;
            };
            // The watcher's own update stands here, not the root's:
            // the news rides events, and the screens' reactions run
            // outside any root lease — no deferral, no re-entrancy
            // wire to stand.
            watcher.update(cx, |watcher, cx| watcher.on_outcome(&repo, outcome, cx));
        })
        .detach();
    }

    /// The watcher's fetch answered. The first successful fetch stands
    /// the baseline up without speaking — what moved before the app
    /// opened is news the watcher never saw — and every fetch after it
    /// is judged against the baseline: the moves speak as updates, the
    /// fresh list rides along. A failed fetch speaks its streak's
    /// first complaint and stays quiet until one lands; an answer that
    /// is no list — the integration fell away, the job was dropped —
    /// leaves the state as it stands.
    fn on_outcome(
        &mut self,
        repo: &std::path::Path,
        outcome: Option<Outcome>,
        cx: &mut Context<Self>,
    ) {
        // The reply of a fetch the watcher has moved past — a project
        // switch dropped its in-flight state — is no longer this
        // project's news.
        if self.in_flight.as_deref() != Some(repo) {
            return;
        }
        self.in_flight = None;
        match outcome {
            Some(Outcome::PullRequests(Ok(Some(fresh)))) => {
                self.error_toasted = false;
                let previous = self.baseline.take();
                self.baseline = Some(fresh.clone());
                // The first fetch: the baseline stands, no news. Every
                // fetch after it is judged against the last one.
                if let Some(previous) = previous {
                    let updates = diff_pull_requests(&previous, &fresh);
                    if !updates.is_empty() {
                        cx.emit(Event::Updates(updates));
                    }
                }
                cx.emit(Event::Fetched(fresh));
            }
            Some(Outcome::PullRequests(Ok(None))) => {
                // The integration fell away — no origin, no sign-in:
                // the baseline falls with it, and the next fetch that
                // lands stands a fresh one without speaking its own
                // arrival.
                self.baseline = None;
            }
            Some(Outcome::PullRequests(Err(err))) => {
                tracing::warn!("the pull-request watch fetch failed: {err}");
                // The streak's first complaint speaks; the rest of the
                // streak stays quiet — a fetch that keeps failing
                // would otherwise speak every tick.
                if !self.error_toasted {
                    self.error_toasted = true;
                    cx.emit(Event::Failed(err));
                }
            }
            // The job was dropped or the worker went away mid-fetch:
            // the next tick asks again.
            _ => {}
        }
    }

    /// Starts over on a new project: the old baseline is no news for
    /// the new one, and a fetch of the old one in flight is no longer
    /// this project's business — its reply is dropped by the
    /// in-flight guard when it lands. The root rides it where the
    /// project opens.
    pub fn reset(&mut self) {
        self.baseline = None;
        self.in_flight = None;
        self.error_toasted = false;
    }

    /// Test seeding: stand a fetch in flight for `repo` — the tick's
    /// own guard without the tick, which asks a whole root for the
    /// watched repo. The outcome tests ride it to reach the judgment.
    #[cfg(test)]
    fn stand_in_flight(&mut self, repo: &std::path::Path) {
        self.in_flight = Some(repo.to_path_buf());
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, rc::Rc};

    use gpui_kit::{AppContext as _, Entity, Subscription};
    use rediff_core::github::PullRequest;

    use crate::worker::{self, Outcome};

    use super::*;

    /// The recorder: the watcher's events as they land, in order. A
    /// renderable shell — the subscription needs a window to ride, and
    /// the events need somewhere to stand.
    struct Recorder {
        events: Rc<RefCell<Vec<Event>>>,
        /// Kept alive for the recorder's lifetime — dropping the
        /// subscription detaches the event wiring. Write-only by
        /// design: the field exists purely for the subscription's
        /// `Drop` side effect.
        sub: Option<Subscription>,
    }

    impl gpui_kit::Render for Recorder {
        fn render(
            &mut self,
            _window: &mut gpui_kit::Window,
            _cx: &mut gpui_kit::Context<Self>,
        ) -> impl gpui_kit::IntoElement {
            gpui_kit::div()
        }
    }

    /// A watcher with no root behind it and a recorder subscribed: the
    /// state tests ride — the tick stands down without a root, so the
    /// outcomes ride [`stand_in_flight`](Watcher::stand_in_flight) +
    /// [`on_outcome`](Watcher::on_outcome) directly.
    fn watcher_on(
        cx: &mut gpui_kit::TestAppContext,
    ) -> (
        Entity<Watcher>,
        Rc<RefCell<Vec<Event>>>,
        &mut gpui_kit::VisualTestContext,
    ) {
        cx.update(gpui_kit::init);
        let worker = worker::spawn();
        let events = Rc::new(RefCell::new(Vec::new()));
        let slot: Rc<RefCell<Option<Entity<Watcher>>>> = Rc::new(RefCell::new(None));
        let (_, cx) = cx.add_window_view({
            let slot = slot.clone();
            let events = events.clone();
            move |window, cx| {
                let watcher = cx.new(|_| Watcher::new(worker.clone(), None));
                let recorder = cx.new(|_| Recorder {
                    events: events.clone(),
                    sub: None,
                });
                recorder.update(cx, |recorder, cx| {
                    recorder.sub = Some(cx.subscribe(&watcher, |recorder, _, ev: &Event, _| {
                        recorder.events.borrow_mut().push(ev.clone());
                    }));
                });
                *slot.borrow_mut() = Some(watcher);
                gpui_kit::base::Root::new(recorder, window, cx)
            }
        });
        let watcher = slot.borrow().clone().expect("the watcher was built");
        (watcher, events, cx)
    }

    /// A fixture request: the fields the watcher's diff reads — the
    /// number, the head SHA, the activity stamp — stand out; the rest
    /// default.
    fn pr(number: u64, head_sha: Option<&str>, updated_at: &str) -> PullRequest {
        PullRequest {
            number,
            title: format!("Pull request #{number}"),
            author: String::new(),
            head_repo: None,
            head_ref: String::new(),
            base_ref: String::new(),
            fork: false,
            head_sha: head_sha.map(str::to_owned),
            updated_at: updated_at.to_owned(),
            review_decision: None,
        }
    }

    /// Land one outcome through the watcher — the in-flight guard
    /// stood first, as the tick's fetch would have — and settle the
    /// effects the emit rides.
    fn land(
        cx: &mut gpui_kit::VisualTestContext,
        watcher: &Entity<Watcher>,
        outcome: Option<Outcome>,
    ) {
        let repo = PathBuf::from("repo");
        cx.update(|_window, cx| {
            watcher.update(cx, |watcher, cx| {
                watcher.stand_in_flight(&repo);
                watcher.on_outcome(&repo, outcome, cx);
            });
        });
        for _ in 0..3 {
            cx.run_until_parked();
        }
    }

    /// The first fetch stands the baseline up without updates: what
    /// moved before the app opened is news the watcher never saw — the
    /// fresh list still rides, so the picker stands on it.
    #[gpui_kit::test]
    fn the_first_fetch_stands_the_baseline_without_updates(cx: &mut gpui_kit::TestAppContext) {
        let (watcher, events, cx) = watcher_on(cx);
        land(
            cx,
            &watcher,
            Some(Outcome::PullRequests(Ok(Some(vec![pr(
                1,
                Some("aaa"),
                "2026-01-01T00:00:00Z",
            )])))),
        );
        assert_eq!(
            events.borrow().as_slice(),
            [Event::Fetched(vec![pr(
                1,
                Some("aaa"),
                "2026-01-01T00:00:00Z"
            )])],
            "the first fetch speaks no updates — the fresh list rides"
        );
    }

    /// Every fetch after the first is judged against the baseline: the
    /// moves speak as updates — head moved, opened, no longer open —
    /// and the fresh list rides along.
    #[gpui_kit::test]
    fn the_moves_since_the_baseline_speak(cx: &mut gpui_kit::TestAppContext) {
        let (watcher, events, cx) = watcher_on(cx);
        let first = vec![pr(1, Some("aaa"), "t1"), pr(3, Some("ccc"), "t1")];
        land(
            cx,
            &watcher,
            Some(Outcome::PullRequests(Ok(Some(first.clone())))),
        );
        let second = vec![pr(1, Some("bbb"), "t1"), pr(2, None, "t1")];
        land(
            cx,
            &watcher,
            Some(Outcome::PullRequests(Ok(Some(second.clone())))),
        );
        assert_eq!(
            events.borrow().as_slice(),
            [
                Event::Fetched(first),
                Event::Updates(vec![
                    PullRequestUpdate::HeadMoved { number: 1 },
                    PullRequestUpdate::Opened { number: 2 },
                    PullRequestUpdate::NoLongerOpen { number: 3 },
                ]),
                Event::Fetched(second),
            ],
            "the first fetch's list rides; the second's moves speak, then its list"
        );
    }

    /// A list that moved nothing speaks no updates — the fresh list
    /// still rides, so the picker stands on it either way.
    #[gpui_kit::test]
    fn an_unmoved_list_speaks_no_updates(cx: &mut gpui_kit::TestAppContext) {
        let (watcher, events, cx) = watcher_on(cx);
        let list = vec![pr(1, Some("aaa"), "t1")];
        land(
            cx,
            &watcher,
            Some(Outcome::PullRequests(Ok(Some(list.clone())))),
        );
        land(
            cx,
            &watcher,
            Some(Outcome::PullRequests(Ok(Some(list.clone())))),
        );
        assert_eq!(
            events.borrow().as_slice(),
            [Event::Fetched(list.clone()), Event::Fetched(list)],
            "both lists ride — no updates stand between them"
        );
    }

    /// The integration falling away lowers the baseline: the next
    /// fetch that lands stands a fresh one — its own arrival speaks no
    /// updates, however much the list moved.
    #[gpui_kit::test]
    fn the_fallen_integration_lowers_the_baseline(cx: &mut gpui_kit::TestAppContext) {
        let (watcher, events, cx) = watcher_on(cx);
        let first = vec![pr(1, Some("aaa"), "t1")];
        land(
            cx,
            &watcher,
            Some(Outcome::PullRequests(Ok(Some(first.clone())))),
        );
        land(cx, &watcher, Some(Outcome::PullRequests(Ok(None))));
        let third = vec![pr(1, Some("bbb"), "t2")];
        land(
            cx,
            &watcher,
            Some(Outcome::PullRequests(Ok(Some(third.clone())))),
        );
        assert_eq!(
            events.borrow().as_slice(),
            [Event::Fetched(first), Event::Fetched(third)],
            "the fallen integration spoke nothing; the fresh baseline's arrival speaks no updates"
        );
    }

    /// The streak complains once: the first failure speaks, the rest
    /// stay quiet — until one lands, and a later failure speaks again.
    #[gpui_kit::test]
    fn the_error_streak_complains_once(cx: &mut gpui_kit::TestAppContext) {
        let (watcher, events, cx) = watcher_on(cx);
        let failed = || Some(Outcome::PullRequests(Err("the API is down".to_owned())));
        land(cx, &watcher, failed());
        land(cx, &watcher, failed());
        assert_eq!(
            events.borrow().as_slice(),
            [Event::Failed("the API is down".to_owned())],
            "the streak's first complaint speaks; the rest stay quiet"
        );
        // One lands: the streak resets — the first fetch rides its list.
        let list = vec![pr(1, Some("aaa"), "t1")];
        land(
            cx,
            &watcher,
            Some(Outcome::PullRequests(Ok(Some(list.clone())))),
        );
        land(cx, &watcher, failed());
        assert_eq!(
            events.borrow().as_slice(),
            [
                Event::Failed("the API is down".to_owned()),
                Event::Fetched(list),
                Event::Failed("the API is down".to_owned()),
            ],
            "after a landing, the next failure speaks again"
        );
    }

    /// A reply the watcher has moved past is no news: the in-flight
    /// guard drops it — a project switch's stale answer speaks nothing.
    #[gpui_kit::test]
    fn a_stale_answer_is_no_news(cx: &mut gpui_kit::TestAppContext) {
        let (watcher, events, cx) = watcher_on(cx);
        let stood = PathBuf::from("stood");
        let landed = PathBuf::from("landed");
        cx.update(|_window, cx| {
            watcher.update(cx, |watcher, cx| {
                watcher.stand_in_flight(&stood);
                watcher.on_outcome(
                    &landed,
                    Some(Outcome::PullRequests(Ok(Some(vec![pr(
                        1,
                        Some("aaa"),
                        "t1",
                    )])))),
                    cx,
                );
            });
        });
        for _ in 0..3 {
            cx.run_until_parked();
        }
        assert!(
            events.borrow().is_empty(),
            "the stale reply speaks nothing — and the guard stands"
        );
    }

    /// The reset starts over: after it the next answer is a first
    /// fetch — however much the list moved, no updates speak.
    #[gpui_kit::test]
    fn the_reset_starts_over(cx: &mut gpui_kit::TestAppContext) {
        let (watcher, events, cx) = watcher_on(cx);
        let first = vec![pr(1, Some("aaa"), "t1")];
        land(
            cx,
            &watcher,
            Some(Outcome::PullRequests(Ok(Some(first.clone())))),
        );
        cx.update(|_window, cx| {
            watcher.update(cx, |watcher, _| watcher.reset());
        });
        let third = vec![pr(1, Some("bbb"), "t2")];
        land(
            cx,
            &watcher,
            Some(Outcome::PullRequests(Ok(Some(third.clone())))),
        );
        assert_eq!(
            events.borrow().as_slice(),
            [Event::Fetched(first), Event::Fetched(third)],
            "after the reset, the moved answer is a first fetch — no updates speak"
        );
    }
}
