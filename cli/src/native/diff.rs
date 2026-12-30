use std::time::{Duration, Instant};

use image::ImageEncoder;
use serde_json::{json, Value};
use similar::{ChangeTag, DiffOp, TextDiff};

pub struct ScreenshotDiffResult {
    pub total_pixels: u64,
    pub different_pixels: u64,
    pub mismatch_percentage: f64,
    pub matched: bool,
    pub diff_image: Option<Vec<u8>>,
    pub dimension_mismatch: Option<Value>,
}

pub struct SnapshotDiffResult {
    pub diff: String,
    pub additions: usize,
    pub removals: usize,
    pub unchanged: usize,
    pub changed: bool,
}

/// The result for two captures with identical pixels.
fn matched_screenshot(width: u32, height: u32) -> ScreenshotDiffResult {
    ScreenshotDiffResult {
        total_pixels: (width as u64) * (height as u64),
        different_pixels: 0,
        mismatch_percentage: 0.0,
        matched: true,
        diff_image: None,
        dimension_mismatch: None,
    }
}

/// The result for two captures of different sizes.
fn dimension_mismatch_screenshot(expected: (u32, u32), actual: (u32, u32)) -> ScreenshotDiffResult {
    let (wa, ha) = expected;
    let (wb, hb) = actual;
    ScreenshotDiffResult {
        total_pixels: (wa as u64) * (ha as u64),
        different_pixels: (wa as u64) * (ha as u64),
        mismatch_percentage: 100.0,
        matched: false,
        diff_image: None,
        dimension_mismatch: Some(json!({
            "expected": { "width": wa, "height": ha },
            "actual": { "width": wb, "height": hb },
        })),
    }
}

/// The image formats this build decodes, named in the error for any capture in
/// another format.
const SUPPORTED_IMAGE_FORMATS: &str = "png, jpeg, gif and bmp";

#[cfg(test)]
thread_local! {
    /// Image decodes and pixel loops run on this test thread, so a test can
    /// prove a fast path skipped the work instead of checking result fields
    /// that the unfastened path also produces.
    static DECODES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static PIXEL_LOOPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Decodes one capture. A format without a compiled in decoder, such as a WebP
/// or TIFF baseline saved by an older build, is rejected with an error that
/// names the formats that do work.
fn decode_image(bytes: &[u8], which: &str) -> Result<image::DynamicImage, String> {
    #[cfg(test)]
    DECODES.with(|decodes| decodes.set(decodes.get() + 1));

    image::load_from_memory(bytes).map_err(|err| match err {
        image::ImageError::Unsupported(_) => format!(
            "Failed to decode {which} image: {err} (this build reads {SUPPORTED_IMAGE_FORMATS})"
        ),
        err => format!("Failed to decode {which} image: {err}"),
    })
}

pub fn diff_screenshot(
    baseline: &[u8],
    current: &[u8],
    threshold: f64,
) -> Result<ScreenshotDiffResult, String> {
    // Fast path: byte-identical captures, the normal answer for an unchanged
    // page. The single decode validates the image behind the reported size and
    // supplies the pixel total, so the second decode, the pixel loop, and the
    // diff buffer are skipped while a corrupt capture still reports its error.
    if baseline == current {
        let img = decode_image(baseline, "baseline")?;
        return Ok(matched_screenshot(img.width(), img.height()));
    }

    let img_a = decode_image(baseline, "baseline")?;
    let img_b = decode_image(current, "current")?;

    let (wa, ha) = (img_a.width(), img_a.height());
    let (wb, hb) = (img_b.width(), img_b.height());

    if wa != wb || ha != hb {
        return Ok(dimension_mismatch_screenshot((wa, ha), (wb, hb)));
    }

    let rgba_a = img_a.to_rgba8();
    let rgba_b = img_b.to_rgba8();

    // Same pixels in a different encoding, such as a PNG re-saved at another
    // compression level. Comparing the buffers skips the pixel loop and the
    // diff image entirely.
    if rgba_a.as_raw() == rgba_b.as_raw() {
        return Ok(matched_screenshot(wa, ha));
    }

    let total = (wa as u64) * (ha as u64);
    // At full scale, 255 * sqrt(3) rounds just below sqrt(3 * 255²).
    // Use the same calculation as the pixel loop at that endpoint.
    let max_color_distance = if threshold == 1.0 {
        (3.0_f64 * 255.0 * 255.0).sqrt()
    } else {
        threshold * 255.0 * (3.0_f64).sqrt()
    };
    let mut different = 0u64;
    // Render into the encoder's RGBA buffer directly, which drops a bounds
    // check per pixel compared with writing through `RgbaImage`.
    let mut diff_pixels = vec![0u8; rgba_a.as_raw().len()];
    let (pixels_a, _) = rgba_a.as_raw().as_chunks::<4>();
    let (pixels_b, _) = rgba_b.as_raw().as_chunks::<4>();
    let (rendered, _) = diff_pixels.as_chunks_mut::<4>();

    #[cfg(test)]
    PIXEL_LOOPS.with(|loops| loops.set(loops.get() + 1));

    for ((pa, pb), out) in pixels_a
        .iter()
        .zip(pixels_b.iter())
        .zip(rendered.iter_mut())
    {
        // Compare the colors visible when each screenshot is displayed over white.
        let visible = |pixel: &[u8; 4], channel: usize| {
            let alpha = u32::from(pixel[3]);
            f64::from(u32::from(pixel[channel]) * alpha + 255 * (255 - alpha)) / 255.0
        };
        let dr = visible(pa, 0) - visible(pb, 0);
        let dg = visible(pa, 1) - visible(pb, 1);
        let db = visible(pa, 2) - visible(pb, 2);
        // Compare the distance itself, not its square: squaring moves the
        // strict cutoff at ties such as threshold 1/255 on a one level change.
        let dist = (dr * dr + dg * dg + db * db).sqrt();

        if dist > max_color_distance {
            different += 1;
            *out = [255, 0, 0, 255];
        } else {
            let gray = ((visible(pa, 0) + visible(pa, 1) + visible(pa, 2)) / 3.0) as u8;
            let dimmed = (f64::from(gray) * 0.3) as u8;
            *out = [dimmed, dimmed, dimmed, 255];
        }
    }

    let mismatch = if total > 0 {
        (different as f64 / total as f64) * 100.0
    } else {
        0.0
    };

    let diff_bytes = if different > 0 {
        let mut buffer = Vec::new();
        image::codecs::png::PngEncoder::new(&mut buffer)
            .write_image(&diff_pixels, wa, ha, image::ExtendedColorType::Rgba8)
            .map_err(|e| format!("Failed to encode diff image: {}", e))?;
        Some(buffer)
    } else {
        None
    };

    Ok(ScreenshotDiffResult {
        total_pixels: total,
        different_pixels: different,
        mismatch_percentage: mismatch,
        matched: different == 0,
        diff_image: diff_bytes,
        dimension_mismatch: None,
    })
}

/// Compute a snapshot diff using the Myers algorithm via the `similar` crate.
pub fn diff_snapshots(before: &str, after: &str) -> SnapshotDiffResult {
    // Fast path: identical inputs.
    // This avoids constructing the `similar` TextDiff object and running the diff
    // iteration when agents compare a snapshot to itself (common in retry/loop
    // workloads).
    if before == after {
        let unchanged = before.lines().count();
        return SnapshotDiffResult {
            diff: String::new(),
            additions: 0,
            removals: 0,
            unchanged,
            changed: false,
        };
    }

    let text_diff = TextDiff::from_lines(before, after);

    let mut additions = 0usize;
    let mut removals = 0usize;
    let mut unchanged = 0usize;

    for change in text_diff.iter_all_changes() {
        match change.tag() {
            ChangeTag::Insert => additions += 1,
            ChangeTag::Delete => removals += 1,
            ChangeTag::Equal => unchanged += 1,
        }
    }

    let changed = additions > 0 || removals > 0;

    let diff = text_diff
        .unified_diff()
        .context_radius(3)
        .header("before", "after")
        .to_string();

    SnapshotDiffResult {
        diff,
        additions,
        removals,
        unchanged,
        changed,
    }
}

/// Legacy JSON diff output for backwards compatibility.
pub fn diff_text(a: &str, b: &str) -> Value {
    let result = diff_snapshots(a, b);
    json!({
        "identical": !result.changed,
        "additions": result.additions,
        "removals": result.removals,
        "deletions": result.removals,
        "unchanged": result.unchanged,
        "changed": result.changed,
    })
}

pub fn diff_unified(a: &str, b: &str) -> String {
    diff_snapshots(a, b).diff
}

/// One contiguous group of line edits between two snapshot trees.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LineHunk {
    #[serde(rename = "startLine")]
    pub start_line: usize,
    #[serde(rename = "deleteCount")]
    pub delete_count: usize,
    pub removed: Vec<String>,
    pub added: Vec<String>,
}

/// Group snapshot line edits so a delta response can be read as a patch instead
/// of JSON positions. Splitting on `'\n'` (not `lines`) keeps empty strings and
/// trailing newlines so hunks round-trip byte-for-byte through the test-only
/// `apply_line_hunks`. Daemon callers use [`line_hunks_bounded`].
pub fn line_hunks(before: &str, after: &str) -> Vec<LineHunk> {
    if before == after {
        return Vec::new();
    }
    let before_lines: Vec<&str> = before.split('\n').collect();
    let after_lines: Vec<&str> = after.split('\n').collect();
    let text_diff = TextDiff::from_slices(&before_lines, &after_lines);
    hunks_from_ops(text_diff.ops(), &before_lines, &after_lines)
}

/// Upper bounds on the Myers work one snapshot delta may spend under the
/// daemon state lock. Past them the response falls back to `full`.
const MAX_DELTA_DIFF_LINES: usize = 20_000;
const MAX_DELTA_DIFF_BYTES: usize = 512 * 1024;
const MAX_DELTA_DIFF_DURATION: Duration = Duration::from_millis(50);

/// [`line_hunks`] with byte, line, and time bounds so one pathological page
/// cannot stall the daemon. Returns `None` when the inputs exceed them or when
/// the deadline forced `similar` to approximate, so the caller can send `full`.
pub fn line_hunks_bounded(before: &str, after: &str) -> Option<Vec<LineHunk>> {
    if before == after {
        return Some(Vec::new());
    }
    if before.len().saturating_add(after.len()) > MAX_DELTA_DIFF_BYTES {
        return None;
    }
    let before_lines: Vec<&str> = before.split('\n').collect();
    let after_lines: Vec<&str> = after.split('\n').collect();
    if before_lines.len().max(after_lines.len()) > MAX_DELTA_DIFF_LINES {
        return None;
    }
    let started = Instant::now();
    let mut config = TextDiff::configure();
    config.deadline(started + MAX_DELTA_DIFF_DURATION);
    let text_diff = config.diff_slices(&before_lines, &after_lines);
    // A deadline hit still yields a valid but approximate diff; skip it so the
    // response never ships a degenerate hunk set.
    if started.elapsed() >= MAX_DELTA_DIFF_DURATION {
        return None;
    }
    Some(hunks_from_ops(text_diff.ops(), &before_lines, &after_lines))
}

fn hunks_from_ops(ops: &[DiffOp], before_lines: &[&str], after_lines: &[&str]) -> Vec<LineHunk> {
    let mut hunks = Vec::new();
    for op in ops {
        if matches!(op, DiffOp::Equal { .. }) {
            continue;
        }
        let old_range = op.old_range();
        let new_range = op.new_range();
        hunks.push(LineHunk {
            start_line: old_range.start,
            delete_count: old_range.len(),
            removed: before_lines[old_range]
                .iter()
                .map(|line| (*line).to_string())
                .collect(),
            added: after_lines[new_range]
                .iter()
                .map(|line| (*line).to_string())
                .collect(),
        });
    }
    hunks
}

/// Replay [`line_hunks`] onto `before`. Hunks apply in reverse line order so
/// earlier offsets stay valid.
#[cfg(test)]
pub fn apply_line_hunks(before: &str, hunks: &[LineHunk]) -> String {
    let mut lines: Vec<String> = before.split('\n').map(str::to_string).collect();
    let mut ordered: Vec<&LineHunk> = hunks.iter().collect();
    ordered.sort_by_key(|hunk| std::cmp::Reverse(hunk.start_line));
    for hunk in ordered {
        lines.splice(
            hunk.start_line..hunk.start_line + hunk.delete_count,
            hunk.added.iter().cloned(),
        );
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screenshot_diff_detects_a_visible_alpha_change() {
        let result =
            diff_screenshot(&pixel_png([0, 0, 0, 0]), &pixel_png([0, 0, 0, 255]), 0.0).unwrap();
        assert!(!result.matched);
        assert_eq!(result.different_pixels, 1);
        assert_eq!(result.mismatch_percentage, 100.0);
    }

    #[test]
    fn screenshot_diff_ignores_colors_beneath_full_transparency() {
        let result =
            diff_screenshot(&pixel_png([255, 0, 0, 0]), &pixel_png([0, 0, 255, 0]), 0.0).unwrap();
        assert!(result.matched);
        assert!(result.diff_image.is_none());
    }

    #[test]
    fn screenshot_diff_compares_composited_partial_transparency() {
        let result = diff_screenshot(
            &pixel_png([0, 0, 0, 128]),
            &pixel_png([127, 127, 127, 255]),
            0.0,
        )
        .unwrap();
        assert!(result.matched);
    }

    #[test]
    fn screenshot_diff_preserves_opaque_thresholds() {
        let black = pixel_png([0, 0, 0, 255]);
        let white = pixel_png([255, 255, 255, 255]);
        assert!(diff_screenshot(&black, &white, 1.0).unwrap().matched);
        assert!(!diff_screenshot(&black, &white, 0.99).unwrap().matched);
    }

    fn pixel_png(color: [u8; 4]) -> Vec<u8> {
        let image = image::RgbaImage::from_pixel(1, 1, image::Rgba(color));
        let mut bytes = std::io::Cursor::new(Vec::new());
        image.write_to(&mut bytes, image::ImageFormat::Png).unwrap();
        bytes.into_inner()
    }

    #[test]
    fn test_diff_identical() {
        let result = diff_text("hello\nworld", "hello\nworld");
        assert_eq!(result.get("identical").unwrap(), true);
        assert_eq!(result.get("changed").unwrap(), false);
        assert_eq!(result.get("unchanged").unwrap(), 2);
    }

    #[test]
    fn test_diff_additions() {
        let result = diff_text("hello\n", "hello\nworld\n");
        assert_eq!(result.get("identical").unwrap(), false);
        assert_eq!(result.get("changed").unwrap(), true);
        assert!(result.get("additions").unwrap().as_i64().unwrap() > 0);
    }

    #[test]
    fn test_diff_deletions() {
        let result = diff_text("hello\nworld\n", "hello\n");
        assert_eq!(result.get("identical").unwrap(), false);
        assert!(result.get("removals").unwrap().as_i64().unwrap() > 0);
    }

    #[test]
    fn test_diff_unified_output() {
        let output = diff_unified("a\nb\nc\n", "a\nx\nc\n");
        assert!(output.contains("---"));
        assert!(output.contains("+++"));
    }

    #[test]
    fn test_snapshot_diff_struct() {
        let result = diff_snapshots("line1\nline2\n", "line1\nline3\n");
        assert!(result.changed);
        assert_eq!(result.additions, 1);
        assert_eq!(result.removals, 1);
        assert_eq!(result.unchanged, 1);
        assert!(!result.diff.is_empty());
    }

    #[test]
    fn test_diff_snapshots_identical_fast_path() {
        let input = "hello\nworld\n";
        let result = diff_snapshots(input, input);
        assert!(!result.changed);
        assert_eq!(result.additions, 0);
        assert_eq!(result.removals, 0);
        assert_eq!(result.unchanged, input.lines().count());
        assert!(result.diff.is_empty());
    }

    #[test]
    fn test_diff_screenshot_identical_bytes_match_after_one_decode() {
        let png = solid_png(64, 32, [10, 20, 30]);
        let (result, decodes, pixel_loops) = work(|| diff_screenshot(&png, &png, 0.1).unwrap());
        assert!(result.matched);
        assert_eq!(result.total_pixels, 64 * 32);
        assert_eq!(result.different_pixels, 0);
        assert!(result.diff_image.is_none());
        assert!(result.dimension_mismatch.is_none());
        // Removing the byte-identical fast path decodes the capture twice.
        assert_eq!(decodes, 1, "identical captures must decode one image");
        assert_eq!(pixel_loops, 0);
    }

    #[test]
    fn test_diff_screenshot_identical_corrupt_bytes_still_error() {
        let corrupted = corrupt_pixels(solid_png(64, 32, [10, 20, 30]));
        let Err(err) = diff_screenshot(&corrupted, &corrupted, 0.1) else {
            panic!("identical corrupt captures must report a decode error");
        };
        assert!(
            err.contains("Failed to decode baseline image"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_diff_screenshot_rejects_unsupported_formats_by_name() {
        // This build compiles in the bmp, gif, jpeg and png decoders only, so a
        // webp, tiff or ico baseline saved by an older build has its magic bytes
        // recognized and is rejected instead of decoded. The magic bytes alone
        // reach that error, so the sample needs no pixel data.
        let unsupported: [(&str, &[u8]); 3] = [
            ("WebP", b"RIFF\x1a\x00\x00\x00WEBPVP8L"),
            ("Tiff", b"II*\x00\x08\x00\x00\x00"),
            ("Ico", b"\x00\x00\x01\x00\x01\x00"),
        ];

        for (format, sample) in unsupported {
            let Err(err) = diff_screenshot(sample, &solid_png(2, 2, [0, 0, 0]), 0.1) else {
                panic!("a {format} baseline must be rejected");
            };
            assert!(
                err.contains("Failed to decode baseline image"),
                "{format} baseline error: {err}"
            );
            assert!(
                err.to_lowercase().contains(&format.to_lowercase()),
                "{format} baseline error should name the format: {err}"
            );
            assert!(
                err.contains("png, jpeg, gif and bmp"),
                "{format} baseline error should list the supported formats: {err}"
            );

            // The identical byte fast path decodes once and reports the same
            // error rather than matching an image it cannot read.
            let Err(err) = diff_screenshot(sample, sample, 0.1) else {
                panic!("identical {format} captures must be rejected");
            };
            assert!(
                err.contains("png, jpeg, gif and bmp"),
                "identical {format} baseline error: {err}"
            );
        }
    }

    #[test]
    fn test_diff_screenshot_unreadable_identical_input_still_errors() {
        let Err(err) = diff_screenshot(b"not an image", b"not an image", 0.1) else {
            panic!("unreadable input must report a decode error");
        };
        assert!(
            err.contains("Failed to decode baseline image"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_diff_screenshot_same_pixels_in_another_encoding_matches() {
        let page = bench_page(96, 64);
        let original = encode_png(&page, image::codecs::png::CompressionType::Default);
        let reencoded = encode_png(&page, image::codecs::png::CompressionType::Fast);
        assert_ne!(original, reencoded);

        let (result, decodes, pixel_loops) =
            work(|| diff_screenshot(&original, &reencoded, 0.1).unwrap());
        assert!(result.matched);
        assert_eq!(result.total_pixels, 96 * 64);
        assert_eq!(result.different_pixels, 0);
        assert!(result.diff_image.is_none());
        assert_eq!(decodes, 2, "a re-encoded capture needs both decodes");
        // Removing the equal buffer fast path walks and renders every pixel,
        // which still reports a match, so only this proves it was skipped.
        assert_eq!(pixel_loops, 0, "equal pixels must skip the pixel loop");
    }

    #[test]
    fn test_diff_screenshot_reports_dimension_mismatch() {
        let narrow = solid_png(4, 2, [1, 2, 3]);
        let wide = solid_png(8, 2, [1, 2, 3]);

        let result = diff_screenshot(&narrow, &wide, 0.1).unwrap();
        assert!(!result.matched);
        assert_eq!(result.total_pixels, 8);
        assert_eq!(result.different_pixels, 8);
        assert_eq!(result.mismatch_percentage, 100.0);
        assert!(result.diff_image.is_none());
        assert_eq!(
            result.dimension_mismatch.unwrap(),
            json!({
                "expected": { "width": 4, "height": 2 },
                "actual": { "width": 8, "height": 2 },
            })
        );
    }

    #[test]
    fn test_diff_screenshot_corrupt_capture_is_an_error_not_a_size_mismatch() {
        let corrupted = corrupt_pixels(solid_png(4, 2, [1, 2, 3]));
        let larger = solid_png(8, 2, [1, 2, 3]);

        let Err(err) = diff_screenshot(&corrupted, &larger, 0.1) else {
            panic!("a corrupt baseline must report a decode error");
        };
        assert!(
            err.contains("Failed to decode baseline image"),
            "unexpected error: {err}"
        );

        let Err(err) = diff_screenshot(&larger, &corrupted, 0.1) else {
            panic!("a corrupt current capture must report a decode error");
        };
        assert!(
            err.contains("Failed to decode current image"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_diff_screenshot_marks_changed_pixels_and_dims_the_rest() {
        let before = solid_png(4, 2, [200, 200, 200]);
        let mut after = image::RgbImage::from_pixel(4, 2, image::Rgb([200, 200, 200]));
        after.put_pixel(1, 0, image::Rgb([0, 0, 0]));
        let after = encode_png(&after, image::codecs::png::CompressionType::Default);

        let result = diff_screenshot(&before, &after, 0.1).unwrap();
        assert!(!result.matched);
        assert_eq!(result.total_pixels, 8);
        assert_eq!(result.different_pixels, 1);
        assert!((result.mismatch_percentage - 12.5).abs() < f64::EPSILON);
        assert!(result.dimension_mismatch.is_none());
        let (_, _, pixel_loops) = work(|| diff_screenshot(&before, &after, 0.1).unwrap());
        assert_eq!(pixel_loops, 1, "changed pixels must walk the pixel loop");

        let rendered = image::load_from_memory(result.diff_image.as_ref().unwrap())
            .unwrap()
            .to_rgba8();
        assert_eq!(rendered.dimensions(), (4, 2));
        assert_eq!(rendered.get_pixel(1, 0), &image::Rgba([255, 0, 0, 255]));
        // Unchanged pixels stay visible as the source pixel dimmed to 30 percent.
        assert_eq!(rendered.get_pixel(0, 0), &image::Rgba([60, 60, 60, 255]));
    }

    #[test]
    fn test_diff_screenshot_threshold_keeps_small_changes_matched() {
        let before = solid_png(2, 1, [100, 100, 100]);
        let mut after = image::RgbImage::from_pixel(2, 1, image::Rgb([100, 100, 100]));
        after.put_pixel(0, 0, image::Rgb([120, 100, 100]));
        let after = encode_png(&after, image::codecs::png::CompressionType::Default);

        // A 20 level red shift is 20 / (255 * sqrt(3)) of the full distance, so
        // it stays inside a 0.1 threshold.
        let within = diff_screenshot(&before, &after, 0.1).unwrap();
        assert!(within.matched);
        assert_eq!(within.different_pixels, 0);
        assert!(within.diff_image.is_none());

        let beyond = diff_screenshot(&before, &after, 0.01).unwrap();
        assert!(!beyond.matched);
        assert_eq!(beyond.different_pixels, 1);
    }

    #[test]
    fn test_diff_screenshot_zero_threshold_counts_only_changed_pixels() {
        let before = solid_png(4, 2, [200, 200, 200]);
        let mut after = image::RgbImage::from_pixel(4, 2, image::Rgb([200, 200, 200]));
        after.put_pixel(1, 0, image::Rgb([0, 0, 0]));
        let after = encode_png(&after, image::codecs::png::CompressionType::Default);

        let result = diff_screenshot(&before, &after, 0.0).unwrap();
        assert!(!result.matched);
        assert_eq!(result.different_pixels, 1);
        assert!((result.mismatch_percentage - 12.5).abs() < f64::EPSILON);
    }

    #[test]
    fn test_diff_screenshot_threshold_tie_is_not_a_change() {
        let before = solid_png(1, 1, [0, 0, 0]);
        let after = solid_png(1, 1, [1, 1, 1]);

        // A one level change on three channels is exactly sqrt(3), the distance
        // a 1/255 threshold allows, and the comparison is strict.
        let tie = diff_screenshot(&before, &after, 1.0 / 255.0).unwrap();
        assert!(tie.matched);
        assert_eq!(tie.different_pixels, 0);

        // Just under the tie, the same pixel counts as a change.
        let below = diff_screenshot(&before, &after, 0.0039).unwrap();
        assert!(!below.matched);
        assert_eq!(below.different_pixels, 1);
    }

    #[test]
    fn test_line_hunks_identical_tree_is_empty() {
        let tree = "- button \"Save\" [ref=e1]\n- checkbox \"Agree\" [ref=e2]";
        let hunks = line_hunks(tree, tree);
        assert!(hunks.is_empty());
        assert_eq!(apply_line_hunks(tree, &hunks), tree);
    }

    #[test]
    fn test_line_hunks_empty_and_filled_trees() {
        for (before, after) in [
            ("", "- button \"Save\" [ref=e1]"),
            ("- button \"Save\" [ref=e1]", ""),
            ("", ""),
        ] {
            let hunks = line_hunks(before, after);
            if before == after {
                assert!(hunks.is_empty());
            } else if before.is_empty() {
                assert_eq!(hunks.len(), 1);
                assert_eq!(hunks[0].start_line, 0);
                assert_eq!(hunks[0].delete_count, 1);
                assert_eq!(hunks[0].removed, vec![String::new()]);
                assert_eq!(hunks[0].added, vec![after.to_string()]);
            }
            assert_eq!(apply_line_hunks(before, &hunks), after);
        }
    }

    #[test]
    fn test_line_hunks_trailing_newline_round_trips() {
        for (before, after) in [("a", "a\n"), ("a\n", "a"), ("", "\n"), ("\n", "")] {
            let hunks = line_hunks(before, after);
            assert!(!hunks.is_empty(), "{before:?} -> {after:?}");
            assert_eq!(apply_line_hunks(before, &hunks), after, "{before:?}");
        }
    }

    #[test]
    fn test_line_hunks_single_contiguous_edit() {
        let before = "a\nb\nc\nd";
        let after = "a\nB\nc\nd";
        let hunks = line_hunks(before, after);
        assert_eq!(
            hunks,
            vec![LineHunk {
                start_line: 1,
                delete_count: 1,
                removed: vec!["b".to_string()],
                added: vec!["B".to_string()],
            }]
        );
        assert_eq!(apply_line_hunks(before, &hunks), after);
    }

    #[test]
    fn test_line_hunks_distant_edits_stay_separate() {
        let before = (0..20)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut after_lines: Vec<String> = (0..20).map(|i| format!("line {i}")).collect();
        after_lines[1] = "line 1 changed".to_string();
        after_lines[18] = "line 18 changed".to_string();
        let after = after_lines.join("\n");

        let hunks = line_hunks(&before, &after);
        assert_eq!(hunks.len(), 2);
        assert_eq!(hunks[0].start_line, 1);
        assert_eq!(hunks[1].start_line, 18);
        assert_eq!(apply_line_hunks(&before, &hunks), after);
    }

    #[test]
    fn test_line_hunks_round_trip_varied_edits() {
        let base: Vec<String> = (0..30)
            .map(|i| format!("- row \"Row {i}\" [ref=e{i}]"))
            .collect();
        let mut cases: Vec<(String, String)> = Vec::new();

        let mut inserted_start = base.clone();
        inserted_start.insert(0, "- heading \"New\" [ref=e100]".to_string());
        cases.push((base.join("\n"), inserted_start.join("\n")));

        let mut deleted_start = base.clone();
        deleted_start.remove(0);
        cases.push((base.join("\n"), deleted_start.join("\n")));

        let mut replaced_end = base.clone();
        replaced_end[29] = "- row \"Last\" [ref=e29]".to_string();
        cases.push((base.join("\n"), replaced_end.join("\n")));

        let mut inserted_end = base.clone();
        inserted_end.push("- row \"Extra\" [ref=e101]".to_string());
        cases.push((base.join("\n"), inserted_end.join("\n")));

        let mut deleted_middle = base.clone();
        deleted_middle.remove(15);
        cases.push((base.join("\n"), deleted_middle.join("\n")));

        let mut replaced_middle = base.clone();
        replaced_middle[15] = "- row \"Middle\" [ref=e15] [checked]".to_string();
        cases.push((base.join("\n"), replaced_middle.join("\n")));

        let mut several = base.clone();
        several.remove(2);
        several[9] = "- row \"Nine\" [ref=e9]".to_string();
        several.insert(20, "- row \"Twenty\" [ref=e102]".to_string());
        cases.push((base.join("\n"), several.join("\n")));

        for (before, after) in cases {
            let hunks = line_hunks(&before, &after);
            assert!(!hunks.is_empty());
            assert_eq!(apply_line_hunks(&before, &hunks), after);
            let reserialized: Vec<LineHunk> =
                serde_json::from_value(serde_json::to_value(&hunks).unwrap()).unwrap();
            assert_eq!(reserialized, hunks);
        }
    }

    #[test]
    fn test_line_hunks_bounded_matches_unbounded_for_small_trees() {
        let before = (0..40)
            .map(|i| format!("- row \"Row {i}\" [ref=e{i}]"))
            .collect::<Vec<_>>()
            .join("\n");
        let after = before.replace("Row 7", "Row 7 changed");
        assert_eq!(
            line_hunks_bounded(&before, &after),
            Some(line_hunks(&before, &after))
        );
        assert_eq!(line_hunks_bounded(&before, &before), Some(Vec::new()));
    }

    #[test]
    fn test_line_hunks_bounded_rejects_inputs_past_the_limits() {
        let oversized = "x".repeat(MAX_DELTA_DIFF_BYTES);
        assert_eq!(line_hunks_bounded(&oversized, "after"), None);
        let many_lines = vec!["line"; MAX_DELTA_DIFF_LINES + 1].join("\n");
        assert_eq!(line_hunks_bounded(&many_lines, "after"), None);
    }

    #[test]
    #[ignore]
    fn bench_diff_snapshots_identical_and_changed() {
        use std::hint::black_box;
        use std::time::Instant;

        let identical_a = (0..200)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let identical_b = identical_a.clone();

        let changed_a = identical_a.clone();
        let changed_b = (0..200)
            .map(|i| {
                if i == 123 {
                    format!("line {i} changed")
                } else {
                    format!("line {i}")
                }
            })
            .collect::<Vec<_>>()
            .join("\n");

        // Keep the iteration count high enough to measure, but low enough
        // to avoid long CI times when someone runs `--ignored`.
        let iters = 50_000usize;

        let start = Instant::now();
        let mut acc_changed = 0usize;
        for _ in 0..iters {
            let r = diff_snapshots(black_box(&identical_a), black_box(&identical_b));
            acc_changed ^= r.unchanged;
        }
        let identical_ms = start.elapsed().as_secs_f64() * 1000.0;

        let start = Instant::now();
        let mut acc_changed2 = 0usize;
        for _ in 0..iters {
            let r = diff_snapshots(black_box(&changed_a), black_box(&changed_b));
            acc_changed2 ^= r.additions;
        }
        let changed_ms = start.elapsed().as_secs_f64() * 1000.0;

        // Prevent the compiler from optimizing everything away.
        black_box(acc_changed);
        black_box(acc_changed2);

        println!(
            "bench_diff_snapshots_identical_and_changed: iters={iters} identical_ms={identical_ms:.2} changed_ms={changed_ms:.2}"
        );
    }

    /// A 1280x800 page that compresses like a real screenshot: flat chrome band,
    /// text rows, and a faint gradient over the body.
    fn bench_page(width: u32, height: u32) -> image::RgbImage {
        image::RgbImage::from_fn(width, height, |x, y| {
            if y < 56 {
                image::Rgb([32, 33, 36])
            } else if (y / 24) % 7 == 0 && x > 80 && x < width - 80 {
                image::Rgb([24, 24, 27])
            } else {
                let shade = 240u8.saturating_sub(((x + y) % 17) as u8);
                image::Rgb([shade, shade, shade])
            }
        })
    }

    /// Runs `run` and returns its value with the image decodes and pixel loops it
    /// performed, so a test can assert that a fast path skipped the work.
    fn work<T>(run: impl FnOnce() -> T) -> (T, usize, usize) {
        DECODES.with(|decodes| decodes.set(0));
        PIXEL_LOOPS.with(|loops| loops.set(0));
        let value = run();
        (
            value,
            DECODES.with(std::cell::Cell::get),
            PIXEL_LOOPS.with(std::cell::Cell::get),
        )
    }

    fn encode_png(
        image: &image::RgbImage,
        compression: image::codecs::png::CompressionType,
    ) -> Vec<u8> {
        use image::ImageEncoder;
        let mut buffer = Vec::new();
        image::codecs::png::PngEncoder::new_with_quality(
            &mut buffer,
            compression,
            image::codecs::png::FilterType::NoFilter,
        )
        .write_image(
            image.as_raw(),
            image.width(),
            image.height(),
            image::ExtendedColorType::Rgb8,
        )
        .unwrap();
        buffer
    }

    fn solid_png(width: u32, height: u32, color: [u8; 3]) -> Vec<u8> {
        encode_png(
            &image::RgbImage::from_pixel(width, height, image::Rgb(color)),
            image::codecs::png::CompressionType::Default,
        )
    }

    /// Keeps the header intact and breaks the compressed pixel data, so the
    /// capture is unreadable while its dimensions still parse.
    fn corrupt_pixels(mut png: Vec<u8>) -> Vec<u8> {
        let idat = png
            .windows(4)
            .position(|window| window == b"IDAT")
            .expect("PNG has an IDAT chunk");
        png[idat + 6] ^= 0xff;
        assert!(
            image::load_from_memory(&png).is_err(),
            "corruption must make a full decode fail"
        );
        png
    }

    #[test]
    #[ignore]
    fn bench_diff_screenshot_matched_and_changed() {
        use image::codecs::png::CompressionType;
        use std::hint::black_box;
        use std::time::Instant;

        let page = bench_page(1280, 800);
        let page_png = encode_png(&page, CompressionType::Default);
        let reencoded_png = encode_png(&page, CompressionType::Fast);
        assert_ne!(page_png, reencoded_png);

        let mut changed = page.clone();
        for y in 320..340 {
            for x in 600..640 {
                changed.put_pixel(x, y, image::Rgb([255, 0, 0]));
            }
        }
        let changed_png = encode_png(&changed, CompressionType::Default);
        let shorter_png = encode_png(&bench_page(1280, 720), CompressionType::Default);

        let iters = 20u32;
        for (name, baseline, current) in [
            ("identical bytes", &page_png, &page_png),
            ("same pixels re-encoded", &page_png, &reencoded_png),
            ("0.06% of pixels changed", &page_png, &changed_png),
            ("dimension mismatch", &page_png, &shorter_png),
        ] {
            let start = Instant::now();
            let mut sampled = 0u64;
            for _ in 0..iters {
                let result = diff_screenshot(
                    black_box(baseline.as_slice()),
                    black_box(current.as_slice()),
                    0.1,
                )
                .unwrap();
                sampled ^= result.different_pixels;
            }
            let per_call = start.elapsed().as_secs_f64() * 1000.0 / f64::from(iters);
            black_box(sampled);
            println!(
                "bench_diff_screenshot {name}: {per_call:.3} ms/call ({} KB vs {} KB)",
                baseline.len() / 1024,
                current.len() / 1024
            );
        }
    }
}

/// Remove generated ref annotations for content comparisons across documents.
/// Quoted names are preserved even when they contain text resembling a ref.
pub fn snapshot_comparison_text(tree: &str) -> String {
    let mut output = String::with_capacity(tree.len());
    let mut chars = tree.chars().peekable();
    let mut quoted = false;
    while let Some(ch) = chars.next() {
        if quoted && ch == '\\' {
            output.push(ch);
            if let Some(escaped) = chars.next() {
                output.push(escaped);
            }
            continue;
        }
        if ch == '"' {
            quoted = !quoted;
        }
        if !quoted && ch == '[' && output.ends_with(' ') {
            let mut candidate = chars.clone();
            let mut attributes = String::new();
            while candidate.peek().is_some_and(|ch| !matches!(ch, ']' | '\n')) {
                attributes.push(candidate.next().unwrap());
            }
            if candidate.next() == Some(']') {
                let fields: Vec<&str> = attributes.split(", ").collect();
                let retained: Vec<&str> = fields
                    .iter()
                    .copied()
                    .filter(|field| {
                        !field.strip_prefix("ref=e").is_some_and(|id| {
                            !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())
                        })
                    })
                    .collect();
                if retained.len() != fields.len() {
                    if retained.is_empty() {
                        output.pop();
                    } else {
                        output.push('[');
                        output.push_str(&retained.join(", "));
                        output.push(']');
                    }
                    chars = candidate;
                    continue;
                }
            }
        }
        output.push(ch);
    }
    output
}

#[cfg(test)]
mod durable_ref_diff_tests {
    use super::*;

    #[test]
    fn content_comparison_ignores_only_generated_ref_annotations() {
        let before =
            "- button \"Save [ref=e3]\" [ref=e1]\n- checkbox \"Agree\" [checked=false, ref=e2]";
        let after =
            "- button \"Save [ref=e3]\" [ref=e20]\n- checkbox \"Agree\" [checked=false, ref=e21]";
        let normalized = snapshot_comparison_text(before);
        assert!(normalized.contains("Save [ref=e3]"));
        assert!(normalized.contains("[checked=false]"));
        assert!(!diff_snapshots(&normalized, &snapshot_comparison_text(after)).changed);
        assert!(
            diff_snapshots(
                &normalized,
                &snapshot_comparison_text(&after.replace("Agree", "Agreed"))
            )
            .changed
        );
    }
}
