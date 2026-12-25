use std::path::Path;

use crate::lsp::traits::{ServerAdapter, ServerContext};

/// `pyrefly`, the Python type checker: the review tree is a temporary
/// worktree that never carries the checkout's virtualenvs, so the
/// server is told about the one closest to where it roots. `pyrefly`
/// reads the virtualenv `VIRTUAL_ENV` names — its active-environment
/// lookup — and resolves third-party modules, the standard library,
/// and the Python version from it; with it, the library docs resolve
/// from the checkout's dependencies instead of whatever environment
/// the worktree's own discovery finds.
pub struct Pyrefly;

impl ServerAdapter for Pyrefly {
    fn environment(&self, cx: &ServerContext<'_>) -> Vec<(String, String)> {
        checkout_venv(cx).map_or_else(Vec::new, |venv| vec![("VIRTUAL_ENV".to_string(), venv)])
    }
}

/// The checkout's virtualenv closest to the server's root as a
/// `VIRTUAL_ENV` value: the first of `.venv`, `venv`, and `env` — the
/// candidates pyrefly's own discovery tries — that counts as a
/// virtualenv, walking each of them up from `<root>` (the root
/// mirrored onto the checkout, [`ServerContext::root_in_checkout`]) to
/// the checkout root. A candidate counts only with a `pyvenv.cfg`
/// inside — the marker that makes a directory a virtualenv (PEP 405)
/// — and pyrefly's canonical interpreter beside it ([`interpreter`]):
/// the pair pyrefly's active-environment lookup requires, a directory
/// missing either walked past. The walk starts at the mirrored root
/// because a monorepo keeps one virtualenv per app
/// (`backend/apps/<app>/.venv`, `uv sync`ed there), while a plain
/// project keeps its one at the root.
fn checkout_venv(cx: &ServerContext<'_>) -> Option<String> {
    let checkout = cx.checkout?;
    let mut directory = cx.root_in_checkout()?;
    loop {
        for candidate in [".venv", "venv", "env"] {
            let venv = directory.join(candidate);
            if venv.join("pyvenv.cfg").exists() && venv.join(interpreter()).is_file() {
                return Some(venv.to_string_lossy().into_owned());
            }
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

/// pyrefly's canonical interpreter inside a virtualenv: the one its
/// active-environment lookup reads the environment through — a venv
/// without it is not one pyrefly will use.
fn interpreter() -> &'static Path {
    if cfg!(windows) {
        Path::new("Scripts/python.exe")
    } else {
        Path::new("bin/python")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Lay down a virtualenv pyrefly counts: `pyvenv.cfg` plus the
    /// platform's canonical interpreter.
    fn make_venv(venv: &Path) {
        std::fs::create_dir_all(venv.join(interpreter()).parent().unwrap()).unwrap();
        std::fs::write(venv.join("pyvenv.cfg"), b"").unwrap();
        std::fs::write(venv.join(interpreter()), b"").unwrap();
    }

    /// `Pyrefly`'s environment names the virtualenv closest to the anchor:
    /// a monorepo app's own `.venv`, `venv`, or `env` when it carries one,
    /// otherwise the walk up to the checkout root. A candidate counts only
    /// with `pyvenv.cfg` and the canonical interpreter — pyrefly's
    /// active-environment markers — a directory missing either is walked
    /// past; no checkout — or none carrying one — means nothing to name.
    #[test]
    fn environment_names_the_virtualenv_closest_to_the_anchor() {
        let env_of = |checkout: Option<&Path>, anchor: &Path| {
            Pyrefly.environment(&ServerContext { checkout, anchor })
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

        // A bare `.venv` without the markers is not a virtualenv.
        std::fs::create_dir_all(checkout.join("backend/apps/api/.venv")).unwrap();
        assert_eq!(
            env_of(Some(checkout), Path::new("backend/apps/api")),
            Vec::new()
        );

        // `pyvenv.cfg` alone is not enough: pyrefly reads the environment
        // through its canonical interpreter, so a virtualenv missing it
        // is walked past too.
        std::fs::write(checkout.join("backend/apps/api/.venv/pyvenv.cfg"), b"").unwrap();
        assert_eq!(
            env_of(Some(checkout), Path::new("backend/apps/api")),
            Vec::new()
        );

        // Both markers present: the app's own virtualenv wins.
        make_venv(&checkout.join("backend/apps/api/.venv"));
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
        // root's virtualenv serves it — `env` counting like `.venv`.
        make_venv(&checkout.join("env"));
        assert_eq!(
            env_of(Some(checkout), Path::new("backend/libs/core")),
            vec![(
                "VIRTUAL_ENV".to_string(),
                checkout.join("env").to_string_lossy().into_owned()
            )]
        );
    }
}
