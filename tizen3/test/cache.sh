# Размер кэша по свободной памяти: cache.sh NODE КАТАЛОГ_СЛУЖБЫ ПОРТ
N=$1; S=$2; P=$3; B=127.0.0.1:$P; D=$(mktemp -d); export MONOSERVER_DATA=$D FREE_FILE=$D/free
cd "$(dirname "$0")"
ok() { if [ "$2" = "$3" ]; then echo "ok   $1"; else echo "FAIL $1: «$2», ждали «$3»"; fi; }
run() { [ -n "$v" ] && kill -9 $v; echo $1 > $FREE_FILE; $N serve.js $S $P & v=$!; sleep 1.5; }
size() { echo $(( $(curl -s $B/settings -d '{"action":"get"}' | grep -o '"CacheSize":[0-9]*' | cut -d: -f2) / 1048576 )); }
set_() { curl -s $B/settings -d "$1"; }
open() { curl -s -m 1 "$B/stream?link=$(printf '%040d' $1)&stat" > /dev/null; }
run 0;   ok "неизвестно" "$(size)" 32
run 170; ok "170 МБ" "$(size)" 32
run 199; ok "199 МБ" "$(size)" 32
run 200; ok "200 МБ" "$(size)" 64
echo 150 > $FREE_FILE; open 1; ok "перед торрентом стало 150" "$(size)" 32
echo 289 > $FREE_FILE; open 2; ok "торрент открыт — кэш прежний" "$(size)" 32
run 289; set_ '{"action":"set","sets":{"CacheSize":67108864,"PreloadCache":30}}'
run 150; ok "тот же размер от клиента — не выбор" "$(size)" 32
ok "остальное сохранено" "$(curl -s $B/settings -d '{"action":"get"}' | grep -o '"PreloadCache":[0-9]*')" '"PreloadCache":30'
set_ '{"action":"set","sets":{"CacheSize":50331648}}'
run 289; ok "выбор человека сохранён" "$(size)" 48
open 3; ok "и после открытия" "$(size)" 48
run 289; open 4; set_ '{"action":"def"}'; ok "сброс при открытом — снова сам" "$(size)" 64
run 289; ok "и после перезапуска" "$(size)" 64
ok "отчёт" "$(curl -s $B/report.txt | grep -c '^Память.*кэш 64 МБ$')" 1
ok "сбоев нет" "$(curl -s $B/log | grep -c 'сбой')" 0
kill -9 $v; rm -rf $D
