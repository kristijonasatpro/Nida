//! The audio mixer as the rest of the app sees it: kept in step with the scene
//! every frame, and edited by commands.

use super::super::VardaApp;
use crate::audio_mix::{AudioMixError, ClipSource, LiveFeed, LiveSound, NO_FEED};
use crate::engine::{CommandResult, ErrorCode};

impl From<AudioMixError> for CommandResult {
    fn from(e: AudioMixError) -> Self {
        CommandResult::Err {
            // (Its inputs just changed: there, and to be asked again.)
            code: match e {
                AudioMixError::InputsChanged(_) => ErrorCode::Unavailable,
                _ => ErrorCode::NotFound,
            },
            message: e.to_string(),
        }
    }
}

fn done(result: Result<(), AudioMixError>) -> CommandResult {
    match result {
        Ok(()) => CommandResult::Ok,
        Err(e) => e.into(),
    }
}

/// A processing setting for [`VardaApp::cmd_set_audio_processing`].
#[derive(Debug, Clone, Copy)]
pub enum AudioProcessing {
    LowCut(crate::audio_mix::LowCutConfig),
    Gate(crate::audio_mix::GateConfig),
    Eq(crate::audio_mix::EqConfig),
    DeEsser(crate::audio_mix::DeEsserConfig),
    Leveler(crate::audio_mix::LevelerConfig),
    Limiter(crate::audio_mix::LimiterConfig),
}

/// The layers showing each source, as indices into `sources` (every layer's
/// source, in the scene's order): one group for one source, in the order
/// first seen — one sound for a source however many layers show it, as vMix
/// has one sound for an input, whatever shows it.
pub(crate) fn by_source<'a>(sources: impl Iterator<Item = &'a str>) -> Vec<Vec<usize>> {
    let mut seen: Vec<&str> = Vec::new();
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for (i, source) in sources.enumerate() {
        if let Some(at) = seen.iter().position(|s| *s == source) {
            groups[at].push(i);
        } else {
            seen.push(source);
            groups.push(vec![i]);
        }
    }
    groups
}

/// The receiver an NDI or stream layer takes its source with: one for a
/// source, whichever layers show it.
#[derive(Clone, Copy, Hash, PartialEq, Eq)]
enum Receiver {
    Ndi(usize),
    Stream(usize),
}

/// A capture card's sound as the mixer's next look will have it
/// (`VardaApp::card_sounds`).
struct CardSound<'a> {
    id: crate::camera::CameraId,
    /// The layer its sound is given to.
    deck: &'a crate::deck::Deck,
    rate: u32,
    channels: u16,
    /// What its sound is picked up under.
    key: u64,
    /// The strip it runs under till the look, if another layer's.
    was: Option<String>,
}

impl VardaApp {
    /// Bring the mixer in line with this frame: which decks have sound, what
    /// is on air (see `on_air`), input devices and sound devices. Called once
    /// per rendered frame.
    pub fn update_audio_mix(&mut self) {
        // Sound inputs listed late (macOS was asking for the microphone as
        // the app started): taken as soon as they are.
        if let Some(listing) = &self.audio_inputs_pending {
            match listing.try_recv() {
                Ok(inputs) => {
                    self.audio_manager.adopt(inputs);
                    self.audio_inputs_pending = None;
                    self.session.notifications.info("Sound inputs ready");
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.audio_inputs_pending = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        self.relist_audio_inputs();
        // The captures opened on their own threads since, taken.
        self.audio_manager.poll_opens();
        let clips: Vec<ClipSource> = self
            .mixer
            .channels()
            .iter()
            .flat_map(|ch| &ch.decks)
            .filter_map(|slot| {
                slot.deck.clip_audio().map(|shared| ClipSource {
                    deck_uuid: slot.deck.uuid().to_string(),
                    name: slot.deck.source_name().to_string(),
                    shared,
                })
            })
            .collect();
        self.audio_mix.sync_clips(clips);
        let live = self.live_sounds();
        self.audio_mix.sync_live(live);
        self.update_on_air();
        // A device unplugged: its capture let go, the operator told; its
        // inputs are taken again as soon as it is back.
        for name in self.audio_manager.forget_lost() {
            self.notify_error(format!(
                "Sound from '{name}' stopped — unplugged? It is taken again as soon as it is back."
            ));
        }
        // The devices having changed, a capture sending only zeros — its
        // device made anew by its driver — is opened again, once.
        self.audio_manager.reopen_silent();
        self.audio_manager.reopen_pins();
        self.audio_mix.connect_inputs(&mut self.audio_manager);
        self.audio_mix.poll_devices();
        match self.audio_mix.take_nida_audio_installed() {
            Some(Ok(crate::nida_audio::Outcome::Installed)) => self.notify_info(
                "Nida Audio is installed. It is among the sound devices once the Mac has been \
                 restarted: then set a bus to play on it, and choose Nida Audio as the \
                 microphone in the other app.",
            ),
            Some(Ok(crate::nida_audio::Outcome::Declined)) => {
                self.notify_info("Nida Audio was not installed: the password was not given.");
            }
            Some(Err(why)) => self.notify_error(why),
            None => {}
        }
    }

    /// The sound devices changed (see `audio::device_watch`): list the
    /// inputs again, half a second on — a device plugged in is said several
    /// times — on a thread of their own, and take the listing as it comes.
    /// The mixer's lists of devices are made again too.
    fn relist_audio_inputs(&mut self) {
        let now = std::time::Instant::now();
        if crate::audio::device_watch::take_changed() {
            self.audio_rescan_due = Some(now + std::time::Duration::from_millis(500));
        }
        if let Some(listing) = &self.audio_inputs_rescan {
            match listing.try_recv() {
                Ok(inputs) => {
                    self.audio_manager.readopt(inputs);
                    // Silent captures opened again from the devices listed
                    // now, not the list from before they changed.
                    self.audio_manager.devices_changed();
                    self.audio_inputs_rescan = None;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.audio_inputs_rescan = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        let idle = self.audio_inputs_rescan.is_none() && self.audio_inputs_pending.is_none();
        if idle && self.audio_rescan_due.is_some_and(|at| now >= at) {
            self.audio_rescan_due = None;
            self.audio_inputs_rescan = crate::audio::AudioManager::list_in_background();
            self.audio_mix.rescan_devices();
        }
    }

    /// The sound of every live source in the scene: each NDI source's and
    /// stream input's ([`Self::source_sounds`]), and each camera's whose
    /// sound comes with its pictures ([`Self::camera_sounds`]).
    fn live_sounds(&self) -> Vec<LiveSound> {
        let mut sounds = self.source_sounds();
        sounds.extend(self.camera_sounds());
        sounds
    }

    /// Every NDI source and stream input (SRT, RTMP, HLS) in the scene, in
    /// the order first seen: its source (`ndi:<name>`, `stream:<address>`)
    /// and the layers showing it, each with its receiver, in the scene's
    /// order — with sound yet or not.
    fn source_layers(&self) -> Vec<(String, Vec<(&crate::deck::Deck, Receiver)>)> {
        let ndi = &self.external_io.ndi_manager;
        let streams = &self.external_io.stream_manager;
        let mut layers: Vec<(String, &crate::deck::Deck, Receiver)> = Vec::new();
        for slot in self.mixer.channels().iter().flat_map(|ch| &ch.decks) {
            let deck = &slot.deck;
            let (source, receiver) = if let Some(idx) = deck.ndi_receiver_idx() {
                let source = ndi.receiver_source(idx).map(|name| format!("ndi:{name}"));
                (source, Receiver::Ndi(idx))
            } else if let Some(idx) = deck.srt_receiver_idx() {
                let source = streams.receiver_url(idx).map(|url| format!("stream:{url}"));
                (source, Receiver::Stream(idx))
            } else {
                continue;
            };
            // A receiver that would not say what it takes is its own source.
            let source = source.unwrap_or_else(|| format!("layer:{}", deck.uuid()));
            layers.push((source, deck, receiver));
        }
        by_source(layers.iter().map(|(source, ..)| source.as_str()))
            .into_iter()
            .map(|showing| {
                let source = layers[showing[0]].0.clone();
                let of_it = showing.iter().map(|&i| (layers[i].1, layers[i].2)).collect();
                (source, of_it)
            })
            .collect()
    }

    /// A show opened whose layers each had a strip (an older Nida's): every
    /// live source is given one of them — see
    /// [`crate::audio_mix::AudioEngine::adopt_layer_strips`] — and the
    /// operator told of each source whose layers' strips were set
    /// differently, since only one of them could be taken. Called by the
    /// show's loader, its scene and its sound settings just loaded.
    pub(crate) fn adopt_layer_strips(&mut self) {
        let sources = self.saved_live_sources();
        let asked: Vec<(String, Vec<String>, bool)> = sources
            .iter()
            .map(|(uuid, decks, last_fed, _)| (uuid.clone(), decks.clone(), *last_fed))
            .collect();
        let differing = self.audio_mix.adopt_layer_strips(&asked);
        let names: Vec<&str> = sources
            .iter()
            .filter(|(uuid, ..)| differing.contains(uuid))
            .map(|(.., name)| name.as_str())
            .collect();
        if !names.is_empty() {
            self.session.notifications.warn(format!(
                "Sound: one strip now for each source, whichever inputs show it. Where its \
                 inputs' strips were not set alike it starts Off, without Audio Auto — set \
                 it as you want it and save: {}",
                names.join(", ")
            ));
        }
    }

    /// Before any command is carried out: tell the mixer which layers show
    /// each live source now. A source whose inputs are no longer exactly
    /// the ones the mixer saw — one added, removed or brought back by a
    /// command earlier in the same batch — takes no command for its strip
    /// till the mixer has looked, a frame on. Only that: the scene as it
    /// stands between two commands of a batch is not taken in (see
    /// `AudioEngine::note_inputs_now`).
    pub(crate) fn note_inputs_now(&mut self) {
        let now = self.source_layers_now();
        // (And the capture cards' layers: a card's strip is its layer's.)
        let cards: Vec<String> = self
            .mixer
            .channels()
            .iter()
            .flat_map(|ch| &ch.decks)
            .filter(|slot| slot.deck.source_type() == "camera")
            .map(|slot| slot.deck.uuid().to_string())
            .collect();
        self.audio_mix.note_inputs(&now, Some(&cards));
    }

    /// Each live source's strip and the layers showing the source now.
    fn source_layers_now(&self) -> Vec<(String, Vec<String>)> {
        self.source_layers()
            .into_iter()
            .map(|(source, layers)| {
                (
                    crate::audio_mix::live_strip_uuid(&source),
                    layers.iter().map(|(deck, _)| deck.uuid().to_string()).collect(),
                )
            })
            .collect()
    }

    /// The sound settings as the show saves them: each live source's strip
    /// with the layers the scene shows the source by now — an input that
    /// could not be opened on this Mac among them, by what it was saved as
    /// (see `AudioEngine::config_for_saving`).
    pub(crate) fn sound_settings_to_save(&self) -> crate::audio_mix::AudioMixConfig {
        let scene: Vec<(String, Vec<String>, bool)> = self
            .saved_live_sources()
            .into_iter()
            .map(|(uuid, decks, last_fed, _)| (uuid, decks, last_fed))
            .collect();
        // Each capture card's layers, in the scene's order. One that is
        // not connected on this Mac too — connected where the show is
        // opened next, its sound is new there: by the device it was saved
        // as; saved by name alone (an older show), each layer on its own —
        // two cards may share a name.
        let mut cards: Vec<(String, Vec<String>)> = Vec::new();
        for slot in self.mixer.channels().iter().flat_map(|ch| &ch.decks) {
            if slot.deck.source_type() != "camera" {
                continue;
            }
            let Some(id) = slot.deck.camera_id() else {
                continue;
            };
            let layer = slot.deck.uuid().to_string();
            let card = if id != crate::camera::UNBOUND_CAMERA {
                format!("connected:{id:?}")
            } else if let Some(device) = &slot.deck.camera_device {
                format!("device:{device}")
            } else {
                format!("alone:{layer}")
            };
            match cards.iter_mut().find(|(has, _)| *has == card) {
                Some((_, layers)) => layers.push(layer),
                None => cards.push((card, vec![layer])),
            }
        }
        let cards: Vec<Vec<String>> = cards.into_iter().map(|(_, layers)| layers).collect();
        // The layer each sounding card's sound is under at the next look,
        // and the sounds that look will hand there from another input.
        let card_sounds = self.card_sounds();
        let holders: Vec<String> = card_sounds.iter().map(|card| card.deck.uuid().to_string()).collect();
        let handed: Vec<(String, String)> = card_sounds
            .iter()
            .filter_map(|card| Some((card.was.clone()?, card.deck.uuid().to_string())))
            .collect();
        // Each live source with Audio Auto: on air now, where its strip
        // looks, by the layers the scene shows it by — as Audio Auto will
        // find it when it next looks.
        // (Of sources the mixer has, or will have at its next look — a
        // receiver of theirs has sound now: a strip whose source is not
        // sounding is not Audio Auto's to switch, wherever its picture is.)
        let ndi = &self.external_io.ndi_manager;
        let streams = &self.external_io.stream_manager;
        let sounding: Vec<String> = self
            .source_layers()
            .into_iter()
            .filter(|(_, layers)| {
                layers.iter().any(|&(_, receiver)| match receiver {
                    Receiver::Ndi(idx) => ndi.is_taking(idx) && ndi.audio_format(idx).is_some(),
                    Receiver::Stream(idx) => streams.audio_format(idx).is_some(),
                })
            })
            .map(|(source, _)| crate::audio_mix::live_strip_uuid(&source))
            .collect();
        let open = self.source_layers_now();
        let on_air: Vec<(String, Option<String>, bool)> = self
            .audio_mix
            .auto_follows()
            .into_iter()
            .filter(|(strip, _)| self.audio_mix.live_key(strip).is_some() || sounding.contains(strip))
            .filter_map(|(strip, follow)| {
                // (By the inputs the mixer counts at its look, those that
                // are open: one that could not be opened shows nothing.)
                let (_, layers) = open.iter().find(|(uuid, _)| *uuid == strip)?;
                let now = self.source_on_air(follow.as_deref(), layers) > 0.0;
                Some((strip, follow, now))
            })
            .collect();
        // A sounding card's strip with Audio Auto, by the picture of the
        // input its sound is under at the next look — the strip it runs
        // under now, which may go there with it, or the one that input
        // has: told under that input, where it is saved.
        let mut on_air = on_air;
        for card in &card_sounds {
            let to = card.deck.uuid().to_string();
            for under in [card.was.clone(), Some(to.clone())].into_iter().flatten() {
                let strips = &self.audio_mix.config().strips;
                if let Some(strip) = strips.iter().find(|strip| strip.uuid == under && strip.auto) {
                    let now = self.source_on_air(strip.follow.as_deref(), std::slice::from_ref(&to)) > 0.0;
                    on_air.push((to.clone(), strip.follow.clone(), now));
                }
            }
        }
        let view = crate::audio_mix::SaveView {
            on_air: &on_air,
            handed: &handed,
            holders: &holders,
            open: Some(&open),
        };
        self.audio_mix.config_for_saving_with(&scene, &cards, &view)
    }

    /// Every NDI source and stream input the show has, for the look over
    /// its layers' strips as it opens: (its strip's UUID, the layers
    /// showing it in the scene's order, whether an older Nida fed only the
    /// last of them, its name). Those whose input could not be opened — no
    /// NDI on this Mac, say — as well, by what they were saved as: the
    /// show is looked over once, wherever it is opened.
    ///
    /// A Nida that kept a strip for every layer fed only the last of a
    /// stream's layers — they shared one receiver, and the last to ask had
    /// its sound; each layer of an NDI source had a receiver of its own.
    pub(crate) fn saved_live_sources(&self) -> Vec<(String, Vec<String>, bool, String)> {
        use crate::scene::SourceConfig;
        let ndi = &self.external_io.ndi_manager;
        let streams = &self.external_io.stream_manager;
        // Each layer: its source, itself, whether only the last was fed.
        let mut layers: Vec<(String, &crate::deck::Deck, bool)> = Vec::new();
        for slot in self.mixer.channels().iter().flat_map(|ch| &ch.decks) {
            let deck = &slot.deck;
            let source = if let Some(idx) = deck.ndi_receiver_idx() {
                ndi.receiver_source(idx).map(|name| (format!("ndi:{name}"), false))
            } else if let Some(idx) = deck.srt_receiver_idx() {
                streams.receiver_url(idx).map(|url| (format!("stream:{url}"), true))
            } else {
                match deck.offline().map(|offline| &offline.saved) {
                    Some(SourceConfig::Ndi { name, .. }) => Some((format!("ndi:{name}"), false)),
                    Some(
                        SourceConfig::Srt { url, .. }
                        | SourceConfig::Rtmp { url, .. }
                        | SourceConfig::Hls { url, .. }
                        | SourceConfig::Dash { url, .. },
                    ) => Some((format!("stream:{url}"), true)),
                    _ => None,
                }
            };
            if let Some((source, last_fed)) = source {
                layers.push((source, deck, last_fed));
            }
        }
        by_source(layers.iter().map(|(source, ..)| source.as_str()))
            .into_iter()
            .map(|showing| {
                let (source, first, last_fed) = &layers[showing[0]];
                (
                    crate::audio_mix::live_strip_uuid(source),
                    showing.iter().map(|&i| layers[i].1.uuid().to_string()).collect(),
                    *last_fed,
                    super::inputs::without_icon(first.source_name()).to_string(),
                )
            })
            .collect()
    }

    /// The sound of every NDI source and stream input in the scene — one
    /// for one source, however many layers show it, under the source's own
    /// strip ([`crate::audio_mix::live_strip_uuid`]) — with a fresh feed
    /// for each the mixer has not picked up under its key yet.
    ///
    /// A source is listed once its receiver has sound, and from then on
    /// while any layer shows it — fed nothing ([`NO_FEED`]) while a
    /// receiver made anew (a show loaded) has none yet — so its strip, and
    /// what Audio Auto knows of it, does not go and come back. Its layers
    /// share one receiver; should two ever take it, the sound stays with
    /// the one the mixer has it from.
    fn source_sounds(&self) -> Vec<LiveSound> {
        use std::hash::{Hash, Hasher};
        let ndi = &self.external_io.ndi_manager;
        let streams = &self.external_io.stream_manager;
        self.source_layers()
            .into_iter()
            .filter_map(|(source, layers)| {
                let uuid = crate::audio_mix::live_strip_uuid(&source);
                // The receivers that have sound: which, in what format, and
                // the key it is picked up under.
                let mut feeds: Vec<(Receiver, u32, u16, u64)> = Vec::new();
                for &(_, receiver) in &layers {
                    if feeds.iter().any(|(has, ..)| *has == receiver) {
                        continue;
                    }
                    let format = match receiver {
                        // Not one stopped: it remembers a format, and sends
                        // nothing.
                        Receiver::Ndi(idx) if !ndi.is_taking(idx) => None,
                        Receiver::Ndi(idx) => ndi.audio_format(idx),
                        Receiver::Stream(idx) => streams.audio_format(idx),
                    };
                    if let Some((rate, channels, generation)) = format {
                        // Its key: the receiver in its upper half, the
                        // format in its lower — a receiver whose format
                        // changes is still known for the same one.
                        let hash = |of: &dyn Fn(&mut std::collections::hash_map::DefaultHasher)| {
                            let mut hasher = std::collections::hash_map::DefaultHasher::new();
                            of(&mut hasher);
                            hasher.finish()
                        };
                        let from = hash(&|h| receiver.hash(h)) << 32;
                        let as_what = hash(&|h| (rate, channels, generation).hash(h)) & 0xffff_ffff;
                        feeds.push((receiver, rate, channels, (from | as_what).max(NO_FEED + 1)));
                    }
                }
                let current = self.audio_mix.live_key(&uuid);
                if feeds.is_empty() && current.is_none() {
                    // No sound from it yet: not a source of sound.
                    return None;
                }
                // The receiver the mixer has it from, its format changed or
                // not — unless that one ails, or its sound has stopped, and
                // another brings it (an input of the source added to get it
                // back has a receiver of its own): then that one.
                let well = |(receiver, ..): &&(Receiver, u32, u16, u64)| match receiver {
                    Receiver::Ndi(idx) => ndi.brings_sound(*idx),
                    Receiver::Stream(_) => true,
                };
                let has = feeds
                    .iter()
                    .find(|(.., key)| current.is_some_and(|now| now >> 32 == key >> 32));
                let taken = has
                    .filter(well)
                    .or_else(|| feeds.iter().find(well))
                    .or(has)
                    .or(feeds.first());
                let (key, feed) = match taken {
                    Some(&(receiver, rate, channels, key)) => {
                        let feed = (current != Some(key)).then(|| {
                            let (tx, rx) = crossbeam_channel::bounded(64);
                            match receiver {
                                Receiver::Ndi(idx) => ndi.set_audio_sink(idx, tx),
                                Receiver::Stream(idx) => streams.set_audio_sink(idx, tx),
                            }
                            LiveFeed { rx, rate, channels }
                        });
                        (key, feed)
                    }
                    None => (NO_FEED, None),
                };
                let (first, _) = layers[0];
                Some(LiveSound {
                    uuid,
                    decks: layers.iter().map(|(deck, _)| deck.uuid().to_string()).collect(),
                    name: super::inputs::without_icon(first.source_name()).to_string(),
                    key,
                    feed,
                    was: None,
                })
            })
            .collect()
    }

    /// The sound of every camera whose sound comes with its pictures (a
    /// Blackmagic input), given to one of its layers, under that layer's
    /// own strip.
    fn camera_sounds(&self) -> Vec<LiveSound> {
        let cameras = &self.camera_manager;
        self.card_sounds()
            .into_iter()
            .map(|card| {
                let deck_uuid = card.deck.uuid().to_string();
                // (Handed over, it runs on; else anew where the mixer does
                // not have it under this key.)
                let anew = card.was.is_none() && self.audio_mix.live_key(&deck_uuid) != Some(card.key);
                let feed = anew.then(|| {
                    let (tx, rx) = crossbeam_channel::bounded(64);
                    cameras.set_sound_feed(card.id, tx);
                    LiveFeed {
                        rx,
                        rate: card.rate,
                        channels: card.channels,
                    }
                });
                LiveSound {
                    name: super::inputs::without_icon(card.deck.source_name()).to_string(),
                    decks: vec![deck_uuid.clone()],
                    uuid: deck_uuid,
                    key: card.key,
                    feed,
                    was: card.was,
                }
            })
            .collect()
    }

    /// Each sounding capture card as the mixer's next look will have it:
    /// the layer its sound is given to, the key it is picked up under, and
    /// the strip it runs under till then if that is another's. Nothing is
    /// changed by asking — the save asks too.
    fn card_sounds(&self) -> Vec<CardSound<'_>> {
        use std::hash::{Hash, Hasher};
        let cameras = &self.camera_manager;
        let layers: Vec<(crate::camera::CameraId, &crate::deck::Deck)> = self
            .mixer
            .channels()
            .iter()
            .flat_map(|ch| &ch.decks)
            .filter(|slot| slot.deck.source_type() == "camera")
            .filter_map(|slot| {
                let id = slot
                    .deck
                    .camera_id()
                    .filter(|id| *id != crate::camera::UNBOUND_CAMERA)?;
                Some((id, &slot.deck))
            })
            .collect();
        let mut sounds = Vec::new();
        let mut heard = std::collections::HashSet::new();
        for &(id, first) in &layers {
            if !heard.insert(id) {
                continue;
            }
            // Which of the card's inputs its sound is under: see
            // [`card_holder`].
            let of_it: Vec<&crate::deck::Deck> = layers
                .iter()
                .filter(|(other, _)| *other == id)
                .map(|(_, deck)| *deck)
                .collect();
            let inputs: Vec<CardInput> = of_it
                .iter()
                .map(|deck| CardInput {
                    had: self.audio_mix.card_strip_had(deck.uuid()),
                    sounds: self.audio_mix.live_key(deck.uuid()).is_some(),
                    has_strip: self.audio_mix.has_the_shows_strip(deck.uuid()),
                })
                .collect();
            let deck = of_it.get(card_holder(&inputs)).copied().unwrap_or(first);
            let Some((rate, channels, generation)) = cameras.sound_format(id) else {
                continue;
            };
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            ("camera", id, rate, channels, generation).hash(&mut hasher);
            let key = hasher.finish();
            // The card's sound, running under another of its layers till
            // now — the show has its strip under this one, or that layer
            // was removed: handed over as it runs, the same feed, not
            // stopped there and started anew here.
            let was = self.audio_mix.card_strip_with(key).filter(|other| other != deck.uuid());
            sounds.push(CardSound {
                id,
                deck,
                rate,
                channels,
                key,
                was,
            });
        }
        sounds
    }

    // ── Commands ────────────────────────────────────────────────────

    pub fn cmd_set_audio_compressor(
        &mut self,
        uuid: &str,
        bus: bool,
        config: crate::audio_mix::CompressorConfig,
    ) -> CommandResult {
        if let Err(message) = config.validate() {
            return CommandResult::Err {
                code: ErrorCode::InvalidInput,
                message: message.into(),
            };
        }
        if bus {
            self.cmd_edit_audio_bus(uuid, |target| target.compressor = config)
        } else {
            self.cmd_edit_audio_source(uuid, |target| target.compressor = config)
        }
    }

    /// Set a source's low cut or leveler, or a bus's limiter: refused, the
    /// sound untouched, when a value is out of range.
    pub fn cmd_set_audio_processing(
        &mut self,
        uuid: &str,
        change: AudioProcessing,
    ) -> CommandResult {
        let valid = match &change {
            AudioProcessing::LowCut(config) => config.validate(),
            AudioProcessing::Gate(config) => config.validate(),
            AudioProcessing::Eq(config) => config.validate(),
            AudioProcessing::DeEsser(config) => config.validate(),
            AudioProcessing::Leveler(config) => config.validate(),
            AudioProcessing::Limiter(config) => config.validate(),
        };
        if let Err(message) = valid {
            return CommandResult::Err {
                code: ErrorCode::InvalidInput,
                message: message.into(),
            };
        }
        match change {
            AudioProcessing::LowCut(config) => {
                self.cmd_edit_audio_source(uuid, |target| target.low_cut = config)
            }
            AudioProcessing::Gate(config) => {
                self.cmd_edit_audio_source(uuid, |target| target.gate = config)
            }
            AudioProcessing::Eq(config) => {
                self.cmd_edit_audio_source(uuid, |target| target.eq = config)
            }
            AudioProcessing::DeEsser(config) => {
                self.cmd_edit_audio_source(uuid, |target| target.de_esser = config)
            }
            AudioProcessing::Leveler(config) => {
                self.cmd_edit_audio_source(uuid, |target| target.leveler = config)
            }
            AudioProcessing::Limiter(config) => {
                self.cmd_edit_audio_bus(uuid, |target| target.limiter = config)
            }
        }
    }

    pub fn cmd_add_audio_bus(&mut self, name: &str) -> CommandResult {
        CommandResult::OkWithId {
            uuid: self.audio_mix.add_bus(name),
        }
    }

    pub fn cmd_remove_audio_bus(&mut self, uuid: &str) -> CommandResult {
        done(self.audio_mix.remove_bus(uuid))
    }

    pub fn cmd_edit_audio_bus(
        &mut self,
        uuid: &str,
        edit: impl FnOnce(&mut crate::audio_mix::AudioBusConfig),
    ) -> CommandResult {
        done(self.audio_mix.edit_bus(uuid, edit))
    }

    /// A bus's echo removal: its microphones cleaned of what `room` plays
    /// (another bus there is), or not.
    pub fn cmd_set_audio_echo_room(&mut self, uuid: &str, room: Option<String>) -> CommandResult {
        if let Some(room) = &room {
            if room == uuid {
                return CommandResult::Err {
                    code: ErrorCode::InvalidInput,
                    message: "a bus cannot take its own sound out of its microphones: choose the bus the room's speakers play".into(),
                };
            }
            if !self.audio_mix.has_bus(room) {
                return CommandResult::Err {
                    code: ErrorCode::NotFound,
                    message: format!("no such bus: {room}"),
                };
            }
        }
        done(self.audio_mix.edit_bus(uuid, |b| b.echo_room = room))
    }

    /// A bus's Audio Unit insert set (`component` codes) or taken out;
    /// named as this Mac lists it, else by its codes.
    pub fn cmd_set_audio_insert(&mut self, uuid: &str, component: Option<String>) -> CommandResult {
        if let Some(c) = &component {
            if crate::audio_mix::component_codes(c).is_none() {
                return CommandResult::Err {
                    code: ErrorCode::InvalidInput,
                    message: format!("not an effect's codes: '{c}' (as \"aufx:lpas:appl\")"),
                };
            }
        }
        done(self.audio_mix.set_insert(uuid, component))
    }

    /// Open a bus insert's window on this Mac's screen.
    pub fn cmd_open_audio_insert(&mut self, uuid: &str) -> CommandResult {
        match self.audio_mix.open_insert_window(uuid) {
            Ok(()) => CommandResult::Ok,
            Err(message) => CommandResult::Err {
                code: if message.starts_with("no audio bus") {
                    ErrorCode::NotFound
                } else {
                    ErrorCode::Unavailable
                },
                message,
            },
        }
    }

    pub fn cmd_add_audio_input(
        &mut self,
        name: &str,
        device: &str,
        left: u16,
        right: u16,
    ) -> CommandResult {
        CommandResult::OkWithId {
            uuid: self.audio_mix.add_input(name, device, left, right),
        }
    }

    /// Add an app's sound as a source (see [`EngineCommand::AddAppSound`]).
    ///
    /// [`EngineCommand::AddAppSound`]: crate::engine::EngineCommand::AddAppSound
    pub fn cmd_add_app_sound(
        &mut self,
        app: &str,
        name: &str,
        deck: Option<&str>,
    ) -> CommandResult {
        if app.trim().is_empty() {
            return CommandResult::Err {
                code: crate::engine::ErrorCode::InvalidInput,
                message: "no app named".into(),
            };
        }
        if let Some(deck) = deck {
            if let Err(e) = self.resolve_deck(deck) {
                return CommandResult::Err {
                    code: crate::engine::ErrorCode::NotFound,
                    message: e.to_string(),
                };
            }
        }
        // PowerPoint's sound is one: for a PowerPoint input, the strip of it
        // there is already is it.
        if app == crate::presentation::powerpoint::POWERPOINT_ID {
            let powerpoint = self.powerpoint_decks();
            if deck.is_some_and(|d| powerpoint.iter().any(|p| p == d)) {
                if let Some(uuid) = self.powerpoint_sound_strip(&powerpoint) {
                    return CommandResult::OkWithId { uuid };
                }
            }
        }
        // So is web talks', for a Slides input.
        if app == crate::audio::app_sound::WEB_TALKS {
            let slides = self.slides_decks();
            if deck.is_some_and(|d| slides.iter().any(|s| s == d)) {
                if let Some(uuid) = self.web_sound_strip(&slides) {
                    return CommandResult::OkWithId { uuid };
                }
            }
        }
        let name = if name.trim().is_empty() { app } else { name };
        CommandResult::OkWithId {
            uuid: self.audio_mix.add_app_input_of(name, app, deck),
        }
    }

    pub fn cmd_remove_audio_input(&mut self, uuid: &str) -> CommandResult {
        done(self.audio_mix.remove_input(uuid))
    }

    pub fn cmd_edit_audio_source(
        &mut self,
        uuid: &str,
        edit: impl FnOnce(&mut crate::audio_mix::AudioStripConfig),
    ) -> CommandResult {
        done(self.audio_mix.edit_source(uuid, edit))
    }

    pub fn cmd_set_audio_solo(&mut self, uuid: &str, solo: bool) -> CommandResult {
        done(self.audio_mix.set_solo(uuid, solo))
    }

    pub fn cmd_reset_audio_meter(&mut self, uuid: &str, bus: bool) -> CommandResult {
        done(self.audio_mix.reset_meter(uuid, bus))
    }

    pub fn cmd_edit_audio_monitor(
        &mut self,
        edit: impl FnOnce(&mut crate::audio_mix::AudioMonitorConfig),
    ) -> CommandResult {
        done(self.audio_mix.edit_monitor(edit))
    }

    /// Send a source to a bus, or stop sending it.
    pub fn cmd_set_audio_send(&mut self, uuid: &str, bus: &str, on: bool) -> CommandResult {
        if on && !self.audio_mix.has_bus(bus) {
            return AudioMixError::NoSuchBus(bus.into()).into();
        }
        let bus = bus.to_string();
        self.cmd_edit_audio_source(uuid, move |strip| {
            // Sent before, from now on, on or off — one on by default or from
            // an older show was not marked: turned off and on again on a live
            // bus, it stays among the bus's mics (see `live_direct`).
            if (on || strip.sends.contains(&bus)) && !strip.sent_before.contains(&bus) {
                strip.sent_before.push(bus.clone());
            }
            strip.sends.retain(|s| s != &bus);
            if on {
                strip.sends.push(bus);
            }
        })
    }

    /// A source's send to `bus`: on or off, level and point, each as it was
    /// when not given. Checked whole before anything changes.
    pub fn cmd_set_audio_send_settings(
        &mut self,
        uuid: &str,
        bus: &str,
        on: Option<bool>,
        gain_db: Option<f32>,
        mode: Option<crate::audio_mix::SendMode>,
    ) -> CommandResult {
        if !self.audio_mix.has_bus(bus) {
            return AudioMixError::NoSuchBus(bus.into()).into();
        }
        if let Some(db) = gain_db {
            let check = crate::audio_mix::SendConfig { gain_db: db, ..Default::default() };
            if let Err(message) = check.validate() {
                return CommandResult::Err {
                    code: ErrorCode::InvalidInput,
                    message: message.to_string(),
                };
            }
        }
        let bus = bus.to_string();
        self.cmd_edit_audio_source(uuid, move |strip| {
            if gain_db.is_some() || mode.is_some() {
                let send = strip.send_settings.entry(bus.clone()).or_default();
                if let Some(db) = gain_db {
                    send.gain_db = db;
                }
                if let Some(mode) = mode {
                    send.mode = mode;
                }
            }
            if let Some(on) = on {
                if (on || strip.sends.contains(&bus)) && !strip.sent_before.contains(&bus) {
                    strip.sent_before.push(bus.clone());
                }
                strip.sends.retain(|s| s != &bus);
                if on {
                    strip.sends.push(bus);
                }
            }
        })
    }

    /// Where a source's Audio Auto looks: a video bus, Main
    /// ([`crate::audio_mix::FOLLOW_MAIN`]), or `None` for Main and every bus.
    pub fn cmd_set_audio_follow(&mut self, uuid: &str, follow: Option<String>) -> CommandResult {
        if let Some(bus) = &follow {
            if bus != crate::audio_mix::FOLLOW_MAIN && self.production_buses.get(bus).is_none() {
                return CommandResult::Err {
                    code: ErrorCode::NotFound,
                    message: format!("no video bus with uuid '{bus}'"),
                };
            }
        }
        self.cmd_edit_audio_source(uuid, move |strip| strip.follow = follow)
    }
}

/// One input of a capture card, as [`card_holder`] sees it.
#[derive(Clone, Copy, Debug)]
struct CardInput {
    /// When its strip last had the card's sound — `None`: never, or the
    /// show has no strip of its own for it (`AudioEngine::card_strip_had`).
    had: Option<u64>,
    /// The card's sound is under it now.
    sounds: bool,
    /// The show has a strip for it — its own word, not one a running
    /// layer merely carried over the show's settings loaded again.
    has_strip: bool,
}

/// Which of a capture card's inputs (in the scene's order) its sound is
/// under — its strip with it. One at a time, and it stays where it is
/// unless the show says otherwise:
/// 1. the input whose strip had the card's sound LAST — as the mixer
///    notes it while the show runs, and as the show's settings mark it
///    when they are loaded (their word is the newest then: a show opened
///    gives the card's sound to the input that had it when it was saved,
///    whenever the sound comes, wherever that input is in the order);
///    of two that had it last alike — a show's settings marking both,
///    another card's strip among them — the one it sounds under, else
///    the first;
/// 2. no strip ever had it (a show saved before that was noted): the
///    input it sounds under, if the show has a strip for it; else the
///    first input the show has a strip for;
/// 3. no strip at all: the input it sounds under, else the first.
fn card_holder(inputs: &[CardInput]) -> usize {
    let last = inputs.iter().filter_map(|input| input.had).max();
    let had_it_last = |input: &CardInput| last.is_some() && input.had == last;
    let first = |which: &dyn Fn(&CardInput) -> bool| inputs.iter().position(which);
    first(&|input| input.sounds && had_it_last(input))
        .or_else(|| first(&had_it_last))
        .or_else(|| first(&|input| input.sounds && input.has_strip))
        .or_else(|| first(&|input| input.has_strip))
        .or_else(|| first(&|input| input.sounds))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use crate::app::VardaApp;

    fn headless_app() -> Option<VardaApp> {
        let gpu = crate::renderer::context::GpuContext::new_headless().ok()?;
        VardaApp::new(gpu, &crate::testing::headless_config()).ok()
    }

    /// A camera that opens at once and sends sound with its pictures, as a
    /// Blackmagic input does, till told to stop.
    fn sounding(
        _: &crate::camera::CameraDeviceInfo,
        _: Option<crate::camera::CameraMode>,
        sink: &std::sync::Arc<crate::camera::Sink>,
        stop: &std::sync::atomic::AtomicBool,
        opened: &std::sync::mpsc::Sender<anyhow::Result<crate::camera::CameraMode>>,
    ) {
        let _ = opened.send(Ok(crate::camera::CameraMode {
            width: 64,
            height: 36,
            fps: 30,
        }));
        while !stop.load(std::sync::atomic::Ordering::Relaxed) {
            sink.put_sound(&[0; 4], 2);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// A bus removes the echo of another bus there is, never its own.
    #[test]
    fn a_buses_echo_room_is_another_bus() {
        use crate::engine::{CommandResult, EngineCommand, ErrorCode};
        let Some(mut app) = headless_app() else {
            return;
        };
        let mut add = |name: &str| match app.execute_command(EngineCommand::AddAudioBus { name: name.into() }) {
            CommandResult::OkWithId { uuid } => uuid,
            other => panic!("expected a bus, got {other:?}"),
        };
        let room = add("Room");
        let call = add("CALL");
        let set = |app: &mut VardaApp, room: Option<&str>| {
            app.execute_command(EngineCommand::SetAudioBusEchoRoom {
                uuid: call.clone(),
                room: room.map(str::to_string),
            })
        };
        let echo_room = |app: &VardaApp| {
            app.audio_mix
                .config()
                .buses
                .iter()
                .find(|b| b.uuid == call)
                .and_then(|b| b.echo_room.clone())
        };
        assert!(matches!(set(&mut app, Some(&call)), CommandResult::Err { code: ErrorCode::InvalidInput, .. }));
        assert!(matches!(set(&mut app, Some("nope")), CommandResult::Err { code: ErrorCode::NotFound, .. }));
        assert_eq!(echo_room(&app), None);
        assert!(matches!(set(&mut app, Some(&room)), CommandResult::Ok));
        assert_eq!(echo_room(&app), Some(room.clone()));
        assert!(matches!(set(&mut app, None), CommandResult::Ok));
        assert_eq!(echo_room(&app), None);
    }

    /// A camera whose sound comes with its pictures has it in the mixer as
    /// a live source's, given to the first of its layers only.
    #[test]
    fn a_cameras_own_sound_goes_to_its_first_layer_only() {
        use crate::engine::{CommandResult, EngineCommand};
        let Some(mut app) = headless_app() else {
            return;
        };
        app.camera_manager = crate::camera::CameraManager::with_devices(
            &[("decklink:1", "UltraStudio Recorder 3G (Blackmagic)")],
            sounding,
        );
        let id = app.camera_manager.devices()[0].id;
        assert_eq!(app.camera_manager.with_own_sound(), vec![id]);
        let channel = app.mixer.channels()[0].uuid().to_string();
        let add = |app: &mut VardaApp| match app.execute_command(EngineCommand::AddCameraDeck {
            channel_uuid: channel.clone(),
            camera_id: id,
            mode: None,
            audio: None,
        }) {
            CommandResult::OkWithId { uuid } => uuid,
            other => panic!("expected a layer, got {other:?}"),
        };
        let first = add(&mut app);
        let start = std::time::Instant::now();
        while app.camera_manager.sound_format(id).is_none() {
            assert!(
                start.elapsed() < std::time::Duration::from_secs(5),
                "never opened"
            );
            app.reconcile_cameras();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let second = add(&mut app);
        let sounds = app.live_sounds();
        let theirs: Vec<_> = sounds
            .iter()
            .filter(|s| s.uuid == first || s.uuid == second)
            .collect();
        assert_eq!(theirs.len(), 1, "once");
        assert_eq!(theirs[0].uuid, first);
        let feed = theirs[0].feed.as_ref().expect("a feed for the mixer");
        assert_eq!((feed.rate, feed.channels), (48_000, 2));
        assert!(
            feed.rx
                .recv_timeout(std::time::Duration::from_secs(2))
                .is_ok(),
            "its sound comes"
        );
    }

    /// A camera's own sound stays with the layer whose strip the mixer has —
    /// its settings with it — when another layer on it comes first.
    #[test]
    fn a_cameras_own_sound_stays_with_the_layer_that_has_its_strip() {
        use crate::engine::{CommandResult, EngineCommand};
        let Some(mut app) = headless_app() else {
            return;
        };
        app.camera_manager = crate::camera::CameraManager::with_devices(
            &[("decklink:1", "UltraStudio Recorder 3G (Blackmagic)")],
            sounding,
        );
        let id = app.camera_manager.devices()[0].id;
        if app.mixer.channels().len() < 2 {
            return;
        }
        let add = |app: &mut VardaApp, ch: usize| {
            let channel_uuid = app.mixer.channels()[ch].uuid().to_string();
            match app.execute_command(EngineCommand::AddCameraDeck {
                channel_uuid,
                camera_id: id,
                mode: None,
                audio: None,
            }) {
                CommandResult::OkWithId { uuid } => uuid,
                other => panic!("expected a layer, got {other:?}"),
            }
        };
        let later = add(&mut app, 1);
        let start = std::time::Instant::now();
        while app.audio_mix.live_key(&later).is_none() {
            assert!(
                start.elapsed() < std::time::Duration::from_secs(5),
                "never in the mixer"
            );
            app.reconcile_cameras();
            app.update_audio_mix();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let earlier = add(&mut app, 0);
        let sounds = app.live_sounds();
        let theirs: Vec<&str> = sounds
            .iter()
            .map(|s| s.uuid.as_str())
            .filter(|uuid| *uuid == later || *uuid == earlier)
            .collect();
        assert_eq!(theirs, vec![later.as_str()], "kept where its strip is");

        // A copy of the show opened over it — the same layers, the same
        // strips: the card's sound stays with the layer that has it.
        let settings = app.audio_mix.config().clone();
        app.audio_mix.load(settings);
        let sounds = app.live_sounds();
        let theirs: Vec<&str> = sounds
            .iter()
            .map(|s| s.uuid.as_str())
            .filter(|uuid| *uuid == later || *uuid == earlier)
            .collect();
        assert_eq!(theirs, vec![later.as_str()], "where it was");
    }

    /// A show opened with a capture card on two layers and its strip saved
    /// for the second: that layer takes the card's sound — not the first in
    /// order, with a new strip, off.
    #[test]
    fn a_cameras_own_sound_goes_to_the_layer_its_strip_is_saved_for() {
        use crate::engine::{CommandResult, EngineCommand};
        let Some(mut app) = headless_app() else {
            return;
        };
        app.camera_manager = crate::camera::CameraManager::with_devices(
            &[("decklink:1", "UltraStudio Recorder 3G (Blackmagic)")],
            sounding,
        );
        let id = app.camera_manager.devices()[0].id;
        if app.mixer.channels().len() < 2 {
            return;
        }
        let add = |app: &mut VardaApp, ch: usize| {
            let channel_uuid = app.mixer.channels()[ch].uuid().to_string();
            match app.execute_command(EngineCommand::AddCameraDeck {
                channel_uuid,
                camera_id: id,
                mode: None,
                audio: None,
            }) {
                CommandResult::OkWithId { uuid } => uuid,
                other => panic!("expected a layer, got {other:?}"),
            }
        };
        let first = add(&mut app, 0);
        let second = add(&mut app, 1);
        let mut show = app.audio_mix.config().clone();
        let saved: Vec<crate::audio_mix::AudioStripConfig> =
            serde_json::from_value(serde_json::json!([{ "uuid": second, "gain_db": -3.0 }]))
                .expect("a strip as a show holds it");
        show.strips.extend(saved);
        app.audio_mix.load(show);
        let start = std::time::Instant::now();
        while app.camera_manager.sound_format(id).is_none() {
            assert!(start.elapsed() < std::time::Duration::from_secs(5), "never opened");
            app.reconcile_cameras();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let sounds = app.live_sounds();
        let theirs: Vec<&str> = sounds
            .iter()
            .map(|s| s.uuid.as_str())
            .filter(|uuid| *uuid == first || *uuid == second)
            .collect();
        assert_eq!(theirs, vec![second.as_str()], "the layer its strip is saved for");
    }

    /// A source in two inputs has a receiver for each, and one strip. Its
    /// sound is taken from the receiver the mixer has it from while that
    /// one brings it. Its sound stopped there — a connection stuck — and
    /// with no other to take it from, it stays; the source added again to
    /// get it back, the sound is taken from that input's receiver once it
    /// brings it, and stays there when the first has sound again.
    #[test]
    fn a_sources_sound_is_taken_from_a_receiver_that_brings_it() {
        let Some(mut app) = headless_app() else {
            return;
        };
        if app.mixer.channels().len() < 2 {
            return;
        }
        let (_, first) = ndi_layer(&mut app, 0, SPEAKER);
        hear(&app, first);
        app.update_audio_mix();
        let strip = live_strips(&app).remove(0).uuid;
        let from_the_first = app.audio_mix.live_key(&strip).expect("picked up");
        let long_ago = Some(std::time::Duration::from_secs(10));
        app.external_io.ndi_manager.sound_for_test(first, long_ago);
        app.update_audio_mix();
        assert_eq!(app.audio_mix.live_key(&strip), Some(from_the_first), "no other to take it from");
        let (_, second) = ndi_layer(&mut app, 1, SPEAKER);
        assert_ne!(second, first, "the input added: a receiver of its own");
        app.update_audio_mix();
        assert_eq!(app.audio_mix.live_key(&strip), Some(from_the_first), "the new one has no sound yet");
        hear(&app, second);
        app.update_audio_mix();
        let from_the_second = app.audio_mix.live_key(&strip).expect("picked up");
        assert_ne!(from_the_second >> 32, from_the_first >> 32, "from the one that brings it");
        assert_eq!(live_strips(&app).len(), 1, "still one strip");
        app.external_io.ndi_manager.sound_for_test(first, None);
        app.update_audio_mix();
        assert_eq!(app.audio_mix.live_key(&strip), Some(from_the_second), "and it stays there");
        // Its sound in another format: picked up afresh — from the same
        // receiver, not from the first, which brings sound again and comes
        // first.
        app.external_io.ndi_manager.hear_for_test(second, 44_100, 1);
        app.update_audio_mix();
        let in_the_new_format = app.audio_mix.live_key(&strip).expect("picked up");
        assert_ne!(in_the_new_format, from_the_second, "afresh");
        assert_eq!(in_the_new_format >> 32, from_the_second >> 32, "from the same receiver");
        assert_ne!(in_the_new_format >> 32, from_the_first >> 32);
    }

    /// The layers showing one source are one group, each source once, in
    /// the order first seen.
    #[test]
    fn the_layers_showing_a_source_are_one_group() {
        use super::by_source;
        let scene = [
            "ndi:speaker",
            "ndi:screen",
            "ndi:speaker",
            "stream:srt://host:9000",
            "ndi:screen",
            "ndi:speaker",
        ];
        assert_eq!(
            by_source(scene.into_iter()),
            vec![vec![0, 2, 5], vec![1, 4], vec![3]]
        );
        assert!(by_source(std::iter::empty()).is_empty());
        // The same name over NDI and as a stream's address are two sources.
        assert_eq!(by_source(["ndi:a", "stream:a"].into_iter()), vec![vec![0], vec![1]]);
    }

    const SPEAKER: &str = "STUDIO (Speaker)";

    /// An NDI layer of `source` on channel `ch`, taking nothing from the
    /// network: its deck and its receiver — its own, as every input's
    /// is — silent till a test has it heard.
    fn ndi_layer(app: &mut VardaApp, ch: usize, source: &str) -> (String, usize) {
        let receiver = app.external_io.ndi_manager.receiver_for_test(source);
        let deck =
            crate::deck::Deck::new_from_ndi(app.gpu_context(), receiver, source, 1920, 1080, 64, 36)
                .expect("a layer");
        let uuid = deck.uuid().to_string();
        app.mixer.channel_mut(ch).expect("the channel").add_deck(deck);
        (uuid, receiver)
    }

    fn hear(app: &VardaApp, receiver: usize) {
        app.external_io.ndi_manager.hear_for_test(receiver, 48_000, 2);
    }

    fn live_strips(app: &VardaApp) -> Vec<crate::audio_mix::AudioSourceSnapshot> {
        app.audio_mix
            .snapshot()
            .sources
            .into_iter()
            .filter(|s| matches!(s.kind, crate::audio_mix::AudioSourceKind::Live { .. }))
            .collect()
    }

    /// The one live strip's layers: the first, and the others.
    fn layers_of(app: &VardaApp) -> (String, Vec<String>) {
        let strips = live_strips(app);
        assert_eq!(strips.len(), 1, "one strip for the one source");
        match &strips[0].kind {
            crate::audio_mix::AudioSourceKind::Live { deck_uuid, also } => {
                (deck_uuid.clone(), also.clone())
            }
            other => panic!("a live strip, not {other:?}"),
        }
    }

    /// An NDI source two inputs show — an input and its duplicate — is one
    /// strip, the source's own, as vMix has one sound for an input: taken
    /// by one receiver, the second input adds none, and Audio Auto switches
    /// the one strip on while either is on Main.
    #[test]
    fn an_ndi_source_two_inputs_show_is_one_strip_heard_while_either_is_on_air() {
        use crate::engine::{CommandResult, EngineCommand};
        use crate::mixer::{MainSource, MixMode};
        let Some(mut app) = headless_app() else {
            return;
        };
        if app.mixer.channels().len() < 2 {
            return;
        }
        let channel = |app: &VardaApp, i: usize| app.mixer.channels()[i].uuid().to_string();
        let (one, receiver) = ndi_layer(&mut app, 0, SPEAKER);
        app.update_audio_mix();
        assert!(live_strips(&app).is_empty(), "no sound from it yet: no strip");
        hear(&app, receiver);
        app.update_audio_mix();
        let (two, its_own) = ndi_layer(&mut app, 1, SPEAKER);
        assert_ne!(its_own, receiver, "a receiver of its own, as every input has");
        hear(&app, its_own);
        app.update_audio_mix();
        assert_eq!(layers_of(&app), (one.clone(), vec![two.clone()]));
        let strip = live_strips(&app).remove(0);
        assert_eq!(strip.uuid, crate::audio_mix::live_strip_uuid("ndi:STUDIO (Speaker)"));
        assert!(!app.audio_mix.has_strip(&one) && !app.audio_mix.has_strip(&two));
        assert!(app.live_sounds().iter().all(|s| s.feed.is_none()), "its sound picked up once");

        let go = |app: &mut VardaApp, command: EngineCommand| {
            assert!(matches!(app.execute_command(command), CommandResult::Ok));
            app.update_audio_mix();
        };
        let take = |source: MainSource| EngineCommand::TakeToMain { source, fade: false };
        let on = |app: &VardaApp| !live_strips(app)[0].muted;
        go(&mut app, EngineCommand::SetMixMode { mode: MixMode::Program });
        go(&mut app, take(MainSource::Black));
        assert!(!on(&app), "off with neither on air");
        let second = channel(&app, 1);
        go(&mut app, take(MainSource::Channel(second)));
        assert!(on(&app), "on with the second input on Main");
        go(&mut app, take(MainSource::Black));
        assert!(!on(&app), "off as it leaves");
        let first = channel(&app, 0);
        go(&mut app, take(MainSource::Channel(first)));
        assert!(on(&app), "on with the first");
    }

    /// A source two inputs show is whole through a fade from one of them to
    /// the other — its sound does not dip while the picture is the same
    /// source throughout — and, several layers of one input showing it,
    /// fades with that input as one.
    #[test]
    fn a_source_is_whole_through_a_fade_between_its_inputs() {
        use crate::engine::{CommandResult, EngineCommand};
        use crate::mixer::{MainSource, MixMode};
        let Some(mut app) = headless_app() else {
            return;
        };
        if app.mixer.channels().len() < 2 {
            return;
        }
        let channel = |app: &VardaApp, i: usize| app.mixer.channels()[i].uuid().to_string();
        // Two layers of the first input, one of the second.
        let (a, _) = ndi_layer(&mut app, 0, SPEAKER);
        let (b, _) = ndi_layer(&mut app, 0, SPEAKER);
        let (c, _) = ndi_layer(&mut app, 1, SPEAKER);
        let all = [a.clone(), b, c];
        let ok = |app: &mut VardaApp, command: EngineCommand| {
            assert!(matches!(app.execute_command(command), CommandResult::Ok));
        };
        let fade_to = |app: &mut VardaApp, source: MainSource, progress: f32| {
            ok(app, EngineCommand::TakeToMain { source, fade: true });
            app.mixer
                .main_mut()
                .fade
                .as_mut()
                .expect("a fade under way")
                .progress = progress;
        };
        let (first, second) = (channel(&app, 0), channel(&app, 1));
        ok(&mut app, EngineCommand::SetMixMode { mode: MixMode::Program });
        ok(&mut app, EngineCommand::SetMainFadeTime { secs: 2.0 });
        ok(&mut app, EngineCommand::TakeToMain {
            source: MainSource::Channel(first.clone()),
            fade: false,
        });
        assert!((app.source_on_air(None, &all) - 1.0).abs() < 1e-6, "on Main");
        for progress in [0.25, 0.5, 0.75] {
            fade_to(&mut app, MainSource::Channel(second.clone()), progress);
            let level = app.source_on_air(None, &all);
            assert!((level - 1.0).abs() < 1e-6, "whole {progress} into the fade: {level}");
            // One input's layers alone: going as it goes.
            let outgoing = app.source_on_air(None, &all[..2]);
            assert!((outgoing - (1.0 - progress)).abs() < 1e-6, "the first input: {outgoing}");
            ok(&mut app, EngineCommand::TakeToMain {
                source: MainSource::Channel(first.clone()),
                fade: false,
            });
        }
        // Faded out to black: its two layers go as one, not twice as slowly.
        fade_to(&mut app, MainSource::Black, 0.75);
        let level = app.source_on_air(None, &all);
        assert!((level - 0.25).abs() < 1e-6, "a quarter of it left: {level}");
        assert!((app.source_on_air(Some(crate::audio_mix::FOLLOW_MAIN), &all) - 0.25).abs() < 1e-6);
        assert!(app.source_on_air(Some("no such bus"), &all).abs() < 1e-6);
        assert!(app.source_on_air(None, &[]).abs() < 1e-6, "no layer, nothing on air");
        let _ = a;
    }

    /// In the layered mix, the two channels are the crossfader's two sides:
    /// a source on both is whole all the way across, and one on a single
    /// channel goes with that channel, as before.
    #[test]
    fn a_source_on_both_sides_of_the_crossfader_is_whole_across_it() {
        use crate::engine::{CommandResult, EngineCommand};
        use crate::mixer::MixMode;
        let Some(mut app) = headless_app() else {
            return;
        };
        if app.mixer.channels().len() != 2 {
            return;
        }
        let (a, _) = ndi_layer(&mut app, 0, SPEAKER);
        let (b, _) = ndi_layer(&mut app, 1, SPEAKER);
        let (other, _) = ndi_layer(&mut app, 1, "STUDIO (Screen)");
        assert!(matches!(
            app.execute_command(EngineCommand::SetMixMode { mode: MixMode::Layered }),
            CommandResult::Ok
        ));
        for across in [0.0, 0.25, 0.5, 1.0] {
            assert!(matches!(
                app.execute_command(EngineCommand::SetCrossfader(across)),
                CommandResult::Ok
            ));
            let both = app.source_on_air(None, &[a.clone(), b.clone()]);
            assert!((both - 1.0).abs() < 1e-6, "whole at {across}: {both}");
            let one = app.source_on_air(None, std::slice::from_ref(&other));
            assert!((one - across).abs() < 1e-6, "the second channel's alone at {across}: {one}");
        }

        // One and the same layer on both sides — the second channel showing
        // the first as a layer: it counts once, at the most of the two, as
        // a layer's own strip always did. Not the two together.
        let first = app.mixer.channels()[0].uuid().to_string();
        let tap = crate::deck::Deck::new_from_tap(
            app.gpu_context(),
            crate::deck::TapSource::Channel(first),
            "the first input",
            64,
            36,
        )
        .expect("a layer showing the first input");
        app.mixer.channel_mut(1).expect("the channel").add_deck(tap);
        for across in [0.25_f32, 0.5, 0.75] {
            assert!(matches!(
                app.execute_command(EngineCommand::SetCrossfader(across)),
                CommandResult::Ok
            ));
            let alone = app.source_on_air(None, std::slice::from_ref(&a));
            let most = across.max(1.0 - across);
            assert!((alone - most).abs() < 1e-6, "one layer on both sides at {across}: {alone}");
            // The source's two layers, with that one beside them: whole
            // still, whichever of the second channel's layers shows more.
            let both = app.source_on_air(None, &[a.clone(), b.clone()]);
            assert!((both - 1.0).abs() < 1e-6, "whole at {across}, a channel showing the other: {both}");
        }

        // The source's second layer hidden: it shows nothing and adds
        // nothing — the source is as its one layer on both sides makes it,
        // and taking the hidden layer away changes no level.
        assert!(matches!(
            app.execute_command(EngineCommand::SetDeckMute {
                deck_uuid: b.clone(),
                mute: true
            }),
            CommandResult::Ok
        ));
        for across in [0.25_f32, 0.5, 0.75] {
            assert!(matches!(
                app.execute_command(EngineCommand::SetCrossfader(across)),
                CommandResult::Ok
            ));
            let most = across.max(1.0 - across);
            let both = app.source_on_air(None, &[a.clone(), b.clone()]);
            assert!((both - most).abs() < 1e-6, "its second layer hidden, at {across}: {both}");
        }
    }

    /// A strip command that comes in the same batch as an input the mixer
    /// has yet to see — one brought back for the one it knew: refused, to
    /// be sent again, and the strip is as it is remembered for that input
    /// when the mixer looks; sent then, it is taken. And a command for the
    /// input the mixer knows, that input then exchanged for a new one in
    /// the same batch: the new input is new — Off.
    #[test]
    fn a_strip_command_is_refused_till_the_mixer_has_seen_the_input_just_back() {
        use crate::engine::{CommandResult, EngineCommand, ErrorCode};
        for off in [true, false] {
            let Some(mut app) = headless_app() else {
                return;
            };
            if app.mixer.channels().len() < 2 {
                return;
            }
            let ok = |app: &mut VardaApp, command: EngineCommand| {
                assert!(matches!(app.execute_command(command), CommandResult::Ok));
            };
            let (first, receiver) = ndi_layer(&mut app, 0, SPEAKER);
            hear(&app, receiver);
            app.update_audio_mix();
            let strip = live_strips(&app).remove(0).uuid;
            ok(&mut app, EngineCommand::SetAudioAuto { uuid: strip.clone(), auto: false });
            // With the first input the strip is the opposite of what the
            // command will ask for.
            ok(&mut app, EngineCommand::SetAudioSourceMute { uuid: strip.clone(), muted: !off });
            let (second, _) = ndi_layer(&mut app, 1, SPEAKER);
            app.update_audio_mix();
            ok(&mut app, EngineCommand::RemoveDeck { deck_uuid: first.clone() });
            app.update_audio_mix();
            ok(&mut app, EngineCommand::SetAudioSourceMute { uuid: strip.clone(), muted: off });
            app.update_audio_mix();

            // One batch: the second input removed, the first back, and then
            // the command.
            ok(&mut app, EngineCommand::RemoveDeck { deck_uuid: second });
            let mut back =
                crate::deck::Deck::new_from_ndi(app.gpu_context(), receiver, SPEAKER, 1920, 1080, 64, 36)
                    .expect("a layer");
            back.set_uuid(first);
            app.mixer.channel_mut(0).expect("the channel").add_deck(back);
            let refused = app.execute_command(EngineCommand::SetAudioSourceMute { uuid: strip.clone(), muted: off });
            assert!(
                matches!(refused, CommandResult::Err { code: ErrorCode::Unavailable, .. }),
                "an input the mixer has yet to see: {refused:?}"
            );
            app.update_audio_mix();
            assert_eq!(live_strips(&app)[0].muted, !off, "as remembered for the input back (off: {off})");
            ok(&mut app, EngineCommand::SetAudioSourceMute { uuid: strip.clone(), muted: off });
            app.update_audio_mix();
            assert_eq!(live_strips(&app)[0].muted, off, "sent again, the mixer having looked: taken");

            // The other way about: the command first, and THEN the input
            // replaced by another, in one batch. The command was for the
            // input that was there; the one that came after it is new — Off.
            ok(&mut app, EngineCommand::SetAudioSourceMute { uuid: strip.clone(), muted: false });
            let now = app.mixer.channels()[0].decks[0].deck.uuid().to_string();
            ok(&mut app, EngineCommand::RemoveDeck { deck_uuid: now });
            let _ = ndi_layer(&mut app, 1, SPEAKER);
            app.update_audio_mix();
            assert!(live_strips(&app)[0].muted, "an input that came after the command: Off");
        }
    }

    /// A command addressed to an input that an earlier command of the same
    /// batch removed is for no strip: it fails, whatever it sets — a send
    /// too — and the source's strip, which another input still has, is as
    /// it was.
    #[test]
    fn a_command_for_an_input_just_removed_is_for_no_strip() {
        use crate::engine::{CommandResult, EngineCommand};
        let Some(mut app) = headless_app() else {
            return;
        };
        if app.mixer.channels().len() < 2 {
            return;
        }
        let (_, receiver) = ndi_layer(&mut app, 0, SPEAKER);
        hear(&app, receiver);
        app.update_audio_mix();
        let (second, _) = ndi_layer(&mut app, 1, SPEAKER);
        app.update_audio_mix();
        let strip = live_strips(&app).remove(0);
        let master = strip.sends.first().expect("sent to the first bus").clone();
        assert!(matches!(
            app.execute_command(EngineCommand::SetAudioSend {
                uuid: second.clone(),
                bus_uuid: master.clone(),
                on: true,
            }),
            CommandResult::Ok
        ));
        assert!(matches!(
            app.execute_command(EngineCommand::RemoveDeck { deck_uuid: second.clone() }),
            CommandResult::Ok
        ));
        let cut = app.execute_command(EngineCommand::SetAudioSend {
            uuid: second,
            bus_uuid: master.clone(),
            on: false,
        });
        assert!(matches!(cut, CommandResult::Err { .. }), "for no strip: {cut:?}");
        app.update_audio_mix();
        assert!(live_strips(&app)[0].sends.contains(&master), "the other input's send is as it was");
    }

    /// A command that fails says nothing. A source's strip Off, its input
    /// removed; in one batch the source is added again and switched On —
    /// which fails, the mixer not knowing the new input yet — and the show
    /// saved: saved Off. (The command is not remembered for the input and
    /// written as its On.)
    #[test]
    fn a_command_that_failed_is_not_saved_as_carried_out() {
        use crate::engine::{CommandResult, EngineCommand};
        let Some(mut app) = headless_app() else {
            return;
        };
        if app.mixer.channels().len() < 2 {
            return;
        }
        let ok = |app: &mut VardaApp, command: EngineCommand| {
            assert!(matches!(app.execute_command(command), CommandResult::Ok));
        };
        let (first, receiver) = ndi_layer(&mut app, 0, SPEAKER);
        hear(&app, receiver);
        app.update_audio_mix();
        let strip = live_strips(&app).remove(0).uuid;
        ok(&mut app, EngineCommand::SetAudioAuto { uuid: strip.clone(), auto: false });
        ok(&mut app, EngineCommand::RemoveDeck { deck_uuid: first });
        app.update_audio_mix();
        assert!(live_strips(&app).is_empty(), "no input of it");

        let _ = ndi_layer(&mut app, 1, SPEAKER);
        let switched = app.execute_command(EngineCommand::SetAudioSourceMute {
            uuid: strip.clone(),
            muted: false,
        });
        assert!(matches!(switched, CommandResult::Err { .. }), "not known to the mixer yet: {switched:?}");
        let saved = app.sound_settings_to_save();
        let of_it = saved.strips.iter().find(|s| s.uuid == strip).expect("its strip");
        assert!(of_it.muted, "saved Off: nothing was switched");
    }

    /// A source's last input removed and, in the same batch, a command for
    /// the source's strip by its own name: for no input — refused, and
    /// nothing of it saved for an input that shows the source later.
    #[test]
    fn a_command_for_a_source_with_no_input_left_is_refused() {
        use crate::engine::{CommandResult, EngineCommand};
        let Some(mut app) = headless_app() else {
            return;
        };
        if app.mixer.channels().is_empty() {
            return;
        }
        let (first, receiver) = ndi_layer(&mut app, 0, SPEAKER);
        hear(&app, receiver);
        app.update_audio_mix();
        let strip = live_strips(&app).remove(0).uuid;
        let before = app.sound_settings_to_save();
        let removed = app.execute_command(EngineCommand::RemoveDeck { deck_uuid: first });
        assert!(matches!(removed, CommandResult::Ok));
        let refused = app.execute_command(EngineCommand::SetAudioAuto {
            uuid: strip.clone(),
            auto: false,
        });
        assert!(matches!(refused, CommandResult::Err { .. }), "no input of it: {refused:?}");
        let after = app.sound_settings_to_save();
        let of = |saved: &crate::audio_mix::AudioMixConfig| saved.strips.iter().find(|s| s.uuid == strip).map(|s| s.auto);
        assert_eq!(of(&after), of(&before), "nothing of the command saved");
    }

    /// Commands queued with an input of the source that the mixer has yet
    /// to see — added beside the one it knows and taken to Main; or added,
    /// the known one removed, and both undone: every strip command among
    /// them is refused, none of them saved, and the show saved at the end
    /// of the batch has the strip as it was.
    #[test]
    fn strip_commands_queued_with_an_input_just_added_are_refused_and_not_saved() {
        use crate::engine::{CommandResult, EngineCommand, ErrorCode};
        let Some(mut app) = headless_app() else {
            return;
        };
        if app.mixer.channels().len() < 2 {
            return;
        }
        let ok = |app: &mut VardaApp, command: EngineCommand| {
            assert!(matches!(app.execute_command(command), CommandResult::Ok));
        };
        let refused = |app: &mut VardaApp, command: EngineCommand| {
            let answer = app.execute_command(command);
            assert!(
                matches!(answer, CommandResult::Err { code: ErrorCode::Unavailable, .. }),
                "to be sent again: {answer:?}"
            );
        };
        let (first, receiver) = ndi_layer(&mut app, 0, SPEAKER);
        hear(&app, receiver);
        app.update_audio_mix();
        let strip = live_strips(&app).remove(0).uuid;
        ok(&mut app, EngineCommand::SetAudioAuto { uuid: strip.clone(), auto: false });
        ok(&mut app, EngineCommand::SetAudioSourceMute { uuid: strip.clone(), muted: true });
        app.update_audio_mix();
        assert!(live_strips(&app)[0].muted, "Off, by hand");
        let before = app.sound_settings_to_save();

        // Added beside the one the mixer knows: Off, On, solo, a send.
        let (second, _) = ndi_layer(&mut app, 1, SPEAKER);
        refused(&mut app, EngineCommand::SetAudioSourceMute { uuid: strip.clone(), muted: true });
        refused(&mut app, EngineCommand::SetAudioSourceMute { uuid: strip.clone(), muted: false });
        refused(&mut app, EngineCommand::SetAudioSolo { uuid: strip.clone(), solo: true });
        refused(&mut app, EngineCommand::SetAudioAuto { uuid: strip.clone(), auto: true });
        // The one it knows removed, On asked for, and both undone: the
        // first back under its own UUID, the second gone.
        ok(&mut app, EngineCommand::RemoveDeck { deck_uuid: first.clone() });
        refused(&mut app, EngineCommand::SetAudioSourceMute { uuid: strip.clone(), muted: false });
        let mut back =
            crate::deck::Deck::new_from_ndi(app.gpu_context(), receiver, SPEAKER, 1920, 1080, 64, 36)
                .expect("a layer");
        back.set_uuid(first);
        app.mixer.channel_mut(0).expect("the channel").add_deck(back);
        ok(&mut app, EngineCommand::RemoveDeck { deck_uuid: second });
        let saved = app.sound_settings_to_save();
        let of = |saved: &crate::audio_mix::AudioMixConfig| saved.strips.iter().find(|s| s.uuid == strip).cloned();
        assert_eq!(of(&saved), of(&before), "saved as it was");
        app.update_audio_mix();
        let now = live_strips(&app).remove(0);
        assert!(now.muted && !now.solo && !now.auto, "and as it was, the mixer having looked");
    }

    /// A batch of commands that removes an input and brings it back —
    /// another showing the source in between — with a strip command among
    /// them (refused: for an input the mixer has yet to see): the scene as
    /// it stood in between is not taken in. The source's
    /// strip, switched Off by hand on Main with Audio Auto on, is Off after
    /// the batch: Audio Auto is not shown an input "newly" on air.
    #[test]
    fn a_batch_that_ends_where_it_began_changes_nothing_that_is_heard() {
        use crate::engine::{CommandResult, EngineCommand};
        use crate::mixer::{MainSource, MixMode};
        let Some(mut app) = headless_app() else {
            return;
        };
        if app.mixer.channels().len() < 2 {
            return;
        }
        let ok = |app: &mut VardaApp, command: EngineCommand| {
            assert!(matches!(app.execute_command(command), CommandResult::Ok));
        };
        let (first, receiver) = ndi_layer(&mut app, 0, SPEAKER);
        hear(&app, receiver);
        app.update_audio_mix();
        let strip = live_strips(&app).remove(0).uuid;
        let channel = app.mixer.channels()[0].uuid().to_string();
        ok(&mut app, EngineCommand::SetMixMode { mode: MixMode::Program });
        ok(
            &mut app,
            EngineCommand::TakeToMain {
                source: MainSource::Channel(channel),
                fade: false,
            },
        );
        app.update_audio_mix();
        assert!(!live_strips(&app)[0].muted, "on Main with Audio Auto: On");
        ok(&mut app, EngineCommand::SetAudioSourceMute { uuid: strip.clone(), muted: true });
        app.update_audio_mix();

        // One batch: another input of it added, the first removed, a strip
        // command — and both undone.
        let (second, _) = ndi_layer(&mut app, 1, SPEAKER);
        ok(&mut app, EngineCommand::RemoveDeck { deck_uuid: first.clone() });
        let refused = app.execute_command(EngineCommand::SetAudioSolo { uuid: strip.clone(), solo: false });
        assert!(matches!(refused, CommandResult::Err { .. }), "an input the mixer has yet to see: {refused:?}");
        let mut back =
            crate::deck::Deck::new_from_ndi(app.gpu_context(), receiver, SPEAKER, 1920, 1080, 64, 36)
                .expect("a layer");
        back.set_uuid(first);
        app.mixer.channel_mut(0).expect("the channel").add_deck(back);
        ok(&mut app, EngineCommand::RemoveDeck { deck_uuid: second });
        app.update_audio_mix();
        assert!(live_strips(&app)[0].muted, "Off by hand on Main, as before the batch");
    }

    /// A strip command that comes in the same batch as the removal of one
    /// of the source's inputs, before the mixer has looked at the scene
    /// again: refused, to be sent again — so the input removed is noted
    /// with what the strip was when it left, On, whatever is made of the
    /// strip after. Brought back in one breath for the other, it is On.
    #[test]
    fn an_input_removed_is_noted_as_it_left_whatever_comes_in_the_same_batch() {
        for solo_first in [false, true] {
            noted_as_it_left(solo_first);
        }
    }

    fn noted_as_it_left(solo_first: bool) {
        use crate::engine::{CommandResult, EngineCommand, ErrorCode};
        let Some(mut app) = headless_app() else {
            return;
        };
        if app.mixer.channels().len() < 2 {
            return;
        }
        let ok = |app: &mut VardaApp, command: EngineCommand| {
            assert!(matches!(app.execute_command(command), CommandResult::Ok));
        };
        let (first, receiver) = ndi_layer(&mut app, 0, SPEAKER);
        hear(&app, receiver);
        app.update_audio_mix();
        let strip = live_strips(&app).remove(0).uuid;
        ok(&mut app, EngineCommand::SetAudioAuto { uuid: strip.clone(), auto: false });
        ok(&mut app, EngineCommand::SetAudioSourceMute { uuid: strip.clone(), muted: false });
        ok(&mut app, EngineCommand::SetAudioSolo { uuid: strip.clone(), solo: true });
        let (second, _) = ndi_layer(&mut app, 1, SPEAKER);
        app.update_audio_mix();

        // One batch: the first input removed, then the strip switched Off
        // and its solo taken off — in either order. Refused: the mixer has
        // not seen the input go.
        ok(&mut app, EngineCommand::RemoveDeck { deck_uuid: first.clone() });
        let commands = |strip: &str| {
            let off = EngineCommand::SetAudioSourceMute { uuid: strip.to_string(), muted: true };
            let unsolo = EngineCommand::SetAudioSolo { uuid: strip.to_string(), solo: false };
            if solo_first { [unsolo, off] } else { [off, unsolo] }
        };
        for command in commands(&strip) {
            let answer = app.execute_command(command);
            assert!(
                matches!(answer, CommandResult::Err { code: ErrorCode::Unavailable, .. }),
                "to be sent again: {answer:?}"
            );
        }
        app.update_audio_mix();
        let now = live_strips(&app).remove(0);
        assert!(!now.muted && now.solo, "as it was, with the second input");
        // Sent again, the mixer having looked: taken.
        for command in commands(&strip) {
            ok(&mut app, command);
        }
        app.update_audio_mix();
        let now = live_strips(&app).remove(0);
        assert!(now.muted && !now.solo, "Off and not soloed, with the second input");

        // Both undone in one breath: the first back (under its own UUID),
        // the second gone.
        let mut back =
            crate::deck::Deck::new_from_ndi(app.gpu_context(), receiver, SPEAKER, 1920, 1080, 64, 36)
                .expect("a layer");
        back.set_uuid(first);
        app.mixer.channel_mut(0).expect("the channel").add_deck(back);
        ok(&mut app, EngineCommand::RemoveDeck { deck_uuid: second });
        app.update_audio_mix();
        let back = live_strips(&app).remove(0);
        assert!(!back.muted, "the first input back: On, as when it left (solo first: {solo_first})");
        assert!(back.solo, "and soloed, as when it left (solo first: {solo_first})");
    }

    /// A source's strip is the source's: its inputs come and go and it stays
    /// as it was set, its sound on — one receiver, kept while any input
    /// shows the source; every input removed and the source added again,
    /// it is found as set.
    #[test]
    fn a_sources_strip_stays_as_set_while_its_inputs_come_and_go() {
        use crate::engine::{CommandResult, EngineCommand};
        let Some(mut app) = headless_app() else {
            return;
        };
        if app.mixer.channels().len() < 2 {
            return;
        }
        let (one, receiver) = ndi_layer(&mut app, 0, SPEAKER);
        hear(&app, receiver);
        app.update_audio_mix();
        let (two, of_the_other) = ndi_layer(&mut app, 1, SPEAKER);
        hear(&app, of_the_other);
        app.update_audio_mix();
        let strip = live_strips(&app).remove(0).uuid;
        let key = app.audio_mix.live_key(&strip).expect("picked up");
        assert!(app.live_sounds().iter().all(|s| s.feed.is_none()), "from the first, and once");
        let ok = |app: &mut VardaApp, command: EngineCommand| {
            assert!(matches!(app.execute_command(command), CommandResult::Ok));
        };
        ok(&mut app, EngineCommand::SetAudioSourceGain { uuid: strip.clone(), gain_db: -6.0 });
        ok(&mut app, EngineCommand::SetAudioAuto { uuid: strip.clone(), auto: false });
        let as_set = |app: &VardaApp| {
            let strips = live_strips(app);
            assert_eq!(strips.len(), 1, "one strip");
            assert_eq!(strips[0].uuid, strip, "the source's own");
            assert!((strips[0].gain_db + 6.0).abs() < 1e-6, "its level: {}", strips[0].gain_db);
            assert!(!strips[0].auto, "Audio Auto as it was set");
        };

        // The first input removed: the other still shows the source.
        ok(&mut app, EngineCommand::RemoveDeck { deck_uuid: one });
        app.update_audio_mix();
        as_set(&app);
        assert_eq!(layers_of(&app), (two.clone(), Vec::new()));
        assert!(live_strips(&app)[0].live, "its sound goes on");
        let now = app.audio_mix.live_key(&strip).expect("its sound");
        assert_ne!(now >> 32, key >> 32, "from the other input's receiver: its own went with its input");
        assert!(app.external_io.ndi_manager.is_taking(of_the_other));
        assert!(app.live_sounds().iter().all(|s| s.feed.is_none()), "picked up once, at that look");
        // An old caller, asking for the strip by an input showing the source.
        ok(&mut app, EngineCommand::SetAudioSourceMute { uuid: two.clone(), muted: false });
        assert!(!live_strips(&app)[0].muted, "found by its input");

        // Every input gone — and the source added again: its level and
        // Audio Auto as set, and Off, On though it was left. A source is
        // never heard the moment it is added.
        ok(&mut app, EngineCommand::RemoveDeck { deck_uuid: two });
        app.update_audio_mix();
        assert!(live_strips(&app).is_empty(), "no input shows it");
        let (_, again) = ndi_layer(&mut app, 0, SPEAKER);
        assert_ne!(again, receiver, "taken afresh");
        hear(&app, again);
        app.update_audio_mix();
        as_set(&app);
        assert!(live_strips(&app)[0].muted, "added again: Off");
    }

    /// A show opened with two sources' strips saved On, by hand. The one
    /// that stays in the scene is heard as saved from its first sound; the
    /// one whose input is removed before any sound of it came, and added
    /// again, is new to the show — Off.
    #[test]
    fn a_shows_source_removed_before_it_was_heard_is_new_when_added_again() {
        use crate::engine::{CommandResult, EngineCommand};
        const OTHER: &str = "MEETING (Shared screen)";
        let Some(mut app) = headless_app() else {
            return;
        };
        if app.mixer.channels().len() < 2 {
            return;
        }
        let (leaves, _) = ndi_layer(&mut app, 0, SPEAKER);
        let (there, stays) = ndi_layer(&mut app, 1, OTHER);
        let strip = |source: &str| crate::audio_mix::live_strip_uuid(&format!("ndi:{source}"));
        let mut show = app.audio_mix.config().clone();
        // Each strip as the show saved it, for the layer it had the source on.
        let saved: Vec<crate::audio_mix::AudioStripConfig> = serde_json::from_value(serde_json::json!([
            { "uuid": strip(SPEAKER), "muted": false, "auto": false, "layers": [leaves] },
            { "uuid": strip(OTHER), "muted": false, "auto": false, "layers": [there] },
        ]))
        .expect("strips as a show holds them");
        show.strips.extend(saved);
        app.audio_mix.load(show);
        app.update_audio_mix();

        assert!(matches!(
            app.execute_command(EngineCommand::RemoveDeck { deck_uuid: leaves }),
            CommandResult::Ok
        ));
        app.update_audio_mix();
        let (_, again) = ndi_layer(&mut app, 0, SPEAKER);
        hear(&app, again);
        hear(&app, stays);
        app.update_audio_mix();
        let muted = |uuid: String| {
            let strips = live_strips(&app);
            strips.iter().find(|s| s.uuid == uuid).expect("its strip").muted
        };
        assert!(muted(strip(SPEAKER)), "removed before it was heard, added again: Off");
        assert!(!muted(strip(OTHER)), "the show's own, there all along: On, as saved");
    }

    /// An input replaced in one breath by another showing the same source —
    /// as a show loaded over the running one replaces every input: the
    /// source's new receiver has no sound yet, and its strip stays, as set
    /// and where Audio Auto had it, fed nothing till the sound is there.
    #[test]
    fn a_sources_strip_stays_while_a_new_receiver_waits_for_its_sound() {
        use crate::engine::{CommandResult, EngineCommand};
        let Some(mut app) = headless_app() else {
            return;
        };
        let (old, receiver) = ndi_layer(&mut app, 0, SPEAKER);
        hear(&app, receiver);
        app.update_audio_mix();
        let strip = live_strips(&app).remove(0).uuid;
        assert!(matches!(
            app.execute_command(EngineCommand::SetAudioSourceGain { uuid: strip.clone(), gain_db: -6.0 }),
            CommandResult::Ok
        ));
        assert!(matches!(
            app.execute_command(EngineCommand::RemoveDeck { deck_uuid: old }),
            CommandResult::Ok
        ));
        let (new, fresh) = ndi_layer(&mut app, 0, SPEAKER);
        assert_ne!(fresh, receiver, "the old receiver went with its input");
        app.update_audio_mix();
        let strips = live_strips(&app);
        assert_eq!(strips.len(), 1, "its strip stays");
        assert!((strips[0].gain_db + 6.0).abs() < 1e-6 && !strips[0].live, "as set, fed nothing");
        assert_eq!(layers_of(&app), (new, Vec::new()));
        assert_eq!(app.audio_mix.live_key(&strip), Some(crate::audio_mix::NO_FEED));
        hear(&app, fresh);
        app.update_audio_mix();
        assert!(live_strips(&app)[0].live, "its sound is back");
        assert_ne!(app.audio_mix.live_key(&strip), Some(crate::audio_mix::NO_FEED));
    }

    /// A receiver stopped under a layer still pointing at it is no source of
    /// sound: it remembers a format and sends nothing. The strip stays, fed
    /// nothing — not passing for connected.
    #[test]
    fn a_stopped_receiver_is_no_source_of_sound() {
        let Some(mut app) = headless_app() else {
            return;
        };
        let (_, receiver) = ndi_layer(&mut app, 0, SPEAKER);
        hear(&app, receiver);
        app.update_audio_mix();
        assert!(live_strips(&app)[0].live);
        app.external_io.ndi_manager.stop_receive(receiver);
        app.update_audio_mix();
        let strips = live_strips(&app);
        assert_eq!(strips.len(), 1, "its strip stays");
        assert!(!strips[0].live, "fed nothing");
    }

    /// A show an older Nida saved with a strip for every input, opened: the
    /// source's strip is its first input's, as that was set; the inputs'
    /// own are left in the show, for that Nida; and, the two set
    /// differently, the operator is told which source to look at. Settings
    /// loaded without the show's scene are not looked over at all.
    #[test]
    fn a_show_with_a_strip_for_every_input_keeps_the_first_inputs() {
        let Some(mut app) = headless_app() else {
            return;
        };
        if app.mixer.channels().len() < 2 {
            return;
        }
        let (one, receiver) = ndi_layer(&mut app, 0, SPEAKER);
        let (two, _) = ndi_layer(&mut app, 1, SPEAKER);
        let mut show = app.audio_mix.config().clone();
        show.live_by_source = false;
        let saved: Vec<crate::audio_mix::AudioStripConfig> = serde_json::from_value(serde_json::json!([
            { "uuid": two, "gain_db": -9.0, "auto": true },
            { "uuid": one, "gain_db": -3.0, "auto": false },
        ]))
        .expect("strips as a show holds them");
        show.strips.extend(saved);
        let said = |app: &VardaApp| {
            app.session
                .notifications
                .history()
                .iter()
                .filter(|n| n.message.starts_with("Sound: one strip now"))
                .map(|n| n.message.clone())
                .collect::<Vec<_>>()
        };

        // The settings alone, under whatever scene is there: not looked over.
        app.audio_mix.load(show.clone());
        app.update_audio_mix();
        assert!(!app.audio_mix.config().live_by_source);
        // The show opened: its scene and its settings (its loader's call).
        app.audio_mix.load(show);
        app.adopt_layer_strips();
        hear(&app, receiver);
        app.update_audio_mix();
        let strips = live_strips(&app);
        assert_eq!(strips.len(), 1, "one strip");
        assert!((strips[0].gain_db + 3.0).abs() < 1e-6, "the first input's: {}", strips[0].gain_db);
        assert!(!strips[0].auto && strips[0].muted, "not set alike: Off, without Audio Auto");
        assert!(app.audio_mix.has_strip(&one), "left for the older Nida");
        assert!(app.audio_mix.config().live_by_source, "once for the show");
        let told = said(&app);
        assert_eq!(told.len(), 1, "{told:?}");
        assert!(
            told[0].ends_with("set it as you want it and save: STUDIO (Speaker)"),
            "{}",
            told[0]
        );
    }

    /// The look over an opened show covers its inputs that could not be
    /// opened too — no NDI on this Mac — by what they were saved as: a show
    /// first opened there is not marked as looked over without them. And a
    /// stream's layers are given the strip of the last, the one an older
    /// Nida fed.
    #[test]
    fn a_shows_look_over_covers_inputs_that_could_not_be_opened() {
        use crate::audio_mix::live_strip_uuid;
        use crate::scene::SourceConfig;
        let Some(mut app) = headless_app() else {
            return;
        };
        if app.mixer.channels().len() < 2 {
            return;
        }
        let offline = |app: &mut VardaApp, ch: usize, name: &str, saved: SourceConfig| {
            let deck = crate::deck::Deck::new_offline(
                app.gpu_context(),
                name.to_string(),
                saved,
                "not on this Mac".into(),
                64,
                36,
            );
            let uuid = deck.uuid().to_string();
            app.mixer.channel_mut(ch).expect("the channel").add_deck(deck);
            uuid
        };
        let speaker = || SourceConfig::Ndi {
            name: SPEAKER.into(),
            scaling_mode: crate::deck::ScalingMode::default(),
        };
        let stream = || SourceConfig::Srt {
            url: "srt://venue:9000".into(),
            mode: "caller".into(),
            scaling_mode: crate::deck::ScalingMode::default(),
        };
        let a = offline(&mut app, 0, "📡 STUDIO (Speaker)", speaker());
        let s1 = offline(&mut app, 0, "📺 srt://venue:9000", stream());
        let b = offline(&mut app, 1, "📡 STUDIO (Speaker)", speaker());
        let s2 = offline(&mut app, 1, "📺 srt://venue:9000", stream());
        let (of_ndi, of_stream) = (
            live_strip_uuid("ndi:STUDIO (Speaker)"),
            live_strip_uuid("stream:srt://venue:9000"),
        );
        assert_eq!(
            app.saved_live_sources(),
            vec![
                (of_ndi.clone(), vec![a.clone(), b.clone()], false, "STUDIO (Speaker)".to_string()),
                (of_stream.clone(), vec![s1.clone(), s2.clone()], true, "srt://venue:9000".to_string()),
            ]
        );

        let mut show = app.audio_mix.config().clone();
        show.live_by_source = false;
        let saved: Vec<crate::audio_mix::AudioStripConfig> = serde_json::from_value(serde_json::json!([
            { "uuid": a, "gain_db": -3.0 }, { "uuid": b, "gain_db": -9.0 },
            { "uuid": s1, "gain_db": -2.0 }, { "uuid": s2, "gain_db": -8.0 },
        ]))
        .expect("strips as a show holds them");
        show.strips.extend(saved);
        app.audio_mix.load(show);
        app.adopt_layer_strips();
        let level = |uuid: &str| {
            app.audio_mix
                .config()
                .strips
                .iter()
                .find(|s| s.uuid == uuid)
                .map(|s| s.gain_db)
        };
        assert_eq!(level(&of_ndi), Some(-3.0), "the NDI source's first input's");
        assert_eq!(level(&of_stream), Some(-8.0), "the stream's last input's");
        assert!(live_strips(&app).is_empty(), "no sound from either here: none shown");
    }

    /// A show set so has new live sound start off, without Audio Auto: the
    /// command sets it, the state says it, and a source arriving then is
    /// the operator's to switch on.
    #[test]
    fn a_show_can_have_new_live_sound_start_off() {
        use crate::engine::{CommandResult, EngineCommand};
        let Some(mut app) = headless_app() else {
            return;
        };
        assert!(matches!(
            app.execute_command(EngineCommand::SetLiveSoundStartsOff { off: true }),
            CommandResult::Ok
        ));
        assert!(crate::app::snapshot::build_engine_state(&app).audio_mix.live_starts_off);
        let (_, receiver) = ndi_layer(&mut app, 0, SPEAKER);
        hear(&app, receiver);
        app.update_audio_mix();
        let strips = live_strips(&app);
        assert_eq!(strips.len(), 1);
        assert!(!strips[0].auto && strips[0].muted, "off, and no Audio Auto");
    }

    /// One source on two inputs, the one on Main and the other off air,
    /// with Audio Auto: On. In one batch the input on Main is removed and
    /// the show saved: the source is off air now, and saved Off — as Audio
    /// Auto has it a frame later — not On as it was before the batch. A
    /// later load of what was saved does not bring it up off air.
    #[test]
    fn a_save_in_the_batch_that_takes_a_source_off_air_saves_it_off() {
        use crate::engine::{CommandResult, EngineCommand};
        use crate::mixer::{MainSource, MixMode};
        let Some(mut app) = headless_app() else {
            return;
        };
        if app.mixer.channels().len() < 2 {
            return;
        }
        let ok = |app: &mut VardaApp, command: EngineCommand| {
            assert!(matches!(app.execute_command(command), CommandResult::Ok));
        };
        let (first, receiver) = ndi_layer(&mut app, 0, SPEAKER);
        hear(&app, receiver);
        let _ = ndi_layer(&mut app, 1, SPEAKER);
        app.update_audio_mix();
        let strip = live_strips(&app).remove(0).uuid;
        let channel = app.mixer.channels()[0].uuid().to_string();
        ok(&mut app, EngineCommand::SetMixMode { mode: MixMode::Program });
        ok(
            &mut app,
            EngineCommand::TakeToMain {
                source: MainSource::Channel(channel),
                fade: false,
            },
        );
        app.update_audio_mix();
        assert!(!live_strips(&app)[0].muted, "on Main with Audio Auto: On");
        let saved_on = |app: &VardaApp| {
            let saved = app.sound_settings_to_save();
            !saved.strips.iter().find(|s| s.uuid == strip).expect("its strip").muted
        };
        assert!(saved_on(&app), "saved On while it is on Main");

        ok(&mut app, EngineCommand::RemoveDeck { deck_uuid: first });
        assert!(!saved_on(&app), "the input on Main gone: saved Off, in the same batch");
        app.update_audio_mix();
        assert!(live_strips(&app)[0].muted, "as the mixer has it a frame on");
    }

    /// What a save forecasts of Audio Auto is for sources that sound. A
    /// source's strip, Off with Audio Auto, its input added again while its
    /// sender is down and taken to Main: saved Off, as it is — Audio Auto
    /// does not switch a source that is not sounding. Its sound come, and
    /// the save before the mixer has looked: On, as the mixer has it then.
    #[test]
    fn a_save_forecasts_audio_auto_only_for_a_source_that_sounds() {
        use crate::engine::{CommandResult, EngineCommand};
        use crate::mixer::{MainSource, MixMode};
        let Some(mut app) = headless_app() else {
            return;
        };
        if app.mixer.channels().is_empty() {
            return;
        }
        let ok = |app: &mut VardaApp, command: EngineCommand| {
            assert!(matches!(app.execute_command(command), CommandResult::Ok));
        };
        let (first, receiver) = ndi_layer(&mut app, 0, SPEAKER);
        hear(&app, receiver);
        app.update_audio_mix();
        let strip = live_strips(&app).remove(0).uuid;
        ok(&mut app, EngineCommand::RemoveDeck { deck_uuid: first });
        app.update_audio_mix();
        assert!(app.audio_mix.live_key(&strip).is_none(), "its last input gone");

        // Added again, its sender down, and taken to Main.
        let (_, down) = ndi_layer(&mut app, 0, SPEAKER);
        let channel = app.mixer.channels()[0].uuid().to_string();
        ok(&mut app, EngineCommand::SetMixMode { mode: MixMode::Program });
        ok(
            &mut app,
            EngineCommand::TakeToMain {
                source: MainSource::Channel(channel),
                fade: false,
            },
        );
        let saved_on = |app: &VardaApp| {
            let saved = app.sound_settings_to_save();
            !saved.strips.iter().find(|s| s.uuid == strip).expect("its strip").muted
        };
        assert!(!saved_on(&app), "not sounding: saved as it is, Off");
        app.update_audio_mix();
        assert!(app.audio_mix.live_key(&strip).is_none(), "and Audio Auto has nothing to switch");
        // Its sound comes; saved before the mixer has looked.
        hear(&app, down);
        assert!(saved_on(&app), "sounding, on Main: On, as the mixer will have it");
        app.update_audio_mix();
        app.update_on_air();
        assert!(!live_strips(&app)[0].muted, "as the mixer has it after its look");
    }

    /// Audio Auto that looks at Main is on with what Main shows and with
    /// nothing else: its source's input on a bus, Main on black, is off
    /// air to it — and on air to one that looks anywhere, or at that bus.
    #[test]
    fn audio_auto_looking_at_main_does_not_count_a_bus() {
        use crate::audio_mix::FOLLOW_MAIN;
        use crate::bus::BusInputRef;
        use crate::engine::{CommandResult, EngineCommand};
        use crate::mixer::{MainSource, MixMode};
        let Some(mut app) = headless_app() else {
            return;
        };
        if app.mixer.channels().is_empty() {
            return;
        }
        let (layer, _) = ndi_layer(&mut app, 0, SPEAKER);
        let channel = app.mixer.channels()[0].uuid().to_string();
        let ok = |app: &mut VardaApp, command: EngineCommand| {
            assert!(matches!(app.execute_command(command), CommandResult::Ok));
        };
        ok(&mut app, EngineCommand::SetMixMode { mode: MixMode::Program });
        ok(
            &mut app,
            EngineCommand::TakeToMain {
                source: MainSource::Black,
                fade: false,
            },
        );
        let CommandResult::OkWithId { uuid: bus } = app.execute_command(EngineCommand::AddBus {
            name: "LED".into(),
            width: 1920,
            height: 1080,
        }) else {
            panic!("a bus");
        };
        ok(
            &mut app,
            EngineCommand::SetBusPreview {
                uuid: bus.clone(),
                input: BusInputRef::Channel(channel),
            },
        );
        ok(&mut app, EngineCommand::BusCut { uuid: bus.clone() });
        let decks = [layer];
        assert!(app.source_on_air(Some(&bus), &decks) > 0.99, "on the bus");
        assert!(app.source_on_air(None, &decks) > 0.99, "on air somewhere");
        assert!(app.source_on_air(Some(FOLLOW_MAIN), &decks).abs() < 1e-6, "not on Main");
    }

    /// Two inputs waiting for cards known by name alone — an older show —
    /// are each a card of its own: two cards may share a name. Each has
    /// its own off strip in what is saved, neither a copy of the other's.
    #[test]
    fn inputs_saved_by_name_alone_are_cards_of_their_own() {
        use crate::engine::{CommandResult, EngineCommand};
        let Some(mut app) = headless_app() else {
            return;
        };
        if app.mixer.channels().len() < 2 {
            return;
        }
        assert!(matches!(
            app.execute_command(EngineCommand::SetLiveSoundStartsOff { off: true }),
            CommandResult::Ok
        ));
        let mut layers = Vec::new();
        for ch in [0, 1] {
            let deck = crate::deck::Deck::new_from_camera(
                app.gpu_context(),
                crate::camera::UNBOUND_CAMERA,
                "UltraStudio",
                1920,
                1080,
                64,
                36,
            )
            .expect("a layer");
            layers.push(deck.uuid().to_string());
            app.mixer.channel_mut(ch).expect("the channel").add_deck(deck);
        }
        let saved = app.sound_settings_to_save();
        for layer in &layers {
            let strip = saved.strips.iter().find(|s| s.uuid == *layer).expect("a strip of its own");
            assert_eq!(strip.layers, vec![layer.clone()], "its own, not a copy of the other's");
        }
    }

    /// A sounding capture card's strip with Audio Auto is saved as Audio
    /// Auto will have it at the mixer's next look: its input taken to Main
    /// in the same batch as the save, On.
    #[test]
    fn a_sounding_cards_audio_auto_is_saved_as_the_look_will_have_it() {
        use crate::engine::{CommandResult, EngineCommand};
        use crate::mixer::{MainSource, MixMode};
        fn sounding(
            _: &crate::camera::CameraDeviceInfo,
            _: Option<crate::camera::CameraMode>,
            sink: &std::sync::Arc<crate::camera::Sink>,
            stop: &std::sync::atomic::AtomicBool,
            opened: &std::sync::mpsc::Sender<anyhow::Result<crate::camera::CameraMode>>,
        ) {
            let _ = opened.send(Ok(crate::camera::CameraMode {
                width: 64,
                height: 36,
                fps: 30,
            }));
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                sink.put_sound(&[0; 4], 2);
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        let Some(mut app) = headless_app() else {
            return;
        };
        if app.mixer.channels().is_empty() {
            return;
        }
        app.camera_manager = crate::camera::CameraManager::with_devices(
            &[("decklink:1", "UltraStudio Recorder 3G (Blackmagic)")],
            sounding,
        );
        let camera = app.camera_manager.devices()[0].id;
        let channel = app.mixer.channels()[0].uuid().to_string();
        let ok = |app: &mut VardaApp, command: EngineCommand| {
            assert!(matches!(app.execute_command(command), CommandResult::Ok));
        };
        ok(&mut app, EngineCommand::SetMixMode { mode: MixMode::Program });
        ok(
            &mut app,
            EngineCommand::TakeToMain {
                source: MainSource::Black,
                fade: false,
            },
        );
        let CommandResult::OkWithId { uuid: layer } = app.execute_command(EngineCommand::AddCameraDeck {
            channel_uuid: channel.clone(),
            camera_id: camera,
            mode: None,
            audio: None,
        }) else {
            panic!("a layer");
        };
        let start = std::time::Instant::now();
        while app.audio_mix.live_key(&layer).is_none() {
            assert!(start.elapsed() < std::time::Duration::from_secs(5), "its sound never came");
            app.reconcile_cameras();
            app.update_audio_mix();
            app.update_on_air();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let of_it = |settings: &crate::audio_mix::AudioMixConfig| {
            settings.strips.iter().find(|s| s.uuid == layer).expect("the card's strip").clone()
        };
        let now = of_it(app.audio_mix.config());
        assert!(now.auto && now.muted, "off air with Audio Auto: Off");
        ok(
            &mut app,
            EngineCommand::TakeToMain {
                source: MainSource::Channel(channel),
                fade: false,
            },
        );
        assert!(!of_it(&app.sound_settings_to_save()).muted, "saved On: its input is on Main");
        app.update_audio_mix();
        app.update_on_air();
        assert!(!of_it(app.audio_mix.config()).muted, "as the mixer has it after its look");
    }

    /// What is NEW to a strip, a save tells by the inputs that are open,
    /// as the mixer's look does. A source on Main, its strip switched Off
    /// by hand with Audio Auto; in one batch another input of it is added
    /// and taken to Main and the first removed — and stands in the scene
    /// again unopened, under its old id (a preset loaded whose connection
    /// failed). The look sees one input, new to the strip, on Main: On.
    /// So the save writes it.
    #[test]
    fn a_save_takes_an_unopened_input_for_none_the_strip_knew() {
        use crate::engine::{CommandResult, EngineCommand};
        use crate::mixer::{MainSource, MixMode};
        use crate::scene::SourceConfig;
        let Some(mut app) = headless_app() else {
            return;
        };
        if app.mixer.channels().len() < 2 {
            return;
        }
        let ok = |app: &mut VardaApp, command: EngineCommand| {
            assert!(matches!(app.execute_command(command), CommandResult::Ok));
        };
        let looks = |app: &mut VardaApp| {
            app.update_audio_mix();
            app.update_on_air();
        };
        let channel = |app: &VardaApp, i: usize| app.mixer.channels()[i].uuid().to_string();
        let (first, receiver) = ndi_layer(&mut app, 0, SPEAKER);
        hear(&app, receiver);
        looks(&mut app);
        let strip = live_strips(&app).remove(0).uuid;
        ok(&mut app, EngineCommand::SetMixMode { mode: MixMode::Program });
        let main = MainSource::Channel(channel(&app, 0));
        ok(&mut app, EngineCommand::TakeToMain { source: main, fade: false });
        looks(&mut app);
        assert!(!live_strips(&app)[0].muted, "on Main with Audio Auto: On");
        ok(&mut app, EngineCommand::SetAudioSourceMute { uuid: strip.clone(), muted: true });
        looks(&mut app);
        assert!(live_strips(&app)[0].muted, "Off by hand, on Main");

        // The batch.
        let (_, its_own) = ndi_layer(&mut app, 1, SPEAKER);
        hear(&app, its_own);
        ok(&mut app, EngineCommand::RemoveDeck { deck_uuid: first.clone() });
        let mut not_open = crate::deck::Deck::new_offline(
            app.gpu_context(),
            "📡 STUDIO (Speaker)".to_string(),
            SourceConfig::Ndi {
                name: SPEAKER.into(),
                scaling_mode: crate::deck::ScalingMode::default(),
            },
            "not on this Mac".into(),
            64,
            36,
        );
        not_open.set_uuid(first);
        app.mixer.channel_mut(0).expect("the channel").add_deck(not_open);
        let main = MainSource::Channel(channel(&app, 1));
        ok(&mut app, EngineCommand::TakeToMain { source: main, fade: false });
        let saved = app.sound_settings_to_save();
        let saved_on = !saved.strips.iter().find(|s| s.uuid == strip).expect("its strip").muted;
        looks(&mut app);
        let on = !live_strips(&app)[0].muted;
        assert!(on, "an input new to the strip, on Main: On");
        assert_eq!(saved_on, on, "saved as the mixer has it after its look");
    }

    /// What a save forecasts of Audio Auto goes by the inputs the mixer
    /// counts — those that are open. A source sounding off air, Off with
    /// Audio Auto; another input of it that could not be opened (a preset
    /// loaded whose connection failed), taken to Main: saved Off, as the
    /// mixer has it after its look. An input that is not open shows
    /// nothing.
    #[test]
    fn a_save_takes_an_input_that_could_not_be_opened_to_show_nothing() {
        use crate::engine::{CommandResult, EngineCommand};
        use crate::mixer::{MainSource, MixMode};
        use crate::scene::SourceConfig;
        let Some(mut app) = headless_app() else {
            return;
        };
        if app.mixer.channels().len() < 2 {
            return;
        }
        let go = |app: &mut VardaApp, command: EngineCommand| {
            assert!(matches!(app.execute_command(command), CommandResult::Ok));
            app.update_audio_mix();
            app.update_on_air();
        };
        let (_, receiver) = ndi_layer(&mut app, 0, SPEAKER);
        hear(&app, receiver);
        app.update_audio_mix();
        let strip = live_strips(&app).remove(0).uuid;
        go(&mut app, EngineCommand::SetMixMode { mode: MixMode::Program });
        go(
            &mut app,
            EngineCommand::TakeToMain {
                source: MainSource::Black,
                fade: false,
            },
        );
        assert!(live_strips(&app)[0].muted, "off air: Off");
        let not_open = crate::deck::Deck::new_offline(
            app.gpu_context(),
            "📡 STUDIO (Speaker)".to_string(),
            SourceConfig::Ndi {
                name: SPEAKER.into(),
                scaling_mode: crate::deck::ScalingMode::default(),
            },
            "not on this Mac".into(),
            64,
            36,
        );
        app.mixer.channel_mut(1).expect("the channel").add_deck(not_open);
        let channel = app.mixer.channels()[1].uuid().to_string();
        assert!(matches!(
            app.execute_command(EngineCommand::TakeToMain {
                source: MainSource::Channel(channel),
                fade: false,
            }),
            CommandResult::Ok
        ));
        let saved = app.sound_settings_to_save();
        let of_it = saved.strips.iter().find(|s| s.uuid == strip).expect("its strip");
        assert!(of_it.muted, "saved Off: the input on Main is not open");
        app.update_audio_mix();
        app.update_on_air();
        assert!(live_strips(&app)[0].muted, "as the mixer has it after its look");
    }

    /// A capture card on two inputs, in a show where new live sound starts
    /// off, its strip — under the first — switched On by hand. The first
    /// input removed: the card is still there, on the other, and its sound
    /// goes on as it was set — handed to that input with its strip, not
    /// started anew under a new strip, off. A command for the strip by the
    /// input just removed, in the same batch, is refused.
    #[test]
    fn a_cards_sound_and_strip_go_on_when_the_input_that_had_them_is_removed() {
        use crate::engine::{CommandResult, EngineCommand, ErrorCode};
        fn sounding(
            _: &crate::camera::CameraDeviceInfo,
            _: Option<crate::camera::CameraMode>,
            sink: &std::sync::Arc<crate::camera::Sink>,
            stop: &std::sync::atomic::AtomicBool,
            opened: &std::sync::mpsc::Sender<anyhow::Result<crate::camera::CameraMode>>,
        ) {
            let _ = opened.send(Ok(crate::camera::CameraMode {
                width: 64,
                height: 36,
                fps: 30,
            }));
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                sink.put_sound(&[0; 4], 2);
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        let Some(mut app) = headless_app() else {
            return;
        };
        if app.mixer.channels().len() < 2 {
            return;
        }
        let ok = |app: &mut VardaApp, command: EngineCommand| {
            assert!(matches!(app.execute_command(command), CommandResult::Ok));
        };
        ok(&mut app, EngineCommand::SetLiveSoundStartsOff { off: true });
        app.camera_manager = crate::camera::CameraManager::with_devices(
            &[("decklink:1", "UltraStudio Recorder 3G (Blackmagic)")],
            sounding,
        );
        let camera = app.camera_manager.devices()[0].id;
        let add = |app: &mut VardaApp, ch: usize| {
            let channel = app.mixer.channels()[ch].uuid().to_string();
            match app.execute_command(EngineCommand::AddCameraDeck {
                channel_uuid: channel,
                camera_id: camera,
                mode: None,
                audio: None,
            }) {
                CommandResult::OkWithId { uuid } => uuid,
                other => panic!("expected a layer, got {other:?}"),
            }
        };
        let first = add(&mut app, 0);
        let second = add(&mut app, 1);
        let start = std::time::Instant::now();
        while app.audio_mix.live_key(&first).is_none() {
            assert!(start.elapsed() < std::time::Duration::from_secs(5), "its sound never came");
            app.reconcile_cameras();
            app.update_audio_mix();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let key = app.audio_mix.live_key(&first);
        ok(&mut app, EngineCommand::SetAudioSourceMute { uuid: first.clone(), muted: false });
        ok(&mut app, EngineCommand::SetAudioSourceGain { uuid: first.clone(), gain_db: -6.0 });

        ok(&mut app, EngineCommand::RemoveDeck { deck_uuid: first.clone() });
        let refused = app.execute_command(EngineCommand::SetAudioSourceMute { uuid: first.clone(), muted: true });
        assert!(
            matches!(refused, CommandResult::Err { code: ErrorCode::Unavailable, .. }),
            "by the input just removed: {refused:?}"
        );
        // (Saved in that same batch: as the mixer has it after its look.)
        let saved = app.sound_settings_to_save();
        let its = saved.strips.iter().find(|s| s.uuid == second).expect("saved under the other input");
        assert!(!its.muted && !its.auto && (its.gain_db + 6.0).abs() < 1e-6, "saved On, at its level");
        assert!(!saved.strips.iter().any(|s| s.uuid == first), "and not under the input removed");
        app.update_audio_mix();
        assert_eq!(app.audio_mix.live_key(&second), key, "its sound under the other input at once, the same");
        assert!(app.audio_mix.live_key(&first).is_none());
        let strips = &app.audio_mix.config().strips;
        let its = strips.iter().find(|s| s.uuid == second).expect("the card's strip");
        assert!(!its.muted && !its.auto && (its.gain_db + 6.0).abs() < 1e-6, "as it was set: On, at its level");
        assert!(!strips.iter().any(|s| s.uuid == first), "one strip for the card");
    }

    /// Which input a capture card's sound is under, case by case
    /// ([`card_holder`]): each input as (its strip last had the sound,
    /// the sound is under it now, the show has a strip for it).
    #[test]
    fn a_cards_sound_is_under_the_input_whose_strip_had_it_last() {
        use super::{card_holder, CardInput};
        let holder = |inputs: &[(Option<u64>, bool, bool)]| {
            let inputs: Vec<CardInput> = inputs
                .iter()
                .map(|&(had, sounds, has_strip)| CardInput { had, sounds, has_strip })
                .collect();
            card_holder(&inputs)
        };
        let (no, yes) = (false, true);
        // No strip anywhere: where it sounds, else the first.
        assert_eq!(holder(&[(None, no, no), (None, no, no)]), 0);
        assert_eq!(holder(&[(None, no, no), (None, yes, no)]), 1);
        // A show saved before anything was noted: the show's strip comes
        // before the input the sound merely runs under; of two strips,
        // the one it sounds under, else the first.
        assert_eq!(holder(&[(None, yes, no), (None, no, yes)]), 1);
        assert_eq!(holder(&[(None, no, yes), (None, yes, yes)]), 1);
        assert_eq!(holder(&[(None, no, yes), (None, no, yes)]), 0);
        // The strip that had it last — silent now, and not the first.
        assert_eq!(holder(&[(None, no, yes), (Some(3), no, yes)]), 1);
        assert_eq!(holder(&[(Some(2), no, yes), (Some(3), no, yes)]), 1);
        assert_eq!(holder(&[(Some(3), no, yes), (Some(2), no, yes)]), 0);
        // The settings' word is the newest when they are loaded: before
        // the input the sound still runs under.
        assert_eq!(holder(&[(None, yes, yes), (Some(3), no, yes)]), 1);
        assert_eq!(holder(&[(Some(2), yes, yes), (Some(3), no, yes)]), 1);
        // Two alike: the one it sounds under, else the first.
        assert_eq!(holder(&[(Some(3), no, yes), (Some(3), yes, yes)]), 1);
        assert_eq!(holder(&[(Some(3), no, yes), (Some(3), no, yes)]), 0);
        // One input.
        assert_eq!(holder(&[(None, no, no)]), 0);
    }

    /// A show with a strip under BOTH inputs of a capture card — the first
    /// On by hand, the second Off and marked as the one that had the
    /// card's sound. The card's sound comes late, after the mixer has
    /// looked at the show opened: it comes under the marked strip, Off —
    /// not under the first in the scene's order, On. Of two strips that
    /// both say so, the one the sound is under keeps it. And the mark
    /// goes with the sound: the input that has it removed, the card is
    /// under the other's strip, which is the card's from then on — the
    /// input brought back by Undo, or a scene put in place, does not take
    /// the sound again.
    #[test]
    fn a_cards_sound_comes_to_the_strip_the_show_marked_whenever_it_comes() {
        use crate::engine::{CommandResult, EngineCommand};
        static GO: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        fn late(
            _: &crate::camera::CameraDeviceInfo,
            _: Option<crate::camera::CameraMode>,
            sink: &std::sync::Arc<crate::camera::Sink>,
            stop: &std::sync::atomic::AtomicBool,
            opened: &std::sync::mpsc::Sender<anyhow::Result<crate::camera::CameraMode>>,
        ) {
            let _ = opened.send(Ok(crate::camera::CameraMode {
                width: 64,
                height: 36,
                fps: 30,
            }));
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                if GO.load(std::sync::atomic::Ordering::Relaxed) {
                    sink.put_sound(&[0; 4], 2);
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        let Some(mut app) = headless_app() else {
            return;
        };
        if app.mixer.channels().len() < 2 {
            return;
        }
        app.camera_manager = crate::camera::CameraManager::with_devices(
            &[("decklink:1", "UltraStudio Recorder 3G (Blackmagic)")],
            late,
        );
        let camera = app.camera_manager.devices()[0].id;
        let add = |app: &mut VardaApp, ch: usize| {
            let channel = app.mixer.channels()[ch].uuid().to_string();
            match app.execute_command(EngineCommand::AddCameraDeck {
                channel_uuid: channel,
                camera_id: camera,
                mode: None,
                audio: None,
            }) {
                CommandResult::OkWithId { uuid } => uuid,
                other => panic!("expected a layer, got {other:?}"),
            }
        };
        let first = add(&mut app, 0);
        let second = add(&mut app, 1);
        let looks = |app: &mut VardaApp| {
            app.reconcile_cameras();
            app.update_audio_mix();
            std::thread::sleep(std::time::Duration::from_millis(10));
        };

        // The show's strips, each made as the mixer makes one.
        let mut scratch = crate::audio_mix::AudioEngine::new();
        scratch.sync_live(vec![crate::audio_mix::LiveSound {
            uuid: first.clone(),
            decks: vec![first.clone()],
            name: "card".into(),
            key: 1,
            feed: None,
            was: None,
        }]);
        let mut show = app.audio_mix.config().clone();
        let mut of_first = scratch.config().strips.iter().find(|s| s.uuid == first).expect("a strip").clone();
        of_first.sends = show.buses.iter().map(|bus| bus.uuid.clone()).collect();
        of_first.auto = false;
        of_first.muted = false;
        of_first.layers.clear();
        let mut of_second = of_first.clone();
        of_second.uuid.clone_from(&second);
        of_second.muted = true;
        of_second.layers = vec![second.clone()];
        show.strips.retain(|s| s.uuid != first && s.uuid != second);
        show.strips.extend([of_first, of_second]);
        app.audio_mix.load(show.clone());
        for _ in 0..5 {
            looks(&mut app);
        }
        let under = |app: &VardaApp| {
            (
                app.audio_mix.live_key(&first).is_some(),
                app.audio_mix.live_key(&second).is_some(),
            )
        };
        assert_eq!(under(&app), (false, false), "the mixer has looked, the card's sound not come yet");
        GO.store(true, std::sync::atomic::Ordering::Relaxed);
        let start = std::time::Instant::now();
        while under(&app) == (false, false) {
            assert!(start.elapsed() < std::time::Duration::from_secs(5), "its sound never came");
            looks(&mut app);
        }
        assert_eq!(under(&app), (false, true), "under the strip the show marked, late as it came");
        let of_it = |app: &VardaApp, layer: &String| {
            let strips = &app.audio_mix.config().strips;
            strips.iter().find(|s| s.uuid == *layer).expect("its strip").clone()
        };
        assert!(of_it(&app, &second).muted, "Off, as the show saved it");

        // The show's settings again, BOTH strips saying they have the
        // card's sound: it stays under the one it is under.
        show.strips.iter_mut().find(|s| s.uuid == first).unwrap().layers = vec![first.clone()];
        app.audio_mix.reload(show);
        looks(&mut app);
        assert_eq!(under(&app), (false, true), "of two that say so, the one its sound is under");

        // The input that has it removed: under the other's own strip, On
        // as that one was set, and that strip is the card's now.
        // (As the command bus does for a command that can be undone.)
        let before = app.history_snapshot_default();
        app.push_history(before);
        assert!(matches!(
            app.execute_command(EngineCommand::RemoveDeck { deck_uuid: second.clone() }),
            CommandResult::Ok
        ));
        // (Saved in that same batch, before the mixer has looked: the
        // strip the sound goes to says it has it, the one left does not.)
        let saved = app.sound_settings_to_save();
        let says = |layer: &String| {
            let mut of = saved.strips.iter().filter(|s| s.uuid == *layer);
            of.next().map(|s| s.layers.contains(layer))
        };
        assert_eq!(says(&first), Some(true), "the strip it goes to, marked");
        assert_ne!(says(&second), Some(true), "the strip of the input removed, not");
        looks(&mut app);
        assert_eq!(under(&app), (true, false));
        assert!(!of_it(&app, &first).muted, "its own strip, as it was set");
        assert!(app.audio_mix.card_strip_had(&first) > app.audio_mix.card_strip_had(&second), "had it last");
        // Brought back by Undo, the input does not take the sound again;
        // nor when a scene is put in place with no settings loaded.
        assert!(matches!(app.execute_command(EngineCommand::Undo), CommandResult::Ok));
        assert!(
            app.mixer.channels().iter().flat_map(|ch| &ch.decks).any(|slot| slot.deck.uuid() == second),
            "the input is back"
        );
        looks(&mut app);
        assert_eq!(under(&app), (true, false), "stays under the strip that is the card's");
        app.audio_mix.scene_replaced();
        looks(&mut app);
        assert_eq!(under(&app), (true, false), "a scene put in place: as the mixer has it");

        // The show's settings again, saying the OTHER input has the card's
        // sound — saved before the mixer has looked: the strip the sound
        // goes to is the one marked, as after the look.
        let mut says_the_other = app.audio_mix.config().clone();
        for strip in &mut says_the_other.strips {
            if strip.uuid == first {
                strip.layers.clear();
            } else if strip.uuid == second {
                strip.layers = vec![second.clone()];
            }
        }
        app.audio_mix.reload(says_the_other);
        let saved = app.sound_settings_to_save();
        let marked = |layer: &String| {
            let mut of = saved.strips.iter().filter(|s| s.uuid == *layer);
            of.next().map(|s| s.layers.contains(layer))
        };
        assert_eq!((marked(&first), marked(&second)), (Some(false), Some(true)), "saved as the look will have it");
        looks(&mut app);
        assert_eq!(under(&app), (false, true), "and so it is");
    }

    /// A capture card on two inputs. Another show's settings loaded — they
    /// have the card's strip under the OTHER input, Off by hand, and none
    /// under the one that has its sound here: the card's sound goes to the
    /// input the show saved its strip for, Off, as when that show is
    /// opened cold — not to the input that had it in the show before,
    /// under a new strip with Audio Auto. (A removed bus is cleaned from a
    /// strip held over a load as well.)
    #[test]
    fn a_show_opened_gives_a_cards_sound_to_the_input_it_saved_the_strip_for() {
        use crate::engine::{CommandResult, EngineCommand};
        fn sounding(
            _: &crate::camera::CameraDeviceInfo,
            _: Option<crate::camera::CameraMode>,
            sink: &std::sync::Arc<crate::camera::Sink>,
            stop: &std::sync::atomic::AtomicBool,
            opened: &std::sync::mpsc::Sender<anyhow::Result<crate::camera::CameraMode>>,
        ) {
            let _ = opened.send(Ok(crate::camera::CameraMode {
                width: 64,
                height: 36,
                fps: 30,
            }));
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                sink.put_sound(&[0; 4], 2);
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        let Some(mut app) = headless_app() else {
            return;
        };
        if app.mixer.channels().len() < 2 {
            return;
        }
        app.camera_manager = crate::camera::CameraManager::with_devices(
            &[("decklink:1", "UltraStudio Recorder 3G (Blackmagic)")],
            sounding,
        );
        let camera = app.camera_manager.devices()[0].id;
        let add = |app: &mut VardaApp, ch: usize| {
            let channel = app.mixer.channels()[ch].uuid().to_string();
            match app.execute_command(EngineCommand::AddCameraDeck {
                channel_uuid: channel,
                camera_id: camera,
                mode: None,
                audio: None,
            }) {
                CommandResult::OkWithId { uuid } => uuid,
                other => panic!("expected a layer, got {other:?}"),
            }
        };
        let first = add(&mut app, 0);
        let second = add(&mut app, 1);
        let start = std::time::Instant::now();
        while app.audio_mix.live_key(&first).is_none() {
            assert!(start.elapsed() < std::time::Duration::from_secs(5), "its sound never came");
            app.reconcile_cameras();
            app.update_audio_mix();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(app.audio_mix.live_key(&second).is_none(), "one strip for the card: the first input's");

        // Another show's settings: the strip under the second input, Off.
        let mut theirs = app.audio_mix.config().clone();
        let strip = theirs.strips.iter_mut().find(|s| s.uuid == first).expect("the card's strip");
        strip.uuid.clone_from(&second);
        strip.auto = false;
        strip.muted = true;
        app.audio_mix.load(theirs.clone());
        app.update_audio_mix();
        assert!(app.audio_mix.live_key(&second).is_some(), "its sound under the input the show saved it for");
        assert!(app.audio_mix.live_key(&first).is_none(), "and no longer under the one before");
        let strips = &app.audio_mix.config().strips;
        let of_it = strips.iter().find(|s| s.uuid == second).expect("the show's strip");
        assert!(of_it.muted && !of_it.auto, "Off, as the show saved it");
        assert!(!strips.iter().any(|s| s.uuid == first), "no new strip for the input before");

        // A show whose two inputs of the card BOTH have a strip — the first
        // On by hand, the second Off — and which says the card's sound was
        // under the second when it was saved: opened, the card's sound is
        // under the second, Off. Not under the first in the scene's order.
        let mut both = app.audio_mix.config().clone();
        let mut of_first = both.strips.iter().find(|s| s.uuid == second).expect("the card's strip").clone();
        of_first.uuid.clone_from(&first);
        of_first.muted = false;
        of_first.layers.clear();
        both.strips.push(of_first);
        both.strips.iter_mut().find(|s| s.uuid == second).unwrap().layers = vec![second.clone()];
        app.audio_mix.load(both);
        app.update_audio_mix();
        assert!(app.audio_mix.live_key(&second).is_some(), "under the input the show says has its sound");
        assert!(app.audio_mix.live_key(&first).is_none());
        // (Saved again, the show says so still — and keeps both strips.)
        let saved = app.sound_settings_to_save();
        let marks: Vec<(bool, bool)> = [&first, &second]
            .iter()
            .map(|layer| {
                let strip = saved.strips.iter().find(|s| s.uuid == **layer).expect("both strips kept");
                (strip.layers.contains(*layer), strip.muted)
            })
            .collect();
        assert_eq!(marks, vec![(false, false), (true, true)], "the second marked as the card's, each as it was set");
        let ours_again = saved.clone();
        app.audio_mix.reload(ours_again);
        app.update_audio_mix();

        // The show's OWN settings loaded again, the card's sound having
        // gone to the other input since they were saved — by hand On
        // there: the strip the show saved is the card's, Off, under the
        // input it was saved for. The one that came along is not carried
        // over it, nor saved in its place.
        let mut ours = theirs;
        let strip = ours.strips.iter_mut().find(|s| s.uuid == second).expect("the card's strip");
        strip.uuid.clone_from(&first);
        let mut came_along = app.audio_mix.config().clone();
        came_along.strips.iter_mut().find(|s| s.uuid == second).unwrap().muted = false;
        app.audio_mix.reload(came_along);
        app.update_audio_mix();
        assert!(!app.audio_mix.config().strips.iter().find(|s| s.uuid == second).unwrap().muted, "On, by hand");
        app.audio_mix.reload(ours);
        app.update_audio_mix();
        assert!(app.audio_mix.live_key(&first).is_some(), "its sound under the input the show saved it for");
        let strips = &app.audio_mix.config().strips;
        assert!(strips.iter().find(|s| s.uuid == first).is_some_and(|s| s.muted), "Off, as the show saved it");
        assert!(!strips.iter().any(|s| s.uuid == second), "the one that came along is gone");
        let saved = app.sound_settings_to_save();
        let own: Vec<(&str, bool)> = saved
            .strips
            .iter()
            // (Its own: not a copy written for an older Nida, which names
            // the strip it is a copy of.)
            .filter(|s| (s.uuid == first || s.uuid == second) && !s.layers.iter().any(|l| l.starts_with("live-")))
            .map(|s| (s.uuid.as_str(), s.muted))
            .collect();
        assert_eq!(own, vec![(first.as_str(), true)], "and saved so: the card's one strip, Off");

        // The show's settings as saved before strips said which has the
        // card's sound: its strip for the card, under the other input and
        // unmarked, comes before the one the running input carried over.
        let mut older = app.audio_mix.config().clone();
        let strip = older.strips.iter_mut().find(|s| s.uuid == first).expect("the card's strip");
        strip.uuid.clone_from(&second);
        strip.layers.clear();
        app.audio_mix.reload(older);
        app.update_audio_mix();
        assert!(app.audio_mix.live_key(&second).is_some(), "the show's strip, before one carried");
        assert!(app.audio_mix.live_key(&first).is_none());
    }

    /// A show where new live sound starts off, saved while a capture card
    /// in it is not connected — a black input waiting for it — and has no
    /// strip yet: what is saved for an older Nida has the card's strip all
    /// the same, off and without Audio Auto, so that the card's sound,
    /// there when the show is opened with it connected, does not start
    /// with Audio Auto. Two inputs of one such card are one card's; a card
    /// of another name is another.
    #[test]
    fn a_card_not_connected_is_saved_off_too_for_an_older_nida() {
        use crate::engine::{CommandResult, EngineCommand};
        let Some(mut app) = headless_app() else {
            return;
        };
        if app.mixer.channels().len() < 2 {
            return;
        }
        assert!(matches!(
            app.execute_command(EngineCommand::SetLiveSoundStartsOff { off: true }),
            CommandResult::Ok
        ));
        let waiting = |app: &mut VardaApp, ch: usize, name: &str| {
            let deck = crate::deck::Deck::new_from_camera(
                app.gpu_context(),
                crate::camera::UNBOUND_CAMERA,
                name,
                1920,
                1080,
                64,
                36,
            )
            .expect("a layer");
            let uuid = deck.uuid().to_string();
            app.mixer.channel_mut(ch).expect("the channel").add_deck(deck);
            uuid
        };
        let first = waiting(&mut app, 0, "UltraStudio");
        let again = waiting(&mut app, 1, "UltraStudio");
        let other = waiting(&mut app, 1, "DeckLink");
        // (The first two are one device; the third is another.)
        for (ch, device) in [(0, "one"), (1, "one"), (1, "another")] {
            let channel = app.mixer.channel_mut(ch).expect("the channel");
            let slot = channel.decks.iter_mut().find(|slot| slot.deck.camera_device.is_none()).expect("a waiting input");
            slot.deck.camera_device = Some(device.to_string());
        }
        let saved = app.sound_settings_to_save();
        let of = |layer: &str| saved.strips.iter().find(|s| s.uuid == layer).cloned();
        for (card, layer) in [("the card", &first), ("another card", &other)] {
            let strip = of(layer).unwrap_or_else(|| panic!("{card}: a strip for that Nida"));
            assert!(strip.muted && !strip.auto, "{card}: off, without Audio Auto");
            assert_eq!(strip.layers, vec![layer.clone()], "{card}: its own strip, marked as the card's");
        }
        let copy = of(&again).expect("the card's other input: a copy of its strip");
        assert!(copy.muted && !copy.auto, "as the card's");
        assert!(
            copy.layers.iter().any(|of| of.starts_with("live-")),
            "one card's two inputs: a copy of the first's, not a strip of its own ({:?})",
            copy.layers
        );

        // Two cards of one model, each its own device, not connected: one
        // On by hand, the other without a strip. They are two cards: the
        // other gets its own off strip, not a copy of the first's On.
        let Some(mut app) = headless_app() else {
            return;
        };
        assert!(matches!(
            app.execute_command(EngineCommand::SetLiveSoundStartsOff { off: true }),
            CommandResult::Ok
        ));
        let with_a_strip = waiting(&mut app, 0, "UltraStudio");
        let without = waiting(&mut app, 1, "UltraStudio");
        for (ch, device) in [(0, "serial-1"), (1, "serial-2")] {
            let channel = app.mixer.channel_mut(ch).expect("the channel");
            channel.decks[0].deck.camera_device = Some(device.to_string());
        }
        let mut settings = app.audio_mix.config().clone();
        let mut on = saved.strips.iter().find(|s| s.uuid == first).expect("a strip to copy").clone();
        on.uuid.clone_from(&with_a_strip);
        on.muted = false;
        settings.strips.push(on);
        app.audio_mix.reload(settings);
        let saved = app.sound_settings_to_save();
        let of = |layer: &str| saved.strips.iter().find(|s| s.uuid == layer).cloned();
        assert!(of(&with_a_strip).is_some_and(|s| !s.muted), "the one card: On, as set");
        let others = of(&without).expect("the other card: its own off strip");
        assert!(others.muted && !others.auto, "off — the show's start for new live sound");
        assert_eq!(others.layers, vec![without.clone()], "its own, not a copy of the first's");
    }

    /// A sound input whose device is not open has it opened on a thread of
    /// its own, and the capture taken at a frame once it has opened.
    #[test]
    fn a_sound_inputs_device_opened_on_its_own_thread_is_taken_at_a_frame() {
        let Some(mut app) = headless_app() else {
            return;
        };
        app.audio_manager = crate::audio::AudioManager::listing(&["Mic (test)"]);
        app.audio_manager.open_without_devices_for_test();
        app.audio_mix.add_input("Lectern", "Mic (test)", 0, 1);
        let asked = std::time::Instant::now();
        app.update_audio_mix();
        while !app.audio_manager.active_source_ids().contains(&0) {
            assert!(
                asked.elapsed() < std::time::Duration::from_secs(5),
                "never taken"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
            app.update_audio_mix();
        }
    }

    /// The devices changed: listed again half a second on, and the listing
    /// taken as it comes, numbered as before.
    #[test]
    fn sound_inputs_are_listed_again_as_devices_change() {
        let Some(mut app) = headless_app() else {
            return;
        };
        crate::audio::device_watch::note_change_for_tests();
        app.relist_audio_inputs();
        assert!(app.audio_rescan_due.is_some(), "due half a second on");
        assert!(
            !app.audio_manager.changed_for_tests(),
            "silent captures wait for the new listing"
        );
        assert!(app.audio_inputs_rescan.is_none(), "not at once");
        // The listing, as a thread sends it.
        let (tx, rx) = std::sync::mpsc::channel();
        let known: Vec<crate::audio::AudioDeviceInfo> = app.audio_manager.devices().to_vec();
        let mut devices = known.clone();
        devices.insert(
            0,
            crate::audio::AudioDeviceInfo {
                id: 0,
                name: "USB Capture HDMI (test)".into(),
            },
        );
        for (at, device) in devices.iter_mut().enumerate() {
            device.id = u32::try_from(at).expect("a few devices");
        }
        tx.send((devices, None)).expect("sent");
        app.audio_rescan_due = None;
        app.audio_inputs_rescan = Some(rx);
        app.relist_audio_inputs();
        assert!(app.audio_inputs_rescan.is_none(), "taken");
        assert!(
            app.audio_manager.changed_for_tests(),
            "silent captures may be opened again"
        );
        let now = app.audio_manager.devices();
        assert!(now.iter().any(|d| d.name == "USB Capture HDMI (test)"));
        for device in &known {
            assert!(
                now.iter()
                    .any(|d| d.name == device.name && d.id == device.id),
                "{} kept its number",
                device.name
            );
        }
    }
}
