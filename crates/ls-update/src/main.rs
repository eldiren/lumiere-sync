//! `ls-release`: the maintainer's tool for signing a release (docs/BUILDING.md).

use std::io::Write as _;
use std::path::Path;
use std::process::ExitCode;

const USAGE: &str = "\
ls-release: sign the packages of a release

  ls-release keygen <key file>            make a key; prints the public key for LSYNC_UPDATE_KEY
  ls-release public <key file>            print the public key again
  ls-release sign <folder> <key file>     write SHA256SUMS and SHA256SUMS.sig for the packages in a folder
  ls-release verify <folder> <public key> check both files and every package

Keep the key file secret and back it up: an app only accepts updates signed with
the key it was built for.";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let done = match args.as_slice() {
        ["--help" | "-h"] => Ok(USAGE.to_string()),
        ["keygen", file] => keygen(Path::new(file)),
        ["public", file] => read_secret(Path::new(file)).map(|s| ls_update::to_hex(&ls_update::public_key(&s))),
        ["sign", folder, file] => read_secret(Path::new(file)).and_then(|s| sign(Path::new(folder), &s)),
        ["verify", folder, key] => verify(Path::new(folder), key),
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match done {
        Ok(text) => {
            println!("{text}");
            ExitCode::SUCCESS
        }
        Err(why) => {
            eprintln!("error: {why}");
            ExitCode::FAILURE
        }
    }
}

fn keygen(file: &Path) -> Result<String, String> {
    let secret = ls_update::new_secret().map_err(|e| e.to_string())?;
    let mut options = std::fs::OpenOptions::new();
    // An existing key is never replaced.
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut out = options.open(file).map_err(|e| format!("{}: {e}", file.display()))?;
    writeln!(out, "{}", ls_update::to_hex(&secret)).and_then(|()| out.sync_all()).map_err(|e| e.to_string())?;
    Ok(ls_update::to_hex(&ls_update::public_key(&secret)))
}

fn read_secret(file: &Path) -> Result<[u8; 32], String> {
    let text = std::fs::read_to_string(file).map_err(|e| format!("{}: {e}", file.display()))?;
    ls_update::from_hex(text.trim()).ok_or_else(|| format!("{} is not a key made by ls-release", file.display()))
}

fn list_of(folder: &Path) -> Result<(String, usize), String> {
    let say = |e: std::io::Error| format!("{}: {e}", folder.display());
    let mut names = vec![];
    for entry in std::fs::read_dir(folder).map_err(say)? {
        let entry = entry.map_err(say)?;
        if let Ok(name) = entry.file_name().into_string()
            && ls_update::is_package(&name)
            && entry.path().is_file()
        {
            names.push(name);
        }
    }
    if names.is_empty() {
        return Err(format!("no packages (LumiereSync-…) in {}", folder.display()));
    }
    names.sort();
    let mut list = String::new();
    for name in &names {
        let sum = ls_update::checksum_of_file(&folder.join(name)).map_err(|e| format!("{name}: {e}"))?;
        list += &format!("{}  {name}\n", ls_update::to_hex(&sum));
    }
    Ok((list, names.len()))
}

fn sign(folder: &Path, secret: &[u8; 32]) -> Result<String, String> {
    let (list, count) = list_of(folder)?;
    let write = |name: &str, text: &str| {
        std::fs::write(folder.join(name), text).map_err(|e| format!("{name} in {}: {e}", folder.display()))
    };
    write(ls_update::LIST_NAME, &list)?;
    write(ls_update::SIGNATURE_NAME, &ls_update::sign(secret, list.as_bytes()))?;
    Ok(format!("Signed the list of {count} package(s):\n{list}"))
}

fn verify(folder: &Path, key: &str) -> Result<String, String> {
    let key = ls_update::from_hex(key).ok_or("the public key must be 64 hexadecimal digits")?;
    let read = |name: &str| std::fs::read_to_string(folder.join(name)).map_err(|e| format!("{name}: {e}"));
    let list = read(ls_update::LIST_NAME)?;
    if !ls_update::is_signed(&key, list.as_bytes(), &read(ls_update::SIGNATURE_NAME)?) {
        return Err("the list is not signed with this key".into());
    }
    let (now, count) = list_of(folder)?;
    if now != list {
        return Err("the packages in the folder are not the ones in the signed list".into());
    }
    Ok(format!("The list is signed with this key, and all {count} package(s) match it."))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_release_is_signed_and_checked() {
        let dir = tempfile::tempdir().unwrap();
        let (key, folder) = (dir.path().join("key"), dir.path().join("dist"));
        std::fs::create_dir(&folder).unwrap();
        let public = keygen(&key).unwrap();
        assert!(keygen(&key).is_err(), "an existing key is kept");
        let secret = read_secret(&key).unwrap();
        assert!(sign(&folder, &secret).is_err(), "nothing to sign");
        std::fs::write(folder.join("LumiereSync-1.0.0-windows-x86_64.zip"), b"zip").unwrap();
        std::fs::write(folder.join("LumiereSync-1.0.0-linux-x86_64.deb.asc"), b"signature").unwrap();
        std::fs::write(folder.join("notes.txt"), b"notes").unwrap();
        assert!(sign(&folder, &secret).unwrap().contains("1 package(s)"));
        verify(&folder, &public).unwrap();
        std::fs::write(folder.join("LumiereSync-1.0.0-windows-x86_64.zip"), b"zap").unwrap();
        assert!(verify(&folder, &public).unwrap_err().contains("not the ones"));
        sign(&folder, &ls_update::new_secret().unwrap()).unwrap();
        assert!(verify(&folder, &public).unwrap_err().contains("not signed with this key"));
    }
}
