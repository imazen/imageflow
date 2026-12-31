//! Pre-refactor Pure safe-Rust graph & compositing parity suite.
//!
//! Covers all 5 layers from `graph_corpus`:
//! 1. Exhaustive `BitmapCompositing` & `DrawImageExact` state-transition matrix
//! 2. Imageflow Server `CommandString` (RIAPI ir4) pairwise matrix (watermarks, trim, pad, GIF)
//! 3. Multi-branch DAG topology, fan-out ownership, pyramids, diamonds, & invalid-graph errors
//! 4. 200 seeded deterministic random DAGs & `CommandString` pipelines
//! 5. Nonsensical, self-cancelling, no-op-collapsing, dead-branch, multi-pass `InvalidateGraph`,
//!    6-way `MutProtect`, and invalid-topology/cycle stress tests
//!
//! Also verifies `CaptureBitmapKey` raw in-memory pixels match lossless PNG output 0-LSB,
//! verifies 0-LSB algebraic equivalence between complex/nonsensical graphs and their canonical
//! simplified equivalents, and locks canonical per-frame XXH3-128 pixel hashes in
//! `graph_parity.snapshots` (set `UPDATE_GRAPH_SNAPSHOTS=1` to intentionally regenerate snapshots).

#![cfg(feature = "zen-codecs")]

use crate::common::test_init;
use crate::graph_corpus::{
    build_all_cases, build_equivalence_pairs, canonical_frame_hash, compare_frames,
    decode_any_frames, CaseCategory, DecodedFrame, Fixtures, GraphCase,
};
use imageflow_core::Context;
use imageflow_types::{Edge, EdgeKind, Execute001, Framewise, Node};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

const SNAPSHOT_REL_PATH: &str = "tests/integration/graph_parity.snapshots";

fn snapshot_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(SNAPSHOT_REL_PATH)
}

type ExecResult = Result<Vec<(i32, Vec<u8>)>, (i64, String)>;

fn run_case_via_core_json(case: &GraphCase) -> ExecResult {
    let fixtures = Fixtures::global();
    let mut ctx = Context::create().expect("Context::create");
    for &(io_id, fix) in &case.inputs {
        ctx.add_copied_input_buffer(io_id, fixtures.bytes(fix)).expect("add_copied_input_buffer");
    }
    for &out_id in &case.output_ids {
        ctx.add_output_buffer(out_id).expect("add_output_buffer");
    }
    let json = case.execute_request_json();
    let (resp, res) = ctx.message("v1/execute", &json);
    if res.is_err() || resp.status_code != 200 {
        return Err((resp.status_code, String::from_utf8_lossy(&resp.response_json).into_owned()));
    }
    let mut outputs = Vec::with_capacity(case.output_ids.len());
    for &out_id in &case.output_ids {
        let bytes = ctx
            .take_output_buffer(out_id)
            .map_err(|e| (500, format!("take_output_buffer({out_id}): {e}")))?;
        outputs.push((out_id, bytes));
    }
    Ok(outputs)
}

/// Extract raw RGBA8 pixels from a `CaptureBitmapKey` (normalizing unused alpha on Bgr32 to 0xFF).
fn capture_bitmap_rgba(ctx: &Context, capture_id: i32) -> DecodedFrame {
    let key = ctx.get_captured_bitmap_key(capture_id).expect("missing captured bitmap key");
    let bitmaps = ctx.borrow_bitmaps().expect("borrow_bitmaps");
    let mut bm = bitmaps.try_borrow_mut(key).expect("try_borrow_mut");
    let alpha_meaningful = bm.info().alpha_meaningful();
    let win = bm.get_window_u8().expect("get_window_u8");
    let w = win.w();
    let h = win.h();
    assert_eq!(win.t_per_pixel(), 4, "expected 4bpp RGBA/RGBX bitmap");
    let mut rgba = Vec::with_capacity((w as usize) * (h as usize) * 4);
    for y in 0..h as usize {
        let row = win.row(y).expect("row");
        if alpha_meaningful {
            rgba.extend_from_slice(&row[..(w as usize) * 4]);
        } else {
            for px in row[..(w as usize) * 4].as_chunks::<4>().0 {
                rgba.extend_from_slice(&[px[0], px[1], px[2], 255]);
            }
        }
    }
    DecodedFrame { w, h, rgba }
}

/// Attach a `CaptureBitmapKey` node right before the single `Encode` node (keeping `Encode` too!).
fn attach_capture_before_encode(framewise: &Framewise, capture_id: i32) -> Option<Framewise> {
    match framewise {
        Framewise::Steps(steps) => {
            if let Some(Node::Encode { .. }) = steps.last() {
                let mut new_steps = steps.clone();
                let insert_at = new_steps.len() - 1;
                new_steps.insert(insert_at, Node::CaptureBitmapKey { capture_id });
                Some(Framewise::Steps(new_steps))
            } else {
                None
            }
        }
        Framewise::Graph(g) => {
            let mut encode_ids: Vec<i32> = g
                .nodes
                .iter()
                .filter_map(|(k, n)| match n {
                    Node::Encode { .. } => k.parse::<i32>().ok(),
                    _ => None,
                })
                .collect();
            if encode_ids.len() != 1 {
                return None;
            }
            let enc_id = encode_ids.pop().unwrap();
            let max_id = g.nodes.keys().filter_map(|k| k.parse::<i32>().ok()).max().unwrap_or(0);
            let cap_id = max_id + 1;

            let mut new_graph = g.clone();
            new_graph.nodes.insert(cap_id.to_string(), Node::CaptureBitmapKey { capture_id });
            let mut replaced = false;
            for edge in &mut new_graph.edges {
                if edge.to == enc_id && edge.kind == EdgeKind::Input {
                    edge.to = cap_id;
                    replaced = true;
                }
            }
            if !replaced {
                return None;
            }
            new_graph.edges.push(Edge { from: cap_id, to: enc_id, kind: EdgeKind::Input });
            Some(Framewise::Graph(new_graph))
        }
    }
}

fn load_snapshots() -> BTreeMap<String, String> {
    let path = snapshot_path();
    let Ok(text) = std::fs::read_to_string(&path) else {
        return BTreeMap::new();
    };
    let mut map = BTreeMap::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((key, val)) = trimmed.split_once(' ') {
            map.insert(key.to_owned(), val.trim().to_owned());
        }
    }
    map
}

fn write_snapshots(entries: &BTreeMap<String, String>) {
    let path = snapshot_path();
    let mut out = String::new();
    out.push_str("# Deterministic pixel-exact graph & compositing parity snapshots.\n");
    out.push_str(
        "# Format: <case_name>[#<out_id>][@f<frame>] <WxH> <xxh3_128_hex>[|<alt_tier_hex>...] | ERR:<http>\n",
    );
    out.push_str("# Regenerate intentionally with UPDATE_GRAPH_SNAPSHOTS=1.\n");
    for (k, v) in entries {
        out.push_str(k);
        out.push(' ');
        out.push_str(v);
        out.push('\n');
    }
    std::fs::write(&path, out).expect("write graph_parity.snapshots");
}

/// Checks whether an actual snapshot value (`<WxH> <hash>` or `ERR:<http>`) matches
/// the expected entry, allowing `|`-separated SIMD-tier hashes for identical `<WxH>`.
fn snapshot_value_matches(expected: &str, actual: &str) -> bool {
    if expected == actual {
        return true;
    }
    let Some((exp_dims, exp_hashes)) = expected.split_once(' ') else {
        return false;
    };
    let Some((act_dims, act_hash)) = actual.split_once(' ') else {
        return false;
    };
    exp_dims == act_dims && exp_hashes.split('|').any(|h| h == act_hash)
}

#[cfg(target_arch = "x86_64")]
struct SimdTierReset;

#[cfg(target_arch = "x86_64")]
impl Drop for SimdTierReset {
    fn drop(&mut self) {
        let _ = archmage::X64V2Token::dangerously_disable_token_process_wide(false);
        let _ = archmage::X64V3Token::dangerously_disable_token_process_wide(false);
    }
}

struct SnapshotPassResult {
    entries: BTreeMap<String, String>,
    frames: BTreeMap<String, DecodedFrame>,
    failures: Vec<String>,
    ok_count: usize,
    err_count: usize,
}

fn run_snapshot_pass(
    cases: &[GraphCase],
    expected: Option<&BTreeMap<String, String>>,
    keep_frames: bool,
) -> SnapshotPassResult {
    let mut entries: BTreeMap<String, String> = BTreeMap::new();
    let mut frames_out: BTreeMap<String, DecodedFrame> = BTreeMap::new();
    let mut failures: Vec<String> = Vec::new();
    let mut ok_count = 0usize;
    let mut err_count = 0usize;

    for case in cases {
        match run_case_via_core_json(case) {
            Ok(outputs) => {
                if case.category == CaseCategory::ExpectedError {
                    failures.push(format!("{}: expected error, got HTTP 200", case.name));
                    continue;
                }
                ok_count += 1;
                for (out_id, bytes) in outputs {
                    let frames = decode_any_frames(&bytes).unwrap_or_else(|e| {
                        panic!("{}: failed to decode output io_id={out_id}: {e}", case.name)
                    });
                    assert!(
                        !frames.is_empty(),
                        "{}: output io_id={out_id} decoded 0 frames",
                        case.name
                    );
                    let frame_count = frames.len();
                    for (fi, frame) in frames.into_iter().enumerate() {
                        let key = if case.output_ids.len() == 1 && frame_count == 1 {
                            case.name.clone()
                        } else if frame_count == 1 {
                            format!("{}#{}", case.name, out_id)
                        } else {
                            format!("{}#{}@f{}", case.name, out_id, fi)
                        };
                        let val =
                            format!("{}x{} {}", frame.w, frame.h, canonical_frame_hash(&frame));
                        if let Some(exp_map) = expected {
                            match exp_map.get(&key) {
                                Some(exp) if snapshot_value_matches(exp, &val) => {}
                                Some(exp) => failures.push(format!(
                                    "{key}: pixel hash mismatch! expected `{exp}`, got `{val}`"
                                )),
                                None => failures.push(format!(
                                    "{key}: missing snapshot entry (actual `{val}`)"
                                )),
                            }
                        }
                        if keep_frames {
                            frames_out.insert(key.clone(), frame);
                        }
                        entries.insert(key, val);
                    }
                }
            }
            Err((status, body)) => {
                if case.category != CaseCategory::ExpectedError {
                    failures.push(format!("{}: unexpected HTTP {status}: {body}", case.name));
                    continue;
                }
                err_count += 1;
                let val = format!("ERR:{status}");
                if let Some(exp_map) = expected {
                    match exp_map.get(&case.name) {
                        Some(exp) if exp == &val => {}
                        Some(exp) => failures
                            .push(format!("{}: expected error `{exp}`, got `{val}`", case.name)),
                        None => failures.push(format!(
                            "{}: missing error snapshot entry (actual `{val}`)",
                            case.name
                        )),
                    }
                }
                entries.insert(case.name.clone(), val);
            }
        }
    }

    SnapshotPassResult { entries, frames: frames_out, failures, ok_count, err_count }
}

#[test]
fn test_graph_and_compositing_full_parity_snapshots() {
    test_init();
    let cases = build_all_cases();
    assert!(cases.len() >= 300, "expected >=300 graph parity cases, got {}", cases.len());

    let update = std::env::var("UPDATE_GRAPH_SNAPSHOTS").ok().as_deref() == Some("1");
    let expected = load_snapshots();
    if !update && expected.is_empty() {
        panic!(
            "Missing snapshot file {}; run with UPDATE_GRAPH_SNAPSHOTS=1 to generate",
            snapshot_path().display()
        );
    }

    let mut pass1 = run_snapshot_pass(&cases, if update { None } else { Some(&expected) }, update);

    if update {
        assert!(
            pass1.failures.is_empty(),
            "Failures while generating snapshots:\n{}",
            pass1.failures.join("\n")
        );

        #[cfg(target_arch = "x86_64")]
        {
            let _reset_guard = SimdTierReset;
            let mut merged_variants = 0usize;
            for (tier_label, disable_v2) in [("no-avx2(X64V3)", false), ("sse2-only(X64V2)", true)]
            {
                let disable_ok = if disable_v2 {
                    archmage::X64V2Token::dangerously_disable_token_process_wide(true).is_ok()
                } else {
                    archmage::X64V3Token::dangerously_disable_token_process_wide(true).is_ok()
                };
                if !disable_ok {
                    eprintln!("Skipping {tier_label} snapshot pass: token is compile-time enabled");
                    continue;
                }
                let alt_pass = run_snapshot_pass(&cases, None, true);
                assert!(
                    alt_pass.failures.is_empty(),
                    "Failures in {tier_label} snapshot pass:\n{}",
                    alt_pass.failures.join("\n")
                );
                for (key, alt_val) in &alt_pass.entries {
                    let cur_val =
                        pass1.entries.get_mut(key).expect("missing key from primary pass");
                    if snapshot_value_matches(cur_val, alt_val) {
                        continue;
                    }
                    let (cur_dims, _) = cur_val
                        .split_once(' ')
                        .unwrap_or_else(|| panic!("{key}: error entry diverged on {tier_label}"));
                    let (alt_dims, alt_hash) = alt_val
                        .split_once(' ')
                        .unwrap_or_else(|| panic!("{key}: error entry diverged on {tier_label}"));
                    assert_eq!(
                        cur_dims, alt_dims,
                        "{key}: dimension mismatch on {tier_label}: {cur_dims} vs {alt_dims}"
                    );
                    let base_frame = &pass1.frames[key];
                    let alt_frame = &alt_pass.frames[key];
                    let diff = compare_frames(base_frame, alt_frame);
                    assert!(
                        diff.dims_match && diff.max_vis_delta <= 1,
                        "{key}: {tier_label} diverged beyond 1-LSB rounding vs full SIMD! diff={diff:?}"
                    );
                    cur_val.push('|');
                    cur_val.push_str(alt_hash);
                    merged_variants += 1;
                }
            }
            eprintln!("Merged {merged_variants} cross-tier (<=1 LSB) alternate snapshot hashes");
        }

        write_snapshots(&pass1.entries);
        eprintln!(
            "Wrote {} snapshot entries ({} ok cases, {} expected-error cases) to {}",
            pass1.entries.len(),
            pass1.ok_count,
            pass1.err_count,
            snapshot_path().display()
        );
        return;
    }

    // Check for stale entries removed from corpus
    for key in expected.keys() {
        if !pass1.entries.contains_key(key) {
            pass1
                .failures
                .push(format!("{key}: stale snapshot entry no longer produced by corpus"));
        }
    }

    assert!(
        pass1.failures.is_empty(),
        "Graph parity snapshot failures ({} / {} entries):\n{}",
        pass1.failures.len(),
        pass1.entries.len(),
        pass1.failures.into_iter().take(40).collect::<Vec<_>>().join("\n")
    );
    eprintln!(
        "Graph parity snapshots: {}/{} entries matched 0-LSB exact ({} ok cases, {} expected-error cases)",
        pass1.entries.len(),
        expected.len(),
        pass1.ok_count,
        pass1.err_count
    );
}

/// Verifies `CaptureBitmapKey` raw in-memory pixels match lossless PNG output 0-LSB,
/// AND ensures placing `CaptureBitmapKey` inline before `Encode` does not alter or free
/// the bitmap prematurely.
#[test]
fn test_capture_bitmap_key_matches_lossless_png_bit_identical() {
    test_init();
    let fixtures = Fixtures::global();
    let cases = build_all_cases();

    let mut checked = 0usize;
    for case in cases.iter().filter(|c| c.supports_raw_capture) {
        let Some(with_capture) = attach_capture_before_encode(&case.framewise, 77) else {
            continue;
        };
        let mut ctx = Context::create().expect("Context::create");
        for &(io_id, fix) in &case.inputs {
            ctx.add_copied_input_buffer(io_id, fixtures.bytes(fix)).unwrap();
        }
        let out_id = case.output_ids[0];
        ctx.add_output_buffer(out_id).unwrap();

        ctx.execute_1(Execute001 {
            job_options: None,
            graph_recording: None,
            security: None,
            framewise: with_capture,
        })
        .unwrap_or_else(|e| panic!("{}: execute_1 with CaptureBitmapKey failed: {e}", case.name));

        let raw_frame = capture_bitmap_rgba(&ctx, 77);
        let png_bytes = ctx.take_output_buffer(out_id).unwrap();
        let png_frames = decode_any_frames(&png_bytes).unwrap();
        assert_eq!(png_frames.len(), 1);

        let diff = compare_frames(&raw_frame, &png_frames[0]);
        assert!(
            diff.dims_match && diff.max_delta == 0 && diff.differing_pixels == 0,
            "{}: CaptureBitmapKey vs lossless PNG mismatch: {:?}",
            case.name,
            diff
        );
        checked += 1;
    }

    assert!(checked >= 150, "expected >=150 raw-capture parity checks, got {checked}");
    eprintln!("CaptureBitmapKey vs lossless PNG: {checked} cases matched 0-LSB exact");
}

/// Verifies every nonsensical, self-cancelling, no-op-collapsing, overwritten, dead-branch,
/// and multi-pass `InvalidateGraph` case produces 0-LSB identical RGBA pixels to its
/// simplified canonical equivalent, AND verifies that 6 simultaneous `MutProtect`-wrapped
/// mutators fanning out from a single `Decode` leave the untouched 7th output bit-identical
/// to `l5_ref_alpha_identity`.
#[test]
fn test_nonsensical_graphs_match_canonical_equivalents_bit_identical() {
    test_init();
    let cases = build_all_cases();
    let by_name: HashMap<&str, &GraphCase> = cases.iter().map(|c| (c.name.as_str(), c)).collect();

    let mut decoded_cache: HashMap<&str, Vec<(i32, DecodedFrame)>> = HashMap::new();
    let mut get_outputs = |name: &'static str| -> Vec<(i32, DecodedFrame)> {
        if let Some(cached) = decoded_cache.get(name) {
            return cached.clone();
        }
        let case = by_name
            .get(name)
            .unwrap_or_else(|| panic!("EquivalencePair references unknown case `{name}`"));
        let raw_outs = run_case_via_core_json(case)
            .unwrap_or_else(|(st, body)| panic!("{name}: unexpected HTTP {st}: {body}"));
        let decoded: Vec<(i32, DecodedFrame)> = raw_outs
            .into_iter()
            .map(|(io_id, bytes)| {
                let mut frames = decode_any_frames(&bytes)
                    .unwrap_or_else(|e| panic!("{name}#{io_id}: decode failed: {e}"));
                assert_eq!(frames.len(), 1, "{name}#{io_id}: expected single-frame output");
                (io_id, frames.pop().unwrap())
            })
            .collect();
        decoded_cache.insert(name, decoded.clone());
        decoded
    };

    let pairs = build_equivalence_pairs();
    assert!(pairs.len() >= 30, "expected >=30 algebraic equivalence pairs, got {}", pairs.len());

    let mut failures: Vec<String> = Vec::new();
    for pair in &pairs {
        let complex = get_outputs(pair.complex_case);
        let canonical = get_outputs(pair.canonical_case);
        assert_eq!(
            complex.len(),
            1,
            "{}: expected 1 output from complex case {}",
            pair.name,
            pair.complex_case
        );
        assert_eq!(
            canonical.len(),
            1,
            "{}: expected 1 output from canonical case {}",
            pair.name,
            pair.canonical_case
        );
        let diff = compare_frames(&canonical[0].1, &complex[0].1);
        if !diff.dims_match || diff.max_delta != 0 || diff.differing_pixels != 0 {
            failures.push(format!(
                "{} (`{}` vs `{}`): dims_match={} max_ch={:?} vis={} diff_px={}/{} zensim={:.2}",
                pair.name,
                pair.complex_case,
                pair.canonical_case,
                diff.dims_match,
                diff.max_ch_delta,
                diff.max_vis_delta,
                diff.differing_pixels,
                diff.total_pixels,
                diff.zensim_score
            ));
        }
    }

    // Verify 6-way MutProtect fan-out did not corrupt the untouched 7th output (io_id = 7)
    let fanout = get_outputs("l5_mutprotect_all_6_simultaneous_fanout");
    let ref_alpha = get_outputs("l5_ref_alpha_identity");
    let untouched = fanout
        .iter()
        .find(|(io_id, _)| *io_id == 7)
        .expect("l5_mutprotect_all_6_simultaneous_fanout missing output io_id=7");
    let fanout_diff = compare_frames(&ref_alpha[0].1, &untouched.1);
    if !fanout_diff.dims_match || fanout_diff.max_delta != 0 || fanout_diff.differing_pixels != 0 {
        failures.push(format!(
            "l5_mutprotect_all_6_simultaneous_fanout#7 mutated untouched source! diff={fanout_diff:?}"
        ));
    }

    assert!(
        failures.is_empty(),
        "Algebraic equivalence failures ({}):\n{}",
        failures.len(),
        failures.join("\n")
    );
    eprintln!(
        "Algebraic graph equivalences: {}/{} pairs + 6-way MutProtect non-mutation matched 0-LSB exact",
        pairs.len(),
        pairs.len()
    );
}
