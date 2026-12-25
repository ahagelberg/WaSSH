//! The AI agent pane.
//!
//! A chat with an LLM that can act on the session: run commands, read and write
//! files, drive the terminal, search the web or the knowledge base. Provider and
//! tool work runs off the UI thread, so typing, scrolling and Stop stay
//! responsive while a turn is in flight.

use std::sync::mpsc::Receiver;

use egui::Ui;
use image::ImageEncoder;
use serde_json::{Value, json};
use wassh_core::{Palette, RADIUS, SessionStatus};
use wassh_core::HeaderHealth;
use wassh_ui::widgets::{
    Button, ButtonKind, COPY_BUTTON_SIZE, COPY_FEEDBACK_MS, copy_button, password_input,
    segmented, segmented_size, select_width, small_button, small_button_enabled, text_area_with_id,
    text_input, ToastKind,
};

use super::agent::{
    Agent, AgentQuestion, CompactSpan, GIT_AUTH_RETRY, Phase, PlanStore, SUMMARY_SYSTEM_PROMPT,
    Subagent, SubagentEnd, SubagentState, ToolSettings, Turn, UsageLog, UserMeta, Waiting,
    history_from_json, history_to_json, subagents_from_json, subagents_to_json, turns_from_json,
    turns_to_json,
};
use super::markdown::{Block, Ink};
use super::agent::HostCard;
use crate::plugin::RemoteHost;
use super::judge;
use super::permissions::{GROUP_KEY_PREFIX, METHOD_KEY_PREFIX, Permissions, setting_key};
use super::protocol::{
    CONVERSATIONS_PER_HOST_MAX, DATA_VERSION, DEFAULT_CHAT_TITLE, DEFAULT_MAX_SUBAGENTS,
    ImagePart, MAX_ATTACHMENT_BYTES, MAX_ATTACHMENT_CHARS, MAX_ATTACHMENTS, MAX_IMAGE_BYTES,
    MAX_IMAGES, Protocol, ProviderConfig, SAFE_RULES, SETTING_AUTO_COMPACT,
    SETTING_DEFAULT_ALLOW_RULES, SETTING_DEFAULT_DENY_RULES, SETTING_GLOBAL_PROMPT,
    SETTING_HOST_ALLOW_RULES, SETTING_HOST_DENY_RULES, SETTING_HOST_JUDGE, SETTING_HOST_PROMPT,
    SETTING_HOST_RAG_FOLDER, SETTING_REACH_ALLOW, SETTING_REACH_DENY, SETTING_MAX_SUBAGENTS, SETTING_MODEL_CONTEXTS, SETTING_RAG_FOLDER,
    SETTING_RAG_MODEL, SETTING_RAG_PROVIDER, SETTING_WEB_SEARCH_KEY,
    SETTING_WEB_SEARCH_PROVIDER, TITLE_MAX_CHARS, image_media_type,
};
use super::providers::{CompletionRequest, EmbedConfig, complete_blocking, provider_models};
use super::rules::ApprovalScope;
use super::scopes::{self, Loaded};
use super::settings_ui::{PROVIDERS_KEY, provider_secret_field};
use super::tools;
use wassh_ui::to_color32;
use crate::plugin::{ChatTerminal, Plugin, PluginContext, SessionAccess};
use crate::{PluginId, PluginManifest};

/// Key the conversation is stored under.
const CONVERSATION_KEY: &str = "conversation";
/// Key the host's environment map is stored under.
const MAP_KEY: &str = "envMap";
/// Key the host's ports and services are stored under.
const SYSTEM_KEY: &str = "envSystem";
/// Settings [`AiAgent::apply_settings`] derives the agent's rules and tools from, besides
/// the per-group and per-tool permission keys it reads through [`Permissions`].
const DERIVED_SETTINGS: &[&str] = &[
    SETTING_DEFAULT_ALLOW_RULES,
    SETTING_DEFAULT_DENY_RULES,
    SETTING_HOST_ALLOW_RULES,
    SETTING_HOST_DENY_RULES,
    SETTING_RAG_FOLDER,
    SETTING_RAG_PROVIDER,
    SETTING_RAG_MODEL,
    SETTING_HOST_RAG_FOLDER,
    SETTING_WEB_SEARCH_PROVIDER,
    SETTING_MAX_SUBAGENTS,
    SETTING_REACH_ALLOW,
    SETTING_REACH_DENY,
    SETTING_HOST_JUDGE,
];
/// Tokens a reply may use.
const MAX_TOKENS: u32 = 4096;
/// Characters a token is estimated at when sizing the conversation.
const CHARS_PER_TOKEN: usize = 4;
/// Tokens the system prompt and the tool schemas take out of the window, until a request has
/// been measured.
const PROMPT_OVERHEAD_TOKENS: usize = 4_000;
/// Context window of a model the settings do not name.
const DEFAULT_CONTEXT_WINDOW_TOKENS: usize = 128_000;
/// Tokens reserved for a compact summary response.
const SUMMARY_MAX_TOKENS: usize = 512;
/// Tokens reserved for summary instructions and estimation margin.
const SUMMARY_CONTEXT_RESERVE_TOKENS: usize = 256;
/// Room reserved for the rolling-summary labels.
const SUMMARY_CONTEXT_LABEL_CHARS: usize = 128;
/// Times a refused summary is halved before the failure is reported.
///
/// One split is the two-step fold: the first half is summarised, that summary goes in front
/// of the second half, and the answer covers both. A provider that refuses the whole part —
/// the chat is bigger than its real context, its window is set too high here — then still
/// finishes the fold instead of leaving the chat uncompacted. The depth is large because the
/// window this pane was told is sometimes several times the model's own; halving stops at
/// [`SUMMARY_SPLIT_MIN_CHARS`] and at any refusal that is not about size.
const SUMMARY_SPLIT_DEPTH: u8 = 8;
/// Smallest part worth asking about: below this a split only multiplies requests.
const SUMMARY_SPLIT_MIN_CHARS: usize = 1_000;
/// Messages that stay when the conversation is compacted.
const COMPACT_KEEP_MESSAGES: usize = 6;
/// Share of the model window (%) at which automatic compaction starts when the provider cache
/// is not keeping old context cheap.
const COMPACT_PRESSURE_SHARE: usize = 90;
/// Share of input tokens (%) from the provider's cache above which compaction waits for the
/// hard context limit instead of invalidating a useful cached prefix.
const COMPACT_DEFER_CACHE_SHARE: u32 = 50;
/// Where the compacted part of the conversation sits in the system prompt.
const COMPACTED_HEADING: &str = "Earlier conversation, compacted:";
/// Heading of the environment map's digest in the system prompt.
const MAP_HEADING: &str = "Environment map (query it with env_find, env_search and env_outline; \
refresh or extend it with env_scan):";

/// A system prompt in two parts: the standing instructions, and the state the chat is in.
///
/// A provider caches a prompt prefix, so the part that changes as the chat works is kept out
/// of `stable`: a new working directory, a loaded scope or a newer map then costs the cache
/// only what follows it, not the whole prompt.
pub struct Prompt {
    /// What does not change while the chat runs.
    pub stable: String,
    /// Directory, plan mode, loaded scopes, the script API, the map and compacted history.
    pub current: String,
}

impl Prompt {
    /// Both parts in the order they are sent.
    pub fn text(&self) -> String {
        if self.current.is_empty() {
            return self.stable.clone();
        }
        format!("{}\n\n{}", self.stable, self.current)
    }
}

/// What the mapping sub-agent is asked, with the root and the file budget filled in.
const MAP_TASK: &str = "\
Map the project rooted at {root} for the other chats on this host.

Work in this order:
1. Call env_overview with no arguments to see the tree the environment map already holds.
2. Choose the files that explain the most: entry points, build and configuration files, and the
   modules the rest of the tree depends on. Skip vendored, generated and lock files, and stay
   inside {root}.
3. Read the files you chose — load_scope first if the file tools are not loaded — and note what
   each one is for and what it imports, calls or feeds. Describe at most {files} of them.
4. Answer with one JSON object and nothing else. Never answer with prose and never ask a
   question: when the budget is spent, or you have nothing worth adding, answer with
   {\"files\": []} and nothing else.

The object has this shape:
{\"files\": [{\"path\": \"<absolute or root-relative path>\", \"summary\": \"<what the file is \
for, at most 40 words>\", \"connects\": [\"<path, module or service it imports, calls or \
feeds>\"]}]}";

/// What a mapping sub-agent is told when its answer carried no file list.
const MAP_REPAIR_TASK: &str = "\
Your answer did not carry the JSON object, so it was thrown away. Read the files you chose if you \
have not read them yet, then answer with one JSON object and nothing else — no prose, no \
questions. An empty list is a fine answer: {\"files\": []}";

/// Answers one mapping pass accepts before it gives up on the shape of them.
const MAP_ATTEMPTS: u8 = 2;
/// What the transcript says when a mapping pass answered without describing anything.
const MAP_EMPTY_NOTICE: &str = "The mapping pass described no files.";
/// What the transcript says while it asks the model for the object again.
const MAP_RETRY_NOTICE: &str = "The mapping answer had no file list; asking again.";

/// Name the chat list gives the mapping sub-agent.
const MAP_SUBAGENT_TITLE: &str = "map the project";
/// What the transcript says when a mapping pass lands.
const MAP_READY_NOTICE: &str = "Map ready: {described} files described under {root}.";
/// Call labels the popup lists while a mapping pass runs.
const MAP_DETAIL_LINES: usize = 5;
/// Milliseconds in a second, for a mapping pass's elapsed time.
const MILLIS_PER_SECOND: u64 = 1_000;
/// Seconds in a minute, for the same.
const SECONDS_PER_MINUTE: u64 = 60;
/// Heading of the host's ports and services in the system prompt.
const SYSTEM_HEADING: &str = "Host setup (from env_system):";
/// Transcript note left where the conversation was compacted.
const COMPACTED_NOTICE: &str = "Earlier messages were compacted into a summary:";
/// Gap between the provider and model dropdowns under the composer.
const FOOTER_GAP: f32 = 6.0;/// Type size of the two dropdowns.
const FOOTER_TEXT_SIZE: f32 = 11.0;
/// The two modes the footer switches between.
const MODE_AGENT_LABEL: &str = "Agent";
/// The other mode's label.
const MODE_PLAN_LABEL: &str = "Plan";
/// What Plan mode means, on the mode control.
const MODE_TO_AGENT_HINT: &str = "Plan mode: every tool only reads. Click for Agent mode, where \
the agent may change files, run commands and act on the host.";
/// What Agent mode means, on the mode switch.
const MODE_TO_PLAN_HINT: &str = "Agent mode: the agent may change files, run commands and act \
on the host. Click for Plan mode, where it only reads.";
/// Room two dropdowns need before the mode and Compact buttons are drawn at all.
const MIN_SELECT_ROOM: f32 = 80.0;
/// Tooltip of the Compact button.
const COMPACT_HINT: &str = "Fold the older part of this chat into a summary now.";
/// Tooltip of the Compact button while Plan mode is on.
const COMPACT_PLAN_HINT: &str = "Compaction is off in Plan mode; switch to Agent mode to fold the chat.";
/// Caption of the Compact button.
const COMPACT_LABEL: &str = "Compact";
/// Caption of the button that opens the usage view.
const USAGE_LABEL: &str = "Usage";
/// Tooltip of the usage button.
const USAGE_HINT: &str = "What this chat's requests have cost: totals, what they carried, and \
one line per request.";
/// Tools the usage view lists by call count.
const USAGE_TOOL_ROWS: usize = 6;
/// Heading of the usage view.
const USAGE_TITLE: &str = "Token usage";
/// What the usage view says before the first answer arrives.
const USAGE_EMPTY: &str = "No requests yet. The numbers appear once the first answer arrives, and \
they keep counting as the chat goes on.";
/// Note under the usage totals when some numbers were read from characters.
const USAGE_ESTIMATED: &str = "Some entries were estimated from text: the provider did not report \
what the request cost.";
/// Note under the totals when the provider served part of the prompt from its cache.
const USAGE_CACHED: &str = "{n} of the input came from the provider's prompt cache.";
/// What the accumulated chart is, said once under its heading.
const USAGE_CHART_NOTE: &str = "Each band is what one part of the conversation has spent so far; \
the top of the chart is the whole chat's running total.";
/// Lines of the usage view that name one call.
const USAGE_CALLS_LISTED: usize = 24;
/// Height of the accumulated-tokens chart.
const USAGE_CHART_HEIGHT: f32 = 90.0;
/// Gap between two blocks of the usage view.
const USAGE_ROW_GAP: f32 = 6.0;
/// Gap between two cards or legend entries.
const USAGE_CARD_GAP: f32 = 14.0;
/// Type size of a usage total.
const USAGE_TOTAL_TEXT_SIZE: f32 = 18.0;
/// Width of a breakdown row's label.
const USAGE_LABEL_WIDTH: f32 = 150.0;
/// Room between a number and the end of its column.
const USAGE_VALUE_PAD: f32 = 8.0;
/// Shortest a breakdown bar may get before the pane is too narrow to read.
const USAGE_TRACK_MIN: f32 = 40.0;
/// Narrowest the usage view draws its rows at.
const USAGE_MIN_WIDTH: f32 = 220.0;
/// Room kept for the scroll bar, so no number is drawn under it or past the edge.
const USAGE_SCROLL_GUTTER: f32 = 14.0;
/// Breakdown rows that make up the input; the rest make up the output.
const USAGE_INPUT_ROWS: usize = 5;
/// Diameter of a legend dot and height of a breakdown bar.
const LEGEND_DOT_SIZE: f32 = 8.0;
/// Said when Compact is pressed while a run is in flight.
const COMPACT_BUSY: &str = "Stop the run before compacting the chat.";
/// Said when compaction is asked for in Plan mode.
const COMPACT_PLAN_MODE: &str = "Compaction is off in Plan mode; switch to Agent mode to compact the chat.";
/// The bar's caption while the older part of the chat is folded into a summary.
const COMPACTING_LABEL: &str = "Compacting the chat…";
/// The bar's caption while a summary is being written.
const SUMMARISING_LABEL: &str = "Summarising the chat…";
/// Said when there is nothing old enough to fold.
const COMPACT_EMPTY: &str = "Nothing to compact yet: the chat is as short as it gets.";
/// Said once, in the transcript, when a fold could not be written.
const COMPACT_FAILED_NOTICE: &str = "Compaction failed and this chat was left as it is. \
Automatic compaction stays off for it; Compact tries again by hand.";
/// Narrowest the composer text area gets.
const MIN_COMPOSER_WIDTH: f32 = 80.0;
/// Gap between two entries of the transcript.
const TURN_GAP: f32 = 8.0;
/// Share of the pane a chat message may take.
const MESSAGE_BUBBLE_SHARE: f32 = 0.92;
/// Lines a prompt bubble shows before its text scrolls.
const PROMPT_BUBBLE_ROWS: usize = 8;
/// Horizontal padding inside a chat bubble.
const BUBBLE_PADDING_X: i8 = 8;
/// Vertical padding inside a chat bubble.
const BUBBLE_PADDING_Y: i8 = 6;
/// Transparency of the context tags on the accent-filled user bubble.
const USER_BUBBLE_TAG_ALPHA: u8 = 200;
/// Lines the prompt editor opens with at least.
const EDITOR_MIN_ROWS: usize = 2;
/// Lines the prompt editor grows to before it starts scrolling.
const EDITOR_MAX_ROWS: usize = 10;
/// Keys the prompt editor answers to, under the field.
const EDITOR_HINT: &str = "Enter to send · Esc to cancel";
/// Why an earlier prompt cannot be edited just now.
const EDIT_WHILE_BUSY: &str = "Stop the current run before editing an earlier message.";
/// Share of a tool badge's colour mixed into its pill.
const BADGE_TINT: f32 = 0.25;
/// Characters kept from one tool's output.
const TOOL_OUTPUT_MAX_CHARS: usize = 4_000;
/// How often a conversation that is still moving is written down.
///
/// A reply in flight is a draft: writing it every frame would serialise and save the entire
/// chat sixty times a second, and writing it every few seconds costs a crash at most the last
/// few words of an unfinished answer.
const SAVE_INTERVAL_MS: u64 = 8_000;
/// Milliseconds between frames while a reply is arriving.
const STREAM_FRAME_MS: u64 = 33;
/// Badge on a `run_script` card.
const SCRIPT_BADGE: &str = "Script";
/// How many tool tags a script card names before it counts the rest.
const SCRIPT_TAGS_MAX: usize = 3;
/// Button that lets every later script in the session run past its default budget.
const EXTENSION_ALWAYS_LABEL: &str = "Always allow this session";
/// Collapsing header of the program on the card that asks for a longer run.
const EXTENSION_SCRIPT_ID: &str = "ai-extension-script";
/// Narrowest card that has room for the tags beside the count and the outcome.
const SCRIPT_TAGS_MIN_WIDTH: f32 = 320.0;
/// Header of the program in a script card.
const SCRIPT_CODE_LABEL: &str = "JavaScript";
/// Header of what the script returned.
const SCRIPT_RESULT_LABEL: &str = "Result";
/// Header of what the script logged.
const SCRIPT_CONSOLE_LABEL: &str = "Console";
/// Marks a call the script made that worked.
const SCRIPT_OK_MARK: &str = "✓";
/// Marks a call the script made that failed.
const SCRIPT_FAILED_MARK: &str = "✕";
/// Marks a call the script made that has not answered yet.
const SCRIPT_PENDING_MARK: &str = "…";
/// Size of the program, the calls and the result in a script card.
const SCRIPT_TEXT_SIZE: f32 = 10.5;
/// Widest the output text gets before it has to shrink for its copy button.
const MIN_OUTPUT_WIDTH: f32 = 60.0;
/// What a card with nothing to show says instead of an empty box.
const NO_OUTPUT: &str = "(no output)";
/// Prompt marker the shell tools put in front of the command they ran.
const COMMAND_PROMPT: &str = "$ ";
/// Marker a Local-PC command adds in front of that prompt.
const LOCAL_COMMAND_PREFIX: &str = "local ";
/// Characters shown from a queued message.
const QUEUE_PREVIEW_MAX_CHARS: usize = 120;
const QUESTION_INDEX_OFFSET: usize = 1;
/// Most a prompt card grows to, its own controls included.
const PROMPT_CARD_MAX_HEIGHT: f32 = 480.0;
/// Smallest a capped prompt card gets.
const PROMPT_CARD_MIN_HEIGHT: f32 = 260.0;
/// Share of the pane a prompt card may take.
const PROMPT_CARD_SHARE: f32 = 0.60;
/// Gap between a card's scrolling body and its fixed controls.
const PROMPT_CARD_GAP: f32 = 8.0;
/// Narrowest an answer field in a prompt card may get.
const MIN_ANSWER_WIDTH: f32 = 80.0;
/// Characters of a command kept in a prompt card.
const PROMPT_COMMAND_MAX_CHARS: usize = 400;
/// Characters of a command kept in an "always allow" button's label.
const SCOPE_LABEL_MAX_CHARS: usize = 56;
/// Caption of the button that opens the list of loaded tools.
const TOOLS_LABEL: &str = "Tools";
/// Tooltip of the tools button.
const TOOLS_HINT: &str = "Tools this chat keeps on the turn. Everything else the host allows is \
callable from inside run_script.";
/// Heading of the loaded-tools popup.
const TOOLS_TITLE: &str = "Loaded tools";
/// What the loaded-tools popup says when the root's own tools are all there is.
const TOOLS_EMPTY: &str = "Nothing beyond the root's own tools. The model searches for the rest; \
a tool it loads shows up here until the conversation stops using it.";
/// Width of the loaded-tools popup.
const TOOLS_POPUP_WIDTH: f32 = 280.0;
/// Padding inside that popup.
const TOOLS_POPUP_PADDING: i8 = 10;
/// Gap between the popup's lines.
const SCOPE_POPUP_GAP: f32 = 6.0;
/// Heading of the popup that lists the chat's sub-agents.
const SUBAGENTS_TITLE: &str = "Sub-agents";
/// Tooltip of the chat's sub-agents button.
const SUBAGENTS_HINT: &str = "Sub-agents this chat started. Open one to read what it did.";
/// Padding inside a prompt card.
const PROMPT_CARD_PADDING: i8 = 10;
/// Side the button that leaves a chat for the list is drawn at.
const BACK_BUTTON_SIZE: f32 = 26.0;
/// Half the arrow's shaft, from the centre of its button.
const BACK_ARROW_SHAFT: f32 = 7.5;
/// Length of each side of the arrow's head.
const BACK_ARROW_HEAD: f32 = 4.5;
/// Thickness of the arrow.
const BACK_ARROW_WIDTH: f32 = 1.8;
/// Heading of the chat list.
const CHAT_LIST_HEADING: &str = "Chats";
/// A row's way into renaming its chat.
const CHAT_RENAME_LABEL: &str = "Rename";
/// What the title field says while it is empty.
const CHAT_TITLE_HINT: &str = "Chat title";
/// Label of the header button that leaves the open chat and starts an empty one.
const NEW_CHAT_LABEL: &str = "New chat";
/// What the chat list says when there is nothing to reopen.
const CHAT_LIST_EMPTY: &str = "No previous chats yet.";
/// What the pane says while a sub-agent's transcript is on screen.
const SUBAGENT_VIEW_NOTICE: &str = "Read-only: this sub-agent works on its own. Answers it needs are asked here; Back returns to the chat.";
/// Type size of a chat's name in the list and of the open chat's title.
const CHAT_TITLE_TEXT_SIZE: f32 = 12.0;
/// Side padding inside a chat list row.
const CHAT_ROW_PADDING: f32 = 10.0;
/// System instruction for the short title generated from the first prompt.
const CHAT_TITLE_SYSTEM_PROMPT: &str =
    "Create a short digest title for the user's prompt. Reply with 3 to 8 words only. \
No quotes, punctuation, prefix, or explanation.";

/// How long one dot of the animated "Thinking…" stays on.
const THINKING_DOT_MS: u64 = 400;
/// Dots cycled while the model has not answered yet.
const THINKING_DOT_COUNT: usize = 3;
/// Caption of the file-attach button.
const ATTACH_GLYPH: &str = "📎";
const CLIPBOARD_IMAGE_NAME: &str = "Clipboard image.png";
/// Bound the raw pixels buffered before PNG encoding.
const MAX_CLIPBOARD_IMAGE_PIXELS: usize = 16 * 1024 * 1024;
/// Caption of the terminal-context toggle.
///
/// ASCII on purpose: the bundled fonts have no glyph for a symbol like "⌁", so it drew as
/// an empty box next to the paperclip.
const TERMINAL_ATTACH_GLYPH: &str = ">_";
/// Characters of terminal output attached to a message as context.
const TERMINAL_CONTEXT_CHARS: usize = 6_000;
/// Heading of that block in the outgoing message.
const TERMINAL_CONTEXT_MARKER: &str = "[Recent terminal output]";
/// Text used when the terminal has shown nothing yet.
const TERMINAL_CONTEXT_EMPTY: &str = "[No terminal output captured yet.]";
/// A slash command the composer understands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlashCommand {
    /// Word without the slash.
    pub name: &'static str,
    /// How it is spelled in the list.
    pub label: &'static str,
    /// One-line explanation.
    pub description: &'static str,
}

/// Slash command for compacting the conversation.
const COMPACT_COMMAND: SlashCommand = SlashCommand {
    name: "compact",
    label: "/compact",
    description: "Fold the older part of this chat into a summary",
};

/// The command that puts the chat back in Plan mode.
const PLAN_COMMAND: SlashCommand = SlashCommand {
    name: "plan",
    label: "/plan",
    description: "Plan mode: the agent can only read, and proposes instead of changing",
};

/// The command that puts the chat back in Agent mode.
const AGENT_COMMAND: SlashCommand = SlashCommand {
    name: "agent",
    label: "/agent",
    description: "Agent mode: the agent may change files, run commands and act on the host",
};

/// The commands the reference offers.
pub const SLASH_COMMANDS: &[SlashCommand] = &[
    SlashCommand {
        name: "summary",
        label: "/summary",
        description: "Summarize this chat into context for a new chat",
    },
    SlashCommand {
        name: "context",
        label: "/context",
        description: "Same as /summary — carry-over context for a new chat",
    },
    SlashCommand {
        name: "new",
        label: "/new",
        description: "Start a new chat",
    },
    COMPACT_COMMAND,
    PLAN_COMMAND,
    AGENT_COMMAND,
    SlashCommand {
        name: "transfer",
        label: "/transfer",
        description: "Summarize this chat, start a new chat, and put the summary there",
    },
];

/// What a composer message means when it starts with a slash.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlashInput {
    /// Lowercase text typed after the slash.
    pub prefix: String,
    /// Commands whose name starts with `prefix`.
    pub matches: Vec<SlashCommand>,
    /// The command `prefix` spells out exactly.
    pub exact: Option<SlashCommand>,
}

/// Interpret composer text as a command, or `None` for an ordinary message.
pub fn parse_slash_input(raw: &str) -> Option<SlashInput> {
    let text = raw.trim();
    let prefix = text.strip_prefix('/')?.to_lowercase();
    if prefix.chars().any(char::is_whitespace) {
        return None;
    }
    let matches: Vec<SlashCommand> = SLASH_COMMANDS
        .iter()
        .copied()
        .filter(|command| command.name.starts_with(&prefix))
        .collect();
    let exact = SLASH_COMMANDS
        .iter()
        .copied()
        .find(|command| command.name == prefix);
    Some(SlashInput {
        prefix,
        matches,
        exact,
    })
}

/// One file or clipboard image the user attached to the next message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attachment {
    /// Path on this machine, or the name of a clipboard image.
    pub path: String,
    /// Its text, empty when the file is an image.
    pub text: String,
    /// The image, when the file is one the model can be shown.
    pub image: Option<ImagePart>,
}

impl Attachment {
    /// Name shown on the chip.
    fn name(&self) -> &str {
        self.path.rsplit(['/', '\\']).next().unwrap_or(&self.path)
    }
}

/// What a summary worker is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SummaryMode {
    /// Show the summary here.
    Summary,
    /// Show it, then start a new chat carrying it.
    Transfer,
    /// Fold the conversation up to a point into it, and keep going in this chat.
    Compact,
}

/// A model-list fetch running on its own thread: the provider index and the worker.
type ModelFetch = (usize, Receiver<Result<Vec<String>, String>>);

/// A summary running on its own thread: what it is for, the history range it folds,
/// and the worker.
type SummaryJob = (SummaryMode, CompactSpan, Receiver<Result<String, String>>);

/// A digest of a chat's first prompt being written by the model.
type TitleJob = Receiver<Result<String, String>>;

/// A previous conversation, kept so the user can go back to it.
#[derive(Default)]
pub struct StoredChat {
    /// Digest of its first prompt, written by the model.
    pub title: String,
    /// When it was started, so the list keeps creation order however often a chat is
    /// reopened.
    pub created: u64,
    /// First prompt still waiting for a run to finish before its digest is asked for.
    title_prompt: Option<String>,
    /// Digest being written for this chat.
    title_job: Option<TitleJob>,
    /// The conversation, including any running reply and pending tools.
    agent: Agent,
    queued: Vec<Queued>,
    /// Model it used.
    pub model: String,
    /// Provider id it used.
    pub provider: String,
    terminal: ChatConnection,
    summary: Option<SummaryJob>,
    compact_auto: bool,
    compact_failed: bool,
    map_rebuild: bool,
    map_deep_wanted: bool,
    map_deep: Option<MapRun>,
    map_pass_after_scan: bool,
    scratch_used: bool,
    error: Option<String>,
}

#[derive(Clone, Default)]
enum ChatConnection {
    #[default]
    Unopened,
    Shared,
    Private(std::rc::Rc<std::cell::RefCell<Box<dyn ChatTerminal>>>),
    Unavailable,
}

/// Chats shared by the AI panels on one host.
///
/// Each panel keeps its own open chat and draft, while every chat a panel files or updates
/// is published here so another panel on the same host lists and opens it.
#[derive(Default)]
pub struct SharedChats {
    records: std::collections::BTreeMap<u64, SharedRecord>,
    removed: std::collections::BTreeMap<u64, u64>,
    next_rev: u64,
    seeded: bool,
    /// Plans saved for this host, shared by its chats.
    pub plans: std::rc::Rc<std::cell::RefCell<PlanStore>>,
}

struct SharedRecord {
    chat: Value,
    rev: u64,
}

impl SharedChats {
    /// Seed the store from the conversation a host already had stored.
    fn ensure_seeded(&mut self, stored: Option<&Value>) {
        if self.seeded {
            return;
        }
        self.seeded = true;
        let Some(stored) = stored else {
            return;
        };
        self.plans.borrow_mut().seed(stored.get("plans"));
        if let Some(chats) = stored.get("chats").and_then(Value::as_array) {
            for (index, chat) in chats.iter().enumerate() {
                let created = chat["created"].as_u64().unwrap_or(index as u64 + 1);
                if created == 0 {
                    continue;
                }
                let mut chat = chat.clone();
                if let Some(map) = chat.as_object_mut() {
                    map.insert("created".to_owned(), json!(created));
                }
                self.upsert(created, chat);
            }
        }
        let created = stored["created"].as_u64().unwrap_or(0);
        let has_turns = stored["turns"].as_array().is_some_and(|turns| !turns.is_empty());
        if created != 0 && has_turns {
            self.upsert(created, chat_record_from_conversation(stored));
        }
    }

    fn upsert(&mut self, id: u64, chat: Value) -> u64 {
        self.next_rev += 1;
        let rev = self.next_rev;
        self.removed.remove(&id);
        self.records.insert(id, SharedRecord { chat, rev });
        rev
    }

    fn remove(&mut self, id: u64) -> u64 {
        let had = self.records.remove(&id).is_some();
        if had || !self.removed.contains_key(&id) {
            self.next_rev += 1;
            self.removed.insert(id, self.next_rev);
            self.next_rev
        } else {
            self.removed.get(&id).copied().unwrap_or(self.next_rev)
        }
    }

    fn record(&self, id: u64) -> Option<&SharedRecord> {
        self.records.get(&id)
    }
}

/// The chat record for a stored conversation, without its conversation-only fields.
fn chat_record_from_conversation(stored: &Value) -> Value {
    let mut chat = stored.clone();
    if let Some(map) = chat.as_object_mut() {
        map.remove("version");
        map.remove("chats");
    }
    chat
}

/// A message typed while a run was in flight.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Queued {
    /// The prompt as typed, put back in the composer by "Edit".
    text: String,
    /// The message as it will be sent, with attachments and terminal context folded in.
    message: String,
    /// What travels with it, for the tags on its bubble.
    meta: UserMeta,
    /// Images the message carries.
    images: Vec<ImagePart>,
}

/// One turn's Markdown, with the fingerprint of the text it was parsed from.
///
/// Markdown parsing splits every line into styled runs and allocates for each of them, so
/// the result is kept in step with the transcript rather than rebuilt every frame. The laid
/// out text is kept beside it for the same reason.
#[derive(Default)]
struct ParsedTurn {
    fingerprint: u64,
    blocks: Vec<Block>,
    laid: super::markdown::Laid,
}

/// What the user did with the sudo card.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SudoAnswer {
    /// Run the command with the password they typed.
    Run,
    /// Leave the command unrun.
    Cancel,
}

/// What the user did with the git credentials card.
enum GitAuthAnswer {
    /// Run the command with the username and password they typed.
    Submit(String, String),
    /// Leave the command unrun.
    Cancel,
}

/// One call's numbers, summed for the usage totals and drawn as one point of its chart.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct UsageCall {
    /// Requests counted.
    requests: u32,
    /// Tokens the requests carried.
    input: u32,
    /// Tokens the model wrote.
    output: u32,
    /// Part of `input` the system prompt took.
    system: u32,
    /// Part of `input` tool definitions took.
    tools: u32,
    /// Part of `input` the user's prompts took.
    user: u32,
    /// Part of `input` earlier answers took.
    assistant: u32,
    /// Part of `input` tool results took.
    tool_results: u32,
    /// Part of `output` answer text took.
    text: u32,
    /// Part of `output` tool-call arguments took.
    calls_args: u32,
    /// Part of `input` the provider served from its cache.
    cached: u32,
    /// Entries that were estimated rather than counted.
    estimated: u32,
}

impl UsageCall {
    /// The numbers of one recorded call.
    fn of(call: &super::agent::CallUsage) -> Self {
        Self {
            requests: 1,
            input: call.input,
            output: call.output,
            system: call.parts.system,
            tools: call.parts.tools,
            user: call.parts.user,
            assistant: call.parts.assistant,
            tool_results: call.parts.tool_results,
            text: call.text,
            calls_args: call.calls,
            cached: call.cached,
            estimated: u32::from(call.estimated),
        }
    }

    /// Add another call's numbers to these.
    fn add(&mut self, other: &Self) {
        self.requests += other.requests;
        self.input += other.input;
        self.output += other.output;
        self.system += other.system;
        self.tools += other.tools;
        self.user += other.user;
        self.assistant += other.assistant;
        self.tool_results += other.tool_results;
        self.text += other.text;
        self.calls_args += other.calls_args;
        self.cached += other.cached;
        self.estimated += other.estimated;
    }
}

/// Every request one chat was billed for, its sub-agents' included, oldest first.
fn usage_calls(usage: &UsageLog, subagents: &[Subagent]) -> Vec<(u64, UsageCall, Option<String>)> {
    let mut calls: Vec<(u64, UsageCall, Option<String>)> = Vec::new();
    for call in &usage.calls {
        calls.push((call.at, UsageCall::of(call), None));
    }
    for sub in subagents {
        for call in &sub.agent.usage.calls {
            calls.push((call.at, UsageCall::of(call), Some(sub.title.clone())));
        }
    }
    calls.sort_by_key(|(at, _, _)| *at);
    calls
}

/// One series of the usage chart: a value from every call, oldest first.
fn series_values(
    calls: &[(u64, UsageCall, Option<String>)],
    pick: impl Fn(&UsageCall) -> u32,
) -> Vec<f32> {
    calls.iter().map(|(_, call, _)| pick(call) as f32).collect()
}

/// One part of a total, and the share of it the part took.
struct Share<'a> {
    /// What the part is called.
    label: &'a str,
    /// What it took.
    value: u32,
    /// What it is a part of: the input for input parts, the output for output parts.
    total: u32,
    /// Colour its bar takes.
    colour: wassh_core::Rgba,
}

/// The geometry every share row takes, so all the bars are one length and no number is drawn
/// past the edge of the pane.
struct ShareLayout {
    /// Width of the bar track, identical on every row.
    track: f32,
    /// Width of the number column, sized to the widest number drawn.
    value: f32,
}

impl ShareLayout {
    /// The layout of rows drawn `available` points wide, from the widest number among them.
    fn of(ui: &Ui, available: f32, widest: f32) -> Self {
        let value = widest + USAGE_VALUE_PAD;
        let gaps = 2.0 * ui.spacing().item_spacing.x;
        let track = (available - USAGE_LABEL_WIDTH - value - gaps).max(USAGE_TRACK_MIN);
        Self { track, value }
    }
}

impl Share<'_> {
    /// The part of `total` the part took, from 0 to 1.
    fn share(&self) -> f32 {
        if self.total == 0 {
            0.0
        } else {
            self.value as f32 / self.total as f32
        }
    }

    /// What the number column says: the count and the share.
    fn text(&self) -> String {
        format!(
            "{}  {:.0}%",
            compact_tokens(self.value),
            self.share() * 100.0
        )
    }

    /// Draw the row: its name, its bar on the shared track, and its number in its column.
    fn show(
        &self,
        ui: &mut Ui,
        palette: &wassh_core::Palette,
        muted: egui::Color32,
        layout: &ShareLayout,
    ) {
        ui.horizontal(|ui| {
            ui.add_sized(
                egui::Vec2::new(USAGE_LABEL_WIDTH, ui.spacing().interact_size.y),
                egui::Label::new(
                    egui::RichText::new(self.label)
                        .size(FOOTER_TEXT_SIZE)
                        .color(muted),
                )
                .truncate(),
            );
            let (bar, _) = ui.allocate_exact_size(
                egui::Vec2::new(layout.track, LEGEND_DOT_SIZE),
                egui::Sense::hover(),
            );
            ui.painter()
                .rect_filled(bar, 2.0, to_color32(palette.bg_input));
            let mut filled = bar;
            filled.set_width(bar.width() * self.share());
            ui.painter().rect_filled(filled, 2.0, to_color32(self.colour));
            ui.add_sized(
                egui::Vec2::new(layout.value, ui.spacing().interact_size.y),
                egui::Label::new(
                    egui::RichText::new(self.text())
                        .size(FOOTER_TEXT_SIZE)
                        .color(muted),
                )
                .truncate(),
            );
        });
    }
}

/// A token count with thousands shortened, for the stats cards.
fn compact_tokens(count: u32) -> String {
    if count >= 10_000 {
        format!("{:.1}k", count as f32 / 1_000.0)
    } else {
        count.to_string()
    }
}

/// The AI agent pane.
pub struct AiAgent {
    /// Conversation and tool loop.
    agent: Agent,
    terminal: ChatConnection,
    /// Conversations set aside by "New chat", newest last.
    chats: Vec<StoredChat>,
    /// Providers the user can chat through.
    providers: Vec<ProviderConfig>,
    /// Index into [`AiAgent::providers`].
    provider: usize,
    /// Model used for the next message.
    model: String,
    /// API keys per provider id.
    keys: std::collections::BTreeMap<String, String>,
    /// What the user is typing.
    draft: String,
    /// Stable identity so conditional prompt cards cannot unset composer focus.
    composer_id: egui::Id,
    /// Messages typed while a run was in flight, sent one at a time as it ends.
    queued: Vec<Queued>,
    /// Files attached to the next message.
    attachments: Vec<Attachment>,
    /// Whether the next message carries the recent terminal output.
    attach_terminal: bool,
    /// A file picker running on its own thread.
    picking: Option<Receiver<Vec<String>>>,
    /// A provider's model list being fetched: its index and the worker.
    fetch: Option<ModelFetch>,
    /// Providers whose model list was already refreshed in this pane.
    refreshed: std::collections::BTreeSet<String>,
    /// App-wide settings this pane changed, handed to the host after drawing.
    app_writes: Vec<(String, Value)>,
    /// A summary running on its own thread, with the history index it folds up to.
    summary: Option<SummaryJob>,
    /// Whether that fold is the automatic one, which may not be asked for twice.
    compact_auto: bool,
    /// A fold that could not be written, so this chat is left alone until the user folds it
    /// by hand. Automatic compaction would otherwise ask again on every frame, fail again and
    /// say so again.
    compact_failed: bool,
    /// A digest of the first prompt being written by the model.
    title_job: Option<TitleJob>,
    /// First prompt waiting for the main run to finish before its digest is asked for.
    title_prompt: Option<String>,
    /// The model's digest of the chat, once it arrived.
    generated_title: Option<String>,
    /// When the live chat was started, carried into the list when it is filed.
    created: u64,
    /// Each turn's Markdown, parsed once so a frame does not parse the whole transcript.
    parsed: Vec<ParsedTurn>,
    /// The same for the sub-agent transcript on screen, which is read-only.
    parsed_sub: Vec<ParsedTurn>,
    /// The question composer, while `ask_user` waits.
    questions: QuestionWizard,
    /// The prompt opened for editing in the transcript, if any.
    editing: Option<MessageEdit>,
    /// The chat title being edited, and which chat it names.
    renaming: Option<Rename>,
    /// The password being typed into the sudo card.
    sudo: String,
    /// The sudo command whose card took the keyboard, so a field that lost focus is not
    /// pulled back to it.
    sudo_focused: Option<String>,
    /// The username being typed into the git credentials card.
    git_username: String,
    /// The password being typed into the git credentials card.
    git_password: String,
    /// The git command whose credentials card took the keyboard, so its fields focus once.
    git_focused: Option<String>,
    /// Whether the window had the keyboard last frame, so losing it and getting it back can
    /// hand a prompt card its field again.
    window_focused: bool,
    /// Password typed for the host whose connection is being opened.
    host_password: String,
    /// The host whose password card took the keyboard.
    host_focused: Option<String>,
    /// Whether the stored conversation has been read back.
    loaded: bool,
    /// Caption and health for the pane header.
    caption: (String, HeaderHealth),
    /// What the caption was built from: running, summarising, session state and sub-agents.
    caption_for: Option<(bool, bool, SessionStatus, usize, bool)>,
    /// Last problem reported to the user.
    error: Option<String>,
    /// Problems raised in one frame, forwarded to the host as toasts.
    toasts: Vec<(ToastKind, String)>,
    /// Provider list and keys [`AiAgent::sync_providers`] last derived its state from.
    synced_providers: Option<Value>,
    synced_secrets: std::collections::BTreeMap<String, String>,
    /// Setting values [`AiAgent::apply_settings`] last derived the agent's rules from;
    /// `None` until it has run once.
    applied: Option<serde_json::Map<String, Value>>,
    /// Search key the agent's tools were last given.
    applied_web_key: Option<String>,
    /// Which chats the list shows its sub-agents for, by the chat's start stamp.
    ///
    /// Collapsed by default: a chat with sub-agents says how many there are and lists them
    /// only when the user clicks it.
    expanded_chats: std::collections::BTreeSet<u64>,
    /// Tool card whose copy button confirmed: which card, which button, and when.
    copied: Option<(usize, CopyTarget, u64)>,
    /// The scope popup a tag click opened, if any.
    tools_popup: Option<ToolsPopup>,
    /// The sub-agents popup the chat's count opened, anchored to its button.
    subagents_popup: Option<egui::Rect>,
    /// Map revision the host's plugin data holds, so a change is written once.
    map_saved: u64,
    /// System-facts revision the host's plugin data holds.
    system_saved: u64,
    /// Fingerprint of the conversation the host's plugin data holds.
    conversation_saved: Option<u64>,
    /// When the conversation was last written, so a stream is not saved every frame.
    conversation_saved_at: u64,
    /// Whether the conversation was streaming when it was last written.
    conversation_saved_streaming: bool,
    /// The chats set aside, as JSON, and the stamp it was built from.
    chats_json: Option<(u64, Value)>,
    /// Revision of each shared chat this panel last synced with, by chat start stamp.
    shared_revs: std::collections::BTreeMap<u64, u64>,
    /// Fingerprint of each chat as this panel last published or pulled it.
    shared_stamps: std::collections::BTreeMap<u64, u64>,
    /// Chats this panel dropped that the shared list still holds.
    shared_removals: std::collections::BTreeSet<u64>,
    /// Revision of the shared chat list last seen, so a change is written to the pane data.
    shared_revision: u64,
    /// Set by the popup: rebuild the map on the next frame.
    map_rebuild: bool,
    /// Set by the popup: have the files of the map described by the model.
    map_deep_wanted: bool,
    /// The mapping pass running for this pane, until its answer lands.
    map_deep: Option<MapRun>,
    /// Set while a pass waits for the walk in front of it to finish.
    map_pass_after_scan: bool,
    /// Set by the popup: show what the mapping pass is doing, call by call.
    map_more: bool,
    /// Which of the pane's two views is drawn.
    view: ChatView,
    /// Set while a run owns the scratch directory its commands write to.
    scratch_used: bool,
}

/// A mapping pass running on a sub-agent.
struct MapRun {
    /// Its index in [`Agent::subagents`].
    subagent: usize,
    /// The tree it is mapping.
    root: String,
    /// When it started, for the popup's elapsed time.
    started: u64,
    /// Answers this pass has taken, so a shapeless one is asked again once.
    attempts: u8,
}

/// The popup the tools button opens.
struct ToolsPopup {
    /// The button it came from, so it sits under it and a press on it does not close the popup
    /// it just opened.
    anchor: egui::Rect,
}

/// Which of the pane's views is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChatView {
    /// The chat list, with the composer that starts a new chat.
    List,
    /// The conversation itself.
    Chat,
    /// One sub-agent's transcript, read-only.
    Subagent(usize),
    /// What a chat's requests cost, read-only: the open chat's, or a chat from the list.
    Stats(Option<usize>),
}

/// Which conversation the transcript draws.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TranscriptSource {
    /// The open chat.
    Main,
    /// One of its sub-agents.
    Subagent(usize),
}

impl Default for AiAgent {
    fn default() -> Self {
        Self {
            agent: Agent::new(),
            terminal: ChatConnection::default(),
            chats: Vec::new(),
            providers: Vec::new(),
            provider: 0,
            model: String::new(),
            keys: std::collections::BTreeMap::new(),
            draft: String::new(),
            composer_id: egui::Id::unique("ai-agent-composer"),
            queued: Vec::new(),
            attachments: Vec::new(),
            attach_terminal: false,
            picking: None,
            fetch: None,
            refreshed: std::collections::BTreeSet::new(),
            app_writes: Vec::new(),
            summary: None,
            compact_auto: false,
            compact_failed: false,
            title_job: None,
            title_prompt: None,
            generated_title: None,
            created: 0,
            parsed: Vec::new(),
            parsed_sub: Vec::new(),
            questions: QuestionWizard::default(),
            editing: None,
            renaming: None,
            sudo: String::new(),
            sudo_focused: None,
            git_username: String::new(),
            git_password: String::new(),
            git_focused: None,
            window_focused: false,
            host_password: String::new(),
            host_focused: None,
            loaded: false,
            caption: (String::new(), HeaderHealth::Ok),
            caption_for: None,
            error: None,
            toasts: Vec::new(),
            synced_providers: None,
            synced_secrets: std::collections::BTreeMap::new(),
            applied: None,
            applied_web_key: None,
            copied: None,
            tools_popup: None,
            subagents_popup: None,
            expanded_chats: std::collections::BTreeSet::new(),
            map_saved: 0,
            system_saved: 0,
            conversation_saved: None,
            conversation_saved_at: 0,
            conversation_saved_streaming: false,
            chats_json: None,
            shared_revs: std::collections::BTreeMap::new(),
            shared_stamps: std::collections::BTreeMap::new(),
            shared_removals: std::collections::BTreeSet::new(),
            shared_revision: 0,
            map_rebuild: false,
            map_deep_wanted: false,
            map_deep: None,
            map_pass_after_scan: false,
            map_more: false,
            view: ChatView::List,
            scratch_used: false,
        }
    }
}

/// Whether `key` is a setting the agent's rules and tools are derived from.
fn derived_setting(key: &str) -> bool {
    DERIVED_SETTINGS.contains(&key)
        || key.starts_with(GROUP_KEY_PREFIX)
        || key.starts_with(METHOD_KEY_PREFIX)
}

/// Whether `name` is a tool that reads, searches or changes files on the connected host.
///
/// The `dev_*` tools are the richer set; the `remote_fs_*` ones cover what they do not,
/// such as deleting.
fn is_host_file_tool(name: &str) -> bool {
    name.starts_with("dev_") || name.starts_with("remote_fs_")
}

/// Whether `name` is a tool that works on the files of this computer.
fn is_local_file_tool(name: &str) -> bool {
    name.starts_with("local_fs_")
}

/// Read a settings value as trimmed text.
fn setting_text(settings: &serde_json::Map<String, Value>, key: &str) -> String {
    settings
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_owned()
}

/// How many tokens `model` can take, from the settings rows, else the default.
fn context_window(settings: &serde_json::Map<String, Value>, model: &str) -> usize {
    let model = model.trim().to_lowercase();
    let rows = settings.get(SETTING_MODEL_CONTEXTS).and_then(Value::as_array);
    for row in rows.into_iter().flatten() {
        let name = row
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_lowercase();
        let tokens = row.get("tokens").and_then(Value::as_i64).unwrap_or_default();
        if name.is_empty() || tokens <= 0 {
            continue;
        }
        if model.starts_with(&name) {
            return tokens as usize;
        }
    }
    DEFAULT_CONTEXT_WINDOW_TOKENS
}

/// Source text per compact-summary request, leaving room for the previous summary and reply.
fn compact_summary_chunk_chars(window: usize) -> Option<usize> {
    let chars = window
        .checked_sub(SUMMARY_MAX_TOKENS * 2 + SUMMARY_CONTEXT_RESERVE_TOKENS)?
        .checked_mul(CHARS_PER_TOKEN)?
        .checked_sub(SUMMARY_CONTEXT_LABEL_CHARS)?;
    (chars > 0).then_some(chars)
}

/// Split transcript text at line boundaries where possible without exceeding the character cap.
fn summary_chunks(transcript: &str, max_chars: usize) -> Vec<&str> {
    let mut chunks = Vec::new();
    let mut remaining = transcript;
    while !remaining.is_empty() {
        let mut end = remaining
            .char_indices()
            .nth(max_chars)
            .map_or(remaining.len(), |(index, _)| index);
        if end < remaining.len()
            && let Some(line_end) = remaining[..end].rfind('\n')
            && line_end > 0
        {
            end = line_end + 1;
        }
        chunks.push(&remaining[..end]);
        remaining = &remaining[end..];
    }
    chunks
}

/// Halve `text`, at the character in the middle.
///
/// `None` when a half would be too small to be worth a request.
fn split_in_half(text: &str) -> Option<(&str, &str)> {
    let count = text.chars().count();
    if count < SUMMARY_SPLIT_MIN_CHARS * 2 {
        return None;
    }
    let index = text
        .char_indices()
        .nth(count / 2)
        .map_or(text.len(), |(index, _)| index);
    // Break at a line when one sits just behind the middle, so a half does not start in the
    // middle of a message.
    let index = match text[..index].rfind('\n') {
        Some(line) if index - line <= SUMMARY_CONTEXT_LABEL_CHARS => line + 1,
        _ => index,
    };
    Some((&text[..index], &text[index..]))
}

/// Whether a refusal is one a smaller request could pass.
///
/// Only a request the provider found too big is worth halving: an endpoint that is down, a
/// key that is wrong or a malformed request fails however small it is, and asking it in
/// pieces would only multiply the same error.
fn refusal_is_size(error: &str) -> bool {
    let lower = error.to_lowercase();
    [
        "context",
        "too long",
        "too large",
        "length",
        "exceed",
        "maximum",
        "413",
    ]
    .iter()
    .any(|word| lower.contains(word))
}

/// Fold `text` into `summary` (empty for the first part), in two steps when it is too big.
///
/// A size refusal is answered by summarising the first half, then handing that summary to the
/// second half, so the answer covers the whole part however small the model's real window is.
/// `splits` and [`SUMMARY_SPLIT_MIN_CHARS`] bound the halving, so a failure no split can fix
/// is reported instead of asked about again and again. `asked` counts the requests, so a
/// failure can say how many parts were tried.
fn fold_summary(
    provider: &ProviderConfig,
    key: &str,
    model: &str,
    summary: String,
    text: &str,
    splits: u8,
    asked: &mut usize,
) -> Result<String, String> {
    *asked += 1;
    match ask_summary(provider, key, model, &summary, text) {
        Ok(done) => Ok(done),
        Err(error) => {
            let smaller = (splits > 0 && refusal_is_size(&error))
                .then(|| split_in_half(text))
                .flatten();
            let Some((first, second)) = smaller else {
                return Err(error);
            };
            let summary = fold_summary(provider, key, model, summary, first, splits - 1, asked)?;
            fold_summary(provider, key, model, summary, second, splits - 1, asked)
        }
    }
}

/// One summary request: `text`, folded into what `summary` already holds.
fn ask_summary(
    provider: &ProviderConfig,
    key: &str,
    model: &str,
    summary: &str,
    text: &str,
) -> Result<String, String> {
    let content = if summary.is_empty() {
        text.to_owned()
    } else {
        format!("Previous summary:\n{summary}\n\nNew conversation:\n{text}")
    };
    let request = CompletionRequest {
        base_url: provider.base_url.clone(),
        api_key: key.to_owned(),
        protocol: provider.protocol,
        model: model.to_owned(),
        system: SUMMARY_SYSTEM_PROMPT.to_owned(),
        current: String::new(),
        messages: vec![super::protocol::ApiMessage::User {
            content,
            images: Vec::new(),
        }],
        tools: Vec::new(),
        max_tokens: SUMMARY_MAX_TOKENS as u32,
    };
    match complete_blocking(&request) {
        Ok(completion) if !completion.text.trim().is_empty() => Ok(completion.text.trim().to_owned()),
        Ok(_) => Err("The provider returned an empty summary.".to_owned()),
        Err(error) => Err(error),
    }
}

/// Read a settings value as a rule list: one pattern per line or array item.
fn setting_rules(settings: &serde_json::Map<String, Value>, key: &str) -> Option<Vec<String>> {    let lines: Vec<String> = match settings.get(key)? {
        Value::Array(items) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        Value::String(text) => text
            .lines()
            .map(|line| line.trim().to_owned())
            .filter(|line| !line.is_empty())
            .collect(),
        _ => return None,
    };
    Some(lines)
}

/// The request one conversation sends, from the provider and model the pane picked.
fn build_request(
    agent: &mut Agent,
    provider: &ProviderConfig,
    api_key: String,
    model: &str,
    settings: &serde_json::Map<String, Value>,
    host: &str,
    environment: &str,
) -> CompletionRequest {
    agent.repair_history();
    // A worker is a bot on one task: it gets the bot's brief and method, not this
    // conversation's standing prompt with the script API, tool guidance and map.
    let system = if agent.subagent {
        AiAgent::worker_prompt(agent, settings, host, environment)
    } else {
        AiAgent::system_prompt(agent, settings, host, environment)
    };
    let mut offered = tools::offered(&agent.permissions, &agent.loaded, !agent.subagent, agent.plan);
    if agent.subagent {
        // A worker's prompt carries no script API and no catalogue to search: it holds the
        // tools its task needs and calls them directly.
        offered.specs.retain(|spec| {
            !matches!(
                spec.get("name").and_then(Value::as_str),
                Some(super::protocol::TOOL_RUN_SCRIPT | super::protocol::TOOL_SEARCH_TOOLS)
            )
        });
    }
    let text = system.text();
    // Kept so compaction measures the scopes this conversation really carries.
    agent.prompt_chars = tools::prompt_chars(&offered.specs, &text);
    agent.note_request(&text, &offered.specs);
    agent.judge_config = Some(judge::Config {
        base_url: provider.base_url.clone(),
        api_key: api_key.clone(),
        protocol: provider.protocol,
        model: model.to_owned(),
    });
    CompletionRequest {
        base_url: provider.base_url.clone(),
        api_key,
        protocol: provider.protocol,
        model: model.to_owned(),
        system: system.stable,
        current: system.current,
        messages: agent.history.clone(),
        tools: offered.specs,
        max_tokens: MAX_TOKENS,
    }
}

/// The last `max_chars` characters of `text`.
fn tail_chars(text: &str, max_chars: usize) -> &str {
    if max_chars == 0 {
        return "";
    }
    match text.char_indices().rev().nth(max_chars - 1) {
        Some((index, _)) => &text[index..],
        None => text,
    }
}

impl AiAgent {
    fn replace_agent(&mut self, mut agent: Agent) -> Agent {
        self.agent.swap_host_context(&mut agent);
        std::mem::replace(&mut self.agent, agent)
    }

    /// Move the live conversation into the shape the chat list keeps.
    fn stored_chat(&mut self) -> StoredChat {
        let title = self.title();
        let provider = self
            .active()
            .map(|provider| provider.id.clone())
            .unwrap_or_default();
        StoredChat {
            title,
            created: self.created,
            // A digest still to be written belongs to this conversation, not to the one
            // that follows it.
            title_prompt: self.title_prompt.take(),
            title_job: self.title_job.take(),
            agent: self.replace_agent(Agent::default()),
            queued: std::mem::take(&mut self.queued),
            terminal: std::mem::take(&mut self.terminal),
            model: self.model.clone(),
            provider,
            summary: self.summary.take(),
            compact_auto: std::mem::take(&mut self.compact_auto),
            compact_failed: std::mem::take(&mut self.compact_failed),
            map_rebuild: std::mem::take(&mut self.map_rebuild),
            map_deep_wanted: std::mem::take(&mut self.map_deep_wanted),
            map_deep: self.map_deep.take(),
            map_pass_after_scan: std::mem::take(&mut self.map_pass_after_scan),
            scratch_used: std::mem::take(&mut self.scratch_used),
            error: self.error.take(),
        }
    }

    /// Set the live conversation aside so the chat list can reopen it.
    fn file_chat(&mut self) {
        if self.agent.turns.is_empty() {
            return;
        }
        let current = self.stored_chat();
        self.chats.push(current);
        self.conversation_saved = None;
        while self.chats.len() > CONVERSATIONS_PER_HOST_MAX {
            let Some((index, _)) = self
                .chats
                .iter()
                .enumerate()
                .filter(|(_, chat)| !chat.in_flight())
                .min_by_key(|(_, chat)| chat.created)
            else {
                break;
            };
            let dropped = self.chats.remove(index);
            self.shared_removals.insert(dropped.created);
        }
    }

    /// Drop the live conversation, keeping whatever the composer holds.
    fn reset_chat(&mut self) {
        self.replace_agent(Agent::new());
        self.terminal = ChatConnection::Unopened;
        self.summary = None;
        self.compact_auto = false;
        self.error = None;
        self.generated_title = None;
        self.title_job = None;
        self.title_prompt = None;
        self.created = self.agent.now_ms;
        self.questions = QuestionWizard::default();
        self.sudo.clear();
        self.sudo_focused = None;
        self.git_username.clear();
        self.git_password.clear();
        self.git_focused = None;
        self.host_password.clear();
        self.host_focused = None;
        self.editing = None;
        self.renaming = None;
        self.compact_failed = false;
        self.queued.clear();
        self.parsed_sub.clear();
        // A pass belongs to the conversation that started it.
        self.map_rebuild = false;
        self.map_deep_wanted = false;
        self.map_deep = None;
        self.map_pass_after_scan = false;
        self.scratch_used = false;
    }

    /// Set the live conversation aside and start an empty one, in the conversation view.
    fn begin_new_chat(&mut self) {
        self.file_chat();
        self.reset_chat();
        self.attachments.clear();
        self.view = ChatView::Chat;
    }
    /// Swap a stored conversation back into the pane.
    fn open_chat(&mut self, index: usize) {
        if index >= self.chats.len() {
            return;
        }
        let mut chat = if self.agent.turns.is_empty() {
            self.chats.remove(index)
        } else {
            let current = self.stored_chat();
            std::mem::replace(&mut self.chats[index], current)
        };
        if chat.model.is_empty() {
            chat.model.clone_from(&self.model);
        }
        self.activate_chat(chat);
        self.conversation_saved = None;
        self.attachments.clear();
        self.editing = None;
        self.renaming = None;
        self.questions = QuestionWizard::default();
        self.sudo.clear();
        self.sudo_focused = None;
        self.git_username.clear();
        self.git_password.clear();
        self.git_focused = None;
        self.host_password.clear();
        self.host_focused = None;
        self.view = ChatView::Chat;
    }

    fn activate_chat(&mut self, chat: StoredChat) {
        let digest = is_digest(&chat.title, &chat.agent.turns);
        self.replace_agent(chat.agent);
        self.queued = chat.queued;
        self.terminal = chat.terminal;
        self.summary = chat.summary;
        self.compact_auto = chat.compact_auto;
        self.compact_failed = chat.compact_failed;
        self.map_rebuild = chat.map_rebuild;
        self.map_deep_wanted = chat.map_deep_wanted;
        self.map_deep = chat.map_deep;
        self.map_pass_after_scan = chat.map_pass_after_scan;
        self.scratch_used = chat.scratch_used;
        self.error = chat.error;
        self.created = chat.created;
        self.generated_title = digest.then(|| chat.title.clone());
        // A digest this chat was still waiting for goes on being written here.
        self.title_prompt = chat.title_prompt;
        self.title_job = chat.title_job;
        self.model = chat.model;
        if let Some(position) = self
            .providers
            .iter()
            .position(|item| item.id == chat.provider)
        {
            self.provider = position;
        }
    }

    /// The provider in use.
    fn active(&self) -> Option<&ProviderConfig> {
        self.providers.get(self.provider)
    }

    /// The system prompt: what the agent is connected to, the tools this session really
    /// offers, and how to choose between them.
    ///
    /// Split in two because a provider caches a prompt prefix: the standing instructions come
    /// first and stay byte-identical while the chat runs, and everything that changes as it
    /// works — directory, loaded tools, catalogue, map — comes after them.
    fn system_prompt(
        agent: &Agent,
        settings: &serde_json::Map<String, Value>,
        host: &str,
        environment: &str,
    ) -> Prompt {
        let mut stable = Vec::new();
        stable.extend([
            format!(
                "You are an AI development agent connected to the active WaSSH session \"{host}\"."
            ),
            String::new(),
            // Schemas cost the prompt on every round, so only the tools a task needs are sent
            // as tools of the turn; everything else the host allows is one line in the script
            // API. Searching is the normal first step: the shell is the fallback, not the
            // first choice.
            "Every tool this host allows is callable from inside `run_script`, one line each in \
the script API. The few a task needs on the turn are loaded with `search_tools`, which sends \
their schemas from the next request on; a tool the conversation stops using is released \
again by itself. Search before improvising in the shell."
                .to_owned(),
        ]);
        stable.push(String::new());
        stable.push("Guidelines:".to_owned());
        stable.extend(Self::tool_guidance(agent));
        stable.extend([
            "- After each command or tool call you see its actual result. Never invent output."
                .to_owned(),
            "- Ask before doing anything destructive or ambiguous.".to_owned(),
            "- When the task is complete, reply with a concise plain-text summary.".to_owned(),
        ]);
        // What this chat can hand off. A bot is a sub-agent preset with its own method and
        // tools, so the work runs in a worker with a short prompt of its own instead of in
        // this conversation.
        let bots = super::bots::catalogue(|name| agent.offers_tool(name));
        if !bots.is_empty() {
            stable.push(String::new());
            stable.push("Bots you can hand work to, naming one as spawn_subagent's `bot`:"
                .to_owned());
            stable.push(bots);
            stable.push(
                "- Delegate when the task needs several rounds of tool calls, or will read far \
more than the answer is worth: a review, a test pass, an audit of the host, a hunt for the \
cause of a bug. A single read, diff or check is quicker done here, because a delegated task \
costs one request to start it and one to collect it."
                    .to_owned(),
            );
            stable.push(
                "- Write the task so the worker can do it alone: the paths, what to look at, and \
what the report must contain."
                    .to_owned(),
            );
        }
        let global = setting_text(settings, SETTING_GLOBAL_PROMPT);
        let host_text = setting_text(settings, SETTING_HOST_PROMPT);
        if !global.is_empty() || !host_text.is_empty() {
            stable.push(String::new());
            stable.push("Additional prompt instructions and context:".to_owned());
            stable.push(String::new());
            if !global.is_empty() {
                stable.push(format!("[Global prompt]\n{global}"));
            }
            if !host_text.is_empty() {
                stable.push(format!("[Host prompt]\n{host_text}"));
            }
        }

        // The state the chat is in now: what changes as it works, kept after the cached part.
        let mut current = Vec::new();
        current.push(format!("Environment: {environment}."));
        current.push(format!("Current working directory: {}", agent.cwd));
        if agent.plan {
            current.push(
                "This chat is in Plan mode: every tool offered here only reads, except \
save_plan, which saves the plan in this host's plan list. Investigate as far as the question \
needs, keep the plan current with save_plan, list existing plans with list_plans and open one \
with read_plan, then answer with what you would change, where, and why — you cannot change \
anything else yourself, and the user switches to Agent mode to carry the plan out."
                    .to_owned(),
            );
        }
        if !agent.plan_text.is_empty() {
            let title = if agent.plan_title.is_empty() {
                "Plan"
            } else {
                agent.plan_title.as_str()
            };
            let name = if agent.plan_name.is_empty() {
                "unsaved"
            } else {
                agent.plan_name.as_str()
            };
            current.push(String::new());
            current.push(format!("Saved plan \"{title}\" ({name}):"));
            current.push(agent.plan_text.clone());
        }
        current.push(String::new());
        let loaded: Vec<&str> = agent.loaded.names().collect();
        if loaded.is_empty() {
            current.push("No tool is loaded beyond the root's own.".to_owned());
        } else {
            current.push(format!("Loaded tools: {}.", loaded.join(", ")));
        }
        current.push(String::new());
        let catalog = tools::catalog(&agent.permissions, !agent.subagent, agent.plan);
        current.push(format!(
            "Call tools from a script. `run_script` runs a JavaScript program in a sandbox: \
`await tools.<name>(args)` runs a tool and resolves to its JSON result (`{{ ok: true, text }}`), \
and a failed call throws. A script gets {} seconds of JavaScript — time spent waiting on a \
tool does not count — and up to {} tool calls; one call that has not answered within {} \
seconds fails with a timeout, and the run as a whole ends {} seconds after its budget, \
waiting on tools included — time spent waiting for the user to answer `ask_user` does not \
count — so a command that never answers stops the script instead of the round. Pass \
`timeoutSeconds` to ask for a longer run than {} seconds, \
up to {}; the user is asked to approve it. Pass `background: true` to run it beside the \
conversation and collect it later with `script_result {{ id }}`. Run multiple tool calls in one \
go when it makes sense: put every call a step needs in a single script, batch independent \
calls together and chain the ones that depend on each other, instead of spending a round per \
call, because each round re-sends the whole prompt. Do the processing and the decisions in \
the script rather than back through the conversation: filter, join, compare and branch on \
results there. Spend real effort on shrinking what you return: filter down to the lines that \
answer the question, sort and de-duplicate them, and compact, count or summarise the rest \
instead of dumping raw output — that result is all the model sees, so keep it as small as the \
answer allows. The working directory is shared by every call a script makes and stays after \
it, so move it once with `await tools.set_working_directory({{ path }})` and keep the cd out of \
the commands. Callable now:",
            super::script::MAX_EXEC_MS / 1_000,
            super::script::MAX_CALLS,
            super::script::MAX_CALL_MS / 1_000,
            super::script::RUN_GRACE_MS / 1_000,
            super::script::MAX_EXEC_MS / 1_000,
            super::script::MAX_TIMEOUT_MS / 1_000
        ));
        current.push(catalog);
        // The map's digest: the tree this conversation already knows, so its turns go on
        // the work rather than on finding the files again.
        if !agent.map.is_empty() {
            current.push(String::new());
            current.push(MAP_HEADING.to_owned());
            current.push(agent.map.overview());
        }
        if !agent.system.is_empty() {
            current.push(String::new());
            current.push(SYSTEM_HEADING.to_owned());
            current.push(agent.system.summary());
        }
        if !agent.compacted.is_empty() {
            current.push(String::new());
            current.push(COMPACTED_HEADING.to_owned());
            current.push(agent.compacted.join("\n\n"));
        }
        Prompt {
            stable: stable.join("\n"),
            current: current.join("\n"),
        }
    }

    /// The system prompt of a delegated worker: the bot it runs as, and only what its one
    /// task needs.
    ///
    /// A worker does not carry the standing prompt — the script API and its catalogue, the
    /// guidance for choosing between tools, the map unless its kind of work finds files in
    /// it. Every one of those is paid again on each of its rounds, and none of them helps a
    /// task that was already spelled out.
    fn worker_prompt(
        agent: &Agent,
        settings: &serde_json::Map<String, Value>,
        host: &str,
        environment: &str,
    ) -> Prompt {
        let bot = agent.bot.and_then(super::bots::find);
        let mut stable = vec![
            format!("You are a sub-agent working on the WaSSH session \"{host}\"."),
            "Another agent delegated one task to you. Work it through to an answer, then reply \
with a concise summary of what you found or did and stop. You cannot ask the main \
conversation to do the work for you, and you cannot start sub-agents."
                .to_owned(),
        ];
        if let Some(bot) = bot {
            stable.push(String::new());
            stable.push(super::bots::prompt_section(bot));
        }
        stable.push(String::new());
        stable.push(
            "Every tool you hold is offered to you directly: call it. For file work use the \
file and search tools rather than cat, grep, ls or sed."
                .to_owned(),
        );
        stable.extend([
            "- After each call you see its actual result. Never invent output.".to_owned(),
            "- Ask before doing anything destructive or ambiguous.".to_owned(),
            "- Reply with the report the task asks for, not with your process.".to_owned(),
        ]);
        let global = setting_text(settings, SETTING_GLOBAL_PROMPT);
        let host_text = setting_text(settings, SETTING_HOST_PROMPT);
        if !global.is_empty() || !host_text.is_empty() {
            stable.push(String::new());
            stable.push("Additional prompt instructions and context:".to_owned());
            stable.push(String::new());
            if !global.is_empty() {
                stable.push(format!("[Global prompt]\n{global}"));
            }
            if !host_text.is_empty() {
                stable.push(format!("[Host prompt]\n{host_text}"));
            }
        }

        let mut current = vec![
            format!("Environment: {environment}."),
            format!("Current working directory: {}", agent.cwd),
        ];
        if agent.plan {
            current.push(
                "This task is in Plan mode: every tool offered here only reads, except \
save_plan, which saves the plan in this host's plan list. Investigate as far as the task \
needs, then answer with what you would change, where, and why."
                    .to_owned(),
            );
        }
        if !agent.plan_text.is_empty() {
            current.push(String::new());
            current.push(format!(
                "Saved plan \"{}\" ({}):",
                agent.plan_title, agent.plan_name
            ));
            current.push(agent.plan_text.clone());
        }
        let loaded: Vec<&str> = agent.loaded.names().collect();
        current.push(if loaded.is_empty() {
            "No tool is loaded beyond the root's own.".to_owned()
        } else {
            format!("The tools you hold: {}.", loaded.join(", "))
        });
        if bot.is_some_and(|bot| bot.map) && !agent.map.is_empty() {
            current.push(String::new());
            current.push(MAP_HEADING.to_owned());
            current.push(agent.map.overview());
        }
        if bot.is_some_and(|bot| bot.host_facts) && !agent.system.is_empty() {
            current.push(String::new());
            current.push(SYSTEM_HEADING.to_owned());
            current.push(agent.system.summary());
        }
        Prompt {
            stable: stable.join("\n"),
            current: current.join("\n"),
        }
    }

    /// The whole prompt as one string, for tests that read it.
    #[cfg(test)]
    fn prompt_text(
        agent: &Agent,
        settings: &serde_json::Map<String, Value>,
        host: &str,
        environment: &str,
    ) -> String {
        Self::system_prompt(agent, settings, host, environment).text()
    }

    /// The tools that read and change files on the connected host, when the host allows any.
    ///
    /// Naming them while they are not loaded is what stops the agent from reading, searching
    /// and editing files with `cat`, `grep` and `sed` instead of searching for the tools.
    fn host_file_tools(agent: &Agent) -> Option<String> {
        let names: Vec<&str> = scopes::find("host-files")
            .into_iter()
            .flat_map(|scope| scope.tools.iter())
            .copied()
            .filter(|name| is_host_file_tool(name) && agent.offers_tool(name))
            .collect();
        (!names.is_empty()).then(|| names.join(", "))
    }

    /// How to choose between this session's tools, named as they are offered here.
    ///
    /// A family the host has switched off is not mentioned, so the agent never reads about
    /// a capability it cannot use; a file tool that is missing is reported as such rather
    /// than worked around with a shell command.
    fn tool_guidance(agent: &Agent) -> Vec<String> {
        let offered = |keep: fn(&str) -> bool| -> Vec<&'static str> {
            tools::TOOL_SPECS
                .iter()
                .map(|spec| spec.name)
                .filter(|name| keep(name) && agent.offers_tool(name))
                .collect()
        };
        let mut lines = vec![
            "- A tool you want but do not have is not an invitation to improvise in the shell: \
             call search_tools with what the task needs, or call it from inside run_script."
                .to_owned(),
        ];
        if agent.offers_tool(super::protocol::TOOL_RUN_COMMAND) {
            lines.push(
                "- Work relative to the working directory the state below names. When the work \
                 moves, move it once with set_working_directory and keep the cd out of the \
                 commands that follow."
                    .to_owned(),
            );
        }
        let host_files = offered(is_host_file_tool);
        if !host_files.is_empty() {
            lines.push(format!(
                "- Files on the connected host: {}. Every read, listing, search and change of a \
                 file goes through these tools. Do not reach for cat, head, tail, ls, find, \
                 grep/rg, sed, awk or shell redirection for file work: the tools are quicker, \
                 they cannot hang on a pager, and they show the user what changed.",
                host_files.join(", ")
            ));
        } else if let Some(names) = Self::host_file_tools(agent) {
            lines.push(format!(
                "- Files on the connected host are read, searched and changed with {names}. \
                 search_tools with \"host file\" loads them; do not use cat, head, tail, ls, \
                 find, grep/rg, sed, awk or shell redirection in their place."
            ));
        }
        // The map answers project questions without touching the host, so it leads: loaded it
        // is the rule, visible it is the scope to load before searching the tree by hand.
        let env_available = agent.offers_tool(super::protocol::TOOL_ENV_SCAN);
        if agent.loaded.holds(super::protocol::TOOL_ENV_FIND) {
            lines.push(
                "- Start project questions in the environment map: where something lives, what \
                 calls it, which files make up an area, how the tree fits together. env_search \
                 ranks files by how well their path and declarations answer a phrase, env_find \
                 answers \"where is X\", env_outline describes a file and env_overview shows \
                 what is mapped — none of them touches the host. Call env_scan for a directory \
                 the map does not hold yet, and env_system for ports and services. Search the \
                 tree with dev_grep_search or dev_find_files only when the map cannot answer: \
                 the file is outside it, the thing sought is not a declaration, or the map is \
                 empty and the tree has never been walked."
                    .to_owned(),
            );
        } else if env_available {
            lines.push(
                "- Project questions — where something lives, what calls it, which files make up \
                 an area — are answered from the environment map: search_tools with \"environment \
                 map\" loads env_search, env_find and env_outline, which answer without touching \
                 the host. Load them together with the host's file tools when the work is \
                 development."
                    .to_owned(),
            );
        }
        let local_files = offered(is_local_file_tool);
        if !local_files.is_empty() {
            lines.push(format!(
                "- Files on this computer: {}.",
                local_files.join(", ")
            ));
        }
        let shells: Vec<&str> = [
            super::protocol::TOOL_RUN_COMMAND,
            super::protocol::TOOL_RUN_COMMAND_BACKGROUND,
            super::protocol::TOOL_RUN_SUDO,
            super::protocol::TOOL_LOCAL_RUN,
        ]
        .into_iter()
        .filter(|name| agent.offers_tool(name))
        .collect();
        if !shells.is_empty() {
            lines.push(format!(
                "- {} {} for work no tool covers: builds, tests, services, package managers and \
                 version control. Never for reading, listing, searching or editing files.",
                shells.join(", "),
                if shells.len() == 1 { "is" } else { "are" }
            ));
        }
        if !shells.is_empty() && !agent.scratch.is_empty() {
            lines.push(format!(
                "- Scratch files go in $TMPDIR, which every command is given as {}, a directory \
                 of this conversation's own: TMPDIR is already set, so make nothing yourself. It \
                 is emptied between steps, so nothing kept there outlives the one that made it, \
                 and nothing is left behind in /tmp or in the project's tree.",
                agent.scratch
            ));
        }
        if agent.offers_tool(super::protocol::TOOL_TERMINAL_READ) {
            lines.push(
                "- The terminal_* tools drive the live shell the user is watching; use them for \
                 what only an interactive program can do."
                    .to_owned(),
            );
        }
        let host_tools: Vec<&str> = tools::HOST_TOOLS
            .iter()
            .copied()
            .filter(|name| agent.offers_tool(name))
            .collect();
        if !host_tools.is_empty() {
            lines.push(format!(
                "- Another saved host is reached by naming it: pass \"host\" with a saved \
                 host's id from hosts_list. {} take one; paths there are that host's own, and \
                 the user is asked once before the connection opens. Use it for diagnostics \
                 and file transfers across machines instead of asking the user to run the \
                 same thing in another tab.",
                host_tools.join(", ")
            ));
        }
        if agent.offers_tool(super::protocol::TOOL_RUN_SUDO) {
            lines.push(
                "- When a task needs root, call run_sudo with the same command: it asks the user \
                 for their sudo password before running. Plain run_command cannot answer sudo's \
                 prompt, and never pipe a password to sudo yourself."
                    .to_owned(),
            );
        }
        lines.push(
            "- If a file tool you need is missing from the loaded scopes, load the scope that \
             holds it. If no scope offers it, the capability is switched off on this host — say \
             so instead of doing the same job with a shell command."
                .to_owned(),
        );
        lines
    }

    /// Rules and tool settings from the plugin data.
    ///
    /// `web_key` is the search provider's API key, which the shell decrypts from
    /// the credential vault instead of keeping it in a settings file.
    fn apply_settings(&mut self, settings: &serde_json::Map<String, Value>, web_key: Option<&str>) {
        if !self.settings_changed(settings) && self.applied_web_key.as_deref() == web_key {
            return;
        }
        self.applied = Some(
            settings
                .iter()
                .filter(|(key, _)| derived_setting(key))
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
        );
        self.applied_web_key = web_key.map(str::to_owned);
        self.agent.app_allow = setting_rules(settings, SETTING_DEFAULT_ALLOW_RULES)
            .unwrap_or_else(|| SAFE_RULES.iter().map(|rule| (*rule).to_owned()).collect());
        self.agent.app_deny =
            setting_rules(settings, SETTING_DEFAULT_DENY_RULES).unwrap_or_default();
        self.agent.host_allow =
            setting_rules(settings, SETTING_HOST_ALLOW_RULES).unwrap_or_default();
        self.agent.host_deny = setting_rules(settings, SETTING_HOST_DENY_RULES).unwrap_or_default();
        self.agent.permissions = Permissions::from_settings(settings);
        self.agent.judge_mode = if settings
            .get(SETTING_HOST_JUDGE)
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            judge::Mode::Ask
        } else {
            judge::Mode::Never
        };
        self.agent.reach_allow = setting_rules(settings, SETTING_REACH_ALLOW).unwrap_or_default();
        self.agent.reach_deny = setting_rules(settings, SETTING_REACH_DENY).unwrap_or_default();
        self.agent.max_subagents = settings
            .get(SETTING_MAX_SUBAGENTS)
            .and_then(Value::as_u64)
            .map_or(DEFAULT_MAX_SUBAGENTS, |limit| limit as usize);

        let mut folders = Vec::new();
        let global_folder = setting_text(settings, SETTING_RAG_FOLDER);
        if !global_folder.is_empty() {
            folders.push(global_folder);
        }
        let host_folder = setting_text(settings, SETTING_HOST_RAG_FOLDER);
        if !host_folder.is_empty() {
            folders.push(host_folder);
        }
        let embed = self.embedding_config(settings);
        self.agent.tools = ToolSettings {
            web_provider: {
                let provider = setting_text(settings, SETTING_WEB_SEARCH_PROVIDER);
                (!provider.is_empty()).then_some(provider)
            },
            web_key: web_key
                .map(str::trim)
                .filter(|key| !key.is_empty())
                .map(str::to_owned),
            rag_folders: folders,
            embed,
        };
    }

    /// Whether any setting the agent's rules come from changed since the last draw.
    ///
    /// The pane is drawn every frame, so re-deriving the rule lists, the permissions and
    /// the tool settings every frame would only produce the same values again.
    fn settings_changed(&self, settings: &serde_json::Map<String, Value>) -> bool {
        let Some(applied) = &self.applied else {
            return true;
        };
        let mut derived = 0usize;
        for (key, value) in settings {
            if !derived_setting(key) {
                continue;
            }
            if applied.get(key) != Some(value) {
                return true;
            }
            derived += 1;
        }
        derived != applied.len()
    }

    /// The embedding provider from the settings, when one is configured.
    fn embedding_config(&self, settings: &serde_json::Map<String, Value>) -> Option<EmbedConfig> {
        let id = setting_text(settings, SETTING_RAG_PROVIDER);
        if id.is_empty() {
            return None;
        }
        let model = setting_text(settings, SETTING_RAG_MODEL);
        if model.is_empty() {
            return None;
        }
        let provider = self.providers.iter().find(|provider| provider.id == id)?;
        // Only OpenAI-compatible providers expose an embeddings endpoint.
        if provider.protocol != Protocol::Openai {
            return None;
        }
        Some(EmbedConfig {
            base_url: provider.base_url.clone(),
            api_key: self.keys.get(&provider.id).cloned().unwrap_or_default(),
            protocol: provider.protocol,
            model,
        })
    }

    /// Build the request for the conversation as it stands.
    ///
    /// The history is repaired first: a run that was stopped, killed or lost in the middle
    /// leaves a tool call the provider would reject the whole conversation over. It is done
    /// here so every path that sends a request gets a history a provider accepts.
    fn request(
        &mut self,
        settings: &serde_json::Map<String, Value>,
        host: &str,
        environment: &str,
    ) -> Option<CompletionRequest> {
        self.request_for(None, settings, host, environment)
    }

    /// Build the request for the conversation as it stands, or for one of its sub-agents.
    fn request_for(
        &mut self,
        subagent: Option<usize>,
        settings: &serde_json::Map<String, Value>,
        host: &str,
        environment: &str,
    ) -> Option<CompletionRequest> {
        let provider = self.active()?.clone();
        let api_key = self.keys.get(&provider.id).cloned().unwrap_or_default();
        let model = self.model.trim().to_owned();
        let agent = match subagent {
            Some(index) => &mut self.agent.subagents.get_mut(index)?.agent,
            None => &mut self.agent,
        };
        Some(build_request(
            agent,
            &provider,
            api_key,
            &model,
            settings,
            host,
            environment,
        ))
    }

    /// Turn a spawn the agent asked for into a sub-agent with its first request.
    fn launch_spawn(
        &mut self,
        session: &mut Option<&mut dyn crate::plugin::SessionAccess>,
        settings: &serde_json::Map<String, Value>,
        host: &str,
        environment: &str,
    ) {
        let Some(spawn) = self.agent.take_spawn_request() else {
            return;
        };
        let index = self
            .agent
            .begin_delegated(&spawn.title, &spawn.prompt, &spawn.tools, spawn.bot);
        match self.request_for(Some(index), settings, host, environment) {
            Some(request) => self
                .agent
                .launch_subagent(index, request, spawn.call, spawn.turn, session),
            None => {
                let reason = "No model is configured, so the sub-agent cannot start.";
                if let Some(sub) = self.agent.subagents.get_mut(index) {
                    sub.agent.error = Some(reason.to_owned());
                }
                self.agent.fail_spawn(spawn, reason.to_owned(), session);
            }
        }
    }

    /// Start the next request of every sub-agent that owes an answer.
    fn drive_subagents(
        &mut self,
        settings: &serde_json::Map<String, Value>,
        host: &str,
        environment: &str,
    ) {
        for index in 0..self.agent.subagents.len() {
            let owes = {
                let sub = &mut self.agent.subagents[index];
                sub.running() && !sub.agent.blocked() && sub.agent.take_needs_reply()
            };
            if !owes {
                continue;
            }
            match self.request_for(Some(index), settings, host, environment) {
                Some(request) => self.agent.subagents[index].agent.start(request),
                None => {
                    self.agent.subagents[index].agent.error =
                        Some("No model is configured, so the sub-agent stopped.".to_owned());
                }
            }
        }
    }

    /// What the pane has to show: the main conversation's request, else a background
    /// script's, else a sub-agent's.
    fn pending_prompts(&self) -> (Prompts, PromptTarget) {
        let own = Prompts::of(&self.agent);
        if !own.is_empty() {
            return (own, PromptTarget::Main);
        }
        if let Some(index) = self.agent.waiting_background() {
            return (
                Prompts::of(&self.agent.background[index].agent),
                PromptTarget::Background(index),
            );
        }
        match self.agent.waiting_subagent() {
            Some(index) => (
                Prompts::of(&self.agent.subagents[index].agent),
                PromptTarget::Subagent(index),
            ),
            None => (own, PromptTarget::Main),
        }
    }

    /// The agent whose prompt is on screen.
    fn prompt_agent(&mut self, target: PromptTarget) -> &mut Agent {
        match target {
            PromptTarget::Main => &mut self.agent,
            PromptTarget::Subagent(index) => &mut self.agent.subagents[index].agent,
            PromptTarget::Background(index) => &mut self.agent.background[index].agent,
        }
    }

    /// Stop the run whose prompt is on screen.
    fn stop_prompted(&mut self, target: PromptTarget) {
        match target {
            PromptTarget::Main => self.agent.stop(),
            PromptTarget::Subagent(index) => {
                let Some(sub) = self.agent.subagents.get_mut(index) else {
                    return;
                };
                sub.agent.stop();
                sub.end = Some(SubagentEnd::Stopped);
            }
            PromptTarget::Background(index) => self.agent.stop_background(index),
        }
    }

    /// What the action button does: stop the main run, then the sub-agents it left behind.
    fn action_state(&self, can_send: bool) -> ActionState {
        if can_send {
            return ActionState::Send;
        }
        if self.agent.blocked() {
            ActionState::StopMain
        } else if self.agent.subagents_running() > 0 {
            ActionState::StopSubagents
        } else {
            ActionState::Send
        }
    }

    /// Whether a message can go out: a provider and a model are configured.
    fn ready(&self) -> Result<(), &'static str> {
        if self.providers.is_empty() {
            return Err("No model providers configured — add one in Options.");
        }
        if self.active().is_none() {
            return Err("This chat's model provider is no longer configured.");
        }
        if self.model.trim().is_empty() {
            return Err("Pick a model before sending.");
        }
        Ok(())
    }

    fn report_error(&mut self, error: impl Into<String>) {
        let error = error.into();
        self.error = Some(error.clone());
        self.toasts.push((ToastKind::Error, error));
    }

    /// Ask the model for a digest of `prompt`, if a provider is configured.
    fn title_request(&self, provider: &ProviderConfig, model: &str, prompt: &str) -> TitleJob {
        let provider = provider.clone();
        let model = model.to_owned();
        let key = self.keys.get(&provider.id).cloned().unwrap_or_default();
        let prompt = prompt.trim().to_owned();
        let (sender, events) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let request = CompletionRequest {
                base_url: provider.base_url,
                api_key: key,
                protocol: provider.protocol,
                model,
                system: CHAT_TITLE_SYSTEM_PROMPT.to_owned(),
                current: String::new(),
                messages: vec![super::protocol::ApiMessage::User {
                    content: prompt,
                    images: Vec::new(),
                }],
                tools: Vec::new(),
                // A title is a handful of words; the room is for models that think first and
                // answer after, which an empty answer would otherwise cut off.
                max_tokens: 64,
            };
            let result = complete_blocking(&request).map(|completion| completion.text.trim().to_owned());
            let _ = sender.send(result);
        });
        events
    }

    /// Collect the digests the model wrote and ask for the next one that is due.
    fn poll_chat_title(&mut self) {
        // The live chat asks once its run is done, so the digest reads the prompt alone.
        if self.title_job.is_none()
            && !self.agent.blocked()
            && let Some(prompt) = self.title_prompt.clone()
            && let Some(provider) = self.active()
        {
            let job = self.title_request(provider, &self.model, &prompt);
            self.title_prompt = None;
            self.title_job = Some(job);
        }
        if let Some(answer) = self.title_job.as_ref().and_then(title_answer) {
            self.title_job = None;
            if let Some(title) = digest_title(answer) {
                self.generated_title = Some(title);
            }
        }
        // Filed chats keep their own work: a chat filed before its digest came back still
        // gets one, and the list shows it as soon as it lands.
        for chat in &mut self.chats {
            if let Some(answer) = chat.title_job.as_ref().and_then(title_answer) {
                chat.title_job = None;
                if let Some(title) = digest_title(answer) {
                    chat.title = title;
                }
            }
        }
        // One request at a time, so a list of untitled chats does not burst the provider.
        if self.title_job.is_none()
            && let Some((index, provider)) = self
                .chats
                .iter()
                .enumerate()
                .filter(|(_, chat)| {
                    !chat.agent.blocked() && chat.title_prompt.is_some() && chat.title_job.is_none()
                })
                .find_map(|(index, chat)| {
                    let provider = if chat.provider.is_empty() {
                        self.active()
                    } else {
                        self.providers.iter().find(|provider| provider.id == chat.provider)
                    };
                    provider.map(|provider| (index, provider))
                })
            && let Some(prompt) = self.chats[index].title_prompt.clone()
        {
            let model = &self.chats[index].model;
            let model = if model.is_empty() {
                provider.models.first().map_or("", String::as_str)
            } else {
                model
            };
            let job = self.title_request(provider, model, &prompt);
            self.chats[index].title_prompt = None;
            self.chats[index].title_job = Some(job);
        }
    }

    /// Hand one message to the agent: it becomes a turn and its reply starts.
    fn send_message(
        &mut self,
        message: &str,
        meta: UserMeta,
        images: Vec<ImagePart>,
        settings: &serde_json::Map<String, Value>,
        host: &str,
        environment: &str,
    ) {
        if !self.agent.push_user_with_images(message, meta, images) {
            return;
        }
        if matches!(self.terminal, ChatConnection::Unavailable) {
            self.terminal = ChatConnection::Unopened;
        }
        // The first message of a conversation stamps when it was started, for the list's
        // order.
        if self.created == 0 {
            self.created = self.agent.now_ms;
        }
        self.error = None;
        if self.generated_title.is_none() && self.title_prompt.is_none() {
            self.title_prompt = Some(message.to_owned());
        }
        if let Some(request) = self.request(settings, host, environment) {
            self.agent.start(request);
        }
    }

    /// Ask the model again after a run was cut off, like the reference's Continue.
    fn resume(
        &mut self,
        settings: &serde_json::Map<String, Value>,
        host: &str,
        environment: &str,
    ) {
        if !self.agent.can_resume() {
            return;
        }
        if let Err(error) = self.ready() {
            self.report_error(error);
            return;
        }
        if let Some(request) = self.request(settings, host, environment) {
            self.error = None;
            self.agent.start(request);
        }
    }

    /// What the run is doing, for the line that says the pane is still working.
    ///
    /// A tool can take a while — a build, a search, a connection — and the card alone reads
    /// as if nothing is happening, so the transcript names the step it is on.
    fn working_on(&self) -> Option<&'static str> {
        match &self.agent.phase {
            Some(Phase::Running { waiting, .. }) => Some(match waiting {
                Waiting::Command { .. } => "Running the command",
                Waiting::Read { .. } => "Reading the file",
                Waiting::List { .. } => "Listing the directory",
                Waiting::Transfer { .. } => "Transferring the file",
                Waiting::Worker { .. } => "Working",
                Waiting::Script => "Running the script",
                Waiting::Subagent { .. } => "Waiting for the sub-agent",
                Waiting::BackgroundScript { .. } => "Waiting for the script",
                Waiting::Terminal { .. } => "Waiting for the terminal",
            }),
            // A connection asking for a password has its own card, which is answer enough.
            Some(Phase::Remote { .. }) => {
                matches!(self.agent.host_card(), Some((HostCard::Connecting, _)))
                    .then_some("Opening the connection")
            }
            _ => None,
        }
    }

    /// Whether a reply is under way but has painted nothing yet.
    fn waiting_for_the_first_token(&self) -> bool {
        let Some(Phase::Streaming { turn, .. }) = &self.agent.phase else {
            return false;
        };
        matches!(
            self.agent.turns.get(*turn),
            Some(Turn::Assistant { text, .. }) if text.is_empty()
        )
    }

    /// Take the provider list and API keys from the app-wide settings and the vault.
    ///
    /// Options owns both, so they are re-read whenever they change and never written back
    /// here; the current provider and model stay per conversation. Keys arrive decrypted
    /// from the host, because a pane cannot reach the credential vault itself.
    fn sync_providers(
        &mut self,
        settings: &serde_json::Map<String, Value>,
        secrets: &std::collections::BTreeMap<String, String>,
    ) {
        let source = settings.get(PROVIDERS_KEY);
        if self.synced_providers.as_ref() == source && &self.synced_secrets == secrets {
            return;
        }
        self.synced_providers = source.cloned();
        self.synced_secrets.clone_from(secrets);
        let selected = self.active().map(|provider| provider.id.clone());
        self.providers = settings
            .get(PROVIDERS_KEY)
            .and_then(|value| serde_json::from_value::<Vec<ProviderConfig>>(value.clone()).ok())
            .unwrap_or_default();
        self.keys = self
            .providers
            .iter()
            .filter_map(|provider| {
                let field = super::settings_ui::provider_secret_field(&provider.id);
                secrets
                    .get(&field)
                    .map(|key| (provider.id.clone(), key.clone()))
            })
            .collect();
        self.provider = selected
            .and_then(|id| self.providers.iter().position(|provider| provider.id == id))
            .unwrap_or(0)
            .min(self.providers.len().saturating_sub(1));
        // A conversation without a model starts on the provider's first one.
        if self.model.is_empty()
            && let Some(provider) = self.providers.get(self.provider)
            && let Some(model) = provider.models.first()
        {
            self.model.clone_from(model);
        }
    }

    /// Fetch a provider's model list the first time it is used.
    ///
    /// The reference refreshes the list from the provider itself instead of
    /// trusting what Options last saved, so a new Ollama model shows up without
    /// anyone pressing a button.
    fn refresh_models(&mut self, context: &PluginContext<'_>) {
        if self.fetch.is_some() {
            return;
        }
        let Some(provider) = self.active() else {
            return;
        };
        if self.refreshed.contains(&provider.id) {
            return;
        }
        let key = context
            .secrets
            .get(&provider_secret_field(&provider.id))
            .cloned()
            .unwrap_or_default();
        // Anthropic lists its models only for a key; without one the list stays
        // as configured, like the reference.
        if key.is_empty() && provider.protocol == Protocol::Anthropic {
            return;
        }
        let index = self.provider;
        let provider = provider.clone();
        self.refreshed.insert(provider.id.clone());
        let (sender, events) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(provider_models(&provider, &key));
        });
        self.fetch = Some((index, events));
    }

    /// Collect a finished model list. Returns whether the list changed.
    fn poll_models(&mut self) -> bool {
        let Some((index, events)) = &self.fetch else {
            return false;
        };
        match events.try_recv() {
            Ok(Ok(mut models)) if !models.is_empty() => {
                let index = *index;
                // Same order as the reference: case-insensitive alphabetical.
                models.sort_by_key(|model| model.to_lowercase());
                self.fetch = None;
                if let Some(provider) = self.providers.get_mut(index) {
                    provider.models = models;
                }
                if self.model.is_empty()
                    && let Some(provider) = self.providers.get(index)
                    && let Some(model) = provider.models.first()
                {
                    self.model.clone_from(model);
                }
                // Options owns the provider list; the host files the fresh models there.
                self.app_writes.push((
                    PROVIDERS_KEY.to_owned(),
                    serde_json::to_value(&self.providers).unwrap_or(Value::Null),
                ));
                true
            }
            // An error or an empty list leaves the configured models alone.
            Ok(_) | Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.fetch = None;
                false
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => false,
        }
    }

    /// Read the stored conversation back in.
    fn load(&mut self, settings: &serde_json::Map<String, Value>) {
        if self.loaded {
            return;
        }
        self.loaded = true;
        if let Some(stored) = settings.get(CONVERSATION_KEY) {
            self.restore(stored);
        }
        // The map belongs to the host, so it survives every chat on the connection.
        self.agent.map = super::map::EnvMap::from_json(settings.get(MAP_KEY));
        self.map_saved = self.agent.map.revision;
        self.agent.system = super::map::SystemFacts::from_json(settings.get(SYSTEM_KEY));
        self.system_saved = self.agent.system.revision;
        // The pane opens on the conversation it was in, or on the list when there is none.
        if !self.agent.turns.is_empty() {
            self.view = ChatView::Chat;
        }
    }

    /// Take the stored conversation and the chats filed under it.
    fn restore(&mut self, stored: &Value) {
        if let Some(model) = stored.get("model").and_then(Value::as_str)
            && !model.is_empty()
        {
            self.model = model.to_owned();
        }
        if let Some(provider) = stored.get("provider").and_then(Value::as_str)
            && let Some(index) = self.providers.iter().position(|item| item.id == provider)
        {
            self.provider = index;
        }
        if let Some(cwd) = stored.get("cwd").and_then(Value::as_str)
            && !cwd.is_empty()
        {
            self.agent.cwd = cwd.to_owned();
        }
        if let Some(turns) = stored.get("turns").and_then(Value::as_array) {
            self.agent.turns = turns_from_json(turns);
        }
        // The title is the model's digest; one the pane took from the prompt is asked for
        // again rather than shown.
        let stored_title = stored["title"].as_str().unwrap_or_default();
        if is_digest(stored_title, &self.agent.turns) {
            self.generated_title = Some(stored_title.to_owned());
        } else {
            self.title_prompt = first_prompt(&self.agent.turns).map(str::to_owned);
        }
        self.created = stored["created"]
            .as_u64()
            // An older file did not record it, and the live chat is the newest one.
            .unwrap_or(self.agent.now_ms);
        if let Some(history) = stored.get("history").and_then(Value::as_array) {
            self.agent.history = history_from_json(history);
        }
        self.agent.compacted = match &stored["compacted"] {
            Value::Array(sections) => sections
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
            Value::String(section) => vec![section.clone()],
            _ => Vec::new(),
        };
        self.agent.loaded = Loaded::from_json(stored.get("loaded"));
        self.agent.plan = stored["planMode"].as_bool().unwrap_or(false);
        self.agent.plan_text = stored["planText"].as_str().unwrap_or_default().to_owned();
        self.agent.plan_name = stored["planName"].as_str().unwrap_or_default().to_owned();
        self.agent.plan_title = stored["planTitle"].as_str().unwrap_or_default().to_owned();
        self.agent.plans.borrow_mut().seed(stored.get("plans"));
        self.agent.usage = UsageLog::from_json(stored.get("usage"));
        self.agent
            .adopt_subagents(subagents_from_json(stored.get("subagents")));
        if let Some(chats) = stored.get("chats").and_then(Value::as_array) {
            self.chats = chats
                .iter()
                .enumerate()
                .map(|(index, chat)| stored_chat_from_json(chat, index as u64 + 1))
                .collect();
        }
    }

    /// Title for the header and the stored conversation: the model's digest of the chat,
    /// or a placeholder until it arrives.
    fn title(&self) -> String {
        self.generated_title
            .clone()
            // Until the model's digest lands — or when it cannot be asked — the first prompt
            // names the chat, so a conversation is never "New chat" once it has said anything.
            .or_else(|| prompt_title(&self.agent.turns))
            .unwrap_or_else(|| DEFAULT_CHAT_TITLE.to_owned())
    }

    /// Start a summary of the conversation on a worker thread.
    ///
    /// `span` is the history range a compaction folds; the other modes summarise the whole
    /// transcript.
    fn start_summary(
        &mut self,
        mode: SummaryMode,
        span: CompactSpan,
        settings: &serde_json::Map<String, Value>,
        host: &str,
    ) {
        if self.summary.is_some() || self.agent.turns.is_empty() {
            return;
        }
        let Some(provider) = self.active().cloned() else {
            self.report_error("Add a provider first.");
            return;
        };
        let transcript = match mode {
            SummaryMode::Compact => self.agent.folded_text(span),
            _ => self.agent.transcript_text(),
        };
        let window = context_window(settings, &self.model);
        let model = self.model.clone();
        let key = self.keys.get(&provider.id).cloned().unwrap_or_default();
        let (sender, events) = std::sync::mpsc::channel();
        let _ = host;
        std::thread::spawn(move || {
            let result = if mode == SummaryMode::Compact {
                // Each part fits the window by estimate; a provider that refuses one anyway
                // is answered by folding it in two steps rather than failing the chat.
                compact_summary_chunk_chars(window)
                    .ok_or_else(|| {
                        format!(
                            "The model's {window}-token context window is too small to compact \
this chat."
                        )
                    })
                    .and_then(|chunk_chars| {
                        let mut summary = String::new();
                        let mut asked = 0usize;
                        for chunk in summary_chunks(&transcript, chunk_chars) {
                            summary = fold_summary(
                                &provider,
                                &key,
                                &model,
                                summary,
                                chunk,
                                SUMMARY_SPLIT_DEPTH,
                                &mut asked,
                            )
                            .map_err(|error| {
                                // Say the fold was tried in smaller parts, so a refusal the
                                // user sees is not mistaken for a single oversized request.
                                if asked > 1 {
                                    format!("{error} (asked for in {asked} parts)")
                                } else {
                                    error
                                }
                            })?;
                        }
                        Ok(summary)
                    })
            } else {
                let request = CompletionRequest {
                    base_url: provider.base_url,
                    api_key: key,
                    protocol: provider.protocol,
                    model,
                    system: SUMMARY_SYSTEM_PROMPT.to_owned(),
                    current: String::new(),
                    messages: vec![super::protocol::ApiMessage::User {
                        content: transcript,
                        images: Vec::new(),
                    }],
                    tools: Vec::new(),
                    max_tokens: 1_024,
                };
                complete_blocking(&request)
                    .map(|completion| completion.text.trim().to_owned())
            };
            let _ = sender.send(result);
        });
        self.summary = Some((mode, span, events));
    }

    /// Whether the conversation is under enough context pressure to compact.
    ///
    /// A cache-friendly request keeps the old history intact while the provider serves it
    /// from its prompt cache; a cache reset only pays off once the context is near the hard
    /// fit limit or the provider is billing the old history in full again.
    fn compaction_due(&mut self, window: usize) -> bool {
        let overhead = if self.agent.prompt_chars == 0 {
            PROMPT_OVERHEAD_TOKENS
        } else {
            self.agent.prompt_chars / CHARS_PER_TOKEN
        };
        let history = self.agent.history_chars() / CHARS_PER_TOKEN;
        let used = history.saturating_add(overhead);
        let hard_limit = window.saturating_sub(MAX_TOKENS as usize);
        if used >= hard_limit {
            return true;
        }
        if used.saturating_mul(100) < window.saturating_mul(COMPACT_PRESSURE_SHARE) {
            return false;
        }
        !self
            .agent
            .last_cache_hit_share()
            .is_some_and(|share| share >= COMPACT_DEFER_CACHE_SHARE)
    }

    /// Compact the conversation before it would no longer fit the model's context window.
    ///
    /// Runs between tool rounds as well as when the chat is idle: folding a completed round
    /// keeps the next request inside the window. A cached prefix is left alone until the hard
    /// limit makes compaction unavoidable.
    fn compact_if_needed(&mut self, settings: &serde_json::Map<String, Value>, host: &str) {
        if self.summary.is_some()
            || self.agent.plan
            || self.agent.blocked()
            || self.editing.is_some()
            || !self.queued.is_empty()
            // A fold that failed is not asked for again: the chat is left as it is and the
            // user hears about it once.
            || self.compact_failed
            || !settings
                .get(SETTING_AUTO_COMPACT)
                .and_then(Value::as_bool)
                .unwrap_or(true)
        {
            return;
        }
        let window = context_window(settings, &self.model);
        if !self.compaction_due(window) {
            return;
        }
        let Some(span) = self.agent.compact_split(COMPACT_KEEP_MESSAGES) else {
            return;
        };
        self.compact_auto = true;
        self.start_summary(SummaryMode::Compact, span, settings, host);
        // A fold that never started — no provider to ask, say — would otherwise be asked
        // for again on the next frame, with the same warning.
        if self.summary.is_none() {
            self.compact_failed = true;
        }
    }

    /// Fold the older part of the chat into a summary because the user asked for it.
    ///
    /// This is what the Compact button and `/compact` do; with automatic compaction off it is
    /// the only path, and it says so when there is nothing to fold.
    fn compact_now(&mut self, settings: &serde_json::Map<String, Value>, host: &str) {
        if self.summary.is_some() || self.editing.is_some() {
            return;
        }
        if self.agent.plan {
            self.report_error(COMPACT_PLAN_MODE);
            return;
        }
        if self.agent.blocked() || self.agent.needs_reply {
            self.report_error(COMPACT_BUSY);
            return;
        }
        let Some(span) = self.agent.compact_split(COMPACT_KEEP_MESSAGES) else {
            self.agent
                .turns
                .push(Turn::Notice(COMPACT_EMPTY.to_owned()));
            return;
        };
        self.compact_auto = false;
        self.start_summary(SummaryMode::Compact, span, settings, host);
    }

    /// Collect a finished summary.
    fn poll_summary(&mut self) {
        let Some((mode, span, events)) = &self.summary else {
            return;
        };
        let ready = match events.try_recv() {
            Ok(result) => Some(result),
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                Some(Err("The summary worker stopped.".to_owned()))
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => None,
        };
        let Some(result) = ready else {
            return;
        };
        let mode = *mode;
        let span = *span;
        let automatic = self.compact_auto;
        self.summary = None;
        self.compact_auto = false;
        match result {
            Err(error) => match mode {
                // A fold that failed stops automatic compaction for this chat, and says so
                // in the transcript once instead of on every frame it was retried.
                SummaryMode::Compact => {
                    self.compact_failed = true;
                    if automatic {
                        self.agent.turns.push(Turn::Notice(format!(
                            "{COMPACT_FAILED_NOTICE}\n{error}"
                        )));
                    } else {
                        self.report_error(error);
                    }
                }
                _ => self.report_error(error),
            },
            Ok(summary) if summary.is_empty() => match mode {
                SummaryMode::Compact => {
                    self.compact_failed = true;
                    if automatic {
                        self.agent
                            .turns
                            .push(Turn::Notice(format!(
                                "{COMPACT_FAILED_NOTICE}\nThe provider returned an empty \
summary."
                            )));
                    } else {
                        self.report_error("The provider returned an empty summary.");
                    }
                }
                _ => self.report_error("The provider returned an empty summary."),
            },
            Ok(_) if mode == SummaryMode::Compact && self.agent.plan => {
                self.report_error(COMPACT_PLAN_MODE);
            }
            Ok(summary) => {
                if mode == SummaryMode::Compact {
                    self.compact_failed = false;
                    self.agent.fold(span, &summary);
                    self.agent
                        .turns
                        .insert(0, Turn::Notice(format!("{COMPACTED_NOTICE}\n{summary}")));
                } else if mode == SummaryMode::Transfer {
                    self.begin_new_chat();
                    self.agent.turns.push(Turn::Notice(format!(
                        "Chat transferred. Carried over:\n{summary}"
                    )));
                    self.agent.history.push(super::protocol::ApiMessage::User {
                        content: format!(
                            "[Context carried over from the previous chat]\n{summary}"
                        ),
                        images: Vec::new(),
                    });
                } else {
                    self.agent
                        .turns
                        .push(Turn::Notice(format!("Summary:\n{summary}")));
                }
            }
        }
    }

    /// Open the native file picker for attachments.
    fn pick_attachments(&mut self) {
        if self.picking.is_some() || self.attachments.len() >= MAX_ATTACHMENTS {
            return;
        }
        let (sender, events) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let files = rfd::FileDialog::new()
                .set_title("Attach files")
                .pick_files()
                .unwrap_or_default();
            let _ = sender.send(
                files
                    .into_iter()
                    .map(|path| path.display().to_string())
                    .collect(),
            );
        });
        self.picking = Some(events);
    }

    /// Collect the picked files.
    fn poll_picker(&mut self) {
        let Some(events) = &self.picking else {
            return;
        };
        match events.try_recv() {
            Ok(paths) => {
                self.picking = None;
                for path in paths {
                    self.attach(&path);
                }
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => self.picking = None,
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
        }
    }

    /// Attach one file to the next message.
    fn attach(&mut self, path: &str) {
        if self.attachments.len() >= MAX_ATTACHMENTS {
            self.report_error(format!("At most {MAX_ATTACHMENTS} files can be attached."));
            return;
        }
        match std::fs::metadata(path) {
            Ok(meta) if meta.len() > MAX_IMAGE_BYTES as u64 => {
                self.report_error(format!(
                    "{} is larger than {} bytes.",
                    path, MAX_IMAGE_BYTES
                ));
                return;
            }
            Ok(_) => {}
            Err(error) => {
                self.report_error(format!("Cannot read {path}: {error}"));
                return;
            }
        }
        match std::fs::read(path) {
            Ok(bytes) => {
                if let Some(media_type) = image_media_type(&bytes) {
                    self.attach_image(path, media_type, || Ok(bytes));
                    return;
                }
                if bytes.len() as u64 > MAX_ATTACHMENT_BYTES {
                    self.report_error(format!(
                        "{path} is larger than {MAX_ATTACHMENT_BYTES} bytes."
                    ));
                    return;
                }
                if bytes.iter().take(2048).any(|byte| *byte == 0) {
                    self.report_error(format!("{path} looks like a binary file."));
                    return;
                }
                let text = String::from_utf8_lossy(&bytes).into_owned();
                let text: String = text.chars().take(MAX_ATTACHMENT_CHARS).collect();
                self.attachments.push(Attachment {
                    path: path.to_owned(),
                    text,
                    image: None,
                });
            }
            Err(error) => self.report_error(format!("Cannot read {path}: {error}")),
        }
    }

    fn attach_image(
        &mut self,
        name: &str,
        media_type: &str,
        load: impl FnOnce() -> Result<Vec<u8>, String>,
    ) {
        if self.attachments.len() >= MAX_ATTACHMENTS {
            self.report_error(format!("At most {MAX_ATTACHMENTS} files can be attached."));
            return;
        }
        if self
            .attachments
            .iter()
            .filter(|item| item.image.is_some())
            .count()
            >= MAX_IMAGES
        {
            self.report_error(format!(
                "At most {MAX_IMAGES} images can be sent in one message."
            ));
            return;
        }
        match load() {
            Ok(data) if data.len() > MAX_IMAGE_BYTES => {
                self.report_error(format!("{name} is larger than {MAX_IMAGE_BYTES} bytes."));
            }
            Ok(data) => self.attachments.push(Attachment {
                path: name.to_owned(),
                text: String::new(),
                image: Some(ImagePart {
                    media_type: media_type.to_owned(),
                    data,
                }),
            }),
            Err(error) => self.report_error(error),
        }
    }

    fn paste_images(&mut self, ui: &Ui) {
        let images = ui.input_mut(|input| {
            let mut images = Vec::new();
            input.events.retain(|event| {
                if let egui::Event::PasteImage(image) = event {
                    images.push(image.clone());
                    false
                } else {
                    true
                }
            });
            images
        });
        for image in images {
            self.attach_image(CLIPBOARD_IMAGE_NAME, "image/png", || {
                let [width, height] = image.size;
                let Some(pixels) = width
                    .checked_mul(height)
                    .filter(|&pixels| pixels <= MAX_CLIPBOARD_IMAGE_PIXELS)
                else {
                    return Err("The clipboard image is too large to attach.".to_owned());
                };
                if pixels == 0 || pixels != image.pixels.len() {
                    return Err("The clipboard image is invalid.".to_owned());
                }
                let rgba: Vec<u8> = image
                    .pixels
                    .iter()
                    .flat_map(egui::Color32::to_srgba_unmultiplied)
                    .collect();
                let mut png = Vec::new();
                image::codecs::png::PngEncoder::new(&mut png)
                    .write_image(
                        &rgba,
                        width as u32,
                        height as u32,
                        image::ExtendedColorType::Rgba8,
                    )
                    .map_err(|error| format!("Cannot encode clipboard image: {error}"))?;
                Ok(png)
            });
        }
    }

    fn has_prompt(&self) -> bool {
        !self.draft.trim().is_empty() || self.attachments.iter().any(|item| item.image.is_some())
    }

    /// The images the next message carries.
    fn attached_images(&self) -> Vec<ImagePart> {
        self.attachments
            .iter()
            .filter_map(|attachment| attachment.image.clone())
            .collect()
    }

    /// The user message with attachments and the terminal tail folded in.
    fn message_with_attachments(&self, text: &str, terminal: Option<&str>) -> String {
        let mut message = String::new();
        for attachment in &self.attachments {
            if attachment.image.is_some() {
                message.push_str(&format!("[Attached image {}]\n", attachment.name()));
                continue;
            }
            message.push_str(&format!(
                "[Attached file {}]\n{}\n\n",
                attachment.name(),
                attachment.text
            ));
        }
        message.push_str(text);
        if let Some(tail) = terminal {
            let tail = tail_chars(tail, TERMINAL_CONTEXT_CHARS);
            message.push_str(&format!("\n\n{TERMINAL_CONTEXT_MARKER}\n"));
            message.push_str(if tail.trim().is_empty() {
                TERMINAL_CONTEXT_EMPTY
            } else {
                tail
            });
        }
        message
    }

    /// Run a slash command.
    fn run_command(
        &mut self,
        command: SlashCommand,
        settings: &serde_json::Map<String, Value>,
        host: &str,
    ) {
        self.draft.clear();
        match command.name {
            "new" => self.begin_new_chat(),
            "compact" => self.compact_now(settings, host),
            "plan" => self.agent.plan = true,
            "agent" => self.agent.plan = false,
            "summary" | "context" => self.start_summary(
                SummaryMode::Summary,
                CompactSpan::default(),
                settings,
                host,
            ),
            "transfer" => self.start_summary(
                SummaryMode::Transfer,
                CompactSpan::default(),
                settings,
                host,
            ),
            _ => {}
        }
    }

    /// Keep the parsed Markdown of each turn in step with the transcript.
    ///
    /// Only text that changed is parsed again: a settled message is drawn from what an
    /// earlier frame parsed, and a streaming reply re-parses the one turn that is growing.
    fn parse_transcript(&mut self, source: TranscriptSource) {
        let turns: &[Turn] = match source {
            TranscriptSource::Main => &self.agent.turns,
            TranscriptSource::Subagent(index) => &self.agent.subagents[index].agent.turns,
        };
        let cache = match source {
            TranscriptSource::Main => &mut self.parsed,
            TranscriptSource::Subagent(_) => &mut self.parsed_sub,
        };
        for (index, turn) in turns.iter().enumerate() {
            let text = match turn {
                Turn::User { text, .. } | Turn::Assistant { text, .. } => text.as_str(),
                _ => "",
            };
            let fingerprint = super::markdown::fingerprint(text);
            if cache
                .get(index)
                .is_some_and(|parsed| parsed.fingerprint == fingerprint)
            {
                continue;
            }
            let parsed = ParsedTurn {
                fingerprint,
                blocks: super::markdown::blocks(text),
                laid: super::markdown::Laid::default(),
            };
            match cache.get_mut(index) {
                Some(cached) => *cached = parsed,
                None => cache.push(parsed),
            }
        }
        cache.truncate(turns.len());
    }

    /// The copy button of `turn_index` that is still showing its confirmation, if any.
    fn copied_recently(
        copied: Option<(usize, CopyTarget, u64)>,
        now: u64,
        turn_index: usize,
    ) -> Option<CopyTarget> {
        let (saved, target, at) = copied?;
        (saved == turn_index && now.saturating_sub(at) < COPY_FEEDBACK_MS).then_some(target)
    }

    /// Paint the transcript, answering where each user bubble landed on screen.
    fn transcript(
        &mut self,
        ui: &mut Ui,
        palette: &wassh_core::Palette,
        muted: egui::Color32,
        session: &mut Option<&mut dyn crate::plugin::SessionAccess>,
        source: TranscriptSource,
    ) -> TranscriptReply {
        self.parse_transcript(source);
        // A sub-agent's transcript is read-only: nothing here is edited, stopped or replayed.
        let interactive = source == TranscriptSource::Main;
        let agent = match source {
            TranscriptSource::Main => &self.agent,
            TranscriptSource::Subagent(index) => &self.agent.subagents[index].agent,
        };
        // The parsed turns are lent out beside the agent so the drawn text can keep what it
        // laid out, without borrowing the pane twice.
        let parsed = match source {
            TranscriptSource::Main => &mut self.parsed,
            TranscriptSource::Subagent(_) => &mut self.parsed_sub,
        };
        if agent.turns.is_empty() {
            let empty = if self.providers.is_empty() {
                "No model providers configured yet. Configure one in Options."
            } else if interactive {
                "Ask the agent to help with this session. It can use terminal tools when you approve them."
            } else {
                "This sub-agent has not written anything yet."
            };
            ui.add(egui::Label::new(egui::RichText::new(empty).size(12.0).color(muted)).wrap());
        }
        let mut open = None;
        let mut edit_action = EditAction::None;
        let editing = interactive
            .then(|| self.editing.as_ref().map(|edit| edit.index))
            .flatten();
        let mut bubbles = Vec::new();
        let mut stop_command = false;
        let mut copy_output = None;
        let mut open_subagent = None;
        let running = agent.running_command();
        for (index, turn) in agent.turns.iter().enumerate() {
            match turn {
                Turn::User { meta, .. } => {
                    if editing == Some(index)
                        && let Some(edit) = self.editing.as_mut()
                    {
                        edit_action = prompt_editor(ui, palette, edit);
                    } else {
                        let turn = &mut parsed[index];
                        let version = turn.fingerprint;
                        let reply = user_bubble(
                            ui,
                            palette,
                            &turn.blocks,
                            &mut turn.laid,
                            version,
                            *meta,
                            ("turn", index),
                        );
                        if reply.clicked {
                            open = Some(index);
                        }
                        bubbles.push((index, reply.rect));
                    }
                }
                Turn::Assistant { text, stopped } => {
                    // A reply waiting for its first token, or one that only asked for
                    // tools, has no words to show: no bubble for it.
                    if !text.trim().is_empty() {
                        let turn = &mut parsed[index];
                        let version = turn.fingerprint;
                        ui.push_id(("assistant-turn", index), |ui| {
                            assistant_bubble(ui, palette, &turn.blocks, &mut turn.laid, version);
                        });
                    }
                    if *stopped {
                        ui.label(
                            egui::RichText::new("interrupted")
                                .size(11.0)
                                .italics()
                                .color(muted),
                        );
                    }
                }
                Turn::Tool {
                    name,
                    label,
                    output,
                    failed,
                } => {
                    // A spawn's card reads `spawn <name>`, and the name is a way into the
                    // sub-agent it started.
                    let spawned = (name == super::protocol::TOOL_SPAWN_SUBAGENT)
                        .then(|| spawned_subagent(&agent.subagents, output))
                        .flatten()
                        .map(|(index, sub)| (index, sub.title.as_str()));
                    let reply = tool_card(
                        ui,
                        palette,
                        name,
                        label,
                        output,
                        ToolCardState {
                            failed: *failed,
                            running: running == Some(index),
                            turn_index: index,
                            copied: Self::copied_recently(self.copied, self.agent.now_ms, index),
                            spawned,
                        },
                    );
                    stop_command |= reply.stop;
                    if let Some(index) = reply.open_subagent {
                        open_subagent = Some(index);
                    }
                    if let Some((target, text)) = reply.copy {
                        copy_output = Some((index, target, text));
                    }
                }
                Turn::Script {
                    code,
                    calls,
                    result,
                    failed,
                    console,
                } => {
                    let script_running = matches!(
                        agent.phase,
                        Some(Phase::Running {
                            turn,
                            waiting: Waiting::Script,
                            ..
                        }) if turn == index
                    );
                    if script_card(
                        ui,
                        palette,
                        ScriptCardState {
                            code,
                            calls,
                            result: result.as_deref(),
                            failed: *failed,
                            console,
                            running: script_running,
                            turn_index: index,
                        },
                    ) {
                        stop_command = true;
                    }
                }
                Turn::Denied(reason) => {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(format!("⊘ {reason}"))
                                .size(11.5)
                                .color(to_color32(palette.danger)),
                        )
                        .wrap(),
                    );
                }
                Turn::Question { text, answer } => {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(format!("? {text}"))
                                .size(12.0)
                                .color(to_color32(palette.text)),
                        )
                        .wrap(),
                    );
                    if let Some(answer) = answer {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(answer.as_str())
                                    .size(11.5)
                                    .color(to_color32(palette.accent)),
                            )
                            .wrap(),
                        );
                    }
                }
                Turn::Error(text) => {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(format!("⚠ {text}"))
                                .size(11.5)
                                .color(to_color32(palette.danger)),
                        )
                        .wrap(),
                    );
                }
                Turn::Notice(text) => {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(text.as_str())
                                .size(11.5)
                                .italics()
                                .color(muted),
                        )
                        .wrap(),
                    );
                }
            }
            ui.add_space(TURN_GAP);
        }
        // The reference shows this until the first token of the reply arrives; while a tool
        // is working the same line names the step, so the pane never looks stopped.
        if interactive {
            let line = if self.waiting_for_the_first_token() {
                Some("Thinking")
            } else {
                self.working_on()
            };
            if let Some(line) = line {
                let step = (self.agent.now_ms / THINKING_DOT_MS) as usize;
                let dots: String = ".".repeat(1 + step % THINKING_DOT_COUNT);
                ui.label(
                    egui::RichText::new(format!("{line}{dots}"))
                        .size(12.0)
                        .italics()
                        .color(muted),
                );
            }
        }
        // Clicking a message opens it for editing; the edit itself is sent by the pane.
        if interactive {
            if let Some(index) = open {
                self.edit_prompt(index);
            }
        } else {
            edit_action = EditAction::None;
        }
        let submitted = match edit_action {
            EditAction::Cancel => {
                self.editing = None;
                None
            }
            EditAction::Submit => self.editing.take().map(|edit| (edit.index, edit.text)),
            EditAction::None => None,
        };
        if stop_command && interactive {
            // A command the script is waiting on is cancelled first, so it does not keep
            // going on the host after the run is over.
            self.agent.stop_command(session);
            if matches!(
                self.agent.phase,
                Some(Phase::Running {
                    waiting: Waiting::Script,
                    ..
                })
            ) {
                self.agent.stop();
            }
        }
        if let Some((index, target, text)) = copy_output {
            ui.ctx().copy_text(text);
            self.mark_copied(index, target);
            // Come back once the tick has to turn back into a copy glyph.
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(
                COPY_FEEDBACK_MS,
            ));
        }
        if let Some(index) = open_subagent {
            self.view = ChatView::Subagent(index);
        }
        TranscriptReply {
            bubbles,
            submitted,
        }
    }

    /// Remember that a tool card's copy button confirmed.
    fn mark_copied(&mut self, turn_index: usize, target: CopyTarget) {
        self.copied = Some((turn_index, target, self.agent.now_ms));
    }

    /// Open the prompt at `index` in the transcript, ready to be rewritten.
    fn edit_prompt(&mut self, index: usize) {
        let Some(Turn::User { text, .. }) = self.agent.turns.get(index) else {
            return;
        };
        if self.agent.blocked() {
            self.report_error(EDIT_WHILE_BUSY);
            return;
        }
        if self.summary.take().is_some() {
            self.compact_auto = false;
        }
        self.editing = Some(MessageEdit {
            index,
            text: text.clone(),
            opening: true,
        });
    }

    /// Send `text` in place of the prompt at `index`, dropping everything after it.
    fn replace_prompt(
        &mut self,
        index: usize,
        text: &str,
        settings: &serde_json::Map<String, Value>,
        host: &str,
        environment: &str,
    ) {
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        if self.agent.blocked() {
            self.report_error(EDIT_WHILE_BUSY);
            return;
        }
        if let Err(error) = self.ready() {
            self.report_error(error);
            return;
        }
        if self.agent.rewind_to(index).is_none() {
            self.report_error("Could not edit this message because it is missing from the conversation history.");
            return;
        }
        if self.summary.take().is_some() {
            self.compact_auto = false;
        }
        self.editing = None;
        self.draft.clear();
        self.attachments.clear();
        self.attach_terminal = false;
        self.queued.clear();
        // The files and terminal tail the first version carried are not in the transcript,
        // so the edited prompt goes out as written.
        self.send_message(text, UserMeta::default(), Vec::new(), settings, host, environment);
    }

    /// Draw the popup the tools button opened: what this chat keeps on the turn, and the
    /// environment map when the host allows it.
    fn tools_popover(&mut self, ui: &mut Ui, palette: &Palette) {
        let Some(popup) = self.tools_popup.as_ref() else {
            return;
        };
        let anchor = popup.anchor;
        let loaded: Vec<(&'static str, String)> = self
            .agent
            .loaded
            .names()
            .map(|name| (name, tools::describe(name).unwrap_or_default()))
            .collect();
        let env = self.agent.offers_tool(super::protocol::TOOL_ENV_SCAN);
        let mut dropped: Option<&'static str> = None;
        let mut scan = false;
        let mut deep = false;
        let mut clear = false;
        let mut more = false;
        let area = egui::Area::new(egui::Id::unique("ai-tools-popup"))
            .order(egui::Order::Foreground)
            .fixed_pos(anchor.left_bottom() + egui::Vec2::new(0.0, SCOPE_POPUP_GAP))
            .show(ui.ctx(), |ui| {
                egui::Frame::NONE
                    .fill(to_color32(palette.bg_panel))
                    .stroke(egui::Stroke::new(1.0, to_color32(palette.border)))
                    .corner_radius(egui::CornerRadius::same(RADIUS as u8))
                    .inner_margin(egui::Margin::same(TOOLS_POPUP_PADDING))
                    .show(ui, |ui| {
                        ui.set_width(TOOLS_POPUP_WIDTH);
                        ui.spacing_mut().item_spacing.y = SCOPE_POPUP_GAP;
                        ui.label(
                            egui::RichText::new(TOOLS_TITLE)
                                .size(12.0)
                                .strong()
                                .color(to_color32(palette.text)),
                        );
                        if loaded.is_empty() {
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(TOOLS_EMPTY)
                                        .size(10.0)
                                        .color(to_color32(palette.text_muted)),
                                )
                                .wrap(),
                            );
                        }
                        for (name, description) in &loaded {
                            ui.horizontal(|ui| {
                                if Button::new("Drop")
                                    .compact()
                                    .ghost()
                                    .show(ui, palette)
                                    .clicked()
                                {
                                    dropped = Some(*name);
                                }
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(*name)
                                            .size(10.0)
                                            .color(to_color32(palette.accent)),
                                    )
                                    .wrap(),
                                );
                            });
                            if !description.is_empty() {
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(description)
                                            .size(10.0)
                                            .color(to_color32(palette.text_muted)),
                                    )
                                    .wrap(),
                                );
                            }
                        }
                        if env {
                            ui.separator();
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(self.map_summary())
                                        .size(10.0)
                                        .color(to_color32(palette.text_muted)),
                                )
                                .wrap(),
                            );
                            if self.map_deep.is_some() {
                                more = Button::new(if self.map_more { "Less" } else { "More" })
                                    .compact()
                                    .ghost()
                                    .show(ui, palette)
                                    .clicked();
                                if self.map_more {
                                    for line in self.map_detail_lines() {
                                        ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(line)
                                                    .size(10.0)
                                                    .color(to_color32(palette.text_muted)),
                                            )
                                            .wrap(),
                                        );
                                    }
                                }
                            }
                            ui.horizontal(|ui| {
                                scan = Button::new("Scan")
                                    .compact()
                                    .enabled(self.agent.map_scan.is_none())
                                    .show(ui, palette)
                                    .clicked();
                                deep = Button::new("Map project")
                                    .compact()
                                    .enabled(
                                        self.map_deep.is_none() && self.agent.map_scan.is_none(),
                                    )
                                    .show(ui, palette)
                                    .clicked();
                                clear = Button::new("Clear")
                                    .compact()
                                    .enabled(!self.agent.map.is_empty())
                                    .show(ui, palette)
                                    .clicked();
                            });
                        }
                    });
            });
        if let Some(name) = dropped {
            self.agent.loaded.release_tool(name);
        }
        if clear {
            self.agent.map.clear();
        }
        if scan {
            self.map_rebuild = true;
        }
        if more {
            self.map_more = !self.map_more;
        }
        if deep {
            // A map that is not there yet means the cheap walk comes first; the description
            // follows it.
            if self.agent.map.is_empty() {
                self.map_rebuild = true;
            }
            self.map_deep_wanted = true;
        }
        let rect = area.response.rect;
        let escape = ui.input(|input| input.key_pressed(egui::Key::Escape));
        let pressed_outside = ui.input(|input| {
            input
                .pointer
                .any_pressed()
                .then(|| input.pointer.interact_pos())
                .flatten()
                .is_some_and(|pos| !rect.contains(pos) && !anchor.contains(pos))
        });
        if clear || escape || pressed_outside {
            self.tools_popup = None;
        }
    }

    /// Draw the popup the chat's sub-agent count opened: one row per sub-agent, which shows
    /// its transcript when picked.
    ///
    /// The same cards the list shows under the chat, so a sub-agent reads the same wherever
    /// it is found.
    fn subagents_popover(&mut self, ui: &mut Ui, palette: &Palette) {
        let Some(anchor) = self.subagents_popup else {
            return;
        };
        if self.agent.subagents.is_empty() {
            self.subagents_popup = None;
            return;
        }
        let mut opened = None;
        let area = egui::Area::new(egui::Id::unique("ai-subagents-popup"))
            .order(egui::Order::Foreground)
            .fixed_pos(anchor.left_bottom() + egui::Vec2::new(0.0, SCOPE_POPUP_GAP))
            .show(ui.ctx(), |ui| {
                egui::Frame::NONE
                    .fill(to_color32(palette.bg_panel))
                    .stroke(egui::Stroke::new(1.0, to_color32(palette.border)))
                    .corner_radius(egui::CornerRadius::same(RADIUS as u8))
                    .inner_margin(egui::Margin::same(TOOLS_POPUP_PADDING))
                    .show(ui, |ui| {
                        ui.set_width(TOOLS_POPUP_WIDTH);
                        ui.spacing_mut().item_spacing.y = SCOPE_POPUP_GAP;
                        ui.label(
                            egui::RichText::new(SUBAGENTS_TITLE)
                                .size(12.0)
                                .strong()
                                .color(to_color32(palette.text)),
                        );
                        for (index, sub) in self.agent.subagents.iter().enumerate() {
                            let card = subagent_row(ui, palette, sub);
                            let row = ui.interact(
                                card,
                                ui.make_persistent_id(("ai-subagent-pick", index)),
                                egui::Sense::click(),
                            );
                            if row.hovered() {
                                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                            }
                            if row.clicked() {
                                opened = Some(index);
                            }
                        }
                    });
            });
        if let Some(index) = opened {
            self.view = ChatView::Subagent(index);
        }
        let rect = area.response.rect;
        let escape = ui.input(|input| input.key_pressed(egui::Key::Escape));
        let pressed_outside = ui.input(|input| {
            input
                .pointer
                .any_pressed()
                .then(|| input.pointer.interact_pos())
                .flatten()
                .is_some_and(|pos| !rect.contains(pos) && !anchor.contains(pos))
        });
        if opened.is_some() || escape || pressed_outside {
            self.subagents_popup = None;
        }
    }

    /// Run the mapping pass a tool answer asked for, and take in the one that finished.
    ///
    /// The files are already listed cheaply; this spends a sub-agent on describing what is
    /// in them and what they connect to, so later questions cost neither host calls nor
    /// tokens. One pass at a time, and only while a model is configured.
    fn poll_map_deep(
        &mut self,
        settings: &serde_json::Map<String, Value>,
        host: &str,
        environment: &str,
    ) {
        if let Some(run) = &self.map_deep {
            let known = self.agent.subagents.get(run.subagent);
            let finished = known.is_some_and(|sub| sub.end.is_some());
            // A run whose sub-agent went away with its chat is dropped rather than left to
            // block every later pass.
            if known.is_none() || finished {
                let run = self.map_deep.take().unwrap_or_else(|| unreachable!("just matched"));
                if finished {
                    let answer = self.agent.subagents[run.subagent].answer_full();
                    let files = super::map::parse_mapped(&answer);
                    if files.is_empty() {
                        self.report_map_empty(&run, &answer, settings, host, environment);
                        return;
                    }
                    let described =
                        self.agent
                            .map
                            .merge_summaries(&run.root, self.agent.now_ms, &files);
                    if described > 0 {
                        let notice = MAP_READY_NOTICE
                            .replace("{described}", &described.to_string())
                            .replace("{root}", &run.root);
                        self.show_map_ready(&notice);
                        // A run in flight carries the news into its next request.
                        if self.agent.blocked() {
                            self.agent.inject_user(&notice, UserMeta::default());
                        }
                    }
                }
            }
        }
        // A pass needs a map to describe. What asks for one — a tool answered from the map,
        // or the popup — starts the walk itself when the tree has not been walked yet, and
        // the pass follows it.
        let wanted =
            self.map_deep_wanted || self.agent.deep_map_wanted() || self.map_pass_after_scan;
        if self.map_deep.is_some() || !wanted {
            return;
        }
        if self.agent.map_scan.is_some() {
            self.map_pass_after_scan = true;
            return;
        }
        if self.agent.map.is_empty() {
            // Walk the folder once per request; a tree that really holds nothing is not
            // walked again and again.
            if !self.map_pass_after_scan {
                self.map_pass_after_scan = true;
                self.map_rebuild = true;
            }
            return;
        }
        self.map_deep_wanted = false;
        self.agent.clear_deep_map_wanted();
        self.map_pass_after_scan = false;
        let root = match self.agent.map.root.is_empty() {
            true => self.agent.cwd.clone(),
            false => self.agent.map.root.clone(),
        };
        let prompt = MAP_TASK
            .replace("{root}", &root)
            .replace("{files}", &super::map::MAX_MAPPED_FILES.to_string());
        let index = self.agent.begin_subagent(MAP_SUBAGENT_TITLE, &prompt, &[]);
        match self.request_for(Some(index), settings, host, environment) {
            Some(request) => {
                if let Some(sub) = self.agent.subagents.get_mut(index) {
                    sub.agent.start(request);
                }
                self.map_deep = Some(MapRun {
                    subagent: index,
                    root,
                    started: self.agent.now_ms,
                    attempts: 1,
                });
            }
            None => {
                // No model to do it; the next tool call asks again once one is configured.
                self.agent.subagents.pop();
            }
        }
    }

    /// Say in the transcript why a mapping pass described nothing, asking the model again
    /// while it still has an attempt left.
    fn report_map_empty(
        &mut self,
        run: &MapRun,
        answer: &str,
        settings: &serde_json::Map<String, Value>,
        host: &str,
        environment: &str,
    ) {
        let answered = self
            .agent
            .subagents
            .get(run.subagent)
            .is_some_and(|sub| sub.state() == SubagentState::Done);
        if answered && run.attempts < MAP_ATTEMPTS {
            if let Some(sub) = self.agent.subagents.get_mut(run.subagent) {
                sub.end = None;
                sub.agent.push_user(MAP_REPAIR_TASK, UserMeta::default());
            }
            let request = self.request_for(Some(run.subagent), settings, host, environment);
            if let Some(request) = request {
                self.agent.subagents[run.subagent].agent.start(request);
                self.map_deep = Some(MapRun {
                    subagent: run.subagent,
                    root: run.root.clone(),
                    started: run.started,
                    attempts: run.attempts + 1,
                });
                self.show_map_ready(MAP_RETRY_NOTICE);
                return;
            }
        }
        let said = answer.lines().next().unwrap_or_default().trim();
        let notice = match said.is_empty() {
            true => MAP_EMPTY_NOTICE.to_owned(),
            false => format!("{MAP_EMPTY_NOTICE} It said: {said}"),
        };
        self.show_map_ready(&notice);
    }

    /// Report a mapping pass in the transcript, in place of the sub-agent's raw JSON answer.
    fn show_map_ready(&mut self, notice: &str) {
        let finished = format!("Sub-agent \"{MAP_SUBAGENT_TITLE}\" finished:");
        let raw = self.agent.turns.iter_mut().rev().find_map(|turn| match turn {
            Turn::Notice(text) if text.starts_with(&finished) => Some(text),
            _ => None,
        });
        match raw {
            Some(text) => *text = notice.to_owned(),
            None => self.agent.turns.push(Turn::Notice(notice.to_owned())),
        }
    }

    /// One line about the map for its scope popup.
    fn map_summary(&self) -> String {
        if let Some(root) = &self.agent.map_scan {
            return match root.trim().is_empty() {
                true => "Scanning the project root the host finds…".to_owned(),
                false => format!("Scanning {root}…"),
            };
        }
        if let Some(run) = &self.map_deep {
            let doing = match self.agent.subagents.get(run.subagent) {
                Some(sub) => map_activity(sub),
                None => "finishing".to_owned(),
            };
            return format!("Describing {}: {doing}", run.root);
        }
        if self.agent.map.is_empty() {
            return format!(
                "Nothing mapped yet. A scan starts at the project root above {}.",
                self.agent.cwd
            );
        }
        let map = &self.agent.map;
        let described = match map.summarised() {
            0 => "no summaries".to_owned(),
            count => format!("{count} described"),
        };
        format!(
            "Graph: {} files under {} ({}, {described}), built {} min ago",
            map.len(),
            map.root,
            if map.truncated { "capped" } else { "complete" },
            map.age_minutes(self.agent.now_ms)
        )
    }

    /// What the mapping pass has done so far, newest last, for the popup's detail view.
    fn map_detail_lines(&self) -> Vec<String> {
        let Some(run) = &self.map_deep else {
            return Vec::new();
        };
        let Some(sub) = self.agent.subagents.get(run.subagent) else {
            return Vec::new();
        };
        let mut calls = 0;
        let mut lines = Vec::new();
        for turn in &sub.agent.turns {
            if let Turn::Tool {
                name, label, failed, ..
            } = turn
            {
                calls += 1;
                let text = if label.is_empty() { name } else { label };
                lines.push(if *failed {
                    format!("{text} (failed)")
                } else {
                    text.clone()
                });
                if lines.len() > MAP_DETAIL_LINES {
                    lines.remove(0);
                }
            }
        }
        let count = match calls {
            1 => "1 call".to_owned(),
            total => format!("{total} calls"),
        };
        let elapsed = elapsed_text(self.agent.now_ms.saturating_sub(run.started));
        lines.insert(0, format!("{count} in {elapsed}"));
        lines
    }

    /// Draw the list of earlier chats, newest first, and open the one the user picks.
    fn chat_list(&mut self, ui: &mut Ui, palette: &wassh_core::Palette, muted: egui::Color32) {
        // The chat the pane is in has not been filed yet — it only is when it is left — so the
        // list would otherwise be missing the newest chat of all until the user went into
        // another one. It is drawn as the first row, and opening it simply goes back.
        let title = self.title();
        let live = (!self.agent.turns.is_empty()).then(|| ChatSummary {
            title: &title,
            activity: chat_activity(&self.agent, &self.queued, self.summary.is_some()),
            turns: self.agent.turns.len(),
            model: &self.model,
            cwd: &self.agent.cwd,
            subagents: &self.agent.subagents,
            spent: !self.agent.usage.calls.is_empty()
                || self
                    .agent
                    .subagents
                    .iter()
                    .any(|sub| !sub.agent.usage.calls.is_empty()),
        });
        if self.chats.is_empty() && live.is_none() {
            ui.add(
                egui::Label::new(
                    egui::RichText::new(CHAT_LIST_EMPTY)
                        .size(CHAT_TITLE_TEXT_SIZE)
                        .color(muted),
                )
                .wrap(),
            );
            return;
        }
        let mut open = None;
        let mut open_subagent = None;
        let mut open_stats = None;
        let mut toggled = None;
        let mut renaming_started = None;
        let mut live_reply = ChatRowReply::default();
        let live_created = self.created;
        // Read before the row is lent to the closure, so naming a chat can borrow the chats.
        let live_present = live.is_some();
        // The field being typed into, lent to the list so the borrow of one field does not
        // block the others.
        let mut renaming = self.renaming.take();
        let mut rename_action = RenameAction::None;
        egui::ScrollArea::vertical()
            .id_salt("ai-chats")
            .max_height(ui.available_height())
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for entry in chat_order(&self.chats, live_present.then_some(live_created)) {
                    match entry {
                        None => {
                            let Some(live) = &live else {
                                continue;
                            };
                            if let Some(field) = renaming
                                .as_mut()
                                .filter(|rename| rename.target == RenameTarget::Live)
                            {
                                rename_action = rename_row(ui, palette, field);
                            } else {
                                let expanded = self.expanded_chats.contains(&live_created);
                                live_reply = chat_row(ui, palette, live, expanded);
                            }
                        }
                        Some(index) => {
                            let chat = &self.chats[index];
                            if let Some(field) = renaming
                                .as_mut()
                                .filter(|rename| rename.target == RenameTarget::Filed(chat.created))
                            {
                                rename_action = rename_row(ui, palette, field);
                                continue;
                            }
                            let expanded = self.expanded_chats.contains(&chat.created);
                            let row = chat_row(ui, palette, &chat.summary(), expanded);
                            if row.open {
                                open = Some(index);
                            }
                            if row.rename {
                                renaming_started = Some(Rename {
                                    target: RenameTarget::Filed(chat.created),
                                    text: chat.title.clone(),
                                    opening: true,
                                });
                            }
                            if row.toggle {
                                toggled = Some(chat.created);
                            }
                            if let Some(position) = row.subagent {
                                open_subagent = Some((index, position));
                            }
                            if row.stats {
                                open_stats = Some(index);
                            }
                        }
                    }
                }
            });
        if let Some(started) = renaming_started {
            renaming = Some(started);
        } else if live_reply.rename {
            renaming = Some(Rename {
                target: RenameTarget::Live,
                text: title.clone(),
                opening: true,
            });
        }
        match rename_action {
            RenameAction::Save => {
                if let Some(field) = &renaming {
                    let name = field.text.trim().to_owned();
                    if !name.is_empty() {
                        self.name_chat(field.target, name);
                    }
                }
                renaming = None;
            }
            RenameAction::Cancel => renaming = None,
            RenameAction::None => {}
        }
        self.renaming = renaming;
        let toggled = toggled.or((live_reply.toggle && live_present).then_some(live_created));
        if let Some(created) = toggled
            && !self.expanded_chats.remove(&created)
        {
            self.expanded_chats.insert(created);
        }
        if let Some(index) = open_stats {
            self.view = ChatView::Stats(Some(index));
        } else if live_reply.stats {
            self.view = ChatView::Stats(None);
        } else if let Some((index, subagent)) = open_subagent {
            // Opening the parent puts its sub-agents back in the pane, in the same order.
            self.open_chat(index);
            if subagent < self.agent.subagents.len() {
                self.view = ChatView::Subagent(subagent);
            }
        } else if let Some(position) = live_reply.subagent {
            if position < self.agent.subagents.len() {
                self.view = ChatView::Subagent(position);
            }
        } else if let Some(index) = open {
            self.open_chat(index);
        } else if live_reply.open {
            self.view = ChatView::Chat;
        }
    }

    /// Name a chat, and stop asking the model to digest it: the name is the user's now.
    fn name_chat(&mut self, target: RenameTarget, title: String) {
        match target {
            RenameTarget::Live => {
                self.generated_title = Some(title);
                self.title_prompt = None;
                self.title_job = None;
            }
            RenameTarget::Filed(created) => {
                if let Some(chat) = self
                    .chats
                    .iter_mut()
                    .find(|chat| chat.created == created)
                {
                    chat.title = title;
                    chat.title_prompt = None;
                    chat.title_job = None;
                }
            }
        }
    }

    /// Draw the newest message that scrolled past the top of `viewport` again, pinned there.
    ///
    /// A pinned copy is opaque, so the transcript scrolls under it. Coming back into view
    /// releases it, and the message before it takes its place.
    fn pinned_bubble(
        &mut self,
        ui: &mut Ui,
        palette: &wassh_core::Palette,
        viewport: egui::Rect,
        bubbles: &[(usize, egui::Rect)],
    ) -> Option<PinnedBubble> {
        self.parse_transcript(TranscriptSource::Main);
        let (index, _) = bubbles
            .iter()
            .rev()
            .find(|(_, rect)| rect.top() < viewport.top())?;
        let Some(Turn::User { meta, .. }) = self.agent.turns.get(*index) else {
            return None;
        };
        let mut pinned = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(viewport)
                .layout(egui::Layout::top_down(egui::Align::Min)),
        );
        pinned.set_clip_rect(viewport);
        let reply = egui::Frame::new()
            .fill(to_color32(palette.bg_panel))
            .show(&mut pinned, |ui| {
                // The backdrop spans the whole transcript, so nothing shows beside the
                // pinned bubble where it scrolls underneath.
                ui.set_min_width(ui.available_width());
                let turn = &mut self.parsed[*index];
                let version = turn.fingerprint;
                user_bubble(
                    ui,
                    palette,
                    &turn.blocks,
                    &mut turn.laid,
                    version,
                    *meta,
                    ("pinned", *index),
                )
                .clicked
            })
            .inner;
        Some(PinnedBubble {
            index: *index,
            clicked: reply,
        })
    }
}

/// The button that leaves a chat for the list.
///
/// The arrow is drawn rather than typed: a glyph like "◀" comes out of whichever font
/// claims it, which is how it ends up in the wrong size and colour.
fn back_button(ui: &mut Ui, palette: &Palette) -> bool {
    let (rect, response) = ui.allocate_exact_size(
        egui::Vec2::splat(BACK_BUTTON_SIZE),
        egui::Sense::click(),
    );
    let hovered = response.hovered();
    if hovered {
        ui.painter()
            .rect_filled(rect, RADIUS, to_color32(palette.bg_panel_2));
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let colour = to_color32(if hovered {
        palette.text
    } else {
        palette.text_muted
    });
    let stroke = egui::Stroke::new(BACK_ARROW_WIDTH, colour);
    let centre = rect.center();
    let tip = centre - egui::Vec2::new(BACK_ARROW_SHAFT, 0.0);
    ui.painter().line_segment(
        [centre + egui::Vec2::new(BACK_ARROW_SHAFT, 0.0), tip],
        stroke,
    );
    for side in [-1.0, 1.0] {
        ui.painter().line_segment(
            [tip, tip + egui::Vec2::new(BACK_ARROW_HEAD, side * BACK_ARROW_HEAD)],
            stroke,
        );
    }
    response.clicked()
}

/// What one row of the chat list shows.
///
/// The list draws the chat the pane is in as well as the filed ones, so the row takes what
/// both can answer rather than a [`StoredChat`] the open chat does not have.
struct ChatSummary<'a> {
    /// Its title.
    title: &'a str,
    activity: Option<(&'static str, bool)>,
    /// How many turns it holds.
    turns: usize,
    /// The model it used.
    model: &'a str,
    /// The directory it ended in.
    cwd: &'a str,
    /// Sub-agents it started.
    subagents: &'a [Subagent],
    /// Whether anything was spent on it, which is what the numbers card needs.
    spent: bool,
}

/// A filed chat as stored in the conversation document and shared with other panels.
fn stored_chat_json(chat: &StoredChat) -> Value {
    json!({
        "title": chat.title,
        "created": chat.created,
        "cwd": chat.agent.cwd,
        "model": chat.model,
        "provider": chat.provider,
        "turns": turns_to_json(&chat.agent.turns),
        "history": history_to_json(&chat.agent.history),
        "subagents": subagents_to_json(&chat.agent.subagents),
        "compacted": chat.agent.compacted,
        "loaded": chat.agent.loaded.to_json(),
        "planMode": chat.agent.plan,
        "planText": chat.agent.plan_text,
        "planName": chat.agent.plan_name,
        "planTitle": chat.agent.plan_title,
        "usage": chat.agent.usage.to_json()
    })
}

/// Read a filed chat back from the conversation document or the shared store.
fn stored_chat_from_json(chat: &Value, fallback_created: u64) -> StoredChat {
    let turns = chat["turns"]
        .as_array()
        .map(|turns| turns_from_json(turns))
        .unwrap_or_default();
    let stored_title = chat["title"].as_str().unwrap_or_default();
    let digest = is_digest(stored_title, &turns);
    let title = if digest {
        stored_title.to_owned()
    } else {
        prompt_title(&turns).unwrap_or_else(|| DEFAULT_CHAT_TITLE.to_owned())
    };
    let title_prompt = (!digest)
        .then(|| first_prompt(&turns).map(str::to_owned))
        .flatten();
    let mut agent = Agent::new();
    agent.cwd = chat["cwd"].as_str().unwrap_or("/").to_owned();
    agent.turns = turns;
    agent.history = chat["history"]
        .as_array()
        .map(|history| history_from_json(history))
        .unwrap_or_default();
    agent.compacted = match &chat["compacted"] {
        Value::Array(sections) => sections
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        Value::String(section) => vec![section.clone()],
        _ => Vec::new(),
    };
    agent.loaded = Loaded::from_json(chat.get("loaded"));
    agent.plan = chat["planMode"].as_bool().unwrap_or(false);
    agent.plan_text = chat["planText"].as_str().unwrap_or_default().to_owned();
    agent.plan_name = chat["planName"].as_str().unwrap_or_default().to_owned();
    agent.plan_title = chat["planTitle"].as_str().unwrap_or_default().to_owned();
    agent.usage = UsageLog::from_json(chat.get("usage"));
    agent.adopt_subagents(subagents_from_json(chat.get("subagents")));
    StoredChat {
        title,
        // A file written before chats carried their start keeps the order it stored them in;
        // 0 stays free for "not stamped yet".
        created: chat["created"].as_u64().unwrap_or(fallback_created),
        title_prompt,
        model: chat["model"].as_str().unwrap_or_default().to_owned(),
        provider: chat["provider"].as_str().unwrap_or_default().to_owned(),
        agent,
        ..StoredChat::default()
    }
}

/// A fingerprint of a chat's persisted contents, for sharing and change detection.
fn chat_fields_stamp(title: &str, created: u64, model: &str, provider: &str, agent: &Agent) -> u64 {
    use std::hash::{Hash as _, Hasher as _};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    title.hash(&mut hasher);
    created.hash(&mut hasher);
    model.hash(&mut hasher);
    provider.hash(&mut hasher);
    agent.cwd.hash(&mut hasher);
    agent.plan.hash(&mut hasher);
    agent.plan_text.hash(&mut hasher);
    agent.plan_name.hash(&mut hasher);
    agent.plan_title.hash(&mut hasher);
    agent.turns.len().hash(&mut hasher);
    agent.turns.last().map(turn_stamp).hash(&mut hasher);
    agent.history.len().hash(&mut hasher);
    agent.compacted.len().hash(&mut hasher);
    agent.usage.calls.len().hash(&mut hasher);
    agent.subagents.len().hash(&mut hasher);
    for sub in &agent.subagents {
        sub.agent.turns.len().hash(&mut hasher);
        sub.agent.turns.last().map(turn_stamp).hash(&mut hasher);
        sub.agent.usage.calls.len().hash(&mut hasher);
    }
    hasher.finish()
}

fn stored_chat_stamp(chat: &StoredChat) -> u64 {
    chat_fields_stamp(
        &chat.title,
        chat.created,
        &chat.model,
        &chat.provider,
        &chat.agent,
    )
}

fn chat_needs_stream_throttle(chat: &StoredChat) -> bool {
    matches!(chat.agent.phase, Some(Phase::Streaming { .. }))
        || chat.agent.subagents_running() > 0
}

impl StoredChat {
    fn needs_poll(&self) -> bool {
        agent_needs_poll(&self.agent, &self.queued)
            || self.has_background_summary()
            || self.map_rebuild
            || self.map_deep_wanted
            || self.map_deep.is_some()
            || self.agent.deep_map_wanted()
    }

    fn has_background_summary(&self) -> bool {
        self.summary
            .as_ref()
            .is_some_and(|(mode, _, _)| *mode != SummaryMode::Transfer)
    }

    fn in_flight(&self) -> bool {
        self.agent.blocked()
            || self.agent.pending()
            || self.agent.subagents_running() > 0
            || self.agent.background_running()
            || self.summary.is_some()
            || self.agent.map_scan.is_some()
            || !self.queued.is_empty()
    }

    /// The row a filed chat shows.
    fn summary(&self) -> ChatSummary<'_> {
        ChatSummary {
            title: &self.title,
            activity: chat_activity(&self.agent, &self.queued, self.summary.is_some()),
            turns: self.agent.turns.len(),
            model: &self.model,
            cwd: &self.agent.cwd,
            subagents: &self.agent.subagents,
            spent: !self.agent.usage.calls.is_empty()
                || self.agent.subagents.iter().any(|sub| !sub.agent.usage.calls.is_empty()),
        }
    }
}

fn agent_needs_poll(agent: &Agent, queued: &[Queued]) -> bool {
    let answering = agent.needs_user()
        || matches!(agent.host_card(), Some((HostCard::Password, _)));
    (!answering && agent.pending())
        || agent.subagents_running() > 0
        || agent.background_needs_poll()
        || agent.map_scan.is_some()
        || (!agent.blocked() && !queued.is_empty())
}

fn chat_activity(agent: &Agent, queued: &[Queued], summarizing: bool) -> Option<(&'static str, bool)> {
    if agent.needs_user()
        || matches!(agent.host_card(), Some((HostCard::Password, _)))
        || agent.waiting_subagent().is_some()
        || agent.waiting_background().is_some()
    {
        Some(("Needs an answer", true))
    } else if summarizing || agent_needs_poll(agent, queued) {
        Some(("Running", false))
    } else {
        None
    }
}

/// How many sub-agents a chat started, as its card and its header say it.
fn subagent_note(count: usize) -> String {
    format!("{count} sub-agent{}", if count == 1 { "" } else { "s" })
}

/// The sub-agent a `spawn_subagent` card started, if it is still with the chat.
///
/// Its id is in what the call answered with, so the card leads to the very sub-agent it
/// started even when two of them were given the same name.
fn spawned_subagent<'a>(subagents: &'a [Subagent], output: &str) -> Option<(usize, &'a Subagent)> {
    subagents
        .iter()
        .enumerate()
        .find(|(_, sub)| output.contains(&format!("({})", sub.id)))
}

/// One sub-agent card under its chat: name, state and how much it has written.
///
/// The card it sits in decides what a click means, so this paints only and reports where it
/// landed: a row inside a clickable card cannot win the pointer on its own.
fn subagent_row(ui: &mut Ui, palette: &Palette, sub: &Subagent) -> egui::Rect {
    let state = sub.state();
    let (badge, colour) = match state {
        SubagentState::Running => ("running", palette.accent),
        SubagentState::NeedsAnswer => ("needs answer", palette.danger),
        SubagentState::Done => ("done", palette.text_muted),
        SubagentState::Failed => ("failed", palette.danger),
        SubagentState::Stopped => ("stopped", palette.text_muted),
    };
    let rect = egui::Frame::NONE
        .fill(to_color32(palette.bg_panel))
        .stroke(egui::Stroke::new(1.0, to_color32(palette.border)))
        .corner_radius(RADIUS)
        .inner_margin(egui::Margin::symmetric(CHAT_ROW_PADDING as i8, 6))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(match sub.bot_name() {
                        Some(bot) => format!("\u{21b3} {} \u{00b7} {bot}", sub.title),
                        None => format!("\u{21b3} {}", sub.title),
                    })
                    .size(CHAT_TITLE_TEXT_SIZE)
                    .color(to_color32(palette.text)),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(egui::RichText::new(badge).size(10.0).color(to_color32(colour)));
                });
            });
        })
        .response
        .rect;
    ui.allocate_exact_size(
        egui::Vec2::new(ui.available_width(), 4.0),
        egui::Sense::hover(),
    );
    rect
}

/// What one chat card in the list reported.
#[derive(Default)]
struct ChatRowReply {
    /// The card itself was clicked: open the chat.
    open: bool,
    /// "Rename" was clicked: name this chat.
    rename: bool,
    /// The usage note was clicked: show what this chat cost.
    stats: bool,
    /// The sub-agent note was clicked: show or hide the sub-agent cards.
    toggle: bool,
    /// One of the expanded sub-agent cards was clicked.
    subagent: Option<usize>,
}

/// One chat card: title, a compact stats line, and its sub-agents behind a note.
///
/// A chat with sub-agents says how many there are in one clickable line instead of listing
/// them: the list stays one card per conversation until the user asks to look inside.
fn chat_row(
    ui: &mut Ui,
    palette: &Palette,
    chat: &ChatSummary<'_>,
    expanded: bool,
) -> ChatRowReply {
    let mut reply = ChatRowReply::default();
    let mut title_rect = None;
    let mut note_rect = None;
    let mut stats_rect = None;
    let mut rename_rect = None;
    let mut sub_rects: Vec<(usize, egui::Rect)> = Vec::new();
    let response = egui::Frame::NONE
        .fill(to_color32(palette.bg_panel_2))
        .stroke(egui::Stroke::new(1.0, to_color32(palette.border)))
        .corner_radius(RADIUS)
        .inner_margin(egui::Margin::symmetric(CHAT_ROW_PADDING as i8, 8))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.vertical(|ui| {
                ui.horizontal(|ui| {
                    // The title is the card's rename handle, not selectable text: a text
                    // cursor over it promises a selection the card cannot give, and the
                    // label's own sense would take the click the card needs.
                    title_rect = Some(
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(chat.title)
                                    .size(CHAT_TITLE_TEXT_SIZE)
                                    .strong()
                                    .color(to_color32(palette.text)),
                            )
                            .selectable(false),
                        )
                        .rect,
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        // A chat's numbers are one click away, on every chat that has any: a
                        // card is a place to look from, not only one to open.
                        if chat.spent {
                            stats_rect = Some(
                                ui.label(
                                    egui::RichText::new(USAGE_LABEL)
                                        .size(10.0)
                                        .color(to_color32(palette.accent)),
                                )
                                .rect,
                            );
                        }
                        rename_rect = Some(
                            ui.label(
                                egui::RichText::new(CHAT_RENAME_LABEL)
                                    .size(10.0)
                                    .color(to_color32(palette.accent)),
                            )
                            .rect,
                        );
                    });
                });
                ui.add_space(4.0);
                if let Some((label, needs_answer)) = chat.activity {
                    let color = if needs_answer { palette.danger } else { palette.accent };
                    ui.label(egui::RichText::new(label).size(FOOTER_TEXT_SIZE).color(to_color32(color)));
                }
                let turns = chat.turns;
                let model = if chat.model.trim().is_empty() {
                    "No model"
                } else {
                    chat.model
                };
                let cwd = if chat.cwd.trim().is_empty() {
                    "/"
                } else {
                    chat.cwd
                };
                ui.label(
                    egui::RichText::new(format!(
                        "{} turn{} · {} · {}",
                        turns,
                        if turns == 1 { "" } else { "s" },
                        model,
                        cwd
                    ))
                    .size(10.0)
                    .color(to_color32(palette.text_muted)),
                );
                if chat.subagents.is_empty() {
                    return;
                }
                ui.add_space(4.0);
                let note = subagent_note(chat.subagents.len());
                note_rect = Some(
                    ui.label(
                        egui::RichText::new(note)
                            .size(10.0)
                            .color(to_color32(palette.accent)),
                    )
                    .rect,
                );
                if !expanded {
                    return;
                }
                ui.add_space(4.0);
                for (position, sub) in chat.subagents.iter().enumerate() {
                    sub_rects.push((position, subagent_row(ui, palette, sub)));
                }
            });
        })
        .response;
    ui.allocate_exact_size(
        egui::Vec2::new(ui.available_width(), 8.0),
        egui::Sense::hover(),
    );
    // The card is clickable as a whole, which puts it above the note and the sub-agent cards
    // in the pointer order, so where the press landed decides what it meant.
    let card = response.interact(egui::Sense::click());
    let clicked = card.clicked();
    let pointer = ui.ctx().input(|input| input.pointer.interact_pos());
    if let Some(pos) = pointer {
        if title_rect.is_some_and(|rect| rect.contains(pos)) {
            // A click on the title is the first half of a double click, so it must not open
            // the chat: the second one has to land on the same title to rename it. egui
            // counts two clicks that follow another one closely as the end of a triple
            // click, which is what a title clicked just after the back button gets.
            reply.rename = card.double_clicked() || card.triple_clicked();
            return reply;
        }
        let over_note = note_rect.is_some_and(|rect| rect.contains(pos));
        let over_stats = stats_rect.is_some_and(|rect| rect.contains(pos));
        let over_rename = rename_rect.is_some_and(|rect| rect.contains(pos));
        let over_sub = sub_rects.iter().find(|(_, rect)| rect.contains(pos));
        if over_note || over_stats || over_rename || over_sub.is_some() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        if clicked {
            match (over_stats, over_rename, over_note, over_sub) {
                (true, _, _, _) => reply.stats = true,
                (_, true, _, _) => reply.rename = true,
                (_, _, true, _) => reply.toggle = true,
                (_, _, _, Some((position, _))) => reply.subagent = Some(*position),
                _ => reply.open = true,
            }
        }
    }
    reply
}

/// The answer a title worker has given, once it has one.
fn title_answer(job: &TitleJob) -> Option<Result<String, String>> {
    match job.try_recv() {
        Ok(answer) => Some(answer),
        Err(std::sync::mpsc::TryRecvError::Disconnected) => {
            Some(Err("The chat title worker stopped.".to_owned()))
        }
        Err(std::sync::mpsc::TryRecvError::Empty) => None,
    }
}

/// The title a model's answer asks for, tidied and cut to length.
fn digest_title(answer: Result<String, String>) -> Option<String> {
    let answer = answer.ok()?;
    let title = answer
        .lines()
        .next()
        .unwrap_or_default()
        .trim()
        .trim_matches(['"', '\''])
        .trim();
    if title.is_empty() {
        return None;
    }
    let too_long = title.chars().count() > TITLE_MAX_CHARS;
    let mut title: String = title.chars().take(TITLE_MAX_CHARS).collect();
    if too_long {
        title.push('…');
    }
    Some(title)
}

/// The first prompt of a conversation.
fn first_prompt(turns: &[Turn]) -> Option<&str> {
    turns.iter().find_map(|turn| match turn {
        Turn::User { text, .. } if !text.trim().is_empty() => Some(text.trim()),
        _ => None,
    })
}

/// A title as the pane used to take it from the prompt, so a stored one is told apart
/// from a digest and asked for again.
fn prompt_title(turns: &[Turn]) -> Option<String> {
    let prompt = first_prompt(turns)?;
    // On one line: a prompt is often several, and a row names a chat, not repeats it.
    let prompt = prompt.split_whitespace().collect::<Vec<_>>().join(" ");
    let too_long = prompt.chars().count() > TITLE_MAX_CHARS;
    let mut title: String = prompt.chars().take(TITLE_MAX_CHARS).collect();
    if too_long {
        title.push('…');
    }
    Some(title)
}

/// Whether a stored title came from the model rather than from the first prompt.
fn is_digest(stored: &str, turns: &[Turn]) -> bool {
    !stored.trim().is_empty()
        && stored != DEFAULT_CHAT_TITLE
        && Some(stored) != prompt_title(turns).as_deref()
}

/// The chat list's order: creation order, newest first, including the open chat.
fn chat_order(chats: &[StoredChat], live: Option<u64>) -> Vec<Option<usize>> {
    let mut order: Vec<Option<usize>> = (0..chats.len()).map(Some).collect();
    if live.is_some() {
        order.push(None);
    }
    order.sort_by_key(|entry| match entry {
        Some(index) => (chats[*index].created, *index),
        None => (live.unwrap_or_default(), usize::MAX),
    });
    order.reverse();
    order
}

/// What a mapping sub-agent is doing now, in one line.
fn map_activity(sub: &Subagent) -> String {
    match sub.state() {
        SubagentState::NeedsAnswer => return "waiting for your answer".to_owned(),
        SubagentState::Running => {}
        state => return state.label().to_owned(),
    }
    match &sub.agent.phase {
        Some(Phase::Running { turn, .. }) => match sub.agent.turns.get(*turn) {
            Some(Turn::Tool { label, .. }) if !label.is_empty() => label.clone(),
            Some(Turn::Tool { name, .. }) => name.clone(),
            _ => "running a tool".to_owned(),
        },
        Some(Phase::Streaming { .. }) => "writing its answer".to_owned(),
        _ => "working".to_owned(),
    }
}

/// The head of a queued message, as its row in the composer shows it.
fn queue_preview(text: &str) -> String {
    if text.chars().count() <= QUEUE_PREVIEW_MAX_CHARS {
        return text.to_owned();
    }
    let head: String = text.chars().take(QUEUE_PREVIEW_MAX_CHARS).collect();
    format!("{head}…")
}

/// How long something took, as the popup says it.
fn elapsed_text(ms: u64) -> String {
    let seconds = ms / MILLIS_PER_SECOND;
    match seconds / SECONDS_PER_MINUTE {
        0 => format!("{seconds} s"),
        minutes => format!("{minutes} min"),
    }
}

/// A dropdown that never grows past `width`: a long label is cropped rather than
/// pushing whatever follows it out of the row.
fn cropped_select<T: Clone + PartialEq>(
    ui: &mut Ui,
    id: &str,
    selected: &T,
    options: &[(T, &str)],
    width: f32,
) -> Option<T> {
    let height = ui.spacing().interact_size.y;
    let (rect, _) = ui.allocate_exact_size(egui::Vec2::new(width, height), egui::Sense::hover());
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(rect)
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    child.shrink_clip_rect(rect);
    select_width(&mut child, id, selected, options, width)
}

/// What a drawn user bubble reports back.
struct BubbleReply {
    /// The bubble was clicked, asking to edit the prompt.
    clicked: bool,
    /// Where the bubble landed on screen.
    rect: egui::Rect,
}

/// A message drawn again at the top of the transcript.
struct PinnedBubble {
    /// Index of the message in the transcript.
    index: usize,
    /// The pinned copy was clicked, asking to edit the prompt.
    clicked: bool,
}

/// What the transcript reports after a frame: where each prompt landed, and the edited
/// prompt the pane still has to send.
#[derive(Default)]
struct TranscriptReply {
    /// Screen rect of every user bubble drawn.
    bubbles: Vec<(usize, egui::Rect)>,
    /// The edited prompt waiting to go out, as turn index and text.
    submitted: Option<(usize, String)>,
}

/// A chat whose title is being renamed.
struct Rename {
    /// Which chat it names.
    target: RenameTarget,
    /// What the field holds.
    text: String,
    /// Whether the field still has to take the keyboard.
    opening: bool,
}

/// Which chat a rename is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RenameTarget {
    /// The conversation the pane is in.
    Live,
    /// A filed chat, by when it was started.
    Filed(u64),
}

/// What the title field did this frame.
enum RenameAction {
    /// Still typing.
    None,
    /// Put the old title back.
    Cancel,
    /// Take the field's text as the title.
    Save,
}

/// The field a chat's title is edited in, and the buttons that end it.
fn rename_row(ui: &mut Ui, palette: &Palette, rename: &mut Rename) -> RenameAction {
    let mut action = RenameAction::None;
    egui::Frame::NONE
        .fill(to_color32(palette.bg_panel_2))
        .stroke(egui::Stroke::new(1.0, to_color32(palette.accent)))
        .corner_radius(RADIUS)
        .inner_margin(egui::Margin::symmetric(CHAT_ROW_PADDING as i8, 8))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            let field = text_input(ui, palette, &mut rename.text, CHAT_TITLE_HINT);
            if rename.opening {
                field.request_focus();
                rename.opening = false;
            }
            if field.has_focus() && enter_press(ui).is_some() {
                action = RenameAction::Save;
            }
            ui.add_space(4.0);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if Button::new("Save")
                    .compact()
                    .primary()
                    .show(ui, palette)
                    .clicked()
                {
                    action = RenameAction::Save;
                }
                if Button::new("Cancel")
                    .compact()
                    .show(ui, palette)
                    .clicked()
                {
                    action = RenameAction::Cancel;
                }
            });
        });
    if ui.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
        action = RenameAction::Cancel;
    }
    ui.add_space(6.0);
    action
}

/// A prompt opened for editing in the transcript.
struct MessageEdit {
    /// Turn index of the message being edited.
    index: usize,
    /// What the editor holds.
    text: String,
    /// Whether the editor still has to be focused and scrolled into view.
    opening: bool,
}

/// What the prompt editor did this frame.
enum EditAction {
    /// Still editing.
    None,
    /// Put the message back as it was.
    Cancel,
    /// Send the edited prompt in place of the old one.
    Submit,
}

/// A prompt opened for editing: the same accent bubble, holding a text field.
///
/// Enter sends the edited prompt, Escape puts the message back. The cue underneath says
/// so, because neither key is discoverable otherwise.
fn prompt_editor(ui: &mut Ui, palette: &Palette, edit: &mut MessageEdit) -> EditAction {
    let room = ui.available_width() * MESSAGE_BUBBLE_SHARE;
    let id = ui.make_persistent_id(("ai-prompt-editor", edit.index));
    let mut action = EditAction::None;
    ui.with_layout(egui::Layout::right_to_left(egui::Align::TOP), |ui| {
        egui::Frame::new()
            .fill(to_color32(palette.accent))
            .corner_radius(wassh_core::RADIUS)
            .inner_margin(egui::Margin::symmetric(BUBBLE_PADDING_X, BUBBLE_PADDING_Y))
            .show(ui, |ui| {
                ui.set_max_width(room);
                ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                    let rows = edit
                        .text
                        .lines()
                        .count()
                        .clamp(EDITOR_MIN_ROWS, EDITOR_MAX_ROWS);
                    let response =
                        text_area_with_id(ui, palette, &mut edit.text, rows, "Prompt", id);
                    if edit.opening {
                        response.request_focus();
                        ui.scroll_to_rect(response.rect, Some(egui::Align::TOP));
                        edit.opening = false;
                    }
                    if ui.memory(|memory| memory.has_focus(id)) && enter_press(ui).is_some() {
                        action = EditAction::Submit;
                    }
                    if ui.input_mut(|input| {
                        input.consume_key(egui::Modifiers::NONE, egui::Key::Escape)
                    }) {
                        action = EditAction::Cancel;
                    }
                    ui.label(
                        egui::RichText::new(EDITOR_HINT)
                            .size(9.5)
                            .color(egui::Color32::from_white_alpha(USER_BUBBLE_TAG_ALPHA)),
                    );
                });
            });
    });
    action
}

/// The Enter a text field received this frame, if it was not Shift+Enter: `Some(alt)` when
/// it was pressed, saying whether Alt came with it.
///
/// The key event's own modifiers are what count. Shift+Enter belongs to the field, which
/// turns it into a newline, and the modifier state at the end of a frame need not be the
/// one the key arrived with.
fn enter_press(ui: &mut Ui) -> Option<bool> {
    ui.input_mut(|input| {
        let mut alt = None;
        input.events.retain(|event| match event {
            egui::Event::Key {
                key: egui::Key::Enter,
                pressed: true,
                modifiers,
                ..
            } => {
                if modifiers.shift {
                    true
                } else {
                    alt = Some(modifiers.alt);
                    false
                }
            }
            _ => true,
        });
        alt
    })
}

/// A user message: a bubble against the right edge, filled with the accent like a primary
/// button and carrying white ink. Clicking it opens the prompt for editing.
fn user_bubble(
    ui: &mut Ui,
    palette: &Palette,
    blocks: &[Block],
    laid: &mut super::markdown::Laid,
    version: u64,
    meta: UserMeta,
    salt: (&'static str, usize),
) -> BubbleReply {
    let room = ui.available_width() * MESSAGE_BUBBLE_SHARE;
    // Where a click opens the editor: the tags and the text, not the bubble's padding or
    // the scroll bar the text may have grown.
    let (rect, hit) = ui
        .with_layout(egui::Layout::right_to_left(egui::Align::TOP), |ui| {
            let bubble = egui::Frame::new()
                .fill(to_color32(palette.accent))
                .corner_radius(wassh_core::RADIUS)
                .inner_margin(egui::Margin::symmetric(BUBBLE_PADDING_X, BUBBLE_PADDING_Y))
                .show(ui, |ui| {
                    ui.set_max_width(room);
                    // The prompt is a block that opens an editor, not text to select: no
                    // text cursor, no selection, until it has been clicked.
                    ui.style_mut().interaction.selectable_labels = false;
                    // The frame hugs the right edge while its text stays left-aligned.
                    ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                        let mut hit = None;
                        // What went out with the message, like the reference's ctx tags.
                        if meta.attachments > 0 || meta.terminal {
                            let mut tags: Vec<String> = Vec::new();
                            if meta.attachments > 0 {
                                let plural = if meta.attachments == 1 { "" } else { "s" };
                                tags.push(format!("+{} file{plural}", meta.attachments));
                            }
                            if meta.terminal {
                                tags.push("+terminal".to_owned());
                            }
                            hit = Some(
                                ui.label(
                                    egui::RichText::new(tags.join("  ")).size(9.5).color(
                                        egui::Color32::from_white_alpha(USER_BUBBLE_TAG_ALPHA),
                                    ),
                                )
                                .rect,
                            );
                        }
                        // A long prompt must not push the conversation out of the pane:
                        // past a few lines its text scrolls inside the bubble.
                        let cap = super::markdown::body_line_height() * PROMPT_BUBBLE_ROWS as f32;
                        let scrolled = egui::ScrollArea::vertical()
                            .id_salt(("ai-prompt-bubble", salt))
                            .max_height(cap)
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                super::markdown::draw(
                                    ui,
                                    Ink::on_accent(),
                                    blocks,
                                    version,
                                    laid,
                                );
                            });
                        hit.map_or(scrolled.inner_rect, |hit| hit.union(scrolled.inner_rect))
                    })
                    .inner
                });
            (bubble.response.rect, bubble.inner)
        })
        .inner;
    BubbleReply {
        clicked: ui
            .interact(
                hit,
                ui.make_persistent_id(("ai-prompt-click", salt)),
                egui::Sense::click(),
            )
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text("Click to edit this message")
            .clicked(),
        rect,
    }
}

/// An assistant response: Markdown in a neutral bubble against the left edge.
fn assistant_bubble(
    ui: &mut Ui,
    palette: &Palette,
    blocks: &[Block],
    laid: &mut super::markdown::Laid,
    version: u64,
) {
    let room = ui.available_width() * MESSAGE_BUBBLE_SHARE;
    ui.with_layout(egui::Layout::left_to_right(egui::Align::TOP), |ui| {
        egui::Frame::new()
            .fill(to_color32(palette.bg_panel_2))
            .stroke(egui::Stroke::new(1.0, to_color32(palette.border)))
            .corner_radius(wassh_core::RADIUS)
            .inner_margin(egui::Margin::symmetric(BUBBLE_PADDING_X, BUBBLE_PADDING_Y))
            .show(ui, |ui| {
                ui.set_max_width(room);
                ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                    super::markdown::draw(ui, Ink::pane(palette), blocks, version, laid);
                });
            });
    });
}

/// Which of a tool card's copy buttons a click belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CopyTarget {
    /// The command line the card ran.
    Command,
    /// What the command printed.
    Output,
}

/// One tool call: the reference's `.ai-agent-tool` card — a badge, the call, its outcome
/// and the output.
///
/// The card shows its header only until the user opens it: a transcript of several calls is
/// read, not scrolled through.
struct ToolCardState<'a> {
    failed: bool,
    running: bool,
    turn_index: usize,
    /// Copy button still showing its confirmation, if any.
    copied: Option<CopyTarget>,
    /// The sub-agent a `spawn_subagent` card started: its index, and the name to link.
    spawned: Option<(usize, &'a str)>,
}

/// What the pointer did to a tool card this frame.
struct ToolCardReply {
    stop: bool,
    /// The copy button that was clicked, with what it should put on the clipboard.
    copy: Option<(CopyTarget, String)>,
    /// The sub-agent whose name was clicked, if any.
    open_subagent: Option<usize>,
}

/// The parts of a `run_script` turn its card draws.
struct ScriptCardState<'a> {
    code: &'a str,
    calls: &'a [super::agent::ScriptRow],
    result: Option<&'a str>,
    failed: bool,
    console: &'a str,
    running: bool,
    turn_index: usize,
}

/// A `run_script` call: the program, the calls it made, and what came back.
///
/// One card rather than a card per inner call: a script may make dozens, and the transcript
/// is meant to be read, not scrolled through. It shows its header only until the user opens
/// it, like every other tool card.
fn script_card(ui: &mut Ui, palette: &Palette, state: ScriptCardState<'_>) -> bool {
    let ScriptCardState {
        code,
        calls,
        result,
        failed,
        console,
        running,
        turn_index,
    } = state;
    let muted = to_color32(palette.text_muted);
    let (outcome, outcome_colour) = if running {
        ("running", muted)
    } else if failed {
        ("failed", to_color32(palette.danger))
    } else {
        ("ok", to_color32(palette.ok))
    };
    // The tags the calls earned, so the card reads the way a direct call's does.
    let tags = script_tags(calls, palette);
    let shown = tags.len().min(SCRIPT_TAGS_MAX);
    let mut stop = false;
    egui::Frame::new()
        .fill(to_color32(palette.bg_input))
        .stroke(egui::Stroke::new(1.0, to_color32(palette.border)))
        .corner_radius(wassh_core::RADIUS)
        .inner_margin(egui::Margin::symmetric(8, 4))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            egui::collapsing_header::CollapsingState::load_with_default_open(
                ui.ctx(),
                ui.make_persistent_id(("ai-script", turn_index)),
                false,
            )
            .show_header(ui, |ui| {
                badge_pill(ui, palette, SCRIPT_BADGE, palette.accent);
                ui.label(
                    egui::RichText::new(format!("{} calls", calls.len()))
                        .size(10.0)
                        .color(muted),
                );
                // A card too narrow for them keeps its count and outcome and drops the tags.
                if ui.available_width() >= SCRIPT_TAGS_MIN_WIDTH {
                    for (tag, colour) in &tags[..shown] {
                        badge_pill(ui, palette, tag, *colour);
                    }
                    if let Some(rest) = tags.len().checked_sub(shown).filter(|rest| *rest > 0) {
                        ui.label(
                            egui::RichText::new(format!("+{rest}"))
                                .size(10.0)
                                .color(muted),
                        );
                    }
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        egui::RichText::new(outcome)
                            .size(10.0)
                            .strong()
                            .color(outcome_colour),
                    );
                    if running
                        && Button::new("Stop")
                            .compact()
                            .kind(ButtonKind::Danger)
                            .show(ui, palette)
                            .clicked()
                    {
                        stop = true;
                    }
                });
            })
            .body(|ui| {
                script_card_body(ui, palette, turn_index, code, calls, result, console);
            });
        });
    stop
}

/// The program a `run_script` call carries, empty when it has none.
fn script_of(arguments: &str) -> String {
    serde_json::from_str(arguments)
        .ok()
        .and_then(|arguments: serde_json::Value| arguments["code"].as_str().map(str::to_owned))
        .unwrap_or_default()
}

/// The program a `run_script` call carries, one line until the user opens it.
///
/// Shared by the script card and the card that asks to run one longer, so the program reads
/// the same in both.
fn script_code(ui: &mut Ui, palette: &Palette, id: egui::Id, code: &str) {
    let muted = to_color32(palette.text_muted);
    egui::collapsing_header::CollapsingState::load_with_default_open(ui.ctx(), id, false)
        .show_header(ui, |ui| {
            ui.label(
                egui::RichText::new(SCRIPT_CODE_LABEL)
                    .size(10.0)
                    .color(muted),
            );
        })
        .body(|ui| {
            ui.add(
                egui::Label::new(
                    egui::RichText::new(code)
                        .size(SCRIPT_TEXT_SIZE)
                        .monospace()
                        .color(to_color32(palette.text_muted)),
                )
                .wrap(),
            );
        });
}

/// What an opened script card shows: the program, the calls it made, their result.
fn script_card_body(
    ui: &mut Ui,
    palette: &Palette,
    turn_index: usize,
    code: &str,
    calls: &[super::agent::ScriptRow],
    result: Option<&str>,
    console: &str,
) {
    let muted = to_color32(palette.text_muted);
    let code_id = ui.make_persistent_id(("ai-script-code", turn_index));
    script_code(ui, palette, code_id, code);
    for (call_index, row) in calls.iter().enumerate() {
        let (mark, mark_colour) = if row.failed {
            (SCRIPT_FAILED_MARK, to_color32(palette.danger))
        } else if row.output.is_empty() {
            (SCRIPT_PENDING_MARK, muted)
        } else {
            (SCRIPT_OK_MARK, to_color32(palette.ok))
        };
        egui::collapsing_header::CollapsingState::load_with_default_open(
            ui.ctx(),
            ui.make_persistent_id(("ai-script-call", turn_index, call_index)),
            false,
        )
        .show_header(ui, |ui| {
            ui.label(egui::RichText::new(mark).size(10.0).color(mark_colour));
            ui.add(
                egui::Label::new(
                    egui::RichText::new(row.label.as_str())
                        .size(SCRIPT_TEXT_SIZE)
                        .monospace()
                        .color(to_color32(palette.text)),
                )
                .truncate(),
            );
        })
        .body(|ui| {
            tool_output(ui, palette, &card_preview(&row.output), false, false);
        });
    }
    if !console.trim().is_empty() {
        egui::collapsing_header::CollapsingState::load_with_default_open(
            ui.ctx(),
            ui.make_persistent_id(("ai-script-console", turn_index)),
            false,
        )
        .show_header(ui, |ui| {
            ui.label(
                egui::RichText::new(SCRIPT_CONSOLE_LABEL)
                    .size(10.0)
                    .color(muted),
            );
        })
        .body(|ui| {
            tool_output(ui, palette, &card_preview(console), false, false);
        });
    }
    if let Some(result) = result {
        ui.label(
            egui::RichText::new(SCRIPT_RESULT_LABEL)
                .size(10.0)
                .color(muted),
        );
        tool_output(ui, palette, &card_preview(result), false, false);
    }
}

/// The head of a long body, so a card cannot dominate the transcript.
fn card_preview(text: &str) -> String {
    if text.chars().count() <= TOOL_OUTPUT_MAX_CHARS {
        return text.to_owned();
    }
    let head: String = text.chars().take(TOOL_OUTPUT_MAX_CHARS).collect();
    format!("{head}\n…")
}

fn tool_card(
    ui: &mut Ui,
    palette: &Palette,
    name: &str,
    label: &str,
    output: &str,
    state: ToolCardState,
) -> ToolCardReply {
    let ToolCardState {
        failed,
        running,
        turn_index,
        copied,
        spawned,
    } = state;
    let shell = is_shell_tool(name);
    let command = command_text(label);
    let (badge, colour) = tool_badge(name, palette);
    let muted = to_color32(palette.text_muted);
    let output_id = ui.make_persistent_id(("ai-command-output", turn_index));
    let mut stop = false;
    let mut copy = None;
    let mut open_subagent = None;
    egui::Frame::new()
        .fill(to_color32(palette.bg_input))
        .stroke(egui::Stroke::new(1.0, to_color32(palette.border)))
        .corner_radius(wassh_core::RADIUS)
        .inner_margin(egui::Margin::symmetric(8, 4))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            let (outcome, outcome_colour) = if running {
                ("running", muted)
            } else if failed {
                ("failed", to_color32(palette.danger))
            } else {
                ("ok", to_color32(palette.ok))
            };
            egui::collapsing_header::CollapsingState::load_with_default_open(
                ui.ctx(),
                output_id,
                false,
            )
            .show_header(ui, |ui| {
                badge_pill(ui, palette, badge, colour);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if shell && copy_button(ui, palette, copied == Some(CopyTarget::Command)) {
                        copy = Some((CopyTarget::Command, command.to_owned()));
                    }
                    // The command is still going: offer to end it here rather than on the host.
                    if running
                        && Button::new("Stop")
                            .compact()
                            .kind(ButtonKind::Danger)
                            .show(ui, palette)
                            .clicked()
                    {
                        stop = true;
                    }
                    ui.label(
                        egui::RichText::new(outcome)
                            .size(10.0)
                            .strong()
                            .color(outcome_colour),
                    );
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        open_subagent = tool_card_label(ui, palette, label, spawned);
                    });
                });
            })
            .body(|ui| {
                // Only an open card needs the preview, and building it walks the output.
                let shown = card_preview(output);
                if tool_output(
                    ui,
                    palette,
                    &shown,
                    shell && !output.trim().is_empty(),
                    copied == Some(CopyTarget::Output),
                ) {
                    copy = Some((CopyTarget::Output, output.to_owned()));
                }
            });
        });
    ToolCardReply {
        stop,
        copy,
        open_subagent,
    }
}

/// The call a tool card names, with the sub-agent a spawn started as a link on its name.
///
/// Returns the sub-agent whose name was clicked, so the card can lead to the transcript of
/// the agent it started.
fn tool_card_label(
    ui: &mut Ui,
    palette: &Palette,
    label: &str,
    spawned: Option<(usize, &str)>,
) -> Option<usize> {
    let Some((index, name)) = spawned else {
        ui.add(
            egui::Label::new(
                egui::RichText::new(label)
                    .size(11.0)
                    .monospace()
                    .color(to_color32(palette.text)),
            )
            .truncate(),
        );
        return None;
    };
    // A spawn's label reads `spawn <name>`, so the rest of it stays plain text.
    let verb = label.strip_suffix(name).map(str::trim_end).unwrap_or(label);
    if verb != label {
        ui.label(
            egui::RichText::new(verb)
                .size(11.0)
                .monospace()
                .color(to_color32(palette.text)),
        );
    }
    let link = ui.add(
        egui::Label::new(
            egui::RichText::new(name)
                .size(11.0)
                .monospace()
                .color(to_color32(palette.accent)),
        )
        .truncate()
        .sense(egui::Sense::click()),
    );
    if link.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    link.clicked().then_some(index)
}

/// The output text, with the button that copies all of it level with its first line.
///
/// Returns whether that button was clicked.
fn tool_output(ui: &mut Ui, palette: &Palette, shown: &str, copyable: bool, copied: bool) -> bool {
    let mut copy = false;
    ui.horizontal_top(|ui| {
        let room = if copyable {
            // Both children: the gap between them is part of the budget.
            (ui.available_width() - COPY_BUTTON_SIZE - ui.spacing().item_spacing.x)
                .max(MIN_OUTPUT_WIDTH)
        } else {
            ui.available_width()
        };
        ui.allocate_ui_with_layout(
            egui::Vec2::new(room, 0.0),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                ui.set_width(room);
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(if shown.is_empty() { NO_OUTPUT } else { shown })
                            .size(11.0)
                            .monospace()
                            .color(to_color32(palette.text_muted)),
                    )
                    .wrap(),
                );
            },
        );
        if copyable && copy_button(ui, palette, copied) {
            copy = true;
        }
    });
    copy
}

/// The command a shell card shows, without its prompt marker, ready to paste.
fn command_text(label: &str) -> &str {
    let label = label
        .strip_prefix(LOCAL_COMMAND_PREFIX)
        .unwrap_or(label);
    label.strip_prefix(COMMAND_PROMPT).unwrap_or(label)
}

/// Whether `name` is a tool that runs a shell command, whose card carries its output.
fn is_shell_tool(name: &str) -> bool {
    matches!(
        name,
        super::protocol::TOOL_RUN_COMMAND
            | super::protocol::TOOL_RUN_SUDO
            | super::protocol::TOOL_LOCAL_RUN
    )
}

/// One tool's pill, e.g. `SSH` or `REMOTE FILESYSTEM`.
fn badge_pill(ui: &mut Ui, palette: &Palette, label: &str, colour: wassh_core::Rgba) {
    egui::Frame::new()
        .fill(to_color32(wassh_core::colors::tint(
            colour,
            palette.bg_panel_2,
            BADGE_TINT,
        )))
        .corner_radius(3)
        .inner_margin(egui::Margin::symmetric(5, 1))
        .show(ui, |ui| {
            ui.label(
                egui::RichText::new(label.to_uppercase())
                    .size(9.0)
                    .strong()
                    .color(to_color32(colour)),
            );
        });
}

/// The tags a script's calls earned, one per badge, in the order they first appear.
fn script_tags(
    calls: &[super::agent::ScriptRow],
    palette: &Palette,
) -> Vec<(&'static str, wassh_core::Rgba)> {
    let mut tags: Vec<(&'static str, wassh_core::Rgba)> = Vec::new();
    for row in calls {
        let tag = tool_badge(&row.name, palette);
        if !tags.iter().any(|(seen, _)| *seen == tag.0) {
            tags.push(tag);
        }
    }
    tags
}

/// The badge a tool call gets, named after the reference's `toolBadge`.
fn tool_badge(name: &str, palette: &Palette) -> (&'static str, wassh_core::Rgba) {
    let rgb = wassh_core::Rgba::rgb;
    match name {
        "" | super::protocol::TOOL_RUN_COMMAND => ("SSH", palette.accent),
        super::protocol::TOOL_RUN_SUDO => ("Root", palette.danger),
        other if other.starts_with("dev_") || other.starts_with("remote_fs_") => {
            ("Remote filesystem", rgb(0x3dd68c))
        }
        other if other.starts_with("local_fs_") => ("Local PC", rgb(0xf0b429)),
        super::protocol::TOOL_WEB_SEARCH => ("Search", rgb(0x38bdf8)),
        super::protocol::TOOL_WEB_FETCH => ("Web", rgb(0xa78bfa)),
        super::protocol::TOOL_CURRENT_TIME => ("Time", rgb(0xfb7185)),
        super::protocol::TOOL_RAG_SEARCH => ("RAG", rgb(0xc084fc)),
        other if other.starts_with("system_") => ("System", rgb(0x2dd4bf)),
        other if other.starts_with("terminal_") => ("Your terminal", rgb(0xf472b6)),
        super::protocol::TOOL_SEARCH_TOOLS => ("Search", palette.text_muted),
        _ => ("Tool", palette.text_muted),
    }
}

/// Frame a prompt card so it reads as a popup over the conversation rather than as more
/// transcript text.
///
/// The card is capped: a request the model wrote a whole script into must not push the
/// conversation and the composer out of the pane. Only `body` scrolls — `controls` are
/// measured first and drawn under it, so the buttons under the request keep their place
/// however long the request is, and a card holding one line stays one line tall.
fn prompt_card(
    ui: &mut Ui,
    palette: &Palette,
    id: &str,
    body: impl FnOnce(&mut Ui),
    mut controls: impl FnMut(&mut Ui),
) {
    let room = (ui.available_height() * PROMPT_CARD_SHARE)
        .clamp(PROMPT_CARD_MIN_HEIGHT, PROMPT_CARD_MAX_HEIGHT);
    let inner_width = ui.available_width() - 2.0 * f32::from(PROMPT_CARD_PADDING);
    let controls_height = measured_height(
        ui,
        egui::Id::unique(("ai-prompt-card-controls", id)),
        inner_width,
        room,
        |ui| controls(ui),
    );
    egui::Frame::new()
        .fill(to_color32(palette.bg_panel_2))
        .stroke(egui::Stroke::new(1.0, to_color32(palette.accent)))
        .corner_radius(wassh_core::RADIUS)
        .inner_margin(egui::Margin::same(PROMPT_CARD_PADDING))
        .show(ui, |ui| {
            let body_room = (room - controls_height - PROMPT_CARD_GAP).max(0.0);
            egui::ScrollArea::vertical()
                .id_salt(("ai-prompt-card", id))
                .max_height(body_room)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    ui.with_layout(egui::Layout::top_down(egui::Align::Min), body);
                });
            ui.add_space(PROMPT_CARD_GAP);
            controls(ui);
        });
}

fn prompt_action_row(ui: &mut Ui, id: &str, actions: impl FnOnce(&mut Ui)) {
    egui::ScrollArea::horizontal()
        .id_salt(("ai-prompt-actions", id))
        .auto_shrink([false, true])
        .show(ui, |ui| {
            ui.horizontal(actions);
        });
}

/// Height `content` takes at `width`, without drawing any of it and without moving `ui`'s
/// own cursor.
fn measured_height(
    ui: &Ui,
    id: egui::Id,
    width: f32,
    height: f32,
    content: impl FnOnce(&mut Ui),
) -> f32 {
    let mut ui = Ui::new(
        ui.ctx().clone(),
        ui.scope_id().with(id),
        egui::UiBuilder::new()
            .max_rect(egui::Rect::from_min_size(
                ui.next_widget_position(),
                egui::Vec2::new(width, height),
            ))
            .layout(egui::Layout::top_down(egui::Align::Min))
            .invisible()
            .sizing_pass(),
    );
    content(&mut ui);
    ui.min_rect().height()
}

/// The command a prompt card is about, cut so a whole script cannot fill the card.
fn prompt_command(ui: &mut Ui, palette: &Palette, text: &str) {
    let shown = if text.chars().count() <= PROMPT_COMMAND_MAX_CHARS {
        text.to_owned()
    } else {
        let head: String = text.chars().take(PROMPT_COMMAND_MAX_CHARS).collect();
        format!("{head}…")
    };
    ui.add(
        egui::Label::new(
            egui::RichText::new(shown)
                .size(11.5)
                .monospace()
                .color(to_color32(palette.accent)),
        )
        .wrap(),
    );
}

/// `text` cut to [`SCOPE_LABEL_MAX_CHARS`], so one "always allow" button stays a button.
fn scope_label(text: &str) -> String {
    if text.chars().count() <= SCOPE_LABEL_MAX_CHARS {
        return text.to_owned();
    }
    let head: String = text.chars().take(SCOPE_LABEL_MAX_CHARS).collect();
    format!("{head}…")
}

/// What the composer's action button does right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ActionState {
    /// Send what is typed.
    Send,
    /// Stop the run in front of the user.
    StopMain,
    /// Stop the sub-agents a stopped run left working.
    StopSubagents,
}

/// Which agent a prompt on screen belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PromptTarget {
    /// The main conversation.
    Main,
    /// One of its sub-agents.
    Subagent(usize),
    /// One of its background scripts.
    Background(usize),
}

/// What one agent is waiting for, taken out of it so the cards can be drawn while the pane
/// borrows itself mutably.
#[derive(Default)]
struct Prompts {
    /// Approval card: the command, the scopes on offer, and why it asked.
    approval: Option<(String, Vec<ApprovalScope>, String)>,
    /// Capability card: the label, the tool it belongs to, and why it asked.
    allowing: Option<(String, Option<String>, String)>,
    /// Extension card: the seconds a script asked to run for, and the program it wants to run.
    extending: Option<(u64, String)>,
    /// Question card: the call id and the questions.
    asking: Option<(String, Vec<AgentQuestion>)>,
    /// Sudo card: the command and why it needs root.
    sudo: Option<(String, Option<String>)>,
    /// Git credentials card: the command and whether the last credentials were refused.
    git_auth: Option<(String, bool)>,
    /// Host card: what it asks, and the saved host it is about.
    host: Option<(HostCard, RemoteHost)>,
}

impl Prompts {
    /// What `agent` is waiting for.
    fn of(agent: &Agent) -> Self {
        Self {
            approval: match &agent.phase {
                Some(Phase::Approving {
                    command,
                    scopes,
                    reason,
                    ..
                }) => Some((command.clone(), scopes.clone(), reason.clone())),
                _ => None,
            },
            allowing: match &agent.phase {
                Some(Phase::Allowing {
                    call,
                    label,
                    reason,
                    ..
                }) => Some((label.clone(), Some(call.name.clone()), reason.clone())),
                _ => None,
            },
            extending: match &agent.phase {
                Some(Phase::Extending { call, seconds, .. }) => {
                    Some((*seconds, script_of(&call.arguments)))
                }
                _ => None,
            },
            asking: match &agent.phase {
                Some(Phase::Asking { call, questions }) => {
                    Some((call.id.clone(), questions.clone()))
                }
                _ => None,
            },
            sudo: agent
                .sudo_prompt()
                .map(|(command, reason)| (command.to_owned(), reason.map(str::to_owned))),
            git_auth: agent
                .git_auth_prompt()
                .map(|(command, retry)| (command.to_owned(), retry)),
            host: agent.host_card().map(|(card, host)| (card, host.clone())),
        }
    }

    /// Whether there is nothing to ask.
    fn is_empty(&self) -> bool {
        self.approval.is_none()
            && self.allowing.is_none()
            && self.extending.is_none()
            && self.asking.is_none()
            && self.sudo.is_none()
            && self.git_auth.is_none()
            && self.host.is_none()
    }
}

/// What the user did with the prompt cards this frame.
#[derive(Default)]
struct PromptAnswers {
    /// Approval card: (allow, scope to remember, allow every command).
    approval: Option<(bool, Option<usize>, bool)>,
    /// Capability card: (allow, remember the answer).
    permission: Option<(bool, bool)>,
    /// Extension card: whether the longer run was allowed, and for the rest of the session.
    extension: Option<(bool, bool)>,
    /// Capability card: allow every prompt for the rest of the session.
    allow_session: bool,
    /// The question card's answers, one per question.
    answers: Option<Vec<String>>,
    /// The sudo card.
    sudo: Option<SudoAnswer>,
    /// The git credentials card.
    git_auth: Option<GitAuthAnswer>,
    /// Host card: allow the connection, and remember the answer for this host.
    host: Option<(bool, bool)>,
    /// The password typed for the host being connected.
    host_password: Option<String>,
    /// Stop the agent without answering the prompt.
    stop: bool,
}

/// What the question card holds: the call it belongs to, the question on screen and what
/// the user entered for each of them.
#[derive(Default)]
struct QuestionWizard {
    /// Id of the `ask_user` call the answers belong to.
    call: Option<String>,
    /// Question currently shown.
    page: usize,
    /// What the user entered per question, in the order they were asked.
    drafts: Vec<QuestionDraft>,
}

/// What the user entered on one question.
#[derive(Clone, Default)]
struct QuestionDraft {
    /// Option the user picked, when the answer is one of them.
    chosen: Option<usize>,
    /// Typed answer, which stands in place of an option.
    text: String,
}

impl QuestionWizard {
    /// Start on the first question of `call`, unless the card is already there.
    fn open(&mut self, call: &str, question_count: usize) {
        if self.call.as_deref() == Some(call) && self.drafts.len() == question_count {
            return;
        }
        self.call = Some(call.to_owned());
        self.page = 0;
        self.drafts = vec![QuestionDraft::default(); question_count];
    }

    /// The answer entered for the question on `page`, once it has one.
    fn answer(&self, page: usize, options: &[String]) -> Option<String> {
        let draft = self.drafts.get(page)?;
        let text = draft.text.trim();
        if !text.is_empty() {
            return Some(text.to_owned());
        }
        draft.chosen.and_then(|index| options.get(index)).cloned()
    }

    /// Every question's answer, once each of them has one.
    fn answers(&self, questions: &[AgentQuestion]) -> Option<Vec<String>> {
        questions
            .iter()
            .enumerate()
            .map(|(page, question)| self.answer(page, &question.options))
            .collect()
    }
}

impl AiAgent {
    /// The prompt cards: an approval, a capability permission, a question and a sudo
    /// password, whichever the agent is waiting for.
    ///
    /// They are drawn above the composer rather than inside the transcript, so a long
    /// command cannot push the conversation around and a request always reads as a popup
    /// instead of more transcript text.
    fn prompt_cards(
        &mut self,
        ui: &mut Ui,
        palette: &Palette,
        muted: egui::Color32,
        prompts: &Prompts,
        source: Option<&str>,
    ) -> PromptAnswers {
        let mut answers = PromptAnswers::default();

        // No sudo card means the next one takes the keyboard again.
        if prompts.sudo.is_none() {
            self.sudo_focused = None;
        }
        // Credentials typed for a card that is gone are not kept for the next one.
        if prompts.git_auth.is_none() {
            self.git_focused = None;
            self.git_username.clear();
            self.git_password.clear();
        }
        // A password typed for a card that is gone is not kept for the next one.
        if prompts.host.is_none() {
            self.host_focused = None;
            self.host_password.clear();
        }

        // A card from a sub-agent says whose it is, so the main chat stays the one place
        // where every answer is given.
        if let Some(source) = source
            && !prompts.is_empty()
        {
            ui.label(
                egui::RichText::new(format!("From sub-agent \"{source}\""))
                    .size(10.0)
                    .strong()
                    .color(to_color32(palette.accent)),
            );
        }

        // The approval card: the command the model wants to run, and how far to allow it.
        if let Some((command, scopes, reason)) = &prompts.approval {
            let mut chosen: Option<(bool, Option<usize>)> = None;
            let mut everything = false;
            prompt_card(
                ui,
                palette,
                "approval",
                |ui| {
                    ui.label(
                        egui::RichText::new("Run this command?")
                            .size(12.0)
                            .strong()
                            .color(to_color32(palette.text)),
                    );
                    prompt_command(ui, palette, command);
                    if !reason.is_empty() {
                        ui.label(
                            egui::RichText::new(reason)
                                .size(11.0)
                                .color(to_color32(palette.text_muted)),
                        );
                    }
                },
                |ui| {
                    prompt_action_row(ui, "approval", |ui| {
                        if Button::new("Allow")
                            .compact()
                            .kind(ButtonKind::Primary)
                            .show(ui, palette)
                            .clicked()
                        {
                            chosen = Some((true, None));
                        }
                        if Button::new("Deny")
                            .compact()
                            .kind(ButtonKind::Danger)
                            .show(ui, palette)
                            .clicked()
                        {
                            chosen = Some((false, None));
                        }
                    });
                    // Session-wide, so it gets its own line: the row never scrolls.
                    if Button::new("Allow all this session")
                        .compact()
                        .show(ui, palette)
                        .clicked()
                    {
                        everything = true;
                    }
                    ui.vertical(|ui| {
                        for (index, scope) in scopes.iter().enumerate() {
                            let label = if scope.word_count == 0 {
                                format!("Always allow exactly: {}", scope_label(&scope.text))
                            } else {
                                format!(
                                    "Always allow commands starting with: {}",
                                    scope_label(&scope.text)
                                )
                            };
                            if Button::new(&label)
                                .compact()
                                .show(ui, palette)
                                .clicked()
                            {
                                chosen = Some((true, Some(index)));
                            }
                        }
                    });
                    if let Some((allow, remember)) = chosen {
                        answers.approval = Some((allow, remember, false));
                    } else if everything {
                        answers.approval = Some((true, None, true));
                    }
                },
            );
        }

        // The extension card: a script asked for more run time than the default.
        if let Some((seconds, code)) = &prompts.extending {
            prompt_card(
                ui,
                palette,
                "extension",
                |ui| {
                    ui.label(
                        egui::RichText::new("Allow a longer script?")
                            .size(12.0)
                            .strong()
                            .color(to_color32(palette.text)),
                    );
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(format!(
                                "The agent wants a script to run for up to {seconds} seconds. A \
script normally stops after {} seconds of JavaScript.",
                                super::script::MAX_EXEC_MS / 1_000
                            ))
                            .size(11.0)
                            .color(muted),
                        )
                        .wrap(),
                    );
                    // The program the answer is about, one line until the user opens it.
                    if !code.is_empty() {
                        script_code(ui, palette, egui::Id::unique(EXTENSION_SCRIPT_ID), code);
                    }
                },
                |ui| {
                    prompt_action_row(ui, "extension-now", |ui| {
                        if Button::new("Allow once")
                            .compact()
                            .primary()
                            .show(ui, palette)
                            .clicked()
                        {
                            answers.extension = Some((true, false));
                        }
                        if Button::new("Deny")
                            .compact()
                            .kind(ButtonKind::Danger)
                            .show(ui, palette)
                            .clicked()
                        {
                            answers.extension = Some((false, false));
                        }
                    });
                    // Session-wide, so it gets its own line: the row never scrolls.
                    if Button::new(EXTENSION_ALWAYS_LABEL)
                        .compact()
                        .show(ui, palette)
                        .clicked()
                    {
                        answers.extension = Some((true, true));
                    }
                },
            );
        }

        // The capability card: a tool whose permission is "ask".
        if let Some((label, _, reason)) = &prompts.allowing {
            prompt_card(
                ui,
                palette,
                "permission",
                |ui| {
                    ui.label(
                        egui::RichText::new("Approve action?")
                            .size(12.0)
                            .strong()
                            .color(to_color32(palette.text)),
                    );
                    prompt_command(ui, palette, label);
                    if !reason.is_empty() {
                        ui.label(
                            egui::RichText::new(reason)
                                .size(11.0)
                                .color(to_color32(palette.text_muted)),
                        );
                    }
                },
                |ui| {
                    prompt_action_row(ui, "permission-now", |ui| {
                        if Button::new("Approve once")
                            .compact()
                            .primary()
                            .show(ui, palette)
                            .clicked()
                        {
                            answers.permission = Some((true, false));
                        }
                        if Button::new("Deny once")
                            .compact()
                            .kind(ButtonKind::Danger)
                            .show(ui, palette)
                            .clicked()
                        {
                            answers.permission = Some((false, false));
                        }
                    });
                    // The remembered answers and the session-wide one each get their own
                    // line, so no row has to scroll sideways.
                    prompt_action_row(ui, "permission-always", |ui| {
                        if Button::new("Always allow")
                            .compact()
                            .primary()
                            .show(ui, palette)
                            .clicked()
                        {
                            answers.permission = Some((true, true));
                        }
                        if Button::new("Always deny")
                            .compact()
                            .kind(ButtonKind::Danger)
                            .show(ui, palette)
                            .clicked()
                        {
                            answers.permission = Some((false, true));
                        }
                    });
                    if Button::new("Allow all this session")
                        .compact()
                        .show(ui, palette)
                        .clicked()
                    {
                        answers.allow_session = true;
                    }
                },
            );
        }

        // The question card: one question at a time, every answer kept so Previous can
        // change it and only the last question submits.
        if let Some((call, questions)) = &prompts.asking {
            self.questions.open(call, questions.len());
            let page = self.questions.page;
            let question = &questions[page];
            let is_last = page + QUESTION_INDEX_OFFSET >= questions.len();
            prompt_card(
                ui,
                palette,
                "question",
                |ui| {
                    ui.label(
                        egui::RichText::new(format!(
                            "Question {} of {}",
                            page + QUESTION_INDEX_OFFSET,
                            questions.len()
                        ))
                        .size(10.0)
                        .color(muted),
                    );
                    ui.label(
                        egui::RichText::new(question.text.as_str())
                            .size(12.0)
                            .strong()
                            .color(to_color32(palette.text)),
                    );
                },
                |ui| {
                    let room = (ui.available_width() - PROMPT_CARD_GAP).max(MIN_ANSWER_WIDTH);
                    let mut picked = false;
                    let mut enter = false;
                    let mut confirmed = false;
                    let mut previous = false;
                    ui.allocate_ui_with_layout(
                        egui::Vec2::new(room, 0.0),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            ui.set_width(room);
                            let draft = &mut self.questions.drafts[page];
                            // An option is the whole answer, so picking one moves on — but
                            // never past the last question: that one still needs Answer.
                            for (index, option) in question.options.iter().enumerate() {
                                if ui.radio(draft.chosen == Some(index), option).clicked() {
                                    draft.chosen = Some(index);
                                    draft.text.clear();
                                    picked = true;
                                }
                            }
                            // "Write your own" has its own radio, and it is the answer the
                            // moment the field holds text: picking it moves the cursor there.
                            let custom = !draft.text.trim().is_empty();
                            let answer_id = ui.make_persistent_id(("ai-answer", page));
                            if ui.radio(custom, "Other").clicked() {
                                draft.chosen = None;
                                ui.memory_mut(|memory| memory.request_focus(answer_id));
                            }
                            let response = text_area_with_id(
                                ui,
                                palette,
                                &mut draft.text,
                                2,
                                "Your answer…",
                                answer_id,
                            );
                            if !draft.text.trim().is_empty() {
                                draft.chosen = None;
                            }
                            enter = response.has_focus()
                                && ui.input(|input| input.key_pressed(egui::Key::Enter))
                                && !ui.input(|input| input.modifiers.shift);
                        },
                    );
                    let answered = self.questions.answer(page, &question.options).is_some();
                    confirmed |= enter && answered;
                    ui.horizontal(|ui| {
                        if small_button_enabled(ui, palette, "Previous", page > 0) {
                            previous = true;
                        }
                        let label = if is_last { "Answer" } else { "Next" };
                        if small_button_enabled(ui, palette, label, answered) {
                            confirmed = true;
                        }
                        if Button::new("Stop")
                            .compact()
                            .kind(ButtonKind::Danger)
                            .show(ui, palette)
                            .clicked()
                        {
                            answers.stop = true;
                        }
                    });
                    if previous {
                        self.questions.page = page.saturating_sub(1);
                    } else if confirmed && is_last {
                        answers.answers = self.questions.answers(questions);
                    } else if confirmed || (picked && !is_last) {
                        self.questions.page = page + 1;
                    }
                },
            );
        }

        // The sudo card: the command that needs root, and the password for it.
        if let Some((command, reason)) = &prompts.sudo {
            prompt_card(
                ui,
                palette,
                "sudo",
                |ui| {
                    ui.label(
                        egui::RichText::new("Sudo password required")
                            .size(12.0)
                            .strong()
                            .color(to_color32(palette.text)),
                    );
                    prompt_command(ui, palette, command);
                    if let Some(reason) = reason {
                        ui.add(
                            egui::Label::new(egui::RichText::new(reason).size(11.0).color(muted))
                                .wrap(),
                        );
                    }
                },
                |ui| {
                    let room = (ui.available_width() - PROMPT_CARD_GAP).max(MIN_ANSWER_WIDTH);
                    ui.allocate_ui_with_layout(
                        egui::Vec2::new(room, 0.0),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            ui.set_width(room);
                            // The card measures its controls in a throwaway pass first; that
                            // copy must not take the keyboard, or the field on screen never
                            // gets it.
                            let measuring = ui.is_sizing_pass();
                            // Read the key before the field: a focused single-line field
                            // takes Enter as its own submission, so reading it afterwards
                            // finds nothing.
                            let submitted = !measuring
                                && ui.input(|input| input.key_pressed(egui::Key::Enter));
                            let response =
                                password_input(ui, palette, &mut self.sudo, "sudo password");
                            // The card just appeared: the field takes the keyboard, so Enter
                            // sends the password instead of reaching the shell behind it.
                            if !measuring
                                && self.sudo_focused.as_deref() != Some(command.as_str())
                            {
                                self.sudo_focused = Some(command.clone());
                                response.request_focus();
                            }
                            if !measuring
                                && submitted
                                && (response.has_focus() || response.lost_focus())
                            {
                                answers.sudo = Some(SudoAnswer::Run);
                                // The field gives the keyboard up on Enter, so the key would
                                // be left for the shell: it belongs to the card.
                                ui.input_mut(|input| {
                                    input.consume_key(egui::Modifiers::NONE, egui::Key::Enter)
                                });
                            }
                        },
                    );
                    ui.horizontal(|ui| {
                        if Button::new("Continue")
                            .compact()
                            .primary()
                            .show(ui, palette)
                            .clicked()
                        {
                            answers.sudo = Some(SudoAnswer::Run);
                        }
                        if Button::new("Cancel")
                            .compact()
                            .kind(ButtonKind::Danger)
                            .show(ui, palette)
                            .clicked()
                        {
                            answers.sudo = Some(SudoAnswer::Cancel);
                        }
                    });
                },
            );
        }

        // The git credentials card: the command a server wants a username and password for.
        if let Some((command, retry)) = &prompts.git_auth {
            prompt_card(
                ui,
                palette,
                "git-auth",
                |ui| {
                    ui.label(
                        egui::RichText::new(if *retry {
                            "Git authentication failed"
                        } else {
                            "Git authentication required"
                        })
                        .size(12.0)
                        .strong()
                        .color(to_color32(palette.text)),
                    );
                    prompt_command(ui, palette, command);
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(if *retry {
                                GIT_AUTH_RETRY
                            } else {
                                "Enter the username and password for the git server."
                            })
                            .size(11.0)
                            .color(muted),
                        )
                        .wrap(),
                    );
                },
                |ui| {
                    let room = (ui.available_width() - PROMPT_CARD_GAP).max(MIN_ANSWER_WIDTH);
                    let ready =
                        !self.git_username.trim().is_empty() && !self.git_password.is_empty();
                    ui.allocate_ui_with_layout(
                        egui::Vec2::new(room, 0.0),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            ui.set_width(room);
                            // The measuring copy of the card must not take the keyboard.
                            let measuring = ui.is_sizing_pass();
                            // Read the key before the fields: a focused single-line field takes
                            // Enter as its own submission.
                            let submitted = !measuring
                                && ui.input(|input| input.key_pressed(egui::Key::Enter));
                            let username =
                                text_input(ui, palette, &mut self.git_username, "username");
                            let password = password_input(
                                ui,
                                palette,
                                &mut self.git_password,
                                "password",
                            );
                            // The card just appeared: the username field takes the keyboard.
                            if !measuring && self.git_focused.as_deref() != Some(command.as_str())
                            {
                                self.git_focused = Some(command.clone());
                                username.request_focus();
                            }
                            if !measuring && submitted {
                                if username.has_focus() || username.lost_focus() {
                                    // Enter in the username moves on to the password.
                                    password.request_focus();
                                } else if password.has_focus() || password.lost_focus() {
                                    if ready {
                                        answers.git_auth = Some(GitAuthAnswer::Submit(
                                            self.git_username.trim().to_owned(),
                                            self.git_password.clone(),
                                        ));
                                    }
                                }
                                ui.input_mut(|input| {
                                    input.consume_key(egui::Modifiers::NONE, egui::Key::Enter)
                                });
                            }
                        },
                    );
                    ui.horizontal(|ui| {
                        if Button::new("Continue")
                            .compact()
                            .primary()
                            .enabled(ready)
                            .show(ui, palette)
                            .clicked()
                        {
                            answers.git_auth = Some(GitAuthAnswer::Submit(
                                self.git_username.trim().to_owned(),
                                self.git_password.clone(),
                            ));
                        }
                        if Button::new("Cancel")
                            .compact()
                            .kind(ButtonKind::Danger)
                            .show(ui, palette)
                            .clicked()
                        {
                            answers.git_auth = Some(GitAuthAnswer::Cancel);
                        }
                    });
                },
            );
        }

        // The host card: another machine a call wants to reach, or the password it needs.
        if let Some((card, host)) = &prompts.host {
            prompt_card(
                ui,
                palette,
                "host",
                |ui| {
                    let title = match card {
                        HostCard::Ask => "Connect to another host?",
                        HostCard::Password => "Password for another host",
                        HostCard::Connecting => "Opening a connection…",
                    };
                    ui.label(
                        egui::RichText::new(title)
                            .size(12.0)
                            .strong()
                            .color(to_color32(palette.text)),
                    );
                    prompt_command(ui, palette, &format!("{} ({})", host.name, host.address));
                    if let Some(problem) = &host.problem {
                        ui.add(
                            egui::Label::new(egui::RichText::new(problem).size(11.0).color(muted))
                                .wrap(),
                        );
                    }
                },
                |ui| match card {
                    HostCard::Ask => {
                        prompt_action_row(ui, "host", |ui| {
                            if Button::new("Allow")
                                .compact()
                                .primary()
                                .show(ui, palette)
                                .clicked()
                            {
                                answers.host = Some((true, false));
                            }
                            if Button::new("Deny")
                                .compact()
                                .kind(ButtonKind::Danger)
                                .show(ui, palette)
                                .clicked()
                            {
                                answers.host = Some((false, false));
                            }
                        });
                        prompt_action_row(ui, "host-always", |ui| {
                            if Button::new("Always allow this host")
                                .compact()
                                .show(ui, palette)
                                .clicked()
                            {
                                answers.host = Some((true, true));
                            }
                            if Button::new("Always deny this host")
                                .compact()
                                .show(ui, palette)
                                .clicked()
                            {
                                answers.host = Some((false, true));
                            }
                        });
                        if Button::new("Stop")
                            .compact()
                            .kind(ButtonKind::Danger)
                            .show(ui, palette)
                            .clicked()
                        {
                            answers.stop = true;
                        }
                    }
                    HostCard::Password => {
                        let room =
                            (ui.available_width() - PROMPT_CARD_GAP).max(MIN_ANSWER_WIDTH);
                        ui.allocate_ui_with_layout(
                            egui::Vec2::new(room, 0.0),
                            egui::Layout::top_down(egui::Align::Min),
                            |ui| {
                                ui.set_width(room);
                                // The measuring copy of the card must not take the keyboard.
                                let measuring = ui.is_sizing_pass();
                                // Read the key before the field: a focused single-line field
                                // takes Enter as its own submission.
                                let submitted = !measuring
                                    && ui.input(|input| input.key_pressed(egui::Key::Enter));
                                let response = password_input(
                                    ui,
                                    palette,
                                    &mut self.host_password,
                                    "host password",
                                );
                                // The card just appeared: the field takes the keyboard, so
                                // Enter sends the password instead of reaching the shell.
                                if !measuring
                                    && self.host_focused.as_deref() != Some(host.id.as_str())
                                {
                                    self.host_focused = Some(host.id.clone());
                                    response.request_focus();
                                }
                                if !measuring
                                    && submitted
                                    && (response.has_focus() || response.lost_focus())
                                {
                                    answers.host_password =
                                        Some(self.host_password.clone());
                                    // The key that answered belongs to the card, not the shell.
                                    ui.input_mut(|input| {
                                        input.consume_key(egui::Modifiers::NONE, egui::Key::Enter)
                                    });
                                }
                            },
                        );
                        ui.horizontal(|ui| {
                            if Button::new("Continue")
                                .compact()
                                .primary()
                                .show(ui, palette)
                                .clicked()
                            {
                                answers.host_password = Some(self.host_password.clone());
                            }
                            if Button::new("Cancel")
                                .compact()
                                .kind(ButtonKind::Danger)
                                .show(ui, palette)
                                .clicked()
                            {
                                answers.stop = true;
                            }
                        });
                    }
                    HostCard::Connecting => {
                        if Button::new("Stop")
                            .compact()
                            .kind(ButtonKind::Danger)
                            .show(ui, palette)
                            .clicked()
                        {
                            answers.stop = true;
                        }
                    }
                },
            );
        }

        answers
    }

    /// Note whether the window has the keyboard, and give a prompt card its field back when
    /// it comes back.
    ///
    /// A card takes the keyboard once when it appears, and a field the user moved away from
    /// is not pulled back. Losing the window's focus is not the user moving away: without
    /// this, a card left up while the user was elsewhere came back deaf — typing went
    /// nowhere and the button sent an empty password, which `sudo` refused, so the card
    /// returned for ever.
    fn note_window_focus(&mut self, focused: bool) {
        if focused && !self.window_focused {
            self.sudo_focused = None;
            self.git_focused = None;
            self.host_focused = None;
        }
        self.window_focused = focused;
    }

    /// Point this chat at the plan store shared by the host's panels.
    fn adopt_plan_store(&mut self, context: &PluginContext<'_>) {
        if let Some(shared) = context.shared_chats.as_ref() {
            let plans = shared.borrow().plans.clone();
            self.agent.plans = plans;
        }
    }

    /// Advance the active chat and filed chats, including when the pane is hidden.
    fn tick(&mut self, context: &mut PluginContext<'_>) {
        // Taken out so the borrow of one field does not block the rest.
        let mut session = context.session.take();
        self.sync_providers(context.settings, context.secrets);
        self.adopt_plan_store(context);
        let first_load = !self.loaded;
        self.load(context.settings);
        if first_load {
            self.adopt_shared_chats(context);
        }
        self.pull_shared_chats(context);
        // A sub-agent that went away with its chat takes its view with it.
        if let ChatView::Subagent(index) = self.view
            && index >= self.agent.subagents.len()
        {
            self.view = ChatView::Chat;
        }
        self.apply_settings(context.settings, context.secret(SETTING_WEB_SEARCH_KEY));
        self.poll_models();
        self.refresh_models(context);
        self.agent.now_ms = wassh_core::time::now_ms();
        self.poll_summary();
        self.poll_picker();
        self.tick_chat(context, &mut session);

        if self.chats.iter().any(StoredChat::needs_poll) {
            let foreground_provider = self.provider;
            let foreground = self.stored_chat();
            let mut chats = std::mem::take(&mut self.chats);
            for chat in chats.iter_mut().filter(|chat| chat.needs_poll()) {
                let chat_provider = chat.provider.clone();
                let poll_summary = chat.has_background_summary();
                self.provider = usize::MAX;
                self.activate_chat(std::mem::take(chat));
                if poll_summary {
                    self.poll_summary();
                }
                self.tick_chat(context, &mut session);
                *chat = self.stored_chat();
                chat.provider = chat_provider;
            }
            self.provider = foreground_provider;
            self.activate_chat(foreground);
            self.chats = chats;
        }

        self.poll_chat_title();
        self.update_caption(context.status);
        context.session = session;
        if self.working() {
            context.request_repaint_after(streaming_interval());
        }
    }

    fn tick_chat(
        &mut self,
        context: &PluginContext<'_>,
        host_session: &mut Option<&mut dyn SessionAccess>,
    ) {
        self.adopt_plan_store(context);
        self.agent.now_ms = wassh_core::time::now_ms();
        self.agent.set_remote(context.remote.clone());
        if matches!(self.terminal, ChatConnection::Unopened)
            && (self.agent.pending()
                || self.agent.subagents_running() > 0
                || self.map_rebuild)
            && let Some(host) = host_session.as_ref()
        {
            self.terminal = match host.open_chat_terminal() {
                Ok(Some(terminal)) => ChatConnection::Private(std::rc::Rc::new(
                    std::cell::RefCell::new(terminal),
                )),
                Ok(None) => ChatConnection::Shared,
                Err(error) => {
                    self.report_error(error);
                    ChatConnection::Unavailable
                }
            };
        }
        let terminal = self.terminal.clone();
        let mut private = match &terminal {
            ChatConnection::Private(terminal) => Some(terminal.borrow_mut()),
            _ => None,
        };
        let status = match private.as_mut() {
            Some(terminal) => match terminal.poll_terminal() {
                Ok(status) => status,
                Err(error) => {
                    self.report_error(error);
                    self.terminal = ChatConnection::Unavailable;
                    SessionStatus::Disconnected
                }
            },
            None if matches!(terminal, ChatConnection::Unavailable) => SessionStatus::Disconnected,
            None => context.status,
        };
        if status == SessionStatus::Connecting && private.is_some() {
            return;
        }
        let mut session: Option<&mut dyn SessionAccess> = match private.as_deref_mut() {
            Some(terminal) if status == SessionStatus::Connected => Some(&mut **terminal),
            None if !matches!(self.terminal, ChatConnection::Unavailable) => {
                host_session.as_deref_mut().map(|session| &mut *session as &mut dyn SessionAccess)
            }
            _ => None,
        };

        // A tool waiting on this tab's shell cannot be answered once the transport that
        // carried it is gone, so it is answered here rather than left running for ever.
        if status != SessionStatus::Connected {
            self.agent.session_lost();
            if self.agent.map_scan.take().is_some() {
                self.map_pass_after_scan = false;
                self.map_deep_wanted = false;
                self.agent.clear_deep_map_wanted();
                self.agent.turns.push(Turn::Notice(
                    "Map scan stopped because the terminal disconnected.".to_owned(),
                ));
            }
            // The scratch directory went down with the connection, so the next one starts
            // from an empty directory instead of inheriting whatever is left on the host.
            self.agent.forget_scratch();
        }

        // Drain workers, then answer any tool result it produced. Sub-agents are drained
        // with it, so they keep working while the user reads another chat.
        self.agent.poll(&mut session);
        self.launch_spawn(
            &mut session,
            context.settings,
            &context.host_label,
            &context.environment,
        );
        self.drive_subagents(context.settings, &context.host_label, &context.environment);
        // The environment map belongs to the host, so the pane scans it outside a turn.
        if self.agent.poll_map_scan(&mut session) && self.agent.map.is_empty() {
            let root = self.agent.map.root.clone();
            self.agent
                .turns
                .push(Turn::Notice(format!("Scan of {root} found no files.")));
            // Nothing to describe, so the pass waiting behind the walk is dropped instead of
            // asking for the same empty tree again.
            self.map_pass_after_scan = false;
        }
        if std::mem::take(&mut self.map_rebuild) {
            // The host picks the project root above the session.
            if let Err(error) = self.agent.start_map_scan("", &mut session) {
                self.map_pass_after_scan = false;
                self.map_deep_wanted = false;
                self.agent.clear_deep_map_wanted();
                self.report_error(error);
            }
        }
        self.poll_map_deep(context.settings, &context.host_label, &context.environment);
        // A message typed during the last run joins the conversation before the next
        // request is built, so the model sees it.
        self.agent.flush_injected();
        self.compact_if_needed(context.settings, &context.host_label);
        // A compaction started between tool rounds holds the owed request until the fold is
        // ready, so the next request does not race the summary that replaces its history.
        if self.summary.is_none() && self.agent.take_needs_reply() {
            match self.ready() {
                Ok(()) => {
                    if let Some(request) =
                        self.request(context.settings, &context.host_label, &context.environment)
                    {
                        self.agent.start(request);
                    }
                }
                Err(error) => self.report_error(error),
            }
        }
        // A queued follow-up goes out as soon as the run in front of it ends; the rest of
        // the queue waits its turn behind it.
        if !self.agent.blocked()
            && !self.queued.is_empty()
        {
            match self.ready() {
                Ok(()) => {
                    let queued = self.queued.remove(0);
                    self.send_message(
                        &queued.message,
                        queued.meta,
                        queued.images,
                        context.settings,
                        &context.host_label,
                        &context.environment,
                    );
                }
                Err(error) => {
                    if self.error.as_deref() != Some(error) {
                        self.report_error(error);
                    }
                }
            }
        }
        // A run that has settled leaves its scratch files behind: the next command empties
        // the directory before it starts, so a long conversation cannot fill the host's disk.
        if self.agent.busy() {
            self.scratch_used = true;
        } else if std::mem::take(&mut self.scratch_used) {
            self.agent.forget_scratch();
        }
    }
    fn update_caption(&mut self, status: SessionStatus) {
        // The caption only changes when the run state or the session does, so its text is
        // built then rather than every frame. The chat's own title sits in the body beside
        // the back button, so an idle pane says nothing here.
        let running = self.agent.subagents_running();
        let waiting = self.view != ChatView::List && self.agent.waiting_subagent().is_some();
        let caption_for = (
            self.agent.busy(),
            self.summary.is_some(),
            status,
            running,
            waiting,
        );
        if self.caption_for != Some(caption_for) {
            self.caption_for = Some(caption_for);
            self.caption = if waiting {
                ("A sub-agent needs an answer".to_owned(), HeaderHealth::Warn)
            } else if running > 0 {
                let plural = if running == 1 { "" } else { "s" };
                (
                    format!("{running} sub-agent{plural} running"),
                    HeaderHealth::Warn,
                )
            } else if caption_for.0 || caption_for.1 {
                ("Thinking…".to_owned(), HeaderHealth::Warn)
            } else if status == SessionStatus::Connected {
                (String::new(), HeaderHealth::Ok)
            } else {
                ("Session not connected".to_owned(), HeaderHealth::Warn)
            };
        }

    }

    /// Whether the pane has work that has to keep moving while its tab is not drawn.
    fn working(&self) -> bool {
        // A card waiting for the user is not work: the answer wakes the pane, and asking
        // for frames until then would spin the window for as long as the card is up.
        agent_needs_poll(&self.agent, &self.queued)
            || self.summary.is_some()
            || self.title_job.is_some()
            || self.picking.is_some()
            || self.fetch.is_some()
            || self.map_deep.is_some()
            || self.map_rebuild
            || self.map_deep_wanted
            || self.chats.iter().any(|chat| chat.needs_poll() || chat.title_job.is_some())
    }

    /// What this chat's requests have cost, as totals, a breakdown and one line per call.
    ///
    /// Counted from the log the conversation kept as it ran, not from the transcript: a
    /// compacted chat would otherwise forget what it spent before the summary.
    fn usage_page(
        &self,
        ui: &mut Ui,
        palette: &wassh_core::Palette,
        muted: egui::Color32,
        chat: Option<usize>,
    ) {
        // A chat the list lent its numbers to is read back from what was stored with it.
        let (usage, subagents) = match chat.and_then(|index| self.chats.get(index)) {
            Some(chat) => (&chat.agent.usage, chat.agent.subagents.as_slice()),
            None => (&self.agent.usage, self.agent.subagents.as_slice()),
        };
        let calls = usage_calls(usage, subagents);
        egui::ScrollArea::vertical()
            .id_salt("ai-usage")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if calls.is_empty() {
                    ui.label(egui::RichText::new(USAGE_EMPTY).color(muted));
                    return;
                }
                // The pane's own width, less room for the scroll bar: everything below is
                // laid out inside it, so no number is drawn past the edge.
                let width = (ui.available_width() - USAGE_SCROLL_GUTTER).max(USAGE_MIN_WIDTH);
                ui.set_max_width(width);
                let mut totals = UsageCall::default();
                for (_, call, _) in &calls {
                    totals.add(call);
                }
                ui.add_space(USAGE_ROW_GAP);
                ui.horizontal_wrapped(|ui| {
                    for (label, value) in [
                        ("Requests", totals.requests.to_string()),
                        ("Input", compact_tokens(totals.input)),
                        ("Output", compact_tokens(totals.output)),
                        ("Total", compact_tokens(totals.input + totals.output)),
                    ] {
                        ui.vertical(|ui| {
                            ui.label(
                                egui::RichText::new(label)
                                    .size(FOOTER_TEXT_SIZE)
                                    .color(muted),
                            );
                            ui.label(
                                egui::RichText::new(value).size(USAGE_TOTAL_TEXT_SIZE),
                            );
                            ui.add_space(USAGE_ROW_GAP);
                        });
                        ui.add_space(USAGE_CARD_GAP);
                    }
                });
                ui.add_space(USAGE_ROW_GAP);
                ui.label(egui::RichText::new("What the input carried").size(FOOTER_TEXT_SIZE));
                let shares = [
                    Share {
                        label: "System prompt",
                        value: totals.system,
                        total: totals.input,
                        colour: palette.text_muted,
                    },
                    Share {
                        label: "Tool definitions",
                        value: totals.tools,
                        total: totals.input,
                        colour: palette.accent,
                    },
                    Share {
                        label: "Your prompts",
                        value: totals.user,
                        total: totals.input,
                        colour: palette.ok,
                    },
                    Share {
                        label: "Earlier answers",
                        value: totals.assistant,
                        total: totals.input,
                        colour: palette.warn,
                    },
                    Share {
                        label: "Tool results",
                        value: totals.tool_results,
                        total: totals.input,
                        colour: palette.danger,
                    },
                    Share {
                        label: "Answer text",
                        value: totals.text,
                        total: totals.output,
                        colour: palette.text,
                    },
                    Share {
                        label: "Tool-call arguments",
                        value: totals.calls_args,
                        total: totals.output,
                        colour: palette.accent_hover,
                    },
                ];
                // Measured over every row, so the number column fits the longest of them and
                // all seven bars come out one length.
                let widest = shares
                    .iter()
                    .map(|share| {
                        ui.painter()
                            .layout_no_wrap(
                                share.text(),
                                egui::FontId::proportional(FOOTER_TEXT_SIZE),
                                muted,
                            )
                            .size()
                            .x
                    })
                    .fold(0.0f32, f32::max);
                let layout = ShareLayout::of(ui, width, widest);
                for share in &shares[..USAGE_INPUT_ROWS] {
                    share.show(ui, palette, muted, &layout);
                }
                if chat.is_none() && !self.agent.offered_tools.is_empty() {
                    ui.add_space(USAGE_ROW_GAP);
                    ui.label(egui::RichText::new("Tools on the turn").size(FOOTER_TEXT_SIZE));
                    let idle = self
                        .agent
                        .offered_tools
                        .iter()
                        .filter(|name| !self.agent.tools_used.contains_key(*name))
                        .count();
                    let calls: u32 = self.agent.tools_used.values().sum();
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(format!(
                                "{idle} of {} schemas were never called; {calls} calls across {} \
tools.",
                                self.agent.offered_tools.len(),
                                self.agent.tools_used.len()
                            ))
                            .size(FOOTER_TEXT_SIZE)
                            .color(muted),
                        )
                        .wrap(),
                    );
                    let mut busiest: Vec<(&String, &u32)> = self.agent.tools_used.iter().collect();
                    busiest.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
                    for (name, count) in busiest.iter().take(USAGE_TOOL_ROWS) {
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new(*name).size(FOOTER_TEXT_SIZE));
                            ui.label(
                                egui::RichText::new(format!("{count}"))
                                    .size(FOOTER_TEXT_SIZE)
                                    .color(muted),
                            );
                        });
                    }
                }
                for share in &shares[USAGE_INPUT_ROWS..] {
                    share.show(ui, palette, muted, &layout);
                }
                ui.add_space(USAGE_ROW_GAP);
                ui.label(egui::RichText::new("Accumulated tokens").size(FOOTER_TEXT_SIZE));
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(USAGE_CHART_NOTE)
                            .size(FOOTER_TEXT_SIZE)
                            .color(muted),
                    )
                    .wrap(),
                );
                // One stack, not six graphs: every band is what its part has spent so far, so
                // the top of the chart is the chat's running total and it never falls.
                let parts = [
                    (
                        "system",
                        series_values(&calls, |call| call.system),
                        palette.text_muted,
                    ),
                    ("tools", series_values(&calls, |call| call.tools), palette.accent),
                    ("you", series_values(&calls, |call| call.user), palette.ok),
                    (
                        "answers",
                        series_values(&calls, |call| call.assistant),
                        palette.warn,
                    ),
                    (
                        "results",
                        series_values(&calls, |call| call.tool_results),
                        palette.danger,
                    ),
                    ("output", series_values(&calls, |call| call.output), palette.text),
                ];
                let layers: Vec<wassh_ui::widgets::chart::Layer<'_>> = parts
                    .iter()
                    .map(|(_, values, colour)| wassh_ui::widgets::chart::Layer {
                        values,
                        colour: to_color32(*colour),
                    })
                    .collect();
                wassh_ui::widgets::chart::stacked_chart(
                    ui,
                    palette,
                    &layers,
                    USAGE_CHART_HEIGHT,
                );
                ui.horizontal_wrapped(|ui| {
                    for (label, _, colour) in &parts {
                        let (dot, _) = ui.allocate_exact_size(
                            egui::Vec2::splat(LEGEND_DOT_SIZE),
                            egui::Sense::hover(),
                        );
                        ui.painter().circle_filled(
                            dot.center(),
                            LEGEND_DOT_SIZE / 2.0,
                            to_color32(*colour),
                        );
                        ui.label(egui::RichText::new(*label).size(FOOTER_TEXT_SIZE).color(muted));
                        ui.add_space(USAGE_CARD_GAP);
                    }
                });
                if totals.estimated > 0 {
                    ui.label(
                        egui::RichText::new(USAGE_ESTIMATED)
                            .size(FOOTER_TEXT_SIZE)
                            .italics()
                            .color(muted),
                    );
                }
                if totals.cached > 0 {
                    ui.label(
                        egui::RichText::new(USAGE_CACHED.replace("{n}", &compact_tokens(totals.cached)))
                            .size(FOOTER_TEXT_SIZE)
                            .color(muted),
                    );
                }
                ui.add_space(USAGE_ROW_GAP);
                let shown = calls.len().min(USAGE_CALLS_LISTED);
                for (index, (_, call, from)) in calls.iter().enumerate().skip(calls.len() - shown) {
                    let mut line = format!(
                        "#{}  in {}  out {}",
                        index + 1,
                        compact_tokens(call.input),
                        compact_tokens(call.output)
                    );
                    if call.estimated > 0 {
                        line.push_str("  (estimated)");
                    }
                    if let Some(from) = from {
                        line.push_str("  \u{21b3} ");
                        line.push_str(from);
                    }
                    ui.label(egui::RichText::new(line).size(FOOTER_TEXT_SIZE).color(muted));
                }
            });
    }

    /// Write the conversation, the map and the system facts into the pane's data.
    ///
    /// The host stores the whole conversation as one value and writes the pane's file when
    /// that value changes, so the conversation is only rebuilt when something actually
    /// changed, and at a walking pace while a reply is still arriving. The map and the system
    /// facts are written by their own revision, which is cheap to check.
    fn save_state(&mut self, context: &mut PluginContext<'_>) {
        let due = self.conversation_due();
        if let Some(shared) = context.shared_chats.as_ref() {
            let mut shared = shared.borrow_mut();
            self.publish_shared_chats(&mut shared, due);
        }
        if due {
            self.write_conversation(context);
            if context.shared_chats.is_some() {
                self.conversation_saved = Some(self.conversation_stamp());
            }
        }
        if self.agent.map.revision != self.map_saved {
            self.map_saved = self.agent.map.revision;
            context.set_value(MAP_KEY, self.agent.map.to_json());
        }
        if self.agent.system.revision != self.system_saved {
            self.system_saved = self.agent.system.revision;
            context.set_value(SYSTEM_KEY, self.agent.system.to_json());
        }
    }

    /// Whether the conversation has moved enough to be written again.
    ///
    /// A reply that is still arriving is a draft: it is written every so often so a crash
    /// costs at most a few seconds of it, and everything else — a prompt, a tool result, an
    /// edited message, a compaction, a chat set aside — is written as soon as it happens.
    fn conversation_due(&mut self) -> bool {
        let stamp = self.conversation_stamp();
        let streaming = self.streaming();
        // A reply that has just finished is written out even when the stamp says nothing
        // moved: that is the moment the last of it and its usage become final.
        let settling = self.conversation_saved_streaming && !streaming;
        self.conversation_saved_streaming = streaming;
        if self.conversation_saved == Some(stamp) && !settling {
            return false;
        }
        if streaming
            && self.conversation_saved.is_some()
            && self.agent.now_ms.saturating_sub(self.conversation_saved_at) < SAVE_INTERVAL_MS
        {
            return false;
        }
        self.conversation_saved = Some(stamp);
        self.conversation_saved_at = self.agent.now_ms;
        true
    }

    /// Whether words are arriving from the model, so the conversation moves every frame.
    fn streaming(&self) -> bool {
        matches!(self.agent.phase, Some(Phase::Streaming { .. }))
            || self.agent.subagents_running() > 0
            || self.chats.iter().any(|chat| {
                matches!(chat.agent.phase, Some(Phase::Streaming { .. }))
                    || chat.agent.subagents_running() > 0
            })
    }

    /// Put the conversation and the chats filed under it into the pane's data.
    ///
    /// The chats that were set aside rarely change, so their JSON is kept between saves: a
    /// reply arriving only costs the live conversation.
    fn write_conversation(&mut self, context: &mut PluginContext<'_>) {
        let shared_chats = context.shared_chats.clone();
        let chats_stamp = self.chats_stamp();
        let chats = if let Some(shared) = shared_chats.as_ref() {
            let mut chats = Vec::new();
            let mut seen = std::collections::BTreeSet::new();
            let active = (!self.agent.turns.is_empty()).then_some(self.created);
            for chat in &self.chats {
                if Some(chat.created) == active {
                    continue;
                }
                seen.insert(chat.created);
                chats.push(stored_chat_json(chat));
            }
            let shared = shared.borrow();
            for (id, record) in &shared.records {
                if Some(*id) == active || seen.contains(id) {
                    continue;
                }
                chats.push(record.chat.clone());
            }
            Value::Array(chats)
        } else {
            match self.chats_json.take() {
                Some((stamp, value)) if stamp == chats_stamp => value,
                _ => Value::Array(self.chats.iter().map(stored_chat_json).collect()),
            }
        };
        let plans = self.agent.plans.borrow().to_json();
        let mut conversation = self.live_chat_json();
        if let Some(map) = conversation.as_object_mut() {
            map.insert("version".to_owned(), json!(DATA_VERSION));
            map.insert("chats".to_owned(), chats.clone());
            map.insert("plans".to_owned(), plans);
        }
        // Kept for the next save; the clone above shares nothing with it, so the value in the
        // pane's data can be replaced without touching this copy.
        if shared_chats.is_none() {
            self.chats_json = Some((chats_stamp, chats));
        }
        context.set_value(CONVERSATION_KEY, conversation);
    }

    /// The live chat as a single chat record.
    fn live_chat_json(&self) -> Value {
        json!({
            "title": self.title(),
            "created": self.created,
            "model": self.model,
            "provider": self.provider_id(),
            "cwd": self.agent.cwd,
            "turns": turns_to_json(&self.agent.turns),
            "history": history_to_json(&self.agent.history),
            "subagents": subagents_to_json(&self.agent.subagents),
            "compacted": self.agent.compacted,
            "loaded": self.agent.loaded.to_json(),
            "planMode": self.agent.plan,
            "planText": self.agent.plan_text,
            "planName": self.agent.plan_name,
            "planTitle": self.agent.plan_title,
            "usage": self.agent.usage.to_json()
        })
    }

    fn provider_id(&self) -> String {
        self.active()
            .map(|provider| provider.id.clone())
            .unwrap_or_default()
    }

    fn live_chat_stamp(&self) -> u64 {
        chat_fields_stamp(
            &self.title(),
            self.created,
            &self.model,
            &self.provider_id(),
            &self.agent,
        )
    }

    /// Take the shared chat list into this panel when it first loads.
    fn adopt_shared_chats(&mut self, context: &PluginContext<'_>) {
        let Some(shared) = context.shared_chats.as_ref() else {
            return;
        };
        let mut shared = shared.borrow_mut();
        shared.ensure_seeded(context.settings.get(CONVERSATION_KEY));
        let active = (!self.agent.turns.is_empty()).then_some(self.created);
        if let Some(id) = active
            && let Some(record) = shared.record(id)
        {
            let chat = stored_chat_from_json(&record.chat, id);
            let stamp = stored_chat_stamp(&chat);
            self.activate_chat(chat);
            self.shared_stamps.insert(self.created, stamp);
        }
        self.chats = shared
            .records
            .iter()
            .filter(|(id, _)| active != Some(**id))
            .map(|(id, record)| stored_chat_from_json(&record.chat, *id))
            .collect();
        self.shared_revs.clear();
        for (id, record) in &shared.records {
            self.shared_revs.insert(*id, record.rev);
        }
        for chat in &self.chats {
            self.shared_stamps
                .insert(chat.created, stored_chat_stamp(chat));
        }
        self.shared_revision = shared.next_rev;
    }

    /// Pull chats another panel published, and removals it made, into this panel's list.
    fn pull_shared_chats(&mut self, context: &PluginContext<'_>) {
        let Some(shared) = context.shared_chats.as_ref() else {
            return;
        };
        let mut shared = shared.borrow_mut();
        for id in std::mem::take(&mut self.shared_removals) {
            let rev = shared.remove(id);
            self.shared_revs.insert(id, rev);
            self.shared_stamps.remove(&id);
        }
        for (&id, &rev) in &shared.removed {
            if self.shared_revs.get(&id).is_some_and(|seen| *seen >= rev) {
                continue;
            }
            if !self.agent.turns.is_empty() && id == self.created {
                self.shared_revs.insert(id, rev);
                continue;
            }
            self.chats.retain(|chat| chat.created != id);
            self.shared_stamps.remove(&id);
            self.shared_revs.insert(id, rev);
        }
        let active = (!self.agent.turns.is_empty()).then_some(self.created);
        for (&id, record) in &shared.records {
            if self.shared_revs.get(&id).is_some_and(|seen| *seen >= record.rev) {
                continue;
            }
            self.shared_revs.insert(id, record.rev);
            if Some(id) == active {
                continue;
            }
            if self
                .chats
                .iter()
                .any(|chat| chat.created == id && chat.in_flight())
            {
                continue;
            }
            let chat = stored_chat_from_json(&record.chat, id);
            let stamp = stored_chat_stamp(&chat);
            if let Some(slot) = self.chats.iter_mut().find(|chat| chat.created == id) {
                *slot = chat;
            } else {
                self.chats.push(chat);
            }
            self.shared_stamps.insert(id, stamp);
        }
        self.shared_revision = shared.next_rev;
    }

    /// Publish this panel's active and filed chats to the shared store.
    fn publish_shared_chats(&mut self, shared: &mut SharedChats, due: bool) {
        for id in std::mem::take(&mut self.shared_removals) {
            let rev = shared.remove(id);
            self.shared_revs.insert(id, rev);
            self.shared_stamps.remove(&id);
        }
        if let Some(id) = (!self.agent.turns.is_empty()).then_some(self.created) {
            let stamp = self.live_chat_stamp();
            let unseen = !self.shared_stamps.contains_key(&id);
            if (due || unseen) && self.shared_stamps.get(&id) != Some(&stamp) {
                let rev = shared.upsert(id, self.live_chat_json());
                self.shared_stamps.insert(id, stamp);
                self.shared_revs.insert(id, rev);
            }
        }
        let active = (!self.agent.turns.is_empty()).then_some(self.created);
        for chat in &self.chats {
            if Some(chat.created) == active {
                continue;
            }
            let stamp = stored_chat_stamp(chat);
            let unseen = !self.shared_stamps.contains_key(&chat.created);
            if self.shared_stamps.get(&chat.created) == Some(&stamp) {
                continue;
            }
            if !due && !unseen && chat_needs_stream_throttle(chat) {
                continue;
            }
            let rev = shared.upsert(chat.created, stored_chat_json(chat));
            self.shared_stamps.insert(chat.created, stamp);
            self.shared_revs.insert(chat.created, rev);
        }
        self.shared_revision = shared.next_rev;
    }

    /// A number that changes when any chat set aside changes.
    fn chats_stamp(&self) -> u64 {
        use std::hash::{Hash as _, Hasher as _};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        for chat in &self.chats {
            chat.created.hash(&mut hasher);
            chat.title.hash(&mut hasher);
            chat.model.hash(&mut hasher);
            chat.provider.hash(&mut hasher);
            chat.agent.cwd.hash(&mut hasher);
            chat.agent.plan.hash(&mut hasher);
            chat.agent.plan_text.hash(&mut hasher);
            chat.agent.plan_name.hash(&mut hasher);
            chat.agent.plan_title.hash(&mut hasher);
            chat.agent.turns.len().hash(&mut hasher);
            chat.agent.turns.last().map(turn_stamp).hash(&mut hasher);
            chat.agent.history.len().hash(&mut hasher);
            chat.agent.compacted.len().hash(&mut hasher);
            chat.agent.usage.calls.len().hash(&mut hasher);
            chat.agent.subagents.len().hash(&mut hasher);
            for sub in &chat.agent.subagents {
                sub.agent.turns.len().hash(&mut hasher);
                sub.agent.turns.last().map(turn_stamp).hash(&mut hasher);
                sub.agent.usage.calls.len().hash(&mut hasher);
            }
        }
        hasher.finish()
    }

    /// A number that changes when anything the stored conversation holds changes.
    ///
    /// It is read every frame, so it only looks at sizes and the ends of the texts: a reply
    /// that grows moves it, and a message that is rewritten moves it, without walking the
    /// whole transcript to hash it.
    fn conversation_stamp(&self) -> u64 {
        use std::hash::{Hash as _, Hasher as _};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        self.title().hash(&mut hasher);
        self.model.hash(&mut hasher);
        self.active().map(|provider| provider.id.as_str()).hash(&mut hasher);
        self.agent.cwd.hash(&mut hasher);
        self.agent.plan.hash(&mut hasher);
        self.agent.plan_text.hash(&mut hasher);
        self.agent.plan_name.hash(&mut hasher);
        self.agent.plan_title.hash(&mut hasher);
        self.agent.compacted.len().hash(&mut hasher);
        self.agent.history.len().hash(&mut hasher);
        self.agent.turns.len().hash(&mut hasher);
        for turn in &self.agent.turns {
            turn_stamp(turn).hash(&mut hasher);
        }
        self.agent.subagents.len().hash(&mut hasher);
        for subagent in &self.agent.subagents {
            subagent.agent.turns.len().hash(&mut hasher);
            if let Some(last) = subagent.agent.turns.last() {
                turn_stamp(last).hash(&mut hasher);
            }
        }
        self.chats_stamp().hash(&mut hasher);
        self.shared_revision.hash(&mut hasher);
        self.agent.plans.borrow().revision().hash(&mut hasher);
        hasher.finish()
    }
}

/// What one turn holds, as the stamp sees it: its kind, its sizes and the ends of its texts.
///
/// It is read every frame, so it never walks a text: the size says a reply grew, and the
/// first and last few bytes say whether a text of the same size was rewritten.
fn turn_stamp(turn: &Turn) -> (u8, usize, u64, u64) {
    fn ends(text: &str) -> (u64, u64) {
        use std::hash::{Hash as _, Hasher as _};
        const EDGE: usize = 8;
        let bytes = text.as_bytes();
        let mut head = std::collections::hash_map::DefaultHasher::new();
        bytes[..bytes.len().min(EDGE)].hash(&mut head);
        let mut tail = std::collections::hash_map::DefaultHasher::new();
        bytes[bytes.len().saturating_sub(EDGE)..].hash(&mut tail);
        (head.finish(), tail.finish())
    }
    match turn {
        Turn::User { text, .. } => (0, text.len(), ends(text).0, ends(text).1),
        Turn::Assistant { text, stopped } => {
            (1 + *stopped as u8, text.len(), ends(text).0, ends(text).1)
        }
        Turn::Tool {
            output,
            failed,
            label,
            ..
        } => (
            3 + *failed as u8,
            output.len() + label.len(),
            ends(output).0 ^ ends(label).0,
            ends(output).1,
        ),
        Turn::Denied(reason) => (5, reason.len(), ends(reason).0, ends(reason).1),
        Turn::Question { text, answer } => (
            6,
            text.len(),
            ends(text).0,
            ends(answer.as_deref().unwrap_or_default()).1 ^ answer.is_some() as u64,
        ),
        Turn::Script {
            code,
            calls,
            result,
            failed,
            console,
        } => (
            7 + *failed as u8,
            code.len() + console.len() + calls.len(),
            ends(code).0 ^ ends(result.as_deref().unwrap_or_default()).0,
            ends(console).1,
        ),
        Turn::Error(text) | Turn::Notice(text) => (9, text.len(), ends(text).0, ends(text).1),
    }
}

/// How often the pane asks for a frame while a reply is arriving.
///
/// Text that appears sixty times a second reads no better than text that appears thirty
/// times a second, and every one of those frames lays out the whole transcript again, so the
/// slower pace keeps the window responsive while the model writes.
fn streaming_interval() -> std::time::Duration {
    std::time::Duration::from_millis(STREAM_FRAME_MS)
}

impl Plugin for AiAgent {
    fn manifest(&self) -> PluginManifest {
        PluginId::AiAgent.manifest()
    }

    fn take_toasts(&mut self) -> Vec<(ToastKind, String)> {
        std::mem::take(&mut self.toasts)
    }

    fn header_status(&self) -> Option<(&str, HeaderHealth)> {
        (!self.caption.0.is_empty()).then_some((self.caption.0.as_str(), self.caption.1))
    }

    fn take_app_settings(&mut self) -> Vec<(String, Value)> {
        std::mem::take(&mut self.app_writes)
    }

    /// Do the pane's work for a frame, whether or not it is drawn.
    ///
    /// A chat keeps running while its tab sits in the background: the model's reply arrives
    /// on its own thread, and this is where its tools, sub-agents and queue are moved on.
    fn poll(&mut self, context: &mut PluginContext<'_>) {
        self.tick(context);
        self.save_state(context);
    }

    /// Whether a chat is in flight, so the host keeps polling this pane every frame.
    fn ticking(&self) -> bool {
        self.working()
    }

    fn show(&mut self, ui: &mut Ui, context: &mut PluginContext<'_>) {
        self.tick(context);
        self.note_window_focus(ui.ctx().input(|input| input.focused));
        let palette = &context.palette;
        let muted = to_color32(palette.text_muted);
        let busy = self.agent.busy();

        // A chat leads with a way back to the list and the chat's own title; the list leads
        // with its heading. Both keep a way into a fresh conversation at the right edge.
        // Provider and model live under the composer.
        let mut back = false;
        let mut new_chat = false;
        let mut usage = false;
        let mut tools_button: Option<egui::Response> = None;
        let mut subagents_button: Option<egui::Response> = None;
        egui::containers::Sides::new()
            .height(BACK_BUTTON_SIZE)
            .shrink_left()
            .truncate()
            .show(
                ui,
                |ui| match self.view {
                    ChatView::Chat => {
                        back = back_button(ui, palette);
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(self.title()).size(CHAT_TITLE_TEXT_SIZE),
                            )
                            .truncate(),
                        );
                    }
                    ChatView::Subagent(index) => {
                        back = back_button(ui, palette);
                        let (title, state) = match self.agent.subagents.get(index) {
                            Some(sub) => (
                                match sub.bot_name() {
                                    Some(bot) => {
                                        format!("\u{21b3} {} \u{00b7} {bot}", sub.title)
                                    }
                                    None => format!("\u{21b3} {}", sub.title),
                                },
                                sub.state(),
                            ),
                            None => (String::new(), SubagentState::Done),
                        };
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(format!("\u{21b3} {title}"))
                                    .size(CHAT_TITLE_TEXT_SIZE),
                            )
                            .truncate(),
                        );
                        ui.label(
                            egui::RichText::new(state.label())
                                .size(FOOTER_TEXT_SIZE)
                                .color(muted),
                        );
                    }
                    ChatView::List => {
                        ui.label(
                            egui::RichText::new(CHAT_LIST_HEADING)
                                .size(FOOTER_TEXT_SIZE)
                                .color(muted),
                        );
                    }
                    ChatView::Stats(chat) => {
                        back = back_button(ui, palette);
                        let title = match chat {
                            Some(index) => self
                                .chats
                                .get(index)
                                .map(|chat| format!("{} \u{00b7} {}", USAGE_TITLE, chat.title))
                                .unwrap_or_else(|| USAGE_TITLE.to_owned()),
                            None => USAGE_TITLE.to_owned(),
                        };
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(title).size(CHAT_TITLE_TEXT_SIZE),
                            )
                            .truncate(),
                        );
                    }
                },
                |ui| {
                    // A sub-agent belongs to the chat that started it, so only the chat and
                    // the list offer a fresh one. A run in flight keeps its conversation.
                    new_chat = matches!(self.view, ChatView::Chat | ChatView::List)
                        && Button::new(NEW_CHAT_LABEL)
                            .compact()
                            .ghost()
                            .show(ui, palette)
                            .clicked();
                    if matches!(self.view, ChatView::Chat) {
                        tools_button = Some(
                            Button::new(TOOLS_LABEL)
                                .compact()
                                .ghost()
                                .show(ui, palette)
                                .on_hover_text(TOOLS_HINT),
                        );
                        usage = Button::new(USAGE_LABEL)
                            .compact()
                            .ghost()
                            .show(ui, palette)
                            .on_hover_text(USAGE_HINT)
                            .clicked();
                        // A chat's sub-agents are a click away from the chat itself, not
                        // only from its card in the list.
                        if !self.agent.subagents.is_empty() {
                            let note = subagent_note(self.agent.subagents.len());
                            subagents_button = Some(
                                Button::new(&note)
                                    .compact()
                                    .ghost()
                                    .show(ui, palette)
                                    .on_hover_text(SUBAGENTS_HINT),
                            );
                        }
                    }
                },
            );
        if new_chat {
            self.begin_new_chat();
        }
        if usage {
            self.view = ChatView::Stats(None);
        }
        if let Some(tools) = tools_button.filter(|button| button.clicked()) {
            self.tools_popup = Some(ToolsPopup { anchor: tools.rect });
        }
        if let Some(button) = subagents_button.filter(|button| button.clicked()) {
            self.subagents_popup = Some(button.rect);
        }
        if back {
            match self.view {
                // Back returns to the chat that owns the sub-agent, to the open chat from its
                // own usage, and to the list from a chat the list lent its numbers.
                ChatView::Stats(Some(_)) => self.view = ChatView::List,
                ChatView::Subagent(_) | ChatView::Stats(None) => self.view = ChatView::Chat,
                _ => {
                    // Leaving a settled chat files it, so the list holds everything the pane
                    // has. A run still going stays open: clearing it would end the run.
                    if !busy {
                        self.file_chat();
                        self.reset_chat();
                    }
                    self.view = ChatView::List;
                }
            }
        }

        let terminal = self.terminal.clone();
        let mut private = match &terminal {
            ChatConnection::Private(terminal) => Some(terminal.borrow_mut()),
            _ => None,
        };
        let mut host_session = context.session.take();
        let mut session: Option<&mut dyn SessionAccess> = match private.as_deref_mut() {
            Some(terminal) => Some(&mut **terminal),
            None if !matches!(terminal, ChatConnection::Unavailable) => host_session
                .as_deref_mut()
                .map(|session| &mut *session as &mut dyn SessionAccess),
            None => None,
        };

        // The provider, model and keys are configured in Options → AI agent; the pane
        // only picks which of them this conversation uses.
        ui.separator();

        // Everything pinned under the transcript sits in a bottom panel, so the transcript
        // gets exactly the rest of the pane and no room is left over.
        let mut submit = false;
        // Alt+Enter queues the message for after the run instead of injecting it.
        let mut queue = false;
        let mut command: Option<SlashCommand> = None;
        let mut compact_clicked = false;
        let mut prompts = PromptAnswers::default();
        // The main conversation's request comes first; a sub-agent's is shown when the
        // main one has nothing to answer.
        let (pending, prompt_target) = self.pending_prompts();
        let prompt_source = match prompt_target {
            PromptTarget::Main => None,
            PromptTarget::Subagent(index) => Some(self.agent.subagents[index].title.clone()),
            PromptTarget::Background(index) => Some(format!(
                "background script {}",
                self.agent.background[index].id
            )),
        };
        let slash = parse_slash_input(&self.draft);
        egui::Panel::bottom("ai-composer")
            .frame(egui::Frame::NONE)
            .show_separator_line(false)
            .show(ui, |ui| {
                // The usage view is a page of numbers, not a conversation: nothing is typed
                // into it.
                if matches!(self.view, ChatView::Stats(_)) {
                    return;
                }
                // A request the agent is blocked on comes first: it is the one thing the
                // user has to answer before the run can go on.
                prompts = self.prompt_cards(ui, palette, muted, &pending, prompt_source.as_deref());

                // A sub-agent's transcript is for watching: answers go through the main
                // chat, and Back returns to it.
                if let ChatView::Subagent(_) = self.view {
                    ui.label(
                        egui::RichText::new(SUBAGENT_VIEW_NOTICE)
                            .size(11.0)
                            .italics()
                            .color(muted),
                    );
                    return;
                }

                // Files dropped on the pane are attached to the next message, the way the
                // attach button and a pasted image are.
                let dropped: Vec<String> = ui.ctx().input(|input| {
                    input
                        .raw
                        .dropped_files
                        .iter()
                        .map(|file| file.path().to_string_lossy().into_owned())
                        .collect()
                });
                for path in dropped {
                    self.attach(&path);
                }

                // A run cut off before the model answered can be picked up again.
                if self.agent.can_resume() {
                    let mut resume = false;
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new("The previous run was interrupted.")
                                .size(11.0)
                                .color(muted),
                        );
                        resume = small_button_enabled(ui, palette, "Continue", true);
                    });
                    if resume {
                        self.resume(context.settings, &context.host_label, &context.environment);
                    }
                }

                // Attachment chips.
                if !self.attachments.is_empty() {
                    ui.horizontal_wrapped(|ui| {
                        let mut drop = None;
                        for (index, attachment) in self.attachments.iter().enumerate() {
                            let label = format!("{} ✕", attachment.name());
                            if small_button_enabled(ui, palette, &label, true) {
                                drop = Some(index);
                            }
                        }
                        if let Some(index) = drop {
                            self.attachments.remove(index);
                        }
                    });
                }

                // Slash suggestions.
                if let Some(slash) = &slash
                    && !slash.matches.is_empty()
                {
                    for command in &slash.matches {
                        ui.label(
                            egui::RichText::new(format!(
                                "{} — {}",
                                command.label, command.description
                            ))
                            .size(11.0)
                            .color(muted),
                        );
                    }
                }

                // Messages typed while the agent was busy, one row each in the order they
                // were written, like the reference's queue strip.
                if !self.queued.is_empty() {
                    let previews: Vec<String> = self
                        .queued
                        .iter()
                        .map(|queued| {
                            if queued.text.is_empty() {
                                "Image attachment".to_owned()
                            } else {
                                queue_preview(&queued.text)
                            }
                        })
                        .collect();
                    let mut edit = None;
                    let mut drop = None;
                    let mut caption_width = 0.0;
                    for (index, preview) in previews.into_iter().enumerate() {
                        ui.horizontal(|ui| {
                            // The caption goes on the first row; the rows below line up
                            // under the message it names.
                            match index {
                                0 => {
                                    let caption = ui.label(
                                        egui::RichText::new("Queued")
                                            .size(10.0)
                                            .strong()
                                            .color(to_color32(palette.accent)),
                                    );
                                    caption_width = caption.rect.width();
                                }
                                _ => ui.add_space(caption_width),
                            }
                            let room = (ui.available_width() - 90.0).max(60.0);
                            ui.allocate_ui_with_layout(
                                egui::Vec2::new(room, 0.0),
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    ui.set_width(room);
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(preview).size(11.0).color(muted),
                                        )
                                        .truncate(),
                                    );
                                },
                            );
                            if small_button(ui, palette, "Edit") {
                                edit = Some(index);
                            }
                            if small_button(ui, palette, "\u{2715}") {
                                drop = Some(index);
                            }
                        });
                    }
                    if let Some(index) = edit {
                        self.draft = self.queued.remove(index).text;
                    } else if let Some(index) = drop {
                        self.queued.remove(index);
                    }
                }

                // A summary runs off the frame, so the composer waits behind a bar that says
                // what is happening rather than accepting a message nobody will read yet.
                if let Some((mode, _, _)) = &self.summary {
                    ui.add(
                        egui::ProgressBar::new(0.0)
                            .animate(true)
                            .text(match mode {
                                SummaryMode::Compact => COMPACTING_LABEL,
                                SummaryMode::Summary | SummaryMode::Transfer => {
                                    SUMMARISING_LABEL
                                }
                            })
                            .fill(to_color32(palette.accent)),
                    );
                }

                // Composer: the include tools stack in a column beside the prompt, both
                // starting at the prompt's top edge.
                ui.separator();
                let compacting = self.view != ChatView::List && self.summary.is_some();
                ui.add_enabled_ui(!compacting, |ui| {
                    ui.horizontal_top(|ui| {
                        ui.vertical(|ui| {
                            let attach = Button::new(ATTACH_GLYPH)
                                .compact()
                                .enabled(
                                    self.picking.is_none()
                                        && self.attachments.len() < MAX_ATTACHMENTS,
                                )
                                .show(ui, palette)
                                .on_hover_text(
                                    "Attach files, paste an image, or drop files on the pane.",
                                );
                            if attach.clicked() {
                                self.pick_attachments();
                            }
                            let terminal = Button::new(TERMINAL_ATTACH_GLYPH)
                                .compact()
                                .active(self.attach_terminal)
                                .show(ui, palette);
                            if terminal.clicked() {
                                self.attach_terminal = !self.attach_terminal;
                            }
                        });
                        let room = ui.available_width().max(MIN_COMPOSER_WIDTH);
                        ui.allocate_ui_with_layout(
                            egui::Vec2::new(room, 0.0),
                            egui::Layout::top_down(egui::Align::Min),
                            |ui| {
                                ui.set_width(room);
                                let response = text_area_with_id(
                                    ui,
                                    palette,
                                    &mut self.draft,
                                    2,
                                    "Ask the agent…",
                                    self.composer_id,
                                );
                                if response.has_focus() && !compacting {
                                    self.paste_images(ui);
                                    if let Some(alt) = enter_press(ui) {
                                        submit = true;
                                        // Alt turns the send into a queue, like it does in
                                        // other chat clients.
                                        queue = alt;
                                    }
                                }
                            },
                        );
                    });
                });

                // Provider and model, with the action at the right end of the same row.
                let can_send = !compacting && !self.providers.is_empty() && self.has_prompt();
                let action_state = self.action_state(can_send);
                // The stop hint says whether a second press is coming.
                let stop_hint = match action_state {
                    ActionState::StopMain if self.agent.subagents_running() > 0 => {
                        "Stop this run. Press again to stop the sub-agents."
                    }
                    ActionState::StopMain => "Stop this run.",
                    ActionState::StopSubagents => "Stop the sub-agents still running.",
                    ActionState::Send => "",
                };
                let (chosen_provider, chosen_model, action_clicked) = {
                    let mut plan_mode = self.agent.plan;
                    let provider_options: Vec<(usize, &str)> = self
                        .providers
                        .iter()
                        .enumerate()
                        .map(|(index, provider)| (index, provider.name.as_str()))
                        .collect();
                    let model_options: Vec<(String, &str)> = self
                        .active()
                        .map(|provider| {
                            provider
                                .models
                                .iter()
                                .map(|model| (model.clone(), model.as_str()))
                                .collect()
                        })
                        .unwrap_or_default();
                    let chosen = ui
                        .horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = FOOTER_GAP;
                        // The reference footer is set in the same small type as the rest.
                        ui.style_mut().text_styles.insert(
                            egui::TextStyle::Button,
                            egui::FontId::proportional(FOOTER_TEXT_SIZE),
                        );
                        let action = match action_state {
                            ActionState::Send => Button::new("Send").compact().enabled(can_send),
                            ActionState::StopMain => {
                                Button::new("Stop").compact().kind(ButtonKind::Danger)
                            }
                            ActionState::StopSubagents => Button::new("Stop agents")
                                .compact()
                                .kind(ButtonKind::Danger)
                                .active(true),
                        };
                        // The mode says most about what this chat may do, so it leads; the
                        // Compact button sits where the model dropdown starts. A pane too
                        // narrow for both keeps the action and drops them.
                        let mode_options = [MODE_AGENT_LABEL, MODE_PLAN_LABEL];
                        let mode_size = segmented_size(ui, &mode_options);
                        let compact_button = Button::new(COMPACT_LABEL)
                            .compact()
                            .enabled(
                                self.summary.is_none()
                                    && self.editing.is_none()
                                    && !self.agent.turns.is_empty()
                                    && !plan_mode,
                            );
                        let controls = mode_size.x + compact_button.size(ui).x + FOOTER_GAP;
                        let room = (ui.available_width() - action.size(ui).x - FOOTER_GAP * 2.0)
                            .max(0.0);
                        if room >= controls + MIN_SELECT_ROOM * 2.0 {
                            let hint = if plan_mode {
                                MODE_TO_AGENT_HINT
                            } else {
                                MODE_TO_PLAN_HINT
                            };
                            let mut chosen = usize::from(plan_mode);
                            segmented(ui, palette, &mode_options, &mut chosen).on_hover_text(hint);
                            plan_mode = chosen == 1;
                            let compact_hint = if plan_mode {
                                COMPACT_PLAN_HINT
                            } else {
                                COMPACT_HINT
                            };
                            compact_clicked = compact_button
                                .show(ui, palette)
                                .on_hover_text(compact_hint)
                                .clicked();
                        }
                        if self.providers.is_empty() {
                            // The action comes first; the hint is cropped to what is left.
                            let room =
                                (ui.available_width() - action.size(ui).x - FOOTER_GAP).max(0.0);
                            let height = ui.spacing().interact_size.y;
                            ui.add_sized(
                                egui::Vec2::new(room, height),
                                egui::Label::new(
                                    egui::RichText::new(
                                        "No model providers configured — add one in Options.",
                                    )
                                    .size(FOOTER_TEXT_SIZE)
                                    .color(muted),
                                )
                                .truncate(),
                            );
                            let response = action.show(ui, palette);
                            let clicked = if stop_hint.is_empty() {
                                response.clicked()
                            } else {
                                response.on_hover_text(stop_hint).clicked()
                            };
                            return (None, None, clicked);
                        }
                        // The dropdowns give way to the action, never the other way round.
                        let spare =
                            (ui.available_width() - action.size(ui).x - FOOTER_GAP * 2.0).max(0.0);
                        let select_room = spare / 2.0;
                        let provider = cropped_select(
                            ui,
                            "ai-provider",
                            &self.provider,
                            &provider_options,
                            select_room,
                        );
                        let model = cropped_select(
                            ui,
                            "ai-model",
                            &self.model,
                            &model_options,
                            select_room,
                        );
                        let response = action.show(ui, palette);
                        let clicked = if stop_hint.is_empty() {
                            response.clicked()
                        } else {
                            response.on_hover_text(stop_hint).clicked()
                        };
                        (provider, model, clicked)
                    })
                    .inner;
                    if plan_mode != self.agent.plan {
                        self.agent.plan = plan_mode;
                    }
                    chosen
                };
                if action_clicked {
                    match action_state {
                        ActionState::StopMain => {
                            self.agent.stop_command(&mut session);
                            self.agent.stop();
                        }
                        ActionState::StopSubagents => {
                            self.agent.stop_subagents();
                        }
                        ActionState::Send => submit = true,
                    }
                }
                if let Some(index) = chosen_provider {
                    self.provider = index;
                    // A provider starts on its first model, like the reference.
                    self.model = self
                        .providers
                        .get(index)
                        .and_then(|provider| provider.models.first())
                        .cloned()
                        .unwrap_or_default();
                }
                if let Some(model) = chosen_model {
                    self.model = model;
                }
            });

        // The chat list, the open chat, or a sub-agent's transcript.
        let mut reply = TranscriptReply::default();
        let source = match self.view {
            ChatView::List => None,
            ChatView::Chat => Some(TranscriptSource::Main),
            ChatView::Subagent(index) => Some(TranscriptSource::Subagent(index)),
            ChatView::Stats(_) => None,
        };
        if let ChatView::Stats(chat) = self.view {
            self.usage_page(ui, palette, muted, chat);
        } else if source.is_none() {
            self.chat_list(ui, palette, muted);
            if self.view != ChatView::List {
                // The composer and terminal borrow still belong to the chat just left.
                context.session = host_session;
                self.save_state(context);
                return;
            }
        } else if let Some(source) = source {
            let scroll = egui::ScrollArea::vertical()
                .id_salt("ai-transcript")
                .max_height(ui.available_height())
                .auto_shrink([false, false])
                .stick_to_bottom(true)
                .show(ui, |ui| {
                    self.transcript(ui, palette, muted, &mut session, source)
                });
            reply = scroll.inner;

            // The message the transcript scrolled past the top stays pinned there, as in the
            // reference chat: a long reply cannot push it out of sight. It opens the same
            // editor as the message it copies.
            if source == TranscriptSource::Main
                && self.editing.is_none()
                && let Some(pinned) =
                    self.pinned_bubble(ui, palette, scroll.inner_rect, &reply.bubbles)
                && pinned.clicked
            {
                self.edit_prompt(pinned.index);
            }
        }
        if let Some((index, text)) = reply.submitted {
            self.replace_prompt(
                index,
                &text,
                context.settings,
                &context.host_label,
                &context.environment,
            );
        }

        // A popup the tags opened sits over the pane, so a press anywhere else closes it.
        self.tools_popover(ui, palette);
        self.subagents_popover(ui, palette);

        if let Some((allow, remember, everything)) = prompts.approval {
            if everything {
                self.prompt_agent(prompt_target)
                    .approve_everything(&mut session);
            } else {
                self.prompt_agent(prompt_target)
                    .approve(allow, remember, &mut session);
            }
        }
        if prompts.stop {
            self.questions = QuestionWizard::default();
            self.stop_prompted(prompt_target);
        }
        if prompts.allow_session {
            self.prompt_agent(prompt_target)
                .allow_everything(&mut session);
        } else if let Some((allow, always)) = prompts.permission {
            if always
                && let Some((_, Some(tool), _)) = &pending.allowing
                && let Some(key) = setting_key(tool)
            {
                context.set_text(&key, if allow { "allow" } else { "deny" });
            }
            self.prompt_agent(prompt_target)
                .answer_permission(allow, &mut session);
        }
        if let Some(answers) = prompts.answers {
            self.questions = QuestionWizard::default();
            self.prompt_agent(prompt_target)
                .answer(&answers, &mut session);
        }
        if let Some((allow, always)) = prompts.extension {
            self.prompt_agent(prompt_target)
                .answer_extension(allow, always, &mut session);
        }
        if let Some((allow, always)) = prompts.host {
            if always
                && let Some((_, host)) = &pending.host
            {
                let (key, other) = if allow {
                    (SETTING_REACH_ALLOW, SETTING_REACH_DENY)
                } else {
                    (SETTING_REACH_DENY, SETTING_REACH_ALLOW)
                };
                // An answer replaces the opposite one, so a host cannot sit in both lists.
                let mut answered = setting_rules(context.settings, key).unwrap_or_default();
                if !answered.iter().any(|saved| saved == &host.id) {
                    answered.push(host.id.clone());
                }
                let mut contradicted = setting_rules(context.settings, other).unwrap_or_default();
                contradicted.retain(|saved| saved != &host.id);
                context.set_value(key, serde_json::json!(answered));
                context.set_value(other, serde_json::json!(contradicted));
            }
            self.prompt_agent(prompt_target)
                .answer_connect(allow, &mut session);
        }
        if let Some(password) = prompts.host_password {
            self.host_password.clear();
            // A refused password brings the card back with the reason, and it takes the
            // keyboard again.
            self.host_focused = None;
            self.prompt_agent(prompt_target)
                .supply_host_password(&password);
        }
        match prompts.sudo {
            Some(SudoAnswer::Run) => {
                let password = std::mem::take(&mut self.sudo);
                // The card is done with: a refused password brings it back, and that card
                // takes the keyboard again instead of waiting for a click.
                self.sudo_focused = None;
                self.prompt_agent(prompt_target)
                    .submit_sudo(&password, &mut session);
            }
            Some(SudoAnswer::Cancel) => self.prompt_agent(prompt_target).cancel_sudo(&mut session),
            None => {}
        }
        match prompts.git_auth {
            Some(GitAuthAnswer::Submit(username, password)) => {
                self.git_username.clear();
                self.git_password.clear();
                self.git_focused = None;
                self.prompt_agent(prompt_target)
                    .submit_git_auth(&username, &password, &mut session);
            }
            Some(GitAuthAnswer::Cancel) => {
                self.git_username.clear();
                self.git_password.clear();
                self.git_focused = None;
                self.prompt_agent(prompt_target)
                    .cancel_git_auth(&mut session);
            }
            None => {}
        }
        // A sub-agent's "always" answers join the main conversation, so every other
        // sub-agent and the next run inherit them.
        match prompt_target {
            PromptTarget::Subagent(index) => self.agent.adopt_subagent_rules(index),
            PromptTarget::Background(index) => self.agent.adopt_background_rules(index),
            PromptTarget::Main => {}
        }

        if submit
            && !busy
            && let Some(slash) = &slash
            && let Some(exact) = slash.exact
        {
            command = Some(exact);
        }
        if compact_clicked {
            self.compact_now(context.settings, &context.host_label);
        } else if let Some(command) = command {
            self.run_command(command, context.settings, &context.host_label);
        } else if submit
            && (self.view == ChatView::List || self.summary.is_none())
            && self.has_prompt()
        {
            // Say why nothing would go out instead of dropping the message silently.
            if let Err(error) = self.ready() {
                self.report_error(error);
            } else {
                // A prompt typed on the chat list always starts a separate chat.
                if self.view == ChatView::List {
                    self.file_chat();
                    self.reset_chat();
                }
                self.view = ChatView::Chat;
                // The toggle attaches the live terminal screen to this one message.
                let terminal = self.attach_terminal.then(|| {
                    host_session
                        .as_ref()
                        .map(|access| access.screen_text())
                        .unwrap_or_default()
                });
                let text = self.draft.trim().to_owned();
                let message = self.message_with_attachments(&text, terminal.as_deref());
                let meta = UserMeta {
                    attachments: self.attachments.len(),
                    terminal: terminal.is_some(),
                };
                let images = self.attached_images();
                self.draft.clear();
                self.attachments.clear();
                self.attach_terminal = false;
                if self.agent.blocked() && queue {
                    // Alt+Enter holds the message back until the run is over, behind any
                    // that are already waiting.
                    self.queued.push(Queued {
                        text,
                        message,
                        meta,
                        images,
                    });
                } else if self.agent.blocked() {
                    // Anything else joins the conversation the agent is in the middle of.
                    self.agent.inject_user_with_images(&message, meta, images);
                } else {
                    self.send_message(
                        &message,
                        meta,
                        images,
                        context.settings,
                        &context.host_label,
                        &context.environment,
                    );
                }
            }
        }

        context.session = host_session;
        self.save_state(context);
    }
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;
    /// No secret settings in these tests: panes read them through the context.
    static EMPTY_SECRETS: std::collections::BTreeMap<String, String> =
        std::collections::BTreeMap::new();

    /// Pane widths the layout tests draw at.
    const WIDE_PANE: f32 = 560.0;
    const NARROW_PANE: f32 = 120.0;
    const ONE_CHAT_RESPONSE: usize = 1;
    /// Chat calls the refusing stand-in answers before it stops listening.
    const ANSWERING_BELOW_CALLS: usize = 8;
    const PROMPT_SCROLL_TOP_TOLERANCE: f32 = 20.0;
    /// Highest a pinned bubble's text may start: the transcript sits just under the
    /// pane's own controls.
    const PINNED_TOP_MAX: f32 = 100.0;

    use super::super::protocol::ApiMessage;
    use super::super::settings_ui::{API_KEYS_KEY, provider_secret_field};
    use super::*;
    use wassh_core::Palette;
    use wassh_ui::widgets::{COPIED_GLYPH, COPY_GLYPH};

    /// The app's connections, holding the hosts a card test needs named.
    struct SavedHosts(Vec<RemoteHost>);

    impl crate::plugin::RemoteHosts for SavedHosts {
        fn hosts(&self) -> &[RemoteHost] {
            &self.0
        }
        fn connect(&mut self, _handle: &str, _host_id: &str) {}
        fn state(&self, _handle: &str) -> crate::plugin::RemoteState {
            crate::plugin::RemoteState::Idle
        }
        fn supply_password(&mut self, _handle: &str, _password: &str) {}
        fn session(
            &mut self,
            _handle: &str,
        ) -> Option<&mut dyn crate::plugin::SessionAccess> {
            None
        }
        fn close(&mut self, _handle: &str) {}
    }

    /// Draw two frames and return the painted text.
    fn draw(plugin: &mut AiAgent, settings: &mut serde_json::Map<String, Value>) -> Vec<String> {
        draw_with_secrets(plugin, settings, &EMPTY_SECRETS)
    }

    /// Draw with a decrypted vault behind the pane.
    fn draw_with_secrets(
        plugin: &mut AiAgent,
        settings: &mut serde_json::Map<String, Value>,
        secrets: &std::collections::BTreeMap<String, String>,
    ) -> Vec<String> {
        draw_with(plugin, settings, secrets, None)
    }

    /// Draw the pane with a remote broker behind it, and return the painted text.
    fn draw_with(
        plugin: &mut AiAgent,
        settings: &mut serde_json::Map<String, Value>,
        secrets: &std::collections::BTreeMap<String, String>,
        remote: Option<std::rc::Rc<std::cell::RefCell<dyn crate::plugin::RemoteHosts>>>,
    ) -> Vec<String> {
        let ctx = egui::Context::default();
        let palette = Palette::dark();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::Vec2::new(560.0, 760.0),
            )),
            ..Default::default()
        };
        let mut painted = Vec::new();
        for _ in 0..2 {
            let mut context = PluginContext {
                palette,
                host_label: "dev".to_owned(),
                environment: "a test shell".to_owned(),
                status: SessionStatus::Connected,
                settings,
                scope: "host-1".to_owned(),
                session: None,
                events: &[],
                pending_input: Vec::new(),
                repaint_after: None,
                secrets,
                secret_writes: Vec::new(),
                remote: remote.clone(),
                mounts: None,
                shared_chats: None,
            };
            let mut output = ctx.run_ui(input.clone(), |ui| plugin.show(ui, &mut context));
            let shapes = std::mem::take(&mut output.shapes);
            painted.clear();
            for clipped in shapes {
                if let egui::Shape::Text(text) = clipped.shape {
                    painted.push(text.galley.text().to_owned());
                }
            }
            output.drop_without_applying_deltas();
        }
        painted
    }

    /// One frame of the pane with `events`, collecting every painted text and its position.
    fn frame(
        plugin: &mut AiAgent,
        settings: &mut serde_json::Map<String, Value>,
        ctx: &egui::Context,
        events: Vec<egui::Event>,
    ) -> Vec<(i32, i32, String)> {
        frame_at(plugin, settings, ctx, events, WIDE_PANE)
    }

    /// One frame of the pane drawn `width` points wide.
    fn frame_at(
        plugin: &mut AiAgent,
        settings: &mut serde_json::Map<String, Value>,
        ctx: &egui::Context,
        events: Vec<egui::Event>,
        width: f32,
    ) -> Vec<(i32, i32, String)> {
        frame_commands(plugin, settings, ctx, events, width).0
    }

    /// One frame drawn `width` points wide: every painted text and what it asked the
    /// platform to do (a clipboard copy, say).
    fn frame_commands(
        plugin: &mut AiAgent,
        settings: &mut serde_json::Map<String, Value>,
        ctx: &egui::Context,
        events: Vec<egui::Event>,
        width: f32,
    ) -> (Vec<(i32, i32, String)>, Vec<egui::OutputCommand>) {
        let (texts, _, commands) = frame_bodies(plugin, settings, ctx, events, width);
        let mut rows: Vec<_> = texts
            .into_iter()
            .map(|(rect, text)| (rect.min.y as i32, rect.min.x as i32, text))
            .collect();
        rows.sort();
        (rows, commands)
    }

    /// One frame drawn `width` points wide: the box of every painted text, the box of every
    /// painted rectangle, and what it asked the platform to do.
    fn frame_bodies(
        plugin: &mut AiAgent,
        settings: &mut serde_json::Map<String, Value>,
        ctx: &egui::Context,
        events: Vec<egui::Event>,
        width: f32,
    ) -> (
        Vec<(egui::Rect, String)>,
        Vec<egui::Rect>,
        Vec<egui::OutputCommand>,
    ) {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::Vec2::new(width, 760.0),
            )),
            events,
            ..Default::default()
        };
        frame_bodies_with(plugin, settings, ctx, input)
    }

    /// One frame with an explicit raw input: the pane's painted text, rectangles and
    /// platform commands.
    fn frame_bodies_with(
        plugin: &mut AiAgent,
        settings: &mut serde_json::Map<String, Value>,
        ctx: &egui::Context,
        input: egui::RawInput,
    ) -> (
        Vec<(egui::Rect, String)>,
        Vec<egui::Rect>,
        Vec<egui::OutputCommand>,
    ) {
        let mut context = PluginContext {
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
        };
        let mut output = ctx.run_ui(input, |ui| plugin.show(ui, &mut context));
        let commands = std::mem::take(&mut output.platform_output.commands);
        let shapes = std::mem::take(&mut output.shapes);
        output.drop_without_applying_deltas();
        let mut texts = Vec::new();
        let mut rects = Vec::new();
        for clipped in shapes {
            let bounds = clipped.shape.visual_bounding_rect();
            match clipped.shape {
                egui::Shape::Text(text) => texts.push((bounds, text.galley.text().to_owned())),
                egui::Shape::Rect(_) => rects.push(bounds),
                _ => {}
            }
        }
        (texts, rects, commands)
    }

    /// The events that click once at `pos`.
    fn click_events(pos: egui::Pos2) -> Vec<egui::Event> {
        vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: Default::default(),
            },
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: Default::default(),
            },
        ]
    }

    /// A provider stand-in: lists `models` and answers one chat call with `chat`, then
    /// reports the chat request it was sent.
    fn provider(
        chat: &'static str,
        models: &'static str,
    ) -> (String, std::sync::mpsc::Receiver<String>) {
        answering("text/event-stream", chat, models)
    }

    /// A provider stand-in whose chat call answers with `body` of `content_type`.
    ///
    /// Summaries ask for a plain JSON completion rather than a stream.
    fn answering(
        content_type: &'static str,
        body: &'static str,
        models: &'static str,
    ) -> (String, std::sync::mpsc::Receiver<String>) {
        answering_repeated(content_type, body, models, ONE_CHAT_RESPONSE)
    }

    /// A provider stand-in that answers a bounded number of chat calls.
    fn answering_repeated(
        content_type: &'static str,
        body: &'static str,
        models: &'static str,
        chat_responses: usize,
    ) -> (String, std::sync::mpsc::Receiver<String>) {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a free port");
        let port = listener.local_addr().expect("the bound address").port();
        let (sender, requests) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut chat_count = 0;
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else {
                    break;
                };
                let request = read_request(&mut stream);
                let path = request
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or_default()
                    .to_owned();
                let reply = if path.contains("models") {
                    http_response("application/json", models)
                } else {
                    http_response(content_type, body)
                };
                let _ = stream.write_all(reply.as_bytes());
                if !path.contains("models") {
                    let _ = sender.send(request);
                    chat_count += 1;
                    if chat_count >= chat_responses {
                        break;
                    }
                }
            }
        });
        (format!("http://127.0.0.1:{port}"), requests)
    }

    /// A provider stand-in that answers a chat call only while it fits `limit` bytes and
    /// refuses the larger ones with `refusal` and a 400, as a model whose real window is
    /// smaller than the settings say it is.
    fn answering_below(
        limit: usize,
        refusal: &str,
        body: &'static str,
        models: &'static str,
    ) -> (String, std::sync::mpsc::Receiver<String>) {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a free port");
        let port = listener.local_addr().expect("the bound address").port();
        let (sender, requests) = std::sync::mpsc::channel();
        let refusal = refusal.to_owned();
        std::thread::spawn(move || {
            let mut chat_calls = 0;
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else {
                    break;
                };
                let request = read_request(&mut stream);
                let path = request
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or_default()
                    .to_owned();
                let reply = if path.contains("models") {
                    http_response("application/json", models)
                } else if request.len() <= limit {
                    http_response("application/json", body)
                } else {
                    http_error_response(400, &refusal)
                };
                let _ = stream.write_all(reply.as_bytes());
                if !path.contains("models") {
                    let _ = sender.send(request);
                    chat_calls += 1;
                    if chat_calls >= ANSWERING_BELOW_CALLS {
                        break;
                    }
                }
            }
        });
        (format!("http://127.0.0.1:{port}"), requests)
    }

    /// One readable HTTP refusal: the status and the provider's message.
    fn http_error_response(status: u16, message: &str) -> String {
        let body = format!("{{\"error\":{{\"message\":\"{message}\"}}}}");
        format!(
            "HTTP/1.1 {status} Error\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
             connection: close\r\n\r\n{body}",
            body.len()
        )
    }

    /// One readable HTTP response: the body is measured, so the peer needs no chunking.
    fn http_response(content_type: &str, body: &str) -> String {        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\n\
             connection: close\r\n\r\n{body}",
            body.len()
        )
    }

    /// Read one whole HTTP request: the head, then the announced body.
    fn read_request(stream: &mut std::net::TcpStream) -> String {
        use std::io::Read;
        let mut request = Vec::new();
        let mut chunk = [0u8; 4096];
        while let Ok(read @ 1..) = stream.read(&mut chunk) {
            request.extend_from_slice(&chunk[..read]);
            let Some(head) = request.windows(4).position(|window| window == b"\r\n\r\n") else {
                continue;
            };
            let head_text = String::from_utf8_lossy(&request[..head]).to_lowercase();
            let length: usize = head_text
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|value| value.trim().parse().ok())
                .unwrap_or(0);
            if request.len() >= head + 4 + length {
                break;
            }
        }
        String::from_utf8_lossy(&request).into_owned()
    }

    #[test]
    fn a_prompt_is_sent_to_the_provider_and_its_answer_shown() {
        // What OpenAI-compatible providers really send: a role-only event, a blank line
        // between events, then the text.
        const CHAT: &str = "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\"}}]}\n\n\
                            data: {\"choices\":[{\"delta\":{\"content\":\"hello back\"}}]}\n\n\
                            data: [DONE]\n\n";
        const MODELS: &str = "{\"data\":[{\"id\":\"test-model\"}]}";
        let (base_url, requests) = provider(CHAT, MODELS);
        let mut settings: serde_json::Map<String, Value> = [(
            PROVIDERS_KEY.to_owned(),
            json!([{ "id": "local", "name": "Local", "protocol": "openai",
                     "baseUrl": base_url, "models": ["test-model"] }]),
        )]
        .into_iter()
        .collect();
        let mut plugin = AiAgent::default();
        let ctx = egui::Context::default();
        plugin.draft = "hello".to_owned();
        // The composer panel settles its height on the first frame.
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let send = rows
            .iter()
            .find(|(_, _, text)| text == "Send")
            .cloned()
            .expect("the composer has a Send button");
        let pos = egui::Pos2::new(send.1 as f32 + 4.0, send.0 as f32 + 4.0);
        frame(
            &mut plugin,
            &mut settings,
            &ctx,
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: Default::default(),
                },
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: Default::default(),
                },
            ],
        );

        // The worker posts the completion as soon as the pane is drawn again.
        let request = requests
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the provider was never asked");
        assert!(request.contains("\"model\": \"test-model\""), "{request}");
        assert!(request.contains("\"content\": \"hello\""), "{request}");

        // And the answer lands in the transcript.
        let answered = |plugin: &AiAgent| {
            plugin.agent.turns.iter().any(
                |turn| matches!(turn, Turn::Assistant { text, .. } if text.contains("hello back")),
            )
        };
        for _ in 0..50 {
            frame(&mut plugin, &mut settings, &ctx, Vec::new());
            if answered(&plugin) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            answered(&plugin),
            "the answer never reached the transcript: {:?}",
            plugin.agent.turns
        );
    }

    #[test]
    fn an_interrupted_run_is_picked_up_by_continue() {
        const CHAT: &str = "data: {\"choices\":[{\"delta\":{\"content\":\"resumed\"}}]}\n\n\
                            data: [DONE]\n\n";
        const MODELS: &str = "{\"data\":[{\"id\":\"test-model\"}]}";
        let (base_url, requests) = provider(CHAT, MODELS);
        let mut settings: serde_json::Map<String, Value> = [(
            PROVIDERS_KEY.to_owned(),
            json!([{ "id": "local", "name": "Local", "protocol": "openai",
                     "baseUrl": base_url, "models": ["test-model"] }]),
        )]
        .into_iter()
        .collect();
        let mut plugin = AiAgent::default();
        let ctx = egui::Context::default();
        // A run cut off after the prompt went out: no reply ever came back.
        assert!(plugin.agent.push_user("hello", UserMeta::default()));
        plugin.agent.turns.push(Turn::Assistant {
            text: String::new(),
            stopped: true,
        });

        // The composer panel settles its height on the first frame.
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let resume = rows
            .iter()
            .find(|(_, _, text)| text == "Continue")
            .cloned()
            .unwrap_or_else(|| panic!("nothing offers to continue the run: {rows:?}"));
        let pos = egui::Pos2::new(resume.1 as f32 + 4.0, resume.0 as f32 + 4.0);
        frame(
            &mut plugin,
            &mut settings,
            &ctx,
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: Default::default(),
                },
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: Default::default(),
                },
            ],
        );

        let request = requests
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the cut-off run was never resumed");
        assert!(request.contains("\"content\": \"hello\""), "{request}");
    }

    #[test]
    fn the_pane_opens_on_the_chat_list_with_a_hint() {
        let mut plugin = AiAgent::default();
        let mut settings = serde_json::Map::new();
        // Nothing is configured yet, so the pane says where to add a provider.
        let painted = draw(&mut plugin, &mut settings);
        let texts: Vec<&str> = painted.iter().map(String::as_str).collect();
        assert!(
            texts.contains(&"No model providers configured — add one in Options."),
            "the missing-provider hint is not shown: {texts:?}"
        );
        assert_eq!(plugin.view, ChatView::List, "the list opens when no chat does");
        assert!(
            texts.contains(&CHAT_LIST_HEADING),
            "the chat list is not shown: {texts:?}"
        );
        assert!(
            texts.contains(&CHAT_LIST_EMPTY),
            "an empty list says so: {texts:?}"
        );
        // An idle pane says nothing in the header: the title sits in the body.
        assert_eq!(plugin.header_status(), None);
        assert!(texts.contains(&"Send"), "composer missing: {texts:?}");
        assert!(
            texts.contains(&ATTACH_GLYPH),
            "attach button missing: {texts:?}"
        );
        assert!(
            texts.contains(&TERMINAL_ATTACH_GLYPH),
            "terminal-context toggle missing: {texts:?}"
        );
    }

    /// A chat stored far over its model's window, on a provider at `base_url`.
    fn chat_over_its_window(
        base_url: &str,
        auto_compact: bool,
    ) -> (serde_json::Map<String, Value>, AiAgent) {
        let mut settings: serde_json::Map<String, Value> = [
            (
                PROVIDERS_KEY.to_owned(),
                json!([{ "id": "local", "name": "Local", "protocol": "openai",
                         "baseUrl": base_url, "models": ["test-model"] }]),
            ),
            // A window small enough that the stored conversation is already over it.
            (
                SETTING_MODEL_CONTEXTS.to_owned(),
                json!([{ "model": "test-model", "tokens": 9_000 }]),
            ),
            (SETTING_AUTO_COMPACT.to_owned(), json!(auto_compact)),
        ]
        .into_iter()
        .collect();

        let filler = "detail ".repeat(400);
        let mut history = Vec::new();
        let mut turns = Vec::new();
        for step in 0..5 {
            let question = format!("question {step} {filler}");
            history.push(json!({ "role": "user", "content": question }));
            history.push(json!({
                "role": "assistant",
                "content": format!("answer {step} {filler}"),
                "toolCalls": []
            }));
            turns.push(json!({ "role": "user", "text": question }));
            turns.push(json!({ "role": "assistant", "text": format!("answer {step}") }));
        }
        settings.insert(
            CONVERSATION_KEY.to_owned(),
            json!({
                "version": DATA_VERSION,
                "title": "Compaction test",
                "model": "test-model",
                "provider": "local",
                "cwd": "/srv/app",
                "turns": turns,
                "history": history
            }),
        );
        (settings, AiAgent::default())
    }

    #[test]
    fn a_conversation_over_the_model_window_is_compacted_into_a_summary() {
        const SUMMARY: &str = "{\"choices\":[{\"message\":{\"content\":\"Goal: ship the daemon\"}}]}";
        const MODELS: &str = "{\"data\":[{\"id\":\"test-model\"}]}";
        let (base_url, requests) = answering("application/json", SUMMARY, MODELS);
        let (mut settings, mut plugin) = chat_over_its_window(&base_url, true);
        settings.remove(SETTING_AUTO_COMPACT);
        let filler = "detail ".repeat(400);
        let ctx = egui::Context::default();
        for _ in 0..50 {
            frame(&mut plugin, &mut settings, &ctx, Vec::new());
            if !plugin.agent.compacted.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        assert_eq!(
            plugin.agent.compacted,
            ["Goal: ship the daemon"],
            "the summary never came back: error {:?}, pending {}, history {}",
            plugin.error,
            plugin.summary.is_some(),
            plugin.agent.history.len()
        );
        assert_eq!(
            plugin.agent.history.len(),
            COMPACT_KEEP_MESSAGES,
            "the recent messages stay in the history"
        );
        let first = plugin.agent.history.first().cloned();
        assert_eq!(
            first,
            Some(crate::ai_agent::protocol::ApiMessage::User {
                content: format!("question 2 {filler}"),
                images: Vec::new(),
            }),
            "the history keeps the messages after the fold point"
        );
        assert!(
            plugin.agent.turns.iter().any(
                |turn| matches!(turn, Turn::Notice(text) if text.starts_with(COMPACTED_NOTICE))
            ),
            "the transcript says the chat was compacted: {:?}",
            plugin.agent.turns
        );
        let request = requests
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the summariser was called");
        assert!(
            request.contains("Summarise the conversation above"),
            "the model was asked for a summary: {request}"
        );
        assert!(
            !request.contains("question 4"),
            "only what is being folded goes to the summariser: {request}"
        );
    }

    #[test]
    fn an_oversized_chat_is_summarized_in_context_sized_chunks() {
        const CONTEXT_TOKENS: usize = 2_500;
        const SUMMARY_REQUESTS: usize = 4;
        const SUMMARY: &str =
            "{\"choices\":[{\"message\":{\"content\":\"Goal: ship the daemon\"}}]}";
        const MODELS: &str = "{\"data\":[{\"id\":\"test-model\"}]}";
        let (base_url, requests) =
            answering_repeated("application/json", SUMMARY, MODELS, SUMMARY_REQUESTS);
        let (mut settings, mut plugin) = chat_over_its_window(&base_url, true);
        settings.insert(
            SETTING_MODEL_CONTEXTS.to_owned(),
            json!([{ "model": "test-model", "tokens": CONTEXT_TOKENS }]),
        );
        let ctx = egui::Context::default();
        for _ in 0..50 {
            frame(&mut plugin, &mut settings, &ctx, Vec::new());
            if !plugin.agent.compacted.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        assert_eq!(
            plugin.agent.compacted,
            ["Goal: ship the daemon"],
            "the chunked summary did not complete: error {:?}, pending {}, requests {}",
            plugin.error,
            plugin.summary.is_some(),
            requests.try_iter().count()
        );
        for _ in 0..SUMMARY_REQUESTS {
            let request = requests
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("each summary chunk was sent");
            let body = request
                .split("\r\n\r\n")
                .nth(1)
                .expect("the request has a body");
            let payload: Value = serde_json::from_str(body).expect("the request body is JSON");
            let content = payload["messages"][0]["content"]
                .as_str()
                .expect("the request contains the summary input");
            let input_budget =
                (CONTEXT_TOKENS - SUMMARY_MAX_TOKENS - SUMMARY_CONTEXT_RESERVE_TOKENS)
                    * CHARS_PER_TOKEN;
            assert!(
                content.chars().count() <= input_budget,
                "summary input exceeds the model window: {} > {input_budget}",
                content.chars().count()
            );
        }
    }

    #[test]
    fn a_refused_summary_is_folded_in_two_steps() {
        const SUMMARY: &str =
            "{\"choices\":[{\"message\":{\"content\":\"Goal: ship the daemon\"}}]}";
        const MODELS: &str = "{\"data\":[{\"id\":\"test-model\"}]}";
        // The provider refuses a request of more than 5 kB, which the whole part is and each
        // half is not: the fold has to do it in two steps to finish.
        const LIMIT: usize = 5_000;
        let (base_url, requests) = answering_below(
            LIMIT,
            "the input length exceeds the context length",
            SUMMARY,
            MODELS,
        );
        let provider = ProviderConfig {
            id: "local".to_owned(),
            name: "Local".to_owned(),
            base_url,
            models: vec!["test-model".to_owned()],
            ..ProviderConfig::default()
        };
        let text = "detail ".repeat(900);
        let mut asked = 0;
        let summary = fold_summary(
            &provider,
            "",
            "test-model",
            String::new(),
            &text,
            SUMMARY_SPLIT_DEPTH,
            &mut asked,
        )
        .expect("the refused part was not split");
        assert_eq!(summary, "Goal: ship the daemon");

        let sent: Vec<String> = (0..3)
            .map(|_| {
                requests
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .expect("the part, then its two halves were sent")
            })
            .collect();
        assert!(
            !sent[0].contains("Previous summary"),
            "the whole part is asked first"
        );
        let carried = sent
            .iter()
            .filter(|request| request.contains("Previous summary"))
            .count();
        assert_eq!(carried, 1, "the second step did not carry the first summary");
    }

    #[test]
    fn a_refusal_that_is_not_about_size_is_not_split() {
        const MODELS: &str = "{\"data\":[{\"id\":\"test-model\"}]}";
        // A refused key or a broken endpoint would fail however small the request is, so the
        // fold reports it instead of multiplying it.
        let (base_url, requests) = answering_below(
            0,
            "invalid api key",
            "{\"choices\":[]}",
            MODELS,
        );
        let provider = ProviderConfig {
            id: "local".to_owned(),
            name: "Local".to_owned(),
            base_url,
            models: vec!["test-model".to_owned()],
            ..ProviderConfig::default()
        };
        let text = "detail ".repeat(900);
        let mut asked = 0;
        let error = fold_summary(
            &provider,
            "",
            "test-model",
            String::new(),
            &text,
            SUMMARY_SPLIT_DEPTH,
            &mut asked,
        )
        .expect_err("a refused key was folded anyway");
        assert!(error.contains("invalid api key"), "{error}");
        assert_eq!(asked, 1, "a failure no split fixes was asked about twice");
        assert_eq!(requests.try_iter().count(), 1);
    }

    #[test]
    fn a_summary_is_not_split_below_a_useful_size() {
        assert!(split_in_half("short").is_none(), "a tiny text was split");
        let text = "detail ".repeat(super::SUMMARY_SPLIT_MIN_CHARS);
        let (first, second) = split_in_half(&text).expect("a big text is split");
        assert!(!first.is_empty() && !second.is_empty());
        assert_eq!(first.len() + second.len(), text.len(), "a character was lost");
        let middle = text.chars().count() / 2;
        assert!(
            (first.chars().count() as i64 - middle as i64).abs() < 200,
            "the halves are not halves: {} and {}",
            first.chars().count(),
            second.chars().count()
        );
    }

    #[test]
    fn a_fold_that_fails_is_asked_for_once_and_said_once() {
        const SUMMARY: &str = "{\"choices\":[{\"message\":{\"content\":\"Goal: ship it\"}}]}";
        const MODELS: &str = "{\"data\":[{\"id\":\"test-model\"}]}";
        // The provider refuses every summary as too long, which is what the two-step fold
        // answers with a smaller part; it is refused too, and the chat is left alone.
        let (base_url, requests) = answering_below(
            0,
            "the input length exceeds the context length",
            SUMMARY,
            MODELS,
        );
        let (mut settings, mut plugin) = chat_over_its_window(&base_url, true);
        let ctx = egui::Context::default();
        for _ in 0..40 {
            frame(&mut plugin, &mut settings, &ctx, Vec::new());
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        let mut asked: Vec<String> = requests
            .try_iter()
            .filter(|request| request.contains("Summarise the conversation above"))
            .collect();
        assert!(
            asked.len() > 1,
            "the fold gave up without asking for a smaller part"
        );
        let after_failure = asked.len();
        // Frames keep coming; a fold that has already failed is not asked for again.
        for _ in 0..20 {
            frame(&mut plugin, &mut settings, &ctx, Vec::new());
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        asked.extend(
            requests
                .try_iter()
                .filter(|request| request.contains("Summarise the conversation above")),
        );
        assert_eq!(
            asked.len(),
            after_failure,
            "the summariser was asked again after it failed"
        );
        let warnings = plugin
            .agent
            .turns
            .iter()
            .filter(|turn| matches!(turn, Turn::Notice(text) if text.starts_with(COMPACT_FAILED_NOTICE)))
            .count();
        assert_eq!(
            warnings, 1,
            "the warning is said once: {:?}",
            plugin.agent.turns
        );
        // The notice says the fold was tried in parts, so the refusal is not mistaken for a
        // single oversized request.
        assert!(
            plugin.agent.turns.iter().any(|turn| matches!(
                turn,
                Turn::Notice(text) if text.contains("asked for in") && text.contains("parts")
            )),
            "the warning does not say it was tried in smaller parts: {:?}",
            plugin.agent.turns
        );
        assert!(
            plugin.agent.compacted.is_empty(),
            "a failed fold left a summary behind"
        );
        assert_eq!(plugin.agent.history.len(), 10, "the chat is left as it was");
        assert!(plugin.summary.is_none(), "a fold is still running");
    }

    #[test]
    fn compact_by_hand_still_tries_after_a_failed_fold() {
        const MODELS: &str = "{\"data\":[{\"id\":\"test-model\"}]}";
        let (base_url, _requests) = answering_repeated(
            "application/json",
            "{\"error\":{\"message\":\"the input length exceeds the context length\"}}",
            MODELS,
            6,
        );
        let (mut settings, mut plugin) = chat_over_its_window(&base_url, true);
        let ctx = egui::Context::default();
        for _ in 0..20 {
            frame(&mut plugin, &mut settings, &ctx, Vec::new());
            if plugin.compact_failed {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(plugin.compact_failed, "the automatic fold never failed");
        plugin.run_command(COMPACT_COMMAND, &settings, "dev");
        assert!(
            plugin.summary.is_some(),
            "Compact did nothing once the automatic fold had failed"
        );
    }

    #[test]
    fn a_longer_script_timeout_asks_the_user_first() {
        let mut plugin = AiAgent::default();
        plugin.agent.phase = Some(Phase::Extending {
            call: super::super::protocol::ApiToolCall {
                id: "c1".to_owned(),
                name: super::super::protocol::TOOL_RUN_SCRIPT.to_owned(),
                arguments: r#"{"code":"return 1;","timeoutSeconds":120}"#.to_owned(),
            },
            turn: 0,
            seconds: 120,
            background: false,
        });
        let mut settings = serde_json::Map::new();
        let painted = draw(&mut plugin, &mut settings);
        let texts: Vec<&str> = painted.iter().map(String::as_str).collect();
        assert!(
            texts.contains(&"Allow a longer script?"),
            "the permission card is missing: {texts:?}"
        );
        assert!(
            texts.iter().any(|text| text.contains("120 seconds")),
            "the card says what it wants: {texts:?}"
        );
        assert!(
            texts.contains(&EXTENSION_ALWAYS_LABEL),
            "the card offers no session-wide answer: {texts:?}"
        );
        assert!(
            texts.contains(&SCRIPT_CODE_LABEL),
            "the card does not show the script it is about: {texts:?}"
        );
        assert!(
            !texts.contains(&"return 1;"),
            "the script is open on a card that has not asked: {texts:?}"
        );
    }

    #[test]
    fn the_extension_card_opens_the_script_it_asks_about() {
        let mut plugin = AiAgent::default();
        plugin.agent.phase = Some(Phase::Extending {
            call: super::super::protocol::ApiToolCall {
                id: "c1".to_owned(),
                name: super::super::protocol::TOOL_RUN_SCRIPT.to_owned(),
                arguments: r#"{"code":"await tools.run_command({command: \"uptime\"});","timeoutSeconds":120}"#.to_owned(),
            },
            turn: 0,
            seconds: 120,
            background: false,
        });
        let mut settings = serde_json::Map::new();
        let ctx = egui::Context::default();
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let mut state = egui::collapsing_header::CollapsingState::load_with_default_open(
            &ctx,
            egui::Id::unique(EXTENSION_SCRIPT_ID),
            false,
        );
        state.set_open(true);
        state.store(&ctx);
        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        assert!(
            rows.iter().any(|(_, _, text)| text.contains("run_command")),
            "the opened script is missing: {rows:?}"
        );
    }

    #[test]
    fn the_session_wide_extension_answers_the_card() {
        let mut plugin = AiAgent::default();
        plugin.agent.phase = Some(Phase::Extending {
            call: super::super::protocol::ApiToolCall {
                id: "c1".to_owned(),
                name: super::super::protocol::TOOL_RUN_SCRIPT.to_owned(),
                arguments: r#"{"code":"return 1;","timeoutSeconds":120}"#.to_owned(),
            },
            turn: 0,
            seconds: 120,
            background: false,
        });
        let mut settings = serde_json::Map::new();
        let ctx = egui::Context::default();
        // The card grows the composer panel, so it takes a frame to find its place.
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let always = rows
            .iter()
            .find(|(_, _, text)| text == EXTENSION_ALWAYS_LABEL)
            .cloned()
            .unwrap_or_else(|| panic!("the session-wide answer is missing: {rows:?}"));
        // It sits under the pair, so neither row has to scroll sideways.
        let once = rows
            .iter()
            .find(|(_, _, text)| text == "Allow once")
            .cloned()
            .expect("the card offers a once-off answer");
        assert!(
            always.0 > once.0,
            "the session-wide answer is not on its own line: {rows:?}"
        );
        frame(&mut plugin, &mut settings, &ctx, click(always));
        assert!(
            plugin.agent.allow_long_scripts,
            "the session-wide answer was not taken"
        );
        assert!(!plugin.agent.extending(), "the card is still up");
        plugin.agent.stop();
    }

    #[test]
    fn compacting_disables_the_composer_and_shows_a_progress_bar() {
        let mut plugin = two_prompts();
        let mut settings = serde_json::Map::new();
        let ctx = egui::Context::default();
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let (_sender, events) = std::sync::mpsc::channel();
        plugin.summary = Some((SummaryMode::Compact, CompactSpan { start: 0, end: 2 }, events));
        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let texts: Vec<&str> = rows.iter().map(|(_, _, text)| text.as_str()).collect();
        assert!(
            texts.contains(&COMPACTING_LABEL),
            "the bar says what is happening: {texts:?}"
        );
        // Typing cannot reach a disabled composer.
        frame(
            &mut plugin,
            &mut settings,
            &ctx,
            vec![egui::Event::Text("hello".to_owned())],
        );
        assert!(
            plugin.draft.is_empty(),
            "the disabled composer took text: {:?}",
            plugin.draft
        );
    }

    #[test]
    fn a_warm_provider_cache_defers_compaction_until_the_hard_limit() {
        let mut plugin = AiAgent::default();
        plugin.agent.prompt_chars = CHARS_PER_TOKEN * 5_000;
        // 100k window, 4k output reserve: hard limit 95,904 tokens; pressure starts at 90,000.
        plugin.agent.history.push(ApiMessage::User {
            content: "x".repeat(CHARS_PER_TOKEN * 69_000),
            images: Vec::new(),
        });
        assert!(
            !plugin.compaction_due(100_000),
            "74% of the window still leaves headroom"
        );
        plugin.agent.history.push(ApiMessage::User {
            content: "y".repeat(CHARS_PER_TOKEN * 17_000),
            images: Vec::new(),
        });
        assert!(
            plugin.compaction_due(100_000),
            "without cache evidence, pressure compacts"
        );

        let call = |cached| super::super::agent::CallUsage {
            input: 20_000,
            cached,
            ..Default::default()
        };
        plugin.agent.usage.push(call(12_000));
        assert!(
            !plugin.compaction_due(100_000),
            "a warm cache defers compaction"
        );
        plugin.agent.usage.push(call(1_000));
        assert!(
            plugin.compaction_due(100_000),
            "a cold cache compacts at the pressure threshold"
        );
        plugin.agent.usage.push(call(12_000));
        plugin.agent.history.push(ApiMessage::User {
            content: "z".repeat(CHARS_PER_TOKEN * 16_000),
            images: Vec::new(),
        });
        assert!(
            plugin.compaction_due(100_000),
            "the hard limit compacts even with a warm cache"
        );
    }

    #[test]
    fn automatic_compaction_runs_between_tool_rounds() {
        let mut plugin = AiAgent::default();
        plugin.providers.push(ProviderConfig {
            id: "local".to_owned(),
            name: "Local".to_owned(),
            protocol: Protocol::Openai,
            base_url: "http://127.0.0.1:1".to_owned(),
            models: vec!["test-model".to_owned()],
            embedding_model: None,
        });
        plugin.model = "test-model".to_owned();
        plugin.agent.prompt_chars = CHARS_PER_TOKEN * 5_000;
        plugin
            .agent
            .push_user(&"x".repeat(CHARS_PER_TOKEN * 86_000), UserMeta::default());
        for step in 0..4 {
            plugin.agent.history.push(ApiMessage::Assistant {
                content: String::new(),
                reasoning_content: None,
                tool_calls: vec![crate::ai_agent::protocol::ApiToolCall {
                    id: format!("c{step}"),
                    name: "read_file".to_owned(),
                    arguments: "{}".to_owned(),
                }],
            });
            plugin.agent.history.push(ApiMessage::Tool {
                tool_call_id: format!("c{step}"),
                content: "result".to_owned(),
            });
        }
        plugin.agent.needs_reply = true;
        let mut settings = serde_json::Map::new();
        settings.insert(
            SETTING_MODEL_CONTEXTS.to_owned(),
            json!([{ "model": "test-model", "tokens": 100_000 }]),
        );

        plugin.compact_if_needed(&settings, "dev");
        assert!(plugin.summary.is_some(), "the owed round was not compacted");
        assert!(plugin.compact_auto);
        assert!(plugin.agent.needs_reply, "the owed reply is preserved");
    }

    #[test]
    fn the_saved_plan_survives_a_reload() {
        const PLAN: &str = "- change the socket path";
        const NAME: &str = "change-socket";
        const TITLE: &str = "Change socket";
        let mut settings = serde_json::Map::new();
        settings.insert(
            CONVERSATION_KEY.to_owned(),
            json!({
                "title": "Planned work",
                "created": 7,
                "planMode": true,
                "planText": PLAN,
                "planName": NAME,
                "planTitle": TITLE,
                "plans": [{ "name": NAME, "title": TITLE, "content": PLAN, "created": 7 }],
                "turns": [],
                "history": []
            }),
        );
        let mut plugin = AiAgent::default();
        let mut context = undrawn(&mut settings, SessionStatus::Connected);
        plugin.poll(&mut context);
        assert_eq!(plugin.agent.plan_text, PLAN);
        assert_eq!(plugin.agent.plan_name, NAME);
        assert_eq!(plugin.agent.plan_title, TITLE);
        let plan = plugin.agent.plans.borrow().get(NAME).cloned().expect("saved plan");
        assert_eq!(plan.title, TITLE);
        assert_eq!(settings[CONVERSATION_KEY]["planText"], json!(PLAN));
        assert_eq!(settings[CONVERSATION_KEY]["plans"][0]["name"], json!(NAME));
    }

    #[test]
    fn the_saved_plan_stays_in_the_prompt() {
        let mut agent = Agent::new();
        agent.plan = true;
        agent.plan_text = "- read the daemon\n- change the socket path".to_owned();
        agent.plan_name = "fix-daemon".to_owned();
        agent.plan_title = "Fix daemon".to_owned();
        let prompt = AiAgent::prompt_text(
            &agent,
            &serde_json::Map::new(),
            "dev",
            "a test shell",
        );
        assert!(prompt.contains("save_plan"), "{prompt}");
        assert!(prompt.contains("list_plans"), "{prompt}");
        assert!(prompt.contains("Saved plan \"Fix daemon\" (fix-daemon):"), "{prompt}");
        assert!(prompt.contains("change the socket path"), "{prompt}");
    }

    #[test]
    fn plan_mode_does_not_compact() {
        let (base_url, _requests) = provider("", "{\"data\":[]}");
        let (settings, mut plugin) = chat_over_its_window(&base_url, true);
        plugin.agent.plan = true;
        plugin.compact_if_needed(&settings, "dev");
        assert!(
            plugin.summary.is_none(),
            "automatic compaction ran in Plan mode"
        );
        assert!(!plugin.compact_auto);
        assert!(!plugin.compact_failed);
        plugin.compact_now(&settings, "dev");
        assert!(
            plugin.summary.is_none(),
            "manual compaction ran in Plan mode"
        );
        assert_eq!(plugin.error.as_deref(), Some(COMPACT_PLAN_MODE));
    }

    #[test]
    fn a_compacting_chat_holds_the_owed_reply_until_the_fold_lands() {
        let mut plugin = AiAgent::default();
        assert!(plugin.agent.push_user("do the work", UserMeta::default()));
        plugin.agent.needs_reply = true;
        let (_sender, events) = std::sync::mpsc::channel();
        plugin.summary = Some((
            SummaryMode::Compact,
            CompactSpan { start: 0, end: 1 },
            events,
        ));
        let mut settings = serde_json::Map::new();
        let mut context = undrawn(&mut settings, SessionStatus::Connected);
        plugin.poll(&mut context);
        assert!(
            plugin.agent.needs_reply,
            "the next request started while the fold was still running"
        );
        assert!(!plugin.agent.busy());
    }

    #[test]
    fn a_single_prompt_chat_compacts_from_raw_tool_output() {
        const SUMMARY: &str = "{\"choices\":[{\"message\":{\"content\":\"Goal: daemon restarts\"}}]}";
        const MODELS: &str = "{\"data\":[{\"id\":\"test-model\"}]}";
        let (base_url, requests) = answering("application/json", SUMMARY, MODELS);
        let mut settings: serde_json::Map<String, Value> = [(
            PROVIDERS_KEY.to_owned(),
            json!([{ "id": "local", "name": "Local", "protocol": "openai",
                     "baseUrl": base_url, "models": ["test-model"] }]),
        )]
        .into_iter()
        .collect();
        let mut plugin = AiAgent::default();
        let ctx = egui::Context::default();
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        plugin.model = "test-model".to_owned();
        assert!(plugin
            .agent
            .push_user("why is the daemon restarting?", UserMeta::default()));
        for step in 0..5 {
            plugin.agent.history.push(ApiMessage::Assistant {
                content: String::new(),
                reasoning_content: None,
                tool_calls: vec![crate::ai_agent::protocol::ApiToolCall {
                    id: format!("c{step}"),
                    name: "read_file".to_owned(),
                    arguments: "{}".to_owned(),
                }],
            });
            plugin.agent.history.push(ApiMessage::Tool {
                tool_call_id: format!("c{step}"),
                content: format!("raw finding {step}"),
            });
            plugin.agent.turns.push(Turn::Tool {
                name: "read_file".to_owned(),
                label: format!("round {step}"),
                output: format!("raw finding {step}"),
                failed: false,
            });
        }

        plugin.compact_now(&settings, "dev");
        assert!(
            plugin.summary.is_some(),
            "a single long prompt could not be compacted"
        );
        let request = requests
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the summariser was called");
        assert!(
            request.contains("why is the daemon restarting?"),
            "the summary lost the prompt: {request}"
        );
        assert!(
            request.contains("raw finding 0"),
            "the summary saw rewritten tool output: {request}"
        );

        for _ in 0..50 {
            frame(&mut plugin, &mut settings, &ctx, Vec::new());
            if !plugin.agent.compacted.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(plugin.agent.compacted, ["Goal: daemon restarts"]);
        assert!(matches!(
            plugin.agent.history.first(),
            Some(ApiMessage::User { content, .. }) if content == "why is the daemon restarting?"
        ));
        assert!(plugin.agent.turns.iter().any(
            |turn| matches!(turn, Turn::Tool { output, .. } if output == "raw finding 0")
        ));
    }

    #[test]
    fn switching_compaction_off_leaves_a_long_chat_alone() {
        const SUMMARY: &str = "{\"choices\":[{\"message\":{\"content\":\"Goal: ship the daemon\"}}]}";
        const MODELS: &str = "{\"data\":[{\"id\":\"test-model\"}]}";
        let (base_url, requests) = answering("application/json", SUMMARY, MODELS);
        let (mut settings, mut plugin) = chat_over_its_window(&base_url, false);
        let ctx = egui::Context::default();
        for _ in 0..5 {
            frame(&mut plugin, &mut settings, &ctx, Vec::new());
        }

        assert!(plugin.agent.compacted.is_empty(), "the chat is kept whole");
        assert_eq!(plugin.agent.history.len(), 10);
        assert!(plugin.summary.is_none(), "nothing was sent to summarise");
        assert!(
            requests.try_recv().is_err(),
            "the provider was not asked for a summary"
        );
    }

    #[test]
    fn the_context_window_comes_from_the_models_own_row() {
        let mut settings = serde_json::Map::new();
        assert_eq!(
            context_window(&settings, "anything"),
            DEFAULT_CONTEXT_WINDOW_TOKENS,
            "a model with no row gets the default window"
        );
        settings.insert(
            SETTING_MODEL_CONTEXTS.to_owned(),
            json!([
                { "model": "claude", "tokens": 200_000 },
                { "model": "llama3.1", "tokens": 8_192 },
                { "model": "no-window", "tokens": 0 }
            ]),
        );
        assert_eq!(context_window(&settings, "claude-sonnet-4-5"), 200_000);
        assert_eq!(context_window(&settings, "llama3.1:8b"), 8_192);
        assert_eq!(
            context_window(&settings, "no-window"),
            DEFAULT_CONTEXT_WINDOW_TOKENS,
            "a row without a window is no row"
        );
        assert_eq!(context_window(&settings, "gpt-4o"), DEFAULT_CONTEXT_WINDOW_TOKENS);
    }

    #[test]
    fn a_message_is_parsed_once_and_only_again_when_its_text_changes() {
        let mut plugin = AiAgent::default();
        plugin.agent.turns.push(Turn::User {
            text: "**bold** prompt".to_owned(),
            meta: UserMeta::default(),
        });
        plugin.parse_transcript(TranscriptSource::Main);
        assert_eq!(plugin.parsed.len(), 1);
        assert!(
            !plugin.parsed[0].blocks.is_empty(),
            "the message was parsed: {:?}",
            plugin.parsed[0].blocks
        );

        // An unchanged message keeps what was parsed, even if that is nonsense.
        plugin.parsed[0].blocks.clear();
        plugin.parse_transcript(TranscriptSource::Main);
        assert!(
            plugin.parsed[0].blocks.is_empty(),
            "an unchanged message is not parsed again"
        );

        // A growing reply is parsed again on the next frame.
        plugin.agent.turns.push(Turn::Assistant {
            text: "one".to_owned(),
            stopped: false,
        });
        plugin.parse_transcript(TranscriptSource::Main);
        assert_eq!(plugin.parsed.len(), 2);
        plugin.agent.turns[1] = Turn::Assistant {
            text: "one two".to_owned(),
            stopped: false,
        };
        plugin.parse_transcript(TranscriptSource::Main);
        assert_eq!(
            plugin.parsed[1].blocks,
            crate::ai_agent::markdown::blocks("one two")
        );
    }

    #[test]
    fn a_settled_chat_is_not_written_to_the_host_again() {
        let mut settings = serde_json::Map::new();
        settings.insert(
            PROVIDERS_KEY.to_owned(),
            json!([{ "id": "ollama", "name": "Ollama", "protocol": "openai",
                     "baseUrl": "http://127.0.0.1:11434/v1", "models": ["llama3.1"] }]),
        );
        let mut plugin = AiAgent::default();
        plugin.agent.turns.push(Turn::User {
            text: "hello".to_owned(),
            meta: crate::ai_agent::agent::UserMeta::default(),
        });
        let ctx = egui::Context::default();
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let written = settings.get(CONVERSATION_KEY).cloned();
        assert!(written.is_some(), "the first frame stores the conversation");

        // Nothing moved, so the value the host holds is left exactly as it is.
        settings.insert(CONVERSATION_KEY.to_owned(), json!("untouched"));
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        assert_eq!(
            settings.get(CONVERSATION_KEY),
            Some(&json!("untouched")),
            "a settled chat was written again"
        );

        // A turn that arrives is written.
        plugin.agent.turns.push(Turn::Assistant {
            text: "hi".to_owned(),
            stopped: false,
        });
        eprintln!(
            "DBG turns={} saved={:?} stamp={} working={}",
            plugin.agent.turns.len(),
            plugin.conversation_saved,
            plugin.conversation_stamp(),
            plugin.working()
        );
        frame(&mut plugin, &mut settings, &ctx, Vec::new());

        assert_ne!(settings.get(CONVERSATION_KEY), Some(&json!("untouched")));
    }

    #[test]
    fn a_reply_that_grows_moves_the_conversation_stamp() {
        let mut plugin = AiAgent::default();
        let settled = plugin.conversation_stamp();
        plugin.agent.turns.push(Turn::Assistant {
            text: "one".to_owned(),
            stopped: false,
        });
        let first = plugin.conversation_stamp();
        assert_ne!(first, settled, "a new turn is a change");
        plugin.agent.turns[0] = Turn::Assistant {
            text: "one two".to_owned(),
            stopped: false,
        };
        let grown = plugin.conversation_stamp();
        assert_ne!(grown, first, "a reply that grows is a change");
        // The same words again are not a change, however often they are read.
        assert_eq!(grown, plugin.conversation_stamp());
    }

    #[test]
    fn a_stored_conversation_comes_back_and_the_title_follows_it() {
        let mut settings = serde_json::Map::new();
        settings.insert(
            PROVIDERS_KEY.to_owned(),
            json!([{ "id": "ollama", "name": "Ollama", "protocol": "openai",
                     "baseUrl": "http://127.0.0.1:11434/v1", "models": ["llama3.1", "qwen3"] }]),
        );
        settings.insert(
            CONVERSATION_KEY.to_owned(),
            json!({
                "version": DATA_VERSION,
                "model": "llama3.1",
                "provider": "ollama",
                "cwd": "/srv/app",
                "turns": [
                    { "role": "user", "text": "how much disk is left" },
                    { "role": "assistant", "text": "about 4 GB" }
                ],
                "history": [
                    { "role": "user", "content": "how much disk is left" },
                    { "role": "assistant", "content": "about 4 GB", "toolCalls": [] }
                ]
            }),
        );
        let mut plugin = AiAgent::default();
        let painted = draw(&mut plugin, &mut settings);
        let texts: Vec<&str> = painted.iter().map(String::as_str).collect();
        assert!(
            texts.contains(&"llama3.1"),
            "the model dropdown does not show the stored model: {texts:?}"
        );
        assert!(
            texts.contains(&"how much disk is left"),
            "stored question missing: {texts:?}"
        );
        assert_eq!(plugin.model, "llama3.1");
        assert_eq!(plugin.agent.cwd, "/srv/app");
        assert_eq!(plugin.agent.history.len(), 2);
        assert_eq!(plugin.view, ChatView::Chat, "a stored chat reopens in its transcript");
    }

    #[test]
    fn the_footer_picks_the_provider_and_one_of_its_models() {
        let mut settings = serde_json::Map::new();
        settings.insert(
            PROVIDERS_KEY.to_owned(),
            json!([
                { "id": "one", "name": "First", "protocol": "openai",
                  "baseUrl": "https://one/v1", "models": ["a", "b"] },
                { "id": "two", "name": "Second", "protocol": "anthropic",
                  "baseUrl": "https://two", "models": ["c"] }
            ]),
        );
        let mut plugin = AiAgent::default();
        let painted = draw(&mut plugin, &mut settings);
        let texts: Vec<&str> = painted.iter().map(String::as_str).collect();
        // First provider and its first model are what a new conversation starts on.
        assert!(
            texts.contains(&"First"),
            "provider dropdown missing: {texts:?}"
        );
        assert!(texts.contains(&"a"), "model dropdown missing: {texts:?}");
        assert_eq!(plugin.provider, 0);
        assert_eq!(plugin.model, "a");
    }

    #[test]
    fn finished_command_output_is_collapsed_by_default() {
        let mut plugin = AiAgent::default();
        plugin.agent.turns.push(Turn::Tool {
            name: "run_command".to_owned(),
            label: "$ uptime".to_owned(),
            output: "up 3 days".to_owned(),
            failed: false,
        });
        let mut settings = serde_json::Map::new();
        let painted = draw(&mut plugin, &mut settings);
        let texts: Vec<&str> = painted.iter().map(String::as_str).collect();
        assert!(texts.contains(&"$ uptime"), "label missing: {texts:?}");
        assert!(texts.contains(&"SSH"), "request type missing: {texts:?}");
        assert!(!texts.contains(&"up 3 days"), "output is not collapsed: {texts:?}");
        assert!(texts.contains(&COPY_GLYPH), "a command cannot be copied: {texts:?}");
    }

    #[test]
    fn only_shell_cards_offer_a_copy_button() {
        for (name, copies) in [
            ("web_fetch", false),
            ("remote_fs_read_file", false),
            (super::super::protocol::TOOL_RUN_SUDO, true),
            (super::super::protocol::TOOL_LOCAL_RUN, true),
        ] {
            // A fresh map each time: the pane keeps the transcript in the settings.
            let mut settings = serde_json::Map::new();
            let mut plugin = AiAgent::default();
            plugin.agent.turns.push(Turn::Tool {
                name: name.to_owned(),
                label: name.to_owned(),
                output: "some output".to_owned(),
                failed: false,
            });
            let painted = draw(&mut plugin, &mut settings);
            let has_button = painted.iter().any(|text| text == COPY_GLYPH);
            assert_eq!(has_button, copies, "{name}: {painted:?}");
        }
    }

    #[test]
    fn clicking_the_header_button_copies_the_command() {
        let mut plugin = AiAgent::default();
        plugin.agent.turns.push(Turn::Tool {
            name: super::super::protocol::TOOL_RUN_COMMAND.to_owned(),
            label: "$ uptime".to_owned(),
            output: "up 3 days".to_owned(),
            failed: false,
        });
        let mut settings = serde_json::Map::new();
        let ctx = egui::Context::default();
        // The transcript settles on its scroll position before the button has a rect.
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let button = rows
            .iter()
            .find(|(_, _, text)| text == COPY_GLYPH)
            .cloned()
            .unwrap_or_else(|| panic!("no copy button on the card: {rows:?}"));
        let pos = egui::Pos2::new(button.1 as f32 + 4.0, button.0 as f32 + 4.0);
        let (_, commands) = frame_commands(
            &mut plugin,
            &mut settings,
            &ctx,
            click_events(pos),
            WIDE_PANE,
        );

        assert!(
            commands
                .iter()
                .any(|command| matches!(command, egui::OutputCommand::CopyText(text)
                    if text == "uptime")),
            "the command was not copied: {commands:?}"
        );
        // The confirmation is painted from the next frame on.
        let (after, _) = frame_commands(&mut plugin, &mut settings, &ctx, Vec::new(), WIDE_PANE);
        assert!(
            after.iter().any(|(_, _, text)| text == COPIED_GLYPH),
            "the button did not confirm: {after:?}"
        );
    }

    #[test]
    fn the_output_has_its_own_copy_button_on_the_next_row() {
        /// Painted text with its position, and what a copy button asked for.
        type CardFrame = (Vec<(i32, i32, String)>, Option<(CopyTarget, String)>);
        let ctx = egui::Context::default();
        let palette = Palette::dark();
        let card_id = std::cell::Cell::new(None);
        let time = std::cell::Cell::new(0.0_f64);
        let draw = |events: Vec<egui::Event>| -> CardFrame {
            let now = time.get() + 0.1;
            time.set(now);
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::Vec2::new(WIDE_PANE, 240.0),
                )),
                time: Some(now),
                events,
                ..Default::default()
            };
            let mut reply = None;
            let mut output = ctx.run_ui(input, |ui| {
                card_id.set(Some(ui.make_persistent_id(("ai-command-output", 7))));
                reply = Some(tool_card(
                    ui,
                    &palette,
                    super::super::protocol::TOOL_RUN_COMMAND,
                    "$ uptime",
                    "up 3 days",
                    ToolCardState {
                        failed: false,
                        running: false,
                        turn_index: 7,
                        copied: None,
                        spawned: None,
                    },
                ));
            });
            let mut rows: Vec<_> = std::mem::take(&mut output.shapes)
                .into_iter()
                .filter_map(|clipped| match clipped.shape {
                    egui::Shape::Text(text) => Some((
                        text.pos.y as i32,
                        text.pos.x as i32,
                        text.galley.text().to_owned(),
                    )),
                    _ => None,
                })
                .collect();
            output.drop_without_applying_deltas();
            rows.sort();
            (rows, reply.and_then(|reply| reply.copy))
        };
        draw(Vec::new());
        // The card starts folded to its header: open it before looking for the output row.
        let mut state = egui::collapsing_header::CollapsingState::load_with_default_open(
            &ctx,
            card_id.get().expect("the card's collapsing id"),
            false,
        );
        state.set_open(true);
        state.store(&ctx);
        // The body slides open: let the animation finish before clicking into it.
        draw(Vec::new());
        let (rows, _) = draw(Vec::new());
        let buttons: Vec<_> = rows
            .iter()
            .filter(|(_, _, text)| text == COPY_GLYPH)
            .cloned()
            .collect();
        assert_eq!(
            buttons.len(),
            2,
            "the card needs a command and an output button: {rows:?}"
        );
        let output_text = rows
            .iter()
            .find(|(_, _, text)| text == "up 3 days")
            .cloned()
            .expect("the output text");
        let output_button = &buttons[1];
        assert!(
            (output_button.0 - output_text.0).abs() <= 8,
            "the output button is not level with the first output line: {rows:?}"
        );

        let (_, copied) = draw(click_events(egui::Pos2::new(
            output_button.1 as f32 + 4.0,
            output_button.0 as f32 + 4.0,
        )));
        assert_eq!(
            copied,
            Some((CopyTarget::Output, "up 3 days".to_owned())),
            "the output button did not copy the output"
        );
    }

    #[test]
    fn a_shell_card_copies_the_command_without_its_prompt() {
        assert_eq!(super::command_text("$ uptime"), "uptime");
        assert_eq!(super::command_text("$ sudo apt update"), "sudo apt update");
        assert_eq!(super::command_text("local $ ls -la"), "ls -la");
        // A command that happens to start with the Local marker keeps it.
        assert_eq!(super::command_text("$ local echo hi"), "local echo hi");
    }

    #[test]
    fn the_permission_card_offers_a_session_wide_allow() {
        let mut plugin = AiAgent::default();
        plugin.agent.phase = Some(Phase::Allowing {
            call: super::super::protocol::ApiToolCall {
                id: "c1".to_owned(),
                name: super::super::protocol::TOOL_TERMINAL_WRITE.to_owned(),
                arguments: r#"{"text":"ls"}"#.to_owned(),
            },
            label: "terminal_write".to_owned(),
            turn: 0,
            reason: "test".to_owned(),
        });
        let mut settings = serde_json::Map::new();
        let painted = draw(&mut plugin, &mut settings);
        let texts: Vec<&str> = painted.iter().map(String::as_str).collect();
        assert!(texts.contains(&"Approve action?"), "card missing: {texts:?}");
        assert!(
            texts.contains(&"Allow all this session"),
            "no session-wide allow: {texts:?}"
        );
    }

    #[test]
    fn the_settings_say_which_hosts_may_be_reached() {
        let mut plugin = AiAgent::default();
        let mut settings = serde_json::Map::new();
        settings.insert(
            "agentReachAllow".to_owned(),
            serde_json::json!(["db-1"]),
        );
        settings.insert(
            "agentReachDeny".to_owned(),
            serde_json::json!(["web-1"]),
        );
        draw(&mut plugin, &mut settings);
        assert_eq!(plugin.agent.reach_allow, ["db-1"]);
        assert_eq!(plugin.agent.reach_deny, ["web-1"]);
    }

    /// A frame's context for a pane that is not drawn: no Ui, no session.
    fn undrawn<'a>(
        settings: &'a mut serde_json::Map<String, Value>,
        status: SessionStatus,
    ) -> PluginContext<'a> {
        PluginContext {
            palette: Palette::dark(),
            host_label: "dev".to_owned(),
            environment: "a test shell".to_owned(),
            status,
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
    fn a_chat_in_a_background_tab_keeps_working() {
        let (mut plugin, worker) = busy_pane();
        let mut settings = serde_json::Map::new();
        assert!(plugin.ticking(), "a run in flight asks for no frames");
        let mut context = undrawn(&mut settings, SessionStatus::Connected);
        plugin.poll(&mut context);
        assert!(
            context.repaint_after.is_some(),
            "the host is not asked to draw the pane again"
        );

        // The model answers while the tab is in the background, and the next poll takes it
        // in without a frame ever being drawn.
        worker
            .send(crate::ai_agent::StreamEvent::Done(
                super::super::protocol::Completion {
                    text: "all done".to_owned(),
                    ..super::super::protocol::Completion::default()
                },
            ))
            .expect("send");
        plugin.poll(&mut context);
        assert!(
            matches!(
                plugin.agent.turns.last(),
                Some(Turn::Assistant { text, .. }) if text == "all done"
            ),
            "{:?}",
            plugin.agent.turns.last()
        );
        // The run is over and nothing is waiting, so the pane stops asking for frames.
        assert!(!plugin.ticking());
        assert!(plugin.agent.phase.is_none(), "the run did not settle");
    }

    #[test]
    fn a_chat_waiting_for_an_answer_does_not_spin() {
        let mut plugin = AiAgent::default();
        plugin.agent.phase = Some(Phase::Approving {
            call: super::super::protocol::ApiToolCall {
                id: "c1".to_owned(),
                name: super::super::protocol::TOOL_RUN_COMMAND.to_owned(),
                arguments: r#"{"command":"systemctl restart nginx"}"#.to_owned(),
            },
            command: "systemctl restart nginx".to_owned(),
            scopes: super::super::rules::approval_scopes("systemctl restart nginx"),
            reason: "test".to_owned(),
        });
        assert!(
            !plugin.ticking(),
            "a card waiting for the user keeps the window repainting"
        );
        let mut settings = serde_json::Map::new();
        let mut context = undrawn(&mut settings, SessionStatus::Connected);
        plugin.poll(&mut context);
        assert!(
            context.repaint_after.is_none(),
            "an unanswered card asks for frames every frame"
        );
    }

    #[test]
    fn a_chat_waiting_on_a_lost_session_is_answered() {
        let mut plugin = AiAgent::default();
        plugin.agent.phase = Some(Phase::Running {
            call: super::super::protocol::ApiToolCall {
                id: "c1".to_owned(),
                name: super::super::protocol::TOOL_REMOTE_READ.to_owned(),
                arguments: r#"{"path":"/etc/hosts"}"#.to_owned(),
            },
            turn: 0,
            waiting: Waiting::Read {
                path: "/etc/hosts".to_owned(),
                max: 4_000,
                then: super::super::agent::ReadThen::Return,
            },
        });
        plugin.agent.turns.push(Turn::Tool {
            name: super::super::protocol::TOOL_REMOTE_READ.to_owned(),
            label: "read /etc/hosts".to_owned(),
            output: String::new(),
            failed: false,
        });
        let mut settings = serde_json::Map::new();
        // The tab drops while the pane sits in the background: the read can never answer.
        let mut context = undrawn(&mut settings, SessionStatus::Disconnected);
        plugin.poll(&mut context);
        assert!(plugin.agent.phase.is_none(), "the lost read is still running");
        assert!(
            matches!(
                plugin.agent.turns.last(),
                Some(Turn::Tool { output, failed: true, .. })
                    if output == super::super::agent::SESSION_CLOSED
            ),
            "{:?}",
            plugin.agent.turns.last()
        );
    }

    #[test]
    fn an_idle_chat_does_not_ask_to_be_polled() {
        let mut plugin = AiAgent::default();
        let mut settings = serde_json::Map::new();
        assert!(!plugin.ticking());
        let mut context = undrawn(&mut settings, SessionStatus::Connected);
        plugin.poll(&mut context);
        assert!(
            context.repaint_after.is_none(),
            "an idle pane asks for frames every frame"
        );
    }

    #[test]
    fn a_script_card_names_the_tools_its_calls_used() {
        use super::super::protocol::{TOOL_RUN_COMMAND, TOOL_RUN_SUDO};
        let ctx = egui::Context::default();
        let palette = Palette::dark();
        let call = |name: &str| super::super::agent::ScriptRow {
            name: name.to_owned(),
            label: name.to_owned(),
            output: "ok".to_owned(),
            failed: false,
        };
        // Each painted text with how far right it reaches, so a pill cannot be cropped.
        let painted = |calls: Vec<super::super::agent::ScriptRow>, width: f32| -> Vec<(String, f32)> {
            let mut plugin = AiAgent::default();
            plugin.agent.turns.push(Turn::Script {
                code: "return 1;".to_owned(),
                calls,
                result: Some("1".to_owned()),
                failed: false,
                console: String::new(),
            });
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::Vec2::new(width, 400.0),
                )),
                ..Default::default()
            };
            let mut session: Option<&mut dyn crate::plugin::SessionAccess> = None;
            let mut texts = Vec::new();
            let mut output = ctx.run_ui(input, |ui| {
                plugin.transcript(
                    ui,
                    &palette,
                    to_color32(palette.text_muted),
                    &mut session,
                    TranscriptSource::Main,
                );
            });
            for clipped in std::mem::take(&mut output.shapes) {
                if let egui::Shape::Text(text) = clipped.shape {
                    let right = text.pos.x + text.galley.size().x;
                    texts.push((text.galley.text().to_owned(), right));
                }
            }
            output.drop_without_applying_deltas();
            texts
        };
        let texts = painted(
            vec![
                call(TOOL_RUN_COMMAND),
                call("remote_fs_read_file"),
                call("dev_view_file"),
                call(TOOL_RUN_SUDO),
            ],
            WIDE_PANE,
        );
        assert!(texts.iter().any(|(text, _)| text == "SCRIPT"), "{texts:?}");
        assert!(texts.iter().any(|(text, _)| text == "4 calls"), "{texts:?}");
        // One tag per badge, in the order the calls first earned them: the two file tools
        // share one, so the card does not repeat it.
        assert_eq!(
            texts
                .iter()
                .filter(|(text, _)| ["SSH", "REMOTE FILESYSTEM", "ROOT"].contains(&text.as_str()))
                .map(|(text, _)| text.as_str())
                .collect::<Vec<_>>(),
            ["SSH", "REMOTE FILESYSTEM", "ROOT"],
            "{texts:?}"
        );
        // More tags than the header holds are counted rather than dropped, and the ones left
        // stay inside the card.
        let wider = vec![
            call(TOOL_RUN_COMMAND),
            call("remote_fs_read_file"),
            call(TOOL_RUN_SUDO),
            call("web_search"),
            call("get_current_time"),
        ];
        let texts = painted(wider.clone(), WIDE_PANE);
        assert!(texts.iter().any(|(text, _)| text == "+2"), "{texts:?}");
        assert!(!texts.iter().any(|(text, _)| text == "SEARCH"), "{texts:?}");
        let last = texts
            .iter()
            .find(|(text, _)| text == "ROOT")
            .expect("the last tag is missing");
        assert!(last.1 <= WIDE_PANE, "the last tag is cropped: {last:?}");
        // A card with no room for them keeps its count rather than cropping a pill.
        let texts = painted(wider, NARROW_PANE);
        assert!(texts.iter().any(|(text, _)| text == "5 calls"), "{texts:?}");
        assert!(!texts.iter().any(|(text, _)| text == "SSH"), "{texts:?}");
    }

    #[test]
    fn a_running_tool_says_what_it_is_doing() {
        let ctx = egui::Context::default();
        let palette = Palette::dark();
        let mut plugin = AiAgent::default();
        plugin.agent.turns.push(Turn::Tool {
            name: super::super::protocol::TOOL_RUN_COMMAND.to_owned(),
            label: "$ sleep 100".to_owned(),
            output: String::new(),
            failed: false,
        });
        // Drawn straight, so nothing polls the call away: only the line is under test.
        let painted = |plugin: &mut AiAgent| -> Vec<String> {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::Vec2::new(WIDE_PANE, 400.0),
                )),
                ..Default::default()
            };
            let mut session: Option<&mut dyn crate::plugin::SessionAccess> = None;
            let mut texts = Vec::new();
            let mut output = ctx.run_ui(input, |ui| {
                plugin.transcript(
                    ui,
                    &palette,
                    to_color32(palette.text_muted),
                    &mut session,
                    TranscriptSource::Main,
                );
            });
            for clipped in std::mem::take(&mut output.shapes) {
                if let egui::Shape::Text(text) = clipped.shape {
                    texts.push(text.galley.text().to_owned());
                }
            }
            output.drop_without_applying_deltas();
            texts
        };
        plugin.agent.phase = Some(Phase::Running {
            call: super::super::protocol::ApiToolCall {
                id: "c1".to_owned(),
                name: super::super::protocol::TOOL_RUN_COMMAND.to_owned(),
                arguments: r#"{"command":"sleep 100"}"#.to_owned(),
            },
            turn: 0,
            waiting: Waiting::Command {
                key: "c1".to_owned(),
                then: super::super::agent::CommandThen::Return,
                host: None,
                sudo: None,
                git: None,
            },
        });
        let texts = painted(&mut plugin);
        assert!(
            texts.iter().any(|text| text.starts_with("Running the command")),
            "a running tool says nothing: {texts:?}"
        );
        // Once the call is answered the line goes, as the model's wait does.
        plugin.agent.phase = None;
        let texts = painted(&mut plugin);
        assert!(
            !texts.iter().any(|text| text.starts_with("Running the command")),
            "the line outlived the tool: {texts:?}"
        );
    }

    #[test]
    fn the_host_card_names_the_host_and_offers_its_answers() {
        let mut plugin = AiAgent::default();
        let remote: std::rc::Rc<std::cell::RefCell<dyn crate::plugin::RemoteHosts>> =
            std::rc::Rc::new(std::cell::RefCell::new(SavedHosts(vec![RemoteHost {
                id: "db-1".to_owned(),
                name: "db-1".to_owned(),
                address: "deploy@10.0.0.4:22".to_owned(),
                tags: Vec::new(),
                problem: None,
            }])));
        plugin.agent.phase = Some(Phase::Connect {
            host: "db-1".to_owned(),
            call: super::super::protocol::ApiToolCall {
                id: "c1".to_owned(),
                name: super::super::protocol::TOOL_RUN_COMMAND.to_owned(),
                arguments: r#"{"command":"hostname","host":"db-1"}"#.to_owned(),
            },
            turn: 0,
        });
        let mut settings = serde_json::Map::new();
        let painted = draw_with(&mut plugin, &mut settings, &EMPTY_SECRETS, Some(remote));
        let texts: Vec<&str> = painted.iter().map(String::as_str).collect();
        assert!(
            texts.contains(&"Connect to another host?"),
            "card missing: {texts:?}"
        );
        assert!(
            texts.contains(&"db-1 (deploy@10.0.0.4:22)"),
            "the host is not named: {texts:?}"
        );
        assert!(
            texts.contains(&"Always allow this host"),
            "no remembered answer: {texts:?}"
        );
        assert!(texts.contains(&"Allow"), "allow missing: {texts:?}");
        assert!(texts.contains(&"Deny"), "deny missing: {texts:?}");
    }

    #[test]
    fn the_approval_card_names_the_command_and_offers_scopes() {
        let mut plugin = AiAgent::default();
        plugin.agent.phase = Some(Phase::Approving {
            call: super::super::protocol::ApiToolCall {
                id: "c1".to_owned(),
                name: "run_command".to_owned(),
                arguments: r#"{"command":"systemctl restart nginx"}"#.to_owned(),
            },
            command: "systemctl restart nginx".to_owned(),
            scopes: super::super::rules::approval_scopes("systemctl restart nginx"),
            reason: "test".to_owned(),
        });
        let mut settings = serde_json::Map::new();
        let painted = draw(&mut plugin, &mut settings);
        let texts: Vec<&str> = painted.iter().map(String::as_str).collect();
        assert!(
            texts.contains(&"Run this command?"),
            "card missing: {texts:?}"
        );
        assert!(
            texts.contains(&"systemctl restart nginx"),
            "command missing: {texts:?}"
        );
        assert!(texts.contains(&"Allow"), "allow missing: {texts:?}");
        assert!(texts.contains(&"Deny"), "deny missing: {texts:?}");
        assert!(
            texts.contains(&"Allow all this session"),
            "allow-all missing: {texts:?}"
        );
    }

    #[test]
    fn permission_actions_keep_the_remembered_choices_on_their_own_line() {
        let mut plugin = AiAgent::default();
        plugin.agent.phase = Some(Phase::Allowing {
            call: super::super::protocol::ApiToolCall {
                id: "permission-row".to_owned(),
                name: super::super::protocol::TOOL_TERMINAL_WRITE.to_owned(),
                arguments: r#"{"text":"ls"}"#.to_owned(),
            },
            label: "terminal_write".to_owned(),
            turn: 0,
            reason: "test".to_owned(),
        });
        let mut settings = serde_json::Map::new();
        let ctx = egui::Context::default();
        let permission_rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        assert_actions_share_row(&permission_rows, &["Approve once", "Deny once"]);
        assert_actions_share_row(&permission_rows, &["Always allow", "Always deny"]);
        let once = row_y(&permission_rows, "Approve once");
        let always = row_y(&permission_rows, "Always allow");
        let session = row_y(&permission_rows, "Allow all this session");
        assert!(always > once, "the remembered choices are below the once ones");
        assert!(
            session > always,
            "the session-wide allow is on its own line: {permission_rows:?}"
        );

        plugin.agent.phase = Some(Phase::Approving {
            call: super::super::protocol::ApiToolCall {
                id: "approval-row".to_owned(),
                name: super::super::protocol::TOOL_RUN_COMMAND.to_owned(),
                arguments: r#"{"command":"systemctl restart nginx"}"#.to_owned(),
            },
            command: "systemctl restart nginx".to_owned(),
            scopes: super::super::rules::approval_scopes("systemctl restart nginx"),
            reason: "test".to_owned(),
        });
        let approval_rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        assert_actions_share_row(&approval_rows, &["Allow", "Deny"]);
        assert_eq!(row_y(&approval_rows, "Allow"), row_y(&approval_rows, "Deny"));
        assert!(
            row_y(&approval_rows, "Allow all this session") > row_y(&approval_rows, "Allow"),
            "the session-wide allow is on its own line: {approval_rows:?}"
        );
        assert_actions_stack_below(&approval_rows, &["Allow", "Deny", "Allow all this session"]);
    }

    /// The y of the painted `label`.
    fn row_y(rows: &[(i32, i32, String)], label: &str) -> i32 {
        rows.iter()
            .find(|(_, _, text)| text == label)
            .unwrap_or_else(|| panic!("{label} missing from {rows:?}"))
            .0
    }

    fn assert_actions_share_row(rows: &[(i32, i32, String)], labels: &[&str]) {
        let positions: Vec<i32> = labels
            .iter()
            .map(|label| {
                rows.iter()
                    .find(|(_, _, text)| text == label)
                    .unwrap_or_else(|| panic!("{label} missing from {rows:?}"))
                    .0
            })
            .collect();
        let top = *positions.iter().min().expect("at least one action");
        let bottom = *positions.iter().max().expect("at least one action");
        assert!(bottom - top <= 3, "actions span multiple rows: {rows:?}");
    }

    fn assert_actions_stack_below(rows: &[(i32, i32, String)], row_labels: &[&str]) {
        let row_bottom = row_labels
            .iter()
            .filter_map(|label| rows.iter().find(|(_, _, text)| text == label))
            .map(|(y, _, _)| *y)
            .max()
            .expect("at least one row action");
        let stacked: Vec<_> = rows
            .iter()
            .filter(|(_, _, text)| text.starts_with("Always allow"))
            .collect();
        assert!(!stacked.is_empty(), "no scope actions: {rows:?}");
        assert!(
            stacked.iter().all(|(y, _, _)| *y > row_bottom),
            "scope actions are not below the main row: {rows:?}"
        );
        assert!(
            stacked.windows(2).all(|pair| pair[0].0 < pair[1].0),
            "scope actions are not vertically stacked: {rows:?}"
        );
    }

    #[test]
    fn a_prompt_card_stays_a_bounded_popup() {
        // A model can ask to run a whole script. The card must stay a card: it is drawn on
        // its own background above the composer, and the command is capped instead of
        // pushing the conversation and the send button out of the pane.
        let mut plugin = AiAgent::default();
        let script = format!("cd ~/app && python3 - <<'PY'\n{}\nPY", "print(1)\n".repeat(120));
        let scopes = super::super::rules::approval_scopes(&script);
        plugin.agent.phase = Some(Phase::Approving {
            call: super::super::protocol::ApiToolCall {
                id: "c1".to_owned(),
                name: "run_command".to_owned(),
                arguments: json!({ "command": script }).to_string(),
            },
            command: script.clone(),
            scopes: scopes.clone(),
            reason: "test".to_owned(),
        });
        let mut settings = serde_json::Map::new();
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::Vec2::new(WIDE_PANE, 760.0),
            )),
            ..Default::default()
        };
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
        let mut texts = Vec::new();
        let mut cards = Vec::new();
        let mut request_viewport = None;
        let mut request_position = None;
        let mut request_title_position = None;
        // The bottom panel settles its height over a few frames.
        for _ in 0..4 {
            let mut output = ctx.run_ui(input.clone(), |ui| plugin.show(ui, &mut context));
            texts.clear();
            cards.clear();
            request_viewport = None;
            request_position = None;
            request_title_position = None;
            for clipped in std::mem::take(&mut output.shapes) {
                let clip_rect = clipped.clip_rect;
                match clipped.shape {
                    egui::Shape::Text(text) => {
                        let label = text.galley.text().to_owned();
                        if label == "Run this command?" {
                            request_title_position = Some(text.pos);
                        }
                        if label.starts_with("cd ~/app") {
                            request_viewport = Some(clip_rect);
                            request_position = Some(text.pos);
                        }
                        texts.push((text.pos, label));
                    }
                    egui::Shape::Rect(rect)
                        if rect.fill == to_color32(Palette::dark().bg_panel_2) =>
                    {
                        cards.push(rect.rect);
                    }
                    _ => {}
                }
            }
            output.drop_without_applying_deltas();
        }

        let title = texts
            .iter()
            .find(|(_, text)| text == "Run this command?")
            .map(|(pos, _)| *pos)
            .expect("the approval card is drawn");
        let card = cards
            .iter()
            .find(|card| card.contains(title))
            .copied()
            .expect("the card has no background of its own");

        // The composer is still on screen, well under the 760-point pane.
        let stop = texts
            .iter()
            .find(|(_, text)| text == "Stop")
            .map(|(pos, _)| *pos)
            .expect("the stop button is drawn");
        assert!(stop.y < 760.0, "the card pushed the composer away");
        // The card itself stays a card, not a whole screen of script.
        for card in &cards {
            assert!(card.height() < 760.0 / 2.0, "the card grew to {card:?}");
        }
        assert!(
            card.height() <= PROMPT_CARD_MAX_HEIGHT,
            "the card grew past its cap: {card:?}"
        );

        // The command scrolls vertically; the single-row action strip scrolls horizontally.
        let button = |label: &str| {
            texts
                .iter()
                .find(|(_, text)| text == label)
                .map(|(pos, _)| *pos)
                .unwrap_or_else(|| panic!("{label} was scrolled out of the card"))
        };
        let allow = button("Allow");
        let deny = button("Deny");
        let allow_session = button("Allow all this session");
        let always_allow: Vec<_> = texts
            .iter()
            .filter(|(_, text)| text.starts_with("Always allow"))
            .collect();
        assert_eq!(
            always_allow.len(),
            scopes.len(),
            "not all approval scopes are visible: {texts:?}"
        );
        let request_viewport = request_viewport.expect("the request has a scroll viewport");
        assert!(
            card.contains(request_viewport.min) && card.contains(request_viewport.max),
            "the request viewport left the card: {request_viewport:?} in {card:?}"
        );
        let request_position = request_position.expect("the request is drawn");
        let request_title_position =
            request_title_position.expect("the request title is drawn");
        assert!(
            request_title_position.y >= request_viewport.top()
                && request_title_position.y
                    <= request_viewport.top() + PROMPT_SCROLL_TOP_TOLERANCE,
            "request title is not at the top of its viewport: {request_title_position:?} in {request_viewport:?}"
        );
        assert!(
            request_position.y > request_title_position.y,
            "request title must precede the command: {request_title_position:?}, {request_position:?}"
        );
        let action_positions: Vec<_> = std::iter::once(&allow)
            .chain(std::iter::once(&deny))
            .chain(std::iter::once(&allow_session))
            .chain(always_allow.iter().map(|(position, _)| position))
            .collect();
        for position in action_positions {
            assert!(
                position.y >= card.top() && position.y <= card.bottom(),
                "a control left the card: {position:?} in {card:?}"
            );
        }
    }

    #[test]
    fn the_question_card_asks_and_takes_an_answer() {
        let mut plugin = AiAgent::default();
        plugin.agent.phase = Some(Phase::Asking {
            call: super::super::protocol::ApiToolCall {
                id: "c1".to_owned(),
                name: "ask_user".to_owned(),
                arguments: r#"{"text":"Which file?"}"#.to_owned(),
            },
            questions: vec![super::super::agent::AgentQuestion {
                text: "Which file?".to_owned(),
                options: Vec::new(),
            }],
        });
        let mut settings = serde_json::Map::new();
        let painted = draw(&mut plugin, &mut settings);
        let texts: Vec<&str> = painted.iter().map(String::as_str).collect();
        assert!(
            texts.contains(&"Which file?"),
            "question missing: {texts:?}"
        );
        assert!(
            texts.contains(&"Your answer…"),
            "answer box missing: {texts:?}"
        );
        assert!(texts.contains(&"Answer"), "answer button missing: {texts:?}");
    }

    #[test]
    fn a_question_card_preserves_composer_focus() {
        let mut plugin = AiAgent::default();
        let mut settings = serde_json::Map::new();
        let ctx = egui::Context::default();
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let (y, x, _) = rows
            .iter()
            .find(|(_, _, text)| text == "Ask the agent…")
            .expect("composer placeholder");
        let position = egui::Pos2::new(*x as f32 + 5.0, *y as f32 + 5.0);
        frame(
            &mut plugin,
            &mut settings,
            &ctx,
            vec![
                egui::Event::PointerMoved(position),
                egui::Event::PointerButton {
                    pos: position,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: Default::default(),
                },
                egui::Event::PointerButton {
                    pos: position,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: Default::default(),
                },
            ],
        );
        let composer_focus = ctx.memory(|memory| memory.focused());
        assert!(composer_focus.is_some(), "the composer did not gain focus");

        plugin.agent.phase = Some(Phase::Asking {
            call: super::super::protocol::ApiToolCall {
                id: "focus-test".to_owned(),
                name: "ask_user".to_owned(),
                arguments: r#"{"text":"Which file?"}"#.to_owned(),
            },
            questions: vec![super::super::agent::AgentQuestion {
                text: "Which file?".to_owned(),
                options: Vec::new(),
            }],
        });
        frame(&mut plugin, &mut settings, &ctx, Vec::new());

        assert_eq!(ctx.memory(|memory| memory.focused()), composer_focus);
    }

    #[test]
    fn a_single_line_question_card_stays_snug() {
        // The card is capped, not padded: a question with no options must not open a
        // popup half a pane tall with empty space under it.
        let mut plugin = AiAgent::default();
        plugin.agent.phase = Some(Phase::Asking {
            call: super::super::protocol::ApiToolCall {
                id: "c1".to_owned(),
                name: "ask_user".to_owned(),
                arguments: r#"{"text":"Which file?"}"#.to_owned(),
            },
            questions: vec![super::super::agent::AgentQuestion {
                text: "Which file?".to_owned(),
                options: Vec::new(),
            }],
        });
        let mut settings = serde_json::Map::new();
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::Vec2::new(WIDE_PANE, 760.0),
            )),
            ..Default::default()
        };
        let mut title = None;
        let mut cards = Vec::new();
        // The bottom panel settles its height over a few frames.
        for _ in 0..4 {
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
            let mut output = ctx.run_ui(input.clone(), |ui| plugin.show(ui, &mut context));
            title = None;
            cards.clear();
            for clipped in std::mem::take(&mut output.shapes) {
                match clipped.shape {
                    egui::Shape::Text(text) if text.galley.text() == "Which file?" => {
                        title = Some(text.pos);
                    }
                    egui::Shape::Rect(rect)
                        if rect.fill == to_color32(Palette::dark().bg_panel_2) =>
                    {
                        cards.push(rect.rect);
                    }
                    _ => {}
                }
            }
            output.drop_without_applying_deltas();
        }

        let title = title.expect("the question card is drawn");
        let card = *cards
            .iter()
            .find(|card| card.contains(title))
            .expect("the card has no background of its own");
        assert!(
            card.height() < PROMPT_CARD_MIN_HEIGHT,
            "the card padded itself out to {card:?}"
        );
    }

    /// The painted row whose text is `text`.
    fn row_of(rows: &[(i32, i32, String)], text: &str) -> (i32, i32, String) {
        rows.iter()
            .find(|(_, _, painted)| painted == text)
            .unwrap_or_else(|| panic!("{text} is not painted: {rows:?}"))
            .clone()
    }

    /// A bare key press.
    fn key(key: egui::Key) -> Vec<egui::Event> {
        vec![egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }]
    }

    /// A pane holding two prompts, each with its reply.
    fn two_prompts() -> AiAgent {
        let mut plugin = AiAgent::default();
        for (prompt, reply) in [("first prompt", "a reply"), ("second prompt", "another reply")] {
            plugin.agent.turns.push(Turn::User {
                text: prompt.to_owned(),
                meta: UserMeta::default(),
            });
            plugin.agent.turns.push(Turn::Assistant {
                text: reply.to_owned(),
                stopped: false,
            });
        }
        plugin
    }

    #[test]
    fn clicking_a_prompt_opens_it_for_editing() {
        let mut plugin = two_prompts();
        let mut settings = serde_json::Map::new();
        let ctx = egui::Context::default();
        // The bottom panel and the scroll area settle over the first frames.
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());

        frame(&mut plugin, &mut settings, &ctx, click(row_of(&rows, "second prompt")));
        assert_eq!(plugin.editing.as_ref().map(|edit| edit.index), Some(2));

        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let texts: Vec<&str> = rows.iter().map(|(_, _, text)| text.as_str()).collect();
        assert!(
            texts.contains(&EDITOR_HINT),
            "the editor says which keys it answers to: {texts:?}"
        );
        assert!(
            texts.contains(&"second prompt"),
            "the prompt is in the field: {texts:?}"
        );

        // Escape puts the message back as it was.
        frame(&mut plugin, &mut settings, &ctx, key(egui::Key::Escape));
        assert!(plugin.editing.is_none());
        assert_eq!(plugin.agent.turns.len(), 4);
    }

    #[test]
    fn sending_an_edited_prompt_restarts_the_chat_from_it() {
        const CHAT: &str = "data: {\"choices\":[{\"delta\":{\"content\":\"new reply\"}}]}\n\n\
                            data: [DONE]\n\n";
        const MODELS: &str = "{\"data\":[{\"id\":\"test-model\"}]}";
        let (base_url, requests) = provider(CHAT, MODELS);
        let mut settings = local_provider();
        settings[PROVIDERS_KEY][0]["baseUrl"] = json!(base_url);
        let mut plugin = two_prompts();
        plugin.agent.history = vec![
            ApiMessage::User {
                content: "first prompt".to_owned(),
                images: Vec::new(),
            },
            ApiMessage::User {
                content: "verification note".to_owned(),
                images: Vec::new(),
            },
            ApiMessage::User {
                content: "second prompt".to_owned(),
                images: Vec::new(),
            },
            ApiMessage::Assistant {
                content: "another reply".to_owned(),
                reasoning_content: None,
                tool_calls: Vec::new(),
            },
        ];
        let (summary_sender, summary_events) = std::sync::mpsc::channel();
        plugin.summary = Some((
            SummaryMode::Compact,
            CompactSpan { start: 0, end: 1 },
            summary_events,
        ));
        plugin.compact_auto = true;
        let ctx = egui::Context::default();
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        frame(&mut plugin, &mut settings, &ctx, click(row_of(&rows, "second prompt")));
        assert!(plugin.summary.is_none(), "editing cancels the stale summary");
        assert!(!plugin.compact_auto, "the cancelled automatic fold is cleared");
        let edit = plugin.editing.as_mut().expect("the prompt is being edited");
        edit.text = "rewritten prompt".to_owned();
        frame(&mut plugin, &mut settings, &ctx, Vec::new());

        // Enter, in the focused field, sends it and drops what followed.
        frame(&mut plugin, &mut settings, &ctx, key(egui::Key::Enter));
        assert!(plugin.editing.is_none(), "the editor closed");
        assert_eq!(plugin.agent.turns.len(), 4, "{:?}", plugin.agent.turns);
        assert!(matches!(
            &plugin.agent.turns[1],
            Turn::Assistant { text, .. } if text == "a reply"
        ));
        assert!(matches!(
            &plugin.agent.turns[2],
            Turn::User { text, .. } if text == "rewritten prompt"
        ));
        let request = requests
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the edited prompt was never sent");
        let (_, body) = request.split_once("\r\n\r\n").expect("an HTTP body");
        let body: Value = serde_json::from_str(body).expect("a JSON request");
        let messages = body["messages"].as_array().expect("provider messages");
        let prompts: Vec<_> = messages
            .iter()
            .filter(|message| message["role"] == "user")
            .filter_map(|message| message["content"].as_str())
            .collect();
        assert_eq!(
            prompts,
            ["first prompt", "verification note", "rewritten prompt"]
        );
        assert!(
            !messages
                .iter()
                .any(|message| message["content"] == "another reply")
        );
        assert!(
            summary_sender.send(Ok("summary of the old prompt".to_owned())).is_err(),
            "a stale compaction result has no receiver"
        );
    }

    #[test]
    fn shift_enter_in_the_editor_writes_a_newline_instead_of_sending() {
        let mut plugin = two_prompts();
        let mut settings = serde_json::Map::new();
        let ctx = egui::Context::default();
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        frame(&mut plugin, &mut settings, &ctx, click(row_of(&rows, "second prompt")));
        let edit = plugin.editing.as_mut().expect("the prompt is being edited");
        edit.text = "rewritten prompt".to_owned();
        frame(&mut plugin, &mut settings, &ctx, Vec::new());

        let shift = egui::Modifiers {
            shift: true,
            ..Default::default()
        };
        frame(
            &mut plugin,
            &mut settings,
            &ctx,
            vec![
                egui::Event::ModifiersChanged(shift),
                egui::Event::Key {
                    key: egui::Key::Enter,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: shift,
                },
            ],
        );

        let edit = plugin.editing.as_ref().expect("the editor stays open");
        assert!(
            edit.text.contains('\n'),
            "Shift+Enter must start a new line: {:?}",
            edit.text
        );
        assert_eq!(
            plugin.agent.turns.len(),
            4,
            "Shift+Enter does not send: {:?}",
            plugin.agent.turns
        );
    }

    /// Click the painted `text` and draw the frame that shows the result.
    fn click_and_draw(
        plugin: &mut AiAgent,
        settings: &mut serde_json::Map<String, Value>,
        ctx: &egui::Context,
        rows: &[(i32, i32, String)],
        text: &str,
    ) -> Vec<(i32, i32, String)> {
        frame(plugin, settings, ctx, click(row_of(rows, text)));
        frame(plugin, settings, ctx, Vec::new())
    }

    #[test]
    fn a_question_card_advances_on_a_pick_and_only_the_last_one_submits() {
        let mut plugin = AiAgent::default();
        plugin.agent.phase = Some(Phase::Asking {
            call: super::super::protocol::ApiToolCall {
                id: "c1".to_owned(),
                name: "ask_user".to_owned(),
                arguments: String::new(),
            },
            questions: vec![
                super::super::agent::AgentQuestion {
                    text: "Which language?".to_owned(),
                    options: vec!["Rust".to_owned(), "Go".to_owned()],
                },
                super::super::agent::AgentQuestion {
                    text: "Which file?".to_owned(),
                    options: vec!["main.rs".to_owned(), "lib.rs".to_owned()],
                },
            ],
        });
        let mut settings = serde_json::Map::new();
        let ctx = egui::Context::default();
        // The bottom panel settles its height over the first frames.
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let texts: Vec<&str> = rows.iter().map(|(_, _, text)| text.as_str()).collect();

        for expected in [
            "Question 1 of 2",
            "Which language?",
            "Rust",
            "Go",
            "Other",
            "Your answer…",
            "Previous",
            "Next",
            "Stop",
        ] {
            assert!(texts.contains(&expected), "{expected} missing: {texts:?}");
        }
        assert!(!texts.contains(&"Answer"), "not on the final question");
        // Picking an option is the answer: the card moves on by itself.
        let rows = click_and_draw(&mut plugin, &mut settings, &ctx, &rows, "Go");
        let texts: Vec<&str> = rows.iter().map(|(_, _, text)| text.as_str()).collect();
        assert!(texts.contains(&"Question 2 of 2"), "{texts:?}");
        assert!(texts.contains(&"Which file?"), "{texts:?}");
        assert!(
            texts.contains(&"Answer"),
            "the last question submits: {texts:?}"
        );

        // Previous goes back with the answer still chosen, and the pick can change.
        let rows = click_and_draw(&mut plugin, &mut settings, &ctx, &rows, "Previous");
        assert_eq!(plugin.questions.page, 0);
        assert_eq!(plugin.questions.drafts[0].chosen, Some(1));
        let rows = click_and_draw(&mut plugin, &mut settings, &ctx, &rows, "Rust");
        assert_eq!(plugin.questions.page, 1);
        assert_eq!(plugin.questions.drafts[0].chosen, Some(0));

        // The last question only records the pick; the Answer button submits.
        let rows = click_and_draw(&mut plugin, &mut settings, &ctx, &rows, "lib.rs");
        assert!(plugin.agent.asking(), "a pick on the last question waits");
        assert_eq!(plugin.questions.drafts[1].chosen, Some(1));
        click_and_draw(&mut plugin, &mut settings, &ctx, &rows, "Answer");

        assert!(!plugin.agent.asking());
        let answers: Vec<&str> = plugin
            .agent
            .turns
            .iter()
            .filter_map(|turn| match turn {
                Turn::Question { answer, .. } => answer.as_deref(),
                _ => None,
            })
            .collect();
        assert_eq!(answers, ["Rust", "lib.rs"]);

        plugin.agent.phase = Some(Phase::Asking {
            call: super::super::protocol::ApiToolCall {
                id: "c2".to_owned(),
                name: "ask_user".to_owned(),
                arguments: String::new(),
            },
            questions: vec![super::super::agent::AgentQuestion {
                text: "Stop this?".to_owned(),
                options: vec!["Yes".to_owned()],
            }],
        });
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        plugin.agent.stop();
        assert!(
            !plugin.agent.asking(),
            "Stop ends the question prompt: asking={}, blocked={}, busy={}",
            plugin.agent.asking(),
            plugin.agent.blocked(),
            plugin.agent.busy()
        );
    }

    #[test]
    fn the_other_radio_follows_the_custom_answer() {
        let mut plugin = AiAgent::default();
        plugin.agent.phase = Some(Phase::Asking {
            call: super::super::protocol::ApiToolCall {
                id: "c1".to_owned(),
                name: "ask_user".to_owned(),
                arguments: String::new(),
            },
            questions: vec![super::super::agent::AgentQuestion {
                text: "Which file?".to_owned(),
                options: vec!["main.rs".to_owned(), "lib.rs".to_owned()],
            }],
        });
        let mut settings = serde_json::Map::new();
        let ctx = egui::Context::default();
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        // While the field is empty an option is the selection.
        let rows = click_and_draw(&mut plugin, &mut settings, &ctx, &rows, "main.rs");
        assert_eq!(plugin.questions.drafts[0].chosen, Some(0));
        // Picking Other takes the selection back from the option.
        let rows = click_and_draw(&mut plugin, &mut settings, &ctx, &rows, "Other");
        assert_eq!(plugin.questions.drafts[0].chosen, None);
        // Typing in the field is the custom answer, and Other is what shows as selected.
        let _rows = click_and_draw(&mut plugin, &mut settings, &ctx, &rows, "Your answer…");
        frame(
            &mut plugin,
            &mut settings,
            &ctx,
            vec![egui::Event::Text("build.rs".to_owned())],
        );
        let draft = &plugin.questions.drafts[0];
        assert_eq!(draft.text, "build.rs");
        assert_eq!(draft.chosen, None, "the custom answer replaces the option");
        assert_eq!(
            plugin
                .questions
                .answer(0, &["main.rs".to_owned(), "lib.rs".to_owned()]),
            Some("build.rs".to_owned())
        );
    }

    #[test]
    fn the_footer_switches_the_chat_between_agent_and_plan() {
        let mut settings = serde_json::Map::new();
        let mut plugin = AiAgent::default();
        let ctx = egui::Context::default();
        // The composer panel settles its height on the first frame.
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        // Both modes are named, so the control says what it is and which side is on.
        for label in [MODE_AGENT_LABEL, MODE_PLAN_LABEL] {
            assert!(
                rows.iter().any(|(_, _, text)| text == label),
                "the footer does not offer {label}: {rows:?}"
            );
        }
        let plan = rows
            .iter()
            .find(|(_, _, text)| text == MODE_PLAN_LABEL)
            .cloned()
            .unwrap_or_else(|| panic!("the footer offers the modes: {rows:?}"));
        assert!(!plugin.agent.plan, "a chat starts in Agent mode");
        frame(&mut plugin, &mut settings, &ctx, click(plan));
        assert!(plugin.agent.plan, "Plan was not picked");
        // And the pane keeps it with the conversation.
        assert_eq!(settings[CONVERSATION_KEY]["planMode"], json!(true));
        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let agent = rows
            .iter()
            .find(|(_, _, text)| text == MODE_AGENT_LABEL)
            .cloned()
            .expect("the mode control keeps both options");
        frame(&mut plugin, &mut settings, &ctx, click(agent));
        assert!(!plugin.agent.plan, "Agent was not picked back");
        assert_eq!(settings[CONVERSATION_KEY]["planMode"], json!(false));
    }

    #[test]
    fn a_narrow_footer_drops_the_mode_and_compact_buttons_first() {
        let mut settings = serde_json::Map::new();
        let mut plugin = AiAgent::default();
        let ctx = egui::Context::default();
        frame_at(&mut plugin, &mut settings, &ctx, Vec::new(), NARROW_PANE);
        let rows = frame_at(&mut plugin, &mut settings, &ctx, Vec::new(), NARROW_PANE);
        assert!(
            !rows.iter().any(|(_, _, text)| text == COMPACT_LABEL),
            "a 120-point pane has no room for the buttons: {rows:?}"
        );
    }

    #[test]
    fn compact_button_preserves_the_draft_and_compact_command_consumes_itself() {
        const DRAFT: &str = "Check the logs next.\nKeep this unfinished prompt.";
        const SUMMARY: &str = "Earlier questions were reviewed.";
        let (base_url, _requests) = provider("", "{\"data\":[]}");
        let mut settings: serde_json::Map<String, Value> = [(
            PROVIDERS_KEY.to_owned(),
            json!([{ "id": "local", "name": "Local", "protocol": "openai",
                     "baseUrl": base_url, "models": ["test-model"] }]),
        )]
        .into_iter()
        .collect();
        let mut plugin = AiAgent {
            model: "test-model".to_owned(),
            ..AiAgent::default()
        };
        plugin.agent.cwd = "/srv".to_owned();
        // One frame loads the provider and keys the settings hold, as the pane does.
        let ctx = egui::Context::default();
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        plugin.model = "test-model".to_owned();
        for step in 0..8 {
            assert!(plugin.agent.push_user(&format!("question {step}"), UserMeta::default()));
        }

        plugin.compact_if_needed(&settings, "dev");
        assert!(
            plugin.summary.is_none(),
            "a short chat stays below the default context window"
        );

        plugin.draft = DRAFT.to_owned();
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let compact = rows
            .iter()
            .find(|(_, _, text)| text == COMPACT_LABEL)
            .cloned()
            .expect("Compact button");
        frame(&mut plugin, &mut settings, &ctx, click(compact));
        assert_eq!(plugin.draft, DRAFT, "Compact cleared the unfinished prompt");
        let (mode, cut, _) = plugin.summary.take().expect("Compact starts a summary");
        let (sender, events) = std::sync::mpsc::channel();
        plugin.summary = Some((mode, cut, events));
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        assert_eq!(plugin.draft, DRAFT, "compacting cleared the unfinished prompt");
        sender.send(Ok(SUMMARY.to_owned())).expect("summary result");
        plugin.poll_summary();
        assert_eq!(plugin.agent.compacted, [SUMMARY]);
        assert_eq!(plugin.draft, DRAFT, "finishing compaction cleared the prompt");
        let mut fresh = AiAgent {
            providers: plugin.providers.clone(),
            model: plugin.model.clone(),
            draft: "/compact".to_owned(),
            ..AiAgent::default()
        };
        assert!(fresh.agent.push_user("only question", UserMeta::default()));
        fresh.run_command(COMPACT_COMMAND, &settings, "dev");
        assert!(fresh.draft.is_empty(), "the submitted command was not consumed");
        assert!(fresh.summary.is_none(), "a short chat was folded anyway");
        assert!(
            fresh
                .agent
                .turns
                .iter()
                .any(|turn| matches!(turn, Turn::Notice(text) if text == COMPACT_EMPTY)),
            "the pane does not say why nothing happened: {:?}",
            fresh.agent.turns
        );
    }

    #[test]
    fn the_mode_commands_switch_the_chat() {
        let settings = serde_json::Map::new();
        let mut plugin = AiAgent::default();
        assert!(!plugin.agent.plan, "a chat starts in Agent mode");
        plugin.run_command(PLAN_COMMAND, &settings, "dev");
        assert!(plugin.agent.plan, "/plan did not switch the chat");
        assert!(plugin.draft.is_empty(), "the command stayed in the composer");
        plugin.run_command(AGENT_COMMAND, &settings, "dev");
        assert!(!plugin.agent.plan, "/agent did not switch it back");
    }

    #[test]
    fn slash_commands_parse_like_the_reference() {
        let exact = parse_slash_input("/new").unwrap();
        assert_eq!(exact.exact.map(|command| command.name), Some("new"));
        let compact = parse_slash_input("/compact").unwrap();
        assert_eq!(compact.exact.map(|command| command.name), Some("compact"));
        let plan = parse_slash_input("/plan").unwrap();
        assert_eq!(plan.exact.map(|command| command.name), Some("plan"));
        let agent = parse_slash_input("/agent").unwrap();
        assert_eq!(agent.exact.map(|command| command.name), Some("agent"));
        let partial = parse_slash_input("/sum").unwrap();
        assert_eq!(partial.prefix, "sum");
        assert_eq!(partial.matches.len(), 1);
        assert_eq!(partial.matches[0].name, "summary");
        // Anything with a space, or not starting with a slash, is a message.
        assert!(parse_slash_input("/summary please").is_none());
        assert!(parse_slash_input("hello").is_none());
        assert!(
            parse_slash_input("/nonexistent")
                .unwrap()
                .matches
                .is_empty()
        );
    }

    #[test]
    fn an_image_attachment_is_sent_as_an_image() {
        let dir = std::env::temp_dir().join(format!("wassh-ai-image-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a temp folder");
        let path = dir.join("dot.png");
        std::fs::write(
            &path,
            [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0],
        )
        .expect("the image");
        let mut plugin = AiAgent::default();
        plugin.attach(path.to_str().expect("a path"));
        let images = plugin.attached_images();
        assert_eq!(images.len(), 1, "{images:?}");
        assert_eq!(images[0].media_type, "image/png");
        let message = plugin.message_with_attachments("look", None);
        assert!(
            message.starts_with("[Attached image dot.png]"),
            "{message}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A dropped file path as the windowing layer supplies it.
    #[derive(Debug)]
    struct DroppedPath(std::path::PathBuf);

    impl egui::DroppedFile for DroppedPath {
        fn path(&self) -> &std::path::Path {
            &self.0
        }

        fn bytes(&self) -> Result<Vec<u8>, String> {
            std::fs::read(&self.0).map_err(|error| error.to_string())
        }
    }

    #[test]
    fn a_file_dropped_on_the_pane_is_attached_to_the_next_message() {
        let dir = std::env::temp_dir().join(format!("wassh-ai-drop-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a temp folder");
        let path = dir.join("notes.txt");
        std::fs::write(&path, "dropped notes").expect("the dropped file");
        let mut settings = serde_json::Map::new();
        let mut plugin = AiAgent::default();
        let ctx = egui::Context::default();
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let dropped = |path: &std::path::Path| egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::Vec2::new(WIDE_PANE, 760.0),
            )),
            dropped_files: vec![
                std::sync::Arc::new(DroppedPath(path.to_path_buf())) as egui::DroppedFileHandle,
            ],
            ..Default::default()
        };

        frame_bodies_with(&mut plugin, &mut settings, &ctx, dropped(&path));
        assert_eq!(plugin.attachments.len(), 1, "{:?}", plugin.error);
        assert_eq!(plugin.attachments[0].name(), "notes.txt");
        let message = plugin.message_with_attachments("summarise this", None);
        assert!(
            message.contains("[Attached file notes.txt]\ndropped notes"),
            "{message}"
        );
        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        assert!(
            rows.iter().any(|(_, _, text)| text.contains("notes.txt")),
            "the attachment chip is painted: {rows:?}"
        );

        // A page without a prompt has nowhere to attach the dropped file.
        plugin.view = ChatView::Stats(None);
        frame_bodies_with(&mut plugin, &mut settings, &ctx, dropped(&path));
        assert_eq!(
            plugin.attachments.len(),
            1,
            "the stats page has no prompt"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_image_pasted_into_the_prompt_is_sent_without_requiring_text() {
        const CHAT: &str = "data: {\"choices\":[{\"delta\":{\"content\":\"I see it\"}}]}\n\n\
                            data: [DONE]\n\n";
        const MODELS: &str = "{\"data\":[{\"id\":\"test-model\"}]}";
        let (base_url, requests) = provider(CHAT, MODELS);
        let mut settings = serde_json::Map::from_iter([(
            PROVIDERS_KEY.to_owned(),
            json!([{ "id": "local", "name": "Local", "protocol": "openai",
                     "baseUrl": base_url, "models": ["test-model"] }]),
        )]);
        let mut plugin = AiAgent::default();
        let ctx = egui::Context::default();
        let color = egui::Color32::from_rgba_unmultiplied(80, 120, 160, 128);
        let paste = egui::Event::PasteImage(std::sync::Arc::new(egui::ColorImage::new(
            [1, 1],
            vec![color],
        )));

        frame(&mut plugin, &mut settings, &ctx, vec![paste.clone()]);
        assert!(plugin.attachments.is_empty(), "the prompt is not focused");
        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        frame(
            &mut plugin,
            &mut settings,
            &ctx,
            click(row_of(&rows, "Ask the agent…")),
        );
        frame(&mut plugin, &mut settings, &ctx, vec![paste]);
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        assert!(
            rows.iter()
                .any(|(_, _, text)| text.contains(CLIPBOARD_IMAGE_NAME))
        );
        assert!(plugin.draft.is_empty());
        frame(&mut plugin, &mut settings, &ctx, click(row_of(&rows, "Send")));
        assert!(
            plugin.attachments.is_empty(),
            "the image should have been sent: {:?}",
            plugin.error
        );

        let request = requests
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the image was never sent to the provider");
        let (_, body) = request.split_once("\r\n\r\n").expect("an HTTP body");
        let body: Value = serde_json::from_str(body).expect("a JSON request");
        let parts = body["messages"]
            .as_array()
            .expect("provider messages")
            .iter()
            .find(|message| message["role"] == "user")
            .and_then(|message| message["content"].as_array())
            .expect("multimodal user message");
        let encoded = parts
            .iter()
            .find_map(|part| part["image_url"]["url"].as_str())
            .and_then(|url| url.strip_prefix("data:image/png;base64,"))
            .expect("a PNG image part");
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .expect("base64 PNG data");
        let image = image::load_from_memory_with_format(&bytes, image::ImageFormat::Png)
            .expect("valid PNG")
            .into_rgba8();
        assert_eq!(image.dimensions(), (1, 1));
        assert_eq!(image.get_pixel(0, 0).0, color.to_srgba_unmultiplied());
    }

    #[test]
    fn attachments_and_the_terminal_tail_are_folded_into_the_message() {
        let mut plugin = AiAgent::default();
        plugin.attachments.push(Attachment {
            path: "/tmp/notes.txt".to_owned(),
            text: "line one".to_owned(),
            image: None,
        });
        let message =
            plugin.message_with_attachments("summarise this", Some("$ uptime\nup 3 days"));
        assert!(
            message.starts_with("[Attached file notes.txt]\nline one"),
            "{message}"
        );
        assert!(message.contains("summarise this"), "{message}");
        assert!(
            message.ends_with("[Recent terminal output]\n$ uptime\nup 3 days"),
            "terminal context missing: {message}"
        );
        assert!(
            plugin
                .message_with_attachments("plain", None)
                .contains("Attached")
        );

        // A blank terminal still says so, like the reference.
        let empty = plugin.message_with_attachments("plain", Some("  "));
        assert!(empty.ends_with("[Recent terminal output]\n[No terminal output captured yet.]"));
    }

    /// The bubble is right-aligned, but its blocks must still stack: laid out in the
    /// right-to-left parent, the tags, the prompt and the terminal tail shared one row,
    /// and the tail was wrapped into the sliver left beside them.
    #[test]
    fn the_terminal_tail_wraps_inside_the_bubble() {
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::Vec2::new(WIDE_PANE, 760.0),
            )),
            ..Default::default()
        };
        let plugin = AiAgent::default();
        let message = plugin.message_with_attachments(
            "look at this",
            Some("aya@Luna ~/Documents/dev/ayalabrainchild\n$ ls -la\nfile1 file2"),
        );
        let mut texts: Vec<(i32, f32, String)> = Vec::new();
        for _ in 0..2 {
            let mut output = ctx.run_ui(input.clone(), |ui| {
                user_bubble(
                    ui,
                    &Palette::dark(),
                    &crate::ai_agent::markdown::blocks(&message),
                    &mut Default::default(),
                    0,
                    UserMeta {
                        attachments: 0,
                        terminal: true,
                    },
                    ("test", 0),
                );
            });
            let shapes = std::mem::take(&mut output.shapes);
            output.drop_without_applying_deltas();
            texts = shapes
                .into_iter()
                .filter_map(|clipped| match clipped.shape {
                    egui::Shape::Text(text) => Some((
                        text.pos.y as i32,
                        text.galley.rect.width(),
                        text.galley.text().to_owned(),
                    )),
                    _ => None,
                })
                .collect();
        }

        let (_, width, _) = texts
            .iter()
            .find(|(_, _, text)| text.contains(TERMINAL_CONTEXT_MARKER))
            .expect("the tail is drawn");
        assert!(
            *width > WIDE_PANE / 2.0,
            "the tail must use the bubble's width, not a sliver: {texts:?}"
        );
        let rows: Vec<i32> = texts.iter().map(|(y, _, _)| *y).collect();
        assert!(
            rows.windows(2).all(|pair| pair[0] < pair[1]),
            "the bubble must stack its blocks: {texts:?}"
        );
    }

    #[test]
    fn chat_bubbles_fit_long_text_inside_the_pane() {
        let palette = Palette::dark();
        let user_fill = to_color32(palette.accent);
        for width in [NARROW_PANE, WIDE_PANE] {
            let ctx = egui::Context::default();
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width, 3000.0))),
                ..Default::default()
            };
            let prompt = format!("Please inspect this:\n\n```\n{}\n```", "long-path".repeat(30));
            let terminal = format!("terminal output {}", "long-line".repeat(30));
            let mut right = 0.0;
            let mut shapes = Vec::new();
            for _ in 0..2 {
                let mut output = ctx.run_ui(input.clone(), |ui| {
                    right = ui.max_rect().right();
                    egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                        user_bubble(
                            ui,
                            &palette,
                            &crate::ai_agent::markdown::blocks(&prompt),
                            &mut Default::default(),
                            0,
                            UserMeta::default(),
                            ("test", 0),
                        );
                        tool_card(ui, &palette, "run_command", &"long-command".repeat(30), &terminal, ToolCardState {
                            failed: false, running: false, turn_index: 0, copied: None, spawned: None,
                        });
                        // A folded card hides its body, so the long output is painted on its own.
                        tool_output(ui, &palette, &terminal, true, false);
                        tool_card(ui, &palette, "run_command", &"long-command".repeat(30), &terminal, ToolCardState {
                            failed: false, running: false, turn_index: 1, copied: None, spawned: None,
                        });
                    });
                });
                shapes = std::mem::take(&mut output.shapes);
                output.drop_without_applying_deltas();
            }
            let mut found = 0;
            for clipped in shapes {
                match clipped.shape {
                    egui::Shape::Rect(rect) if rect.fill == user_fill || rect.fill == to_color32(palette.bg_input) => {
                        found += 1;
                        let limit = right.min(clipped.clip_rect.right());
                        assert!(rect.rect.right() <= limit, "bubble exceeds pane: {:?} > {limit}", rect.rect);
                    }
                    egui::Shape::Text(text) if text.galley.text().contains("long-path") => {
                        found += 1;
                        assert!(clipped.clip_rect.right() <= right, "code viewport exceeds pane: {:?}", clipped.clip_rect);
                        assert_eq!(text.galley.rows.len(), 1, "preformatted text must scroll, not wrap");
                    }
                    egui::Shape::Text(text) if text.galley.text().contains("long-line") => {
                        found += 1;
                        let limit = right.min(clipped.clip_rect.right());
                        assert!(text.pos.x + text.galley.size().x <= limit, "text exceeds pane: {:?} > {limit}", text.pos.x + text.galley.size().x);
                    }
                    _ => {}
                }
            }
            assert!(found >= 5, "expected the bubbles and their contents, found {found}");
        }
    }

    /// A prompt long enough to fill the pane scrolls inside its bubble instead of pushing
    /// the conversation out of the way.
    #[test]
    fn a_long_prompt_bubble_stops_at_eight_lines() {
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::Vec2::new(WIDE_PANE, 3000.0),
            )),
            ..Default::default()
        };
        let prompt = (0..40)
            .map(|line| format!("line {line}"))
            .collect::<Vec<_>>()
            .join("\n\n");
        let mut height = 0.0;
        for _ in 0..2 {
            let output = ctx.run_ui(input.clone(), |ui| {
                height = user_bubble(
                    ui,
                    &Palette::dark(),
                    &crate::ai_agent::markdown::blocks(&prompt),
                    &mut Default::default(),
                    0,
                    UserMeta::default(),
                    ("test", 0),
                )
                .rect
                .height();
            });
            output.drop_without_applying_deltas();
        }
        let cap = crate::ai_agent::markdown::body_line_height() * PROMPT_BUBBLE_ROWS as f32;
        let padding = 2.0 * f32::from(BUBBLE_PADDING_Y);
        assert!(
            height <= cap + padding + 1.0,
            "the bubble must stop at {cap} + {padding} points: {height}"
        );
    }

    #[test]
    fn chat_transcript_stays_inside_the_plugin_pane() {
        let ctx = egui::Context::default();
        let palette = Palette::dark();
        let body = egui::Rect::from_min_size(egui::pos2(75.0, 20.0), egui::vec2(WIDE_PANE, 700.0));
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 760.0))),
            ..Default::default()
        };
        let mut plugin = AiAgent::default();
        plugin.agent.turns.push(Turn::User {
            text: format!("Please inspect {}", "long-path".repeat(30)),
            meta: UserMeta::default(),
        });
        plugin.agent.turns.push(Turn::Tool {
            name: "web_fetch".to_owned(),
            label: "long-command".repeat(30),
            output: format!("terminal output {}", "long-line".repeat(30)),
            failed: false,
        });
        plugin.agent.turns.push(Turn::Tool {
            name: super::super::protocol::TOOL_RUN_COMMAND.to_owned(),
            label: "long-command".repeat(30),
            output: "finished".to_owned(),
            failed: false,
        });
        let mut settings = serde_json::Map::new();
        let mut shapes = Vec::new();
        for _ in 0..2 {
            let mut context = PluginContext {
                palette, host_label: "dev".to_owned(), environment: "test".to_owned(),
                status: SessionStatus::Connected, settings: &mut settings, scope: "host-1".to_owned(),
                session: None, events: &[], pending_input: Vec::new(), repaint_after: None,
                secrets: &EMPTY_SECRETS, secret_writes: Vec::new(), remote: None,
                mounts: None,
                shared_chats: None,
            };
            let mut output = ctx.run_ui(input.clone(), |ui| {
                let mut child = ui.new_child(egui::UiBuilder::new().max_rect(body).layout(egui::Layout::top_down(egui::Align::Min)));
                child.set_clip_rect(body);
                plugin.show(&mut child, &mut context);
            });
            shapes = std::mem::take(&mut output.shapes);
            output.drop_without_applying_deltas();
        }
        let mut found = 0;
        for clipped in shapes {
            if let egui::Shape::Rect(rect) = &clipped.shape
                && rect.fill == to_color32(palette.bg_input)
            {
                assert!(rect.rect.right() <= body.right().min(clipped.clip_rect.right()), "tool card exceeds pane: {:?} > {:?}", rect.rect, clipped.clip_rect);
            }
            if let egui::Shape::Text(text) = clipped.shape
                && (text.galley.text().contains("long-path")
                    || text.galley.text().contains("long-line")
                    || text.galley.text().contains("long-command"))
            {
                found += 1;
                let limit = body.right().min(clipped.clip_rect.right());
                assert!(text.pos.x + text.galley.size().x <= limit, "text exceeds pane: {} > {limit}", text.pos.x + text.galley.size().x);
            }
        }
        assert!(found >= 2, "the prompt and the cards stay inside: {found}");
    }

    #[test]
    fn an_assistant_response_uses_a_distinct_left_aligned_bubble() {
        let ctx = egui::Context::default();
        let palette = Palette::dark();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::Vec2::new(WIDE_PANE, 200.0),
            )),
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            assistant_bubble(
                ui,
                &palette,
                &crate::ai_agent::markdown::blocks("Agent response"),
                &mut Default::default(),
                0,
            );
        });
        let mut bubble = None;
        let mut response = None;
        for clipped in std::mem::take(&mut output.shapes) {
            match clipped.shape {
                egui::Shape::Rect(rect) if rect.fill == to_color32(palette.bg_panel_2) => {
                    bubble = Some(rect.rect);
                }
                egui::Shape::Text(text) if text.galley.text() == "Agent response" => {
                    response = Some(text.pos);
                }
                _ => {}
            }
        }
        output.drop_without_applying_deltas();

        let bubble = bubble.expect("the assistant bubble has a neutral panel fill");
        let response = response.expect("the assistant response is drawn");
        assert_ne!(to_color32(palette.bg_panel_2), to_color32(palette.accent));
        assert!(bubble.left() < WIDE_PANE / 2.0, "bubble should start on the left");
        assert!(
            response.x >= bubble.left() && response.x < bubble.center().x,
            "response text should be left-aligned inside its bubble: {response:?} in {bubble:?}"
        );
    }

    #[test]
    fn a_user_bubble_is_an_accent_surface_with_white_ink() {
        let ctx = egui::Context::default();
        let palette = Palette::dark();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::Vec2::new(WIDE_PANE, 200.0),
            )),
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            user_bubble(
                ui,
                &palette,
                &crate::ai_agent::markdown::blocks("hello"),
                &mut Default::default(),
                0,
                UserMeta::default(),
                ("test", 0),
            );
        });
        let mut fill = None;
        let mut ink = None;
        for clipped in std::mem::take(&mut output.shapes) {
            match clipped.shape {
                egui::Shape::Rect(rect) if rect.fill == to_color32(palette.accent) => {
                    fill = Some(rect.rect);
                }
                egui::Shape::Text(text) if text.galley.text() == "hello" => {
                    ink = text
                        .galley
                        .job
                        .sections
                        .first()
                        .map(|section| section.format.color);
                }
                _ => {}
            }
        }
        output.drop_without_applying_deltas();

        assert!(fill.is_some(), "the bubble takes the accent, like a primary button");
        assert_eq!(ink, Some(egui::Color32::WHITE), "its text is white");
    }

    /// A frame of the pinned copy: which message pinned, where each painted text landed,
    /// and the bubble's backdrop.
    fn pinned_frame(
        plugin: &mut AiAgent,
        viewport: egui::Rect,
        bubbles: &[(usize, egui::Rect)],
    ) -> (Option<usize>, Vec<(f32, String)>, Option<egui::Rect>) {
        let ctx = egui::Context::default();
        let palette = Palette::dark();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::Vec2::new(800.0, 400.0),
            )),
            ..Default::default()
        };
        let mut pinned = None;
        let mut output = ctx.run_ui(input, |ui| {
            pinned = plugin
                .pinned_bubble(ui, &palette, viewport, bubbles)
                .map(|pinned| pinned.index);
        });
        let mut texts = Vec::new();
        let mut backdrop = None;
        for clipped in std::mem::take(&mut output.shapes) {
            match clipped.shape {
                egui::Shape::Text(text) => texts.push((text.pos.y, text.galley.text().to_owned())),
                egui::Shape::Rect(rect) if rect.fill == to_color32(palette.bg_panel) => {
                    backdrop = Some(rect.rect);
                }
                _ => {}
            }
        }
        output.drop_without_applying_deltas();
        (pinned, texts, backdrop)
    }

    #[test]
    fn the_newest_message_scrolled_past_the_top_is_pinned_there() {
        let mut plugin = AiAgent::default();
        plugin.agent.turns.push(Turn::User {
            text: "first question".to_owned(),
            meta: UserMeta::default(),
        });
        plugin.agent.turns.push(Turn::User {
            text: "second question".to_owned(),
            meta: UserMeta::default(),
        });
        let viewport =
            egui::Rect::from_min_size(egui::pos2(0.0, 100.0), egui::vec2(WIDE_PANE, 200.0));
        let first = egui::Rect::from_min_size(egui::pos2(0.0, -200.0), egui::vec2(120.0, 30.0));
        let second = egui::Rect::from_min_size(egui::pos2(0.0, 10.0), egui::vec2(120.0, 30.0));

        // Both are above the viewport: the newest one is the one that pins.
        let (pinned, texts, backdrop) = pinned_frame(&mut plugin, viewport, &[(0, first), (1, second)]);
        assert_eq!(pinned, Some(1));
        let (y, text) = texts.first().expect("the pinned copy is drawn");
        assert_eq!(text, "second question");
        assert!(
            *y >= viewport.top() && *y < viewport.top() + second.height(),
            "the copy sits at the top of the transcript: {y} in {viewport:?}"
        );
        let backdrop = backdrop.expect("the pinned copy has an opaque backdrop");
        assert_eq!(
            backdrop.width(),
            viewport.width(),
            "the backdrop covers the whole transcript width"
        );

        // The newest came back into view: the message before it takes over.
        let visible = egui::Rect::from_min_size(egui::pos2(0.0, 150.0), egui::vec2(120.0, 30.0));
        let inside = egui::Rect::from_min_size(egui::pos2(0.0, 250.0), egui::vec2(120.0, 30.0));
        let (pinned, texts, _) = pinned_frame(&mut plugin, viewport, &[(0, first), (1, visible)]);
        assert_eq!(pinned, Some(0));
        assert_eq!(
            texts.first().map(|(_, text)| text.as_str()),
            Some("first question")
        );

        // Nothing scrolled past the top: nothing is pinned.
        let (pinned, texts, _) = pinned_frame(&mut plugin, viewport, &[(0, visible), (1, inside)]);
        assert_eq!(pinned, None);
        assert!(texts.is_empty(), "nothing is drawn: {texts:?}");
    }

    #[test]
    fn a_long_reply_keeps_the_last_message_pinned_at_the_top() {
        let mut plugin = AiAgent::default();
        plugin.agent.turns.push(Turn::User {
            text: "first question".to_owned(),
            meta: UserMeta::default(),
        });
        plugin.agent.turns.push(Turn::Assistant {
            text: format!("answer one {}", "filler ".repeat(120)),
            stopped: false,
        });
        plugin.agent.turns.push(Turn::User {
            text: "second question".to_owned(),
            meta: UserMeta::default(),
        });
        plugin.agent.turns.push(Turn::Assistant {
            text: format!("answer two {}", "filler ".repeat(400)),
            stopped: false,
        });
        let ctx = egui::Context::default();
        let mut settings = serde_json::Map::new();
        let mut rows = Vec::new();
        for frame in 0..6 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::Vec2::new(WIDE_PANE, 420.0),
                )),
                // Time steps instead of the wall clock, so the scroll settles on a frame
                // of its own instead of racing the test.
                time: Some(frame as f64),
                ..Default::default()
            };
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
            let mut output = ctx.run_ui(input, |ui| plugin.show(ui, &mut context));
            let shapes = std::mem::take(&mut output.shapes);
            output.drop_without_applying_deltas();
            rows = shapes
                .into_iter()
                .filter_map(|clipped| match clipped.shape {
                    egui::Shape::Text(text) => {
                        Some((text.pos.y, text.galley.text().to_owned()))
                    }
                    _ => None,
                })
                .collect();
        }

        let pinned = rows
            .iter()
            .filter(|(_, text)| text == "second question")
            .map(|(y, _)| *y)
            .fold(f32::INFINITY, f32::min);
        assert!(
            pinned < PINNED_TOP_MAX,
            "the newest message is pinned at the top of the transcript: {rows:?}"
        );
        // The first prompt names the chat until a digest does, so it is in the title row
        // at the top and its own bubble has scrolled away.
        assert_eq!(
            rows.iter()
                .filter(|(y, text)| *y >= 0.0 && text == "first question")
                .count(),
            1,
            "the title names the chat by its prompt: {rows:?}"
        );
    }

    #[test]
    fn a_reply_with_no_words_draws_no_bubble() {
        let mut plugin = AiAgent::default();
        plugin.agent.turns.push(Turn::Assistant {
            text: "  \n".to_owned(),
            stopped: false,
        });
        let ctx = egui::Context::default();
        let palette = Palette::dark();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::Vec2::new(WIDE_PANE, 200.0),
            )),
            ..Default::default()
        };
        let muted = to_color32(palette.text_muted);
        let mut session: Option<&mut dyn crate::plugin::SessionAccess> = None;
        let mut output = ctx.run_ui(input, |ui| {
            plugin.transcript(ui, &palette, muted, &mut session, TranscriptSource::Main);
        });
        let mut bubbles = Vec::new();
        for clipped in std::mem::take(&mut output.shapes) {
            if let egui::Shape::Rect(rect) = clipped.shape
                && rect.fill == to_color32(palette.bg_panel_2)
            {
                bubbles.push(rect.rect);
            }
        }
        output.drop_without_applying_deltas();
        assert!(bubbles.is_empty(), "an empty reply drew a bubble: {bubbles:?}");
    }

    #[test]
    fn the_running_tool_card_offers_a_stop_button() {
        let ctx = egui::Context::default();
        let palette = Palette::dark();
        let painted = |running: bool| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::Vec2::new(WIDE_PANE, 200.0),
                )),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                tool_card(
                    ui,
                    &palette,
                    super::super::protocol::TOOL_RUN_COMMAND,
                    "$ sleep 100",
                    "",
                    ToolCardState {
                        failed: false,
                        running,
                        turn_index: 0,
                        copied: None,
                        spawned: None,
                    },
                );
            });
            let mut texts = Vec::new();
            for clipped in std::mem::take(&mut output.shapes) {
                if let egui::Shape::Text(text) = clipped.shape {
                    texts.push(text.galley.text().to_owned());
                }
            }
            output.drop_without_applying_deltas();
            texts
        };
        assert!(
            painted(true).contains(&"Stop".to_owned()),
            "a running command cannot be stopped from its card"
        );
        assert!(
            !painted(false).contains(&"Stop".to_owned()),
            "a finished command still offers Stop"
        );
    }

    #[test]
    fn a_completed_command_card_collapses_to_one_expandable_line() {
        let ctx = egui::Context::default();
        let palette = Palette::dark();
        let mut output_id = None;
        let draw = |ctx: &egui::Context, output_id: &mut Option<egui::Id>| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::Vec2::new(WIDE_PANE, 200.0),
                )),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                *output_id = Some(ui.make_persistent_id(("ai-command-output", 4)));
                tool_card(
                    ui,
                    &palette,
                    super::super::protocol::TOOL_RUN_COMMAND,
                    "$ echo ready",
                    "captured output line",
                    ToolCardState {
                        failed: false,
                        running: false,
                        turn_index: 4,
                        copied: None,
                        spawned: None,
                    },
                );
            });
            let mut texts = Vec::new();
            for clipped in std::mem::take(&mut output.shapes) {
                if let egui::Shape::Text(text) = clipped.shape {
                    texts.push((text.galley.text().to_owned(), text.pos));
                }
            }
            output.drop_without_applying_deltas();
            texts
        };
        let collapsed = draw(&ctx, &mut output_id);
        let badge = collapsed
            .iter()
            .find(|(text, _)| text == "SSH")
            .expect("request type");
        let command = collapsed
            .iter()
            .find(|(text, _)| text == "$ echo ready")
            .expect("command label");
        let status = collapsed
            .iter()
            .find(|(text, _)| text == "ok")
            .expect("command status");
        assert!((badge.1.y - command.1.y).abs() <= 2.0, "{collapsed:?}");
        assert!((status.1.y - command.1.y).abs() <= 2.0, "{collapsed:?}");
        assert!(
            !collapsed
                .iter()
                .any(|(text, _)| text == "captured output line"),
            "collapsed output is visible: {collapsed:?}"
        );

        let mut state = egui::collapsing_header::CollapsingState::load_with_default_open(
            &ctx,
            output_id.expect("collapsing header id"),
            false,
        );
        state.set_open(true);
        state.store(&ctx);
        let expanded = draw(&ctx, &mut output_id);
        assert!(
            expanded
                .iter()
                .any(|(text, _)| text == "captured output line"),
            "expanded output is missing: {expanded:?}"
        );
    }

    #[test]
    fn the_terminal_tail_keeps_the_last_characters() {
        assert_eq!(tail_chars("abcdef", 2), "ef");
        assert_eq!(tail_chars("abc", 10), "abc");
        assert_eq!(tail_chars("abc", 0), "");
        // Multi-byte characters are cut on their boundary.
        assert_eq!(tail_chars("hällo", 2), "lo");
    }

    #[test]
    fn a_fetched_model_list_reaches_the_app_settings() {
        let mut plugin = AiAgent {
            providers: vec![ProviderConfig {
                id: "one".to_owned(),
                name: "First".to_owned(),
                protocol: Protocol::Openai,
                base_url: "https://one/v1".to_owned(),
                models: vec!["old".to_owned()],
                embedding_model: None,
            }],
            model: "old".to_owned(),
            ..AiAgent::default()
        };
        let (sender, events) = std::sync::mpsc::channel();
        plugin.fetch = Some((0, events));
        sender
            .send(Ok(vec!["c".to_owned(), "A".to_owned()]))
            .expect("send");

        assert!(plugin.poll_models(), "the list should count as changed");
        assert_eq!(
            plugin.providers[0].models,
            ["A", "c"],
            "sorted, case-insensitive"
        );
        assert_eq!(plugin.model, "old", "the chosen model is left alone");

        let writes = plugin.take_app_settings();
        assert_eq!(writes.len(), 1, "one app-wide write");
        assert_eq!(writes[0].0, PROVIDERS_KEY);
        assert_eq!(writes[0].1[0]["models"], json!(["A", "c"]));
    }

    #[test]
    fn a_failed_model_fetch_keeps_the_configured_list() {
        let mut plugin = AiAgent::default();
        plugin.providers.push(ProviderConfig {
            id: "one".to_owned(),
            name: "First".to_owned(),
            protocol: Protocol::Openai,
            base_url: "https://one/v1".to_owned(),
            models: vec!["kept".to_owned()],
            embedding_model: None,
        });
        let (sender, events) = std::sync::mpsc::channel();
        plugin.fetch = Some((0, events));
        sender.send(Err("no route".to_owned())).expect("send");

        assert!(!plugin.poll_models());
        assert_eq!(plugin.providers[0].models, ["kept"]);
        assert!(plugin.take_app_settings().is_empty());
    }

    #[test]
    fn the_prompt_points_project_questions_at_the_environment_map() {
        let mut plugin = AiAgent::default();
        // Not loaded: the rule is to search for the map's tools before searching the tree.
        let prompt =
            AiAgent::prompt_text(&plugin.agent, &serde_json::Map::new(), "dev", "a test shell");
        assert!(
            prompt.contains("are answered from the environment map"),
            "{prompt}"
        );
        // Loaded: the map tools themselves are the first stop, and grepping is the fallback.
        plugin.agent.loaded.load([super::super::protocol::TOOL_ENV_FIND], 0);
        let prompt =
            AiAgent::prompt_text(&plugin.agent, &serde_json::Map::new(), "dev", "a test shell");
        assert!(
            prompt.contains("Start project questions in the environment map"),
            "{prompt}"
        );
        assert!(
            prompt.contains("Search the tree with dev_grep_search or dev_find_files only when"),
            "{prompt}"
        );
    }

    #[test]
    fn the_working_directory_stays_out_of_the_cached_prompt() {
        let mut plugin = AiAgent::default();
        let settings = serde_json::Map::new();
        let first = AiAgent::system_prompt(&plugin.agent, &settings, "dev", "a test shell");
        plugin.agent.cwd = "/srv/app".to_owned();
        let second = AiAgent::system_prompt(&plugin.agent, &settings, "dev", "a test shell");
        assert_eq!(
            first.stable, second.stable,
            "the cached half changed with the working directory"
        );
        assert_ne!(first.current, second.current);
        assert!(second.current.contains("/srv/app"), "{}", second.current);
        assert!(!second.stable.contains("/srv/app"), "{}", second.stable);
    }

    #[test]
    fn the_prompt_carries_the_script_api_and_the_loaded_tools() {
        let mut plugin = AiAgent::default();
        let prompt =
            AiAgent::prompt_text(&plugin.agent, &serde_json::Map::new(), "dev", "a test shell");
        assert!(prompt.contains("Call tools from a script."), "{prompt}");
        // The whole point of the catalogue: many tool calls per script, not one round per call.
        assert!(
            prompt.contains("Run multiple tool calls in one go when it makes sense"),
            "{prompt}"
        );
        assert!(
            prompt.contains("Do the processing and the decisions in the script"),
            "{prompt}"
        );
        // The script is where output is cut down before it costs prompt room.
        assert!(
            prompt.contains("Spend real effort on shrinking what you return"),
            "{prompt}"
        );
        // The limits a script runs under come from the sandbox, not from a copy in the prompt.
        assert!(
            prompt.contains(&format!(
                "{} seconds of JavaScript",
                super::super::script::MAX_EXEC_MS / 1_000
            )),
            "{prompt}"
        );
        assert!(
            prompt.contains(&format!(
                "up to {} tool calls",
                super::super::script::MAX_CALLS
            )),
            "{prompt}"
        );
        assert!(
            prompt.contains(&format!(
                "not answered within {} seconds fails with a timeout",
                super::super::script::MAX_CALL_MS / 1_000
            )),
            "{prompt}"
        );
        // A longer run is offered, but only with the user's approval.
        assert!(prompt.contains("Pass `timeoutSeconds`"), "{prompt}");
        assert!(prompt.contains("the user is asked to approve it"), "{prompt}");
        assert!(prompt.contains("each round re-sends the whole prompt"), "{prompt}");
        assert!(prompt.contains("- run_command(command: string"), "{prompt}");

        // Nothing is loaded beyond the root: the prompt says so and names no schema tool.
        assert!(
            prompt.contains("No tool is loaded beyond the root's own."),
            "{prompt}"
        );
        plugin.agent.loaded.load([super::super::protocol::TOOL_DEV_GREP], 0);
        let prompt =
            AiAgent::prompt_text(&plugin.agent, &serde_json::Map::new(), "dev", "a test shell");
        assert!(
            prompt.contains(&format!("Loaded tools: {}", super::super::protocol::TOOL_DEV_GREP)),
            "{prompt}"
        );
    }

    #[test]
    fn the_prompt_names_the_loaded_tools_and_keeps_the_rest_in_the_catalogue() {
        use super::super::permissions::{GROUP_LOCAL_FS, GROUP_REMOTE_FS, Permissions, group_key};
        let settings: serde_json::Map<String, Value> = [GROUP_REMOTE_FS, GROUP_LOCAL_FS]
            .into_iter()
            .map(|group| (group_key(group), json!(true)))
            .collect();
        let mut plugin = AiAgent::default();
        plugin.agent.permissions = Permissions::from_settings(&settings);
        let prompt =
            AiAgent::prompt_text(&plugin.agent, &serde_json::Map::new(), "dev", "a test shell");
        assert!(prompt.contains("Environment: a test shell."), "{prompt}");
        // The root's own tools are always tools of the turn.
        assert!(prompt.contains("run_command"), "{prompt}");
        // Everything else is a catalogue line, so the prompt names it as one.
        assert!(prompt.contains("- remote_fs_read_file("), "{prompt}");
        assert!(prompt.contains("- local_fs_grep_search("), "{prompt}");
        assert!(
            prompt.contains("No tool is loaded beyond the root's own."),
            "{prompt}"
        );

        // Loading names them as tools of the turn.
        plugin.agent.loaded.load([super::super::protocol::TOOL_REMOTE_READ], 0);
        let prompt =
            AiAgent::prompt_text(&plugin.agent, &serde_json::Map::new(), "dev", "a test shell");
        assert!(
            prompt.contains(&format!("Loaded tools: {}", super::super::protocol::TOOL_REMOTE_READ)),
            "{prompt}"
        );
    }

    #[test]
    fn the_chat_is_told_which_bots_it_can_hand_work_to() {
        let plugin = AiAgent::default();
        let prompt =
            AiAgent::prompt_text(&plugin.agent, &serde_json::Map::new(), "dev", "a test shell");
        assert!(prompt.contains("Bots you can hand work to"), "{prompt}");
        for bot in super::super::bots::BOTS {
            assert!(prompt.contains(bot.id), "{} is not offered", bot.id);
            assert!(prompt.contains(bot.tagline), "{} is not described", bot.id);
        }
        // The cost of delegating is said out loud, so a one-call task stays here.
        assert!(prompt.contains("A single read, diff or check"), "{prompt}");
        assert!(prompt.contains("spawn_subagent"), "{prompt}");
    }

    #[test]
    fn a_worker_prompt_is_a_fraction_of_the_standing_one() {
        let mut agent = Agent::new();
        let settings = serde_json::Map::new();
        let standing = AiAgent::prompt_text(&agent, &settings, "dev", "a test shell");
        agent.subagent = true;
        agent.bot = Some("code-review");
        let worker = AiAgent::worker_prompt(&agent, &settings, "dev", "a test shell").text();
        assert!(
            worker.len() * 2 < standing.len(),
            "the worker prompt is {} characters against the standing prompt's {}: it carries \
             the conversation's instructions",
            worker.len(),
            standing.len()
        );
    }

    #[test]
    fn a_worker_is_told_its_bot_and_not_the_standing_prompt() {
        let mut agent = Agent::new();
        agent.subagent = true;
        agent.bot = Some("code-review");
        agent.cwd = "/srv/app".to_owned();
        let prompt = AiAgent::worker_prompt(
            &agent,
            &serde_json::Map::new(),
            "dev",
            "a test shell",
        )
        .text();
        assert!(prompt.contains("Code review"), "{prompt}");
        assert!(prompt.contains("Review method"), "{prompt}");
        assert!(prompt.contains("/srv/app"), "the worker does not know where it is");
        // None of the standing prompt's paid-by-the-round parts travel with a worker.
        assert!(!prompt.contains("run_script"), "{prompt}");
        assert!(!prompt.contains("Guidelines:"), "{prompt}");
        assert!(!prompt.contains("env_search"), "{prompt}");
        assert!(!prompt.contains("Bots you can hand work to"), "{prompt}");
    }

    #[test]
    fn a_worker_takes_the_map_only_when_its_bot_needs_it() {
        let mut agent = Agent::new();
        agent.subagent = true;
        agent.map = super::super::map::EnvMap::parse(
            "/srv/app",
            1,
            "10 5 /srv/app/main.rs\n__wassh_symbols__\n",
        );
        let review = {
            agent.bot = Some("code-review");
            AiAgent::worker_prompt(&agent, &serde_json::Map::new(), "dev", "a shell").text()
        };
        assert!(review.contains(super::MAP_HEADING), "the map is gone");
        let audit = {
            agent.bot = Some("security-audit");
            AiAgent::worker_prompt(&agent, &serde_json::Map::new(), "dev", "a shell").text()
        };
        assert!(
            !audit.contains(super::MAP_HEADING),
            "an audit carries a map it never opens"
        );
    }

    #[test]
    fn the_conversation_is_written_back_for_the_store() {
        let mut settings = serde_json::Map::new();
        settings.insert(
            CONVERSATION_KEY.to_owned(),
            json!({
                "model": "llama3.1",
                "turns": [
                    { "role": "user", "text": "hello" },
                    { "role": "tool", "name": "run_command", "label": "$ uptime",
                      "output": "up 3 days", "failed": false }
                ],
                "history": [
                    { "role": "user", "content": "hello" },
                    { "role": "assistant", "content": "", "toolCalls": [
                        { "id": "c1", "name": "run_command", "arguments": "{\"command\":\"uptime\"}" }
                    ] },
                    { "role": "tool", "toolCallId": "c1", "content": "up 3 days" }
                ]
            }),
        );
        let mut plugin = AiAgent {
            generated_title: Some("Check the host".to_owned()),
            ..AiAgent::default()
        };
        draw(&mut plugin, &mut settings);
        let stored = &settings[CONVERSATION_KEY];
        assert_eq!(stored["version"], DATA_VERSION);
        assert_eq!(stored["title"], "Check the host");
        assert_eq!(stored["turns"].as_array().map(Vec::len), Some(2));
        assert_eq!(stored["history"].as_array().map(Vec::len), Some(3));
        assert_eq!(stored["turns"][1]["label"], "$ uptime");
        // Providers belong to Options, so the pane never writes them back.
        assert!(!settings.contains_key(PROVIDERS_KEY));
        assert!(!settings.contains_key(API_KEYS_KEY));
    }

    #[test]
    fn providers_come_from_the_app_wide_settings_and_keys_from_the_vault() {
        let mut settings = serde_json::Map::new();
        settings.insert(
            PROVIDERS_KEY.to_owned(),
            json!([
                { "id": "one", "name": "First", "protocol": "openai",
                  "baseUrl": "https://one/v1", "models": ["m1"] },
                { "id": "two", "name": "Second", "protocol": "anthropic",
                  "baseUrl": "https://two", "models": ["m2"] }
            ]),
        );
        let mut secrets = std::collections::BTreeMap::new();
        secrets.insert(provider_secret_field("two"), "secret".to_owned());
        let mut plugin = AiAgent::default();
        draw_with_secrets(&mut plugin, &mut settings, &secrets);

        let names: Vec<&str> = plugin
            .providers
            .iter()
            .map(|provider| provider.name.as_str())
            .collect();
        assert_eq!(names, ["First", "Second"]);
        assert_eq!(plugin.keys.get("two").map(String::as_str), Some("secret"));
        assert_eq!(plugin.keys.get("one"), None, "no key stored for one");
    }

    #[test]
    fn a_new_chat_files_the_old_one_and_reopens_it() {
        let mut plugin = AiAgent::default();
        plugin.agent.turns.push(Turn::User {
            text: "first question".to_owned(),
            meta: UserMeta::default(),
        });
        plugin
            .agent
            .history
            .push(super::super::protocol::ApiMessage::User {
                content: "first question".to_owned(),
                images: Vec::new(),
            });
        plugin.generated_title = Some("First digest".to_owned());
        plugin.begin_new_chat();
        assert!(plugin.agent.turns.is_empty(), "the live chat was cleared");
        assert_eq!(plugin.chats.len(), 1);
        assert_eq!(plugin.chats[0].title, "First digest");

        // Opening it back restores the transcript and history.
        plugin.open_chat(0);
        assert_eq!(plugin.agent.turns.len(), 1);
        assert_eq!(plugin.agent.history.len(), 1);
        assert!(plugin.chats.is_empty(), "the empty chat is not kept");
    }

    #[test]
    fn a_reply_then_back_still_lists_the_chat() {
        const CHAT: &str = "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n\
                            data: [DONE]\n\n";
        const MODELS: &str = "{\"data\":[{\"id\":\"test-model\"}]}";
        let (base_url, _requests) = provider(CHAT, MODELS);
        let mut settings: serde_json::Map<String, Value> = [(
            PROVIDERS_KEY.to_owned(),
            json!([{ "id": "local", "name": "Local", "protocol": "openai",
                     "baseUrl": base_url, "models": ["test-model"] }]),
        )]
        .into_iter()
        .collect();
        let mut plugin = AiAgent::default();
        let ctx = egui::Context::default();
        // The composer settles its height on the first frame; the prompt it paints is what
        // takes the keyboard.
        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let hint = rows
            .iter()
            .find(|(_, _, text)| text == "Ask the agent…")
            .cloned()
            .expect("the composer has a hint");
        frame(&mut plugin, &mut settings, &ctx, click(hint));
        plugin.draft = "hello".to_owned();
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        frame(
            &mut plugin,
            &mut settings,
            &ctx,
            vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Default::default(),
            }],
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while (plugin.agent.busy() || plugin.agent.needs_reply) && std::time::Instant::now() < deadline
        {
            frame(&mut plugin, &mut settings, &ctx, Vec::new());
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(!plugin.agent.turns.is_empty(), "the message was never sent");
        for _ in 0..3 {
            frame(&mut plugin, &mut settings, &ctx, Vec::new());
        }
        let before = plugin.chats.len();
        frame(&mut plugin, &mut settings, &ctx, click_back());
        assert_eq!(plugin.view, ChatView::List, "back leaves the chat");
        assert_eq!(plugin.chats.len(), before + 1, "the open chat was filed");
        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        assert!(
            rows.iter().any(|(_, _, text)| text == CHAT_LIST_HEADING),
            "the list is not shown: {rows:?}"
        );
        assert_eq!(
            plugin.chats.len(),
            before + 1,
            "the filed chat is dropped by the list frame"
        );
    }

    #[test]
    fn the_first_prompt_is_digested_into_a_title() {
        // The answer to a title request is a plain completion, not a stream.
        const TITLE: &str = "{\"choices\":[{\"message\":{\"content\":\"Restart nginx on db-1\"}}]}";
        const MODELS: &str = "{\"data\":[{\"id\":\"test-model\"}]}";
        let (base_url, _requests) = answering("application/json", TITLE, MODELS);
        let mut settings: serde_json::Map<String, Value> = [(
            PROVIDERS_KEY.to_owned(),
            json!([{ "id": "local", "name": "Local", "protocol": "openai",
                     "baseUrl": base_url, "models": ["test-model"] }]),
        )]
        .into_iter()
        .collect();
        let mut plugin = AiAgent::default();
        plugin.model = "test-model".to_owned();
        plugin.agent.turns.push(Turn::User {
            text: "restart nginx on db-1 please".to_owned(),
            meta: UserMeta::default(),
        });
        plugin.title_prompt = Some("restart nginx on db-1 please".to_owned());
        let ctx = egui::Context::default();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while plugin.generated_title.is_none() && std::time::Instant::now() < deadline {
            frame(&mut plugin, &mut settings, &ctx, Vec::new());
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(plugin.title(), "Restart nginx on db-1");
    }

    #[test]
    fn a_chat_is_named_by_its_first_prompt_until_a_digest_lands() {
        let mut plugin = AiAgent::default();
        plugin.agent.turns.push(Turn::User {
            text: "  restart nginx\n on db-1  please ".to_owned(),
            meta: UserMeta::default(),
        });
        assert_eq!(
            plugin.title(),
            "restart nginx on db-1 please",
            "a prompt names the chat before any digest does, on one line"
        );
        plugin.generated_title = Some("Restart nginx".to_owned());
        assert_eq!(plugin.title(), "Restart nginx", "the digest wins");
    }

    #[test]
    fn a_long_prompt_is_shortened_to_a_title() {
        let mut plugin = AiAgent::default();
        plugin.agent.turns.push(Turn::User {
            text: "x".repeat(4 * TITLE_MAX_CHARS),
            meta: UserMeta::default(),
        });
        let title = plugin.title();
        assert_eq!(title.chars().count(), TITLE_MAX_CHARS + 1, "{title}");
        assert!(title.ends_with('…'), "{title}");
    }

    #[test]
    fn a_chat_without_a_prompt_keeps_the_default_title() {
        let plugin = AiAgent::default();
        assert_eq!(plugin.title(), DEFAULT_CHAT_TITLE);
    }

    #[test]
    fn a_filed_chat_can_be_renamed_from_the_list() {
        let mut plugin = AiAgent::default();
        plugin.generated_title = Some("First digest".to_owned());
        plugin.agent.turns.push(Turn::User {
            text: "first question".to_owned(),
            meta: UserMeta::default(),
        });
        let mut settings = serde_json::Map::new();
        let ctx = egui::Context::default();
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        frame(&mut plugin, &mut settings, &ctx, click_back());
        assert_eq!(plugin.chats.len(), 1, "the chat was filed");
        plugin.chats[0].title_prompt = Some("first question".to_owned());

        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let rename = rows
            .iter()
            .find(|(_, _, text)| text == CHAT_RENAME_LABEL)
            .cloned()
            .unwrap_or_else(|| panic!("no way to rename a chat: {rows:?}"));
        frame(&mut plugin, &mut settings, &ctx, click(rename));
        let field = plugin.renaming.as_mut().expect("the title field opened");
        assert_eq!(field.target, RenameTarget::Filed(plugin.chats[0].created));
        assert_eq!(field.text, "First digest", "the field holds the old title");
        field.text = "Restart db-1".to_owned();

        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let save = rows
            .iter()
            .find(|(_, _, text)| text == "Save")
            .cloned()
            .expect("a Save button");
        frame(&mut plugin, &mut settings, &ctx, click(save));
        assert!(plugin.renaming.is_none(), "the field closed");
        assert_eq!(plugin.chats[0].title, "Restart db-1", "the chat was renamed");
        assert!(
            plugin.chats[0].title_prompt.is_none(),
            "a name of the user's is not digested away"
        );
    }

    #[test]
    fn a_chat_title_opens_its_field_on_a_double_click() {
        let mut plugin = AiAgent::default();
        plugin.generated_title = Some("First digest".to_owned());
        plugin.agent.turns.push(Turn::User {
            text: "first question".to_owned(),
            meta: UserMeta::default(),
        });
        let mut settings = serde_json::Map::new();
        let ctx = egui::Context::default();
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        frame(&mut plugin, &mut settings, &ctx, click_back());
        assert_eq!(plugin.chats.len(), 1, "the chat was filed");

        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let title = rows
            .iter()
            .find(|(_, _, text)| text == "First digest")
            .cloned()
            .unwrap_or_else(|| panic!("the chat's title is missing: {rows:?}"));
        frame(&mut plugin, &mut settings, &ctx, click(title.clone()));
        assert_eq!(
            plugin.view,
            ChatView::List,
            "the first click of a double click must leave the list up"
        );
        assert!(
            plugin.renaming.is_none(),
            "one click on the title opened the field"
        );

        frame(&mut plugin, &mut settings, &ctx, click(title));
        let field = plugin.renaming.as_mut().expect("the title field opened");
        assert_eq!(field.target, RenameTarget::Filed(plugin.chats[0].created));
        assert_eq!(field.text, "First digest", "the field holds the old title");
    }

    #[test]
    fn the_open_chat_can_be_renamed_from_the_list() {
        // A run in flight keeps the chat live, so its rename starts from the pane's.
        let (mut plugin, worker) = busy_pane();
        plugin.generated_title = Some("First digest".to_owned());
        let mut settings = serde_json::Map::new();
        let ctx = egui::Context::default();
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        frame(&mut plugin, &mut settings, &ctx, click_back());
        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let rename = rows
            .iter()
            .find(|(_, _, text)| text == CHAT_RENAME_LABEL)
            .cloned()
            .expect("a Rename action");
        frame(&mut plugin, &mut settings, &ctx, click(rename));
        let field = plugin.renaming.as_mut().expect("the title field opened");
        assert_eq!(field.target, RenameTarget::Live);
        field.text = "Called this".to_owned();

        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let save = rows
            .iter()
            .find(|(_, _, text)| text == "Save")
            .cloned()
            .expect("a Save button");
        frame(&mut plugin, &mut settings, &ctx, click(save));
        assert_eq!(plugin.title(), "Called this", "the pane shows the new name");
        assert!(
            plugin.title_prompt.is_none(),
            "the digest must not name it again"
        );
        drop(worker);
    }

    #[test]
    fn a_rename_can_be_called_off() {
        let mut plugin = AiAgent::default();
        plugin.generated_title = Some("First digest".to_owned());
        plugin.agent.turns.push(Turn::User {
            text: "first question".to_owned(),
            meta: UserMeta::default(),
        });
        let mut settings = serde_json::Map::new();
        let ctx = egui::Context::default();
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        frame(&mut plugin, &mut settings, &ctx, click_back());
        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let rename = rows
            .iter()
            .find(|(_, _, text)| text == CHAT_RENAME_LABEL)
            .cloned()
            .expect("a Rename action");
        frame(&mut plugin, &mut settings, &ctx, click(rename));
        plugin.renaming.as_mut().expect("open").text = "Ignored".to_owned();

        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let cancel = rows
            .iter()
            .find(|(_, _, text)| text == "Cancel")
            .cloned()
            .expect("a Cancel button");
        frame(&mut plugin, &mut settings, &ctx, click(cancel));
        assert!(plugin.renaming.is_none(), "the field closed");
        assert_eq!(
            plugin.chats[0].title, "First digest",
            "the name is unchanged"
        );
    }

    #[test]
    fn the_list_shows_the_chat_that_is_still_open() {
        // A run in flight keeps the open chat from being filed — leaving it must still show
        // it, or the newest chat of all would be missing from the list.
        let (mut plugin, worker) = busy_pane();
        plugin.generated_title = Some("Open digest".to_owned());
        plugin.created = 20;
        plugin.chats.push(StoredChat {
            title: "Filed digest".to_owned(),
            created: 10,
            agent: filed_test_agent(),
            model: "test-model".to_owned(),
            provider: "local".to_owned(),
            ..StoredChat::default()
        });
        let mut settings = serde_json::Map::new();
        let ctx = egui::Context::default();
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        frame(&mut plugin, &mut settings, &ctx, click_back());
        assert_eq!(plugin.view, ChatView::List, "back leaves the chat");
        assert_eq!(plugin.chats.len(), 1, "the run kept the open chat open");
        assert_eq!(plugin.agent.turns.len(), 2, "the open chat is untouched");

        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let live = rows
            .iter()
            .find(|(_, _, text)| text == "Open digest")
            .cloned()
            .unwrap_or_else(|| panic!("the open chat is not listed: {rows:?}"));
        assert!(
            rows.iter().any(|(_, _, text)| text == "Filed digest"),
            "the filed chat left the list: {rows:?}"
        );
        // The open chat is the first row: it is the newest one.
        let filed = rows
            .iter()
            .find(|(_, _, text)| text == "Filed digest")
            .cloned()
            .expect("the filed chat");
        assert!(live.0 < filed.0, "the open chat is not at the top: {rows:?}");

        // Opening it goes back into the conversation rather than filing a copy of it.
        // Its title renames on a double click, so the click lands under it.
        let stats = rows
            .iter()
            .find(|(_, _, text)| text.starts_with("2 turns"))
            .cloned()
            .unwrap_or_else(|| panic!("the open chat's stats line is missing: {rows:?}"));
        frame(&mut plugin, &mut settings, &ctx, click(stats));
        assert_eq!(plugin.view, ChatView::Chat, "the row opens the open chat");
        assert_eq!(plugin.chats.len(), 1, "no copy was filed");
        assert_eq!(plugin.agent.turns.len(), 2, "the conversation is still here");
        drop(worker);
    }

    #[test]
    fn going_back_lists_the_chat_that_was_open() {
        let mut plugin = AiAgent::default();
        plugin.agent.turns.push(Turn::User {
            text: "first question".to_owned(),
            meta: UserMeta::default(),
        });
        plugin.agent.turns.push(Turn::Assistant {
            text: "an answer".to_owned(),
            stopped: false,
        });
        plugin.generated_title = Some("First digest".to_owned());
        let mut settings = serde_json::Map::new();
        let ctx = egui::Context::default();
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        frame(&mut plugin, &mut settings, &ctx, click_back());
        assert_eq!(plugin.view, ChatView::List, "back leaves the chat");
        assert_eq!(plugin.chats.len(), 1, "the open chat was filed");
        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        assert!(
            rows.iter().any(|(_, _, text)| text == "First digest"),
            "the chat that was open is not listed: {rows:?}"
        );
    }

    #[test]
    fn the_back_button_lists_the_chats_and_a_row_opens_one() {
        let mut plugin = AiAgent::default();
        plugin.agent.turns.push(Turn::User {
            text: "first question".to_owned(),
            meta: UserMeta::default(),
        });
        plugin.generated_title = Some("First digest".to_owned());
        plugin.begin_new_chat();
        let mut settings = serde_json::Map::new();
        let ctx = egui::Context::default();
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        frame(&mut plugin, &mut settings, &ctx, click_back());
        assert_eq!(plugin.view, ChatView::List, "back leaves the chat");

        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        assert!(
            rows.iter().any(|(_, _, text)| text == CHAT_LIST_HEADING),
            "the chat list is not shown: {rows:?}"
        );
        assert!(
            rows.iter().any(|(_, _, text)| text == "First digest"),
            "the filed chat is not listed: {rows:?}"
        );
        // The title renames on a double click, so opening a chat is the rest of its card.
        let stats = rows
            .iter()
            .find(|(_, _, text)| text.starts_with("1 turn"))
            .cloned()
            .unwrap_or_else(|| panic!("the card has no stats line: {rows:?}"));
        frame(&mut plugin, &mut settings, &ctx, click(stats));
        assert_eq!(plugin.view, ChatView::Chat, "a row opens its chat");
        assert_eq!(plugin.agent.turns.len(), 1, "the chat came back");
    }

    #[test]
    fn a_prompt_typed_on_the_chat_list_starts_a_new_chat() {
        const CHAT: &str = "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n\
                            data: [DONE]\n\n";
        const MODELS: &str = "{\"data\":[{\"id\":\"test-model\"}]}";
        let (base_url, _requests) = provider(CHAT, MODELS);
        let mut settings: serde_json::Map<String, Value> = [(
            PROVIDERS_KEY.to_owned(),
            json!([{ "id": "local", "name": "Local", "protocol": "openai",
                     "baseUrl": base_url, "models": ["test-model"] }]),
        )]
        .into_iter()
        .collect();
        let mut plugin = AiAgent::default();
        plugin.agent.turns.push(Turn::User {
            text: "earlier question".to_owned(),
            meta: UserMeta::default(),
        });
        plugin.generated_title = Some("Earlier digest".to_owned());
        let ctx = egui::Context::default();
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        frame(&mut plugin, &mut settings, &ctx, click_back());
        assert_eq!(plugin.view, ChatView::List);

        plugin.draft = "hello".to_owned();
        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let send = rows
            .iter()
            .find(|(_, _, text)| text == "Send")
            .cloned()
            .expect("the list has a composer");
        frame(&mut plugin, &mut settings, &ctx, click(send));
        assert_eq!(plugin.view, ChatView::Chat, "the new chat is entered");
        assert_eq!(plugin.chats.len(), 1, "the chat left behind is filed");
        assert_eq!(plugin.chats[0].title, "Earlier digest");
        assert!(
            plugin
                .agent
                .turns
                .iter()
                .any(|turn| matches!(turn, Turn::User { text, .. } if text == "hello")),
            "the prompt starts the new chat: {:?}",
            plugin.agent.turns
        );
    }

    #[test]
    fn a_chat_started_from_the_list_survives_switching_to_another_one() {
        const CHAT: &str = "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n\
                            data: [DONE]\n\n";
        const MODELS: &str = "{\"data\":[{\"id\":\"test-model\"}]}";
        let (base_url, _requests) = provider(CHAT, MODELS);
        let mut settings: serde_json::Map<String, Value> = [(
            PROVIDERS_KEY.to_owned(),
            json!([{ "id": "local", "name": "Local", "protocol": "openai",
                     "baseUrl": base_url, "models": ["test-model"] }]),
        )]
        .into_iter()
        .collect();
        let mut plugin = AiAgent::default();
        plugin.agent.turns.push(Turn::User {
            text: "earlier question".to_owned(),
            meta: UserMeta::default(),
        });
        plugin.generated_title = Some("Earlier digest".to_owned());
        let ctx = egui::Context::default();
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        frame(&mut plugin, &mut settings, &ctx, click_back());
        assert_eq!(plugin.view, ChatView::List);

        plugin.draft = "hello".to_owned();
        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let send = rows
            .iter()
            .find(|(_, _, text)| text == "Send")
            .cloned()
            .expect("the list has a composer");
        frame(&mut plugin, &mut settings, &ctx, click(send));
        assert_eq!(plugin.view, ChatView::Chat, "the new chat is entered");

        // Leaving it for the old chat must keep the new one in the list.
        frame(&mut plugin, &mut settings, &ctx, click_back());
        assert_eq!(plugin.view, ChatView::List);
        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let old = rows
            .iter()
            .find(|(_, _, text)| text.starts_with("1 turn"))
            .cloned()
            .unwrap_or_else(|| panic!("the old chat is not listed: {rows:?}"));
        frame(&mut plugin, &mut settings, &ctx, click(old));
        assert_eq!(plugin.view, ChatView::Chat, "the old chat opened");

        frame(&mut plugin, &mut settings, &ctx, click_back());
        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        assert_eq!(
            plugin.chats.len(),
            2,
            "a chat was lost: {:?}",
            plugin
                .chats
                .iter()
                .map(|chat| chat.title.as_str())
                .collect::<Vec<_>>()
        );
        assert_eq!(
            settings[CONVERSATION_KEY]["chats"].as_array().map(Vec::len),
            Some(2),
            "the saved document lost the new chat: {:?}",
            settings[CONVERSATION_KEY]["chats"]
        );
        assert!(
            rows.iter().any(|(_, _, text)| text.starts_with("2 turns")),
            "the new chat left the list: {rows:?}"
        );
        // And it opens back up with its own conversation.
        let new = rows
            .iter()
            .find(|(_, _, text)| text.starts_with("2 turns"))
            .cloned()
            .expect("the new chat's card");
        frame(&mut plugin, &mut settings, &ctx, click(new));
        assert_eq!(plugin.view, ChatView::Chat, "the new chat opens");
        assert!(
            plugin
                .agent
                .turns
                .iter()
                .any(|turn| matches!(turn, Turn::User { text, .. } if text == "hello")),
            "the new chat came back without its prompt: {:?}",
            plugin.agent.turns
        );
    }

    #[test]
    fn a_new_chat_still_running_is_kept_when_another_one_is_opened() {
        let (mut plugin, worker) = busy_pane();
        plugin.generated_title = Some("Open digest".to_owned());
        plugin.chats.push(StoredChat {
            title: "Filed digest".to_owned(),
            created: 10,
            agent: filed_test_agent(),
            model: "test-model".to_owned(),
            provider: "local".to_owned(),
            ..StoredChat::default()
        });
        let mut settings = serde_json::Map::new();
        let ctx = egui::Context::default();
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        frame(&mut plugin, &mut settings, &ctx, click_back());
        assert_eq!(plugin.view, ChatView::List, "back leaves the chat");
        assert_eq!(plugin.chats.len(), 1, "the run kept the chat open");

        // Opening the filed chat while the open one still runs sets it aside.
        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let filed = rows
            .iter()
            .find(|(_, _, text)| text.starts_with("1 turn"))
            .cloned()
            .unwrap_or_else(|| panic!("the filed chat is not listed: {rows:?}"));
        frame(&mut plugin, &mut settings, &ctx, click(filed));
        assert_eq!(plugin.view, ChatView::Chat, "the filed chat opened");
        assert_eq!(
            plugin.chats.len(),
            1,
            "the running chat took the opened chat's place: {:?}",
            plugin
                .chats
                .iter()
                .map(|chat| chat.title.as_str())
                .collect::<Vec<_>>()
        );
        assert_eq!(plugin.chats[0].title, "Open digest", "the running chat is kept");

        // Going back lists both.
        frame(&mut plugin, &mut settings, &ctx, click_back());
        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        assert!(
            rows.iter().any(|(_, _, text)| text == "Open digest"),
            "the running chat left the list: {rows:?}"
        );
        assert!(
            rows.iter().any(|(_, _, text)| text == "Filed digest"),
            "the opened chat left the list: {rows:?}"
        );
        drop(worker);
    }

    #[test]
    fn the_header_starts_a_new_chat_from_the_chat_and_from_the_list() {
        let mut plugin = AiAgent::default();
        plugin.agent.turns.push(Turn::User {
            text: "first question".to_owned(),
            meta: UserMeta::default(),
        });
        plugin.generated_title = Some("First digest".to_owned());
        let mut settings = serde_json::Map::new();
        let ctx = egui::Context::default();

        // The open chat files itself and starts empty.
        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let button = rows
            .iter()
            .find(|(_, _, text)| text == NEW_CHAT_LABEL)
            .cloned()
            .unwrap_or_else(|| panic!("the chat header has no new chat button: {rows:?}"));
        assert!(
            button.1 > (WIDE_PANE / 2.0) as i32,
            "the button belongs at the right edge of the header, not at {}",
            button.1
        );
        frame(&mut plugin, &mut settings, &ctx, click(button));
        assert_eq!(plugin.view, ChatView::Chat, "the new chat is entered");
        assert_eq!(plugin.chats.len(), 1, "the chat left behind is filed");
        assert_eq!(plugin.chats[0].title, "First digest");
        assert!(plugin.agent.turns.is_empty(), "the new chat starts empty");

        // The list offers the same button, and it enters a fresh chat.
        frame(&mut plugin, &mut settings, &ctx, click_back());
        assert_eq!(plugin.view, ChatView::List);
        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let button = rows
            .iter()
            .find(|(_, _, text)| text == NEW_CHAT_LABEL)
            .cloned()
            .unwrap_or_else(|| panic!("the chat list has no new chat button: {rows:?}"));
        frame(&mut plugin, &mut settings, &ctx, click(button));
        assert_eq!(plugin.view, ChatView::Chat, "the list's button enters a chat");
        assert_eq!(plugin.chats.len(), 1, "an empty conversation is not filed");
    }

    #[test]
    fn a_filed_chat_is_titled_by_the_model() {
        const TITLE: &str = "{\"choices\":[{\"message\":{\"content\":\"Check the pump\"}}]}";
        const MODELS: &str = "{\"data\":[{\"id\":\"test-model\"}]}";
        let (base_url, _requests) = answering("application/json", TITLE, MODELS);
        let mut settings: serde_json::Map<String, Value> = [(
            PROVIDERS_KEY.to_owned(),
            json!([{ "id": "local", "name": "Local", "protocol": "openai",
                     "baseUrl": base_url, "models": ["test-model"] }]),
        )]
        .into_iter()
        .collect();
        let mut plugin = AiAgent::default();
        plugin.agent.now_ms = 7;
        plugin.agent.turns.push(Turn::User {
            text: "what is the pump doing".to_owned(),
            meta: UserMeta::default(),
        });
        plugin.title_prompt = Some("what is the pump doing".to_owned());
        // Filed while the digest is still to be written: the work goes with the chat.
        plugin.begin_new_chat();
        assert_eq!(
            plugin.chats[0].title, "what is the pump doing",
            "the prompt names the chat until the digest lands"
        );

        let ctx = egui::Context::default();
        for _ in 0..50 {
            frame(&mut plugin, &mut settings, &ctx, Vec::new());
            if plugin.chats[0].title == "Check the pump" {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(
            plugin.chats[0].title, "Check the pump",
            "the model names the filed chat: error {:?}",
            plugin.error
        );
    }

    #[test]
    fn a_shallow_map_starts_a_mapping_pass_with_its_budget() {
        const CHAT: &str = "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n\
                            data: [DONE]\n\n";
        const MODELS: &str = "{\"data\":[{\"id\":\"test-model\"}]}";
        let (base_url, _requests) = provider(CHAT, MODELS);
        let mut settings: serde_json::Map<String, Value> = [(
            PROVIDERS_KEY.to_owned(),
            json!([{ "id": "local", "name": "Local", "protocol": "openai",
                     "baseUrl": base_url, "models": ["test-model"] }]),
        )]
        .into_iter()
        .collect();
        let mut plugin = AiAgent::default();
        let ctx = egui::Context::default();
        // The first frame reads what was stored, so the map is set after it.
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        plugin.agent.map = super::super::map::EnvMap::parse(
            "/srv/app",
            1,
            "10 5 /srv/app/main.rs\n__wassh_symbols__\n",
        );
        plugin.map_deep_wanted = true;
        frame(&mut plugin, &mut settings, &ctx, Vec::new());

        let run = plugin
            .map_deep
            .as_ref()
            .unwrap_or_else(|| panic!("the mapping pass did not start: {:?}", plugin.error));
        let prompt = &plugin.agent.subagents[run.subagent].prompt;
        assert!(
            prompt.contains(&format!("at most {} of them", super::super::map::MAX_MAPPED_FILES)),
            "{prompt}"
        );
        assert!(prompt.contains("/srv/app"), "{prompt}");
    }

    #[test]
    fn a_mapping_pass_calls_tools_directly_in_a_script_mode_chat() {
        const CHAT: &str = "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n\
                            data: [DONE]\n\n";
        const MODELS: &str = "{\"data\":[{\"id\":\"test-model\"}]}";
        let (base_url, _requests) = provider(CHAT, MODELS);
        let mut settings: serde_json::Map<String, Value> = [(
            PROVIDERS_KEY.to_owned(),
            json!([{ "id": "local", "name": "Local", "protocol": "openai",
                     "baseUrl": base_url, "models": ["test-model"] }]),
        )]
        .into_iter()
        .collect();
        let mut plugin = AiAgent::default();
        plugin.agent.loaded.load([super::super::protocol::TOOL_ENV_OVERVIEW], 0);
        let ctx = egui::Context::default();
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        plugin.agent.map = super::super::map::EnvMap::parse(
            "/srv/app",
            1,
            "10 5 /srv/app/main.rs\n__wassh_symbols__\n",
        );
        plugin.map_deep_wanted = true;
        frame(&mut plugin, &mut settings, &ctx, Vec::new());

        let run = plugin
            .map_deep
            .as_ref()
            .unwrap_or_else(|| panic!("the mapping pass did not start: {:?}", plugin.error));
        // The pass starts with the tools this chat has loaded, so it can use the map directly.
        assert!(
            plugin.agent.subagents[run.subagent]
                .agent
                .loaded
                .holds(super::super::protocol::TOOL_ENV_OVERVIEW),
            "the mapping agent did not inherit the chat's loaded tools"
        );
        assert!(
            plugin.agent.subagents[run.subagent]
                .prompt
                .contains("Call env_overview with no arguments"),
            "{:?}",
            plugin.agent.subagents[run.subagent].prompt
        );
    }

    #[test]
    fn a_mapping_answer_describes_the_files_in_the_map() {
        const ANSWER: &str = "```json\n{\"files\": [\
            {\"path\": \"main.rs\", \"summary\": \"Entry point.\", \"connects\": [\"lib.rs\"]}]}\n```";
        let mut plugin = AiAgent::default();
        let mut settings = serde_json::Map::new();
        let ctx = egui::Context::default();
        // The first frame reads what was stored, so the map is set after it.
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        plugin.agent.map = super::super::map::EnvMap::parse(
            "/srv/app",
            1,
            "10 5 /srv/app/main.rs\n__wassh_symbols__\n",
        );
        let index = plugin.agent.begin_subagent("map the project", "map it", &[]);
        plugin.agent.subagents[index]
            .agent
            .turns
            .push(Turn::Assistant {
                text: ANSWER.to_owned(),
                stopped: false,
            });
        plugin.agent.subagents[index].end = Some(super::super::agent::SubagentEnd::Done);
        plugin.map_deep = Some(MapRun {
            subagent: index,
            root: "/srv/app".to_owned(),
            started: 0,
            attempts: MAP_ATTEMPTS,
        });

        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let node = &plugin.agent.map.nodes["/srv/app/main.rs"];
        assert_eq!(node.summary, "Entry point.");
        assert_eq!(node.links, ["lib.rs"]);
        assert!(
            plugin.agent.turns.iter().any(
                |turn| matches!(turn, Turn::Notice(text) if text.contains("Map ready"))
            ),
            "the pane says the map is ready: {:?}",
            plugin.agent.turns
        );
        assert!(plugin.map_deep.is_none(), "the pass is done");
    }

    #[test]
    fn the_graph_popup_says_what_the_mapping_agent_is_doing() {
        let mut settings = serde_json::Map::new();
        settings.insert(MAP_KEY.to_owned(), a_scanned_map().to_json());
        let mut plugin = AiAgent::default();
        plugin.view = ChatView::Chat;
        plugin.agent.loaded.load([super::super::protocol::TOOL_ENV_SCAN], 0);
        let ctx = egui::Context::default();
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let index = plugin.agent.begin_subagent("map the project", "map it", &[]);
        {
            let sub = &mut plugin.agent.subagents[index];
            sub.agent.turns.push(Turn::Tool {
                name: "run_command".to_owned(),
                label: "read /srv/app/main.rs".to_owned(),
                output: String::new(),
                failed: false,
            });
            sub.agent.phase = Some(Phase::Running {
                call: crate::ai_agent::ApiToolCall {
                    id: "call-1".to_owned(),
                    name: "run_command".to_owned(),
                    arguments: "{}".to_owned(),
                },
                turn: sub.agent.turns.len() - 1,
                waiting: crate::ai_agent::Waiting::List {
                    path: "/srv/app".to_owned(),
                },
            });
        }
        plugin.map_deep = Some(MapRun {
            subagent: index,
            root: "/srv/app".to_owned(),
            started: plugin.agent.now_ms,
            attempts: MAP_ATTEMPTS,
        });
        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let tag = rows
            .iter()
            .find(|(_, _, text)| text == TOOLS_LABEL)
            .cloned()
            .expect("the Tools button is in the header");
        frame(&mut plugin, &mut settings, &ctx, click(tag));
        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        assert!(
            rows.iter()
                .any(|(_, _, text)| text.contains("main.rs") && text.contains("Describing")),
            "the popup says what the mapping agent is doing: {rows:?}"
        );
        let more = rows
            .iter()
            .find(|(_, _, text)| text == "More")
            .cloned()
            .expect("a running pass offers more about itself");
        frame(&mut plugin, &mut settings, &ctx, click(more));
        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        assert!(
            rows.iter()
                .any(|(_, _, text)| text.starts_with("1 call in")),
            "the popup counts the calls the pass made: {rows:?}"
        );
        assert!(
            rows.iter().any(|(_, _, text)| text == "read /srv/app/main.rs"),
            "the popup lists the calls themselves: {rows:?}"
        );
        assert!(
            rows.iter().any(|(_, _, text)| text == "Less"),
            "the detail view can be closed again: {rows:?}"
        );
    }

    #[test]
    fn a_request_for_a_pass_walks_an_unmapped_tree_first() {
        let mut plugin = AiAgent::default();
        let mut settings = serde_json::Map::new();
        let ctx = egui::Context::default();
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        assert!(plugin.agent.map.is_empty());
        // A tool answered from the map, so the pane owes a walk and a pass.
        plugin.agent.clear_deep_map_wanted();
        plugin.map_deep_wanted = true;
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        assert!(
            plugin.map_pass_after_scan,
            "the pass does not wait for the walk: {:?}",
            plugin.error
        );
        // The walk itself is asked for on the next frame, and the pane has no session here.
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        assert!(
            plugin.error.as_deref() == Some("The session is not connected."),
            "the walk was not asked for: {:?}",
            plugin.error
        );
        assert!(plugin.map_deep.is_none(), "a pass cannot run without a map");
    }

    #[test]
    fn a_pass_whose_sub_agent_went_away_does_not_block_the_next_one() {
        let mut plugin = AiAgent::default();
        let mut settings = local_provider();
        let ctx = egui::Context::default();
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        plugin.agent.map = a_scanned_map();
        // A run left over from a conversation that is gone.
        plugin.map_deep = Some(MapRun {
            subagent: 7,
            root: "/srv/app".to_owned(),
            started: 0,
            attempts: MAP_ATTEMPTS,
        });
        plugin.map_deep_wanted = true;
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let run = plugin
            .map_deep
            .as_ref()
            .unwrap_or_else(|| panic!("no pass was started: {:?}", plugin.error));
        assert!(
            run.subagent < plugin.agent.subagents.len(),
            "the pass points at a sub-agent that is not there"
        );
    }

    #[test]
    fn two_prompts_do_not_share_one_scroll_area() {
        // egui paints "Second use of ScrollArea ID …" over the pane in red when two areas end
        // up with one id, which is what a pinned copy of a prompt used to run into.
        let mut plugin = AiAgent::default();
        for text in ["first question", "second question"] {
            plugin.agent.turns.push(Turn::User {
                text: text.to_owned(),
                meta: UserMeta::default(),
            });
            plugin.agent.turns.push(Turn::Assistant {
                text: "an answer".to_owned(),
                stopped: false,
            });
        }
        let mut settings = serde_json::Map::new();
        let ctx = egui::Context::default();
        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        assert!(
            !rows.iter().any(|(_, _, text)| text.contains("use of")),
            "the pane paints an id clash: {rows:?}"
        );
    }

    #[test]
    fn assistant_messages_do_not_share_preformatted_widget_ids() {
        let mut plugin = AiAgent::default();
        let text = "```text\nfirst block\n```\n\n```text\nsecond block\n```\n\n| Name | State |\n| --- | --- |\n| api | up |";
        for _ in 0..2 {
            plugin.agent.turns.push(Turn::Assistant {
                text: text.to_owned(),
                stopped: false,
            });
        }
        let mut settings = serde_json::Map::new();
        let ctx = egui::Context::default();
        for _ in 0..2 {
            let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
            assert!(
                !rows.iter().any(|(_, _, text)| text.contains("use of")),
                "the pane paints an id clash: {rows:?}"
            );
        }
    }

    #[test]
    fn a_mapping_pass_says_how_long_it_has_been_running() {
        assert_eq!(elapsed_text(0), "0 s");
        assert_eq!(elapsed_text(9_500), "9 s");
        assert_eq!(elapsed_text(90_000), "1 min");
    }

    #[test]
    fn the_graph_popup_scans_the_root_the_host_finds() {
        let mut settings = serde_json::Map::new();
        settings.insert(MAP_KEY.to_owned(), a_scanned_map().to_json());
        let mut plugin = AiAgent::default();
        plugin.view = ChatView::Chat;
        plugin.agent.loaded.load([super::super::protocol::TOOL_ENV_SCAN], 0);
        let ctx = egui::Context::default();
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let tag = rows
            .iter()
            .find(|(_, _, text)| text == TOOLS_LABEL)
            .cloned()
            .expect("the Tools button is in the header");
        frame(&mut plugin, &mut settings, &ctx, click(tag));
        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let scan = rows
            .iter()
            .find(|(_, _, text)| text == "Scan")
            .cloned()
            .unwrap_or_else(|| panic!("the map popup offers Scan: {rows:?}"));
        // Scanning needs no folder: the host finds the project root itself, and a pane
        // without a session says so instead of asking for one.
        frame(&mut plugin, &mut settings, &ctx, click(scan));
        // The click arms the rebuild; the frame after it runs the scan.
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        assert_eq!(
            plugin.error.as_deref(),
            Some("The session is not connected.")
        );
        assert!(
            !settings.contains_key("envMapFolder"),
            "the pane keeps no folder of its own"
        );
    }

    #[test]
    fn a_mapping_answer_without_files_says_what_it_said() {
        let mut plugin = AiAgent::default();
        let mut settings = serde_json::Map::new();
        let ctx = egui::Context::default();
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        plugin.agent.map = super::super::map::EnvMap::parse(
            "/srv/app",
            1,
            "10 5 /srv/app/main.rs\n__wassh_symbols__\n",
        );
        let index = plugin.agent.begin_subagent("map the project", "map it", &[]);
        plugin.agent.subagents[index]
            .agent
            .turns
            .push(Turn::Assistant {
                text: "I had a look around.".to_owned(),
                stopped: false,
            });
        plugin.agent.subagents[index].end = Some(super::super::agent::SubagentEnd::Done);
        plugin.map_deep = Some(MapRun {
            subagent: index,
            root: "/srv/app".to_owned(),
            started: 0,
            attempts: MAP_ATTEMPTS,
        });
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        assert!(
            plugin.agent.turns.iter().any(|turn| matches!(
                turn,
                Turn::Notice(text)
                    if text.contains("described no files") && text.contains("I had a look around")
            )),
            "the pane says the pass described nothing, and what it said: {:?}",
            plugin.agent.turns
        );
        assert!(plugin.map_deep.is_none(), "the pass is over");
    }

    #[test]
    fn a_mapping_answer_without_files_is_asked_for_again() {
        const CHAT: &str = "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n\
                            data: [DONE]\n\n";
        const MODELS: &str = "{\"data\":[{\"id\":\"test-model\"}]}";
        let (base_url, _requests) = provider(CHAT, MODELS);
        let mut settings: serde_json::Map<String, Value> = [(
            PROVIDERS_KEY.to_owned(),
            json!([{ "id": "local", "name": "Local", "protocol": "openai",
                     "baseUrl": base_url, "models": ["test-model"] }]),
        )]
        .into_iter()
        .collect();
        let mut plugin = AiAgent::default();
        let ctx = egui::Context::default();
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        plugin.agent.map = super::super::map::EnvMap::parse(
            "/srv/app",
            1,
            "10 5 /srv/app/main.rs\n__wassh_symbols__\n",
        );
        let index = plugin.agent.begin_subagent("map the project", "map it", &[]);
        plugin.agent.subagents[index]
            .agent
            .turns
            .push(Turn::Assistant {
                text: "I had a look around.".to_owned(),
                stopped: false,
            });
        plugin.agent.subagents[index].end = Some(super::super::agent::SubagentEnd::Done);
        plugin.map_deep = Some(MapRun {
            subagent: index,
            root: "/srv/app".to_owned(),
            started: 0,
            attempts: 1,
        });
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let run = plugin
            .map_deep
            .as_ref()
            .unwrap_or_else(|| panic!("the pass gave up: {:?}", plugin.agent.turns));
        assert_eq!(run.attempts, 2, "the answer is asked for once more");
        assert!(
            plugin.agent.subagents[index].agent.phase.is_some(),
            "the model is asked again"
        );
        assert!(
            plugin
                .agent
                .subagents[index]
                .agent
                .turns
                .iter()
                .any(|turn| matches!(turn, Turn::User { text, .. } if text.contains("JSON object"))),
            "the sub-agent is told what was missing"
        );
    }

    #[test]
    fn the_oldest_chats_are_dropped_at_the_cap() {
        let mut plugin = AiAgent::default();
        for index in 0..(CONVERSATIONS_PER_HOST_MAX + 3) {
            plugin.agent.turns.push(Turn::User {
                text: format!("question {index}"),
                meta: UserMeta::default(),
            });
            // The chat that follows starts a moment later, so creation order is total.
            plugin.agent.now_ms = index as u64 + 1;
            plugin.begin_new_chat();
        }
        assert_eq!(plugin.chats.len(), CONVERSATIONS_PER_HOST_MAX);
        // The three oldest were dropped; the rest keep the order they were started in.
        assert_eq!(plugin.chats[0].created, 3);
        assert_eq!(
            plugin.chats.last().map(|chat| chat.created),
            Some((CONVERSATIONS_PER_HOST_MAX + 2) as u64)
        );
    }

    #[test]
    fn the_list_keeps_creation_order_when_a_chat_is_opened_again() {
        let mut plugin = AiAgent::default();
        for index in 0..3u64 {
            plugin.agent.turns.push(Turn::User {
                text: format!("question {index}"),
                meta: UserMeta::default(),
            });
            plugin.generated_title = Some(format!("digest {index}"));
            plugin.agent.now_ms = index + 1;
            plugin.begin_new_chat();
        }
        assert_eq!(plugin.chats.len(), 3);
        assert_eq!(plugin.chats[2].title, "digest 2");

        // Reopening the oldest and filing it again leaves it where it was created.
        plugin.open_chat(0);
        plugin.begin_new_chat();
        let titles: Vec<&str> = chat_order(&plugin.chats, None)
            .iter()
            .map(|&index| plugin.chats[index.unwrap()].title.as_str())
            .collect();
        assert_eq!(
            titles,
            ["digest 2", "digest 1", "digest 0"],
            "newest on top, and reopening a chat does not move it"
        );
    }

    #[test]
    fn the_open_chat_keeps_its_creation_place_in_the_list() {
        let mut plugin = AiAgent::default();
        for index in 0..3u64 {
            plugin.agent.turns.push(Turn::User {
                text: format!("question {index}"),
                meta: UserMeta::default(),
            });
            plugin.generated_title = Some(format!("digest {index}"));
            plugin.agent.now_ms = index + 1;
            plugin.begin_new_chat();
        }
        plugin.open_chat(0);
        assert_eq!(plugin.created, 0);
        assert_eq!(
            chat_order(&plugin.chats, Some(plugin.created)),
            [Some(1), Some(0), None],
            "the open oldest chat stays below the newer filed chats"
        );
    }

    #[test]
    fn a_title_taken_from_the_prompt_is_asked_for_again() {
        let mut settings = serde_json::Map::new();
        settings.insert(
            CONVERSATION_KEY.to_owned(),
            json!({
                "version": DATA_VERSION,
                "title": "New chat",
                "chats": [{
                    "title": "what is on the line",
                    "turns": [{ "role": "user", "text": "what is on the line" }],
                    "history": [{ "role": "user", "content": "what is on the line" }]
                }]
            }),
        );
        let mut plugin = AiAgent::default();
        draw(&mut plugin, &mut settings);
        assert_eq!(plugin.chats[0].title, "what is on the line");
        assert_eq!(
            plugin.chats[0].title_prompt.as_deref(),
            Some("what is on the line"),
            "the prompt is queued for a digest"
        );
    }

    /// A map with two files, as a scan would leave it.
    fn a_scanned_map() -> super::super::map::EnvMap {
        super::super::map::EnvMap::parse(
            "/srv/app",
            1_700_000_000_000,
            "1200 1700000000 /srv/app/src/main.rs\n\
             430 1700000001 /srv/app/src/lib.rs\n\
             __wassh_symbols__\n\
             /srv/app/src/lib.rs:4:pub fn run() {\n",
        )
    }

    #[test]
    fn the_prompt_carries_the_map_once_it_has_one() {
        let mut plugin = AiAgent::default();
        let mut settings = serde_json::Map::new();
        plugin.agent.map = a_scanned_map();
        plugin.agent.loaded.load([super::super::protocol::TOOL_ENV_FIND], 0);
        let with = AiAgent::prompt_text(&plugin.agent, &settings, "dev", "a test shell");
        assert!(with.contains(MAP_HEADING), "{with}");
        assert!(with.contains("/srv/app (2 files"), "{with}");
        assert!(with.contains("env_search ranks files"), "{with}");

        // An empty map says nothing rather than costing prompt room.
        plugin.agent.map.clear();
        let empty = AiAgent::prompt_text(&plugin.agent, &settings, "dev", "a test shell");
        assert!(!empty.contains(MAP_HEADING), "{empty}");
        settings.clear();
    }

    #[test]
    fn the_prompt_carries_the_host_setup_once_it_has_been_scanned() {
        let mut plugin = AiAgent::default();
        let mut settings = serde_json::Map::new();
        plugin.agent.loaded.load([super::super::protocol::TOOL_ENV_SCAN], 0);
        let without = AiAgent::prompt_text(&plugin.agent, &settings, "dev", "a test shell");
        assert!(
            !without.contains(SYSTEM_HEADING),
            "nothing scanned, nothing claimed: {without}"
        );

        plugin.agent.system = super::super::map::SystemFacts::parse(
            1,
            "__wassh_os__\nLinux 6.1\n__wassh_ports__\n:8080 nginx\n__wassh_units__\nnginx.service\n",
        );
        let with = AiAgent::prompt_text(&plugin.agent, &settings, "dev", "a test shell");
        assert!(with.contains(SYSTEM_HEADING), "{with}");
        assert!(with.contains(":8080 nginx"), "{with}");
        assert!(with.contains("nginx.service"), "{with}");
        settings.clear();
    }

    #[test]
    fn the_map_is_host_state_and_survives_a_reload() {
        let mut settings = serde_json::Map::new();
        settings.insert(MAP_KEY.to_owned(), a_scanned_map().to_json());
        let mut plugin = AiAgent::default();
        draw(&mut plugin, &mut settings);
        assert_eq!(plugin.agent.map.len(), 2, "the host's map came back");
        assert_eq!(plugin.agent.map.root, "/srv/app");

        // Forgetting a path is written back on the next frame, once.
        plugin.agent.map.forget("/srv/app/src/main.rs");
        draw(&mut plugin, &mut settings);
        assert_eq!(
            settings[MAP_KEY]["nodes"].as_array().map(Vec::len),
            Some(1),
            "the shorter map was stored"
        );
    }

    #[test]
    fn the_map_scope_popup_clears_the_map() {
        let mut settings = serde_json::Map::new();
        settings.insert(MAP_KEY.to_owned(), a_scanned_map().to_json());
        let mut plugin = AiAgent::default();
        plugin.view = ChatView::Chat;
        plugin
            .agent
            .loaded
            .load([super::super::protocol::TOOL_ENV_SCAN], 0);
        let ctx = egui::Context::default();
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let tag = rows
            .iter()
            .find(|(_, _, text)| text == TOOLS_LABEL)
            .cloned()
            .expect("the Tools button is in the header");
        assert!(
            rows.iter().any(|(_, _, text)| text == TOOLS_LABEL),
            "the header keeps the tools button: {rows:?}"
        );
        frame(&mut plugin, &mut settings, &ctx, click(tag));
        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        assert!(
            rows.iter().any(|(_, _, text)| text.contains("files under /srv/app")),
            "the popup does not describe the map: {rows:?}"
        );
        let clear = rows
            .iter()
            .find(|(_, _, text)| text == "Clear")
            .cloned()
            .expect("the map popup offers Clear");
        frame(&mut plugin, &mut settings, &ctx, click(clear));
        assert!(plugin.agent.map.is_empty(), "Clear did not empty the map");
        assert!(
            plugin.agent.loaded.holds(super::super::protocol::TOOL_ENV_SCAN),
            "clearing is not unloading"
        );
    }

    #[test]
    fn the_usage_bars_are_one_length_and_stay_inside_the_pane() {
        let mut settings = serde_json::Map::new();
        settings.insert(
            CONVERSATION_KEY.to_owned(),
            json!({
                "model": "llama3.1",
                "turns": [],
                "history": [],
                "chats": [{
                    "title": "a long chat",
                    "cwd": "/srv",
                    "model": "llama3.1",
                    "provider": "ollama",
                    "turns": [],
                    "history": [],
                    // Numbers as long as a chat that has been going for days.
                    "usage": [
                        { "at": 1, "input": 94421, "output": 300,
                          "system": 24701, "tools": 32491, "user": 5413,
                          "assistant": 80000, "toolResults": 24057,
                          "text": 250, "calls": 50, "estimated": false },
                        { "at": 2, "input": 90000, "output": 310,
                          "system": 24000, "tools": 32000, "user": 5000,
                          "assistant": 70000, "toolResults": 24000,
                          "text": 260, "calls": 50, "estimated": false }
                    ]
                }]
            }),
        );
        let mut plugin = AiAgent::default();
        plugin.view = ChatView::Stats(Some(0));
        let ctx = egui::Context::default();
        let width = 420.0;
        // The first frame sizes the pane; the second is the one that paints.
        frame_bodies(&mut plugin, &mut settings, &ctx, Vec::new(), width);
        let (texts, rects, _) = frame_bodies(&mut plugin, &mut settings, &ctx, Vec::new(), width);
        for (rect, text) in &texts {
            assert!(
                rect.right() <= width,
                "{text} runs past the pane: {rect:?}"
            );
        }
        for rect in &rects {
            assert!(rect.right() <= width + 0.5, "a box runs past the pane: {rect:?}");
        }
        // The seven bars share one track: they are the widest boxes as tall as a bar.
        let bars: Vec<egui::Rect> = rects
            .iter()
            .copied()
            .filter(|rect| (rect.height() - LEGEND_DOT_SIZE).abs() < 0.5)
            .collect();
        let widest = bars.iter().map(|rect| rect.width()).fold(0.0f32, f32::max);
        let tracks: Vec<egui::Rect> = bars
            .iter()
            .copied()
            .filter(|rect| (rect.width() - widest).abs() < 0.5)
            .collect();
        assert_eq!(tracks.len(), 7, "one track per breakdown row: {bars:?}");
        for track in &tracks {
            assert!(
                (track.left() - tracks[0].left()).abs() < 0.5
                    && (track.right() - tracks[0].right()).abs() < 0.5,
                "the bars are not one length: {tracks:?}"
            );
        }
        // And the chart is one stacked block, drawn where it was asked for.
        assert!(
            rects
                .iter()
                .any(|rect| (rect.height() - USAGE_CHART_HEIGHT).abs() < 0.5),
            "the chart is missing: {rects:?}"
        );
    }

    #[test]
    fn a_chat_card_opens_that_chats_usage() {
        let mut settings = serde_json::Map::new();
        settings.insert(
            CONVERSATION_KEY.to_owned(),
            json!({
                "model": "llama3.1",
                "turns": [],
                "history": [],
                "chats": [{
                    "title": "old chat",
                    "cwd": "/srv",
                    "model": "llama3.1",
                    "provider": "ollama",
                    "turns": [{ "role": "user", "text": "old chat" }],
                    "history": [],
                    "usage": [{
                        "at": 1, "input": 1200, "output": 300,
                        "system": 200, "tools": 600, "user": 100,
                        "assistant": 150, "toolResults": 150,
                        "text": 250, "calls": 50, "estimated": false
                    }]
                }]
            }),
        );
        let mut plugin = AiAgent::default();
        let ctx = egui::Context::default();
        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        // The card offers the way in…
        assert!(
            rows.iter().any(|(_, _, text)| text == USAGE_LABEL),
            "the card offers its numbers: {rows:?}"
        );
        // …and the view it opens draws that chat's numbers, not the open chat's.
        plugin.view = ChatView::Stats(Some(0));
        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        assert!(plugin.agent.turns.is_empty(), "the chat was not opened");
        assert!(
            rows.iter().any(|(_, _, text)| text.contains("Token usage")),
            "{rows:?}"
        );
        assert!(
            rows.iter().any(|(_, _, text)| text == "Requests"),
            "the totals are drawn: {rows:?}"
        );
        assert!(
            rows.iter().any(|(_, _, text)| text.contains("1200")),
            "the chat's own count is drawn: {rows:?}"
        );
    }

    #[test]
    fn stored_chats_survive_a_reload() {
        let mut settings = serde_json::Map::new();
        settings.insert(
            CONVERSATION_KEY.to_owned(),
            json!({
                "model": "llama3.1",
                "turns": [],
                "history": [],
                "chats": [
                    {
                        "title": "old chat",
                        "cwd": "/srv",
                        "model": "llama3.1",
                        "provider": "ollama",
                        "turns": [{ "role": "user", "text": "old chat" }],
                        "history": [{ "role": "user", "content": "old chat" }]
                    }
                ]
            }),
        );
        let mut plugin = AiAgent::default();
        draw(&mut plugin, &mut settings);
        assert_eq!(plugin.chats.len(), 1);
        // Read back from a file without a digest: the prompt names the chat again.
        assert_eq!(plugin.chats[0].title, "old chat");
        assert_eq!(plugin.chats[0].agent.cwd, "/srv");
        // The picker is painted.
        let painted = draw(&mut plugin, &mut settings);
        assert!(painted.iter().any(|text| text == "Chats"), "picker missing");
        // And it is written back.
        assert_eq!(
            settings[CONVERSATION_KEY]["chats"].as_array().map(Vec::len),
            Some(1)
        );
    }

    #[test]
    fn loaded_scopes_are_written_back_and_read_again() {
        let mut settings = serde_json::Map::new();
        settings.insert(
            CONVERSATION_KEY.to_owned(),
            json!({
                "model": "llama3.1",
                "turns": [],
                "history": [],
                "loaded": ["local_fs_grep_search", "not-a-tool"]
            }),
        );
        let mut plugin = AiAgent::default();
        draw(&mut plugin, &mut settings);
        assert!(plugin.agent.loaded.holds("local_fs_grep_search"));
        assert!(!plugin.agent.loaded.holds("not-a-tool"));
        // Written back by name, with the unknown one dropped.
        assert_eq!(
            settings[CONVERSATION_KEY]["loaded"],
            json!(["local_fs_grep_search"])
        );
    }

    #[test]
    fn the_tools_button_opens_the_loaded_tools_and_dropping_one_keeps_the_menu_open() {
        let mut plugin = AiAgent::default();
        plugin.view = ChatView::Chat;
        plugin
            .agent
            .loaded
            .load([super::super::protocol::TOOL_DEV_GREP], 0);
        let mut settings = serde_json::Map::new();
        let ctx = egui::Context::default();
        // The composer panel settles its height on the first frame.
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        assert!(
            rows.iter().any(|(_, _, text)| text == TOOLS_LABEL),
            "{rows:?}"
        );
        let button = rows
            .iter()
            .find(|(_, _, text)| text == TOOLS_LABEL)
            .cloned()
            .unwrap_or_else(|| panic!("no tools button in the header: {rows:?}"));
        frame(&mut plugin, &mut settings, &ctx, click(button));
        assert!(
            plugin.agent.loaded.holds(super::super::protocol::TOOL_DEV_GREP),
            "opening the list must not unload anything"
        );

        // The popup names the loaded tool and offers to drop it.
        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        assert!(
            rows.iter()
                .any(|(_, _, text)| text == super::super::protocol::TOOL_DEV_GREP),
            "the popup does not name the loaded tool: {rows:?}"
        );
        let drop = rows
            .iter()
            .find(|(_, _, text)| text == "Drop")
            .cloned()
            .unwrap_or_else(|| panic!("the popup offers no Drop: {rows:?}"));
        frame(&mut plugin, &mut settings, &ctx, click(drop));
        assert!(
            !plugin.agent.loaded.holds(super::super::protocol::TOOL_DEV_GREP),
            "Drop did nothing"
        );
        assert!(plugin.tools_popup.is_some(), "the popup closes only on a press outside");
    }

    #[test]
    fn the_include_buttons_stack_beside_the_prompt() {
        // Enough lines that the prompt box is taller than the button column: the column
        // must stay pinned to the box's top edge instead of being centred against it.
        let mut plugin = AiAgent {
            draft: "one\ntwo\nthree\nfour".to_owned(),
            ..AiAgent::default()
        };
        let mut settings = serde_json::Map::new();
        let ctx = egui::Context::default();
        // The composer panel settles its height on the first frame.
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let find = |want: &str| {
            rows.iter()
                .find(|(_, _, text)| text == want)
                .cloned()
                .unwrap_or_else(|| panic!("{want} is missing: {rows:?}"))
        };
        let attach = find(ATTACH_GLYPH);
        let terminal = find(TERMINAL_ATTACH_GLYPH);
        assert_eq!(
            attach.1, terminal.1,
            "the two include tools share one column: {attach:?} vs {terminal:?}"
        );
        assert!(
            terminal.0 > attach.0,
            "the terminal toggle is the lower one: {attach:?} vs {terminal:?}"
        );
        // The top button starts level with the box's first line of text.
        let prompt = find("one\ntwo\nthree\nfour");
        assert!(
            (attach.0 - prompt.0).abs() < 12,
            "the column is level with the prompt top: {attach:?} vs {prompt:?}"
        );
        assert!(
            (attach.1 - prompt.1).abs() < 60,
            "the column sits beside the prompt: {attach:?} vs {prompt:?}"
        );
    }

    #[test]
    fn a_narrow_pane_crops_the_dropdowns_instead_of_the_send_button() {
        let mut settings: serde_json::Map<String, Value> = [(
            PROVIDERS_KEY.to_owned(),
            json!([{ "id": "local", "name": "Local", "protocol": "openai",
                     "baseUrl": "http://127.0.0.1:1", "models": ["test-model"] }]),
        )]
        .into_iter()
        .collect();
        let mut plugin = AiAgent {
            draft: "hi".to_owned(),
            ..AiAgent::default()
        };
        let ctx = egui::Context::default();
        // The composer panel settles its height on the first frame.
        frame_at(&mut plugin, &mut settings, &ctx, Vec::new(), NARROW_PANE);
        let rows = frame_at(&mut plugin, &mut settings, &ctx, Vec::new(), NARROW_PANE);

        let send = rows
            .iter()
            .find(|(_, _, text)| text == "Send")
            .cloned()
            .expect("the narrow row still offers Send");
        assert!(
            (send.1 as f32) < NARROW_PANE,
            "Send was pushed out of the pane: {send:?}"
        );
        let provider = rows
            .iter()
            .find(|(_, _, text)| text == "Local")
            .cloned()
            .expect("the provider dropdown is still there");
        assert!(
            provider.1 < send.1,
            "Send stays to the right of the dropdowns: {provider:?} vs {send:?}"
        );
    }

    #[test]
    fn a_selection_outlives_the_text_scrolled_out_of_view() {
        /// Lines that fill the transcript, so it is scrolled to its newest text.
        const FILLER: usize = 60;
        /// Lines that arrive after the selection, pushing it out of view.
        const EXTRA: usize = 20;

        let mut plugin = AiAgent::default();
        plugin.view = ChatView::Chat;
        let lines = |count: usize, label: &str| {
            (1..=count)
                .map(|line| format!("{label} {line} of the reply"))
                .collect::<Vec<_>>()
                .join("\n\n")
        };
        plugin.agent.turns.push(Turn::Assistant {
            text: lines(FILLER, "line"),
            stopped: false,
        });
        let mut settings = serde_json::Map::new();
        let ctx = egui::Context::default();
        let mut rows = Vec::new();
        for _ in 0..3 {
            rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        }
        let at = |rows: &[(i32, i32, String)], want: &str| {
            let (y, x, _) = rows
                .iter()
                .find(|(_, _, text)| text == want)
                .cloned()
                .unwrap_or_else(|| panic!("{want:?} is not on screen: {rows:?}"));
            egui::pos2(x as f32 + 5.0, y as f32 + 5.0)
        };
        let press = |pos: egui::Pos2, pressed: bool| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        // From the first character of the top line to past the end of the bottom one, so
        // the whole of both lines is selected.
        let from = at(&rows, "line 50 of the reply") - egui::vec2(5.0, 0.0);
        let to = at(&rows, "line 58 of the reply") + egui::vec2(200.0, 0.0);
        frame(
            &mut plugin,
            &mut settings,
            &ctx,
            vec![egui::Event::PointerMoved(from), press(from, true)],
        );
        frame(
            &mut plugin,
            &mut settings,
            &ctx,
            vec![egui::Event::PointerMoved(to)],
        );
        frame(&mut plugin, &mut settings, &ctx, vec![press(to, false)]);
        let has_selection = || {
            ctx.plugin::<egui::text_selection::LabelSelectionState>()
                .lock()
                .has_selection()
        };
        assert!(has_selection(), "the drag selected no text");

        // A reply that arrives scrolls the transcript; the text the selection starts on
        // leaves the view, and the selection must survive it or it cannot be copied.
        plugin.agent.turns.push(Turn::Assistant {
            text: lines(EXTRA, "extra"),
            stopped: false,
        });
        let mut rows = Vec::new();
        for _ in 0..3 {
            rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        }
        assert!(
            rows.iter().any(|(_, _, text)| text.starts_with("extra ")),
            "the transcript did not scroll to the new text: {rows:?}"
        );
        let start = rows
            .iter()
            .find(|(_, _, text)| text == "line 50 of the reply")
            .map(|(y, _, _)| *y)
            .unwrap_or(i32::MIN);
        assert!(
            start < 0,
            "the selected text did not scroll out of view: {start}"
        );
        assert!(has_selection(), "scrolling dropped the selection");

        // And what it covers is what the copy chord puts on the clipboard.
        let (_, commands) = frame_commands(
            &mut plugin,
            &mut settings,
            &ctx,
            vec![egui::Event::Copy],
            WIDE_PANE,
        );
        let copied = commands
            .iter()
            .find_map(|command| match command {
                egui::OutputCommand::CopyText(text) => Some(text.clone()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("nothing was copied: {commands:?}"));
        assert!(
            copied.contains("line 50 of the reply") && copied.contains("line 57 of the reply"),
            "the copy lost the text the user selected: {copied:?}"
        );
    }

    #[test]
    fn the_sudo_card_names_the_command_and_takes_a_password() {
        let mut plugin = AiAgent::default();
        plugin.agent.phase = Some(Phase::Sudo {
            call: super::super::protocol::ApiToolCall {
                id: "c1".to_owned(),
                name: super::super::protocol::TOOL_RUN_SUDO.to_owned(),
                arguments: r#"{"command":"apt-get update"}"#.to_owned(),
            },
            command: "apt-get update".to_owned(),
            reason: Some("refresh the package lists".to_owned()),
        });
        let mut settings = serde_json::Map::new();
        let painted = draw(&mut plugin, &mut settings);
        let texts: Vec<&str> = painted.iter().map(String::as_str).collect();
        assert!(
            texts.contains(&"Sudo password required"),
            "the card is missing: {texts:?}"
        );
        assert!(
            texts.contains(&"apt-get update"),
            "the command is not shown: {texts:?}"
        );
        assert!(
            texts.contains(&"refresh the package lists"),
            "the reason is not shown: {texts:?}"
        );
        assert!(texts.contains(&"Continue"), "no way to go on: {texts:?}");
        assert!(texts.contains(&"Cancel"), "no way out: {texts:?}");
    }

    #[test]
    fn the_git_auth_card_takes_a_username_and_password() {
        let mut plugin = AiAgent::default();
        plugin.agent.phase = Some(Phase::GitAuth {
            call: super::super::protocol::ApiToolCall {
                id: "c1".to_owned(),
                name: super::super::protocol::TOOL_RUN_COMMAND.to_owned(),
                arguments: r#"{"command":"git push"}"#.to_owned(),
            },
            command: "git push origin main".to_owned(),
            retry: false,
        });
        let mut settings = serde_json::Map::new();
        let ctx = egui::Context::default();
        for _ in 0..3 {
            frame(&mut plugin, &mut settings, &ctx, Vec::new());
        }
        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let texts: Vec<&str> = rows.iter().map(|(_, _, text)| text.as_str()).collect();
        assert!(
            texts.contains(&"Git authentication required"),
            "the card is missing: {texts:?}"
        );
        assert!(
            texts.contains(&"git push origin main"),
            "the command is not shown: {texts:?}"
        );
        assert_eq!(
            plugin.git_focused.as_deref(),
            Some("git push origin main"),
            "the username field did not take the keyboard"
        );

        // Typing lands in the username field; Enter moves on to the password field.
        frame(
            &mut plugin,
            &mut settings,
            &ctx,
            vec![egui::Event::Text("alice".to_owned())],
        );
        assert_eq!(plugin.git_username, "alice");
        frame(&mut plugin, &mut settings, &ctx, key(egui::Key::Enter));
        frame(
            &mut plugin,
            &mut settings,
            &ctx,
            vec![egui::Event::Text("s3cret".to_owned())],
        );
        assert_eq!(
            plugin.git_password, "s3cret",
            "typing did not move to the password field"
        );
        frame(&mut plugin, &mut settings, &ctx, key(egui::Key::Enter));
        assert!(
            plugin.agent.git_auth_prompt().is_none(),
            "the card was not answered"
        );
        assert!(
            plugin.git_username.is_empty() && plugin.git_password.is_empty(),
            "the credentials were kept after the card closed"
        );
    }

    #[test]
    fn a_refused_sudo_password_comes_back_with_its_keyboard() {
        let mut plugin = AiAgent::default();
        let call = super::super::protocol::ApiToolCall {
            id: "c1".to_owned(),
            name: super::super::protocol::TOOL_RUN_SUDO.to_owned(),
            arguments: r#"{"command":"apt-get update"}"#.to_owned(),
        };
        plugin.agent.phase = Some(Phase::Sudo {
            call: call.clone(),
            command: "apt-get update".to_owned(),
            reason: None,
        });
        let mut settings = serde_json::Map::new();
        let ctx = egui::Context::default();
        for _ in 0..3 {
            frame(&mut plugin, &mut settings, &ctx, Vec::new());
        }
        // The user answers the first card; here the session is a stand-in, so the call is
        // answered rather than run, but the pane's bookkeeping is the same as on a host.
        plugin.sudo = "wrong".to_owned();
        frame(
            &mut plugin,
            &mut settings,
            &ctx,
            vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Default::default(),
            }],
        );
        assert!(plugin.agent.sudo_prompt().is_none(), "the card was not answered");

        // `sudo` refused it and the card is back with the reason. It has to take the
        // keyboard again: a field that never gets it takes typing nowhere, the button sends
        // an empty password, and the card returns for ever.
        plugin.agent.phase = Some(Phase::Sudo {
            call,
            command: "apt-get update".to_owned(),
            reason: Some(super::super::agent::SUDO_RETRY.to_owned()),
        });
        for _ in 0..3 {
            frame(&mut plugin, &mut settings, &ctx, Vec::new());
        }
        frame(
            &mut plugin,
            &mut settings,
            &ctx,
            vec![egui::Event::Text("hunter2".to_owned())],
        );
        assert_eq!(plugin.sudo, "hunter2", "typing did not reach the retry card");
    }

    #[test]
    fn answering_the_card_lets_the_next_one_take_the_keyboard() {
        let mut plugin = AiAgent::default();
        plugin.agent.phase = Some(Phase::Sudo {
            call: super::super::protocol::ApiToolCall {
                id: "c1".to_owned(),
                name: super::super::protocol::TOOL_RUN_SUDO.to_owned(),
                arguments: r#"{"command":"apt-get update"}"#.to_owned(),
            },
            command: "apt-get update".to_owned(),
            reason: None,
        });
        let mut settings = serde_json::Map::new();
        let ctx = egui::Context::default();
        for _ in 0..3 {
            frame(&mut plugin, &mut settings, &ctx, Vec::new());
        }
        assert_eq!(plugin.sudo_focused.as_deref(), Some("apt-get update"));
        plugin.sudo = "hunter2".to_owned();
        frame(
            &mut plugin,
            &mut settings,
            &ctx,
            vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Default::default(),
            }],
        );
        assert!(
            plugin.sudo_focused.is_none(),
            "the card kept the keyboard against the one that follows it"
        );
    }

    #[test]
    fn the_window_coming_back_hands_the_card_its_keyboard_again() {
        let mut plugin = AiAgent::default();
        plugin.sudo_focused = Some("apt-get update".to_owned());
        plugin.host_focused = Some("db-1".to_owned());
        plugin.window_focused = true;
        // A window still with the keyboard leaves the card alone: the user may have moved
        // to another field on purpose.
        plugin.note_window_focus(true);
        assert!(plugin.sudo_focused.is_some(), "a live window stole the guard");
        plugin.note_window_focus(false);
        assert!(
            plugin.sudo_focused.is_some(),
            "leaving the window alone changed nothing"
        );
        plugin.note_window_focus(true);
        assert!(
            plugin.sudo_focused.is_none() && plugin.host_focused.is_none(),
            "the card stayed deaf after the window came back"
        );
    }

    #[test]
    fn the_sudo_password_field_takes_the_keyboard_and_enter_sends_it() {
        let mut plugin = AiAgent::default();
        plugin.agent.phase = Some(Phase::Sudo {
            call: super::super::protocol::ApiToolCall {
                id: "c1".to_owned(),
                name: super::super::protocol::TOOL_RUN_SUDO.to_owned(),
                arguments: r#"{"command":"apt-get update"}"#.to_owned(),
            },
            command: "apt-get update".to_owned(),
            reason: None,
        });
        let mut settings = serde_json::Map::new();
        let ctx = egui::Context::default();
        // Focus must stay on the field the user sees: a card is also drawn once in a
        // throwaway measuring pass, and that copy must not keep the keyboard.
        for _ in 0..3 {
            frame(&mut plugin, &mut settings, &ctx, Vec::new());
            assert!(
                ctx.text_edit_focused(),
                "the password field did not hold the keyboard, so Enter reaches the shell"
            );
        }
        // What the user types lands in the field, so the card is the one holding the
        // keyboard rather than a copy of the field that was only measured.
        frame(
            &mut plugin,
            &mut settings,
            &ctx,
            vec![egui::Event::Text("hunter2".to_owned())],
        );
        assert_eq!(plugin.sudo, "hunter2", "the keyboard was not on the field");
        frame(
            &mut plugin,
            &mut settings,
            &ctx,
            vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Default::default(),
            }],
        );
        assert!(
            plugin.sudo.is_empty(),
            "Enter did not send the password: sudo={} focused={:?} error={:?}",
            plugin.agent.sudo_prompt().is_some(),
            plugin.sudo_focused,
            plugin.error
        );
        // The key that submitted the card must not be left for the shell: the pane stops
        // holding the keyboard as soon as the field answers, and whatever the frame still
        // carries is what the host types into the terminal.
        assert_eq!(
            wassh_ui::collect_terminal_input(&ctx, false),
            Vec::new(),
            "the Enter that sent the password was forwarded to the shell"
        );
    }

    #[test]
    fn the_web_and_knowledge_settings_reach_the_tools() {
        let mut plugin = AiAgent::default();
        let mut settings = serde_json::Map::new();
        settings.insert(SETTING_WEB_SEARCH_PROVIDER.to_owned(), json!("duckduckgo"));
        // A key left in the settings map is ignored: the vault is the only
        // place a secret is read from.
        settings.insert(SETTING_WEB_SEARCH_KEY.to_owned(), json!("plain-text"));
        settings.insert(SETTING_RAG_FOLDER.to_owned(), json!("/docs"));
        settings.insert(SETTING_HOST_RAG_FOLDER.to_owned(), json!("/srv/docs"));
        let secrets = [(SETTING_WEB_SEARCH_KEY.to_owned(), "secret".to_owned())]
            .into_iter()
            .collect();
        draw_with_secrets(&mut plugin, &mut settings, &secrets);
        assert_eq!(
            plugin.agent.tools.web_provider.as_deref(),
            Some("duckduckgo")
        );
        assert_eq!(plugin.agent.tools.web_key.as_deref(), Some("secret"));
        assert_eq!(plugin.agent.tools.rag_folders, ["/docs", "/srv/docs"]);
        assert!(
            plugin.agent.tools.embed.is_none(),
            "no embedding model configured"
        );
    }

    #[test]
    fn a_message_typed_during_a_run_joins_the_conversation_instead_of_queueing() {
        let mut settings = local_provider();
        let (mut plugin, _worker) = busy_pane();
        let ctx = egui::Context::default();
        // A typed message turns the footer's Stop into Send.
        plugin.draft = "and check /etc".to_owned();
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        assert!(
            !rows.iter().any(|(_, _, text)| text == "Stop"),
            "Stop has no room beside a message: {rows:?}"
        );
        let send = rows
            .iter()
            .find(|(_, _, text)| text == "Send")
            .cloned()
            .unwrap_or_else(|| panic!("the composer has no Send button: {rows:?}"));

        frame(&mut plugin, &mut settings, &ctx, click(send));

        // The message joined the running conversation: it is a turn, and the provider
        // history waits for the reply that is still coming.
        assert!(
            matches!(
                plugin.agent.turns.last(),
                Some(Turn::User { text, .. }) if text == "and check /etc"
            ),
            "the message was dropped: {:?}",
            plugin.agent.turns
        );
        assert!(plugin.queued.is_empty(), "Enter and Send inject, they queue");
        assert_eq!(
            plugin.agent.history.len(),
            1,
            "history: {:?}",
            plugin.agent.history
        );
        assert!(plugin.draft.is_empty(), "the composer is ready for the next");
    }

    #[test]
    fn alt_enter_holds_the_message_back_until_the_run_is_over() {
        let mut settings = local_provider();
        let (mut plugin, _worker) = busy_pane();
        let ctx = egui::Context::default();
        // The composer settles its height on the first frame; clicking the empty prompt
        // is what focuses the text area for the key press.
        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let hint = rows
            .iter()
            .find(|(_, _, text)| text == "Ask the agent…")
            .cloned()
            .unwrap_or_else(|| panic!("the prompt has no hint: {rows:?}"));
        frame(&mut plugin, &mut settings, &ctx, click(hint));
        plugin.draft = "second opinion".to_owned();
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        frame(&mut plugin, &mut settings, &ctx, alt_enter());

        let queued = plugin
            .queued
            .first()
            .unwrap_or_else(|| panic!("Alt+Enter queues the message: {:?}", plugin.agent.turns));
        assert_eq!(queued.text, "second opinion");
        assert!(
            plugin.agent.turns.iter().all(
                |turn| !matches!(turn, Turn::User { text, .. } if text.contains("second opinion"))
            ),
            "a queued message does not join the conversation yet: {:?}",
            plugin.agent.turns
        );
        assert!(
            frame(&mut plugin, &mut settings, &ctx, Vec::new())
                .iter()
                .any(|(_, _, text)| text == "Queued"),
            "nothing shows what waits its turn"
        );
    }

    #[test]
    fn queued_follow_ups_stay_with_their_chat_when_switching() {
        let (mut plugin, _worker) = busy_pane();
        let waiting = vec![
            Queued {
                text: "check this screenshot".to_owned(),
                message: "check this screenshot\n\nTerminal context".to_owned(),
                meta: UserMeta {
                    attachments: 1,
                    terminal: true,
                },
                images: vec![ImagePart {
                    media_type: "image/png".to_owned(),
                    data: b"screenshot".to_vec(),
                }],
            },
            Queued {
                text: "second follow-up".to_owned(),
                message: "second follow-up".to_owned(),
                meta: UserMeta::default(),
                images: Vec::new(),
            },
        ];
        plugin.queued = waiting.clone();

        plugin.begin_new_chat();
        assert!(plugin.queued.is_empty(), "a new chat starts without a queue");
        assert!(plugin.agent.push_user("other chat", UserMeta::default()));

        plugin.open_chat(0);
        assert_eq!(
            plugin.queued, waiting,
            "the original queue is restored in order"
        );
        plugin.open_chat(0);
        assert!(
            plugin.queued.is_empty(),
            "the other chat does not inherit the queue"
        );
        plugin.open_chat(0);
        assert_eq!(plugin.queued, waiting, "switching away still keeps the queue");
    }

    #[test]
    fn a_second_queued_message_waits_behind_the_first() {
        let mut settings = local_provider();
        let (mut plugin, _worker) = busy_pane();
        let ctx = egui::Context::default();
        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let hint = rows
            .iter()
            .find(|(_, _, text)| text == "Ask the agent…")
            .cloned()
            .expect("the prompt has a hint");
        frame(&mut plugin, &mut settings, &ctx, click(hint));
        for text in ["second opinion", "third opinion"] {
            // Typed rather than assigned, so the caret sits where a writer's would.
            frame(
                &mut plugin,
                &mut settings,
                &ctx,
                vec![egui::Event::Text(text.to_owned())],
            );
            frame(&mut plugin, &mut settings, &ctx, alt_enter());
        }
        let waiting = |plugin: &AiAgent| {
            plugin
                .queued
                .iter()
                .map(|queued| queued.text.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            waiting(&plugin),
            ["second opinion", "third opinion"],
            "both messages wait, in the order they were written"
        );
        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        for text in ["second opinion", "third opinion"] {
            assert!(
                rows.iter().any(|(_, _, line)| line == text),
                "the strip does not show {text}: {rows:?}"
            );
        }

        // Editing the second row takes that message back to the composer, not the first.
        let edits: Vec<_> = rows
            .iter()
            .filter(|(_, _, text)| text == "Edit")
            .cloned()
            .collect();
        assert_eq!(edits.len(), 2, "every queued message has its own Edit: {rows:?}");
        frame(&mut plugin, &mut settings, &ctx, click(edits[1].clone()));
        assert_eq!(plugin.draft, "third opinion");
        assert_eq!(waiting(&plugin), ["second opinion"]);

        // The run ends: the message in front goes out, the rest keeps waiting.
        plugin.draft.clear();
        plugin.queued.push(Queued {
            text: "third opinion".to_owned(),
            message: "third opinion".to_owned(),
            meta: UserMeta::default(),
            images: Vec::new(),
        });
        plugin.agent.phase = None;
        plugin.agent.needs_reply = false;
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        assert!(
            plugin
                .agent
                .turns
                .iter()
                .any(|turn| matches!(turn, Turn::User { text, .. } if text == "second opinion")),
            "the first message went out: {:?}",
            plugin.agent.turns
        );
        assert_eq!(
            waiting(&plugin),
            ["third opinion"],
            "the second message still waits its turn"
        );
    }

    /// Alt, held for a queue.
    fn alt() -> egui::Modifiers {
        egui::Modifiers {
            alt: true,
            ..Default::default()
        }
    }

    /// Alt+Enter, which holds a message back until the run in flight is over.
    fn alt_enter() -> Vec<egui::Event> {
        let alt = alt();
        vec![
            egui::Event::ModifiersChanged(alt),
            egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: alt,
            },
        ]
    }

    #[test]
    fn shift_enter_writes_a_newline_instead_of_sending() {
        let mut settings = local_provider();
        let (mut plugin, _worker) = busy_pane();
        let ctx = egui::Context::default();
        // The composer settles its height on the first frame; clicking the empty prompt
        // is what focuses the text area for the key press.
        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let hint = rows
            .iter()
            .find(|(_, _, text)| text == "Ask the agent…")
            .cloned()
            .unwrap_or_else(|| panic!("the prompt has no hint: {rows:?}"));
        frame(&mut plugin, &mut settings, &ctx, click(hint));
        plugin.draft = "first line".to_owned();
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let turns = plugin.agent.turns.len();

        let shift = egui::Modifiers {
            shift: true,
            ..Default::default()
        };
        frame(
            &mut plugin,
            &mut settings,
            &ctx,
            vec![
                egui::Event::ModifiersChanged(shift),
                egui::Event::Key {
                    key: egui::Key::Enter,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: shift,
                },
            ],
        );

        assert!(
            plugin.draft.contains('\n'),
            "Shift+Enter must start a new line: {:?}",
            plugin.draft
        );
        assert_eq!(
            plugin.draft.replace('\n', ""),
            "first line",
            "the typed line is still there: {:?}",
            plugin.draft
        );
        assert!(plugin.queued.is_empty(), "Shift+Enter does not queue");
        assert_eq!(
            plugin.agent.turns.len(),
            turns,
            "Shift+Enter does not send a turn"
        );
    }

    /// The settings of a pane with one OpenAI-compatible provider that never answers.
    fn local_provider() -> serde_json::Map<String, Value> {        const MODELS: &str = "{\"data\":[{\"id\":\"test-model\"}]}";
        let (base_url, _requests) = provider("", MODELS);
        [(
            PROVIDERS_KEY.to_owned(),
            json!([{ "id": "local", "name": "Local", "protocol": "openai",
                     "baseUrl": base_url, "models": ["test-model"] }]),
        )]
        .into_iter()
        .collect()
    }

    /// A pane whose model is mid-answer; the returned sender keeps the run going.
    fn busy_pane() -> (AiAgent, std::sync::mpsc::Sender<crate::ai_agent::StreamEvent>) {
        let mut plugin = AiAgent::default();
        assert!(plugin.agent.push_user("first", UserMeta::default()));
        plugin.agent.turns.push(Turn::Assistant {
            text: String::new(),
            stopped: false,
        });
        let (worker, events) = std::sync::mpsc::channel();
        plugin.agent.phase = Some(Phase::Streaming { turn: 1, events });
        (plugin, worker)
    }

    fn filed_test_agent() -> Agent {
        let mut agent = Agent::new();
        agent.cwd = "/srv".to_owned();
        assert!(agent.push_user("older question", UserMeta::default()));
        agent
    }

    #[test]
    fn panels_on_one_host_share_chats_and_keep_their_own_open_chat() {
        let shared = std::rc::Rc::new(std::cell::RefCell::new(SharedChats::default()));
        let mut settings_a = serde_json::Map::new();
        let mut settings_b = serde_json::Map::new();
        let mut first = AiAgent::default();
        first.created = 10;
        first.agent.turns.push(Turn::User {
            text: "first question".to_owned(),
            meta: UserMeta::default(),
        });
        let mut context = undrawn(&mut settings_a, SessionStatus::Connected);
        context.shared_chats = Some(std::rc::Rc::clone(&shared));
        first.poll(&mut context);
        assert!(
            std::rc::Rc::ptr_eq(&first.agent.plans, &shared.borrow().plans),
            "the panel did not take the host's plan store"
        );
        assert_eq!(
            shared.borrow().records.len(),
            1,
            "the first panel did not publish its chat"
        );

        let mut second = AiAgent::default();
        let mut context = undrawn(&mut settings_b, SessionStatus::Connected);
        context.shared_chats = Some(std::rc::Rc::clone(&shared));
        second.poll(&mut context);
        assert_eq!(
            second.chats.len(),
            1,
            "the other panel did not see the shared chat"
        );
        assert_eq!(second.chats[0].created, 10);

        // Both panels can have different chats open: the second opens the filed chat
        // while the first starts a new one.
        second.open_chat(0);
        assert_eq!(second.created, 10);
        first.begin_new_chat();
        first.created = 20;
        first.agent.turns.push(Turn::User {
            text: "second question".to_owned(),
            meta: UserMeta::default(),
        });
        let mut context = undrawn(&mut settings_a, SessionStatus::Connected);
        context.shared_chats = Some(std::rc::Rc::clone(&shared));
        first.poll(&mut context);

        let mut context = undrawn(&mut settings_b, SessionStatus::Connected);
        context.shared_chats = Some(std::rc::Rc::clone(&shared));
        second.poll(&mut context);
        assert_eq!(first.created, 20, "the first panel kept its own open chat");
        assert_eq!(second.created, 10, "the second panel kept its own open chat");
        assert!(
            shared.borrow().records.contains_key(&20),
            "the new chat was not shared"
        );
        assert_eq!(
            second.chats.iter().find(|chat| chat.created == 20).map(|chat| chat.title.as_str()),
            Some("second question"),
            "the second panel did not list the first panel's new chat"
        );
        assert_eq!(
            settings_b[CONVERSATION_KEY]["chats"][0]["created"],
            json!(20),
            "the second panel did not save the first panel's chat"
        );
        assert_eq!(
            settings_a[CONVERSATION_KEY]["chats"][0]["created"],
            json!(10),
            "the first panel did not save the chat the second panel opened"
        );

        // Renaming a chat in one panel reaches the other panel's list.
        second.generated_title = Some("Renamed".to_owned());
        let mut context = undrawn(&mut settings_b, SessionStatus::Connected);
        context.shared_chats = Some(std::rc::Rc::clone(&shared));
        second.poll(&mut context);
        let mut context = undrawn(&mut settings_a, SessionStatus::Connected);
        context.shared_chats = Some(std::rc::Rc::clone(&shared));
        first.poll(&mut context);
        assert_eq!(
            first
                .chats
                .iter()
                .find(|chat| chat.created == 10)
                .map(|chat| chat.title.as_str()),
            Some("Renamed"),
            "the first panel did not see the rename"
        );
    }

    #[test]
    fn two_main_replies_finish_in_their_own_chats() {
        let (mut plugin, first) = busy_pane();
        let mut settings = serde_json::Map::new();
        let ctx = egui::Context::default();
        let button = frame(&mut plugin, &mut settings, &ctx, Vec::new())
            .into_iter()
            .find(|(_, _, label)| label == NEW_CHAT_LABEL)
            .expect("a running chat still offers New chat");
        plugin.agent.session_allow.push("first chat only".to_owned());
        frame(&mut plugin, &mut settings, &ctx, click(button));
        assert!(plugin.agent.session_allow.is_empty());
        assert!(plugin.chats[0].agent.busy());

        let (second_chat, second) = busy_pane();
        plugin.replace_agent(second_chat.agent);
        assert!(plugin.agent.busy());

        for (worker, text) in [(first, "first reply"), (second, "second reply")] {
            worker
                .send(crate::ai_agent::StreamEvent::Done(
                    super::super::protocol::Completion {
                        text: text.to_owned(),
                        ..Default::default()
                    },
                ))
                .expect("chat still holds its stream receiver");
        }
        let mut context = undrawn(&mut settings, SessionStatus::Connected);
        plugin.poll(&mut context);
        assert!(!plugin.agent.busy());
        assert!(
            matches!(plugin.agent.turns.last(), Some(Turn::Assistant { text, .. }) if text == "second reply")
        );
        assert!(!plugin.chats[0].agent.busy());
        assert_eq!(
            context.settings[CONVERSATION_KEY]["chats"][0]["turns"][1]["text"],
            "first reply"
        );
        plugin.open_chat(0);
        assert!(
            matches!(plugin.agent.turns.last(), Some(Turn::Assistant { text, .. }) if text == "first reply")
        );
        assert_eq!(plugin.agent.session_allow, ["first chat only"]);
    }

    /// A click in the middle of the pane's back button, which is drawn rather than typed.
    fn click_back() -> Vec<egui::Event> {
        click_events(egui::Pos2::new(
            BACK_BUTTON_SIZE / 2.0,
            BACK_BUTTON_SIZE / 2.0,
        ))
    }

    /// A click in the middle of a painted text.
    fn click(row: (i32, i32, String)) -> Vec<egui::Event> {
        let pos = egui::Pos2::new(row.1 as f32 + 4.0, row.0 as f32 + 4.0);
        vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: Default::default(),
            },
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: Default::default(),
            },
        ]
    }

    #[test]
    fn the_allow_rules_default_to_the_shipped_safe_list() {
        let mut plugin = AiAgent::default();
        let mut settings = serde_json::Map::new();
        draw(&mut plugin, &mut settings);
        assert_eq!(plugin.agent.app_allow.len(), SAFE_RULES.len());
        assert!(plugin.agent.app_allow.contains(&"ls*".to_owned()));
        // A configured list replaces the defaults.
        settings.insert(
            SETTING_DEFAULT_ALLOW_RULES.to_owned(),
            json!(["uptime", "date"]),
        );
        let mut plugin = AiAgent::default();
        draw(&mut plugin, &mut settings);
        assert_eq!(plugin.agent.app_allow, ["uptime", "date"]);
    }

    #[test]
    fn the_pane_turns_a_spawn_into_a_running_subagent() {
        let mut plugin = AiAgent::default();
        plugin.providers.push(ProviderConfig {
            id: "one".to_owned(),
            name: "First".to_owned(),
            protocol: Protocol::Openai,
            base_url: "https://one/v1".to_owned(),
            models: vec!["m".to_owned()],
            embedding_model: None,
        });
        plugin.model = "m".to_owned();
        plugin.agent.turns.push(Turn::User {
            text: "delegate the log check".to_owned(),
            meta: UserMeta::default(),
        });
        let call = super::super::protocol::ApiToolCall {
            id: "c1".to_owned(),
            name: super::super::protocol::TOOL_SPAWN_SUBAGENT.to_owned(),
            arguments: r#"{"title":"check the logs","prompt":"Find the failing unit."}"#.to_owned(),
        };
        // The model asks for a spawn in its reply.
        plugin.agent.turns.push(Turn::Assistant {
            text: String::new(),
            stopped: false,
        });
        let (sender, events) = std::sync::mpsc::channel();
        plugin.agent.phase = Some(Phase::Streaming { turn: 1, events });
        sender
            .send(crate::ai_agent::StreamEvent::Done(
                super::super::protocol::Completion {
                    text: String::new(),
                    tool_calls: vec![call],
                    ..super::super::protocol::Completion::default()
                },
            ))
            .expect("send");
        let mut session: Option<&mut dyn crate::plugin::SessionAccess> = None;
        plugin.agent.poll(&mut session);
        assert!(plugin.agent.spawning(), "the pane has to build the request");

        let settings = serde_json::Map::new();
        plugin.launch_spawn(&mut session, &settings, "dev", "a test shell");

        assert_eq!(plugin.agent.subagents.len(), 1);
        let sub = &plugin.agent.subagents[0];
        assert_eq!(sub.id, "sub-1");
        assert!(sub.running());
        assert!(
            matches!(sub.agent.phase, Some(Phase::Streaming { .. })),
            "the sub-agent is answering on its own"
        );
        assert!(!plugin.agent.spawning());
        let answered = plugin
            .agent
            .turns
            .iter()
            .find_map(|turn| match turn {
                Turn::Tool { output, failed, .. } => Some((output.clone(), *failed)),
                _ => None,
            })
            .expect("the spawn call is answered");
        assert!(!answered.1, "{}", answered.0);
        assert!(answered.0.contains("sub-1"), "{}", answered.0);
        assert!(plugin.agent.needs_reply, "the main run goes on");
    }

    /// A pane whose only chat is filed, with one finished sub-agent under it.
    fn filed_chat_with_a_subagent() -> AiAgent {
        let mut plugin = AiAgent::default();
        plugin.agent.turns.push(Turn::User {
            text: "delegate the log check".to_owned(),
            meta: UserMeta::default(),
        });
        let index = plugin
            .agent
            .begin_subagent("check the logs", "Find the failing unit.", &[]);
        plugin.agent.subagents[index]
            .agent
            .turns
            .push(Turn::Assistant {
                text: "api.service is failing".to_owned(),
                stopped: false,
            });
        plugin.agent.subagents[index].end = Some(SubagentEnd::Done);
        plugin.begin_new_chat();
        plugin
    }

    #[test]
    fn a_filed_chats_subagents_open_from_its_note() {
        let mut plugin = filed_chat_with_a_subagent();
        let mut settings = serde_json::Map::new();
        let ctx = egui::Context::default();
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        frame(&mut plugin, &mut settings, &ctx, click_back());
        assert_eq!(plugin.view, ChatView::List);

        // The card says how many sub-agents there are and lists none of them yet.
        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        assert!(
            !rows
                .iter()
                .any(|(_, _, text)| text == "\u{21b3} check the logs"),
            "a sub-agent card is listed before it is asked for: {rows:?}"
        );
        let note = rows
            .iter()
            .find(|(_, _, text)| text == "1 sub-agent")
            .cloned()
            .unwrap_or_else(|| panic!("the chat does not name its sub-agents: {rows:?}"));
        frame(&mut plugin, &mut settings, &ctx, click(note));
        assert_eq!(
            plugin.view,
            ChatView::List,
            "the note expands the card instead of opening the chat"
        );

        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let row = rows
            .iter()
            .find(|(_, _, text)| text == "\u{21b3} check the logs")
            .cloned()
            .unwrap_or_else(|| panic!("the sub-agent is not listed after the note: {rows:?}"));
        frame(&mut plugin, &mut settings, &ctx, click(row));
        assert_eq!(
            plugin.view,
            ChatView::Subagent(0),
            "the row brings the sub-agent forward"
        );

        let drawn = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let texts: Vec<&str> = drawn.iter().map(|(_, _, text)| text.as_str()).collect();
        assert!(texts.contains(&SUBAGENT_VIEW_NOTICE), "{texts:?}");
        assert!(
            texts
                .iter()
                .any(|text| text.contains("api.service is failing")),
            "the sub-agent's transcript is shown: {texts:?}"
        );

        // Back returns to the chat that owns it rather than to the list.
        frame(&mut plugin, &mut settings, &ctx, click_back());
        assert_eq!(plugin.view, ChatView::Chat);
        frame(&mut plugin, &mut settings, &ctx, click_back());
        assert_eq!(plugin.view, ChatView::List);

        // The note folds them away again, and the card still opens the chat.
        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let note = rows
            .iter()
            .find(|(_, _, text)| text == "1 sub-agent")
            .cloned()
            .expect("the note is still there");
        frame(&mut plugin, &mut settings, &ctx, click(note));
        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        assert!(
            !rows
                .iter()
                .any(|(_, _, text)| text == "\u{21b3} check the logs"),
            "the note did not hide the sub-agent cards: {rows:?}"
        );
        let stats = rows
            .iter()
            .find(|(_, _, text)| text.starts_with("1 turn"))
            .cloned()
            .expect("the card keeps its stats line");
        frame(&mut plugin, &mut settings, &ctx, click(stats));
        assert_eq!(
            plugin.view,
            ChatView::Chat,
            "the card opens the chat it belongs to"
        );
    }

    #[test]
    fn a_chats_subagents_open_from_the_chat_itself() {
        let mut plugin = AiAgent::default();
        plugin.view = ChatView::Chat;
        plugin.agent.turns.push(Turn::User {
            text: "delegate the log check".to_owned(),
            meta: UserMeta::default(),
        });
        let index = plugin.agent.begin_subagent("check the logs", "Find the failing unit.", &[]);
        plugin.agent.subagents[index]
            .agent
            .turns
            .push(Turn::Assistant {
                text: "api.service is failing".to_owned(),
                stopped: false,
            });
        plugin.agent.subagents[index].end = Some(SubagentEnd::Done);
        let mut settings = serde_json::Map::new();
        let ctx = egui::Context::default();
        // The header settles its layout on the first frame.
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let button = rows
            .iter()
            .find(|(_, _, text)| text == "1 sub-agent")
            .cloned()
            .unwrap_or_else(|| panic!("the chat offers no way into its sub-agents: {rows:?}"));
        frame(&mut plugin, &mut settings, &ctx, click(button));
        assert_eq!(
            plugin.view,
            ChatView::Chat,
            "the count opens the list of sub-agents, not one of their transcripts"
        );

        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let sub = rows
            .iter()
            .find(|(_, _, text)| text == "\u{21b3} check the logs")
            .cloned()
            .unwrap_or_else(|| panic!("the popup lists no sub-agent: {rows:?}"));
        frame(&mut plugin, &mut settings, &ctx, click(sub));
        assert_eq!(
            plugin.view,
            ChatView::Subagent(0),
            "the row does not open the sub-agent"
        );
        assert!(plugin.subagents_popup.is_none(), "the popup stayed up");

        // Back returns to the chat that started it.
        frame(&mut plugin, &mut settings, &ctx, click_back());
        assert_eq!(plugin.view, ChatView::Chat);
    }

    #[test]
    fn a_spawn_cards_name_opens_the_subagent_it_started() {
        let mut plugin = AiAgent::default();
        plugin.view = ChatView::Chat;
        plugin.agent.turns.push(Turn::User {
            text: "delegate the log check".to_owned(),
            meta: UserMeta::default(),
        });
        let index = plugin.agent.begin_subagent("check the logs", "find it", &[]);
        let id = plugin.agent.subagents[index].id.clone();
        let call = super::super::protocol::ApiToolCall {
            id: "c1".to_owned(),
            name: super::super::protocol::TOOL_SPAWN_SUBAGENT.to_owned(),
            arguments: r#"{"title":"check the logs","prompt":"find it"}"#.to_owned(),
        };
        plugin.agent.turns.push(Turn::Tool {
            name: call.name.clone(),
            label: super::super::agent::call_label(&call),
            // What the pane writes back for a spawn that started.
            output: format!("Started sub-agent \"check the logs\" ({id}). Its work is listed."),
            failed: false,
        });
        let mut settings = serde_json::Map::new();
        let ctx = egui::Context::default();
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let name = rows
            .iter()
            .find(|(_, _, text)| text == "check the logs")
            .cloned()
            .unwrap_or_else(|| panic!("the card does not name the sub-agent: {rows:?}"));
        frame(&mut plugin, &mut settings, &ctx, click(name));
        assert_eq!(
            plugin.view,
            ChatView::Subagent(0),
            "the name does not open the sub-agent"
        );

        // A call that started nothing is a plain label, with nothing to open.
        plugin.view = ChatView::Chat;
        plugin.agent.turns.pop();
        plugin.agent.turns.push(Turn::Tool {
            name: call.name.clone(),
            label: super::super::agent::call_label(&call),
            output: "No model is configured, so the sub-agent cannot start.".to_owned(),
            failed: true,
        });
        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        assert!(
            rows.iter().any(|(_, _, text)| text == "spawn check the logs"),
            "a failed spawn is not spelled out in one label: {rows:?}"
        );
    }

    #[test]
    fn a_chat_without_subagents_offers_no_subagent_button() {
        let mut plugin = AiAgent::default();
        plugin.view = ChatView::Chat;
        plugin.agent.turns.push(Turn::User {
            text: "a question".to_owned(),
            meta: UserMeta::default(),
        });
        let mut settings = serde_json::Map::new();
        let ctx = egui::Context::default();
        frame(&mut plugin, &mut settings, &ctx, Vec::new());
        let rows = frame(&mut plugin, &mut settings, &ctx, Vec::new());
        assert!(
            !rows
                .iter()
                .any(|(_, _, text)| text.ends_with(" sub-agent") || text.ends_with(" sub-agents")),
            "a chat with no sub-agents offers a button for them: {rows:?}"
        );
    }

    #[test]
    fn stop_takes_the_main_run_first_and_the_subagents_second() {
        let (mut plugin, _worker) = busy_pane();
        assert_eq!(plugin.action_state(false), ActionState::StopMain);
        let index = plugin.agent.begin_subagent("check", "do it", &[]);
        // A stream still open keeps the sub-agent working after the main run stops.
        let (_sender, events) = std::sync::mpsc::channel();
        plugin.agent.subagents[index]
            .agent
            .turns
            .push(Turn::Assistant {
                text: String::new(),
                stopped: false,
            });
        plugin.agent.subagents[index].agent.phase = Some(Phase::Streaming { turn: 1, events });

        plugin.agent.stop();
        assert_eq!(
            plugin.action_state(false),
            ActionState::StopSubagents,
            "the button stays on to stop what is left"
        );
        assert_eq!(plugin.agent.stop_subagents(), 1);
        assert_eq!(plugin.action_state(false), ActionState::Send);
        // A typed message sends again.
        assert_eq!(plugin.action_state(true), ActionState::Send);
    }

    #[test]
    fn subagents_survive_a_reload_with_their_transcript() {
        let mut settings = serde_json::Map::new();
        let mut plugin = AiAgent::default();
        plugin.agent.turns.push(Turn::User {
            text: "delegate the log check".to_owned(),
            meta: UserMeta::default(),
        });
        let index = plugin
            .agent
            .begin_subagent("check the logs", "Find the failing unit.", &[]);
        plugin.agent.subagents[index]
            .agent
            .turns
            .push(Turn::Assistant {
                text: "api.service is failing".to_owned(),
                stopped: false,
            });
        plugin.agent.subagents[index].end = Some(SubagentEnd::Done);
        draw(&mut plugin, &mut settings);
        assert_eq!(
            settings[CONVERSATION_KEY]["subagents"][0]["title"],
            "check the logs"
        );

        let mut reloaded = AiAgent::default();
        draw(&mut reloaded, &mut settings);
        assert_eq!(reloaded.agent.subagents.len(), 1);
        assert_eq!(reloaded.agent.subagents[0].title, "check the logs");
        assert_eq!(reloaded.agent.subagents[0].state(), SubagentState::Done);
        assert!(reloaded.agent.subagents[0].answer().contains("api.service"));
    }

    #[test]
    fn a_subagent_that_was_running_comes_back_stopped() {
        let mut settings = serde_json::Map::new();
        let mut plugin = AiAgent::default();
        plugin.agent.turns.push(Turn::User {
            text: "delegate".to_owned(),
            meta: UserMeta::default(),
        });
        let index = plugin.agent.begin_subagent("check", "do it", &[]);
        let (_sender, events) = std::sync::mpsc::channel();
        plugin.agent.subagents[index]
            .agent
            .turns
            .push(Turn::Assistant {
                text: String::new(),
                stopped: false,
            });
        plugin.agent.subagents[index].agent.phase = Some(Phase::Streaming { turn: 1, events });
        draw(&mut plugin, &mut settings);

        let mut reloaded = AiAgent::default();
        draw(&mut reloaded, &mut settings);
        assert_eq!(reloaded.agent.subagents.len(), 1);
        assert_eq!(reloaded.agent.subagents[0].state(), SubagentState::Stopped);
    }

    #[test]
    fn the_header_counts_the_subagents_of_the_open_chat() {
        let (mut plugin, _worker) = busy_pane();
        let index = plugin.agent.begin_subagent("check", "do it", &[]);
        let (_sender, events) = std::sync::mpsc::channel();
        plugin.agent.subagents[index]
            .agent
            .turns
            .push(Turn::Assistant {
                text: String::new(),
                stopped: false,
            });
        plugin.agent.subagents[index].agent.phase = Some(Phase::Streaming { turn: 1, events });
        plugin.caption_for = None;
        let mut settings = serde_json::Map::new();
        draw(&mut plugin, &mut settings);
        assert_eq!(
            plugin.header_status().expect("a caption").0,
            "1 sub-agent running"
        );

        // One waiting for an answer is said in the header too.
        plugin.agent.subagents[index].agent.phase = Some(Phase::Allowing {
            call: super::super::protocol::ApiToolCall {
                id: "c1".to_owned(),
                name: "terminal_write".to_owned(),
                arguments: "{}".to_owned(),
            },
            turn: 1,
            label: "type rm".to_owned(),
            reason: "test".to_owned(),
        });
        plugin.caption_for = None;
        draw(&mut plugin, &mut settings);
        assert_eq!(
            plugin.header_status().expect("a caption").0,
            "A sub-agent needs an answer"
        );
    }
}
