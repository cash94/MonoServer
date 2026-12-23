// Порядок файлов как у TorrServer (rust/src/file_order.rs): по пути, числа как
// числа («Серия 2» раньше «Серия 10»), сравнение по байтам UTF-8
function isDigit(b) { return b >= 48 && b <= 57; }

function numberAt(s, i) {
    var from = i, n = 0;
    while (i < s.length && isDigit(s[i])) n = n * 10 + s[i++] - 48;
    return i > from && n < 9e15 ? n : -1;
}

function compareBytes(a, b, p) {
    for (var i = p; i < a.length && i < b.length; i++) if (a[i] !== b[i]) return a[i] - b[i];
    return a.length - b.length;
}

function compare(first, second) {
    var a = new Buffer(first, 'utf8'), b = new Buffer(second, 'utf8'), p = 0;
    while (p < a.length && p < b.length && a[p] === b[p]) p++;
    while (p > 0 && isDigit(a[p - 1])) p--;
    var x = numberAt(a, p), y = numberAt(b, p);
    if (x >= 0 && y >= 0) return x - y || compareBytes(a, b, p);
    if (x >= 0) return -1;
    if (y >= 0) return 1;
    return compareBytes(a, b, p);
}

module.exports = compare;
