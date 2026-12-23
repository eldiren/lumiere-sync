# Lumiere Sync

One native app, and a command-line tool on the same engine, for moving files between this
computer and remote storage, downloading links over several connections, and keeping folders in
step. It covers the everyday jobs of FileZilla, FreeFileSync, Neat Download Manager, and tools
such as rclone, uplink, rsync and scp. Written in Rust, with a [GPUI](https://www.gpui.rs) interface.

**Free and open source.** Licensed under [GPL-3.0-only](LICENSE). There are no licence keys,
accounts, trials, paid editions, nag screens or advertising, and every feature is available to
everyone.

> **Status: 1.0.1.** It is built and tested on macOS, Windows 10 and Linux. Keep a
> second copy of anything important. [docs/STATUS.md](docs/STATUS.md) lists exactly what was checked
> and what was not.

## What it does

- **Files:** two panes with tabs; copy, move, rename and delete on local disks, SFTP, FTP(S), S3
  and compatible storage, Storj (access grant or S3 gateway) and HTTP(S). Renaming works
  everywhere, including on storage that has no rename of its own.
- **Transfers:** large files move in segments over several connections. The number of connections
  adapts to the server. Interrupted transfers continue where they stopped, also after a crash.
- **Downloads:** paste a link, or hand it over from Chrome, Edge or Firefox with the browser
  extension. Video playlists (HLS) are saved as one file.
- **Sync:** two-way, mirror and update modes, a preview of every change, a guard against mass
  deletion, schedules, and runs when a folder changes.
- **Command line:** `lsync` does all of this in scripts, with `--json` output and the same queue.
- **Import** from rclone, FileZilla and FreeFileSync.

## Quick start

```sh
lsync remote add nas sftp --host nas.example.org --user me
lsync cp -r ./photos nas:/backup/
lsync get https://example.org/big.iso
lsync sync ./photos nas:/photos --mode mirror --dry-run
```

The app itself is `lumiere-sync`. The [user guide](docs/USER-GUIDE.md) explains both.

## Building from source

### 1. Install the tools

| | Windows | Linux (Debian, Ubuntu) | macOS |
|---|---|---|---|
| Rust | [rustup](https://rustup.rs) (MSVC) | [rustup](https://rustup.rs) | [rustup](https://rustup.rs) |
| System libraries | Visual Studio 2022 C++ build tools and the Windows SDK | `sudo apt-get install -y build-essential pkg-config libwayland-dev libxcb1-dev libx11-xcb-dev libxkbcommon-dev libxkbcommon-x11-dev libfontconfig-dev libfreetype-dev libdbus-1-dev` | Xcode with the Metal tools |
| Go (Storj helper) | [go.dev/dl](https://go.dev/dl/) | [go.dev/dl](https://go.dev/dl/) | `brew install go` |
| Node.js (browser extension only) | [nodejs.org](https://nodejs.org) | `sudo apt-get install -y nodejs` | `brew install node` |

`rust-toolchain.toml` pins the Rust version and rustup fetches it on the first build. The Go
version is in `helpers/storj/go.mod`.

### 2. Build and run

```sh
cargo run --release -p ls-app                     # the desktop app
cargo run --release -p ls-cli --bin lsync -- --help   # the command-line tool
cargo build --release -p ls-app -p ls-cli         # everything, in target/release
```

For Storj access grants, build the helper next to the other programs. Everything else works
without it:

```sh
cd helpers/storj
go build -o ../../target/release/lsync-storj .        # Linux, macOS
go build -o ../../target/release/lsync-storj.exe .    # Windows
```

HTTP/3 downloads are optional and off by default:

```sh
cargo build --release -p ls-app -p ls-cli --features ls-app/http3,ls-cli/http3
```

To try the app without touching your own settings, set `LSYNC_HOME` to an empty folder. It then also
keeps its own list of trusted SSH servers instead of sharing `~/.ssh/known_hosts`.

### 3. Build the release packages

#### All Windows and Linux packages with one command

This builds the packages of the current version into `dist`, with a `SHA256SUMS` file. On a
Windows computer:

```bat
script\bundle-all.cmd
```

On a Linux computer (x86_64):

```sh
script/bundle-all.sh
```

| Name | File in `dist\` |
|---|---|
| `win-zip` | `LumiereSync-<version>-windows-x86_64.zip` (portable) |
| `setup-exe` | `LumiereSync-<version>-windows-x86_64.exe` (installer; also builds `win-zip`) |
| `deb` | `LumiereSync-<version>-linux-x86_64.deb` |
| `flatpak` | `LumiereSync-<version>-linux-x86_64.flatpak` |
| `appimage` | `LumiereSync-<version>-linux-x86_64.AppImage` |
| `rpm` | `LumiereSync-<version>-linux-x86_64.rpm` |

Name one or more to build only those, for example `script\bundle-all.cmd deb setup-exe`.

On Linux it needs only Docker or Podman: both the Linux and the Windows packages are built in
containers. The Windows programs are built for the same target as on Windows, with clang and lld,
and Wine runs the shader compiler and Inno Setup. The build downloads Microsoft's C runtime, Windows
SDK libraries and `d3dcompiler_47.dll`, which come under Microsoft's licence terms. Pass
`--no-container` to use the tools of the computer instead; `script/bundle-windows.sh --check` lists
them. Packages built this way have not been started on Windows yet, so try them there before you
hand them on.

On Windows, besides the Windows tools from step 1, it needs:

- [Docker Desktop](https://www.docker.com/products/docker-desktop/), running. The Linux packages
  are built in a container, so nothing else is needed for them.
- [Git for Windows](https://git-scm.com/download/win), for its `bash`.
- [Inno Setup 6](https://jrsoftware.org/isinfo.php), for `setup-exe` only.

`--check` says what is missing without building anything. Pass
`--skip-extension` to build without the browser extension, and so without Node.js. The first run
takes much longer, because it downloads and builds the container image.

#### One system at a time

Run each script on its own system. These also write to `dist/`.

| System | Command | Result |
|---|---|---|
| Windows | `script\bundle-windows.cmd` | installer `.exe` and portable `.zip` (needs Inno Setup 6) |
| Windows | `script\bundle-windows.cmd --portable-only` | portable `.zip` only |
| Linux | `script/bundle-linux.sh` | `.flatpak`, `.deb`, `.AppImage`, `.rpm` |
| Linux | `script/bundle-linux.sh appimage deb` | only the formats you name |
| Linux | `script/bundle-windows.sh --container` | Windows installer `.exe` and portable `.zip`, built on Linux |
| macOS | `script/bundle-macos.sh` | `.app` |
| macOS | `script/bundle-macos.sh --dmg` | `.app` and `.dmg` |

Each script checks for its tools first and prints how to install whatever is missing. Packages
are unsigned unless signing variables are set. Details, signing and the container build for older
Linux systems: [docs/BUILDING.md](docs/BUILDING.md). So far all Windows and Linux packages have been
built, and the app has been built on macOS.

### 4. Build the browser extension

```sh
node extension/build.mjs      # writes the packages to extension/dist
lsync extension register      # lets your browsers find the app
```

See [extension/README.md](extension/README.md) for loading it into a browser.

## Checks

These are the checks CI runs:

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --locked
```

The extension has its own tests: `cd extension && node --test`. Longer randomised tests are
marked `#[ignore]`; the command for each is in a comment above it.

## Layout

| Path | Contents |
|---|---|
| `crates/ls-app` | Desktop app |
| `crates/ls-cli` | `lsync` and the browser's native-messaging host |
| `crates/ls-engine` | Queue, crash-safe journal, moves and renames |
| `crates/ls-xfer` | Segmented transfers |
| `crates/ls-sync` | Compare, plan and run folder syncs |
| `crates/ls-vfs`, `ls-backends`, `ls-backend-*` | Common storage interface and each kind of storage |
| `crates/ls-config`, `ls-remotes`, `ls-ipc` | Settings and keychain, connections, link between app and command line |
| `crates/ls-update` | Signed releases: the check in the app and the maintainer's `ls-release` tool |
| `crates/ls-testkit`, `ls-bench` | Test servers and faults, benchmarks |
| `helpers/storj` | Storj helper (Go) |
| `extension` | Browser extension |
| `script`, `resources` | Packaging |

## Documents

[User guide](docs/USER-GUIDE.md) · [Building and packaging](docs/BUILDING.md) ·
[Specification](spec.md) · [Status against the specification](docs/STATUS.md) ·
[Performance](docs/PERFORMANCE.md) · [Changelog](CHANGELOG.md)
