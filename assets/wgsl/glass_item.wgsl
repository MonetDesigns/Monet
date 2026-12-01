// FigCraft — liquid glass as a scene item material.
//
// This is the old whole-page `glass.wgsl`, moved onto the item contract. The shading maths is
// unchanged: it is a line-for-line port of `figcraft_render::glass`, so two panes with the same
// numbers still look the same on the CPU and on the GPU.
//
// What the host supplies (no bindings of this file's own):
//   sceneTex / sceneSamp : the frame under the node, as it stands when the item is drawn
//   sceneMips            : the same frame with a full 2×2-box mip chain (the frost chain)
//   host                 : the node's four corners, size, controls, document scale and radii
//
// The shape is analytic, not a `fields` texture: `host.corners` gives the four corner radii and
// `host.params.xy` the box size, so `sd_at()` below is the SDF, and its gradient is the inward
// normal. The old `fields` texture carried exactly those three numbers (R distance, GB normal,
// A coverage); computing them here removes the upload and lets the shader work at any zoom.
//
// The seven controls keep their old `@fx` declarations and their order; `item_user_block` packs
// them into `host.user0..user1` in that order:
//   user0 = (light_angle, light_int, refraction, depth)
//   user1 = (dispersion, frost, splay, unused)

// @fx id glass
// @fx label Glass
// NOTE: @fx param tokens must be separated by exactly one space. `parse_param` uses
// `splitn(6, char::is_whitespace)` *before* filtering empty tokens, so alignment padding
// silently shifts columns and drops the whole declaration into `extra_fields` (defaults 0).
// @fx param u.light_angle float -180 180 1 -45 "Light Angle (deg)"
// @fx param u.light_int float 0 1 0.01 0.8 "Light Intensity"
// @fx param u.refraction float 0 1 0.01 0.8 "Refraction"
// @fx param u.depth float 1 100 1 20 "Depth"
// @fx param u.dispersion float 0 1 0.01 0.5 "Dispersion"
// @fx param u.frost float 0 100 1 4 "Frost"
// @fx param u.splay float 0 1 0.01 0 "Splay"

/// The rim band's own depth, in document units — the CPU renderer's `BEVEL`. It is constant: the
/// panel's Depth moves the *reach*, not the band.
const BEVEL_DOC: f32 = 1.0;
/// `PROFILE_EXP` — how sharply the bend falls off going in.
const PROFILE_EXP: f32 = 3.5;
/// The furthest the backdrop moves, as a share of `depth` (the reference's `0.999`).
const MAX_BEND: f32 = 0.999;
/// The bend on the bevel itself, as a share of `MAX_BEND * depth * refraction` (the reference's `cs`).
const RIM_BEND: f32 = 0.2;
/// The least an edge faces the light and still catches some.
const HL_LO: f32 = 0.35;
/// How much of the light the side opposite it catches.
const HL_SECONDARY: f32 = 0.6;
/// The gradient across the curve at its strongest, a share of the light's intensity.
const BROAD: f32 = 0.05;
/// How far `dispersion` splits the colour channels, as a share of the bend.
const DISPERSION_SPREAD: f32 = 0.16;
/// The share of the reach the bend-direction difference is taken over.
const KSTEP: f32 = 0.5;
/// The reference dither amplitude: `0.007843 = 2/255`.
const DITHER: f32 = 0.007843;

fn safe_normalize(v: vec2<f32>) -> vec2<f32> {
    let l = length(v);
    return select(vec2<f32>(0.0, 0.0), v / l, l > 1e-6);
}

/// The node's local axes in screen space: `ex` along +x, `ey` along +y, both unit length.
struct Axes {
    ex: vec2<f32>,
    ey: vec2<f32>,
};

fn node_axes() -> Axes {
    let raw_x = host.c1.xy - host.c0.xy;
    let raw_y = host.c3.xy - host.c0.xy;
    var a: Axes;
    a.ex = select(vec2<f32>(1.0, 0.0), raw_x / max(length(raw_x), 1e-6), length(raw_x) > 1e-6);
    a.ey = select(vec2<f32>(0.0, 1.0), raw_y / max(length(raw_y), 1e-6), length(raw_y) > 1e-6);
    return a;
}

/// Device pixel → node-local device pixels (origin at the node's centre). The local box is
/// `host.params.xy` wide/tall, so a rotated pane keeps its own axes.
fn local_px(px: vec2<f32>, a: Axes) -> vec2<f32> {
    let centre = 0.5 * (host.c0.xy + host.c2.xy);
    let rel = px - centre;
    return vec2<f32>(dot(rel, a.ex), dot(rel, a.ey));
}

/// The corner radius for the quadrant `q` is in, in device pixels. `host.corners` is
/// `[tl, tr, br, bl]` in document units.
fn corner_radius(q: vec2<f32>) -> f32 {
    let r = host.corners * host.metrics.x;
    if (q.x < 0.0) {
        return select(r.w, r.x, q.y < 0.0);
    }
    return select(r.z, r.y, q.y < 0.0);
}

struct Sd {
    /// Signed distance in device pixels, negative inside.
    d: f32,
    /// Outward unit normal in node-local device axes.
    n: vec2<f32>,
};

/// Exact rounded-box SDF with per-corner radii: distance to the nearest straight edge or corner
/// arc, sign from the inside test. The old `fields` texture held this same value in R.
fn sd_at(p: vec2<f32>) -> Sd {
    let half = 0.5 * host.params.xy;
    let q = abs(p);
    let rr = min(corner_radius(p), min(half.x, half.y));
    let corner = vec2<f32>(select(-1.0, 1.0, p.x >= 0.0), select(-1.0, 1.0, p.y >= 0.0));
    let centre = corner * (half - vec2<f32>(rr, rr));
    let in_corner = q.x > half.x - rr && q.y > half.y - rr;
    var inside: f32;
    var n_out: vec2<f32>;
    if (in_corner) {
        let v = p - centre;
        inside = rr - length(v);
        n_out = safe_normalize(v);
    } else {
        let dx = half.x - q.x;
        let dy = half.y - q.y;
        if (dx < dy) {
            inside = dx;
            n_out = vec2<f32>(select(-1.0, 1.0, p.x >= 0.0), 0.0);
        } else {
            inside = dy;
            n_out = vec2<f32>(0.0, select(-1.0, 1.0, p.y >= 0.0));
        }
    }
    return Sd(-inside, n_out);
}

/// The reference 2/255 dither, with the same hash (`fract(sin(dot(p, (12.9898, 78.233))) * 43758.547)`),
/// applied to a straight-alpha colour. It removes the banding the blur chain leaves in flat areas.
fn ditherize(c: vec3<f32>, frag: vec2<f32>) -> vec3<f32> {
    let h = fract(sin(dot(frag, vec2<f32>(12.9898, 78.233))) * 43758.547);
    let o = (h - 0.5) * DITHER;
    return min(abs(c + vec3<f32>(o, o, o)), vec3<f32>(1.0, 1.0, 1.0));
}

/// The backdrop at absolute device pixel `px`, sampled at mip level `lod`. Level `L` is the frame
/// reduced by `2^L` (a 2×2 box each level) and the sampler's linear filter is the upsample, so this
/// one call is the reference downsample → upsample blur chain; `lod = 0` is the untouched frame.
fn sample_backdrop(px: vec2<f32>, lod: f32) -> vec4<f32> {
    let dims = max(vec2<f32>(textureDimensions(sceneMips)), vec2<f32>(1.0, 1.0));
    let half_texel = 0.5 / dims;
    let uv = clamp(px / dims, half_texel, vec2<f32>(1.0, 1.0) - half_texel);
    let max_lod = f32(max(textureNumLevels(sceneMips), 1u) - 1u);
    return textureSampleLevel(sceneMips, sceneSamp, uv, clamp(lod, 0.0, max_lod));
}

/// The blur level a frost radius (device px) asks for: a level halves the frame's resolution, so a
/// radius of `2^L` px is level `L`. Radius 1 (or less) is the frame itself.
fn frost_lod(radius_px: f32) -> f32 {
    return log2(max(radius_px, 1.0));
}

/// The lens profile: how far the backdrop moves `d` pixels in from the edge, for a `depth` and a
/// `bevel` (pixels) and `refraction` (0–1). Port of the CPU `bend_at`.
fn bend_at(d: f32, depth: f32, bevel: f32, refraction: f32) -> f32 {
    if (d >= max(depth, 1e-4) + bevel) {
        return 0.0;
    }
    // 0..1 沿「进深」抬升：0 在 bevel 外沿、1 在 depth 内沿。分母必须是 **depth**（带宽度
    // = (-bevel) - (-depth - bevel)），写成 bevel 会让 t 一进内部就是 1，整个内区都顶着
    // MAX_BEND*depth 的位移采样到节点外面（Figma：`cx(-refractionDistance-bevelSize,
    // -bevelSize, eh)`，分母为 refractionDistance）。
    let t = clamp(((-d) + depth + bevel) / max(depth, 1e-5), 0.0, 1.0);
    let most = MAX_BEND * depth;
    let core = clamp(pow(t, PROFILE_EXP) * depth * refraction, -most, most);
    let rim = refraction * RIM_BEND * most;
    let e = clamp(((-d) - (-bevel - 1e-4)) / max(0.7 * bevel - 1e-4, 1e-5), 0.0, 1.0);
    return core + (rim - core) * e;
}

/// How much of the rim light falls `d` pixels in from the edge: all of it within a fifth of the
/// bevel, none a bevel in.
fn rim_light_at(d: f32, bevel: f32) -> f32 {
    return 1.0 - smoothstep(0.2 * bevel, bevel, d);
}

/// How much light an edge catches, `facing` being the cosine between its outward normal and the
/// light, plus 60% as much on the side facing away.
fn catches(facing: f32) -> f32 {
    return smoothstep(HL_LO, 1.0, facing) + HL_SECONDARY * smoothstep(HL_LO, 1.0, -facing);
}

/// How strongly the gradient across the curve shows `d` pixels in from the edge: fully on the
/// bevel, falling as the square of the way in to none at `depth`.
fn sheen_at(d: f32, depth: f32, bevel: f32) -> f32 {
    let t = clamp(((-d) - (-depth)) / max(depth - bevel, 1e-5), 0.0, 1.0);
    return t * t;
}

/// The direction the pane bends towards: towards the **deepest pixel within the lens's reach**.
/// Central difference of the analytic SDF over half the reach, exactly the old `core_dir`'s
/// four texture taps — on a straight edge it points straight in, near a corner it turns through
/// the diagonal the way the CPU renderer's smoothed normals do.
fn core_dir(p: vec2<f32>, reach: f32, n_in: vec2<f32>) -> vec2<f32> {
    let s = reach * KSTEP;
    let gx = sd_at(p + vec2<f32>(s, 0.0)).d - sd_at(p - vec2<f32>(s, 0.0)).d;
    let gy = sd_at(p + vec2<f32>(0.0, s)).d - sd_at(p - vec2<f32>(0.0, s)).d;
    let inward = vec2<f32>(-gx, -gy);
    if (length(inward) < reach * 0.05) {
        return n_in;
    }
    return safe_normalize(inward);
}

/// The backdrop seen at `px` moved by `off`, its channels split by `k` (dispersion, 0-1): red moves
/// up to `k` further out, blue up to `k` less, each smeared along the move by a triangular window of
/// seven steps. The CPU renderer's `dispersion_window`, same steps and weights.
fn dispersed(px: vec2<f32>, off: vec2<f32>, k: f32, lod: f32) -> vec3<f32> {
    if (k < 0.001) {
        return sample_backdrop(px + off, lod).rgb;
    }
    var acc = vec3<f32>(0.0, 0.0, 0.0);
    var wsum = 0.0;
    for (var i = 1; i < 7; i = i + 1) {
        let t = f32(i) / 7.0 - 0.5;
        let w = 1.0 - abs(2.0 * t);
        let r = sample_backdrop(px + off * (1.0 + (t + 0.5) * k), lod).r;
        let g = sample_backdrop(px + off * (1.0 + t * k), lod).g;
        let b = sample_backdrop(px + off * (1.0 + (t - 0.5) * k), lod).b;
        acc = acc + vec3<f32>(r, g, b) * w;
        wsum = wsum + w;
    }
    return acc / max(wsum, 1e-4);
}

@fragment
fn fs(in: HostOut) -> @location(0) vec4<f32> {
    let a = node_axes();
    let p = local_px(in.px, a);
    let s = sd_at(p);
    let coverage = clamp(0.5 - s.d, 0.0, 1.0);
    if (coverage <= 0.001) {
        discard;
    }

    let d = -s.d;                       // pixels in from the edge, positive inside
    let n_in = -s.n;                    // inward unit normal, node-local
    let per_doc = max(host.metrics.x, 1e-4);
    let depth = clamp(host.user0.w, 1.0, 100.0) * per_doc;
    let bevel = max(BEVEL_DOC * per_doc, 1e-4);
    let frost_px = clamp(host.user1.y, 0.0, 100.0) * per_doc;
    let lod = frost_lod(frost_px);
    let frag_px = in.px;

    // Past the curve nothing bends and no light falls: the frosted backdrop, dithered.
    if (d >= depth + bevel) {
        let base = sample_backdrop(frag_px, lod);
        let flat = ditherize(base.rgb, frag_px);
        let alpha = max(base.a, max(flat.r, max(flat.g, flat.b)));
        return vec4<f32>(min(flat, vec3<f32>(alpha)) * coverage, alpha * coverage);
    }

    // The curve's outward direction: away from its core, turned by `splay` towards the way away
    // from the layer's centre. Not renormalised (the CPU path does not): where the two part, the
    // bend is less.
    let toward = core_dir(p, depth + bevel, n_in);
    let away = safe_normalize(p);
    var out_dir = -toward;
    if (host.user1.z > 0.0) {
        out_dir = -toward * (1.0 - host.user1.z) + away * host.user1.z;
    }

    let bend = bend_at(d, depth, bevel, clamp(host.user0.z, 0.0, 1.0));
    // The backdrop is sampled **inwards** from where the pixel is: the lens pulls the outside in.
    let shift_local = -out_dir * bend;
    let shift = a.ex * shift_local.x + a.ey * shift_local.y;

    // Dispersion: red samples a little further out, blue a little less, smeared along the move by
    // the CPU path's own seven-step triangular window.
    let k = select(0.0, clamp(host.user1.x, 0.0, 1.0) * DISPERSION_SPREAD, bend > 0.0);
    let col = ditherize(dispersed(frag_px, shift, k, lod), frag_px);

    // Light: `light` is the CPU path's (sin, -cos) of the angle, 0 pointing up.
    let ang = host.user0.x * 0.0174532925;
    let light = vec2<f32>(sin(ang), -cos(ang));
    let n_screen = a.ex * n_in.x + a.ey * n_in.y;
    let facing = -(n_screen.x * light.x + n_screen.y * light.y);
    let rim = rim_light_at(d, bevel) * catches(facing);
    let out_screen = a.ex * out_dir.x + a.ey * out_dir.y;
    let sheen = -(out_screen.x * light.x + out_screen.y * light.y) * sheen_at(d, depth, bevel) * BROAD;
    let add = clamp(host.user0.y, 0.0, 1.0) * (rim + sheen);

    // Premultiplied output, with the same alpha rule as the CPU `lit()`:
    // `a = max(backdrop.a, colour channels)`. Forcing `a = coverage` turns every glass pane over
    // a transparent page into an opaque black rectangle (the backdrop samples are all zero).
    let v = col + vec3<f32>(add);
    let backdrop_a = sample_backdrop(frag_px, lod).a;
    let alpha = max(backdrop_a, max(v.r, max(v.g, v.b)));
    return vec4<f32>(min(v, vec3<f32>(alpha)) * coverage, alpha * coverage);
}
