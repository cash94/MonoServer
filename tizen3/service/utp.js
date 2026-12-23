// uTP (BEP 29): соединения с пирами поверх UDP, один сокет на службу. Нужен
// для пиров, до которых по TCP не дойти, и для пробивки NAT. Поток ведёт себя
// как net.Socket: событие connect, destroy(), remoteAddress, remotePort.
var dgram = require('dgram');
var crypto = require('crypto');
var util = require('util');
var Duplex = require('stream').Duplex;

var DATA = 0, FIN = 1, STATE = 2, RESET = 3, SYN = 4;
var HEADER = 20;
var PAYLOAD = 1380;            // с заголовками помещается и в туннели
var PACKET = HEADER + PAYLOAD;
var RECV_WINDOW = 512 * 1024;
var REORDER_MAX = 1024;        // пакетов впереди пропавшего
var SEND_BUFFER = 64 * 1024;
var CWND_MAX = 256 * 1024;
var TARGET_US = 100000;        // LEDBAT: сколько своей задержки терпим
var GAIN = 3000;
var TICK_MS = 100;
var RTO_MIN = 500, RTO_MAX = 8000;
var SYN_MS = 700;
var RESENDS_MAX = 6;
var KEEPALIVE_MS = 25000;      // у роутера запись о UDP живёт около 30 с
var DEAD_MS = 150000;
var STREAMS_MAX = 150;

var socket = null, opened = false, onincoming = null, timer = null;
var streams = {}, count = 0;   // адрес:порт/id приёма → поток

function micros() {
    var t = process.hrtime();
    return (t[0] * 1000000 + Math.floor(t[1] / 1000)) % 4294967296;
}

/** a − b для 16-битных номеров, со знаком */
function diff(a, b) { return (a - b) << 16 >> 16; }

function key(host, port, id) { return host + ':' + port + '/' + id; }

function sendRaw(buffer, port, host) {
    if (socket) socket.send(buffer, 0, buffer.length, port, host, function () {});
}

function header(buffer, type, extension, id, delay, window, seq, ack) {
    buffer[0] = type << 4 | 1;
    buffer[1] = extension;
    buffer.writeUInt16BE(id, 2);
    buffer.writeUInt32BE(micros(), 4);
    buffer.writeUInt32BE(delay, 8);
    buffer.writeUInt32BE(window, 12);
    buffer.writeUInt16BE(seq, 16);
    buffer.writeUInt16BE(ack, 18);
}

// ---------- поток ----------

function Stream(host, port, recvId, sendId, seq) {
    Duplex.call(this, { highWaterMark: 64 * 1024 });
    this.remoteAddress = host;
    this.remotePort = port;
    this.connected = false;
    this.destroyed = false;
    this._recvId = recvId;
    this._sendId = sendId;
    this._seq = seq;           // номер следующего нашего пакета
    this._ack = 0;             // последний принятый по порядку
    this._ahead = {};          // принятые впереди пропавшего
    this._aheadCount = 0;
    this._aheadBytes = 0;
    this._eof = -1;
    this._delay = 0;           // задержка пакетов пира — возвращаем ему
    this._told = RECV_WINDOW;  // окно, о котором пир знает
    this._ackDue = false;

    this._ending = false;
    this._out = [];            // ещё не разложено по пакетам
    this._outBytes = 0;
    this._writeCb = null;
    this._flushing = false;
    this._sent = [];           // отправлено и не подтверждено
    this._flight = 0;
    this._theirWindow = PACKET;
    this._cwnd = 4 * PACKET;
    this._slowStart = true;
    this._cutAt = 0;
    this._base = null;         // наименьшая задержка: пустая очередь по дороге
    this._baseAt = 0;
    this._rtt = 0;
    this._rttVar = 0;
    this._rto = 1000;
    this._dups = 0;
    this._lastAck = -1;
    this._heard = this._spoke = Date.now();

    this._key = key(host, port, recvId);
    streams[this._key] = this;
    count++;
    if (!timer) timer = setInterval(tick, TICK_MS);
    this.on('finish', function () { this._finish(); });
}

util.inherits(Stream, Duplex);

Stream.prototype._window = function () {
    return Math.max(0, RECV_WINDOW - this._aheadBytes - this._readableState.length);
};

Stream.prototype._read = function () {
    // читатель освободил окно, а пир думает, что оно закрыто
    if (this.connected && this._told < PACKET && this._window() > RECV_WINDOW / 2) this._ackLater();
};

Stream.prototype._write = function (data, encoding, cb) {
    if (this.destroyed) return cb();
    this._out.push(data);
    this._outBytes += data.length;
    if (this._outBytes < SEND_BUFFER) cb();
    else this._writeCb = cb;
    this._flushLater();
};

// Запросы блоков пишутся по 17 байт — пусть сложатся в один пакет
Stream.prototype._flushLater = function () {
    if (this._flushing) return;
    this._flushing = true;
    var self = this;
    setImmediate(function () {
        self._flushing = false;
        self._flush();
    });
};

Stream.prototype._flush = function () {
    if (!this.connected || this.destroyed) return;
    var window = Math.min(this._cwnd, this._theirWindow);
    while (this._outBytes && (this._flight + HEADER + Math.min(PAYLOAD, this._outBytes) <= window || !this._flight)) {
        this._packet(DATA, Math.min(PAYLOAD, this._outBytes));
    }
    if (this._writeCb && this._outBytes < SEND_BUFFER) {
        var cb = this._writeCb;
        this._writeCb = null;
        cb();
    }
    if (this._ending && !this._outBytes) {
        this._ending = false;
        this._packet(FIN, 0);
    }
};

Stream.prototype._packet = function (type, size) {
    var buffer = new Buffer(HEADER + size), at = HEADER;
    while (at < buffer.length) {
        var first = this._out[0], n = Math.min(first.length, buffer.length - at);
        first.copy(buffer, at, 0, n);
        at += n;
        if (n === first.length) this._out.shift();
        else this._out[0] = first.slice(n);
    }
    this._outBytes -= size;
    var p = { type: type, seq: this._seq, buffer: buffer, at: 0, tries: 0, lost: false };
    this._seq = (this._seq + 1) & 65535;
    this._sent.push(p);
    this._flight += buffer.length;
    this._transmit(p);
};

Stream.prototype._transmit = function (p) {
    p.at = this._spoke = Date.now();
    p.tries++;
    p.lost = false;
    this._told = this._window();
    header(p.buffer, p.type, 0, p.type === SYN ? this._recvId : this._sendId, this._delay, this._told, p.seq, this._ack);
    sendRaw(p.buffer, this.remotePort, this.remoteAddress);
    this._ackDue = false;      // подтверждение ушло вместе с данными
};

// Одно подтверждение на всю пачку принятых за проход пакетов
Stream.prototype._ackLater = function () {
    if (this._ackDue) return;
    this._ackDue = true;
    var self = this;
    setImmediate(function () { if (self._ackDue) self._sendAck(); });
};

Stream.prototype._sendAck = function (ack) {
    this._ackDue = false;
    if (this.destroyed) return;
    var mask = this._aheadCount ? this._selective() : null;
    var buffer = new Buffer(HEADER + (mask ? 2 + mask.length : 0));
    this._told = this._window();
    header(buffer, STATE, mask ? 1 : 0, this._sendId, this._delay, this._told, this._seq, ack === undefined ? this._ack : ack);
    if (mask) {
        buffer[HEADER] = 0;
        buffer[HEADER + 1] = mask.length;
        mask.copy(buffer, HEADER + 2);
    }
    this._spoke = Date.now();
    sendRaw(buffer, this.remotePort, this.remoteAddress);
};

// Бит n — принят пакет ack + 2 + n
Stream.prototype._selective = function () {
    var self = this, last = 0;
    var bits = Object.keys(this._ahead).map(function (seq) { return diff(Number(seq), self._ack) - 2; });
    bits.forEach(function (n) { if (n > last) last = n; });
    var mask = new Buffer(Math.min(128, (Math.floor(last / 32) + 1) * 4));
    mask.fill(0);
    bits.forEach(function (n) { if (n >= 0 && n < mask.length * 8) mask[n >> 3] |= 1 << (n & 7); });
    return mask;
};

/** Пакет от пира; данные — с байта from */
Stream.prototype._receive = function (type, packet, from, mask) {
    var seq = packet.readUInt16BE(16), ack = packet.readUInt16BE(18);
    this._heard = Date.now();
    this._delay = (micros() - packet.readUInt32BE(4)) >>> 0;
    if (type === RESET) return this.destroy();
    if (type === SYN) return this._sendAck();      // наш ответ потерялся
    this._theirWindow = packet.readUInt32BE(12);

    var fresh = false;
    if (!this.connected) {
        // ответ на наш SYN; номер в STATE — номер будущих данных, а не пакета
        if (!this._sent.length || ack !== this._sent[0].seq) return;
        this._ack = (seq - 1) & 65535;
        this.connected = fresh = true;
    }
    this._acknowledge(ack, mask, packet.readUInt32BE(8), type === STATE);
    if (fresh) this.emit('connect');
    if (this.destroyed) return;
    if (type === DATA || type === FIN) this._accept(type, seq, packet.slice(from));
    if (!this.destroyed) this._flush();
};

Stream.prototype._accept = function (type, seq, data) {
    var gap = diff(seq, this._ack);
    this._ackLater();
    if (gap <= 0 || gap > REORDER_MAX || this._ahead[seq]) return;
    if (type === FIN) this._eof = seq;
    if (gap > 1) {
        this._ahead[seq] = data;
        this._aheadCount++;
        this._aheadBytes += data.length;
        return;
    }
    this._deliver(seq, data);
    while (this._aheadCount && !this.destroyed) {
        seq = (seq + 1) & 65535;
        data = this._ahead[seq];
        if (!data) break;
        delete this._ahead[seq];
        this._aheadCount--;
        this._aheadBytes -= data.length;
        this._deliver(seq, data);
    }
};

Stream.prototype._deliver = function (seq, data) {
    this._ack = seq;
    if (seq === this._eof) this.push(null);
    else if (data.length) this.push(data);
};

// ---------- подтверждения и скорость отдачи ----------

Stream.prototype._acknowledge = function (ack, mask, delay, pure) {
    var self = this, acked = 0, now = Date.now(), after = 0;
    // подтверждение того, чего мы не слали
    if (diff(ack, this._seq) >= 0) return;

    function has(p) {
        var n = diff(p.seq, ack);
        if (n <= 0) return true;
        n -= 2;
        return !!mask && n >= 0 && n < mask.length * 8 && !!(mask[n >> 3] & 1 << (n & 7));
    }
    var advanced = this._sent.length > 0 && diff(this._sent[0].seq, ack) <= 0;
    this._sent = this._sent.filter(function (p) {
        if (!has(p)) return true;
        acked += p.buffer.length;
        if (p.tries === 1) self._measure(now - p.at);
        return false;
    });
    this._flight -= acked;

    // пропал — если дошли три пакета, посланные после него; edge — третий с конца
    var edge = -1;
    if (mask) for (var i = mask.length * 8 - 1; i >= 0 && edge < 0; i--) if (mask[i >> 3] & 1 << (i & 7) && ++after === 3) edge = i + 2;
    if (advanced || !this._sent.length) this._dups = 0;
    else if (pure && ack === this._lastAck) this._dups++;
    this._lastAck = ack;
    var first = this._sent[0];
    if (first && this._dups === 3) first.lost = true;
    var budget = 1 + 2 * Math.ceil(acked / PACKET);
    for (var j = 0; j < this._sent.length && budget; j++) {
        var p = this._sent[j];
        if (!p.lost && diff(p.seq, ack) >= edge) break;
        if (now - p.at <= Math.max(this._rtt, 20)) continue;
        this._cut(now);
        this._transmit(p);
        budget--;
    }
    if (acked) this._grow(acked, delay, now);
};

Stream.prototype._measure = function (ms) {
    if (!this._rtt) {
        this._rtt = ms;
        this._rttVar = ms / 2;
    } else {
        this._rttVar += (Math.abs(this._rtt - ms) - this._rttVar) / 4;
        this._rtt += (ms - this._rtt) / 8;
    }
    this._rto = Math.max(RTO_MIN, Math.min(RTO_MAX, this._rtt + 4 * this._rttVar));
};

Stream.prototype._grow = function (acked, delay, now) {
    if (this._base === null || (delay - this._base | 0) < 0 || now - this._baseAt > 120000) {
        this._base = delay;
        this._baseAt = now;
    }
    var queued = delay - this._base >>> 0;
    if (this._slowStart && queued < TARGET_US / 2) this._cwnd += acked;
    else {
        this._slowStart = false;
        this._cwnd += GAIN * Math.max(-1, (TARGET_US - queued) / TARGET_US) * acked / this._cwnd;
    }
    this._cwnd = Math.max(PACKET, Math.min(CWND_MAX, this._cwnd));
};

Stream.prototype._cut = function (now) {
    this._slowStart = false;
    if (now - this._cutAt < Math.max(this._rtt, 100)) return;
    this._cutAt = now;
    this._cwnd = Math.max(PACKET, this._cwnd / 2);
};

Stream.prototype._tick = function (now) {
    var first = this._sent[0], wait = first && first.type === SYN ? SYN_MS : this._rto;
    if (now - this._heard > DEAD_MS) return this.destroy();
    if (first && now - first.at >= wait) {
        if (first.type !== SYN) {
            if (first.tries > RESENDS_MAX) return this.destroy();
            this._rto = Math.min(RTO_MAX, this._rto * 2);
            this._cwnd = PACKET;
            this._slowStart = false;
            // остальное повторим по мере подтверждений
            for (var i = 1; i < this._sent.length; i++) this._sent[i].lost = true;
        }
        return this._transmit(first);
    }
    // после тайм-аута: пропавшие следом — по одному на каждый проход и подтверждение
    if (first && first.lost) return this._transmit(first);
    if (this.connected && now - this._spoke > KEEPALIVE_MS) this._sendAck((this._ack - 1) & 65535);
};

// ---------- конец ----------

Stream.prototype._finish = function () {
    if (this.destroyed) return;
    this._ending = true;
    this._flush();
};

Stream.prototype.destroy = function () {
    if (this.destroyed) return;
    this.destroyed = true;
    if (this.connected) {
        // одного FIN хватит: на всё, что пир пришлёт потом, ответим RESET
        var buffer = new Buffer(HEADER);
        header(buffer, FIN, 0, this._sendId, this._delay, 0, this._seq, this._ack);
        sendRaw(buffer, this.remotePort, this.remoteAddress);
    }
    this._out = [];
    this._outBytes = 0;
    this._sent = [];
    this._ahead = {};
    delete streams[this._key];
    count--;
    if (!count) {
        clearInterval(timer);
        timer = null;
    }
    var self = this, cb = this._writeCb;
    this._writeCb = null;
    process.nextTick(function () {
        if (cb) cb();
        self.emit('close');
    });
};

function tick() {
    var now = Date.now();
    Object.keys(streams).forEach(function (k) { if (streams[k]) streams[k]._tick(now); });
}

// ---------- сокет ----------

function onmessage(packet, from) {
    if (packet.length < HEADER || (packet[0] & 15) !== 1) return;
    var type = packet[0] >> 4, id = packet.readUInt16BE(2), extension = packet[1], at = HEADER, mask = null;
    if (type > SYN) return;
    while (extension) {
        if (at + 2 > packet.length || at + 2 + packet[at + 1] > packet.length) return;
        if (extension === 1) mask = packet.slice(at + 2, at + 2 + packet[at + 1]);
        extension = packet[at];
        at += 2 + packet[at + 1];
    }
    if (type === SYN) return onsyn(packet, from, id);

    var stream = streams[key(from.address, from.port, id)];
    // RESET приходит и с тем номером, с которым слали мы
    if (!stream && type === RESET) {
        [id - 1, id + 1].forEach(function (n) {
            var s = streams[key(from.address, from.port, n & 65535)];
            if (s && s._sendId === id) stream = s;
        });
    }
    if (stream) return stream._receive(type, packet, at, mask);
    if (type === RESET || type === STATE) return;
    var reset = new Buffer(HEADER);
    header(reset, RESET, 0, id, 0, 0, 0, packet.readUInt16BE(16));
    sendRaw(reset, from.port, from.address);
}

function onsyn(packet, from, id) {
    var recvId = (id + 1) & 65535, stream = streams[key(from.address, from.port, recvId)];
    if (stream) return stream._receive(SYN, packet, HEADER, null);
    if (count >= STREAMS_MAX || !onincoming) return;
    stream = new Stream(from.address, from.port, recvId, id, crypto.randomBytes(2).readUInt16BE(0));
    stream._ack = packet.readUInt16BE(16);
    stream.connected = true;
    stream._delay = (micros() - packet.readUInt32BE(4)) >>> 0;
    stream._theirWindow = packet.readUInt32BE(12);
    stream._sendAck();
    onincoming(stream);
}

function connect(port, host) {
    var id;
    do { id = crypto.randomBytes(2).readUInt16BE(0); } while (streams[key(host, port, id)]);
    var stream = new Stream(host, port, id, (id + 1) & 65535, 1);
    stream._packet(SYN, 0);
    return stream;
}

function open(port, incoming, onerror) {
    onincoming = incoming;
    if (socket) return;
    var s = socket = dgram.createSocket('udp4');
    s.on('message', onmessage);
    s.on('error', function (e) {
        if (socket !== s) return;
        onerror(e);
        if (!opened) close();
    });
    s.on('listening', function () { if (socket === s) opened = true; });
    s.bind(port);
}

function close() {
    if (!socket) return;
    var s = socket;
    Object.keys(streams).forEach(function (k) { if (streams[k]) streams[k].destroy(); });
    socket = null;
    opened = false;
    // дать уйти последним FIN
    setTimeout(function () { try { s.close(); } catch (e) {} }, 200);
}

module.exports = { open: open, close: close, connect: connect, active: function () { return opened; }, count: function () { return count; } };
