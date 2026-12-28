//! Turns saved remote profiles (`ls-config`) into connected backends.
//! Credentials come from the secret store and never from the profile file (SEC-1).

mod hybrid;
pub mod import;

use async_trait::async_trait;
use ls_backend_ftp::{FtpBackend, FtpConfig, FtpSecurity};
use ls_backend_s3::{S3Backend, S3Config, S3Provider};
use ls_backend_sftp::{HostKeyPolicy, SftpAuth, SftpBackend, SftpConfig, from_ssh_config};
use ls_backend_storj::{StorjBackend, StorjConfig};
use ls_backends::LocalBackend;
use ls_config::{
    FtpSecurityKind, Paths, Remote, RemoteKind, Remotes, SecretStore, SftpAuthKind, StorjMode, remote_key,
};
use ls_engine::Resolver;
use ls_vfs::{DynBackend, Error, ErrorKind, Result};
use std::sync::Arc;

pub use hybrid::StorjAuto;

/// Questions a connection may need answered by a person.
pub trait Prompter: Send + Sync + 'static {
    /// BE-2: an unknown host key. A *changed* key never reaches this; it is refused.
    fn trust_host(&self, _host: &str, _key_type: &str, _fingerprint: &str) -> bool {
        false
    }
    /// A password, passphrase or one-time code. `None` = cancelled / not available.
    fn ask(&self, _prompt: &str, _echo: bool) -> Option<String> {
        None
    }
}

/// Never asks: unknown hosts are refused and missing secrets are errors (CLI-3).
pub struct NoPrompt;
impl Prompter for NoPrompt {}

fn cfg_err(e: ls_config::ConfigError) -> Error {
    Error::other(e)
}

fn secret(secrets: &dyn SecretStore, remote: &str, field: &str) -> Result<Option<String>> {
    // CLI-4: an environment variable may supply a secret for unattended runs.
    let env = format!(
        "LSYNC_{}_{}",
        remote.to_uppercase().replace(|c: char| !c.is_ascii_alphanumeric(), "_"),
        field.to_uppercase()
    );
    if let Ok(v) = std::env::var(&env)
        && !v.is_empty()
    {
        return Ok(Some(v));
    }
    secrets.get(&remote_key(remote, field)).map_err(cfg_err)
}

fn need_secret(
    secrets: &dyn SecretStore,
    prompter: &dyn Prompter,
    remote: &str,
    field: &str,
    what: &str,
) -> Result<String> {
    if let Some(s) = secret(secrets, remote, field)? {
        return Ok(s);
    }
    prompter.ask(what, false).filter(|s| !s.is_empty()).ok_or_else(|| {
        Error::new(
            ErrorKind::Auth,
            format!(
                "{remote}: no {} is stored. Add it with: lsync remote secret {remote} {field}",
                field.replace('_', " ")
            ),
        )
    })
}

fn s3_provider(name: &str) -> Result<S3Provider> {
    Ok(match name.to_ascii_lowercase().replace('_', "-").as_str() {
        "aws" | "s3" | "amazon" => S3Provider::Aws,
        "storj" | "storj-gateway" => S3Provider::StorjGateway,
        "b2" | "backblaze" | "backblaze-b2" => S3Provider::BackblazeB2,
        "r2" | "cloudflare" | "cloudflare-r2" => S3Provider::CloudflareR2,
        "wasabi" => S3Provider::Wasabi,
        "minio" => S3Provider::Minio,
        "custom" | "other" | "" => S3Provider::Custom,
        other => {
            return Err(Error::other(format!(
                "unknown S3 provider {other:?}: use aws, storj-gateway, backblaze-b2, cloudflare-r2, wasabi, minio or custom"
            )));
        }
    })
}

fn opt(s: &str) -> Option<String> {
    (!s.trim().is_empty()).then(|| s.trim().to_string())
}

/// A path as saved for a remote, with `~` at the start written out.
pub fn expand_home(p: &str) -> std::path::PathBuf {
    if let Some(rest) = p.strip_prefix("~/").or_else(|| p.strip_prefix("~\\"))
        && let Some(home) = std::env::home_dir()
    {
        return home.join(rest);
    }
    p.into()
}

fn sftp_config(
    r: &Remote,
    secrets: &Arc<dyn SecretStore>,
    prompter: &Arc<dyn Prompter>,
    paths: &Paths,
) -> Result<SftpConfig> {
    let RemoteKind::Sftp { host, port, user, auth, key_file, root, proxy_jump } = &r.kind else {
        return Err(Error::other("not an SFTP remote"));
    };
    // BE-1: `~/.ssh/config` supplies whatever the profile leaves open.
    let from_cfg = from_ssh_config(host);
    let label = format!("{user}@{host}");
    let p2 = prompter.clone();
    let auth = match auth {
        SftpAuthKind::Password => SftpAuth::Password(need_secret(
            secrets.as_ref(),
            prompter.as_ref(),
            &r.name,
            "password",
            &format!("Password for {label}"),
        )?),
        SftpAuthKind::KeyFile => {
            let path = if key_file.trim().is_empty() {
                match from_cfg.as_ref().map(|c| &c.auth) {
                    Some(SftpAuth::KeyFile { path, .. }) => path.clone(),
                    _ => return Err(Error::new(ErrorKind::Auth, format!("{}: no key file is set", r.name))),
                }
            } else {
                expand_home(key_file)
            };
            SftpAuth::KeyFile { path, passphrase: secret(secrets.as_ref(), &r.name, "key_passphrase")? }
        }
        SftpAuthKind::Agent => SftpAuth::Agent,
        SftpAuthKind::KeyboardInteractive => {
            SftpAuth::KeyboardInteractive(Arc::new(move |prompt: &str, echo: bool| p2.ask(prompt, echo)))
        }
    };
    let mut c = SftpConfig::new(host.clone(), user.clone(), auth);
    c.port = *port;
    if let Some(f) = &from_cfg {
        c.host = f.host.clone();
        if *port == 22 {
            c.port = f.port;
        }
        if user.is_empty() {
            c.user = f.user.clone();
        }
        c.proxy_jump = f.proxy_jump.clone();
    }
    c.root = root.clone();
    if r.max_connections > 0 {
        c.max_connections = r.max_connections;
    }
    c.known_hosts = paths.known_hosts_file();
    let p3 = prompter.clone();
    c.host_key_policy =
        HostKeyPolicy::AskUnknown(Arc::new(move |host: &str, kind: &str, fp: &str| p3.trust_host(host, kind, fp)));
    if let Some(j) = opt(proxy_jump) {
        let jump = from_ssh_config(&j).unwrap_or_else(|| {
            let (ju, rest) = j.split_once('@').map(|(u, h)| (u.to_string(), h)).unwrap_or((c.user.clone(), j.as_str()));
            let (jh, jp) = match rest.rsplit_once(':') {
                Some((h, p)) if p.parse::<u16>().is_ok() => (h, p.parse().unwrap_or(22)),
                _ => (rest, 22),
            };
            let mut jc = SftpConfig::new(jh, ju, SftpAuth::Agent);
            jc.port = jp;
            jc
        });
        c.proxy_jump = Some(Box::new(jump));
    }
    // Every host on the way is checked, and asked about, like the last one.
    let (policy, known) = (c.host_key_policy.clone(), c.known_hosts.clone());
    let mut hop = c.proxy_jump.as_deref_mut();
    while let Some(j) = hop {
        j.host_key_policy = policy.clone();
        j.known_hosts = known.clone();
        hop = j.proxy_jump.as_deref_mut();
    }
    Ok(c)
}

/// Connect one profile.
pub async fn connect(
    r: &Remote,
    secrets: &Arc<dyn SecretStore>,
    prompter: &Arc<dyn Prompter>,
    paths: &Paths,
) -> Result<DynBackend> {
    match &r.kind {
        RemoteKind::Local { path } => Ok(Arc::new(LocalBackend::rooted(expand_home(path)))),
        RemoteKind::Sftp { .. } => {
            let cfg = sftp_config(r, secrets, prompter, paths)?;
            Ok(Arc::new(SftpBackend::connect(cfg).await?))
        }
        RemoteKind::Ftp { host, port, user, security, root, pinned_cert_sha256 } => {
            if !pinned_cert_sha256.trim().is_empty() {
                return Err(Error::new(
                    ErrorKind::Unsupported,
                    format!("{}: pinned certificates for FTPS are not supported yet", r.name),
                ));
            }
            let anonymous = user.is_empty() || user.eq_ignore_ascii_case("anonymous");
            let password = if anonymous {
                secret(secrets.as_ref(), &r.name, "password")?.unwrap_or_default()
            } else {
                need_secret(
                    secrets.as_ref(),
                    prompter.as_ref(),
                    &r.name,
                    "password",
                    &format!("Password for {user}@{host}"),
                )?
            };
            let cfg = FtpConfig {
                host: host.clone(),
                port: *port,
                user: user.clone(),
                password,
                security: match security {
                    FtpSecurityKind::ExplicitTls => FtpSecurity::ExplicitTls,
                    FtpSecurityKind::ImplicitTls => FtpSecurity::ImplicitTls,
                    FtpSecurityKind::Plain => FtpSecurity::Plain,
                },
                root: root.clone(),
                // A writer or read stream holds a connection; fewer than 2 can deadlock.
                max_connections: if r.max_connections > 0 { r.max_connections.max(2) } else { 4 },
                ..Default::default()
            };
            Ok(Arc::new(FtpBackend::connect(cfg).await?))
        }
        RemoteKind::S3 { provider, endpoint, region, access_key, bucket, prefix } => {
            let cfg = S3Config {
                provider: s3_provider(provider)?,
                endpoint: opt(endpoint),
                region: opt(region),
                access_key: access_key.clone(),
                secret_key: need_secret(secrets.as_ref(), prompter.as_ref(), &r.name, "secret_key", "Secret key")?,
                session_token: secret(secrets.as_ref(), &r.name, "session_token")?,
                bucket: opt(bucket),
                prefix: prefix.clone(),
                path_style: None,
                max_connections: r.max_connections,
            };
            Ok(Arc::new(S3Backend::connect(cfg).await?))
        }
        RemoteKind::Storj { mode, bucket, prefix, gateway_endpoint, gateway_access_key } => {
            let grant = secret(secrets.as_ref(), &r.name, "access_grant")?;
            let gw_secret = secret(secrets.as_ref(), &r.name, "gateway_secret_key")?;
            let has_gateway = !gateway_access_key.is_empty() && gw_secret.is_some();
            let native = || async {
                let grant = grant.clone().ok_or_else(|| {
                    Error::new(
                        ErrorKind::Auth,
                        format!(
                            "{}: no access grant is stored. Add it with: lsync remote secret {} access_grant",
                            r.name, r.name
                        ),
                    )
                })?;
                let cfg = StorjConfig {
                    access_grant: grant,
                    bucket: opt(bucket),
                    prefix: prefix.clone(),
                    helper_path: None,
                    max_concurrent_segments: 0,
                    fake: false,
                    test_part_size: None,
                    test_read_delay_ms: 0,
                };
                StorjBackend::connect(cfg).await
            };
            let gateway = || async {
                let secret_key = gw_secret.clone().ok_or_else(|| {
                    Error::new(
                        ErrorKind::Auth,
                        format!("{}: no gateway secret key is stored. Add it with: lsync remote secret {} gateway_secret_key", r.name, r.name),
                    )
                })?;
                let cfg = S3Config {
                    provider: S3Provider::StorjGateway,
                    endpoint: opt(gateway_endpoint),
                    region: None,
                    access_key: gateway_access_key.clone(),
                    secret_key,
                    session_token: None,
                    bucket: opt(bucket),
                    prefix: prefix.clone(),
                    path_style: None,
                    max_connections: r.max_connections,
                };
                S3Backend::connect(cfg).await
            };
            // BE-8: the gateway is used only when the user chose it (or automatic).
            match mode {
                StorjMode::Native => Ok(Arc::new(native().await?)),
                StorjMode::Gateway => Ok(Arc::new(gateway().await?)),
                StorjMode::Automatic => match (grant.is_some(), has_gateway) {
                    (true, true) => Ok(Arc::new(StorjAuto::new(Arc::new(native().await?), Arc::new(gateway().await?)))),
                    (true, false) => Ok(Arc::new(native().await?)),
                    (false, true) => Ok(Arc::new(gateway().await?)),
                    (false, false) => Err(Error::new(
                        ErrorKind::Auth,
                        format!("{}: neither an access grant nor gateway credentials are stored", r.name),
                    )),
                },
            }
        }
    }
}

/// Resolves remote names against the saved profiles. The profile file is
/// read on each new connection, so edits apply without a restart.
pub struct ConfigResolver {
    pub paths: Paths,
    pub secrets: Arc<dyn SecretStore>,
    pub prompter: Arc<dyn Prompter>,
}

impl ConfigResolver {
    pub fn new(paths: Paths, secrets: Arc<dyn SecretStore>, prompter: Arc<dyn Prompter>) -> Self {
        Self { paths, secrets, prompter }
    }
}

#[async_trait]
impl Resolver for ConfigResolver {
    async fn backend(&self, remote: &str) -> Result<DynBackend> {
        if remote.is_empty() {
            return Ok(Arc::new(LocalBackend::whole_machine()));
        }
        let remotes = Remotes::load(&self.paths).map_err(cfg_err)?;
        let r = remotes.get(remote).ok_or_else(|| {
            // Say so when the name is in the file but was set aside as unusable.
            match remotes.rejected.iter().find(|x| x.remote.name == remote) {
                Some(x) => {
                    Error::new(ErrorKind::InvalidPath, format!("the remote {remote:?} cannot be used: {}", x.reason))
                }
                None => Error::new(
                    ErrorKind::NotFound,
                    format!("there is no remote named {remote:?} (see: lsync remote list)"),
                ),
            }
        })?;
        connect(r, &self.secrets, &self.prompter, &self.paths).await
    }
}

/// Engine settings from the saved configuration. `now` is the local
/// `(weekday with Monday = 0, minute of the day)`, for the bandwidth schedule (XFER-21).
pub fn engine_settings(s: &ls_config::Settings, remotes: &Remotes, now: (u8, u16)) -> ls_engine::EngineSettings {
    let (down, up) = s.limits_at(now.0, now.1);
    let t = &s.transfers;
    ls_engine::EngineSettings {
        parallel_large_files: t.parallel_large_files,
        parallel_small_files: t.parallel_small_files,
        segment_threshold: t.segment_threshold_mib << 20,
        initial_connections: t.initial_connections,
        max_connections: t.max_connections_per_file,
        retries: t.retries,
        memory_bytes: t.memory_mib << 20,
        limit_down_bps: down,
        limit_up_bps: up,
        confirm_emulated_over: s.ui.confirm_emulated_over,
        endpoint_connections: remotes
            .list
            .iter()
            .filter(|r| r.max_connections > 0)
            .map(|r| (r.name.clone(), r.max_connections))
            .collect(),
        ..Default::default()
    }
}

/// Job options from the saved configuration.
pub fn job_options(s: &ls_config::Settings) -> ls_engine::JobOptions {
    use ls_config::{ConflictSetting as C, VerifySetting as V};
    ls_engine::JobOptions {
        conflict: match s.transfers.conflict {
            C::Ask => ls_engine::ConflictPolicy::Ask,
            C::Overwrite => ls_engine::ConflictPolicy::Overwrite,
            C::OverwriteIfNewer => ls_engine::ConflictPolicy::OverwriteIfNewer,
            C::OverwriteIfSizeDiffers => ls_engine::ConflictPolicy::OverwriteIfSizeDiffers,
            C::Resume => ls_engine::ConflictPolicy::Resume,
            C::Rename => ls_engine::ConflictPolicy::Rename,
            C::Skip => ls_engine::ConflictPolicy::Skip,
        },
        verify: match s.transfers.verify {
            V::Auto => ls_engine::VerifyMode::Auto,
            V::Fast => ls_engine::VerifyMode::Fast,
            V::ReadBack => ls_engine::VerifyMode::ReadBack,
        },
        direct_write: s.transfers.direct_write,
        preserve_mtime: s.transfers.preserve_mtime,
        ..Default::default()
    }
}

/// Remove every stored secret of a remote (when it is deleted or renamed).
pub fn forget_secrets(r: &Remote, secrets: &dyn SecretStore) -> Result<()> {
    for f in r.kind.secret_fields() {
        secrets.delete(&remote_key(&r.name, f)).map_err(cfg_err)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ls_config::MemorySecretStore;

    #[tokio::test]
    async fn local_profile_and_missing_names() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path().join("cfg"));
        let data = dir.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("hello.txt"), "hi").unwrap();
        let mut remotes = Remotes::load(&paths).unwrap();
        remotes
            .upsert(Remote {
                name: "stuff".into(),
                kind: RemoteKind::Local { path: data.display().to_string() },
                max_connections: 0,
            })
            .unwrap();
        remotes.save(&paths).unwrap();
        let res = ConfigResolver::new(paths, Arc::new(MemorySecretStore::default()), Arc::new(NoPrompt));
        let b = res.backend("stuff").await.unwrap();
        assert_eq!(ls_vfs::read_all(b.as_ref(), &ls_vfs::VPath::parse("hello.txt").unwrap()).await.unwrap(), b"hi");
        let e = res.backend("nope").await.err().unwrap();
        assert_eq!(e.kind, ErrorKind::NotFound);
        assert!(res.backend("").await.is_ok());
    }

    #[tokio::test]
    async fn missing_secrets_say_how_to_add_them() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path().to_path_buf());
        let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::default());
        let prompter: Arc<dyn Prompter> = Arc::new(NoPrompt);
        let r = Remote {
            name: "vault".into(),
            kind: RemoteKind::Storj {
                mode: StorjMode::Gateway,
                bucket: String::new(),
                prefix: String::new(),
                gateway_endpoint: String::new(),
                gateway_access_key: "key".into(),
            },
            max_connections: 0,
        };
        let e = connect(&r, &secrets, &prompter, &paths).await.err().unwrap();
        assert_eq!(e.kind, ErrorKind::Auth);
        assert!(e.message.contains("lsync remote secret vault gateway_secret_key"), "{e}");
        // BE-8: with only a grant stored, "native" never falls back to the gateway.
        let r2 = Remote {
            kind: RemoteKind::Storj {
                mode: StorjMode::Native,
                bucket: String::new(),
                prefix: String::new(),
                gateway_endpoint: String::new(),
                gateway_access_key: "key".into(),
            },
            ..r
        };
        secrets.set(&remote_key("vault", "gateway_secret_key"), "s").unwrap();
        let e = connect(&r2, &secrets, &prompter, &paths).await.err().unwrap();
        assert!(e.message.contains("access grant"), "{e}");
    }

    #[test]
    fn provider_names() {
        assert_eq!(s3_provider("AWS").unwrap(), S3Provider::Aws);
        assert_eq!(s3_provider("backblaze_b2").unwrap(), S3Provider::BackblazeB2);
        assert!(s3_provider("dropbox").is_err());
    }
}
