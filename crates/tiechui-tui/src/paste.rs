//! Pasted text normalization and local image paths.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use tiechui_tools::image::{
    DEFAULT_MAX_SOURCE_BYTES, ImageDecodeGate, ProcessOptions, ProcessedImage, default_decode_gate,
    process_image_bytes, sniff_mime,
};
use tokio::io::AsyncReadExt;
use tokio_util::sync::CancellationToken;

const RAW_IMAGE_LIMIT: u64 = DEFAULT_MAX_SOURCE_BYTES as u64;
const MAGIC_SNIFF_BYTES: usize = 64;
const SYNC_PASTE_GATE_TIMEOUT: Duration = Duration::from_millis(250);
const MACOS_IMAGE_PREFIX: &[u8] = b"IMAGE\n";
const MACOS_TEXT_PREFIX: &[u8] = b"TEXT\n";

/// Windows separates path components with the backslash that Unix shells escape with.
const PATH_ESCAPE: Option<char> = if cfg!(windows) { None } else { Some('\\') };

static MACOS_CLIPBOARD_LOCK: LazyLock<tokio::sync::Mutex<()>> =
    LazyLock::new(|| tokio::sync::Mutex::new(()));

const MACOS_CLIPBOARD_SCRIPT: &str = r#"ObjC.import("AppKit");
ObjC.import("Foundation");
ObjC.import("ImageIO");
(function() {
  var pb = $.NSPasteboard.generalPasteboard;
  var out = $.NSFileHandle.fileHandleWithStandardOutput;
  var sanitizeSurrogates = function(s) {
    if (!/[\uD800-\uDFFF]/.test(s)) return s;
    var clean = "";
    for (var i = 0; i < s.length; i++) {
      var c = s.charCodeAt(i);
      if (c >= 0xD800 && c <= 0xDBFF) {
        if (i + 1 < s.length) {
          var n = s.charCodeAt(i + 1);
          if (n >= 0xDC00 && n <= 0xDFFF) {
            clean += s.charAt(i) + s.charAt(i + 1);
            i++;
            continue;
          }
        }
        clean += "\uFFFD";
      } else if (c >= 0xDC00 && c <= 0xDFFF) {
        clean += "\uFFFD";
      } else {
        clean += s.charAt(i);
      }
    }
    return clean;
  };
  var writeStr = function(s) {
    var encoded = $(sanitizeSurrogates(s)).dataUsingEncodingAllowLossyConversion($.NSUTF8StringEncoding, true);
    if (encoded && !encoded.isNil()) {
      out.writeData(encoded);
    }
  };
  var maxBytes = 52428800;
  var maxSingleDecodeBytes = 268435456;
  var maxDecodePixels = 67108864;
  var imageTypes = ["public.png", "public.jpeg", "com.compuserve.gif", "org.webmproject.webp", "com.microsoft.bmp"];
  for (var i = 0; i < imageTypes.length; i++) {
    var data = pb.dataForType(imageTypes[i]);
    if (data && !data.isNil()) {
      var len = Number(data.length);
      if (len > 0 && len <= maxBytes) {
        writeStr("IMAGE\n");
        out.writeData(data);
        return;
      }
    }
  }
  var resolveFileUrl = function(fileUrl) {
    if (!fileUrl || fileUrl.isNil()) return null;
    var url = $.NSURL.URLWithString(fileUrl);
    if (url && !url.isNil() && Boolean(url.isFileURL)) {
      var resolved = url.filePathURL;
      var path = (resolved && !resolved.isNil()) ? resolved.path : url.path;
      if (path && !path.isNil()) {
        return ObjC.unwrap(path);
      }
    }
    return null;
  };
  var filePaths = [];
  var pbItems = pb.pasteboardItems;
  if (pbItems && !pbItems.isNil()) {
    var count = Number(pbItems.count);
    for (var j = 0; j < count; j++) {
      var item = pbItems.objectAtIndex(j);
      if (item && !item.isNil()) {
        var resolvedPath = resolveFileUrl(item.stringForType("public.file-url"));
        if (resolvedPath) {
          filePaths.push(resolvedPath);
        }
      }
    }
  }
  if (filePaths.length === 0) {
    var singlePath = resolveFileUrl(pb.stringForType("public.file-url"));
    if (singlePath) {
      filePaths.push(singlePath);
    }
  }
  if (filePaths.length > 0) {
    writeStr("TEXT\n" + filePaths.join("\n"));
    return;
  }
  var tiff = pb.dataForType("public.tiff");
  if (tiff && !tiff.isNil()) {
    var tiffLen = Number(tiff.length);
    if (tiffLen > 0 && tiffLen <= maxBytes) {
      var src = $.CGImageSourceCreateWithData(tiff, $());
      var rawProps = src ? $.CGImageSourceCopyPropertiesAtIndex(src, 0, $()) : null;
      var props = rawProps ? ObjC.castRefToObject(rawProps) : null;
      var w = (props && !props.isNil()) ? Number(ObjC.unwrap(props.objectForKey("PixelWidth"))) : 0;
      var h = (props && !props.isNil()) ? Number(ObjC.unwrap(props.objectForKey("PixelHeight"))) : 0;
      var depth = (props && !props.isNil()) ? (Number(ObjC.unwrap(props.objectForKey("Depth"))) || 8) : 8;
      var bpp = Math.max(4, Math.ceil(depth / 8) * 4);
      var pixels = w * h;
      if (isFinite(w) && isFinite(h) && w > 0 && h > 0 && pixels <= maxDecodePixels && pixels * bpp <= maxSingleDecodeBytes) {
        var rep = $.NSBitmapImageRep.imageRepWithData(tiff);
        if (rep && !rep.isNil()) {
          var png = rep.representationUsingTypeProperties($.NSBitmapImageFileTypePNG, $({}));
          if (png && !png.isNil()) {
            var pngLen = Number(png.length);
            if (pngLen > 0 && pngLen <= maxBytes) {
              writeStr("IMAGE\n");
              out.writeData(png);
              return;
            }
          }
        }
      }
    }
  }
  var text = pb.stringForType("public.utf8-plain-text");
  if (text && !text.isNil()) {
    writeStr("TEXT\n" + ObjC.unwrap(text));
  }
})();"#;

/// LF line endings, expanded tabs, and no other control characters.
pub fn normalize(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\t', "    ")
        .chars()
        .filter(|c| *c == '\n' || !c.is_control())
        .collect()
}

/// A single pasted path as terminals and file managers produce it: quoted, escaped with
/// [`PATH_ESCAPE`], `~/`-relative, or a `file://` URL.
fn path(text: &str, cwd: &Path) -> Option<PathBuf> {
    let text = text.trim();
    if text.is_empty() || text.contains('\n') {
        return None;
    }
    let unquoted = ['\'', '"']
        .iter()
        .find_map(|q| text.strip_prefix(*q)?.strip_suffix(*q))
        .map(str::to_owned);
    let raw = match unquoted {
        Some(raw) => raw,
        None if text.starts_with("file://") => {
            return url::Url::parse(text).ok()?.to_file_path().ok();
        }
        None if std::path::Path::new(text).is_absolute() => text.to_owned(),
        None => {
            let mut raw = String::new();
            let mut chars = text.chars();
            while let Some(c) = chars.next() {
                match c {
                    c if Some(c) == PATH_ESCAPE => raw.extend(chars.next()),
                    c if c.is_whitespace() => return None,
                    c => raw.push(c),
                }
            }
            raw
        }
    };
    resolve_raw_path(&raw, cwd)
}

/// Reads a pasted image path into `(mime type, base64)`; anything else stays text.
#[cfg(test)]
fn image(text: &str, cwd: &Path) -> Option<(String, String)> {
    let options = ProcessOptions {
        wait_timeout: Some(SYNC_PASTE_GATE_TIMEOUT),
        ..ProcessOptions::default()
    };
    image_with_options(text, cwd, options)
}

/// Splits a single pasted line into path tokens, honoring quotes and `escape` while keeping
/// mid-token apostrophes (such as `Alice's shot.png`) literal.
fn split_path_tokens(line: &str, escape: Option<char>) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match quote {
            Some(q) if c == q => {
                quote = None;
            }
            Some('"') if Some(c) == escape => current.extend(chars.next()),
            Some(_) => current.push(c),
            None => match c {
                c if c.is_whitespace() => {
                    if in_token {
                        tokens.push(std::mem::take(&mut current));
                        in_token = false;
                    }
                }
                '"' | '\'' if !in_token => {
                    quote = Some(c);
                    in_token = true;
                }
                c if Some(c) == escape => {
                    in_token = true;
                    current.extend(chars.next());
                }
                _ => {
                    in_token = true;
                    current.push(c);
                }
            },
        }
    }
    if in_token && quote.is_none() {
        tokens.push(current);
    } else if quote.is_some() {
        return Vec::new();
    }
    tokens
}

fn resolve_raw_path(raw: &str, cwd: &Path) -> Option<PathBuf> {
    if raw.is_empty() {
        return None;
    }
    if raw.starts_with("file://") {
        return url::Url::parse(raw).ok()?.to_file_path().ok();
    }
    Some(match raw.strip_prefix("~/") {
        Some(rest) => tiechui_config::user_home()?.join(rest),
        None => cwd.join(raw),
    })
}

/// Reads one or more pasted image paths (newline-separated from Finder/file managers or
/// whitespace-separated terminal drops) in order; returns empty unless every entry is a valid image.
pub fn images(text: &str, cwd: &Path) -> Vec<(String, String)> {
    let options = ProcessOptions {
        wait_timeout: Some(SYNC_PASTE_GATE_TIMEOUT),
        ..ProcessOptions::default()
    };
    images_with_options(text, cwd, options)
}

fn images_with_options(
    text: &str,
    cwd: &Path,
    options: ProcessOptions<'_>,
) -> Vec<(String, String)> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    if let Some(single) = image_with_options(trimmed, cwd, options) {
        return vec![single];
    }
    let paths: Vec<PathBuf> = if trimmed.contains('\n') {
        let mut out = Vec::new();
        for line in trimmed.lines().map(str::trim).filter(|l| !l.is_empty()) {
            let Some(p) = path(line, cwd) else {
                return Vec::new();
            };
            out.push(p);
        }
        out
    } else {
        let tokens = split_path_tokens(trimmed, PATH_ESCAPE);
        if tokens.len() < 2 {
            return Vec::new();
        }
        let mut out = Vec::new();
        for token in tokens {
            let Some(p) = resolve_raw_path(&token, cwd) else {
                return Vec::new();
            };
            out.push(p);
        }
        out
    };
    let mut decoded = Vec::with_capacity(paths.len());
    for p in &paths {
        let Some(img) = image_file_with_options(p, options) else {
            return Vec::new();
        };
        decoded.push(img);
    }
    decoded
}

fn image_with_options(
    text: &str,
    cwd: &Path,
    options: ProcessOptions<'_>,
) -> Option<(String, String)> {
    let path = path(text, cwd)?;
    image_file_with_options(&path, options)
}

fn image_file_with_options(path: &Path, options: ProcessOptions<'_>) -> Option<(String, String)> {
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > RAW_IMAGE_LIMIT {
        return None;
    }
    use std::io::Read;
    let mut file = std::fs::File::open(path).ok()?;
    let mut prefix = [0u8; MAGIC_SNIFF_BYTES];
    let mut prefix_len = 0usize;
    while prefix_len < prefix.len() {
        match file.read(&mut prefix[prefix_len..]) {
            Ok(0) => break,
            Ok(n) => prefix_len += n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    sniff_mime(&prefix[..prefix_len])?;

    let mut bytes = Vec::with_capacity(
        usize::try_from(metadata.len())
            .unwrap_or(prefix_len)
            .max(prefix_len),
    );
    bytes.extend_from_slice(&prefix[..prefix_len]);
    let remaining_limit = RAW_IMAGE_LIMIT.saturating_sub(prefix_len as u64) + 1;
    file.take(remaining_limit).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > RAW_IMAGE_LIMIT {
        return None;
    }
    normalize_image_bytes_with_options(bytes, None, options)
}

fn normalize_image_bytes(
    bytes: Vec<u8>,
    cancel: Option<&CancellationToken>,
) -> Option<(String, String)> {
    normalize_image_bytes_with_options(bytes, cancel, ProcessOptions::default())
}

fn normalize_image_bytes_with_options(
    bytes: Vec<u8>,
    cancel: Option<&CancellationToken>,
    options: ProcessOptions<'_>,
) -> Option<(String, String)> {
    process_image_bytes(bytes, cancel, options)
        .ok()
        .map(ProcessedImage::into_mime_and_base64)
}

async fn normalize_image_async(bytes: Vec<u8>, cancel: CancellationToken) -> Option<Clipboard> {
    let image = tokio::task::spawn_blocking(move || normalize_image_bytes(bytes, Some(&cancel)))
        .await
        .ok()??;
    Some(Clipboard::Image(image.0, image.1))
}

#[derive(Debug, PartialEq, Eq)]
pub enum Clipboard {
    Image(String, String),
    Text(String),
}

async fn output(program: &str, args: &[&str], cancel: &CancellationToken) -> Option<Vec<u8>> {
    let mut child = tokio::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let max_output = RAW_IMAGE_LIMIT + 64;
    let mut stdout = child.stdout.take()?.take(max_output);
    let mut bytes = Vec::new();
    tokio::select! {
        biased;
        _ = cancel.cancelled() => None,
        result = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            stdout.read_to_end(&mut bytes).await.ok()?;
            if bytes.len() as u64 >= max_output { return None; }
            child.wait().await.ok()?.success().then_some(bytes)
        }) => result.ok().flatten(),
    }
}

fn macos_probe_command() -> (&'static str, [&'static str; 4]) {
    (
        "osascript",
        ["-l", "JavaScript", "-e", MACOS_CLIPBOARD_SCRIPT],
    )
}

async fn parse_macos_clipboard(mut bytes: Vec<u8>, cancel: CancellationToken) -> Option<Clipboard> {
    if bytes.starts_with(MACOS_IMAGE_PREFIX) {
        bytes.drain(..MACOS_IMAGE_PREFIX.len());
        return normalize_image_async(bytes, cancel).await;
    }
    if bytes.starts_with(MACOS_TEXT_PREFIX) {
        bytes.drain(..MACOS_TEXT_PREFIX.len());
        if let Ok(text) = String::from_utf8(bytes)
            && !text.trim().is_empty()
        {
            return Some(Clipboard::Text(text));
        }
    }
    None
}

async fn clipboard_unix(cancel: CancellationToken) -> Option<Clipboard> {
    if let Some(image) = clipboard_unix_image(&cancel).await {
        return Some(image);
    }
    clipboard_unix_text(&cancel).await
}

async fn clipboard_unix_image(cancel: &CancellationToken) -> Option<Clipboard> {
    for mime in [
        "image/png",
        "image/jpeg",
        "image/gif",
        "image/webp",
        "image/bmp",
    ] {
        for (program, args) in [
            ("wl-paste", ["--no-newline", "--type", mime].as_slice()),
            (
                "xclip",
                ["-selection", "clipboard", "-o", "-t", mime].as_slice(),
            ),
        ] {
            if cancel.is_cancelled() {
                return None;
            }
            if let Some(bytes) = output(program, args, cancel).await
                && let Some(image) = normalize_image_async(bytes, cancel.clone()).await
            {
                return Some(image);
            }
        }
    }
    None
}

async fn clipboard_unix_text(cancel: &CancellationToken) -> Option<Clipboard> {
    for (program, args) in [
        ("wl-paste", ["--no-newline"].as_slice()),
        ("xclip", ["-selection", "clipboard", "-o"].as_slice()),
    ] {
        if cancel.is_cancelled() {
            return None;
        }
        if let Some(bytes) = output(program, args, cancel).await
            && let Ok(text) = String::from_utf8(bytes)
            && !text.trim().is_empty()
        {
            return Some(Clipboard::Text(text));
        }
    }
    None
}

async fn run_macos_clipboard_probe_with<F, Fut>(
    probe_lock: &tokio::sync::Mutex<()>,
    gate: &'static ImageDecodeGate,
    cancel: CancellationToken,
    run_probe: F,
) -> Option<Vec<u8>>
where
    F: FnOnce(CancellationToken) -> Fut,
    Fut: std::future::Future<Output = Option<Vec<u8>>>,
{
    let _serial = tokio::select! {
        biased;
        _ = cancel.cancelled() => return None,
        guard = probe_lock.lock() => guard,
    };
    if cancel.is_cancelled() {
        return None;
    }
    let permit_cancel = cancel.clone();
    let reserve_bytes = gate.single_limit();
    let permit = tokio::task::spawn_blocking(move || {
        gate.acquire_bytes(1, 1, reserve_bytes, Some(&permit_cancel), None)
    })
    .await
    .ok()?
    .ok()?;
    let bytes = run_probe(cancel).await;
    drop(permit);
    bytes
}

pub async fn clipboard(cancel: CancellationToken) -> Option<Clipboard> {
    if cfg!(test) {
        unreachable!("tests must not call the real clipboard");
    }
    if cfg!(target_os = "macos") {
        let bytes = run_macos_clipboard_probe_with(
            &MACOS_CLIPBOARD_LOCK,
            default_decode_gate(),
            cancel.clone(),
            |probe_cancel| async move {
                let (program, args) = macos_probe_command();
                output(program, &args, &probe_cancel).await
            },
        )
        .await?;
        parse_macos_clipboard(bytes, cancel).await
    } else {
        clipboard_unix(cancel).await
    }
}

#[cfg(test)]
mod tests {

    use base64::{Engine, engine::general_purpose::STANDARD};
    use tiechui_tools::image::{MAX_BASE64_BYTES, MAX_DIMENSION, inspect_dimensions};

    use super::*;

    const PNG_1X1_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";
    const PIXEL_BOMB_20000X20000_PNG_B64: &str =
        "iVBORw0KGgoAAAANSUhEUgAATiAAAE4gCAIAAABsEtFuAAAAAklEQVR4AewaftI=";

    fn png_1x1_bytes() -> Vec<u8> {
        STANDARD.decode(PNG_1X1_B64).unwrap()
    }

    fn pixel_bomb_png_bytes() -> Vec<u8> {
        STANDARD.decode(PIXEL_BOMB_20000X20000_PNG_B64).unwrap()
    }

    fn noisy_bmp(width: u32, height: u32) -> Vec<u8> {
        let row_bytes = (width as usize * 3).next_multiple_of(4);
        let pixel_bytes = row_bytes * height as usize;
        let file_size = 54 + pixel_bytes;
        let mut out = Vec::with_capacity(file_size);
        out.extend_from_slice(b"BM");
        out.extend_from_slice(&(file_size as u32).to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&54u32.to_le_bytes());
        out.extend_from_slice(&40u32.to_le_bytes());
        out.extend_from_slice(&(width as i32).to_le_bytes());
        out.extend_from_slice(&(height as i32).to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&24u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&(pixel_bytes as u32).to_le_bytes());
        out.extend_from_slice(&2835i32.to_le_bytes());
        out.extend_from_slice(&2835i32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());

        let mut seed = 0xfeed_face_cafe_beefu64;
        let pad = row_bytes - width as usize * 3;
        for _ in 0..height {
            for _ in 0..width {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                out.push((seed >> 56) as u8);
                out.push((seed >> 48) as u8);
                out.push((seed >> 40) as u8);
            }
            out.extend(std::iter::repeat_n(0u8, pad));
        }
        out
    }

    #[test]
    fn normalization_keeps_newlines_and_drops_controls() {
        assert_eq!(normalize("a\r\nb\rc\td\x1b[A"), "a\nb\nc    d[A");
    }

    #[tokio::test]
    async fn clipboard_helpers_validate_images_and_cancel_without_real_clipboard() {
        let cancel = CancellationToken::new();
        let png = png_1x1_bytes();
        let mut macos_img = MACOS_IMAGE_PREFIX.to_vec();
        macos_img.extend_from_slice(&png);
        assert_eq!(
            parse_macos_clipboard(macos_img, cancel.clone()).await,
            Some(Clipboard::Image("image/png".into(), PNG_1X1_B64.into()))
        );
        assert_eq!(
            parse_macos_clipboard(b"TEXT\n/tmp/a.png".to_vec(), cancel.clone()).await,
            Some(Clipboard::Text("/tmp/a.png".into()))
        );
        assert_eq!(
            parse_macos_clipboard(b"TEXT\n   \n".to_vec(), cancel.clone()).await,
            None
        );
        assert_eq!(
            parse_macos_clipboard(b"IMAGE\nnot an image".to_vec(), cancel.clone()).await,
            None
        );

        let mut bomb_payload = MACOS_IMAGE_PREFIX.to_vec();
        bomb_payload.extend_from_slice(&pixel_bomb_png_bytes());
        assert_eq!(
            parse_macos_clipboard(bomb_payload, cancel.clone()).await,
            None
        );

        let (program, args) = macos_probe_command();
        assert_eq!(program, "osascript");
        assert_eq!(args[0], "-l");
        assert_eq!(args[1], "JavaScript");
        assert_eq!(args[2], "-e");
        assert!(args[3].contains("public.png"));
        assert!(args[3].contains("public.file-url"));
        assert!(args[3].contains("public.utf8-plain-text"));

        assert!(normalize_image_bytes(vec![0; RAW_IMAGE_LIMIT as usize + 1], None).is_none());

        let (program, print_args, wait_args) = if cfg!(windows) {
            (
                "cmd.exe",
                &["/D", "/C", "<nul set /p =fixture&exit /b 0"][..],
                &["/D", "/C", "ping -n 11 127.0.0.1 >nul"][..],
            )
        } else {
            (
                "/bin/sh",
                &["-c", "printf fixture"][..],
                &["-c", "sleep 10"][..],
            )
        };
        assert_eq!(
            output(program, print_args, &cancel).await.unwrap(),
            b"fixture"
        );
        cancel.cancel();
        assert!(output(program, wait_args, &cancel).await.is_none());
    }

    #[test]
    fn image_paths_accept_quotes_escapes_urls_and_normalize_oversized_images() {
        let dir = tempfile::tempdir().unwrap();
        let png = png_1x1_bytes();
        std::fs::write(dir.path().join("截图 1.png"), &png).unwrap();
        let nested = Path::new("nested").join("shot.png");
        std::fs::create_dir(dir.path().join("nested")).unwrap();
        std::fs::write(dir.path().join(&nested), &png).unwrap();
        std::fs::write(dir.path().join("fake.png"), b"not an image").unwrap();
        std::fs::write(dir.path().join("bomb.png"), pixel_bomb_png_bytes()).unwrap();

        let big_bmp = noisy_bmp(2200, 1200);
        assert!(big_bmp.len() > 5 * 1024 * 1024);
        std::fs::write(dir.path().join("big.bmp"), &big_bmp).unwrap();

        for text in [
            "'截图 1.png'",
            "\"截图 1.png\"",
            #[cfg(not(windows))]
            "截图\\ 1.png",
            nested.to_str().unwrap(),
            &format!(
                "{}",
                url::Url::from_file_path(dir.path().join("截图 1.png")).unwrap()
            ),
        ] {
            let (mime, data) = image(text, dir.path()).unwrap();
            assert_eq!(mime, "image/png", "{text}");
            assert_eq!(data, PNG_1X1_B64);
        }

        let (mime, data) = image("big.bmp", dir.path()).unwrap();
        assert!(mime == "image/jpeg" || mime == "image/png", "mime={mime}");
        assert!(data.len() < MAX_BASE64_BYTES);
        let decoded = STANDARD.decode(&data).unwrap();
        let (w, h) = inspect_dimensions(&decoded).unwrap();
        assert!(w <= MAX_DIMENSION && h <= MAX_DIMENSION, "{w}x{h}");

        assert!(image("fake.png", dir.path()).is_none());
        assert!(image("bomb.png", dir.path()).is_none());
        assert!(image("截图 1.png", dir.path()).is_none());
        assert!(image("a.png\nb.png", dir.path()).is_none());
    }

    const EXIF_ORIENT_6_4X2_JPEG_B64: &str = "/9j/4QAiRXhpZgAATU0AKgAAAAgAAQESAAMAAAABAAYAAAAAAAD/4AAQSkZJRgABAQAASABIAAD/wAARCAACAAQDASIAAhEBAxEB/8QAHwAAAQUBAQEBAQEAAAAAAAAAAAECAwQFBgcICQoL/8QAtRAAAgEDAwIEAwUFBAQAAAF9AQIDAAQRBRIhMUEGE1FhByJxFDKBkaEII0KxwRVS0fAkM2JyggkKFhcYGRolJicoKSo0NTY3ODk6Q0RFRkdISUpTVFVWV1hZWmNkZWZnaGlqc3R1dnd4eXqDhIWGh4iJipKTlJWWl5iZmqKjpKWmp6ipqrKztLW2t7i5usLDxMXGx8jJytLT1NXW19jZ2uHi4+Tl5ufo6erx8vP09fb3+Pn6/8QAHwEAAwEBAQEBAQEBAQAAAAAAAAECAwQFBgcICQoL/8QAtREAAgECBAQDBAcFBAQAAQJ3AAECAxEEBSExBhJBUQdhcRMiMoEIFEKRobHBCSMzUvAVYnLRChYkNOEl8RcYGRomJygpKjU2Nzg5OkNERUZHSElKU1RVVldYWVpjZGVmZ2hpanN0dXZ3eHl6goOEhYaHiImKkpOUlZaXmJmaoqOkpaanqKmqsrO0tba3uLm6wsPExcbHyMnK0tPU1dbX2Nna4uPk5ebn6Onq8vP09fb3+Pn6/9sAQwACAgICAgIDAgIDBQMDAwUGBQUFBQYIBgYGBgYICggICAgICAoKCgoKCgoKDAwMDAwMDg4ODg4PDw8PDw8PDw8P/9sAQwECAgIEBAQHBAQHEAsJCxAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQ/90ABAAB/9oADAMBAAIRAxEAPwD+f+iiigD/2Q==";

    #[test]
    fn macos_script_max_bytes_matches_default_limit_and_covers_tiff() {
        use tiechui_tools::image::DEFAULT_MAX_SINGLE_DECODE_BYTES;
        let expected_bytes = format!("var maxBytes = {DEFAULT_MAX_SOURCE_BYTES};");
        let expected_single =
            format!("var maxSingleDecodeBytes = {DEFAULT_MAX_SINGLE_DECODE_BYTES};");
        let expected_pixels = format!(
            "var maxDecodePixels = {};",
            DEFAULT_MAX_SINGLE_DECODE_BYTES / 4
        );
        assert!(MACOS_CLIPBOARD_SCRIPT.contains(&expected_bytes));
        assert!(MACOS_CLIPBOARD_SCRIPT.contains(&expected_single));
        assert!(MACOS_CLIPBOARD_SCRIPT.contains(&expected_pixels));
        assert!(MACOS_CLIPBOARD_SCRIPT.contains("url.isFileURL"));
        assert!(MACOS_CLIPBOARD_SCRIPT.contains("public.tiff"));
        assert!(MACOS_CLIPBOARD_SCRIPT.contains("dataUsingEncodingAllowLossyConversion"));
        assert!(MACOS_CLIPBOARD_SCRIPT.contains("if (!/[\\uD800-\\uDFFF]/.test(s)) return s;"));
        let file_pos = MACOS_CLIPBOARD_SCRIPT.find("public.file-url").unwrap();
        let tiff_pos = MACOS_CLIPBOARD_SCRIPT.find("public.tiff").unwrap();
        let props_pos = MACOS_CLIPBOARD_SCRIPT
            .find("CGImageSourceCopyPropertiesAtIndex")
            .unwrap();
        let rep_pos = MACOS_CLIPBOARD_SCRIPT
            .find("NSBitmapImageRep.imageRepWithData")
            .unwrap();
        let text_pos = MACOS_CLIPBOARD_SCRIPT
            .find("public.utf8-plain-text")
            .unwrap();
        assert!(
            file_pos < tiff_pos
                && tiff_pos < props_pos
                && props_pos < rep_pos
                && rep_pos < text_pos
        );
    }

    #[tokio::test]
    async fn image_paths_handle_exif_oversize_dir_truncated_non_utf8_and_gate_timeout() {
        let dir = tempfile::tempdir().unwrap();

        // EXIF orientation=6 on a 4x2 JPEG rotates to 2x4.
        let exif_jpeg = STANDARD.decode(EXIF_ORIENT_6_4X2_JPEG_B64).unwrap();
        std::fs::write(dir.path().join("rotated.jpg"), &exif_jpeg).unwrap();
        let (mime, b64) = image("rotated.jpg", dir.path()).unwrap();
        assert!(mime == "image/png" || mime == "image/jpeg");
        let decoded = STANDARD.decode(&b64).unwrap();
        assert_eq!(inspect_dimensions(&decoded), Some((2, 4)));

        // File larger than 50 MiB is rejected by metadata length check.
        let oversized_path = dir.path().join("huge.png");
        let oversized = std::fs::File::create(&oversized_path).unwrap();
        oversized.set_len(RAW_IMAGE_LIMIT + 1).unwrap();
        assert!(image("huge.png", dir.path()).is_none());

        // Directory path is rejected.
        std::fs::create_dir(dir.path().join("subdir")).unwrap();
        assert!(image("subdir", dir.path()).is_none());

        // Truncated PNG (only signature + partial IHDR) is rejected cleanly.
        let png = png_1x1_bytes();
        std::fs::write(dir.path().join("truncated.png"), &png[..20]).unwrap();
        assert!(image("truncated.png", dir.path()).is_none());

        // Non-image file fails the 64-byte magic precheck without reading full file.
        std::fs::write(dir.path().join("plain.bin"), vec![b'x'; 256 * 1024]).unwrap();
        assert!(image("plain.bin", dir.path()).is_none());

        // Non-UTF-8 macOS clipboard text payload returns None.
        let cancel = CancellationToken::new();
        let mut invalid_utf8 = MACOS_TEXT_PREFIX.to_vec();
        invalid_utf8.extend_from_slice(&[0xff, 0xfe]);
        assert_eq!(parse_macos_clipboard(invalid_utf8, cancel).await, None);

        // Saturated decode gate respects wait_timeout and returns promptly instead of blocking.
        let small_gate = tiechui_tools::image::ImageDecodeGate::new(64 * 1024, 64 * 1024);
        let _held = small_gate
            .acquire_bytes(1, 1, 64 * 1024, None, None)
            .unwrap();
        let started = std::time::Instant::now();
        let res = image_with_options(
            "rotated.jpg",
            dir.path(),
            ProcessOptions {
                gate: &small_gate,
                wait_timeout: Some(Duration::from_millis(40)),
                ..ProcessOptions::default()
            },
        );
        assert!(res.is_none());
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[cfg(target_os = "macos")]
    fn minimal_tiff_header(width: u32, height: u32) -> Vec<u8> {
        let mut out = Vec::with_capacity(98);
        out.extend_from_slice(b"II");
        out.extend_from_slice(&42u16.to_le_bytes());
        out.extend_from_slice(&8u32.to_le_bytes());
        let entries: [(u16, u16, u32, u32); 7] = [
            (256, 4, 1, width),
            (257, 4, 1, height),
            (258, 3, 1, 8),
            (259, 3, 1, 1),
            (262, 3, 1, 2),
            (277, 3, 1, 3),
            (278, 4, 1, height),
        ];
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        for (tag, typ, count, val) in entries {
            out.extend_from_slice(&tag.to_le_bytes());
            out.extend_from_slice(&typ.to_le_bytes());
            out.extend_from_slice(&count.to_le_bytes());
            out.extend_from_slice(&val.to_le_bytes());
        }
        out.extend_from_slice(&0u32.to_le_bytes());
        out
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn macos_jxa_probe_handles_png_tiff_file_url_fallback_and_lone_surrogates() {
        async fn run_isolated_probe(setup_js: &str) -> Vec<u8> {
            let probe_body = MACOS_CLIPBOARD_SCRIPT
                .replacen("$.NSPasteboard.generalPasteboard", "testPb", 1)
                .replace("ObjC.import(\"AppKit\");", "")
                .replace("ObjC.import(\"Foundation\");", "")
                .replace("ObjC.import(\"ImageIO\");", "");
            let harness = format!(
                r#"ObjC.import("AppKit");
ObjC.import("Foundation");
ObjC.import("ImageIO");
var testPb = $.NSPasteboard.pasteboardWithUniqueName;
try {{
  testPb.clearContents;
  {setup_js}
  {probe_body}
}} finally {{
  testPb.releaseGlobally;
}}"#
            );
            let cancel = CancellationToken::new();
            output("osascript", &["-l", "JavaScript", "-e", &harness], &cancel)
                .await
                .unwrap()
        }

        let cancel = CancellationToken::new();

        // 1. Direct PNG data
        let png_out = run_isolated_probe(&format!(
            r#"var png = $.NSData.alloc.initWithBase64EncodedStringOptions("{PNG_1X1_B64}", 0);
  testPb.setDataForType(png, "public.png");"#
        ))
        .await;
        assert_eq!(
            parse_macos_clipboard(png_out, cancel.clone()).await,
            Some(Clipboard::Image("image/png".into(), PNG_1X1_B64.into()))
        );

        // 2. TIFF-only fallback (Preview / Safari / Photos) converts to PNG
        let tiff_out = run_isolated_probe(&format!(
            r#"var png = $.NSData.alloc.initWithBase64EncodedStringOptions("{PNG_1X1_B64}", 0);
  var img = $.NSImage.alloc.initWithData(png);
  testPb.setDataForType(img.TIFFRepresentation, "public.tiff");"#
        ))
        .await;
        let parsed_tiff = parse_macos_clipboard(tiff_out, cancel.clone()).await;
        assert!(
            matches!(parsed_tiff, Some(Clipboard::Image(ref m, _)) if m == "image/png"),
            "expected TIFF->PNG conversion, got {parsed_tiff:?}"
        );

        // 3. public.file-url takes priority over public.tiff (e.g. Finder file copy)
        let file_url_out = run_isolated_probe(&format!(
            r#"var png = $.NSData.alloc.initWithBase64EncodedStringOptions("{PNG_1X1_B64}", 0);
  var img = $.NSImage.alloc.initWithData(png);
  testPb.setDataForType(img.TIFFRepresentation, "public.tiff");
  testPb.setStringForType("file:///tmp/finder-photo.png", "public.file-url");"#
        ))
        .await;
        assert_eq!(
            parse_macos_clipboard(file_url_out, cancel.clone()).await,
            Some(Clipboard::Text("/tmp/finder-photo.png".into()))
        );

        // 4. Non-file URL in public.file-url falls back to public.utf8-plain-text
        let non_file_url_out = run_isolated_probe(
            r#"testPb.setStringForType("https://example.com/pic.png", "public.file-url");
  testPb.setStringForType("fallback plain text", "public.utf8-plain-text");"#,
        )
        .await;
        assert_eq!(
            parse_macos_clipboard(non_file_url_out, cancel.clone()).await,
            Some(Clipboard::Text("fallback plain text".into()))
        );

        // 5. Real NSPasteboard UTF-8 text with CJK and astral emoji
        let unicode_out = run_isolated_probe(
            r#"testPb.setStringForType("hello 世界 😀", "public.utf8-plain-text");"#,
        )
        .await;
        assert_eq!(
            parse_macos_clipboard(unicode_out, cancel.clone()).await,
            Some(Clipboard::Text("hello 世界 😀".into()))
        );

        // 6. Plain text containing a lone UTF-16 surrogate still emits valid UTF-8 text
        let probe_body = MACOS_CLIPBOARD_SCRIPT
            .replacen("$.NSPasteboard.generalPasteboard", "stubPb", 1)
            .replace("ObjC.import(\"AppKit\");", "")
            .replace("ObjC.import(\"Foundation\");", "")
            .replace("ObjC.import(\"ImageIO\");", "");
        let surrogate_harness = format!(
            r#"ObjC.import("AppKit");
ObjC.import("Foundation");
ObjC.import("ImageIO");
var stubPb = {{
  dataForType: function() {{ return null; }},
  stringForType: function(t) {{
    return t === "public.utf8-plain-text" ? $("hello \uD800 world") : null;
  }}
}};
{probe_body}"#
        );
        let surrogate_out = output(
            "osascript",
            &["-l", "JavaScript", "-e", &surrogate_harness],
            &cancel,
        )
        .await
        .unwrap();
        assert_eq!(
            parse_macos_clipboard(surrogate_out, cancel.clone()).await,
            Some(Clipboard::Text("hello \u{FFFD} world".into()))
        );

        // 7. Oversized TIFF pixel dimensions are rejected via ImageIO header before NSBitmapImageRep
        let bomb_tiff_b64 = STANDARD.encode(minimal_tiff_header(20_000, 20_000));
        let bomb_out = run_isolated_probe(&format!(
            r#"var bombTiff = $.NSData.alloc.initWithBase64EncodedStringOptions("{bomb_tiff_b64}", 0);
  testPb.setDataForType(bombTiff, "public.tiff");
  testPb.setStringForType("oversized tiff skipped", "public.utf8-plain-text");"#
        ))
        .await;
        assert_eq!(
            parse_macos_clipboard(bomb_out, cancel).await,
            Some(Clipboard::Text("oversized tiff skipped".into()))
        );
    }

    #[tokio::test]
    async fn macos_clipboard_probe_serializes_and_reserves_shared_decode_gate() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        static PROBE_GATE: LazyLock<ImageDecodeGate> =
            LazyLock::new(|| ImageDecodeGate::new(256 * 1024, 128 * 1024));
        let probe_lock = Arc::new(tokio::sync::Mutex::new(()));
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());

        let lock1 = Arc::clone(&probe_lock);
        let active1 = Arc::clone(&active);
        let max1 = Arc::clone(&max_active);
        let entered1 = Arc::clone(&entered);
        let release1 = Arc::clone(&release);
        let t1 = tokio::spawn(async move {
            run_macos_clipboard_probe_with(
                &lock1,
                &PROBE_GATE,
                CancellationToken::new(),
                move |_| async move {
                    let cur = active1.fetch_add(1, Ordering::SeqCst) + 1;
                    max1.fetch_max(cur, Ordering::SeqCst);
                    assert_eq!(PROBE_GATE.active_bytes(), PROBE_GATE.single_limit());
                    entered1.notify_one();
                    release1.notified().await;
                    active1.fetch_sub(1, Ordering::SeqCst);
                    Some(b"TEXT\nok1".to_vec())
                },
            )
            .await
        });

        entered.notified().await;
        let lock2 = Arc::clone(&probe_lock);
        let active2 = Arc::clone(&active);
        let max2 = Arc::clone(&max_active);
        let t2 = tokio::spawn(async move {
            run_macos_clipboard_probe_with(
                &lock2,
                &PROBE_GATE,
                CancellationToken::new(),
                move |_| async move {
                    let cur = active2.fetch_add(1, Ordering::SeqCst) + 1;
                    max2.fetch_max(cur, Ordering::SeqCst);
                    assert_eq!(PROBE_GATE.active_bytes(), PROBE_GATE.single_limit());
                    active2.fetch_sub(1, Ordering::SeqCst);
                    Some(b"TEXT\nok2".to_vec())
                },
            )
            .await
        });

        tokio::task::yield_now().await;
        assert_eq!(active.load(Ordering::SeqCst), 1);
        release.notify_one();

        assert_eq!(t1.await.unwrap(), Some(b"TEXT\nok1".to_vec()));
        assert_eq!(t2.await.unwrap(), Some(b"TEXT\nok2".to_vec()));
        assert_eq!(max_active.load(Ordering::SeqCst), 1);
        assert_eq!(PROBE_GATE.active_bytes(), 0);

        // When the shared decode gate is full, cancellation aborts waiting cleanly.
        let _full1 = PROBE_GATE
            .acquire_bytes(1, 1, 128 * 1024, None, None)
            .unwrap();
        let _full2 = PROBE_GATE
            .acquire_bytes(1, 1, 128 * 1024, None, None)
            .unwrap();
        let cancel = CancellationToken::new();
        let cancel_trigger = cancel.clone();
        let lock3 = Arc::clone(&probe_lock);
        let t3 = tokio::spawn(async move {
            run_macos_clipboard_probe_with(&lock3, &PROBE_GATE, cancel, |_| async {
                panic!("probe must not run while shared gate is saturated");
            })
            .await
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        cancel_trigger.cancel();
        assert_eq!(t3.await.unwrap(), None);
    }

    #[test]
    fn windows_drops_split_with_backslash_as_a_separator() {
        assert_eq!(
            split_path_tokens(
                r#"C:\Users\Alice's.png "C:\my shots\b.png" \\nas\team\c.png"#,
                None
            ),
            [
                r"C:\Users\Alice's.png",
                r"C:\my shots\b.png",
                r"\\nas\team\c.png"
            ]
        );
    }

    #[test]
    fn multi_image_paths_split_preserving_apostrophes_and_newlines() {
        let dir = tempfile::tempdir().unwrap();
        let png = png_1x1_bytes();
        let first = dir.path().join("Alice's_shot.png");
        let second = dir.path().join("shot 2.png");
        std::fs::write(&first, &png).unwrap();
        std::fs::write(&second, &png).unwrap();

        // Space-separated terminal drop with unquoted mid-word apostrophe and quoted space path.
        let line = format!("{} '{}'", first.display(), second.display());
        let found = images(&line, dir.path());
        assert_eq!(found.len(), 2);
        assert_eq!(found[0], ("image/png".into(), PNG_1X1_B64.into()));
        assert_eq!(found[1], ("image/png".into(), PNG_1X1_B64.into()));

        // Newline-separated list (as emitted by macOS multi-file NSPasteboard).
        let multi = format!("{}\n{}", first.display(), second.display());
        assert_eq!(images(&multi, dir.path()).len(), 2);

        // Mixed prose + path must stay text rather than silently dropping words.
        let prose = format!("look at {} please", first.display());
        assert!(images(&prose, dir.path()).is_empty());
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn macos_jxa_probe_collects_multiple_pasteboard_file_urls() {
        let probe_body = MACOS_CLIPBOARD_SCRIPT
            .replacen("$.NSPasteboard.generalPasteboard", "testPb", 1)
            .replace("ObjC.import(\"AppKit\");", "")
            .replace("ObjC.import(\"Foundation\");", "")
            .replace("ObjC.import(\"ImageIO\");", "");
        let harness = format!(
            r#"ObjC.import("AppKit");
ObjC.import("Foundation");
ObjC.import("ImageIO");
var testPb = $.NSPasteboard.pasteboardWithUniqueName;
try {{
  testPb.clearContents;
  var u1 = $.NSURL.fileURLWithPath("/tmp/first shot.png");
  var u2 = $.NSURL.fileURLWithPath("/tmp/Alice's second.png");
  testPb.writeObjects($([u1, u2]));
  {probe_body}
}} finally {{
  testPb.releaseGlobally;
}}"#
        );
        let cancel = CancellationToken::new();
        let raw = output("osascript", &["-l", "JavaScript", "-e", &harness], &cancel)
            .await
            .unwrap();
        assert_eq!(
            parse_macos_clipboard(raw, cancel).await,
            Some(Clipboard::Text(
                "/tmp/first shot.png\n/tmp/Alice's second.png".into()
            ))
        );
    }
}
