// Один пир отдельным процессом для peers.js. Задание — JSON в аргументе, отчёты — process.send
var path = require('path'), crypto = require('crypto'), net = require('net'), dgram = require('dgram'), EventEmitter = require('events').EventEmitter;
var o = JSON.parse(process.argv[2]), dir = path.resolve(o.service);
var PIECE = 262144, COUNT = o.pieces || 60;

function piece(i) { var b = new Buffer(PIECE); for (var n = 0; n < PIECE; n += 4) b.writeUInt32LE((i * 1000003 + n) >>> 0, n); return b; }
var hashes = [];
for (var i = 0; i < COUNT; i++) hashes.push(crypto.createHash('sha1').update(piece(i)).digest());
var meta = { length: PIECE * COUNT, name: 'peers ' + (o.name || ''), 'piece length': PIECE, pieces: Buffer.concat(hashes) };
if (o.private) meta.private = 1;
var info = require(dir + '/node_modules/bncode').encode(meta), hash = crypto.createHash('sha1').update(info).digest('hex');

// DHT и настоящих трекеров в проверках нет
var dht = 0, DHT = require(dir + '/node_modules/bittorrent-dht/client');
DHT.prototype.announce = function () { dht++; };
DHT.prototype.listen = DHT.prototype._bootstrap = function () {};

var mse = require(dir + '/mse'), utp = require(dir + '/utp'), swarmModule = require(dir + '/swarm'), Engine = require(dir + '/engine');
// потери, перестановки и NAT: впускаем только тех, кому сами писали
var create = dgram.createSocket;
dgram.createSocket = function () {
    var s = create.apply(dgram, arguments), known = {}, send = s.send, emit = s.emit;
    s.send = function (b, at, length, port, host) {
        known[host + ':' + port] = Date.now();
        return send.apply(s, arguments);
    };
    s.emit = function (name, data, from) {
        if (name !== 'message') return emit.apply(s, arguments);
        if (o.nat && !known[from.address + ':' + from.port]) return;
        if (o.loss && Math.random() < o.loss) return;
        if (o.loss && Math.random() < 0.05) return setTimeout(function () { emit.call(s, name, data, from); }, 15);
        return emit.apply(s, arguments);
    };
    return s;
};
var incoming = mse.incoming;
if (o.cryptOnly) mse.incoming = function (c, hashes, done) {
    incoming(c, hashes, function (keys, plain, rest) { if (keys) done(keys, plain, rest); else c.destroy(); });
};
if (o.noFast) {
    var W = require(dir + '/wire'), onhandshake = W.prototype._onhandshake;
    W.prototype._onhandshake = function (h, id, ext) { ext.fast = false; onhandshake.call(this, h, id, ext); };
}

if (!o.noTcp && !o.nat) swarmModule.listen(o.port, function (e) { throw e; });
if (!o.noUtp) swarmModule.setUtp(true, o.port, function (e) { throw e; });

var engine = new Engine(hash, { metadata: o.role === 'leech' && o.magnet ? null : info, trackers: o.trackers || [], retrackers: o.retrackers || [], connections: 35, port: o.port });
var started = Date.now(), next = 0, bad = 0, readyAt = 0, seen = [];
engine.on('ready', function () {
    readyAt = Date.now() - started;
    if (o.role === 'seed') {
        engine.pieces.forEach(function (p, i) { p.buffer = piece(i); p.done = true; p.missing = 0; engine.have.set(i, true); });
        engine.allocated = COUNT;
        engine._held = engine.pieces.map(function (p, i) { return i; });
        engine.limit = 1e6;
        engine.swarm.wires.forEach(function (w) { w.bitfield(engine.have); });
    } else if (o.role === 'leech') window();
});
function window() { engine.setWindows(next < COUNT ? [{ from: next, to: Math.min(COUNT - 1, next + 15) }] : [], [next], 18); }
engine.on('invalid', function () { bad++; });
engine.on('piece', function () {
    while (next < COUNT && engine.pieces[next].done) {
        if (!engine.pieces[next].buffer.equals(piece(next))) bad++;
        next++;
    }
    window();
    if (next === COUNT && !engine.finished) { engine.finished = Date.now() - started; report(); }
});
if (o.role === 'seed') setInterval(function () { engine._rechoke(); }, 200);
engine.swarm.on('wire', function (w) { seen.push({ incoming: !!w.incoming, utp: !!w.utp, encrypted: w.encrypted, fast: w.fast, punched: !!w.punched, addr: w.peerAddress }); });
if (o.deaf) engine._pex.hooks.add = function () {};   // адресам из PEX не звонит: ждёт просьбы посредника
(o.connect || []).forEach(function (addr) { engine._addPeer(addr, true); });

/** секунд процессора у процесса, только Linux */
function cpu() {
    try { return require('fs').readFileSync('/proc/self/stat', 'utf8').split(' ').slice(13, 15).reduce(function (a, b) { return a + b / 100; }, 0); } catch (e) { return 0; }
}

function report() {
    process.send({
        done: !!engine.finished, ms: engine.finished || 0, next: next, bad: bad, seen: seen, dht: dht, private: engine.private, ready: readyAt,
        wires: engine.swarm.wires.map(function (w) { return { addr: w.peerAddress, listen: w.listenAddress, utp: !!w.utp, punched: !!w.punched, incoming: !!w.incoming, pex: w.pexId, punch: w.holepunchId, up: w.uploaded, down: w.downloaded }; }),
        known: Object.keys(engine.swarm._peers), cpu: cpu(), rss: Math.round(process.memoryUsage().rss / 1048576), streams: utp.count()
    });
}
process.on('message', function (m) {
    if (m.connect) engine._addPeer(m.connect, true);
    if (m.report) report();
});
process.on('disconnect', function () { process.exit(); });
process.send({ hash: hash });
