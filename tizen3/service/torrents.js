// Список торрентов, их состояние и читатели потоков
var fs = require('fs');
var path = require('path');
var http = require('http');
var https = require('https');
var url = require('url');
var parseTorrent = require('parse-torrent');
var Engine = require('./engine');
var compare = require('./order');
var swarm = require('./swarm');
var upnp = require('./upnp');
var roots = require('./roots.json');     // корневые сертификаты новее Node 4

var MB = 1048576;
var PEER_PORT = Number(process.env.MONOSERVER_PEER_PORT) || 42069;
var outerPort = PEER_PORT;     // роутер мог открыть другой
var TICK_MS = 2000;
var IDLE_MS = 60000;           // без читателей — закрыть и отдать память
var GHOST_MS = 10000;          // окно закрытого читателя: плеер сейчас придёт с новым Range
var INFO_LIMIT_MS = 180000;    // метаданных нет — перестать искать
var PRELOAD_HOLD_MS = 60000;
var PRELOAD_LIMIT_MS = 180000;
var SQUEEZED_CACHE = 16 * MB;
var BIG_CACHE = 64 * MB;       // кэш по умолчанию, когда свободно не меньше BIG_CACHE_FREE_MB
var BIG_CACHE_FREE_MB = 200;
var FORGET_MS = 3600000;
var META_KEEP_MS = 14 * 24 * 3600 * 1000;
var STAT = ['Torrent added', 'Torrent getting info', 'Torrent preload', 'Torrent working', 'Torrent closed', 'Torrent in db'];

// У magnet часто нет трекеров, а по одной DHT пиры находятся дольше
var RETRACKERS = [
    'http://retracker.local/announce',
    'http://bt4.t-ru.org/ann?magnet',
    'http://retracker.mgts.by:80/announce',
    'udp://opentor.net:6969',
    'udp://tracker.opentrackr.org:1337/announce',
    'udp://open.stealth.si:80/announce',
    'udp://exodus.desync.com:6969/announce',
    'udp://tracker.torrent.eu.org:451/announce',
    'udp://93.158.213.92:1337/announce',
    'udp://208.83.20.20:6969/announce'
];

// переключатели — тоже числа: 1 или 0
var DEFAULTS = { CacheSize: 32 * MB, PreloadCache: 50, ConnectionsLimit: 35, EnableUTP: 1, EnableUPNP: 1 };
var LIMITS = { CacheSize: [16 * MB, 96 * MB], PreloadCache: [0, 100], ConnectionsLimit: [5, 80], EnableUTP: [0, 1], EnableUPNP: [0, 1] };

var dir = '';
var log = function () {};
var freeMemory = function () { return 0; };
var cacheChosen = false;      // размер кэша задал человек, сам не меняется
var settings = {};
var entries = {};
var squeezed = false;         // телевизору не хватает памяти — кэш меньше

function now() { return Date.now(); }

function writeJson(name, value) {
    var file = path.join(dir, name);
    try {
        fs.writeFileSync(file + '.tmp', JSON.stringify(value));
        fs.renameSync(file + '.tmp', file);
    } catch (e) { log('не записан ' + name + ': ' + e.message); }
}

function readJson(name) {
    try { return JSON.parse(fs.readFileSync(path.join(dir, name), 'utf8')); } catch (e) { return null; }
}

// ---------- список ----------

function saveList() {
    writeJson('db.json', Object.keys(entries).map(function (h) { return entries[h]; })
        .filter(function (e) { return e.inDb; })
        .map(record));
}

function record(e) {
    return {
        hash: e.hash, trackers: e.trackers, title: e.title, poster: e.poster, data: e.data, category: e.category,
        timestamp: e.timestamp, name: e.name, size: e.size, files: e.files, tmdb_id: e.tmdb_id, seasons: e.seasons
    };
}

/** Изменить запись; список на диск — только если в ней что-то поменялось (потоки обращаются сюда постоянно) */
function change(e, fn) {
    var before = e.inDb ? JSON.stringify(record(e)) : '';
    fn();
    if (e.inDb && JSON.stringify(record(e)) !== before) saveList();
}

function createEntry(hash) {
    return {
        hash: hash, trackers: [], title: '', poster: '', data: '', category: '', timestamp: Math.floor(now() / 1000),
        name: '', size: 0, files: [], tmdb_id: 0, seasons: [], inDb: false,
        engine: null, readers: [], waiters: [], preload: null, openedAt: 0, usedAt: now(), idleSince: 0, error: '', failed: 0
    };
}

function metaFile(hash) { return path.join(dir, 'meta', hash + '.info'); }

// ---------- ссылка → хэш, трекеры, метаданные ----------

function fetchFile(link, depth, cb) {
    var done = false;
    function end(e, data) {
        if (done) return;
        done = true;
        cb(e, data);
    }
    var req;
    try {
        var options = url.parse(link);
        if (options.protocol === 'https:') options.ca = roots;
        req = (options.protocol === 'https:' ? https : http).get(options, function (res) {
            var next = res.headers.location;
            if (res.statusCode >= 300 && res.statusCode < 400 && next) {
                res.resume();
                if (depth >= 5) return end(new Error('слишком много переадресаций'));
                if (next.indexOf('magnet:') === 0) return end(null, next);
                return fetchFile(url.resolve(link, next), depth + 1, end);
            }
            if (res.statusCode !== 200) {
                res.resume();
                return end(new Error('HTTP ' + res.statusCode));
            }
            var parts = [], size = 0;
            res.on('data', function (d) {
                size += d.length;
                if (size > 10 * MB) { req.abort(); return end(new Error('файл .torrent слишком большой')); }
                parts.push(d);
            });
            res.on('end', function () { end(null, Buffer.concat(parts)); });
        });
    } catch (e) { return end(e); }
    req.on('error', end);
    req.setTimeout(20000, function () { req.abort(); end(new Error('нет ответа за 20 с')); });
}

function resolveLink(link, cb) {
    link = String(link || '').trim();
    if (!link) return cb(new Error('link should not be empty'));
    if (/^https?:/i.test(link)) {
        return fetchFile(link, 0, function (e, data) {
            if (e) return cb(new Error('не скачан .torrent: ' + e.message));
            parse(data, cb);
        });
    }
    if (/^[a-z2-7]{32}$/i.test(link)) link = 'magnet:?xt=urn:btih:' + link;
    parse(link, cb);
}

function parse(source, cb) {
    var t;
    try { t = parseTorrent(source); } catch (e) { return cb(new Error('не разобрать ссылку: ' + e.message)); }
    if (!t || !/^[a-f0-9]{40}$/.test(t.infoHash || '')) return cb(new Error('в ссылке нет хэша торрента'));
    cb(null, { hash: t.infoHash, name: t.name ? String(t.name) : '', trackers: t.announce || [], metadata: t.infoBuffer || null });
}

// ---------- открыть и закрыть ----------

// Свободная память у телевизоров разная и меняется, поэтому кэш выбирается заново, пока ничего не открыто
function chooseCache(reset) {
    if (cacheChosen || (!reset && Object.keys(entries).some(function (h) { return entries[h].engine; }))) return;
    var free = freeMemory(), size = free >= BIG_CACHE_FREE_MB ? BIG_CACHE : DEFAULTS.CacheSize;
    if (size === settings.CacheSize) return;
    settings.CacheSize = size;
    log('свободно ' + free + ' МБ — кэш ' + size / MB + ' МБ');
}

function open(e) {
    if (e.engine) return;
    chooseCache();
    var metadata = null;
    try { metadata = fs.readFileSync(metaFile(e.hash)); } catch (err) {}

    var trackers = e.trackers.slice(0, 20);
    var engine = e.engine = new Engine(e.hash, {
        metadata: metadata, trackers: trackers, retrackers: RETRACKERS.filter(function (t) { return trackers.indexOf(t) < 0; }),
        connections: settings.ConnectionsLimit, port: outerPort
    });
    e.openedAt = e.idleSince = now();
    e.error = '';
    log(e.hash + ': открыт' + (metadata ? ', метаданные из кэша' : ''));

    engine.on('ready', function () {
        var t = engine.torrent;
        change(e, function () {
            e.name = t.name;
            e.size = t.length;
            if (!e.title) e.title = t.name;
            e.files = t.files.map(function (f) { return { path: f.path.split(path.sep).join('/'), length: f.length, offset: f.offset, id: 0 }; })
                .sort(function (a, b) { return compare(a.path, b.path); });
            e.files.forEach(function (f, i) { f.id = i + 1; });
        });
        if (!metadata) {
            try { fs.writeFileSync(metaFile(e.hash), engine.metadata); } catch (err) { log('метаданные не записаны: ' + err.message); }
            log(e.hash + ': метаданные за ' + Math.round((now() - e.openedAt) / 100) / 10 + ' с');
        }
        if (engine.private) log(e.hash + ': закрытый торрент — пиры только от его трекеров');
        wake(e, null);
        updateWindows(e);
    });
    engine.on('failed', function (err) {
        // битый кэш метаданных — взять их у пиров
        try { fs.unlinkSync(metaFile(e.hash)); } catch (err2) {}
        close(e, err.message);
    });
    engine.on('piece', function () { serveWaiting(e); });
    engine.on('invalid', function (index) { e.failed++; log(e.hash + ': битый кусок ' + index); });
}

function wake(e, err) {
    var list = e.waiters;
    e.waiters = [];
    list.forEach(function (w) { clearTimeout(w.timer); w.cb(err); });
}

function close(e, reason) {
    if (!e.engine) return;
    e.engine.destroy();
    e.engine = null;
    e.error = reason || '';
    log(e.hash + ': закрыт' + (reason ? ' — ' + reason : ''));
    var err = new Error(reason || 'торрент закрыт');
    wake(e, err);
    finishPreload(e);
    e.readers.slice().forEach(function (r) {
        r.closed = true;
        var cb = r.wait;
        r.wait = null;
        if (cb) cb(err);
    });
    e.readers = [];
}

function waitInfo(e, ms, cb) {
    open(e);
    if (e.engine.torrent) return cb(null);
    var w = { cb: cb, timer: null };
    w.timer = setTimeout(function () {
        var i = e.waiters.indexOf(w);
        if (i >= 0) e.waiters.splice(i, 1);
        cb(new Error('torrent info timeout'));
    }, ms);
    e.waiters.push(w);
}

// ---------- читатели ----------

function pieceLimit(e) {
    var n = Math.floor((squeezed ? Math.min(settings.CacheSize, SQUEEZED_CACHE) : settings.CacheSize) / e.engine.torrent.pieceLength);
    // обычно не меньше трёх: один играет, один собирается, один — у второго запроса плеера;
    // памяти мало — двух
    return Math.max(squeezed ? 2 : 3, n, e.readers.length + 1);
}

function pieceAt(e, offset) { return Math.floor(offset / e.engine.torrent.pieceLength); }

function updateWindows(e) {
    if (!e.engine || !e.engine.torrent) return;
    var limit = pieceLimit(e), windows = [], critical = [];
    var free = limit >= 5 ? limit - 1 : limit;   // один пройденный кусок остаётся: плеер перечитывает
    // главный — открытый последним; прочим по одному куску под их позицией
    for (var i = e.readers.length - 1; i >= 0; i--) {
        var r = e.readers[i];
        var from = pieceAt(e, r.file.offset + r.pos);
        var last = pieceAt(e, r.file.offset + r.end);
        var count = i === e.readers.length - 1 ? Math.max(1, free - (e.readers.length - 1)) : 1;
        windows.push({ from: from, to: Math.min(last, from + count - 1), reader: r });
        if (r.wait) critical.push(from);
    }
    var p = e.preload;
    if (p && !e.readers.length) {
        var head = pieceAt(e, p.file.offset + p.from), tail = pieceAt(e, p.file.offset + p.file.length - 1);
        windows.push({ from: head, to: Math.min(tail, head + p.count - 1) });
        if (tail > head + p.count - 1) windows.push({ from: tail, to: tail });
        critical.push(head);
        p.windows = windows;
    }
    e.behind = limit - free;
    e.engine.setWindows(windows, critical, limit);
}

function dropGhosts(e, force) {
    e.readers = e.readers.filter(function (r) { return !r.ghost || (!force && now() - r.ghost < GHOST_MS); });
}

var readerSeq = 0;

function openReader(e, file, start, end, from) {
    dropGhosts(e, true);
    finishPreload(e);
    var r = { id: ++readerSeq, from: from, file: file, pos: start, end: end, wait: null, ghost: 0, closed: false, opened: now(), sent: 0 };
    e.readers.push(r);
    e.idleSince = 0;
    // чужие торренты без зрителей держат память зря
    Object.keys(entries).forEach(function (h) {
        var other = entries[h];
        if (other !== e && other.engine && !other.readers.length && !other.preload && !other.waiters.length) close(other);
    });
    updateWindows(e);
    return r;
}

function closeReader(e, r) {
    if (r.closed) return;
    r.closed = true;
    r.wait = null;
    r.ghost = now();
}

/** Следующая порция файла: cb(ошибка, буфер, hold) — одна за раз; отправив, hold.n-- */
function readNext(e, r, max, cb) {
    if (r.closed || !e.engine) return cb(new Error('прервано'));
    var offset = r.file.offset + r.pos;
    var index = pieceAt(e, offset);
    var piece = e.engine.read(index);
    if (!piece) {
        r.wait = function (err) {
            if (err) return cb(err);
            readNext(e, r, max, cb);
        };
        updateWindows(e);
        return;
    }
    var from = offset - index * e.engine.torrent.pieceLength;
    var size = Math.min(max, piece.length - from, r.end - r.pos + 1);
    r.pos += size;
    r.sent += size;
    piece.hold.n++;
    var data = piece.buffer.slice(from, from + size), hold = piece.hold;
    if (r.pos <= r.end && pieceAt(e, r.file.offset + r.pos) !== index) updateWindows(e);
    cb(null, data, hold);
}

function serveWaiting(e) {
    e.readers.slice().forEach(function (r) {
        var cb = r.wait;
        if (!cb || !e.engine || !e.engine.read(pieceAt(e, r.file.offset + r.pos))) return;
        r.wait = null;
        cb(null);
    });
    checkPreload(e);
}

// ---------- предзагрузка ----------

function preload(e, file, share, cb) {
    if (e.readers.some(function (r) { return !r.ghost; })) return cb();
    dropGhosts(e, true);
    finishPreload(e);
    var length = e.engine.torrent.pieceLength;
    var bytes = settings.CacheSize * settings.PreloadCache / 100;
    var room = pieceLimit(e) - 1;     // последнее место — под конец файла
    e.preload = {
        file: file, from: Math.floor(file.length * share), count: Math.min(room, Math.max(1, Math.round(bytes / length))),
        started: now(), ready: 0, cb: cb, windows: []
    };
    updateWindows(e);
    checkPreload(e);
}

function preloadBytes(e) {
    var p = e.preload, done = 0, total = 0;
    if (!p || !e.engine) return { done: 0, total: 0 };
    p.windows.forEach(function (w) {
        for (var i = w.from; i <= w.to; i++) {
            total += e.engine.pieces[i].length;
            done += e.engine.pieces[i].length - e.engine.pieces[i].missing;
        }
    });
    return { done: done, total: total };
}

function checkPreload(e) {
    var p = e.preload;
    if (!p || p.ready || !e.engine || !e.engine.torrent) return;
    var ready = p.windows.every(function (w) {
        for (var i = w.from; i <= w.to; i++) if (!e.engine.pieces[i].done) return false;
        return true;
    });
    if (!ready) return;
    p.ready = now();
    log(e.hash + ': предзагрузка за ' + Math.round((p.ready - p.started) / 100) / 10 + ' с');
    var cb = p.cb;
    p.cb = null;
    if (cb) cb();
}

function finishPreload(e) {
    var p = e.preload;
    if (!p) return;
    e.preload = null;
    if (p.cb) p.cb();
}

// ---------- раз в две секунды ----------

function tick() {
    Object.keys(entries).forEach(function (h) {
        var e = entries[h];
        if (!e.engine) {
            // не сохранён в список и давно не нужен; метаданные на диске остаются — откроется быстро
            if (!e.inDb && now() - e.usedAt > FORGET_MS) delete entries[h];
            return;
        }
        e.usedAt = now();
        if (!e.engine.torrent) {
            if (now() - e.openedAt > INFO_LIMIT_MS) close(e, 'метаданные не получены за 3 мин');
            return;
        }
        var before = e.readers.length;
        dropGhosts(e, false);
        var p = e.preload;
        if (p && now() - (p.ready || p.started) > (p.ready ? PRELOAD_HOLD_MS : PRELOAD_LIMIT_MS)) finishPreload(e);
        if (e.readers.length !== before) updateWindows(e);
        if (e.readers.length || e.preload || e.waiters.length) { e.idleSince = 0; return; }
        if (!e.idleSince) { e.idleSince = now(); updateWindows(e); }
        else if (now() - e.idleSince > IDLE_MS) close(e);
    });
}

// ---------- наружу ----------

function clean(v) { return typeof v === 'string' ? v : ''; }

function setMeta(e, o) {
    ['title', 'poster', 'data', 'category'].forEach(function (key) { if (typeof o[key] === 'string' && o[key]) e[key] = o[key]; });
    var tmdb = parseInt(o.tmdb_id, 10);
    if (tmdb > 0) e.tmdb_id = tmdb;
    if (Array.isArray(o.seasons)) e.seasons = o.seasons.map(Number).filter(function (n) { return n >= 0; });
}

function add(link, o, save, cb) {
    resolveLink(link, function (err, r) {
        if (err) return cb(err);
        var e = entries[r.hash] || (entries[r.hash] = createEntry(r.hash));
        e.usedAt = now();
        change(e, function () {
            r.trackers.forEach(function (t) { if (e.trackers.indexOf(t) < 0) e.trackers.push(t); });
            setMeta(e, o);
            if (!e.title) e.title = r.name;
            if (save) e.inDb = true;
        });
        if (r.metadata && !fs.existsSync(metaFile(r.hash))) try { fs.writeFileSync(metaFile(r.hash), r.metadata); } catch (err2) {}
        open(e);
        cb(null, e);
    });
}

function remove(hash) {
    var e = entries[hash];
    if (!e) return;
    close(e, 'удалён');
    delete entries[hash];
    try { fs.unlinkSync(metaFile(hash)); } catch (err) {}
    if (e.inDb) saveList();
}

function drop(hash) {
    var e = entries[hash];
    if (e) close(e);
}

function stat(e) {
    if (!e.engine) return e.inDb ? 5 : 4;
    if (!e.engine.torrent) return 1;
    return e.preload && !e.preload.ready ? 2 : 3;
}

function status(e) {
    var code = stat(e);
    var files = e.files.map(function (f) { return { id: f.id, path: f.path, length: f.length }; });
    var out = {
        title: e.title, category: e.category, poster: e.poster,
        data: e.data || (files.length ? JSON.stringify({ TorrServer: { Files: files } }) : ''),
        timestamp: e.timestamp, name: e.name, hash: e.hash, stat: code, stat_string: STAT[code], torrent_size: e.size, seasons: e.seasons
    };
    if (e.tmdb_id) out.tmdb_id = e.tmdb_id;
    if (e.error) out.error = e.error;
    if (e.engine) {
        var swarm = e.engine.swarm, p = preloadBytes(e), filled = e.engine.filled();
        out.loaded_size = filled;
        out.preloaded_bytes = p.total ? p.done : filled;
        out.preload_size = p.total;
        out.download_speed = swarm.downloadSpeed();
        out.upload_speed = swarm.uploadSpeed();
        out.total_peers = swarm.known;
        out.pending_peers = swarm.queued();
        out.active_peers = swarm.wires.length;
        out.connected_seeders = swarm.wires.filter(function (w) { return e.engine.isSeeder(w); }).length;
        out.half_open_peers = Math.max(0, swarm.connections.length - swarm.wires.length);
        out.bytes_written = swarm.uploaded;
        out.bytes_read = out.bytes_read_data = out.bytes_read_useful_data = swarm.downloaded;
    }
    if (files.length) out.file_stats = files;
    return out;
}

/** Кто читает: позиция, окно и сколько в нём уже готово подряд — для вкладки «Кэш» */
function readerInfo(e, w, main) {
    var r = w.reader, file = r ? r.file : e.preload.file, length = e.engine.torrent.pieceLength;
    var pos = r ? r.pos : e.preload.from, ready = 0, last = w.from - 1;
    for (var i = w.from; i <= w.to; i++) {
        if (!e.engine.pieces[i].done) continue;
        ready++;
        if (last === i - 1) last = i;
    }
    function ahead(piece) { return Math.max(0, Math.min(file.length, (piece + 1) * length - file.offset) - pos); }
    return {
        Start: w.from, End: w.to, Reader: w.from, Kind: !r ? 'preload' : r.ghost ? 'ghost' : 'watch', Primary: main, Seq: r ? r.id : 0,
        Path: file.path, FileOffset: file.offset, FileLength: file.length, Pos: pos, Window: ahead(w.to), Ahead: ahead(last),
        WindowPieces: w.to - w.from + 1, WindowReady: ready
    };
}

var CLIENTS = { UT: 'µTorrent', UM: 'µTorrent Mac', UW: 'µTorrent Web', qB: 'qBittorrent', TR: 'Transmission', LT: 'libtorrent', lt: 'rTorrent', DE: 'Deluge', AZ: 'Vuze', BI: 'BiglyBT', BC: 'BitComet', KT: 'KTorrent', MG: 'MediaGet', TS: 'TorrServer', GT: 'TorrServer', WW: 'WebTorrent', ZO: 'Zona' };

function clientName(id) {
    var m = /^-([A-Za-z]{2})(\w)(\w)(\w)/.exec(id || '');
    return m ? (CLIENTS[m[1]] || m[1]) + ' ' + [m[2], m[3], m[4]].join('.') : '';
}

function peersInfo(e) {
    var total = e.engine.pieces.length;
    return e.engine.swarm.wires.map(function (w) {
        var have = 0;
        for (var i = 0; i < total; i++) if (w.peerPieces[i]) have++;
        return {
            Address: w.peerAddress, Client: clientName(w.remoteId), Down: w.downloadSpeed(), Up: w.uploadSpeed(), Received: w.downloaded,
            Have: total ? have * 100 / total : 0, Requests: w.requests.length, Seeder: total > 0 && have === total, Incoming: !!w.incoming, Choking: w.peerChoking,
            Utp: !!w.utp, Encrypted: w.encrypted
        };
    });
}

/** Соединения плееров: кто, что и сколько получил */
function streams() {
    var out = [];
    Object.keys(entries).forEach(function (h) {
        entries[h].readers.forEach(function (r) {
            if (r.ghost) return;
            out.push({ id: r.id, hash: h, title: entries[h].title, file: r.file.path, ip: r.from || '', sent: r.sent, seconds: Math.round((now() - r.opened) / 1000) });
        });
    });
    return out;
}

function cacheInfo(e, peers) {
    // Closed — веб-интерфейсу: торрент закрыт, а не ждёт метаданные
    if (!e.engine || !e.engine.torrent) return { Hash: e.hash, Closed: !e.engine, Capacity: settings.CacheSize, Filled: 0, PiecesLength: 0, PiecesCount: 0, Pieces: {}, Readers: [], Torrent: status(e) };
    var pieces = {};
    e.engine.pieces.forEach(function (p, i) {
        if (p.buffer) pieces[i] = { Id: i, Length: p.length, Size: p.length - p.missing, Completed: p.done, Priority: 0 };
    });
    var length = e.engine.torrent.pieceLength;
    var windows = e.engine.windows, limit = pieceLimit(e), out = {
        Hash: e.hash, Capacity: limit * length, Filled: e.engine.filled(), PiecesLength: length, PiecesCount: e.engine.pieces.length,
        Pieces: pieces, Torrent: status(e), BehindPieces: e.behind || 0, ReadAheadPieces: limit - (e.behind || 0),
        // второе окно предзагрузки — последний кусок файла, читателем не считается
        Readers: windows.filter(function (w, i) { return w.reader || (e.preload && i === 0); }).map(function (w, i) { return readerInfo(e, w, i === 0); })
    };
    if (peers) out.Peers = peersInfo(e);
    return out;
}

function publicSettings() {
    return {
        CacheSize: settings.CacheSize, ReaderReadAHead: 95, PreloadCache: settings.PreloadCache, ConnectionsLimit: settings.ConnectionsLimit,
        TorrentDisconnectTimeout: IDLE_MS / 1000, PeersListenPort: PEER_PORT, EnableDHT: true, EnableUPNP: !!settings.EnableUPNP, DisableUPNP: !settings.EnableUPNP,
        EnableUTP: !!settings.EnableUTP, DisableUTP: !settings.EnableUTP, EnableIPv6: false, DownloadRateLimit: 0, UploadRateLimit: 0, RetrackersMode: 1, ResponsiveMode: false, UseDisk: false
    };
}

function applySettings(sets) {
    var auto = settings.CacheSize;
    // у TorrServer выключатели обратные (DisableUTP); решает тот из двух, который сдвинули
    if (sets) ['UTP', 'UPNP'].forEach(function (name) {
        var off = sets['Disable' + name], on = sets['Enable' + name];
        if (off !== undefined && !off !== !!settings['Enable' + name] && (on === undefined || !!on === !!settings['Enable' + name])) sets['Enable' + name] = !off;
    });
    Object.keys(DEFAULTS).forEach(function (key) {
        var v = sets ? Number(sets[key]) : DEFAULTS[key];
        if (sets && !(sets[key] !== undefined && v >= 0)) return;
        settings[key] = Math.round(Math.max(LIMITS[key][0], Math.min(LIMITS[key][1], v)));
    });
    // клиенты присылают настройки целиком: прежний размер кэша — ещё не выбор человека
    if (!sets) {
        cacheChosen = false;
        chooseCache(true);
    } else if (settings.CacheSize !== auto) cacheChosen = true;
    var saved = {};
    Object.keys(settings).forEach(function (key) { if (key !== 'CacheSize' || cacheChosen) saved[key] = settings[key]; });
    writeJson('settings.json', saved);
    applyNetwork();
    Object.keys(entries).forEach(function (h) { updateWindows(entries[h]); });
}

function applyNetwork() {
    swarm.setUtp(!!settings.EnableUTP, PEER_PORT, function (e) { log('uTP, порт ' + PEER_PORT + ': ' + e.message); });
    tickUpnp();
}

function tickUpnp() {
    upnp.tick(Object.keys(entries).some(function (h) { return entries[h].engine; }), !!settings.EnableUPNP);
}

function start(dataDir, logger, free) {
    dir = dataDir;
    log = logger;
    freeMemory = free;
    try { fs.mkdirSync(path.join(dir, 'meta')); } catch (e) {}
    var saved = readJson('settings.json') || {};
    Object.keys(DEFAULTS).forEach(function (key) { settings[key] = saved[key] !== undefined ? saved[key] : DEFAULTS[key]; });
    cacheChosen = saved.CacheSize !== undefined;
    chooseCache();
    (readJson('db.json') || []).forEach(function (s) {
        if (!s || !/^[a-f0-9]{40}$/.test(s.hash)) return;
        var e = createEntry(s.hash);
        for (var key in s) e[key] = s[key];
        e.inDb = true;
        entries[s.hash] = e;
    });
    // метаданные торрентов, которых давно нет в списке
    try {
        fs.readdirSync(path.join(dir, 'meta')).forEach(function (name) {
            var file = path.join(dir, 'meta', name);
            if (!entries[name.split('.')[0]] && now() - fs.statSync(file).mtime.getTime() > META_KEEP_MS) fs.unlinkSync(file);
        });
    } catch (e) {}
    swarm.listen(PEER_PORT, function (e) { log('порт пиров ' + PEER_PORT + ': ' + e.message); });
    upnp.start(PEER_PORT, log, function (port) {
        outerPort = port;
        Object.keys(entries).forEach(function (h) { if (entries[h].engine) entries[h].engine.setPort(port); });
    });
    applyNetwork();
    setInterval(function () {
        tick();
        tickUpnp();
    }, TICK_MS);
}

module.exports = {
    start: start, add: add, remove: remove, drop: drop, status: status, cacheInfo: cacheInfo, setMeta: function (e, o) { change(e, function () { setMeta(e, o); }); },
    get: function (hash) { return entries[hash]; },
    list: function () {
        return Object.keys(entries).map(function (h) { return entries[h]; }).sort(function (a, b) { return b.timestamp - a.timestamp; });
    },
    squeeze: function (on) {
        if (squeezed === on) return false;
        squeezed = on;
        log(on ? 'мало свободной памяти — кэш уменьшен' : 'память освободилась — кэш обычный');
        Object.keys(entries).forEach(function (h) { updateWindows(entries[h]); });
        return true;
    },
    downloaded: function () {
        return Object.keys(entries).reduce(function (sum, h) { return sum + (entries[h].engine ? entries[h].engine.swarm.downloaded : 0); }, 0);
    },
    /** память под куски всех открытых торрентов */
    held: function () {
        return Object.keys(entries).reduce(function (sum, h) {
            var engine = entries[h].engine;
            return sum + (engine && engine.torrent ? engine.allocated * engine.torrent.pieceLength : 0);
        }, 0);
    },
    closePort: upnp.close, settings: publicSettings, applySettings: applySettings, streams: streams, peersPort: PEER_PORT,
    cacheAuto: function () { return !cacheChosen; },
    waitInfo: waitInfo, preload: preload, openReader: openReader, closeReader: closeReader, readNext: readNext
};
