// База MonoServer (Accounts.cs): пользователи, сессии веб-интерфейса, торренты
// каждого пользователя, трафик, доступ и балансировка. Всё в памяти, на диск —
// monoserver.json целиком (как JsonAccountsStore на Tizen): изменения — через
// секунду, трафик — раз в 15 с. Прежняя база LiteDB (monoserver.db) переносится
// один раз, когда monoserver.json ещё нет (litedb.rs).
//
// Пользователь admin — служебный, для веб-интерфейса; пароля сначала нет: при
// запуске в журнал и в setup-code.txt пишется код первого входа. Остальные — для
// потоков и API: Basic, Bearer, cookie, ?token=.
use crate::json::{self, Obj, W};
use crate::litedb;
use crate::log::{self, Log};
use crate::views::Views;
use parking_lot::Mutex;
use ring::rand::SecureRandom;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;

pub const ADMIN: &str = "admin";
const PASSWORD_ITERATIONS: u32 = 20000;
const SESSION_DAYS: i64 = 30;
const KEEP_TRAFFIC_DAYS: i64 = 400;
pub const ACCESS_VERSION: i64 = 2;
const TOTAL_DAY: &str = "total";

// ==================== данные ====================

#[derive(Clone, Default)]
pub struct UserTorrent {
    pub hash: String,
    pub link: String,
    pub title: String,
    pub data: String,
    pub category: String,
    pub timestamp: i64,
    pub tmdb_id: i64,
    pub seasons: Vec<i64>,
}

/// Торрент движка — что нужно, чтобы записать его в список пользователя
pub struct TorrentRef {
    pub hash: String,
    pub link: String,
    pub title: String,
    pub category: String,
    pub tmdb_id: i64,
    pub seasons: Vec<i64>,
}

#[derive(Default)]
pub struct Traffic {
    pub total: i64,
    /// «yyyy-MM-dd» (UTC) → байт
    pub days: BTreeMap<String, i64>,
    dirty: bool,
}

impl Traffic {
    fn add(&mut self, day: &str, n: i64) {
        self.total += n;
        *self.days.entry(day.to_string()).or_insert(0) += n;
        self.dirty = true;
    }
    pub fn since(&self, day: &str) -> i64 {
        self.days.range(day.to_string()..).map(|x| *x.1).sum()
    }
    pub fn on(&self, day: &str) -> i64 {
        self.days.get(day).copied().unwrap_or(0)
    }
    fn prune(&mut self, before: &str) {
        self.days = self.days.split_off(before);
    }
}

pub struct User {
    pub login: String,
    pub role: String,
    salt: String,
    hash: String,
    iterations: u32,
    pub blocked: bool,
    pub expires: i64,
    pub created: i64,
    pub note: String,
    pub token: String,
    pub stamp: i64,
    pub torrents: HashMap<String, UserTorrent>,
    /// Остаются и без торрента в списке: добавят снова — отметки на месте
    pub views: Views,
    pub traffic: Traffic,
}

impl User {
    pub fn is_admin(&self) -> bool {
        self.role == "admin"
    }
    pub fn has_password(&self) -> bool {
        !self.hash.is_empty()
    }
    pub fn expired(&self) -> bool {
        self.expires > 0 && self.expires <= log::unix_now()
    }
    /// None — можно; иначе почему нельзя
    pub fn denied(&self) -> Option<&'static str> {
        if self.blocked {
            return Some("учётная запись заблокирована");
        }
        if self.expired() {
            return Some("срок доступа истёк");
        }
        None
    }
    fn who(&self) -> Who {
        Who { login: self.login.clone(), admin: self.is_admin(), token: self.token.clone(), stamp: self.stamp, created: self.created }
    }
}

/// Пользователь для запроса: снимок того, что нужно Caller
#[derive(Clone)]
pub struct Who {
    pub login: String,
    pub admin: bool,
    pub token: String,
    pub stamp: i64,
    pub created: i64,
}

pub struct Session {
    pub token: String,
    pub login: String,
    pub ip: String,
    pub created: i64,
    pub expires: i64,
}

#[derive(Clone)]
pub struct NodeConfig {
    pub id: String,
    pub name: String,
    pub url: String,
    pub key: String,
    pub max: i64,
    pub enabled: bool,
}

#[derive(Default)]
struct State {
    users: HashMap<String, User>,
    sessions: HashMap<String, Session>,
    http_out: Traffic,
    bt_down: Traffic,
    bt_up: Traffic,
    /// Зрители, которых мастер прислал на этот узел: логин (строчными) → (логин, трафик)
    remote: BTreeMap<String, (String, Traffic)>,
    /// Пришло с узлов (мастер): узел → логин строчными → (логин, сколько узел уже сообщал)
    node_seen: HashMap<String, HashMap<String, (String, i64)>>,
    node_seen_dirty: bool,
    require_auth: bool,
    lan_without_auth: bool,
    access_upgraded: bool,
    master_enabled: bool,
    local_max: i64,
    nodes: Vec<NodeConfig>,
    node_key: String,
    setup_code: Option<String>,
    setup_fails: i32,
    pruned_day: String,
}

impl State {
    fn user(&self, login: &str) -> Option<&User> {
        self.users.get(&login.to_lowercase())
    }
    fn user_mut(&mut self, login: &str) -> Option<&mut User> {
        self.users.get_mut(&login.to_lowercase())
    }
    fn needs_setup(&self) -> bool {
        self.user(ADMIN).is_none_or(|a| !a.has_password())
    }
    fn clear(&mut self) {
        let keep = (self.lan_without_auth, self.local_max);
        *self = State::default();
        self.lan_without_auth = keep.0;
        self.local_max = keep.1;
    }
    /// Пользователи по порядку создания — как в файле
    fn users_by_created(&self) -> Vec<&User> {
        let mut v: Vec<&User> = self.users.values().collect();
        v.sort_by(|a, b| a.created.cmp(&b.created).then_with(|| a.login.to_lowercase().cmp(&b.login.to_lowercase())));
        v
    }
    fn counter(&mut self, scope: &str) -> Option<&mut Traffic> {
        match scope {
            "http" => return Some(&mut self.http_out),
            "bt_down" => return Some(&mut self.bt_down),
            "bt_up" => return Some(&mut self.bt_up),
            _ => {}
        }
        if let Some(login) = scope.strip_prefix("u:") {
            return self.user_mut(login).map(|u| &mut u.traffic);
        }
        if let Some(login) = scope.strip_prefix("r:") {
            let e = self.remote.entry(login.to_lowercase()).or_insert_with(|| (login.to_string(), Traffic::default()));
            return Some(&mut e.1);
        }
        None
    }
    fn add_loaded_user(&mut self, mut u: User) {
        if u.login.is_empty() {
            return;
        }
        if u.iterations == 0 {
            u.iterations = PASSWORD_ITERATIONS;
        }
        if u.token.is_empty() {
            u.token = random_hex(16);
        }
        self.users.insert(u.login.to_lowercase(), u);
    }
    fn add_loaded_session(&mut self, s: Session, now: i64) {
        if !s.token.is_empty() && s.expires > now && self.user(&s.login).is_some() {
            self.sessions.insert(s.token.clone(), s);
        }
    }
    fn add_loaded_node_seen(&mut self, node: &str, login: &str, bytes: i64) {
        self.node_seen.entry(node.to_string()).or_default().insert(login.to_lowercase(), (login.to_string(), bytes));
    }
    fn end_sessions_of(&mut self, login: &str) {
        let l = login.to_lowercase();
        self.sessions.retain(|_, s| s.login.to_lowercase() != l);
    }
}

// ==================== вспомогательное ====================

pub fn random_bytes(n: usize) -> Vec<u8> {
    let mut b = vec![0u8; n];
    if ring::rand::SystemRandom::new().fill(&mut b).is_err() {
        // Без системного генератора — хоть что-то неповторяющееся
        let mut x = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(1) | 1;
        for v in b.iter_mut() {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *v = (x >> 24) as u8;
        }
    }
    b
}

pub fn random_hex(n: usize) -> String {
    hex(&random_bytes(n))
}

pub fn hex(b: &[u8]) -> String {
    let mut s = String::with_capacity(b.len() * 2);
    for x in b {
        s.push_str(&format!("{:02x}", x));
    }
    s
}

fn from_hex(s: &str) -> Vec<u8> {
    (0..s.len() / 2).filter_map(|i| u8::from_str_radix(s.get(i * 2..i * 2 + 2)?, 16).ok()).collect()
}

/// Сравнение за одно и то же время — по нему не подобрать ключ
pub fn same_text(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for i in 0..a.len() {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

// PBKDF2 HMAC-SHA1, 32 байта — как Rfc2898DeriveBytes в C#-версии
fn hash_password(password: &str, salt: &str, iterations: u32) -> String {
    let mut out = [0u8; 32];
    ring::pbkdf2::derive(
        ring::pbkdf2::PBKDF2_HMAC_SHA1,
        NonZeroU32::new(iterations.max(1)).unwrap(),
        &from_hex(salt),
        password.as_bytes(),
        &mut out,
    );
    hex(&out)
}

/// Подпись перенаправления мастера: HMAC-SHA256 ключом узла от «ms1|логин|срок»
pub fn sign(key: &str, login: &str, exp: i64) -> String {
    let k = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, key.as_bytes());
    hex(ring::hmac::sign(&k, format!("ms1|{}|{}", login, exp).as_bytes()).as_ref())
}

pub fn check_password(p: Option<&str>) -> Option<&'static str> {
    let n = p.map(|p| p.encode_utf16().count()).unwrap_or(0);
    if n < 6 {
        return Some("пароль — не короче 6 символов");
    }
    if n > 200 {
        return Some("слишком длинный пароль");
    }
    None
}

pub fn check_login(login: &str) -> Option<&'static str> {
    if login.is_empty() {
        return Some("нужен логин");
    }
    if login.encode_utf16().count() > 64 {
        return Some("логин — не длиннее 64 символов");
    }
    if !login.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '-' || c == '.') {
        return Some("логин — буквы, цифры, «_», «-», «.»");
    }
    None
}

// Дни от эпохи ↔ дата (Howard Hinnant)
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + if m <= 2 { 1 } else { 0 }, m, d)
}

fn day_string(unix: i64) -> String {
    let (y, m, d) = civil_from_days(unix.div_euclid(86400));
    format!("{:04}-{:02}-{:02}", y, m, d)
}

pub fn today() -> String {
    day_string(log::unix_now())
}

pub fn day_ago(days: i64) -> String {
    day_string(log::unix_now() - days * 86400)
}

// DateTimeOffset.AddMonths: число месяца — не больше последнего дня нового месяца
fn add_months(t: i64, n: i64) -> i64 {
    let (days, rem) = (t.div_euclid(86400), t.rem_euclid(86400));
    let (y, m, d) = civil_from_days(days);
    let total = y * 12 + (m - 1) + n;
    let (ny, nm) = (total.div_euclid(12), total.rem_euclid(12) + 1);
    let last = days_from_civil(if nm == 12 { ny + 1 } else { ny }, if nm == 12 { 1 } else { nm + 1 }, 1) - days_from_civil(ny, nm, 1);
    days_from_civil(ny, nm, d.min(last)) * 86400 + rem
}

/// Срок: period — days | months | forever, от from (unix) или от сейчас
pub fn expiry_from(from: i64, period: &str, amount: i64) -> i64 {
    if period == "forever" || amount <= 0 {
        return 0;
    }
    let start = from.max(log::unix_now());
    if period == "months" {
        add_months(start, amount.min(1200))
    } else {
        start + amount.min(36500) * 86400
    }
}

fn s(o: &Obj, k: &str) -> String {
    json::get_str(o, k).unwrap_or_default()
}

fn n(o: &Obj, k: &str) -> i64 {
    json::get_num(o, k).unwrap_or(0)
}

fn obj<'a>(o: &'a Obj, k: &str) -> Option<&'a Obj> {
    o.get(k).and_then(|v| v.as_object())
}

fn arr<'a>(o: &'a Obj, k: &str) -> impl Iterator<Item = &'a Obj> {
    o.get(k).and_then(|v| v.as_array()).into_iter().flatten().filter_map(|v| v.as_object())
}

// ==================== база ====================

pub struct Accounts {
    dir: PathBuf,
    path: PathBuf,
    log: Log,
    st: Mutex<State>,
    dirty: AtomicBool,
    kick: tokio::sync::Notify,
    file_lock: Mutex<()>,
    stamp_seq: AtomicI64,
}

impl Accounts {
    pub fn new(dir: PathBuf, log: Log) -> Arc<Accounts> {
        let st = State { lan_without_auth: true, local_max: 5, ..Default::default() };
        Arc::new(Accounts {
            path: dir.join("monoserver.json"),
            dir,
            log,
            st: Mutex::new(st),
            dirty: AtomicBool::new(false),
            kick: tokio::sync::Notify::new(),
            file_lock: Mutex::new(()),
            stamp_seq: AtomicI64::new(0),
        })
    }

    fn changed(&self) {
        self.dirty.store(true, Ordering::Relaxed);
        self.kick.notify_one();
    }

    fn new_user(login: &str, role: &str) -> User {
        let now = log::unix_now();
        User {
            login: login.to_string(),
            role: role.to_string(),
            salt: String::new(),
            hash: String::new(),
            iterations: PASSWORD_ITERATIONS,
            blocked: false,
            expires: 0,
            created: now,
            note: String::new(),
            token: random_hex(16),
            stamp: now,
            torrents: HashMap::new(),
            views: Views::default(),
            traffic: Traffic::default(),
        }
    }

    fn set_password(&self, u: &mut User, password: &str) {
        u.salt = random_hex(16);
        u.iterations = PASSWORD_ITERATIONS;
        u.hash = hash_password(password, &u.salt, u.iterations);
        u.stamp = log::unix_now() + self.stamp_seq.fetch_add(1, Ordering::Relaxed) + 1;
    }

    /// Прочитать базу; admin без пароля — если его нет. Изменения — на диск в фоне
    pub fn load(self: &Arc<Self>) {
        let json_exists = self.path.exists() || self.path.with_extension("json.bak").exists();
        let mut imported = false;
        {
            let mut st = self.st.lock();
            if json_exists {
                self.read_json_files(&mut st);
            } else if self.dir.join("monoserver.db").exists() {
                imported = self.import_litedb(&mut st);
            }
            if st.user(ADMIN).is_none() {
                st.users.insert(ADMIN.into(), Self::new_user(ADMIN, "admin"));
            }
            let admin = st.user_mut(ADMIN).unwrap();
            admin.role = "admin".into();
            admin.blocked = false;
            admin.expires = 0;
            if st.node_key.is_empty() {
                st.node_key = random_hex(16);
                imported = true;
            }
            if st.access_upgraded {
                imported = true;
                self.log.add("доступ: «домашняя сеть — без входа» включена после обновления (снять можно в «Пользователи → Доступ»)");
            }
        }
        if imported || !self.path.exists() {
            self.dirty.store(true, Ordering::Relaxed);
            self.save();
        }
        self.new_setup_code();
        let me = self.clone();
        tokio::spawn(async move {
            loop {
                me.kick.notified().await;
                tokio::time::sleep(Duration::from_secs(1)).await;
                if me.dirty.load(Ordering::Relaxed) {
                    me.save();
                }
            }
        });
        let me = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(15)).await;
                me.flush();
            }
        });
    }

    fn read_json_files(&self, st: &mut State) {
        let bak = self.path.with_extension("json.bak");
        let mut first: Option<String> = None;
        for f in [&self.path, &bak] {
            if !f.exists() {
                continue;
            }
            let parsed = std::fs::read_to_string(f).map_err(|e| e.to_string()).and_then(|t| json::parse_obj(&t));
            match parsed {
                Ok(root) => {
                    st.clear();
                    Self::read_json(st, &root);
                    if *f != self.path {
                        self.log.add("monoserver.json: основной файл не прочитался — взята копия monoserver.json.bak");
                    }
                    return;
                }
                Err(e) => {
                    self.log.add(&format!("monoserver.json: {} не прочитался — {}", f.file_name().unwrap_or_default().to_string_lossy(), e));
                    first.get_or_insert(e);
                }
            }
        }
        if first.is_some() {
            let (y, mo, d, h, mi, s) = log::local(std::time::SystemTime::now());
            let bad = self.dir.join(format!("monoserver.json.{:04}{:02}{:02}-{:02}{:02}{:02}.bad", y, mo, d, h, mi, s));
            let _ = std::fs::rename(&self.path, bad);
            st.clear();
            self.log.add("monoserver.json: начинаю новую базу");
        }
    }

    fn read_traffic(t: &mut Traffic, o: Option<&Obj>) {
        let Some(o) = o else { return };
        t.total = n(o, "total");
        if let Some(days) = obj(o, "days") {
            for k in days.keys() {
                t.days.insert(k.clone(), n(days, k));
            }
        }
    }

    fn read_json(st: &mut State, root: &Obj) {
        for o in arr(root, "users") {
            let mut u = User {
                login: s(o, "login"),
                role: if s(o, "role") == "admin" { "admin".into() } else { "user".into() },
                salt: s(o, "salt"),
                hash: s(o, "hash"),
                iterations: n(o, "iterations").clamp(0, u32::MAX as i64) as u32,
                blocked: json::get_bool(o, "blocked").unwrap_or(false),
                expires: n(o, "expires"),
                created: n(o, "created"),
                note: s(o, "note"),
                token: s(o, "token"),
                stamp: n(o, "stamp"),
                torrents: HashMap::new(),
                views: Views::default(),
                traffic: Traffic::default(),
            };
            for t in arr(o, "torrents") {
                let rec = UserTorrent {
                    hash: s(t, "hash").to_lowercase(),
                    link: s(t, "link"),
                    title: s(t, "title"),
                    data: s(t, "data"),
                    category: s(t, "category"),
                    timestamp: n(t, "timestamp"),
                    tmdb_id: n(t, "tmdb_id"),
                    seasons: json::seasons(t.get("seasons")).unwrap_or_default(),
                };
                if !rec.hash.is_empty() {
                    u.torrents.insert(rec.hash.clone(), rec);
                }
            }
            for v in arr(o, "viewed") {
                u.views.read(v);
            }
            Self::read_traffic(&mut u.traffic, obj(o, "traffic"));
            st.add_loaded_user(u);
        }
        let now = log::unix_now();
        for o in arr(root, "sessions") {
            st.add_loaded_session(Session { token: s(o, "token"), login: s(o, "login"), ip: s(o, "ip"), created: n(o, "created"), expires: n(o, "expires") }, now);
        }
        if let Some(traffic) = obj(root, "traffic") {
            for (k, v) in traffic {
                if let Some(c) = st.counter(k) {
                    Self::read_traffic(c, v.as_object());
                }
            }
        }
        if let Some(seen) = obj(root, "node_seen") {
            for (node, per) in seen {
                if let Some(per) = per.as_object() {
                    for login in per.keys() {
                        st.add_loaded_node_seen(node, login, n(per, login));
                    }
                }
            }
        }
        if let Some(a) = obj(root, "access") {
            Self::read_access(st, a);
        }
        if let Some(m) = obj(root, "master") {
            Self::read_master(st, m);
        }
        if let Some(nd) = obj(root, "node") {
            st.node_key = s(nd, "key");
        }
    }

    fn read_access(st: &mut State, a: &Obj) {
        st.require_auth = json::get_bool(a, "require_auth").unwrap_or(false);
        // Запись до 1.0.32 (без версии) — галочку включить один раз
        if n(a, "version") >= ACCESS_VERSION {
            st.lan_without_auth = json::get_bool(a, "lan_without_auth").unwrap_or(true);
        } else {
            st.lan_without_auth = true;
            st.access_upgraded = !json::get_bool(a, "lan_without_auth").unwrap_or(true);
        }
    }

    fn read_master(st: &mut State, m: &Obj) {
        st.master_enabled = json::get_bool(m, "enabled").unwrap_or(false);
        st.local_max = json::get_num(m, "local_max").unwrap_or(5).clamp(0, 10000);
        for nd in arr(m, "nodes") {
            st.nodes.push(NodeConfig {
                id: s(nd, "id"),
                name: s(nd, "name"),
                url: s(nd, "url"),
                key: s(nd, "key"),
                max: json::get_num(nd, "max").unwrap_or(5),
                enabled: json::get_bool(nd, "enabled").unwrap_or(true),
            });
        }
    }

    /// Разовый перенос из monoserver.db (LiteDB) — как LiteDbAccountsStore.Read
    fn import_litedb(&self, st: &mut State) -> bool {
        let docs = match litedb::read(&self.dir.join("monoserver.db")) {
            Ok(d) => d,
            Err(e) => {
                self.log.add(&format!("monoserver.db (LiteDB) не прочиталась — {}; начинаю новую базу, файл не трогаю", e));
                return false;
            }
        };
        fn coll<'a>(docs: &'a [(String, Obj)], c: &'a str) -> impl Iterator<Item = &'a Obj> + 'a {
            docs.iter().filter(move |d| d.0 == c).map(|d| &d.1)
        }
        let get = |c: &'static str| coll(&docs, c);
        for d in get("users") {
            st.add_loaded_user(User {
                login: s(d, "login"),
                role: if s(d, "role") == "admin" { "admin".into() } else { "user".into() },
                salt: s(d, "salt"),
                hash: s(d, "hash"),
                iterations: n(d, "iterations").clamp(0, u32::MAX as i64) as u32,
                blocked: json::get_bool(d, "blocked").unwrap_or(false),
                expires: n(d, "expires"),
                created: n(d, "created"),
                note: s(d, "note"),
                token: s(d, "token"),
                stamp: n(d, "stamp"),
                torrents: HashMap::new(),
                views: Views::default(),
                traffic: Traffic::default(),
            });
        }
        let mut torrents = 0;
        for d in get("torrents") {
            let Some(u) = st.user_mut(&s(d, "login")) else { continue };
            let t = UserTorrent {
                hash: s(d, "hash").to_lowercase(),
                link: s(d, "link"),
                title: s(d, "title"),
                data: s(d, "data"),
                category: s(d, "category"),
                timestamp: n(d, "timestamp"),
                tmdb_id: n(d, "tmdb_id"),
                seasons: d.get("seasons").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|x| x.as_f64()).map(|x| x as i64).collect()).unwrap_or_default(),
            };
            if !t.hash.is_empty() {
                u.torrents.insert(t.hash.clone(), t);
                torrents += 1;
            }
        }
        let now = log::unix_now();
        for d in get("sessions") {
            st.add_loaded_session(Session { token: s(d, "_id"), login: s(d, "login"), ip: s(d, "ip"), created: n(d, "created"), expires: n(d, "expires") }, now);
        }
        for d in get("traffic") {
            let (day, bytes) = (s(d, "day"), n(d, "bytes"));
            if let Some(c) = st.counter(&s(d, "scope")) {
                if day == TOTAL_DAY {
                    c.total = bytes;
                } else {
                    c.days.insert(day, bytes);
                }
            }
        }
        for d in get("node_seen") {
            st.add_loaded_node_seen(&s(d, "node"), &s(d, "login"), n(d, "bytes"));
        }
        for d in get("config") {
            match s(d, "_id").as_str() {
                "access" => Self::read_access(st, d),
                "master" => Self::read_master(st, d),
                "node" => st.node_key = s(d, "key"),
                _ => {}
            }
        }
        self.log.add(&format!(
            "база пользователей перенесена из monoserver.db (LiteDB) в monoserver.json: пользователей {}, торрентов в списках {}",
            st.users.len(),
            torrents
        ));
        true
    }

    fn write_counter(w: &mut W, t: &mut Traffic) {
        w.obj().pi("total", t.total).key("days").obj();
        for (k, v) in &t.days {
            w.pi(k, *v);
        }
        w.end_obj().end_obj();
        t.dirty = false;
    }

    fn serialize(st: &mut State) -> String {
        let mut w = W::new();
        w.obj().pi("version", 1).key("users").arr();
        let mut logins: Vec<(i64, String)> = st.users.iter().map(|(k, u)| (u.created, k.clone())).collect();
        logins.sort();
        for (_, k) in logins {
            let u = st.users.get_mut(&k).unwrap();
            w.obj()
                .ps("login", &u.login)
                .ps("role", &u.role)
                .ps("salt", &u.salt)
                .ps("hash", &u.hash)
                .pi("iterations", u.iterations as i64)
                .pb("blocked", u.blocked)
                .pi("expires", u.expires)
                .pi("created", u.created)
                .ps("note", &u.note)
                .ps("token", &u.token)
                .pi("stamp", u.stamp);
            w.key("torrents").arr();
            let mut ts: Vec<&UserTorrent> = u.torrents.values().collect();
            ts.sort_by_key(|t| t.timestamp);
            for t in ts {
                w.obj()
                    .ps("hash", &t.hash)
                    .ps("link", &t.link)
                    .ps("title", &t.title)
                    .ps("data", &t.data)
                    .ps("category", &t.category)
                    .pi("timestamp", t.timestamp)
                    .pi("tmdb_id", t.tmdb_id)
                    .key("seasons")
                    .arr();
                for s in &t.seasons {
                    w.int(*s);
                }
                w.end_arr().end_obj();
            }
            w.end_arr();
            w.key("viewed");
            u.views.write(&mut w, "");
            u.views.dirty = false;
            w.key("traffic");
            Self::write_counter(&mut w, &mut u.traffic);
            w.end_obj();
        }
        w.end_arr();
        w.key("sessions").arr();
        for x in st.sessions.values() {
            w.obj().ps("token", &x.token).ps("login", &x.login).ps("ip", &x.ip).pi("created", x.created).pi("expires", x.expires).end_obj();
        }
        w.end_arr();
        w.key("traffic").obj();
        w.key("http");
        Self::write_counter(&mut w, &mut st.http_out);
        w.key("bt_down");
        Self::write_counter(&mut w, &mut st.bt_down);
        w.key("bt_up");
        Self::write_counter(&mut w, &mut st.bt_up);
        for (login, t) in st.remote.values_mut() {
            w.key(&format!("r:{}", login));
            Self::write_counter(&mut w, t);
        }
        w.end_obj();
        w.key("node_seen").obj();
        for (node, per) in &st.node_seen {
            w.key(node).obj();
            for (login, bytes) in per.values() {
                w.pi(login, *bytes);
            }
            w.end_obj();
        }
        w.end_obj();
        st.node_seen_dirty = false;
        w.key("access").obj().pi("version", ACCESS_VERSION).pb("require_auth", st.require_auth).pb("lan_without_auth", st.lan_without_auth).end_obj();
        w.key("master").obj().pb("enabled", st.master_enabled).pi("local_max", st.local_max).key("nodes").arr();
        for nd in &st.nodes {
            w.obj().ps("id", &nd.id).ps("name", &nd.name).ps("url", &nd.url).ps("key", &nd.key).pi("max", nd.max).pb("enabled", nd.enabled).end_obj();
        }
        w.end_arr().end_obj();
        w.key("node").obj().ps("key", &st.node_key).end_obj();
        w.end_obj().done()
    }

    /// Файл целиком: во временный и подменой, прежний — копией .bak
    fn save(&self) {
        let text = {
            let mut st = self.st.lock();
            self.dirty.store(false, Ordering::Relaxed);
            Self::serialize(&mut st)
        };
        let _g = self.file_lock.lock();
        let tmp = self.path.with_extension("json.tmp");
        let bak = self.path.with_extension("json.bak");
        let r = std::fs::write(&tmp, text).and_then(|_| {
            if self.path.exists() {
                std::fs::rename(&self.path, &bak)?;
            }
            std::fs::rename(&tmp, &self.path)
        });
        if let Err(e) = r {
            self.dirty.store(true, Ordering::Relaxed);
            self.log.add(&format!("monoserver.json: не записался — {}", e));
        }
    }

    /// Трафик и отметки просмотра — на диск раз в 15 с (и при остановке); раз в сутки — чистка старого
    pub fn flush(&self) {
        {
            let mut st = self.st.lock();
            let traffic = st.http_out.dirty
                || st.bt_down.dirty
                || st.bt_up.dirty
                || st.node_seen_dirty
                || st.users.values().any(|u| u.traffic.dirty || u.views.dirty)
                || st.remote.values().any(|r| r.1.dirty);
            if traffic {
                self.dirty.store(true, Ordering::Relaxed);
            }
            let today = today();
            if st.pruned_day != today {
                st.pruned_day = today;
                let now = log::unix_now();
                st.sessions.retain(|_, x| x.expires > now);
                let before = day_ago(KEEP_TRAFFIC_DAYS);
                for u in st.users.values_mut() {
                    u.traffic.prune(&before);
                }
                for r in st.remote.values_mut() {
                    r.1.prune(&before);
                }
                st.http_out.prune(&before);
                st.bt_down.prune(&before);
                st.bt_up.prune(&before);
                self.dirty.store(true, Ordering::Relaxed);
            }
        }
        if self.dirty.load(Ordering::Relaxed) {
            self.save();
        }
    }

    pub fn close(&self) {
        self.flush();
    }

    // ==================== вход ====================

    /// Логин и пароль → пользователь (не проверяя блокировку и срок)
    pub fn verify(&self, login: &str, password: &str) -> Option<Who> {
        let (salt, hash, iter, who) = {
            let st = self.st.lock();
            let u = st.user(login).filter(|u| u.has_password())?;
            (u.salt.clone(), u.hash.clone(), u.iterations, u.who())
        };
        same_text(&hash_password(password, &salt, iter), &hash).then_some(who)
    }

    /// Ключ пользователя (?token=) или сессия
    pub fn by_token(&self, token: &str) -> Option<Who> {
        if token.is_empty() {
            return None;
        }
        let st = self.st.lock();
        if let Some(u) = st.users.values().find(|u| same_text(&u.token, token)) {
            return Some(u.who());
        }
        let s = st.sessions.get(token).filter(|s| s.expires > log::unix_now())?;
        st.user(&s.login).map(|u| u.who())
    }

    pub fn by_session(&self, token: &str) -> Option<Who> {
        if token.is_empty() {
            return None;
        }
        let st = self.st.lock();
        let s = st.sessions.get(token).filter(|s| s.expires > log::unix_now())?;
        st.user(&s.login).map(|u| u.who())
    }

    pub fn get(&self, login: &str) -> Option<Who> {
        self.st.lock().user(login).map(|u| u.who())
    }

    pub fn admin(&self) -> Option<Who> {
        self.get(ADMIN)
    }

    /// Тот же пользователь, что при входе (не удалён, пароль и блокировка не менялись)
    pub fn current(&self, w: &Who) -> bool {
        self.st.lock().user(&w.login).is_some_and(|u| u.stamp == w.stamp && u.created == w.created && u.login == w.login)
    }

    pub fn denied(&self, login: &str) -> Option<&'static str> {
        self.st.lock().user(login).and_then(|u| u.denied())
    }

    // ==================== первый вход ====================

    pub fn needs_setup(&self) -> bool {
        self.st.lock().needs_setup()
    }

    /// Код первого входа, пока пароль admin не задан
    pub fn setup_code(&self) -> Option<String> {
        let st = self.st.lock();
        if st.needs_setup() { st.setup_code.clone() } else { None }
    }

    fn write_code_file(&self, code: Option<&str>) {
        let p = self.dir.join("setup-code.txt");
        let r = match code {
            Some(c) => std::fs::write(&p, format!("{}\n", c)),
            None if p.exists() => std::fs::remove_file(&p),
            None => Ok(()),
        };
        if let Err(e) = r {
            self.log.add(&format!("setup-code.txt: {}", e));
        }
    }

    fn new_setup_code(&self) {
        let code = {
            let mut st = self.st.lock();
            if !st.needs_setup() {
                st.setup_code = None;
                drop(st);
                self.write_code_file(None);
                return;
            }
            // 8 цифр, группами: его переписывают с экрана журнала
            let b = random_bytes(8);
            let mut c = String::new();
            for (i, x) in b.iter().enumerate() {
                if i == 4 {
                    c.push('-');
                }
                c.push((b'0' + x % 10) as char);
            }
            st.setup_code = Some(c.clone());
            st.setup_fails = 0;
            c
        };
        self.write_code_file(Some(&code));
        self.log.add(&format!("Первый вход в веб-интерфейс: код {} — введите его на странице службы и задайте пароль пользователя admin", code));
    }

    /// Код первого входа верен. Пять неверных подряд — новый код в журнале
    pub fn check_setup_code(&self, code: Option<&str>) -> bool {
        let renew = {
            let mut st = self.st.lock();
            let Some(want) = st.setup_code.clone().filter(|_| st.needs_setup()) else { return false };
            let got = code.unwrap_or("").replace(['-', ' '], "");
            if same_text(&want.replace('-', ""), got.trim()) {
                return true;
            }
            st.setup_fails += 1;
            st.setup_fails >= 5
        };
        if renew {
            self.new_setup_code();
        }
        false
    }

    pub fn complete_setup(&self, code: Option<&str>, password: Option<&str>) -> Option<&'static str> {
        if let Some(bad) = check_password(password) {
            return Some(bad);
        }
        if !self.check_setup_code(code) {
            return Some("неверный код — посмотрите журнал службы");
        }
        {
            let mut st = self.st.lock();
            if !st.needs_setup() {
                return Some("пароль уже задан");
            }
            let mut admin = st.users.remove(ADMIN).unwrap();
            self.set_password(&mut admin, password.unwrap_or(""));
            st.users.insert(ADMIN.into(), admin);
            st.setup_code = None;
        }
        self.write_code_file(None);
        self.changed();
        self.log.add("Пароль admin задан — веб-интерфейс открыт только с ним");
        None
    }

    // ==================== сессии ====================

    /// Новая сессия: (ключ, срок)
    pub fn new_session(&self, login: &str, ip: &str) -> (String, i64) {
        let now = log::unix_now();
        let s = Session { token: random_hex(32), login: login.to_string(), ip: ip.to_string(), created: now, expires: now + SESSION_DAYS * 86400 };
        let r = (s.token.clone(), s.expires);
        self.st.lock().sessions.insert(s.token.clone(), s);
        self.changed();
        r
    }

    pub fn end_session(&self, token: Option<&str>) {
        let Some(t) = token.filter(|t| !t.is_empty()) else { return };
        if self.st.lock().sessions.remove(t).is_some() {
            self.changed();
        }
    }

    // ==================== пользователи ====================

    pub fn create_user(&self, login: &str, password: Option<&str>, period: &str, amount: i64, note: Option<&str>) -> Option<String> {
        let login = login.trim();
        if let Some(bad) = check_login(login).or_else(|| check_password(password)) {
            return Some(bad.into());
        }
        {
            let mut st = self.st.lock();
            if st.user(login).is_some() {
                return Some(format!("пользователь «{}» уже есть", login));
            }
            let mut u = Self::new_user(login, "user");
            self.set_password(&mut u, password.unwrap_or(""));
            u.expires = expiry_from(0, period, amount);
            u.note = note.unwrap_or("").to_string();
            st.users.insert(login.to_lowercase(), u);
        }
        self.changed();
        self.log.add(&format!("пользователь {} создан", login));
        None
    }

    /// Изменить пользователя: password, blocked, note, period+amount (extend), new_token
    pub fn update_user(&self, login: &str, o: &Obj) -> Option<String> {
        let mut lines = Vec::new();
        {
            let mut st = self.st.lock();
            let key = login.to_lowercase();
            let Some(mut u) = st.users.remove(&key) else { return Some("нет такого пользователя".into()) };
            let r = (|| {
                if let Some(pass) = json::get_str(o, "password").filter(|p| !p.is_empty()) {
                    if let Some(bad) = check_password(Some(&pass)) {
                        return Some(bad.to_string());
                    }
                    self.set_password(&mut u, &pass);
                    st.end_sessions_of(&u.login);
                }
                if !u.is_admin() {
                    if let Some(b) = json::get_bool(o, "blocked").filter(|b| *b != u.blocked) {
                        u.blocked = b;
                        u.stamp += 1;
                        if b {
                            st.end_sessions_of(&u.login);
                        }
                        lines.push(format!("пользователь {}{}", u.login, if b { " заблокирован" } else { " разблокирован" }));
                    }
                    if let Some(period) = json::get_str(o, "period") {
                        let amount = json::get_num(o, "amount").unwrap_or(0);
                        let extend = json::get_bool(o, "extend").unwrap_or(false);
                        u.expires = expiry_from(if extend && u.expires > 0 { u.expires } else { 0 }, &period, amount);
                        u.stamp += 1;
                    }
                }
                if let Some(note) = json::get_str(o, "note") {
                    u.note = note;
                }
                if json::get_bool(o, "new_token") == Some(true) {
                    u.token = random_hex(16);
                    u.stamp += 1;
                }
                None
            })();
            st.users.insert(key, u);
            if r.is_some() {
                return r;
            }
        }
        for l in lines {
            self.log.add(&l);
        }
        self.changed();
        None
    }

    /// Удалить пользователя; его торренты — вызывающему
    pub fn delete_user(&self, login: &str) -> Result<Vec<String>, String> {
        let hashes = {
            let mut st = self.st.lock();
            let Some(u) = st.user(login) else { return Err("нет такого пользователя".into()) };
            if u.is_admin() {
                return Err("служебного admin удалить нельзя".into());
            }
            let u = st.users.remove(&login.to_lowercase()).unwrap();
            st.end_sessions_of(&u.login);
            self.log.add(&format!("пользователь {} удалён", u.login));
            u.torrents.into_keys().collect()
        };
        self.changed();
        Ok(hashes)
    }

    /// GET /api/users
    pub fn write_users(&self, w: &mut W, streams_of: impl Fn(&str) -> i64) {
        let (today, month) = (today(), day_ago(29));
        let st = self.st.lock();
        let mut list: Vec<&User> = st.users.values().collect();
        list.sort_by(|a, b| (!a.is_admin()).cmp(&!b.is_admin()).then_with(|| a.login.to_lowercase().cmp(&b.login.to_lowercase())));
        w.arr();
        for u in list {
            w.obj()
                .ps("login", &u.login)
                .ps("role", &u.role)
                .pb("blocked", u.blocked)
                .pi("expires", u.expires)
                .pb("expired", u.expired())
                .pi("created", u.created)
                .ps("note", &u.note)
                .ps("token", &u.token)
                .pb("has_password", u.has_password())
                .pi("torrents", u.torrents.len() as i64)
                .pi("traffic_today", u.traffic.on(&today))
                .pi("traffic_30d", u.traffic.since(&month))
                .pi("traffic_total", u.traffic.total)
                .pi("streams", streams_of(&u.login))
                .end_obj();
        }
        w.end_arr();
    }

    /// Пользователь для него самого (with_token — с ключом для ссылок)
    pub fn me(&self, login: &str, with_token: bool) -> Option<String> {
        let st = self.st.lock();
        let u = st.user(login)?;
        let mut w = W::new();
        w.obj().ps("login", &u.login).ps("role", &u.role).pi("expires", u.expires);
        if u.expires > 0 {
            w.pi("days_left", ((u.expires - log::unix_now() + 86399) / 86400).max(0));
        }
        w.pi("torrents", u.torrents.len() as i64)
            .pi("traffic_today", u.traffic.on(&today()))
            .pi("traffic_30d", u.traffic.since(&day_ago(29)))
            .pi("traffic_total", u.traffic.total);
        if with_token {
            w.ps("token", &u.token);
        }
        Some(w.end_obj().done())
    }

    /// Все логины (admin первым)
    pub fn logins(&self) -> Vec<String> {
        let st = self.st.lock();
        let mut v: Vec<&User> = st.users.values().collect();
        v.sort_by(|a, b| (!a.is_admin()).cmp(&!b.is_admin()).then_with(|| a.login.to_lowercase().cmp(&b.login.to_lowercase())));
        v.into_iter().map(|u| u.login.clone()).collect()
    }

    // ==================== торренты пользователей ====================

    pub fn own(&self, login: Option<&str>, hash: &str) -> Option<UserTorrent> {
        let st = self.st.lock();
        st.user(login?)?.torrents.get(&hash.to_lowercase()).cloned()
    }

    pub fn own_list(&self, login: &str) -> Vec<UserTorrent> {
        self.st.lock().user(login).map(|u| u.torrents.values().cloned().collect()).unwrap_or_default()
    }

    /// Записать торрент в список пользователя. tmdb 0 и seasons None — не трогать
    pub fn keep(&self, login: &str, e: &TorrentRef, title: Option<&str>, data: Option<&str>, category: Option<&str>, tmdb_id: i64, seasons: Option<Vec<i64>>) {
        {
            let mut st = self.st.lock();
            let Some(u) = st.user_mut(login) else { return };
            let t = u.torrents.entry(e.hash.clone()).or_insert_with(|| UserTorrent {
                hash: e.hash.clone(),
                timestamp: log::unix_now(),
                title: e.title.clone(),
                category: e.category.clone(),
                tmdb_id: e.tmdb_id,
                seasons: e.seasons.clone(),
                ..Default::default()
            });
            t.link = e.link.clone();
            if let Some(x) = title.filter(|x| !x.is_empty()) {
                t.title = x.to_string();
            }
            if let Some(x) = data.filter(|x| !x.is_empty()) {
                t.data = x.to_string();
            }
            if let Some(x) = category.filter(|x| !x.is_empty()) {
                t.category = x.to_string();
            }
            if tmdb_id > 0 {
                t.tmdb_id = tmdb_id;
            }
            if let Some(s) = seasons {
                t.seasons = s;
            }
        }
        self.changed();
    }

    /// Название/data/категория/TMDB в списке пользователя (None и 0 — не трогать)
    pub fn set_meta(&self, login: Option<&str>, hash: &str, title: Option<&str>, data: Option<&str>, category: Option<&str>, tmdb_id: i64, seasons: Option<Vec<i64>>) -> bool {
        {
            let mut st = self.st.lock();
            let Some(t) = login.and_then(|l| st.user_mut(l)).and_then(|u| u.torrents.get_mut(&hash.to_lowercase())) else { return false };
            if let Some(x) = title {
                t.title = x.to_string();
            }
            if let Some(x) = data {
                t.data = x.to_string();
            }
            if let Some(x) = category {
                t.category = x.to_string();
            }
            if tmdb_id > 0 {
                t.tmdb_id = tmdb_id;
            }
            if let Some(s) = seasons {
                t.seasons = s;
            }
        }
        self.changed();
        true
    }

    pub fn forget(&self, login: &str, hash: &str) -> bool {
        let had = self.st.lock().user_mut(login).is_some_and(|u| u.torrents.remove(&hash.to_lowercase()).is_some());
        if had {
            self.changed();
        }
        had
    }

    /// Отметки просмотра пользователя
    pub fn views<R>(&self, login: &str, f: impl FnOnce(&mut Views) -> R) -> Option<R> {
        self.st.lock().user_mut(login).map(|u| f(&mut u.views))
    }

    /// Кто держит торрент в своём списке
    pub fn owners(&self, hash: &str) -> Vec<String> {
        let st = self.st.lock();
        st.users_by_created().into_iter().filter(|u| u.torrents.contains_key(hash)).map(|u| u.login.clone()).collect()
    }

    pub fn owners_all(&self) -> HashMap<String, Vec<String>> {
        let st = self.st.lock();
        let mut map: HashMap<String, Vec<String>> = HashMap::new();
        for u in st.users_by_created() {
            for h in u.torrents.keys() {
                map.entry(h.clone()).or_default().push(u.login.clone());
            }
        }
        map
    }

    // ==================== трафик ====================

    /// Отдано клиенту по HTTP: login — пользователь, remote — зритель от мастера
    pub fn add_http(&self, login: Option<&str>, remote: Option<&str>, bytes: i64) {
        if bytes <= 0 {
            return;
        }
        let day = today();
        let mut st = self.st.lock();
        st.http_out.add(&day, bytes);
        if let Some(r) = remote {
            if let Some(c) = st.counter(&format!("r:{}", r)) {
                c.add(&day, bytes);
            }
        } else if let Some(u) = login.and_then(|l| st.user_mut(l)) {
            u.traffic.add(&day, bytes);
        }
    }

    pub fn add_bt(&self, down: i64, up: i64) {
        if down <= 0 && up <= 0 {
            return;
        }
        let day = today();
        let mut st = self.st.lock();
        if down > 0 {
            st.bt_down.add(&day, down);
        }
        if up > 0 {
            st.bt_up.add(&day, up);
        }
    }

    /// Мастер: узел сообщил, сколько всего отдал каждому зрителю — разницу с
    /// прошлым разом добавляем пользователю (база узла начата заново — всё заново)
    pub fn add_from_node(&self, node: &str, totals: &[(String, i64)]) {
        let day = today();
        let mut st = self.st.lock();
        let mut add = Vec::new();
        {
            let seen = st.node_seen.entry(node.to_string()).or_default();
            for (login, total) in totals {
                let key = login.to_lowercase();
                let was = seen.get(&key).map(|x| x.1).unwrap_or(0);
                if *total == was {
                    continue;
                }
                let delta = if *total > was { total - was } else { *total };
                seen.insert(key, (login.clone(), *total));
                add.push((login.clone(), delta));
            }
        }
        if !add.is_empty() {
            st.node_seen_dirty = true;
        }
        for (login, delta) in add {
            if delta > 0 {
                if let Some(u) = st.user_mut(&login) {
                    u.traffic.add(&day, delta);
                }
            }
        }
    }

    pub fn remote_totals(&self) -> Vec<(String, i64)> {
        self.st.lock().remote.values().map(|r| (r.0.clone(), r.1.total)).collect()
    }

    pub fn http_total(&self) -> i64 {
        self.st.lock().http_out.total
    }

    /// Сводка трафика: сервер по дням и пользователи (для веб-интерфейса)
    pub fn write_traffic(&self, w: &mut W, days: i64) {
        let (today, month) = (today(), day_ago(29));
        let st = self.st.lock();
        w.obj().ps("today", &today).pi("days", days);
        w.key("server")
            .obj()
            .pi("http_total", st.http_out.total)
            .pi("http_today", st.http_out.on(&today))
            .pi("http_30d", st.http_out.since(&month))
            .pi("bt_down_total", st.bt_down.total)
            .pi("bt_down_today", st.bt_down.on(&today))
            .pi("bt_down_30d", st.bt_down.since(&month))
            .pi("bt_up_total", st.bt_up.total)
            .pi("bt_up_today", st.bt_up.on(&today))
            .pi("bt_up_30d", st.bt_up.since(&month));
        w.key("by_day").arr();
        for i in (0..days).rev() {
            let d = day_ago(i);
            w.obj().ps("day", &d).pi("http", st.http_out.on(&d)).pi("bt_down", st.bt_down.on(&d)).pi("bt_up", st.bt_up.on(&d)).end_obj();
        }
        w.end_arr().end_obj();
        w.key("users").arr();
        let mut users: Vec<&User> = st.users_by_created();
        users.sort_by(|a, b| b.traffic.total.cmp(&a.traffic.total));
        for u in users {
            w.obj().ps("login", &u.login).pi("total", u.traffic.total).pi("today", u.traffic.on(&today)).pi("d30", u.traffic.since(&month)).key("by_day").arr();
            for i in (0..days).rev() {
                w.int(u.traffic.on(&day_ago(i)));
            }
            w.end_arr().end_obj();
        }
        w.end_arr();
        w.key("remote").arr();
        let mut remote: Vec<&(String, Traffic)> = st.remote.values().collect();
        remote.sort_by(|a, b| b.1.total.cmp(&a.1.total));
        for (login, t) in remote {
            w.obj().ps("login", login).pi("total", t.total).pi("today", t.on(&today)).pi("d30", t.since(&month)).end_obj();
        }
        w.end_arr();
        w.end_obj();
    }

    // ==================== доступ и балансировка ====================

    pub fn require_auth(&self) -> bool {
        self.st.lock().require_auth
    }

    pub fn lan_without_auth(&self) -> bool {
        self.st.lock().lan_without_auth
    }

    pub fn set_access(&self, require_auth: Option<bool>, lan_without_auth: Option<bool>) {
        let (r, l) = {
            let mut st = self.st.lock();
            if let Some(v) = require_auth {
                st.require_auth = v;
            }
            if let Some(v) = lan_without_auth {
                st.lan_without_auth = v;
            }
            (st.require_auth, st.lan_without_auth)
        };
        self.changed();
        self.log.add(&format!(
            "доступ: {}{}",
            if r { "потоки и API — только со входом" } else { "потоки и API — без входа" },
            if l { ", домашняя сеть — без входа" } else { "" }
        ));
    }

    pub fn master_enabled(&self) -> bool {
        self.st.lock().master_enabled
    }

    pub fn local_max(&self) -> i64 {
        self.st.lock().local_max
    }

    pub fn node_key(&self) -> String {
        self.st.lock().node_key.clone()
    }

    pub fn node_list(&self) -> Vec<NodeConfig> {
        self.st.lock().nodes.clone()
    }

    pub fn set_master(&self, o: &Obj) -> Option<String> {
        let mut list: Option<Vec<NodeConfig>> = None;
        if let Some(Value::Array(nl)) = o.get("nodes") {
            let mut v = Vec::new();
            for nd in nl.iter().filter_map(|x| x.as_object()) {
                let mut url = s(nd, "url").trim().trim_end_matches('/').to_string();
                if url.is_empty() {
                    continue;
                }
                let low = url.to_lowercase();
                if !low.starts_with("http://") && !low.starts_with("https://") {
                    url = format!("http://{}", url);
                }
                let host = url.split_once("://").map(|x| x.1).unwrap_or("");
                if host.is_empty() || host.starts_with('/') || host.contains(' ') {
                    return Some(format!("неверный адрес узла: {}", url));
                }
                let key = s(nd, "key").trim().to_string();
                if key.is_empty() {
                    return Some(format!("у узла {} нет ключа", url));
                }
                let id = s(nd, "id");
                v.push(NodeConfig {
                    id: if id.is_empty() { random_hex(4) } else { id },
                    name: s(nd, "name").trim().to_string(),
                    url,
                    key,
                    max: json::get_num(nd, "max").unwrap_or(5).clamp(0, 10000),
                    enabled: json::get_bool(nd, "enabled").unwrap_or(true),
                });
            }
            list = Some(v);
        }
        {
            let mut st = self.st.lock();
            if let Some(e) = json::get_bool(o, "enabled") {
                st.master_enabled = e;
            }
            if let Some(m) = json::get_num(o, "local_max") {
                st.local_max = m.clamp(0, 10000);
            }
            if let Some(list) = list {
                let gone: Vec<String> = st.nodes.iter().filter(|x| !list.iter().any(|y| y.id == x.id)).map(|x| x.id.clone()).collect();
                for g in gone {
                    if st.node_seen.remove(&g).is_some() {
                        st.node_seen_dirty = true;
                    }
                }
                st.nodes = list;
            }
        }
        self.changed();
        None
    }

    pub fn new_node_key(&self) {
        self.st.lock().node_key = random_hex(16);
        self.changed();
        self.log.add("ключ узла заменён — мастеру нужен новый");
    }
}
