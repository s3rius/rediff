//! Small entity plumbing shared by the screens and the views.

use std::path::Path;

use gpui_kit::{AppContext, Context, WeakEntity};

/// Run `f` against the entity a weak handle points at, if it still lives.
/// Every click handler that outlives a render reaches its entity through
/// a weak handle; this is the whole upgrade dance in one call. The
/// re-entrancy tripwire rides it: reaching the root through this handle
/// while the root stands updated would panic the entity map — see
/// [`crate::root_guard`].
pub fn with_weak<T: 'static, R, C: AppContext>(
    weak: Option<&WeakEntity<T>>,
    cx: &mut C,
    f: impl FnOnce(&mut T, &mut Context<T>) -> R,
) -> Option<R> {
    let entity = weak.and_then(WeakEntity::upgrade)?;
    crate::root_guard::trip(entity.entity_id().as_u64())?;
    Some(entity.update(cx, f))
}

/// Read through the handle without mutation — the render-time sibling of
/// [`with_weak`] for views that only look. The same tripwire rides.
pub fn read_weak<T: 'static, R>(
    weak: Option<&WeakEntity<T>>,
    cx: &gpui_kit::App,
    f: impl FnOnce(&T) -> R,
) -> Option<R> {
    let entity = weak.and_then(WeakEntity::upgrade)?;
    crate::root_guard::trip(entity.entity_id().as_u64())?;
    Some(f(entity.read(cx)))
}

/// A path's display name: the last component, or the whole path when it
/// has none (the filesystem root).
pub fn display_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.to_string_lossy().to_string(),
        |name| name.to_string_lossy().to_string(),
    )
}
