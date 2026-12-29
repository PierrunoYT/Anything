//! The desktop UI.

use crate::actions;
use crate::hotkey::{self, Background, BarSignals, DEFAULT_HOTKEY, Hotkey};
use crate::index::{ATTR_HIDDEN, ATTR_SYSTEM, Index, SortKey, Source, data_dir};
use crate::indexer::{Drive, Indexer, Phase, Update, fixed_drives};
use crate::mft_helper::MftHelper;
use crate::memory;
use crate::preview::{Conflict, Content, Preview, PreviewLoader, SaveError};
use crate::quick_bar::{self, QuickBar};
use crate::search::{Hit, Item, SearchOptions, Searcher, Sort, find_row};
use crate::session_end::SessionEnd;
use crate::util::{format_local, format_size, fs_path, group_digits, volume_name, win32_alias};
use eframe::egui::{self, Align, Color32, Key, Layout, Modifiers, RichText};
use egui_extras::{Column, TableBuilder};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

/// The editor command chosen in Settings; empty while the default is in use.
const KEY_EDITOR: &str = "editor_command";
/// What 0.1.0 stored: the editor command in use, chosen or not.
const KEY_EDITOR_IN_USE: &str = "editor";
const KEY_EXCLUDED: &str = "excluded_drives";

/// Whether `c` names a volume on this platform: a drive letter on Windows, `/` (the one volume
/// `indexer` reports) elsewhere.
fn is_volume_id(c: char) -> bool {
    if cfg!(windows) { c.is_ascii_uppercase() } else { c == '/' }
}
const KEY_MAX_AGE: &str = "reindex_after_minutes";
const KEY_PREVIEW: &str = "show_preview";
const KEY_OPTIONS: &str = "search_options";
const KEY_SORT: &str = "sort";
const KEY_QUICK_SEARCH: &str = "quick_search";
const KEY_HOTKEY: &str = "quick_search_hotkey";
const KEY_CLOSE_NOTICE_SHOWN: &str = "close_notice_shown";
/// Upper end of the "re-index when older than" setting: one week.
const MAX_AGE_LIMIT_MINUTES: u64 = 10_080;
/// How long a status message stays in the status bar, once it can be seen there.
const STATUS_DURATION: Duration = Duration::from_secs(6);
/// The text fields the result keys (arrows, Enter, F4 …) keep working in: the search box and the
/// read-only preview text. Any other focused text field gets those keys itself.
const SEARCH_BOX_ID: &str = "search_box";
const PREVIEW_TEXT_ID: &str = "preview_text";
/// The inline editor. One id for every file, its state (undo history, cursor) reset whenever
/// an edit session starts, so Undo never brings back another file's or an earlier session's text.
const PREVIEW_EDIT_ID: &str = "preview_edit";

/// What a search looks for, and the order of its results.
#[derive(Clone, PartialEq)]
struct Searched {
    query: String,
    options: SearchOptions,
    sort: Sort,
}

enum Pending {
    /// The item to select, which can be in another row by then.
    Select(Item),
    Close,
    /// Nothing but the question itself: signing out or shutting down is held up until the edits
    /// are saved or discarded, and the user then starts it again.
    SessionEnd,
}

/// The result the context menu was opened on. The menu stays where it opened while live updates
/// move the rows under it, so its commands go by this and not by the row.
struct RowMenu {
    item: Item,
    is_dir: bool,
}

/// The row `item` is in: usually still `row`, where it was last seen.
fn locate(index: &Index, hits: &[Hit], sort: Sort, item: &Item, row: usize) -> Option<usize> {
    if hits.get(row).is_some_and(|&hit| Item::of(index, hit) == *item) {
        return Some(row);
    }
    find_row(index, hits, sort, item)
}

/// A save running on a worker thread.
struct Saving {
    done: std::sync::mpsc::Receiver<crate::preview::SaveDone>,
    /// What to do once it succeeds.
    then: Option<Pending>,
}

/// A look for drives on a worker thread: a disk that has to spin up, or a faulty one, can take
/// seconds to answer.
struct DriveSearch {
    found: std::sync::mpsc::Receiver<Vec<Drive>>,
    /// Re-index every included drive afterwards (F5), not only those without an index.
    reindex: bool,
}

/// An elevated launch of the external editor waiting for the user's confirmation.
struct EditorConfirm {
    /// The editor command line; its arguments are passed to the program.
    command: String,
    file: PathBuf,
    /// The program the editor command resolved to, which is what runs once confirmed.
    program: Result<PathBuf, String>,
}

/// What closing the window comes to, once no edits stand in the way.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum CloseStep {
    Exit,
    Hide,
    /// Say once that Anything keeps running, before hiding for the first time.
    NoticeThenHide,
}

/// The notice only makes sense on a window the user can see and has just closed; anything else
/// (an outside close of a hidden window) must not use it up unseen.
fn close_step(has_background: bool, quitting: bool, notice_shown: bool, window_visible: bool) -> CloseStep {
    if !has_background || quitting {
        CloseStep::Exit
    } else if notice_shown || !window_visible {
        CloseStep::Hide
    } else {
        CloseStep::NoticeThenHide
    }
}

/// Takes a press of `key` without Ctrl, Cmd or Alt. egui's own `consume_key` lets Alt pass as no
/// modifier, which made Alt+F4 an F4 as well. With Shift, the keys that move select text instead.
pub fn take_plain_key(input: &mut egui::InputState, key: Key) -> bool {
    let moves = matches!(key, Key::ArrowDown | Key::ArrowUp | Key::PageDown | Key::PageUp);
    let mut taken = false;
    input.events.retain(|event| {
        let hit = matches!(event, egui::Event::Key { key: pressed_key, modifiers, pressed: true, .. }
            if *pressed_key == key && !modifiers.alt && !(moves && modifiers.shift) && modifiers.matches_logically(Modifiers::NONE));
        taken |= hit;
        !hit
    });
    taken
}

/// Where Tab takes the keyboard focus in the main window.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum TabMove {
    /// From the search box to the results.
    ToResults,
    /// From the results back to the search box, with its text selected.
    ToSearchBox,
}

/// Takes a plain Tab for switching between the search box and the results, in place of egui's own
/// focus traversal. Any other focused text field (the preview text, the inline editor) keeps it.
fn take_tab(ctx: &egui::Context) -> Option<TabMove> {
    let search_box = egui::Id::unique(SEARCH_BOX_ID);
    let tab_move = if ctx.memory(|m| m.has_focus(search_box)) {
        TabMove::ToResults
    } else if ctx.text_edit_focused() {
        return None;
    } else {
        TabMove::ToSearchBox
    };
    if !ctx.input_mut(|i| take_plain_key(i, Key::Tab)) {
        return None;
    }
    ctx.memory_mut(|m| {
        // egui read the Tab when the pass began and would hand the focus to the next widget.
        m.move_focus(egui::FocusDirection::None);
        match tab_move {
            TabMove::ToResults => m.surrender_focus(search_box),
            TabMove::ToSearchBox => m.request_focus(search_box),
        }
    });
    Some(tab_move)
}

/// The focused text field, if it is one that gets the keys itself: any but the search box and the
/// read-only preview text.
fn typing_in(ctx: &egui::Context) -> Option<egui::Id> {
    let id = ctx.memory(|m| m.focused())?;
    let own_keys = ctx.text_edit_focused() && id != egui::Id::unique(SEARCH_BOX_ID) && id != egui::Id::unique(PREVIEW_TEXT_ID);
    own_keys.then_some(id)
}

/// Takes an Esc meant for the window itself. One that closes an open menu, or that leaves the
/// text field `was_typing_in` had at the end of the last pass, is only for those: egui has already
/// taken the focus from the field when the pass begins, and still needs the key for the menu.
fn take_escape(ctx: &egui::Context, was_typing_in: Option<egui::Id>) -> bool {
    let left_field = was_typing_in.is_some_and(|id| ctx.memory(|m| m.had_focus_last_frame(id) && !m.has_focus(id)));
    !left_field && !egui::Popup::is_any_open(ctx) && ctx.input_mut(|i| take_plain_key(i, Key::Escape))
}

/// Selects all of `text` in the text field `id`, so typing replaces it.
fn select_all_text(ctx: &egui::Context, id: egui::Id, text: &str) {
    let mut state = egui::TextEdit::load_state(ctx, id).unwrap_or_default();
    let all = egui::text::CCursorRange::two(egui::text::CCursor::new(0), egui::text::CCursor::new(text.chars().count()));
    state.cursor.set_char_range(Some(all));
    state.store(ctx, id);
}

/// What becomes of the text in the settings' hotkey field.
#[derive(Clone, PartialEq, Eq, Debug)]
enum HotkeyEdit {
    /// The user is still typing.
    Wait,
    /// The hotkey in effect stays as it is: the field shows it again, nothing is registered.
    Keep,
    /// Register this hotkey.
    Apply(Hotkey),
    /// The text is no hotkey, for this reason.
    Invalid(String),
}

/// The field is settled when it loses the focus, or when Settings closes: that takes the field
/// away without it ever losing the focus, and a hotkey typed there would stay on display without
/// being registered. Text that is no hotkey then gives way to the hotkey in effect, as nothing is
/// left to say what is wrong with it.
///
/// Registering again the hotkey that is already registered would lose a press made meanwhile, so
/// an unchanged hotkey that works is kept. One that does not work is registered again when the
/// user leaves the field with it, in case whatever held it has let go, but not on every close.
fn hotkey_edit(text: &str, in_effect: Hotkey, works: bool, lost_focus: bool, settings_closed: bool) -> HotkeyEdit {
    if !lost_focus && !settings_closed {
        return HotkeyEdit::Wait;
    }
    match Hotkey::parse(text) {
        Ok(hotkey) if hotkey == in_effect && (works || !lost_focus) => HotkeyEdit::Keep,
        Ok(hotkey) => HotkeyEdit::Apply(hotkey),
        Err(_) if settings_closed => HotkeyEdit::Keep,
        Err(e) => HotkeyEdit::Invalid(e),
    }
}

/// The search options to remember. `Shift+Enter` in the bar switches the main window to the
/// default options, to show the bar's results; that lasts for the session, and the user's own
/// options are still the ones saved, unless the user changes an option in the meantime.
fn options_to_save(options: SearchOptions, before_bar: Option<SearchOptions>) -> SearchOptions {
    match before_bar {
        Some(own) if options == SearchOptions::default() => own,
        _ => options,
    }
}

/// The editor command the user chose, if any: `saved` is what is stored under [`KEY_EDITOR`], and
/// `in_use` under [`KEY_EDITOR_IN_USE`]. The latter can be a default nobody chose: the platform's
/// own is taken for one, so that the environment variables are looked at again.
fn chosen_editor(saved: Option<String>, in_use: Option<String>) -> Option<String> {
    saved
        .or_else(|| in_use.filter(|editor| editor != actions::FALLBACK_EDITOR))
        .filter(|editor| !editor.trim().is_empty())
}

/// The editor command to store: none while it is the default, which can change with the
/// environment.
fn editor_to_save<'a>(editor: &'a str, default: &str) -> &'a str {
    if editor.trim() == default.trim() { "" } else { editor }
}

#[derive(Clone, Copy)]
enum RowAction {
    Open,
    Reveal,
    Properties,
    EditInline,
    EditExternal,
    CopyPath,
    CopyName,
}

pub struct AnythingApp {
    indexer: Indexer,
    searcher: Searcher,
    drives: Vec<Drive>,
    drive_search: Option<DriveSearch>,
    /// Latest snapshot of all indexed volumes.
    index: Index,

    query: String,
    options: SearchOptions,
    /// The user's own options while the default ones of a query from the bar stand in for them.
    options_before_bar: Option<SearchOptions>,
    sort: Sort,
    /// The latest search.
    submitted: Searched,
    /// The search `hits` answer, with the order they are in. While it is the one the window asks
    /// for, a search still running only repeats it on a newer index, and the rows can be acted on.
    answered: Searched,
    needs_search: bool,
    /// The window is shown (not hidden in the notification area or minimized). Searches wait
    /// until it is: a drive followed live publishes a new index every few seconds, and searching
    /// each one for nobody would keep a core busy.
    window_visible: bool,
    latest_generation: u64,
    searching: bool,
    search_error: Option<String>,
    search_time: Duration,
    /// Snapshot the current `hits` refer to.
    shown: Index,
    hits: Arc<Vec<Hit>>,

    selected: Option<Hit>,
    selected_row: Option<usize>,
    selected_item: Option<Item>,
    /// The selected item left the results of the query it was selected in (deleted, renamed).
    selection_lost: bool,
    /// The result clicked last: a double-click opens it only if both clicks were on it.
    last_clicked: Option<Item>,
    /// What the context menu, if one is open, was opened on.
    row_menu: Option<RowMenu>,
    scroll_to_selected: bool,
    visible_rows: usize,

    show_preview: bool,
    preview: Option<Preview>,
    preview_loader: PreviewLoader,
    preview_request: Option<PathBuf>,
    edit_when_ready: bool,
    /// The preview being read replaces the edit in the pane (Reload from disk).
    reloading: bool,
    pending: Option<Pending>,
    saving: Option<Saving>,
    /// The NTFS helper being started (UAC prompt, connection).
    helper_start: Option<std::sync::mpsc::Receiver<std::io::Result<MftHelper>>>,
    allow_close: bool,
    /// Holds up the end of the session, and quitting on macOS, while there are unsaved edits.
    session_end: Option<SessionEnd>,
    /// The user asked to exit, as opposed to closing the window while the tray icon stays.
    quitting: bool,

    quick_bar: Arc<Mutex<QuickBar>>,
    bar_signals: Arc<BarSignals>,
    /// Queries the bar hands over to this window.
    from_bar: crossbeam_channel::Receiver<String>,
    /// The hotkey and tray icon. While this exists, closing the window hides it.
    background: Option<Background>,
    quick_search: bool,
    /// The hotkey in the settings field, possibly half-typed.
    hotkey_text: String,
    /// Why the text in the hotkey field is no hotkey.
    hotkey_text_error: Option<String>,
    /// The last valid hotkey that was asked for.
    hotkey: Hotkey,
    /// Why quick search or its hotkey does not work.
    hotkey_error: Option<String>,
    /// The notice about keeping running is open.
    close_notice: bool,
    close_notice_shown: bool,

    editor: String,
    /// Elevated only: the editor command the user agreed to run as administrator this session,
    /// and the program it resolved to then. The command comes from settings or the environment,
    /// which unelevated code can change.
    editor_confirmed: Option<(String, PathBuf)>,
    /// Elevated only: a file waiting for that confirmation before it opens in the editor.
    editor_confirm: Option<EditorConfirm>,
    /// Failures of shell actions (open, show in folder, properties), which run on worker threads.
    shell_errors: (std::sync::mpsc::Sender<String>, std::sync::mpsc::Receiver<String>),
    /// Elevated only: editor commands resolved on a worker thread, as `PATH` can name slow or dead
    /// shares; each waits there for the confirmation.
    editor_resolved: (std::sync::mpsc::Sender<EditorConfirm>, std::sync::mpsc::Receiver<EditorConfirm>),
    excluded: BTreeSet<char>,
    max_age_minutes: u64,
    show_settings: bool,
    /// Settings was shown on the last pass, so that closing it, however it happens, is noticed.
    settings_shown: bool,
    show_help: bool,
    focus_search: bool,
    /// The text field that had the focus and gets the keys itself, at the end of the last pass.
    was_typing_in: Option<egui::Id>,
    /// The status message, and since when it has been on screen.
    status: Option<(String, Option<Instant>)>,
    /// Wakes the window to show a status message.
    egui_ctx: egui::Context,
    /// The edit session whose state the inline editor holds ([`Preview::edit_session`]).
    editor_session: u64,
    /// Ctrl+S was pressed this frame; saved after the editor has taken the frame's input.
    save_shortcut: bool,
}

impl AnythingApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let mut app = Self::with_drives(cc, fixed_drives());
        // The hotkey and tray icon exist on Windows only.
        if app.quick_search && cfg!(windows) {
            app.start_background(&cc.egui_ctx);
        }
        app
    }

    /// The app with the stored settings, indexing those of `drives` that are not left out.
    fn with_drives(cc: &eframe::CreationContext<'_>, drives: Vec<Drive>) -> Self {
        let get = |key: &str| cc.storage.and_then(|s| s.get_string(key));
        let editor = chosen_editor(get(KEY_EDITOR), get(KEY_EDITOR_IN_USE)).unwrap_or_else(actions::default_editor);
        let excluded: BTreeSet<char> = get(KEY_EXCLUDED).unwrap_or_default().chars().filter(|&c| is_volume_id(c)).collect();
        // Clamped like the settings field, so an edited value cannot overflow the duration.
        let max_age_minutes = get(KEY_MAX_AGE).and_then(|s| s.parse().ok()).unwrap_or(60).min(MAX_AGE_LIMIT_MINUTES);
        let show_preview = get(KEY_PREVIEW).is_none_or(|s| s == "1");
        let flags = get(KEY_OPTIONS).unwrap_or_default();
        let options = SearchOptions {
            match_case: flags.contains('c'),
            match_path: flags.contains('p'),
            regex: flags.contains('r'),
        };
        let sort = get(KEY_SORT).map(|s| decode_sort(&s)).unwrap_or_default();

        let ctx = cc.egui_ctx.clone();
        let searcher = Searcher::new(move || ctx.request_repaint());
        let ctx = cc.egui_ctx.clone();
        let mut indexer = Indexer::new(move || ctx.request_repaint());
        let ctx = cc.egui_ctx.clone();
        let preview_loader = PreviewLoader::new(move || ctx.request_repaint());

        let included: Vec<Drive> = drives.iter().filter(|d| !excluded.contains(&d.letter)).cloned().collect();
        indexer.start(included, Duration::from_secs(max_age_minutes * 60), false);

        let quick_search = get(KEY_QUICK_SEARCH).is_none_or(|s| s == "1");
        let hotkey = get(KEY_HOTKEY)
            .and_then(|s| Hotkey::parse(&s).ok())
            .unwrap_or_else(|| Hotkey::parse(DEFAULT_HOTKEY).expect("the default is valid"));
        let bar_signals = Arc::new(BarSignals::default());
        let (to_main, from_bar) = crossbeam_channel::unbounded();
        let shell_errors = std::sync::mpsc::channel();
        let quick_bar = Arc::new(Mutex::new(QuickBar::new(
            cc.egui_ctx.clone(),
            Arc::clone(&bar_signals),
            to_main,
            shell_errors.0.clone(),
        )));

        let nothing_searched = Searched { query: String::new(), options, sort };
        AnythingApp {
            indexer,
            searcher,
            drives,
            drive_search: None,
            index: Index::default(),
            query: String::new(),
            options,
            options_before_bar: None,
            sort,
            submitted: nothing_searched.clone(),
            answered: nothing_searched,
            needs_search: true,
            window_visible: true,
            latest_generation: 0,
            searching: false,
            search_error: None,
            search_time: Duration::ZERO,
            shown: Index::default(),
            hits: Arc::new(Vec::new()),
            selected: None,
            selected_row: None,
            selected_item: None,
            selection_lost: false,
            last_clicked: None,
            row_menu: None,
            scroll_to_selected: false,
            visible_rows: 20,
            show_preview,
            preview: None,
            preview_loader,
            preview_request: None,
            edit_when_ready: false,
            reloading: false,
            pending: None,
            saving: None,
            helper_start: None,
            allow_close: false,
            session_end: SessionEnd::watch(cc),
            quitting: false,
            quick_bar,
            bar_signals,
            from_bar,
            background: None,
            quick_search,
            hotkey_text: hotkey.to_string(),
            hotkey_text_error: None,
            hotkey,
            hotkey_error: None,
            close_notice: false,
            close_notice_shown: get(KEY_CLOSE_NOTICE_SHOWN).is_some_and(|s| s == "1"),
            editor,
            editor_confirmed: None,
            editor_confirm: None,
            shell_errors,
            editor_resolved: std::sync::mpsc::channel(),
            excluded,
            max_age_minutes,
            show_settings: false,
            settings_shown: false,
            show_help: false,
            focus_search: true,
            was_typing_in: None,
            status: None,
            egui_ctx: cc.egui_ctx.clone(),
            editor_session: 0,
            save_shortcut: false,
        }
    }

    // ── Quick search and the background window ──

    fn start_background(&mut self, ctx: &egui::Context) {
        match Background::start(self.hotkey, ctx.clone(), Arc::clone(&self.bar_signals)) {
            Ok(background) => self.background = Some(background),
            Err(e) => self.hotkey_error = Some(format!("Quick search is not available: {e}")),
        }
    }

    /// Settles the hotkey field once it has lost the focus or Settings has closed.
    fn apply_hotkey_text(&mut self, lost_focus: bool, settings_closed: bool) {
        let works = self.hotkey_error.is_none();
        match hotkey_edit(&self.hotkey_text, self.hotkey, works, lost_focus, settings_closed) {
            HotkeyEdit::Wait => {}
            HotkeyEdit::Keep => {
                self.hotkey_text = self.hotkey.to_string();
                self.hotkey_text_error = None;
            }
            HotkeyEdit::Apply(hotkey) => {
                self.hotkey = hotkey;
                self.hotkey_text = hotkey.to_string();
                self.hotkey_text_error = None;
                // Without the background thread, the error says why that is not running.
                if let Some(background) = &self.background {
                    self.hotkey_error = None;
                    background.set_hotkey(hotkey);
                }
            }
            HotkeyEdit::Invalid(e) => self.hotkey_text_error = Some(e),
        }
    }

    fn show_main(&mut self, ctx: &egui::Context) {
        ctx.send_viewport_cmd_to(egui::ViewportId::ROOT, egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd_to(egui::ViewportId::ROOT, egui::ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd_to(egui::ViewportId::ROOT, egui::ViewportCommand::Focus);
        self.focus_search = true;
    }

    /// Edits that would be lost if the program ended now.
    fn has_unsaved(&self) -> bool {
        self.saving.is_some() || self.preview.as_ref().is_some_and(|p| p.dirty)
    }

    /// Asks about the unsaved edits that have just held up signing out or shutting down (or on
    /// macOS, where that cannot be told apart, quitting from the Dock).
    fn handle_session_end(&mut self, ctx: &egui::Context) {
        let Some(session_end) = &self.session_end else { return };
        if !session_end.take_refused() {
            return;
        }
        if cfg!(target_os = "macos") {
            self.quit(ctx);
            return;
        }
        if !self.has_unsaved() {
            return;
        }
        self.show_main(ctx);
        if let Some(saving) = self.saving.as_mut() {
            // Asks again only if there is something left to ask once the save has finished.
            saving.then.get_or_insert(Pending::SessionEnd);
        } else if self.pending.is_none() {
            self.pending = Some(Pending::SessionEnd);
        }
    }

    /// Tells the hook on the window whether the Windows session may end.
    fn update_session_end(&self) {
        if let Some(session_end) = &self.session_end {
            session_end.set_unsaved(self.has_unsaved());
        }
    }

    /// Exits the program. Unsaved edits need the window, to ask about them.
    fn quit(&mut self, ctx: &egui::Context) {
        self.quitting = true;
        if self.has_unsaved() {
            self.show_main(ctx);
        }
        ctx.send_viewport_cmd_to(egui::ViewportId::ROOT, egui::ViewportCommand::Close);
    }

    /// Finishes closing the window, now that no edits stand in the way.
    fn close_window(&mut self, ctx: &egui::Context) {
        match close_step(self.background.is_some(), self.quitting, self.close_notice_shown, self.window_visible) {
            CloseStep::Exit => {
                self.allow_close = true;
                ctx.send_viewport_cmd_to(egui::ViewportId::ROOT, egui::ViewportCommand::Close);
            }
            CloseStep::Hide => ctx.send_viewport_cmd_to(egui::ViewportId::ROOT, egui::ViewportCommand::Visible(false)),
            CloseStep::NoticeThenHide => self.close_notice = true,
        }
    }

    /// Says once, the first time closing the window would hide it, that Anything keeps running and
    /// how to quit. It is a dialog rather than a tray balloon, because Windows drops those silently
    /// while notifications are off, which would use up the only time this is shown.
    fn close_notice_modal(&mut self, ctx: &egui::Context) {
        if !self.close_notice {
            return;
        }
        let mut keep_running = false;
        let mut exit = false;
        let modal = egui::Modal::new(egui::Id::unique("close-notice")).show(ctx, |ui| {
            ui.set_width(440.0);
            ui.heading("Anything keeps running");
            ui.label(format!(
                "Closing the window keeps Anything in the notification area, so {} can open quick search from anywhere.",
                self.hotkey
            ));
            if let Some(err) = &self.hotkey_error {
                ui.add_space(4.0);
                ui.colored_label(ui.visuals().error_fg_color, format!("{err}. Choose another hotkey in File > Settings."));
            }
            ui.add_space(4.0);
            ui.label("To quit, use File > Exit or right-click the icon. To close normally instead, turn off quick search in File > Settings.");
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                keep_running = ui.button("Keep running").clicked();
                exit = ui.button("Exit now").clicked();
            });
        });
        // Dismissing it leaves the window open and answers nothing, so it can ask again.
        if modal.should_close() && !keep_running && !exit {
            self.close_notice = false;
        }
        if keep_running || exit {
            self.close_notice = false;
            self.close_notice_shown = true;
        }
        if exit {
            self.quit(ctx);
        } else if keep_running {
            self.close_window(ctx);
        }
    }

    fn handle_close_request(&mut self, ctx: &egui::Context) {
        if !ctx.input(|i| i.viewport().close_requested()) || self.allow_close {
            return;
        }
        if let Some(saving) = self.saving.as_mut() {
            // Close once the save in progress has finished.
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            saving.then = Some(Pending::Close);
        } else if self.preview.as_ref().is_some_and(|p| p.dirty) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.pending = Some(Pending::Close);
            // Closed from outside while hidden (`taskkill`): the question needs the window.
            self.show_main(ctx);
        } else if self.background.is_some() && !self.quitting {
            // Only the window goes away; the hotkey and the tray icon stay.
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.close_window(ctx);
        }
    }

    /// Keeps the program open when the pass that would end it has taken the first character of an
    /// edit, or started a save: whether to close was decided before that.
    fn keep_open_for_edits(&mut self, ctx: &egui::Context) {
        let ends = self.allow_close || self.quitting || self.background.is_none();
        if !ends || !self.has_unsaved() || !ctx.input(|i| i.viewport().close_requested()) {
            return;
        }
        self.allow_close = false;
        ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        match self.saving.as_mut() {
            Some(saving) => saving.then = Some(Pending::Close),
            None => self.pending = Some(Pending::Close),
        }
        ctx.request_repaint();
    }

    fn poll_background(&mut self, ctx: &egui::Context) {
        if self.options != SearchOptions::default() {
            // The user has chosen options again since a query came from the bar.
            self.options_before_bar = None;
        }
        while let Ok(query) = self.from_bar.try_recv() {
            // The bar searches with the default options, so this shows the same results. They
            // stand in for the user's own only in this session: those are still what is saved.
            if self.options != SearchOptions::default() {
                self.options_before_bar = Some(self.options);
            }
            self.options = SearchOptions::default();
            self.query = query;
            self.submit_search();
            self.show_main(ctx);
        }
        while let Some(background) = &self.background {
            let event = match background.events.try_recv() {
                Ok(event) => event,
                Err(crossbeam_channel::TryRecvError::Empty) => break,
                Err(crossbeam_channel::TryRecvError::Disconnected) => {
                    // No tray icon or hotkey is left to bring a hidden window back.
                    self.background = None;
                    self.hotkey_error = Some("Quick search stopped unexpectedly. Turn it off and on to restart it.".into());
                    self.show_main(ctx);
                    break;
                }
            };
            match event {
                hotkey::Event::ShowMain => self.show_main(ctx),
                hotkey::Event::Quit => self.quit(ctx),
                hotkey::Event::HotkeyRegistered(result) => {
                    if let Err(e) = &result {
                        self.set_status(e.clone());
                    }
                    self.hotkey_error = result.err();
                }
            }
        }
    }

    /// Tells the bar about a new snapshot of the index.
    fn publish_index(&self) {
        self.quick_bar.lock().unwrap_or_else(|e| e.into_inner()).set_index(self.index.clone());
    }

    fn set_status(&mut self, msg: impl Into<String>) {
        self.status = Some((msg.into(), None));
        self.egui_ctx.request_repaint();
    }

    fn max_age(&self) -> Duration {
        Duration::from_secs(self.max_age_minutes * 60)
    }

    fn included_drives(&self) -> Vec<Drive> {
        self.drives.iter().filter(|d| !self.excluded.contains(&d.letter)).cloned().collect()
    }

    /// The included drives that have no index and no job making one: just included, attached or
    /// swapped for another disk.
    fn unindexed_drives(&self) -> Vec<Drive> {
        let status = self.indexer.status.lock().unwrap_or_else(|e| e.into_inner());
        self.included_drives().into_iter().filter(|d| !status.contains_key(&d.letter)).collect()
    }

    // ── Background results ──

    fn poll(&mut self) {
        while let Some(update) = self.indexer.next_update() {
            match update {
                Update::Ready(volume) => {
                    if self.excluded.contains(&volume.letter) {
                        continue;
                    }
                    self.index = self.index.with_volume(volume);
                }
                Update::Replaced(drive) => self.index = replace_drive(&mut self.drives, &self.index, drive),
            }
            self.needs_search = true;
            self.publish_index();
        }

        while let Ok(res) = self.searcher.results.try_recv() {
            if res.generation != self.latest_generation {
                continue;
            }
            if let Some(item) = &self.selected_item
                && res.error.is_none()
                && res.select.as_ref() != Some(item)
            {
                // Selected while the search ran, which looked for the item selected before.
                self.latest_generation = self.searcher.find_again(res, item.clone());
                continue;
            }
            self.searching = false;
            if let Some(err) = res.error {
                // Keep the previous results visible while the query is being typed.
                self.search_error = Some(err);
                continue;
            }
            self.search_error = None;
            self.search_time = res.elapsed;
            self.hits = res.hits;
            self.shown = res.index;
            let same_query = self.answered.query == self.submitted.query && self.answered.options == self.submitted.options;
            self.answered = self.submitted.clone();
            let had_selection = self.selected_item.is_some();
            self.restore_selection(res.row);
            // A new query starts without a selection if its results do not have the item.
            self.selection_lost = same_query && (self.selection_lost || had_selection && self.selected_item.is_none());
        }

        if let Some(preview) = self.preview_loader.poll()
            && self.preview_request.as_ref() == Some(&preview.path)
        {
            self.preview_request = None;
            if std::mem::take(&mut self.reloading) && !matches!(preview.content, Content::Text { .. }) {
                // The edit in the pane is all there is of the text then.
                let why = if let Content::Message(why) = &preview.content { why.as_str() } else { "It is no longer a text file." };
                self.set_status(format!("Not reloaded, your changes are still here. {why}"));
                return;
            }
            let edit = std::mem::take(&mut self.edit_when_ready);
            let whole = !preview.needs_full_read();
            let preview = self.preview.insert(preview);
            if edit && !whole {
                self.start_edit();
            } else if edit && let Err(e) = preview.begin_edit() {
                self.set_status(e);
            }
        }

        if self.needs_search && self.window_visible {
            self.needs_search = false;
            self.searching = true;
            self.submitted = Searched { query: self.query.clone(), options: self.options, sort: self.sort };
            let select = self.selected_item.clone();
            self.latest_generation = self.searcher.submit_selecting(self.index.clone(), &self.query, self.options, self.sort, select);
        }
    }

    /// Selects the previously selected item in the new results, where the searcher found it in
    /// `row`.
    fn restore_selection(&mut self, row: Option<usize>) {
        self.selected = None;
        self.selected_row = None;
        if self.selected_item.is_none() {
            return;
        }
        match row {
            Some(row) => {
                self.selected_row = Some(row);
                self.selected = Some(self.hits[row]);
            }
            None => {
                self.selected_item = None;
                // Unsaved changes and conflicts stay reachable in the preview pane.
                if !self.preview.as_ref().is_some_and(|p| p.editing && (p.dirty || p.conflict.is_some())) {
                    self.preview = None;
                    self.preview_request = None;
                    self.edit_when_ready = false;
                }
            }
        }
    }

    /// The preview pane cannot be hidden while it edits, or while an edit waits for the whole
    /// file to be read: once editing started, nothing could show the pane again.
    fn pane_locked(&self) -> bool {
        self.edit_when_ready || self.preview.as_ref().is_some_and(|p| p.editing)
    }

    fn submit_search(&mut self) {
        self.needs_search = true;
    }

    // ── Selection ──

    fn request_select(&mut self, row: usize) {
        if row >= self.hits.len() {
            return;
        }
        let same = self.selected_row == Some(row);
        if !same && self.saving.is_some() {
            self.set_status("Still saving…");
            return;
        }
        if !same && self.preview.as_ref().is_some_and(|p| p.dirty) {
            self.pending = Some(Pending::Select(Item::of(&self.shown, self.hits[row])));
            return;
        }
        self.select(row);
    }

    fn select(&mut self, row: usize) {
        let hit = self.hits[row];
        self.selected = Some(hit);
        self.selected_row = Some(row);
        self.selected_item = Some(Item::of(&self.shown, hit));
        self.selection_lost = false;
        self.scroll_to_selected = true;
        self.load_preview();
    }

    /// Selects the item a pending selection named, wherever the latest results put it.
    fn select_pending(&mut self, item: &Item) {
        if let Some(row) = find_row(&self.shown, &self.hits, self.answered.sort, item) {
            self.select(row);
        }
    }

    fn load_preview(&mut self) {
        if !self.show_preview {
            return;
        }
        let Some(hit) = self.selected else { return };
        let v = self.shown.volume(hit.vol);
        let path = fs_path(&v.full_path(hit.idx));
        if self.preview.as_ref().is_some_and(|p| p.path == path || p.dirty)
            || self.preview_request.as_ref() == Some(&path)
        {
            return;
        }
        self.request_preview(path, v.entry(hit.idx).is_dir());
    }

    fn request_preview(&mut self, path: PathBuf, is_dir: bool) {
        self.preview = None;
        self.edit_when_ready = false;
        self.reloading = false;
        self.preview_request = Some(path.clone());
        self.preview_loader.submit(path, is_dir);
    }

    /// Reads the file being edited again. The edit stays until the file has been read.
    fn reload(&mut self, path: PathBuf) {
        self.edit_when_ready = false;
        self.reloading = true;
        self.preview_request = Some(path.clone());
        self.preview_loader.submit(path, false);
    }

    /// Starts editing the file in the preview. It is read again first, in full and on the preview
    /// thread (the current preview stays visible): the file may have changed since it was selected,
    /// and edits to the old text could only be saved over the new one. Editing starts when it arrives.
    fn start_edit(&mut self) {
        let Some(p) = self.preview.as_mut() else { return };
        if p.editing || !p.can_edit() {
            // Goes on with the edit, or says why there is none.
            if let Err(e) = p.begin_edit() {
                self.set_status(e);
            }
            return;
        }
        let (path, long) = (p.path.clone(), p.needs_full_read());
        self.preview_request = Some(path.clone());
        self.preview_loader.submit_edit(path);
        self.edit_when_ready = true;
        if long {
            self.set_status("Reading the whole file for editing…");
        }
    }

    fn run_action(&mut self, action: RowAction, ctx: &egui::Context) {
        let Some(hit) = self.selected else { return };
        let v = self.shown.volume(hit.vol);
        let full = v.full_path(hit.idx);
        // File-system calls (preview, edit) use the verbatim path; the shell and external programs
        // only take plain paths, so items Win32 would resolve to another file are refused (FC-15).
        let path = fs_path(&full);
        let shell_path = if cfg!(windows) && win32_alias(&full) {
            Err(std::io::Error::other(
                "the name ends in a dot or space or is a device name, so Windows would open a different item",
            ))
        } else {
            Ok(PathBuf::from(&full))
        };
        let name = v.name(hit.idx).to_string();
        let result = match action {
            // The shell can block for seconds (slow share, placeholder, handler load): worker thread.
            RowAction::Open => shell_path.and_then(|p| self.shell_in_background(ctx, move || actions::open(&p))),
            RowAction::Reveal => shell_path.and_then(|p| self.shell_in_background(ctx, move || actions::reveal(&p))),
            RowAction::Properties => shell_path.and_then(|p| self.shell_in_background(ctx, move || actions::properties(&p))),
            RowAction::EditExternal => shell_path.and_then(|p| {
                let editor = self.editor.clone();
                if !self.indexer.elevated {
                    // Resolving looks through every PATH directory, which can hang on a dead
                    // share, so it runs on the worker thread with the launch.
                    return self.shell_in_background(ctx, move || {
                        let program = actions::editor_program(&editor)?;
                        actions::edit_with(&program, &editor, &p)
                    });
                }
                // Elevated, the editor would run as administrator: confirm the command first, once
                // it has resolved (FC-18). The program confirmed is the program launched.
                let resolved = self.editor_resolved.0.clone();
                let repaint = ctx.clone();
                actions::in_background(
                    move || {
                        let program = actions::editor_program(&editor).map_err(|e| e.to_string());
                        let _ = resolved.send(EditorConfirm { command: editor, file: p, program });
                        repaint.request_repaint();
                        Ok(())
                    },
                    |_| {},
                )
            }),
            RowAction::CopyPath => {
                ctx.copy_text(full.clone());
                self.set_status("Copied full path");
                Ok(())
            }
            RowAction::CopyName => {
                ctx.copy_text(name);
                self.set_status("Copied name");
                Ok(())
            }
            RowAction::EditInline => {
                if !self.show_preview {
                    self.show_preview = true;
                    self.load_preview();
                }
                if self.preview_request.as_ref() == Some(&path) {
                    self.edit_when_ready = true;
                }
                if self.preview.as_ref().is_some_and(|p| p.path == path) {
                    self.start_edit();
                }
                Ok(())
            }
        };
        if let Err(e) = result {
            self.set_status(format!("Failed: {e}"));
        }
    }

    /// Runs a shell action on a worker thread; a failure reaches the status bar through
    /// [`Self::poll_shell`].
    fn shell_in_background(
        &self,
        ctx: &egui::Context,
        action: impl FnOnce() -> std::io::Result<()> + Send + 'static,
    ) -> std::io::Result<()> {
        let errors = self.shell_errors.0.clone();
        let repaint = ctx.clone();
        actions::in_background(action, move |result| {
            if let Err(e) = result {
                let _ = errors.send(e.to_string());
                repaint.request_repaint();
            }
        })
    }

    fn poll_shell(&mut self, ctx: &egui::Context) {
        while let Ok(e) = self.shell_errors.1.try_recv() {
            self.set_status(format!("Failed: {e}"));
        }
        while let Ok(confirm) = self.editor_resolved.1.try_recv() {
            // A command that now resolves to another program is asked about again.
            let confirmed = self.editor_confirmed.as_ref().is_some_and(|(command, confirmed)| {
                *command == confirm.command && confirm.program.as_ref().is_ok_and(|p| p == confirmed)
            });
            match confirm {
                EditorConfirm { command, file, program: Ok(program) } if confirmed => {
                    if let Err(e) = self.shell_in_background(ctx, move || actions::edit_with(&program, &command, &file)) {
                        self.set_status(format!("Failed: {e}"));
                    }
                }
                confirm => self.editor_confirm = Some(confirm),
            }
        }
    }

    /// Re-indexes every included drive, after looking for drives again: one attached since
    /// startup is added, and one that is gone is dropped from the index and the drive list.
    fn rescan(&mut self) {
        self.find_drives(true);
        if self.drive_search.is_some() {
            self.set_status("Re-indexing all drives…");
        }
    }

    /// Starts looking for drives, unless that is still going on. [`Self::poll_drives`] then
    /// re-indexes every included drive, or indexes only those that have no index yet.
    fn find_drives(&mut self, reindex: bool) {
        if let Some(search) = &mut self.drive_search {
            search.reindex |= reindex;
            return;
        }
        let (tx, found) = std::sync::mpsc::channel();
        let repaint = self.egui_ctx.clone();
        let spawned = std::thread::Builder::new().name("find drives".into()).spawn(move || {
            let _ = tx.send(fixed_drives());
            repaint.request_repaint();
        });
        match spawned {
            Ok(_) => self.drive_search = Some(DriveSearch { found, reindex }),
            Err(e) => self.set_status(format!("Could not look for drives: {e}")),
        }
    }

    fn poll_drives(&mut self) {
        let Some(search) = &self.drive_search else { return };
        let found = match search.found.try_recv() {
            Ok(found) => found,
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.drive_search = None;
                self.set_status("Could not look for drives");
                return;
            }
        };
        let reindex = search.reindex;
        self.drive_search = None;
        self.apply_drives(found);
        let drives = if reindex { self.included_drives() } else { self.unindexed_drives() };
        self.indexer.start(drives, self.max_age(), reindex);
    }

    /// Takes over the drives found, and drops the index and status of those that are gone or that
    /// are another disk now.
    fn apply_drives(&mut self, found: Vec<Drive>) {
        let (drives, gone) = refresh_drives(&self.drives, found);
        for &letter in &gone {
            self.indexer.remove(letter);
            self.index = self.index.without_volume(letter);
        }
        self.drives = drives;
        if !gone.is_empty() {
            self.publish_index();
            self.submit_search();
        }
    }

    /// Starts the elevated NTFS helper (UAC prompt) on a background thread. The window keeps
    /// running without administrator rights (FC-18); NTFS drives are re-indexed once it is up.
    fn start_fast_indexing(&mut self, ctx: &egui::Context) {
        if self.helper_start.is_some() {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let repaint = ctx.clone();
        let spawned = std::thread::Builder::new().name("start NTFS helper".into()).spawn(move || {
            let _ = tx.send(MftHelper::launch());
            repaint.request_repaint();
        });
        match spawned {
            Ok(_) => {
                self.helper_start = Some(rx);
                self.set_status("Starting the NTFS helper…");
            }
            Err(e) => self.set_status(format!("Could not start the NTFS helper: {e}")),
        }
    }

    fn poll_helper_start(&mut self) {
        let Some(rx) = &self.helper_start else { return };
        let result = match rx.try_recv() {
            Ok(result) => result,
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => Err(std::io::Error::other("the start thread stopped")),
        };
        self.helper_start = None;
        match result {
            Ok(helper) => {
                self.indexer.set_mft_helper(helper);
                // Only NTFS drives are read differently now; the others keep their index.
                let drives: Vec<Drive> = self.included_drives().into_iter().filter(Drive::is_ntfs).collect();
                self.indexer.start(drives, self.max_age(), true);
                self.set_status("Fast NTFS indexing is on: re-indexing NTFS drives…");
            }
            Err(e) => self.set_status(format!("Fast NTFS indexing is not available: {e}")),
        }
    }

    /// Starts saving the edit buffer on a worker thread, so the window stays responsive while
    /// the file is checked, backed up, written and flushed (FC-13). `then` runs once the save
    /// succeeds (switching to another result, or closing).
    fn save_edit(&mut self, force: bool, then: Option<Pending>, ctx: &egui::Context) {
        if self.saving.is_some() {
            self.set_status("Still saving…");
            return;
        }
        let Some(p) = self.preview.as_ref() else { return };
        let job = p.save_job(force);
        let (tx, rx) = std::sync::mpsc::channel();
        let repaint = ctx.clone();
        let spawned = std::thread::Builder::new().name("save".into()).spawn(move || {
            let _ = tx.send(job.run());
            repaint.request_repaint();
        });
        match spawned {
            Ok(_) => {
                self.saving = Some(Saving { done: rx, then });
                self.set_status("Saving…");
            }
            Err(e) => self.set_status(format!("Save failed: {e}")),
        }
    }

    /// Applies a finished save, then continues with whatever waited for it.
    fn poll_save(&mut self, ctx: &egui::Context) {
        let Some(saving) = &self.saving else { return };
        let done = match saving.done.try_recv() {
            Ok(done) => done,
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.saving = None;
                self.quitting = false;
                self.set_status("Save failed: the save thread stopped");
                return;
            }
        };
        let then = self.saving.take().and_then(|s| s.then);
        let file_name = |path: &std::path::Path| path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let (name, result, dirty) = match self.preview.as_mut() {
            Some(p) => {
                let name = file_name(&p.path);
                let result = p.finish_save(done);
                (name, result, p.dirty)
            }
            // The preview went away while saving. The save still happened (or failed), and
            // whatever waited for it still has to go on.
            None => {
                let (path, result) = done.into_outcome();
                (file_name(&path), result, false)
            }
        };
        match result {
            Ok(()) => {
                self.set_status(format!("Saved {name}"));
                match then {
                    // Typed while saving: ask again rather than drop those edits.
                    Some(next) if dirty => self.pending = Some(next),
                    Some(Pending::Select(item)) => {
                        self.preview = None;
                        self.select_pending(&item);
                    }
                    Some(Pending::Close) => self.close_window(ctx),
                    Some(Pending::SessionEnd) => self.set_status(format!("Saved {name}. You can sign out or shut down now.")),
                    None => {}
                }
            }
            Err(SaveError::Conflict(kind)) => {
                self.quitting = false;
                let choose = if self.preview.is_some() { " Choose Overwrite or Reload." } else { "" };
                self.set_status(format!("Not saved. {}{choose}", kind.describe()));
            }
            Err(SaveError::Io(e)) => {
                self.quitting = false;
                self.set_status(format!("Save failed: {e}"));
            }
        }
    }

    // ── Keyboard ──

    /// Takes this frame's key presses. A row action (Enter and the like) is returned, to run
    /// with [`AnythingApp::run_key_action`] once the search box has taken this frame's typing.
    fn handle_keys(&mut self, ctx: &egui::Context) -> Option<RowAction> {
        // Settings, Help and an open menu take Enter and the arrows for their own buttons, not for
        // the results, and keep egui's Tab order.
        let dialog_open = self.show_settings || self.show_help || egui::Popup::is_any_open(ctx);
        if !dialog_open {
            match take_tab(ctx) {
                Some(TabMove::ToResults) => {
                    if self.selected_row.is_none() {
                        self.request_select(0);
                    }
                }
                Some(TabMove::ToSearchBox) => select_all_text(ctx, egui::Id::unique(SEARCH_BOX_ID), &self.query),
                None => {}
            }
        }
        let editing_text = typing_in(ctx).is_some();
        let esc = take_escape(ctx, self.was_typing_in);
        let mut nav: isize = 0;
        let mut jump: Option<bool> = None; // Some(true) = end, Some(false) = start
        let mut action = None;
        let (mut f1, mut f2, mut f5, mut find, mut save) = (false, false, false, false, false);
        let page = self.visible_rows.max(1) as isize;

        ctx.input_mut(|i| {
            f1 = take_plain_key(i, Key::F1);
            f2 = take_plain_key(i, Key::F2);
            f5 = take_plain_key(i, Key::F5);
            find = i.consume_key(Modifiers::COMMAND, Key::F);
            save = i.consume_key(Modifiers::COMMAND, Key::S);
            if editing_text || dialog_open {
                return;
            }
            if take_plain_key(i, Key::ArrowDown) {
                nav = 1;
            }
            if take_plain_key(i, Key::ArrowUp) {
                nav = -1;
            }
            if take_plain_key(i, Key::PageDown) {
                nav = page;
            }
            if take_plain_key(i, Key::PageUp) {
                nav = -page;
            }
            if i.consume_key(Modifiers::COMMAND, Key::Home) {
                jump = Some(false);
            }
            if i.consume_key(Modifiers::COMMAND, Key::End) {
                jump = Some(true);
            }
            if i.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::C) {
                action = Some(RowAction::CopyPath);
            } else if i.consume_key(Modifiers::COMMAND, Key::Enter) {
                action = Some(RowAction::Reveal);
            } else if i.consume_key(Modifiers::ALT, Key::Enter) {
                action = Some(RowAction::Properties);
            } else if take_plain_key(i, Key::Enter) {
                action = Some(RowAction::Open);
            } else if i.consume_key(Modifiers::COMMAND, Key::E) {
                action = Some(RowAction::EditExternal);
            } else if take_plain_key(i, Key::F4) {
                action = Some(RowAction::EditInline);
            }
        });

        if f1 {
            self.show_help = !self.show_help;
        }
        // Hiding the pane mid-edit would take Save and Discard away with it.
        if f2 && !self.pane_locked() {
            self.show_preview = !self.show_preview;
            self.load_preview();
        }
        if f5 {
            self.rescan();
        }
        // Not from Settings: its fields would lose the focus to the search box behind it.
        if find && !self.show_settings {
            self.focus_search = true;
        }
        // Run once the editor has taken this frame's typing (see `ui`): saving now would leave
        // out a character typed in the same frame as Ctrl+S.
        self.save_shortcut |= save;
        if esc {
            if self.show_help || self.show_settings {
                self.show_help = false;
                self.show_settings = false;
            } else if !self.query.is_empty() {
                self.query.clear();
                self.submit_search();
            }
            self.focus_search = true;
        }

        let len = self.hits.len();
        if len > 0 {
            if nav != 0 {
                let target = match self.selected_row {
                    Some(r) => (r as isize + nav).clamp(0, len as isize - 1) as usize,
                    None => 0,
                };
                self.request_select(target);
            }
            match jump {
                Some(true) => self.request_select(len - 1),
                Some(false) => self.request_select(0),
                None => {}
            }
        }
        action
    }

    /// The rows shown answer the query in the box, though perhaps on an older index. They do not
    /// if it was typed in this same frame, is still being searched for the first time, or is
    /// invalid (an invalid query keeps the previous results visible).
    fn rows_answer_query(&self) -> bool {
        let Searched { query, options, sort } = &self.answered;
        *query == self.query && *options == self.options && *sort == self.sort
    }

    /// Runs a row action from the keyboard, unless the rows shown are those of another query.
    /// A search that only repeats this one on a newer index does not get in the way: a drive
    /// followed live causes one every few seconds.
    fn run_key_action(&mut self, a: RowAction, ctx: &egui::Context) {
        if !self.rows_answer_query() {
            return;
        }
        if self.selected.is_none() {
            // The user meant the item that was selected, not whatever is first now.
            if self.selection_lost {
                self.set_status("The selected item is no longer in the results");
                return;
            }
            if !self.hits.is_empty() && matches!(a, RowAction::Open) {
                self.request_select(0);
            }
        }
        self.run_action(a, ctx);
    }

    // ── Panels ──

    fn menu_bar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        egui::MenuBar::new().ui(ui, |ui| {
            ui.menu_button("File", |ui| {
                if ui.add(egui::Button::new("Re-index all drives").shortcut_text("F5")).clicked() {
                    self.rescan();
                    ui.close();
                }
                if cfg!(windows)
                    && !self.indexer.fast_indexing()
                    && ui.add_enabled(self.helper_start.is_none(), egui::Button::new("Fast NTFS indexing (asks for administrator rights)")).clicked()
                {
                    ui.close();
                    self.start_fast_indexing(ctx);
                }
                if ui.button("Settings…").clicked() {
                    self.show_settings = true;
                    ui.close();
                }
                ui.separator();
                if ui.button("Exit").clicked() {
                    self.quit(ctx);
                }
            });
            ui.menu_button("Search", |ui| {
                let before = self.options;
                ui.checkbox(&mut self.options.match_case, "Match case");
                ui.checkbox(&mut self.options.match_path, "Match full path");
                ui.checkbox(&mut self.options.regex, "Regular expression");
                if self.options != before {
                    self.submit_search();
                }
            });
            ui.menu_button("View", |ui| {
                let item = egui::Button::selectable(self.show_preview, "Preview pane").shortcut_text("F2");
                if ui.add_enabled(!self.pane_locked(), item).clicked() {
                    self.show_preview = !self.show_preview;
                    self.load_preview();
                    ui.close();
                }
            });
            ui.menu_button("Help", |ui| {
                if ui.add(egui::Button::new("Search syntax & shortcuts").shortcut_text("F1")).clicked() {
                    self.show_help = true;
                    ui.close();
                }
            });
        });
    }

    fn search_bar(&mut self, ui: &mut egui::Ui) {
        ui.add_space(6.0);
        let row = egui::vec2(ui.available_width(), 30.0);
        ui.allocate_ui_with_layout(row, Layout::right_to_left(Align::Center), |ui| {
            let toggle = |ui: &mut egui::Ui, on: &mut bool, label: &str, tip: &str| {
                if ui.selectable_label(*on, RichText::new(label).monospace()).on_hover_text(tip).clicked() {
                    *on = !*on;
                    true
                } else {
                    false
                }
            };
            let mut changed = false;
            changed |= toggle(ui, &mut self.options.regex, ".*", "Regular expression");
            changed |= toggle(ui, &mut self.options.match_path, "\\", "Match full path");
            changed |= toggle(ui, &mut self.options.match_case, "Aa", "Match case");

            let resp = ui.add_sized(
                [ui.available_width(), 28.0],
                egui::TextEdit::singleline(&mut self.query)
                    .id(egui::Id::unique(SEARCH_BOX_ID))
                    .hint_text("Search everything…   e.g.  report ext:pdf   *.rs   size:>100mb   dm:today   folder:src")
                    .font(egui::TextStyle::Body)
                    .align(egui::Align2::LEFT_CENTER),
            );
            if self.focus_search {
                resp.request_focus();
                self.focus_search = false;
            }
            if resp.changed() {
                changed = true;
            }
            if changed {
                self.submit_search();
            }
        });
        if let Some(err) = &self.search_error {
            ui.colored_label(ui.visuals().error_fg_color, format!("⚠ {err}"));
        }
        ui.add_space(4.0);
    }

    fn status_bar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.horizontal(|ui| {
            let total = self.shown.total_entries();
            let count = group_digits(self.hits.len());
            let text = if self.query.trim().is_empty() {
                format!("{count} objects")
            } else {
                format!("{count} of {} objects", group_digits(total))
            };
            ui.label(RichText::new(text).strong());
            if self.searching {
                ui.spinner();
            } else if !self.hits.is_empty() || !self.query.is_empty() {
                ui.weak(format!("{:.0} ms", self.search_time.as_secs_f64() * 1000.0));
            }
            if memory::is_low() {
                ui.separator();
                ui.colored_label(ui.visuals().warn_fg_color, "Low memory")
                    .on_hover_text("The computer is almost out of memory. Save your changes and close other programs.");
            }
            if let Some((msg, since)) = &mut self.status {
                // This also runs for a hidden window, while the quick search bar shows: the
                // message's time only starts when the user can read it.
                let shown_for = if self.window_visible { since.get_or_insert_with(Instant::now).elapsed() } else { Duration::ZERO };
                if let Some(left) = STATUS_DURATION.checked_sub(shown_for).filter(|d| !d.is_zero()) {
                    ui.separator();
                    ui.label(RichText::new(msg.as_str()).color(ui.visuals().warn_fg_color));
                    // An idle window paints nothing on its own, and the text would stay up for
                    // good. Asked for on every pass, as a repaint can come a little early.
                    ui.ctx().request_repaint_after(left);
                }
            }

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if cfg!(windows)
                    && !self.indexer.fast_indexing()
                    && ui
                        .add_enabled(self.helper_start.is_none(), egui::Button::new("⚡ Fast NTFS indexing").small())
                        .on_hover_text(
                            "Starts a small helper with administrator rights (one UAC prompt) that reads the NTFS master \
                             file table: indexing takes seconds instead of minutes. Anything itself keeps running without them.",
                        )
                        .clicked()
                {
                    self.start_fast_indexing(ctx);
                }
                let statuses: Vec<_> = self.indexer.status.lock().unwrap_or_else(|e| e.into_inner()).values().cloned().collect();
                for s in statuses.iter().rev() {
                    drive_chip(ui, s);
                }
            });
        });
    }

    fn results_table(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        if self.hits.is_empty() {
            ui.centered_and_justified(|ui| {
                let msg = if self.index.volumes.is_empty() && self.indexer.is_busy() {
                    "Indexing drives…"
                } else if self.searching {
                    "Searching…"
                } else if self.index.volumes.is_empty() {
                    "No drives indexed. Check File > Settings."
                } else {
                    "No results"
                };
                ui.weak(msg);
            });
            return;
        }

        let row_height = ui.text_style_height(&egui::TextStyle::Body) + 6.0;
        self.visible_rows = ((ui.available_height() - 24.0) / row_height).max(1.0) as usize;
        let mut clicked: Option<usize> = None;
        let mut double_clicked = false;
        let mut row_menu = self.row_menu.take();
        let mut menu_action: Option<(usize, RowAction)> = None;
        let mut header_click: Option<SortKey> = None;

        let weak = ui.visuals().weak_text_color();
        let mut table = TableBuilder::new(ui)
            .striped(true)
            .resizable(true)
            .sense(egui::Sense::click())
            .cell_layout(Layout::left_to_right(Align::Center))
            .column(Column::initial(280.0).at_least(80.0).clip(true))
            .column(Column::initial(420.0).at_least(80.0).clip(true))
            .column(Column::initial(90.0).at_least(60.0))
            .column(Column::remainder().at_least(120.0))
            .min_scrolled_height(0.0);
        if self.scroll_to_selected {
            if let Some(row) = self.selected_row {
                table = table.scroll_to_row(row, None);
            }
            self.scroll_to_selected = false;
        }

        let sort = self.sort;
        table
            .header(24.0, |mut header| {
                for (key, title) in [
                    (SortKey::Name, "Name"),
                    (SortKey::Path, "Path"),
                    (SortKey::Size, "Size"),
                    (SortKey::Modified, "Date Modified"),
                ] {
                    header.col(|ui| {
                        let arrow = match (sort.key == key, sort.descending) {
                            (true, false) => " ⏶",
                            (true, true) => " ⏷",
                            _ => "",
                        };
                        if ui.add(egui::Button::new(RichText::new(format!("{title}{arrow}")).strong()).frame(false)).clicked() {
                            header_click = Some(key);
                        }
                    });
                }
            })
            .body(|body| {
                body.rows(row_height, self.hits.len(), |mut row| {
                    let i = row.index();
                    let hit = self.hits[i];
                    let v = self.shown.volume(hit.vol);
                    let e = *v.entry(hit.idx);
                    row.set_selected(self.selected_row == Some(i));
                    let dim = e.attrs & (ATTR_HIDDEN | ATTR_SYSTEM) != 0;

                    row.col(|ui| {
                        let icon = if e.is_dir() { "🗀" } else { "🗋" };
                        let mut text = RichText::new(format!("{icon} {}", v.name(hit.idx)));
                        if dim {
                            text = text.color(weak);
                        }
                        ui.add(egui::Label::new(text).truncate().selectable(false));
                    });
                    row.col(|ui| {
                        ui.add(egui::Label::new(RichText::new(v.parent_path(hit.idx)).color(weak)).truncate().selectable(false));
                    });
                    row.col(|ui| {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.add(egui::Label::new(format_size(e.size)).selectable(false));
                        });
                    });
                    row.col(|ui| {
                        ui.add(egui::Label::new(format_local(e.mtime)).selectable(false));
                    });

                    let resp = row.response();
                    if resp.clicked() || resp.secondary_clicked() {
                        clicked = Some(i);
                    }
                    if resp.double_clicked() {
                        clicked = Some(i);
                        double_clicked = true;
                    }
                    if resp.secondary_clicked() {
                        row_menu = Some(RowMenu { item: Item::of(&self.shown, hit), is_dir: e.is_dir() });
                    }
                    resp.context_menu(|ui| {
                        let is_dir = row_menu.as_ref().is_some_and(|menu| menu.is_dir);
                        let items = [
                            ("Open", RowAction::Open),
                            ("Show in folder", RowAction::Reveal),
                            ("Edit in preview pane", RowAction::EditInline),
                            ("Open in external editor", RowAction::EditExternal),
                            ("Copy full path", RowAction::CopyPath),
                            ("Copy name", RowAction::CopyName),
                            ("Properties", RowAction::Properties),
                        ];
                        for (label, act) in items {
                            if matches!(act, RowAction::EditInline | RowAction::EditExternal) && is_dir
                                || matches!(act, RowAction::Properties) && !cfg!(windows)
                            {
                                continue;
                            }
                            if ui.button(label).clicked() {
                                menu_action = Some((i, act));
                                ui.close();
                            }
                        }
                    });
                });
            });

        if let Some(key) = header_click {
            self.sort = if self.sort.key == key {
                Sort { key, descending: !self.sort.descending }
            } else {
                Sort { key, descending: matches!(key, SortKey::Size | SortKey::Modified) }
            };
            self.submit_search();
        }
        if let Some(row) = clicked {
            let item = Item::of(&self.shown, self.hits[row]);
            self.request_select(row);
            self.scroll_to_selected = false;
            // A live update between the two clicks can put another item under the pointer.
            if double_clicked && self.selected_row == clicked && self.last_clicked.as_ref() == Some(&item) {
                self.run_action(RowAction::Open, ctx);
            }
            self.last_clicked = Some(item);
        }
        if let (Some((row, act)), Some(menu)) = (menu_action, &row_menu) {
            match locate(&self.shown, &self.hits, self.answered.sort, &menu.item, row) {
                Some(row) => {
                    self.request_select(row);
                    if self.selected_row == Some(row) {
                        self.run_action(act, ctx);
                    }
                }
                None => self.set_status(format!("No longer in the results: {}", menu.item.path)),
            }
        }
        self.row_menu = row_menu;
    }

    /// The file in the preview pane while no result is selected. An edit with unsaved changes (or
    /// a conflict) whose result has left the list (another query, an excluded drive, a re-index
    /// after a rename) stays there with its own path, so it can still be saved, overwritten,
    /// reloaded or discarded. After Reload the file stays too, also while it is being read.
    fn detached_file(&self) -> Option<PathBuf> {
        if self.selected.is_some() {
            return None;
        }
        self.preview.as_ref().map(|p| &p.path).or(self.preview_request.as_ref()).cloned()
    }

    fn preview_panel(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let detached_file = self.detached_file();
        let detached = detached_file.is_some();
        let (path, is_dir) = if let Some(hit) = self.selected {
            self.load_preview();
            let v = self.shown.volume(hit.vol);
            let e = *v.entry(hit.idx);
            let path = v.full_path(hit.idx);
            ui.add_space(6.0);
            ui.add(egui::Label::new(RichText::new(v.name(hit.idx)).heading()).wrap());
            ui.add(egui::Label::new(RichText::new(&path).small().weak()).wrap());
            ui.weak(format!("{} · {} · indexed by {}", format_size(e.size), format_local(e.mtime), v.source.label()));
            (fs_path(&path), e.is_dir())
        } else if let Some(path) = detached_file {
            let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            ui.add_space(6.0);
            ui.add(egui::Label::new(RichText::new(name).heading()).wrap());
            ui.add(egui::Label::new(RichText::new(path.display().to_string()).small().weak()).wrap());
            let editing = self.preview.as_ref().is_some_and(|p| p.editing);
            ui.weak(if editing { "No longer in the results. Save or discard your changes." } else { "No longer in the results." });
            (path, false)
        } else {
            ui.add_space(12.0);
            ui.weak("Select a result to preview it here.");
            return;
        };
        ui.add_space(4.0);

        let mut action = None;
        let (mut begin_edit, mut save, mut force_save, mut cancel, mut reload) = (false, false, false, false, false);
        let editing = self.preview.as_ref().is_some_and(|p| p.editing);
        let can_edit = self.preview.as_ref().is_some_and(|p| p.can_edit());
        let not_editable = self.preview.as_ref().and_then(|p| p.not_editable.clone());

        ui.horizontal_wrapped(|ui| {
            if detached {
                return;
            }
            if ui.button("Open").clicked() {
                action = Some(RowAction::Open);
            }
            if ui.button("Show in folder").clicked() {
                action = Some(RowAction::Reveal);
            }
            if ui.button("Copy path").clicked() {
                action = Some(RowAction::CopyPath);
            }
            if !is_dir {
                if !editing {
                    let resp = ui.add_enabled(can_edit, egui::Button::new("✏ Edit"));
                    let resp = match &not_editable {
                        Some(reason) => resp.on_disabled_hover_text(format!("Cannot edit inline: {reason}")),
                        None => resp.on_hover_text("Edit this file here (F4)"),
                    };
                    if resp.clicked() {
                        begin_edit = true;
                    }
                }
                if ui.button("External editor").on_hover_text(format!("{} (Ctrl+E)", self.editor)).clicked() {
                    action = Some(RowAction::EditExternal);
                }
            }
            if cfg!(windows) && ui.button("Properties").clicked() {
                action = Some(RowAction::Properties);
            }
        });

        if editing {
            let (dirty, conflict) = self.preview.as_ref().map_or((false, None), |p| (p.dirty, p.conflict));
            let saving = self.saving.is_some();
            ui.horizontal(|ui| {
                if ui.add_enabled(dirty && !saving, egui::Button::new("💾 Save")).on_hover_text("Ctrl+S").clicked() {
                    save = true;
                }
                if ui.add_enabled(!saving, egui::Button::new(if dirty { "Discard changes" } else { "Done" })).clicked() {
                    cancel = true;
                }
                if saving {
                    ui.spinner();
                    ui.weak("Saving…");
                } else if dirty {
                    ui.colored_label(ui.visuals().warn_fg_color, "⏺ modified");
                }
            });
            if let Some(style) = self.preview.as_ref().and_then(|p| p.mixed_newlines_saved_as()) {
                ui.colored_label(
                    ui.visuals().warn_fg_color,
                    format!("This file mixes CRLF and LF line endings. Saving uses {style} for every line."),
                );
            }
            if let Some(kind) = conflict {
                ui.horizontal_wrapped(|ui| {
                    ui.colored_label(ui.visuals().error_fg_color, kind.describe());
                    if ui.add_enabled(!saving, egui::Button::new("Overwrite")).clicked() {
                        force_save = true;
                    }
                    // Nothing is left to read of a deleted file.
                    if kind != Conflict::Deleted && ui.add_enabled(!saving, egui::Button::new("Reload from disk")).clicked() {
                        reload = true;
                    }
                });
            }
        }
        ui.separator();

        if let Some(p) = self.preview.as_mut() {
            if p.editing {
                let id = egui::Id::unique(PREVIEW_EDIT_ID);
                if self.editor_session != p.edit_session {
                    self.editor_session = p.edit_session;
                    ui.ctx().data_mut(|d| d.remove::<egui::text_edit::TextEditState>(id));
                }
                egui::ScrollArea::both().auto_shrink(false).show(ui, |ui| {
                    let resp = ui.add(
                        egui::TextEdit::multiline(&mut p.buffer)
                            .id(id)
                            .code_editor()
                            .desired_width(f32::INFINITY)
                            .desired_rows(40)
                            .lock_focus(true),
                    );
                    if resp.changed() {
                        p.dirty = true;
                    }
                });
            } else {
                show_content(ui, &mut p.content);
            }
        } else if self.preview_request.is_some() {
            ui.weak("Loading preview…");
        }

        if begin_edit {
            self.start_edit();
        }
        if save {
            self.save_edit(false, None, ctx);
        }
        if force_save {
            self.save_edit(true, None, ctx);
        }
        if cancel && let Some(p) = self.preview.as_mut() {
            p.cancel_edit();
            if detached {
                self.preview = None;
            }
        }
        if reload {
            self.reload(path);
        }
        if let Some(a) = action {
            self.run_action(a, ctx);
        }
    }

    fn unsaved_modal(&mut self, ctx: &egui::Context) {
        let Some(pending) = &self.pending else { return };
        let name = self
            .preview
            .as_ref()
            .and_then(|p| p.path.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let closing = matches!(pending, Pending::Close);
        let ending_session = matches!(pending, Pending::SessionEnd);
        let mut choice = None;
        let modal = egui::Modal::new(egui::Id::unique("unsaved-changes")).show(ctx, |ui| {
            ui.set_width(340.0);
            ui.heading("Unsaved changes");
            ui.label(format!("Save your changes to {name}?"));
            if ending_session {
                ui.label("They held up signing out or shutting down. Start it again afterwards.");
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.button("Save").clicked() {
                    choice = Some(0);
                }
                if ui.button("Don't save").clicked() {
                    choice = Some(1);
                }
                if ui.button("Cancel").clicked() {
                    choice = Some(2);
                }
            });
        });
        if modal.should_close() && choice.is_none() {
            choice = Some(2);
        }
        let Some(choice) = choice else { return };
        let pending = self.pending.take();
        match choice {
            // Saving runs in the background; the pending step follows once it succeeds.
            0 => return self.save_edit(false, pending, ctx),
            1 => {
                if let Some(p) = self.preview.as_mut() {
                    p.cancel_edit();
                }
            }
            _ => {
                self.quitting = false;
                return;
            }
        }
        match pending {
            Some(Pending::Select(item)) => {
                self.preview = None;
                self.select_pending(&item);
            }
            Some(Pending::Close) if closing => self.close_window(ctx),
            _ => {}
        }
    }

    /// Asks before an elevated instance runs the configured editor as administrator. The command
    /// comes from saved settings or the environment, both of which unelevated programs of the same
    /// user can change, so it is shown with the program it resolved to, and confirming runs exactly
    /// that program (FC-18).
    fn editor_confirm_modal(&mut self, ctx: &egui::Context) {
        let Some(confirm) = &self.editor_confirm else { return };
        let mut choice = None;
        let modal = egui::Modal::new(egui::Id::unique("confirm-elevated-editor")).show(ctx, |ui| {
            ui.set_width(420.0);
            ui.heading("Run the editor as administrator?");
            ui.label("Anything is running as administrator, so the external editor would too.");
            ui.add_space(4.0);
            ui.label(RichText::new(&confirm.command).monospace());
            match &confirm.program {
                Ok(p) => ui.weak(format!("Program: {}", p.display())),
                Err(e) => ui.colored_label(Color32::RED, e),
            };
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.add_enabled(confirm.program.is_ok(), egui::Button::new("Run as administrator")).clicked() {
                    choice = Some(true);
                }
                if ui.button("Cancel").clicked() {
                    choice = Some(false);
                }
            });
        });
        if modal.should_close() && choice.is_none() {
            choice = Some(false);
        }
        let Some(run) = choice else { return };
        let Some(EditorConfirm { command, file, program: Ok(program) }) = self.editor_confirm.take() else { return };
        if run {
            self.editor_confirmed = Some((command.clone(), program.clone()));
            if let Err(e) = self.shell_in_background(ctx, move || actions::edit_with(&program, &command, &file)) {
                self.set_status(format!("Failed: {e}"));
            }
        }
    }

    fn settings_window(&mut self, ctx: &egui::Context) {
        let mut open = self.show_settings;
        let mut changed_drives: Vec<(char, bool)> = Vec::new();
        let mut clear_cache = false;
        let (mut quick_toggled, mut hotkey_lost_focus) = (false, false);
        egui::Window::new("Settings")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .show(ctx, |ui| {
                ui.strong("External editor");
                ui.label("Command used by “External editor” and Ctrl+E. The file path is appended.");
                ui.text_edit_singleline(&mut self.editor);
                ui.add_space(10.0);

                ui.strong("Drives");
                for d in &self.drives {
                    let mut on = !self.excluded.contains(&d.letter);
                    let mut label = volume_name(d.letter);
                    if !d.label.is_empty() {
                        label.push_str(&format!("  {}", d.label));
                    }
                    if !d.filesystem.is_empty() {
                        label.push_str(&format!("  ({})", d.filesystem));
                    }
                    if ui.checkbox(&mut on, label).changed() {
                        changed_drives.push((d.letter, on));
                    }
                }
                ui.add_space(10.0);

                ui.strong("Index");
                ui.horizontal(|ui| {
                    ui.label("Re-index on startup when older than");
                    ui.add(egui::DragValue::new(&mut self.max_age_minutes).range(0..=MAX_AGE_LIMIT_MINUTES).suffix(" min"));
                });
                ui.weak(format!("Cache: {}", data_dir().join("index").display()));
                if ui.button("Delete cached indexes").clicked() {
                    clear_cache = true;
                }
                ui.add_space(10.0);

                // The hotkey and tray icon exist on Windows only.
                if cfg!(windows) {
                    ui.strong("Quick search");
                    quick_toggled = ui
                        .checkbox(&mut self.quick_search, "Search from anywhere with a hotkey")
                        .on_hover_text("Closing the window then keeps Anything running in the notification area; use Exit to quit.")
                        .changed();
                    ui.add_enabled_ui(self.quick_search, |ui| {
                        ui.horizontal(|ui| {
                            ui.label("Hotkey");
                            let resp = ui.add(egui::TextEdit::singleline(&mut self.hotkey_text).desired_width(140.0));
                            hotkey_lost_focus = resp.lost_focus();
                        });
                    });
                    if let Some(err) = self.hotkey_text_error.as_ref().or(self.hotkey_error.as_ref()) {
                        ui.colored_label(ui.visuals().error_fg_color, err);
                    }
                }
            });
        self.show_settings = open;
        // However Settings closed (its button, Esc), the field went with it without losing focus.
        let settings_closed = std::mem::replace(&mut self.settings_shown, open) && !open;

        if quick_toggled {
            // A half-typed hotkey gives way to the one that will actually be registered, so the
            // field never shows something other than what is in effect.
            if let Ok(hotkey) = Hotkey::parse(&self.hotkey_text) {
                self.hotkey = hotkey;
            }
            self.hotkey_text = self.hotkey.to_string();
            self.hotkey_text_error = None;
            self.hotkey_error = None;
            if self.quick_search {
                self.start_background(ctx);
            } else {
                self.background = None;
            }
        } else {
            self.apply_hotkey_text(hotkey_lost_focus, settings_closed);
        }

        for (letter, on) in changed_drives {
            if on {
                self.excluded.remove(&letter);
                // Nothing followed the drive while it was left out: it can be another disk now.
                self.find_drives(false);
            } else {
                self.excluded.insert(letter);
                self.indexer.remove(letter);
                self.index = self.index.without_volume(letter);
                self.publish_index();
                self.submit_search();
            }
        }
        if clear_cache {
            match crate::index::remove_own_dir(&data_dir().join("index")) {
                Ok(()) => self.set_status("Deleted cached indexes; they are rebuilt on the next re-index"),
                Err(e) => self.set_status(format!("Could not delete cache: {e}")),
            }
        }
    }

    fn help_window(&mut self, ctx: &egui::Context) {
        let mut open = self.show_help;
        egui::Window::new("Search syntax & shortcuts")
            .open(&mut open)
            .default_width(520.0)
            .show(ctx, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    let rows: &[(&str, &str)] = &[
                        ("foo bar", "names containing foo and bar"),
                        ("\"foo bar\"", "names containing the exact text foo bar"),
                        ("!foo", "names not containing foo"),
                        ("foo|bar", "names containing foo or bar"),
                        ("*.rs   a?c", "wildcards, matched against the whole name"),
                        ("src\\main", "a term with \\ or / matches the full path"),
                        ("ext:pdf;docx", "file extension"),
                        ("file:   folder:", "only files / only folders (folder:src works too)"),
                        ("size:>100mb", "size; also >=, <, <=, 1mb..10mb, empty"),
                        ("dm:today", "modified: today, yesterday, 24h, 7d, 2w, 1y"),
                        ("dm:2026-01-31", "modified that day; also >date, <date, a..b"),
                        ("regex:^a.*z$", "regular expression on the name"),
                        ("path:foo", "match this term against the full path"),
                    ];
                    ui.strong("Search");
                    egui::Grid::new("syntax").striped(true).num_columns(2).show(ui, |ui| {
                        for (q, d) in rows {
                            ui.monospace(*q);
                            ui.label(*d);
                            ui.end_row();
                        }
                    });
                    ui.add_space(10.0);
                    ui.strong("Keyboard");
                    let keys: &[(&str, &str)] = &[
                        ("⬆ ⬇  PgUp PgDn", "move the selection"),
                        ("Enter / double-click", "open"),
                        ("Ctrl+Enter", "show in folder"),
                        ("Alt+Enter", "properties"),
                        ("F4", "edit in the preview pane"),
                        ("Ctrl+S", "save the file being edited"),
                        ("Ctrl+E", "open in the external editor"),
                        ("Ctrl+Shift+C", "copy full path"),
                        ("Ctrl+F / Esc", "focus the search box / clear it"),
                        ("Tab", "switch between the search box and the results"),
                        ("F2", "toggle the preview pane"),
                        ("F5", "re-index all drives"),
                    ];
                    egui::Grid::new("keys").striped(true).num_columns(2).show(ui, |ui| {
                        for (k, d) in keys {
                            ui.monospace(*k);
                            ui.label(*d);
                            ui.end_row();
                        }
                    });
                    // The hotkey and the bar exist on Windows only.
                    if cfg!(windows) {
                        ui.add_space(10.0);
                        ui.strong("Quick search bar");
                        ui.label(format!("{} opens it from anywhere (File > Settings to change or turn off).", self.hotkey));
                        let bar_keys: &[(&str, &str)] = &[
                            ("Up / Down", "move the selection"),
                            ("Enter", "open"),
                            ("Ctrl+Enter", "show in folder"),
                            ("Shift+Enter", "show all results in this window"),
                            ("Ctrl+Shift+C", "copy full path"),
                            ("Esc", "close the bar"),
                        ];
                        egui::Grid::new("bar-keys").striped(true).num_columns(2).show(ui, |ui| {
                            for (k, d) in bar_keys {
                                ui.monospace(*k);
                                ui.label(*d);
                                ui.end_row();
                            }
                        });
                    }
                });
            });
        self.show_help = open;
    }
}

fn show_content(ui: &mut egui::Ui, content: &mut Content) {
    // Uploaded once; the texture is freed when the preview is replaced.
    if let Content::Image(image) = content
        && let Some(pixels) = image.pixels.take()
    {
        image.texture = Some(ui.ctx().load_texture("preview-image", pixels, egui::TextureOptions::LINEAR));
    }
    match &*content {
        Content::Text { text, truncated } => {
            if *truncated {
                ui.weak("Showing the beginning of the file.");
            }
            egui::ScrollArea::both().auto_shrink(false).show(ui, |ui| {
                let mut view: &str = text;
                ui.add(
                    egui::TextEdit::multiline(&mut view)
                        .id(egui::Id::unique(PREVIEW_TEXT_ID))
                        .code_editor()
                        .desired_width(f32::INFINITY),
                );
            });
        }
        Content::Image(image) => {
            if let Some(texture) = &image.texture {
                egui::ScrollArea::both().auto_shrink(false).show(ui, |ui| {
                    ui.add(egui::Image::new(texture).max_size(ui.available_size()).maintain_aspect_ratio(true));
                });
            }
        }
        Content::Binary(dump) => {
            ui.weak("Binary file");
            egui::ScrollArea::both().auto_shrink(false).show(ui, |ui| {
                ui.add(egui::Label::new(RichText::new(dump).monospace()).extend());
            });
        }
        Content::Directory { entries, total } => {
            ui.weak(format!("{} items", group_digits(*total)));
            egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                for (is_dir, name) in entries {
                    ui.label(format!("{} {name}", if *is_dir { "🗀" } else { "🗋" }));
                }
                if *total > entries.len() {
                    ui.weak(format!("… {} more", total - entries.len()));
                }
            });
        }
        Content::Message(msg) => {
            ui.weak(msg);
        }
    }
}

/// Another volume took `drive`'s letter: its details replace the old volume's in `drives` (so a
/// later re-index is of the new volume), and the old volume's files leave the index, which is
/// returned.
fn replace_drive(drives: &mut [Drive], index: &Index, drive: Drive) -> Index {
    let letter = drive.letter;
    if let Some(d) = drives.iter_mut().find(|d| d.letter == letter) {
        *d = drive;
    }
    index.without_volume(letter)
}

/// The drives there are now, given those known before and those just found, and the letters of
/// the known ones that are gone. A letter that belongs to another disk now is one of these too,
/// so that nothing of the old disk is kept for the new one. A drive whose volume could not be
/// read just now stays as it was known.
fn refresh_drives(known: &[Drive], found: Vec<Drive>) -> (Vec<Drive>, Vec<char>) {
    let mut gone: Vec<char> = known.iter().map(|d| d.letter).filter(|&l| !found.iter().any(|d| d.letter == l)).collect();
    let drives = found
        .into_iter()
        .map(|drive| match known.iter().find(|k| k.letter == drive.letter) {
            Some(k) if k.volume_id != 0 && drive.volume_id == 0 => k.clone(),
            Some(k) if k.volume_id != 0 && k.volume_id != drive.volume_id => {
                gone.push(drive.letter);
                drive
            }
            _ => drive,
        })
        .collect();
    (drives, gone)
}

fn drive_chip(ui: &mut egui::Ui, s: &crate::indexer::VolumeStatus) {
    use std::sync::atomic::Ordering;
    let letter = volume_name(s.drive.letter);
    let progress = s.progress.load(Ordering::Relaxed);
    let total = s.total.load(Ordering::Relaxed);
    let (text, color, tip) = match &s.phase {
        Phase::Waiting => (format!("{letter} …"), None, "Waiting".to_string()),
        Phase::Indexing(Source::Mft) => {
            let pct = (progress * 100).checked_div(total).unwrap_or(0);
            (format!("{letter} {pct}%"), None, "Reading the NTFS master file table".to_string())
        }
        Phase::Indexing(Source::Walk) => (
            format!("{letter} {}", group_digits(progress)),
            None,
            if cfg!(windows) { "Scanning folders (run as administrator for much faster indexing)" } else { "Scanning folders" }.to_string(),
        ),
        Phase::Ready => {
            let mut tip = format!("{} entries", group_digits(s.entries));
            if let Some(src) = s.source {
                tip.push_str(&format!(" · {}", src.label()));
            }
            if let Some(at) = s.built_at {
                tip.push_str(&format!(" · indexed {}", ago(at)));
            }
            if let Some(t) = s.build_time {
                tip.push_str(&format!(" in {:.1} s", t.as_secs_f64()));
            }
            if s.refreshing {
                tip.push_str(" · refreshing now");
            }
            if s.watching {
                tip.push_str("\nNew, changed and deleted files are picked up as they happen");
                if let Some(at) = s.updated_at {
                    tip.push_str(&format!(" (last update {})", ago(at)));
                }
            } else if let Some(err) = &s.watch_error {
                tip.push_str(&format!("\nChanges are not followed right now ({err}); Anything keeps trying"));
            }
            if s.skipped > 0 {
                tip.push_str(&format!("\n{} items could not be read and are missing", group_digits(s.skipped)));
            }
            if s.not_followed > 0 {
                tip.push_str(&format!(
                    "\n{} items (links, mounted drives, system folders, repeated paths) were not entered",
                    group_digits(s.not_followed)
                ));
            }
            if let Some(err) = &s.cache_error {
                tip.push_str(&format!("\nThe index could not be cached: {err}"));
            }
            if let Some(err) = s.refresh_error.as_ref().filter(|_| !s.refreshing) {
                tip.push_str(&format!("\nRe-indexing failed, so these results may be out of date: {err}"));
                (format!("{letter} ⚠"), Some(ui.visuals().warn_fg_color), tip)
            } else {
                let mark = if s.refreshing { "⟳" } else { "✔" };
                (format!("{letter} {mark}"), Some(Color32::from_rgb(90, 170, 90)), tip)
            }
        }
        Phase::Failed(err) => (format!("{letter} ✖"), Some(ui.visuals().error_fg_color), format!("Indexing failed: {err}")),
    };
    let mut rt = RichText::new(text).small();
    if let Some(c) = color {
        rt = rt.color(c);
    }
    ui.label(rt).on_hover_text(tip);
    if matches!(s.phase, Phase::Indexing(_)) || s.refreshing {
        ui.spinner();
    }
}

fn ago(t: SystemTime) -> String {
    let secs = t.elapsed().unwrap_or_default().as_secs();
    match secs {
        0..=59 => "just now".into(),
        60..=3599 => format!("{} min ago", secs / 60),
        3600..=86_399 => format!("{} h ago", secs / 3600),
        _ => format!("{} days ago", secs / 86_400),
    }
}

fn encode_sort(s: Sort) -> String {
    let key = match s.key {
        SortKey::Name => "name",
        SortKey::Path => "path",
        SortKey::Size => "size",
        SortKey::Modified => "modified",
    };
    format!("{key}:{}", if s.descending { "desc" } else { "asc" })
}

fn decode_sort(s: &str) -> Sort {
    let (key, dir) = s.split_once(':').unwrap_or((s, "asc"));
    let key = match key {
        "path" => SortKey::Path,
        "size" => SortKey::Size,
        "modified" => SortKey::Modified,
        _ => SortKey::Name,
    };
    Sort { key, descending: dir == "desc" }
}

impl eframe::App for AnythingApp {
    /// Also runs while the window is hidden, when `ui` does not: everything that has to keep going
    /// then (the tray icon, indexing for the bar, closing) belongs here.
    fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        #[cfg(windows)]
        crate::renderer::finish_frame();
        // egui does not know of a window hidden in the notification area; the window itself does.
        let hidden = frame.winit_window().and_then(|w| w.is_visible()) == Some(false);
        self.window_visible = !hidden && ctx.input(|i| i.viewport().visible() != Some(false) && i.viewport().minimized != Some(true));
        if !memory::refill() {
            // Tried again until there is memory for it.
            ctx.request_repaint_after(Duration::from_secs(1));
        }
        self.handle_close_request(ctx);
        self.poll_background(ctx);
        self.poll();
        self.poll_save(ctx);
        self.poll_helper_start();
        self.poll_drives();
        self.poll_shell(ctx);
        self.handle_session_end(ctx);
        self.update_session_end();
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();

        if self.background.is_some() {
            quick_bar::register(&ctx, &self.quick_bar);
        }
        // Whatever has the focus and also with a dialog open, like the menu item it replaces.
        if cfg!(target_os = "macos") && ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::Q)) {
            self.quit(&ctx);
        }
        let key_action =
            if self.pending.is_none() && self.editor_confirm.is_none() && !self.close_notice { self.handle_keys(&ctx) } else { None };
        self.poll();
        if self.indexer.is_busy() {
            ctx.request_repaint_after(Duration::from_millis(250));
        }

        egui::Panel::top("menu").show(ui, |ui| self.menu_bar(ui, &ctx));
        egui::Panel::top("search").show(ui, |ui| self.search_bar(ui));
        if let Some(a) = key_action {
            self.run_key_action(a, &ctx);
        }
        egui::Panel::bottom("status").show(ui, |ui| self.status_bar(ui, &ctx));
        if self.show_preview {
            egui::Panel::right("preview")
                .resizable(true)
                .default_size(420.0)
                .min_size(240.0)
                .show(ui, |ui| self.preview_panel(ui, &ctx));
        }
        egui::CentralPanel::default().show(ui, |ui| self.results_table(ui, &ctx));
        // Like the Save button: nothing to write without changes, so no backup and rewrite.
        if std::mem::take(&mut self.save_shortcut) && self.saving.is_none() && self.preview.as_ref().is_some_and(|p| p.editing && p.dirty) {
            self.save_edit(false, None, &ctx);
        }

        self.settings_window(&ctx);
        self.help_window(&ctx);
        self.unsaved_modal(&ctx);
        self.editor_confirm_modal(&ctx);
        self.close_notice_modal(&ctx);
        self.was_typing_in = typing_in(&ctx);
        self.keep_open_for_edits(&ctx);
        // Windows can ask before the next pass, right after the first character typed.
        self.update_session_end();
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        storage.set_string(KEY_EDITOR, editor_to_save(&self.editor, &actions::default_editor()).to_string());
        storage.set_string(KEY_EXCLUDED, self.excluded.iter().collect());
        storage.set_string(KEY_MAX_AGE, self.max_age_minutes.to_string());
        storage.set_string(KEY_PREVIEW, if self.show_preview { "1" } else { "0" }.into());
        let options = options_to_save(self.options, self.options_before_bar);
        let mut flags = String::new();
        if options.match_case {
            flags.push('c');
        }
        if options.match_path {
            flags.push('p');
        }
        if options.regex {
            flags.push('r');
        }
        storage.set_string(KEY_OPTIONS, flags);
        storage.set_string(KEY_SORT, encode_sort(self.sort));
        storage.set_string(KEY_QUICK_SEARCH, if self.quick_search { "1" } else { "0" }.into());
        // Not the field's text, which may be half-typed.
        storage.set_string(KEY_HOTKEY, self.hotkey.to_string());
        storage.set_string(KEY_CLOSE_NOTICE_SHOWN, if self.close_notice_shown { "1" } else { "0" }.into());
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        // Asks the background thread to remove the tray icon; main waits briefly for it to finish.
        self.background = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A disk that took a drive's letter: the old disk's files stayed searchable, and a later
    /// re-index (F5, excluding and including the drive) used the old disk's serial.
    #[test]
    fn a_replaced_drive_drops_the_old_volume() {
        let drive = |letter, volume_id| Drive { letter, filesystem: "NTFS".into(), label: String::new(), volume_id };
        let mut drives = vec![drive('C', 1), drive('D', 5)];
        let mut d = crate::index::tests::sample();
        d.letter = 'D';
        let index = Index::default().with_volume(Arc::new(crate::index::tests::sample())).with_volume(Arc::new(d));
        let index = replace_drive(&mut drives, &index, drive('C', 2));
        assert_eq!(drives, [drive('C', 2), drive('D', 5)]);
        assert_eq!(index.volumes.iter().map(|v| v.letter).collect::<Vec<_>>(), ['D']);
    }

    /// The app without drives, showing the results of `query` on an index with these files in `C:\`.
    fn app_showing(files: &[&str], query: &str) -> AnythingApp {
        let mut app = AnythingApp::with_drives(&eframe::CreationContext::_new_kittest(egui::Context::default()), Vec::new());
        app.query = query.into();
        update_index(&mut app, files);
        app
    }

    /// An index with only these files arrives, and the search has run on it.
    fn update_index(app: &mut AnythingApp, files: &[&str]) {
        let mut b = crate::index::VolumeBuilder::new('C');
        for (size, name) in files.iter().enumerate() {
            b.push(name, 0, 0, size as u64, 0);
        }
        app.index = Index::default().with_volume(Arc::new(b.finish(Source::Walk, Duration::ZERO).unwrap()));
        search(app);
    }

    fn search(app: &mut AnythingApp) {
        app.submit_search();
        let start = Instant::now();
        while app.needs_search || app.searching {
            app.poll();
            assert!(start.elapsed() < Duration::from_secs(10), "the search never answered");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn selected_name(app: &AnythingApp) -> Option<&str> {
        app.selected.map(|hit| app.shown.volume(hit.vol).name(hit.idx))
    }

    /// Enter just after a live update had removed the selected file opened the first result.
    #[test]
    fn a_key_for_an_item_that_has_just_gone_does_nothing() {
        let ctx = egui::Context::default();
        let mut app = app_showing(&["a1.txt", "a2.txt", "a3.txt"], "a");
        app.request_select(1);
        update_index(&mut app, &["a0.txt", "a1.txt", "a2.txt", "a3.txt"]);
        assert_eq!((app.selected_row, selected_name(&app)), (Some(2), Some("a2.txt")));

        update_index(&mut app, &["a1.txt", "a3.txt"]);
        assert_eq!(app.selected_row, None);
        // Later updates do not forget it.
        update_index(&mut app, &["a1.txt", "a3.txt", "a4.txt"]);
        app.run_key_action(RowAction::Open, &ctx);
        assert_eq!(app.selected_row, None);
        assert!(app.status.is_some());
    }

    /// The search thread finds the row of the item selected when the search started; the user can
    /// select another one before the results come.
    #[test]
    fn a_selection_made_during_a_search_is_kept() {
        let mut app = app_showing(&["a1.txt", "a2.txt", "a3.txt"], "a");
        app.request_select(0);
        app.sort = Sort { key: SortKey::Size, descending: true };
        app.submit_search();
        app.poll();
        assert!(app.searching);
        app.request_select(1);
        while app.searching {
            app.poll();
            std::thread::sleep(Duration::from_millis(1));
        }
        // Largest first: a3, a2, a1.
        assert_eq!((app.selected_row, selected_name(&app)), (Some(1), Some("a2.txt")));
        app.request_select(2);
        assert_eq!(selected_name(&app), Some("a1.txt"));
    }

    /// Typing something else starts over: Enter opens the first result, wherever the selection was.
    #[test]
    fn a_selection_left_behind_by_a_new_query_is_not_missed() {
        let mut app = app_showing(&["a1.txt", "b1.txt"], "a");
        app.request_select(0);
        app.query = "b".into();
        search(&mut app);
        assert_eq!(app.selected_row, None);
        assert!(!app.selection_lost);
    }

    /// A failure to open a result from quick search is reported in the main window, which is often
    /// hidden then: the message had expired by the time the window was shown.
    #[test]
    fn a_status_message_waits_for_a_window_to_show_it() {
        let ctx = egui::Context::default();
        let mut app = app_showing(&[], "");
        app.set_status("Failed");
        let since = |app: &mut AnythingApp, visible| {
            app.window_visible = visible;
            let mut output = ctx.run_ui(Default::default(), |ui| app.status_bar(ui, &ctx));
            output.textures_delta.clear();
            app.status.as_ref().and_then(|(_, since)| *since)
        };
        assert_eq!(since(&mut app, false), None);
        let first_shown = since(&mut app, true);
        assert!(first_shown.is_some());
        assert_eq!(since(&mut app, true), first_shown);
    }

    /// "Reload from disk" on an edit whose file was no longer in the results emptied the pane.
    #[test]
    fn a_reloaded_file_that_left_the_results_stays_in_the_pane() {
        let mut app = app_showing(&["a1.txt", "a2.txt"], "a");
        app.request_select(0);
        let path = app.preview_request.clone().expect("the preview is being read");
        let wait_for_preview = |app: &mut AnythingApp| {
            let start = Instant::now();
            while app.preview.is_none() {
                app.poll();
                assert!(start.elapsed() < Duration::from_secs(10), "the preview never came");
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        wait_for_preview(&mut app);
        assert_eq!(app.detached_file(), None);
        if let Some(p) = app.preview.as_mut() {
            (p.editing, p.dirty) = (true, true);
        }
        update_index(&mut app, &["a2.txt"]);
        assert_eq!(app.detached_file().as_ref(), Some(&path));

        app.request_preview(path.clone(), false);
        assert_eq!(app.detached_file().as_ref(), Some(&path), "while it is read");
        wait_for_preview(&mut app);
        update_index(&mut app, &["a2.txt", "a3.txt"]);
        assert_eq!(app.detached_file().as_ref(), Some(&path));
    }

    /// "Reload from disk" dropped the edit first and read the file after: when that failed, the
    /// text was gone.
    #[test]
    fn an_edit_stays_until_the_file_is_reloaded() {
        let dir = std::env::temp_dir().join("anything-test-app");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("reloaded.txt");
        std::fs::write(&path, "old").unwrap();
        let mut app = app_showing(&[], "");
        let mut p = Preview::load(&path, false);
        p.begin_edit().unwrap();
        (p.buffer, p.dirty) = ("mine".into(), true);
        app.preview = Some(p);
        let reload = |app: &mut AnythingApp| {
            app.reload(path.clone());
            let start = Instant::now();
            while app.preview_request.is_some() {
                assert_eq!(app.preview.as_ref().unwrap().buffer, "mine");
                app.poll();
                assert!(start.elapsed() < Duration::from_secs(10), "the file was never read");
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        std::fs::remove_file(&path).unwrap();
        reload(&mut app);
        assert!(app.has_unsaved() && app.status.is_some());
        assert_eq!(app.preview.as_ref().unwrap().buffer, "mine");

        std::fs::write(&path, "new").unwrap();
        reload(&mut app);
        assert!(!app.has_unsaved());
        assert!(matches!(&app.preview.as_ref().unwrap().content, Content::Text { text, .. } if text == "new"));
    }

    /// Whether to close is decided before the editor takes the keys of the same pass, so a first
    /// character typed right before closing was lost without a question.
    #[test]
    fn text_typed_while_the_window_closes_is_asked_about() {
        let ctx = egui::Context::default();
        let mut app = app_showing(&[], "");
        let close = |app: &mut AnythingApp| {
            let mut input = egui::RawInput::default();
            input.viewports.entry(egui::ViewportId::ROOT).or_default().events.push(egui::ViewportEvent::Close);
            let mut output = ctx.run_ui(input, |ui| app.keep_open_for_edits(ui.ctx()));
            output.textures_delta.clear();
            output.viewport_output[&egui::ViewportId::ROOT].commands.contains(&egui::ViewportCommand::CancelClose)
        };
        assert!(!close(&mut app));
        let path = std::env::temp_dir().join("anything-test-close.txt");
        std::fs::write(&path, "x").unwrap();
        let mut p = Preview::load(&path, false);
        std::fs::remove_file(&path).unwrap();
        p.begin_edit().unwrap();
        p.dirty = true;
        app.preview = Some(p);
        app.allow_close = true;
        assert!(close(&mut app));
        assert!(!app.allow_close && matches!(app.pending, Some(Pending::Close)));
    }

    /// A file changed in another editor while it stayed selected: editing started from the text
    /// read before, so saving stopped with a conflict between the two.
    #[test]
    fn editing_starts_from_what_the_file_holds_now() {
        let dir = std::env::temp_dir().join("anything-test-app");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("edited-elsewhere.txt");
        std::fs::write(&path, "old").unwrap();
        let mut app = app_showing(&[], "");
        app.preview = Some(Preview::load(&path, false));
        std::fs::write(&path, "new").unwrap();
        app.start_edit();
        let start = Instant::now();
        while !app.preview.as_ref().is_some_and(|p| p.editing) {
            app.poll();
            assert!(start.elapsed() < Duration::from_secs(10), "editing never started");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(app.preview.as_ref().unwrap().buffer, "new");
        // F4 again goes on with the same edit.
        app.preview.as_mut().unwrap().buffer.push('!');
        app.start_edit();
        assert!(!app.edit_when_ready);
        assert_eq!(app.preview.as_ref().unwrap().buffer, "new!");
    }

    /// F5 compared only the letters, so the old disk's files stayed in the results and its status
    /// passed for the new disk's.
    #[test]
    fn a_swapped_disk_is_gone_and_new() {
        let drive = |letter, volume_id| Drive { letter, filesystem: "NTFS".into(), label: String::new(), volume_id };
        let known = [drive('C', 1), drive('D', 5), drive('E', 6), drive('F', 0)];
        // C is the same, D another disk, E gone, F readable for the first time and G attached.
        let found = vec![drive('C', 1), drive('D', 7), drive('F', 8), drive('G', 9)];
        let (drives, gone) = refresh_drives(&known, found.clone());
        assert_eq!(drives, found);
        assert_eq!(gone, ['E', 'D']);
    }

    /// The drives found in the background are taken over once they arrive; F5 pressed again until
    /// then starts nothing new.
    #[test]
    fn drives_found_in_the_background_replace_the_known_ones() {
        let drive = |volume_id| Drive { letter: 'C', filesystem: "NTFS".into(), label: String::new(), volume_id };
        let mut app = app_showing(&["a.txt"], "");
        app.drives = vec![drive(1)];
        // Left out, so that the test indexes nothing.
        app.excluded.insert('C');
        let (tx, found) = std::sync::mpsc::channel();
        app.drive_search = Some(DriveSearch { found, reindex: false });
        app.rescan();
        app.poll_drives();
        assert!(app.drive_search.as_ref().is_some_and(|search| search.reindex));
        assert_eq!(app.index.volumes.len(), 1, "nothing was found yet");

        tx.send(vec![drive(2)]).unwrap();
        app.poll_drives();
        assert!(app.drive_search.is_none());
        assert_eq!(app.drives, [drive(2)]);
        assert!(app.index.volumes.is_empty(), "the files of the old disk");
    }

    /// Forgetting the disk's serial would hide that another disk takes its place later.
    #[test]
    fn a_disk_that_cannot_be_read_for_now_stays_known() {
        let known = [Drive { letter: 'D', filesystem: "NTFS".into(), label: "Data".into(), volume_id: 5 }];
        let unread = Drive { letter: 'D', filesystem: String::new(), label: String::new(), volume_id: 0 };
        assert_eq!(refresh_drives(&known, vec![unread]), (known.to_vec(), vec![]));
    }

    /// A live update that moved the rows used to make the open context menu act on the item that
    /// had taken the row it was opened on.
    #[test]
    fn a_menu_command_goes_to_the_item_the_menu_was_opened_on() {
        let index = Index::default().with_volume(Arc::new(crate::index::tests::sample()));
        let hits: Vec<Hit> = index.volumes[0].by_name.iter().map(|&idx| Hit { vol: 0, idx }).collect();
        let item = Item::of(&index, hits[1]);
        assert_eq!(locate(&index, &hits, Sort::default(), &item, 1), Some(1));
        assert_eq!(locate(&index, &hits[1..], Sort::default(), &item, 1), Some(0));
        assert_eq!(locate(&index, &hits[2..], Sort::default(), &item, 1), None);
    }

    #[test]
    fn the_notice_comes_once_before_the_first_hide() {
        assert_eq!(close_step(true, false, false, true), CloseStep::NoticeThenHide);
        assert_eq!(close_step(true, false, true, true), CloseStep::Hide);
    }

    #[test]
    fn exiting_never_stops_for_the_notice() {
        assert_eq!(close_step(true, true, false, true), CloseStep::Exit);
        assert_eq!(close_step(false, false, false, true), CloseStep::Exit);
    }

    /// An outside close of a hidden window must not use up the notice where nobody can see it.
    #[test]
    fn a_hidden_window_does_not_use_up_the_notice() {
        assert_eq!(close_step(true, false, false, false), CloseStep::Hide);
    }

    #[test]
    fn an_unchanged_working_hotkey_is_not_registered_again() {
        let alt_space = Hotkey::parse("Alt+Space").unwrap();
        assert_eq!(hotkey_edit("alt+space", alt_space, true, true, false), HotkeyEdit::Keep);
        assert_eq!(hotkey_edit("Alt+Space", alt_space, true, false, true), HotkeyEdit::Keep);
    }

    #[test]
    fn a_hotkey_that_failed_is_registered_again() {
        let alt_space = Hotkey::parse("Alt+Space").unwrap();
        assert_eq!(hotkey_edit("Alt+Space", alt_space, false, true, false), HotkeyEdit::Apply(alt_space));
        // Not each time Settings closes, though, only when the user leaves the field with it.
        assert_eq!(hotkey_edit("Alt+Space", alt_space, false, false, true), HotkeyEdit::Keep);
    }

    #[test]
    fn a_new_hotkey_is_registered_and_a_wrong_one_explained() {
        let alt_space = Hotkey::parse("Alt+Space").unwrap();
        let ctrl_k = Hotkey::parse("Ctrl+K").unwrap();
        assert_eq!(hotkey_edit("Ctrl+K", alt_space, true, true, false), HotkeyEdit::Apply(ctrl_k));
        assert!(matches!(hotkey_edit("Ctrl+", alt_space, true, true, false), HotkeyEdit::Invalid(_)));
    }

    #[test]
    fn the_hotkey_waits_while_it_is_typed() {
        let alt_space = Hotkey::parse("Alt+Space").unwrap();
        assert_eq!(hotkey_edit("Ctrl+K", alt_space, true, false, false), HotkeyEdit::Wait);
    }

    /// Closing Settings with the caret still in the field never produces a lost focus.
    #[test]
    fn closing_settings_registers_the_typed_hotkey() {
        let alt_space = Hotkey::parse("Alt+Space").unwrap();
        let ctrl_k = Hotkey::parse("Ctrl+K").unwrap();
        assert_eq!(hotkey_edit("Ctrl+K", alt_space, true, false, true), HotkeyEdit::Apply(ctrl_k));
    }

    #[test]
    fn closing_settings_on_a_half_typed_hotkey_shows_the_one_in_effect() {
        let alt_space = Hotkey::parse("Alt+Space").unwrap();
        assert_eq!(hotkey_edit("Ctrl+", alt_space, true, false, true), HotkeyEdit::Keep);
        assert_eq!(hotkey_edit("Ctrl+", alt_space, false, false, true), HotkeyEdit::Keep);
    }

    /// `Shift+Enter` from the bar used to overwrite the saved options with the defaults.
    #[test]
    fn a_query_from_the_bar_does_not_replace_the_saved_options() {
        let own = SearchOptions { regex: true, match_case: true, ..Default::default() };
        assert_eq!(options_to_save(SearchOptions::default(), Some(own)), own);
        assert_eq!(options_to_save(own, None), own);
    }

    /// The default used to be stored as if it had been chosen, so `EDITOR` and the like were
    /// never looked at again after the first run.
    #[test]
    fn a_default_editor_is_not_remembered_as_chosen() {
        let some = |s: &str| Some(s.to_string());
        assert_eq!(editor_to_save("code -n", "code -n"), "");
        assert_eq!(editor_to_save("notepad++", "code -n"), "notepad++");
        assert_eq!(chosen_editor(some(""), None), None);
        // Stored by 0.1.0.
        assert_eq!(chosen_editor(None, some(actions::FALLBACK_EDITOR)), None);
        assert_eq!(chosen_editor(None, some("code")), some("code"));
        // The user prefers the platform's editor to the one in the environment.
        assert_eq!(chosen_editor(some(actions::FALLBACK_EDITOR), some("code")), some(actions::FALLBACK_EDITOR));
        assert_eq!(chosen_editor(some(""), some("code")), None);
    }

    #[test]
    fn options_chosen_after_a_query_from_the_bar_are_saved() {
        let own = SearchOptions { regex: true, ..Default::default() };
        let chosen = SearchOptions { match_path: true, ..Default::default() };
        assert_eq!(options_to_save(chosen, Some(own)), chosen);
    }

    fn tab() -> egui::RawInput {
        press(Key::Tab)
    }

    fn press(key: Key) -> egui::RawInput {
        egui::RawInput {
            events: vec![egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            }],
            ..Default::default()
        }
    }

    /// One frame of the search box, a button after it and another text field, with Tab taken as
    /// `handle_keys` takes it.
    fn frame(ctx: &egui::Context, input: egui::RawInput, query: &mut String, other: &mut String) -> Option<TabMove> {
        let mut moved = None;
        let mut output = ctx.run_ui(input, |ui| {
            moved = take_tab(ui.ctx());
            if moved == Some(TabMove::ToSearchBox) {
                select_all_text(ui.ctx(), egui::Id::unique(SEARCH_BOX_ID), query);
            }
            ui.add(egui::TextEdit::singleline(&mut *query).id(egui::Id::unique(SEARCH_BOX_ID)));
            let _ = ui.button("Next");
            ui.add(egui::TextEdit::singleline(&mut *other).id(egui::Id::unique("other")));
        });
        // No renderer takes the font texture here.
        output.textures_delta.clear();
        moved
    }

    fn focused(ctx: &egui::Context) -> Option<egui::Id> {
        ctx.memory(|m| m.focused())
    }

    /// Tab used to hand the focus from the search box to the next widget in egui's order.
    #[test]
    fn tab_moves_from_the_search_box_to_the_results() {
        let ctx = egui::Context::default();
        let (mut query, mut other) = ("report".to_string(), String::new());
        let _ = frame(&ctx, Default::default(), &mut query, &mut other);
        ctx.memory_mut(|m| m.request_focus(egui::Id::unique(SEARCH_BOX_ID)));
        let _ = frame(&ctx, Default::default(), &mut query, &mut other);

        assert_eq!(frame(&ctx, tab(), &mut query, &mut other), Some(TabMove::ToResults));
        assert_eq!(focused(&ctx), None);
        let _ = frame(&ctx, Default::default(), &mut query, &mut other);
        assert_eq!(focused(&ctx), None);
    }

    #[test]
    fn tab_from_the_results_selects_the_whole_query() {
        let ctx = egui::Context::default();
        let (mut query, mut other) = ("report".to_string(), String::new());
        let _ = frame(&ctx, Default::default(), &mut query, &mut other);

        assert_eq!(frame(&ctx, tab(), &mut query, &mut other), Some(TabMove::ToSearchBox));
        let _ = frame(&ctx, Default::default(), &mut query, &mut other);
        assert_eq!(focused(&ctx), Some(egui::Id::unique(SEARCH_BOX_ID)));
        let range = egui::TextEdit::load_state(&ctx, egui::Id::unique(SEARCH_BOX_ID)).and_then(|s| s.cursor.char_range());
        let all = egui::text::CCursorRange::two(egui::text::CCursor::new(0), egui::text::CCursor::new(6));
        assert_eq!(range.map(|r| r.as_sorted_char_range()), Some(all.as_sorted_char_range()));
    }

    /// egui takes the focus from the field before the app sees the key, so an Esc in the inline
    /// editor or in Settings also cleared the search or closed Settings.
    #[test]
    fn esc_in_a_text_field_only_leaves_the_field() {
        let ctx = egui::Context::default();
        let mut text = String::new();
        let mut was_typing_in = None;
        // One pass of the field, as `ui` does it: whether Esc was taken for the window.
        let mut pass = |input| {
            let mut taken = false;
            let mut output = ctx.run_ui(input, |ui| {
                taken = take_escape(ui.ctx(), was_typing_in);
                ui.add(egui::TextEdit::singleline(&mut text).id(egui::Id::unique("field")));
                was_typing_in = typing_in(ui.ctx());
            });
            output.textures_delta.clear();
            taken
        };
        assert!(pass(press(Key::Escape)), "no field has the focus");
        ctx.memory_mut(|m| m.request_focus(egui::Id::unique("field")));
        pass(Default::default());
        assert!(!pass(press(Key::Escape)));
        assert_eq!(focused(&ctx), None);
        assert!(pass(press(Key::Escape)), "the field was left by the first Esc");
    }

    /// Alt+F4 also started editing the selected file, which then held up closing the window.
    #[test]
    fn a_plain_key_does_not_count_with_alt_held() {
        for (modifiers, taken) in [(Modifiers::NONE, true), (Modifiers::ALT, false), (Modifiers::COMMAND, false)] {
            let mut input = egui::InputState::default();
            input.events = vec![egui::Event::Key { key: Key::F4, physical_key: None, pressed: true, repeat: false, modifiers }];
            assert_eq!(take_plain_key(&mut input, Key::F4), taken, "{modifiers:?}");
            assert_eq!(input.events.is_empty(), taken);
        }
    }

    /// Shift+Down in the preview text selected the next file instead of the next line.
    #[test]
    fn shift_leaves_the_moving_keys_to_text() {
        for (key, taken) in [(Key::ArrowDown, false), (Key::ArrowUp, false), (Key::PageDown, false), (Key::PageUp, false), (Key::Tab, true)] {
            let mut input = egui::InputState::default();
            input.events = vec![egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::SHIFT }];
            assert_eq!(take_plain_key(&mut input, key), taken, "{key:?}");
        }
    }

    #[test]
    fn esc_with_a_menu_open_is_left_to_the_menu() {
        let ctx = egui::Context::default();
        egui::Popup::open_id(&ctx, egui::Id::unique("menu"));
        let mut taken = true;
        let mut output = ctx.run_ui(press(Key::Escape), |ui| {
            taken = take_escape(ui.ctx(), None);
            assert!(ui.input(|i| i.key_pressed(Key::Escape)), "the menu needs the key to close");
        });
        output.textures_delta.clear();
        assert!(!taken);
    }

    #[test]
    fn other_text_fields_keep_tab() {
        let ctx = egui::Context::default();
        let (mut query, mut other) = ("report".to_string(), String::new());
        let _ = frame(&ctx, Default::default(), &mut query, &mut other);
        ctx.memory_mut(|m| m.request_focus(egui::Id::unique("other")));
        let _ = frame(&ctx, Default::default(), &mut query, &mut other);

        assert_eq!(frame(&ctx, tab(), &mut query, &mut other), None);
    }
}
