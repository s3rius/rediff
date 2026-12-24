//! The repo watch: the state the outdated banner stands on, and the
//! judgement that raises it.
//!
//! The split runs on a repo state — the index's fingerprint and the
//! leftover count the watcher baselines on — and the watch compares the
//! repo's current state against those baselines on every tick: the
//! index moved, or files stand outside it that the split never
//! baselined. The banner rides the verdict — its two escapes (the
//! re-split, the stage-all) read what the verdict carried — and the
//! reviewer's act on it (the re-split, the stage, a fresh split) lowers
//! it again.
//!
//! The watcher loop that asks for the repo's current state rides the
//! screen's dispatch machinery ([`super::session`]); this group owns
//! what the answer weighs against and what the banner stands on.

/// The repo watch's standing state: the baselines the split ran on and
/// the banner's news — whether the index moved and how many files stand
/// outside it.
#[derive(Default)]
pub(super) struct RepoWatch {
    /// The repo-state fingerprint the split ran on: the branch tip SHA
    /// or the working tree digest the worker named with its result.
    /// `None` until the first result lands — or when the fingerprint
    /// could not be determined, which leaves the review unwatched.
    fingerprint: Option<String>,
    /// The working tree's leftover count the split baselined on — the
    /// watcher fires the leftovers' banner on the count moving away
    /// from it, while leftovers still stand. `None` for the other
    /// targets and when the read failed at split time; that dimension
    /// stays quiet until the next result.
    leftover_baseline: Option<usize>,
    /// Whether the index moved since the split ran — the banner's
    /// re-split escape rides on it: a re-split of an unchanged index
    /// re-splits the same diff, so the button stands only when the
    /// index actually moved. Stands with the banner.
    staged_moved: bool,
    /// The working tree's files outside the index when the banner
    /// raised: the count the stage-all escape reads and the note names.
    /// Stands with the banner.
    leftovers: usize,
    /// The repository moved under the session since the split ran — the
    /// index moved (the diff on screen is outdated), or files stand
    /// outside the index that the split never baselined. The banner
    /// stays until the reviewer re-splits, stages the leftovers and
    /// re-splits, or leaves the page.
    outdated: bool,
}

impl RepoWatch {
    /// Whether the banner stands.
    pub(super) const fn outdated(&self) -> bool {
        self.outdated
    }

    /// Whether the index moved since the split ran — the re-split
    /// escape's stand.
    pub(super) const fn staged_moved(&self) -> bool {
        self.staged_moved
    }

    /// The files standing outside the index when the banner raised —
    /// the stage-all escape's count.
    pub(super) const fn leftovers(&self) -> usize {
        self.leftovers
    }

    /// The split's baseline fingerprint, as it stands.
    pub(super) fn fingerprint(&self) -> Option<&str> {
        self.fingerprint.as_deref()
    }

    /// The split's leftover baseline, as it stands.
    pub(super) const fn leftover_baseline(&self) -> Option<usize> {
        self.leftover_baseline
    }

    /// The split's result baselines the watch: the fingerprint and the
    /// leftover count the fresh split ran on — and the banner falls
    /// with them: the diff on screen is the repo's current state until
    /// the next verdict says otherwise.
    pub(super) fn baseline_from_split(
        &mut self,
        fingerprint: Option<String>,
        leftover_baseline: Option<usize>,
    ) {
        self.fingerprint = fingerprint;
        self.leftover_baseline = leftover_baseline;
        self.outdated = false;
    }

    /// The banner rises — the reviewer acts on it from here.
    pub(super) const fn raise(&mut self) {
        self.outdated = true;
    }

    /// The banner falls — the reviewer's act carried its news, or the
    /// re-split failed and the banner stands again over the stale diff.
    pub(super) const fn lower(&mut self) {
        self.outdated = false;
    }

    /// The verdict raises the banner carrying its news: whether the
    /// index moved and how many files stand outside it — the two
    /// escapes read exactly these.
    pub(super) const fn raise_banner(&mut self, staged_moved: bool, leftovers: usize) {
        self.staged_moved = staged_moved;
        self.leftovers = leftovers;
        self.outdated = true;
    }
}

/// Judge a watcher tick's answer against the baselines the split ran
/// on: `Some` when the banner stands, carrying what it carries —
/// whether the index moved and how many files stand outside it.
///
/// The banner stands on two kinds of news, and the escapes ride on
/// them: the index moved — the split is outdated, the re-split reads
/// the fresh index — or files stand outside the index that the split
/// never baselined: leftovers appeared or changed since it ran, while
/// some still stand, so there is something for the stage-all escape to
/// fold in. Leftovers that emptied away are no news — nothing stands
/// outside the index to fold in — and a baseline or a read that failed
/// keeps its dimension quiet.
pub(super) fn watch_verdict(
    staged_baseline: Option<&str>,
    staged_now: Option<&str>,
    leftover_baseline: Option<usize>,
    leftover_now: Option<usize>,
) -> Option<(bool, usize)> {
    // The index moved: the digest disagrees with the baseline — a read
    // that answers `None` against a standing baseline counts as the
    // move it is.
    let staged_moved = staged_baseline != staged_now;
    // Files stand outside the index that the split did not baseline:
    // the count moved away from the baseline while some still stand.
    let leftovers_stood = match (leftover_baseline, leftover_now) {
        (Some(baseline), Some(now)) => now > 0 && now != baseline,
        _ => false,
    };
    if staged_moved || leftovers_stood {
        Some((staged_moved, leftover_now.unwrap_or(0)))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The watcher's verdict over the baselines: the banner stands when
    /// the index moved — the re-split's news — or when files stand
    /// outside the index that the split never baselined, while some
    /// still stand — the stage-all's news. The two news are judged
    /// apart: a leftovers-only move carries no re-split (the index
    /// never moved; a pure re-split would re-split the same diff), and
    /// an index-only move carries no leftovers. Leftovers that emptied
    /// away are no news, and a failed baseline or read keeps its
    /// dimension quiet.
    #[test]
    fn the_watch_verdict_judges_the_two_news_apart() {
        // Nothing moved: no banner.
        assert_eq!(watch_verdict(Some("a"), Some("a"), Some(0), Some(0)), None);
        // The index moved: the banner stands, the re-split's news — and
        // the leftovers ride whatever count stands.
        assert_eq!(
            watch_verdict(Some("a"), Some("b"), Some(0), Some(0)),
            Some((true, 0))
        );
        assert_eq!(
            watch_verdict(Some("a"), Some("b"), Some(0), Some(2)),
            Some((true, 2))
        );
        // Files appeared outside the index, the index standing: the
        // banner stands, the stage-all's news alone.
        assert_eq!(
            watch_verdict(Some("a"), Some("a"), Some(0), Some(1)),
            Some((false, 1))
        );
        // The leftovers moved while some still stand: the stage-all's
        // news alone.
        assert_eq!(
            watch_verdict(Some("a"), Some("a"), Some(2), Some(1)),
            Some((false, 1))
        );
        // The leftovers emptied away, the index standing: no news —
        // nothing stands outside the index to fold in.
        assert_eq!(watch_verdict(Some("a"), Some("a"), Some(2), Some(0)), None);
        // Both news at once: the banner carries both.
        assert_eq!(
            watch_verdict(Some("a"), Some("b"), Some(0), Some(1)),
            Some((true, 1))
        );
        // A failed baseline or read keeps its dimension quiet — the
        // index's move still stands on its own.
        assert_eq!(
            watch_verdict(Some("a"), None, Some(0), Some(1)),
            Some((true, 1))
        );
        assert_eq!(watch_verdict(Some("a"), Some("a"), None, Some(1)), None);
        assert_eq!(watch_verdict(Some("a"), Some("a"), Some(0), None), None);
    }
}
