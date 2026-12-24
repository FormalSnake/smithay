//! What a client's commits do to its surfaces, and which object its mistakes are an error of.

use std::{
    os::{fd::AsFd, unix::net::UnixStream},
    sync::Arc,
};

use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{
        wl_buffer::WlBuffer, wl_compositor::WlCompositor, wl_output::Transform, wl_registry, wl_shm,
        wl_shm_pool::WlShmPool, wl_subcompositor::WlSubcompositor, wl_subsurface::WlSubsurface,
        wl_surface::WlSurface as ClientSurface,
    },
};
use wayland_protocols::{
    wp::{
        fractional_scale::v1::client::{
            wp_fractional_scale_manager_v1::{self, WpFractionalScaleManagerV1},
            wp_fractional_scale_v1::WpFractionalScaleV1,
        },
        viewporter::client::{
            wp_viewport::{self, WpViewport},
            wp_viewporter::{self, WpViewporter},
        },
    },
    xdg::shell::client::{
        xdg_positioner::{self, XdgPositioner},
        xdg_wm_base::XdgWmBase,
    },
};
use wayland_server::{
    Client, Display,
    backend::{ClientData, ClientId, DisconnectReason},
    protocol::{wl_buffer, wl_seat, wl_surface::WlSurface},
};

use super::{
    CompositorClientState, CompositorHandler, CompositorState, SubsurfaceCachedState, SurfaceAttributes,
    with_states,
};
use crate::{
    backend::renderer::utils::{RendererSurfaceState, on_commit_buffer_handler, with_renderer_surface_state},
    input::{SeatHandler, SeatState},
    utils::{Buffer, Logical, Point, Rectangle, Serial, Size},
    wayland::{
        buffer::BufferHandler,
        fractional_scale::{FractionalScaleHandler, FractionalScaleManagerState},
        pointer_constraints::PointerConstraintsHandler,
        shell::xdg::{PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState},
        shm::{ShmHandler, ShmState},
        viewporter::ViewporterState,
    },
};

#[derive(Default)]
struct ServerClientData(CompositorClientState);

impl ClientData for ServerClientData {
    fn disconnected(&self, _: ClientId, _: DisconnectReason) {}
}

struct Server {
    compositor: CompositorState,
    shell: XdgShellState,
    shm: ShmState,
    seats: SeatState<Self>,
    /// In the order the client made them.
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
    fn commit(&mut self, surface: &WlSurface) {
        on_commit_buffer_handler::<Self>(surface);
    }
}

impl BufferHandler for Server {
    fn buffer_destroyed(&mut self, _: &wl_buffer::WlBuffer) {}
}

impl ShmHandler for Server {
    fn shm_state(&self) -> &ShmState {
        &self.shm
    }
}

impl SeatHandler for Server {
    type KeyboardFocus = WlSurface;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;
    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.seats
    }
}

impl FractionalScaleHandler for Server {}
impl PointerConstraintsHandler for Server {}

impl XdgShellHandler for Server {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.shell
    }
    fn new_toplevel(&mut self, _: ToplevelSurface) {}
    fn new_popup(&mut self, _: PopupSurface, _: PositionerState) {}
    fn grab(&mut self, _: PopupSurface, _: wl_seat::WlSeat, _: Serial) {}
    fn reposition_request(&mut self, _: PopupSurface, _: PositionerState, _: u32) {}
}

crate::delegate_dispatch2!(Server);

struct App;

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

delegate_noop!(App: ignore WlBuffer);
delegate_noop!(App: ignore WlCompositor);
delegate_noop!(App: ignore wl_shm::WlShm);
delegate_noop!(App: ignore WlShmPool);
delegate_noop!(App: ignore WlSubcompositor);
delegate_noop!(App: ignore WlSubsurface);
delegate_noop!(App: ignore ClientSurface);
delegate_noop!(App: ignore WpFractionalScaleManagerV1);
delegate_noop!(App: ignore WpFractionalScaleV1);
delegate_noop!(App: ignore WpViewport);
delegate_noop!(App: ignore WpViewporter);
delegate_noop!(App: ignore XdgPositioner);
delegate_noop!(App: ignore XdgWmBase);

struct Fixture {
    display: Display<Server>,
    server: Server,
    connection: Connection,
    queue: EventQueue<App>,
    compositor: WlCompositor,
    subcompositor: WlSubcompositor,
    scales: WpFractionalScaleManagerV1,
    shell: XdgWmBase,
    shm: wl_shm::WlShm,
    viewporter: WpViewporter,
}

impl Fixture {
    fn new() -> Self {
        let mut display = Display::<Server>::new().unwrap();
        let dh = display.handle();
        let mut server = Server {
            compositor: CompositorState::new::<Server>(&dh),
            shell: XdgShellState::new::<Server>(&dh),
            shm: ShmState::new::<Server>(&dh, []),
            seats: SeatState::new(),
            surfaces: Vec::new(),
        };
        ViewporterState::new::<Server>(&dh);
        FractionalScaleManagerState::new::<Server>(&dh);

        let (ours, theirs) = UnixStream::pair().unwrap();
        display
            .handle()
            .insert_client(ours, Arc::new(ServerClientData::default()))
            .unwrap();
        let connection = Connection::from_socket(theirs).unwrap();
        let connecting = std::thread::spawn({
            let connection = connection.clone();
            move || registry_queue_init::<App>(&connection).unwrap()
        });
        while !connecting.is_finished() {
            display.dispatch_clients(&mut server).unwrap();
            display.flush_clients().unwrap();
            std::thread::yield_now();
        }
        let (globals, queue) = connecting.join().unwrap();
        let qh = queue.handle();
        Self {
            compositor: globals.bind(&qh, 1..=5, ()).unwrap(),
            subcompositor: globals.bind(&qh, 1..=1, ()).unwrap(),
            scales: globals.bind(&qh, 1..=1, ()).unwrap(),
            shell: globals.bind(&qh, 1..=1, ()).unwrap(),
            shm: globals.bind(&qh, 1..=1, ()).unwrap(),
            viewporter: globals.bind(&qh, 1..=1, ()).unwrap(),
            display,
            server,
            connection,
            queue,
        }
    }

    /// Everything the client sent reaches the server.
    fn sync(&mut self) {
        self.connection.flush().unwrap();
        self.display.dispatch_clients(&mut self.server).unwrap();
        self.display.flush_clients().unwrap();
    }

    /// The error the server ended the client with: its code and the interface of the object it is of.
    fn error(&mut self) -> Option<(u32, String)> {
        self.sync();
        if let Some(guard) = self.queue.prepare_read() {
            // Nothing to read is not an error here.
            let _ = guard.read();
        }
        let _ = self.queue.dispatch_pending(&mut App);
        self.connection
            .protocol_error()
            .map(|error| (error.code, error.object_interface))
    }

    fn surface(&self) -> ClientSurface {
        self.compositor.create_surface(&self.queue.handle(), ())
    }

    fn subsurface(&self, parent: &ClientSurface) -> (ClientSurface, WlSubsurface) {
        let surface = self.surface();
        let subsurface = self
            .subcompositor
            .get_subsurface(&surface, parent, &self.queue.handle(), ());
        (surface, subsurface)
    }

    fn buffer(&self, (width, height): (i32, i32)) -> WlBuffer {
        let size = width * height * 4;
        let file = rustix::fs::memfd_create("pixels", rustix::fs::MemfdFlags::CLOEXEC).unwrap();
        rustix::fs::ftruncate(&file, size as u64).unwrap();
        let qh = self.queue.handle();
        let pool = self.shm.create_pool(file.as_fd(), size, &qh, ());
        let buffer = pool.create_buffer(0, width, height, width * 4, wl_shm::Format::Xrgb8888, &qh, ());
        // The descriptor has to be sent before the file is closed.
        self.connection.flush().unwrap();
        buffer
    }

    /// Where the surface with this number is in its parent.
    fn location(&mut self, surface: usize) -> Point<i32, Logical> {
        self.sync();
        with_states(&self.server.surfaces[surface], |states| {
            states
                .cached_state
                .get::<SubsurfaceCachedState>()
                .current()
                .location
        })
    }

    fn picture<T>(&mut self, surface: usize, read: impl FnMut(&mut RendererSurfaceState) -> T) -> T {
        self.sync();
        with_renderer_surface_state(&self.server.surfaces[surface], read).unwrap()
    }
}

#[test]
fn an_anchor_rectangle_may_be_empty() {
    let mut f = Fixture::new();
    let positioner = f.shell.create_positioner(&f.queue.handle(), ());
    positioner.set_anchor_rect(3, 4, 0, 0);
    assert_eq!(f.error(), None);
    positioner.set_anchor_rect(3, 4, 5, -1);
    let interface = XdgPositioner::interface().name.to_string();
    assert_eq!(
        f.error(),
        Some((xdg_positioner::Error::InvalidInput as u32, interface))
    );
}

#[test]
fn a_subsurface_moves_with_the_commit_of_its_parent() {
    for sync in [true, false] {
        let mut f = Fixture::new();
        let root = f.surface();
        let (child, subsurface) = f.subsurface(&root);
        if !sync {
            subsurface.set_desync();
        }
        subsurface.set_position(3, 4);
        child.commit();
        assert_eq!(f.location(1), (0, 0).into(), "its own commit, sync: {sync}");
        root.commit();
        assert_eq!(f.location(1), (3, 4).into(), "sync: {sync}");

        // Without any commit of the subsurface.
        subsurface.set_position(5, 6);
        root.commit();
        assert_eq!(f.location(1), (5, 6).into(), "sync: {sync}");
    }
}

#[test]
fn a_subsurface_waits_for_a_parent_that_did_not_commit() {
    let mut f = Fixture::new();
    let root = f.surface();
    let (middle, _middle) = f.subsurface(&root);
    let (leaf, subsurface) = f.subsurface(&middle);
    subsurface.set_position(3, 4);
    leaf.commit();
    root.commit();
    assert_eq!(f.location(2), (0, 0).into());
    middle.commit();
    assert_eq!(f.location(2), (0, 0).into());
    root.commit();
    assert_eq!(f.location(2), (3, 4).into());
}

#[test]
fn what_a_subsurface_did_not_commit_is_not_shown() {
    let mut f = Fixture::new();
    let root = f.surface();
    let (child, _subsurface) = f.subsurface(&root);
    let scale = |f: &mut Fixture| {
        f.sync();
        with_states(&f.server.surfaces[1], |states| {
            states
                .cached_state
                .get::<SurfaceAttributes>()
                .current()
                .buffer_scale
        })
    };
    child.set_buffer_scale(2);
    root.commit();
    assert_eq!(scale(&mut f), 1);
    child.commit();
    assert_eq!(scale(&mut f), 1);
    root.commit();
    assert_eq!(scale(&mut f), 2);
}

#[test]
fn a_viewport_made_after_the_first_picture_is_checked() {
    let mut f = Fixture::new();
    let surface = f.surface();
    surface.attach(Some(&f.buffer((4, 2))), 0, 0);
    surface.commit();
    let viewport = f.viewporter.get_viewport(&surface, &f.queue.handle(), ());
    viewport.set_source(0., 0., 2., 1.);
    surface.commit();
    assert_eq!(f.error(), None);
    viewport.set_source(0., 0., 1.5, 1.);
    surface.commit();
    let interface = WpViewport::interface().name.to_string();
    assert_eq!(f.error(), Some((wp_viewport::Error::BadSize as u32, interface)));
}

#[test]
fn a_scale_or_transform_without_a_new_buffer_counts() {
    let mut f = Fixture::new();
    let surface = f.surface();
    surface.attach(Some(&f.buffer((4, 2))), 0, 0);
    surface.commit();
    assert_eq!(f.picture(0, |state| state.buffer_size()), Some((4, 2).into()));

    let all = Rectangle::from_size(Size::<i32, Buffer>::from((4, 2)));
    let mut change = |change: &dyn Fn(&ClientSurface), size: (i32, i32)| {
        let before = f.picture(0, |state| state.current_commit());
        change(&surface);
        surface.commit();
        f.picture(0, |state| {
            assert_eq!(state.buffer_size(), Some(size.into()));
            assert_eq!(state.view().unwrap().dst, size.into());
            assert_eq!(state.damage_since(Some(before)).to_vec(), [all]);
        });
    };
    change(&|surface| surface.set_buffer_scale(2), (2, 1));
    change(&|surface| surface.set_buffer_transform(Transform::_90), (1, 2));

    let before = f.picture(0, |state| state.current_commit());
    surface.commit();
    assert!(f.picture(0, |state| state.damage_since(Some(before)).is_empty()));
}

#[test]
fn a_second_viewport_is_an_error_of_the_viewporter() {
    let mut f = Fixture::new();
    let surface = f.surface();
    for _ in 0..2 {
        f.viewporter.get_viewport(&surface, &f.queue.handle(), ());
    }
    let interface = WpViewporter::interface().name.to_string();
    assert_eq!(
        f.error(),
        Some((wp_viewporter::Error::ViewportExists as u32, interface))
    );
}

#[test]
fn a_second_fractional_scale_is_an_error_of_the_manager() {
    let mut f = Fixture::new();
    let surface = f.surface();
    for _ in 0..2 {
        f.scales.get_fractional_scale(&surface, &f.queue.handle(), ());
    }
    let interface = WpFractionalScaleManagerV1::interface().name.to_string();
    let code = wp_fractional_scale_manager_v1::Error::FractionalScaleExists as u32;
    assert_eq!(f.error(), Some((code, interface)));
}
