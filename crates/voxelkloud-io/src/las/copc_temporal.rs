//! The COPC temporal index: an optional EVLR that says, per octree node, which
//! GPS times its points span.
//!
//! Not part of COPC 1.0. It is the 360-geo extension
//! (<https://github.com/360-geo/copc/blob/master/copc-temporal/docs/temporal-index-spec.md>),
//! version 1, the paged layout. A file carrying it is still plain COPC — a
//! reader that does not know the record skips it, as LAS 1.4 says it must.
//!
//! What it buys is pruning before decompression. A cloud merged from several
//! passes over the same ground holds every pass in every node, and the only
//! way to show one of them without the index is to decode all of them. With
//! it, a node whose sampled times miss the window is never fetched, and a page
//! pointer carries its subtree's whole range, so a missed subtree is not even
//! read.
//!
//! Two traps in the spec document, recorded so nobody re-derives them: its
//! header TABLE puts `root_page_size` at 20 and `reserved` at 24 straight after
//! a u64 at 16; the C struct beside it is the truth (24 and 28, 32 bytes in
//! all), and it is what the reference implementation reads. And the samples
//! are only meaningful if the points inside each node are sorted by time —
//! which is a requirement on the writer, not something a reader can check
//! without decoding.

use crate::error::{Error, Result};
use crate::octree::OctreeKey;

/// User id of the record. Distinct from `copc` on purpose — see the spec, §5.
pub const TEMPORAL_USER_ID: &str = "copc_temporal";
/// Record id of the record.
pub const TEMPORAL_RECORD_ID: u16 = 1000;
/// The only version this reads and writes.
pub const TEMPORAL_VERSION: u32 = 1;
/// Bytes of the header at the start of the payload.
pub const TEMPORAL_HEADER_SIZE: usize = 32;
/// Bytes of a node entry before its samples.
pub const TEMPORAL_NODE_FIXED: usize = 20;
/// Bytes of a page pointer, which has no samples.
pub const TEMPORAL_POINTER_SIZE: usize = 48;

/// Every `stride`-th point's time is sampled, plus the last.
///
/// 1000 is what the reference converter recommends, and the viewer here only
/// needs a node's first and last sample — the minimum and maximum — to prune.
/// The samples between them are for a reader that wants to estimate a point
/// range inside a node; a smaller stride makes that sharper and the pages
/// bigger.
pub const DEFAULT_TEMPORAL_STRIDE: u32 = 1000;

/// The 32-byte header.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TemporalHeader {
    pub stride: u32,
    pub node_count: u32,
    pub page_count: u32,
    /// Absolute file offset, like the COPC hierarchy's.
    pub root_page_offset: u64,
    pub root_page_size: u32,
}

impl TemporalHeader {
    pub fn to_bytes(&self) -> [u8; TEMPORAL_HEADER_SIZE] {
        let mut b = [0u8; TEMPORAL_HEADER_SIZE];
        b[0..4].copy_from_slice(&TEMPORAL_VERSION.to_le_bytes());
        b[4..8].copy_from_slice(&self.stride.to_le_bytes());
        b[8..12].copy_from_slice(&self.node_count.to_le_bytes());
        b[12..16].copy_from_slice(&self.page_count.to_le_bytes());
        b[16..24].copy_from_slice(&self.root_page_offset.to_le_bytes());
        b[24..28].copy_from_slice(&self.root_page_size.to_le_bytes());
        b
    }

    pub fn parse(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < TEMPORAL_HEADER_SIZE {
            return Err(Error::not_format(
                "a COPC temporal index",
                format!(
                    "the header is {} bytes, not {TEMPORAL_HEADER_SIZE}",
                    bytes.len()
                ),
            ));
        }
        let u32_at = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
        let version = u32_at(0);
        if version != TEMPORAL_VERSION {
            return Err(Error::Unsupported(format!(
                "COPC temporal index version {version}; only {TEMPORAL_VERSION} is understood"
            )));
        }
        let header = Self {
            stride: u32_at(4),
            node_count: u32_at(8),
            page_count: u32_at(12),
            root_page_offset: u64::from_le_bytes(bytes[16..24].try_into().unwrap()),
            root_page_size: u32_at(24),
        };
        if header.stride == 0 {
            return Err(Error::not_format(
                "a COPC temporal index",
                "the stride is 0; the spec requires at least 1",
            ));
        }
        Ok(header)
    }
}

/// One entry of a temporal page.
#[derive(Debug, Clone, PartialEq)]
pub enum TemporalEntry {
    /// A node's sampled times, non-decreasing: first is its minimum, last its
    /// maximum.
    Node { key: OctreeKey, samples: Vec<f64> },
    /// `sample_count == 0`: a further page, and the time range of everything
    /// under `key`.
    Page {
        key: OctreeKey,
        offset: u64,
        size: u32,
        time_min: f64,
        time_max: f64,
    },
}

/// The times a node of points, already sorted, is indexed by: index 0, every
/// multiple of `stride`, and the last index. Spec §7.
pub fn sample_times(sorted: &[f64], stride: u32) -> Vec<f64> {
    let stride = stride.max(1) as usize;
    let Some(&last) = sorted.last() else {
        return Vec::new();
    };
    let mut out: Vec<f64> = sorted.iter().step_by(stride).copied().collect();
    if (sorted.len() - 1) % stride != 0 {
        out.push(last);
    }
    out
}

fn write_key(out: &mut Vec<u8>, key: OctreeKey) {
    for v in [key.level, key.x, key.y, key.z] {
        out.extend_from_slice(&(v as i32).to_le_bytes());
    }
}

/// Append one entry to a page.
pub fn write_entry(out: &mut Vec<u8>, entry: &TemporalEntry) {
    match entry {
        TemporalEntry::Node { key, samples } => {
            write_key(out, *key);
            out.extend_from_slice(&(samples.len() as u32).to_le_bytes());
            for t in samples {
                out.extend_from_slice(&t.to_le_bytes());
            }
        }
        TemporalEntry::Page {
            key,
            offset,
            size,
            time_min,
            time_max,
        } => {
            write_key(out, *key);
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&offset.to_le_bytes());
            out.extend_from_slice(&size.to_le_bytes());
            out.extend_from_slice(&time_min.to_le_bytes());
            out.extend_from_slice(&time_max.to_le_bytes());
        }
    }
}

/// Parse one temporal page.
pub fn parse_temporal_page(bytes: &[u8]) -> Result<Vec<TemporalEntry>> {
    let short = |at: usize| {
        Error::not_format(
            "a COPC temporal page",
            format!(
                "an entry at byte {at} runs past the end of its {}-byte page",
                bytes.len()
            ),
        )
    };
    let mut out = Vec::new();
    let mut p = 0;
    while p < bytes.len() {
        if p + TEMPORAL_NODE_FIXED > bytes.len() {
            return Err(short(p));
        }
        let i32_at = |at: usize| i32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
        let f64_at = |at: usize| f64::from_le_bytes(bytes[at..at + 8].try_into().unwrap());
        let (level, x, y, z) = (i32_at(p), i32_at(p + 4), i32_at(p + 8), i32_at(p + 12));
        if level < 0 || x < 0 || y < 0 || z < 0 {
            return Err(Error::not_format(
                "a COPC temporal page",
                format!("the entry {level}-{x}-{y}-{z} has a negative field"),
            ));
        }
        let key = OctreeKey::new(level as u32, x as u32, y as u32, z as u32);
        let count = u32::from_le_bytes(bytes[p + 16..p + 20].try_into().unwrap()) as usize;
        if count == 0 {
            if p + TEMPORAL_POINTER_SIZE > bytes.len() {
                return Err(short(p));
            }
            out.push(TemporalEntry::Page {
                key,
                offset: u64::from_le_bytes(bytes[p + 20..p + 28].try_into().unwrap()),
                size: u32::from_le_bytes(bytes[p + 28..p + 32].try_into().unwrap()),
                time_min: f64_at(p + 32),
                time_max: f64_at(p + 40),
            });
            p += TEMPORAL_POINTER_SIZE;
        } else {
            let end = p + TEMPORAL_NODE_FIXED + count * 8;
            if end > bytes.len() {
                return Err(short(p));
            }
            let samples = (0..count)
                .map(|i| f64_at(p + TEMPORAL_NODE_FIXED + i * 8))
                .collect();
            out.push(TemporalEntry::Node { key, samples });
            p = end;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn samples_first_every_stride_and_last() {
        let t: Vec<f64> = (0..10).map(f64::from).collect();
        assert_eq!(sample_times(&t, 4), vec![0.0, 4.0, 8.0, 9.0]);
        // The last index is a multiple of the stride: not sampled twice.
        assert_eq!(sample_times(&t[..9], 4), vec![0.0, 4.0, 8.0]);
        assert_eq!(sample_times(&[5.0], 1000), vec![5.0]);
        assert!(sample_times(&[], 1000).is_empty());
    }

    #[test]
    fn header_is_the_struct_not_the_table() {
        let h = TemporalHeader {
            stride: 1000,
            node_count: 821,
            page_count: 63,
            root_page_offset: 106_134_279,
            root_page_size: 37_124,
        };
        let b = h.to_bytes();
        // root_page_size at 24, reserved zero at 28.
        assert_eq!(u32::from_le_bytes(b[24..28].try_into().unwrap()), 37_124);
        assert_eq!(&b[28..32], &[0, 0, 0, 0]);
        assert_eq!(TemporalHeader::parse(&b).unwrap(), h);
    }

    #[test]
    fn page_round_trips() {
        let entries = vec![
            TemporalEntry::Node {
                key: OctreeKey::new(0, 0, 0, 0),
                samples: vec![1.5, 2.5, 9.0],
            },
            TemporalEntry::Page {
                key: OctreeKey::new(4, 3, 2, 1),
                offset: 12345,
                size: 678,
                time_min: 1.5,
                time_max: 4.0,
            },
        ];
        let mut bytes = Vec::new();
        for e in &entries {
            write_entry(&mut bytes, e);
        }
        assert_eq!(bytes.len(), 20 + 3 * 8 + 48);
        assert_eq!(parse_temporal_page(&bytes).unwrap(), entries);
        assert!(parse_temporal_page(&bytes[..bytes.len() - 1]).is_err());
    }
}
