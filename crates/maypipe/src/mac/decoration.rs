//! The colored border and host name watermark on windows, as enabled in [`Config`], plus the
//! notice while disconnected.
//!
//! All of them are layers on top of the window: they do not change its size, receive the mouse, or
//! become part of the remote program's picture.
//!
//! On windows with a Mac title bar, the border is drawn in two parts: the upper one in the title
//! bar and the rest in the content view. A single view over the whole window will not do, because
//! the system misplaces the title when it finds an unknown view in the window frame.

use dispatch2::DispatchQueue;
use objc2::{define_class, msg_send, rc::Retained, runtime::ProtocolObject, MainThreadOnly};
use objc2_app_kit::{
    NSAutoresizingMaskOptions, NSFont, NSFontWeightSemibold, NSView, NSWindow, NSWindowStyleMask,
};
use objc2_core_foundation::{CFType, CGFloat, CGPoint, CGRect, CGSize};
use objc2_core_graphics::CGColor;
use objc2_foundation::{NSDictionary, NSNull, NSPoint, NSProcessInfo, NSString};
use objc2_quartz_core::{CAAction, CAAutoresizingMask, CALayer, CATextLayer};

use crate::{
    config::{Appearance, Border, Color, Config},
    i18n::pick,
    mac::{
        ui::{self, Event},
        window::{titlebar, Native, Role},
    },
    remote::app_info,
    wayland::state::App,
};

const FONT_SIZE: CGFloat = 13.0;
/// Distance of the watermark from the right and bottom edges, clear of the rounded corner.
const MARGIN: CGFloat = 12.0;
/// Distance from the text to the edge of its rounded background.
const PADDING: CGSize = CGSize { width: 9.0, height: 3.0 };

define_class!(
    /// A transparent view over the title bar; the mouse passes through it to the buttons below.
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "MaypipeTitlebarBorder"]
    struct TitlebarBorder;

    impl TitlebarBorder {
        #[unsafe(method(hitTest:))]
        fn hit_test(&self, _point: NSPoint) -> *mut NSView { std::ptr::null_mut() }
    }
);

pub struct Decoration {
    content: Retained<CALayer>,
    border: Option<Retained<CALayer>>,
    /// The other half of the border, drawn in the Mac title bar.
    titlebar_border: Option<Retained<CALayer>>,
    titlebar: Option<Retained<NSView>>,
    watermark: Option<Label>,
}

impl Decoration {
    /// `host`: empty while the host name is not known yet; fill it in later with
    /// [`Self::set_host`].
    pub fn new(native: &Native, config: &Config, host: Option<&str>) -> Option<Self> {
        if !config.border.enabled && !config.watermark.enabled {
            return None;
        }
        // Not added to the Metal layer directly, as another layer has to clip the excess part of
        // the border.
        let content = CALayer::new();
        disable_animations(&content);
        content.setFrame(native.layer.bounds());
        content.setAutoresizingMask(
            CAAutoresizingMask::LayerWidthSizable | CAAutoresizingMask::LayerHeightSizable,
        );
        native.layer.addSublayer(&content);

        let border = config.border.enabled.then(|| add_border(&content, &config.border));
        let titlebar = border.as_ref().and_then(|_| cover_titlebar(&native.window));
        let titlebar_border =
            titlebar.as_ref().and_then(|view| Some(add_border(&*view.layer()?, &config.border)));
        let watermark = config.watermark.enabled.then(|| {
            // The left and top margins are flexible, so it stays in the bottom-right corner.
            let corner = CAAutoresizingMask::LayerMinXMargin | CAAutoresizingMask::LayerMinYMargin;
            Label::new(&content, config.watermark.opacity, corner)
        });
        let decoration = Self { content, border, titlebar_border, titlebar, watermark };
        decoration.set_scale(native.window.backingScaleFactor());
        decoration.set_fullscreen(native.window.styleMask().contains(NSWindowStyleMask::FullScreen));
        if let Some(host) = host {
            decoration.set_host(host);
        }
        Some(decoration)
    }

    pub fn set_host(&self, host: &str) {
        if let Some(watermark) = &self.watermark {
            let window = self.content.bounds().size;
            watermark.set_text(host, |label| {
                CGPoint::new(window.width - label.width - MARGIN, window.height - label.height - MARGIN)
            });
        }
    }

    /// In fullscreen there are no rounded corners and the title bar is hidden, so the content view
    /// draws the whole border.
    pub fn set_fullscreen(&self, on: bool) {
        let radius = if on { 0.0 } else { window_corner_radius() };
        if let Some(border) = &self.border {
            border.setCornerRadius(radius);
            border.setFrame(border_frame(&self.content, self.titlebar_border.is_some() && !on));
        }
        if let Some(border) = &self.titlebar_border {
            border.setCornerRadius(radius);
            border.setHidden(on);
        }
    }

    pub fn set_scale(&self, scale: CGFloat) {
        if let Some(watermark) = &self.watermark {
            watermark.text.setContentsScale(scale);
        }
    }
}

impl Drop for Decoration {
    fn drop(&mut self) {
        self.content.removeFromSuperlayer();
        if let Some(titlebar) = &self.titlebar {
            titlebar.removeFromSuperview();
        }
    }
}

/// Dims the picture while disconnected and shows the reason, so that people know their input has no
/// effect. Disappears when dropped.
pub struct DisconnectedNotice {
    shade: Retained<CALayer>,
    label: Label,
}

impl DisconnectedNotice {
    pub fn new(native: &Native) -> Self {
        let shade = CALayer::new();
        disable_animations(&shade);
        shade.setFrame(native.layer.bounds());
        shade.setAutoresizingMask(
            CAAutoresizingMask::LayerWidthSizable | CAAutoresizingMask::LayerHeightSizable,
        );
        shade.setBackgroundColor(Some(&CGColor::new_srgb(0.0, 0.0, 0.0, 0.35)));
        native.layer.addSublayer(&shade);

        // All four margins are flexible, so it stays centered.
        let centered = CAAutoresizingMask::LayerMinXMargin
            | CAAutoresizingMask::LayerMaxXMargin
            | CAAutoresizingMask::LayerMinYMargin
            | CAAutoresizingMask::LayerMaxYMargin;
        let label = Label::new(&shade, 0.95, centered);
        label.text.setContentsScale(native.window.backingScaleFactor());
        let window = shade.bounds().size;
        label.set_text(pick("Disconnected, reconnecting…", "连接已断开，正在重连…"), |label| {
            CGPoint::new((window.width - label.width) / 2.0, (window.height - label.height) / 2.0)
        });
        Self { shade, label }
    }

    pub fn set_scale(&self, scale: CGFloat) {
        self.label.text.setContentsScale(scale);
    }
}

impl Drop for DisconnectedNotice {
    fn drop(&mut self) {
        self.shade.removeFromSuperlayer();
    }
}

/// The system does not publish the radius of window corners; this was measured from a screenshot.
fn window_corner_radius() -> CGFloat {
    let new_design = NSProcessInfo::processInfo().operatingSystemVersion().majorVersion >= 26;
    if new_design {
        16.0
    } else {
        10.0
    }
}

/// Adds a layer-backed view to the title bar. Returns `None` if the program draws its own title
/// bar, as there is no Mac one then.
fn cover_titlebar(window: &NSWindow) -> Option<Retained<NSView>> {
    if window.styleMask().contains(NSWindowStyleMask::FullSizeContentView) {
        return None;
    }
    let titlebar = titlebar(window)?;
    let bounds = titlebar.bounds();
    let view = TitlebarBorder::alloc(window.mtm()).set_ivars(());
    let view: Retained<TitlebarBorder> = unsafe { msg_send![super(view), initWithFrame: bounds] };
    view.setAutoresizingMask(
        NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable,
    );
    let layer = CALayer::new();
    disable_animations(&layer);
    layer.setFrame(bounds);
    view.setLayer(Some(&layer));
    view.setWantsLayer(true);
    titlebar.addSubview(&view);
    Some(view.into_super())
}

/// `joined`: meets the other half of the border. The side where they meet is not drawn, by
/// extending past the edge and letting the parent clip it.
///
/// Content view coordinates point down and title bar coordinates up, so both halves meet at y = 0.
fn border_frame(parent: &CALayer, joined: bool) -> CGRect {
    const OVERLAP: CGFloat = 40.0;
    let mut frame = parent.bounds();
    if joined {
        frame.origin.y -= OVERLAP;
        frame.size.height += OVERLAP;
    }
    frame
}

/// Adds part of the border to `parent`. Its corners, and the position of the part in the content
/// view, are set by [`Decoration::set_fullscreen`].
fn add_border(parent: &CALayer, config: &Border) -> Retained<CALayer> {
    parent.setMasksToBounds(true);
    let border = CALayer::new();
    disable_animations(&border);
    border.setFrame(border_frame(parent, true));
    border
        .setAutoresizingMask(CAAutoresizingMask::LayerWidthSizable | CAAutoresizingMask::LayerHeightSizable);
    let Color([r, g, b]) = config.color;
    border.setBorderColor(Some(&CGColor::new_srgb(r, g, b, 1.0)));
    border.setBorderWidth(config.width);
    parent.addSublayer(&border);
    border
}

/// White text on a dark rounded background, readable over both light and dark programs.
struct Label {
    background: Retained<CALayer>,
    text: Retained<CATextLayer>,
}

impl Label {
    fn new(parent: &CALayer, opacity: f64, autoresizing: CAAutoresizingMask) -> Self {
        let background = CALayer::new();
        let text = CATextLayer::new();
        disable_animations(&background);
        disable_animations(&text);
        background.setAutoresizingMask(autoresizing);
        background.setBackgroundColor(Some(&CGColor::new_srgb(0.1, 0.1, 0.12, 1.0)));
        background.setOpacity(opacity as f32);
        let font = NSFont::systemFontOfSize_weight(FONT_SIZE, unsafe { NSFontWeightSemibold });
        // NSFont and CTFont are interchangeable, and the latter is a CFType.
        let font: &CFType = unsafe { &*Retained::as_ptr(&font).cast() };
        unsafe { text.setFont(Some(font)) };
        text.setFontSize(FONT_SIZE);
        text.setForegroundColor(Some(&CGColor::new_srgb(1.0, 1.0, 1.0, 1.0)));
        background.addSublayer(&text);
        parent.addSublayer(&background);
        Self { background, text }
    }

    /// `place` decides the label's position based on its size.
    fn set_text(&self, text: &str, place: impl FnOnce(CGSize) -> CGPoint) {
        unsafe { self.text.setString(Some(&NSString::from_str(text))) };
        let size = self.text.preferredFrameSize();
        self.text.setFrame(CGRect::new(CGPoint::new(PADDING.width, PADDING.height), size));
        let size = CGSize::new(size.width + PADDING.width * 2.0, size.height + PADDING.height * 2.0);
        self.background.setFrame(CGRect::new(place(size), size));
        self.background.setCornerRadius(size.height / 2.0);
    }
}

/// Turns off implicit animations, or this would lag behind while dragging a window edge.
fn disable_animations(layer: &CALayer) {
    let none = NSNull::null();
    let none: &ProtocolObject<dyn CAAction> = ProtocolObject::from_ref(&*none);
    let keys = ["position", "bounds", "contents", "cornerRadius"].map(NSString::from_str);
    layer.setActions(Some(&NSDictionary::from_slices(&keys.each_ref().map(|key| &**key), &[none; 4])));
}

impl App {
    /// The watermark needs the host name. Ask for it in the background and fall back to the address
    /// used to connect. No watermark if we are not connected to a remote machine.
    pub fn request_host_name(&self) {
        if !self.config.watermark.enabled || self.host_name.is_some() {
            return;
        }
        let Some(ssh) = self.dock.remote.clone() else { return };
        let Some(address) = ssh.last().map(|host| host_part(&host.to_string_lossy()).to_owned()) else {
            return;
        };
        std::thread::spawn(move || {
            let host = app_info::host_name(&ssh).unwrap_or(address);
            DispatchQueue::main().exec_async(|| ui::post(Event::HostName(host)));
        });
    }

    /// The border or watermark was changed on the web page; replace them on all windows.
    pub fn change_appearance(&mut self, new: Appearance) {
        if !self.config.set_appearance(new) {
            return;
        }
        for win in &mut self.windows {
            if !matches!(win.role, Role::Toplevel(_)) {
                continue;
            }
            if let Some(native) = &mut win.native {
                native.decoration = None;
                native.decoration = Decoration::new(native, &self.config, self.host_name.as_deref());
            }
        }
        self.request_host_name();
    }

    pub fn host_name_known(&mut self, host: String) {
        let natives = self.windows.iter().filter_map(|win| win.native.as_ref());
        for decoration in natives.filter_map(|native| native.decoration.as_ref()) {
            decoration.set_host(&host);
        }
        self.host_name = Some(host);
    }
}

/// The host in an ssh destination: `user@host` or `ssh://user@host:port`.
fn host_part(destination: &str) -> &str {
    let uri = destination.strip_prefix("ssh://").or_else(|| destination.strip_prefix("https://"));
    let host = uri.unwrap_or(destination);
    let host = host.rsplit_once('@').map_or(host, |(_, host)| host);
    let without_port = uri.and_then(|_| host.rsplit_once(':'));
    without_port.map_or(host, |(host, _)| host)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_is_taken_from_the_ssh_destination() {
        for destination in ["box", "me@box", "ssh://me@box:2222", "ssh://box"] {
            assert_eq!(host_part(destination), "box");
        }
        assert_eq!(host_part("me@fe80::1"), "fe80::1");
    }
}
