use std::path::Path;

use crate::lsp::traits::{ServerAdapter, ServerContext};

/// `ty`, the Python type checker: the review tree is a temporary
/// worktree that never carries the checkout's virtualenvs, so the
/// server is told about the one closest to where it roots. `ty`
/// resolves third-party modules, the standard library, and the Python
/// version from the virtualenv `VIRTUAL_ENV` names — with it, the
/// library docs resolve from the checkout's dependencies instead of
/// whatever environment the worktree's own discovery finds.
pub struct Ty;

impl ServerAdapter for Ty {
    fn environment(&self, cx: &ServerContext<'_>) -> Vec<(String, String)> {
        checkout_venv(cx.checkout, cx.anchor)
            .map_or_else(Vec::new, |venv| vec![("VIRTUAL_ENV".to_string(), venv)])
    }
}

/// The checkout's virtualenv closest to `anchor` as a `VIRTUAL_ENV`
/// value: `<checkout>/<anchor>/.venv`, then each of its ancestors up to
/// the checkout root. A `.venv` counts only with a `pyvenv.cfg` inside —
/// the marker that makes a directory a virtualenv (PEP 405); a bare
/// directory is walked past. The walk starts at `anchor` because a
/// monorepo keeps one virtualenv per app (`backend/apps/<app>/.venv`,
/// `uv sync`ed there), while a plain project keeps its one at the root.
fn checkout_venv(checkout: Option<&Path>, anchor: &Path) -> Option<String> {
    let checkout = checkout?;
    // The anchor mirrors the server's root onto the checkout; an empty
    // anchor is the checkout root itself.
    let mut directory = if anchor.as_os_str().is_empty() {
        checkout.to_path_buf()
    } else {
        checkout.join(anchor)
    };
    loop {
        let venv = directory.join(".venv");
        if venv.join("pyvenv.cfg").exists() {
            return Some(venv.to_string_lossy().into_owned());
        }
        // Walk up toward the checkout root: a project rooted deeper
        // than its virtualenv (a uv workspace at the top, say) still
        // finds it. The walk stops at the checkout — nothing above is
        // the review tree's business.
        let parent = directory
            .parent()
            .filter(|parent| parent.starts_with(checkout))
            .map(Path::to_path_buf);
        directory = parent?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `Ty`'s environment names the virtualenv closest to the anchor: a
    /// monorepo app's own `.venv` when it carries one, otherwise the
    /// walk up to the checkout root. A `.venv` without the `pyvenv.cfg`
    /// marker is not a virtualenv and is walked past; no checkout — or
    /// none carrying one — means nothing to name.
    #[test]
    fn environment_names_the_virtualenv_closest_to_the_anchor() {
        let env_of = |checkout: Option<&Path>, anchor: &Path| {
            Ty.environment(&ServerContext { checkout, anchor })
        };

        let dir = tempfile::tempdir().unwrap();
        let checkout = dir.path();

        // No checkout: nothing to name wherever the anchor sits.
        assert_eq!(env_of(None, Path::new("backend/apps/api")), Vec::new());

        // A checkout without any virtualenv: nothing at the anchor or
        // above it.
        assert_eq!(env_of(Some(checkout), Path::new("")), Vec::new());
        assert_eq!(
            env_of(Some(checkout), Path::new("backend/apps/api")),
            Vec::new()
        );

        // A bare `.venv` without the marker is not a virtualenv.
        std::fs::create_dir_all(checkout.join("backend/apps/api/.venv")).unwrap();
        assert_eq!(
            env_of(Some(checkout), Path::new("backend/apps/api")),
            Vec::new()
        );

        // The marker present: the app's own virtualenv wins.
        std::fs::write(checkout.join("backend/apps/api/.venv/pyvenv.cfg"), b"").unwrap();
        assert_eq!(
            env_of(Some(checkout), Path::new("backend/apps/api")),
            vec![(
                "VIRTUAL_ENV".to_string(),
                checkout
                    .join("backend/apps/api/.venv")
                    .to_string_lossy()
                    .into_owned()
            )]
        );

        // An anchor without one falls back to the walk up: the checkout
        // root's virtualenv serves it.
        std::fs::create_dir(checkout.join(".venv")).unwrap();
        std::fs::write(checkout.join(".venv/pyvenv.cfg"), b"").unwrap();
        assert_eq!(
            env_of(Some(checkout), Path::new("backend/libs/core")),
            vec![(
                "VIRTUAL_ENV".to_string(),
                checkout.join(".venv").to_string_lossy().into_owned()
            )]
        );
    }
}
