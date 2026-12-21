//! The tray icon (UI-18): open the window, pause or resume everything, quit.
//!
//! The icon exists on Windows and macOS. On Linux the tray library needs a
//! GTK main loop, which this app does not run, so there is no icon there and
//! the window is minimized where it would otherwise hide.

use crate::format::human_rate;
use gpui_kit::{App, Window};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    Open,
    PauseAll,
    ResumeAll,
    Quit,
}

#[cfg(any(windows, target_os = "macos", test))]
const MENU: [(&str, &str, TrayAction); 4] = [
    ("open", "Open Lumiere Sync", TrayAction::Open),
    ("pause-all", "Pause all", TrayAction::PauseAll),
    ("resume-all", "Resume all", TrayAction::ResumeAll),
    ("quit", "Quit", TrayAction::Quit),
];

/// What a menu entry does, by its id.
#[cfg(any(windows, target_os = "macos", test))]
pub fn action_for(menu_id: &str) -> Option<TrayAction> {
    MENU.iter().find(|(id, ..)| *id == menu_id).map(|(.., action)| *action)
}

/// The text shown when the pointer rests on the icon.
pub fn tooltip(active: usize, waiting: usize, rate: f64) -> String {
    let what = match (active, waiting) {
        (0, 0) => return "Lumiere Sync: no transfers running".into(),
        (0, w) => return format!("Lumiere Sync: no transfers running, {w} waiting"),
        (1, _) => "1 transfer running".to_string(),
        (a, _) => format!("{a} transfers running"),
    };
    format!("Lumiere Sync: {what}, {}", human_rate(rate))
}

/// Does closing the window hide it (and keep the app running) instead of quitting?
pub fn close_hides(close_to_tray: bool, tray_present: bool) -> bool {
    close_to_tray && tray_present
}

#[cfg(any(windows, target_os = "macos"))]
mod imp {
    use super::{MENU, TrayAction, action_for};
    use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
    use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

    const ICON_PNG: &[u8] = include_bytes!("../../../resources/icons/png/icon-32.png");

    /// The embedded icon as RGBA pixels: `(pixels, width, height)`.
    pub fn icon_rgba() -> Result<(Vec<u8>, u32, u32), String> {
        let mut decoder = png::Decoder::new(std::io::Cursor::new(ICON_PNG));
        decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
        let mut reader = decoder.read_info().map_err(|e| e.to_string())?;
        let size = reader.output_buffer_size().ok_or("the icon is too large")?;
        let mut pixels = vec![0; size];
        let info = reader.next_frame(&mut pixels).map_err(|e| e.to_string())?;
        let count = (info.width * info.height) as usize;
        let rgba = match info.color_type {
            png::ColorType::Rgba => pixels[..count * 4].to_vec(),
            png::ColorType::Rgb => pixels[..count * 3].chunks(3).flat_map(|p| [p[0], p[1], p[2], 255]).collect(),
            png::ColorType::GrayscaleAlpha => {
                pixels[..count * 2].chunks(2).flat_map(|p| [p[0], p[0], p[0], p[1]]).collect()
            }
            png::ColorType::Grayscale => pixels[..count].iter().flat_map(|g| [*g, *g, *g, 255]).collect(),
            other => return Err(format!("the icon has an unexpected colour type ({other:?})")),
        };
        Ok((rgba, info.width, info.height))
    }

    pub struct Tray {
        icon: TrayIcon,
        tooltip: String,
        // The menu entries live as long as the icon.
        _items: Vec<MenuItem>,
    }

    impl Tray {
        /// Must be called on the main thread, once the app's event loop exists.
        pub fn new(tooltip: &str) -> Result<Self, String> {
            let (rgba, width, height) = icon_rgba()?;
            let icon = Icon::from_rgba(rgba, width, height).map_err(|e| e.to_string())?;
            let menu = Menu::new();
            let mut items = vec![];
            for (id, label, action) in MENU {
                if action == TrayAction::Quit || action == TrayAction::PauseAll {
                    menu.append(&PredefinedMenuItem::separator()).map_err(|e| e.to_string())?;
                }
                let item = MenuItem::with_id(id, label, true, None);
                menu.append(&item).map_err(|e| e.to_string())?;
                items.push(item);
            }
            let icon = TrayIconBuilder::new()
                .with_icon(icon)
                .with_tooltip(tooltip)
                .with_menu(Box::new(menu))
                // A left click opens the window; the menu is on the right button.
                .with_menu_on_left_click(false)
                .build()
                .map_err(|e| e.to_string())?;
            Ok(Self { icon, tooltip: tooltip.to_string(), _items: items })
        }

        pub fn set_tooltip(&mut self, text: &str) {
            if self.tooltip != text {
                self.tooltip = text.to_string();
                let _ = self.icon.set_tooltip(Some(text));
            }
        }

        /// What was clicked since the last call.
        pub fn poll(&self) -> Vec<TrayAction> {
            let mut out = vec![];
            while let Ok(event) = MenuEvent::receiver().try_recv() {
                out.extend(action_for(event.id.0.as_str()));
            }
            while let Ok(event) = TrayIconEvent::receiver().try_recv() {
                let opens = matches!(
                    event,
                    TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. }
                        | TrayIconEvent::DoubleClick { button: MouseButton::Left, .. }
                );
                if opens && !out.contains(&TrayAction::Open) {
                    out.push(TrayAction::Open);
                }
            }
            out
        }
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
mod imp {
    use super::TrayAction;

    /// There is no tray icon on this system in this build.
    pub struct Tray;

    impl Tray {
        pub fn new(_: &str) -> Result<Self, String> {
            Err("the tray icon is not available on this system in this build".into())
        }
        pub fn set_tooltip(&mut self, _: &str) {}
        pub fn poll(&self) -> Vec<TrayAction> {
            vec![]
        }
    }
}

pub use imp::Tray;

#[cfg(windows)]
fn hwnd(window: &Window) -> Option<windows_sys::Win32::Foundation::HWND> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    // `Window` has a method of the same name for its own kind of handle.
    match HasWindowHandle::window_handle(window).ok()?.as_raw() {
        RawWindowHandle::Win32(handle) => Some(handle.hwnd.get() as windows_sys::Win32::Foundation::HWND),
        _ => None,
    }
}

/// Take the window off the screen and the taskbar; the app keeps running.
pub fn hide_window(window: &mut Window, cx: &mut App) {
    #[cfg(windows)]
    {
        let _ = cx;
        match hwnd(window) {
            // SAFETY: the handle is this live window's own.
            Some(hwnd) => unsafe {
                windows_sys::Win32::UI::WindowsAndMessaging::ShowWindow(
                    hwnd,
                    windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE,
                );
            },
            None => window.minimize_window(),
        }
    }
    #[cfg(target_os = "macos")]
    {
        let _ = window;
        cx.hide();
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = cx;
        window.minimize_window();
    }
}

/// Bring the window back and to the front.
pub fn show_window(window: &mut Window, cx: &mut App) {
    #[cfg(windows)]
    if let Some(hwnd) = hwnd(window) {
        use windows_sys::Win32::UI::WindowsAndMessaging::{IsIconic, SW_RESTORE, SW_SHOW, ShowWindow};
        // SAFETY: the handle is this live window's own.
        unsafe {
            ShowWindow(hwnd, if IsIconic(hwnd) != 0 { SW_RESTORE } else { SW_SHOW });
        }
    }
    cx.activate(true);
    window.activate_window();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tooltip_wording() {
        assert_eq!(tooltip(0, 0, 0.0), "Lumiere Sync: no transfers running");
        assert_eq!(tooltip(0, 2, 0.0), "Lumiere Sync: no transfers running, 2 waiting");
        assert_eq!(tooltip(1, 0, 2048.0), "Lumiere Sync: 1 transfer running, 2.0 KiB/s");
        assert_eq!(tooltip(3, 4, 3.0 * 1024.0 * 1024.0), "Lumiere Sync: 3 transfers running, 3.0 MiB/s");
        // Windows cuts tooltips at 127 characters; ours stay far below.
        assert!(tooltip(999, 999, 1e12).len() < 100);
    }

    #[test]
    fn menu_entries_map_to_actions() {
        assert_eq!(action_for("open"), Some(TrayAction::Open));
        assert_eq!(action_for("pause-all"), Some(TrayAction::PauseAll));
        assert_eq!(action_for("resume-all"), Some(TrayAction::ResumeAll));
        assert_eq!(action_for("quit"), Some(TrayAction::Quit));
        assert_eq!(action_for("something else"), None);
        let labels: Vec<&str> = MENU.iter().map(|(_, label, _)| *label).collect();
        assert_eq!(labels, ["Open Lumiere Sync", "Pause all", "Resume all", "Quit"]);
    }

    #[test]
    fn closing_hides_only_with_the_setting_and_an_icon_to_come_back_from() {
        assert!(close_hides(true, true));
        assert!(!close_hides(true, false), "without an icon the window could never be opened again");
        assert!(!close_hides(false, true));
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn the_embedded_icon_decodes() {
        let (pixels, width, height) = imp::icon_rgba().unwrap();
        assert_eq!((width, height), (32, 32));
        assert_eq!(pixels.len(), 32 * 32 * 4);
        assert!(pixels.chunks(4).any(|p| p[3] != 0), "not fully transparent");
    }
}
