// Движок одного торрента. На основе torrent-stream 1.0.4 (MIT, Mathias Buus).
// Отличия: вместо файлов на диске — куски в памяти с потолком и вытеснением;
// вместо «докачать выделенное до конца» — скользящие окна читателей; буфер куска
// выделяется сразу целиком (без второй копии при сборке); очередь запросов к
// пиру растёт с его скоростью.
var crypto = require('crypto');
var util = require('util');
var EventEmitter = require('events').EventEmitter;
var hat = require('hat');
var bncode = require('bncode');
var bitfield = require('bitfield');
var bufferFrom = require('buffer-from');
var parseTorrent = require('parse-torrent');
var Swarm = require('./swarm').Swarm;
var discovery = require('./discovery');
var Pex = require('./pex');
var VERSION = require('./package.json').version;

var BLOCK = 16384;
var MIN_REQUESTS = 5;
var MAX_REQUESTS = 48;
var CHOKE_TIMEOUT = 5000;
var REQUEST_TIMEOUT = 15000;
var FAST = 3 * BLOCK;
var STRIKES_MAX = 3;
var STRIKES_MS = 120000;
var RECHOKE_MS = 10000;
var UPLOAD_SLOTS = 4;
var REFUSED_MS = 30000;        // пир отказал в куске — пока не просить
var META_BLOCK = 16384;
var META_MAX = 8 * 1024 * 1024;
var PEER_PREFIX = '-MS0300-';

function sha1(data) { return crypto.createHash('sha1').update(data).digest('hex'); }

// ---------- кусок ----------

function Piece(length) {
    this.length = length;
    this.chunks = Math.ceil(length / BLOCK);
    this.used = 0;         // «время» последнего обращения, для вытеснения
    this.reset();
}

Piece.prototype.reset = function () {
    this.buffer = null;
    this.done = false;
    this.missing = this.length;
    this.got = null;
    this.next = 0;
    this.cancelled = [];
    this.owners = {};      // блок → пир, у которого он запрошен
    this.sources = [];
    this.stamp = {};       // меняется при сбросе: ответы на старые запросы не берём
    this.hold = { n: 0 };  // сколько порций этого буфера ещё уходит в сокеты
};

Piece.prototype.size = function (block) { return Math.min(BLOCK, this.length - block * BLOCK); };

Piece.prototype.reserve = function () {
    if (this.cancelled.length) return this.cancelled.pop();
    return this.next < this.chunks ? this.next++ : -1;
};

// ---------- движок ----------

function Engine(infoHash, options) {
    EventEmitter.call(this);
    this.setMaxListeners(0);
    this.infoHash = infoHash;
    this.torrent = null;
    this.pieces = [];
    this.have = null;
    this.windows = [];
    this.limit = 3;                 // сколько кусков держим в памяти
    this.allocated = 0;
    this._held = [];                // номера кусков с памятью
    this.metadata = null;
    this.destroyed = false;
    this._clock = 0;
    this._critical = {};
    this._metaPieces = [];
    this._blocked = {};
    this._announced = {};           // куски, о которых сказали пирам
    this._announcedCount = 0;
    this._updating = false;

    var self = this;
    this.port = options.port;
    this.private = false;           // закрытый торрент (BEP 27)
    this._options = options;
    this._foreign = {};             // пиры не от собственных трекеров торрента
    this._discovery = null;
    this._peerId = PEER_PREFIX + hat(48);
    this.swarm = new Swarm(infoHash, this._peerId, options.connections);
    this.swarm.on('unreachable', function (addr) { self._pex.unreachable(addr); });
    this._pex = new Pex({
        wires: function () { return self.swarm.wires; },
        find: function (addr) { return self.swarm.find(addr); },
        add: function (addr) { self._addPeer(addr, true); },
        punch: function (addr) { if (!self._blocked[addr.split(':')[0]]) self.swarm.punch(addr); },
        seeder: function (wire) { return self.isSeeder(wire); }
    });
    this.swarm.on('wire', function (wire) { self._onwire(wire); });
    this._rechokeTimer = setInterval(function () { self._rechoke(); }, RECHOKE_MS);
    // Метаданные известны — сначала узнать из них, не закрыт ли торрент
    if (options.metadata) process.nextTick(function () { if (!self.destroyed) self._ontorrent(options.metadata); });
    else this._discover();
}

util.inherits(Engine, EventEmitter);

Engine.prototype._addPeer = function (addr, foreign) {
    if (this._blocked[addr.split(':')[0]]) return;
    if (foreign && !this.torrent) this._foreign[addr] = true;
    this.swarm.add(addr);
};

/** Искать пиров; закрытому торренту — только его собственные трекеры */
Engine.prototype._discover = function () {
    var self = this, own = this._options.trackers;
    if (this._discovery) this._discovery.stop();
    this._discovery = discovery.start(this.infoHash, this._peerId, {
        port: this.port, open: !this.private, trackers: this.private ? own : own.concat(this._options.retrackers || [])
    }, function (addr) { self._addPeer(addr, !self.private); }, function () { return self.swarm.wires.length; });
};

Engine.prototype._close = function () {
    var self = this;
    this.private = true;
    this._pex.stop();
    this.swarm.wires.forEach(function (wire) { self._hello(wire); });
    Object.keys(this._foreign).forEach(function (addr) { self.swarm.remove(addr); });
    if (this._discovery) this._discover();
};

/** Порт, на котором нас видно снаружи */
Engine.prototype.setPort = function (port) {
    this.port = port;
    if (this._discovery) this._discovery.setPort(port);
};

/** Файл .torrent из одних метаданных: info байт в байт, иначе хэш не сойдётся */
Engine.torrentFile = function (metadata) {
    return Buffer.concat([bufferFrom('d4:info'), metadata, bufferFrom('e')]);
};

Engine.prototype._ontorrent = function (metadata) {
    var torrent;
    try {
        torrent = parseTorrent(Engine.torrentFile(metadata));
        if (torrent.infoHash !== this.infoHash) throw new Error('хэш метаданных не совпал');
    } catch (e) {
        this.emit('failed', e);
        return;
    }
    this.metadata = metadata;
    this.torrent = torrent;
    this.have = bitfield(torrent.pieces.length);
    var last = torrent.pieces.length - 1;
    for (var i = 0; i <= last; i++) {
        this.pieces.push(new Piece(i === last ? (torrent.length - last * torrent.pieceLength) : torrent.pieceLength));
    }
    if (torrent.private) this._close();
    this._foreign = {};
    if (!this._discovery) this._discover();
    this._discovery.setLength(torrent.length);
    this.swarm.wires.slice().forEach(this._startWire, this);
    this.emit('ready');
};

Engine.prototype.destroy = function () {
    if (this.destroyed) return;
    this.destroyed = true;
    clearInterval(this._rechokeTimer);
    if (this._discovery) this._discovery.stop();
    this._pex.stop();
    this.swarm.destroy();
    this.pieces = [];
    this.windows = [];
    this._held = [];
    this.allocated = 0;
    this.emit('destroyed');
    this.removeAllListeners();
};

// ---------- окна и память ----------

/** Окна по убыванию важности: [{from, to}]; critical — куски, которых ждут прямо сейчас */
Engine.prototype.setWindows = function (windows, critical, limit) {
    this.windows = windows;
    this.limit = limit;
    this._critical = {};
    for (var i = 0; i < critical.length; i++) this._critical[critical[i]] = true;
    var interested = windows.length > 0;
    this.swarm.wires.forEach(function (wire) {
        if (interested) wire.interested();
        else wire.uninterested();
    });
    while (this.allocated > this.limit && this._evict()) {}
    this._schedule();
};

Engine.prototype._inWindow = function (index) {
    for (var i = 0; i < this.windows.length; i++) {
        if (index >= this.windows[i].from && index <= this.windows[i].to) return true;
    }
    return false;
};

/** Забыть самый давний кусок вне окон: его буфер, если он годен другому куску, иначе true; нечего — false */
Engine.prototype._evict = function () {
    var victim = -1, used = Infinity;
    for (var i = 0; i < this._held.length; i++) {
        var index = this._held[i], used2 = this.pieces[index].used;
        if (used2 >= used || this._inWindow(index)) continue;
        victim = index;
        used = used2;
    }
    if (victim < 0) return false;
    var p = this.pieces[victim];
    var spare = !p.hold.n && p.length === this.torrent.pieceLength ? p.buffer : true;
    p.reset();
    this.have.set(victim, false);
    this._release(victim);
    return spare;
};

Engine.prototype._release = function (index) {
    this._held.splice(this._held.indexOf(index), 1);
    this.allocated--;
};

Engine.prototype._allocate = function (index) {
    var p = this.pieces[index];
    if (p.buffer) return true;
    // Буфер куска — мегабайты; сборщик мусора за потоком не успевает, и память
    // растёт вдвое-втрое. Поэтому буфер вытесненного куска сразу берёт новый —
    // если из него ничего не осталось недоотправленным. Впрок буферы не держим
    var spare = true;
    while (this.allocated >= this.limit) {
        spare = this._evict();
        if (!spare) return false;
    }
    p.buffer = spare !== true && p.length === this.torrent.pieceLength ? spare : new Buffer(p.length);
    p.got = new Buffer(p.chunks);
    p.got.fill(0);
    p.used = ++this._clock;
    this.allocated++;
    this._held.push(index);
    return true;
};

/** Готовый кусок (.buffer, .hold) или null */
Engine.prototype.read = function (index) {
    var p = this.pieces[index];
    if (!p || !p.done) return null;
    p.used = ++this._clock;
    return p;
};

Engine.prototype.filled = function () {
    var n = 0;
    for (var i = 0; i < this._held.length; i++) n += this.pieces[this._held[i]].length - this.pieces[this._held[i]].missing;
    return n;
};

// ---------- запросы ----------

Engine.prototype._schedule = function () {
    if (this._updating || this.destroyed) return;
    this._updating = true;
    var self = this;
    // раз за проход цикла событий, а не на каждый блок
    setImmediate(function () {
        self._updating = false;
        if (self.destroyed || !self.torrent) return;
        var wires = self.swarm.wires;
        for (var i = 0; i < wires.length; i++) self._updateWire(wires[i]);
    });
};

function queueSize(wire) {
    // примерно секунда работы пира
    return Math.min(MAX_REQUESTS, MIN_REQUESTS + Math.floor(wire.downloadSpeed() / BLOCK));
}

// Кусок у пира есть, и он его отдаст: разрешил запросы или именно этот (BEP 6)
function gives(wire, index) {
    return wire.peerPieces[index] && (!wire.peerChoking || wire.allowed[index]) && !(wire.refused[index] > Date.now());
}

Engine.prototype._updateWire = function (wire) {
    if (!wire.started || (wire.peerChoking && !wire.anyAllowed)) return;
    if (!wire.downloaded) return this._probeWire(wire);
    if (!this._select(wire, false)) this._select(wire, true);
};

// Новый пир: один блок с конца окна — вдруг он не отдаёт, а место важное
Engine.prototype._probeWire = function (wire) {
    if (wire.requests.length) return;
    for (var i = this.windows.length - 1; i >= 0; i--) {
        for (var j = this.windows[i].to; j >= this.windows[i].from; j--) {
            if (gives(wire, j) && this._request(wire, j, false)) return;
        }
    }
    // всё уже разобрано — подхватить чужое медленное
    this._select(wire, true);
};

Engine.prototype._select = function (wire, hotswap) {
    var max = queueSize(wire);
    if (wire.requests.length >= max) return true;
    var rank = this._ranker(wire);
    for (var i = 0; i < this.windows.length; i++) {
        var w = this.windows[i];
        for (var j = w.from; j <= w.to; j++) {
            if (this.pieces[j].done || !gives(wire, j) || !rank(j)) continue;
            while (wire.requests.length < max && this._request(wire, j, hotswap || this._critical[j])) {}
            if (wire.requests.length >= max) return true;
        }
    }
    return false;
};

// Медленному пиру не отдаём кусок, который быстрые соберут раньше него
Engine.prototype._ranker = function (wire) {
    var self = this;
    var wires = this.swarm.wires;
    var speed = wire.downloadSpeed() || 1;
    if (speed > FAST) return function () { return true; };
    var secs = MIN_REQUESTS * BLOCK / speed;
    var tries = 10, ptr = 0;
    return function (index) {
        if (!tries) return true;
        var missing = self.pieces[index].missing;
        for (; ptr < wires.length; ptr++) {
            var other = wires[ptr], otherSpeed = other.downloadSpeed();
            if (otherSpeed < FAST || otherSpeed <= speed || !other.peerPieces[index]) continue;
            if ((missing -= otherSpeed * secs) > 0) continue;
            tries--;
            return false;
        }
        return true;
    };
};

// Забрать блоки куска у самого медленного пира, если этот заметно быстрее
Engine.prototype._hotswap = function (wire, index) {
    var speed = wire.downloadSpeed();
    if (speed < BLOCK) return false;
    var p = this.pieces[index];
    var slow = null, slowSpeed = Infinity;
    Object.keys(p.owners).forEach(function (block) {
        var other = p.owners[block], otherSpeed = other.downloadSpeed();
        if (other === wire || otherSpeed >= FAST || 2 * otherSpeed > speed || otherSpeed >= slowSpeed) return;
        slow = other;
        slowSpeed = otherSpeed;
    });
    if (!slow) return false;
    Object.keys(p.owners).forEach(function (block) {
        if (p.owners[block] !== slow) return;
        delete p.owners[block];
        p.cancelled.push(Number(block));
    });
    return true;
};

Engine.prototype._request = function (wire, index, hotswap) {
    var self = this;
    var p = this.pieces[index];
    if (p.done || !this._allocate(index)) return false;
    var block = p.reserve();
    if (block < 0 && hotswap && this._hotswap(wire, index)) block = p.reserve();
    if (block < 0) return false;

    var stamp = p.stamp;
    p.owners[block] = wire;
    wire.request(index, block * BLOCK, p.size(block), function (err, data) {
        if (self.destroyed) return;
        self._schedule();
        if (err && err.rejected) wire.refused[index] = Date.now() + REFUSED_MS;
        if (p.stamp !== stamp || p.done) return;
        var mine = p.owners[block] === wire;
        if (mine) delete p.owners[block];
        if (err) {
            // блок у нас уже забрали — вернёт его новый владелец
            if (mine) p.cancelled.push(block);
            return;
        }
        self._onblock(p, index, block, data, wire);
    });
    return true;
};

Engine.prototype._onblock = function (p, index, block, data, wire) {
    if (p.got[block] || data.length !== p.size(block)) return;
    data.copy(p.buffer, block * BLOCK);
    p.got[block] = 1;
    p.missing -= data.length;
    if (p.sources.indexOf(wire) < 0) p.sources.push(wire);
    if (p.missing) return;

    if (sha1(p.buffer) !== this.torrent.pieces[index]) {
        var sources = p.sources;
        p.reset();
        this._release(index);
        this.emit('invalid', index);
        sources.forEach(this._strike, this);
        return;
    }
    p.done = true;
    p.owners = {};
    p.sources = [];
    this.have.set(index, true);
    // Куски мы забываем, а пиры помнят: объявив все, стали бы для них сидом, и
    // отдавать нам перестали бы. Поэтому объявляем не больше половины торрента
    if (!this._announced[index] && this._announcedCount < this.pieces.length / 2) {
        this._announced[index] = true;
        this._announcedCount++;
        this.swarm.wires.forEach(function (w) { if (w.started) w.have(index); });
    }
    this.emit('piece', index);
};

Engine.prototype._strike = function (wire) {
    var now = Date.now();
    wire.strikes = wire.strikes.filter(function (t) { return now - t < STRIKES_MS; });
    wire.strikes.push(now);
    if (wire.strikes.length <= STRIKES_MAX) return;
    this._blocked[wire.peerAddress.split(':')[0]] = true;
    this.swarm.remove(wire.peerAddress);
    wire.destroy();
};

// ---------- пир ----------

Engine.prototype._onwire = function (wire) {
    wire.strikes = [];
    wire.started = false;
    wire.refused = {};
    wire.anyAllowed = false;
    // bitfield идёт первым после рукопожатия; пустой не нужен
    if (this.allocated) wire.bitfield(this.have);
    else wire.haveNone();
    this._exchange(wire);
    if (this.torrent) this._startWire(wire);
};

Engine.prototype._startWire = function (wire) {
    var self = this;
    var timer = null;
    wire.started = true;
    wire.setTimeout(REQUEST_TIMEOUT, function () { wire.destroy(); });
    if (this.windows.length) wire.interested();

    // Не отдаёт, а в очереди есть другие — освободить место
    function onchoked() {
        if (self.swarm.queued() > 2 * (self.swarm.size - self.swarm.wires.length) && wire.amInterested) return wire.destroy();
        timer = setTimeout(onchoked, CHOKE_TIMEOUT);
    }
    function update() { self._schedule(); }
    // число кусков известно только теперь
    function haveAll() {
        for (var i = 0; i < self.pieces.length; i++) wire.peerPieces[i] = true;
        update();
    }

    timer = setTimeout(onchoked, CHOKE_TIMEOUT);
    wire.on('close', function () { clearTimeout(timer); });
    wire.on('choke', function () { clearTimeout(timer); timer = setTimeout(onchoked, CHOKE_TIMEOUT); });
    wire.on('unchoke', function () { clearTimeout(timer); update(); });
    wire.on('bitfield', update);
    wire.on('have', update);
    wire.on('have-all', haveAll);
    wire.on('allowed', function () { wire.anyAllowed = true; update(); });
    if (wire.peerHaveAll) haveAll();
    wire.anyAllowed = Object.keys(wire.allowed).length > 0;
    wire.on('request', function (index, offset, length, cb) {
        var data = self.pieces[index] && self.pieces[index].done ? self.pieces[index].buffer : null;
        if (!data || length > 131072 || offset + length > data.length) return cb(new Error('нет куска'));
        // копия: буфер куска может уйти под другой, пока пир читает
        cb(null, bufferFrom(data.slice(offset, offset + length)));
    });
    update();
};

Engine.prototype.isSeeder = function (wire) {
    if (wire.seeder) return true;
    if (!this.torrent || wire.peerPieces.length < this.pieces.length) return false;
    for (var i = 0; i < this.pieces.length; i++) if (!wire.peerPieces[i]) return false;
    wire.seeder = true;
    return true;
};

Engine.prototype._rechoke = function () {
    var self = this;
    var slots = UPLOAD_SLOTS;
    this.swarm.wires.filter(function (wire) {
        if (wire.started && !self.isSeeder(wire)) return true;
        wire.choke();
        return false;
    }).sort(function (a, b) {
        return b.downloadSpeed() - a.downloadSpeed();
    }).forEach(function (wire) {
        if (!wire.peerInterested || slots <= 0) return wire.choke();
        slots--;
        wire.unchoke();
    });
};

// ---------- расширения (BEP 10): метаданные от пиров (ut_metadata, BEP 9) и пиры от пиров (pex.js) ----------

var OUR_ID = 1;

Engine.prototype._hello = function (wire) {
    if (!wire.peerExtensions.extended) return;
    var hello = { m: { ut_metadata: OUR_ID }, p: this.port, reqq: 250, v: 'MonoServer ' + VERSION };
    this._pex.describe(hello.m);
    if (this.metadata) hello.metadata_size = this.metadata.length;
    wire.extended(0, hello);
};

Engine.prototype._exchange = function (wire) {
    var self = this;

    wire.on('extended', function (id, ext) {
        if (id === 0) onhandshake(ext);
        else if (id === OUR_ID) onmessage(ext);
        else self._pex.onmessage(wire, id, ext);
    });

    function onhandshake(ext) {
        var h;
        try { h = bncode.decode(ext); } catch (e) { return; }
        if (!h || typeof h !== 'object') return;
        self._pex.onhandshake(wire, h);
        if (!h.m || !h.m.ut_metadata || wire.metaChannel) return;
        wire.metaChannel = h.m.ut_metadata;
        wire.metaSize = h.metadata_size;
        if (self.metadata || !(wire.metaSize > 0 && wire.metaSize <= META_MAX)) return;
        for (var i = 0; i * META_BLOCK < wire.metaSize; i++) {
            if (!self._metaPieces[i]) wire.extended(wire.metaChannel, { msg_type: 0, piece: i });
        }
    }

    function onmessage(ext) {
        var end, m;
        try {
            end = ext.toString('binary').indexOf('ee') + 2;
            m = bncode.decode(ext.slice(0, end < 2 ? ext.length : end));
        } catch (e) { return; }
        if (!m || !(m.piece >= 0) || !wire.metaChannel) return;
        if (m.msg_type === 0) {
            var from = m.piece * META_BLOCK;
            if (!self.metadata || from >= self.metadata.length) return wire.extended(wire.metaChannel, { msg_type: 2, piece: m.piece });
            wire.extended(wire.metaChannel, Buffer.concat([
                bncode.encode({ msg_type: 1, piece: m.piece, total_size: self.metadata.length }),
                self.metadata.slice(from, from + META_BLOCK)
            ]));
            return;
        }
        if (m.msg_type !== 1 || self.metadata || !(wire.metaSize > 0)) return;
        self._metaPieces[m.piece] = bufferFrom(ext.slice(end));
        var list = [];
        for (var i = 0; i * META_BLOCK < wire.metaSize; i++) {
            if (!self._metaPieces[i]) return;
            list.push(self._metaPieces[i]);
        }
        self._metaPieces = [];
        var metadata = Buffer.concat(list);
        if (sha1(metadata) === self.infoHash) self._ontorrent(metadata);
    }

    this._hello(wire);
};

module.exports = Engine;
