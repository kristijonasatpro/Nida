/*{
    "DESCRIPTION": "Green screen - a key for people in front of a green or blue screen: transparent by how much of the screen's light is in each pixel, the matte made solid and its edge shrunk or softened, the screen's light taken out of what is kept",
    "CREDIT": "Nida",
    "ISFVSN": "2.0",
    "CATEGORIES": ["Filter", "Color"],
    "INPUTS": [
        {"NAME": "inputImage", "TYPE": "image"},
        {"NAME": "screen_color", "TYPE": "color", "DEFAULT": [0.0, 0.69, 0.25, 1.0], "LABEL": "Screen colour"},
        {"NAME": "tolerance", "LABEL": "Tolerance", "TYPE": "float", "DEFAULT": 0.5, "MIN": 0.0, "MAX": 1.0},
        {"NAME": "shade", "LABEL": "Dim or shaded screen", "TYPE": "float", "DEFAULT": 0.6, "MIN": 0.0, "MAX": 1.0},
        {"NAME": "clip_black", "LABEL": "Clip black", "TYPE": "float", "DEFAULT": 0.1, "MIN": 0.0, "MAX": 1.0},
        {"NAME": "clip_white", "LABEL": "Clip white", "TYPE": "float", "DEFAULT": 0.55, "MIN": 0.0, "MAX": 1.0},
        {"NAME": "shrink", "LABEL": "Shrink (+) or grow (-) the edge", "TYPE": "float", "DEFAULT": 0.0, "MIN": -4.0, "MAX": 4.0},
        {"NAME": "soften", "LABEL": "Soften the edge", "TYPE": "float", "DEFAULT": 0.0, "MIN": 0.0, "MAX": 6.0},
        {"NAME": "spill", "LABEL": "Spill removal", "TYPE": "float", "DEFAULT": 1.0, "MIN": 0.0, "MAX": 1.0},
        {"NAME": "view_matte", "LABEL": "View matte", "TYPE": "bool", "DEFAULT": false}
    ]
}*/

// A key for a person in front of a lit screen.
//
// Chroma key (chroma_key.fs) asks how far a pixel's red, green and blue are
// from the screen's. A mid-dark green screen is then as near to grey hair in
// shadow as to its own darker corner: widened to take in an unevenly lit
// screen, it takes the person's greys with it, and they go see-through.
//
// Here the key is how much of the SCREEN'S LIGHT is in the pixel: its colour
// over grey, along the screen's own (the green over the greater of red and
// blue, for a green screen), as a part of the screen's. In light, as the
// picture comes, that is exact:
//   - grey, white and black have none, and stay solid whatever is set;
//   - a pixel half screen, half person (a strand of hair, a moving hand's
//     blur, the person's edge) has half, and is half transparent;
//   - the screen's light on the person (spill) is that much of the screen
//     too, and what is kept has it taken out again: the same sum.
// A screen lit unevenly, or in the person's shadow, has less of its light
// than the colour picked: a pixel as pure a screen colour as the screen
// itself counts as all screen from a part of that brightness on ("Dim or
// shaded screen"). A dark thing half in front of the screen looks the same
// as the screen in shadow — no key can tell them — so that setting is also
// how much of dark hair's edge goes; light things' edges are left exact.
// Dim, not PALE: a screen washed out, white light in it, is what something
// light half in front of the screen is too, and stays the part screen it is.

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

layout(set = 0, binding = 3) uniform UserParams {
    vec4 screen_color;
    float tolerance;
    float shade;
    float clip_black;
    float clip_white;
    float shrink;
    float soften;
    float spill;
    uint view_matte;
};

const vec3 LUMA = vec3(0.2126, 0.7152, 0.0722);

// What is left of the screen's hue in the kept picture is taken out from 78
// degrees either side of it (see `main`): wider than the key itself.
const float SPILL_SLOPE = 0.2126;

// A colour over grey, on a plane where the hues lie at their angles: red at
// 0 degrees, green at 120, blue at 240.
vec2 hue_plane(vec3 c) {
    return vec2(c.r - 0.5 * (c.g + c.b), 0.8660254 * (c.g - c.b));
}

// The same back as red, green and blue that add up to nothing.
vec3 from_hue_plane(vec2 h) {
    return vec3(h.x * 0.6666667, -h.x * 0.3333333 + h.y * 0.5773503, -h.x * 0.3333333 - h.y * 0.5773503);
}

// How much of the screen's light is in a pixel, as a part of the screen's
// own (`reach`, along `screen_dir`): its colour along the screen's, less
// what its colour across it allows (`slope`: a yellow or a cyan has green
// of its own, and none of the screen's).
float screen_light(vec3 light, vec2 screen_dir, float reach, float slope) {
    vec2 h = hue_plane(light);
    float along = dot(h, screen_dir);
    float across = abs(h.x * screen_dir.y - h.y * screen_dir.x);
    return max(along - across * slope, 0.0) / reach;
}

float kept(float screen, float black, float white);

// What the key is taken with, of the screen: its hue, how far its colour is
// from grey as light and as the square root of light (near a camera's code
// values), how bright it is, and the settings as the sums take them.
struct Screen {
    vec2 dir;
    float reach;
    vec2 coded_dir;
    float coded_reach;
    float y;
    float slope;
    float full;
    float black;
    float white;
};

// How much of a pixel is the screen: 0 none of it, 1 all.
//
// The lesser of two reckonings of the screen's light in it: as light, which
// is exact for a dark thing half in front of the screen; and as the square
// root of light, which is not thrown by the noise of a bright thing (a white
// shirt's noise, as light, is as big as a dark screen's whole colour) and
// leaves a light thing's edge a little fuller rather than thinner.
//
// A pixel as pure a screen colour as the screen itself — the screen dimmer,
// or something dark in front of it — is all screen from `full` of the
// picked colour's brightness on; one paler — something light half in front
// of it — is the part it is.
float screen_part(vec3 light, Screen s) {
    float part = screen_light(light, s.dir, s.reach, s.slope);
    float coded = screen_light(sqrt(max(light, vec3(0.0))), s.coded_dir, s.coded_reach, s.slope);
    float pure = clamp(part * s.y / max(dot(light, LUMA), 1e-4), 0.0, 1.0);
    float gain = mix(1.0, 1.0 / s.full, smoothstep(0.5, 0.85, pure));
    return clamp(min(part, coded) * gain, 0.0, 1.0);
}

// How solid a pixel is kept.
float kept_of(vec3 light, Screen s) {
    return kept(screen_part(light, s), s.black, s.white);
}

// How solid a pixel is kept: what is not screen, the nearly-none made none
// and the nearly-all made all.
float kept(float screen, float black, float white) {
    return clamp((1.0 - screen - black) / max(white - black, 0.02), 0.0, 1.0);
}

void main() {
    float audioSum = audio_level + audio_bass + audio_mid + audio_treble + audio_bpm + audio_beat_phase;
    float timeSum = TIMEDELTA + float(FRAMEINDEX) + float(PASSINDEX) + DATE.x + DATE.y + DATE.z + DATE.w + PHASE_TIME_0 + PHASE_TIME_1 + PHASE_TIME_2 + PHASE_TIME_3;
    if (uv.x < -1.0) { fragColor = vec4(audioSum + timeSum, 0.0, 0.0, 1.0); return; }

    vec4 src = texture(sampler2D(inputImage, texSampler), uv);

    // The screen's own colour over grey. One with none (grey) keys nothing.
    vec3 screen = max(screen_color.rgb, vec3(0.0));
    vec2 screen_hue = hue_plane(screen);
    float reach = length(screen_hue);
    if (reach < 0.01) {
        fragColor = (view_matte != 0u) ? vec4(vec3(src.a * src.a), 1.0) : src;
        return;
    }
    vec2 screen_dir = screen_hue / reach;
    vec2 coded_hue = hue_plane(sqrt(screen));
    float coded_reach = max(length(coded_hue), 1e-4);
    // The hues taken for the screen's: from 40 degrees either side of it to
    // 80. At 60, a green screen's key is green over the greater of red and
    // blue.
    float angle = radians(mix(40.0, 80.0, clamp(tolerance, 0.0, 1.0)));
    float slope = cos(angle) / sin(angle);
    // From how much of the picked colour's brightness a pure screen colour
    // is all screen: all of it, down to four tenths.
    // The settings held to their ranges: the API and a mapped control can
    // send anything (a soften below nothing turned the edge's sums over).
    float edge_in = clamp(shrink, -4.0, 4.0);
    float edge_soft = clamp(soften, 0.0, 6.0);
    float black = clamp(clip_black, 0.0, 0.95);
    Screen s = Screen(
        screen_dir,
        reach,
        coded_hue / coded_reach,
        coded_reach,
        dot(screen, LUMA),
        slope,
        mix(1.0, 0.4, clamp(shade, 0.0, 1.0)),
        black,
        max(clamp(clip_white, 0.0, 1.0), black + 0.02)
    );

    float here = kept_of(src.rgb, s);
    float solid = here;

    // The edge shrunk, grown or softened: the matte about the pixel, over a
    // disc as wide as the two together (in pixels of a 1080-line picture).
    // What is about it counts as solid as it is kept AND as it was solid to
    // begin with, against how solid the pixel itself was: a picture with
    // transparency of its own keeps it. Where it was not wholly solid its
    // colour is not to be read (a read between a solid pixel and a clear
    // one mixes in the colour under the clear one, which is nobody's): it
    // is taken to be kept as the pixel itself is.
    float radius = (abs(edge_in) + edge_soft) * RENDERSIZE.y / 1080.0;
    if (radius > 0.01 && src.a > 0.0) {
        vec2 px = 1.0 / RENDERSIZE;
        float sum = here * src.a;
        float count = 1.0;
        // Eight about it, and eight more half as far where the disc is wide
        // enough for pixels to lie between (half the cost where it is not).
        bool wide = radius > 1.5;
        for (int i = 0; i < 8; i++) {
            float a = float(i) * 0.7853982;
            vec2 outer = vec2(cos(a), sin(a)) * radius;
            vec4 o = texture(sampler2D(inputImage, texSampler), uv + outer * px);
            sum += (o.a >= 0.999 ? kept_of(o.rgb, s) : here) * o.a;
            count += 1.0;
            if (wide) {
                vec2 inner = vec2(cos(a + 0.3926991), sin(a + 0.3926991)) * radius * 0.5;
                vec4 n = texture(sampler2D(inputImage, texSampler), uv + inner * px);
                sum += (n.a >= 0.999 ? kept_of(n.rgb, s) : here) * n.a;
                count += 1.0;
            }
        }
        float about = min(sum / count / src.a, 1.0);
        // Shrunk: solid only where most about it is; grown: where any is.
        float choke = edge_in / max(abs(edge_in) + edge_soft, 0.001);
        float low = 0.85 * max(choke, 0.0);
        float high = 1.0 + 0.85 * min(choke, 0.0);
        solid = clamp((about - low) / (high - low), 0.0, 1.0);
    }

    if (view_matte != 0u) {
        // As a grey a screen shows evenly: half solid, mid grey.
        float shown = solid * src.a;
        fragColor = vec4(vec3(shown * shown), 1.0);
        return;
    }

    // The screen's light taken out of what is kept: that part of the
    // screen's colour, and what is left made whole again — the person's own
    // colour where the screen shone on them, and at their edge. Then what
    // is still the screen's hue over grey goes to grey, the brightness as
    // it is — the screen there another green than the one picked, or skin
    // half in front of it (a moving hand), whose own red hides how much of
    // the screen is in the pixel: kept solid, it is not left green. Hues
    // well off the screen's (a blonde's yellow) are let be.
    float amount = clamp(spill, 0.0, 1.0);
    vec3 clean = src.rgb;
    // (With none asked for, the picture's colour is not touched at all.)
    if (amount > 0.0) {
        float part = min(screen_light(src.rgb, screen_dir, reach, slope), 0.9) * amount;
        clean = max(src.rgb - part * screen, vec3(0.0)) / (1.0 - part);
        vec2 h = hue_plane(clean);
        float along = dot(h, screen_dir);
        float across = abs(h.x * screen_dir.y - h.y * screen_dir.x);
        float over = max(along - across * SPILL_SLOPE, 0.0) * amount;
        vec3 less = clean - from_hue_plane(screen_dir * over);
        // Never brighter than the picture was (a light past white, made
        // whole again, went past what the picture's numbers hold).
        float top = max(max(src.r, src.g), max(src.b, 1.0));
        clean = clamp(less + vec3(dot(clean, LUMA) - dot(less, LUMA)), vec3(0.0), vec3(top));
    }

    fragColor = vec4(clean, clamp(src.a * solid, 0.0, 1.0));
}
