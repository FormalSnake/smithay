//! What clients request while a keymap of theirs is being compiled.
//!
//! There is one queue for each client and not for each keyboard, so that what a client types with several keyboards comes in the
//! order it was typed in.

use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex, atomic::Ordering},
};

use wayland_protocols_misc::zwp_virtual_keyboard_v1::server::zwp_virtual_keyboard_v1::Request;
use wayland_server::backend::ClientId;

use crate::input::keyboard::KeymapFile;

use super::{VirtualKeyboardDevice, VirtualKeyboardHandler};

/// The most requests that wait, of one client and of all.
const MAX_REQUESTS: [usize; 2] = [1 << 16, 1 << 18];

/// The most keymaps among them, each of which keeps a file open.
const MAX_KEYMAPS: [usize; 2] = [64, 256];

#[derive(Debug)]
struct Entry {
    device: VirtualKeyboardDevice,
    request: Request,
    /// What [`VirtualKeyboardHandler::input_target`] said when the request came.
    target: u64,
}

impl Entry {
    fn is_keymap(&self) -> bool {
        matches!(self.request, Request::Keymap { .. })
    }
}

#[derive(Debug, Default)]
struct Queue {
    entries: VecDeque<Entry>,
    keymaps: usize,
    /// The number of the keymap that is being compiled and the device it is for.
    compiling: Option<(u64, VirtualKeyboardDevice)>,
    is_replayed: bool,
}

#[derive(Debug, Default)]
struct All {
    clients: HashMap<ClientId, Queue>,
    requests: usize,
    keymaps: usize,
    last: u64,
}

/// The queues of all clients of a manager. A client without one has nothing to wait for.
#[derive(Clone, Debug, Default)]
pub(super) struct Queues(Arc<Mutex<All>>);

impl Queues {
    fn is_busy(&self, client: &ClientId) -> bool {
        self.0.lock().unwrap().clients.contains_key(client)
    }

    /// Returns a device of the client that has to end since too much waits.
    fn push(&self, client: &ClientId, entry: Entry) -> Option<VirtualKeyboardDevice> {
        let all = &mut *self.0.lock().unwrap();
        let device = entry.device.clone();
        let keymaps = usize::from(entry.is_keymap());
        let queue = all.clients.entry(client.clone()).or_default();
        queue.entries.push_back(entry);
        queue.keymaps += keymaps;
        all.requests += 1;
        all.keymaps += keymaps;
        if queue.entries.len() > MAX_REQUESTS[0] || queue.keymaps > MAX_KEYMAPS[0] {
            return Some(device);
        }
        // Whoever has the most of what there is too much of, which need not be who asked last.
        let most = if all.keymaps > MAX_KEYMAPS[1] {
            all.clients.values().max_by_key(|queue| queue.keymaps)
        } else if all.requests > MAX_REQUESTS[1] {
            all.clients.values().max_by_key(|queue| queue.entries.len())
        } else {
            None
        };
        Some(most?.entries.back()?.device.clone())
    }

    /// The next request, unless that waits for a keymap.
    fn pop(&self, client: &ClientId) -> Option<Entry> {
        let all = &mut *self.0.lock().unwrap();
        let queue = all.clients.get_mut(client)?;
        if queue.compiling.is_some() {
            return None;
        }
        let entry = queue.entries.pop_front()?;
        let keymaps = usize::from(entry.is_keymap());
        queue.keymaps -= keymaps;
        all.requests -= 1;
        all.keymaps -= keymaps;
        Some(entry)
    }

    /// Forgets all that waits.
    fn clear(&self, client: &ClientId) -> VecDeque<Entry> {
        let all = &mut *self.0.lock().unwrap();
        let queue = all.clients.remove(client).unwrap_or_default();
        all.requests -= queue.entries.len();
        all.keymaps -= queue.keymaps;
        queue.entries
    }

    fn begin_keymap(&self, client: &ClientId, device: &VirtualKeyboardDevice) -> u64 {
        let all = &mut *self.0.lock().unwrap();
        all.last += 1;
        let queue = all.clients.entry(client.clone()).or_default();
        queue.compiling = Some((all.last, device.clone()));
        all.last
    }

    fn waits_for(&self, client: &ClientId, number: u64) -> bool {
        let all = self.0.lock().unwrap();
        let compiling = all.clients.get(client).and_then(|queue| queue.compiling.as_ref());
        compiling.is_some_and(|(of, _)| *of == number)
    }

    /// Ends the wait for a keymap if `is_it` says so of the one that is waited for.
    fn end_keymap(&self, client: &ClientId, is_it: impl FnOnce(u64, &VirtualKeyboardDevice) -> bool) -> bool {
        let all = &mut *self.0.lock().unwrap();
        let Some(queue) = all.clients.get_mut(client) else {
            return false;
        };
        let ended = queue.compiling.take_if(|(number, device)| is_it(*number, device));
        ended.is_some()
    }

    /// Says whether there is something to replay, and forgets the queue if nothing waits any more.
    fn has_left(&self, client: &ClientId) -> bool {
        let all = &mut *self.0.lock().unwrap();
        let Some(queue) = all.clients.get(client) else {
            return false;
        };
        if queue.is_replayed || queue.compiling.is_some() {
            return false;
        }
        let has_left = !queue.entries.is_empty();
        if !has_left {
            all.clients.remove(client);
        }
        has_left
    }

    /// Returns whether it was the other way before.
    fn set_replayed(&self, client: &ClientId, is_replayed: bool) -> bool {
        let all = &mut *self.0.lock().unwrap();
        let queue = all.clients.get_mut(client);
        queue.is_some_and(|queue| std::mem::replace(&mut queue.is_replayed, is_replayed) != is_replayed)
    }
}

/// A keymap that a client's requests wait for, see [`VirtualKeyboardHandler::compile_keymap`].
///
/// The client's virtual keyboards do nothing until [`Self::compiled`] or [`Self::refuse`] is called.
#[derive(Debug)]
#[must_use = "the client waits until it is compiled or refused"]
pub struct PendingKeymap {
    device: VirtualKeyboardDevice,
    number: u64,
}

impl PendingKeymap {
    /// The device that the keymap is for.
    pub fn device(&self) -> &VirtualKeyboardDevice {
        &self.device
    }

    /// Whether the client still waits for it. It doesn't once it is gone.
    pub fn is_wanted(&self) -> bool {
        let data = &self.device.data;
        data.queues.waits_for(&data.client.id(), self.number)
    }

    /// Gives the device its keymap and lets the client's other requests go on.
    ///
    /// With [`None`] the keymap isn't a valid one, and the device keeps the one it
    /// has. A client without any gets a `no_keymap` error on its next `key` request.
    pub fn compiled<D: VirtualKeyboardHandler>(self, state: &mut D, keymap: Option<KeymapFile>) {
        if !self.end() {
            return;
        }
        if let Some(keymap) = keymap {
            self.device.set_keymap(state, Some(keymap));
        }
        self.device.go_on(state);
    }

    /// Ends the client with a protocol error. Nothing it requested since is done.
    pub fn refuse<D: VirtualKeyboardHandler>(self, state: &mut D, message: &str) {
        if self.end() {
            self.device.fail(state, message);
        }
    }

    fn end(&self) -> bool {
        let data = &self.device.data;
        data.queues
            .end_keymap(&data.client.id(), |number, _| number == self.number)
    }
}

/// Requests of a client that have waited for a keymap and are due, see [`VirtualKeyboardHandler::replay_requests`].
#[derive(Debug)]
#[must_use = "the client waits until they are replayed"]
pub struct WaitingRequests(VirtualKeyboardDevice);

impl WaitingRequests {
    /// Does at most this many of the requests, and at least one.
    ///
    /// [`VirtualKeyboardHandler::replay_requests`] is called again for what is left.
    pub fn replay<D: VirtualKeyboardHandler>(self, state: &mut D, most: usize) {
        let data = &self.0.data;
        let client = data.client.id();
        if !data.queues.set_replayed(&client, true) {
            return;
        }
        for _ in 0..most.max(1) {
            let Some(entry) = data.queues.pop(&client) else {
                break;
            };
            if entry.device.data.is_gone.load(Ordering::Relaxed) {
                continue;
            }
            let is_stale = state.input_target(&entry.device) != entry.target;
            entry.device.perform(state, entry.request, is_stale);
        }
        data.queues.set_replayed(&client, false);
        self.0.go_on(state);
    }
}

impl VirtualKeyboardDevice {
    /// Does what a client requests, or has it wait for its turn.
    pub(super) fn requested<D: VirtualKeyboardHandler>(&self, state: &mut D, request: Request) {
        let client = self.data.client.id();
        if !self.data.queues.is_busy(&client) {
            self.perform(state, request, false);
            return;
        }
        let entry = Entry {
            device: self.clone(),
            request,
            target: state.input_target(self),
        };
        if let Some(most) = self.data.queues.push(&client, entry) {
            most.fail(state, "too many requests wait for a keymap.");
        }
    }

    /// The keyboard's object is gone.
    pub(super) fn gone<D: VirtualKeyboardHandler>(&self, state: &mut D) {
        let (data, client) = (&self.data, self.data.client.id());
        // What was typed before the client destroyed the keyboard is still typed. A client that is gone without that
        // is one that has failed.
        if data.is_destroyed.load(Ordering::Relaxed) && data.queues.is_busy(&client) {
            let entry = Entry {
                device: self.clone(),
                request: Request::Destroy,
                target: 0,
            };
            if let Some(most) = data.queues.push(&client, entry) {
                most.fail(state, "too many requests wait for a keymap.");
            }
            return;
        }
        data.is_gone.store(true, Ordering::Relaxed);
        data.queues.end_keymap(&client, |_, device| device == self);
        self.removed(state);
        self.go_on(state);
    }

    /// Has the handler replay what waits, if that is due.
    fn go_on<D: VirtualKeyboardHandler>(&self, state: &mut D) {
        if self.data.queues.has_left(&self.data.client.id()) {
            state.replay_requests(WaitingRequests(self.clone()));
        }
    }

    /// Ends the client and forgets what it has requested.
    pub(super) fn fail<D: VirtualKeyboardHandler>(&self, state: &mut D, message: &str) {
        let left = self.data.queues.clear(&self.data.client.id());
        self.post_error(message);
        for entry in left {
            // The other devices are removed with their objects, which these no longer have.
            if matches!(entry.request, Request::Destroy) {
                entry.device.removed(state);
            }
        }
    }

    /// Has the client wait for a keymap of this device.
    pub(super) fn begin_keymap(&self) -> PendingKeymap {
        PendingKeymap {
            device: self.clone(),
            number: self.data.queues.begin_keymap(&self.data.client.id(), self),
        }
    }
}
