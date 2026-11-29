// Monet — M2 mesh pipeline.
//
// One draw per tessellated path: the vertices are already in **device pixels** (the document and view
// transforms are baked in when the scene is built). Coverage comes from the 4× multisampled target,
// so the shader writes a premultiplied colour and lets the samples be the antialiasing — the same
// job the SDF's `fwidth` coverage does on the other pipeline.
//
// A path's paint is evaluated per fragment: each vertex carries the node-local position, and the
// paint record carries the node box plus the same gradient handles an SDF instance uses. Solid paths
// get a one-stop paint; gradients get up to six premultiplied stops. This is what lets a gradient on
// a vector network / stroke stay on the GPU instead of falling back to the CPU.
//
// A per-vertex clip rectangle discards fragments outside the ancestor clips (vertex-flat, because it
// is the same for the whole path).

struct Globals {
  size: vec2<f32>,
  pad: vec2<f32>,
};
@group(0) @binding(0) var<uniform> globals: Globals;

struct MeshPaint {
  // size = (width, height in document units, paint kind, stop count)
  size: vec4<f32>,
  // gradient handles in the unit box: from.xy, to.xy
  p0: vec4<f32>,
  // width handle.xy
  p1: vec4<f32>,
  // stop positions (up to 8 slots, at most 6 used)
  stop_pos: array<f32, 8>,
  // stop colours, premultiplied and with the node opacity folded in
  stop_col: array<vec4<f32>, 6>,
};
@group(1) @binding(0) var<storage, read> paints: array<MeshPaint>;

struct VsOut {
  @builtin(position) pos: vec4<f32>,
  @location(0) local: vec2<f32>,
  @location(1) @interpolate(flat) paint: u32,
  @location(2) @interpolate(flat) clip: vec4<f32>,
  @location(3) @interpolate(flat) clip_radii: vec4<f32>,
};

@vertex
fn vs(
  @location(0) p: vec2<f32>,
  @location(1) local: vec2<f32>,
  @location(2) paint: u32,
  @location(3) clip: vec4<f32>,
  @location(4) clip_radii: vec4<f32>,
) -> VsOut {
  var o: VsOut;
  o.pos = vec4<f32>((p - globals.pad) / globals.size * vec2<f32>(2.0, -2.0) + vec2<f32>(-1.0, 1.0), 0.0, 1.0);
  o.local = local;
  o.paint = paint;
  o.clip = clip;
  o.clip_radii = clip_radii;
  return o;
}

// Coverage of the ancestor clip at `pos`; see the shape shader for the rounded-corner SDF.
fn clip_mask(pos: vec2<f32>, clip: vec4<f32>, radii: vec4<f32>) -> f32 {
  if (clip.z < 0.0) {
    return 1.0;
  }
  if (clip.z == 0.0 || clip.w == 0.0) {
    return 0.0;
  }
  let rounded = radii.x > 0.0 || radii.y > 0.0 || radii.z > 0.0 || radii.w > 0.0;
  if (!rounded) {
    if (pos.x < clip.x || pos.y < clip.y || pos.x >= clip.x + clip.z || pos.y >= clip.y + clip.w) {
      return 0.0;
    }
    return 1.0;
  }
  let half = clip.zw * 0.5;
  let p = pos - (clip.xy + half);
  var r = radii.x;
  if (p.x >= 0.0) {
    if (p.y < 0.0) { r = radii.y; } else { r = radii.z; }
  } else if (p.y >= 0.0) {
    r = radii.w;
  }
  let q = abs(p) - half + vec2<f32>(r);
  let sd = length(max(q, vec2<f32>(0.0))) + min(max(q.x, q.y), 0.0) - r;
  let w = max(fwidth(sd), 1e-5);
  return 1.0 - smoothstep(-0.5, 0.5, sd / w);
}

// Piecewise-linear in premultiplied space, like the CPU's gradient shader.
fn stop_color(paint: MeshPaint, n: i32, t: f32) -> vec4<f32> {
  var pos = paint.stop_pos;
  var col = paint.stop_col;
  if (n <= 1) {
    return col[0];
  }
  var i: i32 = 0;
  for (var k: i32 = 1; k < 6; k = k + 1) {
    if (k >= n) {
      break;
    }
    if (t >= pos[k]) {
      i = k;
    }
  }
  if (i >= n - 1) {
    return col[n - 1];
  }
  let t0 = pos[i];
  let t1 = pos[i + 1];
  let f = clamp((t - t0) / max(t1 - t0, 1e-6), 0.0, 1.0);
  return mix(col[i], col[i + 1], f);
}

// The paint at `local` (document units), premultiplied.
fn paint_color(paint: MeshPaint, local: vec2<f32>) -> vec4<f32> {
  let kind = i32(round(paint.size.z));
  let n = i32(round(paint.size.w));
  if (kind == 0) {
    return paint.stop_col[0];
  }
  let size = max(paint.size.xy, vec2<f32>(1e-6));
  let u = local / size;
  let gstart = paint.p0.xy;
  let gend = paint.p0.zw;
  // The third handle is absolute; the frame's second axis runs from `gstart` to it (the CPU's
  // `handle_frame` maps (0,0)→from, (1,0)→to, (0,1)→width in the unit box).
  let gwidth = paint.p1.xy;
  let ax = gend - gstart;
  let bx = gwidth - gstart;
  let det = ax.x * bx.y - ax.y * bx.x;
  let dp = u - gstart;
  var q = vec2<f32>(0.0, 0.0);
  if (abs(det) > 1e-9) {
    q = vec2<f32>((bx.y * dp.x - bx.x * dp.y) / det, (-ax.y * dp.x + ax.x * dp.y) / det);
  }
  var t = 0.0;
  if (kind == 1) {
    t = q.x;
  } else if (kind == 2) {
    t = length(q);
  } else if (kind == 3) {
    t = fract(atan2(q.y, q.x) / 6.2831853072 + 1.0);
  } else {
    t = abs(q.x) + abs(q.y);
  }
  return stop_color(paint, n, clamp(t, 0.0, 1.0));
}

@fragment
fn fs(in: VsOut) -> @location(0) vec4<f32> {
  let clip_a = clip_mask(in.pos.xy, in.clip, in.clip_radii);
  if (clip_a <= 0.0) {
    discard;
  }
  let pm = paint_color(paints[in.paint], in.local);
  if (pm.a <= 0.0) {
    discard;
  }
  return pm * clip_a;
}
