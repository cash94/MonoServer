// Соединения с пирами одного торрента. На основе peer-wire-swarm 0.12.2
// (MIT, Mathias Buus). Отличия: без uTP; порт для входящих один на службу и не
// закрывается между торрентами; число известных пиров ограничено.
var net = require('net');
var util = require('util');
var EventEmitter = require('events').EventEmitter;
var fifo = require('fifo');
var once = require('once');
var speedometer = require('speedometer');
var bufferFrom = require('buffer-from');
var peerWireProtocol = require('peer-wire-protocol');

var HANDSHAKE_TIMEOUT = 15000;
var CONNECT_TIMEOUT = 4000;
var RECONNECT_WAIT = [1000, 5000, 15000];
var MAX_PEERS = 400;

function createWire(connection, incoming, onhandshake) {
    var wire = peerWireProtocol({ speed: 10 });

    function destroy() { connection.destroy(); }

    var connectTimer = incoming ? null : setTimeout(destroy, CONNECT_TIMEOUT);
    var handshakeTimer = setTimeout(destroy, HANDSHAKE_TIMEOUT);

    connection.on('connect', function () { clearTimeout(connectTimer); });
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
    connection.pipe(wire).pipe(connection);
    return wire;
}

// ---------- входящие: один порт на все торренты ----------

var swarms = {};
var server = null;

function listen(port, onerror) {
    if (server) return;
    server = net.createServer(function (connection) {
        var wire = createWire(connection, true, function (infoHash, peerId) {
            var swarm = swarms[infoHash];
            if (!swarm || peerId.equals(swarm.peerId) || swarm.connections.length >= swarm.size + 10) return connection.destroy();
            swarm._onincoming(connection, wire);
        });
    });
    server.on('error', onerror);
    server.listen(port);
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
    this._peers = {};
    swarms[infoHash] = this;
}

util.inherits(Swarm, EventEmitter);

Swarm.prototype.queued = function () { return this._queue.length; };

Swarm.prototype.add = function (addr) {
    if (this._destroyed || this._peers[addr] || this.known >= MAX_PEERS) return;
    var port = Number(addr.split(':')[1]);
    if (!(port > 0 && port < 65535)) return;
    this._peers[addr] = { node: this._queue.push(addr), wire: null, timer: null, reconnect: false, retries: 0 };
    this.known++;
    this._drain();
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
    if (peer.node) this._queue.remove(peer.node);
    clearTimeout(peer.timer);
    if (peer.wire) peer.wire.destroy();
};

Swarm.prototype._drain = function () {
    while (!this._destroyed && this.connections.length < this.size && this._queue.length) this._connect(this._queue.shift());
};

Swarm.prototype._connect = function (addr) {
    var self = this;
    var peer = this._peers[addr];
    if (!peer) return;
    var parts = addr.split(':');
    var connection = net.connect(Number(parts[1]), parts[0]);
    peer.node = null;
    peer.timer = null;

    var wire = createWire(connection, false, function (infoHash, peerId) {
        if (infoHash !== self.infoHash) return connection.destroy();
        if (peerId.equals(self.peerId)) return self.remove(addr);   // трекер вернул нас самих
        peer.reconnect = true;
        peer.retries = 0;
        self._onwire(connection, wire);
    });

    wire.on('end', function () {
        peer.wire = null;
        if (self._peers[addr] !== peer) return;
        if (!peer.reconnect || self._destroyed || peer.retries >= RECONNECT_WAIT.length) return self._remove(addr);
        peer.timer = setTimeout(function () {
            peer.node = self._queue.push(addr);
            self._drain();
        }, RECONNECT_WAIT[peer.retries++]);
    });

    peer.wire = wire;
    this._onconnection(connection);
    wire.peerAddress = addr;
    wire.handshake(this.infoHash, this.peerId);
};

Swarm.prototype._onincoming = function (connection, wire) {
    wire.peerAddress = String(connection.remoteAddress).replace('::ffff:', '') + ':' + connection.remotePort;
    wire.incoming = true;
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
    this.emit('wire', wire);
};

module.exports = { Swarm: Swarm, listen: listen };
