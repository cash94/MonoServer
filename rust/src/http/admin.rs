// /api/… — своё у MonoServer (AdminApi.cs):
//   GET  /api/info                — без входа: что это MonoServer, версия, нужен ли вход, кто вошёл
//   POST /api/login {login,password[,web]} → сессия (cookie ms_session — только admin) и ключ
//   POST /api/logout
//   GET  /api/setup; POST {code} — проверить код, POST {code,password} — задать пароль admin
//   GET  /api/setup/code          — код первого входа странице приложения на этом устройстве
//   GET  /api/me                  — вошедший: срок, трафик, ключ для ссылок
//   GET  /api/node/status         — для мастера (X-MonoServer-Key: ключ узла)
// Только admin (веб-интерфейс):
//   GET  /api/users; POST /api/users {action: create|update|delete|wipe|torrents|forget, login, …}
//   GET  /api/traffic?days=N; GET /api/streams
//   GET|POST /api/access {require_auth, lan_without_auth}
//   GET|POST /api/master {enabled, local_max, nodes} | {action:"new_node_key"}
//   POST /api/torrents {action:"remove", hash | hashes:[…][, login]}
//   GET|POST /api/blocklist {action: add|remove, rule | rules:[…], note}
use super::{Body, Http, HttpError, Req};
use crate::accounts;
use crate::auth::{self, Caller};
use crate::blocklist;
use crate::engine;
use crate::json::{self, Obj, W};
use crate::log;
use hyper::{Method, Response};
use std::sync::Arc;

const API_VERSION: &str = "1";
const CLEAR_COOKIE: &str = "ms_session=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0";
const SIGNED_OUT: &str = "ms_out=1; Path=/; HttpOnly; SameSite=Lax; Max-Age=31536000";
const SIGNED_IN: &str = "ms_out=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0";

fn session_cookies(token: &str, expires: i64) -> [(&'static str, String); 2] {
    [("Set-Cookie", format!("ms_session={}; Path=/; HttpOnly; SameSite=Lax; Max-Age={}", token, expires - log::unix_now())), ("Set-Cookie", SIGNED_IN.into())]
}

/// Строки из массива key (или пустой список)
fn strings(o: &Obj, key: &str) -> Vec<String> {
    o.get(key)
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str()).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect())
        .unwrap_or_default()
}

impl Http {
    fn api_error(&self, req: &Req, code: u16, text: &str) -> Response<Body> {
        let mut w = W::new();
        self.json_code(req, code, w.obj().ps("error", text).pi("code", code as i64).end_obj().done(), &[])
    }

    fn api_ok(&self, req: &Req) -> Response<Body> {
        self.json_code(req, 200, "{\"ok\":true}".into(), &[])
    }

    pub(super) async fn api(self: &Arc<Self>, req: &Req, path: &str, c: &Caller) -> Result<Response<Body>, HttpError> {
        match path {
            "/api/info" => return Ok(self.info(req, c)),
            "/api/login" => return self.login(req, c),
            "/api/logout" => {
                self.accounts.end_session(auth::cookie(&req.headers, "ms_session"));
                return Ok(self.json_code(req, 200, "{\"ok\":true}".into(), &[("Set-Cookie", CLEAR_COOKIE.into()), ("Set-Cookie", SIGNED_OUT.into())]));
            }
            "/api/setup" => return self.setup(req, c),
            "/api/setup/code" => return Ok(self.setup_code_for_app(req)),
            "/api/node/status" => return Ok(self.node_status(req)),
            "/api/me" => {
                let me = c.user.as_ref().map(|u| u.login.clone()).or_else(|| c.lan_admin.then(|| accounts::ADMIN.to_string()));
                return Ok(match me.and_then(|l| self.accounts.me(&l, true)) {
                    Some(j) => self.json(req, j),
                    None => self.unauthorized(req, c),
                });
            }
            _ => {}
        }
        if !c.admin() {
            let mut c = c.clone();
            if c.user.is_some() && c.error_code == 0 {
                c.error = Some("только для администратора".into());
                c.error_code = 403;
            }
            return Ok(self.unauthorized(req, &c));
        }
        Ok(match path {
            "/api/users" => return self.users(req, c).await,
            "/api/traffic" => {
                let days = req.q("days").and_then(|d| d.parse::<i64>().ok()).filter(|d| *d > 0).unwrap_or(30).clamp(1, 365);
                let mut w = W::new();
                self.accounts.write_traffic(&mut w, days);
                self.json(req, w.done())
            }
            "/api/streams" => self.streams_list(req),
            "/api/access" => {
                if req.method == Method::POST {
                    let o = Self::body(req)?;
                    self.accounts.set_access(json::get_bool(&o, "require_auth"), json::get_bool(&o, "lan_without_auth"));
                }
                let mut w = W::new();
                self.json(req, w.obj().pb("require_auth", self.accounts.require_auth()).pb("lan_without_auth", self.accounts.lan_without_auth()).end_obj().done())
            }
            "/api/master" => return self.master(req),
            "/api/torrents" => {
                let o = Self::body(req)?;
                if json::get_str(&o, "action").as_deref() != Some("remove") {
                    return Ok(self.api_error(req, 400, "unknown action"));
                }
                let mut from = None;
                if let Some(login) = json::get_str(&o, "login").filter(|l| !l.is_empty()) {
                    match self.accounts.get(&login) {
                        Some(u) => from = Some(u.login),
                        None => return Ok(self.api_error(req, 404, "нет такого пользователя")),
                    }
                }
                let mut hashes = strings(&o, "hashes");
                if hashes.is_empty() {
                    hashes.push(json::get_str(&o, "hash").unwrap_or_default());
                }
                self.remove_torrents(&hashes, from.as_deref(), &c.viewer()).await;
                if hashes.len() > 1 {
                    self.log.add(&format!(
                        "торренты: удалено {}{}",
                        hashes.len(),
                        from.as_ref().map(|f| format!(" у {}", f)).unwrap_or_else(|| " у всех".into())
                    ));
                }
                self.api_ok(req)
            }
            "/api/blocklist" => return self.blocklist_route(req, c),
            _ => self.api_error(req, 404, "not found"),
        })
    }

    fn info(&self, req: &Req, c: &Caller) -> Response<Body> {
        let mut w = W::new();
        w.obj()
            .ps("name", "MonoServer")
            .ps("version", engine::SERVICE_VERSION)
            .ps("echo", &engine::echo_version())
            .ps("api", API_VERSION)
            .pb("auth_required", self.accounts.require_auth() && !c.anonymous)
            .pb("master", self.accounts.master_enabled());
        w.key("auth").arr().str("basic").str("bearer").str("token").end_arr();
        w.key("features").arr().str("users").str("user_torrents").str("traffic").str("balancer").str("torrent_meta").str("preload_pos").end_arr();
        w.key("user");
        if let Some(me) = c.user.as_ref().and_then(|u| self.accounts.me(&u.login, false)) {
            w.raw(&me);
        } else if let Some(r) = &c.remote {
            w.obj().ps("login", r).ps("role", "remote").end_obj();
        } else {
            w.raw("null");
        }
        if let Some(e) = &c.error {
            w.ps("auth_error", e);
        }
        self.json(req, w.end_obj().done())
    }

    fn login(&self, req: &Req, c: &Caller) -> Result<Response<Body>, HttpError> {
        if req.method != Method::POST {
            return Ok(self.api_error(req, 400, "POST {login, password}"));
        }
        if self.auth.blocked(&c.ip) {
            return Ok(self.api_error(req, 429, "слишком много неверных паролей — попробуйте через 10 минут"));
        }
        let o = Self::body(req)?;
        let login = json::get_str(&o, "login").unwrap_or_default();
        let Some(u) = self.accounts.verify(login.trim(), &json::get_str(&o, "password").unwrap_or_default()) else {
            self.auth.fail(&c.ip);
            self.log.add(&format!("вход: неверный логин или пароль «{}», {}", login, c.ip));
            let text = if self.accounts.needs_setup() { "пароль admin ещё не задан — нужен код первого входа из журнала" } else { "неверный логин или пароль" };
            return Ok(self.api_error(req, 401, text));
        };
        self.auth.succeeded(&c.ip);
        if let Some(d) = self.accounts.denied(&u.login) {
            return Ok(self.api_error(req, 403, d));
        }
        if json::get_bool(&o, "web").unwrap_or(false) && !u.admin {
            return Ok(self.api_error(req, 403, "веб-интерфейс — только для администратора (admin)"));
        }
        let mut w = W::new();
        w.obj().pb("ok", true).key("user").raw(&self.accounts.me(&u.login, true).unwrap_or_else(|| "null".into()));
        let mut extra = Vec::new();
        if u.admin {
            let (token, expires) = self.accounts.new_session(&u.login, &c.ip);
            w.ps("session", &token);
            extra.extend(session_cookies(&token, expires));
            self.log.add(&format!("вход: {}, {}", u.login, c.ip));
        }
        Ok(self.json_code(req, 200, w.end_obj().done(), &extra))
    }

    fn setup(&self, req: &Req, c: &Caller) -> Result<Response<Body>, HttpError> {
        if req.method != Method::POST {
            let mut w = W::new();
            return Ok(self.json(req, w.obj().pb("needs_setup", self.accounts.needs_setup()).end_obj().done()));
        }
        if !self.accounts.needs_setup() {
            return Ok(self.api_error(req, 409, "пароль admin уже задан — войдите"));
        }
        if self.auth.blocked(&c.ip) {
            return Ok(self.api_error(req, 429, "слишком много попыток — подождите 10 минут"));
        }
        let o = Self::body(req)?;
        let code = json::get_str(&o, "code");
        let password = json::get_str(&o, "password").filter(|p| !p.is_empty());
        let Some(password) = password else {
            if self.accounts.check_setup_code(code.as_deref()) {
                return Ok(self.api_ok(req));
            }
            self.auth.fail(&c.ip);
            return Ok(self.api_error(req, 401, "неверный код — он в журнале службы, строка «Первый вход в веб-интерфейс»"));
        };
        if let Some(err) = self.accounts.complete_setup(code.as_deref(), Some(&password)) {
            if err.starts_with("неверный код") {
                self.auth.fail(&c.ip);
            }
            return Ok(self.api_error(req, 400, err));
        }
        let (token, expires) = self.accounts.new_session(accounts::ADMIN, &c.ip);
        Ok(self.json_code(req, 200, "{\"ok\":true}".into(), &session_cookies(&token, expires)))
    }

    /// Код первого входа — странице приложения на этом же устройстве (Tizen: журнал
    /// службы на телевизоре не прочитать). Только когда сборка это разрешила, запрос
    /// пришёл прямо с этого устройства (не через прокси) и не со страницы сайта
    fn setup_code_for_app(&self, req: &Req) -> Response<Body> {
        let origin = req.header("Origin").unwrap_or("");
        let app_origin = origin.is_empty() || origin == "null" || origin.to_lowercase().starts_with("file:");
        let direct = req.header("X-Forwarded-For").is_none() && req.header("X-Real-IP").is_none() && req.header("Forwarded").is_none();
        let own = req.socket_ip.parse::<std::net::IpAddr>().is_ok_and(|a| a.is_loopback()) || crate::net::lan_addresses().contains(&req.socket_ip);
        if !self.local_setup_code || !own || !direct || !app_origin {
            return self.api_error(req, 404, "not found");
        }
        let mut w = W::new();
        w.obj().pb("needs_setup", self.accounts.needs_setup());
        if let Some(code) = self.accounts.setup_code() {
            w.ps("code", &code);
        }
        self.json(req, w.end_obj().done())
    }

    fn node_status(&self, req: &Req) -> Response<Body> {
        let key = self.accounts.node_key();
        if key.is_empty() || !accounts::same_text(req.header("X-MonoServer-Key").unwrap_or(""), &key) {
            return self.api_error(req, 403, "нужен ключ узла (X-MonoServer-Key)");
        }
        let mut w = W::new();
        w.obj()
            .ps("name", "MonoServer")
            .ps("version", engine::SERVICE_VERSION)
            .pi("viewers", self.streams.viewers())
            .pi("streams", self.streams.snapshot().len() as i64)
            .pi("http_total", self.accounts.http_total());
        w.key("users").obj();
        for (login, total) in self.accounts.remote_totals() {
            w.pi(&login, total);
        }
        self.json(req, w.end_obj().end_obj().done())
    }

    async fn users(self: &Arc<Self>, req: &Req, c: &Caller) -> Result<Response<Body>, HttpError> {
        if req.method != Method::POST {
            let streams = self.streams.snapshot();
            let mut w = W::new();
            self.accounts.write_users(&mut w, |login| streams.iter().filter(|s| s.login.eq_ignore_ascii_case(login)).count() as i64);
            return Ok(self.json(req, w.done()));
        }
        let o = Self::body(req)?;
        let action = json::get_str(&o, "action").unwrap_or_default();
        let login = json::get_str(&o, "login").unwrap_or_default().trim().to_string();
        let err: Option<String> = match action.as_str() {
            "create" => self.accounts.create_user(
                &login,
                json::get_str(&o, "password").as_deref(),
                &json::get_str(&o, "period").unwrap_or_else(|| "forever".into()),
                json::get_num(&o, "amount").unwrap_or(0),
                json::get_str(&o, "note").as_deref(),
            ),
            "update" => {
                let err = self.accounts.update_user(&login, &o);
                self.auth.forget_logins();
                // Свой пароль сменил админ — его сессии закрылись, эту выдаём заново
                let own = c.user.as_ref().is_some_and(|u| u.login.eq_ignore_ascii_case(&login));
                if err.is_none() && json::get_str(&o, "password").is_some_and(|p| !p.is_empty()) && own && !c.local {
                    let (token, expires) = self.accounts.new_session(&c.user.as_ref().unwrap().login, &c.ip);
                    return Ok(self.json_code(req, 200, "{\"ok\":true}".into(), &session_cookies(&token, expires)));
                }
                err
            }
            "delete" => {
                let r = self.accounts.delete_user(&login);
                self.auth.forget_logins();
                match r {
                    Ok(hashes) => {
                        for h in hashes {
                            self.release(&h, "").await;
                        }
                        None
                    }
                    Err(e) => Some(e),
                }
            }
            "wipe" => match self.accounts.get(&login) {
                None => Some("нет такого пользователя".into()),
                Some(u) => {
                    for t in self.accounts.own_list(&u.login) {
                        self.remove_torrent(&t.hash, Some(&u.login), "").await;
                    }
                    self.log.add(&format!("торренты пользователя {} удалены", u.login));
                    None
                }
            },
            "forget" => match self.accounts.get(&login) {
                None => Some("нет такого пользователя".into()),
                Some(u) => {
                    self.remove_torrent(&json::get_str(&o, "hash").unwrap_or_default(), Some(&u.login), "").await;
                    None
                }
            },
            "torrents" => {
                let Some(u) = self.accounts.get(&login) else { return Ok(self.api_error(req, 404, "нет такого пользователя")) };
                let mut list = self.accounts.own_list(&u.login);
                list.sort_by(|a, b| b.timestamp.cmp(&a.timestamp));
                let mut w = W::new();
                w.arr();
                for t in list {
                    let e = self.engine.with(&t.hash, |e| (e.title.clone(), e.size, e.open, e.poster.clone()));
                    let title = if !t.title.is_empty() {
                        t.title.clone()
                    } else {
                        e.as_ref().map(|x| x.0.clone()).unwrap_or_else(|| t.hash.clone())
                    };
                    w.obj()
                        .ps("hash", &t.hash)
                        .ps("title", &title)
                        .pi("timestamp", t.timestamp)
                        .pi("size", e.as_ref().map(|x| x.1).unwrap_or(0))
                        .pb("active", e.as_ref().is_some_and(|x| x.2))
                        .ps("poster", e.as_ref().map(|x| x.3.as_str()).unwrap_or(""))
                        .end_obj();
                }
                w.end_arr();
                return Ok(self.json(req, w.done()));
            }
            _ => return Ok(self.api_error(req, 400, &format!("unknown action: {}", action))),
        };
        Ok(match err {
            Some(e) => self.api_error(req, 400, &e),
            None => self.api_ok(req),
        })
    }

    fn blocklist_route(&self, req: &Req, c: &Caller) -> Result<Response<Body>, HttpError> {
        if req.method == Method::POST {
            let o = Self::body(req)?;
            let mut list = strings(&o, "rules");
            if list.is_empty() {
                if let Some(r) = json::get_str(&o, "rule").filter(|r| !r.trim().is_empty()) {
                    list.extend(r.split([',', ';', ' ', '\n', '\r', '\t']).filter(|x| !x.is_empty()).map(String::from));
                }
            }
            match json::get_str(&o, "action").as_deref() {
                Some("add") => {
                    if let Err(e) = self.blocklist.add(&list, json::get_str(&o, "note").as_deref(), &c.ip) {
                        return Ok(self.api_error(req, 400, &e));
                    }
                }
                Some("remove") => {
                    self.blocklist.remove(&list);
                }
                _ => return Ok(self.api_error(req, 400, "unknown action")),
            }
        }
        let mut w = W::new();
        w.obj().ps("my_ip", &c.ip).key("rules").arr();
        for r in self.blocklist.rules() {
            w.obj().ps("rule", &r.text).ps("note", &r.note).pi("added", r.added).pi("hits", r.hits).pi("last_hit", r.last_hit).end_obj();
        }
        w.end_arr().key("recent").arr();
        for x in self.blocklist.seen() {
            let rule = self.blocklist.matches(&x.ip);
            w.obj()
                .ps("ip", &x.ip)
                .ps("who", &x.who)
                .ps("what", &x.what)
                .pi("first", x.first)
                .pi("last", x.last)
                .pi("count", x.count)
                .pb("lan", auth::is_lan(&x.ip))
                .pb("blockable", blocklist::blockable(&x.ip))
                .ps("blocked", rule.as_deref().unwrap_or(""))
                .end_obj();
        }
        Ok(self.json(req, w.end_arr().end_obj().done()))
    }

    fn streams_list(&self, req: &Req) -> Response<Body> {
        let now = log::unix_now();
        let mut w = W::new();
        w.obj().pi("viewers", self.streams.viewers()).key("streams").arr();
        for x in self.streams.snapshot() {
            w.obj()
                .pi("id", x.id)
                .ps("who", &x.who)
                .ps("login", &x.login)
                .ps("hash", &x.hash)
                .ps("title", &x.title)
                .ps("file", x.path.rsplit('/').next().unwrap_or(""))
                .pi("file_id", x.file_id)
                .ps("ip", &x.ip)
                .pi("seconds", now - x.started)
                .pi("from", x.from)
                .pi("sent", x.sent)
                .end_obj();
        }
        self.json(req, w.end_arr().end_obj().done())
    }

    fn master(&self, req: &Req) -> Result<Response<Body>, HttpError> {
        if req.method == Method::POST {
            let o = Self::body(req)?;
            if json::get_str(&o, "action").as_deref() == Some("new_node_key") {
                self.accounts.new_node_key();
            } else {
                if let Some(err) = self.accounts.set_master(&o) {
                    return Ok(self.api_error(req, 400, &err));
                }
                self.log.add(&if self.accounts.master_enabled() {
                    format!("балансировка: мастер, здесь до {} зрителей, узлов {}", self.accounts.local_max(), self.accounts.node_list().len())
                } else {
                    "балансировка: выключена".to_string()
                });
            }
        }
        let states = self.balancer.states();
        let mut w = W::new();
        w.obj()
            .pb("enabled", self.accounts.master_enabled())
            .pi("local_max", self.accounts.local_max())
            .pi("viewers", self.streams.viewers())
            .ps("node_key", &self.accounts.node_key())
            .key("nodes")
            .arr();
        for n in self.accounts.node_list() {
            w.obj().ps("id", &n.id).ps("name", &n.name).ps("url", &n.url).ps("key", &n.key).pi("max", n.max).pb("enabled", n.enabled);
            if let Some(st) = states.get(&n.id) {
                w.pb("online", st.online)
                    .ps("error", &st.error)
                    .ps("version", &st.version)
                    .pi("node_viewers", st.viewers)
                    .pi("streams", st.streams)
                    .pi("pending", st.pending)
                    .pi("checked_at", st.checked_at)
                    .pi("latency_ms", st.latency_ms);
            }
            w.end_obj();
        }
        Ok(self.json(req, w.end_arr().end_obj().done()))
    }
}
