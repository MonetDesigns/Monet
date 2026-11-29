// Monet — one separable tent-blur pass over a 256-pixel row segment, in O(1) per pixel.
//
// Same kernel as `blur.wgsl` and `figcraft_render::fx::tent_blur`: weights `r + 1 - |i|` over
// `|i| <= r`, divisor `(r + 1)^2`, integer bytes, truncating division. A direct loop costs `2r + 1`
// reads per pixel, which is what made a wide shadow the frame; here the row segment is scanned twice
// — a prefix of a prefix — and a pixel is the second difference of that double prefix at its own
// position. `r` only enters the indices and the divisor.
//
// The double prefix of 769 bytes of RGBA stays under 255 * 769^2 / 2 ≈ 75 million, so `u32` holds it
// exactly. One workgroup owns 256 pixels along the blur axis and sees `2r` samples around that span.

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
@group(0) @binding(1) var dst: texture_storage_2d<rgba8unorm, write>;
@group(0) @binding(2) var<uniform> params: Params;

const SEGMENT: u32 = 256u;
// `MAX_BLUR_SIGMA` is 128 device pixels, so the tent half width never passes 256.
const MAX_RADIUS: u32 = 256u;
// 256 outputs need 256 + 2r samples, plus one leading zero so a prefix is a difference.
const MAX_SCAN: u32 = SEGMENT + 2u * MAX_RADIUS + 1u;

var<workgroup> scan: array<vec4<u32>, 769>;

fn byte_of(v: f32, invert: bool) -> u32 {
  let b = u32(round(clamp(v, 0.0, 1.0) * 255.0));
  if (invert) {
    return 255u - b;
  }
  return b;
}

fn sample_at(base: vec2<i32>, offset: i32, horizontal: bool, dims: vec2<i32>, invert: bool) -> vec4<u32> {
  var q = base;
  if (horizontal) {
    q.x = q.x + offset;
  } else {
    q.y = q.y + offset;
  }
  if (q.x < 0 || q.y < 0 || q.x >= dims.x || q.y >= dims.y) {
    return vec4<u32>(0u, 0u, 0u, 0u);
  }
  let v = textureLoad(src, q, 0);
  return vec4<u32>(byte_of(v.r, invert), byte_of(v.g, invert), byte_of(v.b, invert), byte_of(v.a, invert));
}

@compute @workgroup_size(256, 1, 1)
fn main(@builtin(local_invocation_index) tid: u32, @builtin(workgroup_id) wid: vec3<u32>) {
  // The destination decides the extent: a smaller source reads as zero outside its bounds, and the
  // rest of the target must be written rather than left with stale pixels.
  let dims = vec2<i32>(textureDimensions(dst));
  let r = clamp(params.radius, 0, i32(MAX_RADIUS));
  let uradius = u32(r);
  let horizontal = params.horizontal != 0;
  let invert = params.invert != 0;
  let count = SEGMENT + 2u * uradius;
  let entries = count + 1u;

  // The segment starts r pixels before its first output, in the axis being blurred.
  var base = vec2<i32>(0, 0);
  if (horizontal) {
    base.x = i32(wid.x * SEGMENT) - r;
    base.y = i32(wid.y);
  } else {
    base.x = i32(wid.y);
    base.y = i32(wid.x * SEGMENT) - r;
  }

  // scan[0] = 0, scan[k] = sample k - 1.
  for (var k = tid; k < MAX_SCAN; k = k + 256u) {
    if (k == 0u) {
      scan[k] = vec4<u32>(0u, 0u, 0u, 0u);
    } else if (k < entries) {
      scan[k] = sample_at(base, i32(k) - 1, horizontal, dims, invert);
    } else {
      scan[k] = vec4<u32>(0u, 0u, 0u, 0u);
    }
  }
  workgroupBarrier();

  // Two inclusive scans in place (Hillis-Steele). A round has to read the *previous* round's
  // values: one thread's write to `scan[k]` is another thread's read of `scan[k - offset]` in the
  // same round, so fusing the two makes the result depend on how the workgroup was scheduled and
  // the same frame blurs differently run to run. Each thread stages its four values in registers,
  // the barrier closes the read phase, and only then does anything get written.
  var staged: array<vec4<u32>, 4>;
  for (var round = 0; round < 2; round = round + 1) {
    var offset: u32 = 1u;
    loop {
      if (offset >= MAX_SCAN) { break; }
      for (var i = 0u; i < 4u; i = i + 1u) {
        let k = tid + i * SEGMENT;
        var next = vec4<u32>(0u, 0u, 0u, 0u);
        if (k < MAX_SCAN && k >= offset) {
          next = scan[k] + scan[k - offset];
        }
        staged[i] = next;
      }
      workgroupBarrier();
      for (var i = 0u; i < 4u; i = i + 1u) {
        let k = tid + i * SEGMENT;
        if (k < MAX_SCAN && k >= offset) {
          scan[k] = staged[i];
        }
      }
      workgroupBarrier();
      offset = offset * 2u;
    }
  }

  let j = tid;
  if (j >= SEGMENT) { return; }
  var at = vec2<i32>(0, 0);
  if (horizontal) {
    at.x = i32(wid.x * SEGMENT + j);
    at.y = i32(wid.y);
  } else {
    at.x = i32(wid.y);
    at.y = i32(wid.x * SEGMENT + j);
  }
  if (at.x >= dims.x || at.y >= dims.y) { return; }
  // E(t), the double prefix of the samples, is `scan[t + 1]`; the tent is its second difference at
  // the pixel's own position: E(j + 2r) - 2 E(j + r - 1) + E(j - 2), zero before the segment.
  let a = scan[j + 2u * uradius + 1u];
  let b = scan[j + uradius];
  // `select` evaluates both arms, so the index is clamped before it is used.
  let ci = i32(j) - 1;
  let c = select(vec4<u32>(0u, 0u, 0u, 0u), scan[u32(max(ci, 0))], ci >= 0);
  let width = uradius + 1u;
  let sum = a + c - 2u * b;
  let avg = sum / (width * width);
  textureStore(dst, at, vec4<f32>(f32(avg.x), f32(avg.y), f32(avg.z), f32(avg.w)) / 255.0);
}
