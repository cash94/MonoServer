#!/bin/sh
# MonoServer на webOS с root: запуск вне службы приложения и автозапуск вместе с ТВ.
# Вызывает служба ipk (service.js) через Homebrew Channel (exec) и скрипт автозапуска.
#
#   monoserver.sh start [порт]   запустить, если ещё не работает
#   monoserver.sh stop           остановить
#   monoserver.sh autostart on|off
#   monoserver.sh state          строки RUNNING, AUTOSTART, PORT:8099, CODE:1 — что есть
#   monoserver.sh boot           автозапуск: на 8099 уже кто-то отвечает — не мешать
PATH=/usr/sbin:/usr/bin:/sbin:/bin:$PATH
DIR=$(cd "$(dirname "$0")" && pwd)
DATA=${MONOSERVER_DATA:-/media/developer/monoserver}
INIT=${MONOSERVER_INIT:-/var/lib/webosbrew/init.d/60-monoserver}
UNIT=monoserver

# pid из файла — и точно MonoServer: после перезагрузки номер мог достаться другому
pid() {
  P=$(cat "$DATA/pid" 2>/dev/null)
  [ -n "$P" ] && tr '\0' ' ' < "/proc/$P/cmdline" 2>/dev/null | grep -q MonoServer && echo "$P"
}

busy() { netstat -tln 2>/dev/null | grep -q ":$1 "; }

start() {
  [ -n "$(pid)" ] && return 0
  mkdir -p "$DATA" || { echo "нет доступа к $DATA" >&2; return 1; }
  chmod 755 "$DIR/MonoServer" 2>/dev/null
  rm -f "$DATA/code"
  # Вместе с телевизором — как TorrServer (torrserv.matrix.app): init.d Homebrew Channel
  # запускает сервер прямо фоном, без systemd-run и nohup — их в начале загрузки может не быть
  if [ "$2" = boot ]; then
    echo "[webOS] $(date '+%F %T') автозапуск, порт $1" > "$DATA/launch.log"
    MONOSERVER_DATA="$DATA" MONOSERVER_LEAVE=1 sh "$DIR/monoserver.sh" run "$1" >> "$DATA/launch.log" 2>&1 < /dev/null &
    return 0
  fi
  # systemd-run — отдельной службой самого systemd: команда Homebrew Channel выполняется
  # в группе процессов его службы, и вместе с ней systemd погасил бы и сервер
  if command -v systemd-run > /dev/null 2>&1; then
    systemctl reset-failed $UNIT > /dev/null 2>&1
    systemd-run --unit=$UNIT --setenv=MONOSERVER_DATA="$DATA" /bin/sh "$DIR/monoserver.sh" run "$1" > "$DATA/launch.log" 2>&1 && return 0
  fi
  MONOSERVER_DATA="$DATA" MONOSERVER_LEAVE=1 $(command -v setsid) nohup sh "$DIR/monoserver.sh" run "$1" > /dev/null 2>&1 < /dev/null &
  return 0
}

run() {
  exec > "$DATA/console.log" 2>&1 < /dev/null
  # Нет systemd-run — уходим из группы процессов службы Homebrew Channel сами
  CG=/sys/fs/cgroup
  if [ -z "$MONOSERVER_LEAVE" ]; then :; elif [ -f $CG/cgroup.controllers ]; then echo $$ > $CG/cgroup.procs; else for f in $CG/*/cgroup.procs; do echo $$ > "$f"; done; fi 2>/dev/null
  cd "$DATA" || exit 1
  export MONOSERVER_LOCAL_SETUP_CODE=1
  # Корни TLS — свои: в старых webOS нет корней, которыми подписаны GitHub и TMDB
  [ -f "$DIR/cacert.pem" ] && export SSL_CERT_FILE="$DIR/cacert.pem"
  echo "$1" > port
  "$DIR/MonoServer" "$1" "$DATA" &
  P=$!
  echo $P > pid
  wait $P
  CODE=$?
  echo $CODE > code
  [ "$(cat pid 2>/dev/null)" = "$P" ] && rm -f pid
  echo "[webOS] $(date '+%F %T') MonoServer завершился, код $CODE"
}

stop() {
  P=$(pid)
  [ -z "$P" ] && return 0
  kill "$P"
  I=0
  while [ $I -lt 10 ] && [ -n "$(pid)" ]; do sleep 1; I=$((I+1)); done
  [ -n "$(pid)" ] && kill -9 "$P"
  rm -f "$DATA/pid"
  return 0
}

autostart() {
  if [ "$1" = on ]; then
    mkdir -p "$(dirname "$INIT")" || return 1
    # Файл, а не ссылка: ipk удалили — скрипт просто ничего не делает
    printf '%s\n' '#!/bin/sh' "# MonoServer: запуск вместе с телевизором (Homebrew Channel)" \
      "S=$DIR/monoserver.sh" '[ -f "$S" ] && exec sh "$S" boot' 'exit 0' > "$INIT" && chmod 755 "$INIT"
  else
    rm -f "$INIT"
  fi
}

case "$1" in
  start) start "${2:-8099}";;
  run) run "${2:-8099}";;
  stop) stop;;
  autostart) autostart "$2";;
  state)
    [ -n "$(pid)" ] && echo RUNNING
    [ -f "$INIT" ] && echo AUTOSTART
    [ -f "$DATA/port" ] && echo "PORT:$(cat "$DATA/port")"
    [ -f "$DATA/code" ] && echo "CODE:$(cat "$DATA/code")"
    true;;
  boot)
    PORT=8099
    if busy 8099; then
      curl -sf -m 3 http://127.0.0.1:8099/echo > /dev/null 2>&1 && exit 0
      PORT=18099
    fi
    start $PORT boot;;
  *) echo "monoserver.sh start|stop|autostart on|off|state|boot" >&2; exit 2;;
esac
