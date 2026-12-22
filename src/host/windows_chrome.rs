//! Zero-dependency native Windows desktop chrome (`menu.set`, `tray.set`/`remove`,
//! `shortcut.register`/`unregister`/`list`, and native balloon/toast notifications)
//! implemented directly over Win32 `user32.dll`, `shell32.dll`, and `comctl32.dll`
//! so `potto-runtime.exe` stays ultra-lean with full macOS feature parity.

#![cfg_attr(not(target_os = "windows"), allow(dead_code))]

#[cfg(target_os = "windows")]
use crate::host::HostEvent;
#[cfg(target_os = "windows")]
use serde_json::Value;
#[cfg(target_os = "windows")]
use tao::event_loop::EventLoopProxy;

// Win32 RegisterHotKey modifier bitflags (cross-platform constants for unit testing)
pub const MOD_ALT: u32 = 0x0001;
pub const MOD_CONTROL: u32 = 0x0002;
pub const MOD_SHIFT: u32 = 0x0004;
pub const MOD_WIN: u32 = 0x0008;
pub const MOD_NOREPEAT: u32 = 0x4000;

/// Parses a cross-platform accelerator string (e.g. `"CmdOrCtrl+Shift+P"`, `"Alt+Space"`,
/// `"Ctrl+F12"`) into Windows `(fsModifiers, virtualKeyCode)`.
pub fn parse_windows_accelerator(accel: &str) -> Result<(u32, u32), String> {
    let parts: Vec<&str> = accel
        .split('+')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if parts.is_empty() {
        return Err("empty shortcut accelerator".into());
    }
    let mut mods: u32 = 0;
    let mut vk: Option<u32> = None;
    for part in parts {
        match part.to_ascii_lowercase().as_str() {
            "cmdorctrl" | "commandorcontrol" | "ctrl" | "control" => mods |= MOD_CONTROL,
            "alt" | "option" | "opt" => mods |= MOD_ALT,
            "shift" => mods |= MOD_SHIFT,
            "cmd" | "command" | "super" | "meta" | "win" | "windows" => mods |= MOD_WIN,
            other => {
                if vk.is_some() {
                    return Err(format!("multiple primary keys in accelerator '{accel}'"));
                }
                vk = Some(
                    str_to_win_vk(other)
                        .ok_or_else(|| format!("unsupported key '{part}' in '{accel}'"))?,
                );
            }
        }
    }
    let key = vk.ok_or_else(|| format!("missing primary key in accelerator '{accel}'"))?;
    if mods == 0 {
        return Err(format!(
            "global shortcut '{accel}' must include at least one modifier (CmdOrCtrl/Ctrl/Alt/Shift)"
        ));
    }
    Ok((mods | MOD_NOREPEAT, key))
}

fn str_to_win_vk(k: &str) -> Option<u32> {
    if k.len() == 1 {
        let b = k.as_bytes()[0];
        if b.is_ascii_alphabetic() {
            return Some(u32::from(b.to_ascii_uppercase())); // 'A'..='Z' == 0x41..=0x5A
        }
        if b.is_ascii_digit() {
            return Some(u32::from(b)); // '0'..='9' == 0x30..=0x39
        }
        return match b {
            b';' => Some(0xBA),  // VK_OEM_1
            b'=' => Some(0xBB),  // VK_OEM_PLUS
            b',' => Some(0xBC),  // VK_OEM_COMMA
            b'-' => Some(0xBD),  // VK_OEM_MINUS
            b'.' => Some(0xBE),  // VK_OEM_PERIOD
            b'/' => Some(0xBF),  // VK_OEM_2
            b'`' => Some(0xC0),  // VK_OEM_3
            b'[' => Some(0xDB),  // VK_OEM_4
            b'\\' => Some(0xDC), // VK_OEM_5
            b']' => Some(0xDD),  // VK_OEM_6
            b'\'' => Some(0xDE), // VK_OEM_7
            _ => None,
        };
    }
    if let Some(num) = k.strip_prefix('f') {
        if let Ok(n) = num.parse::<u32>() {
            if (1..=24).contains(&n) {
                return Some(0x70 + (n - 1)); // VK_F1..=VK_F24
            }
        }
    }
    match k {
        "space" => Some(0x20),
        "enter" | "return" => Some(0x0D),
        "tab" => Some(0x09),
        "esc" | "escape" => Some(0x1B),
        "backspace" | "back" => Some(0x08),
        "delete" | "del" => Some(0x2E),
        "insert" | "ins" => Some(0x2D),
        "up" | "arrowup" => Some(0x26),
        "down" | "arrowdown" => Some(0x28),
        "left" | "arrowleft" => Some(0x25),
        "right" | "arrowright" => Some(0x27),
        "home" => Some(0x24),
        "end" => Some(0x23),
        "pageup" | "pgup" => Some(0x21),
        "pagedown" | "pgdn" => Some(0x22),
        "plus" | "equal" => Some(0xBB),
        "minus" => Some(0xBD),
        "slash" => Some(0xBF),
        "backslash" => Some(0xDC),
        "comma" => Some(0xBC),
        "period" => Some(0xBE),
        _ => None,
    }
}

/// Standard Win64 `NOTIFYICONDATAW` layout (exact size: 976 bytes on 64-bit Windows).
#[repr(C)]
#[derive(Clone)]
pub struct NotifyIconDataW {
    pub cb_size: u32,
    pub h_wnd: isize,
    pub u_id: u32,
    pub u_flags: u32,
    pub u_callback_message: u32,
    pub h_icon: isize,
    pub sz_tip: [u16; 128],
    pub dw_state: u32,
    pub dw_state_mask: u32,
    pub sz_info: [u16; 256],
    pub u_timeout_or_version: u32,
    pub sz_info_title: [u16; 64],
    pub dw_info_flags: u32,
    pub guid_item: [u8; 16],
    pub h_balloon_icon: isize,
}

impl Default for NotifyIconDataW {
    fn default() -> Self {
        Self {
            cb_size: std::mem::size_of::<Self>() as u32,
            h_wnd: 0,
            u_id: 0,
            u_flags: 0,
            u_callback_message: 0,
            h_icon: 0,
            sz_tip: [0; 128],
            dw_state: 0,
            dw_state_mask: 0,
            sz_info: [0; 256],
            u_timeout_or_version: 0,
            sz_info_title: [0; 64],
            dw_info_flags: 0,
            guid_item: [0; 16],
            h_balloon_icon: 0,
        }
    }
}

#[allow(dead_code)]
fn copy_utf16_trunc(dst: &mut [u16], src: &str) {
    dst.fill(0);
    if dst.is_empty() {
        return;
    }
    let max = dst.len() - 1;
    for (slot, unit) in dst.iter_mut().take(max).zip(src.encode_utf16()) {
        *slot = unit;
    }
}

#[cfg(target_os = "windows")]
#[allow(clippy::upper_case_acronyms)]
mod win32_impl {
    use super::*;
    use std::cell::RefCell;
    use std::collections::{HashMap, VecDeque};
    use std::ffi::c_void;
    use std::sync::{mpsc, Mutex, OnceLock};

    type HWND = isize;
    type HMENU = isize;
    type HICON = isize;
    type HINSTANCE = isize;
    type WPARAM = usize;
    type LPARAM = isize;
    type LRESULT = isize;
    type BOOL = i32;

    const WM_COMMAND: u32 = 0x0111;
    const WM_TIMER: u32 = 0x0113;
    const WM_HOTKEY: u32 = 0x0312;
    const WM_LBUTTONUP: u32 = 0x0202;
    const WM_RBUTTONUP: u32 = 0x0205;
    const WM_CONTEXTMENU: u32 = 0x007B;
    const WM_APP_TRAY: u32 = 0x8000 + 101;
    const WM_APP_CMD: u32 = 0x8000 + 102;

    const MF_STRING: u32 = 0x0000_0000;
    const MF_GRAYED: u32 = 0x0000_0001;
    const MF_POPUP: u32 = 0x0000_0010;
    const MF_SEPARATOR: u32 = 0x0000_0800;

    const TPM_RIGHTBUTTON: u32 = 0x0002;
    const TPM_NONOTIFY: u32 = 0x0080;
    const TPM_RETURNCMD: u32 = 0x0100;

    const NIM_ADD: u32 = 0x0000_0000;
    const NIM_MODIFY: u32 = 0x0000_0001;
    const NIM_DELETE: u32 = 0x0000_0002;

    const NIF_MESSAGE: u32 = 0x0000_0001;
    const NIF_ICON: u32 = 0x0000_0002;
    const NIF_TIP: u32 = 0x0000_0004;
    const NIF_INFO: u32 = 0x0000_0010;
    const NIIF_INFO: u32 = 0x0000_0001;

    const IDI_APPLICATION: *const u16 = 32512 as *const u16;
    const MENU_SUBCLASS_ID: usize = 0x504F_5454; // 'POTT'
    const TRAY_ICON_ID: u32 = 1;
    const TOAST_ICON_ID: u32 = 2;
    const TOAST_CLEANUP_TIMER_ID: usize = 9001;
    const MENU_CMD_BASE: u32 = 20_001;
    const TRAY_CMD_BASE: u32 = 30_001;

    #[repr(C)]
    struct POINT {
        x: i32,
        y: i32,
    }

    #[repr(C)]
    struct MSG {
        hwnd: HWND,
        message: u32,
        w_param: WPARAM,
        l_param: LPARAM,
        time: u32,
        pt: POINT,
    }

    type WndProc = unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT;
    type SubclassProc =
        unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM, usize, usize) -> LRESULT;

    #[repr(C)]
    struct WNDCLASSW {
        style: u32,
        lpfn_wnd_proc: WndProc,
        cb_cls_extra: i32,
        cb_wnd_extra: i32,
        h_instance: HINSTANCE,
        h_icon: HICON,
        h_cursor: isize,
        hbr_background: isize,
        lpsz_menu_name: *const u16,
        lpsz_class_name: *const u16,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleHandleW(lp_module_name: *const u16) -> HINSTANCE;
    }

    #[link(name = "user32")]
    extern "system" {
        fn RegisterClassW(lp_wnd_class: *const WNDCLASSW) -> u16;
        fn CreateWindowExW(
            dw_ex_style: u32,
            lp_class_name: *const u16,
            lp_window_name: *const u16,
            dw_style: u32,
            x: i32,
            y: i32,
            n_width: i32,
            n_height: i32,
            h_wnd_parent: HWND,
            h_menu: HMENU,
            h_instance: HINSTANCE,
            lp_param: *mut c_void,
        ) -> HWND;
        fn DefWindowProcW(hwnd: HWND, msg: u32, w_param: WPARAM, l_param: LPARAM) -> LRESULT;
        fn GetMessageW(lp_msg: *mut MSG, hwnd: HWND, min: u32, max: u32) -> BOOL;
        fn TranslateMessage(lp_msg: *const MSG) -> BOOL;
        fn DispatchMessageW(lp_msg: *const MSG) -> LRESULT;
        fn PostMessageW(hwnd: HWND, msg: u32, w_param: WPARAM, l_param: LPARAM) -> BOOL;
        fn SetTimer(
            hwnd: HWND,
            n_id_event: usize,
            u_elapse: u32,
            lp_timer_func: *const c_void,
        ) -> usize;
        fn KillTimer(hwnd: HWND, u_id_event: usize) -> BOOL;
        fn CreateMenu() -> HMENU;
        fn CreatePopupMenu() -> HMENU;
        fn AppendMenuW(
            h_menu: HMENU,
            u_flags: u32,
            u_id_new_item: usize,
            lp_new_item: *const u16,
        ) -> BOOL;
        fn SetMenu(hwnd: HWND, h_menu: HMENU) -> BOOL;
        fn DrawMenuBar(hwnd: HWND) -> BOOL;
        fn DestroyMenu(h_menu: HMENU) -> BOOL;
        fn TrackPopupMenuEx(
            h_menu: HMENU,
            u_flags: u32,
            x: i32,
            y: i32,
            hwnd: HWND,
            lptpm: *const c_void,
        ) -> i32;
        fn GetCursorPos(lp_point: *mut POINT) -> BOOL;
        fn SetForegroundWindow(hwnd: HWND) -> BOOL;
        fn LoadIconW(h_instance: HINSTANCE, lp_icon_name: *const u16) -> HICON;
        fn CreateIconFromResourceEx(
            presbits: *const u8,
            dw_res_size: u32,
            f_icon: BOOL,
            dw_ver: u32,
            cx_desired: i32,
            cy_desired: i32,
            flags: u32,
        ) -> HICON;
        fn DestroyIcon(h_icon: HICON) -> BOOL;
        fn RegisterHotKey(hwnd: HWND, id: i32, fs_modifiers: u32, vk: u32) -> BOOL;
        fn UnregisterHotKey(hwnd: HWND, id: i32) -> BOOL;
    }

    #[link(name = "shell32")]
    extern "system" {
        fn Shell_NotifyIconW(dw_message: u32, lp_data: *const NotifyIconDataW) -> BOOL;
    }

    #[link(name = "comctl32")]
    extern "system" {
        fn SetWindowSubclass(
            hwnd: HWND,
            pfn_subclass: SubclassProc,
            u_id_subclass: usize,
            dw_ref_data: usize,
        ) -> BOOL;
        fn DefSubclassProc(hwnd: HWND, u_msg: u32, w_param: WPARAM, l_param: LPARAM) -> LRESULT;
    }

    fn to_wide_null(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    // -----------------------------------------------------------------------
    // 1. Main-Window Native Win32 Menu Bar (`menu.set`)
    // -----------------------------------------------------------------------

    struct MainMenuState {
        subclassed_hwnd: Option<HWND>,
        current_hmenu: Option<HMENU>,
        cmd_to_id: HashMap<u32, String>,
        proxy: Option<EventLoopProxy<HostEvent>>,
    }

    static MAIN_MENU: OnceLock<Mutex<MainMenuState>> = OnceLock::new();

    fn main_menu_state() -> &'static Mutex<MainMenuState> {
        MAIN_MENU.get_or_init(|| {
            Mutex::new(MainMenuState {
                subclassed_hwnd: None,
                current_hmenu: None,
                cmd_to_id: HashMap::new(),
                proxy: None,
            })
        })
    }

    unsafe extern "system" fn menu_subclass_proc(
        hwnd: HWND,
        msg: u32,
        w_param: WPARAM,
        l_param: LPARAM,
        _subclass_id: usize,
        _ref_data: usize,
    ) -> LRESULT {
        if msg == WM_COMMAND && l_param == 0 {
            let cmd_id = (w_param & 0xFFFF) as u32;
            let hit = main_menu_state().lock().ok().and_then(|g| {
                let id = g.cmd_to_id.get(&cmd_id)?.clone();
                let proxy = g.proxy.clone()?;
                Some((id, proxy))
            });
            if let Some((id, proxy)) = hit {
                let _ = proxy.send_event(HostEvent::MenuClick { id });
                return 0;
            }
        }
        DefSubclassProc(hwnd, msg, w_param, l_param)
    }

    fn populate_win32_menu(
        hmenu: HMENU,
        items: &[Value],
        cmd_map: &mut HashMap<u32, String>,
        next_cmd: &mut u32,
    ) {
        for raw in items {
            let is_sep = raw
                .get("separator")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                || raw.get("type").and_then(Value::as_str) == Some("separator");
            if is_sep {
                unsafe {
                    AppendMenuW(hmenu, MF_SEPARATOR, 0, std::ptr::null());
                }
                continue;
            }
            let base_label = raw
                .get("label")
                .or_else(|| raw.get("title"))
                .and_then(Value::as_str)
                .unwrap_or("Item");
            let accel = raw.get("accelerator").and_then(Value::as_str).unwrap_or("");
            let display = if accel.is_empty() {
                base_label.to_string()
            } else {
                let win_accel = accel
                    .replace("CmdOrCtrl", "Ctrl")
                    .replace("CommandOrControl", "Ctrl");
                format!("{base_label}\t{win_accel}")
            };
            let wide = to_wide_null(&display);

            if let Some(children) = raw.get("items").and_then(Value::as_array) {
                let sub = unsafe { CreatePopupMenu() };
                if sub != 0 {
                    populate_win32_menu(sub, children, cmd_map, next_cmd);
                    unsafe {
                        AppendMenuW(hmenu, MF_POPUP, sub as usize, wide.as_ptr());
                    }
                }
                continue;
            }

            let enabled = raw.get("enabled").and_then(Value::as_bool).unwrap_or(true);
            let id_str = raw
                .get("id")
                .or_else(|| raw.get("role"))
                .and_then(Value::as_str)
                .unwrap_or(base_label)
                .to_string();
            let cmd = *next_cmd;
            *next_cmd += 1;
            cmd_map.insert(cmd, id_str);
            let flags = if enabled {
                MF_STRING
            } else {
                MF_STRING | MF_GRAYED
            };
            unsafe {
                AppendMenuW(hmenu, flags, cmd as usize, wide.as_ptr());
            }
        }
    }

    pub fn set_custom_menu(
        main_hwnd: isize,
        menus: &[Value],
        proxy: &EventLoopProxy<HostEvent>,
    ) -> bool {
        if main_hwnd == 0 {
            return false;
        }
        let bar = unsafe { CreateMenu() };
        if bar == 0 {
            return false;
        }
        let mut cmd_map = HashMap::new();
        let mut next_cmd = MENU_CMD_BASE;
        for m in menus {
            let title = m.get("title").and_then(Value::as_str).unwrap_or("Menu");
            let sub = unsafe { CreatePopupMenu() };
            if sub == 0 {
                continue;
            }
            if let Some(items) = m.get("items").and_then(Value::as_array) {
                populate_win32_menu(sub, items, &mut cmd_map, &mut next_cmd);
            }
            let wide = to_wide_null(title);
            unsafe {
                AppendMenuW(bar, MF_POPUP, sub as usize, wide.as_ptr());
            }
        }

        let mut prev_menu: Option<HMENU> = None;
        if let Ok(mut g) = main_menu_state().lock() {
            if g.subclassed_hwnd != Some(main_hwnd) {
                unsafe {
                    SetWindowSubclass(main_hwnd, menu_subclass_proc, MENU_SUBCLASS_ID, 0);
                }
                g.subclassed_hwnd = Some(main_hwnd);
            }
            prev_menu = g.current_hmenu.replace(bar);
            g.cmd_to_id = cmd_map;
            g.proxy = Some(proxy.clone());
        }
        unsafe {
            SetMenu(main_hwnd, bar);
            DrawMenuBar(main_hwnd);
            if let Some(old) = prev_menu {
                DestroyMenu(old);
            }
        }
        true
    }

    // -----------------------------------------------------------------------
    // 2. Background Win32 Message Thread for Tray, Global Hotkeys & Notifications
    // -----------------------------------------------------------------------

    enum ChromeCmd {
        SetTray {
            title: Option<String>,
            tooltip: Option<String>,
            icon_bytes: Option<Vec<u8>>,
            items: Option<Vec<Value>>,
            proxy: EventLoopProxy<HostEvent>,
            reply: mpsc::SyncSender<bool>,
        },
        RemoveTray {
            reply: mpsc::SyncSender<bool>,
        },
        RegisterShortcut {
            accel: String,
            proxy: EventLoopProxy<HostEvent>,
            reply: mpsc::SyncSender<Result<(), String>>,
        },
        UnregisterShortcut {
            accel: String,
            reply: mpsc::SyncSender<bool>,
        },
        ListShortcuts {
            reply: mpsc::SyncSender<Vec<String>>,
        },
        ShowNotification {
            title: String,
            body: String,
            reply: mpsc::SyncSender<bool>,
        },
        CleanupAll {
            reply: mpsc::SyncSender<()>,
        },
    }

    struct WorkerHandle {
        hwnd: HWND,
        queue: Mutex<VecDeque<ChromeCmd>>,
    }

    static WORKER: OnceLock<Option<WorkerHandle>> = OnceLock::new();

    struct ThreadChromeState {
        tray_active: bool,
        tray_custom_hicon: Option<HICON>,
        tray_items: Vec<Value>,
        tray_proxy: Option<EventLoopProxy<HostEvent>>,
        toast_active: bool,
        next_hotkey_id: i32,
        hk_by_accel: HashMap<String, i32>,
        hk_by_id: HashMap<i32, String>,
        hk_proxy: Option<EventLoopProxy<HostEvent>>,
    }

    thread_local! {
        static THREAD_STATE: RefCell<ThreadChromeState> = RefCell::new(ThreadChromeState {
            tray_active: false,
            tray_custom_hicon: None,
            tray_items: Vec::new(),
            tray_proxy: None,
            toast_active: false,
            next_hotkey_id: 1,
            hk_by_accel: HashMap::new(),
            hk_by_id: HashMap::new(),
            hk_proxy: None,
        });
    }

    fn default_app_hicon() -> HICON {
        unsafe { LoadIconW(0, IDI_APPLICATION) }
    }

    fn png_bytes_to_hicon(png: &[u8]) -> Option<HICON> {
        if png.len() < 24 || &png[..8] != b"\x89PNG\r\n\x1a\n" {
            return None;
        }
        let h = unsafe {
            CreateIconFromResourceEx(png.as_ptr(), png.len() as u32, 1, 0x0003_0000, 32, 32, 0)
        };
        if h != 0 {
            Some(h)
        } else {
            None
        }
    }

    fn ensure_worker() -> Option<&'static WorkerHandle> {
        WORKER
            .get_or_init(|| {
                let (ready_tx, ready_rx) = mpsc::sync_channel::<Option<HWND>>(1);
                let _ = std::thread::Builder::new()
                    .name("potto-win32-chrome".into())
                    .spawn(move || {
                        let hinst = unsafe { GetModuleHandleW(std::ptr::null()) };
                        let class_name = to_wide_null("PottoWin32ChromeHiddenWnd");
                        let wc = WNDCLASSW {
                            style: 0,
                            lpfn_wnd_proc: chrome_wnd_proc,
                            cb_cls_extra: 0,
                            cb_wnd_extra: 0,
                            h_instance: hinst,
                            h_icon: 0,
                            h_cursor: 0,
                            hbr_background: 0,
                            lpsz_menu_name: std::ptr::null(),
                            lpsz_class_name: class_name.as_ptr(),
                        };
                        unsafe {
                            RegisterClassW(&wc);
                        }
                        let hwnd = unsafe {
                            CreateWindowExW(
                                0,
                                class_name.as_ptr(),
                                class_name.as_ptr(),
                                0,
                                0,
                                0,
                                0,
                                0,
                                0,
                                0,
                                hinst,
                                std::ptr::null_mut(),
                            )
                        };
                        if hwnd == 0 {
                            let _ = ready_tx.send(None);
                            return;
                        }
                        let _ = ready_tx.send(Some(hwnd));
                        let mut msg = MSG {
                            hwnd: 0,
                            message: 0,
                            w_param: 0,
                            l_param: 0,
                            time: 0,
                            pt: POINT { x: 0, y: 0 },
                        };
                        while unsafe { GetMessageW(&mut msg, 0, 0, 0) } > 0 {
                            unsafe {
                                TranslateMessage(&msg);
                                DispatchMessageW(&msg);
                            }
                        }
                    });
                let hwnd = ready_rx.recv().ok().flatten()?;
                Some(WorkerHandle {
                    hwnd,
                    queue: Mutex::new(VecDeque::new()),
                })
            })
            .as_ref()
    }

    fn dispatch_cmd(cmd: ChromeCmd) -> bool {
        let Some(w) = ensure_worker() else {
            return false;
        };
        if let Ok(mut q) = w.queue.lock() {
            q.push_back(cmd);
        }
        unsafe { PostMessageW(w.hwnd, WM_APP_CMD, 0, 0) != 0 }
    }

    fn drain_commands(hwnd: HWND) {
        let Some(Some(w)) = WORKER.get() else {
            return;
        };
        loop {
            let next = w.queue.lock().ok().and_then(|mut q| q.pop_front());
            let Some(cmd) = next else {
                break;
            };
            handle_cmd_on_worker(hwnd, cmd);
        }
    }

    fn handle_cmd_on_worker(hwnd: HWND, cmd: ChromeCmd) {
        THREAD_STATE.with(|cell| {
            let mut st = cell.borrow_mut();
            match cmd {
                ChromeCmd::SetTray {
                    title,
                    tooltip,
                    icon_bytes,
                    items,
                    proxy,
                    reply,
                } => {
                    let mut nid = NotifyIconDataW {
                        h_wnd: hwnd,
                        u_id: TRAY_ICON_ID,
                        u_flags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
                        u_callback_message: WM_APP_TRAY,
                        ..Default::default()
                    };
                    if let Some(ref bytes) = icon_bytes {
                        if let Some(new_icon) = png_bytes_to_hicon(bytes) {
                            if let Some(old) = st.tray_custom_hicon.replace(new_icon) {
                                unsafe {
                                    DestroyIcon(old);
                                }
                            }
                        }
                    }
                    nid.h_icon = st.tray_custom_hicon.unwrap_or_else(default_app_hicon);
                    let tip = tooltip
                        .as_deref()
                        .or(title.as_deref())
                        .unwrap_or("Potto");
                    copy_utf16_trunc(&mut nid.sz_tip, tip);
                    let action = if st.tray_active { NIM_MODIFY } else { NIM_ADD };
                    let ok = unsafe { Shell_NotifyIconW(action, &nid) != 0 };
                    if ok {
                        st.tray_active = true;
                        st.tray_items = items.unwrap_or_default();
                        st.tray_proxy = Some(proxy);
                    }
                    let _ = reply.send(ok);
                }
                ChromeCmd::RemoveTray { reply } => {
                    let removed = if st.tray_active {
                        let nid = NotifyIconDataW {
                            h_wnd: hwnd,
                            u_id: TRAY_ICON_ID,
                            ..Default::default()
                        };
                        unsafe {
                            Shell_NotifyIconW(NIM_DELETE, &nid);
                        }
                        if let Some(old) = st.tray_custom_hicon.take() {
                            unsafe {
                                DestroyIcon(old);
                            }
                        }
                        st.tray_active = false;
                        st.tray_items.clear();
                        true
                    } else {
                        false
                    };
                    let _ = reply.send(removed);
                }
                ChromeCmd::RegisterShortcut {
                    accel,
                    proxy,
                    reply,
                } => {
                    let norm = accel.trim().to_string();
                    if st.hk_by_accel.contains_key(&norm) {
                        st.hk_proxy = Some(proxy);
                        let _ = reply.send(Ok(()));
                        return;
                    }
                    match parse_windows_accelerator(&norm) {
                        Err(e) => {
                            let _ = reply.send(Err(e));
                        }
                        Ok((mods, vk)) => {
                            let id = st.next_hotkey_id;
                            let ok = unsafe { RegisterHotKey(hwnd, id, mods, vk) != 0 };
                            if ok {
                                st.next_hotkey_id += 1;
                                st.hk_by_accel.insert(norm.clone(), id);
                                st.hk_by_id.insert(id, norm);
                                st.hk_proxy = Some(proxy);
                                let _ = reply.send(Ok(()));
                            } else {
                                let _ = reply.send(Err(format!(
                                    "failed to register global shortcut '{norm}' (already in use by another app)"
                                )));
                            }
                        }
                    }
                }
                ChromeCmd::UnregisterShortcut { accel, reply } => {
                    let norm = accel.trim();
                    let removed = if let Some(id) = st.hk_by_accel.remove(norm) {
                        st.hk_by_id.remove(&id);
                        unsafe {
                            UnregisterHotKey(hwnd, id);
                        }
                        true
                    } else {
                        false
                    };
                    let _ = reply.send(removed);
                }
                ChromeCmd::ListShortcuts { reply } => {
                    let mut list: Vec<String> = st.hk_by_accel.keys().cloned().collect();
                    list.sort();
                    let _ = reply.send(list);
                }
                ChromeCmd::ShowNotification { title, body, reply } => {
                    let ok = if st.tray_active {
                        let mut nid = NotifyIconDataW {
                            h_wnd: hwnd,
                            u_id: TRAY_ICON_ID,
                            u_flags: NIF_INFO,
                            dw_info_flags: NIIF_INFO,
                            ..Default::default()
                        };
                        copy_utf16_trunc(&mut nid.sz_info_title, &title);
                        copy_utf16_trunc(&mut nid.sz_info, &body);
                        unsafe { Shell_NotifyIconW(NIM_MODIFY, &nid) != 0 }
                    } else {
                        let mut nid = NotifyIconDataW {
                            h_wnd: hwnd,
                            u_id: TOAST_ICON_ID,
                            u_flags: NIF_ICON | NIF_TIP | NIF_INFO,
                            h_icon: default_app_hicon(),
                            dw_info_flags: NIIF_INFO,
                            ..Default::default()
                        };
                        copy_utf16_trunc(&mut nid.sz_tip, &title);
                        copy_utf16_trunc(&mut nid.sz_info_title, &title);
                        copy_utf16_trunc(&mut nid.sz_info, &body);
                        let action = if st.toast_active { NIM_MODIFY } else { NIM_ADD };
                        let ok = unsafe { Shell_NotifyIconW(action, &nid) != 0 };
                        if ok {
                            st.toast_active = true;
                            unsafe {
                                SetTimer(hwnd, TOAST_CLEANUP_TIMER_ID, 5000, std::ptr::null());
                            }
                        }
                        ok
                    };
                    let _ = reply.send(ok);
                }
                ChromeCmd::CleanupAll { reply } => {
                    if st.tray_active {
                        let nid = NotifyIconDataW {
                            h_wnd: hwnd,
                            u_id: TRAY_ICON_ID,
                            ..Default::default()
                        };
                        unsafe {
                            Shell_NotifyIconW(NIM_DELETE, &nid);
                        }
                        st.tray_active = false;
                    }
                    if st.toast_active {
                        let nid = NotifyIconDataW {
                            h_wnd: hwnd,
                            u_id: TOAST_ICON_ID,
                            ..Default::default()
                        };
                        unsafe {
                            KillTimer(hwnd, TOAST_CLEANUP_TIMER_ID);
                            Shell_NotifyIconW(NIM_DELETE, &nid);
                        }
                        st.toast_active = false;
                    }
                    if let Some(old) = st.tray_custom_hicon.take() {
                        unsafe {
                            DestroyIcon(old);
                        }
                    }
                    for (_, id) in st.hk_by_accel.drain() {
                        unsafe {
                            UnregisterHotKey(hwnd, id);
                        }
                    }
                    st.hk_by_id.clear();
                    let _ = reply.send(());
                }
            }
        });
    }

    fn show_tray_popup_menu(hwnd: HWND) {
        let (items, proxy) = THREAD_STATE.with(|cell| {
            let st = cell.borrow();
            (st.tray_items.clone(), st.tray_proxy.clone())
        });
        let Some(proxy) = proxy else {
            return;
        };
        if items.is_empty() {
            let _ = proxy.send_event(HostEvent::TrayClick { id: "tray".into() });
            return;
        }
        let hmenu = unsafe { CreatePopupMenu() };
        if hmenu == 0 {
            return;
        }
        let mut cmd_map = HashMap::new();
        let mut next_cmd = TRAY_CMD_BASE;
        populate_win32_menu(hmenu, &items, &mut cmd_map, &mut next_cmd);
        let mut pt = POINT { x: 0, y: 0 };
        unsafe {
            GetCursorPos(&mut pt);
            SetForegroundWindow(hwnd);
            let chosen = TrackPopupMenuEx(
                hmenu,
                TPM_RIGHTBUTTON | TPM_NONOTIFY | TPM_RETURNCMD,
                pt.x,
                pt.y,
                hwnd,
                std::ptr::null(),
            );
            DestroyMenu(hmenu);
            if chosen > 0 {
                if let Some(id) = cmd_map.get(&(chosen as u32)) {
                    let _ = proxy.send_event(HostEvent::TrayClick { id: id.clone() });
                }
            }
        }
    }

    unsafe extern "system" fn chrome_wnd_proc(
        hwnd: HWND,
        msg: u32,
        w_param: WPARAM,
        l_param: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_APP_CMD => {
                drain_commands(hwnd);
                0
            }
            WM_HOTKEY => {
                let id = w_param as i32;
                let hit = THREAD_STATE.with(|cell| {
                    let st = cell.borrow();
                    let accel = st.hk_by_id.get(&id)?.clone();
                    let proxy = st.hk_proxy.clone()?;
                    Some((accel, proxy))
                });
                if let Some((accelerator, proxy)) = hit {
                    let _ = proxy.send_event(HostEvent::GlobalShortcut { accelerator });
                }
                0
            }
            WM_APP_TRAY => {
                let event = (l_param as u32) & 0xFFFF;
                match event {
                    WM_RBUTTONUP | WM_CONTEXTMENU => show_tray_popup_menu(hwnd),
                    WM_LBUTTONUP => {
                        let (has_items, proxy) = THREAD_STATE.with(|cell| {
                            let st = cell.borrow();
                            (!st.tray_items.is_empty(), st.tray_proxy.clone())
                        });
                        if has_items {
                            show_tray_popup_menu(hwnd);
                        } else if let Some(p) = proxy {
                            let _ = p.send_event(HostEvent::TrayClick { id: "tray".into() });
                        }
                    }
                    _ => {}
                }
                0
            }
            WM_TIMER if w_param == TOAST_CLEANUP_TIMER_ID => {
                THREAD_STATE.with(|cell| {
                    let mut st = cell.borrow_mut();
                    if st.toast_active {
                        let nid = NotifyIconDataW {
                            h_wnd: hwnd,
                            u_id: TOAST_ICON_ID,
                            ..Default::default()
                        };
                        Shell_NotifyIconW(NIM_DELETE, &nid);
                        KillTimer(hwnd, TOAST_CLEANUP_TIMER_ID);
                        st.toast_active = false;
                    }
                });
                0
            }
            _ => DefWindowProcW(hwnd, msg, w_param, l_param),
        }
    }

    pub fn set_tray(
        title: Option<&str>,
        tooltip: Option<&str>,
        icon_bytes: Option<&[u8]>,
        items: Option<&[Value]>,
        proxy: &EventLoopProxy<HostEvent>,
    ) -> bool {
        let (tx, rx) = mpsc::sync_channel(1);
        if !dispatch_cmd(ChromeCmd::SetTray {
            title: title.map(String::from),
            tooltip: tooltip.map(String::from),
            icon_bytes: icon_bytes.map(|b| b.to_vec()),
            items: items.map(|s| s.to_vec()),
            proxy: proxy.clone(),
            reply: tx,
        }) {
            return false;
        }
        rx.recv().unwrap_or(false)
    }

    pub fn remove_tray() -> bool {
        let (tx, rx) = mpsc::sync_channel(1);
        if !dispatch_cmd(ChromeCmd::RemoveTray { reply: tx }) {
            return false;
        }
        rx.recv().unwrap_or(false)
    }

    pub fn register_shortcut(accel: &str, proxy: &EventLoopProxy<HostEvent>) -> Result<(), String> {
        let (tx, rx) = mpsc::sync_channel(1);
        if !dispatch_cmd(ChromeCmd::RegisterShortcut {
            accel: accel.to_string(),
            proxy: proxy.clone(),
            reply: tx,
        }) {
            return Err("failed to start Windows shortcut worker thread".into());
        }
        rx.recv()
            .unwrap_or_else(|_| Err("Windows shortcut worker disconnected".into()))
    }

    pub fn unregister_shortcut(accel: &str) -> bool {
        let (tx, rx) = mpsc::sync_channel(1);
        if !dispatch_cmd(ChromeCmd::UnregisterShortcut {
            accel: accel.to_string(),
            reply: tx,
        }) {
            return false;
        }
        rx.recv().unwrap_or(false)
    }

    pub fn list_shortcuts() -> Vec<String> {
        let (tx, rx) = mpsc::sync_channel(1);
        if !dispatch_cmd(ChromeCmd::ListShortcuts { reply: tx }) {
            return Vec::new();
        }
        rx.recv().unwrap_or_default()
    }

    pub fn show_notification(title: &str, body: &str) -> bool {
        let (tx, rx) = mpsc::sync_channel(1);
        if !dispatch_cmd(ChromeCmd::ShowNotification {
            title: title.to_string(),
            body: body.to_string(),
            reply: tx,
        }) {
            return false;
        }
        rx.recv().unwrap_or(false)
    }

    pub fn cleanup_all() {
        if WORKER.get().is_none() {
            return;
        }
        let (tx, rx) = mpsc::sync_channel(1);
        if dispatch_cmd(ChromeCmd::CleanupAll { reply: tx }) {
            let _ = rx.recv_timeout(std::time::Duration::from_millis(400));
        }
    }
}

#[cfg(target_os = "windows")]
pub use win32_impl::{
    cleanup_all, list_shortcuts, register_shortcut, remove_tray, set_custom_menu, set_tray,
    show_notification, unregister_shortcut,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_windows_accelerators_and_rejects_invalid() {
        let (mods, vk) = parse_windows_accelerator("CmdOrCtrl+Shift+P").unwrap();
        assert_eq!(mods, MOD_CONTROL | MOD_SHIFT | MOD_NOREPEAT);
        assert_eq!(vk, u32::from(b'P'));

        let (mods2, vk2) = parse_windows_accelerator("Alt+Space").unwrap();
        assert_eq!(mods2, MOD_ALT | MOD_NOREPEAT);
        assert_eq!(vk2, 0x20);

        let (mods3, vk3) = parse_windows_accelerator("Win+F12").unwrap();
        assert_eq!(mods3, MOD_WIN | MOD_NOREPEAT);
        assert_eq!(vk3, 0x7B);

        assert!(parse_windows_accelerator("P").is_err());
        assert!(parse_windows_accelerator("").is_err());
        assert!(parse_windows_accelerator("Ctrl+UnknownKey").is_err());
    }

    #[test]
    fn notify_icon_data_w_matches_win64_abi_size() {
        if std::mem::size_of::<isize>() == 8 {
            assert_eq!(std::mem::size_of::<NotifyIconDataW>(), 976);
        }
        let mut buf = [0u16; 8];
        copy_utf16_trunc(&mut buf, "HelloWorld");
        assert_eq!(buf[7], 0); // always NUL-terminated
        assert_eq!(String::from_utf16_lossy(&buf[..7]), "HelloWo");
    }
}
