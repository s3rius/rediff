//! Re-entrancy guard for the root entity.
//!
//! GPUI leases an entity for the duration of its update: the entity is
//! taken out of the entity map, and any read or update through a handle
//! in that window panics — "cannot read/update X while it is already
//! being updated". The official docs name the pattern as a trap (gpui.rs,
//! "Entities and Data Flow"):
//!
//! > Don't read or update the same entity through its handle while the
//! > update closure is running: the update has exclusive access, so
//! > re-entering it through the handle panics. This applies even if you
//! > go through another entity before coming back to the first.
//!
//! The screens hold weak handles to the root (toasts, UI-setting reads,
//! the open dispatch), so a screen method called from inside a root
//! update that reaches back to the root panics — the `cx.listener`
//! handlers used to lease the root for their whole body, and a review
//! cancel inside one wrote the hover-card state back through its
//! handle. GPUI exposes no "is this entity leased" query, so this
//! module tracks it on our side:
//!
//! * [`RootUpdateGuard`] is an RAII counter, placed at every entry
//!   point that updates the root — render, the palette runner, the
//!   async open handlers, initialize.
//! * The root's entity id registers at initialize, so the checks in
//!   [`crate::entity`]'s weak helpers tell "the root stands leased
//!   right now" apart from "some other entity stands leased" —
//!   screen-to-screen bounces never trip.
//!
//! When a check fires — a screen reaching the root mid-update — debug
//! builds panic with the reason and the sanctioned patterns below,
//! because it is a structural bug, not a runtime condition; release
//! builds stand down (reads: `None`, writes: skip and log) so the app
//! keeps running in the field.
//!
//! Sanctioned patterns for a legitimate need:
//!
//! * Lift the screen call out of the root's update — read what is
//!   needed inside, run the screen after (the palette's `StageAll`
//!   arm).
//! * Run from an unleased context — a plain-closure action listener
//!   (the `capture_search_keys` pattern) holds no lease.
//! * Defer the write to the end of the effect cycle with `cx.defer` —
//!   GPUI's documented escape hatch: "allowing entities that are
//!   currently on the stack to be returned to the app".

use std::cell::Cell;

thread_local! {
    /// The root's entity id, registered at initialize. Until then — or
    /// in a harness that never initializes one — it stands `None`: the
    /// guard is off and every access takes its normal course.
    static ROOT_ID: Cell<Option<u64>> = const { Cell::new(None) };
    /// Re-entrancy depth: how many root-update guards stand.
    static DEPTH: Cell<usize> = const { Cell::new(0) };
}

/// Register the root's entity id — the one the screens' weak handles
/// point at. Called once, from `initialize`.
pub fn register_root(id: u64) {
    ROOT_ID.with(|root| root.set(Some(id)));
}

/// RAII guard: stands the re-entrancy depth up for the duration of a
/// root update; dropping it — panic included — stands it back down.
/// Place one at every entry point that updates the root: the lease
/// lasts exactly as long as the guard.
pub struct RootUpdateGuard {
    _private: (),
}

impl RootUpdateGuard {
    pub fn new() -> Self {
        DEPTH.with(|depth| depth.set(depth.get() + 1));
        Self { _private: () }
    }
}

impl Drop for RootUpdateGuard {
    fn drop(&mut self) {
        DEPTH.with(|depth| depth.set(depth.get() - 1));
    }
}

/// Whether the target entity — by id — is the root standing updated:
/// an access to it right now would panic the entity map. Another
/// entity's id never matches, and neither does a depth-less stack.
pub fn is_root_reentrance(target_id: u64) -> bool {
    ROOT_ID.with(|root| {
        root.get() == Some(target_id) && DEPTH.with(|depth| depth.get() > 0)
    })
}

/// The tripwire at a weak-handle access site. `Some(())` — the access
/// may proceed; `None` — stand down: the target is the root standing
/// updated, and reading or updating it now would panic. Debug builds
/// panic with the reason and the sanctioned patterns instead; release
/// builds stand down and log, so the app keeps running.
pub fn trip(target_id: u64) -> Option<()> {
    if !is_root_reentrance(target_id) {
        return Some(());
    }
    // Debug builds name the bug where it happens; release builds stand
    // down and log, so the app keeps running in the field.
    debug_assert!(
        false,
        "a screen reached the root entity through a weak handle while \
         the root stood updated — gpui's entity map panics on exactly \
         this access: \"Don't read or update the same entity through \
         its handle while the update closure is running... This applies \
         even if you go through another entity before coming back to \
         the first.\" Sanctioned patterns: lift the screen call out of \
         the root's update (the palette's StageAll arm); run from an \
         unleased context (a plain-closure listener, the \
         capture_search_keys pattern); or defer the write with \
         cx.defer to the end of the effect cycle."
    );
    tracing::error!(
        "the root entity was reached through a weak handle while it stood \
         updated — the access stood down to keep the app running"
    );
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The guard stands the depth up and back down — nesting included —
    /// and the re-entrancy reads the pair: the root's id while a guard
    /// stands, another entity's id never, and neither at depth zero.
    #[test]
    fn the_guard_tracks_root_reentrancy() {
        register_root(7);
        // Depth zero: no re-entrance, whatever the target.
        assert!(!is_root_reentrance(7));
        assert!(!is_root_reentrance(8));

        let guard = RootUpdateGuard::new();
        // The root's id, a guard standing: re-entrance.
        assert!(is_root_reentrance(7));
        // Another entity's id: never, however deep the stack.
        assert!(!is_root_reentrance(8));

        let nested = RootUpdateGuard::new();
        assert!(is_root_reentrance(7));
        drop(nested);
        assert!(is_root_reentrance(7), "the outer guard still stands");
        drop(guard);
        assert!(!is_root_reentrance(7), "the depth is back to zero");
    }

    /// The tripwire waves another entity through and panics on the
    /// root's id while a guard stands — debug builds name the bug
    /// instead of letting it ride into the entity map's own panic.
    #[test]
    #[should_panic(expected = "reached the root entity")]
    fn the_tripwire_names_the_root_reentrance() {
        register_root(7);
        let _guard = RootUpdateGuard::new();
        let _ = trip(8); // another entity: through
        let _ = trip(7); // the root: the named panic
    }
}
