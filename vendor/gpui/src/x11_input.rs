//! Minimal observation hook for XInput2 pointer events delivered by GPUI's
//! X11 backend.
//!
//! aero uses this compatibility hook to annotate GPUI's own X11 mouse events
//! with native tablet pressure/eraser state on the foreground thread, in the
//! exact order the events are delivered. It observes only events GPUI already
//! selected on its own window (no global input, grab, or extra event
//! connection), and callbacks run immediately before and after
//! `Window::handle_input` for the same event.

use std::sync::{Arc, Mutex};

/// One XInput2 fixed-point axis value (32.32 signed integral + unsigned
/// fractional part), copied from the XInput2 event before dispatch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct X11AxisValue {
    /// Signed integer part.
    pub integral: i32,
    /// Unsigned 32-bit fractional part.
    pub frac: u32,
}

/// One device entry carried by an XInput2 hierarchy-changed event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct X11HierarchyDevice {
    /// XInput2 device id.
    pub device_id: u16,
    /// XInput2 hierarchy change flags for this device.
    pub flags: u32,
}

/// Pointer-related XInput2 event delivered by GPUI's X11 backend.
#[derive(Clone, Copy, Debug)]
pub enum X11InputEventKind<'a> {
    /// Button press with the raw pressure/valuator payload.
    ButtonPress {
        /// X11 button number (`1` is the primary/tip button).
        button: u32,
        /// Raw XInput2 valuator mask.
        valuator_mask: &'a [u32],
        /// Raw XInput2 axis values for set mask bits.
        axis_values: &'a [X11AxisValue],
    },
    /// Button release with the raw pressure/valuator payload.
    ButtonRelease {
        /// X11 button number (`1` is the primary/tip button).
        button: u32,
        /// Raw XInput2 valuator mask.
        valuator_mask: &'a [u32],
        /// Raw XInput2 axis values for set mask bits.
        axis_values: &'a [X11AxisValue],
    },
    /// Pointer motion with the raw pressure/valuator payload.
    Motion {
        /// Raw XInput2 valuator mask.
        valuator_mask: &'a [u32],
        /// Raw XInput2 axis values for set mask bits.
        axis_values: &'a [X11AxisValue],
    },
    /// Pointer entered GPUI's window.
    Enter,
    /// Pointer left GPUI's window.
    Leave {
        /// Whether any pointer button was still held on leave.
        buttons_down: bool,
    },
    /// XInput2 device hierarchy changed (hotplug/removal/disable).
    Hierarchy {
        /// Global hierarchy event flags.
        flags: u32,
        /// Per-device hierarchy entries.
        devices: &'a [X11HierarchyDevice],
    },
    /// XInput2 device class/tool changed (for example pen to eraser).
    DeviceChanged,
}

/// XInput2 pointer event delivered by GPUI's X11 backend, with the device ids
/// and event window needed by a native tablet observer.
#[derive(Clone, Copy, Debug)]
pub struct X11InputEvent<'a> {
    /// Event-specific payload.
    pub kind: X11InputEventKind<'a>,
    /// Master or slave device id from the XInput2 event.
    pub device_id: u16,
    /// Source slave device id from the XInput2 event (0 when not reported).
    pub source_id: u16,
    /// X11 window receiving the event (0 for hierarchy/device-change events).
    pub window: u32,
}

/// Observer invoked around GPUI's delivery of each X11 XInput2 pointer event.
pub trait X11InputHook: Send + Sync {
    /// Called immediately before GPUI turns the event into a platform input
    /// event and delivers it to windows.
    fn before_event(&self, event: &X11InputEvent<'_>);
    /// Called immediately after GPUI's delivery call for the same event
    /// returns (even when the event produced no platform input).
    fn after_event(&self, event: &X11InputEvent<'_>);
}

static HOOK: Mutex<Option<Arc<dyn X11InputHook>>> = Mutex::new(None);

/// Install or replace the process-local X11 input observer. Returns the
/// previously installed hook, if any.
pub fn set_x11_input_hook(
    hook: Option<Arc<dyn X11InputHook>>,
) -> Option<Arc<dyn X11InputHook>> {
    let mut guard = HOOK.lock().unwrap_or_else(|poison| poison.into_inner());
    std::mem::replace(&mut *guard, hook)
}

/// Clone the currently installed X11 input observer, if any.
pub fn current_x11_input_hook() -> Option<Arc<dyn X11InputHook>> {
    HOOK.lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .clone()
}
