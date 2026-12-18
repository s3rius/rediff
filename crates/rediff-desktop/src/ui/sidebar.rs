//! The navigation sidebar: a slim icon rail down the window's left edge —
//! projects list, current project, Settings. The root (`app.rs`) renders
//! it on every page but the diff viewer, which takes the whole window.

use gpui_kit::{
    App, ClickEvent, WeakEntity, Window,
    assets::IconName,
    component::{
        ActiveTheme as _, Disableable as _, Selectable as _, Sizable as _, Size,
        button::{Button, ButtonVariants as _},
        v_flex,
    },
    prelude::*,
    px,
};

use crate::{app::RediffApp, entity};

/// The page the sidebar highlights: whichever of its three destinations
/// the navigation stack currently shows on top.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SidebarPage {
    Projects,
    Project,
    Settings,
}

/// The rail. `active` marks the destination on top of the stack;
/// `project_open` enables the current-project item — with no project open
/// it has nowhere to go.
pub fn render(
    weak: Option<&WeakEntity<RediffApp>>,
    active: SidebarPage,
    project_open: bool,
    cx: &App,
) -> impl IntoElement {
    let border = cx.theme().border;

    // Each item's click handler outlives the builder call on its own —
    // every one gets a handle of its own.
    let weak_projects = weak.cloned();
    let weak_project = weak.cloned();
    let weak_settings = weak.cloned();

    v_flex()
        .h_full()
        .w_24()
        .flex_none()
        .items_center()
        .gap_4()
        // The rail's edge is a hard border: the first item sits off it by
        // about the visual rhythm the inter-item gap produces, not flush.
        .pt_6()
        .border_r_1()
        .border_color(border)
        .child(nav_item(
            "sidebar-projects",
            IconName::List,
            "Projects",
            active == SidebarPage::Projects,
            true,
            move |_, _, cx| {
                entity::with_weak(weak_projects.as_ref(), cx, RediffApp::goto_projects);
            },
        ))
        .child(nav_item(
            "sidebar-project",
            IconName::Folder,
            "Current project",
            active == SidebarPage::Project,
            project_open,
            move |_, _, cx| {
                entity::with_weak(weak_project.as_ref(), cx, RediffApp::goto_project);
            },
        ))
        .child(nav_item(
            "sidebar-settings",
            IconName::Settings,
            "Settings",
            active == SidebarPage::Settings,
            true,
            move |_, _, cx| {
                entity::with_weak(weak_settings.as_ref(), cx, RediffApp::goto_settings);
            },
        ))
}

/// One rail item: an icon button, marked selected while its destination
/// is the page on top. Disabled items keep their tooltip — the reason
/// they cannot be clicked is the tooltip's own wording's subject.
fn nav_item(
    id: &'static str,
    icon: IconName,
    tooltip: &'static str,
    active: bool,
    enabled: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Button {
    Button::new(id)
        .ghost()
        // The size steps are too coarse here — the glyph jumps 16px → 24px
        // between medium and large — so a custom size lands it between:
        // the Button scales its icon slot by 0.75 of its own size.
        .with_size(Size::Size(px(27.)))
        .icon(icon)
        .selected(active)
        .disabled(!enabled)
        .accessibility_label(tooltip)
        .tooltip(tooltip)
        .on_click(on_click)
}
