// FigCraft — 外置材质（**item 契约**）：节点自己的表面。
//
// 这份文件是给“材质就是场景里的一个 item”那条通道写的，不是旧的整页 overlay pass。host 负责
// 四边形和变换，shader 只拿到：
//
//   uv        0..1，节点自己的框（旋转/缩放下由 host 的四个角点插值）
//   px        设备像素坐标
//   sceneTex  节点**下面**的帧 —— 节点自己还没画，所以这里没有它，也不需要谁去挖洞
//   host.params.xy  节点在屏幕上的尺寸（设备像素）；.zw = 1/帧宽、1/帧高
//
// 因此这里能做旧的整页材质做不到的事：跟随节点、按节点尺寸谈“边缘”、读节点自己的填充。
//
// 效果：在节点已有的像素上加一层很轻的胶片颗粒，并压一点四角（暗角）。它不改变 alpha，
// 所以节点下面的东西照样透出来，文字和阴影也不会被抠掉。

fn hash21(p: vec2<f32>) -> f32 {
    var q = fract(p * vec2<f32>(0.1031, 0.1030));
    q += dot(q, q.yx + 33.33);
    return fract((q.x + q.y) * q.x);
}

@fragment
fn fs(@location(0) uv: vec2<f32>, @location(1) px: vec2<f32>) -> @location(0) vec4<f32> {
    let back = textureSample(sceneTex, sceneSamp, px * host.params.zw);

    // 颗粒挂在**节点自己的格子**上（uv 网格），不是设备像素上。
    // 用 `floor(px)` 的话，每缩放一档、每个屏幕像素对应的内容都变了，噪声整体重掷 —— 拖动和
    // 缩放时看起来就是「颗粒在爬」。挂在 uv 上以后，颗粒跟着节点走：缩放只改变它的密度，
    // 不会重掷；放大到很高时它变成一层柔和的纹理，而不是满屏乱闪。
    let cell = floor(uv * vec2<f32>(220.0, 220.0));
    let grain = (hash21(cell) - 0.5) * 0.10 * back.a;

    // 暗角按节点自己的 uv 算，节点多大都不会变形。
    let d = length(uv - vec2<f32>(0.5, 0.5)) * 1.41421356;
    let shade = 1.0 - 0.28 * smoothstep(0.45, 1.0, d);

    return vec4<f32>(back.rgb * shade + vec3<f32>(grain), back.a);
}
