//! The Project view (§6.3): search input on top, the picker list below —
//! the uncommitted-changes row when the tree is dirty, then the local
//! branches (most recent commit first) with the base each one compares
//! against, then the remote-tracking refs without a local twin.
//! Filtering is instant as the search updates.

use gpui_kit::{
    Context, FontWeight, Task, WeakEntity, Window,
    component::{
        ActiveTheme as _, Icon, IconName, IndexPath, Sizable as _, h_flex,
        input::Input,
        list::{List, ListDelegate, ListItem, ListState},
        tag::Tag,
        theme::ColorName,
        v_flex,
    },
    div,
    prelude::*,
};

use crate::{
    entity,
    git::WorkingTreeStats,
    screens::project::ProjectScreen,
    worker::{ProjectInfo, ReviewTarget},
};

/// The uncommitted row's label (§6.3) — and the text the search matches
/// it against.
const UNCOMMITTED_LABEL: &str = "uncommitted changes";

/// One branch-ish row's data: a local branch or a remote-tracking ref.
struct BranchRow {
    name: String,
    current: bool,
    /// The comparison base as a display name (`main`), when it resolved
    /// (§6.3): every row shows what it is reviewed against.
    base: Option<String>,
    /// The default branch itself: disabled — it is the comparison base,
    /// and a diff against itself carries no committed changes.
    disabled: bool,
}

/// The picker list's delegate (§6.3): section 0 carries the uncommitted
/// row (the section hides itself when the tree is clean), section 1 the
/// local branches, section 2 the remote-tracking refs (hidden without
/// remotes). Filtering lives here (`perform_search`); rows carry their
/// own click handler back into the screen.
pub struct PickerDelegate {
    weak: Option<WeakEntity<ProjectScreen>>,
    /// `None` when the tree is clean — the row never draws.
    working_tree: Option<WorkingTreeStats>,
    /// The checked-out branch, for the row's `on main` label.
    current: Option<String>,
    branches: Vec<BranchRow>,
    /// Remote-tracking refs without a local twin (the listing hides
    /// the mirrors): never the checkout, never disabled — reviewing
    /// one is always meaningful.
    remote_branches: Vec<BranchRow>,
    /// The query the search still holds (§ watcher): a row update
    /// re-filters with it, so the picker shows what the reviewer asked
    /// to see across every refresh.
    query: String,
    /// Indices into each section surviving the current query. Section
    /// 0 holds its single row's index while it shows.
    filtered: [Vec<usize>; 3],
    selected: Option<(usize, usize)>,
}

/// The local branch rows of a worker answer (§6.3): the worker sorts the
/// branches and the order stands; every branch compares against the same
/// resolved base, and the default branch itself is the base — disabled,
/// a diff against itself carries no committed changes.
fn branch_rows(info: &ProjectInfo) -> Vec<BranchRow> {
    info.branches
        .iter()
        .map(|name| BranchRow {
            name: name.clone(),
            current: Some(name.as_str()) == info.current.as_deref(),
            base: info.default_branch.clone(),
            disabled: Some(name.as_str()) == info.default_branch.as_deref(),
        })
        .collect()
}

/// The remote-tracking rows of a worker answer (§6.3): a remote ref is
/// never the checkout — no tag, and no disabled row; reviewing one is
/// always meaningful.
fn remote_rows(info: &ProjectInfo) -> Vec<BranchRow> {
    info.remote_branches
        .iter()
        .map(|name| BranchRow {
            name: name.clone(),
            current: false,
            disabled: false,
            base: info.default_branch.clone(),
        })
        .collect()
}

impl PickerDelegate {
    pub fn new(weak: Option<WeakEntity<ProjectScreen>>, info: &ProjectInfo) -> Self {
        let mut delegate = Self {
            weak,
            working_tree: info.working_tree.clone(),
            current: info.current.clone(),
            branches: branch_rows(info),
            remote_branches: remote_rows(info),
            query: String::new(),
            filtered: [Vec::new(), Vec::new(), Vec::new()],
            selected: None,
        };
        // The initial filter: nothing queried, every section whole.
        delegate.apply_query("");
        delegate
    }

    /// Swap the rows under a standing list (§ watcher): the branches,
    /// remote refs, markers and stats a fresh worker answer carries,
    /// then a re-filter with the query the search still holds. The
    /// selection goes — the rows it pointed at may be gone or moved.
    pub fn update_info(&mut self, info: &ProjectInfo) {
        self.branches = branch_rows(info);
        self.remote_branches = remote_rows(info);
        self.current.clone_from(&info.current);
        self.working_tree.clone_from(&info.working_tree);
        let query = self.query.clone();
        self.apply_query(&query);
    }

    /// Refilter every section against the lowercased query — the
    /// search's whole job (§6.3). The selection resets: the old row may
    /// be gone.
    fn apply_query(&mut self, query: &str) {
        // The standing query: a row update re-filters with it (§ watcher).
        query.clone_into(&mut self.query);
        let uncommitted_shows =
            self.working_tree.is_some() && (query.is_empty() || UNCOMMITTED_LABEL.contains(query));
        self.filtered[0] = if uncommitted_shows { vec![0] } else { vec![] };
        for (section, rows) in [(1, &self.branches), (2, &self.remote_branches)] {
            self.filtered[section] = rows
                .iter()
                .enumerate()
                .filter(|(_, row)| query.is_empty() || row.name.to_lowercase().contains(query))
                .map(|(ix, _)| ix)
                .collect();
        }
        self.selected = None;
    }

    /// The uncommitted row's detail text (§6.3): `on main · 2 files ·
    /// +4 −1` — the branch when there is one, the file count always,
    /// the line stats only when non-zero (an untracked-only tree adds
    /// no lines).
    fn working_tree_detail(&self) -> String {
        let Some(stats) = &self.working_tree else {
            return String::new();
        };
        let mut parts: Vec<String> = Vec::new();
        if let Some(branch) = &self.current {
            parts.push(format!("on {branch}"));
        }
        parts.push(format!(
            "{} file{}",
            stats.files,
            if stats.files == 1 { "" } else { "s" }
        ));
        if stats.added + stats.deleted > 0 {
            parts.push(format!("+{} −{}", stats.added, stats.deleted));
        }
        parts.join(" · ")
    }

    /// The review target at filtered row `row` of section `section`, if
    /// any — the disabled default-branch row has none (§6.3). Remote
    /// refs are always reviewable.
    pub fn target_at(&self, section: usize, row: usize) -> Option<ReviewTarget> {
        match section {
            0 => self.filtered[0].get(row).map(|_| ReviewTarget::WorkingTree),
            1 => self.filtered[1].get(row).and_then(|&ix| {
                let branch = &self.branches[ix];
                (!branch.disabled).then(|| ReviewTarget::Branch {
                    branch: branch.name.clone(),
                })
            }),
            2 => self.filtered[2].get(row).map(|&ix| ReviewTarget::Branch {
                branch: self.remote_branches[ix].name.clone(),
            }),
            _ => None,
        }
    }

    /// The screen's handle, set by the screen right after construction —
    /// the list entity exists before the screen entity does.
    pub fn set_weak(&mut self, weak: WeakEntity<ProjectScreen>) {
        self.weak = Some(weak);
    }

    /// The uncommitted row (§6.3): the label plus its detail text. A
    /// clean tree hides the section entirely — the `?` is that guard.
    fn render_uncommitted_row(&self, row: usize, muted: gpui_kit::Hsla) -> Option<ListItem> {
        self.working_tree.as_ref()?;
        let detail = self.working_tree_detail();
        let weak = self.weak.clone();
        Some(
            ListItem::new(("uncommitted", row))
                .h_8()
                .selected(self.selected == Some((0, row)))
                .accessibility_label(UNCOMMITTED_LABEL)
                .child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .overflow_hidden()
                        .child(div().text_ellipsis().child(UNCOMMITTED_LABEL))
                        .child(
                            div()
                                .text_sm()
                                .text_ellipsis()
                                .text_color(muted)
                                .child(detail),
                        ),
                )
                .on_click(move |_, _, cx| {
                    entity::with_weak(weak.as_ref(), cx, |screen, cx| {
                        screen.open_review(ReviewTarget::WorkingTree, cx);
                    });
                }),
        )
    }

    /// A branch-ish row (§6.3): the name, the green `current` tag when
    /// checked out, and the base it compares against. A disabled row
    /// carries no click — the component renders it muted and suppresses
    /// the click; there is nothing to review.
    fn render_ref_row(
        &self,
        section: usize,
        kind: &'static str,
        display_row: usize,
        row: &BranchRow,
        muted: gpui_kit::Hsla,
    ) -> ListItem {
        let name = row.name.clone();
        let weak = self.weak.clone();
        // The disabled row carries no click: there is nothing to review.
        let target = (!row.disabled).then(|| ReviewTarget::Branch {
            branch: name.clone(),
        });

        let mut item = ListItem::new((kind, display_row))
            .h_8()
            .selected(self.selected == Some((section, display_row)))
            .disabled(row.disabled)
            .accessibility_label(name.clone())
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .overflow_hidden()
                    // The palette color is explicit, so the chip stays
                    // readable in both themes regardless of semantic-color
                    // setup (§6.3).
                    .child(div().text_ellipsis().child(name))
                    .when(row.current, |this| {
                        this.child(Tag::color(ColorName::Green).small().child("current"))
                    })
                    .when_some(row.base.as_ref(), |this, base| {
                        this.child(
                            div()
                                .text_sm()
                                .text_ellipsis()
                                .text_color(muted)
                                .child(format!("→ {base}")),
                        )
                    }),
            );
        if let Some(target) = target {
            item = item.on_click(move |_, _, cx| {
                // The handler is called many times: clone per call.
                let target = target.clone();
                entity::with_weak(weak.as_ref(), cx, move |screen, cx| {
                    screen.open_review(target, cx);
                });
            });
        }
        item
    }
}

impl ListDelegate for PickerDelegate {
    type Item = ListItem;

    /// Instant filtering (§6.3): case-insensitive substring over the
    /// row labels and branch names.
    fn perform_search(
        &mut self,
        query: &str,
        _window: &mut Window,
        _cx: &mut Context<ListState<Self>>,
    ) -> Task<()> {
        self.apply_query(&query.to_lowercase());
        Task::ready(())
    }

    fn sections_count(&self, _cx: &gpui_kit::App) -> usize {
        3
    }

    fn items_count(&self, section: usize, _cx: &gpui_kit::App) -> usize {
        self.filtered.get(section).map_or(0, Vec::len)
    }

    fn render_section_header(
        &mut self,
        section: usize,
        _window: &mut Window,
        cx: &mut Context<ListState<Self>>,
    ) -> Option<impl IntoElement> {
        let label = match section {
            0 => "Uncommitted",
            1 => "Branches",
            _ => "Remote",
        };
        Some(
            div()
                .px_1()
                .py_1()
                .text_sm()
                .font_weight(FontWeight::MEDIUM)
                .text_color(cx.theme().muted_foreground)
                .child(label),
        )
    }

    fn render_item(
        &mut self,
        ix: IndexPath,
        _window: &mut Window,
        cx: &mut Context<ListState<Self>>,
    ) -> Option<ListItem> {
        let muted = cx.theme().muted_foreground;
        match ix.section {
            0 => self.render_uncommitted_row(ix.row, muted),
            1 => {
                let &row_ix = self.filtered[1].get(ix.row)?;
                Some(self.render_ref_row(1, "branch", ix.row, &self.branches[row_ix], muted))
            }
            2 => {
                let &row_ix = self.filtered[2].get(ix.row)?;
                Some(self.render_ref_row(2, "remote", ix.row, &self.remote_branches[row_ix], muted))
            }
            _ => None,
        }
    }

    fn set_selected_index(
        &mut self,
        ix: Option<IndexPath>,
        _window: &mut Window,
        _cx: &mut Context<ListState<Self>>,
    ) {
        self.selected = ix.map(|ix| (ix.section, ix.row));
    }
}

pub fn render(screen: &ProjectScreen) -> impl IntoElement {
    let folder_name = entity::display_name(&screen.folder);

    v_flex()
        .size_full()
        .p_4()
        .gap_3()
        .child(
            h_flex()
                .gap_2()
                .items_center()
                .flex_none()
                .child(Icon::new(IconName::Folder).size_5())
                .child(
                    div()
                        .text_lg()
                        .font_weight(FontWeight::MEDIUM)
                        .text_ellipsis()
                        .child(folder_name),
                ),
        )
        .child(
            div()
                .flex_none()
                .child(Input::new(&screen.search).cleanable(true)),
        )
        .child(
            div()
                .flex_1()
                .min_h_0()
                .overflow_hidden()
                .child(List::new(&screen.list)),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A picker's worth of git state, assembled by hand.
    fn info(
        branches: &[&str],
        current: Option<&str>,
        default_branch: Option<&str>,
        working_tree: Option<WorkingTreeStats>,
        remote_branches: &[&str],
    ) -> ProjectInfo {
        ProjectInfo {
            repo_root: std::path::PathBuf::from("."),
            branches: branches.iter().map(ToString::to_string).collect(),
            remote_branches: remote_branches.iter().map(ToString::to_string).collect(),
            current: current.map(str::to_owned),
            default_branch: default_branch.map(str::to_owned),
            working_tree,
        }
    }

    fn delegate(
        branches: &[&str],
        current: Option<&str>,
        default_branch: Option<&str>,
        working_tree: Option<WorkingTreeStats>,
        remote_branches: &[&str],
    ) -> PickerDelegate {
        PickerDelegate::new(
            None,
            &info(
                branches,
                current,
                default_branch,
                working_tree,
                remote_branches,
            ),
        )
    }

    #[test]
    fn the_uncommitted_section_hides_with_a_clean_tree() {
        let clean = delegate(&["main"], Some("main"), Some("main"), None, &[]);
        assert_eq!(clean.filtered[0], Vec::<usize>::new());
        assert_eq!(clean.target_at(0, 0), None);

        let dirty = delegate(
            &["main"],
            Some("main"),
            Some("main"),
            Some(WorkingTreeStats {
                files: 2,
                added: 4,
                deleted: 1,
            }),
            &[],
        );
        assert_eq!(dirty.filtered[0], vec![0]);
        assert_eq!(dirty.target_at(0, 0), Some(ReviewTarget::WorkingTree));
    }

    #[test]
    fn the_default_branch_row_is_disabled_and_targetless() {
        let picker = delegate(&["feature", "main"], Some("main"), Some("main"), None, &[]);
        // Rows keep the worker's order: `feature` first, `main` second.
        assert_eq!(
            picker.target_at(1, 0),
            Some(ReviewTarget::Branch {
                branch: "feature".to_owned()
            })
        );
        assert_eq!(picker.target_at(1, 1), None, "the base row has no target");

        // Without a resolved base nothing is disabled.
        let baseless = delegate(&["feature", "main"], Some("main"), None, None, &[]);
        assert!(baseless.target_at(1, 1).is_some());
    }

    #[test]
    fn the_remote_section_reviews_like_any_branch() {
        // The listing already hides refs with a local twin; what
        // reaches the picker reviews like any branch — no tag, never
        // disabled.
        let picker = delegate(
            &["main", "feature"],
            Some("main"),
            Some("main"),
            None,
            &["origin/hotfix", "origin/experimental"],
        );
        // The worker's order stands: rows render as given.
        assert_eq!(picker.filtered[2], vec![0, 1]);
        assert_eq!(
            picker.target_at(2, 0),
            Some(ReviewTarget::Branch {
                branch: "origin/hotfix".to_owned()
            })
        );
        assert_eq!(
            picker.target_at(2, 1),
            Some(ReviewTarget::Branch {
                branch: "origin/experimental".to_owned()
            })
        );
    }

    #[test]
    fn the_remote_section_hides_without_remotes() {
        let picker = delegate(&["main"], Some("main"), Some("main"), None, &[]);
        assert_eq!(picker.filtered[2], Vec::<usize>::new());
        assert_eq!(picker.target_at(2, 0), None);
    }

    #[test]
    fn the_query_filters_the_uncommitted_and_branch_rows() {
        let mut picker = delegate(
            &["feature", "fix/parser"],
            Some("feature"),
            Some("main"),
            Some(WorkingTreeStats {
                files: 1,
                added: 0,
                deleted: 0,
            }),
            &[],
        );
        // The default view shows both sections whole.
        assert_eq!(picker.filtered[0], vec![0]);
        assert_eq!(picker.filtered[1], vec![0, 1]);

        // A branch query drops the uncommitted row and the other branch.
        picker.apply_query("fix");
        assert_eq!(picker.filtered[0], Vec::<usize>::new());
        assert_eq!(picker.filtered[1], vec![1]);

        // The uncommitted row matches its own label.
        picker.apply_query("uncommitted");
        assert_eq!(picker.filtered[0], vec![0]);
        assert_eq!(picker.filtered[1], Vec::<usize>::new());
    }

    #[test]
    fn the_query_filters_the_remote_section_too() {
        let mut picker = delegate(
            &["main"],
            Some("main"),
            Some("main"),
            None,
            &["origin/topic", "origin/fix"],
        );
        // A branch query keeps the matching remote ref only.
        picker.apply_query("fix");
        assert_eq!(picker.filtered[1], Vec::<usize>::new());
        assert_eq!(picker.filtered[2], vec![1]);

        // A remote-only name leaves the local section empty.
        picker.apply_query("origin/topic");
        assert_eq!(picker.filtered[1], Vec::<usize>::new());
        assert_eq!(picker.filtered[2], vec![0]);
    }

    #[test]
    fn update_info_swaps_the_rows_and_keeps_the_query() {
        let mut picker = delegate(&["feature", "main"], Some("main"), Some("main"), None, &[]);
        picker.apply_query("feat");
        picker.selected = Some((1, 0));
        assert_eq!(picker.filtered[1], vec![0]);

        // A fresh answer (§ watcher): `feature` is gone — `feature-x`
        // took its place — and the tree picked up a file.
        let info = info(
            &["feature-x", "main"],
            Some("main"),
            Some("main"),
            Some(WorkingTreeStats {
                files: 1,
                added: 2,
                deleted: 0,
            }),
            &[],
        );
        picker.update_info(&info);

        // The rows swapped…
        assert_eq!(picker.branches[0].name, "feature-x");
        // …the standing query still holds: it picks the new branch out.
        assert_eq!(picker.filtered[1], vec![0]);
        // The markers and stats came with the answer.
        assert_eq!(picker.working_tree_detail(), "on main · 1 file · +2 −0");
        // The selection went with the rows.
        assert_eq!(picker.selected, None);

        // An unchanged answer leaves the picker exactly as it was.
        let before = (picker.filtered.clone(), picker.branches.len());
        picker.update_info(&info);
        assert_eq!(
            (picker.filtered.clone(), picker.branches.len()),
            before
        );
    }

    #[test]
    fn the_detail_text_reads_on_branch_files_and_lines() {
        let dirty = delegate(
            &["main"],
            Some("main"),
            Some("main"),
            Some(WorkingTreeStats {
                files: 2,
                added: 4,
                deleted: 1,
            }),
            &[],
        );
        assert_eq!(dirty.working_tree_detail(), "on main · 2 files · +4 −1");

        // One file, no line stats (an untracked-only tree), detached
        // HEAD (no branch to name).
        let quiet = delegate(
            &["main"],
            None,
            Some("main"),
            Some(WorkingTreeStats {
                files: 1,
                added: 0,
                deleted: 0,
            }),
            &[],
        );
        assert_eq!(quiet.working_tree_detail(), "1 file");
    }
}
