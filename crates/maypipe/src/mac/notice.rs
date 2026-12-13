//! 窗口顶部的提示条，可以带按钮。盖在画面上，其他地方照常能用。

use objc2::{
    define_class, msg_send, rc::Retained, runtime::AnyObject, sel, ClassType, DefinedClass, MainThreadMarker,
    MainThreadOnly,
};
use objc2_app_kit::*;
use objc2_core_graphics::CGColor;
use objc2_foundation::{NSObject, NSObjectProtocol, NSPoint, NSRect, NSSize, NSString};

use crate::mac::ui::{self, Event};

const PADDING: f64 = 12.0;
const SPACING: f64 = 8.0;
const HEIGHT: f64 = 40.0;
/// 离窗口上边的距离，让开自绘标题栏。
const TOP: f64 = 48.0;

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "MaypipeNoticeTarget"]
    #[ivars = u32]
    struct Target;

    unsafe impl NSObjectProtocol for Target {}

    impl Target {
        #[unsafe(method(confirm:))]
        fn confirm(&self, _sender: Option<&AnyObject>) {
            ui::post(Event::NoticeAnswered { id: *self.ivars(), confirmed: true })
        }
        #[unsafe(method(dismiss:))]
        fn dismiss(&self, _sender: Option<&AnyObject>) {
            ui::post(Event::NoticeAnswered { id: *self.ivars(), confirmed: false })
        }
    }
);

define_class!(
    /// 窗口在后台时，点一下就生效，不用先点一下让窗口到前面。
    #[unsafe(super(NSButton))]
    #[thread_kind = MainThreadOnly]
    #[name = "MaypipeNoticeButton"]
    struct NoticeButton;

    impl NoticeButton {
        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool { true }
    }
);

/// 按钮点了会收到 [`Event::NoticeAnswered`]。
pub enum Buttons<'a> {
    None,
    Cancel,
    /// 这个按钮和「取消」
    Confirm(&'a str),
}

/// 丢弃时消失。
pub struct Notice {
    pub id: u32,
    bar: Retained<NSVisualEffectView>,
    label: Retained<NSTextField>,
    buttons: Vec<Retained<NoticeButton>>,
    _target: Retained<Target>,
}

impl Notice {
    pub fn new(mtm: MainThreadMarker, window: &NSView, id: u32, text: &str, buttons: Buttons) -> Self {
        let target: Retained<Target> = unsafe { msg_send![super(Target::alloc(mtm).set_ivars(id)), init] };
        let bar = NSVisualEffectView::new(mtm);
        bar.setMaterial(NSVisualEffectMaterial::Popover);
        bar.setBlendingMode(NSVisualEffectBlendingMode::WithinWindow);
        bar.setState(NSVisualEffectState::Active);
        bar.setWantsLayer(true);
        if let Some(layer) = bar.layer() {
            layer.setCornerRadius(10.0);
            layer.setMasksToBounds(true);
            layer.setBorderWidth(1.0);
            layer.setBorderColor(Some(&CGColor::new_srgb(0.5, 0.5, 0.5, 0.5)));
        }
        let label = NSTextField::labelWithString(&NSString::from_str(text), mtm);
        label.setLineBreakMode(NSLineBreakMode::ByTruncatingMiddle);
        bar.addSubview(&label);

        let button = |title: &str, action| {
            let title = NSString::from_str(title);
            let button: Retained<NoticeButton> = unsafe {
                msg_send![
                    NoticeButton::class(),
                    buttonWithTitle: &*title,
                    target: &*target,
                    action: action,
                ]
            };
            button.sizeToFit();
            bar.addSubview(&button);
            button
        };
        let cancel = || button("取消", sel!(dismiss:));
        let buttons = match buttons {
            Buttons::None => Vec::new(),
            Buttons::Cancel => vec![cancel()],
            Buttons::Confirm(confirm) => vec![button(confirm, sel!(confirm:)), cancel()],
        };
        // 左右的距离可变，于是始终居中。
        bar.setAutoresizingMask(
            NSAutoresizingMaskOptions::ViewMinXMargin | NSAutoresizingMaskOptions::ViewMaxXMargin,
        );
        window.addSubview(&bar);
        let notice = Self { id, bar, label, buttons, _target: target };
        notice.arrange();
        notice
    }

    pub fn set_text(&self, text: &str) {
        self.label.setStringValue(&NSString::from_str(text));
        self.arrange();
    }

    /// 文字和按钮从左到右排开；窗口太窄时截短文字。
    fn arrange(&self) {
        let Some(window) = (unsafe { self.bar.superview() }) else { return };
        let available = window.bounds().size.width - PADDING * 2.0;
        self.label.sizeToFit();
        let mut label = self.label.frame().size;
        let buttons: f64 = self.buttons.iter().map(|button| SPACING + button.frame().size.width).sum();
        label.width = label.width.min(available - buttons - PADDING * 2.0).max(0.0);

        let place = |view: &NSView, x: f64, size: NSSize| {
            view.setFrame(NSRect::new(NSPoint::new(x, (HEIGHT - size.height) / 2.0), size));
            x + size.width + SPACING
        };
        let mut x = place(&self.label, PADDING, label);
        for button in &self.buttons {
            x = place(button, x, button.frame().size);
        }
        let width = x - SPACING + PADDING;
        let origin = NSPoint::new(((window.bounds().size.width - width) / 2.0).round(), TOP);
        self.bar.setFrame(NSRect::new(origin, NSSize::new(width, HEIGHT)));
    }
}

impl Drop for Notice {
    fn drop(&mut self) {
        self.bar.removeFromSuperview();
    }
}
