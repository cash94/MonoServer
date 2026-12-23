// Сервер отдельным процессом: node serve.js КАТАЛОГ_СЛУЖБЫ ПОРТ [ПОРТ_СИДА]
var path = require('path'), service = path.resolve(process.argv[2]), port = +process.argv[3], seed = process.argv[4];
// FREE_FILE — файл с числом: сколько МБ свободно «у телевизора»
var fs = require('fs'), read = fs.readFileSync;
if (process.env.FREE_FILE) fs.readFileSync = function (file) {
    return file === '/proc/meminfo' ? 'MemTotal: 1326080 kB\nMemAvailable: ' + read(process.env.FREE_FILE, 'utf8') * 1024 + ' kB\n' : read.apply(fs, arguments);
};
var torrents = require(service + '/torrents.js');
require(service + '/server.js').start(port);
if (seed) setInterval(function () {
    torrents.list().forEach(function (e) { if (e.engine) e.engine.swarm.add('127.0.0.1:' + seed); });
}, 300);
