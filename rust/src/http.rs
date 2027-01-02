// HTTP API TorrServer MatriX — маршруты и заголовки как у HttpApi.cs: /echo,
// /version, /torrents, /stream, /play, /cache, /settings, /download, /viewed,
// /shutdown, /log, веб-интерфейс; /api/… — свои у MonoServer (http/admin.rs).
// Вход (accounts.rs, auth.rs): веб-интерфейс — только admin; потоки и API
// торрентов — со входом, если он включён, иначе без пароля, со списком admin.
// Торренты: движок один на всех, у каждого пользователя свой список поверх него.
use crate::accounts::{self, Accounts, UserTorrent};
use crate::auth::{self, Auth, Caller};
use crate::avi;
use crate::balancer::{Balancer, StreamInfo, Streams};
use crate::blocklist::Blocklist;
use crate::engine::{self, AddError, Engine, FileStat, READER_LINGER_MS};
use crate::json::{self, W};
use crate::log::{self, Log};
use bytes::Bytes;
use http_body_util::{combinators::BoxBody, BodyExt, Full, StreamBody};
use hyper::body::{Frame, Incoming};
use hyper::{HeaderMap, Method, Request, Response, StatusCode};
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

mod admin;

type Body = BoxBody<Bytes, std::io::Error>;

const CHUNK_SIZE: usize = 64 * 1024;
const INFO_TIMEOUT_MS: i64 = 60000;
const PRELOAD_STALL: Duration = Duration::from_secs(180);
const SCAN_EVERY: Duration = Duration::from_secs(600);
const TRAFFIC_STEP: i64 = 4 << 20;
/// Просмотр по байтам: столько отдано подряд (или 1 % файла) — смотрят, а не читают заголовок
const VIEW_RUN: i64 = 8 << 20;
/// Следующий запрос плеера, начатый не дальше отсюда, — продолжение того же чтения
const VIEW_GAP: i64 = 2 << 20;

static INDEX_HTML: &str = include_str!("../../service/web/index.html");
static LOGIN_HTML: &str = include_str!("../../service/web/login.html");

// Как Uri.EscapeDataString: всё, кроме A-Z a-z 0-9 - _ . ~
const ESCAPE: &percent_encoding::AsciiSet =
    &percent_encoding::NON_ALPHANUMERIC.remove(b'-').remove(b'_').remove(b'.').remove(b'~');

pub fn escape(s: &str) -> String {
    percent_encoding::utf8_percent_encode(s, ESCAPE).to_string()
}

fn decode(s: &str) -> String {
    let s = s.replace('+', " ");
    percent_encoding::percent_decode_str(&s).decode_utf8().map(|c| c.into_owned()).unwrap_or(s)
}

struct ScanStat {
    from: Instant,
    count: i64,
    paths: Vec<String>,
}

pub struct Http {
    engine: Arc<Engine>,
    accounts: Arc<Accounts>,
    auth: Auth,
    blocklist: Blocklist,
    streams: Arc<Streams>,
    balancer: Arc<Balancer>,
    log: Log,
    port: u16,
    preloads: Mutex<HashMap<String, (i64, i64, tokio::sync::watch::Receiver<Option<bool>>)>>,
    avi_patches: Mutex<HashMap<String, Vec<u64>>>,
    /// Открытые без «в базу» — чьи они, пока торрент открыт (хэш → ключи зрителей)
    temp: Mutex<HashMap<String, HashSet<String>>>,
    /// Что не запустилось при старте — в /version «problem»
    problems: Mutex<Option<String>>,
    scans: Mutex<HashMap<String, ScanStat>>,
    /// Что читают подряд: «зритель|хэш|файл» → (начало, конец)
    runs: Mutex<HashMap<String, (i64, i64)>>,
    /// Отдавать код первого входа странице приложения на этом устройстве (Tizen)
    local_setup_code: bool,
}

struct Req {
    method: Method,
    /// Путь как пришёл, раскодированный
    path: String,
    query: Vec<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
    keep_alive: bool,
    /// Адрес сокета (без X-Forwarded-For)
    socket_ip: String,
}

impl Req {
    fn header(&self, k: &str) -> Option<&str> {
        self.headers.get(k).and_then(|v| v.to_str().ok())
    }
    fn has(&self, k: &str) -> bool {
        self.query.iter().any(|q| q.0.eq_ignore_ascii_case(k))
    }
    fn q(&self, k: &str) -> Option<&str> {
        self.query.iter().find(|q| q.0.eq_ignore_ascii_case(k)).map(|q| q.1.as_str())
    }
    fn head(&self) -> bool {
        self.method == Method::HEAD
    }
    fn body_text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

fn full(b: impl Into<Bytes>) -> Body {
    Full::new(b.into()).map_err(|never: Infallible| match never {}).boxed()
}

fn empty() -> Body {
    full(Bytes::new())
}

fn mime_of(path: &str) -> &'static str {
    let ext = path.rsplit('/').next().and_then(|n| n.rfind('.').map(|i| n[i..].to_ascii_lowercase())).unwrap_or_default();
    match ext.as_str() {
        ".mkv" | ".mk3d" => "video/x-matroska",
        ".mka" => "audio/x-matroska",
        ".mp4" | ".m4v" => "video/mp4",
        ".m4a" => "audio/mp4",
        ".avi" => "video/x-msvideo",
        ".ts" | ".m2ts" | ".mts" => "video/mp2t",
        ".webm" => "video/webm",
        ".mov" => "video/quicktime",
        ".wmv" => "video/x-ms-wmv",
        ".flv" => "video/x-flv",
        ".mpg" | ".mpeg" | ".vob" => "video/mpeg",
        ".mp3" => "audio/mpeg",
        ".flac" => "audio/flac",
        ".ogg" => "audio/ogg",
        ".srt" => "application/x-subrip",
        ".vtt" => "text/vtt",
        ".ass" | ".ssa" => "text/x-ssa",
        _ => "application/octet-stream",
    }
}

// Адреса, которые служба обслуживает; остальное — 404
fn known_route(path: &str) -> bool {
    matches!(
        path,
        "" | "/echo" | "/favicon.ico" | "/version" | "/index.html" | "/login" | "/log" | "/torrents" | "/stream" | "/cache" | "/settings" | "/viewed" | "/shutdown"
    ) || path.starts_with("/stream/")
        || path.starts_with("/play/")
        || path.starts_with("/download/")
        || path.starts_with("/api/")
}

impl Http {
    pub fn new(engine: Arc<Engine>, accounts: Arc<Accounts>, port: u16, local_key: String, data_dir: &Path, local_setup_code: bool) -> Arc<Http> {
        let log = engine.log.clone();
        let streams = Arc::new(Streams::default());
        Arc::new(Http {
            auth: Auth::new(accounts.clone(), log.clone(), local_key),
            blocklist: Blocklist::new(data_dir, log.clone()),
            balancer: Balancer::new(accounts.clone(), streams.clone(), log.clone()),
            streams,
            log,
            accounts,
            engine,
            port,
            preloads: Mutex::new(HashMap::new()),
            avi_patches: Mutex::new(HashMap::new()),
            temp: Mutex::new(HashMap::new()),
            problems: Mutex::new(None),
            scans: Mutex::new(HashMap::new()),
            runs: Mutex::new(HashMap::new()),
            local_setup_code,
        })
    }

    pub fn problem(&self, text: &str) {
        let mut p = self.problems.lock();
        *p = Some(match p.take() {
            Some(was) => format!("{}; {}", was, text),
            None => text.to_string(),
        });
    }

    pub fn problems(&self) -> Option<String> {
        self.problems.lock().clone()
    }

    /// Порт занят — ошибка (стоит другой TorrServer)
    pub async fn bind(&self) -> std::io::Result<tokio::net::TcpListener> {
        // [::] с IPV6_V6ONLY=0 — и IPv4, и IPv6. В Windows по умолчанию V6ONLY=1:
        // без этого слушали бы только IPv6 (localhost=::1 открывался, адрес в сети — нет)
        let dual = || -> std::io::Result<tokio::net::TcpListener> {
            use socket2::{Domain, Protocol, Socket, Type};
            let s = Socket::new(Domain::IPV6, Type::STREAM, Some(Protocol::TCP))?;
            s.set_only_v6(false)?;
            #[cfg(unix)]
            s.set_reuse_address(true)?;
            s.bind(&std::net::SocketAddr::from((std::net::Ipv6Addr::UNSPECIFIED, self.port)).into())?;
            s.listen(1024)?;
            s.set_nonblocking(true)?;
            tokio::net::TcpListener::from_std(s.into())
        };
        let l = match dual() {
            Ok(l) => l,
            Err(_) => tokio::net::TcpListener::bind((std::net::Ipv4Addr::UNSPECIFIED, self.port)).await?,
        };
        self.log.add(&format!("HTTP: порт {}", self.port));
        Ok(l)
    }

    pub async fn serve(self: Arc<Self>, listener: tokio::net::TcpListener) {
        loop {
            let (sock, peer) = match listener.accept().await {
                Ok(x) => x,
                Err(e) => {
                    self.log.add(&format!("HTTP: ошибка приёма — {}", e));
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            };
            // Заблокированный адрес — закрыть сразу, ни байта в ответ
            if self.blocklist.refuse(&peer.ip().to_canonical().to_string()) {
                continue;
            }
            let _ = sock.set_nodelay(true);
            let me = self.clone();
            tokio::spawn(async move {
                let svc = hyper::service::service_fn(move |req| {
                    let me = me.clone();
                    async move { Ok::<_, Infallible>(me.handle(req, peer).await) }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .keep_alive(true)
                    .title_case_headers(true)
                    .serve_connection(hyper_util::rt::TokioIo::new(sock), svc)
                    .await;
            });
        }
    }

    fn response(&self, req: &Req, code: u16, ctype: Option<&str>, length: i64, extra: &[(&str, String)], body: Body) -> Response<Body> {
        let mut r = Response::builder().status(StatusCode::from_u16(code).unwrap_or(StatusCode::OK));
        if let Some(t) = ctype {
            r = r.header("Content-Type", t);
        }
        if length >= 0 {
            r = r.header("Content-Length", length.to_string());
        }
        r = r.header("Access-Control-Allow-Origin", "*").header("Access-Control-Allow-Methods", "GET, POST, HEAD, OPTIONS");
        let want = req.header("Access-Control-Request-Headers").filter(|w| !w.is_empty());
        r = r.header("Access-Control-Allow-Headers", want.unwrap_or("Authorization, Content-Type, Range, Accept"));
        r = r.header("Access-Control-Expose-Headers", "Content-Range, Content-Length, Accept-Ranges, X-MonoServer");
        if req.headers.contains_key("Access-Control-Request-Private-Network") {
            r = r.header("Access-Control-Allow-Private-Network", "true");
        }
        r = r
            .header("Access-Control-Max-Age", "600")
            .header("Cache-Control", "no-cache")
            .header("X-MonoServer", engine::SERVICE_VERSION)
            .header("Connection", if req.keep_alive { "keep-alive" } else { "close" });
        for (k, v) in extra {
            r = r.header(*k, v.as_str());
        }
        r.body(if req.head() { empty() } else { body }).unwrap_or_else(|_| Response::new(empty()))
    }

    fn send(&self, req: &Req, code: u16, ctype: &str, text: impl Into<Bytes>) -> Response<Body> {
        let b: Bytes = text.into();
        let len = b.len() as i64;
        self.response(req, code, Some(ctype), len, &[], full(b))
    }

    fn text(&self, req: &Req, code: u16, text: impl Into<String>) -> Response<Body> {
        self.send(req, code, "text/plain; charset=utf-8", text.into())
    }

    fn json(&self, req: &Req, json: String) -> Response<Body> {
        self.send(req, 200, "application/json; charset=utf-8", json)
    }

    fn json_code(&self, req: &Req, code: u16, json: String, extra: &[(&str, String)]) -> Response<Body> {
        let b = Bytes::from(json);
        let len = b.len() as i64;
        self.response(req, code, Some("application/json; charset=utf-8"), len, extra, full(b))
    }

    /// Ответ «нужен вход»: Basic-вызов браузеру — только если это не наша страница
    fn unauthorized(&self, req: &Req, c: &Caller) -> Response<Body> {
        let code = if c.error_code != 0 { c.error_code } else { 401 };
        let text = c.error.clone().unwrap_or_else(|| "нужен вход: логин и пароль MonoServer".into());
        let mut w = W::new();
        let body = w.obj().ps("error", &text).pi("code", code as i64).end_obj().done();
        let extra: Vec<(&str, String)> = if code == 401 && req.header("X-MonoServer-Web").is_none() {
            vec![("WWW-Authenticate", "Basic realm=\"MonoServer\", charset=\"UTF-8\"".into())]
        } else {
            vec![]
        };
        self.json_code(req, code, body, &extra)
    }

    async fn handle(self: Arc<Self>, hreq: Request<Incoming>, peer: SocketAddr) -> Response<Body> {
        let (parts, body) = hreq.into_parts();
        let body = match body.collect().await {
            Ok(b) => b.to_bytes(),
            Err(_) => Bytes::new(),
        };
        let mut query = Vec::new();
        if let Some(q) = parts.uri.query() {
            for kv in q.split('&').filter(|s| !s.is_empty()) {
                let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
                query.push((decode(k), decode(v)));
            }
        }
        let conn = parts.headers.get("connection").and_then(|v| v.to_str().ok()).unwrap_or("").to_ascii_lowercase();
        let keep_alive = !conn.contains("close") && (parts.version == hyper::Version::HTTP_11 || conn.contains("keep-alive"));
        let mut req = Req {
            method: parts.method,
            path: percent_encoding::percent_decode_str(parts.uri.path()).decode_utf8_lossy().into_owned(),
            query,
            headers: parts.headers,
            body,
            keep_alive,
            socket_ip: peer.ip().to_canonical().to_string(),
        };
        // Заблокированный адрес (за прокси — из X-Forwarded-For): 403 и закрыть.
        // Приложение на этом устройстве (local.key) пускаем всегда
        if self.blocklist.refuse(&auth::client_ip(&req.socket_ip, &req.headers)) && !self.auth.is_local(&req.headers) {
            req.keep_alive = false;
            return self.text(&req, 403, "адрес заблокирован");
        }
        if req.method == Method::OPTIONS {
            return self.response(&req, 204, None, 0, &[], empty());
        }
        let path = req.path.trim_end_matches('/').to_string();
        if path == "/echo" {
            return self.text(&req, 200, engine::echo_version());
        }
        if path == "/favicon.ico" {
            return self.response(&req, 204, None, 0, &[], empty());
        }
        let c = self.auth.identify(&req.socket_ip, &req.headers, |k| req.q(k).map(|v| v.to_string()));
        let who = if c.user.is_some() || c.remote.is_some() || c.local { c.who() } else { String::new() };
        self.blocklist.saw(&c.ip, &who, &format!("{} {}", req.method, if path.is_empty() { "/" } else { &path }));
        let started = Instant::now();
        let r = match self.route(&req, &path, &c).await {
            Ok(r) => r,
            Err(HttpError::Arg(m)) => self.text(&req, 400, m),
            Err(HttpError::Other(m)) => {
                self.log.add(&format!("HTTP {}: {}", req.path, m));
                self.text(&req, 500, m)
            }
        };
        self.log_request(&req, &path, &c, started.elapsed().as_millis() as i64);
        r
    }

    // Все запросы — в журнал, кроме частого опроса и чтения файлов (их пишет
    // serve_file); медленный опрос (дольше 1 с) — тоже в журнал
    fn log_request(&self, req: &Req, path: &str, c: &Caller, ms: i64) {
        let stream = path == "/stream" || path.starts_with("/stream/");
        let file = path.starts_with("/play/") || (stream && !req.has("stat") && !req.has("m3u") && !req.has("preload"));
        let body = req.body_text();
        let polling = matches!(path, "/echo" | "/version" | "/log" | "/cache" | "" | "/favicon.ico")
            || (path.starts_with("/api/") && req.method == Method::GET)
            || (path == "/viewed" && !body.contains("\"rem\""))
            || (path == "/torrents" && (body.contains("\"list\"") || body.contains("\"get\"")));
        if file || (polling && ms < 1000) {
            return;
        }
        if !known_route(path) {
            return self.log_scan(&c.ip, &format!("{} {}", req.method, path));
        }
        let mut what = format!("{} {}", req.method, path);
        if !req.query.is_empty() {
            let parts: Vec<String> = req
                .query
                .iter()
                .map(|(k, v)| {
                    if k == "link" && v.chars().count() > 48 {
                        format!("{}={}…", k, v.chars().take(48).collect::<String>())
                    } else if v.is_empty() {
                        k.clone()
                    } else {
                        format!("{}={}", k, v)
                    }
                })
                .collect();
            what += &format!("?{}", parts.join("&"));
        }
        if !body.is_empty() && path != "/settings" {
            if let Some(at) = body.find("\"action\"") {
                what += &format!(" {}", body[at..].chars().take(24).collect::<String>());
            }
        }
        let user = if c.user.is_some() { format!(" ({})", c.who()) } else { String::new() };
        self.log.add(&format!("HTTP {} — {:.1} с, {}{}", what, ms as f64 / 1000.0, c.ip, user));
    }

    // Сканеры (/.env, /wp-config.php…): первый запрос с адреса — строкой, дальше —
    // сводкой раз в 10 минут
    fn log_scan(&self, who: &str, what: &str) {
        let line = {
            let mut g = self.scans.lock();
            if g.len() > 1000 {
                g.clear();
            }
            match g.get_mut(who) {
                None => {
                    g.insert(who.to_string(), ScanStat { from: Instant::now(), count: 0, paths: Vec::new() });
                    Some(format!("HTTP {} — нет такого адреса (404), {}; дальше такие с этого адреса — сводкой раз в 10 минут", what, who))
                }
                Some(st) => {
                    st.count += 1;
                    if st.paths.len() < 5 {
                        st.paths.push(what.split_once(' ').map(|x| x.1).unwrap_or(what).to_string());
                    }
                    if st.from.elapsed() >= SCAN_EVERY {
                        let l = format!(
                            "HTTP: с {} ещё {} запросов несуществующих адресов за {} мин ({}{}) — похоже на сканер, всем 404",
                            who,
                            st.count,
                            st.from.elapsed().as_secs() / 60,
                            st.paths.join(", "),
                            if st.count > st.paths.len() as i64 { ", …" } else { "" }
                        );
                        st.from = Instant::now();
                        st.count = 0;
                        st.paths.clear();
                        Some(l)
                    } else {
                        None
                    }
                }
            }
        };
        if let Some(l) = line {
            self.log.add(&l);
        }
    }

    async fn route(self: &Arc<Self>, req: &Req, path: &str, c: &Caller) -> Result<Response<Body>, HttpError> {
        if path.starts_with("/api/") {
            return self.api(req, path, c).await;
        }
        match path {
            "/version" => {
                // Без входа — коротко: имя и версия
                let mut w = W::new();
                self.engine.write_version(&mut w, self.port, !c.admin(), self.problems().as_deref());
                return Ok(self.json(req, w.done()));
            }
            // Веб-интерфейс — только admin; без входа на «/» — страница входа
            "" | "/index.html" | "/login" => {
                let page = if c.admin() && path != "/login" { INDEX_HTML } else { LOGIN_HTML };
                return Ok(self.send(req, 200, "text/html; charset=utf-8", page));
            }
            "/log" => {
                if !c.admin() {
                    return Ok(self.unauthorized(req, c));
                }
                // ?prev — журнал прошлого запуска из файла: что было перед падением
                if req.has("prev") {
                    return Ok(match self.log.file().and_then(|f| f.previous()) {
                        Some(p) => self.text(req, 200, p),
                        None => self.text(req, 404, "журнала прошлого запуска нет"),
                    });
                }
                if req.has("after") {
                    let after = req.q("after").and_then(|a| a.parse::<i64>().ok()).unwrap_or(0);
                    return Ok(self.json(req, self.log.json(after)));
                }
                return Ok(self.text(req, 200, self.log.text()));
            }
            _ => {}
        }
        // API TorrServer и потоки: вошедший, зритель мастера (только потоки) или без входа, где можно
        let stream_route = path == "/stream" || path.starts_with("/stream/") || path.starts_with("/play/");
        // Как streamNoAuth у TorrServer: /stream…&play без входа — только файл торрента, который
        // уже есть на сервере (штатный плеер Lampa не шлёт пароль). Добавить новый — со входом
        if c.user.is_none() && c.remote.is_none() && !c.anonymous && stream_route && !path.starts_with("/play/") && req.has("play") {
            return self.stream_no_auth(req, c).await;
        }
        if c.user.is_none() && !(c.remote.is_some() && stream_route) && !c.anonymous {
            return Ok(self.unauthorized(req, c));
        }
        if c.error_code != 0 && c.user.is_none() && c.remote.is_none() {
            return Ok(self.unauthorized(req, c));
        }
        let r = match path {
            "/torrents" => self.torrents(req, c).await?,
            "/cache" => self.cache(req, c)?,
            "/settings" => self.settings_route(req, c)?,
            "/viewed" => self.viewed(req, c)?,
            "/shutdown" => self.text(req, 200, ""),
            _ if path == "/stream" || path.starts_with("/stream/") => self.stream_route(req, c).await?,
            _ if path.starts_with("/play/") => self.play(req, path, c).await?,
            _ if path.starts_with("/download/") => self.download(req, path, c),
            _ => self.text(req, 404, "not found"),
        };
        Ok(r)
    }

    fn body(req: &Req) -> Result<json::Obj, HttpError> {
        json::parse_obj(&req.body_text()).map_err(HttpError::Arg)
    }

    // ==================== торренты по пользователям ====================

    /// Чей список торрентов: вошедшего; без входа — admin; у зрителя мастера списка нет
    fn list_owner(c: &Caller) -> Option<String> {
        if let Some(u) = &c.user {
            return Some(u.login.clone());
        }
        c.remote.is_none().then(|| accounts::ADMIN.to_string())
    }

    fn temp_key(c: &Caller) -> String {
        if let Some(r) = &c.remote {
            return format!("r:{}", r.to_lowercase());
        }
        match Self::list_owner(c) {
            Some(o) => format!("u:{}", o.to_lowercase()),
            None => "?".into(),
        }
    }

    fn mark_temp(&self, c: &Caller, hash: &str) {
        self.temp.lock().entry(hash.to_string()).or_default().insert(Self::temp_key(c));
    }

    fn unmark_temp(&self, c: &Caller, hash: &str) {
        let mut g = self.temp.lock();
        if let Some(set) = g.get_mut(hash) {
            if set.remove(&Self::temp_key(c)) && set.is_empty() {
                g.remove(hash);
            }
        }
    }

    fn is_temp(&self, c: &Caller, hash: &str) -> bool {
        let mut g = self.temp.lock();
        let Some(set) = g.get(hash) else { return false };
        // Закрылся — больше не «открытый без базы»
        if !self.engine.with(hash, |e| e.open).unwrap_or(false) {
            g.remove(hash);
            return false;
        }
        set.contains(&Self::temp_key(c))
    }

    fn own(&self, c: &Caller, hash: &str) -> Option<UserTorrent> {
        self.accounts.own(Self::list_owner(c).as_deref(), hash)
    }

    fn visible(&self, c: &Caller, hash: &str) -> bool {
        c.admin() || self.own(c, hash).is_some() || self.is_temp(c, hash)
    }

    fn status(&self, c: &Caller, hash: &str) -> String {
        let mut w = W::new();
        self.engine.write_status(&mut w, hash, self.own(c, hash).as_ref(), None);
        w.done()
    }

    /// Записать в список пользователя (save) или отметить «открыт без базы»
    fn keep_or_mark(&self, c: &Caller, hash: &str, save: bool, title: Option<&str>, data: Option<&str>, category: Option<&str>, tmdb: i64, seasons: Option<Vec<i64>>) {
        let owner = Self::list_owner(c);
        if let Some(o) = owner.as_deref().filter(|o| save || self.accounts.own(Some(o), hash).is_some()) {
            if let Some(info) = self.engine.info(hash) {
                self.accounts.keep(o, &info, title, data, category, tmdb, seasons);
            }
        } else {
            self.mark_temp(c, hash);
        }
    }

    /// Торрент убран из списка пользователя: больше ни у кого его нет — из движка;
    /// смотрит кто-то другой — только из базы движка, закроется сам
    async fn release(&self, hash: &str, viewer: &str) {
        if !self.accounts.owners(hash).is_empty() {
            return;
        }
        let others_temp = self.temp.lock().get(hash).is_some_and(|s| !s.is_empty());
        if self.streams.others_on(hash, viewer) || others_temp {
            self.engine.unsave(hash);
        } else {
            self.engine.remove_many(&[hash.to_string()]).await;
        }
    }

    /// Несколько торрентов: у пользователя или (from None) у всех — движок закрывает их разом
    async fn remove_torrents(&self, hashes: &[String], from: Option<&str>, viewer: &str) {
        let mut list: Vec<String> = hashes.iter().map(|h| h.trim().to_lowercase()).filter(|h| !h.is_empty()).collect();
        list.dedup();
        if from.is_some() {
            for h in &list {
                self.remove_torrent(h, from, viewer).await;
            }
            return;
        }
        let users = self.accounts.logins();
        for h in &list {
            for u in &users {
                self.accounts.forget(u, h);
            }
            self.temp.lock().remove(h);
        }
        self.engine.remove_many(&list).await;
    }

    /// Убрать торрент из списка пользователя (None — у всех) и, если не нужен, из движка
    async fn remove_torrent(&self, hash: &str, from: Option<&str>, viewer: &str) {
        let hash = hash.trim().to_lowercase();
        if hash.is_empty() {
            return;
        }
        match from {
            Some(u) => {
                self.accounts.forget(u, &hash);
                self.release(&hash, viewer).await;
            }
            None => {
                for u in self.accounts.logins() {
                    self.accounts.forget(&u, &hash);
                }
                self.temp.lock().remove(&hash);
                self.engine.remove_many(&[hash]).await;
            }
        }
    }

    async fn torrents(&self, req: &Req, c: &Caller) -> Result<Response<Body>, HttpError> {
        let o = Self::body(req)?;
        let action = json::get_str(&o, "action").unwrap_or_default();
        let hash = json::get_str(&o, "hash").unwrap_or_default().trim().to_lowercase();
        let s = |k: &str| json::get_str(&o, k);
        let owner = Self::list_owner(c);
        let viewer = c.viewer();
        Ok(match action.as_str() {
            "add" => {
                // Админ добавляет в список другого пользователя (веб-интерфейс: "user")
                let target = match s("user").map(|u| u.trim().to_string()).filter(|u| !u.is_empty() && c.admin()) {
                    Some(u) => match self.accounts.get(&u) {
                        Some(w) => Some(w.login),
                        None => return Ok(self.text(req, 400, "пользователь не найден")),
                    },
                    None => None,
                };
                let save = target.is_some() || (json::get_bool(&o, "save_to_db").unwrap_or(false) && owner.is_some());
                let tmdb = json::tmdb_id(o.get("tmdb_id"));
                let seasons = json::seasons(o.get("seasons"));
                let h = self
                    .engine
                    .add(s("link").as_deref(), s("title").as_deref(), s("poster").as_deref(), s("data").as_deref(), s("category").as_deref(), save)
                    .await?;
                self.engine.set_tmdb(&h, tmdb, seasons.clone());
                match target.as_deref() {
                    Some(u) => {
                        if let Some(info) = self.engine.info(&h) {
                            self.accounts.keep(u, &info, s("title").as_deref(), s("data").as_deref(), s("category").as_deref(), tmdb, seasons);
                        }
                    }
                    None => self.keep_or_mark(c, &h, save, s("title").as_deref(), s("data").as_deref(), s("category").as_deref(), tmdb, seasons),
                }
                self.json(req, self.status(c, &h))
            }
            "get" => {
                if !self.engine.exists(&hash) || !self.visible(c, &hash) {
                    return Ok(self.text(req, 404, "torrent not found"));
                }
                self.json(req, self.status(c, &hash))
            }
            "set" => {
                if !self.engine.exists(&hash) || !self.visible(c, &hash) {
                    return Ok(self.text(req, 404, "torrent not found"));
                }
                // В списке пользователя — его название, data и TMDB; постер общий
                let tmdb = json::tmdb_id(o.get("tmdb_id"));
                let seasons = json::seasons(o.get("seasons"));
                if self.accounts.set_meta(owner.as_deref(), &hash, s("title").as_deref(), s("data").as_deref(), s("category").as_deref(), tmdb, seasons.clone()) {
                    self.engine.set_meta(&hash, None, s("poster").as_deref(), None, None);
                } else {
                    self.engine.set_meta(&hash, s("title").as_deref(), s("poster").as_deref(), s("data").as_deref(), s("category").as_deref());
                    self.engine.set_tmdb(&hash, tmdb, seasons);
                }
                self.text(req, 200, "")
            }
            "rem" => {
                if !self.engine.exists(&hash) {
                    return Ok(self.text(req, 200, ""));
                }
                self.unmark_temp(c, &hash);
                let owned = self.own(c, &hash).is_some();
                // Админ удаляет чужой торрент (его не было в своём списке) — у всех
                if c.admin() && !owned {
                    self.remove_torrent(&hash, None, &viewer).await;
                } else if owned {
                    self.remove_torrent(&hash, owner.as_deref(), &viewer).await;
                } else if self.visible(c, &hash) || !self.engine.with(&hash, |e| e.in_db).unwrap_or(false) {
                    self.release(&hash, &viewer).await;
                }
                self.text(req, 200, "")
            }
            "drop" => {
                if !self.engine.exists(&hash) {
                    return Ok(self.text(req, 200, ""));
                }
                self.unmark_temp(c, &hash);
                // Смотрит кто-то ещё — не закрываем у него из-под ног
                if !self.streams.others_on(&hash, &viewer) {
                    self.engine.drop_torrent(&hash).await;
                }
                self.text(req, 200, "")
            }
            "wipe" => {
                // Только свой список: у админа тоже — чужие удаляются в веб-интерфейсе
                if let Some(o) = owner.as_deref() {
                    for t in self.accounts.own_list(o) {
                        self.remove_torrent(&t.hash, Some(o), &viewer).await;
                    }
                }
                self.text(req, 200, "")
            }
            "list" => {
                let mut w = W::new();
                w.arr();
                if c.admin() {
                    let owners = self.accounts.owners_all();
                    let none = Vec::new();
                    for h in self.engine.list() {
                        let own = self.accounts.own(owner.as_deref(), &h);
                        self.engine.write_status(&mut w, &h, own.as_ref(), Some(owners.get(&h).unwrap_or(&none)));
                    }
                } else {
                    let mut shown: Vec<(i64, String, Option<UserTorrent>)> = Vec::new();
                    let mut seen = HashSet::new();
                    if let Some(o) = owner.as_deref() {
                        for t in self.accounts.own_list(o) {
                            if (self.engine.exists(&t.hash) || self.engine.remember(&t)) && seen.insert(t.hash.clone()) {
                                shown.push((t.timestamp, t.hash.clone(), Some(t)));
                            }
                        }
                    }
                    for h in self.engine.list() {
                        if !seen.contains(&h) && self.is_temp(c, &h) && seen.insert(h.clone()) {
                            let ts = self.engine.with(&h, |e| e.timestamp).unwrap_or(0);
                            shown.push((ts, h, None));
                        }
                    }
                    shown.sort_by(|a, b| b.0.cmp(&a.0));
                    for (_, h, own) in shown {
                        self.engine.write_status(&mut w, &h, own.as_ref(), None);
                    }
                }
                w.end_arr();
                self.json(req, w.done())
            }
            _ => self.text(req, 400, format!("unknown action: {}", action)),
        })
    }

    // ==================== отметки просмотра ====================

    /// Чьи отметки. Как list_owner, но поток без входа там, где вход нужен
    /// (stream_no_auth), — неизвестно чей: не отмечаем никому
    fn views_owner(c: &Caller) -> Option<String> {
        if c.user.is_none() && !c.anonymous && !c.admin() {
            return None;
        }
        Self::list_owner(c)
    }

    // Как у TorrServer: {action: list|set|rem, hash, file_index}; list без hash — все,
    // rem с file_index −1 — весь торрент. Своё: set с time и duration — место в файле, с
    fn viewed(&self, req: &Req, c: &Caller) -> Result<Response<Body>, HttpError> {
        let o = Self::body(req)?;
        let Some(owner) = Self::views_owner(c) else { return Ok(self.json(req, "[]".into())) };
        let hash = json::get_str(&o, "hash").unwrap_or_default().trim().to_lowercase();
        let file = json::get_num(&o, "file_index").unwrap_or(-1);
        let action = json::get_str(&o, "action").unwrap_or_default();
        if matches!(action.as_str(), "set" | "rem") && !(hash.len() == 40 && hash.bytes().all(|b| b.is_ascii_hexdigit())) {
            return Ok(self.text(req, 400, "wrong hash"));
        }
        Ok(match action.as_str() {
            "set" => {
                if file < 0 {
                    return Ok(self.text(req, 400, "wrong file_index"));
                }
                let secs = |k: &str| o.get(k).and_then(|v| v.as_f64()).filter(|v| v.is_finite() && *v >= 0.0);
                let size = self.engine.file_by_id(&hash, file).map(|f| f.length).unwrap_or(0);
                let now = log::unix_now();
                self.accounts.views(&owner, |v| match (secs("time"), secs("duration").filter(|d| *d > 0.0)) {
                    (Some(time), Some(duration)) => v.progress(&hash, file, time, duration, size, now),
                    _ => v.finish(&hash, file, size, now),
                });
                self.text(req, 200, "")
            }
            "rem" => {
                self.accounts.views(&owner, |v| v.remove(&hash, file));
                self.text(req, 200, "")
            }
            _ => {
                let mut w = W::new();
                self.accounts.views(&owner, |v| v.write(&mut w, &hash));
                self.json(req, w.done())
            }
        })
    }

    /// Отдан кусок файла [from, to). Подряд набралось достаточно — это просмотр:
    /// заголовок и индекс в конце файла плеер читает понемногу
    fn note_bytes(&self, v: &Viewing, from: i64, to: i64) {
        let start = {
            let mut g = self.runs.lock();
            if g.len() > 256 {
                g.clear();
            }
            let run = g.entry(v.key.clone()).or_insert((from, from));
            if from < run.0 || from > run.1 + VIEW_GAP || from < run.1 - VIEW_GAP {
                run.0 = from;
            }
            run.1 = to;
            run.0
        };
        if to - start >= VIEW_RUN.max(v.size / 100) {
            self.accounts.views(&v.owner, |x| x.bytes(&v.hash, v.file, to, v.size, log::unix_now()));
        }
    }

    fn cache(&self, req: &Req, c: &Caller) -> Result<Response<Body>, HttpError> {
        let o = Self::body(req)?;
        let hash = json::get_str(&o, "hash").unwrap_or_default().trim().to_lowercase();
        let mut w = W::new();
        if !self.engine.exists(&hash) || !self.visible(c, &hash) || !self.engine.write_cache(&mut w, &hash, json::get_bool(&o, "peers").unwrap_or(false)) {
            return Ok(self.json(req, "{}".into()));
        }
        Ok(self.json(req, w.done()))
    }

    fn settings_route(&self, req: &Req, c: &Caller) -> Result<Response<Body>, HttpError> {
        let o = Self::body(req)?;
        let action = json::get_str(&o, "action").unwrap_or_else(|| "get".into());
        // Настройки общие на сервер: менять — админ (и без входа, где вход выключен)
        if (action == "set" || action == "def") && !c.admin() && !(c.anonymous && c.user.is_none()) {
            let mut c = c.clone();
            c.error = Some("настройки сервера меняет только администратор".into());
            c.error_code = 403;
            return Ok(self.unauthorized(req, &c));
        }
        Ok(match action.as_str() {
            "set" => {
                self.engine.apply_settings(o.get("sets").and_then(|v| v.as_object()));
                self.text(req, 200, "")
            }
            "def" => {
                self.engine.reset_settings();
                self.text(req, 200, "")
            }
            _ => self.json(req, self.engine.settings().to_json()),
        })
    }

    fn download(&self, req: &Req, path: &str, c: &Caller) -> Response<Body> {
        let mb = path["/download/".len()..].parse::<i64>().ok().filter(|m| *m > 0).unwrap_or(1).min(1024);
        let total = mb << 20;
        if req.head() {
            return self.response(req, 200, Some("application/octet-stream"), total, &[], empty());
        }
        // Случайные байты, как у TorrServer: нули сжимает VPN или прокси по пути. Только на
        // время проверки: в покое этот мегабайт был десятой частью памяти службы
        let noise = Bytes::from(accounts::random_bytes(1 << 20));
        let chunks = (total as usize).div_ceil(CHUNK_SIZE);
        let counter = Counted { accounts: self.accounts.clone(), login: c.login().map(String::from), remote: c.remote.clone(), sent: 0 };
        let stream = futures::stream::unfold((0usize, counter), move |(i, mut counter)| {
            let noise = noise.clone();
            async move {
                if i >= chunks {
                    return None;
                }
                let off = (i * CHUNK_SIZE) % noise.len();
                let n = CHUNK_SIZE.min(total as usize - i * CHUNK_SIZE);
                counter.sent += n as i64;
                Some((Ok::<_, std::io::Error>(Frame::data(noise.slice(off..off + n))), (i + 1, counter)))
            }
        });
        self.response(req, 200, Some("application/octet-stream"), total, &[], StreamBody::new(stream).boxed())
    }

    /// Мастер: куда отправить зрителя (None — смотреть здесь)
    fn redirect_to(&self, req: &Req, c: &Caller, path: &str, link: &str, index: Option<&str>) -> Option<Response<Body>> {
        let to = self.balancer.redirect(&c.viewer(), c.login(), &c.who(), c.remote.is_some(), c.local, &self.node_path(req, c, path, link, index))?;
        Some(self.response(req, 302, Some("text/plain; charset=utf-8"), 0, &[("Location", to)], empty()))
    }

    // Ссылка на поток для узла: путь и запрос как пришли, без своих параметров
    // входа; голый хэш — полной ссылкой (с трекерами) из базы
    fn node_path(&self, req: &Req, c: &Caller, path: &str, link: &str, index: Option<&str>) -> String {
        let mut link = link.to_string();
        if let Some(h) = engine::hash_from_link(&link) {
            if !link.to_lowercase().starts_with("magnet:") {
                let full = self.engine.with(&h, |e| e.link.clone()).or_else(|| self.own(c, &h).map(|t| t.link)).unwrap_or_default();
                if !full.is_empty() {
                    link = full;
                }
            }
        }
        let mut s = String::new();
        for seg in path.split('/').filter(|x| !x.is_empty()) {
            s += &format!("/{}", escape(seg));
        }
        s += &format!("?link={}", escape(&link));
        if let Some(i) = index {
            s += &format!("&index={}&play", escape(i));
        }
        for (k, v) in &req.query {
            if k == "link" || k == "token" || k.starts_with("ms_") || (index.is_some() && (k == "index" || k == "play")) {
                continue;
            }
            s += &format!("&{}", escape(k));
            if !v.is_empty() {
                s += &format!("={}", escape(v));
            }
        }
        s
    }

    // /stream?link=…&index=N&play|stat|m3u|preload — как у TorrServer
    async fn stream_route(self: &Arc<Self>, req: &Req, c: &Caller) -> Result<Response<Body>, HttpError> {
        let Some(link) = req.q("link").filter(|l| !l.is_empty()) else {
            return Ok(self.text(req, 400, "link should not be empty"));
        };
        // Мастер: здесь мест нет — на узел, пока торрент здесь даже не открыт
        if !req.has("stat") && !req.has("m3u") {
            if let Some(r) = self.redirect_to(req, c, &req.path, link, None) {
                return Ok(r);
            }
        }
        let save = req.has("save") && Self::list_owner(c).is_some();
        let h = self.engine.add(Some(link), req.q("title"), req.q("poster"), None, None, save).await?;
        let tmdb = json::tmdb_id(req.q("tmdb_id").map(|s| serde_json::Value::String(s.to_string())).as_ref());
        let seasons = json::seasons_q(req.q("seasons"));
        self.engine.set_tmdb(&h, tmdb, seasons.clone());
        self.keep_or_mark(c, &h, save, req.q("title"), None, None, tmdb, seasons);
        let has_info = self.engine.wait_info(&h, INFO_TIMEOUT_MS).await;
        if req.has("stat") {
            return Ok(self.json(req, self.status(c, &h)));
        }
        if !has_info {
            return Ok(self.text(req, 404, "torrent info timeout"));
        }
        if req.has("m3u") {
            return Ok(self.send(req, 200, "audio/x-mpegurl; charset=utf-8", self.m3u(req, c, &h)));
        }
        let index = match req.q("index").and_then(|i| i.trim().parse::<i64>().ok()) {
            Some(i) => i,
            None => {
                // Без номера: единственный файл — он, иначе список
                let files = self.engine.real_files(&h);
                if files.len() != 1 {
                    return Ok(self.send(req, 200, "audio/x-mpegurl; charset=utf-8", self.m3u(req, c, &h)));
                }
                files[0].id
            }
        };
        let Some(f) = self.engine.file_by_id(&h, index).filter(|f| f.fidx.is_some()) else {
            return Ok(self.text(req, 404, "file index out of range"));
        };
        if req.has("preload") {
            // pos=0…1 — продолжение просмотра (MonoServer): греть с этой доли файла
            let from = req
                .q("pos")
                .and_then(|v| v.trim().parse::<f64>().ok())
                .filter(|v| v.is_finite() && *v > 0.0 && *v < 1.0)
                .map(|v| (f.length as f64 * v) as i64)
                .unwrap_or(0);
            // Ждём конца, пока клиент на связи; ушёл — она идёт дальше, как у TorrServer
            let mut rx = self.start_preload(&h, f, from, &req.socket_ip);
            let _ = rx.wait_for(|v| v.is_some()).await;
            return Ok(self.json(req, self.status(c, &h)));
        }
        Ok(self.serve_file(req, c, &h, f).await)
    }

    // /stream?link=<хэш или magnet>&index=N&play без входа: торрента на сервере нет — 401,
    // как и без play; списки пользователей и сведения о торренте не трогаем
    async fn stream_no_auth(self: &Arc<Self>, req: &Req, c: &Caller) -> Result<Response<Body>, HttpError> {
        let Some(hash) = req.q("link").and_then(engine::hash_from_link).filter(|h| self.engine.open(h)) else {
            return Ok(self.unauthorized(req, c));
        };
        if !self.engine.wait_info(&hash, INFO_TIMEOUT_MS).await {
            return Ok(self.text(req, 404, "torrent info timeout"));
        }
        let f = match req.q("index").and_then(|i| i.trim().parse::<i64>().ok()) {
            Some(i) => self.engine.file_by_id(&hash, i),
            None => self.engine.single_file(&hash),
        };
        let Some(f) = f.filter(|f| f.fidx.is_some()) else {
            return Ok(self.text(req, 404, "file index out of range"));
        };
        Ok(self.serve_file(req, c, &hash, f).await)
    }

    fn start_preload(self: &Arc<Self>, hash: &str, f: FileStat, from: i64, who: &str) -> tokio::sync::watch::Receiver<Option<bool>> {
        let mut g = self.preloads.lock();
        if let Some((id, at, rx)) = g.get(hash) {
            if *id == f.id && *at == from && rx.borrow().is_none() {
                return rx.clone();
            }
        }
        let (tx, rx) = tokio::sync::watch::channel(None);
        g.retain(|k, v| k != hash && v.2.borrow().is_none());
        g.insert(hash.to_string(), (f.id, from, rx.clone()));
        drop(g);
        let me = self.clone();
        let hash = hash.to_string();
        let who = who.to_string();
        tokio::spawn(async move {
            let t = Instant::now();
            let at = if from > 0 { format!(" с {} ({:.1} %)", log::mb(from), from as f64 * 100.0 / f.length.max(1) as f64) } else { String::new() };
            me.log.add(&format!("{}: предзагрузка файла {}{}, {}", hash, f.id, at, who));
            // Без клиента не бесконечно: 3 минуты без прогресса — хватит
            let progress = Mutex::new((-1i64, Instant::now()));
            let engine = me.engine.clone();
            let h2 = hash.clone();
            let stalled = move || {
                let b = engine.preloaded_bytes(&h2);
                let mut p = progress.lock();
                if b != p.0 {
                    *p = (b, Instant::now());
                    return false;
                }
                p.1.elapsed() > PRELOAD_STALL
            };
            let ok = me.engine.preload(&hash, &f, from, &stalled).await;
            me.log.add(&format!(
                "{}: предзагрузка {} за {:.1} с, {} из {}",
                hash,
                if ok { "готова" } else { "прервана" },
                t.elapsed().as_secs_f64(),
                log::mb(me.engine.preloaded_bytes(&hash)),
                log::mb(me.engine.preload_size(&hash))
            ));
            let _ = tx.send(Some(ok));
        });
        rx
    }

    // /play/<хэш>/<номер>
    async fn play(self: &Arc<Self>, req: &Req, path: &str, c: &Caller) -> Result<Response<Body>, HttpError> {
        let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
        if parts.len() < 3 {
            return Ok(self.text(req, 400, "use /play/hash/index"));
        }
        let mut hash = parts[1].to_lowercase();
        // На узел — /stream с полной ссылкой: торрента в его базе нет, а голый хэш — только DHT
        if let Some(r) = self.redirect_to(req, c, "/stream", &hash, Some(parts[2])) {
            return Ok(r);
        }
        if !self.engine.open(&hash) {
            hash = self.engine.add(Some(&hash), None, None, None, None, false).await?;
        }
        if self.own(c, &hash).is_none() {
            self.mark_temp(c, &hash);
        }
        if !self.engine.wait_info(&hash, INFO_TIMEOUT_MS).await {
            return Ok(self.text(req, 404, "torrent info timeout"));
        }
        // Как у TorrServer: файл в раздаче один — он, какой бы номер ни пришёл
        let f = match self.engine.single_file(&hash) {
            Some(f) => Some(f),
            None => {
                let Ok(index) = parts[2].parse::<i64>() else {
                    return Ok(self.text(req, 400, "file \"index\" is wrong"));
                };
                self.engine.file_by_id(&hash, index)
            }
        };
        let Some(f) = f.filter(|f| f.fidx.is_some()) else {
            return Ok(self.text(req, 404, "file index out of range"));
        };
        Ok(self.serve_file(req, c, &hash, f).await)
    }

    fn m3u(&self, req: &Req, c: &Caller, hash: &str) -> String {
        let host = req.header("Host").map(|h| h.to_string()).unwrap_or_else(|| format!("127.0.0.1:{}", self.port));
        // Плеер, который откроет плейлист, пароля не знает — ссылки с ключом пользователя
        let auth = match &c.user {
            Some(u) if !c.local => format!("&token={}", u.token),
            _ => String::new(),
        };
        let mut s = String::from("#EXTM3U\n");
        for f in self.engine.real_files(hash) {
            let name = f.path.rsplit('/').next().unwrap_or(&f.path);
            s += &format!("#EXTINF:0,{}\n", name);
            s += &format!("http://{}/stream/{}?link={}&index={}&play{}\n", host, escape(name), hash, f.id, auth);
        }
        s
    }

    async fn serve_file(self: &Arc<Self>, req: &Req, c: &Caller, hash: &str, f: FileStat) -> Response<Body> {
        let total = f.length;
        let (mut start, mut end) = (0i64, total - 1);
        let mut partial = false;
        let range = req.header("Range").map(|r| r.to_string());
        if let Some(r) = range.as_deref().filter(|r| r.len() >= 6 && r[..6].eq_ignore_ascii_case("bytes=")) {
            let spec = r[6..].split(',').next().unwrap_or("").trim();
            if let Some(dash) = spec.find('-') {
                let (a, b) = (&spec[..dash], &spec[dash + 1..]);
                if a.is_empty() {
                    if let Ok(suffix) = b.parse::<i64>() {
                        start = (total - suffix).max(0);
                    }
                } else if let Ok(from) = a.parse::<i64>() {
                    start = from;
                    if let Ok(to) = b.parse::<i64>() {
                        end = to.min(total - 1);
                    }
                }
                partial = true;
            }
            if start >= total || start > end {
                return self.response(req, 416, None, 0, &[("Content-Range", format!("bytes */{}", total))], empty());
            }
        }
        let length = end - start + 1;
        let mut extra = vec![("Accept-Ranges", "bytes".to_string())];
        if partial {
            extra.push(("Content-Range", format!("bytes {}-{}/{}", start, end, total)));
        }
        extra.push(("transferMode.dlna.org", "Streaming".to_string()));
        let code = if partial { 206 } else { 200 };
        let mime = mime_of(&f.path);
        if req.head() || length <= 0 {
            return self.response(req, code, Some(mime), length, &extra, empty());
        }
        // Samsung и XviD/DivX в AVI: до главного читателя — им должен быть последний открытый
        let avi = if (start as u64) < avi::HEAD_SIZE && avi::is_avi(&f.path) && avi::for_client(req.header("User-Agent")) {
            Some(self.avi_patches(hash, &f).await)
        } else {
            None
        };
        let reader = match self.engine.open_reader(hash, &f, start, -1, true, false, &c.ip).await {
            Ok(r) => r,
            Err(e) => return self.text(req, 500, format!("{:#}", e)),
        };
        // Кто смотрит — для «Потоков», счёта зрителей (балансировка) и трафика
        let title = self.engine.with(hash, |e| e.title.clone()).unwrap_or_default();
        let (stream_id, sent_before) = self.streams.begin(StreamInfo::new(
            c.viewer(),
            c.who(),
            c.login().unwrap_or("").to_string(),
            c.remote.clone().unwrap_or_default(),
            hash.to_string(),
            title,
            f.path.clone(),
            f.id,
            c.ip.clone(),
            start,
        ));
        self.log.add(&format!(
            "{}: файл {} с {}{}, {}{}",
            hash,
            f.id,
            log::mb(start),
            if partial { format!(" (Range {})", range.unwrap_or_default()) } else { String::new() },
            c.ip,
            if c.user.is_some() || c.remote.is_some() { format!(" ({})", c.who()) } else { String::new() }
        ));
        let guard = Served {
            http: self.clone(),
            reader,
            done: false,
            blocked: false,
            sent: 0,
            counted: 0,
            start,
            started: Instant::now(),
            stream_id,
            sent_before,
            login: c.login().map(String::from),
            remote: c.remote.clone(),
            ip: c.ip.clone(),
            block_ver: self.blocklist.version(),
            // nomark — веб-плеер: место присылает сам, а читает далеко вперёд
            viewing: Self::views_owner(c).filter(|_| mime.starts_with("video/") && !req.has("nomark")).map(|owner| Viewing {
                key: format!("{}|{}|{}", c.viewer(), hash, f.id),
                owner,
                hash: hash.to_string(),
                file: f.id,
                size: total,
            }),
        };
        let stream = futures::stream::unfold((guard, length, avi), |(mut g, left, avi)| async move {
            // −1 — оборвано: дальше не читаем и «до конца» не считаем
            if left <= 0 {
                if left == 0 {
                    g.finish();
                }
                return None;
            }
            // Адрес заблокировали, пока смотрит, — оборвать
            let ver = g.http.blocklist.version();
            if ver != g.block_ver {
                g.block_ver = ver;
                if g.http.blocklist.matches(&g.ip).is_some() {
                    g.blocked = true;
                    return Some((Err(std::io::Error::other("адрес заблокирован")), (g, -1, avi)));
                }
            }
            // min в i64: на 32-битных left > 4 ГБ в usize заворачивается (см. Engine::read)
            let mut buf = vec![0u8; (CHUNK_SIZE as i64).min(left) as usize];
            match g.http.engine.read(&g.reader, &mut buf).await {
                Ok(n) if n > 0 => {
                    buf.truncate(n);
                    let pos = (g.start + g.sent) as u64;
                    if let Some(at) = avi.as_ref() {
                        if pos < avi::HEAD_SIZE {
                            avi::patch(&mut buf, pos, at);
                        }
                    }
                    g.sent += n as i64;
                    g.http.streams.set_sent(g.stream_id, g.sent_before + g.sent);
                    // Трафик — порциями: в статистике виден и идущий просмотр
                    if g.sent - g.counted >= TRAFFIC_STEP {
                        g.http.accounts.add_http(g.login.as_deref(), g.remote.as_deref(), g.sent - g.counted);
                        g.note_view();
                        g.counted = g.sent;
                    }
                    let left = left - n as i64;
                    if left <= 0 {
                        g.done = true;
                    }
                    Some((Ok(Frame::data(Bytes::from(buf))), (g, left, avi)))
                }
                // Прервано — соединение не продолжаем
                _ => Some((Err(std::io::Error::other("прервано")), (g, -1, avi))),
            }
        });
        self.response(req, code, Some(mime), length, &extra, StreamBody::new(stream).boxed())
    }

    // Хэш:номер файла → смещения FourCC для подмены; разбор — раз на файл
    async fn avi_patches(&self, hash: &str, f: &FileStat) -> Vec<u64> {
        let key = format!("{}:{}", hash, f.id);
        if let Some(v) = self.avi_patches.lock().get(&key) {
            return v.clone();
        }
        let want = (avi::HEAD_SIZE as i64).min(f.length) as usize;
        let mut head = vec![0u8; want];
        let mut got = 0;
        if let Ok(r) = self.engine.open_reader(hash, f, 0, want as i64, false, false, "").await {
            while got < want {
                match self.engine.read(&r, &mut head[got..]).await {
                    Ok(n) if n > 0 => got += n,
                    _ => break,
                }
            }
            self.engine.close_reader(&r, 0);
        }
        let at = avi::find(&head[..got]);
        if got < want {
            return at;
        }
        let mut g = self.avi_patches.lock();
        if g.len() > 256 {
            g.clear();
        }
        g.insert(key, at.clone());
        drop(g);
        if !at.is_empty() {
            self.log.add(&format!("{}: файл {} — AVI с XviD/DivX: FourCC для Samsung подменён на MP4V", hash, f.id));
        }
        at
    }
}

/// Отдача файла: по концу — читатель и поток остаются призраками (плеер сейчас
/// попросит следующий кусок), оборвалась — закрыть сразу. Трафик и строка в журнал
struct Served {
    http: Arc<Http>,
    reader: Arc<engine::Reader>,
    done: bool,
    blocked: bool,
    sent: i64,
    counted: i64,
    start: i64,
    started: Instant,
    stream_id: i64,
    sent_before: i64,
    login: Option<String>,
    remote: Option<String>,
    ip: String,
    block_ver: u64,
    viewing: Option<Viewing>,
}

/// Чей это просмотр и какого файла — для отметок по байтам
struct Viewing {
    key: String,
    owner: String,
    hash: String,
    file: i64,
    size: i64,
}

impl Served {
    /// Отданное с прошлого раза — в отметки просмотра
    fn note_view(&self) {
        if let Some(v) = self.viewing.as_ref().filter(|_| self.sent > self.counted) {
            self.http.note_bytes(v, self.start + self.counted, self.start + self.sent);
        }
    }
    // Отдан до конца: читатель останется призраком (читает Drop)
    fn finish(&mut self) {
        self.done = true;
    }
}

impl Drop for Served {
    fn drop(&mut self) {
        self.http.engine.close_reader(&self.reader, if self.done { READER_LINGER_MS } else { 0 });
        self.http.streams.end(self.stream_id, self.done);
        self.http.accounts.add_http(self.login.as_deref(), self.remote.as_deref(), self.sent - self.counted);
        self.note_view();
        self.http.log.add(&format!(
            "{}: файл {} — {}: отдано {} за {:.1} с, позиция {}",
            self.reader.hash,
            self.reader.file.id,
            if self.done {
                "до конца запроса"
            } else if self.blocked {
                "адрес заблокирован"
            } else {
                "прервано"
            },
            log::mb(self.sent),
            self.started.elapsed().as_secs_f64(),
            log::mb(self.start + self.sent)
        ));
    }
}

/// Отдано /download — в трафик, когда отдача кончилась (или оборвалась)
struct Counted {
    accounts: Arc<Accounts>,
    login: Option<String>,
    remote: Option<String>,
    sent: i64,
}

impl Drop for Counted {
    fn drop(&mut self) {
        self.accounts.add_http(self.login.as_deref(), self.remote.as_deref(), self.sent);
    }
}

enum HttpError {
    Arg(String),
    Other(String),
}

impl From<AddError> for HttpError {
    fn from(e: AddError) -> Self {
        match e {
            AddError::Arg(m) => HttpError::Arg(m),
            AddError::Other(m) => HttpError::Other(m),
        }
    }
}
