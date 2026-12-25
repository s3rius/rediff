//! The GitHub pool: the stateless GitHub jobs' own thread — every read
//! and write that is GitHub's own, the checks family, and the publish.
//!
//! The review worker owns the session and the split pipeline; these
//! jobs need neither — the repo path and the stored sign-in carry them
//! all. They stand on their own thread so the open's burst of reads —
//! the description, the reviews, the threads, the checks — rides
//! beside the split instead of queueing behind it, and so a slow read
//! never holds the worker's split hostage. The pull-request list is
//! the one GitHub job that stays with the worker: its "no project is
//! open" guard reads the session, which lives there.
//!
//! The loop is the worker's own shape minus the drain: first in, first
//! run — the publish's refetch must not leapfrog the publish — and a
//! panicked job drops its reply with the job, exactly as the worker's
//! does: the UI side resolves the drop to "no outcome" and stays
//! quiet.

use std::sync::mpsc::{self, Receiver, Sender};

use super::{Job, github};

/// Start the pool thread. Like the review worker's, it outlives every
/// view: it exits when its inbox sender is dropped (app shutdown).
pub(super) fn spawn() -> Sender<Job> {
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("rediff-github".to_owned())
        .spawn(move || run(&rx))
        .expect("the GitHub pool thread spawns");
    tx
}

/// The pool loop: receive a job, run it, reply. One job at a time, in
/// arrival order — the jobs are independent reads and writes, and the
/// order stands so a publish's refetch never overtakes the publish.
fn run(rx: &Receiver<Job>) {
    let Some(runtime) = super::worker_runtime() else {
        return;
    };
    while let Ok(job) = rx.recv() {
        tracing::debug!("running {}", job.label());
        // The pool does not die on a job: a panicked job drops its
        // reply sender with the panicked arm — the UI side resolves
        // the drop to "no outcome", which the screens' guards ignore —
        // and the loop stands for the next.
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_job(&runtime, job);
        }))
        .is_err()
        {
            tracing::error!("a GitHub pool job panicked — the pool stands");
        }
    }
}

/// One pool job's dispatch: the GitHub reads and writes — the publish
/// among them — ride [`github::dispatch_github_job`], the checks
/// family [`github::dispatch_check_job`], and the request's merge and
/// close [`github::dispatch_disposition_job`].
fn run_job(runtime: &tokio::runtime::Runtime, job: Job) {
    match job {
        Job::FetchPullRequestDiscussion { .. }
        | Job::FetchPullRequestReviews { .. }
        | Job::FetchReviewThreads { .. }
        | Job::ResolveThread { .. }
        | Job::ReplyReviewComment { .. }
        | Job::DeleteReviewComment { .. }
        | Job::UpdateReviewComment { .. }
        | Job::PostPullRequestComment { .. }
        | Job::DeletePullRequestComment { .. }
        | Job::UpdatePullRequestComment { .. }
        | Job::FetchUserAvatar { .. }
        | Job::SubmitPullRequestReview { .. } => {
            github::dispatch_github_job(runtime, job);
        }
        Job::MergePullRequest { .. } | Job::ClosePullRequest { .. } => {
            github::dispatch_disposition_job(runtime, job);
        }
        Job::FetchChecks { .. }
        | Job::FetchCheckLogs { .. }
        | Job::ApproveWorkflowRun { .. }
        | Job::RerunWorkflowRuns { .. } => {
            github::dispatch_check_job(runtime, job);
        }
        _ => unreachable!("only the pool's jobs arrive"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::channel::oneshot;

    /// The pool's routing: every job [`Job::is_github_pool`] names
    /// rides the pool's inbox, the rest the worker's — the handle is
    /// the only decider, so a screen's `send` needs no knowledge of
    /// the split.
    #[test]
    fn the_handle_routes_the_pool_jobs_and_nothing_else() {
        // The silent handle stands the inboxes open and unread: the
        // routing is the point, and no job may ride the real network —
        // the avatar ask would read the developer's own sign-in.
        let handle = super::super::spawn_silent();
        let repo = std::path::PathBuf::from("/repos/alpha");
        let pool_jobs = pool_jobs(&repo);
        for job in &pool_jobs {
            assert!(job.is_github_pool(), "{} rides the pool", job.label());
        }
        // The list rides the worker — its guard reads the session —
        // and so does everything the session owns.
        assert!(
            !Job::FetchPullRequests {
                repo: repo.clone(),
                reply: oneshot::channel().0,
            }
            .is_github_pool(),
            "the list's guard reads the session — it stays with the worker"
        );
        assert!(
            !Job::StageAll {
                repo,
                reply: oneshot::channel().0
            }
            .is_github_pool()
        );
        assert!(
            !Job::Review {
                target: crate::worker::ReviewTarget::WorkingTree,
                reply: oneshot::channel().0,
                progress: futures::channel::mpsc::unbounded().0,
                notices: futures::channel::mpsc::unbounded().0,
                cancel: crate::worker::CancelToken::new(),
            }
            .is_github_pool()
        );
        // The handle answers every pool job — the pool thread stands
        // behind the inbox, and the jobs' replies are theirs to drop.
        for job in pool_jobs {
            assert!(handle.send(job), "the pool's inbox took the job");
        }
    }

    /// The jobs that ride the pool's inbox — every one
    /// [`Job::is_github_pool`] names, over `repo`.
    fn pool_jobs(repo: &std::path::Path) -> Vec<Job> {
        vec![
            Job::FetchPullRequestDiscussion {
                repo: repo.to_path_buf(),
                number: 1,
                reply: oneshot::channel().0,
            },
            Job::FetchPullRequestReviews {
                repo: repo.to_path_buf(),
                number: 1,
                reply: oneshot::channel().0,
            },
            Job::FetchReviewThreads {
                repo: repo.to_path_buf(),
                number: 1,
                reply: oneshot::channel().0,
            },
            Job::ResolveThread {
                thread_id: "T_1".to_owned(),
                resolved: true,
                reply: oneshot::channel().0,
            },
            Job::ReplyReviewComment {
                repo: repo.to_path_buf(),
                number: 1,
                database_id: 7,
                body: "reply".to_owned(),
                reply: oneshot::channel().0,
            },
            Job::DeleteReviewComment {
                repo: repo.to_path_buf(),
                database_id: 7,
                reply: oneshot::channel().0,
            },
            Job::UpdateReviewComment {
                repo: repo.to_path_buf(),
                database_id: 7,
                body: "edit".to_owned(),
                reply: oneshot::channel().0,
            },
            Job::PostPullRequestComment {
                repo: repo.to_path_buf(),
                number: 1,
                body: "A thought.".to_owned(),
                reply: oneshot::channel().0,
            },
            Job::DeletePullRequestComment {
                repo: repo.to_path_buf(),
                comment_id: 7,
                reply: oneshot::channel().0,
            },
            Job::UpdatePullRequestComment {
                repo: repo.to_path_buf(),
                comment_id: 7,
                body: "An edit.".to_owned(),
                reply: oneshot::channel().0,
            },
            Job::FetchUserAvatar {
                reply: oneshot::channel().0,
            },
            Job::SubmitPullRequestReview {
                repo: repo.to_path_buf(),
                number: 1,
                event: rediff_core::github::ReviewEvent::Approve,
                body: None,
                comments: vec![],
                reply: oneshot::channel().0,
            },
            Job::MergePullRequest {
                repo: repo.to_path_buf(),
                number: 1,
                reply: oneshot::channel().0,
            },
            Job::ClosePullRequest {
                repo: repo.to_path_buf(),
                number: 1,
                reply: oneshot::channel().0,
            },
            Job::FetchChecks {
                repo: repo.to_path_buf(),
                number: 1,
                reply: oneshot::channel().0,
            },
            Job::FetchCheckLogs {
                repo: repo.to_path_buf(),
                check: test_check(),
                reply: oneshot::channel().0,
            },
            Job::ApproveWorkflowRun {
                repo: repo.to_path_buf(),
                run_id: 3,
                reply: oneshot::channel().0,
            },
            Job::RerunWorkflowRuns {
                repo: repo.to_path_buf(),
                check_suite_ids: vec![4],
                failed_only: false,
                reply: oneshot::channel().0,
            },
        ]
    }

    /// A check run for the log fetch's job shape — every field at its
    /// simplest standing.
    fn test_check() -> rediff_core::github::CheckRun {
        rediff_core::github::CheckRun {
            id: 1,
            name: "test".to_owned(),
            status: "completed".to_owned(),
            conclusion: Some("success".to_owned()),
            html_url: None,
            app_slug: None,
            check_suite_id: None,
            started_at: None,
            completed_at: None,
        }
    }

    /// The pool runs the jobs it is given: a GitHub read on the pool's
    /// own runtime answers over the job's reply. A repo with no origin
    /// stands the read's "no origin" complaint — the round trip is the
    /// point, the complaint's shape beside it.
    #[test]
    fn the_pool_thread_answers_a_github_read() {
        let dir = tempfile::tempdir().expect("tempdir");
        crate::testutil::run_git(dir.path(), &["init", "-q"]);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("rediff-github-test".to_owned())
            .spawn(move || run(&rx))
            .expect("the test pool spawns");
        let (reply_tx, reply_rx) = oneshot::channel();
        tx.send(Job::FetchPullRequestDiscussion {
            repo: dir.path().to_path_buf(),
            number: 1,
            reply: reply_tx,
        })
        .expect("the job queues");
        // The reply is a oneshot's: a current-thread runtime stands
        // the wait — the pool thread answers over it from its own.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("the waiting runtime builds");
        let outcome = runtime.block_on(reply_rx).expect("the pool answers");
        match outcome {
            super::super::Outcome::PullRequestDiscussion(Err(err)) => {
                assert!(err.contains("origin"), "{err}");
            }
            super::super::Outcome::PullRequestDiscussion(Ok(_)) => {
                panic!("the origin-less read must not stand an answer");
            }
            _ => panic!("the pool must answer the read with its own outcome"),
        }
        // The last sender falls: the loop stands down with the test.
        drop(tx);
    }
}
