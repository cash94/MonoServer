// Пиры от пиров одного торрента: обмен адресами (ut_pex, BEP 11) и пробивка NAT
// через общего знакомого (ut_holepunch, BEP 55). Инициатор просит посредника,
// тот обоим шлёт connect, и оба сразу подключаются друг к другу по uTP: свой
// пакет открывает у своего роутера дорогу встречному. Закрытым торрентам нельзя.
var bncode = require('bncode');
var bufferFrom = require('buffer-from');

var PEX_ID = 2, HOLEPUNCH_ID = 3;
var SEND_MS = 60000;
var RECEIVE_MS = 30000;        // чаще не слушаем
var PEERS_MAX = 50;            // за одно сообщение, BEP 11
var ENCRYPTED = 1, SEED = 2, UTP = 4, HOLEPUNCH = 8, REACHABLE = 16;
var RENDEZVOUS = 0, CONNECT = 1, ERROR = 2;
var NO_SUCH_PEER = 1, NOT_CONNECTED = 2, NO_SUPPORT = 3;
var ASK_AGAIN_MS = 10 * 60 * 1000, PUNCH_AGAIN_MS = 30000;
var RELAY_PER_MINUTE = 30;
var BOOK_MAX = 1000;

function pack(addr) {
    var parts = addr.split(':'), ip = parts[0].split('.'), b = new Buffer(6);
    for (var i = 0; i < 4; i++) b[i] = Number(ip[i]);
    b.writeUInt16BE(Number(parts[1]), 4);
    return b;
}

function unpack(b, at) { return [b[at], b[at + 1], b[at + 2], b[at + 3]].join('.') + ':' + b.readUInt16BE(at + 4); }

/** hooks: wires(), find(адрес), add(адрес), punch(адрес), seeder(пир) */
function Pex(hooks) {
    var self = this;
    this.hooks = hooks;
    this.stopped = false;
    this._book = {};           // адрес → пир, который может с ним свести
    this._booked = 0;
    this._asked = {};
    this._punched = {};
    this._timer = setInterval(function () { self._send(); }, SEND_MS / 4);
}

Pex.prototype.stop = function () {
    this.stopped = true;
    clearInterval(this._timer);
    this._book = {};
};

/** Дополнить «m» приветствия; у закрытого торрента — отозвать */
Pex.prototype.describe = function (m) {
    m.ut_pex = this.stopped ? 0 : PEX_ID;
    m.ut_holepunch = this.stopped ? 0 : HOLEPUNCH_ID;
};

Pex.prototype.onhandshake = function (wire, h) {
    if (h.m && h.m.ut_pex !== undefined) wire.pexId = Number(h.m.ut_pex) || 0;
    if (h.m && h.m.ut_holepunch !== undefined) wire.holepunchId = Number(h.m.ut_holepunch) || 0;
    if (wire.incoming && !wire.utp && h.p > 0 && h.p < 65536) wire.listenAddress = wire.peerAddress.split(':')[0] + ':' + h.p;
};

Pex.prototype.onmessage = function (wire, id, ext) {
    if (this.stopped) return;
    if (id === PEX_ID) this._onpex(wire, ext);
    else if (id === HOLEPUNCH_ID) this._onholepunch(wire, ext);
};

// ---------- обмен адресами ----------

Pex.prototype._onpex = function (wire, ext) {
    var now = Date.now(), m;
    if (now - (wire.pexHeard || 0) < RECEIVE_MS) return;
    wire.pexHeard = now;
    try { m = bncode.decode(ext); } catch (e) { return; }
    if (!m || !Buffer.isBuffer(m.added)) return;
    var flags = Buffer.isBuffer(m['added.f']) ? m['added.f'] : null;
    for (var i = 0; i < 2 * PEERS_MAX && (i + 1) * 6 <= m.added.length; i++) {
        var addr = unpack(m.added, i * 6);
        if (flags && flags[i] & HOLEPUNCH) this._remember(addr, wire);
        this.hooks.add(addr);
    }
};

Pex.prototype._remember = function (addr, wire) {
    if (!this._book[addr] && ++this._booked > BOOK_MAX) {
        this._book = {};
        this._booked = 1;
    }
    this._book[addr] = wire;
};

Pex.prototype._send = function () {
    var self = this, now = Date.now(), known = {};
    this.hooks.wires().forEach(function (w) {
        if (!/^\d+\.\d+\.\d+\.\d+:\d+$/.test(w.listenAddress)) return;
        known[w.listenAddress] = (w.encrypted ? ENCRYPTED : 0) | (self.hooks.seeder(w) ? SEED : 0) | (w.utp ? UTP : 0) |
            (w.holepunchId ? HOLEPUNCH : 0) | (w.incoming || w.punched ? 0 : REACHABLE);
    });
    this.hooks.wires().forEach(function (w) {
        if (!w.pexId || now - (w.pexSent || 0) < SEND_MS) return;
        var told = w.pexTold || {}, next = {}, added = [], flags = [], dropped = [];
        Object.keys(told).forEach(function (addr) {
            if (known[addr] !== undefined || dropped.length >= PEERS_MAX) next[addr] = true;
            else dropped.push(pack(addr));
        });
        Object.keys(known).forEach(function (addr) {
            if (told[addr] || addr === w.listenAddress || added.length >= PEERS_MAX) return;
            next[addr] = true;
            added.push(pack(addr));
            flags.push(known[addr]);
        });
        if (!added.length && !dropped.length) return;
        w.pexSent = now;
        w.pexTold = next;
        w.extended(w.pexId, { added: Buffer.concat(added), 'added.f': bufferFrom(flags), dropped: Buffer.concat(dropped) });
    });
};

// ---------- пробивка NAT ----------

function often(book, addr, ms) {
    var now = Date.now();
    if (now - (book[addr] || 0) < ms) return true;
    Object.keys(book).forEach(function (a) { if (now - book[a] >= ms) delete book[a]; });
    book[addr] = now;
    return false;
}

function message(wire, type, addr, code) {
    var b = new Buffer(12);
    b[0] = type;
    b[1] = 0;                  // IPv4
    pack(addr).copy(b, 2);
    b.writeUInt32BE(code || 0, 8);
    wire.extended(wire.holepunchId, b);
}

/** До пира не достучались ни по TCP, ни по uTP */
Pex.prototype.unreachable = function (addr) {
    var relay = this._book[addr];
    if (this.stopped || !relay || !relay.holepunchId || this.hooks.wires().indexOf(relay) < 0) return;
    if (often(this._asked, addr, ASK_AGAIN_MS)) return;
    message(relay, RENDEZVOUS, addr);
};

Pex.prototype._onholepunch = function (wire, b) {
    if (!wire.holepunchId || b.length < 8 || b[1] !== 0 || b.readUInt16BE(6) === 0) return;
    var addr = unpack(b, 2);
    if (b[0] === CONNECT) {
        if (!often(this._punched, addr, PUNCH_AGAIN_MS)) this.hooks.punch(addr);
        return;
    }
    if (b[0] !== RENDEZVOUS) return;
    var minute = Math.floor(Date.now() / 60000);
    if (wire.relayMinute !== minute) {
        wire.relayMinute = minute;
        wire.relayed = 0;
    }
    if (++wire.relayed > RELAY_PER_MINUTE || !wire.listenAddress) return;
    var target = this.hooks.find(addr);
    if (!target) return message(wire, ERROR, addr, NOT_CONNECTED);
    if (target === wire) return message(wire, ERROR, addr, NO_SUCH_PEER);
    if (!target.holepunchId) return message(wire, ERROR, addr, NO_SUPPORT);
    message(target, CONNECT, wire.listenAddress);
    message(wire, CONNECT, addr);
};

module.exports = Pex;
