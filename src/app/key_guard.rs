//! App-wide guard for GPUI's native key-up activation of focused controls.
//!
//! GPUI 0.2.2 fires a focused stateful element's `on_click` handlers on an
//! Enter/Space key-up without checking that the matching key-down happened on
//! that same element. If focus moves while the key is held (Tab, click, modal
//! open, window deactivation, view switch), releasing the key would activate
//! the newly focused control. [`AeroApp`](super::AeroApp) installs this guard
//! at the app root: a key-up activation is allowed through only when a fresh,
//! non-repeated key-down for the same key was observed on the same focused
//! control, with no intervening focus change, overlay change, window
//! deactivation, pointer press or other key-down.

use std::collections::HashSet;

/// Overlay surfaces whose open/closed transition invalidates a pending
/// keyboard activation. Opening a dialog or menu must never let the key that
/// opened it (or was already held) activate a control inside it on release.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct OverlayState {
    pub(crate) modal_open: bool,
    pub(crate) rail_dialog_open: bool,
    pub(crate) workspace_menu_open: bool,
    pub(crate) action_panel_open: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum ActivationKey {
    Enter,
    Space,
}

fn activation_key(key: &str) -> Option<ActivationKey> {
    match key {
        "enter" => Some(ActivationKey::Enter),
        "space" => Some(ActivationKey::Space),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Candidate<F> {
    key: ActivationKey,
    focus: F,
    modified: bool,
}

/// Tracks activation key-downs and validates their key-ups against the current
/// focus, window activation and overlay state. `F` is the focused control's
/// identity (a GPUI `FocusId` in the app; a plain integer in unit tests).
pub(crate) struct KeyActivationGuard<F: Clone + Eq> {
    candidate: Option<Candidate<F>>,
    down: HashSet<ActivationKey>,
    repeated: HashSet<ActivationKey>,
    focus: Option<F>,
    active: bool,
    overlay: OverlayState,
}

impl<F: Clone + Eq> KeyActivationGuard<F> {
    pub(crate) fn new() -> Self {
        Self {
            candidate: None,
            down: HashSet::new(),
            repeated: HashSet::new(),
            focus: None,
            active: false,
            overlay: OverlayState::default(),
        }
    }

    /// Synchronize with focus, window activation and overlay transitions that
    /// happened since the previous key event or frame. Any transition
    /// invalidates a pending activation. Physical key state is deliberately
    /// kept across deactivation: the matching release may be delivered
    /// elsewhere, so a later repeat or the first post-reactivation key-down
    /// must still be treated as the held key until a release drains it.
    pub(crate) fn observe_state(&mut self, focus: Option<F>, active: bool, overlay: OverlayState) {
        self.observe_state_ref(focus.as_ref(), active, overlay);
    }

    fn observe_state_ref(&mut self, focus: Option<&F>, active: bool, overlay: OverlayState) {
        if self.focus.as_ref() != focus {
            self.focus = focus.cloned();
            self.candidate = None;
        }
        self.observe_active(active);
        if self.overlay != overlay {
            self.overlay = overlay;
            self.candidate = None;
        }
    }

    fn observe_active(&mut self, active: bool) {
        if self.active == active {
            return;
        }
        self.active = active;
        self.candidate = None;
    }

    /// Called for every key-down before GPUI resolves bindings or dispatches
    /// key listeners. A second key-down while the same activation key is
    /// already down is a repeat (X11 reports repeats as fresh key-downs, while
    /// macOS/Wayland also set `is_held`); both paths invalidate activation
    /// until the key is released.
    pub(crate) fn on_key_down(
        &mut self,
        key: &str,
        modified: bool,
        focus: Option<F>,
        active: bool,
        overlay: OverlayState,
    ) {
        self.observe_state_ref(focus.as_ref(), active, overlay);
        if !active {
            // Key events should not reach an inactive window, but if one does
            // it can never authorize: remember the key until its release.
            self.candidate = None;
            if let Some(key) = activation_key(key) {
                self.repeated.insert(key);
            }
            return;
        }
        let Some(key) = activation_key(key) else {
            // Any other key-down (Tab, a shortcut, a typed character) means
            // this is no longer a pure press-and-release of a focused control.
            self.candidate = None;
            return;
        };
        if self.down.contains(&key) {
            self.repeated.insert(key);
            self.candidate = None;
        } else {
            self.down.insert(key);
            self.candidate = if self.repeated.contains(&key) {
                None
            } else {
                focus.map(|focus| Candidate {
                    key,
                    focus,
                    modified,
                })
            };
        }
    }

    /// Called from the root capture key-down listener with GPUI's `is_held`
    /// repeat flag. Interceptors do not receive `is_held`, so this catches
    /// repeats on platforms that flag them in addition to duplicate key-downs.
    pub(crate) fn on_key_down_held(&mut self, key: &str) {
        if let Some(key) = activation_key(key) {
            self.repeated.insert(key);
            self.candidate = None;
        }
    }

    /// Pointer presses change focus and can activate the control directly;
    /// a held activation key must not also fire on release.
    pub(crate) fn reset_pointer(&mut self) {
        self.candidate = None;
    }

    /// Platform window activation changed (initially and on focus loss/gain).
    pub(crate) fn on_window_activation(&mut self, active: bool) {
        self.observe_active(active);
    }

    /// Validate an activation key-up. Returns `true` when GPUI's native
    /// key-up activation and any bubbling key-up listener may proceed, and
    /// `false` when the caller must prevent default and stop propagation.
    pub(crate) fn on_key_up(
        &mut self,
        key: &str,
        modified: bool,
        focus: Option<F>,
        active: bool,
        overlay: OverlayState,
    ) -> bool {
        self.observe_state_ref(focus.as_ref(), active, overlay);
        let Some(key) = activation_key(key) else {
            return true;
        };
        let was_down = self.down.remove(&key);
        let was_repeated = self.repeated.remove(&key);
        let candidate = self.candidate.take();
        if !active || !was_down || was_repeated {
            return false;
        }
        matches!(
            (candidate, focus),
            (Some(candidate), Some(focus))
                if candidate.key == key
                    && candidate.focus == focus
                    && candidate.modified == modified
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{KeyActivationGuard, OverlayState};

    const A: u32 = 1;
    const B: u32 = 2;

    fn fresh() -> KeyActivationGuard<u32> {
        let mut guard = KeyActivationGuard::new();
        guard.observe_state(Some(A), true, OverlayState::default());
        guard
    }

    fn down(guard: &mut KeyActivationGuard<u32>, key: &str, focus: u32) {
        guard.on_key_down(key, false, Some(focus), true, OverlayState::default());
    }

    fn up(guard: &mut KeyActivationGuard<u32>, key: &str, focus: u32) -> bool {
        guard.on_key_up(key, false, Some(focus), true, OverlayState::default())
    }

    #[test]
    fn matching_fresh_enter_and_space_activate_once_on_the_same_focus() {
        for key in ["enter", "space"] {
            let mut guard = fresh();
            down(&mut guard, key, A);
            assert!(up(&mut guard, key, A), "{key} should activate once");
            // A duplicate/missed-key-down release never activates again.
            assert!(!up(&mut guard, key, A));
            // A later deliberate press works again.
            down(&mut guard, key, A);
            assert!(up(&mut guard, key, A));
        }
    }

    #[test]
    fn key_up_without_matching_key_down_or_focus_is_suppressed() {
        let mut guard = fresh();
        assert!(!up(&mut guard, "space", A));
        assert!(!up(&mut guard, "enter", A));
        guard.on_key_down("space", false, None, true, OverlayState::default());
        assert!(!guard.on_key_up("space", false, None, true, OverlayState::default()));
        let mut guard = fresh();
        guard.on_key_down("enter", false, None, true, OverlayState::default());
        assert!(!up(&mut guard, "enter", A));
    }

    #[test]
    fn tab_or_focus_switch_suppresses_held_key_release() {
        let mut guard = fresh();
        down(&mut guard, "space", A);
        // Tab is another key-down and also moves focus.
        down(&mut guard, "tab", A);
        guard.observe_state(Some(B), true, OverlayState::default());
        assert!(!up(&mut guard, "space", B));

        // Even if the Tab focus move has not rendered yet, the key-down
        // already invalidated the pending activation on the original focus.
        let mut guard = fresh();
        down(&mut guard, "enter", A);
        down(&mut guard, "tab", A);
        assert!(!up(&mut guard, "enter", A));

        // Non-activation key-ups themselves remain untouched.
        assert!(up(&mut guard, "tab", A));
    }

    #[test]
    fn focus_switching_away_and_back_never_rearms_a_held_key() {
        let mut guard = fresh();
        down(&mut guard, "space", A);
        guard.observe_state(Some(B), true, OverlayState::default());
        guard.observe_state(Some(A), true, OverlayState::default());
        assert!(!up(&mut guard, "space", A));
        down(&mut guard, "space", A);
        assert!(up(&mut guard, "space", A));
    }

    #[test]
    fn direct_focus_switch_and_blur_suppress_held_release() {
        // A focus transition with no intervening Tab key-down (for example a
        // programmatic focus move or pointer-driven focus) still invalidates.
        let mut guard = fresh();
        down(&mut guard, "space", A);
        guard.observe_state(Some(B), true, OverlayState::default());
        assert!(!up(&mut guard, "space", B));
        down(&mut guard, "space", B);
        assert!(up(&mut guard, "space", B));

        // Blurring to no focused control suppresses the release, and regaining
        // focus on the original control does not re-arm the held key.
        let mut guard = fresh();
        down(&mut guard, "enter", A);
        guard.observe_state(None, true, OverlayState::default());
        assert!(!guard.on_key_up("enter", false, None, true, OverlayState::default()));
        let mut guard = fresh();
        down(&mut guard, "enter", A);
        guard.observe_state(None, true, OverlayState::default());
        guard.observe_state(Some(A), true, OverlayState::default());
        assert!(!up(&mut guard, "enter", A));
        down(&mut guard, "enter", A);
        assert!(up(&mut guard, "enter", A));
    }

    #[test]
    fn unrelated_keydown_between_press_and_release_invalidates() {
        let mut guard = fresh();
        down(&mut guard, "space", A);
        down(&mut guard, "a", A);
        assert!(!up(&mut guard, "space", A));
        // The next fresh Space press and release still activates normally.
        down(&mut guard, "space", A);
        assert!(up(&mut guard, "space", A));
    }

    #[test]
    fn repeats_invalidate_and_stay_invalid_across_focus_changes() {
        // X11 reports repeats as another key-down without a key-up; the
        // second down is treated as a repeat and never creates a candidate.
        let mut guard = fresh();
        down(&mut guard, "space", A);
        down(&mut guard, "space", A);
        down(&mut guard, "space", A);
        assert!(!up(&mut guard, "space", A));
        down(&mut guard, "space", A);
        assert!(up(&mut guard, "space", A));

        // A focus change invalidates the candidate but does not forget that
        // the key is still physically down; its repeats stay non-activating.
        let mut guard = fresh();
        down(&mut guard, "enter", A);
        guard.observe_state(Some(B), true, OverlayState::default());
        down(&mut guard, "enter", B);
        guard.observe_state(Some(A), true, OverlayState::default());
        down(&mut guard, "enter", A);
        assert!(!up(&mut guard, "enter", A));
        down(&mut guard, "enter", A);
        assert!(up(&mut guard, "enter", A));
    }

    #[test]
    fn held_flag_from_gpui_repeat_blocks_activation() {
        let mut guard = fresh();
        down(&mut guard, "space", A);
        guard.on_key_down_held("space");
        assert!(!up(&mut guard, "space", A));

        // A repeated key-down delivered with `is_held` (Wayland/macOS) cannot
        // activate on release, even across deactivation/reactivation.
        let mut guard = fresh();
        down(&mut guard, "space", A);
        guard.on_window_activation(false);
        guard.on_window_activation(true);
        down(&mut guard, "space", A);
        guard.on_key_down_held("space");
        assert!(!up(&mut guard, "space", A));
        down(&mut guard, "space", A);
        assert!(up(&mut guard, "space", A));
    }

    #[test]
    fn window_deactivation_suppresses_release_and_next_fresh_press_works() {
        let mut guard = fresh();
        down(&mut guard, "space", A);
        guard.on_window_activation(false);
        assert!(!up(&mut guard, "space", A));
        guard.on_window_activation(true);
        // Release that was missed while inactive also cannot activate.
        assert!(!up(&mut guard, "space", A));
        down(&mut guard, "space", A);
        assert!(up(&mut guard, "space", A));

        let mut guard = fresh();
        down(&mut guard, "enter", A);
        guard.observe_state(Some(A), false, OverlayState::default());
        assert!(!up(&mut guard, "enter", A));
    }

    #[test]
    fn repeat_or_missed_release_after_deactivation_never_activates() {
        // X11 reports auto-repeat as another plain key-down without a key-up.
        // If the window deactivated while the key was held, a repeat after
        // reactivation must stay a repeat, not look like a fresh press.
        let mut guard = fresh();
        down(&mut guard, "space", A);
        guard.on_window_activation(false);
        guard.on_window_activation(true);
        guard.on_key_down("space", false, Some(A), true, OverlayState::default());
        assert!(!up(&mut guard, "space", A));
        // The release drained the held state; the next deliberate press works.
        down(&mut guard, "space", A);
        assert!(up(&mut guard, "space", A));

        // The release can be missed entirely while inactive. The first
        // post-reactivation press/release is conservatively swallowed, then
        // the following fresh press works again instead of wedging.
        let mut guard = fresh();
        down(&mut guard, "enter", A);
        guard.on_window_activation(false);
        guard.on_window_activation(true);
        down(&mut guard, "enter", A);
        assert!(!up(&mut guard, "enter", A));
        down(&mut guard, "enter", A);
        assert!(up(&mut guard, "enter", A));
    }

    #[test]
    fn modal_or_panel_transition_invalidates_pending_activation() {
        let transitions = [
            OverlayState {
                modal_open: true,
                ..OverlayState::default()
            },
            OverlayState {
                rail_dialog_open: true,
                ..OverlayState::default()
            },
            OverlayState {
                workspace_menu_open: true,
                ..OverlayState::default()
            },
            OverlayState {
                action_panel_open: true,
                ..OverlayState::default()
            },
        ];
        for overlay in transitions {
            let mut guard = fresh();
            down(&mut guard, "enter", A);
            guard.observe_state(Some(A), true, overlay);
            assert!(!guard.on_key_up("enter", false, Some(A), true, overlay));
            // The new surface's own focused control can still be activated
            // by a fresh press.
            guard.on_key_down("enter", false, Some(B), true, overlay);
            assert!(guard.on_key_up("enter", false, Some(B), true, overlay));
        }
    }

    #[test]
    fn pointer_press_invalidates_a_held_activation_key() {
        let mut guard = fresh();
        down(&mut guard, "space", A);
        guard.reset_pointer();
        assert!(!up(&mut guard, "space", A));
        down(&mut guard, "space", A);
        assert!(up(&mut guard, "space", A));
    }

    #[test]
    fn modifier_state_must_match_between_down_and_up() {
        let mut guard = fresh();
        guard.on_key_down("enter", false, Some(A), true, OverlayState::default());
        assert!(!guard.on_key_up("enter", true, Some(A), true, OverlayState::default()));

        let mut guard = fresh();
        guard.on_key_down("enter", true, Some(A), true, OverlayState::default());
        assert!(guard.on_key_up("enter", true, Some(A), true, OverlayState::default()));
    }

    #[test]
    fn non_activation_key_ups_stay_unfiltered() {
        let mut guard = fresh();
        assert!(up(&mut guard, "a", A));
        assert!(up(&mut guard, "tab", A));
        assert!(up(&mut guard, "escape", A));
    }
}
