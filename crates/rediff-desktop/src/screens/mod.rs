//! The screens (§5.1): one entity per screen, each owning everything its
//! view draws and every action that screen performs. The root (`app.rs`)
//! keeps only what crosses screens — navigation, the shared config and UI
//! settings, the notification hub, the theme policy — and mediates the
//! transitions between them.

pub mod project;
pub mod recent;
pub mod review;
pub mod settings;