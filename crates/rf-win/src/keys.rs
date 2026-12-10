//! Keyboard-layout helpers. GPUI turns Shift+digit/punctuation into the layout's shifted
//! character and drops Shift (Turkish Q: Shift+2 → `'`, US: Shift+2 → `@`), so a binding written
//! as `ctrl-shift-2` never matches. `shifted_char` tells the app which key to bind instead.

use windows::Win32::UI::Input::KeyboardAndMouse::{MAPVK_VK_TO_CHAR, MAPVK_VK_TO_VSC, MapVirtualKeyW, ToUnicode, VK_SHIFT};

/// Whether the left mouse button is down right now (the button itself, not what a message says).
pub fn left_button_down() -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON};
    (unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) } as u16 & 0x8000) != 0
}

/// Unshifted character the active keyboard layout maps to `vk`, lower-cased.
pub fn unshifted_char(vk: u16) -> Option<String> {
    let data = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_CHAR) };
    if data == 0 {
        return None;
    }
    let ch = char::from_u32(data & 0xFFFF)?;
    (!ch.is_control() && !ch.is_whitespace()).then(|| ch.to_lowercase().to_string())
}

/// Maps a key name reported by GPUI (which uses the active keyboard layout's unshifted
/// character, e.g. `"с"` for `VK_C` on Ukrainian/Russian layouts) back to the Latin letter
/// `'a'..='z'` on the same physical key so `Ctrl+C` / `Ctrl+V` / `Ctrl+J` work in any layout.
pub fn latin_letter_for_key(key: &str) -> Option<char> {
    let mut chars = key.chars();
    let ch = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    if ch.is_ascii_alphabetic() {
        return Some(ch.to_ascii_lowercase());
    }
    let target = ch.to_lowercase().to_string();
    for vk in 0x41u16..=0x5Au16 {
        if unshifted_char(vk).as_deref() == Some(target.as_str()) {
            return char::from_u32((vk - 0x41 + b'a' as u16) as u32);
        }
    }
    None
}

/// Character the current keyboard layout produces for `vk` with Shift held, if printable.
pub fn shifted_char(vk: u16) -> Option<String> {
    let scan = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) };
    let mut state = [0u8; 256];
    state[VK_SHIFT.0 as usize] = 0x80;
    let mut buf = [0u16; 8];
    // same flags as GPUI's own lookup (0x1: menu active, 0x4: don't touch the keyboard state,
    // so dead keys stay pending for the real typing). A dead key (Turkish Shift+3 = ^)
    // returns a negative length but GPUI still reports its character, so do the same.
    let n = unsafe { ToUnicode(vk as u32, scan, Some(&state), &mut buf, 0x5) };
    let len = n.unsigned_abs() as usize;
    if len == 0 || len > buf.len() {
        return None;
    }
    let s = String::from_utf16(&buf[..len]).ok()?;
    let c = s.chars().next()?;
    (!c.is_control() && !c.is_whitespace()).then(|| s.to_lowercase())
}

#[cfg(test)]
mod tests {
    #[test]
    fn digits_have_shifted_chars() {
        // every common layout puts a printable character on Shift+2: a symbol on US and Turkish Q ("@", "'"), the digit itself on
        // French AZERTY, where the digits are the shifted characters (issue 1202: the test asked for "not 2" and failed there)
        let c = super::shifted_char(0x32).expect("shift+2");
        assert_eq!(c.chars().count(), 1, "{c:?}");
    }
}
