//! Isolated points a live capture never should have kept.
//!
//! ARKit abandons feature points internally — decides mid-scan that a
//! detection was spurious, or simply loses track of it — but nothing in this
//! pipeline is ever told, so an abandoned point sits forever wherever it was
//! first seen. `plano-captura-live.md` §9 accepted this as a deliberate v1
//! gap ("apagar não entra, porque uma feature abandonada pelo rastreamento
//! continua a ser quase sempre um ponto real da cena") — but most of what
//! survives reads as exactly the opposite: a real, if sparse, surface still
//! has a handful of neighbours nearby; a feature ARKit gave up on usually has
//! none at all, floating alone in space no other point ever touches.
//!
//! This is the standard fix for that noise profile — radius outlier removal,
//! the same idea PCL's `RadiusOutlierRemoval` implements. It is opt-in
//! (`ConvertOptions::outlier_filter` defaults to `None`) and every caller but
//! the live-capture branch of the runner leaves it off: a genuinely sparse
//! survey region is not the failure mode this targets, and silently deleting
//! real data is exactly what `convert.rs`'s module doc promises never to do —
//! hence the points removed always come back as a [`Warning`], never as a
//! number nobody sees.

use std::collections::HashMap;

use crate::record::{dequantize, position};
use crate::warning::Warning;

/// Neighbour-count threshold for keeping a point.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OutlierFilter {
    /// CRS units. Two points farther apart than this never count as
    /// neighbours of one another.
    pub radius: f64,
    /// A point with fewer neighbours than this within `radius` is dropped.
    pub min_neighbors: u32,
}

impl OutlierFilter {
    /// Tuned for an ARKit room-scale capture, whose coordinates are metres:
    /// 15 cm groups roughly a hand-sized patch of real surface, and 3
    /// neighbours is enough to keep a thin real edge while dropping a single
    /// stray point that has nothing around it at all.
    pub const CAPTURE_DEFAULT: Self = Self {
        radius: 0.15,
        min_neighbors: 3,
    };
}

/// Drop records with fewer than `filter.min_neighbors` other points within
/// `filter.radius`, and report how many.
///
/// Grid-bucketed rather than a tree: `filter.radius` doubles as the cell
/// size, so a point's whole neighbourhood is its own cell plus the 26 around
/// it — one hash lookup per axis instead of a tree descent, which is all a
/// capture (at most a few million points) needs. Density is judged against
/// the FULL input, read once into `points` before anything is dropped, so
/// removing one point never changes whether its neighbour still counts —
/// order-dependent thinning would make the result depend on where in the
/// buffer a point happened to land.
pub fn filter_outliers(
    records: &[u8],
    stride: usize,
    scale: [f64; 3],
    offset: [f64; 3],
    filter: OutlierFilter,
) -> (Vec<u8>, Warning) {
    let count = records.len() / stride;
    if count == 0 || filter.radius <= 0.0 {
        return (
            records.to_vec(),
            Warning::new(
                "capture-outliers-dropped",
                "capture",
                "0 of 0 points dropped.",
            ),
        );
    }

    let cell = filter.radius;
    let mut points = Vec::with_capacity(count);
    let mut grid: HashMap<(i64, i64, i64), Vec<u32>> = HashMap::with_capacity(count);

    for (i, record) in records.chunks_exact(stride).enumerate() {
        let raw = position(record);
        let p = [
            dequantize(raw[0], scale[0], offset[0]),
            dequantize(raw[1], scale[1], offset[1]),
            dequantize(raw[2], scale[2], offset[2]),
        ];
        points.push(p);
        grid.entry(cell_key(p, cell)).or_default().push(i as u32);
    }

    let r2 = filter.radius * filter.radius;
    let mut kept = Vec::with_capacity(records.len());
    let mut dropped = 0u32;

    for (i, record) in records.chunks_exact(stride).enumerate() {
        let p = points[i];
        let (cx, cy, cz) = cell_key(p, cell);
        let mut neighbors = 0u32;
        'search: for dx in -1..=1i64 {
            for dy in -1..=1i64 {
                for dz in -1..=1i64 {
                    let Some(bucket) = grid.get(&(cx + dx, cy + dy, cz + dz)) else {
                        continue;
                    };
                    for &j in bucket {
                        if j as usize == i {
                            continue;
                        }
                        let q = points[j as usize];
                        let d2 =
                            (p[0] - q[0]).powi(2) + (p[1] - q[1]).powi(2) + (p[2] - q[2]).powi(2);
                        if d2 <= r2 {
                            neighbors += 1;
                            if neighbors >= filter.min_neighbors {
                                break 'search;
                            }
                        }
                    }
                }
            }
        }

        if neighbors >= filter.min_neighbors {
            kept.extend_from_slice(record);
        } else {
            dropped += 1;
        }
    }

    let warning = Warning::new(
        "capture-outliers-dropped",
        "capture",
        format!(
            "{dropped} of {count} points had fewer than {} neighbours within {:.2}: dropped as \
             isolated noise a live capture leaves behind when ARKit abandons a feature (see \
             plano-captura-live.md §9).",
            filter.min_neighbors, filter.radius,
        ),
    );

    (kept, warning)
}

#[inline]
fn cell_key(p: [f64; 3], cell: f64) -> (i64, i64, i64) {
    (
        (p[0] / cell).floor() as i64,
        (p[1] / cell).floor() as i64,
        (p[2] / cell).floor() as i64,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::{quantize, set_position};

    const SCALE: [f64; 3] = [0.001, 0.001, 0.001];
    const OFFSET: [f64; 3] = [0.0; 3];

    fn records(points: &[[f64; 3]]) -> Vec<u8> {
        let mut out = vec![0u8; points.len() * 12];
        for (i, p) in points.iter().enumerate() {
            set_position(
                &mut out[i * 12..i * 12 + 12],
                [
                    quantize(p[0], SCALE[0], OFFSET[0]),
                    quantize(p[1], SCALE[1], OFFSET[1]),
                    quantize(p[2], SCALE[2], OFFSET[2]),
                ],
            );
        }
        out
    }

    /// A tight cluster of real points plus one isolated point far from all of
    /// them: the cluster survives, the loner does not.
    #[test]
    fn a_lone_point_is_dropped_and_a_cluster_survives() {
        let mut points: Vec<[f64; 3]> = Vec::new();
        // A 4x4x4 grid at 5cm spacing: every point has plenty of neighbours
        // within a 15cm radius.
        for x in 0..4 {
            for y in 0..4 {
                for z in 0..4 {
                    points.push([x as f64 * 0.05, y as f64 * 0.05, z as f64 * 0.05]);
                }
            }
        }
        let cluster_count = points.len();
        // Ten metres away: nothing else is within any sane radius of it.
        points.push([10.0, 10.0, 10.0]);

        let input = records(&points);
        let (kept, warning) =
            filter_outliers(&input, 12, SCALE, OFFSET, OutlierFilter::CAPTURE_DEFAULT);

        assert_eq!(kept.len() / 12, cluster_count);
        assert!(warning.message.starts_with("1 of 65 points"));
    }

    /// Two points near each other but far from everything else: with
    /// `min_neighbors: 1` each has exactly the one neighbour it needs.
    #[test]
    fn a_pair_survives_when_one_neighbour_is_enough() {
        let points = vec![[0.0, 0.0, 0.0], [0.05, 0.0, 0.0]];
        let input = records(&points);
        let filter = OutlierFilter {
            radius: 0.15,
            min_neighbors: 1,
        };
        let (kept, _) = filter_outliers(&input, 12, SCALE, OFFSET, filter);
        assert_eq!(kept.len() / 12, 2);
    }

    /// The same pair against the default (`min_neighbors: 3`): one neighbour
    /// each is not enough, so both are dropped — a threshold picked for a
    /// real capture, not for two points alone in the test.
    #[test]
    fn the_same_pair_is_dropped_against_the_default_threshold() {
        let points = vec![[0.0, 0.0, 0.0], [0.05, 0.0, 0.0]];
        let input = records(&points);
        let (kept, _) = filter_outliers(&input, 12, SCALE, OFFSET, OutlierFilter::CAPTURE_DEFAULT);
        assert_eq!(kept.len(), 0);
    }

    /// A neighbour in an ADJACENT cell still counts: the grid search checks
    /// the 26 cells around a point's own, not just its own cell.
    #[test]
    fn neighbours_across_a_cell_boundary_still_count() {
        let cell = 0.15;
        // Two points straddling a cell boundary, close enough to be within
        // radius of each other despite falling in different cells.
        let mut points: Vec<[f64; 3]> = vec![[cell - 0.02, 0.0, 0.0], [cell + 0.02, 0.0, 0.0]];
        // Pad each with two more close neighbours so both clear
        // `min_neighbors: 3` together rather than needing a fourth point.
        points.push([cell - 0.02, 0.02, 0.0]);
        points.push([cell + 0.02, 0.02, 0.0]);
        let input = records(&points);
        let (kept, _) = filter_outliers(&input, 12, SCALE, OFFSET, OutlierFilter::CAPTURE_DEFAULT);
        assert_eq!(kept.len() / 12, 4);
    }

    #[test]
    fn an_empty_input_is_a_no_op() {
        let (kept, warning) =
            filter_outliers(&[], 12, SCALE, OFFSET, OutlierFilter::CAPTURE_DEFAULT);
        assert!(kept.is_empty());
        assert_eq!(warning.message, "0 of 0 points dropped.");
    }
}
