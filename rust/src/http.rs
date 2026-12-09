// HTTP API TorrServer MatriX — маршруты и заголовки как у HttpApi.cs: /echo,
// /version, /torrents, /stream, /play, /cache, /settings, /download, /viewed,
// /shutdown, /log, веб-интерфейс. Учётные записи — этап 3 (пока все как admin)
use crate::avi;
use crate::engine::{self, AddError, Engine, FileStat, READER_LINGER_MS};
use crate::json::{self, W};
use crate::log::{self, Log};
use bytes::Bytes;
use http_body_util::{combinators::BoxBody, BodyExt, Full, StreamBody};
use hyper::body::{Frame, Incoming};
use hyper::{HeaderMap, Method, Request, Response, StatusCode};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

type Body = BoxBody<Bytes, std::io::Error>;

const CHUNK_SIZE: usize = 64 * 1024;
const INFO_TIMEOUT_MS: i64 = 60000;
const PRELOAD_STALL: Duration = Duration::from_secs(180);

static INDEX_HTML: &str = include_str!("../../service/web/index.html");
static LOGIN_HTML: &str = include_str!("../../service/web/login.html");

// Как Uri.EscapeDataString: всё, кроме A-Z a-z 0-9 - _ . ~
const ESCAPE: &percent_encoding::AsciiSet =
    &percent_encoding::NON_ALPHANUMERIC.remove(b'-').remove(b'_').remove(b'.').remove(b'~');

fn escape(s: &str) -> String {
    percent_encoding::utf8_percent_encode(s, ESCAPE).to_string()
}

fn decode(s: &str) -> String {
    let s = s.replace('+', " ");
    percent_encoding::percent_decode_str(&s).decode_utf8().map(|c| c.into_owned()).unwrap_or(s)
}

pub struct Http {
    engine: Arc<Engine>,
    log: Log,
    port: u16,
    noise: Bytes,
    preloads: Mutex<HashMap<String, (i64, tokio::sync::watch::Receiver<Option<bool>>)>>,
    avi_patches: Mutex<HashMap<String, Vec<u64>>>,
}

struct Req {
    method: Method,
    query: Vec<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
    keep_alive: bool,
    ip: String,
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

impl Http {
    pub fn new(engine: Arc<Engine>, port: u16) -> Arc<Http> {
        // Случайные байты, как у TorrServer: нули сжимает VPN или прокси по пути
        let mut noise = vec![0u8; 1 << 20];
        let mut x: u64 = 0x9E3779B97F4A7C15 ^ (std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(1));
        for b in noise.iter_mut() {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *b = (x >> 24) as u8;
        }
        Arc::new(Http {
            log: engine.log.clone(),
            engine,
            port,
            noise: Bytes::from(noise),
            preloads: Mutex::new(HashMap::new()),
            avi_patches: Mutex::new(HashMap::new()),
        })
    }

    pub async fn serve(self: Arc<Self>) -> anyhow::Result<()> {
        let listener = match tokio::net::TcpListener::bind((std::net::Ipv6Addr::UNSPECIFIED, self.port)).await {
            Ok(l) => l,
            Err(_) => tokio::net::TcpListener::bind((std::net::Ipv4Addr::UNSPECIFIED, self.port)).await?,
        };
        self.log.add(&format!("HTTP: порт {}", self.port));
        loop {
            let (sock, peer) = match listener.accept().await {
                Ok(x) => x,
                Err(e) => {
                    self.log.add(&format!("HTTP: {}", e));
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            };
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

    async fn handle(self: Arc<Self>, hreq: Request<Incoming>, peer: SocketAddr) -> Response<Body> {
        let (parts, body) = hreq.into_parts();
        let body = match body.collect().await {
            Ok(b) => b.to_bytes(),
            Err(_) => Bytes::new(),
        };
        let raw_path = parts.uri.path();
        let mut query = Vec::new();
        if let Some(q) = parts.uri.query() {
            for kv in q.split('&').filter(|s| !s.is_empty()) {
                let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
                query.push((decode(k), decode(v)));
            }
        }
        let conn = parts.headers.get("connection").and_then(|v| v.to_str().ok()).unwrap_or("").to_ascii_lowercase();
        let keep_alive = !conn.contains("close") && (parts.version == hyper::Version::HTTP_11 || conn.contains("keep-alive"));
        let req = Req {
            method: parts.method,
            query,
            headers: parts.headers,
            body,
            keep_alive,
            ip: peer.ip().to_canonical().to_string(),
        };
        if req.method == Method::OPTIONS {
            return self.response(&req, 204, None, 0, &[], empty());
        }
        let path = raw_path.trim_end_matches('/').to_string();
        match self.route(&req, &path).await {
            Ok(r) => r,
            Err(HttpError::Arg(m)) => self.text(&req, 400, m),
            Err(HttpError::Other(m)) => {
                self.log.add(&format!("HTTP {}: {}", path, m));
                self.text(&req, 500, m)
            }
        }
    }

    async fn route(self: &Arc<Self>, req: &Req, path: &str) -> Result<Response<Body>, HttpError> {
        let r = match path {
            "/echo" => self.text(req, 200, engine::echo_version()),
            "/favicon.ico" => self.response(req, 204, None, 0, &[], empty()),
            "/version" => {
                let mut w = W::new();
                self.engine.write_version(&mut w, self.port, false, None);
                self.json(req, w.done())
            }
            "" | "/index.html" => self.send(req, 200, "text/html; charset=utf-8", INDEX_HTML),
            "/login" => self.send(req, 200, "text/html; charset=utf-8", LOGIN_HTML),
            "/log" => {
                if req.has("after") {
                    let after = req.q("after").and_then(|a| a.parse::<i64>().ok()).unwrap_or(0);
                    self.json(req, self.log.json(after))
                } else {
                    self.text(req, 200, self.log.text())
                }
            }
            "/torrents" => self.torrents(req).await?,
            "/cache" => self.cache(req)?,
            "/settings" => self.settings_route(req)?,
            "/viewed" => self.json(req, "[]".into()),
            "/shutdown" => self.text(req, 200, ""),
            _ if path == "/stream" || path.starts_with("/stream/") => self.stream_route(req).await?,
            _ if path.starts_with("/play/") => self.play(req, path).await?,
            _ if path.starts_with("/download/") => self.download(req, path),
            _ => self.text(req, 404, "not found"),
        };
        Ok(r)
    }

    fn body(req: &Req) -> Result<json::Obj, HttpError> {
        json::parse_obj(&String::from_utf8_lossy(&req.body)).map_err(HttpError::Arg)
    }

    fn status(&self, hash: &str) -> String {
        let mut w = W::new();
        self.engine.write_status(&mut w, hash);
        w.done()
    }

    async fn torrents(&self, req: &Req) -> Result<Response<Body>, HttpError> {
        let o = Self::body(req)?;
        let action = json::get_str(&o, "action").unwrap_or_default();
        let hash = json::get_str(&o, "hash").unwrap_or_default().trim().to_lowercase();
        let s = |k: &str| json::get_str(&o, k);
        Ok(match action.as_str() {
            "add" => {
                let save = json::get_bool(&o, "save_to_db").unwrap_or(false);
                let tmdb = json::tmdb_id(o.get("tmdb_id"));
                let seasons = json::seasons(o.get("seasons"));
                let h = self
                    .engine
                    .add(s("link").as_deref(), s("title").as_deref(), s("poster").as_deref(), s("data").as_deref(), s("category").as_deref(), save)
                    .await?;
                self.engine.set_tmdb(&h, tmdb, seasons);
                self.json(req, self.status(&h))
            }
            "get" => {
                if !self.engine.exists(&hash) {
                    return Ok(self.text(req, 404, "torrent not found"));
                }
                self.json(req, self.status(&hash))
            }
            "set" => {
                if !self.engine.exists(&hash) {
                    return Ok(self.text(req, 404, "torrent not found"));
                }
                let tmdb = json::tmdb_id(o.get("tmdb_id"));
                let seasons = json::seasons(o.get("seasons"));
                self.engine.set_meta(&hash, s("title").as_deref(), s("poster").as_deref(), s("data").as_deref(), s("category").as_deref());
                self.engine.set_tmdb(&hash, tmdb, seasons);
                self.text(req, 200, "")
            }
            "rem" => {
                self.engine.remove_many(&[hash]).await;
                self.text(req, 200, "")
            }
            "drop" => {
                self.engine.drop_torrent(&hash).await;
                self.text(req, 200, "")
            }
            "wipe" => {
                self.engine.wipe().await;
                self.text(req, 200, "")
            }
            "list" => {
                let mut w = W::new();
                w.arr();
                for h in self.engine.list() {
                    self.engine.write_status(&mut w, &h);
                }
                w.end_arr();
                self.json(req, w.done())
            }
            _ => self.text(req, 400, format!("unknown action: {}", action)),
        })
    }

    fn cache(&self, req: &Req) -> Result<Response<Body>, HttpError> {
        let o = Self::body(req)?;
        let hash = json::get_str(&o, "hash").unwrap_or_default().trim().to_lowercase();
        let mut w = W::new();
        if !self.engine.write_cache(&mut w, &hash) {
            return Ok(self.json(req, "{}".into()));
        }
        Ok(self.json(req, w.done()))
    }

    fn settings_route(&self, req: &Req) -> Result<Response<Body>, HttpError> {
        let o = Self::body(req)?;
        let action = json::get_str(&o, "action").unwrap_or_else(|| "get".into());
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

    fn download(&self, req: &Req, path: &str) -> Response<Body> {
        let mb = path["/download/".len()..].parse::<i64>().ok().filter(|m| *m > 0).unwrap_or(1).min(1024);
        let total = mb << 20;
        let noise = self.noise.clone();
        let chunks = (total as usize).div_ceil(CHUNK_SIZE);
        let stream = futures::stream::iter((0..chunks).map(move |i| {
            let off = (i * CHUNK_SIZE) % noise.len();
            let n = CHUNK_SIZE.min(total as usize - i * CHUNK_SIZE);
            Ok::<_, std::io::Error>(Frame::data(noise.slice(off..off + n)))
        }));
        self.response(req, 200, Some("application/octet-stream"), total, &[], StreamBody::new(stream).boxed())
    }

    // /stream?link=…&index=N&play|stat|m3u|preload — как у TorrServer
    async fn stream_route(self: &Arc<Self>, req: &Req) -> Result<Response<Body>, HttpError> {
        let Some(link) = req.q("link").filter(|l| !l.is_empty()) else {
            return Ok(self.text(req, 400, "link should not be empty"));
        };
        let save = req.has("save");
        let h = self.engine.add(Some(link), req.q("title"), req.q("poster"), None, None, save).await?;
        let tmdb = json::tmdb_id(req.q("tmdb_id").map(|s| serde_json::Value::String(s.to_string())).as_ref());
        self.engine.set_tmdb(&h, tmdb, json::seasons_q(req.q("seasons")));
        let has_info = self.engine.wait_info(&h, INFO_TIMEOUT_MS).await;
        if req.has("stat") {
            return Ok(self.json(req, self.status(&h)));
        }
        if !has_info {
            return Ok(self.text(req, 404, "torrent info timeout"));
        }
        if req.has("m3u") {
            return Ok(self.send(req, 200, "audio/x-mpegurl; charset=utf-8", self.m3u(req, &h)));
        }
        let index = match req.q("index").and_then(|i| i.trim().parse::<i64>().ok()) {
            Some(i) => i,
            None => {
                // Без номера: единственный файл — он, иначе список
                let files = self.engine.real_files(&h);
                if files.len() != 1 {
                    return Ok(self.send(req, 200, "audio/x-mpegurl; charset=utf-8", self.m3u(req, &h)));
                }
                files[0].id
            }
        };
        let Some(f) = self.engine.file_by_id(&h, index).filter(|f| f.fidx.is_some()) else {
            return Ok(self.text(req, 404, "file index out of range"));
        };
        if req.has("preload") {
            // Ждём конца, пока клиент на связи; ушёл — она идёт дальше, как у TorrServer
            let mut rx = self.start_preload(&h, f, &req.ip);
            let _ = rx.wait_for(|v| v.is_some()).await;
            return Ok(self.json(req, self.status(&h)));
        }
        Ok(self.serve_file(req, &h, f).await)
    }

    fn start_preload(self: &Arc<Self>, hash: &str, f: FileStat, who: &str) -> tokio::sync::watch::Receiver<Option<bool>> {
        let mut g = self.preloads.lock();
        if let Some((id, rx)) = g.get(hash) {
            if *id == f.id && rx.borrow().is_none() {
                return rx.clone();
            }
        }
        let (tx, rx) = tokio::sync::watch::channel(None);
        g.retain(|k, v| k != hash && v.1.borrow().is_none());
        g.insert(hash.to_string(), (f.id, rx.clone()));
        drop(g);
        let me = self.clone();
        let hash = hash.to_string();
        let who = who.to_string();
        tokio::spawn(async move {
            let t = Instant::now();
            me.log.add(&format!("{}: предзагрузка файла {}, {}", hash, f.id, who));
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
            let ok = me.engine.preload(&hash, &f, &stalled).await;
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
    async fn play(self: &Arc<Self>, req: &Req, path: &str) -> Result<Response<Body>, HttpError> {
        let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
        if parts.len() < 3 {
            return Ok(self.text(req, 400, "use /play/hash/index"));
        }
        let mut hash = parts[1].to_lowercase();
        if !self.engine.open(&hash) {
            hash = self.engine.add(Some(&hash), None, None, None, None, false).await?;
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
        Ok(self.serve_file(req, &hash, f).await)
    }

    fn m3u(&self, req: &Req, hash: &str) -> String {
        let host = req.header("Host").map(|h| h.to_string()).unwrap_or_else(|| format!("127.0.0.1:{}", self.port));
        let mut s = String::from("#EXTM3U\n");
        for f in self.engine.real_files(hash) {
            let name = f.path.rsplit('/').next().unwrap_or(&f.path);
            s += &format!("#EXTINF:0,{}\n", name);
            s += &format!("http://{}/stream/{}?link={}&index={}&play\n", host, escape(name), hash, f.id);
        }
        s
    }

    async fn serve_file(self: &Arc<Self>, req: &Req, hash: &str, f: FileStat) -> Response<Body> {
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
        let reader = match self.engine.open_reader(hash, &f, start, -1, true, false).await {
            Ok(r) => r,
            Err(e) => return self.text(req, 500, format!("{:#}", e)),
        };
        self.log.add(&format!(
            "{}: файл {} с {}{}, {}",
            hash,
            f.id,
            log::mb(start),
            if partial { format!(" (Range {})", range.unwrap_or_default()) } else { String::new() },
            req.ip
        ));
        let guard = Served {
            engine: self.engine.clone(),
            reader,
            done: false,
            sent: 0,
            start,
            started: Instant::now(),
        };
        let stream = futures::stream::unfold((guard, length, avi), |(mut g, left, avi)| async move {
            // −1 — оборвано: дальше не читаем и «до конца» не считаем
            if left <= 0 {
                if left == 0 {
                    g.finish();
                }
                return None;
            }
            let mut buf = vec![0u8; CHUNK_SIZE.min(left as usize)];
            match g.engine.read(&g.reader, &mut buf).await {
                Ok(n) if n > 0 => {
                    buf.truncate(n);
                    let pos = (g.start + g.sent) as u64;
                    if let Some(at) = avi.as_ref() {
                        if pos < avi::HEAD_SIZE {
                            avi::patch(&mut buf, pos, at);
                        }
                    }
                    g.sent += n as i64;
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
        if let Ok(r) = self.engine.open_reader(hash, f, 0, want as i64, false, false).await {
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

/// Отдача файла: по концу — читатель остаётся призраком (плеер сейчас попросит
/// следующий кусок), оборвалась — закрыть сразу. И строка в журнал
struct Served {
    engine: Arc<Engine>,
    reader: Arc<engine::Reader>,
    done: bool,
    sent: i64,
    start: i64,
    started: Instant,
}

impl Served {
    // Отдан до конца: читатель останется призраком (читает Drop)
    fn finish(&mut self) {
        self.done = true;
    }
}

impl Drop for Served {
    fn drop(&mut self) {
        self.engine.close_reader(&self.reader, if self.done { READER_LINGER_MS } else { 0 });
        self.engine.log.add(&format!(
            "{}: файл {} — {}: отдано {} за {:.1} с, позиция {}",
            self.reader.hash,
            self.reader.file.id,
            if self.done { "до конца запроса" } else { "прервано" },
            log::mb(self.sent),
            self.started.elapsed().as_secs_f64(),
            log::mb(self.start + self.sent)
        ));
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
