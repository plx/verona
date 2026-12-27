//! Bounded image reads and native image results for `read` and `view_image` (#201).

use std::{io::Cursor, path::Path, sync::Arc, time::SystemTime};

use async_trait::async_trait;
use base64::prelude::{BASE64_STANDARD, Engine as _};
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use verona_exec::env::{EnvError, Environment, ResolvedPath};
use verona_tools::{
    context::ToolContext,
    meta::{FileAccess, ToolMeta},
    result::{ClientRendering, ToolContent, ToolError, ToolResult},
    tool::Tool,
};
use verona_types::{BuiltinTool, ByteSize, MediaType};

use crate::{
    read::ReadTool,
    state::{FileSnapshot, FileStateTracker, ReadRange},
    visibility::PathVisibility,
};

pub(crate) const MAX_SOURCE_BYTES: usize = 64 * 1024 * 1024;
const MAX_DECODE_BYTES: u64 = 192 * 1024 * 1024;
const MAX_SIDE: u32 = 1568;
// A 3.5 MB payload stays under a 5 MB base64 limit including padding.
const MAX_PAYLOAD_BYTES: usize = 3_500_000;
static DECODERS: Semaphore = Semaphore::const_new(2);

pub(crate) fn recognized(bytes: &[u8]) -> bool {
    matches!(
        image::guess_format(bytes),
        Ok(ImageFormat::Png
            | ImageFormat::Jpeg
            | ImageFormat::Gif
            | ImageFormat::WebP
            | ImageFormat::Tiff
            | ImageFormat::Bmp
            | ImageFormat::Ico)
    )
}

pub(crate) fn image_extension(path: &Path) -> bool {
    path.extension().and_then(|s| s.to_str()).is_some_and(|s| {
        matches!(
            s.to_ascii_lowercase().as_str(),
            "png"
                | "jpg"
                | "jpeg"
                | "gif"
                | "webp"
                | "bmp"
                | "tif"
                | "tiff"
                | "ico"
                | "heic"
                | "heif"
                | "avif"
        )
    })
}

pub(crate) async fn read_bytes(
    env: &dyn Environment,
    path: &Path,
    length: u64,
) -> Result<Vec<u8>, ToolError> {
    let too_large = || {
        ToolError::failed(format!(
            "{} exceeds the {} image input limit",
            env.roots().display(path),
            ByteSize::from_len(MAX_SOURCE_BYTES)
        ))
    };
    if length > MAX_SOURCE_BYTES as u64 {
        return Err(too_large());
    }
    let bytes = match env.read_prefix(path, MAX_SOURCE_BYTES + 1).await {
        Err(EnvError::Unsupported { .. }) => env.read(path).await,
        result => result,
    }
    .map_err(|e| ToolError::failed(e.describe(env.roots())))?;
    if bytes.len() > MAX_SOURCE_BYTES {
        return Err(too_large());
    }
    Ok(bytes)
}

/// Shows the image in `bytes`. `shown` is the display path of `path`, for the
/// client.
pub(crate) async fn render(
    ctx: &ToolContext,
    path: ResolvedPath,
    shown: &str,
    bytes: Vec<u8>,
    modified: Option<SystemTime>,
    tracker: &FileStateTracker,
) -> Result<ToolResult, ToolError> {
    if bytes.len() > MAX_SOURCE_BYTES {
        return Err(ToolError::failed(format!(
            "image exceeds the {} input limit",
            ByteSize::from_len(MAX_SOURCE_BYTES)
        )));
    }
    let token = ctx.cancellation().clone();
    let permit = tokio::select! {
        () = token.cancelled() => return Err(ToolError::Cancelled),
        permit = DECODERS.acquire() => permit.map_err(|e|ToolError::failed(e.to_string()))?,
    };
    let (snapshot, preview) = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        if token.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let image = preview(&bytes, MAX_SIDE, MAX_PAYLOAD_BYTES)?;
        Ok((FileSnapshot::new(&bytes, modified), image))
    })
    .await
    .map_err(|e| ToolError::failed(format!("image worker failed: {e}")))??;
    ctx.check_cancelled()?;
    let (width, height) = preview.displayed;
    let (source_width, source_height) = preview.original;
    let structured = json!({"path":path.as_path(),"media_type":preview.media_type,"width":width,"height":height,"source_width":source_width,"source_height":source_height});
    let result = ToolResult::new(vec![ToolContent::image(
        preview.media_type,
        BASE64_STANDARD.encode(preview.payload),
    )])
    .with_structured(structured)
    .with_rendering(ClientRendering::Text {
        text: format!("{shown} ({source_width}×{source_height}, shown at {width}×{height})"),
    });
    tracker.record_read(&path, snapshot, ReadRange::Full);
    Ok(result)
}

struct Preview {
    original: (u32, u32),
    displayed: (u32, u32),
    media_type: MediaType,
    payload: Vec<u8>,
}

fn preview(bytes: &[u8], side: u32, max_bytes: usize) -> Result<Preview, ToolError> {
    use image::GenericImageView;
    let decode_error = |e| ToolError::failed(format!("Cannot decode image: {e}"));
    let format = image::guess_format(bytes).map_err(decode_error)?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(32_768);
    limits.max_image_height = Some(32_768);
    limits.max_alloc = Some(MAX_DECODE_BYTES);
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    reader.limits(limits);
    let mut decoder = reader.into_decoder().map_err(decode_error)?;
    if decoder.total_bytes() > MAX_DECODE_BYTES {
        return Err(ToolError::failed(
            "image exceeds the decoded pixel memory limit",
        ));
    }
    let orientation = decoder.orientation().map_err(decode_error)?;
    let mut image = DynamicImage::from_decoder(decoder).map_err(decode_error)?;
    image.apply_orientation(orientation);
    let original = image.dimensions();
    if original.0.max(original.1) > side {
        image = image.thumbnail(side, side);
    }
    let (output, media_type) = if format == ImageFormat::Jpeg {
        (ImageFormat::Jpeg, MediaType::IMAGE_JPEG)
    } else {
        (ImageFormat::Png, MediaType::IMAGE_PNG)
    };
    loop {
        let mut data = Cursor::new(Vec::new());
        image
            .write_to(&mut data, output)
            .map_err(|e| ToolError::failed(format!("Cannot encode image: {e}")))?;
        let payload = data.into_inner();
        if payload.len() <= max_bytes {
            return Ok(Preview {
                original,
                displayed: image.dimensions(),
                media_type,
                payload,
            });
        }
        if image.dimensions() == (1, 1) {
            return Err(ToolError::failed(
                "image output budget cannot fit a single pixel",
            ));
        }
        image = image.thumbnail(
            (image.width() * 3 / 4).max(1),
            (image.height() * 3 / 4).max(1),
        );
    }
}

/// Decode notebook display output using the same pixel and payload limits as an image read.
pub(crate) fn notebook_preview(
    encoded: &str,
    budget: usize,
) -> Result<(ToolContent, usize), ToolError> {
    let encoded = encoded
        .bytes()
        .filter(|byte| !byte.is_ascii_whitespace())
        .collect::<Vec<_>>();
    #[expect(
        clippy::map_err_ignore,
        reason = "the error adds only the place of the bad character, counted without the line breaks that the file has"
    )]
    let data = BASE64_STANDARD
        .decode(encoded)
        .map_err(|_| ToolError::failed("invalid notebook image encoding"))?;
    let image = preview(&data, MAX_SIDE, budget.min(MAX_PAYLOAD_BYTES))?;
    let size = image.payload.len();
    Ok((
        ToolContent::image(image.media_type, BASE64_STANDARD.encode(image.payload)),
        size,
    ))
}

pub(crate) fn output_schema() -> Value {
    json!({"type":"object","properties":{"path":{"type":"string"},"media_type":{"type":"string"},"width":{"type":"integer"},"height":{"type":"integer"},"source_width":{"type":"integer"},"source_height":{"type":"integer"}},"required":["path","media_type","width","height","source_width","source_height"],"additionalProperties":false})
}

/// View a raster image through the same environment, tracker and output bounds as the read tool.
#[derive(Debug)]
pub struct ViewImageTool {
    read: ReadTool,
}

impl ViewImageTool {
    /// Use the file tracker shared by this session's read and edit tools.
    #[must_use]
    pub fn new(tracker: Arc<FileStateTracker>) -> Self {
        Self {
            read: ReadTool::new(tracker),
        }
    }

    /// Asks this filter which paths are off limits, as
    /// [`ReadTool::with_visibility`] does.
    #[must_use]
    pub fn with_visibility(mut self, visibility: PathVisibility) -> Self {
        self.read = self.read.with_visibility(visibility);
        self
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    path: String,
}

#[async_trait]
impl Tool for ViewImageTool {
    fn name(&self) -> &'static str {
        BuiltinTool::ViewImage.name()
    }
    fn description(&self) -> &'static str {
        "View a local raster image or screenshot. Large images are resized to fit the model input."
    }
    fn input_schema(&self) -> Value {
        json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"],"additionalProperties":false})
    }
    fn output_schema(&self) -> Option<Value> {
        Some(output_schema())
    }
    fn meta(&self) -> ToolMeta {
        ToolMeta::read_only().with_files(FileAccess::Read)
    }
    async fn call(&self, ctx: &ToolContext, args: Value) -> Result<ToolResult, ToolError> {
        let Args { path } = serde_json::from_value(args)
            .map_err(|e| ToolError::invalid_arguments(e.to_string()))?;
        self.read.view_image(ctx, &path).await
    }
    fn missing_path_text(&self, given: &str, _displayed: &str) -> Option<String> {
        Some(crate::read::missing(given))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{GenericImageView, Rgba, RgbaImage};
    use proptest::prelude::*;

    fn bitmap(w: u32, h: u32) -> Vec<u8> {
        let pixels = RgbaImage::from_fn(w, h, |x, y| {
            let mut n = x
                .wrapping_mul(31_337)
                .wrapping_add(y.wrapping_mul(4_294_901));
            n ^= n >> 13;
            Rgba(n.wrapping_mul(1_664_525).to_le_bytes())
        });
        let mut out = Cursor::new(Vec::new());
        DynamicImage::ImageRgba8(pixels)
            .write_to(&mut out, ImageFormat::Bmp)
            .expect("encode BMP fixture");
        out.into_inner()
    }

    #[test]
    fn transcodes_and_shrinks_a_large_raster_to_a_decodable_native_block() {
        let result =
            preview(&bitmap(3701, 79), MAX_SIDE, MAX_PAYLOAD_BYTES).expect("resize oversized BMP");
        assert_eq!(result.original, (3701, 79));
        assert_eq!(result.displayed.0, MAX_SIDE);
        assert_eq!(result.media_type, MediaType::IMAGE_PNG);
        assert_eq!(
            image::load_from_memory(&result.payload)
                .expect("native PNG")
                .dimensions(),
            result.displayed
        );
    }

    #[test]
    fn byte_budget_can_force_further_resizing_and_has_a_floor() {
        let source = bitmap(150, 110);
        let preview = preview(&source, MAX_SIDE, 1024).expect("fit encoded PNG");
        assert!(preview.payload.len() <= 1024);
        assert!(preview.displayed.0 < 150);
        assert!(super::preview(&source, MAX_SIDE, 1).is_err());
    }

    proptest! {
        #[test]
        fn image_dimensions_and_encoding_fit_across_aspect_ratios(
            width in 1u32..38, height in 1u32..38, bound in 1u32..25
        ) {
            let result = preview(&bitmap(width,height),bound,64*1024).expect("small fixture");
            let (w,h) = result.displayed;
            prop_assert!(w >= 1 && h >= 1 && w <= width.min(bound) && h <= height.min(bound));
            prop_assert_eq!(image::load_from_memory(&result.payload).expect("PNG").dimensions(),(w,h));
            prop_assert!((w*height).abs_diff(h*width) <= width.max(height));
        }
    }
}
