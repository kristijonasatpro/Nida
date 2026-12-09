//! Monitor names an output can be addressed by.
//!
//! winit on macOS names a display by its EDID model number, so two identical
//! displays — a pair of Blackmagic HDMI converters, say — both come back as
//! `Monitor #0` and the second could never be chosen. Where names collide, each
//! gets its desktop position appended (`Monitor #0 @ 1920,0`). Unique names are
//! left alone, so Linux connector names (`HDMI-A-1`) and saved stages keep
//! working unchanged.
//!
//! That position is in the screen's own pixels — its place in points times
//! its scale — and two twins of different scales can stand at the same one: a
//! plain 1080p screen at -3840 points and a 4K panel shown as 1920×1080 at
//! -1920 points are both at -3840 pixels (a show's two outputs, one for each,
//! both went to the first; 2026-12-01). Twins whose positions collide too are
//! named by their place in points (`Monitor #0 @ -1920,0 pt`), where no two
//! screens stand at one. No two screens ever share a name.

use winit::monitor::MonitorHandle;

/// Every how many refreshes of a `refresh_hz` screen a frame is drawn for
/// `target_fps` — `None` when no whole number of refreshes makes that rate
/// to within 1 %: frames there cannot all stay on screen equally long.
pub(crate) fn refreshes_per_frame(refresh_hz: f64, target_fps: u32) -> Option<u32> {
    if refresh_hz <= 0.0 || target_fps == 0 {
        return None;
    }
    let target = f64::from(target_fps);
    let every = (refresh_hz / target).round().max(1.0);
    let rate = refresh_hz / every;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    ((rate - target).abs() / target <= 0.01).then_some(every as u32)
}

/// What to tell someone whose show runs at `fps` while output `output` is on
/// a screen refreshing at `hz` — `None` when the rate fits. A 50 fps show on
/// a laptop's 120 Hz screen judders whatever paces it: some frames stay two
/// refreshes, some three.
pub(crate) fn uneven_rate_warning(output: &str, hz: f64, fps: u32) -> Option<String> {
    if hz <= 0.0 || fps == 0 || refreshes_per_frame(hz, fps).is_some() {
        return None;
    }
    let show_rate = fitting_choice(hz, fps).map_or_else(String::new, |fits| {
        format!(
            ", or — where the screen's rate is fixed, as an LED processor's often is — \
             run the show at {fits} fps (Target FPS, in the top bar)"
        )
    });
    Some(format!(
        "Output '{output}' is on a {hz:.0} Hz screen: at {fps} fps its frames cannot all \
         stay up equally long, so motion judders. Set that screen to {fps} Hz or a \
         multiple (System Settings → Displays → Refresh Rate){show_rate}."
    ))
}

/// The show rate the Target FPS menu offers that fits a `hz` screen —
/// whole refreshes a frame — nearest `fps`, the higher of two as near;
/// `None` when none does (a 165 Hz screen).
fn fitting_choice(hz: f64, fps: u32) -> Option<u32> {
    crate::engine::value::render::TARGET_FPS_CHOICES
        .into_iter()
        .filter(|&choice| refreshes_per_frame(hz, choice).is_some())
        .min_by_key(|&choice| (choice.abs_diff(fps), std::cmp::Reverse(choice)))
}

/// The platform's name for a monitor.
fn base_name(monitor: &MonitorHandle) -> String {
    monitor.name().unwrap_or_else(|| "Unknown".to_string())
}

/// The position-qualified form of a name: the screen's place in its own
/// pixels.
fn placed_name(base: &str, (x, y): (i32, i32)) -> String {
    format!("{base} @ {x},{y}")
}

/// The form of a name for twins that stand at the same place in pixels: the
/// screen's place in points.
fn placed_name_in_points(base: &str, (x, y): (i32, i32)) -> String {
    format!("{base} @ {x},{y} pt")
}

fn position(monitor: &MonitorHandle) -> (i32, i32) {
    let p = monitor.position();
    (p.x, p.y)
}

/// Where a monitor stands on the desktop in points: its place in pixels by
/// its scale (winit makes the one of the other).
fn position_in_points(monitor: &MonitorHandle) -> (i32, i32) {
    in_points(position(monitor), monitor.scale_factor())
}

fn in_points((x, y): (i32, i32), scale: f64) -> (i32, i32) {
    let scale = if scale.is_finite() && scale > 0.0 { scale } else { 1.0 };
    #[allow(clippy::cast_possible_truncation)]
    let points = |pixels: i32| (f64::from(pixels) / scale).round() as i32;
    (points(x), points(y))
}

/// A monitor as its names are made of it: the platform's name, and where it
/// stands in its own pixels and in points.
#[derive(Debug, Clone, PartialEq)]
struct Described {
    base: String,
    pixels: (i32, i32),
    points: (i32, i32),
}

impl Described {
    fn of(monitor: &MonitorHandle) -> Self {
        Self {
            base: base_name(monitor),
            pixels: position(monitor),
            points: position_in_points(monitor),
        }
    }
}

/// Names for `monitors`, in order: the platform's name; the
/// position-qualified form where two or more share it; the form in points
/// where they share that too. No two are the same.
pub(crate) fn names(monitors: &[MonitorHandle]) -> Vec<String> {
    let described: Vec<Described> = monitors.iter().map(Described::of).collect();
    disambiguate(&described)
}

fn disambiguate(monitors: &[Described]) -> Vec<String> {
    let mut names: Vec<String> = monitors
        .iter()
        .map(|monitor| {
            let twins = monitors.iter().filter(|other| other.base == monitor.base);
            let at_its_place = twins.clone().filter(|twin| twin.pixels == monitor.pixels);
            if twins.count() == 1 {
                monitor.base.clone()
            } else if at_its_place.count() == 1 {
                placed_name(&monitor.base, monitor.pixels)
            } else {
                placed_name_in_points(&monitor.base, monitor.points)
            }
        })
        .collect();
    // (Should two stand at one place in points as well — nothing known does
    // — the later ones are counted: no two screens share a name.)
    let made = names.clone();
    for (i, name) in names.iter_mut().enumerate() {
        let before = made[..i].iter().filter(|other| *other == name).count();
        if before > 0 {
            *name = format!("{name} ({})", before + 1);
        }
    }
    names
}

/// The monitor an output configured for `wanted` should go to.
///
/// An exact name wins. Failing that, a position-qualified name — in pixels or
/// in points — still finds its monitor when the twin that forced the
/// qualification is unplugged. A name that has become ambiguous matches
/// nothing — a bare one with a twin plugged in, or a position in pixels that
/// two twins of different scales share (as a show saved before twins at one
/// such place were told apart has it): waiting is better than guessing which
/// of two identical screens was meant.
/// Whether the screen `monitor` is still connected: among the active screens
/// listed, or — a hardware mirror, which macOS lists only by its primary —
/// still online.
pub(crate) fn still_connected(monitor: &MonitorHandle, listed: &[(String, MonitorHandle)]) -> bool {
    listed.iter().any(|(_, h)| h == monitor) || online(monitor)
}

#[cfg(target_os = "macos")]
fn online(monitor: &MonitorHandle) -> bool {
    use winit::platform::macos::MonitorHandleExtMacOS as _;
    let id = monitor.native_id();
    let mut ids = [0u32; 32];
    let mut count = 0u32;
    // SAFETY: room for 32 display ids, and where their number is written.
    let listed = unsafe {
        objc2_core_graphics::CGGetOnlineDisplayList(32, ids.as_mut_ptr(), &raw mut count)
    };
    listed.0 == 0 && ids[..(count as usize).min(ids.len())].contains(&id)
}

#[cfg(not(target_os = "macos"))]
fn online(_monitor: &MonitorHandle) -> bool {
    false
}

pub(crate) fn find<'a>(
    monitors: &'a [(String, MonitorHandle)],
    wanted: &str,
) -> Option<(usize, &'a MonitorHandle)> {
    let names: Vec<&str> = monitors.iter().map(|(n, _)| n.as_str()).collect();
    if let Some(i) = find_index(&names, &[], wanted) {
        return Some((i, &monitors[i].1));
    }
    // A screen's position is asked of macOS on the main thread only (winit
    // waits for the main thread otherwise): off it, only the names the main
    // thread listed are matched — the ones the screen pickers offer.
    if !crate::renderer::context::on_main_thread() {
        return None;
    }
    let placed: Vec<String> = monitors
        .iter()
        .map(|(_, m)| placed_name(&base_name(m), position(m)))
        .collect();
    let placed_in_points: Vec<String> = monitors
        .iter()
        .map(|(_, m)| placed_name_in_points(&base_name(m), position_in_points(m)))
        .collect();
    find_index(&names, &[&placed, &placed_in_points], wanted).map(|i| (i, &monitors[i].1))
}

/// The one of `names` that is `wanted`; failing that, the one monitor whose
/// position-qualified name — of each kind in `placed`, in turn — it is. A
/// qualified name two monitors answer to finds neither.
fn find_index(names: &[&str], placed: &[&[String]], wanted: &str) -> Option<usize> {
    if let Some(exact) = names.iter().position(|n| *n == wanted) {
        return Some(exact);
    }
    for kind in placed {
        let mut answering = kind.iter().enumerate().filter(|(_, p)| *p == wanted);
        if let Some((first, _)) = answering.next() {
            return answering.next().is_none().then_some(first);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{
        disambiguate, find_index, in_points, refreshes_per_frame, uneven_rate_warning, Described,
    };

    #[test]
    fn a_frame_every_refresh_or_every_other_as_the_rates_fit() {
        assert_eq!(refreshes_per_frame(60.0, 60), Some(1));
        assert_eq!(refreshes_per_frame(59.94, 60), Some(1), "within 1 %");
        assert_eq!(refreshes_per_frame(120.0, 60), Some(2));
        assert_eq!(refreshes_per_frame(60.0, 30), Some(2));
        assert_eq!(refreshes_per_frame(60.0, 50), None, "50 does not fit 60");
        assert_eq!(refreshes_per_frame(0.0, 60), None);
        assert_eq!(refreshes_per_frame(60.0, 0), None);
    }

    /// Measured on a laptop: 50 fps on its 120 Hz panel judders in every
    /// pacing mode. A rate that fits says nothing.
    #[test]
    fn a_show_rate_that_does_not_fit_the_screen_is_named_with_the_fix() {
        let text = uneven_rate_warning("TV", 120.0, 50).expect("50 on 120 judders");
        assert!(text.contains("120 Hz") && text.contains("50 fps"), "{text}");
        assert!(text.contains("50 Hz or a multiple"), "{text}");
        assert!(text.contains("run the show at 60 fps"), "{text}");
        let tv = uneven_rate_warning("TV", 50.0, 60).expect("60 on a 50 Hz TV");
        assert!(tv.contains("run the show at 50 fps"), "{tv}");
        assert!(tv.contains("Target FPS, in the top bar"), "where to: {tv}");
        // Only a rate the menu offers: 24 on 60 Hz is 30, not 20.
        let film = uneven_rate_warning("TV", 60.0, 24).expect("24 on 60 judders");
        assert!(film.contains("run the show at 30 fps"), "{film}");
        // And none where no rate on offer fits.
        let odd = uneven_rate_warning("TV", 165.0, 24).expect("24 on 165 judders");
        assert!(!odd.contains("run the show"), "{odd}");
        assert!(odd.contains("Set that screen to 24 Hz"), "{odd}");
        assert_eq!(uneven_rate_warning("TV", 120.0, 60), None);
        assert_eq!(uneven_rate_warning("TV", 59.94, 60), None);
        assert_eq!(uneven_rate_warning("TV", 0.0, 60), None, "rate unknown");
    }

    /// Monitors by name and place in pixels, each of scale 1: its place in
    /// points the same.
    fn described(list: &[(&str, (i32, i32))]) -> Vec<Described> {
        list.iter()
            .map(|(name, at)| Described {
                base: (*name).to_string(),
                pixels: *at,
                points: *at,
            })
            .collect()
    }

    #[test]
    fn unique_names_are_left_alone() {
        let names = disambiguate(&described(&[("eDP-1", (0, 0)), ("HDMI-A-1", (1920, 0))]));
        assert_eq!(names, ["eDP-1", "HDMI-A-1"]);
    }

    #[test]
    fn identical_displays_get_their_position() {
        // Two Blackmagic converters on a Mac both report model number 0.
        let names = disambiguate(&described(&[
            ("Monitor #0", (0, 0)),
            ("Monitor #0", (1920, 0)),
            ("Monitor #7", (3840, 0)),
        ]));
        assert_eq!(
            names,
            ["Monitor #0 @ 0,0", "Monitor #0 @ 1920,0", "Monitor #7"]
        );
    }

    /// Twins of different scales that stand at one place in pixels — a
    /// plain 1080p converter at -3840 points and a 4K panel shown as
    /// 1920×1080 at -1920 points, both `Monitor #0` at -3840 pixels (a show
    /// the night before it went on, 2026-12-01: an output sent to the
    /// second went to the first) — are named by their places in points. A
    /// third twin somewhere else keeps its place in pixels, and no two
    /// names are the same.
    #[test]
    fn twins_at_one_place_in_pixels_get_their_place_in_points() {
        let converter = Described {
            base: "Monitor #0".into(),
            pixels: (-3840, 0),
            points: in_points((-3840, 0), 1.0),
        };
        let panel = Described {
            base: "Monitor #0".into(),
            pixels: (-3840, 0),
            points: in_points((-3840, 0), 2.0),
        };
        let third = Described {
            base: "Monitor #0".into(),
            pixels: (2560, 0),
            points: (2560, 0),
        };
        let main = Described {
            base: "Monitor #17719".into(),
            pixels: (0, 0),
            points: (0, 0),
        };
        let names = disambiguate(&[main, converter.clone(), panel.clone(), third]);
        assert_eq!(
            names,
            [
                "Monitor #17719",
                "Monitor #0 @ -3840,0 pt",
                "Monitor #0 @ -1920,0 pt",
                "Monitor #0 @ 2560,0"
            ]
        );
        // Whatever the platform says of them, no two screens share a name.
        let same = disambiguate(&[converter.clone(), converter.clone(), converter]);
        assert_eq!(
            same,
            [
                "Monitor #0 @ -3840,0 pt",
                "Monitor #0 @ -3840,0 pt (2)",
                "Monitor #0 @ -3840,0 pt (3)"
            ]
        );
        assert_eq!(in_points((-3840, 720), 2.0), (-1920, 360));
        assert_eq!(in_points((100, 100), 0.0), (100, 100), "a scale that is none");
    }

    #[test]
    fn an_exact_name_is_found() {
        let placed = [
            "Monitor #0 @ 0,0".to_string(),
            "Monitor #0 @ 1920,0".to_string(),
        ];
        let names = ["Monitor #0 @ 0,0", "Monitor #0 @ 1920,0"];
        assert_eq!(find_index(&names, &[&placed], "Monitor #0 @ 1920,0"), Some(1));
    }

    #[test]
    fn a_placed_name_survives_its_twin_being_unplugged() {
        // Only the right-hand display is left, so it is plain `Monitor #0` again.
        let names = ["Monitor #0"];
        let placed = ["Monitor #0 @ 1920,0".to_string()];
        let in_points = ["Monitor #0 @ 960,0 pt".to_string()];
        assert_eq!(find_index(&names, &[&placed, &in_points], "Monitor #0 @ 1920,0"), Some(0));
        // So does one in points.
        assert_eq!(find_index(&names, &[&placed, &in_points], "Monitor #0 @ 960,0 pt"), Some(0));
        assert_eq!(find_index(&names, &[&placed, &in_points], "Monitor #0 @ 0,0"), None);
    }

    #[test]
    fn a_bare_name_that_became_ambiguous_matches_nothing() {
        let names = ["Monitor #0 @ 0,0", "Monitor #0 @ 1920,0"];
        let placed = [
            "Monitor #0 @ 0,0".to_string(),
            "Monitor #0 @ 1920,0".to_string(),
        ];
        assert_eq!(find_index(&names, &[&placed], "Monitor #0"), None);
    }

    /// A show saved while two twins at one place in pixels had the one name
    /// has that name for both its outputs: it is neither's now — each
    /// waits to be given its screen, rather than both going to the first.
    /// The new names find theirs.
    #[test]
    fn a_place_in_pixels_two_twins_share_matches_nothing() {
        let names = ["Monitor #17719", "Monitor #0 @ -3840,0 pt", "Monitor #0 @ -1920,0 pt"];
        let placed = [
            "Monitor #17719 @ 0,0".to_string(),
            "Monitor #0 @ -3840,0".to_string(),
            "Monitor #0 @ -3840,0".to_string(),
        ];
        let in_points = [
            "Monitor #17719 @ 0,0 pt".to_string(),
            "Monitor #0 @ -3840,0 pt".to_string(),
            "Monitor #0 @ -1920,0 pt".to_string(),
        ];
        let find = |wanted: &str| find_index(&names, &[&placed, &in_points], wanted);
        assert_eq!(find("Monitor #0 @ -3840,0"), None, "the name both had");
        assert_eq!(find("Monitor #0 @ -3840,0 pt"), Some(1));
        assert_eq!(find("Monitor #0 @ -1920,0 pt"), Some(2));
    }
}
