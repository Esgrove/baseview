//! Forwarding of keyboard messages that the window handler ignored to the parent window.
//!
//! A plugin window is a child of the host's window, and Windows delivers keyboard messages
//! only to the focused child. Without forwarding, host shortcuts such as Space for transport
//! do nothing while the plugin has focus, even when the plugin does not use the key.

use crate::EventStatus;
use windows_sys::Win32::Foundation::{LPARAM, WPARAM};
use windows_sys::Win32::UI::WindowsAndMessaging::{WM_CHAR, WM_KEYDOWN, WM_KEYUP};

/// One raw keyboard message, as received by the window procedure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct KeyMessage {
    pub msg: u32,
    pub wparam: WPARAM,
    pub lparam: LPARAM,
}

/// Decides which ignored keyboard messages to forward to the parent window.
///
/// [`KeyboardState`](super::keyboard::KeyboardState) reports a key press that produces
/// characters on its last `WM_CHAR`, not on its `WM_KEYDOWN`. The handler's status for that
/// event therefore decides the fate of the earlier `WM_KEYDOWN` too. The key down is forwarded
/// instead of the characters, because hosts match shortcuts and accelerators on key down,
/// and the parent's message loop translates the forwarded key down into its own characters.
///
/// System keys (`WM_SYS*`) are left to `DefWindowProc`, which already passes Alt menu
/// handling to the top-level window.
#[derive(Debug, Default)]
pub(crate) struct KeyForwarding {
    deferred_key_down: Option<KeyMessage>,
}

impl KeyForwarding {
    /// Records a message that produced no key event because later messages complete it.
    pub fn defer(&mut self, message: KeyMessage) {
        if message.msg == WM_KEYDOWN {
            self.deferred_key_down = Some(message);
        }
    }

    /// Returns the message to forward to the parent for a completed key event.
    pub fn complete(&mut self, message: KeyMessage, status: EventStatus) -> Option<KeyMessage> {
        let deferred_key_down = self.deferred_key_down.take();

        if !matches!(status, EventStatus::Ignored) {
            return None;
        }

        match message.msg {
            WM_KEYDOWN | WM_KEYUP => Some(message),
            WM_CHAR => Some(deferred_key_down.unwrap_or(message)),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::UI::WindowsAndMessaging::{WM_SYSCHAR, WM_SYSKEYDOWN, WM_SYSKEYUP};

    fn message(msg: u32, wparam: usize) -> KeyMessage {
        KeyMessage { msg, wparam, lparam: 0x0039_0001 }
    }

    #[test]
    fn captured_keys_stay_in_the_window() {
        let mut forwarding = KeyForwarding::default();
        assert_eq!(forwarding.complete(message(WM_KEYDOWN, 0x25), EventStatus::Captured), None);
        assert_eq!(forwarding.complete(message(WM_KEYUP, 0x25), EventStatus::Captured), None);
    }

    #[test]
    fn ignored_key_down_and_up_are_forwarded() {
        let mut forwarding = KeyForwarding::default();
        let down = message(WM_KEYDOWN, 0x25);
        let up = message(WM_KEYUP, 0x25);
        assert_eq!(forwarding.complete(down, EventStatus::Ignored), Some(down));
        assert_eq!(forwarding.complete(up, EventStatus::Ignored), Some(up));
    }

    #[test]
    fn ignored_character_forwards_its_deferred_key_down() {
        let mut forwarding = KeyForwarding::default();
        let down = message(WM_KEYDOWN, 0x20);
        forwarding.defer(down);
        assert_eq!(forwarding.complete(message(WM_CHAR, 0x20), EventStatus::Ignored), Some(down));
    }

    #[test]
    fn captured_character_drops_its_deferred_key_down() {
        let mut forwarding = KeyForwarding::default();
        forwarding.defer(message(WM_KEYDOWN, 0x31));
        assert_eq!(forwarding.complete(message(WM_CHAR, 0x31), EventStatus::Captured), None);
        let char_only = message(WM_CHAR, 0x32);
        assert_eq!(forwarding.complete(char_only, EventStatus::Ignored), Some(char_only));
    }

    #[test]
    fn dead_key_characters_keep_the_first_key_down() {
        let mut forwarding = KeyForwarding::default();
        let down = message(WM_KEYDOWN, 0xDD);
        forwarding.defer(down);
        forwarding.defer(message(WM_CHAR, 0xB4));
        assert_eq!(forwarding.complete(message(WM_CHAR, 0xB4), EventStatus::Ignored), Some(down));
    }

    #[test]
    fn a_completed_key_clears_a_stale_deferred_key_down() {
        let mut forwarding = KeyForwarding::default();
        forwarding.defer(message(WM_KEYDOWN, 0x41));
        let up = message(WM_KEYUP, 0x41);
        assert_eq!(forwarding.complete(up, EventStatus::Ignored), Some(up));
        let char_only = message(WM_CHAR, 0x61);
        assert_eq!(forwarding.complete(char_only, EventStatus::Ignored), Some(char_only));
    }

    #[test]
    fn system_keys_are_left_to_the_default_window_procedure() {
        let mut forwarding = KeyForwarding::default();
        forwarding.defer(message(WM_SYSKEYDOWN, 0x46));
        for msg in [WM_SYSKEYDOWN, WM_SYSKEYUP, WM_SYSCHAR] {
            assert_eq!(forwarding.complete(message(msg, 0x46), EventStatus::Ignored), None);
        }
    }
}
