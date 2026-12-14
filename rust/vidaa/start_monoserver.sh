#!/bin/sh
# MonoServer для Hisense VIDAA (VidaApp Store, Format 3, Runtime Native).
# Плитка → pkgapp://tv.j0hnny94.monoserver/apps/start_monoserver.sh → этот скрипт.
# Поднимает сервер в фоне на порту 8099 (уже запущенный не трогает) и заменяется экраном
# bin/monoserver-ui (StartCfg.ProcessName): он регистрируется в менеджере приложений ТВ,
# иначе плитка висит чёрным экраном. «Назад» закрывает экран, сервер работает дальше.
# Фоном держит виджет в VidaApp Launcher (monoserver-ui --widget); нажатие на виджет — диплинк
# {"action":"toggle"}: тогда скрипт включает или выключает сервер и коротко показывает итог.
# Приложения магазина работают от root, PATH у запуска минимальный.
PATH=/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin
export PATH
# В прошивке нет nohup, а setsid, wc, tail, cut, id — только апплеты busybox
BB=/usr/local/bin/busybox
[ -x "$BB" ] || BB=/bin/busybox

PORT=8099
APPID=99010301
APP_DIR=$(cd "$(dirname "$0")" && pwd)
BIN="$APP_DIR/bin/MonoServer"
UI="$APP_DIR/bin/monoserver-ui"
DATA="$APP_DIR/data"
PIDFILE="$DATA/monoserver.pid"
mkdir -p "$DATA"

# Журнал запусков
LAUNCHLOG="$DATA/launch.log"
[ -f "$LAUNCHLOG" ] && [ "$("$BB" wc -l <"$LAUNCHLOG")" -gt 300 ] && "$BB" tail -n 200 "$LAUNCHLOG" >"$LAUNCHLOG.tmp" && mv -f "$LAUNCHLOG.tmp" "$LAUNCHLOG"
# Диплинк виджета: лаунчер кладёт конверт в <data_dir>/deeplinks/<AppId>.json (живёт 15 с).
# Где data_dir лаунчера, спецификация не говорит — смотрим несколько мест и аргументы запуска.
ACTION=
case "$*" in *toggle*) ACTION=toggle ;; esac
NOW=$(date +%s 2>/dev/null)
for f in /var/local/vidaapp-launcher/deeplinks/$APPID.json /var/local/vidaapp-launcher/data/deeplinks/$APPID.json /APPS/pkgs/*/data/deeplinks/$APPID.json; do
    [ -f "$f" ] || continue
    MT=$("$BB" stat -c %Y "$f" 2>/dev/null)
    { [ -z "$NOW" ] || [ -z "$MT" ] || [ $((NOW - MT)) -le 20 ]; } && grep -q toggle "$f" && ACTION=toggle
    rm -f "$f" # прочитан: повторное открытие плитки не переключит второй раз
done

echo "$(date '+%Y-%m-%d %H:%M:%S') action=${ACTION:-tile} uptime=$("$BB" cut -d' ' -f1 /proc/uptime) uid=$("$BB" id -u) ppid=$PPID($(cat /proc/$PPID/comm 2>/dev/null)) args=$*" >>"$LAUNCHLOG"

# Входящие на ТВ режет iptables: открыть только HTTP-порт сервера
if command -v iptables >/dev/null 2>&1; then
    iptables -C INPUT -p tcp --dport "$PORT" -j ACCEPT 2>/dev/null ||
        iptables -I INPUT -p tcp --dport "$PORT" -j ACCEPT 2>/dev/null
fi

# Уже работает — второй процесс не нужен. Ищем по всем процессам, а не по pid-файлу:
# busybox setsid может форкнуться, и тогда $! — не сервер
find_server() {
    RUNNING=
    for f in /proc/[0-9]*/cmdline; do
        if grep -q "$BIN" "$f" 2>/dev/null; then
            p=${f#/proc/}
            RUNNING="$RUNNING ${p%/cmdline}"
        fi
    done
}
find_server

# В своей сессии — процесс не уходит вместе с экраном, когда ТВ закрывает приложение
bg() {
    if command -v setsid >/dev/null 2>&1; then
        setsid "$@" &
    elif [ -x "$BB" ]; then
        "$BB" setsid "$@" &
    else
        "$@" &
    fi
}

NOTICE=
if [ "$ACTION" = toggle ] && [ -n "$RUNNING" ]; then
    # Выключить: TERM, до 10 с ждём, потом KILL
    kill $RUNNING 2>/dev/null
    i=0
    while [ $i -lt 10 ]; do
        sleep 1 2>/dev/null || "$BB" sleep 1
        find_server
        [ -z "$RUNNING" ] && break
        i=$((i + 1))
    done
    [ -n "$RUNNING" ] && kill -9 $RUNNING 2>/dev/null
    rm -f "$PIDFILE"
    echo "$(date '+%Y-%m-%d %H:%M:%S') сервер выключен виджетом" >>"$LAUNCHLOG"
    NOTICE=off
elif [ -z "$RUNNING" ]; then
    [ "$ACTION" = toggle ] && NOTICE=on
    chmod 755 "$BIN" 2>/dev/null
    (
        # Системных корневых сертификатов на ТВ нет — свои, из пакета (https-трекеры, .torrent по https)
        SSL_CERT_FILE="$APP_DIR/cacert.pem"
        # Код первого входа в веб-интерфейс отдаётся экрану на этом ТВ (/api/setup/code)
        MONOSERVER_LOCAL_SETUP_CODE=1
        export SSL_CERT_FILE MONOSERVER_LOCAL_SETUP_CODE
        cd "$DATA" || exit 1
        [ -f monoserver.out ] && mv -f monoserver.out monoserver.out.prev
        bg "$BIN" "$PORT" "$DATA" </dev/null >monoserver.out 2>&1
        echo $! >"$PIDFILE"
    )
fi

# Экран: DirectFB и клиент менеджера приложений — из библиотек прошивки
LD_LIBRARY_PATH=/basic/lib/directfb:/usr/local/lib:/lib:/basic/lib:/vendor/lib:/vendor/lib/utopia:/vendor/lib/utopia/mi_ipc_client:/vendor/lib/appipc:/opt/mmlib:/opt/hisenseUI/lib:/usr/lib
export LD_LIBRARY_PATH
chmod 755 "$UI" 2>/dev/null
# Виджет лаунчера: второй экземпляр сам выйдет по flock
bg "$UI" --widget "$DATA" </dev/null >/dev/null 2>&1
[ -n "$NOTICE" ] && exec "$UI" --notice "$NOTICE" "$DATA"
exec "$UI" "$DATA"
