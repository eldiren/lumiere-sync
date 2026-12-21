//! Hashing for verification (SAFE-3, SAFE-4).

use futures::StreamExt;
use ls_vfs::{Backend, Checksum, ChecksumKind, Entry, Result, VPath, VersionPin};
use md5::Digest;

pub enum Hasher {
    Blake3(Box<blake3::Hasher>),
    Md5(md5::Md5),
    Sha1(sha1::Sha1),
    Sha256(sha2::Sha256),
    Crc32c(u32),
}

impl Hasher {
    pub fn new(kind: ChecksumKind) -> Self {
        match kind {
            ChecksumKind::Blake3 => Hasher::Blake3(Box::new(blake3::Hasher::new())),
            ChecksumKind::Md5 => Hasher::Md5(md5::Md5::new()),
            ChecksumKind::Sha1 => Hasher::Sha1(sha1::Sha1::new()),
            ChecksumKind::Sha256 => Hasher::Sha256(sha2::Sha256::new()),
            ChecksumKind::Crc32c => Hasher::Crc32c(0),
        }
    }
    pub fn kind(&self) -> ChecksumKind {
        match self {
            Hasher::Blake3(_) => ChecksumKind::Blake3,
            Hasher::Md5(_) => ChecksumKind::Md5,
            Hasher::Sha1(_) => ChecksumKind::Sha1,
            Hasher::Sha256(_) => ChecksumKind::Sha256,
            Hasher::Crc32c(_) => ChecksumKind::Crc32c,
        }
    }
    pub fn update(&mut self, data: &[u8]) {
        match self {
            Hasher::Blake3(h) => {
                h.update(data);
            }
            Hasher::Md5(h) => h.update(data),
            Hasher::Sha1(h) => h.update(data),
            Hasher::Sha256(h) => h.update(data),
            Hasher::Crc32c(c) => *c = crc32c::crc32c_append(*c, data),
        }
    }
    pub fn finish(self) -> Checksum {
        let kind = self.kind();
        let hex = match self {
            Hasher::Blake3(h) => h.finalize().to_hex().to_string(),
            Hasher::Md5(h) => hex::encode(h.finalize()),
            Hasher::Sha1(h) => hex::encode(h.finalize()),
            Hasher::Sha256(h) => hex::encode(h.finalize()),
            Hasher::Crc32c(c) => format!("{c:08x}"),
        };
        Checksum { kind, hex }
    }
}

pub fn hash_bytes(kind: ChecksumKind, data: &[u8]) -> Checksum {
    let mut h = Hasher::new(kind);
    h.update(data);
    h.finish()
}

/// Hash an object by reading it through its backend.
pub async fn hash_object(
    b: &dyn Backend,
    p: &VPath,
    e: &Entry,
    kind: ChecksumKind,
    mut on_bytes: impl FnMut(u64) + Send,
) -> Result<Checksum> {
    let mut h = Hasher::new(kind);
    if e.size > 0 {
        let mut s = b.read_range(p, 0..e.size, &VersionPin::from_entry(e)).await?;
        while let Some(chunk) = s.next().await {
            let chunk = chunk?;
            h.update(&chunk);
            on_bytes(chunk.len() as u64);
        }
    }
    Ok(h.finish())
}

/// The object's checksum of `kind`: the server's if it has one, else `None`.
pub async fn server_checksum(b: &dyn Backend, p: &VPath, e: &Entry, kind: ChecksumKind) -> Result<Option<Checksum>> {
    if let Some(c) = &e.checksum
        && c.kind == kind
    {
        return Ok(Some(c.clone()));
    }
    b.checksum(p, kind).await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn known_vectors() {
        assert_eq!(hash_bytes(ChecksumKind::Md5, b"abc").hex, "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(hash_bytes(ChecksumKind::Sha1, b"abc").hex, "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(
            hash_bytes(ChecksumKind::Sha256, b"abc").hex,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(hash_bytes(ChecksumKind::Crc32c, b"123456789").hex, "e3069283");
        assert_eq!(
            hash_bytes(ChecksumKind::Blake3, b"").hex,
            "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262"
        );
    }
}
