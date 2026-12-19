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

    pub fn lsp(&self) -> &crate::lsp::LSPClient {
        &self.lsp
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
