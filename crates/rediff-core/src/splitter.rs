use std::{borrow::Cow, path::PathBuf};

use crate::{
    arranger::DiffArranger,
    error::RediffResult,
    git,
    llm::LLMClient,
    lsp::LSPClient,
    observer::{self, SplitEvent, SplitObserver},
};

/// One splitting session over a repo: owns the LLM and LSP clients.
/// The diff itself is parsed per [`split`](Splitter::split) call —
/// [`DiffArranger`] is cheap to build and the expensive parts (LSP
/// servers, LLM history) live on the clients.
pub struct Splitter {
    repo: PathBuf,
    llm: crate::llm::LLMClient,
    lsp: crate::lsp::LSPClient,
}

impl Splitter {
    pub fn new(repo: &PathBuf, config: crate::config::RediffConfig) -> Self {
        Splitter {
            repo: repo.clone(),
            llm: LLMClient::new(config.llm),
            lsp: LSPClient::new(config.lsp, repo),
        }
    }

    pub fn repo(&self) -> Cow<'_, str> {
        self.repo.to_string_lossy()
    }

    pub fn lsp(&mut self) -> &mut crate::lsp::LSPClient {
        &mut self.lsp
    }

    pub fn llm(&self) -> &crate::llm::LLMClient {
        &self.llm
    }

    /// Split the diff between `from_ref` and `to_ref` into one rendered
    /// unified diff per reviewable patch, in review order.
    ///
    /// Groupings that fail validation are sent back to the model for a
    /// revision, up to `max_attempts` times (at least one attempt is
    /// always made, so `0` behaves as `1`); if the model still cannot
    /// produce a valid grouping, the last attempt is repaired
    /// mechanically instead of failing the split. When `observer` is
    /// given, it is notified of every stage via [`SplitEvent`]s.
    pub async fn split(
        &mut self,
        from_ref: &str,
        to_ref: &str,
        max_attempts: usize,
        observer: Option<&dyn SplitObserver>,
    ) -> RediffResult<Vec<String>> {
        let max_attempts = max_attempts.max(1);
        observer::report(observer, &SplitEvent::GettingDiff);
        let diff = git::get_diff(&self.repo, &from_ref, &to_ref).await?;
        observer::report(observer, &SplitEvent::ParsingDiff);
        let mut arranger = DiffArranger::parse(&diff)?;
        arranger.enrich(&mut self.lsp, observer).await;
        // No hunks at all means only mechanical files: never reach the model.
        if arranger.hunks.is_empty() {
            observer::report(observer, &SplitEvent::Completed);
            return Ok(arranger.render(&arranger.mechanical_stack()));
        }
        let mut prompt = arranger.summary();
        for attempt in 1..=max_attempts {
            observer::report(observer, &SplitEvent::PromptingModel);
            let response = self
                .llm
                .group_hunks(rig::message::Message::user(prompt))
                .await?;
            match arranger.validate(&response) {
                Ok(stack) => {
                    observer::report(observer, &SplitEvent::Completed);
                    return Ok(arranger.render(&stack));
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
                        tracing::warn!(
                            "grouping still invalid after {max_attempts} attempts; \
                             repairing mechanically"
                        );
                        observer::report(observer, &SplitEvent::Completed);
                        return Ok(arranger.render(&arranger.repair(response)));
                    }
                    tracing::warn!(
                        "grouping attempt {attempt}/{max_attempts} invalid: \
                         {} issue(s)",
                        issues.len()
                    );
                    prompt = format!(
                        "The previous grouping was invalid and must be revised. \
                         Fix every problem below and return the complete grouping again — \
                         every hunk exactly once, in dependency order:\n{all_issues}"
                    );
                }
            }
        }
        unreachable!("the loop returns on every path");
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::path::Path;

    use secrecy::SecretString;

    use super::*;
    use crate::{
        RediffError,
        config::{LLMApiType, LLMConfig, RediffConfig},
        observer::{SplitEvent, SplitObserver},
    };

    fn dummy_config() -> RediffConfig {
        RediffConfig {
            llm: LLMConfig {
                api_type: LLMApiType::OpenAI,
                base_url: "http://127.0.0.1:9/v1".to_string(),
                reasoning: rig::completion::Effort::Low,
                api_key: SecretString::from("test-key"),
                model: "test-model".to_string(),
                temperature: None,
            },
            lsp: HashMap::new(),
        }
    }

    struct RecordingObserver {
        events: std::sync::Mutex<Vec<SplitEvent>>,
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
            git_cmd(dir).args(["rev-parse", "HEAD"]).output().unwrap().stdout,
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
            std::fs::set_permissions(dir.path().join("script.sh"), std::fs::Permissions::from_mode(0o755))
                .unwrap();
        }
        git(dir.path(), &["add", "-A"]);
        git(dir.path(), &["commit", "-qm", "chmod"]);
        let second = head(dir.path());

        let mut splitter = Splitter::new(&dir.path().to_path_buf(), dummy_config());
        let observer = RecordingObserver {
            events: std::sync::Mutex::new(Vec::new()),
        };
        let stack = splitter.split(&first, &second, 3, Some(&observer)).await.unwrap();
        assert_eq!(stack.len(), 1);
        assert!(stack[0].contains("old mode 100644"), "{}", stack[0]);
        assert!(stack[0].contains("new mode 100755"), "{}", stack[0]);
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

        let mut splitter = Splitter::new(&dir.path().to_path_buf(), dummy_config());
        let observer = RecordingObserver {
            events: std::sync::Mutex::new(Vec::new()),
        };
        assert!(splitter.split(&head, &head, 1, Some(&observer)).await.unwrap().is_empty());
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
    async fn split_reports_git_errors_before_parsing() {
        let dir = init_repo();
        std::fs::write(dir.path().join("f.txt"), "a\n").unwrap();
        git(dir.path(), &["add", "-A"]);
        git(dir.path(), &["commit", "-qm", "only"]);
        let head = head(dir.path());

        let mut splitter = Splitter::new(&dir.path().to_path_buf(), dummy_config());
        let observer = RecordingObserver {
            events: std::sync::Mutex::new(Vec::new()),
        };
        let err = splitter.split("no-such-ref", &head, 1, Some(&observer)).await.unwrap_err();
        assert!(matches!(err, RediffError::Git(_)), "got {err}");
        assert_eq!(*observer.events.lock().unwrap(), vec![SplitEvent::GettingDiff]);
    }
}
