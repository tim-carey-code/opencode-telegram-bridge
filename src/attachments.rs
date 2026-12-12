//! Which files sent in Telegram the bridge passes on, and how.
//!
//! A file's type is decided from its bytes, never from the name or MIME type Telegram reports, and only
//! types Claude Code v2.4.6 hands to the model as content are accepted. The bytes go to Claude Code inline, as a
//! `data:` URL in the prompt's `files`, so nothing is written where a session could read or run it, and a
//! read-only plan session needs no file permission to see them.

use base64::Engine;

/// Files per prompt (a Telegram album holds at most 10).
pub const MAX_FILES: usize = 10;
/// One image or PDF. Claude Code refuses attachments over 20 MB; Telegram lets bots download up to 20 MB.
pub const MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;
/// One text file. It goes into the model's context in full, so it is kept much smaller.
pub const MAX_TEXT_BYTES: u64 = 256 * 1024;
/// All files of one prompt together.
pub const MAX_TOTAL_BYTES: u64 = 20 * 1024 * 1024;
/// Longest side of an image, in pixels. Claude Code decodes an image whole before resizing it, so a small file
/// claiming a huge size could take gigabytes of memory.
pub const MAX_IMAGE_SIDE: u32 = 12_000;
/// Pixels in one image (about 200 MB once decoded).
pub const MAX_IMAGE_PIXELS: u64 = 50_000_000;
/// Text sent to Claude Code when a file comes without a caption.
pub const NO_CAPTION: &str = "See the attached file.";
pub const NO_CAPTION_MANY: &str = "See the attached files.";

/// What the bridge accepts, for messages to the user.
pub const ACCEPTED: &str = "photos, images (JPEG, PNG, WebP, GIF), PDFs and UTF-8 text files";

/// An accepted file, ready to store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attachment {
    /// A display name for the model: the sender's file name made safe, or a generated one.
    pub name: String,
    /// Decided from the bytes.
    pub mime: &'static str,
    pub data: Vec<u8>,
}

impl Attachment {
    /// The `files` entry of a Claude Code prompt: the whole file as a base64 `data:` URL.
    pub fn to_prompt_file(&self) -> serde_json::Value {
        let b64 = base64::engine::general_purpose::STANDARD.encode(&self.data);
        serde_json::json!({ "uri": format!("data:{};base64,{b64}", self.mime), "name": self.name })
    }
}

/// Decide a file's type from its bytes, or say why it is refused.
pub fn classify(data: &[u8]) -> Result<&'static str, String> {
    if data.is_empty() {
        return Err("it is empty".into());
    }
    let mime = if data.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) {
        "image/png"
    } else if data.starts_with(&[0xff, 0xd8, 0xff]) {
        "image/jpeg"
    } else if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        "image/gif"
    } else if data.len() >= 12 && data.starts_with(b"RIFF") && &data[8..12] == b"WEBP" {
        "image/webp"
    } else if data.starts_with(b"%PDF-") {
        "application/pdf"
    } else if is_text(data) && !looks_like_media(data) {
        "text/plain"
    } else {
        return Err(format!("it isn't one of the accepted types ({ACCEPTED})"));
    };
    let limit = if mime == "text/plain" {
        MAX_TEXT_BYTES
    } else {
        MAX_FILE_BYTES
    };
    if data.len() as u64 > limit {
        return Err(format!("it is larger than {}", human(limit)));
    }
    if mime.starts_with("image/") {
        let Some((w, h)) = image_size(data, mime) else {
            return Err("its image size can't be read".into());
        };
        if w == 0 || h == 0 || w.max(h) > MAX_IMAGE_SIDE || u64::from(w) * u64::from(h) > MAX_IMAGE_PIXELS {
            return Err(format!(
                "the image is {w}×{h} pixels; the limit is {MAX_IMAGE_SIDE} per side and {} megapixels",
                MAX_IMAGE_PIXELS / 1_000_000
            ));
        }
    }
    Ok(mime)
}

/// Starts the way Claude Code v2.4.6 recognises audio, video or BMP (`Mime.detectMedia`), which it would send to
/// the model as media rather than text. All of these begin with printable ASCII, so they pass the text test.
fn looks_like_media(data: &[u8]) -> bool {
    let at = |i: usize, sig: &[u8]| data.get(i..i + sig.len()) == Some(sig);
    let riff = at(0, b"RIFF") && (at(8, b"WAVE") || at(8, b"AVI ") || at(8, b"WEBP"));
    let aiff = at(0, b"FORM") && (at(8, b"AIFF") || at(8, b"AIFC"));
    let id3 = at(0, b"ID3") && matches!(data.get(3), Some(2..=4));
    let bmp = data.len() >= 18 && at(0, b"BM") && {
        let u32_at = |i: usize| u32::from_le_bytes([data[i], data[i + 1], data[i + 2], data[i + 3]]);
        let dib = u32_at(14);
        [12, 16, 40, 52, 56, 64, 108, 124].contains(&dib) && u32_at(10) >= 14 + dib
    };
    riff || aiff || id3 || bmp || at(4, b"ftyp") || at(0, b"fLaC") || at(0, &[0x1a, 0x45, 0xdf, 0xa3])
}

/// Width and height from an image's header, without decoding it.
pub fn image_size(d: &[u8], mime: &str) -> Option<(u32, u32)> {
    let be16 = |i: usize| Some(u32::from(u16::from_be_bytes([*d.get(i)?, *d.get(i + 1)?])));
    let le16 = |i: usize| Some(u32::from(u16::from_le_bytes([*d.get(i)?, *d.get(i + 1)?])));
    let le24 = |i: usize| Some(u32::from_le_bytes([*d.get(i)?, *d.get(i + 1)?, *d.get(i + 2)?, 0]));
    let be32 = |i: usize| Some(u32::from_be_bytes(d.get(i..i + 4)?.try_into().ok()?));
    match mime {
        "image/png" if d.get(12..16) == Some(b"IHDR") => Some((be32(16)?, be32(20)?)),
        "image/gif" => Some((le16(6)?, le16(8)?)),
        "image/webp" => match d.get(12..16)? {
            b"VP8 " if d.get(23..26) == Some(&[0x9d, 0x01, 0x2a]) => Some((le16(26)? & 0x3fff, le16(28)? & 0x3fff)),
            b"VP8L" if d.get(20) == Some(&0x2f) => {
                let b = d.get(21..25)?;
                let w = 1 + (u32::from(b[0]) | (u32::from(b[1] & 0x3f) << 8));
                let h = 1 + ((u32::from(b[1]) >> 6) | (u32::from(b[2]) << 2) | (u32::from(b[3] & 0x0f) << 10));
                Some((w, h))
            }
            b"VP8X" => Some((le24(24)? + 1, le24(27)? + 1)),
            _ => None,
        },
        "image/jpeg" => {
            // Walk the segments to the frame header (SOFn); its height and width follow the precision byte.
            let mut i = 2;
            loop {
                if *d.get(i)? != 0xff {
                    return None;
                }
                let marker = *d.get(i + 1)?;
                match marker {
                    0xff => i += 1,
                    0x01 | 0xd0..=0xd7 => i += 2,
                    0xc0..=0xcf if !matches!(marker, 0xc4 | 0xc8 | 0xcc) => {
                        return Some((be16(i + 7)?, be16(i + 5)?));
                    }
                    0xd9 | 0xda => return None,
                    _ => i += 2 + usize::try_from(be16(i + 2)?).ok()?,
                }
            }
        }
        _ => None,
    }
}

/// Strict UTF-8 with no NUL bytes and few control characters. Matches Claude Code's own test, which would
/// otherwise drop the file without telling anyone.
fn is_text(data: &[u8]) -> bool {
    if data.contains(&0) || std::str::from_utf8(data).is_err() {
        return false;
    }
    let controls = data.iter().filter(|&&b| b < 9 || (b > 13 && b < 32)).count();
    controls * 10 <= data.len() * 3
}

/// The accepted type a stored MIME string names.
pub fn stored_mime(mime: &str) -> Option<&'static str> {
    [
        "image/png",
        "image/jpeg",
        "image/gif",
        "image/webp",
        "application/pdf",
        "text/plain",
    ]
    .into_iter()
    .find(|m| *m == mime)
}

/// A name safe to show the model: no path parts, no control characters, at most 80 characters.
/// It is only a label; the bridge never uses it as a path.
pub fn display_name(sent: Option<&str>, mime: &str, index: usize) -> String {
    let base = sent
        .and_then(|n| n.rsplit(['/', '\\']).next())
        .map(|n| {
            n.chars()
                .filter(|c| !c.is_control() && !matches!(c, '<' | '>' | '"' | '`'))
                .take(80)
                .collect::<String>()
        })
        .map(|n| n.trim().trim_start_matches('.').to_string())
        .filter(|n| !n.is_empty());
    base.unwrap_or_else(|| {
        let ext = match mime {
            "image/png" => "png",
            "image/jpeg" => "jpg",
            "image/gif" => "gif",
            "image/webp" => "webp",
            "application/pdf" => "pdf",
            _ => "txt",
        };
        format!("telegram-{}.{ext}", index + 1)
    })
}

pub fn human(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{} MB", bytes / (1024 * 1024))
    } else {
        format!("{} KB", bytes / 1024)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn types_come_from_the_bytes() {
        assert_eq!(classify(&png(1, 1)), Ok("image/png"));
        let jpeg = [0xff, 0xd8, 0xff, 0xc0, 0x00, 0x11, 0x08, 0x00, 0x01, 0x00, 0x01];
        assert_eq!(classify(&jpeg), Ok("image/jpeg"));
        assert_eq!(classify(b"GIF89a\x01\0\x01\0"), Ok("image/gif"));
        assert_eq!(
            classify(b"RIFF\0\0\0\0WEBPVP8X\0\0\0\0\0\0\0\0\0\0\0\0\0\0"),
            Ok("image/webp")
        );
        assert_eq!(classify(b"%PDF-1.7\n..."), Ok("application/pdf"));
        assert_eq!(classify("fn main() {}\n// é\n".as_bytes()), Ok("text/plain"));
        // Executables, archives, Office files and invalid UTF-8 are refused whatever their name says.
        for bad in [
            &b"\x7fELF\x02\x01"[..],
            b"MZ\x90\0\x03\0",
            b"PK\x03\x04\x14\0",
            b"\xff\xfe\0h\0i",
            b"a\0b",
        ] {
            assert!(classify(bad).is_err(), "{bad:?}");
        }
        assert!(classify(b"").unwrap_err().contains("empty"));
        assert!(classify(&[1u8; 100]).is_err(), "mostly control characters");
    }

    /// A PNG header claiming `w`×`h`.
    fn png(w: u32, h: u32) -> Vec<u8> {
        let mut d = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
        d.extend(w.to_be_bytes());
        d.extend(h.to_be_bytes());
        d.extend([8, 6, 0, 0, 0]);
        d
    }

    #[test]
    fn image_dimensions_are_read_from_headers_and_capped() {
        assert_eq!(image_size(&png(640, 480), "image/png"), Some((640, 480)));
        assert_eq!(image_size(b"GIF89a\x40\x01\xf0\x00", "image/gif"), Some((320, 240)));
        let mut vp8x = b"RIFF\0\0\0\0WEBPVP8X\0\0\0\0\0\0\0\0".to_vec();
        vp8x.extend([0x7f, 0x02, 0x00, 0xdf, 0x01, 0x00]);
        assert_eq!(image_size(&vp8x, "image/webp"), Some((640, 480)));
        let mut vp8 = b"RIFF\0\0\0\0WEBPVP8 \0\0\0\0\0\0\0\x9d\x01\x2a".to_vec();
        vp8.extend([0x80, 0x02, 0xe0, 0x01]);
        assert_eq!(image_size(&vp8, "image/webp"), Some((640, 480)));
        // VP8L: 14-bit width-1 and height-1 packed after the 0x2f signature.
        let (w, h) = (639u32, 479u32);
        let bits = w | (h << 14);
        let mut vp8l = b"RIFF\0\0\0\0WEBPVP8L\0\0\0\0\x2f".to_vec();
        vp8l.extend(bits.to_le_bytes());
        assert_eq!(image_size(&vp8l, "image/webp"), Some((640, 480)));
        // JPEG: an APP0 segment, then SOF0 with height 480 and width 640.
        let jpeg = [
            0xff, 0xd8, 0xff, 0xe0, 0x00, 0x04, 0x4a, 0x46, 0xff, 0xc0, 0x00, 0x11, 0x08, 0x01, 0xe0, 0x02, 0x80,
        ];
        assert_eq!(image_size(&jpeg, "image/jpeg"), Some((640, 480)));
        assert_eq!(image_size(&[0xff, 0xd8, 0xff, 0xda, 0, 2], "image/jpeg"), None);

        assert_eq!(classify(&png(8000, 6000)), Ok("image/png"));
        assert!(classify(&png(20_000, 20_000)).unwrap_err().contains("20000×20000"));
        assert!(classify(&png(12_001, 10)).is_err(), "too long a side");
        assert!(classify(&png(10_000, 6_000)).is_err(), "too many pixels");
        assert!(
            classify(b"\x89PNG\r\n\x1a\n....")
                .unwrap_err()
                .contains("can't be read")
        );
    }

    #[test]
    fn text_that_opencode_would_take_for_media_is_refused() {
        for sig in [
            &b"RIFF1234WAVEfmt hello"[..],
            b"RIFF1234AVI LIST",
            b"FORM1234AIFFCOMM",
            b"1234ftypisom text",
            b"fLaC is a codec",
            b"ID3\x03 tag",
        ] {
            assert!(classify(sig).is_err(), "{:?}", String::from_utf8_lossy(sig));
        }
        assert_eq!(classify(b"RIFF is a container format\n"), Ok("text/plain"));
        assert_eq!(classify(b"BMW notes\n and more text here\n"), Ok("text/plain"));
    }

    #[test]
    fn size_limits_depend_on_the_type() {
        let text = vec![b'a'; MAX_TEXT_BYTES as usize + 1];
        assert!(classify(&text).unwrap_err().contains("256 KB"));
        let mut big = png(100, 100);
        big.resize(MAX_TEXT_BYTES as usize + 1, 0);
        assert_eq!(classify(&big), Ok("image/png"));
        big.resize(MAX_FILE_BYTES as usize + 1, 0);
        assert!(classify(&big).unwrap_err().contains("10 MB"));
    }

    #[test]
    fn names_are_labels_without_paths() {
        assert_eq!(display_name(Some("../../etc/passwd"), "text/plain", 0), "passwd");
        assert_eq!(
            display_name(Some("C:\\x\\report.pdf"), "application/pdf", 0),
            "report.pdf"
        );
        assert_eq!(display_name(Some(".env"), "text/plain", 0), "env");
        assert_eq!(display_name(Some("a\nb<c>.txt"), "text/plain", 0), "abc.txt");
        assert_eq!(display_name(Some("../"), "image/png", 2), "telegram-3.png");
        assert_eq!(display_name(None, "image/jpeg", 0), "telegram-1.jpg");
        assert_eq!(
            display_name(Some(&"x".repeat(200)), "text/plain", 0).chars().count(),
            80
        );
    }

    #[test]
    fn prompt_files_are_inline_data_urls() {
        let a = Attachment {
            name: "a.txt".into(),
            mime: "text/plain",
            data: b"hi".to_vec(),
        };
        assert_eq!(
            a.to_prompt_file(),
            serde_json::json!({"uri": "data:text/plain;base64,aGk=", "name": "a.txt"})
        );
    }
}
