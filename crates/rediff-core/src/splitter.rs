use std::{
    borrow::Cow,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::{
    arranger::DiffArranger,
    config::ContextMode,
    error::RediffResult,
    git,
    llm::LLMClient,
    lsp::LSPClient,
    observer::{self, SplitEvent, SplitObserver},
};

/// One reviewable chunk of a split: the rendered unified diff plus the
/// metadata a UI needs to label and filter it.
///
/// The diff renders one `@@` section per parent hunk the chunk
/// touches — the whole file in its modified state, only the chunk's
/// own edits marked. `hunk_ids` names the clusters the chunk carries
/// and `test_hunks` the subset the model classified as test changes;
/// a UI counts them to decide which chunks a Tests filter shows. The
/// ids map to no section — a file carrying several clusters renders
/// as one whole-file section — so the filter's views are rendered
/// rather than sliced out of this text.
///
/// The Tests filter's two views ride along, rendered by the core at
/// split time: [`Self::diff_without_tests`] (test hunks out) and
/// [`Self::diff_only_tests`] (test hunks in). Both stand empty when the
/// chunk carries no test hunks — `Without` is then the whole diff and
/// `Only` has nothing to show.
///
/// The serde derives carry a chunk across the split cache's
/// serialization: a cached split is stored whole and comes back
/// identical.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SplitChunk {
    pub title: String,
    pub diff: String,
    /// The chunk's diff with test hunks left out: whole-file sections
    /// with only the production hunks marked. Empty when the chunk
    /// carries no test hunks (or from a pre-variants cache).
    #[serde(default)]
    pub diff_without_tests: String,
    /// The chunk's diff with only the test hunks marked. Empty when
    /// the chunk carries no test hunks (or from a pre-variants cache).
    #[serde(default)]
    pub diff_only_tests: String,
    pub hunk_ids: Vec<u32>,
    pub test_hunks: Vec<u32>,
}

/// One splitting session over a repo: owns the LLM and LSP clients.
///
/// The diff itself is parsed per [`split`](Splitter::split) call —
/// `DiffArranger` is cheap to build and the expensive parts (LSP
/// servers, the LLM agent) live on the clients. The conversation
/// history does not: it is a fresh array per split, so one split's
/// diff never reaches the next split's prompt.
pub struct Splitter {
    repo: PathBuf,
    context_mode: ContextMode,
    llm: crate::llm::LLMClient,
    lsp: crate::lsp::LSPClient,
}

impl Splitter {
    #[must_use]
    pub fn new(repo: &Path, config: crate::config::RediffConfig) -> Self {
        let mut lsp = LSPClient::new(config.lsp, config.lsp_timeouts, repo);
        lsp.set_warmup(config.lsp_warmup);
        Self {
            repo: repo.to_path_buf(),
            context_mode: config.llm.context_mode,
            llm: LLMClient::new(config.llm),
            lsp,
        }
    }

    /// Point the session's language servers at `checkout` — the user's
    /// checkout the review tree was materialized from. Every server
    /// started from here is spawned with the environment its adapter
    /// names for it, each resolved from the directory the server roots
    /// at mirrored onto the checkout: `pyrefly`'s `VIRTUAL_ENV` the
    /// virtualenv closest to it — a monorepo's per-app `.venv`, a
    /// plain project's root one — and rust-analyzer's
    /// `CARGO_TARGET_DIR` the cargo `target` serving it, so the
    /// project's dependencies and build artifacts resolve from the
    /// checkout instead of the review tree, which carries neither.
    #[must_use]
    pub fn with_checkout(mut self, checkout: PathBuf) -> Self {
        self.lsp.set_checkout(Some(checkout));
        self
    }

    #[must_use]
    pub fn repo(&self) -> Cow<'_, str> {
        self.repo.to_string_lossy()
    }

    #[must_use]
    pub const fn lsp(&mut self) -> &mut crate::lsp::LSPClient {
        &mut self.lsp
    }

    #[must_use]
    pub const fn llm(&self) -> &crate::llm::LLMClient {
        &self.llm
    }

    /// Split the diff between `from_ref` and `to_ref` into one chunk per
    /// reviewable patch, in review order. With `from_ref` of `None` the
    /// diff is staged changes only: the index against `to_ref`
    /// (normally `HEAD`). Unstaged edits and untracked files do not
    /// appear until they are staged.
    ///
    /// A `comment` on a previous grouping steers the split: it rides
    /// along with the freshly fetched summary, so the model regroups
    /// from the diff as it stands now instead of revising from stale
    /// history.
    ///
    /// `context_mode` overrides the session's configured context mode
    /// for this split alone — a one-shot switch the caller does not
    /// persist; `None` stands with the configured mode.
    ///
    /// Groupings that fail validation are sent back to the model for a
    /// revision, up to `max_attempts` times (at least one attempt is
    /// always made, so `0` behaves as `1`); if the model still cannot
    /// produce a valid grouping, the last attempt is repaired
    /// mechanically instead of failing the split. When `observer` is
    /// given, it is notified of every stage via [`SplitEvent`]s.
    pub async fn split(
        &mut self,
        from_ref: Option<&str>,
        to_ref: &str,
        max_attempts: usize,
        comment: Option<&str>,
        context_mode: Option<ContextMode>,
        observer: Option<&dyn SplitObserver>,
    ) -> RediffResult<Vec<SplitChunk>> {
        let max_attempts = max_attempts.max(1);
        // LSP enrichment queries files by their `to_ref` (new-side)
        // ranges, so the checkout it reads must be `to_ref` — checking
        // out `from_ref` would answer against the old file contents.
        // With no `from_ref` the working tree already stands post-change
        // and must not be disturbed.
        if from_ref.is_some() {
            observer::report(observer, &SplitEvent::UpdatingWorktree);
            git::detached_checkout(&self.repo, to_ref)?;
        }
        observer::report(observer, &SplitEvent::GettingDiff);
        let diff = git::get_diff(&self.repo, from_ref, to_ref)?;
        observer::report(observer, &SplitEvent::ParsingDiff);
        let mut arranger = DiffArranger::parse(&diff)?;
        // Old-side file contents, for reporting symbols the change
        // deleted: the old ref when diffing two refs, else `to_ref`
        // (the base the staged index is diffed against).
        let old_ref = from_ref.unwrap_or(to_ref);
        let mut old_contents: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        for file in &arranger.files {
            if file.hunks.is_empty() {
                continue;
            }
            if let Some(old_path) = &file.old_path
                && let Some(content) = git::show_file(&self.repo, old_ref, old_path)
            {
                old_contents.insert(old_path.clone(), content);
            }
        }
        // The warmup: every server the diff's files need is started
        // and its readiness awaited before enrichment asks anything of
        // them — a server still loading its project would answer the
        // enrichment, and the first clicks, with silence.
        let files: Vec<&Path> = arranger
            .files
            .iter()
            .filter_map(|file| file.new_path.as_deref())
            .map(Path::new)
            .collect();
        self.lsp.prewarm(&files, observer).await;
        arranger
            .enrich(&mut self.lsp, observer, &old_contents)
            .await;
        // No hunks at all means only mechanical files: never reach the model.
        if arranger.hunks.is_empty() {
            observer::report(observer, &SplitEvent::Completed);
            return Ok(arranger.structured(&arranger.mechanical_stack()));
        }
        let mut prompt = arranger.summary(context_mode.unwrap_or(self.context_mode));
        if let Some(comment) = comment {
            prompt.push_str(
                "\n\nReviewer feedback on the previous grouping — revise the \
                 grouping accordingly and return the complete grouping again:\n",
            );
            prompt.push_str(comment);
        }
        // This split's conversation, fresh per split: attempts inside
        // the loop share it (a revision sees the summary and the
        // rejected grouping), but nothing outlives the loop — the next
        // split starts from an empty history.
        let mut messages: Vec<rig::message::Message> = Vec::new();
        for attempt in 1..=max_attempts {
            observer::report(observer, &SplitEvent::PromptingModel);
            let response = self
                .llm
                .group_hunks(rig::message::Message::user(prompt), &mut messages)
                .await?;
            match arranger.validate(&response) {
                Ok(stack) => {
                    observer::report(observer, &SplitEvent::Completed);
                    return Ok(arranger.structured(&stack));
                }
                Err(issues) => {
                    let all_issues = issues
                        .iter()
                        .map(|issue| format!("- {issue}"))
                        .collect::<Vec<_>>()
                        .join("\n");
                    observer::report(
                        observer,
                        &SplitEvent::SplitRejected {
                            reason: all_issues.clone(),
                        },
                    );
                    if attempt == max_attempts {
                        // Log the offending reply itself: without it, a
                        // mechanically repaired stack (every hunk a
                        // singleton "Unassigned changes") says nothing
                        // about whether the model grouped nothing, used
                        // the wrong ids, or misordered dependencies.
                        tracing::warn!(
                            ?response,
                            "grouping still invalid after {max_attempts} attempts: \
                             {all_issues}; repairing mechanically"
                        );
                        observer::report(observer, &SplitEvent::Completed);
                        return Ok(arranger.structured(&arranger.repair(response)));
                    }
                    tracing::warn!(
                        "grouping attempt {attempt}/{max_attempts} invalid: {all_issues}"
                    );
                    prompt = revision_prompt(&issues, arranger.hunks.len());
                }
            }
        }
        unreachable!("the loop returns on every path");
    }
}

/// Prompt for a revision attempt after a rejected grouping.
///
/// The summary is *not* re-sent: it is already in the conversation
/// history the split's `messages` array carries between attempts, so
/// resending it would duplicate the largest part of the prompt for no
/// gain. Only coverage failures
/// (unknown or missing ids) get a one-line valid-id range — the
/// minimal re-grounding for a model that invented ids or dropped
/// some, which is what leaves `repair` with nothing usable and turns
/// every hunk into a singleton "Unassigned changes" chunk. Duplicate
/// and order violations need no id list: the model already used
/// valid ids and only has to move them.
fn revision_prompt(issues: &[crate::arranger::GroupingIssue], hunk_count: usize) -> String {
    use std::fmt::Write as _;

    let all_issues = issues
        .iter()
        .map(|issue| format!("- {issue}"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut prompt = format!(
        "The previous grouping was invalid and must be revised. \
         Fix every problem below and return the complete grouping again — \
         every hunk exactly once, in dependency order:\n{all_issues}"
    );
    if issues.iter().any(|issue| {
        matches!(
            issue,
            crate::arranger::GroupingIssue::UnknownHunk(_)
                | crate::arranger::GroupingIssue::MissingHunk(_)
        )
    }) && hunk_count > 0
    {
        let _ = write!(
            prompt,
            "\nValid hunk ids are exactly 0..={} (0-based, `#N` as in the \
             original summary — do not use line numbers or 1-based numbering).",
            hunk_count - 1
        );
    }
    prompt
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::path::Path;

    use secrecy::SecretString;

    use super::*;
    use crate::{
        RediffError,
        config::{ContextMode, LLMApiType, LLMConfig, LspTimeouts, LspWarmup, RediffConfig},
        observer::{SplitEvent, SplitObserver},
    };

    fn dummy_config() -> RediffConfig {
        RediffConfig {
            llm: LLMConfig {
                api_type: LLMApiType::default(),
                base_url: "http://127.0.0.1:9/v1".to_string(),
                reasoning: rig::completion::Effort::Low,
                api_key: SecretString::from("test-key"),
                model: "test-model".to_string(),
                temperature: None,
                context_mode: ContextMode::default(),
            },
            lsp: HashMap::new(),
            lsp_timeouts: LspTimeouts::default(),
            lsp_warmup: LspWarmup::default(),
        }
    }

    struct RecordingObserver {
        events: std::sync::Mutex<Vec<SplitEvent>>,
    }

    /// The checkout rides through to the language servers: the splitter
    /// hands it to its LSP client, which is what points every server it
    /// starts at the checkout's `.venv`.
    #[test]
    fn with_checkout_reaches_the_language_servers() {
        let mut splitter = Splitter::new(Path::new("/repo"), dummy_config())
            .with_checkout(PathBuf::from("/checkout"));
        assert_eq!(
            splitter.lsp().checkout(),
            Some(Path::new("/checkout")),
            "the checkout must reach the LSP client"
        );
    }

    impl SplitObserver for RecordingObserver {
        fn on_event(&self, event: &SplitEvent) {
            self.events.lock().unwrap().push(event.clone());
        }
    }

    /// Every test git invocation runs with empty global and system
    /// config: host settings (signing, aliases, `init.defaultBranch`,
    /// `core.fileMode`, ...) must never leak into a test repo.
    fn git_cmd(dir: &Path) -> std::process::Command {
        let mut cmd = std::process::Command::new("git");
        cmd.arg("-C").arg(dir);
        cmd.env("GIT_CONFIG_GLOBAL", "/dev/null");
        cmd.env("GIT_CONFIG_SYSTEM", "/dev/null");
        cmd
    }

    fn git(dir: &Path, args: &[&str]) {
        let output = git_cmd(dir).args(args).output().unwrap();
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn init_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q", "-b", "main"]);
        git(dir.path(), &["config", "user.email", "test@example.com"]);
        git(dir.path(), &["config", "user.name", "Test"]);
        dir
    }

    fn head(dir: &Path) -> String {
        String::from_utf8(
            git_cmd(dir)
                .args(["rev-parse", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_string()
    }

    #[tokio::test]
    async fn split_mechanical_only_diff_never_prompts_the_model() {
        let dir = init_repo();
        std::fs::write(dir.path().join("script.sh"), "#!/bin/sh\n").unwrap();
        git(dir.path(), &["add", "-A"]);
        git(dir.path(), &["commit", "-qm", "script"]);
        let first = head(dir.path());
        // Mode-only change: the diff has no hunks at all.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                dir.path().join("script.sh"),
                std::fs::Permissions::from_mode(0o755),
            )
            .unwrap();
        }
        git(dir.path(), &["add", "-A"]);
        git(dir.path(), &["commit", "-qm", "chmod"]);
        let second = head(dir.path());

        let mut splitter = Splitter::new(dir.path(), dummy_config());
        let observer = RecordingObserver {
            events: std::sync::Mutex::new(Vec::new()),
        };
        let stack = splitter
            .split(Some(&first), &second, 3, None, None, Some(&observer))
            .await
            .unwrap();
        assert_eq!(stack.len(), 1);
        assert_eq!(stack[0].title, "Non-code changes");
        assert!(stack[0].hunk_ids.is_empty() && stack[0].test_hunks.is_empty());
        assert!(
            stack[0].diff.contains("old mode 100644"),
            "{}",
            stack[0].diff
        );
        assert!(
            stack[0].diff.contains("new mode 100755"),
            "{}",
            stack[0].diff
        );
        assert_eq!(
            *observer.events.lock().unwrap(),
            vec![
                SplitEvent::UpdatingWorktree,
                SplitEvent::GettingDiff,
                SplitEvent::ParsingDiff,
                SplitEvent::Completed
            ]
        );
    }

    #[tokio::test]
    async fn split_without_from_ref_reads_the_staged_index() {
        let dir = init_repo();
        std::fs::write(dir.path().join("f.txt"), "a\n").unwrap();
        git(dir.path(), &["add", "-A"]);
        git(dir.path(), &["commit", "-qm", "only"]);
        // A staged binary file: a "Binary files differ" section with
        // no hunks, so the split stays mechanical and never prompts
        // the (unreachable) dummy model. The same file unstaged
        // would be invisible.
        std::fs::write(dir.path().join("blob.bin"), [0u8, 1, 2, 3]).unwrap();
        git(dir.path(), &["add", "blob.bin"]);

        let mut splitter = Splitter::new(dir.path(), dummy_config());
        let observer = RecordingObserver {
            events: std::sync::Mutex::new(Vec::new()),
        };
        let stack = splitter
            .split(None, "HEAD", 3, None, None, Some(&observer))
            .await
            .unwrap();
        assert_eq!(stack.len(), 1);
        assert_eq!(stack[0].title, "Non-code changes");
        assert!(stack[0].diff.contains("blob.bin"), "{}", stack[0].diff);
        assert_eq!(
            *observer.events.lock().unwrap(),
            vec![
                SplitEvent::GettingDiff,
                SplitEvent::ParsingDiff,
                SplitEvent::Completed
            ]
        );
    }

    #[tokio::test]
    async fn split_identical_refs_returns_an_empty_stack() {
        let dir = init_repo();
        std::fs::write(dir.path().join("f.txt"), "a\n").unwrap();
        git(dir.path(), &["add", "-A"]);
        git(dir.path(), &["commit", "-qm", "only"]);
        let head = head(dir.path());

        let mut splitter = Splitter::new(dir.path(), dummy_config());
        let observer = RecordingObserver {
            events: std::sync::Mutex::new(Vec::new()),
        };
        assert!(
            splitter
                .split(Some(&head), &head, 1, None, None, Some(&observer))
                .await
                .unwrap()
                .is_empty(),
            "identical refs leave nothing to split"
        );
        assert_eq!(
            *observer.events.lock().unwrap(),
            vec![
                SplitEvent::UpdatingWorktree,
                SplitEvent::GettingDiff,
                SplitEvent::ParsingDiff,
                SplitEvent::Completed
            ]
        );
    }

    #[tokio::test]
    async fn split_reports_git_errors_before_parsing() {
        let dir = init_repo();
        std::fs::write(dir.path().join("f.txt"), "a\n").unwrap();
        git(dir.path(), &["add", "-A"]);
        git(dir.path(), &["commit", "-qm", "only"]);
        let head = head(dir.path());

        let mut splitter = Splitter::new(dir.path(), dummy_config());
        let observer = RecordingObserver {
            events: std::sync::Mutex::new(Vec::new()),
        };
        let err = splitter
            .split(Some("no-such-ref"), &head, 1, None, None, Some(&observer))
            .await
            .unwrap_err();
        assert!(matches!(err, RediffError::Git(_)), "got {err}");
        assert_eq!(
            *observer.events.lock().unwrap(),
            vec![SplitEvent::UpdatingWorktree, SplitEvent::GettingDiff]
        );
    }

    #[test]
    fn revision_prompt_gives_valid_id_range_only_for_coverage_issues() {
        // Unknown/missing ids: the model invented or dropped ids, so
        // re-ground it with the valid range only — the summary itself
        // stays in history and is not duplicated.
        let prompt = revision_prompt(
            &[
                crate::arranger::GroupingIssue::UnknownHunk(99),
                crate::arranger::GroupingIssue::MissingHunk(1),
            ],
            3,
        );
        assert!(prompt.contains("hunk #99 does not exist"), "{prompt}");
        assert!(prompt.contains("hunk #1 is missing"), "{prompt}");
        assert!(
            prompt.contains("Valid hunk ids are exactly 0..=2"),
            "{prompt}"
        );
        assert!(prompt.contains("0-based"), "{prompt}");
        assert!(!prompt.contains("src/"), "{prompt}");

        // Duplicate/order violations use valid ids already; a range
        // would only burn tokens.
        let prompt = revision_prompt(
            &[
                crate::arranger::GroupingIssue::DuplicateHunk(0),
                crate::arranger::GroupingIssue::OrderViolation {
                    dependency: crate::arranger::HunkId(0),
                    dependent: crate::arranger::HunkId(2),
                },
            ],
            3,
        );
        assert!(
            prompt.contains("hunk #0 appears in more than one chunk"),
            "{prompt}"
        );
        assert!(prompt.contains("depends on hunk #0"), "{prompt}");
        assert!(!prompt.contains("Valid hunk ids"), "{prompt}");
    }
}
