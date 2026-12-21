//! Reading `~/.ssh/config` (BE-1): `HostName`, `Port`, `User`, `IdentityFile`
//! and `ProxyJump`. `Include` and `Match` are not evaluated.

use crate::{HostKeyPolicy, SftpAuth, SftpConfig};
use std::path::{Path, PathBuf};

const MAX_JUMP_DEPTH: usize = 8;

/// Build a configuration for `host_alias` from `~/.ssh/config`.
///
/// Returns `None` when the file cannot be read or no `Host` block names the
/// alias (a bare `Host *` block alone does not count). Authentication is the
/// first `IdentityFile` (without passphrase) or, without one, the SSH agent;
/// the host-key policy is `Strict`. Callers adjust those as needed.
pub fn from_ssh_config(host_alias: &str) -> Option<SftpConfig> {
    let home = std::env::home_dir()?;
    let text = std::fs::read_to_string(home.join(".ssh").join("config")).ok()?;
    parse_ssh_config(&text, host_alias, &home)
}

/// Like [`from_ssh_config`], for the given file content and home folder.
pub fn parse_ssh_config(text: &str, host_alias: &str, home: &Path) -> Option<SftpConfig> {
    resolve(text, host_alias, home, 0, true)
}

#[derive(Default)]
struct Found {
    named: bool,
    host_name: Option<String>,
    port: Option<u16>,
    user: Option<String>,
    identity: Option<String>,
    proxy_jump: Option<String>,
}

fn wildcard_match(pattern: &[u8], text: &[u8]) -> bool {
    match pattern.split_first() {
        None => text.is_empty(),
        Some((b'*', rest)) => (0..=text.len()).any(|i| wildcard_match(rest, &text[i..])),
        Some((b'?', rest)) => !text.is_empty() && wildcard_match(rest, &text[1..]),
        Some((c, rest)) => text.first().is_some_and(|t| t.eq_ignore_ascii_case(c)) && wildcard_match(rest, &text[1..]),
    }
}

/// Split a config line into keyword and argument (`Key value` or `Key=value`).
fn split_line(line: &str) -> Option<(String, &str)> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let end = line.find(|c: char| c.is_whitespace() || c == '=').unwrap_or(line.len());
    let (key, rest) = line.split_at(end);
    let value = rest.trim_start_matches(|c: char| c.is_whitespace() || c == '=').trim();
    Some((key.to_ascii_lowercase(), value))
}

fn unquote(v: &str) -> &str {
    v.strip_prefix('"').and_then(|s| s.strip_suffix('"')).unwrap_or(v)
}

fn scan(text: &str, alias: &str) -> Found {
    let mut found = Found::default();
    // Options before the first `Host` line apply to every host.
    let mut active = true;
    for line in text.lines() {
        let Some((key, value)) = split_line(line) else { continue };
        match key.as_str() {
            "host" => {
                let patterns: Vec<&str> = value.split_whitespace().map(unquote).collect();
                let negated = patterns
                    .iter()
                    .any(|p| p.strip_prefix('!').is_some_and(|n| wildcard_match(n.as_bytes(), alias.as_bytes())));
                let positive: Vec<&&str> = patterns
                    .iter()
                    .filter(|p| !p.starts_with('!') && wildcard_match(p.as_bytes(), alias.as_bytes()))
                    .collect();
                active = !negated && !positive.is_empty();
                if active && positive.iter().any(|p| **p != "*") {
                    found.named = true;
                }
            }
            // Conditions of `Match` are not evaluated, so its block is skipped.
            "match" => active = false,
            _ if !active => {}
            // As in OpenSSH, the first value obtained for an option wins.
            "hostname" => found.host_name = found.host_name.take().or_else(|| Some(unquote(value).to_string())),
            "port" => found.port = found.port.or_else(|| unquote(value).parse().ok()),
            "user" => found.user = found.user.take().or_else(|| Some(unquote(value).to_string())),
            "identityfile" => found.identity = found.identity.take().or_else(|| Some(unquote(value).to_string())),
            "proxyjump" => found.proxy_jump = found.proxy_jump.take().or_else(|| Some(unquote(value).to_string())),
            _ => {}
        }
    }
    found
}

fn local_user() -> String {
    std::env::var("USER").or_else(|_| std::env::var("USERNAME")).unwrap_or_default()
}

fn expand_path(raw: &str, home: &Path, host: &str, user: &str) -> PathBuf {
    let expanded = raw
        .replace("%d", &home.to_string_lossy())
        .replace("%h", host)
        .replace("%r", user)
        .replace("%u", &local_user())
        .replace("%%", "%");
    match expanded.strip_prefix("~/").or_else(|| expanded.strip_prefix("~\\")) {
        Some(rest) => home.join(rest),
        None if expanded == "~" => home.to_path_buf(),
        None => PathBuf::from(expanded),
    }
}

/// `[user@]host[:port]`, also `[v6]:port` and `ssh://` URIs.
fn parse_jump(spec: &str) -> (Option<String>, String, Option<u16>) {
    let spec = spec.strip_prefix("ssh://").unwrap_or(spec).trim_end_matches('/');
    let (user, rest) = match spec.rsplit_once('@') {
        Some((u, r)) => (Some(u.to_string()), r),
        None => (None, spec),
    };
    if let Some(v6) = rest.strip_prefix('[')
        && let Some((host, tail)) = v6.split_once(']')
    {
        return (user, host.to_string(), tail.strip_prefix(':').and_then(|p| p.parse().ok()));
    }
    match rest.rsplit_once(':') {
        // More than one colon without brackets is a bare IPv6 address.
        Some((h, p)) if !h.contains(':') => match p.parse() {
            Ok(port) => (user, h.to_string(), Some(port)),
            Err(_) => (user, rest.to_string(), None),
        },
        _ => (user, rest.to_string(), None),
    }
}

fn resolve(text: &str, alias: &str, home: &Path, depth: usize, require_named: bool) -> Option<SftpConfig> {
    if depth > MAX_JUMP_DEPTH {
        return None;
    }
    let found = scan(text, alias);
    if require_named && !found.named {
        return None;
    }
    let host = found.host_name.map(|h| h.replace("%h", alias).replace("%%", "%")).unwrap_or_else(|| alias.to_string());
    let user = found.user.unwrap_or_else(local_user);
    let auth = match &found.identity {
        Some(raw) if !raw.eq_ignore_ascii_case("none") => {
            SftpAuth::KeyFile { path: expand_path(raw, home, &host, &user), passphrase: None }
        }
        _ => SftpAuth::Agent,
    };
    let mut cfg = SftpConfig::new(host, user, auth);
    cfg.port = found.port.unwrap_or(22);
    cfg.host_key_policy = HostKeyPolicy::Strict;

    // `ProxyJump a,b` means: reach `a` directly, `b` through `a`, the target through `b`.
    if let Some(spec) = found.proxy_jump.filter(|s| !s.eq_ignore_ascii_case("none")) {
        let mut chain: Option<Box<SftpConfig>> = None;
        for hop in spec.split(',').map(str::trim).filter(|h| !h.is_empty()) {
            let (hop_user, hop_host, hop_port) = parse_jump(hop);
            // A hop may itself be an alias with its own settings (and its own ProxyJump).
            let mut hop_cfg = resolve(text, &hop_host, home, depth + 1, false)?;
            if let Some(u) = hop_user {
                hop_cfg.user = u;
            }
            if let Some(p) = hop_port {
                hop_cfg.port = p;
            }
            if let Some(previous) = chain.take() {
                // An explicit chain replaces whatever jump the hop's own block named.
                hop_cfg.proxy_jump = Some(previous);
            }
            chain = Some(Box::new(hop_cfg));
        }
        cfg.proxy_jump = chain;
    }
    Some(cfg)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONFIG: &str = r#"
# global defaults come last in real files, but first-match-wins either way
Host bastion
    HostName bastion.example.org
    User jump
    Port 2200
    IdentityFile ~/.ssh/id_bastion

Host web-* !web-old
    HostName %h.internal
    User deploy
    ProxyJump bastion

Host db
    HostName=10.0.0.5
    ProxyJump admin@gate.example.org:2022,bastion
    IdentityFile "%d/keys/db key"

Match host something
    User wrong

Host *
    User fallback
    Port 2222
"#;

    fn home() -> PathBuf {
        PathBuf::from("/home/me")
    }

    #[test]
    fn plain_host() {
        let c = parse_ssh_config(CONFIG, "bastion", &home()).unwrap();
        assert_eq!((c.host.as_str(), c.port, c.user.as_str()), ("bastion.example.org", 2200, "jump"));
        assert!(
            matches!(&c.auth, SftpAuth::KeyFile { path, passphrase: None } if path == &home().join(".ssh/id_bastion"))
        );
        assert!(c.proxy_jump.is_none());
        assert!(matches!(c.host_key_policy, HostKeyPolicy::Strict));
    }

    #[test]
    fn pattern_tokens_and_jump() {
        let c = parse_ssh_config(CONFIG, "web-1", &home()).unwrap();
        // First value wins: User from the specific block, Port from `Host *`.
        assert_eq!((c.host.as_str(), c.port, c.user.as_str()), ("web-1.internal", 2222, "deploy"));
        assert!(matches!(c.auth, SftpAuth::Agent));
        let j = c.proxy_jump.unwrap();
        assert_eq!((j.host.as_str(), j.port, j.user.as_str()), ("bastion.example.org", 2200, "jump"));
        assert!(parse_ssh_config(CONFIG, "web-old", &home()).is_none());
    }

    #[test]
    fn jump_chain_and_quoting() {
        let c = parse_ssh_config(CONFIG, "db", &home()).unwrap();
        assert_eq!(c.host, "10.0.0.5");
        assert!(matches!(&c.auth, SftpAuth::KeyFile { path, .. } if path == &PathBuf::from("/home/me/keys/db key")));
        // The target is reached through bastion, which is reached through gate.
        let last = c.proxy_jump.unwrap();
        assert_eq!(last.host, "bastion.example.org");
        let first = last.proxy_jump.as_ref().unwrap();
        assert_eq!((first.host.as_str(), first.port, first.user.as_str()), ("gate.example.org", 2022, "admin"));
        assert!(first.proxy_jump.is_none());
    }

    #[test]
    fn unknown_alias_and_match_blocks() {
        assert!(parse_ssh_config(CONFIG, "nowhere", &home()).is_none());
        assert!(parse_ssh_config("", "x", &home()).is_none());
        // `Match` content must not leak into other hosts.
        assert_ne!(parse_ssh_config(CONFIG, "bastion", &home()).unwrap().user, "wrong");
    }

    #[test]
    fn jump_specs() {
        assert_eq!(parse_jump("h"), (None, "h".into(), None));
        assert_eq!(parse_jump("u@h:22"), (Some("u".into()), "h".into(), Some(22)));
        assert_eq!(parse_jump("[::1]:2222"), (None, "::1".into(), Some(2222)));
        assert_eq!(parse_jump("ssh://u@h:7/"), (Some("u".into()), "h".into(), Some(7)));
        assert_eq!(parse_jump("fe80::1"), (None, "fe80::1".into(), None));
    }
}
