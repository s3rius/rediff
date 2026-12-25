//! The GitHub integration: reading a repository's pull requests off
//! the GitHub API, and the git side of getting one onto the reviewer's
//! screen — the head commit of a fork included.
//!
//! Three halves live here and in [`crate::git`]:
//!
//! * [`GithubClient`] lists a repository's open pull requests, reads
//!   their discussions, reviews, and review threads, and publishes the
//!   review — every call riding octocrab's request pipeline (the
//!   bearer header, the retries, the redirects, the error mapping) over
//!   the workspace's reqwest transport. The poll's reads ride
//!   conditional requests: the last answer's `ETag` stands as
//!   `If-None-Match`, GitHub's 304 for an unchanged resource costs no
//!   rate limit, and the answer's body stands in the process's answer
//!   cache until the resource moves. The cache persists to a file the
//!   host app registers ([`set_answer_cache_file`]), so a restart's
//!   first reads ride the last session's `ETag`s instead of fetching
//!   every URL whole. The answers are read by this
//!   module's own shapes: the API's leniency — a null it may send, an
//!   account GitHub has lost, a state it has not spelled yet — stands
//!   in every read, and one unspelled field never rejects a whole
//!   answer. The review threads — GitHub's own grouping of a pull
//!   request's feedback into resolvable threads — ride the GraphQL
//!   side: [`GithubClient::fetch_review_threads`] reads them,
//!   [`GithubClient::set_review_thread_resolved`] stands their resolved
//!   state, and [`GithubClient::reply_to_review_comment`] answers
//!   them; [`review_counters`] joins the threads with the reviews for
//!   the sidebar's `resolved/total` counters.
//! * The OAuth device flow — [`request_device_code`] and
//!   [`await_device_authorization`], with [`refresh_access_token`]
//!   renewing the token when it expires — signs the user in. No
//!   credential is typed or kept in the config file: rediff asks
//!   GitHub for a device code, the user authorizes at the verification
//!   URI, and the poll lands an access token. The flow stays on
//!   reqwest's own form posts: octocrab's device flow names only the
//!   two waiting answers of the token endpoint — its `TokenResponse`
//!   carries no denial or expiry — and has no refresh grant, where
//!   this one classifies every answer GitHub sends.
//! * [`parse_github_remote`] tells whether a git remote is a GitHub
//!   repository at all, and which one — the origin URL decides whether
//!   the pull-request list appears.
//!
//! The head itself is git's business: GitHub mirrors every pull
//! request's head into `refs/pull/<number>/head` on the base
//! repository — the fork's commit included — which [`crate::git`]
//! fetches into rediff's own ref namespace.

use std::collections::HashMap;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use octocrab::Octocrab;
use secrecy::{ExposeSecret as _, SecretString};

use crate::{RediffError, error::RediffResult};

/// The API the client talks to: GitHub's REST API, versioned through
/// the request header rather than the URL path.
const API_BASE: &str = "https://api.github.com";
/// The accept every API call carries: the API's own JSON spelling.
const API_ACCEPT: &str = "application/vnd.github+json";
/// What a rejected bearer token says: the stored sign-in is dead —
/// expired, revoked, or renewed elsewhere — and only a fresh sign-in
/// brings it back.
const SIGN_IN_REJECTED: &str =
    "the GitHub API rejected the stored sign-in (401) — sign in again from Settings → GitHub";
/// Where a device + user code pair is requested: the OAuth device
/// flow's first step.
const DEVICE_CODE_URL: &str = "https://github.com/login/device/code";
/// Where the device flow polls for the access token — the endpoint
/// the web flow's code exchange also uses.
const TOKEN_URL: &str = "https://github.com/login/oauth/access_token";
/// The grant type the device flow's polls carry.
const DEVICE_FLOW_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";
/// rediff's registered OAuth app — the client ID the device flow
/// requests codes with. Public by nature: a client ID identifies the
/// app, it does not authenticate it.
pub const DEFAULT_CLIENT_ID: &str = "Ov23li7zSvbIDliMGLme";
/// The scope the sign-in asks for: `repo` is what reads private
/// repositories' pull requests — the whole point of signing in.
pub const DEVICE_FLOW_SCOPE: &str = "repo";
/// One page of the pull-request list: the newest hundred open
/// requests — a repository past that trims its list at the fetch, the
/// picker shows what it was given.
const PAGE_SIZE: u32 = 100;
/// The GraphQL query the review decisions ride: the repository's open
/// pull requests, newest first — the REST list's own shape — each over
/// its number and the review decision GitHub computes. One call
/// answers the whole list; a repository past the hundred trims the
/// same way the REST list does, its extra rows standing without the
/// badge.
const REVIEW_DECISIONS_QUERY: &str = r"query ReviewDecisions($owner: String!, $name: String!) {
  repository(owner: $owner, name: $name) {
    pullRequests(first: 100, states: OPEN, orderBy: {field: CREATED_AT, direction: DESC}) {
      nodes {
        number
        reviewDecision
      }
    }
  }
}";
/// The GraphQL query the review threads ride: the pull request's
/// [`reviewThreads`](https://docs.github.com/en/graphql/reference/objects#pullrequestreviewthread)
/// — each over its node ID, its resolved stand, and the side it was
/// placed on — with every comment it carries: both IDs the API's
/// operations key on (`databaseId` for the REST replies, the node ID
/// for the nesting), the author (nullable — a deleted account's
/// comment carries none), the text, the stamp, the anchor, and the
/// reply's parent. One page of a hundred threads; the fetch walks the
/// pages with the connection's own cursor. A thread carrying more than
/// a hundred comments stands with its first hundred — GitHub's own
/// threads stay far below that.
///
/// The schema's own spellings ride the query: `isResolved` is the
/// resolved stand, and a comment carries no side of its own — the
/// thread's `diffSide` is the side every comment in it rides.
const REVIEW_THREADS_QUERY: &str = r"query ReviewThreads($owner: String!, $name: String!, $number: Int!, $after: String) {
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) {
      reviewThreads(first: 100, after: $after) {
        pageInfo { hasNextPage endCursor }
        nodes {
          id
          isResolved
          diffSide
          comments(first: 100) {
            nodes {
              databaseId
              id
              body
              author { login avatarUrl }
              createdAt
              path
              line
              originalLine
              replyTo { id }
            }
          }
        }
      }
    }
  }
}";
/// The GraphQL query the merge method rides: the repository's three
/// merge flags, the merge method GitHub proposes for the viewer, and
/// the pull request's base branch — its rules (the rulesets' own
/// evaluation, `REQUIRED_LINEAR_HISTORY` standing merge commits out
/// whatever the repository's flags say) and its classic branch
/// protection rule's linear-history stand. The request GitHub does
/// not carry stands the answer without a pull request — the read
/// stands the repository's flags alone for it.
const MERGE_METHOD_QUERY: &str = r"query MergeMethod($owner: String!, $name: String!, $number: Int!) {
  repository(owner: $owner, name: $name) {
    mergeCommitAllowed
    squashMergeAllowed
    rebaseMergeAllowed
    viewerDefaultMergeMethod
    pullRequest(number: $number) {
      baseRef {
        branchProtectionRule { requiresLinearHistory }
        rules(first: 100) {
          nodes { type }
        }
      }
    }
  }
}";
/// The GraphQL mutation that resolves a review thread: the thread's
/// node ID is the whole input — the ID is global, the repository
/// follows from it. The answer carries the thread back, its resolved
/// stand read from it.
const RESOLVE_THREAD_MUTATION: &str = r"mutation ResolveReviewThread($threadId: ID!) {
  resolveReviewThread(input: { threadId: $threadId }) {
    thread { id isResolved }
  }
}";
/// The GraphQL mutation that un-resolves a review thread — the resolve
/// stood back down, keyed by the same thread node ID.
const UNRESOLVE_THREAD_MUTATION: &str = r"mutation UnresolveReviewThread($threadId: ID!) {
  unresolveReviewThread(input: { threadId: $threadId }) {
    thread { id isResolved }
  }
}";

/// A GitHub repository: the two path segments every repository URL
/// carries under the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubRepo {
    pub owner: String,
    pub name: String,
}

/// One open pull request, as the review flow and the picker read it.
/// The serde derives carry the picker's cache: the last fetched list
/// stands on disk between entries (see the desktop's `cache::pr`).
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
    /// The head commit's SHA — where the PR's head stands. Commits
    /// pushed to the PR move it: the pull-request watcher compares it
    /// against the last fetched list to notice the move. `None` when
    /// GitHub reports no head commit.
    #[serde(default)]
    pub head_sha: Option<String>,
    /// When GitHub last updated the PR — the API's `updated_at`, ISO
    /// 8601. A new comment, a review, a label change: anything that
    /// touches the PR moves it. The watcher reads the movement as
    /// activity the head alone does not tell of.
    #[serde(default)]
    pub updated_at: String,
    /// The verdict GitHub computes for the request — approved, or
    /// changes requested — `None` when no verdict stands (no review
    /// yet, reviews carrying none, or the decisions' read failed):
    /// the picker's row carries no badge then. The REST list itself
    /// carries none — the decisions' GraphQL read fills it in; the
    /// serde default stands the cache's older files up without it.
    #[serde(default)]
    pub review_decision: Option<ReviewDecision>,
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

/// The review verdict GitHub computes for a pull request — the answer
/// the picker's row reads at a glance: approved, or changes requested.
///
/// GitHub's own decision, not a derivation from the raw reviews: the
/// dismissals, the stale reviews (commits pushed after the review
/// landed), and the repository's required-review rules all stand
/// behind it. The serde derive rides the picker's cache with the row's
/// own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ReviewDecision {
    /// An approving review stands and no outstanding one requests
    /// changes.
    Approved,
    /// An outstanding review requests changes.
    ChangesRequested,
}

/// The event a submitted pull-request review carries: the verdict the
/// reviewer renders — approve, request changes (the API's rejection),
/// or comment without a verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewEvent {
    /// Approve the pull request.
    Approve,
    /// Request changes — the API's word for rejecting a review.
    RequestChanges,
    /// Comment without a verdict — the review body and its comments
    /// stand alone, approving nothing.
    Comment,
}

impl ReviewEvent {
    /// The event as the API spells it: `APPROVE` / `REQUEST_CHANGES` /
    /// `COMMENT`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Approve => "APPROVE",
            Self::RequestChanges => "REQUEST_CHANGES",
            Self::Comment => "COMMENT",
        }
    }
}

/// The method a pull request merges by — GitHub's own three: a merge
/// commit, a squash, or a rebase.
///
/// The REST merge endpoint's `merge_method`, the GraphQL repository's
/// merge flags (`mergeCommitAllowed`, `squashMergeAllowed`,
/// `rebaseMergeAllowed`), and the viewer's default spell the same
/// three.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeMethod {
    /// A merge commit — the branch's whole history stands.
    Merge,
    /// The head's commits squashed into one on the base.
    Squash,
    /// The head rebased onto the base branch.
    Rebase,
}

impl MergeMethod {
    /// The method as the REST merge endpoint spells it: `merge` /
    /// `squash` / `rebase`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Merge => "merge",
            Self::Squash => "squash",
            Self::Rebase => "rebase",
        }
    }

    /// The first of `methods` GitHub's own order prefers — the merge
    /// commit before the squash before the rebase, the order GitHub's
    /// merge box lists the allowed methods in. `None` when no method
    /// stands: the merge endpoint's own default rides then, and
    /// GitHub's refusal names what it stands against.
    #[must_use]
    pub fn preferred(methods: &[Self]) -> Option<Self> {
        [Self::Merge, Self::Squash, Self::Rebase]
            .into_iter()
            .find(|method| methods.contains(method))
    }

    /// The GraphQL read's spelling — `MERGE`, `SQUASH`, `REBASE` —
    /// into the method; a spelling GitHub has not stood stands
    /// nothing.
    fn from_graphql(spelling: &str) -> Option<Self> {
        match spelling.trim().to_uppercase().as_str() {
            "MERGE" => Some(Self::Merge),
            "SQUASH" => Some(Self::Squash),
            "REBASE" => Some(Self::Rebase),
            _ => None,
        }
    }
}

/// The side of a diff an inline review comment rides: the original
/// (the PR's base side, the API's `LEFT`) or the modified (the head
/// side, `RIGHT`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ReviewCommentSide {
    /// The comment sits on a line of the original side.
    #[serde(rename = "LEFT")]
    Original,
    /// The comment sits on a line of the modified side.
    #[serde(rename = "RIGHT")]
    Modified,
}

impl ReviewCommentSide {
    /// The side as the API spells it: `LEFT` / `RIGHT`.
    const fn as_str(self) -> &'static str {
        match self {
            Self::Original => "LEFT",
            Self::Modified => "RIGHT",
        }
    }
}

/// One inline review comment: the file it speaks to, the side and the
/// line it anchors at, and the comment's text. The line is the range's
/// last line — GitHub's own anchor for a multi-line comment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewComment {
    /// The repository-relative file path.
    pub path: String,
    /// The diff side the comment rides.
    pub side: ReviewCommentSide,
    /// The one-based line in that side's blob — the anchored line.
    pub line: u32,
    /// The comment's text.
    pub body: String,
}

/// One conversation comment on a pull request — posted on the request
/// itself rather than on a line of its diff.
///
/// A bot's summary, a reviewer's question, anything the conversation
/// carries: the comments the API's issue endpoint lists for the
/// request. They stand apart from the diff's inline comments and the
/// review threads, which ride lines and ride their own fetches. The
/// serde derives ride the discussion's own.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PullRequestComment {
    /// The comment's ID — GitHub's own, stable across edits.
    pub id: u64,
    /// The author's login; empty when GitHub reports no user (a
    /// deleted account).
    pub author: String,
    /// The author's avatar image URL, when GitHub reports one.
    pub avatar_url: Option<String>,
    /// The comment's text — Markdown, as GitHub carries it.
    pub body: String,
    /// When the comment was posted — the API's `created_at`, ISO 8601.
    pub created_at: String,
}

/// A pull request's own page — the review screen's Overview sheet
/// reads it: the request's opening, the two ends it stands between,
/// and the conversation comments posted on the request itself.
///
/// The description carries its author, the time it was posted, and
/// the Markdown body; the ends carry the head repository, both
/// branches' names, and the fork flag the picker's row reads. The
/// reviews and the review threads ride their own fetches — the
/// discussion carries none of their feedback.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PullRequestDiscussion {
    /// The pull request's description — Markdown, as GitHub carries it;
    /// empty when the author left it blank.
    pub body: String,
    /// The author's login; empty when GitHub reports no user (a
    /// deleted account).
    pub author: String,
    /// The author's avatar image URL, when GitHub reports one.
    pub author_avatar: Option<String>,
    /// When the pull request was opened — the API's `created_at`,
    /// ISO 8601. The description's timestamp reads it.
    pub created_at: String,
    /// `owner/name` of the repository holding the head commits — the
    /// fork, for a fork PR. `None` when GitHub reports no head
    /// repository (a deleted fork): the sheet simply cannot name where
    /// the commits live.
    pub head_repo: Option<String>,
    /// The head branch's name in its repository.
    pub head_ref: String,
    /// The branch the PR merges into.
    pub base_ref: String,
    /// Whether the head lives outside the base repository — a fork —
    /// or GitHub reports no head repository at all.
    pub fork: bool,
    /// The conversation comments, oldest first — the ones posted on
    /// the request itself.
    pub comments: Vec<PullRequestComment>,
}

/// The state a submitted review carries — the API's own spelling.
///
/// The verdict the reviewer left: [`ReviewState::Approved`] or
/// [`ReviewState::ChangesRequested`]; a review that only commented
/// carries neither. A dismissed review stood once but its verdict no
/// longer counts; a pending one has not landed yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ReviewState {
    /// Approve the pull request.
    Approved,
    /// Request changes — the API's word for rejecting a review.
    ChangesRequested,
    /// Comment without a verdict.
    Commented,
    /// The review was dismissed — its verdict no longer stands.
    Dismissed,
    /// The review has not been submitted yet.
    Pending,
}

impl ReviewState {
    /// The state read from the API's own string: the five spellings
    /// map themselves, and any state the API has not spelled yet stands
    /// as [`ReviewState::Commented`] — a state we cannot name carries
    /// no verdict we could render, and one review's unknown must not
    /// fail the whole list.
    fn from_api(state: &str) -> Self {
        match state.trim().to_uppercase().as_str() {
            "APPROVED" => Self::Approved,
            "CHANGES_REQUESTED" => Self::ChangesRequested,
            "DISMISSED" => Self::Dismissed,
            "PENDING" => Self::Pending,
            // COMMENTED — and anything unspelled — stands as a comment.
            _ => Self::Commented,
        }
    }

    /// Whether the state carries a verdict: an approval or a request
    /// for changes. A comment, a dismissal, and a pending review carry
    /// none — the verdict they stood has gone or has not landed.
    #[must_use]
    pub const fn is_verdict(self) -> bool {
        matches!(self, Self::Approved | Self::ChangesRequested)
    }
}

/// The verdict a pull request's reviews stand — the answer the header
/// gives at a glance: approved, or changes requested.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PullRequestVerdict {
    /// An outstanding approval stands — and no outstanding request for
    /// changes.
    Approved,
    /// An outstanding request for changes stands: the blocking verdict
    /// outranks the approving one, GitHub's merge box doing the same.
    ChangesRequested,
}

/// The verdict `reviews` stand: a request for changes when an
/// outstanding one does, an approval when an outstanding one does and
/// no request stands.
///
/// Dismissed reviews carry no verdict — theirs was withdrawn — and
/// neither do comments or pending reviews. An empty list, or one
/// carrying no verdict, stands nothing.
#[must_use]
pub fn review_verdict(reviews: &[PullRequestReview]) -> Option<PullRequestVerdict> {
    let mut approved = false;
    let mut changes_requested = false;
    for review in reviews {
        match review.state {
            ReviewState::Approved => approved = true,
            ReviewState::ChangesRequested => changes_requested = true,
            _ => {}
        }
    }
    match (approved, changes_requested) {
        (_, true) => Some(PullRequestVerdict::ChangesRequested),
        (true, false) => Some(PullRequestVerdict::Approved),
        _ => None,
    }
}

/// One inline comment riding a review — anchored at a file and a line
/// of its diff.
///
/// The review page's threads carry the pull request's inline feedback:
/// each thread's comments ride lines, unlike the issue and conversation
/// comments, which appear nowhere on the page. The serde derives ride
/// the review's own: the cache stands reviews between sessions (see the
/// desktop's `cache::reviews`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ReviewThreadComment {
    /// The comment's ID — GitHub's own, stable across edits.
    pub id: u64,
    /// The author's login; empty when GitHub reports no user (a
    /// deleted account).
    pub author: String,
    /// The author's avatar image URL, when GitHub reports one.
    pub avatar_url: Option<String>,
    /// The comment's text — Markdown, as GitHub carries it.
    pub body: String,
    /// When the comment was posted — the API's `created_at`, ISO 8601.
    pub created_at: String,
    /// The repository-relative file path the comment speaks to.
    pub path: String,
    /// The anchor line on the side the comment rides — `None` when
    /// GitHub reports none (the anchor moved or went out-of-date).
    pub line: Option<u32>,
    /// The side of the diff the comment rides.
    pub side: ReviewCommentSide,
}

/// One submitted review of a pull request: the verdict the reviewer
/// left, the optional message that rode it, and the review's inline
/// comments — oldest first.
///
/// The serde derives carry the review cache: the last fetched reviews
/// stand on disk between sessions (see the desktop's `cache::reviews`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PullRequestReview {
    /// The review's ID — GitHub's own; the review comments key under
    /// it.
    pub id: u64,
    /// The reviewer's login; empty when GitHub reports no user (a
    /// deleted account).
    pub author: String,
    /// The reviewer's avatar image URL, when GitHub reports one.
    pub avatar_url: Option<String>,
    /// The verdict the review carries.
    pub state: ReviewState,
    /// The review's message — Markdown, as GitHub carries it; empty
    /// when the reviewer left the body blank.
    pub body: String,
    /// When the review was submitted — the API's `submitted_at`, ISO
    /// 8601; `None` while the review stands pending (the list endpoint
    /// answers submitted ones, but the shape allows it).
    pub submitted_at: Option<String>,
    /// The review's inline comments, oldest first — the ones anchored
    /// at lines of the request's diff.
    pub comments: Vec<ReviewThreadComment>,
}

/// One GitHub review thread: the resolved state and the comments it
/// carries — the shape the GraphQL `reviewThreads` read answers with,
/// and the one the review screen renders its feedback in.
///
/// A thread is GitHub's own grouping: the root comment and every reply
/// beneath it, standing or un-resolved as a whole. The review screen
/// renders each thread at its anchor line; the resolve mutations key on
/// the node ID, the replies on the comments' database IDs.
///
/// The serde derives carry the thread cache: the last fetched threads
/// stand on disk between sessions (see the desktop's `cache::threads`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ReviewThread {
    /// The thread's GraphQL node ID — the resolve and unresolve
    /// mutations key on it.
    pub node_id: String,
    /// Whether GitHub marks the thread resolved.
    pub resolved: bool,
    /// The thread's comments in the order GitHub sent them — the root
    /// first, its replies beneath.
    pub comments: Vec<ThreadComment>,
}

/// One comment inside a [`ReviewThread`] — the GraphQL shape of a
/// review comment, carrying both IDs the API's operations key on.
///
/// The [`ThreadComment::database_id`] is the REST side's key — the
/// replies endpoint posts under it — and the [`ThreadComment::node_id`]
/// is the GraphQL side's, which the reply nesting reads. The comment
/// rides the thread's side: GraphQL carries no side per comment, the
/// thread's own `diffSide` standing for every comment in it.
///
/// The serde derives ride the thread's: the cache stands threads
/// between sessions exactly as they fell.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ThreadComment {
    /// The comment's REST database ID — the replies endpoint's key.
    pub database_id: u64,
    /// The comment's GraphQL node ID — the reply nesting's key.
    pub node_id: String,
    /// The author's login; empty when GitHub reports no user (a
    /// deleted account).
    pub author: String,
    /// The author's avatar image URL, when GitHub reports one.
    pub avatar_url: Option<String>,
    /// The comment's text — Markdown, as GitHub carries it.
    pub body: String,
    /// When the comment was posted — GraphQL's `createdAt`, ISO 8601.
    pub created_at: String,
    /// The repository-relative file path the comment speaks to.
    pub path: String,
    /// The anchor line — the range's last line for a multi-line
    /// comment, `None` for a file-level thread (GitHub reports neither
    /// side's line for those).
    pub line: Option<u32>,
    /// The side of the diff the comment rides — the thread's own side.
    pub side: ReviewCommentSide,
    /// The node ID of the comment this one replies to; `None` for a
    /// thread's root comment.
    pub reply_to: Option<String>,
}

/// A review's inline-comment counts for the sidebar's row.
///
/// How many of the review's comments stand in threads GitHub marks
/// resolved, and how many it carries altogether — replies included. A
/// review without inline comments stands `0/0`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReviewCounters {
    /// The comments whose thread stands resolved.
    pub resolved: usize,
    /// Every comment the review carries, replies included.
    pub total: usize,
}

/// The resolution index the attribution join rides on: each thread
/// comment's database ID mapped to whether the thread carrying it
/// stands resolved.
///
/// A comment rides exactly one thread, so the map carries one entry
/// per comment every thread answers with; a comment no thread carries
/// stands out of it — the readers count it unresolved, the honest
/// default for a thread the fetch never answered.
#[must_use]
pub fn thread_resolution_index(threads: &[ReviewThread]) -> std::collections::HashMap<u64, bool> {
    threads
        .iter()
        .flat_map(|thread| {
            thread
                .comments
                .iter()
                .map(move |comment| (comment.database_id, thread.resolved))
        })
        .collect()
}

/// The comment counters for each of `reviews`, keyed by the review's
/// ID — the join the sidebar's rows read.
///
/// The attribution rides the REST side: each review stands with the
/// comments its own post carried (`pull_request_review_id`, joined at
/// fetch time), replies included — and each comment's database ID
/// finds its thread's resolved stand in [`thread_resolution_index`]. A
/// comment whose thread the threads' answer never carried counts toward
/// the total alone. The GraphQL side carries no review attribution of
/// its own worth the join's keep — the REST list runs beside the
/// threads' fetch every poll cycle anyway — so the join is the chosen
/// path, both answers fetched per cycle.
#[must_use]
pub fn review_counters(
    reviews: &[PullRequestReview],
    threads: &[ReviewThread],
) -> std::collections::HashMap<u64, ReviewCounters> {
    let resolution = thread_resolution_index(threads);
    reviews
        .iter()
        .map(|review| {
            let total = review.comments.len();
            let resolved = review
                .comments
                .iter()
                .filter(|comment| resolution.get(&comment.id).copied().unwrap_or(false))
                .count();
            (review.id, ReviewCounters { resolved, total })
        })
        .collect()
}

/// One check run on a commit, as the review sidebar reads it.
///
/// Lenient: every field GitHub may omit or misspell degrades silently —
/// the raw strings stand as the API sent them, and the UI folds them
/// into the display states its icons name.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CheckRun {
    /// The check run's ID — the row's identity.
    pub id: u64,
    /// The check's name — for Actions jobs, the job name ("build").
    pub name: String,
    /// GitHub's raw `status`: `queued` | `waiting` | `requested` |
    /// `pending` | `in_progress` | `completed`. Kept raw; the UI maps
    /// it.
    pub status: String,
    /// GitHub's raw `conclusion` when completed: `success` |
    /// `failure` | `neutral` | `cancelled` | `skipped` | `timed_out` |
    /// `action_required` | `stale`. `None` while the check runs.
    pub conclusion: Option<String>,
    /// The check page on GitHub — the URL routing opens.
    pub html_url: Option<String>,
    /// `app.slug` — "github-actions" routes to the log sheet,
    /// anything else (or absent) to the URL alone.
    pub app_slug: Option<String>,
    /// The check suite the run belongs to — the log chain's anchor.
    pub check_suite_id: Option<u64>,
    /// When the check started — ISO 8601; `None` while it waits.
    pub started_at: Option<String>,
    /// When the check completed — ISO 8601; `None` while it runs.
    pub completed_at: Option<String>,
}

/// A workflow run awaiting approval — the fork and first-time-
/// contributor gate GitHub sets before a run from a public fork starts.
///
/// A waiting run is a workflow run, not a check run: its jobs — and
/// therefore its check runs — do not exist until it is approved, so the
/// Checks API never carries it and the Checks section would not stand
/// it but for this. The sidebar stands one as a row over an approve
/// action; the run's ID keys the approval.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingWorkflowRun {
    /// The run's ID — the approval's key.
    pub id: u64,
    /// The run's name — the workflow's own name when it carries one,
    /// the run's title behind it, and a bare fallback behind that.
    pub name: String,
    /// The run's GitHub page — the URL the row opens.
    pub html_url: Option<String>,
}

/// One check's job logs: the job GitHub carries behind the clicked
/// check run, over its log text when it could be had — the checks
/// sheet's whole content.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WorkflowJobLog {
    /// The workflow's name ("CI") — the sheet's title prefix.
    pub workflow_name: Option<String>,
    /// The job's own name — Actions spells the check's name after it.
    pub name: String,
    /// Raw job status: `queued` | `in_progress` | `completed` |
    /// `waiting` | …
    pub status: String,
    /// GitHub's raw `conclusion` when the job completed.
    pub conclusion: Option<String>,
    /// When the job started — ISO 8601; `None` while it waits. The
    /// sheet header's duration reads it.
    pub started_at: Option<String>,
    /// When the job completed — ISO 8601; `None` while it runs.
    pub completed_at: Option<String>,
    /// The job's log text — `None` when the job has not completed or
    /// GitHub would not serve it; `error` says which.
    pub text: Option<String>,
    /// The complaint when the job's logs could not be had.
    pub error: Option<String>,
    /// The job's steps — GitHub's own sections over the log's lines.
    /// The sheet stands the log's text as itself — groups and lines,
    /// nothing over them — so the steps ride as data alone: an old
    /// cache standing no steps reads as none.
    #[serde(default)]
    pub steps: Vec<WorkflowJobStep>,
}

/// One step of a workflow job: GitHub's own section over the job's
/// log — the step's name, its raw state, and its stamps.
///
/// The sheet does not read them: the log's text carries its own
/// structure, and the rendering stands exactly it. The steps ride as
/// data — fetched, cached, faithful to what GitHub served.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WorkflowJobStep {
    /// The step's name ("Set up job", "Run pytest check", …).
    #[serde(default)]
    pub name: String,
    /// GitHub's raw `status`: `in_progress` | `completed` | …
    #[serde(default)]
    pub status: String,
    /// GitHub's raw `conclusion` when the step completed; `None` while
    /// it runs or stands skipped.
    #[serde(default)]
    pub conclusion: Option<String>,
    /// When the step started — ISO 8601.
    #[serde(default)]
    pub started_at: Option<String>,
    /// When the step completed — ISO 8601; `None` while it runs.
    #[serde(default)]
    pub completed_at: Option<String>,
}

/// The JSON the review-submission API carries: the commit the review
/// weighs, the event, the optional review body, and the inline comments.
/// Pure construction — the shape a test can pin without a network.
fn review_payload(
    commit_id: &str,
    event: ReviewEvent,
    body: Option<&str>,
    comments: &[ReviewComment],
) -> serde_json::Value {
    serde_json::json!({
        "commit_id": commit_id,
        "event": event.as_str(),
        "body": body.unwrap_or(""),
        "comments": comments.iter().map(comment_payload).collect::<Vec<_>>(),
    })
}

/// One inline comment as the API's JSON entry: path, side, line, body.
fn comment_payload(comment: &ReviewComment) -> serde_json::Value {
    serde_json::json!({
        "path": comment.path,
        "side": comment.side.as_str(),
        "line": comment.line,
        "body": comment.body,
    })
}

/// The JSON the replies API carries: the reply's text under the body.
/// Pure construction — the shape a test can pin without a network.
fn reply_payload(body: &str) -> serde_json::Value {
    serde_json::json!({ "body": body })
}

/// The JSON the resolve mutations carry: the query the stand picks —
/// resolve or unresolve — and the thread's node ID as the whole
/// variable. Pure construction — the shape a test can pin without a
/// network.
fn resolve_thread_payload(thread_id: &str, resolved: bool) -> serde_json::Value {
    let query = if resolved {
        RESOLVE_THREAD_MUTATION
    } else {
        UNRESOLVE_THREAD_MUTATION
    };
    serde_json::json!({
        "query": query,
        "variables": { "threadId": thread_id },
    })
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

/// The HTTP stack every GitHub call rides: the workspace's — rustls
/// over the system certificate store — with rediff's user agent. A
/// client that cannot build is an environment failure, surfaced as one.
fn http_client() -> RediffResult<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(user_agent())
        .build()
        .map_err(|err| RediffError::GitHub(format!("cannot build the GitHub client: {err}")))
}

/// rediff's user agent — the identity every GitHub call carries; the
/// API requires one.
fn user_agent() -> String {
    concat!("rediff/", env!("CARGO_PKG_VERSION")).to_owned()
}

/// The octocrab client every API call rides: the HTTP stack above as
/// its transport, authenticated with the bearer token, carrying
/// rediff's user agent and the API's JSON accept — octocrab's own
/// default user agent stands replaced by the former. A client that
/// cannot build is an environment failure, surfaced as one.
fn api_client(token: SecretString) -> RediffResult<Octocrab> {
    let http = http_client()?;
    Octocrab::builder()
        .personal_token(token)
        .add_header(reqwest::header::USER_AGENT, user_agent())
        .add_header(reqwest::header::ACCEPT, API_ACCEPT.to_owned())
        .build_with_reqwest(http)
        .map_err(|err| RediffError::GitHub(format!("cannot build the GitHub client: {err}")))
}

// ----------------------------------------------------------------------
// The conditional reads' answer cache
// ----------------------------------------------------------------------

/// One stored answer: the `ETag` GitHub's own answer carried and the
/// body it carried. The cache keys on the request URL — the same URL
/// reads the same resource, and the stored pair stands the next read's
/// conditional ask.
#[derive(Clone)]
struct CachedAnswer {
    /// The `ETag` header exactly as GitHub sent it — quotes and all —
    /// sent back verbatim as the next read's `If-None-Match`.
    etag: String,
    /// The body the `ETag` identified: the parse's raw material when
    /// GitHub answers 304 and carries none of its own.
    body: String,
    /// The least-recently-used ordering key: the [`next_tick`] the
    /// answer stood or was last read at. A read touches the answer, so
    /// the eviction spares the URLs the polls ride.
    last_used: u64,
    /// The unix seconds the answer stood — the persisted file's own
    /// ordering key, carried across restarts so the oldest-stored
    /// answer is the first to fall.
    stored_at: u64,
}

/// The most answers the cache stands at once. The poll's URLs are a
/// handful per repository and pull request; the cap stands the
/// process's memory bounded — past the cap the least-recently-used
/// answer falls, one entry at a time, so a cache under poll load keeps
/// standing the hot URLs' `ETag`s instead of clearing whole and making
/// the next round of reads fetch every URL anew.
const ANSWER_CACHE_MAX: usize = 64;

/// The tick counter the answers' `last_used` rides: monotonic, one per
/// stand or read — the ordering key of the eviction.
static ANSWER_TICK: AtomicU64 = AtomicU64::new(0);

/// The next tick: every stand and read takes one, so the counters only
/// ever grow.
fn next_tick() -> u64 {
    ANSWER_TICK.fetch_add(1, Ordering::Relaxed) + 1
}

/// The unix seconds as the persisted answers' stamps.
fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// The process's stored answers, keyed by request URL. Every read
/// rides the GitHub pool's one thread — the jobs run one at a time —
/// and the mutex stands the rare concurrent reach anyway. A poisoned
/// lock stands its contents over: the cache holds nothing but answers
/// and their stamps, and a panic anywhere else in the process has
/// already said whatever it had to say.
static ANSWER_CACHE: OnceLock<Mutex<HashMap<String, CachedAnswer>>> = OnceLock::new();

/// The cache as it stands — built on the first reach.
fn answer_cache() -> &'static Mutex<HashMap<String, CachedAnswer>> {
    ANSWER_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The lock over the cache, its contents stood over a poisoned lock.
fn answer_cache_lock() -> std::sync::MutexGuard<'static, HashMap<String, CachedAnswer>> {
    answer_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The `ETag` GitHub's last answer for `url` carried, when one stands —
/// the next read's `If-None-Match`. The read touches the answer: the
/// URL the polls ride stands out of the eviction's reach.
fn cached_etag(url: &str) -> Option<String> {
    let mut cache = answer_cache_lock();
    let etag = cache.get_mut(url).map(|answer| {
        answer.last_used = next_tick();
        answer.etag.clone()
    });
    // The guard falls the moment the touch is done — the poll's
    // reads must not queue behind a clone.
    drop(cache);
    etag
}

/// The body the cache stands for `url`, when one stands — the 304's
/// parse's raw material. The read touches the answer, as
/// [`cached_etag`]'s does.
fn cached_body(url: &str) -> Option<String> {
    let mut cache = answer_cache_lock();
    let body = cache.get_mut(url).map(|answer| {
        answer.last_used = next_tick();
        answer.body.clone()
    });
    // The guard falls the moment the touch is done, as in
    // [`cached_etag`].
    drop(cache);
    body
}

/// Stand `etag` and `body` as the stored answer for `url`, through
/// [`insert_answer`] — and stand the cache's whole shape out to the
/// persisted file, when one is registered.
fn store_answer(url: &str, etag: &str, body: &str) {
    let snapshot = {
        let mut cache = answer_cache_lock();
        insert_answer(
            &mut cache,
            url,
            CachedAnswer {
                etag: etag.to_owned(),
                body: body.to_owned(),
                last_used: next_tick(),
                stored_at: unix_now(),
            },
        );
        cache.clone()
    };
    flush_persisted(&snapshot);
}

/// Stand the answer for `url` in `cache`. A store over a standing URL
/// replaces it — the cache does not grow. A store of a new URL past the
/// cap ([`ANSWER_CACHE_MAX`]) takes the least-recently-used answer down
/// to make room: one entry falls at a time, so the hot URLs' `ETag`s
/// stand under poll load. The bound's own shape, stood pure so a test
/// can pin it without riding the process's cache.
fn insert_answer(cache: &mut HashMap<String, CachedAnswer>, url: &str, answer: CachedAnswer) {
    if !cache.contains_key(url)
        && cache.len() >= ANSWER_CACHE_MAX
        && let Some(victim) = cache
            .iter()
            .min_by_key(|(_, standing)| standing.last_used)
            .map(|(victim, _)| victim.clone())
    {
        tracing::debug!(
            "the answer cache stood full — the least-recently-used {victim} fell to make room"
        );
        cache.remove(&victim);
    }
    cache.insert(url.to_owned(), answer);
}

/// Forget `url`'s stored answer — a fresh answer carrying no `ETag`
/// stands nothing to condition on, and the old one must not ride. The
/// cache's shape stands out to the persisted file once it did.
fn forget_answer(url: &str) {
    let snapshot = {
        let mut cache = answer_cache_lock();
        if cache.remove(url).is_none() {
            return;
        }
        cache.clone()
    };
    flush_persisted(&snapshot);
}

// ----------------------------------------------------------------------
// The answer cache's persisted file
// ----------------------------------------------------------------------

/// The file the answer cache persists to, as the host app registered
/// it — `None` when no file stands registered and the cache is the
/// process's memory alone, as it ever was.
static ANSWER_CACHE_FILE: OnceLock<Option<PathBuf>> = OnceLock::new();

/// Register the file the answer cache persists across restarts: the
/// host app names it once at startup, and the stored answers seed the
/// cache.
///
/// The next read of a seeded URL rides its `ETag` as `If-None-Match`
/// instead of fetching whole.
///
/// `None` stands caching off: the cache is the process's memory alone.
/// A second registration stands ignored. The file is best-effort
/// through and through — a missing, unreadable, corrupt, or
/// old-version file is an empty cache, never a failure.
pub fn set_answer_cache_file(file: Option<PathBuf>) {
    if ANSWER_CACHE_FILE.set(file).is_err() {
        tracing::debug!("the answer cache file was already registered — standing ignored");
        return;
    }
    if let Some(Some(file)) = ANSWER_CACHE_FILE.get() {
        seed_from_file(file);
    }
}

/// Seed the process's cache from the persisted file: the stored
/// answers fill the keys nothing stands under yet — the process's own
/// answers are fresher than the file's — ordered by their stamps so
/// the oldest-stored answer carries the lowest tick and the eviction
/// spares the newest first.
fn seed_from_file(file: &Path) {
    let persisted = load_persisted(file);
    let mut ordered: Vec<(String, PersistedAnswer)> = persisted.answers.into_iter().collect();
    // The stamps decide the order, the URL breaking ties — the same
    // spelling the flush stands, so a reload reads the file back the
    // way it wrote it.
    ordered.sort_by(|(left_url, left), (right_url, right)| {
        left.stored_at
            .cmp(&right.stored_at)
            .then_with(|| left_url.cmp(right_url))
    });
    let seeded = ordered.len();
    let mut stood = 0usize;
    let mut cache = answer_cache_lock();
    for (index, (url, answer)) in ordered.into_iter().enumerate() {
        if cache.contains_key(&url) || answer.etag.is_empty() {
            continue;
        }
        cache.insert(
            url,
            CachedAnswer {
                etag: answer.etag,
                body: answer.body,
                // The position in the stamp order is the tick: every
                // seeded answer stands below the process's own, the
                // oldest-stored first to fall.
                last_used: u64::try_from(index).unwrap_or(u64::MAX),
                stored_at: answer.stored_at,
            },
        );
        stood += 1;
    }
    tracing::debug!(
        "the persisted answer cache {} stood {stood} of {seeded} answers up — the next reads of those URLs ride conditional asks",
        file.display()
    );
    // The guard falls with the seed done — the counter stands free of
    // it.
    drop(cache);
    // The tick counter stands above the seeded stamps — every live
    // stand or read after the seed outranks the seeded answers, so the
    // eviction spares the fresh and falls the stale, never the reverse.
    ANSWER_TICK.fetch_max(u64::try_from(seeded).unwrap_or(u64::MAX), Ordering::Relaxed);
}

/// One answer's persisted shape.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct PersistedAnswer {
    etag: String,
    body: String,
    /// The unix seconds the answer stood — the reload's ordering key.
    stored_at: u64,
}

/// The persisted file's envelope. The version stands with every write:
/// a read at a version it does not know stands simply nothing, and the
/// next round of reads refills the file.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct PersistedAnswers {
    version: u32,
    answers: HashMap<String, PersistedAnswer>,
}

/// The envelope's version, written with every file.
const PERSISTED_VERSION: u32 = 1;

/// The most bytes the persisted file may carry and still be read: a
/// hand-edited or enormous file stands no seed — the guard stands the
/// parse away from the memory it could blow.
const MAX_PERSISTED_BYTES: u64 = 16 * 1024 * 1024;

/// The file's answers, `HashMap::new()`'s empty on any failure — no
/// file, no read, no parse, a wrong version, an empty `ETag`: the cache
/// simply starts empty, as it does on a first run.
fn load_persisted(file: &Path) -> PersistedAnswers {
    let empty = || PersistedAnswers {
        version: PERSISTED_VERSION,
        answers: HashMap::new(),
    };
    let Ok(meta) = fs::metadata(file) else {
        return empty();
    };
    if meta.len() > MAX_PERSISTED_BYTES {
        tracing::warn!(
            "the persisted answer cache {} is too large to seed from",
            file.display()
        );
        return empty();
    }
    let Ok(raw) = fs::read_to_string(file) else {
        return empty();
    };
    let persisted: PersistedAnswers = match serde_json::from_str(&raw) {
        Ok(persisted) => persisted,
        Err(err) => {
            tracing::debug!("the persisted answer cache could not be read: {err}");
            return empty();
        }
    };
    if persisted.version != PERSISTED_VERSION {
        return empty();
    }
    persisted
}

/// The cache's answers spelled as the persisted envelope: the stamps
/// ride through, the ticks do not — they are the process's own.
fn to_persisted(cache: &HashMap<String, CachedAnswer>) -> PersistedAnswers {
    PersistedAnswers {
        version: PERSISTED_VERSION,
        answers: cache
            .iter()
            .map(|(url, answer)| {
                (
                    url.clone(),
                    PersistedAnswer {
                        etag: answer.etag.clone(),
                        body: answer.body.clone(),
                        stored_at: answer.stored_at,
                    },
                )
            })
            .collect(),
    }
}

/// Stand the cache's shape out to the persisted file, when one is
/// registered. Every failure is logged — the cache is an optimization,
/// never a requirement.
fn flush_persisted(cache: &HashMap<String, CachedAnswer>) {
    let Some(Some(file)) = ANSWER_CACHE_FILE.get() else {
        return;
    };
    let raw = match serde_json::to_string(&to_persisted(cache)) {
        Ok(raw) => raw,
        Err(err) => {
            tracing::warn!("the persisted answer cache could not be serialized: {err}");
            return;
        }
    };
    if write_persisted(file, &raw) {
        tracing::debug!(
            "the answer cache flushed {} answers to {}",
            cache.len(),
            file.display()
        );
    }
}

/// The atomic write under the flush: a temp file in the target's
/// directory renamed over the target, so an interrupted write never
/// leaves a half file. `true` when the file stands whole — every
/// failure path has already logged its complaint.
fn write_persisted(file: &Path, raw: &str) -> bool {
    let Some(dir) = file.parent() else {
        return false;
    };
    if let Err(err) = fs::create_dir_all(dir) {
        tracing::warn!("the persisted answer cache directory could not be created: {err}");
        return false;
    }
    let mut tmp = match tempfile::NamedTempFile::new_in(dir) {
        Ok(tmp) => tmp,
        Err(err) => {
            tracing::warn!(
                "the persisted answer cache temp file could not be created in {}: {err}",
                dir.display()
            );
            return false;
        }
    };
    if let Err(err) = tmp.write_all(raw.as_bytes()) {
        tracing::warn!("the persisted answer cache temp file could not be written: {err}");
        return false;
    }
    if let Err(err) = tmp.persist(file) {
        tracing::warn!(
            "the persisted answer cache could not be replaced: {}",
            err.error
        );
        return false;
    }
    true
}

/// The GitHub API client: one token, one octocrab client, every call
/// authenticated with it.
///
/// The calls ride octocrab's request pipeline — the bearer header, the
/// user agent, the retries, the redirects, and the error mapping — over
/// the workspace's reqwest transport; the answers are read by this
/// module's own shapes, the API's leniency standing in every read.
pub struct GithubClient {
    octo: Octocrab,
    /// The raw transport for the endpoints octocrab's JSON pipeline
    /// cannot read — the job-log endpoints answer plain text behind a
    /// redirect to a signed URL. Built by the same [`http_client`].
    http: reqwest::Client,
    /// The bearer token the raw calls carry — the same token the
    /// octocrab client was built with.
    token: SecretString,
}

impl GithubClient {
    /// The client for `token` — the access token the device flow
    /// issued (or [`refresh_access_token`] renewed). Both transports
    /// are built from the one token: the octocrab client for the
    /// API's JSON calls, the raw client for the text ones.
    pub fn try_new(token: SecretString) -> RediffResult<Self> {
        Ok(Self {
            http: http_client()?,
            octo: api_client(token.clone())?,
            token,
        })
    }

    /// GET `url` with the bearer token and rediff's user agent, reading
    /// the body as text — the log endpoints' shape: plain text behind a
    /// redirect to a signed URL, which octocrab's JSON pipeline cannot
    /// read. Redirects are followed (reqwest's default); the signed
    /// blob host is cross-domain and reqwest strips auth headers on
    /// cross-host redirects — the URL is pre-signed, so no auth stands
    /// there anyway. A failure names itself: a rejected sign-in in as
    /// many words, any other status with the body's first line, and a
    /// transport failure says it could not reach.
    async fn fetch_text(&self, url: &str) -> RediffResult<String> {
        let response = self
            .http
            .get(url)
            .bearer_auth(self.token.expose_secret())
            .send()
            .await
            .map_err(|err| RediffError::GitHub(format!("cannot reach the GitHub API: {err}")))?;
        let status = response.status();
        let body = response.text().await.map_err(|err| {
            RediffError::GitHub(format!("the GitHub API's answer could not be read: {err}"))
        })?;
        if status.is_success() {
            return Ok(body);
        }
        Err(github_status_error(status, &body))
    }

    /// GET `url` conditionally, reading the answer as JSON into `T` —
    /// the poll's reads ride it. The last answer's `ETag` rides as
    /// `If-None-Match` when one stands: GitHub answers an unchanged
    /// resource with 304 and carries no body of its own, and a 304
    /// costs no rate limit — the poll's steady state stands free
    /// until the resource moves. The fresh answer's `ETag` and body
    /// stand in the cache for the next read; an answer carrying no
    /// `ETag` stands nothing to condition on, and the old one is
    /// forgotten. A failure names itself the way every read's does:
    /// a rejected sign-in in as many words, any other status through
    /// the error map, and an answer that will not read named by its
    /// own `complaint`.
    async fn get_json<T: serde::de::DeserializeOwned>(
        &self,
        url: &str,
        complaint: &str,
    ) -> RediffResult<T> {
        let mut headers = reqwest::header::HeaderMap::new();
        if let Some(etag) = cached_etag(url) {
            // The ETag rode a header of its own: it stands a valid
            // header value — the ask stands down rather than fail the
            // read over an unreachable spelling.
            if let Ok(value) = etag.parse() {
                headers.insert("If-None-Match", value);
                tracing::debug!("asking {url} conditionally — the answer cache stands its ETag");
            }
        } else {
            tracing::debug!(
                "fetching {url} whole — the answer cache stands nothing to condition on"
            );
        }
        let response = self
            .octo
            ._get_with_headers(url, Some(headers))
            .await
            .map_err(|err| github_error(&err, complaint))?;
        let status = response.status();
        // The unchanged answer: GitHub says the stored body stands —
        // the parse reads it, no body of its own riding. A 304 the
        // cache stands no body for cannot stand: the ask carried an
        // ETag the cache issued, and the entry fell out from under
        // it — the read fails rather than guess.
        if status == reqwest::StatusCode::NOT_MODIFIED {
            let body = cached_body(url).ok_or_else(|| {
                github_status_error(status, "the cache stands no body for the ETag it was sent")
            })?;
            tracing::debug!(
                "the answer cache stood for {url}: the 304's stored body parses — no fetch, no rate limit"
            );
            return parse_json(&body, complaint);
        }
        if !status.is_success() {
            // The refusal rides the error map: a rejected sign-in in
            // as many words, any other status naming itself and the
            // complaint.
            octocrab::map_github_error(response)
                .await
                .map_err(|err| github_error(&err, complaint))?;
            // The map answers `Err` on every failure — a status that
            // failed and yet answered clean stands the complaint
            // rather than a body.
            return Err(github_status_error(status, ""));
        }
        // The fresh answer: its ETag stands for the next read's ask
        // when it carries one, its body rides into the parse.
        let etag = response
            .headers()
            .get("ETag")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let body = self.octo.body_to_string(response).await.map_err(|err| {
            RediffError::GitHub(format!("the GitHub API's answer could not be read: {err}"))
        })?;
        match etag {
            Some(etag) => {
                tracing::debug!(
                    "the answer for {url} stands fresh — its ETag and body cache for the next ask"
                );
                store_answer(url, &etag, &body);
            }
            None => forget_answer(url),
        }
        parse_json(&body, complaint)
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
        let pulls: Vec<ApiPullRequest> = self.get_json(&url, "is not a pull-request list").await?;
        Ok(pulls.iter().map(to_pull_request).collect())
    }

    /// The review verdicts GitHub computes for `repo`'s open pull
    /// requests, by number: one GraphQL call answers the whole list —
    /// `reviewDecision` is GitHub's own verdict, the dismissals, the
    /// stale reviews, and the repository's required-review rules
    /// accounted for. The picker's rows read it: whether a request was
    /// approved, at a glance from the list.
    ///
    /// GraphQL answers its errors with 200 — the envelope decides: an
    /// `errors` entry fails the read in as many words, and a node
    /// whose decision the API does not spell (`REVIEW_REQUIRED` — no
    /// verdict yet — and kin) stands out of the answer: the row
    /// carries no badge for it.
    pub async fn fetch_review_decisions(
        &self,
        repo: &GithubRepo,
    ) -> RediffResult<Vec<(u64, ReviewDecision)>> {
        let payload = serde_json::json!({
            "query": REVIEW_DECISIONS_QUERY,
            "variables": { "owner": repo.owner, "name": repo.name },
        });
        let envelope: ApiDecisionEnvelope = self
            .octo
            .post(&format!("{API_BASE}/graphql"), Some(&payload))
            .await
            .map_err(|err| github_error(&err, "is not a decisions answer"))?;
        decisions_from_envelope(envelope)
    }

    /// The head commit SHA of pull request `number` — the commit a
    /// review or an inline comment must be anchored at.
    pub async fn pull_request_head_sha(
        &self,
        repo: &GithubRepo,
        number: u64,
    ) -> RediffResult<String> {
        let url = format!(
            "{API_BASE}/repos/{}/{}/pulls/{number}",
            urlencoding::encode(&repo.owner),
            urlencoding::encode(&repo.name),
        );
        let pull: ApiPullRequest = self.get_json(&url, "is not a pull request").await?;
        pull.head
            .and_then(|head| head.sha)
            .filter(|sha| !sha.trim().is_empty())
            .map(|sha| sha.trim().to_owned())
            .ok_or_else(|| {
                RediffError::GitHub(format!("pull request #{number} reports no head commit"))
            })
    }

    /// Submit a review for pull request `number`: the review event,
    /// the optional review body, and the inline comments — all published
    /// as one review against `commit_id`, the head the review weighs.
    pub async fn submit_review(
        &self,
        repo: &GithubRepo,
        number: u64,
        commit_id: &str,
        event: ReviewEvent,
        body: Option<&str>,
        comments: &[ReviewComment],
    ) -> RediffResult<()> {
        let url = format!(
            "{API_BASE}/repos/{}/{}/pulls/{number}/reviews",
            urlencoding::encode(&repo.owner),
            urlencoding::encode(&repo.name),
        );
        let payload = review_payload(commit_id, event, body, comments);
        self.post_api_json(&url, &payload).await?;
        Ok(())
    }

    /// Post one inline review comment on pull request `number` on its
    /// own — not as part of a review. `commit_id` anchors it at the
    /// head the comment weighs. Answers with the new comment's ID —
    /// the deletion's key, stood beside the comment that carries it.
    pub async fn create_review_comment(
        &self,
        repo: &GithubRepo,
        number: u64,
        commit_id: &str,
        comment: &ReviewComment,
    ) -> RediffResult<u64> {
        let url = format!(
            "{API_BASE}/repos/{}/{}/pulls/{number}/comments",
            urlencoding::encode(&repo.owner),
            urlencoding::encode(&repo.name),
        );
        let payload = serde_json::json!({
            "body": comment.body,
            "commit_id": commit_id,
            "path": comment.path,
            "side": comment.side.as_str(),
            "line": comment.line,
        });
        let answer = self.post_api_json(&url, &payload).await?;
        answer
            .get("id")
            .and_then(serde_json::Value::as_u64)
            .ok_or_else(|| {
                RediffError::GitHub("the GitHub API's answer carries no comment id".to_owned())
            })
    }

    /// Delete the review comment `comment_id` carries — the comment
    /// the pull request's list names it under. A comment GitHub has
    /// already lost stands as deleted: the retry after a partial sync
    /// finds it gone and moves on, rather than failing over a
    /// comment that is no longer there.
    pub async fn delete_review_comment(
        &self,
        repo: &GithubRepo,
        comment_id: u64,
    ) -> RediffResult<()> {
        let url = format!(
            "{API_BASE}/repos/{}/{}/pulls/comments/{comment_id}",
            urlencoding::encode(&repo.owner),
            urlencoding::encode(&repo.name),
        );
        // The deletion answers no content — the raw response stands,
        // its status read by hand: the 404 of a comment GitHub has
        // already lost, any other failure through the error map.
        let response = self
            .octo
            ._delete(url.as_str(), None::<&()>)
            .await
            .map_err(|err| github_error(&err, "could not be read"))?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(());
        }
        octocrab::map_github_error(response)
            .await
            .map_err(|err| github_error(&err, "could not be read"))?;
        Ok(())
    }

    /// Rewrite the review comment `comment_id` carries' body — the
    /// REST comments endpoint, keyed by the comment's database ID, the
    /// reviewer's own comment under their own sign-in. The answer
    /// carries the edited comment; the call stands or falls by its
    /// status alone, GitHub's reading of the body riding the answer.
    pub async fn update_review_comment(
        &self,
        repo: &GithubRepo,
        comment_id: u64,
        body: &str,
    ) -> RediffResult<()> {
        let url = format!(
            "{API_BASE}/repos/{}/{}/pulls/comments/{comment_id}",
            urlencoding::encode(&repo.owner),
            urlencoding::encode(&repo.name),
        );
        let payload = serde_json::json!({ "body": body });
        // The PATCH answers the edited comment itself — a JSON value
        // the caller has no use for; the status carries the whole
        // story, and any complaint travels the error map.
        let _: serde_json::Value = self
            .octo
            .patch(&url, Some(&payload))
            .await
            .map_err(|err| github_error(&err, "is not an edited comment"))?;
        Ok(())
    }

    /// Delete the conversation comment `comment_id` carries — the
    /// comment posted on the request itself rather than on a line of
    /// its diff, the API's issue-comments endpoint keyed by the
    /// comment's ID. A comment GitHub has already lost stands as
    /// deleted: the retry after a partial sync finds it gone and
    /// moves on, rather than failing over a comment that is no
    /// longer there.
    pub async fn delete_conversation_comment(
        &self,
        repo: &GithubRepo,
        comment_id: u64,
    ) -> RediffResult<()> {
        let url = format!(
            "{API_BASE}/repos/{}/{}/issues/comments/{comment_id}",
            urlencoding::encode(&repo.owner),
            urlencoding::encode(&repo.name),
        );
        // The deletion answers no content — the raw response stands,
        // its status read by hand: the 404 of a comment GitHub has
        // already lost, any other failure through the error map.
        let response = self
            .octo
            ._delete(url.as_str(), None::<&()>)
            .await
            .map_err(|err| github_error(&err, "could not be read"))?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(());
        }
        octocrab::map_github_error(response)
            .await
            .map_err(|err| github_error(&err, "could not be read"))?;
        Ok(())
    }

    /// Rewrite the conversation comment `comment_id` carries' body —
    /// the API's issue-comments endpoint, keyed by the comment's ID,
    /// the reviewer's own comment under their own sign-in. The answer
    /// carries the edited comment; the call stands or falls by its
    /// status alone, GitHub's reading of the body riding the answer.
    pub async fn update_conversation_comment(
        &self,
        repo: &GithubRepo,
        comment_id: u64,
        body: &str,
    ) -> RediffResult<()> {
        let url = format!(
            "{API_BASE}/repos/{}/{}/issues/comments/{comment_id}",
            urlencoding::encode(&repo.owner),
            urlencoding::encode(&repo.name),
        );
        let payload = serde_json::json!({ "body": body });
        // The PATCH answers the edited comment itself — a JSON value
        // the caller has no use for; the status carries the whole
        // story, and any complaint travels the error map.
        let _: serde_json::Value = self
            .octo
            .patch(&url, Some(&payload))
            .await
            .map_err(|err| github_error(&err, "is not an edited comment"))?;
        Ok(())
    }

    /// The merge method GitHub takes for pull request `number`: the
    /// viewer's default when the repository allows it, else the first
    /// allowed in GitHub's preference order — the repository's flags
    /// and the base branch's rules (linear history standing merge
    /// commits out) weighed together in one read. `None` when no
    /// method stands allowed: the merge endpoint's own default rides
    /// then, and GitHub's refusal names what it stands against.
    pub async fn fetch_merge_method(
        &self,
        repo: &GithubRepo,
        number: u64,
    ) -> RediffResult<Option<MergeMethod>> {
        let payload = serde_json::json!({
            "query": MERGE_METHOD_QUERY,
            "variables": { "owner": repo.owner, "name": repo.name, "number": number },
        });
        let envelope: ApiMergeMethodEnvelope = self
            .octo
            .post(&format!("{API_BASE}/graphql"), Some(&payload))
            .await
            .map_err(|err| github_error(&err, "is not a merge-method answer"))?;
        merge_method_from_envelope(envelope)
    }

    /// Merge pull request `number` into the branch it merges into —
    /// the request's own merge endpoint, `method` standing the merge
    /// method to merge by (`None` standing the endpoint's own
    /// default). GitHub answers `200` with the merge commit when the
    /// merge lands; a request that will not merge (a method the
    /// repository stands against, a conflict, a branch-protection
    /// rule, or a reviewer without the repository's write access)
    /// refuses as the error map reads it.
    pub async fn merge_pull_request(
        &self,
        repo: &GithubRepo,
        number: u64,
        method: Option<MergeMethod>,
    ) -> RediffResult<()> {
        let url = format!(
            "{API_BASE}/repos/{}/{}/pulls/{number}/merge",
            urlencoding::encode(&repo.owner),
            urlencoding::encode(&repo.name),
        );
        // The merge answers with the merge commit itself — a JSON value
        // the caller has no use for; the status carries the whole
        // story, and any complaint travels the error map. The method
        // rides the body when one stands; the endpoint's own default
        // rides when none does.
        let payload = method.map_or_else(
            || serde_json::json!({}),
            |method| serde_json::json!({ "merge_method": method.as_str() }),
        );
        let _: serde_json::Value = self
            .octo
            .put(&url, Some(&payload))
            .await
            .map_err(|err| github_error(&err, "is not a merged pull request"))?;
        Ok(())
    }

    /// Close pull request `number` without merging it — the request's
    /// own update endpoint, the state standing closed. GitHub answers
    /// with the updated request when the close lands; a request that
    /// will not close (already merged, or a reviewer without the
    /// repository's write access) refuses as the error map reads it.
    pub async fn close_pull_request(&self, repo: &GithubRepo, number: u64) -> RediffResult<()> {
        let url = format!(
            "{API_BASE}/repos/{}/{}/pulls/{number}",
            urlencoding::encode(&repo.owner),
            urlencoding::encode(&repo.name),
        );
        let payload = serde_json::json!({ "state": "closed" });
        // The close answers with the updated request itself — a JSON
        // value the caller has no use for; the status carries the whole
        // story, and any complaint travels the error map.
        let _: serde_json::Value = self
            .octo
            .patch(&url, Some(&payload))
            .await
            .map_err(|err| github_error(&err, "is not a closed pull request"))?;
        Ok(())
    }

    /// The pull request's review comments, every page of them: the
    /// list the deletion match reads for comments published before
    /// their IDs were captured.
    pub async fn list_review_comments(
        &self,
        repo: &GithubRepo,
        number: u64,
    ) -> RediffResult<Vec<ListedReviewComment>> {
        let mut listed = Vec::new();
        let mut page = 1u32;
        loop {
            let url = format!(
                "{API_BASE}/repos/{}/{}/pulls/{number}/comments?per_page={PAGE_SIZE}&page={page}",
                urlencoding::encode(&repo.owner),
                urlencoding::encode(&repo.name),
            );
            let page_listed: Vec<ListedReviewComment> =
                self.get_json(&url, "is not a comment list").await?;
            let last = page_listed.len() < usize::try_from(PAGE_SIZE).unwrap_or(usize::MAX);
            listed.extend(page_listed);
            if last {
                break;
            }
            page += 1;
        }
        Ok(listed)
    }

    /// The pull request `number`'s own page: the request's details —
    /// the description, its author, the opening time, the two ends it
    /// stands between — over the conversation comments, every page of
    /// them. One read of the request's page and one walk of its
    /// comments; either failing fails the whole, the caller standing
    /// with whatever it held before.
    pub async fn fetch_pull_request_discussion(
        &self,
        repo: &GithubRepo,
        number: u64,
    ) -> RediffResult<PullRequestDiscussion> {
        let url = format!(
            "{API_BASE}/repos/{}/{}/pulls/{number}",
            urlencoding::encode(&repo.owner),
            urlencoding::encode(&repo.name),
        );
        let details: ApiPullRequestDetails =
            self.get_json(&url, "is not a pull-request page").await?;
        let comments = self.list_conversation_comments(repo, number).await?;
        Ok(to_pull_request_discussion(details, comments))
    }

    /// The conversation comments of pull request `number`, every page
    /// of them: the ones posted on the request itself — a bot's
    /// summary, a reviewer's question — not the diff's inline review
    /// comments. The API spells them issue comments: a pull request
    /// is an issue whose conversation the endpoint carries.
    async fn list_conversation_comments(
        &self,
        repo: &GithubRepo,
        number: u64,
    ) -> RediffResult<Vec<PullRequestComment>> {
        let mut listed = Vec::new();
        let mut page = 1u32;
        loop {
            let url = format!(
                "{API_BASE}/repos/{}/{}/issues/{number}/comments?per_page={PAGE_SIZE}&page={page}",
                urlencoding::encode(&repo.owner),
                urlencoding::encode(&repo.name),
            );
            let page_listed: Vec<ApiIssueComment> =
                self.get_json(&url, "is not a comment list").await?;
            let last = page_listed.len() < usize::try_from(PAGE_SIZE).unwrap_or(usize::MAX);
            listed.extend(page_listed.into_iter().map(to_pull_request_comment));
            if last {
                break;
            }
            page += 1;
        }
        Ok(listed)
    }

    /// Post one conversation comment on pull request `number` — the
    /// kind the request's own page carries, posted on the request
    /// itself rather than on a line of its diff. The overview sheet's
    /// comment box rides it; the refresh that follows reads the
    /// comment into the conversation.
    pub async fn post_pull_request_comment(
        &self,
        repo: &GithubRepo,
        number: u64,
        body: &str,
    ) -> RediffResult<()> {
        let url = format!(
            "{API_BASE}/repos/{}/{}/issues/{number}/comments",
            urlencoding::encode(&repo.owner),
            urlencoding::encode(&repo.name),
        );
        let payload = serde_json::json!({ "body": body });
        self.post_api_json(&url, &payload).await?;
        Ok(())
    }

    /// The submitted reviews of pull request `number`, every page of
    /// them, each over the inline comments it carries: the review list
    /// and the comment list ride two reads, and the API's own
    /// `pull_request_review_id` groups the comments under the reviews
    /// they ride. The reviews stand oldest first — the submission
    /// time decides, the ID breaking ties — the reading order the
    /// review page's pane carries. Either read failing fails the
    /// whole, the caller standing with whatever it held before.
    pub async fn fetch_pull_request_reviews(
        &self,
        repo: &GithubRepo,
        number: u64,
    ) -> RediffResult<Vec<PullRequestReview>> {
        let mut listed: Vec<PullRequestReview> = Vec::new();
        let mut page = 1u32;
        loop {
            let url = format!(
                "{API_BASE}/repos/{}/{}/pulls/{number}/reviews?per_page={PAGE_SIZE}&page={page}",
                urlencoding::encode(&repo.owner),
                urlencoding::encode(&repo.name),
            );
            let page_listed: Vec<ApiPullRequestReview> =
                self.get_json(&url, "is not a review list").await?;
            let last = page_listed.len() < usize::try_from(PAGE_SIZE).unwrap_or(usize::MAX);
            listed.extend(page_listed.into_iter().map(to_pull_request_review));
            if last {
                break;
            }
            page += 1;
        }
        // The reading order: the submission time decides, the ID
        // breaking ties. ISO 8601 stamps sort as strings — the same
        // shape throughout, UTC and all.
        listed.sort_by(|a, b| {
            a.submitted_at
                .as_deref()
                .unwrap_or_default()
                .cmp(b.submitted_at.as_deref().unwrap_or_default())
                .then_with(|| a.id.cmp(&b.id))
        });
        let comments = self.list_api_review_comments(repo, number).await?;
        Ok(attach_review_comments(listed, comments))
    }

    /// The pull request's inline review comments, every page of them —
    /// the API's own list, review IDs and all: the grouping under the
    /// reviews they ride happens once, here in the fetch.
    async fn list_api_review_comments(
        &self,
        repo: &GithubRepo,
        number: u64,
    ) -> RediffResult<Vec<ApiReviewThreadComment>> {
        let mut listed = Vec::new();
        let mut page = 1u32;
        loop {
            let url = format!(
                "{API_BASE}/repos/{}/{}/pulls/{number}/comments?per_page={PAGE_SIZE}&page={page}",
                urlencoding::encode(&repo.owner),
                urlencoding::encode(&repo.name),
            );
            let page_listed: Vec<ApiReviewThreadComment> =
                self.get_json(&url, "is not a review-comment list").await?;
            let last = page_listed.len() < usize::try_from(PAGE_SIZE).unwrap_or(usize::MAX);
            listed.extend(page_listed);
            if last {
                break;
            }
            page += 1;
        }
        Ok(listed)
    }

    /// The pull request `number`'s review threads: every thread GitHub
    /// carries — its node ID, its resolved stand, and every comment it
    /// carries with both IDs the API's operations key on — every page
    /// of them, the connection's own cursor walking past the first
    /// hundred. One GraphQL call per page; the threads' order stands as
    /// the API sent it.
    ///
    /// The fetch answers the whole list or fails whole: an `errors`
    /// entry fails the read in as many words (GraphQL carries them with
    /// 200 — the envelope decides), and a page that will not read fails
    /// the walk — the caller standing with whatever it held before.
    pub async fn fetch_review_threads(
        &self,
        repo: &GithubRepo,
        number: u64,
    ) -> RediffResult<Vec<ReviewThread>> {
        let mut threads = Vec::new();
        let mut after: Option<String> = None;
        loop {
            let payload = serde_json::json!({
                "query": REVIEW_THREADS_QUERY,
                "variables": {
                    "owner": repo.owner,
                    "name": repo.name,
                    "number": number,
                    "after": after,
                },
            });
            let envelope: ApiThreadsEnvelope = self
                .octo
                .post(&format!("{API_BASE}/graphql"), Some(&payload))
                .await
                .map_err(|err| github_error(&err, "is not a threads answer"))?;
            let page = threads_from_envelope(envelope)?;
            // The walk's next step: the connection's own cursor, taken
            // only when it says another page stands — a cursor GitHub
            // did not send ends the walk where it stands.
            let next = page
                .page_info
                .filter(|info| info.has_next_page)
                .and_then(|info| info.end_cursor)
                .map(|cursor| cursor.trim().to_owned())
                .filter(|cursor| !cursor.is_empty());
            threads.extend(page.threads);
            let Some(cursor) = next else {
                break;
            };
            after = Some(cursor);
        }
        Ok(threads)
    }

    /// Every check run on commit `head_sha`, latest per check name
    /// (`filter=latest`), every page of them — the review sidebar's
    /// Checks section reads them. Either read failing fails the walk —
    /// the caller standing with whatever it held before.
    pub async fn fetch_check_runs(
        &self,
        repo: &GithubRepo,
        head_sha: &str,
    ) -> RediffResult<Vec<CheckRun>> {
        let mut runs = Vec::new();
        let mut page = 1u32;
        loop {
            let url = format!(
                "{API_BASE}/repos/{}/{}/commits/{head_sha}/check-runs?filter=latest&per_page={PAGE_SIZE}&page={page}",
                urlencoding::encode(&repo.owner),
                urlencoding::encode(&repo.name),
            );
            let page_runs: ApiCheckRuns = self.get_json(&url, "is not a check-run list").await?;
            let last =
                page_runs.check_runs.len() < usize::try_from(PAGE_SIZE).unwrap_or(usize::MAX);
            runs.extend(page_runs.check_runs.iter().map(to_check_run));
            if last {
                break;
            }
            page += 1;
        }
        Ok(runs)
    }

    /// The workflow runs of a pull request's head awaiting approval —
    /// the fork and first-time-contributor gate. A gated run is a
    /// workflow run (the Actions API), not a check run: its jobs — and
    /// therefore its check runs — do not exist until it is approved, so
    /// the Checks API never carries it. This reads the head's runs off
    /// the Actions API and keeps the ones the gate holds — the shapes
    /// `gates_on_approval` reads. A head carrying none stands an empty
    /// list.
    pub async fn fetch_workflow_runs_awaiting_approval(
        &self,
        repo: &GithubRepo,
        head_sha: &str,
    ) -> RediffResult<Vec<PendingWorkflowRun>> {
        let url = format!(
            "{API_BASE}/repos/{}/{}/actions/runs?head_sha={}&per_page={PAGE_SIZE}",
            urlencoding::encode(&repo.owner),
            urlencoding::encode(&repo.name),
            urlencoding::encode(head_sha),
        );
        let page: ApiWorkflowRuns = self.get_json(&url, "is not a workflow-run list").await?;
        Ok(awaiting_approval(&page.workflow_runs))
    }

    /// Approve a workflow run awaiting approval — the fork and
    /// first-time-contributor gate. GitHub answers `201` when the run
    /// is approved and starts; a run that stands no approval (already
    /// running, settled, or never waiting) or a reviewer without the
    /// repository's write access refuses as the error map reads it. The
    /// run's ID keys the call; the approval answers no content.
    pub async fn approve_workflow_run(&self, repo: &GithubRepo, run_id: u64) -> RediffResult<()> {
        let url = format!(
            "{API_BASE}/repos/{}/{}/actions/runs/{run_id}/approve",
            urlencoding::encode(&repo.owner),
            urlencoding::encode(&repo.name),
        );
        // The approval answers no content — the raw response stands,
        // its status read by hand: the 201 of a run approved, any other
        // failure through the error map.
        let response = self
            .octo
            ._post(url.as_str(), None::<&()>)
            .await
            .map_err(|err| github_error(&err, "could not be read"))?;
        octocrab::map_github_error(response)
            .await
            .map_err(|err| github_error(&err, "could not be read"))?;
        Ok(())
    }

    /// Re-run a workflow run — every job of it, or only the failed
    /// ones (`failed_only`): GitHub's own pair of endpoints. GitHub
    /// answers `201` when the re-run queues and starts; a run that
    /// will not re-run (still in progress, settled beyond re-running,
    /// or a reviewer without the repository's write access) refuses as
    /// the error map reads it. The run's ID keys the call; the re-run
    /// answers no content.
    pub async fn rerun_workflow_run(
        &self,
        repo: &GithubRepo,
        run_id: u64,
        failed_only: bool,
    ) -> RediffResult<()> {
        let endpoint = if failed_only {
            "rerun-failed-jobs"
        } else {
            "rerun"
        };
        let url = format!(
            "{API_BASE}/repos/{}/{}/actions/runs/{run_id}/{endpoint}",
            urlencoding::encode(&repo.owner),
            urlencoding::encode(&repo.name),
        );
        // The re-run answers no content — the raw response stands,
        // its status read by hand: the 201 of a re-run queued, any
        // other failure through the error map.
        let response = self
            .octo
            ._post(url.as_str(), None::<&()>)
            .await
            .map_err(|err| github_error(&err, "could not be read"))?;
        octocrab::map_github_error(response)
            .await
            .map_err(|err| github_error(&err, "could not be read"))?;
        Ok(())
    }

    /// The workflow runs standing behind check suites — the suite
    /// chain the log fetch rides: each suite reads the runs that carry
    /// it and the latest stands first, its ID the re-run's key.
    /// Duplicate suites stand once — the checks of one job share the
    /// suite, and the run behind them is one run. A suite no run
    /// carries refuses in as many words: the re-run's whole scope
    /// stands or fails together.
    pub async fn workflow_runs_behind_suites(
        &self,
        repo: &GithubRepo,
        check_suite_ids: &[u64],
    ) -> RediffResult<Vec<u64>> {
        let mut run_ids = Vec::with_capacity(check_suite_ids.len());
        let mut suites_stood = Vec::with_capacity(check_suite_ids.len());
        for &check_suite_id in check_suite_ids {
            // A suite stood once: its run stands once among them.
            if suites_stood.contains(&check_suite_id) {
                continue;
            }
            suites_stood.push(check_suite_id);
            // The run behind the suite — the latest one carries it.
            let url = format!(
                "{API_BASE}/repos/{}/{}/actions/runs?check_suite_id={check_suite_id}&per_page={PAGE_SIZE}",
                urlencoding::encode(&repo.owner),
                urlencoding::encode(&repo.name),
            );
            let runs: ApiWorkflowRuns = self.get_json(&url, "is not a workflow-run list").await?;
            let run = runs.workflow_runs.first().ok_or_else(|| {
                RediffError::GitHub(format!(
                    "no workflow run carries check suite {check_suite_id}"
                ))
            })?;
            run_ids.push(run.id);
        }
        Ok(run_ids)
    }

    /// The log text of the job behind a check run — the checks sheet's
    /// fetch. The check's own GitHub page stands the job's ID whole —
    /// the Actions URL `…/actions/runs/{run}/job/{job}` — and the job
    /// rides direct: its own details and its logs, no chain between. A
    /// page that stands no job ID (defensive — the Actions check's page
    /// always carries one) falls back to the suite chain: the run
    /// behind the suite, the job among the run's jobs keyed by the
    /// check-run ID the job's `check_run_url` carries, the check's name
    /// behind it. One job's log failing stands alone — its `error`
    /// names the complaint.
    pub async fn fetch_job_logs(
        &self,
        repo: &GithubRepo,
        check: &CheckRun,
    ) -> RediffResult<WorkflowJobLog> {
        // The direct ride: the job's ID stands on the check's own page.
        if let Some(job_id) = job_id_of(check.html_url.as_deref()) {
            let url = format!(
                "{API_BASE}/repos/{}/{}/actions/jobs/{job_id}",
                urlencoding::encode(&repo.owner),
                urlencoding::encode(&repo.name),
            );
            let job: ApiWorkflowJob = self
                .octo
                .get(&url, None::<&()>)
                .await
                .map_err(|err| github_error(&err, "is not a workflow job"))?;
            return self.job_logs(repo, &job, None).await;
        }
        // The suite chain behind a page that stands no job.
        let Some(check_suite_id) = check.check_suite_id else {
            return Err(RediffError::GitHub(format!(
                "check run {} carries no check suite to read the logs of",
                check.id
            )));
        };
        // The run behind the suite — the latest one carries it.
        let url = format!(
            "{API_BASE}/repos/{}/{}/actions/runs?check_suite_id={check_suite_id}&per_page={PAGE_SIZE}",
            urlencoding::encode(&repo.owner),
            urlencoding::encode(&repo.name),
        );
        let runs: ApiWorkflowRuns = self
            .octo
            .get(&url, None::<&()>)
            .await
            .map_err(|err| github_error(&err, "is not a workflow-run list"))?;
        let run = runs.workflow_runs.first().ok_or_else(|| {
            RediffError::GitHub(format!(
                "no workflow run carries check suite {check_suite_id}"
            ))
        })?;
        // The run's jobs, every page of them — the clicked check's job
        // rides among them.
        let mut jobs: Vec<ApiWorkflowJob> = Vec::new();
        let mut page = 1u32;
        loop {
            let url = format!(
                "{API_BASE}/repos/{}/{}/actions/runs/{}/jobs?per_page={PAGE_SIZE}&page={page}",
                urlencoding::encode(&repo.owner),
                urlencoding::encode(&repo.name),
                run.id,
            );
            let page_jobs: ApiWorkflowJobs = self
                .octo
                .get(&url, None::<&()>)
                .await
                .map_err(|err| github_error(&err, "is not a job list"))?;
            let last = page_jobs.jobs.len() < usize::try_from(PAGE_SIZE).unwrap_or(usize::MAX);
            jobs.extend(page_jobs.jobs);
            if last {
                break;
            }
            page += 1;
        }
        // The clicked check's job: the check-run ID the job's own URL
        // carries — GitHub's exact key — and the name behind it, the
        // defensive fallback.
        let job = jobs
            .iter()
            .find(|job| {
                job.check_run_url
                    .as_deref()
                    .and_then(check_run_id_of)
                    .is_some_and(|id| id == check.id)
            })
            .or_else(|| jobs.iter().find(|job| job.name.trim() == check.name.trim()))
            .ok_or_else(|| {
                RediffError::GitHub(format!(
                    "no job of the workflow run carries check run {}",
                    check.id
                ))
            })?;
        self.job_logs(repo, job, Some(run.name.as_str())).await
    }

    /// The matched job's logs: the job's own fields over its log text
    /// when it completed and GitHub served it. A refusal stands in the
    /// text's place — GitHub is finicky about logs mid-run. The
    /// workflow's name rides the job's own when it carries one, the
    /// run's behind it.
    async fn job_logs(
        &self,
        repo: &GithubRepo,
        job: &ApiWorkflowJob,
        workflow_fallback: Option<&str>,
    ) -> RediffResult<WorkflowJobLog> {
        let (text, error) = if job.status == "completed" {
            match self.fetch_job_log(repo, job.id).await {
                Ok(text) => (Some(text), None),
                Err(err) => (None, Some(err.to_string())),
            }
        } else {
            (None, None)
        };
        let workflow_name = trim_opt(job.workflow_name.as_deref())
            .or_else(|| workflow_fallback.and_then(|name| trim_opt(Some(name))));
        Ok(WorkflowJobLog {
            workflow_name,
            name: job.name.trim().to_owned(),
            status: job.status.trim().to_owned(),
            conclusion: trim_opt(job.conclusion.as_deref()),
            started_at: trim_opt(job.started_at.as_deref()),
            completed_at: trim_opt(job.completed_at.as_deref()),
            text,
            error,
            steps: job
                .steps
                .iter()
                .map(|step| WorkflowJobStep {
                    name: step.name.trim().to_owned(),
                    status: step.status.trim().to_owned(),
                    conclusion: trim_opt(step.conclusion.as_deref()),
                    started_at: trim_opt(step.started_at.as_deref()),
                    completed_at: trim_opt(step.completed_at.as_deref()),
                })
                .collect(),
        })
    }

    /// One job's log text: the endpoint answers a redirect to a signed
    /// plain-text URL — [`fetch_text`] rides it. GitHub is finicky
    /// about logs mid-run: a 404 (or any other refusal) answers as the
    /// error, and the caller stands it in the job's place.
    async fn fetch_job_log(&self, repo: &GithubRepo, job_id: u64) -> RediffResult<String> {
        let url = format!(
            "{API_BASE}/repos/{}/{}/actions/jobs/{job_id}/logs",
            urlencoding::encode(&repo.owner),
            urlencoding::encode(&repo.name),
        );
        self.fetch_text(&url).await
    }

    /// Set the thread `thread_id` carries resolved or unresolved — the
    /// whole thread stands or falls together, GitHub's own rule. The
    /// thread's node ID is the whole input: it is global, and the
    /// repository follows from it.
    ///
    /// GitHub may refuse a reviewer without the repository's write
    /// access — the refusal arrives as the answer's own complaint and
    /// fails the call in as many words; nothing here fakes the stand.
    pub async fn set_review_thread_resolved(
        &self,
        thread_id: &str,
        resolved: bool,
    ) -> RediffResult<()> {
        let payload = resolve_thread_payload(thread_id, resolved);
        let envelope: ApiThreadsEnvelope = self
            .octo
            .post(&format!("{API_BASE}/graphql"), Some(&payload))
            .await
            .map_err(|err| github_error(&err, "is not a resolution answer"))?;
        // The mutation's success is the absence of a complaint: an
        // `errors` entry fails the call in as many words.
        if let Some(error) = envelope.errors.first() {
            return Err(RediffError::GitHub(format!(
                "the GitHub API's GraphQL answer carries an error: {}",
                error.message
            )));
        }
        Ok(())
    }

    /// Post a reply to the review comment `comment_id` carries — the
    /// REST replies endpoint, keyed by the comment's database ID. The
    /// reply lands immediately (the screen's optimistic card stands
    /// behind it); the answer carries the new comment's ID, the key
    /// every later operation on it rides.
    pub async fn reply_to_review_comment(
        &self,
        repo: &GithubRepo,
        number: u64,
        comment_id: u64,
        body: &str,
    ) -> RediffResult<u64> {
        let url = format!(
            "{API_BASE}/repos/{}/{}/pulls/{number}/comments/{comment_id}/replies",
            urlencoding::encode(&repo.owner),
            urlencoding::encode(&repo.name),
        );
        let payload = reply_payload(body);
        let answer = self.post_api_json(&url, &payload).await?;
        answer
            .get("id")
            .and_then(serde_json::Value::as_u64)
            .ok_or_else(|| {
                RediffError::GitHub("the GitHub API's answer carries no comment id".to_owned())
            })
    }

    /// POST `payload` as JSON to `url`, reading the answer as JSON —
    /// the shape the API's posts answer with. A failure names itself:
    /// a rejected sign-in in as many words, any other complaint through
    /// the error map, and an answer that will not read named by its
    /// own complaint.
    async fn post_api_json(
        &self,
        url: &str,
        payload: &serde_json::Value,
    ) -> RediffResult<serde_json::Value> {
        self.octo
            .post(url, Some(payload))
            .await
            .map_err(|err| github_error(&err, "is not JSON"))
    }
}

/// One of a pull request's review comments as the API's list carries
/// it — the fields the deletion match reads: the comment's ID, its
/// file, its text, and the anchor line either side's spelling holds.
///
/// Every field but the ID defaults: a comment the API lists without
/// one stands with the default in it, never rejected whole.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct ListedReviewComment {
    /// The comment's ID — the deletion's key.
    pub id: u64,
    /// The file the comment speaks to.
    #[serde(default)]
    pub path: String,
    /// The comment's text.
    #[serde(default)]
    pub body: String,
    /// The anchor on the modified side, when GitHub reports one.
    #[serde(default)]
    pub line: Option<u32>,
    /// The anchor on the original side, when GitHub reports one.
    #[serde(default)]
    pub original_line: Option<u32>,
}

/// Whether a listed comment is the one described: the same file, the
/// same text, and the same anchor — either side's spelling of the line
/// carries it.
///
/// The match serves comments published before their IDs were captured:
/// an ID deletes directly, this finds the comment that has none.
#[must_use]
pub fn listed_comment_matches(
    listed: &ListedReviewComment,
    path: &str,
    line: u32,
    body: &str,
) -> bool {
    listed.path == path
        && listed.body == body
        && (listed.line == Some(line) || listed.original_line == Some(line))
}

/// The octocrab failure as rediff's GitHub error, `complaint` naming
/// what the answer was expected to carry when it would not read: a
/// rejected sign-in says so in as many words, any other status names
/// itself and the complaint, a transport failure says it could not
/// reach, and an answer that will not read names `complaint`.
fn github_error(err: &octocrab::Error, complaint: &str) -> RediffError {
    match err {
        octocrab::Error::GitHub { source, .. } => {
            github_status_error(source.status_code, &source.message)
        }
        octocrab::Error::Reqwest { source, .. } => {
            RediffError::GitHub(format!("cannot reach the GitHub API: {source}"))
        }
        octocrab::Error::Hyper { source, .. } => {
            RediffError::GitHub(format!("cannot reach the GitHub API: {source}"))
        }
        octocrab::Error::Json { source, .. } => {
            RediffError::GitHub(format!("the GitHub API's answer {complaint}: {source}"))
        }
        octocrab::Error::Serde { source, .. } => {
            RediffError::GitHub(format!("the GitHub API's answer {complaint}: {source}"))
        }
        _ => RediffError::GitHub(format!("the GitHub API call failed: {err}")),
    }
}

/// The API's status failure as rediff's error: a rejected bearer token
/// says so in as many words — the stored sign-in is dead, and only a
/// fresh sign-in brings it back — and any other status names itself
/// and the complaint's first line.
fn github_status_error(status: reqwest::StatusCode, message: &str) -> RediffError {
    if status == reqwest::StatusCode::UNAUTHORIZED {
        return RediffError::GitHub(SIGN_IN_REJECTED.to_owned());
    }
    RediffError::GitHub(format!(
        "the GitHub API returned {status}: {}",
        excerpt(message)
    ))
}

/// The body as JSON into `T`, the complaint naming what the answer
/// was expected to carry when it would not read — the error map's own
/// spelling for an answer that will not parse.
fn parse_json<T: serde::de::DeserializeOwned>(body: &str, complaint: &str) -> RediffResult<T> {
    serde_json::from_str(body)
        .map_err(|err| RediffError::GitHub(format!("the GitHub API's answer {complaint}: {err}")))
}

// ----------------------------------------------------------------------
// The OAuth device flow
// ----------------------------------------------------------------------

/// The device and user verification codes GitHub issued for one
/// sign-in, with the timings the poll obeys.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceCode {
    /// The device-side code: 40 characters, carried by every poll.
    pub device_code: String,
    /// The user-side code: what the reviewer types at the
    /// verification URI (`WDJB-MJHT`-shaped).
    pub user_code: String,
    /// Where the reviewer enters the user code.
    pub verification_uri: String,
    /// The minimum pause between polls: GitHub rate-limits faster ones
    /// with `slow_down`.
    pub interval: Duration,
    /// How long the codes stay valid.
    pub expires_in: Duration,
}

/// The access token a completed device flow — or a refresh — issued.
#[derive(Debug, Clone)]
pub struct DeviceToken {
    /// The API credential itself.
    pub access_token: SecretString,
    /// The companion refresh token — `None` when the app issues
    /// non-expiring tokens, which never rotate one.
    pub refresh_token: Option<SecretString>,
    /// How long the access token lives, in seconds — `None` for a
    /// non-expiring token.
    pub expires_in: Option<u64>,
}

/// Request a device + user code pair from GitHub: the device flow's
/// first step. `scope` is the space-separated list rediff asks for
/// ([`DEVICE_FLOW_SCOPE`]).
pub async fn request_device_code(client_id: &str, scope: &str) -> RediffResult<DeviceCode> {
    let http = http_client()?;
    let response = http
        .post(DEVICE_CODE_URL)
        .header("Accept", "application/json")
        .form(&[("client_id", client_id), ("scope", scope)])
        .send()
        .await
        .map_err(|err| RediffError::GitHub(format!("cannot reach GitHub's device flow: {err}")))?;
    let status = response.status();
    let body = response.text().await.map_err(|err| {
        RediffError::GitHub(format!(
            "the GitHub device flow's answer could not be read: {err}"
        ))
    })?;
    if !status.is_success() {
        return Err(RediffError::GitHub(format!(
            "the GitHub device flow returned {status}: {}",
            excerpt(&body)
        )));
    }
    parse_device_codes(&body)
}

/// The device-code answer as a [`DeviceCode`]. GitHub's documented
/// answer carries both codes and the two timings; a missing timing
/// stands at GitHub's documented default rather than spinning (or
/// instantly expiring) the poll.
fn parse_device_codes(body: &str) -> RediffResult<DeviceCode> {
    #[derive(serde::Deserialize)]
    struct DeviceCodeResponse {
        device_code: String,
        user_code: String,
        verification_uri: String,
        #[serde(default = "default_expires_in")]
        expires_in: u64,
        #[serde(default = "default_interval")]
        interval: u64,
    }

    const fn default_expires_in() -> u64 {
        900
    }
    const fn default_interval() -> u64 {
        5
    }

    let codes: DeviceCodeResponse = serde_json::from_str(body).map_err(|err| {
        RediffError::GitHub(format!(
            "the GitHub device flow's answer is not a device code: {err}"
        ))
    })?;
    Ok(DeviceCode {
        device_code: codes.device_code,
        user_code: codes.user_code,
        verification_uri: codes.verification_uri,
        // A zero interval would spin the poll; one second is the polite
        // floor either way.
        interval: Duration::from_secs(codes.interval.max(1)),
        expires_in: Duration::from_secs(codes.expires_in.max(1)),
    })
}

/// Poll GitHub for the access token that completes the device flow:
/// every `interval` seconds until the reviewer authorizes (the token
/// comes back), denies, or the codes expire — whichever lands first.
///
/// A `slow_down` answer stretches the interval as GitHub commands; the
/// deadline is the codes' own expiry, kept locally so a poll never
/// outlives them.
pub async fn await_device_authorization(
    client_id: &str,
    device_code: &str,
    mut interval: Duration,
    deadline: std::time::Instant,
) -> RediffResult<DeviceToken> {
    let http = http_client()?;
    loop {
        if std::time::Instant::now() >= deadline {
            return Err(RediffError::GitHub(
                "the device code expired — start the sign-in again".to_owned(),
            ));
        }
        let response = http
            .post(TOKEN_URL)
            .header("Accept", "application/json")
            .form(&[
                ("client_id", client_id),
                ("device_code", device_code),
                ("grant_type", DEVICE_FLOW_GRANT),
            ])
            .send()
            .await
            .map_err(|err| {
                RediffError::GitHub(format!("cannot reach GitHub's token endpoint: {err}"))
            })?;
        let body = response.text().await.map_err(|err| {
            RediffError::GitHub(format!(
                "the GitHub token endpoint's answer could not be read: {err}"
            ))
        })?;
        match classify_token_answer(&body) {
            TokenAnswer::Authorized(token) => return Ok(token),
            // The reviewer has not entered the code yet: keep polling
            // at the standing pace.
            TokenAnswer::Pending => tokio::time::sleep(interval).await,
            // Too fast: GitHub's answer carries the new minimum pace —
            // five seconds more when it does not.
            TokenAnswer::SlowDown(new_interval) => {
                interval = new_interval.unwrap_or_else(|| interval + Duration::from_secs(5));
                tokio::time::sleep(interval).await;
            }
            TokenAnswer::Failed(message) => {
                return Err(RediffError::GitHub(format!(
                    "the GitHub sign-in failed: {message}"
                )));
            }
        }
    }
}

/// Renew an expiring access token with its refresh token: the device
/// flow's tokens rotate, and a renewed pair replaces the stored one.
///
/// The client ID alone suffices — a device-flow token needs no client
/// secret to refresh.
pub async fn refresh_access_token(
    client_id: &str,
    refresh_token: &str,
) -> RediffResult<DeviceToken> {
    let http = http_client()?;
    let response = http
        .post(TOKEN_URL)
        .header("Accept", "application/json")
        .form(&[
            ("client_id", client_id),
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
        ])
        .send()
        .await
        .map_err(|err| {
            RediffError::GitHub(format!("cannot reach GitHub's token endpoint: {err}"))
        })?;
    let body = response.text().await.map_err(|err| {
        RediffError::GitHub(format!(
            "the GitHub token endpoint's answer could not be read: {err}"
        ))
    })?;
    match classify_token_answer(&body) {
        TokenAnswer::Authorized(token) => Ok(token),
        TokenAnswer::Failed(message) => Err(RediffError::GitHub(format!(
            "the GitHub sign-in could not be refreshed: {message}"
        ))),
        // A refresh is a one-shot exchange: pending or slow-down are
        // not states it answers with.
        _ => Err(RediffError::GitHub(format!(
            "the GitHub token endpoint refused the refresh: {}",
            excerpt(&body)
        ))),
    }
}

/// The signed-in account's face: the login every surface greets by, and
/// the avatar image the API reports — `None` when GitHub reports none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubUser {
    /// The account's login.
    pub login: String,
    /// The avatar image's URL, when the account carries one.
    pub avatar_url: Option<String>,
}

/// The login and avatar of the account the token belongs to — the
/// sign-in's face in the Settings page and the reviewer's avatar on
/// every comment.
///
/// Best-effort by contract: a token that cannot name its account is
/// still a token.
pub async fn fetch_user(token: &SecretString) -> RediffResult<GithubUser> {
    let octo = api_client(token.clone())?;
    let user: ApiUser = octo
        .get(&format!("{API_BASE}/user"), None::<&()>)
        .await
        .map_err(|err| github_error(&err, "carries no account"))?;
    Ok(GithubUser {
        login: user.login.trim().to_owned(),
        avatar_url: user
            .avatar_url
            .map(|url| url.trim().to_owned())
            .filter(|url| !url.is_empty()),
    })
}

/// One token-endpoint answer during a device-flow poll, sorted into
/// what the loop does next.
#[derive(Debug)]
enum TokenAnswer {
    /// The reviewer authorized: the token is here.
    Authorized(DeviceToken),
    /// The reviewer has not entered the code yet: keep polling.
    Pending,
    /// The poll ran too fast: GitHub's new minimum interval, when the
    /// answer carries one.
    SlowDown(Option<Duration>),
    /// The flow ended without a token — the reason, for the toast.
    Failed(String),
}

/// One token-endpoint answer as a [`TokenAnswer`]. GitHub answers both
/// the success and the error cases with JSON (the HTTP status varies
/// between them), so the body decides: an `access_token` authorizes,
/// an `error` names the waiting state or the failure.
fn classify_token_answer(body: &str) -> TokenAnswer {
    #[derive(serde::Deserialize)]
    struct TokenResponse {
        #[serde(default)]
        access_token: Option<String>,
        #[serde(default)]
        refresh_token: Option<String>,
        #[serde(default)]
        expires_in: Option<u64>,
        #[serde(default)]
        error: Option<String>,
        #[serde(default)]
        interval: Option<u64>,
    }

    let answer: TokenResponse = match serde_json::from_str(body) {
        Ok(answer) => answer,
        Err(err) => {
            return TokenAnswer::Failed(format!(
                "the answer could not be read: {err} — {}",
                excerpt(body)
            ));
        }
    };
    if let Some(token) = answer.access_token.filter(|token| !token.trim().is_empty()) {
        return TokenAnswer::Authorized(DeviceToken {
            access_token: SecretString::from(token),
            refresh_token: answer
                .refresh_token
                .filter(|token| !token.trim().is_empty())
                .map(SecretString::from),
            expires_in: answer.expires_in,
        });
    }
    match answer.error.as_deref() {
        Some("authorization_pending") => TokenAnswer::Pending,
        Some("slow_down") => {
            TokenAnswer::SlowDown(answer.interval.map(|secs| Duration::from_secs(secs.max(1))))
        }
        Some("access_denied") => TokenAnswer::Failed(
            "the authorization was denied — the code cannot be reused; start the sign-in again"
                .to_owned(),
        ),
        Some("expired_token") => {
            TokenAnswer::Failed("the device code expired — start the sign-in again".to_owned())
        }
        Some(other) => TokenAnswer::Failed(format!("GitHub answered `{other}`")),
        None => TokenAnswer::Failed("the answer carried neither a token nor an error".to_owned()),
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
// The pull-request watcher's diff
// ----------------------------------------------------------------------

/// What moved between two fetches of a repository's open pull-request
/// list: the updates the watcher toasts. A request is matched by its
/// number across the two lists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PullRequestUpdate {
    /// The PR's head commit moved — commits were pushed to it.
    HeadMoved { number: u64 },
    /// The PR's `updated_at` moved without its head: activity the head
    /// does not tell of — a new comment, a review, a label change.
    Updated { number: u64 },
    /// The PR stands in the fresh list alone: it was opened.
    Opened { number: u64 },
    /// The PR stood in the previous list alone: it was merged or
    /// closed — the open-list fetch no longer carries it.
    NoLongerOpen { number: u64 },
}

/// The updates between `previous` and `fresh` — two fetches of the
/// open pull-request list, either's order standing as the API sent it.
///
/// Every PR the fresh list carries is judged against the previous one
/// by its number: a head that moved answers [`PullRequestUpdate::HeadMoved`],
/// an `updated_at` that moved without the head
/// [`PullRequestUpdate::Updated`], a PR the previous list did not carry
/// [`PullRequestUpdate::Opened`]. Every PR the fresh list dropped
/// answers [`PullRequestUpdate::NoLongerOpen`]. The fresh list's order
/// leads; the dropped ones follow in the previous list's order.
#[must_use]
pub fn diff_pull_requests(
    previous: &[PullRequest],
    fresh: &[PullRequest],
) -> Vec<PullRequestUpdate> {
    let mut updates = Vec::new();
    for pr in fresh {
        match previous.iter().find(|old| old.number == pr.number) {
            None => updates.push(PullRequestUpdate::Opened { number: pr.number }),
            Some(old) if old.head_sha != pr.head_sha => {
                updates.push(PullRequestUpdate::HeadMoved { number: pr.number });
            }
            // The head stands: the activity stamp decides — a moved
            // one is activity the head does not tell of.
            Some(old) if old.updated_at != pr.updated_at => {
                updates.push(PullRequestUpdate::Updated { number: pr.number });
            }
            Some(_) => {}
        }
    }
    for pr in previous {
        if !fresh.iter().any(|new| new.number == pr.number) {
            updates.push(PullRequestUpdate::NoLongerOpen { number: pr.number });
        }
    }
    updates
}

// ----------------------------------------------------------------------
// The API's shapes
// ----------------------------------------------------------------------

/// A string GitHub may send as `null` — a pull request without a
/// description, a review without a body — reading as `null` rather
/// than `""`. `serde(default)` covers the missing field; this covers
/// the null one: the field stands at its empty default, never rejected
/// whole. Every string the API's shapes carry rides it — one unspelled
/// null must not fail the whole answer.
fn null_as_empty<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(<Option<String> as serde::Deserialize>::deserialize(deserializer)?.unwrap_or_default())
}

/// One entry of the pull-request list, exactly as the API sends it:
/// every field the review needs, with the shapes GitHub may leave out
/// (a deleted account's `user`, a deleted fork's `head.repo`) as
/// options.
#[derive(serde::Deserialize)]
struct ApiPullRequest {
    number: u64,
    #[serde(default, deserialize_with = "null_as_empty")]
    title: String,
    /// When GitHub last updated the PR — the activity signal the
    /// watcher compares between fetches.
    #[serde(default, deserialize_with = "null_as_empty")]
    updated_at: String,
    #[serde(default)]
    user: Option<ApiUser>,
    #[serde(default)]
    head: Option<ApiHead>,
    #[serde(default)]
    base: Option<ApiHead>,
}

/// The JSON the pull-request-details API carries — the fields the
/// discussion reads: the description, the opening time, the author,
/// and the two ends the request stands between. The description reads
/// `null` for a request left blank — the empty default stands in its
/// place.
#[derive(serde::Deserialize)]
struct ApiPullRequestDetails {
    #[serde(default, deserialize_with = "null_as_empty")]
    body: String,
    /// When the pull request was opened — ISO 8601.
    #[serde(default, deserialize_with = "null_as_empty")]
    created_at: String,
    #[serde(default)]
    user: Option<ApiUser>,
    /// The head and the base side — the ends the row's fields read,
    /// as the list entry carries them.
    #[serde(default)]
    head: Option<ApiHead>,
    #[serde(default)]
    base: Option<ApiHead>,
}

/// One conversation comment as the API's issue-comment entry carries
/// it: the ID, the author (a deleted account's comment stands without
/// one), the text, and the posting time.
#[derive(serde::Deserialize)]
struct ApiIssueComment {
    id: u64,
    #[serde(default)]
    user: Option<ApiUser>,
    #[serde(default, deserialize_with = "null_as_empty")]
    body: String,
    #[serde(default, deserialize_with = "null_as_empty")]
    created_at: String,
}

#[derive(serde::Deserialize)]
struct ApiUser {
    #[serde(default, deserialize_with = "null_as_empty")]
    login: String,
    /// The avatar image's URL — absent for an account without one.
    #[serde(default)]
    avatar_url: Option<String>,
}

/// The head or the base side of a pull request: the branch's name, the
/// commit it names, and the repository holding it.
#[derive(serde::Deserialize)]
struct ApiHead {
    #[serde(default, deserialize_with = "null_as_empty")]
    r#ref: String,
    /// The commit the side names — the head's is what a review is
    /// anchored at.
    #[serde(default)]
    sha: Option<String>,
    #[serde(default)]
    repo: Option<ApiRepo>,
}

#[derive(serde::Deserialize)]
struct ApiRepo {
    #[serde(default, deserialize_with = "null_as_empty")]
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

/// The head commit's SHA as the API's entry carries it: the head
/// side's `sha`, trimmed — `None` when the side or the SHA is absent
/// or blank (a deleted fork's PR reports no head commit).
fn head_sha(api: &ApiPullRequest) -> Option<String> {
    api.head
        .as_ref()
        .and_then(|head| head.sha.as_deref())
        .map(str::trim)
        .filter(|sha| !sha.is_empty())
        .map(str::to_owned)
}

/// The two ends a pull request stands between, as the picker's row
/// reads them: the head repository's `owner/name`, both branches'
/// names, and the fork flag falling out of the two sides'
/// repositories — different repositories, a fork; no head repository
/// reported, the head lived outside the base all the same. The
/// request's page and the list entry carry the sides alike, and both
/// reads ride this one judgement.
fn pull_request_sides(
    head: Option<&ApiHead>,
    base: Option<&ApiHead>,
) -> (Option<String>, String, String, bool) {
    let (head_repo, base_repo) = (full_name(head), full_name(base));
    let fork = match (head_repo, base_repo) {
        (Some(head), Some(base)) => head != base,
        // No head repository reported: the commits lived outside the
        // base — a deleted fork.
        _ => true,
    };
    (
        head_repo.map(str::to_owned),
        head.map_or_else(String::new, |head| head.r#ref.clone()),
        base.map_or_else(String::new, |base| base.r#ref.clone()),
        fork,
    )
}

/// One API entry as a [`PullRequest`].
fn to_pull_request(api: &ApiPullRequest) -> PullRequest {
    let (head_repo, head_ref, base_ref, fork) =
        pull_request_sides(api.head.as_ref(), api.base.as_ref());
    PullRequest {
        number: api.number,
        title: api.title.trim().to_owned(),
        author: api
            .user
            .as_ref()
            .map(|user| user.login.trim().to_owned())
            .filter(|login| !login.is_empty())
            .unwrap_or_default(),
        head_repo,
        head_ref,
        base_ref,
        fork,
        head_sha: head_sha(api),
        updated_at: api.updated_at.trim().to_owned(),
        // The REST list carries no verdict: the decisions' GraphQL
        // read fills it in, the row standing without its badge until
        // it does.
        review_decision: None,
    }
}

/// The API's pull-request page as a [`PullRequestDiscussion`]: the
/// description over its author and stamp, the two ends as the row's
/// fields read them, and the conversation comments beneath.
fn to_pull_request_discussion(
    api: ApiPullRequestDetails,
    comments: Vec<PullRequestComment>,
) -> PullRequestDiscussion {
    let (head_repo, head_ref, base_ref, fork) =
        pull_request_sides(api.head.as_ref(), api.base.as_ref());
    PullRequestDiscussion {
        body: api.body,
        author: api
            .user
            .as_ref()
            .map(|user| user.login.trim().to_owned())
            .filter(|login| !login.is_empty())
            .unwrap_or_default(),
        author_avatar: api.user.and_then(|user| user.avatar_url),
        created_at: api.created_at,
        head_repo,
        head_ref,
        base_ref,
        fork,
        comments,
    }
}

/// One API entry as a [`PullRequestComment`]: the author and the
/// avatar ride the entry's user, a deleted account's comment standing
/// without either.
fn to_pull_request_comment(api: ApiIssueComment) -> PullRequestComment {
    PullRequestComment {
        id: api.id,
        author: api
            .user
            .as_ref()
            .map(|user| user.login.trim().to_owned())
            .filter(|login| !login.is_empty())
            .unwrap_or_default(),
        avatar_url: api
            .user
            .as_ref()
            .and_then(|user| user.avatar_url.as_deref())
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .map(str::to_owned),
        body: api.body,
        created_at: api.created_at,
    }
}

/// One submitted review as the API's list carries it: the ID, the
/// reviewer (a deleted account's review stands without one), the
/// state's own spelling, the message — `null` for a review left
/// without one — and the submission time, absent while the review
/// stands pending.
#[derive(serde::Deserialize)]
struct ApiPullRequestReview {
    id: u64,
    #[serde(default)]
    user: Option<ApiUser>,
    #[serde(default, deserialize_with = "null_as_empty")]
    state: String,
    #[serde(default, deserialize_with = "null_as_empty")]
    body: String,
    #[serde(default)]
    submitted_at: Option<String>,
}

/// One inline review comment as the API's list carries it: the anchor
/// (the file, the side, the line), the author, the text, and the review
/// the comment's own post carried — absent when no review carries it.
/// A reply's `in_reply_to_id` (the comment it answers) rides the list
/// unread: the grouping keys on the post's own filing, and the nesting
/// reads the threads' own reply chains.
#[derive(serde::Deserialize)]
struct ApiReviewThreadComment {
    id: u64,
    #[serde(default)]
    user: Option<ApiUser>,
    #[serde(default, deserialize_with = "null_as_empty")]
    body: String,
    #[serde(default, deserialize_with = "null_as_empty")]
    created_at: String,
    #[serde(default, deserialize_with = "null_as_empty")]
    path: String,
    #[serde(default)]
    line: Option<u32>,
    /// The side's own spelling — `LEFT` or `RIGHT`.
    #[serde(default)]
    side: Option<String>,
    /// The review the comment's own post carried — absent when no
    /// review carries it: the comment rides no review's thread.
    #[serde(default)]
    pull_request_review_id: Option<u64>,
}

/// One page of a commit's check runs, exactly as the API's list
/// carries it: the runs and nothing else — every field of every run
/// defaults, so one check GitHub spells oddly never rejects the page.
#[derive(serde::Deserialize)]
struct ApiCheckRuns {
    #[serde(default)]
    check_runs: Vec<ApiCheckRun>,
}

/// One check run as the API's list carries it: the ID and the name,
/// the raw status and conclusion, and the optional anchors — the
/// check's page, its app (the slug routes the click), the suite the
/// log chain anchors on, and the two stamps. Every optional field
/// defaults: a check GitHub lists without one stands with the default
/// in it, never rejected whole.
#[derive(serde::Deserialize)]
struct ApiCheckRun {
    id: u64,
    #[serde(default, deserialize_with = "null_as_empty")]
    name: String,
    #[serde(default, deserialize_with = "null_as_empty")]
    status: String,
    #[serde(default)]
    conclusion: Option<String>,
    #[serde(default)]
    html_url: Option<String>,
    #[serde(default)]
    app: Option<ApiCheckRunApp>,
    #[serde(default)]
    check_suite: Option<ApiCheckSuiteRef>,
    #[serde(default)]
    started_at: Option<String>,
    #[serde(default)]
    completed_at: Option<String>,
}

/// The check run's app — the slug is the whole of what the read needs.
#[derive(serde::Deserialize)]
struct ApiCheckRunApp {
    #[serde(default, deserialize_with = "null_as_empty")]
    slug: String,
}

/// The check suite the run belongs to — its ID is the log chain's
/// anchor.
#[derive(serde::Deserialize)]
struct ApiCheckSuiteRef {
    #[serde(default)]
    id: Option<u64>,
}

/// One API check run as a [`CheckRun`]: the strings stand trimmed and
/// blank-as-absent, the raw status and conclusion kept as the API
/// spelled them — the UI folds them into its display states.
fn to_check_run(api: &ApiCheckRun) -> CheckRun {
    CheckRun {
        id: api.id,
        name: api.name.trim().to_owned(),
        status: api.status.trim().to_owned(),
        conclusion: trim_opt(api.conclusion.as_deref()),
        html_url: trim_opt(api.html_url.as_deref()),
        app_slug: api
            .app
            .as_ref()
            .map(|app| app.slug.trim().to_owned())
            .filter(|slug| !slug.is_empty()),
        check_suite_id: api.check_suite.as_ref().and_then(|suite| suite.id),
        started_at: trim_opt(api.started_at.as_deref()),
        completed_at: trim_opt(api.completed_at.as_deref()),
    }
}

/// An optional API string as the reads carry it: trimmed, and blank —
/// or absent — standing `None`.
fn trim_opt(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

/// One API workflow run as a [`PendingWorkflowRun`]: the name stands
/// the workflow's own when it carries one, the run's title behind it,
/// and a bare fallback behind that — the strings trimmed and
/// blank-as-absent, the way every read carries them.
fn to_pending_workflow_run(api: &ApiWorkflowRun) -> PendingWorkflowRun {
    PendingWorkflowRun {
        id: api.id,
        name: trim_opt(Some(api.name.as_str()))
            .or_else(|| trim_opt(api.display_title.as_deref()))
            .unwrap_or_else(|| "Workflow run".to_owned()),
        html_url: trim_opt(api.html_url.as_deref()),
    }
}

/// The workflow runs of a page that stand awaiting approval — the fork
/// and first-time-contributor gate — as [`PendingWorkflowRun`]s, in the
/// page's own order. A run standing past the gate has run or never met
/// it, and stands nothing here.
fn awaiting_approval(runs: &[ApiWorkflowRun]) -> Vec<PendingWorkflowRun> {
    runs.iter()
        .filter(|run| gates_on_approval(run))
        .map(to_pending_workflow_run)
        .collect()
}

/// Whether a workflow run stands gated on the fork approval. The API
/// wears two shapes for it, verified against the live endpoint: the
/// `action_required` conclusion over a completed status — the run
/// created, never started, zero jobs, its page reading "awaiting
/// approval from a maintainer" under a status of "Action required" —
/// and the `waiting` status GitHub Actions reserves for runs the gate
/// holds ("only GitHub Actions can set a status of waiting, pending, or
/// requested"). Both stand; every other shape has passed the gate.
fn gates_on_approval(run: &ApiWorkflowRun) -> bool {
    run.status
        .as_deref()
        .is_some_and(|status| status.eq_ignore_ascii_case("waiting"))
        || run
            .conclusion
            .as_deref()
            .is_some_and(|conclusion| conclusion.eq_ignore_ascii_case("action_required"))
}

/// The check-run ID a job's `check_run_url` carries — the URL's last
/// path segment, GitHub's own exact key from job to check. A URL that
/// stands no ID stands nothing: the name's fallback reads behind it.
fn check_run_id_of(url: &str) -> Option<u64> {
    url.rsplit('/').next()?.parse().ok()
}

/// The job's ID a check's GitHub page carries: the Actions URL's
/// `/job/{id}` segment — `…/actions/runs/{run}/job/{job}`. A page that
/// stands no job ID stands nothing: the suite chain reads behind it.
fn job_id_of(html_url: Option<&str>) -> Option<u64> {
    let url = html_url?;
    let (_, rest) = url.rsplit_once("/job/")?;
    let digits = rest
        .split(|c: char| !c.is_ascii_digit())
        .next()
        .unwrap_or_default();
    if digits.is_empty() {
        return None;
    }
    digits.parse().ok()
}

/// A page of a repository's workflow runs, exactly as the API's list
/// carries it — the run behind a check suite read off its head.
#[derive(serde::Deserialize)]
struct ApiWorkflowRuns {
    #[serde(default)]
    workflow_runs: Vec<ApiWorkflowRun>,
}

/// One workflow run as the API's list carries it: the ID the job list
/// keys on, the workflow's name — the sheet's title prefix — and, for
/// the approval read, the raw status and conclusion, the run's title,
/// and the run's page. Every field but the ID defaults: a run GitHub
/// lists without one stands with the default in it, never rejected whole.
#[derive(serde::Deserialize)]
struct ApiWorkflowRun {
    id: u64,
    #[serde(default, deserialize_with = "null_as_empty")]
    name: String,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    conclusion: Option<String>,
    #[serde(default)]
    display_title: Option<String>,
    #[serde(default)]
    html_url: Option<String>,
}

/// One page of a workflow run's jobs, exactly as the API's list
/// carries it.
#[derive(serde::Deserialize)]
struct ApiWorkflowJobs {
    #[serde(default)]
    jobs: Vec<ApiWorkflowJob>,
}

/// One job as the run's list carries it: the ID the log endpoint keys
/// on, the name, the check-run URL the job's own key rides, and the raw
/// status and conclusion — the sheet folds them into its display states
/// exactly like a check run's.
#[derive(serde::Deserialize)]
struct ApiWorkflowJob {
    id: u64,
    #[serde(default, deserialize_with = "null_as_empty")]
    name: String,
    /// The job's check-run URL — `…/check-runs/{id}`, GitHub's exact
    /// key from job to check. Absent shapes stand nothing: the name's
    /// fallback reads behind it.
    #[serde(default)]
    check_run_url: Option<String>,
    /// The workflow's name — the sheet's title prefix; the run behind
    /// the suite stands behind it when absent.
    #[serde(default)]
    workflow_name: Option<String>,
    #[serde(default, deserialize_with = "null_as_empty")]
    status: String,
    #[serde(default)]
    conclusion: Option<String>,
    #[serde(default)]
    started_at: Option<String>,
    #[serde(default)]
    completed_at: Option<String>,
    /// The job's steps — GitHub's own sections over the log's lines,
    /// each one's stamps assigning the log's lines to it.
    #[serde(default)]
    steps: Vec<ApiWorkflowJobStep>,
}

/// One step of a workflow job, exactly as the API carries it: the
/// step's name, its raw state, and its stamps.
#[derive(serde::Deserialize)]
struct ApiWorkflowJobStep {
    #[serde(default, deserialize_with = "null_as_empty")]
    name: String,
    #[serde(default, deserialize_with = "null_as_empty")]
    status: String,
    #[serde(default)]
    conclusion: Option<String>,
    #[serde(default)]
    started_at: Option<String>,
    #[serde(default)]
    completed_at: Option<String>,
}

/// The GraphQL answer's envelope: `data` stands when the query ran
/// and `errors` names what failed — GitHub answers both with 200, so
/// the envelope decides.
#[derive(serde::Deserialize)]
struct ApiDecisionEnvelope {
    #[serde(default)]
    data: Option<ApiDecisionData>,
    #[serde(default)]
    errors: Vec<ApiGraphQLError>,
}

/// One error the GraphQL answer carries — its message names the
/// complaint.
#[derive(serde::Deserialize)]
struct ApiGraphQLError {
    #[serde(default, deserialize_with = "null_as_empty")]
    message: String,
}

/// The decisions query's `data`: the repository the query named.
#[derive(serde::Deserialize)]
struct ApiDecisionData {
    #[serde(default)]
    repository: Option<ApiDecisionRepository>,
}

/// The repository's open pull-request connection — GraphQL's own
/// camelCase spelling.
#[derive(serde::Deserialize)]
struct ApiDecisionRepository {
    #[serde(rename = "pullRequests", default)]
    pull_requests: Option<ApiDecisionNodes>,
}

/// The connection's page: the nodes, each a request's number and the
/// decision GitHub computes for it.
#[derive(serde::Deserialize)]
struct ApiDecisionNodes {
    #[serde(default)]
    nodes: Vec<ApiDecisionNode>,
}

/// One request's node: its number and the decision's own spelling —
/// `APPROVED`, `CHANGES_REQUESTED`, `REVIEW_REQUIRED` — absent when
/// the API reports none. GraphQL's camelCase spelling rides the
/// struct.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiDecisionNode {
    number: u64,
    #[serde(default)]
    review_decision: Option<String>,
}

/// GitHub's decision as the row reads it: the two verdicts stand;
/// `REVIEW_REQUIRED` — no verdict yet — and anything unspelled stand
/// nothing: the row carries no badge for them.
fn review_decision(spelling: Option<&str>) -> Option<ReviewDecision> {
    match spelling.unwrap_or_default().trim().to_uppercase().as_str() {
        "APPROVED" => Some(ReviewDecision::Approved),
        "CHANGES_REQUESTED" => Some(ReviewDecision::ChangesRequested),
        _ => None,
    }
}

/// The decisions answer read into the verdicts by number: the errors
/// fail the read in as many words — GraphQL carries them with 200 —
/// and a node whose decision the API does not spell stands out of the
/// answer: the row carries no badge for it. An answer carrying neither
/// data nor errors stands nothing — the query ran, the repository
/// simply reported no requests.
fn decisions_from_envelope(
    envelope: ApiDecisionEnvelope,
) -> RediffResult<Vec<(u64, ReviewDecision)>> {
    if let Some(error) = envelope.errors.first() {
        return Err(RediffError::GitHub(format!(
            "the GitHub API's GraphQL answer carries an error: {}",
            error.message
        )));
    }
    let nodes = envelope
        .data
        .and_then(|data| data.repository)
        .and_then(|repository| repository.pull_requests)
        .map_or_else(Vec::new, |nodes| nodes.nodes);
    Ok(nodes
        .into_iter()
        .filter_map(|node| {
            Some((
                node.number,
                review_decision(node.review_decision.as_deref())?,
            ))
        })
        .collect())
}

// ----------------------------------------------------------------------
// The merge method's GraphQL shapes
// ----------------------------------------------------------------------

/// The merge-method query's answer envelope: `data` stands when the
/// query ran and `errors` names what failed — GitHub answers both
/// with 200, so the envelope decides. The same shape every GraphQL
/// read of this module reads.
#[derive(serde::Deserialize)]
struct ApiMergeMethodEnvelope {
    #[serde(default)]
    data: Option<ApiMergeMethodData>,
    #[serde(default)]
    errors: Vec<ApiGraphQLError>,
}

/// The merge-method query's `data`: the repository the query named.
#[derive(serde::Deserialize)]
struct ApiMergeMethodData {
    #[serde(default)]
    repository: Option<ApiMergeMethodRepository>,
}

/// The repository's merge standing — GraphQL's camelCase spelling
/// rides the struct. The three flags stand the repository's settings;
/// the viewer's default stands the method GitHub proposes for it. A
/// flag the API reports without a stand stands `None` — the read
/// stands it out of the allowed methods rather than guess.
#[derive(serde::Deserialize)]
struct ApiMergeMethodRepository {
    #[serde(rename = "mergeCommitAllowed", default)]
    merge_commit_allowed: Option<bool>,
    #[serde(rename = "squashMergeAllowed", default)]
    squash_merge_allowed: Option<bool>,
    #[serde(rename = "rebaseMergeAllowed", default)]
    rebase_merge_allowed: Option<bool>,
    #[serde(rename = "viewerDefaultMergeMethod", default)]
    viewer_default_merge_method: Option<String>,
    #[serde(rename = "pullRequest", default)]
    pull_request: Option<ApiMergeMethodPullRequest>,
}

/// The repository's pull request. A request GitHub does not carry
/// stands `None` — the read stands the repository's flags alone for
/// it, the merge call's own refusal naming the missing request.
#[derive(serde::Deserialize)]
struct ApiMergeMethodPullRequest {
    #[serde(rename = "baseRef", default)]
    base_ref: Option<ApiMergeMethodBaseRef>,
}

/// The pull request's base branch — GraphQL's camelCase spelling
/// rides the struct.
#[derive(serde::Deserialize)]
struct ApiMergeMethodBaseRef {
    /// The branch's classic branch-protection rule, when one stands.
    #[serde(rename = "branchProtectionRule", default)]
    branch_protection_rule: Option<ApiMergeMethodProtectionRule>,
    /// The branch's rules — the repository rulesets' own evaluation
    /// of what stands on it.
    #[serde(default)]
    rules: Option<ApiMergeMethodRules>,
}

/// The base branch's classic branch-protection rule.
#[derive(serde::Deserialize)]
struct ApiMergeMethodProtectionRule {
    #[serde(rename = "requiresLinearHistory", default)]
    requires_linear_history: Option<bool>,
}

/// The base branch's rules connection.
#[derive(serde::Deserialize)]
struct ApiMergeMethodRules {
    #[serde(default)]
    nodes: Vec<ApiMergeMethodRule>,
}

/// One rule standing on the base branch — its type as the schema's
/// `RepositoryRuleType` spells it.
#[derive(serde::Deserialize)]
struct ApiMergeMethodRule {
    #[serde(rename = "type", default)]
    r#type: String,
}

/// The merge-method answer read into the method the merge should
/// ride: the errors fail the read in as many words — GraphQL carries
/// them with 200. The repository's three flags stand the methods the
/// repository allows; linear history on the base branch — the
/// rulesets' own evaluation or the classic rule's stand — stands the
/// merge commit out whatever the flag says. The pick: the viewer's
/// default when it stands among the allowed methods, else the first
/// allowed in GitHub's preference order, else `None` — the merge
/// endpoint's own default rides then, and GitHub's refusal names
/// what it stands against.
fn merge_method_from_envelope(
    envelope: ApiMergeMethodEnvelope,
) -> RediffResult<Option<MergeMethod>> {
    if let Some(error) = envelope.errors.first() {
        return Err(RediffError::GitHub(format!(
            "the GitHub API's GraphQL answer carries an error: {}",
            error.message
        )));
    }
    let Some(repository) = envelope.data.and_then(|data| data.repository) else {
        return Ok(None);
    };
    // Linear history stands merge commits out: the base branch's own
    // rules carry it — a ruleset's `REQUIRED_LINEAR_HISTORY` — or the
    // classic branch-protection rule requires it.
    let linear_history = repository
        .pull_request
        .and_then(|pull_request| pull_request.base_ref)
        .is_some_and(|base_ref| {
            base_ref
                .branch_protection_rule
                .is_some_and(|rule| rule.requires_linear_history.unwrap_or(false))
                || base_ref.rules.is_some_and(|rules| {
                    rules
                        .nodes
                        .iter()
                        .any(|rule| r#rule.r#type == "REQUIRED_LINEAR_HISTORY")
                })
        });
    let mut allowed: Vec<MergeMethod> = Vec::with_capacity(3);
    if repository.merge_commit_allowed.unwrap_or(false) && !linear_history {
        allowed.push(MergeMethod::Merge);
    }
    if repository.squash_merge_allowed.unwrap_or(false) {
        allowed.push(MergeMethod::Squash);
    }
    if repository.rebase_merge_allowed.unwrap_or(false) {
        allowed.push(MergeMethod::Rebase);
    }
    // The pick: the viewer's default when the repository allows it,
    // else GitHub's preference order's first.
    let default = repository
        .viewer_default_merge_method
        .as_deref()
        .and_then(MergeMethod::from_graphql);
    Ok(default
        .filter(|method| allowed.contains(method))
        .or_else(|| MergeMethod::preferred(&allowed)))
}

// ----------------------------------------------------------------------
// The review threads' GraphQL shapes
// ----------------------------------------------------------------------

/// The threads query's answer envelope: `data` stands when the query
/// ran and `errors` names what failed — GitHub answers both with 200,
/// so the envelope decides. The same shape every GraphQL read of this
/// module reads.
#[derive(serde::Deserialize)]
struct ApiThreadsEnvelope {
    #[serde(default)]
    data: Option<ApiThreadsData>,
    #[serde(default)]
    errors: Vec<ApiGraphQLError>,
}

/// The threads query's `data`: the repository the query named.
#[derive(serde::Deserialize)]
struct ApiThreadsData {
    #[serde(default)]
    repository: Option<ApiThreadsRepository>,
}

/// The repository's pull request — GraphQL's camelCase spelling rides
/// the struct.
#[derive(serde::Deserialize)]
struct ApiThreadsRepository {
    #[serde(rename = "pullRequest", default)]
    pull_request: Option<ApiThreadsPullRequest>,
}

/// The pull request's review-threads connection.
#[derive(serde::Deserialize)]
struct ApiThreadsPullRequest {
    #[serde(rename = "reviewThreads", default)]
    review_threads: Option<ApiThreadConnection>,
}

/// One page of the threads connection: the page's info — whether
/// another page stands and the cursor it stands behind — and the
/// threads' nodes.
#[derive(serde::Deserialize)]
struct ApiThreadConnection {
    #[serde(rename = "pageInfo", default)]
    page_info: Option<ApiThreadPageInfo>,
    #[serde(default)]
    nodes: Vec<ApiThreadNode>,
}

/// The connection's page info: GraphQL's own camelCase spelling.
#[derive(serde::Deserialize, Clone, Debug)]
struct ApiThreadPageInfo {
    #[serde(rename = "hasNextPage", default)]
    has_next_page: bool,
    #[serde(rename = "endCursor", default)]
    end_cursor: Option<String>,
}

/// One thread's node: its node ID, its resolved stand, the side it was
/// placed on, and the comments' connection.
#[derive(serde::Deserialize)]
struct ApiThreadNode {
    #[serde(default)]
    id: String,
    #[serde(rename = "isResolved", default)]
    resolved: bool,
    #[serde(rename = "diffSide", default)]
    diff_side: Option<String>,
    #[serde(default)]
    comments: Option<ApiThreadComments>,
}

/// A thread's comments connection — the thread's comments, the root
/// first and its replies beneath, in the order GitHub sent them.
#[derive(serde::Deserialize)]
struct ApiThreadComments {
    #[serde(default)]
    nodes: Vec<ApiThreadCommentNode>,
}

/// One comment inside a thread as the GraphQL answer carries it: both
/// IDs, the author (nullable — a deleted account's comment carries no
/// author), the text, the stamp, the anchor's two spellings, and the
/// reply's parent. Every field but the two IDs defaults — one unspelled
/// null must not fail the whole answer.
#[derive(serde::Deserialize)]
struct ApiThreadCommentNode {
    /// The REST database ID — deprecated in the schema, still the shape
    /// every read of the comment's REST side keys on; a comment the API
    /// reports without one stands out of the answer (no operation could
    /// ever ride it).
    #[serde(rename = "databaseId", default)]
    database_id: Option<u64>,
    #[serde(default)]
    id: String,
    #[serde(default, deserialize_with = "null_as_empty")]
    body: String,
    #[serde(default)]
    author: Option<ApiActor>,
    #[serde(rename = "createdAt", default, deserialize_with = "null_as_empty")]
    created_at: String,
    #[serde(default, deserialize_with = "null_as_empty")]
    path: String,
    /// The anchor on the side the comment rides — the range's last
    /// line for a multi-line comment.
    #[serde(default)]
    line: Option<u32>,
    /// The anchor's other side's spelling: a LEFT-side comment's line
    /// can arrive here instead, and the file-level thread carries
    /// neither.
    #[serde(rename = "originalLine", default)]
    original_line: Option<u32>,
    /// The comment this one replies to — absent on a thread's root.
    #[serde(rename = "replyTo", default)]
    reply_to: Option<ApiReplyTarget>,
}

/// The reply's parent, as far as the nesting reads it: the answered
/// comment's node ID.
#[derive(serde::Deserialize)]
struct ApiReplyTarget {
    #[serde(default)]
    id: String,
}

/// The comment's author as the GraphQL answer carries it: the login
/// and the avatar image — a deleted account's comment stands without
/// the author at all. GraphQL's camelCase spelling rides the struct.
#[derive(serde::Deserialize)]
struct ApiActor {
    #[serde(default, deserialize_with = "null_as_empty")]
    login: String,
    #[serde(rename = "avatarUrl", default)]
    avatar_url: Option<String>,
}

/// One page of the threads answer: the threads it carried and the
/// connection's page info, for the walk's next step.
#[derive(Debug)]
struct ThreadsPage {
    threads: Vec<ReviewThread>,
    page_info: Option<ApiThreadPageInfo>,
}

/// The threads answer read into [`ReviewThread`]s: the errors fail the
/// read in as many words — GraphQL carries them with 200 — and an
/// answer carrying neither data nor errors stands nothing: the query
/// ran, the pull request simply carried no threads (or no such pull
/// request — GitHub reports neither as a complaint here).
fn threads_from_envelope(envelope: ApiThreadsEnvelope) -> RediffResult<ThreadsPage> {
    if let Some(error) = envelope.errors.first() {
        return Err(RediffError::GitHub(format!(
            "the GitHub API's GraphQL answer carries an error: {}",
            error.message
        )));
    }
    let connection = envelope
        .data
        .and_then(|data| data.repository)
        .and_then(|repository| repository.pull_request)
        .and_then(|pull_request| pull_request.review_threads);
    let page_info = connection
        .as_ref()
        .and_then(|connection| connection.page_info.clone());
    let threads = connection.map_or_else(Vec::new, |connection| {
        connection.nodes.into_iter().map(to_review_thread).collect()
    });
    Ok(ThreadsPage { threads, page_info })
}

/// One thread's node as a [`ReviewThread`]: the side reads through
/// [`review_side`] — the thread's own, standing for every comment in
/// it — and the comments follow, the ones GitHub reported without a
/// database ID standing out (no operation could ever ride them).
fn to_review_thread(node: ApiThreadNode) -> ReviewThread {
    let side = review_side(node.diff_side.as_deref());
    ReviewThread {
        node_id: node.id.trim().to_owned(),
        resolved: node.resolved,
        comments: node.comments.map_or_else(Vec::new, |comments| {
            comments
                .nodes
                .into_iter()
                .filter_map(|comment| to_thread_comment(comment, side))
                .collect()
        }),
    }
}

/// One thread comment's node as a [`ThreadComment`]: the author and the
/// avatar ride the entry's author, a deleted account's comment standing
/// without either; the anchor takes the side's own line, falling back
/// to the other side's spelling — a LEFT-side comment's line can arrive
/// as `originalLine` — and a file-level thread's stands `None`.
fn to_thread_comment(node: ApiThreadCommentNode, side: ReviewCommentSide) -> Option<ThreadComment> {
    let database_id = node.database_id?;
    Some(ThreadComment {
        database_id,
        node_id: node.id.trim().to_owned(),
        author: node
            .author
            .as_ref()
            .map(|actor| actor.login.trim().to_owned())
            .filter(|login| !login.is_empty())
            .unwrap_or_default(),
        avatar_url: node
            .author
            .as_ref()
            .and_then(|actor| actor.avatar_url.as_deref())
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .map(str::to_owned),
        body: node.body,
        created_at: node.created_at.trim().to_owned(),
        path: node.path.trim().to_owned(),
        line: node.line.or(node.original_line),
        side,
        reply_to: node
            .reply_to
            .map(|target| target.id.trim().to_owned())
            .filter(|id| !id.is_empty()),
    })
}

/// One API entry as a [`PullRequestReview`]: the reviewer and the face
/// ride the entry's user, a deleted account's review standing without
/// either; the state reads through [`ReviewState::from_api`], an
/// unspelled one standing as a comment.
fn to_pull_request_review(api: ApiPullRequestReview) -> PullRequestReview {
    PullRequestReview {
        id: api.id,
        author: api
            .user
            .as_ref()
            .map(|user| user.login.trim().to_owned())
            .filter(|login| !login.is_empty())
            .unwrap_or_default(),
        avatar_url: api
            .user
            .as_ref()
            .and_then(|user| user.avatar_url.as_deref())
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .map(str::to_owned),
        state: ReviewState::from_api(&api.state),
        body: api.body,
        submitted_at: api
            .submitted_at
            .map(|stamp| stamp.trim().to_owned())
            .filter(|stamp| !stamp.is_empty()),
        comments: Vec::new(),
    }
}

/// One API entry as a [`ReviewThreadComment`]: the anchor's side reads
/// through [`review_side`], and the author and the face ride the
/// entry's user.
fn to_review_thread_comment(api: ApiReviewThreadComment) -> ReviewThreadComment {
    ReviewThreadComment {
        id: api.id,
        author: api
            .user
            .as_ref()
            .map(|user| user.login.trim().to_owned())
            .filter(|login| !login.is_empty())
            .unwrap_or_default(),
        avatar_url: api
            .user
            .as_ref()
            .and_then(|user| user.avatar_url.as_deref())
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .map(str::to_owned),
        body: api.body,
        created_at: api.created_at.trim().to_owned(),
        path: api.path.trim().to_owned(),
        line: api.line,
        side: review_side(api.side.as_deref()),
    }
}

/// The comment's side from the API's own spelling: `LEFT` stands as
/// the original side, and `RIGHT` — like anything unspelled — as the
/// modified side, GitHub's own anchor for an inline comment.
fn review_side(side: Option<&str>) -> ReviewCommentSide {
    match side.unwrap_or_default().trim().to_uppercase().as_str() {
        "LEFT" => ReviewCommentSide::Original,
        _ => ReviewCommentSide::Modified,
    }
}

/// Group the API's inline comments under the reviews they ride: each
/// review stands with the comments its own post carried, in the order
/// the list carried them — oldest first. A comment no review carries
/// stands aside — it rides no review's thread — and one whose review
/// the list never answered stands aside the same.
///
/// A reply stands under the review its own post carried: GitHub files
/// every reply under a review of its own, and the reply-created review
/// stands with its replies — the review sheet stands a reply flat when
/// the thread's root rides another review. The counters read the
/// grouped shape: a review's total counts every comment its own post
/// carried, replies included.
fn attach_review_comments(
    mut reviews: Vec<PullRequestReview>,
    listed: Vec<ApiReviewThreadComment>,
) -> Vec<PullRequestReview> {
    for comment in listed {
        // The standing attribution: the comment's own review — GitHub
        // files every reply under a review of its own.
        let Some(review_id) = comment.pull_request_review_id else {
            continue;
        };
        if let Some(review) = reviews.iter_mut().find(|review| review.id == review_id) {
            review.comments.push(to_review_thread_comment(comment));
        }
    }
    reviews
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The job's `check_run_url` yields the check-run ID its last path
    /// segment carries — GitHub's exact key from job to check. A URL
    /// that stands no ID stands nothing: the name's fallback reads
    /// behind it.
    #[test]
    fn the_check_run_url_yields_its_id() {
        assert_eq!(
            check_run_id_of("https://api.github.com/repos/o/r/check-runs/1843425718"),
            Some(1_843_425_718),
            "the URL's last segment stands the ID"
        );
        assert_eq!(
            check_run_id_of("https://api.github.com/x/123/"),
            None,
            "a trailing slash stands no ID"
        );
        assert_eq!(check_run_id_of("not a url"), None, "a name stands no ID");
        assert_eq!(check_run_id_of(""), None, "nothing stands no ID");
    }

    /// The job's ID rides the check's own GitHub page: the Actions
    /// URL's `/job/{id}` segment stands it whole. A page that stands no
    /// job segment — a third-party check's, a bare URL — stands
    /// nothing: the suite chain reads behind it.
    #[test]
    fn the_check_page_yields_its_job_id() {
        assert_eq!(
            job_id_of(Some(
                "https://github.com/Treetscom/backend/actions/runs/51024366167/job/157532097404"
            )),
            Some(157_532_097_404),
            "the Actions page stands the job's ID"
        );
        assert_eq!(
            job_id_of(Some("https://github.com/o/r/checks/runs/123")),
            None,
            "a checks page stands no job segment"
        );
        assert_eq!(
            job_id_of(Some("https://github.com/o/r")),
            None,
            "a bare repo stands nothing"
        );
        assert_eq!(job_id_of(None), None, "no page stands nothing");
    }

    /// The details API's JSON reads into the fields the discussion
    /// carries: the description, the opening time, the author's login
    /// and face. A pull request carrying none of them stands empty
    /// rather than failing — the API's optional fields default.
    #[test]
    fn the_details_json_reads_into_its_fields() {
        let details: ApiPullRequestDetails = serde_json::from_str(
            r#"{
                "body": "Fixes the thing.\n\nSee the diff.",
                "created_at": "2026-12-01T10:00:00Z",
                "user": { "login": "octo", "avatar_url": "https://avatars.example/1" }
            }"#,
        )
        .expect("the details parse");
        assert_eq!(details.body, "Fixes the thing.\n\nSee the diff.");
        assert_eq!(details.created_at, "2026-12-01T10:00:00Z");
        let user = details.user.as_ref().expect("the author");
        assert_eq!(user.login, "octo");
        assert_eq!(
            user.avatar_url.as_deref(),
            Some("https://avatars.example/1"),
            "the author's face rides along"
        );

        // A bare pull-request page: the body, the stamp, and the user
        // stand empty — the tab shows what GitHub said, nothing more.
        let bare: ApiPullRequestDetails =
            serde_json::from_str(r#"{"number": 123}"#).expect("the bare page parses");
        assert_eq!(bare.body, "");
        assert_eq!(bare.created_at, "");
        assert!(bare.user.is_none());

        // A request left blank: GitHub sends the description as
        // `null`, not `""` — the empty default stands in its place,
        // the page never rejected whole.
        let blank: ApiPullRequestDetails = serde_json::from_str(
            r#"{"number": 123, "body": null, "created_at": "2026-12-01T10:00:00Z"}"#,
        )
        .expect("the blank page parses");
        assert_eq!(blank.body, "", "a null description stands empty");
    }

    /// The decisions answer reads into the verdicts by number: the
    /// two verdicts stand by their spellings, `REVIEW_REQUIRED` — no
    /// verdict yet — and a null or unspelled decision stand out of
    /// the answer, and an `errors` entry fails the read in as many
    /// words. GraphQL carries its errors with 200: the envelope
    /// decides.
    #[test]
    fn the_decisions_answer_reads_into_the_verdicts() {
        let envelope: ApiDecisionEnvelope = serde_json::from_str(
            r#"{
                "data": {
                    "repository": {
                        "pullRequests": {
                            "nodes": [
                                { "number": 12, "reviewDecision": "APPROVED" },
                                { "number": 7, "reviewDecision": "CHANGES_REQUESTED" },
                                { "number": 5, "reviewDecision": "REVIEW_REQUIRED" },
                                { "number": 3, "reviewDecision": null },
                                { "number": 1 }
                            ]
                        }
                    }
                }
            }"#,
        )
        .expect("the answer parses");
        let decisions = decisions_from_envelope(envelope).expect("the answer stands");
        assert_eq!(
            decisions,
            vec![
                (12, ReviewDecision::Approved),
                (7, ReviewDecision::ChangesRequested),
            ],
            "the verdicts stand by number; the rest stand out"
        );

        // The errors entry fails the read in as many words.
        let envelope: ApiDecisionEnvelope =
            serde_json::from_str(r#"{"errors": [{"message": "Something broke"}], "data": null}"#)
                .expect("the answer parses");
        let err = decisions_from_envelope(envelope).expect_err("the error fails the read");
        assert!(
            err.to_string().contains("Something broke"),
            "the complaint names itself: {err}"
        );

        // An answer carrying neither data nor errors stands nothing.
        let envelope: ApiDecisionEnvelope =
            serde_json::from_str(r#"{"data": {"repository": null}}"#).expect("the answer parses");
        assert_eq!(
            decisions_from_envelope(envelope).expect("stands").len(),
            0,
            "the empty answer stands nothing"
        );
    }

    /// Linear history on the base branch stands the merge commit out
    /// whatever the repository's flag says — the ruleset's own rule on
    /// the branch or the classic protection rule's stand — and the
    /// viewer's default rides among what stands allowed.
    #[test]
    fn the_linear_history_rule_stands_the_merge_commit_out() {
        // The repository allows all three and its ruleset stands
        // linear history on the base branch: the merge commit stands
        // out, and the viewer's squash default rides.
        let envelope: ApiMergeMethodEnvelope = serde_json::from_str(
            r#"{
                "data": {
                    "repository": {
                        "mergeCommitAllowed": true,
                        "squashMergeAllowed": true,
                        "rebaseMergeAllowed": true,
                        "viewerDefaultMergeMethod": "SQUASH",
                        "pullRequest": {
                            "baseRef": {
                                "rules": {
                                    "nodes": [
                                        { "type": "REQUIRED_LINEAR_HISTORY" },
                                        { "type": "NON_FAST_FORWARD" }
                                    ]
                                }
                            }
                        }
                    }
                }
            }"#,
        )
        .expect("the answer parses");
        assert_eq!(
            merge_method_from_envelope(envelope).expect("the answer stands"),
            Some(MergeMethod::Squash),
            "linear history stands the merge commit out; the viewer's default rides"
        );

        // The classic branch-protection rule stands linear history:
        // the merge commit stands out with no ruleset in sight.
        let envelope: ApiMergeMethodEnvelope = serde_json::from_str(
            r#"{
                "data": {
                    "repository": {
                        "mergeCommitAllowed": true,
                        "squashMergeAllowed": true,
                        "rebaseMergeAllowed": false,
                        "viewerDefaultMergeMethod": "MERGE",
                        "pullRequest": {
                            "baseRef": {
                                "branchProtectionRule": { "requiresLinearHistory": true },
                                "rules": { "nodes": [] }
                            }
                        }
                    }
                }
            }"#,
        )
        .expect("the answer parses");
        assert_eq!(
            merge_method_from_envelope(envelope).expect("the answer stands"),
            Some(MergeMethod::Squash),
            "the classic rule stands the merge commit out too"
        );
    }

    /// The viewer's default rides when the repository allows it, and
    /// GitHub's preference order picks when it stands against the
    /// repository — a disallowed default stands out of the pick.
    #[test]
    fn the_viewer_default_rides_when_the_repository_allows_it() {
        // No linear history and the viewer's default stands allowed:
        // the default rides.
        let envelope: ApiMergeMethodEnvelope = serde_json::from_str(
            r#"{
                "data": {
                    "repository": {
                        "mergeCommitAllowed": true,
                        "squashMergeAllowed": false,
                        "rebaseMergeAllowed": false,
                        "viewerDefaultMergeMethod": "MERGE",
                        "pullRequest": { "baseRef": { "rules": { "nodes": [] } } }
                    }
                }
            }"#,
        )
        .expect("the answer parses");
        assert_eq!(
            merge_method_from_envelope(envelope).expect("the answer stands"),
            Some(MergeMethod::Merge),
            "the viewer's default rides when the repository allows it"
        );

        // The viewer's default stands against the repository — merge
        // commits disallowed: GitHub's preference order picks the
        // squash instead.
        let envelope: ApiMergeMethodEnvelope = serde_json::from_str(
            r#"{
                "data": {
                    "repository": {
                        "mergeCommitAllowed": false,
                        "squashMergeAllowed": true,
                        "rebaseMergeAllowed": true,
                        "viewerDefaultMergeMethod": "MERGE",
                        "pullRequest": { "baseRef": null }
                    }
                }
            }"#,
        )
        .expect("the answer parses");
        assert_eq!(
            merge_method_from_envelope(envelope).expect("the answer stands"),
            Some(MergeMethod::Squash),
            "the disallowed default stands out; the preference order picks"
        );
    }

    /// The merge-method answer stands nothing when nothing stands
    /// allowed, fails on an `errors` entry in as many words, and
    /// stands nothing on an answer carrying neither data nor errors.
    #[test]
    fn the_merge_method_answer_fails_on_errors_and_stands_nothing() {
        // Nothing stands allowed: no method rides — the endpoint's
        // default takes the merge, and GitHub's refusal speaks.
        let envelope: ApiMergeMethodEnvelope = serde_json::from_str(
            r#"{
                "data": {
                    "repository": {
                        "mergeCommitAllowed": false,
                        "squashMergeAllowed": false,
                        "rebaseMergeAllowed": false,
                        "viewerDefaultMergeMethod": null,
                        "pullRequest": null
                    }
                }
            }"#,
        )
        .expect("the answer parses");
        assert_eq!(
            merge_method_from_envelope(envelope).expect("the answer stands"),
            None,
            "nothing allowed stands nothing"
        );

        // The errors entry fails the read in as many words.
        let envelope: ApiMergeMethodEnvelope =
            serde_json::from_str(r#"{"errors": [{"message": "Something broke"}], "data": null}"#)
                .expect("the answer parses");
        let err = merge_method_from_envelope(envelope).expect_err("the error fails the read");
        assert!(
            err.to_string().contains("Something broke"),
            "the complaint names itself: {err}"
        );

        // An answer carrying neither data nor errors stands nothing.
        let envelope: ApiMergeMethodEnvelope =
            serde_json::from_str(r#"{"data": {"repository": null}}"#).expect("the answer parses");
        assert_eq!(
            merge_method_from_envelope(envelope).expect("stands"),
            None,
            "the empty answer stands nothing"
        );
    }

    /// GitHub's preference order picks the merge method: the merge
    /// commit before the squash before the rebase — the order GitHub's
    /// merge box lists the allowed methods in — whatever order the
    /// answer arrived in, and nothing allowed picking nothing.
    #[test]
    fn the_preferred_merge_method_follows_githubs_order() {
        assert_eq!(
            MergeMethod::preferred(&[MergeMethod::Rebase, MergeMethod::Squash]),
            Some(MergeMethod::Squash),
            "the squash outranks the rebase"
        );
        assert_eq!(
            MergeMethod::preferred(&[MergeMethod::Merge, MergeMethod::Squash]),
            Some(MergeMethod::Merge),
            "the merge commit outranks the squash"
        );
        assert_eq!(
            MergeMethod::preferred(&[MergeMethod::Rebase]),
            Some(MergeMethod::Rebase),
            "the one allowed method stands for its own"
        );
        assert_eq!(
            MergeMethod::preferred(&[]),
            None,
            "nothing allowed picks nothing — the endpoint's default rides"
        );
    }

    /// The row's serde rides the picker's cache: a verdict round-trips
    /// in its own spelling, and a cached list from before the verdict
    /// stood up — a file carrying no `review_decision` — reads as
    /// rows without their badges, never rejected whole.
    #[test]
    fn the_row_rides_the_cache_with_and_without_its_verdict() {
        let with = PullRequest {
            number: 12,
            title: "Add a thing".to_owned(),
            author: "contributor".to_owned(),
            head_repo: None,
            head_ref: "feature".to_owned(),
            base_ref: "main".to_owned(),
            fork: false,
            head_sha: None,
            updated_at: String::new(),
            review_decision: Some(ReviewDecision::ChangesRequested),
        };
        let raw = serde_json::to_string(&with).expect("serializes");
        assert!(
            raw.contains("\"CHANGES_REQUESTED\""),
            "the verdict stands in its own spelling: {raw}"
        );
        let back: PullRequest = serde_json::from_str(&raw).expect("deserializes");
        assert_eq!(back, with);

        // The older file: no verdict in it — the row stands without
        // its badge, the cache never rejects it.
        let older = serde_json::from_str::<PullRequest>(
            r#"{
                "number": 7, "title": "Fix", "author": "contributor",
                "head_repo": null, "head_ref": "feature", "base_ref": "main",
                "fork": true
            }"#,
        )
        .expect("the older row parses");
        assert_eq!(older.number, 7);
        assert_eq!(
            older.review_decision, None,
            "the older row stands without its badge"
        );
    }

    /// The review list's JSON reads into the fields the reviews carry:
    /// the states map themselves, the reviewer and the face ride the
    /// entry's user, the submission stamp stands. A bare review — no
    /// user, no state, no body, no stamp — stands empty rather than
    /// failing, and a state the API has not spelled reads as a
    /// comment: one unknown must not fail the whole list.
    #[test]
    fn the_reviews_json_reads_into_its_fields() {
        let listed: Vec<ApiPullRequestReview> = serde_json::from_str(
            r#"[
                {
                    "id": 80,
                    "user": { "login": "octo", "avatar_url": "https://avatars.example/1" },
                    "state": "APPROVED",
                    "body": "Looks good to me.",
                    "submitted_at": "2026-12-01T10:00:00Z"
                },
                { "id": 81, "state": "CHANGES_REQUESTED", "submitted_at": null },
                { "id": 82, "state": "SOMETHING_NEW" },
                { "id": 83 }
            ]"#,
        )
        .expect("the list parses");
        let reviews: Vec<PullRequestReview> =
            listed.into_iter().map(to_pull_request_review).collect();
        assert_eq!(reviews[0].author, "octo");
        assert_eq!(
            reviews[0].avatar_url.as_deref(),
            Some("https://avatars.example/1")
        );
        assert_eq!(reviews[0].state, ReviewState::Approved);
        assert_eq!(reviews[0].body, "Looks good to me.");
        assert_eq!(
            reviews[0].submitted_at.as_deref(),
            Some("2026-12-01T10:00:00Z")
        );
        assert_eq!(reviews[1].state, ReviewState::ChangesRequested);
        assert!(
            reviews[1].author.is_empty(),
            "a deleted account stands without one"
        );
        assert!(reviews[1].submitted_at.is_none());
        assert_eq!(
            reviews[2].state,
            ReviewState::Commented,
            "an unspelled state stands as a comment"
        );
        assert_eq!(
            reviews[3].state,
            ReviewState::Commented,
            "a bare review stands"
        );
        assert_eq!(reviews[3].body, "", "a bare review's message stands empty");
        assert!(reviews.iter().all(|review| review.comments.is_empty()));
    }

    /// The API's review comment reads into its anchor: the side's own
    /// spelling maps — `LEFT` the original side, `RIGHT` the modified
    /// one — and an unspelled or absent side stands as the modified
    /// side, GitHub's own anchor.
    #[test]
    fn the_review_comment_reads_its_anchor() {
        let listed: Vec<ApiReviewThreadComment> = serde_json::from_str(
            r#"[
                { "id": 7, "user": { "login": "octo" }, "body": "Here.", "created_at": "2026-12-02T10:00:00Z", "path": "src/main.rs", "line": 42, "side": "LEFT", "pull_request_review_id": 80 },
                { "id": 8, "body": "There.", "path": "src/lib.rs", "side": "RIGHT" },
                { "id": 9, "body": "Where." }
            ]"#,
        )
        .expect("the list parses");
        let comments: Vec<ReviewThreadComment> =
            listed.into_iter().map(to_review_thread_comment).collect();
        assert_eq!(comments[0].side, ReviewCommentSide::Original);
        assert_eq!(comments[0].line, Some(42));
        assert_eq!(comments[0].path, "src/main.rs");
        assert_eq!(comments[0].author, "octo");
        assert_eq!(comments[1].side, ReviewCommentSide::Modified);
        assert_eq!(
            comments[1].line, None,
            "an anchor the API omits stands none"
        );
        assert_eq!(comments[2].side, ReviewCommentSide::Modified);
    }

    /// The comments group under the reviews they ride, in the order
    /// the list carried them; a comment no review carries — one the
    /// API reports without a review, one whose review the list never
    /// answered — stands aside.
    #[test]
    fn the_review_comments_group_under_their_reviews() {
        let reviews = vec![
            PullRequestReview {
                id: 80,
                author: "octo".to_owned(),
                avatar_url: None,
                state: ReviewState::Approved,
                body: String::new(),
                submitted_at: None,
                comments: Vec::new(),
            },
            PullRequestReview {
                id: 81,
                author: "bot".to_owned(),
                avatar_url: None,
                state: ReviewState::ChangesRequested,
                body: String::new(),
                submitted_at: None,
                comments: Vec::new(),
            },
        ];
        let listed: Vec<ApiReviewThreadComment> = serde_json::from_str(
            r#"[
                { "id": 1, "body": "First.", "pull_request_review_id": 80 },
                { "id": 2, "body": "Second.", "pull_request_review_id": 81 },
                { "id": 3, "body": "Third.", "pull_request_review_id": 80 },
                { "id": 4, "body": "Riderless." },
                { "id": 5, "body": "Orphaned.", "pull_request_review_id": 99 }
            ]"#,
        )
        .expect("the list parses");
        let grouped = attach_review_comments(reviews, listed);
        assert_eq!(
            grouped[0].comments.iter().map(|c| c.id).collect::<Vec<_>>(),
            vec![1, 3],
            "the review's comments stand in the list's order"
        );
        assert_eq!(
            grouped[1].comments.iter().map(|c| c.id).collect::<Vec<_>>(),
            vec![2]
        );
    }

    /// Every comment stands under the review its own post carried:
    /// GitHub files every reply under a review of its own, and the
    /// grouping keys on that filing — the reply-created review stands
    /// with its replies, and the sheet stands one flat when its
    /// thread's root rides another review. A chain that leaves the
    /// list rides the review the comment's own post carried all the
    /// same.
    #[test]
    fn every_comment_rides_the_review_its_own_post_carried() {
        let reviews = vec![
            PullRequestReview {
                id: 80,
                author: "root-author".to_owned(),
                avatar_url: None,
                state: ReviewState::Commented,
                body: String::new(),
                submitted_at: None,
                comments: Vec::new(),
            },
            // The review GitHub files the replies under — they stand
            // with it, the sheet standing them flat when the thread's
            // root rides review 80.
            PullRequestReview {
                id: 81,
                author: "replier".to_owned(),
                avatar_url: None,
                state: ReviewState::Commented,
                body: String::new(),
                submitted_at: None,
                comments: Vec::new(),
            },
            PullRequestReview {
                id: 82,
                author: "lost-root-author".to_owned(),
                avatar_url: None,
                state: ReviewState::Commented,
                body: String::new(),
                submitted_at: None,
                comments: Vec::new(),
            },
        ];
        let listed: Vec<ApiReviewThreadComment> = serde_json::from_str(
            r#"[
                { "id": 1, "body": "Root.", "pull_request_review_id": 80 },
                { "id": 2, "body": "Reply.", "pull_request_review_id": 81, "in_reply_to_id": 1 },
                { "id": 3, "body": "Reply to reply.", "pull_request_review_id": 81, "in_reply_to_id": 2 },
                { "id": 4, "body": "Orphan reply.", "pull_request_review_id": 82, "in_reply_to_id": 99 }
            ]"#,
        )
        .expect("the list parses");
        let grouped = attach_review_comments(reviews, listed);
        assert_eq!(
            grouped[0].comments.iter().map(|c| c.id).collect::<Vec<_>>(),
            vec![1],
            "the root rides the review its own post carried"
        );
        assert_eq!(
            grouped[1].comments.iter().map(|c| c.id).collect::<Vec<_>>(),
            vec![2, 3],
            "the replies ride the review their own posts carried"
        );
        assert_eq!(
            grouped[2].comments.iter().map(|c| c.id).collect::<Vec<_>>(),
            vec![4],
            "a chain that leaves the list rides the review the comment's own post carried"
        );
    }

    /// The threads answer reads into [`ReviewThread`]s: the resolved
    /// stand, the thread's side standing for every comment in it, both
    /// IDs per comment, the reply nesting, and the anchor's two
    /// spellings — a LEFT-side comment's line can arrive as
    /// `originalLine`, and a file-level thread's stands none. A
    /// deleted account's comment stands without its author, and a
    /// comment the API reports without a database ID stands out of the
    /// answer: no operation could ever ride it.
    #[test]
    fn the_threads_answer_reads_into_its_threads() {
        let envelope: ApiThreadsEnvelope = serde_json::from_str(
            r#"{
                "data": {
                    "repository": {
                        "pullRequest": {
                            "reviewThreads": {
                                "pageInfo": { "hasNextPage": false, "endCursor": null },
                                "nodes": [
                                    {
                                        "id": "THREAD_1",
                                        "isResolved": true,
                                        "diffSide": "RIGHT",
                                        "comments": {
                                            "nodes": [
                                                {
                                                    "databaseId": 101,
                                                    "id": "COMMENT_101",
                                                    "body": "Root here.",
                                                    "author": { "login": "octo", "avatarUrl": "https://avatars.example/1" },
                                                    "createdAt": "2026-12-24T10:00:00Z",
                                                    "path": "src/main.rs",
                                                    "line": 42,
                                                    "originalLine": 40,
                                                    "replyTo": null
                                                },
                                                {
                                                    "databaseId": 102,
                                                    "id": "COMMENT_102",
                                                    "body": "Reply here.",
                                                    "author": null,
                                                    "createdAt": "2026-12-24T10:05:00Z",
                                                    "path": "src/main.rs",
                                                    "line": 42,
                                                    "replyTo": { "id": "COMMENT_101" }
                                                },
                                                {
                                                    "databaseId": null,
                                                    "id": "COMMENT_103",
                                                    "body": "No database ID.",
                                                    "author": { "login": "ghost" }
                                                }
                                            ]
                                        }
                                    }
                                ]
                            }
                        }
                    }
                }
            }"#,
        )
        .expect("the answer parses");
        let page = threads_from_envelope(envelope).expect("the answer stands");
        assert!(
            !page
                .page_info
                .as_ref()
                .is_some_and(|info| info.has_next_page)
        );
        assert_eq!(page.threads.len(), 1);

        let thread = &page.threads[0];
        assert_eq!(thread.node_id, "THREAD_1");
        assert!(thread.resolved);
        // The comment without a database ID stands out of the answer.
        assert_eq!(thread.comments.len(), 2);
        let root = &thread.comments[0];
        assert_eq!(root.database_id, 101);
        assert_eq!(root.node_id, "COMMENT_101");
        assert_eq!(root.author, "octo");
        assert_eq!(
            root.avatar_url.as_deref(),
            Some("https://avatars.example/1")
        );
        assert_eq!(root.body, "Root here.");
        assert_eq!(root.created_at, "2026-12-24T10:00:00Z");
        assert_eq!(root.path, "src/main.rs");
        assert_eq!(
            root.line,
            Some(42),
            "the side's own line stands as the anchor"
        );
        assert_eq!(root.side, ReviewCommentSide::Modified);
        assert_eq!(root.reply_to, None, "the root carries no parent");
        let reply = &thread.comments[1];
        assert_eq!(
            reply.author, "",
            "a deleted account's comment stands without one"
        );
        assert_eq!(reply.avatar_url, None);
        assert_eq!(reply.reply_to.as_deref(), Some("COMMENT_101"));
    }

    /// The file-level thread carries no anchor at all, the LEFT-side
    /// thread's comments ride the original side, and a comment whose
    /// line arrived as `originalLine` anchors there — the side's own
    /// line standing first.
    #[test]
    fn the_left_and_file_level_threads_read_their_anchors() {
        let envelope: ApiThreadsEnvelope = serde_json::from_str(
            r#"{
                "data": {
                    "repository": {
                        "pullRequest": {
                            "reviewThreads": {
                                "pageInfo": { "hasNextPage": true, "endCursor": "cursor-2" },
                                "nodes": [
                                    {
                                        "id": "THREAD_2",
                                        "isResolved": false,
                                        "diffSide": "LEFT",
                                        "comments": {
                                            "nodes": [
                                                {
                                                    "databaseId": 201,
                                                    "id": "COMMENT_201",
                                                    "body": "File-level.",
                                                    "author": { "login": "bot" },
                                                    "createdAt": "2026-12-24T11:00:00Z",
                                                    "path": "src/lib.rs",
                                                    "line": null,
                                                    "originalLine": null
                                                },
                                                {
                                                    "databaseId": 202,
                                                    "id": "COMMENT_202",
                                                    "body": "Left-side line.",
                                                    "author": { "login": "octo" },
                                                    "createdAt": "2026-12-24T11:05:00Z",
                                                    "path": "src/lib.rs",
                                                    "line": null,
                                                    "originalLine": 7
                                                }
                                            ]
                                        }
                                    }
                                ]
                            }
                        }
                    }
                }
            }"#,
        )
        .expect("the answer parses");
        let page = threads_from_envelope(envelope).expect("the answer stands");
        assert!(
            page.page_info
                .as_ref()
                .is_some_and(|info| info.has_next_page)
        );
        let thread = &page.threads[0];
        assert!(!thread.resolved);
        // The file-level thread: no anchor at all.
        assert_eq!(thread.comments[0].line, None);
        assert_eq!(thread.comments[0].side, ReviewCommentSide::Original);
        // The LEFT-side comment whose line arrived as `originalLine`.
        assert_eq!(thread.comments[1].line, Some(7));
        assert_eq!(thread.comments[1].side, ReviewCommentSide::Original);
    }

    /// An `errors` entry fails the threads read in as many words —
    /// GraphQL carries its errors with 200, so the envelope decides —
    /// and an answer carrying neither data nor errors stands nothing:
    /// the query ran, the pull request simply carried no threads.
    #[test]
    fn the_threads_answer_reads_its_errors_and_empties() {
        let envelope: ApiThreadsEnvelope =
            serde_json::from_str(r#"{"errors": [{"message": "Something broke"}], "data": null}"#)
                .expect("the answer parses");
        let err = threads_from_envelope(envelope).expect_err("the error fails the read");
        assert!(
            err.to_string().contains("Something broke"),
            "the complaint names itself: {err}"
        );

        let envelope: ApiThreadsEnvelope =
            serde_json::from_str(r#"{"data": {"repository": null}}"#).expect("the answer parses");
        let page = threads_from_envelope(envelope).expect("stands");
        assert!(page.threads.is_empty(), "the empty answer stands nothing");
        assert!(page.page_info.is_none());
    }

    /// The resolve mutations' payload: the query the stand picks —
    /// resolve or unresolve — and the thread's node ID as the whole
    /// variable.
    #[test]
    fn the_resolve_payloads_carry_the_thread_and_the_stand() {
        let resolved = resolve_thread_payload("THREAD_1", true);
        assert!(
            resolved["query"]
                .as_str()
                .is_some_and(|q| q.contains("resolveReviewThread")),
            "the resolve mutation stands behind the resolve: {resolved}"
        );
        assert!(
            !resolved["query"]
                .as_str()
                .is_some_and(|q| q.contains("unresolveReviewThread"))
        );
        assert_eq!(resolved["variables"]["threadId"], "THREAD_1");

        let unresolved = resolve_thread_payload("THREAD_2", false);
        assert!(
            unresolved["query"]
                .as_str()
                .is_some_and(|q| q.contains("unresolveReviewThread")),
            "the unresolve mutation stands behind the stand-down: {unresolved}"
        );
        assert_eq!(unresolved["variables"]["threadId"], "THREAD_2");
    }

    /// The replies payload: the reply's text under the body — the
    /// shape the replies endpoint carries.
    #[test]
    fn the_reply_payload_carries_the_text() {
        let payload = reply_payload("Looks good to me!");
        assert_eq!(payload["body"], "Looks good to me!");
    }

    /// The resolution index maps every thread comment's database ID to
    /// its thread's resolved stand; a comment no thread carries stands
    /// out of it.
    #[test]
    fn the_resolution_index_maps_comments_to_their_threads() {
        let threads = vec![ReviewThread {
            node_id: "THREAD_1".to_owned(),
            resolved: true,
            comments: vec![
                thread_comment(101, "COMMENT_101"),
                thread_comment(102, "COMMENT_102"),
            ],
        }];
        let index = thread_resolution_index(&threads);
        assert_eq!(index.get(&101), Some(&true));
        assert_eq!(index.get(&102), Some(&true));
        assert_eq!(index.get(&999), None, "an unthreaded comment stands out");
    }

    /// The counters join the reviews with the threads: a review's total
    /// counts every comment it carries — replies included — and its
    /// resolved count reads each comment's thread's stand. A comment
    /// whose thread the threads' answer never carried counts toward the
    /// total alone, and a review without comments stands `0/0`.
    #[test]
    fn the_counters_join_the_reviews_with_the_threads() {
        let reviews = vec![
            PullRequestReview {
                id: 80,
                author: "octo".to_owned(),
                avatar_url: None,
                state: ReviewState::Commented,
                body: String::new(),
                submitted_at: None,
                // The root plus the reply that rides it — both counted.
                comments: vec![review_comment(101), review_comment(102)],
            },
            PullRequestReview {
                id: 81,
                author: "bot".to_owned(),
                avatar_url: None,
                state: ReviewState::Approved,
                body: String::new(),
                submitted_at: None,
                // A comment whose thread the fetch never answered.
                comments: vec![review_comment(301)],
            },
            PullRequestReview {
                id: 82,
                author: "quiet".to_owned(),
                avatar_url: None,
                state: ReviewState::Commented,
                body: String::new(),
                submitted_at: None,
                comments: Vec::new(),
            },
        ];
        // Thread 1 stands resolved and carries both of review 80's
        // comments; review 81's comment rides no thread.
        let threads = vec![ReviewThread {
            node_id: "THREAD_1".to_owned(),
            resolved: true,
            comments: vec![
                thread_comment(101, "COMMENT_101"),
                thread_comment(102, "COMMENT_102"),
            ],
        }];
        let counters = review_counters(&reviews, &threads);
        assert_eq!(
            counters.get(&80),
            Some(&ReviewCounters {
                resolved: 2,
                total: 2
            }),
            "every comment of a resolved thread counts resolved"
        );
        assert_eq!(
            counters.get(&81),
            Some(&ReviewCounters {
                resolved: 0,
                total: 1
            }),
            "an unthreaded comment counts toward the total alone"
        );
        assert_eq!(
            counters.get(&82),
            Some(&ReviewCounters::default()),
            "a review without comments stands 0/0"
        );
    }

    /// A thread comment for the counter tests: the IDs are all the
    /// counters read.
    fn thread_comment(database_id: u64, node_id: &str) -> ThreadComment {
        ThreadComment {
            database_id,
            node_id: node_id.to_owned(),
            author: String::new(),
            avatar_url: None,
            body: String::new(),
            created_at: String::new(),
            path: String::new(),
            line: None,
            side: ReviewCommentSide::Modified,
            reply_to: None,
        }
    }

    /// A review comment for the counter tests: the database ID is all
    /// the join reads.
    fn review_comment(id: u64) -> ReviewThreadComment {
        ReviewThreadComment {
            id,
            author: String::new(),
            avatar_url: None,
            body: String::new(),
            created_at: String::new(),
            path: String::new(),
            line: None,
            side: ReviewCommentSide::Modified,
        }
    }

    /// The verdict reads the reviews: an outstanding approval stands
    /// approved, an outstanding request for changes stands blocking —
    /// it outranks the approval when both stand — and dismissed,
    /// commented, and pending reviews carry no verdict. An empty list
    /// stands nothing.
    #[test]
    fn the_verdict_reads_the_reviews() {
        let review = |state| PullRequestReview {
            id: 1,
            author: "octo".to_owned(),
            avatar_url: None,
            state,
            body: String::new(),
            submitted_at: None,
            comments: Vec::new(),
        };
        assert_eq!(review_verdict(&[]), None, "no reviews stand no verdict");
        assert_eq!(
            review_verdict(&[review(ReviewState::Commented)]),
            None,
            "a comment carries no verdict"
        );
        assert_eq!(
            review_verdict(&[review(ReviewState::Approved)]),
            Some(PullRequestVerdict::Approved)
        );
        assert_eq!(
            review_verdict(&[review(ReviewState::ChangesRequested)]),
            Some(PullRequestVerdict::ChangesRequested)
        );
        assert_eq!(
            review_verdict(&[
                review(ReviewState::Approved),
                review(ReviewState::ChangesRequested),
            ]),
            Some(PullRequestVerdict::ChangesRequested),
            "the blocking verdict outranks the approving one"
        );
        assert_eq!(
            review_verdict(&[
                review(ReviewState::Dismissed),
                review(ReviewState::Approved)
            ]),
            Some(PullRequestVerdict::Approved),
            "a dismissal carries no verdict of its own"
        );
        assert!(
            !ReviewState::Dismissed.is_verdict() && !ReviewState::Pending.is_verdict(),
            "a dismissal and a pending review carry no verdict"
        );
    }

    /// The review's serde round trip: the cache stands reviews between
    /// sessions exactly as they fell — the states and the sides in
    /// their own spellings.
    #[test]
    fn the_reviews_round_trip_through_the_cache() {
        let reviews = vec![PullRequestReview {
            id: 80,
            author: "octo".to_owned(),
            avatar_url: Some("https://avatars.example/1".to_owned()),
            state: ReviewState::ChangesRequested,
            body: "Fix the thing.".to_owned(),
            submitted_at: Some("2026-12-01T10:00:00Z".to_owned()),
            comments: vec![ReviewThreadComment {
                id: 7,
                author: "octo".to_owned(),
                avatar_url: None,
                body: "Here.".to_owned(),
                created_at: "2026-12-02T10:00:00Z".to_owned(),
                path: "src/main.rs".to_owned(),
                line: Some(42),
                side: ReviewCommentSide::Original,
            }],
        }];
        let raw = serde_json::to_string(&reviews).expect("serializes");
        assert!(
            raw.contains("\"CHANGES_REQUESTED\"") && raw.contains("\"LEFT\""),
            "the states and the sides stand in their own spellings: {raw}"
        );
        let back: Vec<PullRequestReview> = serde_json::from_str(&raw).expect("deserializes");
        assert_eq!(back, reviews);
    }

    /// The thread's serde round trip: the cache stands threads between
    /// sessions exactly as they fell — the resolved stands, the sides
    /// in their own spellings, and both IDs per comment whole.
    #[test]
    fn the_threads_round_trip_through_the_cache() {
        let threads = vec![ReviewThread {
            node_id: "THREAD_1".to_owned(),
            resolved: true,
            comments: vec![ThreadComment {
                database_id: 101,
                node_id: "COMMENT_101".to_owned(),
                author: "octo".to_owned(),
                avatar_url: Some("https://avatars.example/1".to_owned()),
                body: "Root here.".to_owned(),
                created_at: "2026-12-24T10:00:00Z".to_owned(),
                path: "src/main.rs".to_owned(),
                line: Some(42),
                side: ReviewCommentSide::Original,
                reply_to: None,
            }],
        }];
        let raw = serde_json::to_string(&threads).expect("serializes");
        assert!(
            raw.contains("\"LEFT\"") && raw.contains("\"database_id\":101"),
            "the sides and the IDs stand in their own spellings: {raw}"
        );
        let back: Vec<ReviewThread> = serde_json::from_str(&raw).expect("deserializes");
        assert_eq!(back, threads);
    }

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
        // No head commit reported: the watcher has no head to weigh.
        assert_eq!(pr.head_sha, None);
        assert_eq!(pr.updated_at, "");
    }

    #[test]
    fn the_pull_request_carries_its_head_commit_and_activity_stamp() {
        // The watcher's two signals ride the list entry: the head the
        // PR stands at, and when GitHub last updated it.
        let pr = to_pull_request(&api_pr(
            r#"{
                "number": 42,
                "title": "Add a thing",
                "head": { "ref": "feature", "sha": "abc123" },
                "base": { "ref": "main" },
                "updated_at": "2026-12-22T23:27:43Z"
            }"#,
        ));
        assert_eq!(pr.head_sha.as_deref(), Some("abc123"));
        assert_eq!(pr.updated_at, "2026-12-22T23:27:43Z");
        // A blank SHA stands as none, a blank stamp as empty.
        let pr = to_pull_request(&api_pr(
            r#"{ "number": 1, "head": { "ref": "x", "sha": "  " }, "updated_at": "  " }"#,
        ));
        assert_eq!(pr.head_sha, None);
        assert_eq!(pr.updated_at, "");
    }

    /// The discussion's page JSON as the API carries it.
    fn api_details(json: &str) -> ApiPullRequestDetails {
        serde_json::from_str(json).expect("the page parses")
    }

    #[test]
    fn the_discussion_carries_its_two_ends() {
        let discussion = to_pull_request_discussion(
            api_details(
                r#"{
                    "body": "Fixes the thing.",
                    "created_at": "2026-12-01T10:00:00Z",
                    "user": { "login": "contributor", "avatar_url": "https://face" },
                    "head": { "ref": "feature", "repo": { "full_name": "contributor/repo" } },
                    "base": { "ref": "main", "repo": { "full_name": "owner/repo" } }
                }"#,
            ),
            vec![PullRequestComment {
                id: 7,
                author: "octo".to_owned(),
                avatar_url: None,
                body: "The bot's summary.".to_owned(),
                created_at: "2026-12-02T09:00:00Z".to_owned(),
            }],
        );
        assert_eq!(discussion.body, "Fixes the thing.");
        assert_eq!(discussion.author, "contributor");
        assert_eq!(discussion.author_avatar.as_deref(), Some("https://face"));
        assert_eq!(discussion.created_at, "2026-12-01T10:00:00Z");
        assert_eq!(discussion.head_repo.as_deref(), Some("contributor/repo"));
        assert_eq!(discussion.head_ref, "feature");
        assert_eq!(discussion.base_ref, "main");
        assert!(discussion.fork);
        // The conversation comments ride through as they were listed.
        assert_eq!(discussion.comments.len(), 1);
        assert_eq!(discussion.comments[0].author, "octo");
    }

    #[test]
    fn a_same_repository_discussion_is_no_fork() {
        let discussion = to_pull_request_discussion(
            api_details(
                r#"{
                    "head": { "ref": "fix", "repo": { "full_name": "owner/repo" } },
                    "base": { "ref": "main", "repo": { "full_name": "owner/repo" } }
                }"#,
            ),
            Vec::new(),
        );
        assert!(!discussion.fork);
        assert_eq!(discussion.head_repo.as_deref(), Some("owner/repo"));
    }

    #[test]
    fn a_deleted_forks_discussion_names_no_repository() {
        // GitHub reports no head repository once the fork is gone: the
        // discussion stands the fork flag and the branch alone — there
        // is no repository left to name. A blank body reads as the
        // empty default.
        let discussion = to_pull_request_discussion(
            api_details(
                r#"{ "head": { "ref": "ghost" }, "base": { "ref": "main", "repo": { "full_name": "owner/repo" } } }"#,
            ),
            Vec::new(),
        );
        assert!(discussion.fork);
        assert_eq!(discussion.head_repo, None);
        assert_eq!(discussion.head_ref, "ghost");
        assert_eq!(discussion.body, "");
    }

    #[test]
    fn a_conversation_comment_stands_with_its_author_and_face() {
        let listed: ApiIssueComment = serde_json::from_str(
            r#"{
                "id": 7,
                "user": { "login": "octo", "avatar_url": "https://face" },
                "body": "Looks good to me",
                "created_at": "2026-12-02T09:00:00Z"
            }"#,
        )
        .expect("the entry parses");
        let comment = to_pull_request_comment(listed);
        assert_eq!(comment.id, 7);
        assert_eq!(comment.author, "octo");
        assert_eq!(comment.avatar_url.as_deref(), Some("https://face"));
        assert_eq!(comment.body, "Looks good to me");
        assert_eq!(comment.created_at, "2026-12-02T09:00:00Z");
    }

    #[test]
    fn a_deleted_accounts_conversation_comment_stands_without_either() {
        let listed: ApiIssueComment =
            serde_json::from_str(r#"{ "id": 8, "user": null, "body": null }"#)
                .expect("the entry parses");
        let comment = to_pull_request_comment(listed);
        assert_eq!(comment.author, "");
        assert_eq!(comment.avatar_url, None);
        assert_eq!(comment.body, "");
        assert_eq!(comment.created_at, "");
    }

    /// A pull request for the diff tests: the number, the head SHA,
    /// and the activity stamp — the three fields the diff weighs.
    fn watch_pr(number: u64, head_sha: Option<&str>, updated_at: &str) -> PullRequest {
        PullRequest {
            number,
            title: format!("PR {number}"),
            author: "someone".to_owned(),
            head_repo: None,
            head_ref: format!("pr-{number}"),
            base_ref: "main".to_owned(),
            fork: false,
            head_sha: head_sha.map(str::to_owned),
            updated_at: updated_at.to_owned(),
            review_decision: None,
        }
    }

    #[test]
    fn an_unchanged_list_carries_no_updates() {
        let list = vec![watch_pr(1, Some("aaa"), "2026-12-22T23:00:00Z")];
        assert_eq!(diff_pull_requests(&list, &list), Vec::new());
    }

    #[test]
    fn a_moved_head_answers_new_commits() {
        let previous = vec![watch_pr(1, Some("aaa"), "2026-12-22T23:00:00Z")];
        // The head moved — commits were pushed. The activity stamp
        // moved with it; the head is the fuller news, so it stands
        // alone.
        let fresh = vec![watch_pr(1, Some("bbb"), "2026-12-22T23:30:00Z")];
        assert_eq!(
            diff_pull_requests(&previous, &fresh),
            vec![PullRequestUpdate::HeadMoved { number: 1 }]
        );
        // A head that appeared where none stood counts as moved too.
        let fresh = vec![watch_pr(1, None, "2026-12-22T23:00:00Z")];
        assert_eq!(
            diff_pull_requests(&previous, &fresh),
            vec![PullRequestUpdate::HeadMoved { number: 1 }]
        );
    }

    #[test]
    fn a_moved_stamp_without_a_moved_head_answers_updated() {
        let previous = vec![watch_pr(1, Some("aaa"), "2026-12-22T23:00:00Z")];
        // The head stands; the stamp moved — activity the head does
        // not tell of: a new comment, a review, a label change.
        let fresh = vec![watch_pr(1, Some("aaa"), "2026-12-22T23:30:00Z")];
        assert_eq!(
            diff_pull_requests(&previous, &fresh),
            vec![PullRequestUpdate::Updated { number: 1 }]
        );
        // Two PRs without heads: the stamp still decides.
        let previous = vec![watch_pr(2, None, "old")];
        let fresh = vec![watch_pr(2, None, "new")];
        assert_eq!(
            diff_pull_requests(&previous, &fresh),
            vec![PullRequestUpdate::Updated { number: 2 }]
        );
    }

    #[test]
    fn the_lists_difference_answers_opened_and_no_longer_open() {
        let previous = vec![
            watch_pr(1, Some("aaa"), "stamp-1"),
            watch_pr(2, Some("bbb"), "stamp-2"),
        ];
        // PR 1 stands unchanged; PR 2 left the open list (merged or
        // closed); PR 3 appeared (opened).
        let fresh = vec![
            watch_pr(3, Some("ccc"), "stamp-3"),
            watch_pr(1, Some("aaa"), "stamp-1"),
        ];
        assert_eq!(
            diff_pull_requests(&previous, &fresh),
            vec![
                PullRequestUpdate::Opened { number: 3 },
                PullRequestUpdate::NoLongerOpen { number: 2 },
            ]
        );
    }

    #[test]
    fn the_diff_judges_every_pr_and_orders_fresh_first() {
        let previous = vec![
            watch_pr(1, Some("aaa"), "stamp-1"),
            watch_pr(2, Some("bbb"), "stamp-2"),
            watch_pr(3, Some("ccc"), "stamp-3"),
        ];
        // PR 1 moved its head; PR 2's stamp moved; PR 3 left; PR 4 is
        // new. The fresh list's order (4, 2, 1) leads; the dropped
        // PR 3 follows in the previous list's order.
        let fresh = vec![
            watch_pr(4, Some("ddd"), "stamp-4"),
            watch_pr(2, Some("bbb"), "stamp-2b"),
            watch_pr(1, Some("aaa-new"), "stamp-1b"),
        ];
        assert_eq!(
            diff_pull_requests(&previous, &fresh),
            vec![
                PullRequestUpdate::Opened { number: 4 },
                PullRequestUpdate::Updated { number: 2 },
                PullRequestUpdate::HeadMoved { number: 1 },
                PullRequestUpdate::NoLongerOpen { number: 3 },
            ]
        );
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

    /// The status failure's two faces: a rejected bearer token says so
    /// in as many words — the stored sign-in is dead — and any other
    /// status names itself and the complaint's first line.
    #[test]
    fn the_status_errors_name_the_complaint() {
        let rejected = github_status_error(reqwest::StatusCode::UNAUTHORIZED, "Bad credentials");
        assert_eq!(
            rejected.to_string(),
            "GitHub error: the GitHub API rejected the stored sign-in (401) — sign in again from Settings → GitHub",
            "the dead sign-in says so in as many words"
        );
        let forbidden = github_status_error(
            reqwest::StatusCode::FORBIDDEN,
            "API rate limit exceeded\nsecond line",
        );
        assert_eq!(
            forbidden.to_string(),
            "GitHub error: the GitHub API returned 403 Forbidden: API rate limit exceeded",
            "the status names itself and the complaint's first line"
        );
    }

    #[test]
    fn the_review_event_spells_as_the_api_wants_it() {
        assert_eq!(ReviewEvent::Approve.as_str(), "APPROVE");
        assert_eq!(ReviewEvent::RequestChanges.as_str(), "REQUEST_CHANGES");
        assert_eq!(ReviewEvent::Comment.as_str(), "COMMENT");
    }

    #[test]
    fn the_review_payload_carries_the_commit_event_body_and_comments() {
        let comments = [
            ReviewComment {
                path: "src/main.rs".to_owned(),
                side: ReviewCommentSide::Modified,
                line: 42,
                body: "check this".to_owned(),
            },
            ReviewComment {
                path: "src/lib.rs".to_owned(),
                side: ReviewCommentSide::Original,
                line: 7,
                body: "use the shared client".to_owned(),
            },
        ];
        let payload = review_payload(
            "abc123",
            ReviewEvent::RequestChanges,
            Some("looks good"),
            &comments,
        );
        assert_eq!(payload["commit_id"], "abc123");
        assert_eq!(payload["event"], "REQUEST_CHANGES");
        assert_eq!(payload["body"], "looks good");
        let comments = payload["comments"].as_array().expect("the comments");
        assert_eq!(comments.len(), 2);
        // The modified side rides as RIGHT, the original as LEFT — the
        // API's own spelling.
        assert_eq!(comments[0]["side"], "RIGHT");
        assert_eq!(comments[0]["path"], "src/main.rs");
        assert_eq!(comments[0]["line"], 42);
        assert_eq!(comments[0]["body"], "check this");
        assert_eq!(comments[1]["side"], "LEFT");
        // No body stands as the empty string — the API's own shape.
        let bare = review_payload("abc123", ReviewEvent::Approve, None, &[]);
        assert_eq!(bare["event"], "APPROVE");
        assert_eq!(bare["body"], "");
        assert_eq!(bare["comments"].as_array().expect("comments").len(), 0);
    }

    #[test]
    fn a_review_comment_payload_anchors_at_its_line() {
        let comment = ReviewComment {
            path: "f.txt".to_owned(),
            side: ReviewCommentSide::Modified,
            line: 10,
            body: "look here".to_owned(),
        };
        let payload = comment_payload(&comment);
        assert_eq!(payload["path"], "f.txt");
        assert_eq!(payload["side"], "RIGHT");
        assert_eq!(payload["line"], 10);
        assert_eq!(payload["body"], "look here");
    }

    #[test]
    fn the_listed_comment_carries_the_deletion_match_fields() {
        // The shape the pull request's comment list carries: the ID,
        // the file, the text, and the anchor — the modified side's
        // spelling here.
        let listed: ListedReviewComment = serde_json::from_str(
            r#"{ "id": 42, "path": "f.txt", "body": "look here", "line": 10, "side": "RIGHT" }"#,
        )
        .expect("the comment parses");
        assert_eq!(listed.id, 42);
        assert_eq!(listed.path, "f.txt");
        assert_eq!(listed.body, "look here");
        assert_eq!(listed.line, Some(10));
        // The original side's anchor and a comment missing the optional
        // fields stand with the defaults in them, never rejected.
        let original: ListedReviewComment = serde_json::from_str(
            r#"{ "id": 7, "path": "g.txt", "body": "there", "original_line": 3 }"#,
        )
        .expect("the comment parses");
        assert_eq!(original.line, None);
        assert_eq!(original.original_line, Some(3));
        let bare: ListedReviewComment = serde_json::from_str(r#"{ "id": 1 }"#).expect("parses");
        assert_eq!((bare.path.as_str(), bare.body.as_str()), ("", ""));
    }

    #[test]
    fn the_deletion_match_reads_file_text_and_anchor() {
        let listed = ListedReviewComment {
            id: 42,
            path: "f.txt".to_owned(),
            body: "look here".to_owned(),
            line: Some(10),
            original_line: None,
        };
        // The same file, text, and anchor — either side's spelling of
        // the line carries the match.
        assert!(listed_comment_matches(&listed, "f.txt", 10, "look here"));
        let original = ListedReviewComment {
            id: 43,
            path: "f.txt".to_owned(),
            body: "look here".to_owned(),
            line: None,
            original_line: Some(10),
        };
        assert!(listed_comment_matches(&original, "f.txt", 10, "look here"));
        // A different file, text, or anchor does not.
        assert!(!listed_comment_matches(&listed, "g.txt", 10, "look here"));
        assert!(!listed_comment_matches(&listed, "f.txt", 10, "look there"));
        assert!(!listed_comment_matches(&listed, "f.txt", 11, "look here"));
        // An anchor neither side carries matches nothing.
        let unanchored = ListedReviewComment {
            id: 44,
            path: "f.txt".to_owned(),
            body: "look here".to_owned(),
            line: None,
            original_line: None,
        };
        assert!(!listed_comment_matches(
            &unanchored,
            "f.txt",
            10,
            "look here"
        ));
    }

    #[test]
    fn the_user_answer_carries_the_login_and_the_avatar() {
        let user: ApiUser = serde_json::from_str(
            r#"{ "login": "octocat", "avatar_url": "https://avatars.githubusercontent.com/u/583231?v=4" }"#,
        )
        .expect("the user parses");
        assert_eq!(user.login, "octocat");
        assert_eq!(
            user.avatar_url.as_deref(),
            Some("https://avatars.githubusercontent.com/u/583231?v=4")
        );
        // An account without an avatar reports none — and a blank one
        // stands as none all the same.
        let bare: ApiUser = serde_json::from_str(r#"{ "login": "ghost" }"#).expect("parses");
        assert_eq!(bare.avatar_url, None);
    }

    #[test]
    fn the_head_side_carries_the_commit_a_review_anchors_at() {
        let pull: ApiPullRequest = serde_json::from_str(
            r#"{ "number": 12, "head": { "ref": "feature", "sha": "abc123", "repo": { "full_name": "owner/repo" } } }"#,
        )
        .expect("the pull parses");
        assert_eq!(
            pull.head.and_then(|head| head.sha).as_deref(),
            Some("abc123")
        );
        // A side without a commit reports none.
        let pull: ApiPullRequest =
            serde_json::from_str(r#"{ "number": 1, "head": { "ref": "x" } }"#).expect("parses");
        assert_eq!(pull.head.and_then(|head| head.sha), None);
    }

    #[test]
    fn the_device_codes_parse_with_their_timings() {
        // The shape GitHub's documentation carries.
        let codes = parse_device_codes(
            r#"{
                "device_code": "3584d83530557fdd1f46af8289938c8ef79f9dc5",
                "user_code": "WDJB-MJHT",
                "verification_uri": "https://github.com/login/device",
                "expires_in": 900,
                "interval": 5
            }"#,
        )
        .expect("the codes parse");
        assert_eq!(
            codes.device_code,
            "3584d83530557fdd1f46af8289938c8ef79f9dc5"
        );
        assert_eq!(codes.user_code, "WDJB-MJHT");
        assert_eq!(codes.verification_uri, "https://github.com/login/device");
        assert_eq!(codes.interval, Duration::from_secs(5));
        assert_eq!(codes.expires_in, Duration::from_mins(15));
    }

    #[test]
    fn missing_device_code_timings_stand_at_githubs_defaults() {
        let codes = parse_device_codes(
            r#"{
                "device_code": "dc",
                "user_code": "ABCD-EFGH",
                "verification_uri": "https://github.com/login/device"
            }"#,
        )
        .expect("the codes parse");
        assert_eq!(codes.interval, Duration::from_secs(5));
        assert_eq!(codes.expires_in, Duration::from_mins(15));
        // A malformed answer names itself.
        assert!(parse_device_codes("not json at all").is_err());
    }

    #[test]
    fn an_authorized_answer_carries_the_token() {
        match classify_token_answer(
            r#"{"access_token": "gho_16C7e42F292c6912E7710c838347Ae178B4a", "token_type": "bearer", "scope": "repo"}"#,
        ) {
            TokenAnswer::Authorized(token) => {
                assert_eq!(
                    token.access_token.expose_secret(),
                    "gho_16C7e42F292c6912E7710c838347Ae178B4a"
                );
                assert!(token.refresh_token.is_none());
                assert_eq!(token.expires_in, None);
            }
            _ => panic!("the answer authorizes"),
        }
    }

    #[test]
    fn an_expiring_answer_carries_its_companion_and_lifetime() {
        match classify_token_answer(
            r#"{
                "access_token": "gho_short",
                "refresh_token": "ghr_long",
                "expires_in": 28800
            }"#,
        ) {
            TokenAnswer::Authorized(token) => {
                assert_eq!(token.access_token.expose_secret(), "gho_short");
                assert_eq!(
                    token
                        .refresh_token
                        .as_ref()
                        .map(SecretString::expose_secret),
                    Some("ghr_long")
                );
                assert_eq!(token.expires_in, Some(28800));
            }
            _ => panic!("the answer authorizes"),
        }
    }

    #[test]
    fn a_pending_answer_keeps_the_poll_going() {
        assert!(matches!(
            classify_token_answer(r#"{"error": "authorization_pending"}"#),
            TokenAnswer::Pending
        ));
    }

    #[test]
    fn a_slow_down_answer_stretches_the_interval() {
        // GitHub's answer carries the new minimum pace…
        match classify_token_answer(r#"{"error": "slow_down", "interval": 10}"#) {
            TokenAnswer::SlowDown(Some(interval)) => {
                assert_eq!(interval, Duration::from_secs(10));
            }
            _ => panic!("the answer slows the poll down"),
        }
        // …and without one the caller adds five seconds itself.
        assert!(matches!(
            classify_token_answer(r#"{"error": "slow_down"}"#),
            TokenAnswer::SlowDown(None)
        ));
    }

    #[test]
    fn the_fatal_answers_name_themselves() {
        match classify_token_answer(r#"{"error": "access_denied"}"#) {
            TokenAnswer::Failed(message) => assert!(message.contains("denied"), "{message}"),
            _ => panic!("the denial fails the flow"),
        }
        match classify_token_answer(r#"{"error": "expired_token"}"#) {
            TokenAnswer::Failed(message) => assert!(message.contains("expired"), "{message}"),
            _ => panic!("the expiry fails the flow"),
        }
        // An error rediff does not know names itself verbatim.
        match classify_token_answer(r#"{"error": "device_flow_disabled"}"#) {
            TokenAnswer::Failed(message) => {
                assert!(message.contains("device_flow_disabled"), "{message}");
            }
            _ => panic!("the unknown error fails the flow"),
        }
        // A JSON answer with neither a token nor an error says so.
        assert!(matches!(
            classify_token_answer(r#"{"token_type": "bearer"}"#),
            TokenAnswer::Failed(_)
        ));
        // Garbage is a failure carrying its own excerpt.
        match classify_token_answer("<html>gateway</html>") {
            TokenAnswer::Failed(message) => assert!(message.contains("gateway"), "{message}"),
            _ => panic!("the garbage fails the flow"),
        }
    }

    /// The check-run list's JSON reads into the rows the sidebar
    /// carries: an Actions check (the app's slug and the suite's ID
    /// ride it), a third-party check carrying nulls for every optional
    /// field, a bare run with none of them, and runs spelled in ways
    /// GitHub has not yet — the raw strings stand as they are and
    /// nothing is rejected whole. An empty list stands empty.
    #[test]
    fn the_check_runs_json_reads_into_its_fields() {
        let page: ApiCheckRuns = serde_json::from_str(
            r#"{
                "check_runs": [
                    {
                        "id": 1,
                        "name": "build",
                        "status": "completed",
                        "conclusion": "success",
                        "html_url": "https://github.com/o/r/actions/runs/1/job/2",
                        "app": { "slug": "github-actions" },
                        "check_suite": { "id": 42 },
                        "started_at": "2026-12-24T10:00:00Z",
                        "completed_at": "2026-12-24T10:04:32Z"
                    },
                    {
                        "id": 2,
                        "name": "codecov/patch",
                        "status": "in_progress",
                        "html_url": null,
                        "app": null,
                        "check_suite": null,
                        "started_at": null,
                        "completed_at": null
                    },
                    { "id": 3, "name": "bare" },
                    {
                        "id": 4,
                        "name": "spelled-new",
                        "status": "brand_new_status",
                        "conclusion": "brand_new_conclusion"
                    }
                ]
            }"#,
        )
        .expect("the list parses");
        let runs: Vec<CheckRun> = page.check_runs.iter().map(to_check_run).collect();
        assert_eq!(runs.len(), 4);
        // The Actions check: everything rides, trimmed as it stands.
        assert_eq!(runs[0].name, "build");
        assert_eq!(runs[0].status, "completed");
        assert_eq!(runs[0].conclusion.as_deref(), Some("success"));
        assert_eq!(
            runs[0].html_url.as_deref(),
            Some("https://github.com/o/r/actions/runs/1/job/2")
        );
        assert_eq!(runs[0].app_slug.as_deref(), Some("github-actions"));
        assert_eq!(runs[0].check_suite_id, Some(42));
        assert_eq!(runs[0].started_at.as_deref(), Some("2026-12-24T10:00:00Z"));
        assert_eq!(
            runs[0].completed_at.as_deref(),
            Some("2026-12-24T10:04:32Z")
        );
        // The third-party check: the nulls stand absent.
        assert_eq!(runs[1].status, "in_progress");
        assert_eq!(runs[1].html_url, None);
        assert_eq!(runs[1].app_slug, None);
        assert_eq!(runs[1].check_suite_id, None);
        assert_eq!(runs[1].conclusion, None);
        assert_eq!(runs[1].started_at, None);
        // The bare run: every optional field defaults, never rejected.
        assert_eq!(runs[2].status, "");
        assert_eq!(runs[2].conclusion, None);
        assert_eq!(runs[2].app_slug, None);
        assert_eq!(runs[2].check_suite_id, None);
        // The unspelled run: the raw strings stand as the API sent
        // them — the UI folds them into its display states.
        assert_eq!(runs[3].status, "brand_new_status");
        assert_eq!(runs[3].conclusion.as_deref(), Some("brand_new_conclusion"));

        // An empty list stands empty — and a page carrying no field at
        // all stands empty too.
        let empty: ApiCheckRuns =
            serde_json::from_str(r#"{"check_runs": []}"#).expect("the empty list parses");
        assert!(empty.check_runs.is_empty());
        let bare: ApiCheckRuns = serde_json::from_str("{}").expect("the bare page parses");
        assert!(bare.check_runs.is_empty());
    }

    /// The log chain's JSON shapes read: the run list behind a check
    /// suite (the latest run first, its ID and the workflow's name),
    /// the run's jobs over their raw statuses, and the empty list the
    /// chain's "no run carries this suite" case stands on. The
    /// chain's own assembly — the job lookups, the log fetches — rides
    /// the fetch; these pin the shapes it reads.
    #[test]
    fn the_workflow_chain_json_reads_into_its_fields() {
        let runs: ApiWorkflowRuns = serde_json::from_str(
            r#"{
                "workflow_runs": [
                    { "id": 7, "name": "CI" },
                    { "id": 6, "name": null }
                ]
            }"#,
        )
        .expect("the run list parses");
        assert_eq!(runs.workflow_runs.len(), 2);
        assert_eq!(runs.workflow_runs[0].id, 7);
        assert_eq!(runs.workflow_runs[0].name, "CI");
        assert_eq!(runs.workflow_runs[1].name, "", "a null name stands empty");

        let jobs: ApiWorkflowJobs = serde_json::from_str(
            r#"{
                "jobs": [
                    {
                        "id": 11,
                        "name": "build",
                        "status": "completed",
                        "conclusion": "success",
                        "started_at": "2026-12-24T10:00:00Z",
                        "completed_at": "2026-12-24T10:04:32Z",
                        "steps": [
                            {
                                "name": "Set up job",
                                "status": "completed",
                                "conclusion": "success",
                                "number": 1,
                                "started_at": "2026-12-24T10:00:00Z",
                                "completed_at": "2026-12-24T10:00:02Z"
                            },
                            { "name": "Run tests", "status": "completed", "conclusion": null }
                        ]
                    },
                    { "id": 12, "name": "test", "status": "in_progress", "conclusion": null },
                    { "id": 13 }
                ]
            }"#,
        )
        .expect("the job list parses");
        assert_eq!(jobs.jobs.len(), 3);
        assert_eq!(jobs.jobs[0].id, 11);
        assert_eq!(jobs.jobs[0].status, "completed");
        assert_eq!(jobs.jobs[0].conclusion.as_deref(), Some("success"));
        assert_eq!(
            jobs.jobs[0].started_at.as_deref(),
            Some("2026-12-24T10:00:00Z")
        );
        assert_eq!(
            jobs.jobs[0].completed_at.as_deref(),
            Some("2026-12-24T10:04:32Z")
        );
        assert_eq!(
            jobs.jobs[0].steps.len(),
            2,
            "the job's steps ride it — the shape's own extras standing aside"
        );
        assert_eq!(jobs.jobs[0].steps[0].name, "Set up job");
        assert_eq!(jobs.jobs[0].steps[0].conclusion.as_deref(), Some("success"));
        assert_eq!(jobs.jobs[1].conclusion, None);
        assert_eq!(jobs.jobs[1].started_at, None);
        assert!(jobs.jobs[1].steps.is_empty());
        assert_eq!(jobs.jobs[2].status, "", "a bare job stands empty");
        assert!(
            jobs.jobs[2].steps.is_empty(),
            "a job standing no steps reads as none"
        );

        // The empty list: the chain's no-run case stands on it.
        let none: ApiWorkflowRuns =
            serde_json::from_str(r#"{"workflow_runs": []}"#).expect("the empty list parses");
        assert!(none.workflow_runs.is_empty());
    }

    /// The approval read's JSON shape: the head's workflow runs stand
    /// the ones awaiting approval — the `action_required` conclusion
    /// over a completed status (the live API's shape for the fork gate:
    /// created, never started, zero jobs, its page reading "awaiting
    /// approval from a maintainer") and the `waiting` status GitHub
    /// Actions reserves for it — and stand the rest aside, whatever
    /// their state. A standing run's name stands the workflow's own,
    /// the run's title behind it, and a bare fallback behind that.
    #[test]
    fn the_awaiting_approval_read_keeps_only_gated_runs() {
        let runs: ApiWorkflowRuns = serde_json::from_str(
            r#"{
                "workflow_runs": [
                    {
                        "id": 8,
                        "name": "Testing taskiq",
                        "status": "completed",
                        "conclusion": "action_required"
                    },
                    {
                        "id": 7,
                        "name": "CI",
                        "status": "waiting",
                        "html_url": "https://github.com/o/r/actions/runs/7"
                    },
                    { "id": 6, "name": "CI", "status": "in_progress" },
                    {
                        "id": 5,
                        "name": null,
                        "display_title": "Merge pull request #12",
                        "status": "waiting"
                    },
                    { "id": 4, "status": "completed", "conclusion": "success" },
                    { "id": 3, "status": "completed", "conclusion": "ACTION_REQUIRED" }
                ]
            }"#,
        )
        .expect("the run list parses");
        let pending = awaiting_approval(&runs.workflow_runs);
        assert_eq!(
            pending.len(),
            4,
            "the gated runs stand — both shapes of the gate"
        );
        // The live API's shape first: the completed run wearing the
        // action-required conclusion.
        assert_eq!(pending[0].id, 8);
        assert_eq!(
            pending[0].name, "Testing taskiq",
            "the workflow's own name stands"
        );
        assert_eq!(pending[1].id, 7);
        assert_eq!(
            pending[1].html_url.as_deref(),
            Some("https://github.com/o/r/actions/runs/7")
        );
        assert_eq!(
            pending[2].id, 5,
            "a nameless waiting run stands behind the titled ones"
        );
        assert_eq!(
            pending[2].name, "Merge pull request #12",
            "the run's title stands the nameless run"
        );
        assert_eq!(
            pending[3].id, 3,
            "the spellings stand case-folded — the gate named either way"
        );
        // A gated run standing no name and no title falls to the bare
        // fallback.
        let bare: ApiWorkflowRuns =
            serde_json::from_str(r#"{"workflow_runs": [{ "id": 3, "status": "waiting" }]}"#)
                .expect("the bare run parses");
        assert_eq!(
            awaiting_approval(&bare.workflow_runs)[0].name,
            "Workflow run",
            "a run standing no name stands the bare fallback"
        );
    }

    /// The answer cache stands, replaces, and forgets: a stored
    /// answer reads back by its URL, a second store over one URL
    /// replaces the first, and URLs stand apart — the poll's reads
    /// key on the request URL alone.
    #[test]
    fn the_answer_cache_stands_replaces_and_forgets() {
        let url = "https://cache.test/repos/o/r/pulls?state=open";
        let other = "https://cache.test/repos/o/r/pulls/123";
        // Nothing stands before the first answer.
        assert!(cached_etag(url).is_none());
        assert!(cached_body(url).is_none());
        // The fresh answer stands: its ETag and body read back.
        store_answer(url, "\"etag-one\"", r#"[{"number": 123}]"#);
        assert_eq!(cached_etag(url).as_deref(), Some("\"etag-one\""));
        assert_eq!(cached_body(url).as_deref(), Some(r#"[{"number": 123}]"#));
        // A second answer over the same URL replaces the first — the
        // resource moved, and the new ETag stands the next ask.
        store_answer(url, "\"etag-two\"", r#"[{"number": 123}, {"number": 124}]"#);
        assert_eq!(cached_etag(url).as_deref(), Some("\"etag-two\""));
        assert_eq!(
            cached_body(url).as_deref(),
            Some(r#"[{"number": 123}, {"number": 124}]"#)
        );
        // URLs stand apart: the pull-request page's answer leaves the
        // list's alone.
        store_answer(other, "\"page-etag\"", r#"{"number": 123}"#);
        assert_eq!(cached_etag(url).as_deref(), Some("\"etag-two\""));
        assert_eq!(cached_etag(other).as_deref(), Some("\"page-etag\""));
        // The forget clears the URL's answer — an answer carrying no
        // ETag stands nothing to condition on.
        forget_answer(url);
        assert!(cached_etag(url).is_none());
        assert!(cached_body(url).is_none());
        assert_eq!(cached_etag(other).as_deref(), Some("\"page-etag\""));
        forget_answer(other);
    }

    /// One answer for the cache tests: the stamps the test stands
    /// itself — the tick and the unix seconds its own spelling.
    fn cache_answer(etag: &str, last_used: u64, stored_at: u64) -> CachedAnswer {
        CachedAnswer {
            etag: etag.to_owned(),
            body: "body".to_owned(),
            last_used,
            stored_at,
        }
    }

    /// The cache stands full at its cap and evicts the
    /// least-recently-used answer past it — one entry at a time, so
    /// the hot URLs' `ETag`s stand under poll load instead of the whole
    /// cache clearing. A store over a standing URL replaces it without
    /// evicting. Pinned on a cache of its own so the test never rides
    /// the process's.
    #[test]
    fn the_answer_cache_evicts_the_least_recently_used_past_its_cap() {
        let mut cache = HashMap::new();
        for ix in 0..ANSWER_CACHE_MAX {
            insert_answer(
                &mut cache,
                &format!("url-{ix}"),
                cache_answer(
                    "\"etag\"",
                    u64::try_from(ix).unwrap(),
                    u64::try_from(ix).unwrap(),
                ),
            );
        }
        assert_eq!(cache.len(), ANSWER_CACHE_MAX, "the cache stands full");
        // The next answer would stand over the mark: the
        // least-recently-used falls — `url-0`, the oldest stand — and
        // the rest stand.
        insert_answer(
            &mut cache,
            "url-over",
            cache_answer("\"etag\"", ANSWER_CACHE_MAX as u64, 0),
        );
        assert_eq!(
            cache.len(),
            ANSWER_CACHE_MAX,
            "the eviction made room one entry at a time"
        );
        assert!(!cache.contains_key("url-0"), "the least-recently-used fell");
        assert!(cache.contains_key("url-1"), "the rest stand");
        assert!(cache.contains_key("url-over"));
        // A store over a standing URL replaces it — no eviction, the
        // cache does not grow.
        insert_answer(
            &mut cache,
            "url-1",
            cache_answer("\"etag-two\"", ANSWER_CACHE_MAX as u64 + 1, 0),
        );
        assert_eq!(cache.len(), ANSWER_CACHE_MAX);
        assert_eq!(
            cache.get("url-1").map(|standing| standing.etag.as_str()),
            Some("\"etag-two\""),
            "the standing answer was replaced"
        );
        assert!(
            cache.contains_key("url-2"),
            "nothing fell to the replacement"
        );
    }

    /// The persisted file round-trips: the answers stand out to disk
    /// and read back with their stamps, a corrupt or old-version file
    /// stands simply nothing — the cache's rule, the file's own.
    #[test]
    fn the_persisted_answers_round_trip_and_a_bad_file_stands_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("answers.json");
        let mut answers = HashMap::new();
        answers.insert(
            "https://persist.test/a".to_owned(),
            PersistedAnswer {
                etag: "\"a\"".to_owned(),
                body: "A".to_owned(),
                stored_at: 100,
            },
        );
        answers.insert(
            "https://persist.test/b".to_owned(),
            PersistedAnswer {
                etag: "\"b\"".to_owned(),
                body: "B".to_owned(),
                stored_at: 200,
            },
        );
        let written = PersistedAnswers {
            version: PERSISTED_VERSION,
            answers: answers.clone(),
        };
        let raw = serde_json::to_string(&written).expect("the envelope serializes");
        write_persisted(&file, &raw);
        assert_eq!(load_persisted(&file), written, "the file reads back whole");

        // A corrupt file stands nothing.
        std::fs::write(&file, "{ not json").expect("writes");
        assert!(load_persisted(&file).answers.is_empty());
        // A file at a version this build does not know stands nothing.
        let old = PersistedAnswers {
            version: PERSISTED_VERSION + 1,
            answers,
        };
        let raw = serde_json::to_string(&old).expect("the envelope serializes");
        write_persisted(&file, &raw);
        assert!(load_persisted(&file).answers.is_empty());
        // A missing file stands nothing, without a complaint.
        assert!(
            load_persisted(&dir.path().join("no-such.json"))
                .answers
                .is_empty()
        );
    }

    /// The registration seeds the process's cache from the file: the
    /// stored answers stand under their URLs — the seeded URLs' `ETag`s
    /// ride the next read's conditional ask — and a store over one
    /// stands the cache's shape back out to the file. The registration
    /// is the process's own once-over: this test stands it and no
    /// other does.
    #[test]
    fn the_registration_seeds_the_cache_from_the_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("etag_answers.json");
        let mut answers = HashMap::new();
        answers.insert(
            "https://persist-seed.test/a".to_owned(),
            PersistedAnswer {
                etag: "\"seed-a\"".to_owned(),
                body: "A".to_owned(),
                stored_at: 100,
            },
        );
        answers.insert(
            "https://persist-seed.test/b".to_owned(),
            PersistedAnswer {
                etag: "\"seed-b\"".to_owned(),
                body: "B".to_owned(),
                stored_at: 200,
            },
        );
        let raw = serde_json::to_string(&PersistedAnswers {
            version: PERSISTED_VERSION,
            answers,
        })
        .expect("the envelope serializes");
        write_persisted(&file, &raw);

        set_answer_cache_file(Some(file.clone()));
        assert_eq!(
            cached_etag("https://persist-seed.test/a").as_deref(),
            Some("\"seed-a\""),
            "the seeded answer stands under its URL"
        );
        assert_eq!(
            cached_body("https://persist-seed.test/b").as_deref(),
            Some("B")
        );

        // A store stands the cache's shape back out to the file: the
        // fresh answer reads from the file the next session would. The
        // read stands a bounded retry — the process's cache is shared
        // with the suite's parallel tests, and a foreign store whose
        // snapshot predates this one could land its write behind: the
        // file is a cache, last writer wins, and the next store stands
        // the shape out again.
        store_answer("https://persist-seed.test/c", "\"seed-c\"", "C");
        let mut reloaded = load_persisted(&file);
        for _ in 0..64 {
            if reloaded.answers.contains_key("https://persist-seed.test/c") {
                break;
            }
            std::thread::yield_now();
            store_answer("https://persist-seed.test/c", "\"seed-c\"", "C");
            reloaded = load_persisted(&file);
        }
        let stood = reloaded
            .answers
            .get("https://persist-seed.test/c")
            .expect("the fresh answer stands in the file");
        assert_eq!(stood.etag, "\"seed-c\"");
        assert_eq!(stood.body, "C");

        // The process's own answers clear out: the registration
        // stands for the process, and the later tests' stores should
        // not ride these URLs.
        forget_answer("https://persist-seed.test/a");
        forget_answer("https://persist-seed.test/b");
        forget_answer("https://persist-seed.test/c");
    }

    /// An answer that will not parse names its complaint — the error
    /// map's own spelling for the JSON failure, the poll's reads
    /// riding it whole.
    #[test]
    fn the_unparsed_answer_names_its_complaint() {
        let err = parse_json::<serde_json::Value>("not json", "is not a pull-request list")
            .expect_err("the body will not parse");
        assert!(
            err.to_string()
                .contains("the GitHub API's answer is not a pull-request list"),
            "{err}"
        );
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

    /// The live API's check side: the head SHA of an open pull request,
    /// its check runs, and — behind the first completed Actions check
    /// carrying a suite — that check's own job logs (the redirect
    /// fetch the fixture tests cannot ride). Run it by hand —
    /// `cargo nextest run --run-ignored` — with `REDIFF_GITHUB_TOKEN`
    /// set; it stays out of every ordinary suite run.
    #[test]
    #[ignore = "needs network and a GitHub token"]
    fn the_live_api_reads_check_runs_and_logs() {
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
        let Some(pr) = pulls.first() else {
            panic!("taskiq carries no open pull requests to read checks of");
        };
        let sha = runtime
            .block_on(client.pull_request_head_sha(&repo, pr.number))
            .expect("the head SHA");
        let runs = runtime
            .block_on(client.fetch_check_runs(&repo, &sha))
            .expect("the check runs");
        println!("#{} @ {sha} — {} check runs", pr.number, runs.len());
        for run in &runs {
            println!(
                "  {} — {} {:?} (suite {:?})",
                run.name, run.status, run.conclusion, run.check_suite_id
            );
        }
        // Behind the first completed Actions check carrying a suite,
        // the log chain: the run behind the suite and the clicked
        // check's own job's text.
        if let Some(run) = runs.iter().find(|run| {
            run.app_slug.as_deref() == Some("github-actions")
                && run.status == "completed"
                && run.check_suite_id.is_some()
        }) {
            let logs = runtime
                .block_on(client.fetch_job_logs(&repo, run))
                .expect("the job logs");
            println!(
                "workflow {:?} — {} ({}):",
                logs.workflow_name, logs.name, logs.status
            );
            println!(
                "  {} lines of text{}",
                logs.text.as_deref().map_or(0, |text| text.lines().count()),
                logs.error
                    .as_deref()
                    .map_or_else(String::new, |error| format!(" — not available: {error}")),
            );
            // The job's steps ride it — GitHub's own sections over the
            // log's lines, each one's stamps assigning them.
            println!("  {} steps:", logs.steps.len());
            for step in &logs.steps {
                println!(
                    "    {} — {} {:?} ({} -> {})",
                    step.name,
                    step.status,
                    step.conclusion,
                    step.started_at.as_deref().unwrap_or("-"),
                    step.completed_at.as_deref().unwrap_or("-"),
                );
            }
            assert!(
                !logs.steps.is_empty(),
                "a completed job's steps ride the fetch"
            );
        } else {
            println!("no completed Actions check carrying a suite to read logs of");
        }
    }
}
