"""The lsync program against the test servers, as a person would use it (docs/TESTING.md).

    python script/test-servers/cli_test.py [--lsync path/to/lsync] [name ...]

Every connection is tested at the same time, each with its own LSYNC_HOME.
"""

import argparse
import hashlib
import json
import os
import random
import shutil
import subprocess
import sys
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

ROOT = Path(os.environ["LSYNC_TEST_DIR"])
KEYS = ROOT / "keys"
T0 = 1_600_000_000

FTP = ["ftp", "--host", "127.0.0.1", "--user", "tester"]
REMOTES = {
    "openssh": ["sftp", "--host", "127.0.0.1", "--port", "2222", "--user", "tester", "--root", "/data"],
    "openssh-key": ["sftp", "--host", "127.0.0.1", "--port", "2222", "--user", "tester", "--root", "/data",
                    "--auth", "key-file", "--key-file", str(KEYS / "user_ed25519")],
    "vsftpd": FTP + ["--port", "2121"],
    "vsftpd-plain": FTP + ["--port", "2121", "--security", "plain"],
    "vsftpd-implicit": FTP + ["--port", "2990", "--security", "implicit-tls"],
    "proftpd": FTP + ["--port", "2122"],
    "proftpd-tls13": FTP + ["--port", "2124"],
    "pure-ftpd": FTP + ["--port", "2123"],
    "minio": ["s3", "--provider", "minio", "--endpoint", "http://127.0.0.1:19000", "--access-key", "tester"],
}


class Case:
    def __init__(self, lsync, name):
        self.lsync, self.name = lsync, name
        self.dir = ROOT / "local" / f"{name}-{time.time_ns():x}"
        (self.dir / "home/config").mkdir(parents=True)
        shutil.copy(KEYS / "known_hosts", self.dir / "home/config/known_hosts")
        self.env = {k: v for k, v in os.environ.items() if not k.startswith("LSYNC_")}
        field = "SECRET_KEY" if name == "minio" else "PASSWORD"
        self.secret = f"LSYNC_{name.upper().replace('-', '_')}_{field}"
        self.env.update({"LSYNC_HOME": str(self.dir / "home"), "LSYNC_SECRETS": "file", "LSYNC_PASSPHRASE": "test",
                         "SSL_CERT_FILE": str(KEYS / "ca.pem"), self.secret: "s3cret-pass"})
        # Paths start at the top of the server; these accounts may write only in /data.
        start = "data/" if name.startswith(("openssh", "vsftpd")) else ""
        self.base = f"{start}cli-{time.time_ns():x}"
        self.problems, self.notes = [], []

    def run(self, *args, expect=0, env=None, timeout=90):
        start = time.time()
        p = subprocess.run([self.lsync, *map(str, args)], env={**self.env, **(env or {})}, stdin=subprocess.DEVNULL,
                           capture_output=True, text=True, encoding="utf-8", errors="replace", timeout=timeout)
        p.text, p.secs = (p.stdout + p.stderr).strip(), time.time() - start
        if expect is not None and p.returncode != expect:
            self.problems.append(f"lsync {' '.join(map(str, args))}\n  exit {p.returncode}, not {expect}: {p.text[-600:]}")
        return p

    def check(self, ok, what):
        if not ok:
            self.problems.append(what)

    def r(self, path=""):
        return f"{self.name}:{self.base}/{path}".rstrip("/")


def tree(folder):
    """Path -> (hash, time) of every file."""
    return {p.relative_to(folder).as_posix(): (hashlib.sha256(p.read_bytes()).hexdigest(), int(p.stat().st_mtime))
            for p in folder.rglob("*") if p.is_file()}


def make_tree(folder):
    rnd = random.Random(1)
    files = {"a.txt": b"alpha", "empty": b"", "with space/100% #1 & a+b;c.txt": b"odd", "日本語/ñ 🎉.txt": b"unicode",
             "deep/1/2/3/4/leaf": b"leaf", "big.bin": rnd.randbytes(20_000_003)}
    files.update({f"many/{i:03}.dat": rnd.randbytes(1000 + i) for i in range(100)})
    for i, (rel, data) in enumerate(files.items()):
        p = folder / rel
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_bytes(data)
        os.utime(p, (T0 + i, T0 + i))


def same(c, what, left, right, times=True):
    a, b = tree(left), tree(right)
    if a.keys() != b.keys():
        c.check(False, f"{what}: names differ: {sorted(a.keys() ^ b.keys())[:6]}")
    for k in a.keys() & b.keys():
        c.check(a[k][0] == b[k][0], f"{what}: {k} has other content")
    late = [k for k in a.keys() & b.keys() if abs(a[k][1] - b[k][1]) > 2]
    if times:
        c.check(not late, f"{what}: the time of {len(late)} files is wrong, e.g. {late[:2]}")
    elif late:
        c.notes.append(f"{what}: times not kept")


def plan_is_empty(c, *args):
    p = c.run("--json", "sync", *args, "--dry-run")
    docs = [json.loads(l) for l in p.stdout.splitlines() if l.startswith("{")]
    c.check(docs, f"no plan printed: {p.text[-300:]}")
    ops = [d for d in docs if d.get("operation") not in (None, "nothing")]
    summary = [d for d in docs if "operation" not in d]
    return ops, summary


def scenario(c):
    src, back = c.dir / "src", c.dir / "back"
    make_tree(src)
    c.run("remote", "add", c.name, *REMOTES[c.name])
    c.run("remote", "test", c.name)
    if c.name != "openssh-key":
        c.run("remote", "test", c.name, expect=3, env={c.secret: "wrong"})
    c.run("mkdir", c.r())

    # Copy there and back.
    up = c.run("cp", "-r", "--verify", src, c.r() + "/")
    down = c.run("cp", "-r", c.r("src"), str(back) + "/")
    keeps_times = "vsftpd" not in c.name
    if (back / "src").exists():
        same(c, "copy there and back", src, back / "src", times=keeps_times)
    c.notes.append(f"up {up.secs:.1f} s, down {down.secs:.1f} s")
    c.run("cp", src / "a.txt", c.r("src/a.txt"), expect=1)
    c.run("cp", "--overwrite", src / "a.txt", c.r("src/a.txt"))
    c.run("cp", c.r("no such file"), str(back) + "/", expect=1)

    # Rename a file and a folder, then delete.
    c.run("mv", c.r("src/a.txt"), c.r("src/renamed ü.txt"))
    c.run("--yes", "mv", c.r("src"), c.r("moved"))
    c.run("cp", "-r", c.r("moved"), str(back) + "/")
    got, want = tree(back / "moved") if (back / "moved").exists() else {}, tree(src)
    want["renamed ü.txt"] = want.pop("a.txt")
    c.check({k: v[0] for k, v in got.items()} == {k: v[0] for k, v in want.items()}, "renamed folder differs")
    c.check(c.run("stat", c.r("src/empty"), expect=None).returncode != 0, "the old folder is still there")
    c.run("rm", "-r", c.r("moved"), expect=4)
    c.run("--yes", "rm", "-r", c.r("moved"))

    # Syncs: a second run has nothing to do, changes and deletions are carried over.
    work = c.dir / "work"
    shutil.copytree(src, work)
    for mode in ["mirror", "two-way"]:
        far = c.r("sync-" + mode)
        c.run("--yes", "sync", work, far, "--mode", mode)
        again = c.run("sync", work, far, "--mode", mode, "--dry-run")
        c.check("many/" not in again.text and "big.bin" not in again.text, f"second {mode} is not empty: {again.text[-400:]}")
        (work / "a.txt").write_text("edited " + mode)
        (work / "many/000.dat").unlink(missing_ok=True)
        (work / f"new {mode}.txt").write_text("new")
        c.run("--yes", "sync", work, far, "--mode", mode)
        out = c.dir / ("check-" + mode)
        c.run("cp", "-r", far, str(out) + "/")
        if out.exists():
            same(c, f"after {mode}", work, out / ("sync-" + mode), times=False)
        shutil.copy(src / "many/000.dat", work / "many/000.dat")

    # Stopped in the middle and continued, both ways. Ending the process is the harshest way to stop.
    big = c.dir / "large.bin"
    big.write_bytes(random.Random(2).randbytes(40_000_000))
    for what, a, b in [("upload", big, c.r("large.bin")), ("download", c.r("large.bin"), c.dir / "large.back")]:
        p = subprocess.Popen([c.lsync, "cp", "--limit", "12M", str(a), str(b)], env=c.env, stdin=subprocess.DEVNULL,
                             stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        time.sleep(2)
        c.check(p.poll() is None, f"the {what} ended before it could be stopped")
        p.kill()
        p.wait()
        c.run("resume")
    c.check((c.dir / "large.back").exists() and (c.dir / "large.back").read_bytes() == big.read_bytes(),
            "the resumed file differs")

    left = c.run("ls", "-R", c.r())
    c.check(".lspart" not in left.text, f"temporary files were left: {left.text[-300:]}")
    c.run("--yes", "rm", "-r", c.r())
    if c.problems == []:
        shutil.rmtree(c.dir)


def trust(lsync):
    """Servers nobody vouched for are refused."""
    c = Case(lsync, "openssh")
    c.run("remote", "add", c.name, *REMOTES[c.name])
    (c.dir / "home/config/known_hosts").unlink()
    c.run("remote", "test", c.name, expect=3)
    f = Case(lsync, "proftpd")
    f.run("remote", "add", f.name, *REMOTES[f.name])
    del f.env["SSL_CERT_FILE"]
    f.run("remote", "test", f.name, expect=3)
    c.problems += f.problems
    c.name = "trust"
    for x in (c, f):
        shutil.rmtree(x.dir)
    return c


def one(lsync, name):
    if name == "trust":
        return trust(lsync)
    c = Case(lsync, name)
    try:
        scenario(c)
    except Exception as e:  # noqa: BLE001 - reported with the rest
        c.problems.append(f"{type(e).__name__}: {e}")
    return c


def main():
    sys.stdout.reconfigure(encoding="utf-8")
    ap = argparse.ArgumentParser()
    exe = "lsync.exe" if os.name == "nt" else "lsync"
    ap.add_argument("--lsync", default=str(Path(__file__).resolve().parents[2] / "target/debug" / exe))
    ap.add_argument("names", nargs="*")
    a = ap.parse_args()
    names = a.names or [*REMOTES, "trust"]
    failed = False
    with ThreadPoolExecutor(5) as pool:
        for c in pool.map(lambda n: one(a.lsync, n), names):
            failed |= bool(c.problems)
            print(f"{'FAILED' if c.problems else 'ok':7} {c.name}  ({'; '.join(c.notes)})")
            for p in c.problems:
                print("   -", p)
    sys.exit(failed)


main()
