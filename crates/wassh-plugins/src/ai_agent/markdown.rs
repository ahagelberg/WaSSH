//! A small Markdown renderer for assistant messages.
//!
//! The reference renders answers with `react-markdown`, so headings, lists,
//! fenced code and inline emphasis have to look different from plain text.
//! Tables use aligned cells; unfenced fixed-width tables retain their spacing
//! in monospaced blocks rather than being joined into prose.

use egui::text::LayoutJob;
use egui::{Color32, FontId, TextFormat, Ui};
use wassh_core::Palette;

use wassh_ui::{to_color32, with_alpha};

const BODY_TEXT_SIZE: f32 = 13.0;
const HEADING_SIZES: [f32; 6] = [24.0, 20.0, 17.0, 15.5, 14.5, 14.0];
const HEADING_TOP_SPACE: f32 = 10.0;
const HEADING_BOTTOM_SPACE: f32 = 4.0;
const PARAGRAPH_SPACE: f32 = 7.0;
const LIST_ITEM_SPACE: f32 = 2.0;
const LIST_MARKER_WIDTH: f32 = 24.0;
const CODE_TEXT_SIZE: f32 = 12.0;
const TABLE_MIN_COLUMNS: usize = 2;
const TABLE_DELIMITER_MIN_DASHES: usize = 3;
const FIXED_WIDTH_COLUMN_GAP: usize = 2;
const TABLE_BORDER_CHARACTERS: &str = "+-=|:─═┌┐└┘├┤┬┴┼╔╗╚╝╠╣╦╩╬";
const TABLE_CORNER_CHARACTERS: &str = "+┌┐└┘├┤╔╗╚╝╠╣";
/// Line height as a multiple of the text size; egui's own is tighter than a chat reads well.
const LINE_SPACING: f32 = 1.4;
/// Alpha of a fenced block's and a bold run's plate on the pane.
const PLATE_ALPHA: u8 = 18;
/// Alpha of an inline code plate on the pane.
const CODE_PLATE_ALPHA: u8 = 24;
/// Alpha of muted text (list markers, quotes, language tags) on the accent bubble.
const ON_ACCENT_MUTED_ALPHA: u8 = 200;
/// Alpha of the black plates used on the accent bubble.
const ON_ACCENT_PLATE_ALPHA: u8 = 56;
/// Alpha of a bold run's plate on the accent bubble.
const ON_ACCENT_STRONG_ALPHA: u8 = 40;

/// Height of one line of body text, so a caller capping a panel counts the same lines the
/// document draws.
pub(super) fn body_line_height() -> f32 {
    BODY_TEXT_SIZE * LINE_SPACING
}

/// The colours a document is drawn in.
///
/// The pane hands it its own tokens; the user bubble is an accent fill like a primary
/// button, so it needs white ink and dark plates instead.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ink {
    /// Body, heading and code text.
    pub text: Color32,
    /// List markers, quote bars and language tags.
    pub muted: Color32,
    /// Inline code.
    pub code: Color32,
    /// Behind inline code.
    pub code_bg: Color32,
    /// Behind fenced blocks.
    pub plate: Color32,
    /// Behind `**bold**`.
    pub strong: Color32,
}

impl Ink {
    /// The pane's own text colours.
    pub fn pane(palette: &Palette) -> Self {
        Self {
            text: to_color32(palette.text),
            muted: to_color32(palette.text_muted),
            code: to_color32(palette.accent),
            code_bg: with_alpha(palette.text_muted, CODE_PLATE_ALPHA),
            plate: with_alpha(palette.text_muted, PLATE_ALPHA),
            strong: with_alpha(palette.accent, PLATE_ALPHA),
        }
    }

    /// White on the accent, the way a primary button paints its label.
    pub fn on_accent() -> Self {
        Self {
            text: Color32::WHITE,
            muted: Color32::from_white_alpha(ON_ACCENT_MUTED_ALPHA),
            code: Color32::WHITE,
            code_bg: Color32::from_black_alpha(ON_ACCENT_PLATE_ALPHA),
            plate: Color32::from_black_alpha(ON_ACCENT_PLATE_ALPHA),
            strong: Color32::from_black_alpha(ON_ACCENT_STRONG_ALPHA),
        }
    }
}

/// One block of a document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Block {
    /// `# heading` — level 1-6.
    Heading(usize, String),
    /// Preformatted text and its optional language tag.
    Code(String, Vec<String>),
    /// A Markdown table's header and body rows.
    Table(Vec<String>, Vec<Vec<String>>),
    /// A bullet list item.
    Bullet(String),
    /// A numbered list item.
    Numbered(u32, String),
    /// A `>` quote.
    Quote(String),
    /// A paragraph line.
    Paragraph(String),
    /// `---`.
    Rule,
}

/// A run of inline text with one style.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Inline {
    /// Ordinary text.
    Normal,
    /// `**bold**`.
    Bold,
    /// `*italic*`.
    Italic,
    /// `` `code` ``.
    Code,
}

/// Split a line into styled runs.
pub fn inline(line: &str) -> Vec<(Inline, String)> {
    let mut runs: Vec<(Inline, String)> = Vec::new();
    let mut buffer = String::new();
    let mut rest = line;
    let flush = |runs: &mut Vec<(Inline, String)>, buffer: &mut String| {
        if !buffer.is_empty() {
            runs.push((Inline::Normal, std::mem::take(buffer)));
        }
    };
    while !rest.is_empty() {
        if let Some(tail) = rest.strip_prefix("**")
            && let Some(end) = tail.find("**")
        {
            flush(&mut runs, &mut buffer);
            runs.push((Inline::Bold, tail[..end].to_owned()));
            rest = &tail[end + 2..];
            continue;
        }
        if let Some(tail) = rest.strip_prefix('`')
            && let Some(end) = tail.find('`')
        {
            flush(&mut runs, &mut buffer);
            runs.push((Inline::Code, tail[..end].to_owned()));
            rest = &tail[end + 1..];
            continue;
        }
        if let Some(tail) = rest.strip_prefix('*')
            && let Some(end) = tail.find('*')
            && end > 0
        {
            flush(&mut runs, &mut buffer);
            runs.push((Inline::Italic, tail[..end].to_owned()));
            rest = &tail[end + 1..];
            continue;
        }
        let character = rest.chars().next().unwrap_or(' ');
        buffer.push(character);
        rest = &rest[character.len_utf8()..];
    }
    flush(&mut runs, &mut buffer);
    if runs.is_empty() {
        runs.push((Inline::Normal, String::new()));
    }
    runs
}

/// Strip the inline markers, for places that cannot style text.
pub fn plain(line: &str) -> String {
    inline(line)
        .into_iter()
        .map(|(_, text)| text)
        .collect::<String>()
}

/// Split a document into blocks.
pub fn blocks(text: &str) -> Vec<Block> {
    let mut blocks = Vec::new();
    let mut paragraph: Vec<String> = Vec::new();
    let mut code: Option<(String, Vec<String>)> = None;

    let flush_paragraph = |paragraph: &mut Vec<String>, blocks: &mut Vec<Block>| {
        if !paragraph.is_empty() {
            blocks.push(Block::Paragraph(paragraph.join(" ")));
            paragraph.clear();
        }
    };

    let mut lines = text.lines().peekable();
    while let Some(line) = lines.next() {
        let trimmed = line.trim_end();
        if let Some((language, lines)) = &mut code {
            if trimmed.trim_start().starts_with("```") {
                blocks.push(Block::Code(language.clone(), std::mem::take(lines)));
                code = None;
            } else {
                lines.push(trimmed.to_owned());
            }
            continue;
        }
        if trimmed.trim_start().starts_with("```") {
            flush_paragraph(&mut paragraph, &mut blocks);
            let language = trimmed.trim_start().trim_start_matches('`').trim().to_owned();
            code = Some((language, Vec::new()));
            continue;
        }
        let content = trimmed.trim_start();
        if content.is_empty() {
            flush_paragraph(&mut paragraph, &mut blocks);
            continue;
        }
        if let Some(header) = table_row(content)
            && lines
                .peek()
                .is_some_and(|line| table_delimiter(line, header.len()))
        {
            flush_paragraph(&mut paragraph, &mut blocks);
            lines.next();
            let mut rows = Vec::new();
            while let Some(row) = lines.peek().and_then(|line| table_row(line)) {
                if row.len() != header.len() {
                    break;
                }
                rows.push(row);
                lines.next();
            }
            blocks.push(Block::Table(header, rows));
            continue;
        }
        let columns = fixed_width_columns(trimmed);
        if is_table_border(content)
            || (!columns.is_empty()
                && lines.peek().is_some_and(|next| {
                    is_table_border(next.trim())
                        || (trimmed.contains('\t') && next.contains('\t'))
                        || fixed_width_columns(next)
                            .iter()
                            .any(|at| columns.contains(at))
                }))
        {
            flush_paragraph(&mut paragraph, &mut blocks);
            let mut table = vec![trimmed.to_owned()];
            while lines.peek().is_some_and(|next| {
                is_table_border(next.trim()) || !fixed_width_columns(next).is_empty()
            }) {
                table.push(lines.next().unwrap().trim_end().to_owned());
            }
            blocks.push(Block::Code(String::new(), table));
            continue;
        }
        if let Some(level) = heading_level(content) {
            flush_paragraph(&mut paragraph, &mut blocks);
            blocks.push(Block::Heading(level, plain(content[level + 1..].trim())));
            continue;
        }
        if content == "---" || content == "***" {
            flush_paragraph(&mut paragraph, &mut blocks);
            blocks.push(Block::Rule);
            continue;
        }
        if let Some(rest) = content.strip_prefix("- ").or_else(|| content.strip_prefix("* ")) {
            flush_paragraph(&mut paragraph, &mut blocks);
            blocks.push(Block::Bullet(rest.trim().to_owned()));
            continue;
        }
        if let Some((number, rest)) = numbered(content) {
            flush_paragraph(&mut paragraph, &mut blocks);
            blocks.push(Block::Numbered(number, rest));
            continue;
        }
        if let Some(rest) = content.strip_prefix("> ") {
            flush_paragraph(&mut paragraph, &mut blocks);
            blocks.push(Block::Quote(rest.trim().to_owned()));
            continue;
        }
        paragraph.push(content.to_owned());
    }
    if let Some((language, lines)) = code {
        // An unterminated fence is still code, never prose.
        blocks.push(Block::Code(language, lines));
    }
    flush_paragraph(&mut paragraph, &mut blocks);
    blocks
}

fn table_row(line: &str) -> Option<Vec<String>> {
    let line = line.trim();
    let mut cells = Vec::new();
    let mut cell = String::new();
    let mut characters = line.chars().peekable();
    while let Some(character) = characters.next() {
        match character {
            '\\' if characters.peek() == Some(&'|') => {
                cell.push(characters.next().unwrap());
            }
            '|' => cells.push(std::mem::take(&mut cell)),
            _ => cell.push(character),
        }
    }
    if cells.is_empty() {
        return None;
    }
    cells.push(cell);
    if line.starts_with('|') {
        cells.remove(0);
    }
    if line.ends_with('|') && cells.last().is_some_and(String::is_empty) {
        cells.pop();
    }
    (cells.len() >= TABLE_MIN_COLUMNS).then(|| {
        cells
            .into_iter()
            .map(|cell| cell.trim().to_owned())
            .collect()
    })
}

fn table_delimiter(line: &str, columns: usize) -> bool {
    table_row(line).is_some_and(|cells| {
        cells.len() == columns
            && cells.iter().all(|cell| {
                let dashes = cell.strip_prefix(':').unwrap_or(cell);
                let dashes = dashes.strip_suffix(':').unwrap_or(dashes);
                dashes.len() >= TABLE_DELIMITER_MIN_DASHES
                    && dashes.chars().all(|character| character == '-')
            })
    })
}

fn is_table_border(line: &str) -> bool {
    let has_horizontal = line
        .chars()
        .any(|character| matches!(character, '-' | '=' | '─' | '═'));
    let has_corner = line
        .chars()
        .any(|character| TABLE_CORNER_CHARACTERS.contains(character));
    has_horizontal
        && has_corner
        && line.chars().all(|character| {
            character.is_whitespace() || TABLE_BORDER_CHARACTERS.contains(character)
        })
}

fn fixed_width_columns(line: &str) -> Vec<usize> {
    let mut columns = Vec::new();
    let mut gap = 0;
    let mut has_text = false;
    for (index, character) in line.chars().enumerate() {
        if character == ' ' {
            gap += 1;
            continue;
        }
        if has_text && (gap >= FIXED_WIDTH_COLUMN_GAP || character == '\t') {
            columns.push(index);
        }
        if matches!(character, '|' | '│' | '║') {
            columns.push(index);
        }
        gap = 0;
        has_text = true;
    }
    columns
}

/// `# ` … `###### ` → the level.
fn heading_level(line: &str) -> Option<usize> {
    let hashes = line.chars().take_while(|character| *character == '#').count();
    (1..=6)
        .contains(&hashes)
        .then(|| line.chars().nth(hashes) == Some(' '))
        .filter(|space| *space)
        .map(|_| hashes)
}

/// `12. text` → (12, "text").
fn numbered(line: &str) -> Option<(u32, String)> {
    let digits: String = line.chars().take_while(char::is_ascii_digit).collect();
    if digits.is_empty() {
        return None;
    }
    let rest = line[digits.len()..].strip_prefix(". ")?;
    Some((digits.parse().ok()?, rest.trim().to_owned()))
}

/// Lay out one line with its inline styles.
pub fn inline_job(line: &str, ink: Ink, size: f32) -> LayoutJob {
    let mut job = LayoutJob::default();
    for (kind, text) in inline(line) {
        let mut format = TextFormat {
            font_id: FontId::proportional(size),
            color: ink.text,
            line_height: Some(size * LINE_SPACING),
            ..Default::default()
        };
        match kind {
            Inline::Normal => {}
            Inline::Bold => {
                format.font_id = FontId::proportional(size);
                format.color = ink.text;
                format.background = ink.strong;
            }
            Inline::Italic => {
                format.italics = true;
            }
            Inline::Code => {
                format.font_id = FontId::monospace(size - 0.5);
                format.color = ink.code;
                format.background = ink.code_bg;
            }
        }
        job.append(&text, 0.0, format);
    }
    job
}

fn heading_size(level: usize) -> f32 {
    HEADING_SIZES[level.saturating_sub(1).min(HEADING_SIZES.len() - 1)]
}

/// Draw `label` so its text stays part of a text selection while it is scrolled out of view.
///
/// egui's `Label` only offers its text to the selection while the text is on screen, and a
/// selection with an end that went out of view is dropped. Registering the text anyway keeps
/// a drag-selection alive; the paint it makes is clipped away as usual.
fn selectable(ui: &mut Ui, label: egui::Label) {
    let (pos, galley, response) = label.layout_in_ui(ui);
    egui::text_selection::LabelSelectionState::label_text_selection(
        ui,
        &response,
        pos,
        galley,
        ui.style().visuals.text_color(),
        egui::Stroke::NONE,
    );
}

fn render_list_item(
    ui: &mut Ui,
    marker: String,
    item: &str,
    ink: Ink,
    version: u64,
    index: usize,
    laid: &mut Laid,
) {
    ui.add_space(LIST_ITEM_SPACE);
    ui.horizontal_top(|ui| {
        ui.add_sized(
            egui::vec2(LIST_MARKER_WIDTH, 0.0),
            egui::Label::new(
                egui::RichText::new(marker)
                    .size(BODY_TEXT_SIZE)
                    .color(ink.muted),
            )
            .halign(egui::Align::Max),
        );
        let job = laid.job(version, index, ink, || inline_job(item, ink, BODY_TEXT_SIZE));
        selectable(ui, egui::Label::new(job).wrap());
    });
}

/// Draw a Markdown document in `ink`, laying out whatever is not laid out yet.
pub fn render(ui: &mut Ui, ink: Ink, text: &str) {
    let mut laid = Laid::default();
    draw(ui, ink, &blocks(text), 0, &mut laid);
}

/// Fingerprint of a document's text, so a frame can tell whether it is already parsed.
pub fn fingerprint(text: &str) -> u64 {
    use std::hash::{Hash as _, Hasher as _};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

/// A document's laid-out text, kept between frames.
///
/// Building a line's job parses its inline markers and makes a run for each of them, and that
/// happened for every line of every message on every frame. A block that has not changed is
/// kept as the job it was built from, and egui lays it out as it always did.
#[derive(Default)]
pub struct Laid {
    /// The document this was built for: a new version drops every job.
    version: u64,
    jobs: Vec<LaidJob>,
}

#[derive(Default)]
struct LaidJob {
    ink: Option<Ink>,
    job: Option<LayoutJob>,
}

impl Laid {
    /// The job for one block, built again only when its document or its ink moved.
    fn job(
        &mut self,
        version: u64,
        index: usize,
        ink: Ink,
        make: impl FnOnce() -> LayoutJob,
    ) -> LayoutJob {
        if self.version != version {
            self.version = version;
            self.jobs.clear();
        }
        if self.jobs.len() <= index {
            self.jobs.resize_with(index + 1, LaidJob::default);
        }
        let block = &mut self.jobs[index];
        if block.ink == Some(ink)
            && let Some(job) = &block.job
        {
            return job.clone();
        }
        let job = make();
        block.ink = Some(ink);
        block.job = Some(job.clone());
        job
    }
}
/// Draw blocks that are already parsed, laying out again only what changed.
pub fn draw(ui: &mut Ui, ink: Ink, blocks: &[Block], version: u64, laid: &mut Laid) {
    for (index, block) in blocks.iter().enumerate() {
        match block {
            Block::Heading(level, title) => {
                ui.add_space(HEADING_TOP_SPACE);
                ui.label(
                    egui::RichText::new(title)
                        .size(heading_size(*level))
                        .strong()
                        .color(ink.text),
                );
                ui.add_space(HEADING_BOTTOM_SPACE);
            }
            Block::Paragraph(line) => {
                let job = laid.job(version, index, ink, || inline_job(line, ink, BODY_TEXT_SIZE));
                selectable(ui, egui::Label::new(job).wrap());
                ui.add_space(PARAGRAPH_SPACE);
            }
            Block::Bullet(item) => {
                render_list_item(ui, "•".to_owned(), item, ink, version, index, laid);
            }
            Block::Numbered(number, item) => {
                render_list_item(
                    ui,
                    format!("{number}."),
                    item,
                    ink,
                    version,
                    index,
                    laid,
                );
            }
            Block::Quote(line) => {
                ui.horizontal_top(|ui| {
                    ui.add_sized(
                        egui::vec2(LIST_MARKER_WIDTH, 0.0),
                        egui::Label::new(
                            egui::RichText::new("▏").size(BODY_TEXT_SIZE).color(ink.muted),
                        ),
                    );
                    let job =
                        laid.job(version, index, ink, || inline_job(line, ink, BODY_TEXT_SIZE));
                    selectable(ui, egui::Label::new(job).wrap());
                });
                ui.add_space(PARAGRAPH_SPACE);
            }
            Block::Code(language, lines) => {
                if !language.is_empty() {
                    ui.label(egui::RichText::new(language).size(10.0).color(ink.muted));
                }
                egui::Frame::new()
                    .fill(ink.plate)
                    .inner_margin(egui::Margin::symmetric(6, 4))
                    .show(ui, |ui| {
                        egui::ScrollArea::horizontal()
                            .id_salt(("markdown-code", index))
                            .show(ui, |ui| {
                                let job = laid.job(version, index, ink, || code_job(lines, ink));
                                selectable(ui, egui::Label::new(job).extend());
                            });
                    });
                ui.add_space(PARAGRAPH_SPACE);
            }
            Block::Table(header, rows) => {
                egui::ScrollArea::horizontal()
                    .id_salt(("markdown-table", index))
                    .show(ui, |ui| {
                        egui::Grid::new(("markdown-table-cells", index))
                            .striped(true)
                            .show(ui, |ui| {
                                for cell in header {
                                    let mut job = inline_job(cell, ink, BODY_TEXT_SIZE);
                                    for section in &mut job.sections {
                                        section.format.background = ink.strong;
                                    }
                                    selectable(ui, egui::Label::new(job).extend());
                                }
                                ui.end_row();
                                for row in rows {
                                    for cell in row {
                                        selectable(
                                            ui,
                                            egui::Label::new(inline_job(cell, ink, BODY_TEXT_SIZE))
                                                .extend(),
                                        );
                                    }
                                    ui.end_row();
                                }
                            });
                    });
                ui.add_space(PARAGRAPH_SPACE);
            }
            Block::Rule => {
                ui.separator();
            }
        }
    }
}

/// The job of one preformatted block: one monospaced run of its lines.
fn code_job(lines: &[String], ink: Ink) -> LayoutJob {
    let mut job = LayoutJob::default();
    job.append(
        &lines.join("\n"),
        0.0,
        TextFormat {
            font_id: FontId::monospace(CODE_TEXT_SIZE),
            color: ink.text,
            line_height: Some(CODE_TEXT_SIZE * LINE_SPACING),
            ..Default::default()
        },
    );
    job
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_accent_ink_is_white_on_dark_plates() {
        let ink = Ink::on_accent();
        assert_eq!(ink.text, Color32::WHITE);
        assert_eq!(ink.code, Color32::WHITE);
        assert_ne!(ink.plate, Color32::TRANSPARENT);
        // The pane keeps its own tokens.
        let palette = Palette::dark();
        assert_eq!(Ink::pane(&palette).text, to_color32(palette.text));
        assert_ne!(Ink::pane(&palette).code_bg, ink.code_bg);
    }

    #[test]
    fn chat_text_is_set_with_room_between_its_lines() {
        let job = inline_job("one line", Ink::pane(&Palette::dark()), BODY_TEXT_SIZE);
        let height = job.sections[0]
            .format
            .line_height
            .expect("the body sets a line height");
        assert!(
            height > BODY_TEXT_SIZE * 1.3,
            "a line is taller than the text: {height}"
        );
        assert!(height < BODY_TEXT_SIZE * 1.5, "{height}");
    }

    #[test]
    fn inline_markers_become_runs() {
        let runs = inline("see **this** and `that` plus *other*");
        assert_eq!(
            runs,
            vec![
                (Inline::Normal, "see ".to_owned()),
                (Inline::Bold, "this".to_owned()),
                (Inline::Normal, " and ".to_owned()),
                (Inline::Code, "that".to_owned()),
                (Inline::Normal, " plus ".to_owned()),
                (Inline::Italic, "other".to_owned()),
            ]
        );
        // An unclosed marker stays literal.
        assert_eq!(inline("a ** b"), vec![(Inline::Normal, "a ** b".to_owned())]);
        assert_eq!(plain("**bold** text"), "bold text");
    }

    #[test]
    fn blocks_cover_the_constructs_the_reference_uses() {
        let text = "# Title\n\nsome **text** here\n\n- one\n- two\n\n1. first\n\n> quote\n\n```sh\nls -la\necho hi\n```\n\n---\n";
        let parsed = blocks(text);
        assert_eq!(
            parsed,
            vec![
                Block::Heading(1, "Title".to_owned()),
                Block::Paragraph("some **text** here".to_owned()),
                Block::Bullet("one".to_owned()),
                Block::Bullet("two".to_owned()),
                Block::Numbered(1, "first".to_owned()),
                Block::Quote("quote".to_owned()),
                Block::Code("sh".to_owned(), vec!["ls -la".to_owned(), "echo hi".to_owned()]),
                Block::Rule,
            ]
        );
    }

    #[test]
    fn an_unclosed_fence_is_still_code() {
        let parsed = blocks("```\nstill code\n");
        assert_eq!(parsed, vec![Block::Code(String::new(), vec!["still code".to_owned()])]);
    }

    #[test]
    fn markdown_tables_keep_cells_and_surrounding_prose_separate() {
        assert_eq!(
            blocks("Results:\nName | Status\n:--- | ---:\n**api** | `up`\nworker | down\n\nDone."),
            vec![
                Block::Paragraph("Results:".to_owned()),
                Block::Table(
                    vec!["Name".to_owned(), "Status".to_owned()],
                    vec![
                        vec!["**api**".to_owned(), "`up`".to_owned()],
                        vec!["worker".to_owned(), "down".to_owned()],
                    ],
                ),
                Block::Paragraph("Done.".to_owned()),
            ]
        );
        assert_eq!(
            blocks("| Command | Result |\n| --- | --- |\n| `a \\| b` | ok |"),
            vec![Block::Table(
                vec!["Command".to_owned(), "Result".to_owned()],
                vec![vec!["`a | b`".to_owned(), "ok".to_owned()]],
            )]
        );
        assert_eq!(
            blocks("one | two\n--- | --- | ---"),
            vec![Block::Code(
                String::new(),
                vec!["one | two".to_owned(), "--- | --- | ---".to_owned()],
            )]
        );
    }

    #[test]
    fn unfenced_tables_preserve_spacing_and_line_breaks() {
        for table in [
            "+--------+--------+\n| Name   | State  |\n+--------+--------+\n| api    | up     |\n+--------+--------+",
            "┌────────┬────────┐\n│ Name   │ State  │\n├────────┼────────┤\n│ api    │ up     │\n└────────┴────────┘",
            "Name      State\napi       up\nworker    down",
            "Name\tState\napi\tup\nworker\tdown",
        ] {
            assert_eq!(
                blocks(&format!("Results:\n{table}\n\nDone.")),
                vec![
                    Block::Paragraph("Results:".to_owned()),
                    Block::Code(String::new(), table.lines().map(str::to_owned).collect()),
                    Block::Paragraph("Done.".to_owned()),
                ],
                "{table}"
            );
        }
        assert_eq!(
            blocks("An ordinary sentence.\nAnother sentence follows.\n\nUse a | b in the shell."),
            vec![
                Block::Paragraph("An ordinary sentence. Another sentence follows.".to_owned()),
                Block::Paragraph("Use a | b in the shell.".to_owned()),
            ]
        );
    }

    #[test]
    fn fenced_tables_remain_literal_code() {
        let table = "| Name | State |\n| --- | --- |\n| api | up |";
        assert_eq!(
            blocks(&format!("```text\n{table}\n```")),
            vec![Block::Code(
                "text".to_owned(),
                table.lines().map(str::to_owned).collect(),
            )]
        );
    }

    #[test]
    fn wide_code_and_tables_scroll_instead_of_wrapping_or_widening_the_pane() {
        const PANE_WIDTH: f32 = 180.0;
        const PANE_HEIGHT: f32 = 480.0;
        const LAYOUT_TOLERANCE: f32 = 1.0;
        let code = "an_unbroken_identifier_that_is_far_wider_than_the_available_chat_pane";
        let text = format!(
            "```\n{code}\n```\n\n| Name | State |\n| --- | --- |\n| api | up |\n| worker | {code} |"
        );
        let context = egui::Context::default();
        let mut labels = Vec::new();
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(PANE_WIDTH, PANE_HEIGHT),
                )),
                ..Default::default()
            };
            let mut output = context.run_ui(input, |ui| {
                ui.set_max_width(PANE_WIDTH);
                render(ui, Ink::pane(&Palette::dark()), &text);
                assert!(ui.min_rect().width() <= PANE_WIDTH + LAYOUT_TOLERANCE);
            });
            labels.clear();
            for clipped in std::mem::take(&mut output.shapes) {
                collect_text_shapes(&clipped.shape, &mut labels);
            }
            output.drop_without_applying_deltas();
        }
        let code_label = labels
            .iter()
            .find(|(text, _, _)| text == code)
            .expect("code");
        assert!(code_label.2 <= CODE_TEXT_SIZE * LINE_SPACING + LAYOUT_TOLERANCE);
        for (header, cell) in [("Name", "api"), ("State", "up")] {
            let header = labels
                .iter()
                .find(|(text, _, _)| text == header)
                .expect("header");
            let cell = labels
                .iter()
                .find(|(text, _, _)| text == cell)
                .expect("cell");
            assert!(
                (header.1.x - cell.1.x).abs() <= LAYOUT_TOLERANCE,
                "{labels:?}"
            );
            assert!(header.1.y < cell.1.y, "{labels:?}");
        }
    }

    #[test]
    fn headings_need_a_space_and_six_levels_max() {
        assert_eq!(heading_level("### three"), Some(3));
        assert_eq!(heading_level("#nospace"), None);
        assert_eq!(heading_level("####### seven"), None);
        assert_eq!(numbered("12. item"), Some((12, "item".to_owned())));
        assert_eq!(numbered("12 item"), None);
        assert_eq!(numbered("item"), None);
    }

    #[test]
    fn heading_sizes_have_a_clear_visual_hierarchy() {
        assert!(heading_size(1) >= BODY_TEXT_SIZE + 8.0);
        assert!(heading_size(1) > heading_size(2));
        assert!(heading_size(2) > heading_size(3));
        assert!(heading_size(3) > heading_size(4));
        assert!(heading_size(4) > heading_size(5));
        assert!(heading_size(5) > heading_size(6));
    }

    #[test]
    fn wrapped_list_items_have_an_indented_text_column() {
        const NARROW_WIDTH: f32 = 180.0;
        let context = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(NARROW_WIDTH, 240.0),
            )),
            ..Default::default()
        };
        let mut output = context.run_ui(input, |context| {
            egui::CentralPanel::default().show(context, |ui| {
                ui.set_max_width(NARROW_WIDTH);
                render_list_item(
                    ui,
                    "•".to_owned(),
                    "This list item is long enough to wrap onto multiple lines in a narrow pane.",
                    Ink::pane(&Palette::dark()),
                    0,
                    0,
                    &mut Laid::default(),
                );
            });
        });
        let mut labels = Vec::new();
        for clipped in std::mem::take(&mut output.shapes) {
            collect_text_shapes(&clipped.shape, &mut labels);
        }
        output.drop_without_applying_deltas();
        let marker = labels
            .iter()
            .find(|(text, _, _)| text == "•")
            .expect("bullet marker");
        let item = labels
            .iter()
            .find(|(text, _, _)| text.starts_with("This list item"))
            .expect("wrapped list item");
        assert!(item.1.x > marker.1.x, "{labels:?}");
        assert!(item.2 > BODY_TEXT_SIZE * 2.0, "{labels:?}");
    }

    fn collect_text_shapes(shape: &egui::Shape, labels: &mut Vec<(String, egui::Pos2, f32)>) {
        match shape {
            egui::Shape::Text(text) => labels.push((
                text.galley.text().to_owned(),
                text.pos,
                text.galley.size().y,
            )),
            egui::Shape::Vec(children) => {
                for child in children {
                    collect_text_shapes(child, labels);
                }
            }
            _ => {}
        }
    }

    #[test]
    fn a_plain_message_is_one_paragraph() {
        assert_eq!(blocks("just words"), vec![Block::Paragraph("just words".to_owned())]);
        assert!(blocks("").is_empty());
    }
}
