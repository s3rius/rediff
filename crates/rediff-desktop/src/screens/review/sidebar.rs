//! The sidebar's standing state: the fold, the width the reviewer
//! dragged it to and the drag's anchor, the sections' own toggles, the
//! files list's highlight, and the reviews the list renders.
//!
//! The sidebar is the screen's left column: the fold hides the whole
//! bar, the width tracks the reviewer's drag, and each section stands
//! open or closed on its own toggle. The rows themselves ride their
//! sections' siblings — the checks, the reviews, the patches, the
//! files, the comments; this group owns what they stand on.

use gpui_kit::Pixels;

use super::{SidebarReviewRow, SidebarSection};

/// The sidebar's standing state: whether the bar stands at all, how
/// wide, which sections open, and the lists' standing answers. Every
/// access rides its interface — the snapshots read, the operations
/// write.
// The bools are the fold and the eight sections' own toggles: each
// section carries its open/closed stand apiece — one bool a section,
// the same shape the review screen's flags ride.
#[expect(clippy::struct_excessive_bools)]
pub(super) struct Sidebar {
    /// The whole sidebar folded away: the diff takes the window's whole
    /// width and the sidebar shrinks to a slim rail whose one button
    /// unfolds it again. Folding hides the sidebar without touching the
    /// sections' own open/closed state — unfolding brings them back
    /// exactly as they were. Stands open by default.
    collapsed: bool,
    /// The sidebar's width once the reviewer has dragged its resize
    /// edge; `None` stands for the default `rems(20.)`. Resizing is a
    /// session matter — it rides the screen, not the stored settings.
    width: Option<Pixels>,
    /// The press point and the width at the press, recorded when a
    /// resize drag begins: the drag's moves are measured as a delta
    /// from there, so the width tracks the pointer instead of jumping
    /// to it.
    resize_origin: Option<(Pixels, Pixels)>,
    /// The sections' own toggles — each open or closed on its own. The
    /// patches list starts open — the review walks its patches first —
    /// and the rest start closed: the checks' header carries the head's
    /// CI standing as its per-state mini-badges, folded or not, so the
    /// section announces itself shut. The reviews, the files, the
    /// comments, the two pull-request sections, and the view settings
    /// stay as the reviewer left them.
    checks_open: bool,
    reviews_open: bool,
    patches_open: bool,
    files_open: bool,
    comments_open: bool,
    /// The review section's own toggle — the GitHub review controls.
    /// Only a pull-request review draws the section; the flag stands
    /// for it alone.
    review_open: bool,
    /// The pull-request section's own toggle — the request's merge and
    /// close, standing after the review section. Only a pull-request
    /// review draws the section; the flag stands for it alone.
    pull_request_open: bool,
    view_open: bool,
    /// The files sidebar's highlighted row: the file the reviewer last
    /// clicked. A new chunk's files have no row to stay on, so
    /// installing a chunk clears it.
    selected_file: Option<usize>,
    /// Every review the sidebar's list renders, oldest first, with its
    /// resolved/total counter and the thread index it stands over: the
    /// row's click lands the reviewer on the review's first unresolved
    /// comment — or its first comment when all stand resolved. `None`
    /// until the first reviews' answer stands.
    reviews: Option<Vec<SidebarReviewRow>>,
}

impl Default for Sidebar {
    fn default() -> Self {
        Self {
            collapsed: false,
            width: None,
            resize_origin: None,
            // The patches list starts open — the review walks its
            // patches first — and the rest start closed.
            checks_open: false,
            reviews_open: false,
            patches_open: true,
            files_open: false,
            comments_open: false,
            review_open: false,
            pull_request_open: false,
            view_open: false,
            selected_file: None,
            reviews: None,
        }
    }
}

impl Sidebar {
    /// Whether the whole sidebar is folded away.
    pub(super) const fn collapsed(&self) -> bool {
        self.collapsed
    }

    /// The fold flips: folded, the bar shrinks to a slim rail and the
    /// diff takes the window's whole width — the review experience
    /// undisturbed. The sections' own open/closed state is untouched,
    /// so unfolding brings every section back exactly as the reviewer
    /// left it.
    pub(super) const fn toggle_collapsed(&mut self) {
        self.collapsed = !self.collapsed;
    }

    /// The reviewer's dragged width when there is one; `None` stands
    /// for the default `rems(20.)`.
    pub(super) const fn width(&self) -> Option<Pixels> {
        self.width
    }

    /// The resize drag begins: the press point and the width at the
    /// press are recorded — the drag's moves measure a delta from
    /// there, so the width tracks the pointer instead of jumping to
    /// it. `fallback` stands for the default when no width was dragged
    /// yet.
    pub(super) fn begin_resize(&mut self, press_x: Pixels, fallback: Pixels) {
        let width = self.width.unwrap_or(fallback);
        self.resize_origin = Some((press_x, width));
    }

    /// A drag move lands a width: the delta from the press, clamped to
    /// the usable range — the bar never collapses to nothing or bleeds
    /// across the window. `false` when no drag stands (the anchor is
    /// gone): nothing moves.
    pub(super) fn resize_to(&mut self, pointer_x: Pixels, min: Pixels, max: Pixels) -> bool {
        let Some((press_x, width)) = self.resize_origin else {
            return false;
        };
        let next = width + (pointer_x - press_x);
        self.width = Some(if next < min {
            min
        } else if next > max {
            max
        } else {
            next
        });
        true
    }

    /// Whether a section stands open.
    pub(super) const fn section_open(&self, section: SidebarSection) -> bool {
        match section {
            SidebarSection::Checks => self.checks_open,
            SidebarSection::Reviews => self.reviews_open,
            SidebarSection::Patches => self.patches_open,
            SidebarSection::Files => self.files_open,
            SidebarSection::Comments => self.comments_open,
            SidebarSection::Review => self.review_open,
            SidebarSection::PullRequest => self.pull_request_open,
            SidebarSection::View => self.view_open,
        }
    }

    /// A section's toggle flips its own: its list opens or closes on
    /// its own — opening one never closes another, and none of them
    /// overlays the diff; the section simply stays until its button
    /// closes it.
    pub(super) const fn toggle_section(&mut self, section: SidebarSection) {
        match section {
            SidebarSection::Checks => self.checks_open = !self.checks_open,
            SidebarSection::Reviews => self.reviews_open = !self.reviews_open,
            SidebarSection::Patches => self.patches_open = !self.patches_open,
            SidebarSection::Files => self.files_open = !self.files_open,
            SidebarSection::Comments => self.comments_open = !self.comments_open,
            SidebarSection::Review => self.review_open = !self.review_open,
            SidebarSection::PullRequest => self.pull_request_open = !self.pull_request_open,
            SidebarSection::View => self.view_open = !self.view_open,
        }
    }

    /// The files list's highlighted row: the file the reviewer last
    /// clicked. `None` — a new chunk's files have no row to stay on.
    pub(super) const fn selected_file(&self) -> Option<usize> {
        self.selected_file
    }

    /// Stand the highlight on a row — or clear it when a new chunk
    /// lands.
    pub(super) const fn select_file(&mut self, row: Option<usize>) {
        self.selected_file = row;
    }

    /// Every review the list renders, as the last rebuild stood them —
    /// `None` until the first reviews' answer stands.
    pub(super) fn reviews(&self) -> Option<&[SidebarReviewRow]> {
        self.reviews.as_deref()
    }

    /// The reviews' rebuild lands: every review in chronological
    /// order, oldest first, with its counters and anchor.
    pub(super) fn stand_reviews(&mut self, rows: Vec<SidebarReviewRow>) {
        self.reviews = Some(rows);
    }
}
