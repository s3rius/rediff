use std::path::PathBuf;

/// Progress events emitted while [`Splitter::split`](crate::Splitter::split)
/// runs. Observers receive them as they happen, so a UI can show what
/// stage the split is in instead of waiting on the final result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SplitEvent {
    /// Moving the review tree to `to_ref` before the diff is read —
    /// the checkout the servers and the file reads stand on. Emitted
    /// only when there is a `from_ref` to move from: a staged
    /// review's tree already stands post-change and must not be
    /// disturbed.
    UpdatingWorktree,
    /// Fetching the raw diff between the two refs.
    GettingDiff,
    /// Parsing the raw diff into files and hunks.
    ParsingDiff,
    /// A language server finished starting: its process spawned and
    /// the `initialize` handshake succeeded. Emitted once per server
    /// process, right before its first query is answered — cached
    /// servers never re-emit.
    LSPServerStarted {
        /// Name of the server configuration (e.g. "rust-analyzer").
        server: String,
        /// Root the server was started for.
        root: PathBuf,
    },
    /// A language server's readiness wait under way: the handshake
    /// answered, but its project may still be loading — the warmup
    /// probes it until it answers analysis queries. Emitted once per
    /// server whose adapter claims a readiness probe, right before
    /// the probe rides.
    LSPWaiting {
        /// Name of the server configuration (e.g. "rust-analyzer").
        server: String,
    },
    /// Enriching hunks with LSP symbols and dependency edges, one
    /// file at a time. `processed` counts files finished so far,
    /// `total` is the number of files that will be queried.
    GettingLSPReferences {
        /// File that was just enriched.
        current: String,
        processed: usize,
        total: usize,
    },
    /// Sending the grouping prompt to the model (once per attempt).
    PromptingModel,
    /// The model's grouping failed validation and will be revised —
    /// or, on the last attempt, repaired mechanically.
    SplitRejected {
        /// The validation problems, one per line.
        reason: String,
    },
    /// The split finished: a rendered stack is on its way back.
    Completed,
}

/// Receives [`SplitEvent`]s from a split in progress.
///
/// Implementors keep their own state behind `&self` (interior
/// mutability, a channel sender, …) so one observer can be shared
/// by reference for the whole split.
pub trait SplitObserver: Send + Sync {
    fn on_event(&self, event: &SplitEvent);
}

/// Deliver `event` to `observer`, if one was supplied.
pub(crate) fn report(observer: Option<&dyn SplitObserver>, event: &SplitEvent) {
    if let Some(observer) = observer {
        observer.on_event(event);
    }
}
