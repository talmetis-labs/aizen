//! Provider previews for large sets of ordinary user attachments. The full sources
//! remain available to the attachment registry and to the user's file picker.
use super::*;
use crate::llm::client::TransportFailure;
use anyhow::{ensure, Context, Result};
use image::{DynamicImage, GenericImageView, ImageDecoder, ImageFormat, ImageReader};
use std::{cell::Cell, future::Future};

pub(crate) const BATCH_URI_BYTES: usize = 2 * 1024 * 1024;
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Size {
    Standard,
    Surface,
    Detail,
    Small,
}

impl Size {
    pub(crate) fn current() -> Self {
        if ATTEMPT.try_with(|a| a.rejected.is_some()).unwrap_or(false) {
            Self::Small
        } else {
            Self::Standard
        }
    }

    pub(crate) fn uri_limit(self) -> usize {
        match self {
            Self::Standard => BATCH_URI_BYTES / crate::core::tool_media::MAX_REQUEST_IMAGES,
            Self::Surface => 64 * 1024,
            Self::Detail => 128 * 1024,
            Self::Small => 48 * 1024,
        }
    }
}

struct Attempt {
    rejected: Option<(usize, TransportFailure)>,
    shrinkable: Cell<Option<usize>>,
}

tokio::task_local! { static ATTEMPT: Attempt; }

pub(crate) fn check_wire(bytes: usize, shrinkable: bool) -> Result<()> {
    ATTEMPT
        .try_with(|a| {
            if let Some((previous, failure)) = &a.rejected {
                if bytes >= *previous {
                    return Err(failure.clone().into());
                }
            }
            a.shrinkable.set(shrinkable.then_some(bytes));
            Ok(())
        })
        .unwrap_or(Ok(()))
}

/// A 413 rejects the HTTP body before a model answer or tool call. Rebuild once from
/// the same attachments. All stream, tool, cancellation and other HTTP failures pass through.
pub(crate) async fn retry_on_413<T, F: Future<Output = Result<T>>>(
    mut send: impl FnMut() -> F,
) -> Result<T> {
    let first = Attempt {
        rejected: None,
        shrinkable: Cell::new(None),
    };
    let (result, bytes) = ATTEMPT
        .scope(first, async {
            let result = send().await;
            (result, ATTEMPT.with(|a| a.shrinkable.get()))
        })
        .await;
    let failure = result
        .as_ref()
        .err()
        .and_then(|e| e.downcast_ref::<TransportFailure>());
    if let (Some(bytes), Some(failure)) = (bytes, failure) {
        if failure.stage == "http" && failure.http_status == Some(413) {
            let second = Attempt {
                rejected: Some((bytes, failure.clone())),
                shrinkable: Cell::new(None),
            };
            return ATTEMPT.scope(second, send()).await;
        }
    }
    result
}

#[derive(Clone)]
pub(crate) struct BatchPreview {
    source: [u8; 32],
    image: Arc<ImageDerivative>,
}

impl BatchPreview {
    pub(crate) fn for_send(&self) -> ImageSendResult<'static> {
        derivative_result(self.source, self.image.clone(), 0, 0)
    }
}

pub(crate) fn prepare(url: &str, target: Size) -> Result<Option<BatchPreview>> {
    let (mime, data) = crate::core::tool_media::split_data_url(url)?;
    let format = ImageFormat::from_mime_type(mime).context("Unknown attachment format")?;
    let source = identity(url.as_bytes());
    let key = CacheKey {
        source,
        batch: Some(target),
        version: CODEC_VERSION,
    };
    let cache = CACHE.get_or_init(Mutex::default);
    if let Some(cached) = cache.try_lock().ok().and_then(|mut c| c.get(key)) {
        return Ok(match cached {
            CachedImage::Derivative(image) => Some(BatchPreview { source, image }),
            CachedImage::Original => None,
        });
    }

    let size = base64_decoded_len(data, MAX_ENCODED)?;
    let mut lease = try_image_memory_lease(size).context("Image preview memory is busy")?;
    let bytes = base64_decode_bounded(data, MAX_ENCODED)?;
    let reader = || ImageReader::with_format(Cursor::new(bytes.as_slice()), format);
    let (w, h) = reader().into_dimensions()?;
    let pixels = u64::from(w) * u64::from(h);
    ensure!(
        pixels > 0 && pixels <= (MAX_DECODED / 4) as u64,
        "Attachment dimensions exceed the image preview limit"
    );
    // Decode one image at a time. Account for the decoded raster, decoder scratch,
    // orientation, and the thumbnail/encoder buffers before beginning codec work.
    let raster_budget = (pixels as usize) * 8;
    let max_edge: u32 = match target {
        Size::Standard => 1280,
        Size::Surface => 1024,
        Size::Detail => 1536,
        Size::Small => 896,
    };
    let workspace_edge = if target == Size::Standard {
        max_edge
    } else {
        1920
    };
    let preview_pixels = pixels.min(u64::from(workspace_edge).pow(2)) as usize;
    let scratch = raster_budget + preview_pixels * 8 + 4 * 1024 * 1024;
    ensure!(lease.try_grow(scratch), "Image preview memory is busy");
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(raster_budget as u64);
    if animated(&bytes, format, &limits)? {
        publish_cached(cache, key, CachedImage::Original);
        return Ok(None);
    }
    let mut reader = reader();
    reader.limits(limits);
    let mut decoder = reader.into_decoder()?;
    let orientation = decoder.orientation()?;
    let mut source_image = DynamicImage::from_decoder(decoder)?;
    source_image.apply_orientation(orientation);
    let source_dimensions = source_image.dimensions();
    let (buf, transform, dimensions) = if target != Size::Standard {
        encode_preview(&source_image, target, max_edge)?
    } else {
        let mut preview = if source_image.width().max(source_image.height()) > max_edge {
            source_image.thumbnail(max_edge, max_edge)
        } else {
            source_image
        };
        let transparent =
            preview.color().has_alpha() && preview.pixels().any(|(_, _, pixel)| pixel[3] != 255);
        let (buf, transform) = loop {
            let mut buf = Vec::new();
            let transform = if transparent {
                preview.write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)?;
                ImageTransform::PngPreview
            } else {
                const QUALITY: u8 = 82;
                JpegEncoder::new_with_quality(&mut buf, QUALITY)
                    .encode_image(&preview.to_rgb8())?;
                ImageTransform::Jpeg {
                    quality: QUALITY,
                    resized: preview.dimensions() != source_dimensions,
                }
            };
            if uri_len(buf.len()) <= target.uri_limit() {
                break (buf, transform);
            }
            let edge = (preview.width().max(preview.height()) * 3 / 4).max(1);
            preview = preview.thumbnail(edge, edge);
        };
        (buf, transform, preview.dimensions())
    };
    let wire = if transform == ImageTransform::PngPreview {
        format!(
            "data:image/png;base64,{}",
            crate::core::tool_media::base64_encode(&buf)
        )
    } else {
        jpeg_url(&buf)
    };
    let retained =
        wire.len() + std::mem::size_of::<ImageDerivative>() + 2 * std::mem::size_of::<usize>();
    let image = Arc::new(ImageDerivative {
        identity: identity(wire.as_bytes()),
        url: wire.into_boxed_str(),
        source_dimensions,
        dimensions,
        transform,
        _memory: lease.split(retained),
    });
    publish_cached(cache, key, CachedImage::Derivative(image.clone()));
    Ok(Some(BatchPreview { source, image }))
}

// Text and diagrams have long exact runs. Sample adjacent pairs rather than scanning the
// full raster or deciding by source MIME (many phone photos arrive as PNGs).
fn flat_art(image: &DynamicImage) -> bool {
    let (w, h) = image.dimensions();
    if w < 2 {
        return true;
    }
    let mut equal = 0;
    let mut samples = 0;
    for y in (0..h).step_by((h / 48).max(1) as usize) {
        for x in (0..w - 1).step_by((w / 64).max(1) as usize) {
            equal += usize::from(image.get_pixel(x, y) == image.get_pixel(x + 1, y));
            samples += 1;
        }
    }
    equal * 2 >= samples
}

// An exact palette is particularly small for icons, line art and diagrams.
// Never quantize colors or alpha. Leave higher-depth data to the normal encoder.
fn indexed_png(source: &DynamicImage) -> Option<Vec<u8>> {
    if source.color().bits_per_pixel() > u16::from(source.color().channel_count()) * 8 {
        return None;
    }
    let (w, h) = source.dimensions();
    let mut colors = std::collections::BTreeMap::new();
    let mut palette = Vec::new();
    let mut alpha = Vec::new();
    let mut indices = Vec::with_capacity((w as usize) * h as usize);
    for (_, _, pixel) in source.pixels() {
        let rgba = pixel.0;
        let next = colors.len();
        let index = match colors.entry(rgba) {
            std::collections::btree_map::Entry::Occupied(e) => *e.get(),
            std::collections::btree_map::Entry::Vacant(e) => {
                let idx = u8::try_from(next).ok()?;
                e.insert(idx);
                palette.extend_from_slice(&rgba[..3]);
                alpha.push(rgba[3]);
                idx
            }
        };
        indices.push(index);
    }
    let (depth, bits) = match colors.len() {
        1..=2 => (png::BitDepth::One, 1),
        3..=4 => (png::BitDepth::Two, 2),
        5..=16 => (png::BitDepth::Four, 4),
        _ => (png::BitDepth::Eight, 8),
    };
    if bits < 8 {
        let mut dst = 0;
        for y in 0..h as usize {
            let row = y * w as usize;
            for x in (0..w as usize).step_by(8 / bits) {
                let mut packed = 0u8;
                for k in 0..(8 / bits).min(w as usize - x) {
                    packed |= indices[row + x + k] << (8 - bits * (1 + k));
                }
                indices[dst] = packed;
                dst += 1;
            }
        }
        indices.truncate(dst);
    }
    let mut bytes = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut bytes, w, h);
        enc.set_color(png::ColorType::Indexed);
        enc.set_depth(depth);
        enc.set_palette(palette);
        if let Some(last) = alpha.iter().rposition(|&v| v != 255) {
            alpha.truncate(last + 1);
            enc.set_trns(alpha);
        }
        enc.set_compression(png::Compression::Best);
        enc.set_filter(png::FilterType::NoFilter);
        enc.write_header().ok()?.write_image_data(&indices).ok()?;
    }
    Some(bytes)
}

// Compare decoded JPEG pixels at the same scale. Reject a smaller file if it
// loses too much color detail or introduces concentrated errors around edges.
fn close_enough(source: &RgbImage, candidate: &[u8]) -> bool {
    let Ok(decoded) = image::load_from_memory_with_format(candidate, ImageFormat::Jpeg) else {
        return false;
    };
    let Some(decoded) = decoded.as_rgb8() else {
        return false;
    };
    if source.dimensions() != decoded.dimensions() {
        return false;
    }
    let mut error = 0u64;
    let mut outliers = 0u64;
    for (a, b) in source.pixels().zip(decoded.pixels()) {
        let delta = [
            a[0].abs_diff(b[0]),
            a[1].abs_diff(b[1]),
            a[2].abs_diff(b[2]),
        ];
        error += delta.iter().map(|&v| u64::from(v)).sum::<u64>();
        outliers += u64::from(delta.iter().any(|&d| d > 24));
    }
    let count = u64::from(source.width()) * u64::from(source.height());
    error <= count * 15 && outliers * 100 <= count
}

type EncodedPreview = (Vec<u8>, ImageTransform, (u32, u32));

fn encode_preview(source: &DynamicImage, target: Size, max_edge: u32) -> Result<EncodedPreview> {
    use image::codecs::png::{CompressionType, FilterType as PngFilter, PngEncoder};
    use std::borrow::Cow;

    let flat = flat_art(source);
    let transparent = source.color().has_alpha()
        && (matches!(
            source.color(),
            image::ColorType::La16 | image::ColorType::Rgba16
        ) || source.pixels().any(|(_, _, pixel)| pixel[3] != 255));
    let native = source.width().max(source.height());
    let mut edge = native.min(if flat { 1920 } else { max_edge });
    let budget = (target.uri_limit() - JPEG_PREFIX.len()) / 4 * 3;
    let mut quality = if flat { 91 } else { 87 };
    // Estimate the next scale from the actual overshoot. Resample the oriented original
    // each time to avoid accumulating blur. A tiny final raster bounds pathological inputs.
    for pass in 0..5 {
        if pass == 4 {
            edge = edge.min(64);
        }
        let preview = if edge == native {
            Cow::Borrowed(source)
        } else {
            Cow::Owned(source.thumbnail(edge, edge))
        };
        let dimensions = preview.dimensions();
        let mut bytes = Vec::new();
        if transparent || (flat && pass == 0) {
            let compression = if flat {
                CompressionType::Default
            } else {
                CompressionType::Fast
            };
            preview.write_with_encoder(PngEncoder::new_with_quality(
                &mut bytes,
                compression,
                PngFilter::Adaptive,
            ))?;
            if let Some(smaller) = indexed_png(&preview).filter(|b| b.len() < bytes.len()) {
                bytes = smaller;
            }
            if bytes.len() <= budget {
                return Ok((bytes, ImageTransform::PngPreview, dimensions));
            }
        }
        if !transparent {
            bytes.clear();
            let rgb = preview.to_rgb8();
            JpegEncoder::new_with_quality(&mut bytes, quality).encode_image(&rgb)?;
            // Try smaller candidates before giving up spatial detail. Restrict
            // lossy trials to opaque photos close to the desired size.
            if !flat && bytes.len() <= budget * 2 && bytes.len() > 4096 {
                for trial in [54, 68] {
                    let mut candidate = Vec::new();
                    JpegEncoder::new_with_quality(&mut candidate, trial).encode_image(&rgb)?;
                    if candidate.len() < bytes.len()
                        && candidate.len() <= budget
                        && close_enough(&rgb, &candidate)
                    {
                        bytes = candidate;
                        quality = trial;
                        break;
                    }
                }
            }
            // A modest quality reduction often saves an entire scale step for photos.
            if bytes.len() > budget && bytes.len() <= budget * 3 / 2 && quality > 80 {
                quality = (quality - 8).max(75);
                bytes.clear();
                JpegEncoder::new_with_quality(&mut bytes, quality).encode_image(&rgb)?;
            }
            if bytes.len() <= budget {
                let transform = ImageTransform::Jpeg {
                    quality,
                    resized: dimensions != source.dimensions(),
                };
                return Ok((bytes, transform, dimensions));
            }
        }
        let ratio = (budget as f64 / bytes.len() as f64).sqrt();
        // Noise averages out during downsampling. A single ratio computed on
        // the original can discard more detail than the budget requires. Try
        // at least 256 pixels first, then shrink again only if it really fails.
        let floor = if pass == 0 && edge > 256 && !transparent {
            256
        } else {
            1
        };
        edge = ((edge as f64 * (ratio * 0.96).min(0.92)) as u32).max(floor);
        if !flat {
            quality = quality.min(82);
        }
    }
    anyhow::bail!("Unable to fit image preview within the request limit")
}

// Preserve moving references as animations. A single still could misrepresent their content.
fn animated(bytes: &[u8], format: ImageFormat, limits: &image::Limits) -> Result<bool> {
    use image::AnimationDecoder;
    let input = Cursor::new(bytes);
    Ok(match format {
        ImageFormat::Png => {
            image::codecs::png::PngDecoder::with_limits(input, limits.clone())?.is_apng()?
        }
        ImageFormat::WebP => image::codecs::webp::WebPDecoder::new(input)?.has_animation(),
        ImageFormat::Gif => {
            let mut decoder = image::codecs::gif::GifDecoder::new(input)?;
            decoder.set_limits(limits.clone())?;
            decoder.into_frames().nth(1).transpose()?.is_some()
        }
        _ => false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_ui_keeps_native_edges_and_alpha_losslessly() {
        for alpha in [255, 77] {
            let source = DynamicImage::ImageRgba8(image::RgbaImage::from_fn(1366, 192, |x, y| {
                if x % 17 == 0 || y % 41 == 0 {
                    image::Rgba([7, 41, 210, 255])
                } else {
                    image::Rgba([251, 253, 255, alpha])
                }
            }));
            let (bytes, transform, dimensions) =
                encode_preview(&source, Size::Surface, 1024).unwrap();
            assert_eq!(transform, ImageTransform::PngPreview);
            assert_eq!(dimensions, source.dimensions());
            assert!(uri_len(bytes.len()) <= Size::Surface.uri_limit());
            assert_eq!(
                image::load_from_memory(&bytes).unwrap().to_rgba8(),
                source.to_rgba8()
            );
        }
    }

    #[test]
    fn exact_palette_roundtrips_odd_widths_and_never_quantizes_alpha() {
        for n in [2, 3, 16, 25, 256, 257] {
            let source = DynamicImage::ImageRgba8(image::RgbaImage::from_fn(277, 8, |x, y| {
                let i = (x + y * 277) % n;
                image::Rgba([i as u8, (i >> 8) as u8, 219, 255 - i as u8])
            }));
            let packed = indexed_png(&source);
            if n > 256 {
                assert!(packed.is_none());
            } else {
                assert_eq!(
                    image::load_from_memory(&packed.unwrap())
                        .unwrap()
                        .to_rgba8(),
                    source.to_rgba8()
                );
            }
        }
    }

    #[test]
    fn compact_high_entropy_previews_fit_and_report_actual_dimensions() {
        let mut seed = 553_u32;
        let source = DynamicImage::ImageRgb8(image::RgbImage::from_fn(480, 320, |_, _| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            let [r, g, b, _] = seed.to_le_bytes();
            image::Rgb([r, g, b])
        }));
        for size in [Size::Surface, Size::Small] {
            let (bytes, transform, dimensions) = encode_preview(&source, size, 896).unwrap();
            match transform {
                ImageTransform::Jpeg {
                    quality: 75..=95,
                    resized: true,
                } => {}
                ImageTransform::Jpeg {
                    quality: 54 | 68,
                    resized: true,
                } => {
                    let edge = dimensions.0.max(dimensions.1);
                    let rgb = source.thumbnail(edge, edge).to_rgb8();
                    assert_eq!(rgb.dimensions(), dimensions);
                    assert!(close_enough(&rgb, &bytes));
                }
                _ => panic!("unexpected transform {transform:?}"),
            }
            assert_eq!(
                image::load_from_memory(&bytes).unwrap().dimensions(),
                dimensions
            );
            assert!(
                dimensions.0 >= 200 && uri_len(bytes.len()) <= size.uri_limit(),
                "preview {dimensions:?}, size {}, budget {}",
                uri_len(bytes.len()),
                size.uri_limit()
            );
        }
    }
}
