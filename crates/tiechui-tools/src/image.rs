//! Shared image sniffing, EXIF orientation normalization, resizing, and decode memory gating.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::fmt;
use std::io::Cursor;
use std::sync::{Condvar, LazyLock, Mutex};
use std::time::{Duration, Instant};

use base64::{Engine, engine::general_purpose::STANDARD};
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::metadata::Orientation;
use image::{
    ColorType, DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits, Rgb, RgbImage,
    RgbaImage,
};
use tokio_util::sync::CancellationToken;

/// Maximum width or height after auto-resizing.
pub const MAX_DIMENSION: u32 = 2000;
pub const MAX_BASE64_BYTES: usize = 4_718_592;
pub const DEFAULT_MAX_SOURCE_BYTES: usize = 50 * 1024 * 1024;
pub const DEFAULT_MAX_SINGLE_DECODE_BYTES: u64 = 256 * 1024 * 1024;
pub const DEFAULT_MAX_TOTAL_DECODE_BYTES: u64 = 512 * 1024 * 1024;

const HEADER_INSPECT_MAX_ALLOC_BYTES: u64 = 2 * 1024 * 1024;
const MAX_JPEG_HEADER_MARKERS: usize = 512;
const LANCZOS_INTERMEDIATE_BPP: u64 = 16;
const CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(25);
const JPEG_QUALITIES: [u8; 4] = [80, 70, 55, 40];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageError {
    Cancelled,
    UnsupportedFormat,
    InvalidBase64(String),
    InvalidImage(String),
    SourceTooLarge {
        size: usize,
        limit: usize,
    },
    TooLargeToDecode {
        width: u32,
        height: u32,
        estimated_bytes: u64,
        limit_bytes: u64,
    },
    ConvertFailed,
    ResizeFailed,
}

impl fmt::Display for ImageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => f.write_str("Operation aborted"),
            Self::UnsupportedFormat => f.write_str("unsupported image format"),
            Self::InvalidBase64(err) => write!(f, "invalid base64 image payload: {err}"),
            Self::InvalidImage(err) => write!(f, "invalid image data: {err}"),
            Self::SourceTooLarge { size, limit } => {
                write!(
                    f,
                    "image source size {size} bytes exceeds limit {limit} bytes"
                )
            }
            Self::TooLargeToDecode {
                width,
                height,
                estimated_bytes,
                limit_bytes,
            } => write!(
                f,
                "image dimensions {width}x{height} require {estimated_bytes} decoded bytes, exceeding decode memory limit {limit_bytes} bytes"
            ),
            Self::ConvertFailed => {
                f.write_str("could not convert image to a supported inline format")
            }
            Self::ResizeFailed => {
                f.write_str("could not resize image below the inline image size limit")
            }
        }
    }
}

impl std::error::Error for ImageError {}

struct GateState {
    active_bytes: u64,
    next_ticket: u64,
    waiters: VecDeque<u64>,
}

pub struct ImageDecodeGate {
    max_total_bytes: u64,
    max_single_bytes: u64,
    state: Mutex<GateState>,
    changed: Condvar,
}

/// RAII permit holding reserved decoded-byte budget until pixel buffers are dropped.
pub struct DecodePermit<'a> {
    gate: &'a ImageDecodeGate,
    bytes: u64,
}

impl DecodePermit<'_> {
    pub fn bytes(&self) -> u64 {
        self.bytes
    }
}

impl Drop for DecodePermit<'_> {
    fn drop(&mut self) {
        let mut state = self.gate.lock_state();
        state.active_bytes = state.active_bytes.saturating_sub(self.bytes);
        self.gate.changed.notify_all();
    }
}

impl ImageDecodeGate {
    pub fn new(max_total_bytes: u64, max_single_bytes: u64) -> Self {
        Self {
            max_total_bytes,
            max_single_bytes,
            state: Mutex::new(GateState {
                active_bytes: 0,
                next_ticket: 0,
                waiters: VecDeque::new(),
            }),
            changed: Condvar::new(),
        }
    }

    pub fn active_bytes(&self) -> u64 {
        self.lock_state().active_bytes
    }

    pub fn single_limit(&self) -> u64 {
        self.max_single_bytes.min(self.max_total_bytes)
    }

    /// Checks header dimensions against single-image and total memory caps without reserving budget.
    pub fn validate_dimensions(&self, width: u32, height: u32) -> Result<u64, ImageError> {
        let estimated = estimated_decoded_bytes(width, height);
        self.validate_budget(width, height, estimated)
    }

    /// Checks an explicit peak byte reservation against single-image and total memory caps.
    pub fn validate_budget(
        &self,
        width: u32,
        height: u32,
        needed_bytes: u64,
    ) -> Result<u64, ImageError> {
        if width == 0 || height == 0 {
            return Err(ImageError::InvalidImage("image has zero dimension".into()));
        }
        let limit = self.single_limit();
        if needed_bytes > limit {
            return Err(ImageError::TooLargeToDecode {
                width,
                height,
                estimated_bytes: needed_bytes,
                limit_bytes: limit,
            });
        }
        Ok(needed_bytes)
    }

    /// Reserves estimated RGBA decode memory in arrival order, rejecting oversized images immediately.
    pub fn acquire(
        &self,
        width: u32,
        height: u32,
        cancel: Option<&CancellationToken>,
    ) -> Result<DecodePermit<'_>, ImageError> {
        let needed = self.validate_dimensions(width, height)?;
        self.acquire_bytes(width, height, needed, cancel, None)
    }

    /// Reserves an explicit peak decode byte budget in arrival order, honoring cancellation and optional wait timeout.
    pub fn acquire_bytes(
        &self,
        width: u32,
        height: u32,
        needed_bytes: u64,
        cancel: Option<&CancellationToken>,
        timeout: Option<Duration>,
    ) -> Result<DecodePermit<'_>, ImageError> {
        let needed = self.validate_budget(width, height, needed_bytes)?;
        let deadline = timeout.map(|dur| Instant::now() + dur);
        let mut state = self.lock_state();
        if is_cancelled(cancel) {
            return Err(ImageError::Cancelled);
        }
        if state.waiters.is_empty()
            && state.active_bytes.saturating_add(needed) <= self.max_total_bytes
        {
            state.active_bytes = state.active_bytes.saturating_add(needed);
            return Ok(DecodePermit {
                gate: self,
                bytes: needed,
            });
        }
        let ticket = state.next_ticket;
        state.next_ticket = state.next_ticket.wrapping_add(1);
        state.waiters.push_back(ticket);
        self.wait_for_turn(state, ticket, needed, cancel, deadline)
    }

    fn wait_for_turn(
        &self,
        mut state: std::sync::MutexGuard<'_, GateState>,
        ticket: u64,
        needed: u64,
        cancel: Option<&CancellationToken>,
        deadline: Option<Instant>,
    ) -> Result<DecodePermit<'_>, ImageError> {
        loop {
            if is_cancelled(cancel) || deadline.is_some_and(|limit| Instant::now() >= limit) {
                remove_waiter(&mut state, ticket);
                self.changed.notify_all();
                return Err(ImageError::Cancelled);
            }
            if state.waiters.front() == Some(&ticket)
                && state.active_bytes.saturating_add(needed) <= self.max_total_bytes
            {
                state.waiters.pop_front();
                state.active_bytes = state.active_bytes.saturating_add(needed);
                self.changed.notify_all();
                return Ok(DecodePermit {
                    gate: self,
                    bytes: needed,
                });
            }
            state = self.wait_step(state, cancel, deadline);
        }
    }

    fn wait_step<'a>(
        &self,
        state: std::sync::MutexGuard<'a, GateState>,
        cancel: Option<&CancellationToken>,
        deadline: Option<Instant>,
    ) -> std::sync::MutexGuard<'a, GateState> {
        let wait_duration = match (cancel.is_some(), deadline) {
            (_, Some(limit)) => {
                let remaining = limit.saturating_duration_since(Instant::now());
                Some(if cancel.is_some() {
                    remaining.min(CANCEL_POLL_INTERVAL)
                } else {
                    remaining
                })
            }
            (true, None) => Some(CANCEL_POLL_INTERVAL),
            (false, None) => None,
        };
        if let Some(duration) = wait_duration {
            self.changed
                .wait_timeout(state, duration)
                .unwrap_or_else(|e| e.into_inner())
                .0
        } else {
            self.changed.wait(state).unwrap_or_else(|e| e.into_inner())
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, GateState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

fn remove_waiter(state: &mut GateState, ticket: u64) {
    if let Some(pos) = state.waiters.iter().position(|id| *id == ticket) {
        state.waiters.remove(pos);
    }
}

static DEFAULT_DECODE_GATE: LazyLock<ImageDecodeGate> = LazyLock::new(|| {
    ImageDecodeGate::new(
        DEFAULT_MAX_TOTAL_DECODE_BYTES,
        DEFAULT_MAX_SINGLE_DECODE_BYTES,
    )
});

/// Returns the shared process-wide image decode memory gate.
pub fn default_decode_gate() -> &'static ImageDecodeGate {
    &DEFAULT_DECODE_GATE
}

/// Estimates uncompressed RGBA8 memory for an image with the given dimensions.
pub fn estimated_decoded_bytes(width: u32, height: u32) -> u64 {
    u64::from(width)
        .saturating_mul(u64::from(height))
        .saturating_mul(4)
}

/// Estimates peak decoded + transform/resize pixel memory for a specific native format and orientation.
pub fn estimated_peak_decode_bytes(
    width: u32,
    height: u32,
    color_type: ColorType,
    orientation: Orientation,
    auto_resize: bool,
) -> u64 {
    estimated_peak_decode_bytes_for_target(
        width,
        height,
        color_type,
        orientation,
        auto_resize,
        false,
    )
}

fn estimated_peak_decode_bytes_for_target(
    width: u32,
    height: u32,
    color_type: ColorType,
    orientation: Orientation,
    auto_resize: bool,
    force_rgba: bool,
) -> u64 {
    let pixels = u64::from(width).saturating_mul(u64::from(height));
    let native_bpp = u64::from(color_type.bytes_per_pixel());
    let native_bytes = pixels.saturating_mul(native_bpp);
    let target_rgba = color_type.has_alpha() || force_rgba;
    let working_bpp = if target_rgba { 4u64 } else { 3u64 };
    let working_bytes = pixels.saturating_mul(working_bpp);

    let rotate_peak = if swaps_axes(orientation) {
        native_bytes.saturating_mul(2)
    } else {
        native_bytes
    };
    let zero_copy_convert = matches!(color_type, ColorType::Rgba8)
        || (!target_rgba && matches!(color_type, ColorType::Rgb8));
    let convert_peak = if zero_copy_convert {
        working_bytes
    } else {
        native_bytes.saturating_add(working_bytes)
    };

    let (ow, oh) = if swaps_axes(orientation) {
        (height, width)
    } else {
        (width, height)
    };
    let resize_peak = if auto_resize {
        let (fw, fh) = fit_dimensions(ow, oh);
        if (fw, fh) != (ow, oh) {
            let intermediate = u64::from(ow)
                .saturating_mul(u64::from(fh))
                .saturating_mul(LANCZOS_INTERMEDIATE_BPP);
            let fitted = u64::from(fw)
                .saturating_mul(u64::from(fh))
                .saturating_mul(working_bpp);
            working_bytes
                .saturating_add(intermediate)
                .saturating_add(fitted)
        } else {
            let sw = ((f64::from(ow) * 0.75).floor() as u32).max(1);
            let sh = ((f64::from(oh) * 0.75).floor() as u32).max(1);
            let inter = u64::from(ow)
                .saturating_mul(u64::from(sh))
                .saturating_mul(LANCZOS_INTERMEDIATE_BPP);
            let shrunk = u64::from(sw)
                .saturating_mul(u64::from(sh))
                .saturating_mul(working_bpp);
            let composite = if target_rgba {
                working_bytes.saturating_add(pixels.saturating_mul(3))
            } else {
                working_bytes
            };
            working_bytes
                .saturating_add(inter)
                .saturating_add(shrunk)
                .max(composite)
        }
    } else {
        working_bytes
    };

    native_bytes
        .max(rotate_peak)
        .max(convert_peak)
        .max(resize_peak)
}

/// Returns the Base64-encoded length for `raw_len` bytes using standard padded encoding.
pub fn base64_encoded_len(raw_len: usize) -> usize {
    raw_len.div_ceil(3).saturating_mul(4)
}

#[derive(Clone, Copy)]
pub struct ProcessOptions<'a> {
    pub auto_resize: bool,
    pub max_source_bytes: Option<usize>,
    pub gate: &'a ImageDecodeGate,
    pub wait_timeout: Option<Duration>,
}

impl Default for ProcessOptions<'static> {
    fn default() -> Self {
        Self {
            auto_resize: true,
            max_source_bytes: Some(DEFAULT_MAX_SOURCE_BYTES),
            gate: default_decode_gate(),
            wait_timeout: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessedImage {
    pub mime_type: &'static str,
    pub bytes: Vec<u8>,
    pub original_dimensions: Option<(u32, u32)>,
    pub output_dimensions: Option<(u32, u32)>,
    pub converted_from: Option<&'static str>,
    pub reencoded_for_limit: bool,
    pub orientation_applied: bool,
}

impl ProcessedImage {
    fn passthrough(
        mime_type: &'static str,
        bytes: Vec<u8>,
        dimensions: Option<(u32, u32)>,
    ) -> Self {
        Self {
            mime_type,
            bytes,
            original_dimensions: dimensions,
            output_dimensions: dimensions,
            converted_from: None,
            reencoded_for_limit: false,
            orientation_applied: false,
        }
    }

    pub fn into_mime_and_base64(self) -> (String, String) {
        (self.mime_type.to_owned(), STANDARD.encode(self.bytes))
    }
}

/// Sniffs supported inline image formats from magic bytes (JPEG, non-APNG PNG, GIF, WEBP, BMP).
pub fn sniff_mime(bytes: &[u8]) -> Option<&'static str> {
    // Reject JPEG-LS (0xFF 0xD8 0xFF 0xF7), which standard decoders and providers do not support.
    if bytes.starts_with(&[255, 216, 255]) && bytes.get(3) != Some(&247) {
        return Some("image/jpeg");
    }
    if is_non_apng_png(bytes) {
        return Some("image/png");
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        return Some("image/webp");
    }
    if is_valid_bmp(bytes) {
        return Some("image/bmp");
    }
    None
}

fn is_non_apng_png(bytes: &[u8]) -> bool {
    if !bytes.starts_with(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR") {
        return false;
    }
    let mut at = 8usize;
    while at + 8 <= bytes.len() {
        let Some(len_bytes) = bytes.get(at..at + 4) else {
            return false;
        };
        let Ok(arr) = len_bytes.try_into() else {
            return false;
        };
        let length = u32::from_be_bytes(arr) as usize;
        let kind = &bytes[at + 4..at + 8];
        if kind == b"acTL" {
            return false;
        }
        if kind == b"IDAT" {
            break;
        }
        let Some(next) = at.checked_add(length).and_then(|v| v.checked_add(12)) else {
            return false;
        };
        at = next;
    }
    true
}

fn is_valid_bmp(bytes: &[u8]) -> bool {
    if !bytes.starts_with(b"BM") || bytes.len() < 26 {
        return false;
    }
    let size = u32_le(bytes, 2);
    let offset = u32_le(bytes, 10);
    let header = u32_le(bytes, 14);
    let valid_bounds =
        (size == 0 || (size >= 26 && offset < size)) && u64::from(offset) >= 14 + u64::from(header);
    valid_bounds
        && bmp_planes_and_bits(bytes, header)
            .is_some_and(|(planes, bits)| planes == 1 && [1, 4, 8, 16, 24, 32].contains(&bits))
}

fn bmp_planes_and_bits(bytes: &[u8], header: u32) -> Option<(u16, u16)> {
    if header == 12 {
        Some((u16_le(bytes, 22), u16_le(bytes, 24)))
    } else if (40..=124).contains(&header) && bytes.len() >= 30 {
        Some((u16_le(bytes, 26), u16_le(bytes, 28)))
    } else {
        None
    }
}

fn u16_le(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

fn u32_le(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

fn header_inspect_limits() -> Limits {
    let mut limits = Limits::default();
    limits.max_image_width = None;
    limits.max_image_height = None;
    limits.max_alloc = Some(HEADER_INSPECT_MAX_ALLOC_BYTES);
    limits
}

fn png_ihdr_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 24 || !bytes.starts_with(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR") {
        return None;
    }
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    (width > 0 && height > 0).then_some((width, height))
}

fn check_webp_metadata_bounds(bytes: &[u8]) -> Result<(), ImageError> {
    if !bytes.starts_with(b"RIFF") || bytes.get(8..12) != Some(b"WEBP") {
        return Ok(());
    }
    let mut at = 12usize;
    while at + 8 <= bytes.len() {
        let tag = &bytes[at..at + 4];
        let size = u32_le(bytes, at + 4);
        if (tag == b"EXIF" || tag == b"ICCP" || tag == b"XMP ")
            && u64::from(size) > HEADER_INSPECT_MAX_ALLOC_BYTES
        {
            return Err(ImageError::InvalidImage(
                "image metadata chunk exceeds header inspection limit".into(),
            ));
        }
        let padded = (size as usize).saturating_add(size as usize & 1);
        let Some(next) = at.checked_add(8).and_then(|v| v.checked_add(padded)) else {
            break;
        };
        at = next;
    }
    Ok(())
}

struct ParsedJpegHeader {
    width: u32,
    height: u32,
    color_type: ColorType,
    components: u8,
    progressive: bool,
    orientation: Orientation,
}

fn is_jpeg_sof_marker(marker: u8) -> bool {
    matches!(
        marker,
        0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF
    )
}

fn is_progressive_jpeg_sof(marker: u8) -> bool {
    matches!(marker, 0xC2 | 0xC6 | 0xCA | 0xCE)
}

fn gif_header_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 13 || !(bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) {
        return None;
    }
    let width = u32::from(u16::from_le_bytes([bytes[6], bytes[7]]));
    let height = u32::from(u16::from_le_bytes([bytes[8], bytes[9]]));
    (width > 0 && height > 0).then_some((width, height))
}

fn parse_jpeg_header(bytes: &[u8]) -> Result<ParsedJpegHeader, ImageError> {
    if !bytes.starts_with(&[0xFF, 0xD8]) {
        return Err(ImageError::InvalidImage("invalid JPEG header".into()));
    }
    let mut offset = 2usize;
    let mut sof: Option<(u32, u32, ColorType, u8, bool)> = None;
    let mut orientation: Option<Orientation> = None;
    let mut saw_sos = false;

    for _ in 0..MAX_JPEG_HEADER_MARKERS {
        if offset + 1 >= bytes.len() || bytes[offset] != 0xFF {
            break;
        }
        let mut fill = 0usize;
        while offset + 1 < bytes.len() && bytes[offset + 1] == 0xFF {
            fill += 1;
            if fill > 16 {
                return Err(ImageError::InvalidImage(
                    "malformed JPEG marker fill".into(),
                ));
            }
            offset += 1;
        }
        if offset + 1 >= bytes.len() {
            break;
        }
        let marker = bytes[offset + 1];
        if matches!(marker, 0x01 | 0xD0..=0xD8) {
            offset += 2;
            continue;
        }
        if marker == 0xD9 {
            break;
        }
        if offset + 4 > bytes.len() {
            return Err(ImageError::InvalidImage("truncated JPEG segment".into()));
        }
        let seg_len = usize::from(u16::from_be_bytes([bytes[offset + 2], bytes[offset + 3]]));
        if seg_len < 2 {
            return Err(ImageError::InvalidImage(
                "invalid JPEG segment length".into(),
            ));
        }
        let payload_start = offset + 4;
        let Some(next) = offset.checked_add(2).and_then(|v| v.checked_add(seg_len)) else {
            return Err(ImageError::InvalidImage(
                "JPEG segment length overflow".into(),
            ));
        };
        if next > bytes.len() {
            return Err(ImageError::InvalidImage("truncated JPEG segment".into()));
        }
        if marker == 0xDA {
            saw_sos = true;
            break;
        }
        let payload = &bytes[payload_start..next];

        if marker == 0xE1
            && orientation.is_none()
            && payload.starts_with(b"Exif\0\0")
            && (payload.len() as u64) <= HEADER_INSPECT_MAX_ALLOC_BYTES
        {
            orientation = Orientation::from_exif_chunk(&payload[6..]);
        } else if is_jpeg_sof_marker(marker) && sof.is_none() {
            if payload.len() < 6 {
                return Err(ImageError::InvalidImage("truncated JPEG SOF marker".into()));
            }
            let precision = payload[0];
            let height = u32::from(u16::from_be_bytes([payload[1], payload[2]]));
            let width = u32::from(u16::from_be_bytes([payload[3], payload[4]]));
            let components = payload[5];
            if width == 0 || height == 0 {
                return Err(ImageError::InvalidImage(
                    "JPEG frame has zero dimension".into(),
                ));
            }
            let color_type = match (components, precision > 8) {
                (1, false) => ColorType::L8,
                (1, true) => ColorType::L16,
                (3, false) => ColorType::Rgb8,
                (3, true) => ColorType::Rgb16,
                (4, false) => ColorType::Rgba8,
                (4, true) => ColorType::Rgba16,
                _ => {
                    return Err(ImageError::InvalidImage(format!(
                        "unsupported JPEG component count {components}"
                    )));
                }
            };
            sof = Some((
                width,
                height,
                color_type,
                components,
                is_progressive_jpeg_sof(marker),
            ));
        }

        offset = next;
    }

    if !saw_sos {
        return Err(ImageError::InvalidImage(
            "truncated JPEG missing SOS marker".into(),
        ));
    }
    let (width, height, color_type, components, progressive) =
        sof.ok_or_else(|| ImageError::InvalidImage("JPEG header missing SOF dimensions".into()))?;
    Ok(ParsedJpegHeader {
        width,
        height,
        color_type,
        components,
        progressive,
        orientation: orientation.unwrap_or(Orientation::NoTransforms),
    })
}

/// Reads image dimensions from the header only, without decoding pixel buffers.
pub fn inspect_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if let Some(dims) = png_ihdr_dimensions(bytes) {
        return Some(dims);
    }
    if let Some(dims) = gif_header_dimensions(bytes) {
        return Some(dims);
    }
    if bytes.starts_with(&[0xFF, 0xD8]) {
        return parse_jpeg_header(bytes)
            .ok()
            .map(|header| (header.width, header.height));
    }
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    reader.limits(header_inspect_limits());
    let (width, height) = reader.into_dimensions().ok()?;
    (width > 0 && height > 0).then_some((width, height))
}

/// Decodes a base64 image payload to report its decoded byte length and optional header dimensions.
pub fn inspect_base64_image(data: &str) -> (u64, Option<u32>, Option<u32>) {
    let trimmed = data.trim();
    match base64::engine::general_purpose::STANDARD.decode(trimmed) {
        Ok(bytes) => {
            let dims = inspect_dimensions(&bytes);
            (
                bytes.len() as u64,
                dims.map(|(w, _)| w),
                dims.map(|(_, h)| h),
            )
        }
        Err(_) => ((trimmed.len() as u64).saturating_mul(3) / 4, None, None),
    }
}

struct ImageHeader {
    width: u32,
    height: u32,
    orientation: Orientation,
    peak_bytes: u64,
}

impl ImageHeader {
    fn oriented_dimensions(&self) -> (u32, u32) {
        if swaps_axes(self.orientation) {
            (self.height, self.width)
        } else {
            (self.width, self.height)
        }
    }
}

fn swaps_axes(orientation: Orientation) -> bool {
    matches!(
        orientation,
        Orientation::Rotate90
            | Orientation::Rotate270
            | Orientation::Rotate90FlipH
            | Orientation::Rotate270FlipH
    )
}

fn decoder_overhead_for_gate(gate: &ImageDecodeGate) -> u64 {
    HEADER_INSPECT_MAX_ALLOC_BYTES.min(gate.single_limit() / 4)
}

fn inspect_header(
    bytes: &[u8],
    mime: &'static str,
    gate: &ImageDecodeGate,
    auto_resize: bool,
) -> Result<ImageHeader, ImageError> {
    if mime == "image/jpeg" {
        let jpeg = parse_jpeg_header(bytes)?;
        let overhead = decoder_overhead_for_gate(gate).saturating_add(bytes.len() as u64);
        let mut decode_peak = estimated_peak_decode_bytes_for_target(
            jpeg.width,
            jpeg.height,
            jpeg.color_type,
            jpeg.orientation,
            auto_resize,
            false,
        );
        if jpeg.progressive {
            let pixels = u64::from(jpeg.width).saturating_mul(u64::from(jpeg.height));
            let native_bytes = pixels.saturating_mul(u64::from(jpeg.color_type.bytes_per_pixel()));
            // zune-jpeg allocates full-frame i16 coefficient planes alongside the output buffer.
            let coeff_planes = pixels
                .saturating_mul(u64::from(jpeg.components))
                .saturating_mul(2);
            decode_peak = decode_peak.max(native_bytes.saturating_add(coeff_planes));
        }
        let peak_bytes = decode_peak.saturating_add(overhead);
        gate.validate_budget(jpeg.width, jpeg.height, peak_bytes)?;
        return Ok(ImageHeader {
            width: jpeg.width,
            height: jpeg.height,
            orientation: jpeg.orientation,
            peak_bytes,
        });
    }
    if mime == "image/gif" {
        let (width, height) = gif_header_dimensions(bytes)
            .ok_or_else(|| ImageError::InvalidImage("invalid GIF header".into()))?;
        let overhead = decoder_overhead_for_gate(gate).saturating_add(bytes.len() as u64);
        let peak_bytes = estimated_peak_decode_bytes_for_target(
            width,
            height,
            ColorType::Rgba8,
            Orientation::NoTransforms,
            auto_resize,
            false,
        )
        .saturating_add(overhead);
        gate.validate_budget(width, height, peak_bytes)?;
        return Ok(ImageHeader {
            width,
            height,
            orientation: Orientation::NoTransforms,
            peak_bytes,
        });
    }

    check_webp_metadata_bounds(bytes)?;
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|err| ImageError::InvalidImage(err.to_string()))?;
    reader.limits(header_inspect_limits());
    let mut decoder = reader
        .into_decoder()
        .map_err(|err| ImageError::InvalidImage(err.to_string()))?;
    let (width, height) = decoder.dimensions();
    let color_type = decoder.color_type();
    let force_rgba = mime == "image/bmp";
    let overhead = decoder_overhead_for_gate(gate);
    let base_peak = estimated_peak_decode_bytes_for_target(
        width,
        height,
        color_type,
        Orientation::NoTransforms,
        auto_resize,
        force_rgba,
    )
    .saturating_add(overhead);
    gate.validate_budget(width, height, base_peak)?;

    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let peak_bytes = estimated_peak_decode_bytes_for_target(
        width,
        height,
        color_type,
        orientation,
        auto_resize,
        force_rgba,
    )
    .saturating_add(overhead);
    gate.validate_budget(width, height, peak_bytes)?;
    Ok(ImageHeader {
        width,
        height,
        orientation,
        peak_bytes,
    })
}

/// Decodes, gates, applies EXIF orientation, converts BMP, and resizes/re-encodes base64 image data.
pub fn process_image_base64(
    base64_data: &str,
    cancel: Option<&CancellationToken>,
    options: ProcessOptions<'_>,
) -> Result<ProcessedImage, ImageError> {
    check_cancel(cancel)?;
    let trimmed = base64_data.trim();
    if let Some(limit) = options.max_source_bytes {
        let max_encoded = base64_encoded_len(limit);
        if trimmed.len() > max_encoded {
            return Err(ImageError::SourceTooLarge {
                size: trimmed.len() / 4 * 3,
                limit,
            });
        }
    }
    let bytes = STANDARD
        .decode(trimmed)
        .map_err(|err| ImageError::InvalidBase64(err.to_string()))?;
    process_image_bytes(bytes, cancel, options)
}

/// Validates, gates, applies EXIF orientation, converts BMP, and resizes/re-encodes image bytes.
pub fn process_image_bytes(
    bytes: Vec<u8>,
    cancel: Option<&CancellationToken>,
    options: ProcessOptions<'_>,
) -> Result<ProcessedImage, ImageError> {
    check_cancel(cancel)?;
    check_source_limit(bytes.len(), options.max_source_bytes)?;
    let mime = sniff_mime(&bytes).ok_or(ImageError::UnsupportedFormat)?;
    if !options.auto_resize && mime != "image/bmp" {
        check_cancel(cancel)?;
        return Ok(ProcessedImage::passthrough(mime, bytes, None));
    }
    check_cancel(cancel)?;
    let header = inspect_header(&bytes, mime, options.gate, options.auto_resize)?;
    let oriented = header.oriented_dimensions();
    if !needs_pixel_decode(mime, &header, bytes.len(), options.auto_resize) {
        check_cancel(cancel)?;
        return Ok(ProcessedImage::passthrough(mime, bytes, Some(oriented)));
    }
    decode_and_reencode(&bytes, mime, &header, cancel, options)
}

fn check_source_limit(size: usize, limit: Option<usize>) -> Result<(), ImageError> {
    if let Some(limit) = limit
        && size > limit
    {
        return Err(ImageError::SourceTooLarge { size, limit });
    }
    Ok(())
}

fn needs_pixel_decode(mime: &str, header: &ImageHeader, raw_len: usize, auto_resize: bool) -> bool {
    let (w, h) = header.oriented_dimensions();
    mime == "image/bmp"
        || header.orientation != Orientation::NoTransforms
        || (auto_resize && exceeds_inline_limits(w, h, raw_len))
}

fn decode_and_reencode(
    bytes: &[u8],
    mime: &'static str,
    header: &ImageHeader,
    cancel: Option<&CancellationToken>,
    options: ProcessOptions<'_>,
) -> Result<ProcessedImage, ImageError> {
    let permit = options.gate.acquire_bytes(
        header.width,
        header.height,
        header.peak_bytes,
        cancel,
        options.wait_timeout,
    )?;
    check_cancel(cancel)?;
    let image = decode_oriented(bytes, mime, header, permit.bytes(), cancel)?;
    reencode_decoded(
        image,
        mime,
        header.orientation != Orientation::NoTransforms,
        options.auto_resize,
        bytes.len(),
        cancel,
    )
}

fn exceeds_inline_limits(width: u32, height: u32, raw_len: usize) -> bool {
    width > MAX_DIMENSION
        || height > MAX_DIMENSION
        || base64_encoded_len(raw_len) >= MAX_BASE64_BYTES
}

fn decode_oriented(
    bytes: &[u8],
    mime: &'static str,
    header: &ImageHeader,
    max_alloc: u64,
    cancel: Option<&CancellationToken>,
) -> Result<DynamicImage, ImageError> {
    check_cancel(cancel)?;
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|err| ImageError::InvalidImage(err.to_string()))?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(header.width);
    limits.max_image_height = Some(header.height);
    limits.max_alloc = Some(max_alloc);
    reader.limits(limits);
    let mut image = reader
        .decode()
        .map_err(|err| ImageError::InvalidImage(err.to_string()))?;
    check_cancel(cancel)?;
    image.apply_orientation(header.orientation);
    check_cancel(cancel)?;
    let normalized = match image {
        DynamicImage::ImageRgba8(buf) => DynamicImage::ImageRgba8(buf),
        other if mime == "image/bmp" || other.color().has_alpha() => {
            DynamicImage::ImageRgba8(other.into_rgba8())
        }
        DynamicImage::ImageRgb8(buf) => DynamicImage::ImageRgb8(buf),
        other => DynamicImage::ImageRgb8(other.into_rgb8()),
    };
    Ok(normalized)
}

fn has_transparency(image: &DynamicImage) -> bool {
    match image {
        DynamicImage::ImageRgba8(buf) => buf.pixels().any(|p| p[3] < 255),
        DynamicImage::ImageLumaA8(buf) => buf.pixels().any(|p| p[1] < 255),
        _ => false,
    }
}

fn composite_over_white(rgba: &RgbaImage) -> RgbImage {
    let (w, h) = rgba.dimensions();
    let mut out = RgbImage::new(w, h);
    for (src, dst) in rgba.pixels().zip(out.pixels_mut()) {
        let alpha = u16::from(src[3]);
        if alpha == 255 {
            *dst = Rgb([src[0], src[1], src[2]]);
        } else if alpha == 0 {
            *dst = Rgb([255, 255, 255]);
        } else {
            let inv = 255 - alpha;
            let blend = |c: u8| ((u16::from(c) * alpha + 255 * inv + 127) / 255) as u8;
            *dst = Rgb([blend(src[0]), blend(src[1]), blend(src[2])]);
        }
    }
    out
}

fn reencode_decoded(
    image: DynamicImage,
    source_mime: &'static str,
    orientation_applied: bool,
    auto_resize: bool,
    source_len: usize,
    cancel: Option<&CancellationToken>,
) -> Result<ProcessedImage, ImageError> {
    check_cancel(cancel)?;
    let (width, height) = (image.width(), image.height());
    let converted_from = (source_mime == "image/bmp").then_some(source_mime);
    if converted_from.is_some() && (!auto_resize || width.max(height) <= MAX_DIMENSION) {
        let png_bytes = encode_png(&image).ok_or(ImageError::ConvertFailed)?;
        check_cancel(cancel)?;
        if !auto_resize || !exceeds_inline_limits(width, height, png_bytes.len()) {
            return Ok(ProcessedImage {
                mime_type: "image/png",
                bytes: png_bytes,
                original_dimensions: Some((width, height)),
                output_dimensions: Some((width, height)),
                converted_from,
                reencoded_for_limit: false,
                orientation_applied,
            });
        }
    }
    let encoded = encode_fit_loop(image, cancel)?;
    check_cancel(cancel)?;
    let (out_w, out_h) = encoded.dimensions;
    let reencoded_for_limit =
        (out_w, out_h) != (width, height) || exceeds_inline_limits(width, height, source_len);
    Ok(ProcessedImage {
        mime_type: encoded.mime_type,
        bytes: encoded.bytes,
        original_dimensions: Some((width, height)),
        output_dimensions: Some((out_w, out_h)),
        converted_from,
        reencoded_for_limit,
        orientation_applied,
    })
}

struct EncodedCandidate {
    bytes: Vec<u8>,
    mime_type: &'static str,
    dimensions: (u32, u32),
}

fn fit_dimensions(width: u32, height: u32) -> (u32, u32) {
    let (mut w, mut h) = (width, height);
    if w > MAX_DIMENSION {
        h = ((h as f64 * f64::from(MAX_DIMENSION) / w as f64).round() as u32).max(1);
        w = MAX_DIMENSION;
    }
    if h > MAX_DIMENSION {
        w = ((w as f64 * f64::from(MAX_DIMENSION) / h as f64).round() as u32).max(1);
        h = MAX_DIMENSION;
    }
    (w, h)
}

fn premultiply_alpha_in_place(image: &mut DynamicImage) {
    if let DynamicImage::ImageRgba8(buf) = image {
        for px in buf.pixels_mut() {
            let a = u16::from(px[3]);
            if a == 0 {
                px[0] = 0;
                px[1] = 0;
                px[2] = 0;
            } else if a < 255 {
                px[0] = ((u16::from(px[0]) * a + 127) / 255) as u8;
                px[1] = ((u16::from(px[1]) * a + 127) / 255) as u8;
                px[2] = ((u16::from(px[2]) * a + 127) / 255) as u8;
            }
        }
    }
}

fn unpremultiply_alpha_in_place(image: &mut DynamicImage) {
    if let DynamicImage::ImageRgba8(buf) = image {
        for px in buf.pixels_mut() {
            let a = u16::from(px[3]);
            if a == 0 {
                px[0] = 0;
                px[1] = 0;
                px[2] = 0;
            } else if a < 255 {
                let half = a / 2;
                px[0] = ((u16::from(px[0]) * 255 + half) / a).min(255) as u8;
                px[1] = ((u16::from(px[1]) * 255 + half) / a).min(255) as u8;
                px[2] = ((u16::from(px[2]) * 255 + half) / a).min(255) as u8;
            }
        }
    }
}

fn encode_fit_loop(
    mut image: DynamicImage,
    cancel: Option<&CancellationToken>,
) -> Result<EncodedCandidate, ImageError> {
    let transparent = has_transparency(&image);
    if transparent {
        premultiply_alpha_in_place(&mut image);
    }
    let (orig_w, orig_h) = (image.width(), image.height());
    let (mut w, mut h) = fit_dimensions(orig_w, orig_h);
    if (w, h) != (orig_w, orig_h) {
        check_cancel(cancel)?;
        image = image.resize_exact(w, h, FilterType::Lanczos3);
        check_cancel(cancel)?;
    }
    let (base_w, base_h) = (image.width(), image.height());
    loop {
        check_cancel(cancel)?;
        let candidate = if (w, h) == (base_w, base_h) {
            if transparent {
                let mut unpre = image.clone();
                unpremultiply_alpha_in_place(&mut unpre);
                Cow::Owned(unpre)
            } else {
                Cow::Borrowed(&image)
            }
        } else {
            let mut resized = image.resize_exact(w, h, FilterType::Lanczos3);
            check_cancel(cancel)?;
            if transparent {
                unpremultiply_alpha_in_place(&mut resized);
            }
            Cow::Owned(resized)
        };
        let allow_jpeg = !transparent || (w == 1 && h == 1);
        if let Some((bytes, mime_type)) =
            encode_under_limit(candidate.as_ref(), allow_jpeg, cancel)?
        {
            check_cancel(cancel)?;
            return Ok(EncodedCandidate {
                bytes,
                mime_type,
                dimensions: (w, h),
            });
        }
        if w == 1 && h == 1 {
            return Err(ImageError::ResizeFailed);
        }
        w = ((w as f64 * 0.75).floor() as u32).max(1);
        h = ((h as f64 * 0.75).floor() as u32).max(1);
    }
}

fn encode_under_limit(
    image: &DynamicImage,
    allow_jpeg: bool,
    cancel: Option<&CancellationToken>,
) -> Result<Option<(Vec<u8>, &'static str)>, ImageError> {
    check_cancel(cancel)?;
    if let Some(bytes) = encode_png(image) {
        check_cancel(cancel)?;
        if base64_encoded_len(bytes.len()) < MAX_BASE64_BYTES {
            return Ok(Some((bytes, "image/png")));
        }
    }
    if !allow_jpeg {
        return Ok(None);
    }
    let rgb = match image {
        DynamicImage::ImageRgb8(buf) => Cow::Borrowed(buf),
        DynamicImage::ImageRgba8(buf) => Cow::Owned(composite_over_white(buf)),
        other => Cow::Owned(composite_over_white(&other.to_rgba8())),
    };
    for quality in JPEG_QUALITIES {
        check_cancel(cancel)?;
        let mut bytes = Vec::new();
        let encoded = JpegEncoder::new_with_quality(&mut bytes, quality)
            .encode_image(rgb.as_ref())
            .is_ok();
        check_cancel(cancel)?;
        if encoded && base64_encoded_len(bytes.len()) < MAX_BASE64_BYTES {
            return Ok(Some((bytes, "image/jpeg")));
        }
    }
    Ok(None)
}

fn encode_png(image: &DynamicImage) -> Option<Vec<u8>> {
    let mut bytes = Cursor::new(Vec::new());
    image.write_to(&mut bytes, ImageFormat::Png).ok()?;
    Some(bytes.into_inner())
}

fn is_cancelled(cancel: Option<&CancellationToken>) -> bool {
    cancel.is_some_and(CancellationToken::is_cancelled)
}

fn check_cancel(cancel: Option<&CancellationToken>) -> Result<(), ImageError> {
    if is_cancelled(cancel) {
        Err(ImageError::Cancelled)
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;

    use image::{ImageBuffer, Rgb, RgbImage};

    use super::*;

    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = 0xffff_ffffu32;
        for &b in bytes {
            crc ^= u32::from(b);
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    (crc >> 1) ^ 0xedb8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }

    fn png_chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(12 + data.len());
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        let mut crc_input = Vec::with_capacity(4 + data.len());
        crc_input.extend_from_slice(kind);
        crc_input.extend_from_slice(data);
        out.extend_from_slice(&crc32(&crc_input).to_be_bytes());
        out
    }

    fn header_only_png(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        let mut ihdr = Vec::with_capacity(13);
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
        bytes.extend_from_slice(&png_chunk(b"IHDR", &ihdr));
        bytes.extend_from_slice(&png_chunk(b"IDAT", &[0x78, 0x01]));
        bytes
    }

    fn jpeg_with_exif_orientation(img: &RgbImage, orientation: u16) -> Vec<u8> {
        let mut raw = Vec::new();
        JpegEncoder::new_with_quality(&mut raw, 95)
            .encode_image(img)
            .unwrap();
        let mut exif = Vec::new();
        exif.extend_from_slice(b"Exif\0\0");
        exif.extend_from_slice(b"MM");
        exif.extend_from_slice(&42u16.to_be_bytes());
        exif.extend_from_slice(&8u32.to_be_bytes());
        exif.extend_from_slice(&1u16.to_be_bytes());
        exif.extend_from_slice(&0x0112u16.to_be_bytes());
        exif.extend_from_slice(&3u16.to_be_bytes());
        exif.extend_from_slice(&1u32.to_be_bytes());
        exif.extend_from_slice(&orientation.to_be_bytes());
        exif.extend_from_slice(&0u16.to_be_bytes());
        exif.extend_from_slice(&0u32.to_be_bytes());

        let mut out = Vec::with_capacity(raw.len() + exif.len() + 4);
        out.extend_from_slice(&raw[..2]);
        out.extend_from_slice(&[0xff, 0xe1]);
        out.extend_from_slice(&((exif.len() + 2) as u16).to_be_bytes());
        out.extend_from_slice(&exif);
        out.extend_from_slice(&raw[2..]);
        out
    }

    #[test]
    fn sniff_mime_rejects_apng_and_jpegls_while_accepting_supported_formats() {
        let valid_png = header_only_png(16, 16);
        assert_eq!(sniff_mime(&valid_png), Some("image/png"));

        let mut apng = b"\x89PNG\r\n\x1a\n".to_vec();
        let mut ihdr = Vec::with_capacity(13);
        ihdr.extend_from_slice(&1u32.to_be_bytes());
        ihdr.extend_from_slice(&1u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        apng.extend_from_slice(&png_chunk(b"IHDR", &ihdr));
        apng.extend_from_slice(&png_chunk(b"acTL", &[0, 0, 0, 2, 0, 0, 0, 0]));
        assert_eq!(sniff_mime(&apng), None);

        assert_eq!(sniff_mime(&[0xff, 0xd8, 0xff, 0xe0]), Some("image/jpeg"));
        assert_eq!(sniff_mime(&[0xff, 0xd8, 0xff, 0xf7]), None);
        assert_eq!(sniff_mime(b"GIF89a"), Some("image/gif"));
        assert_eq!(sniff_mime(b"RIFF1234WEBP"), Some("image/webp"));
    }

    #[test]
    fn inspect_dimensions_reads_header_without_decoding_pixels() {
        let bomb = header_only_png(20_000, 20_000);
        assert_eq!(inspect_dimensions(&bomb), Some((20_000, 20_000)));
    }

    #[test]
    fn decode_gate_rejects_pixel_bomb_immediately_before_pixel_decode() {
        let bomb = header_only_png(20_000, 20_000);
        let err = process_image_bytes(bomb, None, ProcessOptions::default()).unwrap_err();
        assert!(
            matches!(
                err,
                ImageError::TooLargeToDecode {
                    width: 20_000,
                    height: 20_000,
                    ..
                }
            ),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn decode_gate_queues_concurrent_callers_within_budget_and_supports_cancel() {
        let gate = Arc::new(ImageDecodeGate::new(1_000, 800));
        assert!(matches!(
            gate.acquire(15, 15, None),
            Err(ImageError::TooLargeToDecode { .. })
        ));

        let p1 = gate.acquire(10, 10, None).unwrap();
        let p2 = gate.acquire(10, 10, None).unwrap();
        assert_eq!(gate.active_bytes(), 800);

        let acquired = Arc::new(AtomicBool::new(false));
        let gate_bg = Arc::clone(&gate);
        let acquired_bg = Arc::clone(&acquired);
        let handle = thread::spawn(move || {
            let permit = gate_bg.acquire(10, 10, None).unwrap();
            acquired_bg.store(true, Ordering::SeqCst);
            drop(permit);
        });

        thread::sleep(Duration::from_millis(40));
        assert!(!acquired.load(Ordering::SeqCst));

        drop(p1);
        handle.join().unwrap();
        assert!(acquired.load(Ordering::SeqCst));
        assert_eq!(gate.active_bytes(), 400);

        let p3 = gate.acquire(10, 10, None).unwrap();
        assert_eq!(gate.active_bytes(), 800);
        let cancel = CancellationToken::new();
        let cancel_bg = cancel.clone();
        let gate_cancel = Arc::clone(&gate);
        let cancel_handle =
            thread::spawn(move || gate_cancel.acquire(10, 10, Some(&cancel_bg)).is_err());
        thread::sleep(Duration::from_millis(40));
        cancel.cancel();
        assert!(cancel_handle.join().unwrap());
        drop(p2);
        drop(p3);
        assert_eq!(gate.active_bytes(), 0);
    }

    #[test]
    fn exif_orientation_rotates_even_small_jpeg_and_moves_corner_marker() {
        let mut img: RgbImage = ImageBuffer::from_pixel(80, 40, Rgb([0, 0, 255]));
        for y in 0..10 {
            for x in 0..10 {
                img.put_pixel(x, y, Rgb([255, 0, 0]));
            }
        }
        let jpeg = jpeg_with_exif_orientation(&img, 6);
        let processed = process_image_bytes(jpeg, None, ProcessOptions::default()).unwrap();
        assert!(processed.orientation_applied);
        assert_eq!(processed.output_dimensions, Some((40, 80)));

        let decoded = image::load_from_memory(&processed.bytes).unwrap().to_rgb8();
        assert_eq!(decoded.dimensions(), (40, 80));
        let top_right = decoded.get_pixel(35, 5);
        assert!(
            top_right[0] > 200 && top_right[2] < 60,
            "top_right={top_right:?}"
        );
        let top_left = decoded.get_pixel(5, 5);
        assert!(
            top_left[2] > 200 && top_left[0] < 60,
            "top_left={top_left:?}"
        );
    }

    #[test]
    fn oversized_noisy_exif_jpeg_is_rotated_resized_and_compressed_under_limit() {
        let (w, h) = (2400u32, 1600u32);
        let mut img: RgbImage = ImageBuffer::new(w, h);
        let mut seed = 0x1234_5678_9abc_def0u64;
        for y in 0..h {
            for x in 0..w {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                let r = (seed >> 56) as u8;
                let g = (seed >> 48) as u8;
                let b = (seed >> 40) as u8;
                img.put_pixel(x, y, Rgb([r, g, b]));
            }
        }
        for y in 0..120 {
            for x in 0..120 {
                img.put_pixel(x, y, Rgb([255, 0, 0]));
            }
        }
        let jpeg = jpeg_with_exif_orientation(&img, 6);
        let processed = process_image_bytes(jpeg, None, ProcessOptions::default()).unwrap();
        assert!(processed.orientation_applied);
        assert!(processed.reencoded_for_limit);
        let (out_w, out_h) = processed.output_dimensions.unwrap();
        assert!(out_w <= MAX_DIMENSION && out_h <= MAX_DIMENSION);
        assert!(
            out_h > out_w,
            "expected portrait after 90 CW rotation, got {out_w}x{out_h}"
        );
        assert!(base64_encoded_len(processed.bytes.len()) < MAX_BASE64_BYTES);

        let decoded = image::load_from_memory(&processed.bytes).unwrap().to_rgb8();
        assert_eq!(decoded.dimensions(), (out_w, out_h));
        let marker = decoded.get_pixel(out_w - 30, 30);
        assert!(
            marker[0] > 200 && marker[1] < 50 && marker[2] < 50,
            "marker={marker:?}"
        );
    }

    #[test]
    fn oversized_bmp_resizes_when_auto_resize_enabled_and_preserves_dimensions_when_disabled() {
        let img: RgbImage = ImageBuffer::from_pixel(2200, 40, Rgb([10, 120, 220]));
        let mut bmp = Cursor::new(Vec::new());
        DynamicImage::ImageRgb8(img)
            .write_to(&mut bmp, ImageFormat::Bmp)
            .unwrap();
        let bmp_bytes = bmp.into_inner();

        let resized =
            process_image_bytes(bmp_bytes.clone(), None, ProcessOptions::default()).unwrap();
        assert_eq!(resized.converted_from, Some("image/bmp"));
        assert!(resized.reencoded_for_limit);
        let (out_w, out_h) = resized.output_dimensions.unwrap();
        assert!(out_w <= MAX_DIMENSION && out_h <= MAX_DIMENSION);

        let no_resize = ProcessOptions {
            auto_resize: false,
            ..ProcessOptions::default()
        };
        let converted = process_image_bytes(bmp_bytes, None, no_resize).unwrap();
        assert_eq!(converted.mime_type, "image/png");
        assert_eq!(converted.converted_from, Some("image/bmp"));
        assert!(!converted.reencoded_for_limit);
        assert_eq!(converted.output_dimensions, Some((2200, 40)));
    }

    fn zlib_zeros(total_len: usize) -> Vec<u8> {
        struct BitWriter {
            bits: Vec<u8>,
            cur: u8,
            nbits: u8,
        }
        impl BitWriter {
            fn push_bit(&mut self, bit: u32) {
                self.cur |= ((bit & 1) as u8) << self.nbits;
                self.nbits += 1;
                if self.nbits == 8 {
                    self.bits.push(self.cur);
                    self.cur = 0;
                    self.nbits = 0;
                }
            }
            fn push_lsb(&mut self, val: u32, count: u8) {
                for i in 0..count {
                    self.push_bit(val >> i);
                }
            }
            fn push_huff(&mut self, code: u32, count: u8) {
                for i in (0..count).rev() {
                    self.push_bit(code >> i);
                }
            }
        }
        let mut w = BitWriter {
            bits: Vec::new(),
            cur: 0,
            nbits: 0,
        };
        w.push_lsb(1, 1); // BFINAL = 1
        w.push_lsb(1, 2); // BTYPE = 01 (fixed Huffman)
        if total_len > 0 {
            w.push_huff(0b0011_0000, 8); // literal 0x00
            let mut rem = total_len - 1;
            while rem >= 258 {
                w.push_huff(0b1100_0101, 8); // length 258 (sym 285)
                w.push_huff(0b00000, 5); // distance 1 (sym 0)
                rem -= 258;
            }
            for _ in 0..rem {
                w.push_huff(0b0011_0000, 8); // literal 0x00
            }
        }
        w.push_huff(0, 7); // EOB (sym 256)
        if w.nbits > 0 {
            w.bits.push(w.cur);
        }
        let s1 = 1u32;
        let s2 = (total_len % 65521) as u32;
        let adler = (s2 << 16) | s1;
        let mut out = Vec::with_capacity(2 + w.bits.len() + 4);
        out.extend_from_slice(&[0x78, 0x01]);
        out.extend_from_slice(&w.bits);
        out.extend_from_slice(&adler.to_be_bytes());
        out
    }

    fn png_with_iccp_zeros(width: u32, height: u32, uncompressed_len: usize) -> Vec<u8> {
        let img = RgbImage::from_pixel(width, height, Rgb([20, 40, 60]));
        let mut raw = Cursor::new(Vec::new());
        DynamicImage::ImageRgb8(img)
            .write_to(&mut raw, ImageFormat::Png)
            .unwrap();
        let raw = raw.into_inner();
        let mut iccp = Vec::new();
        iccp.extend_from_slice(b"bomb\0");
        iccp.push(0); // zlib compression method
        iccp.extend_from_slice(&zlib_zeros(uncompressed_len));
        let iccp_chunk = png_chunk(b"iCCP", &iccp);
        // Insert right after signature (8) + IHDR chunk (25) = 33 bytes.
        let mut out = Vec::with_capacity(raw.len() + iccp_chunk.len());
        out.extend_from_slice(&raw[..33]);
        out.extend_from_slice(&iccp_chunk);
        out.extend_from_slice(&raw[33..]);
        out
    }

    #[test]
    fn png_iccp_zlib_bomb_and_oversized_metadata_are_bounded_before_permit() {
        // 16 KiB valid iCCP profile is decompressed under header_inspect_limits.
        let small_iccp = png_with_iccp_zeros(16, 16, 16 * 1024);
        let mut small_reader = ImageReader::new(Cursor::new(&small_iccp))
            .with_guessed_format()
            .unwrap();
        small_reader.limits(header_inspect_limits());
        let mut small_dec = small_reader.into_decoder().unwrap();
        assert_eq!(small_dec.icc_profile().unwrap().unwrap().len(), 16 * 1024);

        // 6 MiB zlib-compressed iCCP bomb is aborted by bounded inflate under header_inspect_limits
        // (profile is dropped instead of decompressing 6 MiB), while inspect_dimensions reads IHDR only.
        let bomb_iccp = png_with_iccp_zeros(16, 16, 6 * 1024 * 1024);
        assert_eq!(inspect_dimensions(&bomb_iccp), Some((16, 16)));
        let mut bomb_reader = ImageReader::new(Cursor::new(&bomb_iccp))
            .with_guessed_format()
            .unwrap();
        bomb_reader.limits(header_inspect_limits());
        let mut bomb_dec = bomb_reader.into_decoder().unwrap();
        assert!(
            bomb_dec.icc_profile().unwrap().is_none(),
            "6 MiB iCCP bomb must be stopped by HEADER_INSPECT_MAX_ALLOC_BYTES"
        );

        // Oversized raw eXIf chunk (> HEADER_INSPECT_MAX_ALLOC_BYTES) is rejected before acquiring gate permit.
        let base_png = header_only_png(16, 16);
        let big_exif = png_chunk(
            b"eXIf",
            &vec![0u8; HEADER_INSPECT_MAX_ALLOC_BYTES as usize + 64],
        );
        let mut oversized_exif_png = Vec::with_capacity(base_png.len() + big_exif.len());
        oversized_exif_png.extend_from_slice(&base_png[..33]);
        oversized_exif_png.extend_from_slice(&big_exif);
        oversized_exif_png.extend_from_slice(&base_png[33..]);

        let gate = ImageDecodeGate::new(
            DEFAULT_MAX_TOTAL_DECODE_BYTES,
            DEFAULT_MAX_SINGLE_DECODE_BYTES,
        );
        let err = process_image_bytes(
            oversized_exif_png,
            None,
            ProcessOptions {
                gate: &gate,
                ..ProcessOptions::default()
            },
        )
        .unwrap_err();
        assert!(
            matches!(err, ImageError::InvalidImage(_)),
            "expected header alloc rejection for oversized eXIf chunk, got {err:?}"
        );
        assert_eq!(gate.active_bytes(), 0);
    }

    #[test]
    fn decode_gate_accounts_for_rgba16_native_format_rotation_and_timeout() {
        // 8192x8192 RGBA16 PNG header (bit_depth=16, color_type=6): native alone is 512 MiB > 256 MiB.
        let mut rgba16_bomb = b"\x89PNG\r\n\x1a\n".to_vec();
        let mut ihdr = Vec::with_capacity(13);
        ihdr.extend_from_slice(&8192u32.to_be_bytes());
        ihdr.extend_from_slice(&8192u32.to_be_bytes());
        ihdr.extend_from_slice(&[16, 6, 0, 0, 0]);
        rgba16_bomb.extend_from_slice(&png_chunk(b"IHDR", &ihdr));
        rgba16_bomb.extend_from_slice(&png_chunk(b"IDAT", &[0x78, 0x01]));

        let err = process_image_bytes(rgba16_bomb, None, ProcessOptions::default()).unwrap_err();
        assert!(
            matches!(
                err,
                ImageError::TooLargeToDecode {
                    width: 8192,
                    height: 8192,
                    estimated_bytes,
                    limit_bytes,
                } if estimated_bytes >= 768 * 1024 * 1024 && limit_bytes == DEFAULT_MAX_SINGLE_DECODE_BYTES
            ),
            "expected RGBA16 peak budget rejection, got {err:?}"
        );

        let no_rot = estimated_peak_decode_bytes(
            4000,
            4000,
            ColorType::Rgba8,
            Orientation::NoTransforms,
            false,
        );
        let rot90 =
            estimated_peak_decode_bytes(4000, 4000, ColorType::Rgba8, Orientation::Rotate90, false);
        assert_eq!(rot90, no_rot * 2);

        let gate = ImageDecodeGate::new(1000, 800);
        let _held = gate.acquire(10, 10, None).unwrap();
        let _held2 = gate.acquire(10, 10, None).unwrap();
        let start = Instant::now();
        let timed_out = gate.acquire_bytes(10, 10, 400, None, Some(Duration::from_millis(40)));
        assert_eq!(timed_out.err(), Some(ImageError::Cancelled));
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn jpeg_header_probe_is_zero_copy_and_lanczos_peak_rejects_6000x6000_rgb8() {
        let peak_6000 = estimated_peak_decode_bytes(
            6000,
            6000,
            ColorType::Rgb8,
            Orientation::NoTransforms,
            true,
        );
        assert!(
            peak_6000 > DEFAULT_MAX_SINGLE_DECODE_BYTES,
            "6000x6000 RGB8 Lanczos peak ({peak_6000}) must exceed 256 MiB single-image budget"
        );

        // Build a JPEG with APP1 EXIF orientation=6, SOF0 6000x6000 RGB8, SOS, and 4 MiB trailing dummy bytes.
        let mut jpeg = vec![0xFF, 0xD8];
        let mut exif = Vec::new();
        exif.extend_from_slice(b"Exif\0\0");
        exif.extend_from_slice(b"MM\0\x2a\0\0\0\x08");
        exif.extend_from_slice(&1u16.to_be_bytes());
        exif.extend_from_slice(&0x0112u16.to_be_bytes());
        exif.extend_from_slice(&3u16.to_be_bytes());
        exif.extend_from_slice(&1u32.to_be_bytes());
        exif.extend_from_slice(&6u16.to_be_bytes());
        exif.extend_from_slice(&0u16.to_be_bytes());
        exif.extend_from_slice(&0u32.to_be_bytes());
        jpeg.extend_from_slice(&[0xFF, 0xE1]);
        jpeg.extend_from_slice(&((exif.len() + 2) as u16).to_be_bytes());
        jpeg.extend_from_slice(&exif);

        jpeg.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x11, 0x08]);
        jpeg.extend_from_slice(&6000u16.to_be_bytes());
        jpeg.extend_from_slice(&6000u16.to_be_bytes());
        jpeg.extend_from_slice(&[0x03, 0x01, 0x11, 0x00, 0x02, 0x11, 0x00, 0x03, 0x11, 0x00]);
        jpeg.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x08, 0x01, 0x01, 0x00, 0x00, 0x3F, 0x00]);
        jpeg.resize(jpeg.len() + 4 * 1024 * 1024, 0x00);

        let parsed = parse_jpeg_header(&jpeg).unwrap();
        assert_eq!((parsed.width, parsed.height), (6000, 6000));
        assert_eq!(parsed.color_type, ColorType::Rgb8);
        assert_eq!(parsed.orientation, Orientation::Rotate90);
        assert_eq!(inspect_dimensions(&jpeg), Some((6000, 6000)));

        let gate = ImageDecodeGate::new(
            DEFAULT_MAX_TOTAL_DECODE_BYTES,
            DEFAULT_MAX_SINGLE_DECODE_BYTES,
        );
        let err = process_image_bytes(
            jpeg,
            None,
            ProcessOptions {
                gate: &gate,
                ..ProcessOptions::default()
            },
        )
        .unwrap_err();
        assert!(
            matches!(
                err,
                ImageError::TooLargeToDecode {
                    width: 6000,
                    height: 6000,
                    estimated_bytes,
                    limit_bytes,
                } if estimated_bytes > DEFAULT_MAX_SINGLE_DECODE_BYTES
                    && limit_bytes == DEFAULT_MAX_SINGLE_DECODE_BYTES
            ),
            "expected 6000x6000 RGB8 Lanczos peak rejection, got {err:?}"
        );
        assert_eq!(gate.active_bytes(), 0);

        // Truncated JPEG ending after SOF0 without SOS must fail instead of passing through.
        let mut truncated_jpeg = vec![0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x11, 0x08];
        truncated_jpeg.extend_from_slice(&100u16.to_be_bytes());
        truncated_jpeg.extend_from_slice(&100u16.to_be_bytes());
        truncated_jpeg
            .extend_from_slice(&[0x03, 0x01, 0x11, 0x00, 0x02, 0x11, 0x00, 0x03, 0x11, 0x00]);
        assert!(matches!(
            process_image_bytes(truncated_jpeg, None, ProcessOptions::default()),
            Err(ImageError::InvalidImage(_))
        ));

        // 2000x16000 3-component progressive JPEG (SOF2) exceeds 256 MiB once i16 coefficient planes are counted.
        let mut prog_jpeg = vec![0xFF, 0xD8, 0xFF, 0xC2, 0x00, 0x11, 0x08];
        prog_jpeg.extend_from_slice(&16_000u16.to_be_bytes());
        prog_jpeg.extend_from_slice(&2_000u16.to_be_bytes());
        prog_jpeg.extend_from_slice(&[0x03, 0x01, 0x11, 0x00, 0x02, 0x11, 0x00, 0x03, 0x11, 0x00]);
        prog_jpeg.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x08, 0x01, 0x01, 0x00, 0x00, 0x3F, 0x00]);
        let prog_err = process_image_bytes(
            prog_jpeg,
            None,
            ProcessOptions {
                gate: &gate,
                ..ProcessOptions::default()
            },
        )
        .unwrap_err();
        assert!(
            matches!(
                prog_err,
                ImageError::TooLargeToDecode {
                    width: 2_000,
                    height: 16_000,
                    estimated_bytes,
                    limit_bytes,
                } if estimated_bytes > DEFAULT_MAX_SINGLE_DECODE_BYTES
                    && limit_bytes == DEFAULT_MAX_SINGLE_DECODE_BYTES
            ),
            "expected progressive JPEG coefficient-plane rejection, got {prog_err:?}"
        );
        assert_eq!(gate.active_bytes(), 0);

        // GIF header inspection reads the 10-byte logical screen descriptor zero-copy without
        // constructing GifDecoder or allocating oversized pre-frame metadata blocks.
        let mut gif_bomb = Vec::new();
        gif_bomb.extend_from_slice(b"GIF89a");
        gif_bomb.extend_from_slice(&20_000u16.to_le_bytes());
        gif_bomb.extend_from_slice(&20_000u16.to_le_bytes());
        gif_bomb.extend_from_slice(&[0x00, 0x00, 0x00]);
        gif_bomb.extend_from_slice(&[0x21, 0xFF, 0x0B]);
        gif_bomb.extend_from_slice(b"XMP DataXMP");
        for _ in 0..(6 * 1024 * 1024 / 255) {
            gif_bomb.push(255);
            gif_bomb.extend(std::iter::repeat_n(b'A', 255));
        }
        gif_bomb.push(0x00);
        gif_bomb.push(0x3B);

        assert_eq!(inspect_dimensions(&gif_bomb), Some((20_000, 20_000)));
        let gif_err = process_image_bytes(
            gif_bomb,
            None,
            ProcessOptions {
                gate: &gate,
                ..ProcessOptions::default()
            },
        )
        .unwrap_err();
        assert!(
            matches!(
                gif_err,
                ImageError::TooLargeToDecode {
                    width: 20_000,
                    height: 20_000,
                    ..
                }
            ),
            "expected zero-copy GIF header rejection before permit, got {gif_err:?}"
        );
        assert_eq!(gate.active_bytes(), 0);
    }

    #[test]
    fn transparent_image_preserves_alpha_and_white_composite_never_exposes_hidden_rgb() {
        let mut rgba = RgbaImage::new(3, 1);
        rgba.put_pixel(0, 0, image::Rgba([255, 0, 0, 0]));
        rgba.put_pixel(1, 0, image::Rgba([255, 0, 0, 128]));
        rgba.put_pixel(2, 0, image::Rgba([10, 20, 30, 255]));
        let comp = composite_over_white(&rgba);
        assert_eq!(*comp.get_pixel(0, 0), Rgb([255, 255, 255]));
        assert_eq!(*comp.get_pixel(1, 0), Rgb([255, 127, 127]));
        assert_eq!(*comp.get_pixel(2, 0), Rgb([10, 20, 30]));

        // Large noisy RGBA image whose PNG exceeds MAX_BASE64_BYTES at 2000x2000,
        // with a transparent corner hiding bright red RGB [255, 0, 0, 0].
        let (w, h) = (1800u32, 1800u32);
        let mut noisy = RgbaImage::new(w, h);
        let mut seed = 0x55aa_1234_9876_fedcu64;
        for y in 0..h {
            for x in 0..w {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                noisy.put_pixel(
                    x,
                    y,
                    image::Rgba([
                        (seed >> 56) as u8,
                        (seed >> 48) as u8,
                        (seed >> 40) as u8,
                        255,
                    ]),
                );
            }
        }
        for y in 0..180 {
            for x in 0..180 {
                noisy.put_pixel(x, y, image::Rgba([255, 0, 0, 0]));
            }
        }
        let mut png = Cursor::new(Vec::new());
        DynamicImage::ImageRgba8(noisy)
            .write_to(&mut png, ImageFormat::Png)
            .unwrap();
        let png_bytes = png.into_inner();
        assert!(base64_encoded_len(png_bytes.len()) >= MAX_BASE64_BYTES);

        let processed = process_image_bytes(png_bytes, None, ProcessOptions::default()).unwrap();
        assert_eq!(processed.mime_type, "image/png");
        assert!(base64_encoded_len(processed.bytes.len()) < MAX_BASE64_BYTES);
        let decoded = image::load_from_memory(&processed.bytes)
            .unwrap()
            .into_rgba8();
        let corner = decoded.get_pixel(10, 10);
        assert_eq!(
            corner[3], 0,
            "transparent corner must keep alpha=0: {corner:?}"
        );

        // Premultiplied Lanczos resize must never bleed hidden red [255, 0, 0, 0] into adjacent solid blue edges.
        let mut edge = RgbaImage::new(2200, 64);
        for y in 0..64 {
            for x in 0..2200 {
                let px = if x < 1100 {
                    image::Rgba([255, 0, 0, 0])
                } else {
                    image::Rgba([0, 0, 255, 255])
                };
                edge.put_pixel(x, y, px);
            }
        }
        let mut edge_png = Cursor::new(Vec::new());
        DynamicImage::ImageRgba8(edge)
            .write_to(&mut edge_png, ImageFormat::Png)
            .unwrap();
        let resized =
            process_image_bytes(edge_png.into_inner(), None, ProcessOptions::default()).unwrap();
        assert_eq!(resized.mime_type, "image/png");
        let resized_rgba = image::load_from_memory(&resized.bytes)
            .unwrap()
            .into_rgba8();
        let mut saw_semitransparent = false;
        for px in resized_rgba.pixels() {
            if px[3] > 0 && px[3] < 255 {
                saw_semitransparent = true;
            }
            assert_eq!(
                px[0], 0,
                "hidden transparent red leaked into resized pixel: {px:?}"
            );
        }
        assert!(
            saw_semitransparent,
            "expected at least one semi-transparent boundary pixel after Lanczos resize"
        );
    }

    #[test]
    fn exif_orientations_one_through_eight_match_corner_markers_and_are_idempotent() {
        let red = Rgb([255, 0, 0]);
        let green = Rgb([0, 255, 0]);
        let blue = Rgb([0, 0, 255]);
        let yellow = Rgb([255, 255, 0]);
        let gray = Rgb([128, 128, 128]);
        let (w, h) = (60u32, 30u32);
        let mut base = ImageBuffer::from_pixel(w, h, gray);
        let paint = |img: &mut RgbImage, x0: u32, y0: u32, color: Rgb<u8>| {
            for y in y0..y0 + 10 {
                for x in x0..x0 + 10 {
                    img.put_pixel(x, y, color);
                }
            }
        };
        paint(&mut base, 0, 0, red);
        paint(&mut base, w - 10, 0, green);
        paint(&mut base, 0, h - 10, blue);
        paint(&mut base, w - 10, h - 10, yellow);

        let close_to = |actual: &Rgb<u8>, expected: Rgb<u8>| {
            actual[0].abs_diff(expected[0]) < 45
                && actual[1].abs_diff(expected[1]) < 45
                && actual[2].abs_diff(expected[2]) < 45
        };

        // (orientation, expected_dims, (TL, TR, BL, BR))
        let cases = [
            (1u16, (w, h), [red, green, blue, yellow]),
            (2, (w, h), [green, red, yellow, blue]),
            (3, (w, h), [yellow, blue, green, red]),
            (4, (w, h), [blue, yellow, red, green]),
            (5, (h, w), [red, blue, green, yellow]),
            (6, (h, w), [blue, red, yellow, green]),
            (7, (h, w), [yellow, green, blue, red]),
            (8, (h, w), [green, yellow, red, blue]),
        ];
        for (orientation, (ew, eh), [tl, tr, bl, br]) in cases {
            let jpeg = jpeg_with_exif_orientation(&base, orientation);
            let processed = process_image_bytes(jpeg, None, ProcessOptions::default()).unwrap();
            assert_eq!(
                processed.orientation_applied,
                orientation != 1,
                "orientation={orientation}"
            );
            assert_eq!(
                processed.output_dimensions,
                Some((ew, eh)),
                "orientation={orientation}"
            );
            let decoded = image::load_from_memory(&processed.bytes).unwrap().to_rgb8();
            assert_eq!(decoded.dimensions(), (ew, eh));
            assert!(
                close_to(decoded.get_pixel(3, 3), tl),
                "o={orientation} TL={:?}",
                decoded.get_pixel(3, 3)
            );
            assert!(
                close_to(decoded.get_pixel(ew - 4, 3), tr),
                "o={orientation} TR={:?}",
                decoded.get_pixel(ew - 4, 3)
            );
            assert!(
                close_to(decoded.get_pixel(3, eh - 4), bl),
                "o={orientation} BL={:?}",
                decoded.get_pixel(3, eh - 4)
            );
            assert!(
                close_to(decoded.get_pixel(ew - 4, eh - 4), br),
                "o={orientation} BR={:?}",
                decoded.get_pixel(ew - 4, eh - 4)
            );

            // Second normalization must be idempotent.
            let second =
                process_image_bytes(processed.bytes, None, ProcessOptions::default()).unwrap();
            assert!(!second.orientation_applied, "orientation={orientation}");
            assert_eq!(second.output_dimensions, Some((ew, eh)));
        }
    }

    #[test]
    fn cancellation_aborts_during_encoding_and_releases_gate_permit() {
        use std::sync::Arc;

        let cancel = CancellationToken::new();
        let gate = Arc::new(ImageDecodeGate::new(
            DEFAULT_MAX_TOTAL_DECODE_BYTES,
            DEFAULT_MAX_SINGLE_DECODE_BYTES,
        ));
        let (w, h) = (2200u32, 1200u32);
        let mut img: RgbImage = ImageBuffer::new(w, h);
        let mut seed = 0x1234_5678_9abc_def0u64;
        for px in img.pixels_mut() {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            *px = Rgb([(seed >> 56) as u8, (seed >> 48) as u8, (seed >> 40) as u8]);
        }
        let mut bmp = Cursor::new(Vec::new());
        DynamicImage::ImageRgb8(img)
            .write_to(&mut bmp, ImageFormat::Bmp)
            .unwrap();
        let bytes = bmp.into_inner();
        let worker_cancel = cancel.clone();
        let worker_gate = gate.clone();
        let handle = std::thread::spawn(move || {
            process_image_bytes(
                bytes,
                Some(&worker_cancel),
                ProcessOptions {
                    gate: &worker_gate,
                    ..ProcessOptions::default()
                },
            )
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        while gate.active_bytes() == 0 && Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert!(
            gate.active_bytes() > 0,
            "worker must acquire decode gate permit before cancellation"
        );
        cancel.cancel();

        let err = handle.join().unwrap().unwrap_err();
        assert_eq!(err, ImageError::Cancelled);
        assert_eq!(gate.active_bytes(), 0);

        // Encoding stage itself must honor cancellation after decode has already completed.
        let encode_cancel = CancellationToken::new();
        encode_cancel.cancel();
        let small = DynamicImage::ImageRgb8(ImageBuffer::from_pixel(32, 32, Rgb([10, 20, 30])));
        assert!(matches!(
            encode_fit_loop(small.clone(), Some(&encode_cancel)),
            Err(ImageError::Cancelled)
        ));
        assert_eq!(
            encode_under_limit(&small, true, Some(&encode_cancel)).unwrap_err(),
            ImageError::Cancelled
        );
    }
}
