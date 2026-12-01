// FigCraft — 背景模糊，作为 item 契约材质（第四份迁过来的 shipped 材质）。
//
// 对照 Figma：`SHADER_SOURCE_MASK_BACKGROUND_BLUR_TILE_FRAGMENT`
//   if (shape.a == 0.0) discard;  return blurredBackdrop;
// 旧通道从 `fields` 纹理拿 `shape.a`；item 契约没有 fields，但节点形状就在 host 里：
// `params.xy` 是节点尺寸，`corners` 是 `[tl, tr, br, bl]` 四个圆角。这里用解析 SDF 算覆盖，
// 圆角外 discard，和旧 `fields.a` 的作用一样，只是不再需要一张 CPU 生成的形状图。
//
// 模糊本身走 backdrop 的 mip 链：2×2 box 降采样 + 线性采样，一次 `textureSampleLevel` 完成。
// `sceneMips` 只在源码出现时才由 host 建链；这个文件出现，所以它付这条链的钱。
//
// 半径语义：Figma 的 blurRadius 是 box 半宽；本项目 frost 的约定是 level = log2(radius px)。
// 旧文件用 BLUR_SEMANTICS 区分；这里保持 1.0，和迁移前逐像素对齐。

// @fx id background_blur
// @fx label Background Blur
// @fx param u.blur float 0 200 1 12 "Blur"

fn corner_radius(p: vec2<f32>, radii: vec4<f32>) -> f32 {
    // p 以节点中心为原点、y 向下；radii 顺序 [tl, tr, br, bl]。
    if (p.x >= 0.0) {
        if (p.y >= 0.0) { return radii.z; }
        return radii.y;
    }
    if (p.y >= 0.0) { return radii.w; }
    return radii.x;
}

fn rounded_rect_distance(p: vec2<f32>, half: vec2<f32>, radii: vec4<f32>) -> f32 {
    let r = clamp(corner_radius(p, radii), 0.0, min(half.x, half.y));
    let q = abs(p) - half + vec2<f32>(r, r);
    return length(max(q, vec2<f32>(0.0, 0.0))) - r;
}

@fragment
fn fs(@location(0) uv: vec2<f32>, @location(1) px: vec2<f32>) -> @location(0) vec4<f32> {
    // 节点本地坐标：c0 是外扩后的左上角，两条边给轴向；减掉 expand 回到节点自己的左上角。
    let nu = normalize(host.c1.xy - host.c0.xy);
    let nv = normalize(host.c3.xy - host.c0.xy);
    let d = px - host.c0.xy;
    let local = vec2<f32>(dot(d, nu), dot(d, nv)) - vec2<f32>(host.metrics.z * host.metrics.x);
    // 设备 px → 文档 px；圆角与尺寸都在文档单位里算，缩放只影响最后的 1 px 边带。
    let p = local * host.metrics.y;
    let half = 0.5 * host.params.xy * host.metrics.y;
    let q = p - half;
    let distance_px = rounded_rect_distance(q, half, host.corners) * host.metrics.x;
    let coverage = clamp(0.5 - distance_px, 0.0, 1.0);
    if (coverage <= 0.001) {
        discard;
    }
    let radius_px = max(host.user0.x, 0.0) * host.metrics.x;
    let lod = log2(max(radius_px, 1.0));
    // px 是设备像素，params.zw 是 1 / 目标尺寸；uv 是节点框的 0..1，不能拿来读整帧。
    let c = textureSampleLevel(sceneMips, sceneSamp, px * host.params.zw, lod);
    // item 契约的输出是预乘 alpha：覆盖只乘一次，颜色和 alpha 一起缩。
    return vec4<f32>(c.rgb * coverage, c.a * coverage);
}
