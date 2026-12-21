//! Scale: comparing and planning two listings of 200,000 entries each.

use async_trait::async_trait;
use futures::StreamExt;
use ls_engine::Location;
use ls_sync::*;
use ls_vfs::{
    Backend, ByteStream, Capabilities, DeleteItem, DynBackend, Entry, EntryStream, Error, NameRules, PartWriter, VPath,
    VersionPin, WriteOptions,
};
use std::ops::Range;
use std::sync::Arc;
use std::time::Instant;
use tokio_util::sync::CancellationToken;

const T0: i64 = 1_700_000_000_000;

/// Lists synthetic entries without storing them. The right-hand flavour lacks
/// every 100th file, has every 100th-plus-one file newer, and holds extras.
struct Synth {
    n: u64,
    right: bool,
    extras: u64,
    caps: Capabilities,
}

impl Synth {
    fn backend(n: u64, right: bool, extras: u64) -> DynBackend {
        let mut caps = Capabilities::minimal();
        caps.real_directories = false;
        caps.name_rules = NameRules::Object;
        Arc::new(Self { n, right, extras, caps })
    }
    fn entry(&self, i: u64) -> Option<Entry> {
        if self.right && i.is_multiple_of(100) && i < self.n {
            return None;
        }
        let path = VPath::parse(&format!("data/d{:03}/s{:02}/file-{i:07}.bin", i % 500, i % 37)).ok()?;
        let newer = if self.right && i % 100 == 1 { 10_000 } else { 0 };
        Some(Entry::file(path, 1000 + i % 977).with_mtime(Some(T0 + (i % 1000) as i64 * 1000 + newer)))
    }
}

#[async_trait]
impl Backend for Synth {
    fn capabilities(&self) -> &Capabilities {
        &self.caps
    }
    fn endpoint_id(&self) -> String {
        format!("synth:{}", self.right)
    }
    fn display_name(&self) -> String {
        "synthetic".into()
    }
    async fn stat(&self, p: &VPath) -> ls_vfs::Result<Entry> {
        Err(Error::not_found(p))
    }
    fn list(&self, _p: &VPath, _recursive: bool) -> EntryStream {
        let total = self.n + if self.right { self.extras } else { 0 };
        let me = Synth { n: self.n, right: self.right, extras: self.extras, caps: self.caps.clone() };
        futures::stream::iter((0..total).step_by(1000))
            .map(move |start| Ok((start..(start + 1000).min(total)).filter_map(|i| me.entry(i)).collect::<Vec<_>>()))
            .boxed()
    }
    async fn read_range(&self, _p: &VPath, _r: Range<u64>, _pin: &VersionPin) -> ls_vfs::Result<ByteStream> {
        Err(Error::unsupported("reading"))
    }
    async fn begin_write(&self, _p: &VPath, _o: WriteOptions) -> ls_vfs::Result<Box<dyn PartWriter>> {
        Err(Error::unsupported("writing"))
    }
    async fn mkdir(&self, _p: &VPath) -> ls_vfs::Result<()> {
        Err(Error::unsupported("folders"))
    }
    async fn delete(&self, items: &[DeleteItem]) -> Vec<ls_vfs::Result<()>> {
        items.iter().map(|_| Err(Error::unsupported("deleting"))).collect()
    }
}

async fn compare_at_scale(n: u64) {
    let at = |remote: &str| Location::new(remote, VPath::parse("data").unwrap());
    let job = SyncJob::new("Scale", at("l"), at("r"), Mode::TwoWay);
    let state = StateDb::open_in_memory().unwrap();
    let cancel = CancellationToken::new();
    let opts = CompareOptions::default();
    let (left, right) = (Synth::backend(n, false, 0), Synth::backend(n, true, 1000));

    let started = Instant::now();
    let c = compare(&job, &job.pairs[0], left.clone(), right.clone(), Some(&state), &opts, no_progress(), &cancel)
        .await
        .unwrap();
    let compared = started.elapsed();
    let hundredth = n / 100;
    assert_eq!((c.left.files, c.right.files), (n, n - hundredth + 1000));
    assert_eq!(c.diffs.len() as u64, 2 * hundredth + 1000);
    assert_eq!(c.equal_files, n - 2 * hundredth);
    let p = plan(&c, &job);
    let t = *p.totals();
    assert_eq!((t.create_right, t.update_left, t.create_left), (hundredth, hundredth, 1000));
    assert_eq!(p.to_actions().len() as u64, 2 * hundredth + 1000);
    let planned = started.elapsed();

    // With a state database holding every equal item, a second comparison
    // merges three sorted streams (two listings and the database).
    let pair = state.pair_id(&job.pairs[0], false).unwrap();
    let rows: Vec<StateRow> = (0..n)
        .filter(|i| i % 100 > 1)
        .map(|i| {
            let side =
                SideState { size: 1000 + i % 977, mtime_ms: Some(T0 + (i % 1000) as i64 * 1000), ..Default::default() };
            StateRow {
                path: format!("d{:03}/s{:02}/file-{i:07}.bin", i % 500, i % 37),
                is_dir: false,
                left: side.clone(),
                right: side,
            }
        })
        .collect();
    state.apply(pair, rows.iter(), std::iter::empty()).unwrap();
    let again = Instant::now();
    let c = compare(&job, &job.pairs[0], left, right, Some(&state), &opts, no_progress(), &cancel).await.unwrap();
    let with_state = again.elapsed();
    assert_eq!(c.state_rows, n - 2 * hundredth);
    assert_eq!(c.diffs.len() as u64, 2 * hundredth + 1000);

    println!(
        "{n} entries per side: compare {compared:?}, compare + plan {planned:?}, compare with state {with_state:?}"
    );
    if !cfg!(debug_assertions) {
        assert!(planned.as_secs_f64() < 5.0, "compare + plan took {planned:?}");
        assert!(with_state.as_secs_f64() < 5.0, "compare with state took {with_state:?}");
    }
}

#[tokio::test]
async fn compares_two_sides_of_200_000_entries() {
    compare_at_scale(200_000).await;
}

/// `cargo test -p ls-sync --release --test scale -- --ignored --nocapture`
#[tokio::test]
#[ignore = "one million entries per side; run in release mode"]
async fn compares_two_sides_of_a_million_entries() {
    compare_at_scale(1_000_000).await;
}
