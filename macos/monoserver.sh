#!/bin/bash
# MonoServer для macOS: служба launchd (автозапуск при входе) или запуск в терминале.
#
#   ./monoserver.sh install     — поставить службу и запустить (спросит порт, Enter — 8099)
#   ./monoserver.sh update      — обновить до последнего релиза (порт и данные прежние)
#   ./monoserver.sh uninstall   — остановить и удалить службу (данные остаются)
#   ./monoserver.sh status      — состояние службы и адрес
#   ./monoserver.sh log         — журнал сервера (Ctrl+C — выход)
#   ./monoserver.sh code        — код первого входа в веб-интерфейс (пока пароль admin не задан)
#   ./monoserver.sh run         — запустить в этом терминале (Ctrl+C — стоп)
#   ./monoserver.sh             — то же, что install
#
# Параметры: -p ПОРТ (без вопроса), -y (порт по умолчанию без вопроса),
# --beta (новейший релиз вместе с предрелизами), --tag ТЕГ (этот релиз, например v2.0.13).
#
# Программа и скрипт копируются в ~/Library/Application Support/MonoServer, данные —
# там же в data/, служба — ~/Library/LaunchAgents/online.torrstream.monoserver.plist
# (запускается при входе в систему, упала — перезапускается). sudo не нужен.
# macOS 11 и новее, Apple Silicon и Intel (программа универсальная).
set -u

LABEL="online.torrstream.monoserver"
DEFAULT_PORT=8099
REPO="cash94/MonoServer"
HERE="$(cd "$(dirname "$0")" && pwd)"
SRC_BIN="$HERE/MonoServer"
HOME_DIR="$HOME/Library/Application Support/MonoServer"
INSTALL_BIN="$HOME_DIR/MonoServer"
DATA="$HOME_DIR/data"
CONF="$HOME_DIR/port"
PLIST="$HOME/Library/LaunchAgents/$LABEL.plist"
DOMAIN="gui/$(id -u)"
PORT=""
ASK=1
CMD="install"
BETA=0
TAG=""

usage() { sed -n '2,19p' "$0" | sed 's/^# \{0,1\}//'; }
die() { echo "$*" >&2; exit 1; }

while [ $# -gt 0 ]; do
    case "$1" in
        install|update|uninstall|status|log|code|run) CMD="$1"; shift ;;
        -p) PORT="${2:-}"; ASK=0; shift 2 ;;
        -y) ASK=0; shift ;;
        --beta) BETA=1; shift ;;
        --tag) TAG="${2:-}"; shift 2 ;;
        -h|--help|help) usage; exit 0 ;;
        *) usage; die "Неизвестный параметр: $1" ;;
    esac
done

# ---------- адреса и порт ----------

lan_ip() {
    local i ip
    for i in en0 en1 en2 en3; do
        ip="$(ipconfig getifaddr "$i" 2>/dev/null)"
        [ -n "$ip" ] && { echo "$ip"; return; }
    done
}

print_addresses() {
    local ip
    ip="$(lan_ip)"
    echo "  на этом Mac:   http://127.0.0.1:$1/"
    [ -n "$ip" ] && echo "  в сети:        http://$ip:$1/  (для TorrStream, Lampa)"
}

valid_port() { case "$1" in ''|*[!0-9]*) return 1 ;; esac; [ "$1" -ge 1 ] && [ "$1" -le 65535 ]; }

port_owner() { lsof -nP -iTCP:"$1" -sTCP:LISTEN 2>/dev/null | awk 'NR==2 {print $1 " (pid " $2 ")"}'; }

choose_port() {
    local saved owner answer
    saved="$(cat "$CONF" 2>/dev/null)"
    [ -n "$PORT" ] || PORT="${saved:-$DEFAULT_PORT}"
    while :; do
        if [ "$ASK" = 1 ] && [ -t 0 ]; then
            read -r -p "Порт HTTP [$PORT]: " answer
            [ -n "$answer" ] && PORT="$answer"
        fi
        valid_port "$PORT" || { [ "$ASK" = 1 ] && [ -t 0 ] && { echo "Порт — число от 1 до 65535."; continue; }; die "Неверный порт: $PORT"; }
        owner="$(port_owner "$PORT")"
        # Порт держит наша же служба (lsof режет имя до 9 букв) — не помеха
        case "$owner" in MonoServ*) owner="" ;; esac
        [ -z "$owner" ] && return 0
        echo "Порт $PORT занят: $owner."
        [ "$ASK" = 1 ] && [ -t 0 ] || die "Укажите другой: -p ПОРТ"
    done
}

# ---------- программа ----------

release_url() {
    local tag="$TAG"
    if [ -z "$tag" ] && [ "$BETA" = 1 ]; then
        tag="$(curl -fsSL "https://api.github.com/repos/$REPO/releases?per_page=1" | sed -n 's/.*"tag_name": *"\([^"]*\)".*/\1/p' | head -n 1)"
        [ -n "$tag" ] || { echo "Не удалось узнать новейший релиз (GitHub API)." >&2; return 1; }
    fi
    if [ -n "$tag" ]; then echo "https://github.com/$REPO/releases/download/$tag"
    else echo "https://github.com/$REPO/releases/latest/download"; fi
}

# Релиз: программа и скрипт — в каталог $1
download() {
    local dest="$1" url tmp
    url="$(release_url)/MonoServer-macos.tar.gz" || return 1
    tmp="$(mktemp -d)" || return 1
    echo "Скачиваю $url"
    curl -fL --progress-bar -o "$tmp/m.tar.gz" "$url" && tar xzf "$tmp/m.tar.gz" -C "$tmp" || { rm -rf "$tmp"; return 1; }
    [ -f "$tmp/MonoServer" ] || { echo "В архиве нет программы MonoServer." >&2; rm -rf "$tmp"; return 1; }
    mkdir -p "$dest" && cp "$tmp/MonoServer" "$dest/MonoServer.new" && mv -f "$dest/MonoServer.new" "$dest/MonoServer" || { rm -rf "$tmp"; return 1; }
    chmod +x "$dest/MonoServer"
    [ -f "$tmp/monoserver.sh" ] && cp "$tmp/monoserver.sh" "$dest/monoserver.sh" && chmod +x "$dest/monoserver.sh"
    rm -rf "$tmp"
}

# Скачанное браузером macOS помечает «карантином» и не даёт запустить неподписанную
# программу — снимаем пометку
unquarantine() { xattr -d com.apple.quarantine "$1" 2>/dev/null || true; }

ensure_binary() {
    [ -x "$SRC_BIN" ] && { unquarantine "$SRC_BIN"; return 0; }
    [ -x "$INSTALL_BIN" ] && { SRC_BIN="$INSTALL_BIN"; return 0; }
    echo "Рядом со скриптом нет программы MonoServer ($SRC_BIN)."
    local answer="n"
    if [ -t 0 ]; then read -r -p "Скачать последний релиз с GitHub? [Y/n]: " answer; answer="${answer:-y}"; fi
    case "$answer" in
        y|Y|д|Д|yes|да) download "$HERE" || die "Не скачалось. Архив вручную: https://github.com/$REPO/releases/latest"; SRC_BIN="$HERE/MonoServer" ;;
        *) die "Архив: https://github.com/$REPO/releases/latest — распакуйте рядом со скриптом." ;;
    esac
}

# ---------- служба ----------

write_plist() {
    mkdir -p "$(dirname "$PLIST")"
    cat > "$PLIST" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key><string>$LABEL</string>
    <key>ProgramArguments</key>
    <array>
        <string>$INSTALL_BIN</string>
        <string>$PORT</string>
        <string>$DATA</string>
    </array>
    <key>WorkingDirectory</key><string>$DATA</string>
    <key>RunAtLoad</key><true/>
    <key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>
    <key>ThrottleInterval</key><integer>10</integer>
    <key>StandardOutPath</key><string>/dev/null</string>
    <key>StandardErrorPath</key><string>$DATA/stderr.log</string>
</dict>
</plist>
EOF
}

loaded() { launchctl print "$DOMAIN/$LABEL" >/dev/null 2>&1; }

svc_stop() { loaded && launchctl bootout "$DOMAIN/$LABEL" 2>/dev/null; sleep 1; }

svc_start() { launchctl bootstrap "$DOMAIN" "$PLIST" || die "launchctl не запустил службу: $PLIST"; }

# ---------- команды ----------

cmd_install() {
    ensure_binary
    choose_port
    mkdir -p "$HOME_DIR" "$DATA" || exit 1
    svc_stop
    if [ "$SRC_BIN" != "$INSTALL_BIN" ]; then
        cp "$SRC_BIN" "$INSTALL_BIN.new" && mv -f "$INSTALL_BIN.new" "$INSTALL_BIN" || die "Не скопировалась программа в $HOME_DIR"
    fi
    chmod +x "$INSTALL_BIN"
    unquarantine "$INSTALL_BIN"
    [ "$HERE/monoserver.sh" != "$HOME_DIR/monoserver.sh" ] && cp "$HERE/monoserver.sh" "$HOME_DIR/monoserver.sh" 2>/dev/null && chmod +x "$HOME_DIR/monoserver.sh"
    echo "$PORT" > "$CONF"
    write_plist
    svc_start
    sleep 2
    echo "MonoServer установлен и запущен: порт $PORT, данные $DATA"
    print_addresses "$PORT"
    echo "Управление: \"$HOME_DIR/monoserver.sh\" status|log|code|update|uninstall"
    cmd_code_hint
}

cmd_update() {
    [ -f "$PLIST" ] || die "Служба не установлена: $0 install"
    PORT="$(cat "$CONF" 2>/dev/null)"; PORT="${PORT:-$DEFAULT_PORT}"
    local tmp
    tmp="$(mktemp -d)" || exit 1
    download "$tmp" || { rm -rf "$tmp"; die "Не скачалось."; }
    svc_stop
    mv -f "$tmp/MonoServer" "$INSTALL_BIN" && chmod +x "$INSTALL_BIN"
    [ -f "$tmp/monoserver.sh" ] && mv -f "$tmp/monoserver.sh" "$HOME_DIR/monoserver.sh" && chmod +x "$HOME_DIR/monoserver.sh"
    rm -rf "$tmp"
    write_plist
    svc_start
    sleep 2
    echo "MonoServer обновлён: $(curl -fsS "http://127.0.0.1:$PORT/echo" 2>/dev/null || echo 'ещё запускается')"
}

cmd_uninstall() {
    svc_stop
    rm -f "$PLIST"
    echo "Служба удалена. Программа и данные остались в $HOME_DIR — удалите папку, если не нужны."
}

cmd_status() {
    local p
    p="$(cat "$CONF" 2>/dev/null)"; p="${p:-$DEFAULT_PORT}"
    if [ ! -f "$PLIST" ]; then echo "Служба не установлена."
    elif loaded && curl -fsS -m 3 "http://127.0.0.1:$p/echo" >/dev/null 2>&1; then
        echo "MonoServer работает: $(curl -fsS -m 3 "http://127.0.0.1:$p/echo")"
        print_addresses "$p"
    elif loaded; then echo "Служба загружена, но порт $p не отвечает. Ошибки запуска: $DATA/stderr.log"
    else echo "Служба установлена, но не запущена: launchctl bootstrap $DOMAIN \"$PLIST\""
    fi
}

cmd_log() {
    [ -f "$DATA/log/current.log" ] || die "Журнала ещё нет: $DATA/log/current.log"
    tail -n 100 -f "$DATA/log/current.log"
}

cmd_code_hint() {
    local i
    for i in 1 2 3 4 5; do [ -f "$DATA/setup-code.txt" ] && break; sleep 1; done
    [ -f "$DATA/setup-code.txt" ] && echo "Код первого входа в веб-интерфейс: $(tr -d '\r\n' < "$DATA/setup-code.txt")"
}

cmd_code() {
    local p
    p="$(cat "$CONF" 2>/dev/null)"; p="${p:-$DEFAULT_PORT}"
    if [ -f "$DATA/setup-code.txt" ]; then
        echo "Код первого входа: $(tr -d '\r\n' < "$DATA/setup-code.txt")"
        echo "Откройте веб-интерфейс, введите код и задайте пароль пользователя admin:"
        print_addresses "$p"
    else
        echo "Кода нет ($DATA/setup-code.txt): пароль admin уже задан — входите им, или сервер ещё не запускался."
    fi
}

cmd_run() {
    ensure_binary
    choose_port
    mkdir -p "$DATA" || exit 1
    echo "MonoServer: порт $PORT, данные $DATA"
    print_addresses "$PORT"
    echo "  остановить: Ctrl+C"
    exec "$SRC_BIN" "$PORT" "$DATA"
}

case "$CMD" in
    install) cmd_install ;;
    update) cmd_update ;;
    uninstall) cmd_uninstall ;;
    status) cmd_status ;;
    log) cmd_log ;;
    code) cmd_code ;;
    run) cmd_run ;;
esac
