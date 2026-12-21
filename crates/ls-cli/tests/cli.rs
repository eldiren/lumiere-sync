//! The `lsync` program run as a user would, against temporary folders.

use std::path::Path;
use std::process::{Command, Output, Stdio};

struct Env {
    dir: tempfile::TempDir,
}

impl Env {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src/sub")).unwrap();
        std::fs::create_dir_all(dir.path().join("out")).unwrap();
        std::fs::write(dir.path().join("src/a.txt"), b"alpha").unwrap();
        std::fs::write(dir.path().join("src/sub/b.bin"), vec![7u8; 300_000]).unwrap();
        Self { dir }
    }

    fn path(&self, rel: &str) -> String {
        self.dir.path().join(rel).to_string_lossy().replace('\\', "/")
    }

    /// Run without a terminal: nothing may prompt (CLI-3).
    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_lsync"))
            .args(args)
            .env("LSYNC_HOME", self.dir.path().join("home"))
            .env("LSYNC_SECRETS", "file")
            .env("LSYNC_PASSPHRASE", "test")
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }
}

fn code(o: &Output) -> i32 {
    o.status.code().unwrap_or(-1)
}

fn text(o: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr))
}

#[test]
fn copy_list_move_delete() {
    let e = Env::new();
    let o = e.run(&["cp", "-r", &e.path("src"), &format!("{}/", e.path("out"))]);
    assert_eq!(code(&o), 0, "{}", text(&o));
    assert_eq!(std::fs::read(Path::new(&e.path("out/src/sub/b.bin"))).unwrap(), vec![7u8; 300_000]);

    let o = e.run(&["ls", "-R", &e.path("out")]);
    let listing = text(&o);
    assert!(listing.contains("src/a.txt") && listing.contains("src/sub/b.bin"), "{listing}");

    // A folder needs -r.
    let o = e.run(&["cp", &e.path("src"), &format!("{}/", e.path("out"))]);
    assert_eq!(code(&o), 2, "{}", text(&o));

    // An existing file is a decision; without a terminal it is not guessed.
    let o = e.run(&["cp", &e.path("src/a.txt"), &e.path("out/src/a.txt")]);
    assert_eq!(code(&o), 1, "{}", text(&o));
    assert!(text(&o).contains("already exists"), "{}", text(&o));
    let o = e.run(&["cp", "--skip-existing", &e.path("src/a.txt"), &e.path("out/src/a.txt")]);
    assert_eq!(code(&o), 0, "{}", text(&o));

    let o = e.run(&["mv", &e.path("out/src"), &e.path("out/renamed")]);
    assert_eq!(code(&o), 0, "{}", text(&o));
    assert!(Path::new(&e.path("out/renamed/a.txt")).is_file());
    assert!(!Path::new(&e.path("out/src")).exists());

    // Deleting without --yes and without a terminal is stopped (exit 4).
    let o = e.run(&["rm", "-r", &e.path("out/renamed")]);
    assert_eq!(code(&o), 4, "{}", text(&o));
    assert!(Path::new(&e.path("out/renamed/a.txt")).is_file());
    let o = e.run(&["rm", "-r", "--permanent", "--yes", &e.path("out/renamed")]);
    assert_eq!(code(&o), 0, "{}", text(&o));
    assert!(!Path::new(&e.path("out/renamed")).exists());

    let o = e.run(&["--json", "queue"]);
    let lines: Vec<serde_json::Value> =
        String::from_utf8_lossy(&o.stdout).lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert!(lines.len() >= 4, "{lines:?}");
    assert!(lines.iter().any(|j| j["state"] == "failed"));
}

#[test]
fn remotes_settings_and_usage_errors() {
    let e = Env::new();
    let o = e.run(&["remote", "add", "stuff", "local", "--path", &e.path("src")]);
    assert_eq!(code(&o), 0, "{}", text(&o));
    let o = e.run(&["ls", "stuff:"]);
    assert!(text(&o).contains("a.txt") && text(&o).contains("sub/"), "{}", text(&o));
    let o = e.run(&["--json", "stat", "stuff:a.txt"]);
    let v: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v["size"], 5);
    let o = e.run(&["remote", "test", "stuff"]);
    assert_eq!(code(&o), 0, "{}", text(&o));
    let o = e.run(&["remote", "remove", "stuff"]);
    assert_eq!(code(&o), 0, "{}", text(&o));
    assert_ne!(code(&e.run(&["ls", "stuff:"])), 0);

    // A password is never taken from the command line; without a terminal the tool says how to supply it.
    let o = e.run(&["remote", "add", "box", "sftp", "--host", "example.invalid", "--user", "me"]);
    assert_eq!(code(&o), 0, "{}", text(&o));
    assert!(text(&o).contains("lsync remote secret box password"), "{}", text(&o));
    let remotes = std::fs::read_to_string(e.dir.path().join("home/config/remotes.toml")).unwrap();
    assert!(remotes.contains("example.invalid"));
    // The name alone is the top of a whole server: a sync asks for the folder.
    let o = e.run(&["sync", &e.path("src"), "box:", "--mode", "mirror"]);
    assert_eq!(code(&o), 2, "{}", text(&o));
    assert!(text(&o).contains("does not say which folder"), "{}", text(&o));

    assert_eq!(code(&e.run(&["config", "set", "appearance", "dark"])), 0);
    assert_eq!(String::from_utf8_lossy(&e.run(&["config", "get", "appearance"]).stdout).trim(), "dark");
    assert_eq!(code(&e.run(&["config", "set", "appearance", "purple"])), 2);
    assert_eq!(code(&e.run(&["frobnicate"])), 2);
    assert_eq!(code(&e.run(&["cp", "--connections", "99", "a", "b"])), 2);
    assert_ne!(code(&e.run(&["ls", "nosuch:"])), 0);
}

#[test]
fn imports_other_programs_connections() {
    let e = Env::new();
    let conf = e.dir.path().join("rclone.conf");
    std::fs::write(&conf, "[media]\ntype = sftp\nhost = example.org\nuser = me\n\n[gd]\ntype = drive\n").unwrap();
    let before = std::fs::read(&conf).unwrap();
    let o = e.run(&["import", "rclone", &conf.to_string_lossy()]);
    assert_eq!(code(&o), 0, "{}", text(&o));
    assert!(text(&o).contains("media") && text(&o).contains("gd"), "{}", text(&o));
    assert_eq!(std::fs::read(&conf).unwrap(), before, "the original must not change");
    assert!(text(&e.run(&["remote", "list"])).contains("media"));

    let sites = e.dir.path().join("sitemanager.xml");
    let site = "<FileZilla3><Servers><Server><Host>web.example</Host><Port>22</Port><Protocol>1</Protocol><User>me</User><Name>Web</Name>\
         <Bookmark><Name>Logs</Name><RemoteDir>1 0 3 var 3 log</RemoteDir></Bookmark></Server></Servers></FileZilla3>";
    std::fs::write(&sites, site).unwrap();
    let o = e.run(&["import", "filezilla", &sites.to_string_lossy()]);
    assert!(code(&o) == 0 && text(&o).contains("Added 1 bookmark"), "{}", text(&o));
    let o = e.run(&["import", "filezilla", &sites.to_string_lossy()]);
    assert!(text(&o).contains("Imported 0 connection") && !text(&o).contains("Added"), "{}", text(&o));
}

#[test]
fn sync_previews_guards_and_mirrors() {
    let e = Env::new();
    std::fs::write(e.dir.path().join("out/stray.txt"), b"stray").unwrap();
    let (a, b) = (e.path("src"), e.path("out"));

    // A one-off sync has no default mode.
    assert_eq!(code(&e.run(&["sync", &a, &b])), 2);

    let o = e.run(&["sync", &a, &b, "--mode", "mirror", "--dry-run"]);
    assert_eq!(code(&o), 0, "{}", text(&o));
    assert!(text(&o).contains("Nothing was changed"), "{}", text(&o));
    assert!(Path::new(&e.path("out/stray.txt")).is_file());
    assert!(!Path::new(&e.path("out/a.txt")).exists());

    // Deleting every file on a side is stopped by the guard: exit 4, nothing changed.
    let o = e.run(&["sync", &a, &b, "--mode", "mirror", "--save", "docs"]);
    assert_eq!(code(&o), 4, "{}", text(&o));
    assert!(Path::new(&e.path("out/stray.txt")).is_file());
    assert!(!Path::new(&e.path("out/a.txt")).exists());

    // Update never deletes.
    let o = e.run(&["sync", &a, &b, "--mode", "update"]);
    assert_eq!(code(&o), 0, "{}", text(&o));
    assert!(Path::new(&e.path("out/stray.txt")).is_file());
    assert_eq!(std::fs::read(e.path("out/a.txt")).unwrap(), b"alpha");

    let o = e.run(&["sync", "docs", "--yes"]);
    assert_eq!(code(&o), 0, "{}", text(&o));
    assert!(!Path::new(&e.path("out/stray.txt")).exists());
    assert_eq!(std::fs::read(e.path("out/sub/b.bin")).unwrap().len(), 300_000);

    let o = e.run(&["sync", "docs"]);
    assert!(text(&o).contains("already in sync"), "{}", text(&o));
    assert!(text(&e.run(&["jobs"])).contains("docs"));
    assert_eq!(code(&e.run(&["jobs", "remove", "docs"])), 0);
    assert_eq!(code(&e.run(&["sync", "docs"])), 2);
}
