// Заблокированные адреса (IpBlocklist.cs) — кому служба не отвечает совсем.
// Правило — адрес или подсеть; файл blocked-ips.txt в данных службы: строка —
// «правило [время добавления] [# заметка]», правят и руками (перечитывается при
// изменении). Проверка — при приёме соединения (адрес сокета) и в запросе (за
// прокси — из X-Forwarded-For). Loopback не блокируется никогда.
// Заодно — недавние адреса клиентов: кто, когда и что спрашивал.
use crate::log::{self, Log};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime};

const MAX_SEEN: usize = 300;
const LOG_EVERY_MS: u128 = 10 * 60 * 1000;

#[derive(Clone)]
pub struct Rule {
    pub text: String,
    pub note: String,
    pub added: i64,
    pub hits: i64,
    pub last_hit: i64,
    net: Vec<u8>,
    bits: usize,
    logged: Option<Instant>,
}

#[derive(Clone)]
pub struct Client {
    pub ip: String,
    pub who: String,
    pub what: String,
    pub first: i64,
    pub last: i64,
    pub count: i64,
}

struct State {
    rules: Vec<Rule>,
    file_time: Option<SystemTime>,
    next_check: Instant,
}

pub struct Blocklist {
    path: PathBuf,
    log: Log,
    st: Mutex<State>,
    seen: Mutex<HashMap<String, Client>>,
    version: AtomicU64,
}

fn ip_bytes(ip: &IpAddr) -> Vec<u8> {
    match ip.to_canonical() {
        IpAddr::V4(a) => a.octets().to_vec(),
        IpAddr::V6(a) => a.octets().to_vec(),
    }
}

/// Байты адреса, который можно заблокировать (IP и не loopback)
fn bytes_of(ip: &str) -> Option<Vec<u8>> {
    let a: IpAddr = ip.parse().ok()?;
    let a = a.to_canonical();
    if a.is_loopback() {
        return None;
    }
    Some(ip_bytes(&a))
}

pub fn blockable(ip: &str) -> bool {
    bytes_of(ip).is_some()
}

fn contains(r: &Rule, b: &[u8]) -> bool {
    if b.len() != r.net.len() {
        return false;
    }
    let mut bits = r.bits as i64;
    for i in 0..b.len() {
        if bits <= 0 {
            break;
        }
        let mask: u8 = if bits >= 8 { 0xff } else { 0xffu8 << (8 - bits) };
        if b[i] & mask != r.net[i] {
            return false;
        }
        bits -= 8;
    }
    true
}

/// Правило из текста; Err — не адрес и не подсеть
pub fn parse(text: &str) -> Result<Rule, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("пустой адрес".into());
    }
    let (addr, mut bits) = match text.split_once('/') {
        Some((a, m)) => (a.trim(), m.trim().parse::<i64>().ok().filter(|b| *b >= 0).ok_or_else(|| format!("неверная маска: {}", text))?),
        None => (text, -1),
    };
    let ip: IpAddr = addr.parse().map_err(|_| format!("не IP-адрес: {}", text))?;
    let ip = ip.to_canonical();
    let mut bytes = ip_bytes(&ip);
    let max = bytes.len() as i64 * 8;
    if bits < 0 {
        bits = max;
    }
    if bits > max {
        return Err(format!("маска больше /{}: {}", max, text));
    }
    if bits < if bytes.len() == 4 { 8 } else { 16 } {
        return Err(format!("слишком широкая подсеть: {}", text));
    }
    // Подсеть — по её началу: 1.2.3.77/24 → 1.2.3.0/24
    for (i, b) in bytes.iter_mut().enumerate() {
        let keep = (bits - i as i64 * 8).clamp(0, 8);
        *b &= if keep == 0 { 0 } else { 0xffu8 << (8 - keep) };
    }
    let canon_ip: IpAddr = if bytes.len() == 4 {
        IpAddr::from(<[u8; 4]>::try_from(bytes.as_slice()).unwrap())
    } else {
        IpAddr::from(<[u8; 16]>::try_from(bytes.as_slice()).unwrap())
    };
    let canon = if bits < max { format!("{}/{}", canon_ip, bits) } else { canon_ip.to_string() };
    Ok(Rule { text: canon, note: String::new(), added: 0, hits: 0, last_hit: 0, net: bytes, bits: bits as usize, logged: None })
}

fn is_loopback_rule(r: &Rule) -> bool {
    match r.net.len() {
        4 => r.net[0] == 127,
        _ => r.net[..15].iter().all(|b| *b == 0) && r.net[15] == 1,
    }
}

impl Blocklist {
    pub fn new(data_dir: &std::path::Path, log: Log) -> Blocklist {
        let b = Blocklist {
            path: data_dir.join("blocked-ips.txt"),
            log,
            st: Mutex::new(State { rules: Vec::new(), file_time: None, next_check: Instant::now() }),
            seen: Mutex::new(HashMap::new()),
            version: AtomicU64::new(0),
        };
        b.load();
        b
    }

    /// Меняется при каждом изменении списка — отдача файла по нему перепроверяет адрес
    pub fn version(&self) -> u64 {
        self.version.load(Ordering::Relaxed)
    }

    /// Правило, под которое попадает адрес (loopback — никогда)
    pub fn matches(&self, ip: &str) -> Option<String> {
        self.check_file();
        let st = self.st.lock();
        if st.rules.is_empty() {
            return None;
        }
        let b = bytes_of(ip)?;
        st.rules.iter().find(|r| contains(r, &b)).map(|r| r.text.clone())
    }

    /// Отказ адресу: счётчик правила и строка в журнал (с адреса — раз в 10 минут)
    pub fn refuse(&self, ip: &str) -> bool {
        self.check_file();
        let line = {
            let mut st = self.st.lock();
            if st.rules.is_empty() {
                return false;
            }
            let Some(b) = bytes_of(ip) else { return false };
            let Some(r) = st.rules.iter_mut().find(|r| contains(r, &b)) else { return false };
            r.hits += 1;
            r.last_hit = log::unix_now();
            let write = r.logged.is_none_or(|t| t.elapsed().as_millis() >= LOG_EVERY_MS);
            if write {
                r.logged = Some(Instant::now());
            }
            write.then(|| format!("блокировка: {}{} — не пускаем, отказов {}", ip, if r.text != ip { format!(" ({})", r.text) } else { String::new() }, r.hits))
        };
        if let Some(l) = line {
            self.log.add(&l);
        }
        true
    }

    pub fn rules(&self) -> Vec<Rule> {
        self.check_file();
        self.st.lock().rules.clone()
    }

    /// Добавить правила; Err — текст для веб-интерфейса
    pub fn add(&self, texts: &[String], note: Option<&str>, self_ip: &str) -> Result<(), String> {
        let mut add = Vec::new();
        let note = note.unwrap_or("").replace(['\n', '\r'], " ").trim().to_string();
        for t in texts.iter().filter(|t| !t.trim().is_empty()) {
            let mut r = parse(t)?;
            if is_loopback_rule(&r) {
                return Err(format!("{} — адрес этого устройства (127.0.0.1, ::1) не блокируется", r.text));
            }
            if let Some(me) = bytes_of(self_ip) {
                if contains(&r, &me) {
                    return Err(format!("{} — это ваш адрес ({}): заблокировали бы себя", r.text, self_ip));
                }
            }
            r.note = note.clone();
            r.added = log::unix_now();
            add.push(r);
        }
        if add.is_empty() {
            return Err("пустой адрес".into());
        }
        {
            let mut st = self.st.lock();
            for r in &add {
                if let Some(x) = st.rules.iter_mut().find(|x| x.text == r.text) {
                    if !r.note.is_empty() {
                        x.note = r.note.clone();
                    }
                } else {
                    st.rules.push(r.clone());
                }
            }
            self.save(&mut st);
        }
        let list: Vec<&str> = add.iter().map(|r| r.text.as_str()).collect();
        self.log.add(&format!("блокировка: добавлено {}{}", list.join(", "), if note.is_empty() { String::new() } else { format!(" — {}", note) }));
        Ok(())
    }

    pub fn remove(&self, texts: &[String]) -> usize {
        let del: Vec<String> = texts.iter().filter(|t| !t.trim().is_empty()).map(|t| parse(t).map(|r| r.text).unwrap_or_else(|_| t.trim().to_string()).to_lowercase()).collect();
        let n = {
            let mut st = self.st.lock();
            let before = st.rules.len();
            st.rules.retain(|r| !del.contains(&r.text.to_lowercase()));
            let n = before - st.rules.len();
            if n == 0 {
                return 0;
            }
            self.save(&mut st);
            n
        };
        self.log.add(&format!("блокировка: снята с {}", del.join(", ")));
        n
    }

    fn load(&self) {
        let mut list: Vec<Rule> = Vec::new();
        let time = std::fs::metadata(&self.path).and_then(|m| m.modified()).ok();
        let text = match std::fs::read(&self.path) {
            Ok(t) => String::from_utf8_lossy(&t).into_owned(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let mut st = self.st.lock();
                st.rules.clear();
                st.file_time = None;
                return;
            }
            Err(e) => return self.log.add(&format!("блокировка: не прочитать {}: {}", self.path.display(), e)),
        };
        let old: HashMap<String, Rule> = self.st.lock().rules.iter().map(|r| (r.text.clone(), r.clone())).collect();
        for raw in text.lines() {
            let mut line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut note = "";
            if let Some((a, b)) = line.split_once('#') {
                line = a.trim();
                note = b.trim();
            }
            let parts: Vec<&str> = line.split([' ', '\t']).filter(|p| !p.is_empty()).collect();
            if parts.is_empty() {
                continue;
            }
            let added = parts.get(1).and_then(|x| x.parse::<i64>().ok()).unwrap_or(0);
            let mut r = match parse(parts[0]) {
                Ok(r) => r,
                Err(e) => {
                    self.log.add(&format!("блокировка: blocked-ips.txt: {}", e));
                    continue;
                }
            };
            if is_loopback_rule(&r) {
                self.log.add(&format!("блокировка: {} — адрес этого устройства не блокируется, пропущен", r.text));
                continue;
            }
            if list.iter().any(|x| x.text == r.text) {
                continue;
            }
            r.note = note.to_string();
            r.added = added;
            if let Some(was) = old.get(&r.text) {
                r.hits = was.hits;
                r.last_hit = was.last_hit;
                r.logged = was.logged;
            }
            list.push(r);
        }
        let mut st = self.st.lock();
        st.rules = list;
        st.file_time = time;
        self.version.fetch_add(1, Ordering::Relaxed);
    }

    // Файл правили руками — перечитать (проверка не чаще раза в 5 с)
    fn check_file(&self) {
        let changed = {
            let mut st = self.st.lock();
            if Instant::now() < st.next_check {
                return;
            }
            st.next_check = Instant::now() + std::time::Duration::from_secs(5);
            std::fs::metadata(&self.path).and_then(|m| m.modified()).ok() != st.file_time
        };
        if changed {
            self.load();
        }
    }

    fn save(&self, st: &mut State) {
        self.version.fetch_add(1, Ordering::Relaxed);
        let mut s = String::from("# MonoServer: заблокированные адреса. Строка: адрес или подсеть [время добавления] [# заметка]\n");
        for r in &st.rules {
            s += &format!("{} {}{}\n", r.text, r.added, if r.note.is_empty() { String::new() } else { format!(" # {}", r.note) });
        }
        let tmp = self.path.with_extension("txt.tmp");
        match std::fs::write(&tmp, s).and_then(|_| std::fs::rename(&tmp, &self.path)) {
            Ok(_) => st.file_time = std::fs::metadata(&self.path).and_then(|m| m.modified()).ok(),
            Err(e) => self.log.add(&format!("блокировка: не записать {}: {}", self.path.display(), e)),
        }
    }

    // ==================== недавние клиенты ====================

    /// Запрос с адреса: who — кто вошёл (или пусто), what — метод и путь
    pub fn saw(&self, ip: &str, who: &str, what: &str) {
        if ip.is_empty() || ip == "?" {
            return;
        }
        let now = log::unix_now();
        let mut seen = self.seen.lock();
        if !seen.contains_key(ip) && seen.len() >= MAX_SEEN {
            let mut v: Vec<(i64, String)> = seen.values().map(|c| (c.last, c.ip.clone())).collect();
            v.sort();
            for (_, k) in v.into_iter().take(MAX_SEEN / 5) {
                seen.remove(&k);
            }
        }
        let c = seen.entry(ip.to_string()).or_insert_with(|| Client { ip: ip.to_string(), who: String::new(), what: String::new(), first: now, last: now, count: 0 });
        c.last = now;
        c.count += 1;
        if !who.is_empty() {
            c.who = who.to_string();
        }
        if !what.is_empty() {
            c.what = if what.chars().count() > 80 { what.chars().take(80).collect::<String>() + "…" } else { what.to_string() };
        }
    }

    pub fn seen(&self) -> Vec<Client> {
        let mut v: Vec<Client> = self.seen.lock().values().cloned().collect();
        v.sort_by(|a, b| b.last.cmp(&a.last));
        v
    }
}
