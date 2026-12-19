//! Synthetic scroll on macOS: the one-tick scroll actions, the fractional wheel, and the continuous smooth-scroll phases.

use crate::inject::{QuantizedScroll, ScrollQuantizer, SmoothScrollPhase};
use core_graphics::event::{CGEvent, CGEventTapLocation, EventField, ScrollEventUnit};
use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
use objc2::AnyThread;
use objc2::rc::autoreleasepool;
use objc2_app_kit::{NSEvent, NSEventModifierFlags};
use objc2_foundation::{NSUserDefaults, ns_string};
use openlogi_core::scroll::ScrollDelta;
use std::sync::{LazyLock, Mutex};

use super::tag_synthetic;

static PIXEL_SCROLL_QUANTIZER: LazyLock<Mutex<ScrollQuantizer>> =
    LazyLock::new(|| Mutex::new(ScrollQuantizer::default()));
static SMOOTH_SCROLL_QUANTIZER: LazyLock<Mutex<ScrollQuantizer>> =
    LazyLock::new(|| Mutex::new(ScrollQuantizer::default()));
static WHEEL_TICK_QUANTIZER: LazyLock<Mutex<ScrollQuantizer>> =
    LazyLock::new(|| Mutex::new(ScrollQuantizer::default()));
static GESTURE_OUTPUT: LazyLock<Mutex<GestureOutput>> =
    LazyLock::new(|| Mutex::new(GestureOutput::default()));

const POINTS_PER_LINE: i32 = 10;

// `core-graphics` 0.25 does not expose these `CGEventTypes.h` fields.
const SCROLL_PHASE: u32 = 99; // kCGScrollWheelEventScrollPhase
const MOMENTUM_PHASE: u32 = 123; // kCGScrollWheelEventMomentumPhase

// The private window-server type field, and the type it gives a wheel event
// that zooms the screen (WebKit's `CoreGraphicsTestSPI.h`). `core-graphics`
// models `CGEventType` as a closed enum without it, so the type is written
// through the field, and a stamped event is never read back with `get_type`.
const EVENT_TYPE: u32 = 55; // kCGSEventTypeField
const ZOOM_EVENT_TYPE: i64 = 28; // kCGSEventZoom

/// The zero-distance scroll phase a trackpad sends when fingers land, before
/// Began (`kIOHIDEventPhaseMayBegin`).
const SCROLL_PHASE_MAY_BEGIN: i64 = 128;
/// `kCGMomentumScrollPhaseEnd`: tells apps that coast on their own (Xcode,
/// some WebKit views) that no momentum follows a finished gesture.
const MOMENTUM_PHASE_END: i64 = 3;

// The companion gesture event a trackpad emits with every phased scroll
// frame: `NSEventTypeGesture` carrying `kIOHIDEventTypeScroll`. Row swipes
// (Reminders, Mail) recognise the swipe from this event, not from the scroll
// event's phase alone: measured 2026-09-07 with a field-by-field replay of a
// Magic Trackpad swipe, phased scroll frames on their own only nudge the row,
// and with these companions it slides open. The ids are raw, undocumented
// `CGEventField` values, stable since 10.x (the set Mac Mouse Fix drives).
const GESTURE_EVENT_TYPE: i64 = 29; // NSEventTypeGesture
const GESTURE_HID_TYPE: u32 = 110;
const GESTURE_HID_TYPE_SCROLL: i64 = 6; // kIOHIDEventTypeScroll
const GESTURE_DELTA_X: u32 = 116;
const GESTURE_DELTA_Y: u32 = 119;
const GESTURE_PHASE: u32 = 132;

/// What a posted wheel event is to the window server.
///
/// A hardware wheel zooms the screen while the keys held match Accessibility
/// Zoom's scroll gesture; a scroll event posted at the HID tap does not, so
/// the gesture stopped working whenever the wheel was diverted (#2383). The
/// injector therefore posts a zoom itself, as Logi Options+ does for its own
/// wheel output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WheelEventKind {
    Scroll,
    Zoom,
}

impl WheelEventKind {
    /// The kind the keys held right now make of a wheel event.
    fn current() -> Self {
        // Posting runs on worker and hook threads with no pool of their own.
        autoreleasepool(|_| {
            let held = NSEvent::modifierFlags_class();
            // Plain scrolling never reads the preferences.
            if !held.intersects(ZoomGesture::KEYS) {
                return Self::Scroll;
            }
            match ZoomGesture::read() {
                Some(gesture) if gesture.engaged_by(held) => Self::Zoom,
                _ => Self::Scroll,
            }
        })
    }

    /// Write the kind into `event` once its scroll fields are set: a zoom
    /// carries the same deltas a scroll does.
    fn stamp(self, event: &CGEvent) {
        if self == Self::Zoom {
            event.set_integer_value_field(EVENT_TYPE, ZOOM_EVENT_TYPE);
        }
    }
}

/// Whether the keys held right now make a wheel turn zoom the screen: the
/// gesture Accessibility Zoom is configured with is engaged.
///
/// Software scroll inversion leaves those turns alone. Options+ reverses wheel
/// scrolling and still zooms the direction Accessibility Zoom expects, because
/// the zoom is read from the same signal the reversal would flip.
#[must_use]
pub fn zoom_gesture_engaged() -> bool {
    WheelEventKind::current() == WheelEventKind::Zoom
}

/// Accessibility Zoom's "Use scroll gesture with modifier keys to zoom": the
/// modifiers that make a wheel zoom the screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ZoomGesture {
    modifiers: NSEventModifierFlags,
}

impl ZoomGesture {
    /// The keys Zoom compares; Caps Lock and the device-dependent bits take
    /// no part.
    const KEYS: NSEventModifierFlags = NSEventModifierFlags::Shift
        .union(NSEventModifierFlags::Control)
        .union(NSEventModifierFlags::Option)
        .union(NSEventModifierFlags::Command)
        .union(NSEventModifierFlags::Function);

    /// The gesture as `com.apple.universalaccess` saves it, `None` while it
    /// is off. Read on each use, so a change in System Settings applies
    /// without restarting the agent.
    fn read() -> Option<Self> {
        let defaults = NSUserDefaults::initWithSuiteName(
            NSUserDefaults::alloc(),
            Some(ns_string!("com.apple.universalaccess")),
        )?;
        if !defaults.boolForKey(ns_string!("closeViewScrollWheelToggle")) {
            return None;
        }
        let key = ns_string!("closeViewScrollWheelModifiersInt");
        // Zoom uses Control until another modifier is picked in Settings.
        let saved = if defaults.objectForKey(key).is_some() {
            NSEventModifierFlags::from_bits_truncate(
                usize::try_from(defaults.integerForKey(key)).ok()?,
            )
        } else {
            NSEventModifierFlags::Control
        };
        Self::with_modifiers(saved)
    }

    /// The gesture for a saved modifier set, `None` when it names no key
    /// Zoom compares.
    fn with_modifiers(saved: NSEventModifierFlags) -> Option<Self> {
        let modifiers = saved.intersection(Self::KEYS);
        (!modifiers.is_empty()).then_some(Self { modifiers })
    }

    /// Whether `held` zooms: exactly the gesture's modifiers, as with a
    /// hardware wheel — another modifier on top scrolls instead.
    fn engaged_by(self, held: NSEventModifierFlags) -> bool {
        held.intersection(Self::KEYS) == self.modifiers
    }
}

/// Post one wheel event at the HID tap.
///
/// A phaseless event stands in for a wheel's and zooms as one would; a
/// phased event is a gesture whose phases an app must see, and stays a
/// scroll.
fn post_wheel_event(event: &CGEvent, phase: Option<SmoothScrollPhase>) {
    if phase.is_none() {
        WheelEventKind::current().stamp(event);
    }
    event.post(CGEventTapLocation::HID);
}

/// Post a synthetic scroll event for one tick in direction `(dx, dy)`. Unit
/// direction (-1/0/1) scaled by the fixed "one tick" pixel magnitude the
/// four `Scroll*`/`HorizontalScroll*` actions have always used.
pub(super) fn dispatch_scroll(dx: i8, dy: i8) {
    let Ok(src) = CGEventSource::new(CGEventSourceStateID::HIDSystemState) else {
        tracing::warn!("CGEventSource::new failed for scroll");
        return;
    };
    let v = i32::from(dy) * 3;
    let h = i32::from(dx) * 3;
    let Ok(ev) = CGEvent::new_scroll_event(src, ScrollEventUnit::PIXEL, 2, v, h, 0) else {
        tracing::warn!("CGEvent::new_scroll_event failed");
        return;
    };
    tag_synthetic(&ev);
    post_wheel_event(&ev, None);
}

pub(in crate::inject) fn post_scroll(delta: ScrollDelta) {
    if let ScrollDelta::WheelTicks { x, y } = delta {
        if let Some(event) = wheel_scroll_event(x, y, wheel_ticks(x, y), None) {
            post_wheel_event(&event, None);
        }
        return;
    }

    let Ok(mut quantizer) = PIXEL_SCROLL_QUANTIZER.lock() else {
        tracing::warn!("macOS scroll quantizer mutex poisoned");
        return;
    };
    let delta = quantizer.quantize(delta, 1.0);
    drop(quantizer);
    if delta == QuantizedScroll::default() {
        return;
    }
    if let Some(event) = continuous_scroll_event(delta, None) {
        post_wheel_event(&event, None);
    }
}

pub(in crate::inject) fn post_smooth_scroll(delta: ScrollDelta, _phase: SmoothScrollPhase) {
    post_continuous_scroll(smooth_frame_distance(delta), None);
}

pub(in crate::inject) fn post_phased_scroll(delta: ScrollDelta, phase: SmoothScrollPhase) {
    post_continuous_scroll(delta, Some(phase));
}

/// Post one continuous pixel event, phaseless (`None`) or stamped with a
/// gesture phase.
///
/// Phaseless is the default for smoothed wheel output: continuous events with
/// zeroed gesture/momentum phases scroll everywhere a wheel does, while a
/// Began/Changed/Ended stream declares a trackpad gesture — which switches
/// AppKit/WebKit into gesture handling (rubber-band overscroll appears on
/// wheel scrolls, and WebKit's gesture latching can starve sites that scroll
/// from JS wheel handlers). A phase is stamped only where a gesture is the
/// point, such as a horizontal swipe AppKit's recognisers must see.
fn post_continuous_scroll(delta: ScrollDelta, phase: Option<SmoothScrollPhase>) {
    let delta = frame_distance(delta, phase);
    if let ScrollDelta::WheelTicks { x, y } = delta {
        if phase.is_none() && x == 0.0 && y == 0.0 {
            return;
        }
        if let Some(event) = wheel_scroll_event(x, y, wheel_ticks(x, y), phase) {
            post_wheel_event(&event, phase);
        }
        return;
    }

    let Ok(mut quantizer) = SMOOTH_SCROLL_QUANTIZER.lock() else {
        tracing::warn!("macOS smooth-scroll quantizer mutex poisoned");
        return;
    };
    let delta = quantizer.quantize(delta, 1.0);
    drop(quantizer);

    // Sub-pixel frames quantize to zero; posting a phaseless one would only
    // flood the event stream. A phased zero-distance frame still carries its
    // phase, and a gesture's Ended or Cancelled must always arrive.
    if phase.is_none() && delta == QuantizedScroll::default() {
        return;
    }
    if let Some(event) = continuous_scroll_event(delta, phase) {
        post_wheel_event(&event, phase);
    }
}

/// Post one frame of the thumb wheel's gesture stream: always pixels, always
/// phased, on a quantizer of its own so the wheel stream's residual never
/// leaks into a swipe.
pub(in crate::inject) fn post_gesture_scroll(delta: ScrollDelta, phase: SmoothScrollPhase) {
    let Ok(mut output) = GESTURE_OUTPUT.lock() else {
        tracing::warn!("macOS gesture-scroll output mutex poisoned");
        return;
    };
    let frames = output.frames(delta, phase);
    drop(output);
    for (delta, phase) in frames.into_iter().flatten() {
        for (delta, phase, momentum) in trackpad_frames(delta, phase).into_iter().flatten() {
            post_trackpad_frame(delta, phase, momentum);
        }
    }
}

/// The scroll frames — distance, scroll phase, momentum phase — a trackpad
/// sends for one gesture frame, in order. Fingers land before they move, so
/// a gesture opens with the zero-distance MayBegin frame the swipe
/// recogniser expects; and a finished gesture whose last frame still carried
/// distance reads as a flick to apps that coast on their own, so a
/// momentum-end frame with no scroll phase follows Ended.
fn trackpad_frames(
    delta: QuantizedScroll,
    phase: SmoothScrollPhase,
) -> [Option<(QuantizedScroll, i64, i64)>; 2] {
    let none = QuantizedScroll::default();
    let frame = (delta, scroll_phase_value(phase), 0);
    match phase {
        SmoothScrollPhase::Began => [Some((none, SCROLL_PHASE_MAY_BEGIN, 0)), Some(frame)],
        SmoothScrollPhase::Changed | SmoothScrollPhase::Cancelled => [Some(frame), None],
        SmoothScrollPhase::Ended => [Some(frame), Some((none, 0, MOMENTUM_PHASE_END))],
    }
}

/// Post one trackpad scroll frame and, for any scroll phase, the companion
/// gesture event carrying the same distance.
fn post_trackpad_frame(delta: QuantizedScroll, phase: i64, momentum: i64) {
    if let Some(event) = trackpad_scroll_event(delta, phase, momentum) {
        event.post(CGEventTapLocation::HID);
    }
    if phase != 0
        && let Some(gesture) = gesture_companion_event(delta, phase)
    {
        gesture.post(CGEventTapLocation::HID);
    }
}

/// Build (without posting) one tagged continuous pixel event with raw scroll
/// and momentum phase values.
fn trackpad_scroll_event(delta: QuantizedScroll, phase: i64, momentum: i64) -> Option<CGEvent> {
    let event = continuous_scroll_event(delta, None)?;
    event.set_integer_value_field(SCROLL_PHASE, phase);
    event.set_integer_value_field(MOMENTUM_PHASE, momentum);
    Some(event)
}

/// Build (without posting) the tagged `NSEventTypeGesture` scroll event a
/// trackpad pairs with a phased scroll frame.
fn gesture_companion_event(delta: QuantizedScroll, phase: i64) -> Option<CGEvent> {
    let Ok(src) = CGEventSource::new(CGEventSourceStateID::HIDSystemState) else {
        tracing::warn!("CGEventSource::new failed for the gesture companion");
        return None;
    };
    let Ok(event) = CGEvent::new(src) else {
        tracing::warn!("CGEvent::new failed for the gesture companion");
        return None;
    };
    event.set_integer_value_field(EVENT_TYPE, GESTURE_EVENT_TYPE);
    event.set_integer_value_field(GESTURE_HID_TYPE, GESTURE_HID_TYPE_SCROLL);
    event.set_double_value_field(GESTURE_DELTA_X, f64::from(delta.x));
    event.set_double_value_field(GESTURE_DELTA_Y, f64::from(delta.y));
    event.set_integer_value_field(GESTURE_PHASE, phase);
    tag_synthetic(&event);
    Some(event)
}

/// The gesture stream's OS-visible state: the fractional pixel residual and
/// whether a phased gesture is open at the OS. The engine's lifecycle is
/// balanced in wheel units, but quantization can round its first frames to
/// nothing, so the OS-visible gesture opens on the first frame that posts a
/// distance and closes on the engine's terminal frame, distance or not.
#[derive(Default)]
struct GestureOutput {
    quantizer: ScrollQuantizer,
    open: bool,
}

impl GestureOutput {
    /// The events one engine frame becomes, in posting order.
    fn frames(
        &mut self,
        delta: ScrollDelta,
        phase: SmoothScrollPhase,
    ) -> [Option<(QuantizedScroll, SmoothScrollPhase)>; 2] {
        let quantized = self
            .quantizer
            .quantize(frame_distance(delta, Some(phase)), 1.0);
        let moved = quantized != QuantizedScroll::default();
        match phase {
            SmoothScrollPhase::Began | SmoothScrollPhase::Changed => {
                if !moved {
                    return [None, None];
                }
                let phase = if std::mem::replace(&mut self.open, true) {
                    SmoothScrollPhase::Changed
                } else {
                    SmoothScrollPhase::Began
                };
                [Some((quantized, phase)), None]
            }
            SmoothScrollPhase::Ended | SmoothScrollPhase::Cancelled => {
                // A gesture's residual dies with it: the next one starts
                // exact.
                let was_open = std::mem::take(self).open;
                if was_open {
                    [Some((quantized, phase)), None]
                } else if moved && phase == SmoothScrollPhase::Ended {
                    // Every earlier frame was sub-pixel: open and close on
                    // the distance they added up to.
                    [
                        Some((quantized, SmoothScrollPhase::Began)),
                        Some((QuantizedScroll::default(), SmoothScrollPhase::Ended)),
                    ]
                } else {
                    [None, None]
                }
            }
        }
    }
}

/// The distance a frame goes out with. AppKit completes a phased gesture (a
/// row swipe) only from pixel events: on line ticks it starts the swipe and
/// snaps it back. A phased frame's wheel ticks therefore become pixels at the
/// points per line the continuous fields carry; phaseless ticks stay ticks.
fn frame_distance(delta: ScrollDelta, phase: Option<SmoothScrollPhase>) -> ScrollDelta {
    match delta {
        ScrollDelta::WheelTicks { x, y } if phase.is_some() => {
            let points = f64::from(POINTS_PER_LINE);
            ScrollDelta::pixels(x * points, y * points)
        }
        _ => delta,
    }
}

/// The distance a smoothed wheel frame goes out with: its wheel ticks as
/// pixels, [`POINTS_PER_LINE`] to the tick, the same scale for every app.
///
/// Upstream posts smoothed ticks as fractional line events (#1154), which
/// each app multiplies by its own line height, so a notch scrolls several
/// times farther in a browser than at 10 points and the distance differs from
/// app to app. This build keeps the pixel scale its smooth-scroll tuning was
/// set under; unsmoothed output still goes out as fractional lines.
fn smooth_frame_distance(delta: ScrollDelta) -> ScrollDelta {
    match delta {
        ScrollDelta::WheelTicks { x, y } => {
            let points = f64::from(POINTS_PER_LINE);
            ScrollDelta::pixels(x * points, y * points)
        }
        ScrollDelta::Pixels { .. } => delta,
    }
}

/// Build (without posting) one tagged continuous pixel event.
fn continuous_scroll_event(
    delta: QuantizedScroll,
    phase: Option<SmoothScrollPhase>,
) -> Option<CGEvent> {
    let Ok(src) = CGEventSource::new(CGEventSourceStateID::HIDSystemState) else {
        tracing::warn!("CGEventSource::new failed for smooth scroll");
        return None;
    };
    let Ok(ev) = CGEvent::new_scroll_event(src, ScrollEventUnit::PIXEL, 2, delta.y, delta.x, 0)
    else {
        tracing::warn!("CGEvent::new_scroll_event failed for smooth scroll");
        return None;
    };
    set_continuous_scroll_fields(&ev, delta);
    set_scroll_phase(&ev, phase);
    tag_synthetic(&ev);
    Some(ev)
}

/// The whole-line tick count for one wheel event, carrying the fraction to the
/// next event so the ticks of a stream add up to its distance.
fn wheel_ticks(x: f64, y: f64) -> QuantizedScroll {
    let Ok(mut quantizer) = WHEEL_TICK_QUANTIZER.lock() else {
        tracing::warn!("macOS wheel-tick quantizer mutex poisoned");
        return QuantizedScroll::default();
    };
    quantizer.quantize(ScrollDelta::wheel_ticks(x, y), 1.0)
}

/// Build (without posting) one tagged, non-continuous wheel event whose signed
/// 16.16 line distance keeps the fractional part instead of rounding to whole
/// lines.
///
/// `ticks` fills the integer line delta, which a device's wheel events always
/// carry: Chromium reads it — not the fixed-point distance — as the event's
/// `wheel_ticks` (`WebMouseWheelEventBuilder::Build`), and Blink derives the
/// legacy `wheelDelta` VS Code scrolls by from it, so a zero there leaves VS
/// Code still. It is written before the fixed-point delta so the fractional
/// distance every other reader uses stays the canonical one.
fn wheel_scroll_event(
    x: f64,
    y: f64,
    ticks: QuantizedScroll,
    phase: Option<SmoothScrollPhase>,
) -> Option<CGEvent> {
    let Ok(src) = CGEventSource::new(CGEventSourceStateID::HIDSystemState) else {
        tracing::warn!("CGEventSource::new failed for wheel scroll");
        return None;
    };
    let Ok(ev) = CGEvent::new_scroll_event(src, ScrollEventUnit::LINE, 2, 0, 0, 0) else {
        tracing::warn!("CGEvent::new_scroll_event failed for wheel scroll");
        return None;
    };
    ev.set_integer_value_field(EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_1, ticks.y.into());
    ev.set_integer_value_field(EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_2, ticks.x.into());
    ev.set_double_value_field(EventField::SCROLL_WHEEL_EVENT_FIXED_POINT_DELTA_AXIS_1, y);
    ev.set_double_value_field(EventField::SCROLL_WHEEL_EVENT_FIXED_POINT_DELTA_AXIS_2, x);
    ev.set_integer_value_field(EventField::SCROLL_WHEEL_EVENT_IS_CONTINUOUS, 0);
    set_scroll_phase(&ev, phase);
    tag_synthetic(&ev);
    Some(ev)
}

fn set_scroll_phase(event: &CGEvent, phase: Option<SmoothScrollPhase>) {
    if let Some(phase) = phase {
        event.set_integer_value_field(SCROLL_PHASE, scroll_phase_value(phase));
        event.set_integer_value_field(MOMENTUM_PHASE, 0);
    }
}

const fn scroll_phase_value(phase: SmoothScrollPhase) -> i64 {
    match phase {
        SmoothScrollPhase::Began => 1,
        SmoothScrollPhase::Changed => 2,
        SmoothScrollPhase::Ended => 4,
        SmoothScrollPhase::Cancelled => 8,
    }
}

fn set_continuous_scroll_fields(event: &CGEvent, delta: QuantizedScroll) {
    event.set_integer_value_field(EventField::SCROLL_WHEEL_EVENT_IS_CONTINUOUS, 1);
    set_continuous_axis(
        event,
        delta.y,
        EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_1,
        EventField::SCROLL_WHEEL_EVENT_FIXED_POINT_DELTA_AXIS_1,
        EventField::SCROLL_WHEEL_EVENT_POINT_DELTA_AXIS_1,
    );
    set_continuous_axis(
        event,
        delta.x,
        EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_2,
        EventField::SCROLL_WHEEL_EVENT_FIXED_POINT_DELTA_AXIS_2,
        EventField::SCROLL_WHEEL_EVENT_POINT_DELTA_AXIS_2,
    );
}

fn set_continuous_axis(
    event: &CGEvent,
    points: i32,
    line_field: u32,
    fixed_field: u32,
    point_field: u32,
) {
    const FIXED_POINT_SCALE: i64 = 1 << 16;
    let per_line = i64::from(POINTS_PER_LINE);
    let points = i64::from(points);
    // Write order is load-bearing: a scroll CGEvent keeps one canonical
    // distance, and writing the coarse integer *line* field makes it the
    // canonical value — the point delta is then re-derived from it at 8
    // points per line, discarding pixel precision (measured on macOS 15.7:
    // frames under 10 points arrived as zero and the rest quantized to
    // 8-point steps). Writing the point delta last keeps it authoritative.
    event.set_integer_value_field(line_field, points / per_line);
    event.set_integer_value_field(fixed_field, points * FIXED_POINT_SCALE / per_line);
    event.set_integer_value_field(point_field, points);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Smoothed wheel frames go out as pixels at 10 points per tick, so a
    /// notch travels the same distance in every app; pixels pass through.
    #[test]
    fn smoothed_wheel_ticks_go_out_as_pixels() {
        assert_eq!(
            smooth_frame_distance(ScrollDelta::wheel_ticks(-0.25, 1.5)),
            ScrollDelta::pixels(-2.5, 15.0)
        );
        let pixels = ScrollDelta::pixels(3.0, -7.0);
        assert_eq!(smooth_frame_distance(pixels), pixels);
    }
    use core_graphics::event::CGEventType;

    fn horizontal(x: i32) -> QuantizedScroll {
        QuantizedScroll { x, y: 0 }
    }

    /// Smoothed wheel output must stay phaseless: a phase declares a trackpad
    /// gesture to AppKit/WebKit.
    #[test]
    fn smoothed_wheel_events_carry_no_phase() {
        let event = continuous_scroll_event(horizontal(10), None).expect("a scroll event");
        assert_eq!(event.get_integer_value_field(SCROLL_PHASE), 0);
        assert_eq!(
            event.get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_IS_CONTINUOUS),
            1
        );
    }

    /// A phased gesture's phases reach the event, terminal zero-distance
    /// frames included, or swipe recognisers never see a gesture.
    #[test]
    fn phased_gesture_events_carry_every_phase() {
        for (phase, delta, expected) in [
            (SmoothScrollPhase::Began, horizontal(10), 1),
            (SmoothScrollPhase::Changed, horizontal(-10), 2),
            (SmoothScrollPhase::Ended, horizontal(0), 4),
            (SmoothScrollPhase::Cancelled, horizontal(0), 8),
        ] {
            let event = continuous_scroll_event(delta, Some(phase)).expect("a scroll event");
            assert_eq!(
                event.get_integer_value_field(SCROLL_PHASE),
                expected,
                "{phase:?}"
            );
            assert_eq!(event.get_integer_value_field(MOMENTUM_PHASE), 0);
            assert_eq!(
                event.get_integer_value_field(EventField::EVENT_SOURCE_USER_DATA),
                crate::SYNTHETIC_EVENT_USER_DATA
            );
        }
    }

    /// A phased gesture's wheel ticks go out as pixels at ten points per
    /// line, terminal zero-distance frames included: AppKit snaps a row swipe
    /// back on line ticks. Phaseless ticks stay ticks, and pixels pass through.
    #[test]
    fn phased_wheel_ticks_go_out_as_pixels() {
        let ticks = ScrollDelta::wheel_ticks(-1.5, 0.25);
        for phase in [
            SmoothScrollPhase::Began,
            SmoothScrollPhase::Changed,
            SmoothScrollPhase::Ended,
            SmoothScrollPhase::Cancelled,
        ] {
            assert_eq!(
                frame_distance(ticks, Some(phase)),
                ScrollDelta::pixels(-15.0, 2.5),
                "{phase:?}"
            );
        }
        let ended = Some(SmoothScrollPhase::Ended);
        assert_eq!(
            frame_distance(ScrollDelta::wheel_ticks(0.0, 0.0), ended),
            ScrollDelta::pixels(0.0, 0.0)
        );
        assert_eq!(frame_distance(ticks, None), ticks);
        let pixels = ScrollDelta::pixels(3.0, -4.0);
        assert_eq!(frame_distance(pixels, ended), pixels);
    }

    #[test]
    fn wheel_event_preserves_fractional_distance_when_phased() {
        let fields = [
            EventField::SCROLL_WHEEL_EVENT_FIXED_POINT_DELTA_AXIS_1,
            EventField::SCROLL_WHEEL_EVENT_FIXED_POINT_DELTA_AXIS_2,
        ];
        let phaseless = wheel_scroll_event(-0.025, 0.05, QuantizedScroll::default(), None)
            .expect("a wheel event");
        let before = fields.map(|field| phaseless.get_double_value_field(field));
        assert!((before[0] - 0.05).abs() < 1.0e-4);
        assert!((before[1] + 0.025).abs() < 1.0e-4);
        assert_eq!(phaseless.get_integer_value_field(SCROLL_PHASE), 0);

        let phased = wheel_scroll_event(
            -0.025,
            0.05,
            QuantizedScroll::default(),
            Some(SmoothScrollPhase::Changed),
        )
        .expect("a wheel event");
        let after = fields.map(|field| phased.get_double_value_field(field));
        assert!((after[0] - before[0]).abs() < f64::EPSILON);
        assert!((after[1] - before[1]).abs() < f64::EPSILON);
        assert_eq!(
            phased.get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_IS_CONTINUOUS),
            0
        );
        assert_eq!(
            phased.get_integer_value_field(SCROLL_PHASE),
            scroll_phase_value(SmoothScrollPhase::Changed)
        );
        assert_eq!(
            phased.get_integer_value_field(EventField::EVENT_SOURCE_USER_DATA),
            crate::SYNTHETIC_EVENT_USER_DATA
        );
    }

    fn gesture_frames(
        output: &mut GestureOutput,
        frames: &[(f64, SmoothScrollPhase)],
    ) -> Vec<(i32, SmoothScrollPhase)> {
        frames
            .iter()
            .flat_map(|&(x, phase)| output.frames(ScrollDelta::wheel_ticks(x, 0.0), phase))
            .flatten()
            .map(|(delta, phase)| (delta.x, phase))
            .collect()
    }

    /// The OS-visible gesture opens on the first frame that quantizes to a
    /// pixel, not on the engine's sub-pixel Began, and the terminal frame is
    /// always posted once it is open, even at zero distance.
    #[test]
    fn gesture_opens_on_the_first_pixel_and_always_closes() {
        use SmoothScrollPhase::{Began, Cancelled, Changed, Ended};
        let mut output = GestureOutput::default();
        assert_eq!(
            gesture_frames(
                &mut output,
                &[(0.02, Began), (0.02, Changed), (0.1, Changed), (0.0, Ended)]
            ),
            [(1, Began), (0, Ended)],
            "0.2 px and 0.4 px post nothing; 1.4 px opens; Ended closes at zero"
        );
        assert!(!output.open);

        // The residual died with the last gesture: 0.04 lines (0.4 px) alone
        // stays sub-pixel, and an Ended reached without any posted distance
        // posts nothing.
        assert!(gesture_frames(&mut output, &[(0.04, Began), (0.0, Ended)]).is_empty());

        // A cancelled gesture closes with Cancelled.
        assert_eq!(
            gesture_frames(&mut output, &[(0.3, Began), (0.0, Cancelled)]),
            [(3, Began), (0, Cancelled)]
        );

        // Sub-pixel frames whose sum reaches a pixel only at Ended open and
        // close on that pixel rather than dropping it.
        assert_eq!(
            gesture_frames(
                &mut output,
                &[(0.02, Began), (0.02, Changed), (0.05, Ended)]
            ),
            [(1, Began), (0, Ended)]
        );
    }

    /// A gesture opens with the zero-distance MayBegin frame, and a finished
    /// one is followed by a phaseless momentum-end frame; the phase values
    /// are the IOHID bits `kCGScrollWheelEventScrollPhase` carries.
    #[test]
    fn a_gesture_frame_becomes_the_frames_a_trackpad_sends() {
        let moved = horizontal(12);
        let none = QuantizedScroll::default();
        let frames = |phase| {
            trackpad_frames(moved, phase)
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
        };
        assert_eq!(
            frames(SmoothScrollPhase::Began),
            [(none, SCROLL_PHASE_MAY_BEGIN, 0), (moved, 1, 0)]
        );
        assert_eq!(frames(SmoothScrollPhase::Changed), [(moved, 2, 0)]);
        assert_eq!(
            frames(SmoothScrollPhase::Ended),
            [(moved, 4, 0), (none, 0, MOMENTUM_PHASE_END)]
        );
        assert_eq!(frames(SmoothScrollPhase::Cancelled), [(moved, 8, 0)]);
    }

    /// The scroll frame carries its raw phases, and the companion gesture
    /// event the distance and phase a trackpad's would.
    #[test]
    fn trackpad_frames_carry_their_phases_and_a_gesture_companion() {
        let event = trackpad_scroll_event(horizontal(-7), SCROLL_PHASE_MAY_BEGIN, 0)
            .expect("a scroll event");
        assert_eq!(
            event.get_integer_value_field(SCROLL_PHASE),
            SCROLL_PHASE_MAY_BEGIN
        );
        assert_eq!(
            event.get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_POINT_DELTA_AXIS_2),
            -7
        );
        let end = trackpad_scroll_event(QuantizedScroll::default(), 0, MOMENTUM_PHASE_END)
            .expect("a scroll event");
        assert_eq!(end.get_integer_value_field(SCROLL_PHASE), 0);
        assert_eq!(
            end.get_integer_value_field(MOMENTUM_PHASE),
            MOMENTUM_PHASE_END
        );

        let gesture =
            gesture_companion_event(QuantizedScroll { x: -7, y: 3 }, 2).expect("a gesture event");
        assert_eq!(
            gesture.get_integer_value_field(EVENT_TYPE),
            GESTURE_EVENT_TYPE
        );
        assert_eq!(
            gesture.get_integer_value_field(GESTURE_HID_TYPE),
            GESTURE_HID_TYPE_SCROLL
        );
        assert!((gesture.get_double_value_field(GESTURE_DELTA_X) + 7.0).abs() < f64::EPSILON);
        assert!((gesture.get_double_value_field(GESTURE_DELTA_Y) - 3.0).abs() < f64::EPSILON);
        assert_eq!(gesture.get_integer_value_field(GESTURE_PHASE), 2);
        assert_eq!(
            gesture.get_integer_value_field(EventField::EVENT_SOURCE_USER_DATA),
            crate::SYNTHETIC_EVENT_USER_DATA
        );
    }

    /// The integer line delta carries the ticks Chromium reads, while the
    /// fixed-point distance written after it keeps its fraction.
    #[test]
    fn wheel_event_carries_integer_ticks_beside_fractional_distance() {
        // Neither the rounded (-1, 2) nor the truncated (0, 1) distance, so
        // the test fails if writing the fixed-point fields replaces the
        // carried ticks with ones derived from the distance.
        let ticks = QuantizedScroll { x: -2, y: 3 };
        let event = wheel_scroll_event(-0.75, 1.6, ticks, None).expect("a wheel event");
        assert_eq!(
            event.get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_1),
            3
        );
        assert_eq!(
            event.get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_2),
            -2
        );
        let y =
            event.get_double_value_field(EventField::SCROLL_WHEEL_EVENT_FIXED_POINT_DELTA_AXIS_1);
        let x =
            event.get_double_value_field(EventField::SCROLL_WHEEL_EVENT_FIXED_POINT_DELTA_AXIS_2);
        assert!((y - 1.6).abs() < 1.0e-4, "{y}");
        assert!((x + 0.75).abs() < 1.0e-4, "{x}");
    }

    /// Zoom engages on exactly its modifiers, as with a hardware wheel: one
    /// more modifier scrolls, and Caps Lock takes no part.
    #[test]
    fn zoom_gesture_engages_on_exactly_its_modifiers() {
        use NSEventModifierFlags as M;
        let control = ZoomGesture::with_modifiers(M::Control).expect("Control is a Zoom key");
        for (held, zooms) in [
            (M::Control, true),
            (M::Control | M::CapsLock, true),
            (M::Control | M::NumericPad, true),
            (M::empty(), false),
            (M::Option, false),
            (M::Control | M::Shift, false),
            (M::Control | M::Command, false),
            (M::Control | M::Function, false),
        ] {
            assert_eq!(control.engaged_by(held), zooms, "{held:?}");
        }

        let chord =
            ZoomGesture::with_modifiers(M::Control | M::Option).expect("both are Zoom keys");
        assert!(chord.engaged_by(M::Control | M::Option));
        assert!(!chord.engaged_by(M::Control));
        assert!(!chord.engaged_by(M::Option));

        assert_eq!(
            ZoomGesture::with_modifiers(M::Command | M::CapsLock),
            ZoomGesture::with_modifiers(M::Command)
        );
        assert_eq!(ZoomGesture::with_modifiers(M::CapsLock), None);
        assert_eq!(ZoomGesture::with_modifiers(M::empty()), None);
    }

    /// A zoom is the scroll event retyped: its deltas — which Zoom reads —
    /// and the synthetic tag survive the stamp, and a scroll stays a scroll.
    /// Core Graphics converts a 16.16 field to a double only for a scroll's
    /// type, so the zoom's fixed-point distance is checked as stored.
    #[test]
    fn zoom_stamp_retypes_wheel_events_and_keeps_their_deltas() {
        let ticks = QuantizedScroll { x: 0, y: 2 };
        let scroll = wheel_scroll_event(0.0, 1.5, ticks, None).expect("a wheel event");
        WheelEventKind::Scroll.stamp(&scroll);
        assert_eq!(
            scroll.get_integer_value_field(EVENT_TYPE),
            i64::from(CGEventType::ScrollWheel as u32)
        );

        let zoom = wheel_scroll_event(0.0, 1.5, ticks, None).expect("a wheel event");
        WheelEventKind::Zoom.stamp(&zoom);
        assert_eq!(zoom.get_integer_value_field(EVENT_TYPE), ZOOM_EVENT_TYPE);
        assert_eq!(
            zoom.get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_1),
            2
        );
        assert_eq!(
            zoom.get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_FIXED_POINT_DELTA_AXIS_1),
            3 << 15,
            "1.5 lines in 16.16"
        );
        assert_eq!(
            zoom.get_integer_value_field(EventField::EVENT_SOURCE_USER_DATA),
            crate::SYNTHETIC_EVENT_USER_DATA
        );

        let pixels =
            continuous_scroll_event(QuantizedScroll { x: 0, y: 12 }, None).expect("a scroll event");
        WheelEventKind::Zoom.stamp(&pixels);
        assert_eq!(pixels.get_integer_value_field(EVENT_TYPE), ZOOM_EVENT_TYPE);
        assert_eq!(
            pixels.get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_POINT_DELTA_AXIS_1),
            12
        );
    }
}
