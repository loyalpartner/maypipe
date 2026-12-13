//! 把拖进窗口的文件交给远端程序。
//!
//! 用户松手后先传文件，传好了再在松手的位置替用户重做一次拖放。拖的过程中不告诉程序：
//! 它会立刻来读文件的路径，而那时文件还没传过去，有的程序会一直记着读到的空内容。

use std::{os::fd::OwnedFd, time::Duration};

use smithay::{
    input::{pointer::GrabStartData, Seat},
    reexports::wayland_server::protocol::wl_data_device_manager::DndAction,
    utils::SERIAL_COUNTER,
    wayland::selection::data_device::{start_dnd, ServerDndGrabHandler, SourceMetadata},
};

use crate::{
    input::{
        clipboard::{write_to_fd, URI_LIST},
        notices::post_after,
    },
    mac::ui::Event,
    remote::files::uri_list,
    wayland::state::App,
};

/// evdev 的编号
const BTN_LEFT: u32 = 0x110;

/// 隔这么久动一下鼠标：程序在鼠标移动时才决定接不接受。
const STEP: Duration = Duration::from_millis(50);
/// 程序连续这么多步都愿意接受，才松手：它可能先答应，读过路径又改主意。
const STEADY: u32 = 5;
/// 走了这么多步还不接受，就放弃。
const GIVE_UP: u32 = 60;
/// 松手之后再留这么多步让程序来读路径，然后才能放下一批。
const SETTLE: u32 = 20;

/// 窗口里的一个位置，坐标同 [`Event::Motion`]。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Spot {
    pub win: u64,
    pub x: f64,
    pub y: f64,
}

/// 一次重做的拖放。放下之后还留着，因为程序这时才来读路径。
pub struct Dropping {
    paths: Vec<String>,
    spot: Spot,
    stage: Stage,
    /// 程序愿意接受这种格式。它不说就算愿意，Smithay 也这样判断。
    accepts: bool,
    /// 程序选好了要复制
    copies: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Stage {
    /// 等用户松开鼠标，或者等断线恢复
    Waiting,
    /// 正停在窗口上。走了几步，最近连续几步程序都愿意接受
    Hovering { steps: u32, steady: u32 },
    /// 松手了，走了几步
    Released(u32),
    /// 可以放下一批了，但程序仍可能来读
    Settled,
}

impl App {
    pub fn drop_into_app(&mut self, paths: Vec<String>, spot: Spot) {
        if self.files.dropping.as_ref().is_some_and(|dropping| dropping.stage != Stage::Settled) {
            return post_after(STEP, Event::FilesReady(paths, spot)); // 等上一批放完
        }
        self.files.dropping =
            Some(Dropping { paths, spot, stage: Stage::Waiting, accepts: true, copies: false });
        self.drop_step();
    }

    /// 鼠标正用来重做拖放，用户自己的操作不能插进来。
    pub fn is_dropping(&self) -> bool {
        let stage = self.files.dropping.as_ref().map(|dropping| dropping.stage);
        matches!(stage, Some(Stage::Hovering { .. }))
    }

    pub fn drop_step(&mut self) {
        let Some(dropping) = &self.files.dropping else { return };
        let (spot, willing) = (dropping.spot, dropping.accepts && dropping.copies);
        let next = match dropping.stage {
            Stage::Waiting if self.win(spot.win).is_none() => {
                self.files.dropping = None;
                return self.tell("文件已传好，但窗口已经关了");
            }
            Stage::Waiting if self.disconnected || !self.pressed_buttons.is_empty() => Stage::Waiting,
            Stage::Waiting => {
                self.start_hovering();
                Stage::Hovering { steps: 0, steady: 0 }
            }
            Stage::Hovering { steady: STEADY, .. } | Stage::Hovering { steps: GIVE_UP, .. } => {
                Stage::Released(0)
            }
            Stage::Hovering { steps, steady } => {
                Stage::Hovering { steps: steps + 1, steady: if willing { steady + 1 } else { 0 } }
            }
            Stage::Released(SETTLE) => Stage::Settled,
            Stage::Released(steps) => Stage::Released(steps + 1),
            Stage::Settled => return,
        };
        if let Some(dropping) = &mut self.files.dropping {
            dropping.stage = next;
        }
        match next {
            Stage::Released(0) => {
                // 取消抓取就是松手。
                let time = self.now_ms();
                self.pointer().unset_grab(self, SERIAL_COUNTER.next_serial(), time);
                if !willing {
                    self.tell("文件已传好，但程序不接受拖到这里，可以换个位置再拖一次");
                }
            }
            Stage::Hovering { .. } => self.motion(spot.win, spot.x, spot.y),
            Stage::Settled => return,
            Stage::Waiting | Stage::Released(_) => {}
        }
        post_after(STEP, Event::DropStep);
    }

    fn start_hovering(&mut self) {
        self.cancel_pointer();
        let (dh, seat) = (self.dh.clone(), self.seat.clone());
        let location = self.pointer().current_location();
        let start = GrabStartData { focus: None, button: BTN_LEFT, location };
        let offer = SourceMetadata { mime_types: vec![URI_LIST.into()], dnd_action: DndAction::Copy };
        start_dnd(&dh, &seat, self, SERIAL_COUNTER.next_serial(), Some(start), None, offer);
    }
}

impl ServerDndGrabHandler for App {
    fn accept(&mut self, mime_type: Option<String>, _seat: Seat<Self>) {
        if let Some(dropping) = &mut self.files.dropping {
            dropping.accepts = mime_type.is_some();
        }
    }

    fn action(&mut self, action: DndAction, _seat: Seat<Self>) {
        if let Some(dropping) = &mut self.files.dropping {
            dropping.copies = action == DndAction::Copy;
        }
    }

    fn send(&mut self, _mime_type: String, fd: OwnedFd, _seat: Seat<Self>) {
        if let Some(dropping) = &self.files.dropping {
            let list = uri_list(&dropping.paths);
            write_to_fd(fd, || Some(list.into_bytes()));
        }
    }
}
