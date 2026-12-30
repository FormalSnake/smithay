//! Implementation of the `zwp_virtual_keyboard_v1` protocol.
//!
//! A virtual keyboard is exposed as a regular input device instead of being
//! wired straight to the seat. Requests are converted into
//! [`VirtualKeyboardBackend`] [`InputEvent`]s and passed to
//! [`VirtualKeyboardHandler::process_virtual_keyboard_event`] so synthetic
//! input is handled the same way as a real one (making compositor bindings,
//! idle handling, and focus all behave properly).
//!
//! The device shows up (as [`InputEvent::DeviceAdded`]) only after the initial
//! keymap is sent since the keycodes don't mean anything without one. The
//! device is removed when the client destroys the keyboard, after releasing any
//! held keys (see [`InputEvent::DeviceRemoved`]).
//!
//! Modifiers set directly through the `modifiers` request are not reset on
//! DeviceRemoved since the masks are absolute, and a virtual keyboard using the
//! seat's keymap shares its modifier state with the other devices. The
//! compositor is responsible for choosing if/how to reconcile the modifier
//! state on virtual keyboard removal (e.g., by tracking the bits set by it).
//!
//! Some clients (e.g., IMEs like fcitx) grab the keyboard and forward unhandled
//! keys through a virtual keyboard of their own. Those must not be passed back
//! to the grab, otherwise it may loop infinitely.
//!
//! ```ignore
//! let grab_client = seat.input_method().keyboard_grab_client();
//! if grab_client.is_some() && grab_client == device.client() {
//!     keyboard.input_forward_bypassing_grab(state, keycode, key_state, serial, time, true);
//! } else {
//!     keyboard.input_from_source(device.source(), state, keycode, key_state, serial, time, filter);
//! }
//! ```
//!
//! Since the keycodes belong to the client's keymap, not the seat, it must be
//! activated (see [`VirtualKeyboardDevice::keymap`]) before handling them. A
//! client may send the `no_keymap` format to use the existing seat keymap, in
//! which case it will be `None`.
//!
//! A client's keymap can take long to compile. [`VirtualKeyboardHandler::compile_keymap`]
//! does it in place unless the compositor implements it, e.g. to do it in another
//! process. What the client requests meanwhile, with any of its virtual keyboards,
//! waits for the keymap. See [`VirtualKeyboardHandler::input_target`] for what
//! happens to it when the keyboard focus changes, and
//! [`VirtualKeyboardHandler::replay_requests`] for how much is done at a time.
//!
//! Requests with no [`InputEvent`] equivalent are [`InputEvent::Special`] (see
//! [`VirtualKeyboardSpecialEvent`]).
//!
//! ```
//! use smithay::backend::input::InputEvent;
//! use smithay::wayland::virtual_keyboard::{
//!     VirtualKeyboardManagerState, VirtualKeyboardBackend, VirtualKeyboardHandler,
//! };
//! # use smithay::reexports::wayland_server::Display;
//!
//! # struct State;
//!
//! smithay::delegate_dispatch2!(State);
//!
//! # let mut display = Display::<State>::new().unwrap();
//! # let display_handle = display.handle();
//!
//! impl VirtualKeyboardHandler for State {
//!     fn process_virtual_keyboard_event(&mut self, event: InputEvent<VirtualKeyboardBackend>) {
//!         // process_input_event(event);
//!     }
//! }
//!
//! // The function decides which clients may create keyboards.
//! VirtualKeyboardManagerState::new::<State, _>(&display_handle, |_client| true);
//! ```

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use tracing::warn;
use wayland_protocols_misc::zwp_virtual_keyboard_v1::server::{
    zwp_virtual_keyboard_manager_v1::{self, ZwpVirtualKeyboardManagerV1},
    zwp_virtual_keyboard_v1::{self, ZwpVirtualKeyboardV1},
};
use wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, backend::ClientId,
    backend::GlobalId, backend::protocol::ProtocolError, protocol::wl_keyboard::KeymapFormat,
    protocol::wl_seat::WlSeat,
};

use crate::backend::input::{InputEvent, InputTime, KeyState};
use crate::input::keyboard::{KeyboardSource, KeymapFile};
use crate::wayland::{Dispatch2, GlobalDispatch2};

const MANAGER_VERSION: u32 = 1;

mod input;
mod keymap;
mod waiting;

pub use input::{
    VirtualKeyboardBackend, VirtualKeyboardDevice, VirtualKeyboardKeyEvent, VirtualKeyboardSpecialEvent,
};
pub use keymap::{ClientKeymap, MAX_KEYMAP_SIZE};
pub use waiting::{PendingKeymap, WaitingRequests};

use waiting::Queues;

/// Handler for virtual keyboard input events.
pub trait VirtualKeyboardHandler {
    /// Handle an event from a virtual keyboard.
    ///
    /// Process it the same way as any other
    /// [`InputBackend`](crate::backend::input::InputBackend).
    fn process_virtual_keyboard_event(&mut self, event: InputEvent<VirtualKeyboardBackend>);

    /// Compile a keymap that a client sent.
    ///
    /// The implementation has to end in a call of [`PendingKeymap::compiled`] or
    /// [`PendingKeymap::refuse`], now or later. Until then all requests of the
    /// client's virtual keyboards wait. A client has one keymap compiled at a time.
    ///
    /// The default implementation blocks until the keymap is compiled.
    fn compile_keymap(&mut self, pending: PendingKeymap, keymap: ClientKeymap)
    where
        Self: Sized,
    {
        let keymap = keymap.compile().map(|keymap| KeymapFile::new(&keymap));
        pending.compiled(self, keymap);
    }

    /// Do what a client requested while it waited for a keymap.
    ///
    /// The implementation has to end in a call of [`WaitingRequests::replay`], now
    /// or later. One that wants others to have a turn in between does a part of
    /// the requests and returns to its event loop when it is called for the rest.
    ///
    /// The default implementation does all of them at once.
    fn replay_requests(&mut self, requests: WaitingRequests)
    where
        Self: Sized,
    {
        requests.replay(self, usize::MAX);
    }

    /// A number that stands for what the input of `device` goes to now.
    ///
    /// Return another one each time that the keyboard focus changes. A key press
    /// that has waited for a keymap is dropped if this changed since, so that it
    /// doesn't end up in a window it wasn't meant for. Modifiers that have waited
    /// as long are only handled with the next key press that is not dropped, since
    /// they say what is held from then on.
    ///
    /// By default all input counts as meant for whatever has the focus in its turn.
    fn input_target(&self, device: &VirtualKeyboardDevice) -> u64 {
        let _ = device;
        0
    }
}

/// State of wp misc virtual keyboard protocol
#[derive(Debug)]
pub struct VirtualKeyboardManagerState {
    global: GlobalId,
}

/// Data associated with a VirtualKeyboardManager global.
#[allow(missing_debug_implementations)]
pub struct VirtualKeyboardManagerGlobalData {
    filter: Box<dyn for<'c> Fn(&'c Client) -> bool + Send + Sync>,
    queues: Queues,
}

/// User data for ZwpVirtualKeyboardManagerV1
#[derive(Debug)]
pub struct VirtualKeyboardManagerUserData {
    queues: Queues,
}

impl VirtualKeyboardManagerState {
    /// Initialize a virtual keyboard manager global.
    pub fn new<D, F>(display: &DisplayHandle, filter: F) -> Self
    where
        D: GlobalDispatch<ZwpVirtualKeyboardManagerV1, VirtualKeyboardManagerGlobalData>,
        D: Dispatch<ZwpVirtualKeyboardManagerV1, VirtualKeyboardManagerUserData>,
        D: Dispatch<ZwpVirtualKeyboardV1, VirtualKeyboardUserData>,
        D: VirtualKeyboardHandler,
        D: 'static,
        F: for<'c> Fn(&'c Client) -> bool + Send + Sync + 'static,
    {
        let data = VirtualKeyboardManagerGlobalData {
            filter: Box::new(filter),
            queues: Queues::default(),
        };
        let global = display.create_global::<D, ZwpVirtualKeyboardManagerV1, _>(MANAGER_VERSION, data);

        Self { global }
    }

    /// Get the id of ZwpVirtualKeyboardManagerV1 global.
    pub fn global(&self) -> GlobalId {
        self.global.clone()
    }
}

impl<D> GlobalDispatch2<ZwpVirtualKeyboardManagerV1, D> for VirtualKeyboardManagerGlobalData
where
    D: Dispatch<ZwpVirtualKeyboardManagerV1, VirtualKeyboardManagerUserData>,
    D: Dispatch<ZwpVirtualKeyboardV1, VirtualKeyboardUserData>,
    D: VirtualKeyboardHandler,
    D: 'static,
{
    fn bind(
        &self,
        _: &mut D,
        _: &DisplayHandle,
        _: &Client,
        resource: New<ZwpVirtualKeyboardManagerV1>,
        data_init: &mut DataInit<'_, D>,
    ) {
        let queues = self.queues.clone();
        data_init.init(resource, VirtualKeyboardManagerUserData { queues });
    }

    fn can_view(&self, client: &Client) -> bool {
        (self.filter)(client)
    }
}

impl<D> Dispatch2<ZwpVirtualKeyboardManagerV1, D> for VirtualKeyboardManagerUserData
where
    D: Dispatch<ZwpVirtualKeyboardV1, VirtualKeyboardUserData>,
    D: VirtualKeyboardHandler,
    D: 'static,
{
    fn request(
        &self,
        _state: &mut D,
        client: &Client,
        _resource: &ZwpVirtualKeyboardManagerV1,
        request: zwp_virtual_keyboard_manager_v1::Request,
        display: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        match request {
            zwp_virtual_keyboard_manager_v1::Request::CreateVirtualKeyboard { seat, id } => {
                data_init.init(
                    id,
                    VirtualKeyboardUserData {
                        data: Arc::new(VirtualKeyboardData {
                            seat,
                            client: client.clone(),
                            display: display.clone(),
                            queues: self.queues.clone(),
                            is_destroyed: AtomicBool::new(false),
                            is_gone: AtomicBool::new(false),
                            has_keymap: AtomicBool::new(false),
                            keymap: Mutex::new(None),
                            pressed_keys: Mutex::new(Vec::new()),
                            dropped_keys: Mutex::new(HashSet::new()),
                            late_modifiers: Mutex::new(None),
                            source: KeyboardSource::new_auxiliary(),
                        }),
                    },
                );
            }
            _ => unreachable!(),
        }
    }
}

/// User data for ZwpVirtualKeyboardV1
#[derive(Debug)]
pub struct VirtualKeyboardUserData {
    data: Arc<VirtualKeyboardData>,
}

#[derive(Debug)]
struct VirtualKeyboardData {
    seat: WlSeat,
    client: Client,
    display: DisplayHandle,
    queues: Queues,
    /// The client has destroyed the keyboard, which is not how it ends when the client does.
    is_destroyed: AtomicBool,
    /// Nothing that still waits for this keyboard is done.
    is_gone: AtomicBool,
    /// Whether a keymap request was accepted. Even if set, there may still be
    /// no keymap if `no_keymap` was explicitly requested.
    has_keymap: AtomicBool,
    keymap: Mutex<Option<KeymapFile>>,
    pressed_keys: Mutex<Vec<u32>>,
    /// The keys whose press was dropped, and whose release is as well.
    dropped_keys: Mutex<HashSet<u32>>,
    /// The last `modifiers` request that came too late for what it was meant for.
    late_modifiers: Mutex<Option<zwp_virtual_keyboard_v1::Request>>,
    source: KeyboardSource,
}

impl VirtualKeyboardUserData {
    fn device(&self, keyboard: &ZwpVirtualKeyboardV1) -> VirtualKeyboardDevice {
        VirtualKeyboardDevice {
            keyboard: keyboard.clone(),
            data: self.data.clone(),
        }
    }
}

impl<D> Dispatch2<ZwpVirtualKeyboardV1, D> for VirtualKeyboardUserData
where
    D: VirtualKeyboardHandler + 'static,
{
    fn request(
        &self,
        state: &mut D,
        _client: &Client,
        virtual_keyboard: &ZwpVirtualKeyboardV1,
        request: zwp_virtual_keyboard_v1::Request,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        // The device is removed in `destroyed`, which follows.
        if matches!(request, zwp_virtual_keyboard_v1::Request::Destroy) {
            self.data.is_destroyed.store(true, Ordering::Relaxed);
            return;
        }
        self.device(virtual_keyboard).requested(state, request);
    }

    fn destroyed(&self, state: &mut D, _client: ClientId, virtual_keyboard: &ZwpVirtualKeyboardV1) {
        self.device(virtual_keyboard).gone(state);
    }
}

impl VirtualKeyboardDevice {
    fn set_keymap<D: VirtualKeyboardHandler>(&self, state: &mut D, keymap: Option<KeymapFile>) {
        *self.data.keymap.lock().unwrap() = keymap;
        let device = self.clone();
        state.process_virtual_keyboard_event(if self.data.has_keymap.swap(true, Ordering::Relaxed) {
            InputEvent::Special(VirtualKeyboardSpecialEvent::KeymapChanged { device })
        } else {
            InputEvent::DeviceAdded { device }
        });
    }

    /// Ends the client, whether or not the keyboard still has an object that can have an error.
    fn post_error(&self, message: &str) {
        let code = zwp_virtual_keyboard_v1::Error::NoKeymap;
        if self.keyboard.is_alive() {
            self.keyboard.post_error(code, message);
            return;
        }
        let error = ProtocolError {
            code: code as u32,
            object_id: self.keyboard.id().protocol_id(),
            object_interface: ZwpVirtualKeyboardV1::interface().name.into(),
            message: message.into(),
        };
        self.data.client.kill(&self.data.display, error);
    }

    /// Does what the client requested. With `is_stale` that was meant for something that has
    /// lost the keyboard focus since.
    fn perform<D: VirtualKeyboardHandler>(
        &self,
        state: &mut D,
        request: zwp_virtual_keyboard_v1::Request,
        is_stale: bool,
    ) {
        match request {
            zwp_virtual_keyboard_v1::Request::Keymap { format, fd, size } => {
                if format == KeymapFormat::NoKeymap as u32 {
                    // Use the current seat keymap to process keycodes.
                    self.set_keymap(state, None);
                } else if format == KeymapFormat::XkbV1 as u32 {
                    let Some(keymap) = ClientKeymap::new(fd, size as usize) else {
                        let most = format!("a keymap has at most {MAX_KEYMAP_SIZE} bytes, not {size}.");
                        self.fail(state, &most);
                        return;
                    };
                    let pending = self.begin_keymap();
                    state.compile_keymap(pending, keymap);
                } else {
                    // TODO: uncomment this once zwp_virtual_keyboard_v1 is updated
                    // virtual_keyboard.post_error(
                    //     zwp_virtual_keyboard_v1::Error::InvalidKeymapFormat,
                    //     "invalid keymap format",
                    // );
                    warn!("Client sent an unsupported keymap format: {format}");
                }
            }
            zwp_virtual_keyboard_v1::Request::Key {
                time,
                key,
                state: key_state,
            } => {
                if !self.data.has_keymap.load(Ordering::Relaxed) {
                    self.fail(state, "`key` sent before keymap.");
                    return;
                }

                // In wlroots, this is passed through if it isn't 0 or 1, but
                // smithay key states are enums, so we need to choose pressed or
                // released (repeated isn't available until wl_keyboard v10).
                let key_state = match key_state {
                    0 => KeyState::Released,
                    // Repeated is sent zero or more times after Pressed and
                    // before Released.
                    // 2 => KeyState::Repeated,
                    _ => KeyState::Pressed,
                };

                if key_state == KeyState::Pressed {
                    if is_stale {
                        self.data.dropped_keys.lock().unwrap().insert(key);
                        return;
                    }
                    self.data.dropped_keys.lock().unwrap().remove(&key);
                    let late = self.data.late_modifiers.lock().unwrap().take();
                    if let Some(late) = late {
                        self.perform(state, late, false);
                    }
                } else if self.data.dropped_keys.lock().unwrap().remove(&key) {
                    return;
                }

                // Tracked so `destroyed` can release held keys.
                {
                    let mut pressed = self.data.pressed_keys.lock().unwrap();
                    match key_state {
                        KeyState::Pressed => {
                            if !pressed.contains(&key) {
                                pressed.push(key);
                            }
                        }
                        KeyState::Released => pressed.retain(|pressed| *pressed != key),
                    }
                }

                state.process_virtual_keyboard_event(InputEvent::Keyboard {
                    event: VirtualKeyboardKeyEvent {
                        device: self.clone(),
                        time,
                        key,
                        state: key_state,
                    },
                });
            }
            zwp_virtual_keyboard_v1::Request::Modifiers {
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
            } => {
                if !self.data.has_keymap.load(Ordering::Relaxed) {
                    self.fail(state, "`modifiers` sent before keymap.");
                    return;
                }

                *self.data.late_modifiers.lock().unwrap() =
                    is_stale.then_some(zwp_virtual_keyboard_v1::Request::Modifiers {
                        mods_depressed,
                        mods_latched,
                        mods_locked,
                        group,
                    });
                if is_stale {
                    return;
                }

                state.process_virtual_keyboard_event(InputEvent::Special(
                    VirtualKeyboardSpecialEvent::Modifiers {
                        device: self.clone(),
                        mods_depressed,
                        mods_latched,
                        mods_locked,
                        group,
                    },
                ));
            }
            zwp_virtual_keyboard_v1::Request::Destroy => self.removed(state),
            _ => unreachable!(),
        }
    }

    fn removed<D: VirtualKeyboardHandler>(&self, state: &mut D) {
        // The device only exists once a keymap request was accepted.
        if !self.data.has_keymap.swap(false, Ordering::Relaxed) {
            return;
        }

        let device = self.clone();

        // A client may destroy the keyboard, or die, with keys still down.
        // Release them here like how libinput does with an unplugged keyboard.
        let pressed = std::mem::take(&mut *self.data.pressed_keys.lock().unwrap());
        let time = InputTime::now().millis();
        for key in pressed.into_iter().rev() {
            state.process_virtual_keyboard_event(InputEvent::Keyboard {
                event: VirtualKeyboardKeyEvent {
                    device: device.clone(),
                    time,
                    key,
                    state: KeyState::Released,
                },
            });
        }

        // Modifiers set through the `modifiers` request are deliberately not
        // cleared since the masks are absolute, and a virtual keyboard using
        // the seat's keymap (either by sending `no_keymap`, or the same one)
        // shares the seat's xkb state, so an all-zero mask would clear
        // modifiers set by other devices. A virtual keyboard with its own
        // keymap doesn't have this problem, since the seat's xkb state is
        // rebuilt when the compositor switches keymaps back.
        //
        // The compositor should reconcile the modifier state itself on
        // DeviceRemoved (e.g., based on the bits the virtual keyboard actually
        // changed).
        state.process_virtual_keyboard_event(InputEvent::DeviceRemoved { device });
    }
}
