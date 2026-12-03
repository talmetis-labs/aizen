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
            Self::Small => 96 * 1024,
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
    let max_edge: u32 = if target == Size::Small { 896 } else { 1280 };
    let preview_pixels = pixels.min(u64::from(max_edge).pow(2)) as usize;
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
            JpegEncoder::new_with_quality(&mut buf, QUALITY).encode_image(&preview.to_rgb8())?;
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
    let wire = if transparent {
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
        dimensions: preview.dimensions(),
        transform,
        _memory: lease.split(retained),
    });
    publish_cached(cache, key, CachedImage::Derivative(image.clone()));
    Ok(Some(BatchPreview { source, image }))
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
