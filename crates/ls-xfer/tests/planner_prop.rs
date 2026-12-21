//! Property tests for the segment planner (spec §12.2, XFER-4, XFER-7, XFER-13, SAFE-2).
//!
//! These drive the planner through its public API only, the way the transfer
//! loop does, with a model of what each worker actually wrote. The unit tests
//! in `src/planner.rs` check the internal partition invariant on small files;
//! these add big files (past 4 GiB), sizes around every threshold, a changing
//! number of connections, and "resume from any checkpoint".
//!
//! Default run: a few hundred cases each. Long run:
//! `cargo test -p ls-xfer --test planner_prop -- --ignored`

// Lists of one range are what the planner takes and gives.
#![allow(clippy::single_range_in_vec_init)]

use ls_xfer::ResumeState;
use ls_xfer::planner::{Planner, PlannerConfig, SegId, choose_part_size, gaps, normalize};
use proptest::prelude::*;
use proptest::test_runner::{Config, TestCaseError, TestRunner};
use std::collections::HashMap;
use std::ops::Range;

const GIB: u64 = 1 << 30;

#[derive(Debug, Clone)]
enum Op {
    /// A worker slot asks for work; the closure seed varies the reported rates.
    Claim(u8),
    /// Worker `.0` reports progress of `.1` thousandths of its remaining range (at least one byte).
    Advance(u8, u16),
    /// Worker `.0` reads past what it was given (a tail may have been stolen): tries `.1` extra bytes.
    Overrun(u8, u32),
    /// Worker fails; its segment goes back to the pool.
    Fail(u8),
    /// The connection controller changes the number of allowed workers.
    Connections(u8),
    /// Crash: only the last snapshot survives, through its JSON encoding.
    Restart,
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        4 => any::<u8>().prop_map(Op::Claim),
        6 => (any::<u8>(), 1u16..=1000).prop_map(|(a, b)| Op::Advance(a, b)),
        1 => (any::<u8>(), 1u32..100_000).prop_map(|(a, b)| Op::Overrun(a, b)),
        2 => any::<u8>().prop_map(Op::Fail),
        1 => (1u8..=32).prop_map(Op::Connections),
        1 => Just(Op::Restart),
    ]
}

/// File sizes: the edges, sizes around a threshold `t`, and anything up to 1 TiB.
fn size_around(t: u64) -> impl Strategy<Value = u64> {
    prop_oneof![
        Just(0u64),
        Just(1u64),
        (0u64..8, -2i64..=2).prop_map(move |(k, d)| (t.saturating_mul(k)).saturating_add_signed(d)),
        (-3i64..=3).prop_map(|d| (4 * GIB).saturating_add_signed(d)),
        (-3i64..=3).prop_map(|d| (u32::MAX as u64).saturating_add_signed(d)),
        0u64..200_000,
        0u64..(1u64 << 40),
    ]
}

fn pre_ranges(size: u64) -> impl Strategy<Value = Vec<Range<u64>>> {
    let top = size.saturating_add(size / 4).saturating_add(10);
    // Includes empty, inverted and out-of-file ranges: a checkpoint is data read back from disk.
    proptest::collection::vec((0..top, 0..top).prop_map(|(a, b)| a..b), 0..5)
}

fn total(r: &[Range<u64>]) -> u64 {
    r.iter().map(|x| x.end - x.start).sum()
}

/// `ranges` must be pairwise disjoint and cover `[0, size)` exactly.
fn assert_exact_cover(mut ranges: Vec<Range<u64>>, size: u64, what: &str) -> Result<(), TestCaseError> {
    ranges.retain(|r| r.start != r.end);
    for r in &ranges {
        prop_assert!(r.start < r.end && r.end <= size, "{what}: range {r:?} outside 0..{size}");
    }
    ranges.sort_by_key(|r| r.start);
    let mut at = 0;
    for r in &ranges {
        prop_assert!(r.start >= at, "{what}: {r:?} overlaps the range before it (covered up to {at})");
        prop_assert!(r.start == at, "{what}: gap {at}..{}", r.start);
        at = r.end;
    }
    prop_assert_eq!(at, size, "{}: coverage stops early", what);
    Ok(())
}

struct Worker {
    id: SegId,
    /// Where the claimed range began.
    start: u64,
    /// Next byte this worker will write.
    pos: u64,
    /// End of the range it was given at claim time.
    given_end: u64,
}

/// What the workers have written, as the planner credited it.
struct Model {
    size: u64,
    cfg: PlannerConfig,
    /// Bytes that are durable: credited writes of segments no longer held, plus restored checkpoints.
    banked: Vec<Range<u64>>,
    held: Vec<Worker>,
    conns: usize,
    /// Segment ids ever handed out since the last restart, to prove ids are never reused.
    seen: HashMap<SegId, ()>,
}

impl Model {
    fn check(&self, p: &Planner) -> Result<(), TestCaseError> {
        let size = self.size;
        let fixed = self.cfg.fixed_part;
        // 1. Snapshot + remaining partitions the file.
        let snap = p.snapshot();
        prop_assert_eq!(&normalize(snap.clone()), &snap, "snapshot is sorted and merged");
        let rem = p.remaining();
        let mut all = snap.clone();
        for (id, r, _) in &rem {
            prop_assert!(r.start < r.end, "segment {id} has nothing left but is still listed: {r:?}");
            if let Some(part) = fixed {
                // A fixed part counts as a whole: its range is its part.
                let part = part.max(1);
                let s = r.start / part * part;
                prop_assert!(r.end - s <= part, "part {id} longer than the part size: {s}..{}", r.end);
                prop_assert!(r.end == size || r.end % part == 0, "part {id} does not end on a part boundary");
                all.push(s..r.end);
            } else {
                all.push(r.clone());
            }
        }
        assert_exact_cover(all, size, "snapshot + remaining")?;
        // 2. Accounting.
        prop_assert!(p.bytes_done() <= size);
        prop_assert!(total(&snap) <= p.bytes_done(), "a snapshot never claims more than was done (SAFE-2)");
        prop_assert_eq!(p.is_complete(), rem.is_empty());
        prop_assert_eq!(p.active() + p.unclaimed(), rem.len());
        prop_assert_eq!(p.active(), self.held.len(), "planner and workers agree on what is claimed");
        prop_assert!(self.held.len() <= self.conns.max(1), "never more workers than connections allowed");
        // 3. The claimed remainders never overlap each other.
        let mut claimed: Vec<Range<u64>> = rem.iter().filter(|x| x.2).map(|x| x.1.clone()).collect();
        claimed.sort_by_key(|r| r.start);
        for w in claimed.windows(2) {
            prop_assert!(w[0].end <= w[1].start, "two workers hold overlapping ranges: {w:?}");
        }
        // 4. Every worker's view agrees with the planner.
        for w in &self.held {
            let end = p.end_of(w.id);
            prop_assert!(end.is_some(), "held segment {} vanished", w.id);
            let end = end.unwrap();
            prop_assert!(end <= w.given_end, "a segment end can shrink but never grow");
            prop_assert!(w.pos < end, "worker {} at {} is past its end {end}", w.id, w.pos);
        }
        // 5. What was written and credited is exactly what the snapshot says (splittable plans).
        if fixed.is_none() {
            let mut written = self.banked.clone();
            written.extend(self.held.iter().map(|w| w.start..w.pos));
            prop_assert_eq!(normalize(written), snap, "snapshot equals the bytes actually written");
        } else {
            prop_assert_eq!(normalize(self.banked.clone()), snap, "only whole parts are in a fixed-part snapshot");
        }
        Ok(())
    }

    fn claim(&mut self, p: &mut Planner, seed: u8) -> Result<(), TestCaseError> {
        if self.held.len() >= self.conns.max(1) {
            return Ok(());
        }
        let rate = move |id: SegId| match (id as u64 * 31 + seed as u64) % 9 {
            0 => 0.0,
            1 => f64::NAN,
            2 => f64::INFINITY,
            3 => -5.0,
            k => k as f64 * 1e5,
        };
        let before: Vec<(SegId, Range<u64>, bool)> = p.remaining();
        let Some((id, r)) = p.claim(&rate) else {
            // Nothing offered: fine only if nothing was unclaimed.
            prop_assert_eq!(p.unclaimed(), 0, "an unclaimed segment must be offered");
            return Ok(());
        };
        prop_assert!(r.start < r.end && r.end <= self.size, "claim outside the file: {r:?}");
        prop_assert!(self.seen.insert(id, ()).is_none() || before.iter().any(|b| b.0 == id && !b.2), "id reused");
        prop_assert!(!self.held.iter().any(|w| w.id == id), "segment {id} handed out twice");
        if let Some(part) = self.cfg.fixed_part {
            let part = part.max(1);
            prop_assert!(r.end - r.start <= part, "part larger than the limit");
            prop_assert_eq!(r.start % part, 0, "part does not start on a boundary");
        } else if !before.iter().any(|b| b.0 == id) {
            // A split: XFER-4 says never below min_split on either half.
            let m = self.cfg.min_split.max(1);
            prop_assert!(r.end - r.start >= m, "split produced a segment of {} < min_split {m}", r.end - r.start);
            let victim = before.iter().find(|b| b.1.start < r.start && b.1.end == r.end);
            prop_assert!(victim.is_some(), "a split must take the tail of an existing segment");
            let v = victim.unwrap();
            prop_assert!(v.2, "only claimed segments are split (unclaimed ones are handed out whole)");
            prop_assert!(r.start - v.1.start >= m, "split left the victim with less than min_split");
        }
        self.held.push(Worker { id, start: r.start, pos: r.start, given_end: r.end });
        Ok(())
    }

    fn advance(&mut self, p: &mut Planner, k: usize, n: u64) -> Result<(), TestCaseError> {
        let w = &mut self.held[k];
        let end = p.end_of(w.id).unwrap();
        let (took, fin) = p.advance(w.id, n);
        prop_assert!(took <= n);
        prop_assert_eq!(took, n.min(end - w.pos), "credited bytes are exactly those inside the segment");
        w.pos += took;
        prop_assert_eq!(fin, w.pos == end);
        if fin {
            let w = self.held.swap_remove(k);
            self.banked.push(w.start..w.pos);
        }
        Ok(())
    }

    fn fail(&mut self, p: &mut Planner, k: usize) {
        let w = self.held.swap_remove(k);
        p.release(w.id);
        if self.cfg.fixed_part.is_none() {
            // Positioned writes are kept (XFER-7); a failed part is redone from its start.
            self.banked.push(w.start..w.pos);
        }
    }
}

/// Finish a plan with one worker at a time; returns the ranges transferred.
fn drain(p: &mut Planner, cfg: &PlannerConfig) -> Result<Vec<Range<u64>>, TestCaseError> {
    let mut out = Vec::new();
    let mut guard = 0u32;
    while !p.is_complete() {
        let got = p.claim(&|_| 0.0);
        prop_assert!(got.is_some(), "an incomplete plan with no workers must offer work");
        let (id, r) = got.unwrap();
        let (took, fin) = p.advance(id, r.end - r.start);
        prop_assert_eq!(took, r.end - r.start);
        prop_assert!(fin);
        if let Some(part) = cfg.fixed_part {
            prop_assert!(r.end - r.start <= part.max(1));
        }
        out.push(r);
        guard += 1;
        prop_assert!(guard < 200_000, "plan does not terminate");
    }
    Ok(out)
}

/// Resuming from `snap` must transfer exactly the bytes the snapshot lacks, once each.
fn check_resume(size: u64, cfg: PlannerConfig, snap: &[Range<u64>]) -> Result<(), TestCaseError> {
    // Through the same encoding the journal uses.
    let state = ResumeState { size, completed: snap.to_vec(), ..Default::default() };
    let text = serde_json::to_string(&state).unwrap();
    let back: ResumeState = serde_json::from_str(&text).unwrap();
    prop_assert_eq!(&back, &state, "checkpoint survives encoding");
    let mut p = Planner::new(size, back.completed, cfg);
    prop_assert_eq!(p.snapshot(), snap.to_vec(), "a resumed plan starts from exactly its checkpoint");
    let rest = drain(&mut p, &cfg)?;
    let mut all = snap.to_vec();
    all.extend(rest);
    assert_exact_cover(all, size, "checkpoint + resumed transfer")?;
    prop_assert_eq!(p.snapshot(), if size == 0 { vec![] } else { vec![0..size] });
    prop_assert_eq!(p.bytes_done(), size);
    Ok(())
}

fn run(size: u64, cfg: PlannerConfig, pre: Vec<Range<u64>>, ops: Vec<Op>) -> Result<(), TestCaseError> {
    let mut p = Planner::new(size, pre.clone(), cfg);
    prop_assert_eq!(p.size(), size);
    let mut m = Model { size, cfg, banked: p.snapshot(), held: vec![], conns: 4, seen: HashMap::new() };
    // Whatever the planner accepted as done must really have been in the checkpoint.
    let claimed_done = p.snapshot();
    let given = normalize(pre.iter().map(|r| r.start.min(size)..r.end.min(size)).collect());
    for d in &claimed_done {
        prop_assert!(
            given.iter().any(|g| g.start <= d.start && d.end <= g.end),
            "planner treats {d:?} as done but the checkpoint did not contain it"
        );
    }
    if cfg.fixed_part.is_none() {
        prop_assert_eq!(&claimed_done, &given, "a splittable plan keeps every checkpointed byte");
    }
    m.check(&p)?;
    for (step, o) in ops.into_iter().enumerate() {
        match o {
            Op::Claim(seed) => m.claim(&mut p, seed)?,
            Op::Advance(w, frac) if !m.held.is_empty() => {
                let k = w as usize % m.held.len();
                let left = p.end_of(m.held[k].id).unwrap() - m.held[k].pos;
                let n = ((left as u128 * frac as u128 / 1000) as u64).clamp(1, left);
                m.advance(&mut p, k, n)?;
            }
            Op::Overrun(w, extra) if !m.held.is_empty() => {
                let k = w as usize % m.held.len();
                let left = p.end_of(m.held[k].id).unwrap() - m.held[k].pos;
                m.advance(&mut p, k, left.saturating_add(extra as u64))?;
            }
            Op::Fail(w) if !m.held.is_empty() => {
                let k = w as usize % m.held.len();
                m.fail(&mut p, k);
            }
            Op::Connections(n) => {
                m.conns = n as usize;
                // Stepping down: surplus workers stop and hand their segments back.
                while m.held.len() > m.conns {
                    let k = m.held.len() - 1;
                    m.fail(&mut p, k);
                }
            }
            Op::Restart => {
                let snap = p.snapshot();
                let text = serde_json::to_string(&ResumeState { size, completed: snap, ..Default::default() }).unwrap();
                let back: ResumeState = serde_json::from_str(&text).unwrap();
                m.banked = back.completed.clone();
                m.held.clear();
                m.seen.clear();
                p = Planner::new(size, back.completed, cfg);
                prop_assert_eq!(p.snapshot(), normalize(m.banked.clone()), "nothing durable is forgotten on resume");
            }
            _ => {}
        }
        m.check(&p)?;
        // Resume from this very checkpoint (sampled: it is the costly part).
        if step % 7 == 0 {
            check_resume(size, cfg, &p.snapshot())?;
        }
        // Unknown ids are ignored, never a panic or a state change.
        if step % 11 == 0 {
            let before = (p.snapshot(), p.remaining());
            prop_assert_eq!(p.advance(u32::MAX, 10), (0, true));
            p.release(u32::MAX);
            prop_assert!(p.end_of(u32::MAX).is_none());
            prop_assert_eq!(before, (p.snapshot(), p.remaining()));
        }
    }
    check_resume(size, cfg, &p.snapshot())?;
    // Finish what is in flight: workers complete or fail, the rest is drained.
    while let Some(w) = m.held.pop() {
        p.release(w.id);
        if cfg.fixed_part.is_none() {
            m.banked.push(w.start..w.pos);
        }
    }
    let rest = drain(&mut p, &cfg)?;
    let mut all = m.banked.clone();
    all.extend(rest);
    assert_exact_cover(all, size, "everything written over the whole run")?;
    prop_assert_eq!(gaps(&p.snapshot(), size), vec![]);
    Ok(())
}

fn splittable_case() -> impl Strategy<Value = (u64, PlannerConfig, Vec<Range<u64>>, Vec<Op>)> {
    (prop_oneof![Just(1u64), 2u64..4000, Just(1u64 << 20), Just(0u64)], 1u32..=32, prop_oneof![Just(0.0), Just(2.0)])
        .prop_flat_map(|(min_split, init, secs)| {
            (size_around(min_split), Just(min_split), Just(init), Just(secs)).prop_flat_map(|(size, m, i, s)| {
                let cfg = PlannerConfig { min_split: m, min_split_secs: s, fixed_part: None, initial_segments: i };
                (Just(size), Just(cfg), pre_ranges(size), proptest::collection::vec(op(), 0..150))
            })
        })
}

fn fixed_case() -> impl Strategy<Value = (u64, PlannerConfig, Vec<Range<u64>>, Vec<Op>)> {
    (prop_oneof![Just(1u64), 1u64..50_000, Just(5u64 << 20), Just(64u64 << 20), Just(5 * GIB)])
        .prop_flat_map(|part| (size_around(part), Just(part)))
        .prop_flat_map(|(size, part)| {
            // Keep the part count testable: at most ~400 parts.
            let part = part.max(size / 400);
            let cfg = PlannerConfig { fixed_part: Some(part), ..Default::default() };
            (Just(size), Just(cfg), pre_ranges(size), proptest::collection::vec(op(), 0..100))
        })
}

fn limits() -> impl Strategy<Value = ls_vfs::PartLimits> {
    (
        prop_oneof![Just(0u64), Just(1u64), Just(5u64 << 20), 1u64..(1 << 30), any::<u64>()],
        prop_oneof![Just(0u64), Just(5 * GIB), 1u64..(1 << 40), any::<u64>()],
        prop_oneof![Just(0u32), Just(1u32), Just(10_000u32), any::<u32>()],
        prop_oneof![Just(0u64), Just(64u64 << 20), 1u64..(1 << 30), any::<u64>()],
    )
        .prop_map(|(min_part, max_part, max_parts, align)| ls_vfs::PartLimits {
            min_part,
            max_part,
            max_parts,
            align,
        })
}

fn part_size_case(size: u64, l: ls_vfs::PartLimits, pref: Option<u64>) -> Result<(), TestCaseError> {
    // Any limits at all, even nonsense from a misbehaving provider profile: no panic, no zero.
    let p = choose_part_size(size, &l, pref);
    prop_assert!(p >= 1, "a part size of zero would never finish");
    let sane = l.min_part >= 1
        && l.min_part <= l.max_part
        && l.max_parts >= 1
        && (l.align == 0 || (l.align <= l.max_part && l.max_part.is_multiple_of(l.align)));
    if sane {
        prop_assert!(p <= l.max_part, "part {p} above the provider maximum {}", l.max_part);
        prop_assert!(p >= l.min_part, "part {p} below the provider minimum {}", l.min_part);
        // When the file fits at all, it fits in the allowed number of parts.
        if (size as u128) <= l.max_part as u128 * l.max_parts as u128 {
            prop_assert!(size.div_ceil(p) <= l.max_parts as u64, "{} parts of {p} for {size} bytes", size.div_ceil(p));
        }
        // And the plan built from it honours it.
        if size.div_ceil(p) <= 400 {
            let cfg = PlannerConfig { fixed_part: Some(p), ..Default::default() };
            let plan = Planner::new(size, vec![], cfg);
            prop_assert_eq!(plan.remaining().len() as u64, size.div_ceil(p));
            for (i, (_, r, _)) in plan.remaining().into_iter().enumerate() {
                prop_assert_eq!(r.start, i as u64 * p);
                prop_assert!(r.end - r.start <= p);
                // Every part but the last is a full part (S3 rejects short middle parts).
                prop_assert!(r.end == size || r.end - r.start == p);
            }
        }
    }
    Ok(())
}

fn garbage_ranges() -> impl Strategy<Value = Vec<Range<u64>>> {
    let edge = prop_oneof![Just(0u64), Just(1u64), Just(u64::MAX), Just(u64::MAX - 1), any::<u64>(), 0u64..5000];
    proptest::collection::vec((edge.clone(), edge).prop_map(|(a, b)| a..b), 0..8)
}

/// A checkpoint is read back from disk: whatever is in it, the planner must
/// produce a plan that covers the file exactly once and never count a byte the
/// checkpoint did not contain.
fn corrupt_checkpoint_case(size: u64, cfg: PlannerConfig, completed: Vec<Range<u64>>) -> Result<(), TestCaseError> {
    let mut p = Planner::new(size, completed.clone(), cfg);
    let snap = p.snapshot();
    for d in &snap {
        prop_assert!(d.start < d.end && d.end <= size, "accepted a range outside the file: {d:?}");
        // Every accepted byte lies inside some well-formed range of the input.
        let mut at = d.start;
        let mut sorted: Vec<&Range<u64>> = completed.iter().filter(|r| r.start < r.end).collect();
        sorted.sort_by_key(|r| r.start);
        for r in sorted {
            if r.start <= at && r.end > at {
                at = r.end;
            }
        }
        prop_assert!(at >= d.end, "accepted {d:?}, which the checkpoint did not contain");
    }
    let rest = drain(&mut p, &cfg)?;
    let mut all = snap;
    all.extend(rest);
    assert_exact_cover(all, size, "corrupt checkpoint + transfer")?;
    // The free functions are public too.
    let n = normalize(completed.clone());
    for w in n.windows(2) {
        prop_assert!(w[0].end < w[1].start, "normalize left touching or overlapping ranges");
    }
    for g in gaps(&n, size) {
        prop_assert!(g.start < g.end && g.end <= size, "gaps() returned {g:?} for a file of {size} bytes");
        prop_assert!(!n.iter().any(|d| d.start < g.end && g.start < d.end), "gap {g:?} overlaps a done range");
    }
    Ok(())
}

fn corrupt_case() -> impl Strategy<Value = (u64, PlannerConfig, Vec<Range<u64>>)> {
    (
        prop_oneof![Just(0u64), Just(1u64), 0u64..5000, Just(u64::MAX), Just(u64::MAX - 1), (1u64 << 32)..(1 << 40)],
        prop_oneof![
            Just(None),
            Just(Some(0u64)),
            Just(Some(1u64 << 62)),
            Just(Some(u64::MAX)),
            (1u64..100).prop_map(Some)
        ],
        prop_oneof![Just(0u64), Just(1u64), Just(u64::MAX), 1u64..5000],
        prop_oneof![Just(0u32), Just(1u32), 1u32..64],
        garbage_ranges(),
    )
        .prop_map(|(size, fixed, min_split, init, ranges)| {
            // Keep the number of parts testable.
            let fixed = fixed.map(|f| f.max(size / 400));
            let cfg = PlannerConfig { min_split, min_split_secs: 2.0, fixed_part: fixed, initial_segments: init };
            (size, cfg, ranges)
        })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(300))]

    #[test]
    fn splittable_plan_covers_exactly_once((size, cfg, pre, ops) in splittable_case()) {
        run(size, cfg, pre, ops)?;
    }

    #[test]
    fn fixed_part_plan_covers_exactly_once((size, cfg, pre, ops) in fixed_case()) {
        run(size, cfg, pre, ops)?;
    }

    #[test]
    fn part_size_respects_any_limits(size in size_around(5 << 20), l in limits(), pref in proptest::option::of(any::<u64>())) {
        part_size_case(size, l, pref)?;
    }

    #[test]
    fn corrupt_checkpoints_never_lose_or_invent_bytes((size, cfg, completed) in corrupt_case()) {
        corrupt_checkpoint_case(size, cfg, completed)?;
    }

    /// The checkpoint text is whatever is in the journal file.
    #[test]
    fn checkpoint_decoding_never_panics(text in prop_oneof![
        any::<String>(),
        "\\{\"pin\":\\{[a-z\":0-9,]{0,20}\\},\"size\":-?[0-9]{1,25},\"completed\":\\[(\\{\"start\":-?[0-9]{1,22},\"end\":[0-9]{1,22}\\},?){0,4}\\],\"writer\":(null|[0-9]|\"x\")\\}",
    ]) {
        if let Ok(st) = serde_json::from_str::<ResumeState>(&text) {
            // Whatever decodes is usable without a panic and never invents coverage.
            let size = st.size.min(1 << 20);
            corrupt_checkpoint_case(size, PlannerConfig::default(), st.completed.clone())?;
            let again: ResumeState = serde_json::from_str(&serde_json::to_string(&st).unwrap()).unwrap();
            prop_assert_eq!(again, st);
        }
    }
}

#[test]
fn checkpoint_round_trip_keeps_every_field() {
    let st = ResumeState {
        pin: ls_vfs::VersionPin {
            etag: Some("\"abc\"".into()),
            version_id: Some("v1".into()),
            mtime_ms: Some(-5),
            size: Some(5 * GIB),
        },
        size: 5 * GIB,
        completed: vec![0..1, 4 * GIB - 1..4 * GIB + 1, u64::MAX - 1..u64::MAX],
        writer: Some(serde_json::json!({"upload_id": "x", "parts": [1, 2]})),
    };
    let back: ResumeState = serde_json::from_str(&serde_json::to_string(&st).unwrap()).unwrap();
    assert_eq!(back, st);
}

#[test]
fn corrupt_checkpoint_text_is_rejected() {
    for bad in [
        "",
        "null",
        "{}",
        "[]",
        "{\"pin\":{},\"size\":1}",
        "{\"pin\":{},\"size\":-1,\"completed\":[],\"writer\":null}",
        "{\"pin\":{},\"size\":1,\"completed\":[{\"start\":-1,\"end\":2}],\"writer\":null}",
        "{\"pin\":{},\"size\":1,\"completed\":[{\"start\":0}],\"writer\":null}",
        "{\"pin\":{},\"size\":18446744073709551616,\"completed\":[],\"writer\":null}",
        "{\"pin\":{},\"size\":1,\"completed\":[[0]],\"writer\":null}",
        "{\"pin\":{},\"size\":1,\"completed\":[[0,1,2]],\"writer\":null}",
        "{\"pin\":{},\"size\":1,\"completed\":{\"start\":0,\"end\":1},\"writer\":null}",
        "{\"pin\":{},\"size\":1.5,\"completed\":[],\"writer\":null}",
        "{\"pin\":{},\"size\":1,\"completed\":[],\"writer\":null",
        "\u{0}\u{0}\u{0}",
    ] {
        assert!(serde_json::from_str::<ResumeState>(bad).is_err(), "accepted corrupt checkpoint {bad:?}");
    }
}

/// Deterministic edge cases named in the strategy: empty, one byte, around the
/// split threshold, and across the 4 GiB line.
#[test]
fn edge_sizes() {
    let m = 1u64 << 20;
    for size in [
        0,
        1,
        m - 1,
        m,
        m + 1,
        2 * m - 1,
        2 * m,
        2 * m + 1,
        4 * m,
        16 * m + 1,
        4 * GIB - 1,
        4 * GIB,
        4 * GIB + 1,
        1 << 40,
    ] {
        for init in [1u32, 4, 16, 32] {
            let cfg = PlannerConfig { initial_segments: init, ..Default::default() };
            let mut p = Planner::new(size, vec![], cfg);
            let segs = p.remaining();
            if size == 0 {
                assert!(p.is_complete(), "an empty file has nothing to plan");
            }
            assert!(segs.len() <= init as usize, "{size}: {} initial segments for {init} connections", segs.len());
            for (_, r, _) in &segs {
                assert!(segs.len() == 1 || r.end - r.start >= m, "{size}: initial segment below min_split: {r:?}");
            }
            let done = drain(&mut p, &cfg).unwrap();
            assert_exact_cover(done, size, "edge size").unwrap();
        }
    }
}

/// Failing seed found by `corrupt_checkpoints_never_lose_or_invent_bytes`:
/// `gaps` returned an inverted range when a done range lay past the end.
#[test]
fn regression_gaps_with_ranges_past_the_end() {
    #[allow(clippy::single_range_in_vec_init)]
    let one = vec![0..5];
    assert_eq!(gaps(&[5..20, 30..40], 10), one);
    assert_eq!(gaps(&[20..30], 10), vec![0..10]);
    assert_eq!(gaps(&[0..u64::MAX], 10), vec![]);
}

/// A part size near `u64::MAX` must not overflow the part walk.
/// The planner itself bounds the number of starting segments; it used to
/// take any number from its caller (4 billion segments for a large file).
#[test]
fn regression_initial_segments_are_bounded_by_the_planner() {
    let cfg = PlannerConfig { min_split: 1, min_split_secs: 0.0, fixed_part: None, initial_segments: u32::MAX };
    let p = Planner::new(u64::MAX / 2, vec![], cfg);
    assert_eq!(p.unclaimed(), ls_xfer::planner::MAX_INITIAL_SEGMENTS as usize);
    assert_eq!(p.remaining().iter().map(|(_, r, _)| r.end - r.start).sum::<u64>(), u64::MAX / 2);
    // With gaps, every gap gets at least one segment and none more than the bound.
    let done: Vec<_> = (0..1000u64).map(|i| i * 1000..i * 1000 + 1).collect();
    let p = Planner::new(1_000_000_000, done, cfg);
    assert!(p.unclaimed() <= 1000 + ls_xfer::planner::MAX_INITIAL_SEGMENTS as usize * 2, "{}", p.unclaimed());
}

#[test]
fn regression_huge_fixed_part_does_not_overflow() {
    for (size, part) in [(u64::MAX, u64::MAX), (u64::MAX, u64::MAX - 1), (u64::MAX - 3, 1 << 63), (10, u64::MAX)] {
        let cfg = PlannerConfig { fixed_part: Some(part), ..Default::default() };
        let mut p = Planner::new(size, vec![0..1], cfg);
        let done = drain(&mut p, &cfg).unwrap();
        assert_exact_cover(done, size, "huge part").unwrap();
    }
}

fn long(cases: u32, f: impl Fn(&mut TestRunner)) {
    let mut r = TestRunner::new(Config { cases, failure_persistence: None, ..Config::default() });
    f(&mut r);
}

/// Long run: `cargo test -p ls-xfer --test planner_prop -- --ignored`
#[test]
#[ignore = "long run: 50,000 cases per property"]
fn long_run_50k() {
    long(50_000, |r| r.run(&splittable_case(), |(s, c, p, o)| run(s, c, p, o)).unwrap());
    long(50_000, |r| r.run(&fixed_case(), |(s, c, p, o)| run(s, c, p, o)).unwrap());
    long(50_000, |r| {
        r.run(&(size_around(5 << 20), limits(), proptest::option::of(any::<u64>())), |(s, l, p)| {
            part_size_case(s, l, p)
        })
        .unwrap()
    });
    long(50_000, |r| r.run(&corrupt_case(), |(s, c, p)| corrupt_checkpoint_case(s, c, p)).unwrap());
}
