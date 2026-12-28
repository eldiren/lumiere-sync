//! Keyboard shortcuts (UI-17). One table: the bindings are registered from it
//! and the "Keyboard shortcuts" list is drawn from it, so the two cannot differ.

use gpui_kit::{App, KeyBinding, actions};

actions!(
    lumiere,
    [
        // Everywhere.
        GoFiles,
        GoQueue,
        GoDownloads,
        GoSync,
        GoRemotes,
        GoSettings,
        GoLog,
        ShowShortcuts,
        ShowAbout,
        // Dialogs.
        DialogCancel,
        // The file lists.
        Rename,
        Delete,
        DeletePermanently,
        CopyAcross,
        MoveAcross,
        OpenSelected,
        ViewEdit,
        GoUp,
        Refresh,
        SelectAll,
        NewFolder,
        SwitchPane,
        CopyFiles,
        CutFiles,
        PasteFiles,
        CopyPath,
        Reveal,
        Properties,
        FocusPath,
        ToggleHidden,
        ChoosePlace,
        BookmarkFolder,
        ShareLink,
        ShareLinksList,
        NewTab,
        CloseTab,
        NextTab,
        PreviousTab,
        FocusFilter,
        SearchHere,
        BatchRename,
        QuickPreview,
        BrowseTogether,
        CompareFolders,
        JobMoveUp,
        JobMoveDown,
        JobLimit,
        GlobalLimits,
        JobInspect,
        GroupDownloads,
        // The queue.
        JobNext,
        JobPrevious,
        JobFirst,
        JobLast,
        JobPauseResume,
        JobCancel,
        JobRetry,
        JobRemove,
        JobMain,
        JobFailedItems,
        JobDetails,
        JobOpenFolder,
        ClearFinished,
        // The sync preview.
        PlanToLeft,
        PlanToRight,
        PlanLeaveAlone,
        PlanSynchronize,
        PlanBack,
        // The log.
        CopyLog,
    ]
);

/// Key contexts of the app's own parts.
pub const FILE_PANE: &str = "FilePane";
pub const JOB_LIST: &str = "JobList";
pub const PLAN: &str = "SyncPlan";
pub const DIALOG: &str = "LumiereDialog";
pub const LOG: &str = "LogPage";

/// One line of the shortcut list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Shortcut {
    pub group: &'static str,
    /// Keys on Windows and Linux, in the toolkit's spelling (`ctrl-shift-n`).
    pub keys: &'static str,
    /// Keys on macOS.
    pub mac_keys: &'static str,
    pub what: &'static str,
    /// Where the keys work; `None` is everywhere.
    pub context: Option<&'static str>,
}

impl Shortcut {
    /// The keys on this system.
    pub fn keys_here(&self) -> &'static str {
        if cfg!(target_os = "macos") { self.mac_keys } else { self.keys }
    }
}

macro_rules! shortcuts {
    ($( [$group:expr, $context:expr, $keys:literal, $mac:literal, $action:expr, $what:literal] )*) => {
        /// Every shortcut the app registers itself.
        pub const SHORTCUTS: &[Shortcut] = &[
            $( Shortcut { group: $group, keys: $keys, mac_keys: $mac, what: $what, context: $context } ),*
        ];

        fn bindings() -> Vec<KeyBinding> {
            let mac = cfg!(target_os = "macos");
            vec![ $( KeyBinding::new(if mac { $mac } else { $keys }, $action, $context) ),* ]
        }
    };
}

const EVERYWHERE: &str = "Everywhere";
const FILES: &str = "File lists";
const QUEUE: &str = "Queue and Downloads lists";
const SYNC: &str = "Sync preview";
const DIALOGS: &str = "Dialogs";
const LOG_GROUP: &str = "Log";

shortcuts! {
    [EVERYWHERE, None, "ctrl-1", "cmd-1", GoFiles, "Open Files"]
    [EVERYWHERE, None, "ctrl-2", "cmd-2", GoQueue, "Open Queue"]
    [EVERYWHERE, None, "ctrl-3", "cmd-3", GoDownloads, "Open Downloads"]
    [EVERYWHERE, None, "ctrl-4", "cmd-4", GoSync, "Open Sync"]
    [EVERYWHERE, None, "ctrl-5", "cmd-5", GoRemotes, "Open Remotes"]
    [EVERYWHERE, None, "ctrl-6", "cmd-6", GoSettings, "Open Settings"]
    [EVERYWHERE, None, "ctrl-7", "cmd-7", GoLog, "Open Log"]
    [EVERYWHERE, None, "f1", "f1", ShowShortcuts, "Show this list of keyboard shortcuts"]
    [EVERYWHERE, None, "shift-f1", "shift-f1", ShowAbout, "About the app: version, licence and source"]

    [FILES, Some(FILE_PANE), "tab", "tab", SwitchPane, "Move to the other file list"]
    [FILES, Some(FILE_PANE), "enter", "enter", OpenSelected, "Open the folder or file"]
    [FILES, Some(FILE_PANE), "f4", "f4", ViewEdit, "View or edit the selected file; a file of a remote is uploaded again after you save it"]
    [FILES, Some(FILE_PANE), "backspace", "backspace", GoUp, "Go to the folder above"]
    [FILES, Some(FILE_PANE), "f5", "f5", CopyAcross, "Copy the selection to the other side"]
    [FILES, Some(FILE_PANE), "f6", "f6", MoveAcross, "Move the selection to the other side"]
    [FILES, Some(FILE_PANE), "ctrl-c", "cmd-c", CopyFiles, "Copy the selection, to paste it in a file list"]
    [FILES, Some(FILE_PANE), "ctrl-x", "cmd-x", CutFiles, "Cut the selection: pasting moves it"]
    [FILES, Some(FILE_PANE), "ctrl-v", "cmd-v", PasteFiles, "Paste what was copied or cut into this folder"]
    [FILES, Some(FILE_PANE), "f2", "f2", Rename, "Rename the selected item"]
    [FILES, Some(FILE_PANE), "delete", "delete", Delete, "Delete the selection (asks first)"]
    [FILES, Some(FILE_PANE), "shift-delete", "shift-delete", DeletePermanently, "Delete without the recycle bin (asks first)"]
    [FILES, Some(FILE_PANE), "ctrl-shift-n", "cmd-shift-n", NewFolder, "Create a folder"]
    [FILES, Some(FILE_PANE), "ctrl-a", "cmd-a", SelectAll, "Select everything"]
    [FILES, Some(FILE_PANE), "ctrl-r", "cmd-r", Refresh, "Read the folder again"]
    [FILES, Some(FILE_PANE), "ctrl-l", "cmd-l", FocusPath, "Type a path"]
    [FILES, Some(FILE_PANE), "ctrl-shift-c", "cmd-shift-c", CopyPath, "Copy the path of the selection as text"]
    [FILES, Some(FILE_PANE), "ctrl-shift-r", "cmd-shift-r", Reveal, "Show the selected item in the file manager of this computer"]
    [FILES, Some(FILE_PANE), "alt-enter", "cmd-i", Properties, "Show the properties of the selected item"]
    [FILES, Some(FILE_PANE), "ctrl-h", "cmd-shift-.", ToggleHidden, "Show or hide hidden files"]
    [FILES, Some(FILE_PANE), "alt-down", "alt-down", ChoosePlace, "Choose this computer, a saved remote or a bookmark"]
    [FILES, Some(FILE_PANE), "ctrl-d", "cmd-d", BookmarkFolder, "Bookmark the folder shown, or take its bookmark away"]
    [FILES, Some(FILE_PANE), "ctrl-shift-s", "cmd-shift-s", ShareLink, "Make a share link for the selected file"]
    [FILES, Some(FILE_PANE), "ctrl-shift-k", "cmd-shift-k", ShareLinksList, "List the share links made since the app started"]
    [FILES, Some(FILE_PANE), "ctrl-t", "cmd-t", NewTab, "Open the folder in a new tab"]
    [FILES, Some(FILE_PANE), "ctrl-w", "cmd-w", CloseTab, "Close the tab"]
    [FILES, Some(FILE_PANE), "ctrl-tab", "ctrl-tab", NextTab, "Go to the next tab of this side"]
    [FILES, Some(FILE_PANE), "ctrl-shift-tab", "ctrl-shift-tab", PreviousTab, "Go to the previous tab of this side"]
    [FILES, Some(FILE_PANE), "ctrl-f", "cmd-f", FocusFilter, "Filter the list by name (* and ? allowed)"]
    [FILES, Some(FILE_PANE), "ctrl-shift-f", "cmd-shift-f", SearchHere, "Search this folder and the folders inside it"]
    [FILES, Some(FILE_PANE), "shift-f2", "shift-f2", BatchRename, "Rename the selected items by a rule"]
    [FILES, Some(FILE_PANE), "space", "space", QuickPreview, "Preview the selected text file or picture"]
    [FILES, Some(FILE_PANE), "ctrl-shift-b", "cmd-shift-b", BrowseTogether, "Turn browsing both sides together on or off"]
    [FILES, Some(FILE_PANE), "ctrl-shift-d", "cmd-shift-d", CompareFolders, "Turn marking the differences between the sides on or off"]

    [QUEUE, Some(JOB_LIST), "down", "down", JobNext, "Next job"]
    [QUEUE, Some(JOB_LIST), "up", "up", JobPrevious, "Previous job"]
    [QUEUE, Some(JOB_LIST), "home", "home", JobFirst, "First job"]
    [QUEUE, Some(JOB_LIST), "end", "end", JobLast, "Last job"]
    [QUEUE, Some(JOB_LIST), "enter", "enter", JobMain, "Answer the job's question, renew its link, or open the downloaded file"]
    [QUEUE, Some(JOB_LIST), "space", "space", JobPauseResume, "Pause or resume the selected job"]
    [QUEUE, Some(JOB_LIST), "c", "c", JobCancel, "Cancel the selected job"]
    [QUEUE, Some(JOB_LIST), "r", "r", JobRetry, "Try the selected job again"]
    [QUEUE, Some(JOB_LIST), "delete", "delete", JobRemove, "Remove the selected finished job from the list"]
    [QUEUE, Some(JOB_LIST), "f", "f", JobFailedItems, "Show or hide the items that failed"]
    [QUEUE, Some(JOB_LIST), "d", "d", JobDetails, "Show the log lines of the selected job"]
    [QUEUE, Some(JOB_LIST), "o", "o", JobOpenFolder, "Open the folder of the downloaded file"]
    [QUEUE, Some(JOB_LIST), "alt-up", "alt-up", JobMoveUp, "Move the selected job one place earlier in the queue"]
    [QUEUE, Some(JOB_LIST), "alt-down", "alt-down", JobMoveDown, "Move the selected job one place later in the queue"]
    [QUEUE, Some(JOB_LIST), "l", "l", JobLimit, "Set the speed limit of the selected job"]
    [QUEUE, Some(JOB_LIST), "shift-l", "shift-l", GlobalLimits, "Set the speed limits for everything"]
    [QUEUE, Some(JOB_LIST), "i", "i", JobInspect, "Show the transfer details of the selected job"]
    [QUEUE, Some(JOB_LIST), "g", "g", GroupDownloads, "Downloads: one list, by type, or by status"]
    [QUEUE, Some(JOB_LIST), "ctrl-shift-delete", "cmd-shift-delete", ClearFinished, "Clear all finished jobs"]

    [SYNC, Some(PLAN), "l", "l", PlanToLeft, "Selected rows: make the left side match the right"]
    [SYNC, Some(PLAN), "r", "r", PlanToRight, "Selected rows: make the right side match the left"]
    [SYNC, Some(PLAN), "n", "n", PlanLeaveAlone, "Selected rows: leave them alone"]
    [SYNC, Some(PLAN), "ctrl-enter", "cmd-enter", PlanSynchronize, "Synchronize (a safety stop still asks)"]
    [SYNC, Some(PLAN), "alt-left", "cmd-[", PlanBack, "Back to the list of sync jobs"]

    [DIALOGS, Some(DIALOG), "escape", "escape", DialogCancel, "Cancel and close"]

    [LOG_GROUP, Some(LOG), "ctrl-c", "cmd-c", CopyLog, "Copy the log lines shown"]
}

/// Keys the toolkit handles itself. They are listed for people; the app does not register them.
pub const BUILT_IN: &[(&str, &str, &str)] = &[
    (EVERYWHERE, "tab / shift-tab", "Move to the next or previous control"),
    (EVERYWHERE, "enter / space", "Press the button that has the keyboard"),
    (EVERYWHERE, "shift-f10", "Open the menu of the item that has the keyboard"),
    (EVERYWHERE, "up / down", "Move in a list, a table or a menu"),
    (FILES, "home / end / pageup / pagedown", "Move through the list"),
    (FILES, "letters", "Go to the next name that starts with what you type"),
    (SYNC, "up / down", "Choose a row"),
    (
        DIALOGS,
        "enter",
        "The safe choice: it has the keyboard when the dialog opens. Deleting is never the first choice.",
    ),
];

/// Register every shortcut of the table.
pub fn init(cx: &mut App) {
    cx.bind_keys(bindings());
}

/// `ctrl-shift-n` as people write it: `Ctrl+Shift+N`.
pub fn display(keys: &str) -> String {
    keys.split(' ')
        .map(|part| {
            if part == "/" {
                return "or".to_string();
            }
            part.split('-')
                .map(|key| match key {
                    "ctrl" => "Ctrl".to_string(),
                    "cmd" => "Cmd".to_string(),
                    "alt" => if cfg!(target_os = "macos") { "Option" } else { "Alt" }.to_string(),
                    "shift" => "Shift".to_string(),
                    "enter" => "Enter".to_string(),
                    "escape" => "Esc".to_string(),
                    "backspace" => "Backspace".to_string(),
                    "delete" => "Delete".to_string(),
                    "space" => "Space".to_string(),
                    "tab" => "Tab".to_string(),
                    "up" => "Up".to_string(),
                    "down" => "Down".to_string(),
                    "left" => "Left".to_string(),
                    "right" => "Right".to_string(),
                    "home" => "Home".to_string(),
                    "end" => "End".to_string(),
                    "pageup" => "Page Up".to_string(),
                    "pagedown" => "Page Down".to_string(),
                    "letters" => "Letters".to_string(),
                    "" => "-".to_string(),
                    k if k.len() > 1 && k.starts_with('f') && k[1..].chars().all(|c| c.is_ascii_digit()) => {
                        k.to_ascii_uppercase()
                    }
                    k => k.to_ascii_uppercase(),
                })
                .collect::<Vec<_>>()
                .join("+")
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The list as shown to people: `(group, keys, what)`, groups in table order.
pub fn listing() -> Vec<(&'static str, String, &'static str)> {
    let mut groups: Vec<&'static str> = vec![];
    for group in SHORTCUTS.iter().map(|s| s.group).chain(BUILT_IN.iter().map(|b| b.0)) {
        if !groups.contains(&group) {
            groups.push(group);
        }
    }
    let mut out = vec![];
    for group in groups {
        out.extend(SHORTCUTS.iter().filter(|s| s.group == group).map(|s| (group, display(s.keys_here()), s.what)));
        out.extend(BUILT_IN.iter().filter(|b| b.0 == group).map(|b| (group, display(b.1), b.2)));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::TestAppContext;

    #[test]
    fn keys_are_written_for_people() {
        assert_eq!(display("ctrl-shift-n"), "Ctrl+Shift+N");
        assert_eq!(display("f5"), "F5");
        assert_eq!(display("f"), "F");
        assert_eq!(display("shift-f10"), "Shift+F10");
        assert_eq!(display("tab / shift-tab"), "Tab or Shift+Tab");
        assert_eq!(display("cmd-shift-."), "Cmd+Shift+.");
        assert_eq!(display("ctrl-1"), "Ctrl+1");
    }

    #[test]
    fn no_two_shortcuts_fight_over_the_same_keys() {
        for (i, a) in SHORTCUTS.iter().enumerate() {
            for b in &SHORTCUTS[i + 1..] {
                let same_place = a.context == b.context;
                assert!(!(same_place && a.keys == b.keys), "{} and {} both use {}", a.what, b.what, a.keys);
                assert!(!(same_place && a.mac_keys == b.mac_keys), "{} and {} both use {}", a.what, b.what, a.mac_keys);
            }
            assert!(!a.what.is_empty() && !a.keys.is_empty() && !a.mac_keys.is_empty());
        }
    }

    #[gpui_kit::test]
    async fn every_listed_shortcut_is_registered_and_nothing_else(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let built = bindings();
            assert_eq!(built.len(), SHORTCUTS.len(), "one binding per line of the table");
            for (binding, shortcut) in built.iter().zip(SHORTCUTS) {
                let typed: Vec<String> =
                    binding.keystrokes().iter().map(|k| k.unparse(cx.platform_info().os)).collect();
                assert_eq!(typed.join(" "), shortcut.keys_here(), "{}", shortcut.what);
            }
            // The list people read has every line of the table, in their words.
            let listed = listing();
            for shortcut in SHORTCUTS {
                assert!(
                    listed.iter().any(|(g, k, w)| *g == shortcut.group
                        && *k == display(shortcut.keys_here())
                        && *w == shortcut.what),
                    "{} is missing from the list",
                    shortcut.what
                );
            }
            assert_eq!(listed.len(), SHORTCUTS.len() + BUILT_IN.len());
        });
    }
}
