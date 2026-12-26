//! The converter, end to end, against files this repo did not write.
//!
//! The property that matters is conservation: every point that goes in comes
//! out, once, with its fields intact and its position within one quantum of
//! where it was. Everything else the converter does — the tree, the pages, the
//! compression — is machinery in service of that, and a test that only checked
//! the point *count* would pass on a converter that wrote the same point
//! 342,000 times.

use std::path::{Path, PathBuf};

use std::io::Cursor;
use voxelkloud_io::convert::{convert, ConvertOptions, OutputFormat};
use voxelkloud_io::format::{open_path, Cloud};
use voxelkloud_io::read::las_points::LasPointSource;
use voxelkloud_io::read::PointSource;
use voxelkloud_io::record::{at, dequantize, position, RecordLayout};

use voxelkloud_io::bounds::Bounds;
use voxelkloud_io::build::{build_subtree, indexing_cube, BuildOptions, BuiltNode, NodeSink};
use voxelkloud_io::las::point_format::{
    las_base_size, las_format_has_color, las_format_has_gps_time,
};
use voxelkloud_io::las::LasHeader;
use voxelkloud_io::octree::OctreeKey;
use voxelkloud_io::record::{output_format, RecordConverter};
use voxelkloud_io::write::copc::CopcWriter;
use voxelkloud_io::write::WriteOptions;

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("the crate sits two levels under the repo root")
}

fn dataset(relative: &str) -> Option<PathBuf> {
    let path = repo().join(relative);
    path.exists().then_some(path)
}

macro_rules! need {
    ($relative:expr) => {
        match dataset($relative) {
            Some(path) => path,
            None => {
                eprintln!("skipping: {} is not present", $relative);
                return;
            }
        }
    };
}

/// A scratch directory that cleans up after itself.
///
/// Named after the process as well as the test: two runs of this suite at once
/// — `cargo test` in one terminal while another is building, which is exactly
/// how this was found — would otherwise share a directory and delete each
/// other's output half way through.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("voxelkloud-convert-{name}-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).expect("scratch");
        Self(dir)
    }

    fn join(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).ok();
    }
}

/// One point, reduced to what survives a conversion.
#[derive(PartialEq, PartialOrd, Debug, Clone, Copy)]
struct Point {
    x: f64,
    y: f64,
    z: f64,
    intensity: u16,
    classification: u8,
    rgb: [u16; 3],
}

/// Read every point of a LAS, LAZ or COPC file, in absolute coordinates.
fn read_points(path: &Path) -> Vec<Point> {
    let layout = RecordLayout::new(7, 0, Vec::new(), Vec::new()).expect("format 7");
    let stride = layout.stride();
    // Quantized at a millimetre against a zero origin, so both sides of a
    // comparison land on the same grid whatever the files themselves used.
    let scale = [0.001; 3];
    let offset = [0.0; 3];
    let mut source = LasPointSource::open(path, layout, scale, offset).expect("opens");

    let mut out = Vec::new();
    let mut buffer = Vec::new();
    loop {
        buffer.clear();
        let got = source.next_batch(1 << 18, &mut buffer).expect("reads");
        if got == 0 {
            break;
        }
        for record in buffer.chunks_exact(stride) {
            let p = position(record);
            out.push(Point {
                x: dequantize(p[0], scale[0], offset[0]),
                y: dequantize(p[1], scale[1], offset[1]),
                z: dequantize(p[2], scale[2], offset[2]),
                intensity: u16::from_le_bytes(
                    record[at::INTENSITY..at::INTENSITY + 2].try_into().unwrap(),
                ),
                classification: record[at::CLASSIFICATION],
                rgb: [
                    u16::from_le_bytes(record[at::RGB..at::RGB + 2].try_into().unwrap()),
                    u16::from_le_bytes(record[at::RGB + 2..at::RGB + 4].try_into().unwrap()),
                    u16::from_le_bytes(record[at::RGB + 4..at::RGB + 6].try_into().unwrap()),
                ],
            });
        }
    }
    out
}

fn sorted(mut points: Vec<Point>) -> Vec<Point> {
    points.sort_by(|a, b| {
        (a.x, a.y, a.z, a.intensity)
            .partial_cmp(&(b.x, b.y, b.z, b.intensity))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    points
}

#[test]
fn a_converted_cloud_holds_exactly_the_points_that_went_in() {
    // PotreeConverter wrote this node; it is LAS 1.2, point format 2, with
    // colour and no GPS time — so the conversion also exercises the legacy
    // field mapping into a 1.4 record.
    let input = need!("demo/potree/pointclouds/lion_takanawa_las/data/r.las");
    let scratch = Scratch::new("roundtrip");
    let output = scratch.join("out.copc.laz");

    let options = ConvertOptions::new(vec![input.clone()], output.clone(), OutputFormat::Copc);
    let report = convert(&options, &mut |_, _| {}).expect("converts");

    let before = sorted(read_points(&input));
    let after = sorted(read_points(&output));

    assert_eq!(report.write.points as usize, before.len());
    assert_eq!(after.len(), before.len(), "the cloud changed size");

    // Every field, point for point. The positions are compared on the
    // millimetre grid both sides were quantized onto: the converter rounds to
    // its own quantum, so equality here is equality within half of one.
    for (i, (a, b)) in before.iter().zip(after.iter()).enumerate() {
        let close = (a.x - b.x).abs() <= 0.0011
            && (a.y - b.y).abs() <= 0.0011
            && (a.z - b.z).abs() <= 0.0011;
        assert!(close, "point {i}: {a:?} became {b:?}");
        assert_eq!(a.intensity, b.intensity, "point {i} intensity");
        assert_eq!(
            a.classification, b.classification,
            "point {i} classification"
        );
        assert_eq!(a.rgb, b.rgb, "point {i} colour");
    }
}

#[test]
fn the_index_accounts_for_every_point_in_all_three_formats() {
    let input = need!("demo/potree/pointclouds/lion_takanawa.copc.laz");
    let scratch = Scratch::new("formats");

    for (format, name) in [
        (OutputFormat::Copc, "out.copc.laz"),
        (
            OutputFormat::PotreeV2(voxelkloud_io::write::potree::PotreeEncoding::Default),
            "potree",
        ),
        (
            OutputFormat::PotreeV2(voxelkloud_io::write::potree::PotreeEncoding::Brotli),
            "potree-brotli",
        ),
        (
            OutputFormat::Ept(voxelkloud_io::write::ept::EptEncoding::Binary),
            "ept",
        ),
    ] {
        let output = scratch.join(name);
        let options = ConvertOptions::new(vec![input.clone()], output.clone(), format);
        let report = convert(&options, &mut |_, _| {}).expect("converts");
        assert_eq!(report.write.points, 341_989, "{name}: point count");

        // Read it back with the driver for its own format — the same code path
        // the browser uses — and make the hierarchy account for every point.
        let cloud = open_path(&output).expect("the output opens");
        assert_eq!(cloud.info().point_count, 341_989, "{name}: manifest count");
        let stats = cloud.hierarchy().expect("the hierarchy walks");
        assert_eq!(
            stats.total_points(),
            341_989,
            "{name}: the hierarchy lost or duplicated points"
        );
        assert_eq!(stats.nodes, report.write.nodes, "{name}: node count");
        assert!(stats.warnings.is_empty(), "{name}: {:?}", stats.warnings);
    }
}

#[test]
fn the_tree_is_shaped_for_streaming_rather_than_for_the_grid() {
    // The leaf rule, measured. Without it the recursion runs until every cell
    // of every grid holds one point: for this cloud that was 832 nodes of 3 KB,
    // which is 832 requests to open a 2.5 MB file.
    let input = need!("demo/potree/pointclouds/lion_takanawa.copc.laz");
    let scratch = Scratch::new("shape");
    let output = scratch.join("out.copc.laz");

    let options = ConvertOptions::new(vec![input], output.clone(), OutputFormat::Copc);
    let report = convert(&options, &mut |_, _| {}).expect("converts");

    assert!(
        report.write.nodes < 64,
        "342k points became {} nodes; the leaf rule is not doing its job",
        report.write.nodes
    );
    let cloud = open_path(&output).expect("opens");
    let stats = cloud.hierarchy().expect("walks");
    // One read of the hierarchy. A page per subtree would be correct and slow.
    assert_eq!(stats.hierarchy_requests, 1);

    let Cloud::Copc(copc) = &cloud else {
        panic!("expected COPC");
    };
    // The spacing the file states has to be the one the tree was built with,
    // or the renderer schedules against a number nothing produced.
    let expected = copc.info.bounds.longest_edge() / f64::from(options.span);
    assert!(
        (copc.copc.spacing - expected).abs() < 1e-9,
        "stated spacing {} against {expected}",
        copc.copc.spacing
    );
}

#[test]
fn several_inputs_become_one_cloud() {
    // The case the repo's own `fetch-large.sh` exists to work around: a survey
    // ships as tiles and a viewer wants a cloud.
    let dir = need!("demo/potree/pointclouds/lion_takanawa_las/data");
    let mut inputs: Vec<PathBuf> = std::fs::read_dir(&dir)
        .expect("reads")
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().map(|e| e == "las").unwrap_or(false))
        .collect();
    inputs.sort();
    inputs.truncate(8);
    assert!(inputs.len() > 1, "need several files to merge");

    let expected: u64 = inputs
        .iter()
        .map(|p| open_path(p).expect("opens").info().point_count)
        .sum();

    let scratch = Scratch::new("merge");
    let output = scratch.join("merged.copc.laz");
    let options = ConvertOptions::new(inputs, output.clone(), OutputFormat::Copc);
    let report = convert(&options, &mut |_, _| {}).expect("converts");

    assert_eq!(report.write.points, expected);
    let cloud = open_path(&output).expect("opens");
    assert_eq!(cloud.hierarchy().expect("walks").total_points(), expected);
}

#[test]
fn a_spilled_build_writes_a_hierarchy_that_reaches_every_point() {
    // The points were never the problem. A COPC's chunks can all be present,
    // correct and readable while its HIERARCHY describes a fraction of them —
    // and then a viewer shows that fraction and nothing looks broken enough to
    // investigate. On a 241M-point cloud this wrote 181 entries out of 18,545
    // and reached 0.98% of the points.
    //
    // Two things had to be wrong at once, which is why the existing spill test
    // did not catch it. The page tree was rooted at the FIRST node written,
    // true in core where a parent precedes its children and false out of core,
    // where each cell's subtree is built before the levels above it. And a
    // sampled coarse pass can miss a cell that turns out to hold points, so
    // the chain down to that cell's subtree has a hole in it.
    //
    // `--leaf 500 --span 16` is what makes the tree deeper than the level the
    // spill cuts at. With the defaults, 342k points build a depth-2 tree that
    // fits entirely in the coarse pass and the bug cannot appear.
    let input = need!("demo/potree/pointclouds/lion_takanawa.copc.laz");
    let expected = open_path(&input).expect("opens").info().point_count;
    let scratch = Scratch::new("spill-hierarchy");

    let output = scratch.join("deep.copc.laz");
    let mut options = ConvertOptions::new(vec![input.clone()], output.clone(), OutputFormat::Copc);
    options.leaf_points = 500;
    options.span = 16;
    options.memory_budget = 1 << 20;
    options.scratch = Some(scratch.join("spill"));
    let report = convert(&options, &mut |_, _| {}).expect("converts");
    assert!(report.spilled, "the budget should have forced a spill");
    assert!(
        report.write.depth > 2,
        "the tree has to outgrow the coarse pass"
    );

    let stats = open_path(&output)
        .expect("opens")
        .hierarchy()
        .expect("walks");
    assert_eq!(
        stats.total_points(),
        expected,
        "the hierarchy reaches {} of {expected} points",
        stats.total_points(),
    );
    // Every node the writer recorded is reachable from the root, plus however
    // many empty entries it had to invent to bridge the gaps.
    assert!(stats.nodes >= report.write.nodes);
    assert_eq!(stats.nodes_by_level[0], 1, "there must be a root node");
}

#[test]
fn spilling_to_disk_gives_the_same_cloud_as_holding_it_in_memory() {
    // The out-of-core path is a different algorithm — distribute, build each
    // cell, then fill in the levels above from the survivors — and the only
    // way to know it agrees with the simple one is to run both.
    let input = need!("demo/potree/pointclouds/lion_takanawa.copc.laz");
    let scratch = Scratch::new("spill");

    let in_memory = scratch.join("memory.copc.laz");
    let mut options =
        ConvertOptions::new(vec![input.clone()], in_memory.clone(), OutputFormat::Copc);
    let a = convert(&options, &mut |_, _| {}).expect("converts");
    assert!(!a.spilled);

    let on_disk = scratch.join("disk.copc.laz");
    options.output = on_disk.clone();
    // Small enough to force several cells out of a 342k-point cloud.
    options.memory_budget = 1 << 20;
    options.scratch = Some(scratch.join("spill"));
    let b = convert(&options, &mut |_, _| {}).expect("converts");
    assert!(b.spilled, "the budget should have forced a spill");

    assert_eq!(
        a.write.points, b.write.points,
        "the spilled build lost points"
    );

    let mut before = sorted(read_points(&in_memory));
    let mut after = sorted(read_points(&on_disk));
    assert_eq!(before.len(), after.len());
    // The two builds may put a point at a different LEVEL — the sampling sees
    // the points in a different order — but the set of points is the same one.
    before.dedup_by(|a, b| a == b);
    after.dedup_by(|a, b| a == b);
    assert_eq!(
        before.len(),
        after.len(),
        "the two builds hold different points"
    );
    for (a, b) in before.iter().zip(after.iter()) {
        assert_eq!(a, b);
    }
}

/// A minimal LAS file with a projection declared the older way.
///
/// Written by hand rather than taken from `demo/data` because the point is the
/// GeoTIFF key directory, and the files in this repo that carry one are 134 MB
/// each. Three points is enough: what is being tested is what happens to the
/// VLRs, not to the points.
fn write_las_with_geotiff(path: &Path, epsg: u16) {
    use voxelkloud_io::write::las_write::{write_vlr, OutHeader, OutVlr, HEADER_SIZE};

    // Four `u16` of directory header — version, revision, minor, key count —
    // then one four-`u16` key: ProjectedCSType, held inline, one value.
    let mut keys: Vec<u8> = Vec::new();
    for value in [1u16, 1, 0, 1, 3072, 0, 1, epsg] {
        keys.extend_from_slice(&value.to_le_bytes());
    }
    let vlr = OutVlr::new("LASF_Projection", 34735, "GeoTIFF key directory", keys);
    let point_size = 20u16; // point format 0

    let header = OutHeader {
        point_format: 0,
        point_size,
        compressed: false,
        point_count: 3,
        scale: [0.01; 3],
        offset: [0.0; 3],
        min: [0.0, 0.0, 0.0],
        max: [2.0, 2.0, 2.0],
        offset_to_point_data: (HEADER_SIZE + vlr.size()) as u32,
        vlr_count: 1,
        evlr_offset: 0,
        evlr_count: 0,
        generator: "test".to_string(),
        wkt: false,
        gps_adjusted: false,
        creation: (1, 2026),
        points_by_return: [0; 15],
    };

    let mut bytes = header.to_bytes();
    write_vlr(&mut bytes, &vlr).expect("in-memory write");
    for i in 0..3i32 {
        let mut record = vec![0u8; point_size as usize];
        for (axis, value) in [i * 100, i * 100, i * 100].iter().enumerate() {
            record[axis * 4..axis * 4 + 4].copy_from_slice(&value.to_le_bytes());
        }
        bytes.extend_from_slice(&record);
    }
    std::fs::write(path, bytes).expect("writes");
}

#[test]
fn a_projection_declared_in_geotiff_keys_survives_the_conversion() {
    // The failure this catches is the one this project criticises other
    // converters for: a cloud that went in with a resolvable CRS and came out
    // declaring nothing a machine can read. The records cannot be re-derived —
    // turning a code into WKT needs the EPSG table — so they have to be copied.
    let scratch = Scratch::new("crs");
    let input = scratch.join("in.las");
    write_las_with_geotiff(&input, 26912);

    let before = open_path(&input).expect("opens");
    assert_eq!(
        before.info().crs.as_ref().and_then(|c| c.epsg),
        Some(26912),
        "the hand-written input declares the CRS"
    );

    let output = scratch.join("out.copc.laz");
    let options = ConvertOptions::new(vec![input], output.clone(), OutputFormat::Copc);
    convert(&options, &mut |_, _| {}).expect("converts");

    let after = open_path(&output).expect("the output opens");
    assert_eq!(
        after.info().crs.as_ref().and_then(|c| c.epsg),
        Some(26912),
        "the converted cloud kept its projection"
    );
    assert_eq!(after.info().point_count, 3);
}

/// The COPC writer, into memory rather than into a file.
///
/// The path a browser takes: there is no filesystem in a tab, so the writer is
/// generic over its sink and the wasm build hands it a `Cursor<Vec<u8>>`. This
/// is that path, run natively — where a panic has a backtrace and a wasm trap
/// does not.
#[test]
fn a_copc_can_be_written_into_memory() {
    let path = need!("demo/potree/pointclouds/lion_takanawa_las/data/r.las");
    let bytes = std::fs::read(&path).expect("reads");
    let header = LasHeader::read(&bytes).expect("ok");
    let stride = header.point_size as usize;
    let start = header.offset_to_point_data as usize;
    let records = bytes[start..start + header.point_count as usize * stride].to_vec();

    let extent = Bounds {
        min: header.min,
        max: header.max,
    };
    let cube = indexing_cube(&extent);
    let options = BuildOptions::new(cube, header.scale, header.offset);

    struct Collect(Vec<BuiltNode>);
    impl NodeSink for Collect {
        fn node(&mut self, node: BuiltNode) -> voxelkloud_io::error::Result<()> {
            self.0.push(node);
            Ok(())
        }
    }
    let mut sink = Collect(Vec::new());
    build_subtree(records, OctreeKey::ROOT, stride, &options, &mut sink).expect("ok");

    let base = las_base_size(header.point_format).expect("ok");
    let extra = stride - base;
    let out_format = output_format(las_format_has_color(header.point_format), false);
    let layout = RecordLayout::new(out_format, extra, Vec::new(), Vec::new()).expect("ok");
    let converter = RecordConverter::from_parts(
        header.point_format,
        stride,
        header.scale,
        header.offset,
        layout.clone(),
        header.scale,
        header.offset,
    )
    .expect("ok");

    let write_options = WriteOptions {
        layout,
        cube,
        extent,
        scale: header.scale,
        offset: header.offset,
        spacing: cube.longest_edge() / 128.0,
        span: 128,
        has_gps_time: las_format_has_gps_time(header.point_format),
        gps_adjusted: header.gps_adjusted,
        legacy_fields: header.point_format <= 5,
        crs: None,
        projection_vlrs: Vec::new(),
        generator: "test".into(),
        creation: (1, 2026),
    };
    let mut writer =
        CopcWriter::new(Cursor::new(Vec::new()), write_options, "memory".into()).expect("ok");
    let mut converted = Vec::new();
    for node in sink.0 {
        converted.clear();
        converter.convert_many(&node.records, &mut converted);
        writer
            .write_node(&BuiltNode {
                key: node.key,
                records: std::mem::take(&mut converted),
            })
            .expect("ok");
        converted = Vec::new();
    }
    let (report, sink) = writer.finish().expect("ok");
    let out = sink.into_inner();
    assert_eq!(&out[0..4], b"LASF");
    assert_eq!(report.points, header.point_count);
    assert_eq!(report.bytes, out.len() as u64);
    assert!(out.len() > 1000, "a file with 5,202 points is not 1 KB");
}

/// Reconstruct every point a 3D Tiles output holds, in absolute coordinates.
///
/// Reads the GLBs directly rather than through the TypeScript driver, so the
/// writer is checked against the SPEC and not against its own reader. Applies
/// the two conventions the writer states: Y-up to Z-up, then the tile
/// transform.
fn read_tileset_points(dir: &Path) -> Vec<(i64, i64, i64)> {
    fn walk(dir: &Path, tile: &serde_json::Value, out: &mut Vec<(i64, i64, i64)>) {
        let m = tile
            .get("transform")
            .and_then(|t| t.as_array())
            .expect("every tile this writer emits carries a transform");
        let c = [
            m[12].as_f64().unwrap(),
            m[13].as_f64().unwrap(),
            m[14].as_f64().unwrap(),
        ];
        if let Some(uri) = tile
            .get("content")
            .and_then(|c| c.get("uri"))
            .and_then(|u| u.as_str())
        {
            let bytes = std::fs::read(dir.join(uri)).expect("the content file exists");
            let json_len = u32::from_le_bytes(bytes[12..16].try_into().unwrap()) as usize;
            let json: serde_json::Value =
                serde_json::from_slice(&bytes[20..20 + json_len]).expect("the JSON chunk");
            let binary = &bytes[20 + json_len + 8..];
            let accessor = &json["accessors"][0];
            let view = &json["bufferViews"][accessor["bufferView"].as_u64().unwrap() as usize];
            let offset = view["byteOffset"].as_u64().unwrap_or(0) as usize;
            let count = accessor["count"].as_u64().unwrap() as usize;
            for i in 0..count {
                let at = offset + i * 12;
                let gx = f32::from_le_bytes(binary[at..at + 4].try_into().unwrap()) as f64;
                let gy = f32::from_le_bytes(binary[at + 4..at + 8].try_into().unwrap()) as f64;
                let gz = f32::from_le_bytes(binary[at + 8..at + 12].try_into().unwrap()) as f64;
                // Y-up to Z-up: (x, y, z)_gltf is (x, -z, y) in the tile frame.
                out.push((
                    ((gx + c[0]) / 0.01).round() as i64,
                    ((-gz + c[1]) / 0.01).round() as i64,
                    ((gy + c[2]) / 0.01).round() as i64,
                ));
            }
        }
        for child in tile
            .get("children")
            .and_then(|c| c.as_array())
            .unwrap_or(&Vec::new())
        {
            walk(dir, child, out);
        }
    }

    let doc: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.join("tileset.json")).expect("tileset.json"))
            .expect("valid JSON");
    let mut out = Vec::new();
    walk(dir, &doc["root"], &mut out);
    out
}

#[test]
fn writes_3d_tiles_that_round_trip_to_the_source_points() {
    // THE round trip: convert, then read the written GLBs back through the
    // spec's own arithmetic and land on the source cloud exactly.
    //
    // Counting records would not be enough — a writer that emitted the right
    // NUMBER of wrong points passes that. What is compared is the SET of
    // quantised positions, at the file's own 0.01 m quantum.
    let input = need!("demo/data/_tiles/lion.las");
    let scratch = Scratch::new("3dtiles");
    let out = scratch.join("tileset");

    let options = ConvertOptions::new(vec![input.clone()], out.clone(), OutputFormat::Tiles3D);
    let report = convert(&options, &mut |_, _| {}).expect("convert to 3D Tiles");
    assert_eq!(report.write.points, 341_989);
    assert!(report.write.nodes > 1, "the cloud was actually subdivided");

    let source: std::collections::HashSet<(i64, i64, i64)> = read_points(&input)
        .into_iter()
        .map(|p| {
            (
                (p.x / 0.01).round() as i64,
                (p.y / 0.01).round() as i64,
                (p.z / 0.01).round() as i64,
            )
        })
        .collect();

    let written = read_tileset_points(&out);
    assert_eq!(written.len(), 341_989, "every point was written once");
    let distinct: std::collections::HashSet<_> = written.iter().copied().collect();
    // The source has 341,989 records at 275,855 distinct positions: a scan
    // quantised to 0.01 m has coincident points, and that is normal.
    assert_eq!(distinct.len(), source.len());
    let strays = written.iter().filter(|p| !source.contains(p)).count();
    assert_eq!(strays, 0, "no point moved");
}

#[test]
fn the_tileset_it_writes_reads_back_as_a_tileset() {
    let input = need!("demo/data/_tiles/lion.las");
    let scratch = Scratch::new("3dtiles-reopen");
    let out = scratch.join("tileset");
    let options = ConvertOptions::new(vec![input], out.clone(), OutputFormat::Tiles3D);
    convert(&options, &mut |_, _| {}).expect("convert");

    let cloud = open_path(&out).expect("reopen what we wrote");
    let Cloud::Tileset(t) = &cloud else {
        panic!("not read back as a tileset")
    };
    assert_eq!(t.version, "1.1");
    assert_eq!(t.content_kinds, vec!["gltf".to_string()]);
    let stats = cloud.hierarchy().expect("walk it");
    assert!(stats.nodes > 1);
    // Every leaf carries geometric error 0, which is what the format means by
    // "nothing finer exists" — and what DEC-T2's shift exists to survive.
    let doc: serde_json::Value =
        serde_json::from_slice(&std::fs::read(out.join("tileset.json")).unwrap()).unwrap();
    assert_eq!(doc["asset"]["version"], "1.1");
    assert_eq!(doc["root"]["refine"], "ADD");
}

/// A cloud with GPS time gets a temporal index, and the index tells the truth.
///
/// Two passes over the same ground, the second covering only its eastern half,
/// written interleaved so no node arrives in time order: the writer has to
/// sort every node, and every entry's first and last sample have to be that
/// node's real minimum and maximum. Read back by walking the pages from the
/// header — the way a viewer does, not the way the writer built them.
#[test]
fn a_cloud_with_time_gets_a_temporal_index_that_tells_the_truth() {
    use voxelkloud_io::las::copc::{parse_page, CopcInfo, Entry, COPC_USER_ID};
    use voxelkloud_io::las::copc_temporal::{
        parse_temporal_page, TemporalEntry, TemporalHeader, TEMPORAL_RECORD_ID, TEMPORAL_USER_ID,
    };
    use voxelkloud_io::las::read_evlrs;
    use voxelkloud_io::write::las_write::{OutHeader, HEADER_SIZE};

    let scratch = Scratch::new("temporal");
    let input = scratch.join("passes.las");
    let point_size = 28u16; // format 1: format 0 plus a GPS time at byte 20
    let n = 300_000u32;
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let mut body = Vec::with_capacity(n as usize * point_size as usize);
    for i in 0..n {
        // Odd points are pass two, and only east of x = 500 m.
        let second = i % 2 == 1;
        let x = if second {
            50_000 + next() % 50_000
        } else {
            next() % 100_000
        } as i32;
        let y = (next() % 100_000) as i32;
        let z = (next() % 2_000) as i32;
        let t = if second { 5_000.0 } else { 1_000.0 } + f64::from(i) * 1e-5;
        let mut record = vec![0u8; point_size as usize];
        for (axis, v) in [x, y, z].iter().enumerate() {
            record[axis * 4..axis * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
        record[20..28].copy_from_slice(&t.to_le_bytes());
        body.extend_from_slice(&record);
    }
    // Shuffled, so no node sees its points in time order.
    let header = OutHeader {
        point_format: 1,
        point_size,
        compressed: false,
        point_count: u64::from(n),
        scale: [0.01; 3],
        offset: [0.0; 3],
        min: [0.0, 0.0, 0.0],
        max: [1000.0, 1000.0, 20.0],
        offset_to_point_data: HEADER_SIZE as u32,
        vlr_count: 0,
        evlr_offset: 0,
        evlr_count: 0,
        generator: "test".to_string(),
        wkt: false,
        gps_adjusted: false,
        creation: (1, 2026),
        points_by_return: [0; 15],
    };
    let mut bytes = header.to_bytes();
    let stride = point_size as usize;
    let mut records: Vec<&[u8]> = body.chunks_exact(stride).collect();
    for i in (1..records.len()).rev() {
        records.swap(i, (next() % (i as u64 + 1)) as usize);
    }
    for r in records {
        bytes.extend_from_slice(r);
    }
    std::fs::write(&input, bytes).expect("writes");

    let output = scratch.join("passes.copc.laz");
    convert(
        &ConvertOptions::new(vec![input], output.clone(), OutputFormat::Copc),
        &mut |_, _| {},
    )
    .expect("converts");

    let file = std::fs::read(&output).expect("reads");
    let las = LasHeader::read(&file).expect("a LAS header");
    assert_eq!(las.evlr_count, 2, "hierarchy, then the temporal index");
    let (evlrs, complete) = read_evlrs(&file[las.evlr_offset as usize..], las.evlr_count);
    assert!(complete);
    assert!(evlrs[0].is(COPC_USER_ID, 1000), "the hierarchy stays first");
    let temporal = evlrs
        .iter()
        .find(|v| v.is(TEMPORAL_USER_ID, TEMPORAL_RECORD_ID))
        .expect("a temporal index");
    let th = TemporalHeader::parse(&temporal.data).expect("version 1");

    // The hierarchy: every node with points, in file order.
    let info = CopcInfo::parse(&las.vlrs[0].data).expect("copc info");
    let mut nodes = Vec::new();
    let mut pages = vec![(info.root_hierarchy_offset, info.root_hierarchy_size)];
    while let Some((at, size)) = pages.pop() {
        let page = &file[at as usize..(at + size) as usize];
        for e in parse_page(page, "test").expect("a page") {
            match e {
                Entry::Page {
                    offset, byte_size, ..
                } => pages.push((offset, byte_size)),
                Entry::Node {
                    key,
                    offset,
                    point_count,
                    ..
                } if point_count > 0 => nodes.push((offset, key, point_count as usize)),
                Entry::Node { .. } => {}
            }
        }
    }
    nodes.sort();

    // Every point, in file order, which is node order: each node's times.
    let times: Vec<f64> = {
        let layout = RecordLayout::new(7, 0, Vec::new(), Vec::new()).expect("format 7");
        let stride = layout.stride();
        let mut source = LasPointSource::open(&output, layout, [0.01; 3], [0.0; 3]).expect("opens");
        let mut out = Vec::new();
        let mut buffer = Vec::new();
        while source.next_batch(1 << 18, &mut buffer).expect("reads") > 0 {
            for r in buffer.chunks_exact(stride) {
                out.push(f64::from_le_bytes(
                    r[at::GPS_TIME..at::GPS_TIME + 8].try_into().unwrap(),
                ));
            }
            buffer.clear();
        }
        out
    };
    assert_eq!(times.len(), n as usize);
    let mut truth = std::collections::HashMap::new();
    let mut cursor = 0;
    for (_, key, count) in &nodes {
        let node = &times[cursor..cursor + count];
        assert!(
            node.windows(2).all(|w| w[0] <= w[1]),
            "node {} is not in time order",
            key.ept_name()
        );
        truth.insert(*key, (node[0], node[count - 1]));
        cursor += count;
    }

    // Walk the temporal pages from the header.
    let mut seen = std::collections::HashSet::new();
    let mut walk = vec![(
        th.root_page_offset,
        th.root_page_size,
        f64::NEG_INFINITY,
        f64::INFINITY,
    )];
    let mut page_count = 0;
    while let Some((at, size, lo, hi)) = walk.pop() {
        page_count += 1;
        let at = at as usize;
        for e in parse_temporal_page(&file[at..at + size as usize]).expect("a temporal page") {
            match e {
                TemporalEntry::Node { key, samples } => {
                    let (min, max) = truth[&key];
                    assert_eq!(samples[0], min, "{} starts at its minimum", key.ept_name());
                    assert_eq!(
                        *samples.last().unwrap(),
                        max,
                        "{} ends at its maximum",
                        key.ept_name()
                    );
                    assert!(samples.windows(2).all(|w| w[0] <= w[1]));
                    assert!(
                        min >= lo && max <= hi,
                        "{} escapes its page's range",
                        key.ept_name()
                    );
                    assert!(seen.insert(key), "{} appears twice", key.ept_name());
                }
                TemporalEntry::Page {
                    offset,
                    size,
                    time_min,
                    time_max,
                    ..
                } => walk.push((offset, size, time_min, time_max)),
            }
        }
    }
    assert_eq!(
        seen.len(),
        nodes.len(),
        "every node with points is indexed once"
    );
    assert_eq!(th.node_count as usize, nodes.len());
    assert_eq!(th.page_count, page_count);

    // And the point of it: the west half holds nothing from pass two.
    let west_only = truth.iter().filter(|(_, (_, max))| *max < 2_000.0).count();
    assert!(west_only > 0, "some nodes hold only the first pass");
}

/// One format, out of core, with a tree deep enough that a cell's subtree can
/// outlive the sampled levels above it. A test per format so they run at once.
fn spilled_format_reaches_every_point(name: &str) {
    let input = need!("demo/potree/pointclouds/lion_takanawa.copc.laz");
    let expected = open_path(&input).expect("opens").info().point_count;
    let scratch = Scratch::new(&format!("spill-{name}"));
    // A bare LAS-family file is recognised by its name.
    let output = scratch.join(if name == "copc" { "out.copc.laz" } else { name });
    let format = OutputFormat::parse(name).expect("a format");
    let mut options = ConvertOptions::new(vec![input], output.clone(), format);
    options.leaf_points = 500;
    options.span = 16;
    options.memory_budget = 1 << 20;
    let report = convert(&options, &mut |_, _| {}).expect("converts");
    assert!(report.spilled && report.write.points == expected);
    let stats = open_path(&output)
        .expect("opens")
        .hierarchy()
        .expect("walks");
    assert_eq!(stats.total_points(), expected, "{name}");
}

#[test]
fn a_spilled_copc_reaches_every_point() {
    spilled_format_reaches_every_point("copc");
}

#[test]
fn a_spilled_potree_reaches_every_point() {
    spilled_format_reaches_every_point("potree");
}

#[test]
fn a_spilled_potree_brotli_reaches_every_point() {
    spilled_format_reaches_every_point("potree-brotli");
}

#[test]
fn a_spilled_ept_reaches_every_point() {
    spilled_format_reaches_every_point("ept");
}

#[test]
fn a_spilled_ept_binary_reaches_every_point() {
    spilled_format_reaches_every_point("ept-binary");
}

/// Uncompressed LAS 1.4, point format 6: what most of these tests need to say
/// about a file is in its header.
fn write_las_14(path: &Path, points: &[[i32; 3]], evlr_wkt: Option<&str>) {
    use voxelkloud_io::write::las_write::{write_evlr, OutHeader, OutVlr, HEADER_SIZE};
    let mut min = [f64::INFINITY; 3];
    let mut max = [f64::NEG_INFINITY; 3];
    let mut records = Vec::new();
    for p in points {
        let mut record = [0u8; 30];
        for axis in 0..3 {
            record[axis * 4..axis * 4 + 4].copy_from_slice(&p[axis].to_le_bytes());
            min[axis] = min[axis].min(f64::from(p[axis]) * 0.01);
            max[axis] = max[axis].max(f64::from(p[axis]) * 0.01);
        }
        record[14] = 0x21; // return 1 of 2
        record[18..20].copy_from_slice(&1000i16.to_le_bytes()); // 6 degrees
        record[22..30].copy_from_slice(&3.0e8f64.to_le_bytes());
        records.extend_from_slice(&record);
    }
    let header = OutHeader {
        point_format: 6,
        point_size: 30,
        compressed: false,
        point_count: points.len() as u64,
        scale: [0.01; 3],
        offset: [0.0; 3],
        min,
        max,
        offset_to_point_data: HEADER_SIZE as u32,
        vlr_count: 0,
        evlr_offset: evlr_wkt.map_or(0, |_| (HEADER_SIZE + records.len()) as u64),
        evlr_count: evlr_wkt.is_some() as u32,
        generator: "test".to_string(),
        wkt: true,
        gps_adjusted: true,
        creation: (1, 2026),
        points_by_return: [0; 15],
    };
    let mut bytes = header.to_bytes();
    bytes.extend_from_slice(&records);
    if let Some(wkt) = evlr_wkt {
        let vlr = OutVlr::new("LASF_Projection", 2112, "", wkt.as_bytes().to_vec());
        write_evlr(&mut bytes, &vlr).expect("in-memory write");
    }
    std::fs::write(path, bytes).expect("writes");
}

const LINE: [[i32; 3]; 3] = [[0, 0, 0], [100, 100, 100], [200, 200, 200]];

#[test]
fn a_spill_touches_nothing_else_in_the_scratch_directory() {
    let input = need!("demo/potree/pointclouds/lion_takanawa.copc.laz");
    let scratch = Scratch::new("scratch-owned");
    let mine = scratch.join("mine");
    std::fs::create_dir_all(&mine).expect("ok");
    std::fs::write(mine.join("thesis.txt"), "years of work").expect("ok");

    let mut options = ConvertOptions::new(
        vec![input],
        scratch.join("out.copc.laz"),
        OutputFormat::Copc,
    );
    options.memory_budget = 1 << 20;
    options.scratch = Some(mine.clone());
    assert!(convert(&options, &mut |_, _| {}).expect("converts").spilled);

    let left: Vec<_> = std::fs::read_dir(&mine).expect("still there").collect();
    assert_eq!(left.len(), 1, "only the file that was there before");
}

#[test]
fn a_failed_convert_keeps_the_previous_output_and_leaves_no_debris() {
    let scratch = Scratch::new("staged");
    let input = scratch.join("in.las");
    let output = scratch.join("out.copc.laz");
    write_las_14(&input, &LINE, None);
    let options = ConvertOptions::new(vec![input.clone()], output.clone(), OutputFormat::Copc);
    convert(&options, &mut |_, _| {}).expect("converts");
    let good = std::fs::read(&output).expect("ok");

    // A laszip flag with no laszip VLR: the header scans, the points do not.
    let mut bytes = std::fs::read(&input).expect("ok");
    bytes[104] |= 0x80;
    std::fs::write(&input, bytes).expect("ok");
    assert!(convert(&options, &mut |_, _| {}).is_err());
    assert_eq!(std::fs::read(&output).expect("ok"), good);
    assert_eq!(std::fs::read_dir(&scratch.0).expect("ok").count(), 2);
}

#[test]
fn an_output_never_replaces_its_input_or_a_directory_of_other_things() {
    let scratch = Scratch::new("refuse");
    let input = scratch.join("in.las");
    write_las_14(&input, &LINE, None);
    let before = std::fs::read(&input).expect("ok");
    let itself = ConvertOptions::new(vec![input.clone()], input.clone(), OutputFormat::Copc);
    assert!(convert(&itself, &mut |_, _| {}).is_err());
    assert_eq!(std::fs::read(&input).expect("ok"), before);

    let photos = scratch.join("photos");
    std::fs::create_dir_all(&photos).expect("ok");
    std::fs::write(photos.join("cat.jpg"), "meow").expect("ok");
    let ept = OutputFormat::parse("ept").expect("ok");
    let over = ConvertOptions::new(vec![input], photos.clone(), ept);
    assert!(convert(&over, &mut |_, _| {}).is_err());
    assert!(photos.join("cat.jpg").exists());
}

#[test]
fn the_header_facts_of_a_las_14_file_survive() {
    let scratch = Scratch::new("facts");
    let input = scratch.join("in.las");
    let output = scratch.join("out.copc.laz");
    let wkt = "PROJCS[\"NAD83 / UTM zone 12N\",AUTHORITY[\"EPSG\",\"26912\"]]";
    write_las_14(&input, &LINE, Some(wkt));
    let options = ConvertOptions::new(vec![input], output.clone(), OutputFormat::Copc);
    convert(&options, &mut |_, _| {}).expect("converts");

    let bytes = std::fs::read(&output).expect("ok");
    let header = LasHeader::read(&bytes).expect("reads");
    assert!(header.gps_adjusted, "the time base was lost");
    let projection = header
        .vlrs
        .iter()
        .find(|v| v.is("LASF_Projection", 2112))
        .expect("a projection");
    assert_eq!(projection.data, wkt.as_bytes(), "a WKT in an EVLR was lost");
    let by_return: Vec<u64> = bytes[255..375]
        .chunks_exact(8)
        .map(|c| u64::from_le_bytes(c.try_into().unwrap()))
        .collect();
    assert_eq!(by_return[0], 3);
    assert_eq!(by_return.iter().sum::<u64>(), 3);
}

#[test]
fn a_cloud_with_no_size_still_opens() {
    let scratch = Scratch::new("degenerate");
    let input = scratch.join("in.las");
    let output = scratch.join("out.copc.laz");
    write_las_14(&input, &[[500, 500, 500]], None);
    let options = ConvertOptions::new(vec![input], output.clone(), OutputFormat::Copc);
    convert(&options, &mut |_, _| {}).expect("converts");
    let cloud = open_path(&output).expect("opens");
    assert_eq!(cloud.hierarchy().expect("walks").total_points(), 1);
}

#[test]
fn ept_binary_states_the_scan_angle_in_degrees() {
    let scratch = Scratch::new("ept-angle");
    let input = scratch.join("in.las");
    let output = scratch.join("out");
    write_las_14(&input, &LINE, None);
    let format = OutputFormat::parse("ept-binary").expect("ok");
    let options = ConvertOptions::new(vec![input], output.clone(), format);
    convert(&options, &mut |_, _| {}).expect("converts");
    let node = std::fs::read(output.join("ept-data/0-0-0-0.bin")).expect("ok");
    let degrees = f32::from_le_bytes(node[17..21].try_into().unwrap());
    assert!((degrees - 6.0).abs() < 1e-4, "{degrees}");
}
