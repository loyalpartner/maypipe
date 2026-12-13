//! 传文件时的提示。同时只显示一条：临时的消息盖住正在处理的那一批，消失后再露出来。

use std::time::Duration;

use dispatch2::{DispatchQueue, DispatchTime};
use objc2_app_kit::{NSApplication, NSRequestUserAttentionType};
use objc2_foundation::NSString;

use crate::{
    input::files::Target,
    mac::{
        notice::{Buttons, Notice},
        ui::{self, Event},
    },
    wayland::state::App,
};

const TELLING: Duration = Duration::from_secs(5);
/// 等用户操作的提示留久一点。
pub const ASKING: Duration = Duration::from_secs(15);

#[derive(Default)]
pub struct Notices {
    notice: Option<Notice>,
    last_id: u32,
    /// 临时消息的编号，其他的提示属于正在处理的那一批
    message: Option<u32>,
    /// 消息在说文件可以粘贴了
    ready: bool,
    /// 消息上的按钮要把哪些文件放到哪里
    offer: Option<(Vec<String>, Target)>,
    /// 提示显示在这个窗口里
    pub window: Option<u64>,
}

impl Notices {
    pub fn next_id(&mut self) -> u32 {
        self.last_id = self.last_id.wrapping_add(1);
        self.last_id
    }

    /// 正在显示 `id` 的话，改它的文字。
    pub fn set_text(&self, id: u32, text: &str) {
        if let Some(notice) = self.notice.as_ref().filter(|notice| notice.id == id) {
            notice.set_text(text);
        }
    }

    pub fn close(&mut self, id: u32) {
        self.notice.take_if(|notice| notice.id == id);
        self.message.take_if(|message| *message == id);
    }

    /// 用户点了消息上的按钮。
    pub fn take_offer(&mut self, id: u32) -> Option<(Vec<String>, Target)> {
        self.offer.take().filter(|_| self.message == Some(id))
    }

    pub fn has_message(&self) -> bool {
        self.message.is_some()
    }

    pub fn close_message(&mut self) {
        if let Some(id) = self.message {
            self.close(id);
        }
    }

    /// 用户已经去粘贴了，不用再提示他。
    pub fn close_ready(&mut self) {
        if self.ready {
            self.close_message();
        }
    }
}

impl App {
    pub fn tell(&mut self, text: &str) {
        self.show_message(text, Buttons::None, Some(TELLING));
    }

    /// 可以在 Mac 上粘贴了。提示留到用户回来。
    pub fn tell_ready(&mut self, text: &str) {
        let here = self.key_window.is_some();
        self.show_message(text, Buttons::None, here.then_some(ASKING));
        self.files.notices.ready = true;
        self.bounce_if_away();
    }

    /// 不能自动放进去，留一个按钮，直到用户处理。
    pub fn offer_files(&mut self, text: &str, paths: Vec<String>, target: Target) {
        let button = match target {
            Target::Paste(_) => "粘贴",
            Target::Drop(_) => "放进去",
        };
        self.files.notices.window = Some(target.window());
        self.show_message(text, Buttons::Confirm(button), None);
        self.files.notices.ready = true;
        self.files.notices.offer = Some((paths, target));
        self.bounce_if_away();
    }

    fn bounce_if_away(&self) {
        if self.key_window.is_none() {
            NSApplication::sharedApplication(self.mtm)
                .requestUserAttention(NSRequestUserAttentionType::InformationalRequest);
        }
    }

    /// 用户回到了窗口，没有按钮的提示再留一会儿。
    pub fn user_is_back(&mut self) {
        let Notices { message: Some(id), ready: true, offer: None, .. } = self.files.notices else { return };
        post_after(ASKING, Event::NoticeAnswered { id, confirmed: false });
    }

    fn show_message(&mut self, text: &str, buttons: Buttons, lasts: Option<Duration>) {
        let id = self.files.notices.next_id();
        self.show_notice(id, text, buttons);
        self.files.notices.message = Some(id);
        if let Some(lasts) = lasts {
            post_after(lasts, Event::NoticeAnswered { id, confirmed: false });
        }
    }

    /// 换掉正在显示的。显示在文件要去的窗口里。
    pub fn show_notice(&mut self, id: u32, text: &str, buttons: Buttons) {
        let toplevel = |id| self.win(id).filter(|win| win.toplevel().is_some());
        let window = self.files.notices.window.and_then(toplevel);
        let window = window.or_else(|| self.key_window.and_then(toplevel));
        let window = window.or_else(|| self.windows.iter().find(|win| win.toplevel().is_some()));
        let view = window.and_then(|win| win.native.as_ref()).map(|native| native.view.clone());
        let notices = &mut self.files.notices;
        notices.notice = view.map(|view| Notice::new(self.mtm, &view, id, text, buttons));
        (notices.message, notices.ready, notices.offer) = (None, false, None);
    }

    pub fn set_dock_badge(&self, text: Option<&str>) {
        let tile = NSApplication::sharedApplication(self.mtm).dockTile();
        tile.setBadgeLabel(text.map(NSString::from_str).as_deref());
    }
}

pub fn post_after(wait: Duration, event: Event) {
    let when = DispatchTime::try_from(wait).unwrap_or(DispatchTime::NOW);
    let _ = DispatchQueue::main().after(when, move || ui::post(event));
}
