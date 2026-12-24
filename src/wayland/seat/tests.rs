//! Injected text, seen from the focused client and from another one.

use std::{os::unix::net::UnixStream, sync::Arc};

use wayland_client::{
    Connection, Dispatch, EventQueue, QueueHandle, delegate_noop,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{wl_compositor, wl_keyboard, wl_registry, wl_seat, wl_surface},
};
use wayland_server::{
    Client, Display,
    backend::{ClientData, ClientId, DisconnectReason},
    protocol::wl_surface::WlSurface,
};

use crate::{
    backend::input::InputTime,
    input::{
        Seat, SeatHandler, SeatState,
        keyboard::{Keysym, XkbConfig},
    },
    utils::SERIAL_COUNTER,
    wayland::{
        compositor::{CompositorClientState, CompositorHandler, CompositorState},
        pointer_constraints::PointerConstraintsHandler,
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
    surfaces: Vec<WlSurface>,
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

impl PointerConstraintsHandler for Server {}
impl TextInputActivation for Server {}

crate::delegate_dispatch2!(Server);

/// The `wl_keyboard` events a client got, in order.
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

delegate_noop!(App: ignore wl_compositor::WlCompositor);
delegate_noop!(App: ignore wl_surface::WlSurface);
delegate_noop!(App: ignore wl_seat::WlSeat);

struct Peer {
    connection: Connection,
    queue: EventQueue<App>,
    app: App,
}

struct Fixture {
    display: Display<Server>,
    server: Server,
    seat: Seat<Server>,
    peers: Vec<Peer>,
}

impl Fixture {
    /// A server with a seat and two clients, which each have a surface and a keyboard.
    fn new() -> Self {
        let display = Display::<Server>::new().unwrap();
        let dh = display.handle();
        let mut server = Server {
            compositor: CompositorState::new::<Server>(&dh),
            seat_state: SeatState::new(),
            surfaces: Vec::new(),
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
        compositor.create_surface(&qh, ());
        let seat: wl_seat::WlSeat = globals.bind(&qh, 1..=7, ()).unwrap();
        seat.get_keyboard(&qh, ());
        self.peers.push(Peer {
            connection,
            queue,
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
