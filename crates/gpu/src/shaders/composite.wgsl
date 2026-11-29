// Monet — composite one resolved group layer into its parent.
//
// The group's children were drawn into a transparent layer sized to the group's own bounds. This
// quad covers exactly that destination rectangle in the parent; it multiplies all four premultiplied
// channels by the group's alpha, and the pass blend stacks it in painter's order exactly once.
//
// `globals.pad` is the parent target's device-space origin, so the same shader works for the frame
// (origin 0,0) and for a nested group target.

struct Globals {
  size: vec2<f32>,
  pad: vec2<f32>,
};
@group(0) @binding(0) var<uniform> globals: Globals;

struct Params {
  opacity: vec4<f32>,
  // Device-space destination [x, y, w, h] in the parent.
  dest: vec4<f32>,
};
@group(1) @binding(0) var src: texture_2d<f32>;
@group(1) @binding(1) var samp: sampler;
@group(1) @binding(2) var<uniform> params: Params;

struct VsOut {
  @builtin(position) pos: vec4<f32>,
  @location(0) uv: vec2<f32>,
};

@vertex
fn vs(@builtin(vertex_index) vi: u32) -> VsOut {
  var corners = array<vec2<f32>, 6>(
    vec2<f32>(0.0, 0.0), vec2<f32>(1.0, 0.0), vec2<f32>(0.0, 1.0),
    vec2<f32>(0.0, 1.0), vec2<f32>(1.0, 0.0), vec2<f32>(1.0, 1.0),
  );
  let c = corners[vi];
  let d = params.dest.xy + c * params.dest.zw;
  let local = d - globals.pad;
  var o: VsOut;
  o.pos = vec4<f32>(local / globals.size * vec2<f32>(2.0, -2.0) + vec2<f32>(-1.0, 1.0), 0.0, 1.0);
  o.uv = c;
  return o;
}

@fragment
fn fs(in: VsOut) -> @location(0) vec4<f32> {
  let s = textureSample(src, samp, in.uv);
  return s * params.opacity.x;
}
