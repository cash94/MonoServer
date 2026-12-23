// HTTP: API TorrServer MatriX, потоки, страница и отчёт
var http = require('http');
var fs = require('fs');
var os = require('os');
var path = require('path');
var url = require('url');
var torrents = require('./torrents');
var discovery = require('./discovery');

var VERSION = require('./package.json').version;
var ECHO = 'MatriX.136 (MonoServer ' + VERSION + '-tizen3)';
var INFO_TIMEOUT_MS = 60000;
var CHUNK = 262144;
var BODY_MAX = 4 * 1048576;
var BEAT_MS = 30000;
var LOG_LINES = 300;
var LOCAL_TEST_MB = 32;
var IDLE_RSS_MB = 30;          // столько служба занимает без торрентов
var LOW_MB = 50;               // свободной памяти меньше — урезать кэш
var MIME = {
    mkv: 'video/x-matroska', mk3d: 'video/x-matroska', mka: 'audio/x-matroska', mp4: 'video/mp4', m4v: 'video/mp4', m4a: 'audio/mp4',
    avi: 'video/x-msvideo', ts: 'video/mp2t', m2ts: 'video/mp2t', mts: 'video/mp2t', webm: 'video/webm', mov: 'video/quicktime',
    wmv: 'video/x-ms-wmv', flv: 'video/x-flv', mpg: 'video/mpeg', mpeg: 'video/mpeg', vob: 'video/mpeg', mp3: 'audio/mpeg',
    flac: 'audio/flac', ogg: 'audio/ogg', srt: 'application/x-subrip', vtt: 'text/vtt', ass: 'text/x-ssa', ssa: 'text/x-ssa'
};

var port = 0;
var dataDir = '';
var lines = [];
var logged = 0;                // строк за всё время: по номеру веб-интерфейс просит только новые
var runs = [];
var run = null;
var problem = '';
var peak = { speed: 0, rss: 0 };

// ---------- журнал и запуски службы ----------

function two(n) { return (n < 10 ? '0' : '') + n; }

function stamp(t) {
    var d = new Date(t);
    return two(d.getDate()) + '.' + two(d.getMonth() + 1) + ' ' + two(d.getHours()) + ':' + two(d.getMinutes()) + ':' + two(d.getSeconds());
}

function log(text) {
    lines.push(stamp(Date.now()) + ' ' + text);
    logged++;
    if (lines.length > LOG_LINES) lines.shift();
}

function findDataDir() {
    var parts = __dirname.split(path.sep), at = parts.indexOf('MonoSrvTz3');
    var dirs = process.env.MONOSERVER_DATA ? [process.env.MONOSERVER_DATA] : [];
    if (at > 0) dirs.push(parts.slice(0, at + 1).concat('data').join(path.sep));
    dirs.push('/home/owner/share', os.tmpdir());
    for (var i = 0; i < dirs.length; i++) {
        var dir = path.join(dirs[i], 'monoserver');
        try {
            try { fs.mkdirSync(dir); } catch (e) {}
            fs.writeFileSync(path.join(dir, 'test'), 'x');
            fs.unlinkSync(path.join(dir, 'test'));
            return dir;
        } catch (e) {}
    }
    return '';
}

function saveRuns() {
    try { fs.writeFileSync(path.join(dataDir, 'runs.json'), JSON.stringify(runs)); } catch (e) {}
}

function beginRun() {
    try { runs = JSON.parse(fs.readFileSync(path.join(dataDir, 'runs.json'), 'utf8')); } catch (e) {}
    if (!Array.isArray(runs)) runs = [];
    run = { start: Date.now(), beat: Date.now(), tvUptime: Math.round(os.uptime()), rss: 0, exit: false };
    runs.push(run);
    if (runs.length > 20) runs.shift();
    saveRuns();
    setInterval(function () {
        run.beat = Date.now();
        run.rss = Math.max(run.rss, rss());
        saveRuns();
    }, BEAT_MS);
}

function rss() { return Math.round(process.memoryUsage().rss / 1048576); }

function memInfo() {
    var out = { free: 0, total: 0 };
    try {
        var text = fs.readFileSync('/proc/meminfo', 'utf8');
        var free = /MemAvailable:\s+(\d+)/.exec(text) || /MemFree:\s+(\d+)/.exec(text), total = /MemTotal:\s+(\d+)/.exec(text);
        if (free) out.free = Math.round(free[1] / 1024);
        if (total) out.total = Math.round(total[1] / 1024);
    } catch (e) {}
    return out;
}

function addresses() {
    var list = [], all = {};
    try { all = os.networkInterfaces(); } catch (e) {}
    Object.keys(all).forEach(function (name) {
        all[name].forEach(function (a) { if (a.family === 'IPv4' && !a.internal) list.push(a.address); });
    });
    return list;
}

function span(ms) {
    var s = Math.max(0, Math.round(ms / 1000));
    if (s < 60) return s + ' с';
    if (s < 3600) return Math.floor(s / 60) + ' мин ' + s % 60 + ' с';
    return Math.floor(s / 3600) + ' ч ' + Math.floor(s % 3600 / 60) + ' мин';
}

function mb(n) { return Math.round(n / 104857.6) / 10 + ' МБ'; }

function report() {
    var mem = memInfo(), out = [];
    out.push('MonoServer ' + VERSION + ' для Tizen 3, ' + stamp(Date.now()));
    out.push('Node ' + process.version + ', ' + process.arch + ', ядро ' + os.release());
    out.push('Память службы: ' + rss() + ' МБ, больше всего ' + peak.rss + ' МБ; свободно ' + mem.free + ' из ' + mem.total + ' МБ; кэш ' + torrents.settings().CacheSize / 1048576 + ' МБ');
    out.push('Скорость раздачи, больше всего: ' + mb(peak.speed) + '/с');
    out.push('Узлов DHT: ' + discovery.nodes());
    if (problem) out.push('Ошибка: ' + problem);
    out.push('', 'ТОРРЕНТЫ');
    torrents.list().forEach(function (e) {
        var s = torrents.status(e);
        out.push((s.title || s.hash) + ' — ' + s.stat_string + (s.stat < 4
            ? ', ' + mb(s.download_speed) + '/с, пиров ' + s.active_peers + ' из ' + s.total_peers + ', скачано ' + mb(s.bytes_read) +
              (e.engine.torrent ? ', кусок ' + mb(e.engine.torrent.pieceLength) + ', битых ' + e.failed : '')
            : ''));
    });
    out.push('', 'ЗАПУСКИ СЛУЖБЫ (последний сверху)');
    runs.slice().reverse().forEach(function (r) {
        out.push(stamp(r.start) + ' — ' + (r === run ? 'работает' : r.exit ? 'остановлена системой' : 'убита или упала') + ', прожила ' +
            span((r === run ? Date.now() : r.beat) - r.start) + ', память до ' + (r.rss || '?') + ' МБ' +
            (r.tvUptime < 300 ? '; запуск через ' + r.tvUptime + ' с после включения ТВ' : ''));
    });
    out.push('', 'ЖУРНАЛ');
    return out.concat(lines).join('\n');
}

// Node 4 сам собирает буферы, только когда их накопится почти 200 МБ, а на
// телевизоре столько нет: выросли сверх кэша — собираем сами
var collect = null;
var collectedAt = 0;
var collectedBytes = 0;

function prepareCollector() {
    try {
        require('v8').setFlagsFromString('--expose_gc');
        collect = require('vm').runInNewContext('gc');
    } catch (e) { log('сборка мусора по требованию недоступна: ' + e.message); }
}

// Сетевые чтения — короткоживущий мусор, вдвое-втрое больше скачанного: молодые
// объекты собираем на каждые 4 МБ (доли миллисекунды), всю кучу — когда вырос процесс
function watchMemory() {
    if (!collect) return;
    var total = torrents.downloaded();
    if (Math.abs(total - collectedBytes) < 4 * 1048576) return;
    collectedBytes = total;
    if (rss() > 50 + torrents.held() / 1048576 && Date.now() - collectedAt > 2000) {
        collectedAt = Date.now();
        return collect();
    }
    collect(true);
}

// ---------- ответы ----------

function clientIp(req) { return String(req.connection.remoteAddress || '').replace('::ffff:', ''); }
function isTv(ip) { return ip === '127.0.0.1' || ip === '::1' || addresses().indexOf(ip) >= 0; }

function send(req, res, code, type, body) {
    var data = new Buffer(String(body), 'utf8');
    res.writeHead(code, { 'Content-Type': type, 'Content-Length': data.length, 'Cache-Control': 'no-store' });
    res.end(req.method === 'HEAD' ? undefined : data);
}

function text(req, res, code, body) { send(req, res, code, 'text/plain; charset=utf-8', body); }
function json(req, res, value) { send(req, res, 200, 'application/json; charset=utf-8', JSON.stringify(value)); }

function m3u(req, e) {
    var host = req.headers.host || '127.0.0.1:' + port;
    return '#EXTM3U\n' + e.files.map(function (f) {
        var name = f.path.split('/').pop();
        return '#EXTINF:0,' + name + '\nhttp://' + host + '/stream/' + encodeURIComponent(name) + '?link=' + e.hash + '&index=' + f.id + '&play\n';
    }).join('');
}

function parseRange(header, total) {
    var m = /^bytes=(\d*)-(\d*)/i.exec(header || '');
    if (!m || (!m[1] && !m[2])) return null;
    var start, end = total - 1;
    if (!m[1]) start = Math.max(0, total - Number(m[2]));
    else {
        start = Number(m[1]);
        if (m[2]) end = Math.min(end, Number(m[2]));
    }
    return { start: start, end: end, bad: start >= total || start > end };
}

function serveFile(req, res, e, file) {
    var range = parseRange(req.headers.range, file.length);
    if (range && range.bad) {
        res.writeHead(416, { 'Content-Range': 'bytes */' + file.length, 'Content-Length': 0 });
        return res.end();
    }
    var start = range ? range.start : 0, end = range ? range.end : file.length - 1;
    var ext = file.path.split('.').pop().toLowerCase();
    var headers = {
        'Content-Type': MIME[ext] || 'application/octet-stream', 'Content-Length': end - start + 1,
        'Accept-Ranges': 'bytes', 'transferMode.dlna.org': 'Streaming'
    };
    if (range) headers['Content-Range'] = 'bytes ' + start + '-' + end + '/' + file.length;
    res.writeHead(range ? 206 : 200, headers);
    if (req.method === 'HEAD' || end < start) return res.end();

    var reader = torrents.openReader(e, file, start, end, clientIp(req));
    log(e.hash.slice(0, 8) + ': файл ' + file.id + ' с ' + mb(start) + (range ? ' (' + req.headers.range + ')' : ''));
    var began = Date.now(), first = false;

    res.on('close', function () { torrents.closeReader(e, reader); });
    (function next() {
        if (reader.closed) return;
        if (reader.pos > reader.end) {
            torrents.closeReader(e, reader);
            return res.end();
        }
        torrents.readNext(e, reader, CHUNK, function (err, data, hold) {
            if (err) {
                torrents.closeReader(e, reader);
                return res.destroy ? res.destroy() : req.connection.destroy();
            }
            if (!first) {
                first = true;
                log(e.hash.slice(0, 8) + ': первый байт за ' + Math.round((Date.now() - began) / 100) / 10 + ' с');
            }
            if (res.write(data, undefined, function () { hold.n--; })) setImmediate(next);
            else res.once('drain', next);
        });
    })();
}

// ---------- маршруты ----------

function streamRoute(req, res, q) {
    var link = String(q.link || '');
    if (!link) return text(req, res, 400, 'link should not be empty');
    torrents.add(link, { title: q.title, poster: q.poster, tmdb_id: q.tmdb_id }, q.save !== undefined, function (err, e) {
        if (err) return text(req, res, 400, err.message);
        torrents.waitInfo(e, INFO_TIMEOUT_MS, function (err2) {
            if (q.stat !== undefined) return json(req, res, torrents.status(e));
            if (err2) return text(req, res, 404, err2.message);
            var index = parseInt(q.index, 10);
            if (q.m3u !== undefined || (!(index >= 0) && e.files.length !== 1)) return send(req, res, 200, 'audio/x-mpegurl; charset=utf-8', m3u(req, e));
            var file = e.files[index >= 0 ? index - 1 : 0];
            if (!file) return text(req, res, 404, 'file index out of range');
            if (q.preload === undefined) return serveFile(req, res, e, file);
            var pos = parseFloat(q.pos);
            torrents.preload(e, file, pos > 0 && pos < 1 ? pos : 0, function () { json(req, res, torrents.status(e)); });
        });
    });
}

function torrentsRoute(req, res, o) {
    var hash = String(o.hash || '').trim().toLowerCase();
    var e = torrents.get(hash);
    if (o.action === 'list') return json(req, res, torrents.list().map(torrents.status));
    if (o.action === 'add') {
        return torrents.add(o.link, o, !!o.save_to_db, function (err, added) {
            if (err) return text(req, res, 400, err.message);
            json(req, res, torrents.status(added));
        });
    }
    if (o.action === 'get') return e ? json(req, res, torrents.status(e)) : text(req, res, 404, 'torrent not found');
    if (o.action === 'set') {
        if (!e) return text(req, res, 404, 'torrent not found');
        torrents.setMeta(e, o);
        return text(req, res, 200, '');
    }
    if (o.action === 'rem') torrents.remove(hash);
    else if (o.action === 'drop') torrents.drop(hash);
    else if (o.action === 'wipe') torrents.list().forEach(function (t) { torrents.remove(t.hash); });
    else return text(req, res, 400, 'unknown action: ' + o.action);
    text(req, res, 200, '');
}

// Веб-интерфейс: удаление одного или нескольких, кто смотрит, новые строки журнала
function removeRoute(req, res, o) {
    if (o.action !== 'remove') return text(req, res, 400, 'unknown action: ' + o.action);
    (Array.isArray(o.hashes) ? o.hashes : [o.hash]).forEach(function (h) { torrents.remove(String(h || '').toLowerCase()); });
    json(req, res, {});
}

function streamsRoute(req, res) {
    var list = torrents.streams();
    list.forEach(function (s) { if (isTv(s.ip)) s.who = 'Этот телевизор'; });
    json(req, res, { streams: list });
}

function logRoute(req, res, q) {
    if (q.after === undefined) return text(req, res, 200, lines.join('\n'));
    var after = parseInt(q.after, 10) || 0, fresh = logged - after;
    json(req, res, { seq: logged, lines: fresh < 0 ? lines : fresh ? lines.slice(-fresh) : [] });
}

function version() {
    var s = torrents.settings(), mem = memInfo();
    var out = {
        name: 'MonoServer', service: VERSION, echo: ECHO, engine: 'torrent-stream (MonoServer)', runtime: 'Node ' + process.version, arch: process.arch,
        port: port, peers_port: torrents.peersPort, cache_mb: s.CacheSize / 1048576, cache_auto: torrents.cacheAuto(), lan_ips: addresses(), torrents: torrents.list().length,
        active: torrents.list().filter(function (e) { return e.engine; }).length, dht_nodes: discovery.nodes(),
        rss_mb: rss(), peak_rss_mb: peak.rss, memory_mb: Math.round(torrents.held() / 1048576), free_mb: mem.free, total_mb: mem.total,
        uptime: Math.round((Date.now() - run.start) / 1000)
    };
    if (problem) out.problem = problem;
    return out;
}

// Тест скорости. Lampa просит 300 МБ и держит весь ответ в памяти. На самом
// телевизоре столько свободной нет — система закрыла бы службу или Lampa,
// поэтому своему телевизору отдаём меньше: на измерение хватает
function sendZeros(req, res, size) {
    var from = clientIp(req), local = isTv(from);
    var total = Math.min(size, local ? LOCAL_TEST_MB : 1024) * 1048576;
    var left = total, chunk = new Buffer(65536), began = Date.now(), over = false;
    chunk.fill(0);
    res.writeHead(200, { 'Content-Type': 'application/octet-stream', 'Content-Length': total });
    if (req.method === 'HEAD') return res.end();

    function finish(how) {
        if (over) return;
        over = true;
        log('тест скорости с ' + (local ? 'этого телевизора' : from) + ': ' + how + ', ' + mb(total - left) + ' за ' + Math.round((Date.now() - began) / 100) / 10 + ' с');
    }
    res.on('close', function () { finish('прерван'); });
    res.on('finish', function () { finish('до конца'); });
    (function pump() {
        while (left > 0 && !over) {
            var part = left < chunk.length ? chunk.slice(0, left) : chunk;
            left -= part.length;
            if (!res.write(part)) return res.once('drain', pump);
        }
        if (!over) res.end();
    })();
}

function route(req, res, body) {
    // адрес сервера могли записать с «/» на конце — тогда путь приходит с двумя
    var u = url.parse(req.url.replace(/^\/+/, '/'), true), p = u.pathname, o = {};
    if (body.length) {
        try { o = JSON.parse(body.toString('utf8')); } catch (e) { return text(req, res, 400, 'неверный JSON'); }
        if (!o || typeof o !== 'object') o = {};
    }
    if (p === '/' || p === '/index.html') return send(req, res, 200, 'text/html; charset=utf-8', fs.readFileSync(path.join(__dirname, 'page.html'), 'utf8'));
    if (p === '/echo') return text(req, res, 200, ECHO);
    if (p === '/version') return json(req, res, version());
    if (p === '/torrents') return torrentsRoute(req, res, o);
    if (p === '/stream' || p.indexOf('/stream/') === 0) return streamRoute(req, res, u.query);
    var play = /^\/play\/([^\/]+)\/(\d+)$/.exec(p);
    if (play) return streamRoute(req, res, { link: play[1], index: play[2], play: '' });
    if (p === '/settings') {
        if (o.action === 'set') torrents.applySettings(o.sets || {});
        else if (o.action === 'def') torrents.applySettings(null);
        else return json(req, res, torrents.settings());
        return text(req, res, 200, '');
    }
    if (p === '/cache') {
        var e = torrents.get(String(o.hash || '').toLowerCase());
        return e ? json(req, res, torrents.cacheInfo(e, o.peers === true)) : text(req, res, 404, 'torrent not found');
    }
    if (p === '/viewed') return json(req, res, []);
    if (p === '/log') return logRoute(req, res, u.query);
    if (p === '/api/streams') return streamsRoute(req, res);
    if (p === '/api/torrents') return removeRoute(req, res, o);
    if (p === '/report.txt') return text(req, res, 200, report());
    var zeros = /^\/download\/(\d{1,4})$/.exec(p);
    if (zeros) return sendZeros(req, res, Number(zeros[1]));
    text(req, res, 404, 'not found');
}

function onRequest(req, res) {
    res.setHeader('Access-Control-Allow-Origin', '*');
    res.setHeader('Access-Control-Allow-Private-Network', 'true');
    res.setHeader('Access-Control-Expose-Headers', 'Content-Length, Content-Range, Accept-Ranges');
    if (req.method === 'OPTIONS') {
        res.writeHead(204, {
            'Access-Control-Allow-Methods': 'GET, HEAD, POST, OPTIONS',
            'Access-Control-Allow-Headers': req.headers['access-control-request-headers'] || 'Content-Type, Authorization, Range',
            'Access-Control-Max-Age': '86400'
        });
        return res.end();
    }
    var parts = [], size = 0;
    req.on('data', function (d) {
        size += d.length;
        if (size > BODY_MAX) return req.connection.destroy();
        parts.push(d);
    });
    req.on('end', function () {
        try { route(req, res, Buffer.concat(parts)); } catch (e) {
            log('запрос ' + req.url.slice(0, 80) + ': ' + (e.stack || e));
            if (!res.headersSent) text(req, res, 500, e.message);
            else req.connection.destroy();
        }
    });
}

function start(listenPort) {
    if (port) return;
    port = listenPort;
    process.on('uncaughtException', function (e) { log('сбой: ' + (e && e.stack || e)); });
    dataDir = findDataDir();
    beginRun();
    prepareCollector();
    // память, оставшаяся у службы от прошлого фильма, достанется следующему
    torrents.start(dataDir, log, function () {
        var free = memInfo().free;
        return free && free + Math.max(0, rss() - IDLE_RSS_MB);
    });
    setInterval(watchMemory, 250);
    setInterval(function () {
        var free = memInfo().free;
        if (free && free < LOW_MB) { if (torrents.squeeze(true) && collect) collect(); }
        else if (free > LOW_MB * 2) torrents.squeeze(false);
    }, 3000);
    var server = http.createServer(onRequest);
    server.timeout = 0;            // пауза в плеере — не повод рвать соединение
    var attempts = 0;
    server.on('error', function (e) {
        problem = 'порт ' + listenPort + ': ' + e.message;
        log(problem);
        if (++attempts < 10) setTimeout(function () { server.listen(listenPort, '0.0.0.0'); }, 3000);
    });
    server.on('listening', function () { problem = ''; });
    server.listen(listenPort, '0.0.0.0');
    log('MonoServer ' + VERSION + ', порт ' + listenPort + ', данные ' + (dataDir || 'НЕ СОХРАНЯЮТСЯ'));
    setInterval(function () {
        peak.rss = Math.max(peak.rss, rss());
        torrents.list().forEach(function (e) { if (e.engine) peak.speed = Math.max(peak.speed, e.engine.swarm.downloadSpeed()); });
    }, 2000);
}

module.exports.start = start;
module.exports.onExit = function () {
    if (!run) return;
    run.exit = true;
    run.beat = Date.now();
    saveRuns();
    torrents.closePort();
};
