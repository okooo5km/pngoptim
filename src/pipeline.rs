use image::ImageFormat;
use lcms2::{
    CIExyY, CIExyYTRIPLE, ColorSpaceSignature, Intent, PixelFormat, Profile, Tag, TagSignature,
    ToneCurve, Transform,
};
use std::fs;
use std::io::BufWriter;
use std::io::Cursor;
use std::path::Path;
use std::time::Instant;

use crate::apng::{
    IndexedApngFrame, IndexedApngImage, cautious_frame_trim, decode_apng,
    detect_input_characteristics, encode_apng, encode_indexed_apng, fold_duplicate_frames,
    minimize_frame_rects_checked,
};
use crate::cli::{ApngMode, QualityRange};
use crate::error::AppError;
use crate::palette_quant::{
    ImageAnalysis, IndexedImage, QuantizerSettings, build_histogram_map, finalize_histogram,
    find_best_palette, merge_histogram_maps, quantize_indexed_with_boost, quantizer_settings,
    remap_to_fixed_palette, reposterize_histogram_map, sort_palette_entries,
};
use crate::quality::{
    InternalPixel, QualityMetrics, SRGB_OUTPUT_GAMMA, SpeedSettings, evaluate_quality_against_rgba,
    evaluate_quality_indexed, gamma_lut, mse_to_quality, quality_to_mse,
};

const DEFAULT_MAX_COLORS: usize = 256;

#[derive(Debug, Clone)]
pub struct PipelineOptions {
    pub quality: Option<QualityRange>,
    pub speed: u8,
    pub dither_level: f32,
    /// Let the quantizer modulate dithering strength per region (default path).
    /// Front ends turn this off when the user asks for a specific `--floyd` level.
    pub adaptive_dither: bool,
    pub posterize: Option<u8>,
    pub strip: bool,
    pub skip_if_larger: bool,
    pub no_icc: bool,
    pub apng_mode: ApngMode,
}

impl Default for PipelineOptions {
    fn default() -> Self {
        Self {
            quality: None,
            speed: 4,
            dither_level: 1.0,
            adaptive_dither: true,
            posterize: None,
            strip: false,
            skip_if_larger: false,
            no_icc: false,
            apng_mode: ApngMode::Safe,
        }
    }
}

#[derive(Debug, Clone)]
pub struct PipelineResult {
    pub width: u32,
    pub height: u32,
    pub input_bytes: u64,
    pub output_bytes: u64,
    pub quality_score: u8,
    pub quality_mse: f64,
    pub png_data: Vec<u8>,
    pub metrics: PipelineMetrics,
}

#[derive(Debug, Clone, Copy)]
pub struct PipelineMetrics {
    pub decode_ms: f64,
    pub quantize_ms: f64,
    pub encode_ms: f64,
    pub total_ms: f64,
}

#[derive(Clone, Debug, Default)]
struct PreservedMetadata {
    source_gamma: Option<png::ScaledFloat>,
    source_chromaticities: Option<png::SourceChromaticities>,
    srgb: Option<png::SrgbRenderingIntent>,
    pixel_dims: Option<png::PixelDimensions>,
    icc_profile: Option<Vec<u8>>,
    /// Coding-independent code points (cICP): primaries/transfer/matrix/range.
    /// Not covered by the ICC/gAMA/cHRM normalization path below — cICP is an
    /// independent, coexisting signal (e.g. HDR PQ/HLG transfer characteristics)
    /// that must be preserved verbatim regardless of what happens to ICC/gAMA/cHRM.
    cicp: Option<png::CodingIndependentCodePoints>,
    exif_metadata: Option<Vec<u8>>,
    uncompressed_latin1_text: Vec<png::text_metadata::TEXtChunk>,
    compressed_latin1_text: Vec<png::text_metadata::ZTXtChunk>,
    utf8_text: Vec<png::text_metadata::ITXtChunk>,
}

pub fn process_png_file(
    input: &Path,
    options: PipelineOptions,
) -> Result<PipelineResult, AppError> {
    let input_bytes = fs::read(input).map_err(|e| AppError::io_with_path(input, e))?;
    process_png_bytes(&input_bytes, options)
}

pub fn process_png_bytes(
    input_bytes: &[u8],
    options: PipelineOptions,
) -> Result<PipelineResult, AppError> {
    // Run on a pool worker: the pipeline issues dozens of parallel calls, and
    // each one made from outside the pool is injected and waited for through a
    // lock, which costs milliseconds per small image.
    rayon::scope(|_| process_png_bytes_in_pool(input_bytes, options))
}

fn process_png_bytes_in_pool(
    input_bytes: &[u8],
    options: PipelineOptions,
) -> Result<PipelineResult, AppError> {
    // Try APNG detection first — route animated PNGs to the APNG pipeline
    match decode_apng(input_bytes) {
        Ok(Some(apng)) => return process_apng(input_bytes, apng, &options),
        Ok(None) => {} // static PNG, continue normal flow
        Err(_) => {}   // decode issue, fall through to static path
    }

    let t_total = Instant::now();
    let input_metadata = extract_metadata(input_bytes);
    let mut metadata = if options.strip {
        None
    } else {
        input_metadata.clone()
    };

    let t_decode = Instant::now();
    let mut rgba = image::load_from_memory_with_format(input_bytes, ImageFormat::Png)
        .map_err(|e| AppError::Decode(format!("failed to decode PNG: {e}")))?
        .to_rgba8();
    // HDR guard: a cICP chunk with a PQ (16) or HLG (18) transfer function marks the
    // pixel data as HDR. `normalize_rgba_to_srgb_if_needed` assumes an SDR tone
    // response (it builds an ICC transform straight to sRGB via lcms2), so running
    // it on HDR samples would silently corrupt them — clipping/misinterpreting the
    // PQ/HLG-encoded values as if they were gamma-encoded SDR. We skip normalization
    // whenever cICP says the source is HDR, independent of `--no-icc`, and leave the
    // original iCCP/gAMA/cHRM/cICP chunks untouched so the pixel data and its
    // declared color metadata stay consistent. This is a defensive guard for direct
    // users of pngoptim; Zipic's own pipeline already tone-maps HDR sources upstream
    // before handing pixels to pngoptim (see P0), so no quantization math changes.
    //
    // When cICP is present but declares an SDR transfer function (e.g. sRGB=13,
    // BT.709=1), normalization still runs as before (existing behavior), and cICP is
    // still passed through unchanged in `metadata` below. Note this is technically
    // imprecise if the source's cICP primaries differ from sRGB (rare in practice for
    // SDR PNGs): the pixels get converted to the sRGB gamut but the passed-through
    // cICP chunk keeps describing the original primaries. Fixing that fully would
    // require rewriting cICP to sRGB's code points (1/13/0/1) post-normalization,
    // which is out of scope here — flagged as a TODO.
    let is_hdr_cicp = input_metadata
        .as_ref()
        .and_then(|m| m.cicp)
        .is_some_and(|c| matches!(c.transfer_function, 16 | 18));
    if !options.no_icc && !is_hdr_cicp {
        normalize_rgba_to_srgb_if_needed(
            rgba.as_mut(),
            input_metadata.as_ref(),
            metadata.as_mut(),
        )?;
    }
    // The output is always indexed (an RGB palette), and an iCCP profile must match
    // the image's colour type: a GRAY profile on a palette image is invalid, and
    // decoders such as ImageIO ignore it and read the gray values as sRGB (a Generic
    // Gray / linear gray source visibly changes tone). Swap a GRAY profile that is
    // still headed for the output (`--no-icc`, or normalization skipped) for an RGB
    // profile that renders the same neutrals.
    if let Some(metadata) = metadata.as_mut() {
        replace_gray_icc_for_rgb_output(rgba.as_mut(), metadata);
    }
    let (width, height) = rgba.dimensions();
    let decode_ms = t_decode.elapsed().as_secs_f64() * 1000.0;

    let t_quantize = Instant::now();
    let speed_settings = SpeedSettings::from_speed(options.speed);
    let candidate = select_palette_candidate(
        rgba.as_raw(),
        width as usize,
        height as usize,
        options.quality.as_ref(),
        options.posterize.unwrap_or(0),
        speed_settings,
        options.dither_level,
        options.adaptive_dither,
    );
    let quantize_ms = t_quantize.elapsed().as_secs_f64() * 1000.0;

    if let Some(range) = options.quality.as_ref()
        && candidate.quality.quality_score < range.min
    {
        return Err(AppError::QualityTooLow {
            minimum: range.min,
            actual: candidate.quality.quality_score,
        });
    }

    let t_encode = Instant::now();
    let png_data = encode_indexed_png_to_vec(
        width,
        height,
        &candidate.indexed.indices,
        &candidate.indexed.palette,
        metadata.as_ref(),
        options.strip,
        options.speed,
    )?;
    let encode_ms = t_encode.elapsed().as_secs_f64() * 1000.0;
    if options.skip_if_larger {
        let max_file_size =
            skip_if_larger_max_file_size(input_bytes.len() as u64, candidate.quality.quality_score);
        if (png_data.len() as u64) > max_file_size {
            return Err(AppError::SkipIfLargerRejected {
                input_bytes: input_bytes.len() as u64,
                output_bytes: png_data.len() as u64,
                maximum_file_size: max_file_size,
                quality_score: candidate.quality.quality_score,
            });
        }
    }
    let total_ms = t_total.elapsed().as_secs_f64() * 1000.0;

    Ok(PipelineResult {
        width,
        height,
        input_bytes: input_bytes.len() as u64,
        output_bytes: png_data.len() as u64,
        quality_score: candidate.quality.quality_score,
        quality_mse: candidate.quality.standard_mse,
        png_data,
        metrics: PipelineMetrics {
            decode_ms,
            quantize_ms,
            encode_ms,
            total_ms,
        },
    })
}

fn process_apng(
    input_bytes: &[u8],
    mut apng: crate::apng::ApngImage,
    options: &PipelineOptions,
) -> Result<PipelineResult, AppError> {
    let t_total = Instant::now();
    let width = apng.width;
    let height = apng.height;

    let t_decode = Instant::now();
    // Decode is already done (apng is passed in)
    let decode_ms = t_decode.elapsed().as_secs_f64() * 1000.0;

    if options.strip {
        apng.color_metadata.strip_ancillary();
    }
    // Every encoded APNG is RGB (palette or RGBA), so a gray source's GRAY iCCP is
    // swapped for an equivalent RGB profile, as on the still-image path.
    replace_gray_icc_for_rgb_apng(&mut apng);

    let t_quantize = Instant::now();
    // Detect input characteristics to skip unnecessary re-encoding
    let input_info = detect_input_characteristics(input_bytes);

    let (mut png_data, mut quality_score, mut quality_mse, quantize_ms, encode_ms) =
        if input_info.is_indexed && input_info.has_subrect_frames {
            // Already optimized indexed APNG with sub-rect frames — skip all
            // optimizations and re-encode as is.
            let quantize_ms = t_quantize.elapsed().as_secs_f64() * 1000.0;
            let t_encode = Instant::now();
            let png_data = encode_apng(&apng)?;
            let encode_ms = t_encode.elapsed().as_secs_f64() * 1000.0;
            (png_data, 100, 0.0, quantize_ms, encode_ms)
        } else {
            // H2 lossless optimizations
            fold_duplicate_frames(&mut apng);

            if options.apng_mode == ApngMode::Aggressive && !input_info.is_indexed {
                minimize_frame_rects_checked(&mut apng);
            } else if !input_info.is_indexed {
                // Safe mode: conservative trim only
                cautious_frame_trim(&mut apng);
            }

            // H3: lossy quantization with global shared palette
            let (indexed_apng, quality) = quantize_apng_frames(&apng, options)?;
            let quantize_ms = t_quantize.elapsed().as_secs_f64() * 1000.0;

            // Quality gating
            if let Some(range) = options.quality.as_ref()
                && quality.quality_score < range.min
            {
                return Err(AppError::QualityTooLow {
                    minimum: range.min,
                    actual: quality.quality_score,
                });
            }

            let t_encode = Instant::now();
            let png_data = encode_indexed_apng(&indexed_apng)?;
            let encode_ms = t_encode.elapsed().as_secs_f64() * 1000.0;
            (
                png_data,
                quality.quality_score,
                quality.standard_mse,
                quantize_ms,
                encode_ms,
            )
        };

    // An animation that does not shrink is returned unchanged: the input is a
    // valid APNG at full quality. Tiny or already palette-optimized files grow
    // from the PLTE/tRNS and re-encoding overhead. `--strip` must re-encode to
    // drop metadata, so it keeps the encoded output.
    if !options.strip && png_data.len() >= input_bytes.len() {
        png_data = input_bytes.to_vec();
        quality_score = 100;
        quality_mse = 0.0;
    }

    // skip-if-larger: compare against original input
    if options.skip_if_larger {
        let max_file_size = skip_if_larger_max_file_size(input_bytes.len() as u64, quality_score);
        if (png_data.len() as u64) > max_file_size {
            return Err(AppError::SkipIfLargerRejected {
                input_bytes: input_bytes.len() as u64,
                output_bytes: png_data.len() as u64,
                maximum_file_size: max_file_size,
                quality_score,
            });
        }
    }

    let total_ms = t_total.elapsed().as_secs_f64() * 1000.0;

    Ok(PipelineResult {
        width,
        height,
        input_bytes: input_bytes.len() as u64,
        output_bytes: png_data.len() as u64,
        quality_score,
        quality_mse,
        png_data,
        metrics: PipelineMetrics {
            decode_ms,
            quantize_ms,
            encode_ms,
            total_ms,
        },
    })
}

#[derive(Debug, Clone)]
struct QuantizeCandidate {
    indexed: IndexedImage,
    quality: QualityMetrics,
}

#[derive(Debug, Clone, Copy)]
struct QualityTargets {
    target_mse: f64,
    max_mse: Option<f64>,
    target_mse_is_zero: bool,
    /// Base for the local-shift threshold; see `local_shift_base_mse`.
    local_shift_mse: f64,
}

#[allow(clippy::too_many_arguments)]
fn select_palette_candidate(
    rgba: &[u8],
    width: usize,
    height: usize,
    quality: Option<&QualityRange>,
    output_posterize_bits: u8,
    speed_settings: SpeedSettings,
    dither_level: f32,
    adaptive_dither: bool,
) -> QuantizeCandidate {
    let targets = quality_targets(quality, output_posterize_bits);
    evaluate_candidate(
        rgba,
        width,
        height,
        DEFAULT_MAX_COLORS,
        output_posterize_bits,
        speed_settings,
        targets,
        dither_level,
        adaptive_dither,
    )
}

#[allow(clippy::too_many_arguments)]
fn evaluate_candidate(
    rgba: &[u8],
    width: usize,
    height: usize,
    max_colors: usize,
    output_posterize_bits: u8,
    speed_settings: SpeedSettings,
    quality_targets: QualityTargets,
    dither_level: f32,
    adaptive_dither: bool,
) -> QuantizeCandidate {
    let quantizer = quantizer_settings(
        max_colors,
        speed_settings,
        quality_targets.target_mse,
        quality_targets.max_mse,
        quality_targets.target_mse_is_zero,
        output_posterize_bits,
        dither_level,
        adaptive_dither,
    );
    // Feedback rounds only change histogram weights; the palette-independent
    // per-image maps are built once.
    let analysis = ImageAnalysis::new(rgba, width, height, quantizer);
    let first = evaluate_candidate_once(
        rgba,
        width,
        height,
        quantizer,
        &analysis,
        quality_targets,
        None,
    );
    // A first pass already below the quality floor is rejected by the caller
    // anyway, and re-weighting only trades global error for local error.
    if quality_targets
        .max_mse
        .is_some_and(|max_mse| first.quality.internal_mse > max_mse)
    {
        return first;
    }
    let threshold = local_shift_threshold(quality_targets);
    // Re-weighting trades global error for local error. A wide range's floor
    // is far too low to stop that trade, so there the result may cost at most
    // LOCAL_FEEDBACK_MAX_DROP quality points against the first pass. Rounds
    // accumulate, and one that dips can still lead to a better one, so only
    // the outcome is checked.
    let wide_floor = quality_targets
        .max_mse
        .filter(|&max_mse| quality_targets.local_shift_mse < max_mse)
        .map(|_| {
            let lowest = first
                .quality
                .quality_score
                .saturating_sub(LOCAL_FEEDBACK_MAX_DROP);
            (quality_to_mse(lowest), first.clone())
        });
    let mut best_report =
        local_shift_report(rgba, analysis.pixels(), &first, width, height, threshold);
    let mut best = first;
    let mut boost: Option<Vec<u16>> = None;
    for _ in 0..LOCAL_FEEDBACK_ROUNDS {
        if !best_report.worth_a_pass() {
            break;
        }
        let Some(round_boost) = best_report.boost_map(width, height) else {
            break;
        };
        // Accumulate: re-weighting one region can starve another small
        // colourful region (seen on a real screenshot: restoring a cyan
        // avatar pushed a red close button to brown), so later rounds keep
        // every earlier boost and add the newly failing blocks on top.
        let merged = match boost.take() {
            Some(mut prev) => {
                for (p, b) in prev.iter_mut().zip(&round_boost) {
                    *p = (*p).max(*b);
                }
                prev
            }
            None => round_boost,
        };
        let candidate = evaluate_candidate_once(
            rgba,
            width,
            height,
            quantizer,
            &analysis,
            quality_targets,
            Some(&merged),
        );
        let report = local_shift_report(
            rgba,
            analysis.pixels(),
            &candidate,
            width,
            height,
            threshold,
        );
        boost = Some(merged);
        let meets_floor = quality_targets
            .max_mse
            .is_none_or(|max_mse| candidate.quality.internal_mse <= max_mse);
        if !meets_floor || report.excess >= best_report.excess {
            break;
        }
        best = candidate;
        best_report = report;
    }
    match wide_floor {
        Some((floor, first)) if best.quality.internal_mse > floor => first,
        _ => best,
    }
}

/// Extra quantization passes spent on starved regions.
const LOCAL_FEEDBACK_ROUNDS: usize = 2;
/// Most quality points the feedback passes may give up under a wide range.
const LOCAL_FEEDBACK_MAX_DROP: u8 = 8;

/// Block edge (pixels) for the local-error feedback pass.
const LOCAL_BLOCK: usize = 16;
/// Upper bound for the per-pixel histogram weight multiplier.
const LOCAL_MAX_BOOST: u16 = 64;
/// Histogram weight share the feedback pass aims to give the failing area.
const LOCAL_TARGET_SHARE: f64 = 0.25;

/// Per-block mean-colour shift above which a block counts as "starved".
///
/// The global quality gate averages error over the whole image, so a small
/// region (e.g. a colourful avatar in a mostly gray screenshot) can be mapped
/// onto the dominant grays while the image still passes. Comparing the mean
/// colour of each block before/after remap catches exactly that hue/chroma
/// collapse and is insensitive to dither noise, which averages out.
fn local_shift_threshold(targets: QualityTargets) -> f64 {
    // Whether a colour shift is visible does not depend much on the requested
    // quality, so high-quality requests share one floor instead of demanding
    // near-exact block means (which mostly flags harmless dither bias).
    targets
        .local_shift_mse
        .max(quality_to_mse(LOCAL_SHIFT_FLOOR_QUALITY))
}
const LOCAL_SHIFT_FLOOR_QUALITY: u8 = 80;
/// Minimum area-weighted excess (≈ number of 16×16 blocks whose mean colour
/// is twice over the threshold) before a feedback pass is worth its cost.
const LOCAL_MIN_EXCESS: f64 = 4.0;
/// A single block whose mean colour shift reaches this multiple of the
/// threshold is worth a pass on its own.
const LOCAL_MIN_MAX_RATIO: f64 = 2.0;

struct LocalShiftReport {
    /// Block-grid width.
    columns: usize,
    /// Per-block shift ratio, rounded up (0 = block passes).
    block_boost: Vec<u16>,
    block_pixels: Vec<u32>,
    failing_blocks: usize,
    /// Worst per-block shift / threshold.
    max_ratio: f64,
    /// Sum over failing blocks of (shift / threshold - 1), weighted by area.
    excess: f64,
}

impl LocalShiftReport {
    /// A pass costs a full re-quantization, so it is only spent when the
    /// damage is visible: a sizeable area over the threshold, or at least one
    /// block shifted well past it (e.g. a small saturated button).
    fn worth_a_pass(&self) -> bool {
        self.excess >= LOCAL_MIN_EXCESS || self.max_ratio >= LOCAL_MIN_MAX_RATIO
    }

    fn boost_map(&self, width: usize, height: usize) -> Option<Vec<u16>> {
        let total_blocks = self.block_boost.len();
        // Nothing to fix, or most of the image fails: the global gate already
        // sees that and a re-weighting would just shift error around.
        if self.failing_blocks == 0 || self.failing_blocks * 2 > total_blocks {
            return None;
        }
        // Failing blocks are usually a tiny fraction of the image, so a boost
        // derived from the shift alone barely moves the palette search. Scale
        // it so the failing area holds roughly LOCAL_TARGET_SHARE of the
        // histogram weight, then let the per-block shift ratio refine it.
        let failing_pixels: usize = self
            .block_boost
            .iter()
            .zip(&self.block_pixels)
            .filter(|(b, _)| **b > 0)
            .map(|(_, n)| *n as usize)
            .sum();
        let fraction = failing_pixels as f64 / (width * height) as f64;
        let area_boost = (LOCAL_TARGET_SHARE * (1.0 - fraction)
            / ((1.0 - LOCAL_TARGET_SHARE) * fraction))
            .max(1.0);
        let mut boost = vec![1u16; width * height];
        for y in 0..height {
            let row = (y / LOCAL_BLOCK) * self.columns;
            for x in 0..width {
                let ratio = self.block_boost[row + x / LOCAL_BLOCK];
                if ratio > 0 {
                    let b = area_boost * f64::from(ratio).sqrt();
                    boost[y * width + x] = (b.round() as u16).clamp(2, LOCAL_MAX_BOOST);
                }
            }
        }
        Some(boost)
    }
}

fn local_shift_report(
    rgba: &[u8],
    pixels: Option<&[InternalPixel]>,
    candidate: &QuantizeCandidate,
    width: usize,
    height: usize,
    threshold: f64,
) -> LocalShiftReport {
    use rayon::prelude::*;
    let columns = width.div_ceil(LOCAL_BLOCK);
    let rows = height.div_ceil(LOCAL_BLOCK);
    let lut = gamma_lut(SRGB_OUTPUT_GAMMA);
    let palette: Vec<InternalPixel> = candidate
        .indexed
        .palette
        .iter()
        .map(|c| InternalPixel::from_rgba(&lut, c))
        .collect();
    let mut src_sum = vec![[0f64; 4]; columns * rows];
    let mut dst_sum = vec![[0f64; 4]; columns * rows];
    let mut counts = vec![0u32; columns * rows];
    // One block row per task; each block still sums its pixels in raster order.
    src_sum
        .par_chunks_mut(columns)
        .zip(dst_sum.par_chunks_mut(columns))
        .zip(counts.par_chunks_mut(columns))
        .enumerate()
        .for_each(|(block_row, ((src_sum, dst_sum), counts))| {
            let y0 = block_row * LOCAL_BLOCK;
            for y in y0..(y0 + LOCAL_BLOCK).min(height) {
                for x in 0..width {
                    let i = y * width + x;
                    let block = x / LOCAL_BLOCK;
                    let s = match pixels {
                        Some(pixels) => pixels[i],
                        None => InternalPixel::from_rgba(&lut, &rgba[i * 4..i * 4 + 4]),
                    };
                    let d = palette[candidate.indexed.indices[i] as usize];
                    let ss = &mut src_sum[block];
                    ss[0] += f64::from(s.a);
                    ss[1] += f64::from(s.r);
                    ss[2] += f64::from(s.g);
                    ss[3] += f64::from(s.b);
                    let ds = &mut dst_sum[block];
                    ds[0] += f64::from(d.a);
                    ds[1] += f64::from(d.r);
                    ds[2] += f64::from(d.g);
                    ds[3] += f64::from(d.b);
                    counts[block] += 1;
                }
            }
        });
    let mut block_boost = vec![0u16; columns * rows];
    let mut failing_blocks = 0usize;
    let mut excess = 0.0f64;
    let mut max_ratio = 0.0f64;
    for block in 0..columns * rows {
        let n = f64::from(counts[block].max(1));
        let mean = |v: &[f64; 4]| InternalPixel {
            a: (v[0] / n) as f32,
            r: (v[1] / n) as f32,
            g: (v[2] / n) as f32,
            b: (v[3] / n) as f32,
        };
        let shift = f64::from(mean(&src_sum[block]).diff(mean(&dst_sum[block])));
        max_ratio = max_ratio.max(shift / threshold);
        if shift > threshold {
            let ratio = shift / threshold;
            failing_blocks += 1;
            excess += (ratio - 1.0) * n / (LOCAL_BLOCK * LOCAL_BLOCK) as f64;
            block_boost[block] = (ratio.ceil() as u16).clamp(2, LOCAL_MAX_BOOST);
        }
    }
    LocalShiftReport {
        columns,
        block_boost,
        block_pixels: counts,
        failing_blocks,
        max_ratio,
        excess,
    }
}

#[allow(clippy::too_many_arguments)]
fn evaluate_candidate_once(
    rgba: &[u8],
    width: usize,
    height: usize,
    quantizer: QuantizerSettings,
    analysis: &ImageAnalysis,
    quality_targets: QualityTargets,
    importance_boost: Option<&[u16]>,
) -> QuantizeCandidate {
    let (candidate, used_photo_palette) =
        quantize_and_measure(rgba, width, height, quantizer, analysis, importance_boost);
    // The photo palette (Oklab) is checked against the error bounds before
    // remap, but dithering can still push a borderline result under the
    // requested minimum. The default palette then gets its own chance, so
    // `--quality min` passes whenever it did without the photo palette. A
    // result several quality points short would miss with either palette
    // (they differ by about one point), so it is not re-run.
    if used_photo_palette
        && let Some(max_mse) = quality_targets.max_mse
        && candidate.quality.internal_mse > max_mse
        && candidate
            .quality
            .quality_score
            .saturating_add(PHOTO_FALLBACK_MAX_SHORTFALL)
            >= mse_to_quality(max_mse)
    {
        let fallback = QuantizerSettings {
            photo_palette: false,
            ..quantizer
        };
        let (retry, _) =
            quantize_and_measure(rgba, width, height, fallback, analysis, importance_boost);
        if retry.quality.internal_mse < candidate.quality.internal_mse {
            return retry;
        }
    }
    candidate
}

/// Quality points below `--quality` min within which a photo-palette result
/// is re-quantized with the default palette.
const PHOTO_FALLBACK_MAX_SHORTFALL: u8 = 3;

fn quantize_and_measure(
    rgba: &[u8],
    width: usize,
    height: usize,
    quantizer: QuantizerSettings,
    analysis: &ImageAnalysis,
    importance_boost: Option<&[u16]>,
) -> (QuantizeCandidate, bool) {
    let (indexed, used_photo_palette) = quantize_indexed_with_boost(
        rgba,
        width,
        height,
        quantizer,
        importance_boost,
        Some(analysis),
    );
    let quality =
        evaluate_quality_indexed(rgba, analysis.pixels(), &indexed.indices, &indexed.palette);
    (QuantizeCandidate { indexed, quality }, used_photo_palette)
}

fn quantize_apng_frames(
    apng: &crate::apng::ApngImage,
    options: &PipelineOptions,
) -> Result<(IndexedApngImage, QualityMetrics), AppError> {
    let speed_settings = SpeedSettings::from_speed(options.speed);
    let output_posterize_bits = options.posterize.unwrap_or(0);
    let targets = quality_targets(options.quality.as_ref(), output_posterize_bits);
    let quantizer = quantizer_settings(
        DEFAULT_MAX_COLORS,
        speed_settings,
        targets.target_mse,
        targets.max_mse,
        targets.target_mse_is_zero,
        output_posterize_bits,
        options.dither_level,
        options.adaptive_dither,
    );
    let gamma = gamma_lut(SRGB_OUTPUT_GAMMA);

    // Step 1: Build per-frame histograms and merge into a global one
    let mut global_map = build_histogram_map(&apng.frames[0].rgba, None);
    for frame in &apng.frames[1..] {
        let frame_map = build_histogram_map(&frame.rgba, None);
        merge_histogram_maps(&mut global_map, frame_map);
    }
    if let Some(default_image) = &apng.default_image {
        let default_map = build_histogram_map(&default_image.rgba, None);
        merge_histogram_maps(&mut global_map, default_map);
    }

    // Step 2: Reposterize if needed and finalize histogram
    let requested_bits = speed_settings.input_posterize_bits.min(3);
    if requested_bits > 0 {
        reposterize_histogram_map(&mut global_map, requested_bits);
    }
    if global_map.len() > speed_settings.max_histogram_entries as usize {
        let bits = requested_bits + 1;
        if bits <= 3 {
            reposterize_histogram_map(&mut global_map, bits);
        }
    }
    let histogram = finalize_histogram(global_map, &gamma);

    // Step 3: Find best palette and sort.
    // If any frame uses Over blend, reserve one transparent slot up front so
    // background-aware dithering can map unchanged pixels to transparency
    // without evicting a real color after quantization.
    let reserve_transparent = apng
        .frames
        .iter()
        .any(|frame| frame.blend_op == png::BlendOp::Over)
        && quantizer.max_colors > 2;
    let palette_settings = if reserve_transparent {
        crate::palette_quant::QuantizerSettings {
            max_colors: quantizer.max_colors - 1,
            ..quantizer
        }
    } else {
        quantizer
    };
    let (mut palette, _palette_error) = find_best_palette(&histogram, palette_settings);
    if palette.is_empty() {
        palette = vec![crate::palette_quant::PaletteEntry {
            color: InternalPixel::default(),
            popularity: 0.0,
        }];
    }
    sort_palette_entries(&mut palette);

    // Append the reserved transparent entry after sorting so remap can locate it
    // without sacrificing a real palette color.
    if reserve_transparent && !palette.iter().any(|e| e.color.is_fully_transparent()) {
        palette.push(crate::palette_quant::PaletteEntry {
            color: InternalPixel::default(),
            popularity: 0.0,
        });
    }

    let global_palette: Vec<(InternalPixel, [u8; 4])> = palette
        .iter()
        .map(|entry| (entry.color, entry.color.to_rgba(SRGB_OUTPUT_GAMMA)))
        .collect();
    let global_rgba_palette: Vec<[u8; 4]> = global_palette.iter().map(|e| e.1).collect();

    // Step 4: Remap each frame independently using the fixed global palette.
    // Uses remap_to_fixed_palette() which does NOT run k-means feedback or
    // reorder the palette, so indices directly reference the global palette.
    //
    // Background-aware dithering: maintain a canvas tracking the screen state before
    // each frame is blended. Pixels matching the background are mapped to transparent,
    // eliminating pixel churn and improving frame differencing in GIF/APNG.
    let mut indexed_frames = Vec::with_capacity(apng.frames.len());
    let mut worst_quality = QualityMetrics {
        internal_mse: 0.0,
        standard_mse: 0.0,
        quality_score: 100,
    };

    let canvas_len = crate::apng::rgba_len(apng.width, apng.height)?;
    let mut bg_canvas = vec![0u8; canvas_len];
    let mut saved_before_previous: Option<Vec<u8>> = None;

    for (i, frame) in apng.frames.iter().enumerate() {
        let fw = frame.width as usize;
        let fh = frame.height as usize;

        // Apply previous frame's disposal to get screen state before current frame
        if i > 0 {
            let prev = &apng.frames[i - 1];
            match crate::apng::effective_dispose(prev, i - 1) {
                png::DisposeOp::None => {}
                png::DisposeOp::Background => {
                    crate::apng::clear_region(
                        &mut bg_canvas,
                        apng.width,
                        prev.x_offset,
                        prev.y_offset,
                        prev.width,
                        prev.height,
                    )?;
                }
                png::DisposeOp::Previous => {
                    if let Some(saved) = saved_before_previous.take() {
                        bg_canvas = saved;
                    } else {
                        crate::apng::clear_region(
                            &mut bg_canvas,
                            apng.width,
                            prev.x_offset,
                            prev.y_offset,
                            prev.width,
                            prev.height,
                        )?;
                    }
                }
            }
        }

        // bg_canvas is the screen state before current frame is blended.
        // Extract the sub-rect matching this frame's region as the background.
        let bg_subrect = crate::apng::extract_subrect_rgba(
            &bg_canvas,
            apng.width,
            frame.x_offset,
            frame.y_offset,
            frame.width,
            frame.height,
        );
        let bg_pixels: Vec<InternalPixel> = bg_subrect
            .as_chunks::<4>()
            .0
            .iter()
            .map(|px| InternalPixel::from_rgba(&gamma, px))
            .collect();

        // Only pass background for Over-blend frames. With Source blend,
        // transparent pixels mean "clear to transparent" (not "keep background"),
        // so background-aware dithering would break the composited output.
        let bg_ref = if frame.blend_op == png::BlendOp::Over {
            Some(bg_pixels.as_slice())
        } else {
            None
        };

        let indices =
            remap_to_fixed_palette(&frame.rgba, fw, fh, &global_palette, quantizer, bg_ref);

        // Quality evaluation using global palette (matches actual output)
        let remapped_rgba = remapped_rgba_from_indices(&indices, &global_rgba_palette);
        let frame_quality = if fw > 0 && fh > 0 && bg_ref.is_some() {
            // Background-aware remap turns pixels that match the canvas into
            // transparency, so judge what is shown: both blended over the canvas.
            let shown = |rgba: &[u8]| {
                let mut out = bg_subrect.clone();
                for (dst, src) in out
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .zip(rgba.as_chunks::<4>().0)
                {
                    crate::apng::blend_over(dst, src);
                }
                out
            };
            evaluate_quality_against_rgba(&shown(&frame.rgba), &shown(&remapped_rgba))
        } else if fw > 0 && fh > 0 {
            evaluate_quality_against_rgba(&frame.rgba, &remapped_rgba)
        } else {
            QualityMetrics {
                internal_mse: 0.0,
                standard_mse: 0.0,
                quality_score: 100,
            }
        };
        if frame_quality.quality_score < worst_quality.quality_score {
            worst_quality = frame_quality;
        }

        // Save canvas state before blending (for DisposeOp::Previous)
        if crate::apng::effective_dispose(frame, i) == png::DisposeOp::Previous {
            saved_before_previous = Some(bg_canvas.clone());
        } else {
            saved_before_previous = None;
        }
        // Blend original (pre-quantization) frame onto canvas for next iteration
        crate::apng::blend_frame(&mut bg_canvas, apng.width, frame)?;

        indexed_frames.push(IndexedApngFrame {
            width: frame.width,
            height: frame.height,
            x_offset: frame.x_offset,
            y_offset: frame.y_offset,
            delay_num: frame.delay_num,
            delay_den: frame.delay_den,
            dispose_op: frame.dispose_op,
            blend_op: frame.blend_op,
            indices,
        });
    }

    // Step 5: Remap default image if present
    let default_image_indices = if let Some(default_image) = &apng.default_image {
        let dw = apng.width as usize;
        let dh = apng.height as usize;
        Some(remap_to_fixed_palette(
            &default_image.rgba,
            dw,
            dh,
            &global_palette,
            quantizer,
            None,
        ))
    } else {
        None
    };

    let indexed_apng = IndexedApngImage {
        width: apng.width,
        height: apng.height,
        num_plays: apng.num_plays,
        palette: global_rgba_palette,
        default_image_indices,
        frames: indexed_frames,
        color_metadata: apng.color_metadata.clone(),
    };

    Ok((indexed_apng, worst_quality))
}

fn quality_targets(quality: Option<&QualityRange>, output_posterize_bits: u8) -> QualityTargets {
    let _ = output_posterize_bits;
    let max_mse = quality.map(|range| quality_to_mse(range.min));
    let target_mse_is_zero = quality.is_none();
    let target_mse = quality.map_or(0.0, |range| quality_to_mse(range.max));
    let local_shift_mse = quality.map_or(0.0, local_shift_base_mse);

    QualityTargets {
        target_mse,
        max_mse,
        target_mse_is_zero,
        local_shift_mse,
    }
}

/// The local-shift pass keys off the floor, but never one more than
/// `LOCAL_SHIFT_SPAN` below the target: a wide range such as `0-39` would
/// otherwise map to an effectively infinite MSE and switch the pass off,
/// while a threshold right at the target flags so many blocks that the
/// boost spreads too thin to rescue the smallest ones.
fn local_shift_base_mse(range: &QualityRange) -> f64 {
    quality_to_mse(range.min.max(range.max.saturating_sub(LOCAL_SHIFT_SPAN)))
}
const LOCAL_SHIFT_SPAN: u8 = 4;

fn remapped_rgba_from_indices(indices: &[u8], palette: &[[u8; 4]]) -> Vec<u8> {
    let mut out = Vec::with_capacity(indices.len() * 4);
    for &idx in indices {
        let px = palette[idx as usize];
        out.extend_from_slice(&px);
    }
    out
}

fn skip_if_larger_max_file_size(input_bytes: u64, quality_score: u8) -> u64 {
    if input_bytes == 0 {
        return 0;
    }

    let quality = f64::from(quality_score) / 100.0;
    let expected_reduced_size = quality.powf(1.5).max(0.5);
    ((input_bytes.saturating_sub(1)) as f64 * expected_reduced_size).floor() as u64
}

pub fn write_output_file(path: &Path, png_data: &[u8], force: bool) -> Result<(), AppError> {
    if path.exists() && !force {
        return Err(AppError::Arg(format!(
            "output already exists: {} (pass --force to overwrite)",
            path.display()
        )));
    }

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| AppError::io_with_path(parent, e))?;
    }

    let file = fs::File::create(path).map_err(|e| AppError::io_with_path(path, e))?;
    let mut writer = BufWriter::new(file);
    std::io::Write::write_all(&mut writer, png_data)
        .map_err(|e| AppError::io_with_path(path, e))?;
    Ok(())
}

fn encode_indexed_png_to_vec(
    width: u32,
    height: u32,
    indices: &[u8],
    palette_rgba: &[[u8; 4]],
    metadata: Option<&PreservedMetadata>,
    strip: bool,
    speed: u8,
) -> Result<Vec<u8>, AppError> {
    let bit_depth = indexed_bit_depth(palette_rgba.len());
    let packed = filtered_indexed_rows(indices, width, height, bit_depth)?;

    let (bit_depth, idat) = if speed >= 10 {
        (bit_depth, zlib_rs_compress(&packed.0, 1, 8)?)
    } else if speed > LIBDEFLATE_MAX_SPEED {
        // Speed 8-9: zlib-rs level 9, trying mem_level 5 and 8 in parallel. mem_level=5
        // often wins for small palettes / repetitive data, 8 for larger varied images.
        let (ml5, ml8) = rayon::join(
            || zlib_rs_compress(&packed.0, 9, 5),
            || zlib_rs_compress(&packed.0, 9, 8),
        );
        let (ml5, ml8) = (ml5?, ml8?);
        (bit_depth, if ml5.len() <= ml8.len() { ml5 } else { ml8 })
    } else if bit_depth == png::BitDepth::Eight {
        (bit_depth, compress_idat(&packed.0, packed.1))
    } else {
        // Sub-byte packing splits pixel runs across byte boundaries, which hurts
        // deflate's byte-level matching: storing <=16-color images at 8 bits per index
        // is smaller for most of them (5-13% on icons). A fast probe of both picks the
        // layout, so only one is compressed for real.
        let unpacked = filtered_indexed_rows(indices, width, height, png::BitDepth::Eight)?;
        let (packed_probe, unpacked_probe) = rayon::join(
            || crate::deflate::probe_size(&packed.0),
            || crate::deflate::probe_size(&unpacked.0),
        );
        if unpacked_probe < packed_probe {
            let idat =
                crate::deflate::zlib_compress_idat_probed(&unpacked.0, unpacked.1, unpacked_probe);
            (png::BitDepth::Eight, idat)
        } else {
            let idat = crate::deflate::zlib_compress_idat_probed(&packed.0, packed.1, packed_probe);
            (bit_depth, idat)
        }
    };

    Ok(assemble_indexed_png(
        width,
        height,
        bit_depth,
        &idat,
        palette_rgba,
        metadata,
        strip,
    ))
}

/// Pack indices at `bit_depth` and prepend a filter byte to every row.
/// Returns the filtered data and its row length (including the filter byte).
///
/// Always uses filter type None: per-row adaptive filters (MinSum/Entropy/BigEnt)
/// make palette indices 15-28% larger, and fixed Sub/Up/Paeth never beat None on our
/// outputs.
fn filtered_indexed_rows(
    indices: &[u8],
    width: u32,
    height: u32,
    bit_depth: png::BitDepth,
) -> Result<(Vec<u8>, usize), AppError> {
    let packed_indices = pack_indices_by_bit_depth(indices, width, height, bit_depth)?;
    let row_bytes = row_byte_count(width, bit_depth);
    if packed_indices.len() != row_bytes * height as usize {
        return Err(AppError::Encode(format!(
            "packed data length mismatch: expected={}, actual={}",
            row_bytes * height as usize,
            packed_indices.len()
        )));
    }
    let mut filtered = Vec::with_capacity((row_bytes + 1) * height as usize);
    for row in packed_indices.chunks(row_bytes) {
        filtered.push(0u8); // NoFilter
        filtered.extend_from_slice(row);
    }
    Ok((filtered, row_bytes + 1))
}

/// Highest `--speed` that still compresses IDAT with libdeflate.
const LIBDEFLATE_MAX_SPEED: u8 = 7;

/// libdeflate level 10-12 by size (see `deflate::zlib_compress_idat`): 4-8% smaller
/// IDAT than zlib level 9 on palette indices. Chunked and parallel.
fn compress_idat(filtered: &[u8], row_len: usize) -> Vec<u8> {
    crate::deflate::zlib_compress_idat(filtered, row_len)
}

/// zlib-rs compression (speed >= 8).
fn zlib_rs_compress(filtered: &[u8], level: i32, mem_level: i32) -> Result<Vec<u8>, AppError> {
    let config = zlib_rs::DeflateConfig {
        level,
        mem_level,
        ..zlib_rs::DeflateConfig::default()
    };
    let mut compressed = vec![0u8; zlib_rs::compress_bound(filtered.len())];
    let (compressed_data, rc) = zlib_rs::compress_slice(&mut compressed, filtered, config);
    if rc != zlib_rs::ReturnCode::Ok {
        return Err(AppError::Encode(format!("zlib compression failed: {rc:?}")));
    }
    let len = compressed_data.len();
    compressed.truncate(len);
    Ok(compressed)
}

// ── Hand-written PNG encoder (IDAT via libdeflate, see `deflate.rs`) ──

const PNG_SIGNATURE: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];

pub(crate) fn write_png_chunk(out: &mut Vec<u8>, chunk_type: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(chunk_type);
    out.extend_from_slice(data);
    let mut crc = crc32fast::Hasher::new();
    crc.update(chunk_type);
    crc.update(data);
    out.extend_from_slice(&crc.finalize().to_be_bytes());
}

fn assemble_indexed_png(
    width: u32,
    height: u32,
    bit_depth: png::BitDepth,
    idat: &[u8],
    palette_rgba: &[[u8; 4]],
    metadata: Option<&PreservedMetadata>,
    strip: bool,
) -> Vec<u8> {
    let compressed_len = idat.len();

    // Estimate output size and allocate
    let est_size = 8 + 25 + 12 + palette_rgba.len() * 3 + 12 + compressed_len + 12 + 256;
    let mut out = Vec::with_capacity(est_size);

    // PNG signature
    out.extend_from_slice(&PNG_SIGNATURE);

    // IHDR
    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8] = bit_depth as u8;
    ihdr[9] = 3; // ColorType::Indexed
    // compression=0, filter=0, interlace=0
    write_png_chunk(&mut out, b"IHDR", &ihdr);

    // Metadata chunks (only if not stripped)
    if !strip && let Some(meta) = metadata {
        // cICP — must precede PLTE and IDAT (spec-enforced by decoders, including
        // the `png` crate we use for reading). Written first among metadata chunks
        // so a future chunk insertion never accidentally lands it after PLTE.
        if let Some(cicp) = meta.cicp {
            let data = [
                cicp.color_primaries,
                cicp.transfer_function,
                cicp.matrix_coefficients,
                cicp.is_video_full_range_image as u8,
            ];
            write_png_chunk(&mut out, b"cICP", &data);
        }

        // pHYs
        if let Some(pd) = meta.pixel_dims {
            let mut phys = [0u8; 9];
            phys[0..4].copy_from_slice(&pd.xppu.to_be_bytes());
            phys[4..8].copy_from_slice(&pd.yppu.to_be_bytes());
            phys[8] = match pd.unit {
                png::Unit::Meter => 1,
                png::Unit::Unspecified => 0,
            };
            write_png_chunk(&mut out, b"pHYs", &phys);
        }

        // Color space: sRGB takes precedence, otherwise gAMA/cHRM/iCCP
        if let Some(srgb) = meta.srgb {
            // sRGB chunk (1 byte: rendering intent)
            write_png_chunk(&mut out, b"sRGB", &[srgb as u8]);
            // When sRGB is set, omit gAMA and cHRM — they're implied by sRGB
            // and pngquant does the same. This saves ~20 bytes.
        } else {
            if let Some(gamma) = meta.source_gamma {
                // PNG spec: gAMA is a 4-byte big-endian *unsigned integer*, the gamma
                // value scaled by 100000 (`ScaledFloat::into_scaled`) — not the raw
                // IEEE754 float bit pattern (`into_value().to_be_bytes()`, which was
                // the bug here: dead code until gAMA/cHRM passthrough started working,
                // since `source_gamma`/`source_chromaticities` used to always be
                // `None` after a decode).
                write_png_chunk(&mut out, b"gAMA", &gamma.into_scaled().to_be_bytes());
            }
            if let Some(chrm) = meta.source_chromaticities {
                let mut data = [0u8; 32];
                data[0..4].copy_from_slice(&chrm.white.0.into_scaled().to_be_bytes());
                data[4..8].copy_from_slice(&chrm.white.1.into_scaled().to_be_bytes());
                data[8..12].copy_from_slice(&chrm.red.0.into_scaled().to_be_bytes());
                data[12..16].copy_from_slice(&chrm.red.1.into_scaled().to_be_bytes());
                data[16..20].copy_from_slice(&chrm.green.0.into_scaled().to_be_bytes());
                data[20..24].copy_from_slice(&chrm.green.1.into_scaled().to_be_bytes());
                data[24..28].copy_from_slice(&chrm.blue.0.into_scaled().to_be_bytes());
                data[28..32].copy_from_slice(&chrm.blue.1.into_scaled().to_be_bytes());
                write_png_chunk(&mut out, b"cHRM", &data);
            }
            if let Some(icc) = &meta.icc_profile {
                // iCCP: profile_name + null + compression_method(0) + compressed_profile
                let name = b"_\0\0"; // name "_", null, compression method 0
                let mut iccp_data = Vec::with_capacity(name.len() + icc.len());
                iccp_data.extend_from_slice(name);
                let mut icc_compressed = vec![0u8; zlib_rs::compress_bound(icc.len())];
                let (icc_out, _) = zlib_rs::compress_slice(
                    &mut icc_compressed,
                    icc,
                    zlib_rs::DeflateConfig::default(),
                );
                iccp_data.extend_from_slice(icc_out);
                write_png_chunk(&mut out, b"iCCP", &iccp_data);
            }
        }

        // eXIf
        if let Some(exif) = &meta.exif_metadata {
            write_png_chunk(&mut out, b"eXIf", exif);
        }
    }

    // PLTE
    let plte_data: Vec<u8> = palette_rgba
        .iter()
        .flat_map(|v| [v[0], v[1], v[2]])
        .collect();
    write_png_chunk(&mut out, b"PLTE", &plte_data);

    // tRNS (only if any non-opaque entries)
    if let Some(last_non_opaque) = palette_rgba.iter().rposition(|v| v[3] < 255) {
        let trns: Vec<u8> = palette_rgba
            .iter()
            .take(last_non_opaque + 1)
            .map(|v| v[3])
            .collect();
        write_png_chunk(&mut out, b"tRNS", &trns);
    }

    // Text chunks (before IDAT, per PNG spec recommendation)
    if !strip && let Some(meta) = metadata {
        use png::text_metadata::EncodableTextChunk;
        let mut text_buf = Vec::new();
        for chunk in &meta.uncompressed_latin1_text {
            text_buf.clear();
            if chunk.encode(&mut text_buf).is_ok() {
                out.extend_from_slice(&text_buf);
            }
        }
        for chunk in &meta.compressed_latin1_text {
            text_buf.clear();
            if chunk.encode(&mut text_buf).is_ok() {
                out.extend_from_slice(&text_buf);
            }
        }
        for chunk in &meta.utf8_text {
            text_buf.clear();
            if chunk.encode(&mut text_buf).is_ok() {
                out.extend_from_slice(&text_buf);
            }
        }
    }

    // IDAT (split into max 2GB chunks per PNG spec, but typically one chunk suffices)
    const MAX_IDAT_LEN: usize = (u32::MAX >> 1) as usize;
    for chunk in idat.chunks(MAX_IDAT_LEN) {
        write_png_chunk(&mut out, b"IDAT", chunk);
    }

    // IEND
    write_png_chunk(&mut out, b"IEND", &[]);

    out
}

fn row_byte_count(width: u32, bit_depth: png::BitDepth) -> usize {
    let bits_per_pixel = match bit_depth {
        png::BitDepth::One => 1usize,
        png::BitDepth::Two => 2,
        png::BitDepth::Four => 4,
        png::BitDepth::Eight => 8,
        png::BitDepth::Sixteen => 16,
    };
    (width as usize * bits_per_pixel).div_ceil(8)
}

fn indexed_bit_depth(palette_len: usize) -> png::BitDepth {
    match palette_len {
        0..=2 => png::BitDepth::One,
        3..=4 => png::BitDepth::Two,
        5..=16 => png::BitDepth::Four,
        _ => png::BitDepth::Eight,
    }
}

fn pack_indices_by_bit_depth(
    indices: &[u8],
    width: u32,
    height: u32,
    bit_depth: png::BitDepth,
) -> Result<Vec<u8>, AppError> {
    let pixel_count = (width as usize).saturating_mul(height as usize);
    if indices.len() != pixel_count {
        return Err(AppError::Encode(format!(
            "indexed data length mismatch: expected={pixel_count}, actual={}",
            indices.len()
        )));
    }

    let bits_per_index = match bit_depth {
        png::BitDepth::One => 1usize,
        png::BitDepth::Two => 2usize,
        png::BitDepth::Four => 4usize,
        png::BitDepth::Eight => 8usize,
        png::BitDepth::Sixteen => {
            return Err(AppError::Encode(
                "indexed PNG does not support 16-bit palette indices".to_string(),
            ));
        }
    };

    if bits_per_index == 8 {
        return Ok(indices.to_vec());
    }

    let width_usize = width as usize;
    let max_index = ((1u16 << bits_per_index) - 1) as u8;
    let mut out = Vec::with_capacity((pixel_count * bits_per_index).div_ceil(8));

    for row in 0..height as usize {
        let row_start = row * width_usize;
        let row_end = row_start + width_usize;
        let row_pixels = &indices[row_start..row_end];
        let mut acc = 0u8;
        let mut used_bits = 0usize;

        for &idx in row_pixels {
            if idx > max_index {
                return Err(AppError::Encode(format!(
                    "palette index out of range for {bits_per_index}-bit mode: {idx}"
                )));
            }
            let shift = 8usize - used_bits - bits_per_index;
            acc |= idx << shift;
            used_bits += bits_per_index;
            if used_bits == 8 {
                out.push(acc);
                acc = 0;
                used_bits = 0;
            }
        }

        if used_bits > 0 {
            out.push(acc);
        }
    }

    Ok(out)
}

fn extract_metadata(input_bytes: &[u8]) -> Option<PreservedMetadata> {
    let decoder = png::Decoder::new(Cursor::new(input_bytes));
    let reader = decoder.read_info().ok()?;
    let info = reader.info();

    Some(PreservedMetadata {
        // `Info::source_gamma`/`source_chromaticities` are write-only fields the `png`
        // crate's *encoder* uses to serialize gAMA/cHRM — the decoder never populates
        // them (confirmed against png 0.18.1's decoder). On decode, the parsed chunk
        // values live in `gama_chunk`/`chrm_chunk` instead; we read those here and
        // feed them back into the encoder-facing `source_gamma`/`source_chromaticities`
        // fields on write, mirroring `apng::decode_apng`.
        source_gamma: info.gama_chunk,
        source_chromaticities: info.chrm_chunk,
        srgb: info.srgb,
        pixel_dims: info.pixel_dims,
        icc_profile: info.icc_profile.as_ref().map(|v| v.as_ref().to_vec()),
        cicp: info.coding_independent_code_points,
        exif_metadata: info.exif_metadata.as_ref().map(|v| v.as_ref().to_vec()),
        uncompressed_latin1_text: info.uncompressed_latin1_text.clone(),
        compressed_latin1_text: info.compressed_latin1_text.clone(),
        utf8_text: info.utf8_text.clone(),
    })
}

fn normalize_rgba_to_srgb_if_needed(
    rgba: &mut [u8],
    input_metadata: Option<&PreservedMetadata>,
    output_metadata: Option<&mut PreservedMetadata>,
) -> Result<(), AppError> {
    let Some(input_metadata) = input_metadata else {
        return Ok(());
    };

    if let Some(icc_profile) = input_metadata.icc_profile.as_deref() {
        let Ok(input_profile) = Profile::new_icc(icc_profile) else {
            return Ok(());
        };
        return normalize_rgba_with_profile(rgba, &input_profile, output_metadata);
    }

    let Some(source_gamma) = input_metadata.source_gamma else {
        return Ok(());
    };
    let Some(source_chromaticities) = input_metadata.source_chromaticities else {
        return Ok(());
    };
    if input_metadata.srgb.is_some() {
        return Ok(());
    }

    let gamma = f64::from(source_gamma.into_value());
    if !(gamma > 0.0 && gamma <= 1.0) {
        return Ok(());
    }

    let input_profile = build_rgb_profile_from_png_chromaticities(source_chromaticities, gamma)
        .ok_or_else(|| {
            AppError::Decode("failed to build RGB profile from PNG gAMA/cHRM metadata".to_string())
        })?;
    normalize_rgba_with_profile(rgba, &input_profile, output_metadata)
}

fn normalize_rgba_with_profile(
    rgba: &mut [u8],
    input_profile: &Profile,
    output_metadata: Option<&mut PreservedMetadata>,
) -> Result<(), AppError> {
    let converted = if input_profile.color_space() == ColorSpaceSignature::GrayData {
        // A GRAY profile cannot drive an RGBA transform. Prefer its RGB equivalent
        // (exact for the replicated gray samples, and lcms2's GRAY_8 path loses
        // precision near black); fall back to converting the gray channel directly.
        match rgb_equivalent_of_gray_profile(input_profile)
            .and_then(|icc| Profile::new_icc(&icc).ok())
        {
            Some(rgb_profile) => transform_rgba_to_srgb(rgba, &rgb_profile),
            None => transform_gray_rgba_to_srgb(rgba, input_profile),
        }
    } else {
        transform_rgba_to_srgb(rgba, input_profile)
    };
    if !converted {
        return Ok(());
    }

    if let Some(output_metadata) = output_metadata {
        mark_metadata_as_srgb(output_metadata);
    }
    Ok(())
}

fn transform_rgba_to_srgb(rgba: &mut [u8], input_profile: &Profile) -> bool {
    let srgb_profile = Profile::new_srgb();
    let Ok(transform) = Transform::<u8, u8>::new(
        input_profile,
        PixelFormat::RGBA_8,
        &srgb_profile,
        PixelFormat::RGBA_8,
        Intent::Perceptual,
    ) else {
        return false;
    };
    transform.transform_in_place(rgba);
    true
}

fn mark_metadata_as_srgb(output_metadata: &mut PreservedMetadata) {
    output_metadata.source_gamma = None;
    output_metadata.source_chromaticities = None;
    output_metadata.srgb = Some(png::SrgbRenderingIntent::Perceptual);
    output_metadata.icc_profile = None;
}

/// Convert RGBA pixels whose gray value is described by a GRAY profile to sRGB.
/// The source is grayscale, so the red channel carries the gray sample (the
/// decoder replicates it into G and B). Alpha is kept. Returns `false` (pixels
/// untouched) when lcms2 cannot build the transform.
fn transform_gray_rgba_to_srgb(rgba: &mut [u8], gray_profile: &Profile) -> bool {
    let srgb_profile = Profile::new_srgb();
    let Ok(transform) = Transform::<u8, [u8; 3]>::new(
        gray_profile,
        PixelFormat::GRAY_8,
        &srgb_profile,
        PixelFormat::RGB_8,
        Intent::Perceptual,
    ) else {
        return false;
    };
    let gray: Vec<u8> = rgba.as_chunks::<4>().0.iter().map(|px| px[0]).collect();
    let mut rgb = vec![[0u8; 3]; gray.len()];
    transform.transform_pixels(&gray, &mut rgb);
    for (px, out) in rgba.as_chunks_mut::<4>().0.iter_mut().zip(rgb) {
        px[..3].copy_from_slice(&out);
    }
    true
}

/// Parse `icc`, returning the profile only when its colour space is `GRAY`.
pub(crate) fn parse_gray_profile(icc: &[u8]) -> Option<Profile> {
    let profile = Profile::new_icc(icc).ok()?;
    (profile.color_space() == ColorSpaceSignature::GrayData).then_some(profile)
}

/// Build an RGB matrix/TRC profile that renders every neutral pixel (R = G = B = v)
/// exactly as `gray_profile` renders the gray value v: all three channels share the
/// gray tone curve and the colorants (sRGB primaries adapted to the D50 PCS white)
/// add up to the PCS white, so `XYZ(v, v, v) = kTRC(v) · D50` — the same PCS value a
/// GRAY profile produces. Returns `None` when the profile has no `kTRC` tag (LUT-based
/// gray profiles).
pub(crate) fn rgb_equivalent_of_gray_profile(gray_profile: &Profile) -> Option<Vec<u8>> {
    let Tag::ToneCurve(curve) = gray_profile.read_tag(TagSignature::GrayTRCTag) else {
        return None;
    };
    let curve = curve.to_owned();
    let d50 = CIExyY {
        x: 0.3457,
        y: 0.3585,
        Y: 1.0,
    };
    let srgb_primaries = CIExyYTRIPLE {
        Red: CIExyY {
            x: 0.64,
            y: 0.33,
            Y: 1.0,
        },
        Green: CIExyY {
            x: 0.30,
            y: 0.60,
            Y: 1.0,
        },
        Blue: CIExyY {
            x: 0.15,
            y: 0.06,
            Y: 1.0,
        },
    };
    let mut profile = Profile::new_rgb(&d50, &srgb_primaries, &[&curve, &curve, &curve]).ok()?;
    // Keep the source's name so the profile stays recognisable in colour pickers.
    if let Tag::MLU(description) = gray_profile.read_tag(TagSignature::ProfileDescriptionTag) {
        profile.write_tag(TagSignature::ProfileDescriptionTag, Tag::MLU(description));
    }
    profile.icc().ok()
}

/// Indexed output cannot carry a GRAY `iCCP` profile. Replace it with an equivalent RGB
/// profile (pixels untouched); for a LUT-based gray profile with no tone curve, convert
/// the pixels to sRGB instead. If even that fails the profile is dropped so the output
/// stays a valid PNG.
fn replace_gray_icc_for_rgb_output(rgba: &mut [u8], metadata: &mut PreservedMetadata) {
    let Some(gray_profile) = metadata.icc_profile.as_deref().and_then(parse_gray_profile) else {
        return;
    };
    if let Some(rgb_icc) = rgb_equivalent_of_gray_profile(&gray_profile) {
        metadata.icc_profile = Some(rgb_icc);
    } else if transform_gray_rgba_to_srgb(rgba, &gray_profile) {
        mark_metadata_as_srgb(metadata);
    } else {
        metadata.icc_profile = None;
    }
}

/// APNG counterpart of [`replace_gray_icc_for_rgb_output`]: the profile and pixels
/// live in [`crate::apng::ApngImage`] (every frame plus the default image).
fn replace_gray_icc_for_rgb_apng(apng: &mut crate::apng::ApngImage) {
    let Some(gray_profile) = apng
        .color_metadata
        .icc_profile
        .as_deref()
        .and_then(parse_gray_profile)
    else {
        return;
    };
    let metadata = &mut apng.color_metadata;
    if let Some(rgb_icc) = rgb_equivalent_of_gray_profile(&gray_profile) {
        metadata.icc_profile = Some(rgb_icc);
        return;
    }
    // LUT-based gray profile: convert the pixels to sRGB. The transform either
    // builds or not, so the first buffer decides for all of them.
    let mut buffers: Vec<&mut Vec<u8>> = apng.frames.iter_mut().map(|f| &mut f.rgba).collect();
    if let Some(default_image) = apng.default_image.as_mut() {
        buffers.push(&mut default_image.rgba);
    }
    let converted = buffers
        .into_iter()
        .all(|rgba| transform_gray_rgba_to_srgb(rgba, &gray_profile));
    if converted {
        metadata.source_gamma = None;
        metadata.source_chromaticities = None;
        metadata.srgb = Some(png::SrgbRenderingIntent::Perceptual);
    }
    metadata.icc_profile = None;
}

fn build_rgb_profile_from_png_chromaticities(
    chroma: png::SourceChromaticities,
    gamma: f64,
) -> Option<Profile> {
    let white_point = CIExyY {
        x: f64::from(chroma.white.0.into_value()),
        y: f64::from(chroma.white.1.into_value()),
        Y: 1.0,
    };
    let primaries = CIExyYTRIPLE {
        Red: CIExyY {
            x: f64::from(chroma.red.0.into_value()),
            y: f64::from(chroma.red.1.into_value()),
            Y: 1.0,
        },
        Green: CIExyY {
            x: f64::from(chroma.green.0.into_value()),
            y: f64::from(chroma.green.1.into_value()),
            Y: 1.0,
        },
        Blue: CIExyY {
            x: f64::from(chroma.blue.0.into_value()),
            y: f64::from(chroma.blue.1.into_value()),
            Y: 1.0,
        },
    };
    let curve = ToneCurve::new(1.0 / gamma);
    Profile::new_rgb(&white_point, &primaries, &[&curve, &curve, &curve]).ok()
}

#[cfg(test)]
fn apply_posterize_palette(palette: &mut [[u8; 4]], bits: u8) {
    if bits == 0 {
        return;
    }
    if bits >= 8 {
        for px in palette {
            px[0] = 0;
            px[1] = 0;
            px[2] = 0;
            px[3] = 0;
        }
        return;
    }
    let shift = bits;
    for px in palette {
        px[0] = (px[0] >> shift) << shift;
        px[1] = (px[1] >> shift) << shift;
        px[2] = (px[2] >> shift) << shift;
        px[3] = (px[3] >> shift) << shift;
    }
}

#[cfg(test)]
mod tests {
    use image::ImageFormat;
    use lcms2::{CIExyY, ColorSpaceSignature, Intent, PixelFormat, Profile, ToneCurve, Transform};
    use std::io::Cursor;

    use super::{
        PipelineOptions, PreservedMetadata, apply_posterize_palette, indexed_bit_depth,
        normalize_rgba_to_srgb_if_needed, pack_indices_by_bit_depth, process_png_bytes,
        remapped_rgba_from_indices, rgb_equivalent_of_gray_profile, skip_if_larger_max_file_size,
    };

    #[test]
    fn local_shift_base_ignores_floor_far_below_target() {
        use super::local_shift_base_mse;
        use crate::cli::QualityRange;
        use crate::quality::quality_to_mse;

        let range = |min, max| QualityRange {
            raw: format!("{min}-{max}"),
            min,
            max,
        };
        // A floor of 0 must not disable the local-shift pass.
        assert_eq!(local_shift_base_mse(&range(0, 39)), quality_to_mse(35));
        // A narrow range keeps keying off its floor.
        assert_eq!(local_shift_base_mse(&range(35, 39)), quality_to_mse(35));
        assert_eq!(local_shift_base_mse(&range(37, 39)), quality_to_mse(37));
        assert_eq!(local_shift_base_mse(&range(0, 3)), quality_to_mse(0));
    }

    #[test]
    fn apng_quality_judges_background_matched_pixels_as_shown() {
        use crate::apng::{ApngFrame, ApngImage};
        use png::{BlendOp, DisposeOp};

        // Frame 1 redraws a patch of the background with Over blend and changes only
        // its centre; background-aware remap shows the unchanged pixels through
        // transparency, which must not count as error.
        let (w, h) = (64u32, 64u32);
        let background: Vec<u8> = (0..w * h)
            .flat_map(|i| [(i % w * 4) as u8, (i / w * 4) as u8, 128, 255])
            .collect();
        let mut patch = Vec::new();
        for y in 8..40u32 {
            for x in 8..40u32 {
                let i = ((y * w + x) * 4) as usize;
                let centre = (20..28).contains(&x) && (20..28).contains(&y);
                patch.extend_from_slice(if centre {
                    &[255, 255, 255, 255]
                } else {
                    &background[i..i + 4]
                });
            }
        }
        let frame = |width, height, offset, blend_op, rgba| ApngFrame {
            width,
            height,
            x_offset: offset,
            y_offset: offset,
            delay_num: 1,
            delay_den: 10,
            dispose_op: DisposeOp::None,
            blend_op,
            rgba,
        };
        let apng = ApngImage {
            color_metadata: Default::default(),
            width: w,
            height: h,
            num_plays: 0,
            default_image: None,
            frames: vec![
                frame(w, h, 0, BlendOp::Source, background),
                frame(32, 32, 8, BlendOp::Over, patch),
            ],
        };
        let options = PipelineOptions {
            quality: Some(crate::cli::parse_quality_range("65-100").unwrap()),
            ..PipelineOptions::default()
        };
        // Judge the quantizer directly: this small input may not shrink, and
        // the pipeline then returns it unchanged at quality 100.
        let (_, quality) = super::quantize_apng_frames(&apng, &options).unwrap();
        assert!(quality.quality_score >= 65, "{}", quality.quality_score);
    }

    #[test]
    fn apng_that_does_not_shrink_is_returned_unchanged() {
        use crate::apng::{ApngFrame, ApngImage, encode_apng};
        use png::{BlendOp, DisposeOp};

        let frame = |rgba: [u8; 4]| ApngFrame {
            width: 2,
            height: 2,
            x_offset: 0,
            y_offset: 0,
            delay_num: 1,
            delay_den: 10,
            dispose_op: DisposeOp::None,
            blend_op: BlendOp::Source,
            rgba: rgba.repeat(4),
        };
        let apng = ApngImage {
            color_metadata: Default::default(),
            width: 2,
            height: 2,
            num_plays: 0,
            default_image: None,
            frames: vec![frame([255, 0, 0, 255]), frame([0, 0, 255, 255])],
        };
        let input = encode_apng(&apng).unwrap();
        let result = process_png_bytes(&input, PipelineOptions::default()).unwrap();
        assert_eq!(result.png_data, input);
        assert_eq!(result.quality_score, 100);

        let skip = PipelineOptions {
            skip_if_larger: true,
            ..PipelineOptions::default()
        };
        assert!(matches!(
            process_png_bytes(&input, skip),
            Err(crate::error::AppError::SkipIfLargerRejected { .. })
        ));
    }

    #[test]
    fn apng_keeps_text_and_phys_unless_stripped() {
        use crate::apng::{ApngColorMetadata, ApngFrame, ApngImage, encode_apng};
        use crate::cli::ApngMode;
        use png::text_metadata::{ITXtChunk, TEXtChunk, ZTXtChunk};
        use png::{BlendOp, DisposeOp};

        let (w, h) = (16u32, 16u32);
        let frame = |shade: u8| ApngFrame {
            width: w,
            height: h,
            x_offset: 0,
            y_offset: 0,
            delay_num: 1,
            delay_den: 10,
            dispose_op: DisposeOp::None,
            blend_op: BlendOp::Source,
            rgba: (0..w * h)
                .flat_map(|i| [(i * 7) as u8, shade, (i / w * 9) as u8, 255])
                .collect(),
        };
        let apng = ApngImage {
            color_metadata: ApngColorMetadata {
                pixel_dims: Some((5669, 5669, png::Unit::Meter)),
                uncompressed_latin1_text: vec![TEXtChunk::new("Title", "hello")],
                compressed_latin1_text: vec![ZTXtChunk::new("Comment", "zipped")],
                utf8_text: vec![ITXtChunk::new("Author", "作者")],
                ..Default::default()
            },
            width: w,
            height: h,
            num_plays: 0,
            default_image: None,
            frames: vec![frame(10), frame(200)],
        };
        let input = encode_apng(&apng).unwrap();

        for apng_mode in [ApngMode::Safe, ApngMode::Aggressive] {
            for strip in [false, true] {
                let options = PipelineOptions {
                    quality: Some(crate::cli::parse_quality_range("0-50").unwrap()),
                    apng_mode: apng_mode.clone(),
                    strip,
                    ..PipelineOptions::default()
                };
                let result = process_png_bytes(&input, options).unwrap();
                let types = chunk_types(&result.png_data);
                for kind in [b"pHYs", b"tEXt", b"zTXt", b"iTXt"] {
                    assert_eq!(
                        types.contains(kind),
                        !strip,
                        "{apng_mode:?} strip={strip}: {types:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn posterize_reduces_bits() {
        let mut palette = vec![[255u8, 127, 63, 31]];
        apply_posterize_palette(&mut palette, 2);
        assert_eq!(palette[0], [252, 124, 60, 28]);
    }

    #[test]
    fn bit_depth_selection_matches_palette_size() {
        assert_eq!(indexed_bit_depth(2), png::BitDepth::One);
        assert_eq!(indexed_bit_depth(4), png::BitDepth::Two);
        assert_eq!(indexed_bit_depth(16), png::BitDepth::Four);
        assert_eq!(indexed_bit_depth(17), png::BitDepth::Eight);
    }

    #[test]
    fn remapped_rgba_is_reconstructed_from_palette_indices() {
        let palette = vec![[1u8, 2, 3, 4], [5u8, 6, 7, 8]];
        let rgba = remapped_rgba_from_indices(&[1, 0], &palette);
        assert_eq!(rgba, vec![5, 6, 7, 8, 1, 2, 3, 4]);
    }

    #[test]
    fn pack_indices_2bit_row_aligned() {
        let indices = vec![0u8, 1, 2, 3, 3, 2, 1, 0];
        let packed = pack_indices_by_bit_depth(&indices, 4, 2, png::BitDepth::Two)
            .expect("pack 2-bit indices");
        assert_eq!(packed, vec![0b0001_1011, 0b1110_0100]);
    }

    #[test]
    fn pack_indices_1bit_with_row_padding() {
        let indices = vec![0u8, 1, 1, 0, 1, 0];
        let packed = pack_indices_by_bit_depth(&indices, 3, 2, png::BitDepth::One)
            .expect("pack 1-bit indices");
        assert_eq!(packed, vec![0b0110_0000, 0b0100_0000]);
    }

    #[test]
    fn skip_if_larger_requires_at_least_one_byte_of_savings_at_high_quality() {
        assert_eq!(skip_if_larger_max_file_size(1_000, 100), 999);
    }

    #[test]
    fn skip_if_larger_demands_stronger_savings_at_low_quality() {
        assert_eq!(skip_if_larger_max_file_size(1_000, 10), 499);
        assert_eq!(skip_if_larger_max_file_size(1_000, 75), 648);
    }

    #[test]
    fn invalid_icc_normalization_keeps_pixels_and_metadata_unchanged() {
        let icc_profile = vec![1u8, 2, 3, 4];
        let input = PreservedMetadata {
            icc_profile: Some(icc_profile),
            ..PreservedMetadata::default()
        };
        let mut output = input.clone();
        let original_rgba = vec![10u8, 20, 30, 255, 200, 210, 220, 255];
        let mut rgba = original_rgba.clone();

        normalize_rgba_to_srgb_if_needed(&mut rgba, Some(&input), Some(&mut output))
            .expect("normalize ICC");

        assert_eq!(rgba, original_rgba);
        assert_eq!(output.icc_profile, input.icc_profile);
        assert_eq!(output.srgb, input.srgb);
        assert_eq!(output.source_gamma, input.source_gamma);
        assert_eq!(output.source_chromaticities, input.source_chromaticities);
    }

    #[test]
    fn valid_icc_normalization_converts_metadata_to_srgb() {
        let icc_profile = Profile::new_srgb().icc().expect("serialize sRGB ICC");
        let input = PreservedMetadata {
            icc_profile: Some(icc_profile),
            ..PreservedMetadata::default()
        };
        let mut output = input.clone();
        let original_rgba = vec![10u8, 20, 30, 255, 200, 210, 220, 255];
        let mut rgba = original_rgba.clone();

        normalize_rgba_to_srgb_if_needed(&mut rgba, Some(&input), Some(&mut output))
            .expect("normalize valid ICC");

        assert_eq!(rgba, original_rgba);
        assert_eq!(output.icc_profile, None);
        assert_eq!(output.srgb, Some(png::SrgbRenderingIntent::Perceptual));
        assert_eq!(output.source_gamma, None);
        assert_eq!(output.source_chromaticities, None);
    }

    /// Builds a minimal RGBA PNG carrying an optional cICP chunk and/or ICC profile,
    /// for exercising the static-PNG cICP passthrough / HDR-guard path end to end.
    /// RGBA has no PLTE chunk, so writing cICP right after `write_header()` (before
    /// `write_image_data`) is a valid position (still before IDAT).
    /// Mean (g - r, b - r) of a rectangle, as a cheap chroma probe.
    fn mean_chroma(rgba: &[u8], width: usize, x0: usize, y0: usize, size: usize) -> (f64, f64) {
        let (mut gr, mut br) = (0.0, 0.0);
        for y in y0..y0 + size {
            for x in x0..x0 + size {
                let i = (y * width + x) * 4;
                gr += f64::from(rgba[i + 1]) - f64::from(rgba[i]);
                br += f64::from(rgba[i + 2]) - f64::from(rgba[i]);
            }
        }
        let n = (size * size) as f64;
        (gr / n, br / n)
    }

    #[test]
    fn small_colorful_regions_in_gray_screenshot_keep_their_chroma() {
        // A dark UI screenshot: many gray levels everywhere (anti-aliased text)
        // plus one small, low-saturation cyan avatar. The global quality gate
        // alone maps the avatar onto the dominant grays (see 2026-10 Zipic
        // report); the local-error feedback pass must keep its colour.
        let (width, height) = (512usize, 512usize);
        let mut seed = 0x2545_f491u32;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        let mut rgba = vec![0u8; width * height * 4];
        for y in 0..height {
            for x in 0..width {
                let i = (y * width + x) * 4;
                let g = if (y / 6) % 3 == 0 && next() % 3 != 0 {
                    (40 + next() % 190) as u8
                } else {
                    24
                };
                rgba[i..i + 4].copy_from_slice(&[g, g, g, 255]);
            }
        }
        let (ax, ay, size) = (200usize, 200usize, 32usize);
        for y in 0..size {
            for x in 0..size {
                let i = ((ay + y) * width + ax + x) * 4;
                let t = ((x + y) * 2) as u8;
                rgba[i..i + 4].copy_from_slice(&[70 + t, 110 + t, 118 + t, 255]);
            }
        }
        for y in 0..16 {
            for x in 0..16 {
                let i = ((200 + y) * width + 240 + x) * 4;
                rgba[i..i + 4].copy_from_slice(&[150, 45, 50, 255]);
            }
        }
        let input = encode_test_rgba_png(width as u32, height as u32, &rgba, None, None);
        let options = PipelineOptions {
            quality: Some(crate::cli::QualityRange {
                raw: "75-79".to_string(),
                min: 75,
                max: 79,
            }),
            ..PipelineOptions::default()
        };
        let result = process_png_bytes(&input, options).expect("process PNG");
        let output = image::load_from_memory(&result.png_data)
            .expect("decode output")
            .to_rgba8();

        let (src_gr, src_br) = mean_chroma(&rgba, width, ax, ay, size);
        let (out_gr, out_br) = mean_chroma(output.as_raw(), width, ax, ay, size);
        assert!(
            out_gr >= src_gr * 0.7 && out_br >= src_br * 0.7,
            "avatar chroma collapsed: source ({src_gr:.1}, {src_br:.1}) -> output ({out_gr:.1}, {out_br:.1})"
        );

        // A small saturated red button next to the avatar (the real report's
        // close button): restoring the avatar must not starve it.
        let (bx, by, bsize) = (240usize, 200usize, 16usize);
        let src_red = mean_red_excess(&rgba, width, bx, by, bsize);
        let out_red = mean_red_excess(output.as_raw(), width, bx, by, bsize);
        assert!(
            out_red >= src_red * 0.7,
            "red button chroma collapsed: source {src_red:.1} -> output {out_red:.1}"
        );
    }

    /// Mean (r - (g + b) / 2) of a square, i.e. how red it is.
    fn mean_red_excess(rgba: &[u8], width: usize, x0: usize, y0: usize, size: usize) -> f64 {
        let mut sum = 0.0;
        for y in y0..y0 + size {
            for x in x0..x0 + size {
                let i = (y * width + x) * 4;
                sum += f64::from(rgba[i]) - (f64::from(rgba[i + 1]) + f64::from(rgba[i + 2])) / 2.0;
            }
        }
        sum / (size * size) as f64
    }

    fn encode_test_rgba_png(
        width: u32,
        height: u32,
        rgba: &[u8],
        icc_profile: Option<Vec<u8>>,
        cicp: Option<png::CodingIndependentCodePoints>,
    ) -> Vec<u8> {
        encode_test_rgba_png_with_gama_chrm(width, height, rgba, icc_profile, cicp, None, None)
    }

    /// Same as [`encode_test_rgba_png`] but also allows setting gAMA/cHRM (as they
    /// would be parsed from a real-world PNG without an sRGB chunk or ICC profile).
    #[allow(clippy::too_many_arguments)]
    fn encode_test_rgba_png_with_gama_chrm(
        width: u32,
        height: u32,
        rgba: &[u8],
        icc_profile: Option<Vec<u8>>,
        cicp: Option<png::CodingIndependentCodePoints>,
        gamma: Option<png::ScaledFloat>,
        chromaticities: Option<png::SourceChromaticities>,
    ) -> Vec<u8> {
        let mut out = Vec::new();
        let mut info = png::Info::default();
        info.width = width;
        info.height = height;
        info.color_type = png::ColorType::Rgba;
        info.bit_depth = png::BitDepth::Eight;
        if let Some(icc) = icc_profile {
            info.icc_profile = Some(std::borrow::Cow::Owned(icc));
        }
        if let Some(gamma) = gamma {
            info.source_gamma = Some(gamma);
        }
        if let Some(chromaticities) = chromaticities {
            info.source_chromaticities = Some(chromaticities);
        }
        let encoder = png::Encoder::with_info(&mut out, info).expect("with_info");
        let mut writer = encoder.write_header().expect("write header");
        if let Some(cicp) = cicp {
            let data = [
                cicp.color_primaries,
                cicp.transfer_function,
                cicp.matrix_coefficients,
                cicp.is_video_full_range_image as u8,
            ];
            writer
                .write_chunk(png::chunk::cICP, &data)
                .expect("write cICP chunk");
        }
        writer.write_image_data(rgba).expect("write image data");
        drop(writer);
        out
    }

    /// Parse the top-level chunk type sequence of an encoded PNG, for asserting
    /// chunk ordering (e.g. "cICP comes before PLTE").
    fn chunk_types(png_bytes: &[u8]) -> Vec<[u8; 4]> {
        let mut types = Vec::new();
        let mut pos = 8usize; // skip signature
        while pos + 8 <= png_bytes.len() {
            let len = u32::from_be_bytes(png_bytes[pos..pos + 4].try_into().unwrap()) as usize;
            let mut t = [0u8; 4];
            t.copy_from_slice(&png_bytes[pos + 4..pos + 8]);
            let is_iend = &t == b"IEND";
            types.push(t);
            pos += 8 + len + 4;
            if is_iend {
                break;
            }
        }
        types
    }

    fn hdr_pq_cicp() -> png::CodingIndependentCodePoints {
        png::CodingIndependentCodePoints {
            color_primaries: 9,     // BT.2020
            transfer_function: 16,  // PQ (SMPTE ST 2084)
            matrix_coefficients: 0, // RGB
            is_video_full_range_image: true,
        }
    }

    fn sdr_srgb_cicp() -> png::CodingIndependentCodePoints {
        png::CodingIndependentCodePoints {
            color_primaries: 1,     // BT.709
            transfer_function: 13,  // sRGB
            matrix_coefficients: 0, // RGB
            is_video_full_range_image: true,
        }
    }

    #[test]
    fn cicp_round_trips_through_static_pipeline_and_precedes_plte() {
        let rgba = vec![
            10u8, 20, 30, 255, // px0
            200, 210, 220, 255, // px1
            5, 6, 7, 255, // px2
            250, 240, 230, 255, // px3
        ];
        let input = encode_test_rgba_png(2, 2, &rgba, None, Some(hdr_pq_cicp()));

        let result = process_png_bytes(&input, PipelineOptions::default()).expect("process PNG");

        let types = chunk_types(&result.png_data);
        let cicp_pos = types
            .iter()
            .position(|t| t == b"cICP")
            .expect("cICP present in output");
        let plte_pos = types
            .iter()
            .position(|t| t == b"PLTE")
            .expect("PLTE present in output");
        assert!(cicp_pos < plte_pos, "cICP must precede PLTE: {types:?}");

        // Verify the cICP payload survived byte-for-byte by decoding the output.
        let decoder = png::Decoder::new(std::io::Cursor::new(&result.png_data));
        let reader = decoder.read_info().expect("read output info");
        assert_eq!(
            reader.info().coding_independent_code_points,
            Some(hdr_pq_cicp())
        );
    }

    #[test]
    fn stripped_output_omits_cicp() {
        let rgba = vec![
            10u8, 20, 30, 255, 200, 210, 220, 255, 5, 6, 7, 255, 250, 240, 230, 255,
        ];
        let input = encode_test_rgba_png(2, 2, &rgba, None, Some(hdr_pq_cicp()));

        let result = process_png_bytes(
            &input,
            PipelineOptions {
                strip: true,
                ..PipelineOptions::default()
            },
        )
        .expect("process PNG");

        assert!(!chunk_types(&result.png_data).contains(b"cICP"));
    }

    #[test]
    fn pq_cicp_skips_srgb_normalization_and_keeps_iccp() {
        let rgba = vec![
            10u8, 20, 30, 255, 200, 210, 220, 255, 5, 6, 7, 255, 250, 240, 230, 255,
        ];
        let icc = Profile::new_srgb().icc().expect("serialize sRGB ICC");
        let input = encode_test_rgba_png(2, 2, &rgba, Some(icc), Some(hdr_pq_cicp()));

        let result = process_png_bytes(&input, PipelineOptions::default()).expect("process PNG");

        let types = chunk_types(&result.png_data);
        assert!(
            types.contains(b"iCCP"),
            "HDR (PQ cICP) input must keep its iCCP chunk untouched: {types:?}"
        );
        assert!(
            !types.contains(b"sRGB"),
            "HDR (PQ cICP) input must not be normalized into an sRGB chunk: {types:?}"
        );

        // Same check with --no-icc: behavior must be identical (guard is unconditional).
        let result_no_icc = process_png_bytes(
            &input,
            PipelineOptions {
                no_icc: true,
                ..PipelineOptions::default()
            },
        )
        .expect("process PNG with --no-icc");
        let types_no_icc = chunk_types(&result_no_icc.png_data);
        assert!(types_no_icc.contains(b"iCCP"));
        assert!(!types_no_icc.contains(b"sRGB"));
    }

    #[test]
    fn sdr_cicp_still_normalizes_icc_but_keeps_cicp_passthrough() {
        let rgba = vec![
            10u8, 20, 30, 255, 200, 210, 220, 255, 5, 6, 7, 255, 250, 240, 230, 255,
        ];
        let icc = Profile::new_srgb().icc().expect("serialize sRGB ICC");
        let input = encode_test_rgba_png(2, 2, &rgba, Some(icc), Some(sdr_srgb_cicp()));

        let result = process_png_bytes(&input, PipelineOptions::default()).expect("process PNG");

        let types = chunk_types(&result.png_data);
        // SDR cICP: normalization still runs as before (iCCP -> sRGB chunk)...
        assert!(types.contains(b"sRGB"));
        assert!(!types.contains(b"iCCP"));
        // ...but cICP itself is still passed through unchanged.
        let decoder = png::Decoder::new(std::io::Cursor::new(&result.png_data));
        let reader = decoder.read_info().expect("read output info");
        assert_eq!(
            reader.info().coding_independent_code_points,
            Some(sdr_srgb_cicp())
        );
    }

    /// Standard sRGB primaries/white point, as would appear in a real-world PNG's
    /// cHRM chunk when it carries explicit (redundant) sRGB chromaticities instead
    /// of an sRGB chunk or ICC profile.
    fn srgb_chromaticities() -> png::SourceChromaticities {
        png::SourceChromaticities::new(
            (0.3127, 0.3290),
            (0.6400, 0.3300),
            (0.3000, 0.6000),
            (0.1500, 0.0600),
        )
    }

    #[test]
    fn gama_chrm_are_read_from_decoder_chunk_fields_not_encoder_only_fields() {
        // Regression test for the pre-existing bug: `extract_metadata` used to read
        // `info.source_gamma`/`info.source_chromaticities` (encoder-only fields,
        // always `None` after a decode) instead of `info.gama_chunk`/`info.chrm_chunk`
        // (what the decoder actually populates). Verify a round trip through the
        // real `png` decoder yields non-`None` values for a PNG carrying gAMA/cHRM.
        let decoder = png::Decoder::new(std::io::Cursor::new(encode_test_rgba_png_with_gama_chrm(
            1,
            1,
            &[128, 128, 128, 255],
            None,
            None,
            Some(png::ScaledFloat::new(1.0 / 2.2)),
            Some(srgb_chromaticities()),
        )));
        let reader = decoder.read_info().expect("read info");
        let info = reader.info();
        assert!(
            info.source_gamma.is_none(),
            "encoder-only field stays None on decode"
        );
        assert!(info.gama_chunk.is_some(), "decoder populates gama_chunk");
        assert!(info.chrm_chunk.is_some(), "decoder populates chrm_chunk");
    }

    #[test]
    fn srgb_like_gama_chrm_normalizes_to_near_identity_and_writes_srgb_chunk() {
        // gAMA ~= 1/2.2 with sRGB-standard chromaticities: the synthesized RGB
        // profile is approximately sRGB itself, so the lcms2 round trip should be
        // a near-identity transform. Output should carry an sRGB chunk (and drop
        // gAMA/cHRM), matching the iCCP-branch's normalization contract.
        //
        // Pixel values are kept away from near-black (>= 0x50): a pure gamma-2.2
        // power curve (what `build_rgb_profile_from_png_chromaticities` synthesizes)
        // legitimately diverges from real sRGB's TRC in its linear toe segment below
        // ~0.0031 linear light, so very dark pixels see a real several-ULP shift
        // there (e.g. 10 -> 3) that is not a bug — just where a plain 1/2.2 gamma
        // stops being a good approximation of sRGB. Mid-to-high tones (used here)
        // are where the "near-identity" claim actually holds.
        let rgba = vec![
            100u8, 150, 200, 255, // px0
            220, 230, 240, 255, // px1
            90, 110, 130, 255, // px2
            245, 235, 225, 128, // px3 (also exercises alpha passthrough)
        ];
        let input = encode_test_rgba_png_with_gama_chrm(
            2,
            2,
            &rgba,
            None,
            None,
            Some(png::ScaledFloat::new(1.0 / 2.2)),
            Some(srgb_chromaticities()),
        );

        let result = process_png_bytes(&input, PipelineOptions::default()).expect("process PNG");

        let types = chunk_types(&result.png_data);
        assert!(types.contains(b"sRGB"), "expected sRGB chunk: {types:?}");
        assert!(
            !types.contains(b"gAMA"),
            "gAMA should be dropped: {types:?}"
        );
        assert!(
            !types.contains(b"cHRM"),
            "cHRM should be dropped: {types:?}"
        );

        let decoded =
            image::load_from_memory_with_format(&result.png_data, image::ImageFormat::Png)
                .expect("decode output PNG")
                .to_rgba8();
        let out_rgba = decoded.into_raw();
        assert_eq!(out_rgba.len(), rgba.len());
        let max_diff = rgba
            .iter()
            .zip(out_rgba.iter())
            .map(|(a, b)| (*a as i16 - *b as i16).unsigned_abs())
            .max()
            .unwrap_or(0);
        assert!(
            max_diff <= 2,
            "near-identity sRGB-like gAMA/cHRM normalization should barely move pixels, \
             got max_diff={max_diff}: input={rgba:?} output={out_rgba:?}"
        );
    }

    #[test]
    fn linear_gama_brightens_mid_gray_toward_srgb_encoding() {
        // gAMA=1.0 (linear light, no encoding gamma) with sRGB chromaticities: a raw
        // sample of 128 (~0.502) represents *linear* light of ~0.502, which the sRGB
        // transfer function encodes to ~0.735 (~187/255) — brighter, not darker.
        // This pins down the conversion direction for non-sRGB-equivalent gAMA/cHRM.
        let rgba = vec![128u8, 128, 128, 255];
        let input = encode_test_rgba_png_with_gama_chrm(
            1,
            1,
            &rgba,
            None,
            None,
            Some(png::ScaledFloat::new(1.0)),
            Some(srgb_chromaticities()),
        );

        let result = process_png_bytes(&input, PipelineOptions::default()).expect("process PNG");

        let types = chunk_types(&result.png_data);
        assert!(types.contains(b"sRGB"), "expected sRGB chunk: {types:?}");

        let decoded =
            image::load_from_memory_with_format(&result.png_data, image::ImageFormat::Png)
                .expect("decode output PNG")
                .to_rgba8();
        let out = decoded.into_raw();
        assert_eq!(out[3], 255, "alpha untouched");
        for channel in &out[0..3] {
            assert!(
                (183..=192).contains(channel),
                "expected mid-gray to brighten to ~187/255, got {channel} (full={out:?})"
            );
            assert!(
                *channel > rgba[0],
                "linear-to-sRGB normalization must brighten, not darken: {channel} <= {}",
                rgba[0]
            );
        }
    }

    #[test]
    fn no_icc_flag_passes_through_gama_chrm_unchanged() {
        let rgba = vec![128u8, 128, 128, 255];
        let gamma = png::ScaledFloat::new(1.0);
        let chroma = srgb_chromaticities();
        let input =
            encode_test_rgba_png_with_gama_chrm(1, 1, &rgba, None, None, Some(gamma), Some(chroma));

        let result = process_png_bytes(
            &input,
            PipelineOptions {
                no_icc: true,
                ..PipelineOptions::default()
            },
        )
        .expect("process PNG with --no-icc");

        let types = chunk_types(&result.png_data);
        assert!(types.contains(b"gAMA"), "gAMA must pass through: {types:?}");
        assert!(types.contains(b"cHRM"), "cHRM must pass through: {types:?}");
        assert!(
            !types.contains(b"sRGB"),
            "no normalization under --no-icc: {types:?}"
        );

        // Pixels must be byte-identical (decoding treats them as literal 8-bit
        // samples regardless of the declared gAMA/cHRM; only the chunk passthrough
        // matters here).
        let decoded =
            image::load_from_memory_with_format(&result.png_data, image::ImageFormat::Png)
                .expect("decode output PNG")
                .to_rgba8();
        assert_eq!(decoded.into_raw(), rgba);

        let decoder = png::Decoder::new(std::io::Cursor::new(&result.png_data));
        let reader = decoder.read_info().expect("read output info");
        assert_eq!(reader.info().gama_chunk, Some(gamma));
        assert_eq!(reader.info().chrm_chunk, Some(chroma));
    }

    #[test]
    fn plain_png_without_color_chunks_is_unaffected_by_gama_chrm_fix() {
        // No gAMA/cHRM/sRGB/iCCP at all: normalization must stay a no-op (both
        // before and after the fix), and no color chunks should appear in the output.
        let rgba = vec![
            10u8, 20, 30, 255, 200, 210, 220, 255, 5, 6, 7, 255, 250, 240, 230, 255,
        ];
        let input = encode_test_rgba_png(2, 2, &rgba, None, None);

        let result = process_png_bytes(&input, PipelineOptions::default()).expect("process PNG");

        let types = chunk_types(&result.png_data);
        assert!(!types.contains(b"gAMA"));
        assert!(!types.contains(b"cHRM"));
        assert!(!types.contains(b"sRGB"));
        assert!(!types.contains(b"iCCP"));

        let decoded =
            image::load_from_memory_with_format(&result.png_data, image::ImageFormat::Png)
                .expect("decode output PNG")
                .to_rgba8();
        assert_eq!(decoded.into_raw(), rgba);
    }

    /// Gray profile with a pure power-law tone curve (gamma 1.8 = Generic Gray,
    /// 1.0 = linear gray), the non-2.2 gray profiles that exposed the bug.
    fn gray_power_profile(gamma: f64) -> Profile {
        let d50 = CIExyY {
            x: 0.3457,
            y: 0.3585,
            Y: 1.0,
        };
        Profile::new_gray(&d50, &ToneCurve::new(gamma)).expect("build gray profile")
    }

    /// 8-bit grayscale (optionally gray + alpha) PNG with a GRAY iCCP profile.
    fn encode_test_gray_png(
        width: u32,
        height: u32,
        samples: &[u8],
        alpha: bool,
        icc: Vec<u8>,
    ) -> Vec<u8> {
        let mut out = Vec::new();
        let mut info = png::Info::default();
        info.width = width;
        info.height = height;
        info.color_type = if alpha {
            png::ColorType::GrayscaleAlpha
        } else {
            png::ColorType::Grayscale
        };
        info.bit_depth = png::BitDepth::Eight;
        info.icc_profile = Some(std::borrow::Cow::Owned(icc));
        let encoder = png::Encoder::with_info(&mut out, info).expect("with_info");
        let mut writer = encoder.write_header().expect("write header");
        writer.write_image_data(samples).expect("write image data");
        drop(writer);
        out
    }

    /// Analytic sRGB encoding of a power-law gray value (what ColorSync shows).
    fn expected_srgb_for_power_gray(gamma: f64, value: u8) -> u8 {
        let y = (f64::from(value) / 255.0).powf(gamma);
        let encoded = if y <= 0.003_130_8 {
            12.92 * y
        } else {
            1.055 * y.powf(1.0 / 2.4) - 0.055
        };
        (encoded * 255.0).round() as u8
    }

    fn render_rgb_to_srgb(profile: &Profile, value: [u8; 3]) -> [u8; 3] {
        let transform = Transform::<[u8; 3], [u8; 3]>::new(
            profile,
            PixelFormat::RGB_8,
            &Profile::new_srgb(),
            PixelFormat::RGB_8,
            Intent::Perceptual,
        )
        .expect("RGB -> sRGB transform");
        let mut out = [[0u8; 3]; 1];
        transform.transform_pixels(&[value], &mut out);
        out[0]
    }

    fn output_icc(png_bytes: &[u8]) -> Option<Vec<u8>> {
        let decoder = png::Decoder::new(Cursor::new(png_bytes));
        let reader = decoder.read_info().expect("read output info");
        reader.info().icc_profile.as_ref().map(|v| v.to_vec())
    }

    #[test]
    fn rgb_equivalent_of_gray_profile_renders_neutrals_like_the_gray_profile() {
        for gamma in [1.0, 1.8, 2.2] {
            let gray = gray_power_profile(gamma);
            let rgb_icc = rgb_equivalent_of_gray_profile(&gray).expect("gray profile has kTRC");
            let rgb = Profile::new_icc(&rgb_icc).expect("parse RGB equivalent");
            assert_eq!(rgb.color_space(), ColorSpaceSignature::RgbData);
            for v in 0..=255u8 {
                let expected = expected_srgb_for_power_gray(gamma, v);
                let actual = render_rgb_to_srgb(&rgb, [v, v, v]);
                for channel in actual {
                    assert!(
                        channel.abs_diff(expected) <= 1,
                        "gamma {gamma}, value {v}: RGB equivalent renders {actual:?}, gray profile {expected}"
                    );
                }
            }
        }
    }

    #[test]
    fn gray_iccp_source_with_no_icc_gets_equivalent_rgb_profile_on_palette_output() {
        // Four gray levels: the palette is lossless, so any tone change comes from
        // the colour profile, not from quantization.
        let levels = [0u8, 64, 128, 255];
        for alpha in [false, true] {
            for gamma in [1.0, 1.8] {
                let gray = gray_power_profile(gamma);
                let samples: Vec<u8> = levels
                    .iter()
                    .flat_map(|&v| if alpha { vec![v, 255] } else { vec![v] })
                    .collect();
                let input =
                    encode_test_gray_png(4, 1, &samples, alpha, gray.icc().expect("gray icc"));
                let result = process_png_bytes(
                    &input,
                    PipelineOptions {
                        no_icc: true,
                        ..PipelineOptions::default()
                    },
                )
                .expect("process gray PNG with --no-icc");

                let icc = output_icc(&result.png_data).expect("output keeps an iCCP profile");
                let out_profile = Profile::new_icc(&icc).expect("parse output profile");
                assert_eq!(
                    out_profile.color_space(),
                    ColorSpaceSignature::RgbData,
                    "indexed output must not carry a GRAY profile (alpha={alpha}, gamma={gamma})"
                );

                let decoded =
                    image::load_from_memory_with_format(&result.png_data, ImageFormat::Png)
                        .expect("decode output")
                        .to_rgba8();
                for (x, &v) in levels.iter().enumerate() {
                    let px = decoded.get_pixel(x as u32, 0).0;
                    assert_eq!(
                        [px[0], px[1], px[2]],
                        [v, v, v],
                        "pixels stay untouched under --no-icc"
                    );
                    let expected = expected_srgb_for_power_gray(gamma, v);
                    let actual = render_rgb_to_srgb(&out_profile, [v, v, v]);
                    for channel in actual {
                        assert!(
                            channel.abs_diff(expected) <= 1,
                            "alpha={alpha} gamma={gamma} value={v}: output renders {actual:?}, source {expected}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn gray_iccp_source_is_normalized_to_srgb_without_no_icc() {
        let levels = [0u8, 64, 128, 255];
        let gray = gray_power_profile(1.0);
        let input = encode_test_gray_png(4, 1, &levels, false, gray.icc().expect("gray icc"));
        let result =
            process_png_bytes(&input, PipelineOptions::default()).expect("process gray PNG");

        let types = chunk_types(&result.png_data);
        assert!(
            types.contains(b"sRGB"),
            "normalized output is tagged sRGB: {types:?}"
        );
        assert!(
            !types.contains(b"iCCP"),
            "GRAY iCCP must not survive: {types:?}"
        );
        let decoded = image::load_from_memory_with_format(&result.png_data, ImageFormat::Png)
            .expect("decode output")
            .to_rgba8();
        for (x, &v) in levels.iter().enumerate() {
            let expected = expected_srgb_for_power_gray(1.0, v);
            let px = decoded.get_pixel(x as u32, 0).0;
            for channel in &px[..3] {
                assert!(
                    channel.abs_diff(expected) <= 1,
                    "value {v}: converted to {px:?}, expected ~{expected}"
                );
            }
        }
    }

    /// Three-frame grayscale APNG (`alpha`/`sixteen` select Gray8, GrayA8, Gray16,
    /// GrayA16) with distinct frame delays, `num_plays = 2` and an optional iCCP.
    fn encode_test_gray_apng(alpha: bool, sixteen: bool, icc: Option<Vec<u8>>) -> Vec<u8> {
        let (width, height) = (16u32, 8u32);
        let mut out = Vec::new();
        let mut info = png::Info::default();
        info.width = width;
        info.height = height;
        info.color_type = if alpha {
            png::ColorType::GrayscaleAlpha
        } else {
            png::ColorType::Grayscale
        };
        info.bit_depth = if sixteen {
            png::BitDepth::Sixteen
        } else {
            png::BitDepth::Eight
        };
        info.icc_profile = icc.map(std::borrow::Cow::Owned);
        let mut encoder = png::Encoder::with_info(&mut out, info).expect("with_info");
        encoder.set_animated(3, 2).expect("set_animated");
        let mut writer = encoder.write_header().expect("write header");
        for (frame, delay) in [(0u32, 10u16), (1, 20), (2, 30)] {
            writer.set_frame_delay(delay, 100).expect("set delay");
            let mut data = Vec::new();
            for y in 0..height {
                for x in 0..width {
                    let v = ((x * 16 + y * 4 + frame * 40) % 256) as u8;
                    if sixteen {
                        data.extend_from_slice(&[v, v]);
                    } else {
                        data.push(v);
                    }
                    if alpha {
                        let a = if x == 0 { 0 } else { 255 };
                        if sixteen {
                            data.extend_from_slice(&[a, a]);
                        } else {
                            data.push(a);
                        }
                    }
                }
            }
            writer.write_image_data(&data).expect("write frame");
        }
        writer.finish().expect("finish");
        out
    }

    #[test]
    fn gray_apng_decodes_every_frame_as_rgba() {
        for alpha in [false, true] {
            for sixteen in [false, true] {
                let input = encode_test_gray_apng(alpha, sixteen, None);
                let apng = crate::apng::decode_apng(&input)
                    .expect("decode gray APNG")
                    .expect("input is animated");
                assert_eq!(apng.frames.len(), 3, "alpha={alpha}, 16-bit={sixteen}");
                assert_eq!(apng.num_plays, 2);
                let delays: Vec<_> = apng
                    .frames
                    .iter()
                    .map(|f| (f.delay_num, f.delay_den))
                    .collect();
                assert_eq!(delays, [(10, 100), (20, 100), (30, 100)]);
                for (i, frame) in apng.frames.iter().enumerate() {
                    assert_eq!(frame.rgba.len(), 16 * 8 * 4);
                    // Pixel (3, 1): gray replicated into R, G, B; opaque.
                    let px = &frame.rgba[(16 + 3) * 4..(16 + 3) * 4 + 4];
                    let v = ((3 * 16 + 4 + i as u32 * 40) % 256) as u8;
                    assert_eq!(px, [v, v, v, 255], "alpha={alpha}, 16-bit={sixteen}");
                    if alpha {
                        assert_eq!(frame.rgba[3], 0, "alpha channel kept");
                    }
                }
            }
        }
    }

    #[test]
    fn gray_apng_stays_animated_and_drops_gray_iccp_on_output() {
        let gray = gray_power_profile(1.0);
        for alpha in [false, true] {
            for sixteen in [false, true] {
                let input =
                    encode_test_gray_apng(alpha, sixteen, Some(gray.icc().expect("gray icc")));
                // `strip` forces a re-encode even when the output would not shrink.
                let result = process_png_bytes(
                    &input,
                    PipelineOptions {
                        no_icc: true,
                        strip: true,
                        ..PipelineOptions::default()
                    },
                )
                .expect("process gray APNG");
                let out = crate::apng::decode_apng(&result.png_data)
                    .expect("decode output")
                    .expect("output is still an APNG");
                assert_eq!(out.frames.len(), 3, "alpha={alpha}, 16-bit={sixteen}");
                assert_eq!(out.num_plays, 2);
                let delays: Vec<_> = out
                    .frames
                    .iter()
                    .map(|f| (f.delay_num, f.delay_den))
                    .collect();
                assert_eq!(delays, [(10, 100), (20, 100), (30, 100)]);

                let decoder = png::Decoder::new(Cursor::new(&result.png_data[..]));
                let reader = decoder.read_info().expect("read output info");
                assert_eq!(reader.info().color_type, png::ColorType::Indexed);
                let icc = output_icc(&result.png_data).expect("output keeps an iCCP profile");
                let out_profile = Profile::new_icc(&icc).expect("parse output profile");
                assert_eq!(
                    out_profile.color_space(),
                    ColorSpaceSignature::RgbData,
                    "indexed APNG must not carry a GRAY profile (alpha={alpha}, 16-bit={sixteen})"
                );
            }
        }
    }
}
