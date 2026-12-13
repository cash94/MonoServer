/*
 * Служба MonoServer для webOS (LG): запускает сервер — статическую программу
 * под ARM (MonoServer рядом, кладёт rust/tools/build-webos.py) — и следит за ней.
 * Вызывают её страница этого пакета и TorrStream (torrents.js: WebOSTorrServer):
 *
 *   luna://online.torrstream.monoserver.service/
 *     status {}                      — что с сервером;
 *     start  {by, autostart}         — запустить, ответ — когда он отозвался (или почему нет).
 *                                      by: 'app' | 'torrstream'; autostart — вместе с телевизором;
 *     stop   {ifBy, keepAutostart}   — остановить; ifBy — только если запускал он;
 *     hold   {by, subscribe: true}   — «приложение открыто»: подписка оборвалась (приложение
 *                                      закрыли) — сервер, который запустило это приложение,
 *                                      через RELEASE_MS останавливается;
 *     autostart {via}                — зовёт сам телевизор (ActivityManager), см. «АВТОЗАПУСК».
 *
 * Два способа запуска:
 *   root    — есть Homebrew Channel с root: через его exec, скриптом monoserver.sh. Сервер
 *             живёт сам по себе и может стартовать вместе с телевизором;
 *   service — без root: дочерним процессом. Пока он работает, служба не завершается;
 *             при включении телевизора её поднимает задача ActivityManager.
 * Работает ли сервер, решает ответ /version на его порту, а не pid: из «песочницы»
 * приложения чужих процессов не видно.
 * ES5: на старых webOS Node.js 0.10–0.12.
 */
var Service = require('webos-service');
var childProcess = require('child_process');
var fs = require('fs');
var http = require('http');
var os = require('os');
var path = require('path');

var ID = 'online.torrstream.monoserver.service';
var VERSION = require('./package.json').version;
var EXE = path.join(__dirname, 'MonoServer');
var SCRIPT = path.join(__dirname, 'monoserver.sh');
var CERTS = path.join(__dirname, 'cacert.pem');
var HB = 'luna://org.webosbrew.hbchannel.service/';
var ROOT_DATA = '/media/developer/monoserver';
var PORT = 8099, SPARE_PORT = 18099;
var IDLE_MS = 60000;        // без дела служба завершается
var RELEASE_MS = 30000;     // TorrStream переезжает http↔https: страница пропадает на секунды
var START_MS = 30000;

// ==================== ЖИЗНЬ СЛУЖБЫ ====================

var calls = 0, idleTimer = null;
var child = null;           // сервер без root — наш дочерний процесс
var holds = {};             // кто сейчас открыт: {метка подписки: by}

function busy() {
    if (calls > 0 || child || starting || releaseTimer) return true;
    for (var k in holds) if (holds.hasOwnProperty(k)) return true;
    return false;
}

function touch() {
    if (idleTimer) clearTimeout(idleTimer);
    idleTimer = setTimeout(function () { if (busy()) touch(); else process.exit(0); }, IDLE_MS);
}

// webos-service заводит activity на каждый вызов и без них завершает службу через
// несколько секунд — вместе с сервером. Свой учёт вместо ActivityManager, как у
// Homebrew Channel: служба живёт, пока есть вызовы, подписки или сервер
var activity = {
    create: function (spec, cb) { calls++; if (cb) cb({ returnValue: true }); },
    adopt: function (spec, cb) { calls++; if (cb) cb({ payload: { returnValue: true } }); },
    complete: function (spec, options, cb) {
        calls = Math.max(0, calls - 1);
        touch();
        if (typeof options === 'function') cb = options;
        if (typeof cb === 'function') cb({ returnValue: true });
    }
};

var service = new Service(ID, activity);

// ==================== СОСТОЯНИЕ ====================

var starting = false, releaseTimer = null;
var startedBy = '';         // кто запустил работающий сервер: 'app', 'torrstream' или ''
var lastError = '';
var rooted = null, rootedAt = 0;

function get(port, what, cb) {
    var done = false;
    var finish = function (text) { if (!done) { done = true; cb(text); } };
    var req = http.get({ host: '127.0.0.1', port: port, path: what, agent: false }, function (res) {
        var chunks = [];
        res.on('data', function (c) { chunks.push(c); });
        res.on('end', function () { finish(res.statusCode === 200 ? Buffer.concat(chunks).toString('utf8') : null); });
        res.on('error', function () { finish(null); });
    });
    req.setTimeout(2500, function () { req.abort(); finish(null); });
    req.on('error', function () { finish(null); });
}

/** Кто на порту: cb(null) — никто из TorrServer, cb({mono, version, echo}) */
function probe(port, cb) {
    get(port, '/version', function (text) {
        var d = null;
        try { d = JSON.parse(text); } catch (e) { }
        if (d && d.name === 'MonoServer') {
            cb({ mono: true, version: String(d.service || ''), starting: !!d.starting, error: d.error || '', echo: '' });
            return;
        }
        get(port, '/echo', function (echo) {
            echo = String(echo || '').replace(/\s+/g, ' ').replace(/^ | $/g, '');
            // Страница роутера или другой программы — не TorrServer
            if (!echo || echo.length > 120 || echo.indexOf('<') >= 0) { cb(null); return; }
            cb({ mono: /MonoServer/.test(echo), version: '', starting: false, error: '', echo: echo });
        });
    });
}

/** Где MonoServer: cb({port, info}) — он или чужой TorrServer на 8099; info null — никого */
function find(cb) {
    probe(PORT, function (main) {
        if (main && main.mono) { cb({ port: PORT, info: main }); return; }
        probe(SPARE_PORT, function (spare) {
            if (spare && spare.mono) cb({ port: SPARE_PORT, info: spare });
            else cb({ port: PORT, info: main });
        });
    });
}

/** Вызов Homebrew Channel; cb(payload) — без ответа за ms — returnValue: false */
function homebrew(method, params, ms, cb) {
    var done = false;
    var finish = function (p) { if (!done) { done = true; clearTimeout(timer); cb(p || { returnValue: false }); } };
    var timer = setTimeout(function () { finish({ returnValue: false, errorText: 'Homebrew Channel не отвечает' }); }, ms);
    try { service.call(HB + method, params, function (m) { finish(m && m.payload); }); }
    catch (e) { finish({ returnValue: false, errorText: e.message }); }
}

function checkRoot(cb) {
    if (rooted !== null && (rooted || Date.now() - rootedAt < 60000)) { cb(rooted); return; }
    homebrew('checkRoot', {}, 5000, function (p) {
        rooted = p.returnValue === true;
        rootedAt = Date.now();
        cb(rooted);
    });
}

/** monoserver.sh от root; cb(ошибка, вывод) */
function script(args, cb) {
    homebrew('exec', { command: 'sh "' + SCRIPT + '" ' + args }, 40000, function (p) {
        if (p.returnValue === false) cb(String(p.stderrString || p.errorText || 'ошибка').replace(/\s+/g, ' ').slice(0, 200), '');
        else cb(null, String(p.stdoutString || ''));
    });
}

// ==================== БЕЗ ROOT ====================

var dataDir = null;

/** Каталог данных, куда «песочница» даёт писать; первый — тот, что переживает обновление ipk */
function userData() {
    if (dataDir) return dataDir;
    var list = [ROOT_DATA, '/media/internal/monoserver', path.join(__dirname, 'data'), path.join(os.tmpdir(), 'monoserver')];
    for (var i = 0; i < list.length; i++) {
        try {
            try { fs.mkdirSync(list[i]); } catch (e) { if (e.code !== 'EEXIST') throw e; }
            var probeFile = path.join(list[i], '.write');
            fs.writeFileSync(probeFile, '1');
            fs.unlinkSync(probeFile);
            dataDir = list[i];
            return dataDir;
        } catch (e) { }
    }
    return null;
}

function savedPid(dir) {
    var pid = 0;
    try {
        pid = parseInt(fs.readFileSync(path.join(dir, 'pid'), 'utf8'), 10) || 0;
        if (pid && fs.readFileSync('/proc/' + pid + '/cmdline', 'utf8').indexOf('MonoServer') < 0) pid = 0;
    } catch (e) { pid = 0; }
    return pid;
}

function spawnServer(port) {
    var dir = userData();
    if (!dir) return 'телевизор не даёт записать данные ни в один каталог';
    // Права на запуск теряются, если ipk собирали на Windows
    try { fs.chmodSync(EXE, 493); } catch (e) { }   // 0755
    var env = {}, k;
    for (k in process.env) if (process.env.hasOwnProperty(k)) env[k] = process.env[k];
    env.MONOSERVER_LOCAL_SETUP_CODE = '1';
    // Корни TLS — свои: в старых webOS нет корней, которыми подписаны GitHub и TMDB
    if (fs.existsSync(CERTS)) env.SSL_CERT_FILE = CERTS;
    // Библиотеки, которые webOS подсовывает своим программам, статической не нужны
    delete env.LD_PRELOAD;
    var log, p;
    try {
        log = fs.openSync(path.join(dir, 'console.log'), 'w');
        p = childProcess.spawn(EXE, [String(port), dir], { cwd: dir, env: env, stdio: ['ignore', log, log] });
    } catch (e) {
        return 'не запускается: ' + (e.code || e.message);
    } finally {
        if (log !== undefined) try { fs.closeSync(log); } catch (e2) { }
    }
    child = p;
    var gone = function (why) {
        if (child !== p) return;
        child = null;
        startedBy = '';
        lastError = why;
        touch();
    };
    p.on('error', function (e) { gone('не запускается: ' + (e.code || e.message)); });
    p.on('exit', function (code, signal) {
        gone(p.stopping ? '' : 'сервер завершился: ' + (signal ? 'сигнал ' + signal : 'код ' + code) + tail(dir));
    });
    try { if (p.pid) fs.writeFileSync(path.join(dir, 'pid'), String(p.pid)); } catch (e) { }
    return '';
}

/** Последние строки вывода сервера — в причину «не запустился» */
function tail(dir) {
    try {
        var lines = fs.readFileSync(path.join(dir, 'console.log'), 'utf8').split('\n').filter(function (l) { return /\S/.test(l); });
        var text = lines.slice(-2).join(' | ').slice(-300);
        return text ? '. Журнал: ' + text : '';
    } catch (e) { return ''; }
}

// ==================== АВТОЗАПУСК ====================
//
// С root — скрипт в init.d Homebrew Channel (monoserver.sh autostart on).
// Без root — постоянные (persist) задачи ActivityManager: телевизор хранит их между
// включениями и сам поднимает службу вызовом autostart. Их две:
//   boot  — по сигналу «загрузка закончена», так же запускает себя Homebrew Channel;
//   timer — раз в TIMER_EVERY: если сигнал загрузки обычному пакету не дадут. Заодно
//           поднимает сервер, который завершила система; работающий не трогает.
// Включён ли автозапуск — файл autostart в каталоге данных: задачу могла пережить
// остановка сервера человеком.
var AM = 'luna://com.palm.activitymanager/';
var TIMER_EVERY = '5m';

function activityName(via) { return ID + '.autostart.' + via; }

function luna(uri, params, cb) {
    var done = false;
    var finish = function (p) { if (!done) { done = true; clearTimeout(timer); cb(p || { returnValue: false }); } };
    var timer = setTimeout(function () { finish({ returnValue: false, errorText: 'нет ответа' }); }, 5000);
    try { service.call(uri, params, function (m) { finish(m && m.payload); }); }
    catch (e) { finish({ returnValue: false, errorText: e.message }); }
}

function createActivity(via, cb) {
    var a = {
        name: activityName(via),
        description: 'MonoServer: запуск вместе с телевизором',
        type: { foreground: true, persist: true },
        callback: { method: 'luna://' + ID + '/autostart', params: { via: via } }
    };
    if (via === 'boot') {
        a.type.continuous = true;
        a.type.explicit = true;
        a.trigger = {
            method: 'luna://com.webos.bootManager/getBootStatus',
            params: { subscribe: true },
            where: { prop: ['signals', 'core-boot-done'], op: '=', val: true }
        };
    } else a.schedule = { interval: TIMER_EVERY };
    luna(AM + 'create', { activity: a, start: true, replace: true }, function (p) { cb(p.returnValue === true); });
}

function autostartFile() { var dir = userData(); return dir ? path.join(dir, 'autostart') : ''; }

function autostartOn() { var f = autostartFile(); return !!f && fs.existsSync(f); }

/** Включить или выключить автозапуск; cb() */
function setAutostart(on, cb) {
    checkRoot(function (root) {
        if (root) script('autostart ' + (on ? 'on' : 'off'), function () { if (autostartOn()) tasks(false); else cb(); });
        else tasks(on);
    });
    function tasks(on) {
        var f = autostartFile();
        if (!on) {
            try { fs.unlinkSync(f); } catch (e) { }
            luna(AM + 'cancel', { activityName: activityName('boot') }, function () {
                luna(AM + 'cancel', { activityName: activityName('timer') }, function () { cb(); });
            });
            return;
        }
        // Файл — раньше задач: boot срабатывает сразу, загрузка ведь уже закончена
        try { fs.writeFileSync(f, '1'); } catch (e) { cb(); return; }
        createActivity('boot', function (boot) {
            createActivity('timer', function (timer) {
                if (!boot && !timer) try { fs.unlinkSync(f); } catch (e) { }
                cb();
            });
        });
    }
}

// ==================== ЗАПУСК И ОСТАНОВКА ====================

function waitUp(port, until, cb) {
    probe(port, function (info) {
        if (info && info.mono && !info.starting) { cb(info); return; }
        if (Date.now() > until || (rooted === false && !child)) { cb(info && info.mono ? info : null); return; }
        setTimeout(function () { waitUp(port, until, cb); }, 700);
    });
}

function stopServer(cb) {
    checkRoot(function (root) {
        if (root) script('stop', next); else next();
        // Без root — свой дочерний или тот, что остался от прошлого запуска службы
        function next(err) {
            var p = child, pid = p ? p.pid : (dataDir || userData()) ? savedPid(userData()) : 0;
            if (p) p.stopping = true;
            if (pid) try { process.kill(pid, 'SIGTERM'); } catch (e) { }
            var until = Date.now() + 10000;
            (function wait() {
                find(function (f) {
                    if (!f.info || !f.info.mono) { startedBy = ''; cb(''); return; }
                    if (Date.now() > until) { cb(err || 'сервер не останавливается'); return; }
                    setTimeout(wait, 500);
                });
            })();
        }
    });
}

function launch(by, cb) {
    // 8099 занят не TorrServer — берём запасной порт
    portBusy(PORT, function (taken) {
        var port = taken ? SPARE_PORT : PORT;
        checkRoot(function (root) {
            lastError = '';
            startedBy = by;
            if (!root) {
                var problem = spawnServer(port);
                if (problem) { lastError = problem; startedBy = ''; cb(); return; }
                waitUp(port, Date.now() + START_MS, up);
                return;
            }
            script('start ' + port, function (err) {
                if (err) { lastError = err; startedBy = ''; cb(); return; }
                waitUp(port, Date.now() + START_MS, up);
            });
            function up(info) {
                if (info) { if (info.error) lastError = info.error; cb(); return; }
                if (!lastError) lastError = 'сервер не ответил за ' + START_MS / 1000 + ' с' + (root ? '' : tail(userData()));
                if (!root) { cb(); return; }
                script('state; tail -n 2 ' + ROOT_DATA + '/console.log', function (e, out) {
                    var code = /CODE:(\d+)/.exec(out || '');
                    var log = String(out || '').split('\n').filter(function (l) { return l && !/^(RUNNING|AUTOSTART|PORT:|CODE:)/.test(l); }).join(' | ').slice(-300);
                    lastError = (code ? 'сервер завершился, код ' + code[1] : lastError) + (log ? '. Журнал: ' + log : '');
                    cb();
                });
            }
        });
    });
}

function portBusy(port, cb) {
    var net = require('net'), done = false;
    var s = net.connect({ host: '127.0.0.1', port: port });
    var finish = function (v) { if (!done) { done = true; try { s.destroy(); } catch (e) { } cb(v); } };
    s.setTimeout(2000, function () { finish(true); });
    s.on('connect', function () { finish(true); });
    s.on('error', function () { finish(false); });
}

function state(cb) {
    find(function (f) {
        checkRoot(function (root) {
            var finish = function (autostart) {
                var info = f.info;
                cb({
                    returnValue: true,
                    version: VERSION,                              // что в пакете
                    running: !!(info && info.mono),
                    runningVersion: info && info.mono ? info.version : '',
                    starting: starting || !!(info && info.mono && info.starting),
                    foreign: info && !info.mono ? info.echo : '',  // чужой TorrServer на 8099
                    port: f.port,
                    root: root,
                    autostart: autostart,
                    startedBy: startedBy,
                    error: info && info.mono ? info.error : lastError
                });
            };
            if (!root) { finish(autostartOn()); return; }
            script('state', function (err, out) { finish(/^AUTOSTART$/m.test(out || '')); });
        });
    });
}

function respondState(message) {
    state(function (s) { message.respond(s); });
}

// ==================== МЕТОДЫ ====================

service.register('status', function (message) { touch(); respondState(message); });

var waiting = [];           // start пришёл, пока сервер уже запускается (страница и TorrStream сразу)

service.register('start', function (message) {
    var o = message.payload || {};
    start(message, o.by === 'torrstream' ? 'torrstream' : 'app', o.autostart);
});

// Зовёт ActivityManager: телевизор включили или прошло TIMER_EVERY
service.register('autostart', function (message) {
    touch();
    var via = (message.payload || {}).via === 'boot' ? 'boot' : 'timer';
    if (!autostartOn()) {
        luna(AM + 'cancel', { activityName: activityName(via) }, function () { message.respond({ returnValue: true }); });
        return;
    }
    // Старый ActivityManager не считает задачу выполненной и звал бы службу снова и
    // снова: boot ставим на паузу (в базе она остаётся), timer заводим заново
    var next = function () { start(message, 'app'); };
    if (via === 'boot') luna(AM + 'pause', { activityName: activityName(via) }, next);
    else createActivity(via, next);
});

function start(message, by, wantAutostart) {
    touch();
    if (starting) { waiting.push(message); return; }
    starting = true;
    var finish = function () {
        starting = false;
        touch();
        var list = [message].concat(waiting);
        waiting = [];
        for (var i = 0; i < list.length; i++) respondState(list[i]);
    };
    var autostart = function () {
        // Чужой выбор не трогаем: нет поля — автозапуск остаётся, какой был
        if (typeof wantAutostart !== 'boolean') { finish(); return; }
        // «Выключать при выходе из TorrStream» включили при работающем сервере —
        // дальше им распоряжается TorrStream, кто бы его ни запустил
        if (by === 'torrstream' && !wantAutostart && !lastError) startedBy = by;
        setAutostart(wantAutostart, finish);
    };
    find(function (f) {
        // Чужой TorrServer на 8099 — не мешаем, решает человек
        if (f.info && !f.info.mono) { finish(); return; }
        if (f.info && (!f.info.version || f.info.version === VERSION)) {
            // Открыли само приложение — сервер теперь не только для TorrStream
            if (by === 'app') startedBy = 'app';
            autostart();
            return;
        }
        if (f.info) {
            // ipk обновили, а работает прежняя программа
            var was = startedBy || by;
            stopServer(function (err) { if (err) { lastError = err; finish(); } else launch(was, autostart); });
            return;
        }
        launch(by, autostart);
    });
}

service.register('stop', function (message) {
    touch();
    var o = message.payload || {};
    if (o.ifBy && o.ifBy !== startedBy) { respondState(message); return; }
    if (releaseTimer) { clearTimeout(releaseTimer); releaseTimer = null; }
    stopServer(function (err) {
        lastError = err;
        if (o.keepAutostart) respondState(message);
        else setAutostart(false, function () { respondState(message); });
    });
});

service.register('hold', function (message) {
    touch();
    if (releaseTimer) { clearTimeout(releaseTimer); releaseTimer = null; }
    if (message.isSubscription) holds[message.uniqueToken] = String((message.payload || {}).by || 'torrstream');
    message.respond({ returnValue: true, subscribed: !!message.isSubscription });
}, function (message) {
    var by = holds[message.uniqueToken];
    delete holds[message.uniqueToken];
    touch();
    if (!by) return;
    for (var k in holds) if (holds.hasOwnProperty(k) && holds[k] === by) return;
    if (releaseTimer) clearTimeout(releaseTimer);
    releaseTimer = setTimeout(function () {
        releaseTimer = null;
        if (startedBy === by) stopServer(function (err) { lastError = err; touch(); }); else touch();
    }, RELEASE_MS);
});

touch();
