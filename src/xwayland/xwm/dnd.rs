use std::{
    any::Any,
    cmp, fmt,
    os::fd::OwnedFd,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
};

use calloop::LoopHandle;
use rustix::fs::OFlags;
use smallvec::SmallVec;
use tracing::{debug, trace, warn};
#[cfg(feature = "wayland_frontend")]
use wayland_server::DisplayHandle;
use x11rb::{
    CURRENT_TIME,
    connection::Connection as _,
    errors::{ConnectionError, ReplyOrIdError},
    protocol::{
        xfixes::{SelectionEvent, SelectionNotifyEvent},
        xproto::{
            Atom, AtomEnum, ClientMessageData, ClientMessageEvent, ConfigureWindowAux, ConnectionExt,
            CreateWindowAux, EventMask, PropMode, Screen, StackMode, Window as X11Window, WindowClass,
        },
    },
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
};

use crate::{
    backend::input::InputTime,
    input::{
        Seat, SeatHandler,
        dnd::{DnDGrab, DndAction, DndFocus, DndGrabHandler, OfferData, Source, SourceMetadata},
        pointer::Focus,
    },
    utils::{IsAlive, Logical, Point, Serial},
    xwayland::{
        X11Surface, XwmHandler,
        xwm::{
            Atoms, OwnedX11Window, XwmId, atoms_from_mimes, mimes_from_atoms,
            selection::{MAX_TRANSFERS, PendingTransfers, XWmSelection, make_room},
        },
    },
};

// TODO: We should have a central source for this
const BTN_LEFT: u32 = 0x110;
const DND_VERSION: u32 = 5;
const MIN_DND_VERSION: u32 = 2;

#[derive(Debug)]
pub struct XWmDnd {
    pub selection: XWmSelection,
    root: X11Window,
    pub active_offer: Option<XwmActiveOffer>,
    pub active_drag: Option<XwmActiveDrag>,
    pub xdnd_active: Arc<AtomicBool>,
}

impl XWmDnd {
    pub fn new(conn: &Arc<RustConnection>, screen: &Screen, atoms: &Atoms) -> Result<Self, ReplyOrIdError> {
        let selection = XWmSelection::new(conn, screen, atoms, atoms.XdndSelection)?;

        conn.change_property32(
            PropMode::REPLACE,
            *selection.window,
            atoms.XdndAware,
            AtomEnum::ATOM,
            &[DND_VERSION],
        )?;
        conn.flush()?;

        Ok(XWmDnd {
            selection,
            root: screen.root,
            active_offer: None,
            active_drag: None,
            xdnd_active: Arc::new(AtomicBool::new(false)),
        })
    }

    pub fn update_screen(&self, screen: &Screen) -> Result<(), ReplyOrIdError> {
        if let Some(active_drag) = self.active_drag.as_ref() {
            let mut drag_state = active_drag.state.lock().unwrap();

            if drag_state.mapped {
                self.selection.conn.configure_window(
                    *active_drag.target,
                    &ConfigureWindowAux::new()
                        .width(screen.width_in_pixels as u32)
                        .height(screen.height_in_pixels as u32),
                )?;
            } else {
                drag_state.pending_configure = Some((screen.width_in_pixels, screen.height_in_pixels));
            }
        }

        Ok(())
    }

    pub fn window_destroyed<D>(&mut self, window: &X11Window, loop_handle: &LoopHandle<'_, D>) -> bool {
        let mut res = self.selection.window_destroyed(window, loop_handle);
        if let Some(active_drag) = self.active_drag.as_ref() {
            let source = active_drag.state.lock().unwrap().source;
            if active_drag.owner == *window || source.as_ref() == Some(window) {
                self.end_active_drag();
                res = true;
            }
        }
        let is_target = |offer: &XwmActiveOffer| offer.state.lock().unwrap().target == *window;
        if let Some(offer) = self.active_offer.take_if(|offer| is_target(offer)) {
            offer.end();
            res = true;
        }
        res
    }

    /// Ends all drags with X clients, on both sides.
    pub fn end(&mut self) {
        self.end_active_drag();
        if let Some(offer) = self.active_offer.take() {
            offer.end();
        }
    }

    /// The drag of the X client is over, and nothing more can be read of it. The selection can be that of another drag
    /// by now, so an answer that is still to come is not waited for.
    fn end_active_drag(&mut self) {
        self.selection.pending_transfers.lock().unwrap().clear();
        if let Some(drag) = self.active_drag.take() {
            drag.state.lock().unwrap().x11 = X11State::Finished;
        }
        self.xdnd_active.store(false, Ordering::Release);
    }

    /// Has the X client that drags find our window again, once the pointer is over none of X11.
    pub fn show_proxy(&mut self) -> Result<(), ConnectionError> {
        let Some(drag) = self.active_drag.as_ref() else {
            return Ok(());
        };
        let mut state = drag.state.lock().unwrap();
        if state.mapped {
            return Ok(());
        }
        let conn = &self.selection.conn;
        conn.map_window(*drag.target)?;
        let mut configure = ConfigureWindowAux::new().stack_mode(StackMode::ABOVE);
        if let Some((w, h)) = state.pending_configure.take() {
            configure = configure.width(Some(w as u32)).height(Some(h as u32));
        }
        conn.configure_window(*drag.target, &configure)?;
        state.mapped = true;
        // The client looks for it with its next step.
        conn.flush()
    }

    pub fn has_window(&self, window: &X11Window) -> bool {
        if let Some(drag) = self.active_drag.as_ref() {
            if drag.target == *window {
                return true;
            }
        }

        self.selection.has_window(window)
    }

    pub fn xfixes_selection_notify<D>(
        dh: &DisplayHandle,
        data: &mut D,
        id: XwmId,
        event: SelectionNotifyEvent,
    ) -> Result<(), ReplyOrIdError>
    where
        D: XwmHandler + SeatHandler + DndGrabHandler + 'static,
        <D as SeatHandler>::PointerFocus: DndFocus<D>,
        <D as SeatHandler>::TouchFocus: DndFocus<D>,
    {
        let xwm = data.xwm_state(id);

        xwm.dnd.selection.owner = event.owner;
        if xwm.dnd.selection.owner == *xwm.dnd.selection.window {
            xwm.dnd.selection.timestamp = event.timestamp;
            xwm.dnd.end_active_drag();
            return Ok(());
        }

        if let Some(offer) = xwm.dnd.active_offer.as_ref() {
            if !offer.state.lock().unwrap().dropped {
                // rough X11 client tries to take over the selection, take it back.
                xwm.conn.set_selection_owner(
                    *xwm.dnd.selection.window,
                    xwm.atoms.XdndSelection,
                    CURRENT_TIME,
                )?;
                return Ok(());
            }
            // The target has not said that it is done with what was dropped, and can read no more of it.
            offer.end();
            xwm.dnd.active_offer = None;
        }

        // A client that gives up the selection after its drop can still answer what it was asked before.
        let gives_up = event.owner == x11rb::NONE && event.subtype == SelectionEvent::SET_SELECTION_OWNER;
        let has_dropped = |drag: &XwmActiveDrag| drag.state.lock().unwrap().x11 == X11State::Dropped;
        if gives_up && xwm.dnd.active_drag.as_ref().is_some_and(has_dropped) {
            return Ok(());
        }

        if let Some(active_drag) = xwm.dnd.active_drag.as_ref() {
            if active_drag.owner == xwm.dnd.selection.owner && active_drag.state.lock().unwrap().is_going_on()
            {
                warn!("Got another selection notify for an already active grab. Ignoring...");
                return Ok(());
            }
            // new drag, ours is presumably outdated/stale now
            debug!("Dropping stale Xwm drag");
            xwm.dnd.end_active_drag();
        }

        if event.owner == x11rb::NONE {
            trace!("XDND selection went away");
            xwm.dnd.end_active_drag();
            return Ok(());
        }

        trace!("New XDND selection from {}", event.owner);
        // create our drop proxy
        let window = xwm.conn.generate_id()?;
        xwm.conn.create_window(
            xwm.screen.root_depth,
            window,
            xwm.screen.root,
            0,
            0,
            xwm.screen.width_in_pixels,
            xwm.screen.height_in_pixels,
            0,
            WindowClass::INPUT_OUTPUT,
            xwm.screen.root_visual,
            &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
        )?;
        xwm.conn.change_property32(
            PropMode::REPLACE,
            window,
            xwm.atoms.XdndAware,
            AtomEnum::ATOM,
            &[DND_VERSION],
        )?;
        xwm.conn.change_property8(
            PropMode::REPLACE,
            window,
            xwm.atoms.WM_NAME,
            xwm.atoms.UTF8_STRING,
            "Smithay XDND proxy".as_bytes(),
        )?;
        xwm.conn.map_window(window)?;
        xwm.conn
            .configure_window(window, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE))?;
        xwm.conn.flush()?;

        let window = OwnedX11Window::new(window, &xwm.conn);

        // create our dnd source
        let state = Arc::new(Mutex::new(XwmSourceState {
            mapped: true,
            x11: X11State::Active,
            wayland: WlState::Active,
            source: None,
            offered: Vec::new(),
            types: Vec::new(),
            waiting: Vec::new(),
            pending_configure: None,
            metadata: SourceMetadata {
                mime_types: vec![],
                dnd_actions: SmallVec::new_const(),
            },
            accepts: false,
            active_action: DndAction::None,
            told: None,
            last_timestamp: None,
            version: 0,
        }));
        let source = XwmDndSource {
            xwm: id,
            conn: Arc::downgrade(&xwm.conn),
            atoms: xwm.atoms,
            root: xwm.screen.root,
            target: window.clone(),
            state: state.clone(),
            pending_transfers: xwm.dnd.selection.pending_transfers.clone(),
        };
        xwm.dnd.active_drag = Some(XwmActiveDrag {
            target: window,
            owner: xwm.dnd.selection.owner,
            state,
        });
        xwm.dnd.xdnd_active.store(true, Ordering::Release);

        let Some(source) = data.xdnd_requested(id, source) else {
            return Ok(());
        };

        // figure out, if we have a grab
        let ptr_grab = data
            .seat_state()
            .seats
            .iter()
            .flat_map(|seat| {
                seat.get_pointer().and_then(|ptr| {
                    ptr.with_grab(|serial, grab| (seat.clone(), serial, grab.start_data().clone()))
                        .filter(|(_, _, start_data)| start_data.button == BTN_LEFT)
                })
            })
            .max_by(|(_, s1, _), (_, s2, _)| s1.partial_cmp(s2).unwrap_or(cmp::Ordering::Equal));

        let touch_grab = data
            .seat_state()
            .seats
            .iter()
            .flat_map(|seat| {
                seat.get_touch().and_then(|touch| {
                    touch.with_grab(|serial, grab| (seat.clone(), serial, grab.start_data().clone()))
                })
            })
            .max_by(|(_, s1, _), (_, s2, _)| s1.partial_cmp(s2).unwrap_or(cmp::Ordering::Equal));

        if ptr_grab.is_none() && touch_grab.is_none() {
            data.xwm_state(id).dnd.end_active_drag();
            return Ok(());
        }

        // create the DndGrab
        match (ptr_grab, touch_grab) {
            (Some((seat, s1, start_data)), Some((_, s2, _))) if s1 >= s2 => {
                // pointer_grab
                let grab = DnDGrab::new_pointer(dh, start_data, source, seat.clone());
                seat.get_pointer().unwrap().set_grab(data, grab, s1, Focus::Keep);
            }
            (Some((seat, serial, start_data)), None) => {
                // pointer grab
                let grab = DnDGrab::new_pointer(dh, start_data, source, seat.clone());
                seat.get_pointer()
                    .unwrap()
                    .set_grab(data, grab, serial, Focus::Keep);
            }
            (_, Some((seat, serial, start_data))) => {
                // touch_grab
                let grab = DnDGrab::new_touch(dh, start_data, source, seat.clone());
                seat.get_touch().unwrap().set_grab(data, grab, serial);
            }
            (None, None) => unreachable!(),
        };

        Ok(())
    }

    pub fn handle_status(&mut self, status_msg: ClientMessageData) {
        let Some(offer) = self.active_offer.as_ref() else {
            return;
        };
        let data = status_msg.as_data32();
        let mut state = offer.state.lock().unwrap();
        if state.target != data[0] || state.sent_drop || !state.active {
            return;
        }

        let accepts = (data[1] & 1) != 0;
        let named = DndAction::from_x(data[4], &state.atoms);
        let action = [named, DndAction::Copy]
            .into_iter()
            .find(|action| accepts && state.supported_actions.contains(action))
            .unwrap_or_default();
        if state.client_accepts != accepts || !state.answered {
            // It does not say which type it would take.
            let mime_type = self.selection.mime_types.first().filter(|_| accepts);
            offer.source.accepted(mime_type.cloned());
        }
        if state.action != action {
            offer.source.choose_action(action);
        }
        state.answered = true;
        state.client_accepts = accepts;
        state.action = action;

        // TODO: rectangle in data[2] and data[3] for optimizations

        state.pos_pending = false;
        if state.pos_waits {
            state.send_position();
        } else if state.dropped && !state.send_drop() {
            offer.source.cancel();
            std::mem::drop(state);
            self.active_offer.take();
        }
    }

    pub fn handle_finished(&mut self, status_msg: ClientMessageData) {
        let Some(offer) = self.active_offer.as_ref() else {
            return;
        };
        let data = status_msg.as_data32();
        trace!("Got XDND finished msg: {:?}", data);
        let state = offer.state.lock().unwrap();
        if data[0] != state.target || !state.sent_drop || !state.active {
            return;
        }

        // Only since this version it says how it went.
        let says = state.version >= 5;
        if says && (data[1] & 1) == 0 {
            offer.source.cancel();
        } else {
            let action = DndAction::from_x(data[2], &state.atoms);
            if says && action != state.action && state.supported_actions.contains(&action) {
                offer.source.choose_action(action);
            }
            offer.source.finished();
        }
        std::mem::drop(state);
        self.active_offer.take();
    }

    pub fn transfer(&mut self, mime_type: impl AsRef<str>, send_fd: OwnedFd) {
        // Nothing is given to a target that was given up.
        let active = |offer: &&XwmActiveOffer| offer.state.lock().unwrap().active;
        if let Some(offer) = self.active_offer.as_ref().filter(active) {
            offer.source.send(mime_type.as_ref(), send_fd);
        }
    }

    pub fn handle_enter(&mut self, enter_msg: ClientMessageData) -> Result<(), ReplyOrIdError> {
        if let Some(drag) = self.active_drag.as_mut() {
            let mut drag_state = drag.state.lock().unwrap();
            let data = enter_msg.as_data32();

            trace!("Got XDND enter msg: {:?}", data);
            if matches!(drag_state.x11, X11State::Dropped | X11State::Finished) {
                return Ok(());
            }
            if drag_state.source.is_some_and(|w| w != data[0]) {
                debug!(
                    "Received XdndEnter from unknown source (got: {}, state: {:?}), ignoring..",
                    data[0], drag_state.source
                );
                return Ok(());
            }
            drag_state.source = Some(data[0]);
            let source = data[0];

            let version = data[1] >> 24;
            if version > DND_VERSION {
                warn!("New unsupported XDND version: {}", data[1]);
                return Ok(());
            }

            // get types
            let mimes = if (data[1] & 1) == 0 {
                mimes_from_atoms(
                    data[2..5].iter().copied(),
                    &self.selection.conn,
                    &self.selection.atoms,
                )?
            } else {
                let reply = self
                    .selection
                    .conn
                    .get_property(
                        false,
                        source,
                        self.selection.atoms.XdndTypeList,
                        AtomEnum::ANY,
                        0,
                        4096,
                    )?
                    .reply()?;
                let Some(values) = reply.value32() else {
                    return Ok(());
                };

                mimes_from_atoms(values, &self.selection.conn, &self.selection.atoms)?
            };

            // The target asks for them in the middle of another client's request, where nobody can wait for an answer.
            let atoms = atoms_from_mimes(&mimes, &self.selection.conn, &self.selection.atoms)?;
            if atoms.len() != mimes.len() {
                return Ok(());
            }

            drag_state.x11 = X11State::Active;
            drag_state.told = None;
            drag_state.metadata.mime_types.clear();
            drag_state.types.clear();
            drag_state.offered = mimes.into_iter().zip(atoms).collect();
            drag_state.version = version;
        }

        Ok(())
    }

    pub fn handle_position(&mut self, pos_msg: ClientMessageData) -> Result<(), ReplyOrIdError> {
        if let Some(drag) = self.active_drag.as_ref() {
            let mut drag_state = drag.state.lock().unwrap();

            let data = pos_msg.as_data32();
            if drag_state.source.is_none_or(|w| w != data[0]) {
                debug!(
                    "Received XdndPosition from unknown source (got: {}, expected: {:?}), ignoring..",
                    data[0], drag_state.source
                );
                return Ok(());
            }

            let mut actions = SmallVec::from_elem(DndAction::Copy, 1); // copy is always supported on XDND
            if drag_state.version > 1 {
                #[allow(clippy::single_match)]
                match DndAction::from_x(data[4], &self.selection.atoms) {
                    DndAction::Move => actions.push(DndAction::Move),
                    _ => {} // We don't support Ask or Private atm,
                }
            }

            drag_state.last_timestamp = Some(data[3]);
            drag_state.metadata.dnd_actions = actions;
            // Only now it is known what can be done with it.
            let offered = std::mem::take(&mut drag_state.offered);
            if !offered.is_empty() {
                drag_state.metadata.mime_types = offered.iter().map(|(name, _)| name.clone()).collect();
                drag_state.types = offered;
            }

            drag_state.send_status(&self.selection.conn, &self.selection.atoms, *drag.target)?;
        }
        Ok(())
    }

    pub fn handle_leave(&mut self, leave_msg: ClientMessageData) -> Result<(), ReplyOrIdError> {
        if let Some(drag) = self.active_drag.as_mut() {
            let mut state = drag.state.lock().unwrap();

            let data = leave_msg.as_data32();
            trace!("Got XDND leave msg: {:?}", data);

            if matches!(state.x11, X11State::Dropped | X11State::Finished) {
                return Ok(());
            }
            if state.source.is_none_or(|w| w != data[0]) {
                debug!(
                    "Received XdndLeave from unknown source (got: {}, expected: {:?}), ignoring..",
                    data[0], state.source
                );
                return Ok(());
            }
            // It can be on an X11 window now, or have ended the drag. When it comes back it says anew what it has.
            state.source = None;
            state.x11 = X11State::Left;
            state.metadata.mime_types.clear();
            state.types.clear();
            state.offered.clear();
            state.waiting.clear();
            if !matches!(state.wayland, WlState::Active) {
                std::mem::drop(state);
                self.end_active_drag();
            }
        }
        Ok(())
    }

    pub fn handle_drop(&mut self, drop_msg: ClientMessageData) -> Result<(), ReplyOrIdError> {
        let Some(drag) = self.active_drag.as_ref() else {
            return Ok(());
        };
        let mut state = drag.state.lock().unwrap();
        let data = drop_msg.as_data32();
        trace!("Got XDND drop msg: {:?}", data);

        if state.source.is_none_or(|w| w != data[0]) || state.x11 != X11State::Active {
            debug!(
                "Received XdndDrop from unknown source (got: {}, expected: {:?}), ignoring..",
                data[0], state.source
            );
            return Ok(());
        }

        let conn = &self.selection.conn;
        let atoms = &self.selection.atoms;
        state.x11 = X11State::Dropped;
        if state.version >= 1 {
            state.last_timestamp = Some(data[2]);
        }
        let time = state.last_timestamp.unwrap_or(CURRENT_TIME);
        // Also for a target that wanted no more than to ask: the source answers that before it hears of the end.
        let asked = std::mem::take(&mut state.waiting)
            .into_iter()
            .try_for_each(|(atom, fd)| {
                let pending = &self.selection.pending_transfers;
                ask_for_data(conn, atoms, self.root, pending, atom, fd, time)
            });
        let done = match state.wayland {
            WlState::Active | WlState::Dropped => asked,
            WlState::Cancelled => state.send_finished(conn, atoms, *drag.target, false),
            WlState::Finished => asked.and(state.send_finished(conn, atoms, *drag.target, true)),
        };
        // It is kept until the selection is that of another drag, which ends it.
        self.xdnd_active.store(false, Ordering::Release);
        done
    }
}

/// Has the source of a drag write its data, into a window that is for this alone.
fn ask_for_data(
    conn: &Arc<RustConnection>,
    atoms: &Atoms,
    root: X11Window,
    pending: &Mutex<PendingTransfers>,
    atom: Atom,
    fd: OwnedFd,
    time: u32,
) -> Result<(), ReplyOrIdError> {
    let window = conn.generate_id()?;
    conn.create_window(
        x11rb::COPY_DEPTH_FROM_PARENT,
        window,
        root,
        0,
        0,
        1,
        1,
        0,
        WindowClass::INPUT_OUTPUT,
        x11rb::COPY_FROM_PARENT,
        &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
    )?;
    let window = OwnedX11Window::new(window, conn);
    conn.convert_selection(*window, atoms.XdndSelection, atom, atoms._WL_SELECTION, time)?;
    conn.flush()?;
    let mut pending = pending.lock().unwrap();
    make_room(&mut pending);
    pending.insert(*window, (window, fd));
    Ok(())
}

impl DndAction {
    fn from_x(atom: Atom, atoms: &Atoms) -> DndAction {
        match atom {
            x if x == atoms.XdndActionCopy => DndAction::Copy,
            x if x == atoms.XdndActionMove => DndAction::Move,
            x if x == atoms.XdndActionAsk => DndAction::Ask,
            _ => DndAction::None,
        }
    }

    fn to_x(self, atoms: &Atoms) -> Atom {
        match self {
            DndAction::Copy => atoms.XdndActionCopy,
            DndAction::Move => atoms.XdndActionMove,
            DndAction::Ask => atoms.XdndActionAsk,
            DndAction::None => AtomEnum::NONE.into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum X11State {
    Active,
    Left,
    Dropped,
    Finished,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WlState {
    Active,
    Cancelled,
    Dropped,
    Finished,
}

#[derive(Debug)]
struct XwmSourceState {
    x11: X11State,
    wayland: WlState,
    source: Option<X11Window>,

    mapped: bool,
    pending_configure: Option<(u16, u16)>,

    /// The target takes it, and what it would do with it.
    accepts: bool,
    active_action: DndAction,
    /// What the source was told of that last.
    told: Option<DndAction>,
    last_timestamp: Option<u32>,
    version: u32,

    /// The types that the source has named, before it has said where it is and what it would do.
    offered: Vec<(String, Atom)>,
    /// Those that the target knows of.
    types: Vec<(String, Atom)>,
    /// What the target has asked for since the drop. The source gives it once it has dropped as well.
    waiting: Vec<(Atom, OwnedFd)>,

    metadata: SourceMetadata,
}

impl XwmSourceState {
    /// Neither side has ended it.
    fn is_going_on(&self) -> bool {
        self.wayland == WlState::Active && matches!(self.x11, X11State::Active | X11State::Left)
    }

    fn answer(&self) -> DndAction {
        // The source can have changed what it can do since the target was asked.
        let can = self.metadata.dnd_actions.contains(&self.active_action);
        if self.accepts && can && self.wayland != WlState::Cancelled {
            self.active_action
        } else {
            DndAction::None
        }
    }

    /// Tells the source what the target makes of it.
    fn send_status(
        &mut self,
        conn: &RustConnection,
        atoms: &Atoms,
        target: X11Window,
    ) -> Result<(), ConnectionError> {
        let Some(source) = self.source.filter(|_| self.x11 == X11State::Active) else {
            return Ok(());
        };
        let action = self.answer();
        self.told = Some(action);
        // It is to go on saying where it is.
        let flags = (1 << 1) | u32::from(action != DndAction::None);
        let data = [target, flags, 0, 0, action.to_x(atoms)];
        let message = ClientMessageEvent::new(32, source, atoms.XdndStatus, data);
        conn.send_event(false, source, EventMask::NO_EVENT, message)?;
        conn.flush()
    }

    /// Tells the source how the drop went.
    fn send_finished(
        &mut self,
        conn: &RustConnection,
        atoms: &Atoms,
        target: X11Window,
        is_taken: bool,
    ) -> Result<(), ReplyOrIdError> {
        self.x11 = X11State::Finished;
        let Some(source) = self.source else {
            return Ok(());
        };
        let action = if is_taken { self.answer() } else { DndAction::None };
        let data = [target, u32::from(is_taken), action.to_x(atoms), 0, 0];
        trace!("Sending XdndFinished: {:?}", data);
        let message = ClientMessageEvent::new(32, source, atoms.XdndFinished, data);
        conn.send_event(false, source, EventMask::NO_EVENT, message)?;
        conn.flush()?;
        Ok(())
    }
}

#[derive(Debug)]
pub struct XwmActiveDrag {
    target: OwnedX11Window,
    owner: X11Window,

    state: Arc<Mutex<XwmSourceState>>,
}

/// A drag of an X client as a [`Source`]
///
/// The client goes on with the drag by itself: it has to go on hearing of the pointer until the button is let go, and
/// of that after the drop was performed here. Over anything that is no X11 window it finds a window of ours, by which
/// it says what it has. It has no types before that.
#[derive(Debug)]
pub struct XwmDndSource {
    xwm: XwmId,
    conn: Weak<RustConnection>,
    atoms: Atoms,
    root: X11Window,

    target: OwnedX11Window,

    state: Arc<Mutex<XwmSourceState>>,
    pending_transfers: Arc<Mutex<PendingTransfers>>,
}

impl XwmDndSource {
    /// Tells the source when the target has another opinion than before. It hears of the same one with its next step.
    fn target_says(&self, say: impl FnOnce(&mut XwmSourceState)) {
        let mut state = self.state.lock().unwrap();
        say(&mut state);
        if state.told.is_none_or(|told| told == state.answer()) {
            return;
        }
        if let Some(conn) = self.conn.upgrade() {
            if let Err(err) = state.send_status(&conn, &self.atoms, *self.target) {
                warn!("Failed to send XdndStatus: {:?}", err);
            }
        }
    }

    fn ends(&self, is_taken: bool) {
        let mut state = self.state.lock().unwrap();
        if matches!(state.wayland, WlState::Cancelled | WlState::Finished) {
            return;
        }
        state.wayland = if is_taken {
            WlState::Finished
        } else {
            state.waiting.clear();
            WlState::Cancelled
        };
        let Some(conn) = self.conn.upgrade() else {
            return;
        };
        let told = if state.x11 == X11State::Dropped {
            state.send_finished(&conn, &self.atoms, *self.target, is_taken)
        } else if !is_taken {
            state
                .send_status(&conn, &self.atoms, *self.target)
                .map_err(Into::into)
        } else {
            Ok(())
        };
        if let Err(err) = told {
            warn!("Failed to tell the source of the end of its drag: {:?}", err);
        }
    }
}

impl Drop for XwmDndSource {
    fn drop(&mut self) {
        self.ends(false);
        if let Some(conn) = self.conn.upgrade() {
            if self.state.lock().unwrap().mapped {
                let _ = conn.unmap_window(*self.target);
                let _ = conn.flush();
            }
        }
    }
}

impl IsAlive for XwmDndSource {
    fn alive(&self) -> bool {
        let state = self.state.lock().unwrap();
        match state.wayland {
            WlState::Cancelled => false,
            WlState::Finished => true,
            WlState::Active | WlState::Dropped => state.x11 != X11State::Finished,
        }
    }
}

impl Source for XwmDndSource {
    fn metadata(&self) -> Option<crate::input::dnd::SourceMetadata> {
        Some(self.state.lock().unwrap().metadata.clone())
    }

    fn accepted(&self, mime_type: Option<String>) {
        self.target_says(|state| state.accepts = mime_type.is_some());
    }

    fn choose_action(&self, action: DndAction) {
        self.target_says(|state| state.active_action = action);
    }

    fn send(&self, mime_type: &str, fd: OwnedFd) {
        let mut state = self.state.lock().unwrap();
        // The target can keep its offer, and the selection can be that of another drag by now.
        let is_over = matches!(state.wayland, WlState::Cancelled | WlState::Finished)
            || !matches!(state.x11, X11State::Active | X11State::Dropped);
        if is_over {
            return;
        }
        let Some(atom) = state
            .types
            .iter()
            .find(|(name, _)| name == mime_type)
            .map(|(_, atom)| *atom)
        else {
            return;
        };

        if let Err(err) = rustix::fs::fcntl_setfl(&fd, OFlags::WRONLY | OFlags::NONBLOCK) {
            warn!(?err, "Failed to restrict file descriptor");
        }

        trace!("XDND Transfer from xwayland -> wayland");
        if state.wayland == WlState::Dropped && state.x11 == X11State::Active {
            if state.waiting.len() < MAX_TRANSFERS {
                state.waiting.push((atom, fd));
            }
            return;
        }
        let Some(conn) = self.conn.upgrade() else {
            return;
        };
        let time = state.last_timestamp.unwrap_or(CURRENT_TIME);
        if let Err(err) = ask_for_data(
            &conn,
            &self.atoms,
            self.root,
            &self.pending_transfers,
            atom,
            fd,
            time,
        ) {
            warn!("Failed to request selection for Dnd drop: {:?}", err);
        }
    }

    fn drop_performed(&self) {
        let mut state = self.state.lock().unwrap();
        if state.wayland == WlState::Active {
            state.wayland = WlState::Dropped;
        }
    }

    fn cancel(&self) {
        self.ends(false);
    }

    fn finished(&self) {
        self.ends(true);
    }

    fn is_client_local(&self, target: &dyn Any) -> bool {
        target.downcast_ref::<XwmId>().is_some_and(|id| *id == self.xwm)
    }
}

#[derive(Debug)]
struct XwmOfferState {
    conn: Weak<RustConnection>,
    atoms: Atoms,
    /// The window that the target knows as the source.
    source: X11Window,
    target: X11Window,
    proxy: Option<X11Window>,
    version: u32,

    supported_actions: SmallVec<[DndAction; 3]>,
    /// What the target is asked to do, and what it would do.
    wish: DndAction,
    action: DndAction,

    /// Where the pointer is for X11. The target is told of it when it has answered to the place before.
    pos: (i32, i32),
    pos_pending: bool,
    pos_waits: bool,

    /// The target has said whether it takes anything.
    answered: bool,
    client_accepts: bool,
    active: bool,
    dropped: bool,
    /// The target knows of the drop.
    sent_drop: bool,
}

impl XwmOfferState {
    fn send(&self, type_: Atom, data: [u32; 5]) {
        let Some(conn) = self.conn.upgrade() else {
            return;
        };
        trace!("Sending XDND message {}: {:?}", type_, data);
        let message = ClientMessageEvent::new(32, self.target, type_, data);
        let to = self.proxy.unwrap_or(self.target);
        let sent = conn
            .send_event(false, to, EventMask::NO_EVENT, message)
            .map(|_| ())
            .and_then(|()| conn.flush());
        if let Err(err) = sent {
            warn!("Failed to send an XDND message: {:?}", err);
        }
    }

    /// Tells the target where the pointer is, or has that wait for its answer.
    fn send_position(&mut self) {
        self.pos_waits = self.pos_pending;
        if self.pos_pending {
            return;
        }
        self.pos_pending = true;
        let [x, y] = [self.pos.0, self.pos.1].map(|at| at.clamp(0, u16::MAX.into()) as u32);
        let wish = self.wish.to_x(&self.atoms);
        self.send(
            self.atoms.XdndPosition,
            [self.source, 0, (x << 16) | y, CURRENT_TIME, wish],
        );
    }

    /// Has the target take it. False when it does not want it after all.
    fn send_drop(&mut self) -> bool {
        if self.action == DndAction::None {
            self.send(self.atoms.XdndLeave, [self.source, 0, 0, 0, 0]);
            return false;
        }
        self.sent_drop = true;
        self.send(self.atoms.XdndDrop, [self.source, 0, CURRENT_TIME, 0, 0]);
        true
    }
}

pub struct XwmActiveOffer {
    state: Arc<Mutex<XwmOfferState>>,
    source: Arc<dyn Source>,
}

impl XwmActiveOffer {
    /// The target says nothing any more. Before the drop the source goes on.
    fn end(&self) {
        let dropped = {
            let mut state = self.state.lock().unwrap();
            state.active = false;
            state.dropped
        };
        if dropped {
            self.source.cancel();
        }
    }
}

impl fmt::Debug for XwmActiveOffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("XwmActiveOffer")
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

/// Type implementing [`OfferData`](crate::input::dnd::OfferData) for XDND based DnD sources
#[derive(Debug)]
pub struct XwmOfferData<S: Source> {
    state: Arc<Mutex<XwmOfferState>>,
    source: Arc<S>,
}

impl<S: Source> XwmOfferData<S> {
    /// Whether the target has said yet that it takes something, or that it takes nothing
    pub fn is_answered(&self) -> bool {
        self.state.lock().unwrap().answered
    }

    /// What the target would do
    pub fn action(&self) -> DndAction {
        self.state.lock().unwrap().action
    }

    /// Asks the target for another action of those that the source can do. It is asked for a copy at first.
    pub fn choose_action(&self, action: DndAction) {
        let mut state = self.state.lock().unwrap();
        if state.active && !state.dropped && state.wish != action && state.supported_actions.contains(&action)
        {
            state.wish = action;
            state.send_position();
        }
    }

    /// Ends the offer for a target that has not finished it since the drop, and cancels the source
    pub fn give_up(&self) {
        let ends = {
            let mut state = self.state.lock().unwrap();
            let ends = state.active && state.dropped;
            state.active &= !ends;
            ends
        };
        if ends {
            self.source.cancel();
        }
    }
}

fn get_proxy_window(
    window: X11Window,
    conn: &impl ConnectionExt,
    atoms: &Atoms,
) -> Result<Option<X11Window>, ConnectionError> {
    if let Some(prop) = conn
        .get_property(false, window, atoms.XdndProxy, AtomEnum::WINDOW, 0, 1)?
        .reply_unchecked()?
    {
        if let Some(proxy) = prop.value32().and_then(|mut val| val.next()) {
            if let Some(prop) = conn
                .get_property(false, proxy, atoms.XdndProxy, AtomEnum::WINDOW, 0, 1)?
                .reply_unchecked()?
            {
                if let Some(verify) = prop.value32().and_then(|mut val| val.next()) {
                    if proxy == verify {
                        return Ok(Some(proxy));
                    }
                }
            }
        }
    }

    Ok(None)
}

impl<D: XwmHandler + SeatHandler> DndFocus<D> for X11Surface {
    type OfferData<S>
        = XwmOfferData<S>
    where
        S: Source;

    fn enter<S: Source>(
        &self,
        data: &mut D,
        _dh: &DisplayHandle,
        source: Arc<S>,
        seat: &Seat<D>,
        location: Point<f64, Logical>,
        _serial: &Serial,
    ) -> Option<Self::OfferData<S>> {
        let xwm_id = self.xwm_id().filter(|id| id.is_alive())?;
        let xwm = data.xwm_state(xwm_id);

        if source.is_client_local(&xwm_id) {
            if let Some(active_drag) = xwm.dnd.active_drag.as_mut() {
                trace!("XDND grab entered X11Surface, unmapping proxy");
                let mut drag_state = active_drag.state.lock().unwrap();
                if drag_state.mapped {
                    xwm.conn
                        .unmap_window(*active_drag.target)
                        .inspect_err(|err| warn!("Unable to unmap proxy dnd window: {}", err))
                        .ok()?;
                    let _ = xwm.conn.flush();
                    drag_state.mapped = false;
                }
            }

            None
        } else {
            trace!("Wayland dnd grab entered Xwayland surface, taking over XDND_SELECTION");
            if xwm.dnd.selection.owner != *xwm.dnd.selection.window {
                xwm.conn
                    .set_selection_owner(*xwm.dnd.selection.window, xwm.atoms.XdndSelection, CURRENT_TIME)
                    .inspect_err(|err| warn!("Failed to take X11 DND_SELECTION: {:?}", err))
                    .ok()?;
            }

            let proxy = get_proxy_window(self.window_id(), &xwm.conn, &self.atoms).ok()?;
            let proxy_or_window = proxy.unwrap_or(self.window_id());

            let prop = xwm
                .conn
                .get_property(false, proxy_or_window, self.atoms.XdndAware, AtomEnum::ANY, 0, 1)
                .ok()?
                .reply()
                .ok()?;
            if prop.type_ != AtomEnum::ATOM.into() {
                return None;
            }
            let client_ver = prop.value32()?.next()?;
            if client_ver < MIN_DND_VERSION {
                return None;
            }
            let version = client_ver.min(DND_VERSION);

            let metadata = source.metadata()?;
            let mime_types = atoms_from_mimes(&metadata.mime_types, &xwm.conn, &xwm.atoms)
                .inspect_err(|err| warn!("Failed to convert mime types: {:?}", err))
                .ok()?;

            let mut enter_data = [
                *xwm.dnd.selection.window,
                version << 24,
                AtomEnum::NONE.into(),
                AtomEnum::NONE.into(),
                AtomEnum::NONE.into(),
            ];
            for (i, mime_type) in mime_types.iter().take(3).enumerate() {
                enter_data[i + 2] = *mime_type;
            }

            if mime_types.len() > 3 {
                enter_data[1] |= 1;
                xwm.conn
                    .change_property32(
                        PropMode::REPLACE,
                        *xwm.dnd.selection.window,
                        self.atoms.XdndTypeList,
                        AtomEnum::ATOM,
                        &mime_types,
                    )
                    .inspect_err(|err| warn!("Failed to update DND_TYPE_LIST: {:?}", err))
                    .ok()?;
            } else {
                xwm.conn
                    .delete_property(*xwm.dnd.selection.window, self.atoms.XdndTypeList)
                    .inspect_err(|err| warn!("Failed to update DND_TYPE_LIST: {:?}", err))
                    .ok()?;
            }
            xwm.dnd.selection.mime_types = metadata.mime_types;

            trace!("Sending XdndEnter: {:?}", enter_data);
            xwm.conn
                .send_event(
                    false,
                    proxy_or_window,
                    EventMask::NO_EVENT,
                    ClientMessageEvent::new(32, self.window_id(), self.atoms.XdndEnter, enter_data),
                )
                .inspect_err(|err| warn!("Failed to send DND_ENTER event: {:?}", err))
                .ok()?;

            // The target of the drop before has not said that it is done.
            if let Some(before) = xwm.dnd.active_offer.take() {
                before.end();
            }
            let wish = [DndAction::Copy]
                .into_iter()
                .chain(metadata.dnd_actions.iter().copied());
            let wish = wish
                .into_iter()
                .find(|action| metadata.dnd_actions.contains(action));
            let mut offer = XwmOfferData {
                state: Arc::new(Mutex::new(XwmOfferState {
                    conn: Arc::downgrade(&xwm.conn),
                    atoms: xwm.atoms,
                    source: *xwm.dnd.selection.window,
                    target: self.window_id(),
                    proxy,
                    version,
                    supported_actions: metadata.dnd_actions,
                    wish: wish.unwrap_or_default(),
                    action: DndAction::None,
                    pos: (0, 0),
                    pos_pending: false,
                    pos_waits: false,
                    answered: false,
                    client_accepts: false,
                    active: true,
                    dropped: false,
                    sent_drop: false,
                })),
                source,
            };
            xwm.dnd.active_offer = Some(XwmActiveOffer {
                state: offer.state.clone(),
                source: offer.source.clone(),
            });

            DndFocus::motion(self, data, Some(&mut offer), seat, location, InputTime::now());
            Some(offer)
        }
    }

    fn motion<S: Source>(
        &self,
        data: &mut D,
        offer: Option<&mut XwmOfferData<S>>,
        _seat: &Seat<D>,
        location: Point<f64, Logical>,
        _time: InputTime,
    ) {
        let Some(offer) = offer else { return };
        let Some(xwm_id) = self.xwm_id().filter(|id| id.is_alive()) else {
            return;
        };
        let scale = data.xwm_state(xwm_id).client_scale.load(Ordering::Acquire);
        let location =
            (self.last_configure().loc + location.to_i32_round()).to_client_precise_round::<_, i32>(scale);
        let mut state = offer.state.lock().unwrap();
        if !state.dropped {
            state.pos = (location.x, location.y);
            state.send_position();
        }
    }

    fn leave<S: Source>(&self, data: &mut D, offer: Option<&mut XwmOfferData<S>>, _seat: &Seat<D>) {
        let Some(xwm_id) = self.xwm_id().filter(|id| id.is_alive()) else {
            return;
        };
        let Some(offer) = offer else {
            trace!("XDND grab left X11Surface, remapping proxy");
            if let Err(err) = data.xwm_state(xwm_id).show_dnd_proxy() {
                warn!("Unable to map proxy dnd window: {}", err);
            }

            return;
        };

        let mut state = offer.state.lock().unwrap();
        if !state.dropped {
            state.active = false;
            state.send(state.atoms.XdndLeave, [state.source, 0, 0, 0, 0]);
            data.xwm_state(xwm_id).dnd.active_offer = None;
        }
    }

    fn drop<S: Source>(&self, data: &mut D, offer: Option<&mut XwmOfferData<S>>, _seat: &Seat<D>) {
        let Some(xwm_id) = self.xwm_id().filter(|id| id.is_alive()) else {
            return;
        };
        let Some(offer) = offer else {
            // An X client that drops on an X11 window tells that itself, and is to find that window and not ours.
            let dnd = &mut data.xwm_state(xwm_id).dnd;
            if dnd
                .active_drag
                .as_ref()
                .is_some_and(|drag| !drag.state.lock().unwrap().mapped)
            {
                dnd.active_drag = None;
                dnd.xdnd_active.store(false, Ordering::Release);
            }
            return;
        };
        if !offer.validated() {
            return;
        }
        let mut state = offer.state.lock().unwrap();
        state.dropped = true;
        // With a place that it has not answered yet, it hears of the drop after that.
        if !state.pos_pending {
            state.send_drop();
        }
    }
}

impl<S: Source> OfferData for XwmOfferData<S> {
    fn disable(&self) {
        let mut state = self.state.lock().unwrap();
        // One that was dropped has its end to come.
        state.active &= state.dropped;
    }

    fn drop(&self) {
        self.state.lock().unwrap().dropped = true;
    }

    fn validated(&self) -> bool {
        let state = self.state.lock().unwrap();
        state.active && state.action != DndAction::None
    }
}
