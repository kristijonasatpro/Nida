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
