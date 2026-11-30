#![allow(dead_code)]

pub fn byte(data: &[u8], index: usize) -> u8 {
    data.get(index).copied().unwrap_or(0)
}

pub fn u64_at(data: &[u8], offset: usize) -> u64 {
    let mut bytes = [0u8; 8];
    for (index, slot) in bytes.iter_mut().enumerate() {
        *slot = byte(data, offset + index);
    }
    u64::from_le_bytes(bytes)
}

pub fn text_at(data: &[u8], offset: usize, max_len: usize, fallback: &str) -> String {
    if max_len == 0 {
        return fallback.to_string();
    }
    let wanted = 1 + (byte(data, offset) as usize % max_len);
    let mut out = String::with_capacity(wanted);
    for index in 0..wanted {
        let raw = byte(data, offset + 1 + index);
        let ch = match raw % 64 {
            0..=25 => (b'a' + raw % 26) as char,
            26..=51 => (b'A' + raw % 26) as char,
            52..=61 => (b'0' + raw % 10) as char,
            62 => '-',
            _ => '_',
        };
        out.push(ch);
    }
    if out.is_empty() {
        fallback.to_string()
    } else {
        out
    }
}
