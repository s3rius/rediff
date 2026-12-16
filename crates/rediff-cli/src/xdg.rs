//! The app's XDG base directories: config lives under the XDG config dir,
//! the split-result cache under the XDG cache dir — one place resolves
//! both, so they can never drift apart.

use directories::ProjectDirs;

pub fn project_dirs() -> Option<ProjectDirs> {
    ProjectDirs::from("", "", "rediff")
}
