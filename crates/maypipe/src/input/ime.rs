//! The Mac's input method: decides whether a key becomes text through the input method or goes to
//! the remote side as it is.
//!
//! AppKit calls back into the view from within `interpretKeyEvents:` to tell us what the input
//! method did, and everything is judged once it returns. The state is only used on the main thread
//! and lives outside `App`, which may be borrowed during those callbacks.

use std::cell::RefCell;

use objc2::{rc::Retained, MainThreadMarker};
use objc2_app_kit::{NSEvent, NSEventModifierFlags, NSTextInputContext};
use objc2_foundation::{NSArray, NSRange, NSRect};

use crate::{
    input::text_input::Composition,
    mac::ui::{self, Event, WaylandView},
};

/// The text field receiving text.
pub struct Target {
    /// The view containing the text field. It may be a popup, while keys always arrive at the main
    /// window's view, so this is only used to convert coordinates.
    pub view: Retained<WaylandView>,
    /// The cursor's position in `view`; the candidate window follows it.
    pub cursor: NSRect,
}

#[derive(Default)]
struct State {
    target: Option<Target>,
    /// The text being composed and the cursor range within it.
    marked: String,
    cursor: (usize, usize),
    /// The key being handled; none when, for example, a candidate is picked with the mouse.
    key: Option<KeyTurn>,
}

/// What happened while the input method handled a key.
#[derive(Default)]
struct KeyTurn {
    commit: String,
    /// There was composed text before or during handling.
    composing: bool,
    /// The input method did not handle the key and passed it back.
    command: bool,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::default();
}

fn with<R>(f: impl FnOnce(&mut State) -> R) -> R {
    STATE.with(|s| f(&mut s.borrow_mut()))
}

/// The text field changed. Drop unfinished text if the window changed or no longer accepts text.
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
    // These two calls may call back into the view, so the state must not be borrowed here.
    if abandoned {
        cancel_composition(mtm);
    } else if moved {
        if let Some(context) = NSTextInputContext::currentInputContext(mtm) {
            context.invalidateCharacterCoordinates();
        }
    }
}

/// Makes the input method stop composing and close its candidate window.
///
/// Uses the current input context: composing always happens in the main window's view, while the
/// text field or the click may be in a popup.
fn cancel_composition(mtm: MainThreadMarker) {
    let Some(context) = NSTextInputContext::currentInputContext(mtm) else { return };
    context.discardMarkedText();
    // The system's Pinyin leaves its candidate window behind after the call above; deactivating it
    // once closes it.
    context.deactivate();
    context.activate();
}

/// Lets the input method look at a key first. Returns true if it handled the key, which must then
/// not go to the remote side.
pub fn key_down(view: &WaylandView, event: &NSEvent) -> bool {
    let shortcut =
        NSEventModifierFlags::Command | NSEventModifierFlags::Control | NSEventModifierFlags::Option;
    let active = with(|s| {
        if s.target.is_none() {
            return false;
        }
        let composing = has_marked(s);
        // When not composing, key combinations and repeats have nothing to do with the input
        // method.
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

/// Returns the text for the remote side and whether the key was handled. `typed` is the character
/// the key itself stands for.
fn finish(turn: KeyTurn, typed: &str, marked: &str, cursor: (usize, usize)) -> (Option<Composition>, bool) {
    // A plain character the input method let through: send a key rather than text, so that remote
    // shortcuts and key repeat work.
    let plain = !turn.composing && (turn.commit.is_empty() || turn.commit == typed);
    if plain {
        return (None, !turn.command && turn.commit.is_empty());
    }
    let composition = Composition { commit: turn.commit, preedit: marked.to_owned(), cursor };
    // If the input method finished composing and passed the key back, send the text and then the
    // key; do not send the key while still composing.
    let handled = !(turn.command && marked.is_empty());
    (Some(composition), handled)
}

/// The input method committed some text.
///
/// `focused`: whether the receiving window still has keyboard focus. If not, drop the text so that
/// it does not end up in another window; the same goes for [`set_marked`].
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
    // A candidate clicked with the mouse, the emoji picker and so on, outside of key handling.
    if outside_key && focused {
        ui::post(Event::Compose(Composition { commit: text, ..Default::default() }));
    }
}

/// The composed text changed. `selected` counts UTF-16 units.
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

/// Commits the composed text as it is.
pub fn unmark() {
    let marked = with(|s| std::mem::take(&mut s.marked));
    if !marked.is_empty() {
        insert(marked, true);
    }
}

/// Clicking elsewhere keeps the unfinished text as it is, like Mac apps do.
pub fn finish_before_click(mtm: MainThreadMarker) {
    if with(|s| has_marked(s)) {
        unmark();
        cancel_composition(mtm);
    }
}

/// The input method did not handle the key and passed it back.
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

/// Length of the composed text in UTF-16 units, or `None` when not composing.
pub fn marked_len() -> Option<usize> {
    with(|s| has_marked(s).then(|| s.marked.encode_utf16().count()))
}

/// The cursor's position on the screen.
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

    /// (text sent, composed text, key handled)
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
        assert_eq!(result(turn("", false, true), "\r", ""), (None, false)); // Return, arrow keys
        assert_eq!(result(turn("", false, false), "x", ""), (None, true)); // swallowed
    }

    #[test]
    fn composed_text_replaces_the_key() {
        // Chinese punctuation
        assert_eq!(result(turn("，", false, false), ",", ""), (text("，", ""), true));
        assert_eq!(result(turn("", true, false), "n", "n"), (text("", "n"), true)); // composing
        assert_eq!(result(turn("你好", true, false), " ", ""), (text("你好", ""), true)); // candidate picked

        // All of the pinyin was deleted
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
