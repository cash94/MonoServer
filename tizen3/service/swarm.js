// Соединения с пирами одного торрента. На основе peer-wire-swarm 0.12.2
// (MIT, Mathias Buus). Отличия: порт для входящих один на службу и не
// закрывается между торрентами; число известных пиров ограничено; к пиру ищем
// путь: TCP, оборвал рукопожатие — с шифром, не соединился — по uTP.
var net = require('net');
var util = require('util');
var EventEmitter = require('events').EventEmitter;
var fifo = require('fifo');
var once = require('once');
var speedometer = require('speedometer');
var bufferFrom = require('buffer-from');
var peerWireProtocol = require('./wire');
var mse = require('./mse');
var utp = require('./utp');

var HANDSHAKE_TIMEOUT = 15000;
var CONNECT_TIMEOUT = 4000;
var RECONNECT_WAIT = [1000, 5000, 15000];
var MAX_PEERS = 400;
var UTP_DIALS = 24;            // попыток uTP сразу; они дёшевы и мест у TCP не занимают
var SPARE = 10;                // сверх предела — входящим и дозвонившимся по uTP
var TWIN_WAIT = 5000;

/** crypt — хэш торрента, если исходящее надо шифровать; onready — можно слать рукопожатие */
function createWire(connection, incoming, crypt, onready, onhandshake) {
    var wire = peerWireProtocol({ speed: 10 });

    function destroy() { connection.destroy(); }

    var connectTimer = incoming ? null : setTimeout(destroy, CONNECT_TIMEOUT);
    var handshakeTimer = setTimeout(destroy, HANDSHAKE_TIMEOUT);

    wire.opened = false;
    wire.encrypted = false;
    connection.on('connect', function () {
        wire.opened = true;
        clearTimeout(connectTimer);
    });
    wire.once('handshake', function (infoHash, peerId) {
        clearTimeout(handshakeTimer);
        wire.remoteId = peerId.toString('binary');
        onhandshake(infoHash.toString('hex'), peerId);
    });
    connection.on('end', destroy);
    connection.on('error', destroy);
    connection.on('close', function () {
        clearTimeout(connectTimer);
        clearTimeout(handshakeTimer);
        wire.destroy();
    });

    function begin(keys, plain, rest) {
        if (keys) {
            wire.encrypt = keys.encrypt;
            wire.decrypt = keys.decrypt;
            wire.encrypted = true;
        }
        if (onready) onready();
        if (plain) wire.feed(plain);
        if (rest && rest.length) wire.write(rest);
        connection.pipe(wire).pipe(connection);
    }

    if (incoming) mse.incoming(connection, function () { return Object.keys(swarms); }, begin);
    else if (crypt) connection.once('connect', function () { mse.outgoing(connection, crypt, begin); });
    else process.nextTick(begin);
    return wire;
}

// ---------- входящие: один порт на все торренты ----------

var swarms = {};
var server = null;

function onincoming(connection) {
    var wire = createWire(connection, true, null, null, function (infoHash, peerId) {
        var swarm = swarms[infoHash];
        if (!swarm || peerId.equals(swarm.peerId) || swarm.connections.length >= swarm.size + SPARE) return connection.destroy();
        swarm._onincoming(connection, wire);
    });
}

function listen(port, onerror) {
    if (server) return;
    server = net.createServer(onincoming);
    server.on('error', onerror);
    server.listen(port);
}

function setUtp(on, port, onerror) {
    if (on) utp.open(port, onincoming, onerror);
    else utp.close();
}

// ---------- торрент ----------

function Swarm(infoHash, peerId, size) {
    EventEmitter.call(this);
    this.setMaxListeners(0);
    this.infoHash = infoHash;
    this.peerId = bufferFrom(peerId);
    this.size = size;
    this.connections = [];
    this.wires = [];
    this.downloaded = 0;
    this.uploaded = 0;
    this.downloadSpeed = speedometer();
    this.uploadSpeed = speedometer();
    this.known = 0;
    this._destroyed = false;
    this._queue = fifo();
    this._utpQueue = fifo();
    this._utpDials = 0;
    this._peers = {};
    swarms[infoHash] = this;
}

util.inherits(Swarm, EventEmitter);

Swarm.prototype.queued = function () { return this._queue.length; };

Swarm.prototype.add = function (addr) {
    if (this._destroyed || this._peers[addr] || this.known >= MAX_PEERS) return;
    var port = Number(addr.split(':')[1]);
    if (!(port > 0 && port < 65535)) return;
    this._enqueue(addr, this._remember(addr), false);
};

Swarm.prototype._remember = function (addr) {
    this.known++;
    return (this._peers[addr] = {
        queue: null, node: null, connection: null, wire: null, timer: null, reconnect: false, retries: 0, remoteId: '', utp: false, crypt: false
    });
};

Swarm.prototype._enqueue = function (addr, peer, first) {
    peer.queue = peer.utp ? this._utpQueue : this._queue;
    peer.node = first ? peer.queue.unshift(addr) : peer.queue.push(addr);
    this._drain();
};

/** Пробивка NAT (BEP 55): пир в эту же секунду подключается к нам */
Swarm.prototype.punch = function (addr) {
    if (this._destroyed || !utp.active() || this.find(addr)) return;
    var peer = this._peers[addr];
    if (peer && peer.wire && (peer.wire.opened || peer.utp)) return;
    this._remove(addr);
    peer = this._remember(addr);
    peer.utp = peer.punched = true;
    this._connect(addr);
};

/** Подключённый пир по адресу, где он принимает соединения */
Swarm.prototype.find = function (addr) {
    return this.wires.filter(function (wire) { return wire.peerAddress === addr || wire.listenAddress === addr; })[0];
};

Swarm.prototype.remove = function (addr) {
    this._remove(addr);
    this._drain();
};

Swarm.prototype.destroy = function () {
    if (this._destroyed) return;
    this._destroyed = true;
    if (swarms[this.infoHash] === this) delete swarms[this.infoHash];
    Object.keys(this._peers).forEach(this._remove, this);
    this.connections.slice().forEach(function (connection) { connection.destroy(); });
    this.removeAllListeners();
};

Swarm.prototype._remove = function (addr) {
    var peer = this._peers[addr];
    if (!peer) return;
    delete this._peers[addr];
    this.known--;
    if (peer.node) peer.queue.remove(peer.node);
    clearTimeout(peer.timer);
    if (peer.connection) peer.connection.destroy();
};

Swarm.prototype._drain = function () {
    while (!this._destroyed && this.connections.length < this.size && this._queue.length) this._connect(this._queue.shift());
    while (!this._destroyed && this._utpDials < UTP_DIALS && this.wires.length < this.size && this._utpQueue.length) this._connect(this._utpQueue.shift());
};

Swarm.prototype._connect = function (addr) {
    var self = this;
    var peer = this._peers[addr];
    if (!peer) return;
    var parts = addr.split(':'), port = Number(parts[1]);
    var overUtp = peer.utp && utp.active();
    var connection = overUtp ? utp.connect(port, parts[0]) : net.connect(port, parts[0]);
    peer.node = null;
    peer.timer = null;

    var wire = createWire(connection, false, peer.crypt ? this.infoHash : null, function () {
        wire.handshake(self.infoHash, self.peerId);
    }, function (infoHash, peerId) {
        if (infoHash !== self.infoHash) return connection.destroy();
        if (peerId.equals(self.peerId)) return self.remove(addr);   // трекер вернул нас самих
        peer.reconnect = true;
        peer.retries = 0;
        peer.remoteId = wire.remoteId;
        self._onwire(connection, wire);
    });
    wire.peerAddress = wire.listenAddress = addr;
    wire.utp = overUtp;
    wire.punched = !!peer.punched;
    peer.connection = connection;
    peer.wire = wire;

    if (overUtp) {
        this._utpDials++;
        var dialed = once(function () { self._utpDials--; });
        connection.once('close', dialed);
        connection.once('connect', function () {
            dialed();
            if (self.connections.length >= self.size + SPARE) return self.remove(addr);
            self._onconnection(connection);
        });
    } else this._onconnection(connection);

    connection.once('close', function () {
        peer.connection = null;
        peer.wire = null;
        if (self._peers[addr] === peer) self._retry(addr, peer, wire.opened);
        self._drain();
    });
};

/** Соединение закрылось: подождать и повторить, попробовать иначе или забыть пира */
Swarm.prototype._retry = function (addr, peer, opened) {
    var self = this;
    if (peer.reconnect && peer.retries < RECONNECT_WAIT.length) {
        var twin = this.wires.some(function (w) { return w.remoteId === peer.remoteId; });
        if (twin) return this._remove(addr);
        peer.timer = setTimeout(function () { self._enqueue(addr, peer, false); }, RECONNECT_WAIT[peer.retries++]);
        return;
    }
    if (!peer.reconnect && opened && !peer.crypt) {
        peer.crypt = true;
        return this._enqueue(addr, peer, true);
    }
    if (!peer.reconnect && !opened && !peer.utp && utp.active()) {
        peer.utp = true;
        peer.crypt = false;
        return this._enqueue(addr, peer, false);
    }
    this._remove(addr);
    if (!opened) this.emit('unreachable', addr);
};

Swarm.prototype._onincoming = function (connection, wire) {
    wire.peerAddress = String(connection.remoteAddress).replace('::ffff:', '') + ':' + connection.remotePort;
    wire.incoming = true;
    wire.utp = !(connection instanceof net.Socket);
    // по uTP пир шлёт с того же порта, на котором слушает; по TCP порт назовёт сам (BEP 10)
    wire.listenAddress = wire.utp ? wire.peerAddress : '';
    wire.handshake(this.infoHash, this.peerId);
    this._onconnection(connection);
    this._onwire(connection, wire);
};

Swarm.prototype._onconnection = function (connection) {
    var self = this;
    this.connections.push(connection);
    connection.once('close', function () {
        var i = self.connections.indexOf(connection);
        if (i >= 0) self.connections.splice(i, 1);
        self._drain();
    });
};

Swarm.prototype._onwire = function (connection, wire) {
    var self = this;
    wire.on('download', function (n) {
        self.downloaded += n;
        self.downloadSpeed(n);
    });
    wire.on('upload', function (n) {
        self.uploaded += n;
        self.uploadSpeed(n);
    });
    var cleanup = once(function () {
        var i = self.wires.indexOf(wire);
        if (i >= 0) self.wires.splice(i, 1);
        connection.destroy();
    });
    connection.on('close', cleanup);
    wire.on('end', cleanup);
    wire.on('close', cleanup);
    wire.on('finish', cleanup);
    this.wires.push(wire);
    this._untwin(wire);
    this.emit('wire', wire);
};

function host(wire) { return wire.peerAddress.split(':')[0]; }

// Подключились друг к другу одновременно (после пробивки NAT — всегда). Другие
// программы лишнее соединение закрывают сами; если через 5 с живы оба, остаётся
// то, которое начал пир с меньшим id, — обе стороны выберут одно и то же
Swarm.prototype._untwin = function (wire) {
    var self = this;
    var twin = this.wires.filter(function (w) { return w !== wire && w.remoteId === wire.remoteId && host(w) === host(wire); })[0];
    if (!twin) return;
    setTimeout(function () {
        if (self._destroyed || self.wires.indexOf(wire) < 0 || self.wires.indexOf(twin) < 0) return;
        var keepIncoming = wire.remoteId < self.peerId.toString('binary');
        var extra = !wire.incoming === !twin.incoming || !!wire.incoming !== keepIncoming ? wire : twin;
        if (extra.incoming) extra.destroy();
        else self.remove(extra.peerAddress);
    }, TWIN_WAIT);
};

module.exports = { Swarm: Swarm, listen: listen, setUtp: setUtp };
