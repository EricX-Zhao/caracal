//! Activity bars — the VSCode-style vertical icon strips on the far left and far
//! right. Each bar is a single column of icon buttons; clicking one toggles
//! which panel occupies that side's single slot. This module owns the
//! *descriptor data* (which panels exist, on which side, with which icon/label)
//! and the *stateless button styling*. The strip assembly + click wiring lives
//! in `workspace.rs` (it needs `cx.listener`).
//!
//! Follow-up (not implemented here): drag-reorder of items across sides, plus
//! persisting the layout.

use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::Sizable;
use gpui_kit::{
    App, Div, InteractiveElement, ParentElement, SharedString, Stateful,
    StatefulInteractiveElement, Styled, div, prelude::FluentBuilder, px,
};

use crate::panels::icons::{AppIcon, icon};
use crate::ui::{UiTokensExt, inset_focus_ring};

/// Which edge bar a panel belongs to.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Left,
    Right,
}

/// Every panel that can be selected from an activity bar. `Sftp` and
/// `Sessions` are backed by real panels; the rest are placeholder
/// [`crate::panels::stub::StubPanel`]s for now.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum PanelId {
    // Left bar
    Sftp,
    Network,
    Security,
    // Right bar
    Sessions,
    History,
    Monitor,
}

impl PanelId {
    /// Stable string used for element ids.
    pub fn key(self) -> &'static str {
        match self {
            PanelId::Sftp => "sftp",
            PanelId::Network => "network",
            PanelId::Security => "security",
            PanelId::Sessions => "sessions",
            PanelId::History => "history",
            PanelId::Monitor => "monitor",
        }
    }

    pub fn side(self) -> Side {
        match self {
            PanelId::Sftp | PanelId::Network | PanelId::Security => Side::Left,
            PanelId::Sessions | PanelId::History | PanelId::Monitor => Side::Right,
        }
    }

    pub fn app_icon(self) -> AppIcon {
        match self {
            PanelId::Sftp => AppIcon::FileExplorer,
            PanelId::Network => AppIcon::Network,
            PanelId::Security => AppIcon::SecurityAuth,
            PanelId::Sessions => AppIcon::Sessions,
            PanelId::History => AppIcon::CommandHistory,
            PanelId::Monitor => AppIcon::ResourceMonitor,
        }
    }

    /// Short label used for tooltip + stub-panel title.
    pub fn label(self) -> SharedString {
        match self {
            PanelId::Sftp => rust_i18n::t!("ActivityBar.file_explorer").into(),
            PanelId::Network => rust_i18n::t!("ActivityBar.network").into(),
            PanelId::Security => rust_i18n::t!("ActivityBar.security").into(),
            PanelId::Sessions => rust_i18n::t!("ActivityBar.sessions").into(),
            PanelId::History => rust_i18n::t!("ActivityBar.command_history").into(),
            PanelId::Monitor => rust_i18n::t!("ActivityBar.resource_monitor").into(),
        }
    }
}

/// The ordered panels shown in one side's activity bar.
pub fn side_items(side: Side) -> &'static [PanelId] {
    match side {
        Side::Left => &[PanelId::Sftp, PanelId::Network, PanelId::Security],
        Side::Right => &[PanelId::Sessions, PanelId::History, PanelId::Monitor],
    }
}

/// A single activity-bar button (icon + active indicator + tooltip). Returns a
/// `Stateful<Div>` so the caller can chain `.on_click(cx.listener(..))`.
pub fn activity_button(pid: PanelId, active: bool, side: Side, cx: &App) -> Stateful<Div> {
    let t = cx.ui();
    let text_color = if active {
        t.colors.text_primary
    } else {
        t.colors.text_tertiary
    };
    let label = pid.label();

    div()
        .id(SharedString::from(format!("activity-{}", pid.key())))
        .relative()
        .flex()
        .items_center()
        .justify_center()
        .w_full()
        .h(px(40.0))
        .text_color(text_color)
        .when(active, |this| this.bg(t.colors.surface_active))
        .hover(|s| s.bg(t.colors.surface_hover).text_color(t.colors.text_primary))
        .focusable()
        .focus_visible(move |style| style.shadow(inset_focus_ring(t.colors.ring)))
        // Active indicator bar on the outer edge (matches nyaterm). The button
        // spans the full 44px strip so this sits clear of the centered icon.
        .when(active, |this| {
            this.child(
                div()
                    .absolute()
                    .top_1()
                    .bottom_1()
                    .w(px(2.0))
                    .rounded_full()
                    .bg(t.colors.primary)
                    .when(matches!(side, Side::Left), |d| d.left_0())
                    .when(matches!(side, Side::Right), |d| d.right_0()),
            )
        })
        .child(icon(pid.app_icon()).large())
        .tooltip(move |window, cx| Tooltip::new(label.clone()).build(window, cx))
}
