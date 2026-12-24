//! What a client's commits do to its surfaces, and which object its mistakes are an error of.

use std::{
    os::{fd::AsFd, unix::net::UnixStream},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{
        wl_buffer::{Event as ClientBufferEvent, WlBuffer},
        wl_compositor::WlCompositor,
        wl_output::Transform,
        wl_registry, wl_shm,
        wl_shm_pool::WlShmPool,
        wl_subcompositor::WlSubcompositor,
        wl_subsurface::WlSubsurface,
        wl_surface::WlSurface as ClientSurface,
    },
};
use wayland_protocols::{
    wp::{
        commit_timing::v1::client::{
            wp_commit_timer_v1::{self, WpCommitTimerV1},
            wp_commit_timing_manager_v1::{self, WpCommitTimingManagerV1},
        },
        fifo::v1::client::{
            wp_fifo_manager_v1::{self, WpFifoManagerV1},
            wp_fifo_v1::WpFifoV1,
        },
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
    Blocker, BlockerState, CompositorClientState, CompositorHandler, CompositorState, SubsurfaceCachedState,
    SurfaceAttributes, TraversalAction, add_blocker, get_children, with_states, with_surface_tree_upward,
};
use crate::{
    backend::renderer::utils::{RendererSurfaceState, on_commit_buffer_handler, with_renderer_surface_state},
    input::{SeatHandler, SeatState},
    utils::{Buffer, Logical, Point, Rectangle, Serial, Size},
    wayland::{
        buffer::BufferHandler,
        commit_timing::CommitTimingManagerState,
        fifo::FifoManagerState,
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
    /// What was a subsurface of what, and how many children the parent had when the handler was told.
    unmapped: Vec<(WlSurface, WlSurface, usize)>,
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
    fn subsurface_destroyed(&mut self, surface: &WlSurface, parent: &WlSurface) {
        let children = get_children(parent).len();
        self.unmapped.push((surface.clone(), parent.clone(), children));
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

#[derive(Default)]
struct App {
    /// Buffers the server is done with.
    released: Vec<WlBuffer>,
}

impl Dispatch<WlBuffer, ()> for App {
    fn event(
        app: &mut Self,
        buffer: &WlBuffer,
        event: ClientBufferEvent,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ClientBufferEvent::Release = event {
            app.released.push(buffer.clone());
        }
    }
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

delegate_noop!(App: ignore WlCompositor);
delegate_noop!(App: ignore wl_shm::WlShm);
delegate_noop!(App: ignore WlShmPool);
delegate_noop!(App: ignore WlSubcompositor);
delegate_noop!(App: ignore WlSubsurface);
delegate_noop!(App: ignore ClientSurface);
delegate_noop!(App: ignore WpFractionalScaleManagerV1);
delegate_noop!(App: ignore WpFractionalScaleV1);
delegate_noop!(App: ignore WpViewport);
delegate_noop!(App: ignore WpFifoManagerV1);
delegate_noop!(App: ignore WpFifoV1);
delegate_noop!(App: ignore WpCommitTimingManagerV1);
delegate_noop!(App: ignore WpCommitTimerV1);
delegate_noop!(App: ignore WpViewporter);
delegate_noop!(App: ignore XdgPositioner);
delegate_noop!(App: ignore XdgWmBase);

struct Fixture {
    client: Client,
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
    fifo: WpFifoManagerV1,
    timing: WpCommitTimingManagerV1,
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
            unmapped: Vec::new(),
        };
        ViewporterState::new::<Server>(&dh);
        FractionalScaleManagerState::new::<Server>(&dh);
        FifoManagerState::new::<Server>(&dh);
        CommitTimingManagerState::new::<Server>(&dh);

        let (ours, theirs) = UnixStream::pair().unwrap();
        let client = display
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
            fifo: globals.bind(&qh, 1..=1, ()).unwrap(),
            timing: globals.bind(&qh, 1..=1, ()).unwrap(),
            client,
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

    /// What the server said since the last time.
    fn heard(&mut self) -> App {
        self.sync();
        if let Some(guard) = self.queue.prepare_read() {
            // Nothing to read is not an error here.
            let _ = guard.read();
        }
        let mut app = App::default();
        let _ = self.queue.dispatch_pending(&mut app);
        app
    }

    /// The error the server ended the client with: its code and the interface of the object it is of.
    fn error(&mut self) -> Option<(u32, String)> {
        self.heard();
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

    fn buffer(&self, size: (i32, i32)) -> WlBuffer {
        self.buffer_of(size, &vec![0; (size.0 * size.1 * 4) as usize])
    }

    fn buffer_of(&self, (width, height): (i32, i32), pixels: &[u8]) -> WlBuffer {
        let size = width * height * 4;
        let file = rustix::fs::memfd_create("pixels", rustix::fs::MemfdFlags::CLOEXEC).unwrap();
        assert_eq!(rustix::io::write(&file, pixels).unwrap(), size as usize);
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

    /// The numbers of the surfaces that are shown and where they are in their parents, the lowest first.
    fn shown(&mut self) -> Vec<(usize, (i32, i32))> {
        self.sync();
        let mut shown = Vec::new();
        with_surface_tree_upward(
            &self.server.surfaces[0],
            (),
            |_, _, _| TraversalAction::DoChildren(()),
            |surface, states, _| {
                let number = self.server.surfaces.iter().position(|other| other == surface);
                let location = states
                    .cached_state
                    .get::<SubsurfaceCachedState>()
                    .current()
                    .location;
                shown.push((number.unwrap(), location.into()));
            },
            |_, _, _| true,
        );
        shown
    }

    /// The next commit of the surface with this number waits until [`Fixture::release`].
    fn block(&mut self, surface: usize) -> Block {
        self.sync();
        let block = Block::default();
        add_blocker(&self.server.surfaces[surface], block.clone());
        block
    }

    fn release(&mut self, block: Block) {
        block.0.store(true, Ordering::Relaxed);
        let state = &self.client.get_data::<ServerClientData>().unwrap().0;
        state.blocker_cleared(&mut self.server, &self.display.handle());
    }

    fn picture<T>(&mut self, surface: usize, read: impl FnMut(&mut RendererSurfaceState) -> T) -> T {
        self.sync();
        with_renderer_surface_state(&self.server.surfaces[surface], read).unwrap()
    }
}

#[derive(Clone, Default)]
struct Block(Arc<AtomicBool>);

impl Blocker for Block {
    fn state(&self) -> BlockerState {
        match self.0.load(Ordering::Relaxed) {
            true => BlockerState::Released,
            false => BlockerState::Pending,
        }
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
        assert_eq!(f.shown(), [(0, (0, 0))], "its own commit, sync: {sync}");
        root.commit();
        assert_eq!(f.shown(), [(0, (0, 0)), (1, (3, 4))], "sync: {sync}");

        // Without any commit of the subsurface.
        subsurface.set_position(5, 6);
        root.commit();
        assert_eq!(f.shown(), [(0, (0, 0)), (1, (5, 6))], "sync: {sync}");
    }
}

#[test]
fn a_new_subsurface_waits_for_a_blocked_parent() {
    let mut f = Fixture::new();
    let root = f.surface();
    root.commit();
    let (child, subsurface) = f.subsurface(&root);
    subsurface.set_position(3, 4);
    subsurface.set_desync();
    child.attach(Some(&f.buffer((4, 2))), 0, 0);
    child.commit();
    let block = f.block(0);
    root.commit();
    assert_eq!(f.shown(), [(0, (0, 0))]);
    f.release(block);
    assert_eq!(f.shown(), [(0, (0, 0)), (1, (3, 4))]);
}

#[test]
fn subsurfaces_are_stacked_with_the_commit_of_their_parent() {
    let mut f = Fixture::new();
    let root = f.surface();
    let (lower, move_up) = f.subsurface(&root);
    let (upper, move_down) = f.subsurface(&root);
    root.commit();
    let before = [(0, (0, 0)), (1, (0, 0)), (2, (0, 0))];
    assert_eq!(f.shown(), before);

    move_up.place_above(&upper);
    move_up.set_position(3, 4);
    move_down.place_below(&root);
    lower.commit();
    assert_eq!(f.shown(), before);
    root.commit();
    assert_eq!(f.shown(), [(2, (0, 0)), (0, (0, 0)), (1, (3, 4))]);
}

#[test]
fn a_subsurface_made_again_does_not_get_the_position_of_the_old_one() {
    let mut f = Fixture::new();
    let root = f.surface();
    let (child, old) = f.subsurface(&root);
    old.set_position(3, 4);
    let block = f.block(0);
    root.commit();
    f.sync();

    old.destroy();
    let new = f
        .subcompositor
        .get_subsurface(&child, &root, &f.queue.handle(), ());
    new.set_position(5, 6);
    f.sync();
    f.release(block);
    assert_eq!(f.shown(), [(0, (0, 0))]);
    assert_eq!(f.location(1), (0, 0).into());
    root.commit();
    assert_eq!(f.shown(), [(0, (0, 0)), (1, (5, 6))]);
}

#[test]
fn a_destroyed_subsurface_is_gone_at_once() {
    let mut f = Fixture::new();
    let root = f.surface();
    let (_child, subsurface) = f.subsurface(&root);
    root.commit();
    assert_eq!(f.shown().len(), 2);
    subsurface.destroy();
    assert_eq!(f.shown().len(), 1);
    let surfaces = &f.server.surfaces;
    let unmapped = [(surfaces[1].clone(), surfaces[0].clone(), 0)];
    assert_eq!(f.server.unmapped, unmapped);
}

#[test]
fn a_subsurface_that_outlives_a_surface_is_not_told_of_again() {
    for parent_first in [true, false] {
        let mut f = Fixture::new();
        let root = f.surface();
        let (child, subsurface) = f.subsurface(&root);
        root.commit();
        if parent_first {
            root.destroy();
        } else {
            child.destroy();
        }
        subsurface.destroy();
        assert_eq!(f.error(), None);
        assert!(f.server.unmapped.is_empty(), "parent first: {parent_first}");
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

/// Turned and scaled buffers through the element a compositor draws a surface with.
#[cfg(feature = "renderer_gl")]
#[test]
fn a_viewport_and_damage_of_a_turned_buffer() {
    use crate::backend::renderer::element::{
        Kind,
        surface::WaylandSurfaceRenderElement,
        turned_tests::{Picture, check},
    };

    let mut f = Fixture::new();
    check(false, |renderer, picture, shown, changed| {
        let Picture { transform, scale } = picture;
        let size = picture.size().into();
        let number = f.server.surfaces.len();
        let surface = f.surface();
        let viewport = f.viewporter.get_viewport(&surface, &f.queue.handle(), ());
        surface.set_buffer_scale(scale);
        surface.set_buffer_transform(match transform {
            crate::utils::Transform::Normal => Transform::Normal,
            crate::utils::Transform::_90 => Transform::_90,
            crate::utils::Transform::_180 => Transform::_180,
            crate::utils::Transform::_270 => Transform::_270,
            crate::utils::Transform::Flipped => Transform::Flipped,
            crate::utils::Transform::Flipped90 => Transform::Flipped90,
            crate::utils::Transform::Flipped180 => Transform::Flipped180,
            crate::utils::Transform::Flipped270 => Transform::Flipped270,
        });
        if let Some(shown) = shown.map(|shown| shown.to_f64()) {
            viewport.set_source(shown.loc.x, shown.loc.y, shown.size.w, shown.size.h);
        }
        surface.attach(Some(&f.buffer_of(size, &picture.pixels(None))), 0, 0);
        surface.commit();
        let commit = f.picture(number, |state| state.current_commit());
        if let Some(changed) = changed {
            surface.attach(Some(&f.buffer_of(size, &picture.pixels(Some(changed)))), 0, 0);
            surface.damage_buffer(changed.loc.x, changed.loc.y, changed.size.w, changed.size.h);
            surface.commit();
        }
        assert_eq!(f.error(), None);
        let element = with_states(&f.server.surfaces[number], |states| {
            let surface = &f.server.surfaces[number];
            let (at, kind) = ((0., 0.).into(), Kind::Unspecified);
            WaylandSurfaceRenderElement::from_surface(renderer, surface, states, at, 1., kind)
        });
        viewport.destroy();
        surface.destroy();
        (element.unwrap().unwrap(), commit)
    });
}

#[test]
fn a_surface_that_goes_gives_back_the_buffers_of_its_held_commits() {
    let mut f = Fixture::new();
    let surface = f.surface();
    let buffers = [(4, 2), (6, 2), (8, 2)].map(|size| f.buffer(size));
    let commit = |buffer| {
        surface.attach(Some(buffer), 0, 0);
        surface.commit();
    };
    commit(&buffers[0]);
    let block = f.block(0);
    commit(&buffers[1]);
    commit(&buffers[2]);
    assert!(f.heard().released.is_empty());
    let held = |f: &Fixture| f.client.get_data::<ServerClientData>().unwrap().0.held_commits();
    assert_eq!(held(&f), 2);

    surface.destroy();
    assert_eq!(f.heard().released.len(), 3);
    f.release(block);
    assert_eq!(held(&f), 0);
}

#[test]
fn a_second_fifo_or_timer_is_an_error_of_its_manager() {
    let mut f = Fixture::new();
    let (surface, qh) = (f.surface(), f.queue.handle());
    f.fifo.get_fifo(&surface, &qh, ()).destroy();
    f.fifo.get_fifo(&surface, &qh, ());
    assert_eq!(f.error(), None);
    f.fifo.get_fifo(&surface, &qh, ());
    let interface = WpFifoManagerV1::interface().name.to_string();
    assert_eq!(
        f.error(),
        Some((wp_fifo_manager_v1::Error::AlreadyExists as u32, interface))
    );

    let mut f = Fixture::new();
    let (surface, qh) = (f.surface(), f.queue.handle());
    f.timing.get_timer(&surface, &qh, ());
    f.timing.get_timer(&surface, &qh, ());
    let interface = WpCommitTimingManagerV1::interface().name.to_string();
    let code = wp_commit_timing_manager_v1::Error::CommitTimerExists as u32;
    assert_eq!(f.error(), Some((code, interface)));
}

#[test]
fn a_timestamp_has_less_than_a_second_of_nanoseconds() {
    let mut f = Fixture::new();
    let surface = f.surface();
    let timer = f.timing.get_timer(&surface, &f.queue.handle(), ());
    timer.set_timestamp(0, 1, 999_999_999);
    surface.commit();
    assert_eq!(f.error(), None);
    timer.set_timestamp(0, 1, 1_000_000_000);
    let interface = WpCommitTimerV1::interface().name.to_string();
    let code = wp_commit_timer_v1::Error::InvalidTimestamp as u32;
    assert_eq!(f.error(), Some((code, interface)));
}
