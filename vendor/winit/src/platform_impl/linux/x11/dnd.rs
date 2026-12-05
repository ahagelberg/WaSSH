use std::io;
use std::os::raw::*;
use std::path::{Path, PathBuf};
use std::str::Utf8Error;
use std::sync::Arc;

use percent_encoding::percent_decode;
use x11rb::protocol::xproto::{self, ConnectionExt};

use crate::window::WindowId;

use super::atoms::AtomName::None as DndNone;
use super::atoms::*;
use super::{util, CookieResultExt, X11Error, XConnection};

#[derive(Debug, Clone, Copy)]
pub enum DndState {
    Accepted,
    Rejected,
}

#[derive(Debug)]
pub enum DndDataParseError {
    EmptyData,
    InvalidUtf8(#[allow(dead_code)] Utf8Error),
    HostnameSpecified(#[allow(dead_code)] String),
    UnexpectedProtocol(#[allow(dead_code)] String),
    UnresolvablePath(#[allow(dead_code)] io::Error),
}

impl From<Utf8Error> for DndDataParseError {
    fn from(e: Utf8Error) -> Self {
        DndDataParseError::InvalidUtf8(e)
    }
}

impl From<io::Error> for DndDataParseError {
    fn from(e: io::Error) -> Self {
        DndDataParseError::UnresolvablePath(e)
    }
}

pub struct Dnd {
    xconn: Arc<XConnection>,
    // Populated by XdndEnter event handler
    pub version: Option<c_long>,
    pub type_list: Option<Vec<xproto::Atom>>,
    // Populated by XdndPosition event handler
    pub source_window: Option<xproto::Window>,
    // Populated by SelectionNotify event handler (triggered by XdndPosition event handler)
    pub result: Option<Result<Vec<PathBuf>, DndDataParseError>>,
    // A drop that arrived before the selection data did: the window it landed on and
    // the source window whose answer is still owed.
    pub pending_drop: Option<(WindowId, xproto::Window)>,
}

impl Dnd {
    pub fn new(xconn: Arc<XConnection>) -> Result<Self, X11Error> {
        Ok(Dnd {
            xconn,
            version: None,
            type_list: None,
            source_window: None,
            result: None,
            pending_drop: None,
        })
    }

    pub fn reset(&mut self) {
        self.version = None;
        self.type_list = None;
        self.source_window = None;
        self.result = None;
        self.pending_drop = None;
    }

    pub unsafe fn send_status(
        &self,
        this_window: xproto::Window,
        target_window: xproto::Window,
        state: DndState,
    ) -> Result<(), X11Error> {
        let atoms = self.xconn.atoms();
        let (accepted, action) = match state {
            DndState::Accepted => (1, atoms[XdndActionPrivate]),
            DndState::Rejected => (0, atoms[DndNone]),
        };
        self.xconn
            .send_client_msg(target_window, target_window, atoms[XdndStatus] as _, None, [
                this_window,
                accepted,
                0,
                0,
                action as _,
            ])?
            .ignore_error();

        Ok(())
    }

    pub unsafe fn send_finished(
        &self,
        this_window: xproto::Window,
        target_window: xproto::Window,
        state: DndState,
    ) -> Result<(), X11Error> {
        let atoms = self.xconn.atoms();
        let (accepted, action) = match state {
            DndState::Accepted => (1, atoms[XdndActionPrivate]),
            DndState::Rejected => (0, atoms[DndNone]),
        };
        self.xconn
            .send_client_msg(target_window, target_window, atoms[XdndFinished] as _, None, [
                this_window,
                accepted,
                action as _,
                0,
                0,
            ])?
            .ignore_error();

        Ok(())
    }

    pub unsafe fn get_type_list(
        &self,
        source_window: xproto::Window,
    ) -> Result<Vec<xproto::Atom>, util::GetPropertyError> {
        let atoms = self.xconn.atoms();
        self.xconn.get_property(
            source_window,
            atoms[XdndTypeList],
            xproto::Atom::from(xproto::AtomEnum::ATOM),
        )
    }

    pub unsafe fn convert_selection(&self, window: xproto::Window, time: xproto::Timestamp) {
        let atoms = self.xconn.atoms();
        self.xconn
            .xcb_connection()
            .convert_selection(
                window,
                atoms[XdndSelection],
                atoms[TextUriList],
                atoms[XdndSelection],
                time,
            )
            .expect_then_ignore_error("Failed to send XdndSelection event")
    }

    pub unsafe fn read_data(
        &self,
        window: xproto::Window,
    ) -> Result<Vec<c_uchar>, util::GetPropertyError> {
        let atoms = self.xconn.atoms();
        self.xconn.get_property(window, atoms[XdndSelection], atoms[TextUriList])
    }

    pub fn parse_data(&self, data: &mut [c_uchar]) -> Result<Vec<PathBuf>, DndDataParseError> {
        if data.is_empty() {
            return Err(DndDataParseError::EmptyData);
        }
        parse_uri_list(std::str::from_utf8(data)?)
    }
}

/// The paths a `text/uri-list` payload names.
///
/// Every line is its own URI. The format says the lines end in CRLF, but a source that
/// builds the list itself may end them in LF, or a bare CR, so any of the three
/// separates them here. Each line is decoded on its own: a percent-encoded line break
/// inside a name belongs to the name, not to the list.
fn parse_uri_list(text: &str) -> Result<Vec<PathBuf>, DndDataParseError> {
    let mut path_list = Vec::new();
    let mut failure = None;
    for line in text.split(['\r', '\n']) {
        let line = line.trim();
        // A comment, per RFC 2483.
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        match parse_uri(line) {
            Ok(path) => path_list.push(path),
            // One unusable entry does not spoil the rest of the list.
            Err(error) => failure = failure.or(Some(error)),
        }
    }
    match (path_list.is_empty(), failure) {
        (true, Some(error)) => Err(error),
        (true, None) => Err(DndDataParseError::EmptyData),
        (false, _) => Ok(path_list),
    }
}

/// The local path one `text/uri-list` line names.
fn parse_uri(line: &str) -> Result<PathBuf, DndDataParseError> {
    let decoded = percent_decode(line.as_bytes()).decode_utf8()?.into_owned();
    // The format is specified as protocol://host/path, however it is typically simply
    // protocol:///path. `file:/path`, with one slash, is not what the format says but
    // some sources send it.
    let path = if let Some(rest) = decoded.strip_prefix("file://") {
        match rest.split_once('/') {
            // No host name; the path starts at the root.
            Some(("", path)) => format!("/{path}"),
            // A host name only names a file here when that file exists here.
            Some((host, path)) => {
                let local = format!("/{path}");
                if !Path::new(&local).exists() {
                    return Err(DndDataParseError::HostnameSpecified(host.to_owned()));
                }
                local
            }
            None => return Err(DndDataParseError::UnexpectedProtocol(decoded)),
        }
    } else if let Some(rest) = decoded.strip_prefix("file:") {
        if !rest.starts_with('/') {
            return Err(DndDataParseError::UnexpectedProtocol(decoded));
        }
        rest.to_owned()
    } else {
        // Only the file protocol is supported.
        return Err(DndDataParseError::UnexpectedProtocol(decoded));
    };

    Path::new(&path).canonicalize().map_err(DndDataParseError::UnresolvablePath)
}
