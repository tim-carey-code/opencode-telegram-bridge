//! Which files sent in Telegram the bridge passes on, and how.
//!
//! A file's type is decided from its bytes, never from the name or MIME type Telegram reports, and only
//! types OpenCode v2.4.6 hands to the model as content are accepted. The bytes go to OpenCode inline, as a
//! `data:` URL in the prompt's `files`, so nothing is written where a session could read or run it, and a
//! read-only plan session needs no file permission to see them.

use base64::Engine;

/// Files per prompt (a Telegram album holds at most 10).
pub const MAX_FILES: usize = 10;
/// One image or PDF. OpenCode refuses attachments over 20 MB; Telegram lets bots download up to 20 MB.
pub const MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;
/// One text file. It goes into the model's context in full, so it is kept much smaller.
pub const MAX_TEXT_BYTES: u64 = 256 * 1024;
/// All files of one prompt together.
pub const MAX_TOTAL_BYTES: u64 = 20 * 1024 * 1024;
/// Text sent to OpenCode when a file comes without a caption.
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
    /// The `files` entry of an OpenCode prompt: the whole file as a base64 `data:` URL.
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
    } else if is_text(data) {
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
    Ok(mime)
}

/// Strict UTF-8 with no NUL bytes and few control characters. Matches OpenCode's own test, which would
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
        assert_eq!(classify(b"\x89PNG\r\n\x1a\n...."), Ok("image/png"));
        assert_eq!(classify(&[0xff, 0xd8, 0xff, 0xe0, 1, 2]), Ok("image/jpeg"));
        assert_eq!(classify(b"GIF89a...."), Ok("image/gif"));
        assert_eq!(classify(b"RIFF\0\0\0\0WEBPVP8 "), Ok("image/webp"));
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

    #[test]
    fn size_limits_depend_on_the_type() {
        let text = vec![b'a'; MAX_TEXT_BYTES as usize + 1];
        assert!(classify(&text).unwrap_err().contains("256 KB"));
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.resize(MAX_TEXT_BYTES as usize + 1, 0);
        assert_eq!(classify(&png), Ok("image/png"));
        png.resize(MAX_FILE_BYTES as usize + 1, 0);
        assert!(classify(&png).unwrap_err().contains("10 MB"));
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
