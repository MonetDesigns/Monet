// FigCraft — layer blur, item contract (Isolated content).
//
// The host renders the node's own fill + children + stroke into an offscreen content layer at frame
// resolution, then runs the same separable tent blur the CPU uses (`blur.wgsl`, radius = document
// blur × scale) over it. `contentTex` is that blurred layer, at absolute device coordinates, so the
// material sample is a plain `textureSample`.
//
// No bindings of its own: the host supplies sceneTex / sceneSamp / host / contentTex in group 0.

// @fx id layer_blur
// @fx label Layer Blur
// @fx stage layer
// @fx expand u.blur
// @fx param u.blur float 0 200 1 12 "Blur"

@fragment
fn fs(@location(0) uv : vec2<f32>, @location(1) px : vec2<f32>) -> @location(0) vec4<f32> {
    // Integer pixel fetch: the host's tent already produced the exact byte the CPU writes, and a
    // linear sampler at a fractional pixel would blend neighbours (and seam at tile edges).
    let dims = vec2<i32>(textureDimensions(contentTex));
    let p = clamp(vec2<i32>(floor(px)), vec2<i32>(0, 0), max(dims - vec2<i32>(1, 1), vec2<i32>(0, 0)));
    // The content layer is premultiplied and already blurred by the host's two tent passes. The item
    // pipeline blends with One / OneMinusSrcAlpha, so the sample goes out unchanged.
    return textureLoad(contentTex, p, 0);
}
