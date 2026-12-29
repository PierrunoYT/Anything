//! The quick search bar: a small always-on-top window, opened by the global hotkey, that finds and
//! opens things like a launcher does.
//!
//! It is a deferred viewport, because those render on their own: `eframe` runs no UI for the main
//! window while that is hidden, and an immediate viewport only renders as part of its parent. That
//! is also why the state lives behind a mutex and the bar has a searcher of its own.

use crate::actions;
use crate::app::take_plain_key;
use crate::hotkey::{self, BarRequest, BarSignals};
use crate::index::{ATTR_HIDDEN, ATTR_SYSTEM, Index, VolumeIndex, fold_case};
use crate::search::{Hit, SearchOptions, Searcher, Sort};
use crate::util::{group_digits, win32_alias};
use crossbeam_channel::Sender;
use eframe::egui::{self, Align2, FontId, Key, Modifiers, RichText};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The title identifies the window to `hotkey::platform`, which shows and hides it.
pub const TITLE: &str = "Anything Quick Search";

const WIDTH: f32 = 640.0;
const INPUT_HEIGHT: f32 = 52.0;
const ROW_HEIGHT: f32 = 44.0;
const FOOTER_HEIGHT: f32 = 26.0;
/// How many results the bar shows.
const MAX_ROWS: usize = 8;
/// How many hits are ranked. Beyond this a query matches so much that ranking all of it would take
/// longer than the next keystroke does to arrive, and it would not narrow things down anyway.
const RANK_LIMIT: usize = 500_000;
/// How long an opened bar waits to appear on screen before it gives up and counts as closed, so a
/// show that was undone (or never came) does not keep the bar repainting forever.
const FOREGROUND_TIMEOUT: Duration = Duration::from_secs(2);

pub fn viewport_id() -> egui::ViewportId {
    egui::ViewportId::from_hash_of("quick-search-bar")
}

fn height(rows: usize, has_footer: bool) -> f32 {
    INPUT_HEIGHT + rows as f32 * ROW_HEIGHT + if has_footer { FOOTER_HEIGHT } else { 0.0 }
}

// ─── Ranking ────────────────────────────────────────────────────────────────

/// How well a name matches what was typed; lower is better.
fn name_tier(lower_name: &str, needle: &str) -> u8 {
    if needle.is_empty() {
        return 5;
    }
    if lower_name == needle {
        return 0;
    }
    if lower_name.rsplit_once('.').is_some_and(|(stem, _)| stem == needle) {
        return 1;
    }
    if lower_name.starts_with(needle) {
        return 2;
    }
    let at_word_start = lower_name.match_indices(needle).any(|(at, _)| {
        lower_name[..at].chars().next_back().is_some_and(|c| !c.is_alphanumeric())
    });
    if at_word_start {
        3
    } else if lower_name.contains(needle) {
        4
    } else {
        5
    }
}

/// Splits a query at the whitespace outside quotes.
fn terms(query: &str) -> impl Iterator<Item = &str> {
    let mut in_quotes = false;
    query
        .split(move |c: char| {
            if c == '"' {
                in_quotes = !in_quotes;
            }
            c.is_whitespace() && !in_quotes
        })
        .filter(|term| !term.is_empty())
}

/// The first search term that is plain text, which is what names are compared with. Terms with
/// operators (`ext:pdf`, `*.rs`, `!draft`, `a|b`, `src\main`) filter but do not say what the name
/// is. A quoted phrase is plain text whatever it holds; with an operator in front
/// (`!"old copy"`, `folder:"my docs"`) it is not.
fn plain_term(query: &str) -> String {
    let term = terms(query)
        .find_map(|term| {
            if term.starts_with('"') {
                Some(term.trim_matches('"'))
            } else if term.contains([':', '*', '?', '\\', '/', '|', '!', '"']) {
                None
            } else {
                Some(term)
            }
        })
        .unwrap_or_default();
    // As the names it is compared with are stored.
    fold_case(term).into_owned()
}

fn is_launchable(lower_name: &str) -> bool {
    lower_name.ends_with(".lnk") || lower_name.ends_with(".exe")
}

fn depth(v: &VolumeIndex, mut idx: u32) -> u32 {
    let mut depth = 0;
    while idx != 0 && depth < 64 {
        idx = v.entry(idx).parent;
        depth += 1;
    }
    depth
}

/// Name tier, not launchable, hidden, name length, depth. Lower is better.
type Score = (u8, bool, bool, usize, u32);

/// Picks the hits to show, best first: how well the name matches, then programs and shortcuts,
/// then visible items, shorter names and shallower paths. Equal hits keep the search's order.
pub fn rank(index: &Index, hits: &[Hit], query: &str, limit: usize) -> Vec<Hit> {
    let needle = plain_term(query);
    let mut best: Vec<(Score, Hit)> = Vec::with_capacity(limit + 1);
    for &hit in hits.iter().take(RANK_LIMIT) {
        let v = index.volume(hit.vol);
        let name = v.lower_name(hit.idx);
        let attrs = v.entry(hit.idx).attrs;
        let launchable = is_launchable(name);
        // Typing a program's name means that program, more than a file called exactly that.
        let tier = match name_tier(name, &needle) {
            1 if launchable => 0,
            tier => tier,
        };
        let cheap = (tier, !launchable, attrs & (ATTR_HIDDEN | ATTR_SYSTEM) != 0, name.len());
        // The depth takes a walk up the parents, so it is only worked out for contenders.
        if best.len() == limit && best.last().is_some_and(|(s, _)| cheap > (s.0, s.1, s.2, s.3)) {
            continue;
        }
        let score = (cheap.0, cheap.1, cheap.2, cheap.3, depth(v, hit.idx));
        if best.len() == limit && best.last().is_some_and(|(s, _)| score >= *s) {
            continue;
        }
        let at = best.partition_point(|(s, _)| *s <= score);
        best.insert(at, (score, hit));
        best.truncate(limit);
    }
    best.into_iter().map(|(_, hit)| hit).collect()
}

// ─── The bar ────────────────────────────────────────────────────────────────

/// What to do with the selected result.
#[derive(Clone, Copy)]
enum Activate {
    Open,
    Reveal,
    CopyPath,
}

/// What a key press asks the bar to do.
#[derive(Clone, Copy)]
enum Command {
    Close,
    /// Show all results in the main window.
    ShowAll,
    Activate(Activate),
}

pub struct QuickBar {
    ctx: egui::Context,
    index: Index,
    query: String,
    searcher: Searcher,
    latest_generation: u64,
    needs_search: bool,
    searching: bool,
    /// The query of the latest search.
    submitted: String,
    /// The query the rows answer. While it is the one typed, a search still running only repeats
    /// it on a newer index, and the rows can be acted on.
    answered: String,
    /// Snapshot the rows refer to.
    shown: Index,
    rows: Vec<Hit>,
    total: usize,
    selected: usize,
    error: Option<String>,
    signals: Arc<BarSignals>,
    is_open: bool,
    focus_input: bool,
    /// The bar has opened and still has to take the foreground, which it can only once it shows:
    /// when it opened, until it has.
    take_foreground: Option<Instant>,
    /// The window has had the focus since it opened. Until then it not being focused says nothing.
    was_focused: bool,
    /// Where "show in Anything" sends the query.
    to_main: Sender<String>,
    /// Where Open and Show in folder report failures that come after the bar closed: the main
    /// window's status bar.
    shell_errors: std::sync::mpsc::Sender<String>,
    last_height: f32,
}

impl QuickBar {
    pub fn new(
        ctx: egui::Context,
        signals: Arc<BarSignals>,
        to_main: Sender<String>,
        shell_errors: std::sync::mpsc::Sender<String>,
    ) -> Self {
        let repaint = ctx.clone();
        QuickBar {
            ctx,
            index: Index::default(),
            query: String::new(),
            searcher: Searcher::with_ranker(
                move || repaint.request_repaint_of(viewport_id()),
                Box::new(|index, hits, text| rank(index, hits, text, MAX_ROWS)),
            ),
            latest_generation: 0,
            needs_search: false,
            searching: false,
            submitted: String::new(),
            answered: String::new(),
            shown: Index::default(),
            rows: Vec::new(),
            total: 0,
            selected: 0,
            error: None,
            signals,
            is_open: false,
            focus_input: false,
            take_foreground: None,
            was_focused: false,
            to_main,
            shell_errors,
            last_height: height(0, false),
        }
    }

    /// A newer index snapshot. While the bar is closed it is only remembered for the next search.
    pub fn set_index(&mut self, index: Index) {
        self.index = index;
        if self.is_open && !self.query.trim().is_empty() {
            self.needs_search = true;
            self.ctx.request_repaint_of(viewport_id());
        }
    }

    fn clear_results(&mut self) {
        self.rows.clear();
        self.total = 0;
        self.selected = 0;
        self.error = None;
        self.searching = false;
        self.answered.clear();
        self.shown = Index::default();
        // Results of a search still running are dropped when they arrive.
        self.latest_generation = 0;
    }

    /// Hides the bar and forgets the search.
    fn hide(&mut self) {
        hotkey::hide_bar();
        self.is_open = false;
        self.take_foreground = None;
        self.query.clear();
        self.needs_search = false;
        self.clear_results();
    }

    /// The bar closes itself: the next hotkey press opens it again.
    fn close(&mut self) {
        // Hide first: a hotkey press after `closed` queues its show behind this hide, so the
        // window opens. The other order let a press in between queue its show first, and the hide
        // then left the bar marked open but off screen.
        self.hide();
        self.signals.closed();
    }

    /// The full path of the selected row.
    fn selected_path(&self) -> Option<String> {
        self.rows.get(self.selected).map(|hit| self.shown.volume(hit.vol).full_path(hit.idx))
    }

    fn poll(&mut self) {
        while let Ok(res) = self.searcher.results.try_recv() {
            if res.generation != self.latest_generation {
                continue;
            }
            self.searching = false;
            self.error = res.error;
            // The same query on a newer index can put the selected item in another row: the
            // selection follows it. The results of a new query start at the top.
            let keep = if self.answered == self.submitted { self.selected_path() } else { None };
            self.answered.clone_from(&self.submitted);
            if self.error.is_none() {
                self.rows = res.top;
                self.total = res.hits.len();
                self.shown = res.index;
                self.selected = keep
                    .and_then(|path| self.rows.iter().position(|hit| self.shown.volume(hit.vol).full_path(hit.idx) == path))
                    .unwrap_or(0);
            } else {
                // The rows belong to an older query; Enter must not open one of them while the
                // footer reports an error for what is typed now.
                self.rows.clear();
                self.total = 0;
                self.selected = 0;
                self.shown = Index::default();
            }
        }
        if std::mem::take(&mut self.needs_search) {
            if self.query.trim().is_empty() {
                self.clear_results();
            } else {
                self.searching = true;
                self.submitted.clone_from(&self.query);
                self.latest_generation =
                    self.searcher.submit(self.index.clone(), &self.query, SearchOptions::default(), Sort::default());
            }
        }
    }

    fn activate(&mut self, action: Activate, ctx: &egui::Context) {
        let Some(&hit) = self.rows.get(self.selected) else { return };
        let full = self.shown.volume(hit.vol).full_path(hit.idx);
        let result = match action {
            Activate::CopyPath => {
                ctx.copy_text(full);
                Ok(())
            }
            // The shell would act on a different item for these, as in the main window (FC-15);
            // elsewhere such names are ordinary.
            _ if cfg!(windows) && win32_alias(&full) => Err(std::io::Error::other(
                "the name ends in a dot or space or is a device name, so Windows would open a different item",
            )),
            // The shell can block for seconds (slow share, placeholder, handler load), and this
            // runs on the UI thread, so the launch goes to a worker and the bar closes at once.
            Activate::Open | Activate::Reveal => {
                let path = PathBuf::from(&full);
                let reveal = matches!(action, Activate::Reveal);
                let errors = self.shell_errors.clone();
                let main = self.ctx.clone();
                actions::in_background(
                    move || if reveal { actions::reveal(&path) } else { actions::open(&path) },
                    move |result| {
                        if let Err(e) = result {
                            let _ = errors.send(e.to_string());
                            main.request_repaint();
                        }
                    },
                )
            }
        };
        match result {
            Ok(()) => self.close(),
            Err(e) => self.error = Some(format!("Failed: {e}")),
        }
    }

    /// Takes this frame's key presses. Moving the selection happens at once; what a key asks for
    /// is returned and run by `run` after the text box has taken this frame's typing. Typing and
    /// Enter can arrive in one frame, and acting before the edit would use the previous query's
    /// rows and text.
    fn read_keys(&mut self, ctx: &egui::Context) -> Option<Command> {
        let (mut close, mut to_main, mut action) = (false, false, None);
        let mut nav = 0isize;
        ctx.input_mut(|i| {
            close = take_plain_key(i, Key::Escape);
            if take_plain_key(i, Key::ArrowDown) {
                nav = 1;
            }
            if take_plain_key(i, Key::ArrowUp) {
                nav = -1;
            }
            if i.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::C) {
                action = Some(Activate::CopyPath);
            } else if i.consume_key(Modifiers::COMMAND, Key::Enter) {
                action = Some(Activate::Reveal);
            } else if i.consume_key(Modifiers::SHIFT, Key::Enter) {
                to_main = true;
            } else if take_plain_key(i, Key::Enter) {
                action = Some(Activate::Open);
            }
        });
        if nav != 0 && !self.rows.is_empty() {
            self.selected = (self.selected as isize + nav).rem_euclid(self.rows.len() as isize) as usize;
        }
        if close {
            Some(Command::Close)
        } else if to_main {
            Some(Command::ShowAll)
        } else {
            action.map(Command::Activate)
        }
    }

    fn run(&mut self, command: Command, ctx: &egui::Context) {
        match command {
            Command::Close => self.close(),
            Command::ShowAll => {
                let _ = self.to_main.send(self.query.clone());
                ctx.request_repaint_of(egui::ViewportId::ROOT);
                self.close();
            }
            // The rows are those of an older query until the search for this one has answered.
            Command::Activate(_) if self.answered != self.query => {}
            Command::Activate(action) => self.activate(action, ctx),
        }
    }

    fn row(&mut self, ui: &mut egui::Ui, i: usize, hit: Hit) -> bool {
        let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), ROW_HEIGHT), egui::Sense::hover());
        // Known by its path, not its place: when a live update moves the rows between pressing and
        // releasing the button, the click must not open what has taken the place.
        let path = self.shown.volume(hit.vol).full_path(hit.idx);
        let resp = ui.interact(rect, ui.scope_id().with(path), egui::Sense::click());
        // Only a moving pointer selects: the bar may open with the pointer resting over a row.
        if resp.hovered() && ui.input(|inp| inp.pointer.delta() != egui::Vec2::ZERO) {
            self.selected = i;
        }
        let visuals = ui.visuals();
        if self.selected == i {
            ui.painter().rect_filled(rect, 4.0, visuals.selection.bg_fill);
        }
        let (strong, weak) = if self.selected == i {
            (visuals.selection.stroke.color, visuals.selection.stroke.color.gamma_multiply(0.75))
        } else {
            (visuals.strong_text_color(), visuals.weak_text_color())
        };
        let v = self.shown.volume(hit.vol);
        let icon = if v.entry(hit.idx).is_dir() { "🗀" } else { "🗋" };
        let painter = ui.painter().with_clip_rect(rect.shrink2(egui::vec2(8.0, 0.0)));
        let left = rect.left() + 10.0;
        painter.text(egui::pos2(left, rect.center().y), Align2::LEFT_CENTER, icon, FontId::proportional(20.0), weak);
        let text_left = left + 30.0;
        painter.text(
            egui::pos2(text_left, rect.top() + 13.0),
            Align2::LEFT_CENTER,
            v.name(hit.idx),
            FontId::proportional(15.0),
            strong,
        );
        painter.text(
            egui::pos2(text_left, rect.top() + 31.0),
            Align2::LEFT_CENTER,
            v.parent_path(hit.idx),
            FontId::proportional(11.5),
            weak,
        );
        resp.clicked()
    }

    /// Closes and opens the bar as asked since the last frame: by the window itself
    /// (`close_requested`) and by the hotkey (`request`).
    fn follow(&mut self, close_requested: bool, request: BarRequest) {
        if close_requested && !request.open {
            self.close();
        } else if close_requested || request.close {
            // The hotkey has already marked the bar closed, and may have reopened it since. If it
            // has, the bar stays marked open, so that the next press closes it again.
            self.hide();
        }
        if request.open {
            // Queued after any hide this bar has queued, in this frame or an earlier one: the
            // hotkey's own show can come before a hide from a request taken just before it, and
            // then the bar would be open but hidden. Showing a shown window again does nothing.
            hotkey::show_bar();
            self.is_open = true;
            self.focus_input = true;
            self.take_foreground = Some(Instant::now());
            self.was_focused = false;
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        // Alt+F4 and the like: eframe leaves closing a secondary window to the viewport's owner.
        let close_requested = ctx.input(|i| i.viewport().close_requested());
        self.follow(close_requested, self.signals.take());
        if let Some(since) = self.take_foreground {
            if hotkey::focus_bar() {
                self.take_foreground = None;
            } else if since.elapsed() > FOREGROUND_TIMEOUT {
                // It never showed: count it closed, so the next press opens it again.
                self.close();
            } else {
                ctx.request_repaint_after(Duration::from_millis(15));
            }
        }
        match ctx.input(|i| i.viewport().focused) {
            Some(true) => self.was_focused = true,
            // Clicking elsewhere dismisses the bar.
            Some(false) if self.was_focused && self.is_open => self.close(),
            _ => {}
        }
        self.poll();
        let command = if self.is_open { self.read_keys(&ctx) } else { None };

        let mut clicked = None;
        let frame = egui::Frame::central_panel(ui.style()).inner_margin(egui::Margin::symmetric(10, 0));
        egui::CentralPanel::default().frame(frame).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            ui.allocate_ui(egui::vec2(ui.available_width(), INPUT_HEIGHT), |ui| {
                ui.set_min_height(INPUT_HEIGHT);
                ui.centered_and_justified(|ui| {
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut self.query)
                            .hint_text("Search files, folders and programs…")
                            .font(FontId::proportional(20.0))
                            .frame(egui::Frame::NONE)
                            .align(egui::Align2::LEFT_CENTER),
                    );
                    if std::mem::take(&mut self.focus_input) || !resp.has_focus() {
                        resp.request_focus();
                    }
                    if resp.changed() {
                        self.needs_search = true;
                        ctx.request_repaint();
                    }
                });
            });
            let rows = self.rows.clone();
            for (i, hit) in rows.into_iter().enumerate() {
                if self.row(ui, i, hit) {
                    clicked = Some(i);
                }
            }
            if self.has_footer() {
                ui.allocate_ui(egui::vec2(ui.available_width(), FOOTER_HEIGHT), |ui| {
                    ui.set_min_height(FOOTER_HEIGHT);
                    ui.centered_and_justified(|ui| {
                        ui.label(self.footer(ui.visuals()));
                    });
                });
            }
        });
        if let Some(command) = command {
            self.run(command, &ctx);
        }
        if let Some(i) = clicked {
            self.selected = i;
            // Through `run`, like Enter: text typed this frame makes the clicked row a stale one.
            self.run(Command::Activate(Activate::Open), &ctx);
        }

        let wanted = height(self.rows.len(), self.has_footer());
        if wanted != self.last_height {
            self.last_height = wanted;
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(WIDTH, wanted)));
        }
    }

    fn has_footer(&self) -> bool {
        !self.query.trim().is_empty()
    }

    fn footer(&self, visuals: &egui::Visuals) -> RichText {
        if let Some(err) = &self.error {
            return RichText::new(err).small().color(visuals.error_fg_color);
        }
        let text = if !self.rows.is_empty() {
            format!(
                "{} results   ·   Enter open   ·   Ctrl+Enter show in folder   ·   Shift+Enter all results",
                group_digits(self.total)
            )
        } else if self.searching {
            "Searching…".to_string()
        } else if self.index.volumes.is_empty() {
            "Indexing drives…".to_string()
        } else {
            "No results".to_string()
        };
        RichText::new(text).small().weak()
    }
}

/// Keeps the bar's window alive. Called on every pass of the main window; the window itself stays
/// hidden until the hotkey shows it.
pub fn register(ctx: &egui::Context, bar: &Arc<Mutex<QuickBar>>) {
    let builder = egui::ViewportBuilder::default()
        .with_title(TITLE)
        .with_inner_size([WIDTH, height(0, false)])
        .with_decorations(false)
        .with_resizable(false)
        .with_always_on_top()
        .with_taskbar(false)
        .with_visible(false);
    let bar = Arc::clone(bar);
    ctx.show_viewport_deferred(viewport_id(), builder, move |ui, _class| {
        #[cfg(windows)]
        crate::renderer::finish_frame();
        bar.lock().unwrap_or_else(|e| e.into_inner()).ui(ui);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::{ATTR_DIRECTORY, Source, VolumeBuilder};
    use std::time::Duration;

    #[test]
    fn plain_term_reads_quoted_phrases() {
        assert_eq!(plain_term("\"Visual Studio\" ext:exe"), "visual studio");
        assert_eq!(plain_term("ext:exe \"Visual Studio\""), "visual studio");
        // Inside the quotes everything is literal text.
        assert_eq!(plain_term("\"a:b\""), "a:b");
        // Still being typed.
        assert_eq!(plain_term("\"visual stu"), "visual stu");
    }

    #[test]
    fn quoted_queries_rank_by_name() {
        let names = [("my visual studio notes", 0), ("visual studio", 0), ("visual studio.exe", 0)];
        assert_eq!(
            ranked(&names, "\"visual studio\"", 10),
            ["visual studio.exe", "visual studio", "my visual studio notes"]
        );
    }

    /// The term is compared with names lowercased by the index, where every small sigma is `σ`.
    #[test]
    fn terms_rank_as_names_are_stored() {
        let names = [("η ΟΔΟΣ", 0), ("ΟΔΟΣ κέντρου", 0)];
        assert_eq!(ranked(&names, "οδος", 10), ["ΟΔΟΣ κέντρου", "η ΟΔΟΣ"]);
    }

    #[test]
    fn name_tiers_prefer_closer_matches() {
        assert_eq!(name_tier("code", "code"), 0);
        assert_eq!(name_tier("code.exe", "code"), 1);
        assert_eq!(name_tier("codec.dll", "code"), 2);
        assert_eq!(name_tier("visual code.txt", "code"), 3);
        assert_eq!(name_tier("my_code.txt", "code"), 3);
        assert_eq!(name_tier("barcode.txt", "code"), 4);
        assert_eq!(name_tier("other.txt", "code"), 5);
        assert_eq!(name_tier("anything", ""), 5);
    }

    #[test]
    fn plain_term_skips_operators() {
        assert_eq!(plain_term("Report ext:pdf"), "report");
        assert_eq!(plain_term("ext:pdf Report"), "report");
        assert_eq!(plain_term("!draft *.rs src\\main a|b Notes"), "notes");
        assert_eq!(plain_term("!\"old copy\" folder:\"my docs\" Notes"), "notes");
        assert_eq!(plain_term("ext:pdf"), "");
        assert_eq!(plain_term("  "), "");
    }

    fn index(names: &[(&str, u32)]) -> (Index, Vec<Hit>) {
        let mut b = VolumeBuilder::new('C');
        let deep = b.push("deep", 0, ATTR_DIRECTORY, 0, 0);
        let mut ids = Vec::new();
        for &(name, attrs) in names {
            // A name starting with `~` goes one folder deeper, under the name after it.
            let (name, parent) = name.strip_prefix('~').map_or((name, 0), |n| (n, deep));
            ids.push(b.push(name, parent, attrs, 0, 0));
        }
        let v = b.finish(Source::Walk, Duration::ZERO).unwrap();
        let index = Index::default().with_volume(Arc::new(v));
        let hits = ids.into_iter().map(|idx| Hit { vol: 0, idx }).collect();
        (index, hits)
    }

    fn ranked(names: &[(&str, u32)], query: &str, limit: usize) -> Vec<String> {
        let (index, hits) = index(names);
        rank(&index, &hits, query, limit).iter().map(|h| index.volume(h.vol).name(h.idx).to_string()).collect()
    }

    #[test]
    fn ranks_closer_names_first() {
        let names = [("barcode.txt", 0), ("codec.dll", 0), ("code.exe", 0), ("my code.txt", 0), ("code", 0)];
        assert_eq!(ranked(&names, "CODE", 10), ["code.exe", "code", "codec.dll", "my code.txt", "barcode.txt"]);
    }

    /// Git for Windows ships an extensionless `notepad` that must not beat the real program.
    #[test]
    fn a_program_beats_a_file_named_exactly_like_it() {
        let names = [("notepad", 0), ("notepad.exe", 0), ("notepad.txt", 0)];
        assert_eq!(ranked(&names, "notepad", 10), ["notepad.exe", "notepad", "notepad.txt"]);
    }

    #[test]
    fn programs_and_shortcuts_beat_other_files() {
        let names = [("notes.txt", 0), ("notes.lnk", 0), ("notes.exe", 0)];
        assert_eq!(ranked(&names, "notes", 10), ["notes.lnk", "notes.exe", "notes.txt"]);
    }

    #[test]
    fn hidden_items_and_deep_paths_come_later() {
        let names = [("a.txt", ATTR_HIDDEN), ("~b.txt", 0), ("c.txt", 0), ("d.txt", ATTR_SYSTEM)];
        assert_eq!(ranked(&names, "txt", 10), ["c.txt", "b.txt", "a.txt", "d.txt"]);
    }

    #[test]
    fn equal_hits_keep_the_search_order() {
        let names = [("b.txt", 0), ("a.txt", 0), ("c.txt", 0)];
        assert_eq!(ranked(&names, "ext:txt", 10), ["b.txt", "a.txt", "c.txt"]);
    }

    #[test]
    fn the_limit_keeps_the_best() {
        let names = [("zz code", 0), ("code b", 0), ("code", 0), ("code a", 0)];
        assert_eq!(ranked(&names, "code", 2), ["code", "code b"]);
        assert_eq!(ranked(&names, "code", 0), Vec::<String>::new());
    }

    /// An open bar showing the rows of an earlier query "code".
    fn bar_showing_rows() -> QuickBar {
        let (index, hits) = index(&[("code.exe", 0), ("code.txt", 0)]);
        let (to_main, _) = crossbeam_channel::unbounded();
        let (errors, _) = std::sync::mpsc::channel();
        let mut bar = QuickBar::new(egui::Context::default(), Arc::default(), to_main, errors);
        bar.index = index.clone();
        bar.shown = index;
        bar.total = hits.len();
        bar.rows = hits;
        bar.query = "code".into();
        bar.submitted = "code".into();
        bar.answered = "code".into();
        bar.is_open = true;
        bar
    }

    /// Runs the bar's search and takes its answer.
    fn finish_search(bar: &mut QuickBar) {
        let start = std::time::Instant::now();
        loop {
            bar.poll();
            if !bar.searching {
                break;
            }
            assert!(start.elapsed() < Duration::from_secs(10), "the search never answered");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_query_error_drops_the_rows_of_the_previous_query() {
        let mut bar = bar_showing_rows();
        bar.query = "regex:(".into();
        bar.needs_search = true;
        finish_search(&mut bar);
        assert!(bar.error.is_some());
        assert!(bar.rows.is_empty(), "Enter would open a result of the old query");
    }

    #[test]
    fn enter_waits_for_the_search_of_what_was_typed() {
        let ctx = egui::Context::default();
        let copy = Command::Activate(Activate::CopyPath);
        let mut bar = bar_showing_rows();
        bar.query = "code t".into();
        bar.needs_search = true;
        bar.run(copy, &ctx);
        assert!(bar.is_open, "acted on rows of an older query, before its search started");
        bar.poll();
        bar.run(copy, &ctx);
        assert!(bar.is_open, "acted on rows of an older query, during the search");
        let mut bar = bar_showing_rows();
        bar.run(copy, &ctx);
        assert!(!bar.is_open, "the bar should act on rows that match the query");
    }

    /// Followed drives publish an index every few seconds. The search it repeats used to swallow
    /// an Enter pressed meanwhile.
    #[test]
    fn enter_works_while_the_same_query_is_refreshed() {
        let ctx = egui::Context::default();
        for (searching, needs_search) in [(true, false), (false, true)] {
            let mut bar = bar_showing_rows();
            bar.searching = searching;
            bar.needs_search = needs_search;
            bar.run(Command::Activate(Activate::CopyPath), &ctx);
            assert!(!bar.is_open, "ignored during a refresh (searching: {searching})");
        }
    }

    /// The refreshed results used to select the first row, so Enter opened another item.
    #[test]
    fn a_refresh_keeps_the_selected_item() {
        let mut bar = bar_showing_rows();
        bar.selected = 1;
        assert!(bar.selected_path().is_some_and(|p| p.ends_with("code.txt")));

        bar.set_index(index(&[("code.lnk", 0), ("code.exe", 0), ("code.txt", 0)]).0);
        finish_search(&mut bar);
        assert_eq!(bar.selected, 2);
        assert!(bar.selected_path().is_some_and(|p| p.ends_with("code.txt")));

        bar.set_index(index(&[("code.lnk", 0), ("code.exe", 0)]).0);
        finish_search(&mut bar);
        assert_eq!(bar.selected, 0, "the selected item is gone");
    }

    /// The button goes down on one result, a live update puts another one there, and the button
    /// comes up: the click used to open the one that had taken the place.
    #[test]
    fn a_click_opens_the_item_that_was_pressed() {
        let ctx = egui::Context::default();
        let mut bar = bar_showing_rows();
        // One pass of the rows: the name of the one clicked in it.
        let pass = |bar: &mut QuickBar, events: Vec<egui::Event>| {
            let mut clicked = None;
            let mut output = ctx.run_ui(egui::RawInput { events, ..Default::default() }, |ui| {
                for (i, hit) in bar.rows.clone().into_iter().enumerate() {
                    if bar.row(ui, i, hit) {
                        clicked = Some(bar.shown.volume(hit.vol).name(hit.idx).to_owned());
                    }
                }
            });
            output.textures_delta.clear();
            clicked
        };
        let at = egui::pos2(50.0, ROW_HEIGHT / 2.0);
        let button = |pressed| egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() };
        pass(&mut bar, vec![egui::Event::PointerMoved(at)]);
        assert_eq!(pass(&mut bar, vec![button(true)]), None);
        assert_eq!(pass(&mut bar, vec![button(false)]).as_deref(), Some("code.exe"));

        pass(&mut bar, vec![button(true)]);
        bar.rows.swap(0, 1);
        let clicked = pass(&mut bar, vec![button(false)]);
        assert_ne!(clicked.as_deref(), Some("code.txt"), "opened what took the place");
    }

    #[test]
    fn a_new_query_starts_at_the_first_row() {
        let mut bar = bar_showing_rows();
        bar.selected = 1;
        bar.query = "cod".into();
        bar.needs_search = true;
        finish_search(&mut bar);
        assert_eq!((bar.rows.len(), bar.selected), (2, 0));
    }

    /// Alt+F4 in the frame the hotkey reopens the bar: the bar ends up open, so the next press
    /// has to close it rather than "open" it again.
    #[test]
    fn a_close_request_gives_way_to_a_reopen() {
        let mut bar = bar_showing_rows();
        bar.is_open = false;
        assert!(bar.signals.toggle());
        bar.follow(true, bar.signals.take());
        assert!(bar.is_open);
        assert!(!bar.signals.toggle(), "the next press should close the bar");

        let mut bar = bar_showing_rows();
        assert!(bar.signals.toggle());
        bar.follow(false, bar.signals.take());
        bar.follow(true, bar.signals.take());
        assert!(!bar.is_open);
        assert!(bar.signals.toggle(), "the next press should open the closed bar");
    }
}
