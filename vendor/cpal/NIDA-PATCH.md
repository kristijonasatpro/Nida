# cpal 0.17.3, patched for Nida

Taken unchanged from crates.io (cpal 0.17.3: `Cargo.toml`, `build.rs`,
`LICENSE`, `src/`), with two changes in
`src/host/coreaudio/macos/device.rs`, marked `NIDA PATCH`:

- `audio_unit_from_device`: an output stream is always opened on the device
  it was asked for (`IOType::HalOutput`). cpal opened macOS's
  default-output unit (`IOType::DefaultOutput`) when the device was the
  system's default output at that moment — a unit that follows the user's
  output setting whenever it changes. A Nida bus set to a named device and
  opened while that device was the Mac's output then played wherever the
  Mac's output was switched to, its own device silent and its meter still
  moving (KJ's Mac, 24 Nov 2026, kit pres-bb52f7ee: Bus A on the Scarlett,
  opened at 10:04:10 with the Scarlett as the Mac's output; heard on the
  headphone jack and a monitor as the Mac's output was changed; re-chosen
  at 10:47 with the Mac's output elsewhere, it stayed. coreaudiod's log and
  the per-process device list agree to the second).
- `build_output_stream_raw`: the stream's error callback is the caller's
  for every device. cpal gave the default output a callback that does
  nothing, since its unit moved to the next default by itself; opened as
  itself, the device's going (`StreamError::DeviceNotAvailable`) must reach
  Nida like any other's, which closes the bus's output and opens it again
  when the device is back.

`is_default_output_device` is gone with its two uses.

Not changed, and known: an INPUT that is the system's default input still
gets the callback that does nothing (`build_input_stream_raw`,
`is_default_input_device`), so Nida is not told when such a microphone goes
away. Its unit is the device's own, so it follows nothing.

Nida opens every output by its device's name (`audio_mix/device.rs`) and
never asks for "the default output", so nothing of Nida's wants the unit
that follows.
