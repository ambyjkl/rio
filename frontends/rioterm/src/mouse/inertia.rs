//! Inertial ("kinetic") touchpad scrolling.
//!
//! Wayland compositors do not synthesize momentum: a two-finger scroll
//! ends with `wl_pointer.axis_stop` and the client decides whether the
//! content keeps gliding, as GTK and Qt do. This module tracks the pointer
//! velocity while the fingers are down and, on lift, produces the decaying
//! motion that follows. It is a pure model; the caller owns the clock and
//! the timer.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Samples older than this do not describe the speed at lift-off.
const VELOCITY_WINDOW: Duration = Duration::from_millis(100);
/// A pause this long before the lift means the user stopped on purpose.
const STALE_AFTER: Duration = Duration::from_millis(50);
/// Velocity decays as `exp(-t / TIME_CONSTANT)`: GTK's friction of 4 s⁻¹.
const TIME_CONSTANT: f64 = 0.25;
/// Below this (px/s) a gesture is a plain scroll, not a flick.
const MIN_START_SPEED: f64 = 120.0;
/// Below this (px/s) the glide has visibly come to rest.
const MIN_SPEED: f64 = 30.0;
/// A fast flick cannot launch the content faster than this (px/s).
const MAX_SPEED: f64 = 12_000.0;
/// Fewer samples than this cannot give a velocity.
const MIN_SAMPLES: usize = 2;

#[derive(Debug, Default)]
pub struct Inertia {
    samples: VecDeque<(Instant, f64, f64)>,
    glide: Option<Glide>,
}

#[derive(Debug, Clone, Copy)]
struct Glide {
    vx: f64,
    vy: f64,
    last_tick: Instant,
}

impl Inertia {
    /// Record a touchpad movement while the fingers are down. Stops any
    /// glide in progress: a new touch grabs the content.
    pub fn track(&mut self, now: Instant, dx: f64, dy: f64) {
        self.glide = None;
        while self
            .samples
            .front()
            .is_some_and(|(at, ..)| now.saturating_duration_since(*at) > VELOCITY_WINDOW)
        {
            self.samples.pop_front();
        }
        self.samples.push_back((now, dx, dy));
    }

    /// The fingers lifted: start gliding at the speed they had. Returns
    /// whether a glide started, so the caller knows to run its timer.
    pub fn release(&mut self, now: Instant) -> bool {
        let samples = std::mem::take(&mut self.samples);
        self.glide = None;

        let Some(&(newest, ..)) = samples.back() else {
            return false;
        };
        if now.saturating_duration_since(newest) > STALE_AFTER {
            return false;
        }
        let recent: Vec<_> = samples
            .iter()
            .filter(|(at, ..)| now.saturating_duration_since(*at) <= VELOCITY_WINDOW)
            .collect();
        if recent.len() < MIN_SAMPLES {
            return false;
        }

        // The first sample only marks when the measured motion began.
        let span = recent[recent.len() - 1]
            .0
            .saturating_duration_since(recent[0].0)
            .as_secs_f64()
            .max(0.008);
        let (mut vx, mut vy) = recent
            .iter()
            .skip(1)
            .fold((0.0, 0.0), |(x, y), (_, dx, dy)| (x + dx, y + dy));
        vx /= span;
        vy /= span;

        let speed = vx.hypot(vy);
        if !speed.is_finite() || speed < MIN_START_SPEED {
            return false;
        }
        let scale = (MAX_SPEED / speed).min(1.0);
        self.glide = Some(Glide {
            vx: vx * scale,
            vy: vy * scale,
            last_tick: now,
        });
        true
    }

    /// Advance the glide to `now`; returns the distance in pixels moved
    /// since the previous tick, or `None` once it has come to rest.
    pub fn tick(&mut self, now: Instant) -> Option<(f64, f64)> {
        let glide = self.glide.as_mut()?;
        let dt = now.saturating_duration_since(glide.last_tick).as_secs_f64();
        glide.last_tick = now;

        // Exact integral of the exponential decay over the step, so the
        // distance does not depend on how often the timer fires.
        let decay = (-dt / TIME_CONSTANT).exp();
        let distance = TIME_CONSTANT * (1.0 - decay);
        let step = (glide.vx * distance, glide.vy * distance);
        glide.vx *= decay;
        glide.vy *= decay;

        if glide.vx.hypot(glide.vy) < MIN_SPEED {
            self.glide = None;
        }
        Some(step)
    }

    /// Stop everything: a click, a key, a wheel notch or a lost pane.
    pub fn cancel(&mut self) {
        self.samples.clear();
        self.glide = None;
    }

    pub fn is_gliding(&self) -> bool {
        self.glide.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(base: Instant, ms: u64) -> Instant {
        base + Duration::from_millis(ms)
    }

    /// A steady scroll of `per_event` px every 8 ms, `n` events.
    fn flick(inertia: &mut Inertia, base: Instant, n: u64, per_event: f64) -> Instant {
        let mut at = base;
        for i in 0..n {
            at = ms(base, i * 8);
            inertia.track(at, 0.0, per_event);
        }
        at
    }

    #[test]
    fn a_fast_flick_glides_at_the_speed_of_the_lift() {
        let base = Instant::now();
        let mut inertia = Inertia::default();
        let last = flick(&mut inertia, base, 10, 8.0); // 1000 px/s
        assert!(inertia.release(ms(last, 4)));
        let (_, dy) = inertia.tick(ms(last, 4 + 16)).unwrap();
        // About 1000 px/s for 16 ms, a little less for the decay.
        assert!((13.0..=16.5).contains(&dy), "{dy}");
    }

    #[test]
    fn distance_does_not_depend_on_the_tick_rate() {
        let base = Instant::now();
        let total = |step_ms: u64| {
            let mut inertia = Inertia::default();
            let last = flick(&mut inertia, base, 10, 8.0);
            assert!(inertia.release(last));
            let mut sum = 0.0;
            let mut t = 0;
            while let Some((_, dy)) = inertia.tick(ms(last, t + step_ms)) {
                sum += dy;
                t += step_ms;
                assert!(t < 10_000, "the glide never stops");
            }
            sum
        };
        let (a, b) = (total(4), total(33));
        assert!((a - b).abs() < 8.0, "{a} vs {b}");
        // v0 * tau, less the part under the stop speed.
        assert!((220.0..=255.0).contains(&a), "{a}");
    }

    #[test]
    fn the_glide_slows_down_and_ends() {
        let base = Instant::now();
        let mut inertia = Inertia::default();
        let last = flick(&mut inertia, base, 10, 8.0);
        assert!(inertia.release(last));
        let mut previous = f64::MAX;
        let mut t = 0;
        while let Some((_, dy)) = inertia.tick(ms(last, t + 16)) {
            assert!(dy > 0.0 && dy < previous);
            previous = dy;
            t += 16;
        }
        assert!(!inertia.is_gliding());
        assert!(inertia.tick(ms(last, t + 16)).is_none());
    }

    #[test]
    fn direction_is_kept() {
        let base = Instant::now();
        let mut inertia = Inertia::default();
        let last = flick(&mut inertia, base, 10, -8.0);
        assert!(inertia.release(last));
        let (dx, dy) = inertia.tick(ms(last, 16)).unwrap();
        assert!(dy < 0.0 && dx == 0.0);
    }

    #[test]
    fn a_slow_drag_does_not_glide() {
        let base = Instant::now();
        let mut inertia = Inertia::default();
        let last = flick(&mut inertia, base, 10, 0.5); // 62 px/s
        assert!(!inertia.release(last));
        assert!(inertia.tick(ms(last, 16)).is_none());
    }

    #[test]
    fn pausing_before_the_lift_does_not_glide() {
        let base = Instant::now();
        let mut inertia = Inertia::default();
        let last = flick(&mut inertia, base, 10, 8.0);
        assert!(!inertia.release(ms(last, 80)));
    }

    #[test]
    fn a_single_event_is_no_velocity() {
        let base = Instant::now();
        let mut inertia = Inertia::default();
        inertia.track(base, 0.0, 500.0);
        assert!(!inertia.release(ms(base, 5)));
    }

    #[test]
    fn a_release_with_no_motion_does_not_glide() {
        let mut inertia = Inertia::default();
        assert!(!inertia.release(Instant::now()));
    }

    #[test]
    fn old_samples_do_not_count() {
        let base = Instant::now();
        let mut inertia = Inertia::default();
        // A fast burst, a long pause, then one slow movement before the lift.
        flick(&mut inertia, base, 10, 20.0);
        inertia.track(ms(base, 1000), 0.0, 0.5);
        assert!(!inertia.release(ms(base, 1004)));
    }

    #[test]
    fn a_new_touch_stops_the_glide() {
        let base = Instant::now();
        let mut inertia = Inertia::default();
        let last = flick(&mut inertia, base, 10, 8.0);
        assert!(inertia.release(last));
        inertia.track(ms(last, 30), 0.0, 1.0);
        assert!(!inertia.is_gliding());
        assert!(inertia.tick(ms(last, 46)).is_none());
    }

    #[test]
    fn cancel_stops_the_glide() {
        let base = Instant::now();
        let mut inertia = Inertia::default();
        let last = flick(&mut inertia, base, 10, 8.0);
        assert!(inertia.release(last));
        inertia.cancel();
        assert!(!inertia.is_gliding());
    }

    #[test]
    fn the_launch_speed_is_capped() {
        let base = Instant::now();
        let mut inertia = Inertia::default();
        let last = flick(&mut inertia, base, 10, 4000.0);
        assert!(inertia.release(last));
        let (_, dy) = inertia.tick(ms(last, 1)).unwrap();
        assert!(dy <= MAX_SPEED * 0.001 + 1e-6, "{dy}");
    }

    #[test]
    fn a_clock_that_runs_backwards_is_harmless() {
        let base = Instant::now();
        let mut inertia = Inertia::default();
        let last = flick(&mut inertia, base, 10, 8.0);
        assert!(inertia.release(last));
        let (_, dy) = inertia.tick(base).unwrap();
        assert_eq!(dy, 0.0);
    }
}
