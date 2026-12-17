//! Editor-local state for the signature rectangle + double-tap capture gesture.
//!
//! This module is deliberately free of GPUI and timers so the interaction can
//! be unit tested with synthetic pen pressure and explicit down/up timestamps.
//! The graph editor owns the actual `<canvas>` / mouse plumbing; this state
//! machine owns:
//!
//! * recognizing a completed freehand pen stroke as a near-rectangle and
//!   arming a transient marquee (never persisting the marquee itself),
//! * the precise `Capture` tool's drag-out region (no ink stroke at all),
//! * pairing two physical pen/mouse taps inside the marquee using explicit
//!   down/up timestamps (never OS `click_count`), and
//! * cancelling pending state on invalid taps and editor interruptions.

use std::time::Duration;

#[cfg(test)]
use aero::gesture::recognize_rectangle;
use aero::gesture::{DOUBLE_TAP_MIN_INTERVAL, DoubleTap, Region, is_tap};
#[cfg(test)]
use aero::graph::InkPoint;

/// Concise instruction shown next to an active marquee.
pub const MARQUEE_INSTRUCTION: &str = "Double-tap inside to send";

/// What created an active marquee.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Marquee {
    /// Axis-aligned region in graph world coordinates.
    pub region: Region,
    /// Index in `Graph::strokes()` of the freehand rectangle stroke that was
    /// recognized, or `None` for the precise drag tool (which creates no ink).
    pub stroke_index: Option<usize>,
}

impl Marquee {
    /// Inclusive test for a graph-space point (e.g. a pen contact).
    pub fn contains_world(&self, x: f32, y: f32) -> bool {
        self.region.contains(x, y)
    }
}

/// An in-progress precise `Capture` tool drag. Coordinates are kept in both
/// canvas-local screen pixels and graph world units so moving the pointer can
/// update the preview without changing the viewport.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PreciseDrag {
    pub start_local: (f32, f32),
    pub start_world: (f32, f32),
    pub current_local: (f32, f32),
    pub current_world: (f32, f32),
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct InsidePress {
    down_at: Duration,
    down_local: (f32, f32),
    /// Whether `down_at` came from the native tablet frame timestamp rather
    /// than the editor's local dispatch clock.
    native_time: bool,
}

/// A completed capture handed back to the editor when the second tap lands.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CapturedRegion {
    pub region: Region,
    pub stroke_index: Option<usize>,
}

/// Result of starting a primary-pointer contact while the editor is in Draw
/// mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContactStart {
    /// No marquee is active: the caller should perform its normal tool action.
    NoMarquee,
    /// Contact began inside the marquee: consumed as a tap candidate; never
    /// draws ink.
    Inside,
    /// Contact began outside the marquee: the marquee and any pending first
    /// tap were cancelled; the caller must not emit a capture.
    CancelledOutside,
}

/// Result of lifting the primary pointer from an inside-marquee contact.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ContactEnd {
    /// No inside-marquee contact was active.
    None,
    /// A valid first tap was recorded; waiting for the second tap inside the
    /// timing/distance window.
    TapPending,
    /// Contact was not a valid tap (held too long, moved too far, ended
    /// outside, or had bad time). Any pending first tap was reset.
    Invalid,
    /// The second valid tap completed the gesture. The marquee has already
    /// been cleared; the editor must emit exactly one `Capture` event.
    Captured(CapturedRegion),
}

/// Transient capture state owned by the editor.
#[derive(Clone, Debug)]
pub struct RegionState {
    marquee: Option<Marquee>,
    precise: Option<PreciseDrag>,
    double_tap: DoubleTap,
    press: Option<InsidePress>,
    /// Completion timestamp of the previous valid tap, used to keep distinct
    /// physical contacts separated by at least the gesture module's stutter
    /// window when several queued pen frames are dispatched in one batch.
    last_completion: Option<Duration>,
    /// True after a valid first tap until it pairs, is rejected, or is
    /// invalidated. Native taps deliberately keep `last_completion` empty, so
    /// this flag tracks pending pairing independently of the local clock.
    awaiting_second: bool,
    /// Last observed native-input interruption epoch. Any change means a
    /// pending tap or in-progress contact crossed a pointer interruption
    /// (proximity loss, device removal/change, or surface switch) and must be
    /// discarded before the next contact is evaluated.
    seen_interruption: u64,
}

impl Default for RegionState {
    fn default() -> Self {
        Self {
            marquee: None,
            precise: None,
            double_tap: DoubleTap::default(),
            press: None,
            last_completion: None,
            awaiting_second: false,
            seen_interruption: crate::tablet::input_interruption_epoch(),
        }
    }
}

impl RegionState {
    /// Active transient marquee, if any.
    pub fn marquee(&self) -> Option<Marquee> {
        self.marquee
    }

    /// Active precise drag, if any.
    pub fn precise_drag(&self) -> Option<PreciseDrag> {
        self.precise
    }

    /// True while an inside-marquee contact is being tracked between down/up.
    pub fn is_tracking_tap(&self) -> bool {
        self.press.is_some()
    }

    /// True when no marquee, precise drag, or tracked contact remains.
    #[cfg(test)]
    pub fn is_idle(&self) -> bool {
        self.marquee.is_none() && self.precise.is_none() && self.press.is_none()
    }

    /// Drop every transient capture state and any pending first tap. The
    /// recognized rectangle stroke (if any) was already committed to the graph
    /// as ordinary ink, so cancelling never loses the user's drawing.
    pub fn cancel(&mut self) -> bool {
        let changed = self.marquee.is_some()
            || self.precise.is_some()
            || self.press.is_some()
            || self.awaiting_second;
        self.marquee = None;
        self.precise = None;
        self.press = None;
        self.last_completion = None;
        self.awaiting_second = false;
        self.double_tap.reset();
        self.seen_interruption = crate::tablet::input_interruption_epoch();
        changed
    }

    /// Drop an in-progress press and any pending first-tap pairing consent
    /// while keeping the visible marquee (and its ink) intact. Overlay/sheet
    /// interruptions call this so the next tap must start a fresh deliberate
    /// pair instead of pairing with a contact from before the interruption.
    pub fn cancel_pending_tap(&mut self) -> bool {
        let changed =
            self.press.is_some() || self.awaiting_second || self.last_completion.is_some();
        self.press = None;
        self.last_completion = None;
        self.awaiting_second = false;
        self.double_tap.reset();
        self.seen_interruption = crate::tablet::input_interruption_epoch();
        changed
    }

    /// Consume any intervening native-pointer interruption. Pending tap
    /// pairing and an in-progress contact are dropped; the visible marquee is
    /// deliberately kept so the user can tap again without redrawing the box.
    fn sync_interruptions(&mut self) -> bool {
        let epoch = crate::tablet::input_interruption_epoch();
        if epoch == self.seen_interruption {
            return false;
        }
        self.seen_interruption = epoch;
        let had_pending =
            self.press.take().is_some() || self.awaiting_second || self.last_completion.is_some();
        self.last_completion = None;
        self.awaiting_second = false;
        self.double_tap.reset();
        had_pending
    }

    fn arm_marquee(&mut self, region: Region, stroke_index: Option<usize>) {
        self.marquee = Some(Marquee {
            region,
            stroke_index,
        });
        self.precise = None;
        self.press = None;
        self.last_completion = None;
        self.awaiting_second = false;
        self.double_tap.reset();
        self.seen_interruption = crate::tablet::input_interruption_epoch();
    }

    fn reject_tap(&mut self) -> ContactEnd {
        self.last_completion = None;
        self.awaiting_second = false;
        self.double_tap.reset();
        ContactEnd::Invalid
    }

    /// Arm a marquee for a region already recognized by the caller.
    pub fn arm_recognized(&mut self, region: Region, stroke_index: usize) {
        self.arm_marquee(region, Some(stroke_index));
    }

    /// Recognize a completed pen stroke (on tip up). Returns the region when
    /// the stroke is a near-rectangle and arms the transient marquee.
    #[cfg(test)]
    pub fn recognize_pen_stroke(
        &mut self,
        points: &[InkPoint],
        zoom: f32,
        stroke_index: usize,
    ) -> Option<Region> {
        let region = recognize_rectangle(points, zoom)?;
        self.arm_recognized(region, stroke_index);
        Some(region)
    }

    /// Begin a primary-pointer contact. When a marquee is active, contacts
    /// inside become tap candidates (no ink); contacts outside dismiss the
    /// marquee and reset the pending tap.
    pub fn begin_contact(
        &mut self,
        local: (f32, f32),
        world: (f32, f32),
        at: Duration,
    ) -> ContactStart {
        self.sync_interruptions();
        let Some(marquee) = self.marquee else {
            return ContactStart::NoMarquee;
        };
        let finite = local.0.is_finite()
            && local.1.is_finite()
            && world.0.is_finite()
            && world.1.is_finite();
        if finite && marquee.contains_world(world.0, world.1) {
            if self.press.is_none() {
                let native_time = crate::tablet::current_event_time();
                self.press = Some(InsidePress {
                    down_at: native_time.unwrap_or(at),
                    down_local: local,
                    native_time: native_time.is_some(),
                });
            }
            ContactStart::Inside
        } else {
            self.cancel();
            ContactStart::CancelledOutside
        }
    }

    /// Finish an inside-marquee contact using the explicit pen/mouse up
    /// timestamp and final position. `up_world` must be supplied (finite) and
    /// inside the marquee for a valid tap. Only a valid second tap returns
    /// [`ContactEnd::Captured`] and clears the marquee.
    pub fn end_contact(
        &mut self,
        up_local: Option<(f32, f32)>,
        up_world: Option<(f32, f32)>,
        at: Duration,
    ) -> ContactEnd {
        let interrupted = self.sync_interruptions();
        let Some(press) = self.press.take() else {
            return if interrupted {
                self.reject_tap()
            } else {
                ContactEnd::None
            };
        };
        let Some((ux, uy)) = up_local.filter(|&(x, y)| x.is_finite() && y.is_finite()) else {
            return self.reject_tap();
        };
        let Some((wx, wy)) = up_world.filter(|&(x, y)| x.is_finite() && y.is_finite()) else {
            return self.reject_tap();
        };
        let Some(marquee) = self.marquee else {
            return self.reject_tap();
        };
        if !marquee.contains_world(wx, wy) {
            return self.reject_tap();
        }
        // Prefer the native Wayland frame timestamp when both ends of the
        // contact carry one. This keeps tap duration and double-tap spacing
        // on the wire clock even when the foreground pump dispatches several
        // queued frames late in one turn. Never mix the native and local
        // clocks within one contact.
        let native_time = crate::tablet::current_event_time();
        let (at, native_time) = match (native_time, press.native_time) {
            (Some(time), true) => (time, true),
            (None, false) => (at, false),
            _ => return self.reject_tap(),
        };
        let Some(duration) = at.checked_sub(press.down_at) else {
            return self.reject_tap();
        };
        let distance = (ux - press.down_local.0).hypot(uy - press.down_local.1);
        if !is_tap(distance, duration) {
            return self.reject_tap();
        }
        let completion = if native_time {
            // The wire timestamps already separate physical contacts. Do not
            // pace duplicate/stuttering timestamps into a synthetic pair:
            // DoubleTap's minimum interval rejects them as duplicates, and
            // stale/backwards times cannot pass as a fresh pair.
            self.last_completion = None;
            at
        } else {
            // A local mouse path may hand several queued down/up pairs to the
            // editor in one foreground turn, making distinct contacts look
            // almost simultaneous. Our press state already proves this is a
            // separate completed contact (duplicate ups return `None` above),
            // so pace its completion timestamp past the stutter window while
            // keeping real elapsed times for the normal and timeout cases.
            let completion = match self.last_completion {
                Some(prev) if at < prev + DOUBLE_TAP_MIN_INTERVAL => prev + DOUBLE_TAP_MIN_INTERVAL,
                _ => at,
            };
            self.last_completion = Some(completion);
            completion
        };
        if self.double_tap.tap(ux, uy, completion) {
            let marquee = self.marquee.take().unwrap_or(marquee);
            self.precise = None;
            self.press = None;
            self.last_completion = None;
            self.awaiting_second = false;
            self.double_tap.reset();
            ContactEnd::Captured(CapturedRegion {
                region: marquee.region,
                stroke_index: marquee.stroke_index,
            })
        } else {
            self.awaiting_second = true;
            ContactEnd::TapPending
        }
    }

    /// Start a precise `Capture` drag. Any previous marquee/pending tap is
    /// cancelled first; no ink stroke is created.
    pub fn begin_precise_drag(&mut self, local: (f32, f32), world: (f32, f32)) -> bool {
        if ![local.0, local.1, world.0, world.1]
            .into_iter()
            .all(f32::is_finite)
        {
            return false;
        }
        self.cancel();
        self.precise = Some(PreciseDrag {
            start_local: local,
            start_world: world,
            current_local: local,
            current_world: world,
        });
        true
    }

    /// Update a precise drag's current corner. Returns true if it changed.
    pub fn update_precise_drag(&mut self, local: (f32, f32), world: (f32, f32)) -> bool {
        if ![local.0, local.1, world.0, world.1]
            .into_iter()
            .all(f32::is_finite)
        {
            return false;
        }
        let Some(drag) = self.precise.as_mut() else {
            return false;
        };
        if drag.current_local == local && drag.current_world == world {
            return false;
        }
        drag.current_local = local;
        drag.current_world = world;
        true
    }

    /// Preview region of the active precise drag, if it already meets the
    /// minimum screen size.
    pub fn precise_preview(&self, zoom: f32) -> Option<Region> {
        let drag = self.precise?;
        Region::from_corners(
            drag.start_world.0,
            drag.start_world.1,
            drag.current_world.0,
            drag.current_world.1,
            zoom,
        )
    }

    /// End a precise drag. A large enough drag arms a marquee with no
    /// associated ink stroke; tiny/invalid drags simply vanish.
    pub fn finish_precise_drag(
        &mut self,
        up_local: Option<(f32, f32)>,
        up_world: Option<(f32, f32)>,
        zoom: f32,
    ) -> Option<Region> {
        let mut drag = self.precise.take()?;
        if let (Some(local), Some(world)) = (up_local, up_world)
            && [local.0, local.1, world.0, world.1]
                .into_iter()
                .all(f32::is_finite)
        {
            drag.current_local = local;
            drag.current_world = world;
        }
        let region = Region::from_corners(
            drag.start_world.0,
            drag.start_world.1,
            drag.current_world.0,
            drag.current_world.1,
            zoom,
        )?;
        self.arm_marquee(region, None);
        Some(region)
    }

    /// Cancel an in-progress precise drag, if any.
    pub fn cancel_precise_drag(&mut self) -> bool {
        self.precise.take().is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aero::gesture::{DOUBLE_TAP_MAX_DISTANCE_PX, DOUBLE_TAP_MAX_INTERVAL, TAP_MAX_DISTANCE_PX};
    use aero::graph::{Graph, Stroke};
    use std::time::Duration;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn outline(l: f32, t: f32, r: f32, b: f32, per_side: usize) -> Vec<(f32, f32)> {
        let corners = [(l, t), (r, t), (r, b), (l, b)];
        let mut out = Vec::new();
        for i in 0..4 {
            let a = corners[i];
            let c = corners[(i + 1) % 4];
            for k in 0..per_side {
                let f = k as f32 / per_side as f32;
                out.push((a.0 + (c.0 - a.0) * f, a.1 + (c.1 - a.1) * f));
            }
        }
        out.push(corners[0]);
        out
    }

    fn ink_points(path: &[(f32, f32)]) -> Vec<InkPoint> {
        path.iter()
            .enumerate()
            .map(|(i, &(x, y))| InkPoint {
                x,
                y,
                // Deliberately varied pressure: geometry must not depend on it.
                pressure: if i % 2 == 0 { 0.15 } else { 0.95 },
            })
            .collect()
    }

    fn stroke(points: Vec<InkPoint>) -> Stroke {
        Stroke {
            points,
            color: 0x24C4E4,
            width: 4.0,
        }
    }

    fn armed_state(l: f32, t: f32, r: f32, b: f32) -> (RegionState, Vec<InkPoint>) {
        let pts = ink_points(&outline(l, t, r, b, 16));
        let mut state = RegionState::default();
        state.recognize_pen_stroke(&pts, 1.0, 0).unwrap();
        (state, pts)
    }

    #[test]
    fn pen_rectangle_arms_marquee_on_tip_up_without_emitting() {
        let mut state = RegionState::default();
        let pts = ink_points(&outline(40.0, 50.0, 260.0, 190.0, 20));
        // Hover / partial strokes never arm the marquee: only a completed
        // near-rectangle does.
        assert!(
            state
                .recognize_pen_stroke(&pts[..pts.len() / 2], 1.0, 0)
                .is_none()
        );
        assert!(state.marquee().is_none());
        let region = state.recognize_pen_stroke(&pts, 1.0, 3).unwrap();
        assert_eq!(
            (region.left, region.top, region.right, region.bottom),
            (40.0, 50.0, 260.0, 190.0)
        );
        let marquee = state.marquee().unwrap();
        assert_eq!(marquee.stroke_index, Some(3));
        assert!(marquee.contains_world(150.0, 120.0));
        assert!(!marquee.contains_world(20.0, 120.0));
        // Recognition alone never produces a Capture event.
        assert_eq!(
            state.end_contact(Some((150.0, 120.0)), Some((150.0, 120.0)), ms(10)),
            ContactEnd::None
        );
    }

    #[test]
    fn physical_double_tap_inside_emits_once_and_removes_only_the_box_stroke() {
        let mut graph = Graph::new();
        // Existing sketch content on both sides of the rectangle.
        graph
            .add_stroke(stroke(vec![
                InkPoint {
                    x: 10.0,
                    y: 10.0,
                    pressure: 1.0,
                },
                InkPoint {
                    x: 20.0,
                    y: 15.0,
                    pressure: 1.0,
                },
            ]))
            .unwrap();
        graph
            .add_stroke(stroke(vec![InkPoint {
                x: 300.0,
                y: 300.0,
                pressure: 1.0,
            }]))
            .unwrap();
        let box_points = ink_points(&outline(60.0, 80.0, 220.0, 180.0, 16));
        let box_index = graph.strokes().len();
        graph.add_stroke(stroke(box_points.clone())).unwrap();

        let mut state = RegionState::default();
        let region = state
            .recognize_pen_stroke(&box_points, 1.0, box_index)
            .unwrap();
        assert_eq!(state.marquee().unwrap().stroke_index, Some(box_index));

        let mut captures = Vec::new();
        let feed = |state: &mut RegionState,
                    down: (f32, f32),
                    up: (f32, f32),
                    down_t: Duration,
                    up_t: Duration|
         -> Option<CapturedRegion> {
            let start = state.begin_contact(down, down, down_t);
            assert_eq!(start, ContactStart::Inside);
            match state.end_contact(Some(up), Some(up), up_t) {
                ContactEnd::Captured(c) => Some(c),
                _ => None,
            }
        };

        // First tap is valid but must not capture.
        assert!(feed(&mut state, (140.0, 130.0), (141.0, 131.0), ms(100), ms(145)).is_none());
        assert!(captures.is_empty());
        assert!(state.marquee().is_some());

        // Second tap at nearly the same coordinates ~175ms completion-to-
        // completion: pair completes once.
        if let Some(captured) = feed(&mut state, (140.5, 130.5), (140.0, 130.0), ms(270), ms(320)) {
            captures.push(captured);
        }
        assert_eq!(
            captures,
            vec![CapturedRegion {
                region,
                stroke_index: Some(box_index)
            }]
        );
        assert!(state.marquee().is_none());

        // Editor reaction: strip the recognized rectangle stroke from ink and
        // emit Changed/Capture exactly once. No tap dots were ever added.
        let captured = captures[0];
        let snapshot = graph.clone();
        let mut strokes = graph.strokes().to_vec();
        strokes.remove(captured.stroke_index.unwrap());
        graph.replace_strokes(strokes).unwrap();
        assert_eq!(graph.strokes().len(), 2);
        assert!(
            graph
                .strokes()
                .iter()
                .all(|s| s != &stroke(box_points.clone()))
        );
        assert!(
            snapshot.strokes().len() == 3,
            "undo snapshot still has the box if needed"
        );

        // Duplicate up events and a later third contact cannot emit again.
        assert_eq!(
            state.end_contact(Some((140.0, 130.0)), Some((140.0, 130.0)), ms(330)),
            ContactEnd::None
        );
        assert_eq!(
            state.begin_contact((140.0, 130.0), (140.0, 130.0), ms(400)),
            ContactStart::NoMarquee
        );
        assert_eq!(
            state.end_contact(Some((140.0, 130.0)), Some((140.0, 130.0)), ms(430)),
            ContactEnd::None
        );
        assert_eq!(captures.len(), 1);
    }

    #[test]
    fn single_tap_hover_hold_and_slow_second_tap_never_capture() {
        let (mut state, _) = armed_state(20.0, 20.0, 240.0, 180.0);
        // One valid tap only: pending, marquee still visible.
        assert_eq!(
            state.begin_contact((100.0, 100.0), (100.0, 100.0), ms(0)),
            ContactStart::Inside
        );
        assert_eq!(
            state.end_contact(Some((100.0, 100.0)), Some((100.0, 100.0)), ms(60)),
            ContactEnd::TapPending
        );
        // Hold past the 300ms tap duration: invalid, pending first tap reset.
        assert_eq!(
            state.begin_contact((100.0, 100.0), (100.0, 100.0), ms(200)),
            ContactStart::Inside
        );
        assert_eq!(
            state.end_contact(Some((100.0, 100.0)), Some((100.0, 100.0)), ms(560)),
            ContactEnd::Invalid
        );
        assert!(state.marquee().is_some());
        // A new quick tap after the invalid one starts a fresh first tap.
        assert_eq!(
            state.begin_contact((100.0, 100.0), (100.0, 100.0), ms(700)),
            ContactStart::Inside
        );
        assert_eq!(
            state.end_contact(Some((100.0, 100.0)), Some((100.0, 100.0)), ms(740)),
            ContactEnd::TapPending
        );
        // Second tap after double-tap timeout is too late: becomes first tap.
        assert_eq!(
            state.begin_contact((100.0, 100.0), (100.0, 100.0), ms(1_400)),
            ContactStart::Inside
        );
        assert_eq!(
            state.end_contact(Some((100.0, 100.0)), Some((100.0, 100.0)), ms(1_440)),
            ContactEnd::TapPending
        );
        // A tap that moves too far is invalid.
        assert_eq!(
            state.begin_contact((100.0, 100.0), (100.0, 100.0), ms(1_500)),
            ContactStart::Inside
        );
        assert_eq!(
            state.end_contact(
                Some((100.0 + TAP_MAX_DISTANCE_PX + 1.0, 100.0)),
                Some((100.0 + TAP_MAX_DISTANCE_PX + 1.0, 100.0)),
                ms(1_540)
            ),
            ContactEnd::Invalid
        );
        assert!(state.marquee().is_some());
    }

    #[test]
    fn outside_contact_and_invalid_taps_cancel_pending_state() {
        let (mut state, _) = armed_state(20.0, 20.0, 240.0, 180.0);
        // First tap pending inside.
        assert_eq!(
            state.begin_contact((100.0, 100.0), (100.0, 100.0), ms(0)),
            ContactStart::Inside
        );
        assert_eq!(
            state.end_contact(Some((100.0, 100.0)), Some((100.0, 100.0)), ms(50)),
            ContactEnd::TapPending
        );
        // Contact outside the marquee dismisses it and cancels the pending tap.
        assert_eq!(
            state.begin_contact((10.0, 10.0), (10.0, 10.0), ms(150)),
            ContactStart::CancelledOutside
        );
        assert!(state.marquee().is_none());
        assert_eq!(
            state.end_contact(Some((10.0, 10.0)), Some((10.0, 10.0)), ms(190)),
            ContactEnd::None
        );
        // Re-arm a marquee; old first tap must not pair with a new tap.
        let pts = ink_points(&outline(20.0, 20.0, 240.0, 180.0, 16));
        state.recognize_pen_stroke(&pts, 1.0, 0).unwrap();
        assert_eq!(
            state.begin_contact((100.0, 100.0), (100.0, 100.0), ms(220)),
            ContactStart::Inside
        );
        assert_eq!(
            state.end_contact(Some((100.0, 100.0)), Some((100.0, 100.0)), ms(250)),
            ContactEnd::TapPending
        );
        assert!(
            state.marquee().is_some(),
            "a first tap alone never captures"
        );

        // Up outside the region is an invalid tap, not a capture.
        let (mut state, _) = armed_state(20.0, 20.0, 240.0, 180.0);
        assert_eq!(
            state.begin_contact((100.0, 100.0), (100.0, 100.0), ms(0)),
            ContactStart::Inside
        );
        assert_eq!(
            state.end_contact(Some((260.0, 100.0)), Some((260.0, 100.0)), ms(60)),
            ContactEnd::Invalid
        );
        assert!(state.marquee().is_some());

        // Two taps too far apart on screen do not pair.
        assert_eq!(
            state.begin_contact((100.0, 100.0), (100.0, 100.0), ms(200)),
            ContactStart::Inside
        );
        assert_eq!(
            state.end_contact(Some((100.0, 100.0)), Some((100.0, 100.0)), ms(230)),
            ContactEnd::TapPending
        );
        let far = 100.0 + DOUBLE_TAP_MAX_DISTANCE_PX + 1.0;
        assert_eq!(
            state.begin_contact((far, 100.0), (far, 100.0), ms(350)),
            ContactStart::Inside
        );
        assert_eq!(
            state.end_contact(Some((far, 100.0)), Some((far, 100.0)), ms(380)),
            ContactEnd::TapPending
        );
        assert!(state.marquee().is_some());
        // That far tap became the new first tap, so a close follow-up works.
        assert_eq!(
            state.begin_contact((far, 100.0), (far, 100.0), ms(450)),
            ContactStart::Inside
        );
        assert_eq!(
            state.end_contact(Some((far, 100.0)), Some((far, 100.0)), ms(480)),
            ContactEnd::Captured(CapturedRegion {
                region: state_region(20.0, 20.0, 240.0, 180.0),
                stroke_index: Some(0),
            })
        );

        // Cancelling a marquee (Escape / blur / edit) resets a pending tap.
        let (mut state, _) = armed_state(20.0, 20.0, 240.0, 180.0);
        assert_eq!(
            state.begin_contact((100.0, 100.0), (100.0, 100.0), ms(0)),
            ContactStart::Inside
        );
        assert_eq!(
            state.end_contact(Some((100.0, 100.0)), Some((100.0, 100.0)), ms(40)),
            ContactEnd::TapPending
        );
        assert!(state.cancel());
        assert!(state.is_idle());
        assert!(!state.cancel());
        state
            .recognize_pen_stroke(&ink_points(&outline(20.0, 20.0, 240.0, 180.0, 16)), 1.0, 0)
            .unwrap();
        assert_eq!(
            state.begin_contact((100.0, 100.0), (100.0, 100.0), ms(100)),
            ContactStart::Inside
        );
        assert_eq!(
            state.end_contact(Some((100.0, 100.0)), Some((100.0, 100.0)), ms(140)),
            ContactEnd::TapPending
        );
    }

    fn state_region(l: f32, t: f32, r: f32, b: f32) -> Region {
        Region::from_corners(l, t, r, b, 1.0).unwrap()
    }

    #[test]
    fn double_tap_same_coordinates_and_duplicate_down_or_up_are_safe() {
        let (mut state, _) = armed_state(20.0, 20.0, 240.0, 180.0);
        let p = (120.0, 100.0);
        // Same exact coordinates are allowed by the gesture recognizer.
        assert_eq!(state.begin_contact(p, p, ms(0)), ContactStart::Inside);
        // Duplicate down while already down must not overwrite the timestamp.
        assert_eq!(state.begin_contact(p, p, ms(100)), ContactStart::Inside);
        assert_eq!(
            state.end_contact(Some(p), Some(p), ms(140)),
            ContactEnd::TapPending
        );
        assert_eq!(
            state.end_contact(Some(p), Some(p), ms(145)),
            ContactEnd::None
        );
        assert_eq!(state.begin_contact(p, p, ms(240)), ContactStart::Inside);
        // Exactly max interval still pairs (elapsed between completions 140 -> 540 = 400ms).
        assert_eq!(
            state.end_contact(Some(p), Some(p), ms(540)),
            ContactEnd::Captured(CapturedRegion {
                region: state_region(20.0, 20.0, 240.0, 180.0),
                stroke_index: Some(0),
            })
        );
        // Third tap does not emit again.
        assert_eq!(state.begin_contact(p, p, ms(600)), ContactStart::NoMarquee);
        assert_eq!(
            state.end_contact(Some(p), Some(p), ms(630)),
            ContactEnd::None
        );
        // Boundaries of the double-tap interval are governed by gesture.rs.
        assert_eq!(DOUBLE_TAP_MAX_INTERVAL, ms(450));
    }

    #[test]
    fn batched_distinct_contacts_pair_but_real_timeout_still_rejects() {
        let (mut state, _) = armed_state(20.0, 20.0, 240.0, 180.0);
        let p = (100.0, 100.0);
        // A foreground pump can drain both physical contacts in one turn:
        // every handler call observes the same wall-clock instant.
        assert_eq!(state.begin_contact(p, p, ms(500)), ContactStart::Inside);
        assert_eq!(
            state.end_contact(Some(p), Some(p), ms(500)),
            ContactEnd::TapPending
        );
        assert_eq!(state.begin_contact(p, p, ms(500)), ContactStart::Inside);
        assert_eq!(
            state.end_contact(Some(p), Some(p), ms(500)),
            ContactEnd::Captured(CapturedRegion {
                region: state_region(20.0, 20.0, 240.0, 180.0),
                stroke_index: Some(0),
            })
        );

        // When timestamps advance with real time, the timeout still applies.
        let (mut state, _) = armed_state(20.0, 20.0, 240.0, 180.0);
        assert_eq!(state.begin_contact(p, p, ms(0)), ContactStart::Inside);
        assert_eq!(
            state.end_contact(Some(p), Some(p), ms(40)),
            ContactEnd::TapPending
        );
        assert_eq!(state.begin_contact(p, p, ms(600)), ContactStart::Inside);
        assert_eq!(
            state.end_contact(Some(p), Some(p), ms(640)),
            ContactEnd::TapPending
        );
        assert!(state.marquee().is_some());
    }

    #[test]
    fn synthetic_tablet_pressure_is_sampled_and_recognized() {
        let path = outline(40.0, 60.0, 260.0, 200.0, 14);
        let mut points = Vec::with_capacity(path.len());
        for (i, &(x, y)) in path.iter().enumerate() {
            let expected = match i % 5 {
                0 => 0.0_f32,
                1 => 0.2,
                2 => 0.5,
                3 => 1.0,
                _ => 0.73,
            };
            let sampled = crate::tablet::with_pressure(Some(expected), || {
                crate::editor::ink::pointer_pressure()
            });
            assert!((sampled - expected).abs() < 1e-6, "pressure {i}");
            points.push(InkPoint {
                x,
                y,
                pressure: sampled,
            });
        }
        // Ordinary mouse events (no native tablet pressure) fall back to full
        // pressure rather than reporting zero.
        assert_eq!(
            crate::tablet::with_pressure(None, crate::editor::ink::pointer_pressure),
            1.0
        );
        let mut state = RegionState::default();
        let region = state.recognize_pen_stroke(&points, 1.0, 0).unwrap();
        assert_eq!(
            (region.left, region.top, region.right, region.bottom),
            (40.0, 60.0, 260.0, 200.0)
        );
        // Pressure is preserved on the samples, including real zero force.
        assert_eq!(points[0].pressure, 0.0);
        assert_eq!(points[3].pressure, 1.0);
    }

    #[test]
    fn precise_drag_creates_region_without_ink_and_stays_pending_for_double_tap() {
        let mut state = RegionState::default();
        assert!(state.begin_precise_drag((20.0, 30.0), (20.0, 30.0)));
        assert_eq!(state.marquee(), None);
        assert!(state.update_precise_drag((240.0, 170.0), (240.0, 170.0)));
        let preview = state.precise_preview(1.0).unwrap();
        assert_eq!(
            (preview.left, preview.top, preview.right, preview.bottom),
            (20.0, 30.0, 240.0, 170.0)
        );
        let region = state
            .finish_precise_drag(Some((240.0, 170.0)), Some((240.0, 170.0)), 1.0)
            .unwrap();
        assert_eq!(region, preview);
        assert_eq!(state.marquee().unwrap().stroke_index, None);
        assert!(state.precise_drag().is_none());

        // Capture emits the region once, with no stroke index to remove.
        let p = (130.0, 100.0);
        assert_eq!(state.begin_contact(p, p, ms(0)), ContactStart::Inside);
        assert_eq!(
            state.end_contact(Some(p), Some(p), ms(50)),
            ContactEnd::TapPending
        );
        assert_eq!(state.begin_contact(p, p, ms(160)), ContactStart::Inside);
        assert_eq!(
            state.end_contact(Some(p), Some(p), ms(200)),
            ContactEnd::Captured(CapturedRegion {
                region,
                stroke_index: None
            })
        );
        assert!(state.marquee().is_none());

        // Tiny click / tiny drag does not arm a marquee; zoom scales minimum.
        assert!(state.begin_precise_drag((0.0, 0.0), (0.0, 0.0)));
        assert!(
            state
                .finish_precise_drag(Some((10.0, 10.0)), Some((10.0, 10.0)), 1.0)
                .is_none()
        );
        assert!(state.marquee().is_none());

        assert!(state.begin_precise_drag((0.0, 0.0), (0.0, 0.0)));
        assert!(
            state
                .finish_precise_drag(Some((14.0, 14.0)), Some((14.0, 14.0)), 1.0)
                .is_none()
        );
        assert!(state.begin_precise_drag((0.0, 0.0), (0.0, 0.0)));
        assert!(
            state
                .finish_precise_drag(Some((14.0, 14.0)), Some((14.0, 14.0)), 2.0)
                .is_some()
        );

        // Starting a new precise drag cancels an existing marquee/pending tap.
        let p = (10.0, 10.0);
        assert_eq!(state.begin_contact(p, p, ms(0)), ContactStart::Inside);
        assert!(state.begin_precise_drag((5.0, 5.0), (5.0, 5.0)));
        assert!(state.marquee().is_none());
        assert!(!state.is_tracking_tap());
    }

    fn with_native<T>(ms_value: u64, f: impl FnOnce() -> T) -> T {
        crate::tablet::with_event_time(Some(Duration::from_millis(ms_value)), f)
    }

    #[test]
    fn native_wire_timestamps_pair_when_batched_and_reject_slow_duplicate_or_held_taps() {
        let p = (100.0, 100.0);

        // All four contacts are dispatched in one foreground turn (same local
        // `at`), but the native frame timestamps preserve the real wire
        // spacing: down 1000/up 1117, down 1415/up 1533 (392 ms release gap).
        let (mut state, _) = armed_state(20.0, 20.0, 240.0, 180.0);
        assert_eq!(
            with_native(1000, || state.begin_contact(p, p, ms(500))),
            ContactStart::Inside
        );
        assert_eq!(
            with_native(1117, || state.end_contact(Some(p), Some(p), ms(500))),
            ContactEnd::TapPending
        );
        assert_eq!(
            with_native(1415, || state.begin_contact(p, p, ms(500))),
            ContactStart::Inside
        );
        assert_eq!(
            with_native(1533, || state.end_contact(Some(p), Some(p), ms(500))),
            ContactEnd::Captured(CapturedRegion {
                region: state_region(20.0, 20.0, 240.0, 180.0),
                stroke_index: Some(0),
            })
        );
        assert!(state.marquee().is_none());

        // Slow release pair (>450 ms apart on the wire) must not send, even
        // when both contacts happen to be dispatched together.
        let (mut state, _) = armed_state(20.0, 20.0, 240.0, 180.0);
        assert_eq!(
            with_native(1000, || state.begin_contact(p, p, ms(500))),
            ContactStart::Inside
        );
        assert_eq!(
            with_native(1117, || state.end_contact(Some(p), Some(p), ms(500))),
            ContactEnd::TapPending
        );
        assert_eq!(
            with_native(1515, || state.begin_contact(p, p, ms(500))),
            ContactStart::Inside
        );
        assert_eq!(
            with_native(1617, || state.end_contact(Some(p), Some(p), ms(500))),
            ContactEnd::TapPending
        );
        assert!(state.marquee().is_some());

        // Duplicate frame timestamp for the second completion is protected as
        // a stutter duplicate, not paced into a synthetic 30 ms pair.
        let (mut state, _) = armed_state(20.0, 20.0, 240.0, 180.0);
        assert_eq!(
            with_native(1000, || state.begin_contact(p, p, ms(500))),
            ContactStart::Inside
        );
        assert_eq!(
            with_native(1100, || state.end_contact(Some(p), Some(p), ms(500))),
            ContactEnd::TapPending
        );
        assert_eq!(
            with_native(1100, || state.begin_contact(p, p, ms(500))),
            ContactStart::Inside
        );
        assert_eq!(
            with_native(1100, || state.end_contact(Some(p), Some(p), ms(500))),
            ContactEnd::TapPending
        );
        assert!(state.marquee().is_some());

        // A tap held >300 ms on the wire is invalid even if dispatch makes it
        // look instantaneous; no capture happens and a later quick pair works.
        let (mut state, _) = armed_state(20.0, 20.0, 240.0, 180.0);
        assert_eq!(
            with_native(2000, || state.begin_contact(p, p, ms(500))),
            ContactStart::Inside
        );
        assert_eq!(
            with_native(2400, || state.end_contact(Some(p), Some(p), ms(500))),
            ContactEnd::Invalid
        );
        assert!(state.marquee().is_some());
        assert_eq!(
            with_native(2500, || state.begin_contact(p, p, ms(500))),
            ContactStart::Inside
        );
        assert_eq!(
            with_native(2550, || state.end_contact(Some(p), Some(p), ms(500))),
            ContactEnd::TapPending
        );
        assert_eq!(
            with_native(2700, || state.begin_contact(p, p, ms(500))),
            ContactStart::Inside
        );
        assert_eq!(
            with_native(2750, || state.end_contact(Some(p), Some(p), ms(500))),
            ContactEnd::Captured(CapturedRegion {
                region: state_region(20.0, 20.0, 240.0, 180.0),
                stroke_index: Some(0),
            })
        );
        assert!(state.marquee().is_none());

        // Never mix the native and local clocks within one contact.
        let (mut state, _) = armed_state(20.0, 20.0, 240.0, 180.0);
        assert_eq!(state.begin_contact(p, p, ms(600)), ContactStart::Inside);
        assert_eq!(
            with_native(2100, || state.end_contact(Some(p), Some(p), ms(650))),
            ContactEnd::Invalid
        );
        assert!(state.marquee().is_some());
    }

    #[test]
    fn interruption_between_or_during_taps_invalidates_pending_pair() {
        let p = (100.0, 100.0);
        // Pending first tap, then a native pointer interruption (proximity
        // loss / device change / surface switch): the next tap must start a
        // fresh pair instead of capturing, while the marquee stays armed.
        let (mut state, _) = armed_state(20.0, 20.0, 240.0, 180.0);
        assert_eq!(
            with_native(1000, || state.begin_contact(p, p, ms(500))),
            ContactStart::Inside
        );
        assert_eq!(
            with_native(1050, || state.end_contact(Some(p), Some(p), ms(500))),
            ContactEnd::TapPending
        );
        crate::tablet::note_input_interruption();
        assert_eq!(
            with_native(1120, || state.begin_contact(p, p, ms(500))),
            ContactStart::Inside
        );
        assert_eq!(
            with_native(1170, || state.end_contact(Some(p), Some(p), ms(500))),
            ContactEnd::TapPending,
            "tap after an interruption is a fresh first tap, never a capture"
        );
        assert!(state.marquee().is_some());
        assert_eq!(
            with_native(1250, || state.begin_contact(p, p, ms(500))),
            ContactStart::Inside
        );
        assert_eq!(
            with_native(1300, || state.end_contact(Some(p), Some(p), ms(500))),
            ContactEnd::Captured(CapturedRegion {
                region: state_region(20.0, 20.0, 240.0, 180.0),
                stroke_index: Some(0),
            })
        );
        assert!(state.marquee().is_none());

        // Interruption in the middle of a contact rejects that contact and
        // clears the pending first tap, preserving the marquee.
        let (mut state, _) = armed_state(20.0, 20.0, 240.0, 180.0);
        assert_eq!(
            with_native(1000, || state.begin_contact(p, p, ms(500))),
            ContactStart::Inside
        );
        assert_eq!(
            with_native(1050, || state.end_contact(Some(p), Some(p), ms(500))),
            ContactEnd::TapPending
        );
        assert_eq!(
            with_native(1130, || state.begin_contact(p, p, ms(500))),
            ContactStart::Inside
        );
        crate::tablet::note_input_interruption();
        assert_eq!(
            with_native(1180, || state.end_contact(Some(p), Some(p), ms(500))),
            ContactEnd::Invalid
        );
        assert!(state.marquee().is_some());
        // A later genuine pair still captures once.
        assert_eq!(
            with_native(1300, || state.begin_contact(p, p, ms(500))),
            ContactStart::Inside
        );
        assert_eq!(
            with_native(1350, || state.end_contact(Some(p), Some(p), ms(500))),
            ContactEnd::TapPending
        );
        assert_eq!(
            with_native(1430, || state.begin_contact(p, p, ms(500))),
            ContactStart::Inside
        );
        assert_eq!(
            with_native(1480, || state.end_contact(Some(p), Some(p), ms(500))),
            ContactEnd::Captured(CapturedRegion {
                region: state_region(20.0, 20.0, 240.0, 180.0),
                stroke_index: Some(0),
            })
        );
        assert!(state.marquee().is_none());
    }

    #[test]
    fn sheet_interruption_discards_pending_pair_but_keeps_marquee_and_requires_two_fresh_taps() {
        let p = (100.0, 100.0);
        // Native Wayland timestamps: first tap completes inside the double-tap
        // window, then a compact overlay interruption resets consent without
        // dismissing the armed marquee or touching its ink stroke.
        let (mut state, _) = armed_state(20.0, 20.0, 240.0, 180.0);
        assert_eq!(
            with_native(1000, || state.begin_contact(p, p, ms(500))),
            ContactStart::Inside
        );
        assert_eq!(
            with_native(1050, || state.end_contact(Some(p), Some(p), ms(500))),
            ContactEnd::TapPending
        );
        assert!(state.cancel_pending_tap());
        assert!(state.marquee().is_some());
        assert_eq!(state.marquee().unwrap().stroke_index, Some(0));
        assert!(!state.is_tracking_tap());
        assert!(!state.cancel_pending_tap(), "already cleared");

        // One fresh tap inside the still-armed marquee must not pair with the
        // pre-interruption tap, even when it lands within the old window.
        assert_eq!(
            with_native(1150, || state.begin_contact(p, p, ms(500))),
            ContactStart::Inside
        );
        assert_eq!(
            with_native(1200, || state.end_contact(Some(p), Some(p), ms(500))),
            ContactEnd::TapPending
        );
        assert!(state.marquee().is_some());

        // A second fresh deliberate tap completes exactly one capture.
        assert_eq!(
            with_native(1300, || state.begin_contact(p, p, ms(500))),
            ContactStart::Inside
        );
        assert_eq!(
            with_native(1350, || state.end_contact(Some(p), Some(p), ms(500))),
            ContactEnd::Captured(CapturedRegion {
                region: state_region(20.0, 20.0, 240.0, 180.0),
                stroke_index: Some(0),
            })
        );
        assert!(state.marquee().is_none());

        // An in-progress press is also discarded, while the marquee survives
        // for a fresh pair.
        let (mut state, _) = armed_state(20.0, 20.0, 240.0, 180.0);
        assert_eq!(
            with_native(2000, || state.begin_contact(p, p, ms(500))),
            ContactStart::Inside
        );
        assert!(state.is_tracking_tap());
        assert!(state.cancel_pending_tap());
        assert!(state.marquee().is_some());
        assert_eq!(
            with_native(2050, || state.end_contact(Some(p), Some(p), ms(500))),
            ContactEnd::None
        );
        assert!(state.marquee().is_some());
        assert_eq!(
            with_native(2100, || state.begin_contact(p, p, ms(500))),
            ContactStart::Inside
        );
        assert_eq!(
            with_native(2150, || state.end_contact(Some(p), Some(p), ms(500))),
            ContactEnd::TapPending
        );
        assert_eq!(
            with_native(2200, || state.begin_contact(p, p, ms(500))),
            ContactStart::Inside
        );
        assert_eq!(
            with_native(2250, || state.end_contact(Some(p), Some(p), ms(500))),
            ContactEnd::Captured(CapturedRegion {
                region: state_region(20.0, 20.0, 240.0, 180.0),
                stroke_index: Some(0),
            })
        );
    }

    #[test]
    fn forced_untimed_up_cannot_complete_a_native_tap() {
        let p = (100.0, 100.0);
        let (mut state, _) = armed_state(20.0, 20.0, 240.0, 180.0);
        assert_eq!(
            with_native(1000, || state.begin_contact(p, p, ms(500))),
            ContactStart::Inside
        );
        assert_eq!(
            with_native(1050, || state.end_contact(Some(p), Some(p), ms(500))),
            ContactEnd::TapPending
        );
        // Second tap down at wire 1150, then a synthetic/untimed Up with no
        // interruption epoch bump yet: mixed clocks alone must reject it.
        assert_eq!(
            with_native(1150, || state.begin_contact(p, p, ms(500))),
            ContactStart::Inside
        );
        assert_eq!(
            crate::tablet::with_event_time(None, || {
                state.end_contact(Some(p), Some(p), ms(500))
            }),
            ContactEnd::Invalid
        );
        assert!(state.marquee().is_some());
        assert!(!state.is_tracking_tap());
    }

    fn feed_engine_events(
        engine: &mut crate::tablet::engine::Engine,
        state: &mut RegionState,
        captures: &mut Vec<CapturedRegion>,
    ) {
        feed_events(engine.drain(), state, captures);
    }

    fn feed_events(
        events: Vec<crate::tablet::engine::PointerEvent>,
        state: &mut RegionState,
        captures: &mut Vec<CapturedRegion>,
    ) {
        use crate::tablet::engine::PointerEvent;
        for event in events {
            if event.is_synthetic() || matches!(event, PointerEvent::Exit { .. }) {
                crate::tablet::note_input_interruption();
            }
            let time = if event.is_synthetic() {
                None
            } else {
                event.time_ms().map(Duration::from_millis)
            };
            match event {
                PointerEvent::Down { x, y, .. } => {
                    let p = (x as f32, y as f32);
                    let start =
                        crate::tablet::with_event_time(time, || state.begin_contact(p, p, ms(0)));
                    assert_eq!(start, ContactStart::Inside);
                }
                PointerEvent::Up { x, y, .. } => {
                    let p = (x as f32, y as f32);
                    if let ContactEnd::Captured(captured) =
                        crate::tablet::with_event_time(time, || {
                            state.end_contact(Some(p), Some(p), ms(0))
                        })
                    {
                        captures.push(captured);
                    }
                }
                _ => {}
            }
        }
    }

    #[test]
    fn unframed_down_up_discarded_on_forced_loss_never_captures_or_clicks() {
        use crate::tablet::engine::{
            BTN_STYLUS, CAPABILITY_PRESSURE, Engine, PointerEvent, TOOL_TYPE_PEN,
        };
        let p = (100.0, 100.0);
        let arm = || armed_state(20.0, 20.0, 240.0, 180.0).0;
        let setup = || {
            let mut engine = Engine::new(42);
            engine.tool_added(1);
            engine.tool_type(1, TOOL_TYPE_PEN);
            engine.tool_capability(1, CAPABILITY_PRESSURE);
            engine.tool_proximity_in(1, 7, 42);
            engine
        };
        let first_tap = |engine: &mut Engine, state: &mut RegionState, captures: &mut Vec<_>| {
            engine.tool_motion(1, p.0, p.1);
            engine.tool_pressure(1, 40000);
            engine.tool_tip_down(1);
            engine.tool_frame_at(1, 1000);
            feed_engine_events(engine, state, captures);
            engine.tool_tip_up(1);
            engine.tool_frame_at(1, 1050);
            feed_engine_events(engine, state, captures);
            assert!(captures.is_empty());
            assert!(state.marquee().is_some());
        };
        let queue_unframed_tap = |engine: &mut Engine| {
            engine.tool_tip_down(1);
            engine.tool_tip_up(1);
            assert!(engine.drain().is_empty());
        };
        let assert_no_real_edges = |events: &[PointerEvent]| {
            assert!(
                events.iter().all(|ev| ev.is_synthetic()),
                "forced loss emitted a non-synthetic event: {events:?}"
            );
            assert!(
                events.iter().all(|ev| ev.time_ms().is_none()),
                "forced loss must never deliver a timed edge: {events:?}"
            );
            assert!(
                !events
                    .iter()
                    .any(|ev| matches!(ev, PointerEvent::Down { .. } | PointerEvent::Up { .. })),
                "discarded unframed down/up must not become a click/tap: {events:?}"
            );
        };

        // Removal: pending first tap, then an unframed down+up pair.
        let mut engine = setup();
        let mut state = arm();
        let mut captures = Vec::new();
        first_tap(&mut engine, &mut state, &mut captures);
        queue_unframed_tap(&mut engine);
        engine.tool_removed(1);
        let events = engine.drain();
        assert_no_real_edges(&events);
        feed_events(events, &mut state, &mut captures);
        assert!(captures.is_empty(), "removal must not capture");
        assert!(state.marquee().is_some());
        assert!(!state.is_tracking_tap());

        // Disconnect / shutdown force release.
        let mut engine = setup();
        let mut state = arm();
        let mut captures = Vec::new();
        first_tap(&mut engine, &mut state, &mut captures);
        queue_unframed_tap(&mut engine);
        let events = engine.force_release_all();
        assert_no_real_edges(&events);
        feed_events(events, &mut state, &mut captures);
        assert!(captures.is_empty(), "disconnect must not capture");
        assert!(state.marquee().is_some());
        assert!(!state.is_tracking_tap());

        // Surface transition followed by a frame on the other surface.
        let mut engine = setup();
        let mut state = arm();
        let mut captures = Vec::new();
        first_tap(&mut engine, &mut state, &mut captures);
        queue_unframed_tap(&mut engine);
        engine.tool_proximity_in(1, 7, 99);
        let events = engine.drain();
        assert_no_real_edges(&events);
        feed_events(events, &mut state, &mut captures);
        engine.tool_frame_at(1, 1200);
        assert!(engine.drain().is_empty());
        assert!(captures.is_empty(), "surface transition must not capture");
        assert!(state.marquee().is_some());
        assert!(!state.is_tracking_tap());

        // Fresh real framed taps after the forced loss still pair once.
        engine.tool_proximity_in(1, 7, 42);
        engine.tool_motion(1, p.0, p.1);
        engine.tool_pressure(1, 40000);
        engine.tool_tip_down(1);
        engine.tool_frame_at(1, 1300);
        feed_engine_events(&mut engine, &mut state, &mut captures);
        assert!(state.is_tracking_tap());
        engine.tool_tip_up(1);
        engine.tool_frame_at(1, 1350);
        feed_engine_events(&mut engine, &mut state, &mut captures);
        assert!(captures.is_empty());
        engine.tool_tip_down(1);
        engine.tool_frame_at(1, 1400);
        feed_engine_events(&mut engine, &mut state, &mut captures);
        engine.tool_tip_up(1);
        engine.tool_frame_at(1, 1450);
        feed_engine_events(&mut engine, &mut state, &mut captures);
        assert_eq!(captures.len(), 1);
        assert!(state.marquee().is_none());

        // Forced loss with a previously delivered side button ("key") held:
        // its synthetic release is still delivered, but the queued unframed
        // tip pair is discarded and no capture occurs.
        for disconnect in [false, true] {
            let mut engine = setup();
            let mut state = arm();
            let mut captures = Vec::new();
            first_tap(&mut engine, &mut state, &mut captures);
            engine.tool_button(1, BTN_STYLUS, true);
            engine.tool_frame_at(1, 1100);
            feed_engine_events(&mut engine, &mut state, &mut captures);
            queue_unframed_tap(&mut engine);
            let events = if disconnect {
                engine.force_release_all()
            } else {
                engine.tool_removed(1);
                engine.drain()
            };
            assert!(events.iter().all(|ev| ev.is_synthetic()));
            assert!(
                !events
                    .iter()
                    .any(|ev| matches!(ev, PointerEvent::Down { .. })),
                "no click/down on forced loss: {events:?}"
            );
            assert!(events.iter().any(|ev| matches!(
                ev,
                PointerEvent::Up {
                    button: crate::tablet::engine::Button::Right,
                    synthetic: true,
                    time_ms: None,
                    ..
                }
            )));
            feed_events(events, &mut state, &mut captures);
            assert!(captures.is_empty());
            assert!(state.marquee().is_some());
            assert!(!state.is_tracking_tap());
        }
    }

    #[test]
    fn cross_layer_device_removal_proximity_loss_surface_switch_and_connection_loss_never_capture()
    {
        use crate::tablet::engine::{CAPABILITY_PRESSURE, Engine, TOOL_TYPE_PEN};
        let p = (100.0, 100.0);
        let arm = || armed_state(20.0, 20.0, 240.0, 180.0).0;
        let setup = || {
            let mut engine = Engine::new(42);
            engine.tool_added(1);
            engine.tool_type(1, TOOL_TYPE_PEN);
            engine.tool_capability(1, CAPABILITY_PRESSURE);
            engine.tool_proximity_in(1, 7, 42);
            engine
        };
        let first_tap = |engine: &mut Engine, state: &mut RegionState, captures: &mut Vec<_>| {
            engine.tool_motion(1, p.0, p.1);
            engine.tool_pressure(1, 40000);
            engine.tool_tip_down(1);
            engine.tool_frame_at(1, 1000);
            feed_engine_events(engine, state, captures);
            engine.tool_tip_up(1);
            engine.tool_frame_at(1, 1050);
            feed_engine_events(engine, state, captures);
            assert!(captures.is_empty());
            assert!(state.marquee().is_some());
        };
        let second_down = |engine: &mut Engine, state: &mut RegionState, captures: &mut Vec<_>| {
            engine.tool_tip_down(1);
            engine.tool_frame_at(1, 1150);
            feed_engine_events(engine, state, captures);
            assert!(state.is_tracking_tap());
            assert!(captures.is_empty());
        };

        // 1) Device/tool removed while second tap is still down: synthetic Up
        // carries no stale 1150 timestamp and the interruption invalidates it.
        let mut engine = setup();
        let mut state = arm();
        let mut captures = Vec::new();
        first_tap(&mut engine, &mut state, &mut captures);
        second_down(&mut engine, &mut state, &mut captures);
        engine.tool_removed(1);
        feed_engine_events(&mut engine, &mut state, &mut captures);
        assert!(captures.is_empty(), "removed tool must not emit capture");
        assert!(state.marquee().is_some());
        assert!(!state.is_tracking_tap());

        // 2) Proximity loss with a held tip.
        let mut engine = setup();
        let mut state = arm();
        let mut captures = Vec::new();
        first_tap(&mut engine, &mut state, &mut captures);
        second_down(&mut engine, &mut state, &mut captures);
        engine.tool_proximity_out(1);
        engine.tool_frame_at(1, 1200);
        feed_engine_events(&mut engine, &mut state, &mut captures);
        assert!(captures.is_empty(), "proximity loss must not emit capture");
        assert!(state.marquee().is_some());
        assert!(!state.is_tracking_tap());

        // 3) Surface switch (implicit leave on another surface).
        let mut engine = setup();
        let mut state = arm();
        let mut captures = Vec::new();
        first_tap(&mut engine, &mut state, &mut captures);
        second_down(&mut engine, &mut state, &mut captures);
        engine.tool_proximity_in(1, 7, 99);
        engine.tool_frame_at(1, 1200);
        feed_engine_events(&mut engine, &mut state, &mut captures);
        assert!(captures.is_empty(), "surface switch must not emit capture");
        assert!(state.marquee().is_some());
        assert!(!state.is_tracking_tap());

        // 4) Connection loss / shutdown force release.
        let mut engine = setup();
        let mut state = arm();
        let mut captures = Vec::new();
        first_tap(&mut engine, &mut state, &mut captures);
        second_down(&mut engine, &mut state, &mut captures);
        let events = engine.force_release_all();
        feed_events(events, &mut state, &mut captures);
        assert!(captures.is_empty(), "connection loss must not emit capture");
        assert!(state.marquee().is_some());
        assert!(!state.is_tracking_tap());

        // 5) Interruption after a completed first tap invalidates the pending
        // pair even without an in-progress second contact.
        let mut engine = setup();
        let mut state = arm();
        let mut captures = Vec::new();
        first_tap(&mut engine, &mut state, &mut captures);
        engine.tool_proximity_out(1);
        engine.tool_frame_at(1, 1100);
        feed_engine_events(&mut engine, &mut state, &mut captures);
        assert!(captures.is_empty());
        engine.tool_proximity_in(1, 7, 42);
        engine.tool_motion(1, p.0, p.1);
        engine.tool_tip_down(1);
        engine.tool_frame_at(1, 1150);
        feed_engine_events(&mut engine, &mut state, &mut captures);
        engine.tool_tip_up(1);
        engine.tool_frame_at(1, 1200);
        feed_engine_events(&mut engine, &mut state, &mut captures);
        assert!(
            captures.is_empty(),
            "tap after proximity loss is fresh first tap, not a pair"
        );
        assert!(state.marquee().is_some());
        engine.tool_tip_down(1);
        engine.tool_frame_at(1, 1260);
        feed_engine_events(&mut engine, &mut state, &mut captures);
        engine.tool_tip_up(1);
        engine.tool_frame_at(1, 1300);
        feed_engine_events(&mut engine, &mut state, &mut captures);
        assert_eq!(captures.len(), 1);
        assert!(state.marquee().is_none());
    }

    #[test]
    fn cross_layer_same_frame_second_up_out_switch_and_held_button_never_capture() {
        use crate::tablet::engine::{
            BTN_STYLUS, Button, CAPABILITY_PRESSURE, Engine, PointerEvent, TOOL_TYPE_PEN,
        };
        let p = (100.0, 100.0);
        let arm = || armed_state(20.0, 20.0, 240.0, 180.0).0;
        let setup = || {
            let mut engine = Engine::new(42);
            engine.tool_added(1);
            engine.tool_type(1, TOOL_TYPE_PEN);
            engine.tool_capability(1, CAPABILITY_PRESSURE);
            engine.tool_proximity_in(1, 7, 42);
            engine
        };
        let first_tap = |engine: &mut Engine, state: &mut RegionState, captures: &mut Vec<_>| {
            engine.tool_motion(1, p.0, p.1);
            engine.tool_pressure(1, 40000);
            engine.tool_tip_down(1);
            engine.tool_frame_at(1, 1000);
            feed_engine_events(engine, state, captures);
            engine.tool_tip_up(1);
            engine.tool_frame_at(1, 1050);
            feed_engine_events(engine, state, captures);
            assert!(captures.is_empty());
            assert!(state.marquee().is_some());
        };

        // 1) same-frame up+out for proximity loss, 2) old tool switch, and
        // 3) a delivered side button held across the same-frame up+out.
        for case in ["out", "switch", "held-button"] {
            let mut engine = setup();
            let mut state = arm();
            let mut captures = Vec::new();
            first_tap(&mut engine, &mut state, &mut captures);

            // Second tap down is a real framed contact, so the editor is
            // tracking it as the potential second tap.
            engine.tool_tip_down(1);
            engine.tool_frame_at(1, 1150);
            feed_engine_events(&mut engine, &mut state, &mut captures);
            assert!(state.is_tracking_tap());
            assert!(captures.is_empty());

            if case == "held-button" {
                engine.tool_button(1, BTN_STYLUS, true);
                engine.tool_frame_at(1, 1180);
                feed_engine_events(&mut engine, &mut state, &mut captures);
                assert!(captures.is_empty());
            }
            if case == "switch" {
                engine.tool_added(2);
                engine.tool_type(2, TOOL_TYPE_PEN);
                engine.tool_capability(2, CAPABILITY_PRESSURE);
            }

            // wlroots emits up + proximity_out + frame together.
            engine.tool_tip_up(1);
            engine.tool_proximity_out(1);
            engine.tool_frame_at(1, 1200);
            let events = engine.drain();
            assert!(!events.is_empty());
            assert!(
                events.iter().all(PointerEvent::is_synthetic),
                "{case}: same-frame out cleanup must be synthetic: {events:?}"
            );
            assert!(
                events.iter().all(|ev| ev.time_ms().is_none()),
                "{case}: same-frame out cleanup must be untimed: {events:?}"
            );
            assert!(
                !events
                    .iter()
                    .any(|ev| matches!(ev, PointerEvent::Down { .. })),
                "{case}: discarded second tap must not emit a click: {events:?}"
            );
            assert!(events.iter().any(|ev| matches!(
                ev,
                PointerEvent::Up {
                    button: Button::Left,
                    synthetic: true,
                    time_ms: None,
                    ..
                }
            )));
            if case == "held-button" {
                assert!(events.iter().any(|ev| matches!(
                    ev,
                    PointerEvent::Up {
                        button: Button::Right,
                        synthetic: true,
                        time_ms: None,
                        ..
                    }
                )));
            }
            feed_events(events, &mut state, &mut captures);
            assert!(captures.is_empty(), "{case}: must not capture");
            assert!(state.marquee().is_some(), "{case}: marquee must survive");
            assert!(!state.is_tracking_tap());

            // A fresh pair after the interruption is a fresh first tap, then
            // captures exactly once (using the newly switched tool if any).
            let tool = if case == "switch" {
                engine.tool_proximity_in(2, 7, 42);
                2
            } else {
                engine.tool_proximity_in(1, 7, 42);
                1
            };
            engine.tool_motion(tool, p.0, p.1);
            engine.tool_pressure(tool, 40000);
            engine.tool_tip_down(tool);
            engine.tool_frame_at(tool, 1300);
            feed_engine_events(&mut engine, &mut state, &mut captures);
            assert!(state.is_tracking_tap());
            engine.tool_tip_up(tool);
            engine.tool_frame_at(tool, 1350);
            feed_engine_events(&mut engine, &mut state, &mut captures);
            assert!(
                captures.is_empty(),
                "{case}: first fresh tap must not capture"
            );
            assert!(state.marquee().is_some());
            engine.tool_tip_down(tool);
            engine.tool_frame_at(tool, 1400);
            feed_engine_events(&mut engine, &mut state, &mut captures);
            engine.tool_tip_up(tool);
            engine.tool_frame_at(tool, 1450);
            feed_engine_events(&mut engine, &mut state, &mut captures);
            assert_eq!(captures.len(), 1, "{case}: fresh pair must capture once");
            assert!(state.marquee().is_none());
        }
    }
}
