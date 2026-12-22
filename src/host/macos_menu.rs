use crate::host::HostEvent;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject};
use objc2::{define_class, msg_send, sel, AnyThread, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSApplication, NSColor, NSEventModifierFlags, NSImage, NSMenu, NSMenuItem, NSStatusBar,
    NSStatusItem,
};
use objc2_foundation::{NSData, NSSize, NSString};
use serde_json::Value;
use std::cell::RefCell;
use std::collections::HashMap;
use tao::event_loop::EventLoopProxy;
use wry::{WebView, WebViewExtMacOS};

thread_local! {
    static ACTION_PROXY: RefCell<Option<EventLoopProxy<HostEvent>>> = const { RefCell::new(None) };
    static MENU_TAG_IDS: RefCell<HashMap<isize, String>> = RefCell::new(HashMap::new());
    static TRAY_TAG_IDS: RefCell<HashMap<isize, String>> = RefCell::new(HashMap::new());
    static ACTION_TARGET: RefCell<Option<Retained<PottoActionTarget>>> = const { RefCell::new(None) };
    static STATUS_ITEM: RefCell<Option<Retained<NSStatusItem>>> = const { RefCell::new(None) };
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "PottoActionTarget"]
    struct PottoActionTarget;

    impl PottoActionTarget {
        #[unsafe(method(onMenuItem:))]
        fn on_menu_item(&self, sender: &NSMenuItem) {
            let tag = sender.tag();
            let id_opt = MENU_TAG_IDS.with(|m| m.borrow().get(&tag).cloned());
            if let Some(id) = id_opt {
                ACTION_PROXY.with(|p| {
                    if let Some(ref proxy) = *p.borrow() {
                        let _ = proxy.send_event(HostEvent::MenuClick { id });
                    }
                });
            }
        }

        #[unsafe(method(onTrayMenuItem:))]
        fn on_tray_menu_item(&self, sender: &NSMenuItem) {
            let tag = sender.tag();
            let id_opt = TRAY_TAG_IDS.with(|m| m.borrow().get(&tag).cloned());
            if let Some(id) = id_opt {
                ACTION_PROXY.with(|p| {
                    if let Some(ref proxy) = *p.borrow() {
                        let _ = proxy.send_event(HostEvent::TrayClick { id });
                    }
                });
            }
        }

        #[unsafe(method(onTrayButton:))]
        fn on_tray_button(&self, _sender: &AnyObject) {
            ACTION_PROXY.with(|p| {
                if let Some(ref proxy) = *p.borrow() {
                    let _ = proxy.send_event(HostEvent::TrayClick { id: "tray".into() });
                }
            });
        }
    }
);

fn ensure_action_target(
    mtm: MainThreadMarker,
    proxy: &EventLoopProxy<HostEvent>,
) -> Retained<PottoActionTarget> {
    ACTION_PROXY.with(|p| {
        *p.borrow_mut() = Some(proxy.clone());
    });
    ACTION_TARGET.with(|cell| {
        if let Some(ref existing) = *cell.borrow() {
            return existing.clone();
        }
        let target: Retained<PottoActionTarget> =
            unsafe { msg_send![PottoActionTarget::alloc(mtm), init] };
        *cell.borrow_mut() = Some(target.clone());
        target
    })
}

/// Installs a standard macOS menu bar (App / Edit / Window) so standalone `.app` bundles
/// and visible dev windows support native Cmd+C/V/X/A/Z/Shift+Z/M/W/H/Q responders inside WKWebView.
pub fn install_default_menu(app_name: &str) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let app = NSApplication::sharedApplication(mtm);
    let main_menu = NSMenu::new(mtm);

    append_default_app_menu(mtm, &main_menu, app_name);
    append_default_edit_menu(mtm, &main_menu);
    append_default_window_menu(mtm, &main_menu);

    app.setMainMenu(Some(&main_menu));
}

/// Installs a declarative custom macOS application menu bar while preserving the standard
/// App menu (Hide/Quit) and supporting native Edit/Window responder roles alongside custom item IDs.
pub fn set_custom_menu(app_name: &str, menus: &[Value], proxy: &EventLoopProxy<HostEvent>) -> bool {
    let Some(mtm) = MainThreadMarker::new() else {
        return false;
    };
    let target = ensure_action_target(mtm, proxy);
    let app = NSApplication::sharedApplication(mtm);
    let main_menu = NSMenu::new(mtm);

    append_default_app_menu(mtm, &main_menu, app_name);

    let mut tag_map: HashMap<isize, String> = HashMap::new();
    let mut next_tag: isize = 1000;
    let mut has_edit = false;
    for m in menus {
        let title = m.get("title").and_then(Value::as_str).unwrap_or("Menu");
        if title.eq_ignore_ascii_case("edit") {
            has_edit = true;
        }
        let top_item = NSMenuItem::new(mtm);
        let sub = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str(title));
        if let Some(items) = m.get("items").and_then(Value::as_array) {
            populate_menu_items(
                mtm,
                &sub,
                items,
                &target,
                sel!(onMenuItem:),
                &mut tag_map,
                &mut next_tag,
            );
        }
        top_item.setSubmenu(Some(&sub));
        main_menu.addItem(&top_item);
    }
    if !has_edit {
        append_default_edit_menu(mtm, &main_menu);
    }

    MENU_TAG_IDS.with(|cell| {
        *cell.borrow_mut() = tag_map;
    });
    app.setMainMenu(Some(&main_menu));
    true
}

/// Creates or updates the macOS menu-bar status item (system tray) with optional title,
/// PNG icon bytes, tooltip, and dropdown menu items.
pub fn set_tray(
    title: Option<&str>,
    tooltip: Option<&str>,
    icon_bytes: Option<&[u8]>,
    items: Option<&[Value]>,
    proxy: &EventLoopProxy<HostEvent>,
) -> bool {
    let Some(mtm) = MainThreadMarker::new() else {
        return false;
    };
    let target = ensure_action_target(mtm, proxy);
    let status_item = STATUS_ITEM.with(|cell| {
        if let Some(ref existing) = *cell.borrow() {
            return existing.clone();
        }
        let bar = NSStatusBar::systemStatusBar();
        let item = bar.statusItemWithLength(-1.0); // NSVariableStatusItemLength
        *cell.borrow_mut() = Some(item.clone());
        item
    });

    if let Some(btn) = status_item.button(mtm) {
        if let Some(t) = title {
            btn.setTitle(&NSString::from_str(t));
        } else if icon_bytes.is_some() {
            btn.setTitle(&NSString::from_str(""));
        }
        if let Some(tip) = tooltip {
            btn.setToolTip(Some(&NSString::from_str(tip)));
        }
        if let Some(bytes) = icon_bytes {
            let ns_data = NSData::with_bytes(bytes);
            if let Some(img) = NSImage::initWithData(NSImage::alloc(), &ns_data) {
                img.setSize(NSSize::new(18.0, 18.0));
                img.setTemplate(false);
                btn.setImage(Some(&img));
            }
        }
        if items.is_none() || items.map(|s| s.is_empty()).unwrap_or(true) {
            status_item.setMenu(None);
            unsafe {
                let target_obj: &AnyObject = &target;
                btn.setTarget(Some(target_obj));
                btn.setAction(Some(sel!(onTrayButton:)));
            }
        }
    }

    if let Some(menu_items) = items {
        if !menu_items.is_empty() {
            let tray_menu = NSMenu::new(mtm);
            let mut tag_map: HashMap<isize, String> = HashMap::new();
            let mut next_tag: isize = 5000;
            populate_menu_items(
                mtm,
                &tray_menu,
                menu_items,
                &target,
                sel!(onTrayMenuItem:),
                &mut tag_map,
                &mut next_tag,
            );
            TRAY_TAG_IDS.with(|cell| {
                *cell.borrow_mut() = tag_map;
            });
            status_item.setMenu(Some(&tray_menu));
        }
    }
    true
}

pub fn remove_tray() -> bool {
    STATUS_ITEM.with(|cell| {
        if let Some(item) = cell.borrow_mut().take() {
            let bar = NSStatusBar::systemStatusBar();
            bar.removeStatusItem(&item);
            TRAY_TAG_IDS.with(|m| m.borrow_mut().clear());
            return true;
        }
        false
    })
}

fn populate_menu_items(
    mtm: MainThreadMarker,
    menu: &NSMenu,
    items: &[Value],
    target: &PottoActionTarget,
    action_sel: objc2::runtime::Sel,
    tag_map: &mut HashMap<isize, String>,
    next_tag: &mut isize,
) {
    for raw in items {
        let is_sep = raw
            .get("separator")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || raw.get("type").and_then(Value::as_str) == Some("separator");
        if is_sep {
            menu.addItem(&NSMenuItem::separatorItem(mtm));
            continue;
        }
        let label = raw
            .get("label")
            .or_else(|| raw.get("title"))
            .and_then(Value::as_str)
            .unwrap_or("Item");
        let accel = raw.get("accelerator").and_then(Value::as_str).unwrap_or("");
        let (key_equiv, mods) = parse_macos_accelerator(accel);

        // Built-in macOS responder roles (undo/redo/cut/copy/paste/selectAll/minimize/close/quit)
        if let Some(role) = raw.get("role").and_then(Value::as_str) {
            if let Some((sel_role, def_key, def_mod)) = macos_role_selector(role) {
                let k = if key_equiv.is_empty() {
                    def_key
                } else {
                    key_equiv.as_str()
                };
                let m = if key_equiv.is_empty() { def_mod } else { mods };
                add_item(mtm, menu, label, sel_role, k, m);
                continue;
            }
        }

        // Nested submenu
        if let Some(children) = raw.get("items").and_then(Value::as_array) {
            let parent = unsafe {
                NSMenuItem::initWithTitle_action_keyEquivalent(
                    NSMenuItem::alloc(mtm),
                    &NSString::from_str(label),
                    None,
                    &NSString::from_str(""),
                )
            };
            let sub = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str(label));
            populate_menu_items(mtm, &sub, children, target, action_sel, tag_map, next_tag);
            parent.setSubmenu(Some(&sub));
            menu.addItem(&parent);
            continue;
        }

        let id = raw
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or(label)
            .to_string();
        let enabled = raw.get("enabled").and_then(Value::as_bool).unwrap_or(true);
        let checked = raw.get("checked").and_then(Value::as_bool).unwrap_or(false);

        let tag = *next_tag;
        *next_tag += 1;
        tag_map.insert(tag, id);

        let item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &NSString::from_str(label),
                Some(action_sel),
                &NSString::from_str(&key_equiv),
            )
        };
        if !key_equiv.is_empty() {
            item.setKeyEquivalentModifierMask(mods);
        }
        item.setTag(tag);
        item.setEnabled(enabled);
        let state_val: isize = if checked { 1 } else { 0 };
        unsafe {
            let _: () = msg_send![&*item, setState: state_val];
            let target_obj: &AnyObject = target;
            item.setTarget(Some(target_obj));
        }
        menu.addItem(&item);
    }
}

fn macos_role_selector(
    role: &str,
) -> Option<(objc2::runtime::Sel, &'static str, NSEventModifierFlags)> {
    match role.to_ascii_lowercase().as_str() {
        "undo" => Some((sel!(undo:), "z", NSEventModifierFlags::Command)),
        "redo" => Some((
            sel!(redo:),
            "z",
            NSEventModifierFlags::Command | NSEventModifierFlags::Shift,
        )),
        "cut" => Some((sel!(cut:), "x", NSEventModifierFlags::Command)),
        "copy" => Some((sel!(copy:), "c", NSEventModifierFlags::Command)),
        "paste" => Some((sel!(paste:), "v", NSEventModifierFlags::Command)),
        "selectall" | "select_all" => Some((sel!(selectAll:), "a", NSEventModifierFlags::Command)),
        "minimize" => Some((
            sel!(performMiniaturize:),
            "m",
            NSEventModifierFlags::Command,
        )),
        "close" => Some((sel!(performClose:), "w", NSEventModifierFlags::Command)),
        "quit" => Some((sel!(terminate:), "q", NSEventModifierFlags::Command)),
        "hide" => Some((sel!(hide:), "h", NSEventModifierFlags::Command)),
        _ => None,
    }
}

fn parse_macos_accelerator(accel: &str) -> (String, NSEventModifierFlags) {
    let mut mods = NSEventModifierFlags::empty();
    let mut key = String::new();
    for raw_part in accel.split('+') {
        let part = raw_part.trim();
        if part.is_empty() {
            continue;
        }
        match part.to_ascii_lowercase().as_str() {
            "cmd" | "command" | "meta" | "super" | "cmdorctrl" | "commandorcontrol" => {
                mods |= NSEventModifierFlags::Command;
            }
            "ctrl" | "control" => mods |= NSEventModifierFlags::Control,
            "alt" | "option" | "opt" => mods |= NSEventModifierFlags::Option,
            "shift" => mods |= NSEventModifierFlags::Shift,
            other => {
                key = if other.len() == 1 {
                    other.to_string()
                } else {
                    match other {
                        "comma" => ",".into(),
                        "period" => ".".into(),
                        "space" => " ".into(),
                        "enter" | "return" => "\r".into(),
                        "escape" | "esc" => "\u{001b}".into(),
                        _ => other.to_string(),
                    }
                };
            }
        }
    }
    (key, mods)
}

fn append_default_app_menu(mtm: MainThreadMarker, main_menu: &NSMenu, app_name: &str) {
    let app_menu_item = NSMenuItem::new(mtm);
    let app_menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str(app_name));
    add_item(
        mtm,
        &app_menu,
        &format!("Hide {app_name}"),
        sel!(hide:),
        "h",
        NSEventModifierFlags::Command,
    );
    add_item(
        mtm,
        &app_menu,
        "Hide Others",
        sel!(hideOtherApplications:),
        "h",
        NSEventModifierFlags::Command | NSEventModifierFlags::Option,
    );
    add_item(
        mtm,
        &app_menu,
        "Show All",
        sel!(unhideAllApplications:),
        "",
        NSEventModifierFlags::empty(),
    );
    app_menu.addItem(&NSMenuItem::separatorItem(mtm));
    add_item(
        mtm,
        &app_menu,
        &format!("Quit {app_name}"),
        sel!(terminate:),
        "q",
        NSEventModifierFlags::Command,
    );
    app_menu_item.setSubmenu(Some(&app_menu));
    main_menu.addItem(&app_menu_item);
}

fn append_default_edit_menu(mtm: MainThreadMarker, main_menu: &NSMenu) {
    let edit_menu_item = NSMenuItem::new(mtm);
    let edit_menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str("Edit"));
    add_item(
        mtm,
        &edit_menu,
        "Undo",
        sel!(undo:),
        "z",
        NSEventModifierFlags::Command,
    );
    add_item(
        mtm,
        &edit_menu,
        "Redo",
        sel!(redo:),
        "z",
        NSEventModifierFlags::Command | NSEventModifierFlags::Shift,
    );
    edit_menu.addItem(&NSMenuItem::separatorItem(mtm));
    add_item(
        mtm,
        &edit_menu,
        "Cut",
        sel!(cut:),
        "x",
        NSEventModifierFlags::Command,
    );
    add_item(
        mtm,
        &edit_menu,
        "Copy",
        sel!(copy:),
        "c",
        NSEventModifierFlags::Command,
    );
    add_item(
        mtm,
        &edit_menu,
        "Paste",
        sel!(paste:),
        "v",
        NSEventModifierFlags::Command,
    );
    add_item(
        mtm,
        &edit_menu,
        "Select All",
        sel!(selectAll:),
        "a",
        NSEventModifierFlags::Command,
    );
    edit_menu_item.setSubmenu(Some(&edit_menu));
    main_menu.addItem(&edit_menu_item);
}

fn append_default_window_menu(mtm: MainThreadMarker, main_menu: &NSMenu) {
    let win_menu_item = NSMenuItem::new(mtm);
    let win_menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str("Window"));
    add_item(
        mtm,
        &win_menu,
        "Minimize",
        sel!(performMiniaturize:),
        "m",
        NSEventModifierFlags::Command,
    );
    add_item(
        mtm,
        &win_menu,
        "Zoom",
        sel!(performZoom:),
        "",
        NSEventModifierFlags::empty(),
    );
    win_menu.addItem(&NSMenuItem::separatorItem(mtm));
    add_item(
        mtm,
        &win_menu,
        "Toggle Full Screen",
        sel!(toggleFullScreen:),
        "f",
        NSEventModifierFlags::Command | NSEventModifierFlags::Control,
    );
    win_menu.addItem(&NSMenuItem::separatorItem(mtm));
    add_item(
        mtm,
        &win_menu,
        "Close Window",
        sel!(performClose:),
        "w",
        NSEventModifierFlags::Command,
    );
    win_menu_item.setSubmenu(Some(&win_menu));
    main_menu.addItem(&win_menu_item);
}

fn add_item(
    mtm: MainThreadMarker,
    menu: &NSMenu,
    title: &str,
    action: objc2::runtime::Sel,
    key_equiv: &str,
    modifiers: NSEventModifierFlags,
) {
    let ns_title = NSString::from_str(title);
    let ns_key = NSString::from_str(key_equiv);
    let item = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            NSMenuItem::alloc(mtm),
            &ns_title,
            Some(action),
            &ns_key,
        )
    };
    if !key_equiv.is_empty() {
        item.setKeyEquivalentModifierMask(modifiers);
    }
    menu.addItem(&item);
}

/// Paints the native `NSWindow` backdrop immediately so dark-themed apps never flash white
/// on the first compositor frame before HTML/CSS paints.
pub fn apply_window_background(webview: &WebView, (r, g, b, a): (u8, u8, u8, u8)) {
    let color = NSColor::colorWithSRGBRed_green_blue_alpha(
        f64::from(r) / 255.0,
        f64::from(g) / 255.0,
        f64::from(b) / 255.0,
        f64::from(a) / 255.0,
    );
    webview.ns_window().setBackgroundColor(Some(&color));
}
