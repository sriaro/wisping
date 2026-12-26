pub(super) fn decode_lossy(bytes: &[u8]) -> String {
    decode_text(bytes, false).unwrap_or_default()
}

pub(super) fn decode_checked(bytes: &[u8]) -> Option<String> {
    decode_text(bytes, true)
}

fn decode_text(bytes: &[u8], strict: bool) -> Option<String> {
    if bytes.starts_with(&[0xFF, 0xFE]) || bytes.starts_with(&[0xFE, 0xFF]) {
        let to_u16 = if bytes[0] == 0xFF { u16::from_le_bytes } else { u16::from_be_bytes };
        let (pairs, tail) = bytes[2..].as_chunks::<2>();
        if strict && !tail.is_empty() { return None; }
        let units: Vec<u16> = pairs.iter().copied().map(to_u16).collect();
        return if strict { String::from_utf16(&units).ok() } else { Some(String::from_utf16_lossy(&units)) };
    }
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    if strict { std::str::from_utf8(bytes).ok().map(str::to_owned) } else { Some(String::from_utf8_lossy(bytes).into_owned()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strict_decoding_and_preview_agree_on_valid_text_only() {
        let text = "Task \u{4e2d} \u{1f4c1}";
        for bytes in [
            text.as_bytes().to_vec(),
            [b"\xef\xbb\xbf".as_slice(), text.as_bytes()].concat(),
            [0xff, 0xfe].into_iter().chain(text.encode_utf16().flat_map(u16::to_le_bytes)).collect(),
            [0xfe, 0xff].into_iter().chain(text.encode_utf16().flat_map(u16::to_be_bytes)).collect(),
        ] {
            assert_eq!(decode_checked(&bytes).as_deref(), Some(text));
            assert_eq!(decode_lossy(&bytes), text);
        }
        for broken in [b"x\xff".as_slice(), b"\xff\xfex\0a", b"\xfe\xff\0x\xd8\0"] {
            assert!(decode_checked(broken).is_none());
            assert!(decode_lossy(broken).starts_with('x'));
        }
    }
}
