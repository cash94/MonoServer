// Соединения с пирами: Fast Extension, шифр, uTP, PEX, пробивка NAT, закрытые торренты, UPnP.
// node peers.js КАТАЛОГ_СЛУЖБЫ ПОРТ
var childProcess = require('child_process'), path = require('path'), http = require('http'), dgram = require('dgram'), crypto = require('crypto'), PassThrough = require('stream').PassThrough, Duplex = require('stream').Duplex;
var service = path.resolve(process.argv[2]), port = +process.argv[3], fails = 0, left = 0;
var peers = [];
function check(name, ok, extra) { if (!ok) fails++; console.log((ok ? 'ok   ' : 'FAIL ') + name + (extra !== undefined ? ' — ' + extra : '')); }
function peer(options, onreport) {
    options.service = service;
    options.port = options.port || ++port;
    var c = childProcess.fork(path.join(__dirname, 'peer.js'), [JSON.stringify(options)]);
    c.port = options.port;
    c.addr = '127.0.0.1:' + c.port;
    c.on('message', function (m) { if (m.hash) { if (c.onhash) c.onhash(m.hash); } else if (onreport) onreport(m); });
    c.on('exit', function (code) { if (code) check('процесс пира', false, JSON.stringify(options)); });
    peers.push(c);
    return c;
}
function scenario(name, ms, run) {
    var over = false;
    left++;
    function end() {
        if (over) return;
        over = true;
        if (!--left) finish();
    }
    setTimeout(function () { if (!over) { check(name, false, 'время вышло'); end(); } }, ms);
    run(end, function () { return over; });
}
function finish() {
    console.log('ошибок ' + fails);
    peers.forEach(function (c) { c.removeAllListeners('exit'); c.kill(); });
    process.exit(fails ? 1 : 0);
}

/** сид и качающий: want(первое соединение) */
function pair(name, seed, leech, want) {
    scenario(name, 40000, function (end) {
        seed.role = 'seed';
        seed.name = leech.name = name;
        var s = peer(seed);
        s.onhash = function () {
            leech.role = 'leech';
            leech.connect = [s.addr];
            peer(leech, function (r) {
                var w = r.seen[0] || {};
                check(name, r.done && !r.bad && want(w, r), Math.round((leech.pieces || 60) / 4 / (r.ms / 1000)) + ' МБ/с, ЦП ' + Math.round(r.cpu * 100) / 100 + ' с на ' + (leech.pieces || 60) / 4 + ' МБ, ' + JSON.stringify(w));
                end();
            });
        };
    });
}
pair('обычное TCP', { pieces: 160 }, { pieces: 160 }, function (w) { return !w.utp && !w.encrypted && w.fast && !w.incoming; });
pair('пир без Fast Extension', { noFast: true }, { noFast: true }, function (w) { return !w.fast; });
pair('magnet', {}, { magnet: true }, function (w) { return !w.encrypted; });
pair('пир только с шифром', { cryptOnly: true, noUtp: true }, { magnet: true }, function (w) { return w.encrypted && !w.utp; });
pair('пир только по uTP', { noTcp: true, pieces: 160 }, { pieces: 160 }, function (w) { return w.utp && !w.encrypted; });
pair('uTP и шифр', { noTcp: true, cryptOnly: true }, { magnet: true }, function (w) { return w.utp && w.encrypted; });
pair('uTP с потерями 3 %', { noTcp: true, loss: 0.03, pieces: 40 }, { loss: 0.03, pieces: 40 }, function (w) { return w.utp; });

// Качающий и сид за NAT, оба знают только посредника, у него самого ничего нет
scenario('пробивка NAT', 45000, function (end) {
    var relay = peer({ role: 'relay', name: 'nat' });
    relay.onhash = function () {
        peer({ role: 'seed', name: 'nat', nat: true, deaf: true, connect: [relay.addr] });
        peer({ role: 'leech', name: 'nat', nat: true, magnet: true, connect: [relay.addr] }, function (r) {
            check('пробивка NAT', r.done && !r.bad && r.seen.some(function (w) { return w.utp && w.punched && w.addr !== relay.addr; }), r.ms + ' мс, ' + JSON.stringify(r.seen.slice(1)));
            end();
        });
    };
});

// Два пира позвонили друг другу разом — через 5 с остаётся одно соединение
scenario('встречные соединения', 20000, function (end) {
    var reports = [], a = peer({ role: 'relay', name: 'twin' }, got), b = peer({ role: 'relay', name: 'twin' }, got), ready = 0;
    function got(r) {
        reports.push(r);
        if (reports.length < 2) return;
        check('встречные соединения', reports.every(function (r) { return r.seen.length === 2 && r.wires.length === 1; }), reports.map(function (r) { return r.seen.length + '→' + r.wires.length; }).join(', '));
        end();
    }
    a.onhash = b.onhash = function () {
        if (++ready < 2) return;
        a.send({ connect: b.addr });
        b.send({ connect: a.addr });
        setTimeout(function () { a.send({ report: true }); b.send({ report: true }); }, 9000);
    };
});

// Закрытый торрент: магнит узнаёт об этом из метаданных; DHT, PEX и чужие трекеры выключаются
scenario('закрытый торрент', 40000, function (end) {
    var asked = {};
    var tracker = http.createServer(function (req, res) {
        var m = /^\/(\w+)\/announce.*?port=(\d+)/.exec(req.url), event = /event=(\w+)/.exec(req.url);
        if (m) (asked[m[1] + m[2]] = asked[m[1] + m[2]] || []).push(event ? event[1] : '');
        res.end('d8:intervali1800e5:peers0:e');
    }).listen(++port, '127.0.0.1');
    var url = 'http://127.0.0.1:' + port + '/';
    var trackers = { trackers: [url + 'own/announce'], retrackers: [url + 'public/announce'] };
    var s = peer({ role: 'seed', name: 'private', private: true, trackers: trackers.trackers, retrackers: trackers.retrackers }, seedReport);
    var l, leech;
    function seedReport(r) {
        check('закрытый: известен заранее', r.private && r.dht === 0 && !asked['public' + s.port] && asked['own' + s.port][0] === 'started', JSON.stringify(asked));
        check('закрытый: PEX и пробивка сняты', leech.wires.length === 1 && !leech.wires[0].pex && !leech.wires[0].punch && !r.wires[0].pex && !r.wires[0].punch);
        tracker.close();
        end();
    }
    s.onhash = function () {
        var first = true;
        l = peer({ role: 'leech', name: 'private', private: true, magnet: true, connect: ['127.0.0.1:9', s.addr], trackers: trackers.trackers, retrackers: trackers.retrackers }, function (r) {
            if (first) {
                first = false;
                // найденные через DHT отброшены — вернуть сида, как это сделал бы трекер
                setTimeout(function () { l.send({ report: true }); }, 9000);
                return;
            }
            leech = r;
            var list = asked['public' + l.port] || [];
            check('закрытый: магнит', r.private && r.dht === 1 && list[list.length - 1] === 'stopped' && asked['own' + l.port].slice(-1)[0] === 'started', 'DHT ' + r.dht + ', чужой трекер: ' + list.join() + ', свой: ' + asked['own' + l.port].join());
            s.send({ report: true });
        });
        // сид подключается сам: такого пира закрытие торрента не касается
        l.onhash = function () {
            s.send({ connect: l.addr });
            setTimeout(function () { l.send({ report: true }); }, 1000);
        };
    };
});

// ---------- UPnP: поддельный роутер ----------

scenario('UPnP', 30000, function (end) {
    var calls = [], busyPorts = { 42069: true }, permanent = true, log = [], ports = [];
    var web = http.createServer(function (req, res) {
        if (req.method === 'GET') return res.end('<root><device><serviceList><service><serviceType>urn:schemas-upnp-org:service:WANCommonInterfaceConfig:1</serviceType><controlURL>/no</controlURL></service><service><serviceType>urn:schemas-upnp-org:service:WANIPConnection:1</serviceType><controlURL>/ctl/IPConn</controlURL></service></serviceList></device></root>');
        var body = '';
        req.on('data', function (d) { body += d; });
        req.on('end', function () {
            function arg(name) { return (new RegExp('<' + name + '>([^<]*)<').exec(body) || [])[1]; }
            var call = { action: /#(\w+)"/.exec(req.headers.soapaction)[1], port: +arg('NewExternalPort'), protocol: arg('NewProtocol'), client: arg('NewInternalClient'), inner: +arg('NewInternalPort'), lease: +arg('NewLeaseDuration') };
            var code = call.action === 'AddPortMapping' ? busyPorts[call.port] ? 718 : permanent && call.lease ? 725 : 0 : 0;
            call.code = code;
            calls.push(call);
            res.statusCode = code ? 500 : 200;
            res.end(code ? '<s:Fault><detail><UPnPError><errorCode>' + code + '</errorCode></UPnPError></detail></s:Fault>' : '<ok/>');
        });
    }).listen(++port, '127.0.0.1');
    var ssdp = dgram.createSocket('udp4'), location = 'http://127.0.0.1:' + port + '/desc.xml';
    ssdp.on('message', function (data, from) {
        [('HTTP/1.1 200 OK\r\nLOCATION: http://10.1.2.3/evil.xml\r\n\r\n'), ('HTTP/1.1 200 OK\r\nST: x\r\nLocation: ' + location + '\r\n\r\n')].forEach(function (text) {
            var b = new Buffer(text);
            ssdp.send(b, 0, b.length, from.port, from.address);
        });
    });
    ssdp.bind(++port, '127.0.0.1', function () {
        process.env.MONOSERVER_SSDP = '127.0.0.1:' + port;
        var upnp = require(service + '/upnp.js');
        upnp.start(42069, function (s) { log.push(s); }, function (p) { ports.push(p); });
        upnp.tick(false, true);
        upnp.tick(true, true);
        setTimeout(function () {
            var good = calls.filter(function (c) { return c.action === 'AddPortMapping' && !c.code; });
            check('UPnP: занятый порт и вечная аренда', good.length === 2 && good[0].protocol === 'TCP' && good[1].protocol === 'UDP' && good[0].port === 42070 && good[0].inner === 42069 && good[0].client === '127.0.0.1' && ports.join() === '42070', log.join('; '));
            upnp.close(function () {
                check('UPnP: порт закрыт', calls.slice(-2).every(function (c) { return c.action === 'DeletePortMapping' && c.port === 42070; }) && ports.join() === '42070,42069');
                web.close();
                ssdp.close();
                end();
            });
        }, 4000);
    });
});

// ---------- протокол и шифр по частям ----------

scenario('протокол', 20000, function (end) {
    var Wire = require(service + '/wire.js'), mse = require(service + '/mse.js');
    var key = crypto.randomBytes(20), text = crypto.randomBytes(5000);
    try { check('RC4 на JS как в OpenSSL', crypto.createCipheriv('rc4', key, '').update(text).equals(new mse.JsRc4(key).update(text))); } catch (e) { console.log('RC4 в этом Node выключен'); }

    var a = new Wire(), b = new Wire(), events = [];
    a.pipe(b).pipe(a);
    a.handshake(new Buffer(20), new Buffer(20));
    b.handshake(new Buffer(20), new Buffer(20));
    b.on('request', function (i, o, l, cb) { if (i === 7) cb(new Error('нет')); else if (i === 8) cb(null, new Buffer(l)); });
    setTimeout(function () {
        b.unchoke();
        setTimeout(function () {
            a.request(7, 0, 16384, function (e) { events.push(e && e.rejected ? 'отказ' : 'не то'); });
            a.request(8, 0, 16384, function (e, d) { events.push(d && d.length === 16384 ? 'блок' : 'не то'); });
            a.request(9, 0, 16384, function (e) { events.push(e && !e.rejected ? 'choke' : 'не то'); });
            setTimeout(function () { b.choke(); }, 50);
            setTimeout(function () {
                check('отказ, блок и choke', a.fast && events.join() === 'отказ,блок,choke', events.join());
                fragments();
            }, 200);
        }, 50);
    }, 50);

    /** канал, режущий всё на куски по n байт; start — подключить «сеть» */
    function channel(n) {
        function side() {
            var s = new Duplex();
            s._read = function () {};
            s._write = function (d, e, cb) { for (var i = 0; i < d.length; i += n) s.other.push(d.slice(i, i + n)); cb(); };
            s.destroy = function () { s.dead = true; };
            return s;
        }
        var x = side(), y = side();
        x.other = y;
        y.other = x;
        return [x, y];
    }
    function fragments() {
        var hash = crypto.randomBytes(20).toString('hex'), other = crypto.randomBytes(20).toString('hex'), rounds = [1, 7, 97, 5000, 1, 1300], n = 0, wrong = 0;
        rounds.forEach(function (size) {
            var c = channel(size), out, inp;
            mse.outgoing(c[0], hash, function (keys, plain, rest) { out = [keys, rest]; both(); });
            mse.incoming(c[1], function () { return [other, hash]; }, function (keys, plain, rest) { inp = [keys, rest]; both(); });
            function both() {
                if (!out || !inp) return;
                var t = crypto.randomBytes(100);
                if (!inp[0].decrypt.update(out[0].encrypt.update(t)).equals(t) || !out[0].decrypt.update(inp[0].encrypt.update(t)).equals(t) || out[1].length || inp[1].length) wrong++;
                n++;
            }
        });
        var p = channel(3), plain = null, stranger = channel(50);
        mse.incoming(p[1], function () { return [hash]; }, function (keys, first, rest) { if (!keys && !first) plain = rest.toString('binary'); });
        p[0].write(new Buffer('\u0013BitTorrent protocol12345678', 'binary'));
        mse.outgoing(stranger[0], hash, function () { wrong++; });
        mse.incoming(stranger[1], function () { return [other]; }, function () { wrong++; });
        setTimeout(function () {
            check('рукопожатие шифра по частям', n === rounds.length && !wrong, n + ' из ' + rounds.length + ', ошибок ' + wrong);
            check('открытое рукопожатие узнано', plain !== null && plain.indexOf('\u0013BitTorrent protocol') === 0, JSON.stringify(plain));
            check('чужой торрент отвергнут', stranger[1].dead === true);
            end();
        }, 1000);
    }
});
