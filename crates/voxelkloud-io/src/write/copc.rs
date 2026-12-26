//! The COPC writer.
//!
//! One LAS 1.4 file whose laszip chunks are the octree's nodes. The format is
//! almost entirely LAS — what makes it COPC is a 160-byte VLR at the front
//! saying where the root cube and the hierarchy are, and an EVLR at the back
//! holding pages of 32-byte entries.
//!
//! **Ours, deliberately.** `copc-rs` ships a writer and its level distribution
//! is documented as wrong; PDAL's is correct and is a C++ dependency with a
//! different build for every platform. Writing this is a few hundred lines and
//! makes the recommended output of the toolchain something this project can
//! fix on a Tuesday.
//!
//! The order of operations is forced by the format and worth stating: the
//! laszip VLR has to be written before the points it describes, the chunk table
//! after them, the hierarchy after that (it holds file offsets), and the header
//! last of all — because until the hierarchy is written, its offset is not
//! known. So the header is written twice, and the second one is the truth.
//!
//! When the points carry GPS time, a second EVLR follows the hierarchy: the
//! temporal index ([`crate::las::copc_temporal`]). It costs one sort per node —
//! the index is only meaningful over points ordered by time — and a few hundred
//! bytes per node, and it is what lets a viewer show one pass of a multi-pass
//! survey without decoding the others. A cloud whose times are all equal (a
//! scan with no clock) gets no index: it would prune nothing.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::Path;

use laz::{LasZipCompressor, LazItemRecordBuilder, LazItemType, LazVlrBuilder};

use crate::build::{BuiltNode, NodeSink};
use crate::error::{Error, Result};
use crate::las::copc::{
    COPC_ENTRY_SIZE, COPC_HIERARCHY_RECORD_ID, COPC_INFO_RECORD_ID, COPC_INFO_SIZE, COPC_USER_ID,
};
use crate::las::copc_temporal::{
    sample_times, write_entry, TemporalEntry, TemporalHeader, DEFAULT_TEMPORAL_STRIDE,
    TEMPORAL_HEADER_SIZE, TEMPORAL_RECORD_ID, TEMPORAL_USER_ID,
};
use crate::octree::{children_with_ancestors, OctreeKey};
use crate::record::at;

use super::las_write::{
    count_returns, patch_header, projection_vlrs, write_evlr, write_f64, write_i32, write_u64,
    write_vlr, OutHeader, OutVlr, HEADER_SIZE, VLR_HEADER_SIZE,
};
use super::{WriteOptions, WriteReport};

/// Levels of the tree one hierarchy page covers before it defers to another.
///
/// Four levels is at most 1 + 8 + 64 + 512 entries, so 18 KB — one read that
/// opens most of a cloud, and small enough that a viewer showing the top of a
/// deep tree does not pull the whole index. The spec fixes nothing here; this
/// is the trade every implementation makes for itself.
const PAGE_LEVELS: u32 = 4;

/// Nodes a subtree must hold before it is worth a page of its own.
///
/// Paging by depth alone made 417 pages for an 832-node tree: every node at the
/// cut got one, most of them holding a handful of entries, and reading the
/// hierarchy became 418 round trips. A page is a request, so it has to buy more
/// than it costs.
const MIN_PAGE_NODES: usize = 32;

/// Levels one temporal page covers, and the subtree it takes to earn one.
///
/// Smaller than the hierarchy's, because a temporal entry is five times the
/// size of a hierarchy entry: a node's samples at a stride of 1000 are ~160
/// bytes against 32. With the hierarchy's rule a 20M-point cloud (1,230 nodes,
/// depth 5 — our trees are wide and shallow) put 194 KB of its 195 KB index in
/// the root page, against the spec's advice of 4-16 KB.
const TEMPORAL_PAGE_LEVELS: u32 = 2;
const TEMPORAL_MIN_PAGE_NODES: usize = 8;

struct NodeRef {
    offset: u64,
    size: u64,
    count: u64,
    /// The node's sampled GPS times, for the temporal index. Empty when the
    /// cloud has no time.
    samples: Vec<f64>,
}

/// Generic over where the bytes go.
///
/// A file on a workstation, and a `Cursor<Vec<u8>>` in a browser tab — which is
/// the whole of what "convert without uploading" needs from this side. The COPC
/// layout is seek-heavy by construction — the header is written twice, because
/// until the hierarchy exists its offset is not known — so the bound is
/// `Write + Seek` rather than `Write` alone: a socket cannot be a sink here, and
/// pretending otherwise would produce a file with a lying header. `Send + Sync`
/// comes from laz-rs, which holds the sink inside a boxed compressor it declares
/// thread safe.
pub struct CopcWriter<W: Write + Seek + Send + Sync + 'static> {
    compressor: LasZipCompressor<'static, W>,
    options: WriteOptions,
    /// Where the current chunk starts.
    at: u64,
    nodes: Vec<(OctreeKey, NodeRef)>,
    points: u64,
    depth: u32,
    gps_time: [f64; 2],
    points_by_return: [u64; 15],
    vlr_count: u32,
    offset_to_point_data: u32,
    /// Whether the projection went in as WKT, which the header has to agree
    /// with when it is written for the second time.
    wkt: bool,
    path: String,
}

impl CopcWriter<BufWriter<File>> {
    /// Write to a file.
    pub fn create(path: &Path, options: WriteOptions) -> Result<Self> {
        let file = BufWriter::with_capacity(1 << 20, File::create(path)?);
        Self::new(file, options, path.display().to_string())
    }
}

impl<W: Write + Seek + Send + Sync + 'static> CopcWriter<W> {
    /// Write to anything seekable. `label` is for the report and for messages.
    pub fn new(sink: W, options: WriteOptions, label: String) -> Result<Self> {
        let stride = options.stride();
        let extra = options.layout.extra;

        // The laszip items are the record's fields, in order. `Point14` is the
        // format 6/7/8 core; colour, near infrared and the extra bytes are
        // separate items, and getting the set wrong produces a file that
        // compresses and cannot be read back.
        let mut items = LazItemRecordBuilder::new();
        items.add_item(LazItemType::Point14);
        if options.layout.has_color() {
            if options.layout.has_nir() {
                items.add_item(LazItemType::RGBNIR14);
            } else {
                items.add_item(LazItemType::RGB14);
            }
        }
        if extra > 0 {
            items.add_item(LazItemType::Byte14(extra as u16));
        }
        // Variable-size chunks: a COPC node is a chunk, and nodes hold whatever
        // the sampling gave them.
        let laz_vlr = LazVlrBuilder::new(items.build())
            .with_variable_chunk_size()
            .build();

        let mut laszip_vlr = Vec::new();
        laz_vlr
            .write_to(&mut laszip_vlr)
            .map_err(|e| Error::Codec(format!("laszip VLR: {e}")))?;
        // The compressor takes the vlr by value; the bytes above are the copy
        // that goes in the file.
        let laz_vlr_for_compressor = laz_vlr;

        let mut vlrs = vec![
            // The copc VLR must be first, immediately after the header: that is
            // what lets a reader identify the file from one ranged GET. Its
            // contents are patched at the end.
            OutVlr::new(
                COPC_USER_ID,
                COPC_INFO_RECORD_ID,
                "COPC info VLR",
                vec![0u8; COPC_INFO_SIZE],
            ),
            OutVlr::new(
                crate::las::LASZIP_USER_ID,
                crate::las::LASZIP_RECORD_ID,
                "laszip variable chunks",
                laszip_vlr,
            ),
        ];
        // The source's own projection records, unchanged. `wkt` is whether one
        // of them is the WKT the global encoding bit promises.
        let (projection, wkt) = projection_vlrs(&options.projection_vlrs);
        vlrs.extend(projection);
        if !options.layout.extra_vlr.is_empty() {
            vlrs.push(OutVlr::new(
                "LASF_Spec",
                4,
                "Extra Bytes",
                options.layout.extra_vlr.clone(),
            ));
        }

        let offset_to_point_data =
            (HEADER_SIZE + vlrs.iter().map(OutVlr::size).sum::<usize>()) as u32;

        let mut file = sink;
        let header = OutHeader {
            point_format: options.layout.format,
            point_size: stride as u16,
            compressed: true,
            point_count: 0,
            scale: options.scale,
            offset: options.offset,
            min: options.extent.min,
            max: options.extent.max,
            offset_to_point_data,
            vlr_count: vlrs.len() as u32,
            evlr_offset: 0,
            evlr_count: 1,
            generator: options.generator.clone(),
            wkt,
            gps_adjusted: options.gps_adjusted,
            creation: options.creation,
            points_by_return: [0; 15],
        };
        file.write_all(&header.to_bytes())?;
        for vlr in &vlrs {
            write_vlr(&mut file, vlr)?;
        }

        let wkt_bit = wkt;
        let mut compressor = LasZipCompressor::new(file, laz_vlr_for_compressor)
            .map_err(|e| Error::Codec(format!("laszip compressor: {e}")))?;
        // Reserved here rather than on the first point, so the offset of the
        // first chunk is known before anything is compressed into it.
        compressor
            .reserve_offset_to_chunk_table()
            .map_err(|e| Error::Codec(format!("chunk table: {e}")))?;
        let at = compressor.get_mut().stream_position()?;

        Ok(Self {
            compressor,
            options,
            at,
            nodes: Vec::new(),
            points: 0,
            depth: 0,
            gps_time: [f64::INFINITY, f64::NEG_INFINITY],
            points_by_return: [0; 15],
            vlr_count: vlrs.len() as u32,
            offset_to_point_data,
            wkt: wkt_bit,
            path: label,
        })
    }

    /// Compress one node into its own chunk.
    pub fn write_node(&mut self, node: &BuiltNode) -> Result<()> {
        let stride = self.options.stride();
        let count = (node.records.len() / stride) as u64;
        if count == 0 {
            return Ok(());
        }
        if count > i32::MAX as u64 {
            return Err(Error::Unsupported(format!(
                "node {} holds {count} points and a COPC hierarchy entry counts them in an \
                 i32. Convert with a smaller span.",
                node.key.ept_name()
            )));
        }

        count_returns(&node.records, stride, &mut self.points_by_return);

        let time_of = |record: &[u8]| {
            f64::from_le_bytes(record[at::GPS_TIME..at::GPS_TIME + 8].try_into().unwrap())
        };
        let mut times: Vec<f64> = node.records.chunks_exact(stride).map(time_of).collect();
        for &time in &times {
            if time < self.gps_time[0] {
                self.gps_time[0] = time;
            }
            if time > self.gps_time[1] {
                self.gps_time[1] = time;
            }
        }

        // The temporal index samples a node in time order, so the node has to
        // BE in time order. Which points a node holds is the builder's
        // decision; their order inside the chunk is nobody's, and nothing that
        // reads a COPC node reads less than all of it. Stable, so points that
        // share a time keep the builder's order.
        let mut sorted = None;
        let samples = if self.options.has_gps_time {
            if times.windows(2).any(|w| w[1] < w[0]) {
                let mut order: Vec<usize> = (0..times.len()).collect();
                order.sort_by(|&a, &b| times[a].total_cmp(&times[b]));
                let mut records = Vec::with_capacity(node.records.len());
                for &i in &order {
                    records.extend_from_slice(&node.records[i * stride..(i + 1) * stride]);
                }
                times = order.iter().map(|&i| times[i]).collect();
                sorted = Some(records);
            }
            sample_times(&times, DEFAULT_TEMPORAL_STRIDE)
        } else {
            Vec::new()
        };
        let records = sorted.as_deref().unwrap_or(&node.records);

        self.compressor
            .compress_many(records)
            .map_err(|e| Error::Codec(format!("compressing {}: {e}", node.key.ept_name())))?;
        self.compressor.finish_current_chunk().map_err(|e| {
            Error::Codec(format!(
                "closing the chunk for {}: {e}",
                node.key.ept_name()
            ))
        })?;

        let now = self.compressor.get_mut().stream_position()?;
        self.nodes.push((
            node.key,
            NodeRef {
                offset: self.at,
                size: now - self.at,
                count,
                samples,
            },
        ));
        self.at = now;
        self.points += count;
        self.depth = self.depth.max(node.key.level);
        Ok(())
    }

    /// Chunk table, hierarchy, and the header that finally tells the truth.
    ///
    /// Hands the sink back with the report: a caller writing to memory wants
    /// the bytes, and a caller writing to a file can drop it.
    pub fn finish(mut self) -> Result<(WriteReport, W)> {
        self.compressor
            .done()
            .map_err(|e| Error::Codec(format!("finishing the point data: {e}")))?;

        let Self {
            compressor,
            options,
            nodes,
            points,
            depth,
            gps_time,
            points_by_return,
            vlr_count,
            offset_to_point_data,
            wkt,
            path,
            ..
        } = self;
        let mut file = compressor.into_inner();

        let evlr_offset = file.stream_position()?;
        // The payload begins after the extended record's own 60-byte header,
        // and every page offset inside it is absolute — so the base has to
        // account for that header before a single page is serialized.
        let payload_at = evlr_offset + super::las_write::EVLR_HEADER_SIZE as u64;
        let (pages, root) = build_pages(&nodes, payload_at);

        write_evlr(
            &mut file,
            &OutVlr::new(
                COPC_USER_ID,
                COPC_HIERARCHY_RECORD_ID,
                "COPC hierarchy",
                pages,
            ),
        )?;

        // The temporal index, when there is time to index. Its pages hold
        // absolute offsets too, and they start after its own header.
        let has_time = options.has_gps_time && gps_time[0].is_finite() && gps_time[1] > gps_time[0];
        let mut evlr_count = 1;
        if has_time {
            let temporal_at = file.stream_position()?;
            let payload_at = temporal_at + super::las_write::EVLR_HEADER_SIZE as u64;
            let payload = build_temporal(&nodes, payload_at);
            write_evlr(
                &mut file,
                &OutVlr::new(
                    TEMPORAL_USER_ID,
                    TEMPORAL_RECORD_ID,
                    "COPC temporal index",
                    payload,
                ),
            )?;
            evlr_count = 2;
        }

        // Preserve the appended length before seeking back to patch metadata.
        let bytes = file.stream_position()?;

        // Now the copc VLR can be filled in: it names the root page, which did
        // not exist until a moment ago.
        let cube = options.cube;
        let center = cube.center();
        let mut info = vec![0u8; COPC_INFO_SIZE];
        write_f64(&mut info, 0, center[0]);
        write_f64(&mut info, 8, center[1]);
        write_f64(&mut info, 16, center[2]);
        write_f64(&mut info, 24, cube.longest_edge() * 0.5);
        write_f64(&mut info, 32, options.spacing);
        write_u64(&mut info, 40, root.0);
        write_u64(&mut info, 48, root.1);
        let gps = if gps_time[0].is_finite() {
            gps_time
        } else {
            [0.0, 0.0]
        };
        write_f64(&mut info, 56, gps[0]);
        write_f64(&mut info, 64, gps[1]);

        file.seek(SeekFrom::Start((HEADER_SIZE + VLR_HEADER_SIZE) as u64))?;
        file.write_all(&info)?;

        let header = OutHeader {
            point_format: options.layout.format,
            point_size: options.stride() as u16,
            compressed: true,
            point_count: points,
            scale: options.scale,
            offset: options.offset,
            min: options.extent.min,
            max: options.extent.max,
            offset_to_point_data,
            vlr_count,
            evlr_offset,
            evlr_count,
            generator: options.generator.clone(),
            wkt,
            gps_adjusted: options.gps_adjusted,
            creation: options.creation,
            points_by_return,
        };
        patch_header(&mut file, &header)?;
        file.flush()?;

        Ok((
            WriteReport {
                nodes: nodes.len() as u64,
                points,
                depth,
                bytes,
                path,
            },
            file,
        ))
    }
}

/// Serialize the hierarchy into pages, returning the payload and the root
/// page's absolute offset and size.
///
/// Children before parents, because a page reference has to carry the offset of
/// a page that already exists.
fn build_pages(nodes: &[(OctreeKey, NodeRef)], base: u64) -> (Vec<u8>, (u64, u64)) {
    let tree = Tree::of(nodes);
    let mut buffer = Vec::new();
    let root = emit_page(tree.root, &tree, base, &mut buffer);
    (buffer, root)
}

/// The shape both indexes are cut from: every key, its children, and how many
/// keys sit under each.
struct Tree<'a> {
    index: HashMap<OctreeKey, &'a NodeRef>,
    children: HashMap<OctreeKey, Vec<OctreeKey>>,
    sizes: HashMap<OctreeKey, usize>,
    /// Deepest first, so a fold over it sees children before parents.
    bottom_up: Vec<OctreeKey>,
    root: OctreeKey,
}

impl<'a> Tree<'a> {
    fn of(nodes: &'a [(OctreeKey, NodeRef)]) -> Self {
        let index: HashMap<OctreeKey, &NodeRef> =
            nodes.iter().map(|(key, node)| (*key, node)).collect();

        // Every key the hierarchy will describe, WRITTEN OR NOT.
        let children = children_with_ancestors(index.keys().copied());
        let all: HashSet<OctreeKey> = index.keys().chain(children.keys()).copied().collect();

        // Subtree sizes, so the cut can ask whether a page is worth it.
        let mut sizes: HashMap<OctreeKey, usize> = HashMap::new();
        let mut bottom_up: Vec<OctreeKey> = all.iter().copied().collect();
        bottom_up.sort_by_key(|key| (std::cmp::Reverse(key.level), key.x, key.y, key.z));
        for key in &bottom_up {
            let own = 1 + children
                .get(key)
                .map(|list| {
                    list.iter()
                        .map(|c| sizes.get(c).copied().unwrap_or(0))
                        .sum()
                })
                .unwrap_or(0);
            sizes.insert(*key, own);
        }

        // THE SHALLOWEST node, not the first one written. In core the builder emits
        // a parent before its children and the two are the same node; out of core
        // it builds each cell's subtree first and fills in the levels above them
        // afterwards, so the first arrival is several levels down. Taking it as the
        // root produced a file whose hierarchy described one subtree and dropped
        // every other node — on a 241M-point cloud, 181 entries out of 18,545 and
        // 0.98% of the points reachable, with the points themselves all present and
        // correct in the chunks nothing pointed at.
        let root = all
            .iter()
            .copied()
            .min_by_key(|key| (key.level, key.x, key.y, key.z))
            .unwrap_or(OctreeKey::ROOT);

        Self {
            index,
            children,
            sizes,
            bottom_up,
            root,
        }
    }

    /// Whether `node`, reached `depth` levels below the top of its page, gets a
    /// page of its own: deep enough, and with enough under it to be worth a
    /// request.
    fn splits(&self, node: OctreeKey, depth: u32, levels: u32, min_nodes: usize) -> bool {
        depth >= levels && self.sizes.get(&node).copied().unwrap_or(1) >= min_nodes
    }
}

/// Serialize the page rooted at `key`, and every page below it.
fn emit_page(key: OctreeKey, tree: &Tree, base: u64, buffer: &mut Vec<u8>) -> (u64, u64) {
    let Tree {
        index, children, ..
    } = tree;
    let mut entries: Vec<[u8; COPC_ENTRY_SIZE]> = Vec::new();
    let mut queue = vec![(key, 0u32)];

    while let Some((node, depth)) = queue.pop() {
        if tree.splits(node, depth, PAGE_LEVELS, MIN_PAGE_NODES) {
            // Deep enough, and big enough to be worth a request: this subtree
            // gets its own page, which has to exist before this one can point
            // at it.
            let (offset, size) = emit_page(node, tree, base, buffer);
            entries.push(entry(node, offset, size, -1));
            continue;
        }
        if let Some(node_ref) = index.get(&node) {
            entries.push(entry(
                node,
                node_ref.offset,
                node_ref.size,
                node_ref.count as i64,
            ));
        } else if children.contains_key(&node) {
            // A node the build never wrote but whose descendants it did. COPC
            // has a spelling for exactly this — offset, size and count all
            // zero — and it is what keeps the chain walkable.
            entries.push(entry(node, 0, 0, 0));
        }
        for child in children.get(&node).into_iter().flatten() {
            queue.push((*child, depth + 1));
        }
    }

    let offset = base + buffer.len() as u64;
    for e in &entries {
        buffer.extend_from_slice(e);
    }
    (offset, (entries.len() * COPC_ENTRY_SIZE) as u64)
}

/// Serialize the temporal index: its header, then pages, children before
/// parents for the same reason as the hierarchy's.
fn build_temporal(nodes: &[(OctreeKey, NodeRef)], payload_at: u64) -> Vec<u8> {
    let tree = Tree::of(nodes);

    // Each subtree's time range, folded up from the leaves. A page pointer
    // MUST carry the exact range of everything under it (spec §9.3): a viewer
    // that trusts a range too narrow drops points that are there.
    let mut ranges: HashMap<OctreeKey, (f64, f64)> = HashMap::new();
    for key in &tree.bottom_up {
        let mut range = tree
            .index
            .get(key)
            .and_then(|n| Some((*n.samples.first()?, *n.samples.last()?)))
            .unwrap_or((f64::INFINITY, f64::NEG_INFINITY));
        for child in tree.children.get(key).into_iter().flatten() {
            if let Some(&(lo, hi)) = ranges.get(child) {
                range = (range.0.min(lo), range.1.max(hi));
            }
        }
        ranges.insert(*key, range);
    }

    let base = payload_at + TEMPORAL_HEADER_SIZE as u64;
    let mut buffer = Vec::new();
    let mut pages = 0u32;
    let mut node_count = 0u32;
    let (root_offset, root_size) = emit_temporal_page(
        tree.root,
        &tree,
        &ranges,
        base,
        &mut buffer,
        &mut pages,
        &mut node_count,
    );

    let header = TemporalHeader {
        stride: DEFAULT_TEMPORAL_STRIDE,
        node_count,
        page_count: pages,
        root_page_offset: root_offset,
        root_page_size: root_size,
    };
    let mut payload = header.to_bytes().to_vec();
    payload.extend_from_slice(&buffer);
    payload
}

fn emit_temporal_page(
    key: OctreeKey,
    tree: &Tree,
    ranges: &HashMap<OctreeKey, (f64, f64)>,
    base: u64,
    buffer: &mut Vec<u8>,
    pages: &mut u32,
    node_count: &mut u32,
) -> (u64, u32) {
    let mut page = Vec::new();
    // Breadth first, which the spec recommends and a reader scanning a page
    // for the coarse levels benefits from.
    let mut queue = std::collections::VecDeque::from([(key, 0u32)]);

    while let Some((node, depth)) = queue.pop_front() {
        if tree.splits(node, depth, TEMPORAL_PAGE_LEVELS, TEMPORAL_MIN_PAGE_NODES) {
            let (time_min, time_max) = ranges[&node];
            let (offset, size) =
                emit_temporal_page(node, tree, ranges, base, buffer, pages, node_count);
            write_entry(
                &mut page,
                &TemporalEntry::Page {
                    key: node,
                    offset,
                    size,
                    time_min,
                    time_max,
                },
            );
            continue;
        }
        // Only nodes with points: an empty node has no times, and the spec
        // forbids an entry with none (a zero count means a page pointer).
        if let Some(node_ref) = tree.index.get(&node).filter(|n| !n.samples.is_empty()) {
            write_entry(
                &mut page,
                &TemporalEntry::Node {
                    key: node,
                    samples: node_ref.samples.clone(),
                },
            );
            *node_count += 1;
        }
        for child in tree.children.get(&node).into_iter().flatten() {
            queue.push_back((*child, depth + 1));
        }
    }

    let offset = base + buffer.len() as u64;
    buffer.extend_from_slice(&page);
    *pages += 1;
    (offset, page.len() as u32)
}

/// One 32-byte hierarchy entry. `count` of -1 marks a page reference.
fn entry(key: OctreeKey, offset: u64, size: u64, count: i64) -> [u8; COPC_ENTRY_SIZE] {
    let mut e = [0u8; COPC_ENTRY_SIZE];
    write_i32(&mut e, 0, key.level as i32);
    write_i32(&mut e, 4, key.x as i32);
    write_i32(&mut e, 8, key.y as i32);
    write_i32(&mut e, 12, key.z as i32);
    write_u64(&mut e, 16, offset);
    write_i32(&mut e, 24, size as i32);
    write_i32(&mut e, 28, count as i32);
    e
}

impl<W: Write + Seek + Send + Sync + 'static> NodeSink for CopcWriter<W> {
    fn node(&mut self, node: BuiltNode) -> Result<()> {
        self.write_node(&node)
    }
}
