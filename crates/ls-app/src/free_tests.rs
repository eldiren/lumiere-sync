//! Spec §2.3 "Open and free" (FREE-2..4, FREE-6): the app has no licence
//! keys, trials, editions or prompts for money or ratings. These tests fail
//! when a word of that kind shows up in the text of the app: once over every
//! string in the source of this crate, once over what the running window says.

use crate::shell::Page;
use crate::ui_tests::TestApp;
use gpui_kit::TestAppContext;
use gpui_kit::test::TestQueryExt as _;

/// Words that have no business in this app. Matched as whole words, any case.
const UNWANTED: &[&str] = &[
    "trial",
    "trials",
    "free trial",
    "upgrade",
    "upgrades",
    "premium",
    "donate",
    "donation",
    "donations",
    "purchase",
    "purchases",
    "buy",
    "license key",
    "licence key",
    "serial number",
    "activate",
    "activation",
    "unlock",
    "full version",
    "pro version",
    "pro edition",
    "paid",
    "sponsor",
    "subscription",
    "rate this app",
    "rate us",
    "advertisement",
];

/// The unwanted words in `text`, as whole words.
pub fn unwanted_in(text: &str) -> Vec<&'static str> {
    let lower = text.to_lowercase();
    let is_word = |c: char| c.is_alphanumeric();
    UNWANTED
        .iter()
        .copied()
        .filter(|word| {
            lower.match_indices(word).any(|(at, _)| {
                let before = lower[..at].chars().next_back();
                let after = lower[at + word.len()..].chars().next();
                !before.is_some_and(is_word) && !after.is_some_and(is_word)
            })
        })
        .collect()
}

/// The string literals of a Rust source text (plain and raw), good enough for prose.
fn literals(source: &str) -> Vec<String> {
    let mut out = vec![];
    let bytes: Vec<char> = source.chars().collect();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            // A line comment is not text of the app.
            '/' if bytes.get(i + 1) == Some(&'/') => {
                while i < bytes.len() && bytes[i] != '\n' {
                    i += 1;
                }
            }
            // A character literal such as '"'.
            '\'' if bytes.get(i + 2) == Some(&'\'') => i += 3,
            '\'' if bytes.get(i + 1) == Some(&'\\') && bytes.get(i + 3) == Some(&'\'') => i += 4,
            '"' => {
                let mut text = String::new();
                i += 1;
                while i < bytes.len() && bytes[i] != '"' {
                    if bytes[i] == '\\' {
                        i += 1;
                    }
                    if let Some(c) = bytes.get(i) {
                        text.push(*c);
                    }
                    i += 1;
                }
                i += 1;
                out.push(text);
            }
            _ => i += 1,
        }
    }
    out
}

fn sources(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            sources(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn the_word_check_finds_whole_words_only() {
    assert_eq!(unwanted_in("Start your free TRIAL today"), ["trial", "free trial"]);
    assert_eq!(unwanted_in("Upgrade to Premium."), ["upgrade", "premium"]);
    assert_eq!(unwanted_in("Enter your license key to activate"), ["license key", "activate"]);
    assert!(
        unwanted_in("an industrial process, deactivated, repaid, buyer").is_empty(),
        "parts of other words are fine"
    );
    assert!(unwanted_in("Version 1.2.0 is available").is_empty());
    assert_eq!(literals("let a = \"one\"; // \"not this\"\nlet b = '\"'; f(\"two \\\"x\\\"\")"), ["one", "two \"x\""]);
}

#[test]
fn no_text_in_the_source_asks_for_money_keys_or_ratings() {
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = vec![];
    sources(&src, &mut files);
    assert!(files.len() > 30, "the whole crate is read ({} files)", files.len());
    let mut found = vec![];
    let mut seen = 0;
    for file in files {
        // This file names the words in order to forbid them.
        if file.file_name().is_some_and(|n| n == "free_tests.rs") {
            continue;
        }
        let text = std::fs::read_to_string(&file).unwrap();
        for literal in literals(&text) {
            seen += 1;
            for word in unwanted_in(&literal) {
                found.push(format!("{}: “{word}” in {literal:?}", file.strip_prefix(&src).unwrap().display()));
            }
        }
    }
    assert!(seen > 3000, "the strings were read ({seen})");
    assert!(found.is_empty(), "text that §2.3 of the specification rules out:\n{}", found.join("\n"));
}

fn spoken(app: &TestApp, cx: &mut TestAppContext) -> Vec<String> {
    app.with(cx, |window, _| window.elements().iter().filter_map(|e| e.label().map(|l| l.to_string())).collect())
}

#[gpui_kit::test]
async fn the_window_never_asks_for_money_keys_or_ratings_and_about_says_what_the_app_is(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    let modifier = if cfg!(target_os = "macos") { "cmd" } else { "ctrl" };
    let mut said = vec![];
    for (n, page) in Page::ALL.into_iter().enumerate() {
        app.press(cx, &format!("{modifier}-{}", n + 1));
        app.frame(cx);
        assert_eq!(app.shell.read_with(cx, |shell, _| shell.page()), page);
        said.extend(spoken(&app, cx));
    }
    // An update notice says that a version is there, and nothing else (FREE-6).
    app.shell.update(cx, |shell, cx| shell.show_update_for_test("9.9.9", cx));
    app.frame(cx);
    assert_eq!(app.label(cx, "update-notice").as_deref(), Some("Version 9.9.9 is available"));
    said.extend(spoken(&app, cx));
    app.press(cx, "f1");
    said.extend(spoken(&app, cx));
    app.press(cx, "escape");

    // About: from the keyboard anywhere, and from the button in Settings.
    let dir = app.folder("beside-the-program");
    std::fs::write(dir.join("LICENSE.txt"), "GNU GENERAL PUBLIC LICENSE\nVersion 3, 29 June 2007\n").unwrap();
    std::fs::write(dir.join("THIRD-PARTY-NOTICES.txt"), "some-crate 1.0\nMIT\n").unwrap();
    app.press(cx, "shift-f1");
    assert!(app.has(cx, "about-close"), "Shift+F1 opens About");
    assert!(app.focused(cx, "about-close"));
    app.press(cx, "escape");
    assert!(!app.has(cx, "about-close"));
    // The navigation list shows the version, and its entry opens About too.
    app.click(cx, "nav-about");
    assert!(app.has(cx, "about-close"), "the version in the navigation list opens About");
    app.press(cx, "escape");
    app.press(cx, &format!("{modifier}-6"));
    app.click(cx, "settings-about");
    assert_eq!(app.label(cx, "about-name").as_deref(), Some("Lumiere Sync"));
    assert_eq!(app.label(cx, "about-version"), Some(format!("Version {}", env!("CARGO_PKG_VERSION"))));
    assert_eq!(
        app.label(cx, "about-licence").as_deref(),
        Some("Free and open-source software under the GNU GPL version 3")
    );
    assert_eq!(
        app.label(cx, "about-source").as_deref(),
        Some("Source code: https://gitea.lolumi.com/eldiren/lumiere-sync")
    );
    assert!(app.has(cx, "about-open-source"), "the source page has a button, and is opened only by it");
    said.extend(spoken(&app, cx));
    app.press(cx, "escape");

    // With the text files beside the program, each has its button.
    app.with(cx, |window, cx| {
        crate::about::open_about_with(
            crate::about::find_text(&dir, &["LICENSE.txt", "LICENSE"]),
            crate::about::find_text(&dir, &["THIRD-PARTY-NOTICES.txt"]),
            window,
            cx,
        )
    });
    app.frame(cx);
    app.click(cx, "about-licence-text");
    assert_eq!(app.label(cx, "about-text-line-0").as_deref(), Some("GNU GENERAL PUBLIC LICENSE"));
    assert!(app.focused(cx, "about-text-close"));
    said.extend(spoken(&app, cx));
    app.press(cx, "escape");
    app.click(cx, "about-notices");
    assert_eq!(app.label(cx, "about-text-line-0").as_deref(), Some("some-crate 1.0"));
    app.press(cx, "escape");
    app.press(cx, "escape");
    assert!(!app.has(cx, "about-close"));
    // Without them the buttons are not offered.
    app.with(cx, |window, cx| crate::about::open_about_with(None, None, window, cx));
    app.frame(cx);
    assert!(!app.has(cx, "about-licence-text") && !app.has(cx, "about-notices") && app.has(cx, "about-open-source"));
    app.press(cx, "escape");

    assert!(said.len() > 150, "the walk heard the pages ({})", said.len());
    let mut found: Vec<String> = said
        .iter()
        .flat_map(|text| unwanted_in(text).into_iter().map(move |word| format!("“{word}” in {text:?}")))
        .collect();
    found.sort();
    found.dedup();
    assert!(found.is_empty(), "the window says what §2.3 rules out:\n{}", found.join("\n"));
    app.finish(cx);
}
