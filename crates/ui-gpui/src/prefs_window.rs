//! Preferences — its own OS window, not a dialog inside the canvas window.
//!
//! The window is a small settings app: a fixed sidebar on the left (General, Appearance, Language,
//! Theme colours, Sharing) and the page it selects on the right. It reads the same `Prefs` and runs
//! the same engine commands as every other surface, so a setting changed here takes effect in the
//! canvas window at once; it never keeps a second copy of a value.
//!
//! Theme colours is a table modeled on the Variables editor: the **rows are fixed** (the interface's
//! own colour slots, [`crate::theme::THEME_SLOTS`]) and the **columns are palettes**. A column can
//! be right-clicked to make it the light theme, the dark theme, or neither; a column that is
//! neither simply stays in the table. Columns are added, renamed, duplicated, moved and deleted from
//! the same menu, and the whole table imports and exports as JSON (engine `theme.*` commands).

use std::rc::Rc;

use figcraft_engine::{ThemePalette, ThemeTable};
use figcraft_i18n::{languages, tr, trf};
use gpui::{
    AnyElement, AnyWindowHandle, App, Bounds, Context, Div, Entity, IntoElement, MouseButton, MouseDownEvent, Pixels, Point, Render, ScrollHandle, SharedString, TitlebarOptions,
    Window, WindowAppearance, WindowBounds, WindowOptions, div, point, prelude::*, px, size,
};
use serde_json::{Value, json};

use crate::canvas::geom::Color32;
use crate::inline_input::{EditState, InlineInput};
use crate::menu_card;
use crate::theme::{Accent, THEME_SLOTS, Tokens};
use crate::widgets::icon::{Icon, paint as paint_icon};
use crate::widgets::{Dropdown, IconButton, SegItem, Segmented, Slot, TextField, Width, popup_backdrop, rgba, text_field, tokens};
use crate::CanvasView;

/// The preferences window's size when it opens (it is resizable; the table scrolls).
const WINDOW_W: f32 = 920.0;
const WINDOW_H: f32 = 660.0;

/// The sidebar's width.
const SIDEBAR_W: f32 = 200.0;

/// The body's frame (left/right inset) and the row pitch.
const PAGE_PAD: f32 = 22.0;
const ROW_H: f32 = 42.0;

/// The theme table's fixed parts: the slot-name column, a palette column, the add-column cell, the
/// header, and a row.
const NAME_W: f32 = 172.0;
const COL_W: f32 = 160.0;
const ADD_W: f32 = 44.0;
const HEAD_H: f32 = 42.0;
const CELL_H: f32 = 31.0;

/// Menu keys for the interface sizes, one per [`figcraft_engine::UI_SCALE_SIZES`] entry (a menu key
/// is `&'static str`, so they can't be formatted on the fly).
const SCALE_IDS: [&str; 8] = ["0.75", "0.9", "1.0", "1.1", "1.25", "1.5", "1.75", "2.0"];

// ============================================================================
// Pages
// ============================================================================

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    General,
    Appearance,
    Language,
    Theme,
    Sharing,
}

impl Page {
    const ALL: [Page; 5] = [Page::General, Page::Appearance, Page::Language, Page::Theme, Page::Sharing];

    fn label(self) -> &'static str {
        match self {
            Page::General => tr("General"),
            Page::Appearance => tr("Appearance"),
            Page::Language => tr("Language"),
            Page::Theme => tr("Theme colours"),
            Page::Sharing => tr("Sharing"),
        }
    }

    fn icon(self) -> Icon {
        match self {
            Page::General => Icon::Settings,
            Page::Appearance => Icon::Sun,
            Page::Language => Icon::Text,
            Page::Theme => Icon::StyleSettings,
            Page::Sharing => Icon::LinkOn,
        }
    }
}

// ============================================================================
// The values one frame reads
// ============================================================================

/// A copy of the preferences the window shows this frame. The `Prefs` itself lives in the session
/// (the canvas window's), so it is read once at the start of a frame instead of borrowed all over
/// the element tree.
struct Snap {
    theme: String,
    accent: String,
    language: String,
    ui_scale: f64,
    keep_tool: bool,
    highlight_on_hover: bool,
    rename_duplicates: bool,
    show_dimensions: bool,
    number_keys_opacity: bool,
    reduce_motion: bool,
    scroll_wheel_zoom: bool,
    invert_zoom: bool,
    auto_save: bool,
    start_on_home: bool,
    nudge_small: f64,
    nudge_big: f64,
    user_name: String,
    publish_server: String,
    table: ThemeTable,
}

impl Snap {
    fn read(canvas: &Entity<CanvasView>, cx: &App) -> Self {
        let view = canvas.read(cx);
        let p = view.prefs();
        Self {
            theme: p.theme.clone(),
            accent: p.accent.clone(),
            language: p.language.clone(),
            ui_scale: p.ui_scale,
            keep_tool: p.keep_tool,
            highlight_on_hover: p.highlight_on_hover,
            rename_duplicates: p.rename_duplicates,
            show_dimensions: p.show_dimensions,
            number_keys_opacity: p.number_keys_opacity,
            reduce_motion: p.reduce_motion,
            scroll_wheel_zoom: p.scroll_wheel_zoom,
            invert_zoom: p.invert_zoom,
            auto_save: p.auto_save,
            start_on_home: p.start_on_home,
            nudge_small: p.nudge_small,
            nudge_big: p.nudge_big,
            user_name: p.user_name.clone(),
            publish_server: p.publish_server.clone(),
            table: p.theme_table.clone(),
        }
    }

    /// Whether the interface is dark this frame: the preference, or this computer's appearance when
    /// it is set to System.
    fn dark(&self, window: &Window) -> bool {
        match self.theme.as_str() {
            "light" => false,
            "dark" => true,
            _ => matches!(window.appearance(), WindowAppearance::Dark | WindowAppearance::VibrantDark),
        }
    }
}

// ============================================================================
// Status line
// ============================================================================

/// The line under a page: what the last action said (an imported table, a rejected server address).
/// It is an entity of its own so a text field's commit callback — which only has `&mut App` — can
/// report a result without holding the window's view.
struct Status {
    text: Option<SharedString>,
    error: bool,
}

impl Status {
    fn new() -> Self {
        Self { text: None, error: false }
    }

    fn show(&mut self, text: impl Into<SharedString>, error: bool, cx: &mut Context<Self>) {
        self.text = Some(text.into());
        self.error = error;
        cx.notify();
    }

    /// Repaint without changing the line (a command changed a value the window draws).
    fn hold(&mut self, cx: &mut Context<Self>) {
        cx.notify();
    }
}

impl Render for Status {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let t = tokens();
        let text = self.text.clone();
        div().h(px(18.0)).w_full().flex().items_center().child(
            div()
                .text_size(px(9.0))
                .text_color(rgba(if self.error { t.danger } else { t.text_tertiary }))
                .overflow_hidden()
                .whitespace_nowrap()
                .child(text.unwrap_or_default()),
        )
    }
}

// ============================================================================
// Popups
// ============================================================================

/// What a menu row means: the theme table's column menu, or one of the dropdowns.
enum PopupKind {
    Column(String),
    Language,
    UiScale,
}

struct Popup {
    left: f32,
    top: f32,
    kind: PopupKind,
    items: Vec<menu_card::Item>,
}

/// The colour picker over one table cell.
struct ColorState {
    palette: String,
    slot: String,
    origin: Point<Pixels>,
    current: Color32,
    field: Entity<TextField>,
}

/// The header of one column being renamed.
struct Rename {
    palette: String,
    input: Entity<InlineInput>,
}

// ============================================================================
// The view
// ============================================================================

pub struct PrefsView {
    canvas: Entity<CanvasView>,
    page: Page,
    status: Entity<Status>,
    menu: Option<Popup>,
    color: Option<ColorState>,
    rename: Option<Rename>,
    hscroll: ScrollHandle,
    vscroll: ScrollHandle,
    name_field: Entity<TextField>,
    server_field: Entity<TextField>,
    nudge_small: Entity<TextField>,
    nudge_big: Entity<TextField>,
}

impl PrefsView {
    pub fn new(canvas: Entity<CanvasView>, cx: &mut Context<Self>) -> Self {
        let snap = Snap::read(&canvas, cx);
        let status = cx.new(|_| Status::new());

        let name_field = text_field(cx, 240.0, &snap.user_name, tr("Your name"), Slot::None, Slot::None);
        {
            let canvas = canvas.clone();
            let status = status.clone();
            name_field.update(cx, |f, _| {
                f.set_on_commit(move |text, _window, cx| {
                    let err = run_command(&canvas, "pref.userName", json!({ "name": text }), cx);
                    report(&status, err, cx);
                });
            });
        }

        let server_field = text_field(cx, 240.0, &snap.publish_server, "wss://host/", Slot::None, Slot::None);
        {
            let canvas = canvas.clone();
            let status = status.clone();
            server_field.update(cx, |f, _| {
                f.set_on_commit(move |text, _window, cx| {
                    let err = run_command(&canvas, "pref.publishServer", json!({ "url": text }), cx);
                    report(&status, err, cx);
                });
            });
        }

        let nudge_small = Self::nudge_field(canvas.clone(), status.clone(), snap.nudge_small, true, cx);
        let nudge_big = Self::nudge_field(canvas.clone(), status.clone(), snap.nudge_big, false, cx);

        Self {
            canvas,
            page: Page::General,
            status,
            menu: None,
            color: None,
            rename: None,
            hscroll: ScrollHandle::new(),
            vscroll: ScrollHandle::new(),
            name_field,
            server_field,
            nudge_small,
            nudge_big,
        }
    }

    /// One nudge field: commits `pref.nudge` with the other amount read from the session.
    fn nudge_field(canvas: Entity<CanvasView>, status: Entity<Status>, value: f64, small: bool, cx: &mut App) -> Entity<TextField> {
        let field = text_field(cx, 84.0, &format!("{value}"), "", Slot::None, Slot::None);
        let canvas_for_commit = canvas.clone();
        field.update(cx, |f, _| {
            f.set_numeric("", 1.0);
            f.set_range(Some(0.01), Some(if small { 1000.0 } else { 10_000.0 }));
            f.set_on_commit(move |text, _window, cx| {
                let Ok(v) = text.trim().parse::<f64>() else { return };
                let view = canvas_for_commit.read(cx);
                let p = view.prefs();
                let (small_v, big_v) = if small { (v, p.nudge_big) } else { (p.nudge_small, v) };
                let err = run_command(&canvas_for_commit, "pref.nudge", json!({ "small": small_v, "big": big_v }), cx);
                report(&status, err, cx);
            });
        });
        field
    }

    /// Run a command and put its error (or nothing) on the page's status line.
    fn set(&mut self, id: &str, params: Value, cx: &mut Context<Self>) {
        let err = run_command(&self.canvas, id, params, cx);
        self.status.update(cx, |s, cx| match err {
            Some(e) => s.show(e, true, cx),
            None => s.hold(cx),
        });
        cx.notify();
    }

    /// A page switch closes whatever popup was open.
    fn go(&mut self, page: Page, cx: &mut Context<Self>) {
        self.page = page;
        self.menu = None;
        self.color = None;
        self.rename = None;
        cx.notify();
    }

    // ── Theme colours ───────────────────────────────────────────────────────

    /// The colour a cell shows: the palette's own value, or the built-in one for the mode the column
    /// belongs to (a column that is unused follows the mode the window is in).
    fn cell_color(palette: &ThemePalette, slot: &str, dark: bool, accent: Accent) -> (Color32, bool) {
        if let Some(hex) = palette.colors.get(slot)
            && let Some(c) = crate::theme::theme_color32(hex)
        {
            return (c, true);
        }
        let kind = if palette.kind.is_empty() { "" } else { palette.kind.as_str() };
        let base = Tokens::new(
            match kind {
                "dark" => true,
                "light" => false,
                _ => dark,
            },
            accent,
        );
        (base.slot(slot).unwrap_or(base.text), false)
    }

    fn open_picker(&mut self, palette: &str, slot: &str, at: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        let snap = Snap::read(&self.canvas, cx);
        let dark = snap.dark(window);
        let accent = Accent::from_str(&snap.accent);
        let Some(p) = snap.table.palette(palette) else { return };
        let (color, _) = Self::cell_color(p, slot, dark, accent);
        let hex = hex_of(color);
        let field = text_field(cx, 200.0, &hex, "#RRGGBB", Slot::None, Slot::None);
        {
            let canvas = self.canvas.clone();
            let status = self.status.clone();
            let (palette, slot) = (palette.to_string(), slot.to_string());
            field.update(cx, |f, _| {
                f.set_on_commit(move |text, _window, cx| {
                    let err = run_command(&canvas, "theme.setColor", json!({ "palette": palette, "slot": slot, "color": text.trim() }), cx);
                    report(&status, err, cx);
                });
            });
        }
        let vp = window.viewport_size();
        let x = f32::from(at.x).clamp(8.0, (f32::from(vp.width) - 288.0).max(8.0));
        let y = f32::from(at.y).clamp(8.0, (f32::from(vp.height) - 424.0).max(8.0));
        self.menu = None;
        self.color = Some(ColorState { palette: palette.to_string(), slot: slot.to_string(), origin: point(px(x), px(y)), current: color, field });
        cx.notify();
    }

    /// A drag on the picker: write the cell as it moves, so the whole window follows the colour.
    fn pick_color(&mut self, color: Color32, cx: &mut App) {
        let Some(state) = &mut self.color else { return };
        state.current = color;
        let hex = hex_of(color);
        let (palette, slot) = (state.palette.clone(), state.slot.clone());
        let field = state.field.clone();
        let err = run_command(&self.canvas, "theme.setColor", json!({ "palette": palette, "slot": slot, "color": hex }), cx);
        let _ = field.update(cx, |f, _| f.set_value(hex.clone()));
        report(&self.status, err, cx);
    }

    fn import_dialog(&mut self, cx: &mut Context<Self>) {
        let Some(path) = rfd::FileDialog::new().add_filter("JSON", &["json"]).pick_file() else { return };
        let path = path.to_string_lossy().to_string();
        let err = run_command(&self.canvas, "theme.importTable", json!({ "path": path }), cx);
        match err {
            Some(e) => self.status.update(cx, |s, cx| s.show(e, true, cx)),
            None => {
                let name = std::path::Path::new(&path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or(path);
                let text = trf("Imported {name}", &[("name", &name as &dyn std::fmt::Display)]);
                self.status.update(cx, |s, cx| s.show(text, false, cx));
            }
        }
        cx.notify();
    }

    fn export_dialog(&mut self, cx: &mut Context<Self>) {
        let Some(path) =
            rfd::FileDialog::new().set_file_name("theme-colours.json").add_filter("JSON", &["json"]).save_file()
        else {
            return;
        };
        let path = path.to_string_lossy().to_string();
        let copied = path.clone();
        let err = run_command(&self.canvas, "theme.exportTable", json!({ "path": path }), cx);
        match err {
            Some(e) => self.status.update(cx, |s, cx| s.show(e, true, cx)),
            None => {
                let text = trf("Exported {name}", &[("name", &copied as &dyn std::fmt::Display)]);
                self.status.update(cx, |s, cx| s.show(text, false, cx));
            }
        }
        cx.notify();
    }

    /// Add a column at the right end, named "Palette n" (the engine makes the name unique).
    fn add_palette(&mut self, cx: &mut Context<Self>) {
        let n = Snap::read(&self.canvas, cx).table.palettes.len() + 1;
        let name = format!("{} {n}", tr("Palette"));
        self.set("theme.addPalette", json!({ "name": name }), cx);
    }

    fn open_column_menu(&mut self, palette: &ThemePalette, at: Point<Pixels>, cx: &mut Context<Self>) {
        let light = palette.kind == "light";
        let dark = palette.kind == "dark";
        let items = vec![
            menu_card::Item::row(SharedString::from(palette.name.clone())).disabled(true),
            menu_card::Item::new("light", tr("Set as the light theme")).checked(Some(light)).separator_before(),
            menu_card::Item::new("dark", tr("Set as the dark theme")).checked(Some(dark)),
            menu_card::Item::new("unused", tr("Keep it unused")).checked(Some(!light && !dark)),
            menu_card::Item::new("rename", tr("Rename")).separator_before(),
            menu_card::Item::new("duplicate", tr("Duplicate")),
            menu_card::Item::new("left", tr("Move column left")),
            menu_card::Item::new("right", tr("Move column right")),
            menu_card::Item::new("delete", tr("Delete")).separator_before(),
        ];
        self.color = None;
        self.menu = Some(Popup { left: f32::from(at.x), top: f32::from(at.y), kind: PopupKind::Column(palette.id.clone()), items });
        cx.notify();
    }

    fn open_language_menu(&mut self, rect: Bounds<Pixels>, cx: &mut Context<Self>) {
        let current = Snap::read(&self.canvas, cx).language;
        let mut items = vec![menu_card::Item::new("system", tr("System")).checked(Some(current == "system"))];
        for lang in languages() {
            items.push(menu_card::Item::new(lang.code, lang.name).checked(Some(current.eq_ignore_ascii_case(lang.code))));
        }
        self.menu = Some(Popup {
            left: f32::from(rect.origin.x),
            top: f32::from(rect.origin.y) + f32::from(rect.size.height) + 4.0,
            kind: PopupKind::Language,
            items,
        });
        cx.notify();
    }

    fn open_scale_menu(&mut self, rect: Bounds<Pixels>, cx: &mut Context<Self>) {
        let current = Snap::read(&self.canvas, cx).ui_scale;
        let mut items = Vec::new();
        for (id, size) in SCALE_IDS.iter().zip(figcraft_engine::UI_SCALE_SIZES) {
            let label = format!("{}%", (size * 100.0).round() as i64);
            items.push(menu_card::Item::new(*id, label).checked(Some((current - size).abs() < 1e-9)));
        }
        self.menu = Some(Popup {
            left: f32::from(rect.origin.x),
            top: f32::from(rect.origin.y) + f32::from(rect.size.height) + 4.0,
            kind: PopupKind::UiScale,
            items,
        });
        cx.notify();
    }

    /// A row of the open menu was picked.
    fn pick_menu(&mut self, key: &str, cx: &mut Context<Self>) {
        let Some(popup) = self.menu.take() else { return };
        match popup.kind {
            PopupKind::Language => self.set("pref.language", json!({ "language": key }), cx),
            PopupKind::UiScale => {
                if let Ok(scale) = key.parse::<f64>() {
                    self.set("pref.uiScale", json!({ "scale": scale }), cx);
                }
            }
            PopupKind::Column(palette) => match key {
                "light" | "dark" | "unused" => {
                    let kind = if key == "unused" { "" } else { key };
                    self.set("theme.setPaletteKind", json!({ "palette": palette, "kind": kind }), cx);
                }
                "rename" => self.begin_rename(&palette, cx),
                "duplicate" => self.set("theme.duplicatePalette", json!({ "palette": palette }), cx),
                "left" | "right" => {
                    let table = Snap::read(&self.canvas, cx).table;
                    let Some(i) = table.index(&palette) else { return };
                    let to = if key == "left" { i.saturating_sub(1) } else { i + 1 };
                    self.set("theme.movePalette", json!({ "palette": palette, "to": to }), cx);
                }
                "delete" => self.set("theme.removePalette", json!({ "palette": palette }), cx),
                _ => {}
            },
        }
        cx.notify();
    }

    fn begin_rename(&mut self, palette: &str, cx: &mut Context<Self>) {
        let table = Snap::read(&self.canvas, cx).table;
        let Some(p) = table.palette(palette) else { return };
        let value = p.name.clone();
        let (id, canvas, status) = (palette.to_string(), self.canvas.clone(), self.status.clone());
        let input = InlineInput::build(cx, 22.0, 0.0, value, move |text, _window, cx| {
            let err = run_command(&canvas, "theme.renamePalette", json!({ "palette": id, "name": text.trim() }), cx);
            report(&status, err, cx);
        });
        self.rename = Some(Rename { palette: palette.to_string(), input });
        cx.notify();
    }

    // ── Frame pieces ────────────────────────────────────────────────────────

    fn sidebar(&self, t: &Tokens, cx: &mut Context<Self>) -> Div {
        let mut col = div()
            .w(px(SIDEBAR_W))
            .h_full()
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(2.0))
            .py(px(14.0))
            .px(px(10.0))
            .bg(rgba(t.canvas));

        for page in Page::ALL {
            let active = self.page == page;
            let this = cx.entity();
            col = col.child(
                div()
                    .id(SharedString::from(format!("prefs-page-{}", page.label())))
                    .h(px(30.0))
                    .w_full()
                    .px(px(8.0))
                    .rounded(px(5.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .cursor_pointer()
                    .when(active, |d| d.bg(rgba(t.selected_row)))
                    .when(!active, |d| d.hover(|s| s.bg(rgba(t.hover))))
                    .on_mouse_down(MouseButton::Left, move |_e: &MouseDownEvent, _w, cx| {
                        this.update(cx, |this, cx| this.go(page, cx));
                    })
                    .child(paint_icon(page.icon(), rgba(if active { t.text } else { t.text_secondary }), 14.0))
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(rgba(if active { t.text } else { t.text_secondary }))
                            .child(SharedString::from(page.label())),
                    ),
            );
        }
        col
    }

    fn page_header(t: &Tokens, title: &'static str) -> Div {
        div().w_full().pb(px(10.0)).text_size(px(13.0)).text_color(rgba(t.text)).child(SharedString::from(title))
    }

    fn page_body(&self, snap: &Snap, t: &Tokens, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let inner = match self.page {
            Page::General => self.page_general(snap, t, cx),
            Page::Appearance => self.page_appearance(snap, t, window, cx),
            Page::Language => self.page_language(snap, t, cx),
            Page::Theme => self.page_theme(snap, t, window, cx),
            Page::Sharing => self.page_sharing(t, cx),
        };
        div()
            .flex_1()
            .min_w(px(0.0))
            .h_full()
            .flex()
            .flex_col()
            .px(px(PAGE_PAD))
            .pt(px(18.0))
            .pb(px(10.0))
            .child(inner)
            .child(self.status.clone())
    }

    fn page_general(&self, snap: &Snap, t: &Tokens, cx: &mut Context<Self>) -> Div {
        let mut col = div().w_full().flex_1().min_h(px(0.0)).flex().flex_col();
        col = col.child(Self::page_header(t, tr("General")));
        col = col.child(self.toggle("keep_tool", tr("Keep tool selected after use"), snap.keep_tool, "pref.keepTool", cx));
        col = col.child(self.toggle("highlight", tr("Highlight layers on hover"), snap.highlight_on_hover, "pref.highlightHover", cx));
        col = col.child(self.toggle("rename_dup", tr("Rename duplicated layers"), snap.rename_duplicates, "pref.renameDuplicates", cx));
        col = col.child(self.toggle("dimensions", tr("Show dimensions on objects"), snap.show_dimensions, "pref.showDimensions", cx));
        col = col.child(self.toggle("number_keys", tr("Use number keys for opacity"), snap.number_keys_opacity, "pref.numberKeysOpacity", cx));
        col = col.child(self.toggle("auto_save", tr("Save files automatically"), snap.auto_save, "pref.autoSave", cx));
        col = col.child(self.toggle("start_on_home", tr("Start on the Home screen"), snap.start_on_home, "pref.startOnHome", cx));
        col = col.child(row(tr("Small nudge"), self.nudge_small.clone()));
        col.child(row(tr("Big nudge"), self.nudge_big.clone()))
    }

    fn page_appearance(&self, snap: &Snap, t: &Tokens, window: &Window, cx: &mut Context<Self>) -> Div {
        let mut col = div().w_full().flex_1().min_h(px(0.0)).flex().flex_col();
        col = col.child(Self::page_header(t, tr("Appearance")));

        let theme = snap.theme.to_ascii_lowercase();
        let active = ["light", "dark", "system"].iter().position(|m| theme == *m);
        let this = cx.entity();
        let theme_control = Segmented::new(vec![SegItem::text(tr("Light")), SegItem::text(tr("Dark")), SegItem::text(tr("System"))])
            .fixed_bar(228.0)
            .active(active)
            .on_pick(move |i, _w, cx| {
                let cmd = ["view.themeLight", "view.themeDark", "view.themeSystem"][i.min(2)];
                this.update(cx, |this, cx| this.set(cmd, json!({}), cx));
            });
        col = col.child(row(tr("Theme"), theme_control));

        // The brand colour: the four accents drawn as the dot each one makes.
        let this = cx.entity();
        let dark = snap.dark(window);
        let mut dots = div().flex().flex_row().items_center().gap(px(6.0));
        for accent in Accent::ALL {
            let color = Tokens::new(dark, accent).accent;
            let on = snap.accent.eq_ignore_ascii_case(accent.as_str());
            let this = this.clone();
            dots = dots.child(
                div()
                    .id(SharedString::from(format!("prefs-accent-{}", accent.as_str())))
                    .size(px(18.0))
                    .rounded(px(9.0))
                    .bg(rgba(color))
                    .border_1()
                    .border_color(rgba(if on { t.text } else { t.border }))
                    .cursor_pointer()
                    .on_mouse_down(MouseButton::Left, move |_e: &MouseDownEvent, _w, cx| {
                        let accent = accent.as_str();
                        this.update(cx, |this, cx| this.set("pref.accent", json!({ "accent": accent }), cx));
                    }),
            );
        }
        col = col.child(row(tr("Colour"), dots));

        let this = cx.entity();
        let label = format!("{}%", (snap.ui_scale * 100.0).round() as i64);
        let scale = Dropdown::new(label, 108.0, None).on_click(move |rect, _w, cx| {
            this.update(cx, |this, cx| this.open_scale_menu(rect, cx));
        });
        col = col.child(row(tr("Interface size"), scale));

        col = col.child(self.toggle("scroll_zoom", tr("Scroll wheel zoom"), snap.scroll_wheel_zoom, "pref.scrollWheelZoom", cx));
        col = col.child(self.toggle("invert_zoom", tr("Invert zoom direction"), snap.invert_zoom, "pref.invertZoom", cx));
        col.child(self.toggle("reduce_motion", tr("Reduce motion"), snap.reduce_motion, "pref.reduceMotion", cx))
    }

    fn page_language(&self, snap: &Snap, t: &Tokens, cx: &mut Context<Self>) -> Div {
        let mut col = div().w_full().flex_1().min_h(px(0.0)).flex().flex_col();
        col = col.child(Self::page_header(t, tr("Language")));

        let current = if snap.language == "system" {
            SharedString::from(tr("System"))
        } else {
            languages()
                .iter()
                .find(|l| l.code.eq_ignore_ascii_case(&snap.language))
                .map(|l| SharedString::from(l.name))
                .unwrap_or_else(|| SharedString::from(snap.language.clone()))
        };
        let this = cx.entity();
        let picker = Dropdown::new(current, 240.0, None).on_click(move |rect, _w, cx| {
            this.update(cx, |this, cx| this.open_language_menu(rect, cx));
        });
        col.child(row(tr("Language"), picker))
    }

    fn page_sharing(&self, t: &Tokens, _cx: &mut Context<Self>) -> Div {
        let mut col = div().w_full().flex_1().min_h(px(0.0)).flex().flex_col();
        col = col.child(Self::page_header(t, tr("Sharing")));
        col = col.child(row(tr("Your name in comments"), self.name_field.clone()));
        col.child(row(tr("Server for online sharing"), self.server_field.clone()))
    }

    /// A boolean row: label on the left, the shared On/Off segmented control on the right.
    fn toggle(&self, _key: &'static str, label: &'static str, on: bool, cmd: &'static str, cx: &mut Context<Self>) -> Div {
        let this = cx.entity();
        let control = Segmented::new(vec![SegItem::text(tr("On")), SegItem::text(tr("Off"))])
            .fixed_bar(92.0)
            .active(Some(if on { 0 } else { 1 }))
            .on_pick(move |i, _w, cx| {
                let on = i == 0;
                this.update(cx, |this, cx| this.set(cmd, json!({ "on": on }), cx));
            });
        row(label, control)
    }

    // ── Theme colours page ──────────────────────────────────────────────────

    fn page_theme(&self, snap: &Snap, t: &Tokens, window: &Window, cx: &mut Context<Self>) -> Div {
        let dark = snap.dark(window);
        let accent = Accent::from_str(&snap.accent);
        let table = &snap.table;
        let cols = table.palettes.len();

        let this = cx.entity();
        let add = push_button(tr("Add column"), true, move |_e, _w, cx| {
            this.update(cx, |this, cx| this.add_palette(cx));
        });
        let this = cx.entity();
        let import = push_button(tr("Import…"), false, move |_e, _w, cx| {
            this.update(cx, |this, cx| this.import_dialog(cx));
        });
        let this = cx.entity();
        let export = push_button(tr("Export…"), false, move |_e, _w, cx| {
            this.update(cx, |this, cx| this.export_dialog(cx));
        });

        let header = div()
            .w_full()
            .flex()
            .flex_row()
            .items_start()
            .justify_between()
            .gap(px(16.0))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(Self::page_header(t, tr("Theme colours")))
                    .child(
                        div()
                            .max_w(px(480.0))
                            .text_size(px(9.0))
                            .line_height(px(14.0))
                            .text_color(rgba(t.text_tertiary))
                            .child(SharedString::from(tr(
                                "The left column is fixed: one row per colour the interface uses. Each column to its right is a palette — add as many as you like. Right-click a column to make it the light theme, the dark theme, or neither; a column that is neither simply stays here.",
                            ))),
                    ),
            )
            .child(div().flex_none().flex().flex_row().items_center().gap(px(6.0)).child(import).child(export).child(add));

        // Which palette each mode uses, in one quiet line under the header.
        let name_in_use = |id: &Option<String>| table.palette(id.as_deref().unwrap_or("")).map(|p| p.name.clone()).unwrap_or_else(|| "—".to_string());
        let summary = format!("{}: {}     {}: {}", tr("Light"), name_in_use(&table.light), tr("Dark"), name_in_use(&table.dark));

        let mut root = div().w_full().flex_1().min_h(px(0.0)).flex().flex_col().child(header);
        root = root.child(
            div().w_full().pt(px(4.0)).pb(px(8.0)).text_size(px(9.0)).text_color(rgba(t.text_tertiary)).child(SharedString::from(summary)),
        );

        // ── the table: header and rows share one horizontal scroll ──
        let total_w = NAME_W + COL_W * cols as f32 + ADD_W;
        let mut head = div().h(px(HEAD_H)).w(px(total_w)).flex_none().flex().flex_row().child(
            div()
                .w(px(NAME_W))
                .h_full()
                .flex_none()
                .px(px(12.0))
                .flex()
                .items_center()
                .text_size(px(9.0))
                .text_color(rgba(t.text_secondary))
                .child(SharedString::from(tr("Colour"))),
        );

        for (i, palette) in table.palettes.iter().enumerate() {
            let assigned = palette.kind.as_str();
            let used = matches!(assigned, "light" | "dark");
            let name_el: AnyElement = if self.rename.as_ref().is_some_and(|r| r.palette == palette.id) {
                let input = self.rename.as_ref().map(|r| r.input.clone()).expect("rename input");
                div()
                    .w_full()
                    .h(px(22.0))
                    .rounded(px(4.0))
                    .bg(rgba(t.field))
                    .border_1()
                    .border_color(rgba(t.accent))
                    .px(px(4.0))
                    .child(input)
                    .into_any_element()
            } else {
                div()
                    .w_full()
                    .text_size(px(11.0))
                    .text_color(rgba(if used { t.text } else { t.text_secondary }))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .child(SharedString::from(palette.name.clone()))
                    .into_any_element()
            };
            let badge = match assigned {
                "light" => tr("Light"),
                "dark" => tr("Dark"),
                _ => tr("Unused"),
            };
            let this = cx.entity();
            let palette_for_menu = palette.clone();
            head = head.child(
                div()
                    .id(SharedString::from(format!("prefs-col-{i}")))
                    .w(px(COL_W))
                    .h_full()
                    .flex_none()
                    .px(px(10.0))
                    .py(px(5.0))
                    .flex()
                    .flex_col()
                    .justify_center()
                    .gap(px(3.0))
                    .cursor_pointer()
                    .when(used, |d| d.bg(rgba(t.selected_row)))
                    .when(!used, |d| d.hover(|s| s.bg(rgba(t.hover))))
                    .on_mouse_down(MouseButton::Right, move |e: &MouseDownEvent, _w, cx| {
                        let palette = palette_for_menu.clone();
                        this.update(cx, |this, cx| this.open_column_menu(&palette, e.position, cx));
                    })
                    .child(name_el)
                    .child(
                        div()
                            .h(px(14.0))
                            .px(px(5.0))
                            .rounded(px(3.0))
                            .flex()
                            .items_center()
                            .bg(rgba(if used { t.accent } else { t.field }))
                            .text_size(px(9.0))
                            .text_color(rgba(if used { t.accent_on } else { t.text_tertiary }))
                            .child(SharedString::from(badge)),
                    ),
            );
        }

        let this = cx.entity();
        head = head.child(div().w(px(ADD_W)).h_full().flex_none().flex().items_center().justify_center().child(
            IconButton::new(Icon::Plus)
                .size(22.0)
                .id("prefs-theme-add")
                .on_click(move |_e, _w, cx| this.update(cx, |this, cx| this.add_palette(cx))),
        ));

        let mut body_rows = div().w(px(total_w)).flex().flex_col().flex_none();
        for slot in THEME_SLOTS {
            let mut row_el = div().h(px(CELL_H)).w_full().flex().flex_row().items_center().child(
                div()
                    .w(px(NAME_W))
                    .h_full()
                    .flex_none()
                    .px(px(12.0))
                    .flex()
                    .items_center()
                    .text_size(px(11.0))
                    .text_color(rgba(t.text_secondary))
                    .child(SharedString::from(tr(slot.label))),
            );
            for (i, palette) in table.palettes.iter().enumerate() {
                let (color, explicit) = Self::cell_color(palette, slot.key, dark, accent);
                let hex = hex_of(color);
                let this = cx.entity();
                let (palette_id, slot_key) = (palette.id.clone(), slot.key.to_string());
                row_el = row_el.child(
                    div()
                        .id(SharedString::from(format!("prefs-cell-{i}-{}", slot.key)))
                        .w(px(COL_W))
                        .h_full()
                        .flex_none()
                        .px(px(10.0))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .cursor_pointer()
                        .rounded(px(4.0))
                        .hover(|s| s.bg(rgba(t.hover)))
                        .on_mouse_down(MouseButton::Left, move |e: &MouseDownEvent, w, cx| {
                            let (p, s) = (palette_id.clone(), slot_key.clone());
                            this.update(cx, |this, cx| this.open_picker(&p, &s, e.position, w, cx));
                        })
                        .child(
                            div()
                                .size(px(14.0))
                                .flex_none()
                                .rounded(px(3.0))
                                .bg(rgba(color))
                                .border_1()
                                .border_color(rgba(t.border_strong)),
                        )
                        .child(
                            div()
                                .text_size(px(11.0))
                                .text_color(rgba(if explicit { t.text } else { t.text_tertiary }))
                                .child(SharedString::from(hex)),
                        ),
                );
            }
            body_rows = body_rows.child(row_el);
        }

        let table_el = div()
            .w_full()
            .flex_1()
            .min_h(px(0.0))
            .rounded(px(8.0))
            .border_1()
            .border_color(rgba(t.border))
            .overflow_hidden()
            .child(
                div().id("prefs-theme-hscroll").size_full().overflow_x_scroll().track_scroll(&self.hscroll).child(
                    div().h_full().w(px(total_w)).flex_none().flex().flex_col().child(head).child(
                        div().h(px(1.0)).w_full().flex_none().bg(rgba(t.border)),
                    ).child(
                        div().id("prefs-theme-vscroll").flex_1().min_h(px(0.0)).w_full().overflow_y_scroll().track_scroll(&self.vscroll).child(body_rows),
                    ),
                ),
            );
        root.child(table_el)
    }

    // ── Popup layers ────────────────────────────────────────────────────────

    fn overlays(&mut self, window: &Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mut layers: Vec<AnyElement> = Vec::new();
        let vh = f32::from(window.viewport_size().height);
        let this = cx.entity();

        if let Some(popup) = &self.menu {
            let dismiss = {
                let this = this.clone();
                Rc::new(move |_w: &mut Window, cx: &mut App| {
                    this.update(cx, |this, cx| {
                        this.menu = None;
                        cx.notify();
                    });
                }) as Rc<dyn Fn(&mut Window, &mut App)>
            };
            layers.push(popup_backdrop(dismiss));
            let on_pick: menu_card::OnPick = {
                let this = this.clone();
                Rc::new(move |key: &str, _w: &mut Window, cx: &mut App| {
                    let key = key.to_string();
                    this.update(cx, |this, cx| this.pick_menu(&key, cx));
                })
            };
            let no_sub: menu_card::OnSub = Rc::new(|_i: usize, _w: &mut Window, _cx: &mut App| {});
            layers.push(menu_card::card(
                popup.left,
                popup.top,
                Width::Fit,
                28.0,
                &popup.items,
                None,
                on_pick,
                no_sub.clone(),
                no_sub,
                window,
                vh,
            ));
        }

        if let Some(state) = &self.color {
            let dismiss = {
                let this = this.clone();
                Rc::new(move |_w: &mut Window, cx: &mut App| {
                    this.update(cx, |this, cx| {
                        this.color = None;
                        cx.notify();
                    });
                }) as Rc<dyn Fn(&mut Window, &mut App)>
            };
            layers.push(popup_backdrop(dismiss));
            let on_pick = {
                let this = this.clone();
                Rc::new(move |color: Color32, _w: &mut Window, cx: &mut App| {
                    this.update(cx, |this, cx| this.pick_color(color, cx));
                }) as Rc<dyn Fn(Color32, &mut Window, &mut App)>
            };
            let close = {
                let this = this.clone();
                Rc::new(move |_w: &mut Window, cx: &mut App| {
                    this.update(cx, |this, cx| {
                        this.color = None;
                        cx.notify();
                    });
                }) as Rc<dyn Fn(&mut Window, &mut App)>
            };
            layers.push(crate::widgets::color_picker(state.origin, state.current, state.field.clone(), on_pick, close));
        }
        layers
    }
}

impl Render for PrefsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let snap = Snap::read(&self.canvas, cx);
        figcraft_i18n::set(&snap.language, crate::system_language().as_deref());
        let dark = snap.dark(window);
        let t = crate::theme::tokens_for(dark, Accent::from_str(&snap.accent), &snap.table);
        crate::widgets::set_tokens(t);

        // A rename ends itself: the inline field reports Ended once it has been focused and blurred
        // (a commit while typing-in-place).
        let mut rename_done = false;
        if let Some(rename) = &self.rename {
            let input = rename.input.clone();
            rename_done = input.update(cx, |f, cx| f.poll_active(window, cx)) == EditState::Ended;
        }
        if rename_done {
            self.rename = None;
        }

        let title = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .pl(px(6.0))
            .child(paint_icon(Icon::Settings, rgba(t.text_secondary), 14.0))
            .child(div().text_size(px(11.0)).text_color(rgba(t.text_secondary)).child(SharedString::from(tr("Preferences"))));

        let sidebar = self.sidebar(&t, cx);
        let body = self.page_body(&snap, &t, window, cx);
        let layers = self.overlays(window, cx);

        div()
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .bg(rgba(t.panel))
            .child(crate::title_bar::title_bar(title, false))
            .child(
                div().flex_1().min_h(px(0.0)).w_full().flex().flex_row().child(sidebar).child(
                    div().w(px(1.0)).h_full().flex_none().bg(rgba(t.border)),
                ).child(body),
            )
            .children(layers)
    }
}

// ============================================================================
// Opening the window
// ============================================================================

/// Open the Preferences window. Called from `App::defer` — `open_window` draws the new window at
/// once, and that first draw reads the `CanvasView`, so it cannot run inside a `CanvasView` update.
pub fn open(canvas: Entity<CanvasView>, cx: &mut App) -> Option<AnyWindowHandle> {
    let view = cx.new(|cx| PrefsView::new(canvas, cx));
    let bounds = Bounds::centered(None, size(px(WINDOW_W), px(WINDOW_H)), cx);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: Some(TitlebarOptions {
            title: Some(SharedString::from(tr("Preferences"))),
            appears_transparent: true,
            traffic_light_position: Some(point(px(9.0), px(9.0))),
        }),
        show: false,
        ..Default::default()
    };
    let handle: AnyWindowHandle = match cx.open_window(options, move |window, cx| {
        crate::a11y::install(window, cx);
        view.clone()
    }) {
        Ok(handle) => handle.into(),
        Err(e) => {
            eprintln!("prefs window: {e}");
            return None;
        }
    };
    let _ = handle.update(cx, |_, window, _| window.activate_window());
    Some(handle)
}

// ============================================================================
// Small shared pieces
// ============================================================================

/// Run an engine command from the Preferences window and keep the error, if any.
fn run_command(canvas: &Entity<CanvasView>, id: &str, params: Value, cx: &mut App) -> Option<String> {
    let canvas = canvas.clone();
    let mut err = None;
    let _ = canvas.update(cx, |canvas, cx| {
        err = canvas.run_from_other_window(id, params, cx);
    });
    err
}

/// Put a command's result on the status line (and repaint when it worked too).
fn report(status: &Entity<Status>, err: Option<String>, cx: &mut App) {
    let _ = status.update(cx, |status, cx| match err {
        Some(e) => status.show(e, true, cx),
        None => status.hold(cx),
    });
}

/// A label on the left and its control on the right.
fn row(label: &'static str, control: impl IntoElement) -> Div {
    let t = tokens();
    div()
        .h(px(ROW_H))
        .w_full()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(16.0))
        .child(div().text_size(px(11.0)).text_color(rgba(t.text)).child(SharedString::from(label)))
        .child(div().flex_none().flex().items_center().child(control))
}

/// A small flat button (the table's Import / Export / Add column).
fn push_button(label: &str, primary: bool, on_click: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static) -> AnyElement {
    let t = tokens();
    div()
        .id(SharedString::from(format!("prefs-btn-{label}")))
        .h(px(24.0))
        .flex_none()
        .px(px(10.0))
        .rounded(px(5.0))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .bg(rgba(if primary { t.accent } else { t.field }))
        .border_1()
        .border_color(rgba(if primary { t.accent } else { t.border_strong }))
        .text_size(px(11.0))
        .text_color(rgba(if primary { t.accent_on } else { t.text }))
        .hover(move |s| s.bg(rgba(if primary { t.accent_hover } else { t.hover })))
        .on_mouse_down(MouseButton::Left, on_click)
        .child(SharedString::from(label.to_string()))
        .into_any_element()
}

/// `#rrggbb`, or `#rrggbbaa` when the colour carries transparency.
fn hex_of(c: Color32) -> String {
    let [r, g, b, a] = c.0;
    if a == 255 { format!("#{r:02x}{g:02x}{b:02x}") } else { format!("#{r:02x}{g:02x}{b:02x}{a:02x}") }
}
