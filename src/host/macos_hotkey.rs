//! Zero-dependency native macOS global shortcut manager via Carbon HIToolbox
//! (`RegisterEventHotKey` / `InstallEventHandler`) — works globally even when unfocused
//! without requiring macOS Accessibility permissions.

use crate::host::HostEvent;
use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;
use tao::event_loop::EventLoopProxy;

type OSStatus = i32;
type EventTargetRef = *mut c_void;
type EventHandlerCallRef = *mut c_void;
type EventRef = *mut c_void;
type EventHandlerRef = *mut c_void;
type EventHotKeyRef = *mut c_void;

#[repr(C)]
#[derive(Clone, Copy)]
struct EventTypeSpec {
    event_class: u32,
    event_kind: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct EventHotKeyID {
    signature: u32,
    id: u32,
}

type EventHandlerUPP = extern "C" fn(EventHandlerCallRef, EventRef, *mut c_void) -> OSStatus;

const K_EVENT_CLASS_KEYBOARD: u32 = u32::from_be_bytes(*b"keyb");
const K_EVENT_HOTKEY_PRESSED: u32 = 5;
const K_EVENT_PARAM_DIRECT_OBJECT: u32 = u32::from_be_bytes(*b"----");
const TYPE_EVENT_HOTKEY_ID: u32 = u32::from_be_bytes(*b"hkid");
const POTTO_SIGNATURE: u32 = u32::from_be_bytes(*b"POTO");
const NO_ERR: OSStatus = 0;

// Carbon modifier flags
const CMD_KEY: u32 = 1 << 8;
const SHIFT_KEY: u32 = 1 << 9;
const OPTION_KEY: u32 = 1 << 11;
const CONTROL_KEY: u32 = 1 << 12;

#[link(name = "Carbon", kind = "framework")]
extern "C" {
    fn GetApplicationEventTarget() -> EventTargetRef;
    fn InstallEventHandler(
        in_target: EventTargetRef,
        in_handler: EventHandlerUPP,
        in_num_types: u32,
        in_list: *const EventTypeSpec,
        in_user_data: *mut c_void,
        out_ref: *mut EventHandlerRef,
    ) -> OSStatus;
    fn GetEventParameter(
        in_event: EventRef,
        in_name: u32,
        in_desired_type: u32,
        out_actual_type: *mut u32,
        in_buffer_size: usize,
        out_actual_size: *mut usize,
        out_data: *mut c_void,
    ) -> OSStatus;
    fn RegisterEventHotKey(
        in_hot_key_code: u32,
        in_hot_key_modifiers: u32,
        in_hot_key_id: EventHotKeyID,
        in_target: EventTargetRef,
        in_options: u32,
        out_ref: *mut EventHotKeyRef,
    ) -> OSStatus;
    fn UnregisterEventHotKey(in_hot_key: EventHotKeyRef) -> OSStatus;
}

struct RegisteredHotkey {
    id: u32,
    accel: String,
    hk_ref: EventHotKeyRef,
}

struct HotkeyState {
    installed: bool,
    next_id: u32,
    proxy: Option<EventLoopProxy<HostEvent>>,
    by_accel: HashMap<String, RegisteredHotkey>,
    by_id: HashMap<u32, String>,
}

thread_local! {
    static HOTKEY_STATE: RefCell<HotkeyState> = RefCell::new(HotkeyState {
        installed: false,
        next_id: 1,
        proxy: None,
        by_accel: HashMap::new(),
        by_id: HashMap::new(),
    });
}

extern "C" fn carbon_hotkey_handler(
    _next: EventHandlerCallRef,
    event: EventRef,
    _user_data: *mut c_void,
) -> OSStatus {
    let mut hk_id = EventHotKeyID {
        signature: 0,
        id: 0,
    };
    let status = unsafe {
        GetEventParameter(
            event,
            K_EVENT_PARAM_DIRECT_OBJECT,
            TYPE_EVENT_HOTKEY_ID,
            std::ptr::null_mut(),
            std::mem::size_of::<EventHotKeyID>(),
            std::ptr::null_mut(),
            (&mut hk_id as *mut EventHotKeyID).cast::<c_void>(),
        )
    };
    if status == NO_ERR && hk_id.signature == POTTO_SIGNATURE {
        HOTKEY_STATE.with(|st| {
            let guard = st.borrow();
            if let (Some(accel), Some(proxy)) = (guard.by_id.get(&hk_id.id), guard.proxy.as_ref()) {
                let _ = proxy.send_event(HostEvent::GlobalShortcut {
                    accelerator: accel.clone(),
                });
            }
        });
    }
    NO_ERR
}

pub fn register(accelerator: &str, proxy: &EventLoopProxy<HostEvent>) -> Result<(), String> {
    let norm = normalize_accel(accelerator);
    let (key_code, mods) = parse_carbon_hotkey(&norm)?;
    HOTKEY_STATE.with(|st| {
        let mut guard = st.borrow_mut();
        guard.proxy = Some(proxy.clone());
        if guard.by_accel.contains_key(&norm) {
            return Ok(());
        }
        if !guard.installed {
            let spec = EventTypeSpec {
                event_class: K_EVENT_CLASS_KEYBOARD,
                event_kind: K_EVENT_HOTKEY_PRESSED,
            };
            let mut handler_ref: EventHandlerRef = std::ptr::null_mut();
            let status = unsafe {
                InstallEventHandler(
                    GetApplicationEventTarget(),
                    carbon_hotkey_handler,
                    1,
                    &spec,
                    std::ptr::null_mut(),
                    &mut handler_ref,
                )
            };
            if status != NO_ERR {
                return Err(format!("InstallEventHandler failed with OSStatus {status}"));
            }
            guard.installed = true;
        }
        let id = guard.next_id;
        guard.next_id = guard.next_id.wrapping_add(1).max(1);
        let hk_id = EventHotKeyID {
            signature: POTTO_SIGNATURE,
            id,
        };
        let mut hk_ref: EventHotKeyRef = std::ptr::null_mut();
        let status = unsafe {
            RegisterEventHotKey(
                key_code,
                mods,
                hk_id,
                GetApplicationEventTarget(),
                0,
                &mut hk_ref,
            )
        };
        if status != NO_ERR || hk_ref.is_null() {
            return Err(format!(
                "RegisterEventHotKey failed for '{accelerator}' (OSStatus {status})"
            ));
        }
        guard.by_id.insert(id, norm.clone());
        guard.by_accel.insert(
            norm.clone(),
            RegisteredHotkey {
                id,
                accel: norm,
                hk_ref,
            },
        );
        Ok(())
    })
}

pub fn unregister(accelerator: &str) -> bool {
    let norm = normalize_accel(accelerator);
    HOTKEY_STATE.with(|st| {
        let mut guard = st.borrow_mut();
        if let Some(entry) = guard.by_accel.remove(&norm) {
            guard.by_id.remove(&entry.id);
            unsafe {
                let _ = UnregisterEventHotKey(entry.hk_ref);
            }
            true
        } else {
            false
        }
    })
}

pub fn unregister_all() {
    HOTKEY_STATE.with(|st| {
        let mut guard = st.borrow_mut();
        for (_, entry) in guard.by_accel.drain() {
            unsafe {
                let _ = UnregisterEventHotKey(entry.hk_ref);
            }
        }
        guard.by_id.clear();
    });
}

pub fn list() -> Vec<String> {
    HOTKEY_STATE.with(|st| {
        let mut out: Vec<String> = st
            .borrow()
            .by_accel
            .values()
            .map(|e| e.accel.clone())
            .collect();
        out.sort();
        out
    })
}

fn normalize_accel(raw: &str) -> String {
    raw.split('+')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("+")
}

fn parse_carbon_hotkey(accel: &str) -> Result<(u32, u32), String> {
    let mut mods = 0u32;
    let mut key_code: Option<u32> = None;
    for part in accel.split('+') {
        let p = part.trim().to_ascii_lowercase();
        match p.as_str() {
            "cmd" | "command" | "meta" | "super" | "cmdorctrl" | "commandorcontrol" => {
                mods |= CMD_KEY;
            }
            "shift" => mods |= SHIFT_KEY,
            "alt" | "option" | "opt" => mods |= OPTION_KEY,
            "ctrl" | "control" => mods |= CONTROL_KEY,
            k => {
                key_code = Some(macos_vk_code(k).ok_or_else(|| {
                    format!("unsupported global shortcut key '{part}' in '{accel}'")
                })?);
            }
        }
    }
    let code = key_code.ok_or_else(|| format!("shortcut '{accel}' missing non-modifier key"))?;
    if mods == 0 {
        return Err(format!(
            "global shortcut '{accel}' must include at least one modifier (Cmd/Ctrl/Alt/Shift)"
        ));
    }
    Ok((code, mods))
}

fn macos_vk_code(key: &str) -> Option<u32> {
    Some(match key {
        "a" => 0x00,
        "s" => 0x01,
        "d" => 0x02,
        "f" => 0x03,
        "h" => 0x04,
        "g" => 0x05,
        "z" => 0x06,
        "x" => 0x07,
        "c" => 0x08,
        "v" => 0x09,
        "b" => 0x0B,
        "q" => 0x0C,
        "w" => 0x0D,
        "e" => 0x0E,
        "r" => 0x0F,
        "y" => 0x10,
        "t" => 0x11,
        "1" => 0x12,
        "2" => 0x13,
        "3" => 0x14,
        "4" => 0x15,
        "6" => 0x16,
        "5" => 0x17,
        "=" => 0x18,
        "9" => 0x19,
        "7" => 0x1A,
        "-" => 0x1B,
        "8" => 0x1C,
        "0" => 0x1D,
        "]" => 0x1E,
        "o" => 0x1F,
        "u" => 0x20,
        "[" => 0x21,
        "i" => 0x22,
        "p" => 0x23,
        "enter" | "return" => 0x24,
        "l" => 0x25,
        "j" => 0x26,
        "'" => 0x27,
        "k" => 0x28,
        ";" => 0x29,
        "\\" => 0x2A,
        "," => 0x2B,
        "/" => 0x2C,
        "n" => 0x2D,
        "m" => 0x2E,
        "." => 0x2F,
        "tab" => 0x30,
        "space" => 0x31,
        "`" => 0x32,
        "backspace" => 0x33,
        "escape" | "esc" => 0x35,
        "f1" => 0x7A,
        "f2" => 0x78,
        "f3" => 0x63,
        "f4" => 0x76,
        "f5" => 0x60,
        "f6" => 0x61,
        "f7" => 0x62,
        "f8" => 0x64,
        "f9" => 0x65,
        "f10" => 0x6D,
        "f11" => 0x67,
        "f12" => 0x6F,
        "left" | "arrowleft" => 0x7B,
        "right" | "arrowright" => 0x7C,
        "down" | "arrowdown" => 0x7D,
        "up" | "arrowup" => 0x7E,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_standard_accelerators_and_rejects_unmodified_keys() {
        let (code, mods) = parse_carbon_hotkey("CmdOrCtrl+Shift+K").unwrap();
        assert_eq!(code, 0x28);
        assert_eq!(mods, CMD_KEY | SHIFT_KEY);

        let (sp, m2) = parse_carbon_hotkey("Alt+Space").unwrap();
        assert_eq!(sp, 0x31);
        assert_eq!(m2, OPTION_KEY);

        assert!(parse_carbon_hotkey("K").is_err());
        assert!(parse_carbon_hotkey("Cmd+UnknownKey").is_err());
    }
}
