//! Masks in the UI: under each effect a **Mask** row — none, a rectangle, an
//! ellipse, or an outline drawn by hand, with its feather and Invert — and
//! the same for a layer's own mask, which cuts a hole in it (Input Settings
//! → **Mask**). While a mask is being drawn, the Input Settings picture
//! takes the drag to draw it instead of moving the layer.
//!
//! A drag on that picture draws a mask only while (see [`handle_preview`])
//! the mask is of what the picture is of, the picture is of what it was of
//! when the drawing began and has been there every frame since, a mask that
//! was there still is, and the show is the one it began in. The drawing is
//! over at Done, Esc or None;
//! with another layer, another input or a screen on the picture; with the
//! window closed; with the mask undone; with another show opened. And a
//! press on the picture begun as a mask's never moves the layer, whatever
//! ended the drawing under it.

use super::super::{DeckUIInfo, EffectInfo, UIActions, UIData};
use crate::engine::value::mask::{Affine, EffectMask, MaskShape, Placement, LAYER_MASK_EFFECT};
use crate::engine::EngineCommand;

/// Whose mask: an effect's — the effect shows only in the shape — or a
/// layer's own, which cuts the shape out of the layer.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum MaskOwner {
    Effect(String),
    Layer(String),
}

impl MaskOwner {
    /// The mask it has now.
    fn mask<'a>(&self, data: &'a UIData) -> Option<&'a EffectMask> {
        match self {
            Self::Effect(uuid) => data.effect_masks.get(uuid),
            Self::Layer(deck) => data.effect_masks.get(layer_mask_effect(data, deck)?),
        }
    }

    /// How the layer it is on is placed in the picture shown — what a mask
    /// drawn there now is drawn against; `None` for an effect on no layer
    /// (an input's, Main's), whose mask is where it says in the frame.
    fn layer_placed(&self, data: &UIData) -> Option<Vec<Placement>> {
        let layer = match self {
            Self::Layer(deck) => Some(deck.as_str()),
            Self::Effect(uuid) => data
                .channels
                .iter()
                .flat_map(|ch| &ch.decks)
                .find(|deck| deck.effects.iter().any(|(effect, ..)| effect == uuid))
                .map(|deck| deck.uuid.as_str()),
        }?;
        Some(data.layer_placed.get(layer).cloned().unwrap_or_default())
    }

    /// Where a point of its mask is in the frame now: a mask on a layer has
    /// gone where the layer has been moved, scaled and turned to since it
    /// was drawn; any other is where it says.
    fn in_frame(&self, data: &UIData) -> Affine {
        let effect = match self {
            Self::Effect(uuid) => Some(uuid.as_str()),
            Self::Layer(deck) => layer_mask_effect(data, deck),
        };
        effect
            .and_then(|uuid| data.mask_frames.get(uuid))
            .copied()
            .unwrap_or(Affine::IDENTITY)
    }

    /// Whether it is a mask of what the Input Settings picture is of — the
    /// layer `deck` of the channel `ch_idx`, or that channel with no layer
    /// picked: the layer's own mask or one of its effects', or an effect's
    /// of the channel or of Main, which lie over every layer there. Not one
    /// of another layer, nor of anything that has gone. (Whatever the
    /// picture shows — the layer alone, its channel, Main: the mask drawn is
    /// the picked layer's, as the layer a drag moves is.)
    fn is_of(&self, ch_idx: usize, deck: Option<&DeckUIInfo>, data: &UIData) -> bool {
        match self {
            Self::Layer(owner) => deck.is_some_and(|d| d.uuid == *owner),
            Self::Effect(effect) => {
                let among = |effects: &[EffectInfo]| effects.iter().any(|(uuid, ..)| uuid == effect);
                deck.is_some_and(|d| among(&d.effects))
                    || data.channels.get(ch_idx).is_some_and(|ch| among(&ch.effects))
                    || among(&data.master_effect_info)
            }
        }
    }
}

/// The effect carrying the layer `deck`'s own mask, if it has one.
fn layer_mask_effect<'a>(data: &'a UIData, deck: &str) -> Option<&'a str> {
    data.channels
        .iter()
        .flat_map(|ch| &ch.decks)
        .find(|d| d.uuid == deck)?
        .effects
        .iter()
        .find(|(_, name, ..)| name == LAYER_MASK_EFFECT)
        .map(|(uuid, ..)| uuid.as_str())
}

/// What a mask row says, for an effect's mask or a layer's own.
struct Words {
    label: &'static str,
    hover: &'static str,
    invert: &'static str,
}

const EFFECT_WORDS: Words = Words {
    label: "Mask:",
    hover: "Show the effect only inside a shape (or outside it, inverted)",
    invert: "The effect outside the shape instead",
};

const LAYER_WORDS: Words = Words {
    label: "Shape:",
    hover: "Cut the shape out of the layer, so what is under it shows through \
            (inverted, only the shape is kept)",
    invert: "Keep only the shape: the rest of the layer goes",
};

/// What a drag on the picture draws.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Tool {
    Rectangle,
    Ellipse,
    Draw,
}

/// A mask being drawn: whose, with what, and the drag so far.
#[derive(Clone, Debug, PartialEq)]
struct Editing {
    owner: MaskOwner,
    tool: Tool,
    /// Where the drag started, and the points it has passed (UV).
    drag: Vec<[f32; 2]>,
    /// The button is down on the picture: since the frame it went down,
    /// `drawn_on` and `feather_then` are as they were at that frame.
    pressed: bool,
    /// How the layer was placed in the picture when the button went down —
    /// the frame the stroke's first point is of: what its points are drawn
    /// against, whatever moves the layer before the button is let go (a
    /// stroke begun on the layer in one place and sent with another was
    /// kept with the wrong one).
    drawn_on: Option<Vec<Placement>>,
    /// How soft the mask there is looked on the screen then: what the mask
    /// drawn in its place is given.
    feather_then: f32,
    /// The frame of the control window its picture last took it in: one
    /// missed — the window closed, a screen on the picture — and the
    /// drawing is over.
    seen: u64,
    /// Its mask has been there: gone since (undone, cleared from elsewhere),
    /// the drawing is over. Not at first: an outline drawn by hand has no
    /// mask until its first stroke.
    had: bool,
    /// The show it began in: another opened — a copy, with the same layer —
    /// and the drawing is over.
    show: std::path::PathBuf,
    /// What the picture was of when it first took the drawing — the
    /// channel, and the layer picked in it if one was: another picked (a
    /// layer, after a mask begun on its channel's effect or Main's), and
    /// the drawing is over.
    place: Option<(usize, Option<String>)>,
}

/// The control window's frame now, whichever window asks.
fn frame(ctx: &egui::Context) -> u64 {
    ctx.cumulative_frame_nr_for(egui::ViewportId::ROOT)
}

/// A press on the picture is a mask's — the frame it was last seen held:
/// not the layer's to its end, though the drawing ends under it.
fn mask_press_id() -> egui::Id {
    egui::Id::new("mask_press")
}

fn editing_id() -> egui::Id {
    egui::Id::new("mask_editing")
}

fn editing(ctx: &egui::Context) -> Option<Editing> {
    ctx.data(|d| d.get_temp(editing_id()))
}

fn set_editing(ctx: &egui::Context, value: Option<Editing>) {
    ctx.data_mut(|d| match value {
        Some(v) => {
            d.insert_temp(editing_id(), v);
        }
        None => d.remove::<Editing>(editing_id()),
    });
}

/// Start drawing `owner`'s mask with `tool` on the picture. A key's stroke
/// asked for (`key_stroke`) is not drawn after all: one thing at a time
/// takes the picture's drag.
fn start(ctx: &egui::Context, owner: &MaskOwner, tool: Tool, data: &UIData) {
    super::key_stroke::disarm(ctx);
    set_editing(
        ctx,
        Some(Editing {
            owner: owner.clone(),
            tool,
            drag: Vec::new(),
            pressed: false,
            drawn_on: None,
            feather_then: 0.0,
            seen: frame(ctx),
            had: false,
            show: data.show_folder.clone(),
            place: None,
        }),
    );
}

fn tool_of(mask: Option<&EffectMask>) -> Option<Tool> {
    mask.map(|m| match m.shape {
        MaskShape::Rectangle { .. } => Tool::Rectangle,
        MaskShape::Ellipse { .. } => Tool::Ellipse,
        MaskShape::Path { .. } => Tool::Draw,
    })
}

/// A rectangle or an ellipse where the mask already is — drawn on the
/// layer as that one was — or in the middle of the picture, wherever the
/// layer is (as drawn on a layer that fills the frame).
fn shaped(tool: Tool, mask: Option<&EffectMask>) -> Option<(MaskShape, Option<Vec<Placement>>)> {
    let ((x, y, width, height), placed) = match mask.map(|m| (&m.shape, &m.placed)) {
        Some((
            MaskShape::Rectangle {
                x,
                y,
                width,
                height,
            }
            | MaskShape::Ellipse {
                x,
                y,
                width,
                height,
            },
            placed,
        )) => ((*x, *y, *width, *height), placed.clone()),
        _ => ((0.3, 0.3, 0.4, 0.4), Some(Vec::new())),
    };
    match tool {
        Tool::Rectangle => Some((
            MaskShape::Rectangle {
                x,
                y,
                width,
                height,
            },
            placed,
        )),
        Tool::Ellipse => Some((
            MaskShape::Ellipse {
                x,
                y,
                width,
                height,
            },
            placed,
        )),
        Tool::Draw => None,
    }
}

fn set_mask(actions: &mut UIActions, owner: &MaskOwner, mask: Option<EffectMask>) {
    actions.commands.push(match owner {
        MaskOwner::Effect(uuid) => EngineCommand::SetEffectMask {
            effect_uuid: uuid.clone(),
            mask,
        },
        MaskOwner::Layer(deck) => EngineCommand::SetLayerMask {
            deck_uuid: deck.clone(),
            mask,
        },
    });
}

/// The **Mask** row under an effect: its shape, feather and Invert, and
/// drawing it on the picture.
pub(super) fn render_mask_row(
    ui: &mut egui::Ui,
    effect: &str,
    data: &UIData,
    actions: &mut UIActions,
) {
    render_row(ui, &MaskOwner::Effect(effect.to_string()), &EFFECT_WORDS, data, actions);
}

/// A layer's own mask (Input Settings → **Mask**): a shape cut out of the
/// layer — or, inverted, all of it but the shape — drawn on the picture.
pub(super) fn render_layer_mask_row(
    ui: &mut egui::Ui,
    deck_uuid: &str,
    data: &UIData,
    actions: &mut UIActions,
) {
    render_row(ui, &MaskOwner::Layer(deck_uuid.to_string()), &LAYER_WORDS, data, actions);
}

fn render_row(
    ui: &mut egui::Ui,
    owner: &MaskOwner,
    words: &Words,
    data: &UIData,
    actions: &mut UIActions,
) {
    let mask = owner.mask(data);
    let current = tool_of(mask);
    let drawing = editing(ui.ctx()).filter(|e| e.owner == *owner);
    ui.horizontal_wrapped(|ui| {
        ui.label(words.label).on_hover_text(words.hover);
        if ui
            .selectable_label(current.is_none() && drawing.is_none(), "None")
            .clicked()
        {
            set_mask(actions, owner, None);
            set_editing(ui.ctx(), None);
        }
        for (tool, label, hover) in [
            (
                Tool::Rectangle,
                "Rectangle",
                "A rectangle — drag on the picture to draw it; Shift for a square",
            ),
            (
                Tool::Ellipse,
                "Ellipse",
                "An ellipse — drag on the picture to draw it; Shift for a circle",
            ),
            (
                Tool::Draw,
                "Draw",
                "An outline drawn by hand on the picture",
            ),
        ] {
            let chosen = drawing
                .as_ref()
                .map_or(current == Some(tool), |d| d.tool == tool);
            if ui
                .selectable_label(chosen, label)
                .on_hover_text(hover)
                .clicked()
            {
                if let Some((shape, placed)) = shaped(tool, mask) {
                    set_mask(
                        actions,
                        owner,
                        Some(EffectMask {
                            shape,
                            feather: mask.map_or(0.0, |m| m.feather),
                            invert: mask.is_some_and(|m| m.invert),
                            placed,
                        }),
                    );
                }
                start(ui.ctx(), owner, tool, data);
            }
        }
    });
    let Some(mask) = mask else {
        if drawing.is_some() {
            ui.label(
                egui::RichText::new("Drag on the picture above to draw it")
                    .small()
                    .weak(),
            );
        }
        return;
    };
    ui.horizontal_wrapped(|ui| {
        let mut feather = mask.feather;
        let slider = ui
            .add(
                egui::Slider::new(&mut feather, 0.0..=300.0)
                    .text("Feather")
                    .suffix(" px"),
            )
            .on_hover_text("How soft the edge is, in pixels of a 1080-line picture");
        // One drag, one step to undo.
        if slider.dragged() {
            actions.session.gesture_active = true;
        }
        if slider.changed() {
            set_mask(
                actions,
                owner,
                Some(EffectMask {
                    feather,
                    ..mask.clone()
                }),
            );
        }
        let mut invert = mask.invert;
        if ui
            .checkbox(&mut invert, "Invert")
            .on_hover_text(words.invert)
            .changed()
        {
            set_mask(
                actions,
                owner,
                Some(EffectMask {
                    invert,
                    ..mask.clone()
                }),
            );
        }
        if drawing.is_some() {
            if ui.button("Done").clicked() {
                set_editing(ui.ctx(), None);
            }
        } else if ui
            .button("Redraw")
            .on_hover_text("Draw it again on the picture")
            .clicked()
        {
            start(ui.ctx(), owner, current.unwrap_or(Tool::Rectangle), data);
        }
    });
}

/// The drawing is over: the picture moves its layer again.
pub(super) fn done(ctx: &egui::Context) {
    set_editing(ctx, None);
}

/// What a drag on the Input Settings picture is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Picture {
    /// The layer's: it moves and resizes it.
    Layer,
    /// A mask's, being drawn: the hint and "Done drawing" go under it.
    Mask,
    /// A mask's whose drawing ended under it: nobody's, till it is let go.
    Spent,
}

/// While a mask is being drawn: its outline on the picture `response`
/// shows, and a drag there draws it — the picture is then not also to move
/// the layer. The picture is of the layer `deck` of the channel `ch_idx`
/// (or of the channel) — or `a_screens`: a screen's own picture, not the
/// frame a mask is in. The drawing is over, here, when its mask is not of
/// that (KJ, 4 Dec 2026: a mask picked for one input was drawn on every
/// other, and none could be moved), on a screen's picture, when the picture
/// was not there the frame before, when a mask that was there has gone, in
/// another show, and at Esc.
pub(super) fn handle_preview(
    ui: &egui::Ui,
    response: &egui::Response,
    (ch_idx, deck): (usize, Option<&DeckUIInfo>),
    a_screens: bool,
    data: &UIData,
    actions: &mut UIActions,
) -> Picture {
    let ctx = ui.ctx();
    let now = frame(ctx);
    // Held on the picture from the press on: egui calls it a drag only once
    // it has moved.
    let held = response.is_pointer_button_down_on() || response.dragged();
    // A press begun as a mask's: not the layer's while it lasts.
    let not_drawing = |ctx: &egui::Context| {
        let masks = ctx
            .data(|d| d.get_temp::<u64>(mask_press_id()))
            .is_some_and(|seen| now.saturating_sub(seen) <= 1);
        if masks && (held || response.drag_stopped()) {
            ctx.data_mut(|d| d.insert_temp(mask_press_id(), now));
            return Picture::Spent;
        }
        ctx.data_mut(|d| d.remove::<u64>(mask_press_id()));
        Picture::Layer
    };
    let Some(mut edit) = editing(ctx) else {
        return not_drawing(ctx);
    };
    let mask = edit.owner.mask(data);
    edit.had |= mask.is_some();
    let place = (ch_idx, deck.map(|d| d.uuid.clone()));
    if a_screens
        || edit.place.as_ref().is_some_and(|began| *began != place)
        || now.saturating_sub(edit.seen) > 1
        || !edit.owner.is_of(ch_idx, deck, data)
        || (edit.had && mask.is_none())
        || edit.show != data.show_folder
        || ui.input(|i| i.key_pressed(egui::Key::Escape))
    {
        set_editing(ctx, None);
        return not_drawing(ctx);
    }
    edit.seen = now;
    edit.place = Some(place);
    ctx.data_mut(|d| {
        if held {
            d.insert_temp(mask_press_id(), now);
        } else if !response.drag_stopped() {
            d.remove::<u64>(mask_press_id());
        }
    });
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
        edit.drag = origin.map(to_uv).into_iter().collect();
    }
    if response.dragged() {
        if let Some(pos) = response.interact_pointer_pos() {
            let p = to_uv(pos);
            let far_enough = edit
                .drag
                .last()
                .is_none_or(|q| (p[0] - q[0]).hypot(p[1] - q[1]) > 0.004);
            match edit.tool {
                Tool::Draw if far_enough => edit.drag.push(p),
                Tool::Draw => {}
                Tool::Rectangle | Tool::Ellipse => {
                    if edit.drag.is_empty() {
                        edit.drag.push(p);
                    }
                    edit.drag.truncate(1);
                    edit.drag.push(p);
                }
            }
        }
    }
    let square = ui.input(|i| i.modifiers.shift);
    let drawn = drawn_shape(&edit, square, rect.size());
    // Where the mask there is, is in the frame (it is on the layer's
    // picture, which may have been moved since it was drawn).
    let in_frame = edit.owner.in_frame(data);
    // The frame the button goes down on the picture: the layer as it is
    // placed in THIS picture is what the stroke is drawn on (egui tells of
    // the drag a frame or more later, and its first point is from here).
    if held && !edit.pressed {
        edit.pressed = true;
        edit.drawn_on = edit.owner.layer_placed(data);
        edit.feather_then = mask.map_or(0.0, |m| m.feather * in_frame.stretch());
    }
    if response.drag_stopped() {
        if let Some(shape) = drawn.clone() {
            // Drawn on the frame as it is seen: sent with how the layer was
            // placed in the picture when the button went down (the layer
            // may be moved — over the API — while it is drawn, or before
            // this arrives). Its edge about as soft
            // on the screen as the one before: exactly, where the layer has
            // been scaled evenly since that one was drawn.
            set_mask(
                actions,
                &edit.owner,
                Some(EffectMask {
                    shape,
                    feather: edit.feather_then,
                    invert: mask.is_some_and(|m| m.invert),
                    placed: edit.drawn_on.clone(),
                }),
            );
        }
        edit.drag.clear();
    }
    // Let go — whatever came of the stroke: the next is of its own frame.
    if !held {
        edit.pressed = false;
        edit.drawn_on = None;
    }

    // The shape as it is being drawn, or as it is — where it is now.
    match (&drawn, mask) {
        (Some(shape), _) => outline(ui, rect, shape, &Affine::IDENTITY),
        (None, Some(mask)) => outline(ui, rect, &mask.shape, &in_frame),
        (None, None) => {}
    }
    set_editing(ui.ctx(), Some(edit));
    Picture::Mask
}

/// The shape the drag so far draws: from where it started to where it is
/// (a square or a circle on the screen with Shift), or the outline passed.
fn drawn_shape(edit: &Editing, square: bool, screen: egui::Vec2) -> Option<MaskShape> {
    match edit.tool {
        Tool::Draw => (edit.drag.len() >= 3).then(|| MaskShape::Path {
            points: edit.drag.clone(),
        }),
        Tool::Rectangle | Tool::Ellipse => {
            let (&[x0, y0], &[x1, y1]) = (edit.drag.first()?, edit.drag.last()?);
            let (mut width, mut height) = (x1 - x0, y1 - y0);
            if square {
                // Equal on the screen: the longer side, in each axis's units.
                let side = (width.abs() * screen.x).max(height.abs() * screen.y);
                width = side / screen.x.max(1.0) * width.signum();
                height = side / screen.y.max(1.0) * height.signum();
            }
            let area = EffectMask {
                shape: if edit.tool == Tool::Rectangle {
                    MaskShape::Rectangle {
                        x: x0,
                        y: y0,
                        width,
                        height,
                    }
                } else {
                    MaskShape::Ellipse {
                        x: x0,
                        y: y0,
                        width,
                        height,
                    }
                },
                feather: 0.0,
                invert: false,
                placed: None,
            };
            area.sanitized().map(|m| m.shape)
        }
    }
}

/// The mask's outline over the picture: each of its points where
/// `in_frame` says it is in the frame (a mask on a layer's picture is
/// where the layer is; a rectangle on a layer that is turned is turned).
fn outline(ui: &egui::Ui, rect: egui::Rect, shape: &MaskShape, in_frame: &Affine) {
    let at = |x: f32, y: f32| {
        let [x, y] = in_frame.apply([x, y]);
        rect.left_top() + egui::vec2(x * rect.width(), y * rect.height())
    };
    let stroke = egui::Stroke::new(1.5, egui::Color32::from_rgb(255, 210, 60));
    let painter = ui.painter_at(rect);
    match shape {
        MaskShape::Rectangle {
            x,
            y,
            width,
            height,
        } => {
            let corners = vec![at(*x, *y), at(x + width, *y), at(x + width, y + height), at(*x, y + height)];
            painter.add(egui::Shape::closed_line(corners, stroke));
        }
        MaskShape::Ellipse {
            x,
            y,
            width,
            height,
        } => {
            let points: Vec<egui::Pos2> = (0..64)
                .map(|i| {
                    let t = i as f32 / 64.0 * std::f32::consts::TAU;
                    at(
                        x + width * (0.5 + 0.5 * t.cos()),
                        y + height * (0.5 + 0.5 * t.sin()),
                    )
                })
                .collect();
            painter.add(egui::Shape::closed_line(points, stroke));
        }
        MaskShape::Path { points } => {
            let points: Vec<egui::Pos2> = points.iter().map(|p| at(p[0], p[1])).collect();
            painter.add(egui::Shape::closed_line(points, stroke));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edit(tool: Tool, drag: Vec<[f32; 2]>) -> Editing {
        Editing {
            owner: MaskOwner::Effect("fx".into()),
            tool,
            drag,
            pressed: false,
            drawn_on: None,
            feather_then: 0.0,
            seen: 0,
            had: false,
            show: std::path::PathBuf::new(),
            place: None,
        }
    }

    /// A screen put on the picture with a mask's stroke under way (picked
    /// by a key, the button held): the drawing is over, and the stroke is
    /// nobody's — it does not go on as the layer's, which would jump by all
    /// the stroke had gone.
    #[test]
    fn a_screen_on_the_picture_ends_the_drawing_and_its_stroke_is_nobodys() {
        use egui_kittest::kittest::Queryable;
        let data = std::rc::Rc::new(UIData::test_fixture());
        let deck = data.channels[0].decks[0].clone();
        let owner = MaskOwner::Effect(deck.effects[0].0.clone());
        let a_screens = std::rc::Rc::new(std::cell::Cell::new(false));
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(400.0, 300.0))
            .build_ui_state(
                {
                    let (data, a_screens) = (data.clone(), a_screens.clone());
                    move |ui, took: &mut Vec<(Picture, usize)>| {
                        let (_, response) = ui.allocate_exact_size(
                            egui::vec2(320.0, 180.0),
                            egui::Sense::click_and_drag(),
                        );
                        response.widget_info(|| {
                            egui::WidgetInfo::labeled(egui::WidgetType::Other, true, "Picture")
                        });
                        let mut actions = UIActions::new();
                        let picture = handle_preview(
                            ui,
                            &response,
                            (0, Some(&deck)),
                            a_screens.get(),
                            &data,
                            &mut actions,
                        );
                        took.push((picture, actions.commands.len()));
                    }
                },
                Vec::new(),
            );
        harness.run();
        start(&harness.ctx, &owner, Tool::Draw, &data);
        harness.run();
        assert_eq!(harness.state().last().map(|t| t.0), Some(Picture::Mask));
        let picture = harness.get_by_label("Picture").rect();
        let at = |x: f32| picture.left_top() + egui::vec2(x * picture.width(), 90.0);
        harness.hover_at(at(0.2));
        harness.run();
        harness.drag_at(at(0.2));
        harness.run();
        harness.hover_at(at(0.4));
        harness.run();
        assert_eq!(harness.state().last().map(|t| t.0), Some(Picture::Mask));
        // The screen, the button still down; the stroke goes on.
        a_screens.set(true);
        let from = harness.state().len();
        for x in [0.5, 0.6, 0.7] {
            harness.hover_at(at(x));
            harness.run();
        }
        assert!(
            harness.state()[from..].iter().all(|t| t.0 == Picture::Spent),
            "held: nobody's, {:?}",
            &harness.state()[from..]
        );
        harness.event(egui::Event::PointerButton {
            pos: at(0.7),
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        });
        harness.run();
        assert_eq!(
            harness.state().last().map(|t| t.0),
            Some(Picture::Layer),
            "let go: the layer's again"
        );
        assert!(
            harness.state().iter().all(|t| t.1 == 0),
            "and no mask set by a stroke that was not finished"
        );
        assert!(editing(&harness.ctx).is_none(), "the drawing is over");
    }

    /// A stroke is of the picture the button went down on: the layer moved
    /// (over the API) between the press and the frame egui calls it a drag,
    /// and again before the button is let go, the mask is sent with how the
    /// layer was placed — and how soft the mask there looked — at the
    /// press. A click sets nothing, and the stroke after it is of its own
    /// press.
    #[test]
    fn a_stroke_is_kept_with_how_its_layer_was_placed_when_the_button_went_down() {
        use egui_kittest::kittest::Queryable;
        let placed_at = |x: f32| Placement {
            pos: [x, 0.25],
            scale: [0.5, 0.5],
            rotation: 0.0,
            flip: [false, false],
        };
        let scaled = |by: f32| Affine { a: by, b: 0.0, tx: 0.0, c: 0.0, d: by, ty: 0.0 };
        let mut fixture = UIData::test_fixture();
        let deck = fixture.channels[0].decks[0].clone();
        let effect = deck.effects[0].0.clone();
        let owner = MaskOwner::Effect(effect.clone());
        // A mask there already, its edge 12 soft — seen half as big.
        fixture.effect_masks.insert(
            effect.clone(),
            EffectMask {
                shape: MaskShape::Rectangle { x: 0.1, y: 0.1, width: 0.2, height: 0.2 },
                feather: 12.0,
                invert: false,
                placed: Some(Vec::new()),
            },
        );
        let data = std::rc::Rc::new(std::cell::RefCell::new(fixture));
        let stands = |x: f32, seen: f32| {
            let mut data = data.borrow_mut();
            data.layer_placed.insert(deck.uuid.clone(), vec![placed_at(x)]);
            data.mask_frames.insert(effect.clone(), scaled(seen));
        };
        stands(0.25, 0.5);
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(400.0, 300.0))
            .build_ui_state(
                {
                    let (data, deck) = (data.clone(), deck.clone());
                    move |ui, sent: &mut Vec<EngineCommand>| {
                        let (_, response) = ui.allocate_exact_size(
                            egui::vec2(320.0, 180.0),
                            egui::Sense::click_and_drag(),
                        );
                        response.widget_info(|| {
                            egui::WidgetInfo::labeled(egui::WidgetType::Other, true, "Picture")
                        });
                        let mut actions = UIActions::new();
                        handle_preview(ui, &response, (0, Some(&deck)), false, &data.borrow(), &mut actions);
                        sent.append(&mut actions.commands);
                    }
                },
                Vec::new(),
            );
        harness.run();
        start(&harness.ctx, &owner, Tool::Rectangle, &data.borrow());
        harness.run();
        let picture = harness.get_by_label("Picture").rect();
        // (Down the picture as it goes across: a shape has a height.)
        let at = |x: f32| picture.left_top() + egui::vec2(x * picture.width(), x * picture.height());
        let let_go = |harness: &mut egui_kittest::Harness<'_, Vec<EngineCommand>>, x: f32| {
            harness.event(egui::Event::PointerButton {
                pos: at(x),
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            });
            harness.run();
        };
        // The button down at 0.2, the layer at 0.25 …
        harness.hover_at(at(0.2));
        harness.run();
        harness.drag_at(at(0.2));
        harness.run();
        // … moved before the pointer has: no drag yet …
        stands(0.4, 1.0);
        harness.run();
        harness.hover_at(at(0.4));
        harness.run();
        // … and again before it is let go.
        stands(0.6, 2.0);
        harness.hover_at(at(0.6));
        harness.run();
        let_go(&mut harness, 0.6);
        let sent = std::mem::take(harness.state_mut());
        let [EngineCommand::SetEffectMask { effect_uuid, mask: Some(mask) }] = sent.as_slice() else {
            panic!("one mask set: {sent:?}");
        };
        assert_eq!(*effect_uuid, effect);
        assert_eq!(mask.placed, Some(vec![placed_at(0.25)]), "as the layer stood at the press");
        assert!((mask.feather - 6.0).abs() < 1e-4, "as soft as it looked then: {}", mask.feather);
        let MaskShape::Rectangle { x, width, .. } = mask.shape else {
            panic!("a rectangle: {:?}", mask.shape);
        };
        assert!((x - 0.2).abs() < 0.01 && (width - 0.4).abs() < 0.01, "from the press: {x} {width}");

        // A click: nothing set, and nothing of it kept.
        stands(0.1, 1.0);
        harness.hover_at(at(0.3));
        harness.run();
        harness.drag_at(at(0.3));
        harness.run();
        let_go(&mut harness, 0.3);
        assert!(harness.state().is_empty(), "a click sets no mask: {:?}", harness.state());
        // The stroke after it is of its own press.
        stands(0.7, 1.0);
        harness.run();
        harness.drag_at(at(0.3));
        harness.run();
        harness.hover_at(at(0.5));
        harness.run();
        let_go(&mut harness, 0.5);
        let sent = std::mem::take(harness.state_mut());
        let [EngineCommand::SetEffectMask { mask: Some(mask), .. }] = sent.as_slice() else {
            panic!("one mask set: {sent:?}");
        };
        assert_eq!(mask.placed, Some(vec![placed_at(0.7)]), "its own press's");
    }

    /// A layer's own mask is set on the layer; an effect's on the effect.
    #[test]
    fn a_layers_mask_goes_to_the_layer() {
        let mut actions = UIActions::new();
        let mask = EffectMask {
            shape: MaskShape::Ellipse {
                x: 0.3,
                y: 0.3,
                width: 0.4,
                height: 0.4,
            },
            feather: 0.0,
            invert: false,
            placed: None,
        };
        set_mask(&mut actions, &MaskOwner::Layer("dk000001".into()), Some(mask.clone()));
        set_mask(&mut actions, &MaskOwner::Effect("fx000001".into()), Some(mask));
        assert!(matches!(
            actions.commands.as_slice(),
            [
                EngineCommand::SetLayerMask { deck_uuid, mask: Some(_) },
                EngineCommand::SetEffectMask { effect_uuid, mask: Some(_) },
            ] if deck_uuid == "dk000001" && effect_uuid == "fx000001"
        ));
    }

    #[test]
    fn a_drag_draws_the_rectangle_from_corner_to_corner() {
        let shape = drawn_shape(
            &edit(Tool::Rectangle, vec![[0.6, 0.7], [0.4, 0.2]]),
            false,
            egui::vec2(160.0, 90.0),
        );
        match shape {
            Some(MaskShape::Rectangle {
                x,
                y,
                width,
                height,
            }) => {
                assert!((x - 0.4).abs() < 1e-6 && (y - 0.2).abs() < 1e-6);
                assert!((width - 0.2).abs() < 1e-6 && (height - 0.5).abs() < 1e-6);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn with_shift_the_ellipse_is_a_circle_on_the_screen() {
        let screen = egui::vec2(160.0, 90.0);
        let Some(MaskShape::Ellipse { width, height, .. }) = drawn_shape(
            &edit(Tool::Ellipse, vec![[0.1, 0.1], [0.3, 0.2]]),
            true,
            screen,
        ) else {
            panic!("an ellipse");
        };
        assert!((width * screen.x - height * screen.y).abs() < 1e-3);
    }

    /// A rectangle or an ellipse picked with nothing drawn yet is put in
    /// the middle of the PICTURE — a small layer in a corner gets it on
    /// itself, not in the middle of the frame where it is not: it is taken
    /// as drawn on a layer that fills the frame. Picked for a mask that is
    /// one of the two already, it is where that one is, drawn on the layer
    /// as that one was.
    #[test]
    fn a_shape_picked_is_put_in_the_middle_of_the_picture() {
        let middle = |shape: &MaskShape| {
            matches!(shape, MaskShape::Rectangle { x, y, width, height } | MaskShape::Ellipse { x, y, width, height }
                if (*x, *y, *width, *height) == (0.3, 0.3, 0.4, 0.4))
        };
        let (shape, placed) = shaped(Tool::Ellipse, None).expect("an ellipse");
        assert!(middle(&shape));
        assert_eq!(placed, Some(Vec::new()), "as on a layer that fills the frame");
        let small = Placement { pos: [0.25, 0.25], scale: [0.5, 0.5], rotation: 0.0, flip: [false, false] };
        let drawn = EffectMask {
            shape: MaskShape::Path { points: vec![[0.1, 0.1], [0.9, 0.1], [0.5, 0.9]] },
            feather: 0.0,
            invert: false,
            placed: Some(vec![small]),
        };
        let (shape, placed) = shaped(Tool::Rectangle, Some(&drawn)).expect("a rectangle");
        assert!(middle(&shape), "an outline has no rectangle to keep");
        assert_eq!(placed, Some(Vec::new()));
        for placed in [Some(vec![small]), Some(Vec::new()), None] {
            let there = EffectMask {
                shape: MaskShape::Rectangle { x: 0.1, y: 0.2, width: 0.3, height: 0.4 },
                placed: placed.clone(),
                ..drawn.clone()
            };
            let (shape, as_placed) = shaped(Tool::Ellipse, Some(&there)).expect("an ellipse");
            assert_eq!(shape, MaskShape::Ellipse { x: 0.1, y: 0.2, width: 0.3, height: 0.4 });
            assert_eq!(as_placed, placed, "drawn on the layer as the mask was");
        }
        assert_eq!(shaped(Tool::Draw, None), None);
    }

    #[test]
    fn an_outline_needs_three_points() {
        let screen = egui::vec2(160.0, 90.0);
        assert!(drawn_shape(
            &edit(Tool::Draw, vec![[0.1, 0.1], [0.2, 0.2]]),
            false,
            screen
        )
        .is_none());
        assert!(matches!(
            drawn_shape(
                &edit(Tool::Draw, vec![[0.1, 0.1], [0.2, 0.2], [0.1, 0.3]]),
                false,
                screen
            ),
            Some(MaskShape::Path { .. })
        ));
    }
}
