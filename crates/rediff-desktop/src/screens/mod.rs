//! The screens: one entity per screen, each owning everything its view
//! draws and every action that screen performs. The root (`app.rs`)
//! keeps only what crosses screens — navigation, the shared config and
//! the gate, the notification hub — and mediates the transitions between
//! them. Small screens are one file; the review screen is big enough to
//! need a directory (`review/`), split by concern.

pub mod project;
pub mod recent;
pub mod review;
pub mod settings;

use gpui_kit::{Context, WeakEntity};

/// The repo watcher's loop shape, shared by the screens that keep their
/// git state current while on top of the stack: every
/// [`REPO_WATCH_INTERVAL`](crate::worker::REPO_WATCH_INTERVAL) it wakes,
/// upgrades its handle, and lets `on_tick` judge whether this page is the
/// one showing — and what to re-read when it is. The loop rides the
/// screen entity: a superseded screen drops with its watcher; a covered
/// one wakes only to find itself not on top and sleeps again.
pub fn spawn_repo_watch<T, F>(cx: &Context<T>, on_tick: F)
where
    T: 'static,
    F: Fn(&mut T, &mut Context<T>) + 'static,
{
    cx.spawn(async move |this: WeakEntity<T>, cx| {
        loop {
            cx.background_executor()
                .timer(crate::worker::REPO_WATCH_INTERVAL)
                .await;
            let Some(screen) = this.upgrade() else {
                return;
            };
            screen.update(cx, |screen, cx| on_tick(screen, cx));
        }
    })
    .detach();
}
