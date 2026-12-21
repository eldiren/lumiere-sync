//! Segment planner (XFER-4, XFER-7).
//!
//! Pure bookkeeping, no I/O. Invariant, checked by property tests: at every
//! moment the completed ranges and the remaining parts of all segments
//! partition `[0, size)` exactly — no gap, no overlap.

use serde::{Deserialize, Serialize};
use std::ops::Range;

pub type SegId = u32;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Seg {
    id: SegId,
    /// First byte this segment was responsible for.
    start: u64,
    /// Next byte to transfer.
    pos: u64,
    end: u64,
    claimed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PlannerConfig {
    /// Never split a segment whose remainder is below twice this (default 1 MiB).
    pub min_split: u64,
    /// Never split a segment expected to finish within this many seconds.
    pub min_split_secs: f64,
    /// When set, segments are fixed parts of this size: no splitting, and a
    /// failed part restarts from its beginning (multipart uploads).
    pub fixed_part: Option<u64>,
    /// Initial number of segments for a splittable plan.
    pub initial_segments: u32,
}

impl Default for PlannerConfig {
    fn default() -> Self {
        Self { min_split: 1 << 20, min_split_secs: 2.0, fixed_part: None, initial_segments: 4 }
    }
}

#[derive(Debug, Clone)]
pub struct Planner {
    size: u64,
    cfg: PlannerConfig,
    segs: Vec<Seg>,
    /// Sorted, merged, non-overlapping.
    done: Vec<Range<u64>>,
    next_id: SegId,
}

/// Sort and merge ranges, dropping empties.
pub fn normalize(mut r: Vec<Range<u64>>) -> Vec<Range<u64>> {
    r.retain(|x| x.start < x.end);
    r.sort_by_key(|x| x.start);
    let mut out: Vec<Range<u64>> = Vec::with_capacity(r.len());
    for x in r {
        match out.last_mut() {
            Some(l) if x.start <= l.end => l.end = l.end.max(x.end),
            _ => out.push(x),
        }
    }
    out
}

/// The gaps in `done` within `[0, size)`.
pub fn gaps(done: &[Range<u64>], size: u64) -> Vec<Range<u64>> {
    let mut out = Vec::new();
    let mut at = 0;
    for d in done {
        if at >= size {
            break;
        }
        if d.start > at {
            out.push(at..d.start.min(size));
        }
        at = at.max(d.end);
    }
    if at < size {
        out.push(at..size);
    }
    out
}

/// The most segments a plan starts with, whatever the configuration says.
pub const MAX_INITIAL_SEGMENTS: u32 = 256;

impl Planner {
    /// Plan a transfer of `size` bytes of which `completed` is already durable.
    pub fn new(size: u64, completed: Vec<Range<u64>>, cfg: PlannerConfig) -> Self {
        let mut done = normalize(completed.into_iter().map(|r| r.start.min(size)..r.end.min(size)).collect());
        let mut p = Self { size, cfg, segs: Vec::new(), done: Vec::new(), next_id: 0 };
        if let Some(part) = cfg.fixed_part {
            let part = part.max(1);
            // Only whole parts count as done for fixed layouts.
            let mut whole = Vec::new();
            let mut off = 0;
            while off < size {
                let end = off.saturating_add(part).min(size);
                if done.iter().any(|d| d.start <= off && d.end >= end) {
                    whole.push(off..end);
                } else {
                    p.push_seg(off, end);
                }
                off = end;
            }
            done = normalize(whole);
        } else {
            let todo = gaps(&done, size);
            let total: u64 = todo.iter().map(|g| g.end - g.start).sum();
            // More segments than this at the start serve no one: the caller's
            // connection limit is far below it, and a huge number from a
            // damaged or hostile configuration must not become a huge plan.
            let n = cfg.initial_segments.clamp(1, MAX_INITIAL_SEGMENTS) as u64;
            // Aim for `n` segments overall, but never below min_split each.
            let target = (total / n).max(cfg.min_split).max(1);
            for g in todo {
                let len = g.end - g.start;
                let pieces = (len / target).clamp(1, n);
                let each = len / pieces;
                let mut s = g.start;
                for i in 0..pieces {
                    let e = if i + 1 == pieces { g.end } else { s + each };
                    p.push_seg(s, e);
                    s = e;
                }
            }
        }
        p.done = done;
        p
    }

    fn push_seg(&mut self, start: u64, end: u64) -> SegId {
        let id = self.next_id;
        self.next_id += 1;
        self.segs.push(Seg { id, start, pos: start, end, claimed: false });
        id
    }

    pub fn size(&self) -> u64 {
        self.size
    }
    pub fn is_complete(&self) -> bool {
        self.segs.is_empty()
    }
    pub fn bytes_done(&self) -> u64 {
        self.done.iter().map(|r| r.end - r.start).sum::<u64>() + self.segs.iter().map(|s| s.pos - s.start).sum::<u64>()
    }
    pub fn active(&self) -> usize {
        self.segs.iter().filter(|s| s.claimed).count()
    }
    pub fn unclaimed(&self) -> usize {
        self.segs.iter().filter(|s| !s.claimed).count()
    }

    /// Give a worker something to do. Prefers an unclaimed segment; otherwise
    /// splits the claimed segment with the longest estimated time remaining.
    /// `rate(id)` is that segment's current speed in bytes/second (0 = unknown).
    pub fn claim(&mut self, rate: &dyn Fn(SegId) -> f64) -> Option<(SegId, Range<u64>)> {
        if let Some(s) = self.segs.iter_mut().filter(|s| !s.claimed).min_by_key(|s| s.pos) {
            s.claimed = true;
            return Some((s.id, s.pos..s.end));
        }
        if self.cfg.fixed_part.is_some() {
            return None;
        }
        let min_split = self.cfg.min_split.max(1);
        let min_secs = self.cfg.min_split_secs;
        let mut best: Option<(usize, f64)> = None;
        for (i, s) in self.segs.iter().enumerate() {
            let rem = s.end - s.pos;
            if rem < min_split * 2 {
                continue;
            }
            let r = rate(s.id);
            let eta = if r > 0.0 { rem as f64 / r } else { f64::INFINITY };
            if eta < min_secs {
                continue;
            }
            // Tie-break on bytes so unknown rates still pick the biggest.
            let score = if eta.is_finite() { eta } else { 1e18 + rem as f64 };
            if best.is_none_or(|(_, b)| score > b) {
                best = Some((i, score));
            }
        }
        let (i, _) = best?;
        let (pos, end) = (self.segs[i].pos, self.segs[i].end);
        let mid = pos + (end - pos) / 2;
        self.segs[i].end = mid;
        let id = self.push_seg(mid, end);
        self.segs.last_mut().unwrap().claimed = true;
        Some((id, mid..end))
    }

    /// Current end of a segment. It can shrink when another worker steals the
    /// tail, so workers must ask before each write.
    pub fn end_of(&self, id: SegId) -> Option<u64> {
        self.segs.iter().find(|s| s.id == id).map(|s| s.end)
    }

    /// Record that the worker holds `n` more bytes at its position. Returns how
    /// many of them belong to the segment (fewer than `n` if the tail was
    /// stolen) and whether the segment is now finished.
    pub fn advance(&mut self, id: SegId, n: u64) -> (u64, bool) {
        let Some(i) = self.segs.iter().position(|s| s.id == id) else {
            return (0, true);
        };
        let s = &mut self.segs[i];
        let take = n.min(s.end - s.pos);
        s.pos += take;
        if s.pos == s.end {
            let r = s.start..s.end;
            self.segs.remove(i);
            self.done.push(r);
            self.done = normalize(std::mem::take(&mut self.done));
            (take, true)
        } else {
            (take, false)
        }
    }

    /// A worker gave up on its segment; make the remainder available again.
    pub fn release(&mut self, id: SegId) {
        let fixed = self.cfg.fixed_part.is_some();
        if let Some(i) = self.segs.iter().position(|s| s.id == id) {
            let s = &mut self.segs[i];
            s.claimed = false;
            if fixed {
                s.pos = s.start;
            } else if s.pos > s.start {
                // Bank the progress so the remainder is a clean segment.
                let r = s.start..s.pos;
                s.start = s.pos;
                self.done.push(r);
                self.done = normalize(std::mem::take(&mut self.done));
            }
        }
    }

    /// Ranges that are complete right now, including partial progress of
    /// in-flight segments. Persist this only after the writer has synced.
    pub fn snapshot(&self) -> Vec<Range<u64>> {
        let mut v = self.done.clone();
        if self.cfg.fixed_part.is_none() {
            v.extend(self.segs.iter().filter(|s| s.pos > s.start).map(|s| s.start..s.pos));
        }
        normalize(v)
    }

    /// Remaining ranges (for display: the segment map of UI-8).
    pub fn remaining(&self) -> Vec<(SegId, Range<u64>, bool)> {
        self.segs.iter().map(|s| (s.id, s.pos..s.end, s.claimed)).collect()
    }

    #[cfg(test)]
    fn check_invariant(&self) {
        let mut all = self.snapshot();
        let fixed = self.cfg.fixed_part.is_some();
        all.extend(self.segs.iter().map(|s| if fixed { s.start..s.end } else { s.pos..s.end }));
        let total: u64 = all.iter().map(|r| r.end - r.start).sum();
        assert_eq!(total, self.size, "ranges must sum to the file size (no overlap)");
        let merged = normalize(all);
        if self.size == 0 {
            assert!(merged.is_empty());
        } else {
            assert_eq!(merged, vec![0..self.size], "ranges must cover the file (no gap)");
        }
    }
}

/// XFER-13: choose a multipart part size within provider limits.
pub fn choose_part_size(size: u64, limits: &ls_vfs::PartLimits, preferred: Option<u64>) -> u64 {
    let mut part = preferred.unwrap_or(if limits.align > 0 { limits.align } else { 16 << 20 });
    part = part.clamp(limits.min_part.max(1), limits.max_part.max(limits.min_part).max(1));
    let max_parts = limits.max_parts.max(1) as u64;
    if size.div_ceil(part) > max_parts {
        part = size.div_ceil(max_parts);
        if limits.align > 0 {
            part = part.div_ceil(limits.align) * limits.align;
        } else {
            // Round up to a whole MiB for tidy offsets.
            part = part.div_ceil(1 << 20) << 20;
        }
    }
    part.min(limits.max_part.max(1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[derive(Debug, Clone)]
    enum Op {
        Claim(u8),
        Advance(u8, u32),
        Release(u8),
        /// Simulate crash + resume from the last snapshot.
        Restart,
    }

    fn op() -> impl Strategy<Value = Op> {
        prop_oneof![
            3 => any::<u8>().prop_map(Op::Claim),
            6 => (any::<u8>(), 1u32..5000).prop_map(|(a, b)| Op::Advance(a, b)),
            1 => any::<u8>().prop_map(Op::Release),
            1 => Just(Op::Restart),
        ]
    }

    fn run(size: u64, cfg: PlannerConfig, pre: Vec<Range<u64>>, ops: Vec<Op>) {
        let mut p = Planner::new(size, pre, cfg);
        p.check_invariant();
        let mut held: Vec<SegId> = Vec::new();
        for o in ops {
            match o {
                Op::Claim(seed) => {
                    let r = move |id: SegId| ((id as u64 * 31 + seed as u64) % 7) as f64 * 1000.0;
                    if let Some((id, range)) = p.claim(&r) {
                        assert!(range.start < range.end);
                        assert!(!held.contains(&id));
                        held.push(id);
                    }
                }
                Op::Advance(w, n) => {
                    if !held.is_empty() {
                        let k = w as usize % held.len();
                        let (took, fin) = p.advance(held[k], n as u64);
                        assert!(took <= n as u64);
                        if fin {
                            held.swap_remove(k);
                        }
                    }
                }
                Op::Release(w) => {
                    if !held.is_empty() {
                        let k = w as usize % held.len();
                        p.release(held.swap_remove(k));
                    }
                }
                Op::Restart => {
                    let snap = p.snapshot();
                    p = Planner::new(size, snap, cfg);
                    held.clear();
                }
            }
            p.check_invariant();
        }
        // Drain: everything must be finishable.
        let mut guard = 0;
        while !p.is_complete() {
            for id in held.drain(..) {
                p.release(id);
            }
            let (id, r) = p.claim(&|_| 0.0).expect("incomplete plan must offer work");
            let (took, fin) = p.advance(id, r.end - r.start);
            assert_eq!(took, r.end - r.start);
            assert!(fin);
            p.check_invariant();
            guard += 1;
            assert!(guard < 100_000);
        }
        assert_eq!(p.bytes_done(), size);
        assert_eq!(gaps(&p.snapshot(), size), vec![]);
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(400))]

        #[test]
        fn splittable_plan_always_partitions(
            size in 0u64..200_000,
            min_split in 1u64..4000,
            init in 1u32..9,
            pre in proptest::collection::vec((0u64..200_000, 0u64..30_000), 0..4),
            ops in proptest::collection::vec(op(), 0..200),
        ) {
            let cfg = PlannerConfig { min_split, min_split_secs: 0.5, fixed_part: None, initial_segments: init };
            let pre = pre.into_iter().map(|(s, l)| s..s + l).collect();
            run(size, cfg, pre, ops);
        }

        #[test]
        fn fixed_part_plan_always_partitions(
            size in 0u64..200_000,
            part in 1u64..50_000,
            pre in proptest::collection::vec((0u64..200_000, 0u64..80_000), 0..4),
            ops in proptest::collection::vec(op(), 0..120),
        ) {
            let cfg = PlannerConfig { fixed_part: Some(part), ..Default::default() };
            let pre = pre.into_iter().map(|(s, l)| s..s + l).collect();
            run(size, cfg, pre, ops);
        }

        #[test]
        fn part_size_respects_limits(size in 0u64..(1u64 << 44), pref in proptest::option::of(1u64..(1u64 << 32))) {
            let l = ls_vfs::PartLimits { min_part: 5 << 20, max_part: 5 << 30, max_parts: 10_000, align: 0 };
            let p = choose_part_size(size, &l, pref);
            prop_assert!(p >= l.min_part && p <= l.max_part);
            prop_assert!(size.div_ceil(p) <= l.max_parts as u64);
            let s = ls_vfs::PartLimits { align: 64 << 20, ..l };
            let p = choose_part_size(size, &s, None);
            prop_assert_eq!(p % (64 << 20), 0);
            prop_assert!(size.div_ceil(p) <= 10_000);
        }
    }

    #[test]
    fn steals_from_slowest() {
        let cfg = PlannerConfig { min_split: 10, min_split_secs: 0.0, fixed_part: None, initial_segments: 2 };
        let mut p = Planner::new(1000, vec![], cfg);
        let (a, _) = p.claim(&|_| 0.0).unwrap();
        let (b, _) = p.claim(&|_| 0.0).unwrap();
        // a is fast, b is slow: the thief must split b.
        let (_, r) = p.claim(&|id| if id == a { 1000.0 } else { 1.0 }).unwrap();
        assert_eq!(r, 750..1000);
        assert_eq!(p.end_of(b), Some(750));
    }

    #[test]
    fn no_split_when_nearly_done() {
        let cfg = PlannerConfig { min_split: 10, min_split_secs: 2.0, fixed_part: None, initial_segments: 1 };
        let mut p = Planner::new(1000, vec![], cfg);
        p.claim(&|_| 0.0).unwrap();
        assert!(p.claim(&|_| 1_000_000.0).is_none(), "under 2 s remain: do not split");
    }
}
