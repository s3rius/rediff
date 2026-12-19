use std::path::Path;

use tokio::process::Command;

use crate::{RediffError, error::RediffResult};

pub async fn get_diff<'a>(repo: &Path, from_ref: &str, to_ref: &str) -> RediffResult<String> {
    run_git(repo, &["checkout", "--detach", from_ref]).await?;
    let raw_diff = run_git(
        repo,
        &[
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            "-M",
            "--find-renames",
            "--unified=1000000",
            to_ref,
        ],
    )
    .await?;
    Ok(String::from_utf8_lossy(&raw_diff).to_string())
}

async fn run_git(repo: &Path, args: &[&str]) -> RediffResult<Vec<u8>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .await
        .map_err(|err| RediffError::Git(format!("failed to spawn git: {err}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(RediffError::Git(format!(
            "`git {}` failed: {}",
            args.join(" "),
            stderr.trim()
        )));
    }

    Ok(output.stdout)
}
