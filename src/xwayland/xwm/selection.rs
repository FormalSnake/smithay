use std::{
    collections::HashMap,
    fmt,
    io::IoSlice,
    os::fd::{BorrowedFd, OwnedFd},
    sync::{Arc, Mutex},
    time::Instant,
};

use calloop::{LoopHandle, RegistrationToken};
use rustix::io::{Errno, ReadWriteFlags, pwritev2};
use tracing::{debug, trace, warn};
use x11rb::{
    connection::Connection as _,
    errors::{ConnectionError, ReplyOrIdError},
    protocol::{
        xfixes::{ConnectionExt as _, SelectionEventMask},
        xproto::{
            Atom, AtomEnum, ConnectionExt as _, CreateWindowAux, EventMask, PropMode, SELECTION_NOTIFY_EVENT,
            Screen, SelectionNotifyEvent, SelectionRequestEvent, Window as X11Window, WindowClass,
        },
    },
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
};

use crate::{
    wayland::selection::SelectionTarget,
    xwayland::xwm::{Atoms, OwnedX11Window},
};

// copied from wlroots - docs say "maximum size can vary widely depending on the implementation"
// and there is no way to query the maximum size, you just get a non-descriptive `Length` error...
pub const INCR_CHUNK_SIZE: usize = 64 * 1024;

/// How much of a property is read at a time, in units of four bytes. The rest stays in the X server until
/// this has been written.
const PART: u32 = 64 * 1024;

/// How many transfers there can be at a time in each direction. Each has a file descriptor, and one that
/// the other side never goes on with lasts as long as its window.
pub const MAX_TRANSFERS: usize = 64;

/// Requests to X clients that they have not answered, by the window for the answer.
pub type PendingTransfers = HashMap<X11Window, (OwnedX11Window, OwnedFd)>;

/// Ends the oldest request when there are as many as there can be. The numbers of the windows go up.
pub fn make_room(pending: &mut PendingTransfers) {
    if pending.len() >= MAX_TRANSFERS {
        if let Some(oldest) = pending.keys().min().copied() {
            warn!("Too many requests to X clients, ending the oldest");
            pending.remove(&oldest);
        }
    }
}

#[derive(Debug)]
pub struct XWmSelection {
    pub atom: Atom,

    pub conn: Arc<RustConnection>,
    pub atoms: Atoms,
    pub window: OwnedX11Window,
    pub owner: X11Window,
    pub mime_types: Vec<String>,
    pub timestamp: u32,
    /// Where the owner is to put its types, until it has answered.
    pub asked: Option<OwnedX11Window>,
    /// How many times the selection was claimed for a source without having heard of it, and whether that
    /// source is gone already.
    pub claims: u32,
    pub gone: bool,

    pub pending_transfers: Arc<Mutex<PendingTransfers>>,
    pub incoming: HashMap<X11Window, IncomingTransfer>,
    pub outgoing: HashMap<X11Window, OutgoingTransfer>,
}

pub struct IncomingTransfer {
    pub token: Option<RegistrationToken>,
    pub window: OwnedX11Window,

    pub incr: bool,
    /// What was read of the property, of which so many bytes are written.
    source_data: Vec<u8>,
    written: usize,
    /// How much of the property was read, in units of four bytes, and whether there is more.
    offset: u32,
    more: bool,
    /// The type of the property and how many bytes it has, by which its parts are known to belong together.
    whole: (Atom, usize),
}

impl fmt::Debug for IncomingTransfer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IncomingTransfer")
            .field("token", &self.token)
            .field("window", &self.window)
            .field("incr", &self.incr)
            .field("left", &(self.source_data.len() - self.written))
            .field("offset", &self.offset)
            .field("more", &self.more)
            .finish()
    }
}

impl IncomingTransfer {
    pub fn new(token: RegistrationToken, window: OwnedX11Window) -> Self {
        Self {
            token: Some(token),
            window,
            incr: false,
            source_data: Vec::new(),
            written: 0,
            offset: 0,
            more: false,
            whole: (x11rb::NONE, 0),
        }
    }

    /// Whether the property has more than was read of it.
    pub fn has_more(&self) -> bool {
        self.more
    }

    /// Whether everything that was read is written, and nothing of the property is left.
    pub fn is_idle(&self) -> bool {
        self.written == self.source_data.len() && !self.more
    }

    /// Reads the next part of the property. Returns its type, or none when it is gone or another one.
    pub fn read_part(
        &mut self,
        conn: &RustConnection,
        atoms: &Atoms,
    ) -> Result<Option<Atom>, ConnectionError> {
        let part = conn
            .get_property(
                false,
                *self.window,
                atoms._WL_SELECTION,
                AtomEnum::ANY,
                self.offset,
                PART,
            )?
            .reply_unchecked()?;
        let Some(part) = part.filter(|part| part.type_ != x11rb::NONE) else {
            return Ok(None);
        };
        let size = self.offset as usize * 4 + part.value.len() + part.bytes_after as usize;
        if self.offset == 0 {
            self.whole = (part.type_, size);
        } else if self.whole != (part.type_, size) {
            return Ok(None);
        }
        self.offset += part.value.len() as u32 / 4;
        self.more = part.bytes_after > 0;
        self.source_data = part.value;
        self.written = 0;
        Ok(Some(part.type_))
    }

    /// Deletes the property, by which its owner knows that it was read. In an incremental transfer the next one
    /// follows.
    pub fn next_property(&mut self, conn: &RustConnection, atoms: &Atoms) -> Result<(), ConnectionError> {
        self.source_data = Vec::new();
        self.written = 0;
        self.offset = 0;
        self.more = false;
        conn.delete_property(*self.window, atoms._WL_SELECTION)?;
        conn.flush()
    }

    /// Writes what there is room for. Returns whether that was all.
    ///
    /// The client has the same open pipe and can take `O_NONBLOCK` from it, so each write says that it must not
    /// wait.
    fn write_selection(&mut self, fd: BorrowedFd<'_>) -> rustix::io::Result<bool> {
        let left = &self.source_data[self.written..];
        if left.is_empty() {
            return Ok(true);
        }
        // This is `-1` of `pwritev2(2)`, for a file without an offset.
        let here = u64::MAX;
        match pwritev2(fd, &[IoSlice::new(left)], here, ReadWriteFlags::NOWAIT) {
            Ok(len) => self.written += len,
            Err(Errno::AGAIN | Errno::INTR) => {}
            Err(err) => return Err(err),
        }
        Ok(self.written == self.source_data.len())
    }

    pub fn destroy<D>(mut self, handle: &LoopHandle<'_, D>) {
        if let Some(token) = self.token.take() {
            handle.remove(token);
        }
    }
}

impl Drop for IncomingTransfer {
    fn drop(&mut self) {
        if self.token.is_some() {
            tracing::warn!(
                ?self,
                "IncomingTransfer freed before being removed from EventLoop"
            );
        }
    }
}

pub struct OutgoingTransfer {
    pub conn: Arc<RustConnection>,
    pub token: Option<RegistrationToken>,

    pub incr: bool,
    pub source_data: Vec<u8>,
    pub request: SelectionRequestEvent,

    pub property_set: bool,
    /// Nothing more is read before the requestor has taken what there is.
    pub paused: bool,
    pub began: Instant,
    pub flush_property_on_delete: bool,
    /// The final 0-byte data chunk has been sent, denoting the completion of this transfer
    pub sent_finished: bool,
}

impl fmt::Debug for OutgoingTransfer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OutgoingTransfer")
            .field("conn", &"...")
            .field("token", &self.token)
            .field("incr", &self.incr)
            .field("source_data", &self.source_data)
            .field("request", &self.request)
            .field("property_set", &self.property_set)
            .field("flush_property_on_delete", &self.flush_property_on_delete)
            .finish()
    }
}

impl OutgoingTransfer {
    pub fn flush_data(&mut self) -> Result<usize, ReplyOrIdError> {
        let len = std::cmp::min(self.source_data.len(), INCR_CHUNK_SIZE);

        if len == 0 {
            // This flush will complete the transfer
            self.sent_finished = true;
        }

        let mut data = self.source_data.split_off(len);
        std::mem::swap(&mut data, &mut self.source_data);

        self.conn.change_property8(
            PropMode::REPLACE,
            self.request.requestor,
            self.request.property,
            self.request.target,
            &data,
        )?;
        self.conn.flush()?;

        let remaining = self.source_data.len();
        self.property_set = true;
        Ok(remaining)
    }

    pub fn destroy<D>(mut self, handle: &LoopHandle<'_, D>) {
        if let Some(token) = self.token.take() {
            handle.remove(token);
        }
    }
}

impl Drop for OutgoingTransfer {
    fn drop(&mut self) {
        if self.token.is_some() {
            tracing::warn!(
                ?self,
                "OutgoingTransfer freed before being removed from EventLoop"
            );
        }
    }
}

impl XWmSelection {
    pub fn new(
        conn: &Arc<RustConnection>,
        screen: &Screen,
        atoms: &Atoms,
        atom: Atom,
    ) -> Result<Self, ReplyOrIdError> {
        let window = conn.generate_id()?;
        conn.create_window(
            screen.root_depth,
            window,
            screen.root,
            0,
            0,
            10,
            10,
            0,
            WindowClass::INPUT_OUTPUT,
            screen.root_visual,
            &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
        )?;

        if atom == atoms.CLIPBOARD {
            conn.set_selection_owner(window, atoms.CLIPBOARD_MANAGER, x11rb::CURRENT_TIME)?;
        }
        conn.xfixes_select_selection_input(
            window,
            atom,
            SelectionEventMask::SET_SELECTION_OWNER
                | SelectionEventMask::SELECTION_WINDOW_DESTROY
                | SelectionEventMask::SELECTION_CLIENT_CLOSE,
        )?;
        conn.flush()?;

        debug!(
            selection_window = ?window,
            ?atom,
            "Selection init",
        );

        Ok(XWmSelection {
            atom,
            conn: conn.clone(),
            atoms: *atoms,
            window: OwnedX11Window::new(window, conn),
            owner: x11rb::NONE,
            mime_types: Vec::new(),
            timestamp: x11rb::CURRENT_TIME,
            asked: None,
            claims: 0,
            gone: false,
            pending_transfers: Arc::new(Mutex::new(HashMap::new())),
            incoming: HashMap::new(),
            outgoing: HashMap::new(),
        })
    }

    pub fn window_destroyed<D>(&mut self, window: &X11Window, loop_handle: &LoopHandle<'_, D>) -> bool {
        (if let Some(transfer) = self.incoming.remove(window) {
            transfer.destroy(loop_handle);
            true
        } else {
            false
        }) || (if let Some(transfer) = self.outgoing.remove(window) {
            transfer.destroy(loop_handle);
            true
        } else {
            false
        }) || self.pending_transfers.lock().unwrap().remove(window).is_some()
    }

    pub fn end_transfers<D>(&mut self, handle: &LoopHandle<'_, D>) {
        self.incoming
            .drain()
            .for_each(|(_, transfer)| transfer.destroy(handle));
        self.outgoing
            .drain()
            .for_each(|(_, transfer)| transfer.destroy(handle));
    }

    /// Ends the oldest transfer from X clients when there are as many as there can be. The numbers of the windows go up.
    pub fn make_room_for_incoming<D>(&mut self, handle: &LoopHandle<'_, D>) {
        if self.incoming.len() >= MAX_TRANSFERS {
            let oldest = self.incoming.keys().min().copied();
            if let Some(transfer) = oldest.and_then(|oldest| self.incoming.remove(&oldest)) {
                warn!("Too many transfers from X clients, ending the oldest");
                transfer.destroy(handle);
            }
        }
    }

    /// The same for transfers to X clients.
    pub fn make_room_for_outgoing<D>(&mut self, handle: &LoopHandle<'_, D>) -> Result<(), ReplyOrIdError> {
        if self.outgoing.len() >= MAX_TRANSFERS {
            let oldest = self.outgoing.iter().min_by_key(|(_, transfer)| transfer.began);
            let oldest = oldest.map(|(requestor, _)| *requestor);
            if let Some(transfer) = oldest.and_then(|oldest| self.outgoing.remove(&oldest)) {
                warn!("Too many transfers to X clients, ending the oldest");
                if !transfer.incr {
                    send_selection_notify_resp(&transfer.conn, &transfer.request, false)?;
                }
                transfer.destroy(handle);
            }
        }
        Ok(())
    }

    pub fn has_window(&self, window: &X11Window) -> bool {
        self.window == *window
            || self.asked.as_ref().is_some_and(|asked| *asked == *window)
            || self.incoming.contains_key(window)
            || self.pending_transfers.lock().unwrap().contains_key(window)
    }

    pub fn type_(&self) -> Option<SelectionTarget> {
        match self.atom {
            x if x == self.atoms.CLIPBOARD => Some(SelectionTarget::Clipboard),
            x if x == self.atoms.PRIMARY => Some(SelectionTarget::Primary),
            _ => None,
        }
    }
}

pub enum OutgoingAction {
    Done,
    DoneReading,
    WaitForReadable,
    /// Wait until the requestor has deleted the property
    WaitForDelete,
}

pub fn read_selection_callback(
    conn: &RustConnection,
    atoms: &Atoms,
    fd: BorrowedFd<'_>,
    transfer: &mut OutgoingTransfer,
) -> Result<OutgoingAction, ReplyOrIdError> {
    let mut buf = [0; INCR_CHUNK_SIZE];
    let Ok(len) = rustix::io::read(fd, &mut buf) else {
        debug!(
            requestor = transfer.request.requestor,
            "File descriptor closed, aborting transfer."
        );
        send_selection_notify_resp(conn, &transfer.request, false)?;
        return Ok(OutgoingAction::Done);
    };
    trace!(
        requestor = transfer.request.requestor,
        "Transfer became readable, read {} bytes", len
    );

    transfer.source_data.extend_from_slice(&buf[..len]);
    if transfer.source_data.len() >= INCR_CHUNK_SIZE {
        if !transfer.incr {
            // start incr transfer
            trace!(
                requestor = transfer.request.requestor,
                "Transfer became incremental",
            );
            conn.change_property32(
                PropMode::REPLACE,
                transfer.request.requestor,
                transfer.request.property,
                atoms.INCR,
                &[INCR_CHUNK_SIZE as u32],
            )?;
            conn.flush()?;
            transfer.incr = true;
            transfer.property_set = true;
            transfer.flush_property_on_delete = true;
            send_selection_notify_resp(conn, &transfer.request, true)?;
        } else if transfer.property_set {
            // got more bytes, waiting for property delete
            transfer.flush_property_on_delete = true;
        } else {
            // got more bytes, property deleted
            let len = transfer.flush_data()?;
            trace!(
                requestor = transfer.request.requestor,
                "Send data chunk: {} bytes", len
            );
        }
    }

    if len == 0 {
        if transfer.incr {
            debug!("Incr transfer completed");
            if !transfer.property_set {
                let len = transfer.flush_data()?;
                trace!(
                    requestor = transfer.request.requestor,
                    "Send data chunk: {} bytes", len
                );
            }
            if transfer.sent_finished {
                return Ok(OutgoingAction::Done);
            }
            transfer.flush_property_on_delete = true;
            Ok(OutgoingAction::DoneReading)
        } else {
            let len = transfer.flush_data()?;
            debug!("Non-Incr transfer completed with {} bytes", len);
            send_selection_notify_resp(conn, &transfer.request, true)?;
            Ok(OutgoingAction::Done)
        }
    } else if transfer.property_set && transfer.source_data.len() >= INCR_CHUNK_SIZE {
        transfer.paused = true;
        Ok(OutgoingAction::WaitForDelete)
    } else {
        Ok(OutgoingAction::WaitForReadable)
    } // nothing to be done, buffered the bytes
}

pub enum IncomingAction {
    Done,
    WaitForProperty,
    WaitForWritable,
}

pub fn write_selection_callback(
    fd: BorrowedFd<'_>,
    conn: &RustConnection,
    atoms: &Atoms,
    transfer: &mut IncomingTransfer,
) -> Result<IncomingAction, ReplyOrIdError> {
    match transfer.write_selection(fd) {
        Ok(false) => return Ok(IncomingAction::WaitForWritable),
        Ok(true) if transfer.more => {
            return Ok(match transfer.read_part(conn, atoms)? {
                Some(_) => IncomingAction::WaitForWritable,
                None => IncomingAction::Done,
            });
        }
        Ok(true) => {}
        // Even if it failed, an incremental transfer still has to be drained.
        Err(err) => debug!(?err, "Transfer errored"),
    }
    transfer.next_property(conn, atoms)?;
    if transfer.incr {
        Ok(IncomingAction::WaitForProperty)
    } else {
        debug!(?transfer, "Non-Incr Transfer complete!");
        Ok(IncomingAction::Done)
    }
}

pub fn send_selection_notify_resp(
    conn: &RustConnection,
    req: &SelectionRequestEvent,
    success: bool,
) -> Result<(), ReplyOrIdError> {
    conn.send_event(
        false,
        req.requestor,
        EventMask::NO_EVENT,
        SelectionNotifyEvent {
            response_type: SELECTION_NOTIFY_EVENT,
            sequence: 0,
            time: req.time,
            requestor: req.requestor,
            selection: req.selection,
            target: req.target,
            property: if success {
                req.property
            } else {
                AtomEnum::NONE.into()
            },
        },
    )?;
    conn.flush()?;
    Ok(())
}
