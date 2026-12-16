//! Native Windows Ink pen pressure / eraser tracking for `tablet.rs`.
//!
//! GPUI 0.2.2's Windows backend handles only `WM_MOUSE*` messages and calls
//! `DefWindowProcW` for `WM_POINTER*`; its mouse events carry no pressure or
//! tool fields. Windows promotes unhandled pointer messages (pen, touch) to
//! ordinary mouse messages inside `DefWindowProc`, so we keep that promotion
//! as the single draw path and merely observe it:
//!
//! * `install` chains one `SetWindowSubclass` callback on **our own window**
//!   (`comctl32!DefSubclassProc` still forwards every message to GPUI). No
//!   global/thread hook, raw input, or desktop change is involved.
//! * `WM_POINTERDOWN/UPDATE/UP/ENTER/LEAVE` are inspected with
//!   `GetPointerType` + `GetPointerPenInfo`. Only `PT_PEN` updates pen state;
//!   `penFlags & (PEN_FLAG_INVERTED | PEN_FLAG_ERASER)` is the eraser end and
//!   `penMask & PEN_MASK_PRESSURE` gates `pressure / 1024.0` (`0.0..=1.0`).
//!   Each pointer message is then forwarded to `DefSubclassProc` unchanged so
//!   the window still receives the normal promoted mouse events (tip taps and
//!   eraser included) with GPUI's own client coordinates.
//! * While forwarding a mouse message to GPUI, the pen state is exposed
//!   event-locally (`current_pressure` / `is_eraser`) and through the parent
//!   `tablet::with_pressure` scope. `GetCurrentInputMessageSource` separates
//!   pen-promoted mouse messages (`IMDT_PEN`) from real mouse, touch, touchpad
//!   and `IMDT_UNAVAILABLE`; non-pen input resets the pen state so a mouse
//!   always falls back to `None` / `false`. If the source is unavailable the
//!   state machine falls back to "pen stroke in progress / lift pending".
//! * Dropping the returned [`Monitor`] removes the subclass with
//!   `RemoveWindowSubclass`; `WM_NCDESTROY` also removes it defensively.

#[cfg(any(target_os = "windows", test))]
mod logic {
    //! Pure pressure/eraser decoding and state machine, shared with host `cfg(test)`.

    // Winuser.h values (cross-checked against windows 0.61.3 constants in `native`).
    pub(super) const PEN_MASK_PRESSURE: u32 = 0x0000_0001;
    pub(super) const PEN_FLAG_INVERTED: u32 = 0x0000_0002;
    pub(super) const PEN_FLAG_ERASER: u32 = 0x0000_0004;
    pub(super) const PEN_ERASER_FLAGS: u32 = PEN_FLAG_INVERTED | PEN_FLAG_ERASER;
    pub(super) const PRESSURE_MAX: u32 = 1024;
    pub(super) const IMDT_PEN_CODE: i32 = 8;

    /// Pen pressure normalized to `0.0..=1.0`. `None` means the device did not
    /// report pressure (`PEN_MASK_PRESSURE` clear), so callers use their mouse
    /// fallback instead of treating zero as "no pressure".
    pub(super) fn normalize_pen_pressure(pen_mask: u32, pressure: u32) -> Option<f32> {
        if pen_mask & PEN_MASK_PRESSURE == 0 {
            return None;
        }
        Some(pressure.min(PRESSURE_MAX) as f32 / PRESSURE_MAX as f32)
    }

    /// `PEN_FLAG_INVERTED` (eraser end facing the digitizer) or
    /// `PEN_FLAG_ERASER` (an eraser device).
    pub(super) fn is_eraser_pen(pen_flags: u32) -> bool {
        pen_flags & PEN_ERASER_FLAGS != 0
    }

    #[derive(Clone, Copy, Debug, Default, PartialEq)]
    pub(super) struct PenSample {
        pub(super) pressure: Option<f32>,
        pub(super) eraser: bool,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum InputOrigin {
        Pen,
        NonPen,
        Unknown,
    }

    pub(super) fn classify_input_device(device_type: i32) -> InputOrigin {
        if device_type == IMDT_PEN_CODE {
            InputOrigin::Pen
        } else if device_type == 0 {
            // IMDT_UNAVAILABLE
            InputOrigin::Unknown
        } else {
            // IMDT_MOUSE, IMDT_TOUCH, IMDT_TOUCHPAD, IMDT_KEYBOARD, ...
            InputOrigin::NonPen
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum PointerPhase {
        Down,
        Update { in_contact: bool },
        Up,
        Enter,
        Leave,
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    pub(super) struct PenReading {
        pub(super) pressure: Option<f32>,
        pub(super) eraser: bool,
    }

    #[derive(Clone, Copy, Debug, Default, PartialEq)]
    pub(super) struct PenState {
        pressure: Option<f32>,
        eraser: bool,
        in_contact: bool,
        lifted: bool,
    }

    impl PenState {
        pub(super) fn on_pen_pointer(&mut self, phase: PointerPhase, reading: PenReading) {
            if phase == PointerPhase::Leave {
                // Tool left range: drop hover state, but keep a completed lift
                // until its promoted mouse-up has been dispatched.
                if !self.lifted {
                    *self = Self::default();
                }
                return;
            }
            self.eraser = reading.eraser;
            match phase {
                PointerPhase::Down => {
                    // A fresh contact always replaces the previous stroke's pressure,
                    // including a real 0.0 value.
                    self.pressure = reading.pressure;
                    self.in_contact = true;
                    self.lifted = false;
                }
                PointerPhase::Update { in_contact: true } => {
                    if !self.lifted {
                        if let Some(pressure) = reading.pressure {
                            self.pressure = Some(pressure);
                        }
                        self.in_contact = true;
                    }
                }
                PointerPhase::Update { in_contact: false } | PointerPhase::Enter => {
                    // Hovering pen: keep tool side for the eraser cursor, but no
                    // pressure sample. Do not disturb a lift still waiting for its
                    // promoted mouse-up to be dequeued.
                    if !self.in_contact && !self.lifted {
                        self.pressure = None;
                    }
                }
                PointerPhase::Up => {
                    // Keep the last contact pressure: the promoted mouse-up can be
                    // processed after this message and the lift itself reads 0.
                    self.in_contact = false;
                    self.lifted = true;
                }
                PointerPhase::Leave => unreachable!("handled above"),
            }
        }

        /// Pointer capture lost or `POINTER_FLAG_CANCELED`: abandon an active
        /// stroke so it cannot leak into later mouse input; keep a completed
        /// lift until its promoted mouse-up arrives.
        pub(super) fn on_pointer_lost(&mut self) {
            if !self.lifted {
                *self = Self::default();
            }
        }

        /// Decide whether a mouse message came from the pen. `IMDT_PEN` is
        /// authoritative; `IMDT_UNAVAILABLE` falls back to the lifecycle flags.
        pub(super) fn is_pen_mouse(&self, origin: InputOrigin) -> bool {
            match origin {
                InputOrigin::Pen => true,
                InputOrigin::NonPen => false,
                InputOrigin::Unknown => self.in_contact || self.lifted,
            }
        }

        pub(super) fn sample(&self, pen_mouse: bool) -> PenSample {
            if pen_mouse {
                PenSample {
                    pressure: self.pressure,
                    eraser: self.eraser,
                }
            } else {
                PenSample::default()
            }
        }

        /// The promoted mouse-up has been dispatched to GPUI.
        pub(super) fn finish_stroke(&mut self) {
            *self = Self::default();
        }
    }
}

#[cfg(target_os = "windows")]
mod native {
    use std::cell::{Cell, RefCell};
    use std::marker::PhantomData;

    use gpui::Window;
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::UI::Input::Pointer::{
        GetPointerPenInfo, GetPointerType, POINTER_FLAG_CANCELED, POINTER_FLAG_INCONTACT,
        POINTER_PEN_INFO,
    };
    use windows::Win32::UI::Input::{
        GetCurrentInputMessageSource, IMDT_PEN, IMDT_UNAVAILABLE, INPUT_MESSAGE_SOURCE,
    };
    use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
    use windows::Win32::UI::WindowsAndMessaging::{
        PEN_FLAG_ERASER, PEN_FLAG_INVERTED, PEN_MASK_PRESSURE, POINTER_INPUT_TYPE, PT_PEN,
        WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEMOVE, WM_NCDESTROY,
        WM_NCPOINTERDOWN, WM_NCPOINTERUP, WM_NCPOINTERUPDATE, WM_POINTERCAPTURECHANGED,
        WM_POINTERDOWN, WM_POINTERENTER, WM_POINTERLEAVE, WM_POINTERUP, WM_POINTERUPDATE,
        WM_RBUTTONDOWN, WM_RBUTTONUP, WM_XBUTTONDOWN, WM_XBUTTONUP,
    };

    use super::logic::{
        InputOrigin, PenReading, PenSample, PenState, PointerPhase, classify_input_device,
        is_eraser_pen, normalize_pen_pressure,
    };

    // Verify the pure constants against the windows crate's Win32 metadata.
    const _: () = {
        assert!(super::logic::PEN_MASK_PRESSURE == PEN_MASK_PRESSURE);
        assert!(super::logic::PEN_FLAG_INVERTED == PEN_FLAG_INVERTED);
        assert!(super::logic::PEN_FLAG_ERASER == PEN_FLAG_ERASER);
        assert!(super::logic::IMDT_PEN_CODE == IMDT_PEN.0);
        assert!(IMDT_UNAVAILABLE.0 == 0);
    };

    const SUBCLASS_ID: usize = 0x4145_524F; // 'AERO' — unique to this subclass.

    thread_local! {
        static STATE: RefCell<PenState> = RefCell::new(PenState::default());
        static CURRENT: Cell<PenSample> = const {
            Cell::new(PenSample { pressure: None, eraser: false })
        };
        /// (HWND as isize, install generation) owning STATE/CURRENT/subclass.
        static TARGET: Cell<(isize, u64)> = const { Cell::new((0, 0)) };
        static NEXT_GENERATION: Cell<u64> = const { Cell::new(1) };
    }

    /// Owns the subclass installed on one GPUI window. Dropping it removes the
    /// subclass with `RemoveWindowSubclass` and clears the pen state.
    ///
    /// Must be created and dropped on the window's UI thread (the same thread
    /// that owns the HWND); keep it alive with the window.
    pub struct Monitor {
        hwnd: isize,
        generation: u64,
        _main_thread_only: PhantomData<*mut ()>,
    }

    impl Drop for Monitor {
        fn drop(&mut self) {
            let owns = TARGET.with(|target| target.get() == (self.hwnd, self.generation));
            if owns {
                TARGET.with(|target| target.set((0, 0)));
                reset_state();
                let hwnd = HWND(self.hwnd as *mut core::ffi::c_void);
                // SAFETY: same thread/HWND that installed the subclass; if the
                // window was already destroyed this simply returns FALSE.
                unsafe {
                    let _ = RemoveWindowSubclass(hwnd, Some(subclass_proc), SUBCLASS_ID);
                }
            }
        }
    }

    pub fn current_pressure() -> Option<f32> {
        CURRENT.with(|current| current.get().pressure)
    }

    pub fn is_eraser() -> bool {
        CURRENT.with(|current| current.get().eraser)
    }

    /// Chain a subclass on `window`'s own HWND to observe Windows Ink pen
    /// messages while letting `DefSubclassProc`/`DefWindowProcW` keep
    /// promoting them into the mouse messages GPUI already handles.
    ///
    /// Returns `None` when the raw HWND is unavailable or `SetWindowSubclass`
    /// fails; GPUI's mouse path is then untouched.
    pub fn install(window: &mut Window) -> Option<Monitor> {
        let raw = <Window as HasWindowHandle>::window_handle(window)
            .ok()?
            .as_raw();
        let RawWindowHandle::Win32(handle) = raw else {
            return None;
        };
        let hwnd_raw = handle.hwnd.get();
        let hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);

        // SAFETY: HWND is GPUI's live window on this UI thread. SetWindowSubclass
        // affects only this window; it is not a global or thread-wide hook.
        let installed = unsafe { SetWindowSubclass(hwnd, Some(subclass_proc), SUBCLASS_ID, 0) };
        if !installed.as_bool() {
            return None;
        }

        // A monitor for a different window on this thread is superseded: remove
        // its subclass now so at most one window feeds the thread-local state.
        let previous = TARGET.with(|target| target.get());
        if previous.0 != 0 && previous.0 != hwnd_raw {
            let previous_hwnd = HWND(previous.0 as *mut core::ffi::c_void);
            // SAFETY: same UI thread that installed the previous subclass.
            unsafe {
                let _ = RemoveWindowSubclass(previous_hwnd, Some(subclass_proc), SUBCLASS_ID);
            }
        }

        let generation = NEXT_GENERATION.with(|next| {
            let generation = next.get();
            next.set(generation.wrapping_add(1));
            generation
        });
        TARGET.with(|target| target.set((hwnd_raw, generation)));
        reset_state();
        Some(Monitor {
            hwnd: hwnd_raw,
            generation,
            _main_thread_only: PhantomData,
        })
    }

    fn reset_state() {
        STATE.with(|state| *state.borrow_mut() = PenState::default());
        CURRENT.with(|current| current.set(PenSample::default()));
    }

    struct EventScope {
        previous: PenSample,
    }

    impl EventScope {
        fn enter(sample: PenSample) -> Self {
            let previous = CURRENT.with(|current| current.replace(sample));
            Self { previous }
        }
    }

    impl Drop for EventScope {
        fn drop(&mut self) {
            CURRENT.with(|current| current.set(self.previous));
        }
    }

    unsafe extern "system" fn subclass_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        _id: usize,
        _refdata: usize,
    ) -> LRESULT {
        let hwnd_raw = hwnd.0 as isize;
        if msg == WM_NCDESTROY {
            let owns = TARGET.with(|target| target.get().0 == hwnd_raw);
            if owns {
                TARGET.with(|target| target.set((0, 0)));
                reset_state();
                // SAFETY: standard subclass teardown before the window disappears.
                unsafe {
                    let _ = RemoveWindowSubclass(hwnd, Some(subclass_proc), SUBCLASS_ID);
                }
            }
            // SAFETY: always forward to GPUI's window procedure.
            return unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
        }

        // A subclass left behind by a superseded monitor forwards untouched.
        if TARGET.with(|target| target.get().0) != hwnd_raw {
            // SAFETY: always forward to GPUI's window procedure.
            return unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
        }

        if is_pointer_msg(msg) {
            // Record this pen sample before forwarding: if DefWindowProcW
            // promotes the pointer message synchronously, the promoted mouse
            // message re-enters this subclass immediately and sees the state;
            // if it posts it, the state survives until the mouse message runs.
            // SAFETY: called on the window's UI thread while handling its message.
            unsafe { observe_pointer(msg, wparam) };
            // SAFETY: always forward so Windows keeps promoting to mouse input.
            return unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
        }

        if is_mouse_msg(msg) {
            // SAFETY: called on the window's UI thread while handling its message.
            return unsafe { forward_mouse(hwnd, msg, wparam, lparam) };
        }

        // SAFETY: forward every other message untouched to GPUI.
        unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
    }

    /// Forward a mouse message to GPUI inside the pen state for this event.
    unsafe fn forward_mouse(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        let origin = current_input_origin();
        let (pen_mouse, sample) = STATE.with(|state| {
            let mut state = state.borrow_mut();
            let pen_mouse = state.is_pen_mouse(origin);
            if !pen_mouse {
                // Real mouse, touch, touchpad, or a pen merely hovering: never
                // inherit stylus pressure or the eraser side.
                *state = PenState::default();
            }
            (pen_mouse, state.sample(pen_mouse))
        });

        let _scope = EventScope::enter(sample);
        // Also publish through tablet::with_pressure so the parent module's
        // `current_pressure()` observes the same event-local value.
        let result = super::super::with_pressure(sample.pressure, || {
            // SAFETY: forwards to GPUI's window procedure with the original
            // message; GPUI handles mouse down/move/up and panics unwind normally.
            unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
        });

        if pen_mouse && is_button_up(msg) {
            // The promoted mouse-up was the last message of this pen contact.
            STATE.with(|state| state.borrow_mut().finish_stroke());
        }
        result
    }

    fn current_input_origin() -> InputOrigin {
        let mut source = INPUT_MESSAGE_SOURCE::default();
        // SAFETY: plain out-parameter; meaningful while a message is handled,
        // which is exactly when the subclass callback runs.
        if unsafe { GetCurrentInputMessageSource(&mut source) }.is_ok() {
            classify_input_device(source.deviceType.0)
        } else {
            InputOrigin::Unknown
        }
    }

    unsafe fn observe_pointer(msg: u32, wparam: WPARAM) {
        let pointer_id = (wparam.0 & 0xffff) as u32; // GET_POINTERID_WPARAM
        if msg == WM_POINTERCAPTURECHANGED {
            let mut pointer_type = POINTER_INPUT_TYPE::default();
            // SAFETY: pointer id from the current WM_POINTERCAPTURECHANGED message.
            let is_pen = unsafe { GetPointerType(pointer_id, &mut pointer_type) }.is_ok()
                && pointer_type == PT_PEN;
            if is_pen {
                STATE.with(|state| state.borrow_mut().on_pointer_lost());
            }
            return;
        }

        let mut pointer_type = POINTER_INPUT_TYPE::default();
        // SAFETY: querying the pointer id carried by the current WM_POINTER message.
        if unsafe { GetPointerType(pointer_id, &mut pointer_type) }.is_err() {
            return;
        }
        if pointer_type != PT_PEN {
            // Touch, touchpad, or mouse-in-pointer-mode: ignore. Concurrent
            // fingers must not erase an active pen stroke's state.
            return;
        }

        let mut info = POINTER_PEN_INFO::default();
        // SAFETY: `info` is a valid out-parameter; PT_PEN was verified above.
        if unsafe { GetPointerPenInfo(pointer_id, &mut info) }.is_err() {
            STATE.with(|state| state.borrow_mut().on_pointer_lost());
            return;
        }
        let flags = info.pointerInfo.pointerFlags;
        if flags.contains(POINTER_FLAG_CANCELED) {
            STATE.with(|state| state.borrow_mut().on_pointer_lost());
            return;
        }

        let reading = PenReading {
            pressure: normalize_pen_pressure(info.penMask, info.pressure),
            eraser: is_eraser_pen(info.penFlags),
        };
        let in_contact = flags.contains(POINTER_FLAG_INCONTACT);
        let phase = match msg {
            WM_POINTERDOWN | WM_NCPOINTERDOWN => PointerPhase::Down,
            WM_POINTERUPDATE | WM_NCPOINTERUPDATE => PointerPhase::Update { in_contact },
            WM_POINTERUP | WM_NCPOINTERUP => PointerPhase::Up,
            WM_POINTERENTER => PointerPhase::Enter,
            WM_POINTERLEAVE => PointerPhase::Leave,
            _ => return,
        };
        STATE.with(|state| state.borrow_mut().on_pen_pointer(phase, reading));
    }

    fn is_pointer_msg(msg: u32) -> bool {
        matches!(
            msg,
            WM_POINTERDOWN
                | WM_POINTERUPDATE
                | WM_POINTERUP
                | WM_POINTERENTER
                | WM_POINTERLEAVE
                | WM_POINTERCAPTURECHANGED
                | WM_NCPOINTERDOWN
                | WM_NCPOINTERUPDATE
                | WM_NCPOINTERUP
        )
    }

    fn is_mouse_msg(msg: u32) -> bool {
        matches!(
            msg,
            WM_MOUSEMOVE
                | WM_LBUTTONDOWN
                | WM_LBUTTONUP
                | WM_RBUTTONDOWN
                | WM_RBUTTONUP
                | WM_MBUTTONDOWN
                | WM_MBUTTONUP
                | WM_XBUTTONDOWN
                | WM_XBUTTONUP
        )
    }

    fn is_button_up(msg: u32) -> bool {
        matches!(
            msg,
            WM_LBUTTONUP | WM_RBUTTONUP | WM_MBUTTONUP | WM_XBUTTONUP
        )
    }
}

#[cfg(target_os = "windows")]
pub(super) use native::{Monitor, current_pressure, install, is_eraser};

#[cfg(test)]
mod tests {
    use super::logic::*;

    fn reading(pen_mask: u32, pen_flags: u32, pressure: u32) -> PenReading {
        PenReading {
            pressure: normalize_pen_pressure(pen_mask, pressure),
            eraser: is_eraser_pen(pen_flags),
        }
    }

    #[test]
    fn pressure_normalizes_from_0_to_1024_and_clamps() {
        assert_eq!(normalize_pen_pressure(PEN_MASK_PRESSURE, 0), Some(0.0));
        assert_eq!(
            normalize_pen_pressure(PEN_MASK_PRESSURE, 1),
            Some(1.0 / 1024.0)
        );
        assert_eq!(normalize_pen_pressure(PEN_MASK_PRESSURE, 256), Some(0.25));
        assert_eq!(normalize_pen_pressure(PEN_MASK_PRESSURE, 512), Some(0.5));
        assert_eq!(normalize_pen_pressure(PEN_MASK_PRESSURE, 1024), Some(1.0));
        assert_eq!(normalize_pen_pressure(PEN_MASK_PRESSURE, 4096), Some(1.0));
        // Device does not report pressure: fall back to the mouse default.
        assert_eq!(normalize_pen_pressure(0, 700), None);
        assert_eq!(
            normalize_pen_pressure(PEN_MASK_PRESSURE | 0x2, 700),
            Some(700.0 / 1024.0)
        );
    }

    #[test]
    fn eraser_flags_cover_inverted_and_eraser_but_not_barrel() {
        assert!(!is_eraser_pen(0));
        assert!(!is_eraser_pen(0x1)); // PEN_FLAG_BARREL
        assert!(is_eraser_pen(PEN_FLAG_INVERTED));
        assert!(is_eraser_pen(PEN_FLAG_ERASER));
        assert!(is_eraser_pen(PEN_FLAG_INVERTED | PEN_FLAG_ERASER));
    }

    #[test]
    fn input_source_classification_separates_pen_from_mouse_touch_and_unknown() {
        assert_eq!(classify_input_device(IMDT_PEN_CODE), InputOrigin::Pen);
        assert_eq!(classify_input_device(0), InputOrigin::Unknown);
        assert_eq!(classify_input_device(2), InputOrigin::NonPen); // mouse
        assert_eq!(classify_input_device(4), InputOrigin::NonPen); // touch
        assert_eq!(classify_input_device(16), InputOrigin::NonPen); // touchpad
        assert_eq!(classify_input_device(1), InputOrigin::NonPen); // keyboard
    }

    #[test]
    fn pen_stroke_preserves_pressure_and_eraser_through_promoted_mouse_up() {
        let mut state = PenState::default();
        assert_eq!(state.sample(false), PenSample::default());

        // Down with 512/1024 pressure, eraser end.
        state.on_pen_pointer(
            PointerPhase::Down,
            reading(PEN_MASK_PRESSURE, PEN_FLAG_INVERTED, 512),
        );
        assert_eq!(
            state.sample(true),
            PenSample {
                pressure: Some(0.5),
                eraser: true
            }
        );

        // Drag at 768/1024.
        state.on_pen_pointer(
            PointerPhase::Update { in_contact: true },
            reading(PEN_MASK_PRESSURE, PEN_FLAG_INVERTED, 768),
        );
        assert_eq!(state.sample(true).pressure, Some(0.75));

        // Up reports 0; keep the contact pressure and the eraser tool.
        state.on_pen_pointer(
            PointerPhase::Up,
            reading(PEN_MASK_PRESSURE, PEN_FLAG_INVERTED, 0),
        );
        assert_eq!(
            state.sample(true),
            PenSample {
                pressure: Some(0.75),
                eraser: true
            }
        );
        assert!(state.is_pen_mouse(InputOrigin::Pen));
        assert!(!state.is_pen_mouse(InputOrigin::NonPen));

        state.finish_stroke();
        assert_eq!(state.sample(true), PenSample::default());
    }

    #[test]
    fn tap_keeps_down_pressure_even_if_up_is_seen_first() {
        let mut state = PenState::default();
        state.on_pen_pointer(PointerPhase::Down, reading(PEN_MASK_PRESSURE, 0, 600));
        state.on_pen_pointer(PointerPhase::Up, reading(PEN_MASK_PRESSURE, 0, 0));
        // Promoted mouse down/up arrive after WM_POINTERUP (queued promotion).
        assert_eq!(state.sample(true).pressure, Some(600.0 / 1024.0));
        assert!(state.is_pen_mouse(InputOrigin::Unknown));
        state.finish_stroke();
        assert!(!state.is_pen_mouse(InputOrigin::Unknown));
    }

    #[test]
    fn missing_pressure_mask_and_zero_pressure_on_down_are_fallbacks() {
        let mut state = PenState::default();
        state.on_pen_pointer(PointerPhase::Down, reading(0, 0, 800));
        assert_eq!(state.sample(true), PenSample::default());

        state.on_pen_pointer(PointerPhase::Down, reading(PEN_MASK_PRESSURE, 0, 0));
        assert_eq!(
            state.sample(true),
            PenSample {
                pressure: Some(0.0),
                eraser: false
            }
        );
    }

    #[test]
    fn hover_tracks_eraser_without_pressure_or_leaking_to_unknown_mouse() {
        let mut state = PenState::default();
        state.on_pen_pointer(PointerPhase::Down, reading(PEN_MASK_PRESSURE, 0, 900));
        state.on_pen_pointer(PointerPhase::Up, reading(PEN_MASK_PRESSURE, 0, 0));
        state.finish_stroke();

        // Eraser hovering after the stroke was released.
        state.on_pen_pointer(
            PointerPhase::Update { in_contact: false },
            reading(PEN_MASK_PRESSURE, PEN_FLAG_INVERTED, 0),
        );
        assert_eq!(
            state.sample(true),
            PenSample {
                pressure: None,
                eraser: true
            }
        );
        // A real mouse (or unknown source) must not see the hover eraser.
        assert!(!state.is_pen_mouse(InputOrigin::NonPen));
        assert!(!state.is_pen_mouse(InputOrigin::Unknown));
        assert!(state.is_pen_mouse(InputOrigin::Pen));

        state.on_pen_pointer(PointerPhase::Leave, reading(PEN_MASK_PRESSURE, 0, 0));
        assert_eq!(state, PenState::default());
    }

    #[test]
    fn hover_update_does_not_erase_pending_lifted_stroke() {
        let mut state = PenState::default();
        state.on_pen_pointer(
            PointerPhase::Down,
            reading(PEN_MASK_PRESSURE, PEN_FLAG_INVERTED, 700),
        );
        state.on_pen_pointer(
            PointerPhase::Up,
            reading(PEN_MASK_PRESSURE, PEN_FLAG_INVERTED, 0),
        );
        // Pen still in range: hover update is queued before the promoted mouse-up.
        state.on_pen_pointer(
            PointerPhase::Update { in_contact: false },
            reading(PEN_MASK_PRESSURE, PEN_FLAG_INVERTED, 0),
        );
        assert_eq!(state.sample(true).pressure, Some(700.0 / 1024.0));
        assert!(state.sample(true).eraser);

        // Capture changed after the lift must also keep the pending mouse-up state.
        state.on_pointer_lost();
        assert!(state.sample(true).pressure.is_some());

        state.finish_stroke();
        assert_eq!(state, PenState::default());
    }

    #[test]
    fn canceled_or_lost_contact_resets_active_stroke() {
        let mut state = PenState::default();
        state.on_pen_pointer(
            PointerPhase::Down,
            reading(PEN_MASK_PRESSURE, PEN_FLAG_ERASER, 400),
        );
        state.on_pointer_lost();
        assert_eq!(state, PenState::default());

        // Leave during an active stroke (no up) also resets.
        state.on_pen_pointer(PointerPhase::Down, reading(PEN_MASK_PRESSURE, 0, 400));
        state.on_pen_pointer(PointerPhase::Leave, reading(PEN_MASK_PRESSURE, 0, 0));
        assert_eq!(state, PenState::default());
    }
}
