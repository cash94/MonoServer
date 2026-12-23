# То, на чём держится веб-интерфейс: web.sh NODE КАТАЛОГ_СЛУЖБЫ ПОРТ (сид — ПОРТ+1)
N=$1; S=$2; P=$3; B=127.0.0.1:$P; D=$(mktemp -d); export MONOSERVER_DATA=$D
cd "$(dirname "$0")"
$N local.js $S 1 40 $P seed > /dev/null 2>&1 & seed=$!
h=$(cat hash.txt)
$N serve.js $S $P $((P+1)) & v=$!; sleep 2
ok() { if [ "$2" = "$3" ]; then echo "ok   $1"; else echo "FAIL $1: «$2», ждали «$3»"; fi; }
# js ВЫРАЖЕНИЕ — над ответом d из стандартного ввода
js() { $N -pe "var d=JSON.parse(require('fs').readFileSync('/dev/stdin','utf8'));$1"; }
ok "страница" "$(curl -s $B/ | cmp - $S/page.html && echo same)" same
curl -s $B/torrents -d "{\"action\":\"add\",\"link\":\"$h\",\"title\":\"Имя\",\"save_to_db\":true}" > /dev/null
curl -s -m 9 --interface 127.0.0.2 -o /dev/null "$B/stream/x?link=$h&index=1&play" --limit-rate 1M &
curl -s -m 9 -r 8000000- -o /dev/null "$B/stream/x?link=$h&index=1&play" --limit-rate 1M & sleep 5
ok "зрители" "$(curl -s $B/api/streams | js 'd.streams.map(function(s){return [s.who||s.ip,s.sent>1e6,s.seconds>2,s.title].join()}).sort().join(";")')" "127.0.0.2,true,true,Имя;Этот телевизор,true,true,Имя"
ok "читатели" "$(curl -s $B/cache -d "{\"hash\":\"$h\"}" | js '[d.Readers.length,d.Readers[0].Primary,d.Readers.every(function(r){return r.Kind==="watch"&&r.Ahead<=r.Window&&r.Pos<r.FileLength&&r.WindowReady<=r.WindowPieces}),d.Peers===undefined,d.Torrent.stat].join()')" "2,true,true,true,3"
ok "пиры" "$(curl -s $B/cache -d "{\"hash\":\"$h\",\"peers\":true}" | js 'd.Peers.some(function(p){return p.Seeder&&p.Received>1e6&&/^[0-9.]+:[0-9]+$/.test(p.Address)&&p.Utp===false&&p.Encrypted===false})')" true
ok "версия" "$(curl -s $B/version | js '[d.active,d.peers_port,d.cache_auto,d.memory_mb>5&&d.memory_mb<=d.rss_mb,d.total_mb>0].join()')" "1,42069,true,true,true"
q=$(curl -s "$B/log?after=0" | js 'd.seq'); ok "журнал с начала" "$(curl -s "$B/log?after=0" | js 'd.lines.length>3&&d.lines.length<=d.seq')" true
ok "журнал: нового нет" "$(curl -s "$B/log?after=$q" | js 'd.lines.length')" 0
ok "журнал: после перезапуска" "$(curl -s "$B/log?after=99999" | js 'd.lines.length>3')" true
curl -s $B/torrents -d "{\"action\":\"drop\",\"hash\":\"$h\"}"
ok "закрыт" "$(curl -s $B/cache -d "{\"hash\":\"$h\",\"peers\":true}" | js 'd.Closed')" true
ok "удаление" "$(curl -s $B/api/torrents -d "{\"action\":\"remove\",\"hashes\":[\"$h\"]}")$(curl -s $B/torrents -d '{"action":"list"}')" "{}[]"
ok "сбоев нет" "$(curl -s $B/log | grep -c -E 'сбой|запрос ')" 0
kill -9 $v $seed; rm -rf $D
