//! The dispatch module: the UI-side crossing of the worker seam — one
//! place owns how a job rides to the worker and what comes back.
//!
//! Every crossing re-implemented the same dance: stand the bar entry,
//! send the job, spawn the await, upgrade the screen's handle, deliver
//! the outcome, take the entry down on every ending — answered, lost,
//! or the screen gone — with a cloned root handle riding along for the
//! ending the screen can't deliver to. The module owns that whole
//! crossing: the door ([`cross`] sends and unwinds when the worker is
//! gone), the await task, the delivery, and the entry's lifecycle —
//! the activity stands while the crossing does, and the crossing's end
//! is the entry's end on every path, the screen-gone fallback handles
//! having nothing left to fall back to.
//!
//! What the module does not own is the screen's own business: which
//! outcome variant means what, which stand a refusal reverts, which
//! word a complaint carries — those are the domain's meanings, and the
//! screen declares them: the job and its reply channel, the bar entry
//! to stand (if any), what the door owes when the worker is gone, and
//! the landing — the answered outcome, or its loss — delivered to a
//! live screen. The `Job`/`Outcome` protocol stays frozen behind the
//! seam; this module deepens the ergonomics of crossing it, not the
//! seam itself.

use std::rc::Rc;

use gpui_kit::{Context, WeakEntity};

use crate::{
    activity::{self, Activity},
    app::RediffApp,
    worker::{self, Outcome, WorkerHandle},
};

/// The door's business: what the screen owes when the worker is gone
/// before the job rode — the stands taken down, the word spoken, the
/// state reset.
type Door<S> = dyn Fn(&mut S, &mut Context<S>);

/// The landing: the answered outcome, or its loss — delivered to a
/// live screen, its own match reading it as the domain dictates.
type Landing<S> = dyn Fn(&mut S, Option<Outcome>, &mut Context<S>);

/// What a crossing owes beyond the job itself, declared by the screen
/// that dispatches it.
pub struct Crossing<S> {
    /// The bar entry to stand for the crossing: the activity and its
    /// first word. `None` — the crossing rides quiet, the bar carries
    /// nothing for it.
    pub bar: Option<(Activity, String)>,
    /// What the door owes when the worker is gone before the job rode:
    /// the stands taken down, the word spoken, the state reset — the
    /// crossing's business at the door. `None` — the door owes nothing,
    /// the send failing is all the unwind.
    pub on_gone: Option<Rc<Door<S>>>,
    /// The landing: the answered outcome, or its loss (`None` — the job
    /// was dropped by the worker's latest-wins drain, or the worker went
    /// away mid-job). Delivered to a live screen; the screen's own match
    /// reads it — land, revert, toast — as its domain dictates.
    pub on_outcome: Rc<Landing<S>>,
}

/// Cross the seam: stand the entry, send the job, await the reply,
/// deliver the outcome — and take the entry down on every ending, the
/// screen gone included. `false` when the worker was gone at the door:
/// the crossing's door business ran, and the caller unwinds.
pub fn cross<S>(
    cx: &mut Context<S>,
    screen: &mut S,
    root: Option<&WeakEntity<RediffApp>>,
    worker: &WorkerHandle,
    job: worker::Job,
    rx: futures::channel::oneshot::Receiver<Outcome>,
    crossing: Crossing<S>,
) -> bool
where
    S: 'static,
{
    let Crossing {
        bar,
        on_gone,
        on_outcome,
    } = crossing;
    if let Some((activity, text)) = &bar {
        activity::acquire(root, *activity, text, cx);
    }
    if !worker.send(job) {
        // The worker is gone at the door: the entry never rode, the
        // crossing's door business unwinds, and the caller knows.
        if let Some((activity, _)) = bar {
            activity::clear(root, activity, cx);
        }
        if let Some(on_gone) = &on_gone {
            on_gone(screen, cx);
        }
        return false;
    }
    // The root's handle and the entry's activity ride the crossing:
    // should the screen go before the answer lands, the entry still
    // owes its settling — and it settles through the root.
    let root = root.cloned();
    let entry = bar.map(|(activity, _)| activity);
    cx.spawn(async move |this: WeakEntity<S>, cx| {
        let outcome = rx.await.ok();
        if let Some(entity) = this.upgrade() {
            entity.update(cx, |screen, cx| {
                on_outcome(screen, outcome, cx);
            });
        }
        // The crossing is over — answered, lost, or the screen gone:
        // the entry settles with it, whatever stands.
        if let Some(activity) = entry {
            activity::clear(root.as_ref(), activity, cx);
        }
    })
    .detach();
    true
}
