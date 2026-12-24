//! What clients see of injected text and of a cancelled touch, and which of them can copy.

use std::{os::unix::net::UnixStream, sync::Arc};

use wayland_client::{
    Connection, Dispatch, EventQueue, QueueHandle, delegate_noop, event_created_child,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{
        wl_compositor, wl_data_device, wl_data_device_manager, wl_data_offer, wl_data_source, wl_keyboard,
        wl_registry, wl_seat, wl_surface, wl_touch,
    },
};
use wayland_server::{
    Client, Display,
    backend::{ClientData, ClientId, DisconnectReason},
    protocol::wl_surface::WlSurface,
};

use crate::{
    backend::input::{InputTime, KeyState},
    input::{
        Seat, SeatHandler, SeatState,
        dnd::{DnDGrab, DndGrabHandler},
        keyboard::{FilterResult, Keysym, XkbConfig},
        touch::{DownEvent, GrabStartData, MotionEvent, UpEvent},
    },
    utils::{SERIAL_COUNTER, Serial},
    wayland::{
        compositor::{CompositorClientState, CompositorHandler, CompositorState},
        pointer_constraints::PointerConstraintsHandler,
        selection::{
            SelectionHandler, SelectionSource, SelectionTarget,
            data_device::{DataDeviceHandler, DataDeviceState, WaylandDndGrabHandler},
        },
        text_input::TextInputActivation,
    },
};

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
    /// What was copied, by the first type of each.
    copied: Vec<String>,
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
    type SelectionUserData = ();
    fn new_selection(&mut self, _: SelectionTarget, source: Option<SelectionSource>, _: Seat<Self>) {
        self.copied
            .extend(source.and_then(|source| source.mime_types().into_iter().next()));
    }
}

impl DataDeviceHandler for Server {
    fn data_device_state(&mut self) -> &mut DataDeviceState {
        &mut self.data_device
    }
}

impl DndGrabHandler for Server {}
impl WaylandDndGrabHandler for Server {}
impl PointerConstraintsHandler for Server {}
impl TextInputActivation for Server {}

crate::delegate_dispatch2!(Server);

/// The `wl_keyboard` and `wl_touch` events a client got, in order.
#[derive(Default)]
struct App(Vec<&'static str>);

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

impl Dispatch<wl_keyboard::WlKeyboard, ()> for App {
    fn event(
        app: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use wl_keyboard::Event;
        app.0.push(match event {
            Event::Keymap { .. } => "keymap",
            Event::Modifiers { .. } => "modifiers",
            Event::Key { .. } => "key",
            _ => return,
        });
    }
}

impl Dispatch<wl_touch::WlTouch, ()> for App {
    fn event(
        app: &mut Self,
        _: &wl_touch::WlTouch,
        event: wl_touch::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use wl_touch::Event;
        app.0.push(match event {
            Event::Down { .. } => "down",
            Event::Up { .. } => "up",
            Event::Motion { .. } => "motion",
            Event::Frame => "frame",
            Event::Cancel => "cancel",
            _ => return,
        });
    }
}

impl Dispatch<wl_data_device::WlDataDevice, ()> for App {
    fn event(
        _: &mut Self,
        _: &wl_data_device::WlDataDevice,
        _: wl_data_device::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }

    event_created_child!(App, wl_data_device::WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (wl_data_offer::WlDataOffer, ()),
    ]);
}

delegate_noop!(App: ignore wl_data_device_manager::WlDataDeviceManager);
delegate_noop!(App: ignore wl_data_offer::WlDataOffer);
delegate_noop!(App: ignore wl_data_source::WlDataSource);
delegate_noop!(App: ignore wl_compositor::WlCompositor);
delegate_noop!(App: ignore wl_surface::WlSurface);
delegate_noop!(App: ignore wl_seat::WlSeat);

struct Peer {
    connection: Connection,
    queue: EventQueue<App>,
    data: (
        wl_data_device_manager::WlDataDeviceManager,
        wl_data_device::WlDataDevice,
    ),
    app: App,
}

struct Fixture {
    display: Display<Server>,
    server: Server,
    seat: Seat<Server>,
    peers: Vec<Peer>,
}

impl Fixture {
    /// A server with a seat and two clients, which each have a surface, a keyboard and a touch.
    fn new() -> Self {
        let display = Display::<Server>::new().unwrap();
        let dh = display.handle();
        let mut server = Server {
            compositor: CompositorState::new::<Server>(&dh),
            seat_state: SeatState::new(),
            data_device: DataDeviceState::new::<Server>(&dh),
            surfaces: Vec::new(),
            copied: Vec::new(),
        };
        let mut seat = server.seat_state.new_wl_seat(&dh, "seat0");
        seat.add_keyboard(XkbConfig::default(), 600, 25).unwrap();
        seat.add_touch();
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
        compositor.create_surface(&qh, ());
        let seat: wl_seat::WlSeat = globals.bind(&qh, 1..=7, ()).unwrap();
        seat.get_keyboard(&qh, ());
        seat.get_touch(&qh, ());
        let manager: wl_data_device_manager::WlDataDeviceManager = globals.bind(&qh, 1..=3, ()).unwrap();
        let device = manager.get_data_device(&seat, &qh, ());
        self.peers.push(Peer {
            connection,
            queue,
            data: (manager, device),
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

    fn events(&mut self, peer: usize) -> Vec<&'static str> {
        std::mem::take(&mut self.peers[peer].app.0)
    }
}

impl Fixture {
    fn focus(&mut self, peer: usize) {
        let surface = self.server.surfaces[peer].clone();
        let keyboard = self.seat.get_keyboard().unwrap();
        keyboard.set_focus(&mut self.server, Some(surface), SERIAL_COUNTER.next_serial());
    }

    /// The serial that the client with the keyboard is told with a key.
    fn press(&mut self) -> Serial {
        let keyboard = self.seat.get_keyboard().unwrap();
        let mut last = None;
        for state in [KeyState::Released, KeyState::Pressed] {
            let serial = SERIAL_COUNTER.next_serial();
            keyboard.input::<(), _>(
                &mut self.server,
                54u32.into(),
                state,
                serial,
                InputTime::now(),
                |_, _, _| FilterResult::Forward,
            );
            last = Some(serial);
        }
        last.unwrap()
    }

    fn copy(&mut self, peer: usize, what: &str, serial: Serial) {
        let Peer { queue, data, .. } = &self.peers[peer];
        let source = data.0.create_data_source(&queue.handle(), ());
        source.offer(what.into());
        data.1.set_selection(Some(&source), serial.into());
        self.roundtrip();
    }
}

#[test]
fn a_client_that_lost_the_keyboard_still_copies_what_it_was_asked_to() {
    let mut f = Fixture::new();
    f.focus(0);
    let asked = f.press();
    f.focus(1);
    f.copy(0, "late", asked);
    assert_eq!(f.server.copied, ["late"]);
    // Once for each time.
    f.copy(0, "again", asked);
    assert_eq!(f.server.copied, ["late"]);
}

#[test]
fn a_late_copy_may_name_a_later_event_than_the_key() {
    let mut f = Fixture::new();
    f.focus(0);
    f.press();
    let left = SERIAL_COUNTER.next_serial();
    f.focus(1);
    f.copy(0, "late", left);
    assert_eq!(f.server.copied, ["late"]);
    // The key has been answered, whatever is named.
    f.copy(0, "again", SERIAL_COUNTER.next_serial());
    assert_eq!(f.server.copied, ["late"]);

    // Nor does it make an old key newer than what was copied since.
    let mut f = Fixture::new();
    f.focus(0);
    f.press();
    f.focus(1);
    let second = f.press();
    f.copy(1, "newer", second);
    f.copy(0, "older", SERIAL_COUNTER.next_serial());
    assert_eq!(f.server.copied, ["newer"]);
}

#[test]
fn a_client_that_had_the_keyboard_and_no_input_copies_nothing_late() {
    let mut f = Fixture::new();
    f.focus(0);
    let left = SERIAL_COUNTER.next_serial();
    f.focus(1);
    f.copy(0, "sneaky", left);
    assert!(f.server.copied.is_empty());
}

#[test]
fn a_finger_asks_as_well_as_a_key() {
    let mut f = Fixture::new();
    f.focus(1);
    let touch = f.seat.get_touch().unwrap();
    let focus = Some((f.server.surfaces[0].clone(), (0., 0.).into()));
    let serial = SERIAL_COUNTER.next_serial();
    let down = DownEvent {
        slot: Some(0).into(),
        location: (5., 5.).into(),
        serial,
        time: InputTime::now(),
    };
    touch.down(&mut f.server, focus, &down);
    f.copy(0, "touched", serial);
    assert_eq!(f.server.copied, ["touched"]);
}

#[test]
fn a_late_copy_does_not_replace_a_newer_one() {
    let mut f = Fixture::new();
    f.focus(0);
    let first = f.press();
    f.focus(1);
    let second = f.press();
    f.copy(1, "newer", second);
    f.copy(0, "older", first);
    assert_eq!(f.server.copied, ["newer"]);

    // Two that are both late: the order of the keys counts.
    let mut f = Fixture::new();
    f.focus(0);
    let first = f.press();
    f.focus(1);
    let second = f.press();
    f.focus(0);
    let third = f.press();
    f.focus(1);
    f.copy(0, "first", first);
    f.focus(0);
    f.copy(1, "second", second);
    f.focus(1);
    f.copy(0, "third", third);
    f.focus(0);
    f.copy(1, "second again", second);
    assert_eq!(f.server.copied, ["first", "second", "third"]);
}

#[test]
fn a_client_without_the_keyboard_copies_nothing_with_a_serial_that_is_not_its_own() {
    let mut f = Fixture::new();
    f.focus(1);
    let theirs = f.press();
    for serial in [theirs, Serial::from(0), SERIAL_COUNTER.next_serial()] {
        f.copy(0, "sneaky", serial);
    }
    assert!(f.server.copied.is_empty());
}

#[test]
fn injected_text_reaches_the_focused_client_only() {
    let mut f = Fixture::new();
    let (focused, other) = (0, 1);
    let keyboard = f.seat.get_keyboard().unwrap();
    let surface = f.server.surfaces[focused].clone();
    keyboard.set_focus(&mut f.server, Some(surface), SERIAL_COUNTER.next_serial());
    f.roundtrip();
    assert_eq!(f.events(focused), ["keymap", "modifiers"]);
    assert_eq!(f.events(other), ["keymap"]);

    keyboard.inject_text_keysyms(&mut f.server, &[Keysym::from_char('🦀')], InputTime::now());
    f.roundtrip();
    assert_eq!(
        f.events(focused),
        ["keymap", "modifiers", "key", "key", "keymap", "modifiers"]
    );
    assert!(f.events(other).is_empty());
}

/// A finger that is held still on the first client's surface is cancelled, and nothing it does after that counts.
fn cancel_touch(during_a_drag: bool) {
    let mut f = Fixture::new();
    let touch = f.seat.get_touch().unwrap();
    let surface = f.server.surfaces[0].clone();
    let focus = Some((surface.clone(), (0., 0.).into()));
    let (slot, location, time) = (Some(0).into(), (5., 5.).into(), InputTime::now());
    let serial = SERIAL_COUNTER.next_serial();
    f.events(0);
    let down = DownEvent {
        slot,
        location,
        serial,
        time,
    };
    touch.down(&mut f.server, focus.clone(), &down);
    touch.frame(&mut f.server);
    f.roundtrip();
    assert_eq!(f.events(0), ["down", "frame"]);
    if during_a_drag {
        let start = GrabStartData {
            focus: focus.clone(),
            slot,
            location,
        };
        let grab = DnDGrab::new_touch(&f.display.handle(), start, surface, f.seat.clone());
        touch.set_grab(&mut f.server, grab, serial);
    }

    touch.cancel(&mut f.server);
    f.roundtrip();
    assert_eq!(f.events(0), ["cancel"]);
    assert!(!touch.is_grabbed());

    let location = (6., 6.).into();
    touch.motion(&mut f.server, focus, &MotionEvent { slot, location, time });
    touch.frame(&mut f.server);
    touch.up(&mut f.server, &UpEvent { slot, serial, time });
    touch.frame(&mut f.server);
    f.roundtrip();
    assert!(f.events(0).is_empty());
}

#[test]
fn a_cancelled_touch_is_over_for_the_client() {
    cancel_touch(false);
}

#[test]
fn a_cancelled_touch_is_over_for_the_client_that_drags_with_it() {
    cancel_touch(true);
}
