//! Segment table with IDM-style dynamic segmentation: when a connection runs out
//! of work it takes over the second half of the range that would take longest,
//! or all of one whose connection has gone quiet.

use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// Byte range `[start, end)` of which `[start, pos)` is on disk.
/// `end == u64::MAX` means the length is unknown (stream until EOF).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Segment {
    pub start: u64,
    pub end: u64,
    pub pos: u64,
}

impl Segment {
    pub fn remaining(&self) -> u64 {
        self.end.saturating_sub(self.pos)
    }
    pub fn done(&self) -> bool {
        self.pos >= self.end
    }
}

/// A connection that delivered nothing for this long loses its range to an
/// idle one.
const QUIET: Duration = Duration::from_secs(3);

#[derive(Debug)]
struct Slot {
    seg: Segment,
    busy: bool,
    /// When and where the connection working on it began, and last delivered.
    since: Instant,
    from: u64,
    heard: Instant,
}

impl Slot {
    fn idle(seg: Segment) -> Self {
        let now = Instant::now();
        Self { seg, busy: false, since: now, from: seg.pos, heard: now }
    }

    fn take(&mut self) {
        let now = Instant::now();
        (self.busy, self.since, self.from, self.heard) = (true, now, self.seg.pos, now);
    }

    /// Seconds until this range is done at its connection's speed so far.
    fn time_left(&self, now: Instant) -> f64 {
        let speed = (self.seg.pos - self.from) as f64 / now.duration_since(self.since).as_secs_f64().max(0.05);
        self.seg.remaining() as f64 / speed.max(1.0)
    }

    /// Even a small rest is worth sharing if this connection still needs longer
    /// for it than another takes to set up.
    fn is_slow(&self, now: Instant) -> bool {
        self.seg.remaining() >= 2 * MAX_WRITE as u64 && now.duration_since(self.since) > Duration::from_secs(1) && self.time_left(now) > 1.5
    }
}

#[derive(Debug)]
pub struct SegmentTable {
    slots: Vec<Slot>,
    min_split: u64,
    splits: usize,
}

/// Largest write a worker performs between two table checks. Splits never cut
/// closer than `min_split` ahead of `pos`, so a write of this size can't cross
/// into a range handed to another connection.
pub const MAX_WRITE: usize = 64 * 1024;

impl SegmentTable {
    pub fn new(size: Option<u64>, parts: usize, min_split: u64) -> Self {
        let min_split = min_split.max(MAX_WRITE as u64);
        let slots = match size {
            Some(size) if parts > 1 && size >= min_split * 2 => {
                let parts = (parts as u64).min(size / min_split).max(1);
                let step = size / parts;
                (0..parts)
                    .map(|i| {
                        let start = i * step;
                        let end = if i == parts - 1 { size } else { start + step };
                        Slot::idle(Segment { start, end, pos: start })
                    })
                    .collect()
            }
            Some(size) => vec![Slot::idle(Segment { start: 0, end: size, pos: 0 })],
            None => vec![Slot::idle(Segment { start: 0, end: u64::MAX, pos: 0 })],
        };
        Self { slots, min_split, splits: 0 }
    }

    pub fn from_saved(segments: &[Segment], min_split: u64) -> Self {
        let slots = segments.iter().map(|&seg| Slot::idle(seg)).collect();
        Self { slots, min_split: min_split.max(MAX_WRITE as u64), splits: 0 }
    }

    /// Picks work for an idle connection: an unfinished idle range first, then
    /// the range of a connection gone quiet, otherwise half of the busy range
    /// that would take longest. When Swoop's own speed limit slows them down
    /// (`limited`), connections are neither quiet nor slow.
    pub fn claim(&mut self, limited: bool) -> Option<usize> {
        if let Some(i) = self.slots.iter().position(|s| !s.busy && !s.seg.done()) {
            self.slots[i].take();
            return Some(i);
        }
        let now = Instant::now();
        let busy = |s: &Slot| s.busy && s.seg.end != u64::MAX && !s.seg.done();
        let quiet = self.slots.iter().position(|s| !limited && busy(s) && now.duration_since(s.heard) > QUIET);
        let slow = || {
            let big = |s: &Slot| s.seg.remaining() >= self.min_split * 2;
            let worth = self.slots.iter().enumerate().filter(|(_, s)| busy(s) && (big(s) || (!limited && s.is_slow(now))));
            worth.max_by(|(_, a), (_, b)| a.time_left(now).total_cmp(&b.time_left(now))).map(|(i, _)| i)
        };
        let i = quiet.or_else(slow)?;
        let old = &mut self.slots[i].seg;
        let mid = if quiet.is_some() { old.pos } else { old.pos + old.remaining() / 2 };
        let mut new = Slot::idle(Segment { start: mid, end: old.end, pos: mid });
        old.end = mid;
        new.take();
        self.slots.push(new);
        self.splits += 1;
        Some(self.slots.len() - 1)
    }

    /// Whether a connection other than the one on `i` is at work.
    pub fn others_busy(&self, i: usize) -> bool {
        self.slots.iter().enumerate().any(|(n, s)| n != i && s.busy && !s.seg.done())
    }

    pub fn release(&mut self, i: usize) {
        self.slots[i].busy = false;
    }

    pub fn get(&self, i: usize) -> Segment {
        self.slots[i].seg
    }

    /// How many of `want` bytes at the slot's current position still belong to it.
    pub fn allowed(&self, i: usize, want: usize) -> usize {
        self.slots[i].seg.remaining().min(want as u64) as usize
    }

    pub fn commit(&mut self, i: usize, n: u64) {
        self.slots[i].seg.pos += n;
        self.slots[i].heard = Instant::now();
    }

    /// Throws away a range's progress (servers without range support).
    pub fn rewind(&mut self, i: usize) {
        self.slots[i].seg.pos = self.slots[i].seg.start;
        self.slots[i].from = self.slots[i].seg.start;
    }

    /// Marks an unknown-length range as finished at its current position.
    pub fn close_at_eof(&mut self, i: usize) {
        let s = &mut self.slots[i].seg;
        s.end = s.pos;
    }

    pub fn downloaded(&self) -> u64 {
        self.slots.iter().map(|s| s.seg.pos - s.seg.start).sum()
    }

    pub fn is_complete(&self) -> bool {
        self.slots.iter().all(|s| s.seg.done())
    }

    pub fn busy_count(&self) -> usize {
        self.slots.iter().filter(|s| s.busy && !s.seg.done()).count()
    }

    pub fn splits(&self) -> usize {
        self.splits
    }

    pub fn snapshot(&self) -> Vec<Segment> {
        // A range taken over before it delivered anything is empty.
        let mut v: Vec<Segment> = self.slots.iter().map(|s| s.seg).filter(|s| s.end > s.start).collect();
        v.sort_by_key(|s| s.start);
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MB: u64 = 1024 * 1024;

    fn covers_exactly(t: &SegmentTable, size: u64) {
        let snap = t.snapshot();
        assert_eq!(snap.first().unwrap().start, 0);
        assert_eq!(snap.last().unwrap().end, size);
        for w in snap.windows(2) {
            assert_eq!(w[0].end, w[1].start, "ranges must be contiguous");
        }
    }

    #[test]
    fn initial_split_covers_file() {
        let t = SegmentTable::new(Some(10 * MB + 7), 8, 256 * 1024);
        assert_eq!(t.snapshot().len(), 8);
        covers_exactly(&t, 10 * MB + 7);
    }

    #[test]
    fn small_file_gets_fewer_parts() {
        let t = SegmentTable::new(Some(300 * 1024), 8, 256 * 1024);
        assert_eq!(t.snapshot().len(), 1);
    }

    #[test]
    fn idle_worker_splits_largest_busy_range() {
        let size = 8 * MB;
        let mut t = SegmentTable::new(Some(size), 2, 256 * 1024);
        let a = t.claim(false).unwrap();
        let b = t.claim(false).unwrap();
        // b finishes, a has progressed a little
        t.commit(a, MB);
        let bseg = t.get(b);
        t.commit(b, bseg.remaining());
        t.release(b);
        let c = t.claim(false).expect("should split a");
        let aseg = t.get(a);
        let cseg = t.get(c);
        assert_eq!(aseg.end, cseg.start);
        assert!(cseg.start >= aseg.pos + 256 * 1024);
        assert_eq!(t.splits(), 1);
        covers_exactly(&t, size);
    }

    #[test]
    fn no_split_below_threshold() {
        let mut t = SegmentTable::new(Some(400 * 1024), 1, 256 * 1024);
        let _a = t.claim(false).unwrap();
        assert!(t.claim(false).is_none());
    }

    /// Makes a slot look as if its connection had been at it for `secs`.
    fn age(t: &mut SegmentTable, i: usize, secs: u64, quiet: u64) {
        let now = Instant::now();
        t.slots[i].since = now - Duration::from_secs(secs);
        t.slots[i].heard = now - Duration::from_secs(quiet);
    }

    #[test]
    fn a_slow_connection_is_helped_even_with_little_left() {
        let size = 400 * 1024;
        let mut t = SegmentTable::new(Some(size), 1, 256 * 1024);
        let a = t.claim(false).unwrap();
        t.commit(a, 100 * 1024);
        age(&mut t, a, 10, 0); // 10 KB/s: another 30 s to go
        let b = t.claim(false).expect("half of the rest");
        assert_eq!(t.get(a).end, t.get(b).start);
        assert!(t.get(b).remaining() > 0 && t.get(a).remaining() > 0);
        covers_exactly(&t, size);

        let mut t = SegmentTable::new(Some(size), 1, 256 * 1024);
        let a = t.claim(false).unwrap();
        t.commit(a, 300 * 1024);
        age(&mut t, a, 2, 0); // done in under a second
        assert!(t.claim(false).is_none(), "not worth another connection");
    }

    #[test]
    fn a_speed_limit_does_not_make_connections_slow() {
        let mut t = SegmentTable::new(Some(400 * 1024), 1, 256 * 1024);
        let a = t.claim(true).unwrap();
        t.commit(a, 64 * 1024);
        age(&mut t, a, 60, 30);
        assert!(t.claim(true).is_none(), "taking its range over would only throw data away");
        assert!(t.claim(false).is_some());
    }

    #[test]
    fn the_slowest_connection_is_helped_first() {
        let mut t = SegmentTable::new(Some(20 * MB), 2, 256 * 1024);
        let (a, b) = (t.claim(false).unwrap(), t.claim(false).unwrap());
        t.commit(a, 2 * MB); // more left, but much faster
        t.commit(b, 5 * MB);
        age(&mut t, a, 1, 0);
        age(&mut t, b, 50, 0);
        let c = t.claim(false).unwrap();
        assert_eq!(t.get(b).end, t.get(c).start);
    }

    #[test]
    fn a_connection_gone_quiet_loses_its_range() {
        let size = 100 * 1024;
        let mut t = SegmentTable::new(Some(size), 1, 256 * 1024);
        let a = t.claim(false).unwrap();
        t.commit(a, 40 * 1024);
        age(&mut t, a, 4, 4);
        let b = t.claim(false).expect("however little is left");
        assert!(t.get(a).done());
        assert_eq!((t.get(b).start, t.get(b).end), (40 * 1024, size));
        assert!(!t.others_busy(b), "it no longer counts");
        covers_exactly(&t, size);
        t.commit(b, 60 * 1024);
        assert!(t.is_complete());
    }
}
