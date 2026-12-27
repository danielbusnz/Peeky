//! macOS menu bar icon. Shows the Peeky icon in the top-right menu bar with
//! "Account and Billing" and "Quit Peeky" options. Native NSStatusBar
//! integration via tray-icon.

#[cfg(target_os = "macos")]
use tray_icon::{
    Icon, TrayIcon, TrayIconBuilder,
    menu::{Menu, MenuEvent, MenuItem},
};

#[cfg(target_os = "macos")]
static QUIT_ID: std::sync::OnceLock<tray_icon::menu::MenuId> = std::sync::OnceLock::new();

#[cfg(target_os = "macos")]
static ACCOUNT_ID: std::sync::OnceLock<tray_icon::menu::MenuId> = std::sync::OnceLock::new();

#[cfg(target_os = "macos")]
const ICON_PNG: &[u8] = include_bytes!("../assets/icon-menubar.png");

/// Initialize the menu bar icon. Call once from main thread before event loop.
#[cfg(target_os = "macos")]
pub fn init() -> TrayIcon {
    let account_item = MenuItem::new("Account and Billing…", true, None);
    let _ = ACCOUNT_ID.set(account_item.id().clone());
    let quit_item = MenuItem::new("Quit Peeky", true, None);
    let _ = QUIT_ID.set(quit_item.id().clone());

    let menu = Menu::new();
    menu.append(&account_item).expect("menu append");
    menu.append(&quit_item).expect("menu append");

    // Load the icon from embedded PNG
    let icon = load_icon();

    TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_icon(icon)
        .with_tooltip("Peeky")
        .build()
        .expect("tray icon build")
}

#[cfg(target_os = "macos")]
fn load_icon() -> Icon {
    let img = image::load_from_memory(ICON_PNG).expect("load icon png");
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    Icon::from_rgba(rgba.into_raw(), w, h).expect("icon from rgba")
}

/// Poll for menu events. Call from event loop. Opens the account window itself;
/// returns true if quit was clicked.
#[cfg(target_os = "macos")]
pub fn poll() -> bool {
    let Ok(event) = MenuEvent::receiver().try_recv() else {
        return false;
    };
    if ACCOUNT_ID.get() == Some(&event.id) {
        crate::upgrade::open_account_window();
    }
    QUIT_ID.get() == Some(&event.id)
}

// No-op stubs for non-macOS platforms
#[cfg(not(target_os = "macos"))]
pub struct TrayStub;

#[cfg(not(target_os = "macos"))]
pub fn init() -> TrayStub {
    TrayStub
}

#[cfg(not(target_os = "macos"))]
pub fn poll() -> bool {
    false
}
