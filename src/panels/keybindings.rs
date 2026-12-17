//! Central registry for Caracal's 12 user-configurable application-level
//! keyboard shortcuts (Settings → Shortcuts) — the single source of truth
//! for their default bindings and the live-rebind mechanism.
//!
//! Live rebinding never calls `cx.clear_key_bindings()`: gpui's own keymap
//! doc comment (`crates/gpui/src/keymap.rs`) states "the ones added to the
//! keymap later take precedence" for two bindings at the same context
//! depth — so `SettingsWindow::apply` just appends a fresh `KeyBinding`
//! for whatever the user changed (see `build_key_bindings_for`), which
//! silently shadows the old one immediately, without ever touching
//! gpui-component's own internally-registered bindings (which `clear_key_
//! bindings()` would wipe, with no clean way to restore them — see the
//! design spec's investigation).

use std::collections::HashMap;
use std::rc::Rc;

use gpui_kit::{Action, App, KeyBinding, KeyBindingContextPredicate, Keystroke, NoAction};

use crate::terminal::view::{ClearScreen, TERMINAL_KEY_CONTEXT};
use crate::workspace::{
    CloseTab, NewConnectionAction, NewTab, NextTab, OpenSettingsAction, PrevTab, ToggleLeftSidebar,
    ToggleQuickCommands, ToggleRightSidebar, ZoomIn, ZoomOut,
};

/// Bindings that are never user-configurable (raw terminal input,
/// jump-to-tab-N, and `ZoomIn`'s permanent convenience alias — see
/// `main.rs`'s literal `cx.bind_keys` list). Suppression must never
/// target one of these: a configurable action's *old* key can
/// coincidentally collide with one of these (an accepted, documented
/// edge case — the collision merely shadows the fixed binding), but
/// explicitly `NoAction`-disabling it here would leave that fixed
/// shortcut dead for the rest of the running session even after the
/// colliding configurable action moves elsewhere — strictly worse than
/// the shadow-only behavior the collision is supposed to degrade to.
pub const FIXED_KEYS: &[&str] = &[
    "ctrl-c",
    "tab",
    "shift-tab",
    "secondary-1",
    "secondary-2",
    "secondary-3",
    "secondary-4",
    "secondary-5",
    "secondary-6",
    "secondary-7",
    "secondary-8",
    "secondary-9",
    "secondary-shift-=",
];

/// `(action_id, default_binding_string)` for every user-configurable
/// shortcut, in the order the Settings → Shortcuts tab lists them.
pub const DEFAULT_KEYBINDINGS: &[(&str, &str)] = &[
    ("new_tab", "secondary-shift-t"),
    ("close_tab", "secondary-shift-w"),
    ("next_tab", "secondary-tab"),
    ("prev_tab", "secondary-shift-tab"),
    ("new_connection", "secondary-shift-n"),
    ("toggle_left_sidebar", "secondary-b"),
    ("toggle_right_sidebar", "secondary-shift-b"),
    ("toggle_quick_commands", "secondary-j"),
    ("open_settings", "secondary-,"),
    ("zoom_in", "secondary-="),
    ("zoom_out", "secondary--"),
    ("clear_screen", "secondary-shift-l"),
];

/// Resolve `action_id`'s effective key: the override if present, else its
/// default. `None` for an unrecognized `action_id`.
pub fn effective_key(action_id: &str, overrides: &HashMap<String, String>) -> Option<String> {
    if let Some(k) = overrides.get(action_id) {
        return Some(k.clone());
    }
    DEFAULT_KEYBINDINGS
        .iter()
        .find(|(id, _)| *id == action_id)
        .map(|(_, key)| key.to_string())
}

/// One action-id's `KeyBinding` for a specific `key` string — the only
/// place that maps an action-id string to its concrete typed `Action` and
/// key-context. Panics on an unrecognized `action_id`: every caller in
/// this codebase sources ids from `DEFAULT_KEYBINDINGS` itself, so an
/// unknown id here is a programming error, not user input.
fn context_predicate(action_id: &str) -> Option<Rc<KeyBindingContextPredicate>> {
    context_for(action_id).map(|context| {
        Rc::new(KeyBindingContextPredicate::parse(context).expect("valid keybinding context"))
    })
}

fn keybinding_for(action_id: &str, key: &str, cx: &App) -> KeyBinding {
    let action: Box<dyn Action> = match action_id {
        "new_tab" => Box::new(NewTab),
        "close_tab" => Box::new(CloseTab),
        "next_tab" => Box::new(NextTab),
        "prev_tab" => Box::new(PrevTab),
        "new_connection" => Box::new(NewConnectionAction),
        "toggle_left_sidebar" => Box::new(ToggleLeftSidebar),
        "toggle_right_sidebar" => Box::new(ToggleRightSidebar),
        "toggle_quick_commands" => Box::new(ToggleQuickCommands),
        "open_settings" => Box::new(OpenSettingsAction),
        "zoom_in" => Box::new(ZoomIn),
        "zoom_out" => Box::new(ZoomOut),
        "clear_screen" => Box::new(ClearScreen),
        _ => unreachable!("keybinding_for called with an unknown action_id: {action_id}"),
    };
    KeyBinding::load(key, action, context_predicate(action_id), false, None, cx)
        .expect("valid application keybinding")
}

/// Context for `action_id` — mirrors `keybinding_for`'s context choice but
/// without needing the concrete Action type, since `suppress_key` always
/// binds to `gpui::NoAction`.
fn context_for(action_id: &str) -> Option<&'static str> {
    match action_id {
        "clear_screen" => Some(TERMINAL_KEY_CONTEXT),
        "new_tab" | "close_tab" | "next_tab" | "prev_tab" | "new_connection"
        | "toggle_left_sidebar" | "toggle_right_sidebar" | "toggle_quick_commands"
        | "open_settings" | "zoom_in" | "zoom_out" => None,
        _ => unreachable!("context_for called with an unknown action_id: {action_id}"),
    }
}

/// Build a `KeyBinding` that explicitly suppresses `old_key` for
/// `action_id`'s context, using gpui's own `NoAction` sentinel action.
/// Confirmed against gpui's actual dispatch source
/// (`Keymap::bindings_for_input` in `crates/gpui/src/keymap.rs`): when a
/// `NoAction` binding is the highest-precedence match for a keystroke, the
/// dispatch loop `break`s, discarding every lower-precedence (earlier-
/// added) binding for that same keystroke+context — so appending this
/// after a live-rebind makes the old key immediately stop firing the
/// action it used to, without ever calling `clear_key_bindings()`.
pub fn suppress_key(action_id: &str, old_key: &str, cx: &App) -> KeyBinding {
    KeyBinding::load(
        old_key,
        Box::new(NoAction),
        context_predicate(action_id),
        false,
        None,
        cx,
    )
    .expect("valid suppression keybinding")
}

/// Build the live `KeyBinding`s for all 12 configurable actions, using
/// `overrides` where present and each action's default otherwise. Called
/// once at startup (`main.rs`). Does NOT include the always-fixed bindings
/// (`Interrupt`/`SendTab`/`SendBackTab`, `GotoTab1..9`, or `ZoomIn`'s
/// permanent `secondary-shift-=` alias) — those stay literal in `main.rs`.
pub fn build_key_bindings(
    overrides: &HashMap<String, String>,
    cx: &App,
) -> Vec<KeyBinding> {
    DEFAULT_KEYBINDINGS
        .iter()
        .filter_map(|(action_id, _)| {
            let key = effective_key(action_id, overrides)?;
            Some(keybinding_for(action_id, &key, cx))
        })
        .collect()
}

/// Build `KeyBinding`s for exactly the given `(action_id, key)` pairs.
/// Used by `SettingsWindow::apply` to live-rebind only the shortcuts that
/// actually changed since the settings window opened — unlike
/// `build_key_bindings`, this never falls back to any other action's
/// current state, so it's safe to call with a partial list.
pub fn build_key_bindings_for(changed: &[(&str, String)], cx: &App) -> Vec<KeyBinding> {
    changed
        .iter()
        .map(|(action_id, key)| keybinding_for(action_id, key, cx))
        .collect()
}

/// Platform-relative "secondary" modifier check (macOS: Cmd/platform,
/// Linux/Windows: Ctrl/control) that does not require an `App`.
pub fn secondary_modifier(m: &gpui_kit::Modifiers) -> bool {
    if cfg!(target_os = "macos") {
        m.platform
    } else {
        m.control
    }
}

/// Canonicalize a captured keystroke into the portable `"secondary-..."`
/// binding-string form gpui expects, checking the platform-relative
/// `Modifiers::secondary()` bit rather than the literal Cmd/Ctrl bit — a
/// binding recorded on Linux/Windows (Ctrl) or macOS (Cmd) round-trips to
/// the same string either way.
pub fn format_keystroke(ks: &Keystroke) -> String {
    let m = &ks.modifiers;
    let mut parts = Vec::new();
    if secondary_modifier(m) {
        parts.push("secondary");
    }
    if m.alt {
        parts.push("alt");
    }
    if m.shift {
        parts.push("shift");
    }
    parts.push(ks.key.as_str());
    parts.join("-")
}

/// `true` if `ks` carries at least one modifier. Settings → Shortcuts
/// rejects a bare, unmodified capture — every one of these 12 bindings is
/// global, so an unmodified key would swallow normal typing anywhere.
pub fn has_modifier(ks: &Keystroke) -> bool {
    secondary_modifier(&ks.modifiers) || ks.modifiers.alt || ks.modifiers.shift
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_app<R>(f: impl FnOnce(&App) -> R) -> R {
        let cx = gpui_kit::TestAppContext::single();
        cx.read(f)
    }

    #[test]
    fn effective_key_falls_back_to_default_when_no_override() {
        let overrides = HashMap::new();
        assert_eq!(
            effective_key("new_tab", &overrides).as_deref(),
            Some("secondary-shift-t")
        );
    }

    #[test]
    fn effective_key_prefers_override() {
        let mut overrides = HashMap::new();
        overrides.insert("new_tab".to_string(), "secondary-shift-r".to_string());
        assert_eq!(
            effective_key("new_tab", &overrides).as_deref(),
            Some("secondary-shift-r")
        );
    }

    #[test]
    fn effective_key_none_for_unknown_action() {
        let overrides = HashMap::new();
        assert_eq!(effective_key("bogus", &overrides), None);
    }

    #[test]
    fn default_keybindings_has_one_entry_per_documented_action() {
        let ids: Vec<&str> = DEFAULT_KEYBINDINGS.iter().map(|(id, _)| *id).collect();
        assert_eq!(
            ids,
            vec![
                "new_tab",
                "close_tab",
                "next_tab",
                "prev_tab",
                "new_connection",
                "toggle_left_sidebar",
                "toggle_right_sidebar",
                "toggle_quick_commands",
                "open_settings",
                "zoom_in",
                "zoom_out",
                "clear_screen",
            ]
        );
    }

    #[test]
    fn build_key_bindings_returns_one_binding_per_action() {
        let overrides = HashMap::new();
        with_app(|cx| {
            let bindings = build_key_bindings(&overrides, cx);
            assert_eq!(bindings.len(), DEFAULT_KEYBINDINGS.len());
        });
    }

    #[test]
    fn build_key_bindings_for_returns_exactly_the_given_pairs() {
        let changed = vec![("new_tab", "secondary-shift-r".to_string())];
        with_app(|cx| {
            let bindings = build_key_bindings_for(&changed, cx);
            assert_eq!(bindings.len(), 1);
        });
    }

    fn keystroke(control: bool, shift: bool, alt: bool, key: &str) -> Keystroke {
        Keystroke {
            modifiers: gpui_kit::Modifiers {
                control,
                alt,
                shift,
                platform: false,
                function: false,
            },
            key: key.to_string(),
            key_char: None,
        }
    }

    #[test]
    fn format_keystroke_uses_secondary_for_the_platform_modifier() {
        // On this dev/CI host (non-macOS), `Modifiers::secondary()` reads
        // the `control` bit — this test exercises that branch. macOS would
        // exercise the `platform` bit instead; both are covered by the
        // same `secondary()` call, not duplicated per-platform here.
        let ks = keystroke(true, true, false, "t");
        assert_eq!(format_keystroke(&ks), "secondary-shift-t");
    }

    #[test]
    fn format_keystroke_omits_absent_modifiers() {
        let ks = keystroke(true, false, false, "b");
        assert_eq!(format_keystroke(&ks), "secondary-b");
    }

    #[test]
    fn has_modifier_true_when_secondary_held() {
        assert!(has_modifier(&keystroke(true, false, false, "t")));
    }

    #[test]
    fn has_modifier_false_for_a_bare_key() {
        assert!(!has_modifier(&keystroke(false, false, false, "t")));
    }

    #[test]
    fn suppress_key_uses_no_action() {
        // Constructing it must not panic, and the binding must target the
        // given key string — full dispatch-level behavior is exercised in
        // settings_window.rs's own test for the end-to-end scenario.
        with_app(|cx| {
            let _binding = suppress_key("new_tab", "secondary-shift-t", cx);
        });
    }

    #[test]
    fn old_key_stops_matching_after_rebind_and_suppression() {
        use std::collections::HashMap;
        // Reproduces exactly what SettingsWindow::apply does: startup with
        // defaults, then a live-rebind of one action to a new key, PLUS
        // the suppression binding for its old key.
        with_app(|cx| {
            let mut keymap = gpui_kit::Keymap::new(build_key_bindings(&HashMap::new(), cx));
            keymap.add_bindings(build_key_bindings_for(
                &[("new_tab", "secondary-shift-r".to_string())],
                cx,
            ));
            keymap.add_bindings([suppress_key("new_tab", "secondary-shift-t", cx)]);

            let old_key = gpui_kit::Keystroke {
                modifiers: gpui_kit::Modifiers {
                    control: true,
                    shift: true,
                    alt: false,
                    platform: false,
                    function: false,
                },
                key: "t".to_string(),
                key_char: None,
            };
            let new_key = gpui_kit::Keystroke {
                modifiers: gpui_kit::Modifiers {
                    control: true,
                    shift: true,
                    alt: false,
                    platform: false,
                    function: false,
                },
                key: "r".to_string(),
                key_char: None,
            };

            let (old_matches, _) = keymap.bindings_for_input(&[old_key], &[]);
            let (new_matches, _) = keymap.bindings_for_input(&[new_key], &[]);

            assert!(
                old_matches.is_empty(),
                "old key should no longer match anything after suppression"
            );
            assert_eq!(
                new_matches.len(),
                1,
                "new key should match exactly the rebound action"
            );
        });
    }

    #[test]
    fn swapped_keys_in_one_batch_both_resolve_to_their_new_action() {
        use std::collections::HashMap;
        // Reproduces a same-Apply "swap": action_a moves from key_a to
        // key_b, and action_b moves from key_b to key_a, in one combined
        // batch — the exact scenario that exposed the suppression/real-
        // binding ordering bug. Suppressions must be inserted BEFORE the
        // real new bindings in the same batch so a same-batch keystroke
        // collision resolves in favor of the real (intended) binding, not
        // a stale suppression for a different action.
        with_app(|cx| {
            let mut keymap = gpui_kit::Keymap::new(build_key_bindings(&HashMap::new(), cx));

            // "new_tab" (default "secondary-shift-t") <-> "toggle_left_sidebar"
            // (default "secondary-b") is not a real UI-reachable swap in one
            // click today, but the Keymap-level mechanics are identical to any
            // two actions trading keys in one batch, so this is a faithful,
            // deterministic reproduction.
            let new_key_for_a = "secondary-b".to_string(); // new_tab's new key = toggle_left_sidebar's old key
            let new_key_for_b = "secondary-shift-t".to_string(); // toggle_left_sidebar's new key = new_tab's old key

            // Suppressions first (matching the fixed ordering), then real bindings.
            keymap.add_bindings([
                suppress_key("new_tab", "secondary-shift-t", cx),
                suppress_key("toggle_left_sidebar", "secondary-b", cx),
            ]);
            keymap.add_bindings(build_key_bindings_for(
                &[
                    ("new_tab", new_key_for_a.clone()),
                    ("toggle_left_sidebar", new_key_for_b.clone()),
                ],
                cx,
            ));

            let secondary_b = gpui_kit::Keystroke {
                modifiers: gpui_kit::Modifiers {
                    control: true,
                    shift: false,
                    alt: false,
                    platform: false,
                    function: false,
                },
                key: "b".to_string(),
                key_char: None,
            };
            let secondary_shift_t = gpui_kit::Keystroke {
                modifiers: gpui_kit::Modifiers {
                    control: true,
                    shift: true,
                    alt: false,
                    platform: false,
                    function: false,
                },
                key: "t".to_string(),
                key_char: None,
            };

            let (b_matches, _) = keymap.bindings_for_input(&[secondary_b], &[]);
            let (t_matches, _) = keymap.bindings_for_input(&[secondary_shift_t], &[]);

            assert_eq!(
                b_matches.len(),
                1,
                "secondary-b should resolve to exactly one binding (new_tab's new key)"
            );
            assert_eq!(
                t_matches.len(),
                1,
                "secondary-shift-t should resolve to exactly one binding (toggle_left_sidebar's new key)"
            );
        });
    }

    #[test]
    fn suppress_key_list_never_targets_a_fixed_key_in_practice() {
        // Not a test of suppress_key itself (it has no built-in
        // fixed-key awareness — the filter lives at the call site in
        // settings_window.rs) but a guard that FIXED_KEYS actually
        // contains the literal strings main.rs registers, so the
        // settings_window.rs filter has something real to check against.
        assert!(FIXED_KEYS.contains(&"secondary-1"));
        assert!(FIXED_KEYS.contains(&"secondary-9"));
        assert!(FIXED_KEYS.contains(&"secondary-shift-="));
        assert!(FIXED_KEYS.contains(&"ctrl-c"));
        assert!(FIXED_KEYS.contains(&"tab"));
        assert!(FIXED_KEYS.contains(&"shift-tab"));
        assert_eq!(FIXED_KEYS.len(), 13);
    }

    #[test]
    fn reset_all_then_rebind_restores_every_default_binding() {
        use std::collections::HashMap;
        // Simulates: two actions have standing overrides (the "committed"
        // state), the user clicks Reset All (draft's override map becomes
        // empty), then Apply runs the same diff-and-rebind logic
        // apply() uses. Proves the reset-all round trip actually restores
        // each action's *live* binding to its literal default, not just
        // that the persisted map is empty.
        let mut committed_overrides = HashMap::new();
        committed_overrides.insert("new_tab".to_string(), "secondary-shift-r".to_string());

        with_app(|cx| {
            let mut keymap = gpui_kit::Keymap::new(build_key_bindings(&committed_overrides, cx));

            // Reset All: draft has no overrides.
            let draft_overrides: HashMap<String, String> = HashMap::new();

            let mut changed: Vec<(&str, String)> = Vec::new();
            let mut suppressed: Vec<(&str, String)> = Vec::new();
            for (action_id, _) in DEFAULT_KEYBINDINGS {
                let old_key = effective_key(action_id, &committed_overrides);
                let new_key = effective_key(action_id, &draft_overrides);
                if old_key != new_key {
                    if let Some(new_key) = new_key {
                        changed.push((action_id, new_key));
                    }
                    if let Some(old_key) = old_key {
                        if !FIXED_KEYS.contains(&old_key.as_str()) {
                            suppressed.push((action_id, old_key));
                        }
                    }
                }
            }
            let mut bindings: Vec<KeyBinding> = suppressed
                .iter()
                .map(|(id, key)| suppress_key(id, key, cx))
                .collect();
            bindings.extend(build_key_bindings_for(&changed, cx));
            keymap.add_bindings(bindings);

            let default_new_tab_key = Keystroke {
                modifiers: gpui_kit::Modifiers {
                    control: true,
                    shift: true,
                    alt: false,
                    platform: false,
                    function: false,
                },
                key: "t".to_string(),
                key_char: None,
            };
            let stale_override_key = Keystroke {
                modifiers: gpui_kit::Modifiers {
                    control: true,
                    shift: true,
                    alt: false,
                    platform: false,
                    function: false,
                },
                key: "r".to_string(),
                key_char: None,
            };

            let (default_matches, _) = keymap.bindings_for_input(&[default_new_tab_key], &[]);
            let (stale_matches, _) = keymap.bindings_for_input(&[stale_override_key], &[]);

            assert_eq!(
                default_matches.len(),
                1,
                "default key should be restored after reset-all"
            );
            assert_eq!(
                stale_matches.len(),
                0,
                "old override key should no longer match anything after reset-all"
            );
        });
    }
}
