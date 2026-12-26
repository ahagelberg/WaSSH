# Changelog

## [Unreleased]

## [2.0.24] - 2026-12-26

### Added

- The AI agent's git commands that need a username and password for their server ask for
  them in a prompt card and retry with the credentials, so pushes and pulls can
  authenticate without a terminal.
- Files dropped on the AI agent pane are attached to the next prompt, like files picked
  with the attach button.
- Tabs on the same host keep independent AI panels: two tabs can have different chats open
  while their chat list and the chats themselves stay shared.
- Start multiple AI chats on the same host from one pane. Each chat uses its own terminal
  and keeps running when you switch chats; the chat list shows which runs need an answer.
  Separate terminals are available for local, Telnet, and SSH sessions that can authenticate
  without an interactive prompt.
- Remote folders can be mounted on Linux. The **Mounts** pane runs the system's `sshfs` and
  mounts a host's folder at a directory you choose, instead of asking for WinFsp and a drive
  letter: the pane names the driver of the platform it is on, offers an install button only
  where this app can fetch the driver, and says which package to install otherwise.
- Plan mode offers `save_plan`, `read_plan` and `list_plans`: plans are saved per host with a
  unique generated name and a title taken from the plan's heading or conversation context, and
  the current plan stays in the prompt so compaction cannot lose it.
- The open chat's header counts its sub-agents and opens them: the **N sub-agents** line the chat
  card in the list shows is now in the chat itself, listing each sub-agent's card so one can be
  read without going back to the list.
- A `spawn_subagent` card in the transcript names the sub-agent it started as a link, so its
  transcript opens from the call that asked for it.

### Fixed

- A script waiting for an answer to `ask_user` no longer times out while the question is
  open: the wait is not counted against its run.
- AI agent compaction no longer runs while a chat is in Plan mode, so a plan in the
  conversation is not folded away.
- Host groups can be reordered by dragging their headers again, with a line marking where the
  group lands.
- The agent no longer prompts itself to run a build, test or linter after changing files; tasks
  that have no such check finish without it.
- Settings rows no longer widen the content column and push widgets past the right edge of the
  Options and Host settings windows.
- DeepSeek's prompt-cache usage counts when the AI agent decides whether to compact, and chats
  whose cache is not being reused wait until 90% of the model window before compacting instead
  of 80%.
- A long agent run no longer loses what it already read and loops over the same files. Old
  tool results stay in the provider history instead of being replaced with placeholders, so the
  prompt cache remains intact and the model keeps its findings. Automatic compaction now waits
  while the provider cache is keeping the history cheap, and compacts between tool rounds when
  it is needed. It can also compact a long single-prompt run, and the summary keeps the goal,
  findings, changes, checks, decisions and next step.

## [2.0.23] - 2026-12-07

### Added

- The AI agent's request to let a script run past its default time shows the program it asks
  about, collapsed under the question the way the script card shows it, so the answer is given
  with the code in sight.
- A group's right-click menu offers **Add host…**, which opens the new-host dialog with the host
  already filed into that group.
- A **Screens** panel lists the GNU Screen and tmux sessions on the session's host as cards, each
  card naming the tool that runs it, the session's name (or its process id when it has none), when
  it started (shown year-first, not in the host's order) and whether anyone is attached — the
  card's button reads Attach, turns into a Detach while someone is on the session, whose whole
  card is washed with the accent, and into a Wipe when the socket outlived its session, which is
  the only action such a card and its menu offer. Click a card to take the session over in the
  tab's terminal; the panel can also start a new named session in either tool, give one another
  name, or end it, from its card or right-click menu.
- The MQTT analyser's **Publish** controls can be collapsed independently of saved messages, so
  the topic tree and message details can use more of the panel.
- Bots for the AI agent: **code review**, **testing**, **server security audit** and
  **debugging**, each with its own method and tools. The chat hands a task to one with
  `spawn_subagent`'s `bot`, and the bot runs it in a worker with its own short prompt — the
  conversation's standing instructions, script catalogue and map stay out of it, and what the
  worker reads on the host never lands in the chat's history. A worker shows its bot beside its
  name in the chat list, and a task naming a bot that does not exist is refused with the ones
  that do. The chat is told to delegate only work that needs several tool rounds, so a single
  read or diff is still done directly.

### Changed

- A chat in the agent's list is renamed by double-clicking its title, which no longer shows the
  text cursor: a card is a control, not selectable text. A single click on the title leaves the
  list up so the second one can open the field, and the rest of the card still opens the chat;
  the card's **Rename** action does the same as before.

### Fixed

- A chat no longer vanishes when two tabs are open on the same host. Each tab ran its own
  copy of a pane's plugins, but plugin data is filed per host, so every tab wrote the same
  document — the tab that saved last (one with an agent working, say) wrote the other tab's
  chat list away, and the lost chat was gone for good on the next load. The tabs on a host
  now work one shared set of panes: one chat list, one document, and a run keeps going in a
  tab nobody is looking at.
- Compacting leaves the last exchange in the chat. The provider history carries notes,
  sub-agent reports and pictures as user messages while the transcript only drew the
  prompts, and the fold counted every user message; the visible turns were then trimmed one
  prompt too deep, so a compacted chat commonly showed nothing but the summary, with the
  last prompt and the answer to it gone. The split is now anchored to a prompt the chat
  shows, and only those are counted when the transcript is trimmed.
- Files dragged from Double Commander now land in the Files pane. Double Commander starts
  its own X11 drag only once the pointer has already left its window, so its drop can
  arrive before the file list has been read; the drop was thrown away — while the source
  was told it succeeded — and nothing was uploaded. A drop that arrives before its list is
  now kept and completed when the list arrives, and the list itself is read more
  tolerantly: LF or CR line endings, comment lines, `file:/path`, and a single unusable
  entry no longer discards the rest. A list that still cannot be read says why on stderr.
- A folder dropped on the Files pane is uploaded as the tree it is, keeping its name and its
  sub-folders, instead of being read as a file and failing with "Is a directory". A drop can mix
  folders and files; everything lands in the folder on screen, one transfer row per folder or file.
- A script the agent runs stops when its time is up, even while it waits on a tool. The twenty
  seconds a script gets counted only the JavaScript it ran: a command that never answered — or a
  loop of them, 100 calls of ten minutes each — held the chat with no way out but stopping it.
  A run now ends a minute after its budget, waiting included, and the tool call it was waiting on
  is cancelled. A longer run the user approved gets its own time plus the same minute.
- Every one-shot request to an OpenAI-compatible provider is accepted again. Chat titles,
  compaction summaries and the "let the model vet uncommon commands" check are asked for with
  `stream: false`, but the request still carried `stream_options`, which a provider refuses
  ("stream_options should be set along with stream = true") — so a chat was never named, and
  compaction failed every time with a 400 while `Compact` looked broken. The streaming option
  now goes with the stream.
- A compaction the model refuses as too large is folded in smaller parts instead of failing.
  The part is asked for whole first; when the provider says the request is too big, it is halved
  and the summary of the first half is carried into the second, and that is repeated while the
  provider still refuses — so a window set several times higher here than the model really takes
  still ends with a compacted chat. A refusal that is not about size (a bad key, a dead endpoint)
  is reported at once rather than multiplied, and a fold that gives up says how many parts it was
  asked for. A rejected summary request also shows the provider's own reason now, which it used
  to drop and report as a bare status code.
- A sudo password card left up while the user was elsewhere works when they come back. The
  card's field took the keyboard only on the frame it first appeared and was never pulled back
  afterwards, so after the window lost and regained focus — or after a refused password brought
  the card back — typing went nowhere and the card sent an empty password, which `sudo` refused,
  and the card returned for ever. The card now takes the keyboard again when the window comes
  back, when it comes back after a refusal, and when the pane answers it; the host-password card
  is fixed the same way.
- Automatic compaction stops trying once a fold has failed. A chat the model would not
  summarise — a refused request, an empty answer — had the fold asked for again on every frame,
  each failure repeating the same error. The chat now says once, in the transcript, that the
  compaction failed and that it was left as it is, and automatic compaction stays off for it;
  **Compact** still tries again by hand, and a chat opened or started afterwards compacts as
  usual.
- Panes split beside each other no longer make egui report two widgets with the same id: each
  divider now has its own id, including the dividers inside nested splits.
- **Alt+key** in the terminal sends the Alt chord alone. The platform reports the key and the
  character it typed, and both used to reach the shell, so programs like Emacs saw a plain
  letter followed by the Alt combination; the character is now folded into the chord.
- A sudo or transport password card now takes the keyboard the moment it asks — the field is
  focused for typing without a click, and the Enter that answers it goes to the card instead of
  being typed into the shell behind it.
- Text selected in a pane (the agent's transcript) copies with **Ctrl+C**, **Ctrl+Shift+C** and
  **Ctrl+Insert**, and a copy chord no longer sends `^C` to the terminal behind it.
- A drag-selection in the agent's transcript survives the selected text scrolling out of view,
  instead of being dropped a moment into the drag.
- Hosts can be reordered within a group by dragging them to a new position.
- Multiple sudo commands from one script now request passwords in sequence, so each password
  goes to the command that asked for it.
- Editing a prompt cancels any in-progress compaction, preventing its old wording from returning
  to the agent's context.

## [2.0.22] - 2026-11-30

### Added

- Mount a folder from a saved host as a local drive. Pick the host, the folder and a drive letter,
  and the folder opens in Explorer like any other disk — the same login and the same jump hosts as a
  session. A mounted drive reconnects by itself when the connection drops, and **Remount** brings
  back one you closed. Windows only, and it needs WinFsp, which the pane offers to install.
- **Usage** on an AI chat's header shows what the chat has spent: tokens for your prompts, the
  instructions, the tools, the answers and the tool results, how much of it the provider served
  from its cache, which tools the chat actually called, and a chart of the running total.
- The agent fetches the tools a task needs instead of carrying all of them every time, so a long
  chat costs less. **Tools** on the chat header shows what is loaded, lets you drop one, and holds
  the environment map's controls.
- A script that needs longer than the 20 seconds it gets can ask for more, with **Allow once**,
  **Always allow this session** and **Deny**.
- A long file read stops with a note of where it stopped and can be asked to continue, so a large
  file arrives in pieces instead of being cut off without a word.
- Let the model vet uncommon commands, per host and off by default: a command no saved rule covers
  is put to the chat's own model before it interrupts you.

### Fixed

- Removing a mounted drive no longer crashes the app. Taking a drive away used to freeze the window
  for as long as the remote side took to answer — long enough for Windows to take the graphics
  device away, and the app died with it. The drive now goes first and the window keeps running; if
  the graphics device is ever lost, the reason is reported instead of a bare crash.
- A long AI chat no longer stutters. Every frame used to rewrite the whole conversation to disk and
  lay out every message again; now only what changed is written, and each message is laid out once.
- The Mounts pane appears in the plugin list and in Options like every other plugin, and a narrow
  window scrolls the plugin strip instead of hiding the buttons that do not fit.
- A write the agent asked for can no longer be reported as done when nothing was written: a
  refused transfer now tells the agent the file was not written, and why.
- Commands are judged by what they do, not by how they are spelled. A saved rule for `git status`
  no longer covers `git status && rm -rf /`, each command on a line is read on its own, and nothing
  opens your SSH keys, cloud credentials or `.env` files.
- On Linux, a command the agent runs can write only inside the working tree, its own scratch folder
  and the temporary folders.
- The login prompt shows the user name as you type it; the password stays hidden.
- A chat is named after its first prompt instead of "New chat", can be renamed, and the chat list
  shows the chat you are in.
- **Update** on a container works when its image is known only by id, and the button now sits on the
  container's own card.
- The usage chart is one running total, not six separate graphs.
- The agent cleans up the temporary files its commands leave on the host.
- Panes recover when a session reconnects: requests made on the old connection fail visibly instead
  of hanging, and the MQTT analyser reconnects with its tab.
- A file drag that is called off no longer leaves its hint over the file table.

### Changed

- Every tab's AI chat keeps working in the background, so several tabs can run the agent at once.
- A run that changes files now builds or tests them before calling the work done.
- A script card names the tools the script used, not just how many calls it made.
- Long chats cost less: the part of the conversation that never changes is cached by the provider
  instead of being paid for on every round.

## [2.0.21] - 2026-11-24

### Added

- Let the agent ask for a longer script. When a script needs more than the 20 seconds it gets
  by default, a card asks you first, with **Allow once** and **Deny**; an allowed run gets up to
  ten minutes.
- Let the agent start scripts in the background: it sets a script running beside the chat, keeps
  working, and collects the result when the script is done — up to four at a time. The transcript
  says when one finishes or fails, a script's own permission cards appear in the composer under
  its name, and Stop stops only that script.
- Say what the agent is doing while a tool runs. The transcript now shows a line where
  "Thinking…" was, naming the step — running the command, reading a file, listing a directory,
  transferring a file, running a script, waiting for a sub-agent or the terminal, or opening a
  connection to another host — with the same animated dots, so a long build or search no longer
  looks like a stall with only a Stop button for company.

### Changed

- A tool the agent calls from a script may now take up to ten minutes to answer instead of one,
  so a build, download or search started inside a script is no longer cut off partway.

## [2.0.20] - 2026-11-24

### Added

- Let the agent work on another saved host than the tab it runs in. Ask it something about a host
  and it can call `hosts_list` for the machines you have saved, then pass one as `host` to
  `run_command`, `set_working_directory`, `remote_fs_read_file`, `remote_fs_write_file`,
  `remote_fs_list_dir` or `remote_fs_stat` to run commands there, read and write files, and move
  data between machines. Each connection is confirmed first on a card naming the host and its
  address, with **Allow**, **Deny** and **Always allow this host** / **Always deny this host**; a
  host whose password is not in the vault asks for one on the same card. The settings list the
  hosts the agent may reach and the ones it may never reach, both editable by hand, so an answer
  given once can be taken back; connections close after a spell of not being used, and one only
  opens to a host key already trusted.
- Give the agent a way to say where the work happens: `set_working_directory` sets the directory
  that later commands and relative paths use, and answers with the directory the host ended up in.
  The current directory is still written into the prompt, so the agent stops putting a `cd` in
  front of every command.

### Changed

- Send the agent to the environment map first for project questions — where something lives,
  what calls it, which files make up an area — instead of leaving grepping the tree as the
  obvious first move, and say when a file search ran on a tree the map has never walked.
- Tell the agent when a command has moved the working directory — the result now carries
  "Working directory is now …" — and name `set_working_directory` in the command tool's own
  description, in the guidelines and in the script-mode paragraph, so it stops putting the same
  `cd` in front of every command.
- Make the chat's Plan/Agent control in the AI footer a segmented **Agent | Plan** control — one
  track shaped and padded like a compact button, both options named, the active side filled with
  the accent — instead of a button that changed its own label with the mode. The tooltip still
  says what each side means.
- Let a mapping pass describe up to 1000 files instead of 100, so a big project is mapped in one
  pass instead of leaving most of the tree without summaries. The pass reads more of the host, so
  it takes longer and spends more of the model's budget than before.

### Fixed

- Map the project in a chat that calls its tools from scripts: the pass ran its sub-agent in
  script mode too, so the steps it is given — look at the map, read the chosen files, answer with
  one object — were tools the sub-agent did not have, and the pass came back with nothing. The
  pass now runs with the tools of its scopes.
- Say in the script-mode prompt that the tools the guidelines name are called from a script, so
  the agent stops trying them as tools of the turn and being refused.
- Keep a chat answering after the agent looks at a picture: the picture travelled to the model
  before the answer to the call that read it, so the next request was refused with "an assistant
  message with 'tool_calls' must be followed by tool messages". A picture now arrives after every
  call of the turn is answered, and one a script read never reaches the conversation at all, since
  the script's single result is what the model reads.

## [2.0.19] - 2026-11-23

### Changed

- Queue several messages to the AI agent instead of one: press Alt+Enter to hold a message behind
  the answer that is still running. The composer lists each held message on a row of its own, every
  row has its own **Edit** and close button, and the messages go out one at a time in the order they
  were written. The queue belongs to the conversation it was written in and is dropped when another
  chat opens.

### Fixed

- Send the sudo password with Enter: the password card takes the keyboard as soon as it appears, so
  the key no longer disappears into the shell behind it and **Continue** does not have to be clicked.
- Map the project by itself: when the agent asks what it knows about the project and nothing is
  mapped yet, the scan and the description pass start on their own instead of waiting to be asked
  again. A pass left over from a chat that was closed no longer blocks the next one, and a scan that
  finds no files says so instead of leaving the pass waiting.

## [2.0.18] - 2026-11-23

### Added

- Plan mode for the AI agent: a footer switch that makes the agent read and investigate only,
  then tell you what it would change, where and why. Nothing on the host is touched until you
  switch back to Agent mode. The mode is kept with the chat.
- A Compact button in the chat footer, beside the mode switch, that folds the older part of a
  long chat into a summary. The agent still remembers the gist, the recent messages stay, and
  less of the model's context is spent on history. `/compact` does the same.
- Script mode for the AI agent, a global setting with a per-host override. Instead of sending
  a schema for every tool, the model writes a short JavaScript program that calls the tools it
  needs, filters and joins their results and returns one compact result. It uses far less of
  the prompt on tool descriptions and needs fewer rounds per task. A program may run for 20
  seconds and make up to 100 calls, and a tool call that never answers is failed after a minute.
- More tools for the connected host: file and folder details (`remote_fs_stat`), moving and
  renaming (`remote_fs_move_file`), applying a patch from text or from a patch file
  (`remote_fs_apply_patch`), listing, reading and extracting zip archives (`remote_fs_zip_list`,
  `remote_fs_zip_read`, `remote_fs_zip_extract`), git status, diff, log, branches, commit and
  checkout (`dev_git_status` and friends), and showing the model an image from the host
  (`dev_view_image`).
- Read a host file as base64 with `remote_fs_read_file` and `encoding: "base64"`, so binary
  files can be looked at without garbling.
- Send pictures to the AI agent: PNG, JPEG, GIF and WebP files can be attached to a message
  (up to four per message, 4 MB each) and are sent to OpenAI-compatible and Anthropic models
  as images. The chat history keeps them, and the model can also ask for an image on the host.
- Shift+Enter starts a new line in the AI composer and when editing an earlier prompt. Enter
  still sends, and Alt+Enter still queues the message for after the current run.
- The free-answer box on the agent's question card now has a radio button of its own, so it is
  clear when a typed answer replaces a picked option.

### Changed

- A long prompt in the chat is now limited to eight lines inside its bubble and scrolls, instead
  of growing until it covers the whole conversation.
- While a chat is being compacted, a progress bar says what is happening and the composer is
  disabled, so a message cannot be typed into a conversation that is being rewritten.
- Script mode's guidance asks the model to filter, sort, de-duplicate and summarise tool output
  and to do several calls in one program rather than returning raw text or one round per call.

### Fixed

- A tool call made from a script no longer hangs the conversation when the command never
  answers: it fails the call after 60 seconds with a timeout and lets the program carry on.
- The terminal component only links its Windows console helper on Windows, so the build is
  quiet on Linux and macOS.

## [2.0.17] - 2026-11-20

### Added

- Let the AI agent delegate work to sub-agents. Two new tools in the core scope, `spawn_subagent`
  and `wait_subagent`, start a second conversation that runs in the background and collect its
  answer.
  - A sub-agent inherits the chat's provider, model, working directory, loaded scopes and
    permissions, and is never offered the spawn tools itself, so delegation stops after one level.
  - The main chat's rules are re-read every frame, so an "always allow" answered later reaches
    every running sub-agent.
  - Approvals, capability prompts, questions and sudo prompts from a sub-agent appear in the main
    chat labelled with the sub-agent's name, and the sub-agent waits for that answer.
  - Starting, waiting and finishing are recorded in the parent transcript and its history; a
    completion never starts a main turn on its own.
  - The chat list shows a chat's sub-agents beneath it with their state, and one opens as a
    read-only transcript that Back leaves.
  - Stop is two-stage: the first press stops the main run, and while sub-agents are still working
    the button stays on and a second press stops them.
  - Sub-agents persist with their chat and keep working while it is filed; a restart brings them
    back stopped. How many may run at once is a global setting (`maxSubagents`, 5 by default).
- Start a command in the background: `run_command_background` sits in the core scope beside
  `run_command`, runs the command under `nohup` with its output discarded and answers with its
  process id, so a server or a long job no longer holds the conversation. The command rules that
  gate `run_command` gate it too.
- Give the question card a Stop of its own: it ends the prompt and the run without an answer,
  instead of leaving the question open with no way out but typing one.
- Give the AI pane a New chat button in the header: on the chat list beside "Chats", and in a chat
  beside its title. It files the open conversation and starts an empty one.
- Add two scroll switches to Options → Appearance, each with a per-host override in a host's
  Appearance section: return to the newest line when the host sends output (off by default), and
  when the user types or pastes (on by default).
- Keep every glyph on its column: a run whose glyphs do not add up to the cells it covers is now
  placed one cell at a time, so a double-width character from a face without one no longer pulls
  the rest of the line short, and a tab cell no longer expands in the middle of a run.
- Graph a project in two steps. `env_scan` with no directory now asks the host for the project
  root above the working directory (`.git`, `Cargo.toml`, `package.json` and the like) instead of
  mapping whatever subdirectory the session happens to sit in, and the root it walked is reported
  back. A mapping pass then has a sub-agent read up to 100 of the mapped files and write what each
  one is for and what it connects to; a tool answered from a map that has no summaries starts that
  pass and says so, the Graph scope popup gains **Map project**, and the transcript and the model
  are told when it lands. The summaries and links live in the per-host map with the file list, so
  every chat on the connection answers `env_search` and `env_outline` from them. While the pass
  runs, that popup says what the agent is doing and, behind **More**, lists the calls it has made.
- Ship six monospace families with the app — Cascadia Mono, Fira Code, Hack, IBM Plex Mono,
  JetBrains Mono and Source Code Pro — and offer them in the terminal's font list beside the ones
  the computer has, so the terminal looks the same on a machine with no programming font installed.
  The default family is one of them, and each font ships with its licence.
- Name the environment map's scope "Graph" wherever the pane shows it — on its tag, in the scope
  popup and in the line reporting what is mapped — while the agent still loads it as `env`.

### Changed

- Report the AI agent's errors as toasts as well as under the transcript, so a failed send, a
  broken provider or a summary that came back empty is seen wherever the pane is docked.
- `env_search` ranks and answers with a file's summary where a mapping pass wrote one, and
  `env_outline` shows the summary and the connections beside the declarations.
- List the AI pane's chats in the order they were started, newest on top, so reopening one does not
  move it up.
- Name an AI chat by the model's digest of its first prompt instead of the first line of that
  prompt. A chat filed before its digest arrives keeps the request and takes the name when it
  lands, and a title the pane had taken from the prompt is asked for again.
- Lead the agent's guidance with the Graph scope once the development tools are loaded but the map
  is not, and name the scope to load when the host's file tools are still out of reach instead of
  letting it reach for `cat`, `grep` and `sed`.

### Fixed

- Read the age a scan prints. `find -printf %T@` writes the timestamp with a fraction too, so
  every file line was thrown away and the map came out empty: the Graph popup said nothing was
  mapped, `env_search` and `env_outline` answered nothing, and a mapping pass had nothing to
  describe. A scan that really reads no file now says so instead of looking like a fresh map.
- Keep the mapping pass on the right tree and honest about its answer: the Graph popup takes the
  folder to scan (empty lets the host pick, and the root a stored map remembers is no longer reused
  blindly), a session opened in a home directory maps the one project folder inside it instead of
  the whole home, and a pass whose answer carries no file list is asked once more and then says so
  in the transcript instead of stopping silently.
- Keep terminal text in its cells when the session's font differs from egui's own. A host whose
  family reached the font atlas after the session's first frame kept the cell measured in the
  fallback face, so every run of text fell short of its column and the cursor sat right of it.
- Offer only monospaced families in the terminal's font dropdown, and draw a family from its
  regular file: the first file the scan met could be the bold or the italic one.

## [2.0.15] - 2026-11-18

### Added

- Give the agent an environment map of the host, built once and answered from its own tools:
  `env_scan` walks a root in two passes (one `find` for files with size and age, one `grep` for
  declarations) and stores the result, `env_search` ranks a phrase against the mapped files, and
  `env_find`, `env_outline` and `env_overview` answer from the map without touching the host, so
  "where is this handled?" no longer costs a grep per question. `env_system` records the operating
  system, the listening sockets and the running services, and answers from what it holds
  afterwards. The map lives in the host's plugin data, survives a restart, is shared by every chat
  on that connection and is invalidated path by path as the agent writes.
- Loaded scopes are quiet neutral tags under a "Loaded scopes:" caption over the composer, with a
  tooltip saying a click removes the scope from the context. A click opens the scope's details —
  its summary, how many tools it carries, their names, and a "Turn off" action — instead of
  dropping it straight away.
- The AI chat list works like the reference: a chat shows only a back button and its own title in
  place of the title in the pane header, and the back button files the settled chat and shows the
  list newest first. The list shares the composer, where a typed prompt starts and enters a new
  chat while a run in flight stays in its own conversation.
- Draw the interface in the platform's own UI face: the window installs the system font first in
  the proportional family and keeps egui's own behind it for the glyphs a system face lacks, so
  labels, dialogs and chat text belong to the desktop instead of to the bundled font.
- Options and a host's Appearance offer the installed font families in a dropdown, and the terminal
  draws, measures and caches its cells in the family a session names instead of egui's monospace.
  Registration happens in the frame loop, so a family chosen in Options reaches the tabs already
  open.

### Changed

- Steer the agent to the file tools instead of the shell: the scope index names the `dev_*` tools
  the host scope holds, `run_command` says what it is not for, and the guidelines lead with tools
  over `cat`, `grep` and `sed` and name the scope to load when the file tools are not loaded yet.
- The AI pane's back button is drawn at its own size in the pane's colours, instead of a glyph that
  came out too small in whatever colour the font gave it.
- OpenAI-compatible providers get a reply's `reasoning_content` echoed back with the assistant turn,
  so a model that reasons before answering keeps that context across tool calls.

## [2.0.14] - 2026-11-18

### Added

- Give the AI agent's tools a graph of scopes the model walks on demand, instead of sending the
  schemas of all 48 tools on every request. A chat starts with the commands themselves plus two
  new tools, `load_scope` and `unload_scope`; a scope is loaded when the model needs it and can be
  dropped again.
  - The graph nests — `host` holds files, system statistics and the terminal — and carries "see
    also" edges, so a scope related to a loaded one can be loaded without walking through its
    parent. An edge only widens what may be loaded next and never loads anything itself.
  - Only what a loaded scope holds is sent, only the scopes this host may use are offered at all,
    and a scope whose capability is switched off in the host settings never appears.
  - What a conversation loaded travels with it: the live chat and every chat in the history keep
    their own set, and a reload restores it.
  - The pane shows the loaded scopes as chips over the composer; a click unloads one, along with
    everything inside it, and frees the room its schemas took in the prompt.
  - A call to a tool from a scope that is not loaded is answered with the scope to load rather
    than being run.

### Changed

- The AI agent's prompt names the loaded scopes and their tools and lists what can be loaded
  next, instead of describing every tool on every turn. The guidance for a family of tools
  (files, terminal, shells) appears once that family is loaded, so a switched-off capability is
  never named.
- Auto-compaction measures the request that is actually sent — the loaded schemas and the prompt
  — instead of reserving a fixed 4 000 tokens for the whole toolset, giving a conversation that
  carries one or two scopes its room back.

## [2.0.13] - 2026-11-16

### Added

- Give every shell card in the AI chat two copy buttons: one for the command it ran, and one
  level with the first line of its output for everything it printed.

### Fixed

- Create groups from a dialog with Cancel and Create, and keep a group on screen — and open to a
  dragged host — while it is still empty.
- Keep the colour picked for a group instead of resetting it to the stored one.
- Select the first character of a line: dragging a selection back towards column 0 used to drop
  the cell under the pointer.

## [2.0.12] - 2026-11-16

### Changed

- Set the AI agent chat's text with more room between the lines: body text, list items,
  quotes and fenced code all move from egui's default line height to 1.4× the font size.

### Fixed

- Stop the panes from rebuilding what has not changed on every frame. Each of these now
  works from a cached result and refreshes only when its input changes:
  - the file browser's table sorts and formats its rows per listing, instead of formatting
    and measuring every entry and lowercasing names inside the sort comparator on each frame;
  - the Docker pane's container list applies its search and ordering when the list or the
    search changes, instead of cloning every container and sorting it every frame;
  - the Connection Log's timeline, step chart and heatmap are folded from the log once per
    log change or second, instead of walking every entry on each frame;
  - the AI agent parses each message's Markdown once and keeps it until that message's text
    changes, so a long chat no longer re-parses its whole transcript per frame;
  - the AI agent's header caption is built from the run state, the session state and the
    first question, instead of copying the first message every frame;
  - the AI agent's context budget keeps the conversation's size with the change it was
    counted at, instead of adding up every message on each frame;
  - the Server Monitor orders and formats the process table per sample and per sort column,
    instead of sorting and formatting all eight cells of every row on each frame;
  - command rules are compiled once per pattern, instead of once per rule per tool call;
  - the terminal draws each style run into one reused buffer, instead of allocating a string
    for every run of every row on each frame;
  - the settings dialogs borrow the host list instead of cloning every host per frame.

## [2.0.11] - 2026-11-16

### Added

- Compact a long AI agent chat: once the conversation would outgrow the model's context
  window, the older messages are summarised and dropped, and the summary is carried in the
  prompt. Each model's window is a row in Options — 128 000 tokens for models without one —
  and automatic compaction can be switched off.

## [2.0.10] - 2026-11-13

### Added

- Ask the AI agent's questions one at a time: picking an option answers and moves on, Previous
  walks back over the answers, and the text field is always there as the free-form answer.
- Fill the chat's user messages with the accent colour and keep the newest one pinned above the
  transcript while a long reply scrolls.

### Fixed

- Lay the Connection Log out by hand, so its cards share one row and the timeline, step chart or
  heatmap is drawn inside a docked pane instead of below it.

## [2.0.9] - 2026-11-12

### Fixed

- Install the Windows build for every user, in Program Files, instead of into one
  user's profile. Older copies in the profile are removed by the installer.

## [2.0.8] - 2026-11-12

### Added

- Publish an AppImage with the Linux release, next to the tarball.
- Publish Debian and RPM packages with the Linux release.

### Fixed

- Stop Windows from opening a console window for every command the app runs behind
  the scenes.

## [2.0.7] - 2026-11-11

### Added

- Redraw the Docker pane as cards, with right-click menus for containers, images,
  volumes and networks.
- Open a container's details, logs and stats inside its own card.
- Create containers in a dialog with Docker Hub and Quay search, restart policies and
  renaming.
- Explain why Docker cannot be reached and offer the install, start or group fix.
- Add local PowerShell, cmd and WSL terminals, and let a WSL tab's files be the
  distribution's files.
- Add a bottom status bar with the active session state and session counts.
- Publish each pane's tools to the AI agent, and tell it which environment the session
  runs in.
- Show the program icon in the title bar.

### Fixed

- Keep an SSH command's exit status when it arrives after EOF, so a Docker failure
  reports its reason instead of an empty answer.
- Keep long AI agent chat cards inside the chat pane.
- Type the sudo password into the Docker password card without an extra newline, and
  focus the field when it opens.
- Stop popup dialogs from forwarding keystrokes to the terminal.
- Build the Windows release as a GUI app, and stop warning about Windows-only code on
  Linux.

## [2.0.6] - 2026-11-10

### Added

- Share SSH identities and encrypted credentials across hosts and sessions.
- Import configuration and available credentials from the legacy Electron app.

### Notes

- Legacy encrypted credentials can be imported on Windows and from Linux Secret Service;
	other encrypted backends require credentials to be entered again.

## [2.0.5] - 2026-11-10

### Added

- Publish a Windows installer alongside the portable ZIP.
- Save the local terminal as a host for convenient access.

### Fixed

- Improve Markdown rendering in the AI agent.
- Preserve composer focus during AI agent questions.
- Improve AI agent approval and output cards.

### Notes

- The native app does not yet support automatic updates or migration of Electron settings.

## [2.0.4] - 2026-11-06

### Added

- Add Plain, Markdown, and Hex display modes to the file viewer.
- Show scan progress and file counts while downloading folders and creating ZIP archives.
- Add Stop controls for transfers, copies, and ZIP operations.

### Fixed

- Keep transfer progress independent from folder browsing and show copy batches in the transfer list.
- Reduce SSH directory scan requests by reusing entry type and size metadata.
- Make file viewer content taller and render Markdown files with formatted text.
- Handle empty folders and links safely while creating ZIP archives.
