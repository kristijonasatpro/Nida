//! What a screen is called. Outputs address a screen by the platform's name
//! for it (see `monitors`), which on a Mac is the display's model number —
//! `Monitor #0` — and, for two identical displays, the same for both. So each
//! screen is also shown by what macOS calls it ("Color LCD", "BMD HDMI"), its
//! size and rate, and — given one — the operator's own name for it ("Stage
//! LED"), kept for this computer: the screens belong to the desk, not the show.
//!
//! A name given is kept by the display's identity: its UUID, which macOS keeps
//! across restarts, or — two connected displays sharing one, identical models
//! with the same serial — that and its place on the desktop.

use std::collections::BTreeMap;
use std::path::PathBuf;

use winit::monitor::MonitorHandle;

/// What is known of a connected screen beyond the name outputs address it by.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ScreenFacts {
    /// What the platform calls it: "Color LCD", "BMD HDMI".
    pub model: Option<String>,
    /// What a name given to it is kept by (see the module's doc).
    pub identity: String,
    /// Its refresh rate.
    pub refresh_hz: Option<f64>,
    /// Its place on the desktop.
    pub position: (i32, i32),
    /// The platform's number for it (a `CGDirectDisplayID` on a Mac).
    pub display_id: Option<u32>,
    /// Its panel's own pixels, when known: a 4K panel set to look like
    /// 2560×1440 is drawn at 5120×2880 and scaled down to them. As the
    /// screen marks them — not always so (see [`believed`]).
    pub panel: Option<(u32, u32)>,
    /// How many pixels the mode it is in draws to a point: 2 on a Retina
    /// mode. Not known, 0 — taken as 1.
    pub scale: f64,
}

/// Whether macOS scales a mode down to a panel `panel` pixels wide: one
/// drawn `drawn` pixels wide, at `scale` pixels to a point, that is drawn
/// wider than the panel and looks no wider than the panel is. A 4K panel
/// set to look like 2560×1440 is drawn at 5120.
pub fn scaled_down(panel: u32, drawn: u32, scale: f64) -> bool {
    let looks = f64::from(drawn) / scale.max(1.0);
    drawn > panel && f64::from(panel) + 0.5 >= looks
}

/// The panel a screen marks as its own, when it can be: not one narrower
/// than the mode in use looks. A screen can mark a small mode — an MSI
/// MP161 E2, 1920×1080, marks 720×480 — and read "720×480, draws
/// 1920×1080" among the screens (seen on an operator's, 18 November 2026).
pub fn believed(panel: Option<(u32, u32)>, drawn: u32, scale: f64) -> Option<(u32, u32)> {
    panel.filter(|(wide, _)| drawn <= *wide || scaled_down(*wide, drawn, scale))
}

/// The facts of `handles`, in order — asked of the platform on the main
/// thread (as `refresh_monitors` is), with `keys` their names as outputs
/// address them.
pub(crate) fn facts(handles: &[MonitorHandle], keys: &[String]) -> Vec<ScreenFacts> {
    let mut facts: Vec<ScreenFacts> = handles
        .iter()
        .zip(keys)
        .map(|(handle, key)| {
            let position = handle.position();
            let display_id = display_id(handle);
            ScreenFacts {
                // A display with no name of its own reads as macOS's blank.
                model: display_id
                    .and_then(platform::model_name)
                    .map(|m| m.trim().to_string())
                    .filter(|m| !m.is_empty()),
                identity: display_id
                    .and_then(platform::uuid)
                    .unwrap_or_else(|| key.clone()),
                refresh_hz: handle
                    .refresh_rate_millihertz()
                    .map(|mhz| f64::from(mhz) / 1000.0),
                position: (position.x, position.y),
                display_id,
                panel: display_id.and_then(panel_cached),
                scale: handle.scale_factor(),
            }
        })
        .collect();
    qualify_twins(&mut facts);
    facts
}

/// Two connected screens with one identity — identical displays, the same
/// serial — are told apart by their place.
fn qualify_twins(facts: &mut [ScreenFacts]) {
    let identities: Vec<String> = facts.iter().map(|f| f.identity.clone()).collect();
    for fact in facts.iter_mut() {
        if identities.iter().filter(|i| **i == fact.identity).count() > 1 {
            let (x, y) = fact.position;
            fact.identity = format!("{} @ {x},{y}", fact.identity);
        }
    }
}

// None elsewhere than on a Mac.
#[allow(clippy::unnecessary_wraps)]
fn display_id(handle: &MonitorHandle) -> Option<u32> {
    #[cfg(target_os = "macos")]
    {
        use winit::platform::macos::MonitorHandleExtMacOS as _;
        Some(handle.native_id())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = handle;
        None
    }
}

/// How a screen is shown: the name given to it, or what the platform calls
/// it, or the name outputs address it by — then what it is: "Stage LED (BMD
/// HDMI · 1920×1080 · 60 Hz)", "Color LCD (3456×2234 · 120 Hz)"; a panel
/// drawn at another size (a scaled mode) by its own pixels, the drawing's
/// after: "Display (3840×2160, draws 5120×2880 · 60 Hz)". `twin` when
/// another connected screen would read the same: then its place too.
pub fn label(
    key: &str,
    facts: Option<&ScreenFacts>,
    name: Option<&str>,
    (width, height): (u32, u32),
    twin: bool,
) -> String {
    let model = facts
        .and_then(|f| f.model.as_deref())
        .filter(|m| !m.trim().is_empty());
    let mut details = Vec::new();
    let title = match name {
        Some(name) => {
            details.push(model.unwrap_or(key).to_string());
            name.to_string()
        }
        None => match (model, twin, facts) {
            (Some(model), true, Some(f)) => format!("{model} @ {},{}", f.position.0, f.position.1),
            (Some(model), _, _) => model.to_string(),
            (None, _, _) => key.to_string(),
        },
    };
    match facts.and_then(|f| believed(f.panel, width, f.scale)) {
        Some((pw, ph)) if (pw, ph) != (width, height) => {
            details.push(format!("{pw}×{ph}, draws {width}×{height}"));
        }
        _ => details.push(format!("{width}×{height}")),
    }
    if let Some(hz) = facts.and_then(|f| f.refresh_hz) {
        details.push(format!("{hz:.0} Hz"));
    }
    format!("{title} ({})", details.join(" · "))
}

/// The labels of the screens `keys` — with their facts, names and sizes —
/// in order, a screen's place added where two would read the same.
pub fn labels(
    keys: &[String],
    facts: &[ScreenFacts],
    names: &ScreenNames,
    sizes: &[(u32, u32)],
) -> Vec<String> {
    let base = |i: usize| -> (Option<String>, Option<String>) {
        let fact = facts.get(i);
        let name = fact
            .and_then(|f| names.get(&f.identity))
            .map(str::to_string);
        let model = fact
            .and_then(|f| f.model.clone())
            .filter(|m| !m.trim().is_empty());
        (name, model)
    };
    let titles: Vec<String> = (0..keys.len())
        .map(|i| {
            let (name, model) = base(i);
            name.or(model).unwrap_or_else(|| keys[i].clone())
        })
        .collect();
    (0..keys.len())
        .map(|i| {
            let (name, _) = base(i);
            let twin = name.is_none() && titles.iter().filter(|t| **t == titles[i]).count() > 1;
            label(
                &keys[i],
                facts.get(i),
                name.as_deref(),
                sizes.get(i).copied().unwrap_or_default(),
                twin,
            )
        })
        .collect()
}

/// The names given to screens on this computer, by identity.
#[derive(Debug, Default)]
pub struct ScreenNames {
    names: BTreeMap<String, String>,
    /// Where they are kept; none, kept nowhere (a test).
    path: Option<PathBuf>,
}

impl ScreenNames {
    /// The names kept on this computer (`…/Nida/screen-names.json` in its
    /// settings folder); none yet, none.
    pub fn load() -> Self {
        Self::load_from(dirs::config_dir().map(|d| d.join("Nida").join("screen-names.json")))
    }

    /// The names kept at `path`.
    pub fn load_from(path: Option<PathBuf>) -> Self {
        let names = path
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        Self { names, path }
    }

    /// The name given to the screen with `identity`.
    pub fn get(&self, identity: &str) -> Option<&str> {
        self.names.get(identity).map(String::as_str)
    }

    /// Give the screen with `identity` a name — or, with none or a blank one,
    /// take its name away — and keep it.
    ///
    /// # Errors
    ///
    /// When the names cannot be written.
    pub fn set(&mut self, identity: &str, name: Option<&str>) -> std::io::Result<()> {
        let Some((path, text)) = self.name(identity, name) else {
            return Ok(());
        };
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(path, text)
    }

    /// As [`Self::set`], the name held at once; the file the names are kept
    /// in, and its text, returned for the caller to write — the show's
    /// writer, so the outputs do not wait for the disk. None when they are
    /// kept nowhere.
    pub fn name(&mut self, identity: &str, name: Option<&str>) -> Option<(PathBuf, String)> {
        match name.map(str::trim).filter(|n| !n.is_empty()) {
            Some(name) => {
                self.names.insert(identity.to_string(), name.to_string());
            }
            None => {
                self.names.remove(identity);
            }
        }
        let path = self.path.clone()?;
        match serde_json::to_string_pretty(&self.names) {
            Ok(text) => Some((path, text)),
            Err(e) => {
                log::warn!("The screens' names not kept: {e}");
                None
            }
        }
    }
}

/// The panel's own pixels of the screen `handle` is, when known (a Mac's).
pub fn panel_of(handle: &MonitorHandle) -> Option<(u32, u32)> {
    display_id(handle).and_then(panel_cached)
}

/// Displays — number and UUID — and their panels' own pixels.
type Panels = std::collections::HashMap<(u32, Option<String>), Option<(u32, u32)>>;

/// Each display's panel, as last asked (see [`panel_cached`]).
static PANELS: std::sync::Mutex<Option<Panels>> = std::sync::Mutex::new(None);

/// Display `display`'s panel's own pixels, asked of macOS once: listing a
/// screen's modes takes about a millisecond on the mini, longer with more
/// modes and while macOS switches apps — asked every second for each of the
/// Studio's five screens while the control window held the show, the
/// outputs waited ("ui hold" 20–50 ms as he switched apps). A panel does not
/// change with its "looks like" mode; asked again when the screens change,
/// or another screen takes the number (its UUID differs).
fn panel_cached(display: u32) -> Option<(u32, u32)> {
    panel_cached_from(display, platform::uuid(display), platform::panel)
}

/// Display `display`'s (of `uuid`) panel as cached, asked of `ask` when it
/// is not.
fn panel_cached_from(
    display: u32,
    uuid: Option<String>,
    ask: impl FnOnce(u32) -> Option<(u32, u32)>,
) -> Option<(u32, u32)> {
    let mut panels = PANELS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    *panels
        .get_or_insert_with(Default::default)
        .entry((display, uuid))
        .or_insert_with(|| ask(display))
}

/// The screens have changed: each panel is asked again.
pub(crate) fn forget_panels() {
    *PANELS.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
}

/// The display a monitor is (a `CGDirectDisplayID`); none but on a Mac.
pub(crate) fn display_of(handle: &MonitorHandle) -> Option<u32> {
    display_id(handle)
}

/// Write `lines` — two, the first the bolder — in a band on screen `display`
/// for some seconds, over whatever covers it: what an output lying over the
/// control window is, and the way out (see `app::over_controls_hint`). A
/// window of macOS's over the picture, not in it: no stream, recording or
/// other screen shows it. Asked again while one is up, it stays up as long
/// from then. A Mac's screens only.
pub fn hint(display: u32, lines: (String, String)) {
    platform::hint(display, lines);
}

/// Take the hint down, if one is up.
pub fn clear_hint() {
    platform::clear_hint();
}

/// Put each screen's label big on it for a couple of seconds — `screens`,
/// (display, text) — so two alike can be told apart. A Mac's screens only.
pub fn identify(screens: Vec<(u32, String)>) {
    platform::identify(screens);
}

#[cfg(target_os = "macos")]
mod platform {
    use std::ptr::NonNull;

    use objc2::rc::Retained;
    use objc2::{MainThreadMarker, MainThreadOnly as _};
    use objc2_app_kit::{
        NSBackingStoreType, NSColor, NSFont, NSScreen, NSTextAlignment, NSTextField, NSWindow,
        NSWindowStyleMask,
    };
    use objc2_core_foundation::{CFRetained, CFUUID};
    use objc2_foundation::{NSNumber, NSPoint, NSRect, NSSize, NSString};

    #[link(name = "ColorSync", kind = "framework")]
    extern "C" {
        fn CGDisplayCreateUUIDFromDisplayID(display: u32) -> Option<NonNull<CFUUID>>;
    }

    /// The display's UUID, kept by macOS across restarts.
    pub(super) fn uuid(display: u32) -> Option<String> {
        // SAFETY: any display number; a new reference, or null.
        let uuid = unsafe { CGDisplayCreateUUIDFromDisplayID(display) }?;
        // SAFETY: created above (the Create rule), released once.
        let uuid = unsafe { CFRetained::from_raw(uuid) };
        CFUUID::new_string(None, Some(&uuid)).map(|s| s.to_string())
    }

    /// The screens and their display numbers — on the main thread only.
    fn screens(mtm: MainThreadMarker) -> Vec<(u32, Retained<NSScreen>)> {
        let key = NSString::from_str("NSScreenNumber");
        NSScreen::screens(mtm)
            .iter()
            .filter_map(|screen| {
                let number = screen.deviceDescription().objectForKey(&key)?;
                let number = number.downcast::<NSNumber>().ok()?;
                Some((number.unsignedIntValue(), screen))
            })
            .collect()
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGDisplayCopyAllDisplayModes(
            display: u32,
            options: *const std::ffi::c_void,
        ) -> *const std::ffi::c_void;
        fn CGDisplayModeGetPixelWidth(mode: *const std::ffi::c_void) -> usize;
        fn CGDisplayModeGetPixelHeight(mode: *const std::ffi::c_void) -> usize;
        fn CGDisplayModeGetIOFlags(mode: *const std::ffi::c_void) -> u32;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFArrayGetCount(array: *const std::ffi::c_void) -> isize;
        fn CFArrayGetValueAtIndex(
            array: *const std::ffi::c_void,
            at: isize,
        ) -> *const std::ffi::c_void;
        fn CFRelease(cf: *const std::ffi::c_void);
    }

    /// The display mode macOS marks as the panel's own (kDisplayModeNativeFlag).
    const NATIVE_MODE: u32 = 0x0200_0000;

    /// The display's panel's own pixels: its native mode's (the largest, if
    /// it marks more than one); none when it marks none.
    pub(super) fn panel(display: u32) -> Option<(u32, u32)> {
        // SAFETY: any display number; a new array (the Copy rule), or null.
        let modes = unsafe { CGDisplayCopyAllDisplayModes(display, std::ptr::null()) };
        if modes.is_null() {
            return None;
        }
        let mut panel: Option<(u32, u32)> = None;
        // SAFETY: `modes` is a live CFArray of CGDisplayModes until released.
        let count = unsafe { CFArrayGetCount(modes) };
        for at in 0..count {
            // SAFETY: an index within the array; its element, not retained.
            let mode = unsafe { CFArrayGetValueAtIndex(modes, at) };
            if mode.is_null() {
                continue;
            }
            // SAFETY: a CGDisplayMode from the array, alive while it is.
            let (flags, wide, high) = unsafe {
                (
                    CGDisplayModeGetIOFlags(mode),
                    CGDisplayModeGetPixelWidth(mode),
                    CGDisplayModeGetPixelHeight(mode),
                )
            };
            if flags & NATIVE_MODE != 0 {
                let size = (
                    u32::try_from(wide).unwrap_or(0),
                    u32::try_from(high).unwrap_or(0),
                );
                if panel.is_none_or(|p| size.0 * size.1 > p.0 * p.1) {
                    panel = Some(size);
                }
            }
        }
        // SAFETY: copied above, released once.
        unsafe { CFRelease(modes) };
        panel.filter(|(w, h)| *w > 0 && *h > 0)
    }

    /// What macOS calls the display ("Color LCD"); off the main thread, none.
    pub(super) fn model_name(display: u32) -> Option<String> {
        let mtm = MainThreadMarker::new()?;
        screens(mtm)
            .into_iter()
            .find(|(number, _)| *number == display)
            .map(|(_, screen)| screen.localizedName().to_string())
    }

    /// How long each screen's label stays up.
    const SHOWN_FOR: std::time::Duration = std::time::Duration::from_secs(3);

    pub(super) fn identify(labels: Vec<(u32, String)>) {
        dispatch2::DispatchQueue::main().exec_async(move || {
            let Some(mtm) = MainThreadMarker::new() else {
                return;
            };
            let windows: Vec<Retained<NSWindow>> = screens(mtm)
                .into_iter()
                .filter_map(|(number, screen)| {
                    let text = labels.iter().find(|(d, _)| *d == number)?.1.clone();
                    Some(overlay(mtm, &screen, &text))
                })
                .collect();
            let windows = dispatch2::MainThreadBound::new(windows, mtm);
            let _ = dispatch2::DispatchQueue::main().after(
                dispatch2::DispatchTime::try_from(SHOWN_FOR)
                    .unwrap_or(dispatch2::DispatchTime::NOW),
                move || {
                    if let Some(mtm) = MainThreadMarker::new() {
                        for window in windows.get(mtm) {
                            window.close();
                        }
                    }
                },
            );
        });
    }

    /// How long a hint stays up.
    const HINT_FOR: std::time::Duration = std::time::Duration::from_secs(8);

    thread_local! {
        /// The hint that is up, and how many have been asked for: one taken
        /// down by its own timer only if none was asked for since. Main
        /// thread only, like the window itself.
        static HINT: std::cell::RefCell<(u64, Option<Retained<NSWindow>>)> =
            const { std::cell::RefCell::new((0, None)) };
    }

    pub(super) fn hint(display: u32, lines: (String, String)) {
        dispatch2::DispatchQueue::main().exec_async(move || {
            let Some(mtm) = MainThreadMarker::new() else {
                return;
            };
            let Some((_, screen)) = screens(mtm).into_iter().find(|(number, _)| *number == display)
            else {
                return;
            };
            let window = band(mtm, &screen, &lines.0, &lines.1);
            // (Closed outside the borrow: whatever closing a window sets
            // off finds `HINT` free.)
            let (asked, old) = HINT.with_borrow_mut(|(asked, up)| {
                *asked += 1;
                (*asked, up.replace(window))
            });
            if let Some(old) = old {
                old.close();
            }
            let _ = dispatch2::DispatchQueue::main().after(
                dispatch2::DispatchTime::try_from(HINT_FOR).unwrap_or(dispatch2::DispatchTime::NOW),
                move || {
                    let old = HINT.with_borrow_mut(|(latest, up)| {
                        if *latest == asked {
                            up.take()
                        } else {
                            None
                        }
                    });
                    if let Some(old) = old {
                        old.close();
                    }
                },
            );
        });
    }

    pub(super) fn clear_hint() {
        dispatch2::DispatchQueue::main().exec_async(|| {
            let old = HINT.with_borrow_mut(|(asked, up)| {
                *asked += 1;
                up.take()
            });
            if let Some(old) = old {
                old.close();
            }
        });
    }

    /// Where a hint's band lies on a screen of `frame` (left, bottom, width,
    /// height, in points): four fifths of its width, in its upper third,
    /// four times its text's size high — and that size.
    pub(super) fn band_on(frame: [f64; 4]) -> ([f64; 4], f64) {
        let [left, bottom, width, height] = frame;
        // (A thirty-second of the screen's height — less on a narrow or an
        // upright screen, where the longer line would not fit at that.)
        let text = (height / 32.0).min(width * 0.8 / 40.0);
        let band = [
            left + width * 0.1,
            bottom + height * 0.7 - text * 2.0,
            width * 0.8,
            text * 4.0,
        ];
        (band, text)
    }

    /// A dark band on `screen` with two lines in it, above full-screen
    /// output windows; it lets clicks through and never takes the keyboard.
    fn band(mtm: MainThreadMarker, screen: &NSScreen, first: &str, second: &str) -> Retained<NSWindow> {
        let of_screen = screen.frame();
        let ([left, bottom, width, height], text) = band_on([
            of_screen.origin.x,
            of_screen.origin.y,
            of_screen.size.width,
            of_screen.size.height,
        ]);
        let frame = NSRect::new(NSPoint::new(left, bottom), NSSize::new(width, height));
        // SAFETY: a borderless window, on the main thread; kept in `HINT`
        // until it is closed.
        let window = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer_screen(
                NSWindow::alloc(mtm),
                NSRect::new(NSPoint::new(0.0, 0.0), frame.size),
                NSWindowStyleMask::Borderless,
                NSBackingStoreType::Buffered,
                false,
                Some(screen),
            )
        };
        // SAFETY: closed by `HINT`'s keepers, which hold it until then.
        unsafe { window.setReleasedWhenClosed(false) };
        window.setOpaque(false);
        window.setBackgroundColor(Some(&NSColor::colorWithWhite_alpha(0.0, 0.8)));
        window.setIgnoresMouseEvents(true);
        // Above full-screen output windows.
        window.setLevel(1001);
        let line = |words: &str, font: &NSFont, from_bottom: f64| {
            let label = NSTextField::labelWithString(&NSString::from_str(words), mtm);
            label.setFont(Some(font));
            label.setTextColor(Some(&NSColor::whiteColor()));
            label.setAlignment(NSTextAlignment::Center);
            label.setFrame(NSRect::new(
                NSPoint::new(0.0, from_bottom),
                NSSize::new(width, text * 1.4),
            ));
            if let Some(content) = window.contentView() {
                content.addSubview(&label);
            }
        };
        line(first, &NSFont::boldSystemFontOfSize(text), text * 2.0);
        line(second, &NSFont::systemFontOfSize(text * 0.85), text * 0.6);
        window.setFrame_display(frame, true);
        window.orderFrontRegardless();
        window
    }

    /// A see-through window over all of `screen` with `text` big in its
    /// middle; it lets clicks through.
    fn overlay(mtm: MainThreadMarker, screen: &NSScreen, text: &str) -> Retained<NSWindow> {
        let frame = screen.frame();
        // SAFETY: a borderless window over the screen's frame, on the main
        // thread; kept by the caller until it closes it.
        let window = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer_screen(
                NSWindow::alloc(mtm),
                NSRect::new(NSPoint::new(0.0, 0.0), frame.size),
                NSWindowStyleMask::Borderless,
                NSBackingStoreType::Buffered,
                false,
                Some(screen),
            )
        };
        // SAFETY: closed by the caller, which keeps it until then.
        unsafe { window.setReleasedWhenClosed(false) };
        window.setOpaque(false);
        window.setBackgroundColor(Some(&NSColor::colorWithWhite_alpha(0.0, 0.75)));
        window.setIgnoresMouseEvents(true);
        // Above full-screen output windows.
        window.setLevel(1000);
        let label = NSTextField::labelWithString(&NSString::from_str(text), mtm);
        label.setFont(Some(&NSFont::boldSystemFontOfSize(
            frame.size.height / 12.0,
        )));
        label.setTextColor(Some(&NSColor::whiteColor()));
        label.setAlignment(NSTextAlignment::Center);
        let height = frame.size.height / 4.0;
        label.setFrame(NSRect::new(
            NSPoint::new(0.0, (frame.size.height - height) / 2.0),
            NSSize::new(frame.size.width, height),
        ));
        if let Some(content) = window.contentView() {
            content.addSubview(&label);
        }
        window.setFrame_display(frame, true);
        window.orderFrontRegardless();
        window
    }
}

#[cfg(not(target_os = "macos"))]
mod platform {
    pub(super) fn uuid(_display: u32) -> Option<String> {
        None
    }

    pub(super) fn model_name(_display: u32) -> Option<String> {
        None
    }

    pub(super) fn panel(_display: u32) -> Option<(u32, u32)> {
        None
    }

    pub(super) fn identify(_labels: Vec<(u32, String)>) {}

    pub(super) fn hint(_display: u32, _lines: (String, String)) {}

    pub(super) fn clear_hint() {}
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A hint's band lies within its screen wherever the screen lies on
    /// the desktop, and its two lines fit in it.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_hints_band_lies_within_its_screen() {
        for screen in [
            [0.0, 0.0, 1920.0, 1080.0],
            [-3840.0, 0.0, 3840.0, 2160.0],
            [1512.0, -200.0, 1512.0, 982.0],
            [0.0, 1080.0, 3840.0, 1824.0],
            [0.0, 0.0, 1024.0, 768.0],
            [1920.0, -420.0, 1080.0, 1920.0],
        ] {
            let ([left, bottom, width, height], text) = super::platform::band_on(screen);
            assert!(left >= screen[0] && left + width <= screen[0] + screen[2], "{screen:?}");
            assert!(bottom >= screen[1] && bottom + height <= screen[1] + screen[3], "{screen:?}");
            assert!(bottom > screen[1] + screen[3] / 2.0, "in the upper half: {screen:?}");
            // Two lines of 1.4 of the text's size, and room under and over.
            assert!(height >= text * (0.6 + 1.4 + 1.4), "{screen:?}");
            // The first line, 41 letters and a name of 24, at some 0.6 of
            // its size a letter, bold.
            assert!(width >= 65.0 * 0.6 * text, "the longest line fits: {screen:?}");
        }
    }

    /// A screen's panel is asked of macOS once, not every second (listing
    /// its modes held the show while the Studio switched apps); asked again
    /// after the screens change, or for another screen given its number.
    #[test]
    fn a_screens_panel_is_asked_once_until_the_screens_change() {
        let display = 0x7E57_0001;
        let asked = std::cell::Cell::new(0);
        let ask = |_| {
            asked.set(asked.get() + 1);
            Some((3840, 2160))
        };
        let first = || Some("A-1".to_string());
        for _ in 0..3 {
            assert_eq!(panel_cached_from(display, first(), ask), Some((3840, 2160)));
        }
        assert_eq!(asked.get(), 1, "asked once");
        assert_eq!(panel_cached_from(display, Some("B-2".into()), ask), Some((3840, 2160)));
        assert_eq!(asked.get(), 2, "another screen with its number: asked");
        forget_panels();
        assert_eq!(panel_cached_from(display, first(), ask), Some((3840, 2160)));
        assert_eq!(asked.get(), 3, "asked again after a change");
    }

    fn fact(model: Option<&str>, identity: &str, hz: Option<f64>, at: (i32, i32)) -> ScreenFacts {
        ScreenFacts {
            model: model.map(str::to_string),
            identity: identity.into(),
            refresh_hz: hz,
            position: at,
            display_id: None,
            panel: None,
            scale: 0.0,
        }
    }

    /// A 4K panel set to look like 2560×1440 — drawn at 5120×2880 — reads
    /// by its own pixels, the drawing's after; one drawn at its own, as ever.
    #[test]
    fn a_scaled_panel_reads_by_its_own_pixels() {
        let mut display = fact(Some("Display"), "u9", Some(60.0), (0, 0));
        display.panel = Some((3840, 2160));
        display.scale = 2.0;
        assert_eq!(
            label("Monitor #1", Some(&display), None, (5120, 2880), false),
            "Display (3840×2160, draws 5120×2880 · 60 Hz)"
        );
        assert_eq!(
            label("Monitor #1", Some(&display), None, (3840, 2160), false),
            "Display (3840×2160 · 60 Hz)"
        );
    }

    /// A screen that marks a mode smaller than the one in use as its
    /// panel's reads by the size it is in, with no word of that mode: an
    /// MSI MP161 E2 read "720×480, draws 1920×1080". A panel a mode is
    /// scaled down to, or up to, reads by its own pixels as before.
    #[test]
    fn a_small_mode_marked_as_the_panels_is_not_read_as_the_panel() {
        let mut msi = fact(Some("MP161 E2"), "u7", Some(60.0), (0, 0));
        msi.panel = Some((720, 480));
        for scale in [0.0, 1.0, 2.0] {
            msi.scale = scale;
            assert_eq!(
                label("Monitor #5", Some(&msi), None, (1920, 1080), false),
                "MP161 E2 (1920×1080 · 60 Hz)",
                "at {scale} pixels to a point"
            );
        }
        // In a mode no larger than the one it marks, that is its panel.
        assert_eq!(
            label("Monitor #5", Some(&msi), None, (640, 480), false),
            "MP161 E2 (720×480, draws 640×480 · 60 Hz)"
        );

        let mut display = fact(Some("Display"), "u9", Some(60.0), (0, 0));
        display.panel = Some((3840, 2160));
        // Set to look like 2560×1440, at two pixels to a point.
        display.scale = 2.0;
        assert_eq!(
            label("Monitor #1", Some(&display), None, (5120, 2880), false),
            "Display (3840×2160, draws 5120×2880 · 60 Hz)"
        );
        // A mode of fewer pixels than the panel has: scaled up to it.
        display.scale = 1.0;
        assert_eq!(
            label("Monitor #1", Some(&display), None, (1920, 1080), false),
            "Display (3840×2160, draws 1920×1080 · 60 Hz)"
        );

        assert_eq!(believed(Some((720, 480)), 1920, 1.0), None);
        assert_eq!(believed(Some((3840, 2160)), 5120, 2.0), Some((3840, 2160)));
        assert_eq!(believed(None, 1920, 1.0), None);
        // Drawn wider than the panel, looking as wide as it, or narrower.
        assert!(scaled_down(3840, 5120, 2.0));
        assert!(scaled_down(3456, 4112, 2.0));
        assert!(!scaled_down(3840, 3840, 2.0), "at the panel's own pixels");
        assert!(!scaled_down(3840, 1920, 1.0), "fewer than the panel has");
        assert!(!scaled_down(720, 1920, 1.0) && !scaled_down(720, 1920, 2.0));
        // Looking exactly as wide as the panel; a scale that is no number.
        assert!(scaled_down(3840, 7680, 2.0));
        assert!(!scaled_down(3840, 5120, f64::NAN));
    }

    /// A screen reads by the name given to it, what macOS calls it, its size
    /// and rate; without a name, by what macOS calls it; knowing nothing, by
    /// the name outputs address it by.
    #[test]
    fn a_screen_reads_by_its_given_name_then_macos_name_then_key() {
        let lcd = fact(Some("Color LCD"), "u1", Some(120.0), (0, 0));
        assert_eq!(
            label(
                "Monitor #41041",
                Some(&lcd),
                Some("Laptop"),
                (3456, 2234),
                false
            ),
            "Laptop (Color LCD · 3456×2234 · 120 Hz)"
        );
        assert_eq!(
            label("Monitor #41041", Some(&lcd), None, (3456, 2234), false),
            "Color LCD (3456×2234 · 120 Hz)"
        );
        assert_eq!(
            label("HDMI-A-1", None, None, (1920, 1080), false),
            "HDMI-A-1 (1920×1080)"
        );
        // A display macOS gives a blank name (seen on a Mac mini's screen).
        let blank = fact(Some(""), "u2", Some(60.0), (0, 0));
        assert_eq!(
            label(
                "Monitor #1986622068",
                Some(&blank),
                None,
                (1920, 1080),
                false
            ),
            "Monitor #1986622068 (1920×1080 · 60 Hz)"
        );
    }

    /// Two identical displays — one model, one serial, one UUID — are told
    /// apart by their place: a name given to one stays with it, and without
    /// names each reads with its place.
    #[test]
    fn identical_displays_are_told_apart_by_their_place() {
        let mut facts = vec![
            fact(Some("BMD HDMI"), "same", Some(60.0), (1728, 0)),
            fact(Some("BMD HDMI"), "same", Some(60.0), (-1920, 0)),
            fact(Some("Color LCD"), "lcd", Some(120.0), (0, 0)),
        ];
        qualify_twins(&mut facts);
        assert_eq!(facts[0].identity, "same @ 1728,0");
        assert_eq!(facts[1].identity, "same @ -1920,0");
        assert_eq!(facts[2].identity, "lcd");
        let keys: Vec<String> = [
            "Monitor #0 @ 1728,0",
            "Monitor #0 @ -1920,0",
            "Monitor #41041",
        ]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
        let sizes = [(1920, 1080), (1920, 1080), (3456, 2234)];
        let mut names = ScreenNames::load_from(None);
        let unnamed = labels(&keys, &facts, &names, &sizes);
        assert_eq!(unnamed[0], "BMD HDMI @ 1728,0 (1920×1080 · 60 Hz)");
        assert_eq!(unnamed[1], "BMD HDMI @ -1920,0 (1920×1080 · 60 Hz)");
        assert_eq!(unnamed[2], "Color LCD (3456×2234 · 120 Hz)");
        names.set("same @ -1920,0", Some("ATEM in 2")).unwrap();
        let with_a_name = labels(&keys, &facts, &names, &sizes);
        assert_eq!(with_a_name[1], "ATEM in 2 (BMD HDMI · 1920×1080 · 60 Hz)");
        assert_eq!(
            with_a_name[0], "BMD HDMI (1920×1080 · 60 Hz)",
            "its twin alone, no place needed"
        );
    }

    /// macOS gives a display a UUID — the same each time it is asked — that
    /// a name given to it is kept by. (A machine with no display skips.)
    #[cfg(target_os = "macos")]
    #[test]
    fn a_display_has_a_lasting_uuid() {
        let main = objc2_core_graphics::CGMainDisplayID();
        if main == 0 {
            return;
        }
        let Some(first) = platform::uuid(main) else {
            return;
        };
        assert_eq!(first.len(), 36, "{first}");
        assert_eq!(platform::uuid(main).as_deref(), Some(first.as_str()));
    }

    /// Names given are kept on this computer, and read back; a blank name
    /// takes the name away.
    #[test]
    fn names_given_are_kept_and_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Nida").join("screen-names.json");
        let mut names = ScreenNames::load_from(Some(path.clone()));
        names.set("u1", Some("  Stage LED ")).unwrap();
        names.set("u2", Some("Confidence TV")).unwrap();
        let again = ScreenNames::load_from(Some(path.clone()));
        assert_eq!(
            (again.get("u1"), again.get("u2")),
            (Some("Stage LED"), Some("Confidence TV"))
        );
        names.set("u1", Some("   ")).unwrap();
        let after = ScreenNames::load_from(Some(path));
        assert_eq!(
            (after.get("u1"), after.get("u2")),
            (None, Some("Confidence TV"))
        );
    }
}

