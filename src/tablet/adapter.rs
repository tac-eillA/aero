//! Wayland `wp_tablet_v2` protocol attachment.
//!
//! GPUI 0.2.2's Wayland backend never binds `zwp_tablet_manager_v2`, and
//! GNOME/Mutter does not synthesize ordinary `wl_pointer` events for styli.
//! This adapter plugs a *guest* `wayland-backend` connection into GPUI's
//! existing `wl_display` (via `Backend::from_foreign_display`), creates its
//! own registry, binds its own `wl_seat` + `zwp_tablet_manager_v2`, and reads
//! tablet events from a private event queue that is drained without blocking.
//!
//! We deliberately never read from the Wayland socket ourselves: GPUI's
//! calloop source owns reading, and libwayland routes events to the queue of
//! the proxy that received them. Calling `dispatch_pending()` on our private
//! queue plus `flush()` is therefore enough to receive tablet events without
//! competing with GPUI's reader.

use std::collections::HashMap;
use std::ffi::c_void;
use std::io::ErrorKind;

use wayland_backend::client::{Backend, ObjectId, WaylandError};
use wayland_client::protocol::{wl_registry, wl_seat, wl_surface};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop, event_created_child,
};
use wayland_protocols::wp::tablet::zv2::client::{
    zwp_tablet_manager_v2::ZwpTabletManagerV2,
    zwp_tablet_pad_group_v2::{self, ZwpTabletPadGroupV2},
    zwp_tablet_pad_ring_v2::ZwpTabletPadRingV2,
    zwp_tablet_pad_strip_v2::ZwpTabletPadStripV2,
    zwp_tablet_pad_v2::{self, ZwpTabletPadV2},
    zwp_tablet_seat_v2::{self, ZwpTabletSeatV2},
    zwp_tablet_tool_v2::{self, ButtonState, Capability, Type as ToolType, ZwpTabletToolV2},
    zwp_tablet_v2::{self, ZwpTabletV2},
};

use super::engine::{
    CAPABILITY_PRESSURE, CAPABILITY_TILT, Engine, PointerEvent, TOOL_TYPE_AIRBRUSH,
    TOOL_TYPE_BRUSH, TOOL_TYPE_ERASER, TOOL_TYPE_FINGER, TOOL_TYPE_LENS, TOOL_TYPE_MOUSE,
    TOOL_TYPE_PEN, TOOL_TYPE_PENCIL, ToolId,
};

/// Owns the guest Wayland connection and the private event queue.
pub struct Adapter {
    conn: Connection,
    queue: EventQueue<State>,
    state: State,
    dead: bool,
    shutdown_done: bool,
    /// Consecutive polls that produced neither pointer events nor device
    /// presence. Used by the foreground pump to back off while no tablet is
    /// attached instead of waking 125 times per second. Reset on any event.
    idle_polls: u32,
}

struct ToolEntry {
    proxy: ZwpTabletToolV2,
    engine_id: ToolId,
}

struct State {
    engine: Engine,
    registry: Option<wl_registry::WlRegistry>,
    seat: Option<wl_seat::WlSeat>,
    manager: Option<ZwpTabletManagerV2>,
    tablet_seat: Option<ZwpTabletSeatV2>,
    seat_global: Option<(u32, u32)>,
    manager_global: Option<(u32, u32)>,
    tablets: HashMap<ObjectId, ZwpTabletV2>,
    tools: HashMap<ObjectId, ToolEntry>,
    next_tool_id: ToolId,
}

impl Adapter {
    /// Attach to an existing `wl_display` and watch for tablet events on
    /// `surface`. Both pointers come from GPUI's raw window/display handles
    /// and must stay valid for the lifetime of the returned adapter.
    ///
    /// # Safety
    /// `display` must be a live `wl_display*` and `surface` a live
    /// `wl_surface*` belonging to that display.
    pub unsafe fn from_raw(display: *mut c_void, surface: *mut c_void) -> Option<Self> {
        if display.is_null() || surface.is_null() {
            return None;
        }
        // SAFETY: caller guarantees both pointers are live Wayland objects.
        let target_surface = unsafe {
            ObjectId::from_ptr(
                <wl_surface::WlSurface as Proxy>::interface(),
                surface.cast(),
            )
        }
        .ok()?;

        // Guest mode (`owns_display == false`): dropping this backend never
        // closes or disconnects GPUI's display. It gets its own private
        // libwayland event queue.
        let backend = unsafe { Backend::from_foreign_display(display.cast()) };
        let conn = Connection::from_backend(backend);
        let queue = conn.new_event_queue::<State>();
        let qh = queue.handle();

        // Dangling for now; inserted into the state below before any dispatch.
        let registry = conn.display().get_registry(&qh, ());
        let state = State {
            // The engine compares surface protocol IDs. `target_surface` was
            // validated as a real `wl_surface` on this connection above, and
            // its protocol ID is unique among live objects on the connection.
            engine: Engine::new(u64::from(target_surface.protocol_id())),
            registry: Some(registry),
            seat: None,
            manager: None,
            tablet_seat: None,
            seat_global: None,
            manager_global: None,
            tablets: HashMap::new(),
            tools: HashMap::new(),
            next_tool_id: 1,
        };
        let adapter = Self {
            conn,
            queue,
            state,
            dead: false,
            shutdown_done: false,
            idle_polls: 0,
        };
        // Send wl_display.get_registry so the compositor advertises globals.
        let _ = adapter.conn.flush();
        Some(adapter)
    }

    pub fn is_dead(&self) -> bool {
        self.dead
    }

    /// True after the owning session called `shutdown()` on a still-live
    /// connection (e.g. the window closed during a dispatched pen event).
    /// A dead connection reports `false` here so its final release events are
    /// still delivered to the closing window.
    pub fn is_shutting_down(&self) -> bool {
        self.shutdown_done && !self.dead
    }

    /// True once the compositor has advertised at least one tablet or tool
    /// object (even if no tool is currently in proximity). Keeps hover/tool
    /// setup responsive without treating an empty session as active.
    pub fn has_known_device(&self) -> bool {
        !self.state.tablets.is_empty() || !self.state.tools.is_empty()
    }

    /// True while an engine tool is hovering/pressing on the target surface or
    /// has queued frame operations waiting to be dispatched.
    pub fn input_active(&self) -> bool {
        self.state.engine.is_input_active()
    }

    /// Number of consecutive idle polls (no events, no known devices).
    pub fn idle_polls(&self) -> u32 {
        self.idle_polls
    }

    /// Nonblocking: dispatch everything already queued on our private queue,
    /// flush outgoing requests, and return pointer transitions. A flush
    /// `WouldBlock` is not fatal and is retried on the next pump tick; any
    /// other dispatch/flush error marks the adapter dead after releasing all
    /// held buttons.
    pub fn poll(&mut self) -> Vec<PointerEvent> {
        if self.dead {
            return Vec::new();
        }
        if self.queue.dispatch_pending(&mut self.state).is_err() {
            return self.fail();
        }
        if let Err(error) = self.conn.flush()
            && !is_retryable_flush_error(&error)
        {
            return self.fail();
        }

        let events = self.state.drain_events();
        if self.has_known_device() {
            self.idle_polls = 0;
        } else if events.is_empty() {
            self.idle_polls = self.idle_polls.saturating_add(1);
        } else {
            self.idle_polls = 0;
        }
        events
    }

    fn fail(&mut self) -> Vec<PointerEvent> {
        self.dead = true;
        // Finish every tool so the editor receives releases for anything that
        // was held when the compositor went away. `force_release_all` already
        // drains the engine; pending ops from a half-received frame are stale
        // once the connection is gone.
        let events = self.state.engine.force_release_all();
        self.shutdown();
        events
    }

    /// Destroy all client-side proxies in dependency order and push the
    /// destructor requests to the compositor. Safe to call multiple times and
    /// from `Drop`. Must run before GPUI disconnects the shared `wl_display`.
    pub fn shutdown(&mut self) {
        if self.shutdown_done {
            return;
        }
        self.shutdown_done = true;

        // Release any in-flight pointer state (normally already empty because
        // the session is dropped while closing the window).
        let _ = self.state.engine.force_release_all();

        // Children before parents: tools, tablets, tablet seat, manager,
        // seat, registry. Sending a destructor request makes wayland-backend
        // remove the client-side proxy immediately.
        for (_, entry) in self.state.tools.drain() {
            entry.proxy.destroy();
        }
        for (_, tablet) in self.state.tablets.drain() {
            tablet.destroy();
        }
        if let Some(tablet_seat) = self.state.tablet_seat.take() {
            tablet_seat.destroy();
        }
        if let Some(manager) = self.state.manager.take() {
            manager.destroy();
        }
        if let Some(seat) = self.state.seat.take()
            && seat.version() >= 5
        {
            seat.release();
        }
        // `wl_registry` has no destructor request; dropping the proxy is all
        // the protocol allows.
        let _ = self.state.registry.take();
        // Best effort: on a dead connection these fail harmlessly.
        let _ = self.conn.flush();
    }
}

impl Drop for Adapter {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl State {
    fn drain_events(&mut self) -> Vec<PointerEvent> {
        self.engine.drain()
    }

    fn maybe_create_tablet_seat(&mut self, qh: &QueueHandle<State>) {
        if self.tablet_seat.is_some() {
            return;
        }
        if let (Some(seat), Some(manager)) = (self.seat.as_ref(), self.manager.as_ref()) {
            self.tablet_seat = Some(manager.get_tablet_seat(seat, qh, ()));
        }
    }

    /// Tear down tablet-seat children because the seat or manager global went
    /// away. Releases any held buttons first so the UI cannot stick.
    fn teardown_tablet_seat(&mut self) {
        for (_, entry) in self.tools.drain() {
            self.engine.tool_removed(entry.engine_id);
            entry.proxy.destroy();
        }
        for (_, tablet) in self.tablets.drain() {
            tablet.destroy();
        }
        if let Some(tablet_seat) = self.tablet_seat.take() {
            tablet_seat.destroy();
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => {
                if interface == "wl_seat" && state.seat.is_none() {
                    let bind_version = version.clamp(1, 9);
                    state.seat_global = Some((name, bind_version));
                    state.seat =
                        Some(registry.bind::<wl_seat::WlSeat, _, _>(name, bind_version, qh, ()));
                    state.maybe_create_tablet_seat(qh);
                } else if interface == "zwp_tablet_manager_v2" && state.manager.is_none() {
                    let bind_version = 1;
                    state.manager_global = Some((name, bind_version));
                    state.manager =
                        Some(registry.bind::<ZwpTabletManagerV2, _, _>(name, bind_version, qh, ()));
                    state.maybe_create_tablet_seat(qh);
                }
            }
            wl_registry::Event::GlobalRemove { name } => {
                let seat_removed = state.seat_global.is_some_and(|(n, _)| n == name);
                let manager_removed = state.manager_global.is_some_and(|(n, _)| n == name);
                if seat_removed || manager_removed {
                    state.teardown_tablet_seat();
                }
                if seat_removed {
                    state.seat_global = None;
                    if let Some(seat) = state.seat.take()
                        && seat.version() >= 5
                    {
                        seat.release();
                    }
                }
                if manager_removed {
                    state.manager_global = None;
                    if let Some(manager) = state.manager.take() {
                        manager.destroy();
                    }
                }
                // If a compositor re-advertises the globals later and the
                // other half is still alive, bind the tablet seat again. With
                // one half gone there is nothing to attach to until the next
                // Global event arrives.
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for State {
    fn event(
        _: &mut Self,
        _: &wl_seat::WlSeat,
        _: wl_seat::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // Capabilities and seat name are irrelevant: tablet-v2 addresses the
        // seat only to find its tablets.
    }
}

delegate_noop!(State: ignore ZwpTabletManagerV2);

impl Dispatch<ZwpTabletSeatV2, ()> for State {
    fn event(
        state: &mut Self,
        _: &ZwpTabletSeatV2,
        event: zwp_tablet_seat_v2::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_tablet_seat_v2::Event::TabletAdded { id } => {
                state.tablets.insert(id.id(), id);
            }
            zwp_tablet_seat_v2::Event::ToolAdded { id } => {
                let engine_id = state.next_tool_id;
                state.next_tool_id = state.next_tool_id.wrapping_add(1).max(1);
                state.engine.tool_added(engine_id);
                state.tools.insert(
                    id.id(),
                    ToolEntry {
                        proxy: id,
                        engine_id,
                    },
                );
            }
            zwp_tablet_seat_v2::Event::PadAdded { id } => {
                // Pad buttons/rings/strips are not part of pen pressure or
                // drawing; destroy immediately so no child objects accumulate.
                id.destroy();
            }
            _ => {}
        }
    }

    event_created_child!(State, ZwpTabletSeatV2, [
        zwp_tablet_seat_v2::EVT_TABLET_ADDED_OPCODE => (ZwpTabletV2, ()),
        zwp_tablet_seat_v2::EVT_TOOL_ADDED_OPCODE => (ZwpTabletToolV2, ()),
        zwp_tablet_seat_v2::EVT_PAD_ADDED_OPCODE => (ZwpTabletPadV2, ()),
    ]);
}

impl Dispatch<ZwpTabletV2, ()> for State {
    fn event(
        state: &mut Self,
        tablet: &ZwpTabletV2,
        event: zwp_tablet_v2::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwp_tablet_v2::Event::Removed = event {
            let token = u64::from(tablet.id().protocol_id());
            state.engine.tablet_removed(token);
            state.tablets.remove(&tablet.id());
            tablet.destroy();
        }
    }
}

impl Dispatch<ZwpTabletToolV2, ()> for State {
    fn event(
        state: &mut Self,
        tool: &ZwpTabletToolV2,
        event: zwp_tablet_tool_v2::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let tool_object = tool.id();
        let Some(entry) = state.tools.get(&tool_object) else {
            return;
        };
        let tid = entry.engine_id;

        match event {
            zwp_tablet_tool_v2::Event::Type { tool_type } => {
                let raw = match tool_type {
                    WEnum::Value(ToolType::Pen) => TOOL_TYPE_PEN,
                    WEnum::Value(ToolType::Eraser) => TOOL_TYPE_ERASER,
                    WEnum::Value(ToolType::Brush) => TOOL_TYPE_BRUSH,
                    WEnum::Value(ToolType::Pencil) => TOOL_TYPE_PENCIL,
                    WEnum::Value(ToolType::Airbrush) => TOOL_TYPE_AIRBRUSH,
                    WEnum::Value(ToolType::Finger) => TOOL_TYPE_FINGER,
                    WEnum::Value(ToolType::Mouse) => TOOL_TYPE_MOUSE,
                    WEnum::Value(ToolType::Lens) => TOOL_TYPE_LENS,
                    WEnum::Unknown(raw) => raw,
                    _ => 0,
                };
                state.engine.tool_type(tid, raw);
            }
            zwp_tablet_tool_v2::Event::Capability { capability } => {
                let raw = match capability {
                    WEnum::Value(Capability::Tilt) => CAPABILITY_TILT,
                    WEnum::Value(Capability::Pressure) => CAPABILITY_PRESSURE,
                    WEnum::Unknown(raw) => raw,
                    _ => 0,
                };
                state.engine.tool_capability(tid, raw);
            }
            zwp_tablet_tool_v2::Event::Done => {
                state.engine.tool_done(tid);
            }
            zwp_tablet_tool_v2::Event::Removed => {
                if let Some(entry) = state.tools.remove(&tool_object) {
                    state.engine.tool_removed(entry.engine_id);
                    entry.proxy.destroy();
                }
            }
            zwp_tablet_tool_v2::Event::ProximityIn {
                tablet, surface, ..
            } => {
                state.engine.tool_proximity_in(
                    tid,
                    u64::from(tablet.id().protocol_id()),
                    u64::from(surface.id().protocol_id()),
                );
            }
            zwp_tablet_tool_v2::Event::ProximityOut => {
                state.engine.tool_proximity_out(tid);
            }
            zwp_tablet_tool_v2::Event::Down { .. } => {
                state.engine.tool_tip_down(tid);
            }
            zwp_tablet_tool_v2::Event::Up => {
                state.engine.tool_tip_up(tid);
            }
            zwp_tablet_tool_v2::Event::Motion { x, y } => {
                state.engine.tool_motion(tid, x, y);
            }
            zwp_tablet_tool_v2::Event::Pressure { pressure } => {
                state.engine.tool_pressure(tid, pressure);
            }
            zwp_tablet_tool_v2::Event::Tilt { tilt_x, tilt_y } => {
                state.engine.tool_tilt(tid, tilt_x, tilt_y);
            }
            zwp_tablet_tool_v2::Event::Button {
                button,
                state: button_state,
                ..
            } => match button_state {
                WEnum::Value(ButtonState::Pressed) => state.engine.tool_button(tid, button, true),
                WEnum::Value(ButtonState::Released) => state.engine.tool_button(tid, button, false),
                _ => {}
            },
            zwp_tablet_tool_v2::Event::Frame { time } => {
                state.engine.tool_frame_at(tid, time);
            }
            // Hardware descriptors and axes we do not translate yet.
            _ => {}
        }
    }
}

// Pads attached to a tablet are intentionally ignored, but their events still
// create child objects. Implement the child hooks and destroy the children on
// arrival so protocol dispatch can never panic on a compositor that sends pad
// events before processing our pad destroy request.
impl Dispatch<ZwpTabletPadV2, ()> for State {
    fn event(
        _: &mut Self,
        _: &ZwpTabletPadV2,
        event: zwp_tablet_pad_v2::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwp_tablet_pad_v2::Event::Group { pad_group } = event {
            pad_group.destroy();
        }
    }

    event_created_child!(State, ZwpTabletPadV2, [
        zwp_tablet_pad_v2::EVT_GROUP_OPCODE => (ZwpTabletPadGroupV2, ()),
    ]);
}

impl Dispatch<ZwpTabletPadGroupV2, ()> for State {
    fn event(
        _: &mut Self,
        _: &ZwpTabletPadGroupV2,
        event: zwp_tablet_pad_group_v2::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_tablet_pad_group_v2::Event::Ring { ring } => ring.destroy(),
            zwp_tablet_pad_group_v2::Event::Strip { strip } => strip.destroy(),
            _ => {}
        }
    }

    event_created_child!(State, ZwpTabletPadGroupV2, [
        zwp_tablet_pad_group_v2::EVT_RING_OPCODE => (ZwpTabletPadRingV2, ()),
        zwp_tablet_pad_group_v2::EVT_STRIP_OPCODE => (ZwpTabletPadStripV2, ()),
    ]);
}

delegate_noop!(State: ignore ZwpTabletPadRingV2);
delegate_noop!(State: ignore ZwpTabletPadStripV2);

/// A full socket is the only flush failure that leaves the connection usable;
/// retry it on the next foreground pump tick rather than disabling the tablet.
fn is_retryable_flush_error(error: &WaylandError) -> bool {
    matches!(error, WaylandError::Io(error) if error.kind() == ErrorKind::WouldBlock)
}

#[cfg(test)]
mod tests {
    use std::io::{Error, ErrorKind};

    use wayland_backend::client::WaylandError;
    use wayland_backend::protocol::ProtocolError;

    use super::is_retryable_flush_error;

    #[test]
    fn flush_would_block_retries_while_fatal_errors_kill_adapter() {
        let would_block = WaylandError::Io(Error::new(ErrorKind::WouldBlock, "socket full"));
        assert!(is_retryable_flush_error(&would_block));

        for kind in [
            ErrorKind::BrokenPipe,
            ErrorKind::ConnectionReset,
            ErrorKind::Interrupted,
        ] {
            let fatal = WaylandError::Io(Error::new(kind, "connection lost"));
            assert!(
                !is_retryable_flush_error(&fatal),
                "{kind:?} must mark the adapter dead"
            );
        }

        let protocol = WaylandError::Protocol(ProtocolError {
            code: 1,
            object_id: 2,
            object_interface: "zwp_tablet_manager_v2".into(),
            message: "protocol error".into(),
        });
        assert!(!is_retryable_flush_error(&protocol));
    }
}
