//! Nida Audio: Nida's own loopback sound device (`macos/nida-audio`).
//!
//! A bus that **Plays on** "Nida Audio" is heard by another program — a
//! browser, Zoom, Teams — as a microphone of that name. The device is a
//! sound driver of the Mac's (`NidaAudio.driver`), which the Mac's sound
//! server loads from `/Library/Audio/Plug-Ins/HAL` when it starts: it has to
//! be put there once, with the Mac's password, and is there after the Mac is
//! next restarted.
//!
//! This module knows where the driver lies in the app, whether the one
//! installed is the same, and how to ask the Mac to install it. It plays no
//! sound: to the mixer, Nida Audio is a sound device like any other.
//!
//! # What the install is and is not proof against
//!
//! The install runs one script as the Mac's administrator ([`INSTALL_SH`]).
//!
//! - **Nida.app changed on the disk before Nida was started** — by whoever
//!   may write it: NOT defended. That writer owns Nida's program, and with it
//!   the script and everything it checks; it is so for every app a user can
//!   write that asks for the Mac's password.
//! - **The driver in the app changed while a good Nida runs**: defended. The
//!   running Nida has its signer compiled in (`NIDA_AUDIO_TEAM_ID` when the
//!   kit was built; a build without it installs nothing), and what is
//!   installed is a copy checked against that signer after it was copied to
//!   a place only the administrator writes.
//! - **Accidents** — a damaged or half-copied driver, a step that fails, two
//!   installs at once, the install stopped half-way: never half a driver
//!   where the sound server looks, and the driver that was on the Mac is
//!   never destroyed before the new one is in its place.
//! - **The Mac losing power during the install**: NOT fully defended. The
//!   script asks the disk to write the copy out before the swap and again
//!   after it (`sync`), but a shell can only ask, not wait until the disk
//!   has done it: power lost within moments of the swap can leave the new
//!   driver's name in place with part of its bytes missing, the old one
//!   already cleared away. Such a driver is not the one in the app any
//!   more — every file of it is compared, not its program alone: Nida
//!   shows it as differing and offers to put its own in its place, which
//!   puts it right. (What the Mac's sound server makes of a
//!   damaged driver at its next start has not been tried.) It stays where it
//!   was — or, when the swap itself is cut off with its first rename done
//!   and its second not (power lost just then and the disk keeping the one
//!   and not the other, the install killed outright, or a move back that
//!   fails), it is kept in a folder beside the drivers' folder, the place
//!   is empty, and Nida offers the install again.
//! - **Other software writing the driver's place as the administrator at the
//!   same instant**: not defended.

use std::path::{Path, PathBuf};

/// The devices the driver makes, by the names they are listed under.
pub const DEVICES: [&str; 2] = ["Nida Audio", "Nida Audio 2"];

/// The folder the Mac's sound server loads its drivers from.
const HAL: &str = "/Library/Audio/Plug-Ins/HAL";

/// The driver's bundle, by name.
const BUNDLE: &str = "NidaAudio.driver";

/// The driver's program inside its bundle.
const PROGRAM: &str = "Contents/MacOS/NidaAudio";

/// No file of a driver is anywhere near this big (its program is some
/// 60 KB): a file that is, is not read to be compared.
const PROGRAM_AT_MOST: u64 = 8 * 1024 * 1024;

/// A driver's bundle has three files (its program, what names its factory
/// to the sound server, its code signature's seal): one with more entries
/// than this in it is not listed further — it is not Nida's.
const ENTRIES_AT_MOST: usize = 64;

/// The driver's signer, as this Nida was built to know it: the team of the
/// Developer ID the kit's driver is signed with. A build that was not told
/// (`NIDA_AUDIO_TEAM_ID` at compile time) carries no driver it would install.
const TEAM: Option<&str> = option_env!("NIDA_AUDIO_TEAM_ID");

/// What a driver's code signature must satisfy to be installed: it is Nida
/// Audio, and signed with a Developer ID of `team`. `None` for a team that
/// is not one (ten letters and digits).
#[must_use]
pub fn requirement(team: &str) -> Option<String> {
    (team.len() == 10
        && team
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit()))
    .then(|| {
        format!(
            "identifier \"lt.proconf.nida.audio\" and anchor apple generic and \
                 certificate 1[field.1.2.840.113635.100.6.2.6] and \
                 certificate leaf[field.1.2.840.113635.100.6.1.13] and \
                 certificate leaf[subject.OU] = \"{team}\""
        )
    })
}

/// Whether a sound device of this name is one of Nida Audio's.
#[must_use]
pub fn is_ours(device: &str) -> bool {
    DEVICES.contains(&device)
}

/// Whether Nida Audio is on this Mac.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// This build of Nida carries no driver (a development build, or not a
    /// Mac): nothing to install.
    #[default]
    NotInThisBuild,
    /// The driver is in the app and not on the Mac.
    NotInstalled,
    /// The driver on the Mac is the one in the app.
    Installed,
    /// A driver is on the Mac, and it is not the one in this app (an older
    /// or a newer Nida put it there).
    Differs,
}

/// The driver inside the running app (`Nida.app/Contents/Resources`), if
/// this build has one — and knows who signed it.
#[must_use]
pub fn bundled() -> Option<PathBuf> {
    TEAM.and_then(requirement)?;
    let program = std::env::current_exe().ok()?;
    let program = program.canonicalize().unwrap_or(program);
    let driver = program
        .parent()?
        .parent()?
        .join("Resources/NidaAudio.driver");
    // A real folder with a program in it — not a link to one: the installer
    // would refuse that, so it is not offered.
    let real = std::fs::symlink_metadata(&driver).is_ok_and(|there| there.is_dir());
    (real && driver.join(PROGRAM).is_file()).then_some(driver)
}

/// Whether Nida Audio is on this Mac. Reads a few small files: not for the
/// frame's thread.
#[must_use]
pub fn state() -> State {
    state_of(bundled().as_deref(), &Path::new(HAL).join(BUNDLE))
}

fn state_of(bundled: Option<&Path>, installed: &Path) -> State {
    let Some(bundled) = bundled else {
        return State::NotInThisBuild;
    };
    // Not installed only when nothing at all is in the driver's place;
    // a place that cannot be looked at, or holds what is not a real folder
    // (a link to one among them), holds something that differs.
    match std::fs::symlink_metadata(installed) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return State::NotInstalled,
        Ok(there) if there.is_dir() => {}
        _ => return State::Differs,
    }
    // The driver on the Mac is this Nida's when it holds the same folders
    // and files — no fewer, no more — each file the same byte for byte: a
    // driver damaged in any part of it, or with anything added to it,
    // differs.
    let (Some(ours), Some(theirs)) = (entries(bundled), entries(installed)) else {
        return State::Differs;
    };
    let same = ours == theirs
        && ours.contains(&(PathBuf::from(PROGRAM), false))
        && ours.iter().filter(|(_, folder)| !folder).all(|(file, _)| {
            match (small(&bundled.join(file)), small(&installed.join(file))) {
                (Some(ours), Some(theirs)) => ours == theirs,
                _ => false,
            }
        });
    if same {
        State::Installed
    } else {
        State::Differs
    }
}

/// Everything in a bundle, by its path inside it, and whether it is a
/// folder — `None` for what is not a real folder itself, cannot be listed,
/// or holds more than a driver does (it is then not walked further).
fn entries(bundle: &Path) -> Option<std::collections::BTreeSet<(PathBuf, bool)>> {
    if !std::fs::symlink_metadata(bundle).ok()?.is_dir() {
        return None;
    }
    let mut found = std::collections::BTreeSet::new();
    let mut folders = vec![PathBuf::new()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(bundle.join(&folder)).ok()? {
            let entry = entry.ok()?;
            if found.len() >= ENTRIES_AT_MOST {
                return None;
            }
            let inside = folder.join(entry.file_name());
            // A link is an entry of its own, never followed.
            let is_folder = entry.file_type().ok()?.is_dir();
            found.insert((inside.clone(), is_folder));
            if is_folder {
                folders.push(inside);
            }
        }
    }
    Some(found)
}

/// A plain file of a driver's size, read whole — `None` for anything else
/// there (a folder, a link, a pipe, a file that is or grows bigger), which
/// is read no further than that size and never waited on.
fn small(path: &Path) -> Option<Vec<u8>> {
    use std::io::Read;
    if !std::fs::symlink_metadata(path).ok()?.is_file() {
        return None;
    }
    // Opened without waiting: a pipe put there meanwhile would otherwise
    // hold the open till somebody wrote to it.
    let mut open = std::fs::OpenOptions::new();
    open.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut open, libc::O_NONBLOCK);
    let file = open.open(path).ok()?;
    let facts = file.metadata().ok()?;
    if !facts.is_file() || facts.len() > PROGRAM_AT_MOST {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(PROGRAM_AT_MOST + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= PROGRAM_AT_MOST).then_some(bytes)
}

/// How an install ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The driver is in place; the device is there once the Mac's sound
    /// server has started again (a restart of the Mac).
    Installed,
    /// The password was not given.
    Declined,
}

/// Put the driver where the Mac's sound server finds it. macOS asks for the
/// Mac's password in its own window, and this waits for it: never on the
/// frame's thread.
///
/// # Errors
///
/// When this build has no driver, or the Mac would not install it — the
/// driver that was there is then still there, or (the swap cut off and the
/// move back failing) kept in a folder beside the drivers' folder, which
/// the error names.
pub fn install() -> Result<Outcome, String> {
    let (Some(driver), Some(signer)) = (bundled(), TEAM.and_then(requirement)) else {
        return Err("This build of Nida has no Nida Audio in it".into());
    };
    let script = install_script(&driver, Path::new(HAL), "root:wheel", &signer, true)?;
    let output = std::process::Command::new("/usr/bin/osascript")
        .arg("-e")
        .arg(&script)
        .output()
        .map_err(|e| format!("The Mac's password window could not be shown: {e}"))?;
    if output.status.success() {
        return Ok(Outcome::Installed);
    }
    let said = String::from_utf8_lossy(&output.stderr);
    if said.contains("-128") || said.contains("User canceled") {
        Ok(Outcome::Declined)
    } else {
        Err(format!(
            "The Mac would not install Nida Audio: {}",
            said.trim()
        ))
    }
}

/// What the Mac's administrator runs to install the driver. Its text is
/// fixed — nothing of this Mac is written into it; it is GIVEN `$1` the
/// driver to install, `$2` the folder the sound server loads drivers from,
/// `$3` whose the installed driver is to be, `$4` what its code signature
/// must satisfy ([`requirement`]).
///
/// 1. One install at a time: the script itself opens a lock file beside `$2`
///    (the administrator's alone) and locks it (`lockf` on its own
///    descriptor). The lock is this script's for as long as it or anything
///    it started lives, and the system lets go of it when they end, however
///    they end; a second install meanwhile is turned away at once.
/// 2. The driver is copied to a folder of the administrator's own, made
///    beside `$2` — not where the sound server looks, and on the same disk:
///    were it not (a drivers' folder that is a disk of its own), nothing is
///    installed, as a move across disks is a copy that can stop half-way.
/// 3. The copy must be a real folder holding nothing but folders and plain
///    files (no link out of it), is made the system's, and its code
///    signature is checked there against `$4`: the copy checked is the copy
///    installed, whatever happens to the app meanwhile.
/// 4. Only then — and from here not stopped by a hang-up, an interrupt or a
///    polite kill — is the driver on the Mac moved aside (into that folder)
///    and this one moved into its place: two renames, one after the other.
///    Should the second fail, or something else be in the place by then, the
///    old one is moved back if its place is still free. (A move that did
///    its rename and was killed before it could say so counts as done: what
///    is in the place decides, not what the move answered.)
/// 5. On the way out, whatever happened: the folder is cleared away UNLESS
///    it holds the old driver and no driver is in the place — then it is
///    kept, and named. The old driver is so never destroyed before a driver
///    is where the sound server looks.
///
/// Whatever is refused or fails before step 4, the driver that was there is
/// untouched. A shell has no way to exchange two folders in one step: cut
/// off between the two renames the Mac has no Nida Audio (the old one kept
/// beside the folder), and Nida offers the install again.
pub const INSTALL_SH: &str = "set -e; umask 022; \
    place=\"$2/NidaAudio.driver\"; \
    beside=$(/usr/bin/dirname \"$2\"); \
    /bin/mkdir -p \"$2\"; \
    umask 077; exec 9>>\"$beside/.nida-audio.lock\"; \
    /bin/chmod 600 \"$beside/.nida-audio.lock\"; \
    /usr/bin/lockf -s -t 0 9; \
    umask 022; \
    stage=$(/usr/bin/mktemp -d \"$beside/.nida-audio.XXXXXX\"); \
    trap 'if { [ -e \"$stage/replaced\" ] || [ -L \"$stage/replaced\" ]; } && \
    [ ! -e \"$place/Contents/Info.plist\" ]; then \
    echo \"Nida Audio: the driver that was installed is kept in $stage\" >&2 || true; \
    else /bin/rm -rf \"$stage\" || true; fi' EXIT; \
    here=$(/usr/bin/stat -L -f %d \"$stage\"); \
    there=$(/usr/bin/stat -L -f %d \"$2\"); \
    [ \"$here\" = \"$there\" ]; \
    new=\"$stage/NidaAudio.driver\"; \
    /bin/cp -R \"$1\" \"$new\"; \
    if [ ! -d \"$new\" ] || [ -L \"$new\" ]; then exit 1; fi; \
    other=$(/usr/bin/find \"$new\" ! -type d ! -type f -print -quit); \
    [ -z \"$other\" ]; \
    /usr/sbin/chown -R \"$3\" \"$new\"; \
    /bin/chmod -R go-w \"$new\"; \
    /usr/bin/codesign --verify --strict \"-R=$4\" \"$new\"; \
    /bin/sync; \
    trap '' HUP INT TERM; \
    if [ -e \"$place\" ] || [ -L \"$place\" ]; then /bin/mv \"$place\" \"$stage/replaced\"; fi; \
    if [ -e \"$place\" ] || [ -L \"$place\" ] || ! /bin/mv \"$new\" \"$place\"; then \
    if [ -e \"$new\" ] || [ ! -e \"$place/Contents/Info.plist\" ]; then \
    if { [ -e \"$stage/replaced\" ] || [ -L \"$stage/replaced\" ]; } && \
    [ ! -e \"$place\" ] && [ ! -L \"$place\" ]; then \
    /bin/mv \"$stage/replaced\" \"$place\" || true; fi; \
    exit 1; fi; fi; \
    /bin/sync";

/// The `AppleScript` that runs [`INSTALL_SH`] on `driver` — as the Mac's
/// administrator, macOS asking for the password in its own window, or
/// (for a test) as whoever runs it. The paths are not written into the
/// shell's text: `AppleScript` itself quotes each as one word for the shell.
///
/// # Errors
///
/// When a path cannot be given whole: not from the root, not Unicode, or
/// with a line break or other control character in a name.
pub fn install_script(
    driver: &Path,
    into: &Path,
    owner: &str,
    signer: &str,
    as_administrator: bool,
) -> Result<String, String> {
    let word = |path: &Path| -> Result<String, String> {
        let text = path
            .to_str()
            .filter(|t| path.is_absolute() && !t.chars().any(char::is_control))
            .ok_or("Nida is in a folder whose name cannot be given to the Mac's installer")?;
        Ok(literal(text))
    };
    let how = if as_administrator {
        " with prompt \"Nida installs Nida Audio, a sound device other apps take as a \
         microphone.\" with administrator privileges"
    } else {
        ""
    };
    Ok(format!(
        "do shell script \"/bin/sh -c \" & quoted form of {} & \" sh \" & quoted form of {} & \
         \" \" & quoted form of {} & \" \" & quoted form of {} & \" \" & quoted form of {}{how}",
        literal(INSTALL_SH),
        word(driver)?,
        word(into)?,
        literal(owner),
        literal(signer),
    ))
}

/// A text as an `AppleScript` string.
fn literal(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a_driver(folder: &Path, program: &[u8]) -> PathBuf {
        let driver = folder.join("NidaAudio.driver");
        std::fs::create_dir_all(driver.join("Contents/MacOS")).expect("folders");
        std::fs::write(driver.join(PROGRAM), program).expect("program");
        driver
    }

    #[test]
    fn the_devices_are_known_by_name() {
        assert!(is_ours("Nida Audio"));
        assert!(is_ours("Nida Audio 2"));
        assert!(!is_ours("Nida Audio 3"));
        assert!(!is_ours("NDI Audio"));
        assert!(!is_ours("nida audio"));
    }

    /// Installed means the SAME driver is on the Mac: one left by another
    /// Nida is said to differ, so it can be replaced.
    #[test]
    fn the_state_says_whether_the_same_driver_is_on_the_mac() {
        let app = tempfile::tempdir().expect("folder");
        let mac = tempfile::tempdir().expect("folder");
        let nowhere = mac.path().join("NidaAudio.driver");
        assert_eq!(state_of(None, &nowhere), State::NotInThisBuild);
        let ours = a_driver(app.path(), b"this build's");
        assert_eq!(state_of(Some(&ours), &nowhere), State::NotInstalled);
        let theirs = a_driver(mac.path(), b"another build's");
        assert_eq!(state_of(Some(&ours), &theirs), State::Differs);
        std::fs::write(theirs.join(PROGRAM), b"this build's").expect("program");
        assert_eq!(state_of(Some(&ours), &theirs), State::Installed);
        // No driver in the app: nothing is offered, whatever is on the Mac.
        assert_eq!(state_of(None, &theirs), State::NotInThisBuild);
    }

    /// What the administrator runs is one fixed text: a folder's name is
    /// never part of it, only a word given to it. A name that cannot be given
    /// whole is refused before anything is asked.
    #[test]
    fn the_install_script_is_fixed_and_the_paths_are_only_given_to_it() {
        let hal = Path::new("/Library/Audio/Plug-Ins/HAL");
        let odd =
            "/Users/a b/it's \"mine\" $(id) `id` \\/Nida.app/Contents/Resources/NidaAudio.driver";
        let signer = requirement("ABCDE12345").expect("a team");
        let script =
            install_script(Path::new(odd), hal, "root:wheel", &signer, true).expect("a script");
        assert!(script.starts_with(&format!(
            "do shell script \"/bin/sh -c \" & quoted form of {} & \" sh \" & quoted form of ",
            literal(INSTALL_SH)
        )));
        assert!(script.ends_with("with administrator privileges"));
        assert!(script.contains(
            "quoted form of \"/Users/a b/it's \\\"mine\\\" $(id) `id` \\\\/Nida.app/Contents/\
             Resources/NidaAudio.driver\" & "
        ));
        assert!(!INSTALL_SH.contains("Users") && !INSTALL_SH.contains('\\'));
        // Run as whoever runs it: nothing about an administrator in it.
        let plain =
            install_script(Path::new(odd), hal, "me:staff", &signer, false).expect("a script");
        assert!(!plain.contains("administrator"));
        assert!(plain.ends_with(&format!(
            "quoted form of \"me:staff\" & \" \" & quoted form of {}",
            literal(&signer)
        )));
        for refused in [
            "relative/NidaAudio.driver",
            "/a\nb/NidaAudio.driver",
            "/a\tb/x",
            "/a\rb/x",
        ] {
            assert!(
                install_script(Path::new(refused), hal, "root:wheel", &signer, true).is_err(),
                "{refused:?}"
            );
        }
    }

    /// The signer a driver must have is a Developer ID of one team, and Nida
    /// Audio by name; what is not a team's name makes no requirement (and
    /// can put nothing of its own into one).
    #[test]
    fn a_driver_must_be_nida_audio_signed_by_the_kits_own_team() {
        let signer = requirement("ABCDE12345").expect("a team");
        assert!(signer.starts_with("identifier \"lt.proconf.nida.audio\" and anchor apple generic"));
        assert!(signer.ends_with("certificate leaf[subject.OU] = \"ABCDE12345\""));
        // Apple's marks of a Developer ID: the intermediate's, and the leaf's.
        assert!(signer.contains("certificate 1[field.1.2.840.113635.100.6.2.6]"));
        assert!(signer.contains("certificate leaf[field.1.2.840.113635.100.6.1.13]"));
        for not_a_team in [
            "",
            "ABCDE1234",
            "ABCDE123456",
            "abcde12345",
            "ABCDE\"2345",
            "ABCDE 2345",
        ] {
            assert_eq!(requirement(not_a_team), None, "{not_a_team:?}");
        }
    }

    /// A pipe where the driver's program should be is not waited on: it
    /// differs, at once.
    #[cfg(unix)]
    #[test]
    fn a_pipe_in_the_drivers_place_is_not_waited_on() {
        let app = tempfile::tempdir().expect("folder");
        let mac = tempfile::tempdir().expect("folder");
        let ours = a_driver(app.path(), b"this build's");
        let theirs = mac.path().join("NidaAudio.driver");
        std::fs::create_dir_all(theirs.join("Contents/MacOS")).expect("folders");
        let pipe =
            std::ffi::CString::new(theirs.join(PROGRAM).to_str().expect("path")).expect("no nul");
        // SAFETY: a valid, NUL-terminated path; mkfifo makes a node there.
        assert_eq!(
            unsafe { libc::mkfifo(pipe.as_ptr(), 0o644) },
            0,
            "a pipe made"
        );
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(state_of(Some(&ours), &theirs));
        });
        assert_eq!(
            rx.recv_timeout(std::time::Duration::from_secs(5)),
            Ok(State::Differs),
            "answered without anybody writing to the pipe"
        );
    }

    /// The driver on the Mac is this Nida's only when EVERY file of it is
    /// the same: one whose Info.plist or seal lost bytes — its program
    /// whole — differs, and so does one with a file missing or a bundle
    /// with no program in it. (A power cut during an install can leave
    /// that; "differs" is what offers the repair.)
    #[test]
    fn a_driver_damaged_in_any_file_differs() {
        let app = tempfile::tempdir().expect("folder");
        let mac = tempfile::tempdir().expect("folder");
        let whole = |folder: &Path| {
            let driver = a_driver(folder, b"the program");
            std::fs::create_dir_all(driver.join("Contents/_CodeSignature")).expect("folder");
            std::fs::write(driver.join("Contents/Info.plist"), b"<plist>whole</plist>")
                .expect("written");
            std::fs::write(
                driver.join("Contents/_CodeSignature/CodeResources"),
                b"the seal",
            )
            .expect("written");
            driver
        };
        let ours = whole(app.path());
        let theirs = whole(mac.path());
        assert_eq!(state_of(Some(&ours), &theirs), State::Installed);
        std::fs::write(theirs.join("Contents/Info.plist"), b"<plist>who").expect("written");
        assert_eq!(
            state_of(Some(&ours), &theirs),
            State::Differs,
            "its Info.plist cut short"
        );
        std::fs::write(theirs.join("Contents/Info.plist"), b"<plist>whole</plist>")
            .expect("written");
        assert_eq!(state_of(Some(&ours), &theirs), State::Installed);
        std::fs::remove_file(theirs.join("Contents/_CodeSignature/CodeResources"))
            .expect("removed");
        assert_eq!(
            state_of(Some(&ours), &theirs),
            State::Differs,
            "its seal gone"
        );
        std::fs::write(
            theirs.join("Contents/_CodeSignature/CodeResources"),
            b"the seal",
        )
        .expect("written");
        std::fs::remove_file(theirs.join(PROGRAM)).expect("removed");
        assert_eq!(
            state_of(Some(&ours), &theirs),
            State::Differs,
            "no program in it"
        );
        // Nothing at all in the place: not installed.
        assert_eq!(
            state_of(Some(&ours), &mac.path().join("nothing.driver")),
            State::NotInstalled
        );
        // Whole again, and then with something ADDED to it: it differs.
        std::fs::write(theirs.join(PROGRAM), b"the program").expect("written");
        assert_eq!(state_of(Some(&ours), &theirs), State::Installed);
        std::fs::write(theirs.join("Contents/MacOS/another"), b"added").expect("written");
        assert_eq!(
            state_of(Some(&ours), &theirs),
            State::Differs,
            "a file added"
        );
        std::fs::remove_file(theirs.join("Contents/MacOS/another")).expect("removed");
        // A folder where a file of it should be, on the Mac and not in the
        // app (or the other way round), is not "the same nothing".
        std::fs::remove_file(theirs.join("Contents/_CodeSignature/CodeResources"))
            .expect("removed");
        std::fs::create_dir(theirs.join("Contents/_CodeSignature/CodeResources"))
            .expect("a folder");
        assert_eq!(
            state_of(Some(&ours), &theirs),
            State::Differs,
            "a folder for its seal"
        );
        // Something in the place that is not a bundle at all.
        let a_file = mac.path().join("a file.driver");
        std::fs::write(&a_file, b"not a folder").expect("written");
        assert_eq!(state_of(Some(&ours), &a_file), State::Differs);
        // A LINK in the place — to this very driver — is not the driver.
        #[cfg(unix)]
        {
            let link = mac.path().join("a link.driver");
            std::os::unix::fs::symlink(&ours, &link).expect("a link");
            assert_eq!(
                state_of(Some(&ours), &link),
                State::Differs,
                "a link to a driver"
            );
        }
        // An empty folder more in it, and it differs too.
        let other = tempfile::tempdir().expect("folder");
        let with_a_folder = whole(other.path());
        assert_eq!(state_of(Some(&ours), &with_a_folder), State::Installed);
        std::fs::create_dir(with_a_folder.join("Contents/Extra")).expect("a folder");
        assert_eq!(
            state_of(Some(&ours), &with_a_folder),
            State::Differs,
            "a folder added"
        );
    }

    /// What is on the Mac in the driver's place and is not a plain small
    /// file is never read: it differs.
    #[test]
    fn something_else_in_the_drivers_place_is_not_read() {
        let app = tempfile::tempdir().expect("folder");
        let mac = tempfile::tempdir().expect("folder");
        let ours = a_driver(app.path(), b"this build's");
        let theirs = mac.path().join("NidaAudio.driver");
        std::fs::create_dir_all(theirs.join(PROGRAM)).expect("a folder where the program is");
        assert_eq!(state_of(Some(&ours), &theirs), State::Differs);
        let other = tempfile::tempdir().expect("folder");
        let longer = a_driver(other.path(), b"this build's and more");
        assert_eq!(state_of(Some(&ours), &longer), State::Differs);
    }
}
