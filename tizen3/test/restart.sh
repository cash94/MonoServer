# Служба убита посреди просмотра: список, метаданные и поток после перезапуска; маршруты API
# restart.sh NODE КАТАЛОГ_СЛУЖБЫ ПОРТ (сид — ПОРТ+1)
N=$1; S=$2; P=$3; B=127.0.0.1:$P; D=$(mktemp -d); export MONOSERVER_DATA=$D
cd "$(dirname "$0")"
$N local.js $S 1 40 $P seed > /dev/null 2>&1 & seed=$!
h=$(cat hash.txt)
$N serve.js $S $P $((P+1)) & v=$!; sleep 2
ok() { if [ "$2" = "$3" ]; then echo "ok   $1"; else echo "FAIL $1: «$2», ждали «$3»"; fi; }
curl -s $B/torrents -d "{\"action\":\"add\",\"link\":\"$h\",\"title\":\"Имя\",\"poster\":\"http://p\",\"save_to_db\":true,\"tmdb_id\":\"42\"}" >/dev/null
curl -s -m 8 -o /dev/null "$B/stream/x?link=$h&index=1&play" --limit-rate 2M & sleep 3
kill -9 $v; sleep 0.5
$N serve.js $S $P $((P+1)) & v=$!; sleep 1.5
f() { curl -s $B/torrents -d '{"action":"list"}' | $N -pe "var s=require('fs').readFileSync(0>1?0:'/dev/stdin','utf8');var t=JSON.parse(s)[0];$1"; }
ok "список после падения" "$(f '[t.title,t.poster,t.stat,t.tmdb_id,t.file_stats.length].join()')" "Имя,http://p,5,42,2"
ok "поток после падения" "$(curl -s -m 10 -r 0-999 -o /dev/null -w '%{http_code} %{size_download}' "$B/stream/x?link=$h&index=1&play")" "206 1000"
ok "/play" "$(curl -s -m 10 -r 5-9 -o /dev/null -w '%{http_code} %{size_download}' $B/play/$h/2)" "206 5"
ok "HEAD" "$(curl -s -I -m 5 "$B/stream/x?link=$h&index=1&play" | tr -d '\r' | grep -c -E 'Content-Length: 41255384|video/x-matroska')" "2"
ok "m3u" "$(curl -s "$B/stream?link=$h&m3u" | grep -c "index=[12]&play")" "2"
ok "нет файла" "$(curl -s -o /dev/null -w '%{http_code}' "$B/stream?link=$h&index=9&play")" "404"
ok "плохая ссылка" "$(curl -s -o /dev/null -w '%{http_code}' $B/torrents -d '{"action":"add","link":"чушь"}')" "400"
ok "плохой JSON" "$(curl -s -o /dev/null -w '%{http_code}' $B/torrents -d '{')" "400"
ok "echo" "$(curl -s $B/echo | cut -c1-10)" "MatriX.136"
curl -s $B/settings -d '{"action":"set","sets":{"CacheSize":999999999999}}'
ok "потолок кэша" "$(curl -s $B/settings -d '{"action":"get"}' | grep -o '"CacheSize":[0-9]*')" '"CacheSize":100663296'
curl -s $B/settings -d '{"action":"def"}'
ok "cache" "$(curl -s $B/cache -d "{\"hash\":\"$h\"}" | grep -c '"PiecesCount":41')" "1"
ok "тест скорости с этого же устройства" "$(curl -s -m 5 -o /dev/null -w '%{http_code} %{size_download}' "$B/download/300?vr=1")" "200 33554432"
ok "адрес с / на конце" "$(curl -s $B//echo | cut -c1-6)" "MatriX"
ok "CORS" "$(curl -s -X OPTIONS -o /dev/null -w '%{http_code}' $B/torrents)" "204"
ok "drop" "$(curl -s $B/torrents -d "{\"action\":\"drop\",\"hash\":\"$h\"}"; f 't.stat')" "5"
ok "отчёт: прошлый запуск" "$(curl -s $B/report.txt | grep -c 'убита или упала')" "1"
ok "сбоев нет" "$(curl -s $B/log | grep -c 'сбой')" "0"
kill $v $seed; rm -r $D
