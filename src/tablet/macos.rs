//! Native macOS pen pressure / eraser tracking for `tablet.rs`.
//!
//! GPUI 0.2.2's macOS backend only translates mouse events into
//! `MouseDownEvent`/`MouseMoveEvent`/`MouseUpEvent`; it ignores
//! `NSEventTypeTabletPoint` and `NSEventTypeTabletProximity`, and its mouse
//! events carry no pressure or tool fields. We leave GPUI untouched and instead
//! install an **app-local** `NSEvent` monitor
//! (`addLocalMonitorForEventsMatchingMask:handler:` / `removeMonitor:` — never
//! `addGlobalMonitorForEventsMatchingMask:`, a CGEventTap, or an IOHID hook).
//! The monitor only observes events that are already destined for our window,
//! records the stylus state for the event about to be dispatched, and returns
//! the same event so GPUI's existing mouse handlers stay the single draw path.
//!
//! AppKit's tablet model (Apple's "Handling Tablet Events" and NSEvent.h):
//! * proximity is always a native `NSEventTypeTabletProximity` (24) event (a
//!   mouse event with subtype `NSEventSubtypeTabletProximity` (2) is also
//!   accepted). Only proximity events expose `pointingDeviceType`; an eraser
//!   end reports `NSPointingDeviceTypeEraser` (3), so the active tool side is
//!   learned there and remembered for the following points until the next
//!   proximity event;
//! * tablet points arrive either as mouse down/up/drag events with subtype
//!   `NSEventSubtypeTabletPoint` (1), or as native `NSEventTypeTabletPoint`
//!   (23) events (pressure-only changes, or a second concurrent tool). Only
//!   those carry stylus `pressure`, already normalized to `0.0..=1.0`.
//!
//! Property validity is respected strictly (NSEvent.h): `subtype` is read
//! only on mouse events, `pressure` only on mouse down/up/drag, native
//! `TabletPoint` and `Pressure` events, and `pointingDeviceType` /
//! `isEnteringProximity` only on proximity events. Force Touch trackpad input
//! (`NSEventTypePressure` (34), or mouse events with the ordinary
//! `NSEventSubtypeMouseEvent` (0)) is therefore classified as non-stylus even
//! though it reports non-zero `pressure`: a force click can never be mistaken
//! for a pen.
//!
//! `current_pressure()` / `is_eraser()` are meaningful while the monitored
//! event is being dispatched; every event in the monitor mask refreshes them
//! before GPUI's handler runs, and non-tablet events reset them to the mouse
//! fallback (`None` / `false`).

#[cfg(any(target_os = "macos", test))]
mod logic {
    //! Pure event classification and state, shared with host `cfg(test)`.

    // Values from AppKit's NSEvent.h (cross-checked against objc2-app-kit
    // 0.3.2's generated NSEvent bindings).
    pub(super) const EVENT_TABLET_POINT: u64 = 23;
    pub(super) const EVENT_TABLET_PROXIMITY: u64 = 24;
    pub(super) const EVENT_PRESSURE: u64 = 34;
    pub(super) const SUBTYPE_TABLET_POINT: i16 = 1;
    pub(super) const SUBTYPE_TABLET_PROXIMITY: i16 = 2;
    pub(super) const DEVICE_ERASER: u64 = 3;

    /// Mouse event types (`NSEventType` 1..=9, 25..=27); only these may be
    /// asked for `subtype`.
    pub(super) fn is_mouse_event_type(event_type: u64) -> bool {
        matches!(event_type, 1..=9 | 25..=27)
    }

    /// Event types for which `NSEvent.pressure` is documented as valid.
    pub(super) fn is_pressure_event_type(event_type: u64) -> bool {
        matches!(event_type, 1 | 2 | 3 | 4 | 6 | 7 | 25 | 26 | 27)
    }

    #[derive(Clone, Copy, Debug, Default, PartialEq)]
    pub(super) struct PenState {
        pub(super) pressure: Option<f32>,
        pub(super) eraser: bool,
        /// Active tool side learned from the last proximity event.
        pub(super) tool_eraser: bool,
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    pub(super) enum EventClass {
        TabletPoint { pressure: Option<f32> },
        Proximity { entering: bool, eraser: bool },
        Clear,
    }

    pub(super) fn normalize_pressure(pressure: f32) -> Option<f32> {
        if pressure.is_finite() {
            Some(pressure.clamp(0.0, 1.0))
        } else {
            None
        }
    }

    /// Classify one monitored event. Callers only pass property values that
    /// are valid for `event_type`; this function encodes which fields each
    /// event type is allowed to contribute.
    pub(super) fn classify_event(
        event_type: u64,
        subtype: i16,
        pressure: f32,
        pointing_device: u64,
        entering_proximity: bool,
    ) -> EventClass {
        match event_type {
            EVENT_TABLET_POINT => EventClass::TabletPoint {
                pressure: normalize_pressure(pressure),
            },
            EVENT_TABLET_PROXIMITY => EventClass::Proximity {
                entering: entering_proximity,
                eraser: pointing_device == DEVICE_ERASER,
            },
            EVENT_PRESSURE => EventClass::Clear,
            event_type if is_mouse_event_type(event_type) => match subtype {
                SUBTYPE_TABLET_POINT => EventClass::TabletPoint {
                    // mouseMoved/Entered/Exited with a tablet subtype carry no
                    // pressure property; they are hover events only.
                    pressure: if is_pressure_event_type(event_type) {
                        normalize_pressure(pressure)
                    } else {
                        None
                    },
                },
                SUBTYPE_TABLET_PROXIMITY => EventClass::Proximity {
                    entering: entering_proximity,
                    eraser: pointing_device == DEVICE_ERASER,
                },
                _ => EventClass::Clear,
            },
            _ => EventClass::Clear,
        }
    }

    impl PenState {
        pub(super) fn apply(&mut self, class: EventClass) {
            match class {
                EventClass::TabletPoint { pressure } => {
                    self.pressure = pressure;
                    self.eraser = self.tool_eraser;
                }
                EventClass::Proximity {
                    entering: true,
                    eraser,
                } => {
                    self.tool_eraser = eraser;
                    self.pressure = None;
                    self.eraser = eraser;
                }
                EventClass::Proximity {
                    entering: false, ..
                } => {
                    self.tool_eraser = false;
                    self.pressure = None;
                    self.eraser = false;
                }
                EventClass::Clear => {
                    // Mouse/trackpad/force-click: reset the current sample to
                    // fallback, but remember the tool while it stays in range.
                    self.pressure = None;
                    self.eraser = false;
                }
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod native {
    use std::cell::Cell;
    use std::marker::PhantomData;
    use std::ptr::NonNull;

    use block2::RcBlock;
    use gpui::Window;
    use objc2::msg_send;
    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;
    use objc2_app_kit::{NSEvent, NSEventMask};
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    use super::logic::{
        EVENT_TABLET_POINT, EVENT_TABLET_PROXIMITY, PenState, SUBTYPE_TABLET_POINT,
        SUBTYPE_TABLET_PROXIMITY, classify_event, is_mouse_event_type, is_pressure_event_type,
    };

    thread_local! {
        static CURRENT: Cell<PenState> = const {
            Cell::new(PenState { pressure: None, eraser: false, tool_eraser: false })
        };
    }

    /// Owns one app-local NSEvent monitor. Dropping it calls `removeMonitor:`.
    ///
    /// Main-thread only (AppKit requirement): keep it alive with the window
    /// (e.g. in `tablet::TabletSession`) and drop it on the same thread.
    pub struct Monitor {
        monitor: Retained<AnyObject>,
        _handler: RcBlock<dyn Fn(NonNull<NSEvent>) -> *mut NSEvent>,
        _main_thread_only: PhantomData<*mut ()>,
    }

    impl Drop for Monitor {
        fn drop(&mut self) {
            // SAFETY: `self.monitor` is the token returned by
            // `addLocalMonitorForEventsMatchingMask:handler:` and is removed once.
            unsafe { NSEvent::removeMonitor(&self.monitor) };
        }
    }

    pub fn current_pressure() -> Option<f32> {
        CURRENT.with(|current| current.get().pressure)
    }

    pub fn is_eraser() -> bool {
        CURRENT.with(|current| current.get().eraser)
    }

    /// Observe stylus events for `window` via an app-local NSEvent monitor.
    ///
    /// Returns `None` when the raw AppKit handle or monitor is unavailable,
    /// in which case GPUI's ordinary mouse path is completely unaffected.
    pub fn install(window: &mut Window) -> Option<Monitor> {
        let raw = <Window as HasWindowHandle>::window_handle(window)
            .ok()?
            .as_raw();
        let RawWindowHandle::AppKit(handle) = raw else {
            return None;
        };

        // SAFETY: `ns_view` is GPUI's live content view for this window;
        // `window` and `windowNumber` are plain AppKit getters on the UI thread.
        let ns_view = handle.ns_view.as_ptr().cast::<AnyObject>();
        let ns_window: *mut AnyObject = unsafe { msg_send![ns_view, window] };
        if ns_window.is_null() {
            return None;
        }
        let window_number: isize = unsafe { msg_send![ns_window, windowNumber] };
        if window_number == 0 {
            return None;
        }

        let mask = NSEventMask::TabletPoint
            | NSEventMask::TabletProximity
            | NSEventMask::LeftMouseDown
            | NSEventMask::LeftMouseUp
            | NSEventMask::LeftMouseDragged
            | NSEventMask::RightMouseDown
            | NSEventMask::RightMouseUp
            | NSEventMask::RightMouseDragged
            | NSEventMask::OtherMouseDown
            | NSEventMask::OtherMouseUp
            | NSEventMask::OtherMouseDragged
            | NSEventMask::MouseMoved
            | NSEventMask::MouseEntered
            | NSEventMask::MouseExited
            | NSEventMask::Pressure;

        let handler: RcBlock<dyn Fn(NonNull<NSEvent>) -> *mut NSEvent> =
            RcBlock::new(move |event: NonNull<NSEvent>| -> *mut NSEvent {
                // SAFETY: AppKit passes a live NSEvent for the duration of the
                // callback on the main thread.
                let event = unsafe { event.as_ref() };
                observe(event, window_number);
                // Return the very same event: never consume or replace it.
                event as *const NSEvent as *mut NSEvent
            });

        // SAFETY: the block matches AppKit's `NSEvent * (^)(NSEvent *)`
        // signature and has no lifetime beyond the monitor; the token is removed
        // in `Monitor::drop`. This is an application-local monitor, not global.
        let monitor =
            unsafe { NSEvent::addLocalMonitorForEventsMatchingMask_handler(mask, &handler)? };
        Some(Monitor {
            monitor,
            _handler: handler,
            _main_thread_only: PhantomData,
        })
    }

    fn observe(event: &NSEvent, window_number: isize) {
        let event_type = event.r#type().0 as u64;

        // Read the subtype only where NSEvent.h allows it (mouse events).
        let subtype = if is_mouse_event_type(event_type) {
            event.subtype().0
        } else {
            0
        };
        let is_proximity = event_type == EVENT_TABLET_PROXIMITY
            || (is_mouse_event_type(event_type) && subtype == SUBTYPE_TABLET_PROXIMITY);

        // Proximity describes the physical tool and can be delivered with the
        // key window's number (or none) while the pen is only in range; accept
        // it app-locally. Points and mouse events must target our window.
        if !is_proximity && event.windowNumber() != window_number {
            return;
        }

        // Each property is queried only for event kinds where AppKit documents
        // it as valid; reading it elsewhere raises NSInternalInconsistencyException.
        let pressure = if event_type == EVENT_TABLET_POINT
            || (subtype == SUBTYPE_TABLET_POINT && is_pressure_event_type(event_type))
        {
            event.pressure()
        } else {
            0.0
        };
        let pointing_device = if is_proximity {
            event.pointingDeviceType().0 as u64
        } else {
            0
        };
        let entering_proximity = is_proximity && event.isEnteringProximity();
        let class = classify_event(
            event_type,
            subtype,
            pressure,
            pointing_device,
            entering_proximity,
        );
        CURRENT.with(|current| {
            let mut state = current.get();
            state.apply(class);
            current.set(state);
        });
    }
}

#[cfg(target_os = "macos")]
pub(super) use native::{Monitor, current_pressure, install, is_eraser};

#[cfg(test)]
mod tests {
    use super::logic::*;

    fn mouse(event_type: u64, subtype: i16, pressure: f32, device: u64) -> EventClass {
        classify_event(event_type, subtype, pressure, device, false)
    }

    fn proximity(entering: bool, device: u64) -> EventClass {
        classify_event(
            EVENT_TABLET_PROXIMITY,
            SUBTYPE_TABLET_PROXIMITY,
            0.0,
            device,
            entering,
        )
    }

    #[test]
    fn tablet_point_pressure_is_normalized_for_mouse_subtype_and_native_point() {
        let mut state = PenState::default();
        // LeftMouseDown (1) with NSEventSubtypeTabletPoint (1).
        state.apply(mouse(1, SUBTYPE_TABLET_POINT, 0.25, 0));
        assert_eq!(state.pressure, Some(0.25));
        assert!(!state.eraser);

        // Native NSEventTypeTabletPoint (23) from a pressure-only change.
        state.apply(classify_event(EVENT_TABLET_POINT, 0, 0.75, 0, false));
        assert_eq!(state.pressure, Some(0.75));
        assert!(!state.eraser);

        // Clamped to 0.0..=1.0; zero is a real pressure, not fallback.
        state.apply(mouse(6, SUBTYPE_TABLET_POINT, 1.5, 0));
        assert_eq!(state.pressure, Some(1.0));
        state.apply(mouse(6, SUBTYPE_TABLET_POINT, -0.2, 0));
        assert_eq!(state.pressure, Some(0.0));
        state.apply(classify_event(EVENT_TABLET_POINT, 0, f32::NAN, 0, false));
        assert_eq!(state.pressure, None);
    }

    #[test]
    fn eraser_tool_comes_from_proximity_and_persists_across_points_until_tool_switch() {
        let mut state = PenState::default();

        // Eraser end enters proximity: no pressure, tool side is eraser.
        state.apply(proximity(true, DEVICE_ERASER));
        assert_eq!(state.pressure, None);
        assert!(state.eraser);

        // Eraser contact and drag: pressure is real, eraser stays set.
        state.apply(mouse(1, SUBTYPE_TABLET_POINT, 0.5, 0));
        assert_eq!(state.pressure, Some(0.5));
        assert!(state.eraser);
        state.apply(classify_event(EVENT_TABLET_POINT, 0, 0.6, 0, false));
        assert_eq!(state.pressure, Some(0.6));
        assert!(state.eraser);

        // A real mouse event in between is fallback but does not forget the tool.
        state.apply(mouse(6, 0, 1.0, 0));
        assert_eq!(state.pressure, None);
        assert!(!state.eraser);
        state.apply(classify_event(EVENT_TABLET_POINT, 0, 0.4, 0, false));
        assert_eq!(state.pressure, Some(0.4));
        assert!(state.eraser);

        // Flipping to the pen end sends a new proximity-enter (pen device).
        state.apply(proximity(true, 1));
        assert!(!state.eraser);
        state.apply(mouse(1, SUBTYPE_TABLET_POINT, 0.3, 0));
        assert_eq!(state.pressure, Some(0.3));
        assert!(!state.eraser);

        // Leaving proximity forgets the tool and resets to fallback.
        state.apply(proximity(false, 1));
        assert_eq!(state.pressure, None);
        assert!(!state.eraser);
        state.apply(classify_event(EVENT_TABLET_POINT, 0, 0.2, 0, false));
        assert!(!state.eraser);
    }

    #[test]
    fn force_click_and_ordinary_mouse_are_fallback_not_stylus() {
        let mut state = PenState::default();
        state.apply(proximity(true, 1));
        state.apply(mouse(1, SUBTYPE_TABLET_POINT, 0.6, 0));
        assert_eq!(state.pressure, Some(0.6));

        // Force Touch drag: LeftMouseDragged (6), NSEventSubtypeMouseEvent (0),
        // pressure 1.0. Must clear stylus pressure, never report Some(1.0).
        state.apply(mouse(6, 0, 1.0, 0));
        assert_eq!(state.pressure, None);
        assert!(!state.eraser);

        // NSEventTypePressure (34) from a Force Touch trackpad is never a pen,
        // even if a non-zero pressure value is supplied.
        state.apply(mouse(1, SUBTYPE_TABLET_POINT, 0.6, 0));
        let pressure_event = classify_event(EVENT_PRESSURE, 0, 0.9, 0, false);
        assert_eq!(pressure_event, EventClass::Clear);
        state.apply(pressure_event);
        assert_eq!(state.pressure, None);
        assert!(!state.eraser);

        // Ordinary mouse down/move (no tablet subtype).
        state.apply(mouse(1, 0, 1.0, 0));
        assert_eq!(state.pressure, None);
        state.apply(mouse(5, 0, 0.0, 0));
        assert_eq!(state.pressure, None);
    }

    #[test]
    fn hovering_tablet_mouse_moved_has_no_pressure_but_keeps_tool() {
        let mut state = PenState::default();
        state.apply(proximity(true, DEVICE_ERASER));

        // MouseMoved (5) with TabletPoint subtype: pressure property is not
        // valid for moved events, so only tool side is reported.
        let hover = mouse(5, SUBTYPE_TABLET_POINT, 0.9, 0);
        assert_eq!(hover, EventClass::TabletPoint { pressure: None });
        state.apply(hover);
        assert_eq!(state.pressure, None);
        assert!(state.eraser);

        // MouseEntered/Exited with a proximity subtype are proximity events.
        let entered = mouse(8, SUBTYPE_TABLET_PROXIMITY, 0.0, 1);
        assert_eq!(
            entered,
            EventClass::Proximity {
                entering: false,
                eraser: false
            }
        );
    }
}
