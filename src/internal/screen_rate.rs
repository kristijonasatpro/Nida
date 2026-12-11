//! The control window's screen kept at the show's rate while Nida runs.
//!
//! A `MacBook` Pro's screen refreshes up to 120 times a second (`ProMotion`).
//! With the control window on it and a screen captured at 60 fps, macOS's
//! window server — compositing that screen twice for each show frame —
//! missed refreshes on every screen: the LED wall 8 times in 20 s, the
//! control window 21. The same screen set to 60 Hz: none, and one (a laptop,
//! 2026-10-02). Video and show apps are told to run their screens at a fixed
//! rate equal to the show's (Apple's own advice for video; Resolume's and
//! vMix's for multi-screen shows), and their users set it by hand. Nida sets
//! the control window's screen itself, for as long as it runs: an app-only
//! display configuration, which macOS undoes when Nida quits — or crashes.
//! Output screens are never switched: one feeding an LED processor or a TV
//! goes black for a moment while it changes mode, on air — so neither is the
//! control window's screen while an output window is on it too, nor one that
//! mirrors another or is mirrored (setting its mode can change the other's).
//! Only the screen set is given back its own mode: giving back every
//! screen's saved mode would undo what another app had set on an output
//! screen.
//!
//! **A screen is given back its own mode only over the mode Nida put on
//! it.** Found in any other mode, that mode is the screen's own now —
//! macOS's (it gives screens back their own as screens come and go) or one
//! picked in Displays while Nida runs — and nothing remembered from before is
//! ever put over it. Nida once remembered a screen's mode from the first
//! time it set it and gave that back whatever had been picked since: a
//! control screen at 1440p and 165 Hz, held at 60, was set by hand to 1080p
//! at 50 Hz for a 50 fps show, and went back to 165 Hz the moment the show
//! went to 50 — where the control window then showed 41 frames a second
//! (2026-12-09).
//!
//! **And a screen is changed only on what it says now.** Each change of
//! mode — to the show's rate, to another rate, back to its own — is made
//! from a reading of the screen at that look: the same screen as before
//! (its number may name another by now), no part of a mirror, no output
//! window on it, and in exactly the mode expected — read once more at the
//! moment of the change. For two seconds after a change of Nida's own the
//! screen is left alone, not read: what it says then may still be the mode
//! from before. One change a look. A mode other than Nida's counts when the
//! screen is in it at two looks running — while screens come and go a
//! screen passes through modes that are nobody's choice. Where any of this
//! does not hold, nothing is done and the screen is looked at again.

use std::time::{Duration, Instant};

/// How often the control window's screen is looked at again: it may have
/// been moved to another screen, or the show's rate changed.
const EVERY: Duration = Duration::from_secs(2);

/// How long a screen that could not be set is left alone before it is
/// tried again: its modes may change — another resolution, the lid opened.
const TRY_AGAIN: Duration = Duration::from_secs(60);

/// How long after the screen held is set again before it may be set again:
/// macOS giving it back over and over is not answered every look.
const AGAIN_AFTER: Duration = Duration::from_secs(10);

/// How long after Nida changed a screen's mode the screen is left alone,
/// neither read nor changed: what it says right after a change may still
/// be the mode from before.
const SETTLE: Duration = Duration::from_secs(2);

/// How many looks in a row a screen Nida set may not say what mode it is in
/// before it stops holding up the others.
const UNREAD_MOST: u8 = 5;

/// A screen mode: its size in points and in pixels, its refresh, Hz, macOS's
/// own number for it (two modes may differ in nothing else that is read
/// here), and whether it is one for the desktop.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Mode {
    pub width: usize,
    pub height: usize,
    pub pixel_width: usize,
    pub pixel_height: usize,
    pub refresh: f64,
    pub id: i32,
    pub desktop: bool,
}

impl Mode {
    /// The same size and sharpness as `other`.
    fn sized_as(&self, other: &Mode) -> bool {
        (self.width, self.height, self.pixel_width, self.pixel_height)
            == (other.width, other.height, other.pixel_width, other.pixel_height)
    }

    /// Whether it refreshes at the show's `fps`.
    fn at(&self, fps: u32) -> bool {
        (self.refresh - f64::from(fps)).abs() < 0.01
    }
}

/// Of `modes`, the one to set a screen showing `current` to for a show at
/// `fps`: the same size and sharpness, refreshing at exactly the show's
/// rate — one for the desktop, where the screen lists a twin that is not.
/// None when the screen already does, the show is uncapped, or the screen
/// offers no such mode. (59.94 is not 60: a frame would be shown twice every
/// 17 seconds.)
pub fn mode_for(current: &Mode, modes: &[Mode], fps: u32) -> Option<usize> {
    if fps == 0 || current.at(fps) {
        return None;
    }
    let fits = |m: &Mode| m.sized_as(current) && m.at(fps);
    modes
        .iter()
        .position(|m| fits(m) && m.desktop)
        .or_else(|| modes.iter().position(fits))
}

/// How long a show's frames stay up on a screen that refreshes `refresh`
/// times a second and is left at that rate, for a show at `fps`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Uneven {
    /// Each frame stays up a whole number of refreshes, not the same for
    /// all: `short` or `long` milliseconds, where a frame's own time lies
    /// between (16.7 or 33.3 for a 50 fps show's 20 at 60 Hz).
    Stays { short: f64, long: f64 },
    /// The screen refreshes less often than the show makes frames: only so
    /// many of them a second are shown.
    Loses { shown: f64 },
}

/// What a screen at `refresh` Hz does to a show at `fps`, where it does not
/// fit it: `None` where every frame stays up equally long — the screen
/// refreshes a whole number of times a frame, to within 1 % (59.94 for 60)
/// — or nothing is known (an uncapped show, a refresh macOS does not say).
pub fn uneven(refresh: f64, fps: u32) -> Option<Uneven> {
    let refresh = said(refresh)?;
    if fps == 0 {
        return None;
    }
    let a_frame = refresh / f64::from(fps);
    let whole = a_frame.round();
    if whole >= 1.0 && (a_frame - whole).abs() <= 0.01 * whole {
        return None;
    }
    if a_frame < 1.0 {
        return Some(Uneven::Loses { shown: refresh });
    }
    Some(Uneven::Stays {
        short: a_frame.floor() * 1000.0 / refresh,
        long: a_frame.ceil() * 1000.0 / refresh,
    })
}

/// How uneven a show's frames are on a screen left at `refresh` Hz: how far
/// from a frame's own time each stays up, milliseconds, as a root mean
/// square over the frames — 0 where the screen refreshes a whole number of
/// times a frame, 6.7 for 50 fps at 60 Hz, 2.3 at 144. None where it cannot
/// be said, or the screen is slower than the show.
pub fn unevenness(refresh: f64, fps: u32) -> Option<f64> {
    match uneven(refresh, fps) {
        None => said(refresh).filter(|_| fps > 0).map(|_| 0.0),
        Some(Uneven::Loses { .. }) => None,
        Some(Uneven::Stays { short, long }) => {
            let own = 1000.0 / f64::from(fps);
            // The share of frames up the longer time: what the two times
            // must average to — a frame's own.
            let longer = (own - short) / (long - short);
            Some(((1.0 - longer) * (short - own).powi(2) + longer * (long - own).powi(2)).sqrt())
        }
    }
}

/// What [`ScreenRate::keep`] did, for the log and the operator.
#[derive(Debug, Clone, PartialEq)]
pub enum Kept {
    /// The screen was set to the show's rate, from the refresh of its own
    /// mode.
    Set { display: u32, from: f64, to: f64 },
    /// The screen held was found in another mode than Nida put on it — at
    /// `found` Hz — and set to the show's rate again from that one, which is
    /// what it is given back: macOS gives screens back their own mode as
    /// the screens change (one plugged in or out), or it was picked in
    /// Displays.
    SetAgain { display: u32, found: f64, to: f64 },
    /// The screen was given back its own mode — at `rate` Hz, when that is
    /// known.
    GivenBack { display: u32, rate: Option<f64> },
    /// The screen Nida had set was found in another mode than Nida put on
    /// it — at `found` Hz — and is left in it: nothing of Nida's is on it to
    /// give back.
    Left { display: u32, found: f64 },
    /// The screen has no mode of its size at the show's rate and is left
    /// at `refresh` Hz, where the show's frames stay up unevenly (`what`).
    /// `at_another_size`: the size, in points, of a mode it does have at
    /// the show's rate — the largest. `better`: the rate of its size at
    /// which the frames would be clearly more even, if it has one (144 Hz
    /// for a 50 fps show on a screen at 60 that offers 120, 144 and 165).
    /// Said once a screen and show rate.
    DoesNotFit {
        display: u32,
        refresh: f64,
        fps: u32,
        what: Uneven,
        at_another_size: Option<(usize, usize)>,
        better: Option<f64>,
    },
}

/// Which screen a display number names now: its maker, model, serial and
/// unit numbers. macOS hands the numbers out anew as screens come and go.
type Who = [u32; 4];

/// What a display number names now.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Named {
    /// This screen.
    Screen(Who),
    /// A screen that does not say which it is (macOS has no model or serial
    /// number for it at this moment: no monitor is there).
    Unknown,
    /// No screen.
    Nothing,
}

/// Something seen at a look that counts once it is seen again at the look
/// after, a couple of seconds on: when it was first seen, and the look it
/// was last seen at. A look that does not see it — skipped, or the screen
/// not read — breaks the run; so do two looks made in one moment (a new
/// show rate is looked at at once).
#[derive(Debug, Clone, Copy, PartialEq)]
struct Sighting<T> {
    what: T,
    first: Instant,
    look: u64,
}

/// Note `what` seen at look number `look`, at `now`: whether it has now
/// been seen at looks running for [`EVERY`] or longer.
fn seen_again<T: PartialEq + Copy>(sighting: &mut Option<Sighting<T>>, what: T, look: u64, now: Instant) -> bool {
    match sighting {
        Some(seen) if seen.what == what && seen.look + 1 >= look => {
            seen.look = look;
            now >= seen.first + EVERY
        }
        _ => {
            *sighting = Some(Sighting { what, first: now, look });
            false
        }
    }
}

/// Why a screen was not put in a mode.
#[derive(Debug, Clone, PartialEq)]
pub enum Refusal {
    /// It is not as it was read a moment ago — another screen, part of a
    /// mirror, in another mode: nothing was changed, and nothing is known
    /// against trying when it is read again.
    Changed,
    /// The screen, or macOS, would not have it.
    Refused(String),
}

/// What a display number names.
type ScreenOf = fn(u32) -> Named;

/// The mode a screen is in now, if it can be read.
type CurrentMode = fn(u32) -> Option<Mode>;

/// The modes a screen offers now.
type Modes = fn(u32) -> Vec<Mode>;

/// Puts the screen `Who` — under that number still, alone, and in the first
/// mode, at the moment of the change — in the second mode, one it offers
/// now; for as long as Nida runs.
type Apply = fn(u32, &Who, &Mode, &Mode) -> Result<(), Refusal>;

/// Whether a screen mirrors another, or is mirrored.
type Mirrored = fn(u32) -> bool;

/// What Nida put on a screen, and what the screen gets back.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Record {
    display: u32,
    /// The screen that number named when it was set.
    who: Who,
    /// The show's rate it was set for.
    fps: u32,
    /// The mode the screen was in when Nida set it: what it is given back.
    own: Mode,
    /// The mode Nida put on it. Found in any other, the screen is no longer
    /// Nida's to give back (see the module doc).
    installed: Mode,
    /// The other mode the screen is being found in: it counts when the
    /// screen is still in it at the look after.
    seen_off: Option<Sighting<Mode>>,
    /// When it was last set again (see [`AGAIN_AFTER`]).
    again_at: Option<Instant>,
    /// Looks in a row at which the screen did not say its mode (see
    /// [`UNREAD_MOST`]).
    unread: u8,
}

/// What a screen Nida set says of itself at a look.
enum Seen {
    /// The number names no screen, or another: what Nida put on that screen
    /// went with it.
    Gone,
    /// Not to be read or changed now: changed by Nida a moment ago, an
    /// output window on it, or part of a mirror.
    NotNow,
    /// It does not say which screen it is, or what mode it is in.
    Unread,
    /// In the mode Nida put on it.
    Nidas(Mode),
    /// In another mode — and whether it was in that one at the look before
    /// too.
    Other(Mode, bool),
}

/// What became of a record that is not wanted any more.
enum Released {
    /// Given back its own mode.
    GivenBack(Kept),
    /// Nothing of Nida's is on the screen any more.
    Retired(Option<Kept>),
    /// It waits as it is, and nothing else is set meanwhile.
    Waits(Record),
    /// It cannot be given back for now — it does not answer, or does not
    /// offer its own mode: kept for when it can, and holds nothing else up.
    Parked(Record),
}

/// Keeps the control window's screen at the show's rate (see the module
/// doc), looking again every couple of seconds.
#[derive(Debug)]
pub struct ScreenRate {
    /// The screens Nida has put a mode on, one record a screen: the one
    /// wanted now at the show's rate is the screen held; any other is given
    /// back its own mode as soon as it can be.
    records: Vec<Record>,
    /// Screens and rates tried that could not be set, and when: not tried
    /// again for [`TRY_AGAIN`].
    tried: Vec<(u32, u32, Instant)>,
    /// The screens said not to fit a show rate ([`Kept::DoesNotFit`]), with
    /// the refresh they were at: each is said once, not at every try.
    told: Vec<(Who, u32, i32)>,
    checked: Option<Instant>,
    /// The show's rate as last looked at for: a new one is looked at at
    /// once, not at the next couple of seconds' look.
    asked_fps: Option<u32>,
    /// The screens Nida changed a moment ago, and until when each is left
    /// alone (see [`SETTLE`]).
    settling: Vec<(u32, Instant)>,
    /// How many looks have been made.
    look: u64,
    /// The screen the control window is on, as it is acted on: the one it
    /// was found on at two looks running. Dragged across the edge of a
    /// screen and back, a window is on one screen at one look and on the
    /// other at the next — and its first screen was given back its own mode
    /// and set again, look after look.
    control_on: Option<u32>,
    /// The other screen the control window is being found on.
    moving_to: Option<Sighting<Option<u32>>>,
    /// The time — but for tests, which have their own.
    clock: fn() -> Instant,
    /// macOS's side — but for tests, which must not change the screens of
    /// the machine they run on.
    screen_of: ScreenOf,
    current_mode: CurrentMode,
    modes: Modes,
    apply: Apply,
    mirrored: Mirrored,
}

impl Default for ScreenRate {
    fn default() -> Self {
        Self {
            records: Vec::new(),
            tried: Vec::new(),
            told: Vec::new(),
            checked: None,
            asked_fps: None,
            settling: Vec::new(),
            look: 0,
            control_on: None,
            moving_to: None,
            clock: Instant::now,
            screen_of,
            current_mode,
            modes,
            apply,
            mirrored,
        }
    }
}

/// A refresh as it is said: macOS says 0 for one it cannot tell.
fn said(refresh: f64) -> Option<f64> {
    Some(refresh).filter(|hz| hz.is_finite() && *hz > 0.0)
}

impl ScreenRate {
    /// With the control window on the screen `display` says, output windows
    /// on the screens `outputs` says — as they are now; `None` while one's
    /// screen is not known — and the show at `fps`: set the control window's
    /// screen to the show's rate (`on`) unless an output window is on it too
    /// or it is part of a mirror, or give it back its own mode. Looks every
    /// couple of seconds at most — `display` and `outputs` are asked only
    /// then — changes nothing while an output window's screen is not known,
    /// follows the control window to another screen once it has been on it
    /// for two looks, and changes one screen's mode a look at most; what it
    /// did, if anything.
    pub fn keep(
        &mut self,
        display: impl FnOnce() -> Option<u32>,
        outputs: impl FnOnce() -> Option<Vec<u32>>,
        fps: u32,
        on: bool,
    ) -> Option<Kept> {
        let now = (self.clock)();
        let new_rate = self.asked_fps.replace(fps) != Some(fps);
        if !new_rate && self.checked.is_some_and(|at| now < at + EVERY) {
            return None;
        }
        self.checked = Some(now);
        self.look += 1;
        self.tried.retain(|&(_, _, at)| now < at + TRY_AGAIN);
        self.settling.retain(|&(_, until)| now < until);
        // The screen the control window is on — once it has been on it for
        // two looks; till then, the one it was on before. (Followed whether
        // the setting is on or not: turned on, it is known.)
        let on_now = display();
        if on_now == self.control_on {
            self.moving_to = None;
        } else if seen_again(&mut self.moving_to, on_now, self.look, now) {
            self.control_on = on_now;
            self.moving_to = None;
        }
        // On its way to another screen: nothing is begun on, or changed
        // about, the one it is leaving — which stays as it is meanwhile.
        let moving = on_now != self.control_on;
        let asked = on && fps > 0;
        if !asked && self.records.is_empty() {
            return None;
        }
        // Where every output window is now: nothing is changed while one's
        // screen is not known.
        let outputs = outputs()?;
        // (A screen Nida changed a moment ago is not asked anything, whether
        // it is part of a mirror either: it is not changed this look.)
        let (mirrored, settling) = (self.mirrored, &self.settling);
        let wanted = asked
            .then_some(self.control_on)
            .flatten()
            .filter(|d| !outputs.contains(d) && (settling.iter().any(|&(s, _)| s == *d) || !mirrored(*d)))
            .map(|d| (d, fps));
        // First, every screen Nida set that is not the one wanted now: back
        // to its own mode — tried again at the next look where that cannot
        // be yet, and nothing else changed meanwhile. Not while an output
        // window is on it, or it is part of a mirror: giving it back would
        // change the mode of a screen showing an output, on air; it waits at
        // the show's rate until the output has gone.
        let mut done = None;
        let mut waits = false;
        let mut at = 0;
        while at < self.records.len() {
            let record = self.records[at];
            if wanted.is_some_and(|(display, _)| display == record.display) {
                at += 1;
                continue;
            }
            match self.release(record, &outputs, now) {
                Released::GivenBack(kept) => {
                    // One change a look: the rest at the next.
                    self.records.remove(at);
                    return Some(kept);
                }
                Released::Retired(kept) => {
                    done = kept.or(done);
                    self.records.remove(at);
                }
                Released::Waits(record) => {
                    waits = true;
                    self.records[at] = record;
                    at += 1;
                }
                Released::Parked(record) => {
                    self.records[at] = record;
                    at += 1;
                }
            }
        }
        let Some((display, fps)) = wanted else {
            return done;
        };
        if waits || moving {
            return done;
        }
        match self.records.iter().position(|record| record.display == display) {
            Some(at) if self.records[at].fps == fps => self.keep_held(at, &outputs, now).or(done),
            Some(at) => self.move_to_rate(at, fps, &outputs, now).or(done),
            None => self.set_afresh(display, fps, now, done.is_some()).or(done),
        }
    }

    /// What the screen of `record` says of itself now.
    fn see(&mut self, record: &mut Record, outputs: &[u32], now: Instant) -> Seen {
        let display = record.display;
        // Changed by Nida a moment ago: asked nothing — what it says of
        // itself now, which screen it is even, may be of the change.
        if self.settling.iter().any(|&(d, until)| d == display && now < until) {
            return Seen::NotNow;
        }
        match (self.screen_of)(display) {
            Named::Screen(who) if who == record.who => {}
            // It does not say which screen it is: as one that does not say
            // its mode — left as it is, and after some looks of it holding
            // nothing else up.
            Named::Unknown => return Self::unanswered(record),
            Named::Screen(_) | Named::Nothing => {
                log::info!(
                    "Display {display} is not the screen Nida set any more: nothing of Nida's is on \
                     it (macOS gives a screen that comes back its own mode)"
                );
                return Seen::Gone;
            }
        }
        if outputs.contains(&display) || (self.mirrored)(display) {
            return Seen::NotNow;
        }
        let Some(found) = (self.current_mode)(display) else {
            return Self::unanswered(record);
        };
        record.unread = 0;
        if found == record.installed {
            record.seen_off = None;
            return Seen::Nidas(found);
        }
        let before = seen_again(&mut record.seen_off, found, self.look, now);
        Seen::Other(found, before)
    }

    /// The screen of `record` did not say which it is, or its mode: one look
    /// more of that.
    fn unanswered(record: &mut Record) -> Seen {
        record.unread = record.unread.saturating_add(1);
        if record.unread == UNREAD_MOST {
            log::info!(
                "Screen {} has not said which it is, or what mode it is in, for {UNREAD_MOST} looks: it \
                 holds no other screen up any more, and is given back its own mode when it answers",
                record.display
            );
        }
        Seen::Unread
    }

    /// Put the screen `who` under `display` in `mode`, from the mode `from`
    /// it was read in at this look — and leave it alone for a while after.
    fn put(&mut self, display: u32, who: &Who, from: &Mode, mode: &Mode) -> Result<(), Refusal> {
        (self.apply)(display, who, from, mode)?;
        self.settling.retain(|&(d, _)| d != display);
        self.settling.push((display, (self.clock)() + SETTLE));
        Ok(())
    }

    /// A screen Nida set is not wanted any more — the setting turned off,
    /// the control window on another screen: given back its own mode, if it
    /// is in the one Nida put on it.
    fn release(&mut self, mut record: Record, outputs: &[u32], now: Instant) -> Released {
        let display = record.display;
        match self.see(&mut record, outputs, now) {
            Seen::Gone => Released::Retired(None),
            Seen::Unread if record.unread >= UNREAD_MOST => Released::Parked(record),
            // In another mode at two looks running: its own now, whoever
            // chose it. Nothing is put over it.
            Seen::Other(found, true) => Released::Retired(Some(Kept::Left { display, found: found.refresh })),
            Seen::NotNow | Seen::Unread | Seen::Other(_, false) => Released::Waits(record),
            Seen::Nidas(found) => match self.give_back(&record, &found) {
                Some(Ok(kept)) => Released::GivenBack(kept),
                Some(Err(())) => Released::Waits(record),
                None => Released::Parked(record),
            },
        }
    }

    /// Give the screen of `record`, read in Nida's mode `found`, back its
    /// own: done; or not — changed meanwhile or refused, to be tried at the
    /// next look; or `None` where the screen does not offer its own mode now
    /// (the screen behind the plug tells of other modes): nothing to try
    /// until it does.
    fn give_back(&mut self, record: &Record, found: &Mode) -> Option<Result<Kept, ()>> {
        let display = record.display;
        if !(self.modes)(display).contains(&record.own) {
            return None;
        }
        Some(match self.put(display, &record.who, found, &record.own) {
            Ok(()) => Ok(Kept::GivenBack { display, rate: said(record.own.refresh) }),
            Err(Refusal::Changed) => Err(()),
            Err(Refusal::Refused(e)) => {
                log::warn!("Screen {display} not given back its own mode: {e}");
                Err(())
            }
        })
    }

    /// The screen held is still the one wanted, at the rate wanted: left
    /// alone while it is in the mode Nida put on it. Found in another at two
    /// looks running — and not within [`AGAIN_AFTER`] of the last time —
    /// that mode is its own from now on: it is set to the show's rate from
    /// there (the size picked is kept), or, where that mode is at the rate
    /// already or has none at it beside it, left in it and let go of.
    fn keep_held(&mut self, at: usize, outputs: &[u32], now: Instant) -> Option<Kept> {
        let mut record = self.records[at];
        let Record { display, fps, .. } = record;
        let found = match self.see(&mut record, outputs, now) {
            Seen::Gone => {
                self.records.remove(at);
                return None;
            }
            Seen::Other(found, true) if record.again_at.is_none_or(|at| now >= at + AGAIN_AFTER) => found,
            Seen::NotNow | Seen::Unread | Seen::Nidas(_) | Seen::Other(..) => {
                self.records[at] = record;
                return None;
            }
        };
        let modes = (self.modes)(display);
        if modes.is_empty() {
            // Nothing can be told of it for now: what Nida remembers
            // stands, and it is looked at again (said once a minute).
            if !self.tried.iter().any(|&(d, f, _)| (d, f) == (display, fps)) {
                log::warn!("The control window's screen (display {display}) lists no modes");
                self.tried.push((display, fps, now));
            }
            self.records[at] = record;
            return None;
        }
        let left = Some(Kept::Left { display, found: found.refresh });
        let Some(chosen) = mode_for(&found, &modes, fps).map(|at| modes[at]) else {
            self.records.remove(at);
            if !found.at(fps) {
                self.tried.push((display, fps, now));
            }
            return left;
        };
        match self.put(display, &record.who, &found, &chosen) {
            Ok(()) => {
                self.records[at] =
                    Record { own: found, installed: chosen, seen_off: None, again_at: Some(now), ..record };
                Some(Kept::SetAgain { display, found: found.refresh, to: chosen.refresh })
            }
            Err(Refusal::Changed) => {
                // Not in that mode any more: nothing is known but that —
                // what Nida remembers stands, and it is looked at again.
                self.records[at] = Record { seen_off: None, ..record };
                None
            }
            Err(Refusal::Refused(e)) => {
                log::warn!("The control window's screen could not be set to {fps} Hz again: {e}");
                self.tried.push((display, fps, now));
                self.records.remove(at);
                left
            }
        }
    }

    /// The screen held is wanted at another rate: straight to the mode for
    /// it — one change of mode, its own kept — where it is in Nida's mode
    /// and its own has one at the new rate beside it; else given back its
    /// own (which may be at the new rate as it is).
    fn move_to_rate(&mut self, at: usize, fps: u32, outputs: &[u32], now: Instant) -> Option<Kept> {
        let mut record = self.records[at];
        let display = record.display;
        let found = match self.see(&mut record, outputs, now) {
            Seen::Gone => {
                self.records.remove(at);
                return None;
            }
            Seen::Other(found, true) => {
                self.records.remove(at);
                return Some(Kept::Left { display, found: found.refresh });
            }
            Seen::NotNow | Seen::Unread | Seen::Other(_, false) => {
                self.records[at] = record;
                return None;
            }
            Seen::Nidas(found) => found,
        };
        let modes = (self.modes)(display);
        let tried = self.tried.iter().any(|&(d, f, _)| (d, f) == (display, fps));
        if let Some(chosen) = mode_for(&record.own, &modes, fps).map(|at| modes[at]).filter(|_| !tried) {
            match self.put(display, &record.who, &found, &chosen) {
                Ok(()) => {
                    self.records[at] = Record { fps, installed: chosen, again_at: None, ..record };
                    return Some(Kept::Set { display, from: record.own.refresh, to: chosen.refresh });
                }
                Err(Refusal::Changed) => {}
                Err(Refusal::Refused(e)) => {
                    log::warn!("The control window's screen could not be set to {fps} Hz: {e}");
                    self.tried.push((display, fps, now));
                }
            }
            // One try a look: given back at the next, if it cannot be set.
            self.records[at] = record;
            return None;
        }
        if let Some(Ok(kept)) = self.give_back(&record, &found) {
            self.records.remove(at);
            return Some(kept);
        }
        self.records[at] = record;
        None
    }

    /// A screen Nida has nothing on is wanted at the show's rate: set to it
    /// from the mode it is in, which is what it is given back.
    ///
    /// `said_already`: this look has something else to say (a screen left
    /// or given back). A screen that only does not fit is then said at the
    /// next look — not instead of it, and not a minute on.
    fn set_afresh(&mut self, display: u32, fps: u32, now: Instant, said_already: bool) -> Option<Kept> {
        if self.tried.iter().any(|&(d, f, _)| (d, f) == (display, fps)) {
            return None;
        }
        // Changed by Nida a moment ago (given back, most likely): at the
        // next look.
        if self.settling.iter().any(|&(d, until)| d == display && now < until) {
            return None;
        }
        let read = match (self.screen_of)(display) {
            Named::Screen(who) => (self.current_mode)(display).map(|current| (who, current)),
            Named::Unknown | Named::Nothing => None,
        };
        let Some((who, current)) = read else {
            log::warn!("The control window's screen (display {display}) does not say what it is, or its mode");
            self.tried.push((display, fps, now));
            return None;
        };
        let modes = (self.modes)(display);
        if modes.is_empty() {
            log::warn!("The control window's screen (display {display}) lists no modes");
            self.tried.push((display, fps, now));
            return None;
        }
        let Some(chosen) = mode_for(&current, &modes, fps).map(|at| modes[at]) else {
            // Nothing to give back later. A screen with no mode at the
            // show's rate is left alone a while; one already at it — left
            // so by a Nida just quit, say — is looked at again next time,
            // for macOS may give it back its own mode.
            if !current.at(fps) {
                if said_already && uneven(current.refresh, fps).is_some() {
                    return None;
                }
                self.tried.push((display, fps, now));
                return self.does_not_fit(display, who, &current, &modes, fps);
            }
            return None;
        };
        match self.put(display, &who, &current, &chosen) {
            Ok(()) => {
                self.records.push(Record {
                    display,
                    who,
                    fps,
                    own: current,
                    installed: chosen,
                    seen_off: None,
                    again_at: None,
                    unread: 0,
                });
                Some(Kept::Set { display, from: current.refresh, to: chosen.refresh })
            }
            Err(Refusal::Changed) => None,
            Err(Refusal::Refused(e)) => {
                log::warn!("The control window's screen could not be set to {fps} Hz: {e}");
                self.tried.push((display, fps, now));
                None
            }
        }
    }
}

impl ScreenRate {
    /// The screen `who`, in `current` and with no mode of that size at the
    /// show's rate: what it does to the show's frames, said once for the
    /// screen, the rate and the mode it is in — nothing where the frames
    /// stay up evenly all the same (a 100 Hz screen and a 50 fps show).
    fn does_not_fit(
        &mut self,
        display: u32,
        who: Who,
        current: &Mode,
        modes: &[Mode],
        fps: u32,
    ) -> Option<Kept> {
        let what = uneven(current.refresh, fps)?;
        let said = (who, fps, current.id);
        if self.told.contains(&said) {
            return None;
        }
        self.told.push(said);
        let at_another_size = modes
            .iter()
            .filter(|m| m.desktop && m.at(fps) && !m.sized_as(current))
            .max_by_key(|m| m.pixel_width * m.pixel_height)
            .map(|m| (m.width, m.height));
        // The rate of its size that fits the show best — named where it is
        // clearly better than the one the screen is at (under 0.6 of its
        // unevenness).
        let now = unevenness(current.refresh, fps);
        let better = modes
            .iter()
            .filter(|m| m.desktop && m.sized_as(current) && (m.refresh - current.refresh).abs() > 0.01)
            .filter_map(|m| Some((unevenness(m.refresh, fps)?, m.refresh)))
            // Of two as even (119.88 and 120 Hz for 60: both within the
            // 1 % that counts as whole), the one nearer a whole number of
            // refreshes a frame.
            .min_by(|a, b| {
                let off = |hz: f64| {
                    let a_frame = hz / f64::from(fps);
                    (a_frame - a_frame.round()).abs()
                };
                a.0.total_cmp(&b.0).then(off(a.1).total_cmp(&off(b.1)))
            })
            .filter(|(score, _)| now.is_none_or(|now| *score < 0.6 * now))
            .map(|(_, refresh)| refresh);
        Some(Kept::DoesNotFit {
            display,
            refresh: current.refresh,
            fps,
            what,
            at_another_size,
            better,
        })
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use super::{Mode, Named, Refusal, Who};
    use objc2_core_foundation::{CFArray, CFBoolean, CFDictionary, CFRetained, CFString, CFType};
    use objc2_core_graphics::{
        kCGDisplayShowDuplicateLowResolutionModes, CGBeginDisplayConfiguration, CGCancelDisplayConfiguration,
        CGCompleteDisplayConfiguration, CGConfigureDisplayWithDisplayMode, CGConfigureOption,
        CGDisplayConfigRef, CGDisplayCopyAllDisplayModes, CGDisplayCopyDisplayMode, CGDisplayIsInMirrorSet,
        CGDisplayIsOnline, CGDisplayMode, CGDisplayModelNumber, CGDisplaySerialNumber, CGDisplayUnitNumber,
        CGDisplayVendorNumber,
    };

    fn describe(mode: &CGDisplayMode) -> Mode {
        Mode {
            width: CGDisplayMode::width(Some(mode)),
            height: CGDisplayMode::height(Some(mode)),
            pixel_width: CGDisplayMode::pixel_width(Some(mode)),
            pixel_height: CGDisplayMode::pixel_height(Some(mode)),
            refresh: CGDisplayMode::refresh_rate(Some(mode)),
            id: CGDisplayMode::io_display_mode_id(Some(mode)),
            desktop: CGDisplayMode::is_usable_for_desktop_gui(Some(mode)),
        }
    }

    /// The modes `display` lists now.
    fn listed(display: u32) -> Vec<CFRetained<CGDisplayMode>> {
        // Retina modes are listed as duplicates of their low-resolution
        // twins: asked for, so the screen keeps its sharpness.
        // SAFETY: CoreGraphics' own key, with the boolean it takes.
        let key: &CFString = unsafe { kCGDisplayShowDuplicateLowResolutionModes };
        let value: &CFType = CFBoolean::new(true).as_ref();
        let options = CFDictionary::from_slices(&[key], &[value]);
        // SAFETY: a display id and a dictionary of the options CoreGraphics takes.
        let Some(modes) = (unsafe { CGDisplayCopyAllDisplayModes(display, Some(options.as_opaque())) }) else {
            return Vec::new();
        };
        // SAFETY: CoreGraphics lists display modes.
        let modes: &CFArray<CGDisplayMode> = unsafe { modes.cast_unchecked() };
        modes.iter().collect()
    }

    /// What macOS says for a model or serial number when no monitor is
    /// there.
    const NO_MONITOR: u32 = 0xFFFF_FFFF;

    /// (A maker macOS cannot tell — `'unkn'` — is a maker all the same: a
    /// Mac mini's own display when no monitor is plugged in says `'unkn'`
    /// and model `'virt'`, and screens with a poor EDID say it too. Taken
    /// for "does not say which screen it is", such a screen was never set
    /// at all — found on the build machine, 2026-12-09.)
    pub(super) fn screen_of(display: u32) -> Named {
        if !CGDisplayIsOnline(display) {
            return Named::Nothing;
        }
        let (model, serial) = (CGDisplayModelNumber(display), CGDisplaySerialNumber(display));
        if model == NO_MONITOR || serial == NO_MONITOR {
            return Named::Unknown;
        }
        Named::Screen([CGDisplayVendorNumber(display), model, serial, CGDisplayUnitNumber(display)])
    }

    pub(super) fn current_mode(display: u32) -> Option<Mode> {
        CGDisplayCopyDisplayMode(display).map(|mode| describe(&mode))
    }

    pub(super) fn modes(display: u32) -> Vec<Mode> {
        listed(display).iter().map(|mode| describe(mode)).collect()
    }

    pub(super) fn mirrored(display: u32) -> bool {
        CGDisplayIsInMirrorSet(display)
    }

    /// Put the screen `who` under `display` in `mode` — one it lists now —
    /// for as long as Nida runs; not if, at this moment, the number names
    /// another screen, the screen is part of a mirror, or it is not in
    /// `from`.
    pub(super) fn apply(display: u32, who: &Who, from: &Mode, mode: &Mode) -> Result<(), Refusal> {
        // It was among the modes listed a moment ago: not listed now, the
        // screen is not as it was read.
        let offered = || listed(display).into_iter().find(|offered| describe(offered) == *mode);
        // This screen still, alone, in the mode it was read in at this look,
        // and offering the mode asked for: read at this moment.
        let as_read = || {
            screen_of(display) == Named::Screen(*who)
                && !mirrored(display)
                && current_mode(display).as_ref() == Some(from)
                && offered().is_some()
        };
        // A change that macOS would not make is a refusal only if the screen
        // is as it was read: it may be the screen that changed under it.
        let refused = |what: String| if as_read() { Refusal::Refused(what) } else { Refusal::Changed };
        // It was among the modes listed a moment ago: not listed now, the
        // screen is not as it was read.
        let Some(target) = offered() else {
            return Err(Refusal::Changed);
        };
        let mut config: CGDisplayConfigRef = std::ptr::null_mut();
        // SAFETY: `config` is a valid place for the configuration begun.
        if unsafe { CGBeginDisplayConfiguration(&raw mut config) }.0 != 0 {
            return Err(refused("no display configuration".into()));
        }
        // As near the change as can be: read last, right before the change
        // is made ready and made.
        if !as_read() {
            // SAFETY: the configuration begun above, not completed.
            unsafe { CGCancelDisplayConfiguration(config) };
            return Err(Refusal::Changed);
        }
        // SAFETY: the configuration just begun, a display id and one of its
        // own modes.
        let configured = unsafe { CGConfigureDisplayWithDisplayMode(config, display, Some(&target), None) };
        if configured.0 != 0 {
            // SAFETY: the configuration begun above, not completed.
            unsafe { CGCancelDisplayConfiguration(config) };
            return Err(refused(format!("the mode was refused ({})", configured.0)));
        }
        // For this app only: macOS undoes it when Nida quits, or crashes.
        // SAFETY: the configuration begun above.
        let completed = unsafe { CGCompleteDisplayConfiguration(config, CGConfigureOption::ForAppOnly) };
        if completed.0 != 0 {
            return Err(refused(format!("the change was refused ({})", completed.0)));
        }
        Ok(())
    }
}

#[cfg(target_os = "macos")]
use macos::{apply, current_mode, mirrored, modes, screen_of};

#[cfg(not(target_os = "macos"))]
fn screen_of(_display: u32) -> Named {
    Named::Nothing
}

#[cfg(not(target_os = "macos"))]
fn current_mode(_display: u32) -> Option<Mode> {
    None
}

#[cfg(not(target_os = "macos"))]
fn modes(_display: u32) -> Vec<Mode> {
    Vec::new()
}

#[cfg(not(target_os = "macos"))]
fn apply(_display: u32, _who: &Who, _from: &Mode, _mode: &Mode) -> Result<(), Refusal> {
    Err(Refusal::Refused("not on this system".into()))
}

#[cfg(not(target_os = "macos"))]
fn mirrored(_display: u32) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::{
        mode_for, uneven, unevenness, Kept, Mode, Named, Refusal, ScreenRate, Uneven, AGAIN_AFTER, EVERY, SETTLE,
        TRY_AGAIN,
    };
    use std::cell::{Cell, RefCell};
    use std::collections::{HashMap, VecDeque};
    use std::time::{Duration, Instant};

    /// A screen as the tests have it: each test runs on a thread of its
    /// own, with screens and a clock of its own.
    #[derive(Default)]
    #[allow(clippy::struct_excessive_bools)] // a fake screen's switches, each its own
    struct Screen {
        /// Which screen the number names; `None`: none is there.
        who: Option<[u32; 4]>,
        /// It does not say which screen it is.
        unnamed: bool,
        /// The mode it is in; `None`: it does not say.
        now: Option<Mode>,
        modes: Vec<Mode>,
        /// Refuses every change.
        refuses: bool,
        mirrored: bool,
        /// Part of a mirror by the moment of a change.
        mirrored_at_change: bool,
        /// The modes it offers by the moment of a change, when others.
        modes_at_change: Option<Vec<Mode>>,
        /// What it says at the next looks' readings, before `now` again.
        says_first: VecDeque<Option<Mode>>,
        /// What it says at the next readings made at the moment of a change.
        says_at_change: VecDeque<Option<Mode>>,
        /// After a change it still says the mode from before, for this long.
        slow_for: Option<Duration>,
        stale: Option<(Mode, Instant)>,
        /// Every mode put on it, in order.
        applied: Vec<Mode>,
        /// How often a look asked its mode.
        asked: usize,
    }

    impl Screen {
        /// What it says of its mode at `at`: the mode from before a change
        /// while that is still stale, else the one it is in.
        fn says(&mut self, at: Instant) -> Option<Mode> {
            match self.stale {
                Some((before, until)) if at < until => Some(before),
                _ => self.now,
            }
        }
    }

    thread_local! {
        static SCREENS: RefCell<HashMap<u32, Screen>> = RefCell::default();
        static CLOCK: Cell<Option<Instant>> = const { Cell::new(None) };
    }

    fn clock() -> Instant {
        CLOCK.with(|clock| {
            let now = clock.get().unwrap_or_else(Instant::now);
            clock.set(Some(now));
            now
        })
    }

    fn pass(time: Duration) {
        let now = clock() + time;
        CLOCK.with(|clock| clock.set(Some(now)));
    }

    fn screen<T>(display: u32, with: impl FnOnce(&mut Screen) -> T) -> T {
        SCREENS.with(|screens| with(screens.borrow_mut().entry(display).or_default()))
    }

    /// A `ScreenRate` that has found the control window on `display` for
    /// two looks already.
    fn rate_on(display: u32) -> ScreenRate {
        ScreenRate { control_on: Some(display), ..rate() }
    }

    fn rate() -> ScreenRate {
        ScreenRate {
            clock,
            screen_of: |display| {
                screen(display, |s| match s.who {
                    _ if s.unnamed => Named::Unknown,
                    Some(who) => Named::Screen(who),
                    None => Named::Nothing,
                })
            },
            current_mode: |display| {
                screen(display, |s| {
                    s.asked += 1;
                    match s.says_first.pop_front() {
                        Some(said) => said,
                        None => s.says(clock()),
                    }
                })
            },
            modes: |display| screen(display, |s| s.modes.clone()),
            apply: |display, who, from, mode| {
                screen(display, |s| {
                    if !s.modes_at_change.as_ref().unwrap_or(&s.modes).contains(mode) {
                        return Err(Refusal::Changed);
                    }
                    let says = match s.says_at_change.pop_front() {
                        Some(said) => said,
                        None => s.says(clock()),
                    };
                    let mirrored = s.mirrored || s.mirrored_at_change;
                    if s.unnamed || s.who != Some(*who) || mirrored || says != Some(*from) {
                        return Err(Refusal::Changed);
                    }
                    if s.refuses {
                        return Err(Refusal::Refused("refused".into()));
                    }
                    if let (Some(slow), Some(before)) = (s.slow_for, s.now) {
                        s.stale = Some((before, clock() + slow));
                    }
                    s.now = Some(*mode);
                    s.applied.push(*mode);
                    Ok(())
                })
            },
            mirrored: |display| screen(display, |s| s.mirrored),
            ..ScreenRate::default()
        }
    }

    /// A mode `width` points wide (16:9), sharp or not, at `refresh` Hz —
    /// its number made of the three, as macOS numbers each apart.
    #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap, clippy::cast_sign_loss)]
    fn mode(width: usize, pixel_width: usize, refresh: f64) -> Mode {
        Mode {
            width,
            height: width * 9 / 16,
            pixel_width,
            pixel_height: pixel_width * 9 / 16,
            refresh,
            id: (pixel_width * 1000 + width + refresh as usize) as i32,
            desktop: true,
        }
    }

    const P1440: usize = 2560;
    const P1080: usize = 1920;

    /// A 1440p screen in `refresh` Hz, with modes at `rates` at that size —
    /// and 1080p at 50 and 60.
    fn a_1440p_screen(display: u32, refresh: f64, rates: &[f64]) {
        screen(display, |s| {
            s.who = Some([display, 7, 7, 0]);
            s.now = Some(mode(P1440, P1440, refresh));
            s.modes = rates.iter().map(|hz| mode(P1440, P1440, *hz)).collect();
            s.modes.extend([mode(P1080, P1080, 50.0), mode(P1080, P1080, 60.0)]);
        });
    }

    fn now_of(display: u32) -> Mode {
        screen(display, |s| s.now.expect("a mode"))
    }

    fn set_to(display: u32, mode: Mode) {
        screen(display, |s| s.now = Some(mode));
    }

    fn rates_put_on(display: u32) -> Vec<f64> {
        screen(display, |s| s.applied.iter().map(|m| m.refresh).collect())
    }

    /// A look made at once, no time passed since the last.
    fn at_once(rate: &mut ScreenRate, display: Option<u32>, fps: u32, on: bool) -> Option<Kept> {
        rate.keep(|| display, || Some(Vec::new()), fps, on)
    }

    /// The next regular look, a couple of seconds after the last.
    fn look(rate: &mut ScreenRate, display: Option<u32>, fps: u32, on: bool) -> Option<Kept> {
        pass(EVERY + Duration::from_millis(100));
        at_once(rate, display, fps, on)
    }

    /// What a screen does to a show it does not fit: at 60 Hz a 50 fps
    /// show's frames stay up one refresh or two, at 165 Hz three or four; a
    /// whole number of refreshes a frame is even — 100 Hz, and 59.94 for 60;
    /// a slower screen loses frames.
    #[test]
    fn a_screen_that_does_not_fit_the_show_keeps_frames_up_unevenly() {
        let near = |a: f64, b: f64| (a - b).abs() < 0.01;
        let Some(Uneven::Stays { short, long }) = uneven(60.0, 50) else {
            panic!("60 Hz, 50 fps");
        };
        assert!(near(short, 16.67) && near(long, 33.33), "{short} {long}");
        let Some(Uneven::Stays { short, long }) = uneven(165.0, 50) else {
            panic!("165 Hz, 50 fps");
        };
        assert!(near(short, 18.18) && near(long, 24.24), "{short} {long}");
        let Some(Uneven::Stays { short, long }) = uneven(144.0, 50) else {
            panic!("144 Hz, 50 fps");
        };
        assert!(near(short, 13.89) && near(long, 20.83), "{short} {long}");
        assert_eq!(uneven(100.0, 50), None, "twice a frame");
        assert_eq!(uneven(50.0, 50), None);
        assert_eq!(uneven(59.94, 60), None, "59.94 is 60 here");
        assert_eq!(uneven(120.0, 60), None);
        assert_eq!(uneven(30.0, 50), Some(Uneven::Loses { shown: 30.0 }));
        assert_eq!(uneven(60.0, 0), None, "an uncapped show");
        assert_eq!(uneven(0.0, 50), None, "a refresh not said");
    }

    /// A screen with no mode of its size at the show's rate is left as it
    /// is — and said so once, with what it does to the frames and the size
    /// it does have the rate at; not again at the next try a minute on, but
    /// again in another mode. A screen whose refresh is a whole multiple of
    /// the show's rate is not said: its frames are even.
    #[test]
    fn a_screen_with_no_mode_at_the_shows_rate_is_said_once() {
        a_1440p_screen(8, 60.0, &[60.0, 120.0, 144.0, 165.0]);
        let mut rate = rate_on(8);
        let said = at_once(&mut rate, Some(8), 50, true);
        let Some(Kept::DoesNotFit {
            display: 8,
            refresh,
            fps: 50,
            what,
            at_another_size,
            better,
        }) = said
        else {
            panic!("{said:?}");
        };
        assert!((refresh - 60.0).abs() < 0.01);
        assert_eq!(better, Some(144.0), "of 120, 144 and 165 the most even for 50");
        assert!(matches!(what, Uneven::Stays { short, long } if short < 17.0 && long > 33.0));
        assert_eq!(at_another_size, Some((P1080, P1080 * 9 / 16)), "its 1080p has 50 Hz");
        assert_eq!(rates_put_on(8), Vec::<f64>::new(), "and nothing was changed");
        // Not at the next looks, nor when it is tried again a minute on.
        assert_eq!(look(&mut rate, Some(8), 50, true), None);
        pass(TRY_AGAIN + Duration::from_secs(1));
        assert_eq!(look(&mut rate, Some(8), 50, true), None, "said once");
        // In another mode (picked in Displays): what that one does, once.
        set_to(8, mode(P1440, P1440, 165.0));
        pass(TRY_AGAIN + Duration::from_secs(1));
        let said = look(&mut rate, Some(8), 50, true);
        assert!(
            matches!(
                said,
                Some(Kept::DoesNotFit { what: Uneven::Stays { short, long }, better: None, .. })
                    if short > 18.0 && long < 24.5
            ),
            "at 165 none of its rates is clearly better: {said:?}"
        );
        // A whole multiple: even, nothing to say.
        a_1440p_screen(9, 100.0, &[60.0, 100.0]);
        let mut rate = rate_on(9);
        assert_eq!(at_once(&mut rate, Some(9), 50, true), None);
        assert_eq!(look(&mut rate, Some(9), 50, true), None);
    }

    /// How uneven: 0 for a whole number of refreshes a frame; for 50 fps,
    /// 144 Hz is the most even of 60, 120, 144 and 165.
    #[test]
    fn unevenness_ranks_the_rates_of_a_screen() {
        let of = |hz: f64| unevenness(hz, 50).expect("said");
        assert!(of(100.0) < 1e-9 && of(50.0) < 1e-9);
        assert!((of(60.0) - 6.67).abs() < 0.05, "{}", of(60.0));
        assert!(of(144.0) < of(165.0) && of(165.0) < of(120.0) && of(120.0) < of(60.0));
        assert_eq!(unevenness(30.0, 50), None, "a slower screen");
        assert_eq!(unevenness(0.0, 50), None);
    }

    /// Of two rates as even for the show, the one named is the nearer to a
    /// whole number of refreshes a frame: 120 Hz, not 119.88, for 60 fps.
    #[test]
    fn of_two_rates_as_even_the_exact_one_is_named() {
        screen(6, |s| {
            s.who = Some([6, 7, 7, 0]);
            s.now = Some(mode(P1440, P1440, 75.0));
            s.modes = [75.0, 119.88, 120.0].iter().map(|hz| mode(P1440, P1440, *hz)).collect();
        });
        let mut rate = rate_on(6);
        let said = at_once(&mut rate, Some(6), 60, true);
        assert!(
            matches!(said, Some(Kept::DoesNotFit { better: Some(hz), .. }) if (hz - 120.0).abs() < 0.001),
            "{said:?}"
        );
    }

    /// A screen that does not fit is not said INSTEAD of a screen left: the
    /// window moves off a screen Nida had set, found in a mode picked by
    /// hand meanwhile, onto one with no mode at the show's rate — the first
    /// is said left, and the second at the look after.
    #[test]
    fn a_screen_that_does_not_fit_is_said_after_a_screen_left() {
        a_1440p_screen(1, 120.0, &[60.0, 120.0]);
        a_1440p_screen(8, 75.0, &[75.0, 165.0]);
        let mut rate = rate_on(1);
        assert!(matches!(at_once(&mut rate, Some(1), 60, true), Some(Kept::Set { display: 1, .. })));
        pass(SETTLE + Duration::from_secs(1));
        set_to(1, mode(1024, 1024, 75.0));
        let mut said = Vec::new();
        for _ in 0..8 {
            said.extend(look(&mut rate, Some(8), 60, true));
        }
        let left = said.iter().position(|kept| matches!(kept, Kept::Left { display: 1, .. }));
        let does_not_fit = said
            .iter()
            .position(|kept| matches!(kept, Kept::DoesNotFit { display: 8, fps: 60, .. }));
        assert!(
            left.is_some() && does_not_fit.is_some() && left < does_not_fit,
            "{said:?}"
        );
    }

    /// A screen that does not fit is not said INSTEAD of something else the
    /// same look has to say (a screen given back): it is said at the next
    /// look, a couple of seconds on.
    #[test]
    fn a_screen_that_does_not_fit_is_said_after_what_else_the_look_says() {
        a_1440p_screen(1, 120.0, &[60.0, 120.0]);
        a_1440p_screen(8, 75.0, &[75.0, 165.0]);
        let mut rate = rate_on(1);
        assert!(matches!(at_once(&mut rate, Some(1), 60, true), Some(Kept::Set { display: 1, .. })));
        // The window moves to screen 8, which has no 60 Hz: screen 1 is
        // given back first, alone; screen 8 is said at the look after.
        assert_eq!(look(&mut rate, Some(8), 60, true), None, "seen there once");
        let mut said = Vec::new();
        for _ in 0..4 {
            said.extend(look(&mut rate, Some(8), 60, true));
        }
        assert!(
            matches!(
                said.as_slice(),
                [Kept::GivenBack { display: 1, .. }, Kept::DoesNotFit { display: 8, fps: 60, .. }]
            ),
            "{said:?}"
        );
    }

    /// A new show rate is looked at at once, not at the next couple of
    /// seconds' look — and a screen held is put straight in the mode for it:
    /// one change of mode, not back to its own and on, its own mode kept.
    #[test]
    fn a_new_show_rate_is_looked_at_at_once() {
        a_1440p_screen(3, 120.0, &[30.0, 60.0, 120.0]);
        let mut rate = rate_on(3);
        assert_eq!(at_once(&mut rate, Some(3), 60, true), Some(Kept::Set { display: 3, from: 120.0, to: 60.0 }));
        assert_eq!(at_once(&mut rate, Some(3), 60, true), None, "looked at just now");
        pass(Duration::from_secs(1));
        assert_eq!(at_once(&mut rate, Some(3), 60, true), None, "a second later: not yet");
        pass(Duration::from_secs(4));
        assert_eq!(
            at_once(&mut rate, Some(3), 30, true),
            Some(Kept::Set { display: 3, from: 120.0, to: 30.0 }),
            "a new rate: at once"
        );
        assert_eq!(rates_put_on(3), [60.0, 30.0], "straight to the new rate's mode");
        assert_eq!(
            look(&mut rate, Some(3), 30, false),
            Some(Kept::GivenBack { display: 3, rate: Some(120.0) })
        );
        assert_eq!(now_of(3), mode(P1440, P1440, 120.0), "its own, from before the first");
    }

    /// The control window's screen is set once, left alone while nothing
    /// changes, given back when the setting is turned off; when the window
    /// moves to another screen the first is given back and, at the next
    /// look, that one set — one change a look; and a screen with no mode at
    /// the show's rate is not tried again for a minute.
    #[test]
    fn the_control_screen_is_set_once_and_given_back_when_turned_off() {
        a_1440p_screen(1, 120.0, &[60.0, 120.0]);
        a_1440p_screen(2, 120.0, &[60.0, 120.0]);
        a_1440p_screen(9, 75.0, &[75.0]);
        let mut rate = rate_on(1);
        assert_eq!(look(&mut rate, Some(1), 60, true), Some(Kept::Set { display: 1, from: 120.0, to: 60.0 }));
        assert_eq!(look(&mut rate, Some(1), 60, true), None, "left alone");
        assert_eq!(rates_put_on(1), [60.0]);
        assert_eq!(
            rate.keep(|| panic!("asked within two seconds"), || Some(Vec::new()), 60, true),
            None
        );

        assert_eq!(
            look(&mut rate, Some(1), 60, false),
            Some(Kept::GivenBack { display: 1, rate: Some(120.0) })
        );
        assert_eq!(now_of(1).refresh, 120.0);
        assert_eq!(look(&mut rate, Some(1), 60, false), None);

        assert!(matches!(look(&mut rate, Some(1), 60, true), Some(Kept::Set { .. })), "known where it is");
        assert_eq!(look(&mut rate, Some(2), 60, true), None, "on another screen at one look: not yet");
        assert_eq!(
            look(&mut rate, Some(2), 60, true),
            Some(Kept::GivenBack { display: 1, rate: Some(120.0) }),
            "on it at two: the first given back"
        );
        assert!(rates_put_on(2).is_empty(), "one change a look");
        assert!(matches!(look(&mut rate, Some(2), 60, true), Some(Kept::Set { display: 2, .. })));
        assert_eq!((now_of(1).refresh, now_of(2).refresh), (120.0, 60.0));

        assert_eq!(look(&mut rate, Some(9), 60, true), None);
        assert_eq!(
            look(&mut rate, Some(9), 60, true),
            Some(Kept::GivenBack { display: 2, rate: Some(120.0) })
        );
        assert!(
            matches!(
                look(&mut rate, Some(9), 60, true),
                Some(Kept::DoesNotFit { display: 9, fps: 60, .. })
            ),
            "9 has no mode at 60: left as it is, and said"
        );
        assert_eq!(rate.tried.len(), 1);
        // It may have a mode for the rate later: looked for after a minute.
        screen(9, |s| s.modes.push(mode(P1440, P1440, 60.0)));
        assert_eq!(look(&mut rate, Some(9), 60, true), None, "not within the minute");
        assert!(rates_put_on(9).is_empty());
        pass(TRY_AGAIN);
        assert!(matches!(look(&mut rate, Some(9), 60, true), Some(Kept::Set { display: 9, .. })));
    }

    /// Held at 60 and then asked for 50, a screen whose own rate is 50 is at
    /// it once given back: nothing more is set, and the change is said.
    #[test]
    fn a_screen_given_back_at_the_new_rate_says_so() {
        a_1440p_screen(1, 50.0, &[50.0, 60.0]);
        let mut rate = rate_on(1);
        assert_eq!(look(&mut rate, Some(1), 60, true), Some(Kept::Set { display: 1, from: 50.0, to: 60.0 }));
        assert_eq!(
            look(&mut rate, Some(1), 50, true),
            Some(Kept::GivenBack { display: 1, rate: Some(50.0) })
        );
        assert_eq!(look(&mut rate, Some(1), 50, true), None, "then left alone");
        assert_eq!(rates_put_on(1), [60.0, 50.0]);
        assert!(rate.records.is_empty());
    }

    /// A refresh macOS cannot tell — it says 0 — is left out, not said as
    /// "0 Hz".
    #[test]
    fn a_refresh_that_cannot_be_read_is_not_said() {
        a_1440p_screen(1, 0.0, &[0.0, 60.0]);
        let mut rate = rate_on(1);
        assert!(matches!(look(&mut rate, Some(1), 60, true), Some(Kept::Set { .. })));
        assert_eq!(look(&mut rate, Some(1), 60, false), Some(Kept::GivenBack { display: 1, rate: None }));
    }

    /// A control window on a screen an output window is on too leaves that
    /// screen as it is — and does not give it back its own mode while an
    /// output window that came onto it is there.
    #[test]
    fn a_screen_with_an_output_window_on_it_is_never_switched() {
        a_1440p_screen(5, 120.0, &[60.0, 120.0]);
        let mut rate = rate_on(5);
        let look = |rate: &mut ScreenRate, outputs: Option<Vec<u32>>, on: bool| {
            pass(EVERY + Duration::from_millis(100));
            rate.keep(|| Some(5), move || outputs, 60, on)
        };
        assert_eq!(look(&mut rate, Some(vec![5, 6]), true), None, "an output on it");
        assert_eq!(look(&mut rate, None, true), None, "an output's screen not known");
        assert!(rates_put_on(5).is_empty());
        assert!(matches!(look(&mut rate, Some(vec![6]), true), Some(Kept::Set { display: 5, .. })));
        assert_eq!(look(&mut rate, None, true), None, "not known: left as it is");
        assert_eq!(look(&mut rate, Some(vec![6, 5]), true), None, "an output came: not changed under it");
        // Turned off, it still waits for the output to go.
        assert_eq!(look(&mut rate, Some(vec![5]), false), None);
        assert_eq!(rates_put_on(5), [60.0], "nothing given back under an output");
        assert!(matches!(look(&mut rate, Some(vec![6]), false), Some(Kept::GivenBack { display: 5, .. })));
        assert_eq!(now_of(5).refresh, 120.0, "given back once the output left");
    }

    /// A screen that mirrors another, or is mirrored, is never set — setting
    /// its mode can change the other's, an output's perhaps — nor, held
    /// before it was, set again or given back while it is, not even if the
    /// mirror came between the look and the change; once it is not, it is
    /// given back.
    #[test]
    fn a_mirrored_screen_is_never_switched() {
        a_1440p_screen(1, 120.0, &[60.0, 120.0]);
        screen(1, |s| s.mirrored = true);
        let mut rate = rate_on(1);
        assert_eq!(look(&mut rate, Some(1), 60, true), None);
        assert!(rates_put_on(1).is_empty());
        screen(1, |s| s.mirrored = false);
        assert!(matches!(look(&mut rate, Some(1), 60, true), Some(Kept::Set { .. })));
        screen(1, |s| s.mirrored = true);
        assert_eq!(look(&mut rate, Some(1), 60, true), None, "wanted no more, and not given back");
        assert_eq!(look(&mut rate, Some(1), 60, false), None, "turned off: not while mirrored");
        assert_eq!(rates_put_on(1), [60.0]);
        // Alone at the look, part of a mirror by the moment of the change.
        screen(1, |s| (s.mirrored, s.mirrored_at_change) = (false, true));
        assert_eq!(look(&mut rate, Some(1), 60, false), None);
        assert_eq!(rates_put_on(1), [60.0]);
        screen(1, |s| s.mirrored_at_change = false);
        assert_eq!(
            look(&mut rate, Some(1), 60, false),
            Some(Kept::GivenBack { display: 1, rate: Some(120.0) }),
            "no mirror any more: given back"
        );
    }

    /// A screen held at the show's rate that macOS gives back its own mode —
    /// a screen plugged in or out — is set again once it is seen so at two
    /// looks running; while it stays in Nida's mode, it is left alone; and
    /// not set again every few seconds.
    #[test]
    fn a_screen_given_back_by_macos_is_set_again() {
        a_1440p_screen(1, 120.0, &[60.0, 120.0]);
        let mut rate = rate_on(1);
        assert!(matches!(look(&mut rate, Some(1), 60, true), Some(Kept::Set { display: 1, .. })));
        assert_eq!(look(&mut rate, Some(1), 60, true), None, "held, in Nida's mode");
        set_to(1, mode(P1440, P1440, 120.0));
        assert_eq!(look(&mut rate, Some(1), 60, true), None, "seen once: it may be passing");
        assert_eq!(
            look(&mut rate, Some(1), 60, true),
            Some(Kept::SetAgain { display: 1, found: 120.0, to: 60.0 })
        );
        assert_eq!(look(&mut rate, Some(1), 60, true), None);
        assert_eq!(rates_put_on(1), [60.0, 60.0]);
        // Given back again at once: not set again every look.
        set_to(1, mode(P1440, P1440, 120.0));
        assert_eq!(look(&mut rate, Some(1), 60, true), None);
        assert_eq!(look(&mut rate, Some(1), 60, true), None, "not again within a few seconds");
        assert_eq!(rates_put_on(1).len(), 2);
        pass(AGAIN_AFTER);
        assert!(matches!(look(&mut rate, Some(1), 60, true), Some(Kept::SetAgain { .. })), "later, yes");
    }

    /// A mode a screen only passes through is nobody's choice, and nothing
    /// is done about it — held, or about to be given back: in it at one look
    /// and back in Nida's at the next; in one mode and then another; in it,
    /// then not answering (or the outputs' screens not known), then in it
    /// again. Only the same other mode at two looks running counts.
    #[test]
    fn a_mode_only_passed_through_is_not_acted_on() {
        a_1440p_screen(1, 120.0, &[30.0, 60.0, 120.0, 144.0]);
        let mut rate = rate_on(1);
        assert!(matches!(look(&mut rate, Some(1), 60, true), Some(Kept::Set { .. })));
        let nidas = now_of(1);
        let (one, other) = (mode(P1080, P1080, 50.0), mode(P1440, P1440, 144.0));
        // There and back.
        set_to(1, one);
        assert_eq!(look(&mut rate, Some(1), 60, true), None);
        set_to(1, nidas);
        assert_eq!(look(&mut rate, Some(1), 60, true), None);
        // One, then another.
        set_to(1, one);
        assert_eq!(look(&mut rate, Some(1), 60, true), None);
        set_to(1, other);
        assert_eq!(look(&mut rate, Some(1), 60, true), None, "another mode: seen once");
        // One, a look at which it does not answer, the same again.
        set_to(1, one);
        assert_eq!(look(&mut rate, Some(1), 60, true), None);
        screen(1, |s| s.says_first.push_back(None));
        assert_eq!(look(&mut rate, Some(1), 60, true), None);
        assert_eq!(look(&mut rate, Some(1), 60, true), None, "seen once since it answered again");
        // One, a look with the outputs' screens not known, the same again.
        set_to(1, other);
        assert_eq!(look(&mut rate, Some(1), 60, true), None);
        pass(EVERY * 2);
        assert_eq!(rate.keep(|| Some(1), || None, 60, true), None);
        assert_eq!(look(&mut rate, Some(1), 60, true), None, "seen once since the outputs were known");
        assert_eq!(rates_put_on(1), [60.0], "nothing put on it through all of that");
        assert_eq!(rate.records[0].own, mode(P1440, P1440, 120.0), "its own as it was");

        // And as it is let go of. The show goes to 30 while the screen says
        // a passing mode for one look: Nida's 60 is on it all the while, and
        // must not be forgotten — nor taken for the screen's own at the
        // look after. (It was: set to 30 "from 60", and given back 60.)
        set_to(1, nidas);
        assert_eq!(look(&mut rate, Some(1), 60, true), None);
        screen(1, |s| s.says_first.push_back(Some(one)));
        assert_eq!(look(&mut rate, Some(1), 30, true), None, "a passing mode: nothing yet");
        assert_eq!(
            look(&mut rate, Some(1), 30, true),
            Some(Kept::Set { display: 1, from: 120.0, to: 30.0 }),
            "in Nida's mode still: on to 30, its own as it was"
        );
        screen(1, |s| s.says_first.push_back(Some(other)));
        assert_eq!(look(&mut rate, Some(1), 30, false), None, "a passing mode at the give-back: nothing yet");
        assert_eq!(
            look(&mut rate, Some(1), 30, false),
            Some(Kept::GivenBack { display: 1, rate: Some(120.0) })
        );
        assert_eq!(rates_put_on(1), [60.0, 30.0, 120.0]);
    }

    /// KJ's evening, 9 Dec 2026: a 1440p screen at 165 Hz held at 60 for a
    /// 60 fps show; 1080p at 50 Hz picked in Displays; the show set to 50.
    /// The mode picked is the screen's own from then on — set to the show's
    /// 60 from it (1080p kept), and what it is given back when the show
    /// goes to 50: never the 165 Hz of Nida's start.
    #[test]
    fn a_mode_picked_in_displays_is_the_one_given_back() {
        a_1440p_screen(4, 165.0, &[60.0, 120.0, 144.0, 165.0]);
        let mut rate = rate_on(4);
        assert_eq!(look(&mut rate, Some(4), 60, true), Some(Kept::Set { display: 4, from: 165.0, to: 60.0 }));
        set_to(4, mode(P1080, P1080, 50.0));
        assert_eq!(look(&mut rate, Some(4), 60, true), None);
        assert_eq!(
            look(&mut rate, Some(4), 60, true),
            Some(Kept::SetAgain { display: 4, found: 50.0, to: 60.0 })
        );
        assert_eq!(now_of(4), mode(P1080, P1080, 60.0), "the size picked, at the show's rate");
        assert_eq!(
            look(&mut rate, Some(4), 50, true),
            Some(Kept::GivenBack { display: 4, rate: Some(50.0) })
        );
        assert_eq!(now_of(4), mode(P1080, P1080, 50.0), "the mode picked");
        assert_eq!(look(&mut rate, Some(4), 50, true), None, "at the show's rate as it is");
        assert!(rate.records.is_empty());
        assert_eq!(rates_put_on(4), [60.0, 60.0, 50.0], "never back to the 165 Hz of Nida's start");
    }

    /// The same, the show set to 50 before Nida has looked at the screen
    /// again (a new rate is looked at at once): the screen is not in the
    /// mode Nida put on it, so nothing is "given back" over the one picked —
    /// seen in it at two looks, it is its own. And so with a mode picked at
    /// the very rate Nida had set.
    #[test]
    fn a_mode_picked_just_before_the_rate_changes_is_not_given_back_over() {
        for picked in [mode(P1080, P1080, 50.0), mode(P1080, P1080, 60.0)] {
            let at_fifty = picked.at(50);
            let display = if at_fifty { 4 } else { 5 };
            a_1440p_screen(display, 165.0, &[60.0, 120.0, 144.0, 165.0]);
            let mut rate = rate_on(display);
            assert!(matches!(look(&mut rate, Some(display), 60, true), Some(Kept::Set { .. })));
            pass(Duration::from_secs(5));
            set_to(display, picked);
            assert_eq!(at_once(&mut rate, Some(display), 50, true), None, "seen once");
            assert_eq!(at_once(&mut rate, Some(display), 25, true), None, "again in the same moment: once");
            assert_eq!(at_once(&mut rate, Some(display), 50, true), None);
            assert_eq!(rate.records.len(), 1, "Nida's record stands");
            assert_eq!(now_of(display), picked);
            assert_eq!(
                look(&mut rate, Some(display), 50, true),
                Some(Kept::Left { display, found: picked.refresh }),
                "its own now"
            );
            assert!(rate.records.is_empty());
            let then = look(&mut rate, Some(display), 50, true);
            if at_fifty {
                assert_eq!(then, None, "at the show's rate as picked");
                assert_eq!(now_of(display), picked);
            } else {
                // Set to the show's 50 from it, its own from now on.
                assert_eq!(then, Some(Kept::Set { display, from: 60.0, to: 50.0 }));
                assert_eq!(now_of(display), mode(P1080, P1080, 50.0));
                assert_eq!(rate.records[0].own, picked);
            }
            assert!(rates_put_on(display).iter().all(|hz| (hz - 165.0).abs() > 0.01));
        }
    }

    /// A screen held whose mode was changed under Nida to one with no mode
    /// at the show's rate beside it — or to another size at that very rate,
    /// or to a twin of Nida's mode under another number — is left as it is
    /// and no longer held: turned off later, nothing is given back over the
    /// mode picked.
    #[test]
    fn a_mode_picked_that_cannot_be_set_from_is_left_and_let_go_of() {
        a_1440p_screen(4, 165.0, &[60.0, 165.0]);
        let mut held = rate_on(4);
        assert!(matches!(look(&mut held, Some(4), 60, true), Some(Kept::Set { .. })));
        let odd = mode(1024, 1024, 75.0);
        set_to(4, odd);
        assert_eq!(look(&mut held, Some(4), 60, true), None, "seen once");
        assert_eq!(look(&mut held, Some(4), 60, true), Some(Kept::Left { display: 4, found: 75.0 }));
        assert!(held.records.is_empty(), "not held any more");
        assert_eq!(look(&mut held, Some(4), 60, true), None, "and not tried for a minute");
        assert_eq!(look(&mut held, Some(4), 60, false), None, "turned off: nothing to give back");
        assert!(
            matches!(
                look(&mut held, Some(4), 50, true),
                Some(Kept::DoesNotFit { display: 4, fps: 50, .. })
            ),
            "another rate: nothing given back first — only said not to fit"
        );
        assert_eq!(now_of(4), odd);
        assert_eq!(rates_put_on(4), [60.0], "only Nida's first set");

        // Another size at the very rate — and a twin of Nida's own mode,
        // alike in all but its number (KJ's screen lists 1920×1080 at 60 as
        // 62 and as 159): left, let go of, and watched — not shelved.
        for (display, picked) in [
            (6, mode(P1080, P1080, 60.0)),
            (7, Mode { id: 9001, ..mode(P1440, P1440, 60.0) }),
        ] {
            a_1440p_screen(display, 165.0, &[60.0, 165.0]);
            let mut held = rate_on(display);
            assert!(matches!(look(&mut held, Some(display), 60, true), Some(Kept::Set { .. })));
            set_to(display, picked);
            assert_eq!(look(&mut held, Some(display), 60, true), None);
            assert_eq!(look(&mut held, Some(display), 60, true), Some(Kept::Left { display, found: 60.0 }));
            assert!(held.tried.is_empty());
            assert_eq!(look(&mut held, Some(display), 60, false), None);
            assert_eq!(now_of(display), picked);
        }
    }

    /// A screen found already at the show's rate — a Nida just quit left it
    /// so — is not set, but looked at again: once macOS gives it back its own
    /// rate, it is set.
    #[test]
    fn a_screen_found_at_the_rate_is_watched_not_shelved() {
        a_1440p_screen(1, 60.0, &[60.0, 120.0]);
        let mut rate = rate_on(1);
        assert_eq!(look(&mut rate, Some(1), 60, true), None, "already at the rate");
        assert!(rate.tried.is_empty(), "not put aside for a minute");
        set_to(1, mode(P1440, P1440, 120.0));
        assert!(matches!(look(&mut rate, Some(1), 60, true), Some(Kept::Set { display: 1, .. })));
    }

    /// A screen that refuses another rate is given back its own mode, and
    /// the rate left a minute. One whose own mode cannot be given back is
    /// tried again at the next look, and no other screen is set meanwhile.
    /// A screen that refuses the show's rate — the first time, or set again
    /// from a mode picked — is left a minute, and not held.
    #[test]
    fn a_screen_that_refuses_is_tried_again_or_left() {
        a_1440p_screen(1, 120.0, &[30.0, 60.0, 120.0]);
        a_1440p_screen(2, 120.0, &[60.0, 120.0]);
        let mut rate = rate_on(1);
        assert!(matches!(look(&mut rate, Some(1), 60, true), Some(Kept::Set { .. })));
        // Refused another rate: a minute's rest for that rate — and, once
        // it lets itself be changed again, its own back.
        screen(1, |s| s.refuses = true);
        assert_eq!(look(&mut rate, Some(1), 30, true), None, "refused the 30");
        assert_eq!(look(&mut rate, Some(1), 30, true), None, "and its own");
        screen(1, |s| s.refuses = false);
        assert_eq!(
            look(&mut rate, Some(1), 30, true),
            Some(Kept::GivenBack { display: 1, rate: Some(120.0) })
        );
        assert_eq!(look(&mut rate, Some(1), 30, true), None, "the 30 not tried again within the minute");
        assert_eq!(rates_put_on(1), [60.0, 120.0]);

        // Held again; the window moves to 2; 1 refuses its own back: tried
        // again look after look, and 2 not set meanwhile.
        assert!(matches!(look(&mut rate, Some(1), 60, true), Some(Kept::Set { .. })));
        screen(1, |s| s.refuses = true);
        for _ in 0..4 {
            assert_eq!(look(&mut rate, Some(2), 60, true), None);
        }
        assert!(rates_put_on(2).is_empty(), "still holding screen 1: nothing else set");
        screen(1, |s| s.refuses = false);
        assert_eq!(
            look(&mut rate, Some(2), 60, true),
            Some(Kept::GivenBack { display: 1, rate: Some(120.0) })
        );

        // 2 refuses the first time: no record, a minute's rest.
        screen(2, |s| s.refuses = true);
        assert_eq!(look(&mut rate, Some(2), 60, true), None);
        assert!(rate.records.is_empty());
        screen(2, |s| s.refuses = false);
        assert_eq!(look(&mut rate, Some(2), 60, true), None, "not within the minute");
        pass(TRY_AGAIN);
        assert!(matches!(look(&mut rate, Some(2), 60, true), Some(Kept::Set { .. })));
        // Refused when set again from a mode picked: left in it, let go of.
        screen(2, |s| {
            s.now = Some(mode(P1080, P1080, 50.0));
            s.refuses = true;
        });
        assert_eq!(look(&mut rate, Some(2), 60, true), None);
        assert_eq!(look(&mut rate, Some(2), 60, true), Some(Kept::Left { display: 2, found: 50.0 }));
        assert!(rate.records.is_empty());
        assert_eq!(now_of(2), mode(P1080, P1080, 50.0));
    }

    /// A screen that does not say what mode it is in is left as it is,
    /// whatever is asked, and nothing else is set — for five looks; then it
    /// holds no other screen up, and what Nida put on it is remembered: when
    /// it answers again, still in Nida's mode, it is given back its own.
    #[test]
    fn a_screen_that_does_not_say_its_mode_is_left_then_given_back_when_it_does() {
        a_1440p_screen(1, 120.0, &[60.0, 120.0]);
        a_1440p_screen(2, 120.0, &[60.0, 120.0]);
        let mut rate = rate_on(1);
        assert!(matches!(look(&mut rate, Some(1), 60, true), Some(Kept::Set { .. })));
        let nidas = now_of(1);
        screen(1, |s| s.now = None);
        assert_eq!(look(&mut rate, Some(1), 60, true), None);
        assert_eq!(look(&mut rate, Some(2), 60, true), None, "the window moved: nothing yet");
        // It says again: all as it was.
        set_to(1, nidas);
        assert_eq!(look(&mut rate, Some(1), 60, true), None);
        assert_eq!(rate.records[0].unread, 0);
        screen(1, |s| s.now = None);
        // (The first of these finds the window on 2 for the first time: 1
        // is not asked. Then four looks at which it does not answer.)
        for nth in 0..=4 {
            assert_eq!(look(&mut rate, Some(2), 60, true), None, "look {nth}");
            assert!(rates_put_on(2).is_empty(), "look {nth}: nothing else set");
        }
        assert!(
            matches!(look(&mut rate, Some(2), 60, true), Some(Kept::Set { display: 2, .. })),
            "the fifth look without an answer: it holds the other up no more"
        );
        assert_eq!(rate.records.len(), 2, "what Nida put on it is remembered");
        assert_eq!(rates_put_on(1), [60.0], "nothing put on a screen that does not answer");
        // It answers, still in Nida's mode: given back its own.
        set_to(1, nidas);
        assert_eq!(
            look(&mut rate, Some(2), 60, true),
            Some(Kept::GivenBack { display: 1, rate: Some(120.0) })
        );
        assert_eq!(now_of(1), mode(P1440, P1440, 120.0));
        assert_eq!(rate.records.len(), 1);
    }

    /// A display number that names no screen any more, or another screen —
    /// in the very mode Nida had set, even — is never given a mode "back":
    /// what Nida put on the screen before went with it. Nor is a mode put on
    /// a screen that took the number between a look and the change. A
    /// screen that does not say which it is, is left as it is for now, what
    /// Nida remembers of it kept.
    #[test]
    fn a_number_that_names_another_screen_is_not_given_back() {
        // Another screen under the number, as it happens in the same mode.
        a_1440p_screen(1, 120.0, &[60.0, 120.0]);
        let mut rate = rate_on(1);
        assert!(matches!(look(&mut rate, Some(1), 60, true), Some(Kept::Set { .. })));
        screen(1, |s| s.who = Some([99, 9, 9, 0]));
        assert_eq!(look(&mut rate, Some(1), 60, false), None);
        assert!(rate.records.is_empty());
        assert_eq!(rates_put_on(1), [60.0], "nothing put on the screen that took its number");

        // Gone altogether.
        a_1440p_screen(2, 120.0, &[60.0, 120.0]);
        let mut rate = rate_on(2);
        assert!(matches!(look(&mut rate, Some(2), 60, true), Some(Kept::Set { .. })));
        screen(2, |s| s.who = None);
        assert_eq!(look(&mut rate, Some(2), 60, false), None);
        assert!(rate.records.is_empty());

        // The number changes hands between the look and the change.
        a_1440p_screen(3, 120.0, &[60.0, 120.0]);
        let mut rate = rate_on(3);
        assert!(matches!(look(&mut rate, Some(3), 60, true), Some(Kept::Set { .. })));
        rate.screen_of = |_| Named::Screen([3, 7, 7, 0]);
        screen(3, |s| s.who = Some([98, 9, 9, 0]));
        assert_eq!(look(&mut rate, Some(3), 60, false), None, "not the screen it was read as: nothing changed");
        assert_eq!(rates_put_on(3), [60.0]);
        assert_eq!(rate.records.len(), 1);

        // It does not say which screen it is: nothing changed, nothing
        // forgotten — and after five looks of that it holds no other screen
        // up; when it says again, it is given back.
        a_1440p_screen(4, 120.0, &[60.0, 120.0]);
        a_1440p_screen(5, 120.0, &[60.0, 120.0]);
        let mut rate = rate_on(4);
        assert!(matches!(look(&mut rate, Some(4), 60, true), Some(Kept::Set { .. })));
        screen(4, |s| s.unnamed = true);
        rate.control_on = Some(5);
        for nth in 1..=4 {
            assert_eq!(look(&mut rate, Some(5), 60, true), None, "look {nth}");
        }
        assert!(rates_put_on(5).is_empty());
        assert!(matches!(look(&mut rate, Some(5), 60, true), Some(Kept::Set { display: 5, .. })));
        assert_eq!(rate.records.len(), 2, "what Nida put on it is remembered");
        screen(4, |s| s.unnamed = false);
        assert_eq!(
            look(&mut rate, Some(5), 60, true),
            Some(Kept::GivenBack { display: 4, rate: Some(120.0) })
        );
        assert_eq!(rates_put_on(4), [60.0, 120.0]);
    }

    /// For two seconds after Nida changed a screen's mode the screen is left
    /// alone — not read (what it says then may still be the mode from
    /// before), not changed, whatever is asked; what is asked is done at the
    /// look after. Nida's own mode read late is never taken for the
    /// screen's.
    #[test]
    fn a_screen_just_changed_is_left_alone_till_it_has_settled() {
        let own = mode(P1440, P1440, 120.0);
        a_1440p_screen(1, 120.0, &[30.0, 60.0, 120.0]);
        screen(1, |s| s.slow_for = Some(SETTLE.mul_f32(0.9)));
        let mut rate = rate_on(1);
        assert_eq!(at_once(&mut rate, Some(1), 60, true), Some(Kept::Set { display: 1, from: 120.0, to: 60.0 }));
        let asked = screen(1, |s| s.asked);
        // Asked at once for 30, for its own 120, and to be let go of — and
        // it does not say which screen it is, nor that it is there, for the
        // moment of its change: nothing is asked of it, nothing forgotten.
        assert_eq!(at_once(&mut rate, Some(1), 30, true), None);
        screen(1, |s| s.unnamed = true);
        assert_eq!(at_once(&mut rate, Some(1), 120, true), None);
        let who = screen(1, |s| s.who.take());
        assert_eq!(at_once(&mut rate, Some(1), 0, true), None);
        assert_eq!(at_once(&mut rate, Some(1), 30, true), None);
        screen(1, |s| (s.who, s.unnamed) = (who, false));
        assert_eq!(screen(1, |s| s.asked), asked, "not even read");
        assert_eq!(rates_put_on(1), [60.0]);
        assert_eq!(rate.records.len(), 1, "Nida's record stands");
        // Settled: on to 30 from its own; given back at once after — no.
        assert_eq!(look(&mut rate, Some(1), 30, true), Some(Kept::Set { display: 1, from: 120.0, to: 30.0 }));
        assert_eq!(at_once(&mut rate, Some(1), 120, true), None, "just changed");
        assert_eq!(
            look(&mut rate, Some(1), 120, true),
            Some(Kept::GivenBack { display: 1, rate: Some(120.0) })
        );
        // Given back a moment ago and asked for 30 at once: not set from a
        // reading that still says Nida's 30 — at the look after, from 120.
        assert_eq!(at_once(&mut rate, Some(1), 30, true), None);
        assert!(rate.records.is_empty());
        assert_eq!(look(&mut rate, Some(1), 30, true), Some(Kept::Set { display: 1, from: 120.0, to: 30.0 }));
        assert_eq!(rate.records[0].own, own);
        assert_eq!(rates_put_on(1), [60.0, 30.0, 120.0, 30.0]);
        // Settled, and a new rate half a second after a look: at once.
        assert_eq!(look(&mut rate, Some(1), 30, true), None);
        pass(Duration::from_millis(500));
        assert_eq!(at_once(&mut rate, Some(1), 60, true), Some(Kept::Set { display: 1, from: 120.0, to: 60.0 }));
    }

    /// A screen that left the mode it was read in between the reading and
    /// the change is not changed — and nothing is forgotten for it: Nida's
    /// record stands until the screen is seen in another mode at two looks.
    #[test]
    fn a_screen_changed_between_the_look_and_the_change_is_not_changed() {
        a_1440p_screen(1, 120.0, &[30.0, 60.0, 120.0]);
        let mut rate = rate_on(1);
        assert!(matches!(look(&mut rate, Some(1), 60, true), Some(Kept::Set { .. })));
        let (nidas, picked) = (now_of(1), mode(P1080, P1080, 50.0));
        // (The first set likewise: nothing changed, and no minute's rest.)
        a_1440p_screen(8, 120.0, &[60.0, 120.0]);
        let mut first = rate_on(8);
        screen(8, |s| s.says_at_change.push_back(Some(picked)));
        assert_eq!(look(&mut first, Some(8), 60, true), None);
        assert!(first.tried.is_empty() && first.records.is_empty());
        assert!(matches!(look(&mut first, Some(8), 60, true), Some(Kept::Set { .. })));
        // Given back: read in Nida's mode, in another at the change.
        screen(1, |s| s.says_at_change.push_back(Some(picked)));
        assert_eq!(look(&mut rate, Some(1), 60, false), None);
        // To another rate, likewise — and no minute's rest for a rate that
        // was never refused.
        screen(1, |s| s.says_at_change.push_back(Some(picked)));
        assert_eq!(look(&mut rate, Some(1), 30, true), None);
        assert!(rate.tried.is_empty());
        assert_eq!(look(&mut rate, Some(1), 30, true), Some(Kept::Set { display: 1, from: 120.0, to: 30.0 }));
        // Set again from a mode picked — which it has left at the change,
        // back in Nida's: the record stands, and it is given back later.
        screen(1, |s| s.modes.push(mode(P1080, P1080, 30.0)));
        set_to(1, picked);
        assert_eq!(look(&mut rate, Some(1), 30, true), None, "seen once");
        screen(1, |s| s.says_at_change.push_back(s.applied.last().copied()));
        let nidas_30 = screen(1, |s| *s.applied.last().expect("the 30"));
        assert_eq!(look(&mut rate, Some(1), 30, true), None, "seen twice, gone at the change");
        set_to(1, nidas_30);
        assert_eq!(rate.records.len(), 1, "Nida's record stands");
        assert_eq!(look(&mut rate, Some(1), 30, true), None);
        assert_eq!(
            look(&mut rate, Some(1), 30, false),
            Some(Kept::GivenBack { display: 1, rate: Some(120.0) })
        );
        assert_eq!(rates_put_on(1), [60.0, 30.0, 120.0]);
        assert_ne!(nidas, nidas_30);
    }

    /// A screen that no longer offers its own mode — the screen behind the
    /// plug tells of other modes now — is not asked for it, and holds
    /// nothing else up; when the mode is on offer again, and Nida's is still
    /// on the screen, it is given back.
    #[test]
    fn a_screen_that_does_not_offer_its_own_mode_waits_for_it() {
        a_1440p_screen(1, 120.0, &[60.0, 120.0]);
        a_1440p_screen(2, 120.0, &[60.0, 120.0]);
        let mut rate = rate_on(1);
        assert!(matches!(look(&mut rate, Some(1), 60, true), Some(Kept::Set { .. })));
        let own = mode(P1440, P1440, 120.0);
        screen(1, |s| s.modes.retain(|m| *m != own));
        assert_eq!(look(&mut rate, Some(2), 60, true), None, "the window on 2 at one look");
        assert!(
            matches!(look(&mut rate, Some(2), 60, true), Some(Kept::Set { display: 2, .. })),
            "it holds the other up no more"
        );
        assert_eq!(rates_put_on(1), [60.0], "not asked for a mode it does not offer");
        assert_eq!(rate.records.len(), 2);
        screen(1, |s| s.modes.push(own));
        assert_eq!(
            look(&mut rate, Some(2), 60, true),
            Some(Kept::GivenBack { display: 1, rate: Some(120.0) })
        );
        assert_eq!(now_of(1), own);
    }

    /// While a screen Nida set waits to be given back — an output window on
    /// it — nothing is changed on any other: not the screen wanted set, not
    /// the screen held put to another rate.
    #[test]
    fn nothing_else_is_changed_while_a_screen_waits_to_be_given_back() {
        a_1440p_screen(1, 120.0, &[30.0, 60.0, 120.0]);
        a_1440p_screen(2, 120.0, &[60.0, 120.0]);
        let mut rate = rate_on(1);
        let look = |rate: &mut ScreenRate, display: u32, outputs: Vec<u32>, fps: u32| {
            pass(EVERY + Duration::from_millis(100));
            rate.keep(|| Some(display), move || Some(outputs), fps, true)
        };
        assert!(matches!(look(&mut rate, 1, vec![], 60), Some(Kept::Set { display: 1, .. })));
        // The control window on 2, an output window on 1.
        assert_eq!(look(&mut rate, 2, vec![1], 60), None);
        assert_eq!(look(&mut rate, 2, vec![1], 60), None);
        assert_eq!(look(&mut rate, 2, vec![1], 60), None);
        assert!(rates_put_on(2).is_empty());
        // The output gone: 1 given back, then 2 set.
        assert!(matches!(look(&mut rate, 2, vec![], 60), Some(Kept::GivenBack { display: 1, .. })));
        assert!(matches!(look(&mut rate, 2, vec![], 60), Some(Kept::Set { display: 2, .. })));
        // 2 cannot be given back for now (its own mode not on offer), the
        // control window back on 1: 1 is set, 2 remembered.
        let own = mode(P1440, P1440, 120.0);
        screen(2, |s| s.modes.retain(|m| *m != own));
        assert_eq!(look(&mut rate, 1, vec![], 60), None);
        assert!(matches!(look(&mut rate, 1, vec![], 60), Some(Kept::Set { display: 1, .. })));
        assert_eq!(rate.records.len(), 2);
        // 2 could be given back now — but an output window is on it: it
        // waits, and 1 is not put to a new rate meanwhile.
        screen(2, |s| s.modes.push(own));
        assert_eq!(look(&mut rate, 1, vec![2], 30), None);
        assert_eq!(rates_put_on(1), [60.0, 120.0, 60.0]);
        assert!(matches!(look(&mut rate, 1, vec![], 30), Some(Kept::GivenBack { display: 2, .. })));
        assert!(matches!(look(&mut rate, 1, vec![], 30), Some(Kept::Set { display: 1, to, .. }) if to == 30.0));
    }

    /// A screen wanted that is not there, does not say which it is or what
    /// mode it is in, or lists no modes, is said so and left a minute.
    #[test]
    fn a_screen_that_cannot_be_read_is_left_a_minute() {
        let mut rate = rate_on(1);
        assert_eq!(look(&mut rate, Some(1), 60, true), None, "no screen under the number");
        a_1440p_screen(2, 120.0, &[60.0, 120.0]);
        screen(2, |s| s.now = None);
        rate.control_on = Some(2);
        assert_eq!(look(&mut rate, Some(2), 60, true), None, "it does not say its mode");
        a_1440p_screen(3, 120.0, &[60.0, 120.0]);
        screen(3, |s| s.modes.clear());
        rate.control_on = Some(3);
        assert_eq!(look(&mut rate, Some(3), 60, true), None, "it lists no modes");
        a_1440p_screen(4, 120.0, &[60.0, 120.0]);
        screen(4, |s| s.unnamed = true);
        rate.control_on = Some(4);
        assert_eq!(look(&mut rate, Some(4), 60, true), None, "it does not say which screen it is");
        let tried: Vec<u32> = rate.tried.iter().map(|&(display, _, _)| display).collect();
        assert_eq!(tried, [1, 2, 3, 4]);
        a_1440p_screen(2, 120.0, &[60.0, 120.0]);
        rate.control_on = Some(2);
        assert_eq!(look(&mut rate, Some(2), 60, true), None, "not within the minute");
        pass(TRY_AGAIN);
        assert!(matches!(look(&mut rate, Some(2), 60, true), Some(Kept::Set { display: 2, .. })));
    }

    /// The control window is followed to another screen once it has been on
    /// it for two looks. Dragged over the edge of its screen and back — on
    /// the other screen at one look, on its own at the next, time after
    /// time — nothing is changed: its screen was given back its own mode and
    /// set again, look after look.
    #[test]
    fn the_control_window_is_followed_once_it_has_stayed() {
        a_1440p_screen(1, 120.0, &[60.0, 120.0]);
        a_1440p_screen(2, 120.0, &[60.0, 120.0]);
        // From the start: found on a screen at two looks, then set.
        let mut rate = rate();
        assert_eq!(look(&mut rate, Some(1), 60, true), None, "found on it once");
        assert!(matches!(look(&mut rate, Some(1), 60, true), Some(Kept::Set { display: 1, .. })));
        for _ in 0..4 {
            assert_eq!(look(&mut rate, Some(2), 60, true), None, "over the edge");
            assert_eq!(look(&mut rate, Some(1), 60, true), None, "and back");
        }
        assert_eq!((rates_put_on(1), rates_put_on(2)), (vec![60.0], vec![]));
        // On no screen for a look (between two): nothing either.
        assert_eq!(look(&mut rate, None, 60, true), None);
        assert_eq!(look(&mut rate, Some(1), 60, true), None);
        assert_eq!(rates_put_on(1), [60.0]);
        // Two looks in one moment are one.
        assert_eq!(look(&mut rate, Some(2), 60, true), None);
        rate.checked = None;
        assert_eq!(at_once(&mut rate, Some(2), 60, true), None, "not yet on 2");
        assert_eq!((rates_put_on(1), rates_put_on(2)), (vec![60.0], vec![]));
        // Stayed: the first given back, then the second set.
        assert!(matches!(look(&mut rate, Some(2), 60, true), Some(Kept::GivenBack { display: 1, .. })));
        assert!(matches!(look(&mut rate, Some(2), 60, true), Some(Kept::Set { display: 2, .. })));
        // Turned off and on again: it is known where the window is.
        assert!(matches!(look(&mut rate, Some(2), 60, false), Some(Kept::GivenBack { display: 2, .. })));
        assert!(matches!(look(&mut rate, Some(2), 60, true), Some(Kept::Set { display: 2, .. })));
        // Turned off; turned on at the very look the window is found on 1:
        // nothing is begun on 2, which it is leaving — nor is 2 put to
        // another rate while the window is on its way.
        assert!(matches!(look(&mut rate, Some(2), 60, false), Some(Kept::GivenBack { display: 2, .. })));
        assert_eq!(look(&mut rate, Some(1), 60, true), None, "leaving 2: 2 not set");
        assert!(matches!(look(&mut rate, Some(1), 60, true), Some(Kept::Set { display: 1, .. })));
        assert_eq!(look(&mut rate, Some(2), 60, true), None);
        rate.checked = None;
        assert_eq!(at_once(&mut rate, Some(2), 60, true), None);
        assert_eq!((rates_put_on(1).len(), rates_put_on(2).len()), (3, 4), "nothing more on either");
    }

    /// A mode seen on the screen held counts at two looks RUNNING: a look at
    /// which the screen was not looked at — another screen waited to be
    /// given back, or was given back (one change a look) — is no part of a
    /// run.
    #[test]
    fn a_look_that_skips_a_screen_breaks_its_run_of_sightings() {
        a_1440p_screen(1, 120.0, &[60.0, 120.0]);
        a_1440p_screen(2, 120.0, &[30.0, 60.0, 120.0]);
        let mut rate = rate_on(1);
        let look = |rate: &mut ScreenRate, outputs: Vec<u32>, fps: u32| {
            pass(EVERY + Duration::from_millis(100));
            rate.keep(|| Some(2), move || Some(outputs), fps, true)
        };
        // 1 set; its own mode off the list, the window to 2: 1 remembered,
        // 2 set — two screens with a mode of Nida's.
        assert!(matches!(rate.keep(|| Some(1), || Some(Vec::new()), 60, true), Some(Kept::Set { .. })));
        let own = mode(P1440, P1440, 120.0);
        screen(1, |s| s.modes.retain(|m| *m != own));
        assert_eq!(look(&mut rate, vec![], 60), None);
        assert!(matches!(look(&mut rate, vec![], 60), Some(Kept::Set { display: 2, .. })));
        let (nidas, passing) = (now_of(2), mode(P1080, P1080, 50.0));
        // 2 says a passing mode at one look …
        set_to(2, passing);
        assert_eq!(look(&mut rate, vec![], 60), None, "seen once");
        // … at the next, 1 can be given back and is — 2 is not looked at …
        screen(1, |s| s.modes.push(own));
        assert!(matches!(look(&mut rate, vec![], 60), Some(Kept::GivenBack { display: 1, .. })));
        // … and at the third 2 says the passing mode again: once, not twice.
        assert_eq!(look(&mut rate, vec![], 30), None, "seen once since it was looked at again");
        assert_eq!(rate.records.len(), 1, "Nida's record of 2 stands");
        set_to(2, nidas);
        assert_eq!(
            look(&mut rate, vec![], 30),
            Some(Kept::Set { display: 2, from: 120.0, to: 30.0 }),
            "in Nida's mode: on to 30, its own as it was"
        );
    }

    /// The mode chosen from a screen's list is gone from the list by the
    /// moment of the change — the screen tells of other modes now: nothing
    /// is changed, and nothing forgotten or put aside for it. The first set
    /// and a set again alike.
    #[test]
    fn a_mode_gone_from_the_list_at_the_change_changes_nothing() {
        a_1440p_screen(1, 120.0, &[60.0, 120.0]);
        let mut rate = rate_on(1);
        let fewer: Vec<Mode> = screen(1, |s| s.modes.iter().copied().filter(|m| !m.at(60)).collect());
        screen(1, |s| s.modes_at_change = Some(fewer.clone()));
        assert_eq!(look(&mut rate, Some(1), 60, true), None);
        assert!(rate.tried.is_empty() && rate.records.is_empty());
        screen(1, |s| s.modes_at_change = None);
        assert!(matches!(look(&mut rate, Some(1), 60, true), Some(Kept::Set { .. })));
        // Set again from a mode picked: the 1080p at 60 gone at the change,
        // the screen back in Nida's mode.
        let nidas = now_of(1);
        set_to(1, mode(P1080, P1080, 50.0));
        assert_eq!(look(&mut rate, Some(1), 60, true), None);
        screen(1, |s| s.modes_at_change = Some(fewer));
        assert_eq!(look(&mut rate, Some(1), 60, true), None);
        set_to(1, nidas);
        screen(1, |s| s.modes_at_change = None);
        assert_eq!(rate.records.len(), 1, "Nida's record stands");
        assert_eq!(
            look(&mut rate, Some(1), 60, false),
            Some(Kept::GivenBack { display: 1, rate: Some(120.0) })
        );
    }

    /// A `ProMotion` screen at 120 Hz with a 60 fps show is set to its 60 Hz
    /// mode of the same size and sharpness — not another size's, nor
    /// 59.94 — and of two alike, the one for the desktop.
    #[test]
    fn a_120_hz_screen_is_set_to_its_60_hz_mode_of_the_same_size() {
        let current = mode(1728, 3456, 120.0);
        let modes = [
            mode(1728, 1728, 60.0),
            mode(1512, 3024, 60.0),
            mode(1728, 3456, 59.94),
            mode(1728, 3456, 120.0),
            mode(1728, 3456, 60.0),
            mode(1728, 3456, 50.0),
        ];
        assert_eq!(mode_for(&current, &modes, 60), Some(4));
        assert_eq!(mode_for(&current, &modes, 50), Some(5));
        // (KJ's 1440p screen lists 1920×1080 at 60 twice, numbers 62 and
        // 159: the second is not for the desktop.)
        let twins = [
            Mode { id: 159, desktop: false, ..mode(1728, 3456, 60.0) },
            Mode { id: 62, ..mode(1728, 3456, 60.0) },
        ];
        assert_eq!(mode_for(&current, &twins, 60), Some(1), "the one for the desktop");
        assert_eq!(mode_for(&current, &twins[..1], 60), Some(0), "the other, where it is all there is");
    }

    /// Nothing changes when the screen already runs at the show's rate,
    /// the show is uncapped, or no mode fits.
    #[test]
    fn nothing_changes_without_a_better_mode() {
        let at_60 = mode(1728, 3456, 60.0);
        let modes = [mode(1728, 3456, 60.0), mode(1728, 3456, 120.0)];
        assert_eq!(mode_for(&at_60, &modes, 60), None, "already there");
        let at_120 = mode(1728, 3456, 120.0);
        assert_eq!(mode_for(&at_120, &modes, 0), None, "uncapped");
        assert_eq!(mode_for(&at_120, &modes, 25), None, "no 25 Hz mode");
        assert_eq!(
            mode_for(&mode(1920, 1920, 59.94), &[mode(1920, 1920, 60.0)], 60),
            Some(0),
            "59.94 to 60"
        );
    }
}
