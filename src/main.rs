// SPDX-License-Identifier: GPL-3.0-only

use cosmic::surface;
use cosmic::widget::menu::action::MenuAction;
use cosmic::widget::menu::key_bind::KeyBind;
use cosmic::widget::segmented_button::{Entity, ReorderEvent};
use cosmic::{
    Application, ApplicationExt, Apply, Element, action,
    app::{Core, Settings, Task, context_drawer},
    cosmic_config::{self, CosmicConfigEntry},
    cosmic_theme, executor,
    font::Font,
    iced::{
        self, Alignment, Length, Limits, Subscription,
        advanced::graphics::text::font_system,
        clipboard, event,
        futures::{self, SinkExt},
        keyboard::{self, Modifiers},
        stream, window,
    },
    style,
    widget::{self, about::About, button, icon, segmented_button},
};
use cosmic_files::dialog::{
    Dialog, DialogChoice, DialogChoiceOption, DialogFilter, DialogFilterPattern, DialogKind,
    DialogMessage, DialogResult, DialogSettings,
};
use cosmic_text::{Cursor, Edit, Family, Selection, SwashCache, SyntaxSystem, ViMode};
use notify::{RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};
use std::hash::Hash;
#[cfg(all(unix, not(target_os = "redox")))]
use std::io::IsTerminal;
use std::{
    any::TypeId,
    collections::{HashMap, HashSet},
    env, fs, io,
    path::{self, Path, PathBuf},
    process,
    sync::{Mutex, OnceLock},
};
use tokio::time;
use unicode_segmentation::UnicodeSegmentation;

use config::{CONFIG_VERSION, Config, ConfigState};
mod config;

use encoding::{LineEnding, TextEncoding};
mod disk;
mod encoding;

use icon_cache::IconCache;
mod icon_cache;

use key_bind::key_binds;
mod key_bind;

use line_number::LineNumberCache;
mod line_number;

mod localize;

use self::menu::menu_bar;
mod menu;

use self::tab::{EditorTab, SaveError, Tab};
mod tab;

use self::text_box::text_box;
mod text_box;

static ICON_CACHE: OnceLock<Mutex<IconCache>> = OnceLock::new();
static LINE_NUMBER_CACHE: OnceLock<Mutex<LineNumberCache>> = OnceLock::new();
static SWASH_CACHE: OnceLock<Mutex<SwashCache>> = OnceLock::new();
static SYNTAX_SYSTEM: OnceLock<SyntaxSystem> = OnceLock::new();

pub fn icon_cache_get(name: &'static str, size: u16) -> icon::Icon {
    let mut icon_cache = ICON_CACHE.get().unwrap().lock().unwrap();
    icon_cache.get(name, size)
}

/// Creates monospace attributes for text rendering.
/// This centralizes the creation of monospace font attributes to avoid duplication.
pub fn monospace_attrs() -> cosmic_text::Attrs<'static> {
    cosmic_text::Attrs::new().family(Family::Monospace)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(all(unix, not(target_os = "redox")))]
    if std::io::stdin().is_terminal() {
        match fork::daemon(true, true) {
            Ok(fork::Fork::Child) => (),
            Ok(fork::Fork::Parent(_child_pid)) => process::exit(0),
            Err(err) => {
                eprintln!("failed to daemonize: {:?}", err);
                process::exit(1);
            }
        }
    }

    ICON_CACHE.get_or_init(|| Mutex::new(IconCache::new()));
    LINE_NUMBER_CACHE.get_or_init(|| Mutex::new(LineNumberCache::new()));
    SWASH_CACHE.get_or_init(|| Mutex::new(SwashCache::new()));
    SYNTAX_SYSTEM.get_or_init(|| {
        let lazy_theme_set = two_face::theme::LazyThemeSet::from(two_face::theme::extra());
        let mut theme_set = syntect::highlighting::ThemeSet::from(&lazy_theme_set);
        // Hardcoded WMDE themes (the COSMIC syntax colours under our names)
        for (theme_name, theme_data) in &[
            ("WMDE Dark", cosmic_syntax_theme::COSMIC_DARK_TM_THEME),
            ("WMDE Light", cosmic_syntax_theme::COSMIC_LIGHT_TM_THEME),
        ] {
            let mut cursor = io::Cursor::new(theme_data);
            match syntect::highlighting::ThemeSet::load_from_reader(&mut cursor) {
                Ok(mut theme) => {
                    // Use libcosmic theme for background and gutter
                    theme.settings.background = Some(syntect::highlighting::Color {
                        r: 0,
                        g: 0,
                        b: 0,
                        a: 0,
                    });
                    theme.settings.gutter = Some(syntect::highlighting::Color {
                        r: 0,
                        g: 0,
                        b: 0,
                        a: 0,
                    });
                    theme_set.themes.insert(theme_name.to_string(), theme);
                }
                Err(err) => {
                    eprintln!("failed to load {:?} syntax theme: {}", theme_name, err);
                }
            }
        }
        SyntaxSystem {
            //TODO: store newlines in buffer
            syntax_set: two_face::syntax::extra_no_newlines(),
            theme_set,
        }
    });

    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();

    localize::localize();

    let (config_handler, config) = match cosmic_config::Config::new(App::APP_ID, CONFIG_VERSION) {
        Ok(config_handler) => {
            let config = Config::get_entry(&config_handler).unwrap_or_else(|(errs, config)| {
                log::info!("errors loading config: {:?}", errs);
                config
            });
            (Some(config_handler), config)
        }
        Err(err) => {
            log::error!("failed to create config handler: {}", err);
            (None, Config::default())
        }
    };

    let (config_state_handler, config_state) =
        match cosmic_config::Config::new_state(App::APP_ID, CONFIG_VERSION) {
            Ok(config_state_handler) => {
                let config_state = ConfigState::get_entry(&config_state_handler).unwrap_or_else(
                    |(errs, config_state)| {
                        log::info!("errors loading config_state: {:?}", errs);
                        config_state
                    },
                );
                (Some(config_state_handler), config_state)
            }
            Err(err) => {
                log::error!("failed to create config_state handler: {}", err);
                (None, ConfigState::default())
            }
        };

    // WMDE: one notepad. Files given on the command line go to the window that is already
    // open, through D-Bus activation; `--new-window` (the desktop action and New window in
    // the menu) starts a window of its own instead. Paths are made absolute here because
    // the running instance has a different working directory.
    let mut new_window = false;
    let mut paths = Vec::new();
    for arg in env::args_os().skip(1) {
        if arg == "--new-window" {
            new_window = true;
            continue;
        }
        let path = PathBuf::from(arg);
        paths.push(path::absolute(&path).unwrap_or(path));
    }

    let mut settings = Settings::default();
    settings = settings.size_limits(Limits::NONE.min_width(360.0).min_height(180.0));
    settings = settings.exit_on_close(false);

    let flags = Flags {
        config_handler,
        config,
        config_state_handler,
        config_state,
        action: (!paths.is_empty()).then(|| OPEN_ACTION.to_string()),
        paths,
    };
    if new_window {
        cosmic::app::run::<App>(settings, flags)?;
    } else {
        cosmic::app::run_single_instance::<App>(settings, flags)?;
    }

    Ok(())
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
pub enum Action {
    Todo,
    NoOp,
    About,
    CloseFile,
    Copy,
    Cut,
    Find,
    FindAndReplace,
    NewFile,
    NewWindow,
    OpenFileDialog,
    OpenRecentFile(usize),
    Paste,
    Quit,
    Redo,
    ReopenWithEncoding(usize),
    RevertAllChanges,
    Save,
    SaveAsDialog,
    SelectAll,
    TabActivate0,
    TabActivate1,
    TabActivate2,
    TabActivate3,
    TabActivate4,
    TabActivate5,
    TabActivate6,
    TabActivate7,
    TabActivate8,
    TabNext,
    TabPrev,
    TabWidth(u16),
    ToggleAutoIndent,
    ToggleDocumentStatistics,
    ToggleHighlightCurrentLine,
    ToggleLineNumbers,
    ToggleSettingsPage,
    ToggleStatusBar,
    ToggleWordWrap,
    Undo,
    ZoomIn,
    ZoomOut,
    ZoomReset,
}

impl Action {
    fn message(&self, entity_opt: Option<Entity>) -> Message {
        match self {
            Self::Todo => Message::Todo,
            Self::NoOp => Message::NoOp,
            Self::About => Message::OpenAbout,
            Self::CloseFile => Message::CloseFile,
            Self::Copy => Message::Copy,
            Self::Cut => Message::Cut,
            Self::Find => Message::Find(Some(false)),
            Self::FindAndReplace => Message::Find(Some(true)),
            Self::NewFile => Message::NewFile,
            Self::NewWindow => Message::NewWindow,
            Self::OpenFileDialog => Message::OpenFileDialog,
            Self::OpenRecentFile(index) => Message::OpenRecentFile(*index),
            Self::Paste => Message::Paste,
            Self::Quit => Message::Quit,
            Self::Redo => Message::Redo,
            Self::ReopenWithEncoding(index) => {
                Message::ReopenWithEncoding(TextEncoding::ALL[*index])
            }
            Self::RevertAllChanges => Message::RevertAllChanges,
            Self::Save => Message::Save(entity_opt),
            Self::SaveAsDialog => Message::SaveAsDialog(entity_opt),
            Self::SelectAll => Message::SelectAll,
            Self::TabActivate0 => Message::TabActivateJump(0),
            Self::TabActivate1 => Message::TabActivateJump(1),
            Self::TabActivate2 => Message::TabActivateJump(2),
            Self::TabActivate3 => Message::TabActivateJump(3),
            Self::TabActivate4 => Message::TabActivateJump(4),
            Self::TabActivate5 => Message::TabActivateJump(5),
            Self::TabActivate6 => Message::TabActivateJump(6),
            Self::TabActivate7 => Message::TabActivateJump(7),
            Self::TabActivate8 => Message::TabActivateJump(8),
            Self::TabNext => Message::TabNext,
            Self::TabPrev => Message::TabPrev,
            Self::TabWidth(tab_width) => Message::TabWidth(*tab_width),
            Self::ToggleAutoIndent => Message::ToggleAutoIndent,
            Self::ToggleDocumentStatistics => {
                Message::ToggleContextPage(ContextPage::DocumentStatistics)
            }
            Self::ToggleHighlightCurrentLine => Message::ToggleHighlightCurrentLine,
            Self::ToggleLineNumbers => Message::ToggleLineNumbers,
            Self::ToggleSettingsPage => Message::ToggleContextPage(ContextPage::Settings),
            Self::ToggleStatusBar => Message::ToggleStatusBar,
            Self::ToggleWordWrap => Message::ToggleWordWrap,
            Self::Undo => Message::Undo,
            Self::ZoomIn => Message::ZoomIn,
            Self::ZoomOut => Message::ZoomOut,
            Self::ZoomReset => Message::ZoomReset,
        }
    }
}

impl MenuAction for Action {
    type Message = Message;
    fn message(&self) -> Message {
        self.message(None)
    }
}

// WMDE: the D-Bus activation action that hands files to the running notepad.
const OPEN_ACTION: &str = "open";

#[derive(Clone, Debug)]
pub struct Flags {
    config_handler: Option<cosmic_config::Config>,
    config: Config,
    config_state_handler: Option<cosmic_config::Config>,
    config_state: ConfigState,
    // WMDE: files from the command line, absolute, and the activation action that carries
    // them to a running instance.
    paths: Vec<PathBuf>,
    action: Option<String>,
}

impl cosmic::app::CosmicFlags for Flags {
    type SubCommand = String;
    type Args = Vec<String>;

    fn action(&self) -> Option<&String> {
        self.action.as_ref()
    }

    fn args(&self) -> Vec<&str> {
        self.paths
            .iter()
            .filter_map(|path| {
                let arg = path.to_str();
                if arg.is_none() {
                    log::warn!("cannot pass {:?} to the running notepad: not UTF-8", path);
                }
                arg
            })
            .collect()
    }
}

#[derive(Debug)]
pub struct WatcherWrapper {
    watcher_opt: Option<notify::RecommendedWatcher>,
}

impl Clone for WatcherWrapper {
    fn clone(&self) -> Self {
        Self { watcher_opt: None }
    }
}

impl PartialEq for WatcherWrapper {
    fn eq(&self, _other: &Self) -> bool {
        false
    }
}

#[allow(clippy::large_enum_variant)]
enum NewTab {
    Tab(EditorTab),
    Exists(Entity),
}

#[allow(dead_code)]
#[derive(Clone, Debug)]
pub enum Message {
    AutoScroll(Option<f32>),
    Config(Config),
    ConfigState(ConfigState),
    CloseFile,
    CloseWindow(window::Id),
    Copy,
    CursorMoved,
    Cut,
    DefaultFont(usize),
    DefaultFontSize(usize),
    ZoomIn,
    ZoomOut,
    ZoomReset,
    DefaultZoomStep(usize),
    DialogCancel,
    DialogMessage(DialogMessage),
    Find(Option<bool>),
    FindCaseSensitive(bool),
    FindFocused(bool),
    FindNext,
    FindPrevious,
    FindReplace,
    FindReplaceAll,
    FindReplaceValueChanged(String),
    FindSearchValueChanged(String),
    FindUseRegex(bool),
    FindWrapAround(bool),
    Focus(window::Id),
    Key(Modifiers, keyboard::key::Physical, keyboard::Key),
    LaunchUrl(String),
    Modifiers(Modifiers),
    NewFile,
    NewWindow,
    NoOp,
    /// WMDE: files that changed on disk, one message per burst of events.
    NotifyPaths(HashSet<PathBuf>),
    NotifyWatcher(WatcherWrapper),
    OpenAbout,
    OpenFile(PathBuf),
    OpenFileDialog,
    OpenFileResult(DialogResult),
    OpenRecentFile(usize),
    Paste,
    PasteValue(String),
    PromptSaveChanges(segmented_button::Entity),
    Quit,
    QuitForce,
    Redo,
    ReopenWithEncoding(TextEncoding),
    ReorderTab(ReorderEvent),
    RevertAllChanges,
    Save(Option<segmented_button::Entity>),
    SaveAll,
    SaveAsDialog(Option<segmented_button::Entity>),
    SaveAsResult(segmented_button::Entity, DialogResult),
    SaveAsUtf8(segmented_button::Entity, Option<SaveTarget>),
    /// WMDE: write U+FFFD where bytes did not decode.
    SaveLossy(segmented_button::Entity, Option<SaveTarget>),
    /// WMDE: write the tab over a file that changed on disk.
    SaveOverwrite(segmented_button::Entity),
    SetEncoding(TextEncoding),
    SetLineEnding(LineEnding),
    StatusPopup(Option<StatusPopup>),
    Scroll(f32),
    SelectAll,
    Surface(surface::Action<Message>),
    SystemThemeModeChange(cosmic_theme::ThemeMode),
    SyntaxTheme(usize, bool),
    TabActivate(segmented_button::Entity),
    TabActivateJump(usize),
    TabChanged(segmented_button::Entity),
    TabClose(segmented_button::Entity),
    TabCloseForce(segmented_button::Entity),
    TabContextAction(segmented_button::Entity, Action),
    TabContextMenu(segmented_button::Entity, bool),
    TabNext,
    TabPrev,
    TabSetCursor(segmented_button::Entity, Cursor),
    TabWidth(u16),
    Todo,
    ToggleAutoIndent,
    ToggleContextPage(ContextPage),
    ToggleHighlightCurrentLine,
    ToggleLineNumbers,
    ToggleStatusBar,
    ToggleWordWrap,
    Undo,
    VimBindings(bool),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ContextPage {
    DocumentStatistics,
    Settings,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum DialogPage {
    PromptSaveClose(segmented_button::Entity),
    PromptSaveQuit(Vec<segmented_button::Entity>),
    // WMDE: failures that upstream only logged.
    OpenFailed(PathBuf, String),
    SaveFailed(String),
    Unmappable(segmented_button::Entity, TextEncoding, Option<SaveTarget>),
    ChangedOnDisk(segmented_button::Entity),
    LossySave(segmented_button::Entity, Option<SaveTarget>),
}

/// WMDE: where Save as writes; a dialog that interrupts Save as keeps it to carry on.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SaveTarget {
    path: PathBuf,
    encoding: Option<TextEncoding>,
}

// WMDE: the id of the encoding chooser in the Save as dialog.
const ENCODING_CHOICE: &str = "encoding";

/// WMDE: the filters of the Open dialog, in the order `ConfigState::open_filter` indexes.
/// A glob is matched case-sensitively, hence both spellings of the extension; "All files"
/// needs its `*`, an empty pattern list would hide every file.
fn wmde_open_filters() -> Vec<DialogFilter> {
    let glob = |pattern: &str| DialogFilterPattern::Glob(pattern.to_string());
    vec![
        DialogFilter {
            label: fl!("filter-text-documents"),
            patterns: vec![glob("*.txt"), glob("*.TXT")],
        },
        DialogFilter {
            label: fl!("filter-all-files"),
            patterns: vec![glob("*")],
        },
    ]
}

/// WMDE: the folder the Open and Save as dialogs start in: the active document's, else the
/// one the last opened or saved file lives in, else Documents, else home. Never the working
/// directory - a GUI process inherits whatever launched it, and that gave /root.
fn wmde_dialog_dir(
    tab_path: Option<&Path>,
    recent: Option<&Path>,
    documents: Option<PathBuf>,
    home: Option<PathBuf>,
    is_dir: impl Fn(&Path) -> bool,
) -> Option<PathBuf> {
    [tab_path, recent]
        .into_iter()
        .flatten()
        .filter_map(Path::parent)
        .map(Path::to_path_buf)
        .chain(documents)
        .find(|dir| is_dir(dir))
        .or(home)
}

/// WMDE: the chooser open over a status bar item.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StatusPopup {
    Encoding,
    LineEnding,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Find {
    None,
    Find,
    FindAndReplace,
}

pub struct App {
    core: Core,
    about: About,
    tab_model: segmented_button::SingleSelectModel,
    config_handler: Option<cosmic_config::Config>,
    config: Config,
    config_state_handler: Option<cosmic_config::Config>,
    config_state: ConfigState,
    zoom_step_names: Vec<String>,
    zoom_steps: Vec<u16>,
    key_binds: HashMap<KeyBind, Action>,
    font_names: Vec<String>,
    font_size_names: Vec<String>,
    font_sizes: Vec<u16>,
    theme_names: Vec<String>,
    context_page: ContextPage,
    text_box_id: widget::Id,
    auto_scroll: Option<(f32, u32)>,
    dialog_opt: Option<Dialog<Message>>,
    dialog_page_opt: Option<DialogPage>,
    /// WMDE: a save prompt waiting under the dialog that saving it opened.
    pending_prompt: Option<DialogPage>,
    find_opt: Option<FindField>,
    find_replace_id: widget::Id,
    find_replace_value: String,
    find_search_id: widget::Id,
    find_search_value: String,
    watcher_opt: Option<(
        notify::RecommendedWatcher,
        HashSet<(PathBuf, RecursiveMode)>,
    )>,
    modifiers: Modifiers,
    status_popup: Option<StatusPopup>,
}

#[derive(Debug, Clone, Copy)]
struct FindField {
    replace: bool,
    has_focus: bool,
}

impl App {
    pub fn active_tab(&self) -> Option<&Tab> {
        self.tab_model.active_data()
    }

    pub fn active_tab_mut(&mut self) -> Option<&mut Tab> {
        self.tab_model.active_data_mut()
    }

    pub fn open_tab(&mut self, path_opt: Option<PathBuf>) -> Option<segmented_button::Entity> {
        match self.new_tab(path_opt)? {
            NewTab::Exists(entity) => Some(entity),
            NewTab::Tab(tab) => {
                let entity = self
                    .tab_model
                    .insert()
                    .text(tab.title())
                    .icon(tab.icon(16))
                    .data::<Tab>(Tab::Editor(tab))
                    .closable()
                    .activate()
                    .id();
                self.update_watcher();
                Some(entity)
            }
        }
    }

    /// WMDE: opens `path` the way the Open dialog does - into the active tab when that is an
    /// untouched new document, otherwise into a new tab; a file that is open already is
    /// switched to.
    fn open_path(&mut self, path: PathBuf) {
        match self.active_tab() {
            Some(Tab::Editor(tab))
                if tab.path_opt.is_none() && !tab.editor.lock().unwrap().changed() =>
            {
                self.replace_tab(path, self.tab_model.active());
            }
            _ => {
                self.open_tab(Some(path));
            }
        }
    }

    /// WMDE: see [`wmde_dialog_dir`].
    fn wmde_dialog_dir(&self) -> Option<PathBuf> {
        let tab_path = match self.active_tab() {
            Some(Tab::Editor(tab)) => tab.path_opt.as_deref(),
            None => None,
        };
        wmde_dialog_dir(
            tab_path,
            self.config_state.recent_files.front().map(PathBuf::as_path),
            dirs::document_dir(),
            dirs::home_dir(),
            Path::is_dir,
        )
    }

    /// Replace existing tab, `entity`, with contents loaded from `path`
    pub fn replace_tab(
        &mut self,
        path: PathBuf,
        entity: Entity,
    ) -> Option<segmented_button::Entity> {
        match self.new_tab(Some(path))? {
            NewTab::Exists(existing) => {
                // Swap to existing tab and remove tab keyed by `entity`
                self.tab_model.remove(entity);
                self.update_watcher();
                Some(existing)
            }
            NewTab::Tab(tab) => {
                // Replace existing tab in place
                self.tab_model.text_set(entity, tab.title());
                self.tab_model.icon_set(entity, tab.icon(16));
                self.tab_model.data_set::<Tab>(entity, Tab::Editor(tab));
                self.tab_model.activate(entity);
                self.update_watcher();
                Some(entity)
            }
        }
    }

    fn new_tab(&mut self, path_opt: Option<PathBuf>) -> Option<NewTab> {
        match path_opt {
            Some(path) => {
                let canonical = match fs::canonicalize(&path) {
                    Ok(ok) => ok,
                    Err(err) => match path::absolute(&path) {
                        Ok(ok) => ok,
                        Err(_) => {
                            log::error!("failed to canonicalize {:?}: {}", path, err);
                            return None;
                        }
                    },
                };

                //TODO: allow files to be open multiple times
                let mut activate_opt = None;
                for entity in self.tab_model.iter() {
                    if let Some(Tab::Editor(tab)) = self.tab_model.data::<Tab>(entity)
                        && tab.path_opt.as_ref() == Some(&canonical)
                    {
                        activate_opt = Some(entity);
                        break;
                    }
                }
                if let Some(entity) = activate_opt {
                    self.tab_model.activate(entity);
                    return Some(NewTab::Exists(entity));
                }

                let mut tab = EditorTab::new(&self.config);
                // WMDE: a file that cannot be read says so instead of opening as an empty
                // untitled tab, and does not go into the recent files.
                if let Err(err) = tab.open(canonical.clone()) {
                    self.dialog_page_opt = Some(DialogPage::OpenFailed(canonical, err.to_string()));
                    return None;
                }
                self.add_to_recents(&canonical);
                Some(NewTab::Tab(tab))
            }
            None => Some(NewTab::Tab(EditorTab::new(&self.config))),
        }
    }

    fn save_tab(&mut self, entity: segmented_button::Entity) -> bool {
        self.save_tab_to(entity, None)
    }

    /// WMDE: saves the tab - to `target` for Save as - and keeps its title, icon, the
    /// watched folders and the recent files in step. A failure or a question opens a
    /// dialog instead of being only logged, and the tab stays modified and on its file.
    fn save_tab_to(
        &mut self,
        entity: segmented_button::Entity,
        target: Option<SaveTarget>,
    ) -> bool {
        let Some(Tab::Editor(tab)) = self.tab_model.data_mut::<Tab>(entity) else {
            return false;
        };
        let result = match &target {
            Some(target) => tab.save_as(target.path.clone(), target.encoding),
            None => tab.save(),
        };
        match result {
            Ok(()) => {
                if target.is_some()
                    && let Some(path) = &tab.path_opt
                    && let Ok(canonical) = fs::canonicalize(path)
                {
                    // Keep the canonical path, as an opened file has, so that opening it
                    // again finds this tab.
                    tab.path_opt = Some(canonical);
                }
                let title = tab.title();
                let icon = target.is_some().then(|| tab.icon(16));
                let path_opt = tab.path_opt.clone();
                self.tab_model.text_set(entity, title);
                if let Some(icon) = icon {
                    self.tab_model.icon_set(entity, icon);
                    self.update_watcher();
                }
                if let Some(path) = path_opt
                    && let Ok(canonical) = fs::canonicalize(&path)
                {
                    self.add_to_recents(&canonical);
                }
                true
            }
            Err(SaveError::Unmappable(encoding)) => {
                self.show_dialog(DialogPage::Unmappable(entity, encoding, target));
                false
            }
            Err(SaveError::LossyBytes) => {
                self.show_dialog(DialogPage::LossySave(entity, target));
                false
            }
            Err(SaveError::ChangedOnDisk) => {
                self.show_dialog(DialogPage::ChangedOnDisk(entity));
                false
            }
            Err(err) => {
                self.show_dialog(DialogPage::SaveFailed(err.to_string()));
                false
            }
        }
    }

    /// WMDE: opens `page`. A save prompt it replaces waits until `page` is answered, so
    /// closing a tab or quitting goes on once the save went through.
    fn show_dialog(&mut self, page: DialogPage) {
        if let Some(prompt @ (DialogPage::PromptSaveClose(_) | DialogPage::PromptSaveQuit(_))) =
            self.dialog_page_opt.take()
        {
            self.pending_prompt = Some(prompt);
        }
        self.dialog_page_opt = Some(page);
    }

    /// WMDE: closes the open dialog, bringing back a save prompt that waited under it.
    fn close_dialog(&mut self) {
        self.dialog_page_opt = self.pending_prompt.take();
    }

    /// WMDE: after a dialog answered for an interrupted save: saves the tab again, to
    /// `target` when Save as was interrupted.
    fn save_again(
        &mut self,
        entity: segmented_button::Entity,
        target: Option<SaveTarget>,
    ) -> Task<Message> {
        match target {
            Some(target) => {
                if !self.save_tab_to(entity, Some(target)) {
                    return Task::none();
                }
                Task::batch([self.update_tab(), self.update_dialogs()])
            }
            None => self.update(Message::Save(Some(entity))),
        }
    }

    fn add_to_recents(&mut self, canonical: &PathBuf) {
        self.config_state.recent_files.retain(|x| x != canonical);
        self.config_state
            .recent_files
            .push_front(canonical.to_path_buf());
        self.config_state.recent_files.truncate(10);
        self.save_config_state();
    }

    fn update_config(&mut self) -> Task<Message> {
        // WMDE: the settings application may have rebound a key.
        self.key_binds = key_binds(&self.config.shortcuts_custom);
        //TODO: provide iterator over data
        let entities: Vec<_> = self.tab_model.iter().collect();
        for entity in entities {
            if let Some(Tab::Editor(tab)) = self.tab_model.data_mut::<Tab>(entity) {
                tab.set_config(&self.config);
            }
        }
        Task::none()
    }

    fn update_render_active_tab_zoom(&mut self, zoom_message: Message) -> Task<Message> {
        if let Some(Tab::Editor(tab)) = self.active_tab_mut() {
            let current_zoom_adj = tab.zoom_adj();
            match zoom_message {
                Message::ZoomIn => tab.set_zoom_adj(current_zoom_adj.saturating_add(1)),
                Message::ZoomOut => tab.set_zoom_adj(current_zoom_adj.saturating_sub(1)),
                _ => {}
            }
            let entities: Vec<_> = self.tab_model.iter().collect();
            for entity in entities {
                if self.tab_model.is_active(entity)
                    && let Some(Tab::Editor(tab)) = self.tab_model.data_mut::<Tab>(entity)
                {
                    tab.set_config(&self.config);
                }
            }
        }
        Task::none()
    }

    fn reset_tabs_zoom(&mut self) {
        let entities: Vec<_> = self.tab_model.iter().collect();
        for entity in entities {
            if let Some(Tab::Editor(tab)) = self.tab_model.data_mut::<Tab>(entity) {
                tab.set_zoom_adj(0);
            }
        }
    }

    fn save_config_state(&mut self) {
        if let Some(ref config_state_handler) = self.config_state_handler
            && let Err(err) = self.config_state.write_entry(config_state_handler)
        {
            log::error!("failed to save config_state: {}", err);
        }
    }

    fn update_dialogs(&mut self) -> Task<Message> {
        match self.dialog_page_opt {
            Some(DialogPage::PromptSaveClose(entity)) => {
                if let Some(Tab::Editor(tab)) = self.tab_model.data::<Tab>(entity) {
                    if !tab.changed() {
                        // Tab has been saved, close it (which also closes this dialog)
                        return self.update(Message::TabCloseForce(entity));
                    }
                } else {
                    // Tab no longer found, close dialog
                    self.dialog_page_opt = None;
                }
            }
            Some(DialogPage::PromptSaveQuit(ref _entities)) => {
                let mut unsaved = Vec::new();
                for entity in self.tab_model.iter() {
                    if let Some(Tab::Editor(tab)) = self.tab_model.data::<Tab>(entity)
                        && tab.changed()
                    {
                        unsaved.push(entity);
                    }
                }
                if unsaved.is_empty() {
                    // All tabs have been saved, we can exit
                    return self.update(Message::QuitForce);
                } else {
                    // Update dialog
                    self.dialog_page_opt = Some(DialogPage::PromptSaveQuit(unsaved));
                }
            }
            Some(
                DialogPage::OpenFailed(..)
                | DialogPage::SaveFailed(..)
                | DialogPage::Unmappable(..)
                | DialogPage::ChangedOnDisk(..)
                | DialogPage::LossySave(..),
            )
            | None => {}
        }
        Task::none()
    }

    /// WMDE: the main button of the open dialog, which Enter presses.
    fn dialog_primary(&self) -> Option<Message> {
        match self.dialog_page_opt.as_ref()? {
            DialogPage::PromptSaveClose(entity) => Some(Message::Save(Some(*entity))),
            DialogPage::PromptSaveQuit(entities) => {
                // Save all is offered only when every listed tab has a path.
                let can_save_all =
                    entities
                        .iter()
                        .all(|entity| match self.tab_model.data::<Tab>(*entity) {
                            Some(Tab::Editor(tab)) => tab.path_opt.is_some(),
                            None => true,
                        });
                can_save_all.then_some(Message::SaveAll)
            }
            DialogPage::OpenFailed(..) | DialogPage::SaveFailed(..) => Some(Message::DialogCancel),
            DialogPage::Unmappable(entity, _, target) => {
                Some(Message::SaveAsUtf8(*entity, target.clone()))
            }
            DialogPage::ChangedOnDisk(entity) => Some(Message::SaveOverwrite(*entity)),
            DialogPage::LossySave(entity, target) => {
                Some(Message::SaveLossy(*entity, target.clone()))
            }
        }
    }

    fn update_focus(&self) -> Task<Message> {
        if self.core.window.show_context {
            Task::none()
        } else if self.find_opt.is_some_and(
            |FindField {
                 replace: _,
                 has_focus,
             }| has_focus,
        ) {
            widget::text_input::focus(self.find_search_id.clone())
        } else {
            widget::text_input::focus(self.text_box_id.clone())
        }
    }

    // Call this any time the tab changes
    pub fn update_tab(&mut self) -> Task<Message> {
        let title = match self.active_tab() {
            Some(tab) => {
                let Tab::Editor(inner) = tab;
                // Force redraw on tab switches
                inner.editor.lock().unwrap().set_redraw(true);
                tab.title()
            }
            None => "No Open File".to_string(),
        };

        let window_title = format!("{title} - {}", fl!("cosmic-text-editor"));
        Task::batch([
            if let Some(window_id) = self.core.main_window_id() {
                self.set_window_title(window_title, window_id)
            } else {
                Task::none()
            },
            self.update_focus(),
        ])
    }

    fn update_watcher(&mut self) {
        if let Some((mut watcher, old_paths)) = self.watcher_opt.take() {
            let mut new_paths = HashSet::new();

            // WMDE: watch the folder, not the file. A file replaced through rename - by
            // Save here, by most editors, by git - keeps being followed, and so does one
            // that does not exist yet.
            for entity in self.tab_model.iter() {
                if let Some(Tab::Editor(tab)) = self.tab_model.data::<Tab>(entity)
                    && let Some(dir) = tab.path_opt.as_deref().and_then(Path::parent)
                {
                    new_paths.insert((dir.to_path_buf(), RecursiveMode::NonRecursive));
                }
            }

            // Unwatch paths no longer used
            for path_mode in old_paths.iter() {
                if !new_paths.contains(path_mode) {
                    let (path, _) = path_mode;
                    match watcher.unwatch(path) {
                        Ok(()) => {
                            log::debug!("unwatching {:?}", path);
                        }
                        Err(err) => {
                            log::debug!("failed to unwatch {:?}: {}", path, err);
                        }
                    }
                }
            }

            // Watch new paths
            for path_mode in new_paths.iter() {
                if !old_paths.contains(path_mode) {
                    let (path, mode) = path_mode;
                    match watcher.watch(path, *mode) {
                        Ok(()) => {
                            log::debug!("watching {:?} {:?}", path, mode);
                        }
                        Err(err) => {
                            log::debug!("failed to watch {:?} {:?}: {}", path, mode, err);
                        }
                    }
                }
            }

            self.watcher_opt = Some((watcher, new_paths));
        }
    }

    fn document_statistics(&self) -> Element<'_, Message> {
        //TODO: calculate in the background
        let mut character_count = 0;
        let mut character_count_no_spaces = 0;
        let mut line_count = 0;
        let mut word_count = 0;

        if let Some(Tab::Editor(tab)) = self.active_tab() {
            let editor = tab.editor.lock().unwrap();
            editor.with_buffer(|buffer| {
                line_count = buffer.lines.len();
                for line in buffer.lines.iter() {
                    let text = line.text();
                    let mut last_whitespace = true;

                    // Count graphemes instead of Unicode scalar values for accurate character count
                    for grapheme in text.graphemes(true) {
                        character_count += 1;
                        let is_whitespace = grapheme.chars().all(|c| c.is_whitespace());
                        if !is_whitespace {
                            character_count_no_spaces += 1;
                            if last_whitespace {
                                word_count += 1;
                            }
                        }
                        last_whitespace = is_whitespace;
                    }
                }
            });
        }

        widget::settings::view_column(vec![
            widget::settings::section()
                .add(
                    widget::settings::item::builder(fl!("word-count"))
                        .control(widget::text(word_count.to_string())),
                )
                .add(
                    widget::settings::item::builder(fl!("character-count"))
                        .control(widget::text(character_count.to_string())),
                )
                .add(
                    widget::settings::item::builder(fl!("character-count-no-spaces"))
                        .control(widget::text(character_count_no_spaces.to_string())),
                )
                .add(
                    widget::settings::item::builder(fl!("line-count"))
                        .control(widget::text(line_count.to_string())),
                )
                .into(),
        ])
        .into()
    }

    /// WMDE: Win11-style status bar at the bottom of the body, edge to edge like the one in
    /// Files: the cursor position, then the line ending and the encoding, each of which
    /// opens a chooser above it.
    fn status_bar(&self) -> Option<Element<'_, Message>> {
        if !self.config.status_bar {
            return None;
        }
        let Some(Tab::Editor(tab)) = self.active_tab() else {
            return None;
        };
        let cosmic_theme::Spacing {
            space_xxxs,
            space_xxs,
            space_xs,
            space_s,
            ..
        } = cosmic::theme::spacing();

        let (line, column) = {
            let editor = tab.editor.lock().unwrap();
            let cursor = editor.cursor();
            // The cursor index is a byte offset; people count characters.
            let column = editor.with_buffer(|buffer| {
                buffer
                    .lines
                    .get(cursor.line)
                    .and_then(|line| line.text().get(..cursor.index))
                    .map_or(0, |text| text.chars().count())
            });
            (cursor.line + 1, column + 1)
        };

        let item = |label: String, popup: StatusPopup, content: Element<'static, Message>| {
            let open = self.status_popup == Some(popup);
            let button = button::custom(widget::text::caption(label))
                .padding([0, space_xxs])
                // WMDE: neutral text, as the status bar reads in Notepad; the text button
                // style would paint it in the accent colour.
                .class(style::Button::MenuItem)
                .on_press(Message::StatusPopup((!open).then_some(popup)));
            if open {
                widget::popover(button)
                    .position(widget::popover::Position::Top)
                    .on_close(Message::StatusPopup(None))
                    .popup(content)
                    .into()
            } else {
                Element::from(button)
            }
        };
        let separator = || {
            widget::container(widget::divider::vertical::default())
                .height(Length::Fixed(12.0))
                .into()
        };

        let line_ending = item(
            line_ending_label(tab.line_ending),
            StatusPopup::LineEnding,
            status_menu(vec![(
                None,
                LineEnding::ALL
                    .iter()
                    .map(|ending| {
                        (
                            line_ending_label(*ending),
                            *ending == tab.line_ending,
                            Some(Message::SetLineEnding(*ending)),
                        )
                    })
                    .collect(),
            )]),
        );
        let has_path = tab.path_opt.is_some();
        let encoding = item(
            tab.encoding.name().to_string(),
            StatusPopup::Encoding,
            status_menu(vec![
                (
                    Some(fl!("reopen-with-encoding")),
                    TextEncoding::ALL
                        .iter()
                        .map(|encoding| {
                            (
                                encoding.name().to_string(),
                                false,
                                has_path.then_some(Message::ReopenWithEncoding(*encoding)),
                            )
                        })
                        .collect(),
                ),
                (
                    Some(fl!("save-with-encoding")),
                    TextEncoding::ALL
                        .iter()
                        .map(|encoding| {
                            (
                                encoding.name().to_string(),
                                *encoding == tab.encoding,
                                Some(Message::SetEncoding(*encoding)),
                            )
                        })
                        .collect(),
                ),
            ]),
        );

        let row = widget::row::with_children(vec![
            widget::space::horizontal().into(),
            widget::text::caption(fl!("status-position", line = line, column = column)).into(),
            separator(),
            line_ending,
            separator(),
            encoding,
        ])
        .align_y(Alignment::Center)
        .spacing(space_xs)
        .padding([space_xxxs, space_s]);

        Some(
            widget::column::with_children(vec![
                widget::divider::horizontal::default().into(),
                row.into(),
            ])
            .into(),
        )
    }

    fn settings(&self) -> Element<'_, Message> {
        let dark_selected = self
            .theme_names
            .iter()
            .position(|theme_name| theme_name == &self.config.syntax_theme_dark);
        let light_selected = self
            .theme_names
            .iter()
            .position(|theme_name| theme_name == &self.config.syntax_theme_light);
        let font_selected = {
            let mut font_system = font_system().write().unwrap();
            let current_font_name = font_system.raw().db().family_name(&Family::Monospace);
            self.font_names
                .iter()
                .position(|font_name| font_name == current_font_name)
        };
        let font_size_selected = self
            .font_sizes
            .iter()
            .position(|font_size| font_size == &self.config.font_size);
        let zoom_step_selected = self
            .zoom_steps
            .iter()
            .position(|zoom_step| zoom_step == &self.config.font_size_zoom_step_mul_100);
        widget::settings::view_column(vec![
            widget::settings::section()
                .title(fl!("appearance"))
                .add(
                    widget::settings::item::builder(fl!("syntax-dark")).control(widget::dropdown(
                        &self.theme_names,
                        dark_selected,
                        move |index| Message::SyntaxTheme(index, true),
                    )),
                )
                .add(
                    widget::settings::item::builder(fl!("syntax-light")).control(widget::dropdown(
                        &self.theme_names,
                        light_selected,
                        move |index| Message::SyntaxTheme(index, false),
                    )),
                )
                .add(
                    widget::settings::item::builder(fl!("default-font")).control(widget::dropdown(
                        &self.font_names,
                        font_selected,
                        Message::DefaultFont,
                    )),
                )
                .add(
                    widget::settings::item::builder(fl!("default-font-size")).control(
                        widget::dropdown(&self.font_size_names, font_size_selected, |index| {
                            Message::DefaultFontSize(index)
                        }),
                    ),
                )
                .add(
                    widget::settings::item::builder(fl!("default-zoom-step")).control(
                        widget::dropdown(&self.zoom_step_names, zoom_step_selected, |index| {
                            Message::DefaultZoomStep(index)
                        }),
                    ),
                )
                .into(),
            widget::settings::section()
                .title(fl!("keyboard-shortcuts"))
                .add(
                    widget::settings::item::builder(fl!("enable-vim-bindings"))
                        .toggler(self.config.vim_bindings, Message::VimBindings),
                )
                .into(),
        ])
        .into()
    }
}

// WMDE: how the status bar and its chooser name a line ending - the platform first, the
// way Notepad shows it.
fn line_ending_label(ending: LineEnding) -> String {
    match ending {
        LineEnding::Lf => format!("Unix ({})", ending.name()),
        LineEnding::CrLf => format!("Windows ({})", ending.name()),
    }
}

// WMDE: a section of a status bar chooser: an optional heading, then items as label,
// checked, and the message to send (none shows the item disabled).
type StatusMenuSection = (Option<String>, Vec<(String, bool, Option<Message>)>);

// WMDE: a chooser over a status bar item, with a check mark on the current item.
fn status_menu(sections: Vec<StatusMenuSection>) -> Element<'static, Message> {
    let cosmic_theme::Spacing {
        space_xxxs,
        space_xxs,
        space_xs,
        ..
    } = cosmic::theme::spacing();
    let mut column = widget::column::with_capacity(sections.len() * 8);
    for (i, (heading, items)) in sections.into_iter().enumerate() {
        if i > 0 {
            column = column.push(
                widget::container(widget::divider::horizontal::default()).padding([space_xxs, 0]),
            );
        }
        if let Some(heading) = heading {
            column = column.push(
                widget::container(widget::text::caption_heading(heading))
                    .padding([space_xxxs, space_xs]),
            );
        }
        for (label, checked, message) in items {
            let mark: Element<'static, Message> = if checked {
                icon_cache_get("object-select-symbolic", 16).into()
            } else {
                widget::space::horizontal()
                    .width(Length::Fixed(16.0))
                    .into()
            };
            column = column.push(
                button::custom(
                    widget::row::with_children(vec![mark, widget::text::body(label).into()])
                        .align_y(Alignment::Center)
                        .spacing(space_xs),
                )
                .padding([space_xxxs, space_xs])
                .width(Length::Fill)
                .class(style::Button::MenuItem)
                .on_press_maybe(message),
            );
        }
    }
    widget::container(column.width(Length::Fixed(220.0)))
        .padding(space_xxs)
        .class(style::Container::Dropdown)
        .into()
}

// WMDE: 16px icon plus 8px of padding on each side. The title-bar strip reserves exactly this
// much for the button, so keep the two in step.
const WMDE_NEW_TAB_BUTTON_WIDTH: f32 = 32.0;

// WMDE: the new-document button right after the tabs in the title bar.
fn wmde_new_tab_button<'a>() -> Element<'a, Message> {
    // WMDE: the only unlabelled button in the title strip, so it carries a tooltip. Below,
    // not above: the strip is the top edge of the window and there is no room over it.
    widget::tooltip(
        button::custom(icon_cache_get("list-add-symbolic", 16))
            .on_press(Message::NewFile)
            .padding(8)
            .class(style::Button::Icon),
        widget::text::body(fl!("new-file")),
        widget::tooltip::Position::Bottom,
    )
    .into()
}

// WMDE: Win11-style tabs, the same as wmde-term's title-bar strip - the active tab uses the
// menu-row color so it connects to the strip below it, rounded only on top, no accent
// underline, neutral text. Without focus the tabs take the muted tone the rest of the title
// bar dims to; the hovered tab stays bright.
fn wmde_tab_style(focused: bool) -> style::SegmentedButton {
    use cosmic::widget::segmented_button::{Appearance, ItemAppearance, ItemStatusAppearance};
    style::SegmentedButton::Custom(Box::new(move |theme| {
        let cosmic = theme.cosmic();
        let rad = cosmic.corner_radii.radius_s;
        let top_round = iced::border::Radius::from([rad[0], rad[1], 0.0, 0.0]);
        let body = cosmic::widget::header_strip_color(theme);
        let on = iced::Color::from(cosmic.background(theme.transparent).on);
        let ink = if focused {
            on
        } else {
            cosmic::widget::header_unfocused_color(theme)
        };
        // WMDE: nudge the fill towards the text colour - lighter in a dark theme, darker in a
        // light one. A translucent copy of the fill would have made the ACTIVE tab look weaker
        // under the cursor, because libcosmic draws the hover appearance instead of the active
        // one for whichever tab is hovered, active or not. The hover step is 0.20, the same
        // nominal strength every other list in WMDE hovers with.
        let toward_ink = |t: f32| iced::Color {
            r: body.r + (on.r - body.r) * t,
            g: body.g + (on.g - body.g) * t,
            b: body.b + (on.b - body.b) * t,
            a: 1.0,
        };
        let item = |radius| ItemAppearance {
            border: iced::Border {
                radius,
                ..Default::default()
            },
        };
        let active = ItemStatusAppearance {
            background: Some(iced::Background::Color(body)),
            first: item(top_round),
            middle: item(top_round),
            last: item(top_round),
            text_color: ink,
        };
        Appearance {
            background: None,
            border: iced::Border::default(),
            // WMDE: the active tab is read by merging into the menu row painted the same
            // colour, so an underline would only draw a line across that seam.
            active_width: 0.0,
            active,
            inactive: ItemStatusAppearance {
                background: None,
                // WMDE: dim the same ink rather than switch to component.on, which is DARKER
                // than background.on in the light palette and inverted the emphasis there.
                text_color: if focused {
                    iced::Color { a: 0.65, ..on }
                } else {
                    ink
                },
                ..active
            },
            hover: ItemStatusAppearance {
                background: Some(iced::Background::Color(toward_ink(0.20))),
                text_color: on,
                ..active
            },
            pressed: ItemStatusAppearance {
                background: Some(iced::Background::Color(toward_ink(0.26))),
                text_color: on,
                ..active
            },
        }
    }))
}

/// Implement [`cosmic::Application`] to integrate with WMDE.
impl Application for App {
    /// Default async executor to use with the app.
    type Executor = executor::Default;

    /// Argument received [`cosmic::Application::new`].
    type Flags = Flags;

    /// Message type specific to our [`App`].
    type Message = Message;

    /// The unique application ID to supply to the window manager.
    const APP_ID: &'static str = "fun.wmde.Edit";

    fn core(&self) -> &Core {
        &self.core
    }

    fn core_mut(&mut self) -> &mut Core {
        &mut self.core
    }

    /// Creates the application, and optionally emits command on initialize.
    fn init(mut core: Core, flags: Self::Flags) -> (Self, Task<Self::Message>) {
        core.window.context_is_overlay = false;
        // WMDE: the tabs variant of the title bar, like Files and Terminal; the menu sits on
        // the strip below it (see `view`).
        core.window.title_bar = cosmic::app::TitleBar::Tabs;
        // WMDE: edge-to-edge body, so the menu strip spans the whole window width.
        core.window.content_container = false;

        // Update font name from config
        {
            let mut font_system = font_system().write().unwrap();
            font_system
                .raw()
                .db_mut()
                .set_monospace_family(&flags.config.font_name);
        }

        let font_names = {
            let mut font_names = Vec::new();
            let mut font_system = font_system().write().unwrap();
            for face in font_system.raw().db().faces() {
                if face.monospaced {
                    //TODO: get localized name if possible
                    let font_name = face
                        .families
                        .first()
                        .map_or_else(|| face.post_script_name.to_string(), |x| x.0.to_string());
                    if !font_names.contains(&font_name) {
                        font_names.push(font_name);
                    }
                }
            }
            font_names.sort();
            font_names
        };

        let mut font_size_names = Vec::new();
        let mut font_sizes = Vec::new();
        for font_size in 4..=32 {
            font_size_names.push(format!("{}px", font_size));
            font_sizes.push(font_size);
        }

        let mut theme_names =
            Vec::with_capacity(SYNTAX_SYSTEM.get().unwrap().theme_set.themes.len());
        for theme_name in SYNTAX_SYSTEM.get().unwrap().theme_set.themes.keys() {
            theme_names.push(theme_name.to_string());
        }

        let mut zoom_step_names = Vec::new();
        let mut zoom_steps = Vec::new();
        for zoom_step in [25, 50, 75, 100, 150, 200] {
            zoom_step_names.push(format!("{}px", f32::from(zoom_step) / 100.0));
            zoom_steps.push(zoom_step);
        }

        let about = About::default()
            .name(fl!("cosmic-text-editor"))
            .icon(icon::from_name(Self::APP_ID))
            .version(env!("CARGO_PKG_VERSION"))
            .author("WMDE")
            .comments(fl!("comment"))
            .license("GPL-3.0-only")
            .license_url("https://spdx.org/licenses/GPL-3.0-only")
            .developers([("System76", "info@system76.com")])
            .links([
                (fl!("repository"), "https://github.com/Lin-WMDE/wmde-edit"),
                (
                    fl!("support"),
                    "https://github.com/Lin-WMDE/wmde-edit/issues",
                ),
            ]);

        let key_binds = key_binds(&flags.config.shortcuts_custom);

        let mut app = App {
            core,
            about,
            tab_model: segmented_button::Model::builder().build(),
            config_handler: flags.config_handler,
            config: flags.config,
            config_state_handler: flags.config_state_handler,
            config_state: flags.config_state,
            key_binds,
            zoom_step_names,
            zoom_steps,
            font_names,
            font_size_names,
            font_sizes,
            theme_names,
            context_page: ContextPage::Settings,
            text_box_id: widget::Id::unique(),
            auto_scroll: None,
            dialog_opt: None,
            dialog_page_opt: None,
            pending_prompt: None,
            find_opt: None,
            find_replace_id: widget::Id::unique(),
            find_replace_value: String::new(),
            find_search_id: widget::Id::unique(),
            find_search_value: String::new(),
            watcher_opt: None,
            modifiers: Modifiers::empty(),
            status_popup: None,
        };

        for path in flags.paths {
            if path.is_dir() {
                // WMDE: no projects in the notepad; a folder argument opens nothing.
                log::warn!(
                    "ignoring folder argument {:?}: folders are not opened",
                    path
                );
            } else {
                app.open_tab(Some(path));
            }
        }

        // Open an empty file if no arguments provided
        if app.tab_model.iter().next().is_none() {
            app.open_tab(None);
        }

        //TODO: try update_config here? It breaks loading system theme by default
        let command = app.update_tab();
        (app, command)
    }

    /// WMDE: another launch of the notepad handed over its files, or none.
    fn dbus_activation(&mut self, msg: cosmic::dbus_activation::Message) -> Task<Message> {
        use cosmic::dbus_activation::Details;
        match msg.msg {
            Details::Activate => {
                // Launched without files: a fresh document, unless one is already in front.
                let blank = matches!(
                    self.active_tab(),
                    Some(Tab::Editor(tab))
                        if tab.path_opt.is_none() && !tab.editor.lock().unwrap().changed()
                );
                if !blank {
                    self.open_tab(None);
                }
            }
            Details::Open { url } => {
                for url in url {
                    match url.to_file_path() {
                        Ok(path) => self.open_path(path),
                        Err(()) => log::warn!("cannot open {}: not a local file", url),
                    }
                }
            }
            Details::ActivateAction { action, args } => {
                if action == OPEN_ACTION {
                    for arg in args {
                        self.open_path(PathBuf::from(arg));
                    }
                } else {
                    log::warn!("unknown activation action {:?}", action);
                }
            }
        }
        let mut tasks = vec![self.update_tab()];
        // libcosmic only unminimizes the window; the token raises and focuses it.
        if let Some(token) = msg.activation_token {
            tasks.push(cosmic::task::message(cosmic::Action::Cosmic(
                cosmic::app::Action::Activate(token),
            )));
        }
        Task::batch(tasks)
    }

    fn on_app_exit(&mut self) -> Option<Message> {
        Some(Message::Quit)
    }

    fn on_context_drawer(&mut self) -> Task<Message> {
        // Focus correct widget
        self.update_focus()
    }

    //TODO: currently the first escape unfocuses, and the second calls this function
    fn on_escape(&mut self) -> Task<Message> {
        if self.dialog_page_opt.is_some() {
            // WMDE: Escape is the dialog's Cancel.
            return self.update(Message::DialogCancel);
        } else if self.status_popup.is_some() {
            // WMDE: close a status bar chooser first
            self.status_popup = None;
        } else if self.core.window.show_context {
            // Close context drawer if open
            self.core.window.show_context = false;
        } else if self.find_opt.is_some() {
            // Close find if open
            self.find_opt = None;
        }

        // Focus correct widget
        self.update_focus()
    }

    fn dialog(&self) -> Option<Element<'_, Self::Message>> {
        // WMDE: Enter runs `dialog_primary`; keep it the primary action below.
        let dialog = self.dialog_page_opt.as_ref()?;

        let cosmic_theme::Spacing { space_xxs, .. } = self.core().system_theme().cosmic().spacing;

        match dialog {
            DialogPage::PromptSaveClose(entity) => {
                let save_button =
                    widget::button::suggested(fl!("save")).on_press(Message::Save(Some(*entity)));
                let discard_button = widget::button::destructive(fl!("discard"))
                    .on_press(Message::TabCloseForce(*entity));
                let cancel_button =
                    widget::button::text(fl!("cancel")).on_press(Message::DialogCancel);
                let dialog = widget::dialog()
                    .title(fl!("prompt-save-changes-title"))
                    .body(fl!("prompt-unsaved-changes"))
                    .icon(icon::from_name("dialog-warning-symbolic").size(64))
                    .primary_action(save_button)
                    .secondary_action(discard_button)
                    .tertiary_action(cancel_button);
                Some(dialog.into())
            }
            DialogPage::PromptSaveQuit(entities) => {
                let mut can_save_all = true;
                let mut column = widget::column::with_capacity(entities.len()).spacing(space_xxs);
                for entity in entities.iter() {
                    if let Some(Tab::Editor(tab)) = self.tab_model.data::<Tab>(*entity) {
                        let mut row = widget::row::with_capacity(3).align_y(Alignment::Center);
                        row = row.push(widget::text(tab.title()));
                        row = row.push(widget::space::horizontal());
                        if let Some(_path) = &tab.path_opt {
                            row = row.push(
                                widget::button::standard(fl!("save"))
                                    .on_press(Message::Save(Some(*entity))),
                            );
                            //TODO row = row.push(widget::text(format!("{}", path.display())));
                        } else {
                            row = row.push(
                                widget::button::standard(fl!("save-as"))
                                    .on_press(Message::SaveAsDialog(Some(*entity))),
                            );
                            can_save_all = false;
                        }

                        column = column.push(row);
                    }
                }

                let mut save_button = widget::button::suggested(fl!("save-all"));
                if can_save_all {
                    save_button = save_button.on_press(Message::SaveAll);
                }
                let discard_button =
                    widget::button::destructive(fl!("discard")).on_press(Message::QuitForce);
                let cancel_button =
                    widget::button::text(fl!("cancel")).on_press(Message::DialogCancel);
                let dialog = widget::dialog()
                    .title(fl!("prompt-save-changes-title"))
                    .body(fl!("prompt-unsaved-changes"))
                    .icon(icon::from_name("dialog-warning-symbolic").size(64))
                    .control(column)
                    .primary_action(save_button)
                    .secondary_action(discard_button)
                    .tertiary_action(cancel_button);

                Some(dialog.into())
            }
            DialogPage::OpenFailed(path, message) => Some(
                widget::dialog()
                    .title(fl!("open-failed"))
                    .body(format!("{}\n\n{}", path.display(), message))
                    .icon(icon::from_name("dialog-error-symbolic").size(64))
                    .primary_action(
                        widget::button::suggested(fl!("ok")).on_press(Message::DialogCancel),
                    )
                    .into(),
            ),
            DialogPage::SaveFailed(message) => Some(
                widget::dialog()
                    .title(fl!("save-failed"))
                    .body(message.clone())
                    .icon(icon::from_name("dialog-error-symbolic").size(64))
                    .primary_action(
                        widget::button::suggested(fl!("ok")).on_press(Message::DialogCancel),
                    )
                    .into(),
            ),
            DialogPage::Unmappable(entity, encoding, target) => Some(
                widget::dialog()
                    .title(fl!("save-failed"))
                    .body(fl!("unmappable-characters", encoding = encoding.name()))
                    .icon(icon::from_name("dialog-warning-symbolic").size(64))
                    .primary_action(
                        widget::button::suggested(fl!("save-as-utf8"))
                            .on_press(Message::SaveAsUtf8(*entity, target.clone())),
                    )
                    .secondary_action(
                        widget::button::text(fl!("cancel")).on_press(Message::DialogCancel),
                    )
                    .into(),
            ),
            DialogPage::ChangedOnDisk(entity) => Some(
                widget::dialog()
                    .title(fl!("changed-on-disk-title"))
                    .body(fl!("changed-on-disk"))
                    .icon(icon::from_name("dialog-warning-symbolic").size(64))
                    .primary_action(
                        widget::button::destructive(fl!("overwrite"))
                            .on_press(Message::SaveOverwrite(*entity)),
                    )
                    .secondary_action(
                        widget::button::text(fl!("cancel")).on_press(Message::DialogCancel),
                    )
                    .into(),
            ),
            DialogPage::LossySave(entity, target) => Some(
                widget::dialog()
                    .title(fl!("lossy-save-title"))
                    .body(fl!("lossy-save"))
                    .icon(icon::from_name("dialog-warning-symbolic").size(64))
                    .primary_action(
                        widget::button::suggested(fl!("save"))
                            .on_press(Message::SaveLossy(*entity, target.clone())),
                    )
                    .secondary_action(
                        widget::button::text(fl!("cancel")).on_press(Message::DialogCancel),
                    )
                    .into(),
            ),
        }
    }

    fn update(&mut self, message: Message) -> Task<Message> {
        // Helper for updating config values efficiently
        macro_rules! config_set {
            ($name: ident, $value: expr) => {
                match &self.config_handler {
                    Some(config_handler) => {
                        if let Err(err) =
                            paste::paste! { self.config.[<set_ $name>](config_handler, $value) }
                        {
                            log::warn!("failed to save config {:?}: {}", stringify!($name), err);
                        }
                    }
                    None => {
                        self.config.$name = $value;
                        log::warn!(
                            "failed to save config {:?}: no config handler",
                            stringify!($name)
                        );
                    }
                }
            };
        }
        match message {
            Message::AutoScroll(auto_scroll) => {
                self.auto_scroll = auto_scroll.map(|new| {
                    (
                        new,
                        self.auto_scroll
                            .map(|old| old.1.wrapping_add(1))
                            .unwrap_or_default(),
                    )
                });
            }
            Message::Config(config) => {
                if config != self.config {
                    log::info!("update config");
                    //TODO: update syntax theme by clearing tabs, only if needed
                    self.config = config;
                    return self.update_config();
                }
            }
            Message::ConfigState(config_state) => {
                if config_state != self.config_state {
                    log::info!("update config state");
                    self.config_state = config_state;
                }
            }
            Message::CloseFile => {
                return self.update(Message::TabClose(self.tab_model.active()));
            }
            Message::CloseWindow(window_id) => {
                if Some(window_id) == self.core.main_window_id() {
                    return self.update(Message::Quit);
                }
            }
            Message::Copy => {
                if let Some(Tab::Editor(tab)) = self.active_tab() {
                    let editor = tab.editor.lock().unwrap();
                    let selection_opt = editor.copy_selection();
                    if let Some(selection) = selection_opt {
                        return clipboard::write(selection);
                    }
                }
            }
            Message::CursorMoved => {
                // Nothing to do: the view is rebuilt and the status bar reads the cursor.
            }
            Message::Cut => {
                if let Some(Tab::Editor(tab)) = self.active_tab() {
                    let selection_opt = {
                        let mut editor = tab.editor.lock().unwrap();
                        let selection_opt = editor.copy_selection();
                        editor.start_change();
                        editor.delete_selection();
                        editor.finish_change();
                        selection_opt
                    };
                    if let Some(selection) = selection_opt {
                        return Task::batch([
                            clipboard::write(selection),
                            self.update(Message::TabChanged(self.tab_model.active())),
                        ]);
                    }
                }
            }
            Message::DefaultFont(index) => {
                match self.font_names.get(index) {
                    Some(font_name) => {
                        if font_name != &self.config.font_name {
                            // Update font name from config
                            {
                                let mut font_system = font_system().write().unwrap();
                                font_system.raw().db_mut().set_monospace_family(font_name);
                            }

                            // Reset line number cache
                            {
                                let mut line_number_cache =
                                    LINE_NUMBER_CACHE.get().unwrap().lock().unwrap();
                                line_number_cache.clear();
                            }

                            // This does a complete reset of shaping data!
                            let entities: Vec<_> = self.tab_model.iter().collect();
                            for entity in entities {
                                if let Some(Tab::Editor(tab)) =
                                    self.tab_model.data_mut::<Tab>(entity)
                                {
                                    let mut editor = tab.editor.lock().unwrap();
                                    editor.with_buffer_mut(|buffer| {
                                        for line in buffer.lines.iter_mut() {
                                            line.reset();
                                        }
                                    });
                                }
                            }

                            config_set!(font_name, font_name.to_string());
                            return self.update_config();
                        }
                    }
                    None => {
                        log::warn!("failed to find font with index {}", index);
                    }
                }
            }
            Message::DefaultFontSize(index) => match self.font_sizes.get(index) {
                Some(font_size) => {
                    config_set!(font_size, *font_size);
                    self.reset_tabs_zoom();
                    return self.update_config();
                }
                None => {
                    log::warn!("failed to find font with index {}", index);
                }
            },
            Message::ZoomIn => {
                return self.update_render_active_tab_zoom(message);
            }
            Message::ZoomOut => {
                return self.update_render_active_tab_zoom(message);
            }
            Message::ZoomReset => {
                self.reset_tabs_zoom();
                return self.update_config();
            }
            Message::DefaultZoomStep(index) => match self.zoom_steps.get(index) {
                Some(zoom_step) => {
                    config_set!(font_size_zoom_step_mul_100, *zoom_step);
                    self.reset_tabs_zoom(); // reset zoom
                    return self.update_config();
                }
                None => {
                    log::warn!("failed to find zoom step with index {}", index);
                }
            },

            Message::DialogCancel => {
                self.close_dialog();
            }
            Message::DialogMessage(dialog_message) => {
                if let Some(dialog) = &mut self.dialog_opt {
                    return dialog.update(dialog_message);
                }
            }
            Message::Find(find_opt) => {
                let mut selection_opt: Option<String> = None;
                if let Some(Tab::Editor(tab)) = self.active_tab() {
                    let editor = tab.editor.lock().unwrap();
                    selection_opt = editor.copy_selection();
                }

                if let Some(selection) = selection_opt {
                    let trimmed_selection = selection.trim_matches(['\r', '\n']);

                    // only change the value if the selection is on one line
                    if !trimmed_selection.is_empty() && !trimmed_selection.contains('\n') {
                        self.find_search_value = trimmed_selection.to_string();
                    }
                }

                self.find_opt = find_opt.map(|f| FindField {
                    replace: f,
                    has_focus: true,
                });

                // Focus correct input
                return self.update_focus();
            }
            Message::FindCaseSensitive(find_case_sensitive) => {
                config_set!(find_case_sensitive, find_case_sensitive);
                return self.update_config();
            }
            Message::FindNext => {
                if !self.find_search_value.is_empty()
                    && let Some(Tab::Editor(tab)) = self.active_tab()
                {
                    //TODO: do not compile find regex on every search?
                    match self.config.find_regex(&self.find_search_value) {
                        Ok(regex) => {
                            tab.search(&regex, true, self.config.find_wrap_around);
                        }
                        Err(err) => {
                            //TODO: put regex error in find box
                            log::warn!(
                                "failed to compile regex {:?}: {}",
                                self.find_search_value,
                                err
                            );
                        }
                    }
                }

                // Focus correct input
                return self.update_focus();
            }
            Message::FindPrevious => {
                if !self.find_search_value.is_empty()
                    && let Some(Tab::Editor(tab)) = self.active_tab()
                {
                    //TODO: do not compile find regex on every search?
                    match self.config.find_regex(&self.find_search_value) {
                        Ok(regex) => {
                            tab.search(&regex, false, self.config.find_wrap_around);
                        }
                        Err(err) => {
                            //TODO: put regex error in find box
                            log::warn!(
                                "failed to compile regex {:?}: {}",
                                self.find_search_value,
                                err
                            );
                        }
                    }
                }

                // Focus correct input
                return self.update_focus();
            }
            Message::FindReplace => {
                if !self.find_search_value.is_empty()
                    && let Some(Tab::Editor(tab)) = self.active_tab()
                {
                    //TODO: do not compile find regex on every search?
                    match self.config.find_regex(&self.find_search_value) {
                        Ok(regex) => {
                            //TODO: support captures
                            tab.replace(
                                &regex,
                                &self.find_replace_value,
                                self.config.find_wrap_around,
                            );
                            return self.update(Message::TabChanged(self.tab_model.active()));
                        }
                        Err(err) => {
                            //TODO: put regex error in find box
                            log::warn!(
                                "failed to compile regex {:?}: {}",
                                self.find_search_value,
                                err
                            );
                        }
                    }
                }

                // Focus correct input
                return self.update_focus();
            }
            Message::FindReplaceAll => {
                if !self.find_search_value.is_empty()
                    && let Some(Tab::Editor(tab)) = self.active_tab()
                {
                    //TODO: do not compile find regex on every search?
                    match self.config.find_regex(&self.find_search_value) {
                        Ok(regex) => {
                            //TODO: support captures
                            tab.replace_all(&regex, &self.find_replace_value);
                            return self.update(Message::TabChanged(self.tab_model.active()));
                        }
                        Err(err) => {
                            //TODO: put regex error in find box
                            log::warn!(
                                "failed to compile regex {:?}: {}",
                                self.find_search_value,
                                err
                            );
                        }
                    }
                }

                // Focus correct input
                return self.update_focus();
            }
            Message::FindReplaceValueChanged(value) => {
                self.find_replace_value = value;
            }
            Message::FindSearchValueChanged(value) => {
                self.find_search_value = value;
            }
            Message::FindUseRegex(find_use_regex) => {
                config_set!(find_use_regex, find_use_regex);
                return self.update_config();
            }
            Message::FindWrapAround(find_wrap_around) => {
                config_set!(find_wrap_around, find_wrap_around);
                return self.update_config();
            }
            Message::FindFocused(has_focus) => {
                if let Some(f) = self.find_opt.as_mut() {
                    *f = FindField {
                        replace: f.replace,
                        has_focus,
                    };
                }
                if !has_focus {
                    return self.update_focus();
                }
            }
            Message::Key(modifiers, physical, key) => {
                // WMDE: under a dialog no binding runs; Enter presses its main button, and
                // Escape reaches on_escape.
                if self.dialog_page_opt.is_some() {
                    if matches!(key, keyboard::Key::Named(keyboard::key::Named::Enter))
                        && !modifiers.control()
                        && !modifiers.alt()
                        && !modifiers.logo()
                        && let Some(message) = self.dialog_primary()
                    {
                        return self.update(message);
                    }
                    return Task::none();
                }
                for (key_bind, action) in self.key_binds.iter() {
                    if key_bind.matches(modifiers, &key, Some(&physical)) {
                        return self.update(action.message(None));
                    }
                }
            }
            Message::LaunchUrl(url) => match open::that_detached(&url) {
                Ok(()) => {}
                Err(err) => {
                    log::warn!("failed to open {:?}: {}", url, err);
                }
            },
            Message::Modifiers(modifiers) => {
                self.modifiers = modifiers;
            }
            Message::NewFile => {
                self.open_tab(None);
                return self.update_tab();
            }
            Message::NewWindow => {
                //TODO: support multi-window in winit
                match env::current_exe() {
                    // WMDE: a window of its own, not a hand-over to this one.
                    Ok(exe) => match process::Command::new(&exe).arg("--new-window").spawn() {
                        Ok(_child) => {}
                        Err(err) => {
                            log::error!("failed to execute {:?}: {}", exe, err);
                        }
                    },
                    Err(err) => {
                        log::error!("failed to get current executable path: {}", err);
                    }
                }
            }
            Message::NoOp => {
                // Do nothing
            }
            Message::NotifyPaths(paths) => {
                // Reload tabs that changed
                let mut tab_reload = Vec::new();
                for entity in self.tab_model.iter() {
                    if let Some(Tab::Editor(tab)) = self.tab_model.data::<Tab>(entity)
                        && let Some(path) = &tab.path_opt
                        && paths.contains(path)
                    {
                        if tab.changed() {
                            // WMDE: Save asks before overwriting it.
                            log::warn!("file changed externally before being saved: {:?}", path);
                        } else if tab.disk_stamp.is_none() || disk::stamp(path) != tab.disk_stamp {
                            tab_reload.push(entity);
                        }
                        // WMDE: an unchanged stamp is this tab's own Save.
                    }
                }
                for entity in tab_reload {
                    match self.tab_model.data_mut::<Tab>(entity) {
                        Some(Tab::Editor(tab)) => {
                            // Logged inside; a file that turned binary keeps its old text.
                            let _ = tab.reload_fresh(&self.config);
                        }
                        _ => {
                            log::warn!("failed to find tab {:?} that needs reload", entity);
                        }
                    }
                }
            }
            Message::NotifyWatcher(mut watcher_wrapper) => match watcher_wrapper.watcher_opt.take()
            {
                Some(watcher) => {
                    self.watcher_opt = Some((watcher, HashSet::new()));
                    self.update_watcher();
                }
                None => {
                    log::warn!("message did not contain notify watcher");
                }
            },
            Message::OpenAbout => {
                return self.open_about(self.about.clone());
            }
            Message::OpenFile(path) => {
                self.open_tab(Some(path));
                return self.update_tab();
            }
            Message::OpenFileDialog => {
                if self.dialog_opt.is_none() {
                    // WMDE: centred over this window, wherever the window sits.
                    let mut settings = DialogSettings::new()
                        .kind(DialogKind::OpenMultipleFiles)
                        .parent(self.core.main_window_id());
                    if let Some(dir) = self.wmde_dialog_dir() {
                        settings = settings.path(dir);
                    }
                    let (mut dialog, command) =
                        Dialog::new(settings, Message::DialogMessage, Message::OpenFileResult);
                    // WMDE: text documents first, as in Windows, and the last pick after that.
                    let filters = wmde_open_filters();
                    let selected = Some(self.config_state.open_filter)
                        .filter(|i| *i < filters.len())
                        .unwrap_or(0);
                    let filters = dialog.set_filters(filters, Some(selected));
                    self.dialog_opt = Some(dialog);
                    return Task::batch([command, filters]);
                }
            }
            Message::OpenFileResult(result) => {
                // WMDE: remember the filter before the dialog goes away, cancelled or not.
                let selected = self
                    .dialog_opt
                    .as_ref()
                    .and_then(|dialog| dialog.filters().1);
                if let Some(selected) = selected
                    && selected != self.config_state.open_filter
                {
                    self.config_state.open_filter = selected;
                    self.save_config_state();
                }
                self.dialog_opt = None;
                match result {
                    DialogResult::Cancel => {}
                    DialogResult::Open(paths) => {
                        for path in paths {
                            match self.active_tab_mut() {
                                // Replace the current tab if it was never saved nor is currently modified
                                // * A tab with a loaded file is not replaced
                                // * Empty or new tabs are replaced
                                // * Tabs that are "undone" to being empty and NOT associated with
                                // a file are replaced
                                Some(Tab::Editor(tab))
                                    if tab.path_opt.is_none()
                                        && !tab.editor.lock().unwrap().changed() =>
                                {
                                    self.replace_tab(path, self.tab_model.active());
                                }

                                _ => {
                                    self.open_tab(Some(path));
                                }
                            }
                        }
                        return self.update_tab();
                    }
                }
            }
            Message::OpenRecentFile(index) => {
                if let Some(path) = self.config_state.recent_files.get(index).cloned() {
                    self.open_tab(Some(path));
                    return self.update_tab();
                }
            }
            Message::Paste => {
                return clipboard::read().map(|value_opt| match value_opt {
                    Some(value) => action::app(Message::PasteValue(value)),
                    None => action::none(),
                });
            }
            Message::PasteValue(value) => {
                if let Some(Tab::Editor(tab)) = self.active_tab() {
                    {
                        let mut editor = tab.editor.lock().unwrap();
                        editor.start_change();
                        editor.insert_string(&value, None);
                        editor.finish_change();
                    }
                    return self.update(Message::TabChanged(self.tab_model.active()));
                }
            }
            Message::PromptSaveChanges(entity) => {
                self.dialog_page_opt = Some(DialogPage::PromptSaveClose(entity));
            }
            Message::Quit => {
                // Create empty dialog
                self.dialog_page_opt = Some(DialogPage::PromptSaveQuit(Vec::new()));
                // This update will get the actual list of unsaved tabs
                return self.update_dialogs();
            }
            Message::QuitForce => {
                process::exit(0);
            }
            Message::Redo => {
                if let Some(Tab::Editor(tab)) = self.active_tab() {
                    {
                        let mut editor = tab.editor.lock().unwrap();
                        editor.redo();
                    }

                    return self.update(Message::TabChanged(self.tab_model.active()));
                }
            }
            Message::ReorderTab(ReorderEvent {
                dragged,
                target,
                position,
            }) => {
                _ = self.tab_model.reorder(dragged, target, position);
            }
            Message::ReopenWithEncoding(encoding) => {
                self.status_popup = None;
                let entity = self.tab_model.active();
                if let Some(Tab::Editor(tab)) = self.tab_model.data_mut::<Tab>(entity)
                    && let Some(path) = tab.path_opt.clone()
                    && let Err(err) = tab.reload(Some(encoding))
                {
                    self.dialog_page_opt = Some(DialogPage::OpenFailed(path, err.to_string()));
                }
                // WMDE: the chooser took the focus from the text; give it back.
                return Task::batch([
                    self.update(Message::TabChanged(entity)),
                    self.update_focus(),
                ]);
            }
            Message::RevertAllChanges => {
                let entity = self.tab_model.active();
                if let Some(Tab::Editor(tab)) = self.tab_model.data_mut::<Tab>(entity) {
                    if let Some(path) = tab.path_opt.clone()
                        && let Err(err) = tab.reload(None)
                    {
                        self.dialog_page_opt = Some(DialogPage::OpenFailed(path, err.to_string()));
                    }

                    return self.update(Message::TabChanged(entity));
                }
            }
            Message::Save(entity_opt) => {
                let entity = entity_opt.unwrap_or_else(|| self.tab_model.active());
                if let Some(Tab::Editor(tab)) = self.tab_model.data::<Tab>(entity)
                    && tab.path_opt.is_none()
                {
                    return self.update(Message::SaveAsDialog(Some(entity)));
                }
                // WMDE: the title goes to the saved tab, not the active one - Save all and the
                // close prompt save tabs that are not active.
                if !self.save_tab(entity) {
                    return Task::none();
                }
                return self.update_dialogs();
            }
            Message::SaveAll => {
                let entities: Vec<_> = self.tab_model.iter().collect();
                for entity in entities {
                    if let Some(Tab::Editor(tab)) = self.tab_model.data::<Tab>(entity) {
                        if !tab.changed() {
                            // WMDE: a tab that only shows its file does not rewrite it.
                            continue;
                        } else if tab.path_opt.is_none() {
                            log::warn!("{} has no path when doing save all", tab.title());
                        } else if !self.save_tab(entity) {
                            // Stop at the first failure; its dialog is up.
                            return Task::none();
                        }
                    }
                }
                return self.update_dialogs();
            }
            Message::SaveAsDialog(entity_opt) => {
                if self.dialog_opt.is_none() {
                    let entity = entity_opt.unwrap_or_else(|| self.tab_model.active());
                    if let Some(Tab::Editor(tab)) = self.tab_model.data::<Tab>(entity) {
                        let (filename, path_opt) = match &tab.path_opt {
                            Some(path) => (
                                path.file_name()
                                    .and_then(|x| x.to_str())
                                    .map(|x| x.to_string())
                                    .unwrap_or(String::new()),
                                path.parent().map(|x| x.to_path_buf()),
                            ),
                            // WMDE: a new document starts where the Open dialog would.
                            None => (String::new(), self.wmde_dialog_dir()),
                        };
                        let mut settings = DialogSettings::new()
                            .kind(DialogKind::SaveFile { filename })
                            .parent(self.core.main_window_id());
                        if let Some(path) = path_opt {
                            settings = settings.path(path);
                        }
                        let selected = TextEncoding::ALL.iter().position(|x| *x == tab.encoding);
                        let (mut dialog, command) =
                            Dialog::new(settings, Message::DialogMessage, move |result| {
                                Message::SaveAsResult(entity, result)
                            });
                        // WMDE: the encoding to write the new file in, preset to the tab's.
                        dialog.set_choices(vec![DialogChoice::ComboBox {
                            id: ENCODING_CHOICE.to_string(),
                            label: fl!("encoding-choice"),
                            options: TextEncoding::ALL
                                .iter()
                                .map(|encoding| DialogChoiceOption {
                                    id: encoding.name().to_string(),
                                    label: encoding.name().to_string(),
                                })
                                .collect(),
                            selected,
                        }]);
                        self.dialog_opt = Some(dialog);
                        return command;
                    }
                }
            }
            Message::SaveAsResult(entity, result) => {
                // WMDE: read the encoding chooser before the dialog goes away.
                let chosen = self.dialog_opt.as_ref().and_then(|dialog| {
                    dialog.choices().iter().find_map(|choice| match choice {
                        DialogChoice::ComboBox {
                            id,
                            selected: Some(i),
                            ..
                        } if id == ENCODING_CHOICE => TextEncoding::ALL.get(*i).copied(),
                        _ => None,
                    })
                });
                self.dialog_opt = None;
                match result {
                    DialogResult::Cancel => {}
                    DialogResult::Open(mut paths) => {
                        if !paths.is_empty() {
                            // WMDE: the tab takes the new file only once it is written.
                            let target = SaveTarget {
                                path: paths.remove(0),
                                encoding: chosen,
                            };
                            return self.save_again(entity, Some(target));
                        }
                    }
                }
            }
            Message::SaveOverwrite(entity) => {
                self.close_dialog();
                if let Some(Tab::Editor(tab)) = self.tab_model.data_mut::<Tab>(entity) {
                    tab.disk_stamp = None;
                }
                return self.update(Message::Save(Some(entity)));
            }
            Message::SaveAsUtf8(entity, target) => {
                self.close_dialog();
                let target = match target {
                    Some(target) => Some(SaveTarget {
                        encoding: Some(TextEncoding::Utf8),
                        ..target
                    }),
                    None => {
                        if let Some(Tab::Editor(tab)) = self.tab_model.data_mut::<Tab>(entity) {
                            tab.encoding = TextEncoding::Utf8;
                        }
                        None
                    }
                };
                return self.save_again(entity, target);
            }
            Message::SaveLossy(entity, target) => {
                self.close_dialog();
                if let Some(Tab::Editor(tab)) = self.tab_model.data_mut::<Tab>(entity) {
                    tab.decode_errors = false;
                }
                return self.save_again(entity, target);
            }
            Message::SetEncoding(encoding) => {
                self.status_popup = None;
                let entity = self.tab_model.active();
                if let Some(Tab::Editor(tab)) = self.tab_model.data_mut::<Tab>(entity)
                    && tab.encoding != encoding
                {
                    tab.encoding = encoding;
                    // The file on disk no longer matches what Save would write.
                    tab.editor.lock().unwrap().set_changed(true);
                }
                // WMDE: the chooser took the focus from the text; give it back.
                return Task::batch([
                    self.update(Message::TabChanged(entity)),
                    self.update_focus(),
                ]);
            }
            Message::SetLineEnding(line_ending) => {
                self.status_popup = None;
                let entity = self.tab_model.active();
                if let Some(Tab::Editor(tab)) = self.tab_model.data_mut::<Tab>(entity)
                    && tab.line_ending != line_ending
                {
                    tab.line_ending = line_ending;
                    tab.editor.lock().unwrap().set_changed(true);
                }
                // WMDE: the chooser took the focus from the text; give it back.
                return Task::batch([
                    self.update(Message::TabChanged(entity)),
                    self.update_focus(),
                ]);
            }
            Message::SelectAll => {
                if let Some(Tab::Editor(tab)) = self.active_tab_mut() {
                    let mut editor = tab.editor.lock().unwrap();

                    // Set cursor to lowest possible value
                    editor.set_cursor(Cursor::new(0, 0));

                    // Set selection end to highest possible value
                    let selection = editor.with_buffer(|buffer| {
                        let last_line = buffer.lines.len().saturating_sub(1);
                        let last_index = buffer.lines[last_line].text().len();
                        Selection::Normal(Cursor::new(last_line, last_index))
                    });
                    editor.set_selection(selection);
                }
            }
            Message::Scroll(auto_scroll) => {
                if let Some(Tab::Editor(tab)) = self.active_tab_mut() {
                    let mut editor = tab.editor.lock().unwrap();
                    editor.with_buffer_mut(|buffer| {
                        let mut scroll = buffer.scroll();
                        scroll.vertical += auto_scroll;
                        buffer.set_scroll(scroll);
                    });
                }
            }
            Message::Surface(a) => {
                return cosmic::task::message(cosmic::Action::Surface(a));
            }
            Message::SystemThemeModeChange(_theme_mode) => {
                return self.update_config();
            }
            Message::SyntaxTheme(index, dark) => match self.theme_names.get(index) {
                Some(theme_name) => {
                    if dark {
                        config_set!(syntax_theme_dark, theme_name.to_string());
                    } else {
                        config_set!(syntax_theme_light, theme_name.to_string());
                    }
                    return self.update_config();
                }
                None => {
                    log::warn!("failed to find syntax theme with index {}", index);
                }
            },
            Message::TabActivate(entity) => {
                // WMDE: a status bar chooser belongs to the tab it was opened on
                self.status_popup = None;
                // Close save changes dialog if switching to a different tab for consistency
                if self.dialog_page_opt != Some(DialogPage::PromptSaveClose(entity)) {
                    self.dialog_page_opt = None;
                }

                self.tab_model.activate(entity);
                return self.update_tab();
            }
            Message::TabActivateJump(pos) => {
                // Length is always at least one, so there shouldn't be a division by zero
                let len = self.tab_model.iter().count();
                // Indices 1 to 8 jumps to tabs 1-8 while 9 jumps to the last
                let pos = if pos >= 8 || pos > len - 1 {
                    len - 1
                } else {
                    pos % len
                };

                let entity = self.tab_model.iter().nth(pos);
                if let Some(entity) = entity {
                    return self.update(Message::TabActivate(entity));
                }
            }
            Message::TabChanged(entity) => {
                if let Some(Tab::Editor(tab)) = self.tab_model.data::<Tab>(entity) {
                    let mut title = tab.title();
                    //TODO: better way of adding change indicator
                    if tab.changed() {
                        title.push_str(" \u{2022}");
                    }
                    self.tab_model.text_set(entity, title);
                }
            }
            Message::TabClose(entity) => {
                match self.tab_model.data_mut::<Tab>(entity) {
                    // Only match a changed editor tab...
                    Some(Tab::Editor(tab)) if tab.changed() => {
                        // The save prompt shouldn't be closed if `TabClose` is emitted again for
                        // the same tab.
                        //
                        // `PromptSaveClose` for a different tab other than `entity` counts as
                        // a different dialog
                        // Ex. If tab 2 and 3 both have unsaved changes and `PromptSaveClose` is
                        // emitted for tab 2, closing tab 3 should open the dialog for tab 3 in
                        // order for `Message::Save` to save the correct tab.
                        return Task::batch([
                            // Focus the tab in case the user is closing an unfocussed tab
                            // Otherwise, closing an unfocussed tab would be very confusing
                            self.update(Message::TabActivate(entity)),
                            self.update(Message::PromptSaveChanges(entity)),
                        ]);
                    }
                    // ...or else just close it
                    _ => {
                        return self.update(Message::TabCloseForce(entity));
                    }
                }
            }
            Message::TabCloseForce(entity) => {
                // Activate closest item
                if self.tab_model.active() == entity
                    && let Some(position) = self.tab_model.position(entity)
                {
                    if position > 0 {
                        self.tab_model.activate_position(position - 1);
                    } else {
                        self.tab_model.activate_position(position + 1);
                    }
                }

                // Remove item
                self.tab_model.remove(entity);
                self.update_watcher();

                // If that was the last tab, exit the application
                if self.tab_model.iter().next().is_none() {
                    return self.update(Message::QuitForce);
                }

                // Close PromptSaveClose dialog if open for this entity
                if self.dialog_page_opt == Some(DialogPage::PromptSaveClose(entity)) {
                    self.dialog_page_opt = None;
                }
                if self.pending_prompt == Some(DialogPage::PromptSaveClose(entity)) {
                    self.pending_prompt = None;
                }

                return self.update_tab();
            }
            Message::TabContextAction(entity, action) => {
                if let Some(Tab::Editor(tab)) = self.tab_model.data_mut::<Tab>(entity) {
                    // Close context menu
                    tab.context_menu_open = false;
                    // Run action's message
                    return self.update(action.message(None));
                }
            }
            Message::TabContextMenu(entity, open) => {
                if let Some(Tab::Editor(tab)) = self.tab_model.data_mut::<Tab>(entity) {
                    // Update context menu
                    tab.context_menu_open = open;
                }
            }
            Message::TabNext => {
                let len = self.tab_model.iter().count();
                // Next tab position. Wraps around to 0 (the first tab) if the last tab is active.
                let pos = self
                    .tab_model
                    .position(self.tab_model.active())
                    .map(|i| (i as usize + 1) % len)
                    .expect("at least one tab is always open");

                let entity = self.tab_model.iter().nth(pos);
                if let Some(entity) = entity {
                    return self.update(Message::TabActivate(entity));
                }
            }
            Message::TabPrev => {
                let pos = self
                    .tab_model
                    .position(self.tab_model.active())
                    .and_then(|i| (i as usize).checked_sub(1))
                    .unwrap_or_else(|| self.tab_model.iter().count().saturating_sub(1));

                let entity = self.tab_model.iter().nth(pos);
                if let Some(entity) = entity {
                    return self.update(Message::TabActivate(entity));
                }
            }
            Message::TabSetCursor(entity, cursor) => {
                if let Some(Tab::Editor(tab)) = self.tab_model.data::<Tab>(entity) {
                    let mut editor = tab.editor.lock().unwrap();
                    editor.set_cursor(cursor);
                }
            }
            Message::TabWidth(tab_width) => {
                config_set!(tab_width, tab_width);
                return self.update_config();
            }
            Message::Todo => {
                log::warn!("TODO");
            }
            Message::ToggleAutoIndent => {
                config_set!(auto_indent, !self.config.auto_indent);
                return self.update_config();
            }
            Message::ToggleContextPage(context_page) => {
                if self.context_page == context_page {
                    self.core.window.show_context = !self.core.window.show_context;
                } else {
                    self.context_page = context_page;
                    self.core.window.show_context = true;
                }

                // Ensure focus of correct input
                return self.update_focus();
            }
            Message::ToggleHighlightCurrentLine => {
                config_set!(highlight_current_line, !self.config.highlight_current_line);
                // This forces a redraw of all buffers
                let entities: Vec<_> = self.tab_model.iter().collect();
                for entity in entities {
                    if let Some(Tab::Editor(tab)) = self.tab_model.data_mut::<Tab>(entity) {
                        let mut editor = tab.editor.lock().unwrap();
                        editor.set_redraw(true);
                    }
                }

                return self.update_config();
            }
            Message::ToggleLineNumbers => {
                config_set!(line_numbers, !self.config.line_numbers);
                // This forces a redraw of all buffers
                let entities: Vec<_> = self.tab_model.iter().collect();
                for entity in entities {
                    if let Some(Tab::Editor(tab)) = self.tab_model.data_mut::<Tab>(entity) {
                        let mut editor = tab.editor.lock().unwrap();
                        editor.set_redraw(true);
                    }
                }

                return self.update_config();
            }
            Message::StatusPopup(status_popup) => {
                self.status_popup = status_popup;
                if self.status_popup.is_none() {
                    // WMDE: closing a chooser gives the focus back to the text.
                    return self.update_focus();
                }
            }
            Message::ToggleStatusBar => {
                config_set!(status_bar, !self.config.status_bar);
                return self.update_config();
            }
            Message::ToggleWordWrap => {
                config_set!(word_wrap, !self.config.word_wrap);
                return self.update_config();
            }
            Message::Undo => {
                if let Some(Tab::Editor(tab)) = self.active_tab() {
                    {
                        let mut editor = tab.editor.lock().unwrap();
                        editor.undo();
                    }

                    return self.update(Message::TabChanged(self.tab_model.active()));
                }
            }
            Message::VimBindings(vim_bindings) => {
                config_set!(vim_bindings, vim_bindings);
                return self.update_config();
            }
            Message::Focus(window_id) => {
                if Some(window_id) == self.core.main_window_id() {
                    // focus the text box if context page is not shown
                    if !self.core.window.show_context {
                        return self.update_focus();
                    }
                }
            }
        }

        Task::none()
    }

    fn context_drawer(&self) -> Option<context_drawer::ContextDrawer<'_, Message>> {
        if !self.core.window.show_context {
            return None;
        }

        Some(match self.context_page {
            ContextPage::DocumentStatistics => context_drawer::context_drawer(
                self.document_statistics(),
                Message::ToggleContextPage(ContextPage::DocumentStatistics),
            )
            .title(fl!("document-statistics")),
            ContextPage::Settings => context_drawer::context_drawer(
                self.settings(),
                Message::ToggleContextPage(ContextPage::Settings),
            )
            .title(fl!("settings")),
        })
    }

    fn header_start(&self) -> Vec<Element<'_, Message>> {
        // WMDE: browser-style tabs at the left of the CSD title bar (Win11-like). The menu
        // moved to a strip of its own below.
        let cosmic_theme::Spacing { space_xxs, .. } = self.core().system_theme().cosmic().spacing;
        let focused = self.core().main_window_focused();
        // WMDE: the "+" follows the tabs, and the tab strip is capped so that it can never
        // take the button's width. `responsive` hands us the room the header has left, which
        // is the only place that number is known. Once the tabs fill the bar the strip
        // collapses to its scroll arrows and "right after the tabs" ends up exactly where the
        // button used to sit - just left of the window controls.
        vec![
            widget::responsive(move |size| {
                let strip_max = (size.width - WMDE_NEW_TAB_BUTTON_WIDTH).max(0.0);
                widget::row::with_children(vec![
                    widget::container(
                        widget::tab_bar::horizontal(&self.tab_model)
                            .button_height(32)
                            .button_spacing(space_xxs)
                            .style(wmde_tab_style(focused))
                            .enable_tab_drag(String::from("x-wmde-edit/tab"))
                            .on_reorder(Message::ReorderTab)
                            .tab_drag_threshold(25.)
                            .on_activate(Message::TabActivate)
                            .on_close(Message::TabClose)
                            .width(Length::Shrink),
                    )
                    .max_width(strip_max)
                    .into(),
                    wmde_new_tab_button(),
                ])
                .align_y(Alignment::Center)
                .into()
            })
            .width(Length::Shrink)
            .height(Length::Shrink)
            .into(),
        ]
    }

    fn view(&self) -> Element<'_, Message> {
        let cosmic_theme::Spacing {
            space_none,
            space_xxs,
            ..
        } = self.core().system_theme().cosmic().spacing;

        let mut tab_column = widget::column::with_capacity(3).padding([space_none, space_xxs]);

        let tab_id = self.tab_model.active();
        match self.tab_model.data::<Tab>(tab_id) {
            Some(Tab::Editor(tab)) => {
                let mut text_box = text_box(&tab.editor, self.config.metrics(tab.zoom_adj()))
                    .id(self.text_box_id.clone())
                    .on_focus(Message::FindFocused(false))
                    .on_auto_scroll(Message::AutoScroll)
                    .on_changed(Message::TabChanged(tab_id))
                    .on_cursor_moved(Message::CursorMoved)
                    .has_context_menu(tab.context_menu_open)
                    .on_context_menu(move |open| Message::TabContextMenu(tab_id, open))
                    .keyboard_blocked(self.dialog_page_opt.is_some());
                if self.config.highlight_current_line {
                    text_box = text_box.highlight_current_line();
                }
                if self.config.line_numbers {
                    text_box = text_box.line_numbers();
                }
                let has_selection = tab.editor.lock().unwrap().selection() != Selection::None;
                let mut context_menu = widget::context_menu(
                    text_box,
                    Some(menu::context_menu(&self.key_binds, tab_id, has_selection)),
                )
                .on_close(Message::TabContextMenu(tab_id, false))
                .on_surface_action(Message::Surface);
                if let Some(window_id) = self.core().main_window_id() {
                    context_menu = context_menu.window_id(window_id);
                }
                tab_column = tab_column.push(context_menu);
                if self.config.vim_bindings {
                    let status = {
                        let editor = tab.editor.lock().unwrap();
                        let parser = editor.parser();
                        match &parser.mode {
                            ViMode::Normal => {
                                format!("{}", parser.cmd)
                            }
                            ViMode::Insert => "-- INSERT --".to_string(),
                            ViMode::Extra(extra) => {
                                format!("{}{}", parser.cmd, extra)
                            }
                            ViMode::Replace => "-- REPLACE --".to_string(),
                            ViMode::Visual => {
                                format!("-- VISUAL -- {}", parser.cmd)
                            }
                            ViMode::VisualLine => {
                                format!("-- VISUAL LINE -- {}", parser.cmd)
                            }
                            ViMode::Command { value } => {
                                format!(":{value}|")
                            }
                            ViMode::Search { value, forwards } => {
                                if *forwards {
                                    format!("/{value}|")
                                } else {
                                    format!("?{value}|")
                                }
                            }
                        }
                    };
                    tab_column = tab_column.push(widget::text(status).font(Font::MONOSPACE));
                }
            }
            None => {}
        }

        if let Some(FindField {
            replace,
            has_focus: _,
        }) = &self.find_opt
        {
            let find_input =
                widget::text_input::text_input(fl!("find-placeholder"), &self.find_search_value)
                    .id(self.find_search_id.clone())
                    .on_input(Message::FindSearchValueChanged)
                    .on_submit(|_| {
                        if self.modifiers.contains(Modifiers::SHIFT) {
                            Message::FindPrevious
                        } else {
                            Message::FindNext
                        }
                    })
                    .on_focus(Message::FindFocused(true))
                    .width(Length::Fixed(320.0))
                    .trailing_icon(
                        button::custom(icon_cache_get("edit-clear-symbolic", 16))
                            .on_press(Message::FindSearchValueChanged(String::new()))
                            .class(style::Button::Icon)
                            .into(),
                    );
            let find_widget = widget::row::with_children(vec![
                find_input.into(),
                widget::tooltip(
                    button::custom(icon_cache_get("go-up-symbolic", 16))
                        .on_press(Message::FindPrevious)
                        .padding(space_xxs)
                        .class(style::Button::Icon),
                    widget::text::body(fl!("find-previous")),
                    widget::tooltip::Position::Top,
                )
                .into(),
                widget::tooltip(
                    button::custom(icon_cache_get("go-down-symbolic", 16))
                        .on_press(Message::FindNext)
                        .padding(space_xxs)
                        .class(style::Button::Icon),
                    widget::text::body(fl!("find-next")),
                    widget::tooltip::Position::Top,
                )
                .into(),
                widget::space::horizontal().into(),
                button::custom(icon_cache_get("window-close-symbolic", 16))
                    .on_press(Message::Find(None))
                    .padding(space_xxs)
                    .class(style::Button::Icon)
                    .into(),
            ])
            .align_y(Alignment::Center)
            .padding(space_xxs)
            .spacing(space_xxs);

            let mut column = widget::column::with_capacity(3).push(find_widget);
            if *replace {
                let replace_input = widget::text_input::text_input(
                    fl!("replace-placeholder"),
                    &self.find_replace_value,
                )
                .id(self.find_replace_id.clone())
                .on_input(Message::FindReplaceValueChanged)
                .on_submit(|_| Message::FindReplace)
                .width(Length::Fixed(320.0))
                .trailing_icon(
                    button::custom(icon_cache_get("edit-clear-symbolic", 16))
                        .on_press(Message::FindReplaceValueChanged(String::new()))
                        .class(style::Button::Icon)
                        .into(),
                );
                let replace_widget = widget::row::with_children(vec![
                    replace_input.into(),
                    widget::tooltip(
                        button::custom(icon_cache_get("replace-symbolic", 16))
                            .on_press(Message::FindReplace)
                            .padding(space_xxs)
                            .class(style::Button::Icon),
                        widget::text::body(fl!("replace")),
                        widget::tooltip::Position::Top,
                    )
                    .into(),
                    widget::tooltip(
                        button::custom(icon_cache_get("replace-all-symbolic", 16))
                            .on_press(Message::FindReplaceAll)
                            .padding(space_xxs)
                            .class(style::Button::Icon),
                        widget::text::body(fl!("replace-all")),
                        widget::tooltip::Position::Top,
                    )
                    .into(),
                ])
                .align_y(Alignment::Center)
                .padding(space_xxs)
                .spacing(space_xxs);

                column = column.push(replace_widget);
            }

            column = column.push(
                widget::row::with_children(vec![
                    widget::checkbox(self.config.find_case_sensitive)
                        .label(fl!("case-sensitive"))
                        .on_toggle(Message::FindCaseSensitive)
                        .into(),
                    widget::checkbox(self.config.find_use_regex)
                        .label(fl!("use-regex"))
                        .on_toggle(Message::FindUseRegex)
                        .into(),
                    widget::checkbox(self.config.find_wrap_around)
                        .label(fl!("wrap-around"))
                        .on_toggle(Message::FindWrapAround)
                        .into(),
                ])
                .align_y(Alignment::Center)
                .padding(space_xxs)
                .spacing(space_xxs),
            );

            tab_column = tab_column
                .push(widget::layer_container(column).layer(cosmic_theme::Layer::Primary));
        }

        let has_selection = match self.active_tab() {
            Some(Tab::Editor(tab)) => tab.editor.lock().unwrap().selection() != Selection::None,
            None => false,
        };

        // WMDE: full-width menu strip under the title bar, like wmde-files and wmde-term. It
        // shares the active tab's color, so the tab reads as connected to the strip.
        let content: Element<_> = widget::column::with_children(vec![
            widget::container(menu_bar(
                &self.core,
                &self.config,
                &self.config_state,
                &self.key_binds,
                has_selection,
            ))
            .class(cosmic::widget::header_strip_class())
            .width(Length::Fill)
            .into(),
            tab_column.into(),
        ])
        .push_maybe(self.status_bar())
        .width(Length::Fill)
        .height(Length::Fill)
        .apply(widget::container)
        // WMDE: an opaque body, as in Files. Without the content container nothing else
        // paints it, the syntax theme's background is cleared on purpose, and with the backdrop
        // title bars the compositor's backdrop showed through the text.
        .class(style::Container::custom(|theme| widget::container::Style {
            background: Some(iced::Background::Color(
                theme.cosmic().background(false).base.into(),
            )),
            snap: true,
            ..Default::default()
        }))
        .width(Length::Fill)
        .height(Length::Fill)
        .into();

        // Uncomment to debug layout:
        //content.explain(cosmic::iced::Color::WHITE)
        content
    }

    fn view_window(&self, window_id: window::Id) -> Element<'_, Message> {
        match &self.dialog_opt {
            Some(dialog) => dialog.view(window_id),
            None => widget::text("Unknown window ID").into(),
        }
    }

    fn subscription(&self) -> Subscription<Message> {
        struct WatcherSubscription;
        struct ConfigSubscription;
        struct ConfigStateSubscription;
        struct ThemeSubscription;

        let mut subscriptions = vec![
            event::listen_with(|event, status, window_id| match event {
                event::Event::Keyboard(keyboard::Event::KeyPressed {
                    modifiers,
                    physical_key,
                    key,
                    ..
                }) => match status {
                    event::Status::Ignored => Some(Message::Key(modifiers, physical_key, key)),
                    event::Status::Captured => None,
                },
                event::Event::Keyboard(keyboard::Event::ModifiersChanged(modifiers)) => {
                    Some(Message::Modifiers(modifiers))
                }
                event::Event::Window(window::Event::Focused) => Some(Message::Focus(window_id)),
                event::Event::Window(window::Event::CloseRequested) => {
                    Some(Message::CloseWindow(window_id))
                }
                _ => None,
            }),
            Subscription::run_with(TypeId::of::<WatcherSubscription>(), |_| {
                stream::channel(
                    100,
                    |mut output: futures::channel::mpsc::Sender<Message>| async move {
                        use futures::StreamExt;
                        // WMDE: the watcher's thread only queues; this task batches.
                        let (event_tx, mut event_rx) =
                            futures::channel::mpsc::unbounded::<notify::Event>();
                        let watcher_res = notify::recommended_watcher(
                            move |event_res: Result<notify::Event, notify::Error>| match event_res {
                                Ok(event) => {
                                    match &event.kind {
                                        notify::EventKind::Access(_)
                                        | notify::EventKind::Modify(
                                            notify::event::ModifyKind::Metadata(_),
                                        ) => {
                                            // Data not mutated
                                            return;
                                        }
                                        _ => {}
                                    }
                                    if let Err(err) = event_tx.unbounded_send(event) {
                                        log::warn!("failed to queue notify event: {:?}", err);
                                    }
                                }
                                Err(err) => {
                                    log::warn!("failed to watch files: {:?}", err);
                                }
                            },
                        );

                        match watcher_res {
                            Ok(watcher) => {
                                match output
                                    .send(Message::NotifyWatcher(WatcherWrapper {
                                        watcher_opt: Some(watcher),
                                    }))
                                    .await
                                {
                                    Ok(()) => {}
                                    Err(err) => {
                                        log::warn!("failed to send notify watcher: {:?}", err);
                                    }
                                }
                            }
                            Err(err) => {
                                log::warn!("failed to create file watcher: {:?}", err);
                            }
                        }

                        // WMDE: one message per burst - a write is several events, and a log
                        // that is written to all the time is read at most once a second.
                        while let Some(event) = event_rx.next().await {
                            let mut paths: HashSet<PathBuf> = event.paths.into_iter().collect();
                            let deadline = time::Instant::now() + time::Duration::from_secs(1);
                            loop {
                                let quiet = time::Instant::now() + time::Duration::from_millis(200);
                                match time::timeout_at(quiet.min(deadline), event_rx.next()).await {
                                    Ok(Some(event)) => paths.extend(event.paths),
                                    Ok(None) | Err(_) => break,
                                }
                            }
                            if let Err(err) = output.send(Message::NotifyPaths(paths)).await {
                                log::warn!("failed to send notify paths: {:?}", err);
                            }
                        }

                        //TODO: how to properly kill this task?
                        futures::future::pending::<()>().await;
                    },
                )
            }),
            cosmic_config::config_subscription(
                TypeId::of::<ConfigSubscription>(),
                Self::APP_ID.into(),
                CONFIG_VERSION,
            )
            .map(|update| {
                for error in update.errors {
                    log::error!("error loading config: {error:?}");
                }

                Message::Config(update.config)
            }),
            cosmic_config::config_state_subscription(
                TypeId::of::<ConfigStateSubscription>(),
                Self::APP_ID.into(),
                CONFIG_VERSION,
            )
            .map(|update| {
                for error in update.errors {
                    log::error!("error loading config: {error:?}");
                }

                Message::ConfigState(update.config)
            }),
            cosmic_config::config_subscription::<_, cosmic_theme::ThemeMode>(
                TypeId::of::<ThemeSubscription>(),
                cosmic_theme::THEME_MODE_ID.into(),
                cosmic_theme::ThemeMode::version(),
            )
            .map(|update| {
                for error in update.errors {
                    log::error!("error loading theme mode: {error:?}");
                }

                Message::SystemThemeModeChange(update.config)
            }),
            match &self.dialog_opt {
                Some(dialog) => dialog.subscription(),
                None => Subscription::none(),
            },
        ];

        if let Some(auto_scroll) = self.auto_scroll {
            #[derive(Clone, Copy)]
            struct AutoScroll {
                counter: u32,
                auto_scroll: f32,
            }

            impl Hash for AutoScroll {
                fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
                    self.counter.hash(state);
                }
            }
            subscriptions.push(
                iced::time::every(time::Duration::from_millis(10))
                    .with(AutoScroll {
                        auto_scroll: auto_scroll.0,
                        counter: auto_scroll.1,
                    })
                    .map(move |(auto_scroll, _)| Message::Scroll(auto_scroll.auto_scroll)),
            );
        }

        Subscription::batch(subscriptions)
    }
}

#[cfg(test)]
mod tests {
    use super::wmde_dialog_dir;
    use std::path::{Path, PathBuf};

    #[test]
    fn dialog_dir_falls_back_in_order() {
        let existing = ["/work/notes", "/recent", "/Documents", "/"];
        let is_dir = |dir: &Path| existing.iter().any(|x| Path::new(x) == dir);
        let documents = || Some(PathBuf::from("/Documents"));
        let home = || Some(PathBuf::from("/home/me"));

        // The active document's folder comes first.
        assert_eq!(
            wmde_dialog_dir(
                Some(Path::new("/work/notes/a.txt")),
                Some(Path::new("/recent/b.txt")),
                documents(),
                home(),
                is_dir,
            ),
            Some(PathBuf::from("/work/notes"))
        );
        // An untitled tab: the folder of the last opened or saved file.
        assert_eq!(
            wmde_dialog_dir(
                None,
                Some(Path::new("/recent/b.txt")),
                documents(),
                home(),
                is_dir
            ),
            Some(PathBuf::from("/recent"))
        );
        // Folders that are gone are skipped.
        assert_eq!(
            wmde_dialog_dir(
                Some(Path::new("/gone/a.txt")),
                Some(Path::new("/gone/b.txt")),
                documents(),
                home(),
                is_dir,
            ),
            Some(PathBuf::from("/Documents"))
        );
        // No Documents folder, or one that does not exist: home.
        assert_eq!(wmde_dialog_dir(None, None, None, home(), is_dir), home());
        assert_eq!(
            wmde_dialog_dir(None, None, Some(PathBuf::from("/Missing")), home(), is_dir),
            home()
        );
        // A file at the root opens in the root.
        assert_eq!(
            wmde_dialog_dir(Some(Path::new("/a.txt")), None, None, home(), is_dir),
            Some(PathBuf::from("/"))
        );
    }
}
