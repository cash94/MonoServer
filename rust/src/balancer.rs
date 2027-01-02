// Кто сейчас смотрит (Streams) и мастер-сервер (Balancer) — Balancer.cs.
//
// Зритель — пользователь (или адрес, если вход выключен), у которого открыт поток
// или был открыт последние 60 с: плеер при перемотке закрывает соединение и тут же
// открывает новое — между ними он всё ещё «смотрит».
//
// Мастер: здесь смотрят уже LocalMax человек — новый зритель получает 302 на узел,
// где есть место (меньше всего занят по доле от его «Макс.»). Кто уже смотрит здесь —
// остаётся здесь; кого уже отправили — туда же и дальше. Узлу зритель приходит с
// подписью (?ms_user&ms_exp&ms_sig, ключ узла). Состояние узлов мастер спрашивает
// раз в 5 с: GET /api/node/status с X-MonoServer-Key.
use crate::accounts::{self, Accounts, NodeConfig};
use crate::json;
use crate::log::{self, Log};
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const VIEWER_WINDOW_MS: i64 = 60000;
/// Сколько поток, отданный до конца запроса, ждёт продолжения того же зрителя
const LINGER_MS: i64 = 15000;
const STICKY_MS: i64 = 10 * 60 * 1000;
const SIGNED_FOR_SEC: i64 = 24 * 3600;

#[derive(Clone)]
pub struct StreamInfo {
    pub id: i64,
    pub viewer: String,
    pub who: String,
    pub login: String,
    pub remote: String,
    pub hash: String,
    pub title: String,
    pub path: String,
    pub ip: String,
    pub file_id: i64,
    pub started: i64,
    pub from: i64,
    pub sent: i64,
    linger_until: i64,
}

impl StreamInfo {
    #[allow(clippy::too_many_arguments)]
    pub fn new(viewer: String, who: String, login: String, remote: String, hash: String, title: String, path: String, file_id: i64, ip: String, from: i64) -> Self {
        StreamInfo { id: 0, viewer, who, login, remote, hash, title, path, ip, file_id, started: 0, from, sent: 0, linger_until: 0 }
    }
}

#[derive(Default)]
struct Reg {
    open: HashMap<i64, StreamInfo>,
    last_seen: HashMap<String, i64>,
    seq: i64,
}

pub struct Streams {
    st: Mutex<Reg>,
    clock: Instant,
}

impl Default for Streams {
    fn default() -> Self {
        Streams { st: Mutex::new(Reg::default()), clock: Instant::now() }
    }
}

impl Streams {
    fn now(&self) -> i64 {
        self.clock.elapsed().as_millis() as i64
    }

    fn prune(&self, r: &mut Reg) {
        let now = self.now();
        r.open.retain(|_, x| x.linger_until == 0 || now < x.linger_until);
    }

    fn expire(&self, r: &mut Reg) {
        let now = self.now();
        r.last_seen.retain(|_, t| now - *t <= VIEWER_WINDOW_MS);
    }

    /// Поток начат: (id, сколько уже отдано, если это продолжение)
    pub fn begin(&self, mut s: StreamInfo) -> (i64, i64) {
        let mut r = self.st.lock();
        self.prune(&mut r);
        let now = self.now();
        // Продолжение: тот же зритель, торрент и файл после запроса, отданного до конца
        let prev = r
            .open
            .values()
            .filter(|x| x.linger_until > 0 && x.viewer == s.viewer && x.hash == s.hash && x.file_id == s.file_id)
            .max_by_key(|x| x.linger_until)
            .map(|x| x.id);
        r.last_seen.insert(s.viewer.clone(), now);
        if let Some(id) = prev {
            let p = r.open.get_mut(&id).unwrap();
            p.linger_until = 0;
            p.who = s.who;
            p.login = s.login;
            p.remote = s.remote;
            p.ip = s.ip;
            return (id, p.sent);
        }
        r.seq += 1;
        s.id = r.seq;
        s.started = log::unix_now();
        r.open.insert(s.id, s);
        (r.seq, 0)
    }

    pub fn set_sent(&self, id: i64, sent: i64) {
        if let Some(s) = self.st.lock().open.get_mut(&id) {
            s.sent = sent;
        }
    }

    /// linger — запрос отдан до конца: поток ждёт продолжения 15 с
    pub fn end(&self, id: i64, linger: bool) {
        let now = self.now();
        let mut r = self.st.lock();
        let viewer = if linger {
            r.open.get_mut(&id).map(|s| {
                s.linger_until = now + LINGER_MS;
                s.viewer.clone()
            })
        } else {
            r.open.remove(&id).map(|s| s.viewer)
        };
        if let Some(v) = viewer {
            r.last_seen.insert(v, now);
        }
    }

    /// Сколько человек смотрит сейчас (с запасом 60 с)
    pub fn viewers(&self) -> i64 {
        let mut r = self.st.lock();
        self.expire(&mut r);
        self.prune(&mut r);
        let mut set: HashSet<&String> = r.last_seen.keys().collect();
        for s in r.open.values() {
            set.insert(&s.viewer);
        }
        set.len() as i64
    }

    pub fn watching(&self, viewer: &str) -> bool {
        let mut r = self.st.lock();
        self.expire(&mut r);
        self.prune(&mut r);
        r.last_seen.contains_key(viewer) || r.open.values().any(|s| s.viewer == viewer)
    }

    /// Торрент сейчас читает кто-то, кроме viewer
    pub fn others_on(&self, hash: &str, viewer: &str) -> bool {
        let mut r = self.st.lock();
        self.prune(&mut r);
        r.open.values().any(|s| s.hash == hash && s.viewer != viewer)
    }

    pub fn snapshot(&self) -> Vec<StreamInfo> {
        let mut r = self.st.lock();
        self.prune(&mut r);
        let mut v: Vec<StreamInfo> = r.open.values().cloned().collect();
        v.sort_by_key(|s| s.id);
        v
    }
}

#[derive(Clone, Default)]
pub struct NodeState {
    pub online: bool,
    pub error: String,
    pub version: String,
    pub viewers: i64,
    pub streams: i64,
    pub pending: i64,
    pub checked_at: i64,
    pub latency_ms: i64,
    config: Option<NodeConfig>,
    /// Отправленные, которых узел может ещё не видеть: до этого времени, мс
    pending_until: Vec<i64>,
}

impl NodeState {
    fn pending_at(&mut self, now: i64) -> i64 {
        self.pending_until.retain(|t| *t > now);
        self.pending_until.len() as i64
    }
}

pub struct Balancer {
    accounts: Arc<Accounts>,
    streams: Arc<Streams>,
    log: Log,
    /// Только когда есть кого спрашивать: у клиента свой список корневых сертификатов
    http: std::sync::OnceLock<reqwest::Client>,
    st: Mutex<(HashMap<String, NodeState>, HashMap<String, (String, i64)>, i64)>,
    polling: AtomicBool,
    clock: Instant,
}

impl Balancer {
    pub fn new(accounts: Arc<Accounts>, streams: Arc<Streams>, log: Log) -> Arc<Balancer> {
        let b = Arc::new(Balancer {
            accounts,
            streams,
            log,
            http: Default::default(),
            st: Mutex::new((HashMap::new(), HashMap::new(), -60000)),
            polling: AtomicBool::new(false),
            clock: Instant::now(),
        });
        let me = b.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(3)).await;
            loop {
                me.clone().poll();
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        });
        b
    }

    fn now(&self) -> i64 {
        self.clock.elapsed().as_millis() as i64
    }

    fn poll(self: Arc<Self>) {
        if !self.accounts.master_enabled() || self.polling.swap(true, Ordering::AcqRel) {
            return;
        }
        let nodes = self.accounts.node_list();
        {
            let mut g = self.st.lock();
            g.0.retain(|k, _| nodes.iter().any(|n| &n.id == k));
            for n in &nodes {
                g.0.entry(n.id.clone()).or_default().config = Some(n.clone());
            }
        }
        tokio::spawn(async move {
            let jobs = nodes.into_iter().filter(|n| n.enabled).map(|n| self.poll_node(n));
            futures::future::join_all(jobs).await;
            self.polling.store(false, Ordering::Release);
        });
    }

    async fn poll_node(&self, n: NodeConfig) {
        let started = self.now();
        let (mut error, mut version, mut viewers, mut count, mut users) = (None::<String>, String::new(), 0, 0, None::<Vec<(String, i64)>>);
        let http = self.http.get_or_init(|| crate::net::http_client().timeout(Duration::from_secs(4)).build().unwrap_or_default());
        match http.get(format!("{}/api/node/status", n.url)).header("X-MonoServer-Key", &n.key).send().await {
            Ok(r) => {
                let code = r.status().as_u16();
                let body = r.text().await.unwrap_or_default();
                if code == 403 {
                    error = Some("неверный ключ узла".into());
                } else if !(200..300).contains(&code) {
                    error = Some(format!("HTTP {}", code));
                } else {
                    match json::parse_obj(&body) {
                        Ok(o) => {
                            version = json::get_str(&o, "version").unwrap_or_default();
                            viewers = json::get_num(&o, "viewers").unwrap_or(0);
                            count = json::get_num(&o, "streams").unwrap_or(0);
                            if let Some(um) = o.get("users").and_then(|v| v.as_object()) {
                                users = Some(um.keys().map(|k| (k.clone(), json::get_num(um, k).unwrap_or(0))).collect());
                            }
                        }
                        Err(e) => error = Some(e),
                    }
                }
            }
            Err(e) => error = Some(if e.is_timeout() { "не ответил за 4 с".into() } else { e.to_string() }),
        }
        if let Some(u) = users {
            self.accounts.add_from_node(&n.id, &u);
        }
        let line = {
            let mut g = self.st.lock();
            let Some(st) = g.0.get_mut(&n.id) else { return };
            let was = st.online;
            st.online = error.is_none();
            st.error = error.clone().unwrap_or_default();
            st.version = version;
            st.viewers = viewers;
            st.streams = count;
            st.checked_at = log::unix_now();
            st.latency_ms = self.now() - started;
            (was != st.online).then(|| {
                format!("балансировка: узел {}{}", name(&n), if st.online { " на связи".to_string() } else { format!(" недоступен — {}", st.error) })
            })
        };
        if let Some(l) = line {
            self.log.add(&l);
        }
    }

    /// Состояние узлов: id → состояние (pending — на сейчас)
    pub fn states(&self) -> HashMap<String, NodeState> {
        let now = self.now();
        let mut g = self.st.lock();
        g.0.iter_mut()
            .map(|(k, s)| {
                let p = s.pending_at(now);
                let mut c = s.clone();
                c.pending = p;
                (k.clone(), c)
            })
            .collect()
    }

    /// Куда отправить зрителя: адрес узла с подписью или None — смотреть здесь.
    /// path_and_query — путь и запрос на узле (без своих параметров входа)
    pub fn redirect(&self, viewer: &str, login: Option<&str>, who: &str, remote: bool, local: bool, path_and_query: &str) -> Option<String> {
        if remote || local || !self.accounts.master_enabled() {
            return None;
        }
        let now = self.now();
        let mut target: Option<NodeConfig> = None;
        {
            let mut g = self.st.lock();
            g.1.retain(|_, v| now <= v.1);
            if let Some((id, _)) = g.1.get(viewer).cloned() {
                if let Some(st) = g.0.get(&id).filter(|s| s.online && s.config.as_ref().is_some_and(|c| c.enabled)) {
                    target = st.config.clone();
                }
            }
        }
        if target.is_none() {
            // Уже смотрит здесь — пусть и дальше здесь (перемотка, следующая серия)
            let local_max = self.accounts.local_max();
            if self.streams.watching(viewer) || self.streams.viewers() < local_max {
                return None;
            }
            let line;
            {
                let mut g = self.st.lock();
                let mut best: Option<(f64, i64, String)> = None;
                for (id, s) in g.0.iter_mut() {
                    let Some(c) = s.config.clone() else { continue };
                    let busy = s.viewers + s.pending_at(now);
                    if !s.online || !c.enabled || c.max <= 0 || busy >= c.max {
                        continue;
                    }
                    let k = (busy as f64 / c.max as f64, s.latency_ms, id.clone());
                    if best.as_ref().is_none_or(|b| k.0 < b.0 || (k.0 == b.0 && k.1 < b.1)) {
                        best = Some(k);
                    }
                }
                match best {
                    None => {
                        if now - g.2 > 60000 {
                            g.2 = now;
                            drop(g);
                            self.log.add(&format!("балансировка: здесь {}+ зрителей, а на узлах мест нет — {} смотрит здесь", local_max, who));
                        }
                        return None;
                    }
                    Some((_, _, id)) => {
                        let s = g.0.get_mut(&id).unwrap();
                        // Узел увидит зрителя, когда тот начнёт смотреть; до тех пор считаем сами
                        s.pending_until.push(now + 20000);
                        let c = s.config.clone().unwrap();
                        line = format!("балансировка: {} → {} (там {} из {})", who, name(&c), s.viewers + s.pending_at(now), c.max);
                        target = Some(c);
                    }
                }
            }
            self.log.add(&line);
        }
        let t = target?;
        self.st.lock().1.insert(viewer.to_string(), (t.id.clone(), now + STICKY_MS));
        let exp = log::unix_now() + SIGNED_FOR_SEC;
        let login = login.unwrap_or("");
        Some(format!(
            "{}{}{}ms_user={}&ms_exp={}&ms_sig={}",
            t.url,
            path_and_query,
            if path_and_query.contains('?') { '&' } else { '?' },
            crate::http::escape(login),
            exp,
            accounts::sign(&t.key, login, exp)
        ))
    }
}

fn name(n: &NodeConfig) -> String {
    if n.name.is_empty() { n.url.clone() } else { n.name.clone() }
}
