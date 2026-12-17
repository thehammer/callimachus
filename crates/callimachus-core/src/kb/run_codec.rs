//! Compact binary form of [`RunData`] for the parse cache.
//!
//! Fixed-width little-endian rows, so decoding is a copy rather than a text
//! parse. Measured on a 114 MB run (1M coverage rows, 1M edges, release
//! build): hashing the files 0.93 s, parsing the JSON lines 1.07 s,
//! deserializing the same data from JSON 0.71 s. A cache that re-hashes and
//! deserializes JSON therefore costs about what parsing does; this form is
//! about 60 MB for that run and decodes in a fraction of that time.
//!
//! The join and the checks read individual coverage rows and edges (hidden
//! code is per pc, checks name arbitrary pcs), so what is stored is the whole
//! of `RunData`, not aggregates: nothing the join needs is lost.

use std::collections::BTreeMap;

use super::evidence::{CoverageRow, EdgeRow, RunData, Segment};

const MAGIC: &[u8; 6] = b"KBRD\x01\x00";

fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn put_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn put_values(out: &mut Vec<u8>, values: &BTreeMap<String, i64>) {
    put_u32(out, values.len() as u32);
    for (k, v) in values {
        put_u32(out, k.len() as u32);
        out.extend_from_slice(k.as_bytes());
        out.extend_from_slice(&v.to_le_bytes());
    }
}

/// Encode run data.
pub fn encode(d: &RunData) -> Vec<u8> {
    let mut out = Vec::with_capacity(64 + d.coverage.len() * 36 + d.edges.len() * 24);
    out.extend_from_slice(MAGIC);
    put_u32(&mut out, d.states.len() as u32);
    for (k, v) in &d.states {
        put_u32(&mut out, *k);
        put_values(&mut out, v);
    }
    put_u64(&mut out, d.timeline.len() as u64);
    for s in &d.timeline {
        put_u64(&mut out, s.first);
        put_u64(&mut out, s.last);
        put_u32(&mut out, s.state);
        put_values(&mut out, &s.values);
    }
    put_u64(&mut out, d.coverage.len() as u64);
    for r in &d.coverage {
        put_u64(&mut out, r.pc);
        put_u32(&mut out, r.state);
        put_u64(&mut out, r.frames);
        put_u64(&mut out, r.first);
        put_u64(&mut out, r.last);
    }
    put_u64(&mut out, d.edges.len() as u64);
    for e in &d.edges {
        put_u64(&mut out, e.from);
        put_u64(&mut out, e.to);
        put_u64(&mut out, e.first);
    }
    out
}

struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn take(&mut self, n: usize) -> Option<&[u8]> {
        if self.0.len() < n {
            return None;
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Some(a)
    }

    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }

    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }

    fn values(&mut self) -> Option<BTreeMap<String, i64>> {
        let n = self.u32()?;
        let mut m = BTreeMap::new();
        for _ in 0..n {
            let len = self.u32()? as usize;
            let k = String::from_utf8(self.take(len)?.to_vec()).ok()?;
            let v = i64::from_le_bytes(self.take(8)?.try_into().ok()?);
            m.insert(k, v);
        }
        Some(m)
    }
}

/// Decode run data; `None` when the bytes are not a well-formed encoding
/// (the caller then parses the files).
pub fn decode(bytes: &[u8]) -> Option<RunData> {
    let mut r = Reader(bytes.strip_prefix(MAGIC)?);
    let mut states = BTreeMap::new();
    for _ in 0..r.u32()? {
        let k = r.u32()?;
        states.insert(k, r.values()?);
    }
    let n = r.u64()?;
    let mut timeline = Vec::new();
    for _ in 0..n {
        timeline.push(Segment {
            first: r.u64()?,
            last: r.u64()?,
            state: r.u32()?,
            values: r.values()?,
        });
    }
    let n = r.u64()? as usize;
    // A row is 36 bytes: refuse a count the remaining bytes cannot hold.
    if n.checked_mul(36)? > r.0.len() {
        return None;
    }
    let mut coverage = Vec::with_capacity(n);
    for _ in 0..n {
        coverage.push(CoverageRow {
            pc: r.u64()?,
            state: r.u32()?,
            frames: r.u64()?,
            first: r.u64()?,
            last: r.u64()?,
        });
    }
    let n = r.u64()? as usize;
    if n.checked_mul(24)? > r.0.len() {
        return None;
    }
    let mut edges = Vec::with_capacity(n);
    for _ in 0..n {
        edges.push(EdgeRow {
            from: r.u64()?,
            to: r.u64()?,
            first: r.u64()?,
        });
    }
    r.0.is_empty().then_some(RunData {
        states,
        timeline,
        coverage,
        edges,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_rejects_damage() {
        let d = RunData {
            states: BTreeMap::from([(0, BTreeMap::from([("var.flow".to_string(), -4)]))]),
            timeline: vec![Segment {
                first: 1,
                last: 9,
                state: 0,
                values: BTreeMap::from([("var.flow".to_string(), 4)]),
            }],
            coverage: vec![CoverageRow {
                pc: 0x2158,
                state: 0,
                frames: 3,
                first: 1,
                last: 9,
            }],
            edges: vec![EdgeRow {
                from: 1,
                to: 2,
                first: 3,
            }],
        };
        let b = encode(&d);
        assert_eq!(decode(&b), Some(d));
        assert_eq!(decode(&b[..b.len() - 1]), None);
        assert_eq!(decode(b"junk"), None);
    }
}
