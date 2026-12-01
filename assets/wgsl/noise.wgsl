// FigCraft — 噪点/纹理（外置 WGSL，**item 契约**）。
//
// 这是 Figma `SHADER_SOURCE_NOISE_EFFECT_FRAGMENT` 的逐函数移植（GLSL → WGSL），从旧的整页
// overlay 通道迁到 item 契约：host 给四边形、`uv`、`px` 和节点下面那一帧（`sceneTex`），
// 材质只写片元。控件值走 `host.user0..user2`，按下面 `@fx param` 的**声明顺序**装、装原始界面值。
//
// Figma 的做法（wasm 里的 uniform 名就是证据）：
//   · 坐标 = tileToNodeSpace(uv) - nodeSpaceCenterPoint，再 × noiseSize（每轴频率）
//     —— 噪点锚在节点中心；
//   · 值 = 3 层梯度噪声（改进 Perlin，双线性 + smoothstep 权重），每层 seed 由
//     fract(sin(seed*91.3458 + octave*57.123 + 12.345)*43758.5453) 给出；
//   · density 是一个**窗口**而不是阈值：
//       lo = 10*(0.25 - d/4)（duo 的第二色用 0.75），hi = lo + 10*d（duo 用 5），b = v*10
//       keep = step(lo,b) * (1 - step(hi,b))
//     d=0 只留最亮的峰，d=100 全留 —— density 的量程是 0..100，不是 0..1；
//   · type 0 = multi（RGB 三通道各自一份噪声，第四份做 alpha），
//     type 1 = mono（0.213/0.715/0.072 亮度），type 2 = duo（两个互补窗口，两个颜色）。
//
// item 契约下的坐标：host 给 `px`（设备像素）、`params.xy`（节点屏幕尺寸）和
// `metrics.x`（每文档单位多少设备像素 = 缩放 × dpr）。于是
//   p = (px - 节点中心设备像素) * metrics.y      // 文档单位，相对节点中心
//   q = p / size
// ——就是 Figma 的 `tileToNodeSpace(uv) - nodeSpaceCenterPoint`，只不过中心点由 host
// 直接给。噪声因此锚在**文档坐标**上：缩放只改采样密度，图案不动、不重掷。

// @fx id noise
// @fx label Noise
// @fx param u.kind float 0 2 1 1 "Type (0 multi 1 mono 2 duo)"
// @fx param u.size float 1 400 1 40 "Size"
// @fx param u.density float 0 100 1 50 "Density"
// @fx param u.seed float 0 100 1 0 "Seed"
// @fx param u.color_r float 0 1 0.01 0 "Color R"
// @fx param u.color_g float 0 1 0.01 0 "Color G"
// @fx param u.color_b float 0 1 0.01 0 "Color B"
// @fx param u.color_a float 0 1 0.01 1 "Color A"
// @fx param u.sec_r float 0 1 0.01 1 "Second R"
// @fx param u.sec_g float 0 1 0.01 1 "Second G"
// @fx param u.sec_b float 0 1 0.01 1 "Second B"
// @fx param u.sec_a float 0 1 0.01 1 "Second A"

/// 控件：user0 = (kind, size, density, seed)，user1 = 主色 rgba，user2 = 第二色 rgba。
fn ctl_kind() -> f32 { return host.user0.x; }
fn ctl_size() -> f32 { return max(host.user0.y, 0.5); }
fn ctl_density() -> f32 { return host.user0.z; }
fn ctl_seed() -> f32 { return host.user0.w; }

/// Figma 的 `i()`：格点哈希。
fn hash21(p : vec2<f32>) -> f32 {
    let n = dot(p, vec2<f32>(12.9898, 78.233));
    let m = n - 3.14159 * floor(n / 3.14159);
    return fract(sin(m * 2.71828) * 438.5453 + 1.73205);
}

/// Figma 的 `p()`：一个方向上的梯度分量。
fn grad1(q : vec2<f32>, dir : vec2<f32>, s : f32) -> f32 {
    var t = dot(dir, q) * 0.25;
    t = sin(t * 0.25) * (s + 312.0);
    return 2.0 * (fract(t) - 0.5);
}

fn rnd1(x : f32) -> f32 {
    return fract(sin(x * 91.3458 + 12.345) * 43758.5453);
}

/// Figma 的 `x()`：格点上的单位梯度。
fn gradient_at(p : vec2<f32>, z : f32) -> vec2<f32> {
    let r = hash21(p);
    let s1 = z * r * 1.61803 + 18.345;
    let s2 = z * r * 0.61803 + 21.543;
    let gx = grad1(p, vec2<f32>(12.42, 78.23) * rnd1(z + 2.6457), s1);
    let gy = grad1(p, vec2<f32>(-19.98, 31.21) * rnd1(z + 3.6055), s2);
    let l = max(length(vec2<f32>(gx, gy)), 1e-6);
    return vec2<f32>(gx / l, gy / l);
}

fn smooth01(t : f32) -> f32 { return t * t * (3.0 - 2.0 * t); }
fn lerp2(a : f32, b : f32, t : f32) -> f32 { return a + t * (b - a); }

/// Figma 的 `aj()`：双线性 + smoothstep 的梯度噪声。
fn value_noise(z : f32, q : vec2<f32>) -> f32 {
    let i0 = floor(q);
    let f = q - i0;
    let s = vec2<f32>(smooth01(f.x), smooth01(f.y));
    let n00 = dot(f, gradient_at(i0, z));
    let n10 = dot(f - vec2<f32>(1.0, 0.0), gradient_at(i0 + vec2<f32>(1.0, 0.0), z));
    let n01 = dot(f - vec2<f32>(0.0, 1.0), gradient_at(i0 + vec2<f32>(0.0, 1.0), z));
    let n11 = dot(f - vec2<f32>(1.0, 1.0), gradient_at(i0 + vec2<f32>(1.0, 1.0), z));
    return lerp2(lerp2(n00, n10, s.x), lerp2(n01, n11, s.x), s.y);
}

/// Figma 的 `ay()`：每层的 seed。
fn octave_seed(s : i32, o : i32) -> f32 {
    return fract(sin(f32(s) * 91.3458 + f32(o) * 57.123 + 12.345) * 43758.5453);
}

/// Figma 的 `bb()`：3 层 fbm，权重 1, 1/2, 1/4。
fn fbm(s : i32, q : vec2<f32>) -> f32 {
    var acc = 0.0;
    var p = q;
    var amp = 1.0;
    for (var i = 0; i < 3; i = i + 1) {
        acc = acc + value_noise(octave_seed(s, i), p) / amp;
        p = p * 2.0;
        amp = amp * 2.0;
    }
    return acc;
}

/// Figma 的 `d()`：density 窗口。
fn density_window(v : f32, density : f32, inverted : bool, duo : bool) -> f32 {
    let d = clamp(density, 0.0, 100.0) / 100.0;
    var lo : f32;
    if (inverted) {
        lo = 10.0 * (0.75 - d / 4.0);
    } else {
        lo = 10.0 * (0.25 - d / 4.0);
    }
    // multi / mono 满密度时覆盖整个 0..1；duo 是两个互补的半窗，各宽 5。
    let hi = lo + 10.0 * select(d, d / 2.0, duo);
    let b = v * 10.0;
    return step(lo, b) * (1.0 - step(hi, b));
}

@fragment
fn fs(@location(0) uv : vec2<f32>, @location(1) px : vec2<f32>) -> @location(0) vec4<f32> {
    // 节点自己已经画进这一帧（材质排在填充之后），所以 `back` 就是本层的像素。
    let back = textureSample(sceneTex, sceneSamp, px * host.params.zw);

    // 节点中心为原点、文档单位；Figma 的 noiseSize 是「每文档单位的频率」。
    // 中心必须从四角取（`c0`/`c2` 是对角）：`params.xy` 只是尺寸，`px - 半尺寸` 得到的是
    // 「帧左上角 + 半尺寸」，图案相位会跟着节点在画面里的位置走——拖动时游、缩放时变形。
    let center = 0.5 * (host.c0.xy + host.c2.xy);
    let p = (px - center) * host.metrics.y;
    let q = p / ctl_size();

    let s = i32(round(ctl_seed()));
    let n0 = (fbm(s + 0, q) + 1.0) * 0.5;
    let n1 = (fbm(s + 1, q) + 1.0) * 0.5;
    let n2 = (fbm(s + 2, q) + 1.0) * 0.5;
    let n3 = (fbm(s + 3, q) + 1.0) * 0.5;

    let col = host.user1.rgb;
    let col_a = host.user1.a;
    let sec = host.user2.rgb;
    let sec_a = host.user2.a;

    var noise_rgb = col;
    var amount = 0.0;   // 0..1，噪点在本层上的占比

    let kind = i32(round(ctl_kind()));
    let density = ctl_density();
    if (kind == 0) {
        // multi：三个通道各自的噪声（2t-0.5，和图里一样，负值最终会被目标格式裁掉）。
        noise_rgb = clamp(vec3<f32>(2.0 * n0 - 0.5, 2.0 * n1 - 0.5, 2.0 * n2 - 0.5), vec3<f32>(0.0), vec3<f32>(1.0));
        amount = density_window(n3, density, false, false) * col_a;
    } else if (kind == 1) {
        // mono：亮度。
        let l = 0.213 * n0 + 0.715 * n1 + 0.072 * n2;
        noise_rgb = col;
        amount = density_window(l, density, false, false) * col_a;
    } else {
        // duo：互补的两个窗口，第二色优先。
        let l = 0.213 * n0 + 0.715 * n1 + 0.072 * n2;
        let a1 = density_window(l, density, false, true);
        if (a1 >= 1.0) {
            noise_rgb = sec;
            amount = sec_a;
        } else {
            noise_rgb = col;
            amount = density_window(l, density, true, true) * col_a;
        }
    }

    // 噪点是层内的一道 paint：颜色按占比推上去，覆盖不变。乘 `back.a` 让圆角外的空处
    // （节点自己那层是透明的）不长噪点——item 的四边形是节点的框，不是节点的形状。
    let k = clamp(amount, 0.0, 1.0) * back.a;
    let rgb = mix(back.rgb, noise_rgb * back.a + back.rgb * (1.0 - back.a), k);
    return vec4<f32>(rgb, back.a);
}
