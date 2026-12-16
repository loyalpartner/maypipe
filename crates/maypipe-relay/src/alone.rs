//! Takes the place of the display while there is none, or for what the current one lacks.

use crate::{
    protocol::{self, text, Message, DISPLAY_IDS},
    session::{global_event, Global, Phase, Screen, Session},
    state::{Kind, Object, XdgSurface},
    wire::{self, word, Input},
};

/// `wl_shm.format`
const ARGB8888: u32 = 0;
const XRGB8888: u32 = 1;
/// `wl_seat.capability`
const POINTER: u32 = 1;
const KEYBOARD: u32 = 2;
/// `wl_output.mode`
pub(crate) const CURRENT: u32 = 1;
const PREFERRED: u32 = 2;
/// `zxdg_toplevel_decoration_v1.mode`
pub(crate) const CLIENT_SIDE: u32 = 1;
const SERVER_SIDE: u32 = 2;

impl Session {
    /// The display is gone. Leaves the program as if nobody were looking at it.
    pub fn detach(&mut self) {
        self.phase = Phase::Detached;
        self.from_display = Input::default();
        self.to_display.clear();
        self.display_queue.clear();
        self.display_files.clear();
        self.display_objects.clear();
        self.cleanup.clear();
        self.placeholders.clear();
        self.globals.iter_mut().for_each(|global| global.display_name = None);
        for id in std::mem::take(&mut self.undescribed) {
            self.describe(id);
        }

        let ids: Vec<u32> = self.objects.keys().copied().collect();
        let mut popups = Vec::new();
        for id in ids {
            let Some(object) = self.objects.get_mut(&id) else { continue };
            if id >= DISPLAY_IDS {
                (object.on_display, object.gone) = (false, true);
                continue;
            }
            let (order, version, interface) = (object.order, object.version, object.interface.name);
            match &mut object.kind {
                Kind::Focus(focus) => {
                    let focus = focus.take();
                    self.leave(id, interface, version, focus);
                }
                Kind::TextInput(input) => {
                    let focus = input.focus.take();
                    if let Some(surface) = focus.filter(|&surface| self.surface(surface).is_some()) {
                        self.send(id, "leave", &[surface]);
                    }
                }
                // What was copied is already on the other machine, and may be outdated by the time
                // the next display is there. What was dragged has nowhere to go.
                Kind::Source { used: true, .. } if !object.gone => {
                    (object.on_display, object.gone) = (false, true);
                    self.send(id, "cancelled", &[]);
                }
                Kind::Surface(surface) => {
                    let outputs = std::mem::take(&mut surface.outputs);
                    for output in outputs {
                        // The number may be in use by something else.
                        let known = self.objects.get(&output);
                        if known.is_some_and(|known| known.interface.name == "wl_output") {
                            self.send(id, "leave", &[output]);
                        }
                    }
                    self.configure_new_window(id);
                }
                Kind::Buffer(buffer) => {
                    let buffer = buffer.clone();
                    self.release(&buffer);
                }
                Kind::XdgSurface(xdg_surface) => {
                    xdg_surface.serials.clear();
                    xdg_surface.restoring = false;
                }
                Kind::Callback { surface: None } => self.finish_callback(id),
                Kind::Popup { .. } if !object.gone => popups.push((order, id)),
                Kind::Other if interface == "wl_touch" => self.send(id, "cancel", &[]),
                _ => {}
            }
        }
        // Menus have to be closed from the innermost one.
        popups.sort_unstable();
        for (_, id) in popups.into_iter().rev() {
            self.hide_popup(id);
        }
        for id in std::mem::take(&mut self.unconfirmed) {
            self.confirm(id);
        }
        for id in std::mem::take(&mut self.pipes) {
            self.to_program.message(wire::PIPE_END, &[&id.to_le_bytes()]);
        }
    }

    fn leave(&mut self, id: u32, interface: &str, version: u32, focus: Option<u32>) {
        let focus = focus.filter(|&surface| self.surface(surface).is_some());
        if interface == "wl_data_device" {
            if focus.is_some() {
                self.send(id, "leave", &[]);
            }
            self.send(id, "selection", &[0]);
        } else if let Some(surface) = focus {
            self.last_serial += 1;
            self.send(id, "leave", &[self.last_serial, surface]);
            if interface == "wl_pointer" && version >= 5 {
                self.send(id, "frame", &[]);
            }
        }
    }

    /// Closes a menu. It stays closed on the next display.
    fn hide_popup(&mut self, id: u32) {
        let Some(object) = self.objects.get_mut(&id) else { return };
        (object.on_display, object.gone) = (false, true);
        let Kind::Popup { xdg_surface } = object.kind else { return };
        self.send(id, "popup_done", &[]);
        let Some(object) = self.objects.get_mut(&xdg_surface) else { return };
        (object.on_display, object.gone) = (false, true);
        let Kind::XdgSurface(XdgSurface { surface, .. }) = object.kind else { return };
        if let Some(surface) = self.surface(surface) {
            surface.buffer = None;
        }
    }

    /// Does what the display would do after a request that it does not see.
    pub(crate) fn answer(&mut self, id: u32, interface: &str, message: &Message) {
        match (interface, message.desc.name) {
            ("wl_display", "sync") => self.finish_callback(message.uint(0)),
            ("wl_display", "get_registry") | ("zxdg_output_manager_v1", "get_xdg_output") => {
                self.describe(message.uint(0));
            }
            ("wl_registry", "bind") => self.describe(message.uint(3)),
            ("wl_surface", "commit") => {
                if let Some(buffer) = self.surface(id).and_then(|surface| surface.buffer.clone()) {
                    self.release(&buffer);
                }
                self.configure_new_window(id);
            }
            ("xdg_surface", "get_popup") => {
                self.hide_popup(message.uint(0));
            }
            ("zxdg_decoration_manager_v1", "get_toplevel_decoration") => {
                let mode = if self.live() { CLIENT_SIDE } else { SERVER_SIDE };
                self.send(message.uint(0), "configure", &[mode]);
            }
            ("zxdg_toplevel_decoration_v1", "set_mode") => {
                // A display that does not know about this does not draw title bars.
                let mode = if self.live() { CLIENT_SIDE } else { message.uint(0) };
                self.send(id, "configure", &[mode]);
            }
            ("wl_data_device", "start_drag" | "set_selection") if message.uint(0) != 0 => {
                self.send(message.uint(0), "cancelled", &[]);
            }
            _ => {}
        }
    }

    /// A window without content waits to be told its size.
    fn configure_new_window(&mut self, surface: u32) {
        let Some(surface) = self.surface(surface).filter(|surface| surface.committed) else { return };
        let Some(id) = surface.xdg_surface else { return };
        let Some(xdg_surface) = self.xdg_surface(id).filter(|xdg_surface| !xdg_surface.configured) else {
            return;
        };
        xdg_surface.configured = true;
        let Some(role) = xdg_surface.role else { return };
        let Some(Object { kind: Kind::Toplevel { size, .. }, .. }) = self.objects.get(&role) else { return };
        let (width, height) = *size;
        self.send(role, "configure", &[width, height, 0]);
        self.last_serial += 1;
        self.send(id, "configure", &[self.last_serial]);
    }

    /// Offers what we know of to a registry of the program.
    fn announce(&mut self, registry: u32) {
        if self.globals.is_empty() {
            let offered = protocol::OFFERED_ALONE.iter().zip(1..);
            self.globals.extend(offered.map(|(&(interface, version), name)| Global {
                interface: protocol::global(interface).unwrap(),
                version,
                name,
                display_name: None,
                display_version: 0,
            }));
        }
        for global in self.globals.iter() {
            self.to_program.wayland(&global_event(registry, global), &[]);
        }
    }

    /// What a display says when a program creates one of these.
    fn describe(&mut self, id: u32) {
        let Some(object) = self.objects.get(&id) else { return };
        let version = object.version;
        match object.interface.name {
            "wl_registry" => self.announce(id),
            "zxdg_output_v1" => {
                let output = word(&object.created, 3).unwrap_or_default();
                self.describe_logical(id, output);
            }
            "wl_shm" => [ARGB8888, XRGB8888].iter().for_each(|&format| self.send(id, "format", &[format])),
            "wl_seat" => {
                self.send(id, "capabilities", &[POINTER | KEYBOARD]);
                if version >= 2 {
                    self.send(id, "name", &text("seat0"));
                }
            }
            "wl_output" => {
                let Screen { size: (width, height), scale } = self.screen.get();
                let name = [text("maypipe"), text("relay")].concat();
                self.send(id, "geometry", &[&[0; 5][..], &name, &[0]].concat());
                self.send(id, "mode", &[CURRENT | PREFERRED, width, height, 60_000]);
                if version >= 4 {
                    self.send(id, "name", &text("relay"));
                }
                if version >= 2 {
                    self.send(id, "scale", &[scale]);
                    self.send(id, "done", &[]);
                }
            }
            _ => {}
        }
    }

    /// The screen in the units that windows are measured in.
    pub(crate) fn describe_logical(&mut self, id: u32, output: u32) {
        let version = self.objects.get(&id).map_or(0, |object| object.version);
        let Screen { size: (width, height), scale } = self.screen.get();
        self.send(id, "logical_position", &[0, 0]);
        self.send(id, "logical_size", &[width / scale, height / scale]);
        if version >= 2 {
            self.send(id, "name", &text("relay"));
        }
        if version >= 3 {
            self.send(output, "done", &[]);
        } else {
            self.send(id, "done", &[]);
        }
    }
}
