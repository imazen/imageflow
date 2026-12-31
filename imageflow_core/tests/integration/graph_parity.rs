//! Pre-refactor Pure safe-Rust graph, compositing, and encoder-matrix parity suite
//! backed by `zensim-regress` (`ChecksumManager` + `visuals/*.checksums`) using
//! `zenhash::xxh3_128` pixel hashes.
//!
//! Covers all 6 layers from `graph_corpus`:
//! 1. Exhaustive `BitmapCompositing` & `DrawImageExact` state-transition matrix
//! 2. Imageflow Server `CommandString` (RIAPI ir4) pairwise matrix (watermarks, trim, pad, GIF)
//! 3. Multi-branch DAG topology, fan-out ownership, pyramids, diamonds, & invalid-graph errors
//! 4. 200 seeded deterministic random DAGs & `CommandString` pipelines
//! 5. Nonsensical, self-cancelling, no-op-collapsing, dead-branch, multi-pass `InvalidateGraph`,
//!    6-way `MutProtect`, and invalid-topology/cycle stress tests
//! 6. Comprehensive encoder preset/parameter × representative input matrix (JPEG, PNG, Pngquant,
//!    WebP, GIF, AVIF, JXL, `Format`, `Auto`, `CommandString`)
//!
//! Checksums live in three `zensim-regress` module files under `tests/integration/visuals/`:
//! - `graph_core.checksums` (Layers 1, 2, 3, 5)
//! - `graph_random.checksums` (Layer 4)
//! - `encoder_matrix.checksums` (Layer 6)
//!
//! Regenerate baselines intentionally with `CREATE_BASELINES=1` (or `UPDATE_GRAPH_SNAPSHOTS=1`).

#![cfg(feature = "zen-codecs")]

use crate::common::{create_baselines_mode, global_manager, test_init};
use crate::graph_corpus::{
    build_all_cases, build_encoder_matrix_cases, build_equivalence_pairs, build_graph_core_cases,
    build_graph_random_cases, canonical_frame_hash, canonicalize_rgba, compare_frames,
    decode_any_frames, output_format_ext, CaseCategory, DecodedFrame, FixtureId, Fixtures,
    GraphCase,
};
use imageflow_core::Context;
use imageflow_types::{Edge, EdgeKind, Execute001, Framewise, Node};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use zensim::{PixelFormat as ZPixelFormat, StridedBytes};
use zensim_regress::arch::detect_arch_tag;
use zensim_regress::checksums::{CheckResult, ChecksumEntry, ChecksumsFile};
use zensim_regress::petname::memorable_name;
use zensim_regress::Tolerance;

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

fn update_baselines_enabled() -> bool {
    create_baselines_mode()
        || std::env::var("UPDATE_GRAPH_SNAPSHOTS").is_ok_and(|v| v == "1" || v == "true")
}

fn tolerance_for_case(case: &GraphCase) -> Tolerance {
    match case.category {
        CaseCategory::ExactPixels => Tolerance::exact(),
        CaseCategory::EncoderMatrix if case.is_lossless_encoder() => Tolerance::exact(),
        _ => Tolerance::off_by_one(),
    }
}

fn detail_key(case: &GraphCase, out_id: i32, frame_idx: usize, frame_count: usize) -> String {
    if case.output_ids.len() == 1 && frame_count == 1 {
        case.name.clone()
    } else if frame_count == 1 {
        format!("{}#{}", case.name, out_id)
    } else {
        format!("{}#{}@f{}", case.name, out_id, frame_idx)
    }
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

struct RenderedEntry {
    frame: DecodedFrame,
    norm_rgba: Vec<u8>,
    hash: String,
    tolerance: Tolerance,
    encoded_ext: &'static str,
    encoded_bytes: usize,
    encoded_hash_64: u64,
    /// `(fixture_short_name, ssim2_vs_src, zensim_vs_src, max_vis_delta_vs_src)`
    /// populated for single-input cases whose decoded output dimensions match the source fixture.
    source_delta: Option<(&'static str, f64, f64, u8)>,
}

fn render_module_pass(
    cases: &[GraphCase],
    compute_source_delta: bool,
) -> (BTreeMap<String, RenderedEntry>, usize, usize) {
    let mut rendered = BTreeMap::new();
    let mut ok_cases = 0usize;
    let mut err_cases = 0usize;
    let mut decoded_sources: HashMap<FixtureId, Vec<DecodedFrame>> = HashMap::new();
    let fixtures = Fixtures::global();

    for case in cases {
        match run_case_via_core_json(case) {
            Ok(outputs) => {
                assert_ne!(
                    case.category,
                    CaseCategory::ExpectedError,
                    "{}: expected error {:?}, got HTTP 200",
                    case.name,
                    case.expected_http_status()
                );
                ok_cases += 1;
                let tol = tolerance_for_case(case);
                let single_input_fix: Option<FixtureId> =
                    if compute_source_delta && case.inputs.len() == 1 {
                        Some(case.inputs[0].1)
                    } else {
                        None
                    };
                let src_frames_opt: Option<&[DecodedFrame]> = single_input_fix.map(|fid| {
                    decoded_sources
                        .entry(fid)
                        .or_insert_with(|| fixtures.decoded_source(fid))
                        .as_slice()
                });

                for (out_id, bytes) in outputs {
                    let encoded_ext = output_format_ext(&bytes);
                    let encoded_bytes = bytes.len();
                    let encoded_hash_64 = zenhash::xxh3_64(&bytes);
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
                        let detail = detail_key(case, out_id, fi, frame_count);
                        let hash = canonical_frame_hash(&frame);
                        let norm_rgba = canonicalize_rgba(&frame);
                        let source_delta = if let (Some(fid), Some(src_frames)) =
                            (single_input_fix, src_frames_opt)
                            && let Some(sf) = src_frames.get(fi)
                            && (sf.w, sf.h) == (frame.w, frame.h)
                        {
                            let d = compare_frames(sf, &frame);
                            Some((fid.short_name(), d.ssim2_score, d.zensim_score, d.max_vis_delta))
                        } else {
                            None
                        };
                        rendered.insert(
                            detail,
                            RenderedEntry {
                                frame,
                                norm_rgba,
                                hash,
                                tolerance: tol.clone(),
                                encoded_ext,
                                encoded_bytes,
                                encoded_hash_64,
                                source_delta,
                            },
                        );
                    }
                }
            }
            Err((status, body)) => {
                let expected = case
                    .expected_http_status()
                    .unwrap_or_else(|| panic!("{}: unexpected HTTP {status}: {body}", case.name));
                assert_eq!(
                    status, expected,
                    "{}: expected HTTP {expected}, got HTTP {status}: {body}",
                    case.name
                );
                err_cases += 1;
            }
        }
    }

    (rendered, ok_cases, err_cases)
}

fn current_git_short_sha() -> String {
    std::process::Command::new("git")
        .args(["rev-parse", "--short=8", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "dev".to_owned())
}

/// Run a corpus module through `zensim-regress` (`ChecksumManager` + `visuals/<module>.checksums`).
fn run_zensim_regress_module(module: &str, test_fn: &str, cases: &[GraphCase]) {
    let manager = global_manager();
    let update = update_baselines_enabled();

    let (primary, ok_cases, err_cases) = render_module_pass(cases, update);

    if update {
        let arch = detect_arch_tag().to_owned();
        let commit = current_git_short_sha();
        let mut file = ChecksumsFile::new(module);
        let mut primary_names: HashMap<String, String> = HashMap::with_capacity(primary.len());

        for (detail, entry) in &primary {
            let name_hash = memorable_name(&entry.hash);
            let section = file.get_or_create_section(test_fn, detail);
            section.tolerance = Some(entry.tolerance.clone());
            let mut entry_rec =
                ChecksumEntry::human_verified(name_hash.clone(), arch.clone(), commit.clone());
            entry_rec.tolerance_note = Some(format!(
                "{} {}B enc:{:016x}",
                entry.encoded_ext, entry.encoded_bytes, entry.encoded_hash_64
            ));
            if let Some((src_name, s2, zs, max_vis)) = entry.source_delta {
                entry_rec.vs_ref = Some(format!("src:{src_name}"));
                entry_rec.diff_summary = Some(format!("(s2:{s2:.2} zs:{zs:.2} d:{max_vis})"));
            }
            section.entries.push(entry_rec);
            primary_names.insert(detail.clone(), name_hash);

            let src = StridedBytes::try_new(
                &entry.norm_rgba,
                entry.frame.w as usize,
                entry.frame.h as usize,
                (entry.frame.w as usize) * 4,
                ZPixelFormat::Srgb8Rgba,
            )
            .expect("StridedBytes");
            manager.save_reference_if_missing(module, test_fn, detail, &src);
        }

        // Pre-populate <=1 LSB cross-tier entries (non-AVX2 / SSE2) on x86_64 so ARM64
        // and 32-bit x86 CI runners get instant `CheckResult::Match` without S3 lookups.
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
                    continue;
                }
                let (alt_rendered, _, _) = render_module_pass(cases, false);
                for (detail, alt_entry) in &alt_rendered {
                    let base = &primary[detail];
                    if alt_entry.hash == base.hash {
                        continue;
                    }
                    let alt_name = memorable_name(&alt_entry.hash);
                    let section = file.get_or_create_section(test_fn, detail);
                    if section.find_by_name_hash(&alt_name).is_some() {
                        continue;
                    }
                    let diff = compare_frames(&base.frame, &alt_entry.frame);
                    assert!(
                        diff.dims_match && diff.max_vis_delta <= 1,
                        "{module}/{detail}: {tier_label} diverged beyond 1-LSB rounding vs full SIMD! diff={diff:?}"
                    );
                    let vs_ref = primary_names[detail].clone();
                    section.entries.push(ChecksumEntry::auto_accepted(
                        alt_name,
                        "x86_64-sse2".to_owned(),
                        commit.clone(),
                        "off-by-one".to_owned(),
                        vs_ref,
                        format!(
                            "(vis:{} max_ch:{:?} zs:{:.2})",
                            diff.max_vis_delta, diff.max_ch_delta, diff.zensim_score
                        ),
                    ));
                    merged_variants += 1;
                }
            }
            eprintln!(
                "{module}.checksums: merged {merged_variants} cross-tier (<=1 LSB) alternate entries"
            );
        }

        let formatted = file.format();
        let reparsed = ChecksumsFile::parse(&formatted);
        assert_eq!(
            reparsed.format(),
            formatted,
            "{module}.checksums failed lossless ChecksumsFile parse/format round-trip!"
        );

        let path = manager.module_path(module);
        file.write_to(&path).expect("write zensim-regress .checksums file");
        eprintln!(
            "Wrote {} sections ({ok_cases} ok cases, {err_cases} expected-error cases) to {}",
            primary.len(),
            path.display()
        );
        return;
    }

    let path = manager.module_path(module);
    assert!(
        path.exists(),
        "Missing zensim-regress baseline {}; run with CREATE_BASELINES=1 to generate",
        path.display()
    );

    let mut failures: Vec<String> = Vec::new();
    let mut matched_exact = 0usize;
    let mut matched_tol = 0usize;

    for (detail, entry) in &primary {
        let src = StridedBytes::try_new(
            &entry.norm_rgba,
            entry.frame.w as usize,
            entry.frame.h as usize,
            (entry.frame.w as usize) * 4,
            ZPixelFormat::Srgb8Rgba,
        )
        .expect("StridedBytes");
        match manager.check_hash_with_image(
            module,
            test_fn,
            detail,
            &entry.hash,
            &src,
            Some(&entry.tolerance),
        ) {
            Ok(CheckResult::Match { .. }) => {
                matched_exact += 1;
                manager.save_reference_if_missing(module, test_fn, detail, &src);
            }
            Ok(CheckResult::WithinTolerance { .. }) => {
                matched_tol += 1;
            }
            Ok(CheckResult::NoBaseline { .. }) => {
                failures.push(format!(
                    "{detail}: missing baseline in {module}.checksums (run CREATE_BASELINES=1)"
                ));
            }
            Ok(res @ CheckResult::Failed { .. }) => {
                failures.push(format!("{detail}: {res}"));
            }
            Ok(other) => {
                failures.push(format!("{detail}: unexpected CheckResult: {other:?}"));
            }
            Err(e) => {
                failures.push(format!("{detail}: zensim-regress error: {e}"));
            }
        }
    }

    // Check for stale sections left behind in the `.checksums` file
    let existing = ChecksumsFile::read_from(&path).expect("read .checksums for stale check");
    let produced: BTreeSet<&str> = primary.keys().map(String::as_str).collect();
    for (sec_test, sec_detail) in existing.section_names() {
        if sec_test == test_fn && !produced.contains(sec_detail) {
            failures.push(format!(
                "{sec_detail}: stale section in {module}.checksums no longer produced by corpus"
            ));
        }
    }

    assert!(
        failures.is_empty(),
        "zensim-regress failures in {module}.checksums ({} / {} sections):\n{}",
        failures.len(),
        primary.len(),
        failures.into_iter().take(40).collect::<Vec<_>>().join("\n")
    );
    eprintln!(
        "{module}.checksums: {}/{} sections passed (match={matched_exact}, within_tol={matched_tol}, ok_cases={ok_cases}, expected_err={err_cases})",
        matched_exact + matched_tol,
        primary.len()
    );
}

#[test]
fn test_graph_core_parity_zensim_regress() {
    test_init();
    let cases = build_graph_core_cases();
    assert!(cases.len() >= 200, "expected >=200 core graph cases, got {}", cases.len());
    run_zensim_regress_module("graph_core", "graph_core", &cases);
}

#[test]
fn test_graph_random_parity_zensim_regress() {
    test_init();
    let cases = build_graph_random_cases();
    assert_eq!(cases.len(), 200, "expected 200 random DAG/CommandString cases");
    run_zensim_regress_module("graph_random", "graph_random", &cases);
}

#[test]
fn test_encoder_matrix_parity_zensim_regress() {
    test_init();
    let cases = build_encoder_matrix_cases();
    assert!(cases.len() >= 140, "expected >=140 encoder matrix cases, got {}", cases.len());
    run_zensim_regress_module("encoder_matrix", "encoder_matrix", &cases);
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

    assert!(checked >= 250, "expected >=250 raw-capture parity checks, got {checked}");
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
                "{} (`{}` vs `{}`): dims_match={} max_ch={:?} vis={} diff_px={}/{} zensim={:.2} ssim2={:.2}",
                pair.name,
                pair.complex_case,
                pair.canonical_case,
                diff.dims_match,
                diff.max_ch_delta,
                diff.max_vis_delta,
                diff.differing_pixels,
                diff.total_pixels,
                diff.zensim_score,
                diff.ssim2_score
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
