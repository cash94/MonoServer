// Постер торрента — только картинка по http(s), как CheckImgUrl у TorrServer (PosterGuard.cs)
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_millis(5000);
const MAX_LENGTH: usize = 2048;

pub fn valid_url(link: &str) -> bool {
    if link.is_empty() || link.len() > MAX_LENGTH {
        return false;
    }
    if link.chars().any(|c| c <= ' ' || matches!(c, '"' | '\'' | '<' | '>' | '`' | '\\')) {
        return false;
    }
    let l = link.to_ascii_lowercase();
    let rest = if let Some(r) = l.strip_prefix("http://") {
        r
    } else if let Some(r) = l.strip_prefix("https://") {
        r
    } else {
        return false;
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = host.rsplit('@').next().unwrap_or("");
    !host.is_empty() && !host.starts_with(':')
}

pub struct Check {
    /// можно сохранить
    pub ok: bool,
    /// скачали, и это действительно картинка
    pub verified: bool,
    pub reason: String,
}

fn r(ok: bool, verified: bool, reason: impl Into<String>) -> Check {
    Check { ok, verified, reason: reason.into() }
}

fn host_of(link: &str) -> String {
    link.split("://").nth(1).and_then(|r| r.split(['/', '?', '#']).next()).unwrap_or("").to_string()
}

pub async fn check(link: &str) -> Check {
    if !valid_url(link) {
        return r(false, false, "не http(s)-ссылка");
    }
    let client = match reqwest::Client::builder().timeout(TIMEOUT).user_agent("Mozilla/5.0").build() {
        Ok(c) => c,
        Err(e) => return r(true, false, e.to_string()),
    };
    let work = async {
        let mut resp = match client.get(link).send().await {
            Ok(x) => x,
            Err(e) => return r(true, false, e.to_string()),
        };
        let code = resp.status().as_u16();
        if code == 401 || code == 403 || code == 429 {
            return r(true, false, format!("ответ {} {}", code, host_of(link)));
        }
        if !resp.status().is_success() {
            return r(false, false, format!("ответ {} {}", code, host_of(link)));
        }
        let mut head: Vec<u8> = Vec::with_capacity(16);
        while head.len() < 16 {
            match resp.chunk().await {
                Ok(Some(c)) => head.extend_from_slice(&c[..c.len().min(16 - head.len())]),
                Ok(None) => break,
                Err(e) => return r(true, false, e.to_string()),
            }
        }
        match image_kind(&head) {
            Some(k) => r(true, true, k),
            None => r(false, false, "это не картинка (JPEG, PNG, GIF, WebP)"),
        }
    };
    match tokio::time::timeout(TIMEOUT + Duration::from_secs(1), work).await {
        Ok(x) => x,
        Err(_) => r(true, false, "сервер не ответил"),
    }
}

pub fn image_kind(b: &[u8]) -> Option<&'static str> {
    let n = b.len();
    if n >= 3 && b[0] == 0xFF && b[1] == 0xD8 && b[2] == 0xFF {
        return Some("JPEG");
    }
    if n >= 8 && b[..8] == [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A] {
        return Some("PNG");
    }
    if n >= 6 && &b[..4] == b"GIF8" && (b[4] == b'7' || b[4] == b'9') && b[5] == b'a' {
        return Some("GIF");
    }
    if n >= 12 && &b[..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        return Some("WebP");
    }
    None
}
