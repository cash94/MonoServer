"""Сверка учётных записей и /api/*: MonoServer на C# (A) и на Rust (B) — один и тот же
сценарий на свежих серверах, ответы без меняющихся полей (ключи, время, id).
Запуск: A=http://127.0.0.1:18190 DA=~/ms-rust/dataA B=http://127.0.0.1:18191 DB=~/ms-rust/data python3 compare_auth.py"""
import base64, http.client, json, os, time, urllib.parse

SERVERS = {
    "A": (os.environ.get("A", "http://127.0.0.1:18190"), os.path.expanduser(os.environ.get("DA", "~/ms-rust/dataA"))),
    "B": (os.environ.get("B", "http://127.0.0.1:18191"), os.path.expanduser(os.environ.get("DB", "~/ms-rust/data"))),
}
LINK = ("magnet:?xt=urn:btih:43519d14444904f6015e1a0d92018068fb0a49fa&dn=ubuntu-24.04.5.1-desktop-amd64.iso"
        "&tr=https%3A%2F%2Ftorrent.ubuntu.com%2Fannounce")
HASH = "43519d14444904f6015e1a0d92018068fb0a49fa"
MASK = {"token", "session", "salt", "created", "expires", "first", "last", "added", "node_key", "id", "checked_at",
        "timestamp", "seconds", "latency_ms", "version", "echo", "last_hit", "count", "what",
        "download_speed", "upload_speed", "total_peers", "pending_peers", "active_peers", "connected_seeders",
        "half_open_peers", "bytes_written", "bytes_read", "bytes_read_data", "bytes_read_useful_data",
        "loaded_size", "preloaded_bytes", "preload_size", "stat", "stat_string", "bt_down_total", "bt_down_today",
        "bt_down_30d", "bt_up_total", "bt_up_today", "bt_up_30d", "bt_down", "bt_up",
        "engine", "runtime", "service", "port"}
HEADERS = ["content-type", "www-authenticate", "location"]


def call(name, method, path, body=None, headers=None):
    u = urllib.parse.urlparse(SERVERS[name][0])
    c = http.client.HTTPConnection(u.hostname, u.port, timeout=120)
    c.request(method, path, body=json.dumps(body) if isinstance(body, dict) else body, headers=headers or {})
    r = c.getresponse()
    data = r.read() if method != "HEAD" else b""
    h = {k.lower(): v for k, v in r.getheaders()}
    c.close()
    return r.status, h, data


def norm(x):
    if isinstance(x, dict):
        return {k: ("*" if k in MASK else norm(v)) for k, v in x.items()}
    if isinstance(x, list):
        return [norm(v) for v in x]
    if isinstance(x, str) and "token=" in x:
        return x.split("token=")[0] + "token=*"
    return x


def show(data):
    try:
        return json.dumps(norm(json.loads(data)), ensure_ascii=False, sort_keys=True)
    except Exception:
        try:
            t = data.decode("utf-8")
        except UnicodeDecodeError:
            return "<%d байт>" % len(data)
        return "\n".join(norm(l) for l in t.split("\n"))[:1500]


diffs = 0


def both(title, method, path, body=None, headers=None, hdr=None, bodyf=None):
    """hdr(name), bodyf(name) — заголовки и тело для сервера (свой ключ/cookie/код)"""
    global diffs
    res = {}
    for n in SERVERS:
        h = dict(headers or {})
        if hdr:
            h.update(hdr(n))
        res[n] = call(n, method, path, bodyf(n) if bodyf else body, h)
    ra, rb = res["A"], res["B"]
    out = []
    if ra[0] != rb[0]:
        out.append("  статус %s ≠ %s" % (ra[0], rb[0]))
    for k in HEADERS:
        if ra[1].get(k) != rb[1].get(k):
            out.append("  %s: %r ≠ %r" % (k, ra[1].get(k), rb[1].get(k)))
    if ("set-cookie" in ra[1]) != ("set-cookie" in rb[1]):
        out.append("  set-cookie: %r ≠ %r" % (ra[1].get("set-cookie"), rb[1].get("set-cookie")))
    sa, sb = show(ra[2]), show(rb[2])
    if sa != sb:
        out.append("  A: " + sa[:1500])
        out.append("  B: " + sb[:1500])
    print(("≠ " if out else "= ") + title)
    for l in out:
        print(l)
    diffs += bool(out)
    return res


def basic(login, pw):
    return {"Authorization": "Basic " + base64.b64encode((login + ":" + pw).encode()).decode()}


# Чужой сайт: не своя страница — без «admin из домашней сети»
FOREIGN = {"Sec-Fetch-Site": "cross-site", "X-MonoServer-Web": "1"}
code = {n: open(os.path.join(SERVERS[n][1], "setup-code.txt")).read().strip() for n in SERVERS}

both("/api/setup до пароля", "GET", "/api/setup")
both("/api/info", "GET", "/api/info")
both("/api/me из дома", "GET", "/api/me")
both("/api/me чужой сайт", "GET", "/api/me", headers=FOREIGN)
both("/api/users чужой сайт", "GET", "/api/users", headers=FOREIGN)
both("/api/login до пароля", "POST", "/api/login", {"login": "admin", "password": "x"})
both("/api/setup неверный код", "POST", "/api/setup", {"code": "0000-0000"})
both("/api/setup верный код", "POST", "/api/setup", bodyf=lambda n: {"code": code[n]})
both("/api/setup короткий пароль", "POST", "/api/setup", bodyf=lambda n: {"code": code[n], "password": "123"})
cookie = {}
for n in SERVERS:
    st, h, d = call(n, "POST", "/api/setup", {"code": code[n], "password": "adminpass1"})
    cookie[n] = h.get("set-cookie", "").split(";")[0]
    print("  setup", n, st, d, bool(cookie[n]))
both("/api/setup после", "GET", "/api/setup")
both("/api/login неверный", "POST", "/api/login", {"login": "admin", "password": "nope"})
both("/api/login верный", "POST", "/api/login", {"login": "admin", "password": "adminpass1", "web": True})
both("/api/me по cookie", "GET", "/api/me", headers=FOREIGN, hdr=lambda n: {"Cookie": cookie[n]})
both("users create", "POST", "/api/users", {"action": "create", "login": "vasya", "password": "secret1", "period": "days", "amount": 30, "note": "тест «кавычки»"})
both("users create дубль", "POST", "/api/users", {"action": "create", "login": "VASYA", "password": "secret1"})
both("users create плохой логин", "POST", "/api/users", {"action": "create", "login": "a b", "password": "secret1"})
both("users create короткий пароль", "POST", "/api/users", {"action": "create", "login": "kolya", "password": "1"})
both("users create месяцы", "POST", "/api/users", {"action": "create", "login": "Petya.K", "password": "secret2", "period": "months", "amount": 2})
both("users update blocked", "POST", "/api/users", {"action": "update", "login": "petya.k", "blocked": True, "note": "блок"})
both("users update нет", "POST", "/api/users", {"action": "update", "login": "nobody"})
both("users delete admin", "POST", "/api/users", {"action": "delete", "login": "admin"})
both("users bad action", "POST", "/api/users", {"action": "zzz"})
both("/api/users", "GET", "/api/users")
both("vasya /api/me Basic", "GET", "/api/me", headers=basic("vasya", "secret1"))
both("vasya неверный Basic", "GET", "/api/me", headers=dict(basic("vasya", "bad"), **FOREIGN))
both("petya заблокирован", "GET", "/api/me", headers=basic("Petya.K", "secret2"))
both("vasya /api/users — не админ", "GET", "/api/users", headers=basic("vasya", "secret1"))
both("vasya /api/login web", "POST", "/api/login", {"login": "vasya", "password": "secret1", "web": True})
both("vasya /api/login", "POST", "/api/login", {"login": "vasya", "password": "secret1"})
both("vasya add", "POST", "/torrents", {"action": "add", "link": LINK, "title": "Убунту", "save_to_db": True, "tmdb_id": 42, "seasons": "1,3-4", "data": "{\"x\":1}", "category": "tv"}, headers=basic("vasya", "secret1"))
both("vasya list", "POST", "/torrents", {"action": "list"}, headers=basic("vasya", "secret1"))
both("vasya get", "POST", "/torrents", {"action": "get", "hash": HASH}, headers=basic("vasya", "secret1"))
both("vasya set", "POST", "/torrents", {"action": "set", "hash": HASH, "title": "Новое", "tmdb_id": "77"}, headers=basic("vasya", "secret1"))
both("аноним list (admin)", "POST", "/torrents", {"action": "list"}, headers=FOREIGN)
both("аноним get чужой", "POST", "/torrents", {"action": "get", "hash": HASH}, headers=FOREIGN)
both("admin list (owners)", "POST", "/torrents", {"action": "list"})
both("vasya m3u", "GET", "/stream?link=%s&m3u" % HASH, headers=dict(basic("vasya", "secret1"), Host="h:1"))
both("vasya settings set", "POST", "/settings", {"action": "set", "sets": {}}, headers=basic("vasya", "secret1"))
both("vasya /log", "GET", "/log", headers=basic("vasya", "secret1"))
both("vasya /version", "GET", "/version", headers=basic("vasya", "secret1"))
both("vasya download", "GET", "/download/2", headers=basic("vasya", "secret1"))
tok = {n: json.loads(call(n, "GET", "/api/me", headers=basic("vasya", "secret1"))[2])["token"] for n in SERVERS}
both("неверный ?token=", "GET", "/api/me?token=x", headers=FOREIGN)
both("vasya Bearer", "POST", "/torrents", {"action": "list"}, headers=FOREIGN, hdr=lambda n: {"Authorization": "Bearer " + tok[n]})
both("/api/traffic", "GET", "/api/traffic?days=2")
both("/api/streams", "GET", "/api/streams")
both("access вкл", "POST", "/api/access", {"require_auth": True, "lan_without_auth": False})
both("аноним при входе", "POST", "/torrents", {"action": "list"})
both("аноним при входе, браузер", "GET", "/stream?link=%s&stat" % HASH)
both("аноним /api/info при входе", "GET", "/api/info")
both("admin cookie при входе", "POST", "/torrents", {"action": "get", "hash": HASH}, hdr=lambda n: {"Cookie": cookie[n]})
both("access выкл", "POST", "/api/access", {"require_auth": False, "lan_without_auth": True}, hdr=lambda n: {"Cookie": cookie[n]})
both("blocklist add", "POST", "/api/blocklist", {"action": "add", "rule": "203.0.113.77/24, 198.51.100.7", "note": "сканер"})
both("blocklist add loopback", "POST", "/api/blocklist", {"action": "add", "rule": "127.0.0.1"})
both("blocklist add мусор", "POST", "/api/blocklist", {"action": "add", "rule": "1.2.3"})
both("blocklist add широкая", "POST", "/api/blocklist", {"action": "add", "rules": ["10.0.0.0/4"]})
both("blocklist remove", "POST", "/api/blocklist", {"action": "remove", "rule": "198.51.100.7"})
both("master set", "POST", "/api/master", {"enabled": False, "local_max": 3, "nodes": [{"url": "10.0.0.5:8090/", "key": "abcd", "name": "узел 1", "max": 4}]})
both("master без ключа", "POST", "/api/master", {"nodes": [{"url": "10.0.0.6"}]})
both("master new key", "POST", "/api/master", {"action": "new_node_key"})
nk = {n: json.loads(call(n, "GET", "/api/master")[2])["node_key"] for n in SERVERS}
both("node/status без ключа", "GET", "/api/node/status")
both("node/status с ключом", "GET", "/api/node/status", hdr=lambda n: {"X-MonoServer-Key": nk[n]})
both("users torrents", "POST", "/api/users", {"action": "torrents", "login": "vasya"})
both("api/torrents remove нет пользователя", "POST", "/api/torrents", {"action": "remove", "hash": HASH, "login": "nobody"})
both("api/torrents bad", "POST", "/api/torrents", {"action": "x"})
both("users forget", "POST", "/api/users", {"action": "forget", "login": "vasya", "hash": HASH})
both("vasya list после forget", "POST", "/torrents", {"action": "list"}, headers=basic("vasya", "secret1"))
both("users update пароль vasya", "POST", "/api/users", {"action": "update", "login": "vasya", "password": "secret9", "new_token": True})
both("vasya старый пароль", "GET", "/api/me", headers=dict(basic("vasya", "secret1"), **FOREIGN))
both("vasya новый пароль", "GET", "/api/me", headers=basic("vasya", "secret9"))
both("users delete vasya", "POST", "/api/users", {"action": "delete", "login": "vasya"})
both("/api/users в конце", "GET", "/api/users")
both("logout", "POST", "/api/logout", hdr=lambda n: {"Cookie": cookie[n]})
both("cookie после logout", "GET", "/api/me", headers=FOREIGN, hdr=lambda n: {"Cookie": cookie[n]})
both("404 api", "GET", "/api/nope")
print("различий: %d" % diffs)
