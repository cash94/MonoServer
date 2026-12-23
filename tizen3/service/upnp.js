// UPnP: попросить роутер пускать к нам пиров снаружи (TCP и UDP). Открыто,
// только пока открыт хоть один торрент.
var dgram = require('dgram');
var http = require('http');
var url = require('url');
var bufferFrom = require('buffer-from');

var SSDP_HOST = '239.255.255.250', SSDP_PORT = 1900;
var TARGETS = [
    'urn:schemas-upnp-org:device:InternetGatewayDevice:1',
    'urn:schemas-upnp-org:service:WANIPConnection:1',
    'urn:schemas-upnp-org:service:WANPPPConnection:1',
    'urn:schemas-upnp-org:device:InternetGatewayDevice:2'
];
var SEARCH_MS = 3000;
var LEASE = 7200;              // секунд; продлеваем вдвое чаще
var RETRY_MS = 15 * 60 * 1000; // роутер не ответил или отказал
var LINGER_MS = 10 * 60 * 1000;
var PORTS = 5;                 // порт занят другим устройством — попробовать соседние
var CONFLICT = 718, PERMANENT_ONLY = 725;
var NAME = 'MonoServer';

var log = function () {};
var onport = function () {};
var internal = 0;
var ssdpPort = SSDP_PORT, ssdpHost = SSDP_HOST;
var mapping = null;            // {service, port, until}
var busy = false, nextAt = 0, idleAt = 0, told = '';

function say(text) {
    if (text !== told) log('UPnP: ' + text);
    told = text;
}

function request(link, options, body, cb) {
    var done = false, o = url.parse(link);
    function end(e, status, data, local) {
        if (done) return;
        done = true;
        cb(e, status, data, local);
    }
    o.method = options.method || 'GET';
    o.headers = options.headers || {};
    o.agent = false;
    if (body) o.headers['Content-Length'] = Buffer.byteLength(body);
    var req = http.request(o, function (res) {
        var parts = [], size = 0, local = res.socket.localAddress;
        res.on('data', function (d) {
            size += d.length;
            if (size > 262144) { req.abort(); return end(new Error('ответ слишком большой')); }
            parts.push(d);
        });
        res.on('end', function () { end(null, res.statusCode, Buffer.concat(parts).toString(), String(local).replace('::ffff:', '')); });
    });
    req.on('error', end);
    req.setTimeout(5000, function () { req.abort(); end(new Error('роутер не ответил')); });
    req.end(body);
}

/** cb(адреса описаний устройств) */
function search(cb) {
    var found = [], s = dgram.createSocket('udp4'), finished = false;
    function finish() {
        if (finished) return;
        finished = true;
        clearTimeout(timer);
        try { s.close(); } catch (e) {}
        cb(found);
    }
    var timer = setTimeout(finish, SEARCH_MS);
    s.on('error', finish);
    s.on('message', function (data, from) {
        var m = /^location:\s*(\S+)/im.exec(data.toString());
        // описание — только у того, кто ответил: иначе ответом можно послать нас куда угодно
        if (!m || url.parse(m[1]).protocol !== 'http:' || url.parse(m[1]).hostname !== from.address) return;
        if (found.indexOf(m[1]) < 0) found.push(m[1]);
        if (found.length === 1) {
            clearTimeout(timer);
            timer = setTimeout(finish, 500);
        }
    });
    s.bind(0, function () {
        TARGETS.forEach(function (target) {
            var text = bufferFrom('M-SEARCH * HTTP/1.1\r\nHOST: ' + SSDP_HOST + ':1900\r\nMAN: "ssdp:discover"\r\nMX: 2\r\nST: ' + target + '\r\n\r\n');
            s.send(text, 0, text.length, ssdpPort, ssdpHost, function () {});
        });
    });
}

/** Служба подключения к интернету из описания: cb({type, url, local} или null) */
function describe(location, cb) {
    request(location, {}, null, function (e, status, xml, local) {
        if (e || status !== 200) return cb(null);
        var base = /<URLBase>\s*([^<\s]+)\s*<\/URLBase>/i.exec(xml), found = null;
        (xml.match(/<service>[\s\S]*?<\/service>/gi) || []).forEach(function (part) {
            var type = /<serviceType>\s*(urn:[^<\s]*:WAN(?:IP|PPP)Connection:\d)\s*</i.exec(part);
            var control = /<controlURL>\s*([^<\s]+)\s*</i.exec(part);
            if (found || !type || !control) return;
            var link = url.resolve(base ? base[1] : location, control[1].replace(/&amp;/g, '&'));
            if (url.parse(link).hostname === url.parse(location).hostname) found = { type: type[1], url: link, local: local };
        });
        cb(found);
    });
}

function soap(service, action, args, cb) {
    var body = '<?xml version="1.0"?>\r\n<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/"><s:Body>' +
        '<u:' + action + ' xmlns:u="' + service.type + '">' +
        args.map(function (a) { return '<' + a[0] + '>' + a[1] + '</' + a[0] + '>'; }).join('') +
        '</u:' + action + '></s:Body></s:Envelope>';
    request(service.url, { method: 'POST', headers: { 'Content-Type': 'text/xml; charset="utf-8"', SOAPAction: '"' + service.type + '#' + action + '"' } }, body, function (e, status, xml) {
        if (e) return cb(e);
        if (status === 200) return cb(null);
        var code = /<errorCode>\s*(\d+)/i.exec(xml || '');
        var err = new Error('отказ роутера, код ' + (code ? code[1] : 'HTTP ' + status));
        err.code = code ? Number(code[1]) : 0;
        cb(err);
    });
}

function add(service, protocol, port, lease, cb) {
    soap(service, 'AddPortMapping', [
        ['NewRemoteHost', ''], ['NewExternalPort', port], ['NewProtocol', protocol], ['NewInternalPort', internal],
        ['NewInternalClient', service.local], ['NewEnabled', 1], ['NewPortMappingDescription', NAME], ['NewLeaseDuration', lease]
    ], function (e) {
        if (e && e.code === PERMANENT_ONLY && lease) return add(service, protocol, port, 0, cb);
        cb(e);
    });
}

function remove(service, port, cb) {
    var left = 2;
    ['TCP', 'UDP'].forEach(function (protocol) {
        soap(service, 'DeletePortMapping', [['NewRemoteHost', ''], ['NewExternalPort', port], ['NewProtocol', protocol]], function () { if (!--left && cb) cb(); });
    });
}

function map(service, port, tries, cb) {
    add(service, 'TCP', port, LEASE, function (e) {
        if (e && e.code === CONFLICT && tries > 1) return map(service, port + 1, tries - 1, cb);
        if (e) return cb(e);
        add(service, 'UDP', port, LEASE, function (e2) {
            // без UDP обойдёмся: uTP просто не будет принимать входящих
            cb(null, port, e2);
        });
    });
}

function open() {
    busy = true;
    function done(e, service, port, udpError) {
        busy = false;
        nextAt = Date.now() + (e ? RETRY_MS : LEASE * 500);
        if (e) {
            mapping = null;
            say(e.message);
            onport(internal);
            return;
        }
        mapping = { service: service, port: port };
        say('порт ' + port + ' открыт на роутере' + (udpError ? ', но только TCP: ' + udpError.message : ''));
        onport(port);
    }
    function attempt(services, last) {
        var service = services.shift();
        if (!service) return done(last || new Error('роутер с UPnP не найден'));
        map(service, mapping ? mapping.port : internal, PORTS, function (e, port, udpError) {
            if (e) return attempt(services, e);
            done(null, service, port, udpError);
        });
    }
    // и при продлении — заново: роутер могли сменить, а нам выдать другой адрес
    search(function (locations) {
        var services = [], left = locations.length;
        if (!left) return attempt(services);
        locations.forEach(function (location) {
            describe(location, function (service) {
                if (service) services.push(service);
                if (!--left) attempt(services);
            });
        });
    });
}

function close(cb) {
    var m = mapping;
    mapping = null;
    nextAt = 0;
    if (!m) return cb && cb();
    say('порт ' + m.port + ' закрыт на роутере');
    onport(internal);
    remove(m.service, m.port, cb);
}

/** Звать время от времени: нужен ли порт сейчас */
function tick(needed, enabled) {
    var now = Date.now();
    if (busy) return;
    if (!enabled) return close();
    if (needed) {
        idleAt = 0;
        if (now >= nextAt) open();
    } else if (mapping) {
        if (!idleAt) idleAt = now;
        else if (now - idleAt > LINGER_MS) close();
    }
}

module.exports = {
    start: function (port, logger, changed) {
        internal = port;
        log = logger;
        onport = changed;
        // проверкам — свой «роутер» на этой же машине
        var fake = /^([\d.]+):(\d+)$/.exec(process.env.MONOSERVER_SSDP || '');
        if (fake) {
            ssdpHost = fake[1];
            ssdpPort = Number(fake[2]);
        }
    },
    tick: tick, close: close
};
