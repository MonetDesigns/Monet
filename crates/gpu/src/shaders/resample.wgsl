// Monet — resample one texture onto a whole target.
//
// A blur wider than the shader's scan cannot run at frame resolution, so the frame is halved until
// the kernel fits and blurred there; these passes are the halvings, and their readers scale their
// own coordinates down instead of asking for a frame-sized copy. One triangle covers the target and
// the sampler decides the filter, so a halving with a linear tap is a true 2x2 box average.

@group(0) @binding(0) var src: texture_2d<f32>;
@group(0) @binding(1) var samp: sampler;

struct VsOut {
  @builtin(position) pos: vec4<f32>,
  @location(0) uv: vec2<f32>,
};

@vertex
fn vs(@builtin(vertex_index) vi: u32) -> VsOut {
  var pts = array<vec2<f32>, 3>(vec2<f32>(-1.0, -1.0), vec2<f32>(3.0, -1.0), vec2<f32>(-1.0, 3.0));
  let p = pts[vi];
  var o: VsOut;
  o.pos = vec4<f32>(p, 0.0, 1.0);
  // Device space runs top-down, the texture's uv bottom-up: flip y so row 0 stays row 0.
  o.uv = vec2<f32>(p.x * 0.5 + 0.5, 0.5 - p.y * 0.5);
  return o;
}

@fragment
fn fs(in: VsOut) -> @location(0) vec4<f32> {
  return textureSample(src, samp, in.uv);
}
