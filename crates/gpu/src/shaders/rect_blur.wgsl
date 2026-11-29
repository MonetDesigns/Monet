// Monet — Figma's rounded-rectangle blur, ported from its own shader.
//
// Source: the `RoundedRectangleBlur` fragment inside Figma 126.12.8's compiled wasm, recovered as
// GLSL ES 3.00 text (`g`/`i`/`j`/`l`/`u`/`x`/`y` in the minified source, renamed here). It is **not
// a Gaussian**: the kernel is a unit tent, `i(h) = max(0, 1 - |h|)`, and `g` is that tent's CDF. A
// rounded box is convolved with it analytically per axis, with four samples only where the corner
// arc makes the span non-linear. That is why Figma's shadows keep a crisp plateau and a linear
// falloff while three box passes round everything off.
//
// Everything is normalised by the blur radius before it gets here: `halfSize` and `corner` are in
// units of `blurRadius`, so the kernel is always one unit wide and the math is scale-free.
//
// This file is the reference implementation. It is not wired into the frame yet: the shadow chain
// still runs caster -> six box passes. See `docs/pipeline-master-plan-20261129.md`.

struct Params {
  // Centre of the box in device pixels.
  center: vec2<f32>,
  // Half extents in device pixels.
  half_size: vec2<f32>,
  // Corner radius in device pixels.
  corner: f32,
  // Blur radius in device pixels (the tent's half width).
  blur: f32,
};

struct Tint {
  color: vec4<f32>,
  // Device-pixel clip [x, y, w, h]; w < 0 means no clip.
  clip: vec4<f32>,
};

@group(0) @binding(0) var<uniform> params: Params;
@group(0) @binding(1) var<uniform> tint: Tint;

/// The tent's CDF: 0 below -1, quadratic rise, quadratic shoulder, 1 above 1.
fn tent_cdf(h: f32) -> f32 {
  if (h < -1.0) {
    return 0.0;
  }
  if (h < 0.0) {
    let t = h + 1.0;
    return 0.5 * t * t;
  }
  if (h < 1.0) {
    return 0.5 - 0.5 * h * (h - 2.0);
  }
  return 1.0;
}

/// The tent itself — the kernel being integrated.
fn tent(h: f32) -> f32 {
  return max(0.0, 1.0 - abs(h));
}

/// One axis of a plain box: the CDF difference across the two edges.
fn box_axis(lo: f32, hi: f32) -> f32 {
  return tent_cdf(hi) - tent_cdf(lo);
}

/// One axis of a rounded box: the corner arc shortens the span by `sqrt(cr^2 - r^2)` where the
/// sample line is `r` past the straight edge. `n` is the sample coordinate on the other axis.
fn corner_axis(m: f32, n: f32, cr: f32, half: f32) -> f32 {
  // How far the straight edge is inset at this offset along the other axis (<= 0 inside it).
  let r = min(half - cr - abs(n), 0.0);
  let shorten = sqrt(max(0.0, cr * cr - r * r));
  let s = half - cr + shorten;
  return tent_cdf(m + s) - tent_cdf(m - s);
}

/// Figma's `y`: the coverage of a rounded box at `p`, in blur-radius units.
///
/// Four samples along the minor axis, weighted by the tent, times the exact CDF mass the samples
/// span. The interior is not sampled at all — the caller answers 1 inside `half - corner - 1`,
/// which is the plateau no kernel can reach.
fn rounded_box_coverage(p: vec2<f32>, half: vec2<f32>, cr: f32) -> f32 {
  let equator = abs(p.x) > abs(p.y);
  // The axis with the larger coordinate is integrated exactly; the other one is sampled.
  let major = select(p.y, p.x, equator);
  let minor = select(p.x, p.y, equator);
  let minor_half = select(half.x, half.y, equator);
  let major_half = select(half.y, half.x, equator);

  let lo = clamp(minor - minor_half, -1.0, 1.0);
  let hi = clamp(minor + minor_half, -1.0, 1.0);
  if (lo == hi) {
    return 0.0;
  }
  let step = (hi - lo) * 0.25;
  var v = lo + step * 0.5;
  var sum = 0.0;
  var weight = 0.0;
  for (var i = 0; i < 4; i = i + 1) {
    let w = tent(v);
    // `corner_axis` takes the exact axis first and the sampled offset second.
    let span = select(
      corner_axis(minor - v, major, cr, major_half),
      corner_axis(major, minor - v, cr, minor_half),
      equator,
    );
    sum = sum + span * w;
    weight = weight + w;
    v = v + step;
  }
  if (weight <= 0.0) {
    return 0.0;
  }
  return sum * (tent_cdf(hi) - tent_cdf(lo)) / weight;
}

fn coverage_at(pos: vec2<f32>) -> f32 {
  let blur = max(params.blur, 1e-6);
  let half = params.half_size / blur;
  let cr = clamp(params.corner / blur, 0.0, min(half.x, half.y));
  let p = (pos - params.center) / blur;
  // The plateau: nothing the unit tent reaches, so the exact answer is 1.
  if (all(abs(p) < half - vec2(cr + 1.0))) {
    return 1.0;
  }
  if (cr <= 0.0) {
    return box_axis(p.x - half.x, p.x + half.x) * box_axis(p.y - half.y, p.y + half.y);
  }
  return rounded_box_coverage(p, half, cr);
}

// One full-screen triangle: the shadow is an area, not a texture, so there is nothing to sample.
// The vertex shader's NDC is mapped through the pass's viewport, and `coverage_at` reads the
// resulting device pixel directly.

struct VsOut {
  @builtin(position) pos: vec4<f32>,
};

@vertex
fn vs(@builtin(vertex_index) vi: u32) -> VsOut {
  var pts = array<vec2<f32>, 3>(vec2<f32>(-1.0, -1.0), vec2<f32>(3.0, -1.0), vec2<f32>(-1.0, 3.0));
  var o: VsOut;
  o.pos = vec4<f32>(pts[vi], 0.0, 1.0);
  return o;
}

@fragment
fn fs(in: VsOut) -> @location(0) vec4<f32> {
  let c = tint.clip;
  if (c.z >= 0.0) {
    if (in.pos.x < c.x || in.pos.y < c.y || in.pos.x >= c.x + c.z || in.pos.y >= c.y + c.w) {
      discard;
    }
  }
  let a = coverage_at(in.pos.xy) * tint.color.a;
  if (a <= 0.0) {
    discard;
  }
  return vec4<f32>(tint.color.r * a, tint.color.g * a, tint.color.b * a, a);
}
