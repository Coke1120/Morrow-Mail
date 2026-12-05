use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::{js_string, paths::Platform, round, trim};

const MIN_WIDTH: f64 = 640.0;
const MIN_HEIGHT: f64 = 480.0;

#[derive(Debug, Default, Serialize)]
pub struct SavedBounds {
    pub x: Option<f64>,
    pub y: Option<f64>,
    pub width: Option<f64>,
    pub height: Option<f64>,
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ShellState {
    #[serde(flatten)]
    pub bounds: SavedBounds,
    pub maximized: bool,
    pub fullscreen: bool,
    pub zoom_level: f64,
}

fn text_number(text: &str) -> f64 {
    let text = trim(text);
    if text.is_empty() {
        return 0.0;
    }
    let Some((radix, digits)) =
        [("0x", 16), ("0o", 8), ("0b", 2)]
            .into_iter()
            .find_map(|(prefix, radix)| {
                text.get(..2)
                    .filter(|head| head.eq_ignore_ascii_case(prefix))
                    .map(|_| (radix, &text[2..]))
            })
    else {
        return text.parse().unwrap_or(f64::NAN);
    };
    if digits.is_empty() {
        return f64::NAN;
    }
    digits
        .chars()
        .try_fold(0.0, |acc, digit| {
            Some(acc * f64::from(radix) + f64::from(digit.to_digit(radix)?))
        })
        .unwrap_or(f64::NAN)
}

pub(crate) fn number(value: &Value) -> f64 {
    match value {
        Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
        Value::Null => 0.0,
        Value::Bool(on) => f64::from(*on),
        Value::String(text) => text_number(text),
        Value::Array(_) => text_number(&js_string(value)),
        Value::Object(_) => f64::NAN,
    }
}

fn dimension(value: &Value, min: f64, max: f64) -> Option<f64> {
    let n = round(number(value));
    (min..=max).contains(&n).then_some(n)
}

fn coordinate(value: &Value) -> Option<f64> {
    (value.is_number() || value.as_str().is_some_and(|s| !trim(s).is_empty()))
        .then(|| dimension(value, -100000.0, 100000.0))
        .flatten()
}

pub fn sanitize(saved: &Value) -> ShellState {
    let zoom = number(&saved["zoomLevel"]);
    ShellState {
        bounds: SavedBounds {
            x: coordinate(&saved["x"]),
            y: coordinate(&saved["y"]),
            width: dimension(&saved["width"], MIN_WIDTH, 16000.0),
            height: dimension(&saved["height"], MIN_HEIGHT, 16000.0),
        },
        maximized: saved["maximized"] == true,
        fullscreen: saved["fullscreen"] == true,
        zoom_level: if zoom.is_finite() {
            (round(zoom * 100.0) / 100.0).clamp(-8.0, 9.0)
        } else {
            0.0
        },
    }
}

pub fn read_shell(contents: Option<&str>) -> ShellState {
    sanitize(
        &contents
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or(Value::Null),
    )
}

pub fn read_reader(contents: Option<&str>) -> SavedBounds {
    read_shell(contents).bounds
}

pub fn update_shell(current: ShellState, patch: &Value) -> ShellState {
    sanitize(&merged(json!(current), patch))
}

pub fn update_reader(current: SavedBounds, patch: &Value) -> SavedBounds {
    sanitize(&merged(json!(current), patch)).bounds
}

fn merged(mut current: Value, patch: &Value) -> Value {
    if let Some(patch) = patch.as_object() {
        for (key, value) in patch {
            if let Some(field) = current.get_mut(key) {
                *field = value.clone();
            }
        }
    }
    current
}

#[derive(Debug, Deserialize)]
pub struct Size {
    pub width: f64,
    pub height: f64,
}

#[derive(Debug, Serialize)]
pub struct Frame {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub x: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub y: Option<f64>,
    pub width: f64,
    pub height: f64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Placement {
    pub bounds: Frame,
    pub maximized: bool,
    pub fullscreen: bool,
    pub zoom_level: f64,
}

struct Area {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    right: f64,
    bottom: f64,
}

fn edge(origin: &Value, extent: &Value) -> f64 {
    if [origin, extent]
        .iter()
        .any(|v| v.is_string() || v.is_array())
    {
        text_number(&format!("{}{}", js_string(origin), js_string(extent)))
    } else {
        number(origin) + number(extent)
    }
}

impl Area {
    fn from_display(display: &Value) -> Option<Self> {
        let area = &display["workArea"];
        coordinate(&area["x"])?;
        coordinate(&area["y"])?;
        dimension(&area["width"], 1.0, 100000.0)?;
        dimension(&area["height"], 1.0, 100000.0)?;
        Some(Self {
            x: number(&area["x"]),
            y: number(&area["y"]),
            width: number(&area["width"]),
            height: number(&area["height"]),
            right: edge(&area["x"], &area["width"]),
            bottom: edge(&area["y"], &area["height"]),
        })
    }

    fn contains(&self, x: f64, y: f64) -> bool {
        x >= self.x && x < self.right && y >= self.y && y < self.bottom
    }
}

pub fn place(saved: &Value, displays: &Value, fallback: Option<Size>) -> Placement {
    let state = sanitize(saved);
    let size = fallback.unwrap_or(Size {
        width: 1200.0,
        height: 800.0,
    });
    let width = state.bounds.width.unwrap_or(if size.width != 0.0 {
        size.width
    } else {
        1200.0
    });
    let height = state.bounds.height.unwrap_or(if size.height != 0.0 {
        size.height
    } else {
        800.0
    });
    let mut bounds = Frame {
        x: None,
        y: None,
        width,
        height,
    };
    let areas: Vec<_> = displays
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Area::from_display)
        .collect();
    let origin = state.bounds.x.zip(state.bounds.y).and_then(|(x, y)| {
        areas
            .iter()
            .find(|area| area.contains(x, y) && area.contains(x + 47.0, y + 47.0))
            .map(|area| (x, y, area))
    });
    if let Some((x, y, area)) = origin {
        if areas
            .iter()
            .any(|area| area.contains(x + width - 1.0, y + height - 1.0))
        {
            bounds.x = Some(x);
            bounds.y = Some(y);
        } else {
            bounds.width = width.min(area.width);
            bounds.height = height.min(area.height);
            bounds.x = Some(x.min(area.right - bounds.width));
            bounds.y = Some(y.min(area.bottom - bounds.height));
        }
    } else if let [area] = areas.as_slice() {
        bounds.width = width.min(area.width);
        bounds.height = height.min(area.height);
    }
    Placement {
        bounds,
        maximized: state.maximized,
        fullscreen: state.fullscreen,
        zoom_level: state.zoom_level,
    }
}

pub fn shell_minimum_size(bounds: &Frame, platform: Platform) -> Value {
    if platform == Platform::Win32 {
        json!({ "minWidth": MIN_WIDTH.min(bounds.width), "minHeight": MIN_HEIGHT.min(bounds.height) })
    } else {
        json!({})
    }
}
