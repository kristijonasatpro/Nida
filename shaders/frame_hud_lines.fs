/*{
    "DESCRIPTION": "HUD lines — an outline of light with cut corners and stepped sides, marks above and below, a light going round",
    "CREDIT": "Nida",
    "ISFVSN": "2.0",
    "CATEGORIES": [
        "Filter",
        "Frame"
    ],
    "INPUTS": [
        {
            "NAME": "inputImage",
            "TYPE": "image"
        },
        {
            "NAME": "speed",
            "TYPE": "float",
            "DEFAULT": 1.0,
            "MIN": 0.0,
            "MAX": 10.0,
            "LABEL": "Speed"
        },
        {
            "NAME": "window",
            "TYPE": "float",
            "DEFAULT": 1.0,
            "MIN": 0.4,
            "MAX": 1.0,
            "LABEL": "Size"
        },
        {
            "NAME": "shape",
            "TYPE": "long",
            "DEFAULT": 0,
            "VALUES": [
                0,
                1,
                2,
                3,
                4
            ],
            "LABELS": [
                "As the picture",
                "16:9",
                "4:3",
                "1:1",
                "9:16"
            ],
            "LABEL": "Shape"
        },
        {
            "NAME": "fill",
            "TYPE": "bool",
            "DEFAULT": false,
            "LABEL": "Fill the frame"
        },
        {
            "NAME": "inside",
            "TYPE": "bool",
            "DEFAULT": true,
            "LABEL": "Picture inside the frame"
        },
        {
            "NAME": "frame_colour",
            "TYPE": "color",
            "DEFAULT": [
                0.5608,
                0.9725,
                1.0,
                1.0
            ],
            "LABEL": "Frame colour"
        },
        {
            "NAME": "weight",
            "TYPE": "float",
            "DEFAULT": 0.5,
            "MIN": 0.0,
            "MAX": 1.0,
            "LABEL": "Frame size"
        },
        {
            "NAME": "marks",
            "TYPE": "float",
            "DEFAULT": 0.7,
            "MIN": 0.0,
            "MAX": 1.0,
            "LABEL": "Marks"
        },
        {
            "NAME": "anim",
            "TYPE": "long",
            "DEFAULT": 0,
            "VALUES": [
                0,
                1,
                2,
                3,
                4,
                5
            ],
            "LABELS": [
                "A light going round",
                "Two lights going round",
                "Two lights, opposite ways",
                "Three lights going round",
                "Breathing",
                "Still"
            ],
            "LABEL": "Animation"
        },
        {
            "NAME": "light_colour",
            "TYPE": "color",
            "DEFAULT": [
                1.0,
                1.0,
                1.0,
                1.0
            ],
            "LABEL": "Light colour"
        },
        {
            "NAME": "light_size",
            "TYPE": "float",
            "DEFAULT": 0.35,
            "MIN": 0.0,
            "MAX": 1.0,
            "LABEL": "Light size"
        },
        {
            "NAME": "glow",
            "TYPE": "float",
            "DEFAULT": 0.5,
            "MIN": 0.0,
            "MAX": 1.0,
            "LABEL": "Glow"
        },
        {
            "NAME": "backing",
            "TYPE": "float",
            "DEFAULT": 1.0,
            "MIN": 0.0,
            "MAX": 1.0,
            "LABEL": "Backing"
        }
    ],
    "PHASE_INPUTS": [
        {
            "PARAM": "speed",
            "INDEX": 0,
            "SCALE": 0.1,
            "WRAP": 4096.0
        }
    ],
    "PASSES": [
        {
            "TARGET": "fr_cols",
            "WIDTH": "$WIDTH/2",
            "HEIGHT": "1",
            "FLOAT": true
        },
        {
            "TARGET": "fr_rows",
            "WIDTH": "1",
            "HEIGHT": "$HEIGHT/2",
            "FLOAT": true
        },
        {
            "TARGET": "fr_box",
            "WIDTH": "1",
            "HEIGHT": "1",
            "FLOAT": true
        },
        {
            "TARGET": "fr_coded",
            "CODED_INPUT": true,
            "SKIPPED_AT": {
                "inside": 0,
                "window": 1.0,
                "shape": 0
            }
        },
        {}
    ]
}*/

#version 450

layout(location = 0) out vec4 fragColor;
layout(location = 0) in vec2 uv;

layout(set = 0, binding = 0) uniform ISFUniforms {
    float TIME;
    float TIMEDELTA;
    uint FRAMEINDEX;
    int PASSINDEX;
    vec2 RENDERSIZE;
    float audio_level;
    float audio_bass;
    float audio_mid;
    float audio_treble;
    float audio_bpm;
    float audio_beat_phase;
    vec4 DATE;
    float PHASE_TIME_0;
    float PHASE_TIME_1;
    float PHASE_TIME_2;
    float PHASE_TIME_3;
};

layout(set = 0, binding = 1) uniform sampler texSampler;
layout(set = 0, binding = 2) uniform texture2D inputImage;
layout(set = 0, binding = 3) uniform texture2D fr_cols;
layout(set = 0, binding = 4) uniform texture2D fr_rows;
layout(set = 0, binding = 5) uniform texture2D fr_box;
layout(set = 0, binding = 6) uniform texture2D fr_coded;

layout(set = 0, binding = 7) uniform UserParams {
    float speed;
    float window;
    int shape;
    uint fill;
    uint inside;
    vec4 frame_colour;
    float weight;
    float marks;
    int anim;
    vec4 light_colour;
    float light_size;
    float glow;
    float backing;
};

// ---- Broadcast helpers: the same block in every broadcast_*.fs ----------

// Hashes and value noise (no textures, no loops).
float bc_hash12(vec2 p) {
    vec3 p3 = fract(vec3(p.xyx) * 0.1031);
    p3 += dot(p3, p3.yzx + 33.33);
    return fract((p3.x + p3.y) * p3.z);
}
vec2 bc_hash22(vec2 p) {
    vec3 p3 = fract(vec3(p.xyx) * vec3(0.1031, 0.1030, 0.0973));
    p3 += dot(p3, p3.yzx + 33.33);
    return fract((p3.xx + p3.yz) * p3.zy);
}
float bc_noise(vec2 p) {
    vec2 i = floor(p);
    vec2 f = fract(p);
    vec2 u = f * f * (3.0 - 2.0 * f);
    return mix(mix(bc_hash12(i), bc_hash12(i + vec2(1.0, 0.0)), u.x),
               mix(bc_hash12(i + vec2(0.0, 1.0)), bc_hash12(i + vec2(1.0, 1.0)), u.x), u.y);
}

// sRGB <-> linear light: palettes are written in sRGB, the picture is linear.
vec3 bc_lin(vec3 c) {
    return mix(c / 12.92, pow((c + 0.055) / 1.055, vec3(2.4)), step(0.04045, c));
}
vec3 bc_srgb(vec3 c) {
    c = max(c, vec3(0.0));
    return mix(c * 12.92, 1.055 * pow(c, vec3(1.0 / 2.4)) - 0.055, step(0.0031308, c));
}

// Palette presets (sRGB): background, main, accent each.
const vec3 BC_PALETTES[36] = vec3[36](
    vec3(0.0392, 0.1020, 0.1843), vec3(0.1176, 0.4353, 0.8510), vec3(0.4353, 0.8902, 1.0000),
    vec3(0.0667, 0.0824, 0.0941), vec3(0.1216, 0.5412, 0.5412), vec3(0.6078, 0.9490, 0.8824),
    vec3(0.0706, 0.0549, 0.1647), vec3(0.3569, 0.2471, 0.8510), vec3(0.7137, 0.6118, 1.0000),
    vec3(0.0118, 0.0314, 0.0510), vec3(0.0000, 0.7216, 0.8314), vec3(0.8784, 0.9686, 1.0000),
    vec3(0.0431, 0.0235, 0.0941), vec3(1.0000, 0.1804, 0.5333), vec3(0.1804, 0.9020, 1.0000),
    vec3(0.0078, 0.0392, 0.0196), vec3(0.0980, 0.7647, 0.4902), vec3(0.7216, 1.0000, 0.8510),
    vec3(0.1098, 0.0588, 0.0392), vec3(0.8510, 0.5569, 0.1686), vec3(1.0000, 0.8353, 0.5412),
    vec3(0.1647, 0.0588, 0.1216), vec3(0.9490, 0.4000, 0.2941), vec3(1.0000, 0.7529, 0.4784),
    vec3(0.1412, 0.0706, 0.1020), vec3(0.7882, 0.3882, 0.4824), vec3(0.9686, 0.7765, 0.7098),
    vec3(0.0235, 0.0706, 0.1216), vec3(0.1686, 0.7020, 0.6039), vec3(0.6118, 0.5490, 1.0000),
    vec3(0.0235, 0.1412, 0.2000), vec3(0.1647, 0.6157, 0.7098), vec3(0.7490, 0.9451, 0.9333),
    vec3(0.1176, 0.1412, 0.2000), vec3(0.6039, 0.5608, 0.7882), vec3(0.9137, 0.8941, 0.9608)
);

// The three colours, linear: a preset's, or the pickers' for Custom (0) —
// those are linear already.
void bc_colours(int preset, vec4 bg, vec4 mn, vec4 ac, out vec3 b, out vec3 m, out vec3 a) {
    if (preset < 1 || preset > 12) {
        b = bg.rgb;
        m = mn.rgb;
        a = ac.rgb;
        return;
    }
    int i = (preset - 1) * 3;
    b = bc_lin(BC_PALETTES[i]);
    m = bc_lin(BC_PALETTES[i + 1]);
    a = bc_lin(BC_PALETTES[i + 2]);
}

// Calm centre, the last step of every moving look: over the middle of the
// picture — all of it but a border, so where slides, frames and names go —
// the picture goes toward a flat, dim plate of its background, whatever
// the look, so text over it reads; never below the floor LED panels need
// (the base is a little above black). Calm inside a rounded box in the
// middle, the look coming back by degrees toward the picture's edges.
vec3 bc_calm_all(vec3 col, vec3 base, vec2 st, float amount) {
    vec2 from_box = abs(st - 0.5) - vec2(0.22, 0.22) + 0.15;
    float outside = length(max(from_box, 0.0)) + min(max(from_box.x, from_box.y), 0.0) - 0.15;
    float m = clamp(amount, 0.0, 1.0) * (1.0 - smoothstep(0.0, 0.26, outside));
    // Mixed as the eye sees it (sRGB): dark looks calm as much as bright.
    return bc_lin(mix(bc_srgb(col), bc_srgb(base) * 0.5, m * 0.9));
}

// The last step of every look: dithered by about one step of 8-bit sRGB (no
// bands on an LED wall), back in linear light.
vec4 bc_finish(vec3 lin, vec2 frag) {
    vec3 s = bc_srgb(lin);
    // Never near black, whatever the colours or the calm: lifted to the
    // floor LED panels take (4% as the eye sees it), its hue kept.
    s += max(0.04 - dot(s, vec3(0.2126, 0.7152, 0.0722)), 0.0);
    float n = bc_hash12(frag) + bc_hash12(frag + vec2(17.13, 3.71)) - 1.0;
    s = clamp(s + n / 255.0, 0.0, 1.0);
    return vec4(bc_lin(s), 1.0);
}
// Distance from p to the segment a–b.
float seg(vec2 p, vec2 a, vec2 b) {
    vec2 pa = p - a;
    vec2 ba = b - a;
    return length(pa - ba * clamp(dot(pa, ba) / max(dot(ba, ba), 1e-6), 0.0, 1.0));
}
// 1 when a line from p toward +x crosses the segment a–b, else 0: an odd
// count of them round an outline says p is inside it.
float xing(vec2 p, vec2 a, vec2 b) {
    return ((a.y > p.y) != (b.y > p.y)) && (p.x < (b.x - a.x) * (p.y - a.y) / (b.y - a.y) + a.x) ? 1.0 : 0.0;
}
// x times itself: pow(x, 2.0) is not defined for an x below 0.
float sq(float x) {
    return x * x;
}
// 1 between lo and hi, the edges `aa` soft.
float band(float lo, float hi, float x, float aa) {
    return smoothstep(lo - aa, lo + aa, x) * (1.0 - smoothstep(hi - aa, hi + aa, x));
}
// A line of half-width w at distance d from its middle, the edge `aa` soft.
float stroke(float d, float w, float aa) {
    return 1.0 - smoothstep(w - aa, w + aa, d);
}
// How far outside (inside: below 0) a box of half-size b a point is.
float sdbox(vec2 p, vec2 b) {
    vec2 dd = abs(p) - b;
    return length(max(dd, 0.0)) + min(max(dd.x, dd.y), 0.0);
}
// The same of a box of half-size b whose corners are rounded by r.
float sdround(vec2 p, vec2 b, float r) {
    vec2 dd = abs(p) - b + r;
    return length(max(dd, 0.0)) + min(max(dd.x, dd.y), 0.0) - r;
}
// A point turned by a (radians) round the middle.
vec2 fr_turn(vec2 p, float a) {
    float c = cos(a);
    float s = sin(a);
    return vec2(c * p.x - s * p.y, s * p.x + c * p.y);
}
// A portion of light going round: 1 at its head (x a whole number), fading
// over `tail` behind it; its head is round, not cut.
float fr_portion(float x, float tail) {
    float f = fract(x);
    return exp(-f / max(tail * 0.45, 1e-3)) + exp(-sq((f - 1.0) / 0.010));
}
// The light at a place `along` the way round the window (0–1): a portion
// of it going round, two going opposite ways, three, all of it breathing,
// or none.
float fr_light(int anim, float turn, float t, float tail, float along) {
    float light = anim == 0 ? fr_portion(turn - along, tail)
        : anim == 1 ? fr_portion((turn - along) * 2.0, tail * 1.4)
        : anim == 2 ? fr_portion(turn - along, tail * 0.6) + fr_portion(along + turn + 0.5, tail * 0.6)
        : anim == 3 ? fr_portion((turn - along) * 3.0, tail)
        : anim == 4 ? 0.5 + 0.5 * sin(t * 1.3) : 0.0;
    return clamp(light, 0.0, 1.0);
}
// ---- end of helpers ------------------------------------------------------

// ── A picture drawn scaled ───────────────────────────────────────────
// (These lines are scripts/scaled_picture.glsl, word for word, in every
// frame: change them there.)
//
// A frame draws the layer's picture at another size than it is where the
// picture is fitted inside the frame, or the frame's window is smaller
// than the layer. One bilinear sample of the picture — what a frame took
// — left it sharp where the pixels line up and soft half-way between, in
// bands, and mixed its pixels as light, so dark text on a light page came
// out pale: fitted at 0.98 of its size a slide kept half the contrast of
// its fine lines.
//
// So where a frame's settings have it draw the picture at another size,
// Nida hands it the picture as its code values (sRGB), each colour
// weighted by how solid it is, the picture's own size (`fr_coded`: see
// `CODED_INPUT` among the passes), and the frame filters that with the
// GPU's own samples as a layer's own picture is fitted
// (renderer/shaders/scaled_sample.wgsl, whose sums these are) — bicubic
// at any size but its own, the average of the pixels each one covers where
// it is a quarter smaller or more, the one into the other by degrees — and
// makes
// what comes of it light, its colour not weighted again, as a layer
// holds it. Where the settings do not, there is none (a single texel),
// and the picture itself is read, one sample, as ever.

// A code value as light: the sRGB curve, on past white and mirrored below
// black, so a picture all of one colour stays that colour.
vec3 sp_light(vec3 coded) {
    vec3 v = abs(coded);
    return sign(coded) * mix(pow((v + 0.055) / 1.055, vec3(2.4)), v / 12.92, lessThan(v, vec3(0.04045)));
}

// One sample of the copy at `at` (UV), held between its first and last
// pixels' centres.
vec4 sp_tap(vec2 at, vec2 size) {
    return textureLod(sampler2D(fr_coded, texSampler), clamp(at * size, vec2(0.5), size - vec2(0.5)) / size, 0.0);
}

// Catmull-Rom bicubic from five samples (the 4×4's corners left out,
// their weights slight), held within what the samples saw, each as far as
// it weighs, so an edge gets no halo; one sample where it turns clear.
vec4 sp_bicubic(vec2 at, vec2 size) {
    vec2 pos = at * size;
    vec2 centre = floor(pos - 0.5) + 0.5;
    vec2 f = pos - centre;
    vec2 f2 = f * f;
    vec2 f3 = f2 * f;
    vec2 w0 = -0.5 * f3 + f2 - 0.5 * f;
    vec2 w1 = 1.5 * f3 - 2.5 * f2 + 1.0;
    vec2 w2 = -1.5 * f3 + 2.0 * f2 + 0.5 * f;
    vec2 w3 = 0.5 * f3 - 0.5 * f2;
    vec2 w12 = w1 + w2;
    vec2 mid = (centre + w2 / w12) / size;
    vec2 before = (centre - 1.0) / size;
    vec2 after = (centre + 2.0) / size;
    vec4 top = sp_tap(vec2(mid.x, before.y), size);
    vec4 left = sp_tap(vec2(before.x, mid.y), size);
    vec4 middle = sp_tap(mid, size);
    vec4 right = sp_tap(vec2(after.x, mid.y), size);
    vec4 bottom = sp_tap(vec2(mid.x, after.y), size);
    float wt = w12.x * w0.y;
    float wl = w0.x * w12.y;
    float wm = w12.x * w12.y;
    float wr = w3.x * w12.y;
    float wb = w12.x * w3.y;
    vec4 colour = (top * wt + left * wl + middle * wm + right * wr + bottom * wb) / (wt + wl + wm + wr + wb);
    vec4 pt = mix(middle, top, clamp(abs(wt) * 20.0, 0.0, 1.0));
    vec4 pl = mix(middle, left, clamp(abs(wl) * 20.0, 0.0, 1.0));
    vec4 pr = mix(middle, right, clamp(abs(wr) * 20.0, 0.0, 1.0));
    vec4 pb = mix(middle, bottom, clamp(abs(wb) * 20.0, 0.0, 1.0));
    vec4 lowest = min(min(min(pt, pl), min(pr, pb)), middle);
    vec4 highest = max(max(max(pt, pl), max(pr, pb)), middle);
    float clearest = min(min(min(top.a, left.a), min(right.a, bottom.a)), middle.a);
    float densest = max(max(max(top.a, left.a), max(right.a, bottom.a)), middle.a);
    if (densest - clearest > 0.002) {
        return sp_tap(at, size);
    }
    return clamp(colour, lowest, highest);
}

// The pixels each pixel drawn covers, averaged: n × n samples, n the
// whole pixels covered across and down, four at most, each the average
// of its share of them exactly — a sample between two pixels, as far
// towards the second as its part of the share.
vec4 sp_reduced(vec2 at, vec2 size, vec2 covers) {
    vec2 n = clamp(ceil(covers), vec2(1.0), vec2(4.0));
    vec2 span = covers / n;
    vec2 low = at * size - covers * 0.5;
    bvec2 plain = bvec2(span.x > 1.0 || covers.x < 1.0, span.y > 1.0 || covers.y < 1.0);
    vec4 sum = vec4(0.0);
    for (int j = 0; j < int(n.y); j++) {
        for (int i = 0; i < int(n.x); i++) {
            vec2 begins = low + span * vec2(float(i), float(j));
            vec2 texel = floor(begins);
            vec2 over = max(begins + span - texel - vec2(1.0), vec2(0.0));
            vec2 exact = texel + vec2(0.5) + over / max(span, vec2(1e-6));
            vec2 middle = begins + span * 0.5;
            sum += sp_tap(mix(exact, middle, vec2(plain)) / size, size);
        }
    }
    return sum / (n.x * n.y);
}

// The picture at `at` (UV), a pixel drawn covering `covers` of its pixels
// across and down: light, its colour not weighted by how solid it is.
// (At the edge of what a frame holds of a picture the samples take in
// what lies beside it — clear, where a crop cut it: each colour counts by
// how solid it is, so the edge thins and is not tinted. They are not held
// inside what the frame holds: that is found some pixels coarse in a big
// layer, and holding them there could leave a true column out.)
vec4 sp_picture(vec2 at, vec2 covers) {
    vec2 size = vec2(textureSize(sampler2D(fr_coded, texSampler), 0));
    if (size.x < 2.0 && size.y < 2.0) {
        // No copy: the frame's settings draw the picture at its own size
        // (or it could not be made) — the picture itself, one sample.
        return textureLod(sampler2D(inputImage, texSampler), at, 0.0);
    }
    // Within a hair of a whole number it is that number: the sums round.
    vec2 whole = round(covers);
    covers = mix(covers, whole, lessThan(abs(covers - whole), vec2(0.02)));
    float reduce = smoothstep(1.15, 1.35, max(covers.x, covers.y));
    vec4 coded;
    if (reduce >= 1.0) {
        coded = sp_reduced(at, size, covers);
    } else {
        // A pixel that falls on one of the picture's own takes it — one
        // sample — and any other the bicubic, which there comes to the same.
        // (No band of sizes near the picture's own is drawn by one sample:
        // between two pixels that is their plain mix, soft, in bands down a
        // picture a hair off its size — a slide fitted at 0.978.)
        // (The one turns into the other over a hundredth of a pixel: at a
        // hundredth from a black pixel beside a white one, one sample has
        // taken a hundredth of the white, the bicubic next to none.)
        vec2 from_its_own = abs(fract(at * size) - vec2(0.5));
        float off = max(from_its_own.x, from_its_own.y);
        if (off < 0.002) {
            coded = sp_tap(at, size);
        } else {
            coded = sp_bicubic(at, size);
            if (off < 0.01) {
                coded = mix(sp_tap(at, size), coded, smoothstep(0.002, 0.01, off));
            }
        }
        if (reduce > 0.0) {
            coded = mix(coded, sp_reduced(at, size, covers), reduce);
        }
    }
    return coded.a > 0.0 ? vec4(sp_light(coded.rgb / coded.a), coded.a) : vec4(0.0);
}
// ── (end of scripts/scaled_picture.glsl) ─────────────────────────────

void main() {
    // Every uniform kept, so none is stripped from the block the engine
    // fills by position (a branch never taken).
    if (uv.x < -1.0) {
        float k = TIME + TIMEDELTA + float(FRAMEINDEX) + float(PASSINDEX) + DATE.x + DATE.y + DATE.z + DATE.w
            + audio_level + audio_bass + audio_mid + audio_treble + audio_bpm + audio_beat_phase
            + PHASE_TIME_1 + PHASE_TIME_2 + PHASE_TIME_3 + speed + window + float(shape) + float(fill) + float(inside) + frame_colour.x + weight + marks + float(anim) + light_colour.x + light_size + glow + backing;
        fragColor = vec4(k);
        return;
    }

    if (PASSINDEX == 0) {
        // One column pair, looked at on 64 lines spread down the picture
        // (every row would cost a whole read of the picture each time: a
        // box's sides are found as well this way, and only something thinner
        // than a 64th of the picture can slip between the lines). Each tap
        // is on the line between two rows and between the pair's two
        // columns, so it sees four pixels.
        ivec2 size = textureSize(sampler2D(inputImage, texSampler), 0);
        float seen = 0.0;
        for (int i = 0; i < 64; i++) {
            float y = (floor((float(i) + 0.5) / 64.0 * float(size.y) * 0.5) * 2.0 + 1.0) / float(size.y);
            seen = max(seen, textureLod(sampler2D(inputImage, texSampler), vec2(uv.x, y), 0.0).a);
            if (seen >= 0.004) {
                break;
            }
        }
        fragColor = vec4(step(0.004, seen));
        return;
    }
    if (PASSINDEX == 1) {
        ivec2 size = textureSize(sampler2D(inputImage, texSampler), 0);
        float seen = 0.0;
        for (int i = 0; i < 64; i++) {
            float x = (floor((float(i) + 0.5) / 64.0 * float(size.x) * 0.5) * 2.0 + 1.0) / float(size.x);
            seen = max(seen, textureLod(sampler2D(inputImage, texSampler), vec2(x, uv.y), 0.0).a);
            if (seen >= 0.004) {
                break;
            }
        }
        fragColor = vec4(step(0.004, seen));
        return;
    }
    if (PASSINDEX == 2) {
        ivec2 pairs = max(textureSize(sampler2D(inputImage, texSampler), 0) / 2, ivec2(1));
        float first_x = -1.0;
        float last_x = -1.0;
        for (int i = 0; i < 4096; i++) {
            if (i >= pairs.x) {
                break;
            }
            if (textureLod(sampler2D(fr_cols, texSampler), vec2((float(i) + 0.5) / float(pairs.x), 0.5), 0.0).r > 0.5) {
                first_x = first_x < 0.0 ? float(i) : first_x;
                last_x = float(i);
            }
        }
        float first_y = -1.0;
        float last_y = -1.0;
        for (int i = 0; i < 4096; i++) {
            if (i >= pairs.y) {
                break;
            }
            if (textureLod(sampler2D(fr_rows, texSampler), vec2(0.5, (float(i) + 0.5) / float(pairs.y)), 0.0).r > 0.5) {
                first_y = first_y < 0.0 ? float(i) : first_y;
                last_y = float(i);
            }
        }
        vec2 n = vec2(pairs);
        fragColor = last_x < 0.0 || last_y < 0.0 ? vec4(1.0)
            : vec4(first_x / n.x, first_y / n.y, 1.0 - (last_x + 1.0) / n.x, 1.0 - (last_y + 1.0) / n.y);
        return;
    }
    // What shows of the layer's picture (see PASSES): nothing, and the
    // frame draws nothing.
    vec4 box_in = textureLod(sampler2D(fr_box, texSampler), vec2(0.5), 0.0);
    if (box_in.x + box_in.z >= 1.0 || box_in.y + box_in.w >= 1.0) {
        fragColor = textureLod(sampler2D(inputImage, texSampler), uv, 0.0);
        return;
    }

    // `aspect` is the shape of what shows, `q` a point's place from its
    // middle in its heights (y down), `res` its height in pixels.
    vec2 kept_lo = box_in.xy;
    vec2 kept_size = max(1.0 - box_in.xy - box_in.zw, vec2(1e-3));
    vec2 kept_mid = kept_lo + 0.5 * kept_size;
    float layer_aspect = RENDERSIZE.x / max(RENDERSIZE.y, 1.0);
    float aspect = layer_aspect * kept_size.x / kept_size.y;
    vec2 q = vec2((uv.x - kept_mid.x) * layer_aspect, uv.y - kept_mid.y) / kept_size.y;
    float res = max(RENDERSIZE.y * kept_size.y, 1.0);
    float shape_w = shape == 1 ? 1.7777778 : shape == 2 ? 1.3333333 : shape == 3 ? 1.0 : shape == 4 ? 0.5625 : aspect;
    vec2 hs = 0.5 * window * min(1.0, aspect / shape_w) * vec2(shape_w, 1.0);
    float unit = 2.0 * hs.y;
    // Frame size: the measure all of the frame is drawn in — its lines,
    // their glow, how far in from the window's edge they sit. As it comes
    // at a half; three tenths of that at 0, two and a half times at 1 —
    // and no larger than the window has room for: in a narrow one a frame
    // at its largest would leave the picture no opening.
    float size = weight < 0.5 ? mix(0.3, 1.0, weight * 2.0) : mix(1.0, 2.5, weight * 2.0 - 1.0);
    size = min(size, max(1.0, 5.0 * min(hs.x, hs.y) / unit));
    unit *= size;
    vec2 p = q / unit;
    vec2 hn = hs / unit;
    // About a pixel and a half, in window heights: the soft edge of a line.
    float px = 1.5 / (res * unit);
    // Seconds, at Speed 1.
    float t = PHASE_TIME_0 * 10.0;
    // (The width of a line at Frame size a half: the size is the unit's.)
    float lw = 0.00475;
    // How far round the window a point is (0–1, clockwise from the top
    // left): by each of the window's sides — top, right, bottom, left —
    // and by the nearest of them.
    vec2 edge = abs(p) - hn;
    if (inside == 0u && -max(edge.x, edge.y) > 0.210 + 3.0 * px) {
        float deep_scale = fill != 0u ? max(hs.x / (0.5 * aspect), hs.y / 0.5) : min(hs.x / (0.5 * aspect), hs.y / 0.5);
        vec2 deep_at = q / (max(deep_scale, 1e-4) * vec2(aspect, 1.0)) + 0.5;
        // (How many of the picture's pixels one of the frame's covers: the
        // picture is the frame's size, drawn at `deep_scale` of it.)
        vec2 deep_covers = vec2(textureSize(sampler2D(inputImage, texSampler), 0)) / (max(deep_scale, 1e-4) * max(RENDERSIZE, vec2(1.0)));
        vec4 deep_pic = sp_picture(kept_lo + clamp(deep_at, 0.0, 1.0) * kept_size, deep_covers);
        vec2 deep_in = clamp((0.5 - abs(deep_at - 0.5)) * 2.0 * max(RENDERSIZE * kept_size, vec2(1.0)) + 0.5, 0.0, 1.0);
        deep_pic.a *= deep_in.x * deep_in.y;
        fragColor = deep_pic.a > 0.0 ? deep_pic : vec4(0.0);
        return;
    }
    float way_round = 4.0 * (hn.x + hn.y);
    vec4 round_by = vec4(p.x + hn.x, 2.0 * hn.x + (p.y + hn.y), 2.0 * hn.x + 2.0 * hn.y + (hn.x - p.x),
        4.0 * hn.x + 2.0 * hn.y + (hn.y - p.y)) / way_round;
    float along = edge.x > edge.y ? (p.x > 0.0 ? round_by.y : round_by.w) : (p.y < 0.0 ? round_by.x : round_by.z);
    // The light there, by the nearest side — and where the nearest side
    // is another (across a corner's diagonal; along the middle of a
    // narrow window, between its left and its right, or of a low one
    // with a large frame, between its top and its bottom) the one side's
    // light going over into the other's, 0.03 either way. (By the nearest
    // side alone it had an edge there while the light's head went by: at
    // a corner, a wedge of light over the picture.) One side is asked for
    // but in those bands.
    float tail = mix(0.04, 0.55, light_size);
    float turn = t * 0.085;
    float light = 0.0;
    if (anim >= 4) {
        // All of it, or none: the same all round.
        light = fr_light(anim, turn, t, tail, along);
    } else {
        float sides = smoothstep(-0.03, 0.03, edge.x - edge.y);
        if (sides > 0.0) {
            float rightward = smoothstep(-0.03, 0.03, p.x);
            float of_sides = 0.0;
            if (rightward < 1.0) {
                of_sides += (1.0 - rightward) * fr_light(anim, turn, t, tail, round_by.w);
            }
            if (rightward > 0.0) {
                of_sides += rightward * fr_light(anim, turn, t, tail, round_by.y);
            }
            light += sides * of_sides;
        }
        if (sides < 1.0) {
            float downward = smoothstep(-0.03, 0.03, p.y);
            float of_ends = 0.0;
            if (downward < 1.0) {
                of_ends += (1.0 - downward) * fr_light(anim, turn, t, tail, round_by.x);
            }
            if (downward > 0.0) {
                of_ends += downward * fr_light(anim, turn, t, tail, round_by.z);
            }
            light += (1.0 - sides) * of_ends;
        }
    }
    // The lines' own colour at a point, and how white-hot their core is.
    vec3 fc = frame_colour.rgb;
    float hot = 0.0;
    // How much of a line is the frame's dark plate, not light.
    float dark = 0.0;
    // The middle of the frame's opening, from the window's (window heights):
    // where a picture inside the frame is fitted round.
    vec2 open_mid = vec2(0.0);

    vec2 a = abs(p);
    // Never quite on the middle lines, where an outline's ends are.
    vec2 ac = max(a, vec2(1e-5));
    // The marks' band above and below, and the outline within what is left.
    float band_h = 0.085 * marks;
    float gap = 0.016 * step(0.02, marks);
    vec2 ob = hn - vec2(0.012 + lw, band_h + gap + lw + 0.006);
    // Picture inside the frame: the outline is as wide as the picture
    // fitted into it is, so nothing inside it is empty.
    if (inside != 0u && fill == 0u) {
        ob.x = min(ob.x, (ob.y - lw) * aspect + lw);
    }
    // (No larger than a small opening has room for: its corners would cross.)
    float cutc = min(0.045, min(0.63 * ob.x, 0.5 * ob.y));
    float dent = min(0.017, 0.12 * ob.x);
    float sdent = min(0.013, min(0.5 * ob.x, 0.5 * ob.y));
    // A quarter of the outline (the rest its mirror), from the middle of
    // the top to the middle of the side: fine and set in across the middle,
    // a step out, thick to the cut corner and down the side, a step in,
    // fine again.
    vec2 p0 = vec2(0.0, ob.y - dent);
    vec2 p1 = vec2(ob.x * 0.25, ob.y - dent);
    vec2 p2 = vec2(ob.x * 0.25 + dent, ob.y);
    vec2 p3 = vec2(ob.x * 0.37, ob.y);
    vec2 p4 = vec2(ob.x - cutc, ob.y);
    vec2 p5 = vec2(ob.x, ob.y - cutc);
    vec2 p6 = vec2(ob.x, ob.y * 0.50);
    vec2 p7 = vec2(ob.x - sdent, ob.y * 0.50 - sdent);
    vec2 p8 = vec2(ob.x - sdent, 0.0);
    float thick = min(seg(a, p3, p4), min(seg(a, p4, p5), seg(a, p5, p6)));
    float thin = min(min(seg(a, p0, p1), seg(a, p1, p2)), min(seg(a, p2, p3), min(seg(a, p6, p7), seg(a, p7, p8))));
    float d = min(thick, thin);
    float crossed = xing(ac, p1, p2) + xing(ac, p4, p5) + xing(ac, p5, p6) + xing(ac, p6, p7) + xing(ac, p7, p8);
    float inside_o = mod(crossed, 2.0) > 0.5 ? 1.0 : 0.0;
    // Where the light is the lines are a little thicker.
    float fat = 1.0 + 0.5 * light;
    float border = max(stroke(thick, lw * 1.6 * fat, px), stroke(thin, lw * 0.55 * fat, px));

    // The marks, in the band outside the outline: a fine line that goes
    // over slanted ticks and under two bars and ends in a ring; one more
    // across the middle, a ring at each end.
    vec2 o = vec2(ob.x, ob.y + gap + lw);
    float oy = (a.y - o.y) / max(band_h, 1e-3);
    float there = step(0.02, marks);
    float fine_w = max(lw * 0.38, 0.0011);
    vec2 a0 = vec2(o.x * 1.00, o.y + band_h * 0.20);
    vec2 a1 = vec2(o.x * 0.955, o.y + band_h * 0.92);
    vec2 a2 = vec2(o.x * 0.75, o.y + band_h * 0.92);
    vec2 a3 = vec2(o.x * 0.705, o.y + band_h * 0.22);
    vec2 a4 = vec2(o.x * 0.405, o.y + band_h * 0.22);
    vec2 a5 = vec2(o.x * 0.36, o.y + band_h * 0.92);
    vec2 a6 = vec2(o.x * 0.125, o.y + band_h * 0.92);
    float fine = min(min(seg(a, a0, a1), seg(a, a1, a2)), min(seg(a, a2, a3), seg(a, a3, a4)));
    fine = min(fine, min(seg(a, a4, a5), seg(a, a5, a6)));
    // The ticks' box is closed underneath.
    fine = min(fine, seg(a, a0, vec2(o.x * 0.795, a0.y)));
    vec2 m1 = vec2(o.x * 0.165, o.y + band_h * 0.08);
    fine = min(fine, seg(a, vec2(0.0, m1.y), m1));
    float ring = band_h * 0.075;
    fine = min(fine, abs(distance(a, a6 - vec2(ring, 0.0)) - ring));
    fine = min(fine, abs(distance(a, m1 + vec2(ring, 0.0)) - ring));
    float marks_l = stroke(fine, fine_w, px) * there;
    float oy_aa = px / max(band_h, 1e-3);
    // The ticks lean as the line's outer end does, and march; the bars lean
    // the other way, the long one breathing.
    float sxt = a.x + oy * 0.062 * o.x;
    float pitch = max(o.x * 0.034, 1e-4);
    float tri = abs(fract(sxt / pitch - t * 0.30) - 0.5);
    float ticks = band(o.x * 0.80, o.x * 0.985, sxt, px) * band(0.34, 0.80, oy, oy_aa)
        * (1.0 - smoothstep(0.24, 0.24 + px / pitch, tri)) * there;
    float sxb = a.x - oy * 0.058 * o.x;
    float breathe = 0.022 * sin(t * 0.8);
    float bars = band(0.36, 0.80, oy, oy_aa) * there
        * max(band(o.x * (0.455 + breathe), o.x * 0.655, sxb, px), band(o.x * 0.375, o.x * 0.432, sxb, px));
    float lines = max(max(border, marks_l * 0.95), max(ticks, bars));
    float lit = light;
    // The glow: close round every line, wider where the light is.
    float dm = min(d, fine + (1.0 - there));
    float soft = 0.75 * exp(-sq(dm / 0.008)) + 0.5 * exp(-sq(d / 0.022)) * (0.35 + 1.4 * light)
        + 0.35 * max(ticks, bars);

    // The picture: all of the window — or, inside the frame, fitted into
    // the outline. Fill the frame covers where the shapes differ.
    vec2 room = inside != 0u ? (ob - vec2(lw)) * unit : hs;
    float scale = fill != 0u ? max(room.x / (0.5 * aspect), room.y / 0.5) : min(room.x / (0.5 * aspect), room.y / 0.5);
    vec2 at = (q - (inside != 0u ? open_mid * unit : vec2(0.0))) / (max(scale, 1e-4) * vec2(aspect, 1.0)) + 0.5;
    // Fitted at another size than it is, it is drawn with a filter that
    // keeps it sharp (see `sp_picture`), not one sample: a slide fitted
    // inside its frame at 0.98 of its size was soft in bands and pale.
    vec2 pic_covers = vec2(textureSize(sampler2D(inputImage, texSampler), 0)) / (max(scale, 1e-4) * max(RENDERSIZE, vec2(1.0)));
    vec2 texel = 0.5 / max(RENDERSIZE * kept_size, vec2(1.0));
    vec2 in_pic = clamp((0.5 - abs(at - 0.5)) / texel + 0.5, 0.0, 1.0);
    vec2 out_edge = edge * res * unit;
    float in_window = clamp(0.5 - max(out_edge.x, out_edge.y), 0.0, 1.0);
    // Inside the outline (soft at its line).
    float in_o = clamp(0.5 + (inside_o > 0.5 ? d : -d) * res * unit, 0.0, 1.0);
    // (Where nothing of it shows — past its own edges, outside the window
    // or, inside the frame, outside the outline — one sample does: the
    // filter's several are for what is seen.)
    vec4 pic;
    if (in_pic.x * in_pic.y * (inside != 0u ? in_o : in_window) > 0.0) {
        pic = sp_picture(kept_lo + clamp(at, 0.0, 1.0) * kept_size, pic_covers);
    } else {
        pic = textureLod(sampler2D(inputImage, texSampler), kept_lo + clamp(at, 0.0, 1.0) * kept_size, 0.0);
    }
    pic.a *= in_pic.x * in_pic.y;
    if (inside != 0u) {
        pic.a *= in_o;
    } else {
        // What is outside the outline is the picture still, dimmed.
        pic.rgb *= mix(0.32, 1.0, in_o);
        pic.a *= in_window;
    }
    // The lines in the frame's colour, turning to the light's where it is;
    // their glow under them.
    vec3 lc = light_colour.rgb;
    vec3 line_col = mix(mix(fc, vec3(1.0), clamp(hot, 0.0, 1.0)), mix(lc, vec3(1.0), 0.35) * 1.25, clamp(lit, 0.0, 1.0));
    line_col = mix(line_col, vec3(0.012, 0.013, 0.016), clamp(dark, 0.0, 1.0));
    vec3 glow_col = mix(fc, lc, clamp(lit, 0.0, 1.0));
    // The glow is gone before the window's edge: it is wider than the
    // room the lines leave it there, and was cut off at the edge in a
    // straight line — a faint plate round the frame, wherever the layer
    // does not fill the screen.
    float glow_a = clamp(soft * mix(0.0, 0.85, glow), 0.0, 1.0) * smoothstep(0.0, 0.006, -max(edge.x, edge.y));
    float line_a = clamp(lines, 0.0, 1.0) * in_window;
    // Outside the outline the frame has a backing: a dark plate behind its
    // lines and marks, so the frame is a thing that holds the picture and
    // not lines laid over it. Backing 0 takes it away: there the picture
    // shows dimmed (when it fills the window) or nothing does.
    vec3 back_col = mix(vec3(0.010, 0.011, 0.014), fc, 0.03);
    float back_a = clamp(backing, 0.0, 1.0) * (1.0 - in_o) * in_window;
    // Decks are straight alpha: the plate over the picture, the glow over
    // them, the lines over all.
    vec4 acc = vec4(pic.rgb * pic.a, pic.a);
    acc = vec4(back_col * back_a, back_a) + acc * (1.0 - back_a);
    acc = vec4(glow_col * glow_a, glow_a) + acc * (1.0 - glow_a);
    acc = vec4(line_col * line_a, line_a) + acc * (1.0 - line_a);
    fragColor = acc.a > 0.0 ? vec4(acc.rgb / acc.a, acc.a) : vec4(0.0);
}
