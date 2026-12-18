//! The split's progress seam: what the pipeline reports while it runs.
//!
//! The splitter's futures are `!Send` and live on the caller's thread, so
//! progress cannot travel through the futures themselves — the caller
//! hands an [`SplitObserver`] in and the pipeline calls into it as stages
//! and counted items advance. The desktop front-end backs the observer
//! with a channel sender (events cross to the GPUI thread that way); the
//! CLI and the tests pass a no-op or a recorder.

/// The stages of a split, in run order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SplitStage {
    /// The diff is routed to the configured language entries.
    Routing,
    /// Structural analysis: language servers resolve the hunks.
    Analyzing,
    /// The LLM groups the candidates into chunks.
    Grouping,
    /// Coverage and review-size enforcement, then the stack build.
    Finalizing,
}

impl SplitStage {
    /// The stage as the UI's progress line shows it.
    #[must_use]
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Routing => "Routing files…",
            Self::Analyzing => "Analyzing changes…",
            Self::Grouping => "Grouping changes…",
            Self::Finalizing => "Finalizing chunks…",
        }
    }
}

/// One progress event of a running split.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SplitEvent {
    /// A stage began; the UI shows its label.
    Stage(SplitStage),
    /// A counted tick inside a stage: `done` of `total` items — today the
    /// analysis resolving its files, so the line can read `7/12`.
    Item {
        stage: SplitStage,
        done: usize,
        total: usize,
    },
    /// A human-readable aside — a server becoming ready, an extra
    /// enforcement pass, a retry. The UI shows it verbatim; the wait it
    /// explains is the one nothing else can account for.
    Note(String),
}

/// The observer seam. `Send + Sync` because the analysis fans out to
/// concurrent tasks that all report through the one observer; the
/// desktop front-end backs it with a channel sender, tests with a
/// recorder.
pub trait SplitObserver: Send + Sync {
    fn on_event(&self, event: &SplitEvent);
}

/// The observer for callers with nothing to listen: every event dropped.
pub struct NoopObserver;

impl SplitObserver for NoopObserver {
    fn on_event(&self, _event: &SplitEvent) {}
}
