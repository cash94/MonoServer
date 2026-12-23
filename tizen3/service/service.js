// Точка входа веб-службы Tizen. Если сервер не загрузился, порт всё равно
// открывается и показывает причину.
var PORT = 8099;

module.exports.onStart = function () {
    try {
        require('./server.js').start(PORT);
    } catch (e) {
        var text = 'MonoServer: служба не загрузилась\nNode ' + process.version + '\n' + (e && e.stack || e);
        require('http').createServer(function (req, res) {
            res.writeHead(500, { 'Content-Type': 'text/plain; charset=utf-8', 'Access-Control-Allow-Origin': '*' });
            res.end(text);
        }).listen(PORT, '0.0.0.0');
    }
};

module.exports.onRequest = function () {};

module.exports.onExit = function () {
    try { require('./server.js').onExit(); } catch (e) {}
};
