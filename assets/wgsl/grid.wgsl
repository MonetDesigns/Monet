// FigCraft — 布局网格 / 像素网格（item 契约材质）。
//
// 这是从旧 overlay 通道迁过来的第二份材质：不再自带 binding、不写顶点阶段，只写片元，坐标与缩放
// 从 host 拿。挂在**它所属的那个节点**上（通常是画板 / Frame），因此跟着节点走，不跟视口走。
//
// `px`、`params.xy`（节点屏幕尺寸）都是设备像素；本地坐标由四角算，旋转也跟着节点：
//   nu = normalize(c1 - c0), nv = normalize(c3 - c0)
//   frag = (dot(px - c0, nu), dot(px - c0, nv))       // 设备像素，自节点左上角
//   scale = 1 / metrics.y                             // 每文档单位多少设备像素
// 之后所有「文档 px ↔ 设备 px」的换算与旧版逐行一致。
//
// 两种网格，对应 Figma 的两套东西：
//
//   ① mode 0 —— 像素网格（View → Pixel grid，≥ 约 500% 才出现）。1 设备像素的线，间隔 1 文档单位。
//   ② mode 1/2/3 —— 布局网格（frame 属性）：GRID 画 1 设备像素的方格线，STRIPES 按列/行画色带；
//      两者都裁在节点矩形内，线不随缩放变粗。
//
// 线宽：`u.line` 是文档 px，0 表示「1 设备像素发丝线」。
// 输出预乘 alpha（host 的 blend 是 `src + dst*(1-src.a)`）。

// @fx id grid
// @fx label Canvas Grid
// @fx param u.mode float 0 3 1 1 "Mode (0 pixel 1 grid 2 cols 3 rows)"
// @fx param u.cell float 1 2000 1 8 "Cell"
// @fx param u.gutter float 0 2000 1 0 "Gutter"
// @fx param u.offset float -2000 2000 1 0 "Offset"
// @fx param u.count float 0 200 1 12 "Count"
// @fx param u.align float 0 3 1 0 "Align (0 min 1 center 2 stretch 3 max)"
// @fx param u.line float 0 10 0.5 0 "Line Width (0 = hairline)"
// @fx param u.color_r float 0 1 0.01 0 "Color R"
// @fx param u.color_g float 0 1 0.01 0 "Color G"
// @fx param u.color_b float 0 1 0.01 0 "Color B"
// @fx param u.color_a float 0 1 0.01 0.1 "Color A"
// @fx param u.origin_x float -100000 100000 1 0 "Origin X"
// @fx param u.origin_y float -100000 100000 1 0 "Origin Y"

/// 到最近一条线的距离（设备像素），线在 `period` 的整数倍处。
fn line_coverage(pos_px : f32, period_px : f32, half_px : f32) -> f32 {
    let m = pos_px - floor(pos_px / period_px + 0.5) * period_px;
    return clamp(half_px + 0.5 - abs(m), 0.0, 1.0);
}

/// 色带：起点 start、宽 w、周期 pitch，取 [0,count) 段。
fn band_coverage(pos_px : f32, start_px : f32, w_px : f32, pitch_px : f32, count : f32) -> f32 {
    let k = floor((pos_px - start_px) / pitch_px);
    if (k < 0.0 || k >= count) { return 0.0; }
    let l = pos_px - start_px - k * pitch_px;
    return clamp(min(l, w_px - l) + 0.5, 0.0, 1.0);
}

/// 正数取模（WGSL 的 `%` 跟被除数同号，负坐标会算出负值）。
fn wrap(x : f32, p : f32) -> f32 {
    let m = x % p;
    return select(m, m + p, m < 0.0);
}

/// cell 局部坐标里到最近一条边（左/右）的距离；落进 cell 右边外的 gutter 就是超出量。
fn edge_dist(l : f32, w : f32) -> f32 {
    if (l <= w) {
        return min(l, w - l);
    }
    return l - w;
}

fn ctl_mode() -> f32 { return host.user0.x; }
fn ctl_cell() -> f32 { return host.user0.y; }
fn ctl_gutter() -> f32 { return host.user0.z; }
fn ctl_offset() -> f32 { return host.user0.w; }
fn ctl_count() -> f32 { return host.user1.x; }
fn ctl_align() -> f32 { return host.user1.y; }
fn ctl_line() -> f32 { return host.user1.z; }
fn ctl_ink() -> vec4<f32> { return vec4<f32>(host.user1.w, host.user2.x, host.user2.y, host.user2.z); }
fn ctl_origin() -> vec2<f32> { return vec2<f32>(host.user2.w, host.user3.x); }

@fragment
fn fs(@location(0) uv : vec2<f32>, @location(1) px : vec2<f32>) -> @location(0) vec4<f32> {
    let q = px - host.c0.xy;
    let nu = normalize(host.c1.xy - host.c0.xy);
    let nv = normalize(host.c3.xy - host.c0.xy);
    let frag = vec2<f32>(dot(q, nu), dot(q, nv));
    let size = max(host.params.xy, vec2<f32>(1.0, 1.0));
    let scale = max(1.0 / max(host.metrics.y, 1e-6), 1e-4);
    let ink = ctl_ink();

    let mode = i32(round(ctl_mode()));
    var cov = 0.0;

    if (mode == 0) {
        // 像素网格：每 1 文档单位一条，线宽 1 设备像素；两条轴上的线取并集。
        // 锚在节点左上角（`origin_*` 是相对它的余量）：网格属于这个节点，不跟视口漂。
        let d = frag + ctl_origin() * scale;
        let cx = line_coverage(d.x, scale, 0.5);
        let cy = line_coverage(d.y, scale, 0.5);
        cov = max(cx, cy);
    } else {
        // 栅格化的网格只画在节点矩形内。
        if (any(frag < vec2<f32>(0.0)) || any(frag > size)) { return vec4<f32>(0.0); }
        let half = max(ctl_line() * scale * 0.5, 0.5);
        if (mode == 1) {
            // GRID：每个 cell 是四边描线的方块，gutter 是空档（gutter=0 就退化成整片网格）。
            // 线在 cell 的两条边上，所以要在 cell 局部坐标里算「到最近的边」。
            let pitch = max((ctl_cell() + ctl_gutter()) * scale, 0.5);
            let cw = min(ctl_cell() * scale, pitch);
            let start = ctl_offset() * scale;
            let lx = wrap(frag.x - start, pitch);
            let ly = wrap(frag.y - start, pitch);
            let cx = clamp(half + 0.5 - edge_dist(lx, cw), 0.0, 1.0);
            let cy = clamp(half + 0.5 - edge_dist(ly, cw), 0.0, 1.0);
            let in_x = select(0.0, 1.0, lx <= cw);
            let in_y = select(0.0, 1.0, ly <= cw);
            // 竖边只画在 cell 高度内，横边只画在 cell 宽度内 → 拐角处不互相越界。
            cov = max(cx * in_y, cy * in_x);
        } else {
            // STRIPES：色带。
            let axis = select(frag.y, frag.x, mode == 2);
            let extent = select(size.y, size.x, mode == 2);
            let n = max(ctl_count(), 1.0);
            var w = ctl_cell() * scale;
            if (i32(round(ctl_align())) == 2) {
                w = max((extent - ctl_gutter() * scale * (n - 1.0)) / n, 0.0);
            }
            let total = n * w + ctl_gutter() * scale * (n - 1.0);
            var start = ctl_offset() * scale;
            let a = i32(round(ctl_align()));
            if (a == 1) {
                start = (extent - total) * 0.5 + ctl_offset() * scale;
            } else if (a == 3) {
                start = extent - total + ctl_offset() * scale;
            }
            let pitch = max(w + ctl_gutter() * scale, 0.5);
            cov = band_coverage(axis, start, w, pitch, n);
        }
    }

    let k = ink.a * clamp(cov, 0.0, 1.0);
    return vec4<f32>(ink.rgb * k, k);
}
