#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
//! Lumiere Sync, the desktop app.

/// A line for the log at debug level. Nothing in the workspace collects the
/// log yet, so with `LSYNC_LOG` set the line is also written to standard error.
macro_rules! debug_log {
    ($($arg:tt)*) => {{
        tracing::debug!($($arg)*);
        if std::env::var_os("LSYNC_LOG").is_some() {
            eprintln!("debug: {}", format_args!($($arg)*));
        }
    }};
}
pub(crate) use debug_log;

#[cfg(test)]
mod a11y_tests;
mod about;
mod awake;
mod bridge;
#[cfg(test)]
mod connect_tests;
mod dialogs;
mod downloads;
mod extension;
mod files;
mod format;
#[cfg(feature = "frame-log")]
mod frames;
#[cfg(test)]
mod free_tests;
mod inspect;
mod keys;
#[cfg(test)]
mod live_tests;
mod log;
mod logpage;
mod osnotify;
#[cfg(test)]
mod places_tests;
mod queue;
mod remotes;
mod settings;
mod shell;
mod sync;
#[cfg(test)]
mod sync_tests;
#[cfg(test)]
mod system_tests;
mod theme;
#[cfg(test)]
mod tools_tests;
mod tray;
mod ui;
#[cfg(test)]
mod ui_tests;
mod updates;

use bridge::{AppState, Channels, Core, Started};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{ActiveTheme as _, StyledExt as _, TitleBar, h_flex, v_flex};
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Bounds, Context, Entity, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, SharedString, Styled as _, Task, TaskExt as _, Window, WindowBounds, WindowOptions,
    div, px, size,
};

/// Everything on every page must fit this size.
pub(crate) const SMALLEST_WINDOW: gpui_kit::Size<gpui_kit::Pixels> =
    gpui_kit::Size { width: gpui_kit::px(820.), height: gpui_kit::px(520.) };
use ls_config::Paths;
use shell::Shell;
use std::time::Duration;

const USAGE: &str = "Usage: lumiere-sync [--background]

  --background   Start without bringing the window forward (it opens minimized).
                 Used when a browser hands over a download.
  --version      Print the version.
  --help         Print this text.";

/// What the command line asks for.
#[derive(Debug, PartialEq, Eq)]
pub enum Launch {
    Run { background: bool },
    Help,
    Version,
}

pub fn parse_args(args: impl IntoIterator<Item = String>) -> Result<Launch, String> {
    let mut background = false;
    for a in args {
        match a.as_str() {
            "--background" => background = true,
            "--help" | "-h" => return Ok(Launch::Help),
            "--version" | "-V" => return Ok(Launch::Version),
            other => return Err(format!("“{other}” is not an option this program knows.\n\n{USAGE}")),
        }
    }
    Ok(Launch::Run { background })
}

/// What the window says when a command-line program owns the queue.
pub fn busy_text(pid: u32) -> String {
    let who = if pid == 0 { "lsync".to_string() } else { format!("lsync, process {pid}") };
    format!(
        "Lumiere Sync is busy in another program ({who}), which is using the transfer queue right now. Wait for it to finish, then start the app again. Nothing is wrong with your files or settings."
    )
}

/// Shown instead of the main window while another program owns the queue.
pub struct BusyWindow {
    text: SharedString,
}

impl Render for BusyWindow {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        v_flex()
            .id("busy-window")
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(TitleBar::new().child(div().text_sm().child("Lumiere Sync")))
            .child(
                v_flex()
                    .flex_1()
                    .p_6()
                    .gap_4()
                    .child(div().text_lg().font_semibold().child("Lumiere Sync cannot open right now"))
                    .child(ui::text("busy-message", self.text.clone()).text_sm())
                    .child(h_flex().child(
                        Button::new("busy-quit").primary().label("Quit").on_click(|_, _, cx: &mut App| cx.quit()),
                    )),
            )
    }
}

/// The name the desktop knows this app by: the name of its `.desktop` file,
/// and the `WM_CLASS` (X11) or app id (Wayland) of its windows.
pub(crate) const APP_ID: &str = "app.lumiere_sync.LumiereSync";

/// Tell the desktop which app a window belongs to, so that the taskbar shows
/// its icon and groups its windows.
///
/// On X11 the icon itself is also attached to the window: an AppImage that was
/// not installed has no `.desktop` file for the taskbar to find the icon in.
fn identify_window(options: &mut WindowOptions) {
    options.app_id = Some(APP_ID.into());
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        const ICON_PNG: &[u8] = include_bytes!("../../../resources/icons/png/icon-128.png");
        match image::load_from_memory_with_format(ICON_PNG, image::ImageFormat::Png) {
            Ok(icon) => options.icon = Some(std::sync::Arc::new(icon.into_rgba8())),
            Err(e) => tracing::warn!("the window icon could not be read: {e}"),
        }
    }
}

pub fn open_busy_window(text: String, cx: &mut App) -> Task<gpui_kit::Result<(AnyWindowHandle, Entity<BusyWindow>)>> {
    let mut options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(None, size(px(560.), px(280.)), cx))),
        ..TitleBar::window_options()
    };
    if let Some(titlebar) = options.titlebar.as_mut() {
        titlebar.title = Some("Lumiere Sync".into());
    }
    identify_window(&mut options);
    gpui_kit::open_window(options, cx, move |window, cx| {
        window.set_window_title("Lumiere Sync");
        cx.new(|_| BusyWindow { text: text.into() })
    })
}

/// Open the main window. `Core` must be installed as a global first.
///
/// `system`: start the tray icon, system notifications, sleep prevention and
/// the update check (`Some(background)`: hidden or minimized at first when
/// true). Tests pass `None` and nothing outside the window is touched.
pub fn open_main_window(
    channels: Channels,
    system: Option<bool>,
    cx: &mut App,
) -> Task<gpui_kit::Result<(AnyWindowHandle, Entity<Shell>)>> {
    AppState::install(cx);
    let mut options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(None, size(px(1240.), px(800.)), cx))),
        window_min_size: Some(SMALLEST_WINDOW),
        ..TitleBar::window_options()
    };
    if let Some(titlebar) = options.titlebar.as_mut() {
        titlebar.title = Some("Lumiere Sync".into());
    }
    identify_window(&mut options);
    gpui_kit::open_window(options, cx, move |window, cx| {
        window.set_window_title("Lumiere Sync");
        let shell = cx.new(|cx| Shell::new(channels, window, cx));
        if let Some(background) = system {
            shell.update(cx, |shell, cx| shell.start_system(background, window, cx));
        }
        #[cfg(feature = "frame-log")]
        frames::start(&shell, window);
        shell
    })
}

fn main() {
    let background = match parse_args(std::env::args().skip(1)) {
        Ok(Launch::Run { background }) => background,
        Ok(Launch::Help) => {
            println!("{USAGE}");
            return;
        }
        Ok(Launch::Version) => {
            println!("lumiere-sync {}", env!("CARGO_PKG_VERSION"));
            return;
        }
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(2);
        }
    };
    // UI-16: what the transfer code reports is kept for this session, secrets removed.
    log::collect_tracing();
    let (core, channels) = match Core::start(Paths::discover(), !background) {
        Ok(Started::Owner(core, channels)) => (*core, channels),
        // UI-17: the running window was asked to come forward.
        Ok(Started::AlreadyRunning { gui: true, .. }) => return,
        Ok(Started::AlreadyRunning { gui: false, pid }) => {
            // Say it in a window: someone who started the app by clicking sees no console.
            let text = busy_text(pid);
            eprintln!("{text}");
            gpui_kit::application().with_assets(gpui_kit::assets::Assets).run(move |cx| {
                gpui_kit::init(cx);
                cx.on_window_closed(|cx, _| {
                    if cx.windows().is_empty() {
                        cx.quit();
                    }
                })
                .detach();
                open_busy_window(text, cx).detach_and_log_err(cx);
            });
            std::process::exit(1);
        }
        Err(e) => {
            eprintln!("Lumiere Sync could not start: {e}");
            std::process::exit(1);
        }
    };
    let at_exit = core.clone();
    gpui_kit::application().with_assets(gpui_kit::assets::Assets).run(move |cx| {
        gpui_kit::init(cx);
        files::init(cx);
        cx.set_global(core);
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        cx.on_app_quit(|cx| {
            // Transfers stop here and continue on the next start.
            let stopping = Core::get(cx).shutdown();
            async move {
                let _ = stopping.await;
            }
        })
        .detach();
        open_main_window(channels, Some(background), cx).detach_and_log_err(cx);
    });
    // Reached where the platform returns from `run`: give running transfers a moment to stop cleanly.
    let rt = at_exit.rt.clone();
    rt.block_on(async {
        let _ = tokio::time::timeout(Duration::from_secs(5), at_exit.shutdown()).await;
    });
    // A comparison still reading a slow folder must not keep the process alive.
    std::process::exit(0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_line() {
        let parse = |a: &[&str]| parse_args(a.iter().map(|s| s.to_string()));
        assert_eq!(parse(&[]), Ok(Launch::Run { background: false }));
        assert_eq!(parse(&["--background"]), Ok(Launch::Run { background: true }));
        assert_eq!(parse(&["--version"]), Ok(Launch::Version));
        assert_eq!(parse(&["-h"]), Ok(Launch::Help));
        assert!(parse(&["--nope"]).unwrap_err().contains("--nope"));
        assert!(busy_text(4242).contains("(lsync, process 4242)"));
        assert!(busy_text(0).contains("(lsync)"));
    }
}
