//! The activity registry: the status bar's entries, and the rule that
//! keeps them honest — an entry stands while its activity does.
//!
//! A flow stands an entry up when it starts ([`acquire`]) and takes it
//! down when it ends ([`clear`]); the activity — the domain's own
//! vocabulary of ongoing work, one variant apiece — is the entry's
//! identity and the handle its flow rides. The dispatch module holds
//! the activity for every crossing it owns, so the crossing's end
//! (answered, lost, or the screen gone) is the entry's end: no flow
//! orphans an entry, and the "screen died mid-job" fallback handles
//! have nothing left to fall back to.
//!
//! One entry stands per activity — flows of one activity share the
//! entry, the latest writer's word ruling its text — the footing the
//! bar has always ridden. Every operation is best-effort: no root
//! standing, nothing stands, nothing fails.
//!
//! The entries live on the root — the bar renders them — and the free
//! functions ride its weak handle the way every app-wide surface does.

use gpui_kit::{AppContext, Context, WeakEntity};

use crate::{app::RediffApp, entity};

/// An activity the status bar can carry: one entry per activity, every
/// flow of it standing under the same entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Activity {
    /// The open pull-request list fetch.
    PullRequests,
    /// A language server's auto-download.
    LspDownloads,
    /// A pull request's own page fetch — its description, the two ends
    /// it stands between, and the conversation comments.
    Discussion,
    /// A conversation comment on its way to GitHub — the overview
    /// sheet's comment box's post.
    PostComment,
    /// A pull request's reviews fetch.
    Reviews,
    /// The head's check-runs fetch.
    Checks,
    /// A check's job-log fetch.
    CheckLogs,
    /// The base branch's fetch into the checkout.
    BaseFetch,
    /// A publish on its way to GitHub.
    Publish,
    /// A review's split.
    Split,
    /// A project open.
    OpenProject,
    /// A stage-all (`git add -A`).
    StageAll,
    /// A config save's rebuild.
    Reconfigure,
}

/// One standing entry: the activity it carries and its current text —
/// the latest writer's word.
#[derive(Clone, Debug)]
pub struct Entry {
    /// The activity the entry carries.
    pub activity: Activity,
    /// The entry's standing text.
    pub text: String,
}

impl RediffApp {
    /// The root's own footing on the registry: stand an activity's
    /// entry up for `text` — the entry joins the bar's standings (new),
    /// or takes `text` as its word (standing) — and `None` takes it
    /// down, whatever stands under it. The root's flows manage their
    /// entries directly: no weak handle rides, and the re-entrancy
    /// tripwire stands between no update and its own root.
    pub(crate) fn set_entry(
        &mut self,
        activity: Activity,
        text: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        match text {
            Some(text) => match self
                .busy
                .iter_mut()
                .find(|entry| entry.activity == activity)
            {
                Some(entry) => text.clone_into(&mut entry.text),
                None => self.busy.push(Entry {
                    activity,
                    text: text.to_owned(),
                }),
            },
            None => self.busy.retain(|entry| entry.activity != activity),
        }
        cx.notify();
    }
}

/// Stand an activity's entry up for `text`, through the root's weak
/// handle — the footing every screen, sheet, and task rides. No root
/// standing, nothing stands: the flow rides on without a bar entry.
pub fn acquire(
    root: Option<&WeakEntity<RediffApp>>,
    activity: Activity,
    text: &str,
    cx: &mut impl AppContext,
) {
    entity::with_weak(root, cx, |app, cx| app.set_entry(activity, Some(text), cx));
}

/// Take an activity's entry down, through the root's weak handle —
/// whatever stands under it, however many flows share it. An entry
/// that does not stand is nothing to take down: clearing twice, or
/// clearing after another owner did, is simply nothing.
pub fn clear(root: Option<&WeakEntity<RediffApp>>, activity: Activity, cx: &mut impl AppContext) {
    entity::with_weak(root, cx, |app, cx| app.set_entry(activity, None, cx));
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::{Entity, TestAppContext};

    /// The root the registry rides, stood without initialize — the
    /// registry touches nothing but the entries — its weak handle, and
    /// the window-bound test context the registry calls ride: they run
    /// outside any root update, the tripwire's footing.
    fn root_and_weak(
        cx: &mut TestAppContext,
    ) -> (
        Entity<RediffApp>,
        WeakEntity<RediffApp>,
        &mut gpui_kit::VisualTestContext,
    ) {
        cx.update(gpui_kit::init);
        let (app, cx) = cx.add_window_view(|window, cx| RediffApp::new(None, window, cx));
        let weak = app.downgrade();
        (app, weak, cx)
    }

    /// The entry stands up for its word, and the clearing takes it down.
    #[gpui_kit::test]
    fn the_entry_stands_up_for_its_word(cx: &mut TestAppContext) {
        let (app, weak, cx) = root_and_weak(cx);
        let text = "Fetching pull requests…";
        cx.update(|_window, cx| {
            acquire(Some(&weak), Activity::PullRequests, text, cx);
            assert_eq!(app.read(cx).busy.len(), 1);
            assert_eq!(app.read(cx).busy[0].activity, Activity::PullRequests);
            assert_eq!(app.read(cx).busy[0].text, text);
            clear(Some(&weak), Activity::PullRequests, cx);
            assert!(app.read(cx).busy.is_empty(), "the clearing took it down");
        });
    }

    /// Flows of one activity share the entry: the latest word rules the
    /// text, and one flow's clearing takes the shared entry down — the
    /// footing the bar has always ridden.
    #[gpui_kit::test]
    fn the_flows_of_one_activity_share_the_entry(cx: &mut TestAppContext) {
        let (app, weak, cx) = root_and_weak(cx);
        cx.update(|_window, cx| {
            acquire(Some(&weak), Activity::Discussion, "one", cx);
            acquire(Some(&weak), Activity::Discussion, "two", cx);
            assert_eq!(app.read(cx).busy.len(), 1, "one entry per activity");
            assert_eq!(app.read(cx).busy[0].text, "two", "the latest word rules");
            clear(Some(&weak), Activity::Discussion, cx);
            assert!(app.read(cx).busy.is_empty());
        });
    }

    /// Activities stand side by side: each its own entry, each flow's
    /// business alone.
    #[gpui_kit::test]
    fn activities_stand_side_by_side(cx: &mut TestAppContext) {
        let (app, weak, cx) = root_and_weak(cx);
        cx.update(|_window, cx| {
            acquire(Some(&weak), Activity::Split, "Reviewing…", cx);
            acquire(Some(&weak), Activity::StageAll, "Staging…", cx);
            assert_eq!(app.read(cx).busy.len(), 2);

            clear(Some(&weak), Activity::Split, cx);
            assert_eq!(app.read(cx).busy.len(), 1);
            assert_eq!(app.read(cx).busy[0].activity, Activity::StageAll);
        });
    }

    /// The latest word rules the standing entry: standing the same
    /// activity again replaces its text, and an activity cleared after
    /// it stood can stand again fresh.
    #[gpui_kit::test]
    fn the_latest_word_rules_the_entry(cx: &mut TestAppContext) {
        let (app, weak, cx) = root_and_weak(cx);
        cx.update(|_window, cx| {
            acquire(Some(&weak), Activity::Split, "Reviewing…", cx);
            acquire(Some(&weak), Activity::Split, "Computing diff…", cx);
            assert_eq!(app.read(cx).busy.len(), 1);
            assert_eq!(app.read(cx).busy[0].text, "Computing diff…");

            clear(Some(&weak), Activity::Split, cx);
            acquire(Some(&weak), Activity::Split, "Reviewing again…", cx);
            assert_eq!(app.read(cx).busy[0].text, "Reviewing again…");
        });
    }

    /// Clearing an activity that does not stand — and clearing with no
    /// root standing at all — is nothing: no panic, no entry, no
    /// failure. A flow's end settles its activity whatever stands.
    #[gpui_kit::test]
    fn clearing_nothing_is_nothing(cx: &mut TestAppContext) {
        let (app, weak, cx) = root_and_weak(cx);
        cx.update(|_window, cx| {
            clear(Some(&weak), Activity::Publish, cx);
            assert!(app.read(cx).busy.is_empty());

            let none: Option<WeakEntity<RediffApp>> = None;
            acquire(none.as_ref(), Activity::Split, "x", cx);
            clear(none.as_ref(), Activity::Split, cx);
            assert!(app.read(cx).busy.is_empty());
        });
    }
}
