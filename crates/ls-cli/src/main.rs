//! `lsync`: the Lumiere Sync command line (spec §9).
//!
//! Exit codes (CLI-2): 0 success, 1 partial failure, 2 usage,
//! 3 connection or authentication, 4 stopped by a safety guard.

mod ext;
mod run;
mod sync_cmd;

use clap::{Args, Parser, Subcommand};
use futures::StreamExt;
use ls_config::{
    FtpSecurityKind, Paths, Remote, RemoteKind, Remotes, SecretStore, Settings, SftpAuthKind, StorjMode,
    open_secret_store, parse_size, remote_key,
};
use ls_engine::*;
use ls_ipc::{Client, Command as Ipc, Headless, Session};
use ls_remotes::{ConfigResolver, Prompter, engine_settings, job_options};
use ls_vfs::{DynBackend, Entry, ErrorKind, stat_opt};
use std::io::{IsTerminal, Read, Write};
use std::sync::Arc;

pub struct CliError {
    pub code: i32,
    pub message: String,
}

impl CliError {
    pub fn new(code: i32, message: impl Into<String>) -> Self {
        Self { code, message: message.into() }
    }
    fn usage(message: impl Into<String>) -> Self {
        Self::new(2, message)
    }
}

impl From<ls_vfs::Error> for CliError {
    fn from(e: ls_vfs::Error) -> Self {
        let code = match e.kind {
            ErrorKind::Auth | ErrorKind::Untrusted | ErrorKind::Transient | ErrorKind::Throttled => 3,
            ErrorKind::InvalidPath => 2,
            ErrorKind::Cancelled => 130,
            _ => 1,
        };
        Self::new(code, e.to_string())
    }
}

impl From<ls_config::ConfigError> for CliError {
    fn from(e: ls_config::ConfigError) -> Self {
        Self::new(1, e.to_string())
    }
}

type Res<T> = Result<T, CliError>;

pub fn human(n: u64) -> String {
    const U: [&str; 5] = ["bytes", "KiB", "MiB", "GiB", "TiB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 { format!("{n} bytes") } else { format!("{v:.1} {}", U[i]) }
}

#[derive(Parser)]
#[command(name = "lsync", version, about = "Lumiere Sync: transfer, download and synchronize files", long_about = None)]
struct Cli {
    /// Print one JSON document per line instead of text
    #[arg(long, global = true)]
    json: bool,
    /// Answer yes to confirmations (needed for destructive actions without a terminal)
    #[arg(long, short = 'y', global = true)]
    yes: bool,
    /// Print errors only
    #[arg(long, short = 'q', global = true)]
    quiet: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Args, Default)]
struct TransferFlags {
    /// Connections per file (1-32)
    #[arg(long)]
    connections: Option<usize>,
    /// Speed limit, e.g. 20M (bytes per second)
    #[arg(long)]
    limit: Option<String>,
    /// Read the destination back and compare it with the source
    #[arg(long)]
    verify: bool,
    /// Replace files that already exist
    #[arg(long, group = "conflict")]
    overwrite: bool,
    /// Replace only files that are older than the source
    #[arg(long, group = "conflict")]
    update: bool,
    /// Leave files that already exist
    #[arg(long, group = "conflict")]
    skip_existing: bool,
    /// Keep both: save the new file under a numbered name
    #[arg(long, group = "conflict")]
    rename: bool,
}

#[derive(Subcommand)]
enum Cmd {
    /// Copy files or folders. Paths are local or remote:path
    Cp {
        #[arg(required = true, num_args = 2..)]
        paths: Vec<String>,
        /// Copy folders and everything in them
        #[arg(short = 'r', long)]
        recursive: bool,
        #[command(flatten)]
        flags: TransferFlags,
    },
    /// Move or rename; works the same on every kind of storage
    Mv {
        #[arg(required = true, num_args = 2..)]
        paths: Vec<String>,
        #[command(flatten)]
        flags: TransferFlags,
    },
    /// List a folder
    Ls {
        path: String,
        /// Sizes and dates
        #[arg(short = 'l', long)]
        long: bool,
        /// Everything beneath it
        #[arg(short = 'R', long)]
        recursive: bool,
    },
    /// Delete files or folders
    Rm {
        #[arg(required = true)]
        paths: Vec<String>,
        #[arg(short = 'r', long)]
        recursive: bool,
        /// Skip the recycle bin on local disks
        #[arg(long)]
        permanent: bool,
    },
    /// Create a folder
    Mkdir { path: String },
    /// Show details of one file or folder
    Stat { path: String },
    /// Download a link over several connections
    Get {
        url: String,
        /// File or folder to save to (default: the current folder)
        #[arg(short = 'o', long)]
        output: Option<String>,
        /// Extra request header, "Name: value" (repeatable)
        #[arg(long = "header", short = 'H')]
        headers: Vec<String>,
        #[arg(long)]
        referer: Option<String>,
        #[arg(long)]
        user_agent: Option<String>,
        /// User name; the password comes from LSYNC_HTTP_PASSWORD or a prompt
        #[arg(long)]
        user: Option<String>,
        /// Read a Cookie header value from standard input
        #[arg(long)]
        cookies_stdin: bool,
        #[command(flatten)]
        flags: TransferFlags,
    },
    /// Create a time-limited public link
    ///
    /// On Storj with an access grant, this gives Storj's link service permission to read this one
    /// file until the link expires, and the key that decrypts the file's folder.
    Share {
        path: String,
        /// How long the link works, e.g. 1h, 7d
        #[arg(long, default_value = "24h")]
        expires: String,
    },
    /// Show and control the transfer queue
    Queue {
        #[command(subcommand)]
        cmd: Option<QueueCmd>,
    },
    /// Continue paused or interrupted work
    Resume {
        /// Job number (default: everything that can continue)
        id: Option<JobId>,
        /// Undo an interrupted move instead of finishing it
        #[arg(long)]
        roll_back: bool,
    },
    /// Manage saved connections
    Remote {
        #[command(subcommand)]
        cmd: RemoteCmd,
    },
    /// Import connections from another program
    Import {
        /// rclone, filezilla or ffs (FreeFileSync)
        from: String,
        /// File to read (default: that program's usual location)
        path: Option<String>,
    },
    /// Synchronize two folders, or run a saved sync job
    Sync(sync_cmd::SyncArgs),
    /// Saved sync jobs
    Jobs {
        #[command(subcommand)]
        cmd: Option<sync_cmd::JobsCmd>,
    },
    /// Connect the browser extension to this installation
    Extension {
        #[command(subcommand)]
        cmd: ExtensionCmd,
    },
    /// Read or change settings
    Config {
        #[command(subcommand)]
        cmd: ConfigCmd,
    },
}

#[derive(Subcommand)]
enum ExtensionCmd {
    /// Let the browser extension reach this installation (Chrome, Edge, Chromium, Firefox)
    Register,
    /// Remove that registration
    Unregister,
    /// Show which browsers are set up
    Status,
}

#[derive(Subcommand)]
enum QueueCmd {
    /// List jobs (the default)
    List,
    /// Show one job and its failed items
    Show {
        id: JobId,
    },
    Pause {
        id: JobId,
    },
    Resume {
        id: JobId,
    },
    Cancel {
        id: JobId,
    },
    /// Queue failed items again
    Retry {
        id: JobId,
    },
    /// Forget a job that is not running
    Remove {
        id: JobId,
    },
    /// Forget all finished jobs
    Clear,
}

#[derive(Subcommand)]
enum RemoteCmd {
    /// Add or replace a connection
    Add(Box<RemoteAdd>),
    List,
    /// Connect and list the top folder
    Test {
        name: String,
    },
    Remove {
        name: String,
    },
    /// Store a password or key in the keychain (read from a prompt or standard input)
    Secret {
        name: String,
        /// password, key_passphrase, secret_key, session_token, access_grant or gateway_secret_key
        field: String,
    },
}

#[derive(Args)]
struct RemoteAdd {
    name: String,
    /// local, sftp, ftp, s3 or storj
    kind: String,
    #[arg(long)]
    host: Option<String>,
    #[arg(long)]
    port: Option<u16>,
    #[arg(long)]
    user: Option<String>,
    /// SFTP sign-in: password, key-file, agent or keyboard-interactive
    #[arg(long)]
    auth: Option<String>,
    #[arg(long)]
    key_file: Option<String>,
    /// SFTP and FTP: folder to show first (the server's own choice if left out); paths start at / either way
    #[arg(long)]
    root: Option<String>,
    /// SFTP jump host (user@host[:port] or an ~/.ssh/config name)
    #[arg(long)]
    proxy_jump: Option<String>,
    /// FTP: explicit-tls (default), implicit-tls or plain
    #[arg(long)]
    security: Option<String>,
    /// S3: aws, storj-gateway, backblaze-b2, cloudflare-r2, wasabi, minio or custom
    #[arg(long)]
    provider: Option<String>,
    #[arg(long)]
    endpoint: Option<String>,
    #[arg(long)]
    region: Option<String>,
    #[arg(long)]
    access_key: Option<String>,
    #[arg(long)]
    bucket: Option<String>,
    #[arg(long)]
    prefix: Option<String>,
    /// Storj: native, gateway or automatic
    #[arg(long)]
    mode: Option<String>,
    #[arg(long)]
    gateway_endpoint: Option<String>,
    #[arg(long)]
    gateway_access_key: Option<String>,
    /// local: the folder
    #[arg(long)]
    path: Option<String>,
    /// Limit on simultaneous connections to this remote
    #[arg(long)]
    max_connections: Option<usize>,
}

#[derive(Subcommand)]
enum ConfigCmd {
    /// Print one setting, e.g. appearance
    Get { key: String },
    /// Change one setting, e.g. `appearance dark` or `transfers.limit_down_bps 20M`
    Set { key: String, value: String },
    /// Print every setting
    List,
    /// Print where configuration and the journal are kept
    Path,
}

pub struct Ctx {
    pub paths: Paths,
    pub json: bool,
    pub yes: bool,
    pub quiet: bool,
    pub tty_in: bool,
    pub tty_err: bool,
}

struct TermPrompt {
    tty: bool,
}

impl Prompter for TermPrompt {
    fn trust_host(&self, host: &str, key_type: &str, fingerprint: &str) -> bool {
        if !self.tty {
            eprintln!(
                "The server {host} is not known yet ({key_type} key {fingerprint}). Connect once from a terminal to confirm it."
            );
            return false;
        }
        eprintln!("\nThe server {host} is not known yet.\n  {key_type} key fingerprint: {fingerprint}");
        eprintln!("Compare it with the fingerprint from the server's administrator before trusting it.");
        eprint!("Trust this server and remember it? [y/N] ");
        let _ = std::io::stderr().flush();
        let mut s = String::new();
        std::io::stdin().read_line(&mut s).is_ok() && s.trim().eq_ignore_ascii_case("y")
    }
    fn ask(&self, prompt: &str, echo: bool) -> Option<String> {
        if !self.tty {
            return None;
        }
        if echo {
            eprint!("{prompt}: ");
            let _ = std::io::stderr().flush();
            let mut s = String::new();
            std::io::stdin().read_line(&mut s).ok()?;
            Some(s.trim_end_matches(['\r', '\n']).to_string())
        } else {
            rpassword::prompt_password(format!("{prompt}: ")).ok()
        }
    }
}

fn now_slot() -> (u8, u16) {
    use chrono::{Datelike, Timelike};
    let n = chrono::Local::now();
    (n.weekday().num_days_from_monday() as u8, (n.hour() * 60 + n.minute()) as u16)
}

impl Ctx {
    fn secrets(&self) -> Res<Arc<dyn SecretStore>> {
        Ok(open_secret_store(&self.paths, None)?)
    }

    fn resolver(&self) -> Res<Arc<ConfigResolver>> {
        Ok(Arc::new(ConfigResolver::new(
            self.paths.clone(),
            self.secrets()?,
            Arc::new(TermPrompt { tty: self.tty_in }),
        )))
    }

    async fn session(&self) -> Res<Session> {
        let resolver = self.resolver()?;
        let paths = self.paths.clone();
        Ok(Session::open(&self.paths, Arc::new(Headless), move || {
            let settings = Settings::load(&paths).unwrap_or_default();
            let remotes = Remotes::load(&paths).unwrap_or_default();
            Engine::open(
                Journal::open(&paths.journal_file())?,
                resolver,
                engine_settings(&settings, &remotes, now_slot()),
            )
        })
        .await?)
    }

    /// A backend for browsing commands.
    async fn backend(&self, remote: &str) -> Res<DynBackend> {
        use ls_engine::Resolver;
        Ok(self.resolver()?.backend(remote).await?)
    }

    fn options(&self, f: &TransferFlags) -> Res<JobOptions> {
        let settings = Settings::load(&self.paths)?;
        let mut o = job_options(&settings);
        if f.overwrite {
            o.conflict = ConflictPolicy::Overwrite;
        } else if f.update {
            o.conflict = ConflictPolicy::OverwriteIfNewer;
        } else if f.skip_existing {
            o.conflict = ConflictPolicy::Skip;
        } else if f.rename {
            o.conflict = ConflictPolicy::Rename;
        }
        if f.verify {
            o.verify = VerifyMode::ReadBack;
        }
        if let Some(c) = f.connections {
            if !(1..=32).contains(&c) {
                return Err(CliError::usage("--connections must be between 1 and 32"));
            }
            o.max_connections = Some(c);
        }
        if let Some(l) = &f.limit {
            o.limit_bps = parse_size(l)
                .ok_or_else(|| CliError::usage(format!("--limit {l}: use a number such as 500k or 20M")))?;
        }
        o.assume_yes = self.yes;
        o.non_interactive = !self.tty_in;
        Ok(o)
    }
}

pub fn parse_loc(s: &str) -> Res<Location> {
    Ok(Location::parse(s)?)
}

fn looks_like_folder(s: &str) -> bool {
    s.ends_with('/') || s.ends_with('\\') || s.ends_with(':')
}

/// `cp a b`: into `b` when it is a folder, otherwise saved as `b`.
async fn destination(ctx: &Ctx, raw: &str, sources: usize) -> Res<Dest> {
    let loc = parse_loc(raw)?;
    if looks_like_folder(raw) || loc.path.is_root() {
        return Ok(Dest::Into(loc));
    }
    let b = ctx.backend(&loc.remote).await?;
    match stat_opt(b.as_ref(), &loc.path).await? {
        Some(e) if e.is_dir() => Ok(Dest::Into(loc)),
        _ if sources == 1 => Ok(Dest::Exact(loc)),
        _ => Err(CliError::usage(format!("{raw} is not a folder; several items need a folder to go into"))),
    }
}

async fn submit_and_follow(ctx: &Ctx, spec: JobSpec) -> Res<i32> {
    let session = ctx.session().await?;
    let id = session.submit(spec).await?;
    let code = run::follow(ctx, &session, &[id]).await;
    // An interrupted run keeps its work resumable instead of waiting for it.
    session.close(matches!(code, Ok(130))).await;
    code
}

async fn cmd_copy_move(
    ctx: &Ctx,
    paths: Vec<String>,
    recursive: bool,
    flags: TransferFlags,
    is_move: bool,
) -> Res<i32> {
    let (dst_raw, src_raw) = paths.split_last().ok_or_else(|| CliError::usage("give a source and a destination"))?;
    // Check the options before touching anything.
    let options = ctx.options(&flags)?;
    let mut sources = vec![];
    for s in src_raw {
        let loc = parse_loc(s)?;
        let b = ctx.backend(&loc.remote).await?;
        let e = b.stat(&loc.path).await.map_err(|e| CliError::new(1, format!("{s}: {e}")))?;
        if e.is_dir() && !recursive && !is_move {
            return Err(CliError::usage(format!("{s} is a folder; add -r to copy it with everything in it")));
        }
        sources.push(loc);
    }
    let dest = destination(ctx, dst_raw, sources.len()).await?;
    let mut spec = if is_move { JobSpec::mv(sources, dest) } else { JobSpec::copy(sources, dest) };
    spec.options = options;
    submit_and_follow(ctx, spec).await
}

fn entry_json(e: &Entry) -> serde_json::Value {
    serde_json::json!({
        "path": e.path.as_str(), "name": e.name(), "dir": e.is_dir(), "size": e.size,
        "mtime_ms": e.mtime_ms, "etag": e.etag, "content_type": e.content_type,
    })
}

fn date(ms: Option<i64>) -> String {
    ms.and_then(chrono::DateTime::from_timestamp_millis)
        .map(|t| t.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M:%S").to_string())
        .unwrap_or_else(|| "-".into())
}

async fn cmd_ls(ctx: &Ctx, path: &str, long: bool, recursive: bool) -> Res<i32> {
    let loc = parse_loc(path)?;
    let b = ctx.backend(&loc.remote).await?;
    let mut stream = b.list(&loc.path, recursive);
    let mut all: Vec<Entry> = vec![];
    while let Some(batch) = stream.next().await {
        all.extend(batch?);
    }
    all.sort_by(|a, b| a.path.cmp(&b.path));
    let out = std::io::stdout();
    let mut out = out.lock();
    for e in &all {
        let shown = if recursive {
            e.path
                .strip_prefix(&loc.path)
                .map(|p| p.as_str().to_string())
                .unwrap_or_else(|| e.path.as_str().to_string())
        } else {
            e.name().to_string()
        };
        let shown = if e.is_dir() { format!("{shown}/") } else { shown };
        let line = if ctx.json {
            entry_json(e).to_string()
        } else if long {
            let size = if e.is_dir() { "-".to_string() } else { e.size.to_string() };
            format!("{size:>14}  {}  {shown}", date(e.mtime_ms))
        } else {
            shown
        };
        // A closed pipe (`lsync ls | head`) is not an error.
        if writeln!(out, "{line}").is_err() {
            break;
        }
    }
    Ok(0)
}

async fn cmd_stat(ctx: &Ctx, path: &str) -> Res<i32> {
    let loc = parse_loc(path)?;
    let b = ctx.backend(&loc.remote).await?;
    let e = b.stat(&loc.path).await?;
    if ctx.json {
        println!("{}", entry_json(&e));
        return Ok(0);
    }
    println!("{loc}");
    println!(
        "  kind:      {}",
        if e.is_dir() {
            "folder"
        } else if e.is_file() {
            "file"
        } else {
            "link"
        }
    );
    if e.is_file() {
        println!("  size:      {} ({} bytes)", human(e.size), e.size);
    }
    println!("  modified:  {}", date(e.mtime_ms));
    if let Some(t) = &e.content_type {
        println!("  type:      {t}");
    }
    if let Some(c) = &e.checksum {
        println!("  checksum:  {:?} {}", c.kind, c.hex);
    }
    if let Some(v) = &e.version_id {
        println!("  version:   {v}");
    }
    for (k, v) in &e.metadata {
        println!("  meta {k}: {v}");
    }
    println!("  storage:   {}", b.display_name());
    Ok(0)
}

async fn cmd_rm(ctx: &Ctx, paths: Vec<String>, recursive: bool, permanent: bool) -> Res<i32> {
    let mut sources = vec![];
    let mut permanent_anyway = false;
    for p in &paths {
        let loc = parse_loc(p)?;
        let b = ctx.backend(&loc.remote).await?;
        let e = b.stat(&loc.path).await.map_err(|e| CliError::new(1, format!("{p}: {e}")))?;
        if e.is_dir() && !recursive {
            return Err(CliError::usage(format!("{p} is a folder; add -r to delete it with everything in it")));
        }
        permanent_anyway |= permanent || !b.capabilities().trash;
        sources.push(loc);
    }
    // VFS-4 / CLI-3: say when deletion cannot be undone, and never assume consent.
    if !ctx.yes {
        let what = if permanent_anyway { "This permanently deletes" } else { "This moves to the recycle bin:" };
        if !ctx.tty_in {
            return Err(CliError::new(4, format!("{what} {} item(s). Pass --yes to confirm.", sources.len())));
        }
        eprintln!("{what} {}", paths.join(", "));
        eprint!("Continue? [y/N] ");
        let _ = std::io::stderr().flush();
        let mut s = String::new();
        if std::io::stdin().read_line(&mut s).is_err() || !s.trim().eq_ignore_ascii_case("y") {
            return Err(CliError::new(1, "Nothing was deleted."));
        }
    }
    let mut spec = JobSpec::delete(sources);
    spec.options.permanent_delete = permanent;
    spec.options.assume_yes = true;
    spec.options.non_interactive = !ctx.tty_in;
    submit_and_follow(ctx, spec).await
}

fn parse_duration(s: &str) -> Option<u64> {
    let s = s.trim();
    let (n, unit) = s.split_at(s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len()));
    let n: u64 = n.parse().ok()?;
    Some(match unit {
        "" | "s" => n,
        "m" => n * 60,
        "h" => n * 3600,
        "d" => n * 86400,
        "w" => n * 604800,
        _ => return None,
    })
}

#[allow(clippy::too_many_arguments)]
async fn cmd_get(
    ctx: &Ctx,
    url: String,
    output: Option<String>,
    headers: Vec<String>,
    referer: Option<String>,
    user_agent: Option<String>,
    user: Option<String>,
    cookies_stdin: bool,
    flags: TransferFlags,
) -> Res<i32> {
    let mut src = UrlSource { url, referer, user_agent, ..Default::default() };
    for h in headers {
        let (k, v) =
            h.split_once(':').ok_or_else(|| CliError::usage(format!("--header {h:?}: use \"Name: value\"")))?;
        src.headers.push((k.trim().to_string(), v.trim().to_string()));
    }
    if cookies_stdin {
        let mut s = String::new();
        std::io::stdin().read_to_string(&mut s).map_err(|e| CliError::new(1, format!("cannot read cookies: {e}")))?;
        src.cookies = Some(s.trim().to_string());
    }
    if let Some(u) = user {
        // CLI-4: never from an argument.
        let pw = match std::env::var("LSYNC_HTTP_PASSWORD") {
            Ok(p) => p,
            Err(_) if ctx.tty_in && !cookies_stdin => rpassword::prompt_password(format!("Password for {u}: "))
                .map_err(|e| CliError::new(1, format!("cannot read the password: {e}")))?,
            Err(_) => return Err(CliError::usage("set LSYNC_HTTP_PASSWORD to supply the password")),
        };
        src.username = Some(u);
        src.password = Some(pw);
    }
    let dest = match &output {
        None => Dest::Into(parse_loc(".")?),
        Some(o) => {
            let loc = parse_loc(o)?;
            if !loc.is_local() {
                return Err(CliError::usage(
                    "-o must be a local path; to fetch into a remote, download first and then copy",
                ));
            }
            if looks_like_folder(o) || std::path::Path::new(o).is_dir() { Dest::Into(loc) } else { Dest::Exact(loc) }
        }
    };
    let mut spec = JobSpec::download(src, parse_loc(".")?);
    spec.dest = Some(dest);
    spec.options = ctx.options(&flags)?;
    submit_and_follow(ctx, spec).await
}

fn state_word(j: &JobView) -> String {
    match j.state {
        JobState::Running if j.total_bytes > 0 => {
            format!("running {:.0}%", j.done_bytes as f64 * 100.0 / j.total_bytes as f64)
        }
        s => s.as_str().replace('-', " "),
    }
}

async fn cmd_queue(ctx: &Ctx, cmd: Option<QueueCmd>) -> Res<i32> {
    let session = ctx.session().await?;
    let r = async {
        match cmd.unwrap_or(QueueCmd::List) {
            QueueCmd::List => {
                let jobs = session.jobs().await?;
                if ctx.json {
                    for j in &jobs {
                        println!("{}", serde_json::to_string(j).unwrap_or_default());
                    }
                } else if jobs.is_empty() {
                    println!("The queue is empty.");
                } else {
                    println!("  JOB  STATE                     SIZE  WHAT");
                    for j in &jobs {
                        println!("{:>5}  {:<16}  {:>12}  {}", j.id, state_word(j), human(j.total_bytes), j.label);
                    }
                }
            }
            QueueCmd::Show { id } => {
                let j = session.job(id).await?.ok_or_else(|| CliError::new(1, format!("there is no job {id}")))?;
                if ctx.json {
                    println!("{}", serde_json::to_string(&j).unwrap_or_default());
                } else {
                    println!("Job {}: {}", j.id, j.label);
                    println!("  state:   {}", state_word(&j));
                    println!(
                        "  items:   {} done, {} failed, {} skipped of {}",
                        j.done_items, j.failed_items, j.skipped_items, j.total_items
                    );
                    println!("  data:    {} of {}", human(j.done_bytes), human(j.total_bytes));
                    if let Some(m) = j.move_method {
                        println!("  method:  {}", m.describe());
                    }
                    if let Some(e) = &j.error {
                        println!("  note:    {e}");
                    }
                    for i in session.failed_items(id, 50).await? {
                        println!("  failed:  {}: {}", i.display_name(), i.error.unwrap_or_default());
                    }
                }
            }
            QueueCmd::Pause { id } => drop(session.call(Ipc::Pause { id }).await?),
            QueueCmd::Resume { id } => drop(session.call(Ipc::Resume { id }).await?),
            QueueCmd::Cancel { id } => drop(session.call(Ipc::Cancel { id }).await?),
            QueueCmd::Retry { id } => drop(session.call(Ipc::Retry { id }).await?),
            QueueCmd::Remove { id } => drop(session.call(Ipc::Remove { id }).await?),
            QueueCmd::Clear => {
                if let ls_ipc::Reply::Count { n } = session.call(Ipc::ClearFinished).await?
                    && !ctx.quiet
                {
                    println!("Removed {n} finished job(s).");
                }
            }
        }
        Ok::<i32, CliError>(0)
    }
    .await;
    // Looking at the queue must not start it: leave waiting work for `lsync resume` or the app.
    session.close(true).await;
    r
}

async fn cmd_resume(ctx: &Ctx, id: Option<JobId>, roll_back: bool) -> Res<i32> {
    let session = ctx.session().await?;
    let jobs = session.jobs().await?;
    let mut ids = vec![];
    for j in jobs.iter().filter(|j| id.is_none_or(|i| i == j.id)) {
        let resumable = matches!(
            j.state,
            JobState::Paused | JobState::NeedsAttention | JobState::Queued | JobState::Running | JobState::Scanning
        ) || (id.is_some() && matches!(j.state, JobState::Failed | JobState::PartlyFailed));
        if !resumable {
            continue;
        }
        let call = if roll_back { Ipc::RollBack { id: j.id } } else { Ipc::Resume { id: j.id } };
        match session.call(call).await {
            Ok(_) => ids.push(j.id),
            Err(e) if id.is_some() => {
                session.close(true).await;
                return Err(e.into());
            }
            Err(e) => eprintln!("Job {}: {e}", j.id),
        }
    }
    if ids.is_empty() {
        session.close(true).await;
        if let Some(i) = id {
            return Err(CliError::new(1, format!("job {i} has nothing to continue")));
        }
        if !ctx.quiet {
            println!("Nothing to continue.");
        }
        return Ok(0);
    }
    let code = run::follow(ctx, &session, &ids).await;
    session.close(matches!(code, Ok(130))).await;
    code
}

fn read_secret(ctx: &Ctx, prompt: &str) -> Res<String> {
    // CLI-4: from a hidden prompt or standard input, never from an argument.
    if ctx.tty_in {
        return rpassword::prompt_password(format!("{prompt}: "))
            .map_err(|e| CliError::new(1, format!("cannot read it: {e}")));
    }
    let mut s = String::new();
    std::io::stdin()
        .read_to_string(&mut s)
        .map_err(|e| CliError::new(1, format!("cannot read standard input: {e}")))?;
    let s = s.trim_end_matches(['\r', '\n']).to_string();
    if s.is_empty() { Err(CliError::usage("nothing was supplied on standard input")) } else { Ok(s) }
}

fn build_remote(a: RemoteAdd) -> Res<Remote> {
    let need = |v: Option<String>, flag: &str| v.ok_or_else(|| CliError::usage(format!("{} needs --{flag}", a.kind)));
    let s = |v: &Option<String>| v.clone().unwrap_or_default();
    let kind = match a.kind.to_ascii_lowercase().as_str() {
        "local" => RemoteKind::Local { path: need(a.path.clone(), "path")? },
        "sftp" => {
            let auth = match a.auth.as_deref().unwrap_or(if a.key_file.is_some() { "key-file" } else { "password" }) {
                "password" => SftpAuthKind::Password,
                "key-file" | "key" => SftpAuthKind::KeyFile,
                "agent" => SftpAuthKind::Agent,
                "keyboard-interactive" | "interactive" => SftpAuthKind::KeyboardInteractive,
                other => {
                    return Err(CliError::usage(format!(
                        "--auth {other}: use password, key-file, agent or keyboard-interactive"
                    )));
                }
            };
            RemoteKind::Sftp {
                host: need(a.host.clone(), "host")?,
                port: a.port.unwrap_or(22),
                user: need(a.user.clone(), "user")?,
                auth,
                key_file: s(&a.key_file),
                root: s(&a.root),
                proxy_jump: s(&a.proxy_jump),
            }
        }
        "ftp" | "ftps" => {
            let security = match a.security.as_deref().unwrap_or("explicit-tls") {
                "explicit-tls" | "explicit" | "tls" => FtpSecurityKind::ExplicitTls,
                "implicit-tls" | "implicit" => FtpSecurityKind::ImplicitTls,
                "plain" | "none" => FtpSecurityKind::Plain,
                other => {
                    return Err(CliError::usage(format!(
                        "--security {other}: use explicit-tls, implicit-tls or plain"
                    )));
                }
            };
            RemoteKind::Ftp {
                host: need(a.host.clone(), "host")?,
                port: a.port.unwrap_or(if security == FtpSecurityKind::ImplicitTls { 990 } else { 21 }),
                user: s(&a.user),
                security,
                root: s(&a.root),
                pinned_cert_sha256: String::new(),
            }
        }
        "s3" => RemoteKind::S3 {
            provider: a.provider.clone().unwrap_or_else(|| "aws".into()),
            endpoint: s(&a.endpoint),
            region: s(&a.region),
            access_key: need(a.access_key.clone(), "access-key")?,
            bucket: s(&a.bucket),
            prefix: s(&a.prefix),
        },
        "storj" => RemoteKind::Storj {
            mode: match a.mode.as_deref().unwrap_or("native") {
                "native" => StorjMode::Native,
                "gateway" => StorjMode::Gateway,
                "automatic" | "auto" => StorjMode::Automatic,
                other => return Err(CliError::usage(format!("--mode {other}: use native, gateway or automatic"))),
            },
            bucket: s(&a.bucket),
            prefix: s(&a.prefix),
            gateway_endpoint: s(&a.gateway_endpoint),
            gateway_access_key: s(&a.gateway_access_key),
        },
        other => return Err(CliError::usage(format!("unknown kind {other:?}: use local, sftp, ftp, s3 or storj"))),
    };
    Ok(Remote { name: a.name, kind, max_connections: a.max_connections.unwrap_or(0) })
}

/// Which secrets a new remote needs right away, with a prompt for each.
fn wanted_secrets(r: &Remote) -> Vec<(&'static str, String)> {
    match &r.kind {
        RemoteKind::Sftp { auth: SftpAuthKind::Password, user, host, .. } => {
            vec![("password", format!("Password for {user}@{host}"))]
        }
        RemoteKind::Ftp { user, host, .. } if !user.is_empty() => {
            vec![("password", format!("Password for {user}@{host}"))]
        }
        RemoteKind::S3 { .. } => vec![("secret_key", "Secret key".into())],
        RemoteKind::Storj { mode, gateway_access_key, .. } => {
            let mut v = vec![];
            if *mode != StorjMode::Gateway {
                v.push(("access_grant", "Access grant".to_string()));
            }
            if !gateway_access_key.is_empty() {
                v.push(("gateway_secret_key", "Gateway secret key".to_string()));
            }
            v
        }
        _ => vec![],
    }
}

async fn notify_running(ctx: &Ctx) {
    if let Ok(Some(c)) = Client::connect(&ctx.paths).await {
        let _ = c.call(Ipc::SettingsChanged).await;
    }
}

/// The saved remotes. Entries of the file that cannot be used are named on
/// standard error; the others work as usual.
fn load_remotes(paths: &Paths) -> Result<Remotes, ls_config::ConfigError> {
    let remotes = Remotes::load(paths)?;
    for p in remotes.problems() {
        eprintln!("Warning: {p}");
    }
    Ok(remotes)
}

async fn cmd_remote(ctx: &Ctx, cmd: RemoteCmd) -> Res<i32> {
    match cmd {
        RemoteCmd::List => {
            let remotes = load_remotes(&ctx.paths)?;
            if ctx.json {
                for r in &remotes.list {
                    println!(
                        "{}",
                        serde_json::json!({ "name": r.name, "type": r.kind.type_name(), "summary": r.kind.summary() })
                    );
                }
            } else if remotes.list.is_empty() {
                println!("No remotes yet. Add one with: lsync remote add <name> <sftp|ftp|s3|storj|local> …");
            } else {
                for r in &remotes.list {
                    let plain = matches!(&r.kind, RemoteKind::Ftp { security: FtpSecurityKind::Plain, .. });
                    println!("{:<20} {}{}", r.name, r.kind.summary(), if plain { "  [not encrypted]" } else { "" });
                }
            }
            Ok(0)
        }
        RemoteCmd::Add(a) => {
            let r = build_remote(*a)?;
            let mut remotes = load_remotes(&ctx.paths)?;
            remotes.upsert(r.clone())?;
            // On a terminal, ask for what the connection needs; otherwise say how to supply it.
            if ctx.tty_in {
                let secrets = ctx.secrets()?;
                for (field, prompt) in wanted_secrets(&r) {
                    let v = read_secret(ctx, &prompt)?;
                    if !v.is_empty() {
                        secrets.set(&remote_key(&r.name, field), &v)?;
                    }
                }
                if !ctx.quiet {
                    eprintln!("Credentials are kept in: {}", secrets.describe());
                }
            } else {
                for (field, _) in wanted_secrets(&r) {
                    eprintln!(
                        "Supply the {} with: lsync remote secret {} {field} < file",
                        field.replace('_', " "),
                        r.name
                    );
                }
            }
            remotes.save(&ctx.paths)?;
            if matches!(&r.kind, RemoteKind::Ftp { security: FtpSecurityKind::Plain, .. }) {
                eprintln!("Warning: {} uses plain FTP. Passwords and files travel unencrypted.", r.name);
            }
            if matches!(&r.kind, RemoteKind::Storj { mode: StorjMode::Gateway | StorjMode::Automatic, .. }) {
                eprintln!(
                    "Note: with the gateway, Storj's servers hold the encryption key while they handle your data. Native access keeps it on this computer."
                );
            }
            notify_running(ctx).await;
            if !ctx.quiet {
                println!("Saved {}. Check it with: lsync remote test {}", r.name, r.name);
            }
            Ok(0)
        }
        RemoteCmd::Secret { name, field } => {
            let remotes = load_remotes(&ctx.paths)?;
            let r = remotes.get(&name).ok_or_else(|| CliError::new(1, format!("there is no remote named {name:?}")))?;
            if !r.kind.secret_fields().contains(&field.as_str()) {
                return Err(CliError::usage(format!(
                    "{name} ({}) has no {field}; it accepts: {}",
                    r.kind.type_name(),
                    r.kind.secret_fields().join(", ")
                )));
            }
            let v = read_secret(ctx, &field.replace('_', " "))?;
            let secrets = ctx.secrets()?;
            secrets.set(&remote_key(&r.name, &field), &v)?;
            notify_running(ctx).await;
            if !ctx.quiet {
                println!("Stored in: {}", secrets.describe());
            }
            Ok(0)
        }
        RemoteCmd::Remove { name } => {
            let mut remotes = load_remotes(&ctx.paths)?;
            let r =
                remotes.remove(&name).ok_or_else(|| CliError::new(1, format!("there is no remote named {name:?}")))?;
            ls_remotes::forget_secrets(&r, ctx.secrets()?.as_ref())?;
            remotes.save(&ctx.paths)?;
            notify_running(ctx).await;
            if !ctx.quiet {
                println!("Removed {} and its stored credentials.", r.name);
            }
            Ok(0)
        }
        RemoteCmd::Test { name } => {
            let b = match ctx.backend(&name).await {
                Ok(b) => b,
                Err(e) => return Err(CliError::new(3, e.message)),
            };
            let start = b.start_folder();
            let mut stream = b.list(&start, false);
            let mut n = 0usize;
            while let Some(batch) = stream.next().await {
                n += batch.map_err(|e| CliError::new(3, e.to_string()))?.len();
                if n >= 1000 {
                    break;
                }
            }
            drop(stream);
            let caps = b.capabilities();
            if ctx.json {
                println!("{}", serde_json::json!({ "ok": true, "storage": b.display_name(), "entries": n }));
            } else {
                let place = if start.is_root() { "at the top".to_string() } else { format!("in /{start}") };
                println!("OK: {} ({}{} item(s) {place})", b.display_name(), if n >= 1000 { "over " } else { "" }, n);
                let rename = match caps.rename {
                    ls_vfs::RenameSupport::Atomic => "native",
                    ls_vfs::RenameSupport::PerObject => "one server-side move per object",
                    ls_vfs::RenameSupport::None if caps.server_copy.is_some() => "server-side copy, verify, delete",
                    ls_vfs::RenameSupport::None => "transfer, verify, delete",
                };
                println!("  rename and move: {rename}");
            }
            b.close().await;
            Ok(0)
        }
    }
}

async fn cmd_import(ctx: &Ctx, from: &str, path: Option<String>) -> Res<i32> {
    use ls_remotes::import::*;
    let (default, label): (Option<std::path::PathBuf>, &str) = match from {
        "rclone" => (default_rclone_path(), "rclone"),
        "filezilla" => (default_filezilla_path(), "FileZilla"),
        other => return Err(CliError::usage(format!("cannot import from {other:?}: use rclone, filezilla or ffs"))),
    };
    let file = path
        .map(std::path::PathBuf::from)
        .or(default)
        .ok_or_else(|| CliError::new(1, format!("no {label} configuration was found; give its path")))?;
    let mut remotes = load_remotes(&ctx.paths)?;
    let mut bookmarks = ls_config::Bookmarks::load(&ctx.paths)?;
    let got = if from == "rclone" {
        std::fs::read_to_string(&file).map(|text| import_rclone(&text, &remotes))
    } else {
        import_filezilla_file(&file, &remotes)
    }
    .map_err(|e| CliError::new(1, format!("cannot read {}: {e}", file.display())))?;
    let secrets = if got.remotes.iter().any(|(_, s)| !s.is_empty()) { Some(ctx.secrets()?) } else { None };
    for (r, secs) in &got.remotes {
        remotes.upsert(r.clone())?;
        if let Some(store) = &secrets {
            for (field, value) in secs {
                store.set(&remote_key(&r.name, field), value)?;
            }
        }
    }
    remotes.save(&ctx.paths)?;
    let marked = bookmarks.import(got.bookmarks);
    if marked > 0 {
        bookmarks.save(&ctx.paths)?;
    }
    notify_running(ctx).await;
    if ctx.json {
        println!(
            "{}",
            serde_json::json!({ "imported": got.remotes.iter().map(|(r, _)| r.name.clone()).collect::<Vec<_>>(), "bookmarks": marked, "notes": got.notes })
        );
    } else {
        println!(
            "Imported {} connection(s) from {}. The original file was not changed.",
            got.remotes.len(),
            file.display()
        );
        for (r, s) in &got.remotes {
            println!(
                "  {:<20} {}{}",
                r.name,
                r.kind.summary(),
                if s.is_empty() { "" } else { "  (password moved to the keychain)" }
            );
        }
        if marked > 0 {
            println!("Added {marked} bookmark(s). They are on the Files and Remotes pages of the app.");
        }
        if !got.notes.is_empty() {
            println!("Needs attention:");
            for n in &got.notes {
                println!("  - {n}");
            }
        }
    }
    Ok(0)
}

async fn cmd_config(ctx: &Ctx, cmd: ConfigCmd) -> Res<i32> {
    match cmd {
        ConfigCmd::Path => {
            println!("settings:  {}", ctx.paths.settings_file().display());
            println!("remotes:   {}", ctx.paths.remotes_file().display());
            println!("journal:   {}", ctx.paths.journal_file().display());
            println!("logs:      {}", ctx.paths.log_dir().display());
        }
        ConfigCmd::Get { key } => {
            let s = Settings::load(&ctx.paths)?;
            println!("{}", s.get(&key).ok_or_else(|| CliError::usage(format!("unknown setting: {key}")))?);
        }
        ConfigCmd::List => {
            let s = Settings::load(&ctx.paths)?;
            print!("{}", toml_text(&s));
        }
        ConfigCmd::Set { key, value } => {
            let mut s = Settings::load(&ctx.paths)?;
            s.set(&key, &value).map_err(|e| CliError::usage(e.to_string()))?;
            s.save(&ctx.paths)?;
            // UI-22: the running app picks it up immediately.
            notify_running(ctx).await;
            if !ctx.quiet {
                println!("{key} = {}", s.get(&key).unwrap_or(value));
            }
        }
    }
    Ok(0)
}

fn cmd_extension(ctx: &Ctx, cmd: ExtensionCmd) -> Res<i32> {
    let targets = ext::targets(&ctx.paths.config_dir);
    let host = ext::sibling("lsync-native-host");
    let ids = ext::ids();
    match cmd {
        ExtensionCmd::Register => {
            let host = host.ok_or_else(|| {
                CliError::new(1, "lsync-native-host was not found beside lsync; reinstall Lumiere Sync")
            })?;
            let mut failed = false;
            for t in &targets {
                match ext::register(t, &host, &ids) {
                    Ok(true) if !ctx.quiet => println!("{:<9} registered", t.browser),
                    Ok(false) if !ctx.quiet => println!("{:<9} not installed, skipped", t.browser),
                    Ok(_) => {}
                    Err(e) => {
                        failed = true;
                        eprintln!("{:<9} could not be registered: {e}", t.browser);
                    }
                }
            }
            Ok(failed as i32)
        }
        ExtensionCmd::Unregister => {
            let mut failed = false;
            for t in &targets {
                if let Err(e) = ext::unregister(t) {
                    failed = true;
                    eprintln!("{:<9} could not be unregistered: {e}", t.browser);
                }
            }
            if !ctx.quiet && !failed {
                println!("The browser extension can no longer reach Lumiere Sync.");
            }
            Ok(failed as i32)
        }
        ExtensionCmd::Status => {
            for t in &targets {
                let st = match ext::state(t, host.as_deref()) {
                    ext::State::Registered => "registered",
                    ext::State::Stale => "registered for another installation (run: lsync extension register)",
                    ext::State::NotRegistered => "not registered",
                    ext::State::BrowserNotFound => "not installed",
                };
                if ctx.json {
                    println!("{}", serde_json::json!({ "browser": t.browser, "state": st, "manifest": t.manifest }));
                } else {
                    println!("{:<9} {st}", t.browser);
                }
            }
            Ok(0)
        }
    }
}

fn toml_text(s: &Settings) -> String {
    // `Settings` always serializes; fall back to nothing rather than panic.
    serde_json::to_value(s).ok().map(|v| flatten("", &v)).unwrap_or_default()
}

fn flatten(prefix: &str, v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::Object(m) => m
            .iter()
            .map(|(k, v)| flatten(&if prefix.is_empty() { k.clone() } else { format!("{prefix}.{k}") }, v))
            .collect(),
        serde_json::Value::String(s) => format!("{prefix} = {s}\n"),
        other => format!("{prefix} = {other}\n"),
    }
}

async fn run(cli: Cli) -> Res<i32> {
    let ctx = Ctx {
        paths: Paths::discover(),
        json: cli.json,
        yes: cli.yes,
        quiet: cli.quiet,
        tty_in: std::io::stdin().is_terminal(),
        tty_err: std::io::stderr().is_terminal(),
    };
    match cli.cmd {
        Cmd::Cp { paths, recursive, flags } => cmd_copy_move(&ctx, paths, recursive, flags, false).await,
        Cmd::Mv { paths, flags } => cmd_copy_move(&ctx, paths, true, flags, true).await,
        Cmd::Ls { path, long, recursive } => cmd_ls(&ctx, &path, long, recursive).await,
        Cmd::Rm { paths, recursive, permanent } => cmd_rm(&ctx, paths, recursive, permanent).await,
        Cmd::Mkdir { path } => {
            let loc = parse_loc(&path)?;
            ctx.backend(&loc.remote).await?.mkdir(&loc.path).await?;
            Ok(0)
        }
        Cmd::Stat { path } => cmd_stat(&ctx, &path).await,
        Cmd::Get { url, output, headers, referer, user_agent, user, cookies_stdin, flags } => {
            cmd_get(&ctx, url, output, headers, referer, user_agent, user, cookies_stdin, flags).await
        }
        Cmd::Share { path, expires } => {
            let loc = parse_loc(&path)?;
            let secs = parse_duration(&expires)
                .ok_or_else(|| CliError::usage(format!("--expires {expires}: use e.g. 30m, 12h or 7d")))?;
            let b = ctx.backend(&loc.remote).await?;
            if b.capabilities().share_gives_key {
                eprintln!(
                    "Storj's link service receives the key of the file's folder, and may read only this file with it."
                );
            }
            let link = b.share_link(&loc.path, secs).await?;
            // UI-6: always show when it stops working.
            let until = chrono::DateTime::from_timestamp_millis(link.expires_ms)
                .ok_or_else(|| ls_vfs::Error::other("the storage returned an impossible expiry"))?
                .with_timezone(&chrono::Local);
            if ctx.json {
                println!("{}", serde_json::json!({ "url": link.url, "expires": until.to_rfc3339() }));
            } else {
                println!("{}", link.url);
                eprintln!("Anyone with this link can read the file until {}.", until.format("%Y-%m-%d %H:%M"));
            }
            Ok(0)
        }
        Cmd::Queue { cmd } => cmd_queue(&ctx, cmd).await,
        Cmd::Resume { id, roll_back } => cmd_resume(&ctx, id, roll_back).await,
        Cmd::Remote { cmd } => cmd_remote(&ctx, cmd).await,
        Cmd::Import { from, path } if from == "ffs" || from == "freefilesync" => sync_cmd::import_ffs(&ctx, path),
        Cmd::Import { from, path } => cmd_import(&ctx, &from, path).await,
        Cmd::Sync(a) => sync_cmd::cmd_sync(&ctx, a).await,
        Cmd::Jobs { cmd } => sync_cmd::cmd_jobs(&ctx, cmd),
        Cmd::Config { cmd } => cmd_config(&ctx, cmd).await,
        Cmd::Extension { cmd } => cmd_extension(&ctx, cmd),
    }
}

fn main() {
    let cli = Cli::parse();
    let rt = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("lsync: cannot start: {e}");
            std::process::exit(1);
        }
    };
    let code = match rt.block_on(run(cli)) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("lsync: {}", e.message);
            e.code
        }
    };
    // Do not wait for idle connections to time out.
    rt.shutdown_background();
    std::process::exit(code);
}
