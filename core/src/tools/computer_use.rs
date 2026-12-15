//! Native Computer Use tools backed by `crate::computer_use`.
//!
//! Split strictly into read-only perception (`Permission::Always`: list
//! windows, background capture via `PrintWindow` returning PNG via
//! `execute_rich`, UI Automation control tree) and mutating GUI actions
//! (`Permission::Ask`: focus, click, clipboard-paste text, hotkey, scroll).
//!
//! Because `acp/bridge.rs` enforces Meridian's own `Approvals` gate for every
//! `Permission::Ask` tool regardless of the ACP adapter's permission mode,
//! hosted sessions (Antigravity / Claude Code / Codex) receive the exact same
//! per-action safety boundary as native turns.

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::computer_use::{self, CoordSpace, MouseButton};
use crate::som_annotator::{self, SomElement, SomOptions, SomRole};

use super::spec::{Effect, ToolSpec};
use super::{MediaOut, Permission, Tool, ToolContext, ToolOutput, description_property};

// ====================================================== computer_list_windows

pub struct ComputerListWindowsTool;

#[async_trait]
impl Tool for ComputerListWindowsTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            effect: Effect::Read,
            loop_handled: false,
            plan_mode: true,
            explore: false,
            reviewer: false,
            parallel: true,
        }
    }

    fn name(&self) -> &str {
        "computer_list_windows"
    }

    fn description(&self) -> &str {
        "List visible desktop windows (hwnd, pid, process_name, title, bounds, DPI, foreground state). \
         Call this first to obtain the exact `hwnd` and `process_name` before capturing, inspecting, or interacting with a window."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "filter": {
                    "type": "string",
                    "description": "Optional case-insensitive substring filter matched against process_name or window title (e.g. `Feishu`, `Lark`, `Chrome`)."
                }
            }
        })
    }

    fn default_permission(&self) -> Permission {
        Permission::Always
    }

    async fn execute(&self, args: Value, _context: &ToolContext) -> Result<String, String> {
        let filter = args.get("filter").and_then(Value::as_str).map(str::to_owned);
        let windows = tokio::task::spawn_blocking(move || computer_use::list_windows(filter.as_deref()))
            .await
            .map_err(|e| format!("computer_list_windows worker failed: {e}"))??;
        serde_json::to_string(&json!({ "windows": windows })).map_err(|e| e.to_string())
    }
}

// =========================================================== computer_capture

pub struct ComputerCaptureTool;

#[async_trait]
impl Tool for ComputerCaptureTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            effect: Effect::Read,
            loop_handled: false,
            plan_mode: true,
            explore: false,
            reviewer: false,
            parallel: true,
        }
    }

    fn name(&self) -> &str {
        "computer_capture"
    }

    fn description(&self) -> &str {
        "Capture a screenshot of a specific window in the background (via PrintWindow, without stealing focus) \
         or the primary screen when `hwnd` is omitted. Returns the PNG image plus exact original vs. scaled dimensions \
         so coordinates map accurately, with optional Set-of-Marks `[ID]` overlays and coordinate grid."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "hwnd": {
                    "type": "integer",
                    "description": "Target window handle from `computer_list_windows`. Omit to capture the full primary screen."
                },
                "max_width": {
                    "type": "integer",
                    "minimum": 320,
                    "maximum": 2560,
                    "description": "Maximum output image width in pixels (default 1280). Scale ratios are returned in metadata."
                },
                "annotate": {
                    "type": "boolean",
                    "description": "Overlay Set-of-Marks `[ID]` bounding boxes from Windows UI Automation when `hwnd` is set (default false)."
                },
                "draw_grid": {
                    "type": "boolean",
                    "description": "Overlay a 200px original-coordinate reference grid on the screenshot (default false)."
                }
            }
        })
    }

    fn default_permission(&self) -> Permission {
        Permission::Always
    }

    async fn execute(&self, args: Value, context: &ToolContext) -> Result<String, String> {
        self.execute_rich(args, context).await.map(|out| out.text)
    }

    async fn execute_rich(&self, args: Value, _context: &ToolContext) -> Result<ToolOutput, String> {
        let hwnd = args.get("hwnd").and_then(Value::as_i64);
        // domain-default: computer_capture tool schema documents max_width=1280px when omitted.
        let max_width = args
            .get("max_width")
            .and_then(Value::as_u64)
            .unwrap_or(1280)
            .clamp(320, 2560) as u32;
        let annotate = args.get("annotate").and_then(Value::as_bool).unwrap_or(false);
        let draw_grid = args.get("draw_grid").and_then(Value::as_bool).unwrap_or(false);

        let captured = tokio::task::spawn_blocking(move || computer_use::capture_window(hwnd, max_width))
            .await
            .map_err(|e| format!("computer_capture worker failed: {e}"))??;

        let ui_nodes = if annotate && let Some(target_hwnd) = hwnd {
            tokio::task::spawn_blocking(move || computer_use::inspect_ui_tree(target_hwnd, 6, 120))
                .await
                .map_err(|e| format!("computer_capture UIA worker failed: {e}"))?
                .unwrap_or_default()
        } else {
            Vec::new()
        };

        let png_bytes = if annotate || draw_grid {
            let som_elements: Vec<SomElement> = ui_nodes
                .iter()
                .filter(|n| !n.is_offscreen && n.width > 0 && n.height > 0)
                .map(|n| {
                    let lower = n.control_type.to_ascii_lowercase();
                    let role = if lower.contains("edit") || lower.contains("text") {
                        SomRole::Editable
                    } else if lower.contains("button")
                        || lower.contains("link")
                        || lower.contains("tab")
                        || lower.contains("menu")
                        || lower.contains("item")
                    {
                        SomRole::Clickable
                    } else if lower.contains("scroll") || lower.contains("list") {
                        SomRole::Scrollable
                    } else {
                        SomRole::Other
                    };
                    SomElement {
                        id: n.index,
                        x: n.x - captured.window_x,
                        y: n.y - captured.window_y,
                        width: n.width,
                        height: n.height,
                        role,
                    }
                })
                .collect();
            som_annotator::annotate_png(
                &captured.png_bytes,
                captured.orig_width,
                captured.orig_height,
                &som_elements,
                SomOptions {
                    draw_elements: annotate,
                    draw_grid,
                    grid_step_px: 200,
                },
            )?
        } else {
            captured.png_bytes
        };

        let scale_x = captured.orig_width as f64 / captured.image_width.max(1) as f64;
        let scale_y = captured.orig_height as f64 / captured.image_height.max(1) as f64;
        let mut meta = json!({
            "hwnd": hwnd,
            "window_x": captured.window_x,
            "window_y": captured.window_y,
            "orig_width": captured.orig_width,
            "orig_height": captured.orig_height,
            "image_width": captured.image_width,
            "image_height": captured.image_height,
            "scale_x": scale_x,
            "scale_y": scale_y,
            "annotated": annotate,
            "note": "To convert an (img_x, img_y) point on the returned image to window-relative coordinates, multiply by (scale_x, scale_y)."
        });
        if annotate {
            meta["elements"] = serde_json::to_value(&ui_nodes).unwrap_or(Value::Array(Vec::new()));
        }
        Ok(ToolOutput {
            text: meta.to_string(),
            media: vec![MediaOut::Bytes {
                mime: "image/png".to_owned(),
                bytes: png_bytes,
                name: Some("capture.png".to_owned()),
            }],
        })
    }
}

// ======================================================== computer_inspect_ui

pub struct ComputerInspectUiTool;

#[async_trait]
impl Tool for ComputerInspectUiTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            effect: Effect::Read,
            loop_handled: false,
            plan_mode: true,
            explore: false,
            reviewer: false,
            parallel: true,
        }
    }

    fn name(&self) -> &str {
        "computer_inspect_ui"
    }

    fn description(&self) -> &str {
        "Inspect a window's semantic Windows UI Automation accessibility tree (buttons, inputs, lists, labels, \
         bounding screen rectangles) without stealing focus. Prefer this alongside `computer_capture` before clicking."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "hwnd": {
                    "type": "integer",
                    "description": "Target window handle from `computer_list_windows`."
                },
                "max_depth": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 12,
                    "description": "Maximum tree depth to traverse (default 6)."
                },
                "max_nodes": {
                    "type": "integer",
                    "minimum": 10,
                    "maximum": 300,
                    "description": "Maximum semantic nodes to return (default 120)."
                }
            },
            "required": ["hwnd"]
        })
    }

    fn default_permission(&self) -> Permission {
        Permission::Always
    }

    async fn execute(&self, args: Value, _context: &ToolContext) -> Result<String, String> {
        let hwnd = args.get("hwnd").and_then(Value::as_i64).ok_or("`hwnd` is required")?;
        // domain-default: computer_inspect_ui tool schema documents max_depth=6 when omitted.
        let max_depth = args.get("max_depth").and_then(Value::as_u64).unwrap_or(6) as usize;
        // domain-default: computer_inspect_ui tool schema documents max_nodes=120 when omitted.
        let max_nodes = args.get("max_nodes").and_then(Value::as_u64).unwrap_or(120) as usize;
        let nodes = tokio::task::spawn_blocking(move || computer_use::inspect_ui_tree(hwnd, max_depth, max_nodes))
            .await
            .map_err(|e| format!("computer_inspect_ui worker failed: {e}"))??;
        serde_json::to_string(&json!({ "hwnd": hwnd, "count": nodes.len(), "nodes": nodes })).map_err(|e| e.to_string())
    }
}

// ====================================================== computer_focus_window

pub struct ComputerFocusWindowTool;

#[async_trait]
impl Tool for ComputerFocusWindowTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            effect: Effect::Exec,
            loop_handled: false,
            plan_mode: false,
            explore: false,
            reviewer: false,
            parallel: false,
        }
    }

    fn name(&self) -> &str {
        "computer_focus_window"
    }

    fn description(&self) -> &str {
        "Bring a target desktop window to the foreground (restoring it if minimized) and verify both its `hwnd` \
         and `process_name` match before returning."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "hwnd": { "type": "integer", "description": "Target window handle." },
                "expected_process": {
                    "type": "string",
                    "description": "Expected executable basename (e.g. `Feishu.exe`) verified before focusing."
                },
                "description": description_property()
            },
            "required": ["hwnd", "expected_process"]
        })
    }

    fn default_permission(&self) -> Permission {
        Permission::Ask
    }

    async fn execute(&self, args: Value, _context: &ToolContext) -> Result<String, String> {
        let hwnd = args.get("hwnd").and_then(Value::as_i64).ok_or("`hwnd` is required")?;
        let proc_name = args
            .get("expected_process")
            .and_then(Value::as_str)
            .ok_or("`expected_process` is required")?
            .to_owned();
        let info = tokio::task::spawn_blocking(move || computer_use::focus_window(hwnd, &proc_name))
            .await
            .map_err(|e| format!("computer_focus_window worker failed: {e}"))??;
        serde_json::to_string(&info).map_err(|e| e.to_string())
    }
}

// ============================================================= computer_click

pub struct ComputerClickTool;

#[async_trait]
impl Tool for ComputerClickTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            effect: Effect::Exec,
            loop_handled: false,
            plan_mode: false,
            explore: false,
            reviewer: false,
            parallel: false,
        }
    }

    fn name(&self) -> &str {
        "computer_click"
    }

    fn description(&self) -> &str {
        "Click at `(x, y)` inside a verified window. If Meridian itself currently holds foreground (for example right \
         after the user clicked Approve), focus is handed back to the verified target automatically; otherwise aborts \
         if another window stole focus, the user is actively moving the mouse, the desktop is locked, or the kill \
         switch is active."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "hwnd": { "type": "integer", "description": "Target foreground window handle." },
                "expected_process": { "type": "string", "description": "Expected executable basename (e.g. `Feishu.exe`)." },
                "x": { "type": "integer", "description": "X coordinate in `coord_space`." },
                "y": { "type": "integer", "description": "Y coordinate in `coord_space`." },
                "coord_space": {
                    "type": "string",
                    "enum": ["window", "screen"],
                    "description": "`window` (relative to window top-left, default) or `screen` (absolute screen pixels, e.g. from UIA bounds)."
                },
                "button": {
                    "type": "string",
                    "enum": ["left", "right", "middle"],
                    "description": "Mouse button (default `left`)."
                },
                "double": { "type": "boolean", "description": "Double-click when true (default false)." },
                "description": description_property()
            },
            "required": ["hwnd", "expected_process", "x", "y"]
        })
    }

    fn default_permission(&self) -> Permission {
        Permission::Ask
    }

    async fn execute(&self, args: Value, _context: &ToolContext) -> Result<String, String> {
        let hwnd = args.get("hwnd").and_then(Value::as_i64).ok_or("`hwnd` is required")?;
        let proc_name = args
            .get("expected_process")
            .and_then(Value::as_str)
            .ok_or("`expected_process` is required")?
            .to_owned();
        let x = args.get("x").and_then(Value::as_i64).ok_or("`x` is required")? as i32;
        let y = args.get("y").and_then(Value::as_i64).ok_or("`y` is required")? as i32;
        let coord_space = match args.get("coord_space").and_then(Value::as_str).unwrap_or("window") {
            "window" => CoordSpace::Window,
            "screen" => CoordSpace::Screen,
            other => return Err(format!("invalid coord_space `{other}`")),
        };
        let button = match args.get("button").and_then(Value::as_str).unwrap_or("left") {
            "left" => MouseButton::Left,
            "right" => MouseButton::Right,
            "middle" => MouseButton::Middle,
            other => return Err(format!("invalid button `{other}`")),
        };
        let double = args.get("double").and_then(Value::as_bool).unwrap_or(false);

        let (sx, sy) = tokio::task::spawn_blocking(move || {
            computer_use::click(hwnd, &proc_name, x, y, coord_space, button, double)
        })
        .await
        .map_err(|e| format!("computer_click worker failed: {e}"))??;
        Ok(json!({ "clicked_screen_x": sx, "clicked_screen_y": sy }).to_string())
    }
}

// ========================================================= computer_type_text

pub struct ComputerTypeTextTool;

#[async_trait]
impl Tool for ComputerTypeTextTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            effect: Effect::Exec,
            loop_handled: false,
            plan_mode: false,
            explore: false,
            reviewer: false,
            parallel: false,
        }
    }

    fn name(&self) -> &str {
        "computer_type_text"
    }

    fn description(&self) -> &str {
        "Enter UTF-8 text (including Chinese, multiline text, and emoji) into the focused control of a verified \
         window using clipboard paste (`Ctrl+V`), optionally pressing Enter to submit. Hands foreground back from \
         Meridian automatically if needed, and re-checks the foreground window and process immediately before pasting \
         and before pressing Enter."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "hwnd": { "type": "integer", "description": "Target foreground window handle." },
                "expected_process": { "type": "string", "description": "Expected executable basename (e.g. `Feishu.exe`)." },
                "text": { "type": "string", "description": "Text to paste into the focused input." },
                "submit_enter": { "type": "boolean", "description": "Press Enter after pasting (default false)." },
                "restore_clipboard": { "type": "boolean", "description": "Restore previous clipboard text afterwards (default true)." },
                "description": description_property()
            },
            "required": ["hwnd", "expected_process", "text"]
        })
    }

    fn default_permission(&self) -> Permission {
        Permission::Ask
    }

    async fn execute(&self, args: Value, _context: &ToolContext) -> Result<String, String> {
        let hwnd = args.get("hwnd").and_then(Value::as_i64).ok_or("`hwnd` is required")?;
        let proc_name = args
            .get("expected_process")
            .and_then(Value::as_str)
            .ok_or("`expected_process` is required")?
            .to_owned();
        let text = args
            .get("text")
            .and_then(Value::as_str)
            .ok_or("`text` is required")?
            .to_owned();
        let submit_enter = args.get("submit_enter").and_then(Value::as_bool).unwrap_or(false);
        let restore_clipboard = args.get("restore_clipboard").and_then(Value::as_bool).unwrap_or(true);
        let char_count = text.chars().count();

        tokio::task::spawn_blocking(move || {
            computer_use::type_text(hwnd, &proc_name, &text, submit_enter, restore_clipboard)
        })
        .await
        .map_err(|e| format!("computer_type_text worker failed: {e}"))??;
        Ok(json!({ "typed_chars": char_count, "submitted_enter": submit_enter }).to_string())
    }
}

// ========================================================= computer_press_key

pub struct ComputerPressKeyTool;

#[async_trait]
impl Tool for ComputerPressKeyTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            effect: Effect::Exec,
            loop_handled: false,
            plan_mode: false,
            explore: false,
            reviewer: false,
            parallel: false,
        }
    }

    fn name(&self) -> &str {
        "computer_press_key"
    }

    fn description(&self) -> &str {
        "Press a key or hotkey chord (e.g. `[\"ctrl\", \"k\"]`, `[\"enter\"]`, `[\"esc\"]`) in a verified window, \
         handing foreground back from Meridian automatically if needed."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "hwnd": { "type": "integer", "description": "Target foreground window handle." },
                "expected_process": { "type": "string", "description": "Expected executable basename." },
                "keys": {
                    "type": "array",
                    "items": { "type": "string" },
                    "minItems": 1,
                    "maxItems": 5,
                    "description": "Ordered key names held together as a chord (e.g. `[\"ctrl\", \"k\"]`)."
                },
                "description": description_property()
            },
            "required": ["hwnd", "expected_process", "keys"]
        })
    }

    fn default_permission(&self) -> Permission {
        Permission::Ask
    }

    async fn execute(&self, args: Value, _context: &ToolContext) -> Result<String, String> {
        let hwnd = args.get("hwnd").and_then(Value::as_i64).ok_or("`hwnd` is required")?;
        let proc_name = args
            .get("expected_process")
            .and_then(Value::as_str)
            .ok_or("`expected_process` is required")?
            .to_owned();
        let keys: Vec<String> = args
            .get("keys")
            .and_then(Value::as_array)
            .ok_or("`keys` array is required")?
            .iter()
            .map(|v| v.as_str().map(str::to_owned).ok_or("each key must be a string"))
            .collect::<Result<_, _>>()?;
        let sent = keys.clone();
        tokio::task::spawn_blocking(move || computer_use::press_keys(hwnd, &proc_name, &keys))
            .await
            .map_err(|e| format!("computer_press_key worker failed: {e}"))??;
        Ok(json!({ "pressed": sent }).to_string())
    }
}

// ============================================================ computer_scroll

pub struct ComputerScrollTool;

#[async_trait]
impl Tool for ComputerScrollTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            effect: Effect::Exec,
            loop_handled: false,
            plan_mode: false,
            explore: false,
            reviewer: false,
            parallel: false,
        }
    }

    fn name(&self) -> &str {
        "computer_scroll"
    }

    fn description(&self) -> &str {
        "Scroll vertically at `(x, y)` in a verified window (`delta_y > 0` scrolls up, `< 0` scrolls down), handing \
         foreground back from Meridian automatically if needed and yielding if the user is actively moving the mouse."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "hwnd": { "type": "integer", "description": "Target foreground window handle." },
                "expected_process": { "type": "string", "description": "Expected executable basename." },
                "x": { "type": "integer", "description": "X coordinate in `coord_space`." },
                "y": { "type": "integer", "description": "Y coordinate in `coord_space`." },
                "coord_space": {
                    "type": "string",
                    "enum": ["window", "screen"],
                    "description": "`window` (default) or `screen`."
                },
                "delta_y": {
                    "type": "integer",
                    "minimum": -20,
                    "maximum": 20,
                    "description": "Wheel notches (+ scrolls up, - scrolls down)."
                },
                "description": description_property()
            },
            "required": ["hwnd", "expected_process", "x", "y", "delta_y"]
        })
    }

    fn default_permission(&self) -> Permission {
        Permission::Ask
    }

    async fn execute(&self, args: Value, _context: &ToolContext) -> Result<String, String> {
        let hwnd = args.get("hwnd").and_then(Value::as_i64).ok_or("`hwnd` is required")?;
        let proc_name = args
            .get("expected_process")
            .and_then(Value::as_str)
            .ok_or("`expected_process` is required")?
            .to_owned();
        let x = args.get("x").and_then(Value::as_i64).ok_or("`x` is required")? as i32;
        let y = args.get("y").and_then(Value::as_i64).ok_or("`y` is required")? as i32;
        let delta_y = args
            .get("delta_y")
            .and_then(Value::as_i64)
            .ok_or("`delta_y` is required")? as i32;
        let coord_space = match args.get("coord_space").and_then(Value::as_str).unwrap_or("window") {
            "window" => CoordSpace::Window,
            "screen" => CoordSpace::Screen,
            other => return Err(format!("invalid coord_space `{other}`")),
        };
        tokio::task::spawn_blocking(move || computer_use::scroll(hwnd, &proc_name, x, y, coord_space, delta_y))
            .await
            .map_err(|e| format!("computer_scroll worker failed: {e}"))??;
        Ok(json!({ "scrolled_notches": delta_y }).to_string())
    }
}

/// Names of the desktop Computer Use tools exposed to hosted ACP sessions via
/// the Meridian loopback bridge (mutating ones are gated by Meridian's own
/// `services.approvals` inside `acp/bridge.rs`).
pub const BRIDGED_COMPUTER_USE_TOOLS: &[&str] = &[
    "computer_list_windows",
    "computer_capture",
    "computer_inspect_ui",
    "computer_focus_window",
    "computer_click",
    "computer_type_text",
    "computer_press_key",
    "computer_scroll",
];
