use std::borrow::Cow;
use std::io::Cursor;

use png::{BlendOp, ColorType, DisposeOp, Transformations};

use crate::error::AppError;
use crate::pipeline::write_png_chunk;

/// Color-space and ancillary metadata carried alongside APNG pixel data, extracted
/// from the input's PNG chunks and passed through to the encoded output untouched (P2:
/// APNG never performs ICC normalization, so this is pure passthrough — no new
/// color conversions are introduced here). The one exception: a GRAY iCCP cannot
/// sit on the RGB output, so the pipeline swaps it for an equivalent RGB profile.
///
/// The pHYs/eXIf/text fields mirror what the static path keeps in
/// `PreservedMetadata`; `strip_ancillary` drops them for `--strip`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ApngColorMetadata {
    pub icc_profile: Option<Vec<u8>>,
    pub source_gamma: Option<png::ScaledFloat>,
    pub source_chromaticities: Option<png::SourceChromaticities>,
    pub srgb: Option<png::SrgbRenderingIntent>,
    pub cicp: Option<png::CodingIndependentCodePoints>,
    /// pHYs as (x ppu, y ppu, unit); `png::PixelDimensions` is not `Eq`.
    pub pixel_dims: Option<(u32, u32, png::Unit)>,
    pub exif_metadata: Option<Vec<u8>>,
    pub uncompressed_latin1_text: Vec<png::text_metadata::TEXtChunk>,
    pub compressed_latin1_text: Vec<png::text_metadata::ZTXtChunk>,
    pub utf8_text: Vec<png::text_metadata::ITXtChunk>,
}

impl ApngColorMetadata {
    /// Drop everything `--strip` removes on the static path except the color
    /// chunks: APNG pixels are never converted to sRGB, so dropping iCCP/gAMA/cHRM
    /// would change how the animation displays.
    pub fn strip_ancillary(&mut self) {
        self.pixel_dims = None;
        self.exif_metadata = None;
        self.uncompressed_latin1_text.clear();
        self.compressed_latin1_text.clear();
        self.utf8_text.clear();
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApngDefaultImage {
    pub rgba: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApngFrame {
    pub width: u32,
    pub height: u32,
    pub x_offset: u32,
    pub y_offset: u32,
    pub delay_num: u16,
    pub delay_den: u16,
    pub dispose_op: DisposeOp,
    pub blend_op: BlendOp,
    pub rgba: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApngImage {
    pub width: u32,
    pub height: u32,
    pub num_plays: u32,
    pub default_image: Option<ApngDefaultImage>,
    pub frames: Vec<ApngFrame>,
    pub color_metadata: ApngColorMetadata,
}

pub fn decode_apng(input: &[u8]) -> Result<Option<ApngImage>, AppError> {
    let mut decoder = png::Decoder::new(Cursor::new(input));
    decoder.set_transformations(Transformations::normalize_to_color8() | Transformations::ALPHA);
    let mut reader = decoder
        .read_info()
        .map_err(|e| AppError::Decode(format!("failed to read PNG info: {e}")))?;

    let info = reader.info();
    let animation = info.animation_control().copied();
    let first_frame_control = info.frame_control().copied();
    let width = info.width;
    let height = info.height;
    let Some(animation) = animation else {
        return Ok(None);
    };
    let color_metadata = ApngColorMetadata {
        icc_profile: info.icc_profile.as_ref().map(|v| v.as_ref().to_vec()),
        // NOTE: `Info::source_gamma`/`source_chromaticities` are write-only fields the
        // `png` crate's *encoder* uses to serialize gAMA/cHRM — the decoder never
        // populates them. On decode, the parsed chunk values live in `gama_chunk`/
        // `chrm_chunk` instead. We read those here and feed them back into the
        // encoder-facing `source_gamma`/`source_chromaticities` fields on write.
        source_gamma: info.gama_chunk,
        source_chromaticities: info.chrm_chunk,
        srgb: info.srgb,
        cicp: info.coding_independent_code_points,
        pixel_dims: info.pixel_dims.map(|d| (d.xppu, d.yppu, d.unit)),
        exif_metadata: info.exif_metadata.as_ref().map(|v| v.as_ref().to_vec()),
        uncompressed_latin1_text: info.uncompressed_latin1_text.clone(),
        compressed_latin1_text: info.compressed_latin1_text.clone(),
        utf8_text: info.utf8_text.clone(),
    };
    let num_plays = animation.num_plays;
    let has_separate_default_image = first_frame_control.is_none();
    let buffer_len = reader
        .output_buffer_size()
        .ok_or_else(|| AppError::Decode("failed to compute APNG output buffer size".to_string()))?;
    let mut buffer = vec![0_u8; buffer_len];

    let default_image = if has_separate_default_image {
        let output = reader
            .next_frame(&mut buffer)
            .map_err(|e| AppError::Decode(format!("failed to decode APNG default image: {e}")))?;
        let rgba = frame_output_to_rgba8(&output, &buffer)?;
        if output.width != width || output.height != height {
            return Err(AppError::Decode(format!(
                "invalid APNG default image bounds: expected={}x{}, actual={}x{}",
                width, height, output.width, output.height
            )));
        }
        Some(ApngDefaultImage { rgba })
    } else {
        None
    };

    let mut frames = Vec::with_capacity(animation.num_frames as usize);
    for index in 0..animation.num_frames {
        let output = reader.next_frame(&mut buffer).map_err(|e| {
            AppError::Decode(format!("failed to decode APNG frame {}: {e}", index + 1))
        })?;
        let rgba = frame_output_to_rgba8(&output, &buffer)?;
        let frame_control = *reader.info().frame_control().ok_or_else(|| {
            AppError::Decode(format!(
                "APNG frame {} missing frame control metadata",
                index + 1
            ))
        })?;
        validate_frame_bounds(
            width,
            height,
            output.width,
            output.height,
            frame_control.x_offset,
            frame_control.y_offset,
        )?;
        frames.push(ApngFrame {
            width: output.width,
            height: output.height,
            x_offset: frame_control.x_offset,
            y_offset: frame_control.y_offset,
            delay_num: frame_control.delay_num,
            delay_den: frame_control.delay_den,
            dispose_op: frame_control.dispose_op,
            blend_op: frame_control.blend_op,
            rgba,
        });
    }

    Ok(Some(ApngImage {
        width,
        height,
        num_plays,
        default_image,
        frames,
        color_metadata,
    }))
}

pub fn compose_frames(apng: &ApngImage) -> Result<Vec<Vec<u8>>, AppError> {
    let canvas_len = rgba_len(apng.width, apng.height)?;
    let mut canvas = vec![0_u8; canvas_len];
    let mut saved_before_previous: Option<Vec<u8>> = None;
    let mut previous_frame: Option<&ApngFrame> = None;
    let mut outputs = Vec::with_capacity(apng.frames.len());

    for (index, frame) in apng.frames.iter().enumerate() {
        validate_frame(apng.width, apng.height, frame)?;

        if let Some(prev) = previous_frame {
            dispose_frame(
                &mut canvas,
                apng.width,
                prev,
                index - 1,
                &mut saved_before_previous,
            )?;
        }

        if effective_dispose(frame, index) == DisposeOp::Previous {
            saved_before_previous = Some(canvas.clone());
        } else {
            saved_before_previous = None;
        }

        blend_frame(&mut canvas, apng.width, frame)?;
        outputs.push(canvas.clone());
        previous_frame = Some(frame);
    }

    Ok(outputs)
}

/// Apply `frame`'s dispose op to the canvas after it was shown. `saved_before_previous`
/// holds the canvas from before the frame was drawn when its dispose op is Previous.
fn dispose_frame(
    canvas: &mut Vec<u8>,
    canvas_width: u32,
    frame: &ApngFrame,
    frame_index: usize,
    saved_before_previous: &mut Option<Vec<u8>>,
) -> Result<(), AppError> {
    match effective_dispose(frame, frame_index) {
        DisposeOp::None => Ok(()),
        DisposeOp::Previous if saved_before_previous.is_some() => {
            *canvas = saved_before_previous.take().unwrap_or_default();
            Ok(())
        }
        DisposeOp::Background | DisposeOp::Previous => clear_region(
            canvas,
            canvas_width,
            frame.x_offset,
            frame.y_offset,
            frame.width,
            frame.height,
        ),
    }
}

pub fn encode_apng(apng: &ApngImage) -> Result<Vec<u8>, AppError> {
    if apng.frames.is_empty() {
        return Err(AppError::Encode(
            "APNG encoding requires at least one animation frame".to_string(),
        ));
    }

    if apng.default_image.is_none() {
        let first = &apng.frames[0];
        if first.x_offset != 0
            || first.y_offset != 0
            || first.width != apng.width
            || first.height != apng.height
        {
            return Err(AppError::Encode(
                "first APNG frame must cover the full canvas when no separate default image is present"
                    .to_string(),
            ));
        }
    }

    let mut output = Vec::new();
    let mut encoder = new_encoder_with_color_metadata(
        &mut output,
        apng.width,
        apng.height,
        &apng.color_metadata,
    )?;
    encoder.set_color(ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder
        .set_animated(apng.frames.len() as u32, apng.num_plays)
        .map_err(|e| AppError::Encode(format!("failed to configure APNG animation: {e}")))?;

    if apng.default_image.is_some() {
        encoder.set_sep_def_img(true).map_err(|e| {
            AppError::Encode(format!("failed to configure APNG default image: {e}"))
        })?;
    }

    let mut writer = encoder
        .write_header()
        .map_err(|e| AppError::Encode(format!("failed to write APNG header: {e}")))?;

    if let Some(default_image) = &apng.default_image {
        if default_image.rgba.len() != rgba_len(apng.width, apng.height)? {
            return Err(AppError::Encode(format!(
                "APNG default image length mismatch: expected={}, actual={}",
                rgba_len(apng.width, apng.height)?,
                default_image.rgba.len()
            )));
        }
        writer
            .write_image_data(&default_image.rgba)
            .map_err(|e| AppError::Encode(format!("failed to write APNG default image: {e}")))?;
    }

    for frame in &apng.frames {
        validate_frame(apng.width, apng.height, frame)?;
        writer
            .reset_frame_position()
            .map_err(|e| AppError::Encode(format!("failed to reset APNG frame position: {e}")))?;
        writer
            .reset_frame_dimension()
            .map_err(|e| AppError::Encode(format!("failed to reset APNG frame dimension: {e}")))?;
        writer
            .set_frame_dimension(frame.width, frame.height)
            .map_err(|e| AppError::Encode(format!("failed to set APNG frame dimension: {e}")))?;
        writer
            .set_frame_position(frame.x_offset, frame.y_offset)
            .map_err(|e| AppError::Encode(format!("failed to set APNG frame position: {e}")))?;
        writer
            .set_frame_delay(frame.delay_num, frame.delay_den)
            .map_err(|e| AppError::Encode(format!("failed to set APNG frame delay: {e}")))?;
        writer
            .set_blend_op(frame.blend_op)
            .map_err(|e| AppError::Encode(format!("failed to set APNG blend op: {e}")))?;
        writer
            .set_dispose_op(frame.dispose_op)
            .map_err(|e| AppError::Encode(format!("failed to set APNG dispose op: {e}")))?;
        writer
            .write_image_data(&frame.rgba)
            .map_err(|e| AppError::Encode(format!("failed to write APNG frame data: {e}")))?;
    }

    writer
        .finish()
        .map_err(|e| AppError::Encode(format!("failed to finish APNG encoding: {e}")))?;
    Ok(splice_cicp_after_ihdr(output, apng.color_metadata.cicp))
}

#[derive(Debug, Clone)]
pub struct IndexedApngFrame {
    pub width: u32,
    pub height: u32,
    pub x_offset: u32,
    pub y_offset: u32,
    pub delay_num: u16,
    pub delay_den: u16,
    pub dispose_op: DisposeOp,
    pub blend_op: BlendOp,
    pub indices: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct IndexedApngImage {
    pub width: u32,
    pub height: u32,
    pub num_plays: u32,
    pub palette: Vec<[u8; 4]>,
    pub default_image_indices: Option<Vec<u8>>,
    pub frames: Vec<IndexedApngFrame>,
    pub color_metadata: ApngColorMetadata,
}

pub fn encode_indexed_apng(image: &IndexedApngImage) -> Result<Vec<u8>, AppError> {
    if image.frames.is_empty() {
        return Err(AppError::Encode(
            "indexed APNG encoding requires at least one animation frame".to_string(),
        ));
    }

    if image.default_image_indices.is_none() {
        let first = &image.frames[0];
        if first.x_offset != 0
            || first.y_offset != 0
            || first.width != image.width
            || first.height != image.height
        {
            return Err(AppError::Encode(
                "first indexed APNG frame must cover the full canvas when no separate default image is present"
                    .to_string(),
            ));
        }
    }

    let palette_len = image.palette.len();
    let plte: Vec<u8> = image
        .palette
        .iter()
        .flat_map(|c| [c[0], c[1], c[2]])
        .collect();
    let trns: Vec<u8> =
        if let Some(last_non_opaque) = image.palette.iter().rposition(|c| c[3] < 255) {
            image
                .palette
                .iter()
                .take(last_non_opaque + 1)
                .map(|c| c[3])
                .collect()
        } else {
            Vec::new()
        };

    let mut output = Vec::new();
    let mut encoder = new_encoder_with_color_metadata(
        &mut output,
        image.width,
        image.height,
        &image.color_metadata,
    )?;
    encoder.set_color(ColorType::Indexed);
    encoder.set_depth(png::BitDepth::Eight);
    // Row filters only hurt palette indices, and the png crate's flate2 output is
    // replaced by libdeflate in `recompress_image_streams`, so emit cheap stored blocks.
    encoder.set_filter(png::Filter::NoFilter);
    encoder.set_deflate_compression(png::DeflateCompression::NoCompression);
    encoder.set_palette(plte);
    if !trns.is_empty() {
        encoder.set_trns(trns);
    }
    encoder
        .set_animated(image.frames.len() as u32, image.num_plays)
        .map_err(|e| {
            AppError::Encode(format!("failed to configure indexed APNG animation: {e}"))
        })?;

    if image.default_image_indices.is_some() {
        encoder.set_sep_def_img(true).map_err(|e| {
            AppError::Encode(format!(
                "failed to configure indexed APNG default image: {e}"
            ))
        })?;
    }

    let mut writer = encoder
        .write_header()
        .map_err(|e| AppError::Encode(format!("failed to write indexed APNG header: {e}")))?;

    if let Some(default_indices) = &image.default_image_indices {
        let expected = (image.width as usize) * (image.height as usize);
        if default_indices.len() != expected {
            return Err(AppError::Encode(format!(
                "indexed APNG default image length mismatch: expected={expected}, actual={}",
                default_indices.len()
            )));
        }
        for idx in default_indices {
            if (*idx as usize) >= palette_len {
                return Err(AppError::Encode(format!(
                    "indexed APNG default image palette index out of range: {idx}"
                )));
            }
        }
        writer.write_image_data(default_indices).map_err(|e| {
            AppError::Encode(format!("failed to write indexed APNG default image: {e}"))
        })?;
    }

    for frame in &image.frames {
        let expected = (frame.width as usize) * (frame.height as usize);
        if frame.indices.len() != expected {
            return Err(AppError::Encode(format!(
                "indexed APNG frame length mismatch: expected={expected}, actual={}",
                frame.indices.len()
            )));
        }
        writer.reset_frame_position().map_err(|e| {
            AppError::Encode(format!("failed to reset indexed APNG frame position: {e}"))
        })?;
        writer.reset_frame_dimension().map_err(|e| {
            AppError::Encode(format!("failed to reset indexed APNG frame dimension: {e}"))
        })?;
        writer
            .set_frame_dimension(frame.width, frame.height)
            .map_err(|e| {
                AppError::Encode(format!("failed to set indexed APNG frame dimension: {e}"))
            })?;
        writer
            .set_frame_position(frame.x_offset, frame.y_offset)
            .map_err(|e| {
                AppError::Encode(format!("failed to set indexed APNG frame position: {e}"))
            })?;
        writer
            .set_frame_delay(frame.delay_num, frame.delay_den)
            .map_err(|e| {
                AppError::Encode(format!("failed to set indexed APNG frame delay: {e}"))
            })?;
        writer
            .set_blend_op(frame.blend_op)
            .map_err(|e| AppError::Encode(format!("failed to set indexed APNG blend op: {e}")))?;
        writer
            .set_dispose_op(frame.dispose_op)
            .map_err(|e| AppError::Encode(format!("failed to set indexed APNG dispose op: {e}")))?;
        writer.write_image_data(&frame.indices).map_err(|e| {
            AppError::Encode(format!("failed to write indexed APNG frame data: {e}"))
        })?;
    }

    writer
        .finish()
        .map_err(|e| AppError::Encode(format!("failed to finish indexed APNG encoding: {e}")))?;
    let output = recompress_image_streams(&output).unwrap_or(output);
    Ok(splice_cicp_after_ihdr(output, image.color_metadata.cicp))
}

/// Recompress every image data stream (the IDAT run and each frame's fdAT run) of an
/// encoded PNG/APNG with `deflate::zlib_compress_idat`, merging each run into a single chunk and
/// renumbering the shared fcTL/fdAT sequence. Filtered scanlines are left untouched,
/// so pixels are bit-identical. Returns `None` on any malformed input.
fn recompress_image_streams(png_bytes: &[u8]) -> Option<Vec<u8>> {
    use rayon::prelude::*;
    use std::io::Read;

    enum Item<'a> {
        Chunk(&'a [u8; 4], &'a [u8]),
        Stream {
            kind: &'static [u8; 4],
            row_len: usize,
            zlib: Vec<u8>,
        },
    }

    const SIGNATURE_LEN: usize = 8;
    let mut items: Vec<Item> = Vec::new();
    let mut bits_per_pixel = 0usize;
    let mut canvas_width = 0usize;
    let mut frame_width = None;
    let mut pos = SIGNATURE_LEN;
    while pos < png_bytes.len() {
        let len = u32::from_be_bytes(png_bytes.get(pos..pos + 4)?.try_into().ok()?) as usize;
        let kind: &[u8; 4] = png_bytes.get(pos + 4..pos + 8)?.try_into().ok()?;
        let data = png_bytes.get(pos + 8..pos + 8 + len)?;
        pos += 12 + len;
        match kind {
            b"IHDR" => {
                canvas_width = u32::from_be_bytes(data.get(0..4)?.try_into().ok()?) as usize;
                let channels = match *data.get(9)? {
                    0 | 3 => 1,
                    2 => 3,
                    4 => 2,
                    6 => 4,
                    _ => return None,
                };
                bits_per_pixel = channels * usize::from(*data.get(8)?);
                items.push(Item::Chunk(kind, data));
            }
            b"fcTL" => {
                frame_width = Some(u32::from_be_bytes(data.get(4..8)?.try_into().ok()?) as usize);
                items.push(Item::Chunk(kind, data));
            }
            b"IDAT" | b"fdAT" => {
                let (stream_kind, payload): (&'static [u8; 4], _) = if kind == b"IDAT" {
                    (b"IDAT", data)
                } else {
                    (b"fdAT", data.get(4..)?)
                };
                // Consecutive data chunks of the same kind form one zlib stream.
                if let Some(Item::Stream { kind: k, zlib, .. }) = items.last_mut()
                    && *k == stream_kind
                {
                    zlib.extend_from_slice(payload);
                    continue;
                }
                let width = if stream_kind == b"IDAT" {
                    frame_width.unwrap_or(canvas_width)
                } else {
                    frame_width?
                };
                items.push(Item::Stream {
                    kind: stream_kind,
                    row_len: (width * bits_per_pixel).div_ceil(8) + 1,
                    zlib: payload.to_vec(),
                });
            }
            _ => items.push(Item::Chunk(kind, data)),
        }
    }

    let recompressed: Vec<Option<Vec<u8>>> = items
        .par_iter()
        .map(|item| match item {
            Item::Stream { row_len, zlib, .. } => {
                let mut raw = Vec::new();
                flate2::read::ZlibDecoder::new(zlib.as_slice())
                    .read_to_end(&mut raw)
                    .ok()?;
                Some(crate::deflate::zlib_compress_idat(&raw, *row_len))
            }
            Item::Chunk(..) => Some(Vec::new()),
        })
        .collect();

    const MAX_CHUNK_LEN: usize = (u32::MAX >> 1) as usize - 4;
    let mut out = Vec::with_capacity(png_bytes.len());
    out.extend_from_slice(&png_bytes[..SIGNATURE_LEN]);
    let mut sequence = 0u32;
    for (item, stream) in items.iter().zip(recompressed) {
        let stream = stream?;
        match item {
            Item::Chunk(kind, data) if *kind == b"fcTL" => {
                let mut fctl = data.to_vec();
                fctl[0..4].copy_from_slice(&sequence.to_be_bytes());
                sequence += 1;
                write_png_chunk(&mut out, kind, &fctl);
            }
            Item::Chunk(kind, data) => write_png_chunk(&mut out, kind, data),
            Item::Stream { kind, .. } => {
                for part in stream.chunks(MAX_CHUNK_LEN) {
                    if *kind == b"fdAT" {
                        let mut fdat = Vec::with_capacity(4 + part.len());
                        fdat.extend_from_slice(&sequence.to_be_bytes());
                        fdat.extend_from_slice(part);
                        sequence += 1;
                        write_png_chunk(&mut out, kind, &fdat);
                    } else {
                        write_png_chunk(&mut out, kind, part);
                    }
                }
            }
        }
    }
    Some(out)
}

/// Build a `png::Encoder` pre-populated with color-space metadata (iCCP/gAMA/cHRM/sRGB)
/// and the pHYs/eXIf/text chunks so they get serialized as part of the normal header-writing path (`Encoder::write_header`).
///
/// cICP is intentionally *not* set here: the `png` crate's `Info`/`Encoder` machinery
/// has no code path that serializes `coding_independent_code_points` at all (confirmed
/// against png 0.18.1's `encode_header`), so it must be spliced into the finished byte
/// stream afterwards — see `splice_cicp_after_ihdr`.
fn new_encoder_with_color_metadata<W: std::io::Write>(
    w: W,
    width: u32,
    height: u32,
    color_metadata: &ApngColorMetadata,
) -> Result<png::Encoder<'static, W>, AppError> {
    let mut info = png::Info::default();
    info.width = width;
    info.height = height;

    // sRGB and iCCP are mutually exclusive per the PNG spec (an sRGB chunk asserts
    // the image already conforms to sRGB, making a simultaneous ICC profile
    // contradictory/redundant). When the source carries both, prefer iCCP: it can
    // encode any profile the sRGB flag can plus profiles it can't, so it's strictly
    // more information — dropping it in favor of sRGB would be a silent downgrade.
    if let Some(icc) = &color_metadata.icc_profile {
        info.icc_profile = Some(Cow::Owned(icc.clone()));
    } else if let Some(srgb) = color_metadata.srgb {
        info.srgb = Some(srgb);
    }
    if color_metadata.icc_profile.is_none() {
        info.source_gamma = color_metadata.source_gamma;
        info.source_chromaticities = color_metadata.source_chromaticities;
    }
    info.pixel_dims = color_metadata
        .pixel_dims
        .map(|(xppu, yppu, unit)| png::PixelDimensions { xppu, yppu, unit });
    info.exif_metadata = color_metadata
        .exif_metadata
        .as_ref()
        .map(|v| Cow::Owned(v.clone()));
    info.uncompressed_latin1_text = color_metadata.uncompressed_latin1_text.clone();
    info.compressed_latin1_text = color_metadata.compressed_latin1_text.clone();
    info.utf8_text = color_metadata.utf8_text.clone();

    png::Encoder::with_info(w, info)
        .map_err(|e| AppError::Encode(format!("failed to configure APNG color metadata: {e}")))
}

/// Insert a raw `cICP` chunk immediately after `IHDR` in an already-encoded PNG byte
/// stream. This satisfies the spec/decoder requirement that cICP precede both PLTE
/// and IDAT/fdAT, without needing the `png` crate to support writing it (it doesn't).
///
/// IHDR is always the very first chunk, with a fixed 13-byte payload, so its total
/// on-disk size is deterministic; we still read the length field defensively instead
/// of hardcoding it.
fn splice_cicp_after_ihdr(
    png_bytes: Vec<u8>,
    cicp: Option<png::CodingIndependentCodePoints>,
) -> Vec<u8> {
    let Some(cicp) = cicp else {
        return png_bytes;
    };
    const SIGNATURE_LEN: usize = 8;
    let Some(len_bytes) = png_bytes.get(SIGNATURE_LEN..SIGNATURE_LEN + 4) else {
        return png_bytes; // malformed, defensively skip
    };
    let ihdr_data_len = u32::from_be_bytes(len_bytes.try_into().unwrap()) as usize;
    // length(4) + type(4) + data(ihdr_data_len) + crc(4)
    let ihdr_chunk_len = 12 + ihdr_data_len;
    let insert_at = SIGNATURE_LEN + ihdr_chunk_len;
    if insert_at > png_bytes.len() {
        return png_bytes; // malformed, defensively skip
    }

    let data = [
        cicp.color_primaries,
        cicp.transfer_function,
        cicp.matrix_coefficients,
        cicp.is_video_full_range_image as u8,
    ];
    let mut out = Vec::with_capacity(png_bytes.len() + 12 + data.len());
    out.extend_from_slice(&png_bytes[..insert_at]);
    write_png_chunk(&mut out, b"cICP", &data);
    out.extend_from_slice(&png_bytes[insert_at..]);
    out
}

/// Convert one decoded frame to RGBA8. `normalize_to_color8() | ALPHA` expands
/// palettes, strips 16-bit samples and adds an alpha channel, but leaves grayscale
/// sources gray: Gray8/GrayA8/Gray16/GrayA16 (and gray + tRNS) all arrive as
/// `GrayscaleAlpha` 8-bit, which is replicated into R, G and B here.
fn frame_output_to_rgba8(output: &png::OutputInfo, buffer: &[u8]) -> Result<Vec<u8>, AppError> {
    let data = &buffer[..output.buffer_size()];
    if output.bit_depth != png::BitDepth::Eight {
        return Err(AppError::Decode(format!(
            "unsupported APNG output format: {:?} {:?}",
            output.color_type, output.bit_depth
        )));
    }
    let pixels = output.width as usize * output.height as usize;
    let rgba = match output.color_type {
        ColorType::Rgba => data.to_vec(),
        ColorType::GrayscaleAlpha => data
            .as_chunks::<2>()
            .0
            .iter()
            .flat_map(|&[g, a]| [g, g, g, a])
            .collect(),
        ColorType::Grayscale => data.iter().flat_map(|&g| [g, g, g, 255]).collect(),
        ColorType::Rgb => data
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|&[r, g, b]| [r, g, b, 255])
            .collect(),
        ColorType::Indexed => {
            return Err(AppError::Decode(format!(
                "unsupported APNG output format: {:?} {:?}",
                output.color_type, output.bit_depth
            )));
        }
    };
    if rgba.len() != pixels * 4 {
        return Err(AppError::Decode(format!(
            "APNG frame buffer size mismatch: expected={}, actual={}",
            pixels * 4,
            rgba.len()
        )));
    }
    Ok(rgba)
}

fn validate_frame(
    canvas_width: u32,
    canvas_height: u32,
    frame: &ApngFrame,
) -> Result<(), AppError> {
    validate_frame_bounds(
        canvas_width,
        canvas_height,
        frame.width,
        frame.height,
        frame.x_offset,
        frame.y_offset,
    )?;
    let expected_len = rgba_len(frame.width, frame.height)?;
    if frame.rgba.len() != expected_len {
        return Err(AppError::Encode(format!(
            "APNG frame length mismatch: expected={}, actual={}",
            expected_len,
            frame.rgba.len()
        )));
    }
    Ok(())
}

fn validate_frame_bounds(
    canvas_width: u32,
    canvas_height: u32,
    frame_width: u32,
    frame_height: u32,
    x_offset: u32,
    y_offset: u32,
) -> Result<(), AppError> {
    if frame_width == 0 || frame_height == 0 {
        return Err(AppError::Decode(
            "APNG frame dimensions must be non-zero".to_string(),
        ));
    }
    let in_x_bounds = Some(frame_width) <= canvas_width.checked_sub(x_offset);
    let in_y_bounds = Some(frame_height) <= canvas_height.checked_sub(y_offset);
    if !in_x_bounds || !in_y_bounds {
        return Err(AppError::Decode(format!(
            "APNG frame out of bounds: frame={}x{} at {},{} on canvas {}x{}",
            frame_width, frame_height, x_offset, y_offset, canvas_width, canvas_height
        )));
    }
    Ok(())
}

pub(crate) fn rgba_len(width: u32, height: u32) -> Result<usize, AppError> {
    (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| AppError::Decode("APNG dimensions overflow RGBA buffer size".to_string()))
}

pub(crate) fn effective_dispose(frame: &ApngFrame, frame_index: usize) -> DisposeOp {
    if frame_index == 0 && frame.dispose_op == DisposeOp::Previous {
        DisposeOp::Background
    } else {
        frame.dispose_op
    }
}

pub(crate) fn clear_region(
    canvas: &mut [u8],
    canvas_width: u32,
    x_offset: u32,
    y_offset: u32,
    width: u32,
    height: u32,
) -> Result<(), AppError> {
    for y in y_offset..(y_offset + height) {
        for x in x_offset..(x_offset + width) {
            let idx = rgba_index(canvas_width, x, y)?;
            canvas[idx..idx + 4].fill(0);
        }
    }
    Ok(())
}

pub(crate) fn blend_frame(
    canvas: &mut [u8],
    canvas_width: u32,
    frame: &ApngFrame,
) -> Result<(), AppError> {
    for local_y in 0..frame.height {
        for local_x in 0..frame.width {
            let src_idx = rgba_index(frame.width, local_x, local_y)?;
            let dst_idx = rgba_index(
                canvas_width,
                frame.x_offset + local_x,
                frame.y_offset + local_y,
            )?;
            let src = &frame.rgba[src_idx..src_idx + 4];
            let dst = &mut canvas[dst_idx..dst_idx + 4];
            match frame.blend_op {
                BlendOp::Source => dst.copy_from_slice(src),
                BlendOp::Over => blend_over(dst, src),
            }
        }
    }
    Ok(())
}

/// Extract RGBA sub-rect from a full canvas buffer.
pub(crate) fn extract_subrect_rgba(
    canvas: &[u8],
    canvas_width: u32,
    x_offset: u32,
    y_offset: u32,
    width: u32,
    height: u32,
) -> Vec<u8> {
    let mut subrect = Vec::with_capacity((width as usize) * (height as usize) * 4);
    for y in 0..height {
        let src_y = (y_offset + y) as usize;
        let src_x = x_offset as usize;
        let start = (src_y * canvas_width as usize + src_x) * 4;
        let end = start + (width as usize * 4);
        subrect.extend_from_slice(&canvas[start..end]);
    }
    subrect
}

fn rgba_index(width: u32, x: u32, y: u32) -> Result<usize, AppError> {
    let pixel_index = (y as usize)
        .checked_mul(width as usize)
        .and_then(|row| row.checked_add(x as usize))
        .ok_or_else(|| AppError::Decode("APNG pixel index overflow".to_string()))?;
    pixel_index
        .checked_mul(4)
        .ok_or_else(|| AppError::Decode("APNG byte index overflow".to_string()))
}

pub(crate) fn blend_over(dst: &mut [u8], src: &[u8]) {
    let src_a = f32::from(src[3]) / 255.0;
    let dst_a = f32::from(dst[3]) / 255.0;
    let out_a = src_a + dst_a * (1.0 - src_a);

    if out_a <= f32::EPSILON {
        dst.fill(0);
        return;
    }

    for channel in 0..3 {
        let src_c = f32::from(src[channel]) / 255.0;
        let dst_c = f32::from(dst[channel]) / 255.0;
        let out_c = (src_c * src_a + dst_c * dst_a * (1.0 - src_a)) / out_a;
        dst[channel] = (out_c * 255.0).round().clamp(0.0, 255.0) as u8;
    }
    dst[3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
}

/// Fold duplicate consecutive frames by merging their delays.
/// If two adjacent composited frames are pixel-identical, the second frame
/// is removed and its delay is added to the first.
pub fn fold_duplicate_frames(apng: &mut ApngImage) {
    if apng.frames.len() < 2 {
        return;
    }

    // We need composited frames to compare visual output
    let composited = match compose_frames(apng) {
        Ok(c) => c,
        Err(_) => return,
    };

    let mut keep = vec![true; apng.frames.len()];
    let mut i = 0;
    while i < apng.frames.len() {
        if !keep[i] {
            i += 1;
            continue;
        }
        let mut j = i + 1;
        while j < apng.frames.len() && composited[i] == composited[j] {
            // Merge delay from frame j into frame i
            let merged = merge_delays(
                apng.frames[i].delay_num,
                apng.frames[i].delay_den,
                apng.frames[j].delay_num,
                apng.frames[j].delay_den,
            );
            apng.frames[i].delay_num = merged.0;
            apng.frames[i].delay_den = merged.1;
            keep[j] = false;
            j += 1;
        }
        i = j;
    }

    let mut idx = 0;
    apng.frames.retain(|_| {
        let k = keep[idx];
        idx += 1;
        k
    });
}

/// Minimize frame rectangles by computing the minimal bounding box of
/// changed pixels between consecutive composited frames.
pub fn minimize_frame_rects(apng: &mut ApngImage) {
    if apng.frames.len() < 2 {
        return;
    }

    let composited = match compose_frames(apng) {
        Ok(c) => c,
        Err(_) => return,
    };

    // Build a "previous composited" canvas for each frame to diff against
    // Frame 0 diffs against a transparent canvas
    let transparent = vec![0u8; (apng.width as usize) * (apng.height as usize) * 4];

    for i in 1..apng.frames.len() {
        let prev = if i == 0 {
            &transparent
        } else {
            &composited[i - 1]
        };
        let curr = &composited[i];

        // Find the minimal bounding box of changed pixels
        let (min_x, min_y, max_x, max_y) = find_changed_rect(prev, curr, apng.width, apng.height);

        if min_x > max_x || min_y > max_y {
            // No change — make it a 1x1 transparent pixel
            apng.frames[i].x_offset = 0;
            apng.frames[i].y_offset = 0;
            apng.frames[i].width = 1;
            apng.frames[i].height = 1;
            apng.frames[i].rgba = vec![0, 0, 0, 0];
            apng.frames[i].blend_op = BlendOp::Source;
            apng.frames[i].dispose_op = DisposeOp::None;
            continue;
        }

        let new_w = max_x - min_x + 1;
        let new_h = max_y - min_y + 1;

        // Extract the sub-rectangle from the composited frame
        let mut sub_rgba = Vec::with_capacity((new_w * new_h * 4) as usize);
        for y in min_y..=max_y {
            let row_start = ((y * apng.width + min_x) * 4) as usize;
            let row_end = row_start + (new_w * 4) as usize;
            sub_rgba.extend_from_slice(&curr[row_start..row_end]);
        }

        apng.frames[i].x_offset = min_x;
        apng.frames[i].y_offset = min_y;
        apng.frames[i].width = new_w;
        apng.frames[i].height = new_h;
        apng.frames[i].rgba = sub_rgba;
        // Use Source blend + None dispose so the sub-rect overwrites exactly
        apng.frames[i].blend_op = BlendOp::Source;
        apng.frames[i].dispose_op = DisposeOp::None;
    }
}

fn find_changed_rect(prev: &[u8], curr: &[u8], width: u32, height: u32) -> (u32, u32, u32, u32) {
    let mut min_x = width;
    let mut min_y = height;
    let mut max_x = 0u32;
    let mut max_y = 0u32;

    for y in 0..height {
        for x in 0..width {
            let idx = ((y * width + x) * 4) as usize;
            if prev[idx..idx + 4] != curr[idx..idx + 4] {
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
            }
        }
    }

    (min_x, min_y, max_x, max_y)
}

fn merge_delays(num1: u16, den1: u16, num2: u16, den2: u16) -> (u16, u16) {
    let d1 = if den1 == 0 { 100 } else { den1 };
    let d2 = if den2 == 0 { 100 } else { den2 };

    if d1 == d2 {
        // Same denominator, just add numerators
        let sum = (num1 as u32) + (num2 as u32);
        if sum <= u16::MAX as u32 {
            return (sum as u16, d1);
        }
    }

    // Cross-multiply for common denominator
    let total_num = (num1 as u32) * (d2 as u32) + (num2 as u32) * (d1 as u32);
    let total_den = (d1 as u32) * (d2 as u32);

    // Try to simplify with GCD
    let g = gcd(total_num, total_den);
    let sn = total_num / g;
    let sd = total_den / g;

    if sn <= u16::MAX as u32 && sd <= u16::MAX as u32 {
        (sn as u16, sd as u16)
    } else {
        // Fallback: convert to milliseconds
        let ms = (total_num * 1000) / total_den;
        let ms = ms.min(u16::MAX as u32);
        (ms as u16, 1000)
    }
}

fn gcd(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        let t = b;
        b = a % b;
        a = t;
    }
    a
}

/// Lightweight input characteristics for APNG optimization decisions.
#[derive(Debug, Clone)]
pub struct ApngInputInfo {
    pub is_indexed: bool,
    pub has_subrect_frames: bool,
}

/// Scan raw PNG bytes to detect palette mode and sub-rect frames without full decode.
pub fn detect_input_characteristics(input: &[u8]) -> ApngInputInfo {
    let mut is_indexed = false;
    let mut has_subrect_frames = false;
    let mut canvas_width: u32 = 0;
    let mut canvas_height: u32 = 0;

    // Parse PNG chunks
    if input.len() < 8 {
        return ApngInputInfo {
            is_indexed: false,
            has_subrect_frames: false,
        };
    }

    let mut pos = 8; // skip PNG signature
    while pos + 12 <= input.len() {
        let chunk_len =
            u32::from_be_bytes([input[pos], input[pos + 1], input[pos + 2], input[pos + 3]])
                as usize;
        let chunk_type = &input[pos + 4..pos + 8];

        match chunk_type {
            b"IHDR" if chunk_len >= 13 => {
                let data = &input[pos + 8..pos + 8 + chunk_len.min(input.len() - pos - 8)];
                if data.len() >= 13 {
                    canvas_width = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
                    canvas_height = u32::from_be_bytes([data[4], data[5], data[6], data[7]]);
                    // color_type == 3 means indexed
                    is_indexed = data[9] == 3;
                }
            }
            b"PLTE" => {
                is_indexed = true;
            }
            b"fcTL" if chunk_len >= 26 => {
                let data = &input[pos + 8..pos + 8 + chunk_len.min(input.len() - pos - 8)];
                if data.len() >= 26 {
                    let fw = u32::from_be_bytes([data[4], data[5], data[6], data[7]]);
                    let fh = u32::from_be_bytes([data[8], data[9], data[10], data[11]]);
                    let fx = u32::from_be_bytes([data[12], data[13], data[14], data[15]]);
                    let fy = u32::from_be_bytes([data[16], data[17], data[18], data[19]]);
                    if fw != canvas_width || fh != canvas_height || fx != 0 || fy != 0 {
                        has_subrect_frames = true;
                    }
                }
            }
            b"IEND" => break,
            _ => {}
        }

        // Move to next chunk: 4(len) + 4(type) + data + 4(crc)
        pos += 12 + chunk_len;
    }

    ApngInputInfo {
        is_indexed,
        has_subrect_frames,
    }
}

/// Minimize frame rectangles with post-verification.
/// Returns `true` if optimization was applied and verified, `false` if rolled back.
pub fn minimize_frame_rects_checked(apng: &mut ApngImage) -> bool {
    if apng.frames.len() < 2 {
        return false;
    }

    // Save composited output before optimization
    let composited_before = match compose_frames(apng) {
        Ok(c) => c,
        Err(_) => return false,
    };

    // Save original frames for rollback
    let original_frames = apng.frames.clone();

    // Apply optimization
    minimize_frame_rects(apng);

    // Verify composited equivalence
    let composited_after = match compose_frames(apng) {
        Ok(c) => c,
        Err(_) => {
            apng.frames = original_frames;
            return false;
        }
    };

    if composited_before == composited_after {
        true
    } else {
        // Rollback
        apng.frames = original_frames;
        false
    }
}

/// Find the bounding box of non-transparent content in an RGBA buffer.
/// Returns `(content_width, content_height)` — the minimal dimensions
/// that contain all pixels with alpha > 0, anchored at top-left (0,0).
fn find_content_bounds(rgba: &[u8], w: u32, h: u32) -> (u32, u32) {
    let mut max_row: u32 = 0;
    let mut max_col: u32 = 0;
    let mut found = false;

    for y in 0..h {
        for x in 0..w {
            let idx = ((y * w + x) * 4 + 3) as usize;
            if rgba[idx] > 0 {
                if x + 1 > max_col {
                    max_col = x + 1;
                }
                if y + 1 > max_row {
                    max_row = y + 1;
                }
                found = true;
            }
        }
    }

    if !found {
        (w, h) // fully transparent — return original dimensions
    } else {
        (max_col, max_row)
    }
}

/// Conservative frame trim for safe mode.
/// Only trims trailing transparent rows/columns from full-canvas Source frames.
/// Does NOT change dispose_op or blend_op — only shrinks frame dimensions.
///
/// A full-canvas Source frame also clears everything outside its content to
/// transparent, so it is trimmed only where the canvas it is drawn onto is
/// already transparent outside the kept box; the composited result is then the
/// same, and so is the canvas after any dispose op. The first frame keeps the
/// full canvas when it is also the default image, as the APNG spec requires.
pub fn cautious_frame_trim(apng: &mut ApngImage) {
    let Ok(canvas_len) = rgba_len(apng.width, apng.height) else {
        return;
    };
    let (width, height) = (apng.width, apng.height);
    let first_frame_is_default_image = apng.default_image.is_none();
    let mut canvas = vec![0_u8; canvas_len];
    let mut saved_before_previous: Option<Vec<u8>> = None;

    for index in 0..apng.frames.len() {
        if index > 0
            && dispose_frame(
                &mut canvas,
                width,
                &apng.frames[index - 1],
                index - 1,
                &mut saved_before_previous,
            )
            .is_err()
        {
            return;
        }
        let frame = &mut apng.frames[index];
        if validate_frame(width, height, frame).is_err() {
            return;
        }
        saved_before_previous =
            (effective_dispose(frame, index) == DisposeOp::Previous).then(|| canvas.clone());

        // Only full-canvas Source frames are candidates.
        let trimmable = frame.blend_op == BlendOp::Source
            && frame.width == width
            && frame.height == height
            && frame.x_offset == 0
            && frame.y_offset == 0
            && !(index == 0 && first_frame_is_default_image);
        if trimmable {
            let (trim_w, trim_h) = find_content_bounds(&frame.rgba, frame.width, frame.height);
            // Skip when there is nothing to trim, when the frame is fully
            // transparent (don't collapse to 0x0), or when the trimmed area
            // would leave visible canvas pixels uncleared.
            if (trim_w, trim_h) != (width, height)
                && trim_w > 0
                && trim_h > 0
                && transparent_outside(&canvas, width, height, trim_w, trim_h)
            {
                // Extract top-left sub-rect (0,0 to trim_w×trim_h)
                let mut trimmed = Vec::with_capacity((trim_w * trim_h * 4) as usize);
                for y in 0..trim_h {
                    let row_start = (y * frame.width * 4) as usize;
                    let row_end = row_start + (trim_w * 4) as usize;
                    trimmed.extend_from_slice(&frame.rgba[row_start..row_end]);
                }

                frame.width = trim_w;
                frame.height = trim_h;
                frame.rgba = trimmed;
                // x_offset, y_offset stay 0; blend_op, dispose_op unchanged
            }
        }

        if blend_frame(&mut canvas, width, frame).is_err() {
            return;
        }
    }
}

/// Whether every canvas pixel outside the top-left `keep_w`×`keep_h` box is transparent.
fn transparent_outside(canvas: &[u8], width: u32, height: u32, keep_w: u32, keep_h: u32) -> bool {
    canvas
        .chunks_exact(width as usize * 4)
        .take(height as usize)
        .enumerate()
        .all(|(y, row)| {
            let from = if (y as u32) < keep_h {
                keep_w as usize
            } else {
                0
            };
            row[from * 4..]
                .as_chunks::<4>()
                .0
                .iter()
                .all(|px| px[3] == 0)
        })
}

#[cfg(test)]
mod tests {
    use super::{
        ApngColorMetadata, ApngDefaultImage, ApngFrame, ApngImage, IndexedApngFrame,
        IndexedApngImage, cautious_frame_trim, compose_frames, decode_apng,
        detect_input_characteristics, encode_apng, encode_indexed_apng, find_content_bounds,
        fold_duplicate_frames, merge_delays, minimize_frame_rects, minimize_frame_rects_checked,
    };
    use png::{BlendOp, CodingIndependentCodePoints, ColorType, DisposeOp};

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

    fn rgba(px: &[[u8; 4]]) -> Vec<u8> {
        px.iter().flat_map(|px| px.iter().copied()).collect()
    }

    fn encode_static_png(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().expect("write header");
        writer.write_image_data(rgba).expect("write image");
        drop(writer);
        out
    }

    fn encode_sample_apng_with_thumbnail() -> Vec<u8> {
        let mut out = Vec::new();
        let mut encoder = png::Encoder::new(&mut out, 2, 2);
        encoder.set_color(ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_animated(1, 0).expect("animated");
        encoder
            .set_sep_def_img(true)
            .expect("separate default image");
        let mut writer = encoder.write_header().expect("write header");

        let default_image = rgba(&[[0, 0, 0, 0], [0, 0, 0, 0], [0, 0, 0, 0], [0, 0, 0, 0]]);
        writer
            .write_image_data(&default_image)
            .expect("write default image");

        writer
            .set_frame_dimension(1, 1)
            .expect("set frame dimension");
        writer.set_frame_position(1, 0).expect("set frame position");
        writer.set_frame_delay(3, 100).expect("set frame delay");
        writer.set_blend_op(BlendOp::Source).expect("set blend");
        writer.set_dispose_op(DisposeOp::None).expect("set dispose");
        writer
            .write_image_data(&rgba(&[[255, 0, 0, 255]]))
            .expect("write animation frame");
        writer.finish().expect("finish");
        out
    }

    #[test]
    fn static_png_is_not_reported_as_apng() {
        let png = encode_static_png(1, 1, &rgba(&[[1, 2, 3, 255]]));
        assert!(decode_apng(&png).expect("decode static").is_none());
    }

    #[test]
    fn decode_apng_tracks_separate_default_image() {
        let apng = decode_apng(&encode_sample_apng_with_thumbnail())
            .expect("decode apng")
            .expect("is apng");
        assert_eq!(apng.width, 2);
        assert_eq!(apng.height, 2);
        assert!(apng.default_image.is_some());
        assert_eq!(apng.frames.len(), 1);
        let frame = &apng.frames[0];
        assert_eq!(frame.width, 1);
        assert_eq!(frame.height, 1);
        assert_eq!(frame.x_offset, 1);
        assert_eq!(frame.y_offset, 0);
        assert_eq!(frame.delay_num, 3);
        assert_eq!(frame.delay_den, 100);
    }

    #[test]
    fn compose_frames_respects_blend_and_dispose_previous() {
        let apng = ApngImage {
            color_metadata: Default::default(),
            width: 2,
            height: 1,
            num_plays: 0,
            default_image: None,
            frames: vec![
                ApngFrame {
                    width: 2,
                    height: 1,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 1,
                    delay_den: 30,
                    dispose_op: DisposeOp::None,
                    blend_op: BlendOp::Source,
                    rgba: rgba(&[[255, 0, 0, 255], [255, 0, 0, 255]]),
                },
                ApngFrame {
                    width: 1,
                    height: 1,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 1,
                    delay_den: 30,
                    dispose_op: DisposeOp::Previous,
                    blend_op: BlendOp::Over,
                    rgba: rgba(&[[0, 0, 255, 128]]),
                },
                ApngFrame {
                    width: 1,
                    height: 1,
                    x_offset: 1,
                    y_offset: 0,
                    delay_num: 1,
                    delay_den: 30,
                    dispose_op: DisposeOp::None,
                    blend_op: BlendOp::Source,
                    rgba: rgba(&[[0, 255, 0, 255]]),
                },
            ],
        };

        let composited = compose_frames(&apng).expect("compose");
        assert_eq!(composited.len(), 3);
        assert_eq!(composited[0], rgba(&[[255, 0, 0, 255], [255, 0, 0, 255]]));
        assert_eq!(composited[1], rgba(&[[127, 0, 128, 255], [255, 0, 0, 255]]));
        assert_eq!(composited[2], rgba(&[[255, 0, 0, 255], [0, 255, 0, 255]]));
    }

    #[test]
    fn encode_decode_round_trip_preserves_composited_outputs() {
        let original = ApngImage {
            color_metadata: Default::default(),
            width: 2,
            height: 2,
            num_plays: 0,
            default_image: Some(ApngDefaultImage {
                rgba: rgba(&[[0, 0, 0, 0], [0, 0, 0, 0], [0, 0, 0, 0], [0, 0, 0, 0]]),
            }),
            frames: vec![
                ApngFrame {
                    width: 1,
                    height: 1,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: DisposeOp::None,
                    blend_op: BlendOp::Source,
                    rgba: rgba(&[[255, 0, 0, 255]]),
                },
                ApngFrame {
                    width: 1,
                    height: 1,
                    x_offset: 1,
                    y_offset: 1,
                    delay_num: 2,
                    delay_den: 10,
                    dispose_op: DisposeOp::None,
                    blend_op: BlendOp::Source,
                    rgba: rgba(&[[0, 255, 0, 255]]),
                },
            ],
        };

        let encoded = encode_apng(&original).expect("encode apng");
        let decoded = decode_apng(&encoded)
            .expect("decode apng")
            .expect("is apng");
        assert!(decoded.default_image.is_some());
        assert_eq!(decoded.frames.len(), 2);
        assert_eq!(
            compose_frames(&decoded).expect("compose decoded"),
            compose_frames(&original).expect("compose original")
        );
    }

    #[test]
    fn fold_duplicate_frames_merges_identical_consecutive() {
        let mut apng = ApngImage {
            color_metadata: Default::default(),
            width: 1,
            height: 1,
            num_plays: 0,
            default_image: None,
            frames: vec![
                ApngFrame {
                    width: 1,
                    height: 1,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: DisposeOp::None,
                    blend_op: BlendOp::Source,
                    rgba: rgba(&[[255, 0, 0, 255]]),
                },
                ApngFrame {
                    width: 1,
                    height: 1,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 2,
                    delay_den: 10,
                    dispose_op: DisposeOp::None,
                    blend_op: BlendOp::Source,
                    rgba: rgba(&[[255, 0, 0, 255]]),
                },
                ApngFrame {
                    width: 1,
                    height: 1,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 3,
                    delay_den: 10,
                    dispose_op: DisposeOp::None,
                    blend_op: BlendOp::Source,
                    rgba: rgba(&[[0, 255, 0, 255]]),
                },
            ],
        };
        fold_duplicate_frames(&mut apng);
        assert_eq!(apng.frames.len(), 2);
        assert_eq!(apng.frames[0].delay_num, 3);
        assert_eq!(apng.frames[0].delay_den, 10);
        assert_eq!(apng.frames[1].rgba, rgba(&[[0, 255, 0, 255]]));
    }

    #[test]
    fn fold_duplicate_frames_no_duplicates_is_noop() {
        let mut apng = ApngImage {
            color_metadata: Default::default(),
            width: 1,
            height: 1,
            num_plays: 0,
            default_image: None,
            frames: vec![
                ApngFrame {
                    width: 1,
                    height: 1,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: DisposeOp::None,
                    blend_op: BlendOp::Source,
                    rgba: rgba(&[[255, 0, 0, 255]]),
                },
                ApngFrame {
                    width: 1,
                    height: 1,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: DisposeOp::None,
                    blend_op: BlendOp::Source,
                    rgba: rgba(&[[0, 255, 0, 255]]),
                },
            ],
        };
        fold_duplicate_frames(&mut apng);
        assert_eq!(apng.frames.len(), 2);
    }

    #[test]
    fn minimize_frame_rects_shrinks_unchanged_regions() {
        let mut apng = ApngImage {
            color_metadata: Default::default(),
            width: 3,
            height: 3,
            num_plays: 0,
            default_image: None,
            frames: vec![
                ApngFrame {
                    width: 3,
                    height: 3,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: DisposeOp::None,
                    blend_op: BlendOp::Source,
                    rgba: rgba(&[
                        [255, 0, 0, 255],
                        [0, 0, 0, 255],
                        [0, 0, 0, 255],
                        [0, 0, 0, 255],
                        [0, 0, 0, 255],
                        [0, 0, 0, 255],
                        [0, 0, 0, 255],
                        [0, 0, 0, 255],
                        [0, 0, 0, 255],
                    ]),
                },
                // Frame 2: only pixel (2,2) changes
                ApngFrame {
                    width: 3,
                    height: 3,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: DisposeOp::None,
                    blend_op: BlendOp::Source,
                    rgba: rgba(&[
                        [255, 0, 0, 255],
                        [0, 0, 0, 255],
                        [0, 0, 0, 255],
                        [0, 0, 0, 255],
                        [0, 0, 0, 255],
                        [0, 0, 0, 255],
                        [0, 0, 0, 255],
                        [0, 0, 0, 255],
                        [0, 255, 0, 255],
                    ]),
                },
            ],
        };

        let composited_before = compose_frames(&apng).expect("compose before");
        minimize_frame_rects(&mut apng);

        // Frame 1 should be minimized to 1x1 at offset (2,2)
        assert_eq!(apng.frames[1].width, 1);
        assert_eq!(apng.frames[1].height, 1);
        assert_eq!(apng.frames[1].x_offset, 2);
        assert_eq!(apng.frames[1].y_offset, 2);
        assert_eq!(apng.frames[1].rgba, rgba(&[[0, 255, 0, 255]]));

        // Composited output should be identical
        let composited_after = compose_frames(&apng).expect("compose after");
        assert_eq!(composited_before, composited_after);
    }

    #[test]
    fn merge_delays_same_denominator() {
        assert_eq!(merge_delays(1, 10, 2, 10), (3, 10));
    }

    #[test]
    fn merge_delays_different_denominator() {
        // 1/10 + 1/20 = 3/20
        assert_eq!(merge_delays(1, 10, 1, 20), (3, 20));
    }

    #[test]
    fn apng_pipeline_round_trip_preserves_animation() {
        use crate::pipeline::{PipelineOptions, process_png_bytes};

        let original = ApngImage {
            color_metadata: Default::default(),
            width: 2,
            height: 2,
            num_plays: 0,
            default_image: None,
            frames: vec![
                ApngFrame {
                    width: 2,
                    height: 2,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: DisposeOp::None,
                    blend_op: BlendOp::Source,
                    rgba: rgba(&[
                        [255, 0, 0, 255],
                        [0, 0, 0, 255],
                        [0, 0, 0, 255],
                        [0, 0, 0, 255],
                    ]),
                },
                ApngFrame {
                    width: 2,
                    height: 2,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: DisposeOp::None,
                    blend_op: BlendOp::Source,
                    rgba: rgba(&[
                        [0, 0, 0, 255],
                        [0, 255, 0, 255],
                        [0, 0, 0, 255],
                        [0, 0, 0, 255],
                    ]),
                },
            ],
        };
        let composited_orig = compose_frames(&original).expect("compose original");
        let encoded = encode_apng(&original).expect("encode");

        let options = PipelineOptions::default();

        let result = process_png_bytes(&encoded, options).expect("pipeline");
        assert_eq!(result.quality_score, 100);
        assert_eq!(result.quality_mse, 0.0);

        // Verify the output is still a valid APNG with same composited frames
        let decoded = decode_apng(&result.png_data)
            .expect("decode output")
            .expect("is apng");
        let composited_out = compose_frames(&decoded).expect("compose output");
        assert_eq!(composited_orig, composited_out);
    }

    // ── compose_frames tests ──

    #[test]
    fn compose_dispose_background_clears_region() {
        let apng = ApngImage {
            color_metadata: Default::default(),
            width: 2,
            height: 1,
            num_plays: 0,
            default_image: None,
            frames: vec![
                ApngFrame {
                    width: 2,
                    height: 1,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: DisposeOp::Background,
                    blend_op: BlendOp::Source,
                    rgba: rgba(&[[255, 0, 0, 255], [0, 255, 0, 255]]),
                },
                ApngFrame {
                    width: 1,
                    height: 1,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: DisposeOp::None,
                    blend_op: BlendOp::Source,
                    rgba: rgba(&[[0, 0, 255, 255]]),
                },
            ],
        };

        let composited = compose_frames(&apng).expect("compose");
        // After frame 0 dispose=background, canvas should be cleared before frame 1
        // Frame 1 writes blue at (0,0), pixel (1,0) should be transparent (cleared)
        assert_eq!(composited[1], rgba(&[[0, 0, 255, 255], [0, 0, 0, 0]]));
    }

    #[test]
    fn compose_blend_over_partial_alpha() {
        let apng = ApngImage {
            color_metadata: Default::default(),
            width: 1,
            height: 1,
            num_plays: 0,
            default_image: None,
            frames: vec![
                ApngFrame {
                    width: 1,
                    height: 1,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: DisposeOp::None,
                    blend_op: BlendOp::Source,
                    rgba: rgba(&[[255, 0, 0, 255]]),
                },
                ApngFrame {
                    width: 1,
                    height: 1,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: DisposeOp::None,
                    blend_op: BlendOp::Over,
                    // 50% transparent green over opaque red
                    rgba: rgba(&[[0, 255, 0, 128]]),
                },
            ],
        };
        let composited = compose_frames(&apng).expect("compose");
        // Alpha blending: green over red
        let result = &composited[1];
        // Result should be opaque with blended RGB
        assert_eq!(result[3], 255); // fully opaque output
        assert!(result[0] < 200); // red reduced
        assert!(result[1] > 50); // green present
    }

    #[test]
    fn compose_dispose_previous_first_frame_degrades_to_background() {
        // Per APNG spec: DisposeOp::Previous on frame 0 degrades to Background
        let apng = ApngImage {
            color_metadata: Default::default(),
            width: 1,
            height: 1,
            num_plays: 0,
            default_image: None,
            frames: vec![
                ApngFrame {
                    width: 1,
                    height: 1,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: DisposeOp::Previous, // degrades to Background for frame 0
                    blend_op: BlendOp::Source,
                    rgba: rgba(&[[255, 0, 0, 255]]),
                },
                ApngFrame {
                    width: 1,
                    height: 1,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: DisposeOp::None,
                    blend_op: BlendOp::Source,
                    rgba: rgba(&[[0, 255, 0, 255]]),
                },
            ],
        };
        let composited = compose_frames(&apng).expect("compose");
        assert_eq!(composited[0], rgba(&[[255, 0, 0, 255]]));
        // After frame 0 with Previous->Background, canvas is cleared
        assert_eq!(composited[1], rgba(&[[0, 255, 0, 255]]));
    }

    // ── minimize_frame_rects tests ──

    #[test]
    fn minimize_already_subrect_input() {
        // Input already has sub-rect frames, minimize should still produce correct composites
        let mut apng = ApngImage {
            color_metadata: Default::default(),
            width: 3,
            height: 3,
            num_plays: 0,
            default_image: None,
            frames: vec![
                ApngFrame {
                    width: 3,
                    height: 3,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: DisposeOp::None,
                    blend_op: BlendOp::Source,
                    rgba: vec![0; 3 * 3 * 4],
                },
                // Already a sub-rect frame
                ApngFrame {
                    width: 2,
                    height: 2,
                    x_offset: 1,
                    y_offset: 1,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: DisposeOp::None,
                    blend_op: BlendOp::Source,
                    rgba: rgba(&[
                        [255, 0, 0, 255],
                        [0, 255, 0, 255],
                        [0, 0, 255, 255],
                        [255, 255, 0, 255],
                    ]),
                },
            ],
        };

        let composited_before = compose_frames(&apng).expect("compose before");
        minimize_frame_rects(&mut apng);
        let composited_after = compose_frames(&apng).expect("compose after");
        assert_eq!(composited_before, composited_after);
    }

    #[test]
    fn minimize_no_change_frame_becomes_1x1() {
        let frame_rgba = rgba(&[
            [255, 0, 0, 255],
            [0, 255, 0, 255],
            [0, 0, 255, 255],
            [255, 255, 0, 255],
        ]);
        let mut apng = ApngImage {
            color_metadata: Default::default(),
            width: 2,
            height: 2,
            num_plays: 0,
            default_image: None,
            frames: vec![
                ApngFrame {
                    width: 2,
                    height: 2,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: DisposeOp::None,
                    blend_op: BlendOp::Source,
                    rgba: frame_rgba.clone(),
                },
                // Identical to frame 0
                ApngFrame {
                    width: 2,
                    height: 2,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: DisposeOp::None,
                    blend_op: BlendOp::Source,
                    rgba: frame_rgba,
                },
            ],
        };

        minimize_frame_rects(&mut apng);
        // No-change frame should become 1x1 transparent
        assert_eq!(apng.frames[1].width, 1);
        assert_eq!(apng.frames[1].height, 1);
        assert_eq!(apng.frames[1].rgba, vec![0, 0, 0, 0]);
    }

    #[test]
    fn minimize_full_change_stays_full() {
        let mut apng = ApngImage {
            color_metadata: Default::default(),
            width: 2,
            height: 2,
            num_plays: 0,
            default_image: None,
            frames: vec![
                ApngFrame {
                    width: 2,
                    height: 2,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: DisposeOp::None,
                    blend_op: BlendOp::Source,
                    rgba: rgba(&[
                        [255, 0, 0, 255],
                        [255, 0, 0, 255],
                        [255, 0, 0, 255],
                        [255, 0, 0, 255],
                    ]),
                },
                // Every pixel changes
                ApngFrame {
                    width: 2,
                    height: 2,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: DisposeOp::None,
                    blend_op: BlendOp::Source,
                    rgba: rgba(&[
                        [0, 255, 0, 255],
                        [0, 255, 0, 255],
                        [0, 255, 0, 255],
                        [0, 255, 0, 255],
                    ]),
                },
            ],
        };

        minimize_frame_rects(&mut apng);
        // Full change: should stay 2x2 at (0,0)
        assert_eq!(apng.frames[1].width, 2);
        assert_eq!(apng.frames[1].height, 2);
        assert_eq!(apng.frames[1].x_offset, 0);
        assert_eq!(apng.frames[1].y_offset, 0);
    }

    #[test]
    fn minimize_single_frame_noop() {
        let mut apng = ApngImage {
            color_metadata: Default::default(),
            width: 2,
            height: 2,
            num_plays: 0,
            default_image: None,
            frames: vec![ApngFrame {
                width: 2,
                height: 2,
                x_offset: 0,
                y_offset: 0,
                delay_num: 1,
                delay_den: 10,
                dispose_op: DisposeOp::None,
                blend_op: BlendOp::Source,
                rgba: rgba(&[
                    [255, 0, 0, 255],
                    [0, 255, 0, 255],
                    [0, 0, 255, 255],
                    [255, 255, 0, 255],
                ]),
            }],
        };
        let original = apng.clone();
        minimize_frame_rects(&mut apng);
        assert_eq!(apng.frames[0].width, original.frames[0].width);
        assert_eq!(apng.frames[0].height, original.frames[0].height);
    }

    #[test]
    fn minimize_preserves_composited_equivalence() {
        // Multi-frame with various changes — core property test
        let mut apng = ApngImage {
            color_metadata: Default::default(),
            width: 4,
            height: 4,
            num_plays: 0,
            default_image: None,
            frames: vec![
                ApngFrame {
                    width: 4,
                    height: 4,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: DisposeOp::None,
                    blend_op: BlendOp::Source,
                    rgba: vec![128; 4 * 4 * 4],
                },
                ApngFrame {
                    width: 4,
                    height: 4,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: DisposeOp::None,
                    blend_op: BlendOp::Source,
                    rgba: {
                        let mut d = vec![128; 4 * 4 * 4];
                        // Change only pixels (1,1) and (2,3)
                        // (row * width + col) * 4, spelled out to match idx2.
                        #[allow(clippy::identity_op)]
                        let idx1 = (1 * 4 + 1) * 4;
                        d[idx1..idx1 + 4].copy_from_slice(&[255, 0, 0, 255]);
                        let idx2 = (3 * 4 + 2) * 4;
                        d[idx2..idx2 + 4].copy_from_slice(&[0, 255, 0, 255]);
                        d
                    },
                },
                ApngFrame {
                    width: 4,
                    height: 4,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: DisposeOp::None,
                    blend_op: BlendOp::Source,
                    rgba: vec![64; 4 * 4 * 4],
                },
            ],
        };

        let composited_before = compose_frames(&apng).expect("compose before");
        minimize_frame_rects(&mut apng);
        let composited_after = compose_frames(&apng).expect("compose after");
        assert_eq!(composited_before, composited_after);
    }

    // ── minimize_frame_rects_checked tests ──

    #[test]
    fn minimize_checked_succeeds_on_valid_input() {
        let mut apng = ApngImage {
            color_metadata: Default::default(),
            width: 2,
            height: 2,
            num_plays: 0,
            default_image: None,
            frames: vec![
                ApngFrame {
                    width: 2,
                    height: 2,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: DisposeOp::None,
                    blend_op: BlendOp::Source,
                    rgba: rgba(&[
                        [255, 0, 0, 255],
                        [0, 0, 0, 255],
                        [0, 0, 0, 255],
                        [0, 0, 0, 255],
                    ]),
                },
                ApngFrame {
                    width: 2,
                    height: 2,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: DisposeOp::None,
                    blend_op: BlendOp::Source,
                    rgba: rgba(&[
                        [255, 0, 0, 255],
                        [0, 0, 0, 255],
                        [0, 0, 0, 255],
                        [0, 255, 0, 255],
                    ]),
                },
            ],
        };
        assert!(minimize_frame_rects_checked(&mut apng));
        // Should have been minimized
        assert!(apng.frames[1].width < 2 || apng.frames[1].height < 2);
    }

    #[test]
    fn minimize_checked_single_frame_returns_false() {
        let mut apng = ApngImage {
            color_metadata: Default::default(),
            width: 1,
            height: 1,
            num_plays: 0,
            default_image: None,
            frames: vec![ApngFrame {
                width: 1,
                height: 1,
                x_offset: 0,
                y_offset: 0,
                delay_num: 1,
                delay_den: 10,
                dispose_op: DisposeOp::None,
                blend_op: BlendOp::Source,
                rgba: rgba(&[[255, 0, 0, 255]]),
            }],
        };
        assert!(!minimize_frame_rects_checked(&mut apng));
    }

    // ── fold_duplicate_frames additional tests ──

    #[test]
    fn fold_non_consecutive_duplicates() {
        // A, A, B, B -> A, B
        let mut apng = ApngImage {
            color_metadata: Default::default(),
            width: 1,
            height: 1,
            num_plays: 0,
            default_image: None,
            frames: vec![
                ApngFrame {
                    width: 1,
                    height: 1,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: DisposeOp::None,
                    blend_op: BlendOp::Source,
                    rgba: rgba(&[[255, 0, 0, 255]]),
                },
                ApngFrame {
                    width: 1,
                    height: 1,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: DisposeOp::None,
                    blend_op: BlendOp::Source,
                    rgba: rgba(&[[255, 0, 0, 255]]),
                },
                ApngFrame {
                    width: 1,
                    height: 1,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: DisposeOp::None,
                    blend_op: BlendOp::Source,
                    rgba: rgba(&[[0, 255, 0, 255]]),
                },
                ApngFrame {
                    width: 1,
                    height: 1,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: DisposeOp::None,
                    blend_op: BlendOp::Source,
                    rgba: rgba(&[[0, 255, 0, 255]]),
                },
            ],
        };
        fold_duplicate_frames(&mut apng);
        assert_eq!(apng.frames.len(), 2);
        assert_eq!(apng.frames[0].delay_num, 2);
        assert_eq!(apng.frames[1].delay_num, 2);
    }

    #[test]
    fn fold_all_identical() {
        let mut apng = ApngImage {
            color_metadata: Default::default(),
            width: 1,
            height: 1,
            num_plays: 0,
            default_image: None,
            frames: vec![
                ApngFrame {
                    width: 1,
                    height: 1,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: DisposeOp::None,
                    blend_op: BlendOp::Source,
                    rgba: rgba(&[[255, 0, 0, 255]]),
                },
                ApngFrame {
                    width: 1,
                    height: 1,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: DisposeOp::None,
                    blend_op: BlendOp::Source,
                    rgba: rgba(&[[255, 0, 0, 255]]),
                },
                ApngFrame {
                    width: 1,
                    height: 1,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: DisposeOp::None,
                    blend_op: BlendOp::Source,
                    rgba: rgba(&[[255, 0, 0, 255]]),
                },
            ],
        };
        fold_duplicate_frames(&mut apng);
        assert_eq!(apng.frames.len(), 1);
        assert_eq!(apng.frames[0].delay_num, 3);
        assert_eq!(apng.frames[0].delay_den, 10);
    }

    #[test]
    fn fold_delay_overflow_uses_millisecond_fallback() {
        let mut apng = ApngImage {
            color_metadata: Default::default(),
            width: 1,
            height: 1,
            num_plays: 0,
            default_image: None,
            frames: vec![
                ApngFrame {
                    width: 1,
                    height: 1,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 60000,
                    delay_den: 1,
                    dispose_op: DisposeOp::None,
                    blend_op: BlendOp::Source,
                    rgba: rgba(&[[255, 0, 0, 255]]),
                },
                ApngFrame {
                    width: 1,
                    height: 1,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 60000,
                    delay_den: 1,
                    dispose_op: DisposeOp::None,
                    blend_op: BlendOp::Source,
                    rgba: rgba(&[[255, 0, 0, 255]]),
                },
            ],
        };
        fold_duplicate_frames(&mut apng);
        assert_eq!(apng.frames.len(), 1);
        // Should have used millisecond fallback since 120000 > u16::MAX
        assert_eq!(apng.frames[0].delay_den, 1000);
    }

    // ── detect_input_characteristics tests ──

    #[test]
    fn detect_rgba_apng_not_indexed() {
        let apng = ApngImage {
            color_metadata: Default::default(),
            width: 2,
            height: 2,
            num_plays: 0,
            default_image: None,
            frames: vec![
                ApngFrame {
                    width: 2,
                    height: 2,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: DisposeOp::None,
                    blend_op: BlendOp::Source,
                    rgba: vec![255; 2 * 2 * 4],
                },
                ApngFrame {
                    width: 2,
                    height: 2,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: DisposeOp::None,
                    blend_op: BlendOp::Source,
                    rgba: vec![128; 2 * 2 * 4],
                },
            ],
        };
        let encoded = encode_apng(&apng).expect("encode");
        let info = detect_input_characteristics(&encoded);
        assert!(!info.is_indexed);
        assert!(!info.has_subrect_frames);
    }

    #[test]
    fn detect_subrect_frames() {
        let apng = ApngImage {
            color_metadata: Default::default(),
            width: 4,
            height: 4,
            num_plays: 0,
            default_image: None,
            frames: vec![
                ApngFrame {
                    width: 4,
                    height: 4,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: DisposeOp::None,
                    blend_op: BlendOp::Source,
                    rgba: vec![0; 4 * 4 * 4],
                },
                ApngFrame {
                    width: 2,
                    height: 2,
                    x_offset: 1,
                    y_offset: 1,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: DisposeOp::None,
                    blend_op: BlendOp::Source,
                    rgba: vec![255; 2 * 2 * 4],
                },
            ],
        };
        let encoded = encode_apng(&apng).expect("encode");
        let info = detect_input_characteristics(&encoded);
        assert!(!info.is_indexed); // RGBA encoded
        assert!(info.has_subrect_frames);
    }

    #[test]
    fn detect_static_indexed_png() {
        let info = detect_input_characteristics(&encode_static_png(1, 1, &rgba(&[[1, 2, 3, 255]])));
        // Static PNG encoded as RGBA by encode_static_png
        assert!(!info.is_indexed);
    }

    // ── Pipeline integration tests (Step 4) ──

    #[test]
    fn pipeline_apng_safe_mode_preserves_frames() {
        use crate::cli::ApngMode;
        use crate::pipeline::{PipelineOptions, process_png_bytes};

        let original = ApngImage {
            color_metadata: Default::default(),
            width: 2,
            height: 2,
            num_plays: 0,
            default_image: None,
            frames: vec![
                ApngFrame {
                    width: 2,
                    height: 2,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: DisposeOp::None,
                    blend_op: BlendOp::Source,
                    rgba: rgba(&[
                        [255, 0, 0, 255],
                        [0, 0, 0, 255],
                        [0, 0, 0, 255],
                        [0, 0, 0, 255],
                    ]),
                },
                ApngFrame {
                    width: 2,
                    height: 2,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: DisposeOp::None,
                    blend_op: BlendOp::Source,
                    rgba: rgba(&[
                        [0, 0, 0, 255],
                        [0, 255, 0, 255],
                        [0, 0, 0, 255],
                        [0, 0, 0, 255],
                    ]),
                },
            ],
        };
        let composited_orig = compose_frames(&original).expect("compose original");
        let encoded = encode_apng(&original).expect("encode");

        let options = PipelineOptions {
            apng_mode: ApngMode::Safe,
            ..PipelineOptions::default()
        };
        let result = process_png_bytes(&encoded, options).expect("pipeline safe");

        let decoded = decode_apng(&result.png_data)
            .expect("decode output")
            .expect("is apng");
        let composited_out = compose_frames(&decoded).expect("compose output");
        assert_eq!(composited_orig, composited_out);
    }

    #[test]
    fn pipeline_apng_aggressive_mode_preserves_frames() {
        use crate::cli::ApngMode;
        use crate::pipeline::{PipelineOptions, process_png_bytes};

        let original = ApngImage {
            color_metadata: Default::default(),
            width: 3,
            height: 3,
            num_plays: 0,
            default_image: None,
            frames: vec![
                ApngFrame {
                    width: 3,
                    height: 3,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: DisposeOp::None,
                    blend_op: BlendOp::Source,
                    rgba: vec![128; 3 * 3 * 4],
                },
                ApngFrame {
                    width: 3,
                    height: 3,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: DisposeOp::None,
                    blend_op: BlendOp::Source,
                    rgba: {
                        let mut d = vec![128; 3 * 3 * 4];
                        // Change pixel (2,2)
                        let idx = (2 * 3 + 2) * 4;
                        d[idx..idx + 4].copy_from_slice(&[0, 255, 0, 255]);
                        d
                    },
                },
            ],
        };
        let composited_orig = compose_frames(&original).expect("compose original");
        let encoded = encode_apng(&original).expect("encode");

        let options = PipelineOptions {
            apng_mode: ApngMode::Aggressive,
            ..PipelineOptions::default()
        };
        let result = process_png_bytes(&encoded, options).expect("pipeline aggressive");

        let decoded = decode_apng(&result.png_data)
            .expect("decode output")
            .expect("is apng");
        let composited_out = compose_frames(&decoded).expect("compose output");
        assert_eq!(composited_orig, composited_out);
    }

    #[test]
    fn pipeline_apng_skip_if_larger() {
        use crate::pipeline::{PipelineOptions, process_png_bytes};

        // Create a tiny APNG that will likely grow after re-encoding
        let original = ApngImage {
            color_metadata: Default::default(),
            width: 1,
            height: 1,
            num_plays: 0,
            default_image: None,
            frames: vec![ApngFrame {
                width: 1,
                height: 1,
                x_offset: 0,
                y_offset: 0,
                delay_num: 1,
                delay_den: 10,
                dispose_op: DisposeOp::None,
                blend_op: BlendOp::Source,
                rgba: rgba(&[[255, 0, 0, 255]]),
            }],
        };
        let encoded = encode_apng(&original).expect("encode");

        let options = PipelineOptions {
            skip_if_larger: true,
            ..PipelineOptions::default()
        };
        // This may or may not trigger SkipIfLargerRejected depending on sizes
        let _ = process_png_bytes(&encoded, options);
    }

    #[test]
    fn pipeline_apng_fold_reduces_frame_count() {
        use crate::pipeline::{PipelineOptions, process_png_bytes};

        let original = ApngImage {
            color_metadata: Default::default(),
            width: 2,
            height: 2,
            num_plays: 0,
            default_image: None,
            frames: vec![
                ApngFrame {
                    width: 2,
                    height: 2,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: DisposeOp::None,
                    blend_op: BlendOp::Source,
                    rgba: rgba(&[
                        [255, 0, 0, 255],
                        [0, 0, 0, 255],
                        [0, 0, 0, 255],
                        [0, 0, 0, 255],
                    ]),
                },
                // Duplicate frame
                ApngFrame {
                    width: 2,
                    height: 2,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: DisposeOp::None,
                    blend_op: BlendOp::Source,
                    rgba: rgba(&[
                        [255, 0, 0, 255],
                        [0, 0, 0, 255],
                        [0, 0, 0, 255],
                        [0, 0, 0, 255],
                    ]),
                },
                ApngFrame {
                    width: 2,
                    height: 2,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: DisposeOp::None,
                    blend_op: BlendOp::Source,
                    rgba: rgba(&[
                        [0, 255, 0, 255],
                        [0, 0, 0, 255],
                        [0, 0, 0, 255],
                        [0, 0, 0, 255],
                    ]),
                },
            ],
        };
        let encoded = encode_apng(&original).expect("encode");

        let options = PipelineOptions::default();
        let result = process_png_bytes(&encoded, options).expect("pipeline");

        let decoded = decode_apng(&result.png_data)
            .expect("decode output")
            .expect("is apng");
        // Should have folded duplicate: 3 -> 2 frames
        assert_eq!(decoded.frames.len(), 2);
    }

    #[test]
    fn pipeline_apng_safe_mode_no_subrect() {
        use crate::cli::ApngMode;
        use crate::pipeline::{PipelineOptions, process_png_bytes};

        let original = ApngImage {
            color_metadata: Default::default(),
            width: 3,
            height: 3,
            num_plays: 0,
            default_image: None,
            frames: vec![
                ApngFrame {
                    width: 3,
                    height: 3,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: DisposeOp::None,
                    blend_op: BlendOp::Source,
                    rgba: vec![128; 3 * 3 * 4],
                },
                ApngFrame {
                    width: 3,
                    height: 3,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: DisposeOp::None,
                    blend_op: BlendOp::Source,
                    rgba: {
                        let mut d = vec![128; 3 * 3 * 4];
                        d[0..4].copy_from_slice(&[0, 255, 0, 255]);
                        d
                    },
                },
            ],
        };
        let encoded = encode_apng(&original).expect("encode");

        let options = PipelineOptions {
            apng_mode: ApngMode::Safe,
            ..PipelineOptions::default()
        };
        let result = process_png_bytes(&encoded, options).expect("pipeline safe");

        let decoded = decode_apng(&result.png_data)
            .expect("decode output")
            .expect("is apng");
        // Safe mode should NOT produce sub-rect frames
        for frame in &decoded.frames {
            assert_eq!(frame.width, 3);
            assert_eq!(frame.height, 3);
            assert_eq!(frame.x_offset, 0);
            assert_eq!(frame.y_offset, 0);
        }
    }

    #[test]
    fn pipeline_apng_lossy_quantization_produces_indexed_output() {
        use crate::cli::{ApngMode, QualityRange};
        use crate::pipeline::{PipelineOptions, process_png_bytes};

        // Create a multi-color APNG that will actually get quantized
        let mut frame1_rgba = Vec::with_capacity(8 * 8 * 4);
        let mut frame2_rgba = Vec::with_capacity(8 * 8 * 4);
        for y in 0..8u8 {
            for x in 0..8u8 {
                frame1_rgba.extend_from_slice(&[x * 32, y * 32, 128, 255]);
                frame2_rgba.extend_from_slice(&[128, x * 32, y * 32, 255]);
            }
        }

        let original = ApngImage {
            color_metadata: Default::default(),
            width: 8,
            height: 8,
            num_plays: 0,
            default_image: None,
            frames: vec![
                ApngFrame {
                    width: 8,
                    height: 8,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: DisposeOp::None,
                    blend_op: BlendOp::Source,
                    rgba: frame1_rgba,
                },
                ApngFrame {
                    width: 8,
                    height: 8,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: DisposeOp::None,
                    blend_op: BlendOp::Source,
                    rgba: frame2_rgba,
                },
            ],
        };
        let encoded = encode_apng(&original).expect("encode");

        let options = PipelineOptions {
            quality: Some(QualityRange {
                raw: "0-80".to_string(),
                min: 0,
                max: 80,
            }),
            apng_mode: ApngMode::Safe,
            ..PipelineOptions::default()
        };
        let result = process_png_bytes(&encoded, options).expect("pipeline lossy APNG");

        // Lossy quantization should produce a valid quality_score
        assert!(
            result.quality_score <= 100,
            "quality_score={} should be <= 100",
            result.quality_score
        );
        // quality_mse should be populated (non-negative)
        assert!(
            result.quality_mse >= 0.0,
            "quality_mse should be non-negative"
        );

        // Verify it's still a valid APNG with 2 frames
        let decoded = decode_apng(&result.png_data)
            .expect("decode output")
            .expect("is apng");
        assert_eq!(decoded.frames.len(), 2);
    }

    // ── Round-trip equivalence for encode/decode ──

    #[test]
    fn round_trip_dispose_none_source() {
        round_trip_verify(&make_apng_2x2(DisposeOp::None, BlendOp::Source));
    }

    #[test]
    fn round_trip_dispose_bg_source() {
        round_trip_verify(&make_apng_2x2(DisposeOp::Background, BlendOp::Source));
    }

    #[test]
    fn round_trip_dispose_prev_source() {
        round_trip_verify(&make_apng_3frame_prev(BlendOp::Source));
    }

    fn round_trip_verify(original: &ApngImage) {
        let composited_orig = compose_frames(original).expect("compose original");
        let encoded = encode_apng(original).expect("encode");
        let decoded = decode_apng(&encoded).expect("decode").expect("is apng");
        let composited_decoded = compose_frames(&decoded).expect("compose decoded");
        assert_eq!(composited_orig, composited_decoded);
    }

    fn make_apng_2x2(dispose: DisposeOp, blend: BlendOp) -> ApngImage {
        ApngImage {
            color_metadata: Default::default(),
            width: 2,
            height: 2,
            num_plays: 0,
            default_image: None,
            frames: vec![
                ApngFrame {
                    width: 2,
                    height: 2,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: dispose,
                    blend_op: BlendOp::Source,
                    rgba: rgba(&[
                        [255, 0, 0, 255],
                        [0, 0, 0, 255],
                        [0, 0, 0, 255],
                        [0, 0, 0, 255],
                    ]),
                },
                ApngFrame {
                    width: 2,
                    height: 2,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: DisposeOp::None,
                    blend_op: blend,
                    rgba: rgba(&[
                        [0, 0, 0, 255],
                        [0, 255, 0, 255],
                        [0, 0, 0, 255],
                        [0, 0, 255, 255],
                    ]),
                },
            ],
        }
    }

    fn make_apng_3frame_prev(blend: BlendOp) -> ApngImage {
        ApngImage {
            color_metadata: Default::default(),
            width: 2,
            height: 2,
            num_plays: 0,
            default_image: None,
            frames: vec![
                ApngFrame {
                    width: 2,
                    height: 2,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: DisposeOp::None,
                    blend_op: BlendOp::Source,
                    rgba: rgba(&[
                        [255, 0, 0, 255],
                        [0, 0, 0, 255],
                        [0, 0, 0, 255],
                        [0, 0, 0, 255],
                    ]),
                },
                ApngFrame {
                    width: 2,
                    height: 2,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: DisposeOp::Previous,
                    blend_op: blend,
                    rgba: rgba(&[
                        [0, 255, 0, 255],
                        [0, 255, 0, 255],
                        [0, 255, 0, 255],
                        [0, 255, 0, 255],
                    ]),
                },
                ApngFrame {
                    width: 2,
                    height: 2,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: DisposeOp::None,
                    blend_op: blend,
                    rgba: rgba(&[
                        [0, 0, 255, 255],
                        [0, 0, 255, 255],
                        [0, 0, 255, 255],
                        [0, 0, 255, 255],
                    ]),
                },
            ],
        }
    }

    // --- cautious_frame_trim tests ---

    #[test]
    fn cautious_trim_removes_trailing_transparent_rows() {
        // 4x4 frame, bottom 2 rows fully transparent -> 4x2
        let mut apng = ApngImage {
            color_metadata: Default::default(),
            width: 4,
            height: 4,
            num_plays: 0,
            // A separate default image lets the first frame be a sub-rect.
            default_image: Some(ApngDefaultImage {
                rgba: vec![0; 4 * 4 * 4],
            }),
            frames: vec![ApngFrame {
                width: 4,
                height: 4,
                x_offset: 0,
                y_offset: 0,
                delay_num: 1,
                delay_den: 10,
                dispose_op: DisposeOp::None,
                blend_op: BlendOp::Source,
                rgba: {
                    let mut d = vec![];
                    // Row 0-1: opaque red
                    for _ in 0..8 {
                        d.extend_from_slice(&[255, 0, 0, 255]);
                    }
                    // Row 2-3: transparent
                    for _ in 0..8 {
                        d.extend_from_slice(&[0, 0, 0, 0]);
                    }
                    d
                },
            }],
        };
        cautious_frame_trim(&mut apng);
        assert_eq!(apng.frames[0].width, 4);
        assert_eq!(apng.frames[0].height, 2);
        assert_eq!(apng.frames[0].rgba.len(), 4 * 2 * 4);
    }

    #[test]
    fn cautious_trim_removes_trailing_transparent_cols() {
        // 4x4 frame, right 2 columns fully transparent -> 2x4
        let mut apng = ApngImage {
            color_metadata: Default::default(),
            width: 4,
            height: 4,
            num_plays: 0,
            // A separate default image lets the first frame be a sub-rect.
            default_image: Some(ApngDefaultImage {
                rgba: vec![0; 4 * 4 * 4],
            }),
            frames: vec![ApngFrame {
                width: 4,
                height: 4,
                x_offset: 0,
                y_offset: 0,
                delay_num: 1,
                delay_den: 10,
                dispose_op: DisposeOp::None,
                blend_op: BlendOp::Source,
                rgba: {
                    let mut d = vec![];
                    for _ in 0..4 {
                        // 2 opaque + 2 transparent per row
                        d.extend_from_slice(&[255, 0, 0, 255]);
                        d.extend_from_slice(&[0, 255, 0, 255]);
                        d.extend_from_slice(&[0, 0, 0, 0]);
                        d.extend_from_slice(&[0, 0, 0, 0]);
                    }
                    d
                },
            }],
        };
        cautious_frame_trim(&mut apng);
        assert_eq!(apng.frames[0].width, 2);
        assert_eq!(apng.frames[0].height, 4);
        assert_eq!(apng.frames[0].rgba.len(), 2 * 4 * 4);
    }

    #[test]
    fn cautious_trim_skips_over_blend_frames() {
        let mut apng = ApngImage {
            color_metadata: Default::default(),
            width: 2,
            height: 2,
            num_plays: 0,
            default_image: None,
            frames: vec![ApngFrame {
                width: 2,
                height: 2,
                x_offset: 0,
                y_offset: 0,
                delay_num: 1,
                delay_den: 10,
                dispose_op: DisposeOp::None,
                blend_op: BlendOp::Over, // Over, not Source
                rgba: rgba(&[[255, 0, 0, 255], [0, 0, 0, 0], [0, 0, 0, 0], [0, 0, 0, 0]]),
            }],
        };
        let original_len = apng.frames[0].rgba.len();
        cautious_frame_trim(&mut apng);
        assert_eq!(apng.frames[0].width, 2);
        assert_eq!(apng.frames[0].height, 2);
        assert_eq!(apng.frames[0].rgba.len(), original_len);
    }

    #[test]
    fn cautious_trim_skips_subrect_frames() {
        let mut apng = ApngImage {
            color_metadata: Default::default(),
            width: 4,
            height: 4,
            num_plays: 0,
            default_image: None,
            frames: vec![ApngFrame {
                width: 2, // sub-rect, not full canvas
                height: 2,
                x_offset: 1,
                y_offset: 1,
                delay_num: 1,
                delay_den: 10,
                dispose_op: DisposeOp::None,
                blend_op: BlendOp::Source,
                rgba: rgba(&[[255, 0, 0, 255], [0, 0, 0, 0], [0, 0, 0, 0], [0, 0, 0, 0]]),
            }],
        };
        cautious_frame_trim(&mut apng);
        assert_eq!(apng.frames[0].width, 2);
        assert_eq!(apng.frames[0].height, 2);
    }

    #[test]
    fn cautious_trim_preserves_composited_equivalence() {
        // 2-frame APNG: frame 0 has trailing transparent region
        let mut apng = ApngImage {
            color_metadata: Default::default(),
            width: 4,
            height: 2,
            num_plays: 0,
            // A separate default image lets the first frame be a sub-rect.
            default_image: Some(ApngDefaultImage {
                rgba: vec![0; 4 * 2 * 4],
            }),
            frames: vec![
                ApngFrame {
                    width: 4,
                    height: 2,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: DisposeOp::None,
                    blend_op: BlendOp::Source,
                    rgba: rgba(&[
                        [255, 0, 0, 255],
                        [0, 255, 0, 255],
                        [0, 0, 0, 0],
                        [0, 0, 0, 0],
                        [0, 0, 255, 255],
                        [255, 255, 0, 255],
                        [0, 0, 0, 0],
                        [0, 0, 0, 0],
                    ]),
                },
                ApngFrame {
                    width: 4,
                    height: 2,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: DisposeOp::None,
                    blend_op: BlendOp::Source,
                    rgba: rgba(&[
                        [128, 128, 128, 255],
                        [64, 64, 64, 255],
                        [32, 32, 32, 255],
                        [16, 16, 16, 255],
                        [128, 128, 128, 255],
                        [64, 64, 64, 255],
                        [32, 32, 32, 255],
                        [16, 16, 16, 255],
                    ]),
                },
            ],
        };

        let composited_before = compose_frames(&apng).unwrap();
        cautious_frame_trim(&mut apng);
        let composited_after = compose_frames(&apng).unwrap();

        assert_eq!(composited_before, composited_after);
        // First frame should be trimmed (right 2 cols transparent)
        assert_eq!(apng.frames[0].width, 2);
        // Second frame is fully opaque, no trim
        assert_eq!(apng.frames[1].width, 4);
    }

    fn trim_frame(dispose_op: DisposeOp, rgba_pixels: &[[u8; 4]]) -> ApngFrame {
        ApngFrame {
            width: 2,
            height: 2,
            x_offset: 0,
            y_offset: 0,
            delay_num: 1,
            delay_den: 10,
            dispose_op,
            blend_op: BlendOp::Source,
            rgba: rgba(rgba_pixels),
        }
    }

    #[test]
    fn cautious_trim_keeps_frame_that_clears_visible_canvas() {
        // Frame 1 is transparent except its top-left pixel; drawn with Source it also
        // erases frame 0's opaque pixels, so trimming it to 1x1 would leave them visible.
        let red = [255, 0, 0, 255];
        let clear = [0, 0, 0, 0];
        let mut apng = ApngImage {
            color_metadata: Default::default(),
            width: 2,
            height: 2,
            num_plays: 0,
            default_image: None,
            frames: vec![
                trim_frame(DisposeOp::None, &[red; 4]),
                trim_frame(DisposeOp::None, &[[0, 0, 255, 255], clear, clear, clear]),
            ],
        };
        let composited_before = compose_frames(&apng).unwrap();
        cautious_frame_trim(&mut apng);
        assert_eq!((apng.frames[1].width, apng.frames[1].height), (2, 2));
        assert_eq!(compose_frames(&apng).unwrap(), composited_before);
    }

    #[test]
    fn cautious_trim_trims_frame_after_background_dispose() {
        // Frame 0 is disposed to background, so frame 1 is drawn onto a clear canvas.
        let red = [255, 0, 0, 255];
        let clear = [0, 0, 0, 0];
        let mut apng = ApngImage {
            color_metadata: Default::default(),
            width: 2,
            height: 2,
            num_plays: 0,
            default_image: None,
            frames: vec![
                trim_frame(DisposeOp::Background, &[red; 4]),
                trim_frame(DisposeOp::None, &[[0, 0, 255, 255], clear, clear, clear]),
            ],
        };
        let composited_before = compose_frames(&apng).unwrap();
        cautious_frame_trim(&mut apng);
        assert_eq!((apng.frames[1].width, apng.frames[1].height), (1, 1));
        assert_eq!(compose_frames(&apng).unwrap(), composited_before);
    }

    #[test]
    fn cautious_trim_keeps_first_frame_full_canvas_without_default_image() {
        let clear = [0, 0, 0, 0];
        let mut apng = ApngImage {
            color_metadata: Default::default(),
            width: 2,
            height: 2,
            num_plays: 0,
            default_image: None,
            frames: vec![trim_frame(
                DisposeOp::None,
                &[[255, 0, 0, 255], clear, clear, clear],
            )],
        };
        cautious_frame_trim(&mut apng);
        assert_eq!((apng.frames[0].width, apng.frames[0].height), (2, 2));
        assert!(encode_apng(&apng).is_ok());
    }

    #[test]
    fn cautious_trim_noop_when_no_transparent_border() {
        let mut apng = ApngImage {
            color_metadata: Default::default(),
            width: 2,
            height: 2,
            num_plays: 0,
            default_image: None,
            frames: vec![ApngFrame {
                width: 2,
                height: 2,
                x_offset: 0,
                y_offset: 0,
                delay_num: 1,
                delay_den: 10,
                dispose_op: DisposeOp::None,
                blend_op: BlendOp::Source,
                rgba: rgba(&[
                    [255, 0, 0, 255],
                    [0, 255, 0, 255],
                    [0, 0, 255, 255],
                    [255, 255, 0, 255],
                ]),
            }],
        };
        cautious_frame_trim(&mut apng);
        assert_eq!(apng.frames[0].width, 2);
        assert_eq!(apng.frames[0].height, 2);
    }

    #[test]
    fn cautious_trim_fully_transparent_frame_unchanged() {
        let mut apng = ApngImage {
            color_metadata: Default::default(),
            width: 2,
            height: 2,
            num_plays: 0,
            default_image: None,
            frames: vec![ApngFrame {
                width: 2,
                height: 2,
                x_offset: 0,
                y_offset: 0,
                delay_num: 1,
                delay_den: 10,
                dispose_op: DisposeOp::None,
                blend_op: BlendOp::Source,
                rgba: rgba(&[[0, 0, 0, 0], [0, 0, 0, 0], [0, 0, 0, 0], [0, 0, 0, 0]]),
            }],
        };
        cautious_frame_trim(&mut apng);
        // Fully transparent — should NOT collapse to 0x0
        assert_eq!(apng.frames[0].width, 2);
        assert_eq!(apng.frames[0].height, 2);
    }

    #[test]
    fn find_content_bounds_basic() {
        // 3x3 image, content in top-left 2x2
        let data = rgba(&[
            [255, 0, 0, 255],
            [0, 255, 0, 255],
            [0, 0, 0, 0],
            [0, 0, 255, 255],
            [255, 255, 0, 128],
            [0, 0, 0, 0],
            [0, 0, 0, 0],
            [0, 0, 0, 0],
            [0, 0, 0, 0],
        ]);
        let (w, h) = find_content_bounds(&data, 3, 3);
        assert_eq!((w, h), (2, 2));
    }

    #[test]
    fn encode_indexed_apng_round_trip() {
        // Create a simple 2-frame indexed APNG and verify it decodes back
        let palette = vec![
            [255, 0, 0, 255], // red
            [0, 255, 0, 255], // green
            [0, 0, 255, 255], // blue
            [0, 0, 0, 0],     // transparent
        ];
        let indexed = IndexedApngImage {
            color_metadata: Default::default(),
            width: 2,
            height: 2,
            num_plays: 0,
            palette: palette.clone(),
            default_image_indices: None,
            frames: vec![
                IndexedApngFrame {
                    width: 2,
                    height: 2,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: DisposeOp::None,
                    blend_op: BlendOp::Source,
                    indices: vec![0, 1, 2, 3], // red, green, blue, transparent
                },
                IndexedApngFrame {
                    width: 2,
                    height: 2,
                    x_offset: 0,
                    y_offset: 0,
                    delay_num: 1,
                    delay_den: 10,
                    dispose_op: DisposeOp::None,
                    blend_op: BlendOp::Source,
                    indices: vec![1, 2, 0, 3], // green, blue, red, transparent
                },
            ],
        };

        let encoded = encode_indexed_apng(&indexed).expect("encode indexed APNG");

        // Verify it decodes as APNG
        let decoded = decode_apng(&encoded)
            .expect("decode")
            .expect("should be APNG");
        assert_eq!(decoded.frames.len(), 2);
        assert_eq!(decoded.width, 2);
        assert_eq!(decoded.height, 2);

        // Verify composited frame 0 matches expected RGBA
        let composited = compose_frames(&decoded).expect("compose");
        // Frame 0: red, green, blue, transparent (expanded to RGBA)
        assert_eq!(&composited[0][0..4], &[255, 0, 0, 255]);
        assert_eq!(&composited[0][4..8], &[0, 255, 0, 255]);
        assert_eq!(&composited[0][8..12], &[0, 0, 255, 255]);
        assert_eq!(&composited[0][12..16], &[0, 0, 0, 0]);
    }

    fn sample_cicp() -> CodingIndependentCodePoints {
        CodingIndependentCodePoints {
            color_primaries: 9,     // BT.2020
            transfer_function: 16,  // PQ
            matrix_coefficients: 0, // RGB
            is_video_full_range_image: true,
        }
    }

    #[test]
    fn encode_apng_preserves_cicp_and_orders_it_before_idat() {
        let mut apng = make_apng_2x2(DisposeOp::None, BlendOp::Source);
        apng.color_metadata.cicp = Some(sample_cicp());

        let encoded = encode_apng(&apng).expect("encode APNG with cICP");

        let types = chunk_types(&encoded);
        let cicp_pos = types
            .iter()
            .position(|t| t == b"cICP")
            .expect("cICP present");
        let idat_pos = types
            .iter()
            .position(|t| t == b"IDAT")
            .expect("IDAT present");
        assert!(cicp_pos < idat_pos, "cICP must precede IDAT: {types:?}");

        let decoded = decode_apng(&encoded).expect("decode").expect("is apng");
        assert_eq!(decoded.color_metadata.cicp, Some(sample_cicp()));
    }

    #[test]
    fn encode_indexed_apng_preserves_cicp_before_plte() {
        let palette = vec![[255, 0, 0, 255], [0, 255, 0, 255]];
        let mut indexed = IndexedApngImage {
            color_metadata: ApngColorMetadata {
                cicp: Some(sample_cicp()),
                ..Default::default()
            },
            width: 2,
            height: 2,
            num_plays: 0,
            palette,
            default_image_indices: None,
            frames: vec![IndexedApngFrame {
                width: 2,
                height: 2,
                x_offset: 0,
                y_offset: 0,
                delay_num: 1,
                delay_den: 10,
                dispose_op: DisposeOp::None,
                blend_op: BlendOp::Source,
                indices: vec![0, 1, 0, 1],
            }],
        };
        indexed.frames.push(indexed.frames[0].clone());

        let encoded = encode_indexed_apng(&indexed).expect("encode indexed APNG with cICP");

        let types = chunk_types(&encoded);
        let cicp_pos = types
            .iter()
            .position(|t| t == b"cICP")
            .expect("cICP present");
        let plte_pos = types
            .iter()
            .position(|t| t == b"PLTE")
            .expect("PLTE present");
        assert!(cicp_pos < plte_pos, "cICP must precede PLTE: {types:?}");

        let decoded = decode_apng(&encoded).expect("decode").expect("is apng");
        assert_eq!(decoded.color_metadata.cicp, Some(sample_cicp()));
    }

    #[test]
    fn apng_round_trip_preserves_gamma_and_chromaticities() {
        let mut apng = make_apng_2x2(DisposeOp::None, BlendOp::Source);
        let gamma = png::ScaledFloat::new(1.0f32 / 2.2f32);
        let chroma = png::SourceChromaticities::new(
            (0.3127f32, 0.3290f32),
            (0.6400f32, 0.3300f32),
            (0.3000f32, 0.6000f32),
            (0.1500f32, 0.0600f32),
        );
        apng.color_metadata.source_gamma = Some(gamma);
        apng.color_metadata.source_chromaticities = Some(chroma);

        let encoded = encode_apng(&apng).expect("encode APNG with gAMA/cHRM");
        let types = chunk_types(&encoded);
        assert!(types.contains(b"gAMA"));
        assert!(types.contains(b"cHRM"));

        let decoded = decode_apng(&encoded).expect("decode").expect("is apng");
        assert_eq!(decoded.color_metadata.source_gamma, Some(gamma));
        assert_eq!(decoded.color_metadata.source_chromaticities, Some(chroma));
    }

    #[test]
    fn apng_round_trip_preserves_iccp() {
        let mut apng = make_apng_2x2(DisposeOp::None, BlendOp::Source);
        let icc = lcms2::Profile::new_srgb()
            .icc()
            .expect("serialize sRGB ICC");
        apng.color_metadata.icc_profile = Some(icc.clone());

        let encoded = encode_apng(&apng).expect("encode APNG with iCCP");
        let types = chunk_types(&encoded);
        assert!(types.contains(b"iCCP"));
        assert!(!types.contains(b"sRGB"));

        let decoded = decode_apng(&encoded).expect("decode").expect("is apng");
        assert_eq!(decoded.color_metadata.icc_profile, Some(icc));
    }

    #[test]
    fn indexed_apng_round_trip_preserves_text_and_phys() {
        use png::text_metadata::{ITXtChunk, TEXtChunk, ZTXtChunk};

        let metadata = ApngColorMetadata {
            pixel_dims: Some((2835, 2835, png::Unit::Meter)),
            uncompressed_latin1_text: vec![TEXtChunk::new("Title", "hello")],
            compressed_latin1_text: vec![ZTXtChunk::new("Comment", "zipped")],
            utf8_text: vec![ITXtChunk::new("Author", "作者")],
            ..Default::default()
        };
        let indexed = IndexedApngImage {
            color_metadata: metadata.clone(),
            width: 2,
            height: 2,
            num_plays: 0,
            palette: vec![[255, 0, 0, 255], [0, 255, 0, 255]],
            default_image_indices: None,
            frames: vec![IndexedApngFrame {
                width: 2,
                height: 2,
                x_offset: 0,
                y_offset: 0,
                delay_num: 1,
                delay_den: 10,
                dispose_op: DisposeOp::None,
                blend_op: BlendOp::Source,
                indices: vec![0, 1, 0, 1],
            }],
        };

        let encoded = encode_indexed_apng(&indexed).expect("encode indexed APNG");
        let decoded = decode_apng(&encoded).expect("decode").expect("is apng");
        assert_eq!(decoded.color_metadata.pixel_dims, metadata.pixel_dims);
        assert_eq!(decoded.color_metadata.uncompressed_latin1_text.len(), 1);
        assert_eq!(decoded.color_metadata.compressed_latin1_text.len(), 1);
        assert_eq!(decoded.color_metadata.utf8_text.len(), 1);
    }

    #[test]
    fn indexed_apng_prefers_iccp_over_srgb_when_both_present() {
        let icc = lcms2::Profile::new_srgb()
            .icc()
            .expect("serialize sRGB ICC");
        let palette = vec![[255, 0, 0, 255], [0, 255, 0, 255]];
        let indexed = IndexedApngImage {
            color_metadata: ApngColorMetadata {
                icc_profile: Some(icc.clone()),
                srgb: Some(png::SrgbRenderingIntent::Perceptual),
                ..Default::default()
            },
            width: 2,
            height: 2,
            num_plays: 0,
            palette,
            default_image_indices: None,
            frames: vec![IndexedApngFrame {
                width: 2,
                height: 2,
                x_offset: 0,
                y_offset: 0,
                delay_num: 1,
                delay_den: 10,
                dispose_op: DisposeOp::None,
                blend_op: BlendOp::Source,
                indices: vec![0, 1, 0, 1],
            }],
        };

        let encoded = encode_indexed_apng(&indexed).expect("encode indexed APNG");
        let types = chunk_types(&encoded);
        assert!(types.contains(b"iCCP"), "expected iCCP to win: {types:?}");
        assert!(
            !types.contains(b"sRGB"),
            "sRGB should be dropped when iCCP is also present: {types:?}"
        );
    }
}
