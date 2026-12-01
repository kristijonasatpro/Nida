//! Unit tests for channel compositing, blend modes, and effect chains.

use super::*;

// ── BlendMode tests ──────────────────────────────────────────────

#[test]
fn blend_mode_default_is_normal() {
    assert_eq!(BlendMode::default(), BlendMode::Normal);
}

#[test]
fn blend_mode_all_variants_have_index() {
    // Verify to_index doesn't panic for any variant
    for mode in BlendMode::all() {
        let _ = mode.to_index();
    }
}

#[test]
fn blend_mode_debug() {
    assert!(format!("{:?}", BlendMode::Add).contains("Add"));
}

// ── DurationSpec tests ───────────────────────────────────────────

#[test]
fn duration_spec_seconds() {
    let d = DurationSpec::Seconds(5.0);
    assert!((d.to_seconds(None) - 5.0).abs() < 1e-5);
    assert!((d.to_seconds(Some(120.0)) - 5.0).abs() < 1e-5);
    assert!((d.value() - 5.0).abs() < 1e-5);
    assert!(!d.is_beats());
}

#[test]
fn duration_spec_beats_with_bpm() {
    let d = DurationSpec::Beats(4.0);
    // 4 beats at 120 BPM = 4 * 60/120 = 2 seconds
    assert!((d.to_seconds(Some(120.0)) - 2.0).abs() < 1e-5);
    assert!(d.is_beats());
    assert!((d.value() - 4.0).abs() < 1e-5);
}

#[test]
fn duration_spec_beats_no_bpm_defaults_120() {
    let d = DurationSpec::Beats(4.0);
    // Falls back to 120 BPM → 4 * 60/120 = 2.0
    assert!((d.to_seconds(None) - 2.0).abs() < 1e-5);
}

#[test]
fn duration_spec_beats_different_bpm() {
    let d = DurationSpec::Beats(1.0);
    // 1 beat at 60 BPM = 1 second
    assert!((d.to_seconds(Some(60.0)) - 1.0).abs() < 1e-5);
    // 1 beat at 180 BPM = 60/180 = 0.333s
    assert!((d.to_seconds(Some(180.0)) - 0.333).abs() < 0.01);
}

#[test]
fn duration_spec_minutes() {
    let d = DurationSpec::Minutes(2.0);
    assert!((d.to_seconds(None) - 120.0).abs() < 1e-5);
    assert!((d.value() - 2.0).abs() < 1e-5);
    assert!(!d.is_beats());
    assert_eq!(d.unit(), DurationUnit::Minutes);
}

#[test]
fn duration_spec_hours() {
    let d = DurationSpec::Hours(1.5);
    assert!((d.to_seconds(None) - 5400.0).abs() < 1e-5);
    assert!((d.value() - 1.5).abs() < 1e-5);
    assert!(!d.is_beats());
    assert_eq!(d.unit(), DurationUnit::Hours);
}

#[test]
fn duration_unit_cycle() {
    assert_eq!(DurationUnit::Seconds.next(), DurationUnit::Minutes);
    assert_eq!(DurationUnit::Minutes.next(), DurationUnit::Hours);
    assert_eq!(DurationUnit::Hours.next(), DurationUnit::Beats);
    assert_eq!(DurationUnit::Beats.next(), DurationUnit::Seconds);
}

#[test]
fn duration_unit_labels() {
    assert_eq!(DurationUnit::Seconds.label(), "s");
    assert_eq!(DurationUnit::Minutes.label(), "m");
    assert_eq!(DurationUnit::Hours.label(), "h");
    assert_eq!(DurationUnit::Beats.label(), "b");
}

#[test]
fn duration_spec_from_value_unit() {
    let d = DurationSpec::from_value_unit(5.0, DurationUnit::Minutes);
    assert!(matches!(d, DurationSpec::Minutes(v) if (v - 5.0).abs() < 1e-5));
    let d = DurationSpec::from_value_unit(2.0, DurationUnit::Hours);
    assert!(matches!(d, DurationSpec::Hours(v) if (v - 2.0).abs() < 1e-5));
}

// ── DeckAutoTransition tests ─────────────────────────────────────

#[test]
fn deck_auto_transition_defaults() {
    let at = DeckAutoTransition::new();
    assert!(!at.enabled);
    assert_eq!(at.trigger, TransitionTrigger::Timer);
    assert_eq!(at.phase, DeckTransitionPhase::Inactive);
    assert!(at.transition_shader_name.is_none());
}

#[test]
fn deck_auto_transition_play_duration_is_beats() {
    let at = DeckAutoTransition::new();
    assert!(at.play_duration.is_beats());
}

#[test]
fn deck_auto_transition_transition_duration_is_seconds() {
    let at = DeckAutoTransition::new();
    assert!(!at.transition_duration.is_beats());
}

// ── DeckTransitionPhase tests ────────────────────────────────────

#[test]
fn deck_transition_phase_equality() {
    assert_eq!(DeckTransitionPhase::Inactive, DeckTransitionPhase::Inactive);
    assert_eq!(DeckTransitionPhase::Done, DeckTransitionPhase::Done);
    assert_ne!(DeckTransitionPhase::Inactive, DeckTransitionPhase::Done);
}

#[test]
fn deck_transition_phase_playing() {
    let phase = DeckTransitionPhase::Playing { elapsed: 1.5 };
    match phase {
        DeckTransitionPhase::Playing { elapsed } => {
            assert!((elapsed - 1.5).abs() < 1e-5);
        }
        _ => panic!("Wrong phase"),
    }
}

#[test]
fn deck_transition_phase_transitioning() {
    let phase = DeckTransitionPhase::Transitioning { progress: 0.75 };
    match phase {
        DeckTransitionPhase::Transitioning { progress } => {
            assert!((progress - 0.75).abs() < 1e-5);
        }
        _ => panic!("Wrong phase"),
    }
}

// ── TransitionTrigger tests ──────────────────────────────────────

#[test]
fn transition_trigger_equality() {
    assert_eq!(TransitionTrigger::Timer, TransitionTrigger::Timer);
    assert_eq!(TransitionTrigger::ClipEnd, TransitionTrigger::ClipEnd);
    assert_ne!(TransitionTrigger::Timer, TransitionTrigger::ClipEnd);
}

// ── Deck slot management tests (DnD data model) ─────────────────
//
// These test the Channel-level operations that back drag-and-drop
// actions: add_deck, remove_deck, remove_deck_slot, add_deck_slot.
// They require a headless GPU to construct real Channel + Deck instances.

use crate::renderer::GpuContext;

fn headless_gpu() -> GpuContext {
    GpuContext::new_headless().expect("headless GPU required for tests")
}

fn test_channel(gpu: &GpuContext, name: &str) -> Channel {
    Channel::new(name.to_string(), gpu, 64, 64).expect("channel creation")
}

fn add_solid_deck(ch: &mut Channel, gpu: &GpuContext, color: [f32; 4]) {
    let deck = crate::deck::Deck::new_solid_color(gpu, color, 64, 64).expect("solid color deck");
    ch.add_deck(deck);
}

#[test]
fn add_deck_increases_count() {
    let gpu = headless_gpu();
    let mut ch = test_channel(&gpu, "Test");
    assert_eq!(ch.deck_count(), 0);
    add_solid_deck(&mut ch, &gpu, [1.0, 0.0, 0.0, 1.0]);
    assert_eq!(ch.deck_count(), 1);
    add_solid_deck(&mut ch, &gpu, [0.0, 1.0, 0.0, 1.0]);
    assert_eq!(ch.deck_count(), 2);
}

#[test]
fn remove_deck_returns_deck_and_shrinks() {
    let gpu = headless_gpu();
    let mut ch = test_channel(&gpu, "Test");
    add_solid_deck(&mut ch, &gpu, [1.0, 0.0, 0.0, 1.0]);
    add_solid_deck(&mut ch, &gpu, [0.0, 1.0, 0.0, 1.0]);
    assert_eq!(ch.deck_count(), 2);
    let removed = ch.remove_deck(0);
    assert!(removed.is_some());
    assert_eq!(ch.deck_count(), 1);
}

#[test]
fn remove_deck_out_of_bounds_returns_none() {
    let gpu = headless_gpu();
    let mut ch = test_channel(&gpu, "Test");
    assert!(ch.remove_deck(0).is_none());
    assert!(ch.remove_deck(99).is_none());
}

#[test]
fn remove_deck_slot_preserves_properties() {
    let gpu = headless_gpu();
    let mut ch = test_channel(&gpu, "Test");
    add_solid_deck(&mut ch, &gpu, [1.0, 0.0, 0.0, 1.0]);
    ch.decks[0].opacity = 0.42;
    ch.decks[0].blend_mode = BlendMode::Add;
    ch.decks[0].solo = true;

    let slot = ch.remove_deck_slot(0).expect("slot exists");
    assert!((slot.opacity - 0.42).abs() < 1e-5);
    assert_eq!(slot.blend_mode, BlendMode::Add);
    assert!(slot.solo);
    assert_eq!(ch.deck_count(), 0);
}

#[test]
fn add_deck_slot_appends_and_returns_index() {
    let gpu = headless_gpu();
    let mut ch = test_channel(&gpu, "Test");
    add_solid_deck(&mut ch, &gpu, [1.0, 0.0, 0.0, 1.0]);

    let slot = ch.remove_deck_slot(0).unwrap();
    let idx = ch.add_deck_slot(slot);
    assert_eq!(idx, 0); // only slot
    assert_eq!(ch.deck_count(), 1);
}

#[test]
fn move_deck_between_channels_preserves_data() {
    let gpu = headless_gpu();
    let mut src = test_channel(&gpu, "Src");
    let mut dst = test_channel(&gpu, "Dst");

    // Add two decks to src
    add_solid_deck(&mut src, &gpu, [1.0, 0.0, 0.0, 1.0]); // Red
    add_solid_deck(&mut src, &gpu, [0.0, 1.0, 0.0, 1.0]); // Green
    src.decks[0].opacity = 0.5;
    src.decks[1].opacity = 0.75;

    // Move deck 0 (red) from src to dst
    let slot = src.remove_deck_slot(0).unwrap();
    let new_idx = dst.add_deck_slot(slot);

    assert_eq!(src.deck_count(), 1);
    assert_eq!(dst.deck_count(), 1);
    assert_eq!(new_idx, 0);
    // Moved slot preserves opacity
    assert!((dst.decks[0].opacity - 0.5).abs() < 1e-5);
    // Remaining src deck shifted
    assert!((src.decks[0].opacity - 0.75).abs() < 1e-5);
}

#[test]
fn effect_reorder_within_deck() {
    let gpu = headless_gpu();
    let mut ch = test_channel(&gpu, "Test");
    add_solid_deck(&mut ch, &gpu, [1.0, 0.0, 0.0, 1.0]);

    // Manually push named effects (requires ISF shader + GPU pipeline)
    // Since Effect::new requires real shaders, test the vec operation directly
    // which is what apply_deck_and_effect_actions does
    let _deck = &mut ch.decks[0].deck;

    // Simulate 3 effects by checking vec operations match action processing logic
    // The action processing code does: effects.remove(from); effects.insert(to, effect);
    let mut names = vec!["blur", "glow", "invert"];
    // Move index 2 → index 0
    let removed = names.remove(2);
    names.insert(0, removed);
    assert_eq!(names, vec!["invert", "blur", "glow"]);

    // Move index 0 → index 1
    let removed = names.remove(0);
    names.insert(1, removed);
    assert_eq!(names, vec!["blur", "invert", "glow"]);
}

#[test]
fn channel_effect_reorder() {
    // Channel effects use the same vec pattern
    let mut effects = vec!["ch_blur", "ch_color", "ch_distort"];
    let from = 0;
    let to = 2;
    let e = effects.remove(from);
    effects.insert(to, e);
    assert_eq!(effects, vec!["ch_color", "ch_distort", "ch_blur"]);
}

// ── Render timing tests ─────────────────────────────────────────

#[test]
fn new_channel_render_time_starts_at_zero() {
    let gpu = headless_gpu();
    let ch = test_channel(&gpu, "Test");
    assert!((ch.render_time_ms - 0.0).abs() < 1e-5);
    assert_eq!(ch.active_deck_count, 0);
}

#[test]
fn render_updates_timing_fields() {
    let gpu = headless_gpu();
    let mut ch = test_channel(&gpu, "Test");
    add_solid_deck(&mut ch, &gpu, [1.0, 0.0, 0.0, 1.0]);
    // Translucent: an opaque deck on top would hide the one below.
    add_solid_deck(&mut ch, &gpu, [0.0, 1.0, 0.0, 0.5]);

    let audio = crate::audio::AudioData::default();
    let modulation = crate::modulation::ModulationEngine::new();
    ch.render(
        &gpu,
        &audio,
        &modulation,
        0,
        0.0,
        1.0 / 60.0,
        60,
        2,
        1.0,
        false,
        &mut Vec::new(),
        None,
        None,
    )
    .unwrap();

    // After one render, render_time_ms should be > 0 (something was measured)
    assert!(ch.render_time_ms > 0.0);
    // Both decks are active (opacity 1.0, not muted)
    assert_eq!(ch.active_deck_count, 2);
}

/// Render one frame of `ch` with nothing else going on.
fn render_once(ch: &mut Channel, gpu: &GpuContext) {
    let audio = crate::audio::AudioData::default();
    let modulation = crate::modulation::ModulationEngine::new();
    ch.render(
        gpu,
        &audio,
        &modulation,
        0,
        0.0,
        1.0 / 60.0,
        60,
        2,
        1.0,
        false,
        &mut Vec::new(),
        None,
        None,
    )
    .unwrap();
}

#[test]
fn a_deck_hidden_under_one_covering_the_frame_is_not_rendered() {
    // A generator under a full-screen picture: nothing of it shows, and at
    // 4K it cost a whole frame. Here a solid stands in for both.
    let gpu = headless_gpu();
    let mut ch = test_channel(&gpu, "Test");
    add_solid_deck(&mut ch, &gpu, [1.0, 0.0, 0.0, 1.0]);
    add_solid_deck(&mut ch, &gpu, [0.0, 0.0, 1.0, 1.0]);
    render_once(&mut ch, &gpu);
    assert_eq!(ch.active_deck_count, 1, "only the covering deck renders");
    assert_eq!(ch.composited_deck_count, 1);
    assert_eq!(
        ch.thumbnails_drawn, 1,
        "but the covered one once, whole, for its thumbnail"
    );
    render_once(&mut ch, &gpu);
    assert_eq!(ch.thumbnails_drawn, 0, "and not again at once");

    // Uncovered, it renders again.
    ch.decks[1].opacity = 0.5;
    render_once(&mut ch, &gpu);
    assert_eq!(ch.active_deck_count, 2);
}

/// A covered deck's thumbnail is drawn again now and then — a clip or a
/// generator under a full-screen picture moves on — each covered deck on a
/// frame of its own; a hidden (muted) one is not drawn for it.
#[test]
fn a_covered_decks_thumbnail_is_kept_up_now_and_then() {
    let gpu = headless_gpu();
    let mut ch = test_channel(&gpu, "Test");
    for color in [
        [1.0, 0.0, 0.0, 1.0],
        [0.0, 1.0, 0.0, 1.0],
        [0.0, 0.0, 1.0, 1.0],
    ] {
        add_solid_deck(&mut ch, &gpu, color);
    }
    render_once(&mut ch, &gpu);
    assert_eq!(ch.thumbnails_drawn, 1, "one covered one a frame");
    render_once(&mut ch, &gpu);
    assert_eq!(ch.thumbnails_drawn, 1, "then the other");
    let mut most = 0;
    let mut drawn = 0;
    for _ in 0..super::THUMBNAIL_FRAMES {
        render_once(&mut ch, &gpu);
        most = most.max(ch.thumbnails_drawn);
        drawn += ch.thumbnails_drawn;
    }
    assert_eq!(
        drawn,
        2,
        "each once more in {} frames",
        super::THUMBNAIL_FRAMES
    );
    assert_eq!(most, 1, "on frames of their own");

    ch.decks[0].mute = true;
    for _ in 0..super::THUMBNAIL_FRAMES {
        render_once(&mut ch, &gpu);
        drawn += ch.thumbnails_drawn;
    }
    assert_eq!(drawn, 3, "the hidden one is not drawn");
}

/// Covered decks take turns for their thumbnails, a deck never drawn first:
/// each is drawn again within about `THUMBNAIL_FRAMES` frames — or as many
/// frames as there are of them — none left out, however many.
#[test]
fn covered_thumbnails_take_turns() {
    let mut turn = 0;
    assert_eq!(
        super::thumbnail_pick(&[1, 2, 3], Some(3), 7, &mut turn, true),
        Some(3),
        "an undrawn one first, whatever the budget"
    );
    for count in [1_usize, 2, 7, 120, 140] {
        let covered: Vec<usize> = (0..count).collect();
        let mut last = vec![0_u64; count];
        let mut longest = 0;
        for clock in 1..=20_000_u64 {
            if let Some(i) = super::thumbnail_pick(&covered, None, clock, &mut turn, false) {
                longest = longest.max(clock - last[i]);
                last[i] = clock;
            }
        }
        for &drawn in &last {
            longest = longest.max(20_000 - drawn);
        }
        let bound = super::THUMBNAIL_FRAMES.max(count as u64) * 2;
        assert!(longest <= bound, "{count}: {longest} frames between draws");
    }
}

/// Many pictures dropped at once under a full-screen one are drawn for
/// their thumbnails one a frame, not all in one; and again once a resize has
/// made their textures anew, empty.
#[test]
fn covered_decks_are_drawn_for_their_thumbnails_one_a_frame() {
    let gpu = headless_gpu();
    let mut ch = test_channel(&gpu, "Test");
    for _ in 0..5 {
        add_solid_deck(&mut ch, &gpu, [1.0, 0.0, 0.0, 1.0]);
    }
    let undrawn = |ch: &Channel| {
        ch.decks[..4]
            .iter()
            .filter(|s| s.drawn != Some(s.deck.texture_generation()))
            .count()
    };
    for left in (0..4).rev() {
        render_once(&mut ch, &gpu);
        assert_eq!(ch.thumbnails_drawn, 1);
        assert_eq!(undrawn(&ch), left);
    }

    ch.resize(&gpu, 32, 32);
    assert_eq!(undrawn(&ch), 4, "the new textures are empty");
    render_once(&mut ch, &gpu);
    assert_eq!(undrawn(&ch), 3, "drawn again, one a frame");
}

#[test]
fn a_hidden_deck_shown_on_its_own_elsewhere_still_renders() {
    let gpu = headless_gpu();
    let mut ch = test_channel(&gpu, "Test");
    add_solid_deck(&mut ch, &gpu, [1.0, 0.0, 0.0, 1.0]);
    add_solid_deck(&mut ch, &gpu, [0.0, 0.0, 1.0, 1.0]);
    // Alone on a bus, say: its own picture has to keep up.
    ch.shown_alone = vec![ch.decks[0].deck.uuid().to_string()];
    render_once(&mut ch, &gpu);
    assert_eq!(ch.active_deck_count, 2);
    assert_eq!(
        ch.composited_deck_count, 1,
        "still hidden in the channel's own picture"
    );
}

#[test]
fn muted_decks_not_counted_as_active() {
    let gpu = headless_gpu();
    let mut ch = test_channel(&gpu, "Test");
    add_solid_deck(&mut ch, &gpu, [1.0, 0.0, 0.0, 1.0]);
    add_solid_deck(&mut ch, &gpu, [0.0, 1.0, 0.0, 1.0]);
    ch.decks[1].mute = true;

    let audio = crate::audio::AudioData::default();
    let modulation = crate::modulation::ModulationEngine::new();
    ch.render(
        &gpu,
        &audio,
        &modulation,
        0,
        0.0,
        1.0 / 60.0,
        60,
        2,
        1.0,
        false,
        &mut Vec::new(),
        None,
        None,
    )
    .unwrap();

    assert_eq!(ch.active_deck_count, 1);
}

#[test]
fn zero_opacity_decks_not_counted_as_active() {
    let gpu = headless_gpu();
    let mut ch = test_channel(&gpu, "Test");
    add_solid_deck(&mut ch, &gpu, [1.0, 0.0, 0.0, 1.0]);
    add_solid_deck(&mut ch, &gpu, [0.0, 1.0, 0.0, 1.0]);
    ch.decks[0].opacity = 0.0;

    let audio = crate::audio::AudioData::default();
    let modulation = crate::modulation::ModulationEngine::new();
    ch.render(
        &gpu,
        &audio,
        &modulation,
        0,
        0.0,
        1.0 / 60.0,
        60,
        2,
        1.0,
        false,
        &mut Vec::new(),
        None,
        None,
    )
    .unwrap();

    assert_eq!(ch.active_deck_count, 1);
}

#[test]
fn render_time_smooths_over_frames() {
    let gpu = headless_gpu();
    let mut ch = test_channel(&gpu, "Test");
    add_solid_deck(&mut ch, &gpu, [1.0, 0.0, 0.0, 1.0]);

    let audio = crate::audio::AudioData::default();
    let modulation = crate::modulation::ModulationEngine::new();

    // Render multiple frames — EMA should converge
    for _ in 0..10 {
        ch.render(
            &gpu,
            &audio,
            &modulation,
            0,
            0.0,
            1.0 / 60.0,
            60,
            2,
            1.0,
            false,
            &mut Vec::new(),
            None,
            None,
        )
        .unwrap();
    }
    let time_after_10 = ch.render_time_ms;

    // Render more frames
    for _ in 0..10 {
        ch.render(
            &gpu,
            &audio,
            &modulation,
            0,
            0.0,
            1.0 / 60.0,
            60,
            2,
            1.0,
            false,
            &mut Vec::new(),
            None,
            None,
        )
        .unwrap();
    }
    let time_after_20 = ch.render_time_ms;

    // Both should be positive
    assert!(time_after_10 > 0.0);
    assert!(time_after_20 > 0.0);
}

#[test]
fn empty_channel_render_timing() {
    let gpu = headless_gpu();
    let mut ch = test_channel(&gpu, "Test");
    // No decks — render should still work and measure time

    let audio = crate::audio::AudioData::default();
    let modulation = crate::modulation::ModulationEngine::new();
    ch.render(
        &gpu,
        &audio,
        &modulation,
        0,
        0.0,
        1.0 / 60.0,
        60,
        2,
        1.0,
        false,
        &mut Vec::new(),
        None,
        None,
    )
    .unwrap();

    // Time should be >= 0 (even empty channels do some work)
    assert!(ch.render_time_ms >= 0.0);
    assert_eq!(ch.active_deck_count, 0);
}

// ── Deck pipeline FPS tests ─────────────────────────────────────

#[test]
fn new_deck_fps_starts_at_zero() {
    let gpu = headless_gpu();
    let deck = crate::deck::Deck::new_solid_color(&gpu, [1.0, 0.0, 0.0, 1.0], 64, 64).unwrap();
    assert!((deck.fps() - 0.0).abs() < 1e-5);
}

#[test]
fn deck_fps_becomes_positive_after_renders() {
    let gpu = headless_gpu();
    let mut ch = test_channel(&gpu, "Test");
    add_solid_deck(&mut ch, &gpu, [1.0, 0.0, 0.0, 1.0]);

    let audio = crate::audio::AudioData::default();
    let modulation = crate::modulation::ModulationEngine::new();

    // Render several frames so EMA has time to converge
    for _ in 0..5 {
        ch.render(
            &gpu,
            &audio,
            &modulation,
            0,
            0.0,
            1.0 / 60.0,
            60,
            2,
            1.0,
            false,
            &mut Vec::new(),
            None,
            None,
        )
        .unwrap();
    }

    let deck_fps = ch.decks[0].deck.fps();
    assert!(
        deck_fps > 0.0,
        "Deck FPS should be positive after rendering, got {deck_fps}"
    );
}

#[test]
fn deck_fps_ignores_huge_first_frame_delta() {
    let gpu = headless_gpu();
    let mut ch = test_channel(&gpu, "Test");
    add_solid_deck(&mut ch, &gpu, [1.0, 0.0, 0.0, 1.0]);

    let audio = crate::audio::AudioData::default();
    let modulation = crate::modulation::ModulationEngine::new();

    // First render — time_delta may be very large (time since Deck creation)
    // but the guard (time_delta < 1.0) should keep FPS sane
    ch.render(
        &gpu,
        &audio,
        &modulation,
        0,
        0.0,
        1.0 / 60.0,
        60,
        2,
        1.0,
        false,
        &mut Vec::new(),
        None,
        None,
    )
    .unwrap();
    let fps = ch.decks[0].deck.fps();
    // Either 0 (if first delta was >= 1s) or some reasonable value
    assert!(fps >= 0.0);
    assert!(
        fps < 100_000.0,
        "FPS should not be absurdly high, got {fps}"
    );
}

#[test]
fn multiple_decks_have_independent_fps() {
    let gpu = headless_gpu();
    let mut ch = test_channel(&gpu, "Test");
    add_solid_deck(&mut ch, &gpu, [1.0, 0.0, 0.0, 1.0]);
    // Translucent, so the deck below is not hidden (and not rendered).
    add_solid_deck(&mut ch, &gpu, [0.0, 1.0, 0.0, 0.5]);

    let audio = crate::audio::AudioData::default();
    let modulation = crate::modulation::ModulationEngine::new();

    for _ in 0..5 {
        ch.render(
            &gpu,
            &audio,
            &modulation,
            0,
            0.0,
            1.0 / 60.0,
            60,
            2,
            1.0,
            false,
            &mut Vec::new(),
            None,
            None,
        )
        .unwrap();
    }

    // Both decks should have positive FPS
    let fps0 = ch.decks[0].deck.fps();
    let fps1 = ch.decks[1].deck.fps();
    assert!(fps0 > 0.0);
    assert!(fps1 > 0.0);
}

#[test]
fn skipped_deck_keeps_old_fps() {
    let gpu = headless_gpu();
    let mut ch = test_channel(&gpu, "Test");
    add_solid_deck(&mut ch, &gpu, [1.0, 0.0, 0.0, 1.0]);

    let audio = crate::audio::AudioData::default();
    let modulation = crate::modulation::ModulationEngine::new();

    // Render to establish FPS
    for _ in 0..5 {
        ch.render(
            &gpu,
            &audio,
            &modulation,
            0,
            0.0,
            1.0 / 60.0,
            60,
            2,
            1.0,
            false,
            &mut Vec::new(),
            None,
            None,
        )
        .unwrap();
    }
    let fps_before = ch.decks[0].deck.fps();

    // Mute the deck — it won't render
    ch.decks[0].mute = true;
    ch.render(
        &gpu,
        &audio,
        &modulation,
        0,
        0.0,
        1.0 / 60.0,
        60,
        2,
        1.0,
        false,
        &mut Vec::new(),
        None,
        None,
    )
    .unwrap();

    // FPS should remain unchanged (deck wasn't rendered, no EMA update)
    let fps_after = ch.decks[0].deck.fps();
    assert!((fps_before - fps_after).abs() < 1e-5);
}

// ── Auto deck skipping ─────────────────────────────────────────────

/// A dozen decks share a 60 fps frame: 1.39 ms each. One costing more
/// than its share is still drawn every frame while the frame as a whole
/// keeps its time — skipping it made a moving picture stutter on Preview
/// with the frame well within its time.
#[test]
fn a_deck_over_its_share_is_drawn_every_frame_while_the_frame_keeps_its_time() {
    let share = 1_000_000.0 / 60.0 / 12.0;
    for frame in 0..12 {
        assert!(super::auto_draws(2000.0, share, false, frame), "frame {frame}");
    }
}

/// Only when the frame runs over is an expensive deck drawn less often:
/// every Nth frame, N its cost over its share, rounded up.
#[test]
fn an_expensive_deck_is_drawn_less_often_only_when_the_frame_runs_over() {
    let share = 1_000_000.0 / 60.0 / 12.0;
    let drawn: Vec<u32> = (0..9)
        .filter(|&frame| super::auto_draws(3000.0, share, true, frame))
        .collect();
    assert_eq!(drawn, [0, 3, 6], "every third frame");
    assert!(
        (0..6).all(|frame| super::auto_draws(1000.0, share, true, frame)),
        "a deck within its share is drawn every frame"
    );
}

#[test]
fn decks_run_over_a_frames_time_only_together() {
    assert!(!super::decks_over_budget([1500.0; 10], 60), "15 ms of 16.7");
    assert!(super::decks_over_budget([1500.0; 12], 60), "18 ms of 16.7");
    assert!(!super::decks_over_budget([50_000.0], 0), "uncapped: no budget");
}

// ── One render pass for the blend unit's decks (merge_layer_passes) ──────

/// The composite read back as its raw half-float words, rows unpadded.
fn composite_bits(gpu: &GpuContext, ch: &Channel) -> Vec<u16> {
    let texture = &ch.composite_texture;
    let (w, h) = (texture.width(), texture.height());
    let row =
        (w * 8).div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT) * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
    let buffer = gpu.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("composite bits"),
        size: u64::from(row * h),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = gpu
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
    encoder.copy_texture_to_buffer(
        texture.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(row),
                rows_per_image: Some(h),
            },
        },
        texture.size(),
    );
    gpu.submit([encoder.finish()]);
    let (tx, rx) = std::sync::mpsc::channel();
    buffer.slice(..).map_async(wgpu::MapMode::Read, move |r| {
        let _ = tx.send(r);
    });
    let _ = gpu.device.poll(wgpu::PollType::wait_indefinitely());
    rx.recv().expect("mapped").expect("mapped");
    let data = buffer.slice(..).get_mapped_range().expect("mapped range");
    (0..h as usize)
        .flat_map(|y| {
            let at = y * row as usize;
            let (words, _) = data[at..at + w as usize * 8].as_chunks::<2>();
            words.iter().map(|b| u16::from_le_bytes(*b)).collect::<Vec<_>>()
        })
        .collect()
}

/// A deck of `color`, composited by `blend` at `opacity`.
fn add_layer(ch: &mut Channel, gpu: &GpuContext, color: [f32; 4], blend: BlendMode, opacity: f32) {
    let (w, h) = (ch.composite_texture.width(), ch.composite_texture.height());
    let deck = crate::deck::Deck::new_solid_color(gpu, color, w, h).expect("solid deck");
    let at = ch.add_deck(deck);
    ch.decks[at].blend_mode = blend;
    ch.decks[at].opacity = opacity;
}

/// The same decks (`build`) in a channel of `w × h` drawn with the blend
/// unit's decks in one pass and each in a pass of its own: both pictures,
/// bit for bit, and the passes each took.
fn merged_and_apart(
    gpu: &GpuContext,
    (w, h): (u32, u32),
    build: impl Fn(&mut Channel, &GpuContext),
) -> ((Vec<u16>, u32), (Vec<u16>, u32)) {
    let drawn = |merge: bool| {
        let mut ch = Channel::new("Layers".to_string(), gpu, w, h).expect("channel");
        build(&mut ch, gpu);
        ch.merge_layer_passes = merge;
        render_once(&mut ch, gpu);
        (composite_bits(gpu, &ch), ch.layer_passes)
    };
    (drawn(true), drawn(false))
}

/// Normal, Add and Screen decks over a first one: one pass, the same
/// picture to the bit as a pass a deck.
#[test]
fn the_blend_units_decks_in_one_pass_draw_the_same_picture() {
    let gpu = headless_gpu();
    let ((merged, merged_passes), (apart, apart_passes)) =
        merged_and_apart(&gpu, (64, 36), |ch, gpu| {
            add_layer(ch, gpu, [0.2, 0.4, 0.6, 1.0], BlendMode::Normal, 1.0);
            add_layer(ch, gpu, [1.0, 0.2, 0.0, 0.6], BlendMode::Add, 0.7);
            add_layer(ch, gpu, [0.0, 0.5, 1.0, 0.4], BlendMode::Screen, 0.9);
            add_layer(ch, gpu, [0.3, 0.3, 0.3, 0.5], BlendMode::Normal, 0.5);
            add_layer(ch, gpu, [2.5, 0.1, 0.7, 0.35], BlendMode::Add, 0.6);
        });
    assert_eq!(apart_passes, 5);
    assert_eq!(merged_passes, 1, "one pass for all five");
    assert!(merged == apart, "the same picture, bit for bit");
}

/// A blend mode the shader computes reads the composite so far: the pass
/// ends before it, and starts again after.
#[test]
fn a_shader_blend_ends_the_pass_and_the_picture_stays_the_same() {
    let gpu = headless_gpu();
    let ((merged, merged_passes), (apart, apart_passes)) =
        merged_and_apart(&gpu, (64, 36), |ch, gpu| {
            add_layer(ch, gpu, [0.9, 0.8, 0.1, 1.0], BlendMode::Normal, 1.0);
            add_layer(ch, gpu, [0.1, 0.2, 0.9, 0.5], BlendMode::Normal, 0.8);
            add_layer(ch, gpu, [0.5, 0.9, 0.2, 0.8], BlendMode::Multiply, 0.8);
            add_layer(ch, gpu, [0.4, 0.0, 0.3, 0.5], BlendMode::Add, 0.6);
            add_layer(ch, gpu, [0.0, 0.7, 0.2, 0.4], BlendMode::Screen, 0.9);
        });
    assert_eq!(apart_passes, 4, "the blend unit's four, a pass each");
    assert_eq!(merged_passes, 2, "two before the Multiply, two after");
    assert!(merged == apart, "the same picture, bit for bit");
}

/// Decks drawn only in strips (a 4:3 picture covers the middle) and then
/// decks drawn whole, in one pass: a deck drawn whole draws everywhere, not
/// only in the strip the deck before it left the scissor on.
#[test]
fn a_deck_drawn_whole_after_strips_draws_everywhere_in_one_pass() {
    let gpu = headless_gpu();
    let dir = tempfile::tempdir().unwrap();
    let picture = dir.path().join("four-three.png");
    image::RgbaImage::from_fn(48, 36, |x, y| {
        image::Rgba([(x * 5) as u8, (y * 7) as u8, 128, 255])
    })
    .save(&picture)
    .unwrap();
    let ((merged, merged_passes), (apart, _)) = merged_and_apart(&gpu, (64, 36), |ch, gpu| {
        add_layer(ch, gpu, [0.2, 0.4, 0.6, 1.0], BlendMode::Normal, 1.0);
        add_layer(ch, gpu, [1.0, 0.2, 0.0, 0.6], BlendMode::Add, 0.7);
        let deck = crate::deck::Deck::new_from_image(gpu, &picture, 64, 36).expect("picture");
        ch.add_deck(deck);
        add_layer(ch, gpu, [0.0, 0.5, 1.0, 0.4], BlendMode::Screen, 0.9);
    });
    assert_eq!(merged_passes, 1);
    assert!(merged == apart, "the same picture, bit for bit");
}

/// More decks than the ring's first sixteen slots, all in one pass: each
/// keeps its own params.
#[test]
fn twenty_decks_in_one_pass_keep_their_own_params() {
    let gpu = headless_gpu();
    let ((merged, merged_passes), (apart, apart_passes)) =
        merged_and_apart(&gpu, (32, 18), |ch, gpu| {
            add_layer(ch, gpu, [0.05, 0.05, 0.05, 1.0], BlendMode::Normal, 1.0);
            for n in 0..19_u8 {
                let v = f32::from(n) / 19.0;
                let blend = [BlendMode::Normal, BlendMode::Add, BlendMode::Screen][usize::from(n % 3)];
                add_layer(ch, gpu, [v, 1.0 - v, 0.5 * v, 0.3], blend, 0.2 + 0.04 * v);
            }
        });
    assert_eq!(apart_passes, 20);
    assert_eq!(merged_passes, 1);
    assert!(merged == apart, "the same picture, bit for bit");
}

/// A layer waiting for its clip's end has the count of the clip's ends from
/// the moment it began to play, and at every look since: an end is found by
/// the count having moved on since the last look — once — and a look that
/// follows none, or none for a long while, only takes the count.
#[test]
fn a_clips_end_is_found_by_the_count_having_moved_on() {
    let began = std::time::Instant::now();
    let after = |secs: f64| began + std::time::Duration::from_secs_f64(secs);
    let mut transition = DeckAutoTransition::new();
    transition.begin_playing(Some(3), began);
    assert!(matches!(transition.phase, DeckTransitionPhase::Playing { .. }));
    let look = |transition: &mut DeckAutoTransition, ends, secs| {
        super::clip_ended(&mut transition.clip_ends, ends, after(secs))
    };
    assert!(!look(&mut transition, Some(3), 0.02), "no end since it began");
    assert!(look(&mut transition, Some(4), 0.04), "an end since the last look");
    assert!(!look(&mut transition, Some(4), 0.06), "found once");
    assert!(look(&mut transition, Some(5), 4.9), "a look that came late finds it still");
    transition.begin_playing(Some(5), after(5.0));
    assert!(
        look(&mut transition, Some(6), 5.02),
        "an end between its beginning and its first look"
    );
    // Not looked at for a long while: the ends of that time are not its.
    assert!(!look(&mut transition, Some(9), 11.0), "a look after a long while takes the count");
    assert!(look(&mut transition, Some(10), 11.02), "and the next finds an end");
    assert!(!look(&mut transition, None, 11.04), "no clip to look at");
    assert!(!look(&mut transition, Some(11), 11.06), "a look that follows none takes the count");
    transition.begin_playing(None, after(12.0));
    assert!(!look(&mut transition, Some(11), 12.02), "begun with no clip to count");
}
