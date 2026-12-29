// Кто спрашивает (Caller) и что ему можно — Auth.cs. Откуда пользователь, по порядку:
//   X-MonoServer-Local: <local.key> — приложение на том же устройстве — как admin;
//   cookie ms_session — веб-интерфейс; Authorization: Bearer <ключ>; Basic (как у
//   TorrServer); ?token=<ключ>; ?ms_user&ms_exp&ms_sig — зритель от мастера.
// Неверный пароль при выключенном входе — как без пароля; при включённом — 401.
// С одного адреса больше 10 неверных за 10 минут — 429 до конца этих 10 минут.
use crate::accounts::{self, Accounts, Who};
use crate::log::{self, Log};
use hyper::HeaderMap;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Метка «вышел из веб-интерфейса» в этом браузере
pub const SIGNED_OUT_COOKIE: &str = "ms_out";

const MAX_FAILS: i32 = 10;
const FAIL_WINDOW: Duration = Duration::from_secs(600);
const BASIC_CACHE: Duration = Duration::from_secs(600);

#[derive(Clone, Default)]
pub struct Caller {
    /// Вошедший пользователь
    pub user: Option<Who>,
    /// Логин зрителя от мастера (этот сервер — узел)
    pub remote: Option<String>,
    /// Приложение на этом устройстве (local.key)
    pub local: bool,
    /// Без входа там, где вход не нужен
    pub anonymous: bool,
    /// Веб-интерфейс из домашней сети без входа
    pub lan_admin: bool,
    /// Basic, запомненный браузером, где нажали «Выйти» (cookie ms_out), — до нового входа не admin
    pub signed_out: bool,
    pub ip: String,
    pub error: Option<String>,
    pub error_code: u16,
}

impl Caller {
    pub fn admin(&self) -> bool {
        self.local || self.lan_admin || (!self.signed_out && self.user.as_ref().is_some_and(|u| u.admin))
    }
    pub fn login(&self) -> Option<&str> {
        self.user.as_ref().map(|u| u.login.as_str())
    }
    /// Зритель для счёта «сколько человек смотрит»
    pub fn viewer(&self) -> String {
        if let Some(u) = &self.user {
            format!("u:{}", u.login.to_lowercase())
        } else if let Some(r) = &self.remote {
            format!("r:{}", r.to_lowercase())
        } else {
            format!("ip:{}", self.ip)
        }
    }
    pub fn who(&self) -> String {
        if let Some(u) = &self.user {
            u.login.clone()
        } else if let Some(r) = &self.remote {
            format!("{}@мастер", r)
        } else if self.local {
            "приложение".into()
        } else {
            "без входа".into()
        }
    }
}

pub fn header<'a>(h: &'a HeaderMap, k: &str) -> Option<&'a str> {
    h.get(k).and_then(|v| v.to_str().ok())
}

pub fn is_lan(ip: &str) -> bool {
    let Ok(a) = ip.parse::<IpAddr>() else { return false };
    let a = a.to_canonical();
    if a.is_loopback() {
        return true;
    }
    match a {
        IpAddr::V4(v) => {
            let b = v.octets();
            b[0] == 10 || (b[0] == 172 && (16..32).contains(&b[1])) || (b[0] == 192 && b[1] == 168) || (b[0] == 169 && b[1] == 254)
        }
        IpAddr::V6(v) => {
            let b = v.octets();
            (b[0] & 0xfe) == 0xfc || (b[0] == 0xfe && (b[1] & 0xc0) == 0x80)
        }
    }
}

/// Адрес клиента: за прокси в домашней сети или на этой машине — последний из
/// X-Forwarded-For (его дописывает сам прокси). От публичных адресов не берём
pub fn client_ip(socket: &str, h: &HeaderMap) -> String {
    if is_lan(socket) {
        if let Some(xff) = header(h, "X-Forwarded-For").or_else(|| header(h, "X-Real-IP")).filter(|x| !x.is_empty()) {
            let last = xff.rsplit(',').next().unwrap_or("").trim();
            if let Ok(ip) = last.parse::<IpAddr>() {
                return ip.to_canonical().to_string();
            }
        }
    }
    socket.to_string()
}

pub fn cookie<'a>(h: &'a HeaderMap, name: &str) -> Option<&'a str> {
    for part in header(h, "Cookie")?.split(';') {
        if let Some((k, v)) = part.split_once('=') {
            if k.trim() == name {
                return Some(v.trim());
            }
        }
    }
    None
}

fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let (mut acc, mut bits) = (0u32, 0);
    for c in s.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            b' ' | b'\r' | b'\n' => continue,
            _ => return None,
        } as u32;
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}

fn local_host_name(host: &str) -> bool {
    // Host — «имя:порт» или «[IPv6]:порт»
    let name = if let Some(rest) = host.strip_prefix('[') { rest.split(']').next().unwrap_or("") } else { host.split(':').next().unwrap_or("") };
    let name = name.trim_end_matches('.').to_lowercase();
    if name.parse::<IpAddr>().is_ok() || name == "localhost" {
        return true;
    }
    if !name.contains('.') {
        return !name.is_empty(); // имя компьютера в домашней сети
    }
    [".local", ".lan", ".home", ".home.arpa", ".internal", ".localdomain"].iter().any(|s| name.ends_with(s))
}

/// Запрос с собственной страницы службы, не с чужого сайта (и не DNS rebinding)
pub fn own_page(h: &HeaderMap) -> bool {
    let Some(host) = header(h, "Host").filter(|x| !x.is_empty() && local_host_name(x)) else { return false };
    if let Some(site) = header(h, "Sec-Fetch-Site") {
        if site != "same-origin" && site != "none" {
            return false;
        }
    }
    let Some(origin) = header(h, "Origin").filter(|o| !o.is_empty()) else { return true };
    let Some((scheme, rest)) = origin.split_once("://") else { return false };
    let mut authority = rest.split('/').next().unwrap_or("").to_lowercase();
    // Как Uri.Authority: порт по умолчанию не пишется
    let default = if scheme.eq_ignore_ascii_case("https") { ":443" } else { ":80" };
    if authority.ends_with(default) {
        authority.truncate(authority.len() - default.len());
    }
    authority.eq_ignore_ascii_case(host)
}

pub struct Auth {
    accounts: Arc<Accounts>,
    log: Log,
    pub local_key: String,
    basic_cache: Mutex<HashMap<String, (Who, Instant)>>,
    fails: Mutex<HashMap<String, (i32, Instant)>>,
}

impl Auth {
    pub fn new(accounts: Arc<Accounts>, log: Log, local_key: String) -> Auth {
        Auth { accounts, log, local_key, basic_cache: Mutex::new(HashMap::new()), fails: Mutex::new(HashMap::new()) }
    }

    pub fn is_local(&self, h: &HeaderMap) -> bool {
        !self.local_key.is_empty() && accounts::same_text(header(h, "X-MonoServer-Local").unwrap_or(""), &self.local_key)
    }

    pub fn blocked(&self, ip: &str) -> bool {
        self.fails.lock().get(ip).is_some_and(|f| f.0 >= MAX_FAILS && Instant::now() < f.1)
    }

    pub fn fail(&self, ip: &str) {
        let mut g = self.fails.lock();
        let now = Instant::now();
        let f = g.get(ip).copied().filter(|f| now < f.1).unwrap_or((0, now + FAIL_WINDOW));
        g.insert(ip.to_string(), (f.0 + 1, f.1));
        if f.0 + 1 == MAX_FAILS {
            self.log.add(&format!("вход: с {} {} неверных паролей — 10 минут не пускаем", ip, MAX_FAILS));
        }
        if g.len() > 10000 {
            g.clear();
        }
    }

    pub fn succeeded(&self, ip: &str) {
        self.fails.lock().remove(ip);
    }

    /// Сбросить кэш входа (пароль сменился, пользователь удалён или заблокирован)
    pub fn forget_logins(&self) {
        self.basic_cache.lock().clear();
    }

    // Проверенный Basic помним 10 минут: PBKDF2 на каждый Range-запрос плеера дорог
    fn from_basic(&self, header: &str, ip: &str) -> Option<Who> {
        let cached = self.basic_cache.lock().get(header).cloned();
        if let Some((w, until)) = cached {
            if Instant::now() < until && self.accounts.current(&w) {
                return Some(w);
            }
            self.basic_cache.lock().remove(header);
        }
        let text = String::from_utf8(base64_decode(header.get(6..)?.trim())?).ok()?;
        let (login, password) = text.split_once(':').filter(|x| !x.0.is_empty())?;
        let w = self.accounts.verify(login, password)?;
        {
            let mut g = self.basic_cache.lock();
            if g.len() > 1000 {
                g.clear();
            }
            g.insert(header.to_string(), (w.clone(), Instant::now() + BASIC_CACHE));
        }
        self.succeeded(ip);
        Some(w)
    }

    pub fn identify(&self, socket_ip: &str, h: &HeaderMap, q: impl Fn(&str) -> Option<String>) -> Caller {
        let mut c = Caller { ip: client_ip(socket_ip, h), ..Default::default() };
        if self.is_local(h) {
            c.local = true;
            c.user = self.accounts.admin();
            return c;
        }
        // Без входа: где вход выключен, и (если разрешено) из домашней сети.
        // Там неверные данные клиента — не ошибка: не считаем их и не блокируем
        let lan = self.accounts.lan_without_auth() && is_lan(&c.ip);
        let open = !self.accounts.require_auth() || lan;
        let mut u: Option<Who> = None;
        let mut tried = false;
        let auth = header(h, "Authorization").unwrap_or("");
        if let Some(s) = cookie(h, "ms_session").filter(|s| !s.is_empty()) {
            u = self.accounts.by_session(s);
        }
        // После «Выйти» обновление страницы пускало обратно: из домашней сети — без входа,
        // снаружи — по Basic, который запомнил браузер. Действующая сессия важнее метки, а пока
        // пароль admin не задан, выходить некуда
        let out = u.is_none() && cookie(h, SIGNED_OUT_COOKIE).is_some_and(|v| v == "1") && !self.accounts.needs_setup();
        let low = auth.to_ascii_lowercase();
        if u.is_none() && low.starts_with("bearer ") {
            tried = true;
            u = self.accounts.by_token(auth[7..].trim());
        }
        if u.is_none() && low.starts_with("basic ") {
            tried = true;
            if !open && self.blocked(&c.ip) {
                c.error = Some("слишком много неверных паролей — попробуйте через 10 минут".into());
                c.error_code = 429;
                return c;
            }
            u = self.from_basic(auth, &c.ip);
            c.signed_out = out;
        }
        if u.is_none() {
            if let Some(t) = q("token").filter(|t| !t.is_empty()) {
                tried = true;
                u = self.accounts.by_token(&t);
            }
        }
        if u.is_none() {
            if let Some(sig) = q("ms_sig") {
                let exp = q("ms_exp").and_then(|e| e.parse::<i64>().ok()).unwrap_or(0);
                let key = self.accounts.node_key();
                let user = q("ms_user").unwrap_or_default();
                if !key.is_empty() && exp > log::unix_now() && accounts::same_text(&accounts::sign(&key, &user, exp), &sig) {
                    c.remote = Some(if user.is_empty() { "без входа".into() } else { user });
                    return c;
                }
                tried = true;
            }
        }
        if let Some(u) = u {
            if let Some(d) = self.accounts.denied(&u.login) {
                c.error = Some(d.into());
                c.error_code = 403;
                return c;
            }
            c.user = Some(u);
            return c;
        }
        if tried && !open {
            self.fail(&c.ip);
            c.error = Some("неверный логин, пароль или ключ".into());
            c.error_code = 401;
        }
        c.anonymous = open;
        // Веб-интерфейс из домашней сети — сразу admin, но только со своей страницы
        c.lan_admin = lan && !tried && !out && own_page(h);
        c
    }
}
