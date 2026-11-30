use super::{Arc, BTreeMap, Deserialize, Document, NodeId, Serialize, Value, cmd, live, online, plugins};

/// The smallest and largest interface size, relative to the system's display scale (1.0 is the
/// system's own size).
pub const UI_SCALE_MIN: f64 = 0.75;

pub const UI_SCALE_MAX: f64 = 3.0;

/// `scale` kept between [`UI_SCALE_MIN`] and [`UI_SCALE_MAX`]; not a finite number: `None`.
/// The interface sizes Preferences offers, relative to the system's scale (the keys step through
/// them; `pref.uiScale` takes any size up to [`UI_SCALE_MAX`]).
pub const UI_SCALE_SIZES: [f64; 8] = [0.75, 0.9, 1.0, 1.1, 1.25, 1.5, 1.75, 2.0];

pub fn clamp_ui_scale(scale: f64) -> Option<f64> {
    scale.is_finite().then(|| scale.clamp(UI_SCALE_MIN, UI_SCALE_MAX))
}

/// Reads the saved interface size. Anything but a number reads as 1 (the system's size) and a
/// number out of range is clamped, so a settings file edited by hand never costs the other
/// preferences.
fn read_ui_scale<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<f64, D::Error> {
    Ok(Value::deserialize(d)?.as_f64().and_then(clamp_ui_scale).unwrap_or(1.0))
}

/// The Variables editor's layout, remembered between openings and restarts (the panel used to
/// reset its sizes every time it was closed). Widths are in points; the interface keeps them
/// within its own limits, so a hand-edited value never breaks the panel.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VariablesLayout {
    /// The collections sidebar shows.
    pub sidebar: bool,
    /// Its width, dragged by its edge.
    pub sidebar_w: f32,
    /// The collections list's share of the sidebar's body (0..1); the groups list takes the rest.
    pub sidebar_split: f32,
    /// The table's name column width.
    pub name_w: f32,
    /// A mode column's width when it was never dragged.
    pub mode_w: f32,
    /// Each mode column's dragged width, by mode id.
    pub mode_ws: BTreeMap<String, f32>,
    /// The floating panel's size and top-left (`None`: the default size, centred).
    pub size: Option<(f32, f32)>,
    pub pos: Option<(f32, f32)>,
}

impl Default for VariablesLayout {
    fn default() -> Self {
        // Mirrors the panel's own defaults (`SIDEBAR_W`, `NAME_W`, `MODE_W`, an even split).
        Self { sidebar: true, sidebar_w: 264.0, sidebar_split: 0.5, name_w: 240.0, mode_w: 200.0, mode_ws: BTreeMap::new(), size: None, pos: None }
    }
}

/// One column of the Preferences ▸ Theme colours table: a named palette over the table's **fixed**
/// colour slots (the slots are the interface's own; only the values differ per column).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ThemePalette {
    /// Stable id (`p1`, `p2`…); the light and dark choices name a palette by it.
    pub id: String,
    pub name: String,
    /// `"light"`, `"dark"` or `""` (kept in the table, not in use). Derived from
    /// [`ThemeTable::light`] / [`ThemeTable::dark`] by [`ThemeTable::normalize`]; kept in the file
    /// so an exported table reads on its own.
    pub kind: String,
    /// Slot key → `#rrggbb` / `#rrggbbaa`. A slot that is missing follows the built-in theme.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub colors: BTreeMap<String, String>,
}

/// The Theme colours table: fixed slots down the side, palettes across. At most one palette is the
/// light theme and one the dark theme; every other column is kept but unused.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ThemeTable {
    pub palettes: Vec<ThemePalette>,
    /// The palette the light theme uses (`None`: the built-in light theme).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub light: Option<String>,
    /// The palette the dark theme uses (`None`: the built-in dark theme).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dark: Option<String>,
}

/// The most palettes a table keeps (an imported file can't grow it without bound).
pub const MAX_THEME_PALETTES: usize = 256;

/// The most colours one palette keeps.
pub const MAX_THEME_COLORS: usize = 128;

/// A theme colour slot's key: lower-case letters, digits and `_`, at most 32 of them.
pub fn theme_slot_key(key: &str) -> bool {
    !key.is_empty() && key.len() <= 32 && key.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// A colour as the table stores it: `#rgb` is expanded, `#rrggbb` and `#rrggbbaa` are lower-cased;
/// anything else is not a colour.
pub fn theme_color(v: &str) -> Option<String> {
    let hex = v.trim().strip_prefix('#')?;
    if !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    match hex.len() {
        3 => {
            let b: Vec<char> = hex.chars().collect();
            Some(format!("#{0}{0}{1}{1}{2}{2}", b[0], b[1], b[2]).to_ascii_lowercase())
        }
        6 | 8 => Some(format!("#{hex}").to_ascii_lowercase()),
        _ => None,
    }
}

impl ThemeTable {
    pub fn palette(&self, id: &str) -> Option<&ThemePalette> {
        self.palettes.iter().find(|p| p.id == id)
    }

    pub fn index(&self, id: &str) -> Option<usize> {
        self.palettes.iter().position(|p| p.id == id)
    }

    /// The palette the light or dark theme uses, if one is assigned.
    pub fn in_use(&self, dark: bool) -> Option<&ThemePalette> {
        let id = if dark { self.dark.as_deref() } else { self.light.as_deref() }?;
        self.palette(id)
    }

    /// The next free palette id.
    pub fn next_id(&self) -> String {
        let mut n = 1usize;
        while self.palettes.iter().any(|p| p.id == format!("p{n}")) {
            n += 1;
        }
        format!("p{n}")
    }

    /// `base`, or `base 2`, `base 3`… when a palette already has that name.
    pub fn unique_name(&self, base: &str) -> String {
        if !self.palettes.iter().any(|p| p.name == base) {
            return base.to_string();
        }
        let mut n = 2usize;
        while self.palettes.iter().any(|p| p.name == format!("{base} {n}")) {
            n += 1;
        }
        format!("{base} {n}")
    }

    /// Set each palette's `kind` from the light and dark choices — the two choices are the model,
    /// `kind` only says what the file looks like.
    pub fn sync_kinds(&mut self) {
        for p in &mut self.palettes {
            p.kind = if self.light.as_deref() == Some(p.id.as_str()) {
                "light".into()
            } else if self.dark.as_deref() == Some(p.id.as_str()) {
                "dark".into()
            } else {
                String::new()
            };
        }
    }

    /// Make a table read from a file (or typed by hand into the settings file) safe to use: real
    /// ids, non-empty names, valid colours, and light/dark naming palettes that exist.
    pub fn normalize(&mut self) {
        if self.palettes.len() > MAX_THEME_PALETTES {
            self.palettes.truncate(MAX_THEME_PALETTES);
        }
        for (i, p) in self.palettes.iter_mut().enumerate() {
            p.name = p.name.trim().chars().filter(|c| !c.is_control()).take(48).collect();
            if p.name.is_empty() {
                p.name = format!("Palette {}", i + 1);
            }
            p.colors.retain(|k, v| theme_slot_key(k) && !v.trim().is_empty());
            if p.colors.len() > MAX_THEME_COLORS {
                let keep: Vec<_> = p.colors.keys().take(MAX_THEME_COLORS).cloned().collect();
                p.colors.retain(|k, _| keep.contains(k));
            }
            let colors = std::mem::take(&mut p.colors);
            p.colors = colors.into_iter().filter_map(|(k, v)| theme_color(&v).map(|c| (k, c))).collect();
        }
        let mut seen = std::collections::BTreeSet::new();
        let mut next = 1usize;
        for p in &mut self.palettes {
            if p.id.is_empty() || !seen.insert(p.id.clone()) {
                while seen.contains(&format!("p{next}")) {
                    next += 1;
                }
                p.id = format!("p{next}");
                seen.insert(p.id.clone());
                next += 1;
            }
        }
        let ids: std::collections::BTreeSet<String> = self.palettes.iter().map(|p| p.id.clone()).collect();
        self.light = self.light.take().filter(|id| ids.contains(id));
        self.dark = self.dark.take().filter(|id| ids.contains(id) && self.light.as_ref() != Some(id));
        self.sync_kinds();
    }
}

/// Reads the theme table and makes it usable at once, so a settings file edited by hand never
/// costs the other preferences (nor opens a table with broken ids).
fn read_theme_table<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<ThemeTable, D::Error> {
    let mut table = ThemeTable::deserialize(d)?;
    table.normalize();
    Ok(table)
}

/// App-wide preferences that commands read (nudge amounts, behaviours).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Prefs {
    pub nudge_small: f64,
    pub nudge_big: f64,
    pub keep_tool: bool,
    pub rename_duplicates: bool,
    pub highlight_on_hover: bool,
    pub number_keys_opacity: bool,
    pub show_dimensions: bool,
    /// A mouse wheel zooms the canvas about the pointer, and Cmd/Ctrl+wheel scrolls it (off: the
    /// other way round). Trackpads are unchanged.
    pub scroll_wheel_zoom: bool,
    /// Wheel zoom goes the other way: Cmd/Ctrl+wheel (and a plain mouse wheel with Scroll wheel
    /// zoom on) zooms out where it would zoom in. A trackpad pinch is unchanged.
    pub invert_zoom: bool,
    /// "system" by default; an explicit "light" or "dark" choice stays saved.
    pub theme: String,
    /// The brand accent colour: "blue", "green", "yellow" or "pink" (default "pink").
    pub accent: String,
    /// Preferences ▸ Theme colours: the fixed colour slots with one palette column per entry, and
    /// which palette is the light theme and which the dark theme (the others are kept unused).
    #[serde(deserialize_with = "read_theme_table")]
    pub theme_table: ThemeTable,
    /// The widths of the main window's left and right panels (the interface keeps them within its
    /// limits; other windows have their own while they are open).
    pub panel_widths: (f32, f32),
    /// The height asked for the main window's pages list, dragged at its lower edge (`None`: a
    /// share of the panel; the interface keeps it within its limits).
    pub pages_height: Option<f32>,
    /// The Variables editor's layout (sidebar width and visibility, the collections/groups split,
    /// the table's column widths, the floating panel's size and place).
    pub variables: VariablesLayout,
    /// The interface language: a language code ("en", "es", "pt-BR") or "system" (the OS or browser
    /// language). Languages without a catalog show English.
    pub language: String,
    /// The name comments are signed with (and whose comments count as yours).
    pub user_name: String,
    /// Reduce motion: the interface's own animations are off (the system's setting turns them off
    /// too). Prototype transitions still play.
    pub reduce_motion: bool,
    /// How large the whole interface is drawn, relative to the system's display scale: 1.0 is the
    /// system's own size, 1.25 a quarter larger (kept between [`UI_SCALE_MIN`] and
    /// [`UI_SCALE_MAX`]). The canvas zoom is separate.
    #[serde(deserialize_with = "read_ui_scale")]
    pub ui_scale: f64,
    /// Which graphics API draws the window: `"system"` (Monet picks what the system offers:
    /// Direct3D 12 or OpenGL on Windows, what the system offers elsewhere) or one API by name
    /// (`"dx12"`, `"vulkan"`, `"gl"`, `"metal"`). The desktop app reads it when its window opens,
    /// so a change takes effect on the next start; the browser has no API to choose.
    pub graphics_backend: String,
    /// Which renderer draws the canvas: `"auto"` (the GPU when the machine has a hardware adapter,
    /// the CPU otherwise — a software adapter such as WARP counts as no GPU), `"gpu"` (ask for the
    /// GPU; without one the canvas still draws, on the CPU, and Preferences says why) or `"cpu"`
    /// (force the CPU). Read by `figcraft-gpu` through `pref.renderBackend`; a frame that uses a
    /// feature the GPU path cannot draw faithfully falls back on its own, whatever this says.
    pub render_backend: String,
    /// Files that have a path are saved by themselves a few seconds after they change (the app's
    /// timer; off: only File ▸ Save writes them).
    pub auto_save: bool,
    /// The desktop app starts on the Home screen instead of in a new file.
    pub start_on_home: bool,
    /// `figcraft://` invite links open this app (`collab.registerLinks`); `None`: on for installed
    /// builds, off for development builds.
    pub invite_links: Option<bool>,
    /// Installed plugins (Plugins menu), in menu order.
    #[serde(serialize_with = "plugins::persisted")]
    pub plugins: Vec<plugins::InstalledPlugin>,
    /// Plugins' own settings (`setting_set`), by plugin id, then key: JSON values, capped per
    /// plugin.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub plugin_settings: BTreeMap<String, BTreeMap<String, Value>>,
    /// The plugin directory browsed last (`ws://host:port/`, never with a key).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plugin_directory: Option<String>,
    /// The server files are shared through online (Share ▸ Online, join codes; Publish to server
    /// suggests it too): `wss://host/`, never with a key. [`live::DEFAULT_SERVER`] unless the user
    /// chose another; empty: online sharing is off (saved as empty, so it stays off).
    pub publish_server: String,
    /// Recently opened or saved files, newest first (File ▸ Open recent; at most
    /// [`cmd::file::MAX_RECENT`]).
    pub recent_files: Vec<String>,
    /// The files you put on a server without its key, with their owner tokens (passwords: see
    /// [`online`]), most recently opened first, at most [`online::MAX_ONLINE_FILES`].
    #[serde(skip_serializing_if = "Vec::is_empty", deserialize_with = "online::read")]
    pub online_files: Vec<online::OnlineFile>,
    /// The Getting started tips on the home screen were closed (Help ▸ Getting started shows them
    /// again).
    pub getting_started_dismissed: bool,
    /// A prototype's Open link — to a website or to the mail app — that the viewer's own click,
    /// press, drag or key fired opens without first telling them that it leaves the prototype
    /// (the notice's "Don't show this again"; `proto.linkNotice` shows it again). A link a delay
    /// or the pointer passing over a layer fired still shows the notice (#1096).
    pub link_notice_skipped: bool,
    /// How each home screen section shows its files, by section id (`"recents"`): `"grid"` (cards
    /// with the picture each file carries) or `"list"` (a table). Missing: the grid.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub home_views: BTreeMap<String, String>,
    /// What the home screen's recent files are ordered by: `"modified"`, `"name"` or `"created"`.
    pub home_sort: String,
    /// Which way: `"desc"` (newest first, Z to A) or `"asc"`.
    pub home_order: String,
    /// The View menu's toggles turned on or off (rulers, pixel grid, snapping…), by command id:
    /// files opened or made later start with them. Missing: the toggle's default.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub view: BTreeMap<String, bool>,
    /// The board canvas's background grid (`board.grid`).
    #[serde(deserialize_with = "crate::board_grid::read")]
    pub board_grid: crate::board_grid::BoardGrid,
    /// Recently run actions (the Actions palette's Recents), newest first, at most
    /// [`MAX_RECENT_ACTIONS`]. Entries are `command:<id>`, `plugin:<plugin>/<command>` or
    /// `widget:<plugin>`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub recent_actions: Vec<String>,
    /// The team libraries you added (`library.add`) or checked (`library.check`), as hashes of
    /// their links (which carry tokens), newest first, at most
    /// [`MAX_TEAM_LIBRARIES`](crate::library_server::MAX_TEAM_LIBRARIES): only these are checked
    /// for updates by themselves. A file naming another one doesn't contact its server (#1097).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub team_libraries: Vec<String>,
}

/// Recently run actions kept for the Actions palette (newest first).
pub const MAX_RECENT_ACTIONS: usize = 5;

impl Default for Prefs {
    fn default() -> Self {
        Self {
            nudge_small: 1.0,
            nudge_big: 10.0,
            keep_tool: false,
            rename_duplicates: false,
            highlight_on_hover: true,
            number_keys_opacity: true,
            show_dimensions: true,
            scroll_wheel_zoom: false,
            invert_zoom: false,
            theme: "system".into(),
            accent: "pink".into(),
            theme_table: ThemeTable::default(),
            panel_widths: (240.0, 240.0),
            pages_height: None,
            variables: VariablesLayout::default(),
            // English unless the user picks another language in the preferences.
            language: "en".into(),
            user_name: cmd::comment::DEFAULT_AUTHOR.into(),
            reduce_motion: false,
            ui_scale: 1.0,
            graphics_backend: "system".into(),
            render_backend: "auto".into(),
            auto_save: false,
            start_on_home: false,
            invite_links: None,
            plugins: Vec::new(),
            plugin_settings: BTreeMap::new(),
            plugin_directory: None,
            publish_server: live::DEFAULT_SERVER.into(),
            recent_files: Vec::new(),
            online_files: Vec::new(),
            getting_started_dismissed: false,
            link_notice_skipped: false,
            home_views: BTreeMap::new(),
            home_sort: "modified".into(),
            home_order: "desc".into(),
            view: BTreeMap::new(),
            board_grid: Default::default(),
            recent_actions: Vec::new(),
            team_libraries: Vec::new(),
        }
    }
}

/// A request from a command to the UI (open a dialog or panel, show a message). Programmatic
/// callers ignore them.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct UiRequest {
    pub kind: String,
    pub data: Value,
}

/// What Edit ▸ Set default properties keeps: the properties new layers drawn with the tools take,
/// as Copy properties copies them (fills, strokes and their settings, effects, opacity, blend,
/// corners; for text also the font, size, line height and letter spacing). One set for shapes
/// (rectangles, ellipses, polygons and stars), set from any layer but text, and one for text.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DefaultProps {
    /// For new rectangles, ellipses, polygons and stars.
    pub shape: Option<Value>,
    /// For new text.
    pub text: Option<Value>,
}

/// Clipboard contents (internal; the UI mirrors to the system clipboard).
#[derive(Clone, Debug, Default)]
pub struct Clipboard {
    /// Copied subtrees: (root, nodes) in z-order.
    pub nodes: Vec<(NodeId, Vec<figcraft_doc::Node>)>,
    pub images: std::collections::BTreeMap<String, figcraft_doc::ImageData>,
    /// Copied properties (Copy properties / Paste properties).
    pub props: Option<Value>,
    /// A copied fill or stroke row (`fill.copy`, `stroke.copy`): whether it's a fill, and the paint.
    pub paint: Option<(bool, figcraft_color::Paint)>,
    /// The stroke settings (`weight`, alignment, sides…) copied with a stroke's paint.
    pub stroke: Option<figcraft_doc::StrokeProps>,
    /// The image data the copied paint names, carried so a paste into another file has it.
    pub paint_images: std::collections::BTreeMap<String, figcraft_doc::ImageData>,
    /// The file the copied paint came from: a pattern's node id only means anything there.
    pub paint_source_doc: u64,
    /// A copied effect row (`effect.copy`).
    pub effect: Option<figcraft_doc::Effect>,
    /// The page-space bounds of the copied selection.
    pub bounds: Option<figcraft_geom::Rect>,
    pub source_doc: u64,
    /// Copied component/set roots, excluding cuts and originals discarded by undo (ids are reused).
    pub copied_components: std::collections::BTreeSet<NodeId>,
    /// Monotonic generation of the copied layers (contents, images, bounds and source). A UI
    /// clipboard mirror records it, so a later programmatic copy that never touched the system
    /// clipboard is not mistaken for the user's own copy just because the text still matches.
    pub layers_generation: u64,
    /// The document copied from (pastes into other files follow its mains) and its file path.
    pub source: Option<Arc<Document>>,
    pub source_path: Option<String>,
}
