//! Hands files dropped on a window to the remote program.
//!
//! The files are sent once the user lets go, and the drop is then replayed at the same place. The
//! program is told nothing during the drag: it would read the file paths immediately, before the
//! files have arrived, and some programs keep remembering the empty content they read.

use std::{os::fd::OwnedFd, time::Duration};

use smithay::{
    input::{pointer::GrabStartData, Seat},
    reexports::wayland_server::protocol::wl_data_device_manager::DndAction,
    utils::SERIAL_COUNTER,
    wayland::selection::data_device::{start_dnd, ServerDndGrabHandler, SourceMetadata},
};

use crate::{
    i18n::pick,
    input::{
        clipboard::{write_to_fd, URI_LIST},
        notices::post_after,
        BTN_LEFT,
    },
    mac::ui::Event,
    remote::files::uri_list,
    wayland::state::App,
};

/// Move the mouse this often: programs decide whether to accept while it moves.
const STEP: Duration = Duration::from_millis(50);
/// Only let go once the program has been willing for this many steps in a row: it may agree first
/// and change its mind after reading the paths.
const STEADY: u32 = 5;
/// Give up if it has not accepted after this many steps.
const GIVE_UP: u32 = 60;
/// Allow this many more steps after letting go for the program to read the paths, before dropping
/// the next batch.
const SETTLE: u32 = 20;

/// A place in a window, in the coordinates of [`Event::Motion`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Spot {
    pub win: u64,
    pub x: f64,
    pub y: f64,
}

/// A replayed drop. It is kept after letting go, because that is when the program reads the paths.
pub struct Dropping {
    paths: Vec<String>,
    spot: Spot,
    stage: Stage,
    /// The program accepts this format. If it says nothing it counts as willing, which is also how
    /// Smithay sees it.
    accepts: bool,
    /// The program chose to copy
    copies: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Stage {
    /// Waiting for the user to release the mouse, or for the connection to come back
    Waiting,
    /// Hovering over the window: how many steps so far, and how many in a row the program was
    /// willing
    Hovering { steps: u32, steady: u32 },
    /// Let go: how many steps since
    Released(u32),
    /// The next batch can be dropped, but the program may still come to read
    Settled,
}

impl App {
    pub fn drop_into_app(&mut self, paths: Vec<String>, spot: Spot) {
        if self.files.dropping.as_ref().is_some_and(|dropping| dropping.stage != Stage::Settled) {
            // wait until the previous batch has been dropped
            return post_after(STEP, Event::FilesReady(paths, spot));
        }
        self.files.dropping =
            Some(Dropping { paths, spot, stage: Stage::Waiting, accepts: true, copies: false });
        self.drop_step();
    }

    /// The mouse is being used to replay a drop, so the user's own input must not interfere.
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
                return self
                    .tell(pick("Files sent, but the window has closed", "文件已传好，但窗口已经关了"));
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
                // Ending the grab is what lets go.
                let time = self.now_ms();
                self.pointer().unset_grab(self, SERIAL_COUNTER.next_serial(), time);
                if !willing {
                    self.tell(pick(
                        "Files sent, but the program does not accept them here. Try another place",
                        "文件已传好，但程序不接受拖到这里，可以换个位置再拖一次",
                    ));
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
