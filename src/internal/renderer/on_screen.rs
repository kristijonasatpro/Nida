//! How evenly a window's frames reached the screen, from Metal's own report
//! of when each was shown (`MTLDrawable.presentedTime`, read through the
//! vendored wgpu-hal's `Surface::take_presented_times`).
//!
//! The frame loop's own timings say when a frame was handed over; only this
//! says what the screen did with it — whether a slide moved evenly, which is
//! what an eye on the TV sees. A frame that stays up half a frame too long is
//! a hitch (the one before it repeated); one replaced half a frame early was
//! shown for almost nothing.

use std::collections::VecDeque;

use crate::engine::OnScreenStats;

/// On-screen intervals kept for the mean and spread.
const KEPT: usize = 300;
/// A gap this long is a pause — the window hidden, the screen asleep — not
/// a hitch.
const PAUSE: f64 = 1.0;
/// How far back the frames counted as held now go: the five seconds the
/// show's own late frames are counted over (`app::late_frames`).
pub const RECENT: std::time::Duration = std::time::Duration::from_secs(5);

/// The longest a frame stays up with nothing wrong, in seconds: a show whose
/// frames last `frame` on a screen that refreshes every `refresh` (0: not
/// known) — the whole refreshes a frame takes, and half a refresh over.
/// A show at 50 on a 60 Hz screen has every sixth frame up two refreshes,
/// by the rates alone: that is its even pace, not a frame held. One up
/// three is.
pub fn longest_even(frame: f64, refresh: f64) -> f64 {
    if refresh <= 0.0 {
        return frame * 1.5;
    }
    // (A hair under: a show at 60 on a screen at 59.94 takes one refresh.)
    let refreshes = (frame / refresh - 0.01).ceil().max(1.0);
    (refreshes + 0.5) * refresh
}

/// One window's on-screen record since it opened.
#[derive(Debug, Default)]
pub struct OnScreen {
    last: Option<f64>,
    recent: VecDeque<f64>,
    shown: u64,
    dropped: u64,
    hitches: u64,
    early: u64,
    expected: f64,
    /// When each frame held of the last [`RECENT`] was read, oldest first
    /// (see [`Self::held_frames`]).
    held: VecDeque<std::time::Instant>,
}

impl OnScreen {
    /// Take when frames reached the screen — host seconds, oldest first, 0
    /// for one never shown — for a window whose frames should each stay up
    /// `expected` seconds.
    pub fn record(&mut self, times: &[f64], expected: f64) {
        self.record_at(times, expected, std::time::Instant::now());
    }

    /// [`Self::record`], the times read at `now`.
    pub fn record_at(&mut self, times: &[f64], expected: f64, now: std::time::Instant) {
        self.take(times, expected, expected * 1.5, now);
    }

    /// [`Self::record`] for an output's window: a show whose frames last
    /// `frame` seconds, on a screen that refreshes every `refresh` (0: not
    /// known). Each frame should stay up the longer of the two; one is held
    /// that stays up longer than the two rates explain ([`longest_even`]).
    pub fn record_on_screen(
        &mut self,
        times: &[f64],
        frame: f64,
        refresh: f64,
        now: std::time::Instant,
    ) {
        self.take(times, frame.max(refresh), longest_even(frame, refresh), now);
    }

    /// The window is on another screen, or its screen at another rate: what
    /// was held on the old one is not held now, and the gap across the move
    /// is no frame's.
    pub fn screen_changed(&mut self) {
        self.held.clear();
        self.last = None;
    }

    fn take(&mut self, times: &[f64], expected: f64, longest: f64, now: std::time::Instant) {
        self.expected = expected;
        self.forget_before(now);
        for &shown in times {
            if shown <= 0.0 {
                self.dropped += 1;
                continue;
            }
            if let Some(last) = self.last {
                let gap = shown - last;
                if gap > 0.0 && gap < PAUSE {
                    if gap > longest {
                        self.held.push_back(now);
                    }
                    if gap > expected * 1.5 {
                        self.hitches += 1;
                    } else if gap < expected * 0.5 {
                        self.early += 1;
                    }
                    if self.recent.len() == KEPT {
                        self.recent.pop_front();
                    }
                    self.recent.push_back(gap);
                }
                self.last = Some(last.max(shown));
            } else {
                self.last = Some(shown);
            }
            self.shown += 1;
        }
    }

    /// Let go of the held frames read more than [`RECENT`] before `now`.
    fn forget_before(&mut self, now: std::time::Instant) {
        while self
            .held
            .front()
            .is_some_and(|at| now.saturating_duration_since(*at) > RECENT)
        {
            self.held.pop_front();
        }
    }

    /// Of the frames of the last [`RECENT`] before `now`, those that came
    /// up on the screen later than the show's rate and the screen's own
    /// explain — the frame before each held. What the show's own figures
    /// cannot say: its frames drawn, every one, and a screen still not
    /// showing them evenly (KJ's LED wall, 1 Dec 2026: 60 fps, no late
    /// frame, and 15 % of the wall's frames held, the GPU being full).
    /// Not counted: a frame never shown at all (`dropped`) — a window behind
    /// another shows none, and is not a screen that stutters.
    pub fn held_frames(&self, now: std::time::Instant) -> u32 {
        let recent = self
            .held
            .iter()
            .filter(|at| now.saturating_duration_since(**at) <= RECENT)
            .count();
        u32::try_from(recent).unwrap_or(u32::MAX)
    }

    pub fn stats(&self) -> OnScreenStats {
        self.stats_at(std::time::Instant::now())
    }

    /// [`Self::stats`] as at `now`.
    pub fn stats_at(&self, now: std::time::Instant) -> OnScreenStats {
        #[allow(clippy::cast_precision_loss)]
        let n = self.recent.len() as f64;
        let mean = if n > 0.0 {
            self.recent.iter().sum::<f64>() / n
        } else {
            0.0
        };
        let sd = if n > 0.0 {
            (self.recent.iter().map(|g| (g - mean).powi(2)).sum::<f64>() / n).sqrt()
        } else {
            0.0
        };
        #[allow(clippy::cast_possible_truncation)]
        OnScreenStats {
            shown: self.shown,
            dropped: self.dropped,
            hitches: self.hitches,
            held_frames: self.held_frames(now),
            early: self.early,
            expected_ms: (self.expected * 1000.0) as f32,
            interval_mean_ms: (mean * 1000.0) as f32,
            interval_sd_ms: (sd * 1000.0) as f32,
        }
    }
}

/// A window's frames presented and not yet reported shown: its queue of
/// frames waiting to be shown.
#[derive(Debug, Default)]
pub struct Waiting {
    presented: u64,
    reported: u64,
}

impl Waiting {
    pub fn waiting(&self) -> u64 {
        self.presented.saturating_sub(self.reported)
    }

    pub fn presented(&mut self) {
        self.presented += 1;
    }

    /// `frames` more reported shown or dropped.
    pub fn reported(&mut self, frames: usize) {
        self.reported += frames as u64;
    }
}

/// Frames presented to a window, none of them shown, for this long — and at
/// least [`UNSHOWN_FRAMES`] of them — and the screen has stopped taking the
/// window's frames.
pub const UNSHOWN_TIME: std::time::Duration = std::time::Duration::from_secs(1);
/// See [`UNSHOWN_TIME`].
pub const UNSHOWN_FRAMES: u64 = 30;

/// Notices a window whose frames macOS takes and never shows. Frames are
/// presented only while the window is visible to the app (hidden, its
/// acquire is skipped), so presents with nothing shown mean the screen has
/// stopped taking them. Seen with Stage Manager on: after an app switch an
/// output window's every frame was dropped, the window in front on its
/// screen, until the window was made again.
#[derive(Debug)]
pub struct Unshown {
    /// When a frame was last shown, or the watch began.
    since: std::time::Instant,
    /// The window's presents by then.
    presents_then: u64,
}

impl Unshown {
    /// Watching from `now`, the window having had `presents` presents.
    pub fn new(now: std::time::Instant, presents: u64) -> Self {
        Self {
            since: now,
            presents_then: presents,
        }
    }

    /// Take the on-screen times just read (`shown`, 0 for a frame never
    /// shown) and the window's presents so far. True while the window's
    /// frames go unshown (see [`UNSHOWN_TIME`]).
    pub fn note(&mut self, now: std::time::Instant, presents: u64, shown: &[f64]) -> bool {
        if shown.iter().any(|&at| at > 0.0) {
            *self = Self::new(now, presents);
            return false;
        }
        presents.saturating_sub(self.presents_then) >= UNSHOWN_FRAMES
            && now.saturating_duration_since(self.since) >= UNSHOWN_TIME
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Presents a second or more with none shown: the screen has stopped
    /// taking the window's frames. A frame shown starts the count again; a
    /// window with nothing presented (hidden) is not counted at all.
    #[test]
    fn frames_presented_for_a_second_and_never_shown_are_noticed() {
        let start = std::time::Instant::now();
        let at = |ms: u64| start + std::time::Duration::from_millis(ms);
        let mut watch = Unshown::new(start, 0);
        assert!(!watch.note(at(500), 30, &[0.0; 30]), "half a second");
        assert!(watch.note(at(1000), 60, &[0.0; 30]), "a second, 60 frames");
        assert!(!watch.note(at(1100), 66, &[0.0, 42.0]), "one shown");
        assert!(
            !watch.note(at(2200), 66, &[]),
            "a second with nothing presented"
        );
        assert!(
            !watch.note(at(2300), 90, &[0.0; 24]),
            "24 unshown since the last shown"
        );
        assert!(
            watch.note(at(2400), 96, &[0.0; 6]),
            "30 unshown over a second"
        );
    }

    #[test]
    fn frames_wait_from_their_present_until_they_are_reported() {
        let mut queue = Waiting::default();
        queue.presented();
        queue.presented();
        queue.presented();
        assert_eq!(queue.waiting(), 3);
        queue.reported(2);
        assert_eq!(queue.waiting(), 1);
        queue.reported(5);
        assert_eq!(queue.waiting(), 0, "never below none");
    }

    const FRAME: f64 = 1.0 / 60.0;

    /// Times `gaps` frames apart, starting at 100 s.
    fn shown_at(gaps: &[f64]) -> Vec<f64> {
        let mut t = 100.0;
        let mut times = vec![t];
        for g in gaps {
            t += g * FRAME;
            times.push(t);
        }
        times
    }

    #[test]
    fn an_even_output_has_no_hitches() {
        let mut on = OnScreen::default();
        on.record(&shown_at(&[1.0; 59]), FRAME);
        let s = on.stats();
        assert_eq!((s.shown, s.hitches, s.early, s.dropped), (60, 0, 0, 0));
        assert!((s.interval_mean_ms - 16.667).abs() < 0.01, "{s:?}");
        assert!(s.interval_sd_ms < 0.001, "{s:?}");
    }

    /// A frame up for two (the one before it repeated) is a hitch; the one
    /// after, replaced at once, is early; one never shown is dropped.
    #[test]
    fn a_repeated_frame_is_a_hitch_and_a_frame_never_shown_is_dropped() {
        let mut on = OnScreen::default();
        let mut times = shown_at(&[1.0, 2.0, 0.25, 1.0]);
        times.insert(2, 0.0);
        on.record(&times, FRAME);
        let s = on.stats();
        assert_eq!((s.shown, s.hitches, s.early, s.dropped), (5, 1, 1, 1));
    }

    /// A frame is held when it stays up longer than the show's rate and the
    /// screen's own explain: 50 on a 60 Hz screen has frames up two
    /// refreshes by the rates alone, and none is held till one is up three;
    /// 60 on a 120 Hz screen has each up two, and one up three is held —
    /// before the hitch's half a frame over says so.
    #[test]
    fn a_frame_is_held_only_past_what_the_two_rates_explain() {
        let now = std::time::Instant::now();
        let held = |fps: f64, hz: f64, refreshes: &[f64]| {
            let mut t = 100.0;
            let mut times = vec![t];
            for r in refreshes {
                t += r / hz;
                times.push(t);
            }
            let mut on = OnScreen::default();
            on.record_on_screen(&times, 1.0 / fps, 1.0 / hz, now);
            (on.held_frames(now), on.stats_at(now).hitches)
        };
        // 50 on 60: five frames in six refreshes, for ever.
        assert_eq!(held(50.0, 60.0, &[1.0, 1.0, 1.0, 1.0, 2.0, 1.0, 1.0, 1.0, 1.0, 2.0]).0, 0);
        assert_eq!(held(50.0, 60.0, &[1.0, 2.0, 1.0, 3.0, 1.0]).0, 1, "up three");
        assert_eq!(held(60.0, 60.0, &[1.0, 1.0, 2.0, 1.0]), (1, 1));
        assert_eq!(held(60.0, 59.94, &[1.0; 30]).0, 0, "a screen a hair slower than the show");
        assert_eq!(held(60.0, 120.0, &[2.0, 2.0, 2.0, 2.0]).0, 0);
        assert_eq!(held(60.0, 120.0, &[2.0, 3.0, 1.0, 2.0]).0, 1, "up three of 120");
        assert_eq!(held(25.0, 60.0, &[2.0, 3.0, 2.0, 3.0, 2.0]).0, 0);
        assert_eq!(held(25.0, 60.0, &[2.0, 4.0, 2.0]).0, 1);
        assert_eq!(held(30.0, 60.0, &[2.0, 2.0, 3.0, 2.0]).0, 1);
        assert_eq!(held(60.0, 50.0, &[1.0; 20]).0, 0, "a slower screen shows each of its own");
        // Its refresh not known: half a frame over, as a hitch.
        let mut on = OnScreen::default();
        on.record_on_screen(&shown_at(&[1.0, 2.0, 1.0]), FRAME, 0.0, now);
        assert_eq!(on.held_frames(now), 1);
    }

    /// Moved to another screen, or its screen set to another rate, a window
    /// is held nothing of the old one — and the gap across is no frame's.
    #[test]
    fn a_window_moved_is_held_nothing_of_the_screen_it_left() {
        let now = std::time::Instant::now();
        let mut on = OnScreen::default();
        let times = shown_at(&[1.0, 3.0, 1.0]);
        on.record_on_screen(&times, FRAME, FRAME, now);
        assert_eq!(on.held_frames(now), 1);
        on.screen_changed();
        assert_eq!(on.held_frames(now), 0);
        let last = *times.last().unwrap();
        on.record_on_screen(&[last + 0.4, last + 0.4 + FRAME], FRAME, FRAME, now);
        assert_eq!(on.held_frames(now), 0, "the move's own gap");
        assert_eq!(on.stats_at(now).hitches, 1, "the count since it opened keeps the first");
    }

    /// A frame never shown is counted dropped, not held: a window behind
    /// another shows none of its frames, and its screen does not stutter.
    #[test]
    fn a_frame_never_shown_is_not_a_frame_held() {
        let now = std::time::Instant::now();
        let mut on = OnScreen::default();
        on.record_on_screen(&[0.0; 40], FRAME, FRAME, now);
        assert_eq!((on.held_frames(now), on.stats_at(now).dropped), (0, 40));
    }

    /// The frames counted as held now are the last five seconds': one read
    /// longer ago is the past's — with no frame shown since, too (a screen
    /// that left) — while the count since the window opened keeps it.
    #[test]
    fn hitches_held_as_now_are_the_last_five_seconds() {
        let start = std::time::Instant::now();
        let secs = std::time::Duration::from_secs;
        let mut on = OnScreen::default();
        let times = shown_at(&[1.0, 2.0, 1.0, 2.0, 1.0]);
        on.record_at(&times[..3], FRAME, start);
        on.record_at(&times[3..], FRAME, start + secs(3));
        assert_eq!(on.held_frames(start + secs(3)), 2);
        assert_eq!(on.held_frames(start + secs(6)), 1, "the first is over five seconds old");
        assert_eq!(on.held_frames(start + secs(9)), 0, "none shown since: none held now");
        let stats = on.stats_at(start + secs(9));
        assert_eq!((stats.hitches, stats.held_frames), (2, 0));
        // And they are let go of, not kept for ever.
        on.record_at(&[times[5] + FRAME], FRAME, start + secs(9));
        assert!(on.held.is_empty());
    }

    /// Reads come in batches: the gap across two reads counts too, and a
    /// long pause (the window hidden) is not a hitch.
    #[test]
    fn batches_join_up_and_a_pause_is_not_a_hitch() {
        let mut on = OnScreen::default();
        let times = shown_at(&[1.0, 1.0, 3.0, 1.0]);
        on.record(&times[..3], FRAME);
        on.record(&times[3..], FRAME);
        assert_eq!(on.stats().hitches, 1, "the 3-frame gap across the reads");
        let last = *times.last().unwrap();
        on.record(&[last + 5.0, last + 5.0 + FRAME], FRAME);
        assert_eq!(on.stats().hitches, 1, "a five-second pause is not counted");
    }
}
