# Streaming, Recording & Network I/O

## 10-bit SDR Delivery

Set **SDR precision** to **10-bit SDR** on an output to request a high-precision codec or transport.
Nida probes the installed GPU, FFmpeg encoders, NDI runtime, and endpoint contract before starting.
If the complete path is unavailable, it keeps the request, delivers 8-bit SDR, and reports why.

| Destination | 10-bit path | Explicit fallback |
|---|---|---|
| Recording | HEVC Main10, AV1 10-bit, ProRes 422, ProRes 4444 | H.264 and HAP remain 8-bit |
| NDI send | NDI 6 P216 | Older or incomplete runtimes use UYVY |
| SRT | HEVC Main10 in MPEG-TS | H.264 remains 8-bit |
| HLS / DASH | HEVC Main10 or AV1 10-bit in fMP4 | Unsupported encoders use 8-bit |
| RTMP / RTMPS | HEVC Main10 or AV1 with an Enhanced endpoint contract | Legacy RTMP uses H.264 8-bit |
| Syphon | No interoperable 10-bit path | BGRA8 |

Ten-bit delivery is still SDR. It preserves more code values after Nida's existing tonemap and LUT;
it does not enable HDR metadata or extended brightness.

## NDI

### Sending

Each output can send video over NDI to other applications and machines on the network.

1. In the output panel, click **"+ Stream"**
2. Select **NDI** from the protocol dropdown
3. Enter a sender name (e.g., "Nida Main")
4. The NDI stream is discoverable by any NDI-compatible application on the LAN

With a loaded NDI 6 runtime, a 10-bit request sends P216 with Rec.709 limited-range conversion —
the same picture as 8-bit and as the windows, in finer steps.
Older runtimes use UYVY and show a fallback reason. Receiver software should request its best or
highest-quality color mode to avoid converting P216 back to 8-bit. 8-bit UYVY is sent at video
levels (16–235) in Rec.709, or Rec.601 below 720 lines, as NDI receivers read it.

A stopped NDI output stays on the network as a source that sends nothing; close the output, or
give it another sender name, and the old source goes.

An NDI output carries an audio-mixer bus with its picture — Master when it is made. Change it
under **Audio** in the output's settings, even while it runs, or choose **None (silent)**.

### Receiving

**Add Input → NDI** lists the sources on the network as they announce themselves, and adds
one as a new input ([Adding Inputs](23-adding-inputs.md)). Or, in the Library panel, open the
**📡 NDI Sources** section and **drag** a source into a channel. Its sound comes with it, as a
strip in the [Audio Mixer](16-audio-mixer.md).

NDI uses dynamic SDK loading (`libloading`). If the SDK is not installed, NDI features are gracefully unavailable.

---

## SRT (Secure Reliable Transport)

SRT needs an FFmpeg built with it. On a Mac that is Homebrew's `ffmpeg-full`
(`brew install ffmpeg-full`); the plain `ffmpeg` has none, and SRT inputs and
outputs then fail with *Protocol not found*. Nida links `ffmpeg-full` when it
is installed, and runs its `ffmpeg` for REC and STREAM.

### Output (Streaming)

SRT output uses **listener mode**. Nida acts as an SRT server that clients connect to.

1. Click **"+ Stream"** → select **SRT**
2. Enter a URL (default: `srt://0.0.0.0:9001?mode=listener`)
3. Start the output — Nida begins listening for SRT clients

When a client disconnects, the SRT listener automatically restarts so new clients can connect. Frame delivery is non-blocking. When Nida quits, the encoders of its outgoing streams are ended with it: one still waiting for its first viewer would otherwise stay behind, holding its port, and the next Nida's output could not listen on it.

### Input (Receiving)

SRT input uses **caller mode**. Nida connects to a remote SRT listener.

1. In the Library, open the **📺 SRT Sources** section
2. Add a URL (e.g., `srt://192.168.1.50:9001`)
3. **Drag** the source into a channel to create a live deck

**Latency** (Add Input → Stream → SRT): how long SRT holds each picture so that packets lost on the way can be sent again — 120 ms as SRT comes, and the larger of this and the sender's own is used. On a cable to a camera 20 ms is enough, and the picture comes that much sooner (a Z CAM: 0.15 s behind its HDMI at 120, where RTSP was 0.04 s); over the internet, more. It is written into the address as `latency=` in microseconds, which is also how to set it by the API (`srt://10.98.32.1:9091?latency=20000`).

SRT input supports receiver deduplication such that the same URL used by multiple decks shares a single connection.

> **Note:** Requires ffmpeg built with `--enable-libsrt` for native SRT protocol support.

**An address that is plainly another kind is read by its address.** A stream asked for as SRT or as RTMP whose address says otherwise — `rtsp://`, `rtsps://`, `rtp://`, `udp://`, `http(s)://`, an `rtmp://` address asked for as SRT, an `srt://` one as RTMP — is read as an address input is (the RTSP and HLS tabs' kind), wherever it comes from: Add Input, the Library, the API, a saved show. In Add Input the SRT and RTMP tabs say so under the address: a camera's or a web address is added as what it is; an SRT address typed under RTMP, or an RTMP one under SRT, is sent to its own tab, where which end calls is chosen. (KJ's camera, 9 Dec 2026: its `rtsp://` address typed into the RTMP tab made an input that listened for a push and never connected.) Nothing else is read otherwise than it was: an address added by its address stays so whatever its scheme.

**One address is read one way in a show.** Its inputs share one receiver, and one strip of sound. Adding an address that is in the show already with the other end calling — to be listened on where it is called, or called where it is listened on — is refused, and says how it is in the show; take the input that has it off first. A layer taken off lets go of its receiver's pictures and connection at once, and `stream_receivers` lists only the streams the show has.

**RTMP Listen** waits for OBS or an encoder to push to this Mac: the input's address names no host — `rtmp://0.0.0.0:1935/live/stream`, as the tab comes — and the encoder is given `rtmp://<this Mac's address>:1935/live/stream`. Whatever is pushed to that port is shown: the stream's name in the address is not checked. One encoder at a time; a call that says nothing for five seconds is let go of, and it listens again; so it does when the encoder stops.

Until 9 Dec 2026 an input set to Listen never listened: it called its address — and so pulled from a server whose address was typed under it, the tab coming set to Listen. That is kept exactly: an address that names a host (a server's, `localhost`, this Mac's own; `rtmps://` too) is called, as Pull is, and the tab says so. The all-zeros address is called first as well, and listened on only when nobody is there to take the call; whichever first brings its stream is how the input stays.

### RTSP input

A camera's own stream, called by its address: **Add Input → Stream → RTSP**, the address (`rtsp://10.98.32.1/live_stream`), **TCP** or **UDP**. TCP loses nothing on the way and is the one to start with; UDP is a frame or so sooner on a quiet wire, and a lost packet tears the picture. On KJ's Z CAM (9 Dec 2026) it came 0.00–0.05 s behind the camera's HDMI and showed its first picture 0.65 s after it was added. It is shown as it comes, like an SRT or RTMP input (see below), decodes on the Mac's media engine, keeps ten bits where the camera sends them, and is called again by itself when the camera's stream stops and comes back. By the API it is an address input — `{"source": {"kind": "hls", "url": "rtsp://…"}}` to `POST /api/inputs` — with `#udp` at the address's very end for UDP (Nida's own mark, not sent to the camera; RTSP over TLS, `rtsps://`, is always TCP); a camera that takes the call and then says nothing is given five seconds, and called again; `stream_receivers[].mode` says `rtsp`.

---

## HLS & DASH

### Output

1. Click **"+ Stream"** → select **HLS** or **DASH**
2. Choose a codec: **H.264**, **H.265**, or **AV1**
3. For HLS, optionally enable **Low Latency** (LL-HLS) for 2–5 second end-to-end latency
4. Start the output

Nida writes segments and manifests to `.varda/streams/<name>/` and serves them via the built-in HTTP server:

```
http://<your-ip>:8080/streams/<name>/playlist.m3u8   (HLS)
http://<your-ip>:8080/streams/<name>/manifest.mpd     (DASH)
http://<your-ip>:8080/streams/<name>/player.html      (auto-generated HTML5 player)
```

Click any URL in the output panel to **copy it to the clipboard**.

The auto-generated `player.html` uses hls.js or dash.js and works in any modern browser — share the URL with anyone on your network.

| Mode | Latency | Use Case |
|------|---------|----------|
| Standard HLS | 15–25s | Reliable delivery, CDN-friendly |
| LL-HLS | 2–5s | Near-real-time web viewing |
| DASH | 10–20s | Cross-platform, multi-codec |

### Input

1. In the Library, open **📡 HLS Sources** or **📡 DASH Sources**
2. Add a stream URL (`.m3u8` for HLS, `.mpd` for DASH)
3. **Drag** into a channel to create a live deck

Input streams include stall detection and auto-reconnect on failure (see [Stream Input Reliability](#stream-input-reliability)).

---

## Recording

Each output can record to a video file independently. Multiple simultaneous recordings to different files are supported.

### Codecs

| Codec | Use Case |
|-------|----------|
| H.264 | Quick recording, small files |
| H.265 | Better compression, smaller files |
| AV1 | Best compression, slower encoding |
| ProRes 422 | Professional edit-ready |
| ProRes 4444 | Professional edit-ready with alpha channel |
| HAP | VJ content re-use, GPU-native playback |
| HAP Alpha | HAP with alpha channel |
| HAP Q | Higher quality HAP (YCoCg compression) |

### Usage

1. In the output panel, click **+ Recording** to create a recording output (repeat for each simultaneous recording, each runs its own ffmpeg subprocess).
2. Set the **File:** path (plain text input; default `output.mp4`, relative to the working directory). Paths are literal there is **no automatic timestamping**, so give each recording a distinct name.
3. Pick a **Codec:** from the table above.
4. Click **▶ Start** to begin; the button becomes **⏹ Stop** and a red elapsed-time counter shows while recording.

Each recording starts and stops independently, and ffmpeg writes directly to the path you specify. Recording uses non-blocking frame delivery such that if the encoder can't keep up, frames are dropped rather than stalling the render thread, and the previous frame is repeated in the file so the recording keeps constant frame rate and stays the right length.

> **Add audio with passthrough.** To include sound, pick a device in the output's **Audio:** dropdown — see [Audio Passthrough](#audio-passthrough) below.

---

## Audio Passthrough

> **Mixed sound instead.** An output can carry a bus of the [Audio Mixer](16-audio-mixer.md) — clip soundtracks and inputs at their fader levels — rather than one raw device. New outputs carry **Bus: Master** by default; passthrough below is the direct, unmixed alternative.

Every ffmpeg-backed output (Recording, SRT, HLS, DASH, RTMP) can mux audio from a capture device alongside the video. This is the **same physical device** that drives Nida's modulation engine. One device feeds analysis, the live monitor, and every output at once, all off one hardware clock so audio and visuals stay in sync.

### Selecting a device

1. Configure an ffmpeg output (Recording or any streaming target) and leave it **stopped**.
2. In the output's **Audio:** dropdown, pick a capture device, or **None (silent)** for video-only (the default).
3. Click **▶ Start**. The output now carries that device's audio.


### What you get

- **Recording** muxes AAC at the device's **native sample rate** for faithful, edit-ready captures.
- **Streaming targets** (SRT, HLS, DASH, RTMP) normalize to **48 kHz AAC** for platform compatibility (Twitch/YouTube expect 48k).
- Audio is **downmixed to stereo**.
- **Sync holds even when the renderer stumbles.** Timing comes from the capture device's own sample clock, which runs at a steady rate no matter what the GPU is doing. 

### Graceful fallback

If a scene selects a device that isn't present at load (unplugged, renamed), the output starts **video-only** and a notification explains why. A missing microphone never blocks the visual recording or stream.


> **Not a DJ tool.** Audio passthrough is a clean one-device passthrough for delivery; there is no audio-file playback, mixing, or per-output gain. Audio reactivity is driven by the [modulation system](05-modulation.md).

---

## RTMP / RTMPS

### Output (Streaming to Platforms)

Push video directly to Twitch, YouTube, Kick, or any RTMP/RTMPS ingest endpoint.

1. Click **"+ Stream"** → select **RTMP**
2. Enter the ingest URL (e.g., `rtmp://live.twitch.tv/app/<stream-key>` or `rtmps://a.rtmps.youtube.com/live2/<stream-key>`)
3. Choose a codec: **H.264**, **H.265**, or **AV1** (H.265 and AV1 via Enhanced RTMP)
4. Choose **Enhanced** only when the endpoint explicitly accepts Enhanced RTMP signaling
5. Start the output

Nida uses FLV muxing with auto-scaled CBR bitrate and 2-second keyframe intervals. Frame delivery is non-blocking.

Legacy RTMP always resolves to H.264 8-bit. A 10-bit HEVC or AV1 request requires the persisted
Enhanced endpoint contract and compatible FFmpeg muxer support.

> **Stream keys are credentials.** An ingest URL contains your platform stream key. Treat it as a password. Avoid screen-sharing or recording your screen while the RTMP output field is visible, and never paste full ingest URLs into bug reports.

### Input (Receiving RTMP Streams)

RTMP input supports two modes:

**Pull mode** — connect to a remote RTMP stream:

1. In the Library, open **📡 RTMP Sources** (under Stream Sources)
2. Add a stream URL (e.g., `rtmp://192.168.1.50/live/stream`)
3. **Drag** into a channel to create a live deck

**Listen mode** — accept pushes from OBS, vMix, or other RTMP senders:

1. In the Library, add an RTMP source and select **Listen** mode
2. Nida generates a listen URL (starting at port 1935, incrementing for additional listeners)
3. Configure OBS or other software to push to the generated URL
4. **Drag** the source into a channel

Stream sources are grouped under a single **Stream Sources** header in the Library panel. All stream source types (NDI, SRT, HLS, DASH, RTMP) share the same drag-to-channel workflow.

---

## HTML / Web Content

Render live web pages such as dashboards, SVG/Canvas/WebGL, lyric and lower-third overlays, animated HTML/CSS as a deck source. Pages are rendered by an embedded [Servo](https://servo.org) browser engine and composite alongside every other source.

### Usage

1. In the Library, open the **🌐 HTML Sources** section and click **+ Add HTML**
2. Enter a source in the **URL:** field:
   - a remote URL — `https://example.com/overlay.html`
   - a local file — `file:///Users/you/show/lyrics.html`
   - an inline document — `data:text/html,<h1>Hello</h1>`
3. Click **✓ Add**, then **drag** the entry onto a channel to create a live HTML deck

You can also add one directly over the HTTP API:

```sh
curl -X POST http://localhost:8080/api/channels/0/decks/html \
  -H "Content-Type: application/json" \
  -d '{"url": "https://example.com/overlay.html"}'
```

HTML decks are persisted in `scene.json` by URL and reload automatically.

### Rendering & performance

HTML is rasterized on the **CPU** (Servo's software renderer) and uploaded to a GPU texture each frame. It is heavier than the GPU-native deck types.

> **Platform support.** HTML decks are available on **Apple Silicon macOS** (arm64) and **Linux** (x86_64). They are **not** available on Intel (x86_64) macOS: Servo deck-creation hangs under Rosetta, so the macOS DMG ships HTML in the Apple Silicon slice only. It comfortably handles HTML/CSS/SVG, dashboards, and text overlays; heavy WebGL or full-screen Canvas animation at high resolution may not sustain 60 fps. Profile your pages with the `html_render` benchmark (see [Benchmarking](../CONTRIBUTING.md#benchmarking)) if frame rate matters.

> **Non-blocking, like the stream sources.** HTML rendering runs on a dedicated background thread (a shared Servo engine), the same way NDI/SRT/HLS/DASH/RTMP decode off the render loop. Finished frames are handed to the render thread and uploaded without blocking.

> **Feature flag.** HTML decks require the `html` build feature, which is **on by default**. Disable rendering for a session with `--no-html`, or build without it via `--no-default-features`.

---

## Syphon (macOS)

Syphon enables inter-application GPU texture sharing on macOS. Nida works both ways: as a Syphon **client** (receiving other apps' frames as live sources) and as a Syphon **server** (publishing a Nida output for other apps to consume).

**Receive (client):**

1. Open the Library and look under **Syphon Sources** for discovered servers
2. **Drag** a server into a channel to create a live deck

**Publish (server):**

1. In the output panel, click **+ Stream**
2. Select **Syphon** from the protocol dropdown
3. Enter a server name (e.g., "Nida Main")
4. Start the output — other Syphon apps then see it in their source list

### Installing Syphon.framework

Syphon support needs **nothing special at build time** — `Syphon.framework` is *not* linked, it is loaded at runtime via `dlopen`. A normal macOS build (`cargo build` / `cargo run`) works whether or not Syphon is installed; if it is missing, Syphon features simply stay disabled and the rest of Nida runs normally.

To *use* Syphon, install the framework system-wide at:

```
/Library/Frameworks/Syphon.framework
```

This is the standard, verified location. It is also where other Syphon apps on the system expect to find the framework, so a single system-wide install serves all of them. To install it:

1. Get `Syphon.framework` — download it from the [official Syphon-Framework releases](https://github.com/Syphon/Syphon-Framework/releases), or copy it out of any Syphon-enabled app bundle (e.g. Simple Syphon, Resolume, VDMX, MadMapper).
2. Copy the `Syphon.framework` folder into `/Library/Frameworks/` (requires admin):
   ```sh
   sudo cp -R /path/to/Syphon.framework /Library/Frameworks/
   ```
3. Launch Nida. On startup the log shows `Syphon.framework found` when it loaded successfully, or `Syphon.framework not found — Syphon features disabled` otherwise.

> Nida also checks `~/Library/Frameworks/Syphon.framework` (per-user, no admin) as a fallback. The system-wide `/Library/Frameworks/` path above is the recommended and verified one.

Pass `--no-syphon` to disable Syphon explicitly even when the framework is installed.

> **Note:** Nida is both a Syphon client (receive) and a Syphon server (publish a `SyphonServer` output).

---

## Screen & Window Capture

Capture an OS display or a single application window as a live deck source. Anything on screen can become a layer: a browser, a game, a DAW, a slide deck, another VJ app, or Nida itself. Unlike Syphon, the source application needs no support for it and no plugin.

### Platform support

| Platform | How it works | What to know |
|---|---|---|
| **macOS** 12.3+ | [ScreenCaptureKit](https://developer.apple.com/documentation/screencapturekit) | Needs the Screen Recording permission, see below. Nida excludes its own windows from a display capture, and the display is scaled down before it leaves the system, so a 4K screen costs no more than a 1080p one |
| **Windows** 10 (1903+) | [Windows.Graphics.Capture](https://learn.microsoft.com/en-us/uwp/api/windows.graphics.capture) | No permission prompt. Windows draws a yellow capture border around the captured surface on some builds, which Nida suppresses where the OS allows it |
| **Linux, Wayland** | XDG Desktop Portal plus PipeWire | Your compositor owns the picker. See the note below |
| **Linux, X11** | `GetImage` polling | Works everywhere, but Nida cannot exclude itself from a display capture, and the cursor is never included |

Nida picks the Linux backend at startup based on the session you are logged into, so one build serves both. A session running under XWayland uses the portal, not X11, because X11 can only see other XWayland clients there.

**On Wayland the Library shows a single entry, "Pick a window or display…", instead of a list.** Drag it onto a channel and your desktop's own share dialog opens so you can choose what to capture. On Wayland the compositor decides what an application may see. Each new capture opens the dialog again, including when you load a scene that contains one.

### Usage

1. In the Library, open the **🖥 Screen Capture** section and click **🔄 Rescan**
2. Targets are grouped under **Displays** and **Windows**. Hovering a row shows its pixel size
3. **Drag** a target onto a channel to create a live capture deck

The list is only refreshed when you press Rescan. Window lists churn constantly as you switch apps, so Nida never polls them in the background.

Nida's own windows are labeled `(Nida)` and tinted, so capturing yourself is an informed choice rather than an accidental mirror.

### Permissions (macOS)

Screen capture is gated by the system Screen Recording privacy control. The Library section reflects the current state:

- **Not yet determined.** A **Grant Screen Recording access** button appears. Clicking it asks macOS to prompt you.
- **Denied.** The panel points you at **System Settings → Privacy & Security → Screen Recording**.

In both cases **you must restart Nida after granting**. macOS does not apply a new grant to an already running process, so a user who approves the prompt and sees nothing change would otherwise conclude the feature is broken. Nida never requests the permission at startup, and never requests it at all when capture is disabled.

Windows and Linux have no equivalent gate, so the Library shows no permission banner there. On Wayland the portal dialog is the gate, and it appears when you drag a capture onto a channel rather than ahead of time.

### Deck controls

Select a capture deck to get its controls in the deck detail panel (bottom bar):

| Control | Parameter path | Notes |
|---|---|---|
| **Screen** / **Window** | — (`PUT /api/decks/<deck_uuid>/screen/target`) | What the input captures: pick another screen or window from the list — or its own again — and the input keeps its rate, crop, effects and place in the show (of a screen or window another input shows already, the rate, crop and cursor are that capture's: see below). **Refresh** looks again for the screens and windows there are. Not offered for a PowerPoint input, whose window is its show's |
| **Rate** | `deck/<deck_uuid>/capture/rate` | 1 to 120 fps. Defaults to 30 |
| **Crop** X / Y / W / H | `deck/<deck_uuid>/capture/crop_x` (`_y`, `_w`, `_h`) | Normalized 0 to 1 within the target, with a **Reset** button |
| **Cursor** | `deck/<deck_uuid>/capture/cursor` | Include the mouse pointer. Fixed when the capture opens on Wayland, and not available on X11 |
| **Exclude Nida** | `deck/<deck_uuid>/capture/exclude_varda` | Omit Nida's own windows. Offered for display targets only, since for a window target it would do nothing. macOS only, see below |

A screen or window is captured once however many inputs show it, so **Rate**, **Crop**, **Cursor** and **Exclude Nida** are its inputs' in common: set one on any of them and all of them show and save it. An input added of a screen another input captures already — or pointed at it — takes the settings that capture runs with, not its own. To show two parts of one screen, leave the capture whole and cut each input with its own **Crop** ([Input Settings](21-input-settings.md) → **Position**).

Every one of these is a real parameter path, so all of them are MIDI-learnable, OSC-addressable, and macro-drivable. They are not modulation targets: a parameter path makes a value writable on demand, while a modulation target is re-evaluated every frame, which each parameter has to opt into. Shader inputs, opacity, macro values, and [video playback](05-modulation.md#video-playback) do; the capture parameters do not, yet. A macro bridges the gap in the meantime: assign the modulator to a macro, and point the macro at the capture path. See [Parameter Paths](06-control-surfaces.md#parameter-paths).

### Capturing Nida itself

Pointing a capture at one of Nida's own windows is supported, and is the straightforward way to record Nida for content. Be aware of what it implies: Nida's UI window contains deck and channel previews, so a capture of that window contains a preview of itself, nested. That is a genuine video feedback loop, and it is often the effect you want.

If you want a clean recording of the program without the interface nested inside it, you have better options than capturing the UI window. Use a [Program Tap](#program-tap) to read the program directly, capture a windowed [output](07-outputs.md) rather than the main window, or use a [recording output](#recording).

For a full-display capture, **Exclude Nida** is on by default so that pointing a deck at your main monitor does not produce an infinite mirror.

**On Linux under X11 this cannot be honoured.** X11 offers no way to leave one application out of a screen capture, so a display capture always includes Nida. The mirror stays stable rather than running away, because the capture rate sits below the render rate, but if you want a clean desktop capture on X11 you need to move Nida to another monitor or capture individual windows instead. Wayland does not have this problem, because you pick the target in your compositor's dialog.

### Smooth motion and cost

A captured screen refreshes on its own clock, never exactly in step with the show's. Each show frame shows the newest captured frame macOS took a steady time before it — by the time macOS stamped each one, not by when it happened to arrive — so motion on the captured screen (a video, a scrolling page) moves one frame per show frame when the rates match, and only a real difference of rate shows, as one frame repeated or skipped now and then. Frames that always come in time are shown as soon as they come; only frames that sometimes come late are shown a frame later (`pacing.inputs[].behind_ms` in `GET /api/state/performance`). On a Mac the frames go straight from the surface macOS captured into to the GPU, never through memory.

Capturing a screen still costs macOS itself: measured on a MacBook Pro, a 1080p display captured at 60 fps took the window server from about 53% to 72% of a core, and with a busy show the screens then miss a refresh now and then (about one in two seconds) — each a single small jump on the outputs. 30 fps costs about half as much. Leaving Nida's windows out of the capture (**Exclude Nida**) made no measurable difference.

### Persistence

Capture decks are saved in `scene.json` in a form that survives a restart. A **window** is saved by its application and title. A **display** is saved by its own identity — the UUID macOS keeps for it — beside the name it was listed under: "Display 1" and "Display 2" are only the screens' places in macOS's list, and plugging in one more screen can renumber them. The saved screen is found whatever number it has now. Platform handles such as CoreGraphics display ids and window numbers are ephemeral across reboots and are never written to disk.

If the saved screen is not plugged in — or the show was made on another computer — the screen now listed under the saved name is captured in its place, and the log says so; the show keeps the saved screen and finds it again once it is back.

A show saved by a Nida before 0.9.9 has the name only, and which screen had that name when the show was made is not recorded: a capture box plugged in since may be "Display 1" today, and the show's own screen "Display 2". Such an input goes on **by its number** — it shows whichever screen has that number now, and the show goes on saving the number alone, so opening and closing it never makes the wrong screen permanent. Nida says so when the show opens (a warning, once, where there is more than one screen), and the input's settings say **Kept by its number** under the **Screen** list. Check each such input, and pick its screen in that list — the one it shows already, if that is the right one: from then on it is kept as that screen itself.

If the target is missing when a scene loads, the deck is **restored unbound** rather than dropped. It renders black and logs a warning, and the deck detail panel tells you so. It keeps the name the show has for it; one the show has no name for is named after what it was to capture. Losing a deck along with its effect chain, opacity, and MIDI mappings because an app happened to be closed would be a bad way to start a show, so the deck survives and you repoint it: reopen the app or plug the screen back in, or pick another in the input's **Screen** / **Window** list. An input still named after what it captured is then named after the one picked; a name of its own — a preset's — stays.

### API

```sh
# Refresh the target list, then read it
curl -X POST http://localhost:8080/api/devices/screen/scan
curl http://localhost:8080/api/library/screen

# Capture a whole display, by the name the scan lists it under — or, with
# its "uuid" from the scan beside the name, that screen whatever its number
curl -X POST http://localhost:8080/api/channels/<ch_uuid>/decks/screen \
  -H "Content-Type: application/json" \
  -d '{"target": {"kind": "display", "name": "Display 1"}}'

# Capture one window, cropped to its top-left quadrant at 24 fps
curl -X POST http://localhost:8080/api/channels/<ch_uuid>/decks/screen \
  -H "Content-Type: application/json" \
  -d '{"target": {"kind": "window", "app": "Safari", "title": "Dashboard"},
       "rate": 24,
       "crop": {"x": 0.0, "y": 0.0, "w": 0.5, "h": 0.5},
       "show_cursor": true}'

# Point an input there already at another screen or window — or at its own
# again, which keeps a display a show had by its number as that screen itself
curl -X PUT http://localhost:8080/api/decks/<deck_uuid>/screen/target \
  -H "Content-Type: application/json" \
  -d '{"target": {"kind": "display", "name": "Display 2"}}'
```

Each capture deck in `GET /api/state` says what it is kept by: `screen_capture.target_uuid` is its display's identity, and `screen_capture.kept_by_name` is true for a display the show has by its number alone.

`GET /api/state/screen_capture` reports the permission state, the backend in use, whether capture is available at all, and the number of live sessions.

> **Feature flag.** Screen capture requires the `screen-capture` build feature, which is **on by default**. Disable it for a session with `--no-screen-capture`, which skips OS capture entirely so no Screen Recording permission is ever requested, or build without it via `--no-default-features`.

---

## Program Tap

A **tap** re-enters Nida's own output as a deck source. The deck reads the program out of GPU memory. This is how you build video feedback, picture-in-picture of the program, and effect chains that process the whole mix.

There are three tap points:

| Tap | Reads |
|---|---|
| **Master Program** | The full mix, **before** tonemap and LUT |
| **Channel** | One channel's composite, after its own effect chain |
| **Bus** | What a bus has on air, **as it is shown**: its region of the picture, at the region's size |

### This frame, or the one before

A **channel** tap shows the channel's picture of **this** frame: the channel it shows is rendered before the channel the tap sits in, whatever their order in the mixer. The picture is drawn once and shown in both places, with no delay between them — the way to put an input into another input as a layer (see [Another input as a layer](21-input-settings.md#another-input-as-a-layer)).

Round a loop no order can do that: a channel tapping itself, or two channels tapping each other. There one of them goes first and its tap shows the **previous** frame, kept in a second target that is swapped with the live one each frame, so a tap never reads a texture still being written and the loop settles instead of feeding itself. The **master** is composited after every channel, so a master tap always shows the previous frame.

A tap reads the picture as it is, soft edges and see-through parts included. A tap of a channel starts **transparent**, showing what is under it wherever that channel is clear; untick **Transparent** — on the layer's **Source** tab in [Input settings](21-input-settings.md), or under **🔁 Tap** in the deck panel — to flatten it over black. A duplicate or paste keeps the setting.

Master taps read before tonemapping on purpose. A feedback loop that read the tonemapped output and fed it back into the linear pipeline would apply the transfer curve again on every trip around the loop, and the image would crush toward the roll-off within a second or two.

### A bus as an input

A **bus** tap shows whatever that bus has on air right now — the input it is cut to, a fade from one to the next while it runs, the lower thirds sent to the bus — as a layer you can crop, place and send anywhere: the LED wall's picture in a corner of the stream, say, or its middle part over a background. Its source is as large as the bus's **region** (a 3840×1024 bus gives a 3840×1024 picture), and it starts shown whole (**Fit**), since a bus is seldom the show's shape, with what is under the layer showing round it (**Transparent**); when the region is changed, the layer's source follows. The bus's own picture is **solid**, coloured as the bus's screens show it: where the bus has nothing — an input that does not fill its frame — the layer is black, as those screens are.

A bus is put together after every input, so its picture reaches the layer **one frame later** than it reaches the bus's own screens (20 ms at 50 fps). That frame is also what keeps a loop from locking up — but a loop it is: a bus showing an input that has a layer of that bus, or a bus that follows **Main** while the input with its layer is on Main, shows itself inside itself, a frame later each time, on the bus's own screens too (see **Feedback** below). For a bus that feeds a wall, keep its layer out of what the bus itself shows.

Four things to know:

- **No sound comes with it**, and Audio Auto does not follow a picture through a bus: an input is on air to its strip where the input itself is shown.
- **It is the picture as shown**, after the tone curve — and, for a bus that shows the master, after the show's LUT. With the default **Bypass** and no LUT that is the same picture; with a curve or a LUT chosen, a bus shown as a layer gets it a second time.
- **A bus that is removed** leaves its layers in place, showing nothing from the next frame and marked *(missing)* till they are given another source.
- **A Nida from before this opens such a show**, with those layers showing nothing (to it they are layers of a channel that is not there, named `bus:` and the bus's UUID); saved there, the show has them as the bus's layers still when it is opened here again.

### Usage

1. In the Library, open the **🔁 Taps** section
2. **Drag** **Master Program**, a channel or a bus onto a channel to create a tap deck

The list is built from the live channels and buses rather than a device scan, so there is nothing to rescan. Select a tap deck to get a **Source** dropdown in the deck detail panel, which repoints it between Master Program, any channel and any bus without recreating the deck.

### Feedback

Tapping the master from a deck that is itself part of the master — or a channel from a deck in that same channel — is a deliberate feedback loop, and the one frame of delay is what keeps it stable rather than deadlocked. Two things are worth knowing before you turn one up:

- **Gain above unity grows without bound.** A tap deck at opacity above 1.0 on an additive blend multiplies its own output every frame. The tonemap rolls the result off, it does not clamp it, so the image will bloom to white and stay there.
- **Add a transform to see anything interesting.** A tap composited exactly over its own source just reproduces the image. Scale, rotate, offset, or run it through an effect chain, and you get the tunnels and trails that make the technique worth using.


### API

```sh
# Tap the master program
curl -X POST http://localhost:8080/api/channels/<ch_uuid>/decks/tap \
  -H "Content-Type: application/json" \
  -d '{"source": {"kind": "master_program"}}'

# Tap another channel
curl -X POST http://localhost:8080/api/channels/<ch_uuid>/decks/tap \
  -H "Content-Type: application/json" \
  -d '{"source": {"kind": "channel", "uuid": "<other_ch_uuid>"}}'

# Show a bus as a layer (its UUID: GET /api/state → buses)
curl -X POST http://localhost:8080/api/channels/<ch_uuid>/decks/tap \
  -H "Content-Type: application/json" \
  -d '{"source": {"kind": "bus", "uuid": "<bus_uuid>"}}'

# Repoint an existing tap deck
curl -X PUT http://localhost:8080/api/decks/<deck_uuid>/tap/source \
  -H "Content-Type: application/json" \
  -d '{"source": {"kind": "master_program"}}'
```

In the state, a tap deck's `tap` says what it shows: `kind` (`master_program`, `channel` or `bus`), `channel_uuid` or `bus_uuid`, and `bound` — false when that channel or bus is gone.

---

## Stream Input Reliability

All stream **input** protocols (SRT, HLS, DASH, and RTMP) share the same resilience layer:

- **Deduplication** — the same URL used by multiple decks shares one underlying connection, so adding a stream to several channels costs a single receive.
- **Stall detection** — if no pictures arrive for a timeout window — its sound going on or not — the receiver reconnects. The window is **5 s** for the live protocols (SRT, RTMP) and **15 s** for segment protocols (HLS, DASH), which buffer in larger chunks.
- **Dead connections** — a sender that goes quiet without hanging up (a dead network, a crashed encoder behind an open socket) counts as a stall: the read is abandoned after the same window and the stream connected again, rather than the input freezing.
- **Auto-reconnect** — on failure or stall, the receiver retries with **exponential backoff** (500 ms up to 10 s) until the source returns.
- **Independent** — a stream waiting for its sender (a listener nobody has called yet) holds up no other: a second remote presenter connects while the first is still awaited.
- **Paced** — frames show at the times they carry, not as they arrive. HLS and DASH, which arrive a segment at a time, play from the first frame read, a tenth of a second held in hand. SRT and RTMP — a camera or an encoder sending as it goes — are shown as soon after they come as keeps them even: each frame the least time after its arrival that any has taken of late, and a twentieth of a second over. What was read while the stream was being looked into at the connect is gone through at the speed of the decoder, not carried: Nida adds its decoding and that twentieth of a second to the stream's own delay, and no more (it added a second: the line at the connect never drained). `GET /api/state` gives it for each stream input as `stream_receivers[].delay_ms`.
- **Told of** — a stream that stops sending is told of in a notice ("… no longer sending"), and again when it is back; why one cannot connect is told once. `GET /api/state` has each stream input's `problem` (why it cannot connect, while it cannot) and `quiet_s` (how long since its last picture, once that is over a second).
- **Closed at Quit** — a quit tells every stream input to stop and waits (three seconds at the most) for their connections to have closed, before Nida goes; one that will not close in that time is left, and Nida goes without taking its libraries apart under it. (Gone with one still open, Nida fell on its way out — "Nida quit unexpectedly" — with an SRT input in the show.)
- **From its key frame** — a stream come into mid-way (a camera called again) shows from its next key frame: the pictures before it, which cannot be made, are not given to the decoder — given to it, the Mac's media engine refused them and the stream was decoded on the CPU from then on, or showed nothing. A stream that marks no key frames is decoded as it comes after three seconds.
- **Its own bits** — a stream of ten or twelve bits a channel (a camera's HEVC Main 10) keeps them: its planes go to the GPU as the decoder gives them and the picture is made there, in light, at 16 bits — where every stream was made RGBA at eight bits on the CPU before, and a key or a grade showed the steps. The picture's own matrix and range are used, as for eight bits. `stream_receivers[].bits` in `GET /api/state` says what is kept (8, 10, 12). An eight-bit stream goes as before. (`NIDA_STREAM_8BIT=1` in the environment puts every stream back to eight bits.)
- **Said in its settings** — a stream layer's Input Settings have a **📡 Stream** line: what it is (SRT listening or calling, RTMP, RTSP, HLS), whether it is showing, the bits kept, and how many milliseconds after a picture arrives it is shown — Nida's own part of its delay — or that it waits for its sender, has had no picture for so many seconds, or cannot connect and why. The same is in `GET /api/state` on the layer, as `stream`.
- **Its own size** — the picture keeps the stream's size and shape (up to 3840×2160), rather than being stretched to 1920×1080.
- **Sound** — a stream's sound becomes a strip in the Audio Mixer named after the input, Audio Auto on, as an NDI source's does.

---

## Headless Mode

All streaming, recording, and network I/O features work identically in headless mode. Outputs defined in `stage.json` auto-start on launch. See [HTTP API & Headless Mode](13-api.md#headless-mode).

---

[← Prev: Projection Mapping](08-projection.md) · [Home](README.md) · [Next: Resolution, Settings & Monitoring →](10-resolution-and-monitoring.md)
