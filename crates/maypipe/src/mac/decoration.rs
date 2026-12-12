//! 窗口上的彩色边框和主机名水印，按 [`Config`] 开启；还有断线时的提示。
//!
//! 都是叠在窗口上的图层：不改变窗口尺寸，不接收鼠标，也不进入远端程序的画面。
//!
//! 有 Mac 标题栏的窗口，边框分两半画：标题栏里画上半圈，内容视图里画其余部分。
//! 不能用一个视图盖住整个窗口，系统发现窗口框里有不认识的视图，会把标题排到错误的位置。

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
    mac::{
        ui::{self, Event},
        window::{titlebar, Native, Role},
    },
    remote::app_info,
    wayland::state::App,
};

const FONT_SIZE: CGFloat = 13.0;
/// 水印离窗口右边和下边的距离，要避开圆角。
const MARGIN: CGFloat = 12.0;
/// 文字到圆角底边缘的距离。
const PADDING: CGSize = CGSize { width: 9.0, height: 3.0 };

define_class!(
    /// 盖住标题栏的透明视图，鼠标穿过它落到下面的按钮上。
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
    /// 画在 Mac 标题栏里的另一半边框。
    titlebar_border: Option<Retained<CALayer>>,
    titlebar: Option<Retained<NSView>>,
    watermark: Option<Label>,
}

impl Decoration {
    /// `host`：还不知道主机名时为空，之后用 [`Self::set_host`] 补上。
    pub fn new(native: &Native, config: &Config, host: Option<&str>) -> Option<Self> {
        if !config.border.enabled && !config.watermark.enabled {
            return None;
        }
        // 不直接加进 Metal 图层，要有一层负责裁掉边框多画的部分。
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
            // 左边和上边的距离可变，于是始终贴着右下角。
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

    /// 全屏时没有圆角，标题栏也收起来了，由内容视图画完整的一圈。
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

/// 断线期间压暗画面并写上原因，让人知道现在操作没有用。丢弃时消失。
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

        // 四边的距离都可变，于是始终居中。
        let centered = CAAutoresizingMask::LayerMinXMargin
            | CAAutoresizingMask::LayerMaxXMargin
            | CAAutoresizingMask::LayerMinYMargin
            | CAAutoresizingMask::LayerMaxYMargin;
        let label = Label::new(&shade, 0.95, centered);
        label.text.setContentsScale(native.window.backingScaleFactor());
        let window = shade.bounds().size;
        label.set_text("连接已断开，正在重连…", |label| {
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

/// 系统没有公开窗口圆角的大小，这是对着截图量出来的。
fn window_corner_radius() -> CGFloat {
    let new_design = NSProcessInfo::processInfo().operatingSystemVersion().majorVersion >= 26;
    if new_design {
        16.0
    } else {
        10.0
    }
}

/// 在标题栏里加一个带图层的视图。程序自绘标题栏时没有 Mac 标题栏，返回 `None`。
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

/// `joined`：要和另一半边框拼接，相接的那一边不画，办法是多伸出去一截让上级裁掉。
///
/// 内容视图的坐标朝下，标题栏的朝上，所以两半的相接处都在 y = 0。
fn border_frame(parent: &CALayer, joined: bool) -> CGRect {
    const OVERLAP: CGFloat = 40.0;
    let mut frame = parent.bounds();
    if joined {
        frame.origin.y -= OVERLAP;
        frame.size.height += OVERLAP;
    }
    frame
}

/// 在 `parent` 里加一段边框，圆角和内容视图里那段的位置由 [`Decoration::set_fullscreen`] 决定。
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

/// 深色圆角底加白字，浅色和深色的程序上都看得清。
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
        // NSFont 和 CTFont 可以直接互换，后者是 CFType。
        let font: &CFType = unsafe { &*Retained::as_ptr(&font).cast() };
        unsafe { text.setFont(Some(font)) };
        text.setFontSize(FONT_SIZE);
        text.setForegroundColor(Some(&CGColor::new_srgb(1.0, 1.0, 1.0, 1.0)));
        background.addSublayer(&text);
        parent.addSublayer(&background);
        Self { background, text }
    }

    /// `place` 按标签的大小决定它的位置。
    fn set_text(&self, text: &str, place: impl FnOnce(CGSize) -> CGPoint) {
        unsafe { self.text.setString(Some(&NSString::from_str(text))) };
        let size = self.text.preferredFrameSize();
        self.text.setFrame(CGRect::new(CGPoint::new(PADDING.width, PADDING.height), size));
        let size = CGSize::new(size.width + PADDING.width * 2.0, size.height + PADDING.height * 2.0);
        self.background.setFrame(CGRect::new(place(size), size));
        self.background.setCornerRadius(size.height / 2.0);
    }
}

/// 关掉隐式动画，否则拖动窗口边缘时会慢半拍。
fn disable_animations(layer: &CALayer) {
    let none = NSNull::null();
    let none: &ProtocolObject<dyn CAAction> = ProtocolObject::from_ref(&*none);
    let keys = ["position", "bounds", "contents", "cornerRadius"].map(NSString::from_str);
    layer.setActions(Some(&NSDictionary::from_slices(&keys.each_ref().map(|key| &**key), &[none; 4])));
}

impl App {
    /// 水印要用主机名，在后台去问；问不到就用连接时的地址。连的不是远端时没有水印。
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

    /// 网页上改了边框或水印，换掉所有窗口上现有的。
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

/// ssh 目标里的主机：`user@host` 或 `ssh://user@host:port`。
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
