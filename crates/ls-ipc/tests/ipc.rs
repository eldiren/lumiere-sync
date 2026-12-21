use ls_config::Paths;
use ls_engine::*;
use ls_ipc::*;
use ls_testkit::{MemBackend, payload, vp};
use std::sync::Arc;

fn engine(paths: &Paths, a: &MemBackend, b: &MemBackend) -> ls_vfs::Result<Engine> {
    let r = MapResolver::new().with("a", a.arc()).with("b", b.arc());
    Engine::open(Journal::open(&paths.journal_file())?, Arc::new(r), EngineSettings::default())
}

#[tokio::test(flavor = "multi_thread")]
async fn second_instance_forwards_to_the_first() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::under(dir.path().to_path_buf());
    let (a, b) = (MemBackend::posix("a"), MemBackend::posix("b"));
    a.put("f.bin", payload(50_000, 1));

    assert!(Client::connect(&paths).await.unwrap().is_none(), "nothing is running yet");
    let first = Session::open(&paths, Arc::new(Headless), || engine(&paths, &a, &b)).await.unwrap();
    assert!(first.is_local());

    // A second launch must not open the journal again.
    let second = Session::open(&paths, Arc::new(Headless), || panic!("only one owner")).await.unwrap();
    assert!(!second.is_local());
    let mut events = second.subscribe().await.unwrap();
    let mut spec = JobSpec::copy(vec![Location::new("a", vp("f.bin"))], Dest::Into(Location::new("b", vp(""))));
    spec.options.non_interactive = true;
    let id = second.submit(spec).await.unwrap();
    let mut done = false;
    while let Ok(Some(e)) = tokio::time::timeout(std::time::Duration::from_secs(10), events.recv()).await {
        if matches!(&e, Event::Job(j) if j.id == id && j.state == JobState::Done) {
            done = true;
            break;
        }
    }
    assert!(done, "events reach the second instance");
    assert_eq!(b.get("f.bin").unwrap(), a.get("f.bin").unwrap());
    assert_eq!(first.jobs().await.unwrap().len(), 1);
    assert_eq!(second.job(id).await.unwrap().unwrap().state, JobState::Done);
    // Errors travel with their kind.
    let e = second.call(Command::Pause { id: 999 }).await.unwrap_err();
    assert_eq!(e.kind, ls_vfs::ErrorKind::NotFound);

    drop(second);
    first.close(false).await;
    // The owner is gone: a new launch becomes the owner and sees the history.
    let third = Session::open(&paths, Arc::new(Headless), || engine(&paths, &a, &b)).await.unwrap();
    assert!(third.is_local());
    assert_eq!(third.jobs().await.unwrap().len(), 1);
    third.close(true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wrong_token_is_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::under(dir.path().to_path_buf());
    let (a, b) = (MemBackend::posix("a"), MemBackend::posix("b"));
    let first = Session::open(&paths, Arc::new(Headless), || engine(&paths, &a, &b)).await.unwrap();
    // Corrupt the token as another user's process would have to guess it.
    let token_file = paths.state_dir.join("ipc.token");
    let real = std::fs::read_to_string(&token_file).unwrap();
    std::fs::write(&token_file, "0".repeat(32)).unwrap();
    assert!(Client::connect(&paths).await.unwrap().is_none());
    std::fs::write(&token_file, &real).unwrap();
    assert!(Client::connect(&paths).await.unwrap().is_some());
    first.close(true).await;
}

#[test]
fn download_requests_get_a_folder_and_never_ask() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::under(dir.path().to_path_buf());
    let url = UrlSource { url: "https://example.com/files/movie.mkv?sig=secret".into(), ..Default::default() };
    let spec = download_spec(&paths, url, Some(dir.path().display().to_string())).unwrap();
    assert_eq!(spec.kind, JobKind::Download);
    assert_eq!(spec.options.conflict, ConflictPolicy::Rename);
    let bad = UrlSource { url: "file:///etc/passwd".into(), ..Default::default() };
    assert!(download_spec(&paths, bad, None).is_err());
}
