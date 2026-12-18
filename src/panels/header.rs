//! Top header bar — an in-app title bar (~40px) with a small brand mark, a
//! centered active-tab title (also the window's draggable region), and — on
//! Linux/Windows — a minimize/maximize/close button cluster (macOS keeps its
//! native traffic-light buttons instead; see `main.rs`'s `TitlebarOptions`).
//! The window itself requests client-side decorations in `main.rs`, which is
//! what makes this row the *only* title bar the user sees.
//!
//! No menu bar: File/Terminal's only real content was Settings and "新建本地
//! 终端" — Settings now has its own icon button at the bottom of the status
//! bar (`workspace.rs`'s `status_bar_icon_button`), and "新建本地终端"
//! has no dedicated entry point anymore (open a local session from the
//! 会话 panel instead).

use gpui_kit::component::StyledExt;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::{
    App, Context, InteractiveElement, IntoElement, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, ParentElement, Render, SharedString, StatefulInteractiveElement, Styled, Window,
    WindowButton, WindowButtonLayout, WindowControlArea, div, linear_color_stop, linear_gradient,
    prelude::FluentBuilder, px,
};

use crate::panels::icons::{AppIcon, icon};
use crate::ui::{UiTokensExt, inset_focus_ring};

const HEADER_HEIGHT: f32 = 40.0;

/// Icon for the maximize/restore button: swaps to the "restore" glyph once
/// the window is already maximized, so the button always reads as "the
/// thing this click will do next".
fn maximize_icon(is_maximized: bool) -> AppIcon {
    if is_maximized {
        AppIcon::WindowRestore
    } else {
        AppIcon::WindowMaximize
    }
}

/// Fallback button layout for platforms/desktops that don't report one via
/// `cx.button_layout()` (Windows always; a Linux DE without
/// `gtk-decoration-layout`): minimize/maximize/close, right-aligned. Doesn't
/// reuse `WindowButtonLayout::linux_default()` because that constructor is
/// `#[cfg(any(target_os = "linux", target_os = "freebsd"))]`-gated in gpui —
/// this needs to compile on Windows too.
fn or_default_layout(layout: Option<WindowButtonLayout>) -> WindowButtonLayout {
    layout.unwrap_or(WindowButtonLayout {
        left: [None, None, None],
        right: [
            Some(WindowButton::Minimize),
            Some(WindowButton::Maximize),
            Some(WindowButton::Close),
        ],
    })
}

/// Tracks whether a press on the header's draggable region should turn into a
/// window move once the pointer actually moves. Starting the move on mouse-down
/// (instead of here, on mouse-move) hands the pointer to the compositor
/// immediately, which swallows the mouse-up that the control buttons need to
/// deliver `on_click` — and also breaks a plain click on the title itself.
struct HeaderDragState {
    should_move: bool,
}

impl Render for HeaderDragState {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

/// One minimize/maximize/close button. macOS never renders this (native
/// traffic-light buttons replace it — see `render_header`'s `is_macos`
/// branch), so this only needs to look right for Linux/Windows conventions.
fn window_control_button(button: WindowButton, is_maximized: bool, cx: &App) -> impl IntoElement {
    let (icon_name, is_close) = match button {
        WindowButton::Minimize => (AppIcon::WindowMinimize, false),
        WindowButton::Maximize => (maximize_icon(is_maximized), false),
        WindowButton::Close => (AppIcon::WindowClose, true),
    };

    let control_area = match button {
        WindowButton::Minimize => WindowControlArea::Min,
        WindowButton::Maximize => WindowControlArea::Max,
        WindowButton::Close => WindowControlArea::Close,
    };
    let t = cx.ui();
    let button_el = div()
        .id(button.id())
        .debug_selector(|| format!("header-{}", button.id()))
        .occlude()
        .window_control_area(control_area)
        .flex()
        .items_center()
        .justify_center()
        .w(px(46.0))
        .h_full()
        .rounded(t.radius.sm)
        .text_color(t.colors.text_secondary)
        .when(is_close, |d| {
            d.hover(|s| s.bg(t.colors.danger).text_color(t.colors.danger_foreground))
        })
        .when(!is_close, |d| {
            d.hover(|s| s.bg(t.colors.surface_hover).text_color(t.colors.text_primary))
        })
        .focusable()
        .focus_visible(move |style| style.shadow(inset_focus_ring(t.colors.ring)))
        .child(icon(icon_name));

    if cfg!(target_os = "windows") {
        // Windows owns caption-button clicks through the WindowControlArea
        // hit test above. That path toggles maximize/restore natively and
        // keeps the Snap Layouts hover behavior intact; a GPUI on_click
        // calling zoom_window() would always SW_MAXIMIZE instead.
        button_el
    } else {
        button_el
            .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                window.prevent_default();
                cx.stop_propagation();
            })
            .on_click(move |_ev, window, cx| {
                cx.stop_propagation();
                match button {
                    WindowButton::Minimize => window.minimize_window(),
                    WindowButton::Maximize => window.zoom_window(),
                    WindowButton::Close => window.remove_window(),
                }
            })
    }
}

/// Renders one side (`layout.left` or `layout.right`) of the button layout —
/// most desktops only populate one side, but this handles both since
/// `cx.button_layout()` can report either.
fn window_control_side(
    slots: [Option<WindowButton>; gpui_kit::MAX_BUTTONS_PER_SIDE],
    is_maximized: bool,
    cx: &App,
) -> impl IntoElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .h_full()
        .children(
            slots
                .into_iter()
                .flatten()
                .map(|button| window_control_button(button, is_maximized, cx)),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::AppContext as _;

    #[test]
    fn maximize_icon_switches_on_maximized_state() {
        assert_eq!(maximize_icon(false), AppIcon::WindowMaximize);
        assert_eq!(maximize_icon(true), AppIcon::WindowRestore);
    }

    #[test]
    fn or_default_layout_passes_through_a_reported_layout() {
        let reported = WindowButtonLayout {
            left: [Some(WindowButton::Close), None, None],
            right: [Some(WindowButton::Minimize), Some(WindowButton::Maximize), None],
        };
        assert_eq!(or_default_layout(Some(reported)), reported);
    }

    #[test]
    fn or_default_layout_falls_back_to_right_aligned_min_max_close() {
        let layout = or_default_layout(None);
        assert_eq!(layout.left, [None, None, None]);
        assert_eq!(
            layout.right,
            [
                Some(WindowButton::Minimize),
                Some(WindowButton::Maximize),
                Some(WindowButton::Close),
            ]
        );
    }

    struct HeaderHost;

    impl Render for HeaderHost {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            render_header(SharedString::from("Caracal"), window, cx)
        }
    }

    /// Press, drift one pixel, release — the way a hand actually clicks.
    /// With the window move started on mouse-down, the compositor grabbed the
    /// pointer and the button never received its click. On Windows the
    /// platform owns caption-button clicks, so this GPUI click path only
    /// applies elsewhere.
    #[cfg(not(target_os = "windows"))]
    #[test]
    fn close_button_click_with_drift_closes_the_window() {
        let mut app = gpui_kit::TestAppContext::single();
        app.update(gpui_kit::init);
        let host = app.new(|_| HeaderHost);
        let window = app.update(|cx| {
            cx.open_window(gpui_kit::WindowOptions::default(), {
                let host = host.clone();
                move |window, cx| {
                    cx.new(|cx| gpui_kit::component::Root::new(host.clone(), window, cx))
                }
            })
        });
        let window = app.foreground_executor().block_test(window).unwrap();
        let mut visual = gpui_kit::VisualTestContext::from_window(window.into(), &app);
        visual.update(|window, cx| {
            window.draw(cx).clear(cx);
        });

        let at = visual
            .debug_bounds("header-close")
            .expect("close button is drawn")
            .center();
        let drift = gpui_kit::point(at.x + px(1.0), at.y);
        visual.simulate_mouse_down(at, MouseButton::Left, gpui_kit::Modifiers::default());
        visual.simulate_mouse_move(
            drift,
            Some(MouseButton::Left),
            gpui_kit::Modifiers::default(),
        );
        visual.simulate_mouse_up(drift, MouseButton::Left, gpui_kit::Modifiers::default());
        visual.run_until_parked();

        assert!(visual.windows().is_empty(), "close button should close its window");
    }
}

/// Build the header row. `active_title` is the focused terminal's title (or
/// "Caracal" when nothing is focused).
pub fn render_header(
    active_title: SharedString,
    window: &mut Window,
    cx: &mut App,
) -> impl IntoElement + use<> {
    // macOS keeps its native traffic-light buttons (positioned via
    // `TitlebarOptions.traffic_light_position` in `main.rs`) instead of a
    // hand-drawn cluster — that's the platform convention, and gpui_macos
    // already implements the OS-level plumbing for it.
    let is_macos = cfg!(target_os = "macos");
    let layout = or_default_layout(cx.button_layout());
    let drag_state = window.use_state(cx, |_, _| HeaderDragState { should_move: false });

    let left_count = layout.left.iter().flatten().count() as f32;
    let right_count = layout.right.iter().flatten().count() as f32;
    // Keep the title truly window-centered regardless of how wide the
    // left/right control clusters are by reserving the larger side's width
    // symmetrically.
    let side_reserve = if is_macos {
        px(110.0)
    } else {
        let left_width = left_count * 46.0 + 30.0 + 16.0;
        let right_width = right_count * 46.0 + 16.0;
        px(left_width.max(right_width))
    };

    let (left_controls, right_controls) = if is_macos {
        (None, None)
    } else {
        let is_maximized = window.is_maximized();
        (
            Some(window_control_side(layout.left, is_maximized, cx).into_any_element()),
            Some(window_control_side(layout.right, is_maximized, cx).into_any_element()),
        )
    };

    let on_drag_down = window.listener_for(
        &drag_state,
        |state, ev: &MouseDownEvent, window, cx| {
            if ev.click_count == 2 {
                state.should_move = false;
                if cfg!(target_os = "macos") {
                    window.titlebar_double_click();
                } else if !cfg!(target_os = "windows") {
                    // Windows' native HTCAPTION handling already toggles
                    // maximize/restore on a caption double-click.
                    window.zoom_window();
                }
            } else {
                state.should_move = !window.default_prevented();
            }
            if cfg!(target_os = "windows") {
                // Windows' caption move loop swallows the mouse-up, so a
                // text selection started on press would otherwise trail the
                // pointer after the move ends.
                gpui_kit::component::GlobalState::suppress_text_selection(cx);
            }
        },
    );
    let on_drag_move = window.listener_for(
        &drag_state,
        |state, ev: &MouseMoveEvent, window, cx| {
            if ev.pressed_button != Some(MouseButton::Left) {
                state.should_move = false;
                return;
            }
            if state.should_move {
                state.should_move = false;
                gpui_kit::base::TextSelection::end(window, cx);
                cx.stop_active_drag(window);
                window.start_window_move();
            }
        },
    );
    let on_drag_up = window.listener_for(
        &drag_state,
        |state: &mut HeaderDragState,
         _: &MouseUpEvent,
         _: &mut Window,
         _: &mut Context<HeaderDragState>| {
            state.should_move = false;
        },
    );
    let on_drag_down_out = window.listener_for(
        &drag_state,
        |state: &mut HeaderDragState,
         _: &MouseDownEvent,
         _: &mut Window,
         _: &mut Context<HeaderDragState>| {
            state.should_move = false;
        },
    );

    let t = cx.ui();
    let header_bg = linear_gradient(
        180.0,
        linear_color_stop(t.colors.surface_2, 0.0),
        linear_color_stop(t.colors.surface_1, 1.0),
    );

    div()
        .relative()
        .h(px(HEADER_HEIGHT))
        .w_full()
        .bg(header_bg)
        .border_b_1()
        .border_color(t.colors.hairline)
        // Full-width drag region underneath the overlay row: empty header
        // space drags the window / double-clicks to maximize, while the
        // brand/control hitboxes layered above keep their own clicks. The
        // move starts on mouse-move, not mouse-down (see `HeaderDragState`).
        .child(
            div()
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .when(cfg!(target_os = "windows"), |d| {
                    // Windows custom titlebar dragging is caption hit-testing:
                    // `start_window_move` is a no-op there. Control buttons
                    // are `.occlude()`d so they win over this full-size hitbox.
                    d.window_control_area(WindowControlArea::Drag)
                })
                .on_mouse_down(MouseButton::Left, on_drag_down)
                .on_mouse_move(on_drag_move)
                .on_mouse_up(MouseButton::Left, on_drag_up)
                .on_mouse_down_out(on_drag_down_out)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_center()
                        .w_full()
                        .min_w(px(0.0))
                        .px(side_reserve)
                        .text_size(t.text.xs)
                        .font_medium()
                        .text_color(t.colors.text_secondary)
                        .child(
                            div()
                                .min_w(px(0.0))
                                .overflow_hidden()
                                .text_ellipsis()
                                .child(active_title),
                        ),
                ),
        )
        // Overlay row: left controls + brand on the left, window controls
        // on the right. Plain divs have no hitbox, so clicks on the empty
        // middle fall through to the drag region underneath.
        .child(
            div()
                .absolute()
                .inset_0()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .px(t.space.sm)
                .when(is_macos, |d| d.pl(px(78.0)))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .flex_shrink_0()
                        .children(left_controls)
                        // Brand mark (no menu — see the module doc comment)
                        .child(
                            div()
                                .id("header-brand")
                                .occlude()
                                .flex_shrink_0()
                                .text_color(t.colors.primary)
                                .child(icon(AppIcon::Terminal))
                                .tooltip(|window, cx| {
                                    Tooltip::new(SharedString::from(rust_i18n::t!(
                                        "Header.brand_tooltip"
                                    )))
                                    .build(window, cx)
                                }),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .flex_shrink_0()
                        .children(right_controls),
                ),
        )
}
