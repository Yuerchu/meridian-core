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

use crate::computer_use::{self, ComputerUseMode, CoordSpace, MouseButton};
use crate::som_annotator::{self, SomElement, SomOptions, SomRole};

/// Default JPEG capture width for desktop screenshots (balances crisp UI text
/// with low vision-token / upload latency).
const DEFAULT_CAPTURE_MAX_WIDTH: u32 = 960;
const CAPTURE_JPEG_QUALITY: u8 = 78;

fn parse_execution_mode(args: &Value) -> Result<ComputerUseMode, String> {
    match args.get("mode").and_then(Value::as_str) {
        None => Ok(computer_use::default_execution_mode()),
        Some("background") => Ok(ComputerUseMode::Background),
        Some("foreground") => Ok(ComputerUseMode::Foreground),
        Some(other) => Err(format!(
            "invalid mode `{other}` (expected `background` or `foreground`)"
        )),
    }
}

fn build_som_elements(ui_nodes: &[computer_use::UiNode], window_x: i32, window_y: i32) -> Vec<SomElement> {
    ui_nodes
        .iter()
        .filter(|n| !n.is_offscreen && n.width > 0 && n.height > 0)
        .map(|n| {
            let lower = n.control_type.to_ascii_lowercase();
            let role = if lower.contains("edit") || lower.contains("text") || n.patterns.iter().any(|p| p == "value") {
                SomRole::Editable
            } else if lower.contains("button")
                || lower.contains("link")
                || lower.contains("tab")
                || lower.contains("menu")
                || lower.contains("item")
                || n.patterns
                    .iter()
                    .any(|p| matches!(p.as_str(), "invoke" | "toggle" | "select" | "expand"))
            {
                SomRole::Clickable
            } else if lower.contains("scroll") || lower.contains("list") || n.patterns.iter().any(|p| p == "scroll") {
                SomRole::Scrollable
            } else {
                SomRole::Other
            };
            SomElement {
                id: n.index,
                x: n.x - window_x,
                y: n.y - window_y,
                width: n.width,
                height: n.height,
                role,
            }
        })
        .collect()
}

/// Capture a compact JPEG screenshot of `hwnd` after a mutating action so the
/// model sees the updated window immediately without an extra `computer_capture`
/// round-trip.
async fn capture_post_action(hwnd: i64) -> Option<(Value, MediaOut)> {
    tokio::time::sleep(std::time::Duration::from_millis(220)).await;
    let captured =
        tokio::task::spawn_blocking(move || computer_use::capture_window(Some(hwnd), DEFAULT_CAPTURE_MAX_WIDTH))
            .await
            .ok()?
            .ok()?;
    let jpeg_bytes = som_annotator::annotate_to_jpeg(
        &captured.png_bytes,
        captured.orig_width,
        captured.orig_height,
        &[],
        SomOptions {
            draw_elements: false,
            draw_grid: false,
            grid_step_px: 200,
        },
        CAPTURE_JPEG_QUALITY,
    )
    .ok()?;
    let scale_x = captured.orig_width as f64 / captured.image_width.max(1) as f64;
    let scale_y = captured.orig_height as f64 / captured.image_height.max(1) as f64;
    let meta = json!({
        "window_x": captured.window_x,
        "window_y": captured.window_y,
        "orig_width": captured.orig_width,
        "orig_height": captured.orig_height,
        "image_width": captured.image_width,
        "image_height": captured.image_height,
        "scale_x": scale_x,
        "scale_y": scale_y,
    });
    let media = MediaOut::Bytes {
        mime: "image/jpeg".to_owned(),
        bytes: jpeg_bytes,
        name: Some("after_action.jpg".to_owned()),
    };
    Some((meta, media))
}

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
        // domain-default: computer_capture tool schema defaults to 960px JPEG for low-latency desktop vision.
        let max_width = args
            .get("max_width")
            .and_then(Value::as_u64)
            .unwrap_or(u64::from(DEFAULT_CAPTURE_MAX_WIDTH))
            .clamp(320, 2560) as u32;
        // domain-default: annotate defaults false unless requested.
        let annotate = args.get("annotate").and_then(Value::as_bool).unwrap_or(false);
        // domain-default: draw_grid defaults false unless requested.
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

        let som_elements = if annotate {
            build_som_elements(&ui_nodes, captured.window_x, captured.window_y)
        } else {
            Vec::new()
        };
        let jpeg_bytes = som_annotator::annotate_to_jpeg(
            &captured.png_bytes,
            captured.orig_width,
            captured.orig_height,
            &som_elements,
            SomOptions {
                draw_elements: annotate,
                draw_grid,
                grid_step_px: 200,
            },
            CAPTURE_JPEG_QUALITY,
        )?;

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
                mime: "image/jpeg".to_owned(),
                bytes: jpeg_bytes,
                name: Some("capture.jpg".to_owned()),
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
        "Click at `(x, y)` or UIA `element_id` inside a verified window. In `background` mode (default), invokes \
         UIA Control Patterns (`Invoke`/`Toggle`/`SelectionItem`/`ExpandCollapse`/`LegacyIAccessible`) or \
         `PostMessageW` without moving the user's mouse or stealing focus; in `foreground` mode, injects `SendInput` \
         with cursor yield and visual pointer feedback. Returns an updated window screenshot by default (`capture_after=true`)."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "hwnd": { "type": "integer", "description": "Target window handle." },
                "expected_process": { "type": "string", "description": "Expected executable basename (e.g. `Feishu.exe`)." },
                "x": { "type": "integer", "description": "X coordinate in `coord_space`." },
                "y": { "type": "integer", "description": "Y coordinate in `coord_space`." },
                "element_id": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "Optional UIA node `index` from `computer_inspect_ui` / `computer_capture(annotate=true)` for exact background pattern invocation."
                },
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
                "mode": {
                    "type": "string",
                    "enum": ["background", "foreground"],
                    "description": "Override execution mode (`background` = no focus/cursor theft, `foreground` = SendInput). Omit to use the user's configured default."
                },
                "capture_after": {
                    "type": "boolean",
                    "description": "Attach a compact post-action screenshot of `hwnd` so no extra `computer_capture` call is needed (default true)."
                },
                "description": description_property()
            },
            "required": ["hwnd", "expected_process", "x", "y"]
        })
    }

    fn default_permission(&self) -> Permission {
        Permission::Ask
    }

    async fn execute(&self, args: Value, context: &ToolContext) -> Result<String, String> {
        self.execute_rich(args, context).await.map(|out| out.text)
    }

    async fn execute_rich(&self, args: Value, _context: &ToolContext) -> Result<ToolOutput, String> {
        let hwnd = args.get("hwnd").and_then(Value::as_i64).ok_or("`hwnd` is required")?;
        let proc_name = args
            .get("expected_process")
            .and_then(Value::as_str)
            .ok_or("`expected_process` is required")?
            .to_owned();
        let x = args.get("x").and_then(Value::as_i64).ok_or("`x` is required")? as i32;
        let y = args.get("y").and_then(Value::as_i64).ok_or("`y` is required")? as i32;
        let element_id = args.get("element_id").and_then(Value::as_u64).map(|v| v as usize);
        // domain-default: coord_space defaults to window-relative coordinates.
        let coord_space = match args.get("coord_space").and_then(Value::as_str).unwrap_or("window") {
            "window" => CoordSpace::Window,
            "screen" => CoordSpace::Screen,
            other => return Err(format!("invalid coord_space `{other}`")),
        };
        // domain-default: mouse button defaults to left click.
        let button = match args.get("button").and_then(Value::as_str).unwrap_or("left") {
            "left" => MouseButton::Left,
            "right" => MouseButton::Right,
            "middle" => MouseButton::Middle,
            other => return Err(format!("invalid button `{other}`")),
        };
        // domain-default: single click unless double=true.
        let double = args.get("double").and_then(Value::as_bool).unwrap_or(false);
        let mode = parse_execution_mode(&args)?;
        // domain-default: capture_after defaults true to halve multi-step Computer Use round-trips.
        let capture_after = args.get("capture_after").and_then(Value::as_bool).unwrap_or(true);

        let outcome = tokio::task::spawn_blocking(move || {
            computer_use::click_with_mode(hwnd, &proc_name, x, y, coord_space, button, double, element_id, mode)
        })
        .await
        .map_err(|e| format!("computer_click worker failed: {e}"))??;

        let mut payload = json!({
            "clicked_screen_x": outcome.screen_x,
            "clicked_screen_y": outcome.screen_y,
            "execution_mode": outcome.execution_mode,
            "method": outcome.method,
        });
        let mut media = Vec::new();
        if capture_after && let Some((cap_meta, cap_media)) = capture_post_action(hwnd).await {
            payload["after_capture"] = cap_meta;
            media.push(cap_media);
        }
        Ok(ToolOutput {
            text: payload.to_string(),
            media,
        })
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
        "Enter UTF-8 text (including Chinese, multiline text, and emoji) into a verified window. In `background` mode \
         (default), writes directly via UIA `ValuePattern::SetValue` without touching the clipboard or stealing focus; \
         in `foreground` mode, uses clipboard paste (`Ctrl+V`). Returns an updated window screenshot by default (`capture_after=true`)."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "hwnd": { "type": "integer", "description": "Target window handle." },
                "expected_process": { "type": "string", "description": "Expected executable basename (e.g. `Feishu.exe`)." },
                "text": { "type": "string", "description": "Text to enter into the input control." },
                "element_id": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "Optional UIA node `index` of the target input control (recommended in `background` mode)."
                },
                "submit_enter": { "type": "boolean", "description": "Press Enter after entering text (default false)." },
                "restore_clipboard": { "type": "boolean", "description": "Restore previous clipboard text afterwards in foreground mode (default true)." },
                "mode": {
                    "type": "string",
                    "enum": ["background", "foreground"],
                    "description": "Override execution mode (`background` or `foreground`). Omit to use default."
                },
                "capture_after": {
                    "type": "boolean",
                    "description": "Attach a compact post-action screenshot of `hwnd` (default true)."
                },
                "description": description_property()
            },
            "required": ["hwnd", "expected_process", "text"]
        })
    }

    fn default_permission(&self) -> Permission {
        Permission::Ask
    }

    async fn execute(&self, args: Value, context: &ToolContext) -> Result<String, String> {
        self.execute_rich(args, context).await.map(|out| out.text)
    }

    async fn execute_rich(&self, args: Value, _context: &ToolContext) -> Result<ToolOutput, String> {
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
        let element_id = args.get("element_id").and_then(Value::as_u64).map(|v| v as usize);
        // domain-default: submit_enter defaults false for safety.
        let submit_enter = args.get("submit_enter").and_then(Value::as_bool).unwrap_or(false);
        // domain-default: restore_clipboard defaults true.
        let restore_clipboard = args.get("restore_clipboard").and_then(Value::as_bool).unwrap_or(true);
        let mode = parse_execution_mode(&args)?;
        // domain-default: capture_after defaults true.
        let capture_after = args.get("capture_after").and_then(Value::as_bool).unwrap_or(true);

        let outcome = tokio::task::spawn_blocking(move || {
            computer_use::type_text_with_mode(
                hwnd,
                &proc_name,
                &text,
                submit_enter,
                restore_clipboard,
                element_id,
                mode,
            )
        })
        .await
        .map_err(|e| format!("computer_type_text worker failed: {e}"))??;

        let mut payload = json!({
            "typed_chars": outcome.typed_chars,
            "submitted_enter": outcome.submitted_enter,
            "execution_mode": outcome.execution_mode,
            "method": outcome.method,
        });
        let mut media = Vec::new();
        if capture_after && let Some((cap_meta, cap_media)) = capture_post_action(hwnd).await {
            payload["after_capture"] = cap_meta;
            media.push(cap_media);
        }
        Ok(ToolOutput {
            text: payload.to_string(),
            media,
        })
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
                "hwnd": { "type": "integer", "description": "Target window handle." },
                "expected_process": { "type": "string", "description": "Expected executable basename." },
                "keys": {
                    "type": "array",
                    "items": { "type": "string" },
                    "minItems": 1,
                    "maxItems": 5,
                    "description": "Ordered key names held together as a chord (e.g. `[\"ctrl\", \"k\"]`)."
                },
                "mode": {
                    "type": "string",
                    "enum": ["background", "foreground"],
                    "description": "Override execution mode (`background` supports single non-chord keys; multi-key chords require `foreground`)."
                },
                "capture_after": {
                    "type": "boolean",
                    "description": "Attach a compact post-action screenshot of `hwnd` (default true)."
                },
                "description": description_property()
            },
            "required": ["hwnd", "expected_process", "keys"]
        })
    }

    fn default_permission(&self) -> Permission {
        Permission::Ask
    }

    async fn execute(&self, args: Value, context: &ToolContext) -> Result<String, String> {
        self.execute_rich(args, context).await.map(|out| out.text)
    }

    async fn execute_rich(&self, args: Value, _context: &ToolContext) -> Result<ToolOutput, String> {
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
        let mode = parse_execution_mode(&args)?;
        // domain-default: capture_after defaults true.
        let capture_after = args.get("capture_after").and_then(Value::as_bool).unwrap_or(true);
        let sent = keys.clone();
        let method =
            tokio::task::spawn_blocking(move || computer_use::press_keys_with_mode(hwnd, &proc_name, &keys, mode))
                .await
                .map_err(|e| format!("computer_press_key worker failed: {e}"))??;
        let mut payload = json!({
            "pressed": sent,
            "execution_mode": mode,
            "method": method,
        });
        let mut media = Vec::new();
        if capture_after && let Some((cap_meta, cap_media)) = capture_post_action(hwnd).await {
            payload["after_capture"] = cap_meta;
            media.push(cap_media);
        }
        Ok(ToolOutput {
            text: payload.to_string(),
            media,
        })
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
                "hwnd": { "type": "integer", "description": "Target window handle." },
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
                "mode": {
                    "type": "string",
                    "enum": ["background", "foreground"],
                    "description": "Override execution mode (`background` = UIA ScrollPattern / PostMessageW, `foreground` = SendInput)."
                },
                "capture_after": {
                    "type": "boolean",
                    "description": "Attach a compact post-action screenshot of `hwnd` (default true)."
                },
                "description": description_property()
            },
            "required": ["hwnd", "expected_process", "x", "y", "delta_y"]
        })
    }

    fn default_permission(&self) -> Permission {
        Permission::Ask
    }

    async fn execute(&self, args: Value, context: &ToolContext) -> Result<String, String> {
        self.execute_rich(args, context).await.map(|out| out.text)
    }

    async fn execute_rich(&self, args: Value, _context: &ToolContext) -> Result<ToolOutput, String> {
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
        // domain-default: coord_space defaults to window-relative coordinates.
        let coord_space = match args.get("coord_space").and_then(Value::as_str).unwrap_or("window") {
            "window" => CoordSpace::Window,
            "screen" => CoordSpace::Screen,
            other => return Err(format!("invalid coord_space `{other}`")),
        };
        let mode = parse_execution_mode(&args)?;
        // domain-default: capture_after defaults true.
        let capture_after = args.get("capture_after").and_then(Value::as_bool).unwrap_or(true);
        let outcome = tokio::task::spawn_blocking(move || {
            computer_use::scroll_with_mode(hwnd, &proc_name, x, y, coord_space, delta_y, mode)
        })
        .await
        .map_err(|e| format!("computer_scroll worker failed: {e}"))??;
        let mut payload = json!({
            "scrolled_notches": outcome.scrolled_notches,
            "execution_mode": outcome.execution_mode,
            "method": outcome.method,
        });
        let mut media = Vec::new();
        if capture_after && let Some((cap_meta, cap_media)) = capture_post_action(hwnd).await {
            payload["after_capture"] = cap_meta;
            media.push(cap_media);
        }
        Ok(ToolOutput {
            text: payload.to_string(),
            media,
        })
    }
}

// ======================================================== computer_launch_app

pub struct ComputerLaunchAppTool;

#[async_trait]
impl Tool for ComputerLaunchAppTool {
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
        "computer_launch_app"
    }

    fn description(&self) -> &str {
        "Launch an installed Windows desktop application by display name (matched against Start Menu shortcuts and \
         built-in apps such as Notepad, Calculator, Explorer, Settings). Respects `background` execution mode by \
         requesting non-activating launch (`SW_SHOWNOACTIVATE`) when possible."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "app": {
                    "type": "string",
                    "description": "Application display name or shortcut substring (e.g. `Chrome`, `Feishu`, `WeChat`, `记事本`, `设置`)."
                },
                "mode": {
                    "type": "string",
                    "enum": ["background", "foreground"],
                    "description": "Override launch activation mode (`background` = non-activating when supported)."
                },
                "description": description_property()
            },
            "required": ["app"]
        })
    }

    fn default_permission(&self) -> Permission {
        Permission::Ask
    }

    async fn execute(&self, args: Value, _context: &ToolContext) -> Result<String, String> {
        let app = args
            .get("app")
            .and_then(Value::as_str)
            .ok_or("`app` is required")?
            .to_owned();
        let mode = parse_execution_mode(&args)?;
        let background = mode == ComputerUseMode::Background;
        let launched = tokio::task::spawn_blocking(move || computer_use::launch_app(&app, background))
            .await
            .map_err(|e| format!("computer_launch_app worker failed: {e}"))??;
        serde_json::to_string(&json!({
            "launched": launched,
            "execution_mode": mode,
        }))
        .map_err(|e| e.to_string())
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
    "computer_launch_app",
];
