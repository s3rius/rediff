//! The GitHub integration: reading a repository's pull requests off
//! the GitHub API, and the git side of getting one onto the reviewer's
//! screen — the head commit of a fork included.
//!
//! Two halves live here and in [`crate::git`]:
//!
//! * [`GithubClient`] lists a repository's open pull requests over the
//!   REST API, authenticated with the configured personal access token
//!   (a read-only one is enough — rediff only ever reads).
//! * [`parse_github_remote`] tells whether a git remote is a GitHub
//!   repository at all, and which one — the origin URL decides whether
//!   the pull-request list appears.
//!
//! The head itself is git's business: GitHub mirrors every pull
//! request's head into `refs/pull/<number>/head` on the base
//! repository — the fork's commit included — which [`crate::git`]
//! fetches into rediff's own ref namespace.

use secrecy::{ExposeSecret as _, SecretString};

use crate::{RediffError, error::RediffResult};

/// The API the client talks to: GitHub's REST API, versioned through
/// the request header rather than the URL path.
const API_BASE: &str = "https://api.github.com";
/// One page of the pull-request list: the newest hundred open
/// requests — a repository past that trims its list at the fetch, the
/// picker shows what it was given.
const PAGE_SIZE: u32 = 100;

/// A GitHub repository: the two path segments every repository URL
/// carries under the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubRepo {
    pub owner: String,
    pub name: String,
}

/// One open pull request, as the review flow and the picker read it.
/// The serde derives carry the picker's cache: the last fetched list
/// stands on disk between entries (see the desktop's `pr_cache`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PullRequest {
    /// The repository-scoped number: `#123` on the screen.
    pub number: u64,
    /// The PR's title; empty when GitHub reports none.
    pub title: String,
    /// The author's login; empty when GitHub reports no user (a
    /// deleted account).
    pub author: String,
    /// `owner/name` of the repository holding the head commits — the
    /// fork, for a fork PR. `None` when GitHub reports no head
    /// repository (a deleted fork): the PR is still reviewable, the
    /// row just cannot name where its commits live.
    pub head_repo: Option<String>,
    /// The head branch's name in its repository.
    pub head_ref: String,
    /// The branch the PR merges into.
    pub base_ref: String,
    /// Whether the head lives outside the base repository — a fork —
    /// or GitHub reports no head repository at all.
    pub fork: bool,
}

impl PullRequest {
    /// The label the picker's row leads with: `#123 the title`, or
    /// just `#123` when the PR carries no title.
    #[must_use]
    pub fn label(&self) -> String {
        if self.title.trim().is_empty() {
            format!("#{}", self.number)
        } else {
            format!("#{} {}", self.number, self.title)
        }
    }
}

/// A git remote URL as a GitHub repository, `None` when the URL is no
/// GitHub one: every shape a GitHub remote takes parses —
///
/// * `git@github.com:owner/repo.git` (the scp-like ssh syntax),
/// * `ssh://git@github.com/owner/repo.git`,
/// * `https://github.com/owner/repo[.git]`,
///
/// with the host checked against `github.com` (case-insensitive) and a
/// trailing `.git` stripped from the path. Anything else — another
/// forge, a self-hosted git, a malformed URL — answers `None`: the
/// integration stays off for it.
#[must_use]
pub fn parse_github_remote(url: &str) -> Option<GithubRepo> {
    let url = url.trim();
    if url.is_empty() {
        return None;
    }
    // Split the URL into host and path: the scheme forms carry the
    // host after `scheme://[user@]`, the scp-like form after
    // `[user@]host:`.
    let (host, path) = if let Some((scheme, rest)) = url.split_once("://") {
        if !matches!(scheme, "http" | "https" | "ssh" | "git") {
            return None;
        }
        split_host_path(rest)?
    } else {
        let (host, path) = url.split_once(':')?;
        (host.rsplit('@').next()?, path)
    };
    if !host.eq_ignore_ascii_case("github.com") {
        return None;
    }
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let mut segments = path.split('/');
    let owner = segments.next()?.trim();
    let name = segments.next()?;
    // Exactly two segments, neither empty: anything deeper is not a
    // repository root.
    if segments.next().is_some() || owner.is_empty() || name.is_empty() {
        return None;
    }
    Some(GithubRepo {
        owner: owner.to_owned(),
        name: name.to_owned(),
    })
}

/// `[user@]host/path` — the host without its user, the path as it
/// stands. A URL with no path carries no repository.
fn split_host_path(rest: &str) -> Option<(&str, &str)> {
    let (host, path) = rest.split_once('/')?;
    let host = host.rsplit('@').next()?;
    if host.is_empty() || path.is_empty() {
        return None;
    }
    Some((host, path))
}

/// The GitHub API client: one token, one HTTP stack, every call
/// authenticated with it.
pub struct GithubClient {
    token: SecretString,
    http: reqwest::Client,
}

impl GithubClient {
    /// The client for `token`. The TLS stack is the workspace's —
    /// rustls over the system certificate store — and a client that
    /// cannot build is an environment failure, surfaced as one.
    pub fn try_new(token: SecretString) -> RediffResult<Self> {
        let http = reqwest::Client::builder()
            .user_agent(concat!("rediff/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|err| RediffError::GitHub(format!("cannot build the GitHub client: {err}")))?;
        Ok(Self { token, http })
    }

    /// The open pull requests of `repo`, newest first. A failure —
    /// network, status, or a shape GitHub did not send — names itself;
    /// a rate-limited or rejected token says so in as many words.
    pub async fn list_open_pull_requests(
        &self,
        repo: &GithubRepo,
    ) -> RediffResult<Vec<PullRequest>> {
        let url = format!(
            "{API_BASE}/repos/{}/{}/pulls?state=open&sort=created&direction=desc&per_page={PAGE_SIZE}",
            urlencoding::encode(&repo.owner),
            urlencoding::encode(&repo.name),
        );
        let response = self
            .http
            .get(url)
            .bearer_auth(self.token.expose_secret())
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .send()
            .await
            .map_err(|err| RediffError::GitHub(format!("cannot reach the GitHub API: {err}")))?;
        let status = response.status();
        let body = response.text().await.map_err(|err| {
            RediffError::GitHub(format!("the GitHub API's answer could not be read: {err}"))
        })?;
        if !status.is_success() {
            return Err(RediffError::GitHub(format!(
                "the GitHub API returned {status}: {}",
                excerpt(&body)
            )));
        }
        let pulls: Vec<ApiPullRequest> = serde_json::from_str(&body).map_err(|err| {
            RediffError::GitHub(format!(
                "the GitHub API's answer is not a pull-request list: {err}"
            ))
        })?;
        Ok(pulls.iter().map(to_pull_request).collect())
    }
}

/// The first non-blank line of `body`, for an error message that names
/// the complaint without dumping the whole payload.
fn excerpt(body: &str) -> String {
    body.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map_or_else(|| body.trim().to_owned(), str::to_owned)
}

// ----------------------------------------------------------------------
// The API's shapes
// ----------------------------------------------------------------------

/// One entry of the pull-request list, exactly as the API sends it:
/// every field the review needs, with the shapes GitHub may leave out
/// (a deleted account's `user`, a deleted fork's `head.repo`) as
/// options.
#[derive(serde::Deserialize)]
struct ApiPullRequest {
    number: u64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    user: Option<ApiUser>,
    #[serde(default)]
    head: Option<ApiHead>,
    #[serde(default)]
    base: Option<ApiHead>,
}

#[derive(serde::Deserialize)]
struct ApiUser {
    #[serde(default)]
    login: String,
}

/// The head or the base side of a pull request: the branch's name and
/// the repository holding it.
#[derive(serde::Deserialize)]
struct ApiHead {
    #[serde(default)]
    r#ref: String,
    #[serde(default)]
    repo: Option<ApiRepo>,
}

#[derive(serde::Deserialize)]
struct ApiRepo {
    #[serde(default)]
    full_name: String,
}

/// One side's repository as `owner/name`, `None` when the side reports
/// no repository or a blank name (a deleted fork).
fn full_name(side: Option<&ApiHead>) -> Option<&str> {
    side?
        .repo
        .as_ref()
        .map(|repo| repo.full_name.as_str())
        .filter(|name| !name.is_empty())
}

/// One API entry as a [`PullRequest`]: the fork flag falls out of the
/// two sides' repositories — different repositories, a fork; no head
/// repository reported, the head lived outside the base all the same.
fn to_pull_request(api: &ApiPullRequest) -> PullRequest {
    let (head_repo, base_repo) = (full_name(api.head.as_ref()), full_name(api.base.as_ref()));
    let fork = match (head_repo, base_repo) {
        (Some(head), Some(base)) => head != base,
        // No head repository reported: the commits lived outside the
        // base — a deleted fork.
        _ => true,
    };
    PullRequest {
        number: api.number,
        title: api.title.trim().to_owned(),
        author: api
            .user
            .as_ref()
            .map(|user| user.login.trim().to_owned())
            .filter(|login| !login.is_empty())
            .unwrap_or_default(),
        head_repo: head_repo.map(str::to_owned),
        head_ref: api
            .head
            .as_ref()
            .map_or_else(String::new, |head| head.r#ref.clone()),
        base_ref: api
            .base
            .as_ref()
            .map_or_else(String::new, |base| base.r#ref.clone()),
        fork,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_scp_like_ssh_syntax_parses() {
        // The shape `git remote add` writes for an ssh GitHub origin.
        let repo =
            parse_github_remote("git@github.com:taskiq-python/taskiq.git").expect("the remote");
        assert_eq!(repo.owner, "taskiq-python");
        assert_eq!(repo.name, "taskiq");
        // No user, no `.git` suffix: the same repository all the same.
        let repo = parse_github_remote("github.com:owner/repo").expect("the remote");
        assert_eq!((repo.owner.as_str(), repo.name.as_str()), ("owner", "repo"));
    }

    #[test]
    fn the_url_forms_parse_their_repository() {
        let cases = [
            "https://github.com/owner/repo.git",
            "https://github.com/owner/repo",
            "http://github.com/owner/repo.git",
            "ssh://git@github.com/owner/repo.git",
            "ssh://github.com/owner/repo.git",
            "git://github.com/owner/repo.git",
        ];
        for url in cases {
            let repo = parse_github_remote(url).unwrap_or_else(|| panic!("{url}"));
            assert_eq!(
                (repo.owner.as_str(), repo.name.as_str()),
                ("owner", "repo"),
                "{url}"
            );
        }
        // Trailing slashes and surrounding whitespace ride along.
        let repo =
            parse_github_remote("  https://github.com/owner/repo.git/  ").expect("the remote");
        assert_eq!((repo.owner.as_str(), repo.name.as_str()), ("owner", "repo"));
    }

    #[test]
    fn the_host_is_matched_case_insensitively() {
        let repo = parse_github_remote("git@GitHub.COM:owner/repo.git").expect("the remote");
        assert_eq!(repo.owner, "owner");
    }

    #[test]
    fn anything_that_is_no_github_remote_parses_to_none() {
        for url in [
            // Another forge.
            "git@gitlab.com:owner/repo.git",
            "https://gitlab.com/owner/repo.git",
            // A self-hosted git.
            "ssh://git@internal.example.com:7999/owner/repo.git",
            // Malformed and empty.
            "",
            "   ",
            "not a url",
            "https://github.com",
            "https://github.com/",
            "https://github.com/owner",
            "https://github.com/owner/repo/extra",
            "https://github.com//repo.git",
            "https://github.com/owner/.git",
            "ftp://github.com/owner/repo.git",
        ] {
            assert_eq!(parse_github_remote(url), None, "{url}");
        }
    }

    /// A pull-request list entry, the API's own shape.
    fn api_pr(json: &str) -> ApiPullRequest {
        serde_json::from_str(json).expect("the entry parses")
    }

    #[test]
    fn a_fork_pull_request_carries_its_fork() {
        let pr = to_pull_request(&api_pr(
            r#"{
                "number": 42,
                "title": "Add a thing",
                "user": { "login": "contributor" },
                "head": { "ref": "feature", "repo": { "full_name": "contributor/repo" } },
                "base": { "ref": "main", "repo": { "full_name": "owner/repo" } }
            }"#,
        ));
        assert_eq!(pr.number, 42);
        assert_eq!(pr.title, "Add a thing");
        assert_eq!(pr.author, "contributor");
        assert_eq!(pr.head_repo.as_deref(), Some("contributor/repo"));
        assert_eq!(pr.head_ref, "feature");
        assert_eq!(pr.base_ref, "main");
        assert!(pr.fork);
        assert_eq!(pr.label(), "#42 Add a thing");
    }

    #[test]
    fn a_same_repository_pull_request_is_no_fork() {
        let pr = to_pull_request(&api_pr(
            r#"{
                "number": 7,
                "title": "Fix",
                "user": { "login": "maintainer" },
                "head": { "ref": "fix", "repo": { "full_name": "owner/repo" } },
                "base": { "ref": "main", "repo": { "full_name": "owner/repo" } }
            }"#,
        ));
        assert!(!pr.fork);
        assert_eq!(pr.head_repo.as_deref(), Some("owner/repo"));
    }

    #[test]
    fn a_deleted_forks_pull_request_is_still_reviewable() {
        // GitHub reports no head repository once the fork is gone: the
        // PR stays a fork's (the commits lived outside the base) and
        // the row simply cannot name where they live.
        let pr = to_pull_request(&api_pr(
            r#"{
                "number": 9,
                "title": "Orphaned",
                "user": null,
                "head": { "ref": "ghost" },
                "base": { "ref": "main", "repo": { "full_name": "owner/repo" } }
            }"#,
        ));
        assert!(pr.fork);
        assert_eq!(pr.head_repo, None);
        assert_eq!(pr.head_ref, "ghost");
        assert_eq!(pr.author, "");
    }

    #[test]
    fn a_titleless_pull_request_labels_by_its_number_alone() {
        let pr = to_pull_request(&api_pr(
            r#"{ "number": 1, "title": "   ", "head": { "ref": "x" }, "base": { "ref": "main" } }"#,
        ));
        assert_eq!(pr.label(), "#1");
        // No base repository reported: the head side decides alone.
        assert!(pr.fork);
    }

    #[test]
    fn the_excerpt_names_the_complaint() {
        assert_eq!(
            excerpt(r#"{"message": "Bad credentials"}"#),
            r#"{"message": "Bad credentials"}"#
        );
        // The first non-blank line stands; nothing else does.
        assert_eq!(excerpt("\n  first line\nsecond\n"), "first line");
        assert_eq!(excerpt("   "), "");
        assert_eq!(excerpt(""), "");
    }

    /// The live API: the real GitHub, a real token, a repository with
    /// open pull requests. Run it by hand — `cargo nextest run
    /// --run-ignored` — with `REDIFF_GITHUB_TOKEN` set; it stays out of
    /// every ordinary suite run.
    #[test]
    #[ignore = "needs network and a GitHub token"]
    fn the_live_api_lists_open_pull_requests() {
        let token = std::env::var("REDIFF_GITHUB_TOKEN")
            .expect("REDIFF_GITHUB_TOKEN")
            .trim()
            .to_owned();
        assert!(!token.is_empty(), "REDIFF_GITHUB_TOKEN must not be blank");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let client = GithubClient::try_new(SecretString::from(token)).expect("client");
        let repo = GithubRepo {
            owner: "taskiq-python".to_owned(),
            name: "taskiq".to_owned(),
        };
        let pulls = runtime
            .block_on(client.list_open_pull_requests(&repo))
            .expect("the list");
        assert!(!pulls.is_empty(), "taskiq carries open pull requests");
        for pr in &pulls {
            println!("{} — fork: {}", pr.label(), pr.fork);
        }
    }
}
