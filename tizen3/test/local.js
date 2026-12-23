// Свой рой без интернета: сид отдаёт сгенерированные файлы, сервер качает и
// раздаёт по HTTP, каждый байт сверяется.
// node local.js КАТАЛОГ_СЛУЖБЫ КУСОК_МБ РАЗМЕР_МБ ПОРТ
var path = require('path'), http = require('http'), crypto = require('crypto'), fs = require('fs'), childProcess = require('child_process');
var service = path.resolve(process.argv[2]), PIECE = process.argv[3] * 1048576, SIZE = process.argv[4] * 1048576 + 12345, PORT = +process.argv[5];
var bncode = require(service + '/node_modules/bncode');
var data = process.env.MONOSERVER_DATA;

function at(i) { return (i * 31 + (i >>> 8) * 17 + (i >>> 16) * 7 + (i >>> 24)) & 255; }
function fill(offset, length) { var b = new Buffer(length); for (var i = 0; i < length; i++) b[i] = at(offset + i); return b; }

var hashes = [], count = Math.ceil(SIZE / PIECE), first = 700001;
for (var i = 0; i < count; i++) hashes.push(crypto.createHash('sha1').update(fill(i * PIECE, Math.min(PIECE, SIZE - i * PIECE))).digest());
var info = bncode.encode({ files: [{ length: first, path: ['b 10.srt'] }, { length: SIZE - first, path: ['b 2.mkv'] }], name: 'Local тест', 'piece length': PIECE, pieces: Buffer.concat(hashes) });
var hash = crypto.createHash('sha1').update(info).digest('hex');

if (process.argv[6] === 'seed') {
    var swarmModule = require(service + '/swarm.js'), Engine = require(service + '/engine.js');
    swarmModule.listen(PORT + 1, function (e) { throw e; });
    var seed = new Engine(hash, { metadata: info, trackers: [], connections: 50, port: PORT + 1 });
    seed.on('ready', function () {
        seed.pieces.forEach(function (p, i) { p.buffer = fill(i * PIECE, p.length); p.done = true; p.missing = 0; seed.have.set(i, true); });
        seed.allocated = seed.pieces.length;
        seed._held = seed.pieces.map(function (p, i) { return i; });
        seed.limit = 1e6;
        console.log('SEED');
    });
    setInterval(function () { seed._rechoke(); }, 300);
    return;
}

var torrents = require(service + '/torrents.js');
require(service + '/server.js').start(PORT);
var seeder = childProcess.spawn(process.execPath, process.argv.slice(1).concat('seed'), { stdio: ['ignore', 'pipe', 'inherit'] });
var fails = 0, worst = 0, written = 0;
function check(name, ok, extra) { if (!ok) fails++; console.log((ok ? 'ok   ' : 'FAIL ') + name + (extra ? ' — ' + extra : '')); }
setInterval(function () { worst = Math.max(worst, process.memoryUsage().rss); }, 50);

function get(url, range, limit, cb) {
    var t = Date.now(), n = 0, bad = -1, got = false, base = 0;
    var req = http.get({ host: '127.0.0.1', port: PORT, path: url, headers: range ? { Range: range } : {}, agent: false }, function (res) {
        var m = /bytes (\d+)-/.exec(res.headers['content-range'] || '');
        base = (m ? +m[1] : 0);
        function end() { if (!got) { got = true; cb(res, n, bad, Date.now() - t); } }
        res.on('data', function (d) {
            for (var i = 0; bad < 0 && i < d.length; i++) if (d[i] !== at(get.offset + base + n + i)) bad = n + i;
            n += d.length;
            if (limit && n >= limit && !got) { end(); req.abort(); }
        });
        res.on('end', end);
        res.on('close', end);
    });
    req.on('error', function () {});
}
function post(url, body, cb) {
    var req = http.request({ host: '127.0.0.1', port: PORT, path: url, method: 'POST', agent: false }, function (res) {
        var s = ''; res.on('data', function (d) { s += d; }); res.on('end', function () { cb(res.statusCode, s); });
    });
    req.end(JSON.stringify(body));
}
var url = '/stream/x?link=' + hash + '&index=1&play', LEN = SIZE - first;
get.offset = first;

seeder.stdout.once('data', function () {
    post('/torrents', { action: 'add', link: 'magnet:?xt=urn:btih:' + hash, title: 'T', save_to_db: true }, function (code, s) {
        check('add', code === 200 && JSON.parse(s).stat === 1, s.slice(0, 80));
        torrents.get(hash).engine.swarm.add('127.0.0.1:' + (PORT + 1));
        get('/stream?link=' + hash + '&index=1&preload', '', 0, function (res) {
            check('preload', res.statusCode === 200);
            var st = torrents.status(torrents.get(hash));
            written = fs.statSync(data + '/monoserver/db.json').mtime.getTime();
            check('порядок файлов', st.file_stats[0].path === 'Local тест/b 2.mkv' && st.file_stats[1].id === 2, JSON.stringify(st.file_stats.map(function (f) { return f.path; })));
            check('прогрето', st.preload_size > 0 && st.preloaded_bytes === st.preload_size, st.preloaded_bytes + ' из ' + st.preload_size);
            get(url, '', 0, function (res, n, bad, ms) {
                check('файл целиком', res.statusCode === 200 && n === LEN && bad < 0, n + ' байт, ' + Math.round(n / 1048576 / ms * 1000) + ' МБ/с, ошибка на ' + bad);
                seek(0);
            });
        });
    });
});
function seek(k) {
    if (k === 8) return two();
    var from = Math.floor(LEN * [0.9, 0.1, 0.5, 0.02, 0.99, 0.3, 0.7, 0][k]);
    get(url, 'bytes=' + from + '-', 3e6, function (res, n, bad, ms) {
        check('перемотка ' + from, res.statusCode === 206 && bad < 0 && n >= Math.min(3e6, LEN - from), ms + ' мс');
        seek(k + 1);
    });
}
function two() {
    var left = 2;
    function done(name) { return function (res, n, bad) { check(name, n > 0 && bad < 0, n + ' байт'); if (!--left) edge(); }; }
    get(url, 'bytes=0-', 20e6, done('два потока: начало'));
    get(url, 'bytes=' + Math.floor(LEN / 2) + '-', 20e6, done('два потока: середина'));
}
function edge() {
    get(url, 'bytes=-1000', 0, function (res, n, bad) {
        check('последние 1000 байт', n === 1000 && bad < 0);
        get(url, 'bytes=' + (LEN + 5) + '-', 0, function (res2) {
            check('416', res2.statusCode === 416);
            var e = torrents.get(hash), limit = Math.max(3, Math.floor(torrents.settings().CacheSize / PIECE));
            check('кусков в памяти', e.engine.allocated <= limit + 1, e.engine.allocated + ' при пределе ' + limit);
            torrents.squeeze(true);
            check('кэш урезан', e.engine.allocated <= Math.max(e.readers.length + 1, 16 * 1048576 / PIECE), e.engine.allocated + ' кусков');
            torrents.squeeze(false);
            check('список не переписан зря', fs.statSync(data + '/monoserver/db.json').mtime.getTime() === written, 'после всех запросов потока');
            var db = JSON.parse(fs.readFileSync(data + '/monoserver/db.json'));
            check('список на диске', db.length === 1 && db[0].files.length === 2);
            post('/torrents', { action: 'rem', hash: hash }, function () {
                check('удалён', !torrents.get(hash) && JSON.parse(fs.readFileSync(data + '/monoserver/db.json')).length === 0);
                forget();
            });
        });
    });
}
// Несохранённый торрент забывается, но не раньше срока
function forget() {
    post('/torrents', { action: 'add', link: hash }, function () {
        torrents.drop(hash);
        setTimeout(function () {
            check('несохранённый пока в списке', !!torrents.get(hash));
            torrents.get(hash).usedAt -= 3600001;
            setTimeout(function () {
                check('несохранённый забыт', !torrents.get(hash));
                console.log('память процесса, больше всего: ' + Math.round(worst / 1048576) + ' МБ; ошибок ' + fails);
                seeder.kill();
                process.exit(fails ? 1 : 0);
            }, 2500);
        }, 2500);
    });
}
setTimeout(function () { console.log('FAIL время вышло', JSON.stringify(torrents.status(torrents.get(hash) || {}))); seeder.kill(); process.exit(2); }, 50000);
