//! Nida's sound outputs stand on a patch in the cpal the repository carries
//! (`vendor/cpal/NIDA-PATCH.md`): an output is opened on the device it was
//! asked for — never on macOS's default-output unit, which follows the
//! Mac's own output setting — and its loss is reported whichever device it
//! is. A cpal taken afresh without the patch would bring back a bus that
//! plays wherever the Mac's output is switched to; this says so before a
//! show does.

use std::path::Path;

fn read(path: &str) -> String {
    let at = Path::new(env!("CARGO_MANIFEST_DIR")).join(path);
    std::fs::read_to_string(&at).unwrap_or_else(|e| panic!("{}: {e}", at.display()))
}

/// The lines of a source that are code: its comments say what cpal did.
fn code(source: &str) -> String {
    source
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn the_build_takes_the_cpal_the_repository_carries() {
    let manifest = read("Cargo.toml");
    assert!(
        manifest
            .lines()
            .any(|line| line.trim() == r#"cpal = { path = "vendor/cpal" }"#),
        "Cargo.toml no longer patches cpal with vendor/cpal"
    );
    let lock = read("Cargo.lock");
    let entry = lock
        .split("[[package]]")
        .find(|package| package.contains("name = \"cpal\"\n"))
        .expect("cpal in Cargo.lock");
    assert!(
        !entry.contains("source = "),
        "Cargo.lock takes cpal from a registry, not from vendor/cpal:{entry}"
    );
}

#[test]
fn an_output_is_opened_on_the_device_it_was_asked_for() {
    let device = code(&read("vendor/cpal/src/host/coreaudio/macos/device.rs"));
    assert!(
        !device.contains("DefaultOutput"),
        "the vendored cpal opens macOS's default-output unit again: a bus on the \
         Mac's own output would follow the Mac's output setting"
    );
    let unit = device
        .split("fn audio_unit_from_device")
        .nth(1)
        .and_then(|rest| rest.split("\nfn ").next())
        .expect("audio_unit_from_device in the vendored cpal");
    assert!(
        unit.contains("let output_type = coreaudio::audio_unit::IOType::HalOutput;"),
        "audio_unit_from_device no longer opens the device itself:{unit}"
    );
}

#[test]
fn an_outputs_loss_is_told_whichever_device_it_is() {
    let device = code(&read("vendor/cpal/src/host/coreaudio/macos/device.rs"));
    assert!(
        !device.contains("is_default_output_device"),
        "the vendored cpal treats the default output apart again"
    );
    // The function is there twice: the trait's, which hands on to the
    // device's own — the last, where the stream is made.
    let output = device
        .rsplit("fn build_output_stream_raw")
        .next()
        .and_then(|rest| rest.split("\n    fn ").next())
        .filter(|made| made.contains("Stream::new("))
        .expect("the build_output_stream_raw that makes the stream, in the vendored cpal");
    assert!(
        output.contains("invoke_error_callback(&error_callback_clone, err);")
            && !output.contains("Box::new(|_: StreamError| {})"),
        "an output stream's error callback is not always the caller's:{output}"
    );
}
