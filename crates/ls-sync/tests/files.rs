//! The jobs file and the FreeFileSync import.

use ls_engine::Location;
use ls_sync::*;
use ls_vfs::VPath;

fn at(remote: &str, path: &str) -> Location {
    Location::new(remote, VPath::parse(path).unwrap())
}

fn rich_job() -> SyncJob {
    let mut j =
        SyncJob::new("Photos to the NAS", at("", "C:/Users/me/Pictures"), at("nas", "backup/pictures"), Mode::Mirror);
    j.description = "Nightly".into();
    j.pairs.push(FolderPair::new(at("", "D:/Raw"), at("bucket", "raw")));
    j.compare = CompareBy::Content;
    j.time_tolerance_secs = 5;
    j.ignore_one_hour_shift = true;
    j.conflicts = ConflictRule::KeepBoth;
    j.state_beside_data = true;
    j.detect_moves = false;
    j.filters = Filters {
        include: vec!["*.jpg".into(), "albums/".into()],
        exclude: vec!["*.tmp".into()],
        min_size: Some(1),
        max_size: Some(5_000_000_000),
        newer_than: Some(TimeRule::Days(30)),
        older_than: Some(TimeRule::UnixMs(1_800_000_000_000)),
    };
    j.deleted = DeletionPolicy::Versioning {
        folder: at("nas", "backup/versions"),
        keep: Retention { max_age_days: Some(90), min_count: Some(2), max_count: None },
    };
    j.guard = GuardLimits { max_delete_percent: 20, max_delete_count: 50, stop_on_empty_root: true };
    j.automation = Automation {
        enabled: true,
        run_missed: false,
        triggers: vec![
            Trigger::Daily { at: TimeOfDay::new(2, 30) },
            Trigger::Weekly { days: vec![Weekday::Sat, Weekday::Sun], at: TimeOfDay::new(12, 0) },
            Trigger::Interval { every_secs: 900 },
            Trigger::OnChange { settle_secs: 20 },
        ],
    };
    j
}

#[test]
fn jobs_file_roundtrips_through_toml() {
    let custom = SyncJob::new(
        "Custom",
        at("a", "x"),
        at("b", "y"),
        Mode::Custom(CustomActions {
            left_only: Direction::Right,
            right_only: Direction::None,
            left_newer: Direction::Right,
            right_newer: Direction::Left,
            different: Direction::None,
        }),
    );
    let plain = SyncJob::new("Plain", at("", "home/me/docs"), at("s3", "docs"), Mode::TwoWay);
    let jobs = Jobs { version: JOBS_VERSION, jobs: vec![rich_job(), custom, plain] };
    let text = jobs.to_toml().unwrap();
    assert!(text.contains("version = 1") && text.contains("[[job]]"), "{text}");
    assert!(text.contains("mode = \"mirror\"") && text.contains("compare = \"content\""), "{text}");
    assert_eq!(Jobs::parse(&text).unwrap(), jobs, "{text}");
    for j in &jobs.jobs {
        j.validate().unwrap();
    }
}

#[test]
fn a_hand_written_job_needs_only_the_essentials() {
    let text = r#"
        version = 1

        [[job]]
        name = "Documents"
        mode = "update"

        [[job.pairs]]
        left = { remote = "", path = "home/me/Documents" }
        right = { remote = "backup", path = "docs" }
    "#;
    let jobs = Jobs::parse(text).unwrap();
    let j = jobs.find("documents").unwrap();
    assert_eq!(j.mode, Mode::Update);
    assert_eq!((j.compare, j.time_tolerance_secs, j.ignore_one_hour_shift), (CompareBy::TimeAndSize, 2, false));
    assert_eq!((j.deleted.clone(), j.conflicts), (DeletionPolicy::RecycleBin, ConflictRule::Ask));
    assert_eq!(j.guard, GuardLimits { max_delete_percent: 50, max_delete_count: 1000, stop_on_empty_root: true });
    assert!(j.detect_moves && j.substitute_illegal_names && !j.state_beside_data && !j.automation.enabled);
    assert_eq!(Jobs::parse("").unwrap(), Jobs::default());
    assert!(Jobs::parse("version = \"one\"").is_err());
}

#[test]
fn a_newer_jobs_file_is_refused_and_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config").join("jobs.toml");
    assert_eq!(Jobs::load(&path).unwrap(), Jobs::default(), "a missing file is an empty list");

    let mut jobs = Jobs::default();
    jobs.upsert(rich_job());
    jobs.save(&path).unwrap();
    let mut renamed = rich_job();
    renamed.mode = Mode::Update;
    jobs.upsert(renamed);
    jobs.upsert(SyncJob::new("Second", at("a", "x"), at("b", "y"), Mode::TwoWay));
    jobs.save(&path).unwrap();
    let loaded = Jobs::load(&path).unwrap();
    assert_eq!(loaded.jobs.len(), 2);
    assert_eq!(loaded.find("Photos to the NAS").unwrap().mode, Mode::Update);
    assert!(jobs.remove("Second") && !jobs.remove("Second"));
    let leftovers: Vec<_> = std::fs::read_dir(path.parent().unwrap()).unwrap().collect();
    assert_eq!(leftovers.len(), 1, "no temporary file is left behind");

    let newer = "version = 99\n\n[[job]]\nname = \"From the future\"\nsomething-new = true\n";
    std::fs::write(&path, newer).unwrap();
    let err = Jobs::load(&path).unwrap_err();
    assert!(err.to_string().contains("newer version"), "{err}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), newer);
}

#[test]
fn unusable_jobs_are_explained() {
    let overlap = SyncJob::new("Overlap", at("a", "data"), at("a", "data/sub"), Mode::Mirror);
    assert!(overlap.validate().unwrap_err().to_string().contains("overlap"));
    let mut bad_filter = SyncJob::new("Filter", at("a", "x"), at("b", "x"), Mode::Mirror);
    bad_filter.filters.exclude = vec!["[".into()];
    assert!(bad_filter.validate().unwrap_err().to_string().contains("not a valid pattern"));
    let mut no_pairs = SyncJob::new("Empty", at("a", "x"), at("b", "x"), Mode::Mirror);
    no_pairs.pairs.clear();
    assert!(no_pairs.validate().is_err());
    // The same path on two different remotes is fine.
    SyncJob::new("Same path", at("a", "data"), at("b", "data"), Mode::Mirror).validate().unwrap();
}

const FFS_GUI: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<FreeFileSync XmlType="GUI" XmlFormat="23">
    <Notes>Weekly backup of my documents</Notes>
    <Compare>
        <Variant>TimeAndSize</Variant>
        <Symlinks>Exclude</Symlinks>
        <IgnoreTimeShift>1</IgnoreTimeShift>
    </Compare>
    <Synchronize>
        <Differences LeftOnly="right" LeftNewer="right" RightNewer="right" RightOnly="right"/>
        <DeletionPolicy>Versioning</DeletionPolicy>
        <VersioningFolder Style="TimeStamp-File" MaxAge="30" MinCount="2">E:\Versions</VersioningFolder>
    </Synchronize>
    <Filter>
        <Include>
            <Item>*</Item>
        </Include>
        <Exclude>
            <Item>\System Volume Information\</Item>
            <Item>*\thumbs.db</Item>
            <Item>*.tmp</Item>
        </Exclude>
        <SizeMin Unit="KB">4</SizeMin>
        <SizeMax Unit="None">0</SizeMax>
        <TimeSpan Type="x-days">14</TimeSpan>
    </Filter>
    <FolderPairs>
        <Pair>
            <Left>C:\Users\me\Documents</Left>
            <Right>E:\Backup\Documents</Right>
        </Pair>
        <Pair>
            <Left>C:\Users\me\Pictures</Left>
            <Right>sftp://alice@nas.example.org:2222/volume1/pictures|chan=4|pass64=c2VjcmV0</Right>
            <Synchronize>
                <Changes>
                    <Left Create="right" Update="right" Delete="right"/>
                    <Right Create="left" Update="left" Delete="left"/>
                </Changes>
                <DeletionPolicy>RecycleBin</DeletionPolicy>
                <VersioningFolder Style="Replace"/>
            </Synchronize>
            <Filter>
                <Include>
                    <Item>*</Item>
                </Include>
                <Exclude>
                    <Item>*.raw</Item>
                </Exclude>
                <SizeMin Unit="None">0</SizeMin>
                <SizeMax Unit="None">0</SizeMax>
                <TimeSpan Type="None">0</TimeSpan>
            </Filter>
        </Pair>
        <Pair>
            <Left>%UserProfile%\Music</Left>
            <Right>E:\Backup\Music</Right>
        </Pair>
    </FolderPairs>
    <Errors Ignore="true" Retry="3" Delay="5"/>
    <PostSyncCommand Condition="Completion">shutdown /s</PostSyncCommand>
    <LogFolder/>
    <EmailNotification Condition="Always"/>
    <GridViewType>Action</GridViewType>
    <SomethingNew Enabled="true"/>
</FreeFileSync>
"#;

#[test]
fn imports_a_freefilesync_gui_job() {
    let out = import_ffs(FFS_GUI, "Documents").unwrap();
    assert_eq!(out.jobs.len(), 2, "{:#?}", out.notes);
    let main = &out.jobs[0];
    assert_eq!(main.name, "Documents");
    assert_eq!(main.description, "Weekly backup of my documents");
    assert_eq!((main.mode, main.compare, main.ignore_one_hour_shift), (Mode::Mirror, CompareBy::TimeAndSize, true));
    assert_eq!(main.pairs, [FolderPair::new(at("", "C:/Users/me/Documents"), at("", "E:/Backup/Documents"))]);
    assert_eq!(
        main.deleted,
        DeletionPolicy::Versioning {
            folder: at("", "E:/Versions"),
            keep: Retention { max_age_days: Some(30), min_count: Some(2), max_count: None }
        }
    );
    assert!(main.filters.include.is_empty(), "\"*\" means everything");
    assert_eq!(main.filters.exclude, ["/System Volume Information/", "*/thumbs.db", "*.tmp"]);
    assert_eq!((main.filters.min_size, main.filters.max_size), (Some(4096), None));
    assert_eq!(main.filters.newer_than, Some(TimeRule::Days(14)));
    main.validate().unwrap();
    // The imported filters behave like the originals.
    let f = FilterSet::compile(&main.filters, 0).unwrap();
    assert!(!f.matches("System Volume Information/x", false, 5000, None));
    assert!(!f.matches("a/Thumbs.db", false, 5000, None));
    assert!(f.matches("a/report.docx", false, 5000, None));

    // The pair with its own settings became a job of its own, and needs a remote.
    let own = &out.jobs[1];
    assert_eq!(own.name, "Documents (2)");
    assert_eq!((own.mode, own.deleted.clone()), (Mode::TwoWay, DeletionPolicy::RecycleBin));
    assert_eq!(own.pairs, [FolderPair::new(at("", "C:/Users/me/Pictures"), at("nas.example.org", "volume1/pictures"))]);
    assert_eq!(own.filters.exclude, ["/System Volume Information/", "*/thumbs.db", "*.tmp", "*.raw"]);
    assert_eq!(
        out.remotes_needed,
        [RemoteNeeded {
            name: "nas.example.org".into(),
            scheme: "sftp".into(),
            host: "nas.example.org".into(),
            port: Some(2222),
            user: Some("alice".into()),
            path: "/volume1/pictures".into(),
            had_saved_password: true,
        }]
    );

    // Nothing is dropped silently.
    let notes = out.notes.join("\n");
    for expected in [
        "create a SFTP remote named \"nas.example.org\" for alice@nas.example.org:2222 (folder /volume1/pictures)",
        "password saved for nas.example.org was not imported",
        "placeholder between % signs",
        "Folder pair 3 was not imported",
        "Folder pair 2 has its own settings",
        "ignore errors",
        "retry count",
        "shutdown /s",
        "\"SomethingNew\" was not imported",
    ] {
        assert!(notes.contains(expected), "missing note about {expected:?} in:\n{notes}");
    }
    assert!(!notes.contains("c2VjcmV0") && !notes.contains("pass64"), "the saved password never appears");
}

const FFS_BATCH_OLD: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<FreeFileSync XmlType="BATCH" XmlFormat="17">
    <Compare>
        <Variant>Content</Variant>
        <Symlinks>Follow</Symlinks>
        <IgnoreTimeShift>1, 2</IgnoreTimeShift>
    </Compare>
    <Synchronize>
        <Variant>Custom</Variant>
        <CustomDirections>
            <LeftOnly>right</LeftOnly>
            <RightOnly>none</RightOnly>
            <LeftNewer>right</LeftNewer>
            <RightNewer>left</RightNewer>
            <Different>none</Different>
            <Conflict>left</Conflict>
        </CustomDirections>
        <DetectMovedFiles>false</DetectMovedFiles>
        <DeletionPolicy>Permanent</DeletionPolicy>
        <VersioningFolder Style="Replace"/>
    </Synchronize>
    <Filter>
        <Include><Item>*.docx</Item><Item>\reports\</Item></Include>
        <Exclude/>
        <SizeMin Unit="None">0</SizeMin>
        <SizeMax Unit="MB">2</SizeMax>
        <TimeSpan Type="Month">0</TimeSpan>
    </Filter>
    <FolderPairs>
        <Pair>
            <Left>/home/me/work</Left>
            <Right>ftp://files.example.com/pub/work</Right>
        </Pair>
        <Pair>
            <Left>gdrive:/me@example.com/Work</Left>
            <Right>/mnt/backup/work</Right>
        </Pair>
    </FolderPairs>
    <Batch>
        <ProgressDialog Minimized="true" AutoClose="true"/>
        <ErrorDialog>Cancel</ErrorDialog>
        <PostSyncAction>Shutdown</PostSyncAction>
    </Batch>
</FreeFileSync>
"#;

#[test]
fn imports_an_older_batch_file() {
    let out = import_ffs(FFS_BATCH_OLD, "Work").unwrap();
    assert_eq!(out.jobs.len(), 1);
    let j = &out.jobs[0];
    assert_eq!(
        j.mode,
        Mode::Custom(CustomActions {
            left_only: Direction::Right,
            right_only: Direction::None,
            left_newer: Direction::Right,
            right_newer: Direction::Left,
            different: Direction::None,
        })
    );
    assert_eq!((j.compare, j.deleted.clone(), j.detect_moves), (CompareBy::Content, DeletionPolicy::Permanent, false));
    assert!(j.ignore_one_hour_shift);
    assert_eq!(j.filters.include, ["*.docx", "/reports/"]);
    assert_eq!((j.filters.max_size, j.filters.newer_than), (Some(2 * 1024 * 1024), None));
    assert_eq!(j.pairs, [FolderPair::new(at("", "home/me/work"), at("files.example.com", "pub/work"))]);
    assert_eq!(out.remotes_needed.len(), 1);
    assert_eq!((out.remotes_needed[0].scheme.as_str(), out.remotes_needed[0].user.clone()), ("ftp", None));
    assert!(!out.remotes_needed[0].had_saved_password);
    let notes = out.notes.join("\n");
    for expected in [
        "symbolic links",
        "time shift of 2 hours",
        "resolved conflicts in a fixed direction",
        "date filter \"Month\"",
        "\"gdrive:\" storage",
        "Folder pair 2 was not imported",
        "create a FTP remote named \"files.example.com\"",
        "\"Shutdown\"",
        "\"Cancel\"",
    ] {
        assert!(notes.contains(expected), "missing note about {expected:?} in:\n{notes}");
    }
}

#[test]
fn import_rejects_what_is_not_a_job_file() {
    let settings = r#"<?xml version="1.0"?><FreeFileSync XmlType="GLOBAL" XmlFormat="28"/>"#;
    assert!(import_ffs(settings, "x").unwrap_err().to_string().contains("program settings"));
    assert!(matches!(import_ffs("<html/>", "x"), Err(SyncError::Import(_))));
    assert!(matches!(import_ffs("not xml at all", "x"), Err(SyncError::Import(_))));
    // Entity tricks are not expanded.
    let dtd = r#"<?xml version="1.0"?><!DOCTYPE x [<!ENTITY a "aaaa">]><FreeFileSync XmlType="GUI"/>"#;
    assert!(import_ffs(dtd, "x").is_err());

    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("Nightly backup.ffs_batch");
    std::fs::write(&file, format!("\u{feff}{FFS_BATCH_OLD}")).unwrap();
    let out = import_ffs_file(&file).unwrap();
    assert_eq!(out.jobs[0].name, "Nightly backup");
    assert!(import_ffs_file(&dir.path().join("missing.ffs_gui")).is_err());

    let empty = r#"<FreeFileSync XmlType="GUI" XmlFormat="23"><FolderPairs/></FreeFileSync>"#;
    let out = import_ffs(empty, "x").unwrap();
    assert!(out.jobs.is_empty() && out.notes.iter().any(|n| n.contains("no folder pairs")));
}
