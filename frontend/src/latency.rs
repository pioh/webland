//! Click-to-photon, which is the number Phase 3 is judged on.
//!
//! Both ends of the measurement happen in this process, the input is dispatched
//! here and the frame it causes is drawn here, so `performance.now()` is
//! already the shared clock the roadmap asks for, and nothing has to be
//! synchronised with the compositor.
//!
//! Attribution is by adjacency, within the window the input went to: the first
//! frame of the focused window drawn after a key or a click is the frame that
//! input caused. Frames of any other window do not count, so a clock ticking or
//! a video playing elsewhere cannot answer for a keystroke. An input that
//! changes nothing on screen gets no frame, and after [`MAX_WAIT`] it is
//! dropped rather than paired with whatever frame comes next: pairing it later
//! read a mouse click on a still page as seconds of latency. Inside the
//! focused window an animating page still flatters the number, so read it as
//! interaction latency and not as a frame time.

use std::cell::{Cell, RefCell};

/// How many samples the summary is computed over.
const WINDOW: usize = 60;

/// How long an input waits for its frame before it is taken to have changed
/// nothing on screen, in milliseconds.
const MAX_WAIT: f64 = 1000.0;

/// Input-to-frame timing over a rolling window.
#[derive(Debug, Default)]
pub struct Latency {
    /// When the outstanding input was sent, if one has not yet been answered.
    pending: Cell<Option<f64>>,
    samples: RefCell<Vec<f64>>,
}

impl Latency {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// An input just went to the compositor.
    ///
    /// Only the first of a burst is kept: holding a key down produces events
    /// faster than frames come back, and timing the newest against the next
    /// frame would measure the tail of the burst rather than the round trip.
    pub fn input_sent(&self) {
        let now = now();
        let waiting = self
            .pending
            .get()
            .zip(now)
            .is_some_and(|(sent, now)| now - sent < MAX_WAIT);
        if !waiting {
            self.pending.set(now);
        }
    }

    /// A frame reached the screen; `focused` says whether it is the focused
    /// window's, the one input goes to. Returns the latency it closed, if any.
    pub fn frame_drawn(&self, focused: bool) -> Option<f64> {
        let sent = self.pending.get()?;
        let elapsed = now()? - sent;
        // Waited too long: that input changed nothing on screen. A negative
        // sample means the clock is wrong. Neither is recorded.
        if !(0.0..MAX_WAIT).contains(&elapsed) {
            self.pending.set(None);
            return None;
        }
        if !focused {
            return None;
        }
        self.pending.set(None);
        let mut samples = self.samples.borrow_mut();
        samples.push(elapsed);
        if samples.len() > WINDOW {
            samples.remove(0);
        }
        Some(elapsed)
    }

    /// Median and worst of the recent samples, and how many there are.
    #[must_use]
    pub fn summary(&self) -> Option<(f64, f64, usize)> {
        let samples = self.samples.borrow();
        if samples.is_empty() {
            return None;
        }
        let mut sorted = samples.clone();
        sorted.sort_by(f64::total_cmp);
        let median = sorted[sorted.len() / 2];
        let worst = *sorted.last()?;
        Some((median, worst, sorted.len()))
    }
}

/// Milliseconds on the browser's monotonic clock.
fn now() -> Option<f64> {
    Some(web_sys::window()?.performance()?.now())
}
