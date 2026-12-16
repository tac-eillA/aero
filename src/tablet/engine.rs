//! Pure tablet-v2 pointer state machine.
//!
//! This module has no GPUI or Wayland dependencies: it turns the ordered
//! events of a `zwp_tablet_tool_v2` (grouped into protocol frames by the
//! caller) into a small, deterministic stream of pointer transitions that the
//! platform glue can dispatch as ordinary GPUI mouse events.
//!
//! Design rules enforced here:
//!
//! * **Tip press and release are edge events, not state diffs.** A quick tap
//!   whose `down` and `up` arrive in the same protocol frame still produces a
//!   `Down` followed by an `Up`, at the same coordinates if the pen did not
//!   move. Consecutive taps at identical coordinates produce distinct pairs.
//! * **Pressure is real or explicitly absent.** Pressure-capable tools report
//!   `raw / 65535`, including an initial `0.0` on press. Only tools that did
//!   not advertise the pressure capability get the full-pressure default of
//!   `1.0` used for mouse-like drawing.
//! * **Hover never presses.** Hovering only emits `Move` with
//!   `pressed_button: None`; buttons are emitted only from tip/button edges.
//! * **Only the exact target surface is tracked.** `proximity_in` on another
//!   surface puts the tool in an inert state until it enters the target.
//! * **Duplicate and stale events are ignored.** A repeated `down` while the
//!   tip is already down, a repeated button `pressed`, a release for something
//!   not pressed, or motion/pressure after `proximity_out` cannot create
//!   phantom presses or releases.
//! * **Leaving always releases.** `proximity_out`, tool/tablet removal,
//!   connection loss and surface transitions release any held logical buttons
//!   that were already delivered before exiting. Forced losses discard queued
//!   operations from an incomplete protocol frame instead of replaying them as
//!   real untimed clicks; only already-dispatched contacts get synthetic
//!   cleanup releases. A protocol frame that ends in proximity loss or a
//!   tool/surface change also discards queued contacts/releases before they
//!   reach the window, even when the compositor synthesized a release edge in
//!   that same frame (up + proximity_out + frame fails closed).
//! * **One active press at a time.** While one tool holds a button, events
//!   from other tools are ignored so two tools cannot interleave conflicting
//!   press/release/move streams.
//! * **Eraser maps to the secondary (right) button.** The eraser tip and the
//!   lower stylus barrel button (`BTN_STYLUS`) synthesize `Right`, which the
//!   editor already treats as the eraser. The upper barrel button
//!   (`BTN_STYLUS2`) synthesizes `Middle` (pan in Draw mode).

use std::collections::HashMap;

/// Stable per-connection identifier for a tablet tool.
pub type ToolId = u64;

pub const TOOL_TYPE_PEN: u32 = 0x140;
pub const TOOL_TYPE_ERASER: u32 = 0x141;
pub const TOOL_TYPE_BRUSH: u32 = 0x142;
pub const TOOL_TYPE_PENCIL: u32 = 0x143;
pub const TOOL_TYPE_AIRBRUSH: u32 = 0x144;
pub const TOOL_TYPE_FINGER: u32 = 0x145;
pub const TOOL_TYPE_MOUSE: u32 = 0x146;
pub const TOOL_TYPE_LENS: u32 = 0x147;

pub const CAPABILITY_TILT: u32 = 1;
pub const CAPABILITY_PRESSURE: u32 = 2;

/// Linux input event codes for stylus barrel buttons.
pub const BTN_STYLUS: u32 = 0x14b;
pub const BTN_STYLUS2: u32 = 0x14c;

/// Full pressure used only for tools that did not advertise pressure support.
pub const DEFAULT_NON_PRESSURE_PRESSURE: f32 = 1.0;

/// Mouse buttons synthesized by the tablet adapter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Button {
    Left,
    Right,
    Middle,
}

impl Button {
    fn index(self) -> usize {
        match self {
            Button::Left => 0,
            Button::Right => 1,
            Button::Middle => 2,
        }
    }
}

/// A pointer transition ready to be dispatched on the foreground thread.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PointerEvent {
    Move {
        x: f64,
        y: f64,
        pressure: f32,
        pressed_button: Option<Button>,
        /// Native Wayland frame timestamp in milliseconds, unwrapped to a
        /// monotonic timeline. `None` for synthetic/forced events that were
        /// not produced by a protocol frame.
        time_ms: Option<u64>,
        /// True only for engine-synthesized cleanup events (forced release or
        /// interruption) that were not produced by a real protocol edge.
        synthetic: bool,
    },
    Down {
        x: f64,
        y: f64,
        pressure: f32,
        button: Button,
        time_ms: Option<u64>,
        synthetic: bool,
    },
    Up {
        x: f64,
        y: f64,
        pressure: f32,
        button: Button,
        time_ms: Option<u64>,
        synthetic: bool,
    },
    Exit {
        x: f64,
        y: f64,
        time_ms: Option<u64>,
        synthetic: bool,
    },
}

impl PointerEvent {
    /// Pressure reported to the UI while this event is being dispatched.
    /// `None` only for surface exits, which are not pen samples.
    pub fn pressure(&self) -> Option<f32> {
        match self {
            PointerEvent::Move { pressure, .. }
            | PointerEvent::Down { pressure, .. }
            | PointerEvent::Up { pressure, .. } => Some(*pressure),
            PointerEvent::Exit { .. } => None,
        }
    }

    /// Monotonic native frame timestamp in milliseconds, when this event came
    /// from a protocol frame. Used by the capture gesture so pairing and tap
    /// timing reflect wire events rather than foreground dispatch delays.
    pub fn time_ms(&self) -> Option<u64> {
        match self {
            PointerEvent::Move { time_ms, .. }
            | PointerEvent::Down { time_ms, .. }
            | PointerEvent::Up { time_ms, .. }
            | PointerEvent::Exit { time_ms, .. } => *time_ms,
        }
    }

    /// True when the engine synthesized this event to force a clean release or
    /// surface exit rather than forwarding a real protocol frame edge. Forced
    /// events are always untimed (`time_ms() == None`) and must never complete
    /// a timed gesture such as the double-tap capture.
    pub fn is_synthetic(&self) -> bool {
        match self {
            PointerEvent::Move { synthetic, .. }
            | PointerEvent::Down { synthetic, .. }
            | PointerEvent::Up { synthetic, .. }
            | PointerEvent::Exit { synthetic, .. } => *synthetic,
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum FrameOp {
    Down {
        button: Button,
        x: f64,
        y: f64,
        pressure: f32,
    },
    Up {
        button: Button,
        x: f64,
        y: f64,
        pressure: f32,
        synthetic: bool,
    },
    Leave {
        x: f64,
        y: f64,
        pressure: f32,
        synthetic: bool,
    },
}

#[derive(Clone, Debug)]
struct Tool {
    tool_type: Option<u32>,
    pressure_capable: bool,

    // Protocol (physical) state for the current proximity.
    in_proximity: bool,
    on_target: bool,
    tablet: Option<u64>,
    surface: Option<u64>,
    has_pos: bool,
    x: f64,
    y: f64,
    raw_pressure: Option<u32>,
    tilt_x: f64,
    tilt_y: f64,
    tip_down: bool,
    buttons_down: Vec<u32>,
    /// Logical-button reference counts (`Left`, `Right`, `Middle`) for the
    /// buttons currently held according to protocol state.
    counts: [u8; 3],
    /// Logical buttons in press order, used to release deterministically.
    active_order: Vec<Button>,
    /// Ordered press/release/leave edges recorded since the last frame. This
    /// is transactional: only a real protocol frame may deliver these as real
    /// input. Forced losses and surface transitions discard any incomplete
    /// batch instead of flushing it (see `cancel_pending_and_release_delivered`).
    pending: Vec<FrameOp>,

    // State already handed to the window.
    delivered_pressed: [bool; 3],
    delivered_stack: Vec<Button>,
    delivered_on_surface: bool,
    last_pos: Option<(f64, f64)>,
    last_pressure: Option<f32>,
}

impl Default for Tool {
    fn default() -> Self {
        Self {
            tool_type: None,
            pressure_capable: false,
            in_proximity: false,
            on_target: false,
            tablet: None,
            surface: None,
            has_pos: false,
            x: 0.0,
            y: 0.0,
            raw_pressure: None,
            tilt_x: 0.0,
            tilt_y: 0.0,
            tip_down: false,
            buttons_down: Vec::new(),
            counts: [0; 3],
            active_order: Vec::new(),
            pending: Vec::new(),
            delivered_pressed: [false; 3],
            delivered_stack: Vec::new(),
            delivered_on_surface: false,
            last_pos: None,
            last_pressure: None,
        }
    }
}

impl Tool {
    fn is_stylus(&self) -> bool {
        match self.tool_type {
            // Unknown type (should not happen after `done`; be permissive and
            // treat it like a pen rather than dropping real input).
            None => true,
            Some(
                TOOL_TYPE_PEN | TOOL_TYPE_ERASER | TOOL_TYPE_BRUSH | TOOL_TYPE_PENCIL
                | TOOL_TYPE_AIRBRUSH,
            ) => true,
            // Regular wl_pointer already delivers mice, touchscreens and
            // lens tools; synthesizing them here would double-deliver.
            Some(TOOL_TYPE_FINGER | TOOL_TYPE_MOUSE | TOOL_TYPE_LENS) => false,
            Some(_) => false,
        }
    }

    fn tip_button(&self) -> Button {
        if self.tool_type == Some(TOOL_TYPE_ERASER) {
            Button::Right
        } else {
            Button::Left
        }
    }

    fn effective_pressure(&self) -> f32 {
        if self.pressure_capable {
            self.raw_pressure
                .map(|raw| (raw.min(65535) as f32 / 65535.0).clamp(0.0, 1.0))
                .unwrap_or(0.0)
        } else {
            DEFAULT_NON_PRESSURE_PRESSURE
        }
    }

    fn any_count_held(&self) -> bool {
        self.counts.iter().any(|c| *c > 0)
    }

    fn current_delivered_button(&self) -> Option<Button> {
        if self.delivered_stack.is_empty() {
            return None;
        }
        let tip = self.tip_button();
        if self.delivered_stack.contains(&tip) {
            Some(tip)
        } else {
            self.delivered_stack.last().copied()
        }
    }

    /// Adjust a logical button's reference count, recording a press or
    /// release edge only when the count crosses zero.
    fn adjust_logical_button(&mut self, button: Button, delta: i8) {
        let idx = button.index();
        let old = self.counts[idx];
        let new = if delta > 0 {
            old.saturating_add(1)
        } else {
            old.saturating_sub(1)
        };
        if old == new {
            return;
        }
        self.counts[idx] = new;
        let (x, y, pressure) = (self.x, self.y, self.effective_pressure());
        if old == 0 {
            self.active_order.push(button);
            self.pending.push(FrameOp::Down {
                button,
                x,
                y,
                pressure,
            });
        } else if new == 0 {
            self.active_order.retain(|b| *b != button);
            self.pending.push(FrameOp::Up {
                button,
                x,
                y,
                pressure,
                synthetic: false,
            });
        }
    }

    /// Convert every still-held logical button into a release edge at the
    /// current position. Used when proximity ends without explicit releases.
    fn force_release_held(&mut self) {
        let (x, y, pressure) = (self.x, self.y, self.effective_pressure());
        while let Some(button) = self.active_order.pop() {
            let idx = button.index();
            if self.counts[idx] == 0 {
                continue;
            }
            self.counts[idx] = 0;
            self.pending.push(FrameOp::Up {
                button,
                x,
                y,
                pressure,
                synthetic: true,
            });
        }
        self.counts = [0; 3];
        self.tip_down = false;
        self.buttons_down.clear();
    }

    /// Discard transient per-proximity state without producing pointer events.
    fn reset_proximity_fields(&mut self) {
        self.has_pos = false;
        self.x = 0.0;
        self.y = 0.0;
        self.raw_pressure = None;
        self.tilt_x = 0.0;
        self.tilt_y = 0.0;
        self.tip_down = false;
        self.buttons_down.clear();
        self.counts = [0; 3];
        self.active_order.clear();
    }
}

fn side_button_to_mouse(code: u32) -> Option<Button> {
    match code {
        BTN_STYLUS => Some(Button::Right),
        BTN_STYLUS2 => Some(Button::Middle),
        _ => None,
    }
}

/// Extends the compositor's 32-bit millisecond frame timestamps into a
/// monotonic 64-bit timeline. Duplicate and backwards timestamps (stale or
/// out-of-order frames) keep the last trusted time instead of wrapping forward
/// by ~49 days or rewinding the clock.
#[derive(Clone, Debug, Default)]
struct FrameClock {
    last_raw: Option<u32>,
    unwrapped_ms: u64,
}

impl FrameClock {
    fn observe(&mut self, raw_ms: u32) -> u64 {
        match self.last_raw {
            None => {
                self.last_raw = Some(raw_ms);
                self.unwrapped_ms = u64::from(raw_ms);
            }
            Some(previous) => {
                // Signed wrapping difference handles both the 32-bit wrap
                // (0xffff_fff0 -> 0x0000_0020 = +48 ms) and detects stale or
                // backwards frames (negative delta).
                let delta = raw_ms.wrapping_sub(previous) as i32;
                if delta > 0 {
                    self.unwrapped_ms = self.unwrapped_ms.saturating_add(delta as u64);
                    self.last_raw = Some(raw_ms);
                }
            }
        }
        self.unwrapped_ms
    }
}

/// Processes tablet tool events for one target surface.
pub struct Engine {
    target_surface: u64,
    tools: HashMap<ToolId, Tool>,
    active_tool: Option<ToolId>,
    out: Vec<PointerEvent>,
    clock: FrameClock,
    current_time_ms: Option<u64>,
}

impl Engine {
    pub fn new(target_surface: u64) -> Self {
        Self {
            target_surface,
            tools: HashMap::new(),
            active_tool: None,
            out: Vec::new(),
            clock: FrameClock::default(),
            current_time_ms: None,
        }
    }

    /// Take all pointer transitions produced since the last call.
    pub fn drain(&mut self) -> Vec<PointerEvent> {
        std::mem::take(&mut self.out)
    }

    fn blocked(&self, tool: ToolId) -> bool {
        self.active_tool.is_some_and(|active| active != tool)
    }

    fn clear_active_if_released(&mut self, tool: ToolId) {
        let released = self.tools.get(&tool).is_none_or(|t| !t.any_count_held());
        if released && self.active_tool == Some(tool) {
            self.active_tool = None;
        }
    }

    pub fn tool_added(&mut self, tool: ToolId) {
        self.tools.entry(tool).or_default();
    }

    pub fn tool_type(&mut self, tool: ToolId, tool_type: u32) {
        if let Some(t) = self.tools.get_mut(&tool) {
            t.tool_type = Some(tool_type);
        }
    }

    pub fn tool_capability(&mut self, tool: ToolId, capability: u32) {
        if let Some(t) = self.tools.get_mut(&tool)
            && capability == CAPABILITY_PRESSURE
        {
            t.pressure_capable = true;
        }
    }

    pub fn tool_done(&mut self, _tool: ToolId) {}

    pub fn tool_proximity_in(&mut self, tool: ToolId, tablet: u64, surface: u64) {
        let target = self.target_surface;
        let blocked = self.blocked(tool);
        let Some(t) = self.tools.get_mut(&tool) else {
            return;
        };
        if blocked {
            // Another tool currently owns the pointer; do not let this tool
            // interfere. Discard its incomplete batch and clean up any state
            // that had already been delivered, then keep it inert until it
            // enters proximity again.
            t.in_proximity = false;
            t.on_target = false;
            cancel_pending_and_release_delivered(t, &mut self.out);
            t.reset_proximity_fields();
            return;
        }

        // Moving to another surface (or re-entering proximity before a prior
        // frame boundary) is a forced loss of any incomplete transactional ops
        // queued for the previous proximity. Discard them so they can never be
        // replayed as real clicks, and synthetically release only contacts that
        // were already delivered to the editor.
        cancel_pending_and_release_delivered(t, &mut self.out);

        t.reset_proximity_fields();
        t.in_proximity = true;
        t.tablet = Some(tablet);
        t.surface = Some(surface);
        t.on_target = surface == target && t.is_stylus();
    }

    pub fn tool_proximity_out(&mut self, tool: ToolId) {
        let blocked = self.blocked(tool);
        let Some(t) = self.tools.get_mut(&tool) else {
            return;
        };
        if !t.in_proximity && !t.delivered_on_surface {
            return;
        }
        if blocked {
            t.in_proximity = false;
            t.on_target = false;
            cancel_pending_and_release_delivered(t, &mut self.out);
            t.reset_proximity_fields();
            return;
        }
        if t.in_proximity && t.on_target {
            let (x, y, pressure) = (t.x, t.y, t.effective_pressure());
            if !t.pending.is_empty() {
                // wlroots emits up + proximity_out + frame in one protocol
                // frame when proximity is lost or the tool is switched while
                // the tip is down. A queued contact/release in this frame is
                // uncommitted and may be a compositor-synthesized release:
                // discard it before the window can observe a real click/tap,
                // then let a synthetic Leave emit only cleanup releases for
                // contacts already delivered. A real release committed in an
                // earlier frame remains a normal timed Up before a later out.
                t.pending.clear();
                t.pending.push(FrameOp::Leave {
                    x,
                    y,
                    pressure,
                    synthetic: true,
                });
            } else {
                t.force_release_held();
                t.pending.push(FrameOp::Leave {
                    x,
                    y,
                    pressure,
                    synthetic: false,
                });
            }
        }
        t.in_proximity = false;
        t.on_target = false;
        t.reset_proximity_fields();
        self.clear_active_if_released(tool);
    }

    pub fn tool_motion(&mut self, tool: ToolId, x: f64, y: f64) {
        if self.blocked(tool) || !x.is_finite() || !y.is_finite() {
            return;
        }
        if let Some(t) = self.tools.get_mut(&tool)
            && t.in_proximity
            && t.on_target
        {
            t.x = x;
            t.y = y;
            t.has_pos = true;
        }
    }

    pub fn tool_pressure(&mut self, tool: ToolId, pressure: u32) {
        if self.blocked(tool) {
            return;
        }
        if let Some(t) = self.tools.get_mut(&tool)
            && t.in_proximity
            && t.on_target
        {
            t.raw_pressure = Some(pressure.min(65535));
        }
    }

    pub fn tool_tilt(&mut self, tool: ToolId, tilt_x: f64, tilt_y: f64) {
        if let Some(t) = self.tools.get_mut(&tool)
            && t.in_proximity
            && t.on_target
            && tilt_x.is_finite()
            && tilt_y.is_finite()
        {
            t.tilt_x = tilt_x;
            t.tilt_y = tilt_y;
        }
    }

    pub fn tool_tip_down(&mut self, tool: ToolId) {
        if self.blocked(tool) {
            return;
        }
        let Some(t) = self.tools.get_mut(&tool) else {
            return;
        };
        if !t.in_proximity || !t.on_target || !t.is_stylus() || t.tip_down {
            return;
        }
        t.tip_down = true;
        if self.active_tool.is_none() {
            self.active_tool = Some(tool);
        }
        let button = t.tip_button();
        t.adjust_logical_button(button, 1);
    }

    pub fn tool_tip_up(&mut self, tool: ToolId) {
        if self.blocked(tool) {
            return;
        }
        let Some(t) = self.tools.get_mut(&tool) else {
            return;
        };
        if !t.tip_down {
            return;
        }
        t.tip_down = false;
        let button = t.tip_button();
        t.adjust_logical_button(button, -1);
        self.clear_active_if_released(tool);
    }

    pub fn tool_button(&mut self, tool: ToolId, button: u32, pressed: bool) {
        if self.blocked(tool) {
            return;
        }
        let Some(t) = self.tools.get_mut(&tool) else {
            return;
        };
        if !t.in_proximity || !t.on_target || !t.is_stylus() {
            return;
        }
        if pressed {
            if t.buttons_down.contains(&button) {
                return; // duplicate press
            }
            if let Some(mapped) = side_button_to_mouse(button) {
                if self.active_tool.is_none() {
                    self.active_tool = Some(tool);
                }
                t.buttons_down.push(button);
                t.adjust_logical_button(mapped, 1);
            }
        } else {
            let Some(pos) = t.buttons_down.iter().position(|b| *b == button) else {
                return; // release for a button that was not pressed
            };
            t.buttons_down.remove(pos);
            if let Some(mapped) = side_button_to_mouse(button) {
                t.adjust_logical_button(mapped, -1);
                self.clear_active_if_released(tool);
            }
        }
    }

    /// Finish a protocol frame without a new native timestamp (keeps the last
    /// observed clock, or `None` if no timestamped frame has been seen).
    #[cfg(test)]
    pub fn tool_frame(&mut self, tool: ToolId) {
        self.finish_tool_frame(tool);
    }

    /// Finish a protocol frame carrying the compositor's `zwp_tablet_tool_v2`
    /// frame `time` in milliseconds. Every pointer transition produced by this
    /// frame is tagged with the same unwrapped monotonic timestamp.
    pub fn tool_frame_at(&mut self, tool: ToolId, time_ms: u32) {
        let now = self.clock.observe(time_ms);
        self.current_time_ms = Some(now);
        self.finish_tool_frame(tool);
    }

    fn finish_tool_frame(&mut self, tool: ToolId) {
        if self.blocked(tool) {
            return;
        }
        let time_ms = self.current_time_ms;
        let Some(t) = self.tools.get_mut(&tool) else {
            return;
        };
        flush_ops(t, time_ms, &mut self.out);

        if t.in_proximity && t.on_target && t.has_pos {
            let pressure = t.effective_pressure();
            let pos = (t.x, t.y);
            if !t.delivered_on_surface || t.last_pos != Some(pos) {
                let pressed_button = t.current_delivered_button();
                self.out.push(PointerEvent::Move {
                    x: pos.0,
                    y: pos.1,
                    pressure,
                    pressed_button,
                    time_ms,
                    synthetic: false,
                });
                t.last_pos = Some(pos);
                t.last_pressure = Some(pressure);
                t.delivered_on_surface = true;
            }
        } else if !t.in_proximity && t.delivered_on_surface {
            // Safety net: proximity ended without a Leave op reaching the
            // frame (should not happen; all exits push a Leave op).
            let (x, y) = t.last_pos.unwrap_or((t.x, t.y));
            let pressure = t.last_pressure.unwrap_or_else(|| t.effective_pressure());
            release_delivered(t, x, y, pressure, None, true, &mut self.out);
            self.out.push(PointerEvent::Exit {
                x,
                y,
                time_ms: None,
                synthetic: true,
            });
            t.delivered_on_surface = false;
            t.last_pos = None;
            t.last_pressure = None;
        }
    }

    /// Force a tool to finish immediately (device removal, tablet hot-unplug,
    /// or connection loss): discard queued ops from an incomplete protocol
    /// frame, release only already-delivered held contacts and exit the
    /// surface. No protocol frame is required.
    fn force_end_tool(&mut self, tool: ToolId) {
        let Some(t) = self.tools.get_mut(&tool) else {
            return;
        };
        // Forced cleanup is not a protocol frame. Queued ops may include a
        // down/up pair that was never acknowledged by a frame boundary; replaying
        // them (even untimed) would let a removal synthesize a real click/tap
        // and enter the editor's local timing. Discard them and emit only
        // synthetic, untimed releases for buttons already handed to the window.
        cancel_pending_and_release_delivered(t, &mut self.out);

        t.in_proximity = false;
        t.on_target = false;
        t.reset_proximity_fields();
        if self.active_tool == Some(tool) {
            self.active_tool = None;
        }
    }

    /// True while any tool is hovering or pressing on the target surface, or
    /// has queued edges waiting for its next frame. Used by the Wayland pump to
    /// keep pen latency low only while input is actually active.
    pub fn is_input_active(&self) -> bool {
        self.tools.values().any(|t| {
            (t.in_proximity && t.on_target)
                || t.delivered_on_surface
                || t.any_count_held()
                || !t.pending.is_empty()
        })
    }

    pub fn tool_removed(&mut self, tool: ToolId) {
        if !self.tools.contains_key(&tool) {
            return;
        }
        self.force_end_tool(tool);
        self.tools.remove(&tool);
    }

    /// A physical tablet was removed. Any tool currently in proximity of that
    /// tablet is finished immediately so an in-flight pen stroke cannot stick.
    pub fn tablet_removed(&mut self, tablet: u64) {
        let affected: Vec<ToolId> = self
            .tools
            .iter()
            .filter(|(_, t)| t.in_proximity && t.tablet == Some(tablet))
            .map(|(id, _)| *id)
            .collect();
        for tool in affected {
            self.force_end_tool(tool);
        }
    }

    /// The Wayland connection failed or the adapter is shutting down. Emit
    /// releases for everything currently delivered so the editor is never
    /// left with a stuck gesture.
    pub fn force_release_all(&mut self) -> Vec<PointerEvent> {
        let ids: Vec<ToolId> = self.tools.keys().copied().collect();
        for tool in ids {
            self.force_end_tool(tool);
        }
        self.tools.clear();
        self.active_tool = None;
        self.drain()
    }
}

/// Discard all queued operations from an incomplete frame and cleanly end any
/// pointer state that was already delivered to the window. Every emitted event
/// is explicitly synthetic and untimed so forced losses can never generate a
/// real click or complete a timed capture gesture. Previously dispatched held
/// buttons still receive their required release so UI gestures cannot stick.
fn cancel_pending_and_release_delivered(t: &mut Tool, out: &mut Vec<PointerEvent>) {
    t.pending.clear();
    let (x, y) = t.last_pos.unwrap_or((t.x, t.y));
    let pressure = t.last_pressure.unwrap_or_else(|| t.effective_pressure());
    release_delivered(t, x, y, pressure, None, true, out);
    if t.delivered_on_surface {
        out.push(PointerEvent::Exit {
            x,
            y,
            time_ms: None,
            synthetic: true,
        });
    }
    t.delivered_on_surface = false;
    t.last_pos = None;
    t.last_pressure = None;
}

fn release_delivered(
    t: &mut Tool,
    x: f64,
    y: f64,
    pressure: f32,
    time_ms: Option<u64>,
    synthetic: bool,
    out: &mut Vec<PointerEvent>,
) {
    while let Some(button) = t.delivered_stack.pop() {
        let idx = button.index();
        if t.delivered_pressed[idx] {
            t.delivered_pressed[idx] = false;
            out.push(PointerEvent::Up {
                button,
                x,
                y,
                pressure,
                time_ms,
                synthetic,
            });
        }
    }
}

/// Apply queued edges for one protocol frame in their original order.
fn flush_ops(t: &mut Tool, frame_time_ms: Option<u64>, out: &mut Vec<PointerEvent>) {
    let ops = std::mem::take(&mut t.pending);
    for op in ops {
        match op {
            FrameOp::Down {
                button,
                x,
                y,
                pressure,
            } => {
                let idx = button.index();
                if t.delivered_pressed[idx] {
                    continue; // never deliver a duplicate button down
                }
                let before = t.current_delivered_button();
                if !t.delivered_on_surface || t.last_pos != Some((x, y)) {
                    out.push(PointerEvent::Move {
                        x,
                        y,
                        pressure,
                        pressed_button: before,
                        time_ms: frame_time_ms,
                        synthetic: false,
                    });
                    t.delivered_on_surface = true;
                }
                t.delivered_pressed[idx] = true;
                if !t.delivered_stack.contains(&button) {
                    t.delivered_stack.push(button);
                }
                out.push(PointerEvent::Down {
                    button,
                    x,
                    y,
                    pressure,
                    time_ms: frame_time_ms,
                    synthetic: false,
                });
                t.last_pos = Some((x, y));
                t.last_pressure = Some(pressure);
                t.delivered_on_surface = true;
            }
            FrameOp::Up {
                button,
                x,
                y,
                pressure,
                synthetic,
            } => {
                let idx = button.index();
                if !t.delivered_pressed[idx] {
                    continue; // never deliver a release for an unpressed button
                }
                let time_ms = if synthetic { None } else { frame_time_ms };
                let before = t.current_delivered_button();
                if t.last_pos != Some((x, y)) {
                    out.push(PointerEvent::Move {
                        x,
                        y,
                        pressure,
                        pressed_button: before,
                        time_ms,
                        synthetic,
                    });
                }
                t.delivered_pressed[idx] = false;
                t.delivered_stack.retain(|b| *b != button);
                out.push(PointerEvent::Up {
                    button,
                    x,
                    y,
                    pressure,
                    time_ms,
                    synthetic,
                });
                t.last_pos = Some((x, y));
                t.last_pressure = Some(pressure);
            }
            FrameOp::Leave {
                x,
                y,
                pressure,
                synthetic,
            } => {
                let time_ms = if synthetic { None } else { frame_time_ms };
                release_delivered(t, x, y, pressure, time_ms, synthetic, out);
                if t.delivered_on_surface {
                    out.push(PointerEvent::Exit {
                        x,
                        y,
                        time_ms,
                        synthetic,
                    });
                }
                t.delivered_on_surface = false;
                t.last_pos = None;
                t.last_pressure = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TARGET: u64 = 42;
    const OTHER: u64 = 77;
    const TABLET: u64 = 7;

    fn engine() -> Engine {
        Engine::new(TARGET)
    }

    fn pen(engine: &mut Engine, id: ToolId) {
        pen_typed(engine, id, TOOL_TYPE_PEN);
    }

    fn pen_typed(engine: &mut Engine, id: ToolId, tool_type: u32) {
        engine.tool_added(id);
        engine.tool_type(id, tool_type);
        engine.tool_capability(id, CAPABILITY_PRESSURE);
        engine.tool_done(id);
    }

    fn enter(engine: &mut Engine, id: ToolId, x: f64, y: f64) {
        engine.tool_proximity_in(id, TABLET, TARGET);
        engine.tool_motion(id, x, y);
    }

    fn press(engine: &mut Engine, id: ToolId, x: f64, y: f64, raw: u32) -> Vec<PointerEvent> {
        engine.tool_motion(id, x, y);
        engine.tool_pressure(id, raw);
        engine.tool_tip_down(id);
        engine.tool_frame(id);
        engine.drain()
    }

    fn approx(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-6
    }

    #[test]
    fn hover_only_moves_and_never_presses() {
        let mut e = engine();
        pen(&mut e, 1);
        enter(&mut e, 1, 10.0, 20.0);
        e.tool_pressure(1, 0);
        e.tool_frame(1);
        assert_eq!(
            e.drain(),
            vec![PointerEvent::Move {
                x: 10.0,
                y: 20.0,
                pressure: 0.0,
                pressed_button: None,
                time_ms: None,
                synthetic: false,
            }]
        );

        // Pressure alone during hover does not fabricate a press or a draw.
        e.tool_pressure(1, 40000);
        e.tool_frame(1);
        assert!(e.drain().is_empty());

        e.tool_motion(1, 12.0, 21.0);
        e.tool_frame(1);
        assert_eq!(
            e.drain(),
            vec![PointerEvent::Move {
                x: 12.0,
                y: 21.0,
                pressure: 40000.0 / 65535.0,
                pressed_button: None,
                time_ms: None,
                synthetic: false,
            }]
        );
    }

    #[test]
    fn pressure_is_normalized_and_zero_press_is_preserved() {
        let mut e = engine();
        pen(&mut e, 1);
        enter(&mut e, 1, 5.0, 6.0);
        e.tool_pressure(1, 0);
        e.tool_tip_down(1);
        e.tool_frame(1);
        let events = e.drain();
        assert!(events.iter().any(|ev| matches!(
            ev,
            PointerEvent::Down {
                button: Button::Left,
                pressure,
                ..
            } if approx(*pressure, 0.0)
        )));
        // The press is a real pointer down even at zero pressure.
        let down = events
            .iter()
            .find(|ev| matches!(ev, PointerEvent::Down { .. }))
            .copied()
            .unwrap();
        assert_eq!(down.pressure(), Some(0.0));

        e.tool_motion(1, 7.0, 6.0);
        e.tool_pressure(1, 32768);
        e.tool_frame(1);
        let events = e.drain();
        assert_eq!(
            events,
            vec![PointerEvent::Move {
                x: 7.0,
                y: 6.0,
                pressure: 32768.0 / 65535.0,
                pressed_button: Some(Button::Left),
                time_ms: None,
                synthetic: false,
            }]
        );

        e.tool_pressure(1, 65535);
        e.tool_tip_up(1);
        e.tool_frame(1);
        let events = e.drain();
        assert_eq!(
            events,
            vec![PointerEvent::Up {
                button: Button::Left,
                x: 7.0,
                y: 6.0,
                pressure: 1.0,
                time_ms: None,
                synthetic: false,
            }]
        );
        assert_eq!(events[0].pressure(), Some(1.0));
    }

    #[test]
    fn pressure_defaults_to_full_only_for_non_pressure_tools() {
        let mut e = engine();
        e.tool_added(1);
        e.tool_type(1, TOOL_TYPE_PEN);
        // No CAPABILITY_PRESSURE.
        e.tool_done(1);
        enter(&mut e, 1, 3.0, 4.0);
        e.tool_pressure(1, 1000); // ignored: tool cannot measure pressure
        e.tool_frame(1);
        let hover = e.drain();
        assert!(
            matches!(hover.as_slice(), [PointerEvent::Move { pressure, .. }] if approx(*pressure, 1.0))
        );

        let events = press(&mut e, 1, 3.0, 4.0, 1000);
        assert!(events.iter().any(|ev| matches!(
            ev,
            PointerEvent::Down {
                button: Button::Left,
                pressure,
                ..
            } if approx(*pressure, 1.0)
        )));

        e.tool_motion(1, 9.0, 4.0);
        e.tool_frame(1);
        assert_eq!(
            e.drain(),
            vec![PointerEvent::Move {
                x: 9.0,
                y: 4.0,
                pressure: 1.0,
                pressed_button: Some(Button::Left),
                time_ms: None,
                synthetic: false,
            }]
        );
    }

    #[test]
    fn capable_tool_without_pressure_event_reports_zero_not_default() {
        let mut e = engine();
        pen(&mut e, 1);
        enter(&mut e, 1, 5.0, 5.0);
        e.tool_tip_down(1);
        e.tool_frame(1);
        let events = e.drain();
        let down = events
            .iter()
            .find(|ev| matches!(ev, PointerEvent::Down { .. }))
            .copied()
            .unwrap();
        assert_eq!(down.pressure(), Some(0.0));
    }

    #[test]
    fn eraser_tip_maps_to_right_button() {
        let mut e = engine();
        pen_typed(&mut e, 1, TOOL_TYPE_ERASER);
        enter(&mut e, 1, 20.0, 30.0);
        e.tool_pressure(1, 20000);
        e.tool_frame(1);
        assert!(
            e.drain()
                .iter()
                .all(|ev| !matches!(ev, PointerEvent::Down { .. } | PointerEvent::Up { .. }))
        );

        e.tool_tip_down(1);
        e.tool_frame(1);
        let events = e.drain();
        assert!(events.iter().any(|ev| matches!(
            ev,
            PointerEvent::Down {
                button: Button::Right,
                ..
            }
        )));

        e.tool_motion(1, 25.0, 30.0);
        e.tool_frame(1);
        assert_eq!(
            e.drain(),
            vec![PointerEvent::Move {
                x: 25.0,
                y: 30.0,
                pressure: 20000.0 / 65535.0,
                pressed_button: Some(Button::Right),
                time_ms: None,
                synthetic: false,
            }]
        );

        e.tool_tip_up(1);
        e.tool_frame(1);
        assert!(e.drain().iter().any(|ev| matches!(
            ev,
            PointerEvent::Up {
                button: Button::Right,
                ..
            }
        )));
    }

    #[test]
    fn eraser_tip_and_same_mapped_barrel_button_do_not_duplicate() {
        let mut e = engine();
        pen_typed(&mut e, 1, TOOL_TYPE_ERASER);
        enter(&mut e, 1, 10.0, 10.0);
        e.tool_frame(1);
        let _ = e.drain();

        e.tool_tip_down(1);
        e.tool_button(1, BTN_STYLUS, true); // also maps to Right: refcount 2
        e.tool_frame(1);
        let events = e.drain();
        assert_eq!(
            events
                .iter()
                .filter(|ev| matches!(ev, PointerEvent::Down { .. }))
                .count(),
            1
        );

        e.tool_tip_up(1); // refcount 1: still held
        e.tool_frame(1);
        assert!(
            e.drain()
                .iter()
                .all(|ev| !matches!(ev, PointerEvent::Up { .. }))
        );

        e.tool_button(1, BTN_STYLUS, false); // refcount 0: one release
        e.tool_frame(1);
        let events = e.drain();
        assert_eq!(
            events,
            vec![PointerEvent::Up {
                button: Button::Right,
                x: 10.0,
                y: 10.0,
                pressure: 0.0,
                time_ms: None,
                synthetic: false,
            }]
        );
    }

    #[test]
    fn barrel_buttons_map_documented_and_dedupe() {
        let mut e = engine();
        pen(&mut e, 1);
        enter(&mut e, 1, 4.0, 5.0);
        e.tool_frame(1);
        let _ = e.drain();

        e.tool_button(1, BTN_STYLUS, true);
        e.tool_frame(1);
        assert!(e.drain().iter().any(|ev| matches!(
            ev,
            PointerEvent::Down {
                button: Button::Right,
                ..
            }
        )));

        // Duplicate press for the same physical button is ignored.
        e.tool_button(1, BTN_STYLUS, true);
        e.tool_frame(1);
        assert!(e.drain().is_empty());

        e.tool_button(1, BTN_STYLUS, false);
        e.tool_frame(1);
        assert!(e.drain().iter().any(|ev| matches!(
            ev,
            PointerEvent::Up {
                button: Button::Right,
                ..
            }
        )));

        // Duplicate release is ignored.
        e.tool_button(1, BTN_STYLUS, false);
        e.tool_frame(1);
        assert!(e.drain().is_empty());

        e.tool_button(1, BTN_STYLUS2, true);
        e.tool_frame(1);
        assert!(e.drain().iter().any(|ev| matches!(
            ev,
            PointerEvent::Down {
                button: Button::Middle,
                ..
            }
        )));
        e.tool_button(1, BTN_STYLUS2, false);
        e.tool_frame(1);
        assert!(e.drain().iter().any(|ev| matches!(
            ev,
            PointerEvent::Up {
                button: Button::Middle,
                ..
            }
        )));
    }

    #[test]
    fn pen_tip_and_side_button_keep_independent_state() {
        let mut e = engine();
        pen(&mut e, 1);
        enter(&mut e, 1, 1.0, 1.0);
        e.tool_frame(1);
        let _ = e.drain();

        e.tool_tip_down(1);
        e.tool_button(1, BTN_STYLUS, true);
        e.tool_frame(1);
        let events = e.drain();
        let downs: Vec<_> = events
            .iter()
            .filter_map(|ev| match ev {
                PointerEvent::Down { button, .. } => Some(*button),
                _ => None,
            })
            .collect();
        assert_eq!(downs, vec![Button::Left, Button::Right]);

        // Tip lifts while the barrel button stays held: only Left is released
        // and moves now report the still-held Right button.
        e.tool_tip_up(1);
        e.tool_frame(1);
        let events = e.drain();
        assert!(events.iter().any(|ev| matches!(
            ev,
            PointerEvent::Up {
                button: Button::Left,
                ..
            }
        )));
        e.tool_motion(1, 3.0, 1.0);
        e.tool_frame(1);
        assert_eq!(
            e.drain(),
            vec![PointerEvent::Move {
                x: 3.0,
                y: 1.0,
                pressure: 0.0,
                pressed_button: Some(Button::Right),
                time_ms: None,
                synthetic: false,
            }]
        );
        e.tool_button(1, BTN_STYLUS, false);
        e.tool_frame(1);
        assert!(e.drain().iter().any(|ev| matches!(
            ev,
            PointerEvent::Up {
                button: Button::Right,
                ..
            }
        )));
    }

    #[test]
    fn separate_taps_at_identical_coords_in_consecutive_frames() {
        let mut e = engine();
        pen(&mut e, 1);
        enter(&mut e, 1, 50.0, 60.0);
        e.tool_pressure(1, 0);
        e.tool_frame(1);
        let _ = e.drain();

        // Tap 1: down + up at the exact same coordinates, one frame apart.
        e.tool_tip_down(1);
        e.tool_frame(1);
        e.tool_tip_up(1);
        e.tool_frame(1);
        let tap1 = e.drain();
        assert_eq!(
            tap1.iter()
                .filter(|ev| matches!(ev, PointerEvent::Down { .. } | PointerEvent::Up { .. }))
                .count(),
            2
        );

        // Tap 2: identical coordinates, opposite edges in consecutive frames.
        e.tool_tip_down(1);
        e.tool_pressure(1, 1234);
        e.tool_frame(1);
        e.tool_tip_up(1);
        e.tool_frame(1);
        let tap2 = e.drain();
        let edges: Vec<_> = tap2
            .iter()
            .filter(|ev| matches!(ev, PointerEvent::Down { .. } | PointerEvent::Up { .. }))
            .copied()
            .collect();
        assert_eq!(edges.len(), 2);
        assert!(matches!(
            edges[0],
            PointerEvent::Down {
                button: Button::Left,
                ..
            }
        ));
        assert!(matches!(
            edges[1],
            PointerEvent::Up {
                button: Button::Left,
                ..
            }
        ));
        // Zero initial pressure from tap 1 was preserved.
        let first_press = tap1
            .iter()
            .find(|ev| matches!(ev, PointerEvent::Down { .. }))
            .copied()
            .unwrap();
        assert_eq!(first_press.pressure(), Some(0.0));
    }

    #[test]
    fn tap_with_down_and_up_in_single_frame_still_emits_pair() {
        let mut e = engine();
        pen(&mut e, 1);
        enter(&mut e, 1, 8.0, 9.0);
        e.tool_pressure(1, 0);
        e.tool_frame(1);
        let _ = e.drain();

        // Both edges arrive before the single frame boundary.
        e.tool_tip_down(1);
        e.tool_tip_up(1);
        assert!(
            e.drain().is_empty(),
            "nothing is delivered before the frame"
        );
        e.tool_frame(1);
        let events = e.drain();
        let edges: Vec<_> = events
            .iter()
            .filter(|ev| matches!(ev, PointerEvent::Down { .. } | PointerEvent::Up { .. }))
            .copied()
            .collect();
        assert_eq!(
            edges,
            vec![
                PointerEvent::Down {
                    button: Button::Left,
                    x: 8.0,
                    y: 9.0,
                    pressure: 0.0,
                    time_ms: None,
                    synthetic: false,
                },
                PointerEvent::Up {
                    button: Button::Left,
                    x: 8.0,
                    y: 9.0,
                    pressure: 0.0,
                    time_ms: None,
                    synthetic: false,
                },
            ]
        );
    }

    #[test]
    fn two_taps_inside_one_frame_emit_two_ordered_pairs() {
        let mut e = engine();
        pen(&mut e, 1);
        enter(&mut e, 1, 2.0, 2.0);
        e.tool_frame(1);
        let _ = e.drain();

        e.tool_tip_down(1);
        e.tool_tip_up(1);
        e.tool_tip_down(1);
        e.tool_tip_up(1);
        e.tool_frame(1);
        let edges: Vec<_> = e
            .drain()
            .into_iter()
            .filter(|ev| matches!(ev, PointerEvent::Down { .. } | PointerEvent::Up { .. }))
            .collect();
        assert_eq!(edges.len(), 4);
        assert!(matches!(edges[0], PointerEvent::Down { .. }));
        assert!(matches!(edges[1], PointerEvent::Up { .. }));
        assert!(matches!(edges[2], PointerEvent::Down { .. }));
        assert!(matches!(edges[3], PointerEvent::Up { .. }));
    }

    #[test]
    fn tap_without_prior_hover_emits_down_and_up() {
        let mut e = engine();
        pen(&mut e, 1);
        enter(&mut e, 1, 4.0, 4.0);
        e.tool_tip_down(1);
        e.tool_tip_up(1);
        e.tool_frame(1);
        let events = e.drain();
        assert!(
            events
                .iter()
                .any(|ev| matches!(ev, PointerEvent::Down { .. }))
        );
        assert!(
            events
                .iter()
                .any(|ev| matches!(ev, PointerEvent::Up { .. }))
        );
        // No press is faked from hover: only the real tip edges exist.
        assert_eq!(
            events
                .iter()
                .filter(|ev| matches!(ev, PointerEvent::Down { .. }))
                .count(),
            1
        );
    }

    #[test]
    fn proximity_out_releases_and_exits_then_stale_events_are_ignored() {
        let mut e = engine();
        pen(&mut e, 1);
        enter(&mut e, 1, 10.0, 10.0);
        let events = press(&mut e, 1, 10.0, 10.0, 30000);
        assert!(
            events
                .iter()
                .any(|ev| matches!(ev, PointerEvent::Down { .. }))
        );

        // Compositor omits `up` before proximity_out: adapter still releases.
        e.tool_proximity_out(1);
        assert!(
            e.drain().is_empty(),
            "proximity_out is applied at the frame"
        );
        e.tool_frame(1);
        let events = e.drain();
        assert_eq!(
            events,
            vec![
                PointerEvent::Up {
                    button: Button::Left,
                    x: 10.0,
                    y: 10.0,
                    pressure: 30000.0 / 65535.0,
                    time_ms: None,
                    synthetic: true,
                },
                PointerEvent::Exit {
                    x: 10.0,
                    y: 10.0,
                    time_ms: None,
                    synthetic: false,
                },
            ]
        );

        // Stale updates after proximity_out must not create anything.
        e.tool_motion(1, 99.0, 99.0);
        e.tool_pressure(1, 65535);
        e.tool_tip_down(1);
        e.tool_button(1, BTN_STYLUS, true);
        e.tool_frame(1);
        assert!(e.drain().is_empty());
        e.tool_tip_up(1);
        e.tool_proximity_out(1);
        e.tool_frame(1);
        assert!(e.drain().is_empty());
    }

    #[test]
    fn normal_up_then_proximity_out_emits_up_then_exit() {
        let mut e = engine();
        pen(&mut e, 1);
        enter(&mut e, 1, 10.0, 10.0);
        let _ = press(&mut e, 1, 10.0, 10.0, 1000);

        // A release framed before a later separate proximity out stays normal.
        e.tool_tip_up(1);
        e.tool_frame_at(1, 1050);
        let events = e.drain();
        assert_eq!(
            events,
            vec![PointerEvent::Up {
                button: Button::Left,
                x: 10.0,
                y: 10.0,
                pressure: 1000.0 / 65535.0,
                time_ms: Some(1050),
                synthetic: false,
            }]
        );
        e.tool_proximity_out(1);
        e.tool_frame_at(1, 1100);
        let events = e.drain();
        assert_eq!(
            events,
            vec![PointerEvent::Exit {
                x: 10.0,
                y: 10.0,
                time_ms: Some(1100),
                synthetic: false,
            }]
        );

        // Re-entering proximity starts clean and delivers a fresh hover move.
        enter(&mut e, 1, 20.0, 20.0);
        e.tool_frame_at(1, 1200);
        assert_eq!(
            e.drain(),
            vec![PointerEvent::Move {
                x: 20.0,
                y: 20.0,
                pressure: 0.0,
                pressed_button: None,
                time_ms: Some(1200),
                synthetic: false,
            }]
        );
    }

    #[test]
    fn same_frame_tip_up_and_proximity_out_fails_closed_and_fresh_sequence_is_real() {
        let mut e = engine();
        pen(&mut e, 1);
        enter(&mut e, 1, 10.0, 10.0);
        let _ = press(&mut e, 1, 10.0, 10.0, 40000);

        // wlroots can deliver up + proximity_out + frame together while the
        // tip is down. The queued release must not become a real timed Up;
        // only synthetic cleanup is emitted, at the latest pointer state.
        e.tool_motion(1, 13.0, 15.0);
        e.tool_pressure(1, 50000);
        e.tool_tip_up(1);
        e.tool_proximity_out(1);
        assert!(e.drain().is_empty());
        e.tool_frame_at(1, 1050);
        let events = e.drain();
        assert_eq!(
            events,
            vec![
                PointerEvent::Up {
                    button: Button::Left,
                    x: 13.0,
                    y: 15.0,
                    pressure: 50000.0 / 65535.0,
                    time_ms: None,
                    synthetic: true,
                },
                PointerEvent::Exit {
                    x: 13.0,
                    y: 15.0,
                    time_ms: None,
                    synthetic: true,
                },
            ]
        );
        assert!(!e.is_input_active());

        // Stale events after the loss are harmless.
        e.tool_motion(1, 70.0, 70.0);
        e.tool_pressure(1, 65535);
        e.tool_tip_down(1);
        e.tool_frame_at(1, 1100);
        assert!(e.drain().is_empty());

        // Re-entering proximity resumes ordinary real framed input.
        e.tool_proximity_in(1, TABLET, TARGET);
        e.tool_motion(1, 20.0, 21.0);
        e.tool_pressure(1, 1000);
        e.tool_tip_down(1);
        e.tool_frame_at(1, 1200);
        let down = e.drain();
        assert!(down.iter().any(|ev| matches!(
            ev,
            PointerEvent::Down {
                button: Button::Left,
                time_ms: Some(1200),
                synthetic: false,
                ..
            }
        )));
        e.tool_tip_up(1);
        e.tool_frame_at(1, 1250);
        assert_eq!(
            e.drain().last().copied(),
            Some(PointerEvent::Up {
                button: Button::Left,
                x: 20.0,
                y: 21.0,
                pressure: 1000.0 / 65535.0,
                time_ms: Some(1250),
                synthetic: false,
            })
        );
    }

    #[test]
    fn same_frame_contact_and_out_discards_uncommitted_edges_without_clicks() {
        let mut e = engine();
        pen(&mut e, 1);
        enter(&mut e, 1, 10.0, 10.0);
        e.tool_pressure(1, 40000);
        e.tool_frame_at(1, 1000);
        let _ = e.drain();

        // One completed framed tap, then a second down+up queued in the same
        // frame as proximity out: neither queued edge may reach the window.
        e.tool_tip_down(1);
        e.tool_frame_at(1, 1010);
        let _ = e.drain();
        e.tool_tip_up(1);
        e.tool_frame_at(1, 1060);
        let _ = e.drain();
        e.tool_tip_down(1);
        e.tool_tip_up(1);
        e.tool_proximity_out(1);
        assert!(e.drain().is_empty());
        e.tool_frame_at(1, 1110);
        let events = e.drain();
        assert_eq!(
            events,
            vec![PointerEvent::Exit {
                x: 10.0,
                y: 10.0,
                time_ms: None,
                synthetic: true,
            }]
        );
        assert!(events.iter().all(PointerEvent::is_synthetic));
        assert!(!e.is_input_active());

        // No previously delivered surface state: discarding the unframed
        // contact emits nothing at all.
        let mut e = engine();
        pen(&mut e, 1);
        e.tool_proximity_in(1, TABLET, TARGET);
        e.tool_motion(1, 5.0, 6.0);
        e.tool_tip_down(1);
        e.tool_tip_up(1);
        e.tool_proximity_out(1);
        e.tool_frame_at(1, 1000);
        assert!(e.drain().is_empty());
        assert!(!e.is_input_active());
    }

    #[test]
    fn same_frame_up_and_out_cleans_delivered_buttons_and_eraser_synthetically() {
        let p = (12.0, 14.0);
        let mut e = engine();
        pen(&mut e, 1);
        enter(&mut e, 1, p.0, p.1);
        e.tool_pressure(1, 40000);
        e.tool_tip_down(1);
        e.tool_button(1, BTN_STYLUS2, true);
        e.tool_frame_at(1, 1000);
        let initial = e.drain();
        assert!(initial.iter().any(|ev| matches!(
            ev,
            PointerEvent::Down {
                button: Button::Left,
                synthetic: false,
                ..
            }
        )));
        assert!(initial.iter().any(|ev| matches!(
            ev,
            PointerEvent::Down {
                button: Button::Middle,
                synthetic: false,
                ..
            }
        )));

        e.tool_motion(1, 16.0, 18.0);
        e.tool_pressure(1, 60000);
        e.tool_tip_up(1);
        e.tool_proximity_out(1);
        assert!(e.drain().is_empty());
        e.tool_frame_at(1, 1050);
        let events = e.drain();
        assert_eq!(
            events,
            vec![
                PointerEvent::Up {
                    button: Button::Middle,
                    x: 16.0,
                    y: 18.0,
                    pressure: 60000.0 / 65535.0,
                    time_ms: None,
                    synthetic: true,
                },
                PointerEvent::Up {
                    button: Button::Left,
                    x: 16.0,
                    y: 18.0,
                    pressure: 60000.0 / 65535.0,
                    time_ms: None,
                    synthetic: true,
                },
                PointerEvent::Exit {
                    x: 16.0,
                    y: 18.0,
                    time_ms: None,
                    synthetic: true,
                },
            ]
        );

        // Eraser tip keeps its Right mapping through failure and resumes clean.
        let mut e = engine();
        pen_typed(&mut e, 1, TOOL_TYPE_ERASER);
        enter(&mut e, 1, 20.0, 30.0);
        e.tool_pressure(1, 20000);
        e.tool_tip_down(1);
        e.tool_frame_at(1, 1000);
        let initial = e.drain();
        assert!(initial.iter().any(|ev| matches!(
            ev,
            PointerEvent::Down {
                button: Button::Right,
                time_ms: Some(1000),
                synthetic: false,
                ..
            }
        )));
        e.tool_tip_up(1);
        e.tool_proximity_out(1);
        e.tool_frame_at(1, 1050);
        let events = e.drain();
        assert_eq!(
            events,
            vec![
                PointerEvent::Up {
                    button: Button::Right,
                    x: 20.0,
                    y: 30.0,
                    pressure: 20000.0 / 65535.0,
                    time_ms: None,
                    synthetic: true,
                },
                PointerEvent::Exit {
                    x: 20.0,
                    y: 30.0,
                    time_ms: None,
                    synthetic: true,
                },
            ]
        );

        e.tool_proximity_in(1, TABLET, TARGET);
        e.tool_motion(1, 22.0, 31.0);
        e.tool_pressure(1, 25000);
        e.tool_tip_down(1);
        e.tool_frame_at(1, 1100);
        let down = e.drain();
        assert!(down.iter().any(|ev| matches!(
            ev,
            PointerEvent::Down {
                button: Button::Right,
                time_ms: Some(1100),
                synthetic: false,
                ..
            }
        )));
        e.tool_tip_up(1);
        e.tool_frame_at(1, 1150);
        assert!(e.drain().iter().any(|ev| matches!(
            ev,
            PointerEvent::Up {
                button: Button::Right,
                time_ms: Some(1150),
                synthetic: false,
                ..
            }
        )));
    }

    #[test]
    fn same_frame_tool_switch_interrupts_old_tool_and_accepts_fresh_tool_sequence() {
        let mut e = engine();
        pen(&mut e, 1);
        pen(&mut e, 2);
        enter(&mut e, 1, 10.0, 10.0);
        e.tool_pressure(1, 40000);
        e.tool_tip_down(1);
        e.tool_frame_at(1, 1000);
        let _ = e.drain();

        // Switching away while the tip is down emits old tool up+out+frame.
        e.tool_motion(1, 11.0, 12.0);
        e.tool_pressure(1, 50000);
        e.tool_tip_up(1);
        e.tool_proximity_out(1);
        assert!(e.drain().is_empty());
        e.tool_frame_at(1, 1050);
        assert_eq!(
            e.drain(),
            vec![
                PointerEvent::Up {
                    button: Button::Left,
                    x: 11.0,
                    y: 12.0,
                    pressure: 50000.0 / 65535.0,
                    time_ms: None,
                    synthetic: true,
                },
                PointerEvent::Exit {
                    x: 11.0,
                    y: 12.0,
                    time_ms: None,
                    synthetic: true,
                },
            ]
        );

        // The newly active tool starts a fresh, real timed sequence.
        e.tool_proximity_in(2, TABLET, TARGET);
        e.tool_motion(2, 20.0, 21.0);
        e.tool_pressure(2, 20000);
        e.tool_tip_down(2);
        e.tool_frame_at(2, 1100);
        let down = e.drain();
        assert!(down.iter().any(|ev| matches!(
            ev,
            PointerEvent::Down {
                button: Button::Left,
                time_ms: Some(1100),
                synthetic: false,
                ..
            }
        )));
        e.tool_tip_up(2);
        e.tool_frame_at(2, 1150);
        let up = e.drain();
        assert_eq!(
            up.last().copied(),
            Some(PointerEvent::Up {
                button: Button::Left,
                x: 20.0,
                y: 21.0,
                pressure: 20000.0 / 65535.0,
                time_ms: Some(1150),
                synthetic: false,
            })
        );
    }

    #[test]
    fn wrong_surface_is_inert_until_target_surface_entered() {
        let mut e = engine();
        pen(&mut e, 1);
        e.tool_proximity_in(1, TABLET, OTHER);
        e.tool_motion(1, 1.0, 2.0);
        e.tool_pressure(1, 50000);
        e.tool_tip_down(1);
        e.tool_frame(1);
        assert!(e.drain().is_empty());
        e.tool_tip_up(1);
        e.tool_proximity_out(1);
        e.tool_frame(1);
        assert!(e.drain().is_empty());

        // Then the same tool enters our surface.
        enter(&mut e, 1, 3.0, 4.0);
        e.tool_frame(1);
        assert_eq!(
            e.drain(),
            vec![PointerEvent::Move {
                x: 3.0,
                y: 4.0,
                pressure: 0.0,
                pressed_button: None,
                time_ms: None,
                synthetic: false,
            }]
        );
    }

    #[test]
    fn switching_to_wrong_surface_releases_target_press() {
        let mut e = engine();
        pen(&mut e, 1);
        enter(&mut e, 1, 5.0, 5.0);
        let _ = press(&mut e, 1, 5.0, 5.0, 1234);

        // Direct proximity_in on another surface (no explicit out first).
        e.tool_proximity_in(1, TABLET, OTHER);
        e.tool_frame(1);
        let events = e.drain();
        assert!(events.iter().any(|ev| matches!(
            ev,
            PointerEvent::Up {
                button: Button::Left,
                ..
            }
        )));
        assert!(
            events
                .iter()
                .any(|ev| matches!(ev, PointerEvent::Exit { .. }))
        );

        // Events on the other surface stay silent.
        e.tool_motion(1, 30.0, 30.0);
        e.tool_tip_down(1);
        e.tool_frame(1);
        assert!(e.drain().is_empty());
    }

    #[test]
    fn duplicate_tip_edges_are_ignored() {
        let mut e = engine();
        pen(&mut e, 1);
        enter(&mut e, 1, 5.0, 5.0);
        e.tool_frame(1);
        let _ = e.drain();

        e.tool_tip_down(1);
        e.tool_tip_down(1);
        e.tool_tip_down(1);
        e.tool_frame(1);
        let downs = e
            .drain()
            .iter()
            .filter(|ev| matches!(ev, PointerEvent::Down { .. }))
            .count();
        assert_eq!(downs, 1);

        e.tool_tip_up(1);
        e.tool_tip_up(1);
        e.tool_frame(1);
        let ups = e
            .drain()
            .iter()
            .filter(|ev| matches!(ev, PointerEvent::Up { .. }))
            .count();
        assert_eq!(ups, 1);

        // Stray release with no press does nothing.
        e.tool_tip_up(1);
        e.tool_frame(1);
        assert!(e.drain().is_empty());
    }

    #[test]
    fn wrong_surface_proximity_out_does_not_disturb_other_tool() {
        let mut e = engine();
        pen(&mut e, 1);
        pen(&mut e, 2);
        enter(&mut e, 1, 5.0, 5.0);
        let _ = press(&mut e, 1, 5.0, 5.0, 2222);

        // Second tool hovers on another surface and leaves: no events.
        e.tool_proximity_in(2, TABLET, OTHER);
        e.tool_motion(2, 50.0, 50.0);
        e.tool_proximity_out(2);
        e.tool_frame(2);
        assert!(e.drain().is_empty());

        // First tool's stroke continues normally.
        e.tool_motion(1, 6.0, 5.0);
        e.tool_frame(1);
        assert_eq!(
            e.drain(),
            vec![PointerEvent::Move {
                x: 6.0,
                y: 5.0,
                pressure: 2222.0 / 65535.0,
                pressed_button: Some(Button::Left),
                time_ms: None,
                synthetic: false,
            }]
        );
    }

    #[test]
    fn motion_before_release_delivers_final_pressed_move() {
        let mut e = engine();
        pen(&mut e, 1);
        enter(&mut e, 1, 1.0, 1.0);
        let _ = press(&mut e, 1, 1.0, 1.0, 40000);

        e.tool_motion(1, 4.0, 5.0);
        e.tool_pressure(1, 50000);
        e.tool_tip_up(1);
        e.tool_frame(1);
        assert_eq!(
            e.drain(),
            vec![
                PointerEvent::Move {
                    x: 4.0,
                    y: 5.0,
                    pressure: 50000.0 / 65535.0,
                    pressed_button: Some(Button::Left),
                    time_ms: None,
                    synthetic: false,
                },
                PointerEvent::Up {
                    button: Button::Left,
                    x: 4.0,
                    y: 5.0,
                    pressure: 50000.0 / 65535.0,
                    time_ms: None,
                    synthetic: false,
                },
            ]
        );
    }

    #[test]
    fn events_are_coalesced_until_frame_boundary() {
        let mut e = engine();
        pen(&mut e, 1);
        enter(&mut e, 1, 0.0, 0.0);
        e.tool_frame(1);
        let _ = e.drain();

        e.tool_motion(1, 1.0, 1.0);
        e.tool_motion(1, 2.0, 2.0);
        assert!(e.drain().is_empty());
        e.tool_motion(1, 3.0, 3.0);
        e.tool_frame(1);
        assert_eq!(
            e.drain(),
            vec![PointerEvent::Move {
                x: 3.0,
                y: 3.0,
                pressure: 0.0,
                pressed_button: None,
                time_ms: None,
                synthetic: false,
            }]
        );
    }

    #[test]
    fn first_frame_without_motion_does_not_emit_at_origin() {
        let mut e = engine();
        pen(&mut e, 1);
        e.tool_proximity_in(1, TABLET, TARGET);
        e.tool_frame(1);
        assert!(e.drain().is_empty());
        // Even a press cannot invent an origin position; motion is required.
        e.tool_tip_down(1);
        e.tool_frame(1);
        // The protocol sends motion first; if it did not, the default 0,0 is
        // used so the press is not silently dropped.
        assert!(
            e.drain()
                .iter()
                .any(|ev| matches!(ev, PointerEvent::Down { .. }))
        );
    }

    #[test]
    fn tool_removed_releases_and_exits_immediately() {
        let mut e = engine();
        pen(&mut e, 1);
        enter(&mut e, 1, 10.0, 10.0);
        let _ = press(&mut e, 1, 10.0, 10.0, 10000);

        e.tool_removed(1);
        let events = e.drain();
        assert_eq!(
            events,
            vec![
                PointerEvent::Up {
                    button: Button::Left,
                    x: 10.0,
                    y: 10.0,
                    pressure: 10000.0 / 65535.0,
                    time_ms: None,
                    synthetic: true,
                },
                PointerEvent::Exit {
                    x: 10.0,
                    y: 10.0,
                    time_ms: None,
                    synthetic: true,
                },
            ]
        );

        // Tool ids are gone; late events are harmless.
        e.tool_motion(1, 1.0, 1.0);
        e.tool_frame(1);
        e.tool_removed(1);
        assert!(e.drain().is_empty());
    }

    #[test]
    fn forced_loss_discards_unframed_down_up_without_clicks() {
        let p = (10.0, 10.0);
        let setup_with_pending_tap = || {
            let mut e = engine();
            pen(&mut e, 1);
            enter(&mut e, 1, p.0, p.1);
            e.tool_pressure(1, 40000);
            e.tool_frame_at(1, 1000);
            let _ = e.drain();
            // First real framed tap leaves the tool on the target surface.
            e.tool_tip_down(1);
            e.tool_frame_at(1, 1000);
            assert!(e.drain().iter().any(|ev| matches!(
                ev,
                PointerEvent::Down {
                    synthetic: false,
                    ..
                }
            )));
            e.tool_tip_up(1);
            e.tool_frame_at(1, 1050);
            assert!(e.drain().iter().any(|ev| matches!(
                ev,
                PointerEvent::Up {
                    synthetic: false,
                    time_ms: Some(1050),
                    ..
                }
            )));
            // Second down+up is queued without a frame boundary.
            e.tool_tip_down(1);
            e.tool_tip_up(1);
            assert!(e.drain().is_empty());
            e
        };

        let assert_clean_forced_exit = |events: Vec<PointerEvent>| {
            assert!(
                events
                    .iter()
                    .all(|ev| !matches!(ev, PointerEvent::Down { .. } | PointerEvent::Up { .. })),
                "forced loss must discard the unframed down/up pair: {events:?}"
            );
            assert_eq!(
                events,
                vec![PointerEvent::Exit {
                    x: p.0,
                    y: p.1,
                    time_ms: None,
                    synthetic: true,
                }]
            );
        };

        // Tool removal before the frame.
        let mut e = setup_with_pending_tap();
        e.tool_removed(1);
        assert_clean_forced_exit(e.drain());

        // Tablet removal before the frame.
        let mut e = setup_with_pending_tap();
        e.tablet_removed(TABLET);
        assert_clean_forced_exit(e.drain());

        // Disconnect / shutdown force release.
        let mut e = setup_with_pending_tap();
        assert_clean_forced_exit(e.force_release_all());

        // Surface transition before the frame, plus a later frame on the other
        // surface must not resurrect the discarded pair.
        let mut e = setup_with_pending_tap();
        e.tool_proximity_in(1, TABLET, OTHER);
        assert_clean_forced_exit(e.drain());
        e.tool_frame_at(1, 1200);
        assert!(e.drain().is_empty());

        // Never-delivered surface: discarding queued ops emits nothing at all.
        let mut e = engine();
        pen(&mut e, 1);
        enter(&mut e, 1, 5.0, 5.0);
        e.tool_tip_down(1);
        e.tool_tip_up(1);
        e.tool_removed(1);
        assert!(e.drain().is_empty());
    }

    #[test]
    fn forced_loss_releases_previously_delivered_held_buttons_only() {
        let p = (12.0, 14.0);
        // Delivered tip + barrel button, then an unframed release/down left in
        // the incomplete frame. Forced loss must discard the pending edges but
        // still release both previously delivered buttons synthetically.
        let mut e = engine();
        pen(&mut e, 1);
        enter(&mut e, 1, p.0, p.1);
        e.tool_pressure(1, 40000);
        e.tool_tip_down(1);
        e.tool_button(1, BTN_STYLUS, true);
        e.tool_frame_at(1, 1000);
        let initial = e.drain();
        assert!(initial.iter().any(|ev| matches!(
            ev,
            PointerEvent::Down {
                button: Button::Left,
                synthetic: false,
                ..
            }
        )));
        assert!(initial.iter().any(|ev| matches!(
            ev,
            PointerEvent::Down {
                button: Button::Right,
                synthetic: false,
                ..
            }
        )));

        e.tool_tip_up(1);
        e.tool_tip_down(1);
        e.tool_button(1, BTN_STYLUS, false);
        e.tool_button(1, BTN_STYLUS, true);
        assert!(e.drain().is_empty());
        e.tool_removed(1);
        let events = e.drain();
        assert!(
            !events
                .iter()
                .any(|ev| matches!(ev, PointerEvent::Down { .. })),
            "pending down edges must be discarded: {events:?}"
        );
        let ups: Vec<Button> = events
            .iter()
            .filter_map(|ev| match ev {
                PointerEvent::Up {
                    button,
                    synthetic: true,
                    time_ms: None,
                    ..
                } => Some(*button),
                _ => None,
            })
            .collect();
        assert_eq!(ups.len(), 2);
        assert!(ups.contains(&Button::Left));
        assert!(ups.contains(&Button::Right));
        assert!(matches!(
            events.last(),
            Some(PointerEvent::Exit {
                synthetic: true,
                time_ms: None,
                ..
            })
        ));
        assert!(events.iter().all(|ev| ev.is_synthetic()));

        // Side button only (no tip contact): an unframed tip down+up pair is
        // discarded on disconnect while the delivered side button is released.
        let mut e = engine();
        pen(&mut e, 1);
        enter(&mut e, 1, p.0, p.1);
        e.tool_frame_at(1, 1000);
        let _ = e.drain();
        e.tool_pressure(1, 40000);
        e.tool_button(1, BTN_STYLUS2, true);
        e.tool_frame_at(1, 1010);
        let down = e.drain();
        assert!(down.iter().any(|ev| matches!(
            ev,
            PointerEvent::Down {
                button: Button::Middle,
                synthetic: false,
                time_ms: Some(1010),
                ..
            }
        )));
        e.tool_tip_down(1);
        e.tool_tip_up(1);
        let events = e.force_release_all();
        assert!(
            !events
                .iter()
                .any(|ev| matches!(ev, PointerEvent::Down { .. })),
            "unframed tip pair must not become a click: {events:?}"
        );
        assert_eq!(
            events,
            vec![
                PointerEvent::Up {
                    button: Button::Middle,
                    x: p.0,
                    y: p.1,
                    pressure: 40000.0 / 65535.0,
                    time_ms: None,
                    synthetic: true,
                },
                PointerEvent::Exit {
                    x: p.0,
                    y: p.1,
                    time_ms: None,
                    synthetic: true,
                },
            ]
        );
    }

    #[test]
    fn forced_surface_transition_releases_delivered_contact_and_discards_pending() {
        let mut e = engine();
        pen(&mut e, 1);
        enter(&mut e, 1, 9.0, 8.0);
        e.tool_pressure(1, 30000);
        e.tool_tip_down(1);
        e.tool_frame_at(1, 1000);
        let _ = e.drain();

        // An unframed release then a surface transition: discard the pending
        // edge, release the delivered contact synthetically and exit now.
        e.tool_tip_up(1);
        e.tool_proximity_in(1, TABLET, OTHER);
        let events = e.drain();
        assert!(
            events.iter().all(|ev| ev.is_synthetic()),
            "surface transition is forced cleanup: {events:?}"
        );
        assert_eq!(
            events,
            vec![
                PointerEvent::Up {
                    button: Button::Left,
                    x: 9.0,
                    y: 8.0,
                    pressure: 30000.0 / 65535.0,
                    time_ms: None,
                    synthetic: true,
                },
                PointerEvent::Exit {
                    x: 9.0,
                    y: 8.0,
                    time_ms: None,
                    synthetic: true,
                },
            ]
        );
        e.tool_frame_at(1, 1200);
        assert!(e.drain().is_empty());

        // Re-entering the target surface resumes normal real framed input.
        e.tool_proximity_in(1, TABLET, TARGET);
        e.tool_motion(1, 20.0, 21.0);
        e.tool_pressure(1, 1000);
        e.tool_frame_at(1, 1300);
        let events = e.drain();
        assert!(matches!(
            events.as_slice(),
            [PointerEvent::Move {
                x: 20.0,
                y: 21.0,
                pressed_button: None,
                time_ms: Some(1300),
                synthetic: false,
                ..
            }]
        ));
        e.tool_tip_down(1);
        e.tool_frame_at(1, 1350);
        e.tool_tip_up(1);
        e.tool_frame_at(1, 1400);
        let events = e.drain();
        assert!(events.iter().any(|ev| matches!(
            ev,
            PointerEvent::Down {
                synthetic: false,
                time_ms: Some(1350),
                ..
            }
        )));
        assert!(events.iter().any(|ev| matches!(
            ev,
            PointerEvent::Up {
                synthetic: false,
                time_ms: Some(1400),
                ..
            }
        )));
    }

    #[test]
    fn tablet_removed_only_ends_tools_on_that_tablet() {
        let mut e = engine();
        pen(&mut e, 1);
        enter(&mut e, 1, 10.0, 10.0);
        let _ = press(&mut e, 1, 10.0, 10.0, 10000);

        // Removing an unrelated tablet changes nothing.
        e.tablet_removed(999);
        assert!(e.drain().is_empty());

        e.tablet_removed(TABLET);
        let events = e.drain();
        assert!(events.iter().any(|ev| matches!(
            ev,
            PointerEvent::Up {
                button: Button::Left,
                ..
            }
        )));
        assert!(
            events
                .iter()
                .any(|ev| matches!(ev, PointerEvent::Exit { .. }))
        );

        // The tool itself can enter our surface again later.
        enter(&mut e, 1, 20.0, 20.0);
        e.tool_frame(1);
        assert_eq!(
            e.drain(),
            vec![PointerEvent::Move {
                x: 20.0,
                y: 20.0,
                pressure: 0.0,
                pressed_button: None,
                time_ms: None,
                synthetic: false,
            }]
        );
    }

    #[test]
    fn connection_loss_releases_everything() {
        let mut e = engine();
        pen(&mut e, 1);
        enter(&mut e, 1, 10.0, 10.0);
        let _ = press(&mut e, 1, 10.0, 10.0, 10000);

        let events = e.force_release_all();
        assert_eq!(events.len(), 2);
        assert!(matches!(
            events[0],
            PointerEvent::Up {
                button: Button::Left,
                ..
            }
        ));
        assert!(matches!(events[1], PointerEvent::Exit { .. }));
        assert!(e.force_release_all().is_empty());
    }

    #[test]
    fn mouse_and_finger_tools_are_not_synthesized() {
        for tool_type in [TOOL_TYPE_FINGER, TOOL_TYPE_MOUSE, TOOL_TYPE_LENS] {
            let mut e = engine();
            pen_typed(&mut e, 1, tool_type);
            enter(&mut e, 1, 10.0, 10.0);
            e.tool_pressure(1, 12345);
            e.tool_tip_down(1);
            e.tool_button(1, BTN_STYLUS, true);
            e.tool_frame(1);
            e.tool_motion(1, 20.0, 20.0);
            e.tool_frame(1);
            e.tool_tip_up(1);
            e.tool_button(1, BTN_STYLUS, false);
            e.tool_frame(1);
            assert!(
                e.drain().is_empty(),
                "tool type {tool_type:#x} must not double-deliver"
            );
            e.tool_proximity_out(1);
            e.tool_frame(1);
            assert!(e.drain().is_empty());
        }
    }

    #[test]
    fn other_tool_cannot_interleave_while_a_press_is_held() {
        let mut e = engine();
        pen(&mut e, 1);
        pen(&mut e, 2);
        enter(&mut e, 1, 10.0, 10.0);
        let _ = press(&mut e, 1, 10.0, 10.0, 20000);

        // Tool 2 enters our surface and tries to hover/press/draw.
        enter(&mut e, 2, 30.0, 30.0);
        e.tool_tip_down(2);
        e.tool_frame(2);
        assert!(e.drain().is_empty());

        // Tool 1 keeps drawing; tool 2's stray release cannot end it.
        e.tool_motion(1, 11.0, 10.0);
        e.tool_tip_up(2);
        e.tool_frame(2);
        e.tool_frame(1);
        let events = e.drain();
        assert_eq!(events.len(), 1);
        assert!(matches!(
            events[0],
            PointerEvent::Move {
                x: 11.0,
                y: 10.0,
                pressed_button: Some(Button::Left),
                ..
            }
        ));

        e.tool_tip_up(1);
        e.tool_frame(1);
        assert!(e.drain().iter().any(|ev| matches!(
            ev,
            PointerEvent::Up {
                button: Button::Left,
                ..
            }
        )));
    }

    #[test]
    fn unknown_or_extra_events_are_harmless() {
        let mut e = engine();
        // Events for a tool that was never announced.
        e.tool_motion(9, 1.0, 1.0);
        e.tool_pressure(9, 500);
        e.tool_tip_down(9);
        e.tool_button(9, BTN_STYLUS, true);
        e.tool_frame(9);
        e.tool_proximity_out(9);
        e.tool_removed(9);
        assert!(e.drain().is_empty());

        pen(&mut e, 1);
        enter(&mut e, 1, 1.0, 1.0);
        // Non-finite coordinates are rejected.
        e.tool_motion(1, f64::NAN, 1.0);
        e.tool_frame(1);
        assert!(matches!(
            e.drain().as_slice(),
            [PointerEvent::Move { x: 1.0, y: 1.0, .. }]
        ));

        // Unmapped buttons are ignored without latching active state.
        e.tool_button(1, 0x999, true);
        e.tool_frame(1);
        assert!(e.drain().is_empty());
        e.tool_motion(1, 2.0, 2.0);
        e.tool_frame(1);
        assert_eq!(
            e.drain(),
            vec![PointerEvent::Move {
                x: 2.0,
                y: 2.0,
                pressure: 0.0,
                pressed_button: None,
                time_ms: None,
                synthetic: false,
            }]
        );
    }

    #[test]
    fn pressure_boundaries_are_clamped() {
        let mut e = engine();
        pen(&mut e, 1);
        enter(&mut e, 1, 1.0, 1.0);
        e.tool_pressure(1, 0);
        e.tool_tip_down(1);
        e.tool_frame(1);
        let first = e.drain();
        let down = first
            .iter()
            .find(|ev| matches!(ev, PointerEvent::Down { .. }))
            .copied()
            .unwrap();
        assert_eq!(down.pressure(), Some(0.0));

        // Out-of-range values cannot exceed 1.0.
        e.tool_pressure(1, 1_000_000);
        e.tool_motion(1, 2.0, 1.0);
        e.tool_frame(1);
        assert!(matches!(
            e.drain().as_slice(),
            [PointerEvent::Move { pressure, .. }] if approx(*pressure, 1.0)
        ));
    }

    #[test]
    fn batched_frames_keep_distinct_native_timestamps() {
        let mut e = engine();
        pen(&mut e, 1);
        enter(&mut e, 1, 10.0, 10.0);
        e.tool_pressure(1, 20000);
        e.tool_tip_down(1);
        e.tool_frame_at(1, 1_000);
        e.tool_tip_up(1);
        e.tool_frame_at(1, 1_080);
        e.tool_tip_down(1);
        e.tool_frame_at(1, 1_320);
        e.tool_tip_up(1);
        e.tool_frame_at(1, 1_400);

        let times: Vec<Option<u64>> = e
            .drain()
            .into_iter()
            .filter(|ev| matches!(ev, PointerEvent::Down { .. } | PointerEvent::Up { .. }))
            .map(|ev| ev.time_ms())
            .collect();
        assert_eq!(
            times,
            vec![Some(1_000), Some(1_080), Some(1_320), Some(1_400)]
        );
    }

    #[test]
    fn frame_timestamps_unwrap_and_ignore_stale_or_duplicate_frames() {
        let mut e = engine();
        pen(&mut e, 1);
        enter(&mut e, 1, 10.0, 10.0);
        e.tool_pressure(1, 1000);
        e.tool_frame_at(1, 0xffff_fff0);
        let events = e.drain();
        assert!(!events.is_empty());
        assert!(events.iter().all(|ev| ev.time_ms() == Some(0xffff_fff0)));

        // 32-bit wrap: 0xffff_fff0 -> 0x0000_0020 is +48 ms.
        e.tool_motion(1, 11.0, 11.0);
        e.tool_frame_at(1, 0x0000_0020);
        let expected = 0xffff_fff0u64 + 0x30;
        let events = e.drain();
        assert!(events.iter().all(|ev| ev.time_ms() == Some(expected)));

        // Duplicate timestamp stays at the same instant (never advances or
        // rewinds the timeline).
        e.tool_tip_down(1);
        e.tool_frame_at(1, 0x0000_0020);
        let events = e.drain();
        assert!(events.iter().all(|ev| ev.time_ms() == Some(expected)));

        // A stale / backwards frame is clamped to the last trusted time and
        // does not masquerade as a ~49-day forward jump.
        e.tool_motion(1, 12.0, 12.0);
        e.tool_frame_at(1, 0x0000_0010);
        let events = e.drain();
        assert!(events.iter().all(|ev| ev.time_ms() == Some(expected)));

        // The next forward frame continues from the last trusted raw value.
        e.tool_motion(1, 13.0, 13.0);
        e.tool_frame_at(1, 0x0000_0030);
        let expected_next = expected + 0x10;
        let events = e.drain();
        assert!(events.iter().all(|ev| ev.time_ms() == Some(expected_next)));

        // Forced cleanup without a protocol frame is explicitly synthetic and
        // untimed: a stale last frame time must not leak into gesture timing.
        e.tool_removed(1);
        let events = e.drain();
        assert!(!events.is_empty());
        assert!(events.iter().all(|ev| ev.time_ms().is_none()));
        assert!(events.iter().all(|ev| ev.is_synthetic()));
    }

    #[test]
    fn frames_without_timestamp_keep_time_absent() {
        let mut e = engine();
        pen(&mut e, 1);
        enter(&mut e, 1, 1.0, 1.0);
        e.tool_frame(1);
        assert!(e.drain().iter().all(|ev| ev.time_ms().is_none()));
    }

    #[test]
    fn tilt_events_are_accepted_without_affecting_pointer_state() {
        let mut e = engine();
        pen(&mut e, 1);
        e.tool_capability(1, CAPABILITY_TILT);
        enter(&mut e, 1, 1.0, 1.0);
        e.tool_tilt(1, 0.5, -0.25);
        e.tool_frame(1);
        assert_eq!(
            e.drain(),
            vec![PointerEvent::Move {
                x: 1.0,
                y: 1.0,
                pressure: 0.0,
                pressed_button: None,
                time_ms: None,
                synthetic: false,
            }]
        );
    }
}
