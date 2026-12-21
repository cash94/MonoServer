# MonoServer на Linux

| Система | Минимум | Файл |
|---|---|---|
| Обычный Linux (Debian, Ubuntu, Fedora, Raspberry Pi OS…) | glibc 2.17: CentOS 7, Debian 8, Ubuntu 14.04 | `MonoServer-linux-x64.tar.gz`, `-arm64`, `-arm` (armv7) |
| Alpine, OpenWRT и другие на musl | любая | `MonoServer-linux-musl-x64.tar.gz`, `-musl-arm64`, `-musl-arm` |

Сборки на musl статические, им ничего не нужно. Обычным хватает самой системы: .NET, ICU
и прочие библиотеки ставить не надо. MIPS не поддерживается.

## Установка одной командой (systemd)

Скрипт сам выберет сборку под процессор и libc, спросит порт (Enter — 8099), проверит,
свободен ли он, и поставит службу с автозапуском. Программа — в `/opt/monoserver`, служба —
`/etc/systemd/system/monoserver.service` (понадобится sudo), работает от имени того, кто ставит:

```bash
mkdir -p ~/monoserver && cd ~/monoserver && curl -fsSL https://raw.githubusercontent.com/cash94/MonoServer/main/linux/monoserver.sh -o monoserver.sh && bash monoserver.sh install
```

Обновить до последнего релиза (порт и данные прежние):

```bash
curl -fsSL https://raw.githubusercontent.com/cash94/MonoServer/main/linux/monoserver.sh -o /tmp/monoserver.sh && bash /tmp/monoserver.sh update
```

| Команда | Что делает |
|---|---|
| `./monoserver.sh install` | поставить службу и запустить; повторно — сменить порт |
| `./monoserver.sh update` | скачать последний релиз и перезапустить службу |
| `./monoserver.sh status` | состояние и адрес для TorrStream, Lampa |
| `./monoserver.sh log` | журнал службы |
| `./monoserver.sh code` | код первого входа в веб-интерфейс (пока пароль admin не задан) |
| `./monoserver.sh uninstall` | удалить службу (данные остаются) |
| `./monoserver.sh run` | запустить в терминале, без службы |

Ключи: `-p ПОРТ` — без вопроса; `-d КАТАЛОГ` — данные (по умолчанию
`~/.local/share/monoserver`); `--user` — пользовательская служба без sudo
(`~/.local/lib/monoserver`, `systemctl --user`, автозапуск через `loginctl enable-linger`);
`--beta` — новейший релиз вместе с предрелизами; `--tag v2.0.12` — конкретный релиз (откат).

Управление — как любой службой:

```bash
systemctl status monoserver
sudo systemctl restart monoserver
journalctl -u monoserver -f
```

## Вручную, без скрипта

```bash
tar xzf MonoServer-linux-x64.tar.gz
./MonoServer 8099 ~/monoserver-data
```

Аргументы — HTTP-порт и каталог данных. Код первого входа — в выводе программы и в
`setup-code.txt` в каталоге данных. Порт для пиров записан в `settings.json`
(`PeersListenPort`): откройте его в брандмауэре, если нужны входящие соединения.

## Alpine, OpenWRT (musl)

Скрипт сам выбирает сборку musl. systemd на этих системах нет, поэтому `install` службу не
поставит: запускайте `./monoserver.sh run` или вручную, как выше. На OpenWRT — строкой в
`/etc/rc.local`, на Alpine — службой OpenRC. Для скрипта нужен `bash`
(`apk add bash` / `opkg install bash`). Кэш и данные занимают столько, сколько задано в
настройках, поэтому на роутере кладите их на USB-диск или extroot.

## NAS ASUSTOR

Отдельный пакет App Central — [asustor/README.md](../../asustor/README.md).
