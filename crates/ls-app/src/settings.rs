//! The Settings page. Choices apply at once; typed values apply with Save.

use crate::bridge::{AppState, Shared};
use crate::extension::{self, BrowserLink, Link, Runner};
use crate::format::{limit_field, parse_count, parse_limit};
use crate::sync::model::{WEEKDAYS, parse_time};
use crate::ui;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::radio::{Radio, RadioGroup};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _, StyledExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AppContext as _, Context, Entity, InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    Styled as _, Subscription, Window, div, px,
};
use ls_config::{Appearance, Category, ConflictSetting, LimitRule, Settings, VerifySetting};
use std::sync::Arc;

const APPEARANCES: [(Appearance, &str, &str); 3] = [
    (Appearance::System, "appearance-system", "Same as the system"),
    (Appearance::Light, "appearance-light", "Light"),
    (Appearance::Dark, "appearance-dark", "Dark"),
];

/// UI-20, shown when the system's light or dark setting cannot be read (some Linux desktops).
pub const SYSTEM_UNKNOWN_HELP: &str = "This desktop does not say whether it is set to light or dark, so “Same as the system” shows the light look. Choose Light or Dark to decide yourself.";

/// UI-21: what the high-contrast switch does, and whether the system's own setting is followed.
pub fn high_contrast_help(os: Option<bool>) -> &'static str {
    match os {
        Some(true) => {
            "The system's high-contrast mode is on, so the high-contrast look is used. Turn it off in the system's settings to choose here."
        }
        Some(false) => {
            "Black on white or white on black, with every text at a contrast of 7:1 or more. It also turns on by itself when the system's high-contrast mode is on."
        }
        None => {
            "Black on white or white on black, with every text at a contrast of 7:1 or more. On this system the app cannot read the system's high-contrast setting, so turn it on here."
        }
    }
}

const VERIFY: [(VerifySetting, &str, &str); 3] = [
    (VerifySetting::Auto, "verify-auto", "Automatic: compare checksums where the storage provides them"),
    (VerifySetting::Fast, "verify-fast", "Fast: compare sizes only"),
    (VerifySetting::ReadBack, "verify-read-back", "Read back: read every copied file again and compare (slow)"),
];

const CONFLICT: [(ConflictSetting, &str, &str); 7] = [
    (ConflictSetting::Ask, "conflict-ask", "Ask each time"),
    (ConflictSetting::Overwrite, "conflict-overwrite", "Replace the existing file"),
    (ConflictSetting::OverwriteIfNewer, "conflict-newer", "Replace it if the new file is newer"),
    (ConflictSetting::OverwriteIfSizeDiffers, "conflict-size", "Replace it if the size differs"),
    (ConflictSetting::Resume, "conflict-resume", "Continue a partial file"),
    (ConflictSetting::Rename, "conflict-rename", "Keep both (the new file gets a number)"),
    (ConflictSetting::Skip, "conflict-skip", "Skip the new file"),
];

/// The typed transfer values, checked.
#[derive(Debug, PartialEq, Eq)]
pub struct TransferValues {
    pub connections: usize,
    pub large: usize,
    pub small: usize,
    pub limit_down: u64,
    pub limit_up: u64,
}

pub fn parse_transfers(
    connections: &str,
    large: &str,
    small: &str,
    down: &str,
    up: &str,
) -> Result<TransferValues, String> {
    Ok(TransferValues {
        connections: parse_count(connections, "Connections per file", 1, 32)?,
        large: parse_count(large, "Large files at once", 1, 16)?,
        small: parse_count(small, "Small files at once", 1, 64)?,
        limit_down: parse_limit(down).map_err(|e| format!("Download limit: {e}"))?,
        limit_up: parse_limit(up).map_err(|e| format!("Upload limit: {e}"))?,
    })
}

/// One category row. A row left completely empty is dropped.
pub fn parse_category(name: &str, extensions: &str, dir: &str) -> Result<Option<Category>, String> {
    let (name, dir) = (name.trim(), dir.trim());
    let extensions: Vec<String> = extensions
        .split([',', ' ', ';'])
        .map(|e| e.trim().trim_start_matches('.').to_ascii_lowercase())
        .filter(|e| !e.is_empty())
        .collect();
    if name.is_empty() && extensions.is_empty() && dir.is_empty() {
        return Ok(None);
    }
    if name.is_empty() {
        return Err("Every category needs a name.".into());
    }
    if extensions.is_empty() {
        return Err(format!("Category “{name}” needs at least one file extension, for example mp4."));
    }
    if let Some(bad) = extensions.iter().find(|e| e.contains(['/', '\\', '*', '?'])) {
        return Err(format!("“{bad}” in category “{name}” is not a file extension."));
    }
    Ok(Some(Category { name: name.into(), extensions, dir: dir.into() }))
}

/// Retries, memory and the size from which files are split, checked.
#[derive(Debug, PartialEq, Eq)]
pub struct AdvancedValues {
    pub retries: u32,
    pub memory_mib: u64,
    pub segment_mib: u64,
}

pub fn parse_advanced(retries: &str, memory: &str, segment: &str) -> Result<AdvancedValues, String> {
    Ok(AdvancedValues {
        retries: parse_count(retries, "Retries", 0, 50)? as u32,
        memory_mib: parse_count(memory, "Memory for transfers", 64, 16384)? as u64,
        segment_mib: parse_count(segment, "“Split files larger than”", 1, 1 << 20)? as u64,
    })
}

/// Minutes after midnight as shown in a schedule row.
pub fn minutes_text(minutes: u16) -> String {
    format!("{:02}:{:02}", minutes / 60, minutes % 60)
}

fn parse_minutes(s: &str, end: bool) -> Result<u16, String> {
    if end && s.trim() == "24:00" {
        return Ok(24 * 60);
    }
    parse_time(s).map(|t| u16::from(t.hour) * 60 + u16::from(t.minute))
}

/// One row of the speed-limit schedule (XFER-21). A row left completely empty is dropped.
pub fn parse_rule(days: [bool; 7], from: &str, to: &str, down: &str, up: &str) -> Result<Option<LimitRule>, String> {
    if !days.contains(&true) && [from, to, down, up].iter().all(|f| f.trim().is_empty()) {
        return Ok(None);
    }
    let days: Vec<u8> = (0u8..7).filter(|d| days[usize::from(*d)]).collect();
    if days.is_empty() {
        return Err("Every speed-limit rule needs at least one day.".into());
    }
    let from_min = parse_minutes(from, false).map_err(|e| format!("Start of a speed-limit rule: {e}"))?;
    let to_min = parse_minutes(to, true).map_err(|e| format!("End of a speed-limit rule: {e}"))?;
    if from_min == to_min {
        return Err(format!(
            "A speed-limit rule starts and ends at {}. For a whole day use 00:00 to 24:00.",
            minutes_text(from_min)
        ));
    }
    Ok(Some(LimitRule {
        days,
        from_min,
        to_min,
        down_bps: parse_limit(down).map_err(|e| format!("Download limit of a speed-limit rule: {e}"))?,
        up_bps: parse_limit(up).map_err(|e| format!("Upload limit of a speed-limit rule: {e}"))?,
    }))
}

/// What the browser helper hands over (UI-12), checked.
#[derive(Debug, PartialEq, Eq)]
pub struct CaptureValues {
    pub extensions: Vec<String>,
    pub min_size_kib: u64,
    pub excluded_sites: Vec<String>,
}

pub fn parse_capture(extensions: &str, min_size: &str, sites: &str) -> Result<CaptureValues, String> {
    let extensions: Vec<String> = extensions
        .split([',', ' ', ';'])
        .map(|e| e.trim().trim_start_matches('.').to_ascii_lowercase())
        .filter(|e| !e.is_empty())
        .collect();
    if let Some(bad) = extensions.iter().find(|e| e.contains(['/', '\\', '*', '?', ':'])) {
        return Err(format!("“{bad}” is not a file extension. Use endings such as zip or mp4."));
    }
    let min_size_kib = match min_size.trim() {
        "" => 0,
        t => ls_config::parse_size(t)
            .ok_or_else(|| format!("Smallest captured file: “{t}” is not a size. Use a number such as 500k or 1M."))?
            .div_ceil(1024),
    };
    let mut excluded_sites = vec![];
    for typed in sites.split([',', ' ', ';']).map(str::trim).filter(|s| !s.is_empty()) {
        let lower = typed.to_ascii_lowercase();
        let host = lower.strip_prefix("https://").or_else(|| lower.strip_prefix("http://")).unwrap_or(&lower);
        let host = host.split(['/', '?', '#']).next().unwrap_or_default();
        let fine = !host.is_empty()
            && host.contains(|c: char| c.is_ascii_alphanumeric())
            && host.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '*' | ':'));
        if !fine {
            return Err(format!("“{typed}” is not a site name. Use names such as example.com."));
        }
        excluded_sites.push(host.to_string());
    }
    Ok(CaptureValues { extensions, min_size_kib, excluded_sites })
}

struct RuleInputs {
    days: [bool; 7],
    from: Entity<InputState>,
    to: Entity<InputState>,
    down: Entity<InputState>,
    up: Entity<InputState>,
}

struct CategoryInputs {
    name: Entity<InputState>,
    extensions: Entity<InputState>,
    dir: Entity<InputState>,
}

pub struct SettingsPage {
    state: Entity<AppState>,
    connections: Entity<InputState>,
    large: Entity<InputState>,
    small: Entity<InputState>,
    limit_down: Entity<InputState>,
    limit_up: Entity<InputState>,
    retries: Entity<InputState>,
    memory: Entity<InputState>,
    segment: Entity<InputState>,
    rules: Vec<RuleInputs>,
    download_dir: Entity<InputState>,
    capture_extensions: Entity<InputState>,
    capture_min: Entity<InputState>,
    capture_sites: Entity<InputState>,
    categories: Vec<CategoryInputs>,
    /// What the fields were last filled from, to notice changes made elsewhere.
    shown: Settings,
    message: Option<(bool, SharedString)>,
    /// PKG-12: runs `lsync extension …`.
    ext_runner: Arc<dyn Runner>,
    /// Which browsers are connected; `None` until it has been asked.
    ext_links: Option<Result<Vec<BrowserLink>, String>>,
    ext_busy: bool,
    ext_message: Option<(bool, SharedString)>,
    _subscriptions: Vec<Subscription>,
}

fn input(
    value: impl Into<SharedString>,
    placeholder: &'static str,
    window: &mut Window,
    cx: &mut Context<SettingsPage>,
) -> Entity<InputState> {
    let value: SharedString = value.into();
    cx.new(|cx| InputState::new(window, cx).placeholder(placeholder).default_value(value))
}

impl SettingsPage {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let state = Shared::get(cx);
        let s = state.read(cx).settings.clone();
        let t = &s.transfers;
        let on_state = cx.observe_in(&state, window, |this, state, window, cx| {
            let now = state.read(cx).settings.clone();
            // UI-22: another process (or Save here) changed the typed values.
            if now.transfers != this.shown.transfers || now.downloads != this.shown.downloads {
                this.fill(&now, window, cx);
            }
            this.shown = now;
            cx.notify();
        });
        let mut this = Self {
            connections: input(t.max_connections_per_file.to_string(), "1 to 32", window, cx),
            large: input(t.parallel_large_files.to_string(), "1 to 16", window, cx),
            small: input(t.parallel_small_files.to_string(), "1 to 64", window, cx),
            limit_down: input(limit_field(t.limit_down_bps), "No limit", window, cx),
            limit_up: input(limit_field(t.limit_up_bps), "No limit", window, cx),
            retries: input(t.retries.to_string(), "0 to 50", window, cx),
            memory: input(t.memory_mib.to_string(), "64 to 16384", window, cx),
            segment: input(t.segment_threshold_mib.to_string(), "1 or more", window, cx),
            rules: vec![],
            download_dir: input(s.downloads.dir.clone(), "The system's Downloads folder", window, cx),
            capture_extensions: input(s.downloads.capture_extensions.join(", "), "zip, mp4, iso", window, cx),
            capture_min: input(capture_min_field(s.downloads.capture_min_size_kib), "Any size", window, cx),
            capture_sites: input(s.downloads.capture_excluded_sites.join(", "), "No site is left out", window, cx),
            categories: vec![],
            shown: s.clone(),
            state,
            message: None,
            ext_runner: Arc::new(extension::Unavailable),
            ext_links: None,
            ext_busy: false,
            ext_message: None,
            _subscriptions: vec![on_state],
        };
        this.fill_categories(&s, window, cx);
        this
    }

    fn rule_inputs(rule: Option<&LimitRule>, window: &mut Window, cx: &mut Context<Self>) -> RuleInputs {
        let text = |f: fn(&LimitRule) -> String| rule.map(f).unwrap_or_default();
        RuleInputs {
            days: std::array::from_fn(|d| rule.is_some_and(|r| r.days.contains(&(d as u8)))),
            from: input(text(|r| minutes_text(r.from_min)), "08:00", window, cx),
            to: input(text(|r| minutes_text(r.to_min)), "18:00", window, cx),
            down: input(text(|r| limit_field(r.down_bps)), "No limit", window, cx),
            up: input(text(|r| limit_field(r.up_bps)), "No limit", window, cx),
        }
    }

    /// Add an empty speed-limit rule to fill in.
    pub fn add_rule(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.rules.push(Self::rule_inputs(None, window, cx));
        cx.notify();
    }

    fn fill_categories(&mut self, s: &Settings, window: &mut Window, cx: &mut Context<Self>) {
        self.rules = s.transfers.schedule.iter().map(|r| Self::rule_inputs(Some(r), window, cx)).collect();
        self.categories = s
            .downloads
            .categories
            .iter()
            .map(|c| CategoryInputs {
                name: input(c.name.clone(), "Name", window, cx),
                extensions: input(c.extensions.join(", "), "mp4, mkv", window, cx),
                dir: input(c.dir.clone(), "The download folder", window, cx),
            })
            .collect();
    }

    fn fill(&mut self, s: &Settings, window: &mut Window, cx: &mut Context<Self>) {
        let t = &s.transfers;
        let mut set =
            |field: &Entity<InputState>, value: String| field.update(cx, |f, cx| f.set_value(value, window, cx));
        set(&self.connections, t.max_connections_per_file.to_string());
        set(&self.large, t.parallel_large_files.to_string());
        set(&self.small, t.parallel_small_files.to_string());
        set(&self.limit_down, limit_field(t.limit_down_bps));
        set(&self.limit_up, limit_field(t.limit_up_bps));
        set(&self.retries, t.retries.to_string());
        set(&self.memory, t.memory_mib.to_string());
        set(&self.segment, t.segment_threshold_mib.to_string());
        set(&self.download_dir, s.downloads.dir.clone());
        set(&self.capture_extensions, s.downloads.capture_extensions.join(", "));
        set(&self.capture_min, capture_min_field(s.downloads.capture_min_size_kib));
        set(&self.capture_sites, s.downloads.capture_excluded_sites.join(", "));
        self.fill_categories(s, window, cx);
    }

    /// Use this to run `lsync`, and ask it which browsers are connected.
    pub fn set_extension_runner(&mut self, runner: Arc<dyn Runner>, cx: &mut Context<Self>) {
        self.ext_runner = runner;
        self.refresh_extension(cx);
    }

    /// Ask which browsers are connected (reads only).
    pub fn refresh_extension(&mut self, cx: &mut Context<Self>) {
        self.extension_work(None, cx);
    }

    /// Connect (`true`) or disconnect every installed browser, then look again.
    pub fn change_extension(&mut self, connect: bool, cx: &mut Context<Self>) {
        self.extension_work(Some(connect), cx);
    }

    fn extension_work(&mut self, change: Option<bool>, cx: &mut Context<Self>) {
        if self.ext_busy {
            return;
        }
        self.ext_busy = true;
        if change.is_some() {
            self.ext_message = None;
        }
        cx.notify();
        let runner = self.ext_runner.clone();
        // The program runs off the window's thread; it can take a moment.
        let work = cx.background_executor().spawn(async move {
            let changed = change.map(|connect| extension::change(&*runner, connect));
            (changed, extension::status(&*runner))
        });
        cx.spawn(async move |this, cx| {
            let (changed, links) = work.await;
            let _ = this.update(cx, |this, cx| {
                this.ext_busy = false;
                if let Some(changed) = changed {
                    this.ext_message = Some(match changed {
                        Ok(text) => (true, text.into()),
                        Err(text) => (false, text.into()),
                    });
                }
                this.ext_links = Some(links);
                cx.notify();
            });
        })
        .detach();
    }

    fn extension_section(&self, cx: &mut Context<Self>) -> gpui_kit::Div {
        let muted = cx.theme().muted_foreground;
        let (success, danger) = (cx.theme().success, cx.theme().danger);
        let mut out = section("Browser extension").child(div().text_xs().text_color(muted).child(
            "The Lumiere Sync browser extension hands downloads over to this app. Connect tells the browsers on this computer, for your user account only, where this copy of Lumiere Sync is.",
        ));
        let mut any_connected = false;
        let mut any_browser = false;
        match &self.ext_links {
            None => out = out.child(ui::text("ext-state", "Checking the browsers…").text_sm().text_color(muted)),
            Some(Err(why)) => {
                out = out.child(ui::outcome("ext-state", false, why.clone()).text_sm().text_color(danger))
            }
            Some(Ok(links)) => {
                for (ix, link) in links.iter().enumerate() {
                    any_connected |= matches!(link.link, Link::Connected | Link::OtherInstallation);
                    any_browser |= link.link != Link::BrowserNotInstalled;
                    let id: SharedString = format!("ext-browser-{ix}").into();
                    out = out.child(ui::text(id, format!("{}: {}", link.browser, link.link.text())).text_sm());
                }
            }
        }
        let known = matches!(self.ext_links, Some(Ok(_)));
        out.child(
            h_flex()
                .gap_2()
                .child(
                    Button::new("ext-connect")
                        .small()
                        .label("Connect")
                        .disabled(self.ext_busy || !known || !any_browser)
                        .on_click(cx.listener(|this, _, _, cx| this.change_extension(true, cx))),
                )
                .child(
                    Button::new("ext-disconnect")
                        .small()
                        .label("Disconnect")
                        .disabled(self.ext_busy || !known || !any_connected)
                        .on_click(cx.listener(|this, _, _, cx| this.change_extension(false, cx))),
                )
                .child(
                    Button::new("ext-refresh")
                        .small()
                        .ghost()
                        .label("Check again")
                        .disabled(self.ext_busy)
                        .on_click(cx.listener(|this, _, _, cx| this.refresh_extension(cx))),
                ),
        )
        .when_some(self.ext_message.clone(), |this, (ok, text)| {
            this.child(ui::outcome("ext-message", ok, text).text_sm().text_color(if ok { success } else { danger }))
        })
    }

    /// Change one setting that applies immediately.
    fn apply(&mut self, cx: &mut Context<Self>, edit: impl FnOnce(&mut Settings)) {
        let result = self.state.update(cx, |s, cx| s.update_settings(cx, edit));
        self.message = result.err().map(|e| (false, format!("The setting could not be saved: {e}").into()));
        cx.notify();
    }

    pub fn save(&mut self, cx: &mut Context<Self>) {
        let text = |f: &Entity<InputState>, cx: &Context<Self>| f.read(cx).value().to_string();
        let parsed = parse_transfers(
            &text(&self.connections, cx),
            &text(&self.large, cx),
            &text(&self.small, cx),
            &text(&self.limit_down, cx),
            &text(&self.limit_up, cx),
        )
        .and_then(|t| {
            let mut categories = vec![];
            for row in &self.categories {
                if let Some(c) = parse_category(&text(&row.name, cx), &text(&row.extensions, cx), &text(&row.dir, cx))?
                {
                    categories.push(c);
                }
            }
            let advanced = parse_advanced(&text(&self.retries, cx), &text(&self.memory, cx), &text(&self.segment, cx))?;
            let mut rules = vec![];
            for row in &self.rules {
                let rule = parse_rule(
                    row.days,
                    &text(&row.from, cx),
                    &text(&row.to, cx),
                    &text(&row.down, cx),
                    &text(&row.up, cx),
                )?;
                rules.extend(rule);
            }
            let capture = parse_capture(
                &text(&self.capture_extensions, cx),
                &text(&self.capture_min, cx),
                &text(&self.capture_sites, cx),
            )?;
            Ok((t, categories, advanced, rules, capture))
        });
        let (t, categories, advanced, rules, capture) = match parsed {
            Ok(v) => v,
            Err(e) => {
                self.message = Some((false, e.into()));
                cx.notify();
                return;
            }
        };
        let dir = text(&self.download_dir, cx).trim().to_string();
        let result = self.state.update(cx, |s, cx| {
            s.update_settings(cx, |s| {
                s.transfers.max_connections_per_file = t.connections;
                s.transfers.parallel_large_files = t.large;
                s.transfers.parallel_small_files = t.small;
                s.transfers.limit_down_bps = t.limit_down;
                s.transfers.limit_up_bps = t.limit_up;
                s.transfers.retries = advanced.retries;
                s.transfers.memory_mib = advanced.memory_mib;
                s.transfers.segment_threshold_mib = advanced.segment_mib;
                s.transfers.schedule = rules;
                s.downloads.capture_extensions = capture.extensions;
                s.downloads.capture_min_size_kib = capture.min_size_kib;
                s.downloads.capture_excluded_sites = capture.excluded_sites;
                s.downloads.dir = dir;
                s.downloads.categories = categories;
            })
        });
        self.message = Some(match result {
            Ok(()) => (true, "Saved. Running transfers use the new values from now on.".into()),
            Err(e) => (false, format!("The settings could not be saved: {e}").into()),
        });
        cx.notify();
    }

    fn add_category(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.categories.push(CategoryInputs {
            name: input("", "Name", window, cx),
            extensions: input("", "mp4, mkv", window, cx),
            dir: input("", "The download folder", window, cx),
        });
        cx.notify();
    }
}

/// The smallest captured size as typed back into its field.
fn capture_min_field(kib: u64) -> String {
    match kib {
        0 => String::new(),
        k if k.is_multiple_of(1024) => format!("{}M", k / 1024),
        k => format!("{k}k"),
    }
}

pub const UPDATE_HELP: &str = "The check is one plain web request to gitea.lolumi.com asking for the latest release. It carries the app's version and nothing else: no account, no identifiers. Lumiere Sync only tells you; it never installs updates by itself.";

#[cfg(any(windows, target_os = "macos"))]
const CLOSE_TO_TRAY_HELP: &str = "Transfers and scheduled sync jobs continue. Open the window again from the tray icon; Quit in its menu ends the app.";
#[cfg(not(any(windows, target_os = "macos")))]
const CLOSE_TO_TRAY_HELP: &str =
    "This build has no tray icon on this system, so closing the window always quits and this switch changes nothing.";

fn section(title: &'static str) -> gpui_kit::Div {
    v_flex().gap_3().child(div().text_lg().font_semibold().child(title))
}

fn field(
    label: &'static str,
    hint: &'static str,
    control: impl IntoElement,
    cx: &Context<SettingsPage>,
) -> impl IntoElement {
    h_flex()
        .gap_3()
        .items_start()
        .child(
            v_flex()
                .w(px(260.))
                .flex_shrink_0()
                .child(div().text_sm().child(label))
                .child(div().text_xs().text_color(cx.theme().muted_foreground).child(hint)),
        )
        .child(div().w(px(260.)).child(control))
}

impl Render for SettingsPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let s = self.state.read(cx).settings.clone();
        let (high_contrast, os_high_contrast, system_known) = {
            let state = self.state.read(cx);
            (state.settings.ui.high_contrast, state.os_high_contrast, state.system_mode_known)
        };
        let index_of = |list: &[bool]| list.iter().position(|x| *x);
        let appearance = index_of(&APPEARANCES.map(|a| a.0 == s.ui.appearance));
        let verify = index_of(&VERIFY.map(|v| v.0 == s.transfers.verify));
        let conflict = index_of(&CONFLICT.map(|c| c.0 == s.transfers.conflict));
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let (danger, success, border) = (theme.danger, theme.success, theme.border);

        let category_rows: Vec<_> = self
            .categories
            .iter()
            .enumerate()
            .map(|(ix, row)| {
                h_flex()
                    .gap_2()
                    .child(
                        div().w(px(150.)).child(
                            Input::new(&row.name)
                                .id(("category-name", ix))
                                .aria_label(format!("Name of category {}", ix + 1))
                                .small(),
                        ),
                    )
                    .child(
                        div().w(px(280.)).child(
                            Input::new(&row.extensions)
                                .id(("category-extensions", ix))
                                .aria_label(format!("File extensions of category {}", ix + 1))
                                .small(),
                        ),
                    )
                    .child(
                        div().flex_1().min_w_0().child(
                            Input::new(&row.dir)
                                .id(("category-dir", ix))
                                .aria_label(format!("Folder of category {}", ix + 1))
                                .small(),
                        ),
                    )
                    .child(Button::new(("category-remove", ix)).small().ghost().label("Remove").on_click(cx.listener(
                        move |this, _, _, cx| {
                            if ix < this.categories.len() {
                                this.categories.remove(ix);
                                cx.notify();
                            }
                        },
                    )))
            })
            .collect();

        let rule_rows: Vec<_> = self
            .rules
            .iter()
            .enumerate()
            .map(|(ix, row)| {
                let id = |what: &str| SharedString::from(format!("schedule-{ix}-{what}"));
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .children(WEEKDAYS.iter().enumerate().map(|(d, (_, name))| {
                        Checkbox::new(id(&format!("day-{d}"))).label(*name).checked(row.days[d]).on_change(cx.listener(
                            move |this, on: &bool, _, cx| {
                                if let Some(rule) = this.rules.get_mut(ix) {
                                    rule.days[d] = *on;
                                    cx.notify();
                                }
                            },
                        ))
                    }))
                    .child(div().text_sm().text_color(muted).child("from"))
                    .child(
                        div()
                            .w(px(70.))
                            .child(Input::new(&row.from).id(id("from")).aria_label("Limit starts at").small()),
                    )
                    .child(div().text_sm().text_color(muted).child("to"))
                    .child(div().w(px(70.)).child(Input::new(&row.to).id(id("to")).aria_label("Limit ends at").small()))
                    .child(div().text_sm().text_color(muted).child("down"))
                    .child(div().w(px(90.)).child(
                        Input::new(&row.down).id(id("down")).aria_label("Download limit in this period").small(),
                    ))
                    .child(div().text_sm().text_color(muted).child("up"))
                    .child(
                        div()
                            .w(px(90.))
                            .child(Input::new(&row.up).id(id("up")).aria_label("Upload limit in this period").small()),
                    )
                    .child(Button::new(id("remove")).small().ghost().label("Remove").on_click(cx.listener(
                        move |this, _, _, cx| {
                            if ix < this.rules.len() {
                                this.rules.remove(ix);
                                cx.notify();
                            }
                        },
                    )))
            })
            .collect();

        let scroll = div().flex_1().min_h_0().child(
            v_flex()
                .id("settings-scroll")
                .size_full()
                .p_6()
                .gap_8()
                .child(
                    section("Appearance")
                        .child(div().text_sm().text_color(muted).child(
                            "“Same as the system” follows the light or dark setting of this computer, also while the app is open.",
                        ))
                        .child(
                            RadioGroup::horizontal("appearance")
                                .children(APPEARANCES.map(|(_, id, label)| Radio::new(id).label(label)))
                                .selected_index(appearance)
                                .on_change(cx.listener(|this, ix: &usize, _, cx| {
                                    let choice = APPEARANCES[*ix].0;
                                    this.apply(cx, |s| s.ui.appearance = choice);
                                })),
                        )
                        // UI-20: where the system's choice cannot be read, say what is used instead.
                        .when(!system_known, |this| {
                            this.child(ui::text("appearance-unknown", SYSTEM_UNKNOWN_HELP).text_xs().text_color(muted))
                        })
                        .child(
                            Switch::new("high-contrast")
                                .label("High contrast")
                                .checked(high_contrast || os_high_contrast == Some(true))
                                .disabled(os_high_contrast == Some(true))
                                .on_change(cx.listener(|this, on: &bool, _, cx| {
                                    let on = *on;
                                    let saved = this.state.update(cx, |s, cx| s.set_high_contrast(on, cx));
                                    this.message = Some(match saved {
                                        Ok(()) => (true, "Saved.".into()),
                                        Err(e) => (
                                            false,
                                            format!("The choice is in use now, but it could not be saved for the next start: {e}").into(),
                                        ),
                                    });
                                    cx.notify();
                                })),
                        )
                        .child(ui::text("high-contrast-help", high_contrast_help(os_high_contrast)).text_xs().text_color(muted)),
                )
                .child(
                    section("Transfers")
                        .child(field(
                            "Connections per file",
                            "The most connections one large file may use (1 to 32).",
                            Input::new(&self.connections).id("connections").aria_label("Connections per file").small(),
                            cx,
                        ))
                        .child(field(
                            "Large files at once",
                            "How many large files transfer side by side (1 to 16).",
                            Input::new(&self.large).id("parallel-large").aria_label("Large files at once").small(),
                            cx,
                        ))
                        .child(field(
                            "Small files at once",
                            "How many small files transfer side by side (1 to 64).",
                            Input::new(&self.small).id("parallel-small").aria_label("Small files at once").small(),
                            cx,
                        ))
                        .child(field(
                            "Download limit",
                            "Per second, for example 500k or 20M. Empty means no limit.",
                            Input::new(&self.limit_down).id("limit-down").aria_label("Download limit").small(),
                            cx,
                        ))
                        .child(field(
                            "Upload limit",
                            "Per second, for example 500k or 20M. Empty means no limit.",
                            Input::new(&self.limit_up).id("limit-up").aria_label("Upload limit").small(),
                            cx,
                        ))
                        .child(field(
                            "Retries",
                            "How often a failed transfer is tried again before it is given up (0 to 50).",
                            Input::new(&self.retries).id("retries").aria_label("Retries").small(),
                            cx,
                        ))
                        .child(field(
                            "Memory for transfers",
                            "MiB used for buffers, 64 to 16384. More helps fast links with many connections.",
                            Input::new(&self.memory).id("memory").aria_label("Memory for transfers").small(),
                            cx,
                        ))
                        .child(field(
                            "Split files larger than",
                            "MiB. Larger files are transferred in several pieces at once.",
                            Input::new(&self.segment).id("segment-threshold").aria_label("Split files larger than").small(),
                            cx,
                        ))
                        .child(div().text_sm().pt_2().child("Speed limits by time of day"))
                        .child(div().text_xs().text_color(muted).child(
                            "During a rule's hours its limits replace the two above; the first rule that fits wins. Times are hours and minutes, for example 08:00 to 18:00; a rule may run past midnight, and 00:00 to 24:00 is a whole day. An empty limit means no limit.",
                        ))
                        .children(rule_rows)
                        .child(
                            h_flex().child(
                                Button::new("schedule-add")
                                    .small()
                                    .label("Add a speed-limit rule")
                                    .on_click(cx.listener(|this, _, window, cx| this.add_rule(window, cx))),
                            ),
                        )
                        .child(div().text_sm().pt_2().child("Checking copied files"))
                        .child(
                            RadioGroup::vertical("verify")
                                .children(VERIFY.map(|(_, id, label)| Radio::new(id).label(label)))
                                .selected_index(verify)
                                .on_change(cx.listener(|this, ix: &usize, _, cx| {
                                    let choice = VERIFY[*ix].0;
                                    this.apply(cx, |s| s.transfers.verify = choice);
                                })),
                        )
                        .child(div().text_sm().pt_2().child("When a file with the same name is already there"))
                        .child(
                            RadioGroup::vertical("conflict")
                                .children(CONFLICT.map(|(_, id, label)| Radio::new(id).label(label)))
                                .selected_index(conflict)
                                .on_change(cx.listener(|this, ix: &usize, _, cx| {
                                    let choice = CONFLICT[*ix].0;
                                    this.apply(cx, |s| s.transfers.conflict = choice);
                                })),
                        ),
                )
                .child(
                    section("Downloads")
                        .child(field(
                            "Download folder",
                            "Where downloads are saved unless a category says otherwise.",
                            Input::new(&self.download_dir).id("download-dir").aria_label("Download folder").small(),
                            cx,
                        ))
                        .child(
                            Switch::new("clipboard-watch")
                                .label("When this window comes to the front, offer a link that was copied elsewhere on the Downloads page")
                                .checked(s.downloads.clipboard_watch)
                                .on_change(cx.listener(|this, on: &bool, _, cx| {
                                    let on = *on;
                                    this.apply(cx, |s| s.downloads.clipboard_watch = on);
                                })),
                        )
                        .child(div().text_sm().pt_2().child("Downloads handed over by the browser"))
                        .child(div().text_xs().text_color(muted).child(
                            "The browser helper reads these rules to decide which downloads it passes to Lumiere Sync.",
                        ))
                        .child(field(
                            "File extensions to capture",
                            "Separated by commas. Empty captures every kind of file.",
                            Input::new(&self.capture_extensions).id("capture-extensions").aria_label("File extensions to capture").small(),
                            cx,
                        ))
                        .child(field(
                            "Smallest file to capture",
                            "For example 500k or 1M. Empty captures any size.",
                            Input::new(&self.capture_min).id("capture-min-size").aria_label("Smallest file to capture").small(),
                            cx,
                        ))
                        .child(field(
                            "Sites to leave to the browser",
                            "Site names separated by commas, for example intranet.example.com.",
                            Input::new(&self.capture_sites).id("capture-excluded").aria_label("Sites to leave to the browser").small(),
                            cx,
                        ))
                        .child(div().text_sm().pt_2().child("Categories"))
                        .child(div().text_xs().text_color(muted).child(
                            "A download whose file extension is listed goes to that category's folder. Leave the folder empty to use the download folder.",
                        ))
                        .child(
                            h_flex()
                                .gap_2()
                                .text_xs()
                                .text_color(muted)
                                .child(div().w(px(150.)).child("Name"))
                                .child(div().w(px(280.)).child("File extensions"))
                                .child(div().flex_1().child("Folder")),
                        )
                        .children(category_rows)
                        .child(
                            h_flex().child(
                                Button::new("category-add")
                                    .small()
                                    .label("Add category")
                                    .on_click(cx.listener(|this, _, window, cx| this.add_category(window, cx))),
                            ),
                        ),
                )
                .child(
                    section("Notifications and background")
                        .child(
                            Switch::new("notifications")
                                .label("Tell me when a job finishes, fails or needs an answer")
                                .checked(s.ui.notifications)
                                .on_change(cx.listener(|this, on: &bool, _, cx| {
                                    let on = *on;
                                    this.apply(cx, |s| s.ui.notifications = on);
                                })),
                        )
                        .child(div().text_xs().text_color(muted).child(
                            "A message appears in the window. While the window is not in front, the system shows a notification instead.",
                        ))
                        .child(
                            Switch::new("prevent-sleep")
                                .label("Keep the computer awake while transfers are running")
                                .checked(s.ui.prevent_sleep)
                                .on_change(cx.listener(|this, on: &bool, _, cx| {
                                    let on = *on;
                                    this.apply(cx, |s| s.ui.prevent_sleep = on);
                                })),
                        )
                        .child(div().text_xs().text_color(muted).child(
                            "Only sleep from being idle is held off. The screen may still turn off, and closing the lid or choosing Sleep works as usual.",
                        ))
                        .child(
                            Switch::new("close-to-tray")
                                .label("Keep running in the tray when the window is closed")
                                .checked(s.ui.close_to_tray)
                                .on_change(cx.listener(|this, on: &bool, _, cx| {
                                    let on = *on;
                                    this.apply(cx, |s| s.ui.close_to_tray = on);
                                })),
                        )
                        .child(div().text_xs().text_color(muted).child(CLOSE_TO_TRAY_HELP)),
                )
                .child(
                    section("Privacy")
                        .child(
                            Switch::new("check-updates")
                                .label("Check for a newer version when the app starts, and once a day")
                                .checked(s.privacy.check_for_updates)
                                .on_change(cx.listener(|this, on: &bool, _, cx| {
                                    let on = *on;
                                    this.apply(cx, |s| s.privacy.check_for_updates = on);
                                })),
                        )
                        .child(ui::text("check-updates-help", UPDATE_HELP).text_xs().text_color(muted)),
                )
                .child(self.extension_section(cx))
                .overflow_y_scrollbar(),
        );
        let bar = h_flex()
            .gap_3()
            .px_6()
            .py_3()
            .border_t_1()
            .border_color(border)
            .child(
                Button::new("settings-save")
                    .primary()
                    .label("Save typed settings")
                    .on_click(cx.listener(|this, _, _, cx| this.save(cx))),
            )
            .when_some(self.message.clone(), |this, (ok, text)| {
                this.child(ui::outcome("settings-message", ok, text).text_sm().text_color(if ok {
                    success
                } else {
                    danger
                }))
            });
        let bar = bar.child(div().flex_1()).child(
            Button::new("settings-shortcuts")
                .label("Keyboard shortcuts")
                .tooltip("Every key the app understands (F1)")
                .on_click(|_, window, cx| crate::logpage::open_shortcuts(window, cx)),
        );
        let bar = bar.child(
            Button::new("settings-about")
                .label("About")
                .tooltip("Version, licence and where the source is (Shift+F1)")
                .on_click(|_, window, cx| crate::about::open_about(window, cx)),
        );
        v_flex().id("settings-page").size_full().min_h_0().child(scroll).child(bar)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transfer_fields_are_checked() {
        assert_eq!(
            parse_transfers("16", " 2 ", "8", "", "500k"),
            Ok(TransferValues { connections: 16, large: 2, small: 8, limit_down: 0, limit_up: 500 * 1024 })
        );
        assert_eq!(
            parse_transfers("33", "2", "8", "", "").unwrap_err(),
            "Connections per file must be a whole number from 1 to 32."
        );
        assert!(parse_transfers("4", "0", "8", "", "").unwrap_err().starts_with("Large files at once"));
        assert!(parse_transfers("4", "2", "many", "", "").unwrap_err().starts_with("Small files at once"));
        assert!(parse_transfers("4", "2", "8", "fast", "").unwrap_err().starts_with("Download limit: "));
    }

    #[test]
    fn retries_memory_and_split_size_are_checked() {
        assert_eq!(
            parse_advanced("5", " 512 ", "16"),
            Ok(AdvancedValues { retries: 5, memory_mib: 512, segment_mib: 16 })
        );
        assert_eq!(parse_advanced("0", "64", "1").unwrap().retries, 0);
        assert_eq!(parse_advanced("51", "512", "16").unwrap_err(), "Retries must be a whole number from 0 to 50.");
        assert!(parse_advanced("5", "32", "16").unwrap_err().starts_with("Memory for transfers must be"));
        assert!(parse_advanced("5", "512", "0").unwrap_err().starts_with("“Split files larger than” must be"));
        assert!(parse_advanced("many", "512", "16").is_err());
    }

    #[test]
    fn speed_limit_rules_are_checked() {
        let weekdays = [true, true, true, true, true, false, false];
        assert_eq!(
            parse_rule(weekdays, "08:00", "18:30", "2M", ""),
            Ok(Some(LimitRule {
                days: vec![0, 1, 2, 3, 4],
                from_min: 480,
                to_min: 1110,
                down_bps: 2 * 1024 * 1024,
                up_bps: 0
            }))
        );
        // Past midnight, and a whole day.
        let night = parse_rule([false, false, false, false, false, true, false], "23:00", "1:00", "", "100k").unwrap();
        assert_eq!(night.map(|r| (r.days, r.from_min, r.to_min)), Some((vec![5], 1380, 60)));
        let all_day = parse_rule(weekdays, "00:00", "24:00", "1M", "1M").unwrap().unwrap();
        assert_eq!((all_day.from_min, all_day.to_min), (0, 1440));
        assert_eq!(minutes_text(1440), "24:00");
        assert_eq!(minutes_text(65), "01:05");

        assert_eq!(parse_rule([false; 7], "", " ", "", ""), Ok(None), "an untouched row is dropped");
        assert!(parse_rule([false; 7], "08:00", "18:00", "", "").unwrap_err().contains("at least one day"));
        assert!(parse_rule(weekdays, "8", "18:00", "", "").unwrap_err().starts_with("Start of a speed-limit rule"));
        assert!(parse_rule(weekdays, "24:00", "18:00", "", "").is_err(), "24:00 is only an end");
        assert!(parse_rule(weekdays, "08:00", "25:00", "", "").unwrap_err().starts_with("End of a speed-limit rule"));
        assert!(parse_rule(weekdays, "08:00", "08:00", "", "").unwrap_err().contains("00:00 to 24:00"));
        assert!(parse_rule(weekdays, "08:00", "18:00", "fast", "").unwrap_err().starts_with("Download limit of"));
    }

    #[test]
    fn browser_capture_rules_are_checked() {
        assert_eq!(
            parse_capture(".ZIP, mp4;iso", "1M", "https://Intranet.example.com/files, *.example.org"),
            Ok(CaptureValues {
                extensions: vec!["zip".into(), "mp4".into(), "iso".into()],
                min_size_kib: 1024,
                excluded_sites: vec!["intranet.example.com".into(), "*.example.org".into()],
            })
        );
        assert_eq!(
            parse_capture("", "", ""),
            Ok(CaptureValues { extensions: vec![], min_size_kib: 0, excluded_sites: vec![] })
        );
        assert_eq!(parse_capture("zip", "1500", "").unwrap().min_size_kib, 2, "bytes are rounded up to whole KiB");
        assert!(parse_capture("*.zip", "", "").unwrap_err().contains("not a file extension"));
        assert!(parse_capture("zip", "big", "").unwrap_err().contains("is not a size"));
        assert!(parse_capture("zip", "", "exa$mple").unwrap_err().contains("is not a site name"));
        assert_eq!(capture_min_field(1024), "1M");
        assert_eq!(capture_min_field(500), "500k");
        assert_eq!(capture_min_field(0), "");
    }

    #[test]
    fn categories_are_checked() {
        assert_eq!(parse_category("", " ", ""), Ok(None), "an empty row is dropped");
        assert_eq!(
            parse_category(" Video ", ".MP4, mkv;mov", " D:\\Video "),
            Ok(Some(Category {
                name: "Video".into(),
                extensions: vec!["mp4".into(), "mkv".into(), "mov".into()],
                dir: "D:\\Video".into()
            }))
        );
        assert!(parse_category("", "mp4", "").unwrap_err().contains("needs a name"));
        assert!(parse_category("Video", "", "").unwrap_err().contains("at least one file extension"));
        assert!(parse_category("Video", "*.mp4", "").unwrap_err().contains("not a file extension"));
    }
}
