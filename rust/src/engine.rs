// Движок: торренты на rqbit, кэш в памяти (cache.rs), читатели и предзагрузка —
// как TorrEngine.cs у C#-версии (окно главного читателя, призраки 15 с,
// закрытие по простою, база db.json, метаданные в cache/metadata)
use crate::accounts::{TorrentRef, UserTorrent};
use crate::cache::{Bytes, CacheFactory, PieceCache, EVICT_SLACK};
use crate::file_order;
use crate::json::{self, W};
use crate::log::{self, Log};
use crate::poster;
use crate::settings::Settings;
use crate::trackers::TrackerList;
use librqbit::api::TorrentIdOrHash;
use librqbit::dht::{DhtPersistenceConfig, Id20};
use librqbit::limits::LimitsConfig;
use librqbit::storage::StorageFactoryExt;
use librqbit::{
    AddTorrent, AddTorrentOptions, FileStream, FileStreamOptions, ListenerMode, ListenerOptions, Magnet,
    ManagedTorrent, PeerConnectionOptions, PeerStatsFilter, PeerStatsFilterState, Session, SessionOptions,
};
use parking_lot::{Mutex, RwLock};
use std::collections::{HashMap, VecDeque};
use std::io::SeekFrom;
use std::net::SocketAddr;
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::pin::Pin;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, OnceLock};
use std::task::Poll;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncSeekExt, ReadBuf};
use tokio_util::sync::CancellationToken;

pub const SERVICE_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const RQBIT_VERSION: &str = "9.1.0";

pub fn echo_version() -> String {
    format!("MatriX.136 (MonoServer {})", SERVICE_VERSION)
}

// Ретрекеры, как у TorrServer: magnet с одними хэшами иначе ищет пиров только по DHT
const RETRACKERS: [&str; 8] = [
    "http://retracker.local/announce",
    "http://bt4.t-ru.org/ann?magnet",
    "http://retracker.mgts.by:80/announce",
    "udp://opentor.net:6969",
    "udp://tracker.opentrackr.org:1337/announce",
    "udp://open.stealth.si:80/announce",
    "udp://exodus.desync.com:6969/announce",
    "udp://tracker.torrent.eu.org:451/announce",
];
/// Сколько ждать запуска движка тому, кто пришёл раньше
const START_WAIT: Duration = Duration::from_secs(10);

const PRELOAD_KEEP_MS: i64 = 120000;
// Замер старта: «буфер готов» — столько подряд от места первого запроса
const BUFFER_BYTES: i64 = 8 << 20;
const SLOW_WAIT_MS: i64 = 2000;
/// Сколько живёт читатель после запроса, отданного до конца
pub const READER_LINGER_MS: i64 = 15000;
const PRELOAD_YIELD_MS: i64 = 10000;
// Запросов к одному пиру сразу — не больше (по 16 КБ; пир может назвать меньше)
const MAX_REQUESTS: usize = 500;
// Делить между пирами все куски окна: целый кусок (до 32 МБ) у одного медленного
// пира — место, на котором плеер потом встаёт
const SPLIT_PIECES: usize = 4096;
/// Начало и конец файла, которые не вытесняются, пока файл смотрят: не больше столько и
/// не больше 1/16 «Размера кэша» каждый — место они занимают в нём же
const EDGE_BYTES: i64 = 8 << 20;
/// Меньше окно вперёд не бывает, сколько бы зрителей его ни делило
const MIN_AHEAD: i64 = 4 << 20;
/// Через сколько прочитанных байт сдвигать окна
const WINDOW_STEP: i64 = 1 << 20;
/// Столько после перемотки старый запрос того же клиента считается брошенным
const STILL_READING_MS: i64 = 3000;
/// Сколько адресов помнить у закрытого торрента и у скольких торрентов — в памяти
const GOOD_PEERS: usize = 30;
const GOOD_PEERS_TORRENTS: usize = 20;
const TRIM_DELAY_MS: i64 = 1000;
/// От запуска: сеть поднята, разобранные настройки и сертификаты больше не нужны
const START_TRIM_DELAY_MS: i64 = 2000;
const LATE_TRIM_DELAY_MS: i64 = 8000;
const STAT_NAMES: [&str; 6] =
    ["Torrent added", "Torrent getting info", "Torrent preload", "Torrent working", "Torrent closed", "Torrent in db"];

#[derive(Clone)]
pub struct FileStat {
    /// с 1, в порядке путей — как у TorrServer
    pub id: i64,
    /// с названием торрента в начале, если файлов несколько
    pub path: String,
    pub length: i64,
    /// номер файла в rqbit; None — заполнитель BEP 47 или торрент не открыт
    pub fidx: Option<usize>,
    pub offset: u64,
}

#[derive(Clone, Default)]
struct Diag {
    first_peer_ms: i64,
    meta_ms: i64,
    first_read_ms: i64,
    first_byte_ms: i64,
    buffer_ms: i64,
    buffer_from: i64,
    buffer_need: i64,
    next_buffer_check_ms: i64,
    start_logged: bool,
    last_report_ms: i64,
}

impl Diag {
    fn reset(&mut self) {
        let last = self.last_report_ms;
        *self = Diag {
            first_peer_ms: -1,
            meta_ms: -1,
            first_read_ms: -1,
            first_byte_ms: -1,
            buffer_ms: -1,
            buffer_from: -1,
            ..Default::default()
        };
        self.last_report_ms = last;
    }
}

#[derive(Clone, Default)]
struct Window {
    primary: i64,
    primary_end: i64,
    secondary: Vec<i64>,
}

pub struct Reader {
    pub seq: i64,
    pub hash: String,
    pub file: FileStat,
    pub pos: AtomicI64,
    /// Размер куска торрента
    pl: i64,
    /// Когда снова отметить торрент читаемым и проверить буфер
    check_ms: AtomicI64,
    /// Дальше этого места (от начала файла) окно не качает: −1 — без предела
    pub limit: i64,
    pub preload: bool,
    /// Адрес клиента («» — свои: предзагрузка, заголовок): новый запрос того же
    /// клиента к тому же файлу — перемотка, старый окно больше не делит
    pub client: String,
    closed: AtomicBool,
    cancel: CancellationToken,
    opened_ms: i64,
    /// Когда последний раз отдал данные
    read_ms: AtomicI64,
    waited: AtomicBool,
    got_byte: AtomicBool,
    /// Призрак: запрос отдан до конца, а окно держится до этого времени; 0 — читает
    linger_until: AtomicI64,
    stream: Mutex<Option<FileStream>>,
}

impl Reader {
    fn shut(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.cancel.cancel();
        *self.stream.lock() = None;
    }
    pub fn position(&self) -> i64 {
        self.pos.load(Ordering::Relaxed)
    }
}

pub struct Entry {
    pub hash: String,
    pub link: String,
    pub title: String,
    pub poster: String,
    pub data: String,
    pub category: String,
    pub name: String,
    pub tmdb_id: i64,
    pub seasons: Vec<i64>,
    pub timestamp: i64,
    pub size: i64,
    pub in_db: bool,
    pub files: Vec<FileStat>,

    /// Открыт или открывается (Manager != null у C#)
    pub open: bool,
    gen: u64,
    handle: Option<Arc<ManagedTorrent>>,
    cache: Option<Arc<PieceCache>>,
    activation: Option<tokio::task::JoinHandle<()>>,
    pl: u32,
    readers: Vec<Arc<Reader>>,
    last_active_ms: i64,
    opened_ms: i64,
    keep_until_ms: i64,
    pub error: Option<String>,
    pub preloading: bool,
    pub preloaded_bytes: i64,
    pub preload_size: i64,
    preload_stop: i64,
    /// Чьи начало и конец закреплены и считались ли они в байтах
    pinned_file: Option<(usize, bool)>,
    window: Option<Window>,
    diag: Diag,
    gate: Arc<tokio::sync::Mutex<()>>,
}

impl Entry {
    fn new(hash: String) -> Entry {
        let mut diag = Diag::default();
        diag.reset();
        Entry {
            hash,
            link: String::new(),
            title: String::new(),
            poster: String::new(),
            data: String::new(),
            category: String::new(),
            name: String::new(),
            tmdb_id: 0,
            seasons: Vec::new(),
            timestamp: 0,
            size: 0,
            in_db: false,
            files: Vec::new(),
            open: false,
            gen: 0,
            handle: None,
            cache: None,
            activation: None,
            pl: 0,
            readers: Vec::new(),
            last_active_ms: 0,
            opened_ms: 0,
            keep_until_ms: 0,
            error: None,
            preloading: false,
            preloaded_bytes: 0,
            preload_size: 0,
            preload_stop: 0,
            pinned_file: None,
            window: None,
            diag,
            gate: Arc::new(tokio::sync::Mutex::new(())),
        }
    }
    pub fn has_info(&self) -> bool {
        self.handle.is_some() && self.files.iter().any(|f| f.fidx.is_some())
    }
}

/// Старты и перемотки по всем торрентам — последние 100 значений (/version → load)
#[derive(Default)]
pub struct LoadStats(Mutex<Vec<(String, VecDeque<i64>)>>);

impl LoadStats {
    pub fn add(&self, name: &str, ms: i64) {
        if ms < 0 {
            return;
        }
        let mut g = self.0.lock();
        let i = match g.iter().position(|x| x.0 == name) {
            Some(i) => i,
            None => {
                g.push((name.to_string(), VecDeque::new()));
                g.len() - 1
            }
        };
        let l = &mut g[i].1;
        l.push_back(ms);
        if l.len() > 100 {
            l.pop_front();
        }
    }
    pub fn write(&self, w: &mut W) {
        w.obj();
        for (k, v) in self.0.lock().iter() {
            let mut s: Vec<i64> = v.iter().copied().collect();
            if s.is_empty() {
                continue;
            }
            s.sort();
            let n = s.len();
            w.key(k).obj().pi("n", n as i64).pi("median", s[n / 2]).pi("p90", s[(n - 1).min(n * 9 / 10)]).pi("max", s[n - 1]).end_obj();
        }
        w.end_obj();
    }
}

pub enum AddError {
    Arg(String),
    Other(String),
}

impl From<anyhow::Error> for AddError {
    fn from(e: anyhow::Error) -> Self {
        AddError::Other(format!("{:#}", e))
    }
}

enum Source {
    Link,
    Bytes(bytes::Bytes),
}

pub struct Engine {
    pub log: Log,
    data_dir: PathBuf,
    meta_dir: PathBuf,
    db_path: PathBuf,
    settings_path: PathBuf,
    settings: RwLock<Settings>,
    st: Mutex<HashMap<String, Entry>>,
    session: OnceLock<Arc<Session>>,
    /// Порт пиров на деле: при занятом — не тот, что в настройках
    peers_port: OnceLock<u16>,
    factory: CacheFactory,
    trackers: OnceLock<Arc<TrackerList>>,
    clock: Instant,
    reader_seq: AtomicI64,
    pub load: LoadStats,
    pub started: Instant,
    start_error: Mutex<Option<String>>,
    trim_at: AtomicI64,
    /// Кто отдавал торренты, закрытые недавно: (хэш, адреса), последний закрытый — в конце
    good_peers: Mutex<VecDeque<(String, Vec<SocketAddr>)>>,
    /// У какого-то торрента появились метаданные — или уже не появятся
    info_changed: tokio::sync::Notify,
    late_trim_at: AtomicI64,
    http: reqwest::Client,
    /// Для скорости пиров в /cache: «хэш адрес» → (получено, отдано, когда)
    peer_rates: Mutex<HashMap<String, (u64, u64, Instant)>>,
}

fn hash_hex(id: &Id20) -> String {
    id.as_string().to_lowercase()
}

fn enc(s: &str) -> String {
    percent_encoding::utf8_percent_encode(s, percent_encoding::NON_ALPHANUMERIC).to_string()
}

fn build_magnet(hash: &str, name: Option<&str>, trackers: &[String]) -> String {
    let mut s = format!("magnet:?xt=urn:btih:{}", hash);
    if let Some(n) = name.filter(|n| !n.is_empty()) {
        s.push_str("&dn=");
        s.push_str(&enc(n));
    }
    for t in trackers {
        s.push_str("&tr=");
        s.push_str(&enc(t));
    }
    s
}

fn is_magnet(link: &str) -> bool {
    link.len() >= 7 && link[..7].eq_ignore_ascii_case("magnet:")
}

fn is_http(link: &str) -> bool {
    let l = link.to_ascii_lowercase();
    l.starts_with("http://") || l.starts_with("https://")
}

fn parse_hash(s: &str) -> Option<Id20> {
    let s = s.trim();
    match s.len() {
        40 => Id20::from_str(s).ok(),
        32 => Id20::from_str(&s.to_ascii_uppercase()).ok(),
        _ => None,
    }
}

/// Хэш из ссылки без сети (magnet или сам хэш); иначе None
pub fn hash_from_link(link: &str) -> Option<String> {
    let link = link.trim();
    if link.is_empty() {
        return None;
    }
    if is_magnet(link) {
        return Magnet::parse(link).ok().and_then(|m| m.as_id20()).map(|h| hash_hex(&h));
    }
    if link.len() == 40 && link.chars().all(|c| c.is_ascii_hexdigit()) {
        return Some(link.to_ascii_lowercase());
    }
    if link.len() == 32 {
        return parse_hash(link).map(|h| hash_hex(&h));
    }
    None
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn malloc_trim() {
    unsafe {
        libc::malloc_trim(0);
    }
}
#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn malloc_trim() {}

/// Код, который понадобился при запуске или просмотре, а в покое не нужен: отдать страницы
/// программы системе. Это страницы файла, в которые никто не писал: понадобятся — вернутся
/// сами, из кэша файлов или с диска. У отдельной программы — и страницы библиотек, внутри
/// чужого приложения (Tizen, Android) — только свои
#[cfg(any(target_os = "linux", target_os = "android"))]
fn release_code() {
    let Ok(smaps) = std::fs::read_to_string("/proc/self/smaps") else { return };
    let program = unsafe { libc::getauxval(libc::AT_PHDR) } as usize;
    for (start, len) in clean_code(&smaps, release_code as *const () as usize, program) {
        unsafe {
            libc::madvise(start as *mut libc::c_void, len, libc::MADV_DONTNEED);
        }
    }
}
#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn release_code() {}

/// Участки файла, в котором лежит `inside`, только для чтения и без своих (изменённых)
/// страниц: изменённые — например, адреса, расставленные загрузчиком, — взять больше неоткуда.
/// Если в этом же файле и `program` — заголовок запущенной программы, — то участки всех файлов
#[cfg(any(target_os = "linux", target_os = "android"))]
fn clean_code(smaps: &str, inside: usize, program: usize) -> Vec<(usize, usize)> {
    // начало, конец, устройство и номер файла, только чтение, страницы без файла
    let mut all: Vec<(usize, usize, String, bool, Option<u64>)> = Vec::new();
    for l in smaps.lines() {
        let mut w = l.split_whitespace();
        let first = w.next().unwrap_or("");
        if first == "Anonymous:" {
            if let (Some(m), Some(Ok(kb))) = (all.last_mut(), w.next().map(|x| x.parse())) {
                m.4 = Some(kb);
            }
        } else if let Some((a, b)) = first.split_once('-') {
            let (Ok(a), Ok(b)) = (usize::from_str_radix(a, 16), usize::from_str_radix(b, 16)) else { continue };
            let perms = w.next().unwrap_or("");
            let file = w.skip(1).take(2).collect::<Vec<_>>().join(" ");
            all.push((a, b, file, matches!(perms, "r-xp" | "r--p"), None));
        }
    }
    let file_of = |at: usize| all.iter().find(|m| (m.0..m.1).contains(&at)).map(|m| m.2.clone()).filter(|f| !f.ends_with(" 0"));
    let Some(ours) = file_of(inside) else { return Vec::new() };
    let whole = file_of(program).as_ref() == Some(&ours);
    all.iter()
        .filter(|m| (m.2 == ours || whole && !m.2.ends_with(" 0")) && m.3 && m.4 == Some(0))
        .map(|m| (m.0, m.1 - m.0))
        .collect()
}

/// Куча glibc (malloc_info): « · куча: занято N, свободно внутри M МБ, mmap K МБ, арен A» —
/// свободное внутри при большом RSS — дробление, занятое — объекты держит программа
#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub fn heap_info() -> String {
    let xml = unsafe {
        let mut buf: *mut libc::c_char = std::ptr::null_mut();
        let mut len: libc::size_t = 0;
        let f = libc::open_memstream(&mut buf, &mut len);
        if f.is_null() {
            return String::new();
        }
        libc::malloc_info(0, f);
        libc::fclose(f);
        let s = std::slice::from_raw_parts(buf as *const u8, len).to_vec();
        libc::free(buf as *mut libc::c_void);
        String::from_utf8_lossy(&s).into_owned()
    };
    // Итоги — после последнего </heap>
    let arenas = xml.matches("<heap nr=").count();
    let tail = xml.rsplit("</heap>").next().unwrap_or("");
    let attr = |kind: &str, key: &str| -> i64 {
        tail.find(&format!("type=\"{}\"", kind))
            .and_then(|i| {
                let rest = &tail[i..];
                let j = rest.find(&format!("{}=\"", key))? + key.len() + 2;
                rest[j..].split('"').next()?.parse().ok()
            })
            .unwrap_or(0)
    };
    let free = attr("fast", "size") + attr("rest", "size");
    let system = attr("current", "size");
    let mmap = attr("mmap", "size");
    format!(" · куча: занято {}, свободно внутри {} МБ, mmap {} МБ, арен {}", (system - free) >> 20, free >> 20, mmap >> 20, arenas)
}
#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub fn heap_info() -> String {
    String::new()
}

/// RSS процесса и пик, МБ; потоков (Linux — /proc, иначе −1)
pub fn process_memory() -> (i64, i64, i64) {
    let mut rss = -1;
    let mut peak = -1;
    let mut threads = -1;
    if let Ok(s) = std::fs::read_to_string("/proc/self/status") {
        for line in s.lines() {
            let num = |l: &str| l.split_whitespace().nth(1).and_then(|v| v.parse::<i64>().ok()).unwrap_or(-1);
            if line.starts_with("VmRSS:") {
                rss = num(line) >> 10;
            } else if line.starts_with("VmHWM:") {
                peak = num(line) >> 10;
            } else if line.starts_with("Threads:") {
                threads = num(line);
            }
        }
    }
    (rss, peak, threads)
}

impl Engine {
    pub fn new(data_dir: PathBuf, log: Log, trace: &crate::ffi::StartupTrace) -> Result<Arc<Engine>, reqwest::Error> {
        trace.mark(b"Rust engine: settings default begin\n");
        let settings = Settings::default();
        trace.mark(b"Rust engine: settings default ok; paths begin\n");
        let meta_dir = data_dir.join("cache").join("metadata");
        let db_path = data_dir.join("db.json");
        let settings_path = data_dir.join("settings.json");
        trace.mark(b"Rust engine: paths ok; cache factory begin\n");
        let factory = CacheFactory::new(settings.cache_size as u64, trace);
        trace.mark(b"Rust engine: cache factory ok; torrent map begin\n");
        let st = Mutex::new(HashMap::new());
        trace.mark(b"Rust engine: torrent map ok; clocks begin\n");
        let clock = Instant::now();
        let started = Instant::now();
        trace.mark(b"Rust engine: clocks ok; peer rate map begin\n");
        let peer_rates = Mutex::new(HashMap::new());
        trace.mark(b"Rust engine: peer rate map ok; HTTP builder begin\n");
        #[cfg(feature = "tizen-webpki-roots")]
        trace.mark(b"Rust engine: TLS roots: embedded Mozilla (rqbit)\n");
        let http_builder = crate::net::http_client().timeout(Duration::from_secs(30));
        trace.mark(b"Rust engine: HTTP builder ok; HTTP client build begin\n");
        // Client::default() повторяет ту же неудачную инициализацию и паникует.
        let http = http_builder.build()?;
        trace.mark(b"Rust engine: HTTP client ok; Arc allocation begin\n");
        let engine = Arc::new(Engine {
            log,
            meta_dir,
            db_path,
            settings_path,
            data_dir,
            factory,
            settings: RwLock::new(settings),
            st,
            session: OnceLock::new(),
            peers_port: OnceLock::new(),
            trackers: OnceLock::new(),
            clock,
            reader_seq: AtomicI64::new(0),
            load: LoadStats::default(),
            started,
            start_error: Mutex::new(None),
            trim_at: AtomicI64::new(START_TRIM_DELAY_MS),
            good_peers: Default::default(),
            info_changed: tokio::sync::Notify::new(),
            late_trim_at: AtomicI64::new(LATE_TRIM_DELAY_MS),
            peer_rates,
            http,
        });
        trace.mark(b"Rust engine: Arc allocation ok\n");
        Ok(engine)
    }

    fn now(&self) -> i64 {
        self.clock.elapsed().as_millis() as i64
    }

    pub fn settings(&self) -> Settings {
        self.settings.read().clone()
    }

    pub fn start_error(&self) -> Option<String> {
        self.start_error.lock().clone()
    }

    fn session(&self) -> Option<&Arc<Session>> {
        self.session.get()
    }

    /// Сервер отвечает раньше, чем готов движок: торрент, добавленный сразу после запуска,
    /// ждёт его, а не получает ошибку
    async fn wait_started(&self) -> bool {
        let until = Instant::now() + START_WAIT;
        while self.session().is_none() {
            if self.start_error().is_some() || Instant::now() >= until {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        true
    }

    pub async fn start(self: &Arc<Self>) {
        if let Err(e) = self.start_inner().await {
            let msg = format!("{:#}", e);
            self.log.add(&format!("движок не запустился: {}", msg));
            *self.start_error.lock() = Some(msg);
        }
    }

    async fn start_inner(self: &Arc<Self>) -> anyhow::Result<()> {
        std::fs::create_dir_all(&self.meta_dir)?;
        let mut s = Settings::load(&self.settings_path);
        if s.peers_listen_port == 0 {
            s.peers_listen_port = free_peers_port() as i64;
        }
        self.factory.set_capacity(s.cache_size as u64);
        *self.settings.write() = s.clone();
        self.save_settings();
        // Занятый порт не должен оставлять сервер без торрентов: в настройках он остаётся
        if port_busy(s.peers_listen_port as u16) {
            let port = free_peers_port();
            self.log.add(&format!("порт пиров {} занят, до перезапуска — {}", s.peers_listen_port, port));
            s.peers_listen_port = port as i64;
        }
        self.load_db();
        let trackers = TrackerList::new(self.data_dir.join("trackers_best_ip.txt"), &self.log);
        if s.retrackers_mode == 1 {
            trackers.refresh_in_background(self.log.clone());
        }
        let _ = self.trackers.set(trackers);

        // Ядро без IPv6 (EAFNOSUPPORT, ikatson/rqbit#666): слушатель и DHT на [::] уронили бы
        // весь торрент-движок — тогда пиры только по IPv4, как с выключенной галкой
        let mut ip6 = s.enable_ipv6;
        if ip6 && std::net::UdpSocket::bind((std::net::Ipv6Addr::UNSPECIFIED, 0)).is_err() {
            self.log.add("IPv6 в системе нет — пиры только по IPv4");
            ip6 = false;
        }
        let port = s.peers_listen_port as u16;
        let _ = self.peers_port.set(port);
        let listen_addr: SocketAddr = if ip6 { (std::net::Ipv6Addr::UNSPECIFIED, port).into() } else { ([0, 0, 0, 0], port).into() };
        let mut opts = SessionOptions {
            persistence: None,
            fastresume: false,
            listen: Some(ListenerOptions {
                mode: if s.enable_utp { ListenerMode::TcpAndUtp } else { ListenerMode::TcpOnly },
                listen_addr,
                enable_upnp_port_forwarding: s.enable_upnp,
                announce_port: s.public_end_point().map(|p| p.1),
                ipv4_only: !ip6,
                ..Default::default()
            }),
            default_storage_factory: Some(self.factory.clone().boxed()),
            // Каждый поток держит разрешение из этого семафора: 8 по умолчанию — девятый читатель ждал бы вечно
            runtime_worker_threads: Some(512),
            ratelimits: LimitsConfig {
                download_bps: NonZeroU32::new((s.download_rate_limit * 1024) as u32),
                upload_bps: NonZeroU32::new((s.upload_rate_limit * 1024) as u32),
            },
            peer_limit: Some(Self::peer_limit(&s)),
            ipv4_only: !ip6,
            ..Default::default()
        };
        if s.enable_dht {
            if let Some(d) = opts.dht.as_mut() {
                d.persistence = Some(DhtPersistenceConfig { dump_interval: None, config_filename: Some(self.data_dir.join("dht.json")) });
            }
        } else {
            opts.dht = None;
        }
        let session = Session::new_with_opts(self.data_dir.join("dl"), opts).await?;
        let _ = self.session.set(session);
        let n = self.st.lock().len();
        self.log.add(&format!(
            "движок готов: rqbit {}, порт пиров {}, кэш {} МБ, в базе {}",
            RQBIT_VERSION,
            s.peers_listen_port,
            s.cache_size >> 20,
            n
        ));

        let me = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(2)).await;
                me.close_idle();
            }
        });
        let me = self.clone();
        tokio::spawn(async move {
            loop {
                let wake = me.factory.wake.clone();
                tokio::select! {
                    _ = wake.notified() => {}
                    _ = tokio::time::sleep(Duration::from_millis(500)) => {}
                }
                me.evict_all();
            }
        });
        Ok(())
    }

    // Сколько пиров на торрент держит rqbit. ConnectionsLimit у TorrServer —
    // установленные соединения, а в лимит rqbit входят и подключающиеся: при 25
    // старт 0,55 с и 12 МБ/с подряд против 0,08 с и 60 МБ/с при 128 (замер на VPS).
    // Поэтому лимит rqbit — с запасом на попытки, а подключённых не больше
    // ConnectionsLimit держит live_limit (set_live_limit форка): было 78 при 25
    fn peer_limit(s: &Settings) -> usize {
        if let Some(v) = std::env::var("MS_PEER_LIMIT").ok().and_then(|v| v.parse().ok()) {
            return v;
        }
        (s.connections_limit as usize * 4).clamp(64, 512)
    }

    fn live_limit(s: &Settings) -> usize {
        s.connections_limit.max(1) as usize
    }

    fn evict_all(&self) {
        let list: Vec<(Arc<ManagedTorrent>, Arc<PieceCache>)> =
            self.st.lock().values().filter_map(|e| Some((e.handle.clone()?, e.cache.clone()?))).collect();
        for (h, c) in list {
            c.evict(&h);
        }
    }

    pub fn save_settings(&self) {
        if let Err(e) = self.settings.read().save(&self.settings_path) {
            self.log.add(&format!("settings.json: {}", e));
        }
    }

    pub fn apply_settings(&self, sets: Option<&json::Obj>) {
        if let Some(o) = sets {
            self.settings.write().apply(o);
        }
        self.save_settings();
        let s = self.settings();
        self.factory.set_capacity(s.cache_size as u64);
        if let Some(session) = self.session() {
            session.ratelimits.set_download_bps(NonZeroU32::new((s.download_rate_limit * 1024) as u32));
            session.ratelimits.set_upload_bps(NonZeroU32::new((s.upload_rate_limit * 1024) as u32));
        }
        // Окна читателей — от нового размера кэша
        let mut g = self.st.lock();
        for e in g.values_mut() {
            Self::update_protect(e, &s);
            if let Some(h) = &e.handle {
                h.set_peer_limit(Self::peer_limit(&s));
                h.set_live_limit(Self::live_limit(&s));
            }
        }
    }

    pub fn reset_settings(&self) {
        let s = self.settings.read().reset();
        *self.settings.write() = s;
        self.apply_settings(None);
    }

    // ==================== база ====================

    fn load_db(&self) {
        let text = match std::fs::read_to_string(&self.db_path) {
            Ok(t) => t,
            Err(_) => return,
        };
        let root = match json::parse_obj(&text) {
            Ok(o) => o,
            Err(e) => return self.log.add(&format!("db.json: {}", e)),
        };
        let Some(serde_json::Value::Array(list)) = root.get("torrents") else { return };
        let mut g = self.st.lock();
        for item in list {
            let Some(o) = item.as_object() else { continue };
            let hash = json::get_str(o, "hash").unwrap_or_default().trim().to_lowercase();
            if hash.is_empty() {
                continue;
            }
            let mut e = Entry::new(hash.clone());
            e.link = json::get_str(o, "link").unwrap_or_default();
            e.title = json::get_str(o, "title").unwrap_or_default();
            let p = json::get_str(o, "poster").unwrap_or_default();
            e.poster = if poster::valid_url(&p) { p } else { String::new() };
            e.data = json::get_str(o, "data").unwrap_or_default();
            e.category = json::get_str(o, "category").unwrap_or_default();
            e.name = json::get_str(o, "name").unwrap_or_default();
            e.timestamp = json::get_num(o, "timestamp").unwrap_or(0);
            e.size = json::get_num(o, "size").unwrap_or(0);
            e.tmdb_id = json::get_num(o, "tmdb_id").unwrap_or(0);
            e.seasons = json::seasons(o.get("seasons")).unwrap_or_default();
            e.in_db = true;
            if let Some(serde_json::Value::Array(files)) = o.get("files") {
                for f in files.iter().filter_map(|f| f.as_object()) {
                    e.files.push(FileStat {
                        id: json::get_num(f, "id").unwrap_or(0),
                        path: json::get_str(f, "path").unwrap_or_default(),
                        length: json::get_num(f, "length").unwrap_or(0),
                        fidx: None,
                        offset: 0,
                    });
                }
            }
            file_order::sort_by_path(&mut e.files, |f| &f.path);
            for (i, f) in e.files.iter_mut().enumerate() {
                f.id = i as i64 + 1;
            }
            g.insert(hash, e);
        }
    }

    fn db_text(&self) -> String {
        let g = self.st.lock();
        let mut list: Vec<&Entry> = g.values().filter(|e| e.in_db).collect();
        list.sort_by_key(|e| e.timestamp);
        let mut w = W::new();
        w.obj().key("torrents").arr();
        for e in list {
            w.obj()
                .ps("hash", &e.hash)
                .ps("link", &e.link)
                .ps("title", &e.title)
                .ps("poster", &e.poster)
                .ps("data", &e.data)
                .ps("category", &e.category)
                .ps("name", &e.name)
                .pi("timestamp", e.timestamp)
                .pi("size", e.size)
                .pi("tmdb_id", e.tmdb_id);
            w.key("seasons").arr();
            for s in &e.seasons {
                w.int(*s);
            }
            w.end_arr().key("files").arr();
            for f in &e.files {
                w.obj().pi("id", f.id).ps("path", &f.path).pi("length", f.length).end_obj();
            }
            w.end_arr().end_obj();
        }
        w.end_arr().end_obj().done()
    }

    fn save_db(&self) {
        let text = self.db_text();
        let tmp = self.db_path.with_extension("json.tmp");
        if let Err(e) = std::fs::write(&tmp, text).and_then(|_| std::fs::rename(&tmp, &self.db_path)) {
            self.log.add(&format!("db.json: {}", e));
        }
    }

    // ==================== торренты ====================

    /// Хэши: новые сверху
    pub fn list(&self) -> Vec<String> {
        let g = self.st.lock();
        let mut v: Vec<(&String, i64)> = g.iter().map(|(k, e)| (k, e.timestamp)).collect();
        v.sort_by(|a, b| b.1.cmp(&a.1));
        v.into_iter().map(|x| x.0.clone()).collect()
    }

    pub fn exists(&self, hash: &str) -> bool {
        self.st.lock().contains_key(&hash.trim().to_lowercase())
    }

    pub fn with<R>(&self, hash: &str, f: impl FnOnce(&Entry) -> R) -> Option<R> {
        self.st.lock().get(&hash.trim().to_lowercase()).map(f)
    }

    fn retrackers(&self) -> Vec<String> {
        if self.settings.read().retrackers_mode == 1 {
            RETRACKERS.iter().map(|s| s.to_string()).collect()
        } else {
            Vec::new()
        }
    }

    /// Найти или добавить торрент по ссылке (magnet, хэш, http(s) на .torrent)
    /// и открыть его. Метаданные приходят потом — wait_info
    pub async fn add(
        self: &Arc<Self>,
        link: Option<&str>,
        title: Option<&str>,
        poster: Option<&str>,
        data: Option<&str>,
        category: Option<&str>,
        save: bool,
    ) -> Result<String, AddError> {
        if !self.wait_started().await {
            return Err(AddError::Other(format!("движок не запущен: {}", self.start_error().unwrap_or_default())));
        }
        let mut link = link.unwrap_or("").trim().to_string();
        if link.is_empty() {
            return Err(AddError::Arg("link should not be empty".into()));
        }
        let mut hash = hash_from_link(&link);
        if let Some(h) = &hash {
            if !is_magnet(&link) {
                if let Some(known) = self.with(h, |e| e.link.clone()).filter(|l| !l.is_empty()) {
                    link = known; // голый хэш — открываем как раньше, со старыми трекерами
                }
            }
        }
        let mut source = Source::Link;
        let stored: String;
        let mut name: Option<String> = None;
        if is_magnet(&link) {
            let m = Magnet::parse(&link).map_err(|e| AddError::Arg(format!("wrong link: {}", e)))?;
            let id = m.as_id20().ok_or_else(|| AddError::Arg("wrong link: no btih".into()))?;
            let h = hash_hex(&id);
            let mut tr = m.trackers.clone();
            for r in self.retrackers() {
                if !tr.contains(&r) {
                    tr.push(r);
                }
            }
            name = m.name.clone();
            stored = build_magnet(&h, name.as_deref(), &tr);
            hash = Some(h);
        } else if is_http(&link) {
            let bytes = self.http.get(&link).send().await.and_then(|r| r.error_for_status()).map_err(|e| AddError::Other(e.to_string()))?;
            let bytes = bytes.bytes().await.map_err(|e| AddError::Other(e.to_string()))?;
            let t = librqbit::torrent_from_bytes(&bytes).map_err(|e| AddError::Arg(format!("wrong torrent: {}", e)))?;
            let h = hash_hex(&t.info_hash);
            let mut tr: Vec<String> = Vec::new();
            for a in t.iter_announce() {
                let s = String::from_utf8_lossy(a.as_ref()).to_string();
                if !tr.contains(&s) {
                    tr.push(s);
                }
            }
            name = t.info.data.name.as_ref().map(|n| String::from_utf8_lossy(n.as_ref()).to_string());
            stored = build_magnet(&h, name.as_deref(), &tr);
            let _ = std::fs::create_dir_all(&self.meta_dir);
            let _ = std::fs::write(self.meta_dir.join(format!("{}.torrent", h)), &bytes);
            source = Source::Bytes(bytes);
            hash = Some(h);
        } else if let Some(h) = hash.clone() {
            stored = build_magnet(&h, None, &self.retrackers());
        } else {
            return Err(AddError::Arg(format!("wrong link: {}", link)));
        }
        let hash = hash.unwrap();
        let mut save_db = false;
        {
            let mut g = self.st.lock();
            let now = self.now();
            let e = g.entry(hash.clone()).or_insert_with(|| {
                let mut e = Entry::new(hash.clone());
                e.timestamp = log::unix_now();
                e
            });
            e.link = stored;
            let t = title.unwrap_or("");
            if !t.is_empty() {
                e.title = t.to_string();
            }
            if let Some(d) = data.filter(|d| !d.is_empty()) {
                e.data = d.to_string();
            }
            if let Some(c) = category.filter(|c| !c.is_empty()) {
                e.category = c.to_string();
            }
            if e.title.is_empty() {
                e.title = name.clone().unwrap_or_else(|| hash.clone());
            }
            if save && !e.in_db {
                e.in_db = true;
                save_db = true;
            } else if e.in_db && (!t.is_empty() || poster.is_some_and(|p| !p.is_empty()) || data.is_some_and(|d| !d.is_empty())) {
                save_db = true;
            }
            e.last_active_ms = now;
        }
        if save_db {
            self.save_db();
        }
        self.apply_poster(&hash, poster);
        self.ensure_active(&hash, source);
        Ok(hash)
    }

    /// Открыть торрент из базы (по хэшу) — для /play/хэш/номер
    pub fn open(self: &Arc<Self>, hash: &str) -> bool {
        let hash = hash.trim().to_lowercase();
        if !self.exists(&hash) {
            return false;
        }
        self.ensure_active(&hash, Source::Link);
        true
    }

    fn ensure_active(self: &Arc<Self>, hash: &str, source: Source) {
        let mut g = self.st.lock();
        let now = self.now();
        let Some(e) = g.get_mut(hash) else { return };
        e.last_active_ms = now;
        if e.open {
            return;
        }
        e.open = true;
        e.gen += 1;
        e.error = None;
        e.opened_ms = now;
        e.diag.reset();
        let gen = e.gen;
        let gate = e.gate.clone();
        let link = e.link.clone();
        let me = self.clone();
        let h = hash.to_string();
        e.activation = Some(tokio::spawn(async move { me.activate(h, gen, gate, link, source).await }));
    }

    fn current(&self, hash: &str, gen: u64) -> bool {
        self.st.lock().get(hash).is_some_and(|e| e.open && e.gen == gen)
    }

    async fn activate(self: Arc<Self>, hash: String, gen: u64, gate: Arc<tokio::sync::Mutex<()>>, link: String, source: Source) {
        // Закрытие этого же торрента ещё идёт — дождаться
        drop(gate.lock().await);
        if !self.current(&hash, gen) {
            return;
        }
        let Some(session) = self.session().cloned() else { return };
        let mut trackers: Vec<String> = Magnet::parse(&link).map(|m| m.trackers).unwrap_or_default();
        if self.settings.read().retrackers_mode == 1 {
            if let Some(t) = self.trackers.get() {
                for x in t.current().iter() {
                    if !trackers.contains(x) {
                        trackers.push(x.clone());
                    }
                }
            }
        }
        // C#-версия (1.x) клала метаданные под хэшем в верхнем регистре
        let cached = std::fs::read(self.meta_dir.join(format!("{}.torrent", hash)))
            .or_else(|_| std::fs::read(self.meta_dir.join(format!("{}.torrent", hash.to_uppercase()))))
            .ok();
        let from_cache = cached.is_some() || matches!(source, Source::Bytes(_));
        let add = match (cached, source) {
            (Some(b), _) => AddTorrent::from_bytes(b),
            (None, Source::Bytes(b)) => AddTorrent::from_bytes(b),
            (None, Source::Link) => AddTorrent::from_url(link.clone()),
        };
        if from_cache {
            if let Some(e) = self.st.lock().get_mut(&hash) {
                if e.diag.meta_ms < 0 {
                    e.diag.meta_ms = 0;
                }
            }
        }
        self.log.add(&format!("{}: открыт{}", hash, if from_cache { "" } else { ", жду метаданные" }));
        let opts = AddTorrentOptions {
            overwrite: true,
            piece_reclaim: true,
            stream_only: true,
            peer_limit: Some(Self::peer_limit(&self.settings.read())),
            live_limit: Some(Self::live_limit(&self.settings.read())),
            initial_peers: Some(self.recall_peers(&hash)).filter(|p| !p.is_empty()),
            // Очередь запросов к пиру — полсекунды его скорости, а не всегда 2 МБ: у
            // медленного это 7 с, и перемотка ждала, пока он отдаст старое место
            // Живой пир отвечает на соединение за 0,2–1,4 с, а мёртвых адресов большинство:
            // по 10 с на каждый очередь до живых не доходила
            peer_opts: Some(PeerConnectionOptions {
                max_request_window: Some(MAX_REQUESTS),
                paced_requests: true,
                connect_timeout: Some(Duration::from_millis(2500)),
                ..Default::default()
            }),
            trackers: if trackers.is_empty() { None } else { Some(trackers) },
            ..Default::default()
        };
        let res = session.add_torrent(add, Some(opts)).await;
        let handle = match res {
            Ok(r) => r.into_handle(),
            Err(e) => {
                self.fail(&hash, gen, format!("{:#}", e));
                return;
            }
        };
        let Some(handle) = handle else {
            self.fail(&hash, gen, "no handle".into());
            return;
        };
        handle.set_split_pieces(SPLIT_PIECES);
        // Пока ждали метаданные, торрент закрыли — убрать из движка
        if !self.current(&hash, gen) {
            let _ = session.delete(TorrentIdOrHash::Id(handle.id()), false).await;
            self.factory.remove(&handle.info_hash());
            return;
        }
        self.watch_first_peer(&hash, gen, handle.clone());
        if let Err(e) = handle.wait_until_initialized().await {
            self.fail(&hash, gen, format!("{:#}", e));
            return;
        }
        self.on_info(&hash, gen, handle).await;
    }

    /// «Первый пир» для замера старта: когда подключился первый (до минуты)
    fn watch_first_peer(self: &Arc<Self>, hash: &str, gen: u64, handle: Arc<ManagedTorrent>) {
        let me = self.clone();
        let hash = hash.to_string();
        tokio::spawn(async move {
            for _ in 0..1200 {
                {
                    let mut g = me.st.lock();
                    let Some(e) = g.get_mut(&hash) else { return };
                    if e.gen != gen || !e.open || e.diag.first_peer_ms >= 0 {
                        return;
                    }
                    let live = handle.stats().live.map(|l| l.snapshot.peer_stats.live).unwrap_or(0);
                    if live > 0 {
                        e.diag.first_peer_ms = me.now() - e.opened_ms;
                        return;
                    }
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        });
    }

    fn fail(&self, hash: &str, gen: u64, msg: String) {
        let mut g = self.st.lock();
        if let Some(e) = g.get_mut(hash) {
            if e.gen == gen && e.open {
                e.error = Some(msg.clone());
                e.open = false;
                e.activation = None;
            }
        }
        drop(g);
        self.info_changed.notify_waiters();
        self.log.add(&format!("{}: не открылся — {}", hash, msg));
    }

    async fn on_info(&self, hash: &str, gen: u64, handle: Arc<ManagedTorrent>) {
        let Some(meta) = handle.metadata.load_full() else { return };
        let info = &meta.info;
        let name = info.name().map(|n| n.to_string()).unwrap_or_default();
        let multi = info.info().files.is_some();
        let mut files: Vec<FileStat> = Vec::new();
        for (i, d) in info.iter_file_details().enumerate() {
            let rel: Vec<String> = d.filename.iter_components().map(|c| c.to_string()).collect();
            let path = if multi { format!("{}/{}", name, rel.join("/")) } else { name.clone() };
            let fi = &meta.file_infos[i];
            files.push(FileStat {
                id: 0,
                path,
                length: d.len as i64,
                fidx: if d.attrs().padding { None } else { Some(i) },
                offset: fi.offset_in_torrent,
            });
        }
        file_order::sort_by_path(&mut files, |f| &f.path);
        for (i, f) in files.iter_mut().enumerate() {
            f.id = i as i64 + 1;
        }
        let l = *meta.lengths();
        let cache = self.factory.get(&handle.info_hash());
        // Метаданные — в кэш: следующее открытие без их ожидания
        let path = self.meta_dir.join(format!("{}.torrent", hash));
        if !path.exists() {
            let bytes = if !meta.torrent_bytes.is_empty() {
                meta.torrent_bytes.to_vec()
            } else {
                let mut b = b"d4:info".to_vec();
                b.extend_from_slice(&meta.info_bytes);
                b.push(b'e');
                b
            };
            if let Err(e) = std::fs::write(&path, bytes) {
                self.log.add(&format!("{}: метаданные — {}", hash, e));
            }
        }
        let count = files.len();
        let total = l.total_length() as i64;
        let applied = {
            let mut g = self.st.lock();
            let now = self.now();
            match g.get_mut(hash) {
                Some(e) if e.open && e.gen == gen => Some(self.apply_info(e, now, files, &name, total, &l, &handle, cache)),
                _ => None,
            }
        };
        self.info_changed.notify_waiters();
        let Some((save, meta_ms, waited)) = applied else {
            // Пока ждали, торрент закрыли — убрать из движка
            if let Some(s) = self.session() {
                let _ = s.delete(TorrentIdOrHash::Id(handle.id()), false).await;
            }
            self.factory.remove(&handle.info_hash());
            return;
        };
        if waited {
            self.load.add("metadata", meta_ms);
        }
        self.log.add(&format!("{}: метаданные за {}", hash, if waited { log::sec(meta_ms) } else { "0 с (кэш)".into() }));
        self.log.add(&format!(
            "{}: {} — {} файл(ов), {} МБ, кусок {} КБ",
            hash,
            name,
            count,
            total >> 20,
            l.default_piece_length() >> 10
        ));
        if save {
            self.save_db();
        }
    }

    // Под st: метаданные пришли — файлы, имя, кэш
    #[allow(clippy::too_many_arguments)]
    fn apply_info(
        &self,
        e: &mut Entry,
        now: i64,
        files: Vec<FileStat>,
        name: &str,
        total: i64,
        l: &librqbit_core::lengths::Lengths,
        handle: &Arc<ManagedTorrent>,
        cache: Option<Arc<PieceCache>>,
    ) -> (bool, i64, bool) {
        e.files = files;
        e.name = name.to_string();
        e.size = total;
        if e.title.is_empty() || e.title == e.hash {
            e.title = name.to_string();
        }
        e.pl = l.default_piece_length();
        e.handle = Some(handle.clone());
        e.cache = cache;
        e.activation = None;
        let waited = e.diag.meta_ms < 0;
        let meta_ms = now - e.opened_ms;
        if waited {
            e.diag.meta_ms = meta_ms;
            // Метаданные пришли от пира — значит, он был не позже
            if e.diag.first_peer_ms < 0 {
                e.diag.first_peer_ms = meta_ms;
            }
        }
        let s = self.settings.read().clone();
        Self::update_protect(e, &s);
        (e.in_db, meta_ms, waited)
    }

    /// Дождаться метаданных (файлов) не дольше timeout
    pub async fn wait_info(&self, hash: &str, timeout_ms: i64) -> bool {
        let until = self.now() + timeout_ms;
        loop {
            // Прежде проверки: метаданные могут прийти сразу после неё
            let changed = self.info_changed.notified();
            {
                let mut g = self.st.lock();
                let now = self.now();
                let Some(e) = g.get_mut(hash) else { return false };
                if e.has_info() {
                    return true;
                }
                if !e.open {
                    return false;
                }
                e.last_active_ms = now;
            }
            if self.now() >= until {
                return false;
            }
            let _ = tokio::time::timeout(Duration::from_millis(200), changed).await;
        }
    }

    /// Закрыть торрент (в базе остаётся); не в базе — убрать из списка
    pub async fn drop_torrent(&self, hash: &str) {
        let hash = hash.trim().to_lowercase();
        if !self.exists(&hash) {
            return;
        }
        self.close(&hash, -1).await;
        let mut g = self.st.lock();
        if g.get(&hash).is_some_and(|e| !e.in_db && !e.open) {
            g.remove(&hash);
        }
    }

    /// Удалить торренты совсем: закрываются все сразу, база пишется один раз
    pub async fn remove_many(&self, hashes: &[String]) {
        let mut list: Vec<String> = hashes.iter().map(|h| h.trim().to_lowercase()).filter(|h| self.exists(h)).collect();
        list.sort();
        list.dedup();
        if list.is_empty() {
            return;
        }
        futures::future::join_all(list.iter().map(|h| self.close(h, -1))).await;
        let mut in_db = false;
        {
            let mut g = self.st.lock();
            for h in &list {
                if let Some(e) = g.remove(h) {
                    in_db |= e.in_db;
                }
            }
        }
        if in_db {
            self.save_db();
        }
        if let Ok(rd) = std::fs::read_dir(&self.meta_dir) {
            for f in rd.flatten() {
                let n = f.file_name().to_string_lossy().to_lowercase();
                if list.iter().any(|h| n.contains(h)) {
                    let _ = std::fs::remove_file(f.path());
                }
            }
        }
    }

    // ==================== для пользователей (accounts.rs) ====================

    /// Торрент для записи в список пользователя
    pub fn info(&self, hash: &str) -> Option<TorrentRef> {
        self.with(hash, |e| TorrentRef {
            hash: e.hash.clone(),
            link: e.link.clone(),
            title: e.title.clone(),
            category: e.category.clone(),
            tmdb_id: e.tmdb_id,
            seasons: e.seasons.clone(),
        })
    }

    /// Торрент из списка пользователя — в базу движка, если его там нет
    /// (db.json потерян или торрент снимали из базы): иначе список не покажет файлы
    pub fn remember(&self, t: &UserTorrent) -> bool {
        if t.hash.len() != 40 {
            return false;
        }
        let save = {
            let mut g = self.st.lock();
            let e = g.entry(t.hash.clone()).or_insert_with(|| {
                let mut e = Entry::new(t.hash.clone());
                e.link = if t.link.is_empty() { build_magnet(&t.hash, None, &[]) } else { t.link.clone() };
                e.title = t.title.clone();
                e.timestamp = t.timestamp;
                e.tmdb_id = t.tmdb_id;
                e.seasons = t.seasons.clone();
                e.category = t.category.clone();
                e
            });
            !std::mem::replace(&mut e.in_db, true)
        };
        if save {
            self.save_db();
        }
        true
    }

    /// Торрент больше ни у кого в списке, но его смотрят: из базы движка —
    /// закроется сам, когда досмотрят, как торрент без «в базу»
    pub fn unsave(&self, hash: &str) {
        let save = {
            let mut g = self.st.lock();
            let Some(e) = g.get_mut(hash) else { return };
            let was = std::mem::replace(&mut e.in_db, false);
            if !e.open {
                g.remove(hash);
            }
            was
        };
        if save {
            self.save_db();
        }
    }

    /// Трафик BitTorrent с запуска: (принято, отдано)
    pub fn bt_totals(&self) -> (i64, i64) {
        match self.session() {
            Some(s) => {
                let c = s.stats_snapshot().counters;
                (c.fetched_bytes as i64, c.uploaded_bytes as i64)
            }
            None => (0, 0),
        }
    }

    pub fn open_count(&self) -> usize {
        self.st.lock().values().filter(|e| e.open).count()
    }

    /// id TMDB и сезоны (0 и None — не трогать)
    pub fn set_tmdb(&self, hash: &str, tmdb_id: i64, seasons: Option<Vec<i64>>) {
        if tmdb_id <= 0 && seasons.is_none() {
            return;
        }
        let save = {
            let mut g = self.st.lock();
            let Some(e) = g.get_mut(hash) else { return };
            if tmdb_id > 0 {
                e.tmdb_id = tmdb_id;
            }
            if let Some(s) = seasons {
                e.seasons = s;
            }
            e.in_db
        };
        if save {
            self.save_db();
        }
    }

    pub fn set_meta(self: &Arc<Self>, hash: &str, title: Option<&str>, poster: Option<&str>, data: Option<&str>, category: Option<&str>) {
        let save = {
            let mut g = self.st.lock();
            let Some(e) = g.get_mut(hash) else { return };
            if let Some(t) = title {
                e.title = t.to_string();
            }
            if poster == Some("") {
                e.poster = String::new();
            }
            if let Some(d) = data {
                e.data = d.to_string();
            }
            if let Some(c) = category {
                e.category = c.to_string();
            }
            e.in_db
        };
        if save {
            self.save_db();
        }
        self.apply_poster(hash, poster);
    }

    /// Новый постер — только после проверки, в фоне; пока проверяем, остаётся прежний
    fn apply_poster(self: &Arc<Self>, hash: &str, poster: Option<&str>) {
        let Some(poster) = poster.filter(|p| !p.is_empty()).map(|p| p.to_string()) else { return };
        let Some(existing) = self.with(hash, |e| e.poster.clone()) else { return };
        if poster == existing {
            return;
        }
        if !poster::valid_url(&poster) {
            self.log.add(&format!("{}: постер отклонён — не http(s)-ссылка", hash));
            return;
        }
        let me = self.clone();
        let hash = hash.to_string();
        tokio::spawn(async move {
            let r = poster::check(&poster).await;
            let accept = r.ok && (existing.is_empty() || r.verified);
            if !accept {
                me.log.add(&format!(
                    "{}: постер не принят — {}{}",
                    hash,
                    r.reason,
                    if existing.is_empty() { "" } else { ", оставлен прежний" }
                ));
                return;
            }
            let save = {
                let mut g = me.st.lock();
                let Some(e) = g.get_mut(&hash) else { return };
                if e.poster != existing {
                    return;
                }
                e.poster = poster;
                e.in_db
            };
            if save {
                me.save_db();
            }
        });
    }

    /// Закрыть торрент. idle_ms ≥ 0 — только если он и сейчас простаивает так долго. true — закрыт
    async fn close(&self, hash: &str, idle_ms: i64) -> bool {
        let Some(gate) = self.with(hash, |e| e.gate.clone()) else { return false };
        let _g = gate.lock().await;
        let (handle, cache, readers, activation, opened) = {
            let mut g = self.st.lock();
            let now = self.now();
            let Some(e) = g.get_mut(hash) else { return false };
            if idle_ms >= 0
                && (!e.open || !e.readers.is_empty() || e.preloading || now < e.keep_until_ms || now - e.last_active_ms <= idle_ms)
            {
                return false;
            }
            let opened = e.open;
            e.open = false;
            e.gen += 1;
            let r = (e.handle.take(), e.cache.take(), std::mem::take(&mut e.readers), e.activation.take());
            // Файлы — без привязки к закрытому торренту
            for f in e.files.iter_mut() {
                f.fidx = None;
            }
            e.window = None;
            e.preloading = false;
            e.pinned_file = None;
            (r.0, r.1, r.2, r.3, opened)
        };
        for r in &readers {
            r.shut();
        }
        if let Some(a) = activation {
            a.abort();
            let _ = a.await;
        }
        let ih = parse_hash(hash);
        if let Some(session) = self.session() {
            let h = handle.clone().or_else(|| ih.and_then(|i| session.get(TorrentIdOrHash::Hash(i))));
            if let Some(h) = h {
                self.remember_peers(hash, &h);
                if let Err(e) = session.delete(TorrentIdOrHash::Id(h.id()), false).await {
                    self.log.add(&format!("{}: закрытие — {:#}", hash, e));
                }
                self.factory.remove(&h.info_hash());
            }
        }
        if let Some(c) = cache {
            c.close();
        }
        if let Some(i) = ih {
            self.factory.remove(&i);
        }
        if opened {
            self.log.add(&format!("{}: закрыт", hash));
            let now = self.now();
            self.trim_at.store(now + TRIM_DELAY_MS, Ordering::Relaxed);
            self.late_trim_at.store(now + LATE_TRIM_DELAY_MS, Ordering::Relaxed);
        }
        true
    }

    // Открыть торрент снова — подключиться сразу к тем, кто уже отдавал, а не перебирать
    // заново адреса трекеров, среди которых большинство не отвечает. Адреса лежат и рядом с
    // метаданными: служба на телевизоре перезапускается вместе с ним
    fn remember_peers(&self, hash: &str, h: &ManagedTorrent) {
        let Some(live) = h.live() else { return };
        let snap = live.per_peer_stats_snapshot(PeerStatsFilter { state: PeerStatsFilterState::Live });
        let mut v: Vec<(u64, SocketAddr)> = snap
            .peers
            .iter()
            // Порт входящего соединения — не тот, на котором пир ждёт
            .filter(|(_, p)| p.counters.fetched_bytes > 0 && p.counters.connections > 0)
            .filter_map(|(a, p)| Some((p.counters.fetched_bytes, a.parse().ok()?)))
            .collect();
        if v.is_empty() {
            return;
        }
        v.sort_unstable_by(|a, b| b.cmp(a));
        v.truncate(GOOD_PEERS);
        let list: Vec<SocketAddr> = v.into_iter().map(|x| x.1).collect();
        if self.meta_dir.join(format!("{}.torrent", hash)).exists() {
            let text: Vec<String> = list.iter().map(|a| a.to_string()).collect();
            let _ = std::fs::write(self.meta_dir.join(format!("{}.peers", hash)), text.join("\n"));
        }
        let mut g = self.good_peers.lock();
        g.retain(|x| x.0 != hash);
        if g.len() >= GOOD_PEERS_TORRENTS {
            g.pop_front();
        }
        g.push_back((hash.to_string(), list));
    }

    fn recall_peers(&self, hash: &str) -> Vec<SocketAddr> {
        if let Some(x) = self.good_peers.lock().iter().find(|x| x.0 == hash) {
            return x.1.clone();
        }
        std::fs::read_to_string(self.meta_dir.join(format!("{}.peers", hash)))
            .map(|t| t.lines().take(GOOD_PEERS).filter_map(|l| l.parse().ok()).collect())
            .unwrap_or_default()
    }

    fn due(at: &AtomicI64, now: i64) -> bool {
        let v = at.load(Ordering::Relaxed);
        v >= 0 && now >= v && at.compare_exchange(v, -1, Ordering::Relaxed, Ordering::Relaxed).is_ok()
    }

    // Раз в 2 с: призраки, закрытие по простою, отчёты в журнал, возврат памяти ОС
    fn close_idle(self: &Arc<Self>) {
        let now = self.now();
        let mut idle: Vec<(String, i64)> = Vec::new();
        let mut reports: Vec<String> = Vec::new();
        let s = self.settings();
        {
            let mut g = self.st.lock();
            for e in g.values_mut() {
                if !e.readers.is_empty() {
                    Self::expire_lingering(e, now, &s);
                }
                if e.open {
                    let no_info = e.handle.is_none();
                    let every = if no_info { 15000 } else { 30000 };
                    if (no_info || !e.readers.is_empty()) && now - e.diag.last_report_ms >= every && now - e.opened_ms >= 10000 {
                        e.diag.last_report_ms = now;
                        reports.push(self.report(e, now));
                    }
                }
                if !e.open || !e.readers.is_empty() || e.preloading || now < e.keep_until_ms {
                    continue;
                }
                let limit = if e.handle.is_some() { s.torrent_disconnect_timeout * 1000 } else { 180000 };
                if now - e.last_active_ms > limit {
                    idle.push((e.hash.clone(), limit));
                }
            }
        }
        for r in reports {
            self.log.add(&r);
        }
        for (hash, limit) in idle {
            let me = self.clone();
            tokio::spawn(async move {
                if me.close(&hash, limit).await {
                    let mut g = me.st.lock();
                    if g.get(&hash).is_some_and(|e| !e.in_db && !e.open) {
                        g.remove(&hash);
                    }
                }
            });
        }
        if Self::due(&self.trim_at, now) | Self::due(&self.late_trim_at, now) {
            let before = process_memory().0;
            malloc_trim();
            if self.st.lock().values().all(|e| e.handle.is_none()) {
                release_code();
            }
            self.log.add(&format!("память в покое: процесс {} → {} МБ{}", before, process_memory().0, heap_info()));
        }
    }

    // Под st
    fn report(&self, e: &Entry, now: i64) -> String {
        let mut s = format!("{}{}{} с", e.hash, if e.handle.is_some() { ": " } else { ": без метаданных " }, (now - e.opened_ms) / 1000);
        if let Some(h) = &e.handle {
            let st = h.stats();
            if let Some(live) = &st.live {
                let p = &live.snapshot.peer_stats;
                s += &format!(
                    " · пиров: подключено {}, подключаются {}, ждут {}, видели {}, сидов {}, uTP {}",
                    p.live, p.connecting, p.queued, p.seen, p.live_seeders, p.live_utp
                );
                s += &format!(" · {} КБ/с", live.download_speed.as_bytes() / 1024);
            }
            if let Some(c) = &e.cache {
                s += &format!(", в памяти {} МБ", c.filled() >> 20);
            }
            if let Some(err) = &st.error {
                s += &format!(" · ошибка: {}", err);
            }
        }
        if let Some(d) = e.handle.as_ref().and_then(|h| self.session().and_then(|s| s.torrent_discovery(&h.info_hash()))) {
            let f = d.counts();
            s += &format!(
                " · найдено: трекеры {}, DHT {}, PEX {}, сеть {}, входящие {} (с шифрованием {}), исходящих только с шифрованием {}",
                f.tracker, f.dht, f.pex, f.lsd, f.incoming, f.incoming_encrypted, f.outgoing_encrypted
            );
            let tr = tracker_lines(&d.trackers());
            let ok = tr.iter().filter(|(_, t)| t.starts_with("ок")).count();
            s += &format!(" · трекеры ответили {} из {}", ok, tr.len());
        }
        if let Some(d) = self.session().and_then(|s| s.get_dht()) {
            s += &format!(" · DHT узлов {}", d.stats().routing_table_size);
        }
        s
    }

    // ==================== читатели ====================

    pub fn file_by_id(&self, hash: &str, id: i64) -> Option<FileStat> {
        self.with(hash, |e| e.files.iter().find(|f| f.id == id).cloned()).flatten()
    }

    /// Единственный файл раздачи (без заполнителей)
    pub fn single_file(&self, hash: &str) -> Option<FileStat> {
        self.with(hash, |e| {
            let real: Vec<&FileStat> = e.files.iter().filter(|f| f.fidx.is_some()).take(2).collect();
            if real.len() == 1 {
                Some(real[0].clone())
            } else {
                None
            }
        })
        .flatten()
    }

    pub fn real_files(&self, hash: &str) -> Vec<FileStat> {
        self.with(hash, |e| e.files.iter().filter(|f| f.fidx.is_some()).cloned().collect()).unwrap_or_default()
    }

    /// measure — первый такой читатель задаёт замер старта
    pub async fn open_reader(
        &self,
        hash: &str,
        f: &FileStat,
        position: i64,
        limit: i64,
        measure: bool,
        preload: bool,
        client: &str,
    ) -> anyhow::Result<Arc<Reader>> {
        let fidx = f.fidx.ok_or_else(|| anyhow::anyhow!("file is not open"))?;
        let (handle, pl) = self
            .with(hash, |e| Some((e.handle.clone()?, e.pl as i64)))
            .flatten()
            .ok_or_else(|| anyhow::anyhow!("torrent is closed"))?;
        let responsive = self.settings.read().responsive_mode;
        let opts = FileStreamOptions { lookahead_bytes: 1, background: false, responsive };
        let mut stream = handle.clone().stream_with_options(fidx, opts).await?;
        stream.seek(SeekFrom::Start(position.max(0) as u64)).await?;
        let now = self.now();
        let r = Arc::new(Reader {
            seq: self.reader_seq.fetch_add(1, Ordering::Relaxed) + 1,
            hash: hash.to_string(),
            file: f.clone(),
            pos: AtomicI64::new(position),
            pl,
            check_ms: AtomicI64::new(0),
            limit,
            preload,
            client: client.to_string(),
            closed: AtomicBool::new(false),
            cancel: CancellationToken::new(),
            opened_ms: now,
            read_ms: AtomicI64::new(now),
            waited: AtomicBool::new(false),
            got_byte: AtomicBool::new(false),
            linger_until: AtomicI64::new(0),
            stream: Mutex::new(Some(stream)),
        });
        let s = self.settings();
        let mut g = self.st.lock();
        let Some(e) = g.get_mut(hash) else {
            r.shut();
            anyhow::bail!("torrent is closed");
        };
        if !e.handle.as_ref().is_some_and(|h| Arc::ptr_eq(h, &handle)) {
            r.shut();
            anyhow::bail!("torrent is closed");
        }
        if measure && e.diag.first_read_ms < 0 {
            e.diag.first_read_ms = now - e.opened_ms;
            e.diag.buffer_from = (f.offset as i64) + position;
            e.diag.buffer_need = BUFFER_BYTES.min((f.length - position).max(0));
        }
        // Следующий запрос того же файла продолжает за призраком — призрак больше не нужен
        if !preload {
            e.readers.retain(|x| {
                if x.linger_until.load(Ordering::Relaxed) == 0 || x.file.id != f.id {
                    return true;
                }
                x.shut();
                false
            });
        }
        e.readers.push(r.clone());
        e.last_active_ms = now;
        Self::update_protect(e, &s);
        drop(g);
        // Перемотка: что качалось для прежнего места — отменить, пиры сразу берутся за новое
        if !preload {
            handle.release_unwanted();
        }
        Ok(r)
    }

    /// linger_ms > 0 — не убирать сразу: окно держится до следующего читателя того же файла или до срока
    pub fn close_reader(&self, r: &Arc<Reader>, linger_ms: i64) {
        let s = self.settings();
        let mut g = self.st.lock();
        let now = self.now();
        let Some(e) = g.get_mut(&r.hash) else {
            r.shut();
            return;
        };
        if linger_ms > 0 && !r.closed.load(Ordering::SeqCst) && e.readers.iter().any(|x| Arc::ptr_eq(x, r)) {
            r.linger_until.store(now + linger_ms, Ordering::Relaxed);
            e.last_active_ms = now;
            Self::update_protect(e, &s);
            return;
        }
        r.shut();
        e.readers.retain(|x| !Arc::ptr_eq(x, r));
        e.last_active_ms = now;
        Self::update_protect(e, &s);
        let handle = e.handle.clone();
        drop(g);
        // Оборвал чтение — перематывает. О закрытом соединении мы часто узнаём уже после того,
        // как открылось новое, и тогда open_reader прежнее место ещё не отпустил: пиры по
        // полсекунды досылали ненужное, а новое место ждало за ним в очереди
        if let Some(h) = handle {
            h.release_unwanted();
        }
    }

    // Под st: снять призраков, чей срок вышел
    fn expire_lingering(e: &mut Entry, now: i64, s: &Settings) {
        let before = e.readers.len();
        e.readers.retain(|x| {
            let l = x.linger_until.load(Ordering::Relaxed);
            if l == 0 || now < l {
                return true;
            }
            x.shut();
            false
        });
        if e.readers.len() != before {
            e.last_active_ms = now;
            Self::update_protect(e, s);
        }
    }

    /// Окна — в байтах: читатель берёт блоки, не дожидаясь проверки куска
    /// (ResponsiveMode), и держать куски целиком незачем. Иначе — целыми кусками:
    /// выключено в настройках или в раздаче попался битый кусок
    fn by_bytes(e: &Entry, s: &Settings) -> bool {
        s.responsive_mode && e.handle.as_ref().is_none_or(|h| h.reads_unchecked())
    }

    fn edge(s: &Settings) -> i64 {
        EDGE_BYTES.min(s.cache_size / 16)
    }

    /// Окно кэша в байтах: сколько вперёд и сколько позади. В «Размер кэша» входит всё:
    /// закреплённые начало и конец файла (held) и запас — шаг, на который окно отстаёт
    /// от читателя, и то, что пришло, пока вытеснялось прежнее
    fn window_size(s: &Settings, pl: u32, by_bytes: bool, held: i64) -> (i64, i64) {
        let size = (s.cache_size - held - WINDOW_STEP - EVICT_SLACK as i64).max(s.cache_size / 2);
        let ahead = size * s.reader_read_ahead / 100;
        let behind = size - ahead;
        if by_bytes {
            return (ahead.max(MIN_AHEAD), behind);
        }
        let pl = pl as i64;
        ((ahead / pl).max(2) * pl, (behind / pl).max(1) * pl)
    }

    /// Сколько качать тому, кто окно не делит
    fn small_window(pl: u32, by_bytes: bool) -> i64 {
        if by_bytes {
            MIN_AHEAD
        } else {
            pl as i64 + 1
        }
    }

    fn piece_of(r: &Reader, pl: u32) -> i64 {
        let pos = r.position().min((r.file.length - 1).max(0));
        (r.file.offset as i64 + pos) / pl as i64
    }

    // Окно читателя длиной want — не дальше конца файла и предела
    fn window_len(r: &Reader, want: i64) -> i64 {
        let end = if r.limit > 0 { r.limit.min(r.file.length) } else { r.file.length };
        want.min(end - r.position()).max(1)
    }

    // Последний кусок окна этой длины
    fn window_end(r: &Reader, pl: u32, want: i64) -> i64 {
        let last = r.file.offset as i64 + r.position() + Self::window_len(r, want) - 1;
        (last / pl as i64).max(Self::piece_of(r, pl))
    }

    // Байты торрента; целыми кусками, если читать можно только проверенное
    fn byte_range(from: i64, to: i64, pl: u32, by_bytes: bool) -> Bytes {
        let (from, to, pl) = (from.max(0) as u64, to.max(0) as u64, pl as u64);
        if by_bytes {
            from..to
        } else {
            from / pl * pl..to.div_ceil(pl) * pl
        }
    }

    // Начало и конец файла (см. edge; или по куску): заголовок, индекс MKV, moov MP4
    fn file_ends(f: &FileStat, s: &Settings, pl: u32, by_bytes: bool) -> Vec<Bytes> {
        if f.length <= 0 {
            return Vec::new();
        }
        let pin = if by_bytes { Self::edge(s) } else { Self::edge(s).max(pl as i64) };
        let (off, len) = (f.offset as i64, f.length);
        vec![
            Self::byte_range(off, off + len.min(pin), pl, by_bytes),
            Self::byte_range(off + (len - pin).max(0), off + len, pl, by_bytes),
        ]
    }

    /// Главный читатель: последний открытый, но не предзагрузка, пока есть другие;
    /// призрак уступает читающим, но не предзагрузке
    fn primary_of(live: &[Arc<Reader>]) -> Option<Arc<Reader>> {
        live.iter()
            .min_by_key(|r| {
                let class = if r.preload {
                    2
                } else if r.linger_until.load(Ordering::Relaxed) != 0 {
                    1
                } else {
                    0
                };
                (class, -r.seq)
            })
            .cloned()
    }

    /// Кто делит окно кэша поровну (как Go и TorrCrab): все, кто смотрит. Раньше
    /// всё забирал последний открытый, и другие зрители того же торрента стояли.
    /// Предзагрузка делит его, только пока никто не смотрит; призрак держит окно,
    /// лишь когда кроме призраков никого (пауза между запросами Range)
    fn sharers_of(live: &[Arc<Reader>], primary: &Arc<Reader>) -> Vec<Arc<Reader>> {
        let ghost = |r: &Arc<Reader>| r.linger_until.load(Ordering::Relaxed) != 0;
        let watching: Vec<Arc<Reader>> = live.iter().filter(|r| !ghost(r) && !r.preload).cloned().collect();
        let mut v: Vec<Arc<Reader>> = watching.iter().filter(|r| !Self::superseded(&watching, r)).cloned().collect();
        if v.is_empty() {
            v = live.iter().filter(|r| !ghost(r)).cloned().collect();
        }
        if v.is_empty() {
            v.push(primary.clone());
        }
        v
    }

    /// Перемотка: у того же клиента открыт более новый запрос к этому же файлу.
    /// Плеер часто открывает новый Range, ещё не закрыв старый, — без этого
    /// старый забирал половину окна у места, куда перемотали. Но если старый и
    /// через STILL_READING_MS после нового всё читает — это второй зритель с того
    /// же адреса (за одним роутером или прокси), и окно ему нужно
    fn superseded(watching: &[Arc<Reader>], r: &Arc<Reader>) -> bool {
        let read = r.read_ms.load(Ordering::Relaxed);
        !r.client.is_empty()
            && watching.iter().any(|x| {
                x.seq > r.seq
                    && x.client == r.client
                    && x.hash == r.hash
                    && x.file.id == r.file.id
                    && read < x.opened_ms + STILL_READING_MS
            })
    }

    // Окна читателей: что не вытеснять и что качать. Под st
    fn update_protect(e: &mut Entry, s: &Settings) {
        let pl = e.pl;
        let live: Vec<Arc<Reader>> = e.readers.iter().filter(|r| !r.closed.load(Ordering::Relaxed)).cloned().collect();
        let Some(cache) = e.cache.clone() else {
            e.window = None;
            return;
        };
        if pl == 0 || live.is_empty() {
            cache.set_protect(Vec::new(), Vec::new());
            e.window = None;
            return;
        }
        let primary = Self::primary_of(&live).unwrap();
        let ghost = |r: &Arc<Reader>| r.linger_until.load(Ordering::Relaxed) != 0;
        let sharers = Self::sharers_of(&live, &primary);
        let watching: Vec<Arc<Reader>> = live.iter().filter(|x| !ghost(x) && !x.preload).cloned().collect();
        let n = sharers.len() as i64;
        let by_bytes = Self::by_bytes(e, s);
        let at = primary.file.offset as i64 + primary.position();
        let held = cache.pinned_outside(&Self::byte_range(at, at + s.cache_size, pl, by_bytes)) as i64;
        let (ahead, behind) = Self::window_size(s, pl, by_bytes, held);
        let (ahead, behind) = ((ahead / n).max(MIN_AHEAD), behind / n);
        let small = Self::small_window(pl, by_bytes);
        let mut hard = Vec::new();
        let mut soft = Vec::new();
        for r in &live {
            let at = r.file.offset as i64 + r.position();
            let shares = sharers.iter().any(|x| Arc::ptr_eq(x, r));
            let lookahead = Self::window_len(r, if shares { ahead } else { small });
            // Запас в шаг окна: позиция уходит вперёд, пока окно не сдвинуто
            if shares {
                hard.push(Self::byte_range(at - behind, at + lookahead + WINDOW_STEP, pl, by_bytes));
            } else {
                // Качается у него только место под позицией и следующее
                hard.push(Self::byte_range(at, at + WINDOW_STEP, pl, by_bytes));
                soft.push(Self::byte_range(at, at + lookahead, pl, by_bytes));
            }
            // Призрак при живых читателях и старый запрос перемотавшего клиента:
            // только место под позицией. Новый читатель (и после перемотки) —
            // сразу всё окно: его форк rqbit делит между пирами, а «один кусок до
            // первого байта» (2.0.3–2.0.4) задерживал остальной буфер — 8 МБ за
            // 1,8 с против 0,9 с у 2.0.2
            let idle = (ghost(r) && !shares) || Self::superseded(&watching, r);
            let lookahead = if idle { 1 } else { lookahead };
            if let Some(st) = r.stream.lock().as_ref() {
                st.set_lookahead(lookahead.max(1) as u64, false);
            }
        }
        cache.set_protect(hard, soft);
        if let Some(fidx) = primary.file.fidx {
            if e.pinned_file != Some((fidx, by_bytes)) {
                e.pinned_file = Some((fidx, by_bytes));
                cache.set_pinned(Self::file_ends(&primary.file, s, pl, by_bytes));
            }
        }
        let pp = Self::piece_of(&primary, pl);
        let ahead = if sharers.iter().any(|x| Arc::ptr_eq(x, &primary)) { ahead } else { small };
        e.window = Some(Window {
            primary: pp,
            primary_end: Self::window_end(&primary, pl, ahead),
            secondary: {
                let mut v: Vec<i64> =
                    live.iter().filter(|r| !Arc::ptr_eq(r, &primary)).map(|r| Self::piece_of(r, pl)).filter(|x| *x != pp).collect();
                v.dedup();
                v
            },
        });
    }

    /// Прочитать с позиции читателя (не дальше конца куска): ждёт, пока кусок
    /// скачается. Ok(0) — конец файла, Err — прервано (читатель или торрент закрыт)
    pub async fn read(&self, r: &Arc<Reader>, buf: &mut [u8]) -> Result<usize, ()> {
        let pos = r.position();
        if pos >= r.file.length {
            return Ok(0);
        }
        if r.closed.load(Ordering::SeqCst) {
            return Err(());
        }
        // Сначала min в i64: на 32-битных (armv7, VIDAA) остаток > 4 ГБ в usize
        // заворачивается, и в точке длина − k·2³² выходило 0 — «конец файла»
        let want = (buf.len() as i64).min(r.file.length - pos) as usize;
        let buf = &mut buf[..want];
        let waited = &r.waited;
        let fut = futures::future::poll_fn(|cx| {
            let mut g = r.stream.lock();
            let Some(s) = g.as_mut() else { return Poll::Ready(Err(())) };
            let mut rb = ReadBuf::new(&mut buf[..]);
            match Pin::new(s).poll_read(cx, &mut rb) {
                Poll::Ready(Ok(())) => Poll::Ready(Ok(rb.filled().len())),
                Poll::Ready(Err(_)) => Poll::Ready(Err(())),
                Poll::Pending => {
                    waited.store(true, Ordering::Relaxed);
                    Poll::Pending
                }
            }
        });
        let n = tokio::select! {
            res = fut => res?,
            _ = r.cancel.cancelled() => return Err(()),
        };
        if n == 0 {
            return Ok(0);
        }
        let now = self.now();
        r.read_ms.store(now, Ordering::Relaxed);
        let old = r.pos.fetch_add(n as i64, Ordering::Relaxed);
        let new = old + n as i64;
        let step = WINDOW_STEP.min(r.pl);
        if step > 0 && (r.file.offset as i64 + old) / step != (r.file.offset as i64 + new) / step {
            let s = self.settings();
            if let Some(e) = self.st.lock().get_mut(&r.hash) {
                Self::update_protect(e, &s);
            }
        }
        if !r.got_byte.swap(true, Ordering::Relaxed) {
            self.first_byte(r);
        }
        // Не на каждые 64 КБ: обе проверки берут общую блокировку
        if now >= r.check_ms.load(Ordering::Relaxed) {
            r.check_ms.store(now + 200, Ordering::Relaxed);
            self.touch(&r.hash);
            self.check_buffer(&r.hash);
        }
        Ok(n)
    }

    fn touch(&self, hash: &str) {
        let now = self.now();
        if let Some(e) = self.st.lock().get_mut(hash) {
            e.last_active_ms = now;
        }
    }

    // Первый байт за открытие — в замер старта, иначе (ждал данных) — в замер ожидания
    fn first_byte(&self, r: &Reader) {
        let now = self.now();
        let (first, from_open) = {
            let mut g = self.st.lock();
            let Some(e) = g.get_mut(&r.hash) else { return };
            let first = e.diag.first_byte_ms < 0;
            if first {
                e.diag.first_byte_ms = now - e.opened_ms;
            }
            (first, e.diag.first_byte_ms)
        };
        if first {
            self.load.add("first_byte", from_open);
            return;
        }
        if !r.waited.load(Ordering::Relaxed) {
            return;
        }
        let wait = now - r.opened_ms;
        self.load.add("wait", wait);
        if wait >= SLOW_WAIT_MS {
            self.log.add(&format!(
                "{}: данные через {} — файл {}, с {} МБ торрента",
                r.hash,
                log::sec(wait),
                r.file.id,
                (r.file.offset as i64 + r.position()) >> 20
            ));
        }
    }

    // От места первого запроса скачано подряд BUFFER_BYTES — старт готов. Не чаще раза в 200 мс
    fn check_buffer(&self, hash: &str) {
        let now = self.now();
        let s = self.settings();
        let (cache, from, need, by_bytes) = {
            let mut g = self.st.lock();
            let Some(e) = g.get_mut(hash) else { return };
            let by_bytes = Self::by_bytes(e, &s);
            let d = &mut e.diag;
            if d.buffer_ms >= 0 || d.buffer_from < 0 || now < d.next_buffer_check_ms {
                return;
            }
            d.next_buffer_check_ms = now + 200;
            let Some(c) = e.cache.clone() else { return };
            (c, d.buffer_from, d.buffer_need, by_bytes)
        };
        if need > 0 && (cache.ready_run(from as u64, need as u64, by_bytes) as i64) < need {
            return;
        }
        let (line, buffer_ms, first_read) = {
            let mut g = self.st.lock();
            let Some(e) = g.get_mut(hash) else { return };
            let d = &mut e.diag;
            if d.buffer_ms >= 0 {
                return;
            }
            d.buffer_ms = now - e.opened_ms;
            let line = if d.start_logged {
                None
            } else {
                d.start_logged = true;
                Some(format!(
                    "{}: старт — первый пир {} · метаданные {} · запрос данных {} · первый байт {} · {} МБ подряд {}",
                    hash,
                    if d.first_peer_ms >= 0 { log::sec(d.first_peer_ms) } else { "—".into() },
                    if d.meta_ms > 0 { log::sec(d.meta_ms) } else { "из кэша".into() },
                    log::sec(d.first_read_ms.max(0)),
                    log::sec(d.first_byte_ms.max(0)),
                    BUFFER_BYTES >> 20,
                    log::sec(d.buffer_ms)
                ))
            };
            (line, d.buffer_ms, d.first_read_ms)
        };
        self.load.add("buffer", buffer_ms);
        if first_read >= 0 {
            self.load.add("buffer_after_read", buffer_ms - first_read);
        }
        if let Some(l) = line {
            self.log.add(&l);
        }
    }

    /// Чтение с проверкой «хватит» каждые 250 мс ожидания
    async fn read_until(&self, r: &Arc<Reader>, buf: &mut [u8], stop: &(dyn Fn() -> bool + Sync)) -> Result<usize, ()> {
        loop {
            match tokio::time::timeout(Duration::from_millis(250), self.read(r, buf)).await {
                Ok(res) => return res,
                Err(_) => {
                    if stop() {
                        return Err(());
                    }
                }
            }
        }
    }

    /// Предзагрузка, как у TorrServer: PreloadCache % кэша — начало файла и
    /// параллельно конец (последние max(кусок, edge)). from > 0 — продолжение
    /// просмотра (MonoServer): объём греется вокруг этого места файла, а от
    /// начала — только заголовок. До конца или прерывания
    pub async fn preload(&self, hash: &str, f: &FileStat, from: i64, aborted: &(dyn Fn() -> bool + Sync)) -> bool {
        let s = self.settings();
        let size = f.length.min(s.cache_size * s.preload_cache / 100);
        if size <= 0 {
            if let Some(e) = self.st.lock().get_mut(hash) {
                e.preload_size = 0;
                e.preloaded_bytes = 0;
            }
            return true;
        }
        // Меньше целого куска греть незачем, только если читать можно лишь проверенное
        let pl = self.with(hash, |e| if Self::by_bytes(e, &s) { 0 } else { e.pl }).unwrap_or(0) as i64;
        // Куски [начало, конец) в порядке открытия: главным станет последний
        let segs = Self::preload_segments(f.length, size, pl.max(Self::edge(&s)), from);
        let total: i64 = segs.iter().map(|x| x.1 - x.0).sum();

        let mut readers: Vec<(Arc<Reader>, i64, i64)> = Vec::new();
        for (i, (a, b)) in segs.iter().enumerate() {
            let last = i + 1 == segs.len();
            match self.open_reader(hash, f, *a, *b, last, true, "").await {
                Ok(r) => readers.push((r, *a, *b)),
                Err(_) => {
                    for (r, _, _) in &readers {
                        self.close_reader(r, 0);
                    }
                    return false;
                }
            }
        }
        let stop_gen = {
            let mut g = self.st.lock();
            let Some(e) = g.get_mut(hash) else { return false };
            e.preloading = true;
            e.preload_size = total;
            e.preloaded_bytes = 0;
            e.preload_stop
        };
        let failed = AtomicBool::new(false);
        let yielded: Mutex<Option<String>> = Mutex::new(None);
        let done: Vec<AtomicI64> = readers.iter().map(|_| AtomicI64::new(0)).collect();
        let stop = || {
            if failed.load(Ordering::Relaxed) {
                return true;
            }
            let mut y = yielded.lock();
            if y.is_none() {
                *y = self.preload_yield(hash, f, stop_gen);
            }
            y.is_some() || aborted()
        };
        let report = || {
            let v: i64 = done.iter().map(|d| d.load(Ordering::Relaxed)).sum();
            if let Some(e) = self.st.lock().get_mut(hash) {
                e.preloaded_bytes = v;
            }
        };
        let jobs = readers.iter().zip(done.iter()).map(|((r, a, b), d)| {
            let (stop, report, failed) = (&stop, &report, &failed);
            async move {
                let mut buf = vec![0u8; 64 * 1024];
                while r.position() < *b && !stop() {
                    let want = (buf.len() as i64).min(*b - r.position()) as usize;
                    match self.read_until(r, &mut buf[..want], stop).await {
                        Ok(n) if n > 0 => {
                            d.store(r.position() - a, Ordering::Relaxed);
                            report();
                        }
                        _ => {
                            failed.store(true, Ordering::Relaxed);
                            break;
                        }
                    }
                }
                // Свой кусок готов — читателя закрываем: главным становится следующий
                self.close_reader(r, 0);
            }
        });
        futures::future::join_all(jobs).await;
        {
            let now = self.now();
            if let Some(e) = self.st.lock().get_mut(hash) {
                e.preloading = false;
                e.keep_until_ms = now + PRELOAD_KEEP_MS;
            }
        }
        for (r, _, _) in &readers {
            self.close_reader(r, 0);
        }
        if let Some(y) = yielded.lock().clone() {
            self.log.add(&format!("{}: предзагрузка файла {} остановлена — {}", hash, f.id, y));
            return true;
        }
        !failed.load(Ordering::Relaxed)
    }

    /// Что греть: [начало, конец) в порядке открытия читателей (главный — последний).
    /// Обычно — конец файла (edge) и начало на остаток объёма.
    /// from > 0: конец, заголовок (столько же от начала) и окно на остаток —
    /// четверть до места, три четверти после: место по таймкоду примерное
    fn preload_segments(len: i64, size: i64, edge: i64, from: i64) -> Vec<(i64, i64)> {
        if len <= 0 {
            return Vec::new();
        }
        if from <= 0 || from >= len || size >= len {
            let mut head_end = size - edge;
            if head_end < 0 {
                head_end = size;
            }
            head_end = head_end.min(len);
            let tail_start = len - edge;
            if tail_start > head_end {
                return vec![(tail_start, len), (0, head_end)];
            }
            return vec![(0, size.min(len))];
        }
        let head_end = edge.min(len);
        let tail_start = (len - edge).max(head_end);
        let win = (size - 2 * edge).max(size / 2).max(edge).min(tail_start - head_end);
        let mut segs = Vec::new();
        if tail_start < len {
            segs.push((tail_start, len));
        }
        segs.push((0, head_end));
        if win > 0 {
            let start = (from - win / 4).clamp(head_end, tail_start - win);
            segs.push((start, start + win));
        }
        segs
    }

    /// Причина остановить идущую предзагрузку: плеер этого же файла открыт дольше 10 с
    fn preload_yield(&self, hash: &str, f: &FileStat, stop_gen: i64) -> Option<String> {
        let now = self.now();
        let g = self.st.lock();
        let e = g.get(hash)?;
        if e.preload_stop != stop_gen {
            return Some("системе не хватает памяти".into());
        }
        for r in &e.readers {
            if !r.preload
                && !r.closed.load(Ordering::Relaxed)
                && r.linger_until.load(Ordering::Relaxed) == 0
                && r.file.fidx == f.fidx
                && now - r.opened_ms >= PRELOAD_YIELD_MS
            {
                return Some("файл уже смотрят".into());
            }
        }
        None
    }

    pub fn preloaded_bytes(&self, hash: &str) -> i64 {
        self.with(hash, |e| e.preloaded_bytes).unwrap_or(0)
    }

    pub fn preload_size(&self, hash: &str) -> i64 {
        self.with(hash, |e| e.preload_size).unwrap_or(0)
    }

    // ==================== состояние для API ====================

    fn stat(e: &Entry) -> usize {
        if !e.open {
            return if e.in_db { 5 } else { 4 };
        }
        if e.handle.is_none() {
            return 1;
        }
        if e.preloading {
            return 2;
        }
        3
    }

    fn files_data(e: &Entry) -> String {
        if e.files.is_empty() {
            return String::new();
        }
        let mut w = W::new();
        w.obj().key("TorrServer").obj().key("Files").arr();
        for f in &e.files {
            w.obj().pi("id", f.id).ps("path", &f.path).pi("length", f.length).end_obj();
        }
        w.end_arr().end_obj().end_obj().done()
    }

    /// Состояние торрента полями TorrentStatus из TorrServer MatriX
    /// Состояние; own — торрент в списке пользователя (его название, data, TMDB),
    /// owners — у кого в списке (админу)
    pub fn write_status(&self, w: &mut W, hash: &str, own: Option<&UserTorrent>, owners: Option<&[String]>) -> bool {
        let g = self.st.lock();
        let Some(e) = g.get(hash) else { return false };
        Self::write_entry(w, e, own, owners);
        true
    }

    fn write_entry(w: &mut W, e: &Entry, own: Option<&UserTorrent>, owners: Option<&[String]>) {
        let mut stat = Self::stat(e);
        // Торрент в списке пользователя — для него «в базе», даже если движок его не хранит
        if own.is_some() && stat == 4 {
            stat = 5;
        }
        let title = own.map(|o| o.title.as_str()).filter(|t| !t.is_empty()).unwrap_or(&e.title);
        let data = own.map(|o| o.data.as_str()).unwrap_or(&e.data);
        w.obj()
            .ps("title", title)
            .ps("category", own.map(|o| o.category.as_str()).unwrap_or(&e.category))
            .ps("poster", &e.poster)
            .ps("data", &if data.is_empty() { Self::files_data(e) } else { data.to_string() })
            .pi("timestamp", own.map(|o| o.timestamp).unwrap_or(e.timestamp))
            .ps("name", &e.name)
            .ps("hash", &e.hash)
            .pi("stat", stat as i64)
            .ps("stat_string", STAT_NAMES[stat])
            .pi("torrent_size", e.size);
        let tmdb_id = own.map(|o| o.tmdb_id).filter(|t| *t > 0).unwrap_or(e.tmdb_id);
        if tmdb_id > 0 {
            w.pi("tmdb_id", tmdb_id);
        }
        let seasons = own.map(|o| &o.seasons).filter(|s| !s.is_empty()).unwrap_or(&e.seasons);
        w.key("seasons").arr();
        for s in seasons {
            w.int(*s);
        }
        w.end_arr();
        if let Some(list) = owners {
            w.key("owners").arr();
            for o in list {
                w.str(o);
            }
            w.end_arr();
        }
        if e.open {
            let filled = e.cache.as_ref().map(|c| c.filled()).unwrap_or(0) as i64;
            let (buffered, buffer_size) = match &e.cache {
                Some(c) if !e.preloading => ((c.downloaded() + c.pinned_bytes()) as i64, e.preload_size),
                _ => (e.preloaded_bytes, e.preload_size),
            };
            let stats = e.handle.as_ref().map(|h| h.stats());
            let live = stats.as_ref().and_then(|s| s.live.as_ref());
            let (down, up) = live.map(|l| (l.download_speed.as_bytes() as f64, l.upload_speed.as_bytes() as f64)).unwrap_or((0.0, 0.0));
            let (queued, connecting, active, seeders, gone) = live
                .map(|l| {
                    let p = &l.snapshot.peer_stats;
                    (p.queued as i64, p.connecting as i64, p.live as i64, p.live_seeders as i64, p.dead as i64 + p.not_needed as i64)
                })
                .unwrap_or((0, 0, 0, 0, 0));
            let (sent, received) = live.map(|l| (l.snapshot.uploaded_bytes as i64, l.snapshot.fetched_bytes as i64)).unwrap_or((0, 0));
            w.pi("loaded_size", filled)
                .pi("preloaded_bytes", buffered)
                .pi("preload_size", buffer_size)
                .pf("download_speed", down)
                .pf("upload_speed", up)
                .pi("total_peers", queued + connecting + active + gone) // как у TorrServer: все известные адреса; не seen — тот только растёт
                .pi("pending_peers", queued)
                .pi("active_peers", active)
                .pi("connected_seeders", seeders)
                .pi("half_open_peers", connecting)
                .pi("bytes_written", sent)
                .pi("bytes_read", received)
                .pi("bytes_read_data", received)
                .pi("bytes_read_useful_data", received);
        }
        // Пока нет метаданных — без file_stats: Lampa ждёт файлы, пока поля нет
        if !e.files.is_empty() {
            w.key("file_stats").arr();
            for f in &e.files {
                w.obj().pi("id", f.id).ps("path", &f.path).pi("length", f.length).end_obj();
            }
            w.end_arr();
        }
        w.end_obj();
    }

    /// POST /cache — как у TorrServer (Capacity, Filled, Pieces, Readers…) и для страницы отладки
    pub fn write_cache(&self, w: &mut W, hash: &str, with_peers: bool) -> bool {
        let s = self.settings();
        let g = self.st.lock();
        let Some(e) = g.get(hash) else { return false };
        let pl = e.pl;
        let by_bytes = Self::by_bytes(e, &s);
        let (ahead, behind) = if pl > 0 { Self::window_size(&s, pl, by_bytes, 0) } else { (0, 0) };
        struct View {
            piece: i64,
            end: i64,
            file_id: i64,
            path: String,
            pos: i64,
            length: i64,
            offset: i64,
            seq: i64,
            primary: bool,
            ahead: i64,
            kind: &'static str,
        }
        let mut readers: Vec<View> = Vec::new();
        if pl > 0 {
            let live: Vec<Arc<Reader>> = e.readers.iter().filter(|r| !r.closed.load(Ordering::Relaxed)).cloned().collect();
            let primary = Self::primary_of(&live);
            let sharers = primary.as_ref().map(|p| Self::sharers_of(&live, p)).unwrap_or_default();
            let n = sharers.len().max(1) as i64;
            for r in &live {
                let p = Self::piece_of(r, pl);
                // Доля окна: у делящих — поровну, у прочих — место под позицией и следующее
                let mine = if sharers.iter().any(|x| Arc::ptr_eq(x, r)) {
                    (ahead / n).max(MIN_AHEAD)
                } else {
                    Self::small_window(pl, by_bytes)
                };
                readers.push(View {
                    ahead: mine,
                    kind: if r.linger_until.load(Ordering::Relaxed) != 0 {
                        "ghost"
                    } else if r.preload {
                        "preload"
                    } else {
                        "watch"
                    },
                    piece: p,
                    end: Self::window_end(r, pl, mine),
                    file_id: r.file.id,
                    path: r.file.path.clone(),
                    pos: r.position(),
                    length: r.file.length,
                    offset: r.file.offset as i64,
                    seq: r.seq,
                    primary: primary.as_ref().is_some_and(|x| Arc::ptr_eq(x, r)),
                });
            }
        }
        let pieces = e.cache.as_ref().map(|c| c.snapshot()).unwrap_or_default();
        let cache = e.cache.clone();
        w.obj()
            .ps("Hash", &e.hash)
            .pi("Capacity", cache.as_ref().map(|c| c.capacity() as i64).unwrap_or(s.cache_size))
            .pi("Filled", cache.as_ref().map(|c| c.filled() as i64).unwrap_or(0))
            .pi("PiecesLength", pl as i64)
            .pi("PiecesCount", cache.as_ref().map(|c| c.piece_count as i64).unwrap_or(0))
            .pi("ReadAheadPieces", if pl > 0 { (ahead + pl as i64 - 1) / pl as i64 } else { 0 })
            .pi("BehindPieces", if pl > 0 { (behind + pl as i64 - 1) / pl as i64 } else { 0 })
            .pi("Pinned", cache.as_ref().map(|c| c.pinned_bytes() as i64).unwrap_or(0))
            .key("Torrent");
        Self::write_entry(w, e, None, None);
        // Приоритет — как у TorrServer: 5 — кусок читателя, 4 — следующий, 3 — окно вперёд
        w.key("Pieces").obj();
        for pc in &pieces {
            let id = pc.id as i64;
            let mut prio = 0;
            for r in &readers {
                if id == r.piece {
                    prio = prio.max(5);
                } else if id == r.piece + 1 {
                    prio = prio.max(4);
                } else if id > r.piece && id <= r.end {
                    prio = prio.max(3);
                }
            }
            w.key(&pc.id.to_string())
                .obj()
                .pi("Id", id)
                .pi("Length", pc.length as i64)
                .pi("Size", pc.size as i64)
                .pb("Completed", pc.verified)
                .pi("Priority", prio)
                .end_obj();
        }
        w.end_obj().key("Readers").arr();
        for r in &readers {
            let left = (r.length - r.pos).max(0);
            let window = r.ahead.min(left);
            let run = cache.as_ref().map(|c| c.ready_run((r.offset + r.pos) as u64, window as u64, by_bytes) as i64).unwrap_or(0);
            let in_window = pieces.iter().filter(|p| p.verified && p.id as i64 >= r.piece && p.id as i64 <= r.end).count() as i64;
            w.obj()
                .pi("Start", r.piece)
                .pi("End", r.end)
                .pi("Reader", r.piece)
                .pi("FileId", r.file_id)
                .ps("Path", &r.path)
                .pi("Pos", r.pos)
                .pi("FileLength", r.length)
                .pi("FileOffset", r.offset)
                .pb("Primary", r.primary)
                .ps("Kind", r.kind)
                .pi("Seq", r.seq)
                .pi("Ahead", run)
                .pi("Window", window)
                .pi("WindowPieces", r.end - r.piece + 1)
                .pi("WindowReady", in_window)
                .end_obj();
        }
        w.end_arr();
        if let Some(win) = &e.window {
            w.key("Window").obj().pi("Primary", win.primary).pi("PrimaryEnd", win.primary_end).key("Secondary").arr();
            for x in &win.secondary {
                w.int(*x);
            }
            w.end_arr().end_obj();
        }
        let d = &e.diag;
        w.key("Diag").obj();
        w.key("Start")
            .obj()
            .pi("FirstPeer", d.first_peer_ms)
            .pi("Metadata", d.meta_ms)
            .pi("FirstRead", d.first_read_ms)
            .pi("FirstByte", d.first_byte_ms)
            .pi("Buffer", d.buffer_ms)
            .pi("BufferBytes", BUFFER_BYTES)
            .end_obj();
        if let Some(h) = &e.handle {
            let st = h.stats();
            w.ps("State", &format!("{:?}", st.state));
            if let Some(live) = &st.live {
                let p = &live.snapshot.peer_stats;
                w.key("Peers")
                    .obj()
                    .pi("queued", p.queued as i64)
                    .pi("connecting", p.connecting as i64)
                    .pi("live", p.live as i64)
                    .pi("tcp", p.live_tcp as i64)
                    .pi("utp", p.live_utp as i64)
                    .pi("seeders", p.live_seeders as i64)
                    .pi("seen", p.seen as i64)
                    .pi("dead", p.dead as i64)
                    .pi("not_needed", p.not_needed as i64)
                    .pi("steals", p.steals as i64)
                    .end_obj();
            }
            if let Some(err) = &st.error {
                w.ps("Error", err);
            }
            if let Some(d) = self.session().and_then(|s| s.torrent_discovery(&h.info_hash())) {
                let f = d.counts();
                w.key("Found")
                    .obj()
                    .pi("tracker", f.tracker as i64)
                    .pi("dht", f.dht as i64)
                    .pi("pex", f.pex as i64)
                    .pi("lpd", f.lsd as i64)
                    .pi("incoming", f.incoming as i64)
                    .pi("incoming_encrypted", f.incoming_encrypted as i64)
                    .pi("outgoing_encrypted", f.outgoing_encrypted as i64)
                    .end_obj();
                w.key("Trackers").obj();
                for (name, text) in tracker_lines(&d.trackers()) {
                    w.ps(&name, &text);
                }
                w.end_obj();
            }
        }
        w.end_obj();
        if with_peers {
            self.write_peers(w, e);
        }
        w.end_obj();
        true
    }

    /// Подключённые пиры — для таблицы на странице кэша
    fn write_peers(&self, w: &mut W, e: &Entry) {
        let Some(live) = e.handle.as_ref().and_then(|h| h.live()) else { return };
        let snap = live.per_peer_stats_snapshot(PeerStatsFilter { state: PeerStatsFilterState::Live });
        let now = Instant::now();
        let mut rates = self.peer_rates.lock();
        rates.retain(|_, v| now.duration_since(v.2) < Duration::from_secs(120));
        let mut list: Vec<(String, f64, f64, &librqbit::PeerStats)> = snap
            .peers
            .iter()
            .map(|(addr, p)| {
                let key = format!("{} {}", e.hash, addr);
                let (got, sent) = (p.counters.fetched_bytes, p.counters.uploaded_bytes);
                let (down, up) = match rates.get(&key) {
                    Some((g0, s0, t0)) => {
                        let dt = now.duration_since(*t0).as_secs_f64().max(0.001);
                        (got.saturating_sub(*g0) as f64 / dt, sent.saturating_sub(*s0) as f64 / dt)
                    }
                    None => (0.0, 0.0),
                };
                rates.insert(key, (got, sent, now));
                (addr.clone(), down, up, p)
            })
            .collect();
        list.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal).then(b.3.counters.fetched_bytes.cmp(&a.3.counters.fetched_bytes)));
        w.key("Peers").arr();
        for (addr, down, up, p) in list {
            let have = if p.total_pieces > 0 { p.have_pieces as f64 * 100.0 / p.total_pieces as f64 } else { 0.0 };
            w.obj()
                .ps("Address", &addr)
                .ps("Client", p.client_name.as_deref().unwrap_or(""))
                .pf("Down", down)
                .pf("Up", up)
                .pi("Received", p.counters.fetched_bytes as i64)
                .pf("Have", have)
                .pb("Seeder", p.seeder)
                .pb("Incoming", p.counters.incoming_connections > 0 && p.counters.connections == 0)
                .ps("Transport", match p.conn_kind { Some(librqbit::ConnectionKind::Utp) => "uTP", _ => "TCP" })
                .end_obj();
        }
        w.end_arr();
    }

    /// /version: brief — без входа (имя и версия)
    pub fn write_version(&self, w: &mut W, http_port: u16, brief: bool, problem: Option<&str>) {
        let s = self.settings();
        let started = self.session().is_some();
        let lan = crate::net::lan_addresses();
        if brief || !started {
            w.obj()
                .ps("name", "MonoServer")
                .ps("service", SERVICE_VERSION)
                .ps("echo", &echo_version())
                .ps("engine", &format!("rqbit {}", RQBIT_VERSION))
                .ps("runtime", "Rust")
                .pi("port", http_port as i64)
                .pi("cache_mb", if started { s.cache_size >> 20 } else { 0 });
            w.key("lan_ips").arr();
            for ip in &lan {
                w.str(ip);
            }
            w.end_arr();
            w.pi("torrents", self.st.lock().len() as i64);
            if let Some(err) = self.start_error() {
                w.ps("error", &err);
            } else if !started {
                w.pb("starting", true);
            }
            if let Some(p) = problem {
                w.ps("problem", p);
            }
            w.end_obj();
            return;
        }
        let (count, active) = {
            let g = self.st.lock();
            (g.len(), g.values().filter(|e| e.open).count())
        };
        // Кэш кусков вместе с пулом свободных буферов — это тоже память кэша
        let filled = (self.factory.total_filled() + self.factory.pooled()) as i64;
        let (rss, peak, threads) = process_memory();
        let public = s.public_end_point().map(|p| format!("{}:{}", p.0, p.1)).unwrap_or_default();
        w.obj()
            .ps("name", "MonoServer")
            .ps("service", SERVICE_VERSION)
            .ps("echo", &echo_version())
            .ps("engine", &format!("rqbit {}", RQBIT_VERSION))
            .ps("runtime", "Rust")
            .ps("arch", std::env::consts::ARCH)
            .pi("port", http_port as i64)
            .pi("peers_port", self.peers_port.get().map_or(s.peers_listen_port, |p| *p as i64))
            .ps("public", &public);
        w.key("lan_ips").arr();
        for ip in &lan {
            w.str(ip);
        }
        w.end_arr()
            .pi("cache_mb", s.cache_size >> 20)
            .pi("memory_mb", filled >> 20)
            .pi("gc_mb", filled >> 20)
            .pi("rss_mb", rss)
            .pi("peak_rss_mb", peak)
            .pi("threads", threads);
        w.key("gc_count").arr().int(0).int(0).int(0).end_arr();
        let dht = self
            .session()
            .and_then(|x| x.get_dht())
            .map(|d| format!("Ready, узлов {}", d.stats().routing_table_size))
            .unwrap_or_default();
        w.pi("torrents", count as i64)
            .pi("active", active as i64)
            .pb("evict", true)
            .ps("dht", &dht)
            .ps("trackers", &self.trackers.get().map(|t| t.describe()).unwrap_or_default())
            .pi("uptime_s", self.started.elapsed().as_secs() as i64);
        w.key("load").obj().key("ms");
        self.load.write(w);
        w.end_obj();
        if let Some(err) = self.start_error() {
            w.ps("error", &err);
        }
        if let Some(p) = problem {
            w.ps("problem", p);
        }
        w.end_obj();
    }

    /// Остановка: торренты закрыть (трекерам — «stopped»)
    pub async fn stop_all(&self) {
        let open: Vec<String> = self.st.lock().values().filter(|e| e.open).map(|e| e.hash.clone()).collect();
        let _ = tokio::time::timeout(Duration::from_secs(5), futures::future::join_all(open.iter().map(|h| self.close(h, -1)))).await;
    }
}

/// Занят ли порт — по TCP или UDP, IPv4 или IPv6. Прочие ошибки (нет IPv6) не в счёт.
fn port_busy(port: u16) -> bool {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, TcpListener, UdpSocket};
    let busy = |e: Option<std::io::Error>| e.is_some_and(|e| e.kind() == std::io::ErrorKind::AddrInUse);
    [IpAddr::V6(Ipv6Addr::UNSPECIFIED), IpAddr::V4(Ipv4Addr::UNSPECIFIED)]
        .into_iter()
        .any(|ip| busy(TcpListener::bind((ip, port)).err()) || busy(UdpSocket::bind((ip, port)).err()))
}

/// Свободный порт для пиров, 20000–31999: выше система раздаёт порты исходящим соединениям
/// (Linux — с 32768), и сохранённый порт мог бы оказаться занят при следующем запуске.
fn free_peers_port() -> u16 {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(1);
    let first = nanos % 12000;
    let port = |i: u32| 20000 + ((first + i) % 12000) as u16;
    (0..100).map(port).find(|p| !port_busy(*p)).unwrap_or(port(0))
}

/// Трекеры для показа: без пути и параметров (там бывают ключи-пасскеи),
/// «хост[:порт]» → «ок, пиров N, сидов M» или «ошибка: …»
fn tracker_lines(list: &[(String, librqbit::TrackerStatus)]) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for (url, t) in list {
        let rest = url.split_once("://").map(|x| x.1).unwrap_or(url);
        let host = rest.split(['/', '?']).next().unwrap_or(rest);
        let mut name = if url.starts_with("http://") { host.trim_end_matches(":80").to_string() } else { host.to_string() };
        if out.iter().any(|(n, _)| *n == name) {
            let base = name.clone();
            let mut i = 2;
            while out.iter().any(|(n, _)| *n == name) {
                name = format!("{} ({})", base, i);
                i += 1;
            }
        }
        let text = if t.ok {
            match t.seeders.filter(|sd| *sd > 0) {
                Some(sd) => format!("ок, пиров {}, сидов {}", t.peers, sd),
                None => format!("ок, пиров {}", t.peers),
            }
        } else {
            format!("ошибка: {}", short_tracker_error(t.error.as_deref().unwrap_or("")))
        };
        out.push((name, text));
    }
    out
}

/// Ошибка трекера коротко: без URL запроса (там info_hash и peer_id)
fn short_tracker_error(e: &str) -> String {
    let l = e.to_lowercase();
    if l.contains("dns") || l.contains("lookup") || l.contains("zero addresses") {
        return "адрес не найден (DNS)".into();
    }
    if l.contains("timeout") || l.contains("timed out") || l.contains("deadline") {
        return "нет ответа".into();
    }
    if let Some(i) = e.find("Failure reason: ") {
        return e[i + 16..].chars().take(80).collect();
    }
    if l.contains("connection refused") {
        return "соединение отклонено".into();
    }
    let tail = e.rsplit(": ").next().unwrap_or(e);
    tail.chars().take(80).collect()
}

#[cfg(test)]
mod tests {
    use super::{free_peers_port, port_busy};

    /// Только свой файл, только для чтения и без изменённых страниц: адреса, расставленные
    /// загрузчиком, чужие библиотеки и куча остаются
    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn only_clean_pages_of_our_own_file_are_given_back() {
        let smaps = "\
55a0000000-55a0100000 r--p 00000000 103:02 77 /usr/bin/MonoServer
Rss:                 900 kB
Anonymous:             0 kB
55a0100000-55a0600000 r-xp 00100000 103:02 77 /usr/bin/MonoServer
Anonymous:             0 kB
VmFlags: rd ex mr mw me
55a0600000-55a0640000 r--p 00600000 103:02 77 /usr/bin/MonoServer
Anonymous:           212 kB
55a0640000-55a0641000 rw-p 00640000 103:02 77 /usr/bin/MonoServer
Anonymous:             0 kB
55a0700000-55a0800000 rw-p 00000000 00:00 0 [heap]
Anonymous:           900 kB
7f00000000-7f00100000 r-xp 00000000 103:02 99 /usr/lib/libc.so.6
Anonymous:             0 kB
";
        let (ours, libc) = ([(0x55a0000000, 0x100000), (0x55a0100000, 0x500000)], (0x7f00000000, 0x100000));
        assert_eq!(super::clean_code(smaps, 0x55a0200000, 0x7f00000040), ours, "мы — библиотека в чужой программе");
        assert_eq!(super::clean_code(smaps, 0x55a0200000, 0), ours);
        assert_eq!(super::clean_code(smaps, 0x55a0200000, 0x55a0000040), [ours[0], ours[1], libc], "мы — программа");
        assert!(super::clean_code(smaps, 0x55a0700010, 0x55a0700010).is_empty(), "не файл");
        assert!(super::clean_code(smaps, 0x10, 0x10).is_empty());
        // И по-настоящему: код отдан, а программа работает дальше
        super::release_code();
        assert_eq!(super::clean_code(smaps, 0x55a0200000, 0).len(), 2);
    }

    #[test]
    fn a_taken_port_is_seen_over_tcp_and_udp() {
        let tcp = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
        assert!(port_busy(tcp.local_addr().unwrap().port()));
        let udp = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
        assert!(port_busy(udp.local_addr().unwrap().port()));
    }

    #[test]
    fn the_chosen_port_is_free_and_below_the_ephemeral_range() {
        let port = free_peers_port();
        assert!((20000..32000).contains(&port));
        assert!(!port_busy(port));
    }
}
