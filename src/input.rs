use std::collections::HashSet;

use anyhow::{Context, Result};
use evdev::{
    AbsInfo, AbsoluteAxisCode, AttributeSet, EventType, InputEvent, KeyCode, RelativeAxisCode,
    UinputAbsSetup, uinput::VirtualDevice,
};
use serde::Deserialize;
use tracing::debug;

const ABS_MAX: i32 = 32767;
/// Highest evdev key code registered on the virtual device (`KEY_COMPOSE`).
const MAX_KEY_CODE: u16 = 127;

#[derive(Debug, PartialEq, Deserialize)]
#[serde(tag = "t", deny_unknown_fields)]
pub enum InputMsg {
    #[serde(rename = "m")]
    Move { x: f32, y: f32 }, // Normalized 0.0..=1.0
    #[serde(rename = "b")]
    Button { btn: u8, down: bool }, // 0=left, 1=middle, 2=right
    #[serde(rename = "w")]
    Wheel { dy: i32 },
    #[serde(rename = "k")]
    Key { code: String, down: bool }, // W3C KeyboardEvent.code
}

pub struct VirtualInput {
    device: VirtualDevice,
    /// Keys/buttons currently held, so a dropped session can release them.
    pressed: HashSet<KeyCode>,
    wheel: WheelAccumulator,
}

/// Browser wheel deltas are pixels (~100 per mouse notch, tiny and frequent on
/// trackpads). Summing them keeps a trackpad swipe from becoming one notch per event.
#[derive(Default)]
struct WheelAccumulator(i32);

impl WheelAccumulator {
    const UNITS_PER_NOTCH: i32 = 100;
    const MAX_NOTCHES_PER_EVENT: i32 = 16;

    /// Returns the `REL_WHEEL` value to emit (0 = nothing yet). Browser deltaY > 0
    /// scrolls down, `REL_WHEEL` > 0 scrolls up, hence the sign flip.
    fn push(&mut self, dy: i32) -> i32 {
        self.0 = self.0.saturating_add(dy);
        let notches = self.0 / Self::UNITS_PER_NOTCH;
        self.0 %= Self::UNITS_PER_NOTCH;
        -notches.clamp(-Self::MAX_NOTCHES_PER_EVENT, Self::MAX_NOTCHES_PER_EVENT)
    }
}

impl VirtualInput {
    pub fn new() -> Result<Self> {
        // Mouse buttons + standard keyboard keys (KEY_ESC..=KEY_COMPOSE)
        let mut keys: AttributeSet<KeyCode> = (1..=MAX_KEY_CODE).map(KeyCode::new).collect();
        keys.insert(KeyCode::BTN_LEFT);
        keys.insert(KeyCode::BTN_RIGHT);
        keys.insert(KeyCode::BTN_MIDDLE);

        let mut rel_axes = AttributeSet::<RelativeAxisCode>::new();
        rel_axes.insert(RelativeAxisCode::REL_WHEEL);

        let abs_x = UinputAbsSetup::new(
            AbsoluteAxisCode::ABS_X,
            AbsInfo::new(0, 0, ABS_MAX, 0, 0, 1),
        );
        let abs_y = UinputAbsSetup::new(
            AbsoluteAxisCode::ABS_Y,
            AbsInfo::new(0, 0, ABS_MAX, 0, 0, 1),
        );

        let device = VirtualDevice::builder()
            .context("failed to open /dev/uinput (check udev rules & input group)")?
            .name("taildesk-virtual-input")
            .with_keys(&keys)?
            .with_relative_axes(&rel_axes)?
            .with_absolute_axis(&abs_x)?
            .with_absolute_axis(&abs_y)?
            .build()?;

        Ok(Self {
            device,
            pressed: HashSet::new(),
            wheel: WheelAccumulator::default(),
        })
    }

    pub fn handle(&mut self, msg: InputMsg) -> Result<()> {
        match msg {
            InputMsg::Move { x, y } => {
                self.device.emit(&[
                    InputEvent::new(EventType::ABSOLUTE.0, AbsoluteAxisCode::ABS_X.0, to_abs(x)),
                    InputEvent::new(EventType::ABSOLUTE.0, AbsoluteAxisCode::ABS_Y.0, to_abs(y)),
                ])?;
            }
            InputMsg::Button { btn, down } => {
                if let Some(key) = map_button(btn) {
                    self.key_event(key, down)?;
                }
            }
            InputMsg::Wheel { dy } => {
                let step = self.wheel.push(dy);
                if step != 0 {
                    self.device.emit(&[InputEvent::new(
                        EventType::RELATIVE.0,
                        RelativeAxisCode::REL_WHEEL.0,
                        step,
                    )])?;
                }
            }
            InputMsg::Key { code, down } => {
                if let Some(key) = map_w3c_code(&code) {
                    self.key_event(key, down)?;
                }
            }
        }
        Ok(())
    }

    fn key_event(&mut self, key: KeyCode, down: bool) -> Result<()> {
        self.device.emit(&[InputEvent::new(
            EventType::KEY.0,
            key.code(),
            i32::from(down),
        )])?;
        if down {
            self.pressed.insert(key);
        } else {
            self.pressed.remove(&key);
        }
        Ok(())
    }
}

impl Drop for VirtualInput {
    /// A viewer that disconnects mid-keypress must not leave keys stuck on the host.
    fn drop(&mut self) {
        let held: Vec<KeyCode> = self.pressed.iter().copied().collect();
        for key in held {
            if let Err(e) = self.key_event(key, false) {
                debug!("failed to release {key:?}: {e}");
            }
        }
    }
}

#[allow(
    clippy::cast_possible_truncation,
    reason = "clamped to 0..=ABS_MAX, which fits i32 exactly"
)]
fn to_abs(normalized: f32) -> i32 {
    (normalized.clamp(0.0, 1.0) * f32::from(i16::MAX)) as i32
}

fn map_button(btn: u8) -> Option<KeyCode> {
    match btn {
        0 => Some(KeyCode::BTN_LEFT),
        1 => Some(KeyCode::BTN_MIDDLE),
        2 => Some(KeyCode::BTN_RIGHT),
        _ => None,
    }
}

/// W3C `KeyboardEvent.code` -> Linux evdev `KeyCode`. Every entry must be
/// `<= MAX_KEY_CODE` or the virtual device will silently ignore it.
fn map_w3c_code(code: &str) -> Option<KeyCode> {
    Some(match code {
        "Escape" => KeyCode::KEY_ESC,
        "Enter" => KeyCode::KEY_ENTER,
        "Backspace" => KeyCode::KEY_BACKSPACE,
        "Tab" => KeyCode::KEY_TAB,
        "Space" => KeyCode::KEY_SPACE,
        "CapsLock" => KeyCode::KEY_CAPSLOCK,
        "ShiftLeft" => KeyCode::KEY_LEFTSHIFT,
        "ShiftRight" => KeyCode::KEY_RIGHTSHIFT,
        "ControlLeft" => KeyCode::KEY_LEFTCTRL,
        "ControlRight" => KeyCode::KEY_RIGHTCTRL,
        "AltLeft" => KeyCode::KEY_LEFTALT,
        "AltRight" => KeyCode::KEY_RIGHTALT,
        "MetaLeft" => KeyCode::KEY_LEFTMETA,
        "MetaRight" => KeyCode::KEY_RIGHTMETA,
        "ContextMenu" => KeyCode::KEY_COMPOSE,
        "ArrowUp" => KeyCode::KEY_UP,
        "ArrowDown" => KeyCode::KEY_DOWN,
        "ArrowLeft" => KeyCode::KEY_LEFT,
        "ArrowRight" => KeyCode::KEY_RIGHT,
        "Home" => KeyCode::KEY_HOME,
        "End" => KeyCode::KEY_END,
        "PageUp" => KeyCode::KEY_PAGEUP,
        "PageDown" => KeyCode::KEY_PAGEDOWN,
        "Insert" => KeyCode::KEY_INSERT,
        "Delete" => KeyCode::KEY_DELETE,
        "Minus" => KeyCode::KEY_MINUS,
        "Equal" => KeyCode::KEY_EQUAL,
        "BracketLeft" => KeyCode::KEY_LEFTBRACE,
        "BracketRight" => KeyCode::KEY_RIGHTBRACE,
        "Backslash" => KeyCode::KEY_BACKSLASH,
        "Semicolon" => KeyCode::KEY_SEMICOLON,
        "Quote" => KeyCode::KEY_APOSTROPHE,
        "Backquote" => KeyCode::KEY_GRAVE,
        "Comma" => KeyCode::KEY_COMMA,
        "Period" => KeyCode::KEY_DOT,
        "Slash" => KeyCode::KEY_SLASH,
        "F1" => KeyCode::KEY_F1,
        "F2" => KeyCode::KEY_F2,
        "F3" => KeyCode::KEY_F3,
        "F4" => KeyCode::KEY_F4,
        "F5" => KeyCode::KEY_F5,
        "F6" => KeyCode::KEY_F6,
        "F7" => KeyCode::KEY_F7,
        "F8" => KeyCode::KEY_F8,
        "F9" => KeyCode::KEY_F9,
        "F10" => KeyCode::KEY_F10,
        "F11" => KeyCode::KEY_F11,
        "F12" => KeyCode::KEY_F12,
        "KeyA" => KeyCode::KEY_A,
        "KeyB" => KeyCode::KEY_B,
        "KeyC" => KeyCode::KEY_C,
        "KeyD" => KeyCode::KEY_D,
        "KeyE" => KeyCode::KEY_E,
        "KeyF" => KeyCode::KEY_F,
        "KeyG" => KeyCode::KEY_G,
        "KeyH" => KeyCode::KEY_H,
        "KeyI" => KeyCode::KEY_I,
        "KeyJ" => KeyCode::KEY_J,
        "KeyK" => KeyCode::KEY_K,
        "KeyL" => KeyCode::KEY_L,
        "KeyM" => KeyCode::KEY_M,
        "KeyN" => KeyCode::KEY_N,
        "KeyO" => KeyCode::KEY_O,
        "KeyP" => KeyCode::KEY_P,
        "KeyQ" => KeyCode::KEY_Q,
        "KeyR" => KeyCode::KEY_R,
        "KeyS" => KeyCode::KEY_S,
        "KeyT" => KeyCode::KEY_T,
        "KeyU" => KeyCode::KEY_U,
        "KeyV" => KeyCode::KEY_V,
        "KeyW" => KeyCode::KEY_W,
        "KeyX" => KeyCode::KEY_X,
        "KeyY" => KeyCode::KEY_Y,
        "KeyZ" => KeyCode::KEY_Z,
        "Digit0" => KeyCode::KEY_0,
        "Digit1" => KeyCode::KEY_1,
        "Digit2" => KeyCode::KEY_2,
        "Digit3" => KeyCode::KEY_3,
        "Digit4" => KeyCode::KEY_4,
        "Digit5" => KeyCode::KEY_5,
        "Digit6" => KeyCode::KEY_6,
        "Digit7" => KeyCode::KEY_7,
        "Digit8" => KeyCode::KEY_8,
        "Digit9" => KeyCode::KEY_9,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_each_message_kind() {
        let parse = |s: &str| serde_json::from_str::<InputMsg>(s).unwrap();
        assert_eq!(
            parse(r#"{"t":"m","x":0.5,"y":1.0}"#),
            InputMsg::Move { x: 0.5, y: 1.0 }
        );
        assert_eq!(
            parse(r#"{"t":"b","btn":2,"down":true}"#),
            InputMsg::Button { btn: 2, down: true }
        );
        assert_eq!(
            parse(r#"{"t":"w","dy":-120}"#),
            InputMsg::Wheel { dy: -120 }
        );
        assert_eq!(
            parse(r#"{"t":"k","code":"KeyA","down":false}"#),
            InputMsg::Key {
                code: "KeyA".into(),
                down: false
            }
        );
    }

    #[test]
    fn rejects_unknown_fields_and_types() {
        assert!(serde_json::from_str::<InputMsg>(r#"{"t":"m","x":0,"y":0,"z":1}"#).is_err());
        assert!(serde_json::from_str::<InputMsg>(r#"{"t":"x"}"#).is_err());
    }

    #[test]
    fn small_trackpad_deltas_accumulate_into_notches() {
        let mut w = WheelAccumulator::default();
        assert_eq!([w.push(40), w.push(40), w.push(40)], [0, 0, -1]); // 120 -> 1 notch down, 20 left
        assert_eq!(w.push(80), -1); // 20 + 80
        assert_eq!(w.push(-100), 1); // scroll up
        assert_eq!(w.push(100_000), -16, "huge deltas are capped");
    }

    #[test]
    fn abs_clamps_to_axis_range() {
        assert_eq!(to_abs(-1.0), 0);
        assert_eq!(to_abs(0.0), 0);
        assert_eq!(to_abs(2.0), ABS_MAX);
    }

    #[test]
    fn mapped_keys_are_registered_on_the_device() {
        for code in [
            "Escape",
            "ContextMenu",
            "MetaRight",
            "F12",
            "Delete",
            "KeyZ",
            "Digit0",
            "Slash",
        ] {
            let key = map_w3c_code(code).unwrap();
            assert!((1..=MAX_KEY_CODE).contains(&key.code()), "{code}");
        }
        assert_eq!(map_w3c_code("Nope"), None);
        assert_eq!(map_button(3), None);
    }
}
