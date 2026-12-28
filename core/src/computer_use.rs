//! Pure-Rust native Windows desktop automation driver for Computer Use.
//!
//! Built directly on official Microsoft Win32 and UI Automation COM APIs
//! (`windows-sys` / `windows`, MIT/Apache-2.0):
//! - Background window capture via `PrintWindow(PW_RENDERFULLCONTENT)` so the
//!   model can see occluded windows without stealing focus.
//! - Semantic accessibility inspection via `IUIAutomation` so Electron/desktop
//!   apps (e.g. Feishu / Lark) expose structured buttons and inputs rather than
//!   requiring blind pixel guessing.
//! - Clipboard-backed UTF-16 paste (`CF_UNICODETEXT` + `Ctrl+V`) for lossless
//!   CJK/emoji/multiline text entry.
//! - Hard safety rails before every mutating action:
//!   1. Interactive desktop check (`OpenInputDesktop` rejects lock screen /
//!      Winlogon / UAC desktops loudly instead of clicking blind).
//!   2. Physical kill switch (cursor in top-left 3x3 corner or Ctrl+Shift+Esc).
//!   3. User-input yield gate (wait for mouse buttons to release after clicking
//!      Approve, yield if the user is actively moving the cursor, and restore
//!      the pointer afterwards).
//!   4. Foreground `HWND` + process-name guard: if Meridian's own process owns
//!      foreground (because the user just approved a tool card), atomically
//!      hand foreground back to the verified target window; if any third-party
//!      window owns foreground, fail closed immediately.

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, OnceLock, RwLock};

use serde::{Deserialize, Serialize};

/// Execution mode for desktop Computer Use mutating tools.
///
/// - `Background`: operates on occluded/unfocused windows via `PrintWindow`,
///   Windows UI Automation Control Patterns (`Invoke`/`Toggle`/`SelectionItem`/
///   `ExpandCollapse`/`Value`/`Scroll`/`LegacyIAccessible`), and `PostMessageW`
///   fallback — never moving the physical cursor or stealing foreground focus.
/// - `Foreground`: activates the verified target window and injects hardware
///   input via `SendInput` (with user-cursor yield and pointer feedback overlay).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComputerUseMode {
    Background,
    Foreground,
}

impl ComputerUseMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Background => "background",
            Self::Foreground => "foreground",
        }
    }

    pub fn from_preference(raw: Option<&str>) -> Self {
        match raw.map(str::trim) {
            Some("foreground") => Self::Foreground,
            _ => Self::Background,
        }
    }
}

static DEFAULT_EXECUTION_MODE: AtomicU8 = AtomicU8::new(0); // 0 = Background, 1 = Foreground

pub fn set_default_execution_mode(mode: ComputerUseMode) {
    let val = match mode {
        ComputerUseMode::Background => 0,
        ComputerUseMode::Foreground => 1,
    };
    DEFAULT_EXECUTION_MODE.store(val, Ordering::Relaxed);
}

pub fn default_execution_mode() -> ComputerUseMode {
    match DEFAULT_EXECUTION_MODE.load(Ordering::Relaxed) {
        1 => ComputerUseMode::Foreground,
        _ => ComputerUseMode::Background,
    }
}

/// Visual pointer feedback event emitted before/during foreground synthetic
/// mouse actions so the shell can draw a non-interactive ripple indicator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointerFeedbackKind {
    Click,
    DoubleClick,
    RightClick,
    Scroll,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PointerFeedbackEvent {
    pub kind: PointerFeedbackKind,
    pub screen_x: i32,
    pub screen_y: i32,
    pub delta_y: i32,
}

type PointerFeedbackHook = Arc<dyn Fn(PointerFeedbackEvent) + Send + Sync>;
static POINTER_FEEDBACK_HOOK: OnceLock<RwLock<Option<PointerFeedbackHook>>> = OnceLock::new();

pub fn set_pointer_feedback_hook(hook: Option<PointerFeedbackHook>) {
    let lock = POINTER_FEEDBACK_HOOK.get_or_init(|| RwLock::new(None));
    if let Ok(mut guard) = lock.write() {
        *guard = hook;
    }
}

#[cfg(windows)]
pub(crate) fn emit_pointer_feedback(event: PointerFeedbackEvent) {
    if let Some(lock) = POINTER_FEEDBACK_HOOK.get()
        && let Ok(guard) = lock.read()
        && let Some(hook) = guard.as_ref()
    {
        hook(event);
    }
}

/// Installed desktop application entry discovered from Windows Start Menu
/// shortcuts or well-known system applets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InstalledApp {
    pub name: String,
    pub target_path: String,
}

/// Outcome of a click operation (either background UIA/PostMessage or foreground SendInput).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ClickOutcome {
    pub screen_x: i32,
    pub screen_y: i32,
    pub execution_mode: ComputerUseMode,
    pub method: String,
}

/// Outcome of a text-entry operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TypeOutcome {
    pub typed_chars: usize,
    pub submitted_enter: bool,
    pub execution_mode: ComputerUseMode,
    pub method: String,
}

/// Outcome of a scroll operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ScrollOutcome {
    pub scrolled_notches: i32,
    pub execution_mode: ComputerUseMode,
    pub method: String,
}

/// Metadata describing one visible top-level window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WindowInfo {
    pub hwnd: i64,
    pub pid: u32,
    pub process_name: String,
    pub title: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub dpi: u32,
    pub is_foreground: bool,
    pub is_minimized: bool,
}

/// Output of `capture_window`: PNG bytes plus coordinate metadata so callers
/// can map points accurately even when high-DPI captures are downscaled.
#[derive(Debug, Clone)]
pub struct CaptureResult {
    pub png_bytes: Vec<u8>,
    pub orig_width: u32,
    pub orig_height: u32,
    pub image_width: u32,
    pub image_height: u32,
    pub window_x: i32,
    pub window_y: i32,
}

/// One pruned UI Automation node in a window's control tree.
#[derive(Debug, Clone, Serialize)]
pub struct UiNode {
    pub index: usize,
    pub depth: usize,
    pub control_type: String,
    pub name: String,
    pub automation_id: String,
    pub class_name: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub is_enabled: bool,
    pub is_offscreen: bool,
    pub patterns: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoordSpace {
    Window,
    Screen,
}

#[cfg(any(target_os = "windows", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ForegroundPlan {
    /// Target window is already in the foreground.
    AlreadyTarget,
    /// Meridian itself holds foreground (e.g. user just clicked Approve); safe
    /// to hand focus back to the verified target window.
    RestoreFromSelf,
    /// Another third-party window holds foreground — refuse loudly.
    RefuseThirdParty,
}

#[cfg(any(target_os = "windows", test))]
pub(crate) fn classify_foreground(fg_hwnd: i64, fg_pid: u32, target_hwnd: i64, self_pid: u32) -> ForegroundPlan {
    if fg_hwnd == target_hwnd {
        ForegroundPlan::AlreadyTarget
    } else if fg_hwnd != 0 && fg_pid == self_pid {
        ForegroundPlan::RestoreFromSelf
    } else {
        ForegroundPlan::RefuseThirdParty
    }
}

#[cfg(any(target_os = "windows", test))]
pub(crate) fn cursor_moved_beyond(a: (i32, i32), b: (i32, i32), threshold_px: i32) -> bool {
    (a.0 - b.0).abs() > threshold_px || (a.1 - b.1).abs() > threshold_px
}

#[cfg(target_os = "windows")]
mod win {
    use std::ffi::OsString;
    use std::io::Cursor;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use image::codecs::png::PngEncoder;
    use image::{ColorType, ImageEncoder, RgbaImage};
    use windows::Win32::Foundation::HWND as WinHwnd;
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
    };
    use windows::Win32::UI::Accessibility::{
        CUIAutomation, ExpandCollapseState_Expanded, IUIAutomation, IUIAutomationElement,
        IUIAutomationExpandCollapsePattern, IUIAutomationInvokePattern, IUIAutomationLegacyIAccessiblePattern,
        IUIAutomationScrollPattern, IUIAutomationSelectionItemPattern, IUIAutomationTogglePattern,
        IUIAutomationTreeWalker, IUIAutomationValuePattern, ScrollAmount_LargeDecrement, ScrollAmount_LargeIncrement,
        ScrollAmount_NoAmount, ScrollAmount_SmallDecrement, ScrollAmount_SmallIncrement, UIA_ExpandCollapsePatternId,
        UIA_InvokePatternId, UIA_LegacyIAccessiblePatternId, UIA_ScrollPatternId, UIA_SelectionItemPatternId,
        UIA_TogglePatternId, UIA_ValuePatternId,
    };
    use windows::core::BSTR;
    use windows_sys::Win32::Foundation::{BOOL, CloseHandle, HWND, LPARAM, POINT, RECT, WPARAM};
    use windows_sys::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DIB_RGB_COLORS,
        DeleteDC, DeleteObject, GetDC, GetDIBits, HDC, RGBQUAD, ReleaseDC, SRCCOPY, ScreenToClient, SelectObject,
    };
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, SetClipboardData,
    };
    use windows_sys::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
    use windows_sys::Win32::System::StationsAndDesktops::{
        CloseDesktop, GetUserObjectInformationW, OpenInputDesktop, UOI_NAME,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcessId, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    };
    use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_KEYUP,
        MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
        MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL,
        MOUSEINPUT, SendInput, VIRTUAL_KEY, VK_BACK, VK_CONTROL, VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_HOME,
        VK_LBUTTON, VK_LEFT, VK_MBUTTON, VK_MENU, VK_NEXT, VK_PRIOR, VK_RBUTTON, VK_RETURN, VK_RIGHT, VK_SHIFT,
        VK_SPACE, VK_TAB, VK_UP,
    };
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CWP_SKIPINVISIBLE, ChildWindowFromPointEx, EnumWindows, GetCursorPos, GetForegroundWindow, GetSystemMetrics,
        GetWindowRect, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, HWND_BOTTOM, IsIconic, IsWindow,
        IsWindowVisible, PostMessageW, SM_CXSCREEN, SM_CXVIRTUALSCREEN, SM_CYSCREEN, SM_CYVIRTUALSCREEN,
        SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SW_RESTORE, SW_SHOWNOACTIVATE, SW_SHOWNORMAL, SWP_NOACTIVATE, SWP_NOMOVE,
        SWP_NOSIZE, SetCursorPos, SetForegroundWindow, SetWindowPos, ShowWindow, WM_KEYDOWN, WM_KEYUP,
        WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEWHEEL, WM_RBUTTONDOWN,
        WM_RBUTTONUP,
    };

    #[link(name = "user32")]
    unsafe extern "system" {
        fn PrintWindow(hwnd: HWND, hdcblt: HDC, nflags: u32) -> BOOL;
    }

    const PW_RENDERFULLCONTENT: u32 = 0x0000_0002;
    const MK_LBUTTON: WPARAM = 0x0001;
    const MK_RBUTTON: WPARAM = 0x0002;
    const MK_MBUTTON: WPARAM = 0x0010;

    use super::{
        CaptureResult, ClickOutcome, ComputerUseMode, CoordSpace, ForegroundPlan, InstalledApp, MouseButton,
        PointerFeedbackEvent, PointerFeedbackKind, ScrollOutcome, TypeOutcome, UiNode, WindowInfo, classify_foreground,
        cursor_moved_beyond, emit_pointer_feedback,
    };

    const CF_UNICODETEXT: u32 = 13;
    const DESKTOP_READOBJECTS: u32 = 0x0001;
    const MOUSE_IDLE_THRESHOLD_PX: i32 = 4;

    /// Fail closed when the interactive desktop is locked (Winlogon) or UAC.
    pub fn check_desktop_interactive() -> Result<(), String> {
        unsafe {
            let hdesk = OpenInputDesktop(0, 0, DESKTOP_READOBJECTS);
            if hdesk == 0 {
                return Err(
                    "Desktop is locked or on a secure desktop; GUI automation is unavailable \
                     (for unattended Lark messaging, use `lark-cli` API instead)."
                        .into(),
                );
            }
            let mut buf = [0u16; 128];
            let mut needed: u32 = 0;
            let ok = GetUserObjectInformationW(
                hdesk as _,
                UOI_NAME,
                buf.as_mut_ptr() as _,
                (buf.len() * 2) as u32,
                &mut needed,
            );
            CloseDesktop(hdesk);
            if ok == 0 {
                return Err("Could not query current Windows desktop name; refusing GUI action.".into());
            }
            let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            let name = String::from_utf16_lossy(&buf[..len]);
            if !name.eq_ignore_ascii_case("Default") {
                return Err(format!(
                    "Current desktop is `{name}` (locked/secure), not `Default`; GUI automation refused."
                ));
            }
            Ok(())
        }
    }

    /// Physical kill switch: abort if mouse is slammed into top-left (0..=2, 0..=2)
    /// or Ctrl+Shift+Esc is held.
    pub fn check_kill_switch() -> Result<(), String> {
        unsafe {
            let mut pt = POINT { x: 100, y: 100 };
            if GetCursorPos(&mut pt) != 0 && pt.x <= 2 && pt.y <= 2 && pt.x >= 0 && pt.y >= 0 {
                return Err("Computer Use aborted by physical kill switch (mouse cursor in top-left corner).".into());
            }
            let ctrl = (GetAsyncKeyState(VK_CONTROL as i32) as u16 & 0x8000) != 0;
            let shift = (GetAsyncKeyState(VK_SHIFT as i32) as u16 & 0x8000) != 0;
            let esc = (GetAsyncKeyState(VK_ESCAPE as i32) as u16 & 0x8000) != 0;
            if ctrl && shift && esc {
                return Err("Computer Use aborted by physical kill switch (Ctrl+Shift+Esc).".into());
            }
            Ok(())
        }
    }

    fn process_name_for_pid(pid: u32) -> String {
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle == 0 {
                return String::new();
            }
            let mut buf = [0u16; 512];
            let mut len = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut len);
            CloseHandle(handle);
            if ok == 0 || len == 0 {
                return String::new();
            }
            let os = OsString::from_wide(&buf[..len as usize]);
            Path::new(&os)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        }
    }

    fn window_title(hwnd: HWND) -> String {
        unsafe {
            let len = GetWindowTextLengthW(hwnd);
            if len <= 0 {
                return String::new();
            }
            let mut buf = vec![0u16; (len as usize) + 1];
            let copied = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
            if copied <= 0 {
                return String::new();
            }
            String::from_utf16_lossy(&buf[..copied as usize])
        }
    }

    fn window_pid(hwnd: HWND) -> u32 {
        unsafe {
            let mut pid: u32 = 0;
            GetWindowThreadProcessId(hwnd, &mut pid);
            pid
        }
    }

    /// Wait briefly for mouse buttons to be released (e.g. right after the user
    /// clicks Approve in Meridian) so injected input never collides with a held
    /// button and turns a click into an accidental drag.
    fn wait_mouse_buttons_released() -> Result<(), String> {
        for _ in 0..27 {
            check_kill_switch()?;
            unsafe {
                let left = (GetAsyncKeyState(VK_LBUTTON as i32) as u16 & 0x8000) != 0;
                let right = (GetAsyncKeyState(VK_RBUTTON as i32) as u16 & 0x8000) != 0;
                let middle = (GetAsyncKeyState(VK_MBUTTON as i32) as u16 & 0x8000) != 0;
                if !left && !right && !middle {
                    return Ok(());
                }
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        Err("User mouse button is still held; Computer Use yielded instead of competing for input.".into())
    }

    fn current_cursor_pos() -> Result<(i32, i32), String> {
        unsafe {
            let mut pt = POINT { x: 0, y: 0 };
            if GetCursorPos(&mut pt) == 0 {
                return Err("GetCursorPos failed.".into());
            }
            Ok((pt.x, pt.y))
        }
    }

    /// Confirm the user is not actively moving the mouse before warping the
    /// cursor, returning the resting coordinates so we can restore them after
    /// the synthetic click/scroll.
    fn wait_cursor_idle_and_capture_pos() -> Result<(i32, i32), String> {
        let mut prev = current_cursor_pos()?;
        for _ in 0..12 {
            std::thread::sleep(Duration::from_millis(60));
            check_kill_switch()?;
            let now = current_cursor_pos()?;
            if !cursor_moved_beyond(prev, now, MOUSE_IDLE_THRESHOLD_PX) {
                return Ok(now);
            }
            prev = now;
        }
        Err("User is actively moving the mouse; Computer Use yielded control.".into())
    }

    /// Restore the user's pointer after a synthetic mouse action, unless the
    /// user already moved it away from the target spot.
    fn restore_cursor_if_untouched(prev: (i32, i32), injected: (i32, i32)) {
        std::thread::sleep(Duration::from_millis(25));
        if let Ok(now) = current_cursor_pos()
            && !cursor_moved_beyond(now, injected, MOUSE_IDLE_THRESHOLD_PX)
        {
            unsafe {
                let _ = SetCursorPos(prev.0, prev.1);
            }
        }
    }

    fn activate_verified_window(expected_hwnd: i64, expected_process: &str) -> Result<(), String> {
        let target = expected_hwnd as HWND;
        unsafe {
            if IsWindow(target) == 0 {
                return Err(format!("Window hwnd={expected_hwnd} does not exist."));
            }
            let actual_proc = process_name_for_pid(window_pid(target));
            let expected = expected_process.trim();
            if !expected.is_empty() && !actual_proc.eq_ignore_ascii_case(expected) {
                return Err(format!(
                    "Process mismatch before focus: expected `{expected}`, got `{actual_proc}`."
                ));
            }
            if IsIconic(target) != 0 {
                ShowWindow(target, SW_RESTORE);
            }
            SetForegroundWindow(target);
        }
        for _ in 0..15 {
            check_kill_switch()?;
            if unsafe { GetForegroundWindow() } == target {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_foreground_target(expected_hwnd, expected_process)
    }

    /// Ensure the verified target window owns foreground before mutating input.
    ///
    /// If Meridian itself holds foreground (typically because the user just
    /// clicked Approve in the Meridian window), automatically hand focus back
    /// to the verified target instead of deadlocking. If any unrelated
    /// third-party window owns foreground, fail closed.
    pub fn ensure_target_foreground(expected_hwnd: i64, expected_process: &str) -> Result<(), String> {
        let fg = unsafe { GetForegroundWindow() };
        let fg_pid = if fg == 0 { 0 } else { window_pid(fg) };
        let self_pid = unsafe { GetCurrentProcessId() };
        match classify_foreground(fg as i64, fg_pid, expected_hwnd, self_pid) {
            ForegroundPlan::AlreadyTarget => assert_foreground_target(expected_hwnd, expected_process),
            ForegroundPlan::RestoreFromSelf => activate_verified_window(expected_hwnd, expected_process),
            ForegroundPlan::RefuseThirdParty => assert_foreground_target(expected_hwnd, expected_process),
        }
    }

    /// Strict foreground assertion right before injecting any mouse/keyboard input.
    pub fn assert_foreground_target(expected_hwnd: i64, expected_process: &str) -> Result<(), String> {
        let target = expected_hwnd as HWND;
        unsafe {
            if IsWindow(target) == 0 {
                return Err(format!("Target window hwnd={expected_hwnd} no longer exists."));
            }
            let fg = GetForegroundWindow();
            if fg != target {
                let fg_title = window_title(fg);
                let fg_proc = process_name_for_pid(window_pid(fg));
                return Err(format!(
                    "Foreground window mismatch: expected hwnd={expected_hwnd} ({expected_process}), \
                     but active foreground is hwnd={} (`{fg_proc}`, title={fg_title:?}). \
                     Focus the target window first before sending input.",
                    fg as i64
                ));
            }
            let actual_proc = process_name_for_pid(window_pid(target));
            let expected = expected_process.trim();
            if !expected.is_empty() && !actual_proc.eq_ignore_ascii_case(expected) {
                return Err(format!(
                    "Target process mismatch: expected `{expected}`, but hwnd={expected_hwnd} belongs to `{actual_proc}`."
                ));
            }
            Ok(())
        }
    }

    pub fn list_windows(filter_process: Option<&str>) -> Result<Vec<WindowInfo>, String> {
        check_desktop_interactive()?;
        struct Collect {
            fg: HWND,
            filter: Option<String>,
            out: Vec<WindowInfo>,
        }
        unsafe extern "system" fn callback(hwnd: HWND, lparam: LPARAM) -> BOOL {
            unsafe {
                if IsWindowVisible(hwnd) == 0 {
                    return 1;
                }
                let title = window_title(hwnd);
                if title.trim().is_empty() {
                    return 1;
                }
                let mut rect = RECT {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                };
                if GetWindowRect(hwnd, &mut rect) == 0 {
                    return 1;
                }
                let width = rect.right - rect.left;
                let height = rect.bottom - rect.top;
                if width <= 0 || height <= 0 {
                    return 1;
                }
                let pid = window_pid(hwnd);
                let process_name = process_name_for_pid(pid);
                let state = &mut *(lparam as *mut Collect);
                if let Some(filter) = &state.filter
                    && !process_name.to_ascii_lowercase().contains(filter)
                    && !title.to_ascii_lowercase().contains(filter)
                {
                    return 1;
                }
                let dpi = GetDpiForWindow(hwnd);
                state.out.push(WindowInfo {
                    hwnd: hwnd as i64,
                    pid,
                    process_name,
                    title,
                    x: rect.left,
                    y: rect.top,
                    width,
                    height,
                    dpi: if dpi == 0 { 96 } else { dpi },
                    is_foreground: hwnd == state.fg,
                    is_minimized: IsIconic(hwnd) != 0,
                });
                1
            }
        }

        let mut collect = Collect {
            fg: unsafe { GetForegroundWindow() },
            filter: filter_process
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_ascii_lowercase),
            out: Vec::new(),
        };
        unsafe {
            EnumWindows(Some(callback), (&mut collect as *mut Collect) as LPARAM);
        }
        Ok(collect.out)
    }

    pub fn capture_window(hwnd: Option<i64>, max_width: u32) -> Result<CaptureResult, String> {
        check_desktop_interactive()?;
        let max_width = max_width.clamp(320, 2560);

        unsafe {
            let (win_x, win_y, width, height, target_hwnd) = if let Some(h) = hwnd {
                let target = h as HWND;
                if IsWindow(target) == 0 {
                    return Err(format!("Window hwnd={h} does not exist."));
                }
                ensure_window_renderable_no_activate(target);
                let mut rect = RECT {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                };
                if GetWindowRect(target, &mut rect) == 0 {
                    return Err(format!("GetWindowRect failed for hwnd={h}."));
                }
                let w = rect.right - rect.left;
                let h_px = rect.bottom - rect.top;
                if w <= 0 || h_px <= 0 {
                    return Err(format!(
                        "Window hwnd={h} has zero size ({w}x{h_px}); it may be minimized."
                    ));
                }
                (rect.left, rect.top, w, h_px, Some(target))
            } else {
                let w = GetSystemMetrics(SM_CXSCREEN);
                let h_px = GetSystemMetrics(SM_CYSCREEN);
                if w <= 0 || h_px <= 0 {
                    return Err("Primary screen reported zero dimensions.".into());
                }
                (0, 0, w, h_px, None)
            };

            let screen_dc = GetDC(0);
            if screen_dc == 0 {
                return Err("GetDC(NULL) failed.".into());
            }
            let mem_dc = CreateCompatibleDC(screen_dc);
            if mem_dc == 0 {
                ReleaseDC(0, screen_dc);
                return Err("CreateCompatibleDC failed.".into());
            }
            let bmp = CreateCompatibleBitmap(screen_dc, width, height);
            if bmp == 0 {
                DeleteDC(mem_dc);
                ReleaseDC(0, screen_dc);
                return Err("CreateCompatibleBitmap failed.".into());
            }
            let old = SelectObject(mem_dc, bmp as _);

            let captured = if let Some(target) = target_hwnd {
                // PW_RENDERFULLCONTENT (= 2) captures DWM/Electron/CEF content even when occluded.
                let ok = PrintWindow(target, mem_dc, PW_RENDERFULLCONTENT) != 0 || PrintWindow(target, mem_dc, 0) != 0;
                if !ok {
                    BitBlt(mem_dc, 0, 0, width, height, screen_dc, win_x, win_y, SRCCOPY) != 0
                } else {
                    true
                }
            } else {
                BitBlt(mem_dc, 0, 0, width, height, screen_dc, 0, 0, SRCCOPY) != 0
            };

            let mut bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width,
                    // Negative height requests top-down DIB rows.
                    biHeight: -height,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB,
                    biSizeImage: 0,
                    biXPelsPerMeter: 0,
                    biYPelsPerMeter: 0,
                    biClrUsed: 0,
                    biClrImportant: 0,
                },
                bmiColors: [RGBQUAD {
                    rgbBlue: 0,
                    rgbGreen: 0,
                    rgbRed: 0,
                    rgbReserved: 0,
                }; 1],
            };
            let mut bgra = vec![0u8; (width as usize) * (height as usize) * 4];
            let got = if captured {
                GetDIBits(
                    mem_dc,
                    bmp,
                    0,
                    height as u32,
                    bgra.as_mut_ptr() as _,
                    &mut bmi,
                    DIB_RGB_COLORS,
                )
            } else {
                0
            };

            SelectObject(mem_dc, old);
            DeleteObject(bmp as _);
            DeleteDC(mem_dc);
            ReleaseDC(0, screen_dc);

            if !captured || got == 0 {
                return Err("Failed to capture bitmap pixels from Windows GDI.".into());
            }

            // Convert BGRA -> RGBA (opaque alpha).
            for pixel in bgra.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
                pixel[3] = 255;
            }
            let orig_w = width as u32;
            let orig_h = height as u32;
            let img = RgbaImage::from_raw(orig_w, orig_h, bgra).ok_or("Failed to assemble RGBA image buffer")?;

            let final_img = if orig_w > max_width {
                let target_h = ((orig_h as u64 * max_width as u64) / orig_w as u64).max(1) as u32;
                image::imageops::resize(&img, max_width, target_h, image::imageops::FilterType::Triangle)
            } else {
                img
            };
            let image_width = final_img.width();
            let image_height = final_img.height();

            let mut png_bytes = Vec::new();
            let encoder = PngEncoder::new(Cursor::new(&mut png_bytes));
            encoder
                .write_image(&final_img, image_width, image_height, ColorType::Rgba8.into())
                .map_err(|e| format!("PNG encoding failed: {e}"))?;

            Ok(CaptureResult {
                png_bytes,
                orig_width: orig_w,
                orig_height: orig_h,
                image_width,
                image_height,
                window_x: win_x,
                window_y: win_y,
            })
        }
    }

    pub fn inspect_ui_tree(hwnd: i64, max_depth: usize, max_nodes: usize) -> Result<Vec<UiNode>, String> {
        check_desktop_interactive()?;
        let max_depth = max_depth.clamp(1, 12);
        let max_nodes = max_nodes.clamp(10, 300);

        unsafe {
            let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
            let did_init = hr.is_ok();
            let result = (|| -> Result<Vec<UiNode>, String> {
                let automation: IUIAutomation = CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
                    .map_err(|e| format!("CoCreateInstance(CUIAutomation) failed: {e}"))?;
                let root = automation
                    .ElementFromHandle(WinHwnd(hwnd as isize))
                    .map_err(|e| format!("UIAutomation ElementFromHandle({hwnd}) failed: {e}"))?;
                let walker = automation
                    .ControlViewWalker()
                    .map_err(|e| format!("ControlViewWalker failed: {e}"))?;

                let mut nodes = Vec::new();
                walk_uia(&walker, &root, 0, max_depth, max_nodes, &mut nodes);
                Ok(nodes)
            })();
            if did_init {
                CoUninitialize();
            }
            result
        }
    }

    fn walk_uia(
        walker: &IUIAutomationTreeWalker,
        el: &IUIAutomationElement,
        depth: usize,
        max_depth: usize,
        max_nodes: usize,
        out: &mut Vec<UiNode>,
    ) {
        if out.len() >= max_nodes || depth > max_depth {
            return;
        }
        unsafe {
            let name = el.CurrentName().map(|b| b.to_string()).unwrap_or_default();
            let automation_id = el.CurrentAutomationId().map(|b| b.to_string()).unwrap_or_default();
            let class_name = el.CurrentClassName().map(|b| b.to_string()).unwrap_or_default();
            let control_type = el
                .CurrentLocalizedControlType()
                .map(|b| b.to_string())
                .unwrap_or_default();
            let rect = el.CurrentBoundingRectangle().unwrap_or_default();
            let is_enabled = el.CurrentIsEnabled().map(|b| b.as_bool()).unwrap_or(false);
            let is_offscreen = el.CurrentIsOffscreen().map(|b| b.as_bool()).unwrap_or(false);
            let width = rect.right - rect.left;
            let height = rect.bottom - rect.top;

            // Keep nodes that carry semantic identity or visible area.
            if !name.is_empty() || !automation_id.is_empty() || (width > 0 && height > 0 && depth <= 2) {
                let index = out.len();
                let patterns = probe_element_patterns(el);
                out.push(UiNode {
                    index,
                    depth,
                    control_type,
                    name: name.chars().take(120).collect(),
                    automation_id: automation_id.chars().take(80).collect(),
                    class_name: class_name.chars().take(60).collect(),
                    x: rect.left,
                    y: rect.top,
                    width,
                    height,
                    is_enabled,
                    is_offscreen,
                    patterns,
                });
            }

            if depth == max_depth || out.len() >= max_nodes {
                return;
            }
            if let Ok(mut child) = walker.GetFirstChildElement(el) {
                loop {
                    if out.len() >= max_nodes {
                        break;
                    }
                    walk_uia(walker, &child, depth + 1, max_depth, max_nodes, out);
                    match walker.GetNextSiblingElement(&child) {
                        Ok(next) => child = next,
                        Err(_) => break,
                    }
                }
            }
        }
    }

    pub fn focus_window(hwnd: i64, expected_process: &str) -> Result<WindowInfo, String> {
        check_desktop_interactive()?;
        check_kill_switch()?;
        wait_mouse_buttons_released()?;
        activate_verified_window(hwnd, expected_process)?;
        let target = hwnd as HWND;
        unsafe {
            let actual_proc = process_name_for_pid(window_pid(target));
            let mut rect = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            GetWindowRect(target, &mut rect);
            let dpi = GetDpiForWindow(target);
            Ok(WindowInfo {
                hwnd,
                pid: window_pid(target),
                process_name: actual_proc,
                title: window_title(target),
                x: rect.left,
                y: rect.top,
                width: rect.right - rect.left,
                height: rect.bottom - rect.top,
                dpi: if dpi == 0 { 96 } else { dpi },
                is_foreground: true,
                is_minimized: false,
            })
        }
    }

    fn to_abs_virtual_coords(screen_x: i32, screen_y: i32) -> (i32, i32) {
        unsafe {
            let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
            let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);
            let norm_x = (((screen_x - vx) as i64 * 65535) / (vw as i64 - 1).max(1)).clamp(0, 65535) as i32;
            let norm_y = (((screen_y - vy) as i64 * 65535) / (vh as i64 - 1).max(1)).clamp(0, 65535) as i32;
            (norm_x, norm_y)
        }
    }

    fn send_inputs(inputs: &[INPUT]) -> Result<(), String> {
        unsafe {
            let sent = SendInput(
                inputs.len() as u32,
                inputs.as_ptr(),
                std::mem::size_of::<INPUT>() as i32,
            );
            if sent as usize != inputs.len() {
                return Err(format!(
                    "SendInput injected {sent}/{} events (blocked by UIPI or secure desktop).",
                    inputs.len()
                ));
            }
            Ok(())
        }
    }

    fn mouse_input(dx: i32, dy: i32, mouse_data: u32, flags: u32) -> INPUT {
        INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx,
                    dy,
                    mouseData: mouse_data,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }
    }

    fn key_input(vk: VIRTUAL_KEY, key_up: bool) -> INPUT {
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    wScan: 0,
                    dwFlags: if key_up { KEYEVENTF_KEYUP } else { 0 },
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }
    }

    pub fn click(
        hwnd: i64,
        expected_process: &str,
        x: i32,
        y: i32,
        coord_space: CoordSpace,
        button: MouseButton,
        double: bool,
    ) -> Result<(i32, i32), String> {
        check_desktop_interactive()?;
        check_kill_switch()?;
        wait_mouse_buttons_released()?;
        let prev_cursor = wait_cursor_idle_and_capture_pos()?;
        ensure_target_foreground(hwnd, expected_process)?;

        let (sx, sy) = match coord_space {
            CoordSpace::Screen => (x, y),
            CoordSpace::Window => unsafe {
                let mut rect = RECT {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                };
                if GetWindowRect(hwnd as HWND, &mut rect) == 0 {
                    return Err("GetWindowRect failed before click.".into());
                }
                (rect.left + x, rect.top + y)
            },
        };
        let (ax, ay) = to_abs_virtual_coords(sx, sy);
        let (down_flag, up_flag) = match button {
            MouseButton::Left => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
            MouseButton::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
            MouseButton::Middle => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
        };
        let move_flags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;

        let mut seq = vec![
            mouse_input(ax, ay, 0, move_flags),
            mouse_input(ax, ay, 0, move_flags | down_flag),
            mouse_input(ax, ay, 0, move_flags | up_flag),
        ];
        if double {
            seq.push(mouse_input(ax, ay, 0, move_flags | down_flag));
            seq.push(mouse_input(ax, ay, 0, move_flags | up_flag));
        }
        let feedback_kind = match (button, double) {
            (MouseButton::Right, _) => PointerFeedbackKind::RightClick,
            (_, true) => PointerFeedbackKind::DoubleClick,
            _ => PointerFeedbackKind::Click,
        };
        emit_pointer_feedback(PointerFeedbackEvent {
            kind: feedback_kind,
            screen_x: sx,
            screen_y: sy,
            delta_y: 0,
        });
        send_inputs(&seq)?;
        restore_cursor_if_untouched(prev_cursor, (sx, sy));
        Ok((sx, sy))
    }

    fn read_clipboard_text() -> Option<String> {
        unsafe {
            if OpenClipboard(0) == 0 {
                return None;
            }
            let handle = GetClipboardData(CF_UNICODETEXT);
            let text = if handle != 0 {
                let ptr = GlobalLock(handle as _) as *const u16;
                if !ptr.is_null() {
                    let mut len = 0usize;
                    while *ptr.add(len) != 0 && len < 1_048_576 {
                        len += 1;
                    }
                    let slice = std::slice::from_raw_parts(ptr, len);
                    let s = String::from_utf16_lossy(slice);
                    GlobalUnlock(handle as _);
                    Some(s)
                } else {
                    None
                }
            } else {
                None
            };
            CloseClipboard();
            text
        }
    }

    fn write_clipboard_text(text: &str) -> Result<(), String> {
        let wide: Vec<u16> = OsString::from(text).encode_wide().chain(std::iter::once(0)).collect();
        let bytes_len = wide.len() * std::mem::size_of::<u16>();
        unsafe {
            if OpenClipboard(0) == 0 {
                return Err("OpenClipboard failed (clipboard busy).".into());
            }
            EmptyClipboard();
            let hmem = GlobalAlloc(GMEM_MOVEABLE, bytes_len);
            if hmem.is_null() {
                CloseClipboard();
                return Err("GlobalAlloc failed for clipboard text.".into());
            }
            let dst = GlobalLock(hmem) as *mut u16;
            if dst.is_null() {
                CloseClipboard();
                return Err("GlobalLock failed for clipboard text.".into());
            }
            std::ptr::copy_nonoverlapping(wide.as_ptr(), dst, wide.len());
            GlobalUnlock(hmem);
            let res = SetClipboardData(CF_UNICODETEXT, hmem as isize);
            CloseClipboard();
            if res == 0 {
                return Err("SetClipboardData(CF_UNICODETEXT) failed.".into());
            }
            Ok(())
        }
    }

    pub fn type_text(
        hwnd: i64,
        expected_process: &str,
        text: &str,
        submit_enter: bool,
        restore_clipboard: bool,
    ) -> Result<(), String> {
        check_desktop_interactive()?;
        check_kill_switch()?;
        wait_mouse_buttons_released()?;
        ensure_target_foreground(hwnd, expected_process)?;

        let previous = if restore_clipboard { read_clipboard_text() } else { None };
        write_clipboard_text(text)?;

        // Re-assert foreground right before pasting.
        assert_foreground_target(hwnd, expected_process)?;
        const VK_V: VIRTUAL_KEY = 0x56;
        send_inputs(&[
            key_input(VK_CONTROL, false),
            key_input(VK_V, false),
            key_input(VK_V, true),
            key_input(VK_CONTROL, true),
        ])?;

        if submit_enter {
            std::thread::sleep(Duration::from_millis(80));
            assert_foreground_target(hwnd, expected_process)?;
            send_inputs(&[key_input(VK_RETURN, false), key_input(VK_RETURN, true)])?;
        }

        if let Some(prev) = previous {
            std::thread::sleep(Duration::from_millis(120));
            let _ = write_clipboard_text(&prev);
        }
        Ok(())
    }

    fn parse_vk(key: &str) -> Result<VIRTUAL_KEY, String> {
        let lower = key.trim().to_ascii_lowercase();
        match lower.as_str() {
            "ctrl" | "control" => Ok(VK_CONTROL),
            "shift" => Ok(VK_SHIFT),
            "alt" | "menu" => Ok(VK_MENU),
            "enter" | "return" => Ok(VK_RETURN),
            "tab" => Ok(VK_TAB),
            "esc" | "escape" => Ok(VK_ESCAPE),
            "space" => Ok(VK_SPACE),
            "backspace" | "back" => Ok(VK_BACK),
            "delete" | "del" => Ok(VK_DELETE),
            "up" => Ok(VK_UP),
            "down" => Ok(VK_DOWN),
            "left" => Ok(VK_LEFT),
            "right" => Ok(VK_RIGHT),
            "home" => Ok(VK_HOME),
            "end" => Ok(VK_END),
            "pageup" | "pgup" => Ok(VK_PRIOR),
            "pagedown" | "pgdn" => Ok(VK_NEXT),
            s if s.len() == 1 => {
                let ch = s.as_bytes()[0];
                if ch.is_ascii_alphanumeric() {
                    Ok(ch.to_ascii_uppercase() as VIRTUAL_KEY)
                } else {
                    Err(format!("unsupported key `{key}`"))
                }
            }
            _ => Err(format!("unsupported key `{key}`")),
        }
    }

    pub fn press_keys(hwnd: i64, expected_process: &str, keys: &[String]) -> Result<(), String> {
        if keys.is_empty() || keys.len() > 5 {
            return Err("`keys` must contain 1..=5 key names".into());
        }
        check_desktop_interactive()?;
        check_kill_switch()?;
        wait_mouse_buttons_released()?;
        ensure_target_foreground(hwnd, expected_process)?;

        let vks: Vec<VIRTUAL_KEY> = keys.iter().map(|k| parse_vk(k)).collect::<Result<_, _>>()?;
        let mut seq = Vec::with_capacity(vks.len() * 2);
        for &vk in &vks {
            seq.push(key_input(vk, false));
        }
        for &vk in vks.iter().rev() {
            seq.push(key_input(vk, true));
        }
        send_inputs(&seq)
    }

    pub fn scroll(
        hwnd: i64,
        expected_process: &str,
        x: i32,
        y: i32,
        coord_space: CoordSpace,
        delta_y: i32,
    ) -> Result<(), String> {
        check_desktop_interactive()?;
        check_kill_switch()?;
        wait_mouse_buttons_released()?;
        let prev_cursor = wait_cursor_idle_and_capture_pos()?;
        ensure_target_foreground(hwnd, expected_process)?;

        let (sx, sy) = match coord_space {
            CoordSpace::Screen => (x, y),
            CoordSpace::Window => unsafe {
                let mut rect = RECT {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                };
                if GetWindowRect(hwnd as HWND, &mut rect) == 0 {
                    return Err("GetWindowRect failed before scroll.".into());
                }
                (rect.left + x, rect.top + y)
            },
        };
        let (ax, ay) = to_abs_virtual_coords(sx, sy);
        let move_flags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
        let wheel_delta = (delta_y.clamp(-20, 20) * 120) as u32;
        emit_pointer_feedback(PointerFeedbackEvent {
            kind: PointerFeedbackKind::Scroll,
            screen_x: sx,
            screen_y: sy,
            delta_y,
        });
        send_inputs(&[
            mouse_input(ax, ay, 0, move_flags),
            mouse_input(ax, ay, wheel_delta, MOUSEEVENTF_WHEEL),
        ])?;
        restore_cursor_if_untouched(prev_cursor, (sx, sy));
        Ok(())
    }

    // =========================================================================
    // Background UIA / PostMessage execution, review target probe & app launch
    // =========================================================================

    /// If a window is minimized, silently un-minimize it at the bottom of the
    /// z-order without stealing foreground focus so `PrintWindow` and UIA work
    /// even while the user plays a fullscreen game or watches video.
    pub(super) fn ensure_window_renderable_no_activate(target: HWND) {
        unsafe {
            if IsIconic(target) != 0 {
                ShowWindow(target, SW_SHOWNOACTIVATE);
                SetWindowPos(
                    target,
                    HWND_BOTTOM,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
                std::thread::sleep(Duration::from_millis(60));
            }
        }
    }

    /// Return live metadata for whichever top-level window currently owns
    /// foreground, or `None` if unavailable.
    pub fn foreground_window_info() -> Option<WindowInfo> {
        unsafe {
            let fg = GetForegroundWindow();
            if fg == 0 || IsWindow(fg) == 0 {
                return None;
            }
            let mut rect = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            if GetWindowRect(fg, &mut rect) == 0 {
                return None;
            }
            let pid = window_pid(fg);
            let dpi = GetDpiForWindow(fg);
            Some(WindowInfo {
                hwnd: fg as i64,
                pid,
                process_name: process_name_for_pid(pid),
                title: window_title(fg),
                x: rect.left,
                y: rect.top,
                width: rect.right - rect.left,
                height: rect.bottom - rect.top,
                dpi: if dpi == 0 { 96 } else { dpi },
                is_foreground: true,
                is_minimized: IsIconic(fg) != 0,
            })
        }
    }

    fn verify_window_process(hwnd: i64, expected_process: &str) -> Result<(HWND, String, String), String> {
        let target = hwnd as HWND;
        unsafe {
            if IsWindow(target) == 0 {
                return Err(format!("Target window hwnd={hwnd} no longer exists."));
            }
            let actual_proc = process_name_for_pid(window_pid(target));
            let expected = expected_process.trim();
            if !expected.is_empty() && !actual_proc.eq_ignore_ascii_case(expected) {
                return Err(format!(
                    "Target process mismatch: expected `{expected}`, but hwnd={hwnd} belongs to `{actual_proc}`."
                ));
            }
            Ok((target, actual_proc, window_title(target)))
        }
    }

    fn resolve_screen_point(hwnd: HWND, x: i32, y: i32, coord_space: CoordSpace) -> Result<(i32, i32), String> {
        match coord_space {
            CoordSpace::Screen => Ok((x, y)),
            CoordSpace::Window => unsafe {
                let mut rect = RECT {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                };
                if GetWindowRect(hwnd, &mut rect) == 0 {
                    return Err("GetWindowRect failed.".into());
                }
                Ok((rect.left + x, rect.top + y))
            },
        }
    }

    fn probe_element_patterns(el: &IUIAutomationElement) -> Vec<String> {
        let mut patterns = Vec::new();
        unsafe {
            if el
                .GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
                .is_ok()
            {
                patterns.push("invoke".into());
            }
            if el
                .GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
                .is_ok()
            {
                patterns.push("toggle".into());
            }
            if el
                .GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId)
                .is_ok()
            {
                patterns.push("select".into());
            }
            if el
                .GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(UIA_ExpandCollapsePatternId)
                .is_ok()
            {
                patterns.push("expand".into());
            }
            if el
                .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                .is_ok()
            {
                patterns.push("value".into());
            }
            if el
                .GetCurrentPatternAs::<IUIAutomationScrollPattern>(UIA_ScrollPatternId)
                .is_ok()
            {
                patterns.push("scroll".into());
            }
        }
        patterns
    }

    /// Run a COM UIA closure on the current thread, guaranteeing matched
    /// `CoInitializeEx` / `CoUninitialize`.
    fn with_uia<T>(f: impl FnOnce(&IUIAutomation) -> Result<T, String>) -> Result<T, String> {
        unsafe {
            let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
            let did_init = hr.is_ok();
            let result = (|| {
                let automation: IUIAutomation = CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
                    .map_err(|e| format!("CoCreateInstance(CUIAutomation) failed: {e}"))?;
                f(&automation)
            })();
            if did_init {
                CoUninitialize();
            }
            result
        }
    }

    struct MatchedElement {
        element: IUIAutomationElement,
        node: UiNode,
    }

    /// Walk `hwnd`'s UIA tree (works even when `hwnd` is completely occluded
    /// behind a fullscreen game!) to locate either the exact `element_id` from
    /// `computer_inspect_ui` or the deepest visible control containing `(sx, sy)`.
    fn find_element_in_hwnd(
        automation: &IUIAutomation,
        hwnd: i64,
        element_id: Option<usize>,
        point: Option<(i32, i32)>,
        max_depth: usize,
        max_nodes: usize,
    ) -> Result<Option<MatchedElement>, String> {
        unsafe {
            let root = automation
                .ElementFromHandle(WinHwnd(hwnd as isize))
                .map_err(|e| format!("UIAutomation ElementFromHandle({hwnd}) failed: {e}"))?;
            let walker = automation
                .ControlViewWalker()
                .map_err(|e| format!("ControlViewWalker failed: {e}"))?;

            let mut visited = 0usize;
            let mut best_by_point: Option<(i64, usize, MatchedElement)> = None;
            let mut exact_by_id: Option<MatchedElement> = None;

            #[allow(clippy::too_many_arguments)]
            fn visit(
                walker: &IUIAutomationTreeWalker,
                el: &IUIAutomationElement,
                depth: usize,
                max_depth: usize,
                max_nodes: usize,
                visited: &mut usize,
                wanted_id: Option<usize>,
                wanted_pt: Option<(i32, i32)>,
                exact_by_id: &mut Option<MatchedElement>,
                best_by_point: &mut Option<(i64, usize, MatchedElement)>,
            ) {
                if *visited >= max_nodes || depth > max_depth || exact_by_id.is_some() {
                    return;
                }
                unsafe {
                    let name = el.CurrentName().map(|b| b.to_string()).unwrap_or_default();
                    let automation_id = el.CurrentAutomationId().map(|b| b.to_string()).unwrap_or_default();
                    let class_name = el.CurrentClassName().map(|b| b.to_string()).unwrap_or_default();
                    let control_type = el
                        .CurrentLocalizedControlType()
                        .map(|b| b.to_string())
                        .unwrap_or_default();
                    let rect = el.CurrentBoundingRectangle().unwrap_or_default();
                    let is_enabled = el.CurrentIsEnabled().map(|b| b.as_bool()).unwrap_or(false);
                    let is_offscreen = el.CurrentIsOffscreen().map(|b| b.as_bool()).unwrap_or(false);
                    let width = rect.right - rect.left;
                    let height = rect.bottom - rect.top;

                    if !name.is_empty() || !automation_id.is_empty() || (width > 0 && height > 0 && depth <= 2) {
                        let idx = *visited;
                        *visited += 1;

                        let make_node = || UiNode {
                            index: idx,
                            depth,
                            control_type: control_type.clone(),
                            name: name.chars().take(120).collect(),
                            automation_id: automation_id.chars().take(80).collect(),
                            class_name: class_name.chars().take(60).collect(),
                            x: rect.left,
                            y: rect.top,
                            width,
                            height,
                            is_enabled,
                            is_offscreen,
                            patterns: probe_element_patterns(el),
                        };

                        if wanted_id == Some(idx) {
                            *exact_by_id = Some(MatchedElement {
                                element: el.clone(),
                                node: make_node(),
                            });
                            return;
                        }

                        if let Some((px, py)) = wanted_pt
                            && !is_offscreen
                            && width > 0
                            && height > 0
                            && px >= rect.left
                            && px <= rect.right
                            && py >= rect.top
                            && py <= rect.bottom
                        {
                            let area = (width as i64).saturating_mul(height as i64);
                            let better = match best_by_point {
                                None => true,
                                Some((best_area, best_depth, _)) => {
                                    area < *best_area || (area == *best_area && depth >= *best_depth)
                                }
                            };
                            if better {
                                *best_by_point = Some((
                                    area,
                                    depth,
                                    MatchedElement {
                                        element: el.clone(),
                                        node: make_node(),
                                    },
                                ));
                            }
                        }
                    }

                    if depth == max_depth || *visited >= max_nodes || exact_by_id.is_some() {
                        return;
                    }
                    if let Ok(mut child) = walker.GetFirstChildElement(el) {
                        loop {
                            if *visited >= max_nodes || exact_by_id.is_some() {
                                break;
                            }
                            visit(
                                walker,
                                &child,
                                depth + 1,
                                max_depth,
                                max_nodes,
                                visited,
                                wanted_id,
                                wanted_pt,
                                exact_by_id,
                                best_by_point,
                            );
                            match walker.GetNextSiblingElement(&child) {
                                Ok(next) => child = next,
                                Err(_) => break,
                            }
                        }
                    }
                }
            }

            visit(
                &walker,
                &root,
                0,
                max_depth,
                max_nodes,
                &mut visited,
                element_id,
                point,
                &mut exact_by_id,
                &mut best_by_point,
            );
            Ok(exact_by_id.or_else(|| best_by_point.map(|(_, _, m)| m)))
        }
    }

    fn resolve_child_hwnd_at(parent: HWND, sx: i32, sy: i32) -> (HWND, i32, i32) {
        unsafe {
            let mut pt = POINT { x: sx, y: sy };
            let mut current = parent;
            // Walk down child windows using client coordinates so PostMessage
            // reaches the exact child control without activating the window.
            for _ in 0..8 {
                let mut client_pt = pt;
                if ScreenToClient(current, &mut client_pt) == 0 {
                    break;
                }
                let child = ChildWindowFromPointEx(current, client_pt, CWP_SKIPINVISIBLE);
                if child == 0 || child == current {
                    return (current, client_pt.x, client_pt.y);
                }
                current = child;
                pt = POINT { x: sx, y: sy };
            }
            let mut final_pt = POINT { x: sx, y: sy };
            let _ = ScreenToClient(current, &mut final_pt);
            (current, final_pt.x, final_pt.y)
        }
    }

    fn pack_lparam(x: i32, y: i32) -> LPARAM {
        (((y as u16) as isize) << 16) | ((x as u16) as isize)
    }

    /// Click using either `Background` (UIA Control Patterns + PostMessageW
    /// fallback, zero focus steal / zero cursor movement) or `Foreground`
    /// (`SendInput` + cursor yield + visual pointer ripple).
    #[allow(clippy::too_many_arguments)]
    pub fn click_with_mode(
        hwnd: i64,
        expected_process: &str,
        x: i32,
        y: i32,
        coord_space: CoordSpace,
        button: MouseButton,
        double: bool,
        element_id: Option<usize>,
        mode: ComputerUseMode,
    ) -> Result<ClickOutcome, String> {
        if mode == ComputerUseMode::Foreground {
            let (sx, sy) = click(hwnd, expected_process, x, y, coord_space, button, double)?;
            return Ok(ClickOutcome {
                screen_x: sx,
                screen_y: sy,
                execution_mode: ComputerUseMode::Foreground,
                method: "send_input".into(),
            });
        }

        check_desktop_interactive()?;
        check_kill_switch()?;
        let (target_hwnd, _proc, _title) = verify_window_process(hwnd, expected_process)?;
        ensure_window_renderable_no_activate(target_hwnd);

        let (mut sx, mut sy) = resolve_screen_point(target_hwnd, x, y, coord_space)?;

        // Primary background path: UIA Control Patterns (left single-click).
        if button == MouseButton::Left && !double {
            let uia_method = with_uia(|automation| {
                let Some(matched) = find_element_in_hwnd(automation, hwnd, element_id, Some((sx, sy)), 8, 220)? else {
                    return Ok(None);
                };
                if element_id.is_some() && matched.node.width > 0 && matched.node.height > 0 {
                    sx = matched.node.x + matched.node.width / 2;
                    sy = matched.node.y + matched.node.height / 2;
                }
                let el = &matched.element;
                unsafe {
                    if let Ok(pat) = el.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
                        && pat.Invoke().is_ok()
                    {
                        return Ok(Some("uia_invoke".to_string()));
                    }
                    if let Ok(pat) = el.GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
                        && pat.Toggle().is_ok()
                    {
                        return Ok(Some("uia_toggle".to_string()));
                    }
                    if let Ok(pat) =
                        el.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId)
                        && pat.Select().is_ok()
                    {
                        return Ok(Some("uia_select".to_string()));
                    }
                    if let Ok(pat) =
                        el.GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(UIA_ExpandCollapsePatternId)
                    {
                        let expanded = pat
                            .CurrentExpandCollapseState()
                            .map(|s| s == ExpandCollapseState_Expanded)
                            .unwrap_or(false);
                        let res = if expanded { pat.Collapse() } else { pat.Expand() };
                        if res.is_ok() {
                            return Ok(Some("uia_expand_collapse".to_string()));
                        }
                    }
                    if let Ok(pat) =
                        el.GetCurrentPatternAs::<IUIAutomationLegacyIAccessiblePattern>(UIA_LegacyIAccessiblePatternId)
                        && pat.DoDefaultAction().is_ok()
                    {
                        return Ok(Some("uia_legacy_default_action".to_string()));
                    }
                }
                Ok(None)
            })
            .unwrap_or(None);

            if let Some(method) = uia_method {
                return Ok(ClickOutcome {
                    screen_x: sx,
                    screen_y: sy,
                    execution_mode: ComputerUseMode::Background,
                    method,
                });
            }
        }

        // Secondary background path: PostMessageW to child HWND in client coords
        // without stealing focus or moving the user's cursor.
        let (child_hwnd, cx, cy) = resolve_child_hwnd_at(target_hwnd, sx, sy);
        let lparam = pack_lparam(cx, cy);
        let (down_msg, up_msg, wparam) = match button {
            MouseButton::Left => (WM_LBUTTONDOWN, WM_LBUTTONUP, MK_LBUTTON),
            MouseButton::Right => (WM_RBUTTONDOWN, WM_RBUTTONUP, MK_RBUTTON),
            MouseButton::Middle => (WM_MBUTTONDOWN, WM_MBUTTONUP, MK_MBUTTON),
        };
        unsafe {
            let ok_down = PostMessageW(child_hwnd, down_msg, wparam, lparam) != 0;
            let ok_up = PostMessageW(child_hwnd, up_msg, 0, lparam) != 0;
            if double && button == MouseButton::Left {
                let _ = PostMessageW(child_hwnd, WM_LBUTTONDBLCLK, MK_LBUTTON, lparam);
                let _ = PostMessageW(child_hwnd, WM_LBUTTONUP, 0, lparam);
            }
            if !ok_down || !ok_up {
                return Err(
                    "Background click via UIA and PostMessageW was rejected by the target window (possibly elevated/UIPI); \
                     switch execution_mode to `foreground` if foreground takeover is desired."
                        .into(),
                );
            }
        }
        Ok(ClickOutcome {
            screen_x: sx,
            screen_y: sy,
            execution_mode: ComputerUseMode::Background,
            method: "post_message".into(),
        })
    }

    /// Type text using either `Background` (UIA `ValuePattern::SetValue` /
    /// `PostMessageW(WM_CHAR)`, zero clipboard touch and zero focus steal) or
    /// `Foreground` (clipboard paste + foreground guard).
    #[allow(clippy::too_many_arguments)]
    pub fn type_text_with_mode(
        hwnd: i64,
        expected_process: &str,
        text: &str,
        submit_enter: bool,
        restore_clipboard: bool,
        element_id: Option<usize>,
        mode: ComputerUseMode,
    ) -> Result<TypeOutcome, String> {
        let char_count = text.chars().count();
        if mode == ComputerUseMode::Foreground {
            type_text(hwnd, expected_process, text, submit_enter, restore_clipboard)?;
            return Ok(TypeOutcome {
                typed_chars: char_count,
                submitted_enter: submit_enter,
                execution_mode: ComputerUseMode::Foreground,
                method: "clipboard_paste".into(),
            });
        }

        check_desktop_interactive()?;
        check_kill_switch()?;
        let (target_hwnd, _proc, _title) = verify_window_process(hwnd, expected_process)?;
        ensure_window_renderable_no_activate(target_hwnd);

        let uia_result = with_uia(|automation| {
            // If element_id was supplied, locate it directly; otherwise scan
            // for an enabled editable element exposing `ValuePattern`.
            let candidate = if let Some(id) = element_id {
                find_element_in_hwnd(automation, hwnd, Some(id), None, 8, 220)?
            } else {
                find_first_value_element(automation, hwnd, 8, 220)?
            };
            let Some(matched) = candidate else {
                return Ok(None);
            };
            unsafe {
                let Ok(val) = matched
                    .element
                    .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                else {
                    return Ok(None);
                };
                if val.CurrentIsReadOnly().map(|b| b.as_bool()).unwrap_or(false) {
                    return Ok(None);
                }
                let bstr = BSTR::from(text);
                val.SetValue(&bstr)
                    .map_err(|e| format!("UIA ValuePattern::SetValue failed: {e}"))?;
                if submit_enter {
                    let native_hwnd = matched
                        .element
                        .CurrentNativeWindowHandle()
                        .ok()
                        .map(|h| h.0 as HWND)
                        .filter(|&h| h != 0)
                        .unwrap_or(target_hwnd);
                    let _ = PostMessageW(native_hwnd, WM_KEYDOWN, VK_RETURN as WPARAM, 0);
                    let _ = PostMessageW(native_hwnd, WM_KEYUP, VK_RETURN as WPARAM, 0);
                }
                Ok(Some("uia_value_pattern".to_string()))
            }
        })?;

        if let Some(method) = uia_result {
            return Ok(TypeOutcome {
                typed_chars: char_count,
                submitted_enter: submit_enter,
                execution_mode: ComputerUseMode::Background,
                method,
            });
        }

        Err(
            "Background text input failed: no writable UIA ValuePattern input control was found in the target window. \
             Pass `element_id` from `computer_inspect_ui` or switch execution_mode to `foreground`."
                .into(),
        )
    }

    fn find_first_value_element(
        automation: &IUIAutomation,
        hwnd: i64,
        max_depth: usize,
        max_nodes: usize,
    ) -> Result<Option<MatchedElement>, String> {
        unsafe {
            let root = automation
                .ElementFromHandle(WinHwnd(hwnd as isize))
                .map_err(|e| format!("UIAutomation ElementFromHandle({hwnd}) failed: {e}"))?;
            let walker = automation
                .ControlViewWalker()
                .map_err(|e| format!("ControlViewWalker failed: {e}"))?;
            let mut visited = 0usize;
            let mut found = None;

            fn scan(
                walker: &IUIAutomationTreeWalker,
                el: &IUIAutomationElement,
                depth: usize,
                max_depth: usize,
                max_nodes: usize,
                visited: &mut usize,
                found: &mut Option<MatchedElement>,
            ) {
                if *visited >= max_nodes || depth > max_depth || found.is_some() {
                    return;
                }
                *visited += 1;
                unsafe {
                    let is_enabled = el.CurrentIsEnabled().map(|b| b.as_bool()).unwrap_or(false);
                    let is_offscreen = el.CurrentIsOffscreen().map(|b| b.as_bool()).unwrap_or(false);
                    if is_enabled
                        && !is_offscreen
                        && let Ok(val) = el.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                        && !val.CurrentIsReadOnly().map(|b| b.as_bool()).unwrap_or(true)
                    {
                        let rect = el.CurrentBoundingRectangle().unwrap_or_default();
                        *found = Some(MatchedElement {
                            element: el.clone(),
                            node: UiNode {
                                index: *visited - 1,
                                depth,
                                control_type: el
                                    .CurrentLocalizedControlType()
                                    .map(|b| b.to_string())
                                    .unwrap_or_default(),
                                name: el.CurrentName().map(|b| b.to_string()).unwrap_or_default(),
                                automation_id: el.CurrentAutomationId().map(|b| b.to_string()).unwrap_or_default(),
                                class_name: el.CurrentClassName().map(|b| b.to_string()).unwrap_or_default(),
                                x: rect.left,
                                y: rect.top,
                                width: rect.right - rect.left,
                                height: rect.bottom - rect.top,
                                is_enabled,
                                is_offscreen,
                                patterns: vec!["value".into()],
                            },
                        });
                        return;
                    }
                    if depth == max_depth || *visited >= max_nodes || found.is_some() {
                        return;
                    }
                    if let Ok(mut child) = walker.GetFirstChildElement(el) {
                        loop {
                            if *visited >= max_nodes || found.is_some() {
                                break;
                            }
                            scan(walker, &child, depth + 1, max_depth, max_nodes, visited, found);
                            match walker.GetNextSiblingElement(&child) {
                                Ok(next) => child = next,
                                Err(_) => break,
                            }
                        }
                    }
                }
            }

            scan(&walker, &root, 0, max_depth, max_nodes, &mut visited, &mut found);
            Ok(found)
        }
    }

    /// Scroll using either `Background` (UIA `ScrollPattern` + `PostMessageW(WM_MOUSEWHEEL)`)
    /// or `Foreground` (`SendInput` + visual pointer feedback).
    pub fn scroll_with_mode(
        hwnd: i64,
        expected_process: &str,
        x: i32,
        y: i32,
        coord_space: CoordSpace,
        delta_y: i32,
        mode: ComputerUseMode,
    ) -> Result<ScrollOutcome, String> {
        if mode == ComputerUseMode::Foreground {
            scroll(hwnd, expected_process, x, y, coord_space, delta_y)?;
            return Ok(ScrollOutcome {
                scrolled_notches: delta_y,
                execution_mode: ComputerUseMode::Foreground,
                method: "send_input".into(),
            });
        }

        check_desktop_interactive()?;
        check_kill_switch()?;
        let (target_hwnd, _proc, _title) = verify_window_process(hwnd, expected_process)?;
        ensure_window_renderable_no_activate(target_hwnd);
        let (sx, sy) = resolve_screen_point(target_hwnd, x, y, coord_space)?;

        let uia_scrolled = with_uia(|automation| {
            let Some(matched) = find_element_in_hwnd(automation, hwnd, None, Some((sx, sy)), 8, 220)? else {
                return Ok(false);
            };
            let walker = unsafe { automation.ControlViewWalker().ok() };
            let mut cur = Some(matched.element);
            while let Some(el) = cur {
                unsafe {
                    if let Ok(pat) = el.GetCurrentPatternAs::<IUIAutomationScrollPattern>(UIA_ScrollPatternId) {
                        let amount = if delta_y >= 4 {
                            ScrollAmount_LargeDecrement
                        } else if delta_y > 0 {
                            ScrollAmount_SmallDecrement
                        } else if delta_y <= -4 {
                            ScrollAmount_LargeIncrement
                        } else {
                            ScrollAmount_SmallIncrement
                        };
                        if pat.Scroll(ScrollAmount_NoAmount, amount).is_ok() {
                            return Ok(true);
                        }
                    }
                    cur = walker.as_ref().and_then(|w| w.GetParentElement(&el).ok());
                }
            }
            Ok(false)
        })
        .unwrap_or(false);

        if uia_scrolled {
            return Ok(ScrollOutcome {
                scrolled_notches: delta_y,
                execution_mode: ComputerUseMode::Background,
                method: "uia_scroll".into(),
            });
        }

        let (child_hwnd, _cx, _cy) = resolve_child_hwnd_at(target_hwnd, sx, sy);
        let wheel_delta = ((delta_y.clamp(-20, 20) * 120) as i16 as u16) as WPARAM;
        let wparam = wheel_delta << 16;
        let lparam = pack_lparam(sx, sy);
        unsafe {
            if PostMessageW(child_hwnd, WM_MOUSEWHEEL, wparam, lparam) == 0 {
                return Err(
                    "Background scroll via UIA and PostMessageW failed; switch execution_mode to `foreground`.".into(),
                );
            }
        }
        Ok(ScrollOutcome {
            scrolled_notches: delta_y,
            execution_mode: ComputerUseMode::Background,
            method: "post_message".into(),
        })
    }

    /// Press key(s) using either `Background` (`PostMessageW` for single non-chord
    /// navigation keys) or `Foreground` (`SendInput`).
    pub fn press_keys_with_mode(
        hwnd: i64,
        expected_process: &str,
        keys: &[String],
        mode: ComputerUseMode,
    ) -> Result<String, String> {
        if mode == ComputerUseMode::Foreground {
            press_keys(hwnd, expected_process, keys)?;
            return Ok("send_input".into());
        }
        if keys.len() != 1 {
            return Err(
                "Multi-key chords cannot be injected safely in `background` mode without stealing focus; \
                 use a UIA click or switch execution_mode to `foreground`."
                    .into(),
            );
        }
        check_desktop_interactive()?;
        check_kill_switch()?;
        let (target_hwnd, _proc, _title) = verify_window_process(hwnd, expected_process)?;
        let vk = parse_vk(&keys[0])?;
        if matches!(vk, VK_CONTROL | VK_SHIFT | VK_MENU) {
            return Err("Bare modifier keys require `foreground` mode.".into());
        }
        unsafe {
            let ok_down = PostMessageW(target_hwnd, WM_KEYDOWN, vk as WPARAM, 0) != 0;
            let ok_up = PostMessageW(target_hwnd, WM_KEYUP, vk as WPARAM, 0) != 0;
            if !ok_down || !ok_up {
                return Err("Background PostMessageW key press was rejected by the target window.".into());
            }
        }
        Ok("post_message".into())
    }

    /// Live OS-verified control probe for Auto-Review (`DenyAskScope::ComputerUse`).
    ///
    /// Queries `hwnd`'s UIA tree directly (so it works accurately even when the
    /// window is occluded behind a fullscreen game or video player) and returns
    /// the verified window identity plus the control under `(x, y)` or `element_id`.
    pub fn inspect_target_for_review(
        hwnd: i64,
        expected_process: &str,
        x: Option<i32>,
        y: Option<i32>,
        coord_space: CoordSpace,
        element_id: Option<usize>,
    ) -> serde_json::Value {
        let (target_hwnd, actual_proc, title) = match verify_window_process(hwnd, expected_process) {
            Ok(info) => info,
            Err(reason) => {
                return serde_json::json!({
                    "status": "unavailable",
                    "reason": reason,
                });
            }
        };
        let point = match (x, y) {
            (Some(px), Some(py)) => resolve_screen_point(target_hwnd, px, py, coord_space).ok(),
            _ => None,
        };
        let probed = with_uia(|automation| find_element_in_hwnd(automation, hwnd, element_id, point, 8, 220));
        match probed {
            Ok(Some(matched)) => serde_json::json!({
                "status": "verified",
                "window": {
                    "hwnd": hwnd,
                    "process_name": actual_proc,
                    "title": title,
                },
                "target_element": {
                    "index": matched.node.index,
                    "name": matched.node.name,
                    "control_type": matched.node.control_type,
                    "automation_id": matched.node.automation_id,
                    "class_name": matched.node.class_name,
                    "patterns": matched.node.patterns,
                }
            }),
            Ok(None) => serde_json::json!({
                "status": "unmatched",
                "window": {
                    "hwnd": hwnd,
                    "process_name": actual_proc,
                    "title": title,
                },
                "reason": "no UIA control matched the target coordinates or element_id",
            }),
            Err(reason) => serde_json::json!({
                "status": "unavailable",
                "window": {
                    "hwnd": hwnd,
                    "process_name": actual_proc,
                    "title": title,
                },
                "reason": reason,
            }),
        }
    }

    fn collect_lnk_files(dir: &Path, depth: usize, out: &mut Vec<InstalledApp>) {
        if depth > 3 || out.len() >= 400 {
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            if out.len() >= 400 {
                break;
            }
            let path = entry.path();
            if path.is_dir() {
                collect_lnk_files(&path, depth + 1, out);
            } else if path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("lnk"))
                && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
            {
                let lower = stem.to_ascii_lowercase();
                if lower.contains("uninstall") || stem.contains("卸载") {
                    continue;
                }
                out.push(InstalledApp {
                    name: stem.to_string(),
                    target_path: path.to_string_lossy().into_owned(),
                });
            }
        }
    }

    /// Enumerate Start Menu shortcuts and well-known Windows built-in apps.
    pub fn list_installed_apps(filter: Option<&str>) -> Vec<InstalledApp> {
        let mut apps = vec![
            InstalledApp {
                name: "记事本 (Notepad)".into(),
                target_path: "notepad.exe".into(),
            },
            InstalledApp {
                name: "计算器 (Calculator)".into(),
                target_path: "calc.exe".into(),
            },
            InstalledApp {
                name: "文件资源管理器 (Explorer)".into(),
                target_path: "explorer.exe".into(),
            },
            InstalledApp {
                name: "Windows 设置 (Settings)".into(),
                target_path: "ms-settings:".into(),
            },
        ];

        for env_key in ["ProgramData", "APPDATA"] {
            if let Ok(base) = std::env::var(env_key) {
                let start_menu = PathBuf::from(base)
                    .join("Microsoft")
                    .join("Windows")
                    .join("Start Menu")
                    .join("Programs");
                collect_lnk_files(&start_menu, 0, &mut apps);
            }
        }

        let needle = filter.map(str::trim).filter(|s| !s.is_empty()).map(str::to_lowercase);
        let mut seen = std::collections::HashSet::new();
        apps.retain(|app| {
            let key = app.name.to_lowercase();
            if !seen.insert(key.clone()) {
                return false;
            }
            match &needle {
                Some(q) => key.contains(q) || app.target_path.to_lowercase().contains(q),
                None => true,
            }
        });
        apps
    }

    /// Launch an installed Windows application by display name or target path.
    /// When `background` is true, requests `SW_SHOWNOACTIVATE` so it avoids
    /// stealing foreground focus from a fullscreen game or video.
    pub fn launch_app(query: &str, background: bool) -> Result<InstalledApp, String> {
        check_desktop_interactive()?;
        check_kill_switch()?;
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Err("`app` query cannot be empty".into());
        }
        let q_lower = trimmed.to_lowercase();
        let all = list_installed_apps(None);
        let matched = all
            .iter()
            .find(|a| a.name.to_lowercase() == q_lower)
            .or_else(|| all.iter().find(|a| a.name.to_lowercase().contains(&q_lower)))
            .or_else(|| all.iter().find(|a| a.target_path.to_lowercase().contains(&q_lower)))
            .cloned()
            .ok_or_else(|| {
                format!(
                    "No Start Menu shortcut or built-in app matched `{trimmed}`. \
                     Try calling `computer_list_windows` if the app is already open."
                )
            })?;

        let verb: Vec<u16> = OsString::from("open").encode_wide().chain(std::iter::once(0)).collect();
        let file: Vec<u16> = OsString::from(&matched.target_path)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let show_cmd = if background { SW_SHOWNOACTIVATE } else { SW_SHOWNORMAL };
        unsafe {
            let hinst = ShellExecuteW(
                0,
                verb.as_ptr(),
                file.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                show_cmd,
            );
            if hinst <= 32 {
                return Err(format!(
                    "ShellExecuteW failed to launch `{}` (`{}`), code={hinst}",
                    matched.name, matched.target_path
                ));
            }
        }
        Ok(matched)
    }
}

#[cfg(target_os = "windows")]
pub use win::{
    assert_foreground_target, capture_window, check_desktop_interactive, check_kill_switch, click, click_with_mode,
    ensure_target_foreground, focus_window, foreground_window_info, inspect_target_for_review, inspect_ui_tree,
    launch_app, list_installed_apps, list_windows, press_keys, press_keys_with_mode, scroll, scroll_with_mode,
    type_text, type_text_with_mode,
};

#[cfg(not(target_os = "windows"))]
pub fn foreground_window_info() -> Option<WindowInfo> {
    None
}

#[cfg(not(target_os = "windows"))]
#[allow(clippy::too_many_arguments)]
pub fn click_with_mode(
    _hwnd: i64,
    _expected_process: &str,
    _x: i32,
    _y: i32,
    _coord_space: CoordSpace,
    _button: MouseButton,
    _double: bool,
    _element_id: Option<usize>,
    _mode: ComputerUseMode,
) -> Result<ClickOutcome, String> {
    Err("Computer Use is currently implemented on Windows only.".into())
}

#[cfg(not(target_os = "windows"))]
#[allow(clippy::too_many_arguments)]
pub fn type_text_with_mode(
    _hwnd: i64,
    _expected_process: &str,
    _text: &str,
    _submit_enter: bool,
    _restore_clipboard: bool,
    _element_id: Option<usize>,
    _mode: ComputerUseMode,
) -> Result<TypeOutcome, String> {
    Err("Computer Use is currently implemented on Windows only.".into())
}

#[cfg(not(target_os = "windows"))]
pub fn scroll_with_mode(
    _hwnd: i64,
    _expected_process: &str,
    _x: i32,
    _y: i32,
    _coord_space: CoordSpace,
    _delta_y: i32,
    _mode: ComputerUseMode,
) -> Result<ScrollOutcome, String> {
    Err("Computer Use is currently implemented on Windows only.".into())
}

#[cfg(not(target_os = "windows"))]
pub fn press_keys_with_mode(
    _hwnd: i64,
    _expected_process: &str,
    _keys: &[String],
    _mode: ComputerUseMode,
) -> Result<String, String> {
    Err("Computer Use is currently implemented on Windows only.".into())
}

#[cfg(not(target_os = "windows"))]
pub fn inspect_target_for_review(
    _hwnd: i64,
    _expected_process: &str,
    _x: Option<i32>,
    _y: Option<i32>,
    _coord_space: CoordSpace,
    _element_id: Option<usize>,
) -> serde_json::Value {
    serde_json::json!({
        "status": "unavailable",
        "reason": "Computer Use is currently implemented on Windows only.",
    })
}

#[cfg(not(target_os = "windows"))]
pub fn list_installed_apps(_filter: Option<&str>) -> Vec<InstalledApp> {
    Vec::new()
}

#[cfg(not(target_os = "windows"))]
pub fn launch_app(_query: &str, _background: bool) -> Result<InstalledApp, String> {
    Err("Computer Use is currently implemented on Windows only.".into())
}

#[cfg(not(target_os = "windows"))]
pub fn list_windows(_filter_process: Option<&str>) -> Result<Vec<WindowInfo>, String> {
    Err("Computer Use is currently implemented on Windows only.".into())
}

#[cfg(not(target_os = "windows"))]
pub fn capture_window(_hwnd: Option<i64>, _max_width: u32) -> Result<CaptureResult, String> {
    Err("Computer Use is currently implemented on Windows only.".into())
}

#[cfg(not(target_os = "windows"))]
pub fn inspect_ui_tree(_hwnd: i64, _max_depth: usize, _max_nodes: usize) -> Result<Vec<UiNode>, String> {
    Err("Computer Use is currently implemented on Windows only.".into())
}

#[cfg(not(target_os = "windows"))]
pub fn focus_window(_hwnd: i64, _expected_process: &str) -> Result<WindowInfo, String> {
    Err("Computer Use is currently implemented on Windows only.".into())
}

#[cfg(not(target_os = "windows"))]
pub fn click(
    _hwnd: i64,
    _expected_process: &str,
    _x: i32,
    _y: i32,
    _coord_space: CoordSpace,
    _button: MouseButton,
    _double: bool,
) -> Result<(i32, i32), String> {
    Err("Computer Use is currently implemented on Windows only.".into())
}

#[cfg(not(target_os = "windows"))]
pub fn type_text(
    _hwnd: i64,
    _expected_process: &str,
    _text: &str,
    _submit_enter: bool,
    _restore_clipboard: bool,
) -> Result<(), String> {
    Err("Computer Use is currently implemented on Windows only.".into())
}

#[cfg(not(target_os = "windows"))]
pub fn press_keys(_hwnd: i64, _expected_process: &str, _keys: &[String]) -> Result<(), String> {
    Err("Computer Use is currently implemented on Windows only.".into())
}

#[cfg(not(target_os = "windows"))]
pub fn scroll(
    _hwnd: i64,
    _expected_process: &str,
    _x: i32,
    _y: i32,
    _coord_space: CoordSpace,
    _delta_y: i32,
) -> Result<(), String> {
    Err("Computer Use is currently implemented on Windows only.".into())
}

#[cfg(test)]
mod unit_tests {
    use super::*;

    #[test]
    fn classify_foreground_distinguishes_target_self_and_third_party() {
        assert_eq!(classify_foreground(100, 42, 100, 99), ForegroundPlan::AlreadyTarget);
        // Meridian itself holds foreground after user clicked Approve -> safe to hand back.
        assert_eq!(classify_foreground(200, 99, 100, 99), ForegroundPlan::RestoreFromSelf);
        // Unrelated third-party window owns foreground -> refuse loudly.
        assert_eq!(classify_foreground(300, 777, 100, 99), ForegroundPlan::RefuseThirdParty);
        // Null foreground handle must never trigger self-restore even if pid matches.
        assert_eq!(classify_foreground(0, 99, 100, 99), ForegroundPlan::RefuseThirdParty);
    }

    #[test]
    fn cursor_motion_threshold_filters_jitter_and_detects_active_movement() {
        assert!(!cursor_moved_beyond((500, 500), (504, 496), 4));
        assert!(cursor_moved_beyond((500, 500), (505, 500), 4));
        assert!(cursor_moved_beyond((500, 500), (500, 495), 4));
    }
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use super::*;

    #[test]
    fn foreground_assertion_rejects_bogus_hwnd() {
        let err = assert_foreground_target(0x00FF_FFFF_FFFF, "Feishu.exe").unwrap_err();
        assert!(err.contains("no longer exists") || err.contains("mismatch"), "{err}");
    }
}
