use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use loophole_wire::{Button, FromClient};
use objc2_core_foundation::{CFRetained, CGPoint};
use objc2_core_graphics::{
    CGDisplayBounds, CGEvent, CGEventField, CGEventFlags, CGEventSource, CGEventSourceStateID,
    CGEventTapLocation, CGEventType, CGMainDisplayID, CGMouseButton, CGScrollEventUnit,
};

const DOUBLE_CLICK: Duration = Duration::from_millis(500);

/// Maps a Linux evdev code to a macOS virtual key code, for an ANSI layout.
fn virtual_key(code: u16) -> Option<u16> {
    Some(match code {
        1 => 0x35,
        2 => 0x12,
        3 => 0x13,
        4 => 0x14,
        5 => 0x15,
        6 => 0x17,
        7 => 0x16,
        8 => 0x1A,
        9 => 0x1C,
        10 => 0x19,
        11 => 0x1D,
        12 => 0x1B,
        13 => 0x18,
        14 => 0x33,
        15 => 0x30,
        16 => 0x0C,
        17 => 0x0D,
        18 => 0x0E,
        19 => 0x0F,
        20 => 0x11,
        21 => 0x10,
        22 => 0x20,
        23 => 0x22,
        24 => 0x1F,
        25 => 0x23,
        26 => 0x21,
        27 => 0x1E,
        28 => 0x24,
        29 => 0x3B,
        30 => 0x00,
        31 => 0x01,
        32 => 0x02,
        33 => 0x03,
        34 => 0x05,
        35 => 0x04,
        36 => 0x26,
        37 => 0x28,
        38 => 0x25,
        39 => 0x29,
        40 => 0x27,
        41 => 0x32,
        42 => 0x38,
        43 => 0x2A,
        44 => 0x06,
        45 => 0x07,
        46 => 0x08,
        47 => 0x09,
        48 => 0x0B,
        49 => 0x2D,
        50 => 0x2E,
        51 => 0x2B,
        52 => 0x2F,
        53 => 0x2C,
        54 => 0x3C,
        55 => 0x43,
        56 => 0x3A,
        57 => 0x31,
        58 => 0x39,
        59 => 0x7A,
        60 => 0x78,
        61 => 0x63,
        62 => 0x76,
        63 => 0x60,
        64 => 0x61,
        65 => 0x62,
        66 => 0x64,
        67 => 0x65,
        68 => 0x6D,
        69 => 0x47,
        71 => 0x59,
        72 => 0x5B,
        73 => 0x5C,
        74 => 0x4E,
        75 => 0x56,
        76 => 0x57,
        77 => 0x58,
        78 => 0x45,
        79 => 0x53,
        80 => 0x54,
        81 => 0x55,
        82 => 0x52,
        83 => 0x41,
        86 => 0x0A,
        87 => 0x67,
        88 => 0x6F,
        96 => 0x4C,
        97 => 0x3E,
        98 => 0x4B,
        100 => 0x3D,
        102 => 0x73,
        103 => 0x7E,
        104 => 0x74,
        105 => 0x7B,
        106 => 0x7C,
        107 => 0x77,
        108 => 0x7D,
        109 => 0x79,
        110 => 0x72,
        111 => 0x75,
        113 => 0x4A,
        114 => 0x49,
        115 => 0x48,
        117 => 0x51,
        125 => 0x37,
        126 => 0x36,
        183 => 0x69,
        184 => 0x6B,
        185 => 0x71,
        186 => 0x6A,
        187 => 0x40,
        188 => 0x4F,
        189 => 0x50,
        190 => 0x5A,
        _ => return None,
    })
}

fn modifier(code: u16) -> Option<CGEventFlags> {
    Some(match code {
        42 | 54 => CGEventFlags::MaskShift,
        29 | 97 => CGEventFlags::MaskControl,
        56 | 100 => CGEventFlags::MaskAlternate,
        125 | 126 => CGEventFlags::MaskCommand,
        _ => return None,
    })
}

struct Click {
    button: Button,
    at: Instant,
    x: f64,
    y: f64,
    count: i64,
}

pub struct Injector {
    source: CFRetained<CGEventSource>,
    /// Points per video pixel.
    scale: (f64, f64),
    flags: CGEventFlags,
    held: Vec<Button>,
    at: CGPoint,
    click: Option<Click>,
}

impl Injector {
    pub fn new((width, height): (u32, u32)) -> Result<Self> {
        let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState)
            .context("creating an event source")?;
        let bounds = CGDisplayBounds(CGMainDisplayID());

        Ok(Self {
            source,
            scale: (
                bounds.size.width / f64::from(width),
                bounds.size.height / f64::from(height),
            ),
            flags: CGEventFlags(0),
            held: Vec::new(),
            at: CGPoint::new(0.0, 0.0),
            click: None,
        })
    }

    pub fn pixels_per_point(&self) -> f64 {
        1.0 / self.scale.0
    }

    fn post(&self, event: Option<CFRetained<CGEvent>>) {
        let Some(event) = event else { return };
        CGEvent::set_flags(Some(&event), self.flags);
        CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&event));
    }

    fn mouse_kind(button: Button, down: bool) -> (CGEventType, CGMouseButton) {
        match (button, down) {
            (Button::Left, true) => (CGEventType::LeftMouseDown, CGMouseButton::Left),
            (Button::Left, false) => (CGEventType::LeftMouseUp, CGMouseButton::Left),
            (Button::Right, true) => (CGEventType::RightMouseDown, CGMouseButton::Right),
            (Button::Right, false) => (CGEventType::RightMouseUp, CGMouseButton::Right),
            (Button::Middle | Button::Back | Button::Forward, true) => {
                (CGEventType::OtherMouseDown, Self::other(button))
            },
            (Button::Middle | Button::Back | Button::Forward, false) => {
                (CGEventType::OtherMouseUp, Self::other(button))
            },
        }
    }

    fn other(button: Button) -> CGMouseButton {
        match button {
            Button::Back => CGMouseButton(3),
            Button::Forward => CGMouseButton(4),
            Button::Left | Button::Right | Button::Middle => CGMouseButton::Center,
        }
    }

    fn click_count(&mut self, button: Button) -> i64 {
        let now = Instant::now();
        let count = match &self.click {
            Some(c)
                if c.button == button
                    && now.duration_since(c.at) < DOUBLE_CLICK
                    && (c.x - self.at.x).abs() < 4.0
                    && (c.y - self.at.y).abs() < 4.0 =>
            {
                c.count + 1
            },
            _ => 1,
        };

        self.click = Some(Click {
            button,
            at: now,
            x: self.at.x,
            y: self.at.y,
            count,
        });
        count
    }

    #[expect(
        clippy::rest_pattern_accessible_field,
        reason = "the session loop handles the messages that are not input"
    )]
    pub fn inject(&mut self, event: &FromClient) {
        match *event {
            FromClient::Key { code, down } => {
                if let Some(flag) = modifier(code) {
                    if down {
                        self.flags.0 |= flag.0;
                    } else {
                        self.flags.0 &= !flag.0;
                    }
                }

                let Some(key) = virtual_key(code) else { return };
                self.post(CGEvent::new_keyboard_event(Some(&self.source), key, down));
            },
            FromClient::Pointer { x, y } => {
                self.at = CGPoint::new(f64::from(x) * self.scale.0, f64::from(y) * self.scale.1);
                let (kind, button) = match self.held.first() {
                    Some(Button::Left) => (CGEventType::LeftMouseDragged, CGMouseButton::Left),
                    Some(Button::Right) => (CGEventType::RightMouseDragged, CGMouseButton::Right),
                    Some(&b) => (CGEventType::OtherMouseDragged, Self::other(b)),
                    None => (CGEventType::MouseMoved, CGMouseButton::Left),
                };
                self.post(CGEvent::new_mouse_event(
                    Some(&self.source),
                    kind,
                    self.at,
                    button,
                ));
            },
            FromClient::Button { button, down } => {
                let count = if down {
                    self.held.push(button);
                    self.click_count(button)
                } else {
                    self.held.retain(|&b| b != button);
                    self.click.as_ref().map_or(1, |c| c.count)
                };

                let (kind, number) = Self::mouse_kind(button, down);
                let event = CGEvent::new_mouse_event(Some(&self.source), kind, self.at, number);
                CGEvent::set_integer_value_field(
                    event.as_deref(),
                    CGEventField::MouseEventClickState,
                    count,
                );
                self.post(event);
            },
            FromClient::Scroll { dx, dy } => {
                self.post(CGEvent::new_scroll_wheel_event2(
                    Some(&self.source),
                    CGScrollEventUnit::Line,
                    2,
                    -dy,
                    -dx,
                    0,
                ));
            },
            FromClient::Clipboard(_) | FromClient::Keyframe | FromClient::Resize { .. } => {},
        }
    }
}
