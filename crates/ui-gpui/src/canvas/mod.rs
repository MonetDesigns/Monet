//! 画布：渲染好的整页图像 + 选中/悬停/参考线/标签等叠加层。
//!
//! 结构与 `ui-egui/src/canvas.rs` 一一对应：
//! `show()` 负责「同步视口尺寸 → 请求/轮询渲染 → 画页面底色与贴图 → 画叠加层」，
//! 叠加层各自在子模块里（标尺、手柄、overlays…），全部沿用原实现的画法。

/// A27：画板自动连线（照 `ui-egui/src/canvas/board_connect.rs`）。
pub mod board_connect;
pub mod builder;
pub mod cursors;
/// Dev Mode 画布层（注解气泡 + 已存测量线，egui `dev_mode::draw` / `saved_lines`）。
pub mod dev;
pub mod frame_labels;
pub mod frame_stats;
pub mod geom;
pub mod guides;
pub mod handles;
/// 其他人的文字光标与选区（共享文档，egui `canvas/live_text.rs`）。
pub mod live_text;
pub mod measure_overlay;
/// Motion 模式的画布叠加层（运动路径 + 变换手柄，参考实现 `motion/inspector/overlay.rs`）。
pub mod motion_overlay;
pub mod outline;
pub mod overlays;
pub mod painter;
/// Prototype 连线叠加层（原型连线 / 「+」手柄 / Manual overlay ghost）。
pub mod proto_canvas;
pub mod render;
pub mod render_worker;
pub mod rulers;
pub mod selection_spacing;
/// 动态内联 SVG：GPUI 0.2.2 里唯一能旋转的文字（标尺左侧数字）。
pub mod svg_text;
pub mod tiles;

pub use geom::*;
pub use painter::Painter;

use figcraft_i18n::tr;
use std::sync::Arc;

use figcraft_doc::{Document, NodeId, NodeKind};
use figcraft_render::{View, Work};
use gpui::RenderImage;

use crate::app::CanvasApp;
use crate::theme::{Tokens, doc_c32};
use render::JobKey;
use render_worker::{Grab, GrabAsk, Renders, Worker};

/// 拖动中屏幕上那张图：**当帧同步渲染的整个视口**，盖在冻结的整页贴图之上。
///
/// 早先是「冻结底图 + 一块矩形补丁」。补丁要盖住「旧位置 ∪ 新位置」，可屏幕是被补丁和底图
/// 两张图拼出来的，只要范围、贴图位置、小数缩放三者差一点，接缝上就留一块错位的像素——
/// 容器重排、hug 变宽又缩回、兄弟换位，每次都换一种形式冒出来。现在整帧一张图：
/// 没有拼接就没有接缝。图按当前文档画，内置阴影/模糊、外置 WGSL 材质、容器裁剪都在。
pub struct Live {
    pub image: Arc<RenderImage>,
    /// 这张图覆盖的页面矩形（`x0 y0 x1 y1`），拖动期间就是整个视口。
    pub page: [f64; 4],
    /// 这次拖动抓的是哪几层：中途换了选中就作废重来，别把两组图层的旧位置糊在一起。
    pub ids: Vec<NodeId>,
    /// 松手时提交的那张整页渲染序号：它上台之前这张图要一直留着，否则图层会闪没。
    pub release_seq: Option<u64>,
}

/// 画布状态（对应原文的 `CanvasState`）。
pub struct CanvasState {
    /// 画布在窗口中的矩形（逻辑像素）。
    pub rect: Rect,
    pub texture: Option<Arc<RenderImage>>,
    pub tex_view: Option<View>,
    /// 贴图显示的文件与页面：只在它们上绘制。
    pub tex_of: Option<(u64, NodeId)>,
    /// 贴图是粗预览。
    pub tex_coarse: bool,
    /// 贴图回答的请求序号。
    pub tex_seq: u64,
    /// 台上这张贴图对应的文档：叠加层用它，选框才与画面同帧。
    pub tex_doc: Option<Arc<Document>>,
    /// 本帧视口对应的渲染单元清单（接口层接线，暂不驱动渲染）。
    pub units: Vec<tiles::UnitKey>,
    /// 覆盖整页的低分辨率兜底图（见 [`render_worker::Overview`]），铺在清晰贴图**下面**。
    /// 平移露出新区域时，清晰贴图还没到的那一条立刻有内容，看不见"正在加载"。
    pub overview: Option<(Arc<RenderImage>, View)>,
    /// 兜底图描述的是哪一版内容（`doc 指针 / 页面 / 字体代次`）。
    pub overview_of: Option<(usize, NodeId, u64)>,
    pub(crate) submitted: Option<JobKey>,
    /// 上一帧是否在拖动：松手那一帧用它作废渲染指纹，保证最终态一定提交。
    pub(crate) dragging: bool,
    /// 拖动中被拖层的透明底替身：底图跳过这些层，它按当前位置的偏移贴上去。
    pub(crate) drag_grab: Option<Grab>,
    /// 拖动中盖在整页贴图之上的整视口当帧图（见 [`Live`]）。
    pub live: Option<Live>,
    /// UI 线程自己的材质合成器，供当帧同步的局部渲染用（不与渲染线程抢设备）。
    /// 生产拖动走 worker 的 `GrabAsk` 替身，不占用它；只有文档里真的绑了外置材质
    /// 才会惰性创建 wgpu 设备。
    pub patch_renders: Option<Renders>,
    /// 最后一次请求渲染的视图。
    pub(crate) want_view: Option<View>,
    /// 上一次画布渲染做了什么。
    pub render_work: Option<Work>,
    pub preview_latency_ms: Option<f64>,
    pub refine_latency_ms: Option<f64>,
    /// 本帧的页面底色（用于决定叠加层用亮绿还是暗绿）。
    pub page: Color32,
    /// 这一帧被替换下来的图：视图层负责 `cx.drop_image`。
    ///
    /// GPUI 把每张 `RenderImage` 放进 sprite atlas，**只有显式 drop 才移除**；不 drop 的话
    /// 每次渲染/每帧替身都永久占着 GPU 与 CPU 的一份（整页图 17.6MB、替身按面积）。
    /// 缩放、拖动、旋转会持续产图——这就是「图片没被释放」的那条泄漏。
    pub retired: Vec<Arc<RenderImage>>,
}

impl Default for CanvasState {
    fn default() -> Self {
        Self {
            rect: Rect::NOTHING,
            texture: None,
            tex_view: None,
            tex_of: None,
            tex_coarse: false,
            tex_seq: 0,
            tex_doc: None,
            units: Vec::new(),
            overview: None,
            overview_of: None,
            submitted: None,
            dragging: false,
            drag_grab: None,
            live: None,
            patch_renders: None,
            want_view: None,
            render_work: None,
            preview_latency_ms: None,
            refine_latency_ms: None,
            page: Color32::from_rgb(0x1E, 0x1E, 0x1E),
            retired: Vec::new(),
        }
    }
}

/// 画布背景层的棋盘格材质。
///
/// 只描述「页面坐标怎么映射到画布」；真正的格子是视图层在**最底下**按页面坐标画的，
/// 不经过渲染器，也不进整页贴图。这样内容管线完全不用知道棋盘格的存在。
#[derive(Clone, Copy)]
pub struct Checker {
    /// 页面原点 (0,0) 在画布局部坐标里的位置（已按设备像素对齐）。
    pub origin: Pos2,
    /// 当前缩放：一个页面单位对应多少逻辑像素。
    pub zoom: f64,
    pub ppp: f32,
    /// 画不画棋盘格。页面底色半透明/关闭时为真；不透明页面只画页面色覆盖。
    pub grid: bool,
    /// 页面颜色覆盖：整块画布（页面背景是无限的，不是页面节点的矩形）。
    pub page: Option<Color32>,
    /// 页面之外的画布底色。
    pub backdrop: Color32,
}

/// 在画布背景层画棋盘格：10 个页面单位一格，格子边界按设备像素对齐。
///
/// 这是视图层唯一画棋盘格的地方。格子跟文档一起缩放，缩放/平移时锚在页面原点上，
/// 不会像屏幕空间纹理那样和像素网格脱开。
pub fn paint_checker(window: &mut gpui::Window, bounds: gpui::Bounds<gpui::Pixels>, checker: &Checker) {
    const CELL_PAGE: f64 = 10.0;
    const LIGHT: u32 = 0xFFFF_FFFF;
    const DARK: u32 = 0xF2F2_F2FF;
    const LOD: u32 = 0xF7F7_F7FF;
    const MAX_CELLS: f64 = 40_000.0;

    let x0 = f32::from(bounds.origin.x);
    let y0 = f32::from(bounds.origin.y);
    let w = f32::from(bounds.size.width).max(1.0);
    let h = f32::from(bounds.size.height).max(1.0);
    let backdrop = if checker.grid { gpui::rgba(LIGHT) } else { painter::to_rgba(checker.backdrop) };
    window.paint_quad(gpui::fill(bounds, backdrop));

    let zoom = checker.zoom.max(1e-9);
    let cell = CELL_PAGE * zoom;
    if checker.grid && cell.is_finite() && cell > 0.0 {
        // 格子小于 2 逻辑像素时已经看不出棋盘：铺一层平均色，既保留「这里是透明」的提示，
        // 又不用为了几万个亚像素格子往场景里塞 quad。
        let cols = (f64::from(w) / cell).ceil().max(0.0);
        let rows = (f64::from(h) / cell).ceil().max(0.0);
        if cell < 2.0 || cols * rows > MAX_CELLS {
            window.paint_quad(gpui::fill(bounds, gpui::rgba(LOD)));
        } else {
            let ppp = checker.ppp.max(1e-6);
            let snap = |v: f32| (v * ppp).round() / ppp;
            let origin_x = f32::from(checker.origin.x);
            let origin_y = f32::from(checker.origin.y);
            let kx0 = ((0.0 - origin_x) / cell as f32).floor() as i64;
            let ky0 = ((0.0 - origin_y) / cell as f32).floor() as i64;
            let kx1 = ((w - origin_x) / cell as f32).ceil() as i64;
            let ky1 = ((h - origin_y) / cell as f32).ceil() as i64;

            for ky in ky0..=ky1 {
                let sy0 = snap(origin_y + ky as f32 * cell as f32).clamp(0.0, h);
                let sy1 = snap(origin_y + (ky + 1) as f32 * cell as f32).clamp(0.0, h);
                if sy1 <= sy0 {
                    continue;
                }
                for kx in kx0..=kx1 {
                    if (kx + ky) & 1 == 0 {
                        continue;
                    }
                    let sx0 = snap(origin_x + kx as f32 * cell as f32).clamp(0.0, w);
                    let sx1 = snap(origin_x + (kx + 1) as f32 * cell as f32).clamp(0.0, w);
                    if sx1 <= sx0 {
                        continue;
                    }
                    let quad = gpui::Bounds {
                        origin: gpui::point(gpui::px(x0 + sx0), gpui::px(y0 + sy0)),
                        size: gpui::size(gpui::px(sx1 - sx0), gpui::px(sy1 - sy0)),
                    };
                    window.paint_quad(gpui::fill(quad, gpui::rgba(DARK)));
                }
            }
        }
    }

    // 页面颜色覆盖在棋盘格之上；页面背景是整块画布，不是页面节点的矩形。
    if let Some(color) = checker.page {
        window.paint_quad(gpui::fill(bounds, painter::to_rgba(color)));
    }
}

/// 一次画布渲染的产物：贴图（图像 + 屏幕矩形，画布局部坐标）+ 记录下来的绘制指令。
pub struct CanvasOutput {
    pub image: Option<(Arc<RenderImage>, Rect)>,
    /// 整页兜底图（低分辨率）：铺在 `image` **下面**，只在 `image` 没盖住的地方露出来。
    pub overview: Option<(Arc<RenderImage>, Rect)>,
    /// 拖动中被拖层的透明底替身（见 `CanvasState.drag_grab`）：贴在整页贴图**之上**、
    /// 叠加层**之下**，底图已跳过这些层。第三项是可选裁剪矩形，恒为 `None` —— 容器裁剪
    /// 由渲染器抓替身时按当前文档现算，画布不再手工套裁剪框。
    pub live: Option<(Arc<RenderImage>, Rect, Option<Rect>)>,
    pub painter: Painter,
    /// 画布兜底色（页面之外）：铺在棋盘格之下。
    pub bg: Color32,
    /// 最底层背景材质：透明页画棋盘格 + 页面色，不透明页只画页面色。
    pub checker: Option<Checker>,
    /// 还有渲染没上台：视图层据此续帧，直到一切都画出来。
    pub in_flight: bool,
    /// 本帧换下来的图（替身、整页贴图）：视图层逐个 `cx.drop_image`，否则永远留在 atlas 里。
    pub retired: Vec<Arc<RenderImage>>,
}

/// 跑一遍画布（对应原文 `canvas::show`）。
pub fn show(app: &mut CanvasApp, worker: &mut Worker, ppp: f32, t: &Tokens, renaming: Option<NodeId>) -> CanvasOutput {
    let rect = app.canvas.rect;

    // 视口尺寸同步：首次定尺寸时缩放到合适大小；之后**锚定左上角**。
    //
    // `origin()` 是 `cx - vw/2/z`，所以只改 `vw/vh` 会让整幅画随视口宽度平移——拖右栏时
    // 内容被"挤着跑"就是这么来的。改尺寸时把 `cx/cy` 反算回去，保持左上角的世界坐标不变，
    // 画面就钉在原地（右栏变宽只是少看见右边一截，内容不动）。
    if let Ok(ds) = app.session.ds_mut()
        && ((ds.view.vw - f64::from(rect.width())).abs() > 0.5 || (ds.view.vh - f64::from(rect.height())).abs() > 0.5)
    {
        let first = ds.view.vw == 1200.0 && ds.view.vh == 800.0;
        let (ox, oy) = ds.view.origin();
        let z = ds.view.zoom.max(1e-9);
        ds.view.vw = f64::from(rect.width());
        ds.view.vh = f64::from(rect.height());
        // 底部浮动工具栏盖住的那一条：zoom-to-selection 要避开它。这个值以前只有 eGUI 在设
        // （app.rs），GPUI 一直留 0，fit_selection 的留白等于没有（CodeRabbit PR#34）。
        ds.view.bottom_inset = f64::from(crate::toolbar::PILL_H) + 12.0;
        if first {
            ds.zoom_to_fit();
        } else {
            ds.view.cx = ox + ds.view.vw / 2.0 / z;
            ds.view.cy = oy + ds.view.vh / 2.0 / z;
        }
    }

    // 本帧渲染单元清单（接口层接线）：按页面坐标的稳定网格 + 缩放档位生成，
    // 让「哪些单元需要重跑」在画布状态里可见；渲染路径暂不消费它。
    // 复用 CanvasState.units 的 Vec：每帧 clear + extend，不再整表重新分配。
    // 身份里带当前页面，同一文档不同页的相同视口不会共用单元。
    let units_input = app.session.ds().ok().map(|ds| {
        let (ox, oy) = ds.view.origin();
        let z = ds.view.zoom.max(1e-9);
        let w = f64::from(rect.width()) / z;
        let h = f64::from(rect.height()) / z;
        let scale = z * f64::from(ppp);
        // 这里传的是 Arc 身份，不是内容版本：doc_mut 在同一个手势里原地改文档时指针不变。
        // 当前渲染路径不消费 units，所以不会漏刷新；接线前必须换成 Document 暴露的
        // 内容 revision（见 docs/canvas-pipeline-plan.md §7.2）。
        let input = tiles::view_units::ViewInput {
            doc_identity: std::sync::Arc::as_ptr(&ds.doc) as u64,
            page: ds.page.0,
            params: 0,
            size: (rect.width() as u32, rect.height() as u32),
            fonts: 0,
            side: tiles::TILE_SIDE,
        };
        ([ox, oy, ox + w, oy + h], scale, input)
    });
    if let Some((view, scale, input)) = units_input {
        tiles::view_units::for_view_into(view, scale, input, &mut app.canvas.units);
    }

    // 页面底色：下面是棋盘格材质，上面覆盖页面颜色，内容贴图只负责对象本身（透明底）。
    // 三层都在视图层按页面坐标合成，内容管线不再把页面色烘进贴图。
    let page_info = app.session.ds().ok().and_then(|ds| {
        let n = ds.doc.node(ds.page)?;
        match &n.kind {
            NodeKind::Page { background, background_visible, .. } => {
                let bg = doc_c32(*background);
                Some((bg, *background_visible))
            }
            _ => None,
        }
    });
    let (bg, needs_checker, page_bg) = match page_info {
        Some((bg, true)) if bg.a() == 255 => (t.canvas, false, Some(bg)),
        Some((bg, true)) => (t.canvas, true, (bg.a() > 0).then_some(bg)),
        Some((_, false)) => (t.canvas, true, None),
        None => (t.canvas, false, None),
    };
    app.canvas.page = page_bg.unwrap_or(t.canvas);
    let checker: Option<Checker> = None;

    // 拖动中的图层：整页贴图冻住不动，画布当帧自己把整个视口重画一遍（见 `drag_frame`）。
    // 平移、拉伸、旋转一律每帧重算 —— 图层像素本来就在变，位图平移那套会跟效果脱节。
    let (mut moving, mut redraw) =
        app.session.tool.live_layers().map(|(ids, draw)| (ids, draw == figcraft_engine::LiveDraw::Reshape)).unwrap_or_default();
    // 复用 resize 的 live-layer reshape 路径：拖间距/边距手柄时，把受影响的图层也并进 `moving`
    // 并置 `redraw`（间距手柄本就是 `arrange.spacing` 指令下放改文档）。这样画布走和 resize 完全
    // 一致的「整页让位 + 当帧重抓替身」，内容贴着框走——否则整页只能异步重渲，背景跟不上框（果冻）。
    if let Some((ids, r)) = app.selection_spacing.live_layers() {
        for id in ids {
            if !moving.contains(&id) {
                moving.push(id);
            }
        }
        redraw |= r;
    }
    // 拖自动布局的 padding / gap 手柄：和 resize 走同一条 live 路径（当帧重抓替身）。
    // 不进 live 的话每个指针事件只能等一次整页异步渲染——带子动了、内容和背景还没跟上。
    if let Some((ids, r)) = app.handles.live_layers() {
        for id in ids {
            if !moving.contains(&id) {
                moving.push(id);
            }
        }
        redraw |= r;
    }
    // 拉伸会重排父级与兄弟：把被拉的那一层所在的、会随它变化的框（自动布局父级、跟随子级的组）
    // 并进 `moving`（整帧画时它们本来就在同一张图里，这里只是让「拖动中」这个状态认得它们）。
    // 旋转不重排（引擎 `live_reflows()` 只对 Resize 为真），`moving` 只含被转的几层。
    //
    // 拖入/重排自动布局（Move）同样每帧 reflow 兄弟：引擎 `drag.rs` 在 live 阶段就 `reparent` 并把
    // 被拖层插入目标容器的 `children`，auto layout 随即把兄弟推到新位置。引擎每帧把插入指示线写进
    // `overlay.insert_line`，它是「正处于 auto-layout flow」的可靠信号（同容器内重排时
    // `drop_target` 为 None 但 insert_line 仍为 Some，所以必须用它、不能用 drop_target）。
    let dragging_into_flow = !redraw && app.session.tool.overlay.insert_line.is_some();
    if (redraw && app.session.tool.live_reflows() || dragging_into_flow)
        && let Ok(ds) = app.session.ds()
    {
        let mut roots: Vec<NodeId> = Vec::new();
        for id in &moving {
            let r = affected_root(&ds.doc, *id);
            if !roots.contains(&r) {
                roots.push(r);
            }
        }
        moving = roots;
    }
    let moving_bounds = if moving.is_empty() { None } else { app.session.ds().ok().and_then(|ds| ds.doc.bounds_of(&moving)) };
    let was_dragging = app.canvas.dragging;
    let released = was_dragging && moving.is_empty();
    if !moving.is_empty() {
        let changed = app.canvas.live.as_ref().is_some_and(|l| l.ids != moving);
        if !was_dragging || changed {
            // 换下来的图要显式进 retired，否则一直占着 GPUI 的 sprite atlas。
            if let Some(old) = app.canvas.live.take() {
                app.canvas.retired.push(old.image);
            }
        }
        app.canvas.dragging = true;
    } else if released {
        app.canvas.dragging = false;
        // 拖动期间 `request_render` 一次都没提交过；作废指纹，强制提交一张含最终位置的整页图。
        app.canvas.submitted = None;
    }

    // 自动布局的 padding / spacing 提示带：交给渲染铺（在子层之前）。悬停到哪条就只给哪条。
    // 先刷新粘性悬停（指针还在上一条里就锁定它，离开才重判），再据此出带子。
    handles::update_hover(app);
    let bands = handles::bands_for_render(app);

    // 拖动中的画面：每帧**当帧同步**画完整个视口。一张图，和选框同一时刻，没有拼接。
    if moving_bounds.is_some()
        && let Some((image, page)) = drag_frame(app, ppp, &bands)
    {
        if let Some(old) = app.canvas.live.take() {
            app.canvas.retired.push(old.image);
        }
        app.canvas.live = Some(Live { image, page, ids: moving.clone(), release_seq: None });
    }

    // 拖动期间底图完全冻结（render::request_render 见 moving 非空直接返回）；
    // `grab_ask` 恒为 None —— 被拖层由上面这张当帧同步补丁提供，不再抓一次性替身位图。
    let _ = (moving_bounds, redraw);
    render::request_render(app, worker, ppp, MAX_TEXTURE_SIDE, &moving, None, &bands);
    // 松手这一帧刚提交的那张整页图：补丁一直留到它上台。
    if released && let Some(l) = app.canvas.live.as_mut() {
        l.release_seq = Some(worker.submitted());
    }

    // 每张完成的图都上台（按顺序完成；拖拽时每帧都有编辑，否则永远看不到）。
    // 顺序要紧：**先**读完成计数、**再** poll。worker 先发结果再记账，所以计数相等时
    // 结果必然已经在通道里；反过来（先 poll 后读）会把「刚发出去还没被读到」的那张
    // 判成「还在渲染」，于是这一帧不再续帧，画面就停在上一张上——拖拽时内容落后、
    // 松手后定格，都是这个洞。
    let finished = worker.finished();
    let shown = app.session.ds().map(|ds| (ds.uid, ds.page)).ok();
    if let Some(done) = worker.poll()
        && render::shows(&app.canvas, &done, shown)
    {
        // 抓到替身就换上（旧的交给视图层 drop，别让 GPUI 的 sprite atlas 越堆越多）。
        if let Some(g) = done.grab
            && let Some(old) = app.canvas.drag_grab.replace(g)
        {
            app.canvas.retired.push(old.image);
        }
        if !done.coarse {
            app.canvas.render_work = Some(done.work);
        }
        let latency = Some(done.at.elapsed().as_secs_f64() * 1000.0);
        if render_worker::render_log() {
            eprintln!(
                "[canvas] {} seq={} {:.1}ms end-to-end {:.1}ms",
                if done.coarse { "coarse" } else { "refine" },
                done.seq,
                done.ms,
                latency.unwrap_or(0.0)
            );
        }
        if done.coarse {
            app.canvas.preview_latency_ms = latency;
        } else {
            app.canvas.refine_latency_ms = latency;
        }
        if let Some(old) = app.canvas.texture.replace(done.image) {
            app.canvas.retired.push(old);
        }
        app.canvas.tex_view = Some(done.view);
        app.canvas.tex_of = Some((done.uid, done.page));
        app.canvas.tex_coarse = done.coarse;
        app.canvas.tex_seq = done.seq;
        app.canvas.tex_doc = Some(done.doc.clone());
    }
    if let Some(o) = worker.poll_overview() {
        if let Some(old) = app.canvas.overview.replace((o.image, o.view)) {
            app.canvas.retired.push(old.0);
        }
        app.canvas.overview_of = Some(o.key);
    }
    let in_flight = finished < worker.submitted();

    // 底色交给视图层做容器背景（见 `CanvasOutput::bg` 的注释）。
    let mut painter = Painter::new(rect);

    // 把上次渲染重投影到当前视图。贴图是否属于当前文件/页面，与叠加层共用同一道判定：
    // 文档或页面切换后旧贴图还在台上，但不能让它的几何流到叠加层。
    let mut image = None;
    if let (Some(tex), Some(v), true) = (app.canvas.texture.as_ref(), app.canvas.tex_view.as_ref(), texture_is_current(&app.canvas, shown)) {
        let tl = app.to_screen(v.origin.0, v.origin.1);
        let zoom = app.session.ds().map(|d| d.view.zoom).unwrap_or(1.0);
        let pixel_preview = app.session.ds().ok().and_then(|ds| ds.view.pixel_preview_scale()) == Some(v.scale);
        let r = presented_image_rect(tl, v, zoom, ppp, pixel_preview);
        image = Some((tex.clone(), r.translate(-rect.min.to_vec2())));
    }

    // 背景层棋盘格：只拿「页面原点在画布哪里」和当前缩放。格子由视图层按页面坐标画，
    // 跟内容贴图同源同缩放，缩放/平移时不会和像素网格脱开。
    let checker = if needs_checker || page_bg.is_some() {
        let zoom = app.session.ds().map(|d| d.view.zoom).unwrap_or(1.0);
        let p0 = app.to_screen(0.0, 0.0) - rect.min.to_vec2();
        let snap = |v: f32| (v * ppp.max(1e-6)).round() / ppp.max(1e-6);
        Some(Checker {
            origin: pos2(snap(p0.x), snap(p0.y)),
            zoom,
            ppp,
            grid: needs_checker,
            page: page_bg,
            backdrop: t.canvas,
        })
    } else {
        None
    };

    // 整页兜底图：铺在清晰贴图**下面**（`image` 之后画，会盖住它没覆盖的部分）。
    // ⛔ 必须和当前文件/页面一致：切换标签后旧的整页图还在台上，不过滤就会在新画布上
    // 闪一下上一个（最先打开的）文件的内容（用户 2026-11-17）。
    let overview_current =
        app.session.ds().ok().zip(app.canvas.overview_of).is_some_and(|(ds, (doc, page, _))| doc == Arc::as_ptr(&ds.doc) as usize && page == ds.page);
    let overview = if overview_current {
        app.canvas.overview.as_ref().map(|(tex, v)| {
            let tl = app.to_screen(v.origin.0, v.origin.1);
            let zoom = app.session.ds().map(|d| d.view.zoom).unwrap_or(1.0);
            let r = presented_image_rect(tl, v, zoom, ppp, false);
            (tex.clone(), r.translate(-rect.min.to_vec2()))
        })
    } else {
        None
    };

    // 叠加层（标尺；后续的选中框/手柄/参考线/标签也在这一层）。
    draw_overlays(app, &mut painter, t, renaming);

    // 拖动补丁按它这一帧覆盖的页面矩形摆放：不透明的完整场景同时擦掉旧位置、画出新位置。
    // 裁剪不再手工套 —— 这张图本身就是渲染器按当前文档（含 frame clip）画出来的整帧。
    let live = app.canvas.live.as_ref().map(|l| {
        let p0 = app.to_screen(l.page[0], l.page[1]);
        let p1 = app.to_screen(l.page[2], l.page[3]);
        let r = Rect::from_min_max(p0, p1).translate(-rect.min.to_vec2());
        (l.image.clone(), r, None)
    });

    // 松手后不立刻丢掉拖动帧：等那张含最终位置的整页贴图真的上台再丢，否则图层会闪一下。
    // `!in_flight()` 是兜底 —— 万一那张图被 `shows()` 拒掉，不能把它永远挂在画布上。
    let release_seq = app.canvas.live.as_ref().and_then(|l| l.release_seq);
    if let Some(seq) = release_seq
        && (app.canvas.tex_seq >= seq || !worker.in_flight())
    {
        app.canvas.live = None;
    }

    let retired = std::mem::take(&mut app.canvas.retired);
    CanvasOutput { image, overview, live, painter, bg, checker, in_flight, retired }
}

/// 台上贴图是否属于当前显示的文件/页面。图片显示与叠加层必须共用这一判定。
fn texture_is_current(c: &CanvasState, shown: Option<(u64, NodeId)>) -> bool {
    shown.is_some() && c.tex_of == shown
}

/// 叠加层能用的台上贴图文档：贴图与当前显示的文件/页面一致时，才是同帧同基准。
/// 没有清空 `tex_doc` / `tex_of` 的重置路径，文档或页面切换后靠这道闸门挡住上一个文档的几何。
pub(crate) fn on_screen_tex_doc(c: &CanvasState, shown: Option<(u64, NodeId)>) -> Option<Arc<Document>> {
    if texture_is_current(c, shown) { c.tex_doc.clone() } else { None }
}

/// 叠加层能采用的台上贴图文档：画面由「本帧显示文档」或「当帧同步补丁」提供时，
/// 台上那张整页贴图是冻结 / 上一帧的旧结果，不能当几何基准。
/// `frame_doc_active` = Motion 预览或播放（`app.display_doc` 有值）；
/// `live` = 拖动补丁还在台上（`app.canvas.live.is_some()`，含松手后补丁未撤）。
/// 任一为真就忽略贴图文档，改由 `overlay_doc` 取 display → source。
pub(crate) fn overlay_texture_doc(c: &CanvasState, shown: Option<(u64, NodeId)>, frame_doc_active: bool, live: bool) -> Option<Arc<Document>> {
    if frame_doc_active || live { None } else { on_screen_tex_doc(c, shown) }
}

/// 叠加层读哪份文档：台上贴图的 > 本帧显示文档 > 源文档。
/// 抽成纯函数，回归「选框与画面同帧」这条契约。
pub(crate) fn overlay_doc(tex: Option<Arc<Document>>, display: Option<Arc<Document>>, source: &Arc<Document>) -> Arc<Document> {
    tex.or(display).unwrap_or_else(|| source.clone())
}

/// 画叠加层：标尺 + （后续）选中框/手柄/参考线/标签。
///
/// 抽成公开的入口，`show()` 与无头预览用同一份代码，保证两边完全一致。
pub(crate) fn draw_overlays(app: &mut CanvasApp, painter: &mut Painter, t: &Tokens, renaming: Option<NodeId>) {
    // 粘性悬停：与 `show()` 里那次调用一致（无头预览走这条路径，也保证 labels 正确）。
    handles::update_hover(app);
    // 文档/页面/选择换掉时撤销进行中的间距/重排手势。
    selection_spacing::sync(app);
    // 只跳过「画布不可见」。标尺开关只影响标尺本身（原实现 `overlays.rs` 里
    // 也是各自判断 `view.rulers`），不能因为关掉标尺就丢掉选中框/参考线。
    if !painter.clip.is_positive() {
        return;
    }
    // 叠加层与画面必须同基准，但「画面由谁提供」分三种情况：
    // · 静态、没有拖动帧：画面就是台上那张整页贴图，用它的文档（与源文档同源）。
    // · 拖动中 / 松手后拖动帧未撤：`request_render` 把整页贴图完全冻结，画面由 `drag_frame`
    //   每帧当帧重绘。此时若还绑 `tex_doc`，选框会钉死在拖动开始那一版，内容却每帧
    //   在动 —— 实测「框不会动、内容会动」正是这里。
    // · Motion 预览 / 播放：`display_doc` 每帧新建，贴图是后台上一帧，绑 `tex_doc`
    //   会让选框慢一帧；渲染请求、拖动帧与其余叠加层都读本帧文档，选框必须跟它们一致。
    let shown = app.session.ds().map(|ds| (ds.uid, ds.page)).ok();
    let tex_doc = overlay_texture_doc(&app.canvas, shown, app.display_doc.is_some(), app.canvas.live.is_some());
    let display_doc = app.display_doc.clone();
    let (doc, sel) = match app.session.ds() {
        Ok(ds) => (overlay_doc(tex_doc, display_doc, &ds.doc), ds.selection.clone()),
        Err(_) => (Arc::new(Document::new("empty")), Vec::new()),
    };
    // Prototype 连线（egui `overlays.rs` 里第一件事就是画它）。
    proto_canvas::draw(app, painter);
    // 叠加层（选中框/手柄/尺寸/框选/参考线）——与原实现同一份画法。
    // `overlays` 同时返回每个顶层帧/section 名称标签的矩形；写入 `tool.labels`，
    // 引擎 `label_at` 据此在点击标签时选中/拖拽对应容器（照搬 `ui-egui`）。
    app.session.tool.labels = overlays::overlays(app, painter, t, doc.clone(), renaming);
    // Motion 模式：选中层的运动路径（轨迹曲线）与变换手柄。画在选中框之下、
    // 评论/注解手柄之上（用户 2026-11-12：有动画就显示，播放中隐藏）。
    motion_overlay::draw(app, painter, t);
    // A3: comment pins, over the overlays (egui `comments::draw` after `overlays()`).
    crate::comments::draw(app, painter, t);
    // 注解 callout：egui 在 `overlays()` 之后、`handles::draw()` 之前画（Inspect 标签才画）。
    dev::draw_annotations(app, painter, t);
    // 自动布局的 padding/gap 手柄（原 `show()` 里 `crate::handles::draw` 就在 overlays 之后）。
    handles::draw(app, painter, app.pointer);
    // 多选间距/重排手柄（原 `canvas.rs` 在 `handles::draw` 之后调 `selection_spacing::draw`）。
    selection_spacing::draw(app, painter);
    // 共享文档里别人的文字光标与选区（egui 在 `selection_spacing` / `comments` 之后画）。
    live_text::draw(app, painter);
    // A27：画板自动连线的「+」手柄、悬停落点与拖动预览（egui `board_connect::draw`）。
    board_connect::draw(app, painter);
    // A27：投票徽标（egui `board_facilitate::badges`）。
    crate::board_facilitate::badges(app, painter);
    // 标尺（View ▸ Rulers）。
    if app.session.ds().map(|d| d.view.rulers).unwrap_or(true) {
        rulers::rulers(app, painter, t, doc.as_ref(), &sel);
    }
}

/// 贴图的屏幕矩形；原生密度的渲染对齐到设备像素，避免线性过滤把相邻纹素混在一起。
/// 位置吸附设备像素；像素预览或无效 ppp 时原样返回。
/// 与贴图自带的 `view.scale` 无关：缩放中贴图是旧 scale，位置也必须对齐。
pub(crate) fn snap_origin(x: f32, y: f32, ppp: f32, pixel_preview: bool) -> (f32, f32) {
    if pixel_preview || !ppp.is_finite() || ppp <= 0.0 || !x.is_finite() || !y.is_finite() {
        return (x, y);
    }
    ((x * ppp).round() / ppp, (y * ppp).round() / ppp)
}

pub(crate) fn presented_image_rect(tl: Pos2, view: &View, zoom: f64, ppp: f32, pixel_preview: bool) -> Rect {
    let w = (f64::from(view.width) / view.scale * zoom) as f32;
    let h = (f64::from(view.height) / view.scale * zoom) as f32;
    // 位置始终吸附设备像素：缩放过程中贴图自带的 view.scale 还是旧值，若把对齐
    // 绑在「view.scale == zoom * ppp」上，整个手势期间都会退化成半像素定位，表现为
    // 贴图边缘抖动、内容跟不上选框。原生密度只影响清晰度，不影响位置对齐。
    let (x, y) = snap_origin(tl.x, tl.y, ppp, pixel_preview);
    let min = pos2(x, y);
    Rect::from_min_size(min, vec2(w, h))
}

/// 贴图被吸附到设备像素后，画面相对连续几何坐标的亚像素位移（画布局部逻辑坐标）。
///
/// `presented_image_rect` 把贴图原点取整到设备像素，叠加层却按连续的页面坐标算
/// （`to_screen`），两者最多差半个设备像素。选框要贴着**实际画出来的**物体边缘
/// （尤其是物体自己的 1px 内描边）就必须补上这份位移；否则平移时选框会相对内容
/// 抖一个像素，看起来就像「不明原因偏移」。
///
/// 拖动补丁（`canvas.live`）与像素预览不吸附，位移恒为零。
pub(crate) fn content_shift(app: &CanvasApp) -> Vec2 {
    let Some(v) = app.canvas.tex_view.as_ref() else { return Vec2::ZERO };
    let Ok(ds) = app.session.ds() else { return Vec2::ZERO };
    // 台上那张贴图必须就是当前画布显示的文件/页面；否则画面不是它，位移没有意义。
    if app.canvas.texture.is_none() || app.canvas.live.is_some() || app.canvas.tex_of != Some((ds.uid, ds.page)) {
        return Vec2::ZERO;
    }
    if ds.view.pixel_preview_scale() == Some(v.scale) {
        return Vec2::ZERO;
    }
    let tl = app.to_screen(v.origin.0, v.origin.1);
    let (x, y) = snap_origin(tl.x, tl.y, app.ppp, false);
    vec2(x - tl.x, y - tl.y)
}

/// 纹理边长上限（与 egui 的 `max_texture_side` 保守值一致）。
/// 贴图单边上限：egui/GPUI 的 wgpu 后端申请的是 `max_texture_dimension_2d: 8192`，
/// 超过就创不出纹理（旧值 16384 只会在 8K 屏上白白多分配一倍内存）。
pub const MAX_TEXTURE_SIDE: u32 = 8_192;
/// 一整页缓冲的像素预算（12MP ≈ 48MB/张）。超了就降渲染分辨率、显示时拉伸：
/// 一页缓冲在链路里同时存在好几份（Retained、转换副本、GPUI 纹理），没有上限时峰值能到 GB。
pub const MAX_CANVAS_PIXELS: u64 = 12_000_000;

/// 拖动中的一帧：**当帧同步**画完整个视口，返回这张图与它覆盖的页面矩形。
///
/// 这里原来是「冻结底图 + 当帧矩形补丁」。补丁是底图之上再贴一块不透明的新场景，正确性全押在
/// 「范围算准」和「贴的位置/比例和底图一致」上：容器重排把兄弟推出框外、容器 hug 变宽又缩回、
/// 补丁图与底图的小数缩放差一点点，都会在接缝上留下一块错位的像素。它一次又一次地以
/// 「拖动时周围一块区域不对」的形式冒出来，每次都要重新判断是哪一种。
///
/// 整帧画就没有接缝可言：一张图、一个光栅器、和选框同一时刻。代价是一次指针事件 6–12 ms
/// （1610×1443，本机；实测普通拖动 5.6–6.0 ms），和材质页、重排帧同价，换掉的是这一整类问题。
///
/// `bands` 照旧交给渲染：带子的边缘要和子层的边缘是同一条线（见 `handles::bands_for_render`）。
/// 代价是带子非空时 `run_gpu` 让路、这一帧走 CPU——只在拖 padding / gap 手柄时发生，
/// 与"鼠标悬停在带子上"那一路同价。要让带子帧也回 GPU，得把带子挪进叠加层，那是另一刀。
fn drag_frame(app: &mut CanvasApp, ppp: f32, bands: &[figcraft_render::Band]) -> Option<(Arc<RenderImage>, [f64; 4])> {
    let display_doc = app.display_doc.clone();
    let Ok(ds) = app.session.ds() else { return None };
    let doc = display_doc.unwrap_or_else(|| ds.doc.clone());
    let page = ds.page;
    let uid = ds.uid;

    let zoom = ds.view.zoom.max(1e-6);
    let (ox, oy) = ds.view.origin();
    let mut scale = zoom * f64::from(ppp);
    let mut w = (app.canvas.rect.width() * ppp).ceil().max(1.0) as u32;
    let mut h = (app.canvas.rect.height() * ppp).ceil().max(1.0) as u32;
    let pixels = u64::from(w) * u64::from(h);
    if pixels > MAX_CANVAS_PIXELS {
        let k = (MAX_CANVAS_PIXELS as f64 / pixels as f64).sqrt();
        scale *= k;
        w = (f64::from(w) * k).ceil().max(1.0) as u32;
        h = (f64::from(h) * k).ceil().max(1.0) as u32;
    }
    let view = View { origin: (ox, oy), scale, width: w, height: h };
    let job = render_worker::view_job(doc, page, view, bands, uid);
    let renders = app.canvas.patch_renders.get_or_insert_with(Renders::default);
    let done = renders.render_whole(&job)?;
    let v = &done.view;
    let sz = done.image.size(0);
    let (iw, ih) = (u32::from(sz.width), u32::from(sz.height));
    let page_rect = [v.origin.0, v.origin.1, v.origin.0 + f64::from(iw) / v.scale, v.origin.1 + f64::from(ih) / v.scale];
    Some((done.image, page_rect))
}

/// 拉伸 `id` 时，它的父级与兄弟也会跟着变：返回**最小的那个把它们全包住**的图层——从 `id`
/// 往上爬，只要父级是自动布局（会重排子层）或跟随子级定尺寸的组（`bounds_follow_children`）
/// 就继续爬。整帧画时它们本来就在同一张图里，这里只是让工具栏知道这次拖动还牵动了谁。
/// 旋转不走这里（引擎 `live_reflows()` 只对 Resize 为真）：它只改自己的几何。
fn affected_root(doc: &Document, id: NodeId) -> NodeId {
    let mut root = id;
    let mut cur = doc.node(id).and_then(|n| n.parent);
    while let Some(p) = cur {
        let Some(pn) = doc.node(p) else { break };
        if !(pn.layout.is_some() || pn.kind.bounds_follow_children()) {
            break;
        }
        root = p;
        cur = pn.parent;
    }
    root
}

#[cfg(test)]
mod display_doc_tests {
    use super::*;

    fn doc(name: &str) -> Arc<Document> {
        Arc::new(Document::new(name))
    }

    #[test]
    fn overlay_document_prefers_the_on_screen_frame_then_display_then_source() {
        let source = doc("source");
        let display = doc("display");
        let tex = doc("tex");
        assert!(Arc::ptr_eq(&overlay_doc(Some(tex.clone()), Some(display.clone()), &source), &tex));
        assert!(Arc::ptr_eq(&overlay_doc(None, Some(display.clone()), &source), &display));
        assert!(Arc::ptr_eq(&overlay_doc(None, None, &source), &source));
    }

    #[test]
    fn projected_size_follows_the_current_zoom_not_the_texture_scale() {
        // 缩放中贴图 scale 还是 2.0，当前 zoom 已是 1.25：显示尺寸必须按 zoom 换算，
        // 否则贴图会「一半不到就停」。
        let v = figcraft_render::View { origin: (0.0, 0.0), scale: 2.0, width: 1024, height: 768 };
        let r = presented_image_rect(pos2(0.0, 0.0), &v, 1.25, 2.0, false);
        assert!((r.max.x - r.min.x - 640.0).abs() < 0.01, "width {}", r.max.x - r.min.x);
        assert!((r.max.y - r.min.y - 480.0).abs() < 0.01, "height {}", r.max.y - r.min.y);
    }

    #[test]
    fn origin_snapping_does_not_depend_on_the_texture_scale() {
        // 缩放中贴图还是旧 scale；位置吸附必须照常发生。
        assert_eq!(snap_origin(10.3, 20.7, 2.0, false), (10.5, 20.5));
        assert_eq!(snap_origin(10.3, 20.7, 1.0, true), (10.3, 20.7));
        assert_eq!(snap_origin(10.3, 20.7, 0.0, false), (10.3, 20.7));
    }

    #[test]
    fn overlay_texture_document_is_gated_by_the_current_file_and_page() {
        let tex = doc("tex");
        let mut c = CanvasState::default();
        c.tex_doc = Some(tex.clone());
        c.tex_of = Some((7, NodeId(3)));

        // 同一文件同一页面：叠加层可以用台上贴图那份文档。
        let same = on_screen_tex_doc(&c, Some((7, NodeId(3)))).unwrap();
        assert!(Arc::ptr_eq(&same, &tex));
        assert!(texture_is_current(&c, Some((7, NodeId(3)))));

        // 换文件 / 换页面 / 没有当前文档：旧贴图还在台上，但它的几何不能流到叠加层。
        assert!(on_screen_tex_doc(&c, Some((8, NodeId(3)))).is_none());
        assert!(on_screen_tex_doc(&c, Some((7, NodeId(4)))).is_none());
        assert!(on_screen_tex_doc(&c, None).is_none());
        assert!(!texture_is_current(&c, None));

        // 贴图还没上台时（tex_of 为空），即使 shown 也为空也不能误判成「同一帧」。
        c.tex_of = None;
        assert!(on_screen_tex_doc(&c, None).is_none());
    }

    #[test]
    fn overlay_texture_document_is_ignored_while_the_frame_redraws() {
        let tex = doc("stale texture");
        let mut c = CanvasState::default();
        c.tex_doc = Some(tex.clone());
        c.tex_of = Some((7, NodeId(3)));

        // 静态：贴图就是画面，可以用它的文档。
        assert!(overlay_texture_doc(&c, Some((7, NodeId(3))), false, false).is_some());
        // Motion 预览 / 播放：本帧显示文档每帧重建，贴图是后台上一帧。
        assert!(overlay_texture_doc(&c, Some((7, NodeId(3))), true, false).is_none());
        // 拖动（含松手后补丁未撤）：整页贴图冻结，画面由当帧补丁提供。
        assert!(overlay_texture_doc(&c, Some((7, NodeId(3))), false, true).is_none());
        // 两者同时成立也不能回退到旧贴图。
        assert!(overlay_texture_doc(&c, Some((7, NodeId(3))), true, true).is_none());

        // 忽略贴图后，叠加层必须落到本帧显示文档 / 源文档，而不是那张冻结贴图。
        let display = doc("display");
        let source = doc("source");
        let chosen = overlay_doc(overlay_texture_doc(&c, Some((7, NodeId(3))), true, true), Some(display.clone()), &source);
        assert!(Arc::ptr_eq(&chosen, &display));
        let chosen_static = overlay_doc(overlay_texture_doc(&c, Some((7, NodeId(3))), false, false), None, &source);
        assert!(Arc::ptr_eq(&chosen_static, &tex));
    }

    /// P0-6′ 组合矩阵（纯函数层）：状态 × 特效 × 旋转 × 视口缩放 × 贴图 scale。
    /// 这里锁的是同帧契约：文档基准、投影尺寸、设备像素吸附在任意组合下都不变。
    /// 特效的实际像素输出、旋转后的图形是否与选框重合，**仍需实机逐像素比对**，
    /// 本测试不覆盖也不假称覆盖（见 docs/canvas-pipeline-plan.md §7.2）。
    #[test]
    fn p0_6_matrix_keeps_the_same_frame_baseline_in_every_combination() {
        let source = doc("source");
        let preview = doc("preview");
        let tex = doc("tex");
        // 状态：静态编辑 / Motion 预览 / 播放中 / 拖动中。
        // 分别覆盖 overlay_doc 的「源文档 / 显示文档 / 贴图文档」三条路径。
        let states = [("static", false, false), ("preview", true, false), ("playing", true, true), ("dragging", false, true)];
        // 特效档位：无 / 玻璃 / 背景模糊 / 阴影 / 渐变。
        // 特效只改变贴图内容，不改变叠加层该读哪份文档，也不改变投影几何。
        let effects = ["none", "glass", "backdrop-blur", "shadow", "gradient"];
        let rotations = [0.0_f64, 45.0, 90.0, 37.5];
        let zooms = [0.25_f64, 1.0, 4.0];
        let tex_scales = [0.5_f64, 1.0, 2.0, 4.0];
        let mut cases = 0u32;

        for (state, has_display, has_tex) in states {
            for effect in effects {
                for deg in rotations {
                    for zoom in zooms {
                        for tex_scale in tex_scales {
                            cases += 1;
                            let case = format!("{state}/{effect}/{deg}deg/z{zoom}/tex{tex_scale}");
                            let display = has_display.then(|| preview.clone());
                            let tex_doc = has_tex.then(|| tex.clone());
                            let chosen = overlay_doc(tex_doc, display, &source);
                            let expected = if has_tex {
                                &tex
                            } else if has_display {
                                &preview
                            } else {
                                &source
                            };
                            assert!(Arc::ptr_eq(&chosen, expected), "{case}: 文档基准不对");

                            // 旋转后的左上角：吸附必须落在设备像素上，且与特效/状态无关。
                            let rad = deg.to_radians();
                            let x = 100.0 + 30.0 * rad.cos();
                            let y = 100.0 + 30.0 * rad.sin();
                            let (sx, sy) = snap_origin(x as f32, y as f32, 2.0, false);
                            assert_eq!(sx * 2.0, (sx * 2.0).round(), "{case}: x 没吸附到设备像素");
                            assert_eq!(sy * 2.0, (sy * 2.0).round(), "{case}: y 没吸附到设备像素");

                            // 缩放中贴图带旧 scale：显示尺寸按当前 zoom 投影，位置仍与 scale 无关。
                            let view = figcraft_render::View { origin: (0.0, 0.0), scale: tex_scale, width: 1024, height: 768 };
                            let r = presented_image_rect(pos2(x as f32, y as f32), &view, zoom, 2.0, false);
                            let want_w = 1024.0 / tex_scale as f32 * zoom as f32;
                            let want_h = 768.0 / tex_scale as f32 * zoom as f32;
                            assert!((r.max.x - r.min.x - want_w).abs() < 0.01, "{case}: 宽度 {} 应为 {want_w}", r.max.x - r.min.x);
                            assert!((r.max.y - r.min.y - want_h).abs() < 0.01, "{case}: 高度 {} 应为 {want_h}", r.max.y - r.min.y);
                            assert_eq!(r.min.x, sx, "{case}: 位置吸附被贴图 scale 带偏");
                            assert_eq!(r.min.y, sy, "{case}: 位置吸附被贴图 scale 带偏");
                        }
                    }
                }
            }
        }
        assert_eq!(cases, 4 * 5 * 4 * 3 * 4);
    }
}
