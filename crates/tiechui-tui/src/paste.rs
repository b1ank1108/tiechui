//! Pasted text normalization and local image paths.

use std::path::{Path, PathBuf};

use tiechui_tools::image::{
    DEFAULT_MAX_SOURCE_BYTES, ProcessOptions, ProcessedImage, process_image_bytes,
};
use tokio::io::AsyncReadExt;
use tokio_util::sync::CancellationToken;

const RAW_IMAGE_LIMIT: u64 = DEFAULT_MAX_SOURCE_BYTES as u64;
const MACOS_IMAGE_PREFIX: &[u8] = b"IMAGE\n";
const MACOS_TEXT_PREFIX: &[u8] = b"TEXT\n";

// Single-invocation JXA probe avoids spawning separate osascript processes per pasteboard flavor.
const MACOS_CLIPBOARD_SCRIPT: &str = r#"ObjC.import("AppKit");
ObjC.import("Foundation");
(function() {
  var pb = $.NSPasteboard.generalPasteboard;
  var out = $.NSFileHandle.fileHandleWithStandardOutput;
  var writeStr = function(s) {
    out.writeData($(s).dataUsingEncoding($.NSUTF8StringEncoding));
  };
  var maxBytes = 52428800;
  var imageTypes = ["public.png", "public.jpeg", "com.compuserve.gif", "org.webmproject.webp", "com.microsoft.bmp"];
  for (var i = 0; i < imageTypes.length; i++) {
    var data = pb.dataForType(imageTypes[i]);
    if (data && !data.isNil() && data.length > 0 && data.length <= maxBytes) {
      writeStr("IMAGE\n");
      out.writeData(data);
      return;
    }
  }
  var fileUrl = pb.stringForType("public.file-url");
  if (fileUrl && !fileUrl.isNil()) {
    var url = $.NSURL.URLWithString(fileUrl);
    if (url && !url.isNil()) {
      var resolved = url.filePathURL;
      var path = (resolved && !resolved.isNil()) ? resolved.path : url.path;
      if (path && !path.isNil()) {
        writeStr("TEXT\n" + ObjC.unwrap(path));
        return;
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

/// A single pasted path as terminals and file managers produce it: quoted, backslash-escaped,
/// `~/`-relative, or a `file://` URL.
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
                    '\\' => raw.extend(chars.next()),
                    c if c.is_whitespace() => return None,
                    c => raw.push(c),
                }
            }
            raw
        }
    };
    if raw.starts_with("file://") {
        return url::Url::parse(&raw).ok()?.to_file_path().ok();
    }
    let path = match raw.strip_prefix("~/") {
        Some(rest) => tiechui_config::user_home()?.join(rest),
        None => cwd.join(raw),
    };
    Some(path)
}

/// Reads a pasted image path into `(mime type, base64)`; anything else stays text.
pub fn image(text: &str, cwd: &Path) -> Option<(String, String)> {
    let path = path(text, cwd)?;
    let metadata = std::fs::metadata(&path).ok()?;
    if !metadata.is_file() || metadata.len() > RAW_IMAGE_LIMIT {
        return None;
    }
    use std::io::Read;
    let mut bytes = Vec::new();
    std::fs::File::open(&path)
        .ok()?
        .take(RAW_IMAGE_LIMIT + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    normalize_image_bytes(bytes, None)
}

fn normalize_image_bytes(
    bytes: Vec<u8>,
    cancel: Option<&CancellationToken>,
) -> Option<(String, String)> {
    process_image_bytes(bytes, cancel, ProcessOptions::default())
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

async fn parse_macos_clipboard(bytes: Vec<u8>, cancel: CancellationToken) -> Option<Clipboard> {
    if let Some(rest) = bytes.strip_prefix(MACOS_IMAGE_PREFIX) {
        return normalize_image_async(rest.to_vec(), cancel).await;
    }
    if let Some(rest) = bytes.strip_prefix(MACOS_TEXT_PREFIX)
        && let Ok(text) = String::from_utf8(rest.to_vec())
        && !text.trim().is_empty()
    {
        return Some(Clipboard::Text(text));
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

/// Platform helpers only. Tests inject command output and never call the real clipboard.
pub async fn clipboard(cancel: CancellationToken) -> Option<Clipboard> {
    if cfg!(target_os = "macos") {
        let (program, args) = macos_probe_command();
        let bytes = output(program, &args, &cancel).await?;
        parse_macos_clipboard(bytes, cancel).await
    } else {
        clipboard_unix(cancel).await
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use base64::{Engine, engine::general_purpose::STANDARD};
    use tiechui_tools::image::{MAX_BASE64_BYTES, MAX_DIMENSION, inspect_dimensions};

    use super::*;

    const PNG_1X1_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";

    fn png_1x1_bytes() -> Vec<u8> {
        STANDARD.decode(PNG_1X1_B64).unwrap()
    }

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
        bomb_payload.extend_from_slice(&header_only_png(20_000, 20_000));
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
        std::fs::write(dir.path().join("fake.png"), b"not an image").unwrap();
        std::fs::write(dir.path().join("bomb.png"), header_only_png(20_000, 20_000)).unwrap();

        let big_bmp = noisy_bmp(2200, 1200);
        assert!(big_bmp.len() > 5 * 1024 * 1024);
        std::fs::write(dir.path().join("big.bmp"), &big_bmp).unwrap();

        for text in [
            "'截图 1.png'",
            "\"截图 1.png\"",
            "截图\\ 1.png",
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
}
