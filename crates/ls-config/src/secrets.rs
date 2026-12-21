//! Credential storage (SEC-1): the OS keychain, or a passphrase-encrypted
//! file where no keychain exists. Never plain text.

use crate::{ConfigError, Paths, Result, write_atomic};
use base64::Engine;
use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

const SERVICE: &str = "LumiereSync";

pub trait SecretStore: Send + Sync {
    fn get(&self, key: &str) -> Result<Option<String>>;
    fn set(&self, key: &str, value: &str) -> Result<()>;
    fn delete(&self, key: &str) -> Result<()>;
    /// For the Settings page: where secrets are kept.
    fn describe(&self) -> String;
}

/// Key for a remote's secret, e.g. `remote/media/password`.
pub fn remote_key(remote: &str, field: &str) -> String {
    format!("remote/{}/{field}", remote.to_lowercase())
}

/// A secret that does not print itself (SEC-2).
#[derive(Clone, PartialEq, Eq, Default)]
pub struct Secret(pub String);
impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<redacted>")
    }
}
impl Secret {
    pub fn expose(&self) -> &str {
        &self.0
    }
}

/// The OS keychain. Every secret lives in one keychain item, `vault`, holding a
/// JSON map, read once and then kept in memory. macOS asks about each item and
/// each kind of access separately, and "Always Allow" does not survive a rebuild
/// of an unsigned app, so one item read once means one prompt at most per run,
/// and removing a remote rewrites that item instead of deleting several.
///
/// Secrets saved by older versions, one item per key, move into the vault the
/// first time they are read.
pub struct KeychainStore {
    vault: Vault<OsKeychain>,
}

impl KeychainStore {
    pub fn new() -> Self {
        Self { vault: Vault::new(OsKeychain) }
    }

    /// Is a keychain reachable right now? Looks up an item that is never
    /// written: a missing item is answered without asking the user.
    pub fn available() -> bool {
        OsKeychain.read("availability-probe").is_ok()
    }
}

impl Default for KeychainStore {
    fn default() -> Self {
        Self::new()
    }
}

impl SecretStore for KeychainStore {
    fn get(&self, key: &str) -> Result<Option<String>> {
        self.vault.get(key)
    }
    fn set(&self, key: &str, value: &str) -> Result<()> {
        self.vault.set(key, value)
    }
    fn delete(&self, key: &str) -> Result<()> {
        self.vault.delete(key)
    }
    fn describe(&self) -> String {
        if cfg!(windows) {
            "Windows Credential Manager".into()
        } else if cfg!(target_os = "macos") {
            "macOS Keychain".into()
        } else {
            "system keyring (Secret Service)".into()
        }
    }
}

/// Named items in a keychain: the part of the OS the vault needs.
trait Items: Send + Sync {
    fn read(&self, name: &str) -> Result<Option<String>>;
    fn write(&self, name: &str, value: &str) -> Result<()>;
    fn remove(&self, name: &str) -> Result<()>;
}

struct OsKeychain;

fn entry(name: &str) -> Result<keyring::Entry> {
    keyring::Entry::new(SERVICE, name).map_err(|e| ConfigError::Secret(e.to_string()))
}

impl Items for OsKeychain {
    fn read(&self, name: &str) -> Result<Option<String>> {
        match entry(name)?.get_password() {
            Ok(p) => Ok(Some(p)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(ConfigError::Secret(e.to_string())),
        }
    }
    fn write(&self, name: &str, value: &str) -> Result<()> {
        entry(name)?.set_password(value).map_err(|e| ConfigError::Secret(e.to_string()))
    }
    fn remove(&self, name: &str) -> Result<()> {
        match entry(name)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(ConfigError::Secret(e.to_string())),
        }
    }
}

const VAULT: &str = "vault";

#[derive(Default)]
struct VaultState {
    /// The vault's contents, once read.
    map: Option<BTreeMap<String, String>>,
    /// Keys known to have no item of the old one-per-key kind.
    no_legacy: std::collections::HashSet<String>,
}

struct Vault<I: Items> {
    items: I,
    state: Mutex<VaultState>,
}

impl<I: Items> Vault<I> {
    fn new(items: I) -> Self {
        Self { items, state: Mutex::new(VaultState::default()) }
    }

    fn parse(text: Option<String>) -> Result<BTreeMap<String, String>> {
        match text {
            None => Ok(BTreeMap::new()),
            Some(t) => serde_json::from_str(&t)
                .map_err(|_| ConfigError::Secret("the saved credentials in the keychain are damaged".into())),
        }
    }

    fn loaded<'a>(&self, state: &'a mut VaultState) -> Result<&'a mut BTreeMap<String, String>> {
        if state.map.is_none() {
            state.map = Some(Self::parse(self.items.read(VAULT)?)?);
        }
        Ok(state.map.as_mut().expect("just loaded"))
    }

    /// Change the vault and write it back. Reads it again first, so what another
    /// process (the command line tool, say) saved meanwhile is kept.
    fn change(&self, state: &mut VaultState, f: impl FnOnce(&mut BTreeMap<String, String>) -> bool) -> Result<()> {
        let mut map = Self::parse(self.items.read(VAULT)?)?;
        if f(&mut map) {
            let text = serde_json::to_string(&map).map_err(|e| ConfigError::Secret(e.to_string()))?;
            self.items.write(VAULT, &text)?;
        }
        state.map = Some(map);
        Ok(())
    }

    /// Move an old one-per-key item into the vault, if there is one.
    fn adopt(&self, state: &mut VaultState, key: &str) -> Result<Option<String>> {
        if state.no_legacy.contains(key) {
            return Ok(None);
        }
        let old = self.items.read(key)?;
        if let Some(value) = &old {
            self.change(state, |m| {
                m.insert(key.to_string(), value.clone());
                true
            })?;
            self.items.remove(key)?;
        }
        state.no_legacy.insert(key.to_string());
        Ok(old)
    }

    fn get(&self, key: &str) -> Result<Option<String>> {
        let mut state = self.state.lock().unwrap();
        if let Some(v) = self.loaded(&mut state)?.get(key) {
            return Ok(Some(v.clone()));
        }
        self.adopt(&mut state, key)
    }

    fn set(&self, key: &str, value: &str) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        self.change(&mut state, |m| m.insert(key.to_string(), value.to_string()).as_deref() != Some(value))?;
        // An old item for this key would only be stale now.
        if !state.no_legacy.contains(key) {
            self.items.remove(key)?;
            state.no_legacy.insert(key.to_string());
        }
        Ok(())
    }

    fn delete(&self, key: &str) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        let held = self.loaded(&mut state)?.contains_key(key);
        if held {
            self.change(&mut state, |m| m.remove(key).is_some())?;
        }
        if !state.no_legacy.contains(key) {
            // Only asks the user if an old item really is there.
            if self.items.read(key)?.is_some() {
                self.items.remove(key)?;
            }
            state.no_legacy.insert(key.to_string());
        }
        Ok(())
    }
}

/// File format: `LSYNC1 <b64 salt> <b64 nonce> <b64 ciphertext>`; key =
/// Argon2id(passphrase, salt); cipher = XChaCha20-Poly1305 over a JSON map.
pub struct EncryptedFileStore {
    path: std::path::PathBuf,
    passphrase: String,
    cache: Mutex<Option<BTreeMap<String, String>>>,
}

impl EncryptedFileStore {
    pub fn open(paths: &Paths, passphrase: &str) -> Result<Self> {
        let s = Self { path: paths.secrets_file(), passphrase: passphrase.to_string(), cache: Mutex::new(None) };
        // Fail now if the passphrase is wrong.
        s.load()?;
        Ok(s)
    }
    pub fn exists(paths: &Paths) -> bool {
        paths.secrets_file().exists()
    }

    fn key(&self, salt: &[u8]) -> Result<[u8; 32]> {
        let mut key = [0u8; 32];
        argon2::Argon2::default()
            .hash_password_into(self.passphrase.as_bytes(), salt, &mut key)
            .map_err(|e| ConfigError::Secret(format!("key derivation failed: {e}")))?;
        Ok(key)
    }

    fn load(&self) -> Result<BTreeMap<String, String>> {
        if let Some(c) = self.cache.lock().unwrap().as_ref() {
            return Ok(c.clone());
        }
        let text = match std::fs::read_to_string(&self.path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
            Err(e) => return Err(ConfigError::Read(self.path.display().to_string(), e.to_string())),
        };
        let b64 = base64::engine::general_purpose::STANDARD;
        let parts: Vec<&str> = text.split_whitespace().collect();
        let bad = || ConfigError::Secret("the secrets file is damaged".into());
        if parts.len() != 4 || parts[0] != "LSYNC1" {
            return Err(bad());
        }
        let salt = b64.decode(parts[1]).map_err(|_| bad())?;
        let nonce = b64.decode(parts[2]).map_err(|_| bad())?;
        let ct = b64.decode(parts[3]).map_err(|_| bad())?;
        if nonce.len() != 24 {
            return Err(bad());
        }
        let cipher = XChaCha20Poly1305::new((&self.key(&salt)?).into());
        let plain = cipher
            .decrypt(XNonce::from_slice(&nonce), ct.as_ref())
            .map_err(|_| ConfigError::Secret("wrong passphrase, or the secrets file is damaged".into()))?;
        let map: BTreeMap<String, String> = serde_json::from_slice(&plain).map_err(|_| bad())?;
        *self.cache.lock().unwrap() = Some(map.clone());
        Ok(map)
    }

    fn store(&self, map: &BTreeMap<String, String>) -> Result<()> {
        let b64 = base64::engine::general_purpose::STANDARD;
        let salt: [u8; 16] = rand::random();
        let nonce: [u8; 24] = rand::random();
        let cipher = XChaCha20Poly1305::new((&self.key(&salt)?).into());
        let plain = serde_json::to_vec(map).map_err(|e| ConfigError::Secret(e.to_string()))?;
        let ct = cipher
            .encrypt(XNonce::from_slice(&nonce), plain.as_ref())
            .map_err(|_| ConfigError::Secret("encryption failed".into()))?;
        let text = format!("LSYNC1 {} {} {}\n", b64.encode(salt), b64.encode(nonce), b64.encode(ct));
        write_atomic(&self.path, text.as_bytes())?;
        *self.cache.lock().unwrap() = Some(map.clone());
        Ok(())
    }
}

impl SecretStore for EncryptedFileStore {
    fn get(&self, key: &str) -> Result<Option<String>> {
        Ok(self.load()?.get(key).cloned())
    }
    fn set(&self, key: &str, value: &str) -> Result<()> {
        let mut m = self.load()?;
        m.insert(key.to_string(), value.to_string());
        self.store(&m)
    }
    fn delete(&self, key: &str) -> Result<()> {
        let mut m = self.load()?;
        if m.remove(key).is_some() {
            self.store(&m)?;
        }
        Ok(())
    }
    fn describe(&self) -> String {
        "passphrase-encrypted file".into()
    }
}

/// In-memory store for tests and one-off CLI runs with secrets from the environment.
#[derive(Default, Clone)]
pub struct MemorySecretStore(Arc<Mutex<BTreeMap<String, String>>>);
impl SecretStore for MemorySecretStore {
    fn get(&self, key: &str) -> Result<Option<String>> {
        Ok(self.0.lock().unwrap().get(key).cloned())
    }
    fn set(&self, key: &str, value: &str) -> Result<()> {
        self.0.lock().unwrap().insert(key.into(), value.into());
        Ok(())
    }
    fn delete(&self, key: &str) -> Result<()> {
        self.0.lock().unwrap().remove(key);
        Ok(())
    }
    fn describe(&self) -> String {
        "memory (not saved)".into()
    }
}

/// Pick the store for this machine: keychain when reachable; otherwise the
/// encrypted file, which needs a passphrase from `$LSYNC_PASSPHRASE` or the caller.
pub fn open_secret_store(paths: &Paths, passphrase: Option<&str>) -> Result<Arc<dyn SecretStore>> {
    if std::env::var_os("LSYNC_SECRETS").is_some_and(|v| v == "memory") {
        return Ok(Arc::new(MemorySecretStore::default()));
    }
    let force_file = std::env::var_os("LSYNC_SECRETS").is_some_and(|v| v == "file");
    if !force_file && KeychainStore::available() {
        return Ok(Arc::new(KeychainStore::new()));
    }
    let env = std::env::var("LSYNC_PASSPHRASE").ok();
    match passphrase.map(str::to_string).or(env) {
        Some(p) if !p.is_empty() => Ok(Arc::new(EncryptedFileStore::open(paths, &p)?)),
        _ => Err(ConfigError::Secret(
            "no system keychain is available. Set a passphrase (LSYNC_PASSPHRASE, or in Settings) to keep credentials in an encrypted file".into(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encrypted_file_round_trip_and_wrong_passphrase() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path().to_path_buf());
        let s = EncryptedFileStore::open(&paths, "correct horse").unwrap();
        assert_eq!(s.get("remote/a/password").unwrap(), None);
        s.set("remote/a/password", "hunter2-ünï").unwrap();
        s.set("remote/b/secret_key", "zzz").unwrap();
        s.delete("remote/b/secret_key").unwrap();
        let raw = std::fs::read_to_string(paths.secrets_file()).unwrap();
        assert!(!raw.contains("hunter2") && !raw.contains("remote/a"), "nothing readable on disk");
        let again = EncryptedFileStore::open(&paths, "correct horse").unwrap();
        assert_eq!(again.get("remote/a/password").unwrap().as_deref(), Some("hunter2-ünï"));
        assert_eq!(again.get("remote/b/secret_key").unwrap(), None);
        assert!(EncryptedFileStore::open(&paths, "wrong").is_err());
        // Tampering is detected.
        let mut bad = raw.trim_end().to_string();
        let last = bad.pop().unwrap();
        bad.push(if last == 'A' { 'B' } else { 'A' });
        std::fs::write(paths.secrets_file(), bad).unwrap();
        assert!(EncryptedFileStore::open(&paths, "correct horse").is_err());
    }

    /// A keychain that counts what it is asked, as each request can mean a prompt on macOS.
    #[derive(Default)]
    struct Counted {
        items: Mutex<BTreeMap<String, String>>,
        reads: Mutex<Vec<String>>,
        removes: Mutex<Vec<String>>,
    }
    impl Items for Arc<Counted> {
        fn read(&self, name: &str) -> Result<Option<String>> {
            self.reads.lock().unwrap().push(name.into());
            Ok(self.items.lock().unwrap().get(name).cloned())
        }
        fn write(&self, name: &str, value: &str) -> Result<()> {
            self.items.lock().unwrap().insert(name.into(), value.into());
            Ok(())
        }
        fn remove(&self, name: &str) -> Result<()> {
            self.removes.lock().unwrap().push(name.into());
            self.items.lock().unwrap().remove(name);
            Ok(())
        }
    }

    #[test]
    fn the_keychain_is_read_once_and_nothing_is_deleted_for_a_removed_remote() {
        let os = Arc::new(Counted::default());
        let v = Vault::new(os.clone());
        v.set("remote/a/password", "pw").unwrap();
        v.set("remote/a/secret_key", "sk").unwrap();
        let fresh = Vault::new(os.clone());
        os.reads.lock().unwrap().clear();
        os.removes.lock().unwrap().clear();
        for _ in 0..3 {
            assert_eq!(fresh.get("remote/a/password").unwrap().as_deref(), Some("pw"));
            assert_eq!(fresh.get("remote/a/secret_key").unwrap().as_deref(), Some("sk"));
        }
        assert_eq!(*os.reads.lock().unwrap(), [VAULT], "one read for every lookup");
        fresh.delete("remote/a/password").unwrap();
        fresh.delete("remote/a/secret_key").unwrap();
        assert!(os.removes.lock().unwrap().is_empty(), "removing rewrites the vault, deletes no item");
        assert_eq!(Vault::new(os.clone()).get("remote/a/password").unwrap(), None);
    }

    #[test]
    fn an_old_one_item_secret_moves_into_the_vault() {
        let os = Arc::new(Counted::default());
        os.items.lock().unwrap().insert("remote/b/password".into(), "old".into());
        let v = Vault::new(os.clone());
        assert_eq!(v.get("remote/b/password").unwrap().as_deref(), Some("old"));
        assert!(!os.items.lock().unwrap().contains_key("remote/b/password"), "the old item is gone");
        assert_eq!(Vault::new(os.clone()).get("remote/b/password").unwrap().as_deref(), Some("old"));
        // A key that was never saved is looked for once, not on every lookup.
        os.reads.lock().unwrap().clear();
        v.get("remote/b/session_token").unwrap();
        v.get("remote/b/session_token").unwrap();
        assert_eq!(*os.reads.lock().unwrap(), ["remote/b/session_token"]);
    }

    #[test]
    fn secret_debug_is_redacted() {
        assert_eq!(format!("{:?}", Secret("pw".into())), "<redacted>");
    }
}
