// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! Hybrid Cross-Platform OS Desktop Controller + [`DesktopTool`] (implementing [`yq_core::Tool`]).
//!
//! Architecture:
//! - [`DesktopBackend`] abstracts OS window enumeration, active UI Automation tree inspection
//!   (Windows UIA `System.Windows.Automation`, macOS `AXUIElement`/`osascript`, Linux
//!   `wmctrl`/`xdotool`/AT-SPI2 fallback), window focus, screen capture, clipboard, and
//!   physical input actuation.
//! - [`MockDesktopBackend`] provides a deterministic in-memory backend for unit and
//!   integration tests without touching the host display or clipboard.
//! - [`DesktopController`] routes EVERY operation through [`evaluate_desktop_action`],
//!   enforcing Tier 2 operator approval, taint escalation (`UntrustedWeb`/`UntrustedGui`),
//!   emergency stop, and mandatory human takeover on password/2FA/CAPTCHA/payment controls.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use tokio::sync::Mutex as AsyncMutex;
use yq_core::net::strip_external_content;
use yq_core::{Tool, ToolDefinition, ToolError, WorkspaceBoundary};
use yq_redact::redact_secrets;

use crate::dpi::{CaptureTransform, DpiError, PhysicalRect, SetOfMarkCatalog};
use crate::safety::{
    ActionDecision, DesktopActionContext, DesktopActionKind, Provenance, SafetyPolicy, TaintSet,
    TakeoverCategory, evaluate_desktop_action,
};

const MAX_TOOL_OUTPUT_BYTES: usize = 96 * 1024;

/// Valid 1x1 transparent PNG payload used by [`MockDesktopBackend::capture_screen`].
pub const MINIMAL_PNG_1X1: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
    0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE,
    0x42, 0x60, 0x82,
];

/// Compile-time JSON Schema for [`DesktopTool`] (KV-cache prefix stable).
pub const DESKTOP_TOOL_SCHEMA: &str = r#"{"type":"object","properties":{"action":{"type":"string","enum":["list_windows","inspect_ui_tree","focus_window","capture_screen","clipboard_read","clipboard_write","invoke_control","click_mark","click_physical","type_text"],"description":"Desktop automation operation to perform"},"max_nodes":{"type":"integer","description":"Maximum UIA/AX control nodes to collect (for action=inspect_ui_tree, default 80)"},"title_or_pid":{"type":"string","description":"Window title substring or numeric PID (for action=focus_window)"},"save_path":{"type":"string","description":"Destination PNG path (for action=capture_screen)"},"text":{"type":"string","description":"Text to write to clipboard or type (for clipboard_write/type_text)"},"ref_id":{"type":"string","description":"Desktop UI control reference e.g. u1 (for action=invoke_control)"},"mark_id":{"type":"integer","description":"Set-of-Mark integer tag e.g. 1 (for action=click_mark)"},"x":{"type":"integer","description":"Physical desktop X coordinate (for action=click_physical)"},"y":{"type":"integer","description":"Physical desktop Y coordinate (for action=click_physical)"}},"required":["action"]}"#;

const DESKTOP_TOOL_DESCRIPTION: &str = "跨平台原生桌面自动化控制（Windows UIA / macOS AX / Linux wmctrl+xdotool）：支持 list_windows/inspect_ui_tree/focus_window/capture_screen/clipboard_read/clipboard_write/invoke_control/click_mark/click_physical/type_text。所有写操作与输入均受安全策略、污点升级、紧急停止与密码/验证码/支付人工接管约束。";

/// Errors returned by desktop automation backends or [`DesktopController`].
#[derive(Debug, Error)]
pub enum DesktopError {
    #[error("desktop operation unsupported on current platform: {0}")]
    UnsupportedPlatform(String),

    #[error("OS automation command failed: {0}")]
    CommandFailed(String),

    #[error("window not found matching '{0}'")]
    WindowNotFound(String),

    #[error("UI control reference '{0}' not found in latest UI tree snapshot")]
    ControlNotFound(String),

    #[error("no desktop UI tree snapshot captured yet; call inspect_active_ui_tree() first")]
    NoUiTreeSnapshot,

    #[error("desktop action denied by safety policy: {0}")]
    PolicyDenied(String),

    #[error("operator approval required (escalated_by_taint={escalated_by_taint}): {reason}")]
    ApprovalRequired {
        reason: String,
        escalated_by_taint: bool,
    },

    #[error("mandatory human takeover required ({category:?}): {reason}")]
    HumanTakeoverRequired {
        category: TakeoverCategory,
        reason: String,
    },

    #[error(transparent)]
    Dpi(#[from] DpiError),

    #[error("filesystem error: {0}")]
    Io(#[from] std::io::Error),
}

/// Top-level visible OS window metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowInfo {
    pub pid: u32,
    pub process_name: String,
    pub title: String,
    pub handle: Option<String>,
    pub is_active: bool,
    pub rect: Option<PhysicalRect>,
}

/// Single control node returned by UI Automation / AXUIElement / AT-SPI2 inspection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiControlNode {
    pub ref_id: String,
    pub name: String,
    pub control_type: String,
    pub automation_id: Option<String>,
    pub rect: Option<PhysicalRect>,
    pub is_enabled: bool,
    pub is_password: bool,
    pub value: Option<String>,
}

/// Captured desktop UI tree snapshot paired with Set-of-Mark overlays and compact YAML.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiTreeSnapshot {
    pub epoch: u64,
    pub window_title: String,
    pub nodes: Vec<UiControlNode>,
    pub som: SetOfMarkCatalog,
    pub yaml: String,
}

/// Cross-platform OS desktop automation backend trait.
#[async_trait]
pub trait DesktopBackend: Send + Sync {
    /// Lists visible top-level desktop windows.
    async fn list_windows(&self) -> Result<Vec<WindowInfo>, DesktopError>;

    /// Inspects the currently focused window's UI control tree up to `max_nodes` controls.
    async fn inspect_active_ui_tree(
        &self,
        max_nodes: usize,
    ) -> Result<(String, Vec<UiControlNode>), DesktopError>;

    /// Brings the window matching `title_or_pid` to the foreground.
    async fn focus_window(&self, title_or_pid: &str) -> Result<WindowInfo, DesktopError>;

    /// Captures the virtual desktop screen as a PNG file saved to `save_path`.
    async fn capture_screen(&self, save_path: &Path) -> Result<PathBuf, DesktopError>;

    /// Reads the current plain-text OS clipboard contents.
    async fn clipboard_read(&self) -> Result<String, DesktopError>;

    /// Writes plain text to the OS clipboard.
    async fn clipboard_write(&self, text: &str) -> Result<(), DesktopError>;

    /// Invokes or clicks a previously inspected [`UiControlNode`].
    async fn invoke_control(&self, control: &UiControlNode) -> Result<(), DesktopError>;

    /// Dispatches a physical left mouse click at virtual-desktop pixels `(x, y)`.
    async fn click_physical(&self, x: i32, y: i32) -> Result<(), DesktopError>;

    /// Types text into the currently focused desktop control.
    async fn type_text(&self, text: &str) -> Result<(), DesktopError>;
}

/// Production cross-platform OS desktop backend (Windows UIA/PowerShell, macOS `osascript`,
/// Linux `wmctrl`/`xdotool`/AT-SPI2).
#[derive(Debug, Clone, Default)]
pub struct OsDesktopBackend;

impl OsDesktopBackend {
    /// Creates a new [`OsDesktopBackend`].
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl DesktopBackend for OsDesktopBackend {
    async fn list_windows(&self) -> Result<Vec<WindowInfo>, DesktopError> {
        os_impl::list_windows().await
    }

    async fn inspect_active_ui_tree(
        &self,
        max_nodes: usize,
    ) -> Result<(String, Vec<UiControlNode>), DesktopError> {
        os_impl::inspect_active_ui_tree(max_nodes).await
    }

    async fn focus_window(&self, title_or_pid: &str) -> Result<WindowInfo, DesktopError> {
        os_impl::focus_window(title_or_pid).await
    }

    async fn capture_screen(&self, save_path: &Path) -> Result<PathBuf, DesktopError> {
        if let Some(parent) = save_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            tokio::fs::create_dir_all(parent).await?;
        }
        os_impl::capture_screen(save_path).await
    }

    async fn clipboard_read(&self) -> Result<String, DesktopError> {
        os_impl::clipboard_read().await
    }

    async fn clipboard_write(&self, text: &str) -> Result<(), DesktopError> {
        os_impl::clipboard_write(text).await
    }

    async fn invoke_control(&self, control: &UiControlNode) -> Result<(), DesktopError> {
        if let Some(rect) = control.rect {
            let (cx, cy) = rect.center();
            self.click_physical(cx, cy).await
        } else {
            Err(DesktopError::CommandFailed(format!(
                "control '{}' has no bounding rectangle for invocation",
                control.ref_id
            )))
        }
    }

    async fn click_physical(&self, x: i32, y: i32) -> Result<(), DesktopError> {
        os_impl::click_physical(x, y).await
    }

    async fn type_text(&self, text: &str) -> Result<(), DesktopError> {
        os_impl::type_text(text).await
    }
}

/// Parses PowerShell `ConvertTo-Json` window listing output (handles both JSON object and array).
pub fn parse_windows_json(raw: &str) -> Vec<WindowInfo> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let parsed: Value = match serde_json::from_str(trimmed) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let items: Vec<&Value> = match &parsed {
        Value::Array(arr) => arr.iter().collect(),
        Value::Object(_) => vec![&parsed],
        _ => Vec::new(),
    };
    items
        .into_iter()
        .filter_map(|obj| {
            let title = obj
                .get("MainWindowTitle")
                .or_else(|| obj.get("title"))
                .and_then(Value::as_str)?
                .trim()
                .to_string();
            if title.is_empty() {
                return None;
            }
            let pid = obj
                .get("Id")
                .or_else(|| obj.get("pid"))
                .and_then(Value::as_u64)
                .unwrap_or(0) as u32;
            let process_name = obj
                .get("ProcessName")
                .or_else(|| obj.get("process_name"))
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string();
            let handle = obj
                .get("Handle")
                .or_else(|| obj.get("handle"))
                .and_then(|v| match v {
                    Value::String(s) => Some(s.clone()),
                    Value::Number(n) => Some(n.to_string()),
                    _ => None,
                });
            Some(WindowInfo {
                pid,
                process_name,
                title,
                handle,
                is_active: obj
                    .get("is_active")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                rect: None,
            })
        })
        .collect()
}

/// Parses JSON emitted by UIA / AT-SPI2 inspection scripts into `(window_title, nodes)`.
pub fn parse_uia_nodes_json(raw: &str) -> (String, Vec<UiControlNode>) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return ("Unknown Window".to_string(), Vec::new());
    }
    let parsed: Value = match serde_json::from_str(trimmed) {
        Ok(v) => v,
        Err(_) => return ("Unknown Window".to_string(), Vec::new()),
    };
    let window_title = parsed
        .get("windowTitle")
        .or_else(|| parsed.get("window_title"))
        .and_then(Value::as_str)
        .unwrap_or("Active Window")
        .to_string();

    let raw_nodes: Vec<&Value> = match parsed.get("nodes") {
        Some(Value::Array(arr)) => arr.iter().collect(),
        Some(obj @ Value::Object(_)) => vec![obj],
        _ => Vec::new(),
    };

    let mut nodes = Vec::with_capacity(raw_nodes.len());
    for (idx, item) in raw_nodes.into_iter().enumerate() {
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let control_type = item
            .get("controlType")
            .or_else(|| item.get("control_type"))
            .and_then(Value::as_str)
            .unwrap_or("Control")
            .trim_start_matches("ControlType.")
            .to_string();
        let automation_id = item
            .get("automationId")
            .or_else(|| item.get("automation_id"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let is_enabled = item
            .get("isEnabled")
            .or_else(|| item.get("is_enabled"))
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let is_password = item
            .get("isPassword")
            .or_else(|| item.get("is_password"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || looks_like_password_control(&name, &control_type);
        let rect = parse_rect_value(item.get("rect"));
        let value = item
            .get("value")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|v| {
                if is_password {
                    "[PASSWORD_REDACTED]".to_string()
                } else {
                    redact_secrets(v)
                }
            });

        nodes.push(UiControlNode {
            ref_id: format!("u{}", idx + 1),
            name,
            control_type,
            automation_id,
            rect,
            is_enabled,
            is_password,
            value,
        });
    }
    (window_title, nodes)
}

/// Escapes special metacharacters for Windows `SendKeys::SendWait`.
pub fn escape_windows_sendkeys(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 8);
    for ch in input.chars() {
        match ch {
            '+' | '^' | '%' | '~' | '(' | ')' | '{' | '}' | '[' | ']' => {
                out.push('{');
                out.push(ch);
                out.push('}');
            }
            '\n' => out.push_str("{ENTER}"),
            '\r' => {}
            other => out.push(other),
        }
    }
    out
}

fn parse_rect_value(val: Option<&Value>) -> Option<PhysicalRect> {
    let obj = val?.as_object()?;
    let left = obj.get("left")?.as_f64()?.round() as i32;
    let top = obj.get("top")?.as_f64()?.round() as i32;
    let width = obj.get("width")?.as_f64()?.max(0.0).round() as u32;
    let height = obj.get("height")?.as_f64()?.max(0.0).round() as u32;
    if width == 0 || height == 0 {
        None
    } else {
        Some(PhysicalRect::new(left, top, width, height))
    }
}

fn looks_like_password_control(name: &str, control_type: &str) -> bool {
    let lower_name = name.to_lowercase();
    let lower_type = control_type.to_ascii_lowercase();
    lower_type.contains("password")
        || lower_name.contains("password")
        || lower_name.contains("passwd")
        || lower_name.contains("密码")
        || lower_name.contains("口令")
}

#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
const OS_COMMAND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
async fn run_command_capture(
    program: &str,
    args: &[&str],
    envs: &[(&str, &str)],
    stdin_bytes: Option<&[u8]>,
) -> Result<String, DesktopError> {
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt as _;
    use tokio::process::Command;

    let mut cmd = Command::new(program);
    cmd.args(args)
        .kill_on_drop(true)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in envs {
        cmd.env(k, v);
    }
    if stdin_bytes.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| DesktopError::CommandFailed(format!("failed to spawn '{program}': {e}")))?;

    let exec = async {
        if let Some((payload, mut stdin)) = stdin_bytes.zip(child.stdin.take()) {
            stdin.write_all(payload).await.map_err(|e| {
                DesktopError::CommandFailed(format!("failed writing stdin to '{program}': {e}"))
            })?;
            drop(stdin);
        }

        let output = child.wait_with_output().await.map_err(|e| {
            DesktopError::CommandFailed(format!("failed waiting on '{program}': {e}"))
        })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(DesktopError::CommandFailed(format!(
                "'{program}' exited with {}: {}",
                output.status,
                redact_secrets(stderr.trim())
            )));
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    };

    match tokio::time::timeout(OS_COMMAND_TIMEOUT, exec).await {
        Ok(result) => result,
        Err(_) => Err(DesktopError::CommandFailed(format!(
            "'{program}' timed out after {}s",
            OS_COMMAND_TIMEOUT.as_secs()
        ))),
    }
}

#[cfg(target_os = "linux")]
async fn run_command_stdin_no_output(
    program: &str,
    args: &[&str],
    stdin_bytes: &[u8],
) -> Result<(), DesktopError> {
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt as _;
    use tokio::process::Command;

    let mut cmd = Command::new(program);
    cmd.args(args)
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    let mut child = cmd
        .spawn()
        .map_err(|e| DesktopError::CommandFailed(format!("failed to spawn '{program}': {e}")))?;

    let exec = async {
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(stdin_bytes).await.map_err(|e| {
                DesktopError::CommandFailed(format!("failed writing stdin to '{program}': {e}"))
            })?;
            drop(stdin);
        }

        let status = child.wait().await.map_err(|e| {
            DesktopError::CommandFailed(format!("failed waiting on '{program}': {e}"))
        })?;
        if !status.success() {
            return Err(DesktopError::CommandFailed(format!(
                "'{program}' exited with {status}"
            )));
        }
        Ok(())
    };

    match tokio::time::timeout(OS_COMMAND_TIMEOUT, exec).await {
        Ok(result) => result,
        Err(_) => Err(DesktopError::CommandFailed(format!(
            "'{program}' timed out after {}s",
            OS_COMMAND_TIMEOUT.as_secs()
        ))),
    }
}

#[cfg(target_os = "windows")]
mod os_impl {
    use std::path::{Path, PathBuf};

    use super::{
        DesktopError, UiControlNode, WindowInfo, escape_windows_sendkeys, parse_uia_nodes_json,
        parse_windows_json, run_command_capture,
    };

    const PS_LIST_WINDOWS: &str = r"[Console]::OutputEncoding = [System.Text.Encoding]::UTF8;
Get-Process | Where-Object { $_.MainWindowHandle -ne 0 -and $_.MainWindowTitle } |
  Select-Object Id, ProcessName, MainWindowTitle, @{N='Handle';E={$_.MainWindowHandle.ToInt64().ToString()}} |
  ConvertTo-Json -Compress";

    const PS_INSPECT_UIA: &str = r#"[Console]::OutputEncoding = [System.Text.Encoding]::UTF8;
Add-Type -TypeDefinition 'using System; using System.Runtime.InteropServices; public static class WinDpi { [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(IntPtr dpiContext); }';
try { [WinDpi]::SetProcessDpiAwarenessContext([IntPtr](-4)) | Out-Null } catch {}
Add-Type -AssemblyName UIAutomationClient;
Add-Type -AssemblyName UIAutomationTypes;
$maxNodes = [int]$env:YUNQI_MAX_NODES;
if ($maxNodes -le 0) { $maxNodes = 80 }
$root = [System.Windows.Automation.AutomationElement]::FocusedElement;
if ($null -eq $root) { $root = [System.Windows.Automation.AutomationElement]::RootElement }
$walker = [System.Windows.Automation.TreeWalker]::ControlViewWalker;
while ($null -ne $root) {
  $parent = $walker.GetParent($root);
  if ($null -eq $parent -or $parent -eq [System.Windows.Automation.AutomationElement]::RootElement) { break }
  $root = $parent;
}
$winTitle = $root.Current.Name;
$queue = New-Object System.Collections.Generic.Queue[object];
$queue.Enqueue($root);
$nodes = New-Object System.Collections.Generic.List[object];
while ($queue.Count -gt 0 -and $nodes.Count -lt $maxNodes) {
  $cur = $queue.Dequeue();
  $c = $cur.Current;
  $r = $c.BoundingRectangle;
  $rectObj = $null;
  if (-not $r.IsEmpty -and -not [double]::IsInfinity($r.Width) -and -not [double]::IsInfinity($r.Height)) {
    $rectObj = @{ left = $r.Left; top = $r.Top; width = $r.Width; height = $r.Height };
  }
  if ($c.Name -or $c.ControlType.ProgrammaticName) {
    $nodes.Add(@{
      name = $c.Name;
      controlType = $c.ControlType.ProgrammaticName;
      automationId = $c.AutomationId;
      isEnabled = $c.IsEnabled;
      isPassword = $c.IsPassword;
      rect = $rectObj;
    });
  }
  $child = $walker.GetFirstChild($cur);
  while ($null -ne $child -and ($nodes.Count + $queue.Count) -lt ($maxNodes * 2)) {
    $queue.Enqueue($child);
    $child = $walker.GetNextSibling($child);
  }
}
@{ windowTitle = $winTitle; nodes = $nodes } | ConvertTo-Json -Depth 5 -Compress"#;

    const PS_FOCUS_WINDOW: &str = r#"[Console]::OutputEncoding = [System.Text.Encoding]::UTF8;
$target = $env:YUNQI_TARGET_WINDOW;
$proc = $null;
$pidNum = 0;
if ([int]::TryParse($target, [ref]$pidNum)) {
  $proc = Get-Process -Id $pidNum -ErrorAction SilentlyContinue | Where-Object { $_.MainWindowHandle -ne 0 } | Select-Object -First 1;
} else {
  $proc = Get-Process | Where-Object { $_.MainWindowHandle -ne 0 -and $_.MainWindowTitle -like "*$target*" } | Select-Object -First 1;
}
if ($null -eq $proc) { Write-Error "Window not found"; exit 1 }
Add-Type -TypeDefinition 'using System; using System.Runtime.InteropServices; public static class WinFocus { [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr hWnd); [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr hWnd, int nCmdShow); }';
[WinFocus]::ShowWindow($proc.MainWindowHandle, 9) | Out-Null;
[WinFocus]::SetForegroundWindow($proc.MainWindowHandle) | Out-Null;
$proc | Select-Object Id, ProcessName, MainWindowTitle, @{N='Handle';E={$_.MainWindowHandle.ToInt64().ToString()}}, @{N='is_active';E={$true}} | ConvertTo-Json -Compress"#;

    const PS_CAPTURE_SCREEN: &str = r#"Add-Type -TypeDefinition 'using System; using System.Runtime.InteropServices; public static class WinDpi { [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(IntPtr dpiContext); }';
try { [WinDpi]::SetProcessDpiAwarenessContext([IntPtr](-4)) | Out-Null } catch {}
Add-Type -AssemblyName System.Windows.Forms;
Add-Type -AssemblyName System.Drawing;
$bounds = [System.Windows.Forms.SystemInformation]::VirtualScreen;
$bmp = New-Object System.Drawing.Bitmap($bounds.Width, $bounds.Height);
$gfx = [System.Drawing.Graphics]::FromImage($bmp);
$gfx.CopyFromScreen($bounds.Left, $bounds.Top, 0, 0, $bounds.Size);
$bmp.Save($env:YUNQI_CAPTURE_PATH, [System.Drawing.Imaging.ImageFormat]::Png);
$gfx.Dispose();
$bmp.Dispose();"#;

    const PS_CLICK_PHYSICAL: &str = r#"Add-Type -TypeDefinition 'using System; using System.Runtime.InteropServices; public static class WinMouse { [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(IntPtr dpiContext); [DllImport("user32.dll")] public static extern bool SetCursorPos(int X, int Y); [DllImport("user32.dll")] public static extern void mouse_event(uint dwFlags, uint dx, uint dy, uint dwData, int dwExtraInfo); }';
try { [WinMouse]::SetProcessDpiAwarenessContext([IntPtr](-4)) | Out-Null } catch {}
$x = [int]$env:YUNQI_CLICK_X;
$y = [int]$env:YUNQI_CLICK_Y;
[WinMouse]::SetCursorPos($x, $y) | Out-Null;
[WinMouse]::mouse_event(0x0002, 0, 0, 0, 0);
[WinMouse]::mouse_event(0x0004, 0, 0, 0, 0);"#;

    const PS_CLIPBOARD_WRITE: &str = r"[Console]::InputEncoding = [System.Text.Encoding]::UTF8;
$text = [Console]::In.ReadToEnd();
if ([string]::IsNullOrEmpty($text)) {
  Add-Type -AssemblyName System.Windows.Forms;
  [System.Windows.Forms.Clipboard]::Clear();
} else {
  Set-Clipboard -Value $text;
}";

    const PS_TYPE_TEXT: &str = r"[Console]::InputEncoding = [System.Text.Encoding]::UTF8;
$text = [Console]::In.ReadToEnd();
if (-not [string]::IsNullOrEmpty($text)) {
  Add-Type -AssemblyName System.Windows.Forms;
  [System.Windows.Forms.SendKeys]::SendWait($text);
}";

    pub async fn list_windows() -> Result<Vec<WindowInfo>, DesktopError> {
        let out = run_command_capture(
            "powershell",
            &["-NoProfile", "-NonInteractive", "-Command", PS_LIST_WINDOWS],
            &[],
            None,
        )
        .await?;
        Ok(parse_windows_json(&out))
    }

    pub async fn inspect_active_ui_tree(
        max_nodes: usize,
    ) -> Result<(String, Vec<UiControlNode>), DesktopError> {
        let cap = max_nodes.clamp(1, 500).to_string();
        let out = run_command_capture(
            "powershell",
            &["-NoProfile", "-NonInteractive", "-Command", PS_INSPECT_UIA],
            &[("YUNQI_MAX_NODES", cap.as_str())],
            None,
        )
        .await?;
        Ok(parse_uia_nodes_json(&out))
    }

    pub async fn focus_window(title_or_pid: &str) -> Result<WindowInfo, DesktopError> {
        let out = run_command_capture(
            "powershell",
            &["-NoProfile", "-NonInteractive", "-Command", PS_FOCUS_WINDOW],
            &[("YUNQI_TARGET_WINDOW", title_or_pid)],
            None,
        )
        .await
        .map_err(|_| DesktopError::WindowNotFound(title_or_pid.to_string()))?;
        parse_windows_json(&out)
            .into_iter()
            .next()
            .ok_or_else(|| DesktopError::WindowNotFound(title_or_pid.to_string()))
    }

    pub async fn capture_screen(save_path: &Path) -> Result<PathBuf, DesktopError> {
        let path_str = save_path.to_string_lossy().into_owned();
        run_command_capture(
            "powershell",
            &[
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                PS_CAPTURE_SCREEN,
            ],
            &[("YUNQI_CAPTURE_PATH", path_str.as_str())],
            None,
        )
        .await?;
        Ok(save_path.to_path_buf())
    }

    pub async fn clipboard_read() -> Result<String, DesktopError> {
        run_command_capture(
            "powershell",
            &[
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "[Console]::OutputEncoding = [System.Text.Encoding]::UTF8; Get-Clipboard -Raw",
            ],
            &[],
            None,
        )
        .await
    }

    pub async fn clipboard_write(text: &str) -> Result<(), DesktopError> {
        run_command_capture(
            "powershell",
            &[
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                PS_CLIPBOARD_WRITE,
            ],
            &[],
            Some(text.as_bytes()),
        )
        .await?;
        Ok(())
    }

    pub async fn click_physical(x: i32, y: i32) -> Result<(), DesktopError> {
        let xs = x.to_string();
        let ys = y.to_string();
        run_command_capture(
            "powershell",
            &[
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                PS_CLICK_PHYSICAL,
            ],
            &[
                ("YUNQI_CLICK_X", xs.as_str()),
                ("YUNQI_CLICK_Y", ys.as_str()),
            ],
            None,
        )
        .await?;
        Ok(())
    }

    pub async fn type_text(text: &str) -> Result<(), DesktopError> {
        let escaped = escape_windows_sendkeys(text);
        if escaped.is_empty() {
            return Ok(());
        }
        run_command_capture(
            "powershell",
            &["-NoProfile", "-NonInteractive", "-Command", PS_TYPE_TEXT],
            &[],
            Some(escaped.as_bytes()),
        )
        .await?;
        Ok(())
    }
}

#[cfg(target_os = "macos")]
mod os_impl {
    use std::path::{Path, PathBuf};

    use super::{DesktopError, UiControlNode, WindowInfo, run_command_capture};

    pub async fn list_windows() -> Result<Vec<WindowInfo>, DesktopError> {
        let script = r#"tell application "System Events"
            set out to ""
            repeat with p in (every process whose visible is true)
                set pname to name of p
                set ppid to unix id of p
                repeat with w in (every window of p)
                    set wname to name of w
                    set out to out & ppid & tab & pname & tab & wname & linefeed
                end repeat
            end repeat
            return out
        end tell"#;
        let out = run_command_capture("osascript", &["-e", script], &[], None).await?;
        let mut windows = Vec::new();
        for line in out.lines() {
            let parts: Vec<&str> = line.split('\t').collect();
            if parts.len() >= 3 {
                windows.push(WindowInfo {
                    pid: parts[0].trim().parse::<u32>().unwrap_or(0),
                    process_name: parts[1].trim().to_string(),
                    title: parts[2].trim().to_string(),
                    handle: None,
                    is_active: false,
                    rect: None,
                });
            }
        }
        Ok(windows)
    }

    pub async fn inspect_active_ui_tree(
        max_nodes: usize,
    ) -> Result<(String, Vec<UiControlNode>), DesktopError> {
        let limit = max_nodes.clamp(1, 200);
        let script = format!(
            r#"tell application "System Events"
            set p to first process whose frontmost is true
            set wtitle to name of p
            set out to wtitle & linefeed
            set elems to entire contents of front window of p
            set idx to 0
            repeat with e in elems
                set idx to idx + 1
                if idx > {limit} then exit repeat
                try
                    set erole to role of e
                    set ename to title of e
                    if ename is missing value then set ename to description of e
                    if ename is missing value then set ename to ""
                    set out to out & erole & tab & ename & linefeed
                end try
            end repeat
            return out
        end tell"#
        );
        let out = run_command_capture("osascript", &["-e", &script], &[], None).await?;
        let mut lines = out.lines();
        let title = lines.next().unwrap_or("Active Window").trim().to_string();
        let mut nodes = Vec::new();
        for (i, line) in lines.enumerate() {
            let mut parts = line.splitn(2, '\t');
            let role = parts.next().unwrap_or("AXUnknown").trim().to_string();
            let name = parts.next().unwrap_or("").trim().to_string();
            let is_password = role.eq_ignore_ascii_case("AXSecureTextField")
                || name.to_lowercase().contains("password");
            nodes.push(UiControlNode {
                ref_id: format!("u{}", i + 1),
                name,
                control_type: role,
                automation_id: None,
                rect: None,
                is_enabled: true,
                is_password,
                value: None,
            });
        }
        Ok((title, nodes))
    }

    pub async fn focus_window(title_or_pid: &str) -> Result<WindowInfo, DesktopError> {
        let script = r#"on run argv
            set target to item 1 of argv
            tell application "System Events"
                repeat with p in (every process whose visible is true)
                    if (name of p as text) contains target or ((unix id of p) as text) is target then
                        set frontmost of p to true
                        return (unix id of p as text) & tab & (name of p as text)
                    end if
                end repeat
            end tell
            error "Window not found"
        end run"#;
        let out = run_command_capture("osascript", &["-e", script, "--", title_or_pid], &[], None)
            .await
            .map_err(|_| DesktopError::WindowNotFound(title_or_pid.to_string()))?;
        let parts: Vec<&str> = out.trim().split('\t').collect();
        Ok(WindowInfo {
            pid: parts
                .first()
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(0),
            process_name: parts.get(1).copied().unwrap_or(title_or_pid).to_string(),
            title: parts.get(1).copied().unwrap_or(title_or_pid).to_string(),
            handle: None,
            is_active: true,
            rect: None,
        })
    }

    pub async fn capture_screen(save_path: &Path) -> Result<PathBuf, DesktopError> {
        let path_str = save_path.to_string_lossy().into_owned();
        run_command_capture("screencapture", &["-x", "--", &path_str], &[], None).await?;
        Ok(save_path.to_path_buf())
    }

    pub async fn clipboard_read() -> Result<String, DesktopError> {
        run_command_capture("pbpaste", &[], &[], None).await
    }

    pub async fn clipboard_write(text: &str) -> Result<(), DesktopError> {
        run_command_capture("pbcopy", &[], &[], Some(text.as_bytes())).await?;
        Ok(())
    }

    pub async fn click_physical(x: i32, y: i32) -> Result<(), DesktopError> {
        let xs = x.to_string();
        let ys = y.to_string();
        let script = r#"on run argv
            tell application "System Events"
                click at {item 1 of argv as integer, item 2 of argv as integer}
            end tell
        end run"#;
        run_command_capture("osascript", &["-e", script, "--", &xs, &ys], &[], None).await?;
        Ok(())
    }

    pub async fn type_text(text: &str) -> Result<(), DesktopError> {
        let script = r#"on run argv
            tell application "System Events"
                keystroke (item 1 of argv)
            end tell
        end run"#;
        run_command_capture("osascript", &["-e", script, "--", text], &[], None).await?;
        Ok(())
    }
}

#[cfg(target_os = "linux")]
mod os_impl {
    use std::path::{Path, PathBuf};

    use super::{
        DesktopError, UiControlNode, WindowInfo, parse_uia_nodes_json, run_command_capture,
        run_command_stdin_no_output,
    };

    const PY_ATSPI_INSPECT: &str = r#"import json, os, sys
try:
    import pyatspi
except Exception as exc:
    sys.stderr.write(f"pyatspi unavailable: {exc}\n")
    sys.exit(1)
max_nodes = int(os.environ.get("YUNQI_MAX_NODES", "80"))
desktop = pyatspi.Registry.getDesktop(0)
active_win = None
for app in desktop:
    if app is None:
        continue
    for win in app:
        try:
            if win.getState().contains(pyatspi.STATE_ACTIVE):
                active_win = win
                break
        except Exception:
            pass
    if active_win is not None:
        break
if active_win is None:
    print(json.dumps({"windowTitle": "Desktop", "nodes": []}))
    sys.exit(0)
queue = [active_win]
nodes = []
while queue and len(nodes) < max_nodes:
    cur = queue.pop(0)
    try:
        role = cur.getRoleName()
        name = cur.name or ""
        st = cur.getState()
        rect = None
        try:
            comp = cur.queryComponent()
            ext = comp.getExtents(pyatspi.DESKTOP_COORDS)
            if ext.width > 0 and ext.height > 0:
                rect = {"left": ext.x, "top": ext.y, "width": ext.width, "height": ext.height}
        except Exception:
            pass
        nodes.append({
            "name": name,
            "controlType": role,
            "isEnabled": st.contains(pyatspi.STATE_ENABLED),
            "isPassword": role == "password text",
            "rect": rect,
        })
        for i in range(cur.childCount):
            child = cur.getChildAtIndex(i)
            if child is not None and len(nodes) + len(queue) < max_nodes * 2:
                queue.append(child)
    except Exception:
        pass
print(json.dumps({"windowTitle": active_win.name or "Active Window", "nodes": nodes}))"#;

    pub async fn list_windows() -> Result<Vec<WindowInfo>, DesktopError> {
        if let Ok(out) = run_command_capture("wmctrl", &["-lp"], &[], None).await {
            let mut windows = Vec::new();
            for line in out.lines() {
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() >= 5 {
                    let handle = parts[0].to_string();
                    let pid = parts[2].parse::<u32>().unwrap_or(0);
                    let title = parts[4..].join(" ");
                    windows.push(WindowInfo {
                        pid,
                        process_name: parts[3].to_string(),
                        title,
                        handle: Some(handle),
                        is_active: false,
                        rect: None,
                    });
                }
            }
            return Ok(windows);
        }

        let ids = run_command_capture(
            "xdotool",
            &["search", "--onlyvisible", "--name", "."],
            &[],
            None,
        )
        .await?;
        let mut windows = Vec::new();
        for id in ids.lines().take(64) {
            let trimmed = id.trim();
            if trimmed.is_empty() {
                continue;
            }
            let title = run_command_capture("xdotool", &["getwindowname", trimmed], &[], None)
                .await
                .unwrap_or_default()
                .trim()
                .to_string();
            let pid = run_command_capture("xdotool", &["getwindowpid", trimmed], &[], None)
                .await
                .ok()
                .and_then(|s| s.trim().parse::<u32>().ok())
                .unwrap_or(0);
            if !title.is_empty() {
                windows.push(WindowInfo {
                    pid,
                    process_name: "x11".to_string(),
                    title,
                    handle: Some(trimmed.to_string()),
                    is_active: false,
                    rect: None,
                });
            }
        }
        Ok(windows)
    }

    pub async fn inspect_active_ui_tree(
        max_nodes: usize,
    ) -> Result<(String, Vec<UiControlNode>), DesktopError> {
        let cap = max_nodes.clamp(1, 500).to_string();
        let out = run_command_capture(
            "python3",
            &["-c", PY_ATSPI_INSPECT],
            &[("YUNQI_MAX_NODES", cap.as_str())],
            None,
        )
        .await?;
        Ok(parse_uia_nodes_json(&out))
    }

    pub async fn focus_window(title_or_pid: &str) -> Result<WindowInfo, DesktopError> {
        let windows = list_windows().await?;
        let matched = windows
            .into_iter()
            .find(|w| {
                w.pid.to_string() == title_or_pid
                    || w.title
                        .to_lowercase()
                        .contains(&title_or_pid.to_lowercase())
            })
            .ok_or_else(|| DesktopError::WindowNotFound(title_or_pid.to_string()))?;

        if let Some(handle) = matched.handle.as_deref() {
            if run_command_capture("wmctrl", &["-ia", handle], &[], None)
                .await
                .is_err()
            {
                run_command_capture("xdotool", &["windowactivate", "--", handle], &[], None)
                    .await?;
            }
        } else {
            run_command_capture("wmctrl", &["-a", &matched.title], &[], None).await?;
        }
        let mut active = matched;
        active.is_active = true;
        Ok(active)
    }

    pub async fn capture_screen(save_path: &Path) -> Result<PathBuf, DesktopError> {
        let path_str = save_path.to_string_lossy().into_owned();
        if run_command_capture("grim", &["--", &path_str], &[], None)
            .await
            .is_ok()
        {
            return Ok(save_path.to_path_buf());
        }
        if run_command_capture("import", &["-window", "root", "--", &path_str], &[], None)
            .await
            .is_ok()
        {
            return Ok(save_path.to_path_buf());
        }
        run_command_capture("scrot", &["--", &path_str], &[], None).await?;
        Ok(save_path.to_path_buf())
    }

    pub async fn clipboard_read() -> Result<String, DesktopError> {
        if let Ok(out) = run_command_capture("wl-paste", &["--no-newline"], &[], None).await {
            return Ok(out);
        }
        if let Ok(out) =
            run_command_capture("xclip", &["-selection", "clipboard", "-o"], &[], None).await
        {
            return Ok(out);
        }
        run_command_capture("xsel", &["--clipboard", "--output"], &[], None).await
    }

    pub async fn clipboard_write(text: &str) -> Result<(), DesktopError> {
        if run_command_stdin_no_output("wl-copy", &[], text.as_bytes())
            .await
            .is_ok()
        {
            return Ok(());
        }
        run_command_stdin_no_output("xclip", &["-selection", "clipboard", "-i"], text.as_bytes())
            .await?;
        Ok(())
    }

    pub async fn click_physical(x: i32, y: i32) -> Result<(), DesktopError> {
        let xs = x.to_string();
        let ys = y.to_string();
        run_command_capture(
            "xdotool",
            &["mousemove", "--", &xs, &ys, "click", "1"],
            &[],
            None,
        )
        .await?;
        Ok(())
    }

    pub async fn type_text(text: &str) -> Result<(), DesktopError> {
        run_command_capture(
            "xdotool",
            &["type", "--clearmodifiers", "--", text],
            &[],
            None,
        )
        .await?;
        Ok(())
    }
}

#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
mod os_impl {
    use std::path::{Path, PathBuf};

    use super::{DesktopError, UiControlNode, WindowInfo};

    fn unsupported() -> DesktopError {
        DesktopError::UnsupportedPlatform(std::env::consts::OS.to_string())
    }

    pub async fn list_windows() -> Result<Vec<WindowInfo>, DesktopError> {
        Err(unsupported())
    }

    pub async fn inspect_active_ui_tree(
        _max_nodes: usize,
    ) -> Result<(String, Vec<UiControlNode>), DesktopError> {
        Err(unsupported())
    }

    pub async fn focus_window(_title_or_pid: &str) -> Result<WindowInfo, DesktopError> {
        Err(unsupported())
    }

    pub async fn capture_screen(_save_path: &Path) -> Result<PathBuf, DesktopError> {
        Err(unsupported())
    }

    pub async fn clipboard_read() -> Result<String, DesktopError> {
        Err(unsupported())
    }

    pub async fn clipboard_write(_text: &str) -> Result<(), DesktopError> {
        Err(unsupported())
    }

    pub async fn click_physical(_x: i32, _y: i32) -> Result<(), DesktopError> {
        Err(unsupported())
    }

    pub async fn type_text(_text: &str) -> Result<(), DesktopError> {
        Err(unsupported())
    }
}

/// Deterministic in-memory mock backend for testing [`DesktopController`] and [`DesktopTool`].
#[derive(Debug, Clone, Default)]
pub struct MockDesktopBackend {
    state: Arc<StdMutex<MockDesktopState>>,
}

#[derive(Debug, Default)]
struct MockDesktopState {
    windows: Vec<WindowInfo>,
    active_window_title: String,
    ui_nodes: Vec<UiControlNode>,
    clipboard: String,
    recorded_actions: Vec<String>,
}

impl MockDesktopBackend {
    /// Creates a new [`MockDesktopBackend`] seeded with windows and UI controls.
    pub fn new(
        windows: Vec<WindowInfo>,
        active_window_title: impl Into<String>,
        ui_nodes: Vec<UiControlNode>,
    ) -> Self {
        Self {
            state: Arc::new(StdMutex::new(MockDesktopState {
                windows,
                active_window_title: active_window_title.into(),
                ui_nodes,
                clipboard: String::new(),
                recorded_actions: Vec::new(),
            })),
        }
    }

    /// Sets initial clipboard text in the mock backend.
    pub fn with_clipboard(self, text: impl Into<String>) -> Self {
        if let Ok(mut guard) = self.state.lock() {
            guard.clipboard = text.into();
        }
        self
    }

    /// Returns a snapshot of all backend operations executed so far.
    pub fn recorded_actions(&self) -> Vec<String> {
        self.state
            .lock()
            .map(|g| g.recorded_actions.clone())
            .unwrap_or_default()
    }
}

#[async_trait]
impl DesktopBackend for MockDesktopBackend {
    async fn list_windows(&self) -> Result<Vec<WindowInfo>, DesktopError> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| DesktopError::CommandFailed("mock lock poisoned".into()))?;
        guard.recorded_actions.push("list_windows".to_string());
        Ok(guard.windows.clone())
    }

    async fn inspect_active_ui_tree(
        &self,
        max_nodes: usize,
    ) -> Result<(String, Vec<UiControlNode>), DesktopError> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| DesktopError::CommandFailed("mock lock poisoned".into()))?;
        guard
            .recorded_actions
            .push(format!("inspect_active_ui_tree({max_nodes})"));
        let nodes = guard.ui_nodes.iter().take(max_nodes).cloned().collect();
        Ok((guard.active_window_title.clone(), nodes))
    }

    async fn focus_window(&self, title_or_pid: &str) -> Result<WindowInfo, DesktopError> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| DesktopError::CommandFailed("mock lock poisoned".into()))?;
        guard
            .recorded_actions
            .push(format!("focus_window({title_or_pid})"));
        let needle = title_or_pid.to_lowercase();
        let idx = guard
            .windows
            .iter()
            .position(|w| {
                w.pid.to_string() == title_or_pid || w.title.to_lowercase().contains(&needle)
            })
            .ok_or_else(|| DesktopError::WindowNotFound(title_or_pid.to_string()))?;
        for (i, w) in guard.windows.iter_mut().enumerate() {
            w.is_active = i == idx;
        }
        let win = guard.windows[idx].clone();
        guard.active_window_title = win.title.clone();
        Ok(win)
    }

    async fn capture_screen(&self, save_path: &Path) -> Result<PathBuf, DesktopError> {
        if let Some(parent) = save_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            tokio::fs::create_dir_all(parent).await?;
        }
        tokio::fs::write(save_path, MINIMAL_PNG_1X1).await?;
        if let Ok(mut guard) = self.state.lock() {
            guard
                .recorded_actions
                .push(format!("capture_screen({})", save_path.display()));
        }
        Ok(save_path.to_path_buf())
    }

    async fn clipboard_read(&self) -> Result<String, DesktopError> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| DesktopError::CommandFailed("mock lock poisoned".into()))?;
        guard.recorded_actions.push("clipboard_read".to_string());
        Ok(guard.clipboard.clone())
    }

    async fn clipboard_write(&self, text: &str) -> Result<(), DesktopError> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| DesktopError::CommandFailed("mock lock poisoned".into()))?;
        guard.clipboard = text.to_string();
        guard
            .recorded_actions
            .push(format!("clipboard_write(len={})", text.len()));
        Ok(())
    }

    async fn invoke_control(&self, control: &UiControlNode) -> Result<(), DesktopError> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| DesktopError::CommandFailed("mock lock poisoned".into()))?;
        guard
            .recorded_actions
            .push(format!("invoke_control({})", control.ref_id));
        Ok(())
    }

    async fn click_physical(&self, x: i32, y: i32) -> Result<(), DesktopError> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| DesktopError::CommandFailed("mock lock poisoned".into()))?;
        guard
            .recorded_actions
            .push(format!("click_physical({x},{y})"));
        Ok(())
    }

    async fn type_text(&self, text: &str) -> Result<(), DesktopError> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| DesktopError::CommandFailed("mock lock poisoned".into()))?;
        guard
            .recorded_actions
            .push(format!("type_text(len={})", text.len()));
        Ok(())
    }
}

/// Safety-gated hybrid desktop controller coordinating UI tree inspection, Set-of-Mark
/// coordinates, DPI transforms, provenance taint tracking, and OS actuation.
pub struct DesktopController {
    backend: Arc<dyn DesktopBackend>,
    policy: Arc<SafetyPolicy>,
    epoch: AtomicU64,
    last_ui_tree: AsyncMutex<Option<UiTreeSnapshot>>,
    active_window_title: AsyncMutex<Option<String>>,
    taint: AsyncMutex<TaintSet>,
    capture_transform: AsyncMutex<Option<CaptureTransform>>,
}

impl DesktopController {
    /// Creates a new [`DesktopController`] backed by `backend` and governed by `policy`.
    pub fn new(backend: Arc<dyn DesktopBackend>, policy: Arc<SafetyPolicy>) -> Self {
        Self {
            backend,
            policy,
            epoch: AtomicU64::new(0),
            last_ui_tree: AsyncMutex::new(None),
            active_window_title: AsyncMutex::new(None),
            taint: AsyncMutex::new(TaintSet::trusted_user()),
            capture_transform: AsyncMutex::new(None),
        }
    }

    /// Creates a controller wired to the host OS [`OsDesktopBackend`].
    pub fn native(policy: Arc<SafetyPolicy>) -> Self {
        Self::new(Arc::new(OsDesktopBackend::new()), policy)
    }

    /// Attaches an initial [`CaptureTransform`] for PerMonitorV2 VLM ↔ physical mapping.
    pub fn with_capture_transform(self, transform: CaptureTransform) -> Self {
        Self {
            capture_transform: AsyncMutex::new(Some(transform)),
            ..self
        }
    }

    /// Updates the active [`CaptureTransform`].
    pub async fn set_capture_transform(&self, transform: Option<CaptureTransform>) {
        let mut guard = self.capture_transform.lock().await;
        *guard = transform;
    }

    /// Propagates external provenance (for example [`Provenance::UntrustedWeb`]) into
    /// this desktop controller's taint set.
    pub async fn add_taint(&self, provenance: Provenance) {
        let mut guard = self.taint.lock().await;
        guard.add(provenance);
    }

    /// Returns a clone of the current provenance [`TaintSet`].
    pub async fn taint(&self) -> TaintSet {
        self.taint.lock().await.clone()
    }

    /// Lists visible OS windows (Tier 0 read-only, gated by emergency stop).
    pub async fn list_windows(&self) -> Result<Vec<WindowInfo>, DesktopError> {
        let ctx = DesktopActionContext {
            kind: DesktopActionKind::ListWindows,
            taint: self.taint().await,
            ..Default::default()
        };
        enforce_desktop_decision(evaluate_desktop_action(&self.policy, &ctx))?;
        self.backend.list_windows().await
    }

    /// Inspects the active window's UI tree, assigns `[ref=u1]..` and Set-of-Mark `[1]..` tags,
    /// and taints the controller with [`Provenance::UntrustedGui`].
    pub async fn inspect_active_ui_tree(
        &self,
        max_nodes: usize,
    ) -> Result<UiTreeSnapshot, DesktopError> {
        let ctx = DesktopActionContext {
            kind: DesktopActionKind::InspectUiTree,
            taint: self.taint().await,
            ..Default::default()
        };
        enforce_desktop_decision(evaluate_desktop_action(&self.policy, &ctx))?;

        let (window_title, mut nodes) = self.backend.inspect_active_ui_tree(max_nodes).await?;
        for (i, node) in nodes.iter_mut().enumerate() {
            if node.ref_id.is_empty() {
                node.ref_id = format!("u{}", i + 1);
            }
        }

        let epoch = self.epoch.fetch_add(1, Ordering::Relaxed) + 1;
        let transform = *self.capture_transform.lock().await;
        let mut som = SetOfMarkCatalog::new(epoch, transform);

        let mut yaml = format!(
            "# desktop_ui epoch={epoch} window=\"{}\"\n",
            escape_yaml(&redact_secrets(&window_title))
        );
        for node in &nodes {
            let mark_suffix = if let Some(rect) = node.rect {
                let mark_id = som.add_mark(
                    node.control_type.clone(),
                    node.name.clone(),
                    rect,
                    Some(node.ref_id.clone()),
                );
                format!(" [mark={mark_id}]")
            } else {
                String::new()
            };
            let sensitive = if node.is_password {
                " sensitive=password"
            } else {
                ""
            };
            let disabled = if !node.is_enabled { " disabled" } else { "" };
            yaml.push_str(&format!(
                "- {} \"{}\" [ref={}]{}{}{}\n",
                node.control_type,
                escape_yaml(&redact_secrets(&node.name)),
                node.ref_id,
                mark_suffix,
                sensitive,
                disabled
            ));
        }

        let snapshot = UiTreeSnapshot {
            epoch,
            window_title: window_title.clone(),
            nodes,
            som,
            yaml,
        };
        self.add_taint(Provenance::UntrustedGui(window_title.clone()))
            .await;
        *self.active_window_title.lock().await = Some(window_title);
        *self.last_ui_tree.lock().await = Some(snapshot.clone());
        Ok(snapshot)
    }

    /// Focuses a desktop window matching `title_or_pid`, invalidating any stale UI tree
    /// snapshot and recording the newly focused window title for subsequent safety checks.
    pub async fn focus_window(&self, title_or_pid: &str) -> Result<WindowInfo, DesktopError> {
        let ctx = DesktopActionContext {
            kind: DesktopActionKind::FocusWindow,
            window_title: Some(title_or_pid.to_string()),
            taint: self.taint().await,
            ..Default::default()
        };
        enforce_desktop_decision(evaluate_desktop_action(&self.policy, &ctx))?;
        let win = self.backend.focus_window(title_or_pid).await?;
        *self.last_ui_tree.lock().await = None;
        *self.active_window_title.lock().await = Some(win.title.clone());
        self.add_taint(Provenance::UntrustedGui(win.title.clone()))
            .await;
        Ok(win)
    }

    /// Captures the desktop screen to a PNG file at `save_path`.
    pub async fn capture_screen(
        &self,
        save_path: impl AsRef<Path>,
    ) -> Result<PathBuf, DesktopError> {
        let ctx = DesktopActionContext {
            kind: DesktopActionKind::CaptureScreen,
            taint: self.taint().await,
            ..Default::default()
        };
        enforce_desktop_decision(evaluate_desktop_action(&self.policy, &ctx))?;
        self.backend.capture_screen(save_path.as_ref()).await
    }

    /// Reads the OS clipboard (escalates to mandatory approval if session is tainted).
    pub async fn clipboard_read(&self, human_approved: bool) -> Result<String, DesktopError> {
        let ctx = DesktopActionContext {
            kind: DesktopActionKind::ClipboardRead,
            taint: self.taint().await,
            human_approved,
            ..Default::default()
        };
        enforce_desktop_decision(evaluate_desktop_action(&self.policy, &ctx))?;
        self.backend.clipboard_read().await
    }

    /// Writes text to the OS clipboard (Tier 2 + taint escalation).
    pub async fn clipboard_write(
        &self,
        text: &str,
        human_approved: bool,
    ) -> Result<(), DesktopError> {
        let ctx = DesktopActionContext {
            kind: DesktopActionKind::ClipboardWrite,
            input_text: Some(text.to_string()),
            taint: self.taint().await,
            human_approved,
            ..Default::default()
        };
        enforce_desktop_decision(evaluate_desktop_action(&self.policy, &ctx))?;
        self.backend.clipboard_write(text).await
    }

    /// Invokes an inspected control `[ref=uN]` after full safety and takeover checks.
    pub async fn invoke_control(
        &self,
        ref_id: &str,
        human_approved: bool,
    ) -> Result<UiControlNode, DesktopError> {
        let normalized = ref_id.trim().trim_start_matches("ref=");
        let (window_title, control) = {
            let guard = self.last_ui_tree.lock().await;
            let snap = guard.as_ref().ok_or(DesktopError::NoUiTreeSnapshot)?;
            let node = snap
                .nodes
                .iter()
                .find(|n| n.ref_id == normalized)
                .cloned()
                .ok_or_else(|| DesktopError::ControlNotFound(ref_id.to_string()))?;
            (snap.window_title.clone(), node)
        };

        let ctx = DesktopActionContext {
            kind: DesktopActionKind::InvokeControl,
            window_title: Some(window_title),
            control_name: Some(control.name.clone()),
            control_type: Some(control.control_type.clone()),
            is_password_field: control.is_password,
            input_text: None,
            taint: self.taint().await,
            human_approved,
        };
        enforce_desktop_decision(evaluate_desktop_action(&self.policy, &ctx))?;
        self.backend.invoke_control(&control).await?;
        Ok(control)
    }

    /// Resolves a Set-of-Mark tag `[mark_id]` from the latest UI tree and clicks its physical center.
    pub async fn click_mark(
        &self,
        mark_id: u32,
        human_approved: bool,
    ) -> Result<(i32, i32), DesktopError> {
        let (window_title, role, label, is_password, coords) = {
            let guard = self.last_ui_tree.lock().await;
            let snap = guard.as_ref().ok_or(DesktopError::NoUiTreeSnapshot)?;
            let coords = snap.som.resolve_click_physical(mark_id)?;
            let entry = snap.som.get(mark_id).ok_or(DpiError::UnknownMark {
                mark_id,
                epoch: snap.epoch,
            })?;
            let is_password = entry
                .source_ref
                .as_deref()
                .and_then(|rid| snap.nodes.iter().find(|n| n.ref_id == rid))
                .is_some_and(|n| n.is_password);
            (
                snap.window_title.clone(),
                entry.role.clone(),
                entry.label.clone(),
                is_password,
                coords,
            )
        };

        let ctx = DesktopActionContext {
            kind: DesktopActionKind::ClickPhysical,
            window_title: Some(window_title),
            control_name: Some(label),
            control_type: Some(role),
            is_password_field: is_password,
            input_text: None,
            taint: self.taint().await,
            human_approved,
        };
        enforce_desktop_decision(evaluate_desktop_action(&self.policy, &ctx))?;
        self.backend.click_physical(coords.0, coords.1).await?;
        Ok(coords)
    }

    /// Clicks an explicit OS physical pixel coordinate `(x, y)` (Tier 2 + taint escalation).
    ///
    /// Hit-tests `(x, y)` against all control bounding boxes in `last_ui_tree` so clicking
    /// a password, CAPTCHA, 2FA, or payment control by raw coordinates STILL triggers
    /// [`DesktopError::HumanTakeoverRequired`].
    pub async fn click_physical(
        &self,
        x: i32,
        y: i32,
        human_approved: bool,
    ) -> Result<(i32, i32), DesktopError> {
        let (px, py) = match *self.capture_transform.lock().await {
            Some(t) => t.monitor.clamp_physical(i64::from(x), i64::from(y)),
            None => (x, y),
        };

        let (window_title, hit_controls) = {
            let tree_guard = self.last_ui_tree.lock().await;
            if let Some(snap) = tree_guard.as_ref() {
                let hits: Vec<UiControlNode> = snap
                    .nodes
                    .iter()
                    .filter(|node| node.rect.is_some_and(|r| rect_contains(r, px, py)))
                    .cloned()
                    .collect();
                (Some(snap.window_title.clone()), hits)
            } else {
                drop(tree_guard);
                (self.active_window_title.lock().await.clone(), Vec::new())
            }
        };

        let taint = self.taint().await;
        let decision = if hit_controls.is_empty() {
            let ctx = DesktopActionContext {
                kind: DesktopActionKind::ClickPhysical,
                window_title,
                taint,
                human_approved,
                ..Default::default()
            };
            evaluate_desktop_action(&self.policy, &ctx)
        } else {
            let mut strictest: Option<ActionDecision> = None;
            for ctrl in &hit_controls {
                let ctx = DesktopActionContext {
                    kind: DesktopActionKind::ClickPhysical,
                    window_title: window_title.clone(),
                    control_name: Some(ctrl.name.clone()),
                    control_type: Some(ctrl.control_type.clone()),
                    is_password_field: ctrl.is_password,
                    input_text: None,
                    taint: taint.clone(),
                    human_approved,
                };
                let d = evaluate_desktop_action(&self.policy, &ctx);
                strictest = Some(match strictest {
                    Some(prev) => pick_stricter_decision(prev, d),
                    None => d,
                });
            }
            strictest.unwrap_or(ActionDecision::Deny {
                tier: crate::safety::RiskTier::Tier3ForbiddenOrTakeover,
                reason: "desktop click evaluation failed".to_string(),
            })
        };

        enforce_desktop_decision(decision)?;
        self.backend.click_physical(px, py).await?;
        Ok((px, py))
    }

    /// Converts VLM coordinates `(vlm_x, vlm_y)` through [`CaptureTransform`] and clicks physical pixels.
    pub async fn click_vlm(
        &self,
        vlm_x: f64,
        vlm_y: f64,
        human_approved: bool,
    ) -> Result<(i32, i32), DesktopError> {
        let transform = (*self.capture_transform.lock().await).ok_or_else(|| {
            DesktopError::CommandFailed(
                "no CaptureTransform configured; set CaptureTransform before calling click_vlm"
                    .to_string(),
            )
        })?;
        let (px, py) = transform.vlm_to_physical(vlm_x, vlm_y);
        self.click_physical(px, py, human_approved).await
    }

    /// Types text into the focused desktop window (Tier 2 + taint escalation).
    pub async fn type_text(&self, text: &str, human_approved: bool) -> Result<usize, DesktopError> {
        let window_title = {
            let active = self.active_window_title.lock().await.clone();
            if active.is_some() {
                active
            } else {
                self.last_ui_tree
                    .lock()
                    .await
                    .as_ref()
                    .map(|s| s.window_title.clone())
            }
        };
        let ctx = DesktopActionContext {
            kind: DesktopActionKind::TypeText,
            window_title,
            input_text: Some(text.to_string()),
            taint: self.taint().await,
            human_approved,
            ..Default::default()
        };
        enforce_desktop_decision(evaluate_desktop_action(&self.policy, &ctx))?;
        self.backend.type_text(text).await?;
        Ok(text.chars().count())
    }
}

fn rect_contains(rect: PhysicalRect, x: i32, y: i32) -> bool {
    let xi = i64::from(x);
    let yi = i64::from(y);
    let left = i64::from(rect.left);
    let top = i64::from(rect.top);
    let right = left + i64::from(rect.width);
    let bottom = top + i64::from(rect.height);
    xi >= left && xi < right && yi >= top && yi < bottom
}

fn decision_severity(d: &ActionDecision) -> u8 {
    match d {
        ActionDecision::Allow { .. } => 0,
        ActionDecision::RequireApproval { .. } => 1,
        ActionDecision::RequireHumanTakeover { .. } => 2,
        ActionDecision::Deny { .. } => 3,
    }
}

fn pick_stricter_decision(a: ActionDecision, b: ActionDecision) -> ActionDecision {
    if decision_severity(&b) > decision_severity(&a) {
        b
    } else {
        a
    }
}

fn enforce_desktop_decision(decision: ActionDecision) -> Result<(), DesktopError> {
    match decision {
        ActionDecision::Allow { .. } => Ok(()),
        ActionDecision::RequireApproval {
            reason,
            escalated_by_taint,
            ..
        } => Err(DesktopError::ApprovalRequired {
            reason,
            escalated_by_taint,
        }),
        ActionDecision::RequireHumanTakeover {
            category, reason, ..
        } => Err(DesktopError::HumanTakeoverRequired { category, reason }),
        ActionDecision::Deny { reason, .. } => Err(DesktopError::PolicyDenied(reason)),
    }
}

fn escape_yaml(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace(['\n', '\r'], " ")
}

/// [`yq_core::Tool`] adapter exposing [`DesktopController`] to the YunqiAgent runtime.
pub struct DesktopTool {
    controller: Arc<DesktopController>,
    workspace_boundary: Option<WorkspaceBoundary>,
}

impl DesktopTool {
    /// Creates a [`DesktopTool`] wrapping an existing [`DesktopController`].
    pub fn new(controller: Arc<DesktopController>) -> Self {
        Self {
            controller,
            workspace_boundary: None,
        }
    }

    /// Creates a [`DesktopTool`] using the native OS backend and `policy`.
    pub fn native(policy: Arc<SafetyPolicy>) -> Self {
        Self::new(Arc::new(DesktopController::native(policy)))
    }

    /// Confines screenshot output paths within `boundary`.
    pub fn with_workspace_boundary(mut self, boundary: WorkspaceBoundary) -> Self {
        self.workspace_boundary = Some(boundary);
        self
    }

    fn resolve_output_path(&self, raw: &str) -> Result<PathBuf, ToolError> {
        if raw.contains('\0') {
            return Err(ToolError::InvalidArguments("save_path contains NUL".into()));
        }
        let path = PathBuf::from(raw);
        match &self.workspace_boundary {
            Some(boundary) => boundary
                .confine(&path)
                .map_err(|e| ToolError::PathOutOfBounds(e.to_string())),
            None => Ok(path),
        }
    }
}

#[async_trait]
impl Tool for DesktopTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "desktop",
            description: DESKTOP_TOOL_DESCRIPTION,
            input_schema: DESKTOP_TOOL_SCHEMA,
        }
    }

    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .ok_or(ToolError::MissingArgument("action"))?;
        // NEVER honor LLM-supplied human_approved; out-of-band host approval only.

        match action {
            "list_windows" => {
                let windows = self
                    .controller
                    .list_windows()
                    .await
                    .map_err(desktop_err_to_tool_err)?;
                let body = serde_json::to_string_pretty(&windows).unwrap_or_else(|_| "[]".into());
                Ok(strip_external_content(
                    &body,
                    "gui://windows",
                    MAX_TOOL_OUTPUT_BYTES,
                ))
            }
            "inspect_ui_tree" => {
                let max_nodes =
                    args.get("max_nodes").and_then(Value::as_u64).unwrap_or(80) as usize;
                let snap = self
                    .controller
                    .inspect_active_ui_tree(max_nodes)
                    .await
                    .map_err(desktop_err_to_tool_err)?;
                let combined = format!("{}\n{}", snap.yaml, snap.som.render_legend());
                Ok(strip_external_content(
                    &combined,
                    &format!("gui://{}", redact_secrets(&snap.window_title)),
                    MAX_TOOL_OUTPUT_BYTES,
                ))
            }
            "focus_window" => {
                let target = args
                    .get("title_or_pid")
                    .and_then(Value::as_str)
                    .ok_or(ToolError::MissingArgument("title_or_pid"))?;
                let win = self
                    .controller
                    .focus_window(target)
                    .await
                    .map_err(desktop_err_to_tool_err)?;
                Ok(format!(
                    "Focused window '{}' (pid={})",
                    redact_secrets(&win.title),
                    win.pid
                ))
            }
            "capture_screen" => {
                let raw_path = args
                    .get("save_path")
                    .and_then(Value::as_str)
                    .ok_or(ToolError::MissingArgument("save_path"))?;
                let dest = self.resolve_output_path(raw_path)?;
                let saved = self
                    .controller
                    .capture_screen(&dest)
                    .await
                    .map_err(desktop_err_to_tool_err)?;
                Ok(format!(
                    "Captured desktop screenshot to {}",
                    saved.display()
                ))
            }
            "clipboard_read" => {
                let text = self
                    .controller
                    .clipboard_read(false)
                    .await
                    .map_err(desktop_err_to_tool_err)?;
                Ok(strip_external_content(
                    &text,
                    "gui://clipboard",
                    MAX_TOOL_OUTPUT_BYTES,
                ))
            }
            "clipboard_write" => {
                let text = args
                    .get("text")
                    .and_then(Value::as_str)
                    .ok_or(ToolError::MissingArgument("text"))?;
                self.controller
                    .clipboard_write(text, false)
                    .await
                    .map_err(desktop_err_to_tool_err)?;
                Ok(format!(
                    "Wrote {} chars to OS clipboard",
                    text.chars().count()
                ))
            }
            "invoke_control" => {
                let ref_id = args
                    .get("ref_id")
                    .and_then(Value::as_str)
                    .ok_or(ToolError::MissingArgument("ref_id"))?;
                let node = self
                    .controller
                    .invoke_control(ref_id, false)
                    .await
                    .map_err(desktop_err_to_tool_err)?;
                Ok(format!(
                    "Invoked desktop control [ref={}] ({} '{}')",
                    node.ref_id,
                    node.control_type,
                    redact_secrets(&node.name)
                ))
            }
            "click_mark" => {
                let mark_id =
                    args.get("mark_id")
                        .and_then(Value::as_u64)
                        .ok_or(ToolError::MissingArgument("mark_id"))? as u32;
                let (x, y) = self
                    .controller
                    .click_mark(mark_id, false)
                    .await
                    .map_err(desktop_err_to_tool_err)?;
                Ok(format!(
                    "Clicked desktop mark [{mark_id}] at physical ({x}, {y})"
                ))
            }
            "click_physical" => {
                let x = args
                    .get("x")
                    .and_then(Value::as_i64)
                    .ok_or(ToolError::MissingArgument("x"))? as i32;
                let y = args
                    .get("y")
                    .and_then(Value::as_i64)
                    .ok_or(ToolError::MissingArgument("y"))? as i32;
                let (px, py) = self
                    .controller
                    .click_physical(x, y, false)
                    .await
                    .map_err(desktop_err_to_tool_err)?;
                Ok(format!("Clicked physical desktop coordinates ({px}, {py})"))
            }
            "type_text" => {
                let text = args
                    .get("text")
                    .and_then(Value::as_str)
                    .ok_or(ToolError::MissingArgument("text"))?;
                let count = self
                    .controller
                    .type_text(text, false)
                    .await
                    .map_err(desktop_err_to_tool_err)?;
                Ok(format!("Typed {count} chars into focused desktop window"))
            }
            other => Err(ToolError::InvalidArguments(format!(
                "unsupported desktop action '{other}'"
            ))),
        }
    }
}

fn desktop_err_to_tool_err(err: DesktopError) -> ToolError {
    match err {
        DesktopError::Io(io) => ToolError::Io(io),
        other => ToolError::Other(other.to_string()),
    }
}
