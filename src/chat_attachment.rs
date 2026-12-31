pub const MAX_FILES: usize = 8;
pub const MAX_BYTES: usize = 8 * 1024 * 1024;
pub fn kind(bytes: &[u8]) -> Option<&'static str> {
    Some(match bytes {
        b if b.starts_with(b"\x89PNG\r\n\x1a\n") => "image/png",
        [255, 216, 255, ..] => "image/jpeg",
        b if b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a") => "image/gif",
        b if b.starts_with(b"RIFF") && b.get(8..12) == Some(b"WEBP") => "image/webp",
        b if b.starts_with(b"%PDF-") => "application/pdf",
        b if b.starts_with(b"RIFF") && b.get(8..12) == Some(b"WAVE") => "audio/wav",
        b if b.starts_with(b"ID3") || matches!(b, [255, 251 | 243 | 242, ..]) => "audio/mp3",
        b if b.get(4..8) == Some(b"ftyp") && b.get(8..12) == Some(b"qt  ") => "video/quicktime",
        b if b.get(4..8) == Some(b"ftyp")
            && matches!(b.get(8..11), Some(b"iso" | b"mp4" | b"avc" | b"M4V")) =>
        {
            "video/mp4"
        }
        b if b.starts_with(b"\x1aE\xdf\xa3") && b.windows(4).take(128).any(|w| w == b"webm") => {
            "video/webm"
        }
        b if !b.is_empty()
            && b.len() <= 512 * 1024
            && !b.contains(&0)
            && std::str::from_utf8(b).is_ok() =>
        {
            "text/plain"
        }
        _ => return None,
    })
}
