//! A mouse click at a place on the screen, for the Windows adapters.

#![cfg(target_os = "windows")]

use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN,
    MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_VIRTUALDESK, MOUSEINPUT, MOUSE_EVENT_FLAGS,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

/// Left-click the middle of a rectangle in screen pixels, or say why not.
///
/// An element that is not displayed can report an empty rectangle at 0,0 or a
/// place outside the screen. Windows would take a click for either, and it
/// would land on something else.
pub(super) fn click_middle(x: i32, y: i32, width: i32, height: i32) -> Result<(), &'static str> {
    let (left, top, screen_width, screen_height) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    };
    let (Some(pixel_x), Some(pixel_y)) = (
        middle_pixel(x, width, left, screen_width),
        middle_pixel(y, height, top, screen_height),
    ) else {
        return Err("element has no place on the screen to click");
    };
    let dx = normalized(pixel_x, screen_width);
    let dy = normalized(pixel_y, screen_height);

    // Without MOUSEEVENTF_MOVE the coordinates are ignored, and the click
    // lands where the cursor happens to be.
    let inputs = [
        mouse_input(
            dx,
            dy,
            MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
        ),
        mouse_input(0, 0, MOUSEEVENTF_LEFTDOWN),
        mouse_input(0, 0, MOUSEEVENTF_LEFTUP),
    ];
    let sent = unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) };
    if sent as usize == inputs.len() {
        Ok(())
    } else {
        Err("SendInput failed for coordinate click")
    }
}

/// The middle of one side of a rectangle, counted from the start of the
/// screen. `None` if the side is empty or its middle is not on the screen.
fn middle_pixel(start: i32, length: i32, screen_start: i32, screen_length: i32) -> Option<i32> {
    if length <= 0 {
        return None;
    }
    let pixel = i64::from(start) + i64::from(length / 2) - i64::from(screen_start);
    (0..i64::from(screen_length))
        .contains(&pixel)
        .then_some(pixel as i32)
}

fn mouse_input(dx: i32, dy: i32, flags: MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

/// A pixel of a screen side of `length` pixels, on the scale of 0 to 65535
/// that `SendInput` uses. Aims at the middle of the pixel.
fn normalized(pixel: i32, length: i32) -> i32 {
    let length = i64::from(length.max(1));
    ((i64::from(pixel) * 65536 + 32768) / length) as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_element_on_the_screen_has_a_middle_to_click() {
        assert_eq!(middle_pixel(100, 50, 0, 1920), Some(125));
        // A monitor to the left of the primary one.
        assert_eq!(middle_pixel(-1900, 100, -1920, 3840), Some(70));
        assert_eq!(middle_pixel(0, 0, 0, 1920), None);
        assert_eq!(middle_pixel(10, -1, 0, 1920), None);
        assert_eq!(middle_pixel(-200, 100, 0, 1920), None);
        assert_eq!(middle_pixel(1900, 100, 0, 1920), None);
        assert_eq!(middle_pixel(i32::MAX, i32::MAX, -1920, 3840), None);
    }

    #[test]
    fn a_normalized_place_is_in_the_pixel_it_came_from() {
        for length in [800, 1920, 2560, 3840, 7680] {
            for pixel in [0, 1, length / 2, length - 2, length - 1] {
                let place = i64::from(normalized(pixel, length));
                assert!((0..=65535).contains(&place), "{pixel} of {length}");
                assert_eq!(place * i64::from(length) / 65536, i64::from(pixel));
            }
        }
    }
}
