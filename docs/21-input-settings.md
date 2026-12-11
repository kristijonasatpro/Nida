# Input Settings

The window vMix opens when an input is double-clicked. In Nida an input is a
**channel**, and the pictures stacked in it are its **layers**. Open it by:

- double-clicking a channel — an **Inputs** tile (Broadcast layout), a **Layers**
  row's name (VJ layout), a channel's name in the **Channels** panel, or
  the **Preview** picture;
- right-clicking a channel → **Settings…**;
- double-clicking a **deck card**, or **Adjust…** on it — the window opens with
  that layer picked;
- double-clicking a clip's name in the **Audio Mixer**, or **Input settings…**
  in its ⚙.

A channel holding one clip (a video or a sound file) opens on that clip's
**Playback** tab — what it does going on and off air — as vMix opens a video
input on its General tab; one holding one picture opens on its **Position**.

The window **follows the selection**: click another tile, channel or card and
it moves there. Drag it anywhere and resize it from its corner; close it with
its **×** or **Esc**. Inside it, drag the **dividers** — between the layer list
and the rest, and between the picture and the tabs — to make one part bigger;
**Controls: Beside / Below** puts the tabs beside the picture (as it opens)
or under it; the choice stays for every show, and after Nida restarts. Its
settings are named in large, light text and the sections in larger, and the
sliders take the width there is, for fine moves. Files, cameras and streams
dropped on it go into its
channel as a new top layer; an effect dragged from the Library onto it goes on
whatever it is editing.

## Layers

Down the left: the channel's **result** (every layer composited), then the
channel itself, then its layers, listed as Premiere lists its tracks: **the
layer in front at the top**, Layer 1 at the back at the bottom, each higher
one drawn over it. Every list of a channel's layers — the Channels panel, the
Layers panel's rows, the chips on its tile — puts the layer in front first.
Files dropped together keep their order: the first is in front.

| On a layer's row | |
|---|---|
| Click | Edit this layer |
| ☑ | Shown — untick to hide it, keeping all its settings |
| ⏶ ⏷ | Move up, in front of the layer above it / down, behind the layer below it |
| 🗑 | Delete the layer |
| Right-click | Take this layer alone to Main or a bus, **Copy position** / **Paste position**, copy, paste |

**+ Add layer** opens the [Add Input](23-adding-inputs.md) window for this
channel, with the same kinds as a new input — a clip, a picture, a camera,
NDI, a screen, a stream, a colour, a generator, **another input** — and adds
what is chosen on top.

### Another input as a layer

**+ Add layer → Another input** puts another input's picture into this one as
a layer — the same clip on a second input with its own background and at its
own size, say, without adding the clip again. It is drawn once and shown in
both, so nothing is decoded or rendered twice, and it is this frame's picture
in both. Size and place it with Crop and Transform like any layer; where the
input is clear (a fitted clip's bars) the layers under it show. An input that
already shows this one, itself or through another, is greyed out: the two
would show each other round a loop. (It is a channel [tap](09-streaming-and-io.md#program-tap),
listed in the layer's Source as **🔁** and the input's name.)

Deleting the input takes the layers showing it in other inputs with it — one
**Undo** brings both back. A layer whose input is not in the show (a show
saved with it gone) draws nothing, its border and effects included.

## A layer

The right side shows a **preview** — the layer alone, the channel, the Main
output or any screen. **Drag** the picture to move it. To resize it, **drag a
corner** of its outline — the opposite corner stays where it is, and the
pointer changes over a corner — or **Shift-drag** or **scroll**; **Reset
position & size** puts it back. The outline shows what shows of the picture —
what the crop keeps — even when its edges are transparent.

**Snapping**, as Apple's apps line things up: a dragged layer's edges and
centre snap to the frame's edges and middle and to the other layers' edges and
centres, and a yellow guide shows each line it met. Resizing snaps to full
size and to the width of another layer. Hold **⌘** while dragging to place it
freely.

| Tab | |
|---|---|
| **Source** | How the picture is scaled into the frame — **Fit** (all of it, the rest transparent: a 9:16 phone clip stands in the middle with nothing either side), **Fill** (fills the frame, cutting the edges), **Stretch**, **Center** (its own size) — how often and how large the layer is drawn, a capture's or tap's controls (a tap's: which input it shows, and **Transparent** — off flattens it over black), and a generator's own parameters with a Reset. New pictures and videos come in fitted |
| **Position** | Opacity, blend mode, **Crop** (left, right, top, bottom, feather), **Border** and **Transform** (position, scale — or separate X / Y — rotation, and **Flip horizontal** / **Flip vertical** for a webcam that comes in mirrored or a camera hung upside down; a crop is mirrored with the picture). **Copy position** / **Paste position** carry crop, border and transform to another layer, of this channel or any other |
| **Playback** | For a video or sound file: what it does **on air** (below), then play / pause, scrub, speed, loop, in and out points. A sound file has only this tab |
| **Colour** | **Colour correction** (brightness, contrast, saturation, hue, gamma), **Colour balance** (red, green, blue of the shadows, midtones and highlights — vMix's lift, gamma, gain) and **Levels** |
| **Key** | **Green screen** (a person in front of a green or blue screen — see [Green screen](#green-screen)), **Chroma key** (one flat colour made transparent: a graphic's background) and **Luma key** (dark — or, inverted, bright — parts). Beside a colour — and every colour setting — **Pick**, then click the colour in the picture (or anywhere on the screen) to take it (macOS) |
| **Effects** | Every other effect, run top to bottom: on / off, ⏶ ⏷ to run earlier or later, **Remove**, and each one's controls. **+ Add effect** lists the Library's effects; type to find one |

A tab's effect that is not there yet has a button to add it.

### On air

A clip added to Nida waits on its first frame; it does not start by itself.
What it does as it goes **on air** — on Main, or on a bus's Program, on its own
or as a layer of a channel that is there — is set at the top of its
**Playback** tab, as in vMix:

| | |
|---|---|
| **Play when it goes on air** (Auto Play) | It starts playing as it is cut or faded there |
| **Pause when it comes off air** (Auto Pause) | It stops as it leaves |
| **Back to the start when it comes off air** (Auto Restart) | It goes back to its in-point, ready for next time |
| **Sound on while on air** (Audio Auto) | Its sound switches on with it and off when it leaves, fading with a fade — see [Audio Mixer](16-audio-mixer.md#audio-auto). **On air on** picks where it looks: Main or any bus, Main only, or one bus |

**Starts and stops on** picks where on air counts for the first three:
**Main or any bus** (the default: cut to the LED's bus, it plays there without
touching the stream), or **Main only** (on a bus it neither starts nor stops
by itself — one left on a bus still stops when Main leaves it).

All four are on for a new clip. They are saved with the clip (the first three
in the scene, Audio Auto with the mixer). **Loop** decides what it does at its
end: loop, play once and stop, or hold the last frame.

### Blend

**Blend with layers below** mixes the layer with the layers under it in its
channel — so Layer 1, with nothing under it, has none. **Blend over Main**
(an overlay channel) or **Blend over the channels below** (the layered mixer)
blends the whole channel: a logo or title drawn on black shows only its light
parts with **Screen** or **Add**. A PNG with a transparent background needs
neither — its transparency is kept, and so are the empty sides a fitted
picture leaves.

### Border

Tick **Border** for a coloured edge round the layer, as vMix's layer border:
**Colour** (with its opacity), **Thickness** and **Roundness** — rounded
corners cut the picture's corners away too; at its top, the ends are fully
round. **Circle** makes it the largest circle inside what the crop keeps,
centred, border and all: a speaker in a ringed circle, as podcasts show
them, whatever shape the crop is (Thickness 0 for a circle with no ring).
The border runs round what the crop keeps, just inside its edge. Its sizes
are pixels of a 1080-line picture whatever the resolution, measured before
Transform, so a picture shrunk to a third shows a 6 px border as 2 px.

### Frame

**Frame** puts the layer's picture in a moving frame, as stream overlays
do — a slide, a PowerPoint or a camera in a HUD frame, a neon outline, an
overlay with a tab for a name. Pick one from the list (**None** takes it
away). The frame's window is the whole picture, a light going round it:
most frames are drawn over the picture's edge and leave the picture as it
is; some (HUD lines, Stepped neon, Neon ring) start with the picture made
a little smaller, inside the frame.

There are twelve. **HUD frame** is a picture of a frame — gunmetal,
screws, light strips. The others are drawn of lines of light: **HUD
lines**, **Neon double**, **Two-tone neon**, **Stepped neon**, **Neon
arrows**, **White neon**, **Flare**, **Electric**, **Silver deco**,
**Stream overlay** (a solid band, with a dark tab above its bottom edge
for a name) and **Neon ring** (the picture in a circle).

The frame belongs to the layer: drag or resize the layer and picture and
frame go together, and the channel's **Layout** templates (Side by side,
PiP…) place framed layers as any other — slides in one frame, the speaker
in another. It holds what shows of the layer's picture, and finds that
itself, each frame: what **Crop** keeps — crop the layer and the frame
closes round the part that is left — and as much of a picture cropped in
the input it is repeated from (🔁), or of a picture that does not fill its
layer. A layer with nothing showing has no frame either. Its settings are
under the list:

- **Size** — how much of the picture's place the frame's window takes. 1,
  as it comes, is all of it; smaller, frame and picture shrink toward the
  middle and the layer is clear round them, so what is under it shows — a
  Broadcast background as the input's bottom layer makes the whole stage.
- **Shape** — the window's shape: **As the picture**, or 16:9, 4:3, 1:1,
  9:16 — a square or upright speaker box without Crop. Beside a window
  narrower than the picture the layer is clear.
- **Fill the frame** — where the window's shape is not the picture's: off,
  the whole picture shows inside the window (nothing of a slide is lost;
  the HUD frame backs the room left with black, a line frame leaves it
  clear); on, the picture covers the window, its edges cut.
- **Picture inside the frame** — off, the picture fills the window and the
  frame lies over its edge: the HUD frame's band hides the picture's
  outermost few per cent, and a line frame covers what is outside its
  outline. On, the picture is made smaller to fit inside the frame — the
  HUD frame's opening, or a line frame's outline, cut to its shape — so
  nothing of a slide is under the frame. HUD lines and Stepped neon start
  with it on; the Neon ring with it and Fill the frame on.
- **Backing** (the line frames) — the dark plate outside the frame's
  outline, behind its lines and marks, which makes the frame a thing that
  holds the picture. At 0 there is none: the picture shows there dimmed —
  or, the picture inside the frame, nothing does, and what is under the
  layer shows (as the Neon ring starts).
- **Frame colour** — the colour of the lines, or of the HUD frame's
  lights; the frames of two colours have a **Second colour**. **Frame
  size** — how thick the lines, or the HUD frame's band, are. **Marks**
  (HUD lines) — the band of marks above and below its outline; 0 for none.
- **Animation** — the light: **A light going round**, **Two lights going
  round**, **Two lights, opposite ways**, **Three lights going round**,
  **Breathing**, or **Still** for none — with its **Light colour**,
  **Light size** and **Glow**. **Speed** is how fast it all moves; 0
  stands still.

Another frame picked in its place keeps the settings changed on the first.
Over the API: `{"SetLayerFrame": {"deck_uuid": "…", "frame": "frame_hud"}}`
to `POST /api/command` (`"frame": null` takes it away); `GET
/api/state/registry` lists them under `frames`, and the frame's settings are
set as any effect's.

### Masks

Every effect but Crop and Transform — a colour change, a key, a blur — has a
**Mask** row under it: **None**, **Rectangle**, **Ellipse** or **Draw**. With
a mask the effect shows only inside the shape: blur a face, recolour one
corner, key only part of the picture. **Invert** puts it outside instead.

Picking **Rectangle** or **Ellipse** puts one in the middle; drag on the
picture above to draw it where it should be (hold **Shift** for a square or a
circle). **Draw** traces an outline by hand as you drag — up to 64 points,
simplified when it is longer. **Feather** softens the edge: the width of the
fade across it, in pixels of a 1080-line picture, half inside the shape and
half out. The outline shows on the picture while you draw; **Done** — in the
mask's row, or **Done drawing** under the picture — or **Esc** finishes, and
**Redraw** draws it again. While a mask is being drawn the drag draws it and
does not move the layer. Picking another layer or another input finishes it
too — a mask is drawn only on the picture of the layer it belongs to — and so
does closing the window, showing a screen on the picture, undoing the mask, or
opening another show.

A mask on a layer's effect is **on the layer's picture**: it is drawn where
you see it, and from then on it moves, scales, turns and mirrors with the
layer. A key kept to one person on a green screen stays round that person
when the layer is made small and put in a corner; a blur over a face stays on
the face. Its soft edge scales with it. (An input's or Main's effect has no
picture to move: its mask stays where it is in the frame. On a layer whose
Transform repeats or mirrors the picture across the frame — **Wrap** — the
mask goes with the whole pattern, and is not itself repeated (draw it on the
middle copy). Where a
modulation moves the layer, the mask goes where the layer is set to be, not
with the modulation on top.)

A mask is kept with the show and copied with its effect
(`PUT /api/effects/{uuid}/mask` sets or clears it).

### Mask (the layer's own)

Under Transform, **Mask** cuts a shape out of the layer itself, so what is
under it shows through: a window in a full-screen graphic for a camera
behind it, a hole for a logo below. The same shapes as an effect's mask —
**Rectangle**, **Ellipse** (Shift for a circle) or **Draw**, drawn on the
picture — with **Feather** for a soft edge that fades the layer out rather
than darkening it. **Invert** keeps only the shape instead, the rest of the
layer gone. **None** takes it away.

The shape is drawn where you see it in Input Settings, and is **on the
layer's picture** from then on: move the layer, make it smaller, turn or
mirror it, and its mask goes with it — a shape drawn round a person stays
round that person. A rectangle or an ellipse picked before anything is drawn
appears in the middle of the picture, wherever the layer is. It goes through
everything on the layer — its effects, its border — and is kept with the
show (`PUT /api/decks/{uuid}/mask` sets or clears it). For a circle with a
ring round it, the Border's **Circle** is simpler.

Shows saved before masks went with their layers open looking the same, to
the pixel: each mask is taken as drawn on its layer as the layer stands when
the show is opened, and goes with it from there.

Over the API a mask's positions are UV of the frame as it is seen at that
moment (0, 0 the top left; 1, 1 the bottom right), and it is taken as drawn
on the layer as it is placed then. `GET /api/state` shows each mask as it
was drawn, with `placed` — how the layer was placed at that moment (each of
its Transforms: `pos`, `scale`, `rotation`, `flip`) — and, as
`mask_in_frame`, where a point of the mask is in the layer's frame now:
`[a, b, tx, c, d, ty]`, the point (x, y) at (a·x + b·y + tx, c·x + d·y +
ty). A mask put back with its `placed` is the same mask.

### Green screen

For a person in front of a lit green or blue screen — a presenter, a
sign-language interpreter put in a corner of the picture. On the **Key** tab,
**+ Green screen**, then **Take the screen from the picture**: Nida looks
at the picture the key is given, finds the screen in it — the one strong
colour a good part of it has — and sets **Screen colour** to its middle and
**Dim or shaded screen** to what takes its dimmest part (a darker corner, a
shadow with screen all about it; not the person's edge). That is usually
all there is to do. (It takes the strongest colour that fills a good part of
the picture for the screen: pressed on a picture with no screen but a red
wall, it would take the wall.) A notice says so when none is found; then
**Pick** beside **Screen colour** and click the screen in the picture, where
it is neither its brightest nor its darkest. The layer has to be drawn — on
Preview, on air, or its settings open — and the key on.

The key is how much of the screen's light is in each pixel, not how near the
pixel's colour is to the screen's. So grey, white and black clothes stay
solid whatever is set; a pixel part screen and part person — the edge of a
shirt, of a face — is part transparent, a little fuller than it truly is
(what is nearly solid is made solid: **Clip white**); and the screen's light
on the person (a green edge on a shoulder, a cast through hair) is taken out
of what is kept.

The key goes on the layer that is the camera. On a whole input of several
layers (its Key tab with no layer picked) and on Main, no key works yet:
what is keyed away stays as a veil.

**Draw over the screen** takes the screen from a part of the picture you
choose: press it, then drag once over the screen in the picture above
(**Show: This layer**). The key takes its colour, and how dim it gets, from
what the stroke covers and nothing else — across the screen from its bright
side to its dark one; or over its darkest part alone, where a veil of it is
left (a screen brighter than the colour taken always goes). One stroke and
it is done; Esc or **Cancel** leaves it. While the stroke is waited for the
picture above shows the layer **unkeyed** — the screen is there to draw
over — and keyed again as the stroke ends; so it does while the colour
sampler of **Pick** beside Screen colour is open. Only that picture: the
layer itself stays keyed, on air or off, and no output changes. What is
shown is the picture the key is given, and the stroke is read from that
same picture at the places drawn.

| Setting | What it does |
|---|---|
| **Screen colour** | The screen, picked from the picture |
| **View matte** | Shows what is kept in white and what goes in black, in place of the picture. Look here first. Grey where the screen should be black is a veil over everything behind — a faint tint that ends in a straight line at the side of the picture; grey inside the person is a hole |
| **Dim or shaded screen** | How much dimmer than the colour picked the screen may be and still go altogether: its darker corner, the person's shadow on it. Raise it till the screen is black in the matte. (A screen washed out — lit so hard it is pale — is not dimmer but whiter, and this does not take it: light it less, or raise **Clip black**.) What it costs: something dark half in front of the screen looks the same as the screen in shadow, so the higher it is, the more of dark hair's finest edge goes |
| **Clip black** | What is nearly gone is made gone: raise it to clear the last grey from the screen |
| **Clip white** | What is nearly solid is made solid: lower it to close a hole in the person; raise it for a softer, truer edge |
| **Tolerance** | How far from the screen's own hue still counts as screen. Raise it for a screen that is not one green all over; lower it when something yellow-green or blue-green of the person's goes see-through |
| **Shrink (+) or grow (−) the edge**, **Soften the edge** | The matte's edge moved in or out and blurred, in pixels of a 1080-line picture. Both at 0 cost nothing; used, they are most of what the key costs the GPU |
| **Spill removal** | How much of the screen's light is taken off the person |

What is outside the screen — a light stand, the studio beyond its edge — is
cut away with the layer's [Mask](#mask-the-layers-own) or its Crop.

What no key can tell from a single pixel, and how it comes out here: skin
half in front of the screen (a hand moving fast) is kept more solid than it
is, in the hand's colour, not green; a strand of fair hair a little fuller
than it is; a strand of black hair thinner (see **Dim or shaded screen**).
A camera that sends colour at half the picture's sharpness (4:2:0 — most
HDMI cameras and all phones' clips) limits how fine the edge can be.

What it adds to the time a frame takes, measured on a Mac mini (M4): on a
3840 × 2160 layer 1.7 ms, as Chroma key does (1.5), and 4 to 6 ms with the
edge softened or shrunk; on a 1920 × 1080 layer 0.5 ms, and 1.2 to 1.7.

**Chroma key** is still there for what it suits: one flat colour made
transparent, a graphic's background.

API: `{"KeyScreenFromPicture": {"effect_uuid": "…"}}` to `POST /api/command`
does what the button does — its answer says it was asked for; what came of
it is in a notice a frame or two later, and in the key's settings. With
`"points": [[x, y], …]` — each 0–1 across and down the picture — it does
what **Draw over the screen** does: the screen is what those points cover.
`{"ViewKeyAsGiven": {"effect_uuid": "…", "for_ms": 1500}}` has the key keep
a copy of the picture it is given for that long (3000 at the most; 0 ends
it now), which the control window shows in the layer's place — what the
window asks, again and again, while a stroke or a pick is waited for. It
ends by itself, no show keeps it, and no output shows it.

### Copy and paste

Crop, Border and Transform each have **Copy** and **Paste**: copy one layer's
transform, say, and paste it on a layer of this channel or any other, leaving
that layer's crop and border as they are. **Copy position** / **Paste
position** (at the top of Position, and in the right-click menu of a layer
row, a deck card or an input's deck) carry all three at once. The Paste
buttons light up once there is something of theirs to paste.

### Reset

Crop, Border and Transform each have a **Reset**, and so has every colour,
key and other effect. **Reset all** on the Position tab puts crop, border,
transform, opacity and blend back to how a new layer starts.

### Reset input

A camera or capture layer's right-click menu (a layer row, a deck card or an
input's deck) has **Reset input**, as vMix's Reset: the device is closed and
opened again — found afresh, in another USB port too, its formats read
again — at the format chosen, and the sound taken with it is opened again.
Its inputs keep its last picture for the moment it takes. The other layers
on that camera take it too: they share its capture. Use it
when a capture box's picture or sound has stuck after its source changed.

### What a camera sends

Under **📹 Camera picture**, a camera layer shows its **Signal** as its
pictures say: size, the rate they come at, pixel format, colour matrix and
the range they are read in — `1920×1200 · 60.00 fps · yuvs · BT.709 · video
range` for a Magewell. Three things are pointed out when they do not match:

- **Darks well below video black** in a picture read as video range: the
  source may send full range (an ATEM's USB picture does), its shadows
  crushed and whites clipped — **Read as Full** sets Colour range to Full.
  Check against a black and a white in its picture: some cameras put a
  little of their dark detail below video black.
- **Frames at another rate** than the camera was opened for, by more than
  2% — a source sending 50 fps to a camera opened for 60: **Use 1920×1080
  50p** (the format of its size nearest the rate its frames come at, when
  the camera offers one) opens it again at that; or set the source to the
  camera's rate.

- **Pictures that repeat**: "Of the about 60 frames a second arriving from
  this input, only about 30 are new pictures: each picture arrives twice." A
  camera that records at 25 or 30 frames a second with its HDMI output at 50
  or 60 sends every picture twice: the signal says 60, sixty frames arrive,
  nothing is dropped anywhere — and a camera move looks as at 30, wherever
  the picture goes. Nothing in the show can put back pictures that did not
  come; where it is the camera's doing, it is set on the camera (its
  recording or output frame rate). Nida tells it from the frames themselves
  as they are handed over — a frame sent again over a digital link is the
  same numbers, a new one is not — and only where same and new follow each
  other in a steady pattern for a couple of seconds. It says nothing of a
  picture that stands still, of slides, of a frame repeated now and then, or
  where it cannot tell for sure (a sender that changes its repeats a
  little). Cameras and capture devices; not NDI or stream inputs.

`GET /api/state` has it for each camera layer as `camera_signal`
(`repeats` there is `[new pictures, frames]` — `[1, 2]` for each picture
twice — present only where pictures repeat).

### Format

**Format**, under the camera's picture, is the size and rate the camera is
opened at: **Best**, or any it offers, as when adding it. Changed, the
camera is closed and opened again at it — its inputs keep its last picture
for the moment that takes — and every layer on that camera takes it: they
share its capture. A layer added later on that camera takes it too. It is
kept with the show; it is not a step **Undo** takes back.

Over the API: `SetCameraMode` with the layer's `deck_uuid` and a `mode` from
`GET /api/state/cameras` (`{"width":1920,"height":1080,"fps":50}`), or no
`mode` for its best.

## The whole channel

| Tab | |
|---|---|
| **General** | The channel's name (**Rename…**); Cut / Fade to Main, or an overlay's On / Off; the Overlay role; opacity and blend where they count (the layered mixer, or an overlay); Cut / Fade to every bus |
| **Layout** | vMix's layer templates: **Full screen**, **Side by side**, **Top and bottom**, **PiP top right**, **PiP bottom right**, **2 × 2 grid**. One click places the layers — Layer 1 first — by their transforms; then drag them to fine-tune. A layer without a Transform is left where it is |
| **Colour**, **Key**, **Effects** | As for a layer, on the channel's result |

Every change is an ordinary edit: **Undo** takes it back, and a drag on the
preview is one undo step.
