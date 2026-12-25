//! The GitHub side of the worker: every call that is GitHub's own —
//! the reads (the pull-request list, the conversation, the reviews, the
//! threads, the checks and their logs, the sign-in's face), the writes
//! (the thread's resolve, the comment's reply, edit, and delete, the
//! conversation's post, the run's approval, the request's merge and
//! close), and the publish — together with the access module they all
//! ride: the repo path to an authenticated client with a fresh token,
//! the store kept current. The pool's loop routes the jobs here — the
//! list alone rides the worker, its guard reading the session; the
//! protocol (`Job`, `Outcome`) stays in the worker's root.

use futures::channel::oneshot;
use rediff_core::{
    git,
    github::{
        self, CheckRun, GithubUser, PullRequest, PullRequestDiscussion, PullRequestReview,
        ReviewThread, WorkflowJobLog,
    },
};
use secrecy::{ExposeSecret as _, SecretString};

use crate::github_auth::{self, GithubAuth};

use super::{ChecksAnswer, Job, Outcome};

/// The GitHub reads and writes: the request's conversation, its
/// reviews, the threads, the comment box's post, the sign-in's face,
/// and the publish. Each rides the origin URL and the stored sign-in —
/// the repo path alone — and answers its reply; the pool's loop routes
/// them here.
///
/// The pull-request list is not one of them: its "no project is open"
/// guard reads the session, which lives on the worker —
/// [`dispatch_pull_list_job`] stands that job's body.
pub(super) fn dispatch_github_job(runtime: &tokio::runtime::Runtime, job: Job) {
    match job {
        Job::FetchPullRequestDiscussion {
            repo,
            number,
            reply,
        } => {
            fetch_pull_request_discussion_job(runtime, &repo, number, reply);
        }
        Job::FetchPullRequestReviews {
            repo,
            number,
            reply,
        } => {
            fetch_pull_request_reviews_job(runtime, &repo, number, reply);
        }
        Job::FetchReviewThreads {
            repo,
            number,
            reply,
        } => {
            fetch_review_threads_job(runtime, &repo, number, reply);
        }
        Job::ResolveThread {
            thread_id,
            resolved,
            reply,
        } => {
            resolve_thread_job(runtime, &thread_id, resolved, reply);
        }
        Job::ReplyReviewComment {
            repo,
            number,
            database_id,
            body,
            reply,
        } => {
            reply_review_comment_job(runtime, &repo, number, database_id, &body, reply);
        }
        Job::DeleteReviewComment {
            repo,
            database_id,
            reply,
        } => {
            delete_review_comment_job(runtime, &repo, database_id, reply);
        }
        Job::UpdateReviewComment {
            repo,
            database_id,
            body,
            reply,
        } => {
            update_review_comment_job(runtime, &repo, database_id, &body, reply);
        }
        Job::PostPullRequestComment {
            repo,
            number,
            body,
            reply,
        } => {
            post_pull_request_comment_job(runtime, &repo, number, &body, reply);
        }
        Job::DeletePullRequestComment {
            repo,
            comment_id,
            reply,
        } => {
            delete_conversation_comment_job(runtime, &repo, comment_id, reply);
        }
        Job::UpdatePullRequestComment {
            repo,
            comment_id,
            body,
            reply,
        } => {
            update_conversation_comment_job(runtime, &repo, comment_id, &body, reply);
        }
        Job::FetchUserAvatar { reply } => {
            // The face is the sign-in's own business — the store's
            // default path, the API's answer, nothing of the repo's.
            let outcome =
                runtime.block_on(fetch_user_avatar(github_auth::default_path().as_deref()));
            let _ = reply.send(Outcome::UserAvatar(outcome));
        }
        Job::SubmitPullRequestReview {
            repo,
            number,
            event,
            body,
            comments,
            reply,
        } => {
            // The publish is GitHub's own business too — the origin URL
            // and the stored sign-in carry it, the repo path alone.
            let outcome = publish_outcome(runtime, &repo, number, Some((event, body)), &comments);
            let _ = reply.send(outcome);
        }
        _ => unreachable!("only the GitHub's jobs arrive"),
    }
}

/// The request's final disposition: the merge and the close stood out
/// of the dispatcher's arms like the checks family — each posts its
/// call on the origin URL and the stored sign-in and answers its
/// reply, GitHub's refusal riding back as the outcome's complaint.
pub(super) fn dispatch_disposition_job(runtime: &tokio::runtime::Runtime, job: Job) {
    match job {
        Job::MergePullRequest {
            repo,
            number,
            reply,
        } => {
            let outcome = runtime.block_on(merge_pull_request(
                &repo,
                number,
                github_auth::default_path().as_deref(),
            ));
            let _ = reply.send(Outcome::PullRequestMerged(outcome));
        }
        Job::ClosePullRequest {
            repo,
            number,
            reply,
        } => {
            let outcome = runtime.block_on(close_pull_request(
                &repo,
                number,
                github_auth::default_path().as_deref(),
            ));
            let _ = reply.send(Outcome::PullRequestClosed(outcome));
        }
        _ => unreachable!("only the disposition's jobs arrive"),
    }
}

/// The pull-request list's job body: the one GitHub job that rides the
/// review worker — its "no project is open" guard reads the session,
/// which lives there. The worker hands the session's standing as a
/// plain fact; the fetch itself rides the repo path and the stored
/// sign-in like every other.
pub(super) fn dispatch_pull_list_job(
    runtime: &tokio::runtime::Runtime,
    project_open: bool,
    repo: &std::path::Path,
    reply: oneshot::Sender<Outcome>,
) {
    let outcome = runtime.block_on(fetch_pull_requests(
        project_open,
        repo,
        github_auth::default_path().as_deref(),
    ));
    let _ = reply.send(Outcome::PullRequests(outcome));
}

/// The checks' business: the head's check runs and the log sheet's
/// workflow logs, the runs awaiting approval, and their approval —
/// GitHub's own business as well, stood out of the dispatcher's arms
/// like the repo and peek jobs stand out of the session-bound ones.
/// Each rides the origin URL and the stored sign-in — the repo path
/// alone — and answers its reply.
pub(super) fn dispatch_check_job(runtime: &tokio::runtime::Runtime, job: Job) {
    match job {
        Job::FetchChecks {
            repo,
            number,
            reply,
        } => {
            fetch_checks_job(runtime, &repo, number, reply);
        }
        Job::FetchCheckLogs { repo, check, reply } => {
            fetch_check_logs_job(runtime, &repo, &check, reply);
        }
        Job::ApproveWorkflowRun {
            repo,
            run_id,
            reply,
        } => {
            approve_workflow_run_job(runtime, &repo, run_id, reply);
        }
        Job::RerunWorkflowRuns {
            repo,
            check_suite_ids,
            failed_only,
            reply,
        } => {
            rerun_workflow_runs_job(runtime, &repo, &check_suite_ids, failed_only, reply);
        }
        _ => unreachable!("only the checks' business arrives"),
    }
}

/// The Checks section's fetch's job body: stood out of the dispatch
/// like the others — the head SHA resolved once, then the head's
/// checks and the runs awaiting approval on it read beside it.
fn fetch_checks_job(
    runtime: &tokio::runtime::Runtime,
    repo: &std::path::Path,
    number: u64,
    reply: oneshot::Sender<Outcome>,
) {
    let outcome = runtime.block_on(fetch_checks(
        repo,
        number,
        github_auth::default_path().as_deref(),
    ));
    let _ = reply.send(Outcome::Checks(outcome));
}

/// The log sheet's fetch's job body: stood out of the dispatch like
/// the others — the job behind the clicked check and its log text.
fn fetch_check_logs_job(
    runtime: &tokio::runtime::Runtime,
    repo: &std::path::Path,
    check: &CheckRun,
    reply: oneshot::Sender<Outcome>,
) {
    let outcome = runtime.block_on(fetch_check_logs(
        repo,
        check,
        github_auth::default_path().as_deref(),
    ));
    let _ = reply.send(Outcome::CheckLogs(outcome));
}

/// The approval's job body: stood out of the dispatch like the others —
/// the run's approval posted, the run's ID riding back as the answer's
/// key.
fn approve_workflow_run_job(
    runtime: &tokio::runtime::Runtime,
    repo: &std::path::Path,
    run_id: u64,
    reply: oneshot::Sender<Outcome>,
) {
    let outcome = runtime.block_on(approve_workflow_run(
        repo,
        run_id,
        github_auth::default_path().as_deref(),
    ));
    let _ = reply.send(Outcome::WorkflowRunApproved(outcome.map(|()| run_id)));
}

/// The re-run's job body: stood out of the dispatch like the others —
/// the runs behind the failed or cancelled checks' suites resolved,
/// each one's re-run posted, the ask riding the mode.
fn rerun_workflow_runs_job(
    runtime: &tokio::runtime::Runtime,
    repo: &std::path::Path,
    check_suite_ids: &[u64],
    failed_only: bool,
    reply: oneshot::Sender<Outcome>,
) {
    let outcome = runtime.block_on(rerun_workflow_runs(
        repo,
        check_suite_ids,
        failed_only,
        github_auth::default_path().as_deref(),
    ));
    let _ = reply.send(Outcome::WorkflowRerun(outcome));
}

/// The request's own page: its description, the two ends it stands
/// between, and the conversation comments — the overview sheet's
/// fetch.
fn fetch_pull_request_discussion_job(
    runtime: &tokio::runtime::Runtime,
    repo: &std::path::Path,
    number: u64,
    reply: oneshot::Sender<Outcome>,
) {
    let outcome = runtime.block_on(fetch_pull_request_discussion(
        repo,
        number,
        github_auth::default_path().as_deref(),
    ));
    let _ = reply.send(Outcome::PullRequestDiscussion(outcome));
}

/// The request's review list: the submitted reviews of `repo`'s pull
/// request `number` — the sidebar's list's fetch.
fn fetch_pull_request_reviews_job(
    runtime: &tokio::runtime::Runtime,
    repo: &std::path::Path,
    number: u64,
    reply: oneshot::Sender<Outcome>,
) {
    let outcome = runtime.block_on(fetch_pull_request_reviews(
        repo,
        number,
        github_auth::default_path().as_deref(),
    ));
    let _ = reply.send(Outcome::PullRequestReviews(outcome));
}

/// The request's threads: GitHub's own grouping of the feedback — the
/// diff's inline cards' fetch — of `repo`'s pull request `number`.
fn fetch_review_threads_job(
    runtime: &tokio::runtime::Runtime,
    repo: &std::path::Path,
    number: u64,
    reply: oneshot::Sender<Outcome>,
) {
    let outcome = runtime.block_on(fetch_review_threads(
        repo,
        number,
        github_auth::default_path().as_deref(),
    ));
    let _ = reply.send(Outcome::ReviewThreads(outcome));
}

/// The thread's resolve: the mutation keys on the thread's global node
/// ID — no repository-scoped URL: the client rides the stored sign-in
/// alone.
fn resolve_thread_job(
    runtime: &tokio::runtime::Runtime,
    thread_id: &str,
    resolved: bool,
    reply: oneshot::Sender<Outcome>,
) {
    let outcome = runtime.block_on(resolve_thread(
        github_auth::default_path().as_deref(),
        thread_id,
        resolved,
    ));
    let _ = reply.send(Outcome::ThreadResolved(outcome));
}

/// The comment's reply: the text rides to GitHub under the review
/// comment `comment_id` carries, on `repo`'s pull request `number`.
fn reply_review_comment_job(
    runtime: &tokio::runtime::Runtime,
    repo: &std::path::Path,
    number: u64,
    comment_id: u64,
    body: &str,
    reply: oneshot::Sender<Outcome>,
) {
    let outcome = runtime.block_on(reply_review_comment(
        repo,
        number,
        comment_id,
        body,
        github_auth::default_path().as_deref(),
    ));
    let _ = reply.send(Outcome::CommentReplied(outcome));
}

/// The review comment's withdrawal: the reviewer's own review comment
/// deleted from `repo`'s pull request — the thread card's row's
/// withdrawal.
fn delete_review_comment_job(
    runtime: &tokio::runtime::Runtime,
    repo: &std::path::Path,
    comment_id: u64,
    reply: oneshot::Sender<Outcome>,
) {
    let outcome = runtime.block_on(delete_review_comment(
        repo,
        comment_id,
        github_auth::default_path().as_deref(),
    ));
    let _ = reply.send(Outcome::CommentDeleted(outcome));
}

/// The review comment's edit: the reviewer's own review comment's new
/// body rewritten on `repo`'s pull request — the thread card's row's
/// edit.
fn update_review_comment_job(
    runtime: &tokio::runtime::Runtime,
    repo: &std::path::Path,
    comment_id: u64,
    body: &str,
    reply: oneshot::Sender<Outcome>,
) {
    let outcome = runtime.block_on(update_review_comment(
        repo,
        comment_id,
        body,
        github_auth::default_path().as_deref(),
    ));
    let _ = reply.send(Outcome::CommentUpdated(outcome));
}

/// The conversation comment's post: the text rides to GitHub on the
/// request itself — `repo`'s pull request `number`, the overview
/// sheet's comment box's post.
fn post_pull_request_comment_job(
    runtime: &tokio::runtime::Runtime,
    repo: &std::path::Path,
    number: u64,
    body: &str,
    reply: oneshot::Sender<Outcome>,
) {
    let outcome = runtime.block_on(post_pull_request_comment(
        repo,
        number,
        body,
        github_auth::default_path().as_deref(),
    ));
    let _ = reply.send(Outcome::CommentPosted(outcome));
}

/// The conversation comment's withdrawal: the comment leaves GitHub —
/// `repo`'s pull request, the overview sheet's row's withdrawal.
fn delete_conversation_comment_job(
    runtime: &tokio::runtime::Runtime,
    repo: &std::path::Path,
    comment_id: u64,
    reply: oneshot::Sender<Outcome>,
) {
    let outcome = runtime.block_on(delete_conversation_comment(
        repo,
        comment_id,
        github_auth::default_path().as_deref(),
    ));
    let _ = reply.send(Outcome::CommentDeleted(outcome));
}

/// The conversation comment's edit: the new body rides to GitHub on
/// the request itself — `repo`'s pull request, the overview sheet's
/// row's edit.
fn update_conversation_comment_job(
    runtime: &tokio::runtime::Runtime,
    repo: &std::path::Path,
    comment_id: u64,
    body: &str,
    reply: oneshot::Sender<Outcome>,
) {
    let outcome = runtime.block_on(update_conversation_comment(
        repo,
        comment_id,
        body,
        github_auth::default_path().as_deref(),
    ));
    let _ = reply.send(Outcome::CommentUpdated(outcome));
}

/// The open pull requests of `repo`'s GitHub origin: the repository
/// from the origin URL, the sign-in from the store at `auth_file` —
/// refreshed ahead of its expiry when the store carries the companion.
/// `project_open` stands the session's fact the caller read — the job
/// rides the worker for this guard alone. `Ok(None)` when the
/// integration does not apply — an origin that is no GitHub repository,
/// or no stored sign-in to read the list with — and the picker hides
/// the section; `Err` when no project stands, the fetch itself failed,
/// or the sign-in died and a new one is owed.
async fn fetch_pull_requests(
    project_open: bool,
    repo: &std::path::Path,
    auth_file: Option<&std::path::Path>,
) -> Result<Option<Vec<PullRequest>>, String> {
    if !project_open {
        return Err("no project is open".to_owned());
    }
    // The integration applies only with a GitHub origin and a stored
    // sign-in; without either the section stays hidden — silence, not
    // an error.
    let applies = git::remote_url(repo, git::GITHUB_REMOTE)
        .is_some_and(|url| github::parse_github_remote(&url).is_some())
        && github_auth::load_at(auth_file).is_some();
    if !applies {
        return Ok(None);
    }
    let (client, github_repo) = github_context(repo, auth_file).await?;
    tracing::debug!(
        "fetching the open pull requests of {}/{}",
        github_repo.owner,
        github_repo.name
    );
    let mut pulls = client
        .list_open_pull_requests(&github_repo)
        .await
        .map_err(|err| err.to_string())?;
    // The verdicts ride best-effort: the decisions' call failing
    // leaves the rows standing, their badges simply absent — the
    // list itself is the news, the verdicts its garnish. One GraphQL
    // call answers the whole list; the join keys by the request's
    // number.
    match client.fetch_review_decisions(&github_repo).await {
        Ok(decisions) => {
            for pr in &mut pulls {
                pr.review_decision = decisions
                    .iter()
                    .find(|(number, _)| *number == pr.number)
                    .map(|(_, decision)| *decision);
            }
        }
        Err(err) => {
            tracing::warn!("the review decisions could not be fetched: {err}");
        }
    }
    Ok(Some(pulls))
}

/// The pull request's own page — its description, the two ends it
/// stands between, and the conversation comments: the origin URL and
/// the stored sign-in carry the call — the same context every GitHub
/// read rides — the repo path alone.
async fn fetch_pull_request_discussion(
    repo: &std::path::Path,
    number: u64,
    auth_file: Option<&std::path::Path>,
) -> Result<PullRequestDiscussion, String> {
    let (client, github_repo) = github_context(repo, auth_file).await?;
    client
        .fetch_pull_request_discussion(&github_repo, number)
        .await
        .map_err(|err| err.to_string())
}

/// The conversation comment posted on `repo`'s pull request `number` —
/// the overview sheet's comment box's post: the origin URL and the
/// stored sign-in carry the call — the same context every GitHub read
/// rides — the repo path alone.
async fn post_pull_request_comment(
    repo: &std::path::Path,
    number: u64,
    body: &str,
    auth_file: Option<&std::path::Path>,
) -> Result<(), String> {
    let (client, github_repo) = github_context(repo, auth_file).await?;
    client
        .post_pull_request_comment(&github_repo, number, body)
        .await
        .map_err(|err| err.to_string())
}

/// The conversation comment withdrawn from `repo`'s pull request —
/// the overview sheet's row's withdrawal: the origin URL and the
/// stored sign-in carry the call — the same context every GitHub read
/// rides — the repo path alone.
async fn delete_conversation_comment(
    repo: &std::path::Path,
    comment_id: u64,
    auth_file: Option<&std::path::Path>,
) -> Result<(), String> {
    let (client, github_repo) = github_context(repo, auth_file).await?;
    client
        .delete_conversation_comment(&github_repo, comment_id)
        .await
        .map_err(|err| err.to_string())
}

/// The conversation comment rewritten on `repo`'s pull request — the
/// overview sheet's row's edit: the origin URL and the stored sign-in
/// carry the call — the same context every GitHub read rides — the
/// repo path alone.
async fn update_conversation_comment(
    repo: &std::path::Path,
    comment_id: u64,
    body: &str,
    auth_file: Option<&std::path::Path>,
) -> Result<(), String> {
    let (client, github_repo) = github_context(repo, auth_file).await?;
    client
        .update_conversation_comment(&github_repo, comment_id, body)
        .await
        .map_err(|err| err.to_string())
}

/// The submitted reviews of `repo`'s pull request `number`: the origin
/// URL and the stored sign-in carry the call — the same context every
/// GitHub read rides — the repo path alone.
async fn fetch_pull_request_reviews(
    repo: &std::path::Path,
    number: u64,
    auth_file: Option<&std::path::Path>,
) -> Result<Vec<PullRequestReview>, String> {
    let (client, github_repo) = github_context(repo, auth_file).await?;
    client
        .fetch_pull_request_reviews(&github_repo, number)
        .await
        .map_err(|err| err.to_string())
}

/// The review threads of `repo`'s pull request `number`: GitHub's own
/// grouping of the request's feedback — resolved-able threads over
/// their comments — the origin URL and the stored sign-in carrying the
/// call, the repo path alone.
async fn fetch_review_threads(
    repo: &std::path::Path,
    number: u64,
    auth_file: Option<&std::path::Path>,
) -> Result<Vec<ReviewThread>, String> {
    let (client, github_repo) = github_context(repo, auth_file).await?;
    client
        .fetch_review_threads(&github_repo, number)
        .await
        .map_err(|err| err.to_string())
}

/// The Checks section's fetch of `repo`'s pull request `number`: the
/// head SHA resolved once — the worker's own read of the request —
/// then the checks of that commit and the runs awaiting approval on
/// it read beside it, every page of them. Each read stands or fails
/// on its own: a fetch that fell before the reads began — no context,
/// no head — stands the same complaint in both. The origin URL and
/// the stored sign-in carry the calls — the same context every GitHub
/// read rides — the repo path alone.
async fn fetch_checks(
    repo: &std::path::Path,
    number: u64,
    auth_file: Option<&std::path::Path>,
) -> ChecksAnswer {
    // The common footing: the context and the head the reads anchor
    // at. A fall here stands the complaint in both reads' places.
    let resolved = async {
        let (client, github_repo) = github_context(repo, auth_file).await?;
        let sha = client
            .pull_request_head_sha(&github_repo, number)
            .await
            .map_err(|err| err.to_string())?;
        Ok::<_, String>((client, github_repo, sha))
    }
    .await;
    let (client, github_repo, sha) = match resolved {
        Ok(resolved) => resolved,
        Err(err) => {
            return ChecksAnswer {
                checks: Err(err.clone()),
                pending: Err(err),
            };
        }
    };
    // The two reads beside the one resolved head.
    ChecksAnswer {
        checks: client
            .fetch_check_runs(&github_repo, &sha)
            .await
            .map_err(|err| err.to_string()),
        pending: client
            .fetch_workflow_runs_awaiting_approval(&github_repo, &sha)
            .await
            .map_err(|err| err.to_string()),
    }
}

/// The log sheet's fetch: the log text of the job behind the clicked
/// check — its own GitHub page stands the job's ID whole, the suite
/// chain reads behind a page that stands none. The origin URL and the
/// stored sign-in carry the call — the same context every GitHub read
/// rides — the repo path alone.
async fn fetch_check_logs(
    repo: &std::path::Path,
    check: &CheckRun,
    auth_file: Option<&std::path::Path>,
) -> Result<WorkflowJobLog, String> {
    let (client, github_repo) = github_context(repo, auth_file).await?;
    client
        .fetch_job_logs(&github_repo, check)
        .await
        .map_err(|err| err.to_string())
}

/// The run's approval: the fork and first-time-contributor gate
/// GitHub sets before a run from a public fork starts — the run's ID
/// keys the call, the sign-in stands behind the bearer token. GitHub's
/// refusal (a run that stands no approval, or a reviewer without the
/// repository's write access) answers as the error: nothing here fakes
/// the stand.
async fn approve_workflow_run(
    repo: &std::path::Path,
    run_id: u64,
    auth_file: Option<&std::path::Path>,
) -> Result<(), String> {
    let (client, github_repo) = github_context(repo, auth_file).await?;
    client
        .approve_workflow_run(&github_repo, run_id)
        .await
        .map_err(|err| err.to_string())
}

/// The re-run: the failed or cancelled checks' suites resolved to the
/// runs standing behind them — the suite chain the log fetch rides —
/// then each run's re-run posted, every job or only the failed ones as
/// asked. One run's refusal stands the whole re-run's error: the
/// reviewer asked for the pair, and a half-posted scope reads as a
/// failure, not a success.
async fn rerun_workflow_runs(
    repo: &std::path::Path,
    check_suite_ids: &[u64],
    failed_only: bool,
    auth_file: Option<&std::path::Path>,
) -> Result<(), String> {
    let (client, github_repo) = github_context(repo, auth_file).await?;
    let run_ids = client
        .workflow_runs_behind_suites(&github_repo, check_suite_ids)
        .await
        .map_err(|err| err.to_string())?;
    for run_id in run_ids {
        client
            .rerun_workflow_run(&github_repo, run_id, failed_only)
            .await
            .map_err(|err| err.to_string())?;
    }
    Ok(())
}

/// The merge: pull request `number` merges into the branch it merges
/// into — the repository's origin URL and the stored sign-in carrying
/// the call, the repo path alone. The method rides GitHub's own pick
/// for the request: the read weighing the repository's flags, the
/// base branch's rules, and the viewer's default answers what the
/// merge endpoint will take — best-effort, a read that fell standing
/// the endpoint's default in the merge's place, GitHub's refusal then
/// naming what it stands against. GitHub's refusal to merge (a
/// conflict, a protection rule, or a reviewer without the repository's
/// write access) answers as the error: nothing here fakes the merge.
async fn merge_pull_request(
    repo: &std::path::Path,
    number: u64,
    auth_file: Option<&std::path::Path>,
) -> Result<(), String> {
    let (client, github_repo) = github_context(repo, auth_file).await?;
    let method = client
        .fetch_merge_method(&github_repo, number)
        .await
        .unwrap_or_default();
    client
        .merge_pull_request(&github_repo, number, method)
        .await
        .map_err(|err| err.to_string())
}

/// The close: pull request `number` closes without merging — the same
/// context every GitHub write rides, the sign-in standing behind the
/// bearer token. GitHub's refusal answers as the error: nothing here
/// fakes the close.
async fn close_pull_request(
    repo: &std::path::Path,
    number: u64,
    auth_file: Option<&std::path::Path>,
) -> Result<(), String> {
    let (client, github_repo) = github_context(repo, auth_file).await?;
    client
        .close_pull_request(&github_repo, number)
        .await
        .map_err(|err| err.to_string())
}

/// The thread's resolved stand: the mutation keys on the thread's
/// global node ID, so no repository-scoped URL rides it — the client
/// builds from the stored sign-in alone. GitHub's refusal (a reviewer
/// without the repository's write access, most often) answers as the
/// error: nothing here fakes the stand.
async fn resolve_thread(
    auth_file: Option<&std::path::Path>,
    thread_id: &str,
    resolved: bool,
) -> Result<(), String> {
    let auth = current_auth(auth_file).await?;
    let client = github::GithubClient::try_new(auth.access_token).map_err(|err| err.to_string())?;
    client
        .set_review_thread_resolved(thread_id, resolved)
        .await
        .map_err(|err| err.to_string())
}

/// The reply's post: the text rides to GitHub as a reply under the
/// review comment `comment_id` carries — the same context every GitHub
/// read rides, the sign-in standing behind the bearer token. Answers
/// with the new comment's ID.
async fn reply_review_comment(
    repo: &std::path::Path,
    number: u64,
    comment_id: u64,
    body: &str,
    auth_file: Option<&std::path::Path>,
) -> Result<u64, String> {
    let (client, github_repo) = github_context(repo, auth_file).await?;
    client
        .reply_to_review_comment(&github_repo, number, comment_id, body)
        .await
        .map_err(|err| err.to_string())
}

/// The comment's withdrawal: the reviewer's own review comment deleted
/// from `repo`'s pull request — the same context every GitHub read
/// rides, the sign-in standing behind the bearer token.
async fn delete_review_comment(
    repo: &std::path::Path,
    comment_id: u64,
    auth_file: Option<&std::path::Path>,
) -> Result<(), String> {
    let (client, github_repo) = github_context(repo, auth_file).await?;
    client
        .delete_review_comment(&github_repo, comment_id)
        .await
        .map_err(|err| err.to_string())
}

/// The comment's edit: the reviewer's own review comment's body
/// rewritten on `repo`'s pull request — the same context every GitHub
/// read rides, the sign-in standing behind the bearer token.
async fn update_review_comment(
    repo: &std::path::Path,
    comment_id: u64,
    body: &str,
    auth_file: Option<&std::path::Path>,
) -> Result<(), String> {
    let (client, github_repo) = github_context(repo, auth_file).await?;
    client
        .update_review_comment(&github_repo, comment_id, body)
        .await
        .map_err(|err| err.to_string())
}

/// The GitHub context every publish and fetch rides: the repository
/// parsed from `repo`'s origin URL and an authenticated client built
/// from the stored sign-in at `auth_file` — [`current_auth`] keeps its
/// token current. The origin that is no GitHub repository, or the
/// sign-in that died and cannot be renewed, says so in as many words.
async fn github_context(
    repo: &std::path::Path,
    auth_file: Option<&std::path::Path>,
) -> Result<(github::GithubClient, github::GithubRepo), String> {
    // Not a GitHub origin: the integration does not apply.
    let Some(url) = git::remote_url(repo, git::GITHUB_REMOTE) else {
        return Err(format!(
            "`{}` has no `{}` remote — only a GitHub repository can publish to GitHub",
            repo.display(),
            git::GITHUB_REMOTE
        ));
    };
    let Some(github_repo) = github::parse_github_remote(&url) else {
        return Err(format!(
            "the `{}` remote of `{}` is no GitHub repository — comments can only be published to GitHub",
            git::GITHUB_REMOTE,
            repo.display()
        ));
    };
    // No stored sign-in: there is nothing to publish with.
    let auth = current_auth(auth_file).await?;
    github::GithubClient::try_new(auth.access_token)
        .map(|client| (client, github_repo))
        .map_err(|err| err.to_string())
}

/// The stored sign-in at `auth_file` with its token current: loaded,
/// refreshed ahead of its expiry when the store carries the companion,
/// and the renewed pair stood back in the store — the next call reads
/// the fresh one. A sign-in that cannot be renewed is owed again: say
/// so rather than fail silently.
async fn current_auth(auth_file: Option<&std::path::Path>) -> Result<GithubAuth, String> {
    // No stored sign-in: there is nothing to work with.
    let Some(mut auth) = github_auth::load_at(auth_file) else {
        return Err("no GitHub sign-in is stored — sign in from Settings → GitHub".to_owned());
    };
    let now = github_auth::unix_now();
    if !auth.needs_refresh(now) {
        return Ok(auth);
    }
    let Some(refresh_token) = auth.refresh_token.as_ref().map(SecretString::expose_secret) else {
        return Err(
            "the GitHub sign-in has expired — sign in again from Settings → GitHub".to_owned(),
        );
    };
    match github::refresh_access_token(github::DEFAULT_CLIENT_ID, refresh_token).await {
        Ok(fresh) => {
            auth = GithubAuth {
                access_token: fresh.access_token,
                // The rotation replaces the companion: the old one is
                // dead once the new pair stands.
                refresh_token: fresh.refresh_token,
                expires_at: fresh
                    .expires_in
                    .map(|secs| now + i64::try_from(secs).unwrap_or(i64::MAX)),
                login: auth.login.take(),
                avatar_url: auth.avatar_url.take(),
            };
            github_auth::store_at(auth_file, &auth);
            Ok(auth)
        }
        Err(err) => Err(format!(
            "the GitHub sign-in could not be refreshed — sign in again from Settings → GitHub ({err})"
        )),
    }
}

/// The signed-in account's face, via the API: the stored sign-in's
/// token — [`current_auth`] keeps it current — asks the API for the
/// account, and the avatar it reports stands back in the store, so a
/// sign-in stored before the avatar field existed asks once and never
/// again. `Err` when no sign-in stands or the API refuses —
/// best-effort by contract: a comment without a face still stands.
async fn fetch_user_avatar(auth_file: Option<&std::path::Path>) -> Result<GithubUser, String> {
    let auth = current_auth(auth_file).await?;
    let user = github::fetch_user(&auth.access_token)
        .await
        .map_err(|err| err.to_string())?;
    if auth.avatar_url.is_none() && user.avatar_url.is_some() {
        let mut refreshed = auth;
        refreshed.login = Some(user.login.clone());
        refreshed.avatar_url.clone_from(&user.avatar_url);
        github_auth::store_at(auth_file, &refreshed);
    }
    Ok(user)
}

/// The review publish's body: run [`publish_to_github`] on the worker's
/// runtime and wrap its answer as the outcome the screen reads. The
/// sign-in stands at the store's default path — the same one every
/// GitHub call reads.
pub(super) fn publish_outcome(
    runtime: &tokio::runtime::Runtime,
    repo: &std::path::Path,
    number: u64,
    review: Option<(github::ReviewEvent, Option<String>)>,
    comments: &[github::ReviewComment],
) -> Outcome {
    Outcome::Published(runtime.block_on(publish_to_github(
        repo,
        github_auth::default_path().as_deref(),
        number,
        review,
        comments,
    )))
}

/// The review `repo`'s pull request `number` publishes to GitHub: the
/// head commit the publish is anchored at, the review submitted with
/// its inline comments when one stands, or every comment posted on its
/// own. Answers with how it landed — the screen removes the comments
/// it carried from the store.
async fn publish_to_github(
    repo: &std::path::Path,
    auth_file: Option<&std::path::Path>,
    number: u64,
    review: Option<(github::ReviewEvent, Option<String>)>,
    comments: &[github::ReviewComment],
) -> Result<(), String> {
    let (client, github_repo) = github_context(repo, auth_file).await?;
    // The anchor: the pull request's head commit — the commit GitHub
    // weighs the review or the comment against.
    let commit_id = client
        .pull_request_head_sha(&github_repo, number)
        .await
        .map_err(|err| err.to_string())?;
    if let Some((event, body)) = review {
        client
            .submit_review(
                &github_repo,
                number,
                &commit_id,
                event,
                body.as_deref(),
                comments,
            )
            .await
            .map_err(|err| err.to_string())?;
        // A review's inline comments carry no captured IDs: GitHub
        // names them only on their own posts — and the publish removes
        // the landed comments from the store anyway, so there is no ID
        // to stand beside them.
        return Ok(());
    }
    // No review: every comment stands on its own — one post each, in
    // order, so a failure names the comment that refused. Each post's
    // answer carries the new comment's ID — nothing stands beside it
    // any more: the publish removes the landed comments from the store.
    for (ix, comment) in comments.iter().enumerate() {
        client
            .create_review_comment(&github_repo, number, &commit_id, comment)
            .await
            .map_err(|err| format!("comment {} of {}: {err}", ix + 1, comments.len()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::tests::runtime;
    use super::*;
    use crate::testutil::{repo_with_branches, run_git};

    #[test]
    fn the_pull_request_list_needs_a_github_origin_and_a_sign_in() {
        // No project standing: the job says so rather than fetching —
        // the guard the worker's session stands for.
        let dir = repo_with_branches();
        let auth_file = dir.path().join("github_token.json");
        let auth_file = Some(auth_file.as_path());
        assert_eq!(
            runtime().block_on(fetch_pull_requests(false, dir.path(), auth_file)),
            Err("no project is open".to_owned())
        );

        // No origin at all: the section stays hidden, silently.
        assert_eq!(
            runtime().block_on(fetch_pull_requests(true, dir.path(), auth_file)),
            Ok(None)
        );

        // An origin that is no GitHub repository: the same silence.
        run_git(
            dir.path(),
            &[
                "remote",
                "add",
                "origin",
                "https://gitlab.com/owner/repo.git",
            ],
        );
        assert_eq!(
            runtime().block_on(fetch_pull_requests(true, dir.path(), auth_file)),
            Ok(None)
        );

        // A GitHub origin but no stored sign-in: the same silence —
        // the list needs one to read. (The origin URL is never dialled
        // here: the sign-in check comes first.)
        run_git(
            dir.path(),
            &[
                "remote",
                "set-url",
                "origin",
                "git@github.com:owner/repo.git",
            ],
        );
        assert_eq!(
            runtime().block_on(fetch_pull_requests(true, dir.path(), auth_file)),
            Ok(None)
        );
    }

    #[test]
    fn an_expired_sign_in_without_a_companion_says_so() {
        let dir = repo_with_branches();
        run_git(
            dir.path(),
            &["remote", "add", "origin", "git@github.com:owner/repo.git"],
        );
        let auth_file = dir.path().join("github_token.json");
        // A sign-in whose token died and carries no refresh companion:
        // nothing can renew it, and the fetch says so rather than
        // hiding the failure behind a silent empty list.
        github_auth::store_at(
            Some(auth_file.as_path()),
            &GithubAuth {
                access_token: SecretString::from("gho_dead"),
                refresh_token: None,
                expires_at: Some(github_auth::unix_now() - 10),
                login: None,
                avatar_url: None,
            },
        );
        let outcome = runtime().block_on(fetch_pull_requests(
            true,
            dir.path(),
            Some(auth_file.as_path()),
        ));
        match outcome {
            Err(message) => assert!(message.contains("sign in again"), "{message}"),
            Ok(other) => panic!("the expired sign-in must be an error, not {other:?}"),
        }
    }

    /// The avatar ask's preconditions: no stored sign-in says so in as
    /// many words, and a current sign-in comes back untouched — no
    /// refresh, no store write. Neither path dials GitHub: the API call
    /// itself is the network's, and the store's answers stand before it.
    #[test]
    fn the_avatar_ask_needs_a_sign_in_and_leaves_a_current_one_alone() {
        let dir = tempfile::tempdir().expect("tempdir");
        let auth_file = dir.path().join("github_token.json");
        let auth_file = Some(auth_file.as_path());

        // No stored sign-in: the ask says so.
        let err = runtime()
            .block_on(fetch_user_avatar(auth_file))
            .expect_err("no sign-in stands");
        assert!(err.contains("no GitHub sign-in is stored"), "{err}");

        // A current sign-in — a non-expiring token: nothing to refresh,
        // the store stands as it is.
        github_auth::store_at(
            auth_file,
            &GithubAuth {
                access_token: SecretString::from("gho_current"),
                refresh_token: None,
                expires_at: None,
                login: Some("octocat".to_owned()),
                avatar_url: None,
            },
        );
        let auth = runtime()
            .block_on(current_auth(auth_file))
            .expect("the current sign-in comes back");
        assert_eq!(auth.login.as_deref(), Some("octocat"));
        assert_eq!(auth.avatar_url, None);
        // The store is untouched: no refresh stood, nothing was written.
        let stored = github_auth::load_at(auth_file).expect("the store reads");
        assert_eq!(stored.access_token.expose_secret(), "gho_current");
    }

    /// The publish's preconditions: a GitHub origin and a stored
    /// sign-in — every one missing says so in as many words rather
    /// than failing at the API. None of these paths dials GitHub.
    #[test]
    fn the_publish_needs_a_github_origin_and_a_sign_in() {
        let dir = repo_with_branches();
        let repo = dir.path();
        let auth_file = dir.path().join("github_token.json");
        let auth_file = Some(auth_file.as_path());

        // No origin at all.
        let err = runtime()
            .block_on(publish_to_github(repo, auth_file, 1, None, &[]))
            .expect_err("the missing origin fails the publish");
        assert!(err.contains("no `origin` remote"), "{err}");

        // An origin that is no GitHub repository.
        run_git(
            repo,
            &[
                "remote",
                "add",
                "origin",
                "https://gitlab.com/owner/repo.git",
            ],
        );
        let err = runtime()
            .block_on(publish_to_github(repo, auth_file, 1, None, &[]))
            .expect_err("the gitlab origin fails the publish");
        assert!(err.contains("no GitHub repository"), "{err}");

        // A GitHub origin but no stored sign-in: there is nothing to
        // publish with.
        run_git(
            repo,
            &[
                "remote",
                "set-url",
                "origin",
                "git@github.com:owner/repo.git",
            ],
        );
        let err = runtime()
            .block_on(publish_to_github(repo, auth_file, 1, None, &[]))
            .expect_err("the missing sign-in fails the publish");
        assert!(err.contains("no GitHub sign-in is stored"), "{err}");
    }

    /// A stored sign-in that has expired and carries no companion
    /// cannot be renewed — the publish says so rather than posting
    /// with a dead token.
    #[test]
    fn the_publish_of_an_expired_sign_in_without_a_companion_says_so() {
        let dir = repo_with_branches();
        let repo = dir.path();
        run_git(
            repo,
            &["remote", "add", "origin", "git@github.com:owner/repo.git"],
        );
        let auth_file = dir.path().join("github_token.json");
        github_auth::store_at(
            Some(auth_file.as_path()),
            &GithubAuth {
                access_token: SecretString::from("gho_dead"),
                refresh_token: None,
                expires_at: Some(github_auth::unix_now() - 10),
                login: None,
                avatar_url: None,
            },
        );
        let err = runtime()
            .block_on(publish_to_github(
                repo,
                Some(auth_file.as_path()),
                1,
                None,
                &[],
            ))
            .expect_err("the expired sign-in fails the publish");
        assert!(err.contains("sign in again"), "{err}");
    }
}
