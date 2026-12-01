//! MIDI input/output support for Varda
//! Uses midir for cross-platform MIDI (CoreMIDI/ALSA/JACK/WinMM).
//!
//! Supports N simultaneous MIDI devices. Each device gets a unique `DeviceId`.
//! MIDI mappings are device-specific so two controllers can have the same CC#
//! mapped to different parameters.

pub mod auto_map;
pub mod controller_profile;

use std::collections::HashMap;
use std::sync::mpsc::{channel, Receiver, Sender, TryRecvError};
use std::sync::Arc;
use std::sync::Mutex;

use anyhow::Context as _;
use midir::{MidiInput, MidiOutput};

pub use auto_map::AutoMapEngine;
pub use controller_profile::{ControllerLedManager, ControllerProfileData, ProfileRegistry};

/// Stable identifier for a MIDI device within a session.
pub type DeviceId = u32;

/// Parsed MIDI message types we care about
#[derive(Debug, Clone)]
pub enum MidiMessage {
    /// Control Change: channel, cc number, value (0–127)
    ControlChange {
        device_id: DeviceId,
        channel: u8,
        cc: u8,
        value: u8,
    },
    /// Note On: channel, note, velocity
    NoteOn {
        device_id: DeviceId,
        channel: u8,
        note: u8,
        velocity: u8,
    },
    /// Note Off: channel, note, velocity
    NoteOff {
        device_id: DeviceId,
        channel: u8,
        note: u8,
        velocity: u8,
    },
    /// MIDI Clock Tick (0xF8) — 24 per quarter note
    ClockTick { device_id: DeviceId },
    /// MIDI Start (0xFA) — reset to beginning
    ClockStart { device_id: DeviceId },
    /// MIDI Continue (0xFB) — resume from current position
    ClockContinue { device_id: DeviceId },
    /// MIDI Stop (0xFC) — stop clock
    ClockStop { device_id: DeviceId },
    /// MTC quarter frame (0xF1) — one nibble of a position. Interpreted by
    /// [`crate::timecode::mtc`]; this layer only carries it.
    MtcQuarterFrame { device_id: DeviceId, data: u8 },
    /// MTC full-frame locate, as `hh mm ss ff` lifted out of its
    /// system-exclusive wrapper.
    MtcFullFrame {
        device_id: DeviceId,
        payload: [u8; 4],
    },
}

impl MidiMessage {
    /// Parse raw MIDI bytes into a `MidiMessage`, tagged with a device ID.
    pub fn from_bytes(data: &[u8], device_id: DeviceId) -> Option<Self> {
        if data.is_empty() {
            return None;
        }
        let status = data[0];

        // System real-time messages (single byte, no channel) — check before channel masking
        match status {
            0xF8 => return Some(MidiMessage::ClockTick { device_id }),
            0xFA => return Some(MidiMessage::ClockStart { device_id }),
            0xFB => return Some(MidiMessage::ClockContinue { device_id }),
            0xFC => return Some(MidiMessage::ClockStop { device_id }),
            0xF1 if data.len() >= 2 => {
                return Some(MidiMessage::MtcQuarterFrame {
                    device_id,
                    data: data[1],
                })
            }
            _ => {}
        }

        // Universal real-time SysEx: `F0 7F <dev> 01 01 hh mm ss ff F7`, which
        // is how a master says where it jumped to. Only the shape is recognised
        // here; what the bytes mean belongs to the timecode receiver.
        if status == 0xF0
            && data.len() >= 10
            && data[1] == 0x7F
            && data[3] == 0x01
            && data[4] == 0x01
        {
            return Some(MidiMessage::MtcFullFrame {
                device_id,
                payload: [data[5], data[6], data[7], data[8]],
            });
        }

        let msg_type = status & 0xF0;
        let channel = status & 0x0F;
        match msg_type {
            0x90 if data.len() >= 3 && data[2] > 0 => Some(MidiMessage::NoteOn {
                device_id,
                channel,
                note: data[1],
                velocity: data[2],
            }),
            0x90 if data.len() >= 3 => Some(MidiMessage::NoteOff {
                device_id,
                channel,
                note: data[1],
                velocity: 0,
            }),
            0x80 if data.len() >= 3 => Some(MidiMessage::NoteOff {
                device_id,
                channel,
                note: data[1],
                velocity: data[2],
            }),
            0xB0 if data.len() >= 3 => Some(MidiMessage::ControlChange {
                device_id,
                channel,
                cc: data[1],
                value: data[2],
            }),
            _ => None,
        }
    }

    /// The device this message came from.
    pub fn device_id(&self) -> DeviceId {
        match self {
            MidiMessage::ControlChange { device_id, .. }
            | MidiMessage::NoteOn { device_id, .. }
            | MidiMessage::NoteOff { device_id, .. }
            | MidiMessage::ClockTick { device_id }
            | MidiMessage::ClockStart { device_id }
            | MidiMessage::ClockContinue { device_id }
            | MidiMessage::ClockStop { device_id }
            | MidiMessage::MtcQuarterFrame { device_id, .. }
            | MidiMessage::MtcFullFrame { device_id, .. } => *device_id,
        }
    }

    /// Unique key for mapping: encodes device + message type + channel + cc/note.
    /// Clock messages are not mappable — returns None.
    pub fn mapping_key(&self) -> Option<MidiKey> {
        match self {
            MidiMessage::ControlChange {
                device_id,
                channel,
                cc,
                ..
            } => Some(MidiKey::CC(*device_id, *channel, *cc)),
            MidiMessage::NoteOn {
                device_id,
                channel,
                note,
                ..
            }
            | MidiMessage::NoteOff {
                device_id,
                channel,
                note,
                ..
            } => Some(MidiKey::Note(*device_id, *channel, *note)),
            // Clock and timecode are engine-internal signals, not controls
            MidiMessage::ClockTick { .. }
            | MidiMessage::ClockStart { .. }
            | MidiMessage::ClockContinue { .. }
            | MidiMessage::ClockStop { .. }
            | MidiMessage::MtcQuarterFrame { .. }
            | MidiMessage::MtcFullFrame { .. } => None,
        }
    }

    /// Normalized value (0.0–1.0). Clock messages return 0.
    pub fn normalized_value(&self) -> f32 {
        match self {
            MidiMessage::ControlChange { value, .. } => f32::from(*value) / 127.0,
            MidiMessage::NoteOn { velocity, .. } => f32::from(*velocity) / 127.0,
            MidiMessage::NoteOff { .. }
            | MidiMessage::ClockTick { .. }
            | MidiMessage::ClockStart { .. }
            | MidiMessage::ClockContinue { .. }
            | MidiMessage::ClockStop { .. }
            | MidiMessage::MtcQuarterFrame { .. }
            | MidiMessage::MtcFullFrame { .. } => 0.0,
        }
    }
}

/// Unique identifier for a MIDI control (for mapping).
/// Includes `device_id` so the same CC# on different devices maps independently.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize, utoipa::ToSchema,
)]
pub enum MidiKey {
    /// CC message: (`device_id`, channel, `cc_number`)
    CC(DeviceId, u8, u8),
    /// Note message: (`device_id`, channel, `note_number`)
    Note(DeviceId, u8, u8),
}

impl MidiKey {
    pub fn device_id(&self) -> DeviceId {
        match self {
            MidiKey::CC(d, _, _) | MidiKey::Note(d, _, _) => *d,
        }
    }
}

impl std::fmt::Display for MidiKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MidiKey::CC(dev, ch, cc) => write!(f, "[dev{}] CC ch{} #{}", dev, ch + 1, cc),
            MidiKey::Note(dev, ch, note) => write!(f, "[dev{}] Note ch{} #{}", dev, ch + 1, note),
        }
    }
}

// ── MIDI Device Info ────────────────────────────────────────────────

/// Information about a connected MIDI device.
#[derive(Debug, Clone)]
pub struct MidiDeviceInfo {
    /// Stable ID for this session (assigned on scan).
    pub id: DeviceId,
    /// Human-readable device name.
    pub name: String,
    /// Whether this device is enabled for input.
    pub enabled: bool,
    /// Whether this device supports output (has a matching destination).
    pub has_output: bool,
    /// Controller profile (if one matched this device's name).
    pub profile: Option<Arc<ControllerProfileData>>,
}

impl MidiDeviceInfo {
    /// Profile display name for UI.
    pub fn profile_name(&self) -> &str {
        self.profile
            .as_ref()
            .map_or("Generic", |p| p.profile.name.as_str())
    }
}

// ── MIDI Device Manager ────────────────────────────────────────────

/// Manages N MIDI devices — input, output, device discovery, and message routing.
pub struct MidiDeviceManager {
    receiver: Receiver<MidiMessage>,
    sender: Sender<MidiMessage>,
    /// All known devices (by `DeviceId`).
    pub devices: HashMap<DeviceId, MidiDeviceInfo>,
    /// Next device ID to assign.
    next_device_id: DeviceId,
    /// Held alive so callbacks keep firing.
    input_connections: Vec<midir::MidiInputConnection<()>>,
    /// Output connections keyed by `DeviceId`. Mutex for interior mutability
    /// (`MidiOutputConnection::send` requires &mut self, but `send_raw` takes &self).
    output_connections: HashMap<DeviceId, Mutex<midir::MidiOutputConnection>>,
    /// Controller profile registry for device detection.
    pub profile_registry: ProfileRegistry,
    /// What a scan finds, for tests (see `find_for_test`).
    #[cfg(test)]
    found_for_test: Option<Result<Vec<String>, String>>,
}

/// Strip common directional suffixes from a MIDI port name to get its logical stem.
/// Used to pair input/output ports for multi-port USB MIDI devices.
///
/// Examples:
/// - "Tascam Model 12 MIDI In" → "Tascam Model 12 MIDI"
/// - "Tascam Model 12 MIDI Out" → "Tascam Model 12 MIDI"
/// - "APC MINI" → "APC MINI" (no suffix to strip)
fn strip_port_suffix(name: &str) -> &str {
    let lower = name.to_lowercase();
    // Strip directional suffixes. Order: longer first to avoid partial matches.
    let suffixes = [" input", " output", " in", " out"];
    for suffix in &suffixes {
        if lower.ends_with(suffix) {
            return &name[..name.len() - suffix.len()];
        }
    }
    name
}

impl MidiDeviceManager {
    /// Create a new device manager and scan for connected devices.
    ///
    /// # Errors
    ///
    /// Returns an error if the initial device scan fails — see [`scan_devices`](Self::scan_devices).
    pub fn new() -> anyhow::Result<Self> {
        let (sender, receiver) = channel();

        let mut mgr = Self {
            receiver,
            sender,
            devices: HashMap::new(),
            next_device_id: 0,
            input_connections: Vec::new(),
            output_connections: HashMap::new(),
            profile_registry: ProfileRegistry::new(),
            #[cfg(test)]
            found_for_test: None,
        };
        mgr.scan_devices()?;
        Ok(mgr)
    }

    /// A manager with no hardware behind it, for tests that need to drive the
    /// input path without a controller plugged in. Scanning is skipped, so a
    /// developer's own devices cannot wander into a test run.
    #[cfg(test)]
    pub(crate) fn detached() -> Self {
        let (sender, receiver) = channel();
        Self {
            receiver,
            sender,
            devices: HashMap::new(),
            next_device_id: 0,
            input_connections: Vec::new(),
            output_connections: HashMap::new(),
            profile_registry: ProfileRegistry::new(),
            #[cfg(test)]
            found_for_test: None,
        }
    }

    /// The next scans find controllers of these names, in this order, and
    /// connect to none — or fail, saying `Err`: a rescan without this
    /// computer's controllers in it.
    #[cfg(test)]
    pub(crate) fn find_for_test(&mut self, found: Result<&[&str], &str>) {
        self.found_for_test = Some(match found {
            Ok(names) => Ok(names.iter().map(|name| (*name).to_string()).collect()),
            Err(why) => Err(why.to_string()),
        });
    }

    #[cfg(test)]
    fn scan_as_found(&mut self, found: Result<Vec<String>, String>) -> anyhow::Result<()> {
        for name in found.map_err(|why| anyhow::anyhow!(why))? {
            let id = self.next_device_id;
            self.next_device_id += 1;
            let profile = self.profile_registry.detect(&name);
            self.devices.insert(
                id,
                MidiDeviceInfo {
                    id,
                    name,
                    enabled: true,
                    has_output: false,
                    profile,
                },
            );
        }
        Ok(())
    }

    /// Queue a message as if a device had sent it, registering that device so
    /// [`try_recv`](Self::try_recv) does not skip it as unknown.
    #[cfg(test)]
    pub(crate) fn inject(&mut self, msg: MidiMessage) {
        let id = msg.device_id();
        self.devices.entry(id).or_insert_with(|| MidiDeviceInfo {
            id,
            name: format!("Test device {id}"),
            enabled: true,
            has_output: false,
            profile: None,
        });
        let _ = self.sender.send(msg);
    }

    /// Load user controller profiles from a directory (e.g. `.varda/controller-profiles/`).
    pub fn load_user_profiles(&mut self, dir: &std::path::Path) {
        self.profile_registry.load_user_profiles(dir);
    }

    /// Scan for MIDI devices. Can be called again to rescan (hot-plug).
    ///
    /// # Errors
    ///
    /// Returns an error if the platform MIDI backend cannot create the throwaway
    /// `MidiInput`/`MidiOutput` clients used to enumerate ports. Failures to
    /// connect to an individual port are logged and skipped, not returned.
    pub fn scan_devices(&mut self) -> anyhow::Result<()> {
        // Disconnect existing connections by dropping them
        self.input_connections.clear();
        self.output_connections.clear();
        self.devices.clear();
        self.next_device_id = 0;
        // What a controller sent under the number it had is not taken for
        // another's: the numbers are given anew below.
        while self.receiver.try_recv().is_ok() {}
        #[cfg(test)]
        {
            if let Some(found) = self.found_for_test.clone() {
                return self.scan_as_found(found);
            }
        }

        // Snapshot output port names (throwaway MidiOutput, collect names, drop)
        let output_port_names: Vec<String> = {
            let midi_out = MidiOutput::new("Nida scan")
                .map_err(|e| anyhow::anyhow!("Failed to create MidiOutput for scan: {e}"))?;
            let ports = midi_out.ports();
            ports
                .iter()
                .map(|p| midi_out.port_name(p).unwrap_or_default())
                .collect()
        };

        // Snapshot input port names (throwaway MidiInput, collect names, drop)
        let input_port_names: Vec<String> = {
            let midi_in = MidiInput::new("Nida scan")
                .map_err(|e| anyhow::anyhow!("Failed to create MidiInput for scan: {e}"))?;
            let ports = midi_in.ports();
            ports
                .iter()
                .map(|p| midi_in.port_name(p).unwrap_or_default())
                .collect()
        };

        log::info!(
            "MIDI scan: {} input(s), {} output(s)",
            input_port_names.len(),
            output_port_names.len()
        );

        // Track which output names have been matched to an input
        let mut matched_outputs: Vec<bool> = vec![false; output_port_names.len()];

        // For each input: assign DeviceId, check matching output, connect
        for in_name in &input_port_names {
            let device_id = self.next_device_id;
            self.next_device_id += 1;

            // Two-pass output matching:
            // Pass 1: exact name match (case-insensitive) — handles simple devices (APC Mini)
            // Pass 2: stem match after stripping directional suffixes — handles multi-port
            //         devices (Tascam Model 12 MIDI In ↔ Tascam Model 12 MIDI Out)
            let matching_out_idx = output_port_names
                .iter()
                .enumerate()
                .position(|(j, out_name)| {
                    !matched_outputs[j] && out_name.to_lowercase() == in_name.to_lowercase()
                })
                .or_else(|| {
                    let in_stem = strip_port_suffix(in_name);
                    output_port_names
                        .iter()
                        .enumerate()
                        .position(|(j, out_name)| {
                            !matched_outputs[j]
                                && strip_port_suffix(out_name).eq_ignore_ascii_case(in_stem)
                        })
                });
            let has_output = matching_out_idx.is_some();

            if let Some(out_idx) = matching_out_idx {
                matched_outputs[out_idx] = true;
                self.connect_output(device_id, &output_port_names[out_idx]);
            }

            let profile = self.profile_registry.detect(in_name);
            let profile_name = profile
                .as_ref()
                .map_or("Generic", |p| p.profile.name.as_str());
            log::info!(
                "MIDI device [{device_id}]: {in_name} (profile={profile_name}, output={has_output})"
            );

            self.devices.insert(
                device_id,
                MidiDeviceInfo {
                    id: device_id,
                    name: in_name.clone(),
                    enabled: true,
                    has_output,
                    profile,
                },
            );

            // Connect input (fresh MidiInput per port — midir consumes it on connect).
            // Match by port name instead of index since each MidiInput::new() creates a
            // new CoreMIDI client and port ordering may differ between instances.
            let tx = self.sender.clone();
            let dev_id = device_id;
            let port_label = format!("Nida In {device_id}");
            match MidiInput::new(&port_label) {
                Ok(midi_in) => {
                    let ports = midi_in.ports();
                    let target_port = ports
                        .iter()
                        .find(|p| midi_in.port_name(p).is_ok_and(|n| n == *in_name));
                    if let Some(port) = target_port {
                        match midi_in.connect(
                            port,
                            &port_label,
                            move |_ts, data, ()| {
                                // Raw byte logging for diagnostics.
                                // Enable with RUST_LOG=varda::midi=debug
                                log::debug!(
                                    "[MIDI-RAW] dev={} len={} bytes: {:02X?}",
                                    dev_id,
                                    data.len(),
                                    data
                                );
                                if let Some(msg) = MidiMessage::from_bytes(data, dev_id) {
                                    let _ = tx.send(msg);
                                }
                            },
                            (),
                        ) {
                            Ok(conn) => {
                                log::debug!(
                                    "[MIDI] Connected input: '{in_name}' (dev={device_id})"
                                );
                                self.input_connections.push(conn);
                            }
                            Err(e) => log::warn!("Failed to connect MIDI input {in_name}: {e}"),
                        }
                    } else {
                        log::warn!(
                            "MIDI input port '{in_name}' not found during connect (port list changed?)"
                        );
                    }
                }
                Err(e) => log::warn!("Failed to create MidiInput for {in_name}: {e}"),
            }
        }

        // Register unmatched outputs as output-only devices
        for (j, out_name) in output_port_names.iter().enumerate() {
            if matched_outputs[j] {
                continue;
            }
            let device_id = self.next_device_id;
            self.next_device_id += 1;
            let profile = self.profile_registry.detect(out_name);
            let profile_name = profile
                .as_ref()
                .map_or("Generic", |p| p.profile.name.as_str());
            log::info!(
                "MIDI output-only device [{device_id}]: {out_name} (profile={profile_name})"
            );
            self.connect_output(device_id, out_name);
            self.devices.insert(
                device_id,
                MidiDeviceInfo {
                    id: device_id,
                    name: out_name.clone(),
                    enabled: true,
                    has_output: true,
                    profile,
                },
            );
        }

        Ok(())
    }

    /// Connect an output port by name and store the connection.
    fn connect_output(&mut self, device_id: DeviceId, port_name: &str) {
        match MidiOutput::new(&format!("Nida Out {device_id}")) {
            Ok(midi_out) => {
                let ports = midi_out.ports();
                let port = ports
                    .iter()
                    .find(|p| midi_out.port_name(p).is_ok_and(|n| n == port_name));
                if let Some(port) = port {
                    match midi_out.connect(port, &format!("Nida Out {device_id}")) {
                        Ok(conn) => {
                            self.output_connections.insert(device_id, Mutex::new(conn));
                        }
                        Err(e) => log::warn!("Failed to connect MIDI output {port_name}: {e}"),
                    }
                }
            }
            Err(e) => log::warn!("Failed to create MidiOutput for {port_name}: {e}"),
        }
    }

    /// Get the next MIDI message (non-blocking). Skips messages from disabled devices.
    pub fn try_recv(&self) -> Option<MidiMessage> {
        loop {
            match self.receiver.try_recv() {
                Ok(msg) => {
                    let dev_id = msg.device_id();
                    if let Some(info) = self.devices.get(&dev_id) {
                        if info.enabled {
                            return Some(msg);
                        }
                    }
                    // Device disabled or unknown — skip
                }
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => return None,
            }
        }
    }

    /// Send a Note On message to a specific device (by `device_id`).
    pub fn send_note_on(&self, device_id: DeviceId, channel: u8, note: u8, velocity: u8) {
        let status = 0x90 | (channel & 0x0F);
        self.send_raw(device_id, &[status, note, velocity]);
    }

    /// Send raw MIDI bytes to a specific device.
    pub fn send_raw(&self, device_id: DeviceId, bytes: &[u8]) {
        if let Some(conn_mutex) = self.output_connections.get(&device_id) {
            if let Ok(mut conn) = conn_mutex.lock() {
                if let Err(e) = conn.send(bytes) {
                    log::warn!("Failed to send MIDI to device {device_id}: {e}");
                }
            }
        }
    }

    /// Get device info by ID.
    pub fn device(&self, id: DeviceId) -> Option<&MidiDeviceInfo> {
        self.devices.get(&id)
    }

    /// Toggle a device's enabled state.
    pub fn set_device_enabled(&mut self, id: DeviceId, enabled: bool) {
        if let Some(info) = self.devices.get_mut(&id) {
            info.enabled = enabled;
            log::info!(
                "MIDI device [{}] {} → {}",
                id,
                info.name,
                if enabled { "enabled" } else { "disabled" }
            );
        }
    }

    /// Get a sorted list of all device infos (for UI display).
    pub fn device_list(&self) -> Vec<MidiDeviceInfo> {
        let mut list: Vec<_> = self.devices.values().cloned().collect();
        list.sort_by_key(|d| d.id);
        list
    }
}

// ── MIDI Mapping Store ──────────────────────────────────────────────

/// Persistent mapping from MIDI controls to parameter paths.
///
/// Parameter path format (UUIDs are stable 8-char hex):
///   crossfader                              → mixer crossfader position
///   deck/<uuid>/opacity                     → deck opacity
///   deck/<uuid>/param/<name>                → generator param (float)
///   deck/<uuid>/effect/<`effect_uuid>/param`/<name> → deck effect param (float)
///   ch/<uuid>/opacity                       → channel opacity
///   ch/<uuid>/effect/<`effect_uuid>/param`/<name>   → channel effect param (float)
///   master/effect/<`effect_uuid>/param`/<name>      → master effect param (float)
///   mod/<`mod_uuid`>/<`param_name`>             → modulation source param
#[derive(Debug, Clone)]
pub struct MidiMappingStore {
    /// `MidiKey` → parameter path
    pub mappings: HashMap<MidiKey, String>,
    /// Mappings of controllers that are not there now, as the show's file
    /// has them. They are the show's still: saved with it again
    /// ([`Self::to_config`]) and bound once their controller is found
    /// ([`Self::rebind`]). Left out, they were gone from the show with its
    /// next save: a show opened with its controller not plugged in — and
    /// Nida saves as it quits.
    pub waiting: Vec<MidiMappingEntry>,
    /// Whether learn mode is active
    pub learn_mode: bool,
    /// The parameter path waiting for the next MIDI input (learn target)
    pub learn_target: Option<String>,
}

impl Default for MidiMappingStore {
    fn default() -> Self {
        Self::new()
    }
}

impl MidiMappingStore {
    pub fn new() -> Self {
        Self {
            mappings: HashMap::new(),
            waiting: Vec::new(),
            learn_mode: false,
            learn_target: None,
        }
    }

    /// Set a mapping from a MIDI key to a parameter path
    pub fn set(&mut self, key: MidiKey, path: String) {
        log::info!("MIDI mapped {key} → {path}");
        self.mappings.insert(key, path);
    }

    /// Remove a mapping
    pub fn remove(&mut self, key: &MidiKey) {
        self.mappings.remove(key);
    }

    /// Get the parameter path for a MIDI key
    pub fn get(&self, key: &MidiKey) -> Option<&String> {
        self.mappings.get(key)
    }

    /// Toggle learn mode on/off. Clears learn target when turning off.
    pub fn toggle_learn(&mut self) {
        self.learn_mode = !self.learn_mode;
        if !self.learn_mode {
            self.learn_target = None;
        }
        log::info!(
            "MIDI learn mode: {}",
            if self.learn_mode { "ON" } else { "OFF" }
        );
    }

    /// Select a parameter path as the learn target (must be in learn mode).
    pub fn select_learn_target(&mut self, param_path: String) {
        if self.learn_mode {
            log::info!("MIDI learn target: {param_path}");
            self.learn_target = Some(param_path);
        }
    }

    /// Enter learn mode for a specific parameter path (legacy — used by main loop).
    pub fn start_learn(&mut self, param_path: String) {
        self.learn_mode = true;
        self.learn_target = Some(param_path);
        log::info!("MIDI learn mode: waiting for input...");
    }

    /// Cancel learn mode
    pub fn cancel_learn(&mut self) {
        self.learn_mode = false;
        self.learn_target = None;
    }

    /// Process a MIDI message in learn mode. Returns true if a mapping was created.
    /// Stays in learn mode — clears target so user can select another param.
    pub fn process_learn(&mut self, key: MidiKey) -> bool {
        if let Some(path) = self.learn_target.take() {
            self.set(key, path);
            // Stay in learn mode — user can select another param
            true
        } else {
            false
        }
    }

    /// Remove all mappings, those waiting for their controller too.
    pub fn clear_all(&mut self) {
        self.mappings.clear();
        self.waiting.clear();
        log::info!("MIDI mappings cleared");
    }

    /// How many mappings wait for each controller that is not there, by
    /// its name.
    pub fn waiting_for(&self) -> Vec<(String, usize)> {
        let mut by_name = std::collections::BTreeMap::<&str, usize>::new();
        for entry in &self.waiting {
            *by_name.entry(entry.device_name.as_str()).or_default() += 1;
        }
        by_name
            .into_iter()
            .map(|(name, count)| (name.to_string(), count))
            .collect()
    }

    /// Bind `entry` to its controller in `ids`, in place of what its control
    /// was mapped to. Whether it is bound: its controller is not there
    /// otherwise.
    fn bind(&mut self, entry: &MidiMappingEntry, ids: &ControllerIds<'_>) -> bool {
        let Some(&device_id) = ids.get(&(entry.device_name.as_str(), entry.device_nth)) else {
            return false;
        };
        let key = match entry.msg_type.as_str() {
            "cc" => MidiKey::CC(device_id, entry.channel, entry.number),
            "note" => MidiKey::Note(device_id, entry.channel, entry.number),
            _ => {
                log::warn!("Unknown MIDI message type '{}', skipping", entry.msg_type);
                return true;
            }
        };
        self.waiting.retain(|waiting| !waiting.same_control(entry));
        self.set(key, entry.param_path.clone());
        true
    }

    /// Keep `entry` until its controller is found, in place of one that
    /// waited for the same control.
    fn wait(&mut self, entry: MidiMappingEntry) {
        log::info!(
            "MIDI mapping waits for '{}', not connected: {} → {}",
            entry.device_name,
            entry.msg_type,
            entry.param_path
        );
        self.waiting.retain(|waiting| !waiting.same_control(&entry));
        self.waiting.push(entry);
    }

    /// The controllers have been looked for again and numbered anew
    /// ([`MidiDeviceManager::scan_devices`]): each mapping goes with its
    /// controller — by its name, and which of that name it is. `before`
    /// has the names by the numbers the mappings were made under. Those of
    /// a controller no longer there wait for it; those that waited for one
    /// now there are bound. Kept under their old numbers, they went to
    /// whichever controller got the number, and were saved under its name.
    ///
    /// `not_saved` says which mappings the save leaves out (those a
    /// controller's auto-map takes, see [`Self::to_config`]): one of them
    /// whose controller is gone is let go, not kept waiting — waiting, it
    /// would be saved.
    pub fn rebind(
        &mut self,
        before: &HashMap<DeviceId, String>,
        now: &HashMap<DeviceId, MidiDeviceInfo>,
        not_saved: impl Fn(&MidiKey) -> bool,
    ) {
        let were = which_of_their_name(before.iter().map(|(id, name)| (*id, name.as_str())));
        let are = which_of_their_name(now.iter().map(|(id, info)| (*id, info.name.as_str())));
        let ids: ControllerIds<'_> = are.iter().map(|(id, name)| (*name, *id)).collect();
        // Those that waited first: what a control is mapped to now wins.
        let mut entries: Vec<(MidiMappingEntry, bool)> = std::mem::take(&mut self.waiting)
            .into_iter()
            .map(|entry| (entry, true))
            .collect();
        let mut unnamed = HashMap::new();
        for (key, path) in std::mem::take(&mut self.mappings) {
            match were.get(&key.device_id()) {
                Some((name, nth)) => {
                    let saved = !not_saved(&key);
                    entries.push((MidiMappingEntry::of((*name).to_string(), *nth, &key, path), saved));
                }
                // Never seen: no controller had its number. As it was.
                None => {
                    unnamed.insert(key, path);
                }
            }
        }
        for (entry, saved) in entries {
            if !self.bind(&entry, &ids) && saved {
                self.wait(entry);
            }
        }
        for (key, path) in unnamed {
            self.mappings.entry(key).or_insert(path);
        }
    }

    /// Get all mappings sorted by device ID for display.
    pub fn sorted_mappings(&self) -> Vec<(MidiKey, String)> {
        let mut list: Vec<_> = self.mappings.iter().map(|(k, v)| (*k, v.clone())).collect();
        list.sort_by_key(|(k, _)| k.device_id());
        list
    }

    /// Export mappings to a serializable config using device names instead of IDs.
    /// Filters out any mappings whose key is handled by the auto-map engine so
    /// that `midi.json` only contains user-created manual mappings.
    pub fn to_config(
        &self,
        devices: &HashMap<DeviceId, MidiDeviceInfo>,
        auto_map: &AutoMapEngine,
    ) -> MidiConfig {
        let named = which_of_their_name(devices.iter().map(|(id, d)| (*id, d.name.as_str())));
        let mut mappings: Vec<MidiMappingEntry> = self
            .mappings
            .iter()
            .filter(|(key, _)| !auto_map.handles_key(key.device_id(), key))
            .map(|(key, path)| {
                let (device_name, nth) = named.get(&key.device_id()).map_or_else(
                    || (format!("unknown_{}", key.device_id()), 0),
                    |(name, nth)| ((*name).to_string(), *nth),
                );
                MidiMappingEntry::of(device_name, nth, key, path.clone())
            })
            .collect();
        // Those of controllers not there now are the show's as much — but
        // for a control mapped since.
        for entry in &self.waiting {
            if !mappings.iter().any(|mapped| mapped.same_control(entry)) {
                mappings.push(entry.clone());
            }
        }
        // In one order, not the map's, which is another each time: a show
        // saved again unchanged is the same file.
        mappings.sort_by(|a, b| a.control().cmp(&b.control()));
        MidiConfig {
            version: 1,
            mappings,
        }
    }

    /// Import mappings from config, resolving device names to current device
    /// IDs. Those of a controller that is not there wait for it
    /// ([`Self::waiting`]): they are not left out.
    pub fn load_from_config(
        &mut self,
        config: &MidiConfig,
        devices: &HashMap<DeviceId, MidiDeviceInfo>,
    ) {
        let named = which_of_their_name(devices.iter().map(|(id, d)| (*id, d.name.as_str())));
        let ids: ControllerIds<'_> = named.iter().map(|(id, name)| (*name, *id)).collect();
        for entry in &config.mappings {
            if !self.bind(entry, &ids) {
                self.wait(entry.clone());
            }
        }
    }
}

// ── MIDI Persistence Config ─────────────────────────────────────────

/// Serializable MIDI configuration for `.varda/midi.json`.
/// Uses device names (not IDs) so mappings survive device re-enumeration.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct MidiConfig {
    #[serde(default = "default_midi_version")]
    pub version: u32,
    #[serde(default)]
    pub mappings: Vec<MidiMappingEntry>,
}

fn default_midi_version() -> u32 {
    1
}

/// A single MIDI mapping entry (device name + CC/Note -> parameter path).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MidiMappingEntry {
    pub device_name: String,
    /// Which of the controllers of that name, in the order they are found:
    /// 0, which is not written, for the first — or the only one. Two
    /// controllers alike keep each their own mappings by it.
    #[serde(default, skip_serializing_if = "is_first")]
    pub device_nth: u32,
    pub msg_type: String, // "cc" or "note"
    pub channel: u8,
    pub number: u8,
    pub param_path: String,
}

#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_first(nth: &u32) -> bool {
    *nth == 0
}

/// Each controller's number, by its name and which of that name it is.
type ControllerIds<'a> = HashMap<(&'a str, u32), DeviceId>;

/// Each controller's name, and which of the controllers of that name it is
/// — in the order of their numbers, the order they were found in — by its
/// number.
fn which_of_their_name<'a>(
    controllers: impl Iterator<Item = (DeviceId, &'a str)>,
) -> HashMap<DeviceId, (&'a str, u32)> {
    let mut controllers: Vec<(DeviceId, &str)> = controllers.collect();
    controllers.sort_unstable_by_key(|(id, _)| *id);
    let mut seen: HashMap<&str, u32> = HashMap::new();
    controllers
        .into_iter()
        .map(|(id, name)| {
            let nth = seen.entry(name).or_default();
            let this = *nth;
            *nth += 1;
            (id, (name, this))
        })
        .collect()
}

impl MidiMappingEntry {
    /// The mapping of `key` on the `device_nth` controller named
    /// `device_name`.
    pub fn of(device_name: String, device_nth: u32, key: &MidiKey, param_path: String) -> Self {
        let (msg_type, channel, number) = match key {
            MidiKey::CC(_, ch, cc) => ("cc".to_string(), *ch, *cc),
            MidiKey::Note(_, ch, note) => ("note".to_string(), *ch, *note),
        };
        Self {
            device_name,
            device_nth,
            msg_type,
            channel,
            number,
            param_path,
        }
    }

    /// The control it maps: the controller, the kind of message, its
    /// channel and number.
    fn control(&self) -> (&str, u32, &str, u8, u8) {
        (
            &self.device_name,
            self.device_nth,
            &self.msg_type,
            self.channel,
            self.number,
        )
    }

    /// Whether `other` maps the same control of the same controller.
    pub fn same_control(&self, other: &Self) -> bool {
        self.control() == other.control()
    }

    /// Validate a single mapping entry. Returns a list of errors (empty = valid).
    pub fn validate(&self, prefix: &str) -> Vec<String> {
        let mut errors = Vec::new();
        if self.device_name.trim().is_empty() {
            errors.push(format!("{prefix}: device_name is empty"));
        }
        if self.msg_type != "cc" && self.msg_type != "note" {
            errors.push(format!(
                "{}: msg_type '{}' is invalid (expected \"cc\" or \"note\")",
                prefix, self.msg_type
            ));
        }
        if self.channel > 15 {
            errors.push(format!(
                "{}: channel {} exceeds MIDI range 0-15",
                prefix, self.channel
            ));
        }
        if self.number > 127 {
            errors.push(format!(
                "{}: number {} exceeds MIDI range 0-127",
                prefix, self.number
            ));
        }
        if self.param_path.trim().is_empty() {
            errors.push(format!("{prefix}: param_path is empty"));
        }
        errors
    }
}

impl MidiConfig {
    /// Validate the MIDI config for semantic correctness. Returns a list of errors.
    /// An empty list means the config is valid.
    pub fn validate(&self) -> Vec<String> {
        let mut errors = Vec::new();
        for (i, entry) in self.mappings.iter().enumerate() {
            errors.extend(entry.validate(&format!("mappings[{i}]")));
        }
        errors
    }

    /// Load from a JSON file
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be read or if its contents are not
    /// valid MIDI-config JSON. Semantic validation issues are logged as warnings
    /// and do not fail the load.
    pub fn load<P: AsRef<std::path::Path>>(path: P) -> anyhow::Result<Self> {
        let content = std::fs::read_to_string(path.as_ref())
            .with_context(|| format!("Failed to read MIDI config: {}", path.as_ref().display()))?;
        let config: MidiConfig = serde_json::from_str(&content)
            .with_context(|| format!("Failed to parse MIDI config: {}", path.as_ref().display()))?;
        let warnings = config.validate();
        for w in &warnings {
            log::warn!("MIDI config {}: {}", path.as_ref().display(), w);
        }
        Ok(config)
    }

    /// Save to a JSON file
    ///
    /// # Errors
    ///
    /// Returns an error if the config cannot be serialized to JSON or if the
    /// atomic write to `path` fails (missing directory, permissions, disk full).
    pub fn save<P: AsRef<std::path::Path>>(&self, path: P) -> anyhow::Result<()> {
        crate::persistence::atomic_write(path.as_ref(), &self.to_json()?)
    }

    /// The text [`MidiConfig::save`] writes, its problems logged.
    ///
    /// # Errors
    ///
    /// Returns an error if the config cannot be serialized to JSON.
    pub fn to_json(&self) -> anyhow::Result<String> {
        let errors = self.validate();
        for e in &errors {
            log::error!("MIDI config save: {e}");
        }
        serde_json::to_string_pretty(self).context("Failed to serialize MIDI config")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_midi_message_from_bytes_with_device_id() {
        let msg = MidiMessage::from_bytes(&[0x90, 60, 100], 42).unwrap();
        assert_eq!(msg.device_id(), 42);
        match msg {
            MidiMessage::NoteOn {
                device_id,
                channel,
                note,
                velocity,
            } => {
                assert_eq!(device_id, 42);
                assert_eq!(channel, 0);
                assert_eq!(note, 60);
                assert_eq!(velocity, 100);
            }
            _ => panic!("Expected NoteOn"),
        }
    }

    fn controllers(names: &[&str]) -> HashMap<DeviceId, MidiDeviceInfo> {
        (0..)
            .zip(names)
            .map(|(id, name)| {
                let info = MidiDeviceInfo {
                    id,
                    name: (*name).to_string(),
                    enabled: true,
                    has_output: false,
                    profile: None,
                };
                (id, info)
            })
            .collect()
    }

    fn names(devices: &HashMap<DeviceId, MidiDeviceInfo>) -> HashMap<DeviceId, String> {
        devices
            .iter()
            .map(|(id, device)| (*id, device.name.clone()))
            .collect()
    }

    fn knob(device: &str, number: u8, path: &str) -> MidiMappingEntry {
        MidiMappingEntry {
            device_name: device.into(),
            device_nth: 0,
            msg_type: "cc".into(),
            channel: 0,
            number,
            param_path: path.into(),
        }
    }

    /// A controller not there as the show's mappings are read: they are not
    /// left out — they wait for it, and are written with the show again.
    /// Left out, the next save took them out of the show.
    #[test]
    fn mappings_of_a_controller_not_there_wait_for_it_and_are_saved() {
        let config = MidiConfig {
            version: 1,
            mappings: vec![
                knob("nanoKONTROL", 1, "ch/b/opacity"),
                knob("APC mini", 8, "ch/c/opacity"),
                knob("APC mini", 7, "ch/a/opacity"),
            ],
        };
        let here = controllers(&["nanoKONTROL"]);
        let mut store = MidiMappingStore::new();
        store.load_from_config(&config, &here);
        assert_eq!(store.mappings.len(), 1);
        let bound = store.get(&MidiKey::CC(0, 0, 1)).map(String::as_str);
        assert_eq!(bound, Some("ch/b/opacity"));
        assert_eq!(store.waiting_for(), [("APC mini".to_string(), 2)]);

        let saved = store.to_config(&here, &AutoMapEngine::new());
        assert_eq!(
            saved.mappings,
            [
                knob("APC mini", 7, "ch/a/opacity"),
                knob("APC mini", 8, "ch/c/opacity"),
                knob("nanoKONTROL", 1, "ch/b/opacity"),
            ]
        );
        // Read again — the show opened again: they wait once.
        store.load_from_config(&config, &here);
        assert_eq!(store.waiting.len(), 2);
        assert_eq!(store.to_config(&here, &AutoMapEngine::new()).mappings.len(), 3);
        // The show opened with its controller plugged in: bound, none
        // waiting any more.
        let both = controllers(&["nanoKONTROL", "APC mini"]);
        let mut plugged = store.clone();
        plugged.load_from_config(&config, &both);
        assert!(plugged.waiting.is_empty(), "{:?}", plugged.waiting);
        assert_eq!(plugged.mappings.len(), 3);
        let bound = plugged.get(&MidiKey::CC(1, 0, 7)).map(String::as_str);
        assert_eq!(bound, Some("ch/a/opacity"));
        // Cleared by the operator, they are gone, the waiting ones too.
        store.clear_all();
        assert!(store.to_config(&here, &AutoMapEngine::new()).mappings.is_empty());
    }

    /// A rescan numbers the controllers anew: each keeps its own mappings,
    /// by name; one unplugged has its mappings wait, saved under its name,
    /// and takes them again when it is found.
    #[test]
    fn a_rescan_gives_each_controller_its_own_mappings() {
        let mut store = MidiMappingStore::new();
        let first = controllers(&["APC mini", "nanoKONTROL"]);
        store.set(MidiKey::CC(0, 0, 7), "apc".into());
        store.set(MidiKey::Note(1, 2, 60), "nano".into());
        let bound = |store: &MidiMappingStore, key: MidiKey| store.get(&key).cloned();

        // Numbered the other way round.
        let second = controllers(&["nanoKONTROL", "APC mini"]);
        store.rebind(&names(&first), &second, |_| false);
        assert_eq!(bound(&store, MidiKey::CC(1, 0, 7)).as_deref(), Some("apc"));
        assert_eq!(bound(&store, MidiKey::Note(0, 2, 60)).as_deref(), Some("nano"));
        assert_eq!(store.mappings.len(), 2);
        assert!(store.waiting.is_empty());

        // The APC unplugged: its mapping waits, and is saved under its name.
        let third = controllers(&["nanoKONTROL"]);
        store.rebind(&names(&second), &third, |_| false);
        assert_eq!(store.mappings.len(), 1);
        assert_eq!(bound(&store, MidiKey::Note(0, 2, 60)).as_deref(), Some("nano"));
        assert_eq!(store.waiting, [knob("APC mini", 7, "apc")]);
        let saved = store.to_config(&third, &AutoMapEngine::new());
        let saved_names: Vec<&str> = saved.mappings.iter().map(|m| m.device_name.as_str()).collect();
        assert_eq!(saved_names, ["APC mini", "nanoKONTROL"]);

        // Plugged in again, and found: its mapping is its own again.
        let fourth = controllers(&["APC mini", "nanoKONTROL"]);
        store.rebind(&names(&third), &fourth, |_| false);
        assert!(store.waiting.is_empty());
        assert_eq!(bound(&store, MidiKey::CC(0, 0, 7)).as_deref(), Some("apc"));
        assert_eq!(bound(&store, MidiKey::Note(1, 2, 60)).as_deref(), Some("nano"));
    }

    /// Two controllers alike keep each their own mappings: through a
    /// rescan, and in the show's file — where the second says which of the
    /// two it is, and the first, as ever, does not.
    #[test]
    fn two_controllers_alike_keep_each_their_own_mappings() {
        let both = controllers(&["APC mini", "APC mini"]);
        let mut store = MidiMappingStore::new();
        store.set(MidiKey::CC(0, 0, 7), "first".into());
        store.set(MidiKey::CC(1, 0, 7), "second".into());
        let bound = |store: &MidiMappingStore, device| store.get(&MidiKey::CC(device, 0, 7)).cloned();
        store.rebind(&names(&both), &both, |_| false);
        assert_eq!(bound(&store, 0).as_deref(), Some("first"));
        assert_eq!(bound(&store, 1).as_deref(), Some("second"));

        let second = MidiMappingEntry {
            device_nth: 1,
            ..knob("APC mini", 7, "second")
        };
        let saved = store.to_config(&both, &AutoMapEngine::new());
        assert_eq!(saved.mappings, [knob("APC mini", 7, "first"), second.clone()]);
        let text = serde_json::to_string(&saved).unwrap();
        assert_eq!(text.matches("device_nth").count(), 1, "{text}");
        let read: MidiConfig = serde_json::from_str(&text).unwrap();
        let mut again = MidiMappingStore::new();
        again.load_from_config(&read, &both);
        assert_eq!(bound(&again, 0).as_deref(), Some("first"));
        assert_eq!(bound(&again, 1).as_deref(), Some("second"));

        // One of the two unplugged: the second's mapping waits for it.
        let one = controllers(&["APC mini"]);
        store.rebind(&names(&both), &one, |_| false);
        assert_eq!(bound(&store, 0).as_deref(), Some("first"));
        assert_eq!(store.mappings.len(), 1);
        assert_eq!(store.waiting, [second]);
        assert_eq!(store.to_config(&one, &AutoMapEngine::new()).mappings, saved.mappings);
    }

    /// A mapping the save leaves out — a control its controller's auto-map
    /// takes — goes with its controller through a rescan, and is let go
    /// when the controller is gone: kept waiting, it would be saved.
    #[test]
    fn a_mapping_the_save_leaves_out_does_not_wait() {
        let both = controllers(&["APC mini", "nanoKONTROL"]);
        let the_apcs = |key: &MidiKey| key.device_id() == 0;
        let mut store = MidiMappingStore::new();
        store.set(MidiKey::CC(0, 0, 48), "left out".into());
        store.set(MidiKey::CC(1, 0, 48), "by hand".into());
        let turned = controllers(&["nanoKONTROL", "APC mini"]);
        store.rebind(&names(&both), &turned, the_apcs);
        assert_eq!(store.get(&MidiKey::CC(1, 0, 48)).map(String::as_str), Some("left out"));
        assert_eq!(store.get(&MidiKey::CC(0, 0, 48)).map(String::as_str), Some("by hand"));

        let the_apcs = |key: &MidiKey| key.device_id() == 1;
        store.rebind(&names(&turned), &controllers(&["nanoKONTROL"]), the_apcs);
        assert_eq!(store.mappings.len(), 1);
        assert_eq!(store.get(&MidiKey::CC(0, 0, 48)).map(String::as_str), Some("by hand"));
        assert!(store.waiting.is_empty(), "{:?}", store.waiting);
    }

    /// A control mapped while its old mapping waited is written once, as it
    /// is mapped now.
    #[test]
    fn a_control_mapped_since_is_saved_as_it_is_mapped_now() {
        let mut store = MidiMappingStore::new();
        store.waiting = vec![knob("APC mini", 7, "old")];
        let here = controllers(&["APC mini"]);
        store.set(MidiKey::CC(0, 0, 7), "new".into());
        let saved = store.to_config(&here, &AutoMapEngine::new());
        assert_eq!(saved.mappings, [knob("APC mini", 7, "new")]);
        store.rebind(&names(&here), &here, |_| false);
        assert_eq!(store.get(&MidiKey::CC(0, 0, 7)).map(String::as_str), Some("new"));
        assert!(store.waiting.is_empty());
    }

    /// The mappings are saved in one order, not the map's, which is another
    /// each time: a show saved again unchanged is the same file.
    #[test]
    fn mappings_are_saved_in_one_order() {
        let here = controllers(&["B", "A"]);
        let saved: Vec<Vec<MidiMappingEntry>> = (0..4)
            .map(|_| {
                let mut store = MidiMappingStore::new();
                for n in 0..40_u8 {
                    store.set(MidiKey::CC(u32::from(n % 2), n % 3, n), format!("p{n}"));
                }
                store.to_config(&here, &AutoMapEngine::new()).mappings
            })
            .collect();
        assert_eq!(saved[0].len(), 40);
        assert!(saved.iter().all(|mappings| *mappings == saved[0]));
        assert_eq!(saved[0][0].device_name, "A");
        assert_eq!(saved[0][39].device_name, "B");
    }

    #[test]
    fn test_midi_key_includes_device_id() {
        let msg1 = MidiMessage::from_bytes(&[0xB0, 48, 64], 0).unwrap();
        let msg2 = MidiMessage::from_bytes(&[0xB0, 48, 64], 1).unwrap();
        let key1 = msg1.mapping_key().unwrap();
        let key2 = msg2.mapping_key().unwrap();
        // Same CC on different devices should be different keys
        assert_ne!(key1, key2);
        assert_eq!(key1.device_id(), 0);
        assert_eq!(key2.device_id(), 1);
    }

    #[test]
    fn test_midi_key_same_device_same_control() {
        let msg1 = MidiMessage::from_bytes(&[0xB0, 48, 64], 5).unwrap();
        let msg2 = MidiMessage::from_bytes(&[0xB0, 48, 100], 5).unwrap();
        // Same device, same CC — keys should match (different values don't matter)
        assert_eq!(msg1.mapping_key(), msg2.mapping_key());
    }

    #[test]
    fn test_clock_tick_parsed() {
        let msg = MidiMessage::from_bytes(&[0xF8], 7).unwrap();
        assert!(matches!(msg, MidiMessage::ClockTick { device_id: 7 }));
        assert!(msg.mapping_key().is_none());
    }

    #[test]
    fn test_clock_start_stop_continue() {
        let start = MidiMessage::from_bytes(&[0xFA], 0).unwrap();
        assert!(matches!(start, MidiMessage::ClockStart { .. }));

        let cont = MidiMessage::from_bytes(&[0xFB], 0).unwrap();
        assert!(matches!(cont, MidiMessage::ClockContinue { .. }));

        let stop = MidiMessage::from_bytes(&[0xFC], 0).unwrap();
        assert!(matches!(stop, MidiMessage::ClockStop { .. }));
    }

    /// The first thing timecode over MIDI has to survive is this parser. A
    /// quarter frame that arrived as a control change would be silently
    /// mappable to a fader instead of driving the show.
    #[test]
    fn a_quarter_frame_is_read_as_timecode_and_kept_off_the_mapping_table() {
        let msg = MidiMessage::from_bytes(&[0xF1, 0x37], 4).expect("a quarter frame");
        assert!(matches!(
            msg,
            MidiMessage::MtcQuarterFrame {
                device_id: 4,
                data: 0x37
            }
        ));
        assert_eq!(msg.device_id(), 4);
        assert!(
            msg.mapping_key().is_none(),
            "timecode is an engine signal, not a control"
        );
        assert!((msg.normalized_value() - 0.0).abs() < f32::EPSILON);

        assert!(
            MidiMessage::from_bytes(&[0xF1], 4).is_none(),
            "a status byte with its data byte lost carries no nibble"
        );
    }

    /// How a master says where it jumped to. The payload is lifted out of its
    /// wrapper here and read as an address further in, so the shape is all this
    /// layer has to get right.
    #[test]
    fn a_locate_arrives_as_universal_real_time_sysex() {
        let bytes = [0xF0, 0x7F, 0x7F, 0x01, 0x01, 0x21, 0x0A, 0x1E, 0x0C, 0xF7];
        let msg = MidiMessage::from_bytes(&bytes, 2).expect("a full frame");
        assert!(matches!(
            msg,
            MidiMessage::MtcFullFrame {
                device_id: 2,
                payload: [0x21, 0x0A, 0x1E, 0x0C]
            }
        ));
    }

    /// A busy bus carries plenty of system-exclusive traffic that is not
    /// timecode. Mistaking a synth patch dump for a locate would throw the show
    /// to wherever those bytes happened to spell.
    #[test]
    fn other_sysex_traffic_is_not_mistaken_for_a_locate() {
        // A device enquiry: same universal prefix, different sub-id.
        let enquiry = [0xF0, 0x7F, 0x7F, 0x06, 0x01, 0x00, 0x00, 0x00, 0x00, 0xF7];
        assert!(MidiMessage::from_bytes(&enquiry, 0).is_none());

        // A manufacturer's own dump, which is not universal at all.
        let dump = [0xF0, 0x43, 0x00, 0x01, 0x01, 0x10, 0x20, 0x30, 0x40, 0xF7];
        assert!(MidiMessage::from_bytes(&dump, 0).is_none());

        // Truncated: the address is not all there.
        let short = [0xF0, 0x7F, 0x7F, 0x01, 0x01, 0x21, 0xF7];
        assert!(MidiMessage::from_bytes(&short, 0).is_none());
    }

    #[test]
    fn test_midi_key_display_with_device() {
        let key = MidiKey::CC(3, 0, 48);
        let display = format!("{key}");
        assert!(display.contains("dev3"));
        assert!(display.contains("48"));
    }

    #[test]
    fn test_mapping_store_clear_all() {
        let mut store = MidiMappingStore::new();
        store.set(MidiKey::CC(0, 0, 48), "crossfader".to_string());
        store.set(MidiKey::Note(1, 0, 36), "ch/aabbccdd/opacity".to_string());
        assert_eq!(store.mappings.len(), 2);
        store.clear_all();
        assert_eq!(store.mappings.len(), 0);
    }

    #[test]
    fn test_mapping_store_sorted_by_device() {
        let mut store = MidiMappingStore::new();
        store.set(MidiKey::CC(2, 0, 48), "b".to_string());
        store.set(MidiKey::CC(0, 0, 48), "a".to_string());
        store.set(MidiKey::Note(1, 0, 36), "c".to_string());
        let sorted = store.sorted_mappings();
        assert_eq!(sorted[0].0.device_id(), 0);
        assert_eq!(sorted[1].0.device_id(), 1);
        assert_eq!(sorted[2].0.device_id(), 2);
    }

    #[test]
    fn test_profile_registry_detect() {
        let registry = ProfileRegistry::new();
        let apc = registry.detect("APC MINI");
        assert!(apc.is_some());
        assert_eq!(apc.unwrap().profile.name, "Akai APC Mini mk1");

        let apc2 = registry.detect("Apc Mini mk2");
        assert!(apc2.is_some());

        let generic = registry.detect("Novation Launchpad");
        assert!(generic.is_none());
    }

    #[test]
    fn test_strip_port_suffix_midi_in_out() {
        assert_eq!(
            strip_port_suffix("Tascam Model 12 MIDI In"),
            "Tascam Model 12 MIDI"
        );
        assert_eq!(
            strip_port_suffix("Tascam Model 12 MIDI Out"),
            "Tascam Model 12 MIDI"
        );
    }

    #[test]
    fn test_strip_port_suffix_daw_control() {
        assert_eq!(
            strip_port_suffix("Tascam Model 12 DAW CONTROL MIDI In"),
            "Tascam Model 12 DAW CONTROL MIDI"
        );
        assert_eq!(
            strip_port_suffix("Tascam Model 12 DAW CONTROL MIDI Out"),
            "Tascam Model 12 DAW CONTROL MIDI"
        );
    }

    #[test]
    fn test_strip_port_suffix_simple_in_out() {
        assert_eq!(strip_port_suffix("Digitakt In"), "Digitakt");
        assert_eq!(strip_port_suffix("Digitakt Out"), "Digitakt");
    }

    #[test]
    fn test_strip_port_suffix_no_suffix() {
        assert_eq!(strip_port_suffix("APC MINI"), "APC MINI");
        assert_eq!(strip_port_suffix("Launchpad X"), "Launchpad X");
    }

    #[test]
    fn test_strip_port_suffix_input_output() {
        assert_eq!(strip_port_suffix("Device MIDI Input"), "Device MIDI");
        assert_eq!(strip_port_suffix("Device MIDI Output"), "Device MIDI");
    }

    #[test]
    fn test_stem_pairing_matches() {
        // Two ports that differ only by In/Out suffix should share a stem
        let in_stem = strip_port_suffix("Tascam Model 12 MIDI In");
        let out_stem = strip_port_suffix("Tascam Model 12 MIDI Out");
        assert_eq!(in_stem, out_stem);

        // DAW CONTROL ports should pair separately
        let daw_in = strip_port_suffix("Tascam Model 12 DAW CONTROL MIDI In");
        let daw_out = strip_port_suffix("Tascam Model 12 DAW CONTROL MIDI Out");
        assert_eq!(daw_in, daw_out);

        // Main and DAW should NOT match each other
        assert_ne!(in_stem, daw_in);
    }

    #[test]
    fn test_midi_config_validate_valid() {
        let config = MidiConfig {
            version: 1,
            mappings: vec![MidiMappingEntry {
                device_name: "APC Mini".into(),
                device_nth: 0,
                msg_type: "cc".into(),
                channel: 0,
                number: 48,
                param_path: "ch/aabbccdd/opacity".into(),
            }],
        };
        assert!(config.validate().is_empty());
    }

    #[test]
    fn test_midi_config_validate_empty_device() {
        let entry = MidiMappingEntry {
            device_name: String::new(),
            device_nth: 0,
            msg_type: "cc".into(),
            channel: 0,
            number: 0,
            param_path: "ch/aabbccdd/opacity".into(),
        };
        assert!(entry
            .validate("m[0]")
            .iter()
            .any(|e| e.contains("device_name")));
    }

    #[test]
    fn test_midi_config_validate_bad_msg_type() {
        let entry = MidiMappingEntry {
            device_name: "dev".into(),
            device_nth: 0,
            msg_type: "sysex".into(),
            channel: 0,
            number: 0,
            param_path: "ch/aabbccdd/opacity".into(),
        };
        assert!(entry
            .validate("m[0]")
            .iter()
            .any(|e| e.contains("msg_type")));
    }

    #[test]
    fn test_midi_config_validate_channel_out_of_range() {
        let entry = MidiMappingEntry {
            device_name: "dev".into(),
            device_nth: 0,
            msg_type: "note".into(),
            channel: 16,
            number: 60,
            param_path: "ch/aabbccdd/opacity".into(),
        };
        assert!(entry.validate("m[0]").iter().any(|e| e.contains("channel")));
    }

    #[test]
    fn test_midi_config_validate_empty_param_path() {
        let entry = MidiMappingEntry {
            device_name: "dev".into(),
            device_nth: 0,
            msg_type: "cc".into(),
            channel: 0,
            number: 0,
            param_path: String::new(),
        };
        assert!(entry
            .validate("m[0]")
            .iter()
            .any(|e| e.contains("param_path")));
    }

    // ── Helper for building an AutoMapEngine with a registered device ──

    fn make_auto_map_engine(
        device_id: DeviceId,
        grid_range: [u8; 2],
        fader_range: [u8; 2],
    ) -> AutoMapEngine {
        use crate::midi::controller_profile::*;
        use std::sync::Arc;

        let profile = ControllerProfileData {
            profile: ProfileMeta {
                name: "test".into(),
                name_match: "test".into(),
            },
            leds: None,
            controls: vec![
                ControlDef {
                    name: "pads".into(),
                    control_type: "button".into(),
                    midi_type: "note".into(),
                    channel: 0,
                    range: grid_range,
                    has_led: false,
                },
                ControlDef {
                    name: "faders".into(),
                    control_type: "fader".into(),
                    midi_type: "cc".into(),
                    channel: 0,
                    range: fader_range,
                    has_led: false,
                },
            ],
            auto_map: Some(AutoMapConfig {
                strategy: "grid".into(),
                grid_control: "pads".into(),
                fader_control: "faders".into(),
                shift_control: None,
                page_buttons_control: None,
                columns: 8,
                rows: 8,
                tap_hold_threshold_ms: 300,
                tap_action: "toggle_mute".into(),
                hold_action: "solo".into(),
                fader_target: "opacity".into(),
                last_fader_target: None,
                led_rules: AutoMapLedRules {
                    active: "green".into(),
                    muted: "red".into(),
                    zero_opacity: "yellow".into(),
                    soloed: "blue".into(),
                    empty: "off".into(),
                },
            }),
        };
        let mut engine = AutoMapEngine::new();
        engine.register_device(device_id, Arc::new(profile));
        engine
    }

    #[test]
    fn test_to_config_filters_auto_mapped_keys() {
        let dev_id: DeviceId = 1;
        // Grid pads: notes 0–63, faders: CC 48–55
        let auto_map = make_auto_map_engine(dev_id, [0, 63], [48, 55]);

        let mut store = MidiMappingStore::new();
        // Auto-mapped key (grid note within 0–63) — should be filtered
        store
            .mappings
            .insert(MidiKey::Note(dev_id, 0, 10), "deck/aabbccdd/trigger".into());
        // Auto-mapped key (fader CC within 48–55) — should be filtered
        store
            .mappings
            .insert(MidiKey::CC(dev_id, 0, 50), "ch/aabbccdd/opacity".into());
        // Manual mapping (CC outside auto-map range) — should be kept
        store
            .mappings
            .insert(MidiKey::CC(dev_id, 0, 99), "ch/eeff0011/opacity".into());

        let mut devices = HashMap::new();
        devices.insert(
            dev_id,
            MidiDeviceInfo {
                id: dev_id,
                name: "TestDev".into(),
                enabled: true,
                has_output: false,
                profile: None,
            },
        );

        let config = store.to_config(&devices, &auto_map);
        assert_eq!(config.mappings.len(), 1);
        assert_eq!(config.mappings[0].param_path, "ch/eeff0011/opacity");
        assert_eq!(config.mappings[0].number, 99);
    }

    #[test]
    fn test_to_config_no_automap_passes_all() {
        let dev_id: DeviceId = 1;
        let auto_map = AutoMapEngine::new(); // empty — no devices registered

        let mut store = MidiMappingStore::new();
        store
            .mappings
            .insert(MidiKey::Note(dev_id, 0, 10), "deck/aabbccdd/trigger".into());
        store
            .mappings
            .insert(MidiKey::CC(dev_id, 0, 50), "ch/aabbccdd/opacity".into());

        let mut devices = HashMap::new();
        devices.insert(
            dev_id,
            MidiDeviceInfo {
                id: dev_id,
                name: "TestDev".into(),
                enabled: true,
                has_output: false,
                profile: None,
            },
        );

        let config = store.to_config(&devices, &auto_map);
        assert_eq!(config.mappings.len(), 2);
    }
}
