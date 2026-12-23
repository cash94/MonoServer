// Шифрование соединений с пирами (MSE/PE). Рукопожатие Диффи — Хеллмана, затем
// RC4. Исходящие шифруем, только если открытое соединение пир оборвал; во
// входящих шифр узнаём по первым байтам.
var crypto = require('crypto');
var bufferFrom = require('buffer-from');

var PRIME = bufferFrom('ffffffffffffffffc90fdaa22168c234c4c6628b80dc1cd129024e088a67cc74' +
    '020bbea63b139b22514a08798e3404ddef9519b3cd3a431b302b0a6df25f14374fe1356d6d51c245e485b576625e7ec6f44c42e9a63a36210000000000090563', 'hex');
var GENERATOR = bufferFrom([2]);
var KEY = 96;
var PAD_MAX = 512;
var PLAIN = 1, RC4 = 2;
var PROTOCOL = bufferFrom('\u0013BitTorrent protocol', 'binary');

function zeros(n) {
    var b = new Buffer(n);
    b.fill(0);
    return b;
}

function sha1() {
    var h = crypto.createHash('sha1');
    for (var i = 0; i < arguments.length; i++) h.update(typeof arguments[i] === 'string' ? bufferFrom(arguments[i]) : arguments[i]);
    return h.digest();
}

function xor(a, b) {
    var out = new Buffer(a.length);
    for (var i = 0; i < a.length; i++) out[i] = a[i] ^ b[i];
    return out;
}

function padLeft(b) { return b.length < KEY ? Buffer.concat([zeros(KEY - b.length), b]) : b; }

function randomPad() { return crypto.randomBytes(crypto.randomBytes(2).readUInt16BE(0) % (PAD_MAX + 1)); }

// ---------- RC4 ----------

/** На случай, если в OpenSSL телевизора RC4 выключен */
function JsRc4(key) {
    var s = this.s = new Uint8Array(256), i, j = 0, t;
    for (i = 0; i < 256; i++) s[i] = i;
    for (i = 0; i < 256; i++) {
        j = (j + s[i] + key[i % key.length]) & 255;
        t = s[i]; s[i] = s[j]; s[j] = t;
    }
    this.i = this.j = 0;
}

JsRc4.prototype.update = function (data) {
    var s = this.s, i = this.i, j = this.j, out = new Buffer(data.length), a, b;
    for (var n = 0; n < data.length; n++) {
        i = (i + 1) & 255;
        a = s[i];
        j = (j + a) & 255;
        b = s[j];
        s[i] = b;
        s[j] = a;
        out[n] = data[n] ^ s[(a + b) & 255];
    }
    this.i = i;
    this.j = j;
    return out;
};

function rc4(key) {
    var c;
    try { c = crypto.createCipheriv('rc4', key, ''); } catch (e) { c = new JsRc4(key); }
    c.update(zeros(1024));      // начало потока RC4 слабое, его пропускают обе стороны
    return c;
}

// ---------- рукопожатие ----------

function keyPair() {
    var dh = crypto.createDiffieHellman(PRIME, GENERATOR);
    dh.setPrivateKey(crypto.randomBytes(20));   // 160 бит достаточно, а считать впятеро быстрее
    dh.generateKeys();
    return dh;
}

/** Чтение соединения по частям: need(n, fn) ждёт n байт, find(узор, предел, fn) — узор */
function reader(connection, fail) {
    var data = new Buffer(0), step = null, busy = false;

    function run() {
        if (busy) return;
        busy = true;
        while (step && step()) {}
        busy = false;
    }
    function ondata(d) {
        data = data.length ? Buffer.concat([data, d]) : d;
        run();
    }
    connection.on('data', ondata);

    return {
        peek: function () { return data; },
        /** test(данные) → true, когда уже ясно */
        wait: function (test, fn) {
            step = function () {
                if (!test(data)) return false;
                step = null;
                fn();
                return true;
            };
            run();
        },
        need: function (n, fn) {
            step = function () {
                if (data.length < n) return false;
                var part = data.slice(0, n);
                data = data.slice(n);
                step = null;
                fn(part);
                return true;
            };
            run();
        },
        find: function (pattern, limit, fn) {
            step = function () {
                var at = data.indexOf(pattern);
                if (at < 0 || at > limit) {
                    if (at >= 0 || data.length >= limit + pattern.length) { step = null; fail(); }
                    return false;
                }
                data = data.slice(at + pattern.length);
                step = null;
                fn();
                return true;
            };
            run();
        },
        /** Отдать остаток и больше не читать */
        end: function () {
            connection.removeListener('data', ondata);
            step = null;
            return data;
        }
    };
}

/** done({encrypt, decrypt}, null, остаток); при неудаче соединение закрывается */
function outgoing(connection, infoHash, done) {
    var skey = bufferFrom(infoHash, 'hex'), dh = keyPair();
    var r = reader(connection, function () { connection.destroy(); });
    connection.write(Buffer.concat([padLeft(dh.getPublicKey()), randomPad()]));
    r.need(KEY, function (theirs) {
        var secret;
        try { secret = padLeft(dh.computeSecret(theirs)); } catch (e) { return connection.destroy(); }
        var out = rc4(sha1('keyA', secret, skey)), input = rc4(sha1('keyB', secret, skey));
        // VC — восемь нулей, согласны только на RC4, без набивки и без начала данных
        var hello = zeros(16);
        hello[11] = RC4;
        connection.write(Buffer.concat([sha1('req1', secret), xor(sha1('req2', skey), sha1('req3', secret)), out.update(hello)]));
        r.find(input.update(zeros(8)), PAD_MAX, function () {
            r.need(6, function (d) {
                d = input.update(d);
                if (d.readUInt32BE(0) !== RC4 || d.readUInt16BE(4) > PAD_MAX) return connection.destroy();
                r.need(d.readUInt16BE(4), function (pad) {
                    if (pad.length) input.update(pad);
                    done({ encrypt: out, decrypt: input }, null, r.end());
                });
            });
        });
    });
}

/** Входящее: hashes() — свои торренты. done(ключи или null, расшифрованное начало, остаток) */
function incoming(connection, hashes, done) {
    var r = reader(connection, function () { connection.destroy(); });

    function differs(data) {
        for (var i = 0; i < data.length && i < PROTOCOL.length; i++) if (data[i] !== PROTOCOL[i]) return true;
        return false;
    }

    r.wait(function (data) { return data.length >= PROTOCOL.length || differs(data); }, function () {
        if (!differs(r.peek())) return done(null, null, r.end());
        r.need(KEY, answer);
    });

    function answer(theirs) {
        var dh = keyPair(), secret;
        try { secret = padLeft(dh.computeSecret(theirs)); } catch (e) { return connection.destroy(); }
        connection.write(Buffer.concat([padLeft(dh.getPublicKey()), randomPad()]));
        r.find(sha1('req1', secret), PAD_MAX, function () {
            r.need(20, function (d) {
                var req2 = xor(d, sha1('req3', secret));
                var hash = hashes().filter(function (h) { return sha1('req2', bufferFrom(h, 'hex')).equals(req2); })[0];
                if (!hash) return connection.destroy();
                var skey = bufferFrom(hash, 'hex');
                negotiate(rc4(sha1('keyB', secret, skey)), rc4(sha1('keyA', secret, skey)));
            });
        });
    }

    function negotiate(out, input) {
        r.need(14, function (d) {
            d = input.update(d);
            var provide = d.readUInt32BE(8), pad = d.readUInt16BE(12);
            var select = provide & RC4 ? RC4 : provide & PLAIN;
            if (d.readUInt32BE(0) || d.readUInt32BE(4) || !select || pad > PAD_MAX) return connection.destroy();
            r.need(pad + 2, function (d2) {
                var length = input.update(d2).readUInt16BE(pad);
                r.need(length, function (first) {
                    var hello = zeros(14);
                    hello.writeUInt32BE(select, 8);
                    connection.write(out.update(hello));
                    first = length ? input.update(first) : null;
                    done(select === RC4 ? { encrypt: out, decrypt: input } : null, first, r.end());
                });
            });
        });
    }
}

module.exports = { outgoing: outgoing, incoming: incoming, JsRc4: JsRc4 };
