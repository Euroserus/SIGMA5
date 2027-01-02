//! Providers are the result sources behind SIGMA5's modules: each one
//! contributes items for a query and knows nothing about the UI. New features
//! are added by writing a provider, listing the module in [`MODULES`]
//! (which gives it an on/off switch in Settings), registering it in [`Registry`], and
//! adding an [`Action`] variant if they need new behaviour when activated.

pub mod apps;
pub mod commands;
pub mod n5;
pub mod web;

use crate::fuzzy::Query;
use crate::history::History;

/// A module that can be switched off on the Settings › Modules page.
pub struct ModuleInfo {
    pub id: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    /// Segoe Fluent Icons glyph.
    pub glyph: char,
}

pub const MODULES: &[ModuleInfo] = &[
    ModuleInfo {
        id: "apps",
        name: "Applications",
        description: "Search and open installed desktop and Store apps",
        glyph: '\u{E71D}',
    },
    ModuleInfo {
        id: "calculator",
        name: "Calculator",
        description: "Maths and unit conversions as you type; Enter copies the answer",
        glyph: '\u{E8EF}',
    },
    ModuleInfo {
        id: "clipboard",
        name: "Clipboard History",
        description: "Remembers what you copy; private content from password managers is skipped",
        glyph: '\u{E77F}',
    },
    ModuleInfo {
        id: "files",
        name: "File Search",
        description: "Fuzzy-find files and folders on every drive, OneDrive and Google Drive, plus recent files",
        glyph: '\u{E8B7}',
    },
    ModuleInfo {
        id: "storage",
        name: "Storage",
        description: "See what's filling each drive, and clear big files, caches and downloads in bulk",
        glyph: '\u{EDA2}',
    },
    ModuleInfo {
        id: "power",
        name: "System",
        description: "Power plans and modes, battery health, colour profiles for each screen, and what every program is using",
        glyph: '\u{E7F4}',
    },
    ModuleInfo {
        id: "colors",
        name: "Colour Picker",
        description: "Pick any colour on screen; type #hex, rgb() or hsl() to convert",
        glyph: '\u{E790}',
    },
    ModuleInfo {
        id: "web",
        name: "Web Search",
        description: "A Search Google row under your results; start with g (g beam deflection) to search straight away",
        glyph: '\u{E774}',
    },
    ModuleInfo {
        id: "n5",
        name: "N5",
        description: "Jump to an N5 project, leave it a message (n5 <project> <message>) and see what needs you; only shows if N5 is installed",
        glyph: '\u{E7C1}',
    },
    ModuleInfo {
        id: "topbar",
        name: "Top Bar",
        description: "Clock and system readings above the search box (choose them under Top Bar)",
        glyph: '\u{E9D9}',
    },
    ModuleInfo {
        id: "media",
        name: "Now Playing",
        description: "Spotify (or any player in Windows' media controls) in the top bar, with play, pause and skip",
        glyph: '\u{E8D6}',
    },
    ModuleInfo {
        id: "typing",
        name: "Typing Test",
        description: "Timed and word-count typing tests with WPM, accuracy and personal bests",
        glyph: '\u{E765}',
    },
    ModuleInfo {
        id: "solar",
        name: "Solar System",
        description: "Typing tests harvest material (one test an hour) to build planets around your own star",
        glyph: '\u{E706}',
    },
    ModuleInfo {
        id: "greek",
        name: "Greek Letters",
        description: "A hotkey that turns the letter you just typed Greek, SMath style (set it under Keyboard)",
        glyph: '\u{E8D2}',
    },
    ModuleInfo {
        id: "winget",
        name: "WinGet",
        description: "Search, install, upgrade and remove packages",
        glyph: '\u{E7B8}',
    },
    ModuleInfo {
        id: "fidget",
        name: "Fidget Mode",
        description: "Shake the launcher to dissolve its letters into orbiting pixels",
        glyph: '\u{E945}',
    },
    ModuleInfo {
        id: "commands",
        name: "SIGMA5 Commands",
        description: "Reload applications, open settings, quit",
        glyph: '\u{E945}',
    },
];

/// What a result row shows as its icon.
#[derive(Clone, Debug)]
pub enum Icon {
    /// Icon loaded from the shell for an installed app (keyed by app id).
    App(String),
    /// A Segoe Fluent Icons glyph drawn on an accent tile.
    Glyph(char),
    /// A square colour swatch (COLORREF).
    Swatch(u32),
    /// A character (e.g. a Greek letter) drawn on an accent tile.
    Char(char),
}

/// Built-in commands handled by the launcher itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    ReloadApps,
    OpenSettings,
    OpenDataFolder,
    Quit,
    WingetSearch,
    WingetInstalled,
    WingetUpgradable,
    WingetUpgradeAll,
    WingetExport,
    WingetImport,
    ClipboardHistory,
    ClearClipboard,
    CheckUpdates,
    SearchFiles,
    PickColor,
    ColorHistory,
    ClearColors,
    SuggestFeature,
    NowPlaying,
    MediaPlayPause,
    MediaNext,
    MediaPrevious,
    TypingTest,
    GreekLetters,
    SolarSystem,
    Storage,
    System,
}

/// What Enter does on a WinGet package.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WingetOp {
    Install,
    /// Installed package: Enter upgrades if an update exists, else uninstalls.
    Manage { has_update: bool },
    Upgrade,
    UpgradeAll,
}

/// What happens when a result is activated (Enter / click).
#[derive(Clone, Debug)]
pub enum Action {
    /// Launch an entry from the shell's Apps folder (Win32 or Store app).
    LaunchApp { id: String },
    Command(Command),
    Winget { op: WingetOp, id: String, name: String },
    /// A clipboard history entry (by id).
    Clip(u64),
    /// Download and install the available SIGMA5 update.
    Update,
    /// Open a file or folder (Shift+Enter shows it in Explorer).
    OpenFile { path: String, is_dir: bool },
    /// A picked colour (COLORREF): Enter copies HEX, Shift+Enter RGB.
    Color(u32),
    /// Copy this text to the clipboard.
    CopyText(String),
    /// Send a feature suggestion (opens a prefilled GitHub issue).
    Suggest(String),
    /// A Greek letter: Enter copies the small letter, Shift+Enter the capital.
    Greek { lower: char, upper: char },
    /// Open this https:// search URL in the browser.
    Web(String),
    /// Ask N5 (or the shell, for its folder and links) to open something; `dim` rows are greyed.
    N5 { op: crate::n5::Op, dim: bool },
}

impl Action {
    /// Label shown next to the Enter hint in the footer.
    pub fn verb(&self) -> &'static str {
        match self {
            Action::LaunchApp { .. } => "Open Application",
            Action::Command(_) => "Run Command",
            Action::Winget { op: WingetOp::Install, .. } => "Install",
            Action::Winget { op: WingetOp::Manage { has_update: false }, .. } => "Uninstall",
            Action::Winget { op: WingetOp::Upgrade | WingetOp::Manage { .. }, .. } => "Upgrade",
            Action::Winget { op: WingetOp::UpgradeAll, .. } => "Upgrade All",
            Action::Clip(_) => "Paste",
            Action::Update => "Update Now",
            Action::OpenFile { is_dir: false, .. } => "Open File",
            Action::OpenFile { is_dir: true, .. } => "Open Folder",
            Action::Color(_) => "Copy HEX",
            Action::CopyText(_) => "Copy",
            Action::Suggest(_) => "Send Suggestion",
            Action::Greek { .. } => "Copy",
            Action::Web(_) => "Search Google",
            Action::N5 { op, .. } => op.verb(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Item {
    /// Stable key used for history/ranking, e.g. "app:<id>".
    pub key: String,
    pub title: String,
    /// Dimmed text shown after the title (optional).
    pub subtitle: String,
    /// Right-aligned type label, e.g. "Application".
    pub accessory: String,
    pub icon: Icon,
    pub action: Action,
    pub score: i32,
}

pub struct SearchCtx<'a> {
    pub query: &'a Query,
    pub history: &'a History,
}

pub trait Provider {
    /// Matches a `ModuleInfo::id`.
    fn id(&self) -> &'static str;
    /// Section title used when browsing with an empty query.
    fn section(&self) -> &'static str;
    /// Append items matching `ctx.query`, with `score` set (higher is better).
    fn search(&self, ctx: &SearchCtx, out: &mut Vec<Item>);
    /// Append every item, in display order, for browsing with an empty query.
    fn browse(&self, out: &mut Vec<Item>);
    /// Rebuild an item from its history key (for the "Recent" section).
    fn lookup(&self, key: &str) -> Option<Item>;
}

/// A row in the result list.
#[derive(Clone)]
pub enum Row {
    Header(&'static str),
    Item(Item),
    /// The calculator's result card.
    Calc(Box<crate::calc::Calc>),
}

impl Row {
    /// Rows that can be selected and activated.
    pub fn selectable(&self) -> bool {
        !matches!(self, Row::Header(_))
    }
}

/// All providers, in the order their sections appear when browsing.
pub struct Registry {
    pub apps: apps::AppsProvider,
    pub n5: n5::N5Provider,
    pub commands: commands::CommandsProvider,
    pub winget: commands::CommandsProvider,
    pub clipboard: commands::CommandsProvider,
    pub files: commands::CommandsProvider,
    pub colors: commands::CommandsProvider,
    pub media: commands::CommandsProvider,
    pub typing: commands::CommandsProvider,
    pub greek: commands::CommandsProvider,
    pub solar: commands::CommandsProvider,
    pub storage: commands::CommandsProvider,
    pub system: commands::CommandsProvider,
    /// Module ids turned off in settings.
    pub disabled: Vec<String>,
}

impl Registry {
    pub fn new() -> Self {
        Self {
            apps: apps::AppsProvider::new(),
            n5: n5::N5Provider::default(),
            commands: commands::SIGMA5,
            winget: commands::WINGET,
            clipboard: commands::CLIPBOARD,
            files: commands::FILES,
            colors: commands::COLORS,
            media: commands::MEDIA,
            typing: commands::TYPING,
            greek: commands::GREEK,
            solar: commands::SOLAR,
            storage: commands::STORAGE,
            system: commands::SYSTEM,
            disabled: Vec::new(),
        }
    }

    fn enabled(&self) -> Vec<&dyn Provider> {
        let all: [&dyn Provider; 13] = [
            &self.apps, &self.n5, &self.files, &self.storage, &self.system, &self.colors, &self.clipboard, &self.media, &self.typing, &self.solar, &self.greek,
            &self.winget, &self.commands,
        ];
        all.into_iter().filter(|p| !self.disabled.iter().any(|d| d == p.id())).collect()
    }

    /// Builds the rows for a query. Empty query → Recent + browse sections.
    pub fn rows(&self, query: &Query, history: &History, recent_count: usize) -> Vec<Row> {
        let providers = self.enabled();
        let mut rows = Vec::new();
        if query.is_empty() {
            let mut recent_keys = Vec::new();
            let recent: Vec<Item> = history
                .top(recent_count * 2)
                .into_iter()
                .filter_map(|k| providers.iter().find_map(|p| p.lookup(&k)))
                .take(recent_count)
                .collect();
            if !recent.is_empty() {
                rows.push(Row::Header("Recent"));
                for it in recent {
                    recent_keys.push(it.key.clone());
                    rows.push(Row::Item(it));
                }
            }
            for p in &providers {
                let mut items = Vec::new();
                p.browse(&mut items);
                items.retain(|i| !recent_keys.contains(&i.key));
                if !items.is_empty() {
                    rows.push(Row::Header(p.section()));
                    rows.extend(items.into_iter().map(Row::Item));
                }
            }
        } else {
            let ctx = SearchCtx { query, history };
            let mut items = Vec::new();
            for p in &providers {
                p.search(&ctx, &mut items);
            }
            items.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.title.cmp(&b.title)));
            items.truncate(60);
            if !items.is_empty() {
                rows.push(Row::Header("Results"));
                rows.extend(items.into_iter().map(Row::Item));
            }
        }
        rows
    }
}
