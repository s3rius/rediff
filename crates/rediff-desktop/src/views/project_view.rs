//! The Project view (§6.3): search input on top, branch list below —
//! local branches only, current one marked, filtered instantly as the
//! search updates.

use gpui_kit::{
    Context, FontWeight, Task, WeakEntity, Window,
    component::{
        Icon, IconName, IndexPath, Sizable as _, h_flex,
        input::Input,
        list::{List, ListDelegate, ListItem, ListState},
        tag::Tag,
        theme::ColorName,
        v_flex,
    },
    div,
    prelude::*,
};

use crate::{entity, screens::project::ProjectScreen};

/// One branch row's data.
struct BranchRow {
    name: String,
    current: bool,
}

/// The branch list's delegate: filtering lives here (`perform_search`),
/// rows carry their own click handler back into the screen.
pub struct BranchListDelegate {
    weak: Option<WeakEntity<ProjectScreen>>,
    branches: Vec<BranchRow>,
    /// Indices into `branches` surviving the current query.
    filtered: Vec<usize>,
    selected: Option<usize>,
}

impl BranchListDelegate {
    pub fn new(
        weak: Option<WeakEntity<ProjectScreen>>,
        branches: &[String],
        current: Option<&str>,
    ) -> Self {
        let mut branches: Vec<BranchRow> = branches
            .iter()
            .map(|name| BranchRow {
                name: name.clone(),
                current: Some(name.as_str()) == current,
            })
            .collect();
        // The checked-out branch leads the list (§6.3): the reviewer starts
        // from where they are, not from alphabetical order.
        if let Some(pos) = branches.iter().position(|row| row.current) {
            let row = branches.remove(pos);
            branches.insert(0, row);
        }
        let filtered: Vec<usize> = (0..branches.len()).collect();
        Self {
            weak,
            branches,
            filtered,
            selected: None,
        }
    }

    /// The branch name at filtered row `row`.
    pub fn branch_at(&self, row: usize) -> Option<String> {
        self.filtered
            .get(row)
            .map(|&ix| self.branches[ix].name.clone())
    }

    /// The screen's handle, set by the screen right after construction —
    /// the list entity exists before the screen entity does.
    pub fn set_weak(&mut self, weak: WeakEntity<ProjectScreen>) {
        self.weak = Some(weak);
    }
}

impl ListDelegate for BranchListDelegate {
    type Item = ListItem;

    /// Instant filtering (§6.3): case-insensitive substring over the
    /// branch names. The selection resets — the old row may be gone.
    fn perform_search(
        &mut self,
        query: &str,
        _window: &mut Window,
        _cx: &mut Context<ListState<Self>>,
    ) -> Task<()> {
        let query = query.to_lowercase();
        self.filtered = self
            .branches
            .iter()
            .enumerate()
            .filter(|(_, branch)| query.is_empty() || branch.name.to_lowercase().contains(&query))
            .map(|(ix, _)| ix)
            .collect();
        self.selected = None;
        Task::ready(())
    }

    fn items_count(&self, _section: usize, _cx: &gpui_kit::App) -> usize {
        self.filtered.len()
    }

    fn render_item(
        &mut self,
        ix: IndexPath,
        _window: &mut Window,
        _cx: &mut Context<ListState<Self>>,
    ) -> Option<ListItem> {
        let row = *self.filtered.get(ix.row)?;
        let branch = &self.branches[row];
        let name = branch.name.clone();
        let current = branch.current;
        let selected = self.selected == Some(row);
        let weak = self.weak.clone();

        Some(
            ListItem::new(("branch", row))
                .h_8()
                .selected(selected)
                .accessibility_label(name.clone())
                .child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .overflow_hidden()
                        // The current branch leads the list; a small green
                        // Tag says it outright (§6.3). The palette color is
                        // explicit, so the chip stays readable in both
                        // themes regardless of semantic-color setup.
                        .child(div().text_ellipsis().child(name.clone()))
                        .when(current, |this| {
                            this.child(Tag::color(ColorName::Green).small().child("current"))
                        }),
                )
                .on_click(move |_, _, cx| {
                    entity::with_weak(weak.as_ref(), cx, |screen, cx| {
                        screen.open_review(&name, cx);
                    });
                }),
        )
    }

    fn set_selected_index(
        &mut self,
        ix: Option<IndexPath>,
        _window: &mut Window,
        _cx: &mut Context<ListState<Self>>,
    ) {
        self.selected = ix.map(|ix| ix.row);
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
