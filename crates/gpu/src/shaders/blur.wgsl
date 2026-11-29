// Monet — one separable tent-blur pass, matching `figcraft_render::fx::tent_blur` byte for byte.
//
// Figma's blur is not a Gaussian: the kernel is `max(0, 1 - |h|)` — a tent — with the document's
// `sigma` defining its half width as `2 sigma`. The CPU runs one tent convolution per axis with
// integer weights `r + 1 - |i|` and divisor `(r + 1)^2`; this pass is that convolution on one axis.
//
// A short radius (sigma at most 24) takes this fragment loop. Longer ones take `blur_compute.wgsl`,
// whose prefix sums give the same bytes in constant time per pixel.

struct Params {
  // Tent half width in pixels (`2 sigma`); 0 copies the source.
  radius: i32,
  // 1 = along x (rows), 0 = along y (columns).
  horizontal: i32,
  // 1 = read 255 - byte (the CPU's `invert_alpha`, before an inner shadow is blurred).
  invert: i32,
  pad: i32,
};
@group(0) @binding(0) var src: texture_2d<f32>;
@group(0) @binding(1) var<uniform> params: Params;

struct VsOut {
  @builtin(position) pos: vec4<f32>,
};

@vertex
fn vs(@builtin(vertex_index) vi: u32) -> VsOut {
  // One oversized triangle covers the whole target.
  var pts = array<vec2<f32>, 3>(vec2<f32>(-1.0, -1.0), vec2<f32>(3.0, -1.0), vec2<f32>(-1.0, 3.0));
  var o: VsOut;
  o.pos = vec4<f32>(pts[vi], 0.0, 1.0);
  return o;
}

fn byte_of(v: f32, invert: bool) -> u32 {
  let b = u32(round(clamp(v, 0.0, 1.0) * 255.0));
  if (invert) {
    return 255u - b;
  }
  return b;
}

@fragment
fn fs(in: VsOut) -> @location(0) vec4<f32> {
  let dims = vec2<i32>(textureDimensions(src, 0));
  let p = vec2<i32>(i32(floor(in.pos.x)), i32(floor(in.pos.y)));
  let r = max(params.radius, 0);
  let invert = params.invert != 0;
  var sum = vec4<u32>(0u, 0u, 0u, 0u);
  for (var i = -r; i <= r; i = i + 1) {
    var q = p;
    if (params.horizontal != 0) {
      q.x = q.x + i;
    } else {
      q.y = q.y + i;
    }
    if (q.x < 0 || q.y < 0 || q.x >= dims.x || q.y >= dims.y) {
      continue;
    }
    let v = textureLoad(src, q, 0);
    let w = u32(r + 1 - abs(i));
    sum = sum + w * vec4<u32>(byte_of(v.r, invert), byte_of(v.g, invert), byte_of(v.b, invert), byte_of(v.a, invert));
  }
  let width = u32(r) + 1u;
  // The CPU sums bytes and divides with integer truncation, then writes the byte. Dividing in
  // floating point first rounds `[0,0,2]` / 4 up to one byte where the CPU writes zero.
  let avg = sum / (width * width);
  return vec4<f32>(f32(avg.x), f32(avg.y), f32(avg.z), f32(avg.w)) / 255.0;
}
