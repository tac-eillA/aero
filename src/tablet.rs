//! Native pen-pressure adapter for aero.
//!
//! GPUI 0.2.2's mouse events carry no pressure or pen/tool information, and
//! its Wayland backend does not bind `zwp_tablet_manager_v2`. On native
//! GNOME/Mutter Wayland, a stylus therefore produces no drawing-capable input
//! at all. This module bridges that gap without touching GPUI's internals.
//!
//! # Linux Wayland backend
//!
//! * A guest `wayland-backend` connection is attached to GPUI's existing
//!   `wl_display` (using the raw window/display handles, guarded by
//!   `gpui::guess_compositor() == "Wayland"`).
//! * It creates a **private** registry, binds its own `wl_seat` and
//!   `zwp_tablet_manager_v2`, and receives tablet-v2 events on a private
//!   Wayland event queue. A foreground timer drains that queue non-blockingly
//!   (`dispatch_pending` + `flush`) every 8 ms; it never reads the Wayland
//!   socket, so GPUI's calloop reader is never competed with.
//! * Tablet frames are filtered to the exact window surface and decoded by a
//!   pure state machine ([`engine`]) into pointer transitions that are
//!   re-dispatched as ordinary GPUI mouse events (see below).
//!
//! # Dispatch into GPUI (Wayland)
//!
//! Tablet frames are re-dispatched on the foreground thread as ordinary
//! `PlatformInput::MouseMove` / `MouseDown` / `MouseUp` / `MouseExited` events
//! through `Window::dispatch_event`, with [`current_pressure`] and
//! [`is_eraser`] scoped around each call. The editor therefore needs **no
//! special tablet event plumbing**: pen input arrives at the same GPUI mouse
//! listeners as a mouse, including Draw mode, tap/rectangle gestures,
//! selection, and every UI control (e.g. the Run button on the canvas rail).
//! `ink::pointer_pressure()` picks up real pressure via
//! [`current_pressure`]; ordinary mouse events keep the `1.0` fallback.
//!
//! `Window::dispatch_event` is `pub` in GPUI 0.2.2 but returns a
//! `pub(crate)` `DispatchEventResult`, which rustc rejects from downstream
//! crates (E0603). aero therefore carries a tiny compatibility patch in
//! `vendor/gpui` (exact 0.2.2 source, only that struct made public; see
//! `vendor/gpui/README.aero.md`).
//!
//! Keep the [`TabletSession`] alive with the window (as `AeroApp` does) so
//! dropping it destroys every Wayland proxy while GPUI's display is still
//! connected.
//!
//! # Platform back-ends
//!
//! * **Linux Wayland** – the guest tablet-v2 adapter above.
//! * **Linux X11 / XWayland** – [`x11`] observes the XInput2 pointer events
//!   GPUI already delivers to its own window through the minimal vendored
//!   GPUI `x11_input` hook and publishes real pen pressure/eraser state
//!   synchronously with each delivered event while leaving GPUI's mouse event
//!   stream untouched (X11 keeps separate mouse events for taps). No raw GPUI
//!   handles are requested on X11, no global input is selected, no pointer grab
//!   is requested, and no second event connection/background thread is used;
//!   the only extra connection is metadata-only (device type/axis queries)
//!   and never selects events. The app currently owns one native window;
//!   backend leases share that single foreground hook and teardown is
//!   immediate when the last session drops.
//! * **macOS / Windows** – [`macos`] / [`windows`] install app-local pen
//!   observers that annotate GPUI's existing mouse events. Their `Monitor`s
//!   are owned by [`TabletSession`].
//!
//! # Platform-neutral API
//!
//! * [`current_pressure`] – `Option<f32>` in `0.0..=1.0`: scoped pressure,
//!   else the active platform back-end's sample (X11/macOS/Windows), else
//!   `None` for ordinary mouse input.
//! * [`is_eraser`] – `true` while the active pen sample is an eraser tip
//!   (scoped Wayland eraser mapping or the platform back-end's state).
//! * [`with_pressure`] / [`with_eraser`] / [`with_pen_state`] – scoped state.
//! * [`TabletSession::start`] – initialise the backend for a window (Wayland
//!   adapter, X11 foreground hook, or macOS/Windows monitor; `None` on
//!   unsupported compositors/headless sessions).
//!
//! # Window ownership
//!
//! The application currently owns one native window and keeps one
//! [`TabletSession`] alive for it (as `AeroApp` does). There is deliberately
//! no multi-window tablet manager: the Wayland adapter filters frames to the
//! single target surface stored at construction, and the X11 backend is a
//! process-local, reference-counted hook over GPUI's own delivered window
//! events. Duplicate X11 session leases share that one hook/backend instead of
//! opening duplicate connections, and the last drop removes the hook, clears
//! all pressure/eraser state and closes the metadata connection immediately.
//! The Wayland pump holds only a `Weak` adapter reference, uses an adaptive
//! timer (8 ms active, 16 ms attached/hoverless, backing off to 100 ms with no
//! tablet or tool objects), and restores all scoped pressure/eraser/event-time
//! state even on unwind.

use std::cell::Cell;
use std::time::Duration;

thread_local! {
    static CURRENT_PRESSURE: Cell<Option<f32>> = const { Cell::new(None) };
    static CURRENT_ERASER: Cell<Option<bool>> = const { Cell::new(None) };
    static CURRENT_EVENT_TIME: Cell<Option<Duration>> = const { Cell::new(None) };
    /// Monotonic counter bumped whenever a native pointer stream is
    /// interrupted (forced release, proximity loss, device/surface change, or
    /// X11 device change). The capture gesture observes it to invalidate
    /// pending taps without needing any global input.
    static INPUT_INTERRUPTION_EPOCH: Cell<u64> = const { Cell::new(0) };
}

/// Current interruption epoch for this foreground thread. Region state stores
/// the epoch it last observed so an interruption between two contacts prevents
/// them from pairing as a double-tap.
pub(crate) fn input_interruption_epoch() -> u64 {
    INPUT_INTERRUPTION_EPOCH.with(Cell::get)
}

/// Record that the active native pointer stream was interrupted. Any pending
/// capture tap is invalidated before the next contact is evaluated.
pub(crate) fn note_input_interruption() {
    INPUT_INTERRUPTION_EPOCH.with(|epoch| epoch.set(epoch.get().wrapping_add(1)));
}

/// Pressure of the native pen event currently being handled, in
/// `0.0..=1.0`, or `None` when the current event came from a mouse/keyboard or
/// no pressure sample exists.
///
/// Resolution order:
/// 1. pressure explicitly scoped with [`with_pressure`] (Wayland GPUI
///    dispatch);
/// 2. the active platform back-end's live sample (`x11::current_pressure()`
///    on Linux X11/XWayland, `macos::current_pressure()` on macOS,
///    `windows::current_pressure()` on Windows);
/// 3. `None` (ordinary mouse fallback).
///
/// `Some(0.0)` is a valid real pressure (a pressure-capable pen pressing with
/// zero force, or a tool whose initial contact reports zero); only `None`
/// means "not a native tablet event, use the mouse fallback".
pub fn current_pressure() -> Option<f32> {
    CURRENT_PRESSURE
        .with(Cell::get)
        .or_else(platform_fallback_pressure)
}

/// True while the active pen sample is an eraser tip.
///
/// Uses scoped state when present ([`with_eraser`], where the Wayland adapter
/// maps the eraser tip and `BTN_STYLUS` to the right mouse button); otherwise
/// falls back to the platform back-end (`x11::is_eraser()`,
/// `macos::is_eraser()`, `windows::is_eraser()`), and is `false` for ordinary
/// mouse input.
pub fn is_eraser() -> bool {
    CURRENT_ERASER
        .with(Cell::get)
        .unwrap_or_else(platform_fallback_eraser)
}

#[cfg(target_os = "linux")]
fn platform_fallback_pressure() -> Option<f32> {
    x11::current_pressure()
}

#[cfg(target_os = "macos")]
fn platform_fallback_pressure() -> Option<f32> {
    macos::current_pressure()
}

#[cfg(target_os = "windows")]
fn platform_fallback_pressure() -> Option<f32> {
    windows::current_pressure()
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
fn platform_fallback_pressure() -> Option<f32> {
    None
}

#[cfg(target_os = "linux")]
fn platform_fallback_eraser() -> bool {
    x11::is_eraser()
}

#[cfg(target_os = "macos")]
fn platform_fallback_eraser() -> bool {
    macos::is_eraser()
}

#[cfg(target_os = "windows")]
fn platform_fallback_eraser() -> bool {
    windows::is_eraser()
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
fn platform_fallback_eraser() -> bool {
    false
}

/// Run `f` while [`current_pressure`] reports `pressure` (clamped to
/// `0.0..=1.0`). Restores the previous scoped value afterwards, even on
/// unwind. Passing `None` leaves resolution to the platform fallback.
pub fn with_pressure<R>(pressure: Option<f32>, f: impl FnOnce() -> R) -> R {
    let normalized = pressure.map(|p| {
        if p.is_finite() {
            p.clamp(0.0, 1.0)
        } else {
            0.0
        }
    });
    let previous = CURRENT_PRESSURE.with(|cell| cell.replace(normalized));
    let _restore = PressureGuard(previous);
    f()
}

/// Native Wayland frame timestamp of the pen event currently being dispatched,
/// if any. Ordinary mouse/keyboard events and non-Wayland backends yield
/// `None`, in which case the editor falls back to its local gesture clock.
pub fn current_event_time() -> Option<Duration> {
    CURRENT_EVENT_TIME.with(Cell::get)
}

/// Run `f` while [`current_event_time`] reports `time`. Restores the previous
/// scoped value afterwards, even on unwind.
pub fn with_event_time<R>(time: Option<Duration>, f: impl FnOnce() -> R) -> R {
    let previous = CURRENT_EVENT_TIME.with(|cell| cell.replace(time));
    let _restore = EventTimeGuard(previous);
    f()
}

/// Run `f` while [`is_eraser`] reports `eraser`. Restores the previous scoped
/// value afterwards, even on unwind.
pub fn with_eraser<R>(eraser: bool, f: impl FnOnce() -> R) -> R {
    let previous = CURRENT_ERASER.with(|cell| cell.replace(Some(eraser)));
    let _restore = EraserGuard(previous);
    f()
}

/// Scope both pressure and eraser for one native pen frame.
pub fn with_pen_state<R>(pressure: Option<f32>, eraser: bool, f: impl FnOnce() -> R) -> R {
    with_pressure(pressure, || with_eraser(eraser, f))
}

struct PressureGuard(Option<f32>);

impl Drop for PressureGuard {
    fn drop(&mut self) {
        CURRENT_PRESSURE.with(|cell| cell.set(self.0));
    }
}

struct EraserGuard(Option<bool>);

impl Drop for EraserGuard {
    fn drop(&mut self) {
        CURRENT_ERASER.with(|cell| cell.set(self.0));
    }
}

struct EventTimeGuard(Option<Duration>);

impl Drop for EventTimeGuard {
    fn drop(&mut self) {
        CURRENT_EVENT_TIME.with(|cell| cell.set(self.0));
    }
}

#[cfg(target_os = "linux")]
mod adapter;
#[cfg(any(target_os = "linux", test))]
pub(crate) mod engine;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "linux")]
mod x11;

#[cfg(target_os = "linux")]
mod platform {
    use std::cell::RefCell;
    use std::rc::{Rc, Weak};
    use std::time::Duration;

    use gpui::{
        App, AsyncWindowContext, Context, Modifiers, MouseButton, MouseDownEvent, MouseExitEvent,
        MouseMoveEvent, MouseUpEvent, PlatformInput, WeakEntity, Window, point, px,
    };

    use super::adapter::Adapter;
    use super::engine::{Button as EngineButton, PointerEvent};
    use super::x11;
    use super::{with_event_time, with_pen_state};

    /// Tablet frames are drained on a foreground timer. 8 ms keeps active pen
    /// latency low (pen digitisers commonly report at 100–240 Hz) while
    /// remaining a sleeping async timer rather than a busy loop. The timer is
    /// adaptive: an attached-but-hoverless device polls at 16 ms, and with no
    /// tablet/tool objects at all the interval backs off to 100 ms (10 wakes/s
    /// instead of 125) while resetting immediately when any event arrives.
    const ACTIVE_PUMP_INTERVAL: Duration = Duration::from_millis(8);
    const ATTACHED_PUMP_INTERVAL: Duration = Duration::from_millis(16);
    const IDLE_PUMP_BASE: Duration = Duration::from_millis(8);
    const IDLE_PUMP_MAX: Duration = Duration::from_millis(100);

    fn pump_interval_for(active: bool, has_known_device: bool, idle_polls: u32) -> Duration {
        if active {
            return ACTIVE_PUMP_INTERVAL;
        }
        if has_known_device {
            return ATTACHED_PUMP_INTERVAL;
        }
        let shift = idle_polls.min(4);
        IDLE_PUMP_BASE
            .saturating_mul(1u32 << shift)
            .min(IDLE_PUMP_MAX)
    }

    /// Keeps the native tablet backend alive for one window.
    ///
    /// * On Wayland it owns the guest tablet-v2 adapter. Store the session in
    ///   the window's root view (as `AeroApp` does) so it is dropped while
    ///   GPUI's Wayland connection is still alive: dropping sends destructor
    ///   requests for every adapter proxy and detaches the private queue
    ///   before the display is disconnected.
    /// * On X11/XWayland it holds a lease on the process-local foreground hook
    ///   installed via `x11::install()` (observing the XInput2 events GPUI
    ///   already selected on its own window) and releases it via
    ///   `x11::shutdown()` on drop (RAII). There is no second input thread or
    ///   event selection; only device metadata is queried over a metadata-only
    ///   connection. No raw GPUI window/display handles are touched on X11
    ///   (they panic).
    pub struct TabletSession {
        wayland: Option<Rc<RefCell<Adapter>>>,
        x11: bool,
    }

    impl TabletSession {
        /// Initialise native tablet pressure for `window`, if supported.
        ///
        /// Chooses the backend from `gpui::guess_compositor()` before touching
        /// any raw handle: Wayland attaches the tablet-v2 guest adapter, X11
        /// starts the XInput2 backend, and headless/unknown sessions return
        /// `None`. Never panics on unsupported compositors.
        pub fn start<T: 'static>(window: &mut Window, cx: &mut Context<T>) -> Option<Self> {
            match gpui::guess_compositor() {
                "Wayland" => Self::start_wayland(window, cx),
                "X11" => {
                    // Never request GPUI raw handles on X11: its
                    // `window_handle`/`display_handle` impls panic there.
                    if x11::install() {
                        Some(Self {
                            wayland: None,
                            x11: true,
                        })
                    } else {
                        None
                    }
                }
                _ => None,
            }
        }

        fn start_wayland<T: 'static>(window: &mut Window, cx: &mut Context<T>) -> Option<Self> {
            let adapter = Rc::new(RefCell::new(Adapter::from_window(window)?));
            let weak_adapter: Weak<RefCell<Adapter>> = Rc::downgrade(&adapter);
            // Target the window itself rather than updating the root view
            // entity: `window_handle.update` hands us `&mut Window` and `&mut
            // App` with no entity leased, so a pen click on a control that
            // updates AeroApp (e.g. the Chat tab, Run, Build) cannot re-enter
            // an already-borrowed root view and panic.
            let window_handle = window.window_handle();

            // Foreground-only pump: `Weak` keeps the task from extending the
            // adapter's lifetime past the session/window.
            cx.spawn_in(
                window,
                async move |_view: WeakEntity<T>, cx: &mut AsyncWindowContext| {
                    loop {
                        let interval = {
                            let Some(adapter) = weak_adapter.upgrade() else {
                                break;
                            };
                            let adapter = adapter.borrow();
                            pump_interval_for(
                                adapter.input_active(),
                                adapter.has_known_device(),
                                adapter.idle_polls(),
                            )
                        };
                        cx.background_executor().timer(interval).await;
                        let Some(adapter) = weak_adapter.upgrade() else {
                            break;
                        };
                        let alive = window_handle
                            .update(cx, |_root, window, cx| {
                                pump(&adapter, window, cx);
                            })
                            .is_ok();
                        if !alive || adapter.borrow().is_dead() {
                            break;
                        }
                    }
                },
            )
            .detach();

            Some(Self {
                wayland: Some(adapter),
                x11: false,
            })
        }
    }

    impl Drop for TabletSession {
        fn drop(&mut self) {
            if let Some(adapter) = &self.wayland {
                // Destroy all proxies while GPUI's wl_display is still
                // connected. The background task only holds a Weak, so the
                // adapter itself drops right after this when no pump is in
                // flight.
                adapter.borrow_mut().shutdown();
            }
            if self.x11 {
                // Release this foreground hook lease. The last lease removes
                // the GPUI hook, clears pressure/eraser state and closes the
                // metadata-only X11 connection synchronously.
                x11::shutdown();
            }
        }
    }

    impl Adapter {
        /// Build the adapter from GPUI's raw Wayland handles.
        ///
        /// The compositor check MUST happen before requesting raw handles:
        /// GPUI 0.2.2's X11 window handle implementation panics instead of
        /// reporting `Unavailable`.
        pub fn from_window(window: &mut Window) -> Option<Self> {
            use raw_window_handle::{
                HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle,
            };

            if gpui::guess_compositor() != "Wayland" {
                return None;
            }

            let raw_window = <Window as HasWindowHandle>::window_handle(window)
                .ok()?
                .as_raw();
            let raw_display = <Window as HasDisplayHandle>::display_handle(window)
                .ok()?
                .as_raw();
            let (RawWindowHandle::Wayland(win), RawDisplayHandle::Wayland(display)) =
                (raw_window, raw_display)
            else {
                return None;
            };

            let surface = win.surface.as_ptr();
            let display = display.display.as_ptr();
            // SAFETY: both pointers belong to GPUI's live Wayland connection
            // for as long as the window exists; the guest backend never owns
            // or disconnects the display.
            unsafe { Self::from_raw(display, surface) }
        }
    }

    fn to_gpui_button(button: EngineButton) -> MouseButton {
        match button {
            EngineButton::Left => MouseButton::Left,
            EngineButton::Right => MouseButton::Right,
            EngineButton::Middle => MouseButton::Middle,
        }
    }

    /// Whether this pointer transition represents an active eraser (eraser
    /// tip or the lower stylus barrel button, both mapped to `Right`).
    fn is_eraser_event(event: &PointerEvent) -> bool {
        match event {
            PointerEvent::Down { button, .. } | PointerEvent::Up { button, .. } => {
                *button == EngineButton::Right
            }
            PointerEvent::Move { pressed_button, .. } => {
                *pressed_button == Some(EngineButton::Right)
            }
            PointerEvent::Exit { .. } => false,
        }
    }

    fn to_platform_input(event: PointerEvent, modifiers: Modifiers) -> PlatformInput {
        match event {
            PointerEvent::Move {
                x,
                y,
                pressed_button,
                ..
            } => PlatformInput::MouseMove(MouseMoveEvent {
                position: point(px(x as f32), px(y as f32)),
                pressed_button: pressed_button.map(to_gpui_button),
                modifiers,
            }),
            PointerEvent::Down { x, y, button, .. } => PlatformInput::MouseDown(MouseDownEvent {
                button: to_gpui_button(button),
                position: point(px(x as f32), px(y as f32)),
                modifiers,
                click_count: 1,
                first_mouse: false,
            }),
            PointerEvent::Up { x, y, button, .. } => PlatformInput::MouseUp(MouseUpEvent {
                button: to_gpui_button(button),
                position: point(px(x as f32), px(y as f32)),
                modifiers,
                click_count: 1,
            }),
            PointerEvent::Exit { x, y, .. } => PlatformInput::MouseExited(MouseExitEvent {
                position: point(px(x as f32), px(y as f32)),
                pressed_button: None,
                modifiers,
            }),
        }
    }

    fn dispatch_pointer_event(event: PointerEvent, window: &mut Window, cx: &mut App) {
        let pressure = event.pressure();
        let eraser = is_eraser_event(&event);
        // Forced/synthetic engine events never carry a usable gesture time,
        // and every forced loss/surface transition is emitted as synthetic
        // untimed cleanup. Bump the interruption epoch before handing any
        // synthetic event or surface exit to the editor so an in-flight or
        // pending tap is invalidated before the forced delivery is observed.
        let synthetic = event.is_synthetic();
        if synthetic || matches!(event, PointerEvent::Exit { .. }) {
            super::note_input_interruption();
        }
        let event_time = if synthetic {
            None
        } else {
            event.time_ms().map(Duration::from_millis)
        };
        let modifiers = window.modifiers();
        let input = to_platform_input(event, modifiers);
        // Dispatch as a real GPUI mouse event so the canvas, ink gestures,
        // selection, rectangle capture and every UI control see the pen
        // exactly like a mouse. Pressure/eraser and the native frame timestamp
        // are scoped for the duration of the handler calls only.
        with_pen_state(pressure, eraser, || {
            with_event_time(event_time, || {
                let _ = window.dispatch_event(input, cx);
            });
        });
    }

    fn pump(adapter: &Rc<RefCell<Adapter>>, window: &mut Window, cx: &mut App) {
        // Borrow the adapter only for the nonblocking Wayland poll; never hold
        // it across `dispatch_event`, because event handlers may close the
        // window or drop the session (which calls `Adapter::shutdown`).
        let events = {
            let mut adapter = adapter.borrow_mut();
            adapter.poll()
        };
        for event in events {
            // An earlier event in this batch may have closed the window and
            // dropped the session (calling `Adapter::shutdown`); stop before
            // delivering further frames into a dying window.
            if adapter.borrow().is_shutting_down() {
                break;
            }
            dispatch_pointer_event(event, window, cx);
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn conversions_match_gpui_mouse_event_shapes() {
            let modifiers = Modifiers::default();

            match to_platform_input(
                PointerEvent::Down {
                    x: 10.0,
                    y: 20.0,
                    pressure: 0.0,
                    button: EngineButton::Right,
                    time_ms: None,
                    synthetic: false,
                },
                modifiers,
            ) {
                PlatformInput::MouseDown(event) => {
                    assert_eq!(event.button, MouseButton::Right);
                    assert_eq!(f32::from(event.position.x), 10.0);
                    assert_eq!(f32::from(event.position.y), 20.0);
                    assert_eq!(event.click_count, 1);
                    assert!(!event.first_mouse);
                }
                _ => panic!("expected MouseDown"),
            }

            match to_platform_input(
                PointerEvent::Move {
                    x: 11.16,
                    y: 21.16,
                    pressure: 0.0,
                    pressed_button: None,
                    time_ms: None,
                    synthetic: false,
                },
                modifiers,
            ) {
                PlatformInput::MouseMove(event) => {
                    assert!(event.pressed_button.is_none());
                    assert_eq!(f32::from(event.position.x), 11.16);
                    assert_eq!(f32::from(event.position.y), 21.16);
                    assert!(!event.dragging());
                }
                _ => panic!("expected hover MouseMove"),
            }

            match to_platform_input(
                PointerEvent::Move {
                    x: 12.0,
                    y: 22.584,
                    pressure: 0.5,
                    pressed_button: Some(EngineButton::Left),
                    time_ms: None,
                    synthetic: false,
                },
                modifiers,
            ) {
                PlatformInput::MouseMove(event) => {
                    assert_eq!(event.pressed_button, Some(MouseButton::Left));
                    assert!(event.dragging());
                }
                _ => panic!("expected drag MouseMove"),
            }

            match to_platform_input(
                PointerEvent::Up {
                    x: 12.0,
                    y: 22.0,
                    pressure: 0.3,
                    button: EngineButton::Left,
                    time_ms: None,
                    synthetic: false,
                },
                modifiers,
            ) {
                PlatformInput::MouseUp(event) => {
                    assert_eq!(event.button, MouseButton::Left);
                    assert_eq!(f32::from(event.position.x), 12.0);
                }
                _ => panic!("expected MouseUp"),
            }

            match to_platform_input(
                PointerEvent::Exit {
                    x: 12.0,
                    y: 22.0,
                    time_ms: None,
                    synthetic: false,
                },
                modifiers,
            ) {
                PlatformInput::MouseExited(event) => {
                    assert_eq!(f32::from(event.position.y), 22.0);
                    assert!(event.pressed_button.is_none());
                }
                _ => panic!("expected MouseExited"),
            }
        }

        #[test]
        fn eraser_mapping_matches_pointer_transitions() {
            assert!(is_eraser_event(&PointerEvent::Down {
                x: 0.0,
                y: 0.0,
                pressure: 0.5,
                button: EngineButton::Right,
                time_ms: None,
                synthetic: false,
            }));
            assert!(is_eraser_event(&PointerEvent::Up {
                x: 0.0,
                y: 0.0,
                pressure: 0.5,
                button: EngineButton::Right,
                time_ms: None,
                synthetic: false,
            }));
            assert!(is_eraser_event(&PointerEvent::Move {
                x: 0.0,
                y: 0.0,
                pressure: 0.5,
                pressed_button: Some(EngineButton::Right),
                time_ms: None,
                synthetic: false,
            }));
            assert!(!is_eraser_event(&PointerEvent::Move {
                x: 0.0,
                y: 0.0,
                pressure: 0.5,
                pressed_button: Some(EngineButton::Left),
                time_ms: None,
                synthetic: false,
            }));
            assert!(!is_eraser_event(&PointerEvent::Move {
                x: 0.0,
                y: 0.0,
                pressure: 0.5,
                pressed_button: None,
                time_ms: None,
                synthetic: false,
            }));
            assert!(!is_eraser_event(&PointerEvent::Down {
                x: 0.0,
                y: 0.0,
                pressure: 0.5,
                button: EngineButton::Left,
                time_ms: None,
                synthetic: false,
            }));
            assert!(!is_eraser_event(&PointerEvent::Exit {
                x: 0.0,
                y: 0.0,
                time_ms: None,
                synthetic: false
            }));
        }

        #[test]
        fn adaptive_pump_interval_backs_off_only_without_devices() {
            assert_eq!(pump_interval_for(true, false, 0), ACTIVE_PUMP_INTERVAL);
            assert_eq!(pump_interval_for(true, true, 9), ACTIVE_PUMP_INTERVAL);
            assert_eq!(pump_interval_for(false, true, 9), ATTACHED_PUMP_INTERVAL);
            assert_eq!(pump_interval_for(false, false, 0), Duration::from_millis(8));
            assert_eq!(
                pump_interval_for(false, false, 1),
                Duration::from_millis(16)
            );
            assert_eq!(
                pump_interval_for(false, false, 2),
                Duration::from_millis(32)
            );
            assert_eq!(
                pump_interval_for(false, false, 3),
                Duration::from_millis(64)
            );
            assert_eq!(
                pump_interval_for(false, false, 4),
                Duration::from_millis(100)
            );
            assert_eq!(
                pump_interval_for(false, false, 100),
                Duration::from_millis(100)
            );
        }
    }
}

#[cfg(target_os = "linux")]
pub use platform::TabletSession;

#[cfg(target_os = "macos")]
mod platform {
    use gpui::{Context, Window};

    use super::macos;

    /// Owns the app-local macOS NSEvent monitor for one window. Dropping it
    /// calls `removeMonitor:` and clears the pen state; GPUI's own mouse
    /// events remain the single draw path, annotated with pressure/eraser via
    /// [`super::current_pressure`] / [`super::is_eraser`].
    pub struct TabletSession {
        _monitor: macos::Monitor,
    }

    impl TabletSession {
        /// Install the macOS pen-pressure/eraser monitor for `window`.
        /// Returns `None` if the AppKit handle or monitor is unavailable, in
        /// which case GPUI's ordinary mouse path is unaffected.
        pub fn start<T: 'static>(window: &mut Window, _cx: &mut Context<T>) -> Option<Self> {
            macos::install(window).map(|monitor| Self { _monitor: monitor })
        }
    }
}

#[cfg(target_os = "macos")]
pub use platform::TabletSession;

#[cfg(target_os = "windows")]
mod platform {
    use gpui::{Context, Window};

    use super::windows;

    /// Owns the window-subclass monitor for one window. Dropping it removes
    /// the subclass and clears the pen state; Windows' promoted mouse messages
    /// remain the single draw path, annotated with pressure/eraser via
    /// [`super::current_pressure`] / [`super::is_eraser`].
    pub struct TabletSession {
        _monitor: windows::Monitor,
    }

    impl TabletSession {
        /// Chain the Windows Ink pen observer on `window`'s own HWND. Returns
        /// `None` if the HWND or `SetWindowSubclass` is unavailable, leaving
        /// GPUI's ordinary mouse path untouched.
        pub fn start<T: 'static>(window: &mut Window, _cx: &mut Context<T>) -> Option<Self> {
            windows::install(window).map(|monitor| Self { _monitor: monitor })
        }
    }
}

#[cfg(target_os = "windows")]
pub use platform::TabletSession;

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
mod platform {
    use gpui::{Context, Window};

    /// Stub for targets without a native tablet back-end.
    pub struct TabletSession;

    impl TabletSession {
        pub fn start<T: 'static>(_window: &mut Window, _cx: &mut Context<T>) -> Option<Self> {
            None
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
pub use platform::TabletSession;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pressure_scope_restores_previous_value_and_clamps() {
        assert_eq!(current_pressure(), None);
        with_pressure(Some(0.25), || {
            assert_eq!(current_pressure(), Some(0.25));
            with_pressure(Some(2.0), || {
                assert_eq!(current_pressure(), Some(1.0));
            });
            assert_eq!(current_pressure(), Some(0.25));
            with_pressure(Some(f32::NAN), || {
                assert_eq!(current_pressure(), Some(0.0));
            });
        });
        assert_eq!(current_pressure(), None);
    }

    #[test]
    fn event_time_scope_restores_previous_value() {
        use std::time::Duration;
        assert_eq!(current_event_time(), None);
        with_event_time(Some(Duration::from_millis(1234)), || {
            assert_eq!(current_event_time(), Some(Duration::from_millis(1234)));
            with_event_time(None, || {
                assert_eq!(current_event_time(), None);
            });
            assert_eq!(current_event_time(), Some(Duration::from_millis(1234)));
        });
        assert_eq!(current_event_time(), None);
    }
}
