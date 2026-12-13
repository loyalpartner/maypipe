//! Notices about file transfers. Only one is shown at a time: temporary messages cover the batch
//! being handled, which reappears once they are gone.

use std::time::Duration;

use dispatch2::{DispatchQueue, DispatchTime};
use objc2_app_kit::{NSApplication, NSRequestUserAttentionType};
use objc2_foundation::NSString;

use crate::{
    i18n::pick,
    input::files::Target,
    mac::{
        notice::{Buttons, Notice},
        ui::{self, Event},
    },
    wayland::state::App,
};

const TELLING: Duration = Duration::from_secs(5);
/// Notices that wait for the user stay a little longer.
pub const ASKING: Duration = Duration::from_secs(15);

#[derive(Default)]
pub struct Notices {
    notice: Option<Notice>,
    last_id: u32,
    /// The number of a temporary message; other notices belong to the batch being handled
    message: Option<u32>,
    /// The message says that files can be pasted now
    ready: bool,
    /// Which files the message's button puts where
    offer: Option<(Vec<String>, Target)>,
    /// The window the notice is shown in
    pub window: Option<u64>,
}

impl Notices {
    pub fn next_id(&mut self) -> u32 {
        self.last_id = self.last_id.wrapping_add(1);
        self.last_id
    }

    /// If `id` is being shown, changes its text.
    pub fn set_text(&self, id: u32, text: &str) {
        if let Some(notice) = self.notice.as_ref().filter(|notice| notice.id == id) {
            notice.set_text(text);
        }
    }

    pub fn close(&mut self, id: u32) {
        self.notice.take_if(|notice| notice.id == id);
        self.message.take_if(|message| *message == id);
    }

    /// The user clicked the message's button.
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

    /// The user has gone to paste, so there is no need for the reminder.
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

    /// The files can be pasted on the Mac. The notice stays until the user comes back.
    pub fn tell_ready(&mut self, text: &str) {
        let here = self.key_window.is_some();
        self.show_message(text, Buttons::None, here.then_some(ASKING));
        self.files.notices.ready = true;
        self.bounce_if_away();
    }

    /// The files cannot be put in place automatically; leave a button until the user deals with it.
    pub fn offer_files(&mut self, text: &str, paths: Vec<String>, target: Target) {
        let button = match target {
            Target::Paste(_) => pick("Paste", "粘贴"),
            Target::Drop(_) => pick("Drop", "放进去"),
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

    /// The user came back to the window; notices without buttons stay a little longer.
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

    /// Replaces what is shown. It appears in the window the files are for.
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
