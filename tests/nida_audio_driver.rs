//! Nida Audio, the loopback sound device (`macos/nida-audio`): the driver is
//! built and then driven by a program that plays the Mac's sound server to it
//! (`host_test.c`) — every property of every object asked three ways, sound
//! played and heard back sample for sample, silence where nothing was
//! played, the clock against the Mac's. Nothing is installed and no sound is
//! made.
#![cfg(target_os = "macos")]

use std::path::Path;
use std::process::Command;

#[test]
fn the_loopback_driver_does_what_the_sound_server_asks() {
    let here = Path::new(env!("CARGO_MANIFEST_DIR"));
    let out = Path::new(env!("CARGO_TARGET_TMPDIR")).join("nida-audio");
    let run = Command::new(here.join("macos/nida-audio/test.sh"))
        .arg(&out)
        .output()
        .expect("macos/nida-audio/test.sh runs");
    let said = String::from_utf8_lossy(&run.stdout);
    let errors = String::from_utf8_lossy(&run.stderr);
    assert!(
        run.status.success() && said.contains("every check passed"),
        "the driver's checks:\n{said}\n{errors}"
    );
    // What was built is a bundle the sound server would load: its program
    // and the Info.plist that names its factory.
    let driver = out.join("NidaAudio.driver/Contents");
    assert!(driver.join("MacOS/NidaAudio").is_file());
    let plist = std::fs::read_to_string(driver.join("Info.plist")).expect("Info.plist");
    assert!(plist.contains("NidaAudio_Create"));
    // The plug-in type every AudioServerPlugIn is found by.
    assert!(plist.contains("443ABAB8-E7B3-491A-B985-BEB9187030DB"));
}

fn run(program: &str, args: &[&std::ffi::OsStr]) -> std::process::Output {
    Command::new(program)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("{program}: {e}"))
}

fn said(output: &std::process::Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// The installer itself — the script Nida has the Mac's administrator run —
/// run for real, as whoever runs this test, into a folder of the test's
/// own: through `osascript`, exactly as Nida starts it, from a folder whose
/// name is full of what a shell would take for its own.
///
/// A driver is installed only once its copy has been checked: one changed
/// after it was signed, one signed as something else and one never signed
/// are refused, and the driver that was there is still there, whole. A good
/// one replaces it. Nothing is left behind either way.
#[test]
fn the_installer_checks_the_driver_before_it_replaces_the_one_there() {
    let here = Path::new(env!("CARGO_MANIFEST_DIR"));
    let out = Path::new(env!("CARGO_TARGET_TMPDIR")).join("nida-audio-install");
    let _ = std::fs::remove_dir_all(&out);
    let app = out.join("it's \"Nida\" $(touch broke) `touch broke` \\ & ; app");
    let hal = out.join("the Mac's \"HAL\" $(touch broke)");
    std::fs::create_dir_all(&app).expect("folders");
    let built = run(
        here.join("macos/nida-audio/build.sh")
            .to_str()
            .expect("path"),
        &[app.as_os_str()],
    );
    assert!(built.status.success(), "{}", said(&built));
    let driver = app.join("NidaAudio.driver");
    let sign = |bundle: &Path, identifier: &str, more: &[&str]| {
        let mut args: Vec<&std::ffi::OsStr> = Vec::new();
        for word in ["--force", "--sign", "-", "--identifier", identifier] {
            args.push(word.as_ref());
        }
        for word in more {
            args.push(word.as_ref());
        }
        args.push(bundle.as_os_str());
        let signed = run("/usr/bin/codesign", &args);
        assert!(signed.status.success(), "{}", said(&signed));
    };
    let copy = |name: &str| {
        let folder = out.join(name);
        std::fs::create_dir_all(&folder).expect("folder");
        let copied = run(
            "/bin/cp",
            &[
                "-R".as_ref(),
                driver.as_os_str(),
                folder.join("NidaAudio.driver").as_os_str(),
            ],
        );
        assert!(copied.status.success(), "{}", said(&copied));
        folder.join("NidaAudio.driver")
    };
    let me = {
        let name = run("/usr/bin/id", &["-un".as_ref()]);
        let group = run("/usr/bin/id", &["-gn".as_ref()]);
        format!(
            "{}:{}",
            String::from_utf8_lossy(&name.stdout).trim(),
            String::from_utf8_lossy(&group.stdout).trim()
        )
    };
    // A test has no Developer ID to sign with: its drivers are signed by
    // nobody (ad hoc) and asked only to be Nida Audio by name. What a kit's
    // Nida asks — a Developer ID of its own team — is tried further down.
    let signed_as_nida_audio = "identifier \"lt.proconf.nida.audio\"";
    let install = |from: &Path| {
        let script =
            varda::nida_audio::install_script(from, &hal, &me, signed_as_nida_audio, false)
                .expect("a script");
        run("/usr/bin/osascript", &["-e".as_ref(), script.as_ref()])
    };
    let program = "Contents/MacOS/NidaAudio";
    let installed = hal.join("NidaAudio.driver");
    let whole = |what: &str| {
        let verified = run(
            "/usr/bin/codesign",
            &[
                "--verify".as_ref(),
                "--strict".as_ref(),
                "-R=identifier \"lt.proconf.nida.audio\"".as_ref(),
                installed.as_os_str(),
            ],
        );
        assert!(verified.status.success(), "{what}: {}", said(&verified));
        let left: Vec<_> = std::fs::read_dir(&hal)
            .expect("the folder")
            .map(|e| e.expect("entry").file_name())
            .collect();
        assert_eq!(
            left,
            ["NidaAudio.driver"],
            "{what}: nothing else is left there"
        );
        // Nor beside it, where the copy is made and checked.
        for entry in std::fs::read_dir(&out).expect("the folder beside") {
            let name = entry.expect("entry").file_name();
            // (The lock file stays, empty; a folder a copy was checked in
            // does not.)
            assert!(
                name == ".nida-audio.lock" || !name.to_string_lossy().starts_with(".nida-audio."),
                "{what}: {name:?} is left beside the drivers' folder"
            );
        }
    };

    // Never signed as Nida Audio (the linker's own mark is not it): refused,
    // and with nothing there before, nothing is there after.
    let unsigned = install(&driver);
    assert!(
        !unsigned.status.success(),
        "a driver never signed was installed"
    );
    assert!(!installed.exists());

    // Signed: installed, byte for byte.
    sign(&driver, "lt.proconf.nida.audio", &[]);
    let first = install(&driver);
    assert!(first.status.success(), "{}", said(&first));
    let first_bytes = std::fs::read(driver.join(program)).expect("the program");
    assert_eq!(
        std::fs::read(installed.join(program)).expect("installed"),
        first_bytes
    );
    whole("installed");

    // Changed after it was signed: refused; the one there is still there.
    let changed = copy("changed");
    let plist = changed.join("Contents/Info.plist");
    let mut text = std::fs::read_to_string(&plist).expect("Info.plist");
    text = text.replace("NidaAudio_Create", "NidaAudio_Other");
    std::fs::write(&plist, text).expect("written");
    let refused = install(&changed);
    assert!(!refused.status.success(), "a changed driver was installed");
    assert_eq!(
        std::fs::read(installed.join(program)).expect("installed"),
        first_bytes
    );
    whole("after a changed driver");

    // Signed, but as something else: refused.
    let other = copy("other");
    sign(&other, "lt.proconf.something.else", &[]);
    let refused = install(&other);
    assert!(
        !refused.status.success(),
        "another program's bundle was installed"
    );
    assert_eq!(
        std::fs::read(installed.join(program)).expect("installed"),
        first_bytes
    );
    whole("after another program's bundle");

    // A link to a good driver, not a driver: refused (what would be checked
    // is what the link points at, and what would be installed is the link).
    let link = out.join("link.driver");
    std::os::unix::fs::symlink(&driver, &link).expect("a link");
    let refused = install(&link);
    assert!(
        !refused.status.success(),
        "a link to a driver was installed"
    );
    assert_eq!(
        std::fs::read(installed.join(program)).expect("installed"),
        first_bytes
    );
    assert!(!installed.is_symlink());
    whole("after a link");

    // The drivers' folder cannot be written just now: nothing is installed,
    // and the one there is still there.
    let writable = |mode: u32| {
        std::fs::set_permissions(
            &hal,
            <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(mode),
        )
        .expect("the folder's permissions set");
    };
    writable(0o555);
    let refused = install(&driver);
    writable(0o755);
    assert!(
        !refused.status.success(),
        "installed into a folder that cannot be written"
    );
    assert_eq!(
        std::fs::read(installed.join(program)).expect("installed"),
        first_bytes
    );
    whole("after a folder that could not be written");

    // As a kit's Nida asks — a Developer ID of its own team: a driver
    // signed by nobody is refused, whatever it calls itself.
    let team = varda::nida_audio::requirement("ABCDE12345").expect("a team");
    let script =
        varda::nida_audio::install_script(&driver, &hal, &me, &team, false).expect("a script");
    let refused = run("/usr/bin/osascript", &["-e".as_ref(), script.as_ref()]);
    assert!(
        !refused.status.success(),
        "a driver signed by nobody passed for a team's"
    );
    assert_eq!(
        std::fs::read(installed.join(program)).expect("installed"),
        first_bytes
    );
    whole("after a driver not signed by the team");

    // One install at a time: while another holds the lock beside the
    // folder, nothing is installed. The lock is the holder's own — when it
    // ends, however it ends, the next install goes through, though the
    // (empty) lock file stays.
    let lock = out.join(".nida-audio.lock");
    assert!(
        lock.is_file(),
        "the installs so far locked the file beside the folder"
    );
    // The administrator's alone: nobody else can open it to hold the lock.
    let mode = std::os::unix::fs::PermissionsExt::mode(
        &std::fs::metadata(&lock)
            .expect("the lock file")
            .permissions(),
    );
    assert_eq!(mode & 0o777, 0o600, "the lock file's permissions");
    // The holder: lockf running a shell that waits on its input, which
    // ends — and with it the lock — when the input is closed.
    let mut holder = Command::new("/usr/bin/lockf")
        .args(["-k", "-t", "0"])
        .arg(&lock)
        .args(["/bin/sh", "-c", "read wait"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .expect("lockf");
    let newer = copy("newer");
    sign(&newer, "lt.proconf.nida.audio", &["--options", "runtime"]);
    let began = std::time::Instant::now();
    loop {
        // Held once a try of our own is turned away (75: locked).
        let tried = run(
            "/usr/bin/lockf",
            &[
                "-k".as_ref(),
                "-s".as_ref(),
                "-t".as_ref(),
                "0".as_ref(),
                lock.as_os_str(),
                "/usr/bin/true".as_ref(),
            ],
        );
        if !tried.status.success() {
            break;
        }
        assert!(
            began.elapsed() < std::time::Duration::from_secs(10),
            "the lock was never held"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let refused = install(&newer);
    assert!(
        !refused.status.success(),
        "installed while another install held the lock"
    );
    assert_eq!(
        std::fs::read(installed.join(program)).expect("installed"),
        first_bytes
    );
    drop(holder.stdin.take());
    // (Its shell's `read` meets the end of its input, which is not success:
    // only that it has ended counts.)
    holder.wait().expect("the holder gone");

    // Another good one: it takes the first one's place.
    let newer_bytes = std::fs::read(newer.join(program)).expect("the program");
    assert_ne!(
        newer_bytes, first_bytes,
        "signed differently, it is another file"
    );
    let second = install(&newer);
    assert!(second.status.success(), "{}", said(&second));
    assert_eq!(
        std::fs::read(installed.join(program)).expect("installed"),
        newer_bytes
    );
    whole("replaced");

    // No word of a folder's name was run.
    for folder in [&out, &app, &hal, here] {
        assert!(
            !folder.join("broke").exists(),
            "a folder's name was run as a command"
        );
    }
    assert!(!Path::new("broke").exists());
}
