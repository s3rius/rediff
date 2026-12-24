//! The list row: the shape every sidebar row and list line rides — one
//! writing, every surface. A row stands rounded at the sidebar's
//! padding; while it carries a click it points and washes on hover, and
//! while it stands selected it wears the active wash — the hover then
//! keeps it, so a selected row never flickers under the pointer. A row
//! without a click stands still: the quiet lines and the inert rows.

use std::rc::Rc;

use gpui_kit::{
    AnyElement, App, ClickEvent, ElementId, IntoElement, ParentElement, RenderOnce, SharedString,
    StatefulInteractiveElement as _, Window,
    component::{ActiveTheme as _, tooltip::Tooltip, v_flex},
    prelude::*,
};

/// The row's click handler, type-erased: the row owns it, the caller
/// hands it over anonymously — the same shape gpui-component's own
/// Button rides.
type ClickHandler = Rc<dyn Fn(&ClickEvent, &mut Window, &mut App)>;

/// One row of a list: the review sidebar's rows, the checks' rows, the
/// reviews and comments lists — every line that stands in a column and
/// may carry a click.
///
/// The row owns its identity (`.id`) and its test selector
/// (`.debug_selector`); the click rides as an owned handler, so a row
/// built in a render outlives it.
#[derive(IntoElement)]
pub struct Row {
    id: ElementId,
    debug_selector: Option<String>,
    selected: bool,
    tooltip: Option<SharedString>,
    on_click: Option<ClickHandler>,
    children: Vec<AnyElement>,
}

impl Row {
    /// A row standing at `id` — the domain key the row's identity rides.
    pub fn new(id: impl Into<ElementId>) -> Self {
        Self {
            id: id.into(),
            debug_selector: None,
            selected: false,
            tooltip: None,
            on_click: None,
            children: Vec::new(),
        }
    }

    /// The key the row's bounds stand under in the test harness.
    pub fn debug_selector(mut self, selector: impl Into<String>) -> Self {
        self.debug_selector = Some(selector.into());
        self
    }

    /// Mark the row selected: it wears the active wash, and its hover
    /// keeps the wash instead of dropping to the hover tint.
    pub const fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    /// The row's tooltip, in its plain words.
    pub fn tooltip(mut self, tooltip: impl Into<SharedString>) -> Self {
        self.tooltip = Some(tooltip.into());
        self
    }

    /// The row's click: with one, the row points and washes on hover;
    /// without one, it stands still.
    pub fn on_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_click = Some(Rc::new(handler));
        self
    }
}

impl ParentElement for Row {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.children.extend(elements);
    }
}

impl RenderOnce for Row {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        let hover = cx.theme().list_hover;
        let active = cx.theme().list_active;
        let selected = self.selected;
        let mut row = v_flex()
            .id(self.id)
            .min_w_0()
            .px_2()
            .py_1()
            .rounded(cx.theme().radius);
        row = row.when_some(self.debug_selector, |row, selector| {
            row.debug_selector(move || selector)
        });
        if selected {
            row = row.bg(active);
        }
        row = row.when_some(self.tooltip, |row, tooltip| {
            row.tooltip(move |_, cx| cx.new(|_| Tooltip::new(tooltip.clone())).into())
        });
        if let Some(on_click) = self.on_click {
            row = row
                .cursor_pointer()
                .hover(move |this| this.bg(if selected { active } else { hover }))
                .on_click(move |event, window, cx| on_click(event, window, cx));
        }
        row.children(self.children)
    }
}
