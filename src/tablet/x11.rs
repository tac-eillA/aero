//! Native X11 / XWayland pen-pressure backend for GPUI 0.2.2.
//!
//! GPUI 0.2.2's X11 backend selects XInput2 master-device events on its own
//! connection and turns tablet pen events into ordinary `MouseDown` /
//! `MouseMove` / `MouseUp` events, dropping the pressure valuator and device
//! identity. Its raw `window_handle` / `display_handle` implementations panic
//! on X11, so this module never calls them and never reaches into GPUI's
//! window or display.
//!
//! Earlier versions opened a second X11 connection that selected the same
//! XI2 events and published pressure/eraser through atomics. That raced with
//! GPUI's connection: the backend could reset pressure before GPUI delivered
//! the matching release (so the final ink sample fell back to full pressure),
//! or classify an eraser press after GPUI had already delivered the press as a
//! pen. Instead this backend registers a minimal, process-local observer in
//! the vendored GPUI X11 backend (`vendor/gpui/src/x11_input.rs`). GPUI calls
//! it immediately before and after delivering each XI2 event it already
//! selected on its own window; there is **no global input selection**, no
//! pointer grab, no root-window monitoring, and no second event connection.
//!
//! The observer:
//!
//! 1. Receives the exact XInput2 event GPUI is about to deliver (source/master
//!    device ids, button, valuator mask and axis values, enter/leave,
//!    hierarchy and device-change notifications).
//! 2. Lazily queries device metadata (XI1 device type, pressure axis label and
//!    min/max range) over a separate metadata-only connection that never
//!    selects events. The query happens synchronously before the event is
//!    delivered, so a newly attached eraser or pen is classified before its
//!    first press reaches the editor. Metadata is refreshed on hierarchy and
//!    device-changed events.
//! 3. Updates a pure tracker on the foreground thread and publishes pressure
//!    and eraser state for the duration of that event. Tip release keeps the
//!    final pen pressure visible to the `MouseUp` handler and clears it
//!    immediately afterwards; a mouse event, leave, device change, removal or
//!    teardown clears stale pen state before any UI handler can observe it.
//! 4. Records pointer interruptions (leave, device change/removal) in
//!    `tablet`'s interruption epoch so a pending capture tap cannot pair
//!    across an interrupted stream.
//!
//! Device classes without a pressure axis still report pen/eraser identity
//! with no pressure sample (`None`), so the editor falls back to its mouse
//! width while still routing an eraser tip to the eraser. Degenerate axes and
//! non-pen devices (mouse, touchpad, touchscreen, keyboard) are rejected.
//!
//! # Single native window ownership
//!
//! The app currently owns one native window. The X11 hook is process-local and
//! observes exactly the pointer events GPUI delivers to its own windows; it
//! does not try to discover windows by PID/WM_CLASS or add multi-window UI.
//! [`install()`] / [`shutdown()`] are reference-counted leases: duplicate
//! session starts share the one hook/backend instead of opening duplicate
//! connections, and the hook is removed and all state cleared immediately when
//! the last owner drops. No background thread or poll join delay remains.

#[cfg(target_os = "linux")]
mod imp {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};

    use gpui::x11_input::{
        X11AxisValue, X11HierarchyDevice, X11InputEvent, X11InputEventKind, X11InputHook,
    };
    use x11rb::protocol::xinput::{
        self, DeviceClassData, DeviceId, DeviceType, Fp3232, HierarchyMask,
    };
    use x11rb::protocol::xproto::ConnectionExt as _;
    use x11rb::rust_connection::RustConnection;

    const TIP_BUTTON: u32 = 1;
    /// Quiet NaN bits used as the "no pressure sample" sentinel. Real samples
    /// are finite and clamped to `0.0..=1.0`.
    const NO_PRESSURE_BITS: u32 = 0x7fc0_0000;

    // -----------------------------------------------------------------------
    // Public (pub(super) to `tablet`) interface
    // -----------------------------------------------------------------------

    /// Start the X11/XWayland pressure backend for this process's window.
    /// Reference-counted: repeated calls while installed share the existing
    /// hook/backend and return `true`. Returns `false` only if the metadata
    /// connection or XInput2 is unavailable.
    pub(crate) fn install() -> bool {
        let mut leases = leases().lock().unwrap_or_else(|poison| poison.into_inner());
        if *leases > 0 {
            *leases += 1;
            return true;
        }
        let shared = shared();
        shared.clear();
        let Ok((conn, _screen)) = RustConnection::connect(None) else {
            shared.clear();
            return false;
        };
        let Some(backend) = Backend::new(conn) else {
            shared.clear();
            return false;
        };
        *backend_slot()
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = Some(backend);
        let hook: Arc<dyn X11InputHook> = Arc::new(X11Hook {
            shared: Arc::clone(shared),
        });
        let _ = gpui::x11_input::set_x11_input_hook(Some(hook));
        *leases = 1;
        true
    }

    /// Release one backend lease. Stops the hook and closes the metadata
    /// connection only when the last owner releases; state is cleared on every
    /// call path. Safe to call more than once and safe when never installed.
    /// Teardown is immediate (no background thread join or poll timeout).
    pub(crate) fn shutdown() {
        let mut leases = leases().lock().unwrap_or_else(|poison| poison.into_inner());
        if *leases == 0 {
            shared().clear();
            return;
        }
        *leases -= 1;
        if *leases > 0 {
            return;
        }
        let _ = gpui::x11_input::set_x11_input_hook(None);
        backend_slot()
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take();
        shared().clear();
    }

    /// Whether the backend currently holds at least one installed lease.
    #[allow(dead_code)]
    pub(crate) fn is_installed() -> bool {
        *leases().lock().unwrap_or_else(|poison| poison.into_inner()) > 0
    }

    /// Pressure for the current pen sample, normalized to `0.0..=1.0`, or
    /// `None` when no pressure-capable stylus tip is down (ordinary mouse,
    /// hover, after tip release, before any sample, backend stopped/absent).
    pub(crate) fn current_pressure() -> Option<f32> {
        let bits = shared().pressure_bits.load(Ordering::Acquire);
        let pressure = f32::from_bits(bits);
        if pressure.is_finite() {
            Some(pressure.clamp(0.0, 1.0))
        } else {
            None
        }
    }

    /// True while the active tablet tool is an eraser (eraser tip down). False
    /// for mouse input and when no tablet tip is active.
    pub(crate) fn is_eraser() -> bool {
        shared().eraser.load(Ordering::Acquire)
    }

    // -----------------------------------------------------------------------
    // Shared state, leases and hook plumbing
    // -----------------------------------------------------------------------

    struct SharedState {
        pressure_bits: AtomicU32,
        eraser: AtomicBool,
    }

    impl SharedState {
        fn new() -> Self {
            Self {
                pressure_bits: AtomicU32::new(NO_PRESSURE_BITS),
                eraser: AtomicBool::new(false),
            }
        }

        fn set(&self, pressure: Option<f32>, eraser: bool) {
            let bits = match pressure {
                Some(p) if p.is_finite() => p.clamp(0.0, 1.0).to_bits(),
                _ => NO_PRESSURE_BITS,
            };
            self.pressure_bits.store(bits, Ordering::Release);
            self.eraser.store(eraser, Ordering::Release);
        }

        fn clear(&self) {
            self.set(None, false);
        }
    }

    static SHARED: OnceLock<Arc<SharedState>> = OnceLock::new();
    static LEASES: OnceLock<Mutex<usize>> = OnceLock::new();
    static BACKEND: OnceLock<Mutex<Option<Backend>>> = OnceLock::new();

    fn shared() -> &'static Arc<SharedState> {
        SHARED.get_or_init(|| Arc::new(SharedState::new()))
    }

    fn leases() -> &'static Mutex<usize> {
        LEASES.get_or_init(|| Mutex::new(0))
    }

    fn backend_slot() -> &'static Mutex<Option<Backend>> {
        BACKEND.get_or_init(|| Mutex::new(None))
    }

    struct X11Hook {
        shared: Arc<SharedState>,
    }

    impl X11InputHook for X11Hook {
        fn before_event(&self, event: &X11InputEvent<'_>) {
            let mut guard = backend_slot()
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            if let Some(backend) = guard.as_mut() {
                backend.handle_event(event);
                backend.publish(&self.shared);
            }
        }

        fn after_event(&self, _event: &X11InputEvent<'_>) {
            let mut guard = backend_slot()
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            if let Some(backend) = guard.as_mut() {
                backend.state.after_event();
                backend.publish(&self.shared);
            }
        }
    }

    // -----------------------------------------------------------------------
    // Pure pressure/device logic (unit tested without an X server)
    // -----------------------------------------------------------------------

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum ToolKind {
        Pen,
        Eraser,
        Other,
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    struct PressureAxis {
        number: u16,
        min: f64,
        max: f64,
    }

    #[derive(Clone, Debug, PartialEq)]
    struct DeviceMeta {
        kind: ToolKind,
        axis: Option<PressureAxis>,
        last_pressure: Option<f32>,
    }

    impl DeviceMeta {
        fn other() -> Self {
            Self {
                kind: ToolKind::Other,
                axis: None,
                last_pressure: None,
            }
        }
    }

    #[derive(Clone, Debug, PartialEq)]
    struct AxisCandidate {
        number: u16,
        label: String,
        min: f64,
        max: f64,
    }

    /// Decode a 32.32 fixed-point XInput2 valuator properly as
    /// `integral + frac / 2^32` (the fraction is unsigned; the signed integral
    /// is the floor for negative two's-complement values).
    fn fp3232_to_f64(value: Fp3232) -> f64 {
        f64::from(value.integral) + f64::from(value.frac) / 4_294_967_296.0
    }

    /// Normalize a raw valuator value against the axis's server-reported range
    /// and clamp to `0.0..=1.0`. Rejects non-finite values and empty ranges.
    fn normalize_pressure(value: f64, min: f64, max: f64) -> Option<f32> {
        if !value.is_finite() || !min.is_finite() || !max.is_finite() || max <= min {
            return None;
        }
        let normalized = (value - min) / (max - min);
        if !normalized.is_finite() {
            return None;
        }
        Some(normalized.clamp(0.0, 1.0) as f32)
    }

    fn normalized_label(label: &str) -> String {
        label
            .chars()
            .filter(|ch| ch.is_ascii_alphanumeric())
            .map(|ch| ch.to_ascii_lowercase())
            .collect()
    }

    /// True only for the pressure valuator labels used by tablet drivers:
    /// Wacom's `Pressure`, libinput's `Abs Pressure` (and spelling variants
    /// with underscores/case differences). Tilt, wheel, distance, X/Y and
    /// touchpad axes do not match.
    fn is_pressure_label(label: &str) -> bool {
        let label = normalized_label(label);
        label == "pressure" || label == "abspressure"
    }

    /// Build tablet metadata from the server's device type atom name, device
    /// name and valuator axes. `type_name` is the XI1 device-type atom
    /// (`STYLUS`, `ERASER`, `MOUSE`, `TOUCHPAD`, ...); `None` is used only as
    /// a fallback for devices beyond the 8-bit XI1 device-id range, where the
    /// name must explicitly identify a pen/stylus/eraser and a valid pressure
    /// axis must exist.
    fn classify_device(
        type_name: Option<&str>,
        device_name: &str,
        axes: &[AxisCandidate],
    ) -> DeviceMeta {
        let pressure_axis = axes
            .iter()
            .find(|axis| {
                is_pressure_label(&axis.label)
                    && axis.min.is_finite()
                    && axis.max.is_finite()
                    && axis.max > axis.min
            })
            .map(|axis| PressureAxis {
                number: axis.number,
                min: axis.min,
                max: axis.max,
            });
        let name_lower = device_name.to_ascii_lowercase();
        let type_norm = type_name.map(|name| name.trim().to_ascii_uppercase());
        let kind = match type_norm.as_deref() {
            Some("ERASER") => ToolKind::Eraser,
            Some("STYLUS") | Some("PEN") => {
                if name_lower.contains("eraser") {
                    ToolKind::Eraser
                } else {
                    ToolKind::Pen
                }
            }
            // Some libinput setups label the tool `TABLET`; only accept it
            // when an actual pressure axis is present (a tablet pad has none).
            Some("TABLET") if pressure_axis.is_some() => {
                if name_lower.contains("eraser") {
                    ToolKind::Eraser
                } else {
                    ToolKind::Pen
                }
            }
            Some(_) => ToolKind::Other,
            None => {
                if pressure_axis.is_none() {
                    ToolKind::Other
                } else if name_lower.contains("eraser") {
                    ToolKind::Eraser
                } else if name_lower.contains("pen")
                    || name_lower.contains("stylus")
                    || name_lower.contains("tablet")
                {
                    ToolKind::Pen
                } else {
                    ToolKind::Other
                }
            }
        };
        DeviceMeta {
            kind,
            axis: if kind == ToolKind::Other {
                None
            } else {
                pressure_axis
            },
            last_pressure: None,
        }
    }

    fn bit_is_set(mask: &[u32], number: u16) -> bool {
        let word_index = usize::from(number) / 32;
        let bit_index = usize::from(number) % 32;
        mask.get(word_index)
            .is_some_and(|word| (*word & (1u32 << bit_index)) != 0)
    }

    /// Return the value for valuator `number` from an XI2 event's
    /// `valuator_mask` + `axisvalues`. The mask has one bit per valuator;
    /// `axisvalues` only contains values for set bits, in ascending valuator
    /// order.
    #[cfg(test)]
    fn valuator_axis_value(
        valuator_mask: &[u32],
        axisvalues: &[Fp3232],
        number: u16,
    ) -> Option<Fp3232> {
        let value_index = valuator_value_index(valuator_mask, number)?;
        axisvalues.get(value_index).copied()
    }

    /// Same lookup for the hook's raw axis payload, avoiding conversion of the
    /// whole slice for each event.
    fn hook_axis_value(
        valuator_mask: &[u32],
        axisvalues: &[X11AxisValue],
        number: u16,
    ) -> Option<Fp3232> {
        let value_index = valuator_value_index(valuator_mask, number)?;
        axisvalues.get(value_index).map(|value| Fp3232 {
            integral: value.integral,
            frac: value.frac,
        })
    }

    fn valuator_value_index(valuator_mask: &[u32], number: u16) -> Option<usize> {
        if !bit_is_set(valuator_mask, number) {
            return None;
        }
        let word_index = usize::from(number) / 32;
        let bit_index = usize::from(number) % 32;
        let mut value_index = 0usize;
        for (index, word) in valuator_mask.iter().enumerate().take(word_index + 1) {
            if index == word_index {
                let lower_bits = if bit_index == 0 {
                    0
                } else {
                    (1u32 << bit_index) - 1
                };
                value_index += (*word & lower_bits).count_ones() as usize;
            } else {
                value_index += word.count_ones() as usize;
            }
        }
        Some(value_index)
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum PointerAction {
        Press(u32),
        Release(u32),
        Move,
    }

    #[derive(Clone, Debug, PartialEq)]
    struct Tracker {
        pressure: Option<f32>,
        eraser: bool,
        tip_down: bool,
        active_source: Option<DeviceId>,
    }

    impl Tracker {
        fn new() -> Self {
            Self {
                pressure: None,
                eraser: false,
                tip_down: false,
                active_source: None,
            }
        }

        fn reset(&mut self) {
            self.pressure = None;
            self.eraser = false;
            self.tip_down = false;
            self.active_source = None;
        }

        fn active_source(&self) -> Option<DeviceId> {
            self.active_source
        }

        fn on_enter(&mut self) {
            if !self.tip_down {
                self.reset();
            }
        }

        /// Pointer left the application window. If the tip is still held we
        /// keep tracking until the release (XI2 delivers release via the
        /// implicit grab); if no button is down on leave, nothing can be held.
        fn on_leave(&mut self, buttons_down: bool) {
            if !self.tip_down || !buttons_down {
                self.reset();
            }
        }

        fn on_device_changed(&mut self, device: DeviceId) {
            if self.active_source == Some(device) {
                self.reset();
            }
        }

        fn handle_pointer(
            &mut self,
            source: DeviceId,
            meta: &mut DeviceMeta,
            action: PointerAction,
            raw_pressure: Option<Fp3232>,
        ) {
            if meta.kind == ToolKind::Other {
                // Mouse/touchpad/touchscreen/keyboard: never expose pen state.
                self.reset();
                return;
            }
            let pressure = match (meta.axis, raw_pressure) {
                (Some(axis), Some(raw)) => {
                    normalize_pressure(fp3232_to_f64(raw), axis.min, axis.max)
                }
                _ => None,
            };
            if let Some(value) = pressure {
                meta.last_pressure = Some(value);
            }
            let tool_is_eraser = meta.kind == ToolKind::Eraser;
            match action {
                PointerAction::Press(button) => {
                    if button == TIP_BUTTON {
                        self.active_source = Some(source);
                        self.tip_down = true;
                        self.eraser = tool_is_eraser;
                        self.pressure = if meta.axis.is_some() {
                            Some(
                                pressure
                                    .or(meta.last_pressure)
                                    .unwrap_or(0.0)
                                    .clamp(0.0, 1.0),
                            )
                        } else {
                            None
                        };
                    } else if !(self.tip_down && self.active_source == Some(source)) {
                        // Barrel button without tip contact: no stale
                        // pressure, but remember the eraser tool identity.
                        self.active_source = Some(source);
                        self.tip_down = false;
                        self.eraser = tool_is_eraser;
                        self.pressure = None;
                    }
                }
                PointerAction::Release(button) => {
                    if button == TIP_BUTTON {
                        if self.active_source == Some(source) || self.active_source.is_none() {
                            self.reset();
                        }
                    } else if !self.tip_down && self.active_source == Some(source) {
                        self.reset();
                    }
                }
                PointerAction::Move => {
                    if self.tip_down && self.active_source == Some(source) {
                        if meta.axis.is_some() {
                            if let Some(value) = pressure {
                                self.pressure = Some(value);
                            } else if self.pressure.is_none() {
                                self.pressure =
                                    Some(meta.last_pressure.unwrap_or(0.0).clamp(0.0, 1.0));
                            }
                        } else {
                            self.pressure = None;
                        }
                    } else if !self.tip_down {
                        // Hover motion from a pen/eraser is not a pressure
                        // sample and must not leave stale state behind.
                        self.reset();
                    }
                }
            }
        }
    }

    /// Foreground event state: the tracker plus a one-event release override so
    /// the final `MouseUp` sample sees the pen's last pressure instead of
    /// falling back to full pressure. `after_event` always clears the override
    /// (and any released tracker state is already `None`).
    #[derive(Clone, Debug, PartialEq)]
    struct EventState {
        tracker: Tracker,
        release_sample: Option<(Option<f32>, bool)>,
    }

    impl EventState {
        fn new() -> Self {
            Self {
                tracker: Tracker::new(),
                release_sample: None,
            }
        }

        fn published(&self) -> (Option<f32>, bool) {
            self.release_sample
                .unwrap_or((self.tracker.pressure, self.tracker.eraser))
        }

        fn before_pointer(
            &mut self,
            source: DeviceId,
            meta: &mut DeviceMeta,
            action: PointerAction,
            raw_pressure: Option<Fp3232>,
        ) {
            self.release_sample = None;
            if meta.kind != ToolKind::Other {
                let pressure = match (meta.axis, raw_pressure) {
                    (Some(axis), Some(raw)) => {
                        normalize_pressure(fp3232_to_f64(raw), axis.min, axis.max)
                    }
                    _ => None,
                };
                if let Some(value) = pressure {
                    meta.last_pressure = Some(value);
                }
                let is_tip_release = action == PointerAction::Release(TIP_BUTTON);
                let was_active_tip = self.tracker.tip_down
                    && (self.tracker.active_source == Some(source)
                        || self.tracker.active_source.is_none());
                if is_tip_release && was_active_tip {
                    let final_pressure = if meta.axis.is_some() {
                        Some(
                            pressure
                                .or(self.tracker.pressure)
                                .or(meta.last_pressure)
                                .unwrap_or(0.0)
                                .clamp(0.0, 1.0),
                        )
                    } else {
                        None
                    };
                    let was_eraser = self.tracker.eraser || meta.kind == ToolKind::Eraser;
                    self.tracker
                        .handle_pointer(source, meta, action, raw_pressure);
                    self.release_sample = Some((final_pressure, was_eraser));
                    return;
                }
            }
            self.tracker
                .handle_pointer(source, meta, action, raw_pressure);
        }

        fn before_enter(&mut self) {
            self.release_sample = None;
            self.tracker.on_enter();
        }

        fn before_leave(&mut self, buttons_down: bool) {
            self.release_sample = None;
            self.tracker.on_leave(buttons_down);
        }

        fn before_device_changed(&mut self, device: DeviceId) {
            self.release_sample = None;
            self.tracker.on_device_changed(device);
        }

        fn after_event(&mut self) {
            self.release_sample = None;
        }
    }

    // -----------------------------------------------------------------------
    // Device metadata queries (no event selection on this connection)
    // -----------------------------------------------------------------------

    fn load_xi1_types(conn: &RustConnection) -> HashMap<u8, String> {
        let mut map = HashMap::new();
        let Ok(cookie) = xinput::list_input_devices(conn) else {
            return map;
        };
        let Ok(reply) = cookie.reply() else {
            return map;
        };
        for device in reply.devices {
            if device.device_type == 0 {
                continue;
            }
            if let Ok(atom_cookie) = conn.get_atom_name(device.device_type)
                && let Ok(atom_reply) = atom_cookie.reply()
            {
                let name = String::from_utf8_lossy(&atom_reply.name).into_owned();
                map.insert(device.device_id, name);
            }
        }
        map
    }

    fn atom_name(
        conn: &RustConnection,
        atom: u32,
        cache: &mut HashMap<u32, String>,
    ) -> Option<String> {
        if atom == 0 {
            return None;
        }
        if let Some(name) = cache.get(&atom) {
            return Some(name.clone());
        }
        let reply = conn.get_atom_name(atom).ok()?.reply().ok()?;
        let name = String::from_utf8_lossy(&reply.name).into_owned();
        cache.insert(atom, name.clone());
        Some(name)
    }

    fn meta_from_device_info(
        conn: &RustConnection,
        info: &xinput::XIDeviceInfo,
        xi1_types: &HashMap<u8, String>,
        atom_cache: &mut HashMap<u32, String>,
    ) -> DeviceMeta {
        if info.type_ != DeviceType::SLAVE_POINTER && info.type_ != DeviceType::FLOATING_SLAVE {
            return DeviceMeta::other();
        }
        let type_name = u8::try_from(info.deviceid)
            .ok()
            .and_then(|id| xi1_types.get(&id))
            .map(String::as_str);
        let device_name = String::from_utf8_lossy(&info.name).into_owned();
        let mut axes = Vec::new();
        for class in &info.classes {
            let DeviceClassData::Valuator(valuator) = &class.data else {
                continue;
            };
            let Some(label) = atom_name(conn, valuator.label, atom_cache) else {
                continue;
            };
            axes.push(AxisCandidate {
                number: valuator.number,
                label,
                min: fp3232_to_f64(valuator.min),
                max: fp3232_to_f64(valuator.max),
            });
        }
        classify_device(type_name, &device_name, &axes)
    }

    fn query_device_meta(
        conn: &RustConnection,
        deviceid: DeviceId,
        xi1_types: &HashMap<u8, String>,
        atom_cache: &mut HashMap<u32, String>,
    ) -> DeviceMeta {
        let Ok(cookie) = xinput::xi_query_device(conn, deviceid) else {
            return DeviceMeta::other();
        };
        let Ok(reply) = cookie.reply() else {
            return DeviceMeta::other();
        };
        let Some(info) = reply.infos.iter().find(|info| info.deviceid == deviceid) else {
            return DeviceMeta::other();
        };
        meta_from_device_info(conn, info, xi1_types, atom_cache)
    }

    /// Preload metadata for all current slave pointer devices so a pen's first
    /// press does not need synchronous queries on the foreground path.
    fn load_all_device_meta(
        conn: &RustConnection,
        xi1_types: &HashMap<u8, String>,
        atom_cache: &mut HashMap<u32, String>,
    ) -> HashMap<DeviceId, DeviceMeta> {
        let mut devices = HashMap::new();
        let Ok(cookie) = xinput::xi_query_device(conn, 0u16) else {
            return devices;
        };
        let Ok(reply) = cookie.reply() else {
            return devices;
        };
        for info in &reply.infos {
            if info.type_ == DeviceType::SLAVE_POINTER || info.type_ == DeviceType::FLOATING_SLAVE {
                devices.insert(
                    info.deviceid,
                    meta_from_device_info(conn, info, xi1_types, atom_cache),
                );
            }
        }
        devices
    }

    // -----------------------------------------------------------------------
    // Backend: metadata connection + foreground event state
    // -----------------------------------------------------------------------

    struct Backend {
        conn: RustConnection,
        state: EventState,
        devices: HashMap<DeviceId, DeviceMeta>,
        xi1_types: HashMap<u8, String>,
        atom_names: HashMap<u32, String>,
    }

    impl Backend {
        fn new(conn: RustConnection) -> Option<Self> {
            let version = xinput::xi_query_version(&conn, 2, 1).ok()?.reply().ok()?;
            if version.major_version < 2 {
                return None;
            }
            let mut backend = Self {
                conn,
                state: EventState::new(),
                devices: HashMap::new(),
                xi1_types: HashMap::new(),
                atom_names: HashMap::new(),
            };
            backend.refresh_metadata();
            Some(backend)
        }

        fn refresh_metadata(&mut self) {
            self.xi1_types = load_xi1_types(&self.conn);
            self.devices = load_all_device_meta(&self.conn, &self.xi1_types, &mut self.atom_names);
        }

        fn publish(&self, shared: &SharedState) {
            let (pressure, eraser) = self.state.published();
            shared.set(pressure, eraser);
        }

        fn pointer_event(
            &mut self,
            source: DeviceId,
            action: PointerAction,
            raw_pressure: Option<Fp3232>,
            source_device: DeviceId,
        ) {
            let Backend {
                conn,
                state,
                devices,
                xi1_types,
                atom_names,
            } = self;
            let source = if source != 0 { source } else { source_device };
            let meta = devices
                .entry(source)
                .or_insert_with(|| query_device_meta(conn, source, xi1_types, atom_names));
            state.before_pointer(source, meta, action, raw_pressure);
        }

        fn handle_event(&mut self, event: &X11InputEvent<'_>) {
            let source = if event.source_id != 0 {
                event.source_id
            } else {
                event.device_id
            };
            match &event.kind {
                X11InputEventKind::ButtonPress {
                    button,
                    valuator_mask,
                    axis_values,
                } => {
                    let meta = self.device_meta(source);
                    let raw = meta
                        .axis
                        .and_then(|axis| hook_axis_value(valuator_mask, axis_values, axis.number));
                    self.pointer_event(source, PointerAction::Press(*button), raw, event.device_id);
                }
                X11InputEventKind::ButtonRelease {
                    button,
                    valuator_mask,
                    axis_values,
                } => {
                    let meta = self.device_meta(source);
                    let raw = meta
                        .axis
                        .and_then(|axis| hook_axis_value(valuator_mask, axis_values, axis.number));
                    self.pointer_event(
                        source,
                        PointerAction::Release(*button),
                        raw,
                        event.device_id,
                    );
                }
                X11InputEventKind::Motion {
                    valuator_mask,
                    axis_values,
                } => {
                    let meta = self.device_meta(source);
                    let raw = meta
                        .axis
                        .and_then(|axis| hook_axis_value(valuator_mask, axis_values, axis.number));
                    self.pointer_event(source, PointerAction::Move, raw, event.device_id);
                }
                X11InputEventKind::Enter => {
                    self.state.before_enter();
                }
                X11InputEventKind::Leave { buttons_down } => {
                    self.state.before_leave(*buttons_down);
                    crate::tablet::note_input_interruption();
                }
                X11InputEventKind::Hierarchy { flags, devices } => {
                    self.handle_hierarchy(*flags, devices);
                }
                X11InputEventKind::DeviceChanged => {
                    self.handle_device_changed(event.source_id, event.device_id);
                }
            }
        }

        fn device_meta(&mut self, source: DeviceId) -> DeviceMeta {
            if let Some(meta) = self.devices.get(&source) {
                return meta.clone();
            }
            let meta = query_device_meta(&self.conn, source, &self.xi1_types, &mut self.atom_names);
            self.devices.insert(source, meta.clone());
            meta
        }

        fn handle_hierarchy(&mut self, flags: u32, devices: &[X11HierarchyDevice]) {
            let active = self.state.tracker.active_source();
            let dangerous = u32::from(HierarchyMask::MASTER_REMOVED)
                | u32::from(HierarchyMask::SLAVE_REMOVED)
                | u32::from(HierarchyMask::SLAVE_DETACHED)
                | u32::from(HierarchyMask::DEVICE_DISABLED);
            let active_removed = active.is_some_and(|active_id| {
                devices.iter().any(|info| {
                    info.device_id == active_id && ((flags | info.flags) & dangerous) != 0
                }) || ((flags & dangerous) != 0 && devices.is_empty())
            });
            self.refresh_metadata();
            if active_removed {
                self.state.release_sample = None;
                self.state.tracker.reset();
            }
            crate::tablet::note_input_interruption();
        }

        fn handle_device_changed(&mut self, source: DeviceId, device: DeviceId) {
            let active_before = self.state.tracker.active_source();
            self.refresh_metadata();
            self.state.before_device_changed(source);
            self.state.before_device_changed(device);
            if active_before.is_some() && self.state.tracker.active_source().is_none() {
                self.state.release_sample = None;
            }
            crate::tablet::note_input_interruption();
        }
    }

    // -----------------------------------------------------------------------
    // Tests
    // -----------------------------------------------------------------------

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn fp3232_decodes_proper_fixed_point() {
            assert_eq!(
                fp3232_to_f64(Fp3232 {
                    integral: 0,
                    frac: 0
                }),
                0.0
            );
            assert_eq!(
                fp3232_to_f64(Fp3232 {
                    integral: 0,
                    frac: 0x8000_0000
                }),
                0.5
            );
            assert_eq!(
                fp3232_to_f64(Fp3232 {
                    integral: 2047,
                    frac: u32::MAX
                }),
                2048.0 - 1.0 / 4_294_967_296.0
            );
            // Signed two's-complement negative: -2 + 0.5 = -1.5.
            assert_eq!(
                fp3232_to_f64(Fp3232 {
                    integral: -2,
                    frac: 0x8000_0000
                }),
                -1.5
            );
            assert_eq!(
                fp3232_to_f64(Fp3232 {
                    integral: -1,
                    frac: 0
                }),
                -1.0
            );
        }

        #[test]
        fn pressure_normalizes_per_axis_range_and_clamps() {
            assert_eq!(normalize_pressure(0.0, 0.0, 2047.0), Some(0.0));
            assert_eq!(normalize_pressure(2047.0, 0.0, 2047.0), Some(1.0));
            let mid = normalize_pressure(1024.0, 0.0, 2047.0).unwrap();
            assert!((mid - 1024.0 / 2047.0).abs() < 1e-6);
            let hi = normalize_pressure(65535.0, 0.0, 65535.0).unwrap();
            assert!((hi - 1.0).abs() < 1e-7);
            // Non-zero minimum range.
            assert_eq!(normalize_pressure(0.0, -10.0, 10.0), Some(0.5));
            // Out-of-range values clamp rather than leaking beyond 0..=1.
            assert_eq!(normalize_pressure(-5.0, 0.0, 100.0), Some(0.0));
            assert_eq!(normalize_pressure(150.0, 0.0, 100.0), Some(1.0));
            // Degenerate / non-finite input is rejected.
            assert_eq!(normalize_pressure(1.0, 5.0, 5.0), None);
            assert_eq!(normalize_pressure(1.0, 5.0, 2.0), None);
            assert_eq!(normalize_pressure(f64::NAN, 0.0, 1.0), None);
            assert_eq!(normalize_pressure(1.0, f64::NEG_INFINITY, 1.0), None);
        }

        #[test]
        fn pressure_axis_label_matching_is_strict() {
            for label in [
                "Pressure",
                "pressure",
                "Abs Pressure",
                "ABS_PRESSURE",
                "abs pressure",
                "AbsPressure",
            ] {
                assert!(is_pressure_label(label), "{label} should match");
            }
            for label in [
                "Abs X",
                "Abs Y",
                "Rel X",
                "Rel Y",
                "Abs Tilt X",
                "Abs Tilt Y",
                "Abs Wheel",
                "Abs Distance",
                "Abs Rotary Z",
                "Touch Pressure Threshold",
                "",
            ] {
                assert!(!is_pressure_label(label), "{label} should not match");
            }
        }

        fn axis(number: u16, label: &str, min: f64, max: f64) -> AxisCandidate {
            AxisCandidate {
                number,
                label: label.to_string(),
                min,
                max,
            }
        }

        #[test]
        fn classifies_stylus_and_eraser_from_type_and_pressure_axis() {
            let pressure = [axis(2, "Pressure", 0.0, 2047.0)];
            let pen = classify_device(Some("STYLUS"), "Wacom Pen stylus", &pressure);
            assert_eq!(pen.kind, ToolKind::Pen);
            assert_eq!(
                pen.axis,
                Some(PressureAxis {
                    number: 2,
                    min: 0.0,
                    max: 2047.0
                })
            );
            let libinput_pen = classify_device(
                Some("STYLUS"),
                "UGTEE Pen",
                &[axis(2, "Abs Pressure", 0.0, 65535.0)],
            );
            assert_eq!(libinput_pen.kind, ToolKind::Pen);
            let eraser = classify_device(Some("ERASER"), "Wacom Eraser", &pressure);
            assert_eq!(eraser.kind, ToolKind::Eraser);
            // Some libinput installs report the generic TABLET type; only
            // accept with a real pressure axis (not a pad).
            assert_eq!(
                classify_device(Some("TABLET"), "Tablet Pen", &pressure).kind,
                ToolKind::Pen
            );
            assert_eq!(
                classify_device(Some("TABLET"), "Tablet Pad", &[]).kind,
                ToolKind::Other
            );
            // A stylus without a pressure axis is still a tool (for eraser
            // identity) but has no pressure axis and reports None pressure.
            let no_axis = classify_device(Some("PEN"), "Pen", &[axis(0, "Abs X", 0.0, 100.0)]);
            assert_eq!(no_axis.kind, ToolKind::Pen);
            assert_eq!(no_axis.axis, None);
        }

        #[test]
        fn rejects_mouse_touchpad_touchscreen_and_degenerate_axes() {
            let pressure = [axis(2, "Abs Pressure", 0.0, 65535.0)];
            for type_name in [
                Some("MOUSE"),
                Some("TOUCHPAD"),
                Some("TOUCHSCREEN"),
                Some("TOUCH"),
                Some("CURSOR"),
                Some("KEYBOARD"),
                Some("JOYSTICK"),
                None,
            ] {
                let meta = classify_device(type_name, "Ordinary mouse", &pressure);
                assert_eq!(meta.kind, ToolKind::Other, "type {type_name:?}");
                assert_eq!(meta.axis, None);
            }
            // Pressure-labelled but invalid range is ignored.
            let bad = classify_device(
                Some("STYLUS"),
                "Wacom Pen",
                &[axis(2, "Pressure", 100.0, 100.0)],
            );
            assert_eq!(bad.axis, None);
            // A TABLET without type info is only recognised by explicit name
            // and a valid pressure axis (fallback for >255 device ids).
            let fallback = classify_device(None, "Wacom Pen stylus", &pressure);
            assert_eq!(fallback.kind, ToolKind::Pen);
            assert!(fallback.axis.is_some());
            let fallback_eraser = classify_device(None, "Wacom Eraser", &pressure);
            assert_eq!(fallback_eraser.kind, ToolKind::Eraser);
        }

        #[test]
        fn valuator_mask_lookup_handles_compact_axisvalues() {
            let v = |integral: i32, frac: u32| Fp3232 { integral, frac };
            let values = [v(10, 0), v(20, 0), v(30, 0)];
            let decode = |value: Option<Fp3232>| value.map(|v| (v.integral, v.frac));
            // Bits 0, 2 and 33 set -> values map 0->10, 2->20, 33->30.
            let mask = [0b101u32, 0b10u32];
            assert_eq!(
                decode(valuator_axis_value(&mask, &values, 0)),
                Some((10, 0))
            );
            assert_eq!(decode(valuator_axis_value(&mask, &values, 1)), None);
            assert_eq!(
                decode(valuator_axis_value(&mask, &values, 2)),
                Some((20, 0))
            );
            assert_eq!(decode(valuator_axis_value(&mask, &values, 32)), None);
            assert_eq!(
                decode(valuator_axis_value(&mask, &values, 33)),
                Some((30, 0))
            );
            assert_eq!(decode(valuator_axis_value(&[], &values, 0)), None);
            // Hook payload uses the same compact indexing.
            let hook_values = [
                X11AxisValue {
                    integral: 10,
                    frac: 0,
                },
                X11AxisValue {
                    integral: 20,
                    frac: 0,
                },
                X11AxisValue {
                    integral: 30,
                    frac: 0,
                },
            ];
            assert_eq!(
                decode(hook_axis_value(&mask, &hook_values, 2)),
                Some((20, 0))
            );
            assert!(hook_axis_value(&mask, &hook_values, 1).is_none());
        }

        fn pen_meta() -> DeviceMeta {
            DeviceMeta {
                kind: ToolKind::Pen,
                axis: Some(PressureAxis {
                    number: 2,
                    min: 0.0,
                    max: 1000.0,
                }),
                last_pressure: None,
            }
        }

        fn eraser_meta() -> DeviceMeta {
            DeviceMeta {
                kind: ToolKind::Eraser,
                axis: Some(PressureAxis {
                    number: 2,
                    min: 0.0,
                    max: 2000.0,
                }),
                last_pressure: None,
            }
        }

        fn raw(pressure: f32) -> Fp3232 {
            Fp3232 {
                integral: pressure.trunc() as i32,
                frac: ((pressure.fract().abs() as f64) * 4_294_967_296.0) as u32,
            }
        }

        #[test]
        fn tracker_follows_pen_tip_pressure_and_releases_cleanly() {
            let mut tracker = Tracker::new();
            let mut meta = pen_meta();
            tracker.handle_pointer(12, &mut meta, PointerAction::Press(1), Some(raw(250.0)));
            assert_eq!(tracker.pressure, Some(0.25));
            assert!(tracker.tip_down);
            assert!(!tracker.eraser);
            tracker.handle_pointer(12, &mut meta, PointerAction::Move, Some(raw(750.0)));
            assert_eq!(tracker.pressure, Some(0.75));
            // Motion without the pressure bit keeps the last value.
            tracker.handle_pointer(12, &mut meta, PointerAction::Move, None);
            assert_eq!(tracker.pressure, Some(0.75));
            tracker.handle_pointer(12, &mut meta, PointerAction::Release(1), Some(raw(800.0)));
            assert_eq!(tracker.pressure, None);
            assert!(!tracker.tip_down);
            assert!(!tracker.eraser);
            assert_eq!(tracker.active_source, None);
            // Hover motion after release never resurrects pressure.
            tracker.handle_pointer(12, &mut meta, PointerAction::Move, Some(raw(0.0)));
            assert_eq!(tracker.pressure, None);
        }

        #[test]
        fn tracker_eraser_reports_pressure_and_eraser_flag() {
            let mut tracker = Tracker::new();
            let mut meta = eraser_meta();
            tracker.handle_pointer(13, &mut meta, PointerAction::Press(1), Some(raw(1000.0)));
            assert_eq!(tracker.pressure, Some(0.5));
            assert!(tracker.eraser);
            tracker.handle_pointer(13, &mut meta, PointerAction::Release(1), Some(raw(0.0)));
            assert_eq!(tracker.pressure, None);
            assert!(!tracker.eraser);
        }

        #[test]
        fn tracker_stylus_tap_press_without_motion_has_pressure() {
            let mut tracker = Tracker::new();
            let mut meta = pen_meta();
            // Initial tap pressure may be zero and is still a real sample.
            tracker.handle_pointer(12, &mut meta, PointerAction::Press(1), Some(raw(0.0)));
            assert_eq!(tracker.pressure, Some(0.0));
            tracker.handle_pointer(12, &mut meta, PointerAction::Release(1), Some(raw(0.0)));
            assert_eq!(tracker.pressure, None);
            // A press event missing the pressure value falls back to the last
            // known value for that device, or 0.0 for a fresh device.
            let mut meta2 = pen_meta();
            tracker.handle_pointer(14, &mut meta2, PointerAction::Press(1), None);
            assert_eq!(tracker.pressure, Some(0.0));
        }

        #[test]
        fn tracker_mouse_and_other_devices_clear_pen_state() {
            let mut tracker = Tracker::new();
            let mut meta = pen_meta();
            tracker.handle_pointer(12, &mut meta, PointerAction::Press(1), Some(raw(500.0)));
            assert_eq!(tracker.pressure, Some(0.5));
            let mut mouse = DeviceMeta::other();
            tracker.handle_pointer(4, &mut mouse, PointerAction::Move, None);
            assert_eq!(tracker.pressure, None);
            assert!(!tracker.eraser);
            assert!(!tracker.tip_down);
            // A mouse press/release after a pen also stays empty.
            tracker.handle_pointer(4, &mut mouse, PointerAction::Press(1), None);
            assert_eq!(tracker.pressure, None);
            tracker.handle_pointer(4, &mut mouse, PointerAction::Release(1), None);
            assert_eq!(tracker.pressure, None);
        }

        #[test]
        fn tracker_pen_without_pressure_axis_is_tool_but_no_pressure() {
            let mut tracker = Tracker::new();
            let mut meta = DeviceMeta {
                kind: ToolKind::Pen,
                axis: None,
                last_pressure: None,
            };
            tracker.handle_pointer(12, &mut meta, PointerAction::Press(1), None);
            assert_eq!(tracker.pressure, None);
            assert!(tracker.tip_down);
            tracker.handle_pointer(12, &mut meta, PointerAction::Move, None);
            assert_eq!(tracker.pressure, None);
        }

        #[test]
        fn tracker_leave_and_device_change_clear_only_when_safe() {
            let mut tracker = Tracker::new();
            let mut meta = pen_meta();
            tracker.handle_pointer(12, &mut meta, PointerAction::Press(1), Some(raw(300.0)));
            tracker.on_leave(true);
            assert_eq!(tracker.pressure, Some(0.3));
            tracker.on_device_changed(12);
            assert_eq!(tracker.pressure, None);
            // Hover leave clears immediately.
            tracker.handle_pointer(12, &mut meta, PointerAction::Move, None);
            assert_eq!(tracker.pressure, None);
            tracker.handle_pointer(12, &mut meta, PointerAction::Press(1), Some(raw(300.0)));
            tracker.on_leave(false);
            assert_eq!(tracker.pressure, None);
        }

        #[test]
        fn release_keeps_final_pressure_for_delivery_then_clears_after_event() {
            let mut state = EventState::new();
            let mut meta = pen_meta();
            let source = 12;
            state.before_pointer(source, &mut meta, PointerAction::Press(1), Some(raw(250.0)));
            assert_eq!(state.published(), (Some(0.25), false));
            state.after_event();
            state.before_pointer(source, &mut meta, PointerAction::Move, Some(raw(700.0)));
            assert_eq!(state.published(), (Some(0.7), false));
            state.after_event();
            // Release without a pressure valuator reuses the last sample for
            // the MouseUp handler, never the editor's full-pressure mouse
            // fallback.
            state.before_pointer(source, &mut meta, PointerAction::Release(1), None);
            assert_eq!(state.published(), (Some(0.7), false));
            // A release carrying its own pressure uses that final sample.
            let (pressure, eraser) = state.published();
            assert!(pressure.is_some_and(|p| (p - 0.7).abs() < 1e-6));
            assert!(!eraser);
            state.after_event();
            assert_eq!(state.published(), (None, false));

            // Release pressure present in the event itself.
            state.before_pointer(source, &mut meta, PointerAction::Press(1), Some(raw(200.0)));
            state.after_event();
            state.before_pointer(
                source,
                &mut meta,
                PointerAction::Release(1),
                Some(raw(400.0)),
            );
            assert_eq!(state.published(), (Some(0.4), false));
            state.after_event();
            assert_eq!(state.published(), (None, false));
            // Stray release with no active press publishes nothing.
            state.before_pointer(
                source,
                &mut meta,
                PointerAction::Release(1),
                Some(raw(900.0)),
            );
            assert_eq!(state.published(), (None, false));
        }

        #[test]
        fn eraser_press_state_is_synchronous_before_delivery() {
            let mut state = EventState::new();
            let mut meta = eraser_meta();
            let source = 23;
            state.before_pointer(
                source,
                &mut meta,
                PointerAction::Press(1),
                Some(raw(1000.0)),
            );
            // This is exactly what the GPUI observer publishes before
            // MouseDown is delivered, so a delayed eraser press cannot be
            // mistaken for a pen.
            assert_eq!(state.published(), (Some(0.5), true));
            state.after_event();
            assert_eq!(state.published(), (Some(0.5), true));
            state.before_pointer(source, &mut meta, PointerAction::Move, Some(raw(1500.0)));
            assert_eq!(state.published(), (Some(0.75), true));
            state.after_event();
            state.before_pointer(source, &mut meta, PointerAction::Release(1), None);
            assert_eq!(state.published(), (Some(0.75), true));
            state.after_event();
            assert_eq!(state.published(), (None, false));
        }

        #[test]
        fn missing_pressure_capability_and_mouse_do_not_leak_state() {
            // Pen/eraser without a pressure axis keep tool identity but publish
            // no pressure sample, preserving the editor's mouse-width fallback.
            let mut state = EventState::new();
            let mut pen_no_axis = DeviceMeta {
                kind: ToolKind::Pen,
                axis: None,
                last_pressure: None,
            };
            state.before_pointer(30, &mut pen_no_axis, PointerAction::Press(1), None);
            assert_eq!(state.published(), (None, false));
            assert!(state.tracker.tip_down);
            state.after_event();
            state.before_pointer(30, &mut pen_no_axis, PointerAction::Release(1), None);
            assert_eq!(state.published(), (None, false));
            state.after_event();
            assert_eq!(state.published(), (None, false));

            let mut eraser_no_axis = DeviceMeta {
                kind: ToolKind::Eraser,
                axis: None,
                last_pressure: None,
            };
            state.before_pointer(31, &mut eraser_no_axis, PointerAction::Press(1), None);
            assert_eq!(state.published(), (None, true));
            state.after_event();
            state.before_pointer(31, &mut eraser_no_axis, PointerAction::Release(1), None);
            assert_eq!(state.published(), (None, true));
            state.after_event();
            assert_eq!(state.published(), (None, false));

            // A mouse move after a pen sample clears pressure/eraser before the
            // mouse handler runs.
            let mut pen = pen_meta();
            state.before_pointer(12, &mut pen, PointerAction::Press(1), Some(raw(500.0)));
            state.after_event();
            assert_eq!(state.published(), (Some(0.5), false));
            let mut mouse = DeviceMeta::other();
            state.before_pointer(4, &mut mouse, PointerAction::Move, None);
            assert_eq!(state.published(), (None, false));
            state.after_event();
            assert_eq!(state.published(), (None, false));
        }

        #[test]
        fn leave_devices_change_and_wrong_source_release_clear_safely() {
            let mut state = EventState::new();
            let mut pen = pen_meta();
            let mut other_pen = pen_meta();
            state.before_pointer(12, &mut pen, PointerAction::Press(1), Some(raw(300.0)));
            state.after_event();
            // Release from an unrelated device cannot end this source's stroke.
            state.before_pointer(15, &mut other_pen, PointerAction::Release(1), None);
            assert_eq!(state.published(), (Some(0.3), false));
            state.after_event();
            // Leave with a held tip retains tracking for the implicit-grab up.
            state.before_leave(true);
            assert_eq!(state.published(), (Some(0.3), false));
            state.after_event();
            // Device change/removal clears state.
            state.before_device_changed(12);
            assert_eq!(state.published(), (None, false));
            state.after_event();
            assert_eq!(state.published(), (None, false));
        }

        /// Opt-in live X11 hook test. Run with a private Xvfb `DISPLAY` and
        /// `AERO_TABLET_X11_LIVE_TEST=1`. Covers install on the metadata-only
        /// connection, duplicate-install lease sharing, a pointer event driven
        /// through the foreground hook for device id 4 (the Xvfb mouse/unknown
        /// descriptor) staying no-pressure/no-eraser, and immediate teardown
        /// that removes the GPUI hook and clears state. It does not discover or
        /// reparent windows, does not use decoy windows, and does not inject
        /// fake XTEST input; it is not a real-pen test.
        #[test]
        fn live_x11_hook_installs_refcounts_and_tears_down_immediately() {
            if std::env::var_os("AERO_TABLET_X11_LIVE_TEST").is_none() {
                return;
            }
            assert_eq!(current_pressure(), None);
            assert!(!is_eraser());
            assert!(!is_installed());
            assert!(install());
            assert!(is_installed());
            // Duplicate session start shares the single hook/backend.
            assert!(install());
            assert!(is_installed());
            shutdown();
            assert!(is_installed());
            assert_eq!(current_pressure(), None);
            assert!(!is_eraser());

            // Drive the installed foreground hook directly with a pointer event
            // from an unknown/mouse device: it must classify it as non-pen and
            // never report pressure or eraser.
            let hook = gpui::x11_input::current_x11_input_hook().expect("hook installed");
            let axes = [X11AxisValue {
                integral: 10,
                frac: 0,
            }];
            let event = X11InputEvent {
                kind: X11InputEventKind::ButtonPress {
                    button: 1,
                    valuator_mask: &[0b100],
                    axis_values: &axes,
                },
                device_id: 4,
                source_id: 4,
                window: 1,
            };
            hook.before_event(&event);
            assert_eq!(current_pressure(), None);
            assert!(!is_eraser());
            hook.after_event(&event);
            assert_eq!(current_pressure(), None);
            assert!(!is_eraser());

            // Final release drops the hook and closes the metadata connection
            // synchronously.
            let started = std::time::Instant::now();
            shutdown();
            let elapsed = started.elapsed();
            assert!(!is_installed());
            assert_eq!(current_pressure(), None);
            assert!(!is_eraser());
            assert!(
                gpui::x11_input::current_x11_input_hook().is_none(),
                "hook must be removed on teardown"
            );
            assert!(
                elapsed < std::time::Duration::from_millis(100),
                "X11 teardown should be immediate, took {elapsed:?}"
            );
            // Repeated shutdown without a lease is harmless.
            shutdown();
            assert!(!is_installed());
        }
    }
}

#[cfg(target_os = "linux")]
pub(super) use imp::{current_pressure, install, is_eraser, shutdown};

// The platform-independent stub keeps this module compilable if a caller
// declares it on a non-Linux target; no X11 code is built there.
#[cfg(not(target_os = "linux"))]
pub(super) fn install() -> bool {
    false
}
#[cfg(not(target_os = "linux"))]
pub(super) fn shutdown() {}
#[cfg(not(target_os = "linux"))]
pub(super) fn current_pressure() -> Option<f32> {
    None
}
#[cfg(not(target_os = "linux"))]
pub(super) fn is_eraser() -> bool {
    false
}
