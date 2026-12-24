//! The components library: the pure presentation pieces every screen
//! rides — the list row, the warning banner, the verdict tags, the
//! author's face, the copy control, the notification helpers, the status
//! panes and lines, the navigation rail, and the topbar.
//!
//! The library's discipline: a piece never reaches into an app entity or
//! a screen — it renders what it is handed and reports intent (the rail's
//! navigation handler, the row's click). Domain-aware patterns shared
//! across screens belong here — the verdict tag rides core's GitHub
//! types, never the app's; pieces that drive a screen or the root belong
//! with their domain, as the review sidebar's View controls do in
//! [`crate::screens::review`]'s menu.

pub mod avatar;
pub mod banner;
pub mod copy;
pub mod notify;
pub mod row;
pub mod sidebar;
pub mod status;
pub mod tag;
pub mod topbar;
