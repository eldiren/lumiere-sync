//! Memory of the shipped programs (spec §12.1 last row): `lsync` during a
//! large loopback download, and the desktop app sitting idle.
//!
//! Both are started as child processes with their own `LSYNC_HOME`, sampled
//! from outside, and stopped by the handle they were started with.

use crate::http::HttpSrv;
use crate::s3_support;
use crate::util::*;
use ls_engine::{Dest, JobSpec, JobState, Journal, Location};
use serde_json::json;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn isolated(cmd: &mut Command, home: &Path) {
    cmd.env("LSYNC_HOME", home)
        .env("LSYNC_SECRETS", "file")
        .env("LSYNC_PASSPHRASE", "test")
        .env("LSYNC_UPDATE_URL", "http://127.0.0.1:9/latest")
        .stdin(Stdio::null());
}

/// Sample `child` every `every` until `until` says stop or it exits.
/// Returns the largest values seen and the last reading.
fn watch(
    child: &mut std::process::Child,
    every: Duration,
    mut until: impl FnMut() -> bool,
) -> Res<(ProcStats, ProcStats, Option<std::process::ExitStatus>)> {
    let (mut max, mut last) = (ProcStats::default(), ProcStats::default());
    loop {
        if let Some(s) = child_stats(child) {
            last = s;
            max.working_set = max.working_set.max(s.working_set);
            max.peak_working_set = max.peak_working_set.max(s.peak_working_set);
            max.private_bytes = max.private_bytes.max(s.private_bytes);
            max.cpu_seconds = max.cpu_seconds.max(s.cpu_seconds);
        }
        if let Some(status) = child.try_wait()? {
            return Ok((max, last, Some(status)));
        }
        if until() {
            return Ok((max, last, None));
        }
        std::thread::sleep(every);
    }
}

/// `lsync get` of a file served by this process, default settings.
pub async fn lsync_get(scratch: &Path, lsync: &Path, size: u64, runs: usize, connections: Option<usize>) -> Res<()> {
    require_space(scratch, size * 2)?;
    let data = PatternData::new(size, 0x5EED_0004);
    let expected = {
        let d = data.clone();
        tokio::task::spawn_blocking(move || d.blake3()).await?
    };
    let srv = HttpSrv::start(data, 0).await?;
    let (mut peaks, mut secs, mut cpus, mut privates) = (vec![], vec![], vec![], vec![]);
    for i in 0..runs {
        let home = fresh_dir(scratch, "lsync-home")?;
        let dest = fresh_dir(scratch, "lsync-dest")?;
        let mut cmd = Command::new(lsync);
        cmd.arg("get").arg(&srv.url).arg("-o").arg(&dest).arg("--overwrite").arg("--yes").arg("--quiet");
        if let Some(n) = connections {
            cmd.arg("--connections").arg(n.to_string());
        }
        isolated(&mut cmd, &home);
        cmd.stdout(Stdio::null()).stderr(Stdio::inherit());
        let started = Instant::now();
        let mut child = cmd.spawn()?;
        let pid = child.id();
        let (max, last, status) =
            tokio::task::spawn_blocking(move || watch(&mut child, Duration::from_millis(50), || false)).await??;
        let seconds = started.elapsed().as_secs_f64();
        if !status.is_some_and(|s| s.success()) {
            return Err(format!("lsync get failed: {status:?}").into());
        }
        let file = dest.join("bench.bin");
        let (hash, _) = tokio::task::spawn_blocking(move || hash_file(&file)).await??;
        if hash != expected {
            return Err("the file lsync downloaded does not match".into());
        }
        std::fs::remove_dir_all(&dest)?;
        std::fs::remove_dir_all(&home)?;
        peaks.push(max.peak_working_set as f64 / MIB as f64);
        privates.push(max.private_bytes as f64 / MIB as f64);
        secs.push(seconds);
        cpus.push(last.cpu_seconds);
        emit(json!({
            "scenario": "memory",
            "what": "lsync get, loopback HTTP, unthrottled",
            "run": i + 1,
            "pid": pid,
            "exited": true,
            "size_mib": size / MIB,
            "connections": connections.map_or("default".to_string(), |n| n.to_string()),
            "seconds_including_process_start": round(seconds, 3),
            "mib_per_s": round(size as f64 / MIB as f64 / seconds, 1),
            "lsync_peak_working_set_mib": mib(max.peak_working_set),
            "lsync_peak_private_mib": mib(max.private_bytes),
            "lsync_cpu_seconds": round(last.cpu_seconds, 2),
            "blake3_matches": true,
        }));
    }
    emit(json!({
        "scenario": "memory",
        "what": "lsync get, loopback HTTP, unthrottled",
        "size_mib": size / MIB,
        "summary": {
            "lsync_peak_working_set_mib": summary(&peaks),
            "lsync_peak_private_mib": summary(&privates),
            "seconds_including_process_start": summary(&secs),
            "lsync_cpu_seconds": summary(&cpus),
        },
    }));
    Ok(())
}

/// `lsync cp` of local files to the in-process S3 server: multipart uploads
/// hold whole parts in memory, so this is where `lsync` needs the most.
pub async fn lsync_upload(scratch: &Path, lsync: &Path, size: u64, files: usize, runs: usize) -> Res<()> {
    require_space(scratch, size * files as u64)?;
    let server = s3_support::TestServer::start(&["bench"]).await;
    let home = fresh_dir(scratch, "lsync-home")?;
    let src = fresh_dir(scratch, "lsync-upload-src")?;
    let run_lsync = |args: &[&str], stdin: Option<&str>| -> Res<()> {
        let mut cmd = Command::new(lsync);
        cmd.args(args);
        isolated(&mut cmd, &home);
        cmd.stdout(Stdio::null()).stderr(Stdio::inherit());
        if stdin.is_some() {
            cmd.stdin(Stdio::piped());
        }
        let mut child = cmd.spawn()?;
        if let (Some(text), Some(mut pipe)) = (stdin, child.stdin.take()) {
            std::io::Write::write_all(&mut pipe, text.as_bytes())?;
        }
        let status = child.wait()?;
        if !status.success() {
            return Err(format!("lsync {} failed: {status:?}", args.first().copied().unwrap_or_default()).into());
        }
        Ok(())
    };
    let endpoint = server.endpoint();
    run_lsync(
        &[
            "remote",
            "add",
            "bench",
            "s3",
            "--provider",
            "minio",
            "--endpoint",
            &endpoint,
            "--access-key",
            s3_support::ACCESS_KEY,
            "--bucket",
            "bench",
            "--quiet",
        ],
        None,
    )?;
    run_lsync(&["remote", "secret", "bench", "secret_key", "--quiet"], Some(&format!("{}\n", s3_support::SECRET_KEY)))?;

    let mut expected = vec![];
    let mut paths = vec![];
    for i in 0..files {
        let data = PatternData::new(size, 0x5EED_0100 + i as u64);
        let file = src.join(format!("upload-{i}.bin"));
        let f2 = file.clone();
        expected.push(tokio::task::spawn_blocking(move || data.write_file(&f2).map(|()| data.blake3())).await??);
        paths.push(file);
    }
    let (mut peaks, mut privates, mut secs) = (vec![], vec![], vec![]);
    for i in 0..runs {
        let mut cmd = Command::new(lsync);
        cmd.arg("cp").args(&paths).arg("bench:").arg("--overwrite").arg("--yes").arg("--quiet");
        isolated(&mut cmd, &home);
        cmd.stdout(Stdio::null()).stderr(Stdio::inherit());
        let started = Instant::now();
        let mut child = cmd.spawn()?;
        let pid = child.id();
        let (max, last, status) =
            tokio::task::spawn_blocking(move || watch(&mut child, Duration::from_millis(50), || false)).await??;
        let seconds = started.elapsed().as_secs_f64();
        if !status.is_some_and(|s| s.success()) {
            return Err(format!("lsync cp failed: {status:?}").into());
        }
        for (n, want) in expected.iter().enumerate() {
            let obj = server.s3.object("bench", &format!("upload-{n}.bin")).ok_or("an uploaded object is missing")?;
            let got = tokio::task::spawn_blocking(move || blake3::hash(&obj.data).to_hex().to_string()).await?;
            if &got != want {
                return Err("an uploaded object does not match its source".into());
            }
        }
        let uploads = server.s3.calls("CreateMultipartUpload");
        let parts = server.s3.calls("UploadPart");
        server.s3.reset_calls();
        peaks.push(max.peak_working_set as f64 / MIB as f64);
        privates.push(max.private_bytes as f64 / MIB as f64);
        secs.push(seconds);
        emit(json!({
            "scenario": "memory",
            "what": "lsync cp to S3 (in-process server), multipart upload",
            "run": i + 1,
            "pid": pid,
            "exited": true,
            "files": files,
            "size_mib_each": size / MIB,
            "multipart_uploads": uploads,
            "parts_uploaded": parts,
            "seconds_including_process_start": round(seconds, 3),
            "mib_per_s": round((size * files as u64) as f64 / MIB as f64 / seconds, 1),
            "lsync_peak_working_set_mib": mib(max.peak_working_set),
            "lsync_peak_private_mib": mib(max.private_bytes),
            "lsync_cpu_seconds": round(last.cpu_seconds, 2),
            "blake3_matches": true,
        }));
    }
    emit(json!({
        "scenario": "memory",
        "what": "lsync cp to S3 (in-process server), multipart upload",
        "files": files,
        "size_mib_each": size / MIB,
        "summary": {
            "lsync_peak_working_set_mib": summary(&peaks),
            "lsync_peak_private_mib": summary(&privates),
            "seconds_including_process_start": summary(&secs),
        },
    }));
    std::fs::remove_dir_all(&src)?;
    std::fs::remove_dir_all(&home)?;
    Ok(())
}

/// Stops the child when dropped, so no path out of a measurement leaves it running.
struct StopOnDrop(std::process::Child);
impl Drop for StopOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn lsync_ok(lsync: &Path, home: &Path, args: &[&std::ffi::OsStr], stdin: Option<&str>) -> Res<()> {
    let mut cmd = Command::new(lsync);
    cmd.args(args);
    isolated(&mut cmd, home);
    cmd.stdout(Stdio::null()).stderr(Stdio::inherit());
    if stdin.is_some() {
        cmd.stdin(Stdio::piped());
    }
    let mut child = cmd.spawn()?;
    if let (Some(text), Some(mut pipe)) = (stdin, child.stdin.take()) {
        std::io::Write::write_all(&mut pipe, text.as_bytes())?;
    }
    let status = child.wait()?;
    if !status.success() {
        return Err(format!("lsync {:?} failed: {status:?}", args.first()).into());
    }
    Ok(())
}

/// The desktop app doing the work: it is started in the background, then
/// `lsync` (which hands its jobs to the running app) queues one large
/// download and one multipart upload of `files` files. The app's memory is
/// read from outside before, between and after.
pub async fn app_load(scratch: &Path, app: &Path, lsync: &Path, size: u64, files: usize, runs: usize) -> Res<()> {
    use std::ffi::OsStr;
    require_space(scratch, size * (files as u64 + 1))?;
    let data = PatternData::new(size, 0x5EED_0200);
    let d = data.clone();
    let expected_download = tokio::task::spawn_blocking(move || d.blake3()).await?;
    let http = HttpSrv::start(data, 0).await?;
    let s3 = s3_support::TestServer::start(&["bench"]).await;
    let src = fresh_dir(scratch, "app-load-src")?;
    let mut uploads = vec![];
    for i in 0..files {
        let data = PatternData::new(size, 0x5EED_0300 + i as u64);
        let file = src.join(format!("upload-{i}.bin"));
        let f2 = file.clone();
        let hash = tokio::task::spawn_blocking(move || data.write_file(&f2).map(|()| data.blake3())).await??;
        uploads.push((file, hash));
    }
    let (mut idle, mut after_get, mut after_cp) = (vec![], vec![], vec![]);
    for i in 0..runs {
        let home = fresh_dir(scratch, "app-load-home")?;
        let dest = fresh_dir(scratch, "app-load-dest")?;
        let os = |s: &'static str| OsStr::new(s);
        lsync_ok(lsync, &home, &[os("config"), os("set"), os("privacy.check_for_updates"), os("false")], None)?;
        let endpoint = s3.endpoint();
        lsync_ok(
            lsync,
            &home,
            &[
                os("remote"),
                os("add"),
                os("bench"),
                os("s3"),
                os("--provider"),
                os("minio"),
                os("--endpoint"),
                OsStr::new(&endpoint),
                os("--access-key"),
                OsStr::new(s3_support::ACCESS_KEY),
                os("--bucket"),
                os("bench"),
                os("--quiet"),
            ],
            None,
        )?;
        let secret = format!("{}\n", s3_support::SECRET_KEY);
        lsync_ok(
            lsync,
            &home,
            &[os("remote"), os("secret"), os("bench"), os("secret_key"), os("--quiet")],
            Some(&secret),
        )?;

        let mut cmd = Command::new(app);
        cmd.arg("--background");
        isolated(&mut cmd, &home);
        cmd.stdout(Stdio::null()).stderr(Stdio::null());
        let app_child = StopOnDrop(cmd.spawn()?);
        let pid = app_child.0.id();
        tokio::time::sleep(Duration::from_secs(10)).await;
        let before = child_stats(&app_child.0).ok_or("cannot read the app's memory")?;

        let (l, h, u, d2) = (lsync.to_path_buf(), home.clone(), http.url.clone(), dest.clone());
        let started = Instant::now();
        tokio::task::spawn_blocking(move || {
            let args =
                [os("get"), OsStr::new(&u), os("-o"), d2.as_os_str(), os("--overwrite"), os("--yes"), os("--quiet")];
            lsync_ok(&l, &h, &args, None)
        })
        .await??;
        let get_seconds = started.elapsed().as_secs_f64();
        let mid = child_stats(&app_child.0).ok_or("the app stopped during the download")?;
        let file = dest.join("bench.bin");
        let (hash, _) = tokio::task::spawn_blocking(move || hash_file(&file)).await??;
        if hash != expected_download {
            return Err("the file the app downloaded does not match".into());
        }

        let (l, h) = (lsync.to_path_buf(), home.clone());
        let paths: Vec<std::path::PathBuf> = uploads.iter().map(|(p, _)| p.clone()).collect();
        let started = Instant::now();
        tokio::task::spawn_blocking(move || {
            let mut args = vec![os("cp")];
            args.extend(paths.iter().map(|p| p.as_os_str()));
            args.extend([os("bench:"), os("--overwrite"), os("--yes"), os("--quiet")]);
            lsync_ok(&l, &h, &args, None)
        })
        .await??;
        let cp_seconds = started.elapsed().as_secs_f64();
        let end = child_stats(&app_child.0).ok_or("the app stopped during the upload")?;
        for (n, (_, want)) in uploads.iter().enumerate() {
            let obj = s3.s3.object("bench", &format!("upload-{n}.bin")).ok_or("an uploaded object is missing")?;
            let got = tokio::task::spawn_blocking(move || blake3::hash(&obj.data).to_hex().to_string()).await?;
            if &got != want {
                return Err("an object the app uploaded does not match its source".into());
            }
        }
        drop(app_child);
        std::fs::remove_dir_all(&dest)?;
        idle.push(before.working_set as f64 / MIB as f64);
        after_get.push(mid.peak_working_set as f64 / MIB as f64);
        after_cp.push(end.peak_working_set as f64 / MIB as f64);
        emit(json!({
            "scenario": "memory",
            "what": "desktop app under load (jobs queued through lsync)",
            "run": i + 1,
            "pid": pid,
            "stopped": true,
            "size_mib_each": size / MIB,
            "upload_files": files,
            "app_working_set_before_mib": mib(before.working_set),
            "app_peak_working_set_after_download_mib": mib(mid.peak_working_set),
            "app_peak_working_set_after_upload_mib": mib(end.peak_working_set),
            "app_private_after_upload_mib": mib(end.private_bytes),
            "download_seconds": round(get_seconds, 2),
            "upload_seconds": round(cp_seconds, 2),
            "app_cpu_seconds": round(end.cpu_seconds, 2),
            "blake3_matches": true,
        }));
    }
    emit(json!({
        "scenario": "memory",
        "what": "desktop app under load (jobs queued through lsync)",
        "size_mib_each": size / MIB,
        "upload_files": files,
        "summary": {
            "app_working_set_before_mib": summary(&idle),
            "app_peak_working_set_after_download_mib": summary(&after_get),
            "app_peak_working_set_after_upload_mib": summary(&after_cp),
        },
    }));
    std::fs::remove_dir_all(&src)?;
    Ok(())
}

/// Frame times of the app's window on the Queue page: `jobs` paused jobs in the
/// queue and `downloads` running from a server that limits each connection.
pub async fn app_frames(
    scratch: &Path,
    app: &Path,
    lsync: &Path,
    jobs: usize,
    downloads: usize,
    runs: usize,
) -> Res<()> {
    use std::ffi::OsStr;
    // 2 MiB/s per connection: 16 connections need well over a minute for each file.
    let size = 4096 * MIB;
    require_space(scratch, size * downloads as u64)?;
    let srv = HttpSrv::start(PatternData::new(size, 0x5EED_0400), 2 * MIB).await?;
    let mut medians = vec![];
    let mut worst = vec![];
    for i in 0..runs {
        let home = fresh_dir(scratch, "app-frames-home")?;
        let log = scratch.join("frames.json");
        let _ = std::fs::remove_file(&log);
        let os = |s: &'static str| OsStr::new(s);
        lsync_ok(lsync, &home, &[os("config"), os("set"), os("privacy.check_for_updates"), os("false")], None)?;
        seed_queue(&home, jobs)?;
        let mut cmd = Command::new(app);
        isolated(&mut cmd, &home);
        cmd.env("LSYNC_FRAME_LOG", &log).stdout(Stdio::null()).stderr(Stdio::inherit());
        let mut app_child = StopOnDrop(cmd.spawn()?);
        tokio::time::sleep(Duration::from_secs(4)).await;
        let mut gets = vec![];
        for n in 0..downloads {
            let dest = fresh_dir(scratch, &format!("app-frames-dest-{n}"))?;
            let mut cmd = Command::new(lsync);
            cmd.args([os("get"), OsStr::new(&srv.url), os("-o"), dest.as_os_str(), os("--overwrite"), os("--yes")]);
            isolated(&mut cmd, &home);
            cmd.stdout(Stdio::null()).stderr(Stdio::null());
            gets.push(StopOnDrop(cmd.spawn()?));
        }
        let deadline = Instant::now() + Duration::from_secs(90);
        while !log.exists() {
            if let Some(status) = app_child.0.try_wait()? {
                return Err(format!("the app ended early: {status:?}").into());
            }
            if Instant::now() > deadline {
                return Err("no frame log; was the app built with --features frame-log?".into());
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        let peak = srv.state.peak_active.load(std::sync::atomic::Ordering::Relaxed);
        let cpu = child_stats(&app_child.0).map(|s| s.cpu_seconds);
        let ws = child_stats(&app_child.0).map(|s| mib(s.working_set));
        drop(app_child);
        drop(gets);
        let read: serde_json::Value = serde_json::from_slice(&std::fs::read(&log)?)?;
        let mut ms: Vec<f64> = read["frame_ms"].as_array().into_iter().flatten().filter_map(|v| v.as_f64()).collect();
        if ms.is_empty() {
            return Err("the frame log is empty".into());
        }
        let total: f64 = ms.iter().sum();
        ms.sort_by(f64::total_cmp);
        let at = |q: f64| round(ms[((ms.len() - 1) as f64 * q) as usize], 2);
        medians.push(at(0.5));
        worst.push(at(1.0));
        emit(json!({
            "scenario": "app-frames",
            "run": i + 1,
            "paused_jobs": jobs,
            "running_downloads": downloads,
            "server_connections_peak": peak,
            "frames": ms.len(),
            "frames_per_second": round(ms.len() as f64 * 1000.0 / total, 1),
            "frame_ms": { "median": at(0.5), "p95": at(0.95), "p99": at(0.99), "max": at(1.0) },
            "frames_over_50_ms": ms.iter().filter(|m| **m > 50.0).count(),
            "app_cpu_seconds": cpu.map(|c| round(c, 1)),
            "app_working_set_mib": ws,
        }));
        for n in 0..downloads {
            std::fs::remove_dir_all(scratch.join(format!("app-frames-dest-{n}")))?;
        }
        std::fs::remove_dir_all(&home)?;
        std::fs::remove_file(&log)?;
    }
    emit(json!({ "scenario": "app-frames", "summary": { "median_ms": summary(&medians), "max_ms": summary(&worst) } }));
    Ok(())
}

/// Start the desktop app in the background, let it settle, read its memory, stop it.
pub fn app_idle(app: &Path, home: &Path, wait_secs: u64, runs: usize) -> Res<()> {
    let (mut ws, mut private, mut peak) = (vec![], vec![], vec![]);
    for i in 0..runs {
        let mut cmd = Command::new(app);
        cmd.arg("--background");
        isolated(&mut cmd, home);
        cmd.stdout(Stdio::null()).stderr(Stdio::null());
        let mut child = cmd.spawn()?;
        let pid = child.id();
        let deadline = Instant::now() + Duration::from_secs(wait_secs);
        let watched = watch(&mut child, Duration::from_millis(500), || Instant::now() >= deadline);
        // Stop exactly the process that was started, whatever happened above.
        let killed = child.kill();
        let status = child.wait()?;
        let (max, last, early) = watched?;
        if early.is_some() {
            return Err(format!("the app exited on its own after less than {wait_secs} s: {early:?}").into());
        }
        killed?;
        ws.push(last.working_set as f64 / MIB as f64);
        private.push(last.private_bytes as f64 / MIB as f64);
        peak.push(max.peak_working_set as f64 / MIB as f64);
        emit(json!({
            "scenario": "memory",
            "what": "desktop app idle, started with --background",
            "run": i + 1,
            "pid": pid,
            "stopped": true,
            "exit_status_after_kill": format!("{status:?}"),
            "waited_seconds": wait_secs,
            "working_set_mib": mib(last.working_set),
            "private_mib": mib(last.private_bytes),
            "peak_working_set_mib": mib(max.peak_working_set),
            "cpu_seconds_since_start": round(last.cpu_seconds, 2),
        }));
    }
    emit(json!({
        "scenario": "memory",
        "what": "desktop app idle, started with --background",
        "summary": {
            "working_set_mib": summary(&ws),
            "private_mib": summary(&private),
            "peak_working_set_mib": summary(&peak),
        },
    }));
    Ok(())
}

/// Put `jobs` paused copy jobs into the journal under `home`, so the app
/// starts with a long queue that does nothing.
pub fn seed_queue(home: &Path, jobs: usize) -> Res<()> {
    let paths = ls_config::Paths::under(home.to_path_buf());
    std::fs::create_dir_all(&paths.state_dir)?;
    let journal = Journal::open(&paths.journal_file())?;
    let folder = home.join("nothing-here");
    let text = |p: &Path| -> Res<String> { Ok(p.to_str().ok_or("home path is not UTF-8")?.to_string()) };
    let into = Location::parse(&text(&folder.join("out"))?)?;
    for i in 0..jobs {
        let from = Location::parse(&text(&folder.join(format!("queued-file-{i:04}.bin")))?)?;
        let mut spec = JobSpec::copy(vec![from], Dest::Into(into.clone()));
        spec.label = format!("Queued transfer {i:04}");
        let id = journal.insert_job(&spec)?;
        journal.set_job_state(id, JobState::Paused, None)?;
    }
    emit(json!({ "scenario": "memory", "step": "seed queue", "paused_jobs_in_journal": journal.jobs()?.len() }));
    Ok(())
}
