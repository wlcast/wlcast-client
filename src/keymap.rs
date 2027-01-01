use winit::keyboard::KeyCode;

/// Map `winit::keyboard::KeyCode` to standard Linux evdev keycode (`<linux/input-event-codes.h>`).
/// X11 keycodes on Linux/Xvfb/Xwayland using the standard evdev keymap are `evdev_code + 8`.
pub fn winit_keycode_to_evdev(code: KeyCode) -> Option<u32> {
    winit_keycode_to_evdev_mapped(code, false)
}

/// Map `winit::keyboard::KeyCode` to Linux evdev keycode, optionally swapping
/// Super (Cmd) and Control so macOS shortcuts (`Cmd+C/V/A/Z/W/...`) work
/// natively inside remote Linux applications while `Control` still reaches Linux Super.
pub fn winit_keycode_to_evdev_mapped(code: KeyCode, swap_super_ctrl: bool) -> Option<u32> {
    let code = if swap_super_ctrl {
        match code {
            KeyCode::SuperLeft => KeyCode::ControlLeft,
            KeyCode::SuperRight => KeyCode::ControlRight,
            KeyCode::ControlLeft => KeyCode::SuperLeft,
            KeyCode::ControlRight => KeyCode::SuperRight,
            other => other,
        }
    } else {
        code
    };
    let ev = match code {
        KeyCode::Escape => 1,
        KeyCode::Digit1 => 2,
        KeyCode::Digit2 => 3,
        KeyCode::Digit3 => 4,
        KeyCode::Digit4 => 5,
        KeyCode::Digit5 => 6,
        KeyCode::Digit6 => 7,
        KeyCode::Digit7 => 8,
        KeyCode::Digit8 => 9,
        KeyCode::Digit9 => 10,
        KeyCode::Digit0 => 11,
        KeyCode::Minus => 12,
        KeyCode::Equal => 13,
        KeyCode::Backspace => 14,
        KeyCode::Tab => 15,
        KeyCode::KeyQ => 16,
        KeyCode::KeyW => 17,
        KeyCode::KeyE => 18,
        KeyCode::KeyR => 19,
        KeyCode::KeyT => 20,
        KeyCode::KeyY => 21,
        KeyCode::KeyU => 22,
        KeyCode::KeyI => 23,
        KeyCode::KeyO => 24,
        KeyCode::KeyP => 25,
        KeyCode::BracketLeft => 26,
        KeyCode::BracketRight => 27,
        KeyCode::Enter => 28,
        KeyCode::ControlLeft => 29,
        KeyCode::KeyA => 30,
        KeyCode::KeyS => 31,
        KeyCode::KeyD => 32,
        KeyCode::KeyF => 33,
        KeyCode::KeyG => 34,
        KeyCode::KeyH => 35,
        KeyCode::KeyJ => 36,
        KeyCode::KeyK => 37,
        KeyCode::KeyL => 38,
        KeyCode::Semicolon => 39,
        KeyCode::Quote => 40,
        KeyCode::Backquote => 41,
        KeyCode::ShiftLeft => 42,
        KeyCode::Backslash => 43,
        KeyCode::KeyZ => 44,
        KeyCode::KeyX => 45,
        KeyCode::KeyC => 46,
        KeyCode::KeyV => 47,
        KeyCode::KeyB => 48,
        KeyCode::KeyN => 49,
        KeyCode::KeyM => 50,
        KeyCode::Comma => 51,
        KeyCode::Period => 52,
        KeyCode::Slash => 53,
        KeyCode::ShiftRight => 54,
        KeyCode::NumpadMultiply => 55,
        KeyCode::AltLeft => 56,
        KeyCode::Space => 57,
        KeyCode::CapsLock => 58,
        KeyCode::F1 => 59,
        KeyCode::F2 => 60,
        KeyCode::F3 => 61,
        KeyCode::F4 => 62,
        KeyCode::F5 => 63,
        KeyCode::F6 => 64,
        KeyCode::F7 => 65,
        KeyCode::F8 => 66,
        KeyCode::F9 => 67,
        KeyCode::F10 => 68,
        KeyCode::NumLock => 69,
        KeyCode::ScrollLock => 70,
        KeyCode::Numpad7 => 71,
        KeyCode::Numpad8 => 72,
        KeyCode::Numpad9 => 73,
        KeyCode::NumpadSubtract => 74,
        KeyCode::Numpad4 => 75,
        KeyCode::Numpad5 => 76,
        KeyCode::Numpad6 => 77,
        KeyCode::NumpadAdd => 78,
        KeyCode::Numpad1 => 79,
        KeyCode::Numpad2 => 80,
        KeyCode::Numpad3 => 81,
        KeyCode::Numpad0 => 82,
        KeyCode::NumpadDecimal => 83,
        KeyCode::F11 => 87,
        KeyCode::F12 => 88,
        KeyCode::NumpadEnter => 96,
        KeyCode::ControlRight => 97,
        KeyCode::NumpadDivide => 98,
        KeyCode::PrintScreen => 99,
        KeyCode::AltRight => 100,
        KeyCode::Home => 102,
        KeyCode::ArrowUp => 103,
        KeyCode::PageUp => 104,
        KeyCode::ArrowLeft => 105,
        KeyCode::ArrowRight => 106,
        KeyCode::End => 107,
        KeyCode::ArrowDown => 108,
        KeyCode::PageDown => 109,
        KeyCode::Insert => 110,
        KeyCode::Delete => 111,
        KeyCode::SuperLeft => 125,
        KeyCode::SuperRight => 126,
        _ => return None,
    };
    Some(ev)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_mapping_preserves_ctrl_and_super() {
        assert_eq!(winit_keycode_to_evdev(KeyCode::ControlLeft), Some(29));
        assert_eq!(winit_keycode_to_evdev(KeyCode::ControlRight), Some(97));
        assert_eq!(winit_keycode_to_evdev(KeyCode::SuperLeft), Some(125));
        assert_eq!(winit_keycode_to_evdev(KeyCode::SuperRight), Some(126));
        assert_eq!(winit_keycode_to_evdev(KeyCode::KeyC), Some(46));
    }

    #[test]
    fn swap_super_ctrl_maps_cmd_to_linux_ctrl_and_ctrl_to_super() {
        assert_eq!(
            winit_keycode_to_evdev_mapped(KeyCode::SuperLeft, true),
            Some(29)
        );
        assert_eq!(
            winit_keycode_to_evdev_mapped(KeyCode::SuperRight, true),
            Some(97)
        );
        assert_eq!(
            winit_keycode_to_evdev_mapped(KeyCode::ControlLeft, true),
            Some(125)
        );
        assert_eq!(
            winit_keycode_to_evdev_mapped(KeyCode::ControlRight, true),
            Some(126)
        );
        assert_eq!(winit_keycode_to_evdev_mapped(KeyCode::KeyV, true), Some(47));
    }
}
