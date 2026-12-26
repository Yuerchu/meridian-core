//! Platform-neutral Phone Use driver contract and safety guards.
//!
//! Backends plug into [`register_driver`]:
//! - Android on-device (`MeridianA11yService` via JNI in the Tauri shell)
//! - Future Shizuku/Root `VirtualDisplay` driver (M3)
//! - Future desktop ADB driver
//!
//! Safety rails mirror `computer_use.rs`:
//! 1. Screen-off / lockscreen fail-closed check before every mutating action.
//! 2. Foreground package guard (`classify_phone_foreground`): if Meridian's own
//!    package currently holds foreground (e.g. user approved from the app),
//!    automatically bring the verified target package back; if an unrelated
//!    third-party app (incoming call, system dialog) took focus, fail closed.

use std::sync::{Arc, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::som_annotator::{SomElement, SomRole};

/// Default package name for Meridian's Android shell.
pub const MERIDIAN_ANDROID_PACKAGE: &str = "cn.yuxiaoqiu.meridian";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhoneStatus {
    pub accessibility_ready: bool,
    pub screen_interactive: bool,
    pub device_locked: bool,
    pub foreground_package: String,
    pub screen_width: u32,
    pub screen_height: u32,
    pub self_package: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhoneAppInfo {
    pub package_name: String,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhoneUiNode {
    pub id: usize,
    pub class_name: String,
    pub text: String,
    pub content_desc: String,
    pub resource_id: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub clickable: bool,
    pub scrollable: bool,
    pub editable: bool,
    pub checked: bool,
    pub focused: bool,
}

impl PhoneUiNode {
    pub fn som_role(&self) -> SomRole {
        if self.editable {
            SomRole::Editable
        } else if self.clickable {
            SomRole::Clickable
        } else if self.scrollable {
            SomRole::Scrollable
        } else {
            SomRole::Other
        }
    }

    pub fn to_som_element(&self) -> SomElement {
        SomElement {
            id: self.id,
            x: self.x,
            y: self.y,
            width: self.width,
            height: self.height,
            role: self.som_role(),
        }
    }

    pub fn center(&self) -> (i32, i32) {
        (self.x + self.width / 2, self.y + self.height / 2)
    }
}

#[derive(Debug, Clone)]
pub struct PhoneCapture {
    pub png_bytes: Vec<u8>,
    pub orig_width: u32,
    pub orig_height: u32,
    pub image_width: u32,
    pub image_height: u32,
    pub foreground_package: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PhoneKey {
    Back,
    Home,
    Recents,
    Notifications,
    Enter,
}

impl PhoneKey {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "back" => Ok(Self::Back),
            "home" => Ok(Self::Home),
            "recents" => Ok(Self::Recents),
            "notifications" => Ok(Self::Notifications),
            "enter" => Ok(Self::Enter),
            other => Err(format!(
                "invalid phone key `{other}` (expected back, home, recents, notifications, or enter)"
            )),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Back => "back",
            Self::Home => "home",
            Self::Recents => "recents",
            Self::Notifications => "notifications",
            Self::Enter => "enter",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PhoneForegroundPlan {
    /// Expected package is already in the foreground.
    AlreadyTarget,
    /// Meridian itself holds foreground (e.g. user approved from the app);
    /// safe to hand focus back to the expected package automatically.
    RestoreFromSelf,
    /// Another third-party app took foreground — fail closed.
    RefuseThirdParty,
}

pub fn classify_phone_foreground(current_pkg: &str, expected_pkg: &str, self_pkg: &str) -> PhoneForegroundPlan {
    let current = current_pkg.trim();
    let expected = expected_pkg.trim();
    let own = self_pkg.trim();
    if !expected.is_empty() && current.eq_ignore_ascii_case(expected) {
        PhoneForegroundPlan::AlreadyTarget
    } else if !current.is_empty() && !own.is_empty() && current.eq_ignore_ascii_case(own) {
        PhoneForegroundPlan::RestoreFromSelf
    } else {
        PhoneForegroundPlan::RefuseThirdParty
    }
}

pub fn check_device_ready(status: &PhoneStatus) -> Result<(), String> {
    if !status.accessibility_ready {
        return Err(
            "Phone Use accessibility service is not enabled. Ask the user to enable Meridian Accessibility Service in Android Settings."
                .into(),
        );
    }
    if !status.screen_interactive {
        return Err("Phone screen is off; refusing blind GUI automation.".into());
    }
    if status.device_locked {
        return Err("Phone is locked (keyguard active); refusing GUI automation on lock screen.".into());
    }
    Ok(())
}

pub fn resolve_element_center(nodes: &[PhoneUiNode], element_id: usize) -> Result<(i32, i32), String> {
    let node = nodes.iter().find(|n| n.id == element_id).ok_or_else(|| {
        format!("UI element id={element_id} not found on current screen; re-run phone_capture or phone_inspect_ui.")
    })?;
    if node.width <= 0 || node.height <= 0 {
        return Err(format!(
            "UI element id={element_id} has zero visible bounds ({}x{}).",
            node.width, node.height
        ));
    }
    Ok(node.center())
}

/// Find the tightest visible UI node containing `(x, y)` for driver-verified
/// approval review. Prefers interactive or labelled nodes when bounding boxes
/// have identical area.
pub fn hit_test_element(nodes: &[PhoneUiNode], x: i32, y: i32) -> Option<&PhoneUiNode> {
    nodes
        .iter()
        .filter(|n| {
            n.width > 0
                && n.height > 0
                && x >= n.x
                && x < n.x.saturating_add(n.width)
                && y >= n.y
                && y < n.y.saturating_add(n.height)
        })
        .min_by_key(|n| {
            let area = (n.width as i64).saturating_mul(n.height as i64);
            let interactive_rank = if n.clickable || n.editable { 0 } else { 1 };
            let label_rank = if !n.text.is_empty() || !n.content_desc.is_empty() || !n.resource_id.is_empty() {
                0
            } else {
                1
            };
            (area, interactive_rank, label_rank)
        })
}

/// Locate the currently focused editable control (or the sole editable control
/// on screen) so Auto-Review can inspect where `phone_type_text` will land.
pub fn focused_editable_node(nodes: &[PhoneUiNode]) -> Option<&PhoneUiNode> {
    if let Some(node) = nodes.iter().find(|n| n.focused && n.editable) {
        return Some(node);
    }
    if let Some(node) = nodes.iter().find(|n| n.focused) {
        return Some(node);
    }
    let mut editables = nodes.iter().filter(|n| n.editable);
    let first = editables.next()?;
    if editables.next().is_none() { Some(first) } else { None }
}

fn node_summary_json(node: &PhoneUiNode) -> serde_json::Value {
    serde_json::json!({
        "id": node.id,
        "class_name": node.class_name,
        "text": node.text,
        "content_desc": node.content_desc,
        "resource_id": node.resource_id,
        "bounds": { "x": node.x, "y": node.y, "width": node.width, "height": node.height },
        "clickable": node.clickable,
        "editable": node.editable,
        "focused": node.focused,
    })
}

/// Query the live `PhoneDriver` for OS-verified target metadata right before
/// `AutoReviewed` evaluates a `phone_*` tool call.
///
/// Always fails loud (`status: "unavailable"`) when the driver cannot inspect
/// the screen so the reviewer never mistakes missing evidence for safety.
pub async fn inspect_target_for_review(
    driver: &dyn PhoneDriver,
    tool_name: &str,
    args: &serde_json::Value,
) -> serde_json::Value {
    let status = match driver.status().await {
        Ok(s) => s,
        Err(error) => {
            return serde_json::json!({
                "status": "unavailable",
                "reason": error,
            });
        }
    };

    let mut out = serde_json::json!({
        "status": "verified",
        "foreground_package": status.foreground_package,
        "screen_interactive": status.screen_interactive,
        "device_locked": status.device_locked,
    });

    match tool_name {
        "phone_tap" => {
            // domain-default: bounded live UI tree slice for review hit-testing when phone_tap uses raw (x, y).
            let inspect_limit = args
                .get("element_id")
                .and_then(serde_json::Value::as_u64)
                .map(|id| (id as usize).saturating_add(1).clamp(160, 400))
                .unwrap_or(180);
            match driver.inspect_ui_tree(inspect_limit, false).await {
                Ok(nodes) => {
                    let matched = if let Some(elem_id) = args.get("element_id").and_then(serde_json::Value::as_u64) {
                        nodes.iter().find(|n| n.id == elem_id as usize)
                    } else if let (Some(x), Some(y)) = (
                        args.get("x").and_then(serde_json::Value::as_i64),
                        args.get("y").and_then(serde_json::Value::as_i64),
                    ) {
                        hit_test_element(&nodes, x as i32, y as i32)
                    } else {
                        None
                    };
                    out["target_element"] = match matched {
                        Some(node) => node_summary_json(node),
                        None => serde_json::Value::Null,
                    };
                }
                Err(error) => {
                    out["status"] = serde_json::json!("unavailable");
                    out["reason"] = serde_json::json!(error);
                }
            }
        }
        "phone_type_text" => {
            out["submit"] = serde_json::json!(args.get("submit").and_then(serde_json::Value::as_bool).unwrap_or(false));
            match driver.inspect_ui_tree(160, false).await {
                Ok(nodes) => {
                    out["focused_element"] = match focused_editable_node(&nodes) {
                        Some(node) => node_summary_json(node),
                        None => serde_json::Value::Null,
                    };
                }
                Err(error) => {
                    out["status"] = serde_json::json!("unavailable");
                    out["reason"] = serde_json::json!(error);
                }
            }
        }
        "phone_launch_app" => {
            if let Some(pkg) = args.get("package_name").and_then(serde_json::Value::as_str) {
                out["requested_package"] = serde_json::json!(pkg);
                if let Ok(apps) = driver.list_apps(Some(pkg)).await
                    && let Some(app) = apps.iter().find(|a| a.package_name.eq_ignore_ascii_case(pkg))
                {
                    out["app_label"] = serde_json::json!(app.label);
                }
            }
        }
        _ => {}
    }

    out
}

#[async_trait]
pub trait PhoneDriver: Send + Sync {
    async fn status(&self) -> Result<PhoneStatus, String>;
    async fn list_apps(&self, filter: Option<&str>) -> Result<Vec<PhoneAppInfo>, String>;
    async fn capture_screen(&self, max_width: u32) -> Result<PhoneCapture, String>;
    async fn inspect_ui_tree(&self, max_nodes: usize, clickable_only: bool) -> Result<Vec<PhoneUiNode>, String>;
    async fn launch_app(&self, package_name: &str) -> Result<(), String>;
    async fn tap(&self, x: i32, y: i32, long_press_ms: Option<u64>) -> Result<(), String>;
    async fn swipe(&self, x1: i32, y1: i32, x2: i32, y2: i32, duration_ms: u64) -> Result<(), String>;
    async fn type_text(&self, text: &str, submit: bool) -> Result<(), String>;
    async fn press_key(&self, key: PhoneKey) -> Result<(), String>;
}

/// Verify device readiness and foreground package before any mutating phone
/// action. Hands focus back automatically if Meridian itself holds foreground;
/// refuses loudly if any third-party app took focus.
pub async fn ensure_target_foreground(driver: &dyn PhoneDriver, expected_package: &str) -> Result<PhoneStatus, String> {
    let expected = expected_package.trim();
    if expected.is_empty() {
        return Err("`expected_package` must be a non-empty Android package name.".into());
    }
    let status = driver.status().await?;
    check_device_ready(&status)?;
    let self_pkg = if status.self_package.trim().is_empty() {
        MERIDIAN_ANDROID_PACKAGE
    } else {
        status.self_package.as_str()
    };

    match classify_phone_foreground(&status.foreground_package, expected, self_pkg) {
        PhoneForegroundPlan::AlreadyTarget => Ok(status),
        PhoneForegroundPlan::RestoreFromSelf => {
            driver.launch_app(expected).await?;
            for _ in 0..8 {
                tokio::time::sleep(Duration::from_millis(60)).await;
                let latest = driver.status().await?;
                check_device_ready(&latest)?;
                if latest.foreground_package.trim().eq_ignore_ascii_case(expected) {
                    return Ok(latest);
                }
            }
            let latest = driver.status().await?;
            Err(format!(
                "Failed to restore `{expected}` to foreground from Meridian; active package is `{}`.",
                latest.foreground_package
            ))
        }
        PhoneForegroundPlan::RefuseThirdParty => Err(format!(
            "Foreground app mismatch: expected `{expected}`, but active package is `{}`. \
             Switch to or launch `{expected}` explicitly before interacting.",
            status.foreground_package
        )),
    }
}

static REGISTERED_DRIVER: RwLock<Option<Arc<dyn PhoneDriver>>> = RwLock::new(None);

/// Register the active platform `PhoneDriver` (called by the Android shell
/// during bootstrap, or swapped when switching to a Shizuku/ADB driver).
pub fn register_driver(driver: Arc<dyn PhoneDriver>) {
    if let Ok(mut guard) = REGISTERED_DRIVER.write() {
        *guard = Some(driver);
    }
}

pub fn current_driver() -> Result<Arc<dyn PhoneDriver>, String> {
    REGISTERED_DRIVER
        .read()
        .map_err(|_| "PhoneDriver registry lock poisoned".to_string())?
        .clone()
        .ok_or_else(|| "Phone Use driver is not registered on this platform.".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ready_status(fg: &str) -> PhoneStatus {
        PhoneStatus {
            accessibility_ready: true,
            screen_interactive: true,
            device_locked: false,
            foreground_package: fg.into(),
            screen_width: 1080,
            screen_height: 2400,
            self_package: MERIDIAN_ANDROID_PACKAGE.into(),
        }
    }

    #[test]
    fn classify_phone_foreground_distinguishes_target_self_and_third_party() {
        assert_eq!(
            classify_phone_foreground("com.tencent.mm", "com.tencent.mm", MERIDIAN_ANDROID_PACKAGE),
            PhoneForegroundPlan::AlreadyTarget
        );
        assert_eq!(
            classify_phone_foreground(MERIDIAN_ANDROID_PACKAGE, "com.tencent.mm", MERIDIAN_ANDROID_PACKAGE),
            PhoneForegroundPlan::RestoreFromSelf
        );
        assert_eq!(
            classify_phone_foreground("com.android.incallui", "com.tencent.mm", MERIDIAN_ANDROID_PACKAGE),
            PhoneForegroundPlan::RefuseThirdParty
        );
        assert_eq!(
            classify_phone_foreground("", "com.tencent.mm", MERIDIAN_ANDROID_PACKAGE),
            PhoneForegroundPlan::RefuseThirdParty
        );
    }

    #[test]
    fn check_device_ready_fails_closed_on_missing_a11y_screen_off_or_lockscreen() {
        assert!(check_device_ready(&ready_status("com.tencent.mm")).is_ok());

        let mut no_a11y = ready_status("com.tencent.mm");
        no_a11y.accessibility_ready = false;
        assert!(check_device_ready(&no_a11y).unwrap_err().contains("accessibility"));

        let mut screen_off = ready_status("com.tencent.mm");
        screen_off.screen_interactive = false;
        assert!(check_device_ready(&screen_off).unwrap_err().contains("screen is off"));

        let mut locked = ready_status("com.tencent.mm");
        locked.device_locked = true;
        assert!(check_device_ready(&locked).unwrap_err().contains("locked"));
    }

    #[test]
    fn resolve_element_center_computes_midpoint_and_rejects_missing_or_empty() {
        let nodes = vec![
            PhoneUiNode {
                id: 3,
                class_name: "android.widget.Button".into(),
                text: "Send".into(),
                content_desc: String::new(),
                resource_id: "send_btn".into(),
                x: 100,
                y: 200,
                width: 80,
                height: 40,
                clickable: true,
                scrollable: false,
                editable: false,
                checked: false,
                focused: false,
            },
            PhoneUiNode {
                id: 4,
                class_name: "android.view.View".into(),
                text: String::new(),
                content_desc: String::new(),
                resource_id: String::new(),
                x: 0,
                y: 0,
                width: 0,
                height: 0,
                clickable: false,
                scrollable: false,
                editable: false,
                checked: false,
                focused: false,
            },
        ];
        assert_eq!(resolve_element_center(&nodes, 3).unwrap(), (140, 220));
        assert!(resolve_element_center(&nodes, 4).is_err());
        assert!(resolve_element_center(&nodes, 99).is_err());
    }

    #[test]
    fn phone_key_parse_is_strict() {
        for (raw, expected) in [
            ("back", PhoneKey::Back),
            ("HOME", PhoneKey::Home),
            ("recents", PhoneKey::Recents),
            ("notifications", PhoneKey::Notifications),
            ("enter", PhoneKey::Enter),
        ] {
            assert_eq!(PhoneKey::parse(raw).unwrap(), expected);
        }
        assert!(PhoneKey::parse("power").is_err());
    }

    #[test]
    fn hit_test_picks_tightest_containing_node() {
        let nodes = vec![
            PhoneUiNode {
                id: 0,
                class_name: "FrameLayout".into(),
                text: String::new(),
                content_desc: String::new(),
                resource_id: "root".into(),
                x: 0,
                y: 0,
                width: 1080,
                height: 2400,
                clickable: false,
                scrollable: false,
                editable: false,
                checked: false,
                focused: false,
            },
            PhoneUiNode {
                id: 1,
                class_name: "Button".into(),
                text: "确认支付".into(),
                content_desc: String::new(),
                resource_id: "btn_pay".into(),
                x: 100,
                y: 2000,
                width: 880,
                height: 120,
                clickable: true,
                scrollable: false,
                editable: false,
                checked: false,
                focused: false,
            },
        ];
        let hit = hit_test_element(&nodes, 500, 2050).expect("should hit pay button");
        assert_eq!(hit.id, 1);
        assert_eq!(hit.text, "确认支付");
        assert_eq!(hit_test_element(&nodes, 500, 500).unwrap().id, 0);
    }
}
