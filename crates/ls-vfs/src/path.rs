use crate::{Error, ErrorKind, Result};
use std::fmt;

/// A backend-relative path. Always `/`-separated, never starts or ends with `/`,
/// and never contains `.` or `..` components. The empty path is the root.
///
/// Reading one back from storage or from another process goes through
/// [`VPath::parse`], so a hand-edited job file or a message cannot carry `..`.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Default, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "String")]
pub struct VPath(String);

impl TryFrom<String> for VPath {
    type Error = Error;
    fn try_from(s: String) -> Result<Self> {
        Self::parse(&s)
    }
}

impl VPath {
    pub fn root() -> Self {
        Self(String::new())
    }

    /// Parse user input. Accepts `\` on input only for convenience at the CLI;
    /// collapses repeated separators; rejects `..`.
    pub fn parse(s: &str) -> Result<Self> {
        let mut out = String::with_capacity(s.len());
        for comp in s.split('/') {
            match comp {
                "" | "." => continue,
                ".." => {
                    return Err(Error::new(ErrorKind::InvalidPath, format!("path may not contain '..': {s}")));
                }
                c => {
                    if c.contains('\0') {
                        return Err(Error::new(ErrorKind::InvalidPath, "path contains NUL"));
                    }
                    if !out.is_empty() {
                        out.push('/');
                    }
                    out.push_str(c);
                }
            }
        }
        Ok(Self(out))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
    pub fn is_root(&self) -> bool {
        self.0.is_empty()
    }
    pub fn name(&self) -> &str {
        self.0.rsplit('/').next().unwrap_or("")
    }
    pub fn parent(&self) -> Option<VPath> {
        if self.is_root() {
            return None;
        }
        Some(match self.0.rfind('/') {
            Some(i) => VPath(self.0[..i].to_string()),
            None => VPath::root(),
        })
    }
    /// Append one or more components. `child` is validated like `parse`.
    pub fn join(&self, child: &str) -> Result<VPath> {
        let c = VPath::parse(child)?;
        Ok(self.join_path(&c))
    }
    pub fn join_path(&self, c: &VPath) -> VPath {
        if self.is_root() {
            c.clone()
        } else if c.is_root() {
            self.clone()
        } else {
            VPath(format!("{}/{}", self.0, c.0))
        }
    }
    pub fn components(&self) -> impl Iterator<Item = &str> {
        self.0.split('/').filter(|c| !c.is_empty())
    }
    pub fn depth(&self) -> usize {
        self.components().count()
    }
    /// True if `self` is `other` or lies beneath it.
    pub fn starts_with(&self, other: &VPath) -> bool {
        other.is_root()
            || self.0 == other.0
            || (self.0.len() > other.0.len()
                && self.0.starts_with(&other.0)
                && self.0.as_bytes()[other.0.len()] == b'/')
    }
    /// Path of `self` relative to `base`, if beneath it.
    pub fn strip_prefix(&self, base: &VPath) -> Option<VPath> {
        if !self.starts_with(base) {
            return None;
        }
        if base.is_root() {
            return Some(self.clone());
        }
        Some(VPath(self.0[base.0.len()..].trim_start_matches('/').to_string()))
    }
    /// Object-store prefix form: `a/b/` (empty for root).
    pub fn as_prefix(&self) -> String {
        if self.is_root() { String::new() } else { format!("{}/", self.0) }
    }
    pub fn with_name(&self, name: &str) -> Result<VPath> {
        match self.parent() {
            Some(p) => p.join(name),
            None => VPath::parse(name),
        }
    }
    pub fn extension(&self) -> Option<&str> {
        let n = self.name();
        n.rfind('.').filter(|&i| i > 0).map(|i| &n[i + 1..])
    }
}

impl fmt::Display for VPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0.is_empty() { f.write_str("/") } else { f.write_str(&self.0) }
    }
}
impl fmt::Debug for VPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "VPath({:?})", self.0)
    }
}

/// SEC-4: validate a single name supplied by a server before it is used to
/// build a destination path. Returns the reason if it must be rejected.
pub fn check_untrusted_name(name: &str) -> std::result::Result<(), &'static str> {
    if name.is_empty() {
        return Err("empty name");
    }
    if name == "." || name == ".." {
        return Err("dot component");
    }
    if name.contains('/') || name.contains('\0') {
        return Err("separator or NUL in name");
    }
    Ok(())
}

const WINDOWS_RESERVED: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9", "LPT1", "LPT2",
    "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Naming rules of a destination filesystem (VFS-6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum NameRules {
    /// Anything except `/` and NUL.
    Posix,
    /// NTFS/FAT rules: no `<>:"|?*\`, control chars, trailing dot/space, device names.
    Windows,
    /// Object keys: anything goes.
    Object,
}

impl NameRules {
    pub fn is_legal(self, name: &str) -> bool {
        match self {
            NameRules::Posix | NameRules::Object => check_untrusted_name(name).is_ok(),
            NameRules::Windows => check_untrusted_name(name).is_ok() && windows_encode(name) == name,
        }
    }
    /// Reversible substitution: illegal characters map to their fullwidth
    /// Unicode twins, the same scheme rclone uses, so both tools agree.
    pub fn encode(self, name: &str) -> String {
        match self {
            NameRules::Windows => windows_encode(name),
            _ => name.to_string(),
        }
    }
    pub fn decode(self, name: &str) -> String {
        match self {
            NameRules::Windows => windows_decode(name),
            _ => name.to_string(),
        }
    }
}

const WIN_MAP: &[(char, char)] =
    &[('<', '＜'), ('>', '＞'), (':', '：'), ('"', '＂'), ('|', '｜'), ('?', '？'), ('*', '＊'), ('\\', '＼')];

fn windows_encode(name: &str) -> String {
    let mut out: String = name
        .chars()
        .map(|c| {
            if let Some((_, r)) = WIN_MAP.iter().find(|(a, _)| *a == c) {
                *r
            } else if (c as u32) < 0x20 {
                char::from_u32(0x2400 + c as u32).unwrap_or('␀')
            } else {
                c
            }
        })
        .collect();
    if out.ends_with('.') {
        out.pop();
        out.push('．');
    } else if out.ends_with(' ') {
        out.pop();
        out.push('␠');
    }
    let stem = out.split('.').next().unwrap_or("");
    if WINDOWS_RESERVED.iter().any(|r| r.eq_ignore_ascii_case(stem)) {
        // Prefix marker keeps the mapping reversible.
        out.insert(0, '‛');
    }
    out
}

fn windows_decode(name: &str) -> String {
    let mut s = name.to_string();
    if let Some(rest) = s.strip_prefix('‛') {
        let stem = rest.split('.').next().unwrap_or("");
        if WINDOWS_RESERVED.iter().any(|r| r.eq_ignore_ascii_case(stem)) {
            s = rest.to_string();
        }
    }
    if s.ends_with('．') {
        s.pop();
        s.push('.');
    } else if s.ends_with('␠') {
        s.pop();
        s.push(' ');
    }
    s.chars()
        .map(|c| {
            if let Some((a, _)) = WIN_MAP.iter().find(|(_, r)| *r == c) {
                *a
            } else if (0x2400..0x2420).contains(&(c as u32)) {
                char::from_u32(c as u32 - 0x2400).unwrap_or(c)
            } else {
                c
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_normalizes() {
        assert_eq!(VPath::parse("/a//b/./c/").unwrap().as_str(), "a/b/c");
        assert!(VPath::parse("a/../b").is_err());
        assert!(VPath::parse("").unwrap().is_root());
    }
    #[test]
    fn prefix_logic() {
        let a = VPath::parse("a/b").unwrap();
        assert!(VPath::parse("a/b/c").unwrap().starts_with(&a));
        assert!(!VPath::parse("a/bc").unwrap().starts_with(&a));
        assert_eq!(VPath::parse("a/b/c/d").unwrap().strip_prefix(&a).unwrap().as_str(), "c/d");
        assert_eq!(a.parent().unwrap().as_str(), "a");
        assert_eq!(a.name(), "b");
    }
    #[test]
    fn windows_names_roundtrip() {
        for n in ["a:b", "what?", "CON", "con.txt", "trail.", "trail ", "x<y>|z", "normal.txt", "tab\there"] {
            let e = NameRules::Windows.encode(n);
            assert!(NameRules::Windows.is_legal(&e), "{e}");
            assert_eq!(NameRules::Windows.decode(&e), n);
        }
        assert!(!NameRules::Windows.is_legal("a:b"));
    }
    #[test]
    fn untrusted() {
        assert!(check_untrusted_name("..").is_err());
        assert!(check_untrusted_name("a/b").is_err());
        assert!(check_untrusted_name("ok").is_ok());
    }
}
