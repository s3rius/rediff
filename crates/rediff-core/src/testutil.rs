//! Helpers shared by the crate's unit tests — compiled only under
//! `cfg(test)`, never into a build.

use std::path::Path;
use std::process::Command;

use secrecy::SecretString;

use crate::config::{ApiType, DiffsConfig, LlmConfig, Reasoning, RediffConfig};

/// A baseline config for unit tests: an OpenAI-shaped LLM at a placeholder
/// endpoint, no token limit, no language servers. Modules that need
/// something else mutate the returned value.
pub fn config() -> RediffConfig {
    RediffConfig {
        llm: LlmConfig {
            api_type: ApiType::OpenAi,
            base_url: "https://example.com".to_owned(),
            reasoning: Reasoning::Medium,
            api_key: SecretString::from("test"),
            model: "test-model".to_owned(),
        },
        diffs: DiffsConfig { max_tokens: None },
        lsp: Vec::new(),
        no_lsp: false,
    }
}

/// Isolated `git` invocation for test setup: no user/system config leaks
/// in (the test machine may have `diff.external`, GPG signing, etc.
/// configured globally).
pub fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .arg("-C")
        .arg(dir)
        .arg("-c")
        .arg("commit.gpgsign=false")
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .status()
        .expect("git is installed");
    assert!(
        status.success(),
        "`git {args:?}` failed in {}",
        dir.display()
    );
}
