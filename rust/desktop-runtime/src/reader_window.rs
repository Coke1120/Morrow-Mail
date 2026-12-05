use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::{
    slice_utf16, trim,
    windows::{self, number, Size},
};

pub const CHANNELS: [&str; 3] = ["reader:open", "reader:pullSeed", "reader:arrangePair"];
pub const OPEN_FAILED: &str = "That message could not be opened.";
pub const LINK_UNAVAILABLE: &str = "That local message link is unavailable.";
pub const ARRANGE_FAILED: &str = "Could not place the reader windows side by side.";
pub const READER_WIDTH: f64 = 960.0;
pub const READER_HEIGHT: f64 = 760.0;
pub const READER_MIN_WIDTH: f64 = 640.0;
pub const READER_MIN_HEIGHT: f64 = 480.0;
pub const READER_CASCADE: f64 = 28.0;
pub const READER_CASCADE_ORIGIN: f64 = 48.0;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReaderSeed {
    pub account_id: String,
    pub message_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keep_unread: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ReaderRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReaderBoundsDraft {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub x: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub y: Option<f64>,
    pub width: f64,
    pub height: f64,
    pub min_width: f64,
    pub min_height: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin_shift: Option<f64>,
}

pub fn reader_window_title(subject: Option<&str>) -> String {
    let raw = subject.map(trim).unwrap_or_default();
    let title = slice_utf16(if raw.is_empty() { "Message" } else { raw }, 180);
    format!("{title} — Morrow Mail")
}

pub fn clean_token(value: Option<&str>) -> &str {
    let Some(value) = value else {
        return "";
    };
    if value.is_empty()
        || value.encode_utf16().count() > 200
        || value
            .chars()
            .any(|ch| matches!(ch, '\u{0000}'..='\u{001f}' | '\u{007f}'))
    {
        return "";
    }
    value
}

pub fn sanitize_reader_seed(seed: &Value) -> Result<ReaderSeed, &'static str> {
    let Some(obj) = seed.as_object() else {
        return Err(OPEN_FAILED);
    };
    let account_id = clean_token(obj.get("accountId").and_then(Value::as_str));
    let message_id = clean_token(obj.get("messageId").and_then(Value::as_str));
    if account_id.is_empty() || message_id.is_empty() {
        return Err(OPEN_FAILED);
    }
    let keep_unread = obj
        .get("keepUnread")
        .and_then(Value::as_bool)
        .filter(|keep| *keep);
    Ok(ReaderSeed {
        account_id: account_id.to_owned(),
        message_id: message_id.to_owned(),
        keep_unread,
    })
}

pub fn reader_cascade_shift(index: f64) -> f64 {
    let safe = if index.is_finite() {
        index.max(0.0)
    } else {
        0.0
    };
    (safe % 6.0) * READER_CASCADE
}

pub fn reader_window_bounds(
    parent_bounds: Option<&Value>,
    index: f64,
    saved: &Value,
    displays: &Value,
) -> ReaderBoundsDraft {
    let shift = reader_cascade_shift(index);
    let place_input = match saved.as_object() {
        Some(map) => {
            let mut filtered = serde_json::Map::new();
            for key in ["x", "y", "width", "height"] {
                if let Some(val) = map.get(key) {
                    if !val.is_null() && val.as_str() != Some("") {
                        filtered.insert(key.into(), val.clone());
                    }
                }
            }
            Value::Object(filtered)
        }
        None => json!({}),
    };
    let placed = windows::place(
        &place_input,
        displays,
        Some(Size {
            width: READER_WIDTH,
            height: READER_HEIGHT,
        }),
    );
    let mut draft = ReaderBoundsDraft {
        x: None,
        y: None,
        width: placed.bounds.width,
        height: placed.bounds.height,
        min_width: READER_MIN_WIDTH,
        min_height: READER_MIN_HEIGHT,
        origin_shift: None,
    };
    if let (Some(px), Some(py)) = (placed.bounds.x, placed.bounds.y) {
        if px.is_finite() && py.is_finite() {
            draft.x = Some(crate::round(px + shift));
            draft.y = Some(crate::round(py + shift));
            draft.origin_shift = Some(shift);
            return draft;
        }
    }
    if let Some(parent) = parent_bounds.and_then(Value::as_object) {
        let px = parent.get("x").map(number).unwrap_or(f64::NAN);
        let py = parent.get("y").map(number).unwrap_or(f64::NAN);
        if px.is_finite() && py.is_finite() {
            draft.x = Some(crate::round(px + READER_CASCADE_ORIGIN + shift));
            draft.y = Some(crate::round(py + READER_CASCADE_ORIGIN + shift));
            draft.origin_shift = Some(shift);
        }
    }
    draft
}

pub fn canonical_reader_bounds(bounds: &Value, origin_shift: &Value) -> Option<ReaderRect> {
    let obj = bounds.as_object()?;
    let shift_raw = number(origin_shift);
    let applied = if shift_raw.is_finite() {
        crate::round(shift_raw)
    } else {
        0.0
    };
    let x = number(obj.get("x").unwrap_or(&Value::Null));
    let y = number(obj.get("y").unwrap_or(&Value::Null));
    let width = number(obj.get("width").unwrap_or(&Value::Null));
    let height = number(obj.get("height").unwrap_or(&Value::Null));
    if ![x, y, width, height].into_iter().all(f64::is_finite) {
        return None;
    }
    Some(ReaderRect {
        x: crate::round(x - applied),
        y: crate::round(y - applied),
        width: crate::round(width),
        height: crate::round(height),
    })
}

pub fn reader_pair_bounds(
    left: &ReaderRect,
    right: &ReaderRect,
    area: &ReaderRect,
) -> Option<[ReaderRect; 2]> {
    if area.width < 2.0 * READER_MIN_WIDTH || area.height < READER_MIN_HEIGHT {
        return None;
    }
    let preferred_right = right.width.max(READER_MIN_WIDTH);
    let left_limit = (area.width / 2.0).floor().max(area.width - preferred_right);
    let left_width = left.width.max(READER_MIN_WIDTH).min(left_limit);
    let right_width = preferred_right.min(area.width - left_width);
    let left_height = left.height.max(READER_MIN_HEIGHT).min(area.height);
    let right_height = right.height.max(READER_MIN_HEIGHT).min(area.height);
    let x = area.x.max(
        left.x
            .min(right.x)
            .min(area.x + area.width - left_width - right_width),
    );
    let y = area.y.max(
        left.y
            .min(right.y)
            .min(area.y + area.height - left_height.max(right_height)),
    );
    Some([
        ReaderRect {
            x,
            y,
            width: left_width,
            height: left_height,
        },
        ReaderRect {
            x: x + left_width,
            y,
            width: right_width,
            height: right_height,
        },
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reader_pair_bounds_clamps_and_rejects_narrow_displays() {
        let small = ReaderRect {
            x: 0.0,
            y: 0.0,
            width: 1279.0,
            height: 700.0,
        };
        let r = ReaderRect {
            x: 10.0,
            y: 20.0,
            width: 960.0,
            height: 760.0,
        };
        assert_eq!(reader_pair_bounds(&r, &r, &small), None);

        let area = ReaderRect {
            x: 0.0,
            y: 0.0,
            width: 1400.0,
            height: 800.0,
        };
        let pair = reader_pair_bounds(&r, &r, &area).unwrap();
        assert_eq!(pair[0].x, 0.0);
        assert_eq!(pair[0].width, 700.0);
        assert_eq!(pair[1].x, 700.0);
        assert_eq!(pair[1].width, 700.0);
        assert_eq!(pair[0].height, 760.0);
    }
}
