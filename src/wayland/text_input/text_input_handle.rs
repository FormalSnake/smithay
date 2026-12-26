use std::mem;
use std::sync::{Arc, Mutex};

use tracing::debug;
use wayland_protocols::wp::text_input::zv3::server::zwp_text_input_v3::{
    self, ChangeCause, ContentHint, ContentPurpose, ZwpTextInputV3,
};
use wayland_server::backend::{ClientId, ObjectId};
use wayland_server::{Resource, protocol::wl_surface::WlSurface};

use crate::input::SeatHandler;
use crate::utils::{Logical, Rectangle};
use crate::wayland::{Dispatch2, input_method::InputMethodHandle, text_input::TextInputActivation};

#[derive(Default, Debug)]
pub(crate) struct TextInput {
    instances: Vec<Instance>,
    focus: Option<WlSurface>,
    active_text_input_id: Option<ObjectId>,
    /// The active text input is not for input methods, see
    /// [`TextInputActivation::input_method_may_use`].
    withheld: bool,
    compositor_input_method: bool,
    composition: Composition,
}

/// What an input method is not done with in the active field.
#[derive(Default, Debug)]
struct Composition {
    /// As of the last `done`.
    preedit: Option<Preedit>,
    /// For the next `done`.
    pending: Option<Preedit>,
    /// An input method has sent something that waits for its `done`.
    unfinished: bool,
}

/// A text and where the cursor begins and ends in it.
type Preedit = (String, i32, i32);

impl Composition {
    /// Forget it as the field it was for goes. `text_input` still has what was sent without a
    /// `done`, and the next one, for whatever field that is, would apply it.
    fn end(&mut self, text_input: &ZwpTextInputV3) {
        if self.unfinished {
            take_back(text_input);
        }
        *self = Self::default();
    }
}

/// Take back what a text-input was sent, as of the next `done`.
fn take_back(text_input: &ZwpTextInputV3) {
    text_input.preedit_string(None, 0, 0);
    text_input.commit_string(None);
    text_input.delete_surrounding_text(0, 0);
}

impl TextInput {
    fn with_focused_client_all_text_inputs<F>(&mut self, mut f: F)
    where
        F: FnMut(&ZwpTextInputV3, &WlSurface, u32),
    {
        if let Some(surface) = self.focus.as_ref().filter(|surface| surface.is_alive()) {
            for text_input in self.instances.iter() {
                let instance_id = text_input.instance.id();
                if instance_id.same_client_as(&surface.id()) {
                    f(&text_input.instance, surface, text_input.serial);
                }
            }
        };
    }

    fn with_active_text_input<F>(&mut self, mut f: F)
    where
        F: FnMut(&ZwpTextInputV3, &WlSurface, u32),
    {
        let active_id = match &self.active_text_input_id {
            Some(active_text_input_id) => active_text_input_id,
            None => return,
        };

        let surface = match self.focus.as_ref().filter(|surface| surface.is_alive()) {
            Some(surface) => surface,
            None => return,
        };

        let surface_id = surface.id();
        if let Some(text_input) = self
            .instances
            .iter()
            .filter(|instance| instance.instance.id().same_client_as(&surface_id))
            .find(|instance| &instance.instance.id() == active_id)
        {
            f(&text_input.instance, surface, text_input.serial);
        }
    }
}

/// What a client said about its enabled text field, as of its last commit.
#[derive(Debug, Clone, PartialEq)]
pub struct TextField {
    /// The focused surface the field is in.
    pub surface: WlSurface,
    /// The area around the caret in coordinates of `surface`, or `None` for a client that never
    /// said where it is.
    pub cursor_rectangle: Option<Rectangle<i32, Logical>>,
    /// Hints on the content, such as that it is sensitive or multi-line.
    ///
    /// Before remembering or showing what is entered, look at
    /// [`HiddenText`](ContentHint::HiddenText) and [`SensitiveData`](ContentHint::SensitiveData)
    /// as well as at the purpose: a client can say it either way. [`ContentHint::None`] with
    /// [`ContentPurpose::Normal`] is also what a client that said nothing has, so it means
    /// unknown and not harmless.
    pub content_hint: ContentHint,
    /// The kind of content, such as a password or a number.
    pub content_purpose: ContentPurpose,
}

/// Handle to text input instances
#[derive(Default, Debug, Clone)]
pub struct TextInputHandle {
    pub(crate) inner: Arc<Mutex<TextInput>>,
}

impl TextInputHandle {
    pub(super) fn add_instance(&self, instance: &ZwpTextInputV3) {
        let mut inner = self.inner.lock().unwrap();
        inner.instances.push(Instance {
            instance: instance.clone(),
            serial: 0,
            pending_state: Default::default(),
            cursor_rectangle: None,
            content_type: None,
        });
    }

    fn increment_serial(&self, text_input: &ZwpTextInputV3) {
        if let Some(instance) = self
            .inner
            .lock()
            .unwrap()
            .instances
            .iter_mut()
            .find(|instance| instance.instance == *text_input)
        {
            instance.serial += 1
        }
    }

    /// Return the currently focused surface.
    pub fn focus(&self) -> Option<WlSurface> {
        self.inner.lock().unwrap().focus.clone()
    }

    /// Advance the focus for the client to `surface`.
    ///
    /// This doesn't send any 'enter' or 'leave' events.
    pub fn set_focus(&self, surface: Option<WlSurface>) {
        self.inner.lock().unwrap().focus = surface;
    }

    /// Send `leave` on the text-input instance for the currently focused
    /// surface.
    pub fn leave(&self) {
        let mut guard = self.inner.lock().unwrap();
        let inner = &mut *guard;
        // Its surface may be gone already, and the text input is used for the next one.
        let active = inner.instances.iter().find(|text_input| {
            Some(text_input.instance.id()).as_ref() == inner.active_text_input_id.as_ref()
        });
        match active {
            Some(text_input) => inner.composition.end(&text_input.instance),
            None => inner.composition = Composition::default(),
        }
        // Leaving clears the active text input.
        inner.active_text_input_id = None;
        inner.withheld = false;
        // NOTE: we implement it in a symmetrical way with `enter`.
        inner.with_focused_client_all_text_inputs(|text_input, focus, _| {
            text_input.leave(focus);
        });
    }

    /// Send `enter` on the text-input instance for the currently focused
    /// surface.
    pub fn enter(&self) {
        let mut inner = self.inner.lock().unwrap();
        // NOTE: protocol states that if we have multiple text inputs enabled, `enter` must
        // be send for each of them.
        inner.with_focused_client_all_text_inputs(|text_input, focus, _| {
            text_input.enter(focus);
        });
    }

    /// Have the compositor act as the input method for this seat.
    ///
    /// While enabled, `enter` is delivered to the focused text-input even when no real
    /// `zwp_input_method_v2` is bound, so the compositor can `commit_string` into it (e.g. for
    /// remote-desktop text injection). Toggling this sends `enter`/`leave` for the current
    /// focus immediately; subsequent focus changes are handled by the keyboard focus logic.
    pub fn set_compositor_input_method(&self, active: bool) {
        {
            let mut inner = self.inner.lock().unwrap();
            if inner.compositor_input_method == active {
                return;
            }
            inner.compositor_input_method = active;
        }
        if active {
            self.enter();
        } else {
            self.leave();
        }
    }

    /// Whether the compositor is currently acting as the input method for this seat
    /// (see [`set_compositor_input_method`](Self::set_compositor_input_method)).
    pub fn compositor_input_method(&self) -> bool {
        self.inner.lock().unwrap().compositor_input_method
    }

    /// The text field that is enabled on the focused surface, if there is one.
    ///
    /// Known while an input method is bound or the compositor is one (see
    /// [`set_compositor_input_method`](Self::set_compositor_input_method)), so a compositor can
    /// open its own popup at the caret. [`TextInputActivation`] tells when a field is enabled
    /// and disabled; a focus change ends it without a call there.
    pub fn text_field(&self) -> Option<TextField> {
        let inner = self.inner.lock().unwrap();
        let surface = inner.focus.as_ref().filter(|surface| surface.is_alive())?;
        let active_id = inner.active_text_input_id.as_ref()?;
        let instance = inner.instances.iter().find(|instance| {
            instance.instance.id() == *active_id && active_id.same_client_as(&surface.id())
        })?;
        let (content_hint, content_purpose) = instance
            .content_type
            .unwrap_or((ContentHint::None, ContentPurpose::Normal));
        Some(TextField {
            surface: surface.clone(),
            cursor_rectangle: instance.cursor_rectangle,
            content_hint,
            content_purpose,
        })
    }

    /// The `discard_state` is used when the input-method signaled that
    /// the state should be discarded and wrong serial sent.
    pub fn done(&self, discard_state: bool) {
        let mut inner = self.inner.lock().unwrap();
        inner.composition.preedit = inner.composition.pending.take();
        inner.composition.unfinished = false;
        inner.with_active_text_input(|text_input, _, serial| {
            if discard_state {
                debug!("discarding text-input state due to serial");
                // Discarding is done by sending non-matching serial.
                text_input.done(0);
            } else {
                text_input.done(serial);
            }
        });
    }

    /// Set the text that is being composed in the active field, as of the next [`done`](Self::done).
    ///
    /// Unlike `preedit_string` on the text-input itself, this has the composition stay when a
    /// commit of the client is answered.
    pub fn preedit_string(&self, text: Option<String>, cursor_begin: i32, cursor_end: i32) {
        let mut inner = self.inner.lock().unwrap();
        inner.with_active_text_input(|text_input, _, _| {
            text_input.preedit_string(text.clone(), cursor_begin, cursor_end);
        });
        inner.composition.pending = text
            .filter(|text| !text.is_empty())
            .map(|text| (text, cursor_begin, cursor_end));
        inner.composition.unfinished = true;
    }

    /// Tell the client that its last commit has arrived.
    ///
    /// A client may hold back its cursor rectangle and surrounding text until the serial of a
    /// `done` is the number of its commits. Chromium does. A `done` also ends a composition that
    /// is not sent along with it.
    fn answer_commit(&self) {
        let mut inner = self.inner.lock().unwrap();
        if inner.composition.unfinished {
            return;
        }
        let preedit = inner.composition.preedit.clone();
        inner.with_active_text_input(|text_input, _, serial| {
            if let Some((text, begin, end)) = &preedit {
                text_input.preedit_string(Some(text.clone()), *begin, *end);
            }
            text_input.done(serial);
        });
    }

    /// Access the text-input instances for the currently focused surface.
    pub fn with_focused_text_input<F>(&self, mut f: F)
    where
        F: FnMut(&ZwpTextInputV3, &WlSurface),
    {
        let mut inner = self.inner.lock().unwrap();
        inner.with_focused_client_all_text_inputs(|ti, surface, _| {
            f(ti, surface);
        });
    }

    /// Access the active text-input instance for the currently focused surface.
    pub fn with_active_text_input<F>(&self, mut f: F)
    where
        F: FnMut(&ZwpTextInputV3, &WlSurface),
    {
        let mut inner = self.inner.lock().unwrap();
        inner.with_active_text_input(|ti, surface, _| {
            f(ti, surface);
        });
    }

    /// Access the active text-input instance on behalf of an input method, unless the field is
    /// withheld from it.
    pub(crate) fn with_text_input_of_input_method<F>(&self, mut f: F)
    where
        F: FnMut(&ZwpTextInputV3),
    {
        if !self.withheld() {
            self.inner.lock().unwrap().composition.unfinished = true;
            self.with_active_text_input(|ti, _| f(ti));
        }
    }

    /// Whether the active field is withheld from input methods.
    pub(crate) fn withheld(&self) -> bool {
        self.inner.lock().unwrap().withheld
    }

    /// Take back what an input method has sent to the active field, applied or not.
    pub(crate) fn drop_input_method_state(&self) {
        self.inner.lock().unwrap().composition = Composition::default();
        self.with_active_text_input(|ti, _surface| take_back(ti));
        self.done(false);
    }

    /// Call the callback with the serial of the active text_input or with the passed
    /// `default` one when empty.
    pub(crate) fn active_text_input_serial_or_default<F>(&self, default: u32, mut callback: F)
    where
        F: FnMut(u32),
    {
        let mut inner = self.inner.lock().unwrap();
        let mut should_default = true;
        inner.with_active_text_input(|_, _, serial| {
            should_default = false;
            callback(serial);
        });
        if should_default {
            callback(default)
        }
    }
}

/// User data of ZwpTextInputV3 object
#[derive(Debug)]
pub struct TextInputUserData {
    pub(super) handle: TextInputHandle,
    pub(crate) input_method_handle: InputMethodHandle,
}

impl<D> Dispatch2<ZwpTextInputV3, D> for TextInputUserData
where
    D: SeatHandler,
    D: TextInputActivation,
    D: 'static,
{
    fn request(
        &self,
        state: &mut D,
        _client: &wayland_server::Client,
        resource: &ZwpTextInputV3,
        request: zwp_text_input_v3::Request,
        _dhandle: &wayland_server::DisplayHandle,
        _data_init: &mut wayland_server::DataInit<'_, D>,
    ) {
        // Always increment serial to not desync with clients.
        if matches!(request, zwp_text_input_v3::Request::Commit) {
            self.handle.increment_serial(resource);
        }

        // Discard requests without any active input method instance, unless the compositor
        // itself is acting as the input method for this seat (the text-injection escape hatch).
        // In that case we still process enable/commit so the focused client becomes the active
        // text input and the compositor can `commit_string` into it.
        if !self.input_method_handle.has_instance() && !self.handle.compositor_input_method() {
            debug!("discarding text-input request without IME running");
            return;
        }

        let focus = match self.handle.focus() {
            Some(focus) if focus.id().same_client_as(&resource.id()) => focus,
            _ => {
                debug!("discarding text-input request for unfocused client");
                return;
            }
        };

        let mut guard = self.handle.inner.lock().unwrap();
        let inner = &mut *guard;
        let Some(instance) = inner
            .instances
            .iter_mut()
            .find(|instance| instance.instance == *resource)
        else {
            debug!("got request for untracked text-input");
            return;
        };
        let pending_state = &mut instance.pending_state;

        match request {
            zwp_text_input_v3::Request::Enable => {
                pending_state.enable = Some(true);
            }
            zwp_text_input_v3::Request::Disable => {
                pending_state.enable = Some(false);
            }
            zwp_text_input_v3::Request::SetSurroundingText { text, cursor, anchor } => {
                pending_state.surrounding_text = Some((text, cursor as u32, anchor as u32));
            }
            zwp_text_input_v3::Request::SetTextChangeCause { cause } => {
                // Guard against clients sending us unknown values from future versions.
                let cause = cause.into_result().unwrap_or(ChangeCause::Other);
                pending_state.text_change_cause = Some(cause);
            }
            zwp_text_input_v3::Request::SetContentType { hint, purpose } => {
                // Guard against clients sending us unknown values from future versions.
                let hint = ContentHint::from_bits_truncate(u32::from(hint));
                let purpose = purpose.into_result().unwrap_or(ContentPurpose::Normal);
                pending_state.content_type = Some((hint, purpose));
            }
            zwp_text_input_v3::Request::SetCursorRectangle { x, y, width, height } => {
                // A caret can be a line, but a fully empty rectangle has no cursor area.
                pending_state.cursor_rectangle = (width >= 0 && height >= 0 && (width > 0 || height > 0))
                    .then(|| Rectangle::new((x, y).into(), (width, height).into()));
            }
            zwp_text_input_v3::Request::Commit => {
                let mut new_state = mem::take(pending_state);
                let active_text_input_id = &mut inner.active_text_input_id;

                if active_text_input_id.is_some() && *active_text_input_id != Some(resource.id()) {
                    debug!("discarding text_input request since we already have an active one");
                    return;
                }

                let was_active = active_text_input_id.is_some();
                match new_state.enable {
                    Some(true) => {
                        *active_text_input_id = Some(resource.id());
                        inner.composition.end(resource);
                    }
                    Some(false) => {
                        *active_text_input_id = None;
                        inner.withheld = false;
                        inner.composition.end(resource);
                        // Drop the guard before calling to other subsystem.
                        drop(guard);
                        self.input_method_handle.deactivate_input_method(state);
                        state.deactivated();
                        return;
                    }
                    None => {
                        if *active_text_input_id != Some(resource.id()) {
                            debug!("discarding text_input requests before enabling it");
                            return;
                        }
                    }
                }
                instance.apply(&new_state);
                let (content_type, cursor_rectangle) = (instance.content_type, instance.cursor_rectangle);
                let was_withheld = inner.withheld;
                // Drop the guard before calling to other subsystems.
                drop(guard);

                let (hint, purpose) = content_type.unwrap_or((ContentHint::None, ContentPurpose::Normal));
                let withheld = !state.input_method_may_use(&focus, hint, purpose);
                self.handle.inner.lock().unwrap().withheld = withheld;

                let enabled = new_state.enable == Some(true);
                let taken_away =
                    withheld && was_active && !was_withheld && self.input_method_handle.has_instance();
                if withheld {
                    if taken_away {
                        self.handle.drop_input_method_state();
                        self.input_method_handle.deactivate_input_method(state);
                    }
                } else if enabled || was_withheld {
                    self.input_method_handle.activate_input_method(state, &focus);
                }
                if enabled {
                    state.activated(new_state.content_type);
                }
                // Taking back what the input method wrote has answered already.
                if !taken_away {
                    self.handle.answer_commit();
                }
                if withheld {
                    return;
                }
                if was_withheld {
                    // The input method was told nothing of these when they were set.
                    new_state.content_type = content_type;
                    new_state.cursor_rectangle = cursor_rectangle;
                }

                if let Some((text, cursor, anchor)) = new_state.surrounding_text.take() {
                    self.input_method_handle.with_instance(move |input_method| {
                        input_method.object.surrounding_text(text, cursor, anchor)
                    });
                }

                if let Some(cause) = new_state.text_change_cause.take() {
                    self.input_method_handle.with_instance(move |input_method| {
                        input_method.object.text_change_cause(cause);
                    });
                }

                if let Some((hint, purpose)) = new_state.content_type.take() {
                    self.input_method_handle.with_instance(move |input_method| {
                        input_method.object.content_type(hint, purpose);
                    });
                }

                if let Some(rect) = new_state.cursor_rectangle.take() {
                    self.input_method_handle
                        .set_text_input_rectangle::<D>(state, rect);
                }

                self.input_method_handle.with_instance(|input_method| {
                    input_method.done();
                });
            }
            zwp_text_input_v3::Request::Destroy => {
                // Nothing to do
            }
            _ => unreachable!(),
        }
    }

    fn destroyed(&self, state: &mut D, _client: ClientId, text_input: &ZwpTextInputV3) {
        let destroyed_id = text_input.id();
        let deactivate_im = {
            let mut inner = self.handle.inner.lock().unwrap();
            inner.instances.retain(|inst| inst.instance.id() != destroyed_id);
            let destroyed_active = inner.active_text_input_id.as_ref() == Some(&destroyed_id);
            if destroyed_active {
                inner.active_text_input_id = None;
                inner.withheld = false;
                inner.composition = Composition::default();
            }
            let destroyed_focused = inner
                .focus
                .as_ref()
                .map(|focus| focus.id().same_client_as(&destroyed_id))
                .unwrap_or(true);

            // Deactivate IM when the enabled text-input is destroyed, and when we either lost
            // focus entirely or destroyed text-input for the currently focused client.
            destroyed_active
                || (destroyed_focused
                    && !inner
                        .instances
                        .iter()
                        .any(|inst| inst.instance.id().same_client_as(&destroyed_id)))
        };

        if deactivate_im {
            self.input_method_handle.deactivate_input_method(state);
            state.deactivated();
        }
    }
}

#[derive(Debug)]
struct Instance {
    instance: ZwpTextInputV3,
    serial: u32,
    pending_state: TextInputState,
    cursor_rectangle: Option<Rectangle<i32, Logical>>,
    content_type: Option<(ContentHint, ContentPurpose)>,
}

impl Instance {
    /// Take over what a commit says about the field. Values last until the next enable.
    fn apply(&mut self, state: &TextInputState) {
        if state.enable == Some(true) {
            self.cursor_rectangle = None;
            self.content_type = None;
        }
        self.cursor_rectangle = state.cursor_rectangle.or(self.cursor_rectangle);
        self.content_type = state.content_type.or(self.content_type);
    }
}

#[derive(Debug, Default)]
struct TextInputState {
    enable: Option<bool>,
    surrounding_text: Option<(String, u32, u32)>,
    content_type: Option<(ContentHint, ContentPurpose)>,
    cursor_rectangle: Option<Rectangle<i32, Logical>>,
    text_change_cause: Option<ChangeCause>,
}
