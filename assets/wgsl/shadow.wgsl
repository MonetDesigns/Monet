// FigCraft — 外阴影 / 投影（item 契约材质）。内阴影是另一份：`inner_shadow.wgsl`。
//
// 对照 Figma 画布引擎 126.12.8 `compiled_wasm.wasm` 里的三段 shader，逐函数搬：
//
//   ① ROUNDED_RECTANGLE_BLUR_FRAGMENT —— 圆角矩形的**解析**覆盖，不读纹理。
//      - `i(x)`：三角核的累积分布，-1..0 是 0.5(x+1)^2，0..1 是 0.5-0.5x(x-2)，外面 0/1；
//      - `l(v)`：(i(x0)-i(x1))*(i(y0)-i(y1))，两条边的 i 相减就是 1D 覆盖；
//      - `aa(v, half, corner)`：圆角沿主轴 4 采样，权重 k(t)=max(0,1-|t|)，每个采样点用
//        `n()` 做角部积分；采样区间被夹在 [-1,1]（核的支撑）里；
//      - 快速路径：点落在 `half - (corner + 1)` 以内直接返回 1，不跑积分。
//      坐标是**除以 blur 半径**的，所以 quad 要外扩 blur（Figma 在顶点阶段做，host 的
//      `expand` 做同一件事）。
//   ② MASK_KNOCKOUT_SHADOW_TILE —— `texture(shadow) * float(mask.a == 0.)`：挖空是**二值**。
//      宿主框的覆盖率这边解析算得出来，所以不需要 mask 纹理：`1 - step(0.5, caster)`。
//   ③ MASK_INNER_SHADOW_TILE —— `(1 - mask.a) * content.a * uColor`。
//   ④ 抖动 `e()`：±1/255 再 `min(abs(c), 1)`。大模糊靠这个压色带，投影也抖。
//
// 单位：`host.metrics.x` = 每个文档单位多少设备像素，`host.metrics.y` 是它的倒数，
// `host.metrics.z` = quad 外扩了多少文档 px（本地坐标减掉它才是节点左上角）。
// 控件走 `host.user0..user2`，按下面的声明顺序装。

// @fx id shadow
// @fx label Shadow
// @fx stage layer
// @fx expand u.blur u.spread u.dx u.dy
// NOTE: @fx param 的 token 之间只能有一个空格（parse_param 先 splitn 再过滤空串）。
// @fx param u.dx float -500 500 1 0 "Offset X"
// @fx param u.dy float -500 500 1 0 "Offset Y"
// @fx param u.blur float 0 200 1 8 "Blur"
// @fx param u.spread float -200 200 1 0 "Spread"
// 颜色四个通道共享 `color` 组：面板把这一组合成**一行**通用色块（点色块开取色器），
// 不再摊成四条滑杆。uniform 那边仍是连续的 4 个 float，即一个 vec4。
// @fx group u.color_r color
// @fx group u.color_g color
// @fx group u.color_b color
// @fx group u.color_a color
// @fx param u.color_r float 0 1 0.01 0 "Red"
// @fx param u.color_g float 0 1 0.01 0 "Green"
// @fx param u.color_b float 0 1 0.01 0 "Blue"
// @fx param u.color_a float 0 1 0.01 0.25 "Alpha"
// @fx param u.knockout float 0 1 1 1 "Knockout"

const SAMPLES: i32 = 4;
const DITHER: f32 = 0.003922; // 1/255

// 三角核的累积分布（Figma 的 `i`）。
fn cdf(x: f32) -> f32 {
    if (x < -1.0) {
        return 0.0;
    } else if (x < 0.0) {
        return 0.5 * (x + 1.0) * (x + 1.0);
    } else if (x < 1.0) {
        return 0.5 - 0.5 * x * (x - 2.0);
    }
    return 1.0;
}

// 采样权重（Figma 的 `k`）。
fn tent(t: f32) -> f32 {
    return max(0.0, 1.0 - abs(t));
}

// 角部沿一个轴的积分（Figma 的 `n`）：圆心在 `corner`，半宽 `half`，点距轴 `p`。
fn corner_integral(o: f32, p: f32, q: f32, half: f32, span: f32) -> f32 {
    let t = min(span - q - abs(p), 0.0);
    let u = half - q + sqrt(max(0.0, q * q - t * t));
    return cdf(o + u) - cdf(o - u);
}

// Figma 的 `z(j, x, q, y) = n(j, x, q, y.x, y.y)`。
fn corner_y(o: f32, p: f32, q: f32, h: vec2<f32>) -> f32 {
    return corner_integral(o, p, q, h.x, h.y);
}

// Figma 的 `w(j, x, q, y) = n(x, j, q, y.y, y.x)`。
fn corner_x(o: f32, p: f32, q: f32, h: vec2<f32>) -> f32 {
    return corner_integral(p, o, q, h.y, h.x);
}

// 圆角矩形的覆盖率（Figma 的 `aa`）：沿主轴取 4 个采样点，每个点做角部积分。
fn rounded_coverage(p: vec2<f32>, half: vec2<f32>, corner: f32) -> f32 {
    var sum = 0.0;
    var weight = 0.0;
    if (abs(p.x) > abs(p.y)) {
        // Figma：`clamp(-1, p.y-half.y, p.y+half.y)` —— 把积分的固定端点 -1/+1 夹进节点的
        // **整个 y 区间**（不是角部区间），得到这一段里真正落在核支撑内的那部分。
        let lo = clamp(-1.0, p.y - half.y, p.y + half.y);
        let hi = clamp(1.0, p.y - half.y, p.y + half.y);
        if (lo == hi) {
            return 0.0;
        }
        let step = (hi - lo) / f32(SAMPLES);
        var t = lo + step * 0.5;
        for (var i = 0; i < SAMPLES; i++) {
            let w = tent(t);
            sum += corner_y(p.x, p.y - t, corner, half) * w;
            weight += w;
            t += step;
        }
        return sum * ((cdf(hi) - cdf(lo)) / weight);
    }
    let lo = clamp(-1.0, p.x - half.x, p.x + half.x);
    let hi = clamp(1.0, p.x - half.x, p.x + half.x);
    if (lo == hi) {
        return 0.0;
    }
    let step = (hi - lo) / f32(SAMPLES);
    var t = lo + step * 0.5;
    for (var i = 0; i < SAMPLES; i++) {
        let w = tent(t);
        sum += corner_x(p.x - t, p.y, corner, half) * w;
        weight += w;
        t += step;
    }
    return sum * ((cdf(hi) - cdf(lo)) / weight);
}

// 圆角矩形（已含 spread）在文档 px 下的覆盖率；`blur` 是核半宽，也是坐标单位。
fn coverage(p: vec2<f32>, half: vec2<f32>, corner: f32, blur: f32) -> f32 {
    if (blur < 0.5) {
        // 没有模糊：二值矩形，圆角用距离场判，避免大圆角时方角外溢。
        let q = abs(p) - half + vec2(corner);
        // 圆角矩形的有符号距离：内部要得到**负值**。只写 `length(max(q,0)) - corner` 在
        // corner == 0 时内部恒等于 0，`step` 会把整块内部判成外部（这就是之前“整块不画”的原因）。
        let d = length(max(q, vec2(0.0))) + min(max(q.x, q.y), 0.0) - corner;
        return select(0.0, 1.0, d < 0.0);
    }
    let v = p / blur;
    let h = half / blur;
    let c = corner / blur;
    if (all(abs(v) < h - vec2(c + 1.0))) {
        return 1.0;
    }
    // Figma 的 `l()`：直接乘两条边的累积分布。
    if (corner < 0.5) {
        // `aa()` 不能用于 corner == 0 —— 它的采样区间是 `[p.y-corner, p.y+corner]`，corner 为 0
        // 时宽度为 0，整条覆盖塌成 0。
        return (cdf(v.x + h.x) - cdf(v.x - h.x)) * (cdf(v.y + h.y) - cdf(v.y - h.y));
    }
    return rounded_coverage(v, h, c);
}

// Figma 的 `e`：±1/255 抖动后夹回 [0,1]。
fn dithered(c: vec3<f32>, px: vec2<f32>) -> vec3<f32> {
    let k = px - floor(px / 64.0) * 64.0; // 先把坐标卷回 0..64，避免 sin 在大参数上掉精度
    let n = fract(sin(dot(vec2(12.9898, 78.233), k)) * 43758.5453);
    let g = (n - 0.5) * (2.0 * DITHER);
    return min(abs(c + vec3(g)), vec3(1.0));
}

// 宿主自己的圆角（`host.corners` = [tl, tr, br, bl]，文档 px），按片元所在的象限取一个。
// 影子不再有自己的半径控件：Figma 的 `ROUNDED_RECTANGLE_BLUR` 画的就是宿主形状，半径跟形状走，
// `spread` 才是在它之上的增减。
fn corner_at(q: vec2<f32>) -> f32 {
    let r = host.corners;
    let right = q.x > 0.0;
    let bottom = q.y > 0.0;
    let top = select(r.x, r.y, right);
    let down = select(r.w, r.z, right);
    return select(top, down, bottom);
}

@fragment
fn fs(@location(0) uv : vec2<f32>, @location(1) px : vec2<f32>) -> @location(0) vec4<f32> {
    let nu = normalize(host.c1.xy - host.c0.xy);
    let nv = normalize(host.c3.xy - host.c0.xy);
    let d = px - host.c0.xy;
    // 本地坐标（设备 px，自**节点**左上角）：quad 比节点大 `expand`，先减掉。
    let local = vec2(dot(d, nu), dot(d, nv)) - vec2(host.metrics.z * host.metrics.x);
    let p = local * host.metrics.y; // 文档 px，自节点左上角

    let half = 0.5 * host.params.xy * host.metrics.y; // 节点半尺寸（文档 px）
    // 控件槽位（删掉 u.kind 后整体前移一位）：user0 = dx, dy, blur, spread；
    // user1 = r, g, b, a；user2 = knockout。
    let kind = 0.0; // 这一份只做外阴影，内阴影是 inner_shadow.wgsl
    let offset = vec2(host.user0.x, host.user0.y);
    let blur = max(host.user0.z, 0.0);
    let spread = host.user0.w;
    let rgb = vec3(host.user1.x, host.user1.y, host.user1.z);
    let alpha = host.user1.w;
    let knockout = clamp(host.user2.x, 0.0, 1.0);
    // q：0 = 节点中心。
    let q = p - half;
    let radius = max(corner_at(q), 0.0);
    let corner = min(radius, min(half.x, half.y));
    // 宿主框的覆盖率（不含 offset/spread）：解析算得出来，所以挖空不用 mask 纹理。
    // `inside` = 这个片元在本节点自己的形状里（`mask.a == 1`），挖空就挖这一块。
    // 宿主框是**硬边**：Figma 的 mask 是渲染出来的 alpha（约 1 px 抗锯齿），不是拿影子的 blur 去糊。
    // 用 `blur` 算这条覆盖率会把节点边缘吃出一个 `blur` 宽的缺口（角上是一块四分之一圆的暗斑）。
    let inside = step(0.5, coverage(q, half, corner, 0.0));

    var a = 0.0;
    if (kind < 0.5) {
        // 投影：影子框 = 节点外扩 spread，然后整体平移 offset。
        let shadow_half = max(half + vec2(spread), vec2(0.0));
        let shadow_corner = min(max(radius + spread, 0.0), min(shadow_half.x, shadow_half.y));
        let shadow = coverage(q - offset, shadow_half, shadow_corner, blur);
        a = shadow * mix(1.0, 1.0 - inside, knockout);
    } else {
        // 内阴影：只在节点内部、离边缘 blur 的地方亮起来（Figma 的 (1-mask)*content）。
        let shadow_half = max(half - vec2(spread), vec2(0.0));
        let shadow_corner = min(max(radius - spread, 0.0), min(shadow_half.x, shadow_half.y));
        let shadow = 1.0 - coverage(q - offset, shadow_half, shadow_corner, blur);
        a = shadow * inside;
    }

    // 抖动要加在**预乘之后**：加在直通色上，透明处会留下 1/255 的彩点。
    let a_out = alpha * a;
    return vec4(dithered(rgb, px) * a_out, a_out);
}
