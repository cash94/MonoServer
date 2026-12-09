// Samsung и XviD/DivX в AVI: FourCC в заголовке подменяется на MP4V (AviFix.cs)
pub const HEAD_SIZE: u64 = 64 * 1024;
const MP4V: &[u8; 4] = b"MP4V";
const CODECS: [&str; 3] = ["XVID", "DIVX", "DX50"];
const CLIENTS: [&str; 5] = ["tizen", "smart-tv", "samsung", "sec_hhp", "maple"];

pub fn is_avi(path: &str) -> bool {
    path.to_ascii_lowercase().ends_with(".avi")
}

pub fn for_client(ua: Option<&str>) -> bool {
    match ua {
        Some(u) if !u.is_empty() => {
            let l = u.to_lowercase();
            CLIENTS.iter().any(|c| l.contains(c))
        }
        _ => false,
    }
}

fn tag(h: &[u8], at: usize) -> &[u8] {
    &h[at..at + 4]
}

fn is_codec(h: &[u8], at: usize) -> bool {
    let f = String::from_utf8_lossy(tag(h, at)).to_ascii_uppercase();
    CODECS.contains(&f.as_str())
}

/// Смещения FourCC, которые подменить
pub fn find(h: &[u8]) -> Vec<u64> {
    let mut at = Vec::new();
    if h.len() >= 12 && tag(h, 0) == b"RIFF" && tag(h, 8) == b"AVI " {
        walk(h, 12, h.len(), &mut at);
    }
    at
}

fn walk(h: &[u8], from: usize, to: usize, at: &mut Vec<u64>) -> bool {
    let mut video = false;
    let mut pos = from;
    while pos + 8 <= to {
        let id = tag(h, pos);
        let size = u32::from_le_bytes([h[pos + 4], h[pos + 5], h[pos + 6], h[pos + 7]]) as u64;
        let body = pos + 8;
        if id == b"LIST" && body + 4 <= to {
            let ty = tag(h, body);
            if ty == b"movi" {
                return false;
            }
            if (ty == b"hdrl" || ty == b"strl") && !walk(h, body + 4, (body as u64 + size).min(to as u64) as usize, at) {
                return false;
            }
        } else if id == b"strh" && size >= 8 && body + 8 <= to {
            video = tag(h, body) == b"vids";
            if video && is_codec(h, body + 4) {
                at.push(body as u64 + 4);
            }
        } else if id == b"strf" && video && size >= 20 && body + 20 <= to && is_codec(h, body + 16) {
            at.push(body as u64 + 16);
        }
        let next = body as u64 + size + (size & 1);
        if next > to as u64 {
            break;
        }
        pos = next as usize;
    }
    true
}

pub fn patch(buf: &mut [u8], pos: u64, at: &[u64]) {
    let n = buf.len() as u64;
    for &o in at {
        for i in 0..4u64 {
            let p = o + i;
            if p >= pos && p < pos + n {
                buf[(p - pos) as usize] = MP4V[i as usize];
            }
        }
    }
}
