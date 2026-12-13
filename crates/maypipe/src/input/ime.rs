//! Mac 输入法：决定每个按键是交给输入法变成文字，还是原样发给远端。
//!
//! AppKit 在 `interpretKeyEvents:` 里同步回调视图，告诉我们输入法做了什么；
//! 等它返回再一并判断。状态只在主线程访问，放在 `App` 之外，因为回调时 `App` 可能正被借用。

use std::cell::RefCell;

use objc2::{rc::Retained, MainThreadMarker};
use objc2_app_kit::{NSEvent, NSEventModifierFlags, NSTextInputContext};
use objc2_foundation::{NSArray, NSRange, NSRect};

use crate::{
    input::text_input::Composition,
    mac::ui::{self, Event, WaylandView},
};

/// 正在接收文字的输入框。
pub struct Target {
    /// 输入框所在的视图。它可能是弹窗，而按键总是到达主窗口的视图，所以只用来换算坐标。
    pub view: Retained<WaylandView>,
    /// 光标在 `view` 里的位置，候选框跟着它。
    pub cursor: NSRect,
}

#[derive(Default)]
struct State {
    target: Option<Target>,
    /// 还在拼写的文字和其中的光标范围。
    marked: String,
    cursor: (usize, usize),
    /// 正在处理的按键；鼠标点选候选词等情况下没有。
    key: Option<KeyTurn>,
}

/// 输入法处理一个按键期间发生的事。
#[derive(Default)]
struct KeyTurn {
    commit: String,
    /// 处理前或处理中有拼写内容。
    composing: bool,
    /// 输入法没处理这个键，交回给程序。
    command: bool,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::default();
}

fn with<R>(f: impl FnOnce(&mut State) -> R) -> R {
    STATE.with(|s| f(&mut s.borrow_mut()))
}

/// 输入框变了。换了窗口或不再接收文字时，放弃没拼完的内容。
pub fn set_target(target: Option<Target>, mtm: MainThreadMarker) {
    let (abandoned, moved) = with(|s| {
        let old = std::mem::replace(&mut s.target, target);
        let (same_view, moved) = match (&old, &s.target) {
            (Some(old), Some(new)) => (std::ptr::eq(&*old.view, &*new.view), old.cursor != new.cursor),
            _ => (false, false),
        };
        let abandoned = !same_view && !s.marked.is_empty();
        if abandoned {
            s.marked.clear();
        }
        (abandoned, moved)
    });
    // 这两个调用可能回调视图，不能在借用状态时进行。
    if abandoned {
        cancel_composition(mtm);
    } else if moved {
        if let Some(context) = NSTextInputContext::currentInputContext(mtm) {
            context.invalidateCharacterCoordinates();
        }
    }
}

/// 让输入法停止拼写，并收起候选框。
///
/// 取当前的输入上下文：在拼写的总是主窗口的视图，输入框或点击却可能在弹窗里。
fn cancel_composition(mtm: MainThreadMarker) {
    let Some(context) = NSTextInputContext::currentInputContext(mtm) else { return };
    context.discardMarkedText();
    // 系统拼音收到上面的调用后候选框仍留在原处，停用一次才会收起。
    context.deactivate();
    context.activate();
}

/// 让输入法先看按键。返回 true 表示它已经处理，不要再把按键发给远端。
pub fn key_down(view: &WaylandView, event: &NSEvent) -> bool {
    let shortcut =
        NSEventModifierFlags::Command | NSEventModifierFlags::Control | NSEventModifierFlags::Option;
    let active = with(|s| {
        if s.target.is_none() {
            return false;
        }
        let composing = has_marked(s);
        // 没在拼写时，组合键和长按重复都和输入法无关。
        if !composing && (event.modifierFlags().intersects(shortcut) || event.isARepeat()) {
            return false;
        }
        s.key = Some(KeyTurn { composing, ..Default::default() });
        true
    });
    if !active {
        return false;
    }
    view.interpretKeyEvents(&NSArray::from_slice(&[event]));
    let typed = event.characters().map(|s| s.to_string()).unwrap_or_default();
    let (composition, handled) = with(|s| {
        let turn = s.key.take().unwrap_or_default();
        finish(turn, &typed, &s.marked, s.cursor)
    });
    if let Some(composition) = composition {
        ui::post(Event::Compose(composition));
    }
    handled
}

/// 返回要发给远端的文字，以及按键是否已处理。`typed` 是这个键本身对应的字符。
fn finish(turn: KeyTurn, typed: &str, marked: &str, cursor: (usize, usize)) -> (Option<Composition>, bool) {
    // 输入法原样放行的普通字符：发按键而不是文字，远端的快捷键、长按重复才正常。
    let plain = !turn.composing && (turn.commit.is_empty() || turn.commit == typed);
    if plain {
        return (None, !turn.command && turn.commit.is_empty());
    }
    let composition = Composition { commit: turn.commit, preedit: marked.to_owned(), cursor };
    // 输入法结束拼写后又把按键交回来，先发文字再发按键；仍在拼写则不发。
    let handled = !(turn.command && marked.is_empty());
    (Some(composition), handled)
}

/// 输入法确定了一段文字。
///
/// `focused`：收到它的窗口是否还有键盘焦点。没有就丢弃，不能落进别的窗口；[`set_marked`] 同理。
pub fn insert(text: String, focused: bool) {
    let outside_key = with(|s| {
        s.marked.clear();
        match &mut s.key {
            Some(turn) => {
                turn.commit.push_str(&text);
                false
            }
            None => true,
        }
    });
    // 用鼠标点候选词、表情面板等，不在按键处理当中。
    if outside_key && focused {
        ui::post(Event::Compose(Composition { commit: text, ..Default::default() }));
    }
}

/// 拼写内容变了。`selected` 按 UTF-16 计。
pub fn set_marked(text: String, selected: NSRange, focused: bool) {
    let composition = with(|s| {
        let start = byte_offset(&text, selected.location);
        s.cursor = (start, byte_offset(&text, selected.location.saturating_add(selected.length)));
        s.marked = text;
        match &mut s.key {
            Some(turn) => {
                turn.composing = true;
                None
            }
            None => Some(Composition { preedit: s.marked.clone(), cursor: s.cursor, ..Default::default() }),
        }
    });
    if let Some(composition) = composition.filter(|_| focused) {
        ui::post(Event::Compose(composition));
    }
}

/// 拼写内容原样确定下来。
pub fn unmark() {
    let marked = with(|s| std::mem::take(&mut s.marked));
    if !marked.is_empty() {
        insert(marked, true);
    }
}

/// 点击别处时，和 Mac 程序一样把没拼完的内容原样留下。
pub fn finish_before_click(mtm: MainThreadMarker) {
    if with(|s| has_marked(s)) {
        unmark();
        cancel_composition(mtm);
    }
}

/// 输入法没处理按键，交回给程序。
pub fn command() {
    with(|s| {
        if let Some(turn) = &mut s.key {
            turn.command = true;
        }
    });
}

fn has_marked(state: &State) -> bool {
    !state.marked.is_empty()
}

/// 拼写内容的 UTF-16 长度，没有拼写时为 `None`。
pub fn marked_len() -> Option<usize> {
    with(|s| has_marked(s).then(|| s.marked.encode_utf16().count()))
}

/// 光标在屏幕上的位置。
pub fn cursor_on_screen() -> NSRect {
    let target = with(|s| s.target.as_ref().map(|t| (t.view.clone(), t.cursor)));
    let Some((view, cursor)) = target else { return NSRect::ZERO };
    let rect = view.convertRect_toView(cursor, None);
    view.window().map_or(rect, |window| window.convertRectToScreen(rect))
}

pub fn is_active() -> bool {
    with(|s| s.target.is_some())
}

fn byte_offset(text: &str, utf16: usize) -> usize {
    let mut units = 0;
    for (byte, c) in text.char_indices() {
        if units >= utf16 {
            return byte;
        }
        units += c.len_utf16();
    }
    text.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn turn(commit: &str, composing: bool, command: bool) -> KeyTurn {
        KeyTurn { commit: commit.into(), composing, command }
    }

    /// (发出的文字, 拼写内容, 按键已处理)
    fn result(turn: KeyTurn, typed: &str, marked: &str) -> (Option<(String, String)>, bool) {
        let (composition, handled) = finish(turn, typed, marked, (0, 0));
        (composition.map(|c| (c.commit, c.preedit)), handled)
    }

    fn text(commit: &str, preedit: &str) -> Option<(String, String)> {
        Some((commit.into(), preedit.into()))
    }

    #[test]
    fn plain_keys_stay_keys() {
        assert_eq!(result(turn("a", false, false), "a", ""), (None, false));
        assert_eq!(result(turn("", false, true), "\r", ""), (None, false)); // 回车、方向键
        assert_eq!(result(turn("", false, false), "x", ""), (None, true)); // 输入法悄悄吃掉
    }

    #[test]
    fn composed_text_replaces_the_key() {
        assert_eq!(result(turn("，", false, false), ",", ""), (text("，", ""), true)); // 中文标点
        assert_eq!(result(turn("", true, false), "n", "n"), (text("", "n"), true)); // 拼写中
        assert_eq!(result(turn("你好", true, false), " ", ""), (text("你好", ""), true)); // 选词
                                                                                          // 删光拼音
        assert_eq!(result(turn("", true, false), "\u{7f}", ""), (text("", ""), true));
    }

    #[test]
    fn key_handed_back_after_composing_follows_the_text() {
        assert_eq!(result(turn("你", true, true), "\r", ""), (text("你", ""), false));
        assert_eq!(result(turn("", true, true), "\r", "ni"), (text("", "ni"), true));
    }

    #[test]
    fn offsets_convert_from_utf16_to_bytes() {
        assert_eq!([0, 1, 2, 4, 9].map(|i| byte_offset("你a😀b", i)), [0, 3, 4, 8, 9]);
    }
}
