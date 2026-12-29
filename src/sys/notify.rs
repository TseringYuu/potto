use crate::host::SharedAppState;
use crate::sys::{denied, required_str, SysResult};
use serde_json::{json, Value};
use std::sync::{Arc, RwLock};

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
    let headless = {
        let guard = state
            .read()
            .map_err(|_| ("INTERNAL", "state lock poisoned".into()))?;
        guard.policy.check_notify().map_err(denied)?;
        guard.headless
    };
    if headless {
        return Ok(json!({ "ok": true, "delivered": false, "headless": true }));
    }

    #[cfg(target_os = "macos")]
    {
        let delivered = tokio::task::spawn_blocking(move || {
            send_macos_native_notification(&title, &subtitle, &body)
        })
        .await
        .unwrap_or(false);
        Ok(json!({ "ok": delivered, "delivered": delivered }))
    }

    #[cfg(target_os = "windows")]
    {
        let full_body = if subtitle.is_empty() {
            body
        } else if body.is_empty() {
            subtitle
        } else {
            format!("{subtitle} — {body}")
        };
        let delivered = tokio::task::spawn_blocking(move || {
            crate::host::windows_chrome::show_notification(&title, &full_body)
        })
        .await
        .unwrap_or(false);
        Ok(json!({ "ok": delivered, "delivered": delivered }))
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = (title, body, subtitle);
        Ok(json!({ "ok": false, "delivered": false }))
    }
}

/// Delivers a native macOS desktop notification directly via Cocoa `NSUserNotificationCenter`
/// with zero child processes (no `/usr/bin/osascript`, no Script Editor attribution, Hardened Runtime safe).
#[cfg(target_os = "macos")]
fn send_macos_native_notification(title: &str, subtitle: &str, body: &str) -> bool {
    use objc2::msg_send;
    use objc2::runtime::{AnyClass, AnyObject};
    use objc2_foundation::NSString;

    let Some(notif_cls) = AnyClass::get(c"NSUserNotification") else {
        return false;
    };
    let Some(center_cls) = AnyClass::get(c"NSUserNotificationCenter") else {
        return false;
    };

    unsafe {
        let center: *mut AnyObject = msg_send![center_cls, defaultUserNotificationCenter];
        if center.is_null() {
            return false;
        }
        let alloc_obj: *mut AnyObject = msg_send![notif_cls, alloc];
        if alloc_obj.is_null() {
            return false;
        }
        let notif: *mut AnyObject = msg_send![alloc_obj, init];
        if notif.is_null() {
            return false;
        }

        let ns_title = NSString::from_str(title);
        let _: () = msg_send![notif, setTitle: &*ns_title];
        if !subtitle.is_empty() {
            let ns_sub = NSString::from_str(subtitle);
            let _: () = msg_send![notif, setSubtitle: &*ns_sub];
        }
        if !body.is_empty() {
            let ns_body = NSString::from_str(body);
            let _: () = msg_send![notif, setInformativeText: &*ns_body];
        }
        let _: () = msg_send![center, deliverNotification: notif];
        let _: () = msg_send![notif, release];
        true
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    #[test]
    fn macos_native_notification_classes_exist_without_spawning_osascript() {
        use objc2::runtime::AnyClass;
        assert!(AnyClass::get(c"NSUserNotification").is_some());
        assert!(AnyClass::get(c"NSUserNotificationCenter").is_some());
    }
}
