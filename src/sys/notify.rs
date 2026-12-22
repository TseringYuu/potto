use crate::host::SharedAppState;
use crate::sys::{required_str, SysResult};
use serde_json::{json, Value};
use std::sync::{Arc, RwLock};
use tokio::process::Command;

pub async fn handle(
    state: &Arc<RwLock<SharedAppState>>,
    method: &str,
    params: &Value,
) -> SysResult {
    match method {
        "notify.send" => handle_send(state, params).await,
        _ => Err((
            "UNKNOWN_METHOD",
            format!("unknown notify method '{method}'"),
        )),
    }
}

async fn handle_send(state: &Arc<RwLock<SharedAppState>>, params: &Value) -> SysResult {
    let title = required_str(params, "title")?.to_string();
    let body = params
        .get("body")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let subtitle = params
        .get("subtitle")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let headless = state.read().map(|g| g.headless).unwrap_or(false);
    if headless {
        return Ok(json!({ "ok": true, "delivered": false, "headless": true }));
    }

    #[cfg(target_os = "macos")]
    {
        // Pass user strings strictly via AppleScript argv to prevent any string/quote injection.
        let script = r#"on run argv
  set nBody to item 1 of argv
  set nTitle to item 2 of argv
  set nSub to item 3 of argv
  if nSub is not "" then
    display notification nBody with title nTitle subtitle nSub
  else
    display notification nBody with title nTitle
  end if
end run"#;
        let out = Command::new("/usr/bin/osascript")
            .args(["-e", script, "--", &body, &title, &subtitle])
            .output()
            .await
            .map_err(|e| ("IO_ERROR", format!("osascript notification failed: {e}")))?;
        Ok(json!({ "ok": out.status.success(), "delivered": out.status.success() }))
    }

    #[cfg(target_os = "windows")]
    {
        let _ = subtitle;
        let ps = r#"param([string]$t,[string]$b)
Add-Type -AssemblyName System.Windows.Forms
$n = New-Object System.Windows.Forms.NotifyIcon
$n.Icon = [System.Drawing.SystemIcons]::Information
$n.BalloonTipTitle = $t
$n.BalloonTipText = $b
$n.Visible = $true
$n.ShowBalloonTip(4000)
Start-Sleep -Milliseconds 300
$n.Dispose()"#;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let out = Command::new("powershell")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-WindowStyle",
                "Hidden",
                "-Command",
                ps,
                &title,
                &body,
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .await
            .map_err(|e| ("IO_ERROR", format!("windows notification failed: {e}")))?;
        Ok(json!({ "ok": out.status.success(), "delivered": out.status.success() }))
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = (title, body, subtitle);
        Ok(json!({ "ok": false, "delivered": false }))
    }
}
