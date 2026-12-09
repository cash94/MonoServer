"""Сравнение HTTP API: MonoServer на C# (A) и на Rust (B) — те же запросы,
статус, нужные заголовки и JSON без меняющихся полей (скорость, пиры, время).
Запуск: A=http://127.0.0.1:18190 B=http://127.0.0.1:18191 python3 compare_api.py"""
import http.client, json, os, sys, time, urllib.parse

A = os.environ.get("A", "http://127.0.0.1:18190")
B = os.environ.get("B", "http://127.0.0.1:18191")
LINK = os.environ.get("LINK", "magnet:?xt=urn:btih:43519d14444904f6015e1a0d92018068fb0a49fa&dn=ubuntu-24.04.5.1-desktop-amd64.iso"
                       "&tr=https%3A%2F%2Ftorrent.ubuntu.com%2Fannounce")
HASH = "43519d14444904f6015e1a0d92018068fb0a49fa"
VOLATILE = {"download_speed", "upload_speed", "total_peers", "pending_peers", "active_peers", "connected_seeders",
            "half_open_peers", "bytes_written", "bytes_read", "bytes_read_data", "bytes_read_useful_data",
            "loaded_size", "preloaded_bytes", "timestamp", "Date", "uptime_s", "PeersListenPort"}
HEADERS = ["content-type", "content-length", "content-range", "accept-ranges", "access-control-allow-origin",
           "cache-control", "transfermode.dlna.org", "location", "connection"]


def call(base, method, path, body=None, headers=None):
    u = urllib.parse.urlparse(base)
    c = http.client.HTTPConnection(u.hostname, u.port, timeout=120)
    c.request(method, path, body=body, headers=headers or {})
    r = c.getresponse()
    data = r.read(4096) if method != "HEAD" else b""
    h = {k.lower(): v for k, v in r.getheaders()}
    c.close()
    return r.status, h, data


def norm(x):
    if isinstance(x, dict):
        return {k: norm(v) for k, v in x.items() if k not in VOLATILE}
    if isinstance(x, list):
        return [norm(v) for v in x]
    return x


def show(data):
    try:
        return json.dumps(norm(json.loads(data)), ensure_ascii=False, sort_keys=True)
    except Exception:
        return repr(data[:300])


diffs = 0


def both(title, method, path, body=None, headers=None, keys=None):
    global diffs
    ra = call(A, method, path, body, headers)
    rb = call(B, method, path, body, headers)
    out = []
    if ra[0] != rb[0]:
        out.append("  статус %s ≠ %s" % (ra[0], rb[0]))
    for k in HEADERS:
        if ra[1].get(k) != rb[1].get(k):
            out.append("  %s: %r ≠ %r" % (k, ra[1].get(k), rb[1].get(k)))
    sa, sb = show(ra[2]), show(rb[2])
    if keys:
        try:
            ja, jb = json.loads(ra[2]), json.loads(rb[2])
            sa = json.dumps({k: ja.get(k) for k in keys}, ensure_ascii=False)
            sb = json.dumps({k: jb.get(k) for k in keys}, ensure_ascii=False)
        except Exception:
            pass
    if sa != sb:
        out.append("  A: " + sa[:1500])
        out.append("  B: " + sb[:1500])
    print(("≠ " if out else "= ") + title)
    for l in out:
        print(l)
    diffs += bool(out)
    return ra, rb


def post(path, obj):
    return json.dumps(obj)


def wait_files(base):
    for _ in range(600):
        st, h, d = call(base, "POST", "/torrents", post("", {"action": "get", "hash": HASH}))
        if st == 200 and json.loads(d).get("file_stats"):
            return
        time.sleep(0.2)


both("/echo", "GET", "/echo")
both("OPTIONS", "OPTIONS", "/torrents", headers={"Access-Control-Request-Headers": "X-Test"})
both("/settings get", "POST", "/settings", post("", {"action": "get"}))
both("/torrents list пусто", "POST", "/torrents", post("", {"action": "list"}))
both("/torrents get нет", "POST", "/torrents", post("", {"action": "get", "hash": HASH}))
both("/torrents bad action", "POST", "/torrents", post("", {"action": "zzz"}))
both("/torrents add без link", "POST", "/torrents", post("", {"action": "add"}))
both("/torrents add", "POST", "/torrents", post("", {"action": "add", "link": LINK, "title": "Тест", "save_to_db": True,
                                                       "tmdb_id": 1234, "seasons": "1-2"}),
     keys=["title", "hash", "stat", "stat_string", "tmdb_id", "seasons", "category", "poster"])
wait_files(A)
wait_files(B)
both("/torrents get", "POST", "/torrents", post("", {"action": "get", "hash": HASH}))
both("/torrents list", "POST", "/torrents", post("", {"action": "list"}))
both("/torrents set", "POST", "/torrents", post("", {"action": "set", "hash": HASH, "title": "Новое", "category": "movie"}))
both("/torrents get после set", "POST", "/torrents", post("", {"action": "get", "hash": HASH}))
both("/stream m3u", "GET", "/stream?link=%s&m3u" % HASH, headers={"Host": "h:1"})
both("/stream stat", "GET", "/stream?link=%s&stat" % HASH)
both("/stream без link", "GET", "/stream")
both("/stream HEAD", "HEAD", "/stream/x.iso?link=%s&index=1&play" % HASH)
both("/stream Range 0-99", "GET", "/stream/x.iso?link=%s&index=1&play" % HASH, headers={"Range": "bytes=0-99"})
both("/stream Range хвост", "GET", "/stream/x.iso?link=%s&index=1&play" % HASH, headers={"Range": "bytes=-100"})
both("/stream Range 416", "GET", "/stream/x.iso?link=%s&index=1&play" % HASH, headers={"Range": "bytes=99999999999-"})
both("/stream index 9", "GET", "/stream?link=%s&index=9&play" % HASH)
both("/play HEAD", "HEAD", "/play/%s/1" % HASH)
both("/play коротко", "GET", "/play/%s" % HASH)
both("/cache", "POST", "/cache", post("", {"hash": HASH}),
     keys=["Hash", "Capacity", "PiecesLength", "PiecesCount", "ReadAheadPieces", "BehindPieces"])
both("/cache нет", "POST", "/cache", post("", {"hash": "00"}))
both("/download/1 HEAD", "HEAD", "/download/1")
both("/viewed", "POST", "/viewed", post("", {"action": "list"}))
both("/shutdown", "GET", "/shutdown")
both("404", "GET", "/nope")
both("/torrents drop", "POST", "/torrents", post("", {"action": "drop", "hash": HASH}))
time.sleep(1)
both("/torrents get после drop", "POST", "/torrents", post("", {"action": "get", "hash": HASH}))
both("/torrents rem", "POST", "/torrents", post("", {"action": "rem", "hash": HASH}))
both("/torrents get после rem", "POST", "/torrents", post("", {"action": "get", "hash": HASH}))
print("различий: %d" % diffs)
