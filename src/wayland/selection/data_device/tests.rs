//! A paste of the compositor's own text while another client owns the selection, and what the two sides of a drag
//! hear of each other.

use std::{
    any::Any,
    io::{Read, Write, pipe},
    os::{fd::AsFd, unix::net::UnixStream},
    sync::Arc,
};

use wayland_client::{
    Connection, Dispatch, EventQueue, QueueHandle, WEnum, delegate_noop, event_created_child,
    globals::{GlobalList, GlobalListContents, registry_queue_init},
    protocol::{
        wl_compositor, wl_data_device,
        wl_data_device_manager::{self, DndAction as ClientAction},
        wl_data_offer, wl_data_source, wl_registry, wl_seat, wl_surface,
    },
};
use wayland_server::{
    Display,
    backend::{ClientData, ClientId, DisconnectReason},
    protocol::{wl_data_source::WlDataSource as ServerSource, wl_surface::WlSurface},
};

use super::*;
use crate::{
    input::{SeatState, keyboard::XkbConfig},
    utils::SERIAL_COUNTER,
    wayland::{
        compositor::{CompositorClientState, CompositorHandler, CompositorState},
        pointer_constraints::PointerConstraintsHandler,
        selection::SelectionSource,
        text_input::TextInputActivation,
    },
};

const MIME: &str = "text/plain;charset=utf-8";

fn name_of(action: ClientAction) -> String {
    action.iter_names().map(|(name, _)| name).collect()
}

#[derive(Default)]
struct ServerClientData(CompositorClientState);

impl ClientData for ServerClientData {
    fn disconnected(&self, _: ClientId, _: DisconnectReason) {}
}

struct Server {
    compositor: CompositorState,
    seat_state: SeatState<Self>,
    data_device: DataDeviceState,
    surfaces: Vec<WlSurface>,
    new_selections: usize,
    /// Whether a client can start a drag, and what it dragged.
    grab: Option<GrabType>,
    dragged: Option<ServerSource>,
    /// The action the user wants, by the keys.
    wanted: WlDndAction,
}

impl CompositorHandler for Server {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor
    }
    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        &client.get_data::<ServerClientData>().unwrap().0
    }
    fn new_surface(&mut self, surface: &WlSurface) {
        self.surfaces.push(surface.clone());
    }
    fn commit(&mut self, _: &WlSurface) {}
}

impl SeatHandler for Server {
    type KeyboardFocus = WlSurface;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;
    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.seat_state
    }
}

impl SelectionHandler for Server {
    type SelectionUserData = &'static str;

    fn new_selection(&mut self, _: SelectionTarget, _: Option<SelectionSource>, _: Seat<Self>) {
        self.new_selections += 1;
    }
    fn send_selection(
        &mut self,
        _: SelectionTarget,
        _: String,
        fd: OwnedFd,
        _: Seat<Self>,
        text: &&'static str,
    ) {
        std::fs::File::from(fd).write_all(text.as_bytes()).unwrap();
    }
}

impl DataDeviceHandler for Server {
    fn data_device_state(&mut self) -> &mut DataDeviceState {
        &mut self.data_device
    }
    fn action_choice(&mut self, available: WlDndAction, preferred: WlDndAction) -> WlDndAction {
        let wanted = self.wanted & available;
        if wanted.is_empty() {
            default_action_chooser(available, preferred)
        } else {
            wanted
        }
    }
}

impl WaylandDndGrabHandler for Server {
    fn dnd_grab(&mut self, _: &WlSurface, _: &Seat<Self>, _: Serial) -> Option<GrabType> {
        self.grab
    }
    fn dnd_requested<S: Source>(
        &mut self,
        source: S,
        _: WlSurface,
        _: Option<WlSurface>,
        _: Seat<Self>,
        _: Serial,
        _: GrabType,
    ) {
        let source: Box<dyn Any> = Box::new(source);
        self.dragged = source.downcast().ok().map(|source| *source);
    }
}
impl PointerConstraintsHandler for Server {}
impl TextInputActivation for Server {}

crate::delegate_dispatch2!(Server);

/// A client that offers "copied" when it owns the selection, and ignores offers for that long as
/// GTK, Qt and Chromium do.
#[derive(Default)]
struct App {
    source: Option<wl_data_source::WlDataSource>,
    selection: Option<wl_data_offer::WlDataOffer>,
    selections: usize,
    cancelled: bool,
    /// Offered by the drag that is over it.
    dragged: Option<wl_data_offer::WlDataOffer>,
    /// What its source heard, and what its offer did.
    heard: Vec<String>,
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for App {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_data_device::WlDataDevice, ()> for App {
    fn event(
        app: &mut Self,
        _: &wl_data_device::WlDataDevice,
        event: wl_data_device::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_data_device::Event::Selection { id } = event {
            app.selections += 1;
            if app.source.is_none() {
                app.selection = id;
            }
        } else if let wl_data_device::Event::Enter { id, .. } = event {
            app.dragged = id;
        }
    }

    event_created_child!(App, wl_data_device::WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (wl_data_offer::WlDataOffer, ()),
    ]);
}

impl Dispatch<wl_data_source::WlDataSource, ()> for App {
    fn event(
        app: &mut Self,
        source: &wl_data_source::WlDataSource,
        event: wl_data_source::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        app.heard.push(match &event {
            wl_data_source::Event::Target { mime_type } => format!("target {}", mime_type.is_some()),
            wl_data_source::Event::Action {
                dnd_action: WEnum::Value(action),
            } => name_of(*action),
            wl_data_source::Event::Cancelled => "cancelled".into(),
            wl_data_source::Event::DndFinished => "finished".into(),
            wl_data_source::Event::DndDropPerformed => "dropped".into(),
            _ => "other".into(),
        });
        match event {
            wl_data_source::Event::Send { fd, .. } => {
                std::fs::File::from(fd).write_all(b"copied").unwrap();
            }
            wl_data_source::Event::Cancelled => {
                app.cancelled = true;
                app.source.take_if(|own| own == source);
            }
            _ => {}
        }
    }
}

delegate_noop!(App: ignore wl_compositor::WlCompositor);
delegate_noop!(App: ignore wl_surface::WlSurface);
delegate_noop!(App: ignore wl_seat::WlSeat);
delegate_noop!(App: ignore wl_data_device_manager::WlDataDeviceManager);

impl Dispatch<wl_data_offer::WlDataOffer, ()> for App {
    fn event(
        app: &mut Self,
        _: &wl_data_offer::WlDataOffer,
        event: wl_data_offer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_data_offer::Event::Action {
            dnd_action: WEnum::Value(action),
        } = event
        {
            app.heard.push(name_of(action));
        }
    }
}

struct Peer {
    connection: Connection,
    queue: EventQueue<App>,
    globals: GlobalList,
    surface: wl_surface::WlSurface,
    device: wl_data_device::WlDataDevice,
    app: App,
}

struct Fixture {
    display: Display<Server>,
    server: Server,
    seat: Seat<Server>,
    peers: Vec<Peer>,
}

impl Fixture {
    /// A server with a seat and two clients, which each have a surface.
    fn new() -> Self {
        let display = Display::<Server>::new().unwrap();
        let dh = display.handle();
        let mut server = Server {
            compositor: CompositorState::new::<Server>(&dh),
            seat_state: SeatState::new(),
            data_device: DataDeviceState::new::<Server>(&dh),
            surfaces: Vec::new(),
            new_selections: 0,
            grab: Some(GrabType::Pointer),
            dragged: None,
            wanted: WlDndAction::empty(),
        };
        let mut seat = server.seat_state.new_wl_seat(&dh, "seat0");
        seat.add_keyboard(XkbConfig::default(), 600, 25).unwrap();
        let mut this = Self {
            display,
            server,
            seat,
            peers: Vec::new(),
        };
        this.connect();
        this.connect();
        this
    }

    fn connect(&mut self) {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let data = Arc::new(ServerClientData::default());
        self.display.handle().insert_client(ours, data).unwrap();
        let connection = Connection::from_socket(theirs).unwrap();
        let connecting = std::thread::spawn({
            let connection = connection.clone();
            move || registry_queue_init::<App>(&connection).unwrap()
        });
        while !connecting.is_finished() {
            self.display.dispatch_clients(&mut self.server).unwrap();
            self.display.flush_clients().unwrap();
            std::thread::yield_now();
        }
        let (globals, queue) = connecting.join().unwrap();
        let qh = queue.handle();
        let compositor: wl_compositor::WlCompositor = globals.bind(&qh, 1..=6, ()).unwrap();
        let surface = compositor.create_surface(&qh, ());
        let manager: wl_data_device_manager::WlDataDeviceManager = globals.bind(&qh, 3..=3, ()).unwrap();
        let seat: wl_seat::WlSeat = globals.bind(&qh, 1..=1, ()).unwrap();
        let device = manager.get_data_device(&seat, &qh, ());
        self.peers.push(Peer {
            connection,
            queue,
            globals,
            surface,
            device,
            app: App::default(),
        });
        self.roundtrip();
    }

    /// Everything the clients sent reaches the server, and what that caused reaches them.
    fn roundtrip(&mut self) {
        for peer in &self.peers {
            peer.connection.flush().unwrap();
        }
        self.display.dispatch_clients(&mut self.server).unwrap();
        self.display.flush_clients().unwrap();
        for peer in &mut self.peers {
            if let Some(guard) = peer.queue.prepare_read() {
                // Nothing to read is not an error here.
                let _ = guard.read();
            }
            peer.queue.dispatch_pending(&mut peer.app).unwrap();
        }
    }

    fn focus(&mut self, peer: usize) {
        let surface = self.server.surfaces[peer].clone();
        set_data_device_focus(&self.display.handle(), &self.seat, surface.client());
        let keyboard = self.seat.get_keyboard().unwrap();
        keyboard.set_focus(&mut self.server, Some(surface), SERIAL_COUNTER.next_serial());
        self.roundtrip();
    }

    fn copy(&mut self, peer: usize) {
        let peer = &mut self.peers[peer];
        let qh = peer.queue.handle();
        let manager: wl_data_device_manager::WlDataDeviceManager = peer.globals.bind(&qh, 3..=3, ()).unwrap();
        let source = manager.create_data_source(&qh, ());
        source.offer(MIME.into());
        peer.device.set_selection(Some(&source), 0);
        peer.app.source = Some(source);
        self.roundtrip();
    }

    fn paste(&mut self, peer: usize) -> String {
        if self.peers[peer].app.source.is_some() {
            return "copied".into();
        }
        let (mut read, write) = pipe().unwrap();
        let offer = self.peers[peer]
            .app
            .selection
            .as_ref()
            .expect("no selection offered");
        offer.receive(MIME.into(), write.as_fd());
        self.peers[peer].connection.flush().unwrap();
        drop(write);
        // To the server, and from there to the client that owns the selection.
        self.roundtrip();
        self.roundtrip();
        let mut text = String::new();
        read.read_to_string(&mut text).unwrap();
        text
    }
}

#[test]
fn paste_leaves_the_selection_to_its_owner() {
    let mut f = Fixture::new();
    let dh = f.display.handle();
    let (owner, app) = (0, 1);
    f.focus(owner);
    f.copy(owner);
    f.focus(app);
    assert_eq!(f.paste(app), "copied");

    assert!(offer_data_device_paste(&dh, &f.seat, vec![MIME.into()], "🦀"));
    f.roundtrip();
    assert_eq!(f.paste(app), "🦀");
    end_data_device_paste(&dh, &f.seat);
    f.roundtrip();
    assert_eq!(f.paste(app), "copied");

    assert!(!f.peers[owner].app.cancelled);
    assert_eq!(f.server.new_selections, 1);
    assert_eq!(f.peers[app].app.selections, 3);
}

#[test]
fn focus_change_ends_a_paste() {
    let mut f = Fixture::new();
    let dh = f.display.handle();
    let (owner, app) = (0, 1);
    f.focus(owner);
    f.copy(owner);
    f.focus(app);
    assert!(offer_data_device_paste(&dh, &f.seat, vec![MIME.into()], "🦀"));
    f.focus(owner);
    f.focus(app);
    assert_eq!(f.paste(app), "copied");
}

#[test]
fn another_surface_of_the_same_client_ends_a_paste() {
    let mut f = Fixture::new();
    let dh = f.display.handle();
    let (owner, app) = (0, 1);
    f.focus(owner);
    f.copy(owner);
    f.focus(app);
    assert!(offer_data_device_paste(&dh, &f.seat, vec![MIME.into()], "🦀"));
    f.focus(app);
    assert_eq!(f.paste(app), "copied");
}

#[test]
fn copy_ends_a_paste_that_was_never_read() {
    let mut f = Fixture::new();
    let dh = f.display.handle();
    let app = 1;
    f.focus(app);
    assert!(offer_data_device_paste(&dh, &f.seat, vec![MIME.into()], "🦀"));
    f.copy(app);
    let selections = f.peers[app].app.selections;
    end_data_device_paste(&dh, &f.seat);
    f.roundtrip();
    assert_eq!(f.peers[app].app.selections, selections, "the paste was still on");
}

#[test]
fn owner_of_the_selection_is_offered_no_paste() {
    let mut f = Fixture::new();
    let dh = f.display.handle();
    let (owner, app) = (0, 1);
    f.focus(owner);
    f.copy(owner);
    let selections = f.peers[owner].app.selections;
    assert!(!offer_data_device_paste(&dh, &f.seat, vec![MIME.into()], "🦀"));
    f.roundtrip();
    assert_eq!(f.peers[owner].app.selections, selections);

    // Once another client has copied, it takes offers again.
    f.focus(app);
    f.copy(app);
    f.focus(owner);
    assert!(offer_data_device_paste(&dh, &f.seat, vec![MIME.into()], "🦀"));
    f.roundtrip();
    assert_eq!(f.paste(owner), "🦀");
}

#[test]
fn paste_needs_a_focused_client() {
    let f = Fixture::new();
    assert!(!offer_data_device_paste(
        &f.display.handle(),
        &f.seat,
        vec![MIME.into()],
        "🦀"
    ));
}

/// The first client drags something that can be copied and moved, over the second one's surface.
struct Dragging {
    f: Fixture,
    offer: WlOfferData<ServerSource>,
}

impl Dragging {
    fn new() -> Self {
        Self::of(Fixture::new())
    }

    fn of(mut f: Fixture) -> Self {
        f.focus(0);
        f.start_drag();
        let source = Arc::new(f.server.dragged.take().unwrap());
        let (dh, target) = (f.display.handle(), f.server.surfaces[1].clone());
        let serial = SERIAL_COUNTER.next_serial();
        let offer = DndFocus::enter(
            &target,
            &mut f.server,
            &dh,
            source,
            &f.seat,
            (3., 4.).into(),
            &serial,
        );
        f.roundtrip();
        f.peers[0].app.heard.clear();
        Self {
            f,
            offer: offer.unwrap(),
        }
    }

    /// The target takes it.
    fn accept(&mut self, preferred: ClientAction) {
        let offer = self.f.peers[1].app.dragged.clone().unwrap();
        offer.accept(0, Some(MIME.into()));
        offer.set_actions(ClientAction::Copy | ClientAction::Move, preferred);
        self.f.roundtrip();
    }

    fn drop(&mut self) {
        assert!(self.offer.validated());
        self.offer.drop();
        self.f.roundtrip();
    }

    /// What the source has heard since the last time.
    fn heard(&mut self) -> Vec<String> {
        self.f.roundtrip();
        std::mem::take(&mut self.f.peers[0].app.heard)
    }
}

impl Fixture {
    /// Has the target hear of everything twice, as an app with two toolkits in it does.
    fn add_device(&mut self) {
        let peer = &self.peers[1];
        let qh = peer.queue.handle();
        let manager: wl_data_device_manager::WlDataDeviceManager = peer.globals.bind(&qh, 3..=3, ()).unwrap();
        let seat: wl_seat::WlSeat = peer.globals.bind(&qh, 1..=1, ()).unwrap();
        manager.get_data_device(&seat, &qh, ());
        self.roundtrip();
    }

    fn start_drag(&mut self) {
        let peer = &self.peers[0];
        let qh = peer.queue.handle();
        let manager: wl_data_device_manager::WlDataDeviceManager = peer.globals.bind(&qh, 3..=3, ()).unwrap();
        let source = manager.create_data_source(&qh, ());
        source.offer(MIME.into());
        source.set_actions(ClientAction::Copy | ClientAction::Move);
        peer.device.start_drag(Some(&source), &peer.surface, None, 1);
        self.roundtrip();
    }
}

#[test]
fn a_source_hears_what_its_target_takes() {
    let mut drag = Dragging::new();
    assert_eq!(
        (drag.offer.is_answered(), drag.offer.action()),
        (false, DndAction::None)
    );
    drag.accept(ClientAction::Move);
    assert_eq!(
        (drag.offer.is_answered(), drag.offer.action()),
        (true, DndAction::Move)
    );
    assert_eq!(drag.heard(), ["target true", "Move"]);
    let offer = drag.f.peers[1].app.dragged.clone().unwrap();
    offer.accept(0, None);
    drag.f.roundtrip();
    assert_eq!(drag.heard(), ["target false"]);
    assert!(!drag.offer.validated());
}

#[test]
fn another_key_is_another_action_for_both() {
    let mut drag = Dragging::new();
    drag.f.server.wanted = WlDndAction::Copy;
    drag.offer.choose_action(&mut drag.f.server);
    assert!(drag.heard().is_empty(), "the target has not said what it can do");
    drag.f.server.wanted = WlDndAction::empty();
    drag.accept(ClientAction::Move);
    drag.heard();
    drag.f.peers[1].app.heard.clear();
    for (wanted, action) in [(WlDndAction::Copy, "Copy"), (WlDndAction::empty(), "Move")] {
        drag.f.server.wanted = wanted;
        for _ in 0..2 {
            drag.offer.choose_action(&mut drag.f.server);
        }
        assert_eq!(drag.heard(), [action]);
        assert_eq!(std::mem::take(&mut drag.f.peers[1].app.heard), [action]);
    }
}

#[test]
fn after_the_drop_the_target_alone_chooses() {
    let mut drag = Dragging::new();
    drag.accept(ClientAction::Move);
    drag.drop();
    drag.heard();
    drag.f.server.wanted = WlDndAction::Move;
    let offer = drag.f.peers[1].app.dragged.clone().unwrap();
    offer.set_actions(ClientAction::Copy | ClientAction::Move, ClientAction::Copy);
    offer.finish();
    assert_eq!(drag.heard(), ["Copy", "finished"]);
}

#[test]
fn nothing_is_finished_before_the_drop() {
    let mut drag = Dragging::new();
    drag.accept(ClientAction::Move);
    drag.heard();
    let offer = drag.f.peers[1].app.dragged.clone().unwrap();
    offer.finish();
    drag.f.peers[1].connection.flush().unwrap();
    drag.f.display.dispatch_clients(&mut drag.f.server).unwrap();
    drag.f.display.flush_clients().unwrap();
    drag.f.peers.truncate(1);
    assert!(drag.heard().is_empty());
}

#[test]
fn a_target_that_goes_after_the_drop_cancels_once() {
    for by_destroying in [false, true] {
        let mut drag = Dragging::new();
        drag.accept(ClientAction::Move);
        drag.drop();
        drag.heard();
        if by_destroying {
            drag.f.peers[1].app.dragged.take().unwrap().destroy();
            drag.f.roundtrip();
        }
        drag.f.peers.truncate(1);
        assert_eq!(drag.heard(), ["cancelled"], "{by_destroying}");
        drag.offer.give_up();
        assert!(drag.heard().is_empty());
    }
}

#[test]
fn a_target_can_be_given_up_until_it_has_finished() {
    for finishes in [false, true] {
        let mut drag = Dragging::new();
        drag.accept(ClientAction::Copy);
        drag.offer.give_up();
        assert!(
            !drag.heard().contains(&"cancelled".into()),
            "it is not dropped yet"
        );
        let mut f = Fixture::new();
        f.add_device();
        let mut drag = Dragging::of(f);
        drag.accept(ClientAction::Copy);
        drag.drop();
        let offer = drag.f.peers[1].app.dragged.clone().unwrap();
        if finishes {
            offer.finish();
        }
        drag.heard();
        drag.offer.give_up();
        drag.offer.give_up();
        assert_eq!(drag.heard().len(), usize::from(!finishes));
        offer.destroy();
        assert!(drag.heard().is_empty());
    }
}

#[test]
fn a_client_without_a_data_device_takes_nothing() {
    let mut f = Fixture::new();
    f.focus(0);
    f.peers[1].device.release();
    f.start_drag();
    let source = Arc::new(f.server.dragged.take().unwrap());
    let (dh, target) = (f.display.handle(), f.server.surfaces[1].clone());
    let serial = SERIAL_COUNTER.next_serial();
    let offer = DndFocus::enter(
        &target,
        &mut f.server,
        &dh,
        source,
        &f.seat,
        (3., 4.).into(),
        &serial,
    )
    .unwrap();
    assert!(!offer.is_heard() && !offer.validated());
}

#[test]
fn a_drag_that_is_denied_is_over() {
    let mut f = Fixture::new();
    f.server.grab = None;
    f.start_drag();
    assert!(f.server.dragged.is_none());
    assert_eq!(f.peers[0].app.heard, ["cancelled"]);
}
