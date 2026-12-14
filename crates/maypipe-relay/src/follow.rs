//! Remembers what the requests of a program change.

use std::{cell::Cell, collections::BTreeSet, io, rc::Rc};

use wayland_server::backend::protocol::Interface;

use crate::{
    protocol::{opcode, Message, DISPLAY_IDS},
    session::Session,
    state::{is_setting, Buffer, Kind, Object, TextInput, XdgSurface, FULLSCREEN, MAXIMIZED},
    wire::invalid,
};

impl Session {
    pub(crate) fn new_kind(
        &mut self,
        child: &'static Interface,
        parent: u32,
        message: &Message,
        files: &[i32],
    ) -> io::Result<Kind> {
        Ok(match child.name {
            "wl_registry" => Kind::Registry,
            "wl_callback" if message.desc.name == "frame" => Kind::Callback { surface: Some(parent) },
            "wl_callback" => Kind::Callback { surface: None },
            "wl_shm_pool" => {
                let file = files.first().and_then(|id| self.files.get(id));
                Kind::Pool(file.ok_or_else(|| invalid("shared memory without a file"))?.clone())
            }
            "wl_buffer" => {
                let Kind::Pool(file) = &self.objects[&parent].kind else {
                    return Err(invalid("a picture outside of shared memory"));
                };
                Kind::Buffer(Rc::new(Buffer {
                    id: message.uint(0),
                    file: file.clone(),
                    layout: [1, 2, 3, 4, 5].map(|index| message.uint(index)),
                    busy: Cell::new(false),
                    destroyed: Cell::new(false),
                }))
            }
            "wl_region" => Kind::Region(Vec::new()),
            "wl_surface" => Kind::Surface(Box::default()),
            "wl_subsurface" => {
                let (surface, parent) = (message.uint(1), message.uint(2));
                if let Some(parent_surface) = self.surface(parent) {
                    if parent_surface.stack.is_empty() {
                        parent_surface.stack.push(parent);
                    }
                    parent_surface.stack.push(surface);
                }
                Kind::Subsurface { surface, parent }
            }
            "xdg_surface" => {
                let surface = message.uint(1);
                if let Some(surface) = self.surface(surface) {
                    surface.xdg_surface = Some(message.uint(0));
                }
                Kind::XdgSurface(XdgSurface { surface, ..XdgSurface::default() })
            }
            "xdg_toplevel" | "xdg_popup" => {
                if let Some(xdg_surface) = self.xdg_surface(parent) {
                    xdg_surface.role = Some(message.uint(0));
                }
                if child.name == "xdg_popup" {
                    Kind::Popup { xdg_surface: parent }
                } else {
                    Kind::Toplevel { xdg_surface: parent, size: (0, 0), states: Vec::new() }
                }
            }
            "wl_keyboard" | "wl_pointer" | "wl_data_device" => Kind::Focus(None),
            "wp_viewport" => Kind::Viewport(message.uint(1)),
            "zwp_text_input_v3" => Kind::TextInput(TextInput::default()),
            "wl_data_source" => Kind::Source { offers: Vec::new(), used: false },
            _ => Kind::Other,
        })
    }

    /// Remembers what a request changes. Returns false if the display must not see it.
    pub(crate) fn follow(&mut self, id: u32, interface: &str, message: &Message) -> bool {
        let name = message.desc.name;
        let request = message.raw.to_vec();
        let kind = opcode(message.raw).unwrap_or_default();
        let first = self.objects.get(&message.uint(0)).map(|object| &object.kind);
        let buffer = match first {
            Some(Kind::Buffer(buffer)) => Some(buffer.clone()),
            _ => None,
        };
        let region = match first {
            Some(Kind::Region(requests)) => Some(Rc::new(requests.clone())),
            _ => None,
        };
        let Some(object) = self.objects.get_mut(&id) else { return true };
        if is_setting(interface, name) {
            object.settings.insert(kind, request.clone());
        }
        match (&mut object.kind, name) {
            (Kind::Region(requests), "add" | "subtract") => requests.push(request),
            (Kind::Source { offers, .. }, "offer") => offers.push(request),
            (Kind::Viewport(surface), "set_destination") => {
                let surface = *surface;
                // -1 turns it off
                let size = (message.uint(0), message.uint(1));
                if let Some(surface) = self.surface(surface) {
                    surface.scaled_to = (size.0 as i32 > 0).then_some(size);
                }
            }
            (Kind::TextInput(input), "commit") => input.commits = input.commits.wrapping_add(1),
            (Kind::Focus(_), "set_selection" | "start_drag") => {
                let source = self.objects.get_mut(&message.uint(0));
                if let Some(Object { kind: Kind::Source { used, .. }, .. }) = source {
                    *used = true;
                }
            }
            // The display's answer replaces this, if there is one.
            (Kind::Toplevel { states, .. }, "set_maximized" | "set_fullscreen") => {
                states.push(if name == "set_maximized" { MAXIMIZED } else { FULLSCREEN });
            }
            (Kind::Toplevel { states, .. }, "unset_maximized") => states.retain(|&state| state != MAXIMIZED),
            (Kind::Toplevel { states, .. }, "unset_fullscreen") => {
                states.retain(|&state| state != FULLSCREEN);
            }
            (Kind::Surface(surface), _) => {
                let pending = &mut surface.pending;
                match name {
                    "attach" => pending.buffer = Some(buffer),
                    "damage" | "damage_buffer" => pending.damage.push(request),
                    "frame" => pending.frames.push(message.uint(0)),
                    "set_opaque_region" | "set_input_region" => _ = pending.regions.insert(name, region),
                    "set_buffer_transform" | "set_buffer_scale" => {
                        pending.settings.insert(kind, request);
                    }
                    "commit" => {
                        if let Some(Some(buffer)) = &pending.buffer {
                            buffer.busy.set(true);
                        }
                        let unmapped = matches!(pending.buffer, Some(None)) && surface.buffer.is_some();
                        surface.commit();
                        surface.committed = !unmapped;
                    }
                    _ => {}
                }
            }
            (Kind::Subsurface { surface, parent }, "place_above" | "place_below") => {
                let (surface, parent, sibling) = (*surface, *parent, message.uint(0));
                if let Some(parent) = self.surface(parent) {
                    parent.stack.retain(|&other| other != surface);
                    if let Some(at) = parent.stack.iter().position(|&other| other == sibling) {
                        parent.stack.insert(at + usize::from(name == "place_above"), surface);
                    }
                }
            }
            (Kind::Subsurface { .. }, "set_sync" | "set_desync") => {
                object.settings.retain(|_, request| {
                    Message::parse(request, object.interface.requests)
                        .is_ok_and(|message| message.desc.name == "set_position")
                });
                object.settings.insert(kind, request);
            }
            (Kind::XdgSurface(xdg_surface), "set_window_geometry") => {
                xdg_surface.geometry = Some((message.uint(2), message.uint(3)));
            }
            (Kind::XdgSurface(xdg_surface), "ack_configure") => {
                // From an earlier display, or we have already acknowledged it.
                let serial = message.uint(0);
                let Some(at) = xdg_surface.serials.iter().position(|&known| known == serial) else {
                    return false;
                };
                xdg_surface.serials.drain(..=at);
            }
            _ => {}
        }
        true
    }

    pub(crate) fn destroy(&mut self, id: u32) {
        let Some(object) = self.objects.remove(&id) else { return };
        self.undescribed.remove(&id);
        match object.kind {
            Kind::Buffer(buffer) => buffer.destroyed.set(true),
            Kind::Viewport(surface) => {
                if let Some(surface) = self.surface(surface) {
                    surface.scaled_to = None;
                }
                return;
            }
            Kind::Subsurface { surface, parent } => {
                if let Some(parent) = self.surface(parent) {
                    parent.stack.retain(|&other| other != surface);
                }
                if let Some(surface) = self.surface(surface) {
                    surface.buffer = None;
                }
                return;
            }
            Kind::XdgSurface(xdg_surface) => {
                if let Some(surface) = self.surface(xdg_surface.surface) {
                    surface.xdg_surface = None;
                }
                return;
            }
            Kind::Toplevel { xdg_surface, .. } | Kind::Popup { xdg_surface } => {
                let Some(xdg_surface) = self.xdg_surface(xdg_surface) else { return };
                (xdg_surface.role, xdg_surface.configured) = (None, false);
                let surface = xdg_surface.surface;
                if let Some(surface) = self.surface(surface) {
                    (surface.buffer, surface.committed) = (None, false);
                }
                self.forget_parent(id);
                return;
            }
            Kind::Pool(_) | Kind::Surface(_) => {}
            _ => {
                if id >= DISPLAY_IDS {
                    self.display_objects.retain(|_, &mut program| program != id);
                }
                return;
            }
        }
        // Files that neither pools nor pictures need any more. waypipe drops them as well.
        let mut used: BTreeSet<i32> = self.program_queue.iter().copied().collect();
        used.extend(self.objects.values().filter_map(|object| match &object.kind {
            Kind::Pool(file) => Some(file.id),
            Kind::Buffer(buffer) => Some(buffer.file.id),
            _ => None,
        }));
        self.files.retain(|id, file| used.contains(id) || Rc::strong_count(file) > 1);
    }

    /// Windows that belong to this one must not be given to whatever gets its number next.
    fn forget_parent(&mut self, toplevel: u32) {
        for object in self.objects.values_mut() {
            let requests = object.interface.requests;
            object.settings.retain(|_, request| {
                !Message::parse(request, requests)
                    .is_ok_and(|message| message.desc.name == "set_parent" && message.uint(0) == toplevel)
            });
        }
    }
}
