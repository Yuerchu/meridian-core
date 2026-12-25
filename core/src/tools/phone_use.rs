//! Native Phone Use tools backed by [`crate::phone_use::PhoneDriver`].
//!
//! Strictly mirrors `tools/computer_use.rs`:
//! - Read-only perception (`Permission::Always`, `plan_mode: true`, `parallel: true`):
//!   `phone_list_apps`, `phone_capture` (returning PNG via `execute_rich` with
//!   optional Rust Set-of-Marks annotation), `phone_inspect_ui`.
//! - Mutating device actions (`Permission::Ask`, `plan_mode: false`, `parallel: false`):
//!   `phone_launch_app`, `phone_tap`, `phone_swipe`, `phone_type_text`,
//!   `phone_press_key`.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::phone_use::{self, PhoneDriver, PhoneKey, PhoneUiNode};
use crate::som_annotator::{self, SomOptions};

use super::spec::{Effect, ToolSpec};
use super::{MediaOut, Permission, Tool, ToolContext, ToolOutput, description_property};

const POST_ACTION_CAPTURE_MAX_WIDTH: u32 = 540;
const PHONE_CAPTURE_JPEG_QUALITY: u8 = 75;

fn capture_after_property() -> Value {
    json!({
        "type": "boolean",
        "description": "When true (default), wait briefly for the UI to settle after the action and attach an annotated post-action screenshot + clickable elements in the tool result so you do NOT need a separate `phone_capture` call. Pass false only if you plan to batch another action immediately without looking."
    })
}

async fn finish_with_optional_capture(
    driver: &dyn PhoneDriver,
    mut meta: Value,
    capture_after: bool,
    settle_ms: u64,
) -> Result<ToolOutput, String> {
    if !capture_after {
        return Ok(ToolOutput {
            text: meta.to_string(),
            media: Vec::new(),
        });
    }
    if settle_ms > 0 {
        tokio::time::sleep(Duration::from_millis(settle_ms)).await;
    }
    let captured = match driver.capture_screen(POST_ACTION_CAPTURE_MAX_WIDTH).await {
        Ok(c) => c,
        Err(error) => {
            meta["post_capture_error"] = json!(error);
            return Ok(ToolOutput {
                text: meta.to_string(),
                media: Vec::new(),
            });
        }
    };
    // Cap UI tree lookup at 1.2s during post-action capture so animated apps
    // (e.g. Douyin/Taobao under Root uiautomator) never stall screenshot return.
    let ui_nodes = tokio::time::timeout(Duration::from_millis(1200), driver.inspect_ui_tree(100, true))
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();
    let som_elements: Vec<_> = ui_nodes.iter().map(PhoneUiNode::to_som_element).collect();
    let (mime, filename, bytes) = match som_annotator::annotate_to_jpeg(
        &captured.png_bytes,
        captured.orig_width,
        captured.orig_height,
        &som_elements,
        SomOptions {
            draw_elements: !som_elements.is_empty(),
            draw_grid: false,
            grid_step_px: 200,
        },
        PHONE_CAPTURE_JPEG_QUALITY,
    ) {
        Ok(jpg) => ("image/jpeg", "post_action_capture.jpg", jpg),
        Err(_) => ("image/png", "post_action_capture.png", captured.png_bytes),
    };
    meta["post_capture"] = json!({
        "foreground_package": captured.foreground_package,
        "orig_width": captured.orig_width,
        "orig_height": captured.orig_height,
        "image_width": captured.image_width,
        "image_height": captured.image_height,
        "elements": compact_elements_json(&ui_nodes),
    });
    Ok(ToolOutput {
        text: meta.to_string(),
        media: vec![MediaOut::Bytes {
            mime: mime.to_owned(),
            bytes,
            name: Some(filename.to_owned()),
        }],
    })
}

fn resolve_driver(override_driver: &Option<Arc<dyn PhoneDriver>>) -> Result<Arc<dyn PhoneDriver>, String> {
    match override_driver {
        Some(driver) => Ok(Arc::clone(driver)),
        None => phone_use::current_driver(),
    }
}

fn compact_elements_json(nodes: &[PhoneUiNode]) -> Vec<Value> {
    nodes
        .iter()
        .map(|n| {
            let (cx, cy) = n.center();
            json!({
                "id": n.id,
                "class_name": n.class_name,
                "text": n.text,
                "content_desc": n.content_desc,
                "resource_id": n.resource_id,
                "center_x": cx,
                "center_y": cy,
                "x": n.x,
                "y": n.y,
                "width": n.width,
                "height": n.height,
                "clickable": n.clickable,
                "scrollable": n.scrollable,
                "editable": n.editable,
            })
        })
        .collect()
}

// ============================================================ phone_list_apps

#[derive(Default)]
pub struct PhoneListAppsTool {
    driver: Option<Arc<dyn PhoneDriver>>,
}

impl PhoneListAppsTool {
    pub fn new() -> Self {
        Self { driver: None }
    }

    #[cfg(test)]
    fn with_driver(driver: Arc<dyn PhoneDriver>) -> Self {
        Self { driver: Some(driver) }
    }
}

#[async_trait]
impl Tool for PhoneListAppsTool {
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
        "phone_list_apps"
    }

    fn description(&self) -> &str {
        "List launchable Android apps installed on this phone (`package_name` and `label`). \
         Call this before `phone_launch_app` when you are unsure of an app's exact package name."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "filter": {
                    "type": "string",
                    "description": "Optional case-insensitive substring matched against app label or package_name."
                }
            }
        })
    }

    fn default_permission(&self) -> Permission {
        Permission::Always
    }

    async fn execute(&self, args: Value, _context: &ToolContext) -> Result<String, String> {
        let driver = resolve_driver(&self.driver)?;
        let filter = args.get("filter").and_then(Value::as_str);
        let apps = driver.list_apps(filter).await?;
        serde_json::to_string(&json!({ "count": apps.len(), "apps": apps })).map_err(|e| e.to_string())
    }
}

// ============================================================== phone_capture

#[derive(Default)]
pub struct PhoneCaptureTool {
    driver: Option<Arc<dyn PhoneDriver>>,
}

impl PhoneCaptureTool {
    pub fn new() -> Self {
        Self { driver: None }
    }

    #[cfg(test)]
    fn with_driver(driver: Arc<dyn PhoneDriver>) -> Self {
        Self { driver: Some(driver) }
    }
}

#[async_trait]
impl Tool for PhoneCaptureTool {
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
        "phone_capture"
    }

    fn description(&self) -> &str {
        "Capture a screenshot of the Android phone screen and return it as a PNG image along with the current \
         `foreground_package`, screen dimensions, and optional Set-of-Marks `[ID]` element overlays so you can \
         tap elements accurately by `element_id` or original screen coordinates."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "max_width": {
                    "type": "integer",
                    "minimum": 320,
                    "maximum": 1440,
                    "description": "Maximum output image width in pixels (default 1080)."
                },
                "annotate": {
                    "type": "boolean",
                    "description": "Overlay Set-of-Marks `[ID]` bounding boxes on the screenshot (default true)."
                },
                "draw_grid": {
                    "type": "boolean",
                    "description": "Overlay a 200px original-coordinate reference grid (default false)."
                },
                "clickable_only": {
                    "type": "boolean",
                    "description": "When `annotate` is true, include only interactive elements (default true)."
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
        let driver = resolve_driver(&self.driver)?;
        let status = driver.status().await?;
        phone_use::check_device_ready(&status)?;

        // domain-default: phone_capture tool schema defaults to 540px JPEG for fast mobile turns.
        let max_width = args
            .get("max_width")
            .and_then(Value::as_u64)
            .unwrap_or(540)
            .clamp(320, 1080) as u32;
        let annotate = args.get("annotate").and_then(Value::as_bool).unwrap_or(true);
        let draw_grid = args.get("draw_grid").and_then(Value::as_bool).unwrap_or(false);
        let clickable_only = args.get("clickable_only").and_then(Value::as_bool).unwrap_or(true);

        let captured = driver.capture_screen(max_width).await?;
        let nodes = if annotate {
            tokio::time::timeout(Duration::from_millis(1200), driver.inspect_ui_tree(120, clickable_only))
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default()
        } else {
            Vec::new()
        };

        let som_elements: Vec<_> = nodes.iter().map(PhoneUiNode::to_som_element).collect();
        let (mime, filename, media_bytes) = match som_annotator::annotate_to_jpeg(
            &captured.png_bytes,
            captured.orig_width,
            captured.orig_height,
            &som_elements,
            SomOptions {
                draw_elements: annotate,
                draw_grid,
                grid_step_px: 200,
            },
            PHONE_CAPTURE_JPEG_QUALITY,
        ) {
            Ok(jpg) => ("image/jpeg", "phone_capture.jpg", jpg),
            Err(_) => ("image/png", "phone_capture.png", captured.png_bytes),
        };

        let scale_x = captured.orig_width as f64 / captured.image_width.max(1) as f64;
        let scale_y = captured.orig_height as f64 / captured.image_height.max(1) as f64;
        let meta = json!({
            "foreground_package": captured.foreground_package,
            "orig_width": captured.orig_width,
            "orig_height": captured.orig_height,
            "image_width": captured.image_width,
            "image_height": captured.image_height,
            "scale_x": scale_x,
            "scale_y": scale_y,
            "annotated": annotate,
            "elements": compact_elements_json(&nodes),
            "note": "Prefer `phone_tap(element_id=...)` with an element ID above, or pass original screen pixel coordinates. Action tools already return a post-action screenshot by default (`capture_after: true`), so avoid redundant `phone_capture` calls."
        });

        Ok(ToolOutput {
            text: meta.to_string(),
            media: vec![MediaOut::Bytes {
                mime: mime.to_owned(),
                bytes: media_bytes,
                name: Some(filename.to_owned()),
            }],
        })
    }
}

// =========================================================== phone_inspect_ui

#[derive(Default)]
pub struct PhoneInspectUiTool {
    driver: Option<Arc<dyn PhoneDriver>>,
}

impl PhoneInspectUiTool {
    pub fn new() -> Self {
        Self { driver: None }
    }

    #[cfg(test)]
    fn with_driver(driver: Arc<dyn PhoneDriver>) -> Self {
        Self { driver: Some(driver) }
    }
}

#[async_trait]
impl Tool for PhoneInspectUiTool {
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
        "phone_inspect_ui"
    }

    fn description(&self) -> &str {
        "Inspect the active Android window's accessibility UI hierarchy (element IDs, text, content descriptions, \
         resource IDs, screen bounds, and interactive flags) without taking a screenshot."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "max_nodes": {
                    "type": "integer",
                    "minimum": 10,
                    "maximum": 300,
                    "description": "Maximum UI nodes to return (default 120)."
                },
                "clickable_only": {
                    "type": "boolean",
                    "description": "When true, return only clickable/scrollable/editable nodes (default false)."
                }
            }
        })
    }

    fn default_permission(&self) -> Permission {
        Permission::Always
    }

    async fn execute(&self, args: Value, _context: &ToolContext) -> Result<String, String> {
        let driver = resolve_driver(&self.driver)?;
        let status = driver.status().await?;
        phone_use::check_device_ready(&status)?;
        // domain-default: phone_inspect_ui tool schema documents max_nodes=120 when omitted.
        let max_nodes = args
            .get("max_nodes")
            .and_then(Value::as_u64)
            .unwrap_or(120)
            .clamp(10, 300) as usize;
        let clickable_only = args.get("clickable_only").and_then(Value::as_bool).unwrap_or(false);
        let nodes = driver.inspect_ui_tree(max_nodes, clickable_only).await?;
        serde_json::to_string(&json!({
            "foreground_package": status.foreground_package,
            "screen_width": status.screen_width,
            "screen_height": status.screen_height,
            "count": nodes.len(),
            "elements": compact_elements_json(&nodes),
        }))
        .map_err(|e| e.to_string())
    }
}

// =========================================================== phone_launch_app

#[derive(Default)]
pub struct PhoneLaunchAppTool {
    driver: Option<Arc<dyn PhoneDriver>>,
}

impl PhoneLaunchAppTool {
    pub fn new() -> Self {
        Self { driver: None }
    }

    #[cfg(test)]
    fn with_driver(driver: Arc<dyn PhoneDriver>) -> Self {
        Self { driver: Some(driver) }
    }
}

#[async_trait]
impl Tool for PhoneLaunchAppTool {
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
        "phone_launch_app"
    }

    fn description(&self) -> &str {
        "Launch an installed Android app by its `package_name` (from `phone_list_apps`). \
         Refuses if the phone is locked or the screen is off."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "package_name": {
                    "type": "string",
                    "description": "Android package identifier (e.g. `com.android.settings`)."
                },
                "capture_after": capture_after_property(),
                "description": description_property()
            },
            "required": ["package_name"]
        })
    }

    fn default_permission(&self) -> Permission {
        Permission::Ask
    }

    async fn execute(&self, args: Value, context: &ToolContext) -> Result<String, String> {
        self.execute_rich(args, context).await.map(|out| out.text)
    }

    async fn execute_rich(&self, args: Value, _context: &ToolContext) -> Result<ToolOutput, String> {
        let driver = resolve_driver(&self.driver)?;
        let status = driver.status().await?;
        phone_use::check_device_ready(&status)?;
        let pkg = args
            .get("package_name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or("`package_name` is required")?;
        let capture_after = args.get("capture_after").and_then(Value::as_bool).unwrap_or(true);
        driver.launch_app(pkg).await?;
        finish_with_optional_capture(driver.as_ref(), json!({ "launched": pkg }), capture_after, 700).await
    }
}

// ================================================================== phone_tap

#[derive(Default)]
pub struct PhoneTapTool {
    driver: Option<Arc<dyn PhoneDriver>>,
}

impl PhoneTapTool {
    pub fn new() -> Self {
        Self { driver: None }
    }

    #[cfg(test)]
    fn with_driver(driver: Arc<dyn PhoneDriver>) -> Self {
        Self { driver: Some(driver) }
    }
}

#[async_trait]
impl Tool for PhoneTapTool {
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
        "phone_tap"
    }

    fn description(&self) -> &str {
        "Tap (or long-press) an element by `element_id` (from `phone_capture`/`phone_inspect_ui`) or by raw screen \
         coordinates `(x, y)` inside `expected_package`. Automatically hands focus back if Meridian itself is in the \
         foreground; aborts if an unrelated app took focus or the phone is locked."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "expected_package": {
                    "type": "string",
                    "description": "Expected foreground Android package name."
                },
                "element_id": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "Preferred: element ID from `phone_capture` / `phone_inspect_ui` to tap at its center."
                },
                "x": { "type": "integer", "description": "Original screen X coordinate (required if `element_id` omitted)." },
                "y": { "type": "integer", "description": "Original screen Y coordinate (required if `element_id` omitted)." },
                "long_press_ms": {
                    "type": "integer",
                    "minimum": 300,
                    "maximum": 3000,
                    "description": "Optional long-press duration in milliseconds (omit for a normal tap)."
                },
                "capture_after": capture_after_property(),
                "description": description_property()
            },
            "required": ["expected_package"]
        })
    }

    fn default_permission(&self) -> Permission {
        Permission::Ask
    }

    async fn execute(&self, args: Value, context: &ToolContext) -> Result<String, String> {
        self.execute_rich(args, context).await.map(|out| out.text)
    }

    async fn execute_rich(&self, args: Value, _context: &ToolContext) -> Result<ToolOutput, String> {
        let driver = resolve_driver(&self.driver)?;
        let expected_pkg = args
            .get("expected_package")
            .and_then(Value::as_str)
            .ok_or("`expected_package` is required")?;
        let long_press_ms = args
            .get("long_press_ms")
            .and_then(Value::as_u64)
            .map(|ms| ms.clamp(300, 3000));
        let capture_after = args.get("capture_after").and_then(Value::as_bool).unwrap_or(true);

        phone_use::ensure_target_foreground(driver.as_ref(), expected_pkg).await?;

        let (x, y) = if let Some(elem_id) = args.get("element_id").and_then(Value::as_u64) {
            let max_nodes = ((elem_id as usize).saturating_add(1)).clamp(300, 1000);
            let nodes = driver.inspect_ui_tree(max_nodes, false).await?;
            phone_use::resolve_element_center(&nodes, elem_id as usize)?
        } else {
            let x = args
                .get("x")
                .and_then(Value::as_i64)
                .ok_or("either `element_id` or both `x` and `y` are required")? as i32;
            let y = args
                .get("y")
                .and_then(Value::as_i64)
                .ok_or("either `element_id` or both `x` and `y` are required")? as i32;
            (x, y)
        };

        driver.tap(x, y, long_press_ms).await?;
        finish_with_optional_capture(
            driver.as_ref(),
            json!({ "tapped_x": x, "tapped_y": y, "long_press_ms": long_press_ms }),
            capture_after,
            350,
        )
        .await
    }
}

// ================================================================ phone_swipe

#[derive(Default)]
pub struct PhoneSwipeTool {
    driver: Option<Arc<dyn PhoneDriver>>,
}

impl PhoneSwipeTool {
    pub fn new() -> Self {
        Self { driver: None }
    }

    #[cfg(test)]
    fn with_driver(driver: Arc<dyn PhoneDriver>) -> Self {
        Self { driver: Some(driver) }
    }
}

#[async_trait]
impl Tool for PhoneSwipeTool {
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
        "phone_swipe"
    }

    fn description(&self) -> &str {
        "Swipe or scroll from `(x1, y1)` to `(x2, y2)` inside `expected_package`."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "expected_package": { "type": "string", "description": "Expected foreground Android package name." },
                "x1": { "type": "integer", "description": "Start X in original screen pixels." },
                "y1": { "type": "integer", "description": "Start Y in original screen pixels." },
                "x2": { "type": "integer", "description": "End X in original screen pixels." },
                "y2": { "type": "integer", "description": "End Y in original screen pixels." },
                "duration_ms": {
                    "type": "integer",
                    "minimum": 80,
                    "maximum": 2000,
                    "description": "Gesture duration in milliseconds (default 300)."
                },
                "capture_after": capture_after_property(),
                "description": description_property()
            },
            "required": ["expected_package", "x1", "y1", "x2", "y2"]
        })
    }

    fn default_permission(&self) -> Permission {
        Permission::Ask
    }

    async fn execute(&self, args: Value, context: &ToolContext) -> Result<String, String> {
        self.execute_rich(args, context).await.map(|out| out.text)
    }

    async fn execute_rich(&self, args: Value, _context: &ToolContext) -> Result<ToolOutput, String> {
        let driver = resolve_driver(&self.driver)?;
        let expected_pkg = args
            .get("expected_package")
            .and_then(Value::as_str)
            .ok_or("`expected_package` is required")?;
        let x1 = args.get("x1").and_then(Value::as_i64).ok_or("`x1` is required")? as i32;
        let y1 = args.get("y1").and_then(Value::as_i64).ok_or("`y1` is required")? as i32;
        let x2 = args.get("x2").and_then(Value::as_i64).ok_or("`x2` is required")? as i32;
        let y2 = args.get("y2").and_then(Value::as_i64).ok_or("`y2` is required")? as i32;
        // domain-default: phone_swipe tool schema documents duration_ms=300 when omitted.
        let duration_ms = args
            .get("duration_ms")
            .and_then(Value::as_u64)
            .unwrap_or(300)
            .clamp(80, 2000);
        let capture_after = args.get("capture_after").and_then(Value::as_bool).unwrap_or(true);

        phone_use::ensure_target_foreground(driver.as_ref(), expected_pkg).await?;
        driver.swipe(x1, y1, x2, y2, duration_ms).await?;
        finish_with_optional_capture(
            driver.as_ref(),
            json!({ "swiped": [[x1, y1], [x2, y2]], "duration_ms": duration_ms }),
            capture_after,
            300,
        )
        .await
    }
}

// ============================================================ phone_type_text

#[derive(Default)]
pub struct PhoneTypeTextTool {
    driver: Option<Arc<dyn PhoneDriver>>,
}

impl PhoneTypeTextTool {
    pub fn new() -> Self {
        Self { driver: None }
    }

    #[cfg(test)]
    fn with_driver(driver: Arc<dyn PhoneDriver>) -> Self {
        Self { driver: Some(driver) }
    }
}

#[async_trait]
impl Tool for PhoneTypeTextTool {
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
        "phone_type_text"
    }

    fn description(&self) -> &str {
        "Enter UTF-8 text into the currently focused editable field inside `expected_package` \
         (using Accessibility ACTION_SET_TEXT with clipboard ACTION_PASTE fallback)."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "expected_package": { "type": "string", "description": "Expected foreground Android package name." },
                "text": { "type": "string", "description": "Text to enter." },
                "submit": { "type": "boolean", "description": "Submit / press IME action after typing (default false)." },
                "capture_after": capture_after_property(),
                "description": description_property()
            },
            "required": ["expected_package", "text"]
        })
    }

    fn default_permission(&self) -> Permission {
        Permission::Ask
    }

    async fn execute(&self, args: Value, context: &ToolContext) -> Result<String, String> {
        self.execute_rich(args, context).await.map(|out| out.text)
    }

    async fn execute_rich(&self, args: Value, _context: &ToolContext) -> Result<ToolOutput, String> {
        let driver = resolve_driver(&self.driver)?;
        let expected_pkg = args
            .get("expected_package")
            .and_then(Value::as_str)
            .ok_or("`expected_package` is required")?;
        let text = args.get("text").and_then(Value::as_str).ok_or("`text` is required")?;
        let submit = args.get("submit").and_then(Value::as_bool).unwrap_or(false);
        let capture_after = args.get("capture_after").and_then(Value::as_bool).unwrap_or(true);

        phone_use::ensure_target_foreground(driver.as_ref(), expected_pkg).await?;
        driver.type_text(text, submit).await?;
        finish_with_optional_capture(
            driver.as_ref(),
            json!({ "typed_chars": text.chars().count(), "submitted": submit }),
            capture_after,
            250,
        )
        .await
    }
}

// ============================================================ phone_press_key

#[derive(Default)]
pub struct PhonePressKeyTool {
    driver: Option<Arc<dyn PhoneDriver>>,
}

impl PhonePressKeyTool {
    pub fn new() -> Self {
        Self { driver: None }
    }

    #[cfg(test)]
    fn with_driver(driver: Arc<dyn PhoneDriver>) -> Self {
        Self { driver: Some(driver) }
    }
}

#[async_trait]
impl Tool for PhonePressKeyTool {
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
        "phone_press_key"
    }

    fn description(&self) -> &str {
        "Press a global Android navigation or system key (`back`, `home`, `recents`, `notifications`, `enter`)."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "key": {
                    "type": "string",
                    "enum": ["back", "home", "recents", "notifications", "enter"],
                    "description": "System key to dispatch."
                },
                "capture_after": capture_after_property(),
                "description": description_property()
            },
            "required": ["key"]
        })
    }

    fn default_permission(&self) -> Permission {
        Permission::Ask
    }

    async fn execute(&self, args: Value, context: &ToolContext) -> Result<String, String> {
        self.execute_rich(args, context).await.map(|out| out.text)
    }

    async fn execute_rich(&self, args: Value, _context: &ToolContext) -> Result<ToolOutput, String> {
        let driver = resolve_driver(&self.driver)?;
        let status = driver.status().await?;
        phone_use::check_device_ready(&status)?;
        let raw_key = args.get("key").and_then(Value::as_str).ok_or("`key` is required")?;
        let key = PhoneKey::parse(raw_key)?;
        let capture_after = args.get("capture_after").and_then(Value::as_bool).unwrap_or(true);
        driver.press_key(key).await?;
        finish_with_optional_capture(driver.as_ref(), json!({ "pressed": key.as_str() }), capture_after, 300).await
    }
}

/// All built-in Phone Use tools in canonical registration order.
pub fn all_tools() -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(PhoneListAppsTool::new()),
        Arc::new(PhoneCaptureTool::new()),
        Arc::new(PhoneInspectUiTool::new()),
        Arc::new(PhoneLaunchAppTool::new()),
        Arc::new(PhoneTapTool::new()),
        Arc::new(PhoneSwipeTool::new()),
        Arc::new(PhoneTypeTextTool::new()),
        Arc::new(PhonePressKeyTool::new()),
    ]
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::sync::Mutex;

    use image::codecs::png::PngEncoder;
    use image::{ColorType, ImageEncoder, Rgba, RgbaImage};

    use super::*;
    use crate::phone_use::{MERIDIAN_ANDROID_PACKAGE, PhoneAppInfo, PhoneCapture, PhoneStatus};

    type SwipeRecord = (i32, i32, i32, i32, u64);

    struct MockDriver {
        status: Mutex<PhoneStatus>,
        nodes: Vec<PhoneUiNode>,
        taps: Mutex<Vec<(i32, i32, Option<u64>)>>,
        swipes: Mutex<Vec<SwipeRecord>>,
        typed: Mutex<Vec<(String, bool)>>,
        keys: Mutex<Vec<PhoneKey>>,
        launches: Mutex<Vec<String>>,
    }

    impl MockDriver {
        fn new(fg: &str) -> Self {
            Self {
                status: Mutex::new(PhoneStatus {
                    accessibility_ready: true,
                    screen_interactive: true,
                    device_locked: false,
                    foreground_package: fg.into(),
                    screen_width: 400,
                    screen_height: 800,
                    self_package: MERIDIAN_ANDROID_PACKAGE.into(),
                }),
                nodes: vec![PhoneUiNode {
                    id: 7,
                    class_name: "android.widget.Button".into(),
                    text: "Search".into(),
                    content_desc: "Search".into(),
                    resource_id: "btn_search".into(),
                    x: 40,
                    y: 100,
                    width: 120,
                    height: 60,
                    clickable: true,
                    scrollable: false,
                    editable: false,
                    checked: false,
                    focused: false,
                }],
                taps: Mutex::new(Vec::new()),
                swipes: Mutex::new(Vec::new()),
                typed: Mutex::new(Vec::new()),
                keys: Mutex::new(Vec::new()),
                launches: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl PhoneDriver for MockDriver {
        async fn status(&self) -> Result<PhoneStatus, String> {
            Ok(self.status.lock().unwrap().clone())
        }

        async fn list_apps(&self, filter: Option<&str>) -> Result<Vec<PhoneAppInfo>, String> {
            let all = vec![
                PhoneAppInfo {
                    package_name: "com.android.settings".into(),
                    label: "Settings".into(),
                },
                PhoneAppInfo {
                    package_name: "com.tencent.mm".into(),
                    label: "WeChat".into(),
                },
            ];
            Ok(match filter {
                Some(q) => {
                    let q = q.to_ascii_lowercase();
                    all.into_iter()
                        .filter(|a| {
                            a.label.to_ascii_lowercase().contains(&q)
                                || a.package_name.to_ascii_lowercase().contains(&q)
                        })
                        .collect()
                }
                None => all,
            })
        }

        async fn capture_screen(&self, _max_width: u32) -> Result<PhoneCapture, String> {
            let img = RgbaImage::from_pixel(200, 400, Rgba([255, 255, 255, 255]));
            let mut png_bytes = Vec::new();
            PngEncoder::new(Cursor::new(&mut png_bytes))
                .write_image(&img, 200, 400, ColorType::Rgba8.into())
                .unwrap();
            Ok(PhoneCapture {
                png_bytes,
                orig_width: 400,
                orig_height: 800,
                image_width: 200,
                image_height: 400,
                foreground_package: self.status.lock().unwrap().foreground_package.clone(),
            })
        }

        async fn inspect_ui_tree(&self, _max_nodes: usize, _clickable_only: bool) -> Result<Vec<PhoneUiNode>, String> {
            Ok(self.nodes.clone())
        }

        async fn launch_app(&self, package_name: &str) -> Result<(), String> {
            self.launches.lock().unwrap().push(package_name.to_string());
            self.status.lock().unwrap().foreground_package = package_name.to_string();
            Ok(())
        }

        async fn tap(&self, x: i32, y: i32, long_press_ms: Option<u64>) -> Result<(), String> {
            self.taps.lock().unwrap().push((x, y, long_press_ms));
            Ok(())
        }

        async fn swipe(&self, x1: i32, y1: i32, x2: i32, y2: i32, duration_ms: u64) -> Result<(), String> {
            self.swipes.lock().unwrap().push((x1, y1, x2, y2, duration_ms));
            Ok(())
        }

        async fn type_text(&self, text: &str, submit: bool) -> Result<(), String> {
            self.typed.lock().unwrap().push((text.to_string(), submit));
            Ok(())
        }

        async fn press_key(&self, key: PhoneKey) -> Result<(), String> {
            self.keys.lock().unwrap().push(key);
            Ok(())
        }
    }

    fn test_ctx() -> ToolContext {
        ToolContext {
            working_directory: None,
            shell: crate::tools::ShellType::Bash,
            file_access: crate::tools::FileAccess::Roots(vec![]),
            project_id: None,
            conversation_id: None,
            turn_id: None,
            assistant_id: None,
            db: None,
            #[cfg(not(target_os = "android"))]
            sandbox_policy: crate::sandbox::CommandSandbox::UNCONFINED,
            #[cfg(not(target_os = "android"))]
            background: None,
            tool_secrets: Default::default(),
            cancel: tokio_util::sync::CancellationToken::new(),
            journal: None,
        }
    }

    #[tokio::test]
    async fn phone_capture_annotates_png_and_lists_elements() {
        let driver = Arc::new(MockDriver::new("com.android.settings"));
        let tool = PhoneCaptureTool::with_driver(driver);
        let out = tool
            .execute_rich(json!({ "annotate": true, "draw_grid": true }), &test_ctx())
            .await
            .unwrap();
        assert_eq!(out.media.len(), 1);
        let meta: Value = serde_json::from_str(&out.text).unwrap();
        assert_eq!(meta["foreground_package"], "com.android.settings");
        assert_eq!(meta["elements"].as_array().unwrap().len(), 1);
        assert_eq!(meta["elements"][0]["center_x"], 100);
        assert_eq!(meta["elements"][0]["center_y"], 130);
    }

    #[tokio::test]
    async fn phone_tap_restores_from_meridian_self_and_refuses_third_party() {
        // When Meridian itself is in foreground, tapping target package restores it first.
        let driver = Arc::new(MockDriver::new(MERIDIAN_ANDROID_PACKAGE));
        let tap = PhoneTapTool::with_driver(driver.clone());
        let res = tap
            .execute(
                json!({ "expected_package": "com.tencent.mm", "element_id": 7 }),
                &test_ctx(),
            )
            .await
            .unwrap();
        let val: Value = serde_json::from_str(&res).unwrap();
        assert_eq!(val["tapped_x"], 100);
        assert_eq!(val["tapped_y"], 130);
        assert_eq!(driver.launches.lock().unwrap().as_slice(), ["com.tencent.mm"]);
        assert_eq!(driver.taps.lock().unwrap().as_slice(), [(100, 130, None)]);

        // When an unrelated third-party app owns foreground, refuse loudly.
        let stolen = Arc::new(MockDriver::new("com.android.incallui"));
        let tap_stolen = PhoneTapTool::with_driver(stolen.clone());
        let err = tap_stolen
            .execute(
                json!({ "expected_package": "com.tencent.mm", "element_id": 7 }),
                &test_ctx(),
            )
            .await
            .unwrap_err();
        assert!(err.contains("Foreground app mismatch"), "{err}");
        assert!(stolen.taps.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn phone_list_launch_swipe_type_and_key_work_end_to_end() {
        let driver = Arc::new(MockDriver::new("com.android.settings"));
        let ctx = test_ctx();

        let listed: Value = serde_json::from_str(
            &PhoneListAppsTool::with_driver(driver.clone())
                .execute(json!({ "filter": "wechat" }), &ctx)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(listed["count"], 1);

        let inspected: Value = serde_json::from_str(
            &PhoneInspectUiTool::with_driver(driver.clone())
                .execute(json!({ "clickable_only": true }), &ctx)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(inspected["count"], 1);

        PhoneLaunchAppTool::with_driver(driver.clone())
            .execute(json!({ "package_name": "com.tencent.mm" }), &ctx)
            .await
            .unwrap();
        PhoneSwipeTool::with_driver(driver.clone())
            .execute(
                json!({ "expected_package": "com.tencent.mm", "x1": 200, "y1": 600, "x2": 200, "y2": 200 }),
                &ctx,
            )
            .await
            .unwrap();
        PhoneTypeTextTool::with_driver(driver.clone())
            .execute(
                json!({ "expected_package": "com.tencent.mm", "text": "你好", "submit": true }),
                &ctx,
            )
            .await
            .unwrap();
        PhonePressKeyTool::with_driver(driver.clone())
            .execute(json!({ "key": "back" }), &ctx)
            .await
            .unwrap();

        assert_eq!(driver.swipes.lock().unwrap().len(), 1);
        assert_eq!(driver.typed.lock().unwrap().as_slice(), [("你好".to_string(), true)]);
        assert_eq!(driver.keys.lock().unwrap().as_slice(), [PhoneKey::Back]);
    }

    #[tokio::test]
    async fn phone_tap_capture_after_attaches_post_action_screenshot_and_elements() {
        let driver = Arc::new(MockDriver::new("com.tencent.mm"));
        let ctx = test_ctx();
        // Default capture_after is now true (omitted in args).
        let out = PhoneTapTool::with_driver(driver.clone())
            .execute_rich(
                json!({
                    "expected_package": "com.tencent.mm",
                    "element_id": 7,
                }),
                &ctx,
            )
            .await
            .unwrap();
        let parsed: Value = serde_json::from_str(&out.text).unwrap();
        assert_eq!(parsed["tapped_x"], 100);
        assert_eq!(parsed["tapped_y"], 130);
        assert_eq!(parsed["post_capture"]["foreground_package"], "com.tencent.mm");
        assert_eq!(parsed["post_capture"]["elements"].as_array().unwrap().len(), 1);
        assert_eq!(out.media.len(), 1);

        // Explicit capture_after=false omits post-action screenshot.
        let quiet = PhoneTapTool::with_driver(driver)
            .execute_rich(
                json!({
                    "expected_package": "com.tencent.mm",
                    "element_id": 7,
                    "capture_after": false,
                }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(quiet.media.is_empty());
    }
}
