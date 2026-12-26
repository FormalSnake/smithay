//! The compositor as the input method, seen from a client over a real connection.

use std::{os::unix::net::UnixStream, sync::Arc};

use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop,
    globals::{GlobalList, GlobalListContents, registry_queue_init},
    protocol::{wl_compositor, wl_keyboard, wl_registry, wl_seat, wl_surface},
};
use wayland_protocols::wp::text_input::zv3::client::{zwp_text_input_manager_v3, zwp_text_input_v3};
use wayland_protocols_misc::zwp_input_method_v2::client::{
    zwp_input_method_keyboard_grab_v2, zwp_input_method_manager_v2, zwp_input_method_v2,
};
use wayland_server::{
    Display,
    backend::{ClientData, ClientId, DisconnectReason},
};

use super::*;
use crate::{
    backend::input::{InputTime, KeyState},
    input::{
        SeatState,
        keyboard::{FilterResult, XkbConfig},
    },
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
    private: bool,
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
    fn keyboard_is_private(&self) -> bool {
        self.private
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
        match event {
            Event::Key { key, state, .. } => app.0.push(format!("{key} {:?}", state.into_result().unwrap())),
            Event::Modifiers { mods_depressed, .. } => app.0.push(format!("modifiers {mods_depressed}")),
            Event::Enter { keys, .. } => {
                let keys = keys.as_chunks().0.iter().map(|key| u32::from_ne_bytes(*key));
                app.0.push(format!("focus {:?}", keys.collect::<Vec<_>>()));
            }
            _ => {}
        }
    }
}

impl Dispatch<zwp_input_method_keyboard_grab_v2::ZwpInputMethodKeyboardGrabV2, ()> for App {
    fn event(
        app: &mut Self,
        _: &zwp_input_method_keyboard_grab_v2::ZwpInputMethodKeyboardGrabV2,
        event: zwp_input_method_keyboard_grab_v2::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwp_input_method_keyboard_grab_v2::Event;
        match event {
            Event::Key { key, state, .. } => app.1.push(format!("{key} {:?}", state.into_result().unwrap())),
            Event::Modifiers { mods_depressed, .. } => app.1.push(format!("modifiers {mods_depressed}")),
            _ => {}
        }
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
            private: false,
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

    /// Keys by their evdev codes, pressed with `true`.
    fn keys(&mut self, keys: &[(u32, bool)]) {
        let keyboard = self.seat.get_keyboard().unwrap();
        for (key, pressed) in keys {
            let state = if *pressed {
                KeyState::Pressed
            } else {
                KeyState::Released
            };
            keyboard.input::<(), _>(
                &mut self.server,
                (key + 8).into(),
                state,
                SERIAL_COUNTER.next_serial(),
                InputTime::now(),
                |_, _, _| FilterResult::Forward,
            );
        }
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
    assert_eq!(f.events(), ["done 1", "commit 🦀", "done 1"]);
}

#[test]
fn a_commit_is_answered_and_the_composition_stays() {
    use zwp_text_input_v3::{ContentHint as Hint, ContentPurpose as Purpose};
    let preedit = "PreeditString { text: Some(\"に\"), cursor_begin: 0, cursor_end: 3 }";

    let mut f = Fixture::new();
    let field = f.text_field();
    field.commit();
    assert_eq!(f.events(), ["enter"], "nothing is enabled");
    field.enable();
    field.commit();
    assert_eq!(f.events(), ["done 2"]);
    field.set_cursor_rectangle(1, 2, 3, 4);
    field.commit();
    assert_eq!(f.events(), ["done 3"]);

    // Of the compositor.
    f.seat.text_input().preedit_string(Some("に".into()), 0, 3);
    f.seat.text_input().done(false);
    assert_eq!(f.events(), [preedit, "done 3"]);
    field.commit();
    assert_eq!(f.events(), [preedit, "done 4"]);
    f.seat
        .text_input()
        .with_active_text_input(|ti, _| ti.commit_string(Some("二".into())));
    f.seat.text_input().done(false);
    assert_eq!(f.events(), ["commit 二", "done 4"]);
    field.commit();
    assert_eq!(f.events(), ["done 5"]);

    // Of an input method, which applies what it sends itself.
    let input_method = f.input_method();
    input_method.set_preedit_string("に".into(), 0, 3);
    assert_eq!(f.events(), [preedit]);
    field.commit();
    assert_eq!(f.events(), NOTHING);
    input_method.commit(1);
    assert_eq!(f.events(), ["done 6"]);
    field.commit();
    assert_eq!(f.events(), [preedit, "done 7"]);

    // A password is not for input methods, and its caret is still wanted.
    field.enable();
    field.set_content_type(Hint::None, Purpose::Password);
    field.commit();
    f.events();
    field.commit();
    assert_eq!(f.events(), ["done 9"]);
    field.disable();
    field.commit();
    assert_eq!(f.events(), NOTHING);
}

const TAKEN_BACK: [&str; 3] = [
    "PreeditString { text: None, cursor_begin: 0, cursor_end: 0 }",
    "commit ",
    "DeleteSurroundingText { before_length: 0, after_length: 0 }",
];

#[test]
fn what_an_input_method_did_not_finish_never_reaches_the_next_field() {
    use zwp_text_input_v3::{ContentHint as Hint, ContentPurpose as Purpose};

    let mut f = Fixture::new();
    let field = f.text_field();
    let input_method = f.input_method();
    field.enable();
    field.commit();
    f.events();

    // The same field turns into one for a password.
    input_method.set_preedit_string("a".into(), 0, 1);
    f.events();
    field.set_content_type(Hint::None, Purpose::Password);
    field.commit();
    f.events();
    field.commit();
    assert_eq!(f.events(), ["done 3"]);

    // Another one follows it, on the same object.
    for (disables, commits) in [(true, 6), (false, 8)] {
        field.enable();
        field.commit();
        f.events();
        input_method.commit_string("b".into());
        assert_eq!(f.events(), ["commit b"]);
        if disables {
            field.disable();
            field.commit();
            assert_eq!(f.events(), TAKEN_BACK);
        }
        field.enable();
        field.set_content_type(Hint::None, Purpose::Password);
        field.commit();
        let events = f.events();
        assert_eq!(events.last().unwrap(), &format!("done {commits}"));
        if disables {
            assert_eq!(events.len(), 1);
        } else {
            assert_eq!(events[..3], TAKEN_BACK);
        }
    }

    // The window loses the keyboard.
    field.enable();
    field.commit();
    f.events();
    input_method.commit_string("b".into());
    f.events();
    let keyboard = f.seat.get_keyboard().unwrap();
    keyboard.set_focus(&mut f.server, None, SERIAL_COUNTER.next_serial());
    let events = f.events();
    assert_eq!(events[..3], TAKEN_BACK);
    assert_eq!(events[3], "leave");
}

#[test]
fn what_an_input_method_did_not_finish_goes_with_a_surface_that_is_destroyed() {
    use zwp_text_input_v3::{ContentHint as Hint, ContentPurpose as Purpose};

    let mut f = Fixture::new();
    let next = f.server.surface.clone();
    let compositor: wl_compositor::WlCompositor = f.globals.bind(&f.queue.handle(), 1..=6, ()).unwrap();
    let surface = compositor.create_surface(&f.queue.handle(), ());
    f.roundtrip();
    let keyboard = f.seat.get_keyboard().unwrap();
    let focus = f.server.surface.clone();
    keyboard.set_focus(&mut f.server, focus, SERIAL_COUNTER.next_serial());

    let field = f.text_field();
    let input_method = f.input_method();
    field.enable();
    field.commit();
    f.events();
    input_method.commit_string("b".into());
    f.events();
    surface.destroy();
    f.roundtrip();
    keyboard.set_focus(&mut f.server, next, SERIAL_COUNTER.next_serial());
    let mut events = f.events();
    field.enable();
    field.set_content_type(Hint::None, Purpose::Password);
    field.commit();
    events.extend(f.events());
    let taken_back = events.iter().position(|event| event == "commit ").unwrap();
    let applied = events.iter().position(|event| event == "done 2").unwrap();
    assert!(taken_back < applied, "{events:?}");
}

#[test]
fn an_input_method_that_goes_takes_its_composition_along() {
    let mut f = Fixture::new();
    let field = f.text_field();
    let input_method = f.input_method();
    field.enable();
    field.commit();
    input_method.set_preedit_string("a".into(), 0, 1);
    f.events();
    input_method.destroy();
    f.events();
    field.commit();
    assert_eq!(f.events(), ["done 2"]);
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
    assert_eq!(f.events(), ["done 1", "done 2"]);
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
    assert_eq!(f.events(), ["done 4"]);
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
    assert_eq!(f.events(), ["done 3", "commit c", "done 3"]);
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
    assert_eq!(f.events(), ["done 2", "commit a"]);
}

#[test]
fn a_keyboard_grab_gets_no_keys_that_are_pressed_in_a_withheld_field() {
    use zwp_text_input_v3::{ContentHint as Hint, ContentPurpose as Purpose};
    let (a, s, shift) = (30, 31, 42);

    let mut f = Fixture::new();
    let field = f.text_field();
    let input_method = f.input_method();
    let _keyboard = f.client_seat().get_keyboard(&f.queue.handle(), ());
    let grab = input_method.grab_keyboard(&f.queue.handle(), ());
    field.enable();
    field.commit();
    f.events();
    f.heard_by_input_method();
    f.keys(&[(shift, true), (a, true)]);
    assert_eq!(f.events(), NOTHING);
    assert_eq!(
        f.heard_by_input_method(),
        ["42 Pressed", "modifiers 1", "30 Pressed"]
    );

    field.set_content_type(Hint::None, Purpose::Password);
    field.commit();
    f.events();
    f.heard_by_input_method();
    // The client is told of the modifier that it missed.
    f.keys(&[(s, true)]);
    assert_eq!(f.events(), ["modifiers 1", "31 Pressed"]);
    assert_eq!(f.heard_by_input_method(), NOTHING);
    // A release follows its press.
    f.keys(&[(a, false)]);
    assert_eq!(f.events(), NOTHING);
    assert_eq!(f.heard_by_input_method(), ["modifiers 1", "30 Released"]);

    field.set_content_type(Hint::None, Purpose::Normal);
    field.commit();
    f.events();
    f.heard_by_input_method();
    f.keys(&[(s, false)]);
    assert_eq!(f.events(), ["modifiers 1", "31 Released"]);
    f.keys(&[(shift, false)]);
    assert_eq!(f.events(), NOTHING);
    let heard = f.heard_by_input_method();
    assert_eq!(heard, ["modifiers 0", "42 Released"]);

    // Taken while the field is withheld it gets nothing either.
    field.set_content_type(Hint::None, Purpose::Password);
    field.commit();
    grab.release();
    f.events();
    f.keys(&[(s, true)]);
    let _grab = input_method.grab_keyboard(&f.queue.handle(), ());
    f.events();
    f.heard_by_input_method();
    f.keys(&[(s, false), (a, true), (a, false)]);
    assert_eq!(f.heard_by_input_method(), NOTHING);
    assert_eq!(f.events(), ["31 Released", "30 Pressed", "30 Released"]);
}

#[test]
fn a_key_that_a_keyboard_grab_got_is_not_held_for_the_next_focus() {
    let (a, s) = (30, 31);

    let mut f = Fixture::new();
    let input_method = f.input_method();
    let _keyboard = f.client_seat().get_keyboard(&f.queue.handle(), ());
    f.keys(&[(s, true)]);
    let _grab = input_method.grab_keyboard(&f.queue.handle(), ());
    f.events();
    f.keys(&[(a, true)]);
    let keyboard = f.seat.get_keyboard().unwrap();
    let surface = f.server.surface.clone();
    keyboard.set_focus(&mut f.server, None, SERIAL_COUNTER.next_serial());
    keyboard.set_focus(&mut f.server, surface, SERIAL_COUNTER.next_serial());
    // The one from before the grab still is.
    assert_eq!(f.events(), ["focus [31]", "modifiers 0"]);
    f.heard_by_input_method();
    f.keys(&[(a, false)]);
    assert_eq!(f.heard_by_input_method(), ["30 Released"]);
}

#[test]
fn a_keyboard_grab_taken_in_private_is_not_told_what_is_held() {
    use zwp_text_input_v3::{ContentHint as Hint, ContentPurpose as Purpose};
    let (a, shift) = (30, 42u32);

    let mut f = Fixture::new();
    let field = f.text_field();
    let input_method = f.input_method();
    f.keys(&[(shift, true)]);
    let grabs = |f: &mut Fixture| {
        f.events();
        f.heard_by_input_method();
        let grab = input_method.grab_keyboard(&f.queue.handle(), ());
        f.events();
        let heard = f.heard_by_input_method();
        (grab, heard)
    };
    let (grab, heard) = grabs(&mut f);
    assert_eq!(heard, ["modifiers 1"]);
    grab.release();

    f.server.private = true;
    let (grab, heard) = grabs(&mut f);
    assert_eq!(heard, ["modifiers 0"]);
    f.server.private = false;
    f.keys(&[(a, true), (a, false)]);
    assert_eq!(
        f.heard_by_input_method(),
        ["modifiers 1", "30 Pressed", "30 Released"]
    );
    grab.release();

    field.enable();
    field.set_content_type(Hint::None, Purpose::Password);
    field.commit();
    assert_eq!(grabs(&mut f).1, ["modifiers 0"]);
}

#[test]
fn a_keyboard_grab_hears_of_modifiers_that_changed_without_it() {
    let (a, shift) = (30, 42u32);

    let mut f = Fixture::new();
    let input_method = f.input_method();
    let _grab = input_method.grab_keyboard(&f.queue.handle(), ());
    f.events();
    f.heard_by_input_method();
    let keyboard = f.seat.get_keyboard().unwrap();
    keyboard.input(
        &mut f.server,
        (shift + 8).into(),
        KeyState::Pressed,
        SERIAL_COUNTER.next_serial(),
        InputTime::now(),
        |_, _, _| FilterResult::Intercept(()),
    );
    f.keys(&[(a, true), (a, false)]);
    assert_eq!(
        f.heard_by_input_method(),
        ["modifiers 1", "30 Pressed", "30 Released"]
    );
}

#[test]
fn only_the_keyboard_grab_in_use_ends_it() {
    let (a, s) = (30, 31);

    let mut f = Fixture::new();
    let input_method = f.input_method();
    let first = input_method.grab_keyboard(&f.queue.handle(), ());
    let refused = f.input_method();
    let of_refused = refused.grab_keyboard(&f.queue.handle(), ());
    f.events();
    of_refused.release();
    refused.destroy();
    f.events();
    f.heard_by_input_method();
    f.keys(&[(a, true), (a, false)]);
    assert_eq!(f.heard_by_input_method(), ["30 Pressed", "30 Released"]);

    let second = input_method.grab_keyboard(&f.queue.handle(), ());
    first.release();
    f.events();
    f.heard_by_input_method();
    f.keys(&[(s, true), (s, false)]);
    assert_eq!(f.heard_by_input_method(), ["31 Pressed", "31 Released"]);
    second.release();
    f.events();
    assert!(!f.seat.get_keyboard().unwrap().is_grabbed());
}

#[test]
fn an_input_method_that_takes_the_place_of_another_has_another_id() {
    let mut f = Fixture::new();
    assert_eq!(f.seat.input_method().instance_id(), None);
    let first = f.input_method();
    let id = f.seat.input_method().instance_id();
    assert!(id.is_some());
    let _refused = f.input_method();
    assert_eq!(f.seat.input_method().instance_id(), id);
    first.destroy();
    let _second = f.input_method();
    let next = f.seat.input_method().instance_id();
    assert!(next.is_some() && next != id);
}
