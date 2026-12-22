//! The Files plugin: a directory browser for SSH and Local sessions.
//!
//! The pane mirrors the reference file manager: a connection status bar, an
//! action toolbar, breadcrumbs, a sortable table with mode and date columns,
//! multi-selection, a row context menu and the dialogs that change the browsed
//! filesystem (new folder, rename, permissions, delete). Over SSH the bytes travel
//! through SFTP; on a Local tab the same requests run on this machine, so the pane
//! looks and behaves the same either way.

use std::io::Cursor;
use std::sync::mpsc::Receiver;

use egui::Ui;
use wassh_core::HeaderHealth;
use wassh_core::colors;
use wassh_core::{Palette, SessionStatus};
use wassh_ui::widgets::{
    Button, ButtonKind, MenuItem, context_menu, dialog_width, faded, footer, modal,
    resizable_modal, small_button, small_button_enabled, text_input,
};

use crate::plugin::{Plugin, PluginContext, SessionAccess};
use crate::{PluginId, PluginManifest};
use wassh_ui::to_color32;

/// One row of the remote directory listing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SftpEntry {
    /// File name without its directory.
    pub name: String,
    /// Full remote path.
    pub path: String,
    /// Whether this entry is a directory.
    pub is_dir: bool,
    /// Whether this entry is a symbolic link.
    pub is_link: bool,
    /// Size in bytes.
    pub size: u64,
    /// Modification time in seconds since the Unix epoch.
    pub modified: Option<u64>,
    /// POSIX permission bits, when the server reported them.
    pub permissions: Option<u32>,
}

/// A finished directory listing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SftpListing {
    /// Directory that was listed.
    pub path: String,
    /// Its entries.
    pub entries: Vec<SftpEntry>,
}

/// File access handed to the plugin by the session.
///
/// An SSH tab serves these over its SFTP subsystem; a Local tab answers them from
/// this machine, so a pane never needs to know which one it is talking to.
pub trait SftpAccess {
    /// Ask for `path` to be listed. Cheap to call every frame: repeats are ignored once a
    /// request for the same path has been made.
    fn request_listing(&mut self, path: &str);

    /// List `path` again, even if it was already listed.
    fn refresh(&mut self, path: &str);

    /// The most recent completed listing, if any.
    fn listing(&self) -> Option<&SftpListing>;

    /// Changes whenever [`Self::listing`] is replaced, so a pane can tell whether the copy
    /// it holds is still current.
    fn listing_revision(&self) -> u64;

    /// Whether a listing is in flight.
    fn is_loading(&self) -> bool;

    /// The last error, if the previous request failed.
    fn error(&self) -> Option<&str>;

    /// Copy the local file at `local` to the remote file at `remote`.
    fn upload(&mut self, local: &str, remote: &str);

    /// Replace the remote file at `remote` with these bytes.
    fn write_file(&mut self, remote: &str, content: Vec<u8>);

    /// Copy the remote file at `remote` to the local file at `local`.
    fn download(&mut self, remote: &str, local: &str);

    /// Whether a transfer is in flight.
    fn is_transferring(&self) -> bool;

    /// The result line of the last finished transfer.
    fn transfer_status(&self) -> Option<&str>;

    /// Whether the last finished transfer failed.
    ///
    /// A result line is not a verdict: "No such file or directory" is one, and it is not a file
    /// that was written. A caller that must not report a silent success asks this.
    fn transfer_failed(&self) -> bool;

    /// Record a problem the browser found before it could start a request.
    fn report_problem(&mut self, message: &str);

    /// Resolve `path` to an absolute one — `"."` is the login directory.
    ///
    /// Starts the request and returns the answer once it has arrived, so a pane can call
    /// it every frame.
    fn resolve(&mut self, path: &str) -> Option<String>;

    /// Create a directory at `path`.
    fn mkdir(&mut self, path: &str);

    /// Rename `from` to `to`.
    fn rename(&mut self, from: &str, to: &str);

    /// Delete `path`, and everything under it when it is a directory.
    fn remove(&mut self, path: &str, is_dir: bool);

    /// Change the mode bits of `path`.
    fn chmod(&mut self, path: &str, mode: u32);

    /// Start reading the first `max_bytes` of `path`, answering on a later frame.
    fn read(&mut self, path: &str, max_bytes: u64) -> Option<FileContent>;

    /// Upload several local files in order.
    fn upload_many(&mut self, items: Vec<(String, String)>);

    /// Download several remote files in order.
    fn download_many(&mut self, items: Vec<(String, String)>);

    /// Copy remote files to other remote paths, or move them when `move_items`.
    fn copy_many(&mut self, items: Vec<(String, String)>, move_items: bool);

    /// How far the request in flight has got.
    fn progress(&self) -> Option<(u64, Option<u64>)>;

    /// Fetch each path (file or whole directory) into `dir` on this machine.
    fn download_tree(&mut self, items: Vec<String>, dir: &str);

    /// Upload each path (a file or a whole directory tree) into `dir`.
    fn upload_tree(&mut self, items: Vec<String>, dir: &str);

    /// Fetch `items` into a temporary directory and write `archive` from it.
    fn download_zip(&mut self, items: Vec<String>, archive: &str);

    /// The transfer list: finished, running, then queued.
    fn transfers(&self) -> Vec<TransferRow>;

    /// Stop the active file transfer.
    fn stop_transfer(&mut self) {}

    /// Run the failed transfer again, continuing where it stopped.
    fn retry(&mut self);
}

/// A file prefix, as the viewer shows it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FileContent {
    /// Bytes that were read.
    pub data: Vec<u8>,
    /// Whether the file continues past them.
    pub truncated: bool,
}

/// How a queued transfer is doing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TransferState {
    /// Waiting for the one before it.
    #[default]
    Queued,
    /// Moving bytes right now.
    Running,
    /// Finished.
    Done,
    /// Stopped with an error; it can be resumed.
    Failed,
}

/// Which way a transfer moves bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TransferDirection {
    /// Local file to the remote folder.
    #[default]
    Upload,
    /// Remote file to the local disk.
    Download,
    /// Remote tree into a local archive.
    Zip,
    /// Remote file to another remote path.
    Copy,
}

impl TransferDirection {
    /// The label the transfer list shows, as the reference writes it.
    pub fn label(self) -> &'static str {
        match self {
            Self::Upload => "⬆ Upload",
            Self::Download => "⬇ Download",
            Self::Zip => "⬇ Download ZIP",
            Self::Copy => "⇄ Copy",
        }
    }
}

/// One line of the transfer list.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TransferRow {
    /// Which way the bytes move.
    pub direction: TransferDirection,
    /// Remote path the transfer is about.
    pub path: String,
    /// Bytes moved so far.
    pub done: u64,
    /// Bytes in total, when known.
    pub total: Option<u64>,
    /// Alternate amount text for non-byte progress such as scanned entries.
    pub progress_text: Option<String>,
    /// Where it is in its life.
    pub state: TransferState,
}

impl TransferRow {
    /// Completion from 0 to 1, when the total is known.
    pub fn fraction(&self) -> Option<f32> {
        match self.total {
            Some(total) if total > 0 => {
                Some((self.done as f64 / total as f64).clamp(0.0, 1.0) as f32)
            }
            _ => None,
        }
    }
}

/// One entry of a ZIP archive, read from its central directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ZipEntry {
    /// Path inside the archive.
    pub name: String,
    /// Uncompressed size.
    pub size: u64,
    /// Whether it is a directory entry.
    pub is_dir: bool,
}

/// Whether `name` looks like an archive the viewer can list.
pub fn is_zip(name: &str) -> bool {
    name.to_lowercase().ends_with(".zip")
}

/// Entry names of a ZIP archive.
///
/// The central directory is plain, so this needs no decompression and works for
/// any ZIP (deflated entries included). ZIP64 archives are refused rather than
/// mis-read.
pub fn zip_entries(bytes: &[u8]) -> Option<Vec<ZipEntry>> {
    const EOCD: &[u8] = b"PK\x05\x06";
    const CENTRAL: &[u8] = b"PK\x01\x02";
    if bytes.len() < 22 {
        return None;
    }
    // The end-of-central-directory record sits in the last 64 KB.
    let window = bytes.len().saturating_sub(65_557);
    let eocd = bytes[window..]
        .windows(4)
        .rposition(|window| window == EOCD)
        .map(|offset| window + offset)?;
    let read = |at: usize, width: usize| -> Option<u64> {
        let slice = bytes.get(at..at + width)?;
        let mut value = 0u64;
        for byte in slice.iter().rev() {
            value = (value << 8) | u64::from(*byte);
        }
        Some(value)
    };
    let count = read(eocd + 10, 2)?;
    let directory_at = read(eocd + 16, 4)? as usize;
    if read(eocd + 12, 4)? as usize == 0 && count == 0xffff {
        // ZIP64: the real offsets live in an extra record.
        return None;
    }

    let mut entries = Vec::new();
    let mut at = directory_at;
    for _ in 0..count {
        if bytes.get(at..at + 4)? != CENTRAL {
            break;
        }
        let size = read(at + 24, 4)?;
        let name_len = read(at + 28, 2)? as usize;
        let extra_len = read(at + 30, 2)? as usize;
        let comment_len = read(at + 32, 2)? as usize;
        let name = String::from_utf8_lossy(bytes.get(at + 46..at + 46 + name_len)?).into_owned();
        entries.push(ZipEntry {
            is_dir: name.ends_with('/'),
            name,
            size,
        });
        at += 46 + name_len + extra_len + comment_len;
    }
    Some(entries)
}

/// How much of a file the viewer pulls down.
pub const VIEW_BYTES: u64 = 256 * 1024;
/// Maximum bytes read for an image preview.
pub const IMAGE_PREVIEW_BYTES: u64 = 32 * 1024 * 1024;
/// Maximum bytes read for a PDF preview.
pub const PDF_PREVIEW_BYTES: u64 = 32 * 1024 * 1024;
/// Archives are read whole (the central directory sits at the end), so they get
/// a far bigger cap than a text preview.
pub const ARCHIVE_BYTES: u64 = 32 * 1024 * 1024;
const VIEWER_DEFAULT_WIDTH: f32 = 720.0;
const VIEWER_DEFAULT_HEIGHT: f32 = 640.0;
const PDF_PREVIEW_MAX_DIMENSION: f32 = 2048.0;
const PDF_PREVIEW_MAX_PIXELS: f64 = 4_194_304.0;
const IMAGE_DECODE_MAX_DIMENSION: u32 = 32_768;
const IMAGE_DECODE_MAX_PIXELS: u64 = 64 * 1024 * 1024;
const IMAGE_DECODE_MAX_ALLOC: u64 = 512 * 1024 * 1024;
const IMAGE_PREVIEW_REPAINT_INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);
const VIEWER_FOOTER_HEIGHT: f32 = wassh_ui::widgets::modal::FOOTER_HEIGHT;

/// Settings key for the directory the save dialog starts in.
const SAVE_DIR_KEY: &str = "saveDir";

/// A dialog that changes the remote filesystem.
#[derive(Clone, Debug, PartialEq, Eq)]
enum FileDialog {
    NewFolder {
        name: String,
    },
    Rename {
        path: String,
        name: String,
    },
    Permissions {
        path: String,
        mode: String,
    },
    Delete {
        /// Path and whether it is a directory.
        targets: Vec<(String, bool)>,
        focus_confirmation: bool,
    },
}

/// The file viewer's state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Viewer {
    /// Remote path being shown.
    pub path: String,
    /// Name shown in the title.
    pub name: String,
    /// Size the file reports, so the header can say "text · 1.0 KB of 4.0 KB".
    pub total: Option<u64>,
    /// An explicitly selected view; `None` chooses a mode from the file type.
    pub mode: Option<ViewerMode>,
}

/// A file viewer presentation mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ViewerMode {
    #[default]
    Plain,
    Markdown,
    Hex,
    Image,
    Pdf,
}

enum ImagePreview {
    Loading {
        path: String,
        result: Receiver<Result<DecodedImage, String>>,
    },
    Ready {
        path: String,
        texture: egui::TextureHandle,
    },
    Failed {
        path: String,
        error: String,
    },
}

enum PdfPreview {
    Loading {
        path: String,
        page: usize,
        page_count: Option<usize>,
        result: Receiver<Result<RenderedPdfPage, String>>,
    },
    Ready {
        path: String,
        page: usize,
        page_count: usize,
        texture: egui::TextureHandle,
    },
    Failed {
        path: String,
        page: usize,
        page_count: Option<usize>,
        error: String,
    },
}

#[derive(Clone)]
enum ImagePreviewDisplay {
    Loading,
    Ready(egui::TextureHandle),
    Failed(String),
}

impl ImagePreview {
    fn path(&self) -> &str {
        match self {
            Self::Loading { path, .. } | Self::Ready { path, .. } | Self::Failed { path, .. } => {
                path
            }
        }
    }
}

struct DecodedImage {
    width: usize,
    height: usize,
    rgba: Vec<u8>,
}

struct RenderedPdfPage {
    page_count: usize,
    image: DecodedImage,
}

/// What a click in the pane asked for.
enum Intent {
    Navigate(String),
    Refresh,
    /// Choose local files to send into the folder on screen.
    PickUpload,
    Download,
    View(String),
    Copy,
    Paste,
    Zip,
}

/// What a context-menu item does.
#[derive(Clone, Debug)]
enum MenuAction {
    Open(String),
    View(String),
    Copy,
    Download,
    /// ZIP of the selection, or of the row the menu was opened on.
    ZipSelection,
    Rename,
    Permissions,
    Delete,
    Paste,
    NewFolder,
    Upload,
    /// ZIP of the folder on screen.
    ZipFolder,
    Refresh,
}

/// Which OS dialog is open.
#[derive(Clone, Debug)]
enum NativeDialog {
    /// `⬆ Upload…`: pick local files to send into the folder on screen.
    Upload,
    /// Save one remote file.
    Save {
        /// Remote path being saved.
        remote: String,
    },
    /// Save the archive being built.
    Archive {
        /// Remote paths that go into it.
        items: Vec<String>,
    },
    /// Save the chosen items into one folder.
    Folder {
        /// Remote paths that are fetched into it.
        items: Vec<String>,
    },
}

/// What a dialog thread answered.
struct Answer {
    /// Files chosen by an open dialog.
    files: Vec<std::path::PathBuf>,
    /// Path chosen by a save dialog.
    path: Option<std::path::PathBuf>,
    /// How long the dialog was up.
    elapsed: std::time::Duration,
}

/// An OS dialog running on its own thread, polled once a frame.
struct PendingDialog {
    answers: std::sync::mpsc::Receiver<Answer>,
    kind: NativeDialog,
    started: std::time::Instant,
}

/// A OS dialog that comes back faster than this was never really shown: the
/// portal (and its zenity fallback) are missing, so the pane uses its own
/// browser instead of leaving the button dead.
const NATIVE_MIN_INTERACTION: std::time::Duration = std::time::Duration::from_millis(200);

/// Whether this build may open OS dialogs.
///
/// Tests never do: a `cargo test` run must not pop a real window, so they take
/// the in-pane fallback every time.
const fn native_dialogs_enabled() -> bool {
    !cfg!(test)
}

/// What the pane is asking the user for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SaveKind {
    /// One file, under the typed name.
    File,
    /// One archive, under the typed name.
    Archive,
    /// Every marked item, into the chosen folder under its own name.
    Folder,
}

/// A download that is waiting for the user to say where it lands.
///
/// There is no default destination: nothing is written until the save dialog is
/// confirmed.
#[derive(Clone, Debug, PartialEq, Eq)]
struct SaveRequest {
    /// Remote paths being saved.
    items: Vec<String>,
    /// What the dialog is collecting.
    kind: SaveKind,
    /// Directory the browser shows.
    dir: String,
    /// Name the file (or archive) gets; unused for a folder.
    name: String,
}

/// A listing as the table measured it: the row order, the text of the three narrow
/// columns and the width each column asks for.
///
/// Measuring an entry lays out four galleys and formats three strings, and the order is a
/// sort that lowercases names, so it is all held until the listing or the pane width
/// changes.
#[derive(Default)]
struct TableCache {
    /// Listing revision the measurements belong to.
    revision: u64,
    /// Pane width they were measured at.
    width: f32,
    /// Row order, as indices into the listing's entries.
    order: Vec<usize>,
    /// Size, permissions and modified text per entry, in listing order.
    cells: Vec<CellTexts>,
    /// Widest name, icon and trailing gap included.
    name_need: f32,
    /// What the size, permissions and modified columns need.
    narrow: [f32; 3],
}

/// The text of one row's columns, formatted once per listing.
struct CellTexts {
    /// Name with the link mark, as the name column draws it.
    name: String,
    /// Size column.
    size: String,
    /// Permissions column.
    mode: String,
    /// Modified column.
    date: String,
}

/// Where the browser is looking, and what it remembers between frames.
pub struct Files {
    /// Directory currently shown.
    path: String,
    /// Path typed into the address bar, before Enter.
    draft: String,
    /// Rows the user selected, by path.
    selected: Vec<String>,
    /// Row a shift-click range starts from.
    anchor: Option<String>,
    /// Open dialog, if any.
    dialog: Option<FileDialog>,
    /// Where the context menu is open, and the row it was opened on (`None`
    /// for the empty space under the rows).
    menu: Option<(egui::Pos2, Option<String>)>,
    /// One-line result of the last action, and whether it failed.
    notice: Option<(String, bool)>,
    /// When the notice appeared, so it can fade out like the reference.
    notice_at: f64,
    /// Notice this pane has already timed, so a new one restarts the clock.
    notice_seen: Option<(String, bool)>,
    /// Entries of the listing on screen, for lookups while a menu is open.
    entries: Vec<SftpEntry>,
    /// The listing on screen, kept until the session replaces it.
    listing: SftpListing,
    /// Revision of [`Self::listing`], so an unchanged listing is not copied again.
    listing_revision: u64,
    /// Paths copied with Copy/Cut, and whether Paste should move them.
    clipboard: Vec<String>,
    clipboard_cut: bool,
    /// File shown in the viewer, if any.
    viewer: Option<Viewer>,
    /// Decoded image preview for the open file.
    image_preview: Option<ImagePreview>,
    fitted_image: Option<egui::TextureId>,
    viewer_resize: Option<egui::Vec2>,
    pdf_preview: Option<PdfPreview>,
    pdf_page: usize,
    image_fullscreen: bool,
    /// Local browser used to choose the files to upload, and its directory.
    picker: Option<String>,
    /// Archive the next ZIP request should write, plus what goes in it.
    pending_zip: Option<(Vec<String>, String)>,
    /// Download waiting for the user to choose a destination (the in-pane
    /// fallback for machines without a desktop portal).
    save: Option<SaveRequest>,
    /// Native dialog in flight.
    native: Option<PendingDialog>,
    /// Directory the save dialog last used, remembered between saves.
    save_dir: String,
    /// Local files chosen in the picker, ready to upload.
    picker_selected: Vec<String>,
    /// State line the pane header shows: the text and how it reads.
    caption: (String, HeaderHealth),
    /// What the table measured for the listing on screen.
    table: TableCache,
    /// The file drag the platform still reports is over the pane has already ended.
    stale_drag: bool,
    /// File paths currently being dragged within the listing.
    dragged_files: Option<Vec<(String, String)>>,
}

impl Default for Files {
    fn default() -> Self {
        Self {
            path: String::new(),
            draft: String::new(),
            selected: Vec::new(),
            anchor: None,
            dialog: None,
            menu: None,
            notice: None,
            notice_at: 0.0,
            notice_seen: None,
            entries: Vec::new(),
            listing: SftpListing::default(),
            // No listing can carry this revision, so the first draw always copies one.
            listing_revision: u64::MAX,
            clipboard: Vec::new(),
            clipboard_cut: false,
            viewer: None,
            image_preview: None,
            fitted_image: None,
            viewer_resize: None,
            pdf_preview: None,
            pdf_page: 0,
            image_fullscreen: false,
            picker: None,
            pending_zip: None,
            save: None,
            native: None,
            save_dir: String::new(),
            picker_selected: Vec::new(),
            caption: (String::new(), HeaderHealth::Bad),
            table: TableCache::default(),
            stale_drag: false,
            dragged_files: None,
        }
    }
}

impl Files {
    /// Read the persisted switches back into this pane.
    fn apply_settings(&mut self, settings: &serde_json::Map<String, serde_json::Value>) {
        if let Some(dir) = settings
            .get(SAVE_DIR_KEY)
            .and_then(serde_json::Value::as_str)
        {
            dir.clone_into(&mut self.save_dir);
        }
    }

    fn image_preview(
        &mut self,
        ctx: &egui::Context,
        path: &str,
        name: &str,
        bytes: &[u8],
    ) -> ImagePreviewDisplay {
        if self
            .image_preview
            .as_ref()
            .is_none_or(|preview| preview.path() != path)
        {
            let (sender, receiver) = std::sync::mpsc::channel();
            let name = name.to_owned();
            let bytes = bytes.to_vec();
            let result = std::thread::Builder::new()
                .name("sftp-image-preview".to_owned())
                .spawn(move || {
                    let _ = sender.send(decode_image_preview(&name, &bytes));
                });
            self.image_preview = Some(match result {
                Ok(_) => ImagePreview::Loading {
                    path: path.to_owned(),
                    result: receiver,
                },
                Err(error) => ImagePreview::Failed {
                    path: path.to_owned(),
                    error: format!("Could not start image decoder: {error}"),
                },
            });
        }

        let completed = match self.image_preview.as_ref() {
            Some(ImagePreview::Loading { result, .. }) => match result.try_recv() {
                Ok(result) => Some(result),
                Err(std::sync::mpsc::TryRecvError::Empty) => None,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => Some(Err(
                    "Image decoder stopped without returning a result.".to_owned(),
                )),
            },
            _ => None,
        };
        if let Some(result) = completed {
            self.image_preview = Some(match result {
                Ok(image) => {
                    let color_image = egui::ColorImage::from_rgba_unmultiplied(
                        [image.width, image.height],
                        &image.rgba,
                    );
                    ImagePreview::Ready {
                        path: path.to_owned(),
                        texture: ctx.load_texture(
                            format!("sftp-image-preview-{path}"),
                            color_image,
                            egui::TextureOptions::LINEAR,
                        ),
                    }
                }
                Err(error) => ImagePreview::Failed {
                    path: path.to_owned(),
                    error,
                },
            });
        }
        match self.image_preview.as_ref() {
            Some(ImagePreview::Loading { .. }) => ImagePreviewDisplay::Loading,
            Some(ImagePreview::Ready { texture, .. }) => {
                ImagePreviewDisplay::Ready(texture.clone())
            }
            Some(ImagePreview::Failed { error, .. }) => ImagePreviewDisplay::Failed(error.clone()),
            None => ImagePreviewDisplay::Failed("Image preview is unavailable.".to_owned()),
        }
    }

    fn pdf_preview(
        &mut self,
        ctx: &egui::Context,
        path: &str,
        bytes: &[u8],
        page: usize,
    ) -> (ImagePreviewDisplay, Option<usize>) {
        let page_count = self.pdf_preview.as_ref().and_then(|preview| match preview {
            PdfPreview::Loading {
                path: preview_path,
                page_count,
                ..
            }
            | PdfPreview::Failed {
                path: preview_path,
                page_count,
                ..
            } if preview_path == path => *page_count,
            PdfPreview::Ready {
                path: preview_path,
                page_count,
                ..
            } if preview_path == path => Some(*page_count),
            _ => None,
        });
        let matching_page = self.pdf_preview.as_ref().is_some_and(|preview| {
            matches!(
                preview,
                PdfPreview::Loading {
                    path: preview_path,
                    page: preview_page,
                    ..
                }
                    | PdfPreview::Ready {
                        path: preview_path,
                        page: preview_page,
                        ..
                    }
                    | PdfPreview::Failed {
                        path: preview_path,
                        page: preview_page,
                        ..
                    } if preview_path == path && *preview_page == page
            )
        });
        if !matching_page {
            let (sender, receiver) = std::sync::mpsc::channel();
            let bytes = bytes.to_vec();
            let result = std::thread::Builder::new()
                .name("sftp-pdf-preview".to_owned())
                .spawn(move || {
                    let _ = sender.send(decode_pdf_page(&bytes, page));
                });
            self.pdf_preview = Some(match result {
                Ok(_) => PdfPreview::Loading {
                    path: path.to_owned(),
                    page,
                    page_count,
                    result: receiver,
                },
                Err(error) => PdfPreview::Failed {
                    path: path.to_owned(),
                    page,
                    page_count,
                    error: format!("Could not start PDF renderer: {error}"),
                },
            });
        }

        let completed = match self.pdf_preview.as_ref() {
            Some(PdfPreview::Loading { result, .. }) => match result.try_recv() {
                Ok(result) => Some(result),
                Err(std::sync::mpsc::TryRecvError::Empty) => None,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => Some(Err(
                    "PDF renderer stopped without returning a result.".to_owned(),
                )),
            },
            _ => None,
        };
        if let Some(result) = completed {
            let prior_page_count = page_count;
            self.pdf_preview = Some(match result {
                Ok(rendered) => {
                    let color_image = egui::ColorImage::from_rgba_unmultiplied(
                        [rendered.image.width, rendered.image.height],
                        &rendered.image.rgba,
                    );
                    PdfPreview::Ready {
                        path: path.to_owned(),
                        page,
                        page_count: rendered.page_count,
                        texture: ctx.load_texture(
                            format!("sftp-pdf-preview-{path}-{page}"),
                            color_image,
                            egui::TextureOptions::LINEAR,
                        ),
                    }
                }
                Err(error) => PdfPreview::Failed {
                    path: path.to_owned(),
                    page,
                    page_count: prior_page_count,
                    error,
                },
            });
        }
        let page_count = self.pdf_preview.as_ref().and_then(|preview| match preview {
            PdfPreview::Loading {
                path: preview_path,
                page_count,
                ..
            }
            | PdfPreview::Failed {
                path: preview_path,
                page_count,
                ..
            } if preview_path == path => *page_count,
            PdfPreview::Ready {
                path: preview_path,
                page_count,
                ..
            } if preview_path == path => Some(*page_count),
            _ => None,
        });
        let display = match self.pdf_preview.as_ref() {
            Some(PdfPreview::Loading {
                path: preview_path,
                page: preview_page,
                ..
            }) if preview_path == path && *preview_page == page => ImagePreviewDisplay::Loading,
            Some(PdfPreview::Ready {
                path: preview_path,
                page: preview_page,
                texture,
                ..
            }) if preview_path == path && *preview_page == page => {
                ImagePreviewDisplay::Ready(texture.clone())
            }
            Some(PdfPreview::Failed {
                path: preview_path,
                page: preview_page,
                error,
                ..
            }) if preview_path == path && *preview_page == page => {
                ImagePreviewDisplay::Failed(error.clone())
            }
            _ => ImagePreviewDisplay::Failed("PDF preview is unavailable.".to_owned()),
        };
        (display, page_count)
    }

    fn next_image(&self, current_path: &str) -> Option<&SftpEntry> {
        let order = sort_entries(&self.entries);
        let current = order
            .iter()
            .position(|index| self.entries[*index].path == current_path)?;
        (1..order.len())
            .map(|offset| &self.entries[order[(current + offset) % order.len()]])
            .find(|entry| !entry.is_dir && is_image_file(&entry.name))
    }

    fn previous_image(&self, current_path: &str) -> Option<&SftpEntry> {
        let order = sort_entries(&self.entries);
        let current = order
            .iter()
            .position(|index| self.entries[*index].path == current_path)?;
        (1..order.len())
            .map(|offset| &self.entries[order[(current + order.len() - offset) % order.len()]])
            .find(|entry| !entry.is_dir && is_image_file(&entry.name))
    }

    fn show_fullscreen_image(
        &mut self,
        ui: &mut Ui,
        viewer: &Viewer,
        preview: Option<&ImagePreviewDisplay>,
    ) {
        let ctx = ui.ctx();
        if self.dialog.is_none() && ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
            self.viewer = None;
            self.image_preview = None;
            self.image_fullscreen = false;
            return;
        }
        if self.dialog.is_none()
            && ctx.input(|input| input.key_pressed(egui::Key::Backspace))
            && let Some(entry) = self.previous_image(&viewer.path)
        {
            self.viewer = Some(Viewer {
                path: entry.path.clone(),
                name: entry.name.clone(),
                total: Some(entry.size),
                mode: Some(ViewerMode::Image),
            });
            self.image_preview = None;
            return;
        }
        if self.dialog.is_none()
            && ctx.input(|input| input.key_pressed(egui::Key::Space))
            && let Some(entry) = self.next_image(&viewer.path)
        {
            self.viewer = Some(Viewer {
                path: entry.path.clone(),
                name: entry.name.clone(),
                total: Some(entry.size),
                mode: Some(ViewerMode::Image),
            });
            self.image_preview = None;
            return;
        }

        let screen = ctx.content_rect();
        egui::Area::new(
            ui.scope_id()
                .with(("sftp-image-fullscreen", viewer.path.as_str())),
        )
        .order(egui::Order::Foreground)
        .fixed_pos(screen.min)
        .interactable(true)
        .show(ctx, |ui| {
            let (rect, _) = ui.allocate_exact_size(screen.size(), egui::Sense::hover());
            ui.painter().rect_filled(rect, 0.0, egui::Color32::BLACK);
            match preview {
                Some(ImagePreviewDisplay::Ready(texture)) => {
                    let size = fit_image_size(texture.size_vec2(), rect.size());
                    let image_rect = egui::Rect::from_center_size(rect.center(), size);
                    ui.painter().image(
                        texture.id(),
                        image_rect,
                        egui::Rect::from_min_max(egui::Pos2::ZERO, egui::Pos2::new(1.0, 1.0)),
                        egui::Color32::WHITE,
                    );
                }
                Some(ImagePreviewDisplay::Loading) => {
                    ctx.request_repaint_after(IMAGE_PREVIEW_REPAINT_INTERVAL);
                    ui.painter().text(
                        rect.center(),
                        egui::Align2::CENTER_CENTER,
                        "Loading image…",
                        egui::FontId::proportional(14.0),
                        egui::Color32::WHITE,
                    );
                }
                Some(ImagePreviewDisplay::Failed(error)) => {
                    ui.painter().text(
                        rect.center(),
                        egui::Align2::CENTER_CENTER,
                        error,
                        egui::FontId::proportional(14.0),
                        egui::Color32::WHITE,
                    );
                }
                None => {
                    ui.painter().text(
                        rect.center(),
                        egui::Align2::CENTER_CENTER,
                        "Image preview is unavailable.",
                        egui::FontId::proportional(14.0),
                        egui::Color32::WHITE,
                    );
                }
            }
        });
    }

    /// Directory the browser shows.
    pub fn current_path(&self) -> &str {
        &self.path
    }

    /// Paths currently selected.
    pub fn selection(&self) -> &[String] {
        &self.selected
    }

    /// Whether `path` is selected.
    fn is_selected(&self, path: &str) -> bool {
        self.selected.iter().any(|selected| selected == path)
    }

    fn select_only(&mut self, path: &str) {
        self.selected = vec![path.to_owned()];
        self.anchor = Some(path.to_owned());
    }

    fn toggle(&mut self, path: &str) {
        if let Some(index) = self.selected.iter().position(|entry| entry == path) {
            self.selected.remove(index);
        } else {
            self.selected.push(path.to_owned());
        }
        self.anchor = Some(path.to_owned());
    }

    /// Select everything between the anchor and `path`, in visible order.
    fn select_range(&mut self, visible: &[&str], path: &str) {
        let Some(anchor) = self.anchor.clone() else {
            self.select_only(path);
            return;
        };
        let from = visible.iter().position(|entry| *entry == anchor);
        let to = visible.iter().position(|entry| *entry == path);
        match (from, to) {
            (Some(from), Some(to)) => {
                let (low, high) = if from <= to { (from, to) } else { (to, from) };
                self.selected = visible[low..=high]
                    .iter()
                    .map(|entry| (*entry).to_owned())
                    .collect();
            }
            _ => self.select_only(path),
        }
    }
}

/// The parent of `path`, or `None` at the root.
pub fn parent_path(path: &str) -> Option<String> {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    match trimmed.rfind('/') {
        Some(0) => Some("/".to_owned()),
        Some(index) => Some(trimmed[..index].to_owned()),
        None => None,
    }
}

/// Join a directory and a file name with exactly one `/` between them.
pub fn join_remote(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        return format!("/{name}");
    }
    if dir.ends_with('/') {
        format!("{dir}{name}")
    } else {
        format!("{dir}/{name}")
    }
}

/// The final component of a path, ignoring trailing separators.
pub fn file_name(path: &str) -> Option<&str> {
    let trimmed = path.trim_end_matches(['/', '\\']);
    trimmed
        .rsplit(['/', '\\'])
        .next()
        .filter(|name| !name.is_empty())
}

/// Human-readable size for the transfer lines.
pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut size = bytes as f64;
    let mut unit = 0;
    while size >= 1024.0 && unit + 1 < UNITS.len() {
        size /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{size:.1} {}", UNITS[unit])
    }
}

/// Size as the table shows it: no fraction from ten upwards.
pub fn format_entry_size(size: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    if size == 0 {
        // The reference's `formatBytes` shows a dash for nothing.
        return "—".to_owned();
    }
    let mut value = size as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if value >= 10.0 || unit == 0 {
        format!("{value:.0} {}", UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// Unix mode as three octal digits, e.g. `644`.
pub fn octal_mode(mode: u32) -> String {
    format!("{:03o}", mode & 0o777)
}

/// Parse a typed octal mode; `None` unless it is one to four octal digits.
pub fn parse_mode(text: &str) -> Option<u32> {
    let trimmed = text.trim();
    let trimmed = trimmed.strip_prefix("0o").unwrap_or(trimmed);
    if trimmed.is_empty()
        || trimmed.len() > 4
        || !trimmed.chars().all(|digit| ('0'..='7').contains(&digit))
    {
        return None;
    }
    u32::from_str_radix(trimmed, 8)
        .ok()
        .map(|mode| mode & 0o7777)
}

/// A name a file may be given: not empty, no separator, not a relative link.
pub fn valid_name(name: &str) -> bool {
    let name = name.trim();
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\u{0}'])
}

/// Icon the table shows for `entry`.
pub fn type_icon(entry: &SftpEntry) -> &'static str {
    if entry.is_dir {
        "📁"
    } else if entry.is_link {
        "🔗"
    } else {
        "📄"
    }
}

/// Indices of `entries` in table order.
///
/// This is the reference's `compareListEntries`: folders first, then names
/// compared case-insensitively and numerically, so `file2` sorts before
/// `file10`. There is no column sorting and no hidden-file filter.
pub fn sort_entries(entries: &[SftpEntry]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..entries.len()).collect();
    order.sort_by(|left, right| {
        let left = &entries[*left];
        let right = &entries[*right];
        let folders = right.is_dir.cmp(&left.is_dir);
        if folders != std::cmp::Ordering::Equal {
            return folders;
        }
        compare_names(&left.name, &right.name)
    });
    order
}

/// Case-insensitive, numeric-aware name comparison.
fn compare_names(left: &str, right: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;

    let left = left.to_lowercase();
    let right = right.to_lowercase();
    let mut left_chars = left.chars().peekable();
    let mut right_chars = right.chars().peekable();
    loop {
        match (left_chars.peek(), right_chars.peek()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(a), Some(b)) => {
                if a.is_ascii_digit() && b.is_ascii_digit() {
                    // Compare whole runs of digits as numbers.
                    let mut left_number = String::new();
                    while let Some(digit) = left_chars.peek().copied().filter(char::is_ascii_digit)
                    {
                        left_number.push(digit);
                        left_chars.next();
                    }
                    let mut right_number = String::new();
                    while let Some(digit) = right_chars.peek().copied().filter(char::is_ascii_digit)
                    {
                        right_number.push(digit);
                        right_chars.next();
                    }
                    let left_value = left_number.trim_start_matches('0');
                    let right_value = right_number.trim_start_matches('0');
                    let ordering = left_value
                        .len()
                        .cmp(&right_value.len())
                        .then_with(|| left_value.cmp(right_value));
                    if ordering != Ordering::Equal {
                        return ordering;
                    }
                } else {
                    let ordering = a.cmp(b);
                    if ordering != Ordering::Equal {
                        return ordering;
                    }
                    left_chars.next();
                    right_chars.next();
                }
            }
        }
    }
}

impl Plugin for Files {
    fn manifest(&self) -> PluginManifest {
        PluginId::Sftp.manifest()
    }

    fn header_status(&self) -> Option<(&str, HeaderHealth)> {
        (!self.caption.0.is_empty()).then_some((self.caption.0.as_str(), self.caption.1))
    }

    fn show(&mut self, ui: &mut Ui, context: &mut PluginContext<'_>) {
        let palette = context.palette;
        self.apply_settings(context.settings);
        let muted = to_color32(palette.text_muted);
        let now = ui.ctx().input(|input| input.time);

        let Some(access) = context.session.as_deref_mut() else {
            ui.label(
                egui::RichText::new("Files are available for SSH and Local sessions.")
                    .size(12.0)
                    .color(muted),
            );
            return;
        };

        // The browser opens in the login directory, like the reference.
        if self.path.is_empty() {
            match access.resolve(".") {
                Some(path) => {
                    self.path = path.clone();
                    self.draft = path;
                }
                None => {
                    ui.label(
                        egui::RichText::new("Opening the login directory…")
                            .size(12.0)
                            .color(muted),
                    );
                    return;
                }
            }
        }
        access.request_listing(&self.path);

        let connected = context.status == SessionStatus::Connected;
        self.caption = match context.status {
            SessionStatus::Connected => ("Connected".to_owned(), HeaderHealth::Ok),
            SessionStatus::Connecting
            | SessionStatus::Authenticating
            | SessionStatus::AwaitingHostKey
            | SessionStatus::Reconnecting => ("Connecting…".to_owned(), HeaderHealth::Warn),
            _ => ("Files not connected".to_owned(), HeaderHealth::Bad),
        };
        let listing = self.refresh_listing(access);
        let loading = access.is_loading();
        let error = access.error().map(str::to_owned);

        // Files dropped on the pane are uploaded into the directory on screen.
        let dropped: Vec<String> = ui.ctx().input(|input| {
            input
                .raw
                .dropped_files
                .iter()
                .map(|file| file.path().to_string_lossy().into_owned())
                .collect()
        });
        if !dropped.is_empty() && connected {
            self.upload_dropped(access, dropped, now);
        }

        self.poll_dialog(access, now);

        let mut intent = self.toolbar(ui, &palette, connected);
        if let Some(path) = self.path_bar(ui, &palette) {
            intent = Some(Intent::Navigate(path));
        }

        // A notice fades after a few seconds, like the reference's toast.
        if self.notice_seen != self.notice {
            self.notice_seen = self.notice.clone();
            self.notice_at = now;
        }
        let notice = self
            .notice
            .clone()
            .filter(|_| now - self.notice_at <= NOTICE_SECONDS);

        // The transfer list sits under the table and takes it own room.
        let transfers = access.transfers();
        let reserved = transfers_area_height(transfers.len());
        let table_height = (ui.available_height() - reserved).max(60.0);
        let table_top = ui.cursor().min;
        egui::ScrollArea::vertical()
            .id_salt("wassh-files")
            .max_height(table_height)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if let Some(clicked) =
                    self.table(ui, &palette, &listing, loading, error.as_deref(), access)
                {
                    intent = Some(clicked);
                }
            });
        let table_rect = egui::Rect::from_min_size(
            table_top,
            egui::Vec2::new(ui.available_width(), table_height),
        );
        if let Some((message, failed)) = &notice {
            paint_notice(ui, &palette, table_rect, message, *failed);
        }
        // The reference binds Delete and Ctrl+C inside the file view. Ours fire
        // while the pointer is over the table, and the key is consumed so the
        // terminal behind the pane never sees it (`forward_input` runs after the
        // panes are drawn).
        if connected
            && self.viewer.is_none()
            && !self.selected.is_empty()
            && ui.rect_contains_pointer(table_rect)
        {
            if ui
                .ctx()
                .input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Delete))
            {
                let targets = self.selection_with_kind();
                self.dialog = Some(FileDialog::Delete {
                    targets,
                    focus_confirmation: true,
                });
            }
            if ui
                .ctx()
                .input_mut(|input| input.consume_key(egui::Modifiers::COMMAND, egui::Key::C))
            {
                intent = Some(Intent::Copy);
            }
        }
        // A drag from the desktop owns the pointer, so no pointer input arrives while one
        // is over the window; input arriving with files hovered means the drag ended and the
        // platform never said so. It can lose that cancel, and egui would then report the
        // files as hovered for the rest of the session, leaving the hint over the table.
        let (hovering, pointer_input) = ui.ctx().input(|input| {
            (
                !input.raw.hovered_files.is_empty(),
                input.events.iter().any(is_pointer_input),
            )
        });
        self.stale_drag = hovering && (pointer_input || self.stale_drag);
        if hovering && !self.stale_drag && connected {
            paint_drop_hint(ui, &palette, table_rect, &self.path);
        }
        self.transfers(ui, &palette, &transfers, access);

        if let Some(clicked) = self.context_menu(ui, &palette, &listing) {
            intent = Some(clicked);
        }
        if self.viewer.is_some() {
            self.show_viewer(ui, &palette, access);
        }
        // The viewer asks for the deletion of the file it shows, so its dialog is drawn
        // last and sits above the viewer's own window.
        if let Some(dialog) = self.dialog.clone() {
            self.show_dialog(ui, &palette, access, dialog);
        }
        if let Some(directory) = self.picker.clone() {
            self.show_picker(ui, &palette, access, directory);
        }
        if self.save.is_some() {
            self.show_save(ui, &palette, access);
        }
        if let Some((items, archive)) = self.pending_zip.take() {
            access.download_zip(items, &archive);
        }

        match intent {
            Some(Intent::Navigate(path)) => {
                self.path = path.clone();
                self.draft = path.clone();
                self.selected.clear();
                self.anchor = None;
                self.notice = None;
                access.refresh(&path);
            }
            Some(Intent::Refresh) => access.refresh(&self.path.clone()),
            Some(Intent::Download) => self.begin_download(access),
            Some(Intent::View(path)) => {
                let total = self
                    .entries
                    .iter()
                    .find(|entry| entry.path == path)
                    .map(|entry| entry.size);
                self.image_preview = None;
                self.pdf_preview = None;
                self.pdf_page = 0;
                self.image_fullscreen = false;
                self.viewer = Some(Viewer {
                    name: file_name(&path).unwrap_or(&path).to_owned(),
                    path,
                    total,
                    mode: None,
                });
            }
            Some(Intent::Copy) => {
                self.clipboard = self.selected.clone();
                self.clipboard_cut = false;
                let count = self.clipboard.len();
                self.set_notice(format!("Copied {count} item{}", plural(count)), false, now);
            }
            Some(Intent::Paste) => self.paste(access),
            Some(Intent::Zip) => {
                // The marked files, or every entry of the folder on screen: either way
                // they land at the archive root, not under a folder of their own.
                let selection = !self.selected.is_empty();
                let items = if selection {
                    self.selected.clone()
                } else {
                    self.folder_zip_items()
                };
                let root = self.zip_root();
                self.begin_zip(items, root, selection);
            }
            Some(Intent::PickUpload) => {
                if native_dialogs_enabled() {
                    self.spawn_upload();
                } else {
                    self.open_picker();
                }
            }
            None => {}
        }

        self.listing = listing;
        context.set_value(SAVE_DIR_KEY, serde_json::Value::from(self.save_dir.clone()));
    }
}

/// How long a notice stays on screen.
const NOTICE_SECONDS: f64 = 3.5;

impl Files {
    /// The listing on screen, re-read from the session only when a new one arrived.
    ///
    /// The copy is moved out for the frame so the pane's later work can borrow the session
    /// mutably; `show` puts it back.
    fn refresh_listing(&mut self, access: &mut dyn SessionAccess) -> SftpListing {
        let revision = access.listing_revision();
        if revision != self.listing_revision {
            if let Some(listing) = access.listing() {
                self.listing = listing.clone();
                self.entries.clone_from(&self.listing.entries);
            }
            self.listing_revision = revision;
        }
        std::mem::take(&mut self.listing)
    }

    /// Show a one-line result for a few seconds.
    fn set_notice(&mut self, text: String, failed: bool, now: f64) {
        self.notice = Some((text, failed));
        self.notice_at = now;
        self.notice_seen = self.notice.clone();
    }

    /// The action toolbar, in the reference's order.
    fn toolbar(&mut self, ui: &mut Ui, palette: &Palette, connected: bool) -> Option<Intent> {
        let mut intent = None;
        let has_selection = !self.selected.is_empty();
        let single = self.selected.len() == 1;
        let at_root = parent_path(&self.path).is_none();
        let add = |intent: &mut Option<Intent>, wanted: Intent| {
            *intent = Some(wanted);
        };
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            if small_button_enabled(ui, palette, "⬆ Up", connected && !at_root)
                && let Some(parent) = parent_path(&self.path)
            {
                add(&mut intent, Intent::Navigate(parent));
            }
            if small_button_enabled(ui, palette, "⟳ Refresh", connected) {
                add(&mut intent, Intent::Refresh);
            }
            toolbar_separator(ui, palette);
            if small_button_enabled(ui, palette, "+ New folder", connected) {
                self.dialog = Some(FileDialog::NewFolder {
                    name: String::new(),
                });
            }
            if small_button_enabled(ui, palette, "⬆ Upload…", connected) {
                add(&mut intent, Intent::PickUpload);
            }
            if small_button_enabled(ui, palette, "⧉ Copy", connected && has_selection) {
                add(&mut intent, Intent::Copy);
            }
            let paste = if self.clipboard.is_empty() {
                "▣ Paste".to_owned()
            } else {
                format!("▣ Paste ({})", self.clipboard.len())
            };
            if small_button_enabled(ui, palette, &paste, connected && !self.clipboard.is_empty()) {
                add(&mut intent, Intent::Paste);
            }
            toolbar_separator(ui, palette);
            if small_button_enabled(ui, palette, "✎ Rename", connected && single)
                && let Some(path) = self.selected.first().cloned()
            {
                self.dialog = Some(FileDialog::Rename {
                    name: file_name(&path).unwrap_or_default().to_owned(),
                    path,
                });
            }
            if small_button_enabled(ui, palette, "🔒 Permissions", connected && single)
                && let Some(path) = self.selected.first().cloned()
            {
                let mode = self.mode_of(&path);
                self.dialog = Some(FileDialog::Permissions { path, mode });
            }
            if Button::new("🗑 Delete")
                .compact()
                .kind(ButtonKind::Danger)
                .enabled(connected && has_selection)
                .show(ui, palette)
                .clicked()
            {
                let targets = self.selection_with_kind();
                self.dialog = Some(FileDialog::Delete {
                    targets,
                    focus_confirmation: true,
                });
            }
            toolbar_separator(ui, palette);
            // Folders travel with the files, each under its own name.
            if small_button_enabled(ui, palette, "⬇ Download", connected && has_selection) {
                add(&mut intent, Intent::Download);
            }
            // The reference calls this "⬇ Download ZIP" and it covers the
            // selection, or the folder on screen when nothing is selected.
            if small_button_enabled(ui, palette, "⬇ Download ZIP", connected) {
                add(&mut intent, Intent::Zip);
            }
        });
        intent
    }

    /// `Path / › srv › www`: a root link plus the rest of the path as text.
    fn path_bar(&mut self, ui: &mut Ui, palette: &Palette) -> Option<String> {
        let muted = to_color32(palette.text_muted);
        let mut intent = None;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            ui.label(egui::RichText::new("PATH").size(11.0).color(muted).strong());
            if small_button(ui, palette, "/") {
                intent = Some("/".to_owned());
            }
            if !self.path.is_empty() && self.path != "/" {
                ui.label(egui::RichText::new("›").size(12.0).color(muted));
                let room = (ui.available_width() - 4.0).max(40.0);
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(self.path.trim_start_matches('/')).size(12.0),
                    )
                    .truncate(),
                );
                let _ = room;
            }
        });
        intent
    }

    fn table(
        &mut self,
        ui: &mut Ui,
        palette: &Palette,
        listing: &SftpListing,
        loading: bool,
        error: Option<&str>,
        access: &mut dyn SftpAccess,
    ) -> Option<Intent> {
        let content = ui.available_width();
        let muted = to_color32(palette.text_muted);
        let text = to_color32(palette.text);
        let heading_font = egui::FontId::proportional(12.0);
        let cell_font = egui::FontId::proportional(13.0);
        let mono_font = egui::FontId::monospace(11.5);
        let painter = ui.painter().clone();
        let measure = |font: &egui::FontId, value: &str| {
            painter
                .layout_no_wrap(value.to_owned(), font.clone(), egui::Color32::WHITE)
                .size()
                .x
        };

        // Every column asks for what its widest value needs; the name asks for
        // its longest row. The priorities decide who gives way: name first,
        // then the size, then the permissions and the date.
        let stale = self.table.revision != self.listing_revision
            || (self.table.width - content).abs() > COLUMN_SLACK
            || self.table.order.len() != listing.entries.len()
            || self.table.cells.len() != listing.entries.len();
        if stale {
            let icon_width = measure(&cell_font, "📁 ");
            let mut name_need = icon_width + measure(&heading_font, "Name");
            let mut narrow = [
                measure(&heading_font, "Size"),
                measure(&heading_font, "Permissions"),
                measure(&heading_font, "Modified"),
            ];
            let mut cells = Vec::with_capacity(listing.entries.len());
            for entry in &listing.entries {
                let link_mark = if entry.is_link { " →" } else { "" };
                let cell = CellTexts {
                    name: format!("{}{link_mark}", entry.name),
                    size: size_cell(entry),
                    mode: mode_symbolic(entry),
                    date: date_cell(entry),
                };
                name_need = name_need.max(icon_width + measure(&cell_font, &cell.name) + 8.0);
                narrow[0] = narrow[0].max(measure(&mono_font, &cell.size));
                narrow[1] = narrow[1].max(measure(&mono_font, &cell.mode));
                narrow[2] = narrow[2].max(measure(&mono_font, &cell.date));
                cells.push(cell);
            }
            self.table = TableCache {
                revision: self.listing_revision,
                width: content,
                order: sort_entries(&listing.entries),
                cells,
                name_need,
                narrow,
            };
        }
        let widths = column_widths(content, self.table.name_need, &self.table.narrow);
        let mut offsets = [0.0_f32; 4];
        let mut left = 0.0;
        for (index, width) in widths.iter().enumerate() {
            offsets[index] = left;
            left += width;
        }

        ui.spacing_mut().item_spacing.y = 0.0;
        let heading_top = ui.cursor().top();
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            for (index, (label, right_aligned)) in [
                ("Name", false),
                ("Size", true),
                ("Permissions", false),
                ("Modified", false),
            ]
            .into_iter()
            .enumerate()
            {
                if widths[index] <= 0.0 {
                    continue;
                }
                let (rect, _) = ui.allocate_exact_size(
                    egui::Vec2::new(widths[index], HEADING_HEIGHT),
                    egui::Sense::hover(),
                );
                let painter = ui.painter();
                let caption = ellipsize(painter, label, heading_font.clone(), widths[index] - 8.0);
                let used = measure(&heading_font, &caption);
                let x = if right_aligned {
                    rect.right() - 4.0 - used
                } else {
                    rect.left() + 4.0
                };
                painter.text(
                    egui::pos2(x, rect.center().y),
                    egui::Align2::LEFT_CENTER,
                    caption,
                    heading_font.clone(),
                    muted,
                );
            }
        });
        ui.painter().hline(
            0.0..=content,
            heading_top + HEADING_HEIGHT,
            egui::Stroke::new(1.0, faded(palette.border, 0.7)),
        );

        let mut intent = None;
        let mut drop_target = None;
        let copy_modifier = ui.input(|input| input.modifiers.ctrl || input.modifiers.command);
        let pointer_pos = ui.input(|input| input.pointer.interact_pos());
        if let Some(parent) = parent_path(&self.path) {
            let (rect, response) = ui.allocate_exact_size(
                egui::Vec2::new(content, ROW_HEIGHT),
                egui::Sense::click_and_drag(),
            );
            let drop_hovered = self.dragged_files.is_some()
                && pointer_pos.is_some_and(|position| rect.contains(position));
            if drop_hovered {
                drop_target = Some(parent.clone());
                ui.painter()
                    .rect_filled(rect, 0.0, faded(palette.accent, 0.22));
            } else if response.hovered() {
                ui.painter()
                    .rect_filled(rect, 0.0, faded(palette.bg_input, 0.8));
            }
            let painter = ui.painter();
            painter.text(
                egui::pos2(rect.left() + 4.0, rect.center().y),
                egui::Align2::LEFT_CENTER,
                "📁 ..",
                cell_font.clone(),
                to_color32(palette.accent),
            );
            for (index, right_aligned) in [(1, true), (3, false)] {
                if widths[index] <= 0.0 {
                    continue;
                }
                cell_paint(
                    painter,
                    rect,
                    offsets[index],
                    widths[index],
                    "—",
                    &mono_font,
                    muted,
                    right_aligned,
                    content,
                );
            }
            // Every row opens with a double click, `..` included.
            if response.double_clicked() || response.triple_clicked() {
                intent = Some(Intent::Navigate(parent));
            }
        }

        // The order and the row texts are moved out for the loop, which edits the
        // selection as it draws, and put back before the pane returns.
        let order = std::mem::take(&mut self.table.order);
        let cells = std::mem::take(&mut self.table.cells);
        let visible: Vec<&str> = order
            .iter()
            .map(|index| listing.entries[*index].path.as_str())
            .collect();
        let icon_width = measure(&cell_font, "📁 ");
        for index in order.iter().copied() {
            let entry = &listing.entries[index];
            let (rect, response) = ui.allocate_exact_size(
                egui::Vec2::new(content, ROW_HEIGHT),
                egui::Sense::click_and_drag(),
            );
            if response.drag_started() && !entry.is_dir {
                let selected = if self.is_selected(&entry.path) {
                    self.selected.clone()
                } else {
                    vec![entry.path.clone()]
                };
                let sources: Vec<(String, String)> = selected
                    .iter()
                    .filter_map(|path| {
                        listing
                            .entries
                            .iter()
                            .find(|candidate| candidate.path == *path && !candidate.is_dir)
                            .map(|candidate| (candidate.path.clone(), candidate.name.clone()))
                    })
                    .collect();
                self.dragged_files = (!sources.is_empty()).then_some(sources);
            }
            let drop_hovered = self.dragged_files.is_some()
                && pointer_pos.is_some_and(|position| rect.contains(position));
            if drop_hovered {
                if entry.is_dir {
                    drop_target = Some(entry.path.clone());
                }
            }
            let selected = self.is_selected(&entry.path);
            let menu_open = self
                .menu
                .as_ref()
                .is_some_and(|(_, path)| path.as_deref() == Some(entry.path.as_str()));
            let painter = ui.painter();
            if drop_hovered && entry.is_dir {
                painter.rect_filled(rect, 0.0, faded(palette.accent, 0.22));
            } else if selected {
                painter.rect_filled(
                    rect,
                    0.0,
                    to_color32(colors::tint(palette.accent, palette.bg_input, 0.18)),
                );
            } else if menu_open {
                painter.rect_filled(rect, 0.0, faded(palette.accent, 0.14));
            } else if response.hovered() {
                painter.rect_filled(rect, 0.0, faded(palette.bg_input, 0.8));
            }

            let modifiers = ui.input(|input| input.modifiers);
            let opens = (response.double_clicked() || response.triple_clicked()) && selected;
            if opens {
                if entry.is_dir {
                    intent = Some(Intent::Navigate(entry.path.clone()));
                } else {
                    self.select_only(&entry.path);
                    intent = Some(Intent::View(entry.path.clone()));
                }
            } else if response.secondary_clicked() {
                if !selected {
                    self.select_only(&entry.path);
                }
                let position = response
                    .interact_pointer_pos()
                    .unwrap_or_else(|| rect.center());
                self.menu = Some((position, Some(entry.path.clone())));
            } else if response.clicked() {
                if modifiers.shift {
                    self.select_range(&visible, &entry.path);
                } else if modifiers.command || modifiers.ctrl {
                    self.toggle(&entry.path);
                } else {
                    self.select_only(&entry.path);
                }
                self.menu = None;
            }

            let painter = ui.painter();
            let colour = if entry.is_dir {
                to_color32(palette.accent)
            } else {
                text
            };
            painter.text(
                egui::pos2(rect.left() + 4.0, rect.center().y),
                egui::Align2::LEFT_CENTER,
                type_icon(entry),
                cell_font.clone(),
                colour,
            );
            let name_room = widths[0] - icon_width - 8.0;
            // The name owns the whole column: the permission string has its own.
            let cell = &cells[index];
            painter.text(
                egui::pos2(rect.left() + 4.0 + icon_width, rect.center().y),
                egui::Align2::LEFT_CENTER,
                ellipsize(painter, &cell.name, cell_font.clone(), name_room.max(24.0)),
                cell_font.clone(),
                colour,
            );
            let values = [(1, &cell.size, true), (2, &cell.mode, false), (3, &cell.date, false)];
            for (column, value, right_aligned) in values {
                if widths[column] <= 0.0 {
                    continue;
                }
                cell_paint(
                    painter,
                    rect,
                    offsets[column],
                    widths[column],
                    value,
                    &mono_font,
                    muted,
                    right_aligned,
                    content,
                );
            }
        }
        if self.dragged_files.is_some() {
            let cursor = if drop_target.is_some() {
                if copy_modifier {
                    egui::CursorIcon::Copy
                } else {
                    egui::CursorIcon::Move
                }
            } else {
                egui::CursorIcon::NoDrop
            };
            ui.ctx().set_cursor_icon(cursor);
        }
        let released =
            ui.input(|input| input.pointer.button_released(egui::PointerButton::Primary));
        if released {
            if let (Some(sources), Some(destination)) = (self.dragged_files.take(), drop_target) {
                let items: Vec<(String, String)> = sources
                    .into_iter()
                    .map(|(source, name)| {
                        let destination = join_remote(&destination, &name);
                        (source, destination)
                    })
                    .collect();
                if !items.is_empty() {
                    let operation = if copy_modifier { "Copying" } else { "Moving" };
                    self.set_notice(
                        format!(
                            "{operation} {} file{}",
                            items.len(),
                            if items.len() == 1 { "" } else { "s" }
                        ),
                        false,
                        ui.input(|input| input.time),
                    );
                    access.copy_many(items, !copy_modifier);
                }
            } else {
                self.dragged_files = None;
            }
        }
        self.table.order = order;
        self.table.cells = cells;

        // Loading, empty and failed states sit over the table like the
        // reference's centred `.sftp-empty` block.
        let body = egui::Rect::from_min_size(
            egui::pos2(ui.min_rect().left(), heading_top + HEADING_HEIGHT),
            egui::Vec2::new(content, (ui.min_rect().bottom() - heading_top).max(0.0)),
        );
        if loading && listing.entries.is_empty() {
            centred_message(ui, palette, body, "Loading…", muted);
        } else if let Some(error) = error {
            centred_message(
                ui,
                palette,
                body,
                &format!("⚠ {error}"),
                to_color32(palette.danger),
            );
        } else if listing.entries.is_empty() {
            centred_message(ui, palette, body, "Empty folder", muted);
        }
        intent
    }

    /// Context menu, with the reference's items for a row or the empty space.
    fn context_menu(
        &mut self,
        ui: &mut Ui,
        palette: &Palette,
        listing: &SftpListing,
    ) -> Option<Intent> {
        let (position, path) = self.menu.clone()?;
        let entry = path.as_ref().and_then(|path| {
            listing
                .entries
                .iter()
                .find(|entry| &entry.path == path)
                .cloned()
        });

        // One action per item, `None` for a separator, so the chosen index maps
        // straight onto what to do.
        let mut items = Vec::new();
        let mut actions: Vec<Option<MenuAction>> = Vec::new();
        fn push(
            items: &mut Vec<MenuItem>,
            actions: &mut Vec<Option<MenuAction>>,
            label: &'static str,
            action: MenuAction,
        ) {
            items.push(MenuItem::new(label));
            actions.push(Some(action));
        }
        match &entry {
            Some(row) => {
                if row.is_dir {
                    push(
                        &mut items,
                        &mut actions,
                        "📂 Open",
                        MenuAction::Open(row.path.clone()),
                    );
                }
                push(&mut items, &mut actions, "⧉ Copy", MenuAction::Copy);
                if !row.is_dir {
                    push(
                        &mut items,
                        &mut actions,
                        "👁 View",
                        MenuAction::View(row.path.clone()),
                    );
                    push(&mut items, &mut actions, "⬇ Download", MenuAction::Download);
                } else {
                    push(
                        &mut items,
                        &mut actions,
                        "⬇ Download as ZIP",
                        MenuAction::ZipSelection,
                    );
                }
                push(&mut items, &mut actions, "✎ Rename", MenuAction::Rename);
                push(
                    &mut items,
                    &mut actions,
                    "🔒 Permissions",
                    MenuAction::Permissions,
                );
                items.push(MenuItem::Separator);
                actions.push(None);
                items.push(MenuItem::danger("🗑 Delete"));
                actions.push(Some(MenuAction::Delete));
            }
            None => {
                if !self.clipboard.is_empty() {
                    push(&mut items, &mut actions, "▣ Paste", MenuAction::Paste);
                }
                push(
                    &mut items,
                    &mut actions,
                    "+ New folder",
                    MenuAction::NewFolder,
                );
                push(
                    &mut items,
                    &mut actions,
                    "⬆ Upload files…",
                    MenuAction::Upload,
                );
                push(
                    &mut items,
                    &mut actions,
                    "⬇ Download current folder as ZIP",
                    MenuAction::ZipFolder,
                );
                push(&mut items, &mut actions, "⟳ Refresh", MenuAction::Refresh);
            }
        }

        let chosen = context_menu(ui, palette, position, &items);
        let dismissed = ui
            .input(|input| input.pointer.primary_clicked() || input.key_pressed(egui::Key::Escape));
        let Some(choice) = chosen else {
            if dismissed {
                self.menu = None;
            }
            return None;
        };
        self.menu = None;
        let action = actions.get(choice).cloned().flatten();
        let row = entry;
        match action {
            Some(MenuAction::Open(path)) => Some(Intent::Navigate(path)),
            Some(MenuAction::View(path)) => Some(Intent::View(path)),
            Some(MenuAction::Copy) => {
                let targets = match &row {
                    Some(row) if self.is_selected(&row.path) => self.selected.clone(),
                    Some(row) => vec![row.path.clone()],
                    None => self.selected.clone(),
                };
                self.clipboard = targets;
                self.clipboard_cut = false;
                None
            }
            Some(MenuAction::Download) => {
                if let Some(row) = &row {
                    self.begin_download_one(row.path.clone());
                }
                None
            }
            Some(MenuAction::ZipSelection) => {
                if let Some(row) = &row {
                    let items = if self.is_selected(&row.path) {
                        self.selected.clone()
                    } else {
                        vec![row.path.clone()]
                    };
                    let root = file_name(&row.path).unwrap_or("archive").to_owned();
                    self.begin_zip(items, root, true);
                }
                None
            }
            Some(MenuAction::Rename) => {
                if let Some(row) = &row {
                    self.dialog = Some(FileDialog::Rename {
                        name: row.name.clone(),
                        path: row.path.clone(),
                    });
                }
                None
            }
            Some(MenuAction::Permissions) => {
                if let Some(row) = &row {
                    self.dialog = Some(FileDialog::Permissions {
                        path: row.path.clone(),
                        mode: octal_mode(row.permissions.unwrap_or(0)),
                    });
                }
                None
            }
            Some(MenuAction::Delete) => {
                let targets = match &row {
                    Some(row) if self.is_selected(&row.path) => self.selection_with_kind(),
                    Some(row) => vec![(row.path.clone(), row.is_dir)],
                    None => self.selection_with_kind(),
                };
                if !targets.is_empty() {
                    self.dialog = Some(FileDialog::Delete {
                        targets,
                        focus_confirmation: true,
                    });
                }
                None
            }
            Some(MenuAction::Paste) => Some(Intent::Paste),
            Some(MenuAction::NewFolder) => {
                self.dialog = Some(FileDialog::NewFolder {
                    name: String::new(),
                });
                None
            }
            Some(MenuAction::Upload) => Some(Intent::PickUpload),
            Some(MenuAction::ZipFolder) => {
                let root = file_name(&self.path).unwrap_or("archive").to_owned();
                self.begin_zip(self.folder_zip_items(), root, false);
                None
            }
            Some(MenuAction::Refresh) => Some(Intent::Refresh),
            None => None,
        }
    }

    /// The transfer list under the table: direction, path, amount and a bar.
    fn transfers(
        &mut self,
        ui: &mut Ui,
        palette: &Palette,
        rows: &[TransferRow],
        access: &mut dyn SessionAccess,
    ) {
        if rows.is_empty() {
            return;
        }
        let muted = to_color32(palette.text_muted);
        let mut retry = false;
        let mut stop = false;
        egui::Frame::NONE
            .fill(to_color32(palette.bg_panel_2))
            .inner_margin(egui::Margin {
                left: 8,
                right: 8,
                top: 6,
                bottom: 6,
            })
            .show(ui, |ui| {
                ui.painter().hline(
                    ui.max_rect().x_range(),
                    ui.max_rect().top(),
                    egui::Stroke::new(1.0, to_color32(palette.border)),
                );
                ui.spacing_mut().item_spacing.y = 6.0;
                for row in rows.iter().take(TRANSFER_ROWS) {
                    let colour = match row.state {
                        TransferState::Failed => to_color32(palette.danger),
                        _ => to_color32(palette.text),
                    };
                    let row_size = egui::vec2(
                        ui.max_rect().width(),
                        Button::new("Stop").compact().size(ui).y,
                    );
                    ui.allocate_ui_with_layout(
                        row_size,
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            ui.set_min_width(row_size.x);
                            let can_stop = row.state == TransferState::Running;
                            let inline_message = row.direction == TransferDirection::Zip
                                && row.state == TransferState::Running;
                            if !inline_message {
                                ui.label(
                                    egui::RichText::new(row.direction.label())
                                        .size(11.0)
                                        .color(colour),
                                );
                            }
                            let amount = row.progress_text.clone().unwrap_or_else(|| match (row.state, row.total) {
                                (TransferState::Failed, _) => "failed".to_owned(),
                                (TransferState::Queued, _) => "queued".to_owned(),
                                (_, Some(total)) if total > 0 => format!(
                                    "{} / {}",
                                    format_entry_size(row.done),
                                    format_entry_size(total)
                                ),
                                _ => format_entry_size(row.done),
                            });
                            let text = ui
                                .painter()
                                .layout_no_wrap(amount.clone(), egui::FontId::proportional(11.0), muted)
                                .size();
                            let stop_size = can_stop.then(|| Button::new("Stop").compact().size(ui));
                            let gap = ui.spacing().item_spacing.x;
                            let path_right = stop_size
                                .map(|size| ui.max_rect().right() - size.x - gap)
                                .unwrap_or_else(|| ui.max_rect().right());
                            let room = (path_right - ui.cursor().min.x - text.x - gap).max(24.0);
                            // The message sits on the same baseline as the rest of the row.
                            ui.allocate_ui_with_layout(
                                egui::Vec2::new(room, text.y),
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(&row.path).size(11.0).color(muted),
                                        )
                                        .truncate(),
                                    );
                                },
                            );
                            ui.label(egui::RichText::new(amount).size(11.0).color(muted));
                            if row.state == TransferState::Failed && small_button(ui, palette, "Retry")
                            {
                                retry = true;
                            }
                            if let Some(size) = stop_size {
                                let rect = egui::Rect::from_min_size(
                                    egui::pos2(
                                        ui.max_rect().right() - size.x,
                                        ui.max_rect().center().y - size.y / 2.0,
                                    ),
                                    size,
                                );
                                let mut stop_ui = ui.new_child(egui::UiBuilder::new().max_rect(rect));
                                if small_button(&mut stop_ui, palette, "Stop") {
                                    stop = true;
                                }
                            }
                        },
                    );
                    let track = ui.available_width();
                    let (rect, _) = ui.allocate_exact_size(
                        egui::Vec2::new(track, TRANSFER_TRACK_HEIGHT),
                        egui::Sense::hover(),
                    );
                    ui.painter().rect_filled(
                        rect,
                        TRANSFER_TRACK_HEIGHT / 2.0,
                        faded(palette.border, 0.55),
                    );
                    let fill = match row.fraction() {
                        Some(fraction) if fraction > 0.0 => {
                            Some((rect.left(), rect.width() * fraction))
                        }
                        // With no total to divide by, a segment sweeps the track so a job
                        // of unknown length still shows it is moving.
                        None if row.state == TransferState::Running => {
                            let width = rect.width() * INDETERMINATE_FILL;
                            let cycle =
                                (ui.input(|input| input.time) as f32 / SWEEP_SECONDS).fract();
                            ui.ctx().request_repaint();
                            Some((rect.left() + cycle * (rect.width() - width), width))
                        }
                        _ => None,
                    };
                    if let Some((left, width)) = fill {
                        let filled = egui::Rect::from_min_size(
                            egui::pos2(left, rect.top()),
                            egui::Vec2::new(width, rect.height()),
                        )
                        .intersect(rect);
                        if filled.width() > 0.0 {
                            ui.painter().rect_filled(
                                filled,
                                TRANSFER_TRACK_HEIGHT / 2.0,
                                if row.state == TransferState::Failed {
                                    to_color32(palette.danger)
                                } else {
                                    to_color32(palette.accent)
                                },
                            );
                        }
                    }
                }
            });
        if retry {
            access.retry();
        }
        if stop {
            access.stop_transfer();
        }
    }

    /// Send dropped paths into the folder on screen: each folder as the tree it is,
    /// each file as one row.
    fn upload_dropped(&mut self, access: &mut dyn SessionAccess, dropped: Vec<String>, now: f64) {
        let mut files = Vec::new();
        let mut folders = Vec::new();
        for local in dropped {
            let Some(name) = file_name(&local) else {
                continue;
            };
            // A dropped path may be a folder: it is sent whole, keeping its name.
            if std::path::Path::new(&local).is_dir() {
                folders.push(local);
            } else {
                files.push((local.clone(), join_remote(&self.path, name)));
            }
        }
        let count = files.len() + folders.len();
        if count == 0 {
            return;
        }
        if !folders.is_empty() {
            access.upload_tree(folders, &self.path);
        }
        if !files.is_empty() {
            access.upload_many(files);
        }
        self.set_notice(
            format!("Uploading {count} item{}", plural(count)),
            false,
            now,
        );
    }

    /// Send every chosen local file into `dir`, one row each.
    fn send_uploads(&mut self, access: &mut dyn SessionAccess, files: Vec<String>, now: f64) {
        let items: Vec<(String, String)> = files
            .iter()
            .filter_map(|local| {
                file_name(local).map(|name| (local.clone(), join_remote(&self.path, name)))
            })
            .collect();
        if items.is_empty() {
            access.report_problem("Choose a file to upload.");
            return;
        }
        let count = items.len();
        let dir = self.path.clone();
        access.upload_many(items);
        self.set_notice(
            format!("Uploading {count} file{} → {dir}", plural(count)),
            false,
            now,
        );
    }

    /// Ask the desktop for the files to upload.
    fn spawn_upload(&mut self) {
        if self.native.is_some() {
            return;
        }
        let (sender, answers) = std::sync::mpsc::channel();
        let started = std::time::Instant::now();
        std::thread::spawn(move || {
            let files = rfd::FileDialog::new()
                .set_title("Upload files")
                .pick_files()
                .unwrap_or_default();
            let _ = sender.send(Answer {
                files,
                path: None,
                elapsed: started.elapsed(),
            });
        });
        self.native = Some(PendingDialog {
            answers,
            kind: NativeDialog::Upload,
            started,
        });
    }

    /// Ask the desktop where one remote file should land.
    fn spawn_save(&mut self, remote: String, name: String) {
        if self.native.is_some() {
            return;
        }
        let (sender, answers) = std::sync::mpsc::channel();
        let started = std::time::Instant::now();
        let dir = self.save_dir.clone();
        std::thread::spawn(move || {
            let mut dialog = rfd::FileDialog::new()
                .set_title("Save downloaded file")
                .set_file_name(&name);
            if !dir.is_empty() && std::path::Path::new(&dir).is_dir() {
                dialog = dialog.set_directory(&dir);
            }
            let path = dialog.save_file();
            let _ = sender.send(Answer {
                files: Vec::new(),
                path,
                elapsed: started.elapsed(),
            });
        });
        self.native = Some(PendingDialog {
            answers,
            kind: NativeDialog::Save { remote },
            started,
        });
    }

    /// Ask the desktop where the marked items should land.
    fn spawn_folder(&mut self, items: Vec<String>) {
        if self.native.is_some() {
            return;
        }
        let (sender, answers) = std::sync::mpsc::channel();
        let started = std::time::Instant::now();
        let dir = self.save_dir.clone();
        std::thread::spawn(move || {
            let mut dialog = rfd::FileDialog::new().set_title("Download to folder");
            if !dir.is_empty() && std::path::Path::new(&dir).is_dir() {
                dialog = dialog.set_directory(&dir);
            }
            let path = dialog.pick_folder();
            let _ = sender.send(Answer {
                files: Vec::new(),
                path,
                elapsed: started.elapsed(),
            });
        });
        self.native = Some(PendingDialog {
            answers,
            kind: NativeDialog::Folder { items },
            started,
        });
    }

    /// Ask the desktop where the archive should be written.
    fn spawn_archive(&mut self, items: Vec<String>, name: String, title: &'static str) {
        if self.native.is_some() {
            return;
        }
        let (sender, answers) = std::sync::mpsc::channel();
        let started = std::time::Instant::now();
        let dir = self.save_dir.clone();
        std::thread::spawn(move || {
            let mut dialog = rfd::FileDialog::new()
                .set_title(title)
                .set_file_name(&name)
                .add_filter("ZIP archive (*.zip)", &["zip"]);
            if !dir.is_empty() && std::path::Path::new(&dir).is_dir() {
                dialog = dialog.set_directory(&dir);
            }
            let path = dialog.save_file();
            let _ = sender.send(Answer {
                files: Vec::new(),
                path,
                elapsed: started.elapsed(),
            });
        });
        self.native = Some(PendingDialog {
            answers,
            kind: NativeDialog::Archive { items },
            started,
        });
    }

    /// Collect the answer of the open dialog, if it has arrived.
    fn poll_dialog(&mut self, access: &mut dyn SessionAccess, now: f64) {
        let Some(pending) = self.native.take() else {
            return;
        };
        let answer = match pending.answers.try_recv() {
            Ok(answer) => answer,
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                self.native = Some(pending);
                return;
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => Answer {
                files: Vec::new(),
                path: None,
                elapsed: pending.started.elapsed(),
            },
        };
        // A dialog that never appeared means there is no desktop portal here.
        let no_portal = answer.elapsed < NATIVE_MIN_INTERACTION;

        match pending.kind {
            NativeDialog::Upload => {
                if !answer.files.is_empty() {
                    let files = answer
                        .files
                        .iter()
                        .map(|path| path.to_string_lossy().into_owned())
                        .collect();
                    self.send_uploads(access, files, now);
                } else if no_portal {
                    self.open_picker();
                }
            }
            NativeDialog::Save { remote } => {
                if let Some(path) = &answer.path {
                    remember_dir(&mut self.save_dir, path);
                    access.download(&remote, &path.to_string_lossy());
                } else if no_portal {
                    let name = file_name(&remote).unwrap_or("download").to_owned();
                    self.save = Some(SaveRequest {
                        items: vec![remote],
                        kind: SaveKind::File,
                        dir: self.save_start(),
                        name,
                    });
                }
            }
            NativeDialog::Archive { items } => {
                if let Some(path) = answer.path {
                    remember_dir(&mut self.save_dir, &path);
                    let archive = with_zip_suffix(path);
                    self.pending_zip = Some((items, archive));
                } else if no_portal {
                    let name = with_zip_suffix(std::path::PathBuf::from(archive_name(&self.path)));
                    self.save = Some(SaveRequest {
                        items,
                        kind: SaveKind::Archive,
                        dir: self.save_start(),
                        name: file_name(&name).unwrap_or("archive.zip").to_owned(),
                    });
                }
            }
            NativeDialog::Folder { items } => {
                if let Some(path) = answer.path {
                    remember_dir(&mut self.save_dir, &path);
                    self.send_downloads(access, items, &path.to_string_lossy());
                } else if no_portal {
                    self.save = Some(SaveRequest {
                        items,
                        kind: SaveKind::Folder,
                        dir: self.save_start(),
                        name: String::new(),
                    });
                }
            }
        }
    }

    /// Ask once where the marked items should land, then fetch them all there.
    ///
    /// Files and folders both travel, each under its own name.
    fn begin_download(&mut self, access: &mut dyn SessionAccess) {
        if self.selected.is_empty() {
            access.report_problem("Select a file or folder to download.");
            return;
        }
        self.begin_folder_download(self.selected.clone());
    }

    /// Ask once where `items` should land, then fetch them there.
    fn begin_folder_download(&mut self, items: Vec<String>) {
        if native_dialogs_enabled() {
            self.spawn_folder(items);
        } else {
            self.save = Some(SaveRequest {
                items,
                kind: SaveKind::Folder,
                dir: self.save_start(),
                name: String::new(),
            });
        }
    }

    /// Ask where a single remote path should be saved.
    fn begin_download_one(&mut self, path: String) {
        let is_dir = self
            .entries
            .iter()
            .find(|entry| entry.path == path)
            .is_some_and(|entry| entry.is_dir);
        if is_dir {
            // A folder is fetched whole, keeping its name.
            self.begin_folder_download(vec![path]);
            return;
        }
        let name = file_name(&path).unwrap_or("download").to_owned();
        if native_dialogs_enabled() {
            self.spawn_save(path, name);
        } else {
            self.save = Some(SaveRequest {
                items: vec![path],
                kind: SaveKind::File,
                dir: self.save_start(),
                name,
            });
        }
    }

    /// Directory the save dialog opens in.
    ///
    /// The last folder that was saved into, or the home folder the first time —
    /// a place to browse from, never a destination of its own.
    fn save_start(&self) -> String {
        if !self.save_dir.is_empty() {
            return self.save_dir.clone();
        }
        std::env::var("HOME").unwrap_or_else(|_| "/".to_owned())
    }

    /// Name a ZIP of the current selection, or of the folder on screen.
    fn zip_root(&self) -> String {
        if self.selected.is_empty() {
            // The whole folder on screen.
            return file_name(&self.path).unwrap_or("archive").to_owned();
        }
        if self.selected.len() == 1 {
            // One item keeps its own name, folder or file.
            return file_name(&self.selected[0]).unwrap_or("archive").to_owned();
        }
        // Several items: the folder on screen plus how many were picked, so
        // `docs` with three files becomes `docs-3-files.zip`.
        let folder = file_name(&self.path).unwrap_or("archive");
        format!("{folder}-{}-files", self.selected.len())
    }

    /// Every entry of the folder on screen, for a ZIP of the folder's contents.
    fn folder_zip_items(&self) -> Vec<String> {
        self.entries
            .iter()
            .map(|entry| entry.path.clone())
            .collect()
    }

    /// Ask where a ZIP of `items` should be written.
    ///
    /// `selection` only picks the dialog's title: the archive itself holds the items
    /// at its root either way.
    fn begin_zip(&mut self, items: Vec<String>, root: String, selection: bool) {
        let title = if selection {
            "Save selection as ZIP"
        } else {
            "Save folder as ZIP"
        };
        let name = format!("{root}.zip");
        if native_dialogs_enabled() {
            self.spawn_archive(items, name, title);
        } else {
            self.save = Some(SaveRequest {
                items,
                kind: SaveKind::Archive,
                dir: self.save_start(),
                name,
            });
        }
    }

    /// Fetch `items` into `dir`, keeping their names.
    fn send_downloads(&mut self, access: &mut dyn SessionAccess, items: Vec<String>, dir: &str) {
        let count = items.len();
        access.download_tree(items, dir);
        self.notice = Some((
            format!("Downloading {count} item{} → {dir}", plural(count)),
            false,
        ));
    }

    /// Start the transfer the save dialog asked for.
    fn confirm_save(&mut self, access: &mut dyn SessionAccess) {
        let Some(request) = self.save.take() else {
            return;
        };
        let dir = request.dir.trim().to_owned();
        if dir.is_empty() {
            access.report_problem("Choose where the download should be saved.");
            return;
        }
        self.save_dir.clone_from(&dir);
        match request.kind {
            SaveKind::Folder => self.send_downloads(access, request.items, &dir),
            SaveKind::Archive => {
                let mut name = request.name.trim().to_owned();
                if name.is_empty() {
                    name = "archive.zip".to_owned();
                }
                if !name.to_lowercase().ends_with(".zip") {
                    name.push_str(".zip");
                }
                let archive = join_local(&dir, &name);
                self.pending_zip = Some((request.items, archive));
            }
            SaveKind::File => {
                let Some(remote) = request.items.first() else {
                    return;
                };
                let name = request.name.trim().to_owned();
                if name.is_empty() {
                    return;
                }
                let local = join_local(&dir, &name);
                access.download(remote, &local);
                self.notice = Some((format!("Downloading {name} → {dir}"), false));
            }
        }
    }

    /// The save dialog: a local folder browser plus the name to write.
    fn show_save(&mut self, ui: &mut Ui, palette: &Palette, access: &mut dyn SessionAccess) {
        let Some(mut request) = self.save.clone() else {
            return;
        };
        let muted = to_color32(palette.text_muted);
        let mut go: Option<String> = None;
        let mut close = false;
        let mut confirm = false;
        let mut folders = local_entries(&request.dir);
        folders.retain(|entry| entry.is_dir);
        let title = match request.kind {
            SaveKind::File => "Save download",
            SaveKind::Archive => "Save as ZIP",
            SaveKind::Folder => "Download to folder",
        };
        let response = modal(
            ui.ctx(),
            ("files-save", 11),
            palette,
            title,
            dialog_width(ui.ctx(), 560.0),
            |ui| {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(if request.dir.is_empty() {
                            "Choose a folder".to_owned()
                        } else {
                            request.dir.clone()
                        })
                        .size(11.0)
                        .color(muted),
                    )
                    .truncate(),
                );
                ui.add_space(4.0);
                ui.set_min_height(DIALOG_LIST_HEIGHT);
                egui::ScrollArea::vertical()
                    .id_salt("wassh-save-dir")
                    .max_height(260.0)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if let Some(parent) = parent_path(&request.dir)
                            && local_row(ui, palette, "📁 ..", false) == RowClick::Double
                        {
                            go = Some(parent);
                        }
                        for entry in &folders {
                            let label = format!("📁 {}", entry.name);
                            if local_row(ui, palette, &label, false) == RowClick::Double {
                                go = Some(entry.path.clone());
                            }
                        }
                        if folders.is_empty() {
                            ui.label(
                                egui::RichText::new("No folders in here")
                                    .size(12.0)
                                    .color(muted),
                            );
                        }
                    });
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("Name").size(11.0).color(muted));
                    if request.kind == SaveKind::Folder {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new("each item keeps its own name")
                                    .size(11.0)
                                    .color(muted),
                            )
                            .truncate(),
                        );
                    } else {
                        text_input(ui, palette, &mut request.name, "file name");
                    }
                });
                footer(ui, |ui| {
                    if small_button_enabled(ui, palette, "Cancel", true) {
                        close = true;
                    }
                    let ready = !request.dir.trim().is_empty()
                        && (request.kind == SaveKind::Folder || !request.name.trim().is_empty());
                    if small_button_enabled(ui, palette, "Save", ready) {
                        confirm = true;
                    }
                });
            },
        );
        if close || response.dismissed {
            self.save = None;
            return;
        }
        if let Some(path) = go {
            request.dir = path;
        }
        self.save = Some(request);
        if confirm {
            self.confirm_save(access);
        }
    }

    /// Copy (or move) the clipboard into the directory on screen.
    fn paste(&mut self, access: &mut dyn SessionAccess) {
        if self.clipboard.is_empty() {
            access.report_problem("Nothing has been copied.");
            return;
        }
        let items: Vec<(String, String)> = self
            .clipboard
            .iter()
            .filter_map(|from| {
                file_name(from).map(|name| (from.clone(), join_remote(&self.path, name)))
            })
            .collect();
        if items.is_empty() {
            access.report_problem("Nothing has been copied.");
            return;
        }
        let count = items.len();
        access.copy_many(items, self.clipboard_cut);
        self.notice = Some((
            format!(
                "{} {} item{}",
                if self.clipboard_cut {
                    "Moving"
                } else {
                    "Copying"
                },
                count,
                plural(count)
            ),
            false,
        ));
        if self.clipboard_cut {
            self.clipboard.clear();
            self.clipboard_cut = false;
        }
    }

    /// Open the local browser that chooses the files to upload.
    fn open_picker(&mut self) {
        self.picker_selected.clear();
        self.picker = Some(std::env::var("HOME").unwrap_or_else(|_| "/".to_owned()));
    }

    /// The local file browser behind "⬆ Upload…".
    ///
    /// Single click toggles a file, a double click on a folder walks into it,
    /// and the footer sends everything chosen into the folder on screen.
    fn show_picker(
        &mut self,
        ui: &mut Ui,
        palette: &Palette,
        access: &mut dyn SessionAccess,
        directory: String,
    ) {
        let muted = to_color32(palette.text_muted);
        let now = ui.ctx().input(|input| input.time);
        let mut go: Option<String> = None;
        let mut close = false;
        let mut upload = false;
        let mut chosen = self.picker_selected.clone();
        let mut entries = local_entries(&directory);
        entries.sort_by(|left, right| {
            right
                .is_dir
                .cmp(&left.is_dir)
                .then_with(|| left.name.cmp(&right.name))
        });
        let response = modal(
            ui.ctx(),
            ("files-picker", 10),
            palette,
            "Upload files",
            dialog_width(ui.ctx(), 560.0),
            |ui| {
                ui.add(
                    egui::Label::new(egui::RichText::new(&directory).size(11.0).color(muted))
                        .truncate(),
                );
                ui.add_space(4.0);
                // Without a minimum the centred dialog hands the list only a
                // sliver of height, and every row below it stops responding.
                ui.set_min_height(DIALOG_LIST_HEIGHT);
                egui::ScrollArea::vertical()
                    .id_salt("wassh-local-picker")
                    .max_height(320.0)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if let Some(parent) = parent_path(&directory)
                            && local_row(ui, palette, "📁 ..", false) == RowClick::Double
                        {
                            go = Some(parent);
                        }
                        for entry in &entries {
                            let label = format!(
                                "{} {}",
                                if entry.is_dir { "📁" } else { "📄" },
                                entry.name
                            );
                            let is_chosen = chosen.iter().any(|path| path == &entry.path);
                            match local_row(ui, palette, &label, is_chosen) {
                                RowClick::None => {}
                                RowClick::Single => {
                                    if entry.is_dir {
                                        go = Some(entry.path.clone());
                                    } else if let Some(at) =
                                        chosen.iter().position(|path| path == &entry.path)
                                    {
                                        chosen.remove(at);
                                    } else {
                                        chosen.push(entry.path.clone());
                                    }
                                }
                                RowClick::Double => {
                                    if entry.is_dir {
                                        go = Some(entry.path.clone());
                                    }
                                }
                            }
                        }
                        if entries.is_empty() {
                            ui.label(egui::RichText::new("Empty folder").size(12.0).color(muted));
                        }
                    });
                ui.add_space(6.0);
                // The line keeps its height whether or not something is
                // chosen: a dialog that grows under the pointer moves the rows.
                let summary = if chosen.is_empty() {
                    String::new()
                } else {
                    format!("{} file{} chosen", chosen.len(), plural(chosen.len()))
                };
                ui.label(egui::RichText::new(summary).size(11.0).color(muted));
                footer(ui, |ui| {
                    if small_button_enabled(ui, palette, "Cancel", true) {
                        close = true;
                    }
                    let label = if chosen.is_empty() {
                        "Upload".to_owned()
                    } else {
                        format!("Upload ({})", chosen.len())
                    };
                    if small_button_enabled(ui, palette, &label, !chosen.is_empty()) {
                        upload = true;
                    }
                });
            },
        );
        self.picker_selected.clone_from(&chosen);
        if close || response.dismissed {
            self.picker = None;
            self.picker_selected.clear();
            return;
        }
        if let Some(directory) = go {
            self.picker = Some(directory);
            return;
        }
        if upload {
            self.picker = None;
            let files = std::mem::take(&mut self.picker_selected);
            self.send_uploads(access, files, now);
        }
    }

    /// The file viewer: text, hex dump, image or PDF preview, with a download button.
    /// Delete on an image asks the pane's own delete dialog before removing the file.
    fn show_viewer(&mut self, ui: &mut Ui, palette: &Palette, access: &mut dyn SessionAccess) {
        let Some(viewer) = self.viewer.clone() else {
            return;
        };
        let muted = to_color32(palette.text_muted);
        let cap = if is_zip(&viewer.name) {
            ARCHIVE_BYTES
        } else if is_pdf_file(&viewer.name) {
            PDF_PREVIEW_BYTES
        } else if is_image_file(&viewer.name) {
            IMAGE_PREVIEW_BYTES
        } else {
            VIEW_BYTES
        };
        let content = access.read(&viewer.path, cap);
        let archive_entries = content.as_ref().and_then(|content| {
            if is_zip(&viewer.name) && !content.truncated {
                zip_entries(&content.data)
            } else {
                None
            }
        });
        let default_mode = if archive_entries.is_some() {
            ViewerMode::Plain
        } else if is_pdf_file(&viewer.name) {
            ViewerMode::Pdf
        } else if is_image_file(&viewer.name) {
            ViewerMode::Image
        } else if content
            .as_ref()
            .is_some_and(|content| looks_binary(&content.data))
        {
            ViewerMode::Hex
        } else if is_markdown_file(&viewer.name) {
            ViewerMode::Markdown
        } else {
            ViewerMode::Plain
        };
        let mut mode = viewer.mode.unwrap_or(default_mode);
        let advance_image = mode == ViewerMode::Image
            && self.dialog.is_none()
            && ui.ctx().input(|input| input.key_pressed(egui::Key::Space));
        let retreat_image = mode == ViewerMode::Image
            && self.dialog.is_none()
            && ui
                .ctx()
                .input(|input| input.key_pressed(egui::Key::Backspace));
        let delete_image = mode == ViewerMode::Image
            && ui
                .ctx()
                .input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Delete));
        let enter_pressed = ui.ctx().input(|input| input.key_pressed(egui::Key::Enter));
        let enter_fullscreen = mode == ViewerMode::Image
            && !self.image_fullscreen
            && self.dialog.is_none()
            && enter_pressed;
        let image_preview = if mode == ViewerMode::Image {
            content.as_ref().and_then(|content| {
                if content.truncated {
                    None
                } else {
                    Some(self.image_preview(ui.ctx(), &viewer.path, &viewer.name, &content.data))
                }
            })
        } else {
            None
        };
        let mut pdf_page = self.pdf_page;
        let pdf_preview = if mode == ViewerMode::Pdf {
            content.as_ref().and_then(|content| {
                if content.truncated {
                    None
                } else {
                    Some(self.pdf_preview(ui.ctx(), &viewer.path, &content.data, pdf_page))
                }
            })
        } else {
            None
        };
        if delete_image && self.dialog.is_none() {
            self.dialog = Some(FileDialog::Delete {
                targets: vec![(viewer.path.clone(), false)],
                focus_confirmation: true,
            });
        }
        if self.image_fullscreen {
            if enter_pressed && self.dialog.is_none() {
                self.image_fullscreen = false;
            } else {
                self.show_fullscreen_image(ui, &viewer, image_preview.as_ref());
                return;
            }
        }
        let mut mode_selected = false;
        let mut close = false;
        let mut download = false;
        let mut image_viewport = None;
        let response = resizable_modal(
            ui.ctx(),
            ui.scope_id().with("files-viewer"),
            palette,
            &viewer.name,
            egui::vec2(VIEWER_DEFAULT_WIDTH, VIEWER_DEFAULT_HEIGHT),
            self.viewer_resize.take().filter(|_| {
                matches!(&image_preview, Some(ImagePreviewDisplay::Ready(texture))
                    if self.fitted_image == Some(texture.id()))
            }),
            |ui| {
                ui.add(
                    egui::Label::new(egui::RichText::new(&viewer.path).size(11.0).color(muted))
                        .truncate(),
                );
                if let Some(content) = &content {
                    let kind = if looks_binary(&content.data) {
                        "binary"
                    } else {
                        "text"
                    };
                    let mut meta =
                        format!("{kind} · {}", format_entry_size(content.data.len() as u64));
                    if let Some(total) = viewer.total
                        && total > content.data.len() as u64
                    {
                        meta.push_str(&format!(" of {}", format_entry_size(total)));
                    }
                    ui.label(egui::RichText::new(meta).size(11.0).color(muted));
                }
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    mode_selected |= ui
                        .radio_value(&mut mode, ViewerMode::Plain, "Plain")
                        .clicked();
                    mode_selected |= ui
                        .radio_value(&mut mode, ViewerMode::Markdown, "Markdown")
                        .clicked();
                    mode_selected |= ui.radio_value(&mut mode, ViewerMode::Hex, "Hex").clicked();
                    if is_image_file(&viewer.name) {
                        mode_selected |= ui
                            .radio_value(&mut mode, ViewerMode::Image, "Image")
                            .clicked();
                    }
                    if is_pdf_file(&viewer.name) {
                        mode_selected |=
                            ui.radio_value(&mut mode, ViewerMode::Pdf, "PDF").clicked();
                    }
                });
                ui.add_space(4.0);
                let viewer_content_height = (ui.available_height() - VIEWER_FOOTER_HEIGHT).max(0.0);
                let viewport = egui::ScrollArea::both()
                    .id_salt(("wassh-file-viewer", &viewer.path, pdf_page))
                    .max_height(viewer_content_height)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        match &content {
                            None => {
                                ui.label(egui::RichText::new("Loading…").size(12.0).color(muted));
                            }
                            Some(content) => {
                                let binary = looks_binary(&content.data);
                                if content.truncated {
                                    let mut banner = format!(
                                        "Showing first {}",
                                        format_entry_size(content.data.len() as u64)
                                    );
                                    if let Some(total) = viewer.total {
                                        banner
                                            .push_str(&format!(" of {}", format_entry_size(total)));
                                    }
                                    banner.push_str(&format!(
                                        " — file larger than the {} view limit.",
                                        format_entry_size(cap)
                                    ));
                                    ui.label(egui::RichText::new(banner).size(11.0).color(muted));
                                }
                                // An archive shows its contents instead of a hex dump.
                                if let Some(entries) = archive_entries
                                    .as_ref()
                                    .filter(|_| viewer.mode.is_none() && !mode_selected)
                                {
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "{} entr{}",
                                            entries.len(),
                                            if entries.len() == 1 { "y" } else { "ies" }
                                        ))
                                        .size(11.0)
                                        .color(muted),
                                    );
                                    for entry in entries {
                                        ui.horizontal(|ui| {
                                            ui.label(
                                                egui::RichText::new(if entry.is_dir {
                                                    "📁"
                                                } else {
                                                    "📄"
                                                })
                                                .size(11.0),
                                            );
                                            ui.add(
                                                egui::Label::new(
                                                    egui::RichText::new(&entry.name)
                                                        .size(11.5)
                                                        .color(to_color32(palette.text)),
                                                )
                                                .truncate(),
                                            );
                                            ui.with_layout(
                                                egui::Layout::right_to_left(egui::Align::Center),
                                                |ui| {
                                                    ui.label(
                                                        egui::RichText::new(if entry.is_dir {
                                                            "—".to_owned()
                                                        } else {
                                                            format_entry_size(entry.size)
                                                        })
                                                        .size(10.0)
                                                        .color(muted),
                                                    );
                                                },
                                            );
                                        });
                                    }
                                } else if mode == ViewerMode::Pdf {
                                    if let Some((preview, page_count)) = &pdf_preview {
                                        ui.horizontal(|ui| {
                                            if small_button_enabled(
                                                ui,
                                                palette,
                                                "Previous",
                                                pdf_page > 0,
                                            ) {
                                                pdf_page = pdf_page.saturating_sub(1);
                                            }
                                            let page_label = page_count
                                                .map(|count| {
                                                    format!("Page {} of {count}", pdf_page + 1)
                                                })
                                                .unwrap_or_else(|| "Loading PDF…".to_owned());
                                            ui.label(
                                                egui::RichText::new(page_label)
                                                    .size(11.0)
                                                    .color(muted),
                                            );
                                            if small_button_enabled(
                                                ui,
                                                palette,
                                                "Next",
                                                page_count
                                                    .is_some_and(|count| pdf_page + 1 < count),
                                            ) {
                                                pdf_page = pdf_page.saturating_add(1);
                                            }
                                        });
                                        match preview {
                                            ImagePreviewDisplay::Loading => {
                                                ui.ctx().request_repaint_after(
                                                    IMAGE_PREVIEW_REPAINT_INTERVAL,
                                                );
                                                ui.label(
                                                    egui::RichText::new("Rendering PDF page…")
                                                        .size(12.0)
                                                        .color(muted),
                                                );
                                            }
                                            ImagePreviewDisplay::Failed(error) => {
                                                ui.label(
                                                    egui::RichText::new(format!(
                                                        "Could not preview PDF: {error}"
                                                    ))
                                                    .size(12.0)
                                                    .color(muted),
                                                );
                                            }
                                            ImagePreviewDisplay::Ready(texture) => {
                                                ui.add(
                                                    egui::Image::new(texture)
                                                        .fit_to_exact_size(texture.size_vec2()),
                                                );
                                            }
                                        }
                                    } else if content.truncated {
                                        ui.label(
                                            egui::RichText::new(
                                                "PDF exceeds the preview size limit.",
                                            )
                                            .size(12.0)
                                            .color(muted),
                                        );
                                    }
                                } else if mode == ViewerMode::Image {
                                    match &image_preview {
                                        None => {
                                            ui.label(
                                                egui::RichText::new(
                                                    "Image preview is unavailable.",
                                                )
                                                .size(12.0)
                                                .color(muted),
                                            );
                                        }
                                        Some(ImagePreviewDisplay::Loading) => {
                                            ui.ctx().request_repaint_after(
                                                IMAGE_PREVIEW_REPAINT_INTERVAL,
                                            );
                                            ui.label(
                                                egui::RichText::new("Loading image preview…")
                                                    .size(12.0)
                                                    .color(muted),
                                            );
                                        }
                                        Some(ImagePreviewDisplay::Failed(error)) => {
                                            ui.label(
                                                egui::RichText::new(format!(
                                                    "Could not preview image: {error}"
                                                ))
                                                .size(12.0)
                                                .color(muted),
                                            );
                                        }
                                        Some(ImagePreviewDisplay::Ready(texture)) => {
                                            ui.add(
                                                egui::Image::new(texture)
                                                    .fit_to_exact_size(texture.size_vec2()),
                                            );
                                        }
                                    }
                                } else if content.data.is_empty() {
                                    ui.label(
                                        egui::RichText::new("File is empty")
                                            .size(12.0)
                                            .color(muted),
                                    );
                                } else {
                                    let body = if mode == ViewerMode::Hex {
                                        hex_dump(&content.data)
                                    } else {
                                        viewer_text(&content.data)
                                    };
                                    let label = |ui: &mut Ui| {
                                        if mode == ViewerMode::Markdown {
                                            crate::ai_agent::markdown::render(
                                                ui,
                                                crate::ai_agent::markdown::Ink::pane(palette),
                                                &body,
                                            );
                                        } else {
                                            ui.add(
                                                egui::Label::new(
                                                    egui::RichText::new(&body)
                                                        .monospace()
                                                        .size(11.0)
                                                        .color(to_color32(palette.text)),
                                                )
                                                .selectable(true),
                                            );
                                        }
                                    };
                                    label(ui);
                                    if binary && mode != ViewerMode::Hex {
                                        ui.label(
                                            egui::RichText::new("Binary file, shown as text")
                                                .size(11.0)
                                                .color(muted),
                                        );
                                    }
                                }
                            }
                        }
                    });
                image_viewport = Some(viewport.inner_rect);
                footer(ui, |ui| {
                    if small_button_enabled(ui, palette, "Close", true) {
                        close = true;
                    }
                    if small_button_enabled(ui, palette, "Download", true) {
                        download = true;
                    }
                });
            },
        );
        if close || (response.dismissed && self.dialog.is_none()) {
            self.dialog = None;
            self.viewer = None;
            self.image_preview = None;
            self.pdf_preview = None;
            self.pdf_page = 0;
            self.image_fullscreen = false;
            return;
        }
        self.pdf_page = pdf_page;
        if mode_selected && let Some(viewer) = self.viewer.as_mut() {
            viewer.mode = Some(mode);
        }
        if advance_image && let Some(entry) = self.next_image(&viewer.path) {
            self.viewer = Some(Viewer {
                path: entry.path.clone(),
                name: entry.name.clone(),
                total: Some(entry.size),
                mode: Some(ViewerMode::Image),
            });
            self.image_preview = None;
            return;
        }
        if retreat_image && let Some(entry) = self.previous_image(&viewer.path) {
            self.viewer = Some(Viewer {
                path: entry.path.clone(),
                name: entry.name.clone(),
                total: Some(entry.size),
                mode: Some(ViewerMode::Image),
            });
            self.image_preview = None;
            return;
        }
        if enter_fullscreen {
            self.image_fullscreen = true;
            self.show_fullscreen_image(ui, &viewer, image_preview.as_ref());
            return;
        }
        if mode == ViewerMode::Image
            && let Some(ImagePreviewDisplay::Ready(texture)) = &image_preview
            && self.fitted_image != Some(texture.id())
            && let (Some(window), Some(viewport)) = (response.rect, image_viewport)
        {
            self.viewer_resize = Some((window.size() + texture.size_vec2() - viewport.size()).ceil());
            self.fitted_image = Some(texture.id());
            ui.ctx().request_repaint();
        }
        if download {
            self.begin_download_one(viewer.path.clone());
        }
    }

    /// Draw the open dialog and act on its buttons.
    fn show_dialog(
        &mut self,
        ui: &mut Ui,
        palette: &Palette,
        access: &mut dyn SessionAccess,
        dialog: FileDialog,
    ) {
        let muted = to_color32(palette.text_muted);
        let id = match &dialog {
            FileDialog::NewFolder { .. } => 1_u8,
            FileDialog::Rename { .. } => 2,
            FileDialog::Permissions { .. } => 3,
            FileDialog::Delete { .. } => 4,
        };
        let title = match &dialog {
            FileDialog::NewFolder { .. } => "New folder",
            FileDialog::Rename { .. } => "Rename",
            FileDialog::Permissions { .. } => "Permissions",
            FileDialog::Delete { .. } => "Delete",
        };
        let mut draft = dialog;
        let mut cancel = false;
        let mut confirm = false;
        let response = modal(
            ui.ctx(),
            ("files-dialog", id),
            palette,
            title,
            dialog_width(ui.ctx(), 460.0),
            |ui| {
                match &mut draft {
                    FileDialog::NewFolder { name } => {
                        ui.label(egui::RichText::new("NAME").size(11.0).color(muted));
                        ui.add_space(4.0);
                        text_input(ui, palette, name, "new folder");
                    }
                    FileDialog::Rename { path, name } => {
                        ui.label(egui::RichText::new(path.as_str()).size(11.0).color(muted));
                        ui.add_space(4.0);
                        text_input(ui, palette, name, "new name");
                    }
                    FileDialog::Permissions { path, mode } => {
                        ui.label(egui::RichText::new(path.as_str()).size(11.0).color(muted));
                        ui.add_space(4.0);
                        text_input(ui, palette, mode, "644");
                        ui.label(
                            egui::RichText::new("Octal mode, e.g. 644, 755, 700")
                                .size(11.0)
                                .color(muted),
                        );
                    }
                    FileDialog::Delete { targets, .. } => {
                        let count = targets.len();
                        ui.label(
                            egui::RichText::new(format!(
                                "Delete {count} item{}? This cannot be undone.",
                                plural(count)
                            ))
                            .size(12.0),
                        );
                        ui.add_space(4.0);
                        for (path, _) in targets.iter().take(12) {
                            ui.label(
                                egui::RichText::new(file_name(path).unwrap_or(path))
                                    .size(11.0)
                                    .color(muted),
                            );
                        }
                    }
                }
                footer(ui, |ui| {
                    if small_button_enabled(ui, palette, "Cancel", true) {
                        cancel = true;
                    }
                    let ready = match &draft {
                        FileDialog::NewFolder { name } => valid_name(name),
                        FileDialog::Rename { name, .. } => valid_name(name),
                        FileDialog::Permissions { mode, .. } => parse_mode(mode).is_some(),
                        FileDialog::Delete { .. } => true,
                    };
                    let label = match &draft {
                        FileDialog::Delete { .. } => "Delete",
                        _ => "OK",
                    };
                    let mut button = Button::new(label).compact().enabled(ready);
                    if matches!(draft, FileDialog::Delete { .. }) {
                        button = button.primary();
                    }
                    let response = button.show(ui, palette);
                    if let FileDialog::Delete {
                        focus_confirmation,
                        ..
                    } = &mut draft
                        && *focus_confirmation
                    {
                        response.request_focus();
                        *focus_confirmation = false;
                    }
                    confirm = response.clicked();
                });
            },
        );

        if response.dismissed || cancel {
            self.dialog = None;
            return;
        }
        if !confirm {
            // Keep whatever was typed.
            self.dialog = Some(draft);
            return;
        }
        self.dialog = None;
        match draft {
            FileDialog::NewFolder { name } => {
                let path = join_remote(&self.path.clone(), name.trim());
                access.mkdir(&path);
                self.notice = Some((format!("Created {path}"), false));
            }
            FileDialog::Rename { path, name } => {
                let trimmed = name.trim().to_owned();
                let parent = parent_path(&path).unwrap_or_default();
                let to = join_remote(&parent, &trimmed);
                access.rename(&path, &to);
                self.notice = Some((format!("Renamed to {trimmed}"), false));
                self.selected.clear();
            }
            FileDialog::Permissions { path, mode } => {
                if let Some(bits) = parse_mode(&mode) {
                    access.chmod(&path, bits);
                    self.notice = Some((
                        format!("Mode {bits:03o} on {}", file_name(&path).unwrap_or(&path)),
                        false,
                    ));
                }
            }
            FileDialog::Delete { targets, .. } => {
                let viewed = self
                    .viewer
                    .as_ref()
                    .filter(|viewer| targets.iter().any(|(path, _)| path == &viewer.path))
                    .map(|viewer| viewer.path.clone());
                // The listing still holds the file being deleted, so the image after it is
                // the one the viewer shows next.
                let next = viewed
                    .as_deref()
                    .and_then(|path| self.next_image(path))
                    .map(|entry| Viewer {
                        path: entry.path.clone(),
                        name: entry.name.clone(),
                        total: Some(entry.size),
                        mode: Some(ViewerMode::Image),
                    });
                for (path, is_dir) in &targets {
                    access.remove(path, *is_dir);
                }
                self.notice = Some((
                    format!("Deleted {} item{}", targets.len(), plural(targets.len())),
                    false,
                ));
                self.selected.clear();
                if viewed.is_some() {
                    self.viewer = next;
                    self.image_preview = None;
                    self.image_fullscreen = false;
                }
            }
        }
    }

    /// Mode the permissions dialog starts with for `path`.
    fn mode_of(&self, path: &str) -> String {
        self.entries
            .iter()
            .find(|entry| entry.path == path)
            .and_then(|entry| entry.permissions)
            .map(octal_mode)
            .unwrap_or_else(|| "644".to_owned())
    }

    /// The selection with the kind of each item, for the delete dialog.
    fn selection_with_kind(&self) -> Vec<(String, bool)> {
        self.selected
            .iter()
            .map(|path| {
                let is_dir = self
                    .entries
                    .iter()
                    .find(|entry| &entry.path == path)
                    .is_some_and(|entry| entry.is_dir);
                (path.clone(), is_dir)
            })
            .collect()
    }
}

/// Gap between two table columns.
const CELL_GAP: f32 = 10.0;
/// Height of the table headings.
const HEADING_HEIGHT: f32 = 19.0;
/// Height of one row.
const ROW_HEIGHT: f32 = 18.0;
/// Below this a column cannot show anything useful, so it is dropped and its
/// width goes back to the name.
const MIN_COLUMN_WIDTH: f32 = 44.0;
/// How far the pane width may drift before the columns are measured again.
const COLUMN_SLACK: f32 = 0.5;

/// Lay the four columns out in priority order.
///
/// The name comes first, then the size, then the permissions and finally the
/// date: when the pane is too narrow the date gives way before the permissions,
/// the permissions before the size, and the size before the name. Whatever is
/// left over goes back to the name, so the row always fills the pane.
pub fn column_widths(content: f32, name_need: f32, narrow: &[f32; 3]) -> [f32; 4] {
    let mut widths = [
        name_need.max(MIN_COLUMN_WIDTH),
        narrow[0] + CELL_GAP,
        narrow[1] + CELL_GAP,
        narrow[2] + CELL_GAP,
    ];
    let mut total: f32 = widths.iter().sum();

    // Take from the least important column first.
    for index in [3, 2, 1, 0] {
        if total <= content {
            break;
        }
        let give = (total - content).min(widths[index]);
        widths[index] -= give;
        total -= give;
    }
    // A column squeezed past usefulness is dropped entirely.
    for index in [3, 2, 1] {
        if widths[index] > 0.0 && widths[index] < MIN_COLUMN_WIDTH {
            widths[0] += widths[index];
            widths[index] = 0.0;
        }
    }
    // The name takes the slack.
    let used: f32 = widths.iter().sum();
    widths[0] += (content - used).max(0.0);
    widths
}
/// Height the file browser's list asks for inside a dialog.
const DIALOG_LIST_HEIGHT: f32 = 320.0;
/// Height of a transfer's progress track.
const TRANSFER_TRACK_HEIGHT: f32 = 4.0;
/// Share of the track covered by the sweep of a job whose size is not known yet.
const INDETERMINATE_FILL: f32 = 0.3;
/// Seconds one sweep of that unknown-length segment takes.
const SWEEP_SECONDS: f32 = 1.4;
/// Height one transfer row takes, including its track and the gap after it.
const TRANSFER_ROW_HEIGHT: f32 = 28.0;
/// Transfer rows shown at once; the list scrolls past this.
const TRANSFER_ROWS: usize = 5;
/// Padding above and below the transfer list.
const TRANSFERS_PADDING: f32 = 12.0;

/// Room the transfer list needs for `count` rows.
fn transfers_area_height(count: usize) -> f32 {
    if count == 0 {
        0.0
    } else {
        count.min(TRANSFER_ROWS) as f32 * TRANSFER_ROW_HEIGHT + TRANSFERS_PADDING
    }
}

/// One table cell: ellipsised, right-aligned for the size column.
#[allow(clippy::too_many_arguments)]
fn cell_paint(
    painter: &egui::Painter,
    rect: egui::Rect,
    offset: f32,
    width: f32,
    value: &str,
    font: &egui::FontId,
    colour: egui::Color32,
    right_aligned: bool,
    content: f32,
) {
    let room = (width - 8.0).max(8.0);
    let caption = ellipsize(painter, value, font.clone(), room);
    let used = painter
        .layout_no_wrap(caption.clone(), font.clone(), colour)
        .size()
        .x;
    let x = if right_aligned {
        rect.left() + offset + width - 4.0 - used
    } else {
        rect.left() + offset + 4.0
    };
    painter.text(
        egui::pos2(x.min(rect.left() + content - 2.0), rect.center().y),
        egui::Align2::LEFT_CENTER,
        caption,
        font.clone(),
        colour,
    );
}

/// The `sftp-toolbar-sep` divider between toolbar groups.
fn toolbar_separator(ui: &mut Ui, palette: &Palette) {
    let (rect, _) = ui.allocate_exact_size(egui::Vec2::new(1.0, 18.0), egui::Sense::hover());
    ui.painter().vline(
        rect.center().x,
        rect.y_range(),
        egui::Stroke::new(1.0, to_color32(palette.border)),
    );
    ui.add_space(4.0);
}

/// Whether an event is the pointer being used.
///
/// A file drag in progress never sends one: the drag holds the pointer, so the pane sees no
/// movement, no button and no wheel until it is over.
fn is_pointer_input(event: &egui::Event) -> bool {
    matches!(
        event,
        egui::Event::PointerMoved(_)
            | egui::Event::MouseMoved(_)
            | egui::Event::PointerButton { .. }
            | egui::Event::PointerGone
            | egui::Event::MouseWheel { .. }
    )
}

/// The reference's `.sftp-drop-hint`: a dashed box over the table while files
/// are dragged in.
fn paint_drop_hint(ui: &mut Ui, palette: &Palette, area: egui::Rect, path: &str) {
    let painter = ui.painter();
    painter.rect_filled(area, 0.0, faded(palette.bg_panel, 0.8));
    let box_rect = egui::Rect::from_center_size(area.center(), egui::Vec2::new(240.0, 96.0));
    let stroke = egui::Stroke::new(2.0, to_color32(palette.accent));
    let corners = [
        box_rect.left_top(),
        box_rect.right_top(),
        box_rect.right_bottom(),
        box_rect.left_bottom(),
        box_rect.left_top(),
    ];
    painter.add(egui::Shape::dashed_line(&corners, stroke, 6.0, 4.0));
    painter.text(
        egui::pos2(box_rect.center().x, box_rect.top() + 26.0),
        egui::Align2::CENTER_CENTER,
        "⬆",
        egui::FontId::proportional(26.0),
        to_color32(palette.accent),
    );
    painter.text(
        egui::pos2(box_rect.center().x, box_rect.top() + 54.0),
        egui::Align2::CENTER_CENTER,
        "Drop files to upload",
        egui::FontId::proportional(13.0),
        to_color32(palette.text),
    );
    painter.text(
        egui::pos2(box_rect.center().x, box_rect.top() + 74.0),
        egui::Align2::CENTER_CENTER,
        format!("into {}", if path.is_empty() { "/" } else { path }),
        egui::FontId::proportional(12.0),
        to_color32(palette.text_muted),
    );
}

/// The reference's `.sftp-notice`: a pill over the bottom of the table.
fn paint_notice(ui: &mut Ui, palette: &Palette, area: egui::Rect, message: &str, failed: bool) {
    let font = egui::FontId::proportional(12.0);
    let colour = if failed {
        to_color32(palette.danger)
    } else {
        to_color32(palette.text)
    };
    let galley = {
        let mut job = egui::text::LayoutJob::simple_singleline(message.to_owned(), font, colour);
        job.wrap = egui::text::TextWrapping::truncate_at_width((area.width() - 40.0).max(40.0));
        ui.painter().layout_job(job)
    };
    let size = galley.size() + egui::Vec2::new(24.0, 12.0);
    let rect = egui::Rect::from_center_size(
        egui::pos2(area.center().x, area.bottom() - 10.0 - size.y / 2.0),
        size,
    );
    ui.painter().rect(
        rect,
        4.0,
        to_color32(palette.bg_input),
        egui::Stroke::new(1.0, to_color32(palette.border)),
        egui::StrokeKind::Inside,
    );
    ui.painter()
        .galley(rect.center() - galley.size() / 2.0, galley, colour);
}

/// A message centred in `area` — the reference's `.sftp-empty` block.
fn centred_message(
    ui: &mut Ui,
    _palette: &Palette,
    area: egui::Rect,
    message: &str,
    colour: egui::Color32,
) {
    ui.painter().text(
        egui::pos2(area.center().x, area.top() + 28.0),
        egui::Align2::CENTER_CENTER,
        message,
        egui::FontId::proportional(12.0),
        colour,
    );
}

/// `-rw-r--r--`-style mode, the reference's `modeSymbolic`.
pub fn mode_symbolic(entry: &SftpEntry) -> String {
    let kind = if entry.is_link {
        'l'
    } else if entry.is_dir {
        'd'
    } else {
        '-'
    };
    let mut text = String::with_capacity(10);
    text.push(kind);
    let mode = entry.permissions.unwrap_or(0);
    for (bit, letter) in [
        (0o400, 'r'),
        (0o200, 'w'),
        (0o100, 'x'),
        (0o040, 'r'),
        (0o020, 'w'),
        (0o010, 'x'),
        (0o004, 'r'),
        (0o002, 'w'),
        (0o001, 'x'),
    ] {
        text.push(if mode & bit != 0 { letter } else { '-' });
    }
    text
}

/// `—` for a directory, otherwise the size.
fn size_cell(entry: &SftpEntry) -> String {
    if entry.is_dir {
        "—".to_owned()
    } else {
        format_entry_size(entry.size)
    }
}

/// `YYYY-MM-DD HH:MM`, or `—`.
fn date_cell(entry: &SftpEntry) -> String {
    entry
        .modified
        .map(format_timestamp)
        .unwrap_or_else(|| "—".to_owned())
}

/// `<root>.zip` for a folder or selection.
fn archive_name(root: &str) -> String {
    format!("{}.zip", file_name(root).unwrap_or("archive"))
}

/// Add the `.zip` suffix a save dialog may have dropped.
fn with_zip_suffix(path: std::path::PathBuf) -> String {
    let text = path.to_string_lossy().into_owned();
    if text.to_lowercase().ends_with(".zip") {
        text
    } else {
        format!("{text}.zip")
    }
}

/// Remember the folder a file was saved into.
fn remember_dir(save_dir: &mut String, path: &std::path::Path) {
    if let Some(parent) = path.parent() {
        *save_dir = parent.to_string_lossy().into_owned();
    }
}

/// Whether `bytes` look like text rather than a binary file.
pub fn looks_binary(bytes: &[u8]) -> bool {
    // The reference's `isLikelyTextView`: text when no control byte shows up,
    // tab / LF / FF / CR excepted. High-bit bytes are allowed so UTF-8 and
    // latin-1 text stay readable.
    bytes
        .iter()
        .any(|byte| !matches!(byte, 0x09 | 0x0a | 0x0c | 0x0d) && (*byte < 0x20 || *byte == 0x7f))
}

/// Text of the viewer, with the trailing newline dropped.
pub fn viewer_text(bytes: &[u8]) -> String {
    // UTF-8 when it is valid, otherwise byte-per-char (latin-1), which is what
    // the reference's `decodeViewText` does.
    let text = match std::str::from_utf8(bytes) {
        Ok(text) => text.to_owned(),
        Err(_) => bytes.iter().map(|byte| *byte as char).collect(),
    };
    text.trim_end_matches(['\n', '\r']).to_owned()
}

fn is_markdown_file(name: &str) -> bool {
    std::path::Path::new(name)
        .extension()
        .is_some_and(|extension| {
            extension.eq_ignore_ascii_case("md")
                || extension.eq_ignore_ascii_case("markdown")
        })
}

fn is_pdf_file(name: &str) -> bool {
    std::path::Path::new(name)
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("pdf"))
}

fn is_image_file(name: &str) -> bool {
    image_format(name).is_some()
}

fn image_format(name: &str) -> Option<PreviewImageFormat> {
    let extension = std::path::Path::new(name).extension()?.to_str()?;
    Some(match extension.to_ascii_lowercase().as_str() {
        "avif" => PreviewImageFormat::Avif,
        "jxl" => PreviewImageFormat::JpegXl,
        "bmp" => PreviewImageFormat::Standard(image::ImageFormat::Bmp),
        "gif" => PreviewImageFormat::Standard(image::ImageFormat::Gif),
        "jpeg" | "jpg" => PreviewImageFormat::Standard(image::ImageFormat::Jpeg),
        "png" => PreviewImageFormat::Standard(image::ImageFormat::Png),
        "webp" => PreviewImageFormat::Standard(image::ImageFormat::WebP),
        _ => return None,
    })
}

enum PreviewImageFormat {
    Avif,
    JpegXl,
    Standard(image::ImageFormat),
}

fn decode_image_preview(name: &str, bytes: &[u8]) -> Result<DecodedImage, String> {
    match image_format(name).ok_or_else(|| "Unsupported image format.".to_owned())? {
        PreviewImageFormat::Avif => {
            let options = heifer::Options::new()
                .with_max_threads(1)
                .with_max_pixels(IMAGE_DECODE_MAX_PIXELS)
                .with_max_memory_bytes(IMAGE_DECODE_MAX_ALLOC);
            let image =
                heifer::decode_srgb_rgba8(bytes, &options).map_err(|error| error.to_string())?;
            Ok(DecodedImage {
                width: image.width as usize,
                height: image.height as usize,
                rgba: image.data,
            })
        }
        PreviewImageFormat::JpegXl => decode_image_decoder(
            jxl_oxide::integration::JxlDecoder::new(Cursor::new(bytes))
                .map_err(|error| error.to_string())?,
        ),
        PreviewImageFormat::Standard(format) => {
            let mut reader = image::ImageReader::with_format(Cursor::new(bytes), format);
            reader.limits(image_decode_limits());
            decode_image_decoder(reader.into_decoder().map_err(|error| error.to_string())?)
        }
    }
}

fn decode_image_decoder(mut decoder: impl image::ImageDecoder) -> Result<DecodedImage, String> {
    decoder
        .set_limits(image_decode_limits())
        .map_err(|error| error.to_string())?;
    let (width, height) = decoder.dimensions();
    validate_image_dimensions(width, height)?;
    let image = image::DynamicImage::from_decoder(decoder)
        .map_err(|error| error.to_string())?
        .to_rgba8();
    Ok(DecodedImage {
        width: image.width() as usize,
        height: image.height() as usize,
        rgba: image.into_raw(),
    })
}

fn decode_pdf_page(bytes: &[u8], page_index: usize) -> Result<RenderedPdfPage, String> {
    let pdf = hayro::hayro_syntax::Pdf::new(bytes.to_vec()).map_err(|error| error.to_string())?;
    let pages = pdf.pages();
    let page_count = pages.len();
    let page = pages
        .get(page_index)
        .ok_or_else(|| "PDF has no page at the requested index.".to_owned())?;
    let (width, height) = page.render_dimensions();
    if !width.is_finite() || !height.is_finite() || width < 1.0 || height < 1.0 {
        return Err("PDF page dimensions are invalid.".to_owned());
    }
    let scale = (PDF_PREVIEW_MAX_DIMENSION / width.max(height))
        .min((PDF_PREVIEW_MAX_PIXELS / (f64::from(width) * f64::from(height))).sqrt() as f32)
        .min(1.0);
    if width * scale < 1.0 || height * scale < 1.0 {
        return Err("PDF page dimensions exceed the preview limits.".to_owned());
    }
    let pixmap = hayro::render(
        page,
        &hayro::RenderCache::new(),
        &hayro::hayro_interpret::InterpreterSettings::default(),
        &hayro::RenderSettings::default(),
        &hayro::PixmapSettings {
            x_scale: scale,
            y_scale: scale,
            bg_color: hayro::vello_cpu::color::palette::css::WHITE,
        },
    );
    Ok(RenderedPdfPage {
        page_count,
        image: DecodedImage {
            width: usize::from(pixmap.width()),
            height: usize::from(pixmap.height()),
            rgba: pixmap.take_rgba8(hayro::vello_cpu::peniko::ImageAlphaType::AlphaPremultiplied),
        },
    })
}

fn image_decode_limits() -> image::Limits {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(IMAGE_DECODE_MAX_DIMENSION);
    limits.max_image_height = Some(IMAGE_DECODE_MAX_DIMENSION);
    limits.max_alloc = Some(IMAGE_DECODE_MAX_ALLOC);
    limits
}

fn fit_image_size(image: egui::Vec2, bounds: egui::Vec2) -> egui::Vec2 {
    let scale = (bounds.x / image.x).min(bounds.y / image.y).min(1.0);
    image * scale
}

fn validate_image_dimensions(width: u32, height: u32) -> Result<(), String> {
    if width == 0 || height == 0 {
        return Err("Image dimensions must be non-zero.".to_owned());
    }
    if u64::from(width) * u64::from(height) > IMAGE_DECODE_MAX_PIXELS {
        return Err("Image dimensions exceed the preview limit.".to_owned());
    }
    Ok(())
}

/// A `hexdump -C`-style dump: offset, sixteen bytes, then their characters.
pub fn hex_dump(bytes: &[u8]) -> String {
    const PER_ROW: usize = 16;
    let mut out = String::new();
    for (row, chunk) in bytes.chunks(PER_ROW).enumerate() {
        let mut hex = String::new();
        let mut text = String::new();
        for (index, byte) in chunk.iter().enumerate() {
            if index == PER_ROW / 2 {
                hex.push(' ');
            }
            hex.push_str(&format!("{byte:02x} "));
            text.push(if (0x20..0x7f).contains(byte) {
                *byte as char
            } else {
                '.'
            });
        }
        while hex.len() < PER_ROW * 3 + 1 {
            hex.push(' ');
        }
        out.push_str(&format!("{:08x}  {hex} |{text}|\n", row * PER_ROW));
    }
    out
}

/// One entry of the local file picker.
pub struct LocalEntry {
    /// File or directory name.
    pub name: String,
    /// Full local path.
    pub path: String,
    /// Whether it is a directory.
    pub is_dir: bool,
}

/// Entries of a local directory, folders first; unreadable ones read as empty.
pub fn local_entries(directory: &str) -> Vec<LocalEntry> {
    let Ok(read) = std::fs::read_dir(directory) else {
        return Vec::new();
    };
    let mut entries: Vec<LocalEntry> = read
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') && name != "." && name != ".." {
                return None;
            }
            let is_dir = entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false);
            Some(LocalEntry {
                name,
                path: entry.path().to_string_lossy().into_owned(),
                is_dir,
            })
        })
        .collect();
    entries.sort_by(|left, right| {
        right
            .is_dir
            .cmp(&left.is_dir)
            .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
    });
    entries
}

/// Join two local path parts with one separator.
pub fn join_local(directory: &str, name: &str) -> String {
    if directory.ends_with('/') {
        format!("{directory}{name}")
    } else {
        format!("{directory}/{name}")
    }
}

/// What a clickable row received this frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RowClick {
    None,
    Single,
    Double,
}

/// One clickable row of the local picker.
fn local_row(ui: &mut Ui, palette: &Palette, label: &str, selected: bool) -> RowClick {
    let (rect, response) = ui.allocate_exact_size(
        egui::Vec2::new(ui.available_width(), ROW_HEIGHT),
        egui::Sense::click(),
    );
    if selected {
        ui.painter()
            .rect_filled(rect, 0.0, faded(palette.accent, 0.22));
    } else if response.hovered() {
        ui.painter()
            .rect_filled(rect, 0.0, faded(palette.accent, 0.08));
    }
    ui.painter().text(
        egui::pos2(rect.left() + 2.0, rect.center().y),
        egui::Align2::LEFT_CENTER,
        ellipsize(
            ui.painter(),
            label,
            egui::FontId::proportional(12.0),
            rect.width() - 4.0,
        ),
        egui::FontId::proportional(12.0),
        to_color32(palette.text),
    );
    // A double click is also a click, so it has to be checked first — and a
    // third click in quick succession still means "open this".
    if response.double_clicked() || response.triple_clicked() {
        RowClick::Double
    } else if response.clicked() {
        RowClick::Single
    } else {
        RowClick::None
    }
}

/// `text`, shortened with an ellipsis when it is wider than `width`.
fn ellipsize(painter: &egui::Painter, text: &str, font: egui::FontId, width: f32) -> String {
    if width <= 0.0 {
        return String::new();
    }
    let measure = |candidate: &str| {
        painter
            .layout_no_wrap(candidate.to_owned(), font.clone(), egui::Color32::WHITE)
            .size()
            .x
    };
    if measure(text) <= width {
        return text.to_owned();
    }
    let mut shortened: Vec<char> = text.chars().collect();
    while !shortened.is_empty() {
        shortened.pop();
        let candidate = format!("{}…", shortened.iter().collect::<String>());
        if measure(&candidate) <= width {
            return candidate;
        }
    }
    String::new()
}

/// `""` for one item, `"s"` for several.
fn plural(count: usize) -> &'static str {
    if count == 1 { "" } else { "s" }
}

/// `YYYY-MM-DD HH:MM` for an epoch second count.
pub fn format_timestamp(seconds: u64) -> String {
    crate::time::format_local_seconds(seconds)
}

#[cfg(test)]
mod tests {
    /// No secret settings in these tests: panes read them through the context.
    static EMPTY_SECRETS: std::collections::BTreeMap<String, String> =
        std::collections::BTreeMap::new();
    const TRANSFER_STOP_TEST_CLICK_INSET: f32 = 2.0;

    use super::*;

    /// Access that answers with one fixed listing and records what it was asked.
    #[derive(Default)]
    struct FakeAccess {
        listing: Option<SftpListing>,
        requested: Vec<String>,
        refreshed: Vec<String>,
        resolved: Vec<String>,
        loading: bool,
        error: Option<String>,
        uploads: Vec<(String, String)>,
        downloads: Vec<(String, String)>,
        transfer: Option<String>,
        made: Vec<String>,
        renamed: Vec<(String, String)>,
        removed: Vec<(String, bool)>,
        modes: Vec<(String, u32)>,
        contents: std::collections::HashMap<String, FileContent>,
        upload_batches: Vec<Vec<(String, String)>>,
        upload_trees: Vec<(Vec<String>, String)>,
        download_batches: Vec<Vec<(String, String)>>,
        copies: Vec<(Vec<(String, String)>, bool)>,
        trees: Vec<(Vec<String>, String)>,
        zips: Vec<(Vec<String>, String)>,
        progress_state: Option<(u64, Option<u64>)>,
        transferring: bool,
        rows: Vec<TransferRow>,
        retried: usize,
        stop_count: usize,
        screen: String,
        typed: String,
    }

    impl SftpAccess for FakeAccess {
        fn request_listing(&mut self, path: &str) {
            self.requested.push(path.to_owned());
        }

        fn refresh(&mut self, path: &str) {
            self.refreshed.push(path.to_owned());
        }

        fn listing(&self) -> Option<&SftpListing> {
            self.listing.as_ref()
        }

        fn listing_revision(&self) -> u64 {
            // The fake's listing never changes, so one copy is enough for the whole test.
            0
        }

        fn is_loading(&self) -> bool {
            self.loading
        }

        fn error(&self) -> Option<&str> {
            self.error.as_deref()
        }

        fn upload(&mut self, local: &str, remote: &str) {
            self.uploads.push((local.to_owned(), remote.to_owned()));
        }

        fn write_file(&mut self, _remote: &str, _content: Vec<u8>) {}

        fn download(&mut self, remote: &str, local: &str) {
            self.downloads.push((remote.to_owned(), local.to_owned()));
        }

        fn is_transferring(&self) -> bool {
            self.transferring
        }

        fn transfer_status(&self) -> Option<&str> {
            self.transfer.as_deref()
        }

        fn transfer_failed(&self) -> bool {
            false
        }

        fn report_problem(&mut self, message: &str) {
            self.error = Some(message.to_owned());
        }

        fn resolve(&mut self, path: &str) -> Option<String> {
            self.resolved.push(path.to_owned());
            Some("/home/dev".to_owned())
        }

        fn mkdir(&mut self, path: &str) {
            self.made.push(path.to_owned());
        }

        fn rename(&mut self, from: &str, to: &str) {
            self.renamed.push((from.to_owned(), to.to_owned()));
        }

        fn remove(&mut self, path: &str, is_dir: bool) {
            self.removed.push((path.to_owned(), is_dir));
        }

        fn chmod(&mut self, path: &str, mode: u32) {
            self.modes.push((path.to_owned(), mode));
        }

        fn read(&mut self, path: &str, _max_bytes: u64) -> Option<FileContent> {
            self.contents.get(path).cloned()
        }

        fn upload_many(&mut self, items: Vec<(String, String)>) {
            self.upload_batches.push(items);
        }

        fn upload_tree(&mut self, items: Vec<String>, dir: &str) {
            self.upload_trees.push((items, dir.to_owned()));
        }

        fn download_many(&mut self, items: Vec<(String, String)>) {
            self.download_batches.push(items);
        }

        fn copy_many(&mut self, items: Vec<(String, String)>, move_items: bool) {
            self.copies.push((items, move_items));
        }

        fn progress(&self) -> Option<(u64, Option<u64>)> {
            self.progress_state
        }

        fn download_tree(&mut self, items: Vec<String>, dir: &str) {
            self.trees.push((items, dir.to_owned()));
        }

        fn download_zip(&mut self, items: Vec<String>, archive: &str) {
            self.zips.push((items, archive.to_owned()));
        }

        fn transfers(&self) -> Vec<TransferRow> {
            self.rows.clone()
        }

        fn stop_transfer(&mut self) {
            self.stop_count += 1;
        }

        fn retry(&mut self) {
            self.retried += 1;
        }
    }

    // The pane is handed one access object for every capability.
    impl crate::monitor::MonitorAccess for FakeAccess {}

    impl crate::command::CommandAccess for FakeAccess {
        fn exec(&mut self, _key: &str, _command: &str) {}

        fn output(&self, _key: &str) -> Option<&crate::command::CommandOutput> {
            None
        }

        fn failure(&self, _key: &str) -> Option<&str> {
            None
        }

        fn is_running(&self, _key: &str) -> bool {
            false
        }

        fn cancel(&mut self, _key: &str) {}
    }

    impl crate::command::TcpAccess for FakeAccess {
        fn open_forward(&mut self, _key: &str, _host: &str, _port: u16) {}

        fn forward_address(&self, _key: &str) -> Option<&str> {
            None
        }

        fn forward_error(&self, _key: &str) -> Option<&str> {
            None
        }

        fn forward_pending(&self, _key: &str) -> bool {
            false
        }
    }

    impl crate::plugin::TerminalAccess for FakeAccess {
        fn screen_text(&self) -> String {
            self.screen.clone()
        }

        fn type_text(&mut self, text: &str) {
            self.typed.push_str(text);
        }

        fn is_closed(&self) -> bool {
            false
        }
    }

    /// A click and release at `pos`.
    fn press(pos: egui::Pos2) -> Vec<egui::Event> {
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

    /// A key press with no modifiers.
    fn key_event(key: egui::Key) -> Vec<egui::Event> {
        vec![egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }]
    }

    /// Runs frames against one context, so hover and double-click state carry
    /// over between clicks the way they do on screen.
    struct PointerHarness {
        ctx: egui::Context,
        time: f64,
        cursor: egui::CursorIcon,
    }

    impl PointerHarness {
        fn new() -> Self {
            Self {
                ctx: egui::Context::default(),
                time: 1.0,
                cursor: egui::CursorIcon::Default,
            }
        }

        /// Draw one frame, returning where every text ended up.
        fn frame(
            &mut self,
            plugin: &mut Files,
            access: &mut FakeAccess,
            events: Vec<egui::Event>,
        ) -> Vec<(String, egui::Pos2)> {
            self.frame_with(plugin, access, events, 0)
        }

        /// One frame drawn into a pane `width` wide.
        fn frame_sized(
            &mut self,
            plugin: &mut Files,
            access: &mut FakeAccess,
            events: Vec<egui::Event>,
            width: f32,
        ) -> Vec<(String, egui::Pos2)> {
            let mut texts = Vec::new();
            for pass in 0..2 {
                self.time += if events.is_empty() { 0.5 } else { 0.05 };
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::Vec2::new(width, 900.0),
                    )),
                    time: Some(self.time),
                    events: if pass == 0 {
                        Vec::new()
                    } else {
                        events.clone()
                    },
                    ..Default::default()
                };
                let mut settings = serde_json::Map::new();
                let mut output = self.ctx.run_ui(input, |ui| {
                    let mut context = PluginContext {
                        palette: Palette::dark(),
                        host_label: "dev".to_owned(),
                        environment: "a test shell".to_owned(),
                        status: SessionStatus::Connected,
                        settings: &mut settings,
                        scope: "host-1".to_owned(),
                        session: Some(&mut *access),
                        events: &[],
                        pending_input: Vec::new(),
                        repaint_after: None,
                        secrets: &EMPTY_SECRETS,
                        secret_writes: Vec::new(),
                        remote: None,
                        mounts: None,
                        shared_chats: None,
                    };
                    plugin.show(ui, &mut context);
                });
                self.cursor = output.platform_output.cursor_icon;
                texts.clear();
                for clipped in std::mem::take(&mut output.shapes) {
                    if let egui::Shape::Text(text) = clipped.shape {
                        texts.push((text.galley.text().to_owned(), text.pos));
                    }
                }
                output.drop_without_applying_deltas();
            }
            texts
        }

        /// One frame with `hovered` files being dragged over the pane.
        fn frame_with(
            &mut self,
            plugin: &mut Files,
            access: &mut FakeAccess,
            events: Vec<egui::Event>,
            hovered: usize,
        ) -> Vec<(String, egui::Pos2)> {
            // egui attributes a click to a widget that already existed, so the
            // first pass paints the pane and only the second one gets the event.
            let mut texts = Vec::new();
            for pass in 0..2 {
                // Frames without events move the clock well past the
                // double-click window, so only clicks sent back to back chain.
                self.time += if events.is_empty() { 0.5 } else { 0.05 };
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::Vec2::new(520.0, 900.0),
                    )),
                    time: Some(self.time),
                    events: if pass == 0 {
                        Vec::new()
                    } else {
                        events.clone()
                    },
                    hovered_files: (0..hovered)
                        .map(|index| egui::HoveredFile {
                            mime: "text/plain".to_owned(),
                            path: Some(std::path::PathBuf::from(format!("/tmp/{index}.txt"))),
                        })
                        .collect(),
                    ..Default::default()
                };
                let mut settings = serde_json::Map::new();
                let mut output = self.ctx.run_ui(input, |ui| {
                    let mut context = PluginContext {
                        palette: Palette::dark(),
                        host_label: "dev".to_owned(),
                        environment: "a test shell".to_owned(),
                        status: SessionStatus::Connected,
                        settings: &mut settings,
                        scope: "host-1".to_owned(),
                        session: Some(&mut *access),
                        events: &[],
                        pending_input: Vec::new(),
                        repaint_after: None,
                        secrets: &EMPTY_SECRETS,
                        secret_writes: Vec::new(),
                        remote: None,
                        mounts: None,
                        shared_chats: None,
                    };
                    plugin.show(ui, &mut context);
                });
                self.cursor = output.platform_output.cursor_icon;
                texts.clear();
                for clipped in std::mem::take(&mut output.shapes) {
                    if let egui::Shape::Text(text) = clipped.shape {
                        texts.push((text.galley.text().to_owned(), text.pos));
                    }
                }
                output.drop_without_applying_deltas();
            }
            texts
        }

        /// Where `label` was painted.
        ///
        /// The last match wins: a modal is painted over the pane, and both can
        /// show a row with the same label.
        fn find(&mut self, plugin: &mut Files, access: &mut FakeAccess, label: &str) -> egui::Pos2 {
            let texts = self.frame(plugin, access, Vec::new());
            match texts.iter().rev().find(|(text, _)| text == label) {
                Some((_, pos)) => *pos,
                None => panic!(
                    "{label} was not painted; the pane shows {:?}",
                    texts
                        .iter()
                        .map(|(text, _)| text.as_str())
                        .collect::<Vec<_>>()
                ),
            }
        }

        fn click(&mut self, plugin: &mut Files, access: &mut FakeAccess, pos: egui::Pos2) {
            self.frame(plugin, access, press(pos));
        }

        fn drag(
            &mut self,
            plugin: &mut Files,
            access: &mut FakeAccess,
            from: egui::Pos2,
            to: egui::Pos2,
            copy: bool,
        ) -> egui::CursorIcon {
            let modifiers = if copy {
                egui::Modifiers::CTRL
            } else {
                egui::Modifiers::default()
            };
            self.frame(
                plugin,
                access,
                vec![
                    egui::Event::ModifiersChanged(modifiers),
                    egui::Event::PointerMoved(from),
                    egui::Event::PointerButton {
                        pos: from,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers,
                    },
                ],
            );
            self.frame(plugin, access, vec![egui::Event::PointerMoved(to)]);
            self.frame(plugin, access, vec![egui::Event::PointerMoved(to)]);
            let cursor = self.cursor;
            self.frame(
                plugin,
                access,
                vec![egui::Event::PointerButton {
                    pos: to,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers,
                }],
            );
            self.frame(
                plugin,
                access,
                vec![egui::Event::ModifiersChanged(egui::Modifiers::default())],
            );
            cursor
        }
    }

    /// Draw two frames and return the painted text.
    fn draw(plugin: &mut Files, access: &mut FakeAccess) -> Vec<String> {
        draw_shapes(plugin, access)
            .into_iter()
            .filter_map(|shape| match shape {
                egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
                _ => None,
            })
            .collect()
    }

    /// Draw two frames and return the shapes painted last.
    fn draw_shapes(plugin: &mut Files, access: &mut FakeAccess) -> Vec<egui::Shape> {
        let ctx = egui::Context::default();
        let palette = Palette::dark();
        let mut settings = serde_json::Map::new();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::Vec2::new(520.0, 900.0),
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
                settings: &mut settings,
                scope: "host-1".to_owned(),
                session: Some(access),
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
            let shapes = std::mem::take(&mut output.shapes);
            painted.clear();
            for clipped in shapes {
                painted.push(clipped.shape);
            }
            output.drop_without_applying_deltas();
        }
        painted
    }

    fn entry(name: &str, is_dir: bool, size: u64, mode: u32, modified: u64) -> SftpEntry {
        SftpEntry {
            name: name.to_owned(),
            path: format!("/home/dev/{name}"),
            is_dir,
            is_link: false,
            size,
            modified: Some(modified),
            permissions: Some(mode),
        }
    }

    fn listing() -> SftpListing {
        SftpListing {
            path: "/home/dev".to_owned(),
            entries: vec![
                entry("docs", true, 0, 0o755, 1_700_000_000),
                entry("readme.txt", false, 2048, 0o644, 1_700_000_100),
                entry(".hidden", false, 10, 0o600, 1_700_000_200),
            ],
        }
    }

    /// Images with a file between them, so "the next image" skips it.
    fn image_listing() -> SftpListing {
        SftpListing {
            path: "/home/dev".to_owned(),
            entries: vec![
                entry("a.png", false, 1, 0o644, 1),
                entry("b.txt", false, 1, 0o644, 1),
                entry("c.webp", false, 1, 0o644, 1),
                entry("d.jpg", false, 1, 0o644, 1),
            ],
        }
    }

    /// The viewer opened on the image `name` in `/home/dev`.
    fn image_viewer(name: &str) -> Viewer {
        Viewer {
            name: name.to_owned(),
            path: format!("/home/dev/{name}"),
            total: Some(1),
            mode: Some(ViewerMode::Image),
        }
    }

    #[test]
    fn the_browser_opens_the_login_directory() {
        let mut plugin = Files::default();
        let mut access = FakeAccess::default();
        draw(&mut plugin, &mut access);
        assert_eq!(access.resolved, ["."]);
        assert_eq!(plugin.current_path(), "/home/dev");
        assert_eq!(
            access.requested.first().map(String::as_str),
            Some("/home/dev")
        );
    }

    #[test]
    fn a_listing_is_painted_with_its_mode_and_date() {
        let mut plugin = Files::default();
        let mut access = FakeAccess {
            listing: Some(listing()),
            ..FakeAccess::default()
        };
        let painted = draw(&mut plugin, &mut access);
        let has = |needle: &str| painted.iter().any(|text| text == needle);
        assert!(has("Name"), "headings missing from {painted:?}");
        assert!(has("Size"));
        assert!(
            has("Permissions"),
            "the mode column is the permission string"
        );
        assert!(
            has("Modified"),
            "the reference calls the last column Modified"
        );
        assert!(has("2.0 KB"));
        // One column, one spelling: the symbolic permissions, never the octal.
        assert!(!has("755"), "no octal duplicate: {painted:?}");
        assert!(!has("644"), "no octal duplicate: {painted:?}");
        // The date is the local wall clock, so only the day is fixed here.
        assert!(
            painted
                .iter()
                .any(|text| text.starts_with("2023-11-14") || text.starts_with("2023-11-15")),
            "{painted:?}"
        );
        assert!(has("drwxr-xr-x"), "{painted:?}");
        assert!(has("-rw-r--r--"), "{painted:?}");
        // Directories show a dash for their size.
        assert!(painted.iter().filter(|text| *text == "—").count() >= 2);
        // There is no hidden-file filter: dot-files are listed.
        assert!(
            painted.iter().any(|text| text.contains(".hidden")),
            "{painted:?}"
        );
    }

    #[test]
    fn ctrl_c_over_the_table_copies_the_selection_as_paths() {
        let mut plugin = Files::default();
        let mut access = FakeAccess {
            listing: Some(listing()),
            ..FakeAccess::default()
        };
        let mut pointer = PointerHarness::new();
        let row = pointer.find(&mut plugin, &mut access, "readme.txt");
        plugin.selected = vec!["/home/dev/readme.txt".to_owned()];

        pointer.frame(
            &mut plugin,
            &mut access,
            vec![egui::Event::PointerMoved(row)],
        );
        pointer.frame(
            &mut plugin,
            &mut access,
            vec![egui::Event::Key {
                key: egui::Key::C,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::COMMAND,
            }],
        );
        assert_eq!(plugin.clipboard, ["/home/dev/readme.txt"]);
        assert!(!plugin.clipboard_cut, "a copy, not a cut");
        assert_eq!(plugin.selected, ["/home/dev/readme.txt"]);
        assert!(plugin.dialog.is_none());
    }

    #[test]
    fn dragging_a_file_to_a_subfolder_moves_or_copies_it() {
        for copy in [false, true] {
            let mut plugin = Files::default();
            let mut access = FakeAccess {
                listing: Some(listing()),
                ..FakeAccess::default()
            };
            let mut pointer = PointerHarness::new();
            let source = pointer.find(&mut plugin, &mut access, "readme.txt");
            let target = pointer.find(&mut plugin, &mut access, "docs");

            let cursor = pointer.drag(&mut plugin, &mut access, source, target, copy);

            assert_eq!(
                access.copies,
                vec![(
                    vec![(
                        "/home/dev/readme.txt".to_owned(),
                        "/home/dev/docs/readme.txt".to_owned()
                    )],
                    !copy
                )]
            );
            assert_eq!(
                cursor,
                if copy {
                    egui::CursorIcon::Copy
                } else {
                    egui::CursorIcon::Move
                }
            );
        }
    }

    #[test]
    fn dragging_a_file_to_the_parent_folder_moves_it_up() {
        let mut plugin = Files::default();
        plugin.path = "/home/dev/docs".to_owned();
        let mut file = entry("readme.txt", false, 1, 0o644, 1_700_000_100);
        file.path = "/home/dev/docs/readme.txt".to_owned();
        let mut access = FakeAccess {
            listing: Some(SftpListing {
                path: plugin.path.clone(),
                entries: vec![file],
            }),
            ..FakeAccess::default()
        };
        let mut pointer = PointerHarness::new();
        let source = pointer.find(&mut plugin, &mut access, "readme.txt");
        let parent = pointer.find(&mut plugin, &mut access, "📁 ..");

        let cursor = pointer.drag(&mut plugin, &mut access, source, parent, false);

        assert_eq!(
            access.copies,
            vec![(
                vec![(
                    "/home/dev/docs/readme.txt".to_owned(),
                    "/home/dev/readme.txt".to_owned()
                )],
                true
            )]
        );
        assert_eq!(cursor, egui::CursorIcon::Move);
    }

    #[test]
    fn dropping_a_dragged_file_on_another_file_does_not_transfer_it() {
        let mut plugin = Files::default();
        let mut access = FakeAccess {
            listing: Some(listing()),
            ..FakeAccess::default()
        };
        let mut pointer = PointerHarness::new();
        let source = pointer.find(&mut plugin, &mut access, "readme.txt");
        let target = pointer.find(&mut plugin, &mut access, ".hidden");

        let cursor = pointer.drag(&mut plugin, &mut access, source, target, false);

        assert!(access.copies.is_empty());
        assert_eq!(cursor, egui::CursorIcon::NoDrop);
    }

    #[test]
    fn files_dragged_over_the_pane_show_the_drop_hint() {
        let mut plugin = Files::default();
        let mut access = FakeAccess {
            listing: Some(listing()),
            ..FakeAccess::default()
        };
        let mut pointer = PointerHarness::new();
        let texts = pointer.frame_with(&mut plugin, &mut access, Vec::new(), 1);
        let painted: Vec<&str> = texts.iter().map(|(text, _)| text.as_str()).collect();
        assert!(painted.contains(&"Drop files to upload"), "{painted:?}");
        assert!(
            painted.iter().any(|text| text.contains("into /home/dev")),
            "{painted:?}"
        );
    }

    #[test]
    fn a_drag_that_ends_without_a_word_leaves_no_hint() {
        let mut plugin = Files::default();
        let mut access = FakeAccess {
            listing: Some(listing()),
            ..FakeAccess::default()
        };
        let mut pointer = PointerHarness::new();
        let hint = |texts: &[(String, egui::Pos2)]| {
            texts
                .iter()
                .any(|(text, _)| text == "Drop files to upload")
        };
        assert!(
            hint(&pointer.frame_with(&mut plugin, &mut access, Vec::new(), 1)),
            "the hint shows a drag the pane is told about"
        );
        // Called off without a cancel: the next mouse move is the only word the pane gets,
        // and without it the hint would cover the table for the rest of the session.
        let moved = vec![egui::Event::PointerMoved(egui::Pos2::new(20.0, 20.0))];
        assert!(
            !hint(&pointer.frame_with(&mut plugin, &mut access, moved, 1)),
            "a lost cancel must take the hint away"
        );
        assert!(
            !hint(&pointer.frame_with(&mut plugin, &mut access, Vec::new(), 1)),
            "the stale hover must not bring the hint back"
        );
        // A drag that really starts afterwards is shown again.
        pointer.frame_with(&mut plugin, &mut access, Vec::new(), 0);
        assert!(
            hint(&pointer.frame_with(&mut plugin, &mut access, Vec::new(), 1)),
            "a new drag shows the hint"
        );
    }

    #[test]
    fn the_delete_key_asks_before_removing_the_selection() {
        let mut plugin = Files::default();
        let mut access = FakeAccess {
            listing: Some(listing()),
            ..FakeAccess::default()
        };
        let mut pointer = PointerHarness::new();
        let row = pointer.find(&mut plugin, &mut access, "readme.txt");
        plugin.selected = vec!["/home/dev/readme.txt".to_owned()];

        // Hover the row, then press Delete: the dialog opens, nothing is deleted.
        pointer.frame(
            &mut plugin,
            &mut access,
            vec![egui::Event::PointerMoved(row)],
        );
        pointer.frame(
            &mut plugin,
            &mut access,
            vec![egui::Event::Key {
                key: egui::Key::Delete,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Default::default(),
            }],
        );
        match plugin.dialog.clone() {
            Some(FileDialog::Delete { targets, .. }) => {
                assert_eq!(targets, [("/home/dev/readme.txt".to_owned(), false)]);
            }
            other => panic!("expected the delete dialog, got {other:?}"),
        }
        assert!(access.removed.is_empty(), "nothing is removed yet");
    }

    #[test]
    fn delete_confirmation_highlights_and_focuses_confirm_without_trapping_focus() {
        const SCREEN_SIZE: egui::Vec2 = egui::Vec2::new(800.0, 600.0);
        const OPEN_ATTEMPTS: usize = 2;
        let palette = Palette::dark();
        let path = "/home/dev/readme.txt";
        for action in [egui::Key::Enter, egui::Key::Escape, egui::Key::Tab] {
            let ctx = egui::Context::default();
            ctx.global_style_mut(|style| style.animation_time = 0.0);
            let mut plugin = Files::default();
            let mut access = FakeAccess::default();
            let frame = |plugin: &mut Files, access: &mut FakeAccess, events| {
                let output = ctx.run_ui(
                    egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, SCREEN_SIZE)),
                        events,
                        ..Default::default()
                    },
                    |ui| {
                        if let Some(dialog) = plugin.dialog.clone() {
                            plugin.show_dialog(ui, &palette, access, dialog);
                        }
                    },
                );
                let highlighted = output.shapes.iter().any(|shape| {
                    matches!(&shape.shape, egui::Shape::Rect(rect)
                        if rect.fill == to_color32(palette.accent))
                });
                output.drop_without_applying_deltas();
                highlighted
            };
            let key = |key, modifiers| egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers,
            };
            for _ in 0..OPEN_ATTEMPTS {
                plugin.dialog = Some(FileDialog::Delete {
                    targets: vec![(path.to_owned(), false)],
                    focus_confirmation: true,
                });
                frame(&mut plugin, &mut access, Vec::new());
                assert!(frame(&mut plugin, &mut access, Vec::new()));
                let focused = ctx.memory(|memory| memory.focused()).expect("default focus");
                assert!(access.removed.is_empty());
                frame(
                    &mut plugin,
                    &mut access,
                    vec![key(
                        action,
                        if action == egui::Key::Tab {
                            egui::Modifiers::SHIFT
                        } else {
                            egui::Modifiers::NONE
                        },
                    )],
                );
                if action == egui::Key::Tab {
                    frame(&mut plugin, &mut access, Vec::new());
                    assert_ne!(ctx.memory(|memory| memory.focused()), Some(focused));
                    frame(
                        &mut plugin,
                        &mut access,
                        vec![key(egui::Key::Enter, egui::Modifiers::NONE)],
                    );
                }
                assert!(plugin.dialog.is_none(), "{action:?} should close the dialog");
                if action == egui::Key::Enter {
                    assert_eq!(access.removed, [(path.to_owned(), false)]);
                    access.removed.clear();
                } else {
                    assert!(access.removed.is_empty(), "cancellation must not delete");
                }
                frame(
                    &mut plugin,
                    &mut access,
                    vec![egui::Event::Key {
                        key: egui::Key::Enter,
                        physical_key: None,
                        pressed: false,
                        repeat: false,
                        modifiers: egui::Modifiers::NONE,
                    }],
                );
            }
        }
    }

    #[test]
    fn the_up_row_needs_a_double_click() {
        let mut plugin = Files::default();
        let mut access = FakeAccess {
            listing: Some(listing()),
            ..FakeAccess::default()
        };
        let mut pointer = PointerHarness::new();
        let up = pointer.find(&mut plugin, &mut access, "📁 ..");
        assert_eq!(plugin.path, "/home/dev");

        // A single click on `..` must do nothing at all.
        pointer.click(&mut plugin, &mut access, up);
        assert_eq!(plugin.path, "/home/dev", "one click must not climb");
        assert!(access.refreshed.is_empty());

        // The second click completes the double click and climbs one level.
        pointer.click(&mut plugin, &mut access, up);
        assert_eq!(plugin.path, "/home", "a double click goes up");
        assert!(access.refreshed.contains(&"/home".to_owned()));
        assert!(plugin.selected.is_empty());
        assert!(plugin.viewer.is_none(), "and it must not open a row");
    }

    #[test]
    fn a_folder_needs_a_double_click() {
        let mut plugin = Files::default();
        let mut access = FakeAccess {
            listing: Some(listing()),
            ..FakeAccess::default()
        };
        let mut pointer = PointerHarness::new();
        let docs = pointer.find(&mut plugin, &mut access, "docs");

        pointer.click(&mut plugin, &mut access, docs);
        assert_eq!(plugin.path, "/home/dev", "a single click only selects");
        assert_eq!(plugin.selected, vec!["/home/dev/docs".to_owned()]);

        // The second click of the pair lands inside the double-click window.
        pointer.click(&mut plugin, &mut access, docs);
        assert_eq!(plugin.path, "/home/dev/docs", "a double click opens");
        assert!(plugin.selected.is_empty(), "opening clears the selection");
    }

    #[test]
    fn a_file_needs_a_double_click_to_open_the_viewer() {
        let mut plugin = Files::default();
        let mut access = FakeAccess {
            listing: Some(listing()),
            contents: [(
                "/home/dev/readme.txt".to_owned(),
                FileContent {
                    data: b"hello".to_vec(),
                    truncated: false,
                },
            )]
            .into_iter()
            .collect(),
            ..FakeAccess::default()
        };
        let mut pointer = PointerHarness::new();
        let file = pointer.find(&mut plugin, &mut access, "readme.txt");
        pointer.click(&mut plugin, &mut access, file);
        assert!(plugin.viewer.is_none(), "a single click must not open it");
        pointer.click(&mut plugin, &mut access, file);
        assert!(plugin.viewer.is_some(), "a double click opens the viewer");
    }

    #[test]
    fn the_upload_browser_sends_the_chosen_files_into_the_folder_on_screen() {
        let mut plugin = Files::default();
        let mut access = FakeAccess {
            listing: Some(listing()),
            ..FakeAccess::default()
        };
        let mut pointer = PointerHarness::new();
        draw(&mut plugin, &mut access);
        plugin.path = "/home/dev/docs".to_owned();
        plugin.draft = plugin.path.clone();

        let dir = std::env::temp_dir().join("wassh-upload-browser");
        std::fs::create_dir_all(dir.join("nested")).unwrap();
        std::fs::write(dir.join("a.txt"), b"a").unwrap();
        std::fs::write(dir.join("b.txt"), b"b").unwrap();

        plugin.open_picker();
        plugin.picker = Some(dir.display().to_string());

        // A single click chooses a file; two files can be chosen at once.
        let a = pointer.find(&mut plugin, &mut access, "📄 a.txt");
        pointer.click(&mut plugin, &mut access, a);
        let b = pointer.find(&mut plugin, &mut access, "📄 b.txt");
        pointer.click(&mut plugin, &mut access, b);
        assert_eq!(
            plugin.picker_selected.len(),
            2,
            "{:?}",
            plugin.picker_selected
        );

        // The footer button sends them into the current folder.
        let upload = pointer.find(&mut plugin, &mut access, "Upload (2)");
        pointer.click(&mut plugin, &mut access, upload);
        assert!(plugin.picker.is_none(), "the browser closes");
        assert_eq!(
            access.upload_batches.last().cloned().unwrap_or_default(),
            [
                (
                    dir.join("a.txt").display().to_string(),
                    "/home/dev/docs/a.txt".to_owned()
                ),
                (
                    dir.join("b.txt").display().to_string(),
                    "/home/dev/docs/b.txt".to_owned()
                ),
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_folder_in_the_upload_browser_is_entered_with_a_double_click() {
        let mut plugin = Files::default();
        let mut access = FakeAccess::default();
        let mut pointer = PointerHarness::new();
        let dir = std::env::temp_dir().join("wassh-upload-nested");
        std::fs::create_dir_all(dir.join("nested")).unwrap();
        std::fs::write(dir.join("nested/inner.txt"), b"x").unwrap();

        plugin.open_picker();
        plugin.picker = Some(dir.display().to_string());
        let nested = pointer.find(&mut plugin, &mut access, "📁 nested");
        pointer.click(&mut plugin, &mut access, nested);
        pointer.click(&mut plugin, &mut access, nested);
        assert_eq!(
            plugin.picker.as_deref(),
            Some(dir.join("nested").display().to_string().as_str())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_connection_state_is_handed_to_the_pane_header() {
        let mut plugin = Files::default();
        let mut access = FakeAccess {
            listing: Some(listing()),
            ..FakeAccess::default()
        };
        // Nothing to show before the first frame has resolved the login dir.
        assert!(plugin.header_status().is_none());
        draw(&mut plugin, &mut access);
        let (text, health) = plugin.header_status().expect("a header line");
        assert_eq!(text, "Connected", "the header carries no path hint");
        assert_eq!(health, HeaderHealth::Ok);
        // The pane itself no longer paints a status row.
        let painted = draw(&mut plugin, &mut access);
        assert!(!painted.iter().any(|text| text.contains("uploads go to")));
    }

    #[test]
    fn parent_paths_climb_to_the_root() {
        assert_eq!(
            parent_path("/home/alice/file"),
            Some("/home/alice".to_owned())
        );
        assert_eq!(parent_path("/home"), Some("/".to_owned()));
        assert_eq!(parent_path("/"), None);
        assert_eq!(parent_path(""), None);
        assert_eq!(parent_path("/home/alice/"), Some("/home".to_owned()));
    }

    #[test]
    fn sizes_read_naturally() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(1024), "1.0 KB");
        assert_eq!(format_size(1536), "1.5 KB");
        assert_eq!(format_size(3 * 1024 * 1024), "3.0 MB");
        // The table drops the fraction once the number is wide.
        assert_eq!(format_entry_size(2048), "2.0 KB");
        assert_eq!(format_entry_size(20 * 1024), "20 KB");
        // Zero reads as a dash, like the reference's `formatBytes`.
        assert_eq!(format_entry_size(0), "—");
    }

    #[test]
    fn remote_paths_join_with_one_separator() {
        assert_eq!(
            join_remote("/home/alice", "report.txt"),
            "/home/alice/report.txt"
        );
        assert_eq!(
            join_remote("/home/alice/", "report.txt"),
            "/home/alice/report.txt"
        );
        assert_eq!(join_remote("", "report.txt"), "/report.txt");
        assert_eq!(join_remote("/", "report.txt"), "/report.txt");
    }

    #[test]
    fn file_names_survive_trailing_separators() {
        assert_eq!(file_name("/home/alice/report.txt"), Some("report.txt"));
        assert_eq!(file_name("/home/alice/"), Some("alice"));
        assert_eq!(file_name("report.txt"), Some("report.txt"));
        assert_eq!(file_name("C:\\Users\\alice\\notes.txt"), Some("notes.txt"));
        assert_eq!(file_name("/"), None);
        assert_eq!(file_name(""), None);
    }

    #[test]
    fn modes_are_octal_and_validated() {
        assert_eq!(octal_mode(0o644), "644");
        assert_eq!(
            octal_mode(0o100_644),
            "644",
            "the file-type bits are dropped"
        );
        assert_eq!(parse_mode("644"), Some(0o644));
        assert_eq!(parse_mode(" 755 "), Some(0o755));
        assert_eq!(parse_mode("0o700"), Some(0o700));
        assert_eq!(parse_mode(""), None);
        assert_eq!(parse_mode("789"), None, "8 and 9 are not octal");
        assert_eq!(parse_mode("0644"), Some(0o644));
        assert_eq!(parse_mode("abc"), None);
    }

    #[test]
    fn names_that_could_escape_the_directory_are_refused() {
        assert!(valid_name("report.txt"));
        assert!(valid_name(" spaced "));
        assert!(!valid_name(""));
        assert!(!valid_name(".."));
        assert!(!valid_name("a/b"));
    }

    #[test]
    fn timestamps_show_the_local_wall_clock() {
        // 1970-01-01T00:00Z, shifted by the machine's zone.
        let epoch = format_timestamp(0);
        assert_eq!(epoch.len(), 16, "{epoch}");
        assert!(epoch.starts_with("1970-01-01"), "{epoch}");
        // Whatever the zone, the value must be a real minute of that day.
        let value = format_timestamp(1_700_000_000);
        assert_eq!(value.len(), 16, "{value}");
        assert!(value.starts_with("2023-11-14") || value.starts_with("2023-11-15"));
    }

    #[test]
    fn icons_say_what_a_row_is() {
        let mut file = entry("a.txt", false, 1, 0o644, 0);
        assert_eq!(type_icon(&file), "📄");
        file.is_link = true;
        assert_eq!(type_icon(&file), "🔗");
        assert_eq!(type_icon(&entry("docs", true, 0, 0o755, 0)), "📁");
    }

    #[test]
    fn local_paths_join_and_list() {
        assert_eq!(join_local("/home/dev", "a.txt"), "/home/dev/a.txt");
        assert_eq!(join_local("/home/dev/", "a.txt"), "/home/dev/a.txt");

        let dir = std::env::temp_dir().join("wassh-local-listing");
        std::fs::create_dir_all(dir.join("nested")).expect("temp dir");
        std::fs::write(dir.join("b.txt"), b"x").expect("write");
        std::fs::write(dir.join(".hidden"), b"x").expect("write");
        let entries = local_entries(&dir.to_string_lossy());
        let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
        // Folders first, dot-files hidden.
        assert_eq!(names, ["nested", "b.txt"]);
        assert!(entries[0].is_dir);
        assert!(!entries[1].is_dir);
    }

    #[test]
    fn zip_asks_where_the_archive_should_be_saved() {
        let mut plugin = Files::default();
        let mut access = FakeAccess {
            listing: Some(listing()),
            ..FakeAccess::default()
        };
        draw(&mut plugin, &mut access);
        plugin.begin_zip(vec![plugin.path.clone()], plugin.zip_root(), false);
        // Nothing is written until the dialog is confirmed.
        assert!(access.zips.is_empty(), "no archive before a destination");
        let request = plugin.save.clone().expect("a save dialog");
        assert_eq!(request.kind, SaveKind::Archive);
        assert_eq!(request.name, "dev.zip");

        plugin.save.as_mut().unwrap().dir = "/tmp".to_owned();
        plugin.confirm_save(&mut access);
        let (items, archive) = plugin.pending_zip.clone().expect("an archive path");
        assert_eq!(archive, "/tmp/dev.zip");
        draw(&mut plugin, &mut access);
        assert_eq!(access.zips.len(), 1);
        assert_eq!(access.zips[0].0, items);
        assert_eq!(access.zips[0].1, archive);
    }

    #[test]
    fn a_zip_is_named_after_the_folder_it_covers() {
        let mut plugin = Files::default();
        let mut access = FakeAccess {
            listing: Some(listing()),
            ..FakeAccess::default()
        };
        draw(&mut plugin, &mut access);
        // Nothing selected: the folder on screen.
        assert_eq!(plugin.zip_root(), "dev");
        // One folder selected: that folder's own name.
        plugin.selected = vec!["/home/dev/docs".to_owned()];
        assert_eq!(plugin.zip_root(), "docs");
        // One file selected: the file's name.
        plugin.selected = vec!["/home/dev/readme.txt".to_owned()];
        assert_eq!(plugin.zip_root(), "readme.txt");
    }

    #[test]
    fn a_zip_of_several_items_is_named_after_the_folder_and_the_count() {
        let mut plugin = Files::default();
        let mut access = FakeAccess {
            listing: Some(listing()),
            ..FakeAccess::default()
        };
        draw(&mut plugin, &mut access);
        plugin.selected = vec![
            "/home/dev/docs".to_owned(),
            "/home/dev/readme.txt".to_owned(),
            "/home/dev/.hidden".to_owned(),
        ];
        plugin.begin_zip(plugin.selected.clone(), plugin.zip_root(), true);
        // The folder on screen (`dev`) plus how many were picked.
        assert_eq!(plugin.save.as_ref().unwrap().name, "dev-3-files.zip");
        plugin.save.as_mut().unwrap().dir = "/tmp".to_owned();
        plugin.confirm_save(&mut access);
        draw(&mut plugin, &mut access);
        assert_eq!(
            access.zips[0].0,
            [
                "/home/dev/docs",
                "/home/dev/readme.txt",
                "/home/dev/.hidden"
            ]
        );
    }

    #[test]
    fn a_typed_archive_name_gets_its_extension() {
        let mut plugin = Files::default();
        let mut access = FakeAccess::default();
        plugin.begin_zip(vec!["/home/dev".to_owned()], "dev".to_owned(), true);
        let request = plugin.save.as_mut().unwrap();
        request.dir = "/tmp".to_owned();
        request.name = "backup".to_owned();
        plugin.confirm_save(&mut access);
        assert_eq!(
            plugin.pending_zip.clone().expect("an archive path").1,
            "/tmp/backup.zip"
        );
    }

    #[test]
    fn a_folder_zip_packs_its_contents_not_the_folder() {
        // Nothing marked: the archive of `/home/dev` holds `readme.txt` at its root
        // rather than a `dev/` wrapper around everything.
        let mut plugin = Files::default();
        let mut access = FakeAccess {
            listing: Some(listing()),
            ..FakeAccess::default()
        };
        draw(&mut plugin, &mut access);
        assert!(plugin.selected.is_empty());
        let items = plugin.folder_zip_items();
        assert!(
            items.contains(&"/home/dev/readme.txt".to_owned()),
            "{items:?}"
        );
        assert!(
            !items.contains(&plugin.path),
            "the folder itself is in the archive: {items:?}"
        );
        assert_eq!(plugin.zip_root(), "dev");
    }

    #[test]
    fn a_running_transfer_shows_how_far_it_has_got() {
        let mut plugin = Files::default();
        let mut access = FakeAccess {
            listing: Some(listing()),
            ..FakeAccess::default()
        };
        draw(&mut plugin, &mut access);
        // The list only draws rows while a transfer is in flight.
        access.transferring = true;
        access.rows = vec![TransferRow {
            direction: TransferDirection::Download,
            path: "/srv/big.iso".to_owned(),
            done: 1024,
            total: Some(2048),
            progress_text: None,
            state: TransferState::Running,
        }];
        let painted = draw(&mut plugin, &mut access);
        assert!(
            painted.iter().any(|text| text == "1.0 KB / 2.0 KB"),
            "the amount is not shown: {painted:?}"
        );
        assert!(
            painted.iter().any(|text| text == "/srv/big.iso"),
            "{painted:?}"
        );
    }

    #[test]
    fn every_running_transfer_can_be_stopped_from_its_row() {
        for direction in [
            TransferDirection::Upload,
            TransferDirection::Download,
            TransferDirection::Zip,
            TransferDirection::Copy,
        ] {
            let mut plugin = Files::default();
            let mut access = FakeAccess {
                listing: Some(listing()),
                transferring: true,
                rows: vec![TransferRow {
                    direction,
                    path: "/srv/big.iso".to_owned(),
                    state: TransferState::Running,
                    ..TransferRow::default()
                }],
                ..FakeAccess::default()
            };
            let mut pointer = PointerHarness::new();
            let shapes = draw_shapes(&mut plugin, &mut access);
            let track_right = shapes
                .into_iter()
                .filter_map(|shape| match shape {
                    egui::Shape::Rect(rect)
                        if (rect.rect.height() - TRANSFER_TRACK_HEIGHT).abs() < 1.0 =>
                    {
                        Some(rect.rect.right())
                    }
                    _ => None,
                })
                .max_by(f32::total_cmp)
                .expect("transfer track");

            let stop = pointer.find(&mut plugin, &mut access, "Stop");
            pointer.click(
                &mut plugin,
                &mut access,
                egui::pos2(track_right - TRANSFER_STOP_TEST_CLICK_INSET, stop.y),
            );

            assert_eq!(
                access.stop_count,
                1,
                "{direction:?} row ignored Stop at track right={track_right}, label={stop:?}"
            );
        }
    }

    #[test]
    fn a_transfer_row_keeps_its_text_on_one_line() {
        let mut plugin = Files::default();
        let mut access = FakeAccess {
            listing: Some(listing()),
            transferring: true,
            rows: vec![TransferRow {
                direction: TransferDirection::Zip,
                path: "Packing readme.txt".to_owned(),
                done: 512,
                total: None,
                progress_text: None,
                state: TransferState::Running,
            }],
            ..FakeAccess::default()
        };
        let expected = ["Packing readme.txt", "512 B"];
        let mut tops = Vec::new();
        for shape in draw_shapes(&mut plugin, &mut access) {
            let egui::Shape::Text(text) = shape else {
                continue;
            };
            let painted = text.galley.text().to_owned();
            if expected.contains(&painted.as_str()) {
                // The same labels are painted elsewhere; the row is the last of each.
                tops.retain(|(other, _)| other != &painted);
                tops.push((painted, text.pos.y));
            }
        }
        assert_eq!(tops.len(), 2, "the row is not painted: {tops:?}");
        let (_, first) = tops[0];
        for (text, top) in &tops {
            assert!(
                (top - first).abs() < 1.0,
                "{text} is off the row's baseline: {tops:?}"
            );
        }
    }

    #[test]
    fn a_job_of_unknown_length_still_shows_a_moving_bar() {
        let mut plugin = Files::default();
        let mut access = FakeAccess {
            listing: Some(listing()),
            transferring: true,
            rows: vec![TransferRow {
                direction: TransferDirection::Zip,
                path: "Packing readme.txt".to_owned(),
                done: 512,
                total: None,
                progress_text: None,
                state: TransferState::Running,
            }],
            ..FakeAccess::default()
        };
        let accent = to_color32(Palette::dark().accent);
        let mut track = None;
        let mut sweep = None;
        for shape in draw_shapes(&mut plugin, &mut access) {
            let egui::Shape::Rect(rect) = shape else {
                continue;
            };
            if (rect.rect.height() - TRANSFER_TRACK_HEIGHT).abs() > 1.0 {
                continue;
            }
            if rect.fill == accent {
                sweep = Some(rect.rect);
            } else {
                track = Some(rect.rect);
            }
        }
        let sweep = sweep.expect("no bar is drawn for a job whose size is not known yet");
        let track = track.expect("no track is drawn");
        assert!(
            (sweep.width() - track.width() * INDETERMINATE_FILL).abs() < 1.0,
            "the sweep does not cover its share of the track: {sweep:?} in {track:?}"
        );
    }

    #[test]
    fn zip_archives_list_their_entries() {
        // A tiny store-only archive: one directory, two files.
        let mut writer = ZipForTest::default();
        writer.add("docs/", b"");
        writer.add("docs/a.txt", b"hello");
        writer.add("b.bin", &[0u8, 1, 2, 3]);
        let entries = zip_entries(&writer.finish()).expect("a readable archive");
        let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, ["docs/", "docs/a.txt", "b.bin"]);
        assert!(entries[0].is_dir);
        assert_eq!(entries[1].size, 5);
        assert_eq!(entries[2].size, 4);
        assert!(zip_entries(b"not an archive").is_none());
        assert!(is_zip("photos.ZIP"));
        assert!(!is_zip("notes.txt"));
    }

    /// Minimal store-only ZIP writer, so the reader is tested against a real
    /// central directory rather than a hand-written blob.
    #[derive(Default)]
    struct ZipForTest {
        entries: Vec<(String, Vec<u8>)>,
    }

    impl ZipForTest {
        fn add(&mut self, name: &str, data: &[u8]) {
            self.entries.push((name.to_owned(), data.to_vec()));
        }

        fn finish(self) -> Vec<u8> {
            let mut out = Vec::new();
            let mut directory = Vec::new();
            for (name, data) in &self.entries {
                let offset = out.len() as u32;
                let crc = crc_of(data);
                out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
                out.extend_from_slice(&20u16.to_le_bytes());
                out.extend_from_slice(&0u16.to_le_bytes());
                out.extend_from_slice(&0u16.to_le_bytes());
                out.extend_from_slice(&0u16.to_le_bytes());
                out.extend_from_slice(&0u16.to_le_bytes());
                out.extend_from_slice(&crc.to_le_bytes());
                out.extend_from_slice(&(data.len() as u32).to_le_bytes());
                out.extend_from_slice(&(data.len() as u32).to_le_bytes());
                out.extend_from_slice(&(name.len() as u16).to_le_bytes());
                out.extend_from_slice(&0u16.to_le_bytes());
                out.extend_from_slice(name.as_bytes());
                out.extend_from_slice(data);

                directory.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
                directory.extend_from_slice(&20u16.to_le_bytes());
                directory.extend_from_slice(&20u16.to_le_bytes());
                directory.extend_from_slice(&0u16.to_le_bytes());
                directory.extend_from_slice(&0u16.to_le_bytes());
                directory.extend_from_slice(&0u16.to_le_bytes());
                directory.extend_from_slice(&0u16.to_le_bytes());
                directory.extend_from_slice(&crc.to_le_bytes());
                directory.extend_from_slice(&(data.len() as u32).to_le_bytes());
                directory.extend_from_slice(&(data.len() as u32).to_le_bytes());
                directory.extend_from_slice(&(name.len() as u16).to_le_bytes());
                directory.extend_from_slice(&0u16.to_le_bytes());
                directory.extend_from_slice(&0u16.to_le_bytes());
                directory.extend_from_slice(&0u16.to_le_bytes());
                directory.extend_from_slice(&0u16.to_le_bytes());
                directory.extend_from_slice(&0u32.to_le_bytes());
                directory.extend_from_slice(&offset.to_le_bytes());
                directory.extend_from_slice(name.as_bytes());
            }
            let start = out.len() as u32;
            out.extend_from_slice(&directory);
            out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&(self.entries.len() as u16).to_le_bytes());
            out.extend_from_slice(&(self.entries.len() as u16).to_le_bytes());
            out.extend_from_slice(&(directory.len() as u32).to_le_bytes());
            out.extend_from_slice(&start.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out
        }
    }

    fn crc_of(data: &[u8]) -> u32 {
        let mut crc = 0xffff_ffffu32;
        for byte in data {
            crc ^= u32::from(*byte);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xedb8_8320 & mask);
            }
        }
        !crc
    }

    #[test]
    fn the_transfer_list_shows_each_item_and_offers_a_resume() {
        let mut plugin = Files::default();
        let mut access = FakeAccess {
            listing: Some(listing()),
            rows: vec![
                TransferRow {
                    direction: TransferDirection::Upload,
                    path: "/srv/a.txt".to_owned(),
                    done: 2048,
                    total: Some(2048),
                    progress_text: None,
                    state: TransferState::Done,
                },
                TransferRow {
                    direction: TransferDirection::Upload,
                    path: "/srv/b.txt".to_owned(),
                    done: 512,
                    total: Some(4096),
                    progress_text: None,
                    state: TransferState::Running,
                },
                TransferRow {
                    direction: TransferDirection::Download,
                    path: "/srv/c.txt".to_owned(),
                    done: 0,
                    total: None,
                    progress_text: None,
                    state: TransferState::Failed,
                },
            ],
            ..FakeAccess::default()
        };
        let painted = draw(&mut plugin, &mut access);
        let has = |needle: &str| painted.iter().any(|text| text.contains(needle));
        // Direction, remote path and amount, like the reference's list.
        assert!(painted.iter().any(|text| text == "⬆ Upload"), "{painted:?}");
        assert!(
            painted.iter().any(|text| text == "⬇ Download"),
            "{painted:?}"
        );
        assert!(
            painted.iter().any(|text| text == "/srv/a.txt"),
            "{painted:?}"
        );
        assert!(has("512 B / 4.0 KB"), "{painted:?}");
        assert!(has("failed"), "{painted:?}");
        assert!(painted.iter().any(|text| text == "Retry"), "{painted:?}");
    }

    #[test]
    fn a_transfer_row_reports_its_completion() {
        let mut row = TransferRow {
            done: 512,
            total: Some(2048),
            ..TransferRow::default()
        };
        assert_eq!(row.fraction(), Some(0.25));
        row.total = None;
        assert_eq!(row.fraction(), None);
        row.total = Some(0);
        assert_eq!(row.fraction(), None);
    }

    #[test]
    fn hex_dumps_look_like_hexdump_c() {
        let dump = hex_dump(b"hello world");
        assert!(
            dump.starts_with("00000000  68 65 6c 6c 6f 20 77 6f  72 6c 64  "),
            "{dump}"
        );
        assert!(dump.contains("|hello world|"), "{dump}");
        // Non-printing bytes become dots in the character column.
        assert!(hex_dump(&[0x00, 0x41]).contains("|.A|"));
        assert!(hex_dump(b"").is_empty());
    }

    #[test]
    fn binary_files_are_told_apart_from_text() {
        assert!(!looks_binary(b"plain log line\n"));
        assert!(!looks_binary(b"tab\there\r\nform \x0c feed\n"));
        assert!(looks_binary(b"\x00\x01\x02"));
        // The reference's sniff: one escape byte is enough to call it binary.
        assert!(looks_binary(b"line\x1b[0m done\n"));
        assert!(looks_binary(b"bell\x07\n"));
        assert_eq!(viewer_text(b"hello\r\n"), "hello");
        // Not UTF-8: fall back to byte-per-char instead of losing characters.
        assert_eq!(viewer_text(&[0xE9, b'u']), "éu");
    }

    #[test]
    fn image_previews_recognize_all_supported_extensions() {
        for name in [
            "photo.jpg",
            "photo.jpeg",
            "photo.png",
            "photo.jxl",
            "photo.bmp",
            "photo.gif",
            "photo.webp",
            "photo.avif",
            "photo.AVIF",
        ] {
            assert!(is_image_file(name), "{name}");
        }
        assert!(!is_image_file("photo.svg"));
        assert!(!is_image_file("photo.png.txt"));
    }

    #[test]
    fn pdf_previews_recognize_extensions_and_render_pages() {
        assert!(is_pdf_file("document.pdf"));
        assert!(is_pdf_file("document.PDF"));
        assert!(!is_pdf_file("document.pdf.txt"));

        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>",
            "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>",
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 32 32] /Resources << >> >>",
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 16 32] /Resources << >> >>",
        ];
        let mut pdf = String::from("%PDF-1.4\n");
        let mut offsets = Vec::new();
        for (index, object) in objects.iter().enumerate() {
            offsets.push(pdf.len());
            pdf.push_str(&format!("{} 0 obj\n{object}\nendobj\n", index + 1));
        }
        let xref_offset = pdf.len();
        pdf.push_str(&format!(
            "xref\n0 {}\n0000000000 65535 f \n",
            objects.len() + 1
        ));
        for offset in offsets {
            pdf.push_str(&format!("{offset:010} 00000 n \n"));
        }
        pdf.push_str(&format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n",
            objects.len() + 1
        ));

        let rendered = decode_pdf_page(pdf.as_bytes(), 0).expect("render first page");
        assert_eq!(rendered.page_count, 2);
        assert_eq!((rendered.image.width, rendered.image.height), (32, 32));
        assert_eq!(
            &rendered.image.rgba[..4],
            &[255, 255, 255, 255],
            "PDF pages render against an opaque white background"
        );
        let next_page = decode_pdf_page(pdf.as_bytes(), 1).expect("render second page");
        assert_eq!((next_page.image.width, next_page.image.height), (16, 32));
        assert!(decode_pdf_page(b"not a PDF", 0).is_err());
        assert!(decode_pdf_page(pdf.as_bytes(), 2).is_err());
    }

    #[test]
    fn image_previews_decode_png_and_reject_corrupt_data() {
        let image = image::RgbaImage::from_pixel(2, 1, image::Rgba([20, 40, 60, 255]));
        let mut encoded = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image)
            .write_to(&mut encoded, image::ImageFormat::Png)
            .expect("encode PNG");

        let decoded = decode_image_preview("preview.png", encoded.get_ref()).expect("decode PNG");
        assert_eq!((decoded.width, decoded.height), (2, 1));
        assert_eq!(decoded.rgba, [20, 40, 60, 255, 20, 40, 60, 255]);
        assert!(decode_image_preview("broken.png", b"not an image").is_err());
        assert!(validate_image_dimensions(8_193, 8_193).is_err());
    }

    #[test]
    fn image_preview_keeps_the_source_resolution() {
        let image = image::RgbaImage::from_pixel(1_800, 1_200, image::Rgba([20, 40, 60, 255]));
        let mut encoded = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image)
            .write_to(&mut encoded, image::ImageFormat::Png)
            .expect("encode PNG");

        let decoded =
            decode_image_preview("large.png", encoded.get_ref()).expect("decode full image");
        assert_eq!((decoded.width, decoded.height), (1_800, 1_200));
    }

    #[test]
    fn image_size_fits_bounds_without_upscaling() {
        assert_eq!(
            fit_image_size(egui::vec2(800.0, 400.0), egui::vec2(300.0, 300.0)),
            egui::vec2(300.0, 150.0)
        );
        assert_eq!(
            fit_image_size(egui::vec2(100.0, 50.0), egui::vec2(300.0, 300.0)),
            egui::vec2(100.0, 50.0)
        );
    }

    #[test]
    fn space_moves_to_the_next_viewable_image_and_wraps() {
        let images = SftpListing {
            path: "/home/dev".to_owned(),
            entries: vec![
                entry("a.png", false, 1, 0o644, 1),
                entry("b.txt", false, 1, 0o644, 1),
                entry("c.webp", false, 1, 0o644, 1),
                entry("d.jpg", false, 1, 0o644, 1),
            ],
        };
        let mut plugin = Files::default();
        let mut access = FakeAccess {
            listing: Some(images),
            ..FakeAccess::default()
        };
        plugin.viewer = Some(Viewer {
            name: "a.png".to_owned(),
            path: "/home/dev/a.png".to_owned(),
            total: Some(1),
            mode: Some(ViewerMode::Image),
        });
        let mut pointer = PointerHarness::new();
        let press_space = || {
            vec![egui::Event::Key {
                key: egui::Key::Space,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Default::default(),
            }]
        };

        pointer.frame(&mut plugin, &mut access, Vec::new());
        pointer.frame(&mut plugin, &mut access, press_space());
        assert_eq!(
            plugin.viewer.as_ref().map(|viewer| viewer.path.as_str()),
            Some("/home/dev/c.webp")
        );

        plugin.viewer = Some(Viewer {
            name: "d.jpg".to_owned(),
            path: "/home/dev/d.jpg".to_owned(),
            total: Some(1),
            mode: Some(ViewerMode::Image),
        });
        pointer.frame(&mut plugin, &mut access, press_space());
        assert_eq!(
            plugin.viewer.as_ref().map(|viewer| viewer.path.as_str()),
            Some("/home/dev/a.png")
        );
    }

    #[test]
    fn backspace_moves_to_the_previous_viewable_image_and_wraps() {
        let images = SftpListing {
            path: "/home/dev".to_owned(),
            entries: vec![
                entry("a.png", false, 1, 0o644, 1),
                entry("b.txt", false, 1, 0o644, 1),
                entry("c.webp", false, 1, 0o644, 1),
                entry("d.jpg", false, 1, 0o644, 1),
            ],
        };
        let mut plugin = Files::default();
        let mut access = FakeAccess {
            listing: Some(images),
            ..FakeAccess::default()
        };
        plugin.viewer = Some(Viewer {
            name: "c.webp".to_owned(),
            path: "/home/dev/c.webp".to_owned(),
            total: Some(1),
            mode: Some(ViewerMode::Image),
        });
        let mut pointer = PointerHarness::new();
        let press_backspace = || {
            vec![egui::Event::Key {
                key: egui::Key::Backspace,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Default::default(),
            }]
        };

        pointer.frame(&mut plugin, &mut access, Vec::new());
        pointer.frame(&mut plugin, &mut access, press_backspace());
        assert_eq!(
            plugin.viewer.as_ref().map(|viewer| viewer.path.as_str()),
            Some("/home/dev/a.png")
        );

        plugin.image_fullscreen = true;
        pointer.frame(&mut plugin, &mut access, press_backspace());
        assert_eq!(
            plugin.viewer.as_ref().map(|viewer| viewer.path.as_str()),
            Some("/home/dev/d.jpg")
        );
    }

    #[test]
    fn escape_closes_the_image_preview() {
        let mut plugin = Files::default();
        let mut access = FakeAccess {
            listing: Some(listing()),
            ..FakeAccess::default()
        };
        plugin.viewer = Some(Viewer {
            name: "photo.png".to_owned(),
            path: "/home/dev/photo.png".to_owned(),
            total: None,
            mode: Some(ViewerMode::Image),
        });
        let mut pointer = PointerHarness::new();
        pointer.frame(&mut plugin, &mut access, Vec::new());
        pointer.frame(
            &mut plugin,
            &mut access,
            vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Default::default(),
            }],
        );
        assert!(plugin.viewer.is_none());
        assert!(plugin.image_preview.is_none());
    }

    #[test]
    fn the_delete_key_in_the_image_viewer_asks_before_removing_the_file() {
        let mut plugin = Files::default();
        let mut access = FakeAccess {
            listing: Some(image_listing()),
            ..FakeAccess::default()
        };
        plugin.viewer = Some(image_viewer("a.png"));
        let mut pointer = PointerHarness::new();

        pointer.frame(&mut plugin, &mut access, Vec::new());
        pointer.frame(&mut plugin, &mut access, key_event(egui::Key::Delete));
        match plugin.dialog.clone() {
            Some(FileDialog::Delete { targets, .. }) => {
                assert_eq!(targets, [("/home/dev/a.png".to_owned(), false)]);
            }
            other => panic!("expected the delete dialog, got {other:?}"),
        }
        assert!(access.removed.is_empty(), "nothing is removed yet");

        // Escape cancels the dialog and leaves the viewer showing the file.
        pointer.frame(&mut plugin, &mut access, key_event(egui::Key::Escape));
        assert!(plugin.dialog.is_none());
        assert_eq!(
            plugin.viewer.as_ref().map(|viewer| viewer.path.as_str()),
            Some("/home/dev/a.png")
        );
    }

    #[test]
    fn confirming_deletion_from_the_image_viewer_opens_the_next_image() {
        let mut plugin = Files::default();
        let mut access = FakeAccess {
            listing: Some(image_listing()),
            ..FakeAccess::default()
        };
        plugin.viewer = Some(image_viewer("a.png"));
        let mut pointer = PointerHarness::new();

        pointer.frame(&mut plugin, &mut access, Vec::new());
        pointer.frame(&mut plugin, &mut access, key_event(egui::Key::Delete));
        pointer.frame(&mut plugin, &mut access, key_event(egui::Key::Enter));
        assert_eq!(access.removed, [("/home/dev/a.png".to_owned(), false)]);
        assert_eq!(
            plugin.viewer.as_ref().map(|viewer| viewer.path.as_str()),
            Some("/home/dev/c.webp")
        );
    }

    #[test]
    fn the_delete_key_asks_before_removing_the_fullscreen_image() {
        let mut plugin = Files::default();
        let mut access = FakeAccess {
            listing: Some(image_listing()),
            ..FakeAccess::default()
        };
        plugin.viewer = Some(image_viewer("c.webp"));
        plugin.image_fullscreen = true;
        let mut pointer = PointerHarness::new();

        pointer.frame(&mut plugin, &mut access, Vec::new());
        pointer.frame(&mut plugin, &mut access, key_event(egui::Key::Delete));
        match plugin.dialog.clone() {
            Some(FileDialog::Delete { targets, .. }) => {
                assert_eq!(targets, [("/home/dev/c.webp".to_owned(), false)]);
            }
            other => panic!("expected the delete dialog, got {other:?}"),
        }
        assert!(plugin.image_fullscreen, "the dialog closes over the image");

        pointer.frame(&mut plugin, &mut access, key_event(egui::Key::Enter));
        assert_eq!(access.removed, [("/home/dev/c.webp".to_owned(), false)]);
        assert_eq!(
            plugin.viewer.as_ref().map(|viewer| viewer.path.as_str()),
            Some("/home/dev/d.jpg")
        );
        assert!(!plugin.image_fullscreen);
    }

    #[test]
    fn enter_toggles_fullscreen_and_escape_closes_it() {
        let mut plugin = Files::default();
        let mut access = FakeAccess {
            listing: Some(listing()),
            ..FakeAccess::default()
        };
        plugin.viewer = Some(Viewer {
            name: "photo.png".to_owned(),
            path: "/home/dev/photo.png".to_owned(),
            total: None,
            mode: Some(ViewerMode::Image),
        });
        let mut pointer = PointerHarness::new();
        pointer.frame(
            &mut plugin,
            &mut access,
            vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Default::default(),
            }],
        );
        assert!(plugin.image_fullscreen);

        pointer.frame(
            &mut plugin,
            &mut access,
            vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Default::default(),
            }],
        );
        assert!(!plugin.image_fullscreen);
        assert!(plugin.viewer.is_some());

        pointer.frame(
            &mut plugin,
            &mut access,
            vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Default::default(),
            }],
        );
        assert!(plugin.image_fullscreen);
        pointer.frame(
            &mut plugin,
            &mut access,
            vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Default::default(),
            }],
        );
        assert!(plugin.viewer.is_none());
        assert!(!plugin.image_fullscreen);
    }

    #[test]
    fn pasting_copies_into_the_directory_on_screen() {
        let mut plugin = Files::default();
        let mut access = FakeAccess {
            listing: Some(listing()),
            ..FakeAccess::default()
        };
        draw(&mut plugin, &mut access);

        plugin.clipboard = vec!["/srv/report.txt".to_owned()];
        plugin.paste(&mut access);
        assert_eq!(
            access.copies,
            [(
                vec![(
                    "/srv/report.txt".to_owned(),
                    "/home/dev/report.txt".to_owned()
                )],
                false
            )]
        );
        // A copy leaves the clipboard alone.
        assert_eq!(plugin.clipboard.len(), 1);
    }

    #[test]
    fn cutting_moves_and_empties_the_clipboard() {
        let mut plugin = Files::default();
        let mut access = FakeAccess {
            listing: Some(listing()),
            ..FakeAccess::default()
        };
        draw(&mut plugin, &mut access);

        plugin.clipboard = vec!["/srv/report.txt".to_owned()];
        plugin.clipboard_cut = true;
        plugin.paste(&mut access);
        assert_eq!(
            access.copies,
            [(
                vec![(
                    "/srv/report.txt".to_owned(),
                    "/home/dev/report.txt".to_owned()
                )],
                true
            )]
        );
        assert!(plugin.clipboard.is_empty());
        assert!(!plugin.clipboard_cut);
    }

    #[test]
    fn preview_geometry_is_stable_while_loading_and_rendering() {
        const SCREEN_SIZE: egui::Vec2 = egui::Vec2::new(1200.0, 1000.0);
        const TOLERANCE: f32 = 2.0;
        let ctx = egui::Context::default();
        let palette = Palette::dark();
        let path = "/home/dev/document.pdf";
        let mut plugin = Files::default();
        let mut access = FakeAccess::default();
        plugin.viewer = Some(Viewer {
            path: path.to_owned(),
            name: "document.pdf".to_owned(),
            ..Default::default()
        });
        let frame = |plugin: &mut Files, access: &mut FakeAccess| {
            let mut id = None;
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, SCREEN_SIZE)),
                ..Default::default()
            };
            let output = ctx.run_ui(input, |ui| {
                id = Some(egui::Id::unique("wassh-modal").with(ui.scope_id().with("files-viewer")));
                plugin.show_viewer(ui, &palette, access);
            });
            output.drop_without_applying_deltas();
            ctx.memory(|memory| memory.area_rect(id.expect("window id")))
                .expect("preview window")
        };
        let initial = frame(&mut plugin, &mut access);
        assert!(
            initial.width() >= VIEWER_DEFAULT_WIDTH - TOLERANCE,
            "{initial:?}"
        );
        assert!(
            initial.height() >= VIEWER_DEFAULT_HEIGHT - TOLERANCE,
            "{initial:?}"
        );
        let (sender, receiver) = std::sync::mpsc::channel();
        access
            .contents
            .insert(path.to_owned(), FileContent::default());
        plugin.pdf_preview = Some(PdfPreview::Loading {
            path: path.to_owned(),
            page: 0,
            page_count: None,
            result: receiver,
        });
        let rendering = frame(&mut plugin, &mut access);
        assert!(
            sender
                .send(Ok(RenderedPdfPage {
                    page_count: 1,
                    image: DecodedImage {
                        width: 1,
                        height: 1,
                        rgba: vec![255, 255, 255, 255],
                    },
                }))
                .is_ok(),
            "renderer result"
        );
        let ready = frame(&mut plugin, &mut access);
        assert!(matches!(plugin.pdf_preview, Some(PdfPreview::Ready { .. })));
        for rect in [rendering, ready] {
            assert!(
                (rect.min - initial.min).length() <= TOLERANCE,
                "{initial:?} -> {rect:?}"
            );
            assert!(
                (rect.size() - initial.size()).length() <= TOLERANCE,
                "{initial:?} -> {rect:?}"
            );
        }
    }

    #[test]
    fn image_preview_fits_loaded_images_and_scrolls_when_screen_limited() {
        const SCREEN_SIZE: egui::Vec2 = egui::Vec2::new(1200.0, 1000.0);
        const IMAGE_SIZES: [[usize; 2]; 4] = [[400, 360], [900, 700], [1600, 1200], [400, 360]];
        const SETTLE_FRAMES: usize = 4;
        const TOLERANCE: f32 = 2.0;
        const SCROLL_DELTA: f32 = -100.0;
        const MANUAL_SIZE: egui::Vec2 = egui::Vec2::new(600.0, 500.0);
        let ctx = egui::Context::default();
        let palette = Palette::dark();
        let path = "/home/dev/picture.png";
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, SCREEN_SIZE);
        let mut plugin = Files::default();
        let mut access = FakeAccess::default();
        plugin.viewer = Some(Viewer {
            path: path.to_owned(),
            name: "picture.png".to_owned(),
            ..Default::default()
        });
        let frame = |plugin: &mut Files, access: &mut FakeAccess, events| {
            let mut id = None;
            let output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ui| {
                    id = Some(egui::Id::unique("wassh-modal").with(ui.scope_id().with("files-viewer")));
                    plugin.show_viewer(ui, &palette, access);
                },
            );
            let image = output.shapes.iter().find_map(|clipped| {
                let egui::Shape::Rect(rect) = &clipped.shape else {
                    return None;
                };
                let Some(ImagePreview::Ready { texture, .. }) = &plugin.image_preview else {
                    return None;
                };
                (rect.brush.as_ref()?.fill_texture_id == texture.id())
                    .then_some((rect.rect, clipped.clip_rect))
            });
            output.drop_without_applying_deltas();
            let window = ctx
                .memory(|memory| memory.area_rect(id.expect("window id")))
                .expect("preview window");
            (window, image)
        };
        let (loading, _) = frame(&mut plugin, &mut access, Vec::new());
        assert!(
            loading.width() >= VIEWER_DEFAULT_WIDTH - TOLERANCE,
            "{loading:?}"
        );
        assert!(
            loading.height() >= VIEWER_DEFAULT_HEIGHT - TOLERANCE,
            "{loading:?}"
        );
        access
            .contents
            .insert(path.to_owned(), FileContent::default());
        for size in IMAGE_SIZES {
            let texture = ctx.load_texture(
                "test-preview",
                egui::ColorImage::filled(size, egui::Color32::WHITE),
                egui::TextureOptions::LINEAR,
            );
            plugin.image_preview = Some(ImagePreview::Ready {
                path: path.to_owned(),
                texture,
            });
            for _ in 0..SETTLE_FRAMES {
                frame(&mut plugin, &mut access, Vec::new());
            }
            let (window, image) = frame(&mut plugin, &mut access, Vec::new());
            let (image, clip) = image.expect("image shape");
            let natural_size = egui::vec2(size[0] as f32, size[1] as f32);
            assert!(
                (image.size() - natural_size).length() <= TOLERANCE,
                "{image:?}"
            );
            assert!(screen.expand(TOLERANCE).contains_rect(window), "{window:?}");
            assert!(
                plugin.viewer_resize.is_none(),
                "fitting should only happen once"
            );
            if natural_size.x < SCREEN_SIZE.x && natural_size.y < SCREEN_SIZE.y {
                assert!(
                    clip.expand(TOLERANCE).contains_rect(image),
                    "{image:?} clipped by {clip:?}"
                );
                if natural_size.x < VIEWER_DEFAULT_WIDTH {
                    assert!(window.width() < VIEWER_DEFAULT_WIDTH, "{window:?}");
                }
            } else {
                assert!(
                    (window.size() - SCREEN_SIZE).length() <= TOLERANCE,
                    "{window:?}"
                );
                assert!(
                    !clip.contains_rect(image),
                    "{image:?} should overflow {clip:?}"
                );
                frame(
                    &mut plugin,
                    &mut access,
                    vec![egui::Event::PointerMoved(clip.center())],
                );
                frame(
                    &mut plugin,
                    &mut access,
                    vec![egui::Event::MouseWheel {
                        unit: egui::MouseWheelUnit::Point,
                        delta: egui::vec2(SCROLL_DELTA, SCROLL_DELTA),
                        phase: egui::TouchPhase::Move,
                        source: egui::MouseWheelSource::Wheel,
                        modifiers: Default::default(),
                    }],
                );
                let (_, scrolled) = frame(&mut plugin, &mut access, Vec::new());
                let (scrolled, _) = scrolled.expect("scrolled image");
                assert!(scrolled.top() < image.top(), "{image:?} -> {scrolled:?}");
            }
            if size == IMAGE_SIZES[1] {
                plugin.viewer_resize = Some(MANUAL_SIZE);
                for _ in 0..SETTLE_FRAMES {
                    frame(&mut plugin, &mut access, Vec::new());
                }
                let (resized, _) = frame(&mut plugin, &mut access, Vec::new());
                assert!(
                    (resized.size() - MANUAL_SIZE).length() <= TOLERANCE,
                    "{resized:?}"
                );
            }
        }
    }

    #[test]
    fn the_viewer_shows_a_text_file() {
        const MIN_TEXT_VIEWPORT_HEIGHT: f32 = 240.0;
        let mut plugin = Files::default();
        let mut access = FakeAccess {
            listing: Some(listing()),
            ..FakeAccess::default()
        };
        access.contents.insert(
            "/home/dev/readme.txt".to_owned(),
            FileContent {
                data: b"hello\nworld\n".to_vec(),
                truncated: false,
            },
        );
        plugin.viewer = Some(Viewer {
            name: "readme.txt".to_owned(),
            path: "/home/dev/readme.txt".to_owned(),
            total: Some(2048),
            mode: None,
        });
        let text: Vec<(String, egui::Pos2)> = draw_shapes(&mut plugin, &mut access)
            .into_iter()
            .filter_map(|shape| match shape {
                egui::Shape::Text(text) => Some((text.galley.text().to_owned(), text.pos)),
                _ => None,
            })
            .collect();
        assert!(
            text.iter().any(|(painted, _)| painted == "hello\nworld"),
            "{text:?}"
        );
        let content_top = text
            .iter()
            .find(|(painted, _)| painted == "hello\nworld")
            .expect("file content")
            .1
            .y;
        let footer_top = text
            .iter()
            .rev()
            .find(|(painted, _)| painted == "Download")
            .expect("viewer footer")
            .1
            .y;
        assert!(
            footer_top - content_top >= MIN_TEXT_VIEWPORT_HEIGHT,
            "the text area is still too short: {content_top} to {footer_top}"
        );
    }

    #[test]
    fn the_viewer_renders_markdown_files() {
        assert!(is_markdown_file("README.MD"));
        assert!(is_markdown_file("notes.markdown"));
        assert!(!is_markdown_file("notes.md.txt"));

        let mut plugin = Files::default();
        let mut access = FakeAccess {
            listing: Some(listing()),
            ..FakeAccess::default()
        };
        access.contents.insert(
            "/home/dev/readme.md".to_owned(),
            FileContent {
                data: b"# Heading\n\nA **bold** note.\n".to_vec(),
                truncated: false,
            },
        );
        plugin.viewer = Some(Viewer {
            name: "readme.md".to_owned(),
            path: "/home/dev/readme.md".to_owned(),
            total: None,
            mode: None,
        });
        let text: Vec<String> = draw_shapes(&mut plugin, &mut access)
            .into_iter()
            .filter_map(|shape| match shape {
                egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
                _ => None,
            })
            .collect();
        let heading_index = text
            .iter()
            .position(|painted| painted == "Heading")
            .expect("rendered heading");
        for mode in ["Plain", "Markdown", "Hex"] {
            assert!(
                text.iter()
                    .position(|painted| painted == mode)
                    .is_some_and(|index| index < heading_index),
                "{mode} control was missing or below the document: {text:?}"
            );
        }
        assert!(text.iter().any(|painted| painted == "Heading"), "{text:?}");
        assert!(
            text.iter().any(|painted| painted == "A bold note."),
            "{text:?}"
        );
        assert!(!text.iter().any(|painted| painted.contains("**")), "{text:?}");
    }

    #[test]
    fn the_viewer_dumps_binary_files() {
        let mut plugin = Files::default();
        let mut access = FakeAccess {
            listing: Some(listing()),
            ..FakeAccess::default()
        };
        access.contents.insert(
            "/home/dev/blob.bin".to_owned(),
            FileContent {
                data: vec![0x00, 0x41, 0x42],
                truncated: true,
            },
        );
        plugin.viewer = Some(Viewer {
            name: "blob.bin".to_owned(),
            path: "/home/dev/blob.bin".to_owned(),
            total: None,
            mode: None,
        });
        let painted = draw(&mut plugin, &mut access);
        assert!(
            painted.iter().any(|text| text.contains("00000000")),
            "{painted:?}"
        );
        assert!(painted.iter().any(|text| text == "Hex"), "{painted:?}");
    }

    #[test]
    fn uploading_lands_in_the_folder_on_screen() {
        let mut plugin = Files::default();
        let mut access = FakeAccess {
            listing: Some(listing()),
            ..FakeAccess::default()
        };
        draw(&mut plugin, &mut access);
        // Walk into a sub-folder, then upload: the file must land there.
        plugin.path = "/home/dev/docs".to_owned();
        plugin.draft = plugin.path.clone();
        plugin.send_uploads(&mut access, vec!["/tmp/notes.txt".to_owned()], 0.0);
        assert_eq!(
            access.upload_batches.last().cloned().unwrap_or_default(),
            [(
                "/tmp/notes.txt".to_owned(),
                "/home/dev/docs/notes.txt".to_owned()
            )]
        );
        // Dropping files behaves the same way.
        let items: Vec<(String, String)> = ["/tmp/a.txt", "/tmp/b.txt"]
            .iter()
            .filter_map(|local| {
                file_name(local).map(|name| (local.to_string(), join_remote(&plugin.path, name)))
            })
            .collect();
        access.upload_many(items);
        assert_eq!(
            access.upload_batches.last().cloned().unwrap_or_default(),
            [
                ("/tmp/a.txt".to_owned(), "/home/dev/docs/a.txt".to_owned()),
                ("/tmp/b.txt".to_owned(), "/home/dev/docs/b.txt".to_owned()),
            ]
        );
    }

    #[test]
    fn uploading_sends_the_local_file_into_the_current_directory() {
        let mut plugin = Files::default();
        let mut access = FakeAccess {
            listing: Some(listing()),
            ..FakeAccess::default()
        };
        draw(&mut plugin, &mut access);
        plugin.send_uploads(&mut access, vec!["/tmp/notes.txt".to_owned()], 0.0);
        assert_eq!(
            access.upload_batches.last().cloned().unwrap_or_default(),
            [(
                "/tmp/notes.txt".to_owned(),
                "/home/dev/notes.txt".to_owned()
            )]
        );
        assert!(plugin.notice.is_some());

        // Without a file there is nothing to send.
        plugin.send_uploads(&mut access, Vec::new(), 0.0);
        assert_eq!(access.upload_batches.len(), 1);
        assert!(access.error.is_some());
    }

    #[test]
    fn a_dropped_folder_is_uploaded_whole() {
        // The pane asks this machine's disk what a dropped path is, so the test needs a
        // real folder.
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let folder = std::env::temp_dir().join(format!("wassh-drop-{nanos}"));
        std::fs::create_dir_all(&folder).expect("folder");
        let local = folder.to_string_lossy().into_owned();

        let mut plugin = Files::default();
        plugin.path = "/home/dev/docs".to_owned();
        let mut access = FakeAccess::default();
        plugin.upload_dropped(&mut access, vec![local.clone()], 0.0);

        assert_eq!(
            access.upload_trees.last().cloned(),
            Some((vec![local], "/home/dev/docs".to_owned())),
            "a folder is sent as a tree into the folder on screen"
        );
        assert!(
            access.upload_batches.is_empty(),
            "a folder is not sent as a file"
        );
        assert_eq!(
            plugin.notice.as_ref().map(|(text, _)| text.as_str()),
            Some("Uploading 1 item")
        );
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn a_dropped_file_keeps_the_file_upload() {
        let mut plugin = Files::default();
        plugin.path = "/home/dev/docs".to_owned();
        let mut access = FakeAccess::default();
        plugin.upload_dropped(
            &mut access,
            vec!["/tmp/not-a-folder-anywhere.txt".to_owned()],
            0.0,
        );
        assert!(access.upload_trees.is_empty());
        assert_eq!(
            access.upload_batches.last().cloned().unwrap_or_default(),
            [(
                "/tmp/not-a-folder-anywhere.txt".to_owned(),
                "/home/dev/docs/not-a-folder-anywhere.txt".to_owned()
            )]
        );
        assert_eq!(
            plugin.notice.as_ref().map(|(text, _)| text.as_str()),
            Some("Uploading 1 item")
        );
    }

    #[test]
    fn columns_give_way_in_priority_order() {
        // Roomy: everyone gets what it asked for, the name takes the slack.
        let wide = column_widths(1000.0, 300.0, &[60.0, 90.0, 130.0]);
        assert_eq!(wide[0], 1000.0 - (60.0 + 90.0 + 130.0) - 3.0 * CELL_GAP);
        assert!(wide[1] > 0.0 && wide[2] > 0.0 && wide[3] > 0.0);

        // Tight: the date goes first, then the permissions, then the size.
        let tight = column_widths(420.0, 300.0, &[60.0, 90.0, 130.0]);
        assert_eq!(tight[3], 0.0, "the date is the first to go");
        assert!(tight[2] > 0.0, "the permissions survive the date");
        assert_eq!(tight[0] + tight[1] + tight[2], 420.0);

        // Tighter: only the name and the size are left.
        let tighter = column_widths(360.0, 280.0, &[60.0, 90.0, 130.0]);
        assert_eq!((tighter[2], tighter[3]), (0.0, 0.0));
        assert!(tighter[1] > 0.0, "the size outlasts the permissions");

        // Too narrow for anything but the name.
        let tiny = column_widths(200.0, 280.0, &[60.0, 90.0, 130.0]);
        assert_eq!((tiny[1], tiny[2], tiny[3]), (0.0, 0.0, 0.0));
        assert_eq!(tiny[0], 200.0, "the name keeps the whole row");
    }

    #[test]
    fn the_name_gets_its_room_before_the_other_columns() {
        // As long as the pane allows once the date has given way.
        let long = "a-long-file-name-that-needs-its-space.txt";
        let mut plugin = Files::default();
        let mut access = FakeAccess {
            listing: Some(SftpListing {
                path: "/home/dev".to_owned(),
                entries: vec![SftpEntry {
                    name: long.to_owned(),
                    path: format!("/home/dev/{long}"),
                    is_dir: false,
                    is_link: false,
                    size: 2 * 1024 * 1024,
                    modified: Some(1_700_000_000),
                    permissions: Some(0o644),
                }],
            }),
            ..FakeAccess::default()
        };
        let mut pointer = PointerHarness::new();
        let texts = pointer.frame(&mut plugin, &mut access, Vec::new());
        let find = |needle: &str| {
            texts
                .iter()
                .find(|(text, _)| text == needle)
                .map(|(_, pos)| *pos)
        };

        // Priority one: the name is painted whole, nothing elided.
        assert!(find(long).is_some(), "the name was cut: {texts:?}");
        // Priority two: the size column is still there.
        assert!(find("Size").is_some(), "{texts:?}");
        let size = find("Size").expect("the size heading");
        assert!(
            size.x > 520.0 * 0.46,
            "the name column ends at {} — it did not get the spare room",
            size.x
        );
    }

    #[test]
    fn a_narrow_pane_still_shows_a_readable_name_column() {
        let mut plugin = Files::default();
        let mut access = FakeAccess {
            listing: Some(listing()),
            ..FakeAccess::default()
        };
        // The narrowest pane the dock allows must not squeeze the name away.
        let mut pointer = PointerHarness::new();
        let texts = pointer.frame_sized(&mut plugin, &mut access, Vec::new(), 300.0);
        let name = texts
            .iter()
            .find(|(text, _)| text.contains("readme"))
            .map(|(_, pos)| *pos)
            .unwrap_or_else(|| panic!("no name painted: {texts:?}"));
        assert!(name.x < 60.0, "the name starts at the left edge");
    }

    #[test]
    fn downloading_asks_once_for_the_whole_selection() {
        let mut plugin = Files::default();
        let mut access = FakeAccess {
            listing: Some(listing()),
            ..FakeAccess::default()
        };
        draw(&mut plugin, &mut access);
        plugin.selected = vec![
            "/home/dev/docs".to_owned(),
            "/home/dev/readme.txt".to_owned(),
        ];
        plugin.begin_download(&mut access);

        // One dialog for the batch, folders included; nothing moves before it.
        assert!(access.trees.is_empty(), "no default download path");
        let request = plugin.save.clone().expect("a save dialog");
        assert_eq!(request.kind, SaveKind::Folder);
        assert_eq!(
            request.items,
            ["/home/dev/docs", "/home/dev/readme.txt"],
            "the whole selection travels"
        );

        plugin.save.as_mut().unwrap().dir = "/tmp".to_owned();
        plugin.confirm_save(&mut access);
        assert_eq!(
            access.trees,
            [(
                vec![
                    "/home/dev/docs".to_owned(),
                    "/home/dev/readme.txt".to_owned()
                ],
                "/tmp".to_owned()
            )]
        );
        assert!(access.downloads.is_empty(), "no dialog per file");
        let (notice, failed) = plugin.notice.clone().expect("a notice");
        assert!(notice.contains("Downloading 2 items"), "{notice}");
        assert!(!failed);
        assert_eq!(plugin.save_dir, "/tmp", "the folder is remembered");
    }

    #[test]
    fn the_save_dialog_paints_the_folder_the_name_and_save() {
        let mut plugin = Files::default();
        let mut access = FakeAccess {
            listing: Some(listing()),
            ..FakeAccess::default()
        };
        let mut pointer = PointerHarness::new();
        plugin.begin_download_one("/home/dev/readme.txt".to_owned());
        plugin.save.as_mut().unwrap().dir = "/tmp".to_owned();

        let texts = pointer.frame(&mut plugin, &mut access, Vec::new());
        let painted: Vec<&str> = texts.iter().map(|(text, _)| text.as_str()).collect();
        assert!(painted.contains(&"Save download"), "{painted:?}");
        assert!(painted.contains(&"Name"), "{painted:?}");
        assert!(
            painted.contains(&"readme.txt"),
            "the name is prefilled: {painted:?}"
        );
        assert!(
            painted.iter().any(|text| text.contains("/tmp")),
            "{painted:?}"
        );
        assert!(painted.contains(&"Save"), "{painted:?}");
        assert!(access.downloads.is_empty());

        // Clicking Save starts the download in the folder on screen.
        let save = pointer.find(&mut plugin, &mut access, "Save");
        pointer.click(&mut plugin, &mut access, save);
        assert_eq!(
            access.downloads,
            [(
                "/home/dev/readme.txt".to_owned(),
                "/tmp/readme.txt".to_owned()
            )]
        );
        assert!(plugin.save.is_none(), "the dialog closes");
    }

    #[test]
    fn cancelling_the_save_dialog_downloads_nothing() {
        let mut plugin = Files::default();
        let mut access = FakeAccess {
            listing: Some(listing()),
            ..FakeAccess::default()
        };
        plugin.selected = vec!["/home/dev/readme.txt".to_owned()];
        plugin.begin_download(&mut access);
        plugin.save = None;
        assert!(
            access.trees.is_empty(),
            "nothing is fetched without a folder"
        );
        assert!(plugin.notice.is_none());
    }

    #[test]
    fn a_single_download_keeps_the_name_the_dialog_was_given() {
        let mut plugin = Files::default();
        let mut access = FakeAccess::default();
        plugin.begin_download_one("/srv/report.bin".to_owned());
        let request = plugin.save.as_mut().expect("a save dialog");
        request.dir = "/tmp".to_owned();
        request.name = "renamed.bin".to_owned();
        plugin.confirm_save(&mut access);
        assert_eq!(
            access.downloads,
            [("/srv/report.bin".to_owned(), "/tmp/renamed.bin".to_owned())]
        );
    }

    #[test]
    fn a_selection_of_files_keeps_their_own_names() {
        let mut plugin = Files::default();
        let mut access = FakeAccess::default();
        plugin.selected = vec!["/srv/a.txt".to_owned(), "/srv/b.txt".to_owned()];
        plugin.begin_download(&mut access);
        plugin.save.as_mut().unwrap().dir = "/tmp".to_owned();
        plugin.confirm_save(&mut access);
        assert_eq!(
            access.trees,
            [(
                vec!["/srv/a.txt".to_owned(), "/srv/b.txt".to_owned()],
                "/tmp".to_owned()
            )]
        );
    }

    #[test]
    fn a_folder_selection_is_downloaded_as_a_folder() {
        let mut plugin = Files::default();
        let mut access = FakeAccess {
            listing: Some(listing()),
            ..FakeAccess::default()
        };
        draw(&mut plugin, &mut access);
        plugin.selected = vec!["/home/dev/docs".to_owned()];
        plugin.begin_download(&mut access);
        let request = plugin.save.clone().expect("a save dialog");
        assert_eq!(request.kind, SaveKind::Folder, "no archive for a folder");
        assert_eq!(request.items, ["/home/dev/docs"]);

        plugin.save.as_mut().unwrap().dir = "/tmp".to_owned();
        plugin.confirm_save(&mut access);
        assert_eq!(
            access.trees,
            [(vec!["/home/dev/docs".to_owned()], "/tmp".to_owned())]
        );
        assert!(access.downloads.is_empty());
    }
}
