use serde_json::{json, Value};

use crate::native::actions::{plan_pointer_move, PointerMoveOptions, RawKey};
use crate::native::interaction::{char_to_key_info, key_text, named_key_info, unshifted_char};
use crate::native::pointer::MouseButton;

/// Target of a pointer action: a shared element id or a viewport position.
#[derive(Clone, Debug)]
pub(crate) enum Origin {
    Element(String),
    Viewport { x: f64, y: f64 },
}

/// Build typing actions, including Shift for shifted US-layout characters.
/// Reuse the keyboard source and release only a Shift this typing introduced.
pub(crate) fn key_text_actions(text: &str, held_modifiers: i32) -> Value {
    let mut actions = Vec::new();
    for ch in text.chars() {
        let (key_name, _, _) = char_to_key_info(ch);
        let value = key_value(&key_name);
        let shifted = unshifted_char(ch).is_some() && held_modifiers & 8 == 0;
        if shifted {
            actions.push(json!({ "type": "keyDown", "value": "\u{E008}" }));
        }
        actions.push(json!({ "type": "keyDown", "value": value }));
        actions.push(json!({ "type": "keyUp", "value": value }));
        if shifted {
            actions.push(json!({ "type": "keyUp", "value": "\u{E008}" }));
        }
    }
    key_source(actions)
}

/// Applies the shared keyboard source's modifier transitions in a completed chain.
pub(super) fn key_modifiers_after(actions: &Value, mut held: i32) -> i32 {
    for source in actions.as_array().into_iter().flatten() {
        if source["type"] != "key" || source["id"] != "key" {
            continue;
        }
        for action in source["actions"].as_array().into_iter().flatten() {
            let bit = match action["value"].as_str() {
                Some("\u{E008}" | "\u{E050}") => 8,
                Some("\u{E009}" | "\u{E051}") => 2,
                Some("\u{E00A}" | "\u{E052}") => 1,
                Some("\u{E03D}" | "\u{E053}") => 4,
                _ => continue,
            };
            match action["type"].as_str() {
                Some("keyDown") => held |= bit,
                Some("keyUp") => held &= !bit,
                _ => {}
            }
        }
    }
    held
}

/// Build the BiDi actions for a named key or modifier chord.
pub(crate) fn key_chord_actions(chord: &str) -> Value {
    let (key, modifiers) = split_chord(chord);
    let (key_name, _, _) = named_key_info(&key);
    let value = key_value(&key_name);

    let mut actions = modifier_steps("keyDown", &modifiers);
    actions.push(json!({ "type": "keyDown", "value": value }));
    actions.push(json!({ "type": "keyUp", "value": value }));
    actions.extend(modifier_steps("keyUp", &modifiers));
    key_source(actions)
}

/// Resolves the key a raw key event dispatches: the logical key, else the
/// physical code, else the text.
pub(crate) fn key_from_raw(raw: &RawKey<'_>) -> Result<String, String> {
    match raw
        .key
        .filter(|key| !key.is_empty() && *key != "Unidentified")
    {
        Some(key) => Ok(key.to_string()),
        None => match raw.code {
            Some(code) => code_key_name(code)
                .ok_or_else(|| format!("Raw key code {code} is not supported on Firefox")),
            None => Ok(raw.text.unwrap_or_default().to_string()),
        },
    }
}

/// Names the modifiers a CDP bitmask holds.
pub(crate) fn modifier_names(mask: i32) -> Vec<&'static str> {
    [(1, "Alt"), (2, "Control"), (4, "Meta"), (8, "Shift")]
        .into_iter()
        .filter_map(|(bit, name)| (mask & bit != 0).then_some(name))
        .collect()
}

/// Build the BiDi actions that press or release `modifiers` in place.
pub(crate) fn modifier_actions(event_type: &str, modifiers: &[&str]) -> Value {
    key_source(modifier_steps(event_type, modifiers))
}

/// Build the BiDi actions for one key event (`keyDown` or `keyUp`) of `key`.
pub(crate) fn key_event_actions(event_type: &str, key: &str) -> Value {
    let (key_name, _, _) = named_key_info(key);
    let action_type = match event_type {
        "keyUp" => "keyUp",
        _ => "keyDown",
    };
    key_source(vec![
        json!({ "type": action_type, "value": key_value(&key_name) }),
    ])
}

/// Build the BiDi actions for a click, repeating the pair for the click count.
pub(crate) fn pointer_click(origin: &Origin, button: MouseButton, click_count: u32) -> Value {
    let button = bidi_button(button);
    let mut actions = vec![pointer_move(origin)];
    for _ in 0..click_count.max(1) {
        actions.push(json!({ "type": "pointerDown", "button": button }));
        actions.push(json!({ "type": "pointerUp", "button": button }));
    }
    pointer_source("mouse", actions)
}

/// Build the BiDi actions for moving the pointer over `origin`.
pub(crate) fn pointer_hover(origin: &Origin) -> Value {
    pointer_source("mouse", vec![pointer_move(origin)])
}

/// Build the BiDi actions for a mouse button press at the current position.
pub(crate) fn pointer_press(button: &str) -> Value {
    pointer_source(
        "mouse",
        vec![json!({ "type": "pointerDown", "button": mouse_button(button) })],
    )
}

/// Build the BiDi actions for a mouse button release at the current position.
pub(crate) fn pointer_release(button: &str) -> Value {
    pointer_source(
        "mouse",
        vec![json!({ "type": "pointerUp", "button": mouse_button(button) })],
    )
}

/// Builds the BiDi actions for a planned pointer path from `start` toward `target`.
pub(crate) fn pointer_mousemove(
    start: (f64, f64),
    target: (f64, f64),
    options: &PointerMoveOptions,
) -> Value {
    let actions = plan_pointer_move(start, target, options)
        .into_iter()
        .map(|(x, y, duration)| {
            json!({
                "type": "pointerMove",
                "x": x,
                "y": y,
                "origin": "viewport",
                "duration": duration,
            })
        })
        .collect();
    pointer_source("mouse", actions)
}

/// Build the BiDi actions for pressing a mouse button on `origin`.
pub(crate) fn pointer_down(origin: &Origin, button: &str) -> Value {
    pointer_source(
        "mouse",
        vec![
            pointer_move(origin),
            json!({ "type": "pointerDown", "button": mouse_button(button) }),
        ],
    )
}

/// Build the BiDi actions for releasing a mouse button on `origin`.
pub(crate) fn pointer_up(origin: &Origin, button: &str) -> Value {
    pointer_source(
        "mouse",
        vec![
            pointer_move(origin),
            json!({ "type": "pointerUp", "button": mouse_button(button) }),
        ],
    )
}

/// Build the BiDi actions that move to `origin` and leave exactly the buttons in
/// `wanted` pressed, given `held` before the event.
pub(crate) fn pointer_move_buttons(origin: &Origin, held: i32, wanted: i32) -> Value {
    let changed = |mask: i32| (0..5u8).filter(move |button| mask & mouse_button_mask(*button) != 0);
    let mut actions = vec![pointer_move(origin)];
    actions.extend(
        changed(held & !wanted).map(|button| json!({ "type": "pointerUp", "button": button })),
    );
    actions.extend(
        changed(wanted & !held).map(|button| json!({ "type": "pointerDown", "button": button })),
    );
    pointer_source("mouse", actions)
}

/// Build the BiDi actions for a wheel scroll at `origin`, rounding the
/// position and deltas because Firefox accepts only integers for wheel scroll.
pub(crate) fn pointer_wheel(origin: &Origin, delta_x: f64, delta_y: f64) -> Value {
    let (x, y, origin) = origin_json(origin);
    json!([{
        "type": "wheel",
        "id": "wheel",
        "actions": [{
            "type": "scroll",
            "x": x.round() as i64,
            "y": y.round() as i64,
            "deltaX": delta_x.round() as i64,
            "deltaY": delta_y.round() as i64,
            "origin": origin,
        }],
    }])
}

/// Build the BiDi actions for a touch tap.
pub(crate) fn touch_tap(origin: &Origin) -> Value {
    pointer_source(
        "touch",
        vec![
            pointer_move(origin),
            json!({ "type": "pointerDown", "button": 0 }),
            json!({ "type": "pointerUp", "button": 0 }),
        ],
    )
}

/// Build the BiDi actions for a touch swipe with intermediate moves toward `to`.
pub(crate) fn touch_swipe_path(from: &Origin, to: &Origin, steps: u32) -> Value {
    let (fx, fy, _) = origin_json(from);
    let (tx, ty, _) = origin_json(to);
    let steps = steps.max(1);
    let mut actions = vec![
        pointer_move(from),
        json!({ "type": "pointerDown", "button": 0 }),
    ];
    for i in 1..=steps {
        let t = f64::from(i) / f64::from(steps);
        actions.push(json!({
            "type": "pointerMove",
            "x": fx + (tx - fx) * t,
            "y": fy + (ty - fy) * t,
            "origin": "viewport",
        }));
    }
    actions.push(json!({ "type": "pointerUp", "button": 0 }));
    pointer_source("touch", actions)
}

/// Build the BiDi actions for one raw touch event, given how many fingers are already down. A
/// finger the event no longer reports is released, so none stays pressed after it was let go.
pub(crate) fn touch_event(event_type: &str, pressed: usize, points: &[(f64, f64)]) -> Value {
    let ending = matches!(event_type, "touchEnd" | "touchCancel");
    let count = if ending {
        pressed
    } else {
        points.len().max(pressed)
    };
    let sources: Vec<Value> = (0..count)
        .map(|index| {
            let mut actions = Vec::new();
            match (ending, points.get(index)) {
                (true, _) => actions.push(json!({ "type": "pointerUp", "button": 0 })),
                (false, Some((x, y))) => {
                    actions.push(
                        json!({ "type": "pointerMove", "x": x, "y": y, "origin": "viewport" }),
                    );
                    if index >= pressed {
                        actions.push(json!({ "type": "pointerDown", "button": 0 }));
                    }
                }
                (false, None) => actions.push(json!({ "type": "pointerUp", "button": 0 })),
            }
            json!({
                "type": "pointer",
                "id": format!("finger{index}"),
                "parameters": { "pointerType": "touch" },
                "actions": actions,
            })
        })
        .collect();
    Value::Array(sources)
}

fn key_source(actions: Vec<Value>) -> Value {
    json!([{ "type": "key", "id": "key", "actions": actions }])
}

fn pointer_source(pointer_type: &str, actions: Vec<Value>) -> Value {
    json!([{
        "type": "pointer",
        "id": pointer_type,
        "parameters": { "pointerType": pointer_type },
        "actions": actions,
    }])
}

fn pointer_move(origin: &Origin) -> Value {
    let (x, y, origin) = origin_json(origin);
    json!({ "type": "pointerMove", "x": x, "y": y, "origin": origin })
}

fn origin_json(origin: &Origin) -> (f64, f64, Value) {
    match origin {
        Origin::Element(id) => (
            0.0,
            0.0,
            json!({ "type": "element", "element": { "sharedId": id } }),
        ),
        Origin::Viewport { x, y } => (*x, *y, json!("viewport")),
    }
}

pub(crate) fn mouse_button_mask(button: u8) -> i32 {
    match button {
        0 => 1,
        1 => 4,
        2 => 2,
        3 => 8,
        4 => 16,
        _ => 0,
    }
}

pub(crate) fn mouse_button_name(button: u8) -> &'static str {
    match button {
        0 => "left",
        1 => "middle",
        2 => "right",
        3 => "back",
        4 => "forward",
        _ => "left",
    }
}

fn bidi_button(button: MouseButton) -> u8 {
    match button {
        MouseButton::Left => 0,
        MouseButton::Middle => 1,
        MouseButton::Right => 2,
        MouseButton::Back => 3,
        MouseButton::Forward => 4,
    }
}

fn mouse_button(button: &str) -> u8 {
    MouseButton::parse(button).map_or(0, bidi_button)
}

fn key_value(key_name: &str) -> String {
    match key_name.to_ascii_lowercase().as_str() {
        "shift" => return "\u{E008}".to_string(),
        "control" => return "\u{E009}".to_string(),
        "alt" => return "\u{E00A}".to_string(),
        "meta" => return "\u{E03D}".to_string(),
        _ => {}
    }
    match key_name {
        "Enter" => "\u{E007}".to_string(),
        "Tab" => "\u{E004}".to_string(),
        "Backspace" => "\u{E003}".to_string(),
        "Escape" => "\u{E00C}".to_string(),
        "Delete" => "\u{E017}".to_string(),
        "ArrowUp" => "\u{E013}".to_string(),
        "ArrowDown" => "\u{E015}".to_string(),
        "ArrowLeft" => "\u{E012}".to_string(),
        "ArrowRight" => "\u{E014}".to_string(),
        "Home" => "\u{E011}".to_string(),
        "End" => "\u{E010}".to_string(),
        "PageUp" => "\u{E00E}".to_string(),
        "PageDown" => "\u{E00F}".to_string(),
        "Pause" => "\u{E00B}".to_string(),
        "Insert" => "\u{E016}".to_string(),
        _ => match key_name
            .strip_prefix('F')
            .and_then(|n| n.parse::<u32>().ok())
        {
            Some(n @ 1..=12) => char::from_u32(0xE030 + n).unwrap().to_string(),
            _ => key_text(key_name).unwrap_or_else(|| key_name.to_string()),
        },
    }
}

fn modifier_value(modifier: &str) -> String {
    match modifier {
        "Control" => "\u{E009}".to_string(),
        "Shift" => "\u{E008}".to_string(),
        "Alt" => "\u{E00A}".to_string(),
        "Meta" => "\u{E03D}".to_string(),
        _ => modifier.to_string(),
    }
}

fn modifier_steps(event_type: &str, modifiers: &[&str]) -> Vec<Value> {
    let release = event_type == "keyUp";
    let event_type = if release { "keyUp" } else { "keyDown" };
    let ordered: Vec<&str> = if release {
        modifiers.iter().rev().copied().collect()
    } else {
        modifiers.to_vec()
    };
    ordered
        .into_iter()
        .map(|modifier| json!({ "type": event_type, "value": modifier_value(modifier) }))
        .collect()
}

/// Maps a DOM `KeyboardEvent.code` to the key BiDi can dispatch, if any.
fn code_key_name(code: &str) -> Option<String> {
    if let Some(letter) = code.strip_prefix("Key") {
        if letter.len() == 1 && letter.bytes().all(|byte| byte.is_ascii_alphabetic()) {
            return Some(letter.to_ascii_lowercase());
        }
    }
    for prefix in ["Digit", "Numpad"] {
        if let Some(digit) = code.strip_prefix(prefix) {
            if digit.len() == 1 && digit.bytes().all(|byte| byte.is_ascii_digit()) {
                return Some(digit.to_string());
            }
        }
    }
    if code
        .strip_prefix('F')
        .and_then(|number| number.parse::<u8>().ok())
        .is_some_and(|number| (1..=12).contains(&number))
    {
        return Some(code.to_string());
    }
    let name = match code {
        "Space" => " ",
        "Enter" | "NumpadEnter" => "Enter",
        "Tab" => "Tab",
        "Backspace" => "Backspace",
        "Escape" => "Escape",
        "Delete" => "Delete",
        "Insert" => "Insert",
        "Home" => "Home",
        "End" => "End",
        "PageUp" => "PageUp",
        "PageDown" => "PageDown",
        "ArrowUp" => "ArrowUp",
        "ArrowDown" => "ArrowDown",
        "ArrowLeft" => "ArrowLeft",
        "ArrowRight" => "ArrowRight",
        "ShiftLeft" | "ShiftRight" => "Shift",
        "ControlLeft" | "ControlRight" => "Control",
        "AltLeft" | "AltRight" => "Alt",
        "MetaLeft" | "MetaRight" => "Meta",
        "Semicolon" => ";",
        "Equal" | "NumpadAdd" => "=",
        "Comma" => ",",
        "Minus" | "NumpadSubtract" => "-",
        "Period" | "NumpadDecimal" => ".",
        "Slash" | "NumpadDivide" => "/",
        "Backquote" => "`",
        "BracketLeft" => "[",
        "Backslash" => "\\",
        "BracketRight" => "]",
        "Quote" => "'",
        _ => return None,
    };
    Some(name.to_string())
}

fn split_chord(chord: &str) -> (String, Vec<&'static str>) {
    let parts: Vec<&str> = chord.split('+').collect();
    if parts.len() < 2 {
        return (chord.to_string(), Vec::new());
    }

    let mut modifiers = Vec::new();
    let mut keys = Vec::new();
    for part in parts {
        match part.to_ascii_lowercase().as_str() {
            "alt" => modifiers.push("Alt"),
            "control" | "ctrl" => modifiers.push("Control"),
            "meta" | "cmd" | "command" => modifiers.push("Meta"),
            "shift" => modifiers.push("Shift"),
            _ => keys.push(part),
        }
    }

    if modifiers.is_empty() {
        return (chord.to_string(), modifiers);
    }

    let key = if keys.is_empty() {
        chord.to_string()
    } else {
        keys.join("+")
    };
    (key, modifiers)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn steps(value: &Value) -> &[Value] {
        value[0]["actions"].as_array().unwrap()
    }

    fn options(
        mode: &str,
        seed: u64,
        duration_ms: u64,
        steps: Option<usize>,
    ) -> PointerMoveOptions {
        PointerMoveOptions {
            mode: mode.into(),
            seed,
            duration_ms,
            steps,
        }
    }

    #[test]
    fn mouse_path_preserves_timing_seed_and_endpoint() {
        let path = pointer_mousemove(
            (10.0, 20.0),
            (130.0, 20.0),
            &options("human", 42, 101, Some(4)),
        );
        let moves = steps(&path);
        assert_eq!(moves.len(), 4);
        assert_eq!(
            moves
                .iter()
                .map(|action| action["duration"].as_u64().unwrap())
                .sum::<u64>(),
            101
        );
        assert_ne!(moves[1]["y"], json!(20.0));
        assert_eq!(moves.last().unwrap()["x"], json!(130.0));
        assert_eq!(moves.last().unwrap()["y"], json!(20.0));
        assert_eq!(
            path,
            pointer_mousemove(
                (10.0, 20.0),
                (130.0, 20.0),
                &options("human", 42, 101, Some(4))
            )
        );
        assert_ne!(
            path,
            pointer_mousemove(
                (10.0, 20.0),
                (130.0, 20.0),
                &options("human", 43, 101, Some(4))
            )
        );
        let straight = pointer_mousemove(
            (10.0, 20.0),
            (130.0, 20.0),
            &options("instant", 42, 0, Some(2)),
        );
        assert_eq!(steps(&straight)[0]["x"], json!(70.0));
        assert_eq!(steps(&straight)[0]["y"], json!(20.0));
        assert_eq!(steps(&straight)[0]["duration"], 0);
    }

    #[test]
    fn mouse_path_clamps_steps_and_handles_stationary_and_long_moves() {
        let stationary =
            pointer_mousemove((10.0, 20.0), (10.0, 20.0), &options("human", 0, 0, Some(0)));
        assert_eq!(steps(&stationary).len(), 1);
        assert_eq!(steps(&stationary)[0]["duration"], 100);
        assert_eq!(steps(&stationary)[0]["x"], json!(10.0));
        assert_eq!(steps(&stationary)[0]["y"], json!(20.0));
        let long = pointer_mousemove(
            (0.0, 0.0),
            (100.0, 100.0),
            &options("instant", 0, u64::MAX, Some(usize::MAX)),
        );
        assert_eq!(steps(&long).len(), 240);
        assert_eq!(
            steps(&long)
                .iter()
                .map(|action| u128::from(action["duration"].as_u64().unwrap()))
                .sum::<u128>(),
            u128::from(u64::MAX)
        );
    }

    #[test]
    fn text_actions_pair_key_down_and_up_per_character() {
        let actions = key_text_actions("ab", 0);

        assert_eq!(
            steps(&actions),
            &[
                json!({"type": "keyDown", "value": "a"}),
                json!({"type": "keyUp", "value": "a"}),
                json!({"type": "keyDown", "value": "b"}),
                json!({"type": "keyUp", "value": "b"}),
            ]
        );
    }

    #[test]
    fn typing_adds_only_the_shift_it_needs() {
        let actions = key_text_actions("A@", 0);
        assert_eq!(actions[0]["id"], "key");
        assert_eq!(
            steps(&actions),
            &[
                json!({"type": "keyDown", "value": "\u{E008}"}),
                json!({"type": "keyDown", "value": "A"}),
                json!({"type": "keyUp", "value": "A"}),
                json!({"type": "keyUp", "value": "\u{E008}"}),
                json!({"type": "keyDown", "value": "\u{E008}"}),
                json!({"type": "keyDown", "value": "@"}),
                json!({"type": "keyUp", "value": "@"}),
                json!({"type": "keyUp", "value": "\u{E008}"}),
            ]
        );
        assert_eq!(
            steps(&key_text_actions("A", 8)),
            &[
                json!({"type": "keyDown", "value": "A"}),
                json!({"type": "keyUp", "value": "A"}),
            ]
        );
    }

    #[test]
    fn modifier_tracking_normalizes_webdriver_values_and_ignores_other_sources() {
        for (left, right, bit) in [
            ("\u{E008}", "\u{E050}", 8),
            ("\u{E009}", "\u{E051}", 2),
            ("\u{E00A}", "\u{E052}", 1),
            ("\u{E03D}", "\u{E053}", 4),
        ] {
            let down = key_source(vec![json!({"type": "keyDown", "value": right})]);
            assert_eq!(key_modifiers_after(&down, 0), bit);
            let up = key_source(vec![json!({"type": "keyUp", "value": left})]);
            assert_eq!(key_modifiers_after(&up, 15), 15 & !bit);
        }
        let actions = json!([
            {"type": "key", "id": "dashboard-key", "actions": [
                {"type": "keyUp", "value": "\u{E008}"}
            ]},
            {"type": "pointer", "id": "key", "actions": [
                {"type": "keyUp", "value": "\u{E008}"}
            ]}
        ]);
        assert_eq!(key_modifiers_after(&actions, 8), 8);
        assert_eq!(key_modifiers_after(&key_text_actions("A@", 0), 0), 0);
        assert_eq!(key_modifiers_after(&key_text_actions("A@", 8), 8), 8);
    }

    #[test]
    fn named_keys_use_webdriver_code_points() {
        for (name, code) in [
            ("Enter", "\u{E007}"),
            ("Tab", "\u{E004}"),
            ("ArrowLeft", "\u{E012}"),
            ("Escape", "\u{E00C}"),
            ("Backspace", "\u{E003}"),
            ("Insert", "\u{E016}"),
            ("F1", "\u{E031}"),
            ("F12", "\u{E03C}"),
        ] {
            let actions = key_chord_actions(name);
            let steps = steps(&actions);

            assert_eq!(steps[0]["value"], code, "{name} keyDown value");
            assert_eq!(steps[1]["value"], code, "{name} keyUp value");
        }
    }

    #[test]
    fn control_chord_presses_and_releases_modifier_around_key() {
        let actions = key_chord_actions("Control+a");

        assert_eq!(
            steps(&actions),
            &[
                json!({"type": "keyDown", "value": "\u{E009}"}),
                json!({"type": "keyDown", "value": "a"}),
                json!({"type": "keyUp", "value": "a"}),
                json!({"type": "keyUp", "value": "\u{E009}"}),
            ]
        );
    }

    #[test]
    fn click_with_click_count_two_emits_two_down_up_pairs() {
        let origin = Origin::Viewport { x: 10.0, y: 20.0 };
        let actions = pointer_click(&origin, MouseButton::Left, 2);
        let steps = steps(&actions);
        let downs = steps.iter().filter(|s| s["type"] == "pointerDown").count();
        let ups = steps.iter().filter(|s| s["type"] == "pointerUp").count();

        assert_eq!((downs, ups), (2, 2));
    }

    #[test]
    fn single_key_event_uses_webdriver_code_points_and_the_requested_direction() {
        let down = key_event_actions("keyDown", "Enter");
        assert_eq!(
            steps(&down),
            &[json!({"type": "keyDown", "value": "\u{E007}"})]
        );

        let up = key_event_actions("keyUp", "Tab");
        assert_eq!(steps(&up), &[json!({"type": "keyUp", "value": "\u{E004}"})]);

        let printable = key_event_actions("keyDown", "a");
        assert_eq!(
            steps(&printable),
            &[json!({"type": "keyDown", "value": "a"})]
        );

        let modifier = key_event_actions("keyDown", "Shift");
        assert_eq!(
            steps(&modifier),
            &[json!({"type": "keyDown", "value": "\u{E008}"})]
        );
    }

    #[test]
    fn touch_tap_uses_touch_pointer_type() {
        let origin = Origin::Element("node-1".to_string());
        let actions = touch_tap(&origin);

        assert_eq!(actions[0]["parameters"]["pointerType"], "touch");
        assert_eq!(actions[0]["actions"][1]["type"], "pointerDown");
    }

    #[test]
    fn a_finger_dropped_from_a_move_is_released_and_can_press_again() {
        let started = touch_event("touchStart", 0, &[(1.0, 2.0), (3.0, 4.0)]);
        let moved = touch_event("touchMove", 2, &[(5.0, 6.0)]);
        let restarted = touch_event("touchStart", 1, &[(7.0, 8.0), (9.0, 10.0)]);

        assert_eq!(started[1]["id"], "finger1");
        assert_eq!(moved.as_array().unwrap().len(), 2);
        assert_eq!(
            moved[1]["actions"],
            json!([{"type": "pointerUp", "button": 0}])
        );
        assert_eq!(
            restarted[1]["actions"],
            json!([
                {"type": "pointerMove", "x": 9.0, "y": 10.0, "origin": "viewport"},
                {"type": "pointerDown", "button": 0},
            ])
        );
    }
}
