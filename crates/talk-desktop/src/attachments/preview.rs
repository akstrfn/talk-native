//! Bounded PNG/JPEG preview decoding to owned RGBA pixels for a worker.

use std::borrow::Cow;
use std::fmt;
use std::io::Cursor;

use image::error::LimitErrorKind;
use image::metadata::Orientation;
use image::{DynamicImage, ImageDecoder, ImageError, ImageFormat, ImageReader, Limits, RgbaImage};
use slint::{Rgba8Pixel, SharedPixelBuffer};
use zune_jpeg::JpegDecoder;
use zune_jpeg::errors::DecodeErrors;
use zune_jpeg::zune_core::bytestream::ZCursor;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;

/// Maximum compressed preview response accepted (2 MiB).
pub const MAX_PREVIEW_BYTES: usize = 2 * 1024 * 1024;
/// Maximum thumbnail width or height in pixels.
pub const MAX_PREVIEW_DIMENSION: u32 = 1024;

const PREVIEW_DECODER_ALLOC_LIMIT: u64 = 32 * 1024 * 1024;
const MAX_JPEG_SCANS: usize = 100;
const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
const PNG_IEND: [u8; 12] = [0, 0, 0, 0, b'I', b'E', b'N', b'D', 0xae, 0x42, 0x60, 0x82];
const JPEG_SIGNATURE: [u8; 3] = [0xff, 0xd8, 0xff];
const JPEG_END: [u8; 2] = [0xff, 0xd9];

/// Why compressed preview bytes were rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreviewError {
    CompressedTooLarge,
    UnsupportedFormat,
    DimensionsTooLarge,
    Malformed,
    AllocationFailed,
}

impl fmt::Display for PreviewError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::CompressedTooLarge => "preview exceeds 2 MiB",
            Self::UnsupportedFormat => "preview is not a PNG or JPEG image",
            Self::DimensionsTooLarge => "preview exceeds the requested dimension limit",
            Self::Malformed => "preview is malformed or truncated",
            Self::AllocationFailed => "preview buffer allocation failed",
        })
    }
}

impl std::error::Error for PreviewError {}

/// Decoded RGBA8 pixels bounded to 1024 per side for thumbnails and 2048 for the viewer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreviewImage {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

impl PreviewImage {
    fn oriented(pixels: RgbaImage, orientation: Orientation) -> Self {
        let mut photo = DynamicImage::ImageRgba8(pixels);
        photo.apply_orientation(orientation);
        Self {
            width: photo.width(),
            height: photo.height(),
            rgba: photo.into_bytes(),
        }
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn rgba(&self) -> &[u8] {
        &self.rgba
    }

    pub fn into_rgba(self) -> Vec<u8> {
        self.rgba
    }

    pub fn into_parts(self) -> (u32, u32, Vec<u8>) {
        (self.width, self.height, self.rgba)
    }

    pub(crate) fn into_thumbnail(
        self,
        max_width: u32,
        max_height: u32,
    ) -> Option<SharedPixelBuffer<Rgba8Pixel>> {
        let (w, h, pixels) = self.into_parts();
        if w <= max_width && h <= max_height {
            return Some(SharedPixelBuffer::clone_from_slice(&pixels, w, h));
        }
        resize(Cow::Owned(pixels), (w, h), (max_width, max_height))
    }
}

/// Shrink a decoded photo or video frame on a worker. Small images can
/// share the original pixels. A thumbnail never upscales its source.
pub(crate) fn thumbnail(
    pixels: &SharedPixelBuffer<Rgba8Pixel>,
    max_width: u32,
    max_height: u32,
) -> Option<SharedPixelBuffer<Rgba8Pixel>> {
    let (w, h) = (pixels.width(), pixels.height());
    if w <= max_width && h <= max_height {
        return Some(pixels.clone());
    }
    resize(
        Cow::Borrowed(pixels.as_bytes()),
        (w, h),
        (max_width, max_height),
    )
}

fn resize(
    mut pixels: Cow<'_, [u8]>,
    (w, h): (u32, u32),
    (max_width, max_height): (u32, u32),
) -> Option<SharedPixelBuffer<Rgba8Pixel>> {
    // Fractional reductions need a filter. Premultiply first so invisible
    // colors cannot bleed into the edges of transparent logos. Only
    // transparent borrowed frames need a separate working buffer.
    let transparent = pixels
        .as_chunks::<4>()
        .0
        .iter()
        .any(|pixel| pixel[3] != 255);
    if transparent {
        for [r, g, b, a] in pixels.to_mut().as_chunks_mut::<4>().0 {
            for c in [r, g, b] {
                *c = ((u16::from(*c) * u16::from(*a) + 127) / 255) as u8;
            }
        }
    }
    let source = image::ImageBuffer::<image::Rgba<u8>, _>::from_raw(w, h, pixels.as_ref())?;
    let (w, h) = (
        max_width.min(w * max_height / h).max(1),
        max_height.min(h * max_width / w).max(1),
    );
    let mut image = image::imageops::resize(&source, w, h, image::imageops::FilterType::CatmullRom);
    if transparent {
        for [r, g, b, a] in image.as_chunks_mut::<4>().0 {
            let alpha = u16::from(*a).max(1);
            for c in [r, g, b] {
                *c = ((u16::from(*c) * 255 + alpha / 2) / alpha).min(255) as u8;
            }
        }
    }
    Some(SharedPixelBuffer::clone_from_slice(image.as_raw(), w, h))
}

fn png_limits(max: u32) -> Limits {
    let mut limits = Limits::default();
    limits.max_image_width = Some(max);
    limits.max_image_height = Some(max);
    limits.max_alloc = Some(PREVIEW_DECODER_ALLOC_LIMIT);
    limits
}

fn map_image_error(error: ImageError) -> PreviewError {
    match error {
        ImageError::Limits(limit) => match limit.kind() {
            LimitErrorKind::DimensionError => PreviewError::DimensionsTooLarge,
            LimitErrorKind::InsufficientMemory => PreviewError::AllocationFailed,
            _ => PreviewError::Malformed,
        },
        _ => PreviewError::Malformed,
    }
}

fn map_jpeg_error(error: DecodeErrors) -> PreviewError {
    match error {
        DecodeErrors::LargeDimensions(_) => PreviewError::DimensionsTooLarge,
        _ => PreviewError::Malformed,
    }
}

fn decode_png(bytes: &[u8], max: u32) -> Result<PreviewImage, PreviewError> {
    if bytes.len() < PNG_SIGNATURE.len() + PNG_IEND.len() || !bytes.ends_with(&PNG_IEND) {
        return Err(PreviewError::Malformed);
    }

    let mut reader = ImageReader::with_format(Cursor::new(bytes), ImageFormat::Png);
    let mut limits = png_limits(max);
    reader.limits(limits.clone());
    let mut decoder = reader.into_decoder().map_err(map_image_error)?;
    let (width, height) = decoder.dimensions();
    if width == 0 || height == 0 {
        return Err(PreviewError::Malformed);
    }
    if width > max || height > max {
        return Err(PreviewError::DimensionsTooLarge);
    }
    let expected = usize::try_from(u64::from(width) * u64::from(height) * 4)
        .map_err(|_| PreviewError::DimensionsTooLarge)?;

    limits
        .reserve(decoder.total_bytes())
        .map_err(map_image_error)?;
    decoder.set_limits(limits).map_err(map_image_error)?;
    let orientation = decoder.orientation().map_err(map_image_error)?;
    let rgba = DynamicImage::from_decoder(decoder)
        .map_err(map_image_error)?
        .into_rgba8();
    if rgba.dimensions() != (width, height) || rgba.len() != expected {
        return Err(PreviewError::Malformed);
    }
    Ok(PreviewImage::oriented(rgba, orientation))
}

fn jpeg_options() -> DecoderOptions {
    DecoderOptions::default()
        .set_strict_mode(true)
        .set_max_width(usize::from(u16::MAX))
        .set_max_height(usize::from(u16::MAX))
        .jpeg_set_max_scans(MAX_JPEG_SCANS)
        .jpeg_set_out_colorspace(ColorSpace::RGBA)
}

fn jpeg_payload(bytes: &[u8]) -> Option<&[u8]> {
    // Accept harmless non-marker trailing padding after the image's EOI.
    let eoi = bytes
        .windows(JPEG_END.len())
        .rposition(|pair| pair == JPEG_END)?;
    let end = eoi + JPEG_END.len();
    let payload = &bytes[..end];
    if payload.len() < JPEG_SIGNATURE.len() + JPEG_END.len() || bytes[end..].contains(&0xff) {
        return None;
    }
    Some(payload)
}

fn decode_jpeg(bytes: &[u8], max: u32) -> Result<PreviewImage, PreviewError> {
    let payload = jpeg_payload(bytes).ok_or(PreviewError::Malformed)?;
    let mut options = jpeg_options();
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(payload), options);
    decoder.decode_headers().map_err(map_jpeg_error)?;
    let info = decoder.info().ok_or(PreviewError::Malformed)?;
    let (width, height) = decoder.dimensions().ok_or(PreviewError::Malformed)?;
    if width == 0 || height == 0 {
        return Err(PreviewError::Malformed);
    }
    if width > max as usize || height > max as usize {
        return Err(PreviewError::DimensionsTooLarge);
    }
    let pixels = width
        .checked_mul(height)
        .ok_or(PreviewError::DimensionsTooLarge)?;
    let rgba_len = pixels
        .checked_mul(4)
        .ok_or(PreviewError::DimensionsTooLarge)?;

    let mut rgba = Vec::new();
    rgba.try_reserve_exact(rgba_len)
        .map_err(|_| PreviewError::AllocationFailed)?;
    rgba.resize(rgba_len, 0);
    // zune selects its color converter while reading headers. Keep the
    // RGB path for native RGB and four-component JPEGs.
    let direct = matches!(
        decoder.input_colorspace(),
        Some(ColorSpace::YCbCr | ColorSpace::Luma)
    );
    if !direct {
        options = options.jpeg_set_out_colorspace(ColorSpace::RGB);
        decoder = JpegDecoder::new_with_options(ZCursor::new(payload), options);
    }
    decoder.decode_into(&mut rgba).map_err(map_jpeg_error)?;

    // zune accepts an early EOI and zero-fills remaining sequential MCUs.
    // A complete sequential image must still strict-decode with its EOI removed.
    if !info.sof.is_progressive() {
        let without_eoi = &payload[..payload.len() - JPEG_END.len()];
        let mut check = JpegDecoder::new_with_options(ZCursor::new(without_eoi), options);
        check.decode_headers().map_err(map_jpeg_error)?;
        if check.dimensions() != Some((width, height)) {
            return Err(PreviewError::Malformed);
        }
        check.decode_into(&mut rgba).map_err(map_jpeg_error)?;
    }

    if !direct {
        // Expand backwards so writing alpha never overwrites unread RGB.
        for i in (0..pixels).rev() {
            let [r, g, b] = rgba.as_chunks::<3>().0[i];
            rgba.as_chunks_mut::<4>().0[i] = [r, g, b, 255];
        }
    }
    let pixels =
        RgbaImage::from_raw(width as u32, height as u32, rgba).ok_or(PreviewError::Malformed)?;
    let orientation = info
        .exif_data
        .as_deref()
        .and_then(Orientation::from_exif_chunk)
        .unwrap_or(Orientation::NoTransforms);
    Ok(PreviewImage::oriented(pixels, orientation))
}

/// Decode bounded PNG or JPEG bytes into owned RGBA8 pixels.
///
/// Dimensions are read and checked before pixel allocation. Only PNG and JPEG
/// signatures are accepted; SVG, other image formats, oversized, malformed and
/// truncated inputs are rejected. JPEG uses zune-jpeg strict mode with its
/// 100-scan limit and RGBA output (supporting grayscale input);
/// harmless non-marker trailing padding after EOI is ignored.
pub fn decode_preview(bytes: &[u8]) -> Result<PreviewImage, PreviewError> {
    decode(bytes, MAX_PREVIEW_DIMENSION)
}

pub(crate) fn decode_enlarged(bytes: &[u8]) -> Result<PreviewImage, PreviewError> {
    decode(bytes, 2048)
}

fn decode(bytes: &[u8], max: u32) -> Result<PreviewImage, PreviewError> {
    if bytes.len() > MAX_PREVIEW_BYTES {
        return Err(PreviewError::CompressedTooLarge);
    }
    if bytes.starts_with(&PNG_SIGNATURE) {
        decode_png(bytes, max)
    } else if bytes.starts_with(&JPEG_SIGNATURE) {
        decode_jpeg(bytes, max)
    } else {
        Err(PreviewError::UnsupportedFormat)
    }
}
