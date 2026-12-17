//! The smooth scroll of a mouse wheel notch: a move by pixels that eases out.

use std::time::{Duration, Instant};

/// How long a notch takes to come to rest.
const DURATION: Duration = Duration::from_millis(120);

/// How many of `total` pixels have been moved `elapsed` into the glide
/// (ease-out cubic).
fn moved(total: i64, elapsed: Duration) -> i64 {
    let t = (elapsed.as_secs_f64() / DURATION.as_secs_f64()).min(1.0);
    let ease = 1.0 - (1.0 - t).powi(3);
    (total as f64 * ease).round() as i64
}

/// A view being moved toward a target by pixels, which the wheel can extend.
pub struct Glide {
    total: i64,
    sent: i64,
    start: Instant,
    /// Where the view was left by the last step, as a position in pixels
    /// from the bottom of the history and one counted from the first line ever
    /// scrolled off (which output arriving while scrolled back leaves alone). The
    /// view matching neither means something else moved it.
    view: (i64, i64),
}

impl Glide {
    /// A glide of `pixels` from the view at `view`.
    pub fn new(pixels: i64, view: (i64, i64), now: Instant) -> Self {
        Self {
            total: pixels,
            sent: 0,
            start: now,
            view,
        }
    }

    /// Whether `view` is where the last step left the view, or where the
    /// next one expects it after moving by `moved`.
    pub fn follows(&self, view: (i64, i64), moved: i64) -> bool {
        view.0 == self.view.0 + moved || view.1 == self.view.1 - moved
    }

    /// Records where a step left the view.
    pub fn set_view(&mut self, view: (i64, i64)) {
        self.view = view;
    }

    /// Adds `pixels` to the target, timing the rest from now.
    pub fn extend(&mut self, pixels: i64, now: Instant) {
        self.total += pixels - self.sent;
        self.sent = 0;
        self.start = now;
    }

    /// The pixels to move now, and whether that reaches the target.
    pub fn step(&mut self, now: Instant) -> (i64, bool) {
        let elapsed = now.saturating_duration_since(self.start);
        let to = moved(self.total, elapsed);
        let delta = to - self.sent;
        self.sent = to;
        (delta, elapsed >= DURATION)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn progress_at_start_middle_and_end() {
        assert_eq!(moved(100, ms(0)), 0);
        // Ease-out: more than half done at half the time.
        let mid = moved(100, ms(60));
        assert!(mid > 50 && mid < 100, "{mid}");
        assert_eq!(moved(100, ms(120)), 100);
        assert_eq!(moved(100, ms(500)), 100);
        assert_eq!(moved(-100, ms(120)), -100);
    }

    #[test]
    fn follows_the_view_by_either_position() {
        let glide = Glide::new(10, (100, 500), Instant::now());
        assert!(glide.follows((100, 500), 0));
        // Output arrived: the position from the bottom grew, the other held.
        assert!(glide.follows((148, 500), 0));
        // At the bottom output changes nothing from the bottom.
        assert!(glide.follows((100, 452), 0));
        assert!(glide.follows((110, 490), 10));
        assert!(!glide.follows((0, 0), 0));
    }

    #[test]
    fn steps_add_up_to_the_target() {
        let t0 = Instant::now();
        let mut glide = Glide::new(48, (0, 0), t0);
        let mut sum = 0;
        let mut last = 0;
        for t in (0..=130).step_by(8) {
            let (delta, done) = glide.step(t0 + ms(t));
            assert!(delta >= 0);
            sum += delta;
            assert!(sum >= last && sum <= 48);
            last = sum;
            if done {
                break;
            }
        }
        assert_eq!(sum, 48);
    }

    #[test]
    fn extending_keeps_moving_forward_and_never_overshoots() {
        let t0 = Instant::now();
        let mut glide = Glide::new(48, (0, 0), t0);
        let mut sum = glide.step(t0 + ms(40)).0;
        let before = sum;
        glide.extend(48, t0 + ms(40));
        let mut t = 40;
        loop {
            t += 8;
            let (delta, done) = glide.step(t0 + ms(t));
            assert!(delta >= 0);
            sum += delta;
            assert!(sum >= before && sum <= 96);
            if done {
                break;
            }
        }
        assert_eq!(sum, 96);
    }
}
