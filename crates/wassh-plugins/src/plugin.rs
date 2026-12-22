//! The plugin trait, the palette they draw with, and the built-in registry.
//!
//! A plugin is a plain Rust value: the host creates one per tab, hands it a
//! [`PluginContext`] and a `Ui` once per frame, and keeps it until the tab closes. Nothing
//! is loaded dynamically, so a plugin cannot outlive the build it shipped with.

use std::cell::RefCell;
use std::rc::Rc;

use egui::Ui;
use wassh_core::{HeaderHealth, Palette, SessionStatus};

use crate::{PluginId, PluginManifest};

/// Everything a plugin may read or store about the session it is attached to.
pub struct PluginContext<'a> {
    /// Active colour palette; plugins must not hard-code colours.
    pub palette: Palette,
    /// Label of the host or shell this tab is attached to.
    pub host_label: String,
    /// What kind of shell or host it is, in words a prompt can use.
    pub environment: String,
    /// Current session status.
    pub status: SessionStatus,
    /// Stored data for this plugin in this scope (a host or an ad-hoc tab).
    ///
    /// A plugin may edit this map; the host persists it to `plugin-<id>.<scope>.json` after
    /// the pane is drawn. Values go through [`PluginContext::set_value`] and
    /// [`PluginContext::set_text`]: the host counts those writes, and looks for changes only
    /// when the count moved, so a map edited behind them is not saved.
    pub settings: &'a mut serde_json::Map<String, serde_json::Value>,
    /// Scope the data is filed under, shown in the pane for orientation.
    pub scope: String,
    /// Remote files and system statistics, present for live transports.
    pub session: Option<&'a mut dyn SessionAccess>,
    /// Status changes this session went through, oldest first.
    pub events: &'a [wassh_core::ConnectionEvent],
    /// Bytes the plugin wants typed into the session once the pane is drawn.
    pub pending_input: Vec<u8>,
    /// Frame cadence the pane asked for while drawing, if any.
    pub repaint_after: Option<std::time::Duration>,
    /// Decrypted values of the plugin's `secret: true` settings fields.
    ///
    /// A pane cannot reach the credential vault itself, so the host seals those
    /// values and hands the plain text over here, keyed by field.
    pub secrets: &'a std::collections::BTreeMap<String, String>,
    /// Secret edits the pane asked for while drawing; the host writes them to
    /// the vault as `(field, Some(new value))` or `(field, None)` to forget it.
    pub secret_writes: Vec<(String, Option<String>)>,
    /// Connections to other hosts than this tab's, when the host offers them.
    ///
    /// The app owns the connections: a pane asks for one by saved host id, and the app
    /// resolves credentials, host keys and jump hosts the same way a tab does. It is
    /// shared so a pane can keep it past the frame it was handed in.
    pub remote: Option<Rc<RefCell<dyn RemoteHosts>>>,
    /// Remote folders mounted as local drives, when the host offers them.
    ///
    /// Mounts outlive a tab and are shared by every pane, so this is the app's list, not
    /// the pane's.
    pub mounts: Option<Rc<RefCell<dyn RemoteMounts>>>,
    /// Chats shared by the AI panels on the same host, when the host offers them.
    ///
    /// Each panel keeps its own open chat; the list of chats and their contents is shared.
    pub shared_chats: Option<Rc<RefCell<crate::ai_agent::SharedChats>>>,
}

// How many pane values have been written, per thread.
//
// The host reads this around a plugin call: when it did not move, the pane wrote nothing
// and the host can skip looking at the pane's whole document for changes. A pane is drawn
// and polled on the window's thread, so counting per thread is what the host measures —
// and it keeps one pane's writes from being seen while another pane is being measured.
thread_local! {
    static VALUE_WRITES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

fn note_write() {
    VALUE_WRITES.set(VALUE_WRITES.get() + 1);
}

/// How many pane values have been written on this thread.
pub fn value_writes() -> u64 {
    VALUE_WRITES.get()
}

impl PluginContext<'_> {
    /// Whether the session can talk to its host right now.
    pub fn is_connected(&self) -> bool {
        self.status == SessionStatus::Connected
    }

    /// Type `text` into the session after the pane is drawn.
    pub fn send_text(&mut self, text: &str) {
        self.pending_input.extend_from_slice(text.as_bytes());
    }

    /// Type a single control byte, such as a carriage return.
    pub fn send_byte(&mut self, byte: u8) {
        self.pending_input.push(byte);
    }

    /// Ask the host to draw the pane again after `after`.
    ///
    /// A pane that animates or waits for an answer needs frames sooner than the host's
    /// idle cadence; the shortest request the pane makes during a frame wins.
    pub fn request_repaint_after(&mut self, after: std::time::Duration) {
        self.repaint_after = Some(self.repaint_after.map_or(after, |asked| asked.min(after)));
    }

    /// Text value stored under `key`, if any.
    pub fn text(&self, key: &str) -> Option<&str> {
        self.settings.get(key).and_then(|value| value.as_str())
    }

    /// Any stored value under `key`, for structured plugin data.
    pub fn value(&self, key: &str) -> Option<&serde_json::Value> {
        self.settings.get(key)
    }

    /// Store any JSON value under `key`.
    pub fn set_value(&mut self, key: &str, value: serde_json::Value) {
        self.settings.insert(key.to_owned(), value);
        note_write();
    }

    /// Store a text value under `key`.
    pub fn set_text(&mut self, key: &str, value: impl Into<String>) {
        self.settings.insert(
            key.to_owned(),
            serde_json::Value::String(value.into()),
        );
        note_write();
    }

    /// Store any JSON value under `key`, if it is not already what the pane holds.
    ///
    /// A pane that mirrors a setting it also shows would otherwise write it on every
    /// frame, which makes the host look at the whole pane document for nothing.
    pub fn set_value_if_changed(&mut self, key: &str, value: serde_json::Value) {
        if self.settings.get(key) == Some(&value) {
            return;
        }
        self.set_value(key, value);
    }

    /// Store a text value under `key`, if it is not already what the pane holds.
    pub fn set_text_if_changed(&mut self, key: &str, value: &str) {
        if self.text(key) == Some(value) {
            return;
        }
        self.set_text(key, value);
    }

    /// A secret setting's value, decrypted by the host.
    pub fn secret(&self, key: &str) -> Option<&str> {
        self.secrets.get(key).map(String::as_str)
    }

    /// Whether the vault already holds a value for this secret field.
    pub fn has_secret(&self, key: &str) -> bool {
        self.secrets.contains_key(key)
    }

    /// Ask the host to store `value` as this secret field.
    ///
    /// The pane never sees the sealed form and the value is not written to the
    /// plugin's data file.
    pub fn set_secret(&mut self, key: &str, value: impl Into<String>) {
        self.secret_writes
            .push((key.to_owned(), Some(value.into())));
    }

    /// Ask the host to forget this secret field.
    pub fn clear_secret(&mut self, key: &str) {
        self.secret_writes.push((key.to_owned(), None));
    }
}

/// The live terminal, as the AI agent tools see it.
///
/// `terminal_read`, `terminal_write`, `terminal_send_keys` and `terminal_wait`
/// work on the real screen, so a pane can watch a program it typed into.
pub trait TerminalAccess {
    /// The visible screen as text, one line per row, trimmed at the right.
    fn screen_text(&self) -> String;

    /// Type `text` into the terminal exactly as a paste would.
    fn type_text(&mut self, text: &str);

    /// Whether the shell has gone away (the pane shows "Closed").
    fn is_closed(&self) -> bool;

    /// Open an independent terminal for an AI chat, when supported by the host app.
    fn open_chat_terminal(&self) -> Result<Option<Box<dyn ChatTerminal>>, String> {
        Ok(None)
    }
}

/// A terminal owned by one chat, not by the visible tab.
pub trait ChatTerminal: SessionAccess {
    /// Pump the connection, shell output and pending tool requests.
    fn poll_terminal(&mut self) -> Result<SessionStatus, String>;
}

/// Everything a pane can ask the live session to do.
///
/// A pane gets one of these rather than separate handles, because the session itself can only
/// be borrowed mutably once per frame.
pub trait SessionAccess:
    crate::files::SftpAccess
    + crate::monitor::MonitorAccess
    + crate::command::CommandAccess
    + crate::command::TcpAccess
    + TerminalAccess
{
}

impl<
    T: crate::files::SftpAccess
        + crate::monitor::MonitorAccess
        + crate::command::CommandAccess
        + crate::command::TcpAccess
        + TerminalAccess,
> SessionAccess for T
{
}

/// A tool a pane offers the AI agent.
///
/// Declared next to the pane that knows how to answer it, and published by [`tools`], so the
/// agent lists it with the rest of its tools without knowing which pane it came from. A call
/// builds the shell command that answers it, and the agent runs that the same way it runs any
/// other command: through the host's approval rules.
pub struct PluginTool {
    /// Name the model calls, prefixed with the pane's own (`docker_containers`).
    pub name: &'static str,
    /// One line the model reads when choosing a tool.
    pub description: &'static str,
    /// JSON schema of the arguments object.
    pub parameters: serde_json::Value,
    /// Whether the call only reads, which is what Plan mode offers.
    pub read_only: bool,
    /// The command that answers a call; `Err` is reported to the model as the tool's result.
    pub command: fn(&serde_json::Value) -> Result<String, String>,
}

impl PluginTool {
    /// The schema handed to the provider.
    pub fn schema(&self) -> serde_json::Value {
        serde_json::json!({
            "name": self.name,
            "description": self.description,
            "parameters": self.parameters,
        })
    }
}

/// Every tool the built-in panes offer the AI agent.
pub fn tools() -> impl Iterator<Item = &'static PluginTool> {
    PluginId::ALL.into_iter().flat_map(tools_of)
}

/// The tools one pane offers the AI agent.
pub fn tools_of(id: PluginId) -> &'static [PluginTool] {
    match id {
        PluginId::DockerManager => crate::docker::TOOLS.as_slice(),
        _ => &[],
    }
}

/// A saved host a pane may ask the app to open.
///
/// Nothing here is a secret: it is what the pane shows the user and the model so they can
/// choose a machine.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RemoteHost {
    /// Saved host id, the one the pane names in [`RemoteHosts::connect`].
    pub id: String,
    /// Display name the host list shows.
    pub name: String,
    /// Where it connects, as `user@host:port`.
    pub address: String,
    /// Tags the user filed it under.
    pub tags: Vec<String>,
    /// Why the host cannot be opened right now, if it cannot.
    pub problem: Option<String>,
}

/// State of one connection a pane asked for.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum RemoteState {
    /// Never asked for.
    #[default]
    Idle,
    /// The app is dialling.
    Connecting,
    /// The host needs a password no vault holds; answer with
    /// [`RemoteHosts::supply_password`].
    NeedsPassword,
    /// Connected and answering.
    Open {
        /// One line describing what is on the other end.
        environment: String,
    },
    /// The connection failed; the string is why.
    Failed(String),
}

impl RemoteState {
    /// Whether the connection is open and usable.
    pub fn is_open(&self) -> bool {
        matches!(self, Self::Open { .. })
    }
}

/// Other hosts a pane may reach, and the connections the app keeps for it.
///
/// A pane names each connection with a handle of its own choosing (`"host:db-1"`), the way
/// the agent names its command keys, and polls [`RemoteHosts::state`] for the answer.
pub trait RemoteHosts {
    /// Every saved host, in the order the host list shows them, without secrets.
    fn hosts(&self) -> &[RemoteHost];

    /// Open a connection to `host_id` under `handle`, or reuse the one already open.
    fn connect(&mut self, handle: &str, host_id: &str);

    /// Where the connection under `handle` stands.
    fn state(&self, handle: &str) -> RemoteState;

    /// Hand over a password the user typed for a host that has none in the vault.
    fn supply_password(&mut self, handle: &str, password: &str);

    /// The connection's own tools surface, once it is open.
    fn session(&mut self, handle: &str) -> Option<&mut dyn SessionAccess>;

    /// Drop the connection under `handle`.
    fn close(&mut self, handle: &str);
}

/// Where one mounted folder stands.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum MountState {
    /// Never mounted.
    #[default]
    Idle,
    /// Connecting and starting the filesystem.
    Mounting,
    /// The host needs a password no vault holds; answer with [`RemoteMounts::supply_password`].
    NeedsPassword,
    /// Mounted and answering.
    Open,
    /// The connection went away; the mount keeps trying.
    Lost,
    /// It could not be mounted, and this is why.
    Failed(String),
}

impl MountState {
    /// Whether a program can use the mount point right now.
    pub fn is_open(&self) -> bool {
        matches!(self, Self::Open)
    }

    /// Whether the mount is in the middle of connecting.
    pub fn is_working(&self) -> bool {
        matches!(self, Self::Mounting | Self::Lost)
    }
}

/// One remote folder mounted as a local drive, as a pane shows it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MountedDrive {
    /// Key the pane named the mount by; also how it asks for it to be unmounted.
    pub key: String,
    /// Drive letter (`X:`) or directory the folder is mounted at.
    pub mount_point: String,
    /// Saved host id the folder is on.
    pub host_id: String,
    /// The host's display name.
    pub host_name: String,
    /// Folder on the host that is served.
    pub remote_path: String,
    /// Where the mount stands.
    pub state: MountState,
    /// How often the mount has reconnected, so the pane can say it came back.
    pub reconnects: u32,
}

/// Whether this machine can mount at all.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DriverState {
    /// Mounting is available.
    Ready,
    /// It is not, and this is why (the driver is missing, or the platform has none).
    Missing(String),
}

impl DriverState {
    /// Whether a mount can be attempted.
    pub fn is_ready(&self) -> bool {
        matches!(self, Self::Ready)
    }
}

/// A mount remembered from an earlier run, offered again.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RememberedMount {
    /// Key the entry is filed under.
    pub key: String,
    /// Saved host id the folder is on.
    pub host_id: String,
    /// The host's display name.
    pub host_name: String,
    /// Folder on the host that is served.
    pub remote_path: String,
    /// Where it was mounted; mounting uses it when the place is still free.
    pub mount_point: String,
    /// Why it cannot be mounted as it was, if it cannot.
    pub problem: Option<String>,
}

/// Remote folders shown as local drives, and the driver that serves them.
pub trait RemoteMounts {
    /// Every mount, in the order they were made.
    fn mounts(&self) -> Vec<MountedDrive>;

    /// Every saved host, without secrets, for the pane's picker.
    fn hosts(&self) -> &[RemoteHost];

    /// Mount points nothing is using, in the order a picker shows them.
    ///
    /// A drive letter (`X:`) where the platform mounts by letter, a directory otherwise.
    fn free_drives(&self) -> Vec<String>;

    /// What this platform mounts through: `WinFsp`, `sshfs`.
    fn driver_name(&self) -> &'static str;

    /// Whether the pane may offer to install the driver it names.
    ///
    /// Only a platform whose driver this app can fetch answers true; elsewhere the user
    /// installs it with the system's own package manager, and the pane only says so.
    fn can_install_driver(&self) -> bool;

    /// An example of what to type in the mount-point field.
    fn mount_point_hint(&self) -> String;

    /// Whether this machine can mount.
    fn driver(&self) -> DriverState;

    /// Mount `remote_path` of `host_id` at `mount_point` (`X:` or a directory), under `key`.
    fn mount(&mut self, key: &str, host_id: &str, remote_path: &str, mount_point: &str);

    /// Drop the mount under `key`.
    fn unmount(&mut self, key: &str);

    /// Ask for the mount under `key` to connect again now.
    fn retry(&mut self, key: &str);

    /// Hand over a password the user typed for a host that has none in the vault.
    fn supply_password(&mut self, key: &str, password: &str);

    /// Show the mount's folder in a file window.
    fn reveal(&mut self, mount_point: &str);

    /// Install the driver this platform needs, after the user agreed to it.
    fn install_driver(&mut self);

    /// Mounts remembered from an earlier run that are not mounted now.
    fn remembered(&self) -> Vec<RememberedMount>;

    /// Mount a remembered entry again, as it was saved.
    fn remount(&mut self, key: &str);

    /// Stop offering a remembered entry.
    fn forget(&mut self, key: &str);
}

/// A built-in plugin view.
pub trait Plugin {    /// Manifest describing this plugin's id, labels and default placement.
    fn manifest(&self) -> PluginManifest;

    /// Draw the pane. The host draws the frame, title bar and close button.
    fn show(&mut self, ui: &mut Ui, context: &mut PluginContext<'_>);

    /// Do the pane's background work for one frame, whether or not it is drawn.
    ///
    /// The host calls this for every enabled plugin of every tab whose session changed, and
    /// on every frame for a pane that reports [`Plugin::ticking`]: a pane that records
    /// history (the connection log) or runs a model (the AI agent) keeps up while it is
    /// closed or its tab sits in the background. Drawing is not involved, so a pane that
    /// only works when drawn leaves this alone.
    fn poll(&mut self, _context: &mut PluginContext<'_>) {}

    /// Whether the pane has work that has to keep moving while its tab is not drawn.
    ///
    /// A pane that says yes is polled on every frame, on every tab, so a run in one tab
    /// carries on while the user works in another. A pane with nothing in flight says no
    /// and costs nothing until its session changes.
    fn ticking(&self) -> bool {
        false
    }

    /// Short state line for the pane header: the text and how it reads.
    ///
    /// The host paints it in the header strip next to the title, so a pane does
    /// not need a status row of its own. `None` leaves only the title.
    fn header_status(&self) -> Option<(&str, HeaderHealth)> {
        None
    }

    /// Optional button for the pane header, e.g. "Reconnect".
    ///
    /// The host draws it in the header strip and reports a click through
    /// [`Plugin::header_action_clicked`], so a pane never needs a toolbar row.
    fn header_action(&self) -> Option<HeaderButton> {
        None
    }

    /// The header button was clicked.
    fn header_action_clicked(&mut self) {}

    /// App-wide settings the pane changed while drawing, keyed by settings key.
    ///
    /// Options owns those settings, but a pane can hold fresher data, such as a
    /// provider's model list it just fetched. The host saves them.
    fn take_app_settings(&mut self) -> Vec<(String, serde_json::Value)> {
        Vec::new()
    }

    /// Messages the pane wants the window to show as toasts, drained once per frame.
    ///
    /// A pane that reports a one-off outcome — a command finished, a pull failed — puts it
    /// here instead of drawing a line of its own, so the window's own toast stack shows it
    /// and the pane keeps its layout.
    fn take_toasts(&mut self) -> Vec<(wassh_ui::widgets::ToastKind, String)> {
        Vec::new()
    }
}

/// A button a plugin asks the host to paint in its pane header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeaderButton {
    /// Caption of the button.
    pub label: &'static str,
    /// Whether it can be clicked right now.
    pub enabled: bool,
}

/// A free-form notepad, the simplest real plugin.
///
/// The text is kept in the plugin's stored data, so it survives restarts for the same host.
#[derive(Default)]
pub struct Scratchpad {
    text: String,
    loaded: bool,
}

impl Scratchpad {
    /// Current buffer contents.
    pub fn text(&self) -> &str {
        &self.text
    }
}

/// Key the notepad text is stored under.
pub const SCRATCHPAD_TEXT_KEY: &str = "text";

impl Plugin for Scratchpad {
    fn manifest(&self) -> PluginManifest {
        PluginId::Scratchpad.manifest()
    }

    fn show(&mut self, ui: &mut Ui, context: &mut PluginContext<'_>) {
        let palette = context.palette;
        if !self.loaded {
            self.text = context.text(SCRATCHPAD_TEXT_KEY).unwrap_or_default().to_owned();
            self.loaded = true;
        }
        ui.horizontal(|ui| {
            if ui
                .add(egui::Button::new(
                    egui::RichText::new("Clear")
                        .size(11.0)
                        .color(wassh_ui::to_color32(palette.text_muted)),
                ))
                .clicked()
            {
                self.text.clear();
                context.set_text(SCRATCHPAD_TEXT_KEY, "");
            }
            ui.label(
                egui::RichText::new(format!(
                    "{} · {} · {}",
                    context.host_label,
                    context.scope,
                    if context.is_connected() {
                        "connected"
                    } else {
                        "offline"
                    }
                ))
                .size(11.0)
                .color(wassh_ui::to_color32(palette.text_muted)),
            );
        });
        ui.add_space(4.0);
        let mut changed = false;
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let response = ui.add(
                    egui::TextEdit::multiline(&mut self.text)
                        .font(egui::FontId::monospace(12.0))
                        .hint_text("Notes for this session")
                        .text_color(wassh_ui::to_color32(palette.text))
                        .desired_width(f32::INFINITY)
                        .desired_rows(20),
                );
                changed = response.changed();
            });
        if changed {
            let text = self.text.clone();
            context.set_text(SCRATCHPAD_TEXT_KEY, text);
        }
    }
}

/// Create the plugin instance for `id`.
pub fn create(id: PluginId) -> Box<dyn Plugin> {
    match id {
        PluginId::Sftp => Box::new(crate::files::Files::default()),
        PluginId::MacroPad => Box::new(crate::macro_pad::MacroPad::default()),
        PluginId::ConnectionLogger => Box::new(crate::connection_logger::ConnectionLogger::default()),
        PluginId::ServerMonitor => Box::new(crate::monitor::ServerMonitor::default()),
        PluginId::DockerManager => Box::new(crate::docker::DockerManager::default()),
        PluginId::MqttAnalyser => Box::new(crate::mqtt::MqttAnalyser::default()),
        PluginId::Scratchpad => Box::new(Scratchpad::default()),
        PluginId::Mounts => Box::new(crate::mounts::MountsPane::default()),
        PluginId::ScreenHelper => Box::new(crate::screen::ScreenHelper::default()),
        PluginId::AiAgent => Box::new(crate::ai_agent::AiAgent::default()),
    }
}

#[cfg(test)]
mod tests {
    /// No secret settings in these tests: panes read them through the context.
    static EMPTY_SECRETS: std::collections::BTreeMap<String, String> =
        std::collections::BTreeMap::new();

    use super::*;

    #[test]
    fn the_registry_covers_every_plugin() {
        for id in PluginId::ALL {
            let plugin = create(id);
            assert_eq!(plugin.manifest().id, id);
        }
    }

    #[test]
    fn the_scratchpad_is_a_real_plugin() {
        let plugin = create(PluginId::Scratchpad);
        assert_eq!(plugin.manifest().name, "Scratchpad");
        let scratch = Scratchpad::default();
        assert!(scratch.text().is_empty());
    }

    #[test]
    fn unimplemented_plugins_announce_themselves() {
        let plugin = create(PluginId::DockerManager);
        assert_eq!(plugin.manifest().id, PluginId::DockerManager);
        assert_eq!(plugin.manifest().name, "Docker");
    }

    #[test]
    fn context_reports_connection_state_and_stores_text() {
        let mut settings = serde_json::Map::new();
        let mut context = PluginContext {
            palette: Palette::dark(),
            host_label: "dev".to_owned(),
            environment: "a test shell".to_owned(),
            status: SessionStatus::Connected,
            settings: &mut settings,
            scope: "host-1".to_owned(),
            session: None,
            events: &[],
            pending_input: Vec::new(),
            repaint_after: None,
            secrets: &EMPTY_SECRETS,
            secret_writes: Vec::new(),
            remote: None,
            mounts: None,
            shared_chats: None,
        };
        assert!(context.is_connected());
        context.set_text("text", "hello");
        assert_eq!(context.text("text"), Some("hello"));
        assert_eq!(context.scope, "host-1");
        drop(context);

        let context = PluginContext {
            palette: Palette::dark(),
            host_label: "dev".to_owned(),
            environment: "a test shell".to_owned(),
            status: SessionStatus::Disconnected,
            settings: &mut settings,
            scope: "host-1".to_owned(),
            session: None,
            events: &[],
            pending_input: Vec::new(),
            repaint_after: None,
            secrets: &EMPTY_SECRETS,
            secret_writes: Vec::new(),
            remote: None,
            mounts: None,
            shared_chats: None,
        };
        assert!(!context.is_connected());
        assert_eq!(context.text("text"), Some("hello"));
    }

    /// A context over `settings`, for the tests below.
    fn context<'a>(
        settings: &'a mut serde_json::Map<String, serde_json::Value>,
    ) -> PluginContext<'a> {
        PluginContext {
            palette: Palette::dark(),
            host_label: "dev".to_owned(),
            environment: "a test shell".to_owned(),
            status: SessionStatus::Connected,
            settings,
            scope: "host-1".to_owned(),
            session: None,
            events: &[],
            pending_input: Vec::new(),
            repaint_after: None,
            secrets: &EMPTY_SECRETS,
            secret_writes: Vec::new(),
            remote: None,
            mounts: None,
            shared_chats: None,
        }
    }

    #[test]
    fn a_write_is_counted_and_an_unchanged_value_is_not() {
        let mut settings = serde_json::Map::new();
        let before = value_writes();
        {
            let mut context = context(&mut settings);
            context.set_value_if_changed("a", serde_json::Value::Bool(true));
        }
        let after_first = value_writes();
        assert_eq!(
            after_first - before,
            1,
            "the first value was not counted as a write"
        );
        {
            let mut context = context(&mut settings);
            context.set_value_if_changed("a", serde_json::Value::Bool(true));
        }
        assert_eq!(
            value_writes(),
            after_first,
            "a value that was already stored was counted as a write"
        );
    }
}
