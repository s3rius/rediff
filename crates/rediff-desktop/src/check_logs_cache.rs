//! The check logs cache: the last fetched job logs of each check —
//! one file under the cache directory per (repository, check), named
//! by the hash of the repo's path and the check's ID. Opening a check's
//! sheet stands the stored logs up at once and the fresh fetch replaces
//! them when it lands: a cache remembers, it does not police — a fetch
//! that fails leaves the stored answer standing, and the sheet renders
//! it until a fresh one arrives.
//!
//! The checks' own cache is [`crate::checks_cache`]'s — the logs ride
//! their own directory, keyed by the check rather than the request:
//! one check's sheet reads its own file, never another's.
//!
//! Every read and write is best-effort, the pull-request cache's rule:
//! a missing, unreadable, or corrupt file is an empty cache, and a
//! failed write is a logged miss of an optimization — neither ever
//! fails a sheet's open. The logs run large — a job's text can carry
//! megabytes — and no cap stands over the files: each one is a check's
//! last answer, small enough that the checks a reviewer opens bound the
//! directory on their own.

use std::{
    fmt::Write as _,
    fs,
    io::Write as _,
    path::{Path, PathBuf},
};

use rediff_core::github::WorkflowJobLog;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

/// One check's last fetched job logs — the file under the cache
/// directory, named by the repo's hash and the check's ID.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct CachedJobLogs {
    repo: PathBuf,
    check_id: u64,
    logs: WorkflowJobLog,
}

/// The cache directory: `check-logs` under the store directory, `None`
/// where the platform offers no cache directory — caching off, every
/// open fetches.
#[must_use]
pub fn default_dir() -> Option<PathBuf> {
    crate::recent::store_dir().map(|dir| dir.join("check-logs"))
}

/// The stored job logs for `repo`'s check `check_id`, `None` when the
/// cache holds nothing for it: no file, or a file that no longer
/// reads. One check's read touches its own file — never another's.
#[must_use]
pub fn lookup(dir: Option<&Path>, repo: &Path, check_id: u64) -> Option<WorkflowJobLog> {
    let dir = dir?;
    let raw = fs::read_to_string(logs_file(dir, repo, check_id)).ok()?;
    let cached: CachedJobLogs = serde_json::from_str(&raw).ok()?;
    // The file stands under the check's key; its content still names
    // the repo and the check — a mismatch is simply nothing standing.
    if cached.repo != identity(repo) || cached.check_id != check_id {
        return None;
    }
    Some(cached.logs)
}

/// Store `logs` as the job logs `repo`'s check `check_id` last
/// fetched, replacing the file the check already stood under — one
/// standing answer per check. Best effort — a failure is logged, never
/// raised.
pub fn store(dir: Option<&Path>, repo: &Path, check_id: u64, logs: &WorkflowJobLog) {
    let Some(dir) = dir else {
        // No cache directory on this platform: caching is off.
        return;
    };
    write_json(
        &logs_file(dir, repo, check_id),
        &CachedJobLogs {
            repo: identity(repo),
            check_id,
            logs: logs.clone(),
        },
        "check logs cache",
    );
}

/// The repo's identity: the canonicalized path where it can be read,
/// the path as it stands where it cannot — the same rule the checks'
/// cache follows, so a symlinked repo never stands under two keys.
fn identity(repo: &Path) -> PathBuf {
    repo.canonicalize().unwrap_or_else(|_| repo.to_path_buf())
}

/// The check's file under the cache directory: the repo's hash followed
/// by the check's ID — two checks never share a cache file.
fn logs_file(dir: &Path, repo: &Path, check_id: u64) -> PathBuf {
    let key = hex(&Sha256::digest(
        identity(repo).display().to_string().as_bytes(),
    ));
    dir.join(format!("{key}-{check_id}.json"))
}

/// A digest spelled in hex — the spelling the git digests carry.
fn hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}

/// The atomic write: a temp file in the cache's directory renamed over
/// the target, so an interrupted write never leaves a half cache.
/// Every failure is logged — the cache is an optimization, never a
/// requirement.
fn write_json(path: &Path, value: &impl Serialize, what: &str) {
    let raw = match serde_json::to_string(value) {
        Ok(raw) => raw,
        Err(err) => {
            tracing::warn!("the {what} could not be serialized: {err}");
            return;
        }
    };
    let Some(dir) = path.parent() else {
        tracing::warn!("cannot determine the directory of {}", path.display());
        return;
    };
    if let Err(err) = fs::create_dir_all(dir) {
        tracing::warn!("the {what} directory could not be created: {err}",);
        return;
    }
    let mut tmp = match tempfile::NamedTempFile::new_in(dir) {
        Ok(tmp) => tmp,
        Err(err) => {
            tracing::warn!(
                "the {what} temp file could not be created in {}: {err}",
                dir.display()
            );
            return;
        }
    };
    if let Err(err) = tmp.write_all(raw.as_bytes()) {
        tracing::warn!("the {what} temp file could not be written: {err}");
        return;
    }
    if let Err(err) = fs::rename(tmp.path(), path) {
        tracing::warn!("the {what} file could not be replaced: {err}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn logs() -> WorkflowJobLog {
        WorkflowJobLog {
            workflow_name: Some("CI".to_owned()),
            name: "build".to_owned(),
            status: "completed".to_owned(),
            conclusion: Some("success".to_owned()),
            started_at: Some("2026-12-24T10:00:00Z".to_owned()),
            completed_at: Some("2026-12-24T10:04:32Z".to_owned()),
            text: Some("##[group]Set up\nplain\n##[endgroup]".to_owned()),
            error: None,
            steps: Vec::new(),
        }
    }

    /// A stored answer stands up at the next read — the round trip the
    /// sheet's open rides on.
    #[test]
    fn the_stored_answer_stands_up_at_the_next_read() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = crate::testutil::repo_with_branches();
        let answer = logs();
        store(Some(dir.path()), repo.path(), 42, &answer);
        assert_eq!(
            lookup(Some(dir.path()), repo.path(), 42),
            Some(answer),
            "the stored logs stand up"
        );
    }

    /// A check the cache never held stands nothing — and neither does
    /// a file that no longer reads.
    #[test]
    fn a_miss_and_a_corrupt_file_stand_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = crate::testutil::repo_with_branches();
        assert!(lookup(Some(dir.path()), repo.path(), 42).is_none());
        store(Some(dir.path()), repo.path(), 42, &logs());
        // The corrupt file: unreadable JSON stands nothing.
        let file = logs_file(dir.path(), repo.path(), 43);
        fs::write(&file, "not json").expect("writes");
        assert!(lookup(Some(dir.path()), repo.path(), 43).is_none());
    }

    /// A file standing under another repo's key is nothing for this
    /// one — the content's own naming confirms it.
    #[test]
    fn anothers_answer_is_nothing_for_this_check() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = crate::testutil::repo_with_branches();
        let other = tempfile::tempdir().expect("tempdir");
        store(Some(dir.path()), other.path(), 42, &logs());
        assert!(
            lookup(Some(dir.path()), repo.path(), 42).is_none(),
            "another repository's file stands nothing for this check"
        );
    }

    /// An old cache file standing no steps reads as a job with none:
    /// the sheet stands groups alone over it — the new field's absence
    /// never rejects the stored answer.
    #[test]
    fn an_old_file_without_steps_reads_as_none() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = crate::testutil::repo_with_branches();
        // The old shape by hand: the logs without a `steps` field.
        let raw = serde_json::json!({
            "repo": repo.path().canonicalize().expect("canonical"),
            "check_id": 42,
            "logs": {
                "workflow_name": "CI",
                "name": "build",
                "status": "completed",
                "conclusion": "success",
                "started_at": "2026-12-24T10:00:00Z",
                "completed_at": "2026-12-24T10:04:32Z",
                "text": "plain",
                "error": null,
            }
        });
        fs::write(logs_file(dir.path(), repo.path(), 42), raw.to_string()).expect("writes");
        let stored = lookup(Some(dir.path()), repo.path(), 42).expect("the old file reads");
        assert!(stored.steps.is_empty(), "no steps standing reads as none");
        assert_eq!(stored.text.as_deref(), Some("plain"));
    }
}
