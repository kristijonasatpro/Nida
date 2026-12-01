//! An app's sound as an input — a Zoom or Teams call's, a browser's — taken
//! straight from the app with a Core Audio process tap (macOS 14.2 and later),
//! so it reaches the mixer with no virtual cable or driver installed.
//!
//! A tap is wrapped in a private aggregate device, as Apple's own example
//! does it: the tap gives the device its input, a sound output its clock. The
//! clock is a device with no inputs of its own — a USB interface's microphones
//! would come in beside the tap — and the device is checked to hold exactly
//! the tap's two channels before it is used. The mixer opens it by its name
//! like any input (`audio_mix::device::open_input`); being private, only this
//! process sees it. macOS asks once whether Nida may record other apps' sound.
//!
//! The app is muted on the Mac's own speakers while Nida takes its sound and
//! sends it to a bus, so a room does not hear a call twice: it is heard
//! through Nida's buses. Its strip sending it to no bus, the app keeps its
//! speakers, its sound still metered: taken and sent nowhere, Safari was
//! silent while Nida ran (Max5, 2026-11-08).

/// An app making sound, or that has, which can be taken as an input.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, utoipa::ToSchema)]
pub struct RunningApp {
    pub bundle_id: String,
    /// What the app calls itself ("zoom.us"), or its bundle ID.
    pub name: String,
    /// Whether it is making sound now.
    pub playing: bool,
}

/// The device an app's sound is listed under, as an input's.
/// Nida's own web talks' sound, as an app the mixer can take: the `WebKit`
/// helpers macOS counts as Nida's (`WebKit` plays a page's sound in a
/// helper process of its own, one for every app using it — Safari's is
/// another's).
pub const WEB_TALKS: &str = "lt.proconf.nida.web-talks";

pub fn device_name(bundle_id: &str) -> String {
    format!("App sound: {bundle_id}")
}

/// The application a process belongs to, from its executable's path: the
/// outermost `.app` bundle in it — a helper's ("…/Google Chrome.app/…/Google
/// Chrome Helper.app/…") is its app's — or none outside any app. Not by
/// bundle ID: "com.google.Chrome.canary" is an app of its own, not Chrome's.
pub fn owning_app(path: &str) -> Option<&str> {
    // Lowercased in ASCII only, so its byte offsets are the path's.
    let lower = path.to_ascii_lowercase();
    let end = lower.find(".app/").map(|at| at + 4).or_else(|| {
        std::path::Path::new(path)
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("app"))
            .then_some(path.len())
    })?;
    Some(&path[..end])
}

/// What a process's sound is listed under, given where its program is
/// (`path`) and where the program of the process macOS holds responsible
/// for it is (`responsible`, when that is another process).
///
/// A program in an app is that app's ([`owning_app`]). One outside any app
/// that works for an app is the app's too: `WebKit` plays a page's sound in
/// a helper of its own (`…/WebKit.framework/…/com.apple.WebKit.GPU`), one
/// for each app that shows pages — Safari's, Mail's. Listed by itself it
/// was "com.apple.WebKit.GPU", every app's together, under the name of
/// whichever came first ("Nida Graphics and Media"), and Safari, picked as
/// an input, was silent: its own process plays nothing (an operator's, 18
/// November 2026). A tool run from a terminal is the terminal's, as macOS
/// has it when it asks to use the microphone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListedUnder<'a> {
    /// The app at this path.
    App(&'a str),
    /// A helper of this Nida's that is not a web talk's: Nida's own sound,
    /// which is no input to it.
    ThisNida,
    /// No app: by the process's own bundle ID, as Core Audio has it.
    Itself,
}

/// See [`ListedUnder`]. `this_nida_answers` says the process macOS holds
/// responsible is this very Nida — by its number, not its app: another
/// Nida started from the same app is another, and its pages' sound is its
/// own (Codex).
#[must_use]
pub fn listed_under<'a>(
    path: Option<&'a str>,
    responsible: Option<&'a str>,
    this_nida_answers: bool,
) -> ListedUnder<'a> {
    if let Some(app) = path.and_then(owning_app) {
        return ListedUnder::App(app);
    }
    if this_nida_answers {
        return ListedUnder::ThisNida;
    }
    match responsible.and_then(owning_app) {
        Some(app) => ListedUnder::App(app),
        None => ListedUnder::Itself,
    }
}

/// The processes of this Nida's own web talks, by number, as its `WebKit`
/// says them — each page's, and the one it plays their video and sound in:
/// what is taken as web talks' sound, and nothing else (another app's
/// `WebKit`, another Nida's, share neither).
static WEB_TALK_PIDS: std::sync::Mutex<std::collections::BTreeMap<i32, Option<u64>>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

/// This Nida's web talks' processes are now `pids`: each with when it
/// started ([`process_birth`]).
pub fn set_web_talk_pids(pids: std::collections::BTreeMap<i32, Option<u64>>) {
    *WEB_TALK_PIDS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = pids;
}

/// Whether the process `pid`, its program at `path`, started at `born`, is
/// one of this Nida's web talks': one its `WebKit` named, started when it
/// was named, and `WebKit`'s own — a number reused since by another program
/// is not.
#[must_use]
pub fn is_web_talks(pid: i32, path: Option<&str>, born: Option<u64>) -> bool {
    path.is_some_and(is_webkit_helper)
        && WEB_TALK_PIDS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&pid)
            .is_some_and(|named| *named == born)
}

/// When process `pid` started, in microseconds since 1970: told apart from
/// another given its number since. None off macOS, or when not told.
#[must_use]
pub fn process_birth(pid: i32) -> Option<u64> {
    #[cfg(target_os = "macos")]
    {
        let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
        let size = i32::try_from(std::mem::size_of::<libc::proc_bsdinfo>()).ok()?;
        // SAFETY: `info` holds the size passed; read only when filled whole.
        let filled = unsafe {
            libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, info.as_mut_ptr().cast(), size)
        };
        if filled != size {
            return None;
        }
        // SAFETY: filled whole, just checked.
        let info = unsafe { info.assume_init() };
        Some(info.pbi_start_tvsec.saturating_mul(1_000_000).saturating_add(info.pbi_start_tvusec))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = pid;
        None
    }
}

/// Whether the program at `path` is one of `WebKit`'s own helpers — a
/// page's, the one that plays its video and sound, its network's — wherever
/// this macOS keeps `WebKit`: `…/WebKit.framework/…/com.apple.WebKit.GPU`.
#[must_use]
pub fn is_webkit_helper(path: &str) -> bool {
    path.contains("/WebKit.framework/")
        && std::path::Path::new(path)
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("com.apple.WebKit."))
}

/// The apps among `processes` (the app each belongs to, making sound now):
/// one entry an app, making sound when any of its processes is; those making
/// sound first, then by bundle ID. No app, no entry.
pub fn apps_of(processes: &[(String, bool)]) -> Vec<(String, bool)> {
    let mut apps: Vec<(String, bool)> = Vec::new();
    for (app, playing) in processes {
        if app.is_empty() {
            continue;
        }
        match apps.iter_mut().find(|(known, _)| known == app) {
            Some((_, any)) => *any |= *playing,
            None => apps.push((app.clone(), *playing)),
        }
    }
    apps.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    apps
}

/// Whether a tap's device has, as input, exactly the tap's two channels —
/// its clock adding none of its own. `channels` holds each input stream's.
pub fn only_the_tap(channels: &[u32]) -> bool {
    channels.iter().sum::<u32>() == 2
}

#[cfg(target_os = "macos")]
pub use mac::{app_name, process_named, processes, responsible_process, Tap};

#[cfg(not(target_os = "macos"))]
pub use other::{app_name, process_named, processes, Tap};

#[cfg(target_os = "macos")]
mod mac {
    use std::ffi::{c_void, CStr};
    use std::ptr::NonNull;

    use anyhow::{bail, Context as _, Result};
    use objc2::rc::{autoreleasepool, Retained};
    use objc2::AllocAnyThread as _;
    use objc2_core_audio::{
        kAudioAggregateDeviceIsPrivateKey, kAudioAggregateDeviceIsStackedKey,
        kAudioAggregateDeviceMainSubDeviceKey, kAudioAggregateDeviceNameKey,
        kAudioAggregateDeviceSubDeviceListKey, kAudioAggregateDeviceTapAutoStartKey,
        kAudioAggregateDeviceTapListKey, kAudioAggregateDeviceUIDKey,
        kAudioDevicePropertyDeviceUID, kAudioDevicePropertyStreams,
        kAudioHardwarePropertyDefaultOutputDevice, kAudioHardwarePropertyDevices,
        kAudioHardwarePropertyProcessObjectList, kAudioObjectPropertyElementMain,
        kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyScopeInput,
        kAudioObjectPropertyScopeOutput, kAudioObjectSystemObject, kAudioProcessPropertyBundleID,
        kAudioProcessPropertyIsRunningOutput, kAudioProcessPropertyPID,
        kAudioStreamPropertyVirtualFormat, kAudioSubDeviceUIDKey,
        kAudioSubTapDriftCompensationKey, kAudioSubTapUIDKey, kAudioTapPropertyDescription,
        AudioHardwareCreateAggregateDevice, AudioHardwareCreateProcessTap,
        AudioHardwareDestroyAggregateDevice, AudioHardwareDestroyProcessTap,
        AudioObjectGetPropertyData, AudioObjectGetPropertyDataSize, AudioObjectID,
        AudioObjectPropertyAddress, AudioObjectSetPropertyData, CATapDescription,
        CATapMuteBehavior,
    };
    use objc2_core_foundation::{CFArray, CFDictionary, CFNumber, CFRetained, CFString, CFType};
    use objc2_foundation::{NSArray, NSBundle, NSNumber, NSString};

    use super::{device_name, only_the_tap, owning_app};

    const SYSTEM: AudioObjectID = kAudioObjectSystemObject as AudioObjectID;

    fn address(selector: u32, scope: u32) -> AudioObjectPropertyAddress {
        AudioObjectPropertyAddress {
            mSelector: selector,
            mScope: scope,
            mElement: kAudioObjectPropertyElementMain,
        }
    }

    /// A property of fixed size, read into `T`.
    fn read<T: Copy>(object: AudioObjectID, selector: u32, scope: u32, mut value: T) -> Option<T> {
        let mut at = address(selector, scope);
        let mut size = u32::try_from(std::mem::size_of::<T>()).ok()?;
        // SAFETY: `value` is a `T` of `size` bytes, the size the property is
        // asked for; Core Audio writes at most that.
        let status = unsafe {
            AudioObjectGetPropertyData(
                object,
                NonNull::from(&mut at),
                0,
                std::ptr::null(),
                NonNull::from(&mut size),
                NonNull::from(&mut value).cast::<c_void>(),
            )
        };
        (status == 0).then_some(value)
    }

    /// A property that is a list of object IDs.
    fn read_ids(object: AudioObjectID, selector: u32, scope: u32) -> Vec<AudioObjectID> {
        let mut at = address(selector, scope);
        let mut size = 0_u32;
        // SAFETY: asks only for the size, into `size`.
        let status = unsafe {
            AudioObjectGetPropertyDataSize(
                object,
                NonNull::from(&mut at),
                0,
                std::ptr::null(),
                NonNull::from(&mut size),
            )
        };
        let count = size as usize / std::mem::size_of::<AudioObjectID>();
        if status != 0 || count == 0 {
            return Vec::new();
        }
        let mut ids = vec![0 as AudioObjectID; count];
        // SAFETY: `ids` holds `size` bytes, as the property reported.
        let status = unsafe {
            AudioObjectGetPropertyData(
                object,
                NonNull::from(&mut at),
                0,
                std::ptr::null(),
                NonNull::from(&mut size),
                NonNull::new(ids.as_mut_ptr().cast::<c_void>()).expect("a vector is non-null"),
            )
        };
        if status != 0 {
            return Vec::new();
        }
        ids.truncate(size as usize / std::mem::size_of::<AudioObjectID>());
        ids
    }

    /// A property that is a string, handed over by Core Audio.
    fn read_string(object: AudioObjectID, selector: u32) -> Option<CFRetained<CFString>> {
        let raw = read::<*const CFString>(
            object,
            selector,
            kAudioObjectPropertyScopeGlobal,
            std::ptr::null(),
        )?;
        // SAFETY: the bundle ID and device UID properties make the caller
        // responsible for releasing the string; taking it does, when dropped.
        NonNull::new(raw.cast_mut()).map(|raw| unsafe { CFRetained::from_raw(raw) })
    }

    /// A stream's format, as `AudioStreamBasicDescription` lays it out.
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct StreamFormat {
        sample_rate: f64,
        format_id: u32,
        format_flags: u32,
        bytes_per_packet: u32,
        frames_per_packet: u32,
        bytes_per_frame: u32,
        channels_per_frame: u32,
        bits_per_channel: u32,
        reserved: u32,
    }

    /// The channels of each of a device's input streams.
    fn input_channels(device: AudioObjectID) -> Vec<u32> {
        read_ids(device, kAudioDevicePropertyStreams, kAudioObjectPropertyScopeInput)
            .into_iter()
            .map(|stream| {
                read(
                    stream,
                    kAudioStreamPropertyVirtualFormat,
                    kAudioObjectPropertyScopeGlobal,
                    StreamFormat::default(),
                )
                .map_or(0, |f| f.channels_per_frame)
            })
            .collect()
    }

    fn streams(device: AudioObjectID, scope: u32) -> usize {
        read_ids(device, kAudioDevicePropertyStreams, scope).len()
    }

    /// The UID of a sound output with no inputs, to clock a tap: the default
    /// output when it has none, else the first such device there is.
    fn output_only_clock() -> Option<CFRetained<CFString>> {
        let output_only = |device: AudioObjectID| {
            streams(device, kAudioObjectPropertyScopeOutput) > 0
                && streams(device, kAudioObjectPropertyScopeInput) == 0
        };
        let default = read(
            SYSTEM,
            kAudioHardwarePropertyDefaultOutputDevice,
            kAudioObjectPropertyScopeGlobal,
            0 as AudioObjectID,
        )
        .filter(|&device| device != 0 && output_only(device));
        let device = default.or_else(|| {
            read_ids(SYSTEM, kAudioHardwarePropertyDevices, kAudioObjectPropertyScopeGlobal)
                .into_iter()
                .find(|&device| output_only(device))
        })?;
        read_string(device, kAudioDevicePropertyDeviceUID)
    }

    /// The path of a process's executable.
    fn executable(pid: i32) -> Option<String> {
        let mut buffer = vec![0_u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        // SAFETY: `buffer` holds the size passed.
        let written = unsafe {
            libc::proc_pidpath(
                pid,
                buffer.as_mut_ptr().cast::<c_void>(),
                u32::try_from(buffer.len()).ok()?,
            )
        };
        let written = usize::try_from(written).ok().filter(|&n| n > 0)?;
        buffer.truncate(written);
        String::from_utf8(buffer).ok()
    }

    /// `responsibility_get_pid_responsible_for_pid`: the process macOS
    /// holds responsible for another — the app a helper works for; -1 when
    /// it knows none. In libSystem, what the privacy prompts and Activity
    /// Monitor go by — and no part of what Apple promises to keep, so it is
    /// looked up as Nida runs, not linked: gone from some macOS to come,
    /// Nida starts all the same and lists a helper by itself, as before.
    fn who_answers() -> Option<unsafe extern "C" fn(libc::pid_t) -> libc::pid_t> {
        static FOUND: std::sync::OnceLock<Option<unsafe extern "C" fn(libc::pid_t) -> libc::pid_t>> =
            std::sync::OnceLock::new();
        *FOUND.get_or_init(|| {
            // SAFETY: looked up by name among what is loaded; a null answer
            // is no function, and the symbol, where it is, has this shape.
            unsafe {
                let found = libc::dlsym(
                    libc::RTLD_DEFAULT,
                    c"responsibility_get_pid_responsible_for_pid".as_ptr(),
                );
                (!found.is_null()).then(|| {
                    std::mem::transmute::<
                        *mut c_void,
                        unsafe extern "C" fn(libc::pid_t) -> libc::pid_t,
                    >(found)
                })
            }
        })
    }

    /// The process macOS holds responsible for `pid` — itself, when it
    /// answers for itself; none when macOS knows none (a system service).
    pub fn responsible_process(pid: i32) -> Option<i32> {
        let ask = who_answers()?;
        // SAFETY: takes a process's number and gives one, or -1.
        let responsible = unsafe { ask(pid) };
        (responsible > 0).then_some(responsible)
    }

    /// The bundle ID of the app bundle at `path`.
    fn bundle_id_at(path: &str) -> Option<String> {
        let bundle = NSBundle::bundleWithPath(&NSString::from_str(path))?;
        bundle.bundleIdentifier().map(|id| id.to_string())
    }

    /// Every process Core Audio knows — Nida itself left out, and its
    /// helpers that are no web talk's — as (its audio object, the bundle ID
    /// of the app it belongs to, making sound now). A helper is its app's,
    /// in the app or working for it (see [`super::listed_under`]); a process
    /// of no app goes by its own bundle ID.
    pub fn processes() -> Vec<(AudioObjectID, String, bool)> {
        autoreleasepool(|_| {
            let own = i32::try_from(std::process::id()).unwrap_or(-1);
            read_ids(
                SYSTEM,
                kAudioHardwarePropertyProcessObjectList,
                kAudioObjectPropertyScopeGlobal,
            )
            .into_iter()
            .filter_map(|process| {
                let pid = read(process, kAudioProcessPropertyPID, kAudioObjectPropertyScopeGlobal, -1_i32)?;
                if pid == own {
                    return None;
                }
                let own_id = read_string(process, kAudioProcessPropertyBundleID)
                    .map(|id| id.to_string())
                    .unwrap_or_default();
                // One of this Nida's web talks' WebKit processes, as its
                // WebKit named them: web talks' sound — not every app's
                // WebKit, nor another Nida's.
                let path = executable(pid);
                let app = if super::is_web_talks(pid, path.as_deref(), super::process_birth(pid)) {
                    super::WEB_TALKS.to_string()
                } else {
                    // Asked of macOS only for a program outside any app.
                    let responsible = if path.as_deref().and_then(owning_app).is_none() {
                        responsible_process(pid).filter(|responsible| *responsible != pid)
                    } else {
                        None
                    };
                    let this_nida_answers = responsible == Some(own);
                    let responsible = responsible.and_then(executable);
                    match super::listed_under(
                        path.as_deref(),
                        responsible.as_deref(),
                        this_nida_answers,
                    ) {
                        super::ListedUnder::App(app) => bundle_id_at(app).unwrap_or(own_id),
                        super::ListedUnder::ThisNida => return None,
                        super::ListedUnder::Itself => own_id,
                    }
                };
                let playing = read(
                    process,
                    kAudioProcessPropertyIsRunningOutput,
                    kAudioObjectPropertyScopeGlobal,
                    0_u32,
                )
                .is_some_and(|on| on != 0);
                Some((process, app, playing))
            })
            .collect()
        })
    }

    /// Whether a process named `name` — its program's file name, in any
    /// case — is running. An app's bundle ID can change from one version to
    /// the next (ATEM Setup's is com.blackmagic-design.Switchers.Setup on
    /// one Mac, com.blackmagic-design.atem.utility on another); its
    /// program's name stays.
    pub fn process_named(name: &str) -> bool {
        // SAFETY: with no buffer, proc_listallpids only counts.
        let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
        let Ok(count) = usize::try_from(count) else {
            return false;
        };
        // Room for processes started since they were counted.
        let mut pids: Vec<libc::pid_t> = vec![0; count + 64];
        let bytes =
            i32::try_from(pids.len() * std::mem::size_of::<libc::pid_t>()).unwrap_or(i32::MAX);
        // SAFETY: the buffer holds `bytes` bytes of pids.
        let listed = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
        let Ok(listed) = usize::try_from(listed) else {
            return false;
        };
        pids.truncate(listed);
        let mut buffer = [0_u8; 256];
        for pid in pids {
            // SAFETY: the buffer holds `buffer.len()` bytes.
            let len =
                unsafe { libc::proc_name(pid, buffer.as_mut_ptr().cast(), buffer.len() as u32) };
            let Some(found) = usize::try_from(len)
                .ok()
                .and_then(|len| buffer.get(..len))
                .and_then(|bytes| std::str::from_utf8(bytes).ok())
            else {
                continue;
            };
            if found.eq_ignore_ascii_case(name) {
                return true;
            }
        }
        false
    }

    /// What an app calls itself, from its bundle; its bundle ID otherwise.
    pub fn app_name(bundle_id: &str) -> String {
        use objc2_app_kit::NSRunningApplication;
        if bundle_id == super::WEB_TALKS {
            return "Nida web talks".to_string();
        }
        autoreleasepool(|_| {
            let id = NSString::from_str(bundle_id);
            let apps = NSRunningApplication::runningApplicationsWithBundleIdentifier(&id);
            // Named by one that is an app. A helper in no app — what is
            // still listed by itself — calls itself after the app it works
            // for ("Nida Graphics and Media", of every app's WebKit): its
            // bundle ID says what it is.
            apps.iter()
                .find(|app| {
                    // By its program, or its bundle where macOS gives no
                    // program for it (Codex).
                    let program = app.executableURL().and_then(|at| at.path());
                    let bundle = app.bundleURL().and_then(|at| at.path());
                    [program, bundle]
                        .into_iter()
                        .flatten()
                        .any(|at| owning_app(&at.to_string()).is_some())
                })
                .and_then(|app| app.localizedName())
                .map_or_else(|| bundle_id.to_string(), |name| name.to_string())
        })
    }

    fn cf_key(key: &CStr) -> CFRetained<CFString> {
        CFString::from_str(key.to_str().unwrap_or_default())
    }

    /// An app's sound, tapped: the tap, the private device it is read through
    /// and that device's name. Dropping it takes both away and gives the app
    /// its speakers back.
    pub struct Tap {
        process: AudioObjectID,
        aggregate: AudioObjectID,
        device: String,
        /// What the tap was made from: changed and given again to mute the
        /// app or not (see [`Self::set_muted`]).
        description: Retained<CATapDescription>,
    }

    /// Muted on the Mac's own speakers while tapped, or not at all.
    fn behaviour(muted: bool) -> CATapMuteBehavior {
        if muted {
            CATapMuteBehavior::MutedWhenTapped
        } else {
            CATapMuteBehavior::Unmuted
        }
    }

    impl Tap {
        /// Tap the processes `processes` of the app `bundle_id` — `muted` on
        /// the Mac's own speakers while tapped, or not.
        ///
        /// # Errors
        ///
        /// When there is nothing to tap, no output without inputs to clock
        /// it, Core Audio refuses the tap or its device, or the device holds
        /// more than the tap's sound.
        pub fn create(bundle_id: &str, processes: &[AudioObjectID], muted: bool) -> Result<Self> {
            if processes.is_empty() {
                bail!("{bundle_id} is not running");
            }
            autoreleasepool(|_| {
                let clock = output_only_clock()
                    .context("no sound output without inputs of its own to clock it")?;
                let numbers: Vec<Retained<NSNumber>> =
                    processes.iter().map(|&p| NSNumber::new_u32(p)).collect();
                let list = NSArray::from_retained_slice(&numbers);
                // SAFETY: a fresh description, from a list of process objects.
                let description = unsafe {
                    CATapDescription::initStereoMixdownOfProcesses(CATapDescription::alloc(), &list)
                };
                // SAFETY: plain setters on the description made above.
                unsafe {
                    description.setName(&NSString::from_str(&format!("Nida: {bundle_id}")));
                    description.setPrivate(true);
                    description.setMuteBehavior(behaviour(muted));
                }
                let mut tap: AudioObjectID = 0;
                // SAFETY: the description is valid; `tap` receives its object.
                let status = unsafe { AudioHardwareCreateProcessTap(Some(&description), &raw mut tap) };
                if status != 0 {
                    bail!("the tap was refused (status {status})");
                }
                // SAFETY: the description's UUID, a plain getter.
                let tap_uid = unsafe { description.UUID() }.UUIDString().to_string();
                let made = aggregate(bundle_id, &clock, &tap_uid).and_then(|(aggregate, device)| {
                    let channels = input_channels(aggregate);
                    if only_the_tap(&channels) {
                        Ok(Self {
                            process: tap,
                            aggregate,
                            device,
                            description: description.clone(),
                        })
                    } else {
                        // SAFETY: the device made just above.
                        unsafe { AudioHardwareDestroyAggregateDevice(aggregate) };
                        bail!("its device has input channels {channels:?}, not only the tap's two")
                    }
                });
                if made.is_err() {
                    // SAFETY: the tap made above, in no device now.
                    unsafe { AudioHardwareDestroyProcessTap(tap) };
                }
                made
            })
        }

        /// The name of the device the tap is read through: this tap's alone.
        pub fn device(&self) -> &str {
            &self.device
        }

        /// Mute the app on the Mac's own speakers while tapped, or give them
        /// back — the tap and its sound go on.
        ///
        /// # Errors
        ///
        /// When Core Audio refuses the changed description.
        pub fn set_muted(&mut self, muted: bool) -> Result<()> {
            // SAFETY: a plain setter on the description this tap was made from.
            unsafe { self.description.setMuteBehavior(behaviour(muted)) };
            let at = address(kAudioTapPropertyDescription, kAudioObjectPropertyScopeGlobal);
            let description: *const CATapDescription = Retained::as_ptr(&self.description);
            let size = u32::try_from(std::mem::size_of::<*const CATapDescription>())?;
            // SAFETY: the tap this value made; the property takes a pointer to
            // its description, which `description` is, `size` bytes of it.
            let status = unsafe {
                AudioObjectSetPropertyData(
                    self.process,
                    NonNull::from(&at),
                    0,
                    std::ptr::null(),
                    size,
                    NonNull::from(&description).cast(),
                )
            };
            if status != 0 {
                bail!("the tap's mute could not be changed (status {status})");
            }
            Ok(())
        }
    }

    /// The private device a tap is read through, clocked by `clock`, and its
    /// name — numbered, so two taps of one app are never confused.
    fn aggregate(
        bundle_id: &str,
        clock: &CFString,
        tap_uid: &str,
    ) -> Result<(AudioObjectID, String)> {
        use std::sync::atomic::{AtomicU32, Ordering};
        static MADE: AtomicU32 = AtomicU32::new(0);
        let number = MADE.fetch_add(1, Ordering::Relaxed);
        let device = format!("{} ({number})", device_name(bundle_id));
        let sub = CFDictionary::<CFString, CFType>::from_slices(
            &[&*cf_key(kAudioSubDeviceUIDKey)],
            &[clock.as_ref()],
        );
        let subs = CFArray::<CFDictionary>::from_objects(&[sub.as_ref()]);
        let tap_uid = CFString::from_str(tap_uid);
        let one = CFNumber::new_i32(1);
        let zero = CFNumber::new_i32(0);
        let tap = CFDictionary::<CFString, CFType>::from_slices(
            &[
                &*cf_key(kAudioSubTapUIDKey),
                &*cf_key(kAudioSubTapDriftCompensationKey),
            ],
            &[tap_uid.as_ref(), one.as_ref()],
        );
        let taps = CFArray::<CFDictionary>::from_objects(&[tap.as_ref()]);
        let name = CFString::from_str(&device);
        let uid = CFString::from_str(&format!(
            "lt.proconf.nida.appsound.{bundle_id}.{}.{number}",
            std::process::id(),
        ));
        let keys = [
            cf_key(kAudioAggregateDeviceNameKey),
            cf_key(kAudioAggregateDeviceUIDKey),
            cf_key(kAudioAggregateDeviceIsPrivateKey),
            cf_key(kAudioAggregateDeviceIsStackedKey),
            cf_key(kAudioAggregateDeviceTapAutoStartKey),
            cf_key(kAudioAggregateDeviceMainSubDeviceKey),
            cf_key(kAudioAggregateDeviceSubDeviceListKey),
            cf_key(kAudioAggregateDeviceTapListKey),
        ];
        let keys: Vec<&CFString> = keys.iter().map(|k| &**k).collect();
        let values: [&CFType; 8] = [
            name.as_ref(),
            uid.as_ref(),
            one.as_ref(),
            zero.as_ref(),
            one.as_ref(),
            clock.as_ref(),
            subs.as_ref(),
            taps.as_ref(),
        ];
        let description = CFDictionary::from_slices(&keys, &values);
        let mut aggregate: AudioObjectID = 0;
        // SAFETY: a complete aggregate description; `aggregate` receives its
        // object.
        let status = unsafe {
            AudioHardwareCreateAggregateDevice(description.as_opaque(), NonNull::from(&mut aggregate))
        };
        if status != 0 {
            bail!("its device was refused (status {status})");
        }
        Ok((aggregate, device))
    }

    impl Drop for Tap {
        fn drop(&mut self) {
            // SAFETY: the device and tap this value made; the device goes
            // first, as it holds the tap.
            unsafe {
                AudioHardwareDestroyAggregateDevice(self.aggregate);
                AudioHardwareDestroyProcessTap(self.process);
            }
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod other {
    use anyhow::{bail, Result};

    /// No app's sound can be taken here: no processes are listed.
    pub fn processes() -> Vec<(u32, String, bool)> {
        Vec::new()
    }

    pub fn app_name(bundle_id: &str) -> String {
        bundle_id.to_string()
    }

    /// No process is looked for here.
    pub fn process_named(_name: &str) -> bool {
        false
    }

    /// Only macOS can tap an app's sound.
    pub struct Tap;

    impl Tap {
        /// # Errors
        ///
        /// Always: only macOS taps an app's sound.
        pub fn create(_bundle_id: &str, _processes: &[u32], _muted: bool) -> Result<Self> {
            bail!("an app's sound can be taken only on macOS")
        }

        pub fn device(&self) -> &str {
            ""
        }

        /// # Errors
        ///
        /// Never: there is no tap here.
        pub fn set_muted(&mut self, _muted: bool) -> Result<()> {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {

    /// A process is found by its program's name, in any case; a name no
    /// process has is not.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_process_is_found_by_its_name_in_any_case() {
        let mut child = std::process::Command::new("sleep")
            .arg("5")
            .spawn()
            .expect("sleep starts");
        // Another started after it: it is not the newest process listed.
        let mut later = std::process::Command::new("cat")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .expect("cat starts");
        let found = super::process_named("SLEEP");
        for process in [&mut child, &mut later] {
            let _ = process.kill();
            let _ = process.wait();
        }
        assert!(found, "sleep, asked for as SLEEP");
        assert!(!super::process_named("no-such-program-nida"));
    }
    use super::{
        apps_of, device_name, is_web_talks, is_webkit_helper, listed_under, only_the_tap,
        owning_app, process_birth, set_web_talk_pids, ListedUnder,
    };

    /// A program outside any app that works for an app is listed under that
    /// app: `WebKit`'s helper that plays Safari's pages' sound is Safari's.
    /// Listed by itself it was every app's `WebKit` together, and Safari,
    /// picked as an input, was silent.
    #[test]
    fn a_helper_outside_any_app_is_the_app_it_works_for() {
        let gpu = "/System/Library/Frameworks/WebKit.framework/Versions/A/XPCServices/com.apple.WebKit.GPU.xpc/Contents/MacOS/com.apple.WebKit.GPU";
        let safari = "/Applications/Safari.app/Contents/MacOS/Safari";
        assert_eq!(
            listed_under(Some(gpu), Some(safari), false),
            ListedUnder::App("/Applications/Safari.app")
        );
        // A program in an app is that app's, whoever answers for it — this
        // Nida included.
        let helper = "/Applications/Google Chrome.app/Contents/Frameworks/Google Chrome Framework.framework/Helpers/Google Chrome Helper.app/Contents/MacOS/Google Chrome Helper";
        for this_nida_answers in [false, true] {
            assert_eq!(
                listed_under(Some(helper), Some(safari), this_nida_answers),
                ListedUnder::App("/Applications/Google Chrome.app")
            );
        }
        // A helper this very Nida answers for, and no web talk's, is Nida's
        // own sound: no input to it — whether Nida runs from an app or not.
        let nida = "/Applications/Nida.app/Contents/MacOS/nida";
        assert_eq!(listed_under(Some(gpu), Some(nida), true), ListedUnder::ThisNida);
        let built = "/Users/kj/varda/target/release/varda";
        assert_eq!(listed_under(Some(gpu), Some(built), true), ListedUnder::ThisNida);
        // Another Nida's is that Nida's — started from the same app too:
        // told apart by which process answers, not by the app (Codex).
        assert_eq!(
            listed_under(Some(gpu), Some(nida), false),
            ListedUnder::App("/Applications/Nida.app")
        );
        // A tool run from a terminal is the terminal's.
        let terminal = "/System/Applications/Utilities/Terminal.app/Contents/MacOS/Terminal";
        assert_eq!(
            listed_under(Some("/usr/bin/afplay"), Some(terminal), false),
            ListedUnder::App("/System/Applications/Utilities/Terminal.app")
        );
        // No app answers for it — a service of the system's, another
        // Nida run from no app and its helper, a process macOS cannot name:
        // by its own bundle ID, as before.
        assert_eq!(listed_under(Some("/usr/sbin/coreaudiod"), None, false), ListedUnder::Itself);
        assert_eq!(listed_under(Some(gpu), Some(built), false), ListedUnder::Itself);
        assert_eq!(listed_under(Some(gpu), None, false), ListedUnder::Itself);
        assert_eq!(listed_under(None, None, false), ListedUnder::Itself);
    }

    /// macOS says which process answers for another: a program this test
    /// starts is answered for by whoever answers for the test.
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_says_who_answers_for_a_process() {
        let me = i32::try_from(std::process::id()).unwrap();
        let mut child = std::process::Command::new("sleep")
            .arg("5")
            .spawn()
            .expect("sleep starts");
        let childs = super::responsible_process(i32::try_from(child.id()).unwrap());
        let mine = super::responsible_process(me);
        let _ = child.kill();
        let _ = child.wait();
        assert!(mine.is_some(), "this test has one, itself if no other");
        assert_eq!(childs, mine);
        assert_eq!(super::responsible_process(-5), None);
    }

    /// A process's start is told, and is its own: this test's process has
    /// one, and it stays the same.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_process_is_told_apart_by_when_it_started() {
        let me = i32::try_from(std::process::id()).unwrap();
        let born = process_birth(me);
        assert!(born.is_some());
        assert_eq!(process_birth(me), born);
        assert_eq!(process_birth(-5), None);
    }

    /// Web talks' sound is this Nida's own `WebKit` processes, as its
    /// `WebKit` named them: never another app's or another Nida's `WebKit`,
    /// never a number reused by another program.
    #[test]
    fn web_talks_sound_is_this_nidas_own_webkit_processes_only() {
        let gpu = "/System/Volumes/Preboot/Cryptexes/OS/System/Library/Frameworks/WebKit.framework/Versions/A/XPCServices/com.apple.WebKit.GPU.xpc/Contents/MacOS/com.apple.WebKit.GPU";
        set_web_talk_pids([(4242, Some(100))].into_iter().collect());
        assert!(is_web_talks(4242, Some(gpu), Some(100)));
        assert!(!is_web_talks(4343, Some(gpu), Some(100)), "another app's, or Nida's, WebKit");
        assert!(
            !is_web_talks(4242, Some(gpu), Some(200)),
            "the number reused since by another WebKit"
        );
        assert!(!is_web_talks(4242, Some("/usr/bin/afplay"), Some(100)), "by another program");
        assert!(!is_web_talks(4242, None, Some(100)));
        set_web_talk_pids(std::collections::BTreeMap::new());
        assert!(!is_web_talks(4242, Some(gpu), Some(100)), "no pages open");
    }

    /// Only `WebKit`'s own helpers count as web talks' sound — as this macOS
    /// keeps them (measured on the mini, 2026-10-26), or from a cryptex —
    /// never a player started from the same terminal as Nida.
    #[test]
    fn only_webkits_own_helpers_are_web_talks_sound() {
        for helper in [
            "/System/Library/Frameworks/WebKit.framework/Versions/A/XPCServices/com.apple.WebKit.GPU.xpc/Contents/MacOS/com.apple.WebKit.GPU",
            "/System/Library/Frameworks/WebKit.framework/Versions/A/XPCServices/com.apple.WebKit.WebContent.xpc/Contents/MacOS/com.apple.WebKit.WebContent",
            "/System/Volumes/Preboot/Cryptexes/OS/System/Library/Frameworks/WebKit.framework/Versions/A/XPCServices/com.apple.WebKit.GPU.xpc/Contents/MacOS/com.apple.WebKit.GPU",
        ] {
            assert!(is_webkit_helper(helper), "{helper}");
        }
        for other in [
            "/usr/bin/afplay",
            "/opt/homebrew/bin/mpv",
            "/Applications/Safari.app/Contents/MacOS/Safari",
            "/Users/x/com.apple.WebKit.GPU",
            "/System/Library/Frameworks/WebKit.framework/Versions/A/WebKit",
        ] {
            assert!(!is_webkit_helper(other), "{other}");
        }
    }

    /// A process belongs to the outermost app in its path: a helper to its
    /// app, Chrome Canary to itself and not to Chrome, a system service to
    /// no app.
    #[test]
    fn a_process_belongs_to_the_outermost_app_in_its_path() {
        assert_eq!(
            owning_app("/Applications/Google Chrome.app/Contents/Frameworks/Google Chrome Framework.framework/Helpers/Google Chrome Helper.app/Contents/MacOS/Google Chrome Helper"),
            Some("/Applications/Google Chrome.app")
        );
        assert_eq!(
            owning_app("/Applications/Google Chrome Canary.app/Contents/MacOS/Google Chrome Canary"),
            Some("/Applications/Google Chrome Canary.app")
        );
        assert_eq!(
            owning_app("/Applications/Microsoft Teams.app/Contents/Helpers/Microsoft Teams WebView.app/Contents/MacOS/Microsoft Teams WebView"),
            Some("/Applications/Microsoft Teams.app")
        );
        assert_eq!(
            owning_app("/System/Library/Frameworks/WebKit.framework/Versions/A/XPCServices/com.apple.WebKit.GPU.xpc/Contents/MacOS/com.apple.WebKit.GPU"),
            None
        );
        assert_eq!(owning_app("/Applications/zoom.us.app"), Some("/Applications/zoom.us.app"));
        assert_eq!(owning_app("/Applications/Old.APP/Contents/MacOS/Old"), Some("/Applications/Old.APP"));
    }

    /// One entry an app, making sound when any of its processes is; those
    /// making sound first; nameless processes left out.
    #[test]
    fn each_app_is_listed_once_the_playing_first() {
        let processes = [
            ("com.google.Chrome".to_string(), false),
            ("com.google.Chrome".to_string(), true),
            ("com.google.Chrome.canary".to_string(), false),
            ("us.zoom.xos".to_string(), false),
            (String::new(), true),
        ];
        assert_eq!(
            apps_of(&processes),
            [
                ("com.google.Chrome".to_string(), true),
                ("com.google.Chrome.canary".to_string(), false),
                ("us.zoom.xos".to_string(), false),
            ]
        );
    }

    /// A tap's device is used only when its input is the tap's two channels.
    #[test]
    fn a_taps_device_must_hold_only_the_tap() {
        assert!(only_the_tap(&[2]));
        assert!(!only_the_tap(&[2, 2]), "an interface's inputs beside it");
        assert!(!only_the_tap(&[]));
    }

    #[test]
    fn an_app_is_listed_under_its_own_device_name() {
        assert_eq!(device_name("us.zoom.xos"), "App sound: us.zoom.xos");
    }
}
