//! The app's use of the toolkit theme (UI-19 to UI-21).
//!
//! The toolkit defines the colour roles. This module checks the pairs of
//! roles the app really puts text on, repairs any pair below the WCAG AA
//! ratio, and builds the high-contrast variant.

use gpui_kit::component::{Theme, ThemeColor, ThemeMode};
use gpui_kit::{App, Hsla, Rgba};

/// WCAG AA for normal text.
pub const AA: f32 = 4.5;
/// What the high-contrast variant reaches (WCAG AAA).
pub const HIGH: f32 = 7.0;

fn channel(c: f32) -> f32 {
    if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
}

/// WCAG relative luminance of an opaque colour.
pub fn luminance(c: Rgba) -> f32 {
    0.2126 * channel(c.r) + 0.7152 * channel(c.g) + 0.0722 * channel(c.b)
}

/// `top` painted over the opaque colour `under`.
pub fn over(top: Hsla, under: Rgba) -> Rgba {
    let t = top.to_rgb();
    let a = t.a.clamp(0., 1.);
    Rgba { r: t.r * a + under.r * (1. - a), g: t.g * a + under.g * (1. - a), b: t.b * a + under.b * (1. - a), a: 1. }
}

/// WCAG contrast ratio of two opaque colours (1 to 21).
pub fn ratio(a: Rgba, b: Rgba) -> f32 {
    let (la, lb) = (luminance(a), luminance(b));
    let (hi, lo) = if la > lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

/// The contrast of text in `fg` on a surface `bg`, both painted over the window background `base`.
pub fn contrast(fg: Hsla, bg: Hsla, base: Hsla) -> f32 {
    let base = over(base, Rgba { r: 1., g: 1., b: 1., a: 1. });
    let surface = over(bg, base);
    ratio(over(fg, surface), surface)
}

/// A text role on a surface role.
pub struct Pair {
    /// What the pair is used for, for people.
    pub name: &'static str,
    /// The role that is changed when the pair fails.
    pub role: &'static str,
    pub fg: fn(&ThemeColor) -> Hsla,
    pub bg: fn(&ThemeColor) -> Hsla,
    set_fg: fn(&mut ThemeColor, Hsla),
}

macro_rules! pair {
    ($name:literal, $fg:ident on $bg:ident) => {
        Pair { name: $name, role: stringify!($fg), fg: |c| c.$fg, bg: |c| c.$bg, set_fg: |c, v| c.$fg = v }
    };
}

/// Every text-on-surface pair the app shows. Roles used as text on the plain
/// background come first, so a role that is also a surface is settled before
/// the text that sits on it. Disabled text is exempt (WCAG 1.4.3).
pub const PAIRS: &[Pair] = &[
    pair!("text", foreground on background),
    pair!("secondary text, hints and placeholders", muted_foreground on background),
    pair!("error text", danger on background),
    pair!("warning text", warning on background),
    pair!("success text", success on background),
    pair!("links", link on background),
    pair!("text on the selected file row", foreground on table_active),
    pair!("text on a selected list row", foreground on list_active),
    pair!("table headings", table_head_foreground on table_head),
    pair!("text on the main button", primary_foreground on primary),
    pair!("text on the main button (button role)", button_primary_foreground on button_primary),
    pair!("text on a delete button", danger_foreground on danger),
    pair!("text on a delete button (button role)", button_danger_foreground on button_danger),
    pair!("text on a warning tag", warning_foreground on warning),
    pair!("text on a success tag", success_foreground on success),
    pair!("text on an information tag", info_foreground on info),
    pair!("text on a plain button", secondary_foreground on secondary),
    pair!("text on a highlighted menu entry", accent_foreground on accent),
    pair!("text in menus and pop-ups", popover_foreground on popover),
    pair!("navigation text", sidebar_foreground on sidebar),
    pair!("the current navigation entry", sidebar_accent_foreground on sidebar_accent),
    pair!("title bar text", foreground on title_bar),
    pair!("status bar text", muted_foreground on status_bar),
    pair!("hints on the selected file row", muted_foreground on table_active),
    // Round 5: the selected job row (its progress line), also in the grouped Downloads list.
    pair!("hints on a selected list row", muted_foreground on list_active),
];

/// Move the lightness of `fg` until it reaches `target` against `bg`.
fn readable(fg: Hsla, bg: Hsla, base: Hsla, target: f32) -> Hsla {
    if contrast(fg, bg, base) >= target {
        return fg;
    }
    let try_towards = |end: f32| {
        let mut c = Hsla { a: 1., ..fg };
        for _ in 0..100 {
            if contrast(c, bg, base) >= target {
                return Some(c);
            }
            if (c.l - end).abs() < 0.005 {
                break;
            }
            c.l = if end > c.l { (c.l + 0.01).min(end) } else { (c.l - 0.01).max(end) };
        }
        (contrast(c, bg, base) >= target).then_some(c)
    };
    // Keep the hue where possible: go towards whichever end is nearer in lightness first.
    let surface_is_light = luminance(over(bg, over(base, Rgba { r: 1., g: 1., b: 1., a: 1. }))) > 0.18;
    let (first, second) = if surface_is_light { (0., 1.) } else { (1., 0.) };
    try_towards(first).or_else(|| try_towards(second)).unwrap_or(if surface_is_light {
        Hsla { h: 0., s: 0., l: 0., a: 1. }
    } else {
        Hsla { h: 0., s: 0., l: 1., a: 1. }
    })
}

/// Repair every pair below `target`. Returns the roles that were changed.
pub fn repair(colors: &mut ThemeColor, target: f32) -> Vec<&'static str> {
    let mut changed = vec![];
    // A later pair can move a role an earlier pair read as its surface; two rounds settle it.
    for _ in 0..2 {
        for pair in PAIRS {
            let (fg, bg, base) = ((pair.fg)(colors), (pair.bg)(colors), colors.background);
            let fixed = readable(fg, bg, base, target);
            if fixed != fg {
                (pair.set_fg)(colors, fixed);
                if !changed.contains(&pair.role) {
                    changed.push(pair.role);
                }
            }
        }
    }
    changed
}

/// The pairs still below `target`, with their ratios.
pub fn failures(colors: &ThemeColor, target: f32) -> Vec<(&'static str, f32)> {
    PAIRS
        .iter()
        .map(|p| (p.name, contrast((p.fg)(colors), (p.bg)(colors), colors.background)))
        .filter(|(_, r)| *r < target)
        .collect()
}

/// Turn a theme into its high-contrast variant: pure black and white for the
/// window, borders as strong as text, and every pair at 7:1 or better.
pub fn make_high_contrast(colors: &mut ThemeColor, dark: bool) {
    let black = Hsla { h: 0., s: 0., l: 0., a: 1. };
    let white = Hsla { h: 0., s: 0., l: 1., a: 1. };
    let (bg, fg) = if dark { (black, white) } else { (white, black) };
    colors.background = bg;
    colors.foreground = fg;
    colors.muted_foreground = fg;
    colors.popover = bg;
    colors.popover_foreground = fg;
    colors.sidebar = bg;
    colors.sidebar_foreground = fg;
    colors.title_bar = bg;
    colors.status_bar = bg;
    colors.table = bg;
    colors.table_head = bg;
    colors.table_head_foreground = fg;
    for border in [
        &mut colors.border,
        &mut colors.input,
        &mut colors.sidebar_border,
        &mut colors.title_bar_border,
        &mut colors.status_bar_border,
        &mut colors.table_row_border,
        &mut colors.table_active_border,
        &mut colors.list_active_border,
        &mut colors.ring,
    ] {
        *border = fg;
    }
    repair(colors, HIGH);
}

/// Load the toolkit theme for `mode`, then apply the app's corrections.
pub fn apply(mode: ThemeMode, high_contrast: bool, cx: &mut App) {
    Theme::change(mode, None, cx);
    Theme::update(cx, |theme| {
        if high_contrast {
            make_high_contrast(&mut theme.colors, mode.is_dark());
        } else {
            repair(&mut theme.colors, AA);
        }
        // Nothing should be left; if a future theme defeats the repair, the log says which text.
        let target = if high_contrast { HIGH } else { AA };
        for (name, ratio) in failures(&theme.colors, target) {
            let text = format!("{name} has a contrast of {ratio:.2}:1, below {target}:1");
            crate::log::record(crate::log::Level::Warning, "theme", None, &text);
        }
        // UI-17: the keyboard focus is always drawn.
        theme.focus_ring = true;
    });
}

// ---------------------------------------------------------------------------
// What the operating system says
// ---------------------------------------------------------------------------

/// Is the operating system's high-contrast mode on? `None`: this build cannot ask.
///
/// The toolkit does not report it on any system, so Windows is asked directly;
/// macOS and Linux are not asked.
pub fn os_high_contrast() -> Option<bool> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW};
        use windows_sys::Win32::UI::WindowsAndMessaging::{SPI_GETHIGHCONTRAST, SystemParametersInfoW};
        let size = std::mem::size_of::<HIGHCONTRASTW>() as u32;
        let mut info = HIGHCONTRASTW { cbSize: size, dwFlags: 0, lpszDefaultScheme: std::ptr::null_mut() };
        // SAFETY: `info` is a valid HIGHCONTRASTW of the size passed; the call only writes into it.
        let ok = unsafe { SystemParametersInfoW(SPI_GETHIGHCONTRAST, size, (&raw mut info).cast(), 0) };
        (ok != 0).then_some(info.dwFlags & HCF_HIGHCONTRASTON != 0)
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// What a Linux desktop says about light and dark (UI-20): the desktop portal
/// first (`color-scheme`: 1 dark, 2 light, 0 no preference), then the GTK
/// theme name. `None`: neither could be read, and Light is used.
#[cfg(any(target_os = "linux", test))]
pub fn linux_appearance(portal_reply: Option<&str>, gtk_theme: Option<&str>) -> Option<ThemeMode> {
    if let Some(reply) = portal_reply {
        // `gdbus` prints the value as `(<<uint32 1>>,)`.
        let digits: String = reply.rsplit("uint32").next().unwrap_or("").chars().filter(char::is_ascii_digit).collect();
        match digits.as_str() {
            "1" if reply.contains("uint32") => return Some(ThemeMode::Dark),
            "2" if reply.contains("uint32") => return Some(ThemeMode::Light),
            _ => {}
        }
    }
    let theme = gtk_theme?.trim().trim_matches('\'').trim().to_ascii_lowercase();
    if theme.is_empty() {
        return None;
    }
    Some(if theme.ends_with("-dark") || theme.ends_with(":dark") || theme.ends_with("_dark") {
        ThemeMode::Dark
    } else {
        ThemeMode::Light
    })
}

/// Ask the desktop (Linux only; elsewhere the toolkit's own answer is reliable).
/// `Some(None)`: asked, and nothing could be read.
pub fn system_appearance_override() -> Option<Option<ThemeMode>> {
    #[cfg(target_os = "linux")]
    {
        let run = |program: &str, args: &[&str]| {
            let out =
                std::process::Command::new(program).args(args).stdin(std::process::Stdio::null()).output().ok()?;
            out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
        };
        let portal = run(
            "gdbus",
            &[
                "call",
                "--session",
                "--timeout",
                "2",
                "--dest",
                "org.freedesktop.portal.Desktop",
                "--object-path",
                "/org/freedesktop/portal/desktop",
                "--method",
                "org.freedesktop.portal.Settings.Read",
                "org.freedesktop.appearance",
                "color-scheme",
            ],
        );
        let gtk = run("gsettings", &["get", "org.gnome.desktop.interface", "gtk-theme"]);
        Some(linux_appearance(portal.as_deref(), gtk.as_deref()))
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Where the app's own switch for high contrast was kept before the
/// configuration had the key `ui.high_contrast`.
pub fn old_high_contrast_file(paths: &ls_config::Paths) -> std::path::PathBuf {
    paths.config_dir.join("app-window.toml")
}

pub fn parse_high_contrast(text: &str) -> bool {
    text.lines().any(|line| {
        let mut parts = line.splitn(2, '=');
        parts.next().map(str::trim) == Some("high_contrast") && parts.next().map(str::trim) == Some("true")
    })
}

/// Carry the old switch over into the settings, once: the old file is removed
/// when the settings have been saved, and left alone when they could not be.
pub fn move_old_high_contrast(paths: &ls_config::Paths, settings: &mut ls_config::Settings) {
    let old = old_high_contrast_file(paths);
    let Ok(text) = std::fs::read_to_string(&old) else { return };
    if parse_high_contrast(&text) && !settings.ui.high_contrast {
        let mut next = settings.clone();
        next.ui.high_contrast = true;
        if next.save(paths).is_err() {
            return;
        }
        *settings = next;
    }
    let _ = std::fs::remove_file(old);
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::TestAppContext;

    fn rgb(hex: u32) -> Rgba {
        gpui_kit::rgb(hex)
    }

    #[test]
    fn the_ratio_matches_known_values() {
        assert!((ratio(rgb(0x000000), rgb(0xffffff)) - 21.0).abs() < 0.01);
        assert!((ratio(rgb(0xffffff), rgb(0xffffff)) - 1.0).abs() < 0.001);
        // #767676 on white is the well-known 4.54:1 boundary grey.
        assert!((ratio(rgb(0x767676), rgb(0xffffff)) - 4.54).abs() < 0.02);
        assert!((ratio(rgb(0x777777), rgb(0xffffff)) - 4.48).abs() < 0.02);
        // Order does not matter.
        assert_eq!(ratio(rgb(0x123456), rgb(0xfedcba)), ratio(rgb(0xfedcba), rgb(0x123456)));
    }

    #[test]
    fn translucent_colours_are_judged_as_painted() {
        let white: Hsla = rgb(0xffffff).into();
        let black: Hsla = rgb(0x000000).into();
        // Half-transparent black text on white is mid grey, far less than 21:1.
        let half = Hsla { a: 0.5, ..black };
        let r = contrast(half, white, white);
        assert!(r > 3.5 && r < 4.5, "{r}");
        // A translucent surface is painted over the window background first.
        let veil = Hsla { a: 0.1, ..black };
        assert!(contrast(black, veil, white) > 15.0);
    }

    #[test]
    fn a_failing_text_colour_is_moved_until_it_passes() {
        let white: Hsla = rgb(0xffffff).into();
        let yellow: Hsla = rgb(0xfacc15).into();
        assert!(contrast(yellow, white, white) < 2.0);
        let fixed = readable(yellow, white, white, AA);
        assert!(contrast(fixed, white, white) >= AA);
        assert!((fixed.h - yellow.h).abs() < 0.01, "the hue is kept");
        // What already passes is left alone.
        let black: Hsla = rgb(0x000000).into();
        assert_eq!(readable(black, white, white, AA), black);
    }

    #[gpui_kit::test]
    async fn every_text_pair_meets_aa_in_light_and_dark(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            for mode in [ThemeMode::Light, ThemeMode::Dark] {
                Theme::change(mode, None, cx);
                let before = failures(&cx.global::<Theme>().colors, AA);
                let mut colors = cx.global::<Theme>().colors;
                let changed = repair(&mut colors, AA);
                println!("{mode:?}: toolkit pairs below 4.5:1: {before:?}; roles changed by the app: {changed:?}");

                apply(mode, false, cx);
                let theme = cx.global::<Theme>();
                assert_eq!(failures(&theme.colors, AA), [], "{mode:?}");
                assert!(theme.focus_ring);
                assert_eq!(theme.mode, mode);

                apply(mode, true, cx);
                let theme = cx.global::<Theme>();
                assert_eq!(failures(&theme.colors, HIGH), [], "{mode:?} high contrast");
                let c = &theme.colors;
                assert!(contrast(c.foreground, c.background, c.background) > 20.9);
                assert!(contrast(c.border, c.background, c.background) > 20.9, "borders are as strong as text");

                // Leaving high contrast brings the ordinary theme back.
                apply(mode, false, cx);
                let c = &cx.global::<Theme>().colors;
                assert!(contrast(c.border, c.background, c.background) < 20.0);
            }
        });
    }

    #[test]
    fn linux_falls_back_from_the_portal_to_the_gtk_theme_to_nothing() {
        assert_eq!(linux_appearance(Some("(<<uint32 1>>,)"), None), Some(ThemeMode::Dark));
        assert_eq!(linux_appearance(Some("(<<uint32 2>>,)"), Some("'Adwaita-dark'")), Some(ThemeMode::Light));
        // No preference: the GTK theme decides.
        assert_eq!(linux_appearance(Some("(<<uint32 0>>,)"), Some("'Adwaita-dark'")), Some(ThemeMode::Dark));
        assert_eq!(linux_appearance(Some("(<<uint32 0>>,)"), Some("'Adwaita'\n")), Some(ThemeMode::Light));
        assert_eq!(linux_appearance(None, Some("Yaru:dark")), Some(ThemeMode::Dark));
        assert_eq!(linux_appearance(Some("Error: no such interface"), Some("''")), None);
        assert_eq!(linux_appearance(Some("garbage 1"), None), None);
        assert_eq!(linux_appearance(None, None), None);
    }

    #[test]
    fn the_old_high_contrast_file_is_moved_into_the_settings_once() {
        assert!(parse_high_contrast("# note\nhigh_contrast = true\n"));
        assert!(!parse_high_contrast("high_contrast = false\n"));
        assert!(!parse_high_contrast("other = true\n"));
        assert!(!parse_high_contrast(""));
        let dir = tempfile::tempdir().unwrap();
        let paths = ls_config::Paths::under(dir.path().join("home"));
        // Nothing to move: nothing is written.
        let mut settings = ls_config::Settings::default();
        move_old_high_contrast(&paths, &mut settings);
        assert!(!settings.ui.high_contrast);
        // The old file said on: the setting is on, saved, and the old file is gone.
        std::fs::create_dir_all(&paths.config_dir).unwrap();
        std::fs::write(old_high_contrast_file(&paths), "# Written by the Lumiere Sync window.\nhigh_contrast = true\n")
            .unwrap();
        move_old_high_contrast(&paths, &mut settings);
        assert!(settings.ui.high_contrast);
        assert!(ls_config::Settings::load(&paths).unwrap().ui.high_contrast, "saved for the next start");
        assert!(!old_high_contrast_file(&paths).exists(), "moved once, not every start");
        // Switched off afterwards, it stays off: there is no old file to bring it back.
        settings.ui.high_contrast = false;
        settings.save(&paths).unwrap();
        move_old_high_contrast(&paths, &mut settings);
        assert!(!settings.ui.high_contrast);
        // An old file that said off is only removed.
        std::fs::write(old_high_contrast_file(&paths), "high_contrast = false\n").unwrap();
        move_old_high_contrast(&paths, &mut settings);
        assert!(!settings.ui.high_contrast && !old_high_contrast_file(&paths).exists());
        if cfg!(windows) {
            assert!(os_high_contrast().is_some(), "Windows can be asked");
        }
    }
}
