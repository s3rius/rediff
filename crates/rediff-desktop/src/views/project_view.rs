//! The Project view (§6.3): search input on top, the picker list below —
//! the uncommitted-changes row when the tree is dirty, then the local
//! branches (most recent commit first) with the base each one compares
//! against. Filtering is instant as the search updates.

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

/// One branch row's data.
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
/// branch rows. Filtering lives here (`perform_search`); rows carry
/// their own click handler back into the screen.
pub struct PickerDelegate {
    weak: Option<WeakEntity<ProjectScreen>>,
    /// `None` when the tree is clean — the row never draws.
    working_tree: Option<WorkingTreeStats>,
    /// The checked-out branch, for the row's `on main` label.
    current: Option<String>,
    branches: Vec<BranchRow>,
    /// Indices into each section surviving the current query. Section
    /// 0 holds its single row's index while it shows.
    filtered: [Vec<usize>; 2],
    selected: Option<(usize, usize)>,
}

impl PickerDelegate {
    pub fn new(weak: Option<WeakEntity<ProjectScreen>>, info: &ProjectInfo) -> Self {
        let branches = info
            .branches
            .iter()
            .map(|name| BranchRow {
                name: name.clone(),
                // The worker sorts the branches; the order stands.
                current: Some(name.as_str()) == info.current.as_deref(),
                // Every branch compares against the same resolved base.
                base: info.default_branch.clone(),
                // The default branch is the comparison base itself.
                disabled: Some(name.as_str()) == info.default_branch.as_deref(),
            })
            .collect();
        let mut delegate = Self {
            weak,
            working_tree: info.working_tree.clone(),
            current: info.current.clone(),
            branches,
            filtered: [Vec::new(), Vec::new()],
            selected: None,
        };
        // The initial filter: nothing queried, every section whole.
        delegate.apply_query("");
        delegate
    }

    /// Refilter both sections against the lowercased query — the
    /// search's whole job (§6.3). The selection resets: the old row may
    /// be gone.
    fn apply_query(&mut self, query: &str) {
        let uncommitted_shows =
            self.working_tree.is_some() && (query.is_empty() || UNCOMMITTED_LABEL.contains(query));
        self.filtered[0] = if uncommitted_shows { vec![0] } else { vec![] };
        self.filtered[1] = self
            .branches
            .iter()
            .enumerate()
            .filter(|(_, branch)| query.is_empty() || branch.name.to_lowercase().contains(query))
            .map(|(ix, _)| ix)
            .collect();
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
    /// any — the disabled default-branch row has none (§6.3).
    pub fn target_at(&self, section: usize, row: usize) -> Option<ReviewTarget> {
        if section == 0 {
            self.filtered[0].get(row).map(|_| ReviewTarget::WorkingTree)
        } else {
            self.filtered[1].get(row).and_then(|&ix| {
                let branch = &self.branches[ix];
                (!branch.disabled).then(|| ReviewTarget::Branch {
                    branch: branch.name.clone(),
                })
            })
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

    /// A branch row (§6.3): the name, the green `current` tag, and the
    /// base it compares against. The default branch is disabled — the
    /// component renders it muted and suppresses its click; there is
    /// nothing to review against itself.
    fn render_branch_row(&self, ix: IndexPath, muted: gpui_kit::Hsla) -> Option<ListItem> {
        let row_ix = *self.filtered[1].get(ix.row)?;
        let branch = &self.branches[row_ix];
        let name = branch.name.clone();
        let weak = self.weak.clone();
        // The disabled row carries no click: there is nothing to review.
        let target = (!branch.disabled).then(|| ReviewTarget::Branch {
            branch: name.clone(),
        });

        let mut item = ListItem::new(("branch", row_ix))
            .h_8()
            .selected(self.selected == Some((1, ix.row)))
            .disabled(branch.disabled)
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
                    .when(branch.current, |this| {
                        this.child(Tag::color(ColorName::Green).small().child("current"))
                    })
                    .when_some(branch.base.as_ref(), |this, base| {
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
        Some(item)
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
        2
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
        let label = if section == 0 {
            "Uncommitted"
        } else {
            "Branches"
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
        if ix.section == 0 {
            self.render_uncommitted_row(ix.row, muted)
        } else {
            self.render_branch_row(ix, muted)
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
    ) -> ProjectInfo {
        ProjectInfo {
            repo_root: std::path::PathBuf::from("."),
            branches: branches.iter().map(ToString::to_string).collect(),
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
    ) -> PickerDelegate {
        PickerDelegate::new(None, &info(branches, current, default_branch, working_tree))
    }

    #[test]
    fn the_uncommitted_section_hides_with_a_clean_tree() {
        let clean = delegate(&["main"], Some("main"), Some("main"), None);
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
        );
        assert_eq!(dirty.filtered[0], vec![0]);
        assert_eq!(dirty.target_at(0, 0), Some(ReviewTarget::WorkingTree));
    }

    #[test]
    fn the_default_branch_row_is_disabled_and_targetless() {
        let picker = delegate(&["feature", "main"], Some("main"), Some("main"), None);
        // Rows keep the worker's order: `feature` first, `main` second.
        assert_eq!(
            picker.target_at(1, 0),
            Some(ReviewTarget::Branch {
                branch: "feature".to_owned()
            })
        );
        assert_eq!(picker.target_at(1, 1), None, "the base row has no target");

        // Without a resolved base nothing is disabled.
        let baseless = delegate(&["feature", "main"], Some("main"), None, None);
        assert!(baseless.target_at(1, 1).is_some());
    }

    #[test]
    fn the_query_filters_both_sections() {
        let mut picker = delegate(
            &["feature", "fix/parser"],
            Some("feature"),
            Some("main"),
            Some(WorkingTreeStats {
                files: 1,
                added: 0,
                deleted: 0,
            }),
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
        );
        assert_eq!(quiet.working_tree_detail(), "1 file");
    }
}
