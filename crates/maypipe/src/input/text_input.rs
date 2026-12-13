//! text-input-v3 协议：告诉我们远端的输入框在哪，并把输入法的结果作为文字发过去。
//!
//! Smithay 自带的实现要求另有一个 Wayland 输入法客户端，没有就丢弃所有请求；
//! 我们的输入法是 macOS 自己的，所以协议在这里实现。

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

/// 输入法一次操作的结果。
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct Composition {
    /// 确定下来的文字。
    pub commit: String,
    /// 还在拼写的文字，空表示没有。
    pub preedit: String,
    /// 光标或选中部分在 `preedit` 里的字节范围。
    pub cursor: (usize, usize),
}

#[derive(Default)]
pub struct TextInputs {
    inputs: Vec<TextInput>,
    focus: Option<WlSurface>,
    /// 到主进程里 IBus 服务的连接，X11 程序经它输入；没开 `--xwls` 时没有。
    pub ibus: Option<UnixStream>,
    /// 正在经 IBus 接收文字的输入框。
    ibus_input: Option<ibus::Input>,
}

struct TextInput {
    resource: ZwpTextInputV3,
    state: InputState,
}

#[derive(Default)]
struct InputState {
    /// 收到过多少次 commit；`done` 要带上它，程序据此判断结果是否过时。
    serial: u32,
    enabled: bool,
    /// 远端正显示着拼写内容。
    composing: bool,
    current: Settings,
    pending: Settings,
    pending_enable: Option<bool>,
}

/// 程序对输入框的描述。
#[derive(Default, Clone, PartialEq)]
struct Settings {
    cursor: Option<Rectangle<i32, Logical>>,
    purpose: Option<ContentPurpose>,
}

impl InputState {
    /// 应用程序提交的描述，返回要不要立刻应答。
    ///
    /// Chrome 收到应答才会发下一批描述，不应答就一直不知道光标在哪。但有两种情况不能应答：
    /// - 没有变化：GTK 每次收到应答都会再提交，会没完没了。
    /// - 拼写中：不带拼写内容的 done 会把它清掉；反正下一个按键就会应答。
    fn commit(&mut self) -> bool {
        self.serial = self.serial.wrapping_add(1);
        let before = self.current.clone();
        let enable = self.pending_enable.take();
        if let Some(enable) = enable {
            self.enabled = enable;
            self.composing &= enable;
            self.current = Settings::default(); // 协议规定 enable 会清掉之前的描述
        }
        let pending = std::mem::take(&mut self.pending);
        self.current.cursor = pending.cursor.or(self.current.cursor);
        self.current.purpose = pending.purpose.or(self.current.purpose);
        let changed = enable.is_some() || before != self.current;
        changed && self.enabled && !self.composing
    }

    /// 失去焦点后程序须重新 enable，只有计数延续。
    fn reset(&mut self) {
        *self = Self { serial: self.serial, ..Default::default() };
    }

    /// 密码框不经过输入法。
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
    /// 跟随键盘焦点。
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

    /// 把输入法的结果发给当前输入框。
    pub fn compose(&mut self, composition: &Composition) {
        let Some(input) = self.text_inputs.focused().find(|t| t.state.wants_ime()) else {
            if let Some(Err(err)) = self.text_inputs.ibus.as_mut().map(|s| ibus::send_line(s, composition)) {
                tracing::warn!("发送文字失败: {err}");
            }
            return;
        };
        let Composition { commit, preedit, cursor } = composition;
        // 每次 done 都会清掉上一次的 preedit，所以没有拼写内容时不发就是清除。
        if !preedit.is_empty() {
            input.resource.preedit_string(Some(preedit.clone()), cursor.0 as i32, cursor.1 as i32);
        }
        if !commit.is_empty() {
            input.resource.commit_string(Some(commit.clone()));
        }
        input.state.composing = !preedit.is_empty();
        input.resource.done(input.state.serial);
    }

    /// 用 IBus 的输入框变了，`None` 表示没在输入。
    pub fn set_ibus_input(&mut self, input: Option<ibus::Input>) {
        self.text_inputs.ibus_input = input;
        self.sync_ime();
    }

    /// IBus 的坐标是像素，换成 surface 坐标。
    ///
    /// X11 程序给的是屏幕坐标，但 xwayland-satellite 把窗口都放在屏幕左上角，所以也只差缩放倍数。
    fn ibus_cursor(&self, input: &ibus::Input) -> Option<Rectangle<i32, Logical>> {
        let (x, y, w, h) = input.cursor?;
        let scale = self.output.current_scale().integer_scale();
        Some(Rectangle::new((x / scale, y / scale).into(), (w / scale, h / scale).into()))
    }

    /// 告诉 Mac 输入法现在能不能输入文字、候选框该放在哪。
    pub fn sync_ime(&mut self) {
        let ibus = self.text_inputs.ibus_input.as_ref().map(|input| self.ibus_cursor(input));
        let input = self.text_inputs.focused().find(|t| t.state.wants_ime());
        let cursor = input.map(|t| t.state.current.cursor).or(ibus);
        let win = self.text_inputs.focus.as_ref().and_then(|s| self.index_of(s)).map(|i| &self.windows[i]);
        let target = cursor.zip(win).and_then(|(cursor, win)| {
            let view = win.native.as_ref()?.view.clone();
            let rect = match cursor {
                // 协议给的是 surface 坐标，视图从 geometry 的左上角开始。
                Some(rect) => NSRect::new(
                    NSPoint::new((rect.loc.x - win.geo.loc.x) as f64, (rect.loc.y - win.geo.loc.y) as f64),
                    NSSize::new(rect.size.w as f64, rect.size.h as f64),
                ),
                // 程序没说光标在哪：候选框放在窗口左下角。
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
        // 只有一个 seat，不用区分。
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
                    // GPUI 启用时还没有键盘焦点，报不出光标位置，要到收到拼写内容才补报，
                    // 那时候选框已经摆错了地方。补一份空的拼写内容让它现在就报；
                    // 它只在序号和上次相同时才提交，所以另发一次 done。
                    if state.current.cursor.is_none() {
                        resource.preedit_string(Some(String::new()), 0, 0);
                        resource.done(state.serial);
                    }
                }
                app.sync_ime();
            }
            // 光标前后的文字用不上：Mac 输入法只在重新转换已有文字时需要它。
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
        assert!(!state.commit()); // 还没启用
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
        assert!(!state.enable(true)); // 有的程序拼写中会再次 enable，拼写内容仍在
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
