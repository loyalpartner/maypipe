//! The text-input-v3 protocol: tells us where the remote text field is, and sends it the input
//! method's results as text.
//!
//! Smithay's own implementation needs a separate Wayland input method client and drops all requests
//! without one. Our input method is macOS's, so the protocol is implemented here.

use std::os::unix::net::UnixStream;

use objc2_foundation::{NSPoint, NSRect, NSSize};
use serde::{Deserialize, Serialize};
use smithay::{
    reexports::{
        wayland_protocols::wp::text_input::zv3::server::{
            zwp_text_input_manager_v3::{self, ZwpTextInputManagerV3},
            zwp_text_input_v3::{self, ContentPurpose, ZwpTextInputV3},
        },
        wayland_server::{
            backend::ClientId, protocol::wl_surface::WlSurface, Client, DataInit, Dispatch, DisplayHandle,
            GlobalDispatch, New, Resource,
        },
    },
    utils::{Logical, Rectangle},
};

use crate::{
    input::{ibus, ime},
    wayland::state::App,
};

/// The result of one input method action.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct Composition {
    /// Committed text.
    pub commit: String,
    /// Text still being composed; empty if there is none.
    pub preedit: String,
    /// The cursor or selection in `preedit`, as a range of bytes.
    pub cursor: (usize, usize),
}

#[derive(Default)]
pub struct TextInputs {
    inputs: Vec<TextInput>,
    focus: Option<WlSurface>,
    /// The connection to the IBus service in the main process, used by X11 programs for input;
    /// absent without `--xwls`.
    pub ibus: Option<UnixStream>,
    /// The text field receiving text over IBus.
    ibus_input: Option<ibus::Input>,
}

struct TextInput {
    resource: ZwpTextInputV3,
    state: InputState,
}

#[derive(Default)]
struct InputState {
    /// How many commits were received. `done` must carry it so that the program can tell whether a
    /// result is outdated.
    serial: u32,
    enabled: bool,
    /// The remote side is showing composed text.
    composing: bool,
    current: Settings,
    pending: Settings,
    pending_enable: Option<bool>,
}

/// The program's description of its text field.
#[derive(Default, Clone, PartialEq)]
struct Settings {
    cursor: Option<Rectangle<i32, Logical>>,
    purpose: Option<ContentPurpose>,
}

impl InputState {
    /// Applies the description the program committed. Returns whether to answer right away.
    ///
    /// Chrome only sends its next description after an answer; without one we would never learn
    /// where the cursor is. There are two cases where we must not answer:
    /// - Nothing changed: GTK commits again after every answer, so this would never end.
    /// - While composing: a done without composed text would clear it, and the next key is answered
    ///   anyway.
    fn commit(&mut self) -> bool {
        self.serial = self.serial.wrapping_add(1);
        let before = self.current.clone();
        let enable = self.pending_enable.take();
        if let Some(enable) = enable {
            self.enabled = enable;
            self.composing &= enable;
            // the protocol says enable resets the earlier description
            self.current = Settings::default();
        }
        let pending = std::mem::take(&mut self.pending);
        self.current.cursor = pending.cursor.or(self.current.cursor);
        self.current.purpose = pending.purpose.or(self.current.purpose);
        let changed = enable.is_some() || before != self.current;
        changed && self.enabled && !self.composing
    }

    /// After losing focus the program has to enable it again; only the count carries on.
    fn reset(&mut self) {
        *self = Self { serial: self.serial, ..Default::default() };
    }

    /// Password fields bypass the input method.
    fn wants_ime(&self) -> bool {
        self.enabled && !matches!(self.current.purpose, Some(ContentPurpose::Password | ContentPurpose::Pin))
    }
}

impl TextInputs {
    fn focused(&mut self) -> impl Iterator<Item = &mut TextInput> {
        let focus = self.focus.as_ref().filter(|s| s.is_alive()).map(|s| s.id());
        self.inputs
            .iter_mut()
            .filter(move |t| focus.as_ref().is_some_and(|f| t.resource.id().same_client_as(f)))
    }

    fn find(&mut self, resource: &ZwpTextInputV3) -> Option<&mut TextInput> {
        self.inputs.iter_mut().find(|t| t.resource == *resource)
    }
}

impl App {
    /// Follows the keyboard focus.
    pub fn focus_text_input(&mut self, focus: Option<&WlSurface>) {
        if self.text_inputs.focus.as_ref() == focus {
            return;
        }
        if let Some(old) = self.text_inputs.focus.clone() {
            for input in self.text_inputs.focused() {
                input.resource.leave(&old);
                input.state.reset();
            }
        }
        self.text_inputs.focus = focus.cloned();
        if let Some(new) = focus {
            for input in self.text_inputs.focused() {
                input.resource.enter(new);
            }
        }
        self.sync_ime();
    }

    /// Sends the input method's result to the current text field.
    pub fn compose(&mut self, composition: &Composition) {
        let Some(input) = self.text_inputs.focused().find(|t| t.state.wants_ime()) else {
            if let Some(Err(err)) = self.text_inputs.ibus.as_mut().map(|s| ibus::send_line(s, composition)) {
                tracing::warn!("failed to send text: {err}");
            }
            return;
        };
        let Composition { commit, preedit, cursor } = composition;
        // Every done clears the previous preedit, so sending none clears it.
        if !preedit.is_empty() {
            input.resource.preedit_string(Some(preedit.clone()), cursor.0 as i32, cursor.1 as i32);
        }
        if !commit.is_empty() {
            input.resource.commit_string(Some(commit.clone()));
        }
        input.state.composing = !preedit.is_empty();
        input.resource.done(input.state.serial);
    }

    /// The text field using IBus changed; `None` means nothing is being entered.
    pub fn set_ibus_input(&mut self, input: Option<ibus::Input>) {
        self.text_inputs.ibus_input = input;
        self.sync_ime();
    }

    /// IBus coordinates are in pixels; convert them to surface coordinates.
    ///
    /// X11 programs give screen coordinates, but xwayland-satellite puts every window in the
    /// top-left corner of the screen, so they also differ only by the scale.
    fn ibus_cursor(&self, input: &ibus::Input) -> Option<Rectangle<i32, Logical>> {
        let (x, y, w, h) = input.cursor?;
        let scale = self.output.current_scale().integer_scale();
        Some(Rectangle::new((x / scale, y / scale).into(), (w / scale, h / scale).into()))
    }

    /// Tells the Mac's input method whether text can be entered now and where the candidate window
    /// belongs.
    pub fn sync_ime(&mut self) {
        let ibus = self.text_inputs.ibus_input.as_ref().map(|input| self.ibus_cursor(input));
        let input = self.text_inputs.focused().find(|t| t.state.wants_ime());
        let cursor = input.map(|t| t.state.current.cursor).or(ibus);
        let win = self.text_inputs.focus.as_ref().and_then(|s| self.index_of(s)).map(|i| &self.windows[i]);
        let target = cursor.zip(win).and_then(|(cursor, win)| {
            let view = win.native.as_ref()?.view.clone();
            let rect = match cursor {
                // The protocol uses surface coordinates, while the view starts at the geometry's
                // top-left corner.
                Some(rect) => NSRect::new(
                    NSPoint::new((rect.loc.x - win.geo.loc.x) as f64, (rect.loc.y - win.geo.loc.y) as f64),
                    NSSize::new(rect.size.w as f64, rect.size.h as f64),
                ),
                // The program did not say where the cursor is: put the candidate window in the
                // window's bottom-left corner.
                None => NSRect::new(NSPoint::new(0.0, view.bounds().size.height), NSSize::ZERO),
            };
            Some(ime::Target { view, cursor: rect })
        });
        ime::set_target(target, self.mtm);
    }
}

impl GlobalDispatch<ZwpTextInputManagerV3, ()> for App {
    fn bind(
        _: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<ZwpTextInputManagerV3>,
        _: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ());
    }
}

impl Dispatch<ZwpTextInputManagerV3, ()> for App {
    fn request(
        app: &mut Self,
        _: &Client,
        _: &ZwpTextInputManagerV3,
        request: zwp_text_input_manager_v3::Request,
        _: &(),
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        // There is only one seat, so no need to tell them apart.
        if let zwp_text_input_manager_v3::Request::GetTextInput { id, .. } = request {
            let resource = data_init.init(id, ());
            let focus = app.text_inputs.focus.as_ref().filter(|s| s.is_alive());
            if let Some(focus) = focus.filter(|s| s.id().same_client_as(&resource.id())) {
                resource.enter(focus);
            }
            app.text_inputs.inputs.push(TextInput { resource, state: InputState::default() });
        }
    }
}

impl Dispatch<ZwpTextInputV3, ()> for App {
    fn request(
        app: &mut Self,
        _: &Client,
        resource: &ZwpTextInputV3,
        request: zwp_text_input_v3::Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        use zwp_text_input_v3::Request;
        let Some(TextInput { state, .. }) = app.text_inputs.find(resource) else { return };
        match request {
            Request::Enable => state.pending_enable = Some(true),
            Request::Disable => state.pending_enable = Some(false),
            Request::SetCursorRectangle { x, y, width, height } => {
                state.pending.cursor = Some(Rectangle::new((x, y).into(), (width, height).into()));
            }
            Request::SetContentType { purpose, .. } => state.pending.purpose = purpose.into_result().ok(),
            Request::Commit => {
                if state.commit() {
                    resource.done(state.serial);
                    // GPUI cannot report the cursor if it has no keyboard focus yet when enabling,
                    // and only does so once it receives composed text, when the candidate window is
                    // already in the wrong place. Send an empty composition to make it report now.
                    // It only commits if the serial is the same as last time, hence the extra done.
                    if state.current.cursor.is_none() {
                        resource.preedit_string(Some(String::new()), 0, 0);
                        resource.done(state.serial);
                    }
                }
                app.sync_ime();
            }
            // The text around the cursor is not used: the Mac's input method only needs it to
            // reconvert existing text.
            _ => {}
        }
    }

    fn destroyed(app: &mut Self, _: ClientId, resource: &ZwpTextInputV3, _: &()) {
        app.text_inputs.inputs.retain(|t| t.resource != *resource);
        app.sync_ime();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl InputState {
        fn enable(&mut self, on: bool) -> bool {
            self.pending_enable = Some(on);
            self.commit()
        }

        fn move_cursor(&mut self, x: i32) -> bool {
            self.pending.cursor = Some(Rectangle::new((x, 0).into(), (1, 20).into()));
            self.commit()
        }
    }

    #[test]
    fn only_changes_are_answered() {
        let mut state = InputState::default();
        assert!(!state.commit()); // not enabled yet
        assert!(state.enable(true));
        assert!(state.move_cursor(5));
        assert!(!state.move_cursor(5));
        assert!(!state.commit());
        assert!(!state.enable(false));
        assert_eq!(state.serial, 6);
    }

    #[test]
    fn composing_holds_answers_until_the_input_is_disabled() {
        let mut state = InputState::default();
        state.enable(true);
        state.composing = true;
        assert!(!state.move_cursor(5));
        // some programs enable again while composing, and the composed text is still there
        assert!(!state.enable(true));
        state.enable(false);
        assert!(state.enable(true));
    }

    #[test]
    fn passwords_bypass_the_input_method() {
        let mut state = InputState::default();
        state.enable(true);
        assert!(state.wants_ime());
        state.pending.purpose = Some(ContentPurpose::Password);
        state.commit();
        assert!(!state.wants_ime());
    }
}
