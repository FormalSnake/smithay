//! The compositor as the input method, seen from a client over a real connection.

use std::{os::unix::net::UnixStream, sync::Arc};

use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop,
    globals::{GlobalList, GlobalListContents, registry_queue_init},
    protocol::{wl_compositor, wl_registry, wl_seat, wl_surface},
};
use wayland_protocols::wp::text_input::zv3::client::{zwp_text_input_manager_v3, zwp_text_input_v3};
use wayland_protocols_misc::zwp_input_method_v2::client::{zwp_input_method_manager_v2, zwp_input_method_v2};
use wayland_server::{
    Display,
    backend::{ClientData, ClientId, DisconnectReason},
};

use super::*;
use crate::{
    input::{SeatState, keyboard::XkbConfig},
    utils::{Logical, Rectangle, SERIAL_COUNTER},
    wayland::{
        compositor::{CompositorClientState, CompositorHandler, CompositorState},
        input_method::{InputMethodHandler, InputMethodManagerState, InputMethodSeat, PopupSurface},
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
    surface: Option<WlSurface>,
    deactivated: usize,
}

impl CompositorHandler for Server {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor
    }
    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        &client.get_data::<ServerClientData>().unwrap().0
    }
    fn new_surface(&mut self, surface: &WlSurface) {
        self.surface = Some(surface.clone());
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

impl InputMethodHandler for Server {
    fn new_popup(&mut self, _: PopupSurface) {}
    fn dismiss_popup(&mut self, _: PopupSurface) {}
    fn popup_repositioned(&mut self, _: PopupSurface) {}
    fn parent_geometry(&self, _: &WlSurface) -> Rectangle<i32, Logical> {
        Rectangle::default()
    }
}

impl TextInputActivation for Server {
    fn deactivated(&mut self) {
        self.deactivated += 1;
    }
    fn input_method_may_use(&mut self, _: &WlSurface, _: ContentHint, purpose: ContentPurpose) -> bool {
        purpose != ContentPurpose::Password
    }
}
impl crate::wayland::pointer_constraints::PointerConstraintsHandler for Server {}

crate::delegate_dispatch2!(Server);

/// The `zwp_text_input_v3` events a client got, in order, and those of its `zwp_input_method_v2`.
#[derive(Default)]
struct App(Vec<String>, Vec<String>);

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

impl Dispatch<zwp_text_input_v3::ZwpTextInputV3, ()> for App {
    fn event(
        app: &mut Self,
        _: &zwp_text_input_v3::ZwpTextInputV3,
        event: zwp_text_input_v3::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwp_text_input_v3::Event;
        app.0.push(match event {
            Event::Enter { .. } => "enter".into(),
            Event::Leave { .. } => "leave".into(),
            Event::CommitString { text } => format!("commit {}", text.unwrap_or_default()),
            Event::Done { serial } => format!("done {serial}"),
            event => format!("{event:?}"),
        });
    }
}

impl Dispatch<zwp_input_method_v2::ZwpInputMethodV2, ()> for App {
    fn event(
        app: &mut Self,
        _: &zwp_input_method_v2::ZwpInputMethodV2,
        event: zwp_input_method_v2::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwp_input_method_v2::Event;
        app.1.push(match event {
            Event::Activate => "activate".into(),
            Event::Deactivate => "deactivate".into(),
            Event::Done => "done".into(),
            Event::SurroundingText { text, .. } => format!("text {text}"),
            Event::ContentType { purpose, .. } => format!("{:?}", purpose.into_result().unwrap()),
            event => format!("{event:?}"),
        });
    }
}

delegate_noop!(App: ignore wl_compositor::WlCompositor);
delegate_noop!(App: ignore wl_surface::WlSurface);
delegate_noop!(App: ignore wl_seat::WlSeat);
delegate_noop!(App: ignore zwp_text_input_manager_v3::ZwpTextInputManagerV3);
delegate_noop!(App: ignore zwp_input_method_manager_v2::ZwpInputMethodManagerV2);

/// A server with a seat whose compositor is the input method, and one client with a focused
/// surface. The client side runs on a thread of its own only while it connects.
struct Fixture {
    display: Display<Server>,
    server: Server,
    seat: Seat<Server>,
    connection: Connection,
    queue: EventQueue<App>,
    globals: GlobalList,
    app: App,
}

impl Fixture {
    fn new() -> Self {
        let mut display = Display::<Server>::new().unwrap();
        let dh = display.handle();
        let mut server = Server {
            compositor: CompositorState::new::<Server>(&dh),
            seat_state: SeatState::new(),
            surface: None,
            deactivated: 0,
        };
        let mut seat = server.seat_state.new_wl_seat(&dh, "seat0");
        seat.add_keyboard(XkbConfig::default(), 600, 25).unwrap();
        TextInputManagerState::new::<Server>(&dh);
        InputMethodManagerState::new::<Server, _>(&dh, |_| true);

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

        let compositor: wl_compositor::WlCompositor = globals.bind(&queue.handle(), 1..=6, ()).unwrap();
        compositor.create_surface(&queue.handle(), ());

        let mut this = Self {
            display,
            server,
            seat,
            connection,
            queue,
            globals,
            app: App::default(),
        };
        this.roundtrip();
        this.seat.text_input().set_compositor_input_method(true);
        let surface = this.server.surface.clone();
        let keyboard = this.seat.get_keyboard().unwrap();
        keyboard.set_focus(&mut this.server, surface, SERIAL_COUNTER.next_serial());
        this
    }

    /// Everything the client sent reaches the server, and what that caused reaches the client.
    fn roundtrip(&mut self) {
        self.connection.flush().unwrap();
        self.display.dispatch_clients(&mut self.server).unwrap();
        self.display.flush_clients().unwrap();
        if let Some(guard) = self.queue.prepare_read() {
            // Nothing to read is not an error here.
            let _ = guard.read();
        }
        self.queue.dispatch_pending(&mut self.app).unwrap();
    }

    fn events(&mut self) -> Vec<String> {
        self.roundtrip();
        std::mem::take(&mut self.app.0)
    }

    fn heard_by_input_method(&mut self) -> Vec<String> {
        self.roundtrip();
        std::mem::take(&mut self.app.1)
    }

    fn input_method(&mut self) -> zwp_input_method_v2::ZwpInputMethodV2 {
        let manager: zwp_input_method_manager_v2::ZwpInputMethodManagerV2 =
            self.globals.bind(&self.queue.handle(), 1..=1, ()).unwrap();
        let input_method = manager.get_input_method(&self.client_seat(), &self.queue.handle(), ());
        self.events();
        input_method
    }

    fn client_seat(&self) -> wl_seat::WlSeat {
        self.globals.bind(&self.queue.handle(), 1..=1, ()).unwrap()
    }

    fn text_field(&self) -> zwp_text_input_v3::ZwpTextInputV3 {
        let manager: zwp_text_input_manager_v3::ZwpTextInputManagerV3 =
            self.globals.bind(&self.queue.handle(), 1..=1, ()).unwrap();
        manager.get_text_input(&self.client_seat(), &self.queue.handle(), ())
    }
}

#[test]
fn compositor_commits_text_into_a_field_made_after_focus() {
    let mut f = Fixture::new();
    let field = f.text_field();
    assert_eq!(f.events(), ["enter"]);

    field.enable();
    field.commit();
    f.roundtrip();
    f.seat
        .text_input()
        .with_active_text_input(|ti, _| ti.commit_string(Some("🦀".into())));
    f.seat.text_input().done(false);
    assert_eq!(f.events(), ["commit 🦀", "done 1"]);
}

#[test]
fn field_replaced_without_disable_can_be_enabled() {
    let mut f = Fixture::new();
    let field = f.text_field();
    field.enable();
    field.commit();
    f.roundtrip();
    field.destroy();

    let field = f.text_field();
    field.enable();
    field.commit();
    f.roundtrip();
    let mut active = 0;
    f.seat.text_input().with_active_text_input(|_, _| active += 1);
    assert_eq!(active, 1);
    assert!(field.is_alive());
}

#[test]
fn destroying_the_enabled_field_deactivates_it() {
    let mut f = Fixture::new();
    let (field, other) = (f.text_field(), f.text_field());
    field.enable();
    field.commit();
    f.roundtrip();

    field.destroy();
    f.roundtrip();
    assert_eq!(f.server.deactivated, 1);
    assert!(other.is_alive());
}

#[test]
fn field_stays_entered_when_an_input_method_leaves() {
    let mut f = Fixture::new();
    let field = f.text_field();
    field.enable();
    field.commit();
    f.events();

    let manager: zwp_input_method_manager_v2::ZwpInputMethodManagerV2 =
        f.globals.bind(&f.queue.handle(), 1..=1, ()).unwrap();
    let input_method = manager.get_input_method(&f.client_seat(), &f.queue.handle(), ());
    f.events();
    assert!(f.seat.input_method().has_instance());
    input_method.set_preedit_string("に".into(), 0, 3);
    input_method.commit(0);
    f.events();
    // Of these the field has heard, but no `done` has applied them.
    input_method.set_preedit_string("にほ".into(), 0, 6);
    input_method.commit_string("日".into());
    input_method.delete_surrounding_text(3, 0);
    f.events();
    input_method.destroy();
    assert_eq!(
        f.events(),
        [
            "PreeditString { text: None, cursor_begin: 0, cursor_end: 0 }",
            "commit ",
            "DeleteSurroundingText { before_length: 0, after_length: 0 }",
            "done 1",
        ]
    );
    assert!(!f.seat.input_method().has_instance());
}

#[test]
fn preedit_without_a_commit_goes_with_its_input_method() {
    let mut f = Fixture::new();
    let field = f.text_field();
    field.enable();
    field.commit();
    f.events();

    let manager: zwp_input_method_manager_v2::ZwpInputMethodManagerV2 =
        f.globals.bind(&f.queue.handle(), 1..=1, ()).unwrap();
    let input_method = manager.get_input_method(&f.client_seat(), &f.queue.handle(), ());
    input_method.set_preedit_string("に".into(), 0, 3);
    input_method.destroy();
    let events = f.events();
    let last_preedit = events.iter().rfind(|event| event.starts_with("PreeditString"));
    assert_eq!(
        last_preedit.unwrap(),
        "PreeditString { text: None, cursor_begin: 0, cursor_end: 0 }"
    );
    assert_eq!(events.last().unwrap(), "done 1");
}

#[test]
fn compositor_reads_caret_and_content_type() {
    use zwp_text_input_v3::{ContentHint as Hint, ContentPurpose as Purpose};

    let mut f = Fixture::new();
    let field = f.text_field();
    f.roundtrip();
    assert_eq!(f.seat.text_input().text_field(), None);

    field.enable();
    field.set_cursor_rectangle(10, 20, 0, 16);
    field.set_content_type(Hint::SensitiveData, Purpose::Password);
    f.roundtrip();
    assert_eq!(f.seat.text_input().text_field(), None, "nothing is committed yet");
    field.commit();
    f.roundtrip();
    let mut expected = TextField {
        surface: f.server.surface.clone().unwrap(),
        cursor_rectangle: Some(Rectangle::new((10, 20).into(), (0, 16).into())),
        content_hint: ContentHint::SensitiveData,
        content_purpose: ContentPurpose::Password,
    };
    assert_eq!(f.seat.text_input().text_field().as_ref(), Some(&expected));

    // The caret moves, the content type stays.
    field.set_cursor_rectangle(30, 20, 0, 16);
    field.commit();
    f.roundtrip();
    expected.cursor_rectangle = Some(Rectangle::new((30, 20).into(), (0, 16).into()));
    assert_eq!(f.seat.text_input().text_field().as_ref(), Some(&expected));

    // Enabling again starts from nothing.
    field.enable();
    field.commit();
    f.roundtrip();
    expected.cursor_rectangle = None;
    expected.content_hint = ContentHint::None;
    expected.content_purpose = ContentPurpose::Normal;
    assert_eq!(f.seat.text_input().text_field().as_ref(), Some(&expected));

    field.disable();
    field.commit();
    f.roundtrip();
    assert_eq!(f.seat.text_input().text_field(), None);

    field.enable();
    field.commit();
    f.roundtrip();
    assert!(f.seat.text_input().text_field().is_some());
    let keyboard = f.seat.get_keyboard().unwrap();
    keyboard.set_focus(&mut f.server, None, SERIAL_COUNTER.next_serial());
    assert_eq!(f.seat.text_input().text_field(), None);
}

const NOTHING: [&str; 0] = [];

#[test]
fn an_input_method_neither_hears_of_a_withheld_field_nor_writes_into_it() {
    use zwp_text_input_v3::{ContentHint as Hint, ContentPurpose as Purpose};

    let mut f = Fixture::new();
    let field = f.text_field();
    let input_method = f.input_method();
    f.events();
    f.heard_by_input_method();

    field.enable();
    field.set_surrounding_text("secret".into(), 6, 6);
    field.set_content_type(Hint::None, Purpose::Password);
    field.commit();
    assert_eq!(f.heard_by_input_method(), NOTHING);
    let known = f.seat.text_input().text_field().unwrap();
    assert_eq!(known.content_purpose, ContentPurpose::Password);

    // A commit that does not repeat the content type is one of the same field.
    field.set_surrounding_text("secrets".into(), 7, 7);
    field.commit();
    assert_eq!(f.heard_by_input_method(), NOTHING);

    let write = |f: &mut Fixture| {
        input_method.set_preedit_string("a".into(), 0, 1);
        input_method.commit_string("b".into());
        input_method.delete_surrounding_text(1, 0);
        input_method.commit(0);
        f.events()
    };
    assert_eq!(write(&mut f), NOTHING);
    f.seat
        .text_input()
        .with_active_text_input(|ti, _| ti.commit_string(Some("🦀".into())));
    f.seat.text_input().done(false);
    assert_eq!(f.events(), ["commit 🦀", "done 2"]);

    // The next field is another one.
    field.disable();
    field.commit();
    f.heard_by_input_method();
    field.enable();
    field.set_surrounding_text("hello".into(), 5, 5);
    field.commit();
    assert_eq!(f.heard_by_input_method(), ["activate", "text hello", "done"]);
    assert_eq!(write(&mut f).len(), 4);
}

#[test]
fn a_field_is_withheld_and_given_back_while_it_is_in_use() {
    use zwp_text_input_v3::{ContentHint as Hint, ContentPurpose as Purpose};

    let mut f = Fixture::new();
    let field = f.text_field();
    let input_method = f.input_method();
    field.enable();
    field.commit();
    f.events();
    assert_eq!(f.heard_by_input_method(), ["activate", "done"]);
    input_method.set_preedit_string("a".into(), 0, 1);
    f.events();

    field.set_content_type(Hint::None, Purpose::Password);
    field.set_surrounding_text("secret".into(), 6, 6);
    field.commit();
    // What it was in the middle of writing goes away.
    assert_eq!(
        f.events(),
        [
            "PreeditString { text: None, cursor_begin: 0, cursor_end: 0 }",
            "commit ",
            "DeleteSurroundingText { before_length: 0, after_length: 0 }",
            "done 2",
        ]
    );
    assert_eq!(f.heard_by_input_method(), ["deactivate", "done"]);
    input_method.commit_string("b".into());
    input_method.commit(2);
    assert_eq!(f.events(), NOTHING);
    assert_eq!(f.server.deactivated, 0, "the field is still enabled");

    field.set_content_type(Hint::None, Purpose::Email);
    field.commit();
    assert_eq!(f.heard_by_input_method(), ["activate", "Email", "done"]);
    input_method.commit_string("c".into());
    input_method.commit(3);
    assert_eq!(f.events(), ["commit c", "done 3"]);
}

#[test]
fn the_next_surface_is_not_withheld() {
    use zwp_text_input_v3::{ContentHint as Hint, ContentPurpose as Purpose};

    let mut f = Fixture::new();
    let field = f.text_field();
    let input_method = f.input_method();
    field.enable();
    field.set_content_type(Hint::None, Purpose::Password);
    field.commit();
    f.events();
    let keyboard = f.seat.get_keyboard().unwrap();
    let surface = f.server.surface.clone();
    keyboard.set_focus(&mut f.server, None, SERIAL_COUNTER.next_serial());
    keyboard.set_focus(&mut f.server, surface, SERIAL_COUNTER.next_serial());
    f.events();
    f.heard_by_input_method();
    field.enable();
    field.commit();
    assert_eq!(f.heard_by_input_method(), ["activate", "done"]);
    input_method.commit_string("a".into());
    assert_eq!(f.events(), ["commit a"]);
}
