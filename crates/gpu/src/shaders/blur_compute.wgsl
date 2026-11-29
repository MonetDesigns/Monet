// Monet — one separable box-blur pass over a whole row segment, in O(1) per pixel.
//
// The fragment version sums `2r + 1` bytes per output pixel, so cost grows with the radius; at 4x a
// shadow's radius is 48-160 and the loop is the frame. A window sum is a prefix-sum difference, so
// this pass scans the segment once in shared memory and every output pixel is two subtractions.
//
// Integer bytes throughout, exactly like the fragment version and `fx::box_blur_row`: a byte is
// inverted before the first inner-shadow pass, summed as a u32, divided with truncation and written
// back. Nothing here rounds in floating point.
//
// One workgroup owns 256 pixels along the blur axis, so it must see 2r samples outside that span.

struct Params {
  // Window radius in pixels; 0 copies the source.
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
// 256 outputs need 256 + 2r inputs; r is capped at 128, and one leading zero makes it 513 entries.
const MAX_SCAN: u32 = 513u;

var<workgroup> scan: array<vec4<u32>, 513>;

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
  // The destination decides the extent: the fragment version is a full-screen triangle, so it writes
  // every target pixel (a smaller source reads as zero outside its bounds). Keying off the source
  // instead leaves the rest of the target untouched, which is a visible band of stale pixels.
  let dims = vec2<i32>(textureDimensions(dst));
  let r = max(params.radius, 0);
  let horizontal = params.horizontal != 0;
  let invert = params.invert != 0;
  let span = SEGMENT + 2u * u32(r);
  // One leading zero so `scan[k]` is the sum of the first k samples and a window is a difference.
  let count = span + 1u;

  // The segment starts r pixels before its first output, in the axis being blurred.
  var base = vec2<i32>(0, 0);
  if (horizontal) {
    base.x = i32(wid.x * SEGMENT) - r;
    base.y = i32(wid.y);
  } else {
    base.x = i32(wid.y);
    base.y = i32(wid.x * SEGMENT) - r;
  }

  // Fill [0, count): scan[0] = 0, scan[k] = sample k-1.
  for (var k = tid; k < MAX_SCAN; k = k + 256u) {
    if (k == 0u) {
      scan[k] = vec4<u32>(0u, 0u, 0u, 0u);
    } else if (k < count) {
      scan[k] = sample_at(base, i32(k) - 1, horizontal, dims, invert);
    } else {
      scan[k] = vec4<u32>(0u, 0u, 0u, 0u);
    }
  }
  workgroupBarrier();

  // Inclusive Hillis-Steele scan over [0, MAX_SCAN). Every round reads `scan[k - offset]` while
  // another thread may be writing it, so the round is fenced on both sides.
  var offset: u32 = 1u;
  loop {
    if (offset >= MAX_SCAN) { break; }
    workgroupBarrier();
    for (var k = tid; k < MAX_SCAN; k = k + 256u) {
      if (k >= offset) {
        scan[k] = scan[k] + scan[k - offset];
      }
    }
    workgroupBarrier();
    offset = offset * 2u;
  }

  let window = 2u * u32(r) + 1u;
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
  let sum = scan[j + 2u * u32(r) + 1u] - scan[j];
  let avg = sum / window;
  textureStore(dst, at, vec4<f32>(f32(avg.x), f32(avg.y), f32(avg.z), f32(avg.w)) / 255.0);
}
