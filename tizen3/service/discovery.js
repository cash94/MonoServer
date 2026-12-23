// Поиск пиров: DHT (одна на всю службу) и трекеры торрента
var DHT = require('bittorrent-dht/client');
var Tracker = require('bittorrent-tracker/client');
var bufferFrom = require('buffer-from');

var RELOOKUP_MS = 45000;   // пиров мало — спросить DHT ещё раз
var ANNOUNCE_MS = 15 * 60 * 1000;
var ENOUGH = 8;

var dht = null;
var active = {};           // хэш → поиск

function sharedDht() {
    if (dht) return dht;
    dht = new DHT();
    dht.on('peer', function (peer, infoHash) {
        var d = active[infoHash.toString('hex')];
        if (d) d.onpeer(peer.host + ':' + peer.port);
    });
    dht.on('error', function () {});
    dht.on('warning', function () {});
    dht.listen();
    return dht;
}

function start(infoHash, peerId, port, trackers, onpeer, connected) {
    var self = { onpeer: onpeer, length: undefined };
    var stopped = false, busy = false, announcedAt = 0, timer = null, tracker = null;

    active[infoHash] = self;

    function lookup() {
        if (stopped || busy) return;
        busy = true;
        announcedAt = Date.now();
        sharedDht().announce(infoHash, port, function () { busy = false; });
    }

    lookup();
    timer = setInterval(function () {
        if (connected() < ENOUGH || Date.now() - announcedAt > ANNOUNCE_MS) lookup();
    }, RELOOKUP_MS);

    tracker = new Tracker(bufferFrom(peerId), port, { infoHash: infoHash, announce: trackers });
    tracker.on('peer', function (addr) { if (!stopped) onpeer(addr); });
    tracker.on('warning', function () {});
    tracker.on('error', function () {});
    tracker.start();

    self.setLength = function (length) { tracker.torrentLength = length; };
    self.stop = function () {
        if (stopped) return;
        stopped = true;
        clearInterval(timer);
        if (active[infoHash] === self) delete active[infoHash];
        tracker.stop();
        // «stopped» должен уйти трекерам до закрытия сокетов
        setTimeout(function () { tracker.destroy(); }, 1500);
    };
    return self;
}

module.exports = { start: start, nodes: function () { return dht ? dht.toArray().length : 0; } };
