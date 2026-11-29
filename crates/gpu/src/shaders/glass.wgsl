// Monet — one glass pane, CPU glass maths in a full-frame pass.
//
// The CPU renderer builds a node-sized glass pixmap and composites it at the node's Z. This shader
// draws the same pane into the frame directly: the uniform carries the node's device box, so the
// fragment knows its local position, computes the rounded-rect SDF, bends the already-blurred
// backdrop, and writes a premultiplied glass colour. The backdrop is the frame's copy after the
// existing box blur chain (the frost stand-in).

struct Uniforms {
  resolution: vec2<f32>,
  origin: vec2<f32>,
  size: vec2<f32>,
  // radius, depth, bevel, refraction
  shape: vec4<f32>,
  // dispersion, splay, light angle (degrees), light intensity
  light: vec4<f32>,
};
@group(0) @binding(0) var backdrop: texture_2d<f32>;
@group(0) @binding(1) var samp: sampler;
@group(0) @binding(2) var<uniform> u: Uniforms;

const PROFILE_EXP: f32 = 3.5;
const MAX_BEND: f32 = 0.999;
const RIM_BEND: f32 = 0.2;
const HL_LO: f32 = 0.35;
const HL_SECONDARY: f32 = 0.6;
const BROAD: f32 = 0.05;
const DISPERSION_SPREAD: f32 = 0.16;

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

fn lin(a: f32, b: f32, x: f32) -> f32 {
  return clamp((x - a) / max(b - a, 1e-5), 0.0, 1.0);
}

fn rounded_sd(p: vec2<f32>, half: vec2<f32>, r: f32) -> f32 {
  let q = abs(p) - half + vec2<f32>(r, r);
  let k = max(q, vec2<f32>(0.0, 0.0));
  return length(k) + min(max(q.x, q.y), 0.0) - r;
}

fn rounded_n(p: vec2<f32>, half: vec2<f32>, r: f32) -> vec2<f32> {
  let q = abs(p) - half + vec2<f32>(r, r);
  let k = max(q, vec2<f32>(0.0, 0.0));
  let n = select(vec2<f32>(0.0, 0.0), normalize(k), length(k) > 1e-6);
  let s = select(vec2<f32>(1.0, 1.0), vec2<f32>(-1.0, -1.0), vec2<bool>(p.x < 0.0, p.y < 0.0));
  if (q.x > 0.0 && q.y > 0.0) {
    return vec2<f32>(n.x * s.x, n.y * s.y);
  }
  if (q.x > q.y) {
    return vec2<f32>(s.x, 0.0);
  }
  return vec2<f32>(0.0, s.y);
}

fn bend_at(d: f32, depth: f32, bevel: f32, refraction: f32) -> f32 {
  if (d >= max(depth, 1e-4) + bevel) {
    return 0.0;
  }
  let t = lin(-depth - bevel, -bevel, -d);
  let most = MAX_BEND * depth;
  let core = clamp(pow(t, PROFILE_EXP) * depth * refraction, -most, most);
  let rim = refraction * RIM_BEND * most;
  let e = lin(-bevel - 1e-4, -0.3 * bevel, -d);
  return core + (rim - core) * e;
}

fn rim_light_at(d: f32, bevel: f32) -> f32 {
  return 1.0 - smoothstep(0.2 * bevel, bevel, d);
}

fn catches(facing: f32) -> f32 {
  return smoothstep(HL_LO, 1.0, facing) + HL_SECONDARY * smoothstep(HL_LO, 1.0, -facing);
}

fn sheen_at(d: f32, depth: f32, bevel: f32) -> f32 {
  let t = lin(-depth, -bevel + 1e-4, -d);
  return t * t;
}

fn sample_at(uv: vec2<f32>) -> vec4<f32> {
  return textureSampleLevel(backdrop, samp, clamp(uv, vec2<f32>(0.0, 0.0), vec2<f32>(1.0, 1.0)), 0.0);
}

fn dispersed(uv: vec2<f32>, off: vec2<f32>, k: f32) -> vec3<f32> {
  if (k < 0.001) {
    return sample_at(uv + off).rgb;
  }
  var acc = vec3<f32>(0.0, 0.0, 0.0);
  var wsum = 0.0;
  for (var i = 1; i < 7; i = i + 1) {
    let t = f32(i) / 7.0 - 0.5;
    let w = 1.0 - abs(2.0 * t);
    let r = sample_at(uv + off * (1.0 + (t + 0.5) * k)).r;
    let g = sample_at(uv + off * (1.0 + t * k)).g;
    let b = sample_at(uv + off * (1.0 + (t - 0.5) * k)).b;
    acc = acc + vec3<f32>(r, g, b) * w;
    wsum = wsum + w;
  }
  return acc / max(wsum, 1e-4);
}

@fragment
fn fs(in: VsOut) -> @location(0) vec4<f32> {
  let frag = in.pos.xy;
  let half = u.size * 0.5;
  let p = frag - (u.origin + half);
  let sd = rounded_sd(p, half, u.shape.x);
  let coverage = clamp(0.5 - sd, 0.0, 1.0);
  if (coverage <= 0.001) {
    discard;
  }
  let d = max(-sd, 0.0);
  let inward = -rounded_n(p, half, u.shape.x);
  let depth = u.shape.y;
  let bevel = u.shape.z;
  let refraction = u.shape.w;
  if (d >= depth + bevel) {
    return vec4<f32>(sample_at(frag / u.resolution).rgb * coverage, coverage);
  }
  let reach = depth + bevel;
  let rounds = max(u.shape.x, reach);
  let toward = -rounded_n(p, half, min(rounds, min(half.x, half.y)));
  let away = normalize(p + vec2<f32>(1e-6, 0.0));
  let splay = clamp(u.light.y, 0.0, 1.0);
  let out_dir = -toward * (1.0 - splay) + away * splay;
  let bend = bend_at(d, depth, bevel, refraction);
  let off = (-out_dir * bend) / u.resolution;
  let k = select(0.0, clamp(u.light.x, 0.0, 1.0) * DISPERSION_SPREAD, bend > 0.0);
  let col = dispersed(frag / u.resolution, off, k);
  let ang = u.light.z * 0.0174532925;
  let light = vec2<f32>(sin(ang), -cos(ang));
  let facing = -(inward.x * light.x + inward.y * light.y);
  let rim = rim_light_at(d, bevel) * catches(facing);
  let sheen = -(out_dir.x * light.x + out_dir.y * light.y) * sheen_at(d, depth, bevel) * BROAD;
  let add = clamp(u.light.w, 0.0, 1.0) * (rim + sheen);
  let rgb = max(col + vec3<f32>(add), vec3<f32>(0.0, 0.0, 0.0));
  let a = max(coverage, max(rgb.r, max(rgb.g, rgb.b)));
  return vec4<f32>(rgb * coverage, a * coverage);
}
