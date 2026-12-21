//! Signed release lists (SEC-6).
//!
//! A release carries `SHA256SUMS` with the checksum of every package and
//! `SHA256SUMS.sig`, an Ed25519 signature of that list. The app holds the
//! public key and takes a package only if the list is signed and the package
//! has the checksum in it. The version is part of every file name, so the
//! signed list of an older release cannot pass for a newer one.

use ed25519_dalek::{Signature, Signer as _, SigningKey, VerifyingKey};
use sha2::{Digest as _, Sha256};

pub const LIST_NAME: &str = "SHA256SUMS";
pub const SIGNATURE_NAME: &str = "SHA256SUMS.sig";
const PACKAGE_PREFIX: &str = "LumiereSync-";
/// Signed together with the list, so that a signature made for something else is never valid here.
const CONTEXT: &[u8] = b"Lumiere Sync release list v1\n";

pub type PublicKey = [u8; 32];
pub type Checksum = [u8; 32];

pub fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Exactly `N` bytes written as hexadecimal digits.
pub const fn from_hex<const N: usize>(text: &str) -> Option<[u8; N]> {
    const fn digit(c: u8) -> Option<u8> {
        match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            b'A'..=b'F' => Some(c - b'A' + 10),
            _ => None,
        }
    }
    let text = text.as_bytes();
    if text.len() != N * 2 {
        return None;
    }
    let mut out = [0; N];
    let mut i = 0;
    while i < N {
        match (digit(text[i * 2]), digit(text[i * 2 + 1])) {
            (Some(high), Some(low)) => out[i] = high * 16 + low,
            _ => return None,
        }
        i += 1;
    }
    Some(out)
}

fn signed_bytes(list: &[u8]) -> Vec<u8> {
    [CONTEXT, list].concat()
}

/// A new secret key.
pub fn new_secret() -> std::io::Result<[u8; 32]> {
    let mut secret = [0; 32];
    getrandom::fill(&mut secret).map_err(std::io::Error::other)?;
    Ok(secret)
}

pub fn public_key(secret: &[u8; 32]) -> PublicKey {
    SigningKey::from_bytes(secret).verifying_key().to_bytes()
}

/// The text of `SHA256SUMS.sig` for this list.
pub fn sign(secret: &[u8; 32], list: &[u8]) -> String {
    to_hex(&SigningKey::from_bytes(secret).sign(&signed_bytes(list)).to_bytes()) + "\n"
}

pub fn is_signed(key: &PublicKey, list: &[u8], signature: &str) -> bool {
    let Some(signature) = from_hex::<64>(signature.trim()) else { return false };
    let Ok(key) = VerifyingKey::from_bytes(key) else { return false };
    key.verify_strict(&signed_bytes(list), &Signature::from_bytes(&signature)).is_ok()
}

/// The checksum a list gives for exactly this file name.
pub fn checksum_of(list: &str, name: &str) -> Option<Checksum> {
    list.lines().find_map(|line| {
        let (sum, file) = line.split_once("  ")?;
        (file == name).then(|| from_hex(sum)).flatten()
    })
}

pub fn package_name(version: &str, os_arch: &str, extension: &str) -> String {
    format!("{PACKAGE_PREFIX}{version}-{os_arch}.{extension}")
}

pub fn is_package(name: &str) -> bool {
    name.starts_with(PACKAGE_PREFIX) && !name.ends_with(".asc")
}

pub fn checksum_of_file(path: &std::path::Path) -> std::io::Result<Checksum> {
    let mut hasher = Sha256::new();
    std::io::copy(&mut std::fs::File::open(path)?, &mut hasher)?;
    Ok(hasher.finalize().into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_signed_list_of_this_key_is_accepted() {
        let (mine, other) = (new_secret().unwrap(), new_secret().unwrap());
        assert_ne!(mine, other);
        let list = b"00  LumiereSync-1.0.0-linux-x86_64.deb\n";
        let signature = sign(&mine, list);
        let key = public_key(&mine);
        assert!(is_signed(&key, list, &signature));
        assert!(!is_signed(&public_key(&other), list, &signature), "another key");
        assert!(!is_signed(&key, b"01  LumiereSync-1.0.0-linux-x86_64.deb\n", &signature), "a changed list");
        for bad in ["", "zz", &signature[2..], &"0".repeat(128)] {
            assert!(!is_signed(&key, list, bad), "{bad:?}");
        }
        // A plain signature of the same bytes, as another program would make it.
        let plain = to_hex(&SigningKey::from_bytes(&mine).sign(list).to_bytes());
        assert!(!is_signed(&key, list, &plain));
        // The all-zero key, for which forged signatures exist.
        assert!(!is_signed(&[0; 32], list, &"0".repeat(128)));
    }

    #[test]
    fn names_in_the_list_match_exactly() {
        let sum = "ab".repeat(32);
        let list = format!("{sum}  LumiereSync-1.0.0-x.zip\nnot a line\n12  short.zip\n");
        assert_eq!(checksum_of(&list, "LumiereSync-1.0.0-x.zip"), Some([0xab; 32]));
        for missing in ["LumiereSync-1.0.0-x.zi", "x.zip", "", "short.zip", "LumiereSync-2.0.0-x.zip"] {
            assert_eq!(checksum_of(&list, missing), None, "{missing}");
        }
    }

    #[test]
    fn hexadecimal_is_read_strictly() {
        assert_eq!(from_hex::<2>("0aFf"), Some([10, 255]));
        for bad in ["0aF", "0aFg", "0aFf0", "+aFf", "é0a"] {
            assert_eq!(from_hex::<2>(bad), None, "{bad}");
        }
    }
}
