//! Deck preview-texture registration and background deck-load bookkeeping.
//!
//! egui texture handles are a presentation concern the engine never touches, so
//! the deck -> `TextureId` map lives on the delivery side — see
//! `/spec/app-presentation-boundary.md`.

use super::GpuContext;
use crate::app::render::DeckLoadToken;

/// Register a single deck's preview texture, keyed by its UUID.
///
/// Lives here, not on `VardaApp`, because egui texture handles are a
/// presentation concern the engine never touches — see
/// `/spec/app-presentation-boundary.md`.
pub(super) fn register_deck_preview_texture(
    egui_renderer: &mut egui_wgpu::Renderer,
    context: &GpuContext,
    mixer: &crate::mixer::Mixer,
    deck_uuid: &str,
    deck_preview_textures: &mut std::collections::HashMap<String, egui::TextureId>,
) {
    let Some((ch_idx, deck_idx)) = mixer.find_deck_by_uuid(deck_uuid) else {
        log::warn!("No deck {deck_uuid} to register a preview texture for");
        return;
    };
    if let Some(slot) = mixer
        .channels()
        .get(ch_idx)
        .and_then(|ch| ch.decks.get(deck_idx))
    {
        let texture_id = egui_renderer.register_native_texture(
            &context.device,
            &slot.deck.texture_view,
            wgpu::FilterMode::Linear,
        );
        deck_preview_textures.insert(deck_uuid.to_string(), texture_id);
    }
}

/// Apply the egui texture post-step for a frame's `apply_engine_actions`
/// outcomes: register a preview for each newly-created deck. Reorder and
/// removal need no repair pass — the map is UUID-keyed, so positions shifting
/// cannot invalidate an entry.
pub(super) fn apply_deck_texture_outcomes(
    outcomes: &[crate::engine::CommandOutcome],
    egui_renderer: &mut egui_wgpu::Renderer,
    context: &GpuContext,
    mixer: &crate::mixer::Mixer,
    deck_preview_textures: &mut std::collections::HashMap<String, egui::TextureId>,
) {
    for outcome in outcomes {
        if let crate::engine::CommandOutcome::DecksCreated { uuids } = outcome {
            for uuid in uuids {
                register_deck_preview_texture(
                    egui_renderer,
                    context,
                    mixer,
                    uuid,
                    deck_preview_textures,
                );
            }
        }
    }
}

/// What each dropped file loads as, in the order given: a picture, a clip (a
/// sound file is a clip with a clear picture) or a shader. Anything that is
/// not an image, video or shader is reported and left out; so is a shader
/// that does not parse.
fn deck_files(
    varda: &mut crate::app::VardaApp,
    paths: Vec<std::path::PathBuf>,
) -> Vec<(std::path::PathBuf, crate::app::render::DeckFile)> {
    use crate::app::render::DeckFile;
    use crate::deck::media::MediaKind;
    let mut files = Vec::new();
    let mut skipped = Vec::new();
    for path in paths {
        let name = path.file_name().map_or_else(
            || path.display().to_string(),
            |n| n.to_string_lossy().into_owned(),
        );
        let file = match MediaKind::of(&path) {
            Some(MediaKind::Image) => DeckFile::Image(path.clone()),
            Some(MediaKind::Video | MediaKind::Audio) => DeckFile::Video(path.clone()),
            Some(MediaKind::Shader) => match crate::isf::ISFShader::from_file(&path) {
                Ok(shader) => DeckFile::Shader(Box::new(shader)),
                Err(e) => {
                    varda.notify_error(format!("'{name}' is not a usable ISF shader: {e}"));
                    continue;
                }
            },
            None => {
                skipped.push(name);
                continue;
            }
        };
        files.push((path, file));
    }
    if !skipped.is_empty() {
        varda.notify_error(format!(
            "Not added (not an image, video or shader): {}",
            skipped.join(", ")
        ));
    }
    files
}

/// Start loading files dropped in from Finder as decks in one channel, in the
/// order given: before the deck `place` names (or at the end), or behind
/// its layers. See `deck_files` for what is left out.
pub(super) fn add_dropped_files(
    varda: &mut crate::app::VardaApp,
    targets: &mut DeckLoadTargets,
    sender: &std::sync::mpsc::Sender<crate::app::render::DeckLoadResult>,
    pending: &std::sync::Arc<std::sync::atomic::AtomicUsize>,
    place: &crate::usecases::ui::DeckPlace,
    paths: Vec<std::path::PathBuf>,
) {
    let channel_uuid = place.channel_uuid.as_str();

    if varda
        .mixer_ref()
        .find_channel_by_uuid(channel_uuid)
        .is_none()
    {
        log::warn!(
            "Dropping {} dropped file(s): channel {channel_uuid} no longer exists",
            paths.len()
        );
        return;
    }
    // Loaded last first, so they keep their order in the lists, which show
    // the front first: every file before the same deck — B before X, then A
    // before X, is B, A, X, listed X, A, B — or behind the layers, each
    // after those of the batch there before it — B, then A after it, is B,
    // A, X, the same.
    let spot = if place.back {
        Spot::Back(targets.batch())
    } else {
        Spot::Before(place.before_deck_uuid.clone())
    };
    let mut files: Vec<_> = deck_files(varda, paths)
        .into_iter()
        .map(|(_, file)| (targets.record_spot(channel_uuid.to_string(), spot.clone()), file))
        .collect();
    files.reverse();
    let size = (varda.render_width(), varda.render_height());
    crate::app::VardaApp::spawn_ordered_deck_loads(
        sender,
        varda.gpu_context(),
        pending,
        size,
        files,
    );
}

/// Start loading files dropped where no channel is: an input each, at the
/// end of the row and named after its file, as Add Input makes them, in the
/// order dropped. The frame's one undo takes them all away (see
/// `UIActions::has_undoable_action`); an input whose file does not open
/// goes with it (see `remove_if_empty`). See `deck_files` for what is left
/// out — it makes no input.
pub(super) fn add_dropped_files_as_inputs(
    varda: &mut crate::app::VardaApp,
    targets: &mut DeckLoadTargets,
    awaiting: &mut std::collections::HashSet<String>,
    sender: &std::sync::mpsc::Sender<crate::app::render::DeckLoadResult>,
    pending: &std::sync::Arc<std::sync::atomic::AtomicUsize>,
    paths: Vec<std::path::PathBuf>,
) {
    let files = deck_files(varda, paths)
        .into_iter()
        .filter_map(|(path, file)| {
            let uuid = new_input_for(varda, &path)?;
            awaiting.insert(uuid.clone());
            Some((targets.record(uuid), file))
        })
        .collect();
    let size = (varda.render_width(), varda.render_height());
    crate::app::VardaApp::spawn_ordered_deck_loads(
        sender,
        varda.gpu_context(),
        pending,
        size,
        files,
    );
}

/// A new input at the end of the row for a file about to load, named after
/// it. `None` if no channel could be made.
pub(super) fn new_input_for(
    varda: &mut crate::app::VardaApp,
    path: &std::path::Path,
) -> Option<String> {
    use crate::engine::{CommandResult, EngineCommand};
    let CommandResult::OkWithId { uuid } = varda.execute_command(EngineCommand::AddChannel) else {
        log::warn!("No input made for '{}'", path.display());
        return None;
    };
    if let Some(name) = path.file_stem().map(|n| n.to_string_lossy().into_owned()) {
        let _ = varda.cmd_rename_channel(&uuid, &name);
    }
    Some(uuid)
}

/// Take away an input made for a file that did not open, unless something
/// was put in it meanwhile.
pub(super) fn remove_if_empty(varda: &mut crate::app::VardaApp, channel_uuid: &str) {
    let empty = varda
        .mixer_ref()
        .find_channel_by_uuid(channel_uuid)
        .and_then(|idx| varda.mixer_ref().channels().get(idx))
        .is_some_and(|ch| ch.decks.is_empty());
    if empty {
        let _ = varda.execute_command(crate::engine::EngineCommand::RemoveChannel {
            channel_uuid: channel_uuid.to_string(),
        });
    }
}

/// Where a background load's deck goes in its channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Spot {
    /// Before this deck, if it is still in the channel when the load lands;
    /// else — or `None` — at the end, in front of them all.
    Before(Option<String>),
    /// Behind the channel's layers as they are when it lands — what it
    /// shows, on air perhaps, stays — after those of its batch (by number)
    /// landed there before it.
    Back(u64),
}

/// Target channel of each in-flight background deck load, keyed by the token
/// handed to `spawn_deck_loads` and echoed back in `DeckLoadResult::token`.
///
/// A decode or shader compile can outlive the channel it was aimed at, so the
/// target is stored as a UUID and resolved when the load lands, never at spawn.
/// See [`/spec/api-addressing.md`].
#[derive(Default)]
pub(super) struct DeckLoadTargets {
    by_token: std::collections::HashMap<DeckLoadToken, (String, Spot)>,
    next_token: usize,
    /// Of each batch landing at the back, the decks landed so far.
    landed: std::collections::HashMap<u64, Vec<String>>,
    next_batch: u64,
}

impl DeckLoadTargets {
    /// Forget the loads on their way: what they bring is for the show as it
    /// was, and is let go as it arrives. Their tokens are not given again.
    pub(super) fn forget(&mut self) {
        self.by_token.clear();
        self.landed.clear();
    }

    /// Record a load's target channel, at the end, and return the token that
    /// carries it back.
    pub(super) fn record(&mut self, channel_uuid: String) -> DeckLoadToken {
        self.record_before(channel_uuid, None)
    }

    /// Record a load's target: a channel, and the deck in it the new deck goes
    /// before (`None` for the end). Also by UUID: the deck named may move, or
    /// go, while the load runs.
    pub(super) fn record_before(
        &mut self,
        channel_uuid: String,
        before_deck_uuid: Option<String>,
    ) -> DeckLoadToken {
        self.record_spot(channel_uuid, Spot::Before(before_deck_uuid))
    }

    /// A new batch of loads landing at the back of a channel together.
    pub(super) fn batch(&mut self) -> u64 {
        self.next_batch += 1;
        self.next_batch
    }

    /// Record a load's target: a channel, at `spot` in it.
    pub(super) fn record_spot(&mut self, channel_uuid: String, spot: Spot) -> DeckLoadToken {
        let token = DeckLoadToken(self.next_token);
        self.next_token += 1;
        self.by_token.insert(token, (channel_uuid, spot));
        token
    }

    /// Claim a completed load's target channel and its spot there. `None`
    /// means the token was never issued or has already been claimed.
    pub(super) fn claim(&mut self, token: DeckLoadToken) -> Option<(String, Spot)> {
        self.by_token.remove(&token)
    }

    /// Where the deck `landing` goes among a channel's decks (`decks`, by
    /// UUID, back first) for `spot`. At the back: after those of its batch
    /// landed before it that are still the rearmost — one taken away or
    /// moved meanwhile, it goes behind the rest of the channel's layers all
    /// the same.
    pub(super) fn landing(&mut self, spot: &Spot, decks: &[&str], landing: &str) -> usize {
        match spot {
            Spot::Before(before) => before
                .as_deref()
                .and_then(|before| decks.iter().position(|d| *d == before))
                .unwrap_or(decks.len()),
            Spot::Back(batch) => {
                let landed = self.landed.entry(*batch).or_default();
                let at = decks
                    .iter()
                    .take_while(|d| landed.iter().any(|l| l == *d))
                    .count();
                landed.push(landing.to_string());
                if !self.by_token.values().any(|(_, s)| s == spot) {
                    // Its batch's last: nothing more lands after it.
                    self.landed.remove(batch);
                }
                at
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── DeckLoadTargets ─────────────────────────────────────────────
    //
    // Tokens carry a background load's *target channel UUID* rather than an
    // index, because a decode or shader compile can outlive the channel it was
    // aimed at. These pin the issue/claim contract.

    #[test]
    fn deck_load_tokens_are_unique_and_round_trip_their_channel() {
        let mut targets = DeckLoadTargets::default();
        let first = targets.record("ch-aaa".to_string());
        let second = targets.record("ch-bbb".to_string());
        assert_ne!(first, second, "each load gets a distinct token");
        assert_eq!(targets.claim(first), Some(("ch-aaa".to_string(), Spot::Before(None))));
        assert_eq!(targets.claim(second), Some(("ch-bbb".to_string(), Spot::Before(None))));
    }

    /// Loads on their way forgotten — the show they were for is no longer
    /// the one open: none is claimed after, nothing is kept of a batch half
    /// landed, and a token given after is not one given before.
    #[test]
    fn loads_forgotten_leave_nothing_of_their_batch() {
        let mut targets = DeckLoadTargets::default();
        let batch = targets.batch();
        let (first, second) = (
            targets.record_spot("ch".into(), Spot::Back(batch)),
            targets.record_spot("ch".into(), Spot::Back(batch)),
        );
        let (_, spot) = targets.claim(first).expect("recorded");
        assert_eq!(targets.landing(&spot, &["live"], "new0"), 0);
        assert!(!targets.landed.is_empty(), "its batch half landed");

        targets.forget();
        assert!(targets.claim(second).is_none());
        assert!(targets.by_token.is_empty());
        assert!(targets.landed.is_empty());
        let after = targets.record("ch".into());
        assert!(after != first && after != second, "{after:?}");
    }

    /// A token is single-use: claiming twice must not resurrect a stale target.
    #[test]
    fn deck_load_token_cannot_be_claimed_twice() {
        let mut targets = DeckLoadTargets::default();
        let token = targets.record("ch-aaa".to_string());
        assert_eq!(targets.claim(token), Some(("ch-aaa".to_string(), Spot::Before(None))));
        assert_eq!(targets.claim(token), None, "second claim yields nothing");
    }

    #[test]
    fn unissued_deck_load_token_claims_nothing() {
        let mut targets = DeckLoadTargets::default();
        assert_eq!(targets.claim(DeckLoadToken(42)), None);
    }

    /// Claiming out of order must not disturb the other in-flight loads.
    #[test]
    fn deck_load_targets_are_independent() {
        let mut targets = DeckLoadTargets::default();
        let a = targets.record("ch-aaa".to_string());
        let b = targets.record("ch-bbb".to_string());
        let c = targets.record("ch-ccc".to_string());
        assert_eq!(targets.claim(b), Some(("ch-bbb".to_string(), Spot::Before(None))));
        assert_eq!(targets.claim(c), Some(("ch-ccc".to_string(), Spot::Before(None))));
        assert_eq!(targets.claim(a), Some(("ch-aaa".to_string(), Spot::Before(None))));
    }

    /// Loads landing behind a channel's layers go there as the channel is
    /// when each lands — its rearmost deck taken away meanwhile or not —
    /// each after those of its batch landed before it, so a batch loaded
    /// last first keeps its order down the lists; never in front of the
    /// layer on air. One that did not load leaves no gap. A deck to go
    /// before goes there while that deck is in the channel, else last.
    #[test]
    fn loads_land_behind_a_channels_layers_as_it_is_when_they_land() {
        let mut targets = DeckLoadTargets::default();
        let batch = targets.batch();
        let tokens: Vec<_> = (0..3)
            .map(|_| targets.record_spot("ch".into(), Spot::Back(batch)))
            .collect();
        // [rear, live] when dropped; the rear layer taken away before any
        // landed.
        let mut decks: Vec<String> = vec!["live".into()];
        for (i, token) in tokens.into_iter().enumerate() {
            let (channel, spot) = targets.claim(token).expect("recorded");
            assert_eq!(channel, "ch");
            if i == 1 {
                // This one did not load: not landed.
                continue;
            }
            let name = format!("new{i}");
            let at = targets.landing(
                &spot,
                &decks.iter().map(String::as_str).collect::<Vec<_>>(),
                &name,
            );
            decks.insert(at, name);
        }
        assert_eq!(decks, ["new0", "new2", "live"], "behind the layer on air, in order");
        assert!(targets.landed.is_empty(), "its batch done");

        // An earlier arrival taken away, or moved in front, before the next
        // lands: the next still goes behind the layer on air.
        for after in [vec!["live"], vec!["live", "b"]] {
            let batch = targets.batch();
            let (b, a) = (
                targets.record_spot("ch".into(), Spot::Back(batch)),
                targets.record_spot("ch".into(), Spot::Back(batch)),
            );
            let (_, spot) = targets.claim(b).unwrap();
            assert_eq!(targets.landing(&spot, &["live"], "b"), 0);
            let (_, spot) = targets.claim(a).unwrap();
            assert_eq!(targets.landing(&spot, &after, "a"), 0, "{after:?}");
        }

        let before = Spot::Before(Some("live".into()));
        assert_eq!(targets.landing(&before, &["a", "live"], "x"), 1);
        assert_eq!(targets.landing(&before, &["a", "b"], "x"), 2, "gone: last");
        assert_eq!(targets.landing(&Spot::Before(None), &["a", "b"], "x"), 2);
    }

    /// Files dropped together go before the same deck, the last loaded
    /// first: each in front of those loaded before it, the first dropped is
    /// the front one, at the top of the lists — in the order dropped.
    #[test]
    fn dropped_files_load_last_first() {
        let Ok(gpu) = crate::renderer::context::GpuContext::new_headless() else {
            return;
        };
        let Ok(mut app) = crate::app::VardaApp::new(gpu, &crate::testing::headless_config()) else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let paths: Vec<std::path::PathBuf> = ["a", "b", "c"]
            .iter()
            .map(|name| {
                let path = dir.path().join(format!("{name}.png"));
                image::RgbaImage::from_pixel(8, 8, image::Rgba([0, 0, 0, 255]))
                    .save(&path)
                    .unwrap();
                path
            })
            .collect();
        let channel_uuid = app.mixer_ref().channels()[0].uuid().to_string();
        let mut targets = DeckLoadTargets::default();
        let (tx, rx) = std::sync::mpsc::channel();
        let pending = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let place = crate::usecases::ui::DeckPlace {
            channel_uuid,
            before_deck_uuid: None,
            back: false,
        };
        add_dropped_files(&mut app, &mut targets, &tx, &pending, &place, paths);
        let names: Vec<String> = (0..3)
            .map(|_| {
                rx.recv_timeout(std::time::Duration::from_secs(30))
                    .expect("every file loads")
                    .name
            })
            .collect();
        assert_eq!(names, ["c.png", "b.png", "a.png"]);
    }

    /// Files dropped where no channel is: an input each, named after its
    /// file, in the order dropped, each file loading into its own; a file
    /// Nida cannot use makes none.
    #[test]
    fn files_dropped_on_nothing_load_into_an_input_each() {
        let Ok(gpu) = crate::renderer::context::GpuContext::new_headless() else {
            return;
        };
        let Ok(mut app) = crate::app::VardaApp::new(gpu, &crate::testing::headless_config()) else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let mut paths: Vec<std::path::PathBuf> = ["slide 1", "slide 2"]
            .iter()
            .map(|name| {
                let path = dir.path().join(format!("{name}.png"));
                image::RgbaImage::from_pixel(8, 8, image::Rgba([0, 0, 0, 255]))
                    .save(&path)
                    .unwrap();
                path
            })
            .collect();
        let notes = dir.path().join("notes.txt");
        std::fs::write(&notes, "not a picture").unwrap();
        paths.insert(1, notes);
        let before = app.mixer_ref().channels().len();
        let mut targets = DeckLoadTargets::default();
        let mut awaiting = std::collections::HashSet::new();
        let (tx, rx) = std::sync::mpsc::channel();
        let pending = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        add_dropped_files_as_inputs(&mut app, &mut targets, &mut awaiting, &tx, &pending, paths);
        let made: Vec<(String, String)> = app.mixer_ref().channels()[before..]
            .iter()
            .map(|ch| (ch.uuid().to_string(), ch.name.clone()))
            .collect();
        let names: Vec<&str> = made.iter().map(|(_, name)| name.as_str()).collect();
        assert_eq!(names, ["slide 1", "slide 2"]);
        assert_eq!(awaiting.len(), 2, "each goes if its file does not open");
        for (uuid, _) in &made {
            let result = rx
                .recv_timeout(std::time::Duration::from_secs(30))
                .expect("every file loads");
            let (target, before_deck) = targets.claim(result.token).expect("recorded");
            assert_eq!((&target, before_deck), (uuid, Spot::Before(None)), "{}", result.name);
        }
    }
}
