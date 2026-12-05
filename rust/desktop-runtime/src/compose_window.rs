use serde::Serialize;
use serde_json::{json, Value};

use crate::{reader_window::ReaderRect, slice_utf16, trim, windows::number};

pub const CHANNELS: [&str; 5] = [
    "compose:open",
    "compose:pullSeed",
    "compose:allowClose",
    "compose:setTitle",
    "compose:translateSelection",
];
pub const MAX_SEED_CHARS: usize = 8_000_000;

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ComposeBounds {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub x: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub y: Option<f64>,
    pub width: f64,
    pub height: f64,
    pub min_width: f64,
    pub min_height: f64,
}

pub fn compose_window_title(seed: &Value) -> String {
    let raw = seed
        .get("title")
        .and_then(Value::as_str)
        .map(trim)
        .unwrap_or_default();
    let title = slice_utf16(if raw.is_empty() { "New message" } else { raw }, 180);
    format!("{title} — Morrow Mail")
}

pub fn sanitize_compose_seed(seed: &Value) -> Result<Value, &'static str> {
    if seed.is_null() {
        return Ok(json!({}));
    }
    if !seed.is_object() {
        return Err("Compose could not be opened.");
    }
    let text = serde_json::to_string(seed)
        .map_err(|_| "That message could not be opened in a compose window.")?;
    if text.encode_utf16().count() > MAX_SEED_CHARS {
        return Err("That message is too large to open in a compose window.");
    }
    serde_json::from_str(&text).map_err(|_| "That message could not be opened in a compose window.")
}

pub fn compose_window_bounds(
    parent_bounds: Option<&Value>,
    index: f64,
    work_area: Option<&ReaderRect>,
) -> ComposeBounds {
    let safe_index = if index.is_finite() {
        index.max(0.0)
    } else {
        0.0
    };
    let shift = (safe_index % 6.0) * 28.0;
    let mut bounds = ComposeBounds {
        x: None,
        y: None,
        width: 1200.0,
        height: 900.0,
        min_width: 720.0,
        min_height: 560.0,
    };
    if let Some(parent) = parent_bounds.and_then(Value::as_object) {
        let px = parent.get("x").map(number).unwrap_or(f64::NAN);
        let py = parent.get("y").map(number).unwrap_or(f64::NAN);
        if px.is_finite() && py.is_finite() {
            bounds.x = Some(crate::round(px + 48.0 + shift));
            bounds.y = Some(crate::round(py + 48.0 + shift));
        }
    }
    if let Some(area) = work_area {
        if [area.x, area.y, area.width, area.height]
            .into_iter()
            .all(f64::is_finite)
            && area.width > 0.0
            && area.height > 0.0
        {
            let inset = 16.0_f64.min(((area.width.min(area.height) - 1.0) / 2.0).floor());
            let left = crate::round(area.x + inset);
            let top = crate::round(area.y + inset);
            let width = 1.0_f64.max((area.width - inset * 2.0).floor());
            let height = 1.0_f64.max((area.height - inset * 2.0).floor());
            bounds.width = bounds.width.min(width);
            bounds.height = bounds.height.min(height);
            bounds.min_width = bounds.min_width.min(bounds.width);
            bounds.min_height = bounds.min_height.min(bounds.height);
            let target_x = bounds
                .x
                .unwrap_or_else(|| left + ((width - bounds.width) / 2.0).floor());
            let target_y = bounds
                .y
                .unwrap_or_else(|| top + ((height - bounds.height) / 2.0).floor());
            bounds.x = Some(left.max((left + width - bounds.width).min(target_x)));
            bounds.y = Some(top.max((top + height - bounds.height).min(target_y)));
        }
    }
    bounds
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ComposeCloseState {
    pub allow_close: bool,
    pub close_requested: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComposeCloseDecision {
    Allow,
    WaitLoading,
    RequestClose,
}

impl ComposeCloseState {
    pub fn on_close(&mut self, is_loading: bool) -> ComposeCloseDecision {
        if self.allow_close {
            return ComposeCloseDecision::Allow;
        }
        self.close_requested = true;
        if is_loading {
            ComposeCloseDecision::WaitLoading
        } else {
            ComposeCloseDecision::RequestClose
        }
    }

    pub fn on_did_finish_load(&self) -> bool {
        self.close_requested && !self.allow_close
    }

    pub fn allow(&mut self) {
        self.allow_close = true;
    }
}
