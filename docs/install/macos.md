# MonoServer на macOS

**Минимум — macOS 11 Big Sur.** Одна программа для Apple Silicon (M1 и новее) и Intel.

## Установка одной командой (с автозапуском)

В «Терминале»:

```bash
mkdir -p ~/monoserver && cd ~/monoserver && curl -fsSL https://github.com/cash94/MonoServer/releases/latest/download/MonoServer-macos.tar.gz | tar xz && ./monoserver.sh install
```

Скрипт спросит порт (Enter — 8099), проверит, свободен ли он, и поставит службу launchd.
Она запускается при входе в систему, а если упадёт, перезапускается сама. sudo не нужен.
Программа и данные — в `~/Library/Application Support/MonoServer`, служба —
`~/Library/LaunchAgents/online.torrstream.monoserver.plist`. Папку `~/monoserver` после
установки можно удалить.

| Команда | Что делает |
|---|---|
| `./monoserver.sh install` | поставить службу и запустить; повторно — сменить порт |
| `./monoserver.sh update` | скачать последний релиз и перезапустить службу |
| `./monoserver.sh status` | состояние и адрес для TorrStream, Lampa |
| `./monoserver.sh log` | журнал сервера |
| `./monoserver.sh code` | код первого входа в веб-интерфейс (пока пароль admin не задан) |
| `./monoserver.sh uninstall` | удалить службу (программа и данные остаются) |
| `./monoserver.sh run` | запустить в терминале, без службы |

После установки скрипт лежит рядом с программой:
`~/Library/Application\ Support/MonoServer/monoserver.sh status`. Ключи: `-p ПОРТ`,
`--beta` (новейший релиз вместе с предрелизами), `--tag v2.0.13` (конкретный релиз).

## Если архив скачан браузером

Программа не подписана сертификатом Apple, поэтому macOS блокирует скачанное браузером
(«не удаётся проверить разработчика»). `monoserver.sh install` и `run` снимают эту пометку
сами. Чтобы запустить программу без скрипта, снимите её вручную:

```bash
xattr -d com.apple.quarantine MonoServer
./MonoServer 8099 ~/monoserver-data
```

## Сеть

При первом запуске macOS может спросить, разрешить ли MonoServer входящие подключения.
Разрешите, иначе телевизор и телефон до сервера не достучатся. Если включён брандмауэр
(«Системные настройки → Сеть → Брандмауэр»), MonoServer должен быть в списке разрешённых.

## Первый вход

`./monoserver.sh code` покажет код первого входа и адреса. Откройте `http://127.0.0.1:8099/`,
введите код и задайте пароль администратора.
