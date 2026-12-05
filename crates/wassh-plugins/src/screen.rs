//! Terminal multiplexer sessions: the Screens pane.
//!
//! The pane lists the GNU Screen and tmux sessions running on the session's host as cards,
//! asks the host to detach, rename, end or wipe one, and types an attach command into the
//! tab's terminal so the terminal ends up inside the session. A dead socket has no session
//! behind it, so it offers only to be wiped. Every question and every change goes through
//! [`CommandAccess`], so nothing here touches the connection directly.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use egui::{Sense, Ui, UiBuilder};
use wassh_core::{HeaderHealth, Multiplexer, Palette, Platform, RADIUS};
use wassh_ui::to_color32;
use wassh_ui::widgets::{
    Button, MenuItem, MenuState, ToastKind, dialog_width, empty_state, footer, modal, small_button,
    small_button_enabled, text_input, truncating_galley,
};

use crate::command::CommandAccess;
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
/// Marker after which the tools the host has are named.
const TOOLS_MARKER: &str = "__WASSH_TOOLS__";
/// Marker after which `screen -ls` prints its sockets.
const SCREEN_MARKER: &str = "__WASSH_SCREEN__";
/// Marker after which `ps` prints when each process started.
const PS_MARKER: &str = "__WASSH_PS__";
/// Marker after which `tmux list-sessions` prints its sessions.
const TMUX_MARKER: &str = "__WASSH_TMUX__";
/// Marker after which the host prints its UTC offset.
const ZONE_MARKER: &str = "__WASSH_ZONE__";
/// Said when the host has neither tool.
const NO_MULTIPLEXER: &str =
    "Neither screen nor tmux is installed on this host; install one to see its sessions here.";
/// What the toast for a wipe says it did, before any failure is appended.
const WIPE_NOTE: &str = "Removed dead sockets";
/// Separator tmux puts between the fields it prints for a session.
///
/// A tab cannot appear in a session name, and the format string is built here rather than
/// by the host, so no locale can change it.
const TMUX_FIELD: char = '\t';
/// What is asked of the host: which tools it has, the screen sockets, when each process
/// started, the tmux sessions, and the host's UTC offset for tmux's creation stamps.
///
/// The C locale keeps the dates in a form this pane can parse; it then shows them in the
/// local, year-first order. A missing tool prints nothing, and its errors are dropped.
const LIST_COMMAND: &str = "echo __WASSH_TOOLS__; \
    command -v screen >/dev/null 2>&1 && echo screen; \
    command -v tmux >/dev/null 2>&1 && echo tmux; \
    echo __WASSH_SCREEN__; LC_ALL=C screen -ls 2>/dev/null; \
    echo __WASSH_PS__; LC_ALL=C ps -eo pid=,lstart= 2>/dev/null; \
    echo __WASSH_TMUX__; LC_ALL=C tmux list-sessions 2>/dev/null \
        -F '#{session_name}\t#{session_attached}\t#{session_created}\t#{session_windows}'; \
    echo __WASSH_ZONE__; date +%z";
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
/// Gap kept between a card's title and the tool's name in its corner.
const TAG_GAP: f32 = 6.0;
/// How much of the accent an attached card's background carries.
const ATTACHED_TINT: f32 = 0.16;
/// How much more of it a hovered attached card carries.
const ATTACHED_HOVER_TINT: f32 = 0.26;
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

/// What a multiplexer says about a session.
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

    /// Whether the session is gone and only its socket is left to remove.
    pub fn is_dead(self) -> bool {
        matches!(self, Self::Dead)
    }
}

/// One session a multiplexer listed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScreenSession {
    /// The tool that runs it.
    pub multiplexer: Multiplexer,
    /// What that tool's commands address it by: screen's `pid.name` socket, or tmux's
    /// session name.
    pub target: String,
    /// The name a card shows.
    pub name: String,
    /// Screen's server pid, which its card shows; a tmux session has none.
    pub pid: Option<u32>,
    /// What is on the session.
    pub state: ScreenState,
    /// When it started, in the year-first order the app shows dates in.
    pub started: Option<String>,
    /// Windows tmux reports; `None` for screen.
    pub windows: Option<u32>,
}

impl ScreenSession {
    /// The name a card shows: the chosen name, or the pid when screen named the session.
    pub fn title(&self) -> String {
        match (self.multiplexer, self.pid) {
            (Multiplexer::Screen, Some(pid)) if !self.is_named() => format!("Screen {pid}"),
            _ => self.name.clone(),
        }
    }

    /// Whether the name was chosen rather than derived from the tty.
    fn is_named(&self) -> bool {
        !(self.name.starts_with("pts-") || self.name.starts_with("tty"))
    }
}

/// The parts of the answer to [`LIST_COMMAND`], in the order it prints them.
struct Listing<'a> {
    /// The tools the host has, one name per line.
    tools: &'a str,
    /// `screen -ls`.
    screen: &'a str,
    /// `ps -eo pid=,lstart=`.
    start_times: &'a str,
    /// `tmux list-sessions`, one session per line.
    tmux: &'a str,
    /// `date +%z`.
    zone: &'a str,
}

impl Listing<'_> {
    /// The tools the host has, in the order this pane offers them.
    fn multiplexers(&self) -> Vec<Multiplexer> {
        let has = |name: &str| self.tools.lines().any(|line| line.trim() == name);
        [Multiplexer::Screen, Multiplexer::Tmux]
            .into_iter()
            .filter(|kind| has(kind.command_name()))
            .collect()
    }
}

/// Sessions in the output of [`LIST_COMMAND`], with the start times folded in.
///
/// Screen sessions come first, then tmux; each group is ordered so the cards keep their
/// places between refreshes.
pub fn parse_sessions(output: &str) -> Vec<ScreenSession> {
    let listing = listing(output);
    let times = start_times(listing.start_times);
    let mut sessions: Vec<ScreenSession> = listing
        .screen
        .lines()
        .filter_map(|line| {
            let mut session = parse_line(line)?;
            if session.started.is_none() {
                session.started = session.pid.and_then(|pid| times.get(&pid)).cloned();
            }
            session.started = session.started.map(|text| local_start(&text));
            Some(session)
        })
        .collect();
    sessions.sort_by_key(|session| session.pid);
    let mut tmux = parse_tmux(listing.tmux, zone_offset_seconds(listing.zone));
    tmux.sort_by(|a, b| a.name.cmp(&b.name));
    sessions.extend(tmux);
    sessions
}

/// When each pid started, from the `ps` half of the output.
pub fn parse_start_times(output: &str) -> BTreeMap<u32, String> {
    start_times(listing(output).start_times)
}

fn start_times(ps: &str) -> BTreeMap<u32, String> {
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

/// Cut the answer after `marker`, keeping the text up to `next`.
fn cut<'a>(rest: &mut &'a str, marker: &str, next: &str) -> &'a str {
    let Some((_, after)) = rest.split_once(marker) else {
        return "";
    };
    let end = if next.is_empty() {
        after.len()
    } else {
        after.find(next).unwrap_or(after.len())
    };
    *rest = &after[end..];
    &after[..end]
}

/// The parts of the answer to [`LIST_COMMAND`].
fn listing(output: &str) -> Listing<'_> {
    let mut rest = output;
    let tools = cut(&mut rest, TOOLS_MARKER, SCREEN_MARKER);
    let screen = cut(&mut rest, SCREEN_MARKER, PS_MARKER);
    let start_times = cut(&mut rest, PS_MARKER, TMUX_MARKER);
    let tmux = cut(&mut rest, TMUX_MARKER, ZONE_MARKER);
    let zone = cut(&mut rest, ZONE_MARKER, "");
    Listing {
        tools,
        screen,
        start_times,
        tmux,
        zone,
    }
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
    let name = rest[..end].to_owned();
    Some(ScreenSession {
        multiplexer: Multiplexer::Screen,
        target: format!("{pid}.{name}"),
        name,
        pid: Some(pid),
        state: parse_state(fields),
        started: parse_time(fields),
        windows: None,
    })
}

/// The sessions `tmux list-sessions` printed, started times in the host's zone.
fn parse_tmux(list: &str, offset: i64) -> Vec<ScreenSession> {
    list.lines()
        .filter_map(|line| {
            let mut fields = line.split(TMUX_FIELD);
            let name = fields.next()?.trim();
            if name.is_empty() {
                return None;
            }
            let attached: u32 = fields.next()?.trim().parse().ok()?;
            let created: i64 = fields.next()?.trim().parse().ok()?;
            let windows: Option<u32> = fields.next().and_then(|text| text.trim().parse().ok());
            Some(ScreenSession {
                multiplexer: Multiplexer::Tmux,
                target: name.to_owned(),
                name: name.to_owned(),
                pid: None,
                state: if attached > 0 {
                    ScreenState::Attached
                } else {
                    ScreenState::Detached
                },
                started: Some(epoch_stamp(created + offset)),
                windows,
            })
        })
        .collect()
}

/// Seconds the host's zone is ahead of UTC, from `date +%z`.
fn zone_offset_seconds(zone: &str) -> i64 {
    let zone = zone.trim();
    let (sign, digits) = match zone.as_bytes().first() {
        Some(b'-') => (-1, &zone[1..]),
        Some(b'+') => (1, &zone[1..]),
        _ => return 0,
    };
    let digits = digits.replace(':', "");
    let (hours, minutes) = digits.split_at(digits.len().min(2));
    let Ok(hours) = hours.parse::<i64>() else {
        return 0;
    };
    let minutes = minutes.parse::<i64>().unwrap_or(0);
    sign * (hours * 3600 + minutes * 60)
}

/// A Unix time as `YYYY-MM-DD HH:MM:SS`, already shifted into the zone it is read in.
fn epoch_stamp(seconds: i64) -> String {
    let days = seconds.div_euclid(86_400);
    let time = seconds.rem_euclid(86_400);
    let (year, month, day) = wassh_core::time::civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02}",
        time / 3600,
        (time % 3600) / 60,
        time % 60
    )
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

/// Quote a value for the POSIX shell the host runs commands under.
pub fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// A name this pane can pass to `screen -S` or `tmux -s`: filled in and free of
/// whitespace.
pub fn usable_name(name: &str) -> Option<&str> {
    let name = name.trim();
    (!name.is_empty() && !name.chars().any(char::is_whitespace)).then_some(name)
}

/// Attach to `session` in this terminal, taking it over from other clients.
pub fn attach_command(session: &ScreenSession) -> String {
    match session.multiplexer {
        Multiplexer::Screen => format!("screen -d -r {}\n", quote(&session.target)),
        Multiplexer::Tmux => format!("tmux attach -d -t {}\n", quote(&session.target)),
    }
}

/// Attach to `session` in this terminal, leaving other clients on it.
pub fn attach_only_command(session: &ScreenSession) -> String {
    match session.multiplexer {
        Multiplexer::Screen => format!("screen -r {}\n", quote(&session.target)),
        Multiplexer::Tmux => format!("tmux attach -t {}\n", quote(&session.target)),
    }
}

/// What to paste to attach to `session` from another terminal.
pub fn copy_command(session: &ScreenSession) -> String {
    attach_only_command(session).trim_end().to_owned()
}

/// Detach every client from `session`.
pub fn detach_command(session: &ScreenSession) -> String {
    match session.multiplexer {
        Multiplexer::Screen => format!("screen -d {}", quote(&session.target)),
        Multiplexer::Tmux => format!("tmux detach-client -s {}", quote(&session.target)),
    }
}

/// End `session` and everything running in it.
pub fn quit_command(session: &ScreenSession) -> String {
    match session.multiplexer {
        Multiplexer::Screen => format!("screen -S {} -X quit", quote(&session.target)),
        Multiplexer::Tmux => format!("tmux kill-session -t {}", quote(&session.target)),
    }
}

/// Give the session `kind` addresses as `target` another name.
pub fn rename_command(kind: Multiplexer, target: &str, to: &str) -> String {
    match kind {
        Multiplexer::Screen => format!(
            "screen -S {} -X sessionname {}",
            quote(target),
            quote(to)
        ),
        Multiplexer::Tmux => format!(
            "tmux rename-session -t {} {}",
            quote(target),
            quote(to)
        ),
    }
}

/// Remove the sockets left behind by screen sessions that are gone.
pub fn wipe_command() -> &'static str {
    "screen -wipe"
}

/// Start a named session in this terminal.
pub fn create_command(kind: Multiplexer, name: &str) -> String {
    let quoted = quote(name);
    match kind {
        Multiplexer::Screen => format!("screen -S {quoted}\n"),
        Multiplexer::Tmux => format!("tmux new-session -s {quoted}\n"),
    }
}

/// Start a named session with nobody attached to it.
pub fn create_detached_command(kind: Multiplexer, name: &str) -> String {
    let quoted = quote(name);
    match kind {
        Multiplexer::Screen => format!("screen -dmS {quoted}"),
        Multiplexer::Tmux => format!("tmux new-session -d -s {quoted}"),
    }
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
    target: String,
    multiplexer: Multiplexer,
    title: String,
    draft: String,
    /// The field takes the keyboard on the next frame.
    focus: bool,
}

/// The Screens pane: the GNU Screen and tmux sessions of the session's host.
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
    /// The tools the host has, as its last answer named them.
    multiplexers: Vec<Multiplexer>,
    /// The host answered before, so an empty `multiplexers` means it has neither tool.
    listed: bool,
    /// Why the last list failed, when it did.
    error: Option<String>,
    new_name: String,
    /// The tool a new session is started with.
    new_kind: Multiplexer,
    menu: MenuState,
    menu_picks: Vec<Option<MenuAction>>,
    /// The session the open menu belongs to, by screen pid or tmux name.
    menu_target: Option<String>,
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
        if self.listed && self.multiplexers.is_empty() {
            return ("no multiplexer".to_owned(), HeaderHealth::Bad);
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
        self.multiplexers = listing(&output.stdout).multiplexers();
        self.listed = true;
        // A tool that went away must not stay the one a new session is started with.
        if !self.multiplexers.contains(&self.new_kind)
            && let Some(available) = self.multiplexers.first().copied()
        {
            self.new_kind = available;
        }
        self.error = if self.multiplexers.is_empty() {
            Some(
                failure
                    .filter(|text| !text.trim().is_empty())
                    .unwrap_or_else(|| NO_MULTIPLEXER.to_owned()),
            )
        } else {
            failure.filter(|text| !text.trim().is_empty())
        };
        self.sessions = parse_sessions(&output.stdout);
        self.caption = Some(self.header_caption());
    }

    /// Whether the host has `kind` installed, as the last answer said.
    fn has(&self, kind: Multiplexer) -> bool {
        self.multiplexers.contains(&kind)
    }

    /// Whether the host has no multiplexer at all, as the last answer said.
    fn missing(&self) -> bool {
        self.listed && self.multiplexers.is_empty()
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
                "No multiplexer here",
                "GNU Screen and tmux run on Linux and macOS hosts; this session has no shell \
                 that knows them.",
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
        if self.missing() {
            let reason = self
                .error
                .clone()
                .unwrap_or_else(|| NO_MULTIPLEXER.to_owned());
            empty_state(ui, palette, "No multiplexer available", &reason);
            return None;
        }
        self.new_session_row(ui, palette, access, &mut typed);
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
                egui::RichText::new("Sessions")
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

    /// The name field, the tool to run it in, and the two ways to start a session.
    fn new_session_row(
        &mut self,
        ui: &mut Ui,
        palette: &Palette,
        access: &mut dyn CommandAccess,
        typed: &mut Option<String>,
    ) {
        ui.horizontal_wrapped(|ui| {
            ui.label(muted(palette, "New session", 12.0));
            for kind in [Multiplexer::Screen, Multiplexer::Tmux] {
                if !self.has(kind) {
                    continue;
                }
                let chosen = self.new_kind == kind;
                if Button::new(kind.command_name())
                    .compact()
                    .active(chosen)
                    .show(ui, palette)
                    .clicked()
                {
                    self.new_kind = kind;
                }
            }
            let field = ui.add(
                egui::TextEdit::singleline(&mut self.new_name)
                    .hint_text("name")
                    .desired_width(150.0),
            );
            let entered =
                field.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
            let kind = self.new_kind;
            let name = usable_name(&self.new_name).map(str::to_owned);
            let ready = name.is_some();
            if ((entered && ready) || small_button_enabled(ui, palette, "Create", ready))
                && let Some(name) = name.clone()
            {
                *typed = Some(create_command(kind, &name));
                self.new_name.clear();
            }
            if small_button_enabled(ui, palette, "Create in background", ready)
                && let Some(name) = name
            {
                let note = format!("Started {name} with nobody attached");
                self.run(access, create_detached_command(kind, &name), note);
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
                "No sessions",
                "Start one with New session above; it opens in this terminal.",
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
        let attached = session.state.is_attached();
        let dead = session.state.is_dead();
        // An attached session's card is washed with the accent, so the one this terminal is
        // on stands out before the button is read.
        let fill = if attached {
            let ratio = if hovered {
                ATTACHED_HOVER_TINT
            } else {
                ATTACHED_TINT
            };
            to_color32(wassh_core::colors::tint(palette.accent, palette.bg_input, ratio))
        } else {
            to_color32(palette.bg_input)
        };
        ui.painter().rect_filled(rect, RADIUS, fill);
        let border = if hovered || attached {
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
        // A dead card's click does nothing, so it must not look clickable; its menu still
        // opens a wipe from a right click.
        if hovered && !dead {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        // A session screen named itself has no chosen name; the socket is where its tty name
        // still shows.
        let response = match (session.multiplexer, session.is_named()) {
            (Multiplexer::Screen, false) => {
                response.on_hover_text(format!("Socket {}", session.target))
            }
            _ => response,
        };
        let inner = rect.shrink(CARD_PADDING);
        // Everything but the buttons is painted, not laid out as widgets: a label on top of
        // the card would take the pointer, and then the card itself would never be clicked.
        let painter = ui.painter().with_clip_rect(inner.intersect(ui.clip_rect()));
        // The tool's name sits in the corner, so a tmux session reads differently from a
        // screen one at a glance.
        let tag = painter.layout_no_wrap(
            session.multiplexer.command_name().to_owned(),
            egui::FontId::proportional(FACT_SIZE),
            to_color32(palette.text_muted),
        );
        painter.galley(
            egui::pos2(inner.right() - tag.size().x, inner.top()),
            tag.clone(),
            to_color32(palette.text_muted),
        );
        let mut y = inner.top();
        let title = truncating_galley(
            ui,
            session.title(),
            TITLE_SIZE,
            to_color32(palette.text),
            inner.width() - tag.size().x - TAG_GAP,
        );
        let title_height = title.size().y;
        painter.galley(egui::pos2(inner.left(), y), title, to_color32(palette.text));
        y += title_height + 2.0;
        let mut parts: Vec<String> = Vec::new();
        if let Some(pid) = session.pid {
            parts.push(format!("PID {pid}"));
        }
        if let Some(windows) = session.windows {
            let noun = if windows == 1 { "window" } else { "windows" };
            parts.push(format!("{windows} {noun}"));
        }
        if let Some(started) = &session.started {
            parts.push(format!("started {started}"));
        }
        let facts = truncating_galley(
            ui,
            parts.join(" · "),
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
                .id_salt(("wassh-screen-card-buttons", &session.target))
                .max_rect(buttons)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        // The single button tells the state: an attached session offers to detach it, a
        // dead one only to wipe its socket, and a live detached one to attach.
        let action = if dead {
            "Wipe"
        } else if attached {
            "Detach"
        } else {
            "Attach"
        };
        if Button::new(action)
            .compact()
            .active(attached)
            .show(&mut buttons_ui, palette)
            .clicked()
        {
            if dead {
                self.run(access, wipe_command().to_owned(), WIPE_NOTE.to_owned());
            } else if attached {
                let note = format!("Detached {}", session.title());
                self.run(access, detach_command(session), note);
            } else {
                *typed = Some(attach_command(session));
            }
        }
        if response.clicked() && !dead {
            *typed = Some(attach_command(session));
        } else if response.secondary_clicked() {
            let at = response
                .interact_pointer_pos()
                .unwrap_or_else(|| rect.center());
            let (items, picks) = session_menu(session);
            self.menu.open_at(at, items);
            self.menu_picks = picks;
            self.menu_target = Some(session.target.clone());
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
        let Some(target) = self.menu_target.take() else {
            return;
        };
        let Some(session) = self
            .sessions
            .iter()
            .find(|session| session.target == target)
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
                    target: session.target.clone(),
                    multiplexer: session.multiplexer,
                    title: session.title(),
                    draft: session.title(),
                    focus: true,
                });
            }
            MenuAction::Quit => {
                let note = format!("Ended {}", session.title());
                self.run(access, quit_command(&session), note);
            }
            MenuAction::Wipe => {
                self.run(access, wipe_command().to_owned(), WIPE_NOTE.to_owned());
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
            ("wassh-screen-rename", &rename.target),
            palette,
            &format!("Rename {}", rename.title),
            dialog_width(ui.ctx(), RENAME_DIALOG_WIDTH),
            |ui| {
                ui.label(muted(
                    palette,
                    &format!(
                        "{} keeps the session running. The new name is what it, and the \
                         attach command, show.",
                        rename.multiplexer.command_name()
                    ),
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
                    let command = rename_command(rename.multiplexer, &rename.target, &name);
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
    // A dead socket outlived its session: nothing can attach to it, so the only row left
    // removes it.
    if session.state.is_dead() {
        return (
            vec![MenuItem::danger("Wipe dead socket")],
            vec![Some(MenuAction::Wipe)],
        );
    }
    let attach = if session.state.is_attached() {
        "Attach (take over)"
    } else {
        "Attach"
    };
    (
        vec![
            MenuItem::new(attach),
            MenuItem::new("Attach without detaching others"),
            MenuItem::new("Copy attach command"),
            MenuItem::Separator,
            MenuItem::new("Detach"),
            MenuItem::new("Rename…"),
            MenuItem::Separator,
            MenuItem::danger("Terminate"),
        ],
        vec![
            Some(MenuAction::Attach),
            Some(MenuAction::AttachOnly),
            Some(MenuAction::Copy),
            None,
            Some(MenuAction::Detach),
            Some(MenuAction::Rename),
            None,
            Some(MenuAction::Quit),
        ],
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
            .or_else(|| output.code.map(|code| format!("the command exited with {code}")))
            .unwrap_or_else(|| "the command did not say why".to_owned()),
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
    use crate::command::CommandOutput;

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

    /// A `screen -ls` answer, wrapped in the sections [`LIST_COMMAND`] prints around it.
    fn screen_only(list: &str) -> Vec<ScreenSession> {
        parse_sessions(&format!(
            "{TOOLS_MARKER}\nscreen\n{SCREEN_MARKER}\n{list}\n{PS_MARKER}\n{TMUX_MARKER}\n{ZONE_MARKER}\n+0000\n"
        ))
    }

    /// A `tmux list-sessions` answer on a host whose zone is `zone`.
    fn tmux_only(list: &str, zone: &str) -> Vec<ScreenSession> {
        parse_sessions(&format!(
            "{TOOLS_MARKER}\ntmux\n{SCREEN_MARKER}\n{PS_MARKER}\n{TMUX_MARKER}\n{list}\n{ZONE_MARKER}\n{zone}\n"
        ))
    }

    const LISTED: &str = "__WASSH_TOOLS__\n\
        screen\n\
        __WASSH_SCREEN__\n\
        There are screens on:\n\
        \t4242.main\t(11/30/2026 09:14:52)\t(Detached)\n\
        \t4343.pts-0.host\t(Attached)\n\
        \t4444.gone\t(Dead ???)\n\
        3 Sockets in /run/screen/S-alice.\n\
        __WASSH_PS__\n\
        \x204242 Mon Dec  1 09:14:52 2026\n\
        \x204343 Mon Dec  1 10:01:00 2026\n\
        \x204444 Mon Dec  1 10:02:00 2026\n\
        __WASSH_TMUX__\n\
        __WASSH_ZONE__\n\
        +0100\n";

    fn sessions() -> Vec<ScreenSession> {
        parse_sessions(LISTED)
    }

    fn pane() -> ScreenHelper {
        ScreenHelper {
            sessions: sessions(),
            multiplexers: vec![Multiplexer::Screen],
            listed: true,
            asked_at: Some(Instant::now()),
            ..ScreenHelper::default()
        }
    }

    #[test]
    fn the_list_is_read_into_named_and_unnamed_sessions() {
        let sessions = sessions();
        assert_eq!(sessions.len(), 3);
        assert_eq!(sessions[0].pid, Some(4242));
        assert_eq!(sessions[0].target, "4242.main");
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
        let states: Vec<_> = screen_only(listed)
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
        assert!(screen_only("No Sockets found in /run/screen/S-alice.\n").is_empty());
        assert!(parse_sessions("").is_empty());
        assert!(
            screen_only("There are screens on:\n\n2 Sockets in /run/screen/S-alice.\n").is_empty()
        );
        // A name without a pid, and a pid without a name, are skipped.
        assert!(screen_only("\tmain\t(Detached)\n\t1234.\t(Detached)\n").is_empty());
    }

    #[test]
    fn a_session_name_with_a_dot_keeps_everything_after_it() {
        let sessions = screen_only("\t77.work.2\t(Detached)");
        assert_eq!(sessions[0].name, "work.2");
        assert_eq!(sessions[0].target, "77.work.2");
    }

    #[test]
    fn the_cards_keep_their_places_between_refreshes() {
        let sessions = screen_only("\t9.late\t(Detached)\n\t2.early\t(Detached)");
        let pids: Vec<_> = sessions.iter().map(|session| session.pid).collect();
        assert_eq!(pids, [Some(2), Some(9)]);
    }

    #[test]
    fn tmux_sessions_are_read_with_their_state_and_start() {
        // 1730000000 is 2024-10-27 03:33:20 UTC; the host's zone is an hour ahead.
        let sessions = tmux_only("build\t0\t1730000000\t3\nwork\t2\t1730000000\t1\n", "+0100");
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0].multiplexer, Multiplexer::Tmux);
        assert_eq!(sessions[0].target, "build");
        assert_eq!(sessions[0].title(), "build");
        assert_eq!(sessions[0].state, ScreenState::Detached);
        assert_eq!(sessions[0].windows, Some(3));
        assert_eq!(sessions[0].pid, None);
        assert_eq!(
            sessions[0].started.as_deref(),
            Some("2024-10-27 04:33:20"),
            "the creation time is shown in the host's zone"
        );
        assert_eq!(sessions[1].state, ScreenState::Attached);
        assert_eq!(sessions[1].windows, Some(1));
    }

    #[test]
    fn a_negative_zone_moves_the_start_back() {
        let sessions = tmux_only("build\t1\t1730000000\t1\n", "-0500");
        assert_eq!(sessions[0].started.as_deref(), Some("2024-10-26 22:33:20"));
        // A host that cannot say where it is prints UTC.
        let sessions = tmux_only("build\t1\t1730000000\t1\n", "");
        assert_eq!(sessions[0].started.as_deref(), Some("2024-10-27 03:33:20"));
        // A zone that is not a whole number of hours moves the stamp by its minutes too.
        let sessions = tmux_only("build\t1\t1730000000\t1\n", "+0530");
        assert_eq!(sessions[0].started.as_deref(), Some("2024-10-27 09:03:20"));
    }

    #[test]
    fn both_tools_sessions_are_listed_with_screen_first() {
        let listed = format!(
            "{TOOLS_MARKER}\nscreen\ntmux\n{SCREEN_MARKER}\n\t42.main\t(Detached)\n\
             {PS_MARKER}\n{TMUX_MARKER}\nbuild\t1\t1730000000\t2\n{ZONE_MARKER}\n+0000\n"
        );
        let sessions = parse_sessions(&listed);
        let kinds: Vec<_> = sessions
            .iter()
            .map(|session| (session.multiplexer, session.target.as_str()))
            .collect();
        assert_eq!(
            kinds,
            [
                (Multiplexer::Screen, "42.main"),
                (Multiplexer::Tmux, "build")
            ]
        );
    }

    #[test]
    fn the_tools_the_host_named_are_read() {
        let listed = format!(
            "{TOOLS_MARKER}\ntmux\n{SCREEN_MARKER}\n{PS_MARKER}\n{TMUX_MARKER}\n{ZONE_MARKER}\n+0000\n"
        );
        assert_eq!(
            listing(&listed).multiplexers(),
            [Multiplexer::Tmux],
            "a host with only tmux offers only tmux"
        );
        let none = format!("{TOOLS_MARKER}\n{SCREEN_MARKER}\n");
        assert!(listing(&none).multiplexers().is_empty());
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
        assert_eq!(attach_command(session), "screen -d -r '4242.main'\n");
        assert_eq!(attach_only_command(session), "screen -r '4242.main'\n");
        assert_eq!(copy_command(session), "screen -r '4242.main'");
        assert_eq!(detach_command(session), "screen -d '4242.main'");
        assert_eq!(quit_command(session), "screen -S '4242.main' -X quit");
        assert_eq!(
            rename_command(Multiplexer::Screen, "4242.main", "build"),
            "screen -S '4242.main' -X sessionname 'build'"
        );
        assert_eq!(wipe_command(), "screen -wipe");
        assert_eq!(
            create_command(Multiplexer::Screen, "build"),
            "screen -S 'build'\n"
        );
        assert_eq!(
            create_detached_command(Multiplexer::Screen, "build"),
            "screen -dmS 'build'"
        );
    }

    #[test]
    fn a_tmux_session_sends_tmux_commands() {
        let session = &tmux_only("build\t1\t1730000000\t2\n", "+0000")[0];
        assert_eq!(attach_command(session), "tmux attach -d -t 'build'\n");
        assert_eq!(attach_only_command(session), "tmux attach -t 'build'\n");
        assert_eq!(copy_command(session), "tmux attach -t 'build'");
        assert_eq!(detach_command(session), "tmux detach-client -s 'build'");
        assert_eq!(quit_command(session), "tmux kill-session -t 'build'");
        assert_eq!(
            rename_command(Multiplexer::Tmux, "build", "work"),
            "tmux rename-session -t 'build' 'work'"
        );
        assert_eq!(
            create_command(Multiplexer::Tmux, "work"),
            "tmux new-session -s 'work'\n"
        );
        assert_eq!(
            create_detached_command(Multiplexer::Tmux, "work"),
            "tmux new-session -d -s 'work'"
        );
    }

    #[test]
    fn a_name_is_quoted_for_the_shell() {
        assert_eq!(quote("it's"), r"'it'\''s'");
        assert_eq!(
            create_command(Multiplexer::Screen, "it's"),
            "screen -S 'it'\\''s'\n"
        );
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
    fn a_host_without_a_multiplexer_says_so_instead_of_listing_nothing() {
        let mut pane = ScreenHelper::default();
        let mut access = Stub::default();
        pane.poll(&mut access);
        let listed = format!(
            "{TOOLS_MARKER}\n{SCREEN_MARKER}\n{PS_MARKER}\n{TMUX_MARKER}\n{ZONE_MARKER}\n"
        );
        access.finish(LIST_KEY, output(&listed, Some(0)));
        pane.poll(&mut access);
        assert!(pane.missing(), "the pane must not list an empty set");
        assert_eq!(
            pane.header_status(),
            Some(("no multiplexer", HeaderHealth::Bad))
        );
        assert_eq!(pane.error.as_deref(), Some(NO_MULTIPLEXER));
    }

    #[test]
    fn a_new_session_starts_in_a_tool_the_host_has() {
        let mut pane = ScreenHelper::default();
        let mut access = Stub::default();
        pane.poll(&mut access);
        let listed = format!(
            "{TOOLS_MARKER}\ntmux\n{SCREEN_MARKER}\n{PS_MARKER}\n{TMUX_MARKER}\n{ZONE_MARKER}\n"
        );
        access.finish(LIST_KEY, output(&listed, Some(0)));
        pane.poll(&mut access);
        assert_eq!(
            pane.new_kind,
            Multiplexer::Tmux,
            "a tmux-only host starts sessions in tmux"
        );
        assert!(!pane.missing());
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

    /// The background each session card is painted with, in the order they are drawn.
    fn card_fills(pane: &mut ScreenHelper, access: &mut Stub) -> Vec<egui::Color32> {
        let ctx = egui::Context::default();
        let palette = Palette::dark();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(900.0, 700.0),
            )),
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            pane.draw(ui, &palette, access, true);
        });
        let fills: Vec<_> = std::mem::take(&mut output.shapes)
            .into_iter()
            .filter_map(|clipped| match clipped.shape {
                // The card's fill, not the transparent outline drawn on top of it.
                egui::Shape::Rect(rect)
                    if rect.fill != egui::Color32::TRANSPARENT
                        && (rect.rect.size() - egui::vec2(CARD_WIDTH, CARD_HEIGHT)).length()
                            < 0.5 =>
                {
                    Some(rect.fill)
                }
                _ => None,
            })
            .collect();
        output.drop_without_applying_deltas();
        fills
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
        // The button carries the state: only the attached session offers to detach, and the
        // dead socket offers to be wiped rather than attached.
        assert_eq!(texts.iter().filter(|(_, text)| text == "Detach").count(), 1);
        assert_eq!(texts.iter().filter(|(_, text)| text == "Attach").count(), 1);
        assert_eq!(texts.iter().filter(|(_, text)| text == "Wipe").count(), 1);
    }

    #[test]
    fn a_tmux_card_names_its_tool_and_its_windows() {
        let mut pane = pane();
        pane.sessions = tmux_only("build\t0\t1730000000\t3\n", "+0100");
        let mut access = Stub::default();
        let (_, texts) = painted(&mut pane, &mut access, Vec::new());
        assert!(texts.iter().any(|(_, text)| text == "build"));
        assert!(
            texts.iter().any(|(_, text)| text.contains("3 windows")),
            "the card counts the session's windows: {texts:?}"
        );
        assert!(
            texts.iter().any(|(_, text)| text == Multiplexer::Tmux.command_name()),
            "the card names the tool that runs it: {texts:?}"
        );
        assert!(texts.iter().any(|(_, text)| text == "Attach"));
    }

    #[test]
    fn a_new_session_starts_in_the_tool_whose_button_was_clicked() {
        let mut pane = pane();
        pane.sessions.clear();
        pane.multiplexers = vec![Multiplexer::Screen, Multiplexer::Tmux];
        pane.new_kind = Multiplexer::Screen;
        let mut access = Stub::default();
        let (_, texts) = painted(&mut pane, &mut access, Vec::new());
        let at = centre_of(&texts, Multiplexer::Tmux.command_name())
            .expect("the row offers both tools");
        painted(
            &mut pane,
            &mut access,
            click_at(at, egui::PointerButton::Primary),
        );
        assert_eq!(pane.new_kind, Multiplexer::Tmux);
        pane.new_name = "build".to_owned();
        let (_, texts) = painted(&mut pane, &mut access, Vec::new());
        let at = centre_of(&texts, "Create").expect("the row offers to create");
        let (typed, _) = painted(
            &mut pane,
            &mut access,
            click_at(at, egui::PointerButton::Primary),
        );
        assert_eq!(typed.as_deref(), Some("tmux new-session -s 'build'\n"));
    }

    #[test]
    fn an_attached_sessions_card_is_washed_with_the_accent() {
        let mut pane = pane();
        let mut access = Stub::default();
        let palette = Palette::dark();
        let fills = card_fills(&mut pane, &mut access);
        assert_eq!(fills.len(), 3, "one card per session: {fills:?}");
        let attached = to_color32(wassh_core::colors::tint(
            palette.accent,
            palette.bg_input,
            ATTACHED_TINT,
        ));
        assert_eq!(
            fills.iter().filter(|fill| **fill == attached).count(),
            1,
            "the attached card is tinted and the others are not: {fills:?}"
        );
        assert_eq!(
            fills.iter().filter(|fill| **fill == to_color32(palette.bg_input)).count(),
            2,
            "only the attached card leaves the plain background: {fills:?}"
        );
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
        assert_eq!(typed.as_deref(), Some("screen -d -r '4242.main'\n"));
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
        assert_eq!(pane.menu_target.as_deref(), Some("4242.main"));
    }

    #[test]
    fn a_dead_socket_is_wiped_rather_than_attached() {
        let mut pane = pane();
        let mut access = Stub::default();
        let (_, texts) = painted(&mut pane, &mut access, Vec::new());
        let at = centre_of(&texts, "gone").expect("the dead card drew its name");
        let (typed, _) = painted(
            &mut pane,
            &mut access,
            click_at(at, egui::PointerButton::Primary),
        );
        assert_eq!(typed, None, "a dead socket has no session to attach to");

        let (_, texts) = painted(&mut pane, &mut access, Vec::new());
        let at = centre_of(&texts, "Wipe").expect("the dead card offers to wipe");
        painted(
            &mut pane,
            &mut access,
            click_at(at, egui::PointerButton::Primary),
        );
        assert_eq!(access.command_for(ACTION_KEY), Some("screen -wipe"));
        assert_eq!(pane.action_note.as_deref(), Some(WIPE_NOTE));
    }

    #[test]
    fn the_menu_of_a_dead_socket_only_offers_the_wipe() {
        // The rows themselves: nothing can attach to a socket whose session is gone.
        let (items, picks) = session_menu(&sessions()[2]);
        let labels: Vec<&str> = items
            .iter()
            .filter_map(|item| match item {
                MenuItem::Action { label, .. } => Some(label.as_str()),
                MenuItem::Separator => None,
            })
            .collect();
        assert_eq!(labels, ["Wipe dead socket"]);
        assert_eq!(picks, [Some(MenuAction::Wipe)]);

        // And a right-click on the card opens that menu.
        let mut pane = pane();
        let mut access = Stub::default();
        let (_, texts) = painted(&mut pane, &mut access, Vec::new());
        let at = centre_of(&texts, "gone").expect("the dead card drew its name");
        right_click(&mut pane, &mut access, at);
        assert_eq!(pane.menu_target.as_deref(), Some("4444.gone"));
        assert_eq!(pane.menu_picks, [Some(MenuAction::Wipe)]);

        // A live session's menu keeps its actions and offers no wipe.
        let (items, _) = session_menu(&sessions()[0]);
        assert!(!items.iter().any(|item| matches!(
            item,
            MenuItem::Action { label, .. } if label.contains("Wipe")
        )));
    }
}
