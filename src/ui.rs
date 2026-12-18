//! App-level semantic design tokens shared by Caracal's own chrome and panels.
//!
//! `gpui-component` themes expose a semantic snapshot
//! (`Theme::semantic_tokens`), but the app's surfaces need a slightly richer
//! role vocabulary than the component library's legacy fields: an elevation
//! ladder (`surface_0..2`), text hierarchy, hairline dividers, and table
//! chrome colors. Deriving them here keeps every panel on the same tokens and
//! makes light/dark themes behave consistently without hard-coding colors.

use std::sync::{Arc, LazyLock};

use gpui_kit::{
    App, BoxShadow, Div, FontFeatures, Hsla, IntoElement, ParentElement, Pixels, SharedString,
    Styled, div, point, px, prelude::FluentBuilder,
};
use gpui_kit::component::{ActiveTheme as _, StyledExt as _};

/// Snapshot of the active theme's design tokens. All fields are `Copy` so it
/// can be captured freely by render closures without extra cloning.
#[derive(Clone, Copy, Debug)]
#[allow(dead_code)]
pub struct UiTokens {
    pub colors: UiColors,
    pub space: UiSpacing,
    pub radius: UiRadius,
    pub text: UiTextSizes,
}

#[derive(Clone, Copy, Debug)]
#[allow(dead_code)]
pub struct UiColors {
    pub background: Hsla,
    pub foreground: Hsla,
    pub primary: Hsla,
    pub primary_foreground: Hsla,
    pub secondary: Hsla,
    pub secondary_foreground: Hsla,
    pub muted: Hsla,
    pub muted_foreground: Hsla,
    pub accent: Hsla,
    pub accent_foreground: Hsla,
    pub danger: Hsla,
    pub danger_foreground: Hsla,
    pub warning: Hsla,
    pub success: Hsla,
    pub border: Hsla,
    pub ring: Hsla,
    pub selection: Hsla,
    /// Deepest surface: terminal/content background.
    pub surface_0: Hsla,
    /// Side panels and toolbars.
    pub surface_1: Hsla,
    /// Window chrome (header, tab strip, status bar).
    pub surface_2: Hsla,
    /// Raised cards/forms.
    pub surface_raised: Hsla,
    pub surface_hover: Hsla,
    pub surface_active: Hsla,
    /// Low-contrast divider between panels.
    pub hairline: Hsla,
    pub text_primary: Hsla,
    pub text_secondary: Hsla,
    pub text_tertiary: Hsla,
    pub table_head: Hsla,
    pub table_row_border: Hsla,
}

#[derive(Clone, Copy, Debug)]
#[allow(dead_code)]
pub struct UiSpacing {
    pub xxs: Pixels,
    pub xs: Pixels,
    pub sm: Pixels,
    pub md: Pixels,
    pub lg: Pixels,
    pub xl: Pixels,
    pub xxl: Pixels,
}

#[derive(Clone, Copy, Debug)]
#[allow(dead_code)]
pub struct UiRadius {
    pub sm: Pixels,
    pub md: Pixels,
    pub lg: Pixels,
    pub full: Pixels,
}

#[derive(Clone, Copy, Debug)]
#[allow(dead_code)]
pub struct UiTextSizes {
    pub xs: Pixels,
    pub sm: Pixels,
    pub md: Pixels,
    pub lg: Pixels,
}

impl UiTokens {
    pub fn from_theme(theme: &gpui_kit::component::Theme) -> Self {
        let semantic = theme.semantic_tokens();
        let c = semantic.colors;
        let bg = c.background;
        let fg = c.foreground;

        // Elevation ladder derived from the theme's background/foreground so
        // both light and dark palettes get sensible surface steps.
        let surface_0 = bg;
        let surface_1 = bg.blend(fg.opacity(0.025));
        let surface_2 = bg.blend(fg.opacity(0.05));
        let surface_raised = bg.blend(fg.opacity(0.08));
        let surface_hover = bg.blend(fg.opacity(0.07));
        let surface_active = bg.blend(c.primary.opacity(0.16));
        let hairline = c.border.opacity(0.65);

        Self {
            colors: UiColors {
                background: bg,
                foreground: fg,
                primary: c.primary,
                primary_foreground: c.primary_foreground,
                secondary: c.secondary,
                secondary_foreground: c.secondary_foreground,
                muted: c.muted,
                muted_foreground: c.muted_foreground,
                accent: c.accent,
                accent_foreground: c.accent_foreground,
                danger: c.destructive,
                danger_foreground: c.destructive_foreground,
                warning: theme.warning,
                success: theme.success,
                border: c.border,
                ring: c.ring,
                selection: c.selection,
                surface_0,
                surface_1,
                surface_2,
                surface_raised,
                surface_hover,
                surface_active,
                hairline,
                text_primary: fg,
                text_secondary: fg.opacity(0.76),
                text_tertiary: fg.opacity(0.52),
                table_head: bg.blend(fg.opacity(0.04)),
                table_row_border: c.border.opacity(0.5),
            },
            space: UiSpacing {
                xxs: semantic.spacing.xxs,
                xs: semantic.spacing.xs,
                sm: semantic.spacing.sm,
                md: semantic.spacing.md,
                lg: semantic.spacing.lg,
                xl: semantic.spacing.xl,
                xxl: semantic.spacing.xxl,
            },
            radius: UiRadius {
                sm: semantic.radius.sm,
                md: semantic.radius.md,
                lg: semantic.radius.lg,
                full: semantic.radius.full,
            },
            text: UiTextSizes {
                xs: semantic.typography.xs.size,
                sm: semantic.typography.sm.size,
                md: semantic.typography.md.size,
                lg: semantic.typography.lg.size,
            },
        }
    }
}

/// Convenience accessor: `cx.ui()` on `App`/`Context`.
pub trait UiTokensExt {
    fn ui(&self) -> UiTokens;
}

impl UiTokensExt for App {
    fn ui(&self) -> UiTokens {
        UiTokens::from_theme(self.theme())
    }
}

impl crate::terminal::model::TerminalPalette {
    /// Derive the terminal palette from the active gpui-component theme so
    /// the terminal background/foreground/ANSI colors follow Light/Dark.
    pub fn from_theme(theme: &gpui_kit::component::Theme) -> Self {
        let c = &theme.colors;
        let ansi = [
            c.background.blend(c.foreground.opacity(0.12)),
            c.red,
            c.green,
            c.yellow,
            c.blue,
            c.magenta,
            c.cyan,
            c.foreground,
            c.muted_foreground,
            c.red_light,
            c.green_light,
            c.yellow_light,
            c.blue_light,
            c.magenta_light,
            c.cyan_light,
            c.foreground,
        ];
        Self {
            foreground: c.foreground,
            background: c.background,
            cursor: c.caret,
            selection: c.selection,
            ansi,
        }
    }
}

/// Re-derive the terminal palette from the active theme and store it as a
/// GPUI global. Call after any theme change, then repaint windows.
pub fn refresh_terminal_palette(cx: &mut App) {
    let palette = crate::terminal::model::TerminalPalette::from_theme(cx.theme());
    cx.set_global(palette);
}

/// Tabular figures for counters, cursor positions, sizes, and transfer rates so
/// changing digits don't shift the layout.
pub fn tabular_nums() -> FontFeatures {
    static TABULAR: LazyLock<FontFeatures> =
        LazyLock::new(|| FontFeatures(Arc::new(vec![("tnum".to_string(), 1)])));
    TABULAR.clone()
}

/// Inset 2px focus ring matching gpui-component's tab focus treatment, so
/// custom controls show the same keyboard-focus affordance as built-in ones.
pub fn inset_focus_ring(color: Hsla) -> Vec<BoxShadow> {
    vec![BoxShadow {
        color,
        offset: point(px(0.0), px(0.0)),
        blur_radius: px(0.0),
        spread_radius: px(2.0),
        inset: true,
    }]
}

/// Shared empty-state block: a soft icon tile, a short title, and an optional
/// hint line. Callers can append an action button by chaining `.child(..)` on
/// the returned element.
pub fn empty_state(
    icon: impl IntoElement,
    title: impl Into<SharedString>,
    hint: Option<SharedString>,
    cx: &App,
) -> Div {
    let t = cx.ui();
    div()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(t.space.sm)
        .size_full()
        .px(t.space.lg)
        .py(t.space.lg)
        .child(
            div()
                .flex()
                .items_center()
                .justify_center()
                .size(px(40.0))
                .rounded(t.radius.lg)
                .bg(t.colors.surface_2)
                .border_1()
                .border_color(t.colors.hairline)
                .text_color(t.colors.text_tertiary)
                .child(icon),
        )
        .child(
            div()
                .text_size(t.text.sm)
                .font_medium()
                .text_color(t.colors.text_secondary)
                .child(title.into()),
        )
        .when_some(hint, |d, hint| {
            d.child(
                div()
                    .max_w(px(260.0))
                    .text_center()
                    .text_size(t.text.xs)
                    .text_color(t.colors.text_tertiary)
                    .child(hint),
            )
        })
}
