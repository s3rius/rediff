//! The Project view (§6.3): search input on top, branch list below —
//! local branches only, current one marked, filtered instantly as the
//! search updates.

use gpui_kit::{
    Context, Entity, FontWeight, Subscription, Task, WeakEntity, Window, div, prelude::*,
    component::{
        Icon, IconName, IndexPath, Sizable as _, h_flex,
        input::{Input, InputState},
        list::{List, ListDelegate, ListState, ListItem},
        tag::Tag,
        theme::ColorName,
        v_flex,
    },
};

use crate::app::RediffApp;

/// The project screen's state: everything the branch list needs.
pub struct ProjectState {
    pub folder: std::path::PathBuf,
    pub repo_root: std::path::PathBuf,
    pub search: Entity<InputState>,
    pub list: Entity<ListState<BranchListDelegate>>,
    /// Subscriptions die with the state they belong to.
    pub _subs: Vec<Subscription>,
}

/// One branch row's data.
struct BranchRow {
    name: String,
    current: bool,
}

/// The branch list's delegate: filtering lives here (`perform_search`),
/// rows carry their own click handler back into the app.
pub struct BranchListDelegate {
    weak: Option<WeakEntity<RediffApp>>,
    branches: Vec<BranchRow>,
    /// Indices into `branches` surviving the current query.
    filtered: Vec<usize>,
    selected: Option<usize>,
}

impl BranchListDelegate {
    pub fn new(weak: Option<WeakEntity<RediffApp>>, branches: &[String], current: Option<&str>) -> Self {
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
        self.filtered.get(row).map(|&ix| self.branches[ix].name.clone())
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
                    if let Some(app) = weak.as_ref().and_then(gpui_kit::WeakEntity::upgrade) {
                        app.update(cx, |app, cx| app.review_branch(name.clone(), cx));
                    }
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

pub fn render(app: &RediffApp) -> impl IntoElement {
    let Some(project) = app.project.as_ref() else {
        // Should not happen: the Project screen is only reached with a
        // project loaded. Show nothing rather than panic.
        return div();
    };
    let search = project.search.clone();
    let list = project.list.clone();
    let folder_name = project
        .folder
        .file_name().map_or_else(|| project.folder.to_string_lossy().to_string(), |name| name.to_string_lossy().to_string());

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
                .child(div().text_lg().font_weight(FontWeight::MEDIUM).text_ellipsis().child(folder_name)),
        )
        .child(div().flex_none().child(Input::new(&search).cleanable(true)))
        .child(div().flex_1().min_h_0().overflow_hidden().child(List::new(&list)))
}