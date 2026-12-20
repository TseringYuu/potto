use objc2::sel;
use objc2::{MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{NSApplication, NSColor, NSEventModifierFlags, NSMenu, NSMenuItem};
use objc2_foundation::NSString;
use wry::{WebView, WebViewExtMacOS};

/// Installs a standard macOS menu bar (App / Edit / Window) so standalone `.app` bundles
/// and visible dev windows support native Cmd+C/V/X/A/Z/Shift+Z/M/W/H/Q responders inside WKWebView.
pub fn install_default_menu(app_name: &str) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let app = NSApplication::sharedApplication(mtm);
    let main_menu = NSMenu::new(mtm);

    // 1. Application menu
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

    // 2. Edit menu (essential for native WKWebView Cmd+C/V/X/A/Z text editing)
    let edit_menu_item = NSMenuItem::new(mtm);
    let edit_menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str("Edit"));
    add_item(mtm, &edit_menu, "Undo", sel!(undo:), "z", NSEventModifierFlags::Command);
    add_item(
        mtm,
        &edit_menu,
        "Redo",
        sel!(redo:),
        "z",
        NSEventModifierFlags::Command | NSEventModifierFlags::Shift,
    );
    edit_menu.addItem(&NSMenuItem::separatorItem(mtm));
    add_item(mtm, &edit_menu, "Cut", sel!(cut:), "x", NSEventModifierFlags::Command);
    add_item(mtm, &edit_menu, "Copy", sel!(copy:), "c", NSEventModifierFlags::Command);
    add_item(mtm, &edit_menu, "Paste", sel!(paste:), "v", NSEventModifierFlags::Command);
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

    // 3. Window menu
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

    app.setMainMenu(Some(&main_menu));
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
