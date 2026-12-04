//! GNU Screen sessions: the Screen helper pane.
//!
//! The pane lists the sessions running on the session's host as cards, asks the host to
//! detach, rename or end one, and types an attach command into the tab's terminal so the
//! terminal ends up inside the session. Every question and every change goes through
//! [`CommandAccess`], so nothing here touches the connection directly.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use egui::{Sense, Ui, UiBuilder};
use wassh_core::{HeaderHealth, Palette, Platform, RADIUS};
use wassh_ui::to_color32;
use wassh_ui::widgets::{
    Button, MenuItem, MenuState, ToastKind, dialog_width, empty_state, footer, modal, small_button,
    small_button_enabled, text_input, truncating_galley,
};

use crate::command::{CommandAccess, CommandOutput};
use crate::plugin::{Plugin, PluginContext};
use crate::{PluginId, PluginManifest};

/// Key the session list is asked for under.
const LIST_KEY: &str = "screen.list";
/// Key a change (detach, rename, quit) runs under.
const ACTION_KEY: &str = "screen.action";
/// How long a list answer is trusted while the pane is open.
const REFRESH: Duration = Duration::from_secs(5);
/// How soon to draw again while a command is in flight.
const BUSY_POLL: Duration = Duration::from_millis(300);
/// Line the start times follow the list on.
const PS_MARKER: &str = "__WASSH_PS__";
/// What is asked of the host: the sockets, then when each session started.
///
/// The C locale keeps both dates in a form this pane can parse; it then shows them in
/// the local, year-first order.
const LIST_COMMAND: &str = "LC_ALL=C screen -ls; echo __WASSH_PS__; LC_ALL=C ps -eo pid=,lstart=";
/// Width of one session card.
const CARD_WIDTH: f32 = 216.0;
/// Height of one session card: a title, a line of facts and a button row.
const CARD_HEIGHT: f32 = 88.0;
/// Space between a card's edge and its content.
const CARD_PADDING: f32 = 10.0;
/// Size of a card's title.
const TITLE_SIZE: f32 = 13.0;
/// Size of the muted line under a card's title.
const FACT_SIZE: f32 = 11.0;
/// Height of the row a card's buttons sit in.
const BUTTON_ROW_HEIGHT: f32 = 20.0;
/// Width of the rename dialog.
const RENAME_DIALOG_WIDTH: f32 = 420.0;
/// Words `screen -ls` uses to describe a session's state.
const STATE_WORDS: [&str; 6] = [
    "attached",
    "detached",
    "dead",
    "multi",
    "unreachable",
    "remote",
];

/// What `screen -ls` says about a session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ScreenState {
    /// A client is on it.
    Attached,
    /// Nobody is on it.
    Detached,
    /// The socket outlived its session.
    Dead,
    /// It lives on another host, or is dead.
    Unreachable,
    /// Something this pane does not know how to read.
    #[default]
    Unknown,
}

impl ScreenState {
    /// Whether a client is on the session right now.
    pub fn is_attached(self) -> bool {
        matches!(self, Self::Attached)
    }
}

/// One session `screen -ls` listed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScreenSession {
    /// Process id of the screen server; also how every command addresses it.
    pub pid: u32,
    /// The part after the pid: a chosen name, or screen's own `tty.host` suffix.
    pub name: String,
    /// What is on the session.
    pub state: ScreenState,
    /// When it started, in the year-first order the app shows dates in.
    pub started: Option<String>,
}

impl ScreenSession {
    /// The identification string `screen -ls` prints and every command accepts.
    pub fn socket(&self) -> String {
        format!("{}.{}", self.pid, self.name)
    }

    /// The name a card shows: the chosen name, or the pid when screen named the session.
    pub fn title(&self) -> String {
        if self.is_named() {
            self.name.clone()
        } else {
            format!("Screen {}", self.pid)
        }
    }

    /// Whether the name was chosen rather than derived from the tty.
    fn is_named(&self) -> bool {
        !(self.name.starts_with("pts-") || self.name.starts_with("tty"))
    }
}

/// Sessions in the output of [`LIST_COMMAND`], with the start times folded in.
///
/// Ordered by pid so the cards keep their places between refreshes.
pub fn parse_sessions(output: &str) -> Vec<ScreenSession> {
    let (list, _) = split_ps(output);
    let times = parse_start_times(output);
    let mut sessions: Vec<ScreenSession> = list
        .lines()
        .filter_map(|line| {
            let mut session = parse_line(line)?;
            if session.started.is_none() {
                session.started = times.get(&session.pid).cloned();
            }
            session.started = session.started.map(|text| local_start(&text));
            Some(session)
        })
        .collect();
    sessions.sort_by_key(|session| session.pid);
    sessions
}

/// When each pid started, from the `ps` half of the output.
pub fn parse_start_times(output: &str) -> BTreeMap<u32, String> {
    let (_, ps) = split_ps(output);
    let mut times = BTreeMap::new();
    for line in ps.lines() {
        let line = line.trim();
        let end = line.find(char::is_whitespace).unwrap_or(line.len());
        let Ok(pid) = line[..end].parse::<u32>() else {
            continue;
        };
        let started = collapse(&line[end..]);
        if !started.is_empty() {
            times.insert(pid, started);
        }
    }
    times
}

/// The list and the start times, split where [`PS_MARKER`] sits.
fn split_ps(output: &str) -> (&str, &str) {
    output.split_once(PS_MARKER).unwrap_or((output, ""))
}

/// One `pid.name (state)` line of `screen -ls`.
fn parse_line(line: &str) -> Option<ScreenSession> {
    let trimmed = line.trim();
    let (pid, rest) = trimmed.split_once('.')?;
    if pid.is_empty() || !pid.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let pid = pid.parse().ok()?;
    let rest = rest.trim_start();
    let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    // A socket with no name left (`1234.  (Detached)`) is not a session to draw.
    if end == 0 || rest.starts_with('(') {
        return None;
    }
    let fields = &rest[end..];
    Some(ScreenSession {
        pid,
        name: rest[..end].to_owned(),
        state: parse_state(fields),
        started: parse_time(fields),
    })
}

/// The state the parenthesised fields name.
fn parse_state(fields: &str) -> ScreenState {
    let fields = fields.to_ascii_lowercase();
    if fields.contains("dead") {
        ScreenState::Dead
    } else if fields.contains("detached") {
        ScreenState::Detached
    } else if fields.contains("attached") {
        ScreenState::Attached
    } else if fields.contains("unreachable") || fields.contains("remote") {
        ScreenState::Unreachable
    } else {
        ScreenState::Unknown
    }
}

/// The creation time some screen builds print beside the state.
fn parse_time(fields: &str) -> Option<String> {
    for group in fields.split('(').skip(1) {
        let end = group.find(')')?;
        let text = collapse(&group[..end]);
        let lower = text.to_ascii_lowercase();
        if text.is_empty() || STATE_WORDS.iter().any(|word| lower.contains(word)) {
            continue;
        }
        return Some(text);
    }
    None
}

/// `text` with its runs of whitespace folded into single spaces.
fn collapse(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Months `ps` prints under `LC_ALL=C`.
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// A host start time as `YYYY-MM-DD HH:MM:SS`, the order the app shows dates in.
///
/// The host prints it in its own locale — `screen` as `MM/DD/YYYY HH:MM:SS`, `ps` as
/// `Www Mmm D HH:MM:SS YYYY`. Anything else is left as it came.
pub fn local_start(raw: &str) -> String {
    let parts: Vec<&str> = raw.split_whitespace().collect();
    let stamp = match parts.as_slice() {
        [date, time] => screen_stamp(date, time),
        [_, month, day, time, year] => ps_stamp(month, day, time, year),
        _ => None,
    };
    stamp.unwrap_or_else(|| raw.to_owned())
}

fn screen_stamp(date: &str, time: &str) -> Option<String> {
    let [month, day, year] = numbers(date, '/')?;
    stamp(year, month, day, time)
}

fn ps_stamp(month: &str, day: &str, time: &str, year: &str) -> Option<String> {
    let month = MONTHS
        .iter()
        .position(|name| name.eq_ignore_ascii_case(month))? as u32
        + 1;
    stamp(year.parse().ok()?, month, day.parse().ok()?, time)
}

fn stamp(year: u32, month: u32, day: u32, time: &str) -> Option<String> {
    let [hour, minute, second] = numbers(time, ':')?;
    let valid = (1..=12).contains(&month)
        && (1..=31).contains(&day)
        && hour < 24
        && minute < 60
        && second < 60;
    valid.then(|| format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}"))
}

/// The three numbers in `text`, split on `separator`.
fn numbers<const N: usize>(text: &str, separator: char) -> Option<[u32; N]> {
    let mut values = [0; N];
    let mut parts = text.split(separator);
    for value in &mut values {
        *value = parts.next()?.parse().ok()?;
    }
    parts.next().is_none().then_some(values)
}

/// Quote a value for the POSIX shell `screen` runs under.
pub fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// A name this pane can pass to `screen -S`: filled in and free of whitespace.
pub fn usable_name(name: &str) -> Option<&str> {
    let name = name.trim();
    (!name.is_empty() && !name.chars().any(char::is_whitespace)).then_some(name)
}

/// Attach to `session` in this terminal, taking it over from other clients.
pub fn attach_command(session: &ScreenSession) -> String {
    format!("screen -d -r {}\n", session.pid)
}

/// Attach to `session` in this terminal, leaving other clients on it.
pub fn attach_only_command(session: &ScreenSession) -> String {
    format!("screen -r {}\n", session.pid)
}

/// What to paste to attach to `session` from another terminal.
pub fn copy_command(session: &ScreenSession) -> String {
    attach_only_command(session).trim_end().to_owned()
}

/// Detach every client from `session`.
pub fn detach_command(session: &ScreenSession) -> String {
    format!("screen -d {}", quote(&session.socket()))
}

/// End `session` and everything running in it.
pub fn quit_command(session: &ScreenSession) -> String {
    format!("screen -S {} -X quit", quote(&session.socket()))
}

/// Give `session` another name, as `screen -ls` and `screen -r` will show it.
pub fn rename_command(socket: &str, to: &str) -> String {
    format!("screen -S {} -X sessionname {}", quote(socket), quote(to))
}

/// Remove the sockets left behind by sessions that are gone.
pub fn wipe_command() -> &'static str {
    "screen -wipe"
}

/// Start a named session in this terminal.
pub fn create_command(name: &str) -> String {
    format!("screen -S {}\n", quote(name))
}

/// Start a named session with nobody attached to it.
pub fn create_detached_command(name: &str) -> String {
    format!("screen -dmS {}", quote(name))
}

/// What a menu row does to one session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MenuAction {
    Attach,
    AttachOnly,
    Copy,
    Detach,
    Rename,
    Quit,
    Wipe,
}

/// A session being renamed, and the name typed so far.
struct Rename {
    pid: u32,
    title: String,
    socket: String,
    draft: String,
    /// The field takes the keyboard on the next frame.
    focus: bool,
}

/// The Screen helper pane.
#[derive(Default)]
pub struct ScreenHelper {
    sessions: Vec<ScreenSession>,
    /// When the list was last asked for, so one answer is not asked for twice.
    asked_at: Option<Instant>,
    /// The list is in flight.
    awaiting: bool,
    /// A change is in flight.
    action_running: bool,
    /// What the running change was meant to do, for the toast when it fails.
    action_note: Option<String>,
    /// The host has no `screen`.
    missing: bool,
    /// Why the last list failed, when it did for a reason other than a missing screen.
    error: Option<String>,
    new_name: String,
    menu: MenuState,
    menu_picks: Vec<Option<MenuAction>>,
    /// The session the open menu belongs to.
    menu_target: Option<u32>,
    rename: Option<Rename>,
    toasts: Vec<(ToastKind, String)>,
    caption: Option<(String, HeaderHealth)>,
}

impl ScreenHelper {
    /// Whether a command is in flight, so the host should draw again soon.
    fn busy(&self) -> bool {
        self.awaiting || self.action_running
    }

    /// The state line the pane header shows.
    fn header_caption(&self) -> (String, HeaderHealth) {
        if self.missing {
            return ("no screen".to_owned(), HeaderHealth::Bad);
        }
        if self.sessions.is_empty() {
            return ("no sessions".to_owned(), HeaderHealth::Ok);
        }
        let attached = self
            .sessions
            .iter()
            .filter(|session| session.state.is_attached())
            .count();
        (
            format!("{} sessions · {attached} attached", self.sessions.len()),
            HeaderHealth::Ok,
        )
    }

    fn toast(&mut self, kind: ToastKind, text: String) {
        self.toasts.push((kind, text));
    }

    /// Ask for the list, or read the answer to the last ask.
    fn poll(&mut self, access: &mut dyn CommandAccess) {
        if self.action_running && !access.is_running(ACTION_KEY) {
            self.action_running = false;
            let note = self.action_note.take().unwrap_or_default();
            if let Some(reason) = action_failure(access) {
                self.toast(ToastKind::Error, format!("{note} failed: {reason}"));
            }
            // Whatever happened, the list is older than it.
            self.asked_at = None;
        }
        if self.awaiting && !access.is_running(LIST_KEY) {
            self.awaiting = false;
            self.read_list(access);
        }
        let due = self.asked_at.is_none_or(|at| at.elapsed() >= REFRESH);
        if due && !self.awaiting && !self.action_running {
            access.exec(LIST_KEY, LIST_COMMAND);
            self.awaiting = true;
            self.asked_at = Some(Instant::now());
        }
    }

    /// Take the finished list apart.
    fn read_list(&mut self, access: &dyn CommandAccess) {
        let output = access.output(LIST_KEY).cloned().unwrap_or_default();
        let failure = access.failure(LIST_KEY).map(str::to_owned);
        if let Some(reason) = missing_screen(&output) {
            self.missing = true;
            self.error = Some(reason);
            self.sessions.clear();
        } else {
            self.missing = false;
            self.error = failure.filter(|text| !text.trim().is_empty());
            self.sessions = parse_sessions(&output.stdout);
        }
        self.caption = Some(self.header_caption());
    }

    /// Run a change on the host.
    fn run(&mut self, access: &mut dyn CommandAccess, command: String, note: String) {
        access.exec(ACTION_KEY, &command);
        self.action_running = true;
        self.action_note = Some(note);
    }

    /// Draw the pane and return anything to type into the session's terminal.
    fn draw(
        &mut self,
        ui: &mut Ui,
        palette: &Palette,
        access: &mut dyn CommandAccess,
        connected: bool,
    ) -> Option<String> {
        if access.platform() == Platform::Windows {
            empty_state(
                ui,
                palette,
                "No Screen sessions here",
                "GNU Screen runs on Linux and macOS hosts; this session has no shell that \
                 knows it.",
            );
            return None;
        }
        if !connected {
            ui.label(muted(palette, "Waiting for the session to connect.", 12.0));
            return None;
        }
        self.poll(access);
        self.caption = Some(self.header_caption());
        let mut typed = None;
        self.header_row(ui, palette);
        if self.missing {
            let reason = self
                .error
                .clone()
                .unwrap_or_else(|| "screen is not installed on this host.".to_owned());
            empty_state(ui, palette, "screen is not available", &reason);
            return None;
        }
        self.new_screen_row(ui, palette, access, &mut typed);
        if let Some(error) = self.error.clone() {
            ui.label(
                egui::RichText::new(error)
                    .size(11.0)
                    .color(to_color32(palette.warn)),
            );
        }
        ui.separator();
        self.cards(ui, palette, access, &mut typed);
        self.rename_dialog(ui, palette, access);
        // Drawn last so the menu sits over everything the pane painted.
        if let Some(index) = self.menu.show(ui.ctx(), palette) {
            let pick = self.menu_picks.get(index).copied().flatten();
            if let Some(pick) = pick {
                self.apply(pick, ui, access, &mut typed);
            }
        }
        typed
    }

    /// The heading and the Refresh button.
    fn header_row(&mut self, ui: &mut Ui, palette: &Palette) {
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new("GNU Screen sessions")
                    .size(13.0)
                    .color(to_color32(palette.text)),
            );
            let attached = self
                .sessions
                .iter()
                .filter(|session| session.state.is_attached())
                .count();
            if attached > 0 {
                ui.label(muted(palette, &format!("{attached} attached"), 11.0));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if small_button(ui, palette, "Refresh") {
                    self.asked_at = None;
                    ui.ctx().request_repaint();
                }
            });
        });
    }

    /// The name field and the two ways to start a session.
    fn new_screen_row(
        &mut self,
        ui: &mut Ui,
        palette: &Palette,
        access: &mut dyn CommandAccess,
        typed: &mut Option<String>,
    ) {
        ui.horizontal(|ui| {
            ui.label(muted(palette, "New screen", 12.0));
            let field = ui.add(
                egui::TextEdit::singleline(&mut self.new_name)
                    .hint_text("name")
                    .desired_width(150.0),
            );
            let entered =
                field.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
            let name = usable_name(&self.new_name).map(str::to_owned);
            let ready = name.is_some();
            if ((entered && ready) || small_button_enabled(ui, palette, "Create", ready))
                && let Some(name) = name.clone()
            {
                *typed = Some(create_command(&name));
                self.new_name.clear();
            }
            if small_button_enabled(ui, palette, "Create in background", ready)
                && let Some(name) = name
            {
                let note = format!("Started {name} with nobody attached");
                self.run(access, create_detached_command(&name), note);
            }
        });
    }

    /// Every session as a card, in a wrapped row.
    fn cards(
        &mut self,
        ui: &mut Ui,
        palette: &Palette,
        access: &mut dyn CommandAccess,
        typed: &mut Option<String>,
    ) {
        if self.sessions.is_empty() {
            empty_state(
                ui,
                palette,
                "No Screen sessions",
                "Start one with New screen above; it opens in this terminal.",
            );
            return;
        }
        let sessions = self.sessions.clone();
        egui::ScrollArea::vertical()
            .id_salt("wassh-screen-list")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    for session in &sessions {
                        self.card(ui, palette, session, access, typed);
                    }
                });
            });
    }

    /// One session, with the actions it allows.
    fn card(
        &mut self,
        ui: &mut Ui,
        palette: &Palette,
        session: &ScreenSession,
        access: &mut dyn CommandAccess,
        typed: &mut Option<String>,
    ) {
        let (rect, response) =
            ui.allocate_exact_size(egui::Vec2::new(CARD_WIDTH, CARD_HEIGHT), Sense::click());
        let hovered = response.hovered();
        ui.painter()
            .rect_filled(rect, RADIUS, to_color32(palette.bg_input));
        let border = if hovered {
            palette.accent
        } else {
            palette.border
        };
        ui.painter().rect_stroke(
            rect,
            RADIUS,
            egui::Stroke::new(1.0, to_color32(border)),
            egui::StrokeKind::Inside,
        );
        if hovered {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        // A session screen named itself has no chosen name; the socket is where its tty name
        // still shows.
        let response = if session.is_named() {
            response
        } else {
            response.on_hover_text(format!("Socket {}", session.socket()))
        };
        let inner = rect.shrink(CARD_PADDING);
        // Everything but the buttons is painted, not laid out as widgets: a label on top of
        // the card would take the pointer, and then the card itself would never be clicked.
        let painter = ui.painter().with_clip_rect(inner.intersect(ui.clip_rect()));
        let mut y = inner.top();
        let title = truncating_galley(
            ui,
            session.title(),
            TITLE_SIZE,
            to_color32(palette.text),
            inner.width(),
        );
        let title_height = title.size().y;
        painter.galley(egui::pos2(inner.left(), y), title, to_color32(palette.text));
        y += title_height + 2.0;
        let facts = match &session.started {
            Some(started) => format!("PID {} · started {started}", session.pid),
            None => format!("PID {}", session.pid),
        };
        let facts = truncating_galley(
            ui,
            facts,
            FACT_SIZE,
            to_color32(palette.text_muted),
            inner.width(),
        );
        painter.galley(
            egui::pos2(inner.left(), y),
            facts,
            to_color32(palette.text_muted),
        );
        let buttons = egui::Rect::from_min_size(
            egui::pos2(inner.left(), inner.bottom() - BUTTON_ROW_HEIGHT),
            egui::Vec2::new(inner.width(), BUTTON_ROW_HEIGHT),
        );
        let mut buttons_ui = ui.new_child(
            UiBuilder::new()
                .id_salt(("wassh-screen-card-buttons", session.pid))
                .max_rect(buttons)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        // The single button tells the state: an attached session offers to detach it,
        // highlighted so the card says who is on it without a separate tag.
        let attached = session.state.is_attached();
        let action = if attached { "Detach" } else { "Attach" };
        if Button::new(action)
            .compact()
            .active(attached)
            .show(&mut buttons_ui, palette)
            .clicked()
        {
            if attached {
                let note = format!("Detached {}", session.title());
                self.run(access, detach_command(session), note);
            } else {
                *typed = Some(attach_command(session));
            }
        }
        if response.clicked() {
            *typed = Some(attach_command(session));
        } else if response.secondary_clicked() {
            let at = response
                .interact_pointer_pos()
                .unwrap_or_else(|| rect.center());
            let (items, picks) = session_menu(session);
            self.menu.open_at(at, items);
            self.menu_picks = picks;
            self.menu_target = Some(session.pid);
        }
    }

    /// Do what the menu row asked for.
    fn apply(
        &mut self,
        action: MenuAction,
        ui: &Ui,
        access: &mut dyn CommandAccess,
        typed: &mut Option<String>,
    ) {
        let Some(pid) = self.menu_target.take() else {
            return;
        };
        let Some(session) = self
            .sessions
            .iter()
            .find(|session| session.pid == pid)
            .cloned()
        else {
            return;
        };
        match action {
            MenuAction::Attach => *typed = Some(attach_command(&session)),
            MenuAction::AttachOnly => *typed = Some(attach_only_command(&session)),
            MenuAction::Copy => {
                ui.ctx().copy_text(copy_command(&session));
                self.toast(
                    ToastKind::Info,
                    format!("Copied the command to attach to {}", session.title()),
                );
            }
            MenuAction::Detach => {
                let note = format!("Detached {}", session.title());
                self.run(access, detach_command(&session), note);
            }
            MenuAction::Rename => {
                self.rename = Some(Rename {
                    pid: session.pid,
                    title: session.title(),
                    socket: session.socket(),
                    draft: session.title(),
                    focus: true,
                });
            }
            MenuAction::Quit => {
                let note = format!("Ended {}", session.title());
                self.run(access, quit_command(&session), note);
            }
            MenuAction::Wipe => {
                let note = "Removed dead sockets".to_owned();
                self.run(access, wipe_command().to_owned(), note);
            }
        }
    }

    /// The dialog that gives a session another name.
    fn rename_dialog(&mut self, ui: &mut Ui, palette: &Palette, access: &mut dyn CommandAccess) {
        let Some(mut rename) = self.rename.take() else {
            return;
        };
        let mut decision = None;
        let mut entered = false;
        let response = modal(
            ui.ctx(),
            ("wassh-screen-rename", rename.pid),
            palette,
            &format!("Rename {}", rename.title),
            dialog_width(ui.ctx(), RENAME_DIALOG_WIDTH),
            |ui| {
                ui.label(muted(
                    palette,
                    "Screen keeps the session running. The new name is what `screen -ls` and \
                     `screen -r` show.",
                    11.0,
                ));
                ui.add_space(6.0);
                let field = text_input(ui, palette, &mut rename.draft, "new name");
                if rename.focus {
                    field.request_focus();
                    rename.focus = false;
                }
                entered =
                    field.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
                footer(ui, |ui| {
                    if small_button(ui, palette, "Cancel") {
                        decision = Some(false);
                    }
                    let ready = usable_name(&rename.draft).is_some();
                    if small_button_enabled(ui, palette, "Rename", ready) || (entered && ready) {
                        decision = Some(true);
                    }
                });
            },
        );
        match decision {
            Some(true) => {
                if let Some(name) = usable_name(&rename.draft).map(str::to_owned) {
                    let command = rename_command(&rename.socket, &name);
                    self.run(access, command, format!("Renamed to {name}"));
                }
            }
            Some(false) => {}
            None if response.dismissed => {}
            None => self.rename = Some(rename),
        }
    }
}

/// The rows one session's menu offers, and what each does.
fn session_menu(session: &ScreenSession) -> (Vec<MenuItem>, Vec<Option<MenuAction>>) {
    let attach = if session.state.is_attached() {
        "Attach (take over)"
    } else {
        "Attach"
    };
    let mut items = vec![
        MenuItem::new(attach),
        MenuItem::new("Attach without detaching others"),
        MenuItem::new("Copy attach command"),
        MenuItem::Separator,
        MenuItem::new("Detach"),
        MenuItem::new("Rename…"),
        MenuItem::Separator,
    ];
    let mut picks = vec![
        Some(MenuAction::Attach),
        Some(MenuAction::AttachOnly),
        Some(MenuAction::Copy),
        None,
        Some(MenuAction::Detach),
        Some(MenuAction::Rename),
        None,
    ];
    if session.state == ScreenState::Dead {
        items.push(MenuItem::danger("Remove dead socket"));
        picks.push(Some(MenuAction::Wipe));
    } else {
        items.push(MenuItem::danger("Terminate"));
        picks.push(Some(MenuAction::Quit));
    }
    (items, picks)
}

/// Why the host said the list could not be made, when `screen` is what it is missing.
fn missing_screen(output: &CommandOutput) -> Option<String> {
    if !parse_sessions(&output.stdout).is_empty() {
        return None;
    }
    let stderr = output.stderr.to_ascii_lowercase();
    let missing = stderr.contains("not found")
        || stderr.contains("no such file or directory")
        || output.code == Some(127);
    if !missing {
        return None;
    }
    Some(
        output
            .error_line()
            .map(str::to_owned)
            .unwrap_or_else(|| "screen is not installed on this host.".to_owned()),
    )
}

/// Why a change failed, when it did.
fn action_failure(access: &dyn CommandAccess) -> Option<String> {
    if let Some(failure) = access.failure(ACTION_KEY) {
        return Some(failure.to_owned());
    }
    let output = access.output(ACTION_KEY)?;
    if output.succeeded() {
        return None;
    }
    Some(
        output
            .error_line()
            .map(str::to_owned)
            .or_else(|| output.code.map(|code| format!("screen exited with {code}")))
            .unwrap_or_else(|| "screen did not say why".to_owned()),
    )
}

/// A muted line of `size` points.
fn muted(palette: &Palette, text: &str, size: f32) -> egui::RichText {
    egui::RichText::new(text)
        .size(size)
        .color(to_color32(palette.text_muted))
}

impl Plugin for ScreenHelper {
    fn manifest(&self) -> PluginManifest {
        PluginId::ScreenHelper.manifest()
    }

    fn header_status(&self) -> Option<(&str, HeaderHealth)> {
        self.caption
            .as_ref()
            .map(|(text, health)| (text.as_str(), *health))
    }

    fn show(&mut self, ui: &mut Ui, context: &mut PluginContext<'_>) {
        let palette = context.palette;
        let connected = context.is_connected();
        let Some(access) = context.session.as_deref_mut() else {
            empty_state(
                ui,
                &palette,
                "No session",
                "Screens belong to the host a tab is connected to.",
            );
            return;
        };
        let platform = access.platform();
        let typed = self.draw(ui, &palette, access, connected);
        if let Some(text) = typed {
            context.send_text(&text);
        }
        if platform != Platform::Windows && connected {
            context.request_repaint_after(if self.busy() { BUSY_POLL } else { REFRESH });
        }
    }

    fn take_toasts(&mut self) -> Vec<(ToastKind, String)> {
        std::mem::take(&mut self.toasts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Stub {
        commands: Vec<(String, String)>,
        outputs: BTreeMap<String, CommandOutput>,
        running: Vec<String>,
    }

    impl CommandAccess for Stub {
        fn exec(&mut self, key: &str, command: &str) {
            self.commands.push((key.to_owned(), command.to_owned()));
            self.running.push(key.to_owned());
        }

        fn output(&self, key: &str) -> Option<&CommandOutput> {
            self.outputs.get(key)
        }

        fn failure(&self, key: &str) -> Option<&str> {
            self.outputs
                .get(key)
                .filter(|output| !output.succeeded())
                .and_then(CommandOutput::error_line)
        }

        fn is_running(&self, key: &str) -> bool {
            self.running.iter().any(|running| running == key)
        }

        fn cancel(&mut self, _key: &str) {}
    }

    impl Stub {
        fn finish(&mut self, key: &str, answer: CommandOutput) {
            self.running.retain(|running| running != key);
            self.outputs.insert(key.to_owned(), answer);
        }

        fn command_for(&self, key: &str) -> Option<&str> {
            self.commands
                .iter()
                .rev()
                .find(|(asked, _)| asked == key)
                .map(|(_, command)| command.as_str())
        }
    }

    fn output(stdout: &str, code: Option<u32>) -> CommandOutput {
        CommandOutput {
            stdout: stdout.to_owned(),
            stderr: String::new(),
            code,
        }
    }

    const LISTED: &str = "There are screens on:\n\
        \t4242.main\t(11/30/2026 09:14:52)\t(Detached)\n\
        \t4343.pts-0.host\t(Attached)\n\
        \t4444.gone\t(Dead ???)\n\
        3 Sockets in /run/screen/S-alice.\n\
        __WASSH_PS__\n\
        \x204242 Mon Dec  1 09:14:52 2026\n\
        \x204343 Mon Dec  1 10:01:00 2026\n\
        \x204444 Mon Dec  1 10:02:00 2026\n";

    fn sessions() -> Vec<ScreenSession> {
        parse_sessions(LISTED)
    }

    fn pane() -> ScreenHelper {
        ScreenHelper {
            sessions: sessions(),
            asked_at: Some(Instant::now()),
            ..ScreenHelper::default()
        }
    }

    #[test]
    fn the_list_is_read_into_named_and_unnamed_sessions() {
        let sessions = sessions();
        assert_eq!(sessions.len(), 3);
        assert_eq!(sessions[0].pid, 4242);
        assert_eq!(sessions[0].title(), "main");
        assert_eq!(sessions[0].state, ScreenState::Detached);
        assert_eq!(
            sessions[0].started.as_deref(),
            Some("2026-11-30 09:14:52"),
            "the time screen printed is shown year-first"
        );
        // screen's own tty name is not a chosen name, so the card names the pid.
        assert_eq!(sessions[1].name, "pts-0.host");
        assert_eq!(sessions[1].title(), "Screen 4343");
        assert_eq!(sessions[1].state, ScreenState::Attached);
        assert_eq!(
            sessions[1].started.as_deref(),
            Some("2026-12-01 10:01:00"),
            "a build that prints no time gets the process start time, year-first"
        );
        assert_eq!(sessions[2].state, ScreenState::Dead);
        assert_eq!(sessions[2].title(), "gone");
    }

    #[test]
    fn states_screen_reports_are_all_understood() {
        let listed = "\t1.a\t(Multi, attached)\n\
            \t2.b\t(Multi, detached)\n\
            \t3.c\t(Dead ?)\n\
            \t4.d\t(Remote or dead)\n\
            \t5.e\t(Unreachable)\n\
            \t6.f\t(Something else)";
        let states: Vec<_> = parse_sessions(listed)
            .into_iter()
            .map(|session| session.state)
            .collect();
        assert_eq!(
            states,
            [
                ScreenState::Attached,
                ScreenState::Detached,
                ScreenState::Dead,
                ScreenState::Dead,
                ScreenState::Unreachable,
                ScreenState::Unknown,
            ]
        );
    }

    #[test]
    fn the_summary_lines_and_a_host_without_sockets_are_not_sessions() {
        assert!(parse_sessions("No Sockets found in /run/screen/S-alice.\n").is_empty());
        assert!(parse_sessions("").is_empty());
        assert!(
            parse_sessions("There are screens on:\n\n2 Sockets in /run/screen/S-alice.\n")
                .is_empty()
        );
        // A name without a pid, and a pid without a name, are skipped.
        assert!(parse_sessions("\tmain\t(Detached)\n\t1234.\t(Detached)\n").is_empty());
    }

    #[test]
    fn a_session_name_with_a_dot_keeps_everything_after_it() {
        let sessions = parse_sessions("\t77.work.2\t(Detached)");
        assert_eq!(sessions[0].name, "work.2");
        assert_eq!(sessions[0].socket(), "77.work.2");
    }

    #[test]
    fn the_cards_keep_their_places_between_refreshes() {
        let sessions = parse_sessions("\t9.late\t(Detached)\n\t2.early\t(Detached)");
        let pids: Vec<_> = sessions.iter().map(|session| session.pid).collect();
        assert_eq!(pids, [2, 9]);
    }

    #[test]
    fn the_start_times_are_read_from_the_ps_half_only() {
        let times = parse_start_times(LISTED);
        assert_eq!(
            times.get(&4242).map(String::as_str),
            Some("Mon Dec 1 09:14:52 2026")
        );
        assert_eq!(times.len(), 3);
        // Without the marker there are no times to read.
        assert!(parse_start_times("  4242 Mon Dec 1 09:14:52 2026").is_empty());
    }

    #[test]
    fn host_times_are_shown_year_first() {
        // `screen` under LC_ALL=C prints MM/DD/YYYY HH:MM:SS.
        assert_eq!(local_start("11/30/2026 09:14:52"), "2026-11-30 09:14:52");
        // `ps` prints Www Mmm D HH:MM:SS YYYY.
        assert_eq!(local_start("Mon Dec 1 10:01:00 2026"), "2026-12-01 10:01:00");
        // Anything this pane cannot read is shown as it came.
        assert_eq!(local_start("yesterday"), "yesterday");
    }

    #[test]
    fn every_action_sends_the_command_a_user_would_type() {
        let session = &sessions()[0];
        assert_eq!(attach_command(session), "screen -d -r 4242\n");
        assert_eq!(attach_only_command(session), "screen -r 4242\n");
        assert_eq!(copy_command(session), "screen -r 4242");
        assert_eq!(detach_command(session), "screen -d '4242.main'");
        assert_eq!(quit_command(session), "screen -S '4242.main' -X quit");
        assert_eq!(
            rename_command("4242.main", "build"),
            "screen -S '4242.main' -X sessionname 'build'"
        );
        assert_eq!(wipe_command(), "screen -wipe");
        assert_eq!(create_command("build"), "screen -S 'build'\n");
        assert_eq!(create_detached_command("build"), "screen -dmS 'build'");
    }

    #[test]
    fn a_name_is_quoted_for_the_shell() {
        assert_eq!(quote("it's"), r"'it'\''s'");
        assert_eq!(create_command("it's"), "screen -S 'it'\\''s'\n");
    }

    #[test]
    fn a_name_with_whitespace_or_no_text_cannot_be_used() {
        assert_eq!(usable_name("build"), Some("build"));
        assert_eq!(usable_name("  build  "), Some("build"));
        assert_eq!(usable_name(""), None);
        assert_eq!(usable_name("   "), None);
        assert_eq!(usable_name("two words"), None);
    }

    #[test]
    fn the_list_is_asked_for_once_and_read_once() {
        let mut pane = ScreenHelper::default();
        let mut access = Stub::default();
        pane.poll(&mut access);
        assert_eq!(pane.sessions.len(), 0);
        assert_eq!(access.commands.len(), 1);
        assert_eq!(access.commands[0].0, LIST_KEY);
        assert_eq!(access.commands[0].1, LIST_COMMAND);

        // In flight: no second ask.
        pane.poll(&mut access);
        assert_eq!(access.commands.len(), 1);

        access.finish(LIST_KEY, output(LISTED, Some(0)));
        pane.poll(&mut access);
        assert_eq!(pane.sessions.len(), 3);
        assert_eq!(
            pane.header_status(),
            Some(("3 sessions · 1 attached", HeaderHealth::Ok))
        );
        let asked = access.commands.len();
        pane.poll(&mut access);
        assert_eq!(
            access.commands.len(),
            asked,
            "a fresh answer is not asked for again"
        );

        // Once the interval has passed the list is asked for again.
        pane.asked_at = Instant::now().checked_sub(REFRESH);
        pane.poll(&mut access);
        assert_eq!(access.commands.len(), asked + 1);
    }

    #[test]
    fn a_host_without_screen_says_so_instead_of_listing_nothing() {
        let mut pane = ScreenHelper::default();
        let mut access = Stub::default();
        pane.poll(&mut access);
        access.finish(
            LIST_KEY,
            CommandOutput {
                stdout: String::new(),
                stderr: "sh: 1: screen: not found".to_owned(),
                code: Some(127),
            },
        );
        pane.poll(&mut access);
        assert!(pane.missing);
        assert_eq!(pane.header_status(), Some(("no screen", HeaderHealth::Bad)));
        assert_eq!(pane.error.as_deref(), Some("sh: 1: screen: not found"));
    }

    #[test]
    fn a_failed_change_keeps_the_session_and_explains_itself() {
        let mut pane = pane();
        let mut access = Stub::default();
        let session = pane.sessions[0].clone();
        pane.run(&mut access, quit_command(&session), "Ended main".to_owned());
        assert_eq!(
            access.command_for(ACTION_KEY),
            Some("screen -S '4242.main' -X quit")
        );
        access.finish(
            ACTION_KEY,
            CommandOutput {
                stdout: String::new(),
                stderr: "No screen session found.".to_owned(),
                code: Some(1),
            },
        );
        pane.poll(&mut access);
        assert_eq!(
            pane.toasts
                .last()
                .map(|(kind, text)| (*kind, text.as_str())),
            Some((
                ToastKind::Error,
                "Ended main failed: No screen session found."
            ))
        );
        assert_eq!(
            access.commands.last().map(|(key, _)| key.as_str()),
            Some(LIST_KEY),
            "the list is asked for again"
        );
    }

    #[test]
    fn a_change_that_worked_is_not_a_toast() {
        let mut pane = pane();
        let mut access = Stub::default();
        let session = pane.sessions[0].clone();
        pane.run(
            &mut access,
            detach_command(&session),
            "Detached main".to_owned(),
        );
        access.finish(ACTION_KEY, output("", Some(0)));
        pane.poll(&mut access);
        assert!(pane.toasts.is_empty());
        assert_eq!(
            access.commands.last().map(|(key, _)| key.as_str()),
            Some(LIST_KEY),
            "a change refreshes the list"
        );
    }

    /// The texts a frame painted, with where each sits.
    fn painted(
        pane: &mut ScreenHelper,
        access: &mut Stub,
        events: Vec<egui::Event>,
    ) -> (Option<String>, Vec<(egui::Rect, String)>) {
        painted_frames(pane, access, 900.0, vec![events])
    }

    /// [`painted`] with one event list per frame, the last frame's paint reported.
    fn painted_frames(
        pane: &mut ScreenHelper,
        access: &mut Stub,
        width: f32,
        frames: Vec<Vec<egui::Event>>,
    ) -> (Option<String>, Vec<(egui::Rect, String)>) {
        let ctx = egui::Context::default();
        let palette = Palette::dark();
        let frame = |events: Vec<egui::Event>| egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(width, 700.0),
            )),
            events,
            ..Default::default()
        };
        // Two frames to settle the layout, then one per event list.
        for _ in 0..2 {
            let output = ctx.run_ui(frame(Vec::new()), |ui| {
                pane.draw(ui, &palette, access, true);
            });
            output.drop_without_applying_deltas();
        }
        let mut typed = None;
        let mut shapes = Vec::new();
        for events in frames {
            let mut output = ctx.run_ui(frame(events), |ui| {
                typed = pane.draw(ui, &palette, access, true);
            });
            shapes = std::mem::take(&mut output.shapes);
            output.drop_without_applying_deltas();
        }
        let texts = shapes
            .into_iter()
            .filter_map(|clipped| match clipped.shape {
                egui::Shape::Text(text) => {
                    Some((text.visual_bounding_rect(), text.galley.text().to_owned()))
                }
                _ => None,
            })
            .collect();
        (typed, texts)
    }

    fn click_at(pos: egui::Pos2, button: egui::PointerButton) -> Vec<egui::Event> {
        vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button,
                pressed: true,
                modifiers: Default::default(),
            },
            egui::Event::PointerButton {
                pos,
                button,
                pressed: false,
                modifiers: Default::default(),
            },
        ]
    }

    /// The texts a right-click opened a menu over, the press and the release arriving in
    /// separate frames as they do from a real mouse.
    fn right_click(
        pane: &mut ScreenHelper,
        access: &mut Stub,
        pos: egui::Pos2,
    ) -> Vec<(egui::Rect, String)> {
        let press = egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Secondary,
            pressed: true,
            modifiers: Default::default(),
        };
        let release = egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Secondary,
            pressed: false,
            modifiers: Default::default(),
        };
        painted_frames(
            pane,
            access,
            900.0,
            vec![vec![egui::Event::PointerMoved(pos), press], vec![release]],
        )
        .1
    }

    fn centre_of(texts: &[(egui::Rect, String)], label: &str) -> Option<egui::Pos2> {
        texts
            .iter()
            .find(|(_, text)| text == label)
            .map(|(rect, _)| rect.center())
    }

    #[test]
    fn the_cards_show_each_session_with_its_pid_and_time() {
        let mut pane = pane();
        let mut access = Stub::default();
        let (typed, texts) = painted(&mut pane, &mut access, Vec::new());
        assert!(typed.is_none());
        assert!(
            !texts.iter().any(|(_, text)| text.contains('\u{1F525}')),
            "egui complained: {texts:?}"
        );
        assert!(texts.iter().any(|(_, text)| text == "main"));
        assert!(texts.iter().any(|(_, text)| text == "Screen 4343"));
        assert!(
            texts
                .iter()
                .any(|(_, text)| text.contains("PID 4242") && text.contains("2026-11-30")),
            "the pid and start time are on the card: {texts:?}"
        );
        // The button carries the state: only the attached session offers to detach.
        assert_eq!(texts.iter().filter(|(_, text)| text == "Detach").count(), 1);
        assert_eq!(texts.iter().filter(|(_, text)| text == "Attach").count(), 2);
    }

    #[test]
    fn clicking_a_card_asks_the_terminal_to_attach() {
        let mut pane = pane();
        let mut access = Stub::default();
        let (_, texts) = painted(&mut pane, &mut access, Vec::new());
        let at = centre_of(&texts, "main").expect("the card drew its name");
        let (typed, _) = painted(
            &mut pane,
            &mut access,
            click_at(at, egui::PointerButton::Primary),
        );
        assert_eq!(typed.as_deref(), Some("screen -d -r 4242\n"));
    }

    #[test]
    fn the_detach_button_detaches_that_session_only() {
        let mut pane = pane();
        pane.sessions[0].state = ScreenState::Attached;
        pane.sessions[1].state = ScreenState::Detached;
        let mut access = Stub::default();
        let (_, texts) = painted(&mut pane, &mut access, Vec::new());
        let at = centre_of(&texts, "Detach").expect("an attached session offers Detach");
        painted(
            &mut pane,
            &mut access,
            click_at(at, egui::PointerButton::Primary),
        );
        assert_eq!(
            access.command_for(ACTION_KEY),
            Some("screen -d '4242.main'"),
            "the button runs on the host, not in the terminal"
        );
    }

    #[test]
    fn a_right_click_opens_the_session_menu() {
        let mut pane = pane();
        let mut access = Stub::default();
        let (_, texts) = painted(&mut pane, &mut access, Vec::new());
        let at = centre_of(&texts, "main").expect("the card drew its name");
        right_click(&mut pane, &mut access, at);
        assert!(pane.menu.is_open(), "the card's menu opened");
        assert_eq!(pane.menu_target, Some(4242));
    }
}
