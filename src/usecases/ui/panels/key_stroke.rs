//! A stroke drawn over the screen for a Green screen key (Input Settings →
//! **Key** → **Draw over the screen**): one drag on the layer's picture,
//! and the key takes its screen from what the stroke covers
//! (`EngineCommand::KeyScreenFromPicture`, the stroke its `points`).
//!
//! **What holds.** A drag on the picture is a key's stroke only while the
//! key is one of the layer the picture is of, the picture is that layer
//! alone and the one it was when the stroke was asked for, has been there
//! every frame since, and the show is the same. It is over with the drag —
//! one stroke — and at Esc or **Cancel**, with another layer, input or view
//! on the picture, the window closed, another show. A press belongs to
//! what it began as: one begun as a stroke's never moves the layer (the
//! stroke cancelled under it by a key), and one begun as the layer's is
//! never the stroke (the stroke asked for by a key while it was held).
//! Asked for, the picture shows the layer alone. (As a mask's drawing: see
//! `mask_edit`.)
//!
//! While a stroke is asked for the picture shows the layer UNKEYED — a copy
//! of what the key is given (`ViewKeyAsGiven`, asked again every half
//! second and ending by itself a moment after the last asking): keyed,
//! there is no screen left on the picture to draw over (KJ, 8 Dec 2026).
//! Only this window's picture: the layer itself stays keyed, on air or
//! off. The stroke is read from that same picture — what the key is GIVEN
//! — at the places drawn.

use super::super::{DeckUIInfo, UIActions, UIData};
use crate::engine::EngineCommand;

/// A stroke asked for, and what of it is drawn.
#[derive(Clone)]
struct Stroke {
    /// The key it is for.
    effect: String,
    /// The drag so far, each point 0–1 across and down the picture.
    points: Vec<[f32; 2]>,
    /// The frame of the window its picture last took it in.
    seen: u64,
    show: std::path::PathBuf,
    /// The picture it is drawn on: the channel and layer, once seen there.
    place: Option<(usize, String)>,
    /// A press held when the stroke was asked for: the layer's, till it is
    /// let go.
    theirs: bool,
    /// When the layer was last asked to be shown unkeyed.
    unkeyed: Option<std::time::Instant>,
}

/// How long one asking shows the layer unkeyed, and how often it is asked
/// again while a stroke waits.
const UNKEYED_MS: u32 = 1500;
const UNKEYED_AGAIN: std::time::Duration = std::time::Duration::from_millis(500);

/// While the colour sampler is open for a Green screen key's Screen colour
/// (Pick), the picture shows its layer unkeyed too: the screen is what is
/// to be clicked. Called each frame the key's settings are shown, with
/// whether that pick is under way (see `widgets::pick_is_of`) and the key
/// on.
pub(super) fn unkeyed_for_a_pick(
    ctx: &egui::Context,
    effect: &str,
    may: bool,
    actions: &mut UIActions,
) {
    type Asked = Option<(String, std::time::Instant)>;
    let id = egui::Id::new("key unkeyed for a pick");
    let asked: Asked = ctx.data(|d| d.get_temp::<Asked>(id)).flatten();
    if may {
        if asked
            .as_ref()
            .is_none_or(|(of, at)| of != effect || at.elapsed() >= UNKEYED_AGAIN)
        {
            actions.commands.push(EngineCommand::ViewKeyAsGiven {
                effect_uuid: effect.to_string(),
                for_ms: UNKEYED_MS,
            });
            let now: Asked = Some((effect.to_string(), std::time::Instant::now()));
            ctx.data_mut(|d| d.insert_temp(id, now));
        }
        ctx.request_repaint_after(UNKEYED_AGAIN);
    } else if let Some((of, _)) = asked {
        keyed_again(&of, actions);
        ctx.data_mut(|d| d.insert_temp::<Asked>(id, None));
    }
}

/// No longer unkeyed, at once (it would end by itself a moment on).
fn keyed_again(effect: &str, actions: &mut UIActions) {
    actions.commands.push(EngineCommand::ViewKeyAsGiven {
        effect_uuid: effect.to_string(),
        for_ms: 0,
    });
}

/// The frame a press begun as a stroke's was last seen held.
fn press_id() -> egui::Id {
    egui::Id::new("key_stroke_press")
}

fn stroke_id() -> egui::Id {
    egui::Id::new("key_stroke")
}

fn stroke(ctx: &egui::Context) -> Option<Stroke> {
    ctx.data(|d| d.get_temp::<Stroke>(stroke_id()))
}

fn set_stroke(ctx: &egui::Context, value: Option<Stroke>) {
    ctx.data_mut(|d| match value {
        Some(v) => {
            d.insert_temp(stroke_id(), v);
        }
        None => d.remove::<Stroke>(stroke_id()),
    });
}

/// The settings window is in the root viewport, whichever window a panel
/// that asks is in.
fn frame(ctx: &egui::Context) -> u64 {
    ctx.cumulative_frame_nr_for(egui::ViewportId::ROOT)
}

/// Ask for a stroke for the key `effect`: the next drag on its layer's
/// picture is it. A mask being drawn is done with.
pub(super) fn arm(ctx: &egui::Context, effect: &str, data: &UIData) {
    super::mask_edit::done(ctx);
    // The picture the key is given is the layer's own: shown, whatever the
    // window was showing (Main, the channel — where the stroke would be
    // over at once and the drag the layer's).
    super::deck_adjust::show_the_layer_alone(ctx);
    set_stroke(
        ctx,
        Some(Stroke {
            effect: effect.to_string(),
            points: Vec::new(),
            seen: frame(ctx),
            show: data.show_folder.clone(),
            place: None,
            theirs: ctx.input(|i| i.pointer.any_down()),
            unkeyed: None,
        }),
    );
}

/// Whether a stroke is asked for, for the key `effect`.
pub(super) fn armed_for(ctx: &egui::Context, effect: &str) -> bool {
    stroke(ctx).is_some_and(|s| s.effect == effect)
}

/// No stroke after all: the picture moves its layer again.
pub(super) fn disarm(ctx: &egui::Context) {
    set_stroke(ctx, None);
}

/// While a key's stroke is asked for: a drag on the picture `response` is
/// it, shown as it is drawn, and sent as the drag ends. True while the
/// picture is the stroke's and not the layer's to move. `the_layer_alone`:
/// the picture is of the layer `deck` and nothing else (not its channel,
/// Main or a screen).
pub(super) fn handle_preview(
    ui: &egui::Ui,
    response: &egui::Response,
    (ch_idx, deck): (usize, Option<&DeckUIInfo>),
    the_layer_alone: bool,
    data: &UIData,
    actions: &mut UIActions,
) -> bool {
    let ctx = ui.ctx();
    let now = frame(ctx);
    // Held on the picture from the press on: egui calls it a drag only once
    // it has moved.
    let held = response.is_pointer_button_down_on() || response.dragged();
    // A press begun as a stroke's: not the layer's while it lasts, whatever
    // became of the stroke.
    let spent = |ctx: &egui::Context| {
        let ours = ctx
            .data(|d| d.get_temp::<u64>(press_id()))
            .is_some_and(|seen| now.saturating_sub(seen) <= 1);
        if ours && (held || response.drag_stopped()) {
            ctx.data_mut(|d| d.insert_temp(press_id(), now));
            return true;
        }
        ctx.data_mut(|d| d.remove::<u64>(press_id()));
        false
    };
    let Some(mut drawn) = stroke(ctx) else {
        return spent(ctx);
    };
    let its_layer = deck.filter(|d| d.effects.iter().any(|(uuid, ..)| *uuid == drawn.effect));
    let place = its_layer.map(|d| (ch_idx, d.uuid.clone()));
    if !the_layer_alone
        || place.is_none()
        || drawn.place.is_some() && drawn.place != place
        || now.saturating_sub(drawn.seen) > 1
        || drawn.show != data.show_folder
        || ui.input(|i| i.key_pressed(egui::Key::Escape))
    {
        if drawn.unkeyed.is_some() {
            keyed_again(&drawn.effect, actions);
        }
        set_stroke(ctx, None);
        return spent(ctx);
    }
    drawn.seen = now;
    drawn.place = place;
    // The layer unkeyed while the stroke waits, asked again before the
    // last asking runs out.
    if drawn.unkeyed.is_none_or(|at| at.elapsed() >= UNKEYED_AGAIN) {
        actions.commands.push(EngineCommand::ViewKeyAsGiven {
            effect_uuid: drawn.effect.clone(),
            for_ms: UNKEYED_MS,
        });
        drawn.unkeyed = Some(std::time::Instant::now());
        ctx.request_repaint_after(UNKEYED_AGAIN);
    }
    // A press held since before the stroke was asked for is the layer's —
    // to the frame it is let go on, whose end of drag is the layer's too.
    if drawn.theirs {
        drawn.theirs = ui.input(|i| i.pointer.any_down());
        set_stroke(ctx, Some(drawn));
        return false;
    }
    if held {
        ctx.data_mut(|d| d.insert_temp(press_id(), now));
    }
    let rect = response.rect;
    let to_uv = |pos: egui::Pos2| {
        [
            ((pos.x - rect.left()) / rect.width().max(1.0)).clamp(0.0, 1.0),
            ((pos.y - rect.top()) / rect.height().max(1.0)).clamp(0.0, 1.0),
        ]
    };
    if response.drag_started() {
        // From where the button went down, not where the drag was noticed.
        let origin = ui
            .input(|i| i.pointer.press_origin())
            .or_else(|| response.interact_pointer_pos());
        drawn.points = origin.map(to_uv).into_iter().collect();
    }
    if response.dragged() {
        if let Some(pos) = response.interact_pointer_pos() {
            let p = to_uv(pos);
            if drawn
                .points
                .last()
                .is_none_or(|q| (p[0] - q[0]).hypot(p[1] - q[1]) > 0.002)
            {
                drawn.points.push(p);
            }
        }
    }
    // The stroke as it is drawn: light on dark, to show on any picture.
    if drawn.points.len() >= 2 {
        let line: Vec<egui::Pos2> = drawn
            .points
            .iter()
            .map(|p| rect.left_top() + egui::vec2(p[0] * rect.width(), p[1] * rect.height()))
            .collect();
        let painter = ui.painter_at(rect);
        painter.add(egui::Shape::line(
            line.clone(),
            egui::Stroke::new(5.0, egui::Color32::from_black_alpha(160)),
        ));
        painter.add(egui::Shape::line(
            line,
            egui::Stroke::new(2.0, egui::Color32::WHITE),
        ));
    }
    if response.drag_stopped() {
        // One stroke, and it is over: a click alone (no drag to speak of)
        // asks nothing.
        if drawn.points.len() >= 2 {
            actions.commands.push(EngineCommand::KeyScreenFromPicture {
                effect_uuid: drawn.effect.clone(),
                points: std::mem::take(&mut drawn.points),
            });
        }
        if drawn.unkeyed.is_some() {
            keyed_again(&drawn.effect, actions);
        }
        set_stroke(ctx, None);
        return true;
    }
    set_stroke(ctx, Some(drawn));
    true
}
