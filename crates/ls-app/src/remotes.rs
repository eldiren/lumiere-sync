//! The Remotes page: saved connections, their forms, testing and importing.
//!
//! Passwords and keys typed here go to the secret store only. They are never
//! written to the remotes file and never put into a message or a log line.

use crate::bridge::{AppState, Core, Shared};
use crate::dialogs::{self, TextPrompt};
use crate::files::places;
use crate::ui;
use gpui_kit::component::alert::Alert;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::radio::{Radio, RadioGroup};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, IconName, Sizable as _, StyledExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AppContext as _, Context, Entity, EventEmitter, InteractiveElement as _, IntoElement, ParentElement as _, Render,
    SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, Window, div, px,
};
use ls_config::{
    Bookmark, FtpSecurityKind, Remote, RemoteKind, Remotes, SecretStore, SftpAuthKind, StorjMode, remote_key,
    validate_remote_name,
};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum KindChoice {
    #[default]
    Sftp,
    Ftp,
    S3,
    Storj,
    Local,
}

const KINDS: [(KindChoice, &str, &str); 5] = [
    (KindChoice::Sftp, "kind-sftp", "SFTP"),
    (KindChoice::Ftp, "kind-ftp", "FTP"),
    (KindChoice::S3, "kind-s3", "S3"),
    (KindChoice::Storj, "kind-storj", "Storj"),
    (KindChoice::Local, "kind-local", "Folder on this computer"),
];

const AUTHS: [(SftpAuthKind, &str, &str); 4] = [
    (SftpAuthKind::Password, "auth-password", "Password"),
    (SftpAuthKind::KeyFile, "auth-key-file", "Key file"),
    (SftpAuthKind::Agent, "auth-agent", "SSH agent"),
    (SftpAuthKind::KeyboardInteractive, "auth-interactive", "Questions from the server (one-time codes)"),
];

const SECURITIES: [(FtpSecurityKind, &str, &str); 3] = [
    (FtpSecurityKind::ExplicitTls, "security-explicit", "Encrypted (explicit TLS)"),
    (FtpSecurityKind::ImplicitTls, "security-implicit", "Encrypted (implicit TLS, port 990)"),
    (FtpSecurityKind::Plain, "security-plain", "Not encrypted (plain FTP)"),
];

/// S3-10: the providers the form knows; the first is the default.
pub const PROVIDERS: [(&str, &str, &str); 7] = [
    ("aws", "provider-aws", "Amazon S3"),
    ("storj-gateway", "provider-storj-gateway", "Storj (S3 gateway)"),
    ("backblaze-b2", "provider-backblaze-b2", "Backblaze B2"),
    ("cloudflare-r2", "provider-cloudflare-r2", "Cloudflare R2"),
    ("wasabi", "provider-wasabi", "Wasabi"),
    ("minio", "provider-minio", "MinIO"),
    ("custom", "provider-custom", "Other (give the endpoint)"),
];

const MODES: [(StorjMode, &str, &str); 3] = [
    (StorjMode::Native, "mode-native", "Native: the encryption key stays on this computer"),
    (StorjMode::Gateway, "mode-gateway", "Gateway: Storj's S3 gateway handles the data"),
    (StorjMode::Automatic, "mode-automatic", "Automatic: gateway for uploads when upload speed is the limit"),
];

/// Everything the form holds except secrets.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FormValues {
    pub name: String,
    pub kind: KindChoice,
    pub host: String,
    pub port: String,
    pub user: String,
    pub auth: SftpAuthKind,
    pub key_file: String,
    pub root: String,
    pub proxy_jump: String,
    pub security: FtpSecurityKind,
    pub pinned_cert_sha256: String,
    pub provider: String,
    pub endpoint: String,
    pub region: String,
    pub access_key: String,
    pub bucket: String,
    pub prefix: String,
    pub mode: StorjMode,
    pub gateway_endpoint: String,
    pub gateway_access_key: String,
    pub path: String,
    pub max_connections: String,
}

impl FormValues {
    pub fn from_remote(r: &Remote) -> Self {
        let mut v = FormValues {
            name: r.name.clone(),
            max_connections: if r.max_connections == 0 { String::new() } else { r.max_connections.to_string() },
            provider: PROVIDERS[0].0.into(),
            ..Default::default()
        };
        match &r.kind {
            RemoteKind::Local { path } => {
                v.kind = KindChoice::Local;
                v.path = path.clone();
            }
            RemoteKind::Sftp { host, port, user, auth, key_file, root, proxy_jump } => {
                v.kind = KindChoice::Sftp;
                (v.host, v.port, v.user, v.auth) = (host.clone(), port.to_string(), user.clone(), *auth);
                (v.key_file, v.root, v.proxy_jump) = (key_file.clone(), root.clone(), proxy_jump.clone());
            }
            RemoteKind::Ftp { host, port, user, security, root, pinned_cert_sha256 } => {
                v.kind = KindChoice::Ftp;
                (v.host, v.port, v.user, v.security) = (host.clone(), port.to_string(), user.clone(), *security);
                (v.root, v.pinned_cert_sha256) = (root.clone(), pinned_cert_sha256.clone());
            }
            RemoteKind::S3 { provider, endpoint, region, access_key, bucket, prefix } => {
                v.kind = KindChoice::S3;
                (v.provider, v.endpoint, v.region) = (provider.clone(), endpoint.clone(), region.clone());
                (v.access_key, v.bucket, v.prefix) = (access_key.clone(), bucket.clone(), prefix.clone());
            }
            RemoteKind::Storj { mode, bucket, prefix, gateway_endpoint, gateway_access_key } => {
                v.kind = KindChoice::Storj;
                (v.mode, v.bucket, v.prefix) = (*mode, bucket.clone(), prefix.clone());
                (v.gateway_endpoint, v.gateway_access_key) = (gateway_endpoint.clone(), gateway_access_key.clone());
            }
        }
        v
    }
}

fn required(value: &str, what: &str) -> Result<String, String> {
    let v = value.trim();
    if v.is_empty() { Err(format!("{what} is needed.")) } else { Ok(v.to_string()) }
}

fn port(value: &str, default: u16) -> Result<u16, String> {
    let v = value.trim();
    if v.is_empty() {
        return Ok(default);
    }
    match v.parse::<u16>() {
        Ok(p) if p > 0 => Ok(p),
        _ => Err("The port must be a number from 1 to 65535.".into()),
    }
}

/// Turn the form into a remote, or say which field is wrong.
pub fn build_remote(v: &FormValues) -> Result<Remote, String> {
    let name = v.name.trim().to_string();
    if name.is_empty() {
        return Err(
            "Give the remote a name. It is what you type before the colon in paths, as in media:footage.".into()
        );
    }
    validate_remote_name(&name).map_err(|_| {
        if ["local", "http", "https"].contains(&name.to_ascii_lowercase().as_str()) {
            format!("“{name}” has a special meaning and cannot be used as a name.")
        } else {
            "The name needs at least two characters: letters, digits, spaces, '-', '_' or '.', starting with a letter or digit."
                .to_string()
        }
    })?;
    let t = |s: &str| s.trim().to_string();
    let kind = match v.kind {
        KindChoice::Local => RemoteKind::Local { path: required(&v.path, "The folder")? },
        KindChoice::Sftp => {
            let key_file = t(&v.key_file);
            if v.auth == SftpAuthKind::KeyFile && key_file.is_empty() {
                return Err("Give the path of the private key file, or choose another way to sign in.".into());
            }
            RemoteKind::Sftp {
                host: required(&v.host, "The server name")?,
                port: port(&v.port, 22)?,
                user: required(&v.user, "The user name")?,
                auth: v.auth,
                key_file,
                root: t(&v.root),
                proxy_jump: t(&v.proxy_jump),
            }
        }
        KindChoice::Ftp => RemoteKind::Ftp {
            host: required(&v.host, "The server name")?,
            port: port(&v.port, if v.security == FtpSecurityKind::ImplicitTls { 990 } else { 21 })?,
            user: t(&v.user),
            security: v.security,
            root: t(&v.root),
            pinned_cert_sha256: t(&v.pinned_cert_sha256),
        },
        KindChoice::S3 => {
            let provider = if v.provider.trim().is_empty() { PROVIDERS[0].0.to_string() } else { t(&v.provider) };
            let endpoint = t(&v.endpoint);
            if matches!(provider.as_str(), "custom" | "minio") && endpoint.is_empty() {
                return Err("This provider needs an endpoint, for example https://s3.example.com.".into());
            }
            RemoteKind::S3 {
                provider,
                endpoint,
                region: t(&v.region),
                access_key: required(&v.access_key, "The access key")?,
                bucket: t(&v.bucket),
                prefix: t(&v.prefix),
            }
        }
        KindChoice::Storj => RemoteKind::Storj {
            mode: v.mode,
            bucket: t(&v.bucket),
            prefix: t(&v.prefix),
            gateway_endpoint: t(&v.gateway_endpoint),
            gateway_access_key: t(&v.gateway_access_key),
        },
    };
    let max_connections = match v.max_connections.trim() {
        "" => 0,
        n => match n.parse::<usize>() {
            Ok(n) if n <= 64 => n,
            _ => return Err("Connections at once must be a number from 1 to 64, or empty for the usual number.".into()),
        },
    };
    Ok(Remote { name, kind, max_connections })
}

/// The secrets a remote of this shape uses, with the label shown next to each field.
pub fn secret_fields(r: &RemoteKind) -> Vec<(&'static str, &'static str)> {
    match r {
        RemoteKind::Sftp { auth: SftpAuthKind::Password, .. } => vec![("password", "Password")],
        RemoteKind::Sftp { auth: SftpAuthKind::KeyFile, .. } => {
            vec![("key_passphrase", "Passphrase of the key file (if it has one)")]
        }
        RemoteKind::Ftp { user, .. } if !user.is_empty() => vec![("password", "Password")],
        RemoteKind::S3 { .. } => vec![("secret_key", "Secret key")],
        RemoteKind::Storj { mode, gateway_access_key, .. } => {
            let mut v = vec![];
            if *mode != StorjMode::Gateway {
                v.push(("access_grant", "Access grant"));
            }
            if *mode != StorjMode::Native || !gateway_access_key.is_empty() {
                v.push(("gateway_secret_key", "Gateway secret key"));
            }
            v
        }
        _ => vec![],
    }
}

/// What a person should know before trusting this connection with data (as `lsync remote add` says).
/// UI-16: a failed connection test says what happened, what it left alone, and what to try.
pub fn test_failure_text(error: &str) -> String {
    format!(
        "The connection did not work: {}. Nothing was saved or changed on the server. Check the address, the port and the sign-in above, then test again.",
        error.trim_end_matches('.')
    )
}

pub fn warnings(r: &Remote) -> Vec<String> {
    let mut out = vec![];
    if matches!(&r.kind, RemoteKind::Ftp { security: FtpSecurityKind::Plain, .. }) {
        out.push(format!("{} uses plain FTP. Passwords and files travel unencrypted.", r.name));
    }
    if matches!(&r.kind, RemoteKind::Storj { mode: StorjMode::Gateway | StorjMode::Automatic, .. }) {
        out.push(
            "With the gateway, Storj's servers hold the encryption key while they handle your data. Native access keeps it on this computer."
                .into(),
        );
    }
    out
}

/// The secret store, plus values typed into the form but not saved yet.
/// Lets "Test connection" use what is on screen without storing it.
struct WithTyped {
    base: Arc<dyn SecretStore>,
    typed: HashMap<String, String>,
}

impl SecretStore for WithTyped {
    fn get(&self, key: &str) -> ls_config::Result<Option<String>> {
        match self.typed.get(key) {
            Some(v) => Ok(Some(v.clone())),
            None => self.base.get(key),
        }
    }
    fn set(&self, key: &str, value: &str) -> ls_config::Result<()> {
        self.base.set(key, value)
    }
    fn delete(&self, key: &str) -> ls_config::Result<()> {
        self.base.delete(key)
    }
    fn describe(&self) -> String {
        self.base.describe()
    }
}

/// Add imported remotes and their secrets. Returns the names added.
pub fn apply_import(
    imported: ls_remotes::import::Imported,
    remotes: &mut Remotes,
    secrets: &dyn SecretStore,
) -> Result<Vec<String>, String> {
    let mut names = vec![];
    for (remote, values) in imported.remotes {
        for (field, value) in &values {
            secrets
                .set(&remote_key(&remote.name, field), value)
                .map_err(|e| format!("The credentials of {} could not be stored: {e}", remote.name))?;
        }
        names.push(remote.name.clone());
        remotes.upsert(remote).map_err(|e| e.to_string())?;
    }
    Ok(names)
}

/// Secrets typed into the form: store field name and value.
type TypedSecrets = Vec<(&'static str, String)>;

#[derive(Debug, Clone, PartialEq)]
enum Editing {
    Nothing,
    New,
    Existing(String),
}

#[derive(Debug, Clone, PartialEq)]
enum TestState {
    Idle,
    Running,
    Passed(SharedString),
    Failed(SharedString),
}

struct Fields {
    name: Entity<InputState>,
    host: Entity<InputState>,
    port: Entity<InputState>,
    user: Entity<InputState>,
    key_file: Entity<InputState>,
    root: Entity<InputState>,
    proxy_jump: Entity<InputState>,
    endpoint: Entity<InputState>,
    region: Entity<InputState>,
    access_key: Entity<InputState>,
    bucket: Entity<InputState>,
    prefix: Entity<InputState>,
    gateway_endpoint: Entity<InputState>,
    gateway_access_key: Entity<InputState>,
    path: Entity<InputState>,
    max_connections: Entity<InputState>,
    /// Secret fields by store name.
    secrets: Vec<(&'static str, Entity<InputState>)>,
    import_path: Entity<InputState>,
}

pub struct RemotesPage {
    state: Entity<AppState>,
    editing: Editing,
    kind: KindChoice,
    auth: SftpAuthKind,
    security: FtpSecurityKind,
    provider: usize,
    mode: StorjMode,
    pinned_cert: String,
    f: Fields,
    /// Secrets the store already holds for the remote being edited.
    stored: HashSet<&'static str>,
    message: Option<(bool, SharedString)>,
    test: TestState,
    test_abort: Option<tokio::task::AbortHandle>,
    import_notes: Vec<SharedString>,
    _subscriptions: Vec<Subscription>,
}

const SECRET_NAMES: [&str; 5] = ["password", "key_passphrase", "secret_key", "access_grant", "gateway_secret_key"];

impl RemotesPage {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let state = Shared::get(cx);
        let mut plain = |placeholder: &'static str| cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
        let f = Fields {
            name: plain("For example: media"),
            host: plain("files.example.com"),
            port: plain("The usual port"),
            user: plain("User name"),
            key_file: plain("Path of the private key, for example ~/.ssh/id_ed25519"),
            root: plain("The folder to open first (optional)"),
            proxy_jump: plain("user@jump-host (optional)"),
            endpoint: plain("https://… (only when the provider needs it)"),
            region: plain("For example: eu-central-1"),
            access_key: plain("Access key ID"),
            bucket: plain("One bucket (empty shows all)"),
            prefix: plain("Folder inside the bucket (optional)"),
            gateway_endpoint: plain("https://gateway.storjshare.io"),
            gateway_access_key: plain("Gateway access key"),
            path: plain("For example: D:\\Footage"),
            max_connections: plain("The usual number"),
            import_path: plain("Leave empty to look in the usual place"),
            secrets: vec![],
        };
        let secrets = SECRET_NAMES
            .map(|name| {
                (name, cx.new(|cx| InputState::new(window, cx).masked(true).placeholder("Not shown once saved")))
            })
            .to_vec();
        let on_state = cx.observe(&state, |_, _, cx| cx.notify());
        Self {
            state,
            editing: Editing::Nothing,
            kind: KindChoice::Sftp,
            auth: SftpAuthKind::Password,
            security: FtpSecurityKind::ExplicitTls,
            provider: 0,
            mode: StorjMode::Native,
            pinned_cert: String::new(),
            f: Fields { secrets, ..f },
            stored: HashSet::new(),
            message: None,
            test: TestState::Idle,
            test_abort: None,
            import_notes: vec![],
            _subscriptions: vec![on_state],
        }
    }

    fn secret_input(&self, name: &str) -> &Entity<InputState> {
        &self.f.secrets.iter().find(|(n, _)| *n == name).expect("a known secret field").1
    }

    fn values(&self, cx: &Context<Self>) -> FormValues {
        let text = |f: &Entity<InputState>| f.read(cx).value().to_string();
        FormValues {
            name: text(&self.f.name),
            kind: self.kind,
            host: text(&self.f.host),
            port: text(&self.f.port),
            user: text(&self.f.user),
            auth: self.auth,
            key_file: text(&self.f.key_file),
            root: text(&self.f.root),
            proxy_jump: text(&self.f.proxy_jump),
            security: self.security,
            pinned_cert_sha256: self.pinned_cert.clone(),
            provider: PROVIDERS[self.provider].0.into(),
            endpoint: text(&self.f.endpoint),
            region: text(&self.f.region),
            access_key: text(&self.f.access_key),
            bucket: text(&self.f.bucket),
            prefix: text(&self.f.prefix),
            mode: self.mode,
            gateway_endpoint: text(&self.f.gateway_endpoint),
            gateway_access_key: text(&self.f.gateway_access_key),
            path: text(&self.f.path),
            max_connections: text(&self.f.max_connections),
        }
    }

    fn fill(&mut self, v: &FormValues, window: &mut Window, cx: &mut Context<Self>) {
        let mut set = |f: &Entity<InputState>, value: &str| {
            let value = value.to_string();
            f.update(cx, |f, cx| f.set_value(value, window, cx));
        };
        set(&self.f.name, &v.name);
        set(&self.f.host, &v.host);
        set(&self.f.port, &v.port);
        set(&self.f.user, &v.user);
        set(&self.f.key_file, &v.key_file);
        set(&self.f.root, &v.root);
        set(&self.f.proxy_jump, &v.proxy_jump);
        set(&self.f.endpoint, &v.endpoint);
        set(&self.f.region, &v.region);
        set(&self.f.access_key, &v.access_key);
        set(&self.f.bucket, &v.bucket);
        set(&self.f.prefix, &v.prefix);
        set(&self.f.gateway_endpoint, &v.gateway_endpoint);
        set(&self.f.gateway_access_key, &v.gateway_access_key);
        set(&self.f.path, &v.path);
        set(&self.f.max_connections, &v.max_connections);
        for (_, secret) in &self.f.secrets {
            set(secret, "");
        }
        (self.kind, self.auth, self.security, self.mode) = (v.kind, v.auth, v.security, v.mode);
        self.provider = PROVIDERS.iter().position(|p| p.0 == v.provider).unwrap_or(PROVIDERS.len() - 1);
        self.pinned_cert = v.pinned_cert_sha256.clone();
    }

    fn stop_test(&mut self) {
        if let Some(abort) = self.test_abort.take() {
            abort.abort();
        }
        self.test = TestState::Idle;
    }

    pub fn start_new(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.stop_test();
        self.fill(&FormValues { provider: PROVIDERS[0].0.into(), ..Default::default() }, window, cx);
        self.editing = Editing::New;
        self.stored.clear();
        self.message = None;
        cx.notify();
    }

    pub fn edit(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(remote) = self.state.read(cx).remotes.get(name).cloned() else { return };
        self.stop_test();
        self.fill(&FormValues::from_remote(&remote), window, cx);
        let secrets = Core::get(cx).secrets.clone();
        self.stored = SECRET_NAMES
            .into_iter()
            .filter(|field| matches!(secrets.get(&remote_key(&remote.name, field)), Ok(Some(_))))
            .collect();
        self.editing = Editing::Existing(remote.name);
        self.message = None;
        cx.notify();
    }

    /// The remote on screen and the secrets typed for it (never empty values).
    fn current(&self, cx: &Context<Self>) -> Result<(Remote, TypedSecrets), String> {
        let remote = build_remote(&self.values(cx))?;
        let typed = secret_fields(&remote.kind)
            .into_iter()
            .map(|(field, _)| (field, self.secret_input(field).read(cx).value().to_string()))
            .filter(|(_, value)| !value.is_empty())
            .collect();
        Ok((remote, typed))
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let result = self.try_save(cx);
        match result {
            Ok(remote) => {
                let name = remote.name.clone();
                self.edit(&name, window, cx);
                self.message = Some((true, format!("Saved {name}. Use it in paths as {name}:").into()));
            }
            Err(e) => self.message = Some((false, e.into())),
        }
        cx.notify();
    }

    fn try_save(&mut self, cx: &mut Context<Self>) -> Result<Remote, String> {
        let (remote, typed) = self.current(cx)?;
        let core = Core::get(cx).clone();
        let mut remotes = self.state.read(cx).remotes.clone();
        if self.editing == Editing::New && remotes.get(&remote.name).is_some() {
            return Err(format!("There is already a remote named “{}”. Choose another name.", remote.name));
        }
        if !typed.is_empty()
            && let Some(why) = &core.secrets_error
        {
            return Err(format!("Passwords and keys cannot be stored on this computer yet: {why}"));
        }
        for (field, value) in &typed {
            core.secrets
                .set(&remote_key(&remote.name, field), value)
                .map_err(|e| format!("The {} could not be stored: {e}", field.replace('_', " ")))?;
        }
        remotes.upsert(remote.clone()).map_err(|e| e.to_string())?;
        self.state.update(cx, |s, cx| s.save_remotes(remotes, cx))?;
        // The next use connects with the new details.
        let (engine, name) = (core.engine.clone(), remote.name.clone());
        core.spawn(async move { engine.forget_backend(&name).await });
        Ok(remote)
    }

    fn remove(&mut self, name: String, window: &mut Window, cx: &mut Context<Self>) {
        let page = cx.entity().downgrade();
        dialogs::confirm(
            format!("Remove “{name}”?"),
            "The connection and its saved passwords or keys and its bookmarks are removed from this computer. Files on the server are not touched. Jobs in the queue that use it will fail.",
            "Remove",
            true,
            window,
            cx,
            move |_, cx| {
                let name = name.clone();
                let _ = page.update(cx, |page, cx| {
                    let core = Core::get(cx).clone();
                    let mut remotes = page.state.read(cx).remotes.clone();
                    let Some(removed) = remotes.remove(&name) else { return };
                    let result = ls_remotes::forget_secrets(&removed, core.secrets.as_ref())
                        .map_err(|e| e.message)
                        .and_then(|()| page.state.update(cx, |s, cx| s.save_remotes(remotes, cx)));
                    match result {
                        Ok(()) => {
                            let forgotten = page.state.update(cx, |s, cx| {
                                s.edit_bookmarks(cx, |b| {
                                    b.remove_remote(&name);
                                    Ok(())
                                })
                            });
                            if let Err(e) = forgotten {
                                crate::log::error("files", None, &format!("bookmarks of {name} were kept: {e}"));
                            }
                            let engine = core.engine.clone();
                            core.spawn(async move { engine.forget_backend(&removed.name).await });
                            if page.editing == Editing::Existing(name.clone()) {
                                page.editing = Editing::Nothing;
                            }
                            page.message = Some((true, format!("Removed {name} and its saved credentials.").into()));
                        }
                        Err(e) => {
                            page.message = Some((
                                false,
                                format!("{name} could not be removed: {e}. It is still saved as it was. Try again.")
                                    .into(),
                            ))
                        }
                    }
                    cx.notify();
                });
            },
        );
    }

    // ----- bookmarks ---------------------------------------------------------

    /// Ask for a folder and bookmark it. Starts with the remote that is open in the form.
    fn add_bookmark(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let start = match &self.editing {
            Editing::Existing(name) => format!("{name}:/"),
            _ => String::new(),
        };
        dialogs::open_text_prompt(
            TextPrompt::new("Add a bookmark", "Add bookmark")
                .description(
                    "Type the folder: name:/path for a saved remote, or a path on this computer. On the Files page, Ctrl+D bookmarks the folder you are in, and “Bookmark both sides…” the folders of both sides together.",
                )
                .placeholder("media:/footage")
                .initial(start),
            window,
            cx,
            |typed, _, cx| {
                Shared::get(cx).update(cx, |s, cx| {
                    let (name, at) = places::typed_bookmark(s, &typed)?;
                    s.edit_bookmarks(cx, |b| b.add(&name, &at.remote, at.path.as_str()))
                })
            },
            |_, _| {},
        );
    }

    fn rename_bookmark(&mut self, b: Bookmark, window: &mut Window, cx: &mut Context<Self>) {
        dialogs::open_text_prompt(
            TextPrompt::new("Rename the bookmark", "Rename")
                .description(places::bookmark_place(&b, 60))
                .placeholder("Name of the bookmark")
                .initial(b.name.clone()),
            window,
            cx,
            move |name, _, cx| {
                Shared::get(cx).update(cx, |s, cx| {
                    s.edit_bookmarks(cx, |list| {
                        let Some(at) = list.list.iter().position(|x| *x == b) else { return Ok(()) };
                        list.list[at].name = list.check_name(&name, Some(at))?;
                        Ok(())
                    })
                })
            },
            |_, _| {},
        );
    }

    fn remove_bookmark(&mut self, b: &Bookmark, cx: &mut Context<Self>) {
        let removed = self.state.update(cx, |s, cx| {
            s.edit_bookmarks(cx, |list| {
                list.remove(b);
                Ok(())
            })
        });
        self.message = Some(match removed {
            Ok(()) => {
                (true, format!("The bookmark “{}” was removed. Nothing in its folders was touched.", b.name).into())
            }
            Err(e) => (false, format!("The bookmark could not be removed: {e}").into()),
        });
        cx.notify();
    }

    fn open_bookmark(&mut self, b: &Bookmark, cx: &mut Context<Self>) {
        match places::bookmark_target(b) {
            Some(_) => cx.emit(OpenBookmark(b.clone())),
            None => {
                let place = places::bookmark_place(b, usize::MAX);
                self.message = Some((false, format!("“{place}” is not a folder path. Remove this bookmark.").into()));
                cx.notify();
            }
        }
    }

    fn render_bookmarks(&self, cx: &mut Context<Self>) -> gpui_kit::AnyElement {
        let bookmarks = self.state.read(cx).bookmarks.list.clone();
        let theme = cx.theme();
        let (muted, border) = (theme.muted_foreground, theme.border);
        let mut list = v_flex().child(
            h_flex()
                .px_3()
                .py_2()
                .gap_2()
                .border_b_1()
                .border_color(border)
                .child(div().flex_1().font_medium().child("Bookmarks"))
                .child(
                    Button::new("bookmark-add")
                        .small()
                        .label("Add bookmark…")
                        .on_click(cx.listener(|this, _, window, cx| this.add_bookmark(window, cx))),
                ),
        );
        if bookmarks.is_empty() {
            return list
                .child(
                    ui::text(
                        "bookmarks-empty",
                        "No bookmarks yet. Add folders you use often, on any remote or on this computer.",
                    )
                    .p_3()
                    .text_sm()
                    .text_color(muted),
                )
                .into_any_element();
        }
        for (n, b) in bookmarks.into_iter().enumerate() {
            let (open, rename, remove) = (b.clone(), b.clone(), b.clone());
            let id = |what: &str| SharedString::from(format!("bookmark-{what}-{n}"));
            list = list.child(
                ui::region(SharedString::from(format!("bookmark-{n}")))
                    .v_flex()
                    .gap_1()
                    .px_3()
                    .py_2()
                    .border_b_1()
                    .border_color(border)
                    .child(div().font_medium().truncate().child(b.name.clone()))
                    .child(
                        ui::text(id("place"), places::bookmark_place(&b, usize::MAX))
                            .text_xs()
                            .text_color(muted)
                            .truncate(),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .child(
                                Button::new(id("open"))
                                    .xsmall()
                                    .label("Open")
                                    .accessibility_label(format!("Open the bookmark {}", b.name))
                                    .on_click(cx.listener(move |this, _, _, cx| this.open_bookmark(&open, cx))),
                            )
                            .child(
                                Button::new(id("rename"))
                                    .xsmall()
                                    .ghost()
                                    .label("Rename")
                                    .accessibility_label(format!("Rename the bookmark {}", b.name))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.rename_bookmark(rename.clone(), window, cx)
                                    })),
                            )
                            .child(
                                Button::new(id("remove"))
                                    .xsmall()
                                    .ghost()
                                    .label("Remove")
                                    .accessibility_label(format!("Remove the bookmark {}", b.name))
                                    .on_click(cx.listener(move |this, _, _, cx| this.remove_bookmark(&remove, cx))),
                            ),
                    ),
            );
        }
        list.into_any_element()
    }

    /// Connect with what is on screen and read the start folder (as `lsync remote test`).
    fn test_connection(&mut self, cx: &mut Context<Self>) {
        self.stop_test();
        let (remote, typed) = match self.current(cx) {
            Ok(v) => v,
            Err(e) => {
                self.test = TestState::Failed(e.into());
                cx.notify();
                return;
            }
        };
        let core = Core::get(cx).clone();
        let secrets: Arc<dyn SecretStore> = Arc::new(WithTyped {
            base: core.secrets.clone(),
            typed: typed.into_iter().map(|(field, value)| (remote_key(&remote.name, field), value)).collect(),
        });
        let (prompter, paths) = (core.prompter.clone(), core.paths.clone());
        crate::log::info("connection", None, &format!("testing “{}”", remote.name));
        let work = core.spawn(async move {
            use futures::StreamExt as _;
            let backend = ls_remotes::connect(&remote, &secrets, &prompter, &paths).await.map_err(|e| {
                crate::log::error("connection", None, &format!("connecting to “{}” failed: {e:?}", remote.name));
                e.message
            })?;
            let start = backend.start_folder();
            let mut stream = backend.list(&start, false);
            let mut count = 0usize;
            let mut failure = None;
            while let Some(batch) = stream.next().await {
                match batch {
                    Ok(entries) => count += entries.len(),
                    Err(e) => {
                        crate::log::error("connection", None, &format!("reading the start folder failed: {e:?}"));
                        failure = Some(e.message);
                        break;
                    }
                }
                if count >= 1000 {
                    break;
                }
            }
            drop(stream);
            let name = backend.display_name();
            backend.close().await;
            match failure {
                Some(e) => Err(format!("Signed in to {name}, but the start folder could not be read: {e}")),
                None => Ok(format!(
                    "Connected to {name}. {}{} {}.",
                    if count >= 1000 { "Over " } else { "" },
                    crate::format::items(count),
                    if start.is_root() { "at the top".to_string() } else { format!("in /{start}") }
                )),
            }
        });
        self.test_abort = Some(work.abort_handle());
        self.test = TestState::Running;
        cx.spawn(async move |this, cx| {
            let outcome = work.await;
            let _ = this.update(cx, |this, cx| {
                if this.test != TestState::Running {
                    return;
                }
                this.test_abort = None;
                this.test = match outcome {
                    Ok(Ok(text)) => TestState::Passed(text.into()),
                    Ok(Err(e)) => TestState::Failed(e.into()),
                    Err(_) => TestState::Idle,
                };
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn import(&mut self, from_rclone: bool, cx: &mut Context<Self>) {
        use ls_remotes::import::{default_filezilla_path, default_rclone_path, import_filezilla_file, import_rclone};
        let program = if from_rclone { "rclone" } else { "FileZilla" };
        let typed = self.f.import_path.read(cx).value().trim().to_string();
        let file = if typed.is_empty() {
            if from_rclone { default_rclone_path() } else { default_filezilla_path() }
        } else {
            Some(typed.into())
        };
        self.import_notes.clear();
        let result = (|| {
            let file = file.ok_or_else(|| {
                format!("No {program} configuration was found in the usual place. Type the path of the file above.")
            })?;
            let core = Core::get(cx).clone();
            let mut remotes = self.state.read(cx).remotes.clone();
            let mut imported = if from_rclone {
                std::fs::read_to_string(&file).map(|text| import_rclone(&text, &remotes))
            } else {
                import_filezilla_file(&file, &remotes)
            }
            .map_err(|e| format!("{} could not be read: {e}", file.display()))?;
            if imported.remotes.iter().any(|(_, secrets)| !secrets.is_empty())
                && let Some(why) = &core.secrets_error
            {
                return Err(format!("Passwords and keys cannot be stored on this computer yet: {why}"));
            }
            let notes: Vec<SharedString> = imported.notes.iter().cloned().map(Into::into).collect();
            let bookmarks = std::mem::take(&mut imported.bookmarks);
            let names = apply_import(imported, &mut remotes, core.secrets.as_ref())?;
            if !names.is_empty() {
                self.state.update(cx, |s, cx| s.save_remotes(remotes, cx))?;
            }
            let mut marked = 0;
            if !bookmarks.is_empty() {
                self.state
                    .update(cx, |s, cx| {
                        s.edit_bookmarks(cx, |list| {
                            marked = list.import(bookmarks);
                            Ok(())
                        })
                    })
                    .map_err(|e| {
                        format!("The connections were imported, but their bookmarks could not be saved: {e}")
                    })?;
            }
            Ok((names, marked, notes))
        })();
        match result {
            Ok((mut what, marked, notes)) => {
                self.import_notes = notes;
                match marked {
                    0 => {}
                    1 => what.push("1 bookmark".into()),
                    n => what.push(format!("{n} bookmarks")),
                }
                self.message = Some(if what.is_empty() {
                    (false, format!("Nothing new was imported from {program}.").into())
                } else {
                    (true, format!("Imported from {program}: {}.", what.join(", ")).into())
                });
            }
            Err(e) => self.message = Some((false, e.into())),
        }
        cx.notify();
    }

    fn render_form(&self, cx: &mut Context<Self>) -> gpui_kit::AnyElement {
        let is_new = self.editing == Editing::New;
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let row = |label: &'static str, control: gpui_kit::AnyElement| {
            // In a narrow window the field goes below its label.
            h_flex()
                .flex_wrap()
                .gap_x_3()
                .items_start()
                .child(div().w(px(200.)).flex_shrink_0().pt_1().text_sm().child(label))
                .child(div().flex_1().min_w(px(230.)).max_w(px(460.)).child(control))
        };
        let text = |label: &'static str, id: &'static str, state: &Entity<InputState>| {
            row(label, Input::new(state).id(id).aria_label(label).small().into_any_element())
        };
        // What the fields describe right now, even if not yet complete.
        let preview = build_remote(&self.values(cx));
        let shape = match &preview {
            Ok(remote) => remote.kind.clone(),
            Err(_) => {
                let mut loose = self.values(cx);
                loose.name = "preview".into();
                for field in [&mut loose.host, &mut loose.user, &mut loose.access_key, &mut loose.path] {
                    if field.trim().is_empty() {
                        *field = "-".into();
                    }
                }
                if loose.key_file.trim().is_empty() {
                    loose.key_file = "-".into();
                }
                if loose.endpoint.trim().is_empty() {
                    loose.endpoint = "-".into();
                }
                loose.port.clear();
                loose.max_connections.clear();
                build_remote(&loose).map(|r| r.kind).unwrap_or(RemoteKind::Local { path: String::new() })
            }
        };
        let notes = preview.as_ref().map(warnings).unwrap_or_else(|_| {
            warnings(&Remote { name: "This connection".into(), kind: shape.clone(), max_connections: 0 })
        });

        let mut form = v_flex().gap_3().child(div().text_lg().font_semibold().child(if is_new {
            "New remote".to_string()
        } else {
            format!("Edit {}", self.values(cx).name)
        }));
        form = form.child(row(
            "Name",
            v_flex()
                .gap_1()
                .child(Input::new(&self.f.name).id("remote-name").aria_label("Name of the remote").small().disabled(!is_new))
                .when(!is_new, |this| {
                    this.child(div().text_xs().text_color(muted).child(
                        "The name is part of saved paths and queued jobs, so it cannot be changed. To rename, add a new remote and remove this one.",
                    ))
                })
                .into_any_element(),
        ));
        form = form.child(row(
            "Kind",
            RadioGroup::horizontal("kind")
                .children(KINDS.map(|(_, id, label)| Radio::new(id).label(label)))
                .selected_index(KINDS.iter().position(|k| k.0 == self.kind))
                .disabled(!is_new)
                .on_change(cx.listener(|this, ix: &usize, _, cx| {
                    this.kind = KINDS[*ix].0;
                    this.test = TestState::Idle;
                    cx.notify();
                }))
                .into_any_element(),
        ));

        match self.kind {
            KindChoice::Sftp => {
                form = form
                    .child(text("Server", "remote-host", &self.f.host))
                    .child(text("Port (22 if empty)", "remote-port", &self.f.port))
                    .child(text("User name", "remote-user", &self.f.user))
                    .child(row(
                        "Sign in with",
                        RadioGroup::vertical("auth")
                            .children(AUTHS.map(|(_, id, label)| Radio::new(id).label(label)))
                            .selected_index(AUTHS.iter().position(|a| a.0 == self.auth))
                            .on_change(cx.listener(|this, ix: &usize, _, cx| {
                                this.auth = AUTHS[*ix].0;
                                cx.notify();
                            }))
                            .into_any_element(),
                    ));
                if self.auth == SftpAuthKind::KeyFile {
                    form = form.child(text("Key file", "remote-key-file", &self.f.key_file));
                }
            }
            KindChoice::Ftp => {
                form = form
                    .child(text("Server", "remote-host", &self.f.host))
                    .child(text("Port (21, or 990 for implicit TLS)", "remote-port", &self.f.port))
                    .child(text("User name (empty for anonymous)", "remote-user", &self.f.user))
                    .child(row(
                        "Encryption",
                        RadioGroup::vertical("security")
                            .children(SECURITIES.map(|(_, id, label)| Radio::new(id).label(label)))
                            .selected_index(SECURITIES.iter().position(|s| s.0 == self.security))
                            .on_change(cx.listener(|this, ix: &usize, _, cx| {
                                this.security = SECURITIES[*ix].0;
                                cx.notify();
                            }))
                            .into_any_element(),
                    ));
            }
            KindChoice::S3 => {
                form = form
                    .child(row(
                        "Provider",
                        RadioGroup::vertical("provider")
                            .children(PROVIDERS.map(|(_, id, label)| Radio::new(id).label(label)))
                            .selected_index(Some(self.provider))
                            .on_change(cx.listener(|this, ix: &usize, _, cx| {
                                this.provider = *ix;
                                cx.notify();
                            }))
                            .into_any_element(),
                    ))
                    .child(text("Endpoint", "remote-endpoint", &self.f.endpoint))
                    .child(text("Region", "remote-region", &self.f.region))
                    .child(text("Access key", "remote-access-key", &self.f.access_key));
            }
            KindChoice::Storj => {
                form = form.child(row(
                    "Access",
                    RadioGroup::vertical("mode")
                        .children(MODES.map(|(_, id, label)| Radio::new(id).label(label)))
                        .selected_index(MODES.iter().position(|m| m.0 == self.mode))
                        .on_change(cx.listener(|this, ix: &usize, _, cx| {
                            this.mode = MODES[*ix].0;
                            cx.notify();
                        }))
                        .into_any_element(),
                ));
                if self.mode != StorjMode::Native {
                    form = form
                        .child(text("Gateway endpoint", "remote-gateway-endpoint", &self.f.gateway_endpoint))
                        .child(text("Gateway access key", "remote-gateway-access-key", &self.f.gateway_access_key));
                }
            }
            KindChoice::Local => form = form.child(text("Folder", "remote-path", &self.f.path)),
        }

        for (field, label) in secret_fields(&shape) {
            let stored = !is_new && self.stored.contains(field);
            form = form.child(row(
                label,
                v_flex()
                    .gap_1()
                    .child(
                        Input::new(self.secret_input(field))
                            .id(SharedString::from(format!("remote-{field}")))
                            .aria_label(label)
                            .small()
                            .mask_toggle(),
                    )
                    .when(stored, |this| {
                        this.child(
                            div().text_xs().text_color(muted).child("One is saved. Leave this empty to keep it."),
                        )
                    })
                    .into_any_element(),
            ));
        }

        match self.kind {
            KindChoice::Sftp => {
                form = form.child(text("Start folder", "remote-root", &self.f.root)).child(text(
                    "Connect through",
                    "remote-proxy-jump",
                    &self.f.proxy_jump,
                ));
            }
            KindChoice::Ftp => {
                form = form.child(text("Start folder", "remote-root", &self.f.root));
            }
            KindChoice::S3 | KindChoice::Storj => {
                form = form.child(text("Bucket", "remote-bucket", &self.f.bucket)).child(text(
                    "Folder in the bucket",
                    "remote-prefix",
                    &self.f.prefix,
                ));
            }
            KindChoice::Local => {}
        }
        if self.kind != KindChoice::Local {
            form = form.child(text("Connections at once", "remote-max-connections", &self.f.max_connections));
        }

        for (ix, note) in notes.into_iter().enumerate() {
            form = form.child(Alert::warning(("remote-warning", ix), note));
        }
        if self.kind != KindChoice::Local {
            let core = Core::get(cx);
            let where_ = match &core.secrets_error {
                Some(why) => format!("Passwords and keys cannot be stored on this computer yet: {why}"),
                None => format!("Passwords and keys are kept in: {}", core.secrets.describe()),
            };
            form = form.child(div().text_xs().text_color(muted).child(where_));
        }

        let existing = match &self.editing {
            Editing::Existing(name) => Some(name.clone()),
            _ => None,
        };
        form = form.child(
            h_flex()
                .flex_wrap()
                .gap_2()
                .pt_2()
                .child(
                    Button::new("remote-save")
                        .primary()
                        .label("Save")
                        .on_click(cx.listener(|this, _, window, cx| this.save(window, cx))),
                )
                .child(
                    Button::new("remote-test")
                        .label("Test connection")
                        .disabled(self.test == TestState::Running)
                        .on_click(cx.listener(|this, _, _, cx| this.test_connection(cx))),
                )
                .when_some(existing, |this, name| {
                    this.child(
                        Button::new("remote-remove")
                            .danger()
                            .label("Remove…")
                            .on_click(cx.listener(move |this, _, window, cx| this.remove(name.clone(), window, cx))),
                    )
                })
                .child(Button::new("remote-close").ghost().label("Close").on_click(cx.listener(|this, _, _, cx| {
                    this.stop_test();
                    this.editing = Editing::Nothing;
                    this.message = None;
                    cx.notify();
                }))),
        );
        form = match &self.test {
            TestState::Idle => form,
            TestState::Running => form.child(
                h_flex()
                    .gap_2()
                    .child(Spinner::new().small())
                    .child(ui::text("remote-test-result", "Connecting…").text_sm())
                    .child(Button::new("remote-test-stop").small().label("Stop").on_click(cx.listener(
                        |this, _, _, cx| {
                            this.stop_test();
                            cx.notify();
                        },
                    ))),
            ),
            TestState::Passed(text) => {
                form.child(ui::outcome("remote-test-result", true, text.clone()).text_sm().text_color(theme.success))
            }
            TestState::Failed(text) => form
                .child(
                    ui::outcome("remote-test-result", false, test_failure_text(text))
                        .text_sm()
                        .text_color(theme.danger),
                )
                .child(h_flex().child(Button::new("remote-test-details").small().label("Show details").on_click(
                    |_, window, cx| {
                        let lines = crate::log::lines_from("connection").iter().map(crate::log::Line::render).collect();
                        crate::logpage::open_details(
                            "Details of the connection test",
                            "What the connection reported in this session, oldest first.",
                            lines,
                            window,
                            cx,
                        );
                    },
                ))),
        };
        form.into_any_element()
    }
}

/// A bookmark was chosen: show it on the Files page.
pub struct OpenBookmark(pub Bookmark);

impl EventEmitter<OpenBookmark> for RemotesPage {}

impl Render for RemotesPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let remotes = self.state.read(cx).remotes.list.clone();
        let selected = match &self.editing {
            Editing::Existing(name) => Some(name.clone()),
            _ => None,
        };
        let form = (self.editing != Editing::Nothing).then(|| self.render_form(cx));
        let bookmarks = self.render_bookmarks(cx);
        let theme = cx.theme();
        let (muted, border, accent) = (theme.muted_foreground, theme.border, theme.accent);
        let (success, danger, radius) = (theme.success, theme.danger, theme.radius);

        let rows: Vec<_> = remotes
            .iter()
            .map(|remote| {
                let name = remote.name.clone();
                let doomed = name.clone();
                let plain = matches!(&remote.kind, RemoteKind::Ftp { security: FtpSecurityKind::Plain, .. });
                ui::region(SharedString::from(format!("remote-{name}")))
                    .v_flex()
                    .px_3()
                    .py_2()
                    .cursor_pointer()
                    .border_b_1()
                    .border_color(border)
                    .when(selected.as_deref() == Some(name.as_str()), |this| this.bg(accent))
                    .child(
                        h_flex()
                            .gap_2()
                            .justify_between()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .min_w_0()
                                    .child(div().font_medium().truncate().child(name.clone()))
                                    .when(plain, |this| this.child(Tag::warning().small().child("not encrypted"))),
                            )
                            .child(
                                Button::new(SharedString::from(format!("remote-{name}-remove")))
                                    .xsmall()
                                    .ghost()
                                    .icon(IconName::Close)
                                    .accessibility_label(format!("Remove the remote {name}"))
                                    .tooltip("Remove this remote")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        // The card behind opens the editor; the button only removes.
                                        cx.stop_propagation();
                                        this.remove(doomed.clone(), window, cx);
                                    })),
                            ),
                    )
                    .child(div().text_xs().text_color(muted).truncate().child(remote.kind.summary()))
                    .on_click(cx.listener(move |this, _, window, cx| this.edit(&name, window, cx)))
            })
            .collect();

        h_flex()
            .id("remotes-page")
            .size_full()
            .items_stretch()
            .child(
                v_flex()
                    .w(px(320.))
                    .flex_shrink_0()
                    .min_h_0()
                    .border_r_1()
                    .border_color(border)
                    .child(
                        h_flex().p_3().gap_2().border_b_1().border_color(border).child(
                            Button::new("remote-add")
                                .primary()
                                .small()
                                .label("Add remote")
                                .on_click(cx.listener(|this, _, window, cx| this.start_new(window, cx))),
                        ),
                    )
                    .child(
                        div().flex_1().min_h_0().child(
                            v_flex()
                                .id("remote-rows")
                                .size_full()
                                .when(rows.is_empty(), |this| {
                                    this.child(
                                        ui::text(
                                            "remotes-empty",
                                            "No remotes yet. Add a server or bucket to browse it on the Files page.",
                                        )
                                        .p_3()
                                        .text_sm()
                                        .text_color(muted),
                                    )
                                })
                                .children(rows)
                                .child(bookmarks)
                                .overflow_y_scrollbar(),
                        ),
                    )
                    .child(
                        v_flex()
                            .gap_2()
                            .p_3()
                            .border_t_1()
                            .border_color(border)
                            .child(div().text_sm().child("Import saved connections"))
                            .child(Input::new(&self.f.import_path).id("import-path").aria_label("File to import remotes from").small())
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(Button::new("import-rclone").small().label("From rclone").on_click(cx.listener(
                                        |this, _, _, cx| this.import(true, cx),
                                    )))
                                    .child(Button::new("import-filezilla").small().label("From FileZilla").on_click(
                                        cx.listener(|this, _, _, cx| this.import(false, cx)),
                                    )),
                            )
                            .child(div().text_xs().text_color(muted).child(
                                "Passwords found in the file go to this computer's credential store, not into the remotes file.",
                            )),
                    ),
            )
            .child(
                div().flex_1().min_w_0().min_h_0().child(
                    v_flex()
                        .id("remote-form")
                        .size_full()
                        .p_6()
                        .gap_4()
                        .when_some(self.message.clone(), |this, (ok, text)| {
                            this.child(
                                ui::outcome("remote-message", ok, text)
                                    .p_3()
                                    .rounded(radius)
                                    .border_1()
                                    .border_color(if ok { success } else { danger })
                                    .text_sm()
                                    .text_color(if ok { success } else { danger }),
                            )
                        })
                        .children(
                            self.import_notes
                                .iter()
                                .enumerate()
                                .map(|(ix, note)| Alert::info(("import-note", ix), note.clone())),
                        )
                        .child(match form {
                            Some(form) => form,
                            None => div()
                                .text_sm()
                                .text_color(muted)
                                .child("Choose a remote on the left to change it, or add a new one.")
                                .into_any_element(),
                        })
                        .overflow_y_scrollbar(),
                ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_connection_test_says_what_is_safe_and_what_to_do() {
        assert_eq!(
            test_failure_text("the server refused the password."),
            "The connection did not work: the server refused the password. Nothing was saved or changed on the server. Check the address, the port and the sign-in above, then test again."
        );
    }

    fn sftp() -> FormValues {
        FormValues {
            name: "media".into(),
            kind: KindChoice::Sftp,
            host: " files.example.com ".into(),
            user: "edit".into(),
            ..Default::default()
        }
    }

    #[test]
    fn sftp_form_becomes_a_remote() {
        let r = build_remote(&sftp()).unwrap();
        assert_eq!(r.name, "media");
        assert_eq!(
            r.kind,
            RemoteKind::Sftp {
                host: "files.example.com".into(),
                port: 22,
                user: "edit".into(),
                auth: SftpAuthKind::Password,
                key_file: String::new(),
                root: String::new(),
                proxy_jump: String::new(),
            }
        );
        assert_eq!(secret_fields(&r.kind), [("password", "Password")]);
        assert!(warnings(&r).is_empty());
        // What is saved loads back into the same form.
        assert_eq!(build_remote(&FormValues::from_remote(&r)).unwrap(), r);

        let key = FormValues {
            auth: SftpAuthKind::KeyFile,
            key_file: "~/.ssh/id_ed25519".into(),
            port: "2222".into(),
            ..sftp()
        };
        let r = build_remote(&key).unwrap();
        assert!(matches!(&r.kind, RemoteKind::Sftp { port: 2222, .. }));
        assert_eq!(secret_fields(&r.kind)[0].0, "key_passphrase");
        let agent = build_remote(&FormValues { auth: SftpAuthKind::Agent, ..sftp() }).unwrap();
        assert!(secret_fields(&agent.kind).is_empty());
    }

    #[test]
    fn missing_and_wrong_fields_are_named() {
        let e = |v: FormValues| build_remote(&v).unwrap_err();
        assert!(e(FormValues { name: " ".into(), ..sftp() }).contains("Give the remote a name"));
        assert!(e(FormValues { name: "x".into(), ..sftp() }).contains("at least two characters"));
        assert!(e(FormValues { name: "local".into(), ..sftp() }).contains("special meaning"));
        assert_eq!(e(FormValues { host: "".into(), ..sftp() }), "The server name is needed.");
        assert_eq!(e(FormValues { user: "".into(), ..sftp() }), "The user name is needed.");
        assert!(e(FormValues { port: "70000".into(), ..sftp() }).contains("1 to 65535"));
        assert!(e(FormValues { auth: SftpAuthKind::KeyFile, ..sftp() }).contains("private key file"));
        assert!(e(FormValues { max_connections: "lots".into(), ..sftp() }).contains("Connections at once"));
        assert!(
            e(FormValues { kind: KindChoice::S3, provider: "custom".into(), access_key: "AK".into(), ..sftp() })
                .contains("endpoint")
        );
        assert_eq!(e(FormValues { kind: KindChoice::S3, ..sftp() }), "The access key is needed.");
        assert_eq!(e(FormValues { kind: KindChoice::Local, ..sftp() }), "The folder is needed.");
    }

    #[test]
    fn plain_ftp_and_storj_gateway_carry_the_same_warnings_as_the_command_line() {
        let ftp = |security| build_remote(&FormValues { kind: KindChoice::Ftp, security, ..sftp() }).unwrap();
        let plain = ftp(FtpSecurityKind::Plain);
        assert_eq!(warnings(&plain), ["media uses plain FTP. Passwords and files travel unencrypted."]);
        assert!(warnings(&ftp(FtpSecurityKind::ExplicitTls)).is_empty());
        assert!(matches!(ftp(FtpSecurityKind::ImplicitTls).kind, RemoteKind::Ftp { port: 990, .. }));
        // Anonymous FTP has no password field.
        let anonymous = build_remote(&FormValues { kind: KindChoice::Ftp, user: "".into(), ..sftp() }).unwrap();
        assert!(secret_fields(&anonymous.kind).is_empty());

        let storj = |mode| build_remote(&FormValues { kind: KindChoice::Storj, mode, ..sftp() }).unwrap();
        assert!(warnings(&storj(StorjMode::Native)).is_empty());
        for mode in [StorjMode::Gateway, StorjMode::Automatic] {
            let w = warnings(&storj(mode));
            assert_eq!(w.len(), 1);
            assert!(w[0].contains("Storj's servers hold the encryption key"), "{}", w[0]);
        }
        assert_eq!(secret_fields(&storj(StorjMode::Native).kind), [("access_grant", "Access grant")]);
        assert_eq!(secret_fields(&storj(StorjMode::Gateway).kind), [("gateway_secret_key", "Gateway secret key")]);
        assert_eq!(secret_fields(&storj(StorjMode::Automatic).kind).len(), 2);
    }

    #[test]
    fn s3_providers_round_trip() {
        for (provider, _, _) in PROVIDERS {
            let v = FormValues {
                kind: KindChoice::S3,
                provider: provider.into(),
                endpoint: "https://s3.example.com".into(),
                access_key: "AKIA".into(),
                bucket: "masters".into(),
                ..sftp()
            };
            let r = build_remote(&v).unwrap();
            assert!(
                matches!(&r.kind, RemoteKind::S3 { provider: p, bucket, .. } if p == provider && bucket == "masters")
            );
            assert_eq!(secret_fields(&r.kind), [("secret_key", "Secret key")]);
            assert_eq!(build_remote(&FormValues::from_remote(&r)).unwrap(), r);
        }
    }

    #[test]
    fn typed_secrets_are_used_for_a_test_without_being_stored() {
        let base: Arc<dyn SecretStore> = Arc::new(ls_config::MemorySecretStore::default());
        base.set("remote/media/password", "saved").unwrap();
        let overlay = WithTyped {
            base: base.clone(),
            typed: HashMap::from([("remote/media/password".to_string(), "typed".to_string())]),
        };
        assert_eq!(overlay.get("remote/media/password").unwrap().as_deref(), Some("typed"));
        assert_eq!(base.get("remote/media/password").unwrap().as_deref(), Some("saved"), "the store is untouched");
        assert_eq!(overlay.get("remote/other/password").unwrap(), None);
    }

    #[test]
    fn imported_secrets_go_to_the_store_and_not_into_the_remotes_file() {
        let conf = "[nas]\ntype = sftp\nhost = nas.example\nuser = edit\npass = ignored-obscured\n\n[b2]\ntype = s3\nprovider = Backblaze\naccess_key_id = KEYID\nsecret_access_key = TOPSECRETVALUE\n";
        let mut remotes = Remotes::default();
        let imported = ls_remotes::import::import_rclone(conf, &remotes);
        let store = ls_config::MemorySecretStore::default();
        let names = apply_import(imported, &mut remotes, &store).unwrap();
        assert!(names.contains(&"b2".to_string()), "{names:?}");
        assert_eq!(store.get(&remote_key("b2", "secret_key")).unwrap().as_deref(), Some("TOPSECRETVALUE"));
        let file = format!("{remotes:?}");
        assert!(!file.contains("TOPSECRETVALUE"), "{file}");
    }
}
