# MonoServer

Торрент-сервер для просмотра видео без скачивания: телевизоры Samsung (Tizen), LG (webOS)
и Hisense (VIDAA), Linux, Windows, macOS, Android, NAS ASUSTOR и Synology. Снаружи это обычный
[TorrServer](https://github.com/YouROK/TorrServer) MatriX на порту **8099**:
[TorrStream](https://github.com/cash94/TorrStream-Tizen), Lampa и другие клиенты работают
с ним так же, как с TorrServer.

Сверх API TorrServer: веб-интерфейс, пользователи с паролями и сроками, свой список торрентов
у каждого пользователя, трафик по дням, блокировка адресов, мастер-сервер с узлами,
кэш только в памяти (на флеш телевизора ничего не пишется).

## Движок: было MonoTorrent, стало rqbit

MonoServer появился как служба на C# с движком
[MonoTorrent](https://github.com/alanmcgovern/monotorrent): на Tizen 5.5 служба телевизора
не может запустить программу, поэтому TorrServer (Go) там не работает, а управляемый код
.NET — работает. До 1.0.18 проект назывался TorrServer-Tizen.

| Версии | Движок |
|---|---|
| 1.0.x | C# + MonoTorrent на всех платформах |
| 2.0.0–2.0.12 | Rust + [rqbit](https://github.com/ikatson/rqbit) везде, кроме Samsung Tizen ниже 6 — там оставался C# |
| **2.0.13 и новее** | **Rust + rqbit на всех платформах**, включая Tizen 4.0–5.5; кроме Tizen 2.4–3.0 |

На Rust тот же API, тот же веб-интерфейс и те же учётные записи, но памяти меньше, а старт
и перемотка быстрее. Движок — форк [cash94/rqbit](https://github.com/cash94/rqbit), ветка
`monoserver`. Настройки, пользователи и торренты прежних версий переносятся сами при первом
запуске. Пакет ставится поверх старого, порт и данные сохраняются.

Описание версий на MonoTorrent — в архиве: [docs/archive/README-MonoTorrent.md](docs/archive/README-MonoTorrent.md).
C#-служба лежит в `service/`, но больше не собирается. Последний её пакет —
`MonoServer-Tizen.wgt` из релиза [v2.0.12](https://github.com/cash94/MonoServer/releases/tag/v2.0.12),
если понадобится откатиться.

Samsung Tizen 2.4–3.0 — исключение: свой машинный код там запрещён, поэтому с декабря 2026 для них есть
отдельный сервер на JavaScript ([`tizen3/`](https://github.com/cash94/MonoServer/tree/rust/tizen3), движок на основе
[torrent-stream](https://github.com/mafintosh/torrent-stream)). API тот же, но нет пользователей, трафика и
мастер-сервера. Сборка пробная: на Tizen 3.0 запускается, на Tizen 2.4 ещё не проверена.

## Платформы и минимальные версии

Все файлы — в [последнем релизе](https://github.com/cash94/MonoServer/releases/latest).

| Платформа | Минимум | Файл | Установка |
|---|---|---|---|
| Samsung, Tizen 6.0 и новее (ТВ 2021+) | Tizen 6.0 | `MonoServer-Tizen6+.wgt` | [Samsung](docs/install/samsung-tizen.md) |
| Samsung, Tizen 4.0–5.5 (ТВ 2018–2020) | Tizen 4.0 | `MonoServer-Tizen4-5.5.wgt` | [Samsung](docs/install/samsung-tizen.md) |
| Samsung, Tizen 2.4–3.0 (ТВ 2016–2017), пробная | Tizen 2.4 | `MonoServer-Tizen2.4-3.wgt` | [Samsung](docs/install/samsung-tizen.md#tizen-2430) |
| LG webOS (ТВ 2018+) | webOS 4.0 | `MonoServer-webOS.ipk` | [LG](docs/install/lg-webos.md) |
| Hisense VIDAA | VIDAA 9.5 | магазин VidaApp (`MonoServer-VIDAA.ipk`) | [Hisense](docs/install/hisense-vidaa.md) |
| Android: телефоны, приставки, ТВ | Android 7.0, ARM | `MonoServer-Android-armeabi-v7a.apk` | [Android](docs/install/android.md) |
| Linux x64 / arm64 / armv7 | glibc 2.17 (CentOS 7, Debian 8, Ubuntu 14.04) | `MonoServer-linux-*.tar.gz` | [Linux](docs/install/linux.md) |
| Linux на musl (Alpine, OpenWRT) | любая, x64 / arm64 / armv7 | `MonoServer-linux-musl-*.tar.gz` | [Linux](docs/install/linux.md#alpine-openwrt-musl) |
| Windows | Windows 10, x64 | `MonoServer-windows-x64.zip` | [Windows](docs/install/windows.md) |
| macOS | macOS 11, Apple Silicon и Intel | `MonoServer-macos.tar.gz` | [macOS](docs/install/macos.md) |
| NAS Synology | DSM 7.0, x86-64 / ARMv8 / ARMv7 | `MonoServer-Synology.spk` | [Synology](docs/install/synology.md) |
| NAS ASUSTOR | ADM 4.0, x86-64 или arm64 | `MonoServer-ASUSTOR-*.apk` | [ASUSTOR](asustor/README.md) |

Не поддерживаются: Samsung Tizen 2.3 и ниже, Windows 7/8 и Windows на ARM,
Android на x86, процессоры MIPS.

## После установки

- Адрес для клиентов — `http://<IP устройства>:8099`. В TorrStream на том же телевизоре:
  «Настройки → TorrServer → Использовать TorrServer, установленный на этом устройстве».
- Веб-интерфейс — тот же адрес в браузере телефона или ПК. При первом входе он спросит
  **код первого входа**, а затем попросит задать пароль администратора. Где взять код,
  написано в инструкции для каждой платформы. На Tizen 2.4–3.0 входа нет, страница открыта сразу.
- По умолчанию потоки и API открыты без пароля. Вход включается в веб-интерфейсе:
  «Пользователи → Доступ». Из домашней сети вход не нужен, если не выключить
  «Домашняя сеть — без входа».
- Порт по умолчанию **8099**, до 2.0.6 был 8090. Так MonoServer не мешает обычному
  TorrServer на том же устройстве.

## Сборка

Rust-сервер — `rust/` в ветке [`rust`](https://github.com/cash94/MonoServer/tree/rust). Все платформы собирает CI (`.github/workflows/build.yml`) по тегу
`v*`: тег `v2.0.21` → релиз с файлами из таблицы выше.

```
python rust/tools/build.py --linux --windows --tizen-so --android   # сервер под все цели
python rust/tools/build.py --macos                                   # macOS — только на Mac (Xcode)
python rust/tools/build-synology.py                                  # Synology — из сборок linux-musl
python rust/tools/build-tizen.py --so rust/target/tizen/libmonoserver.so --exe <linux-musl-arm MonoServer>   # Tizen 6+
RUSTC_BOOTSTRAP=1 python rust/tools/build.py --tizen-so-no-tls       # библиотека для Tizen 4.0–5.5 (нужен rust-src)
python rust/tools/build-tizen40.py --so rust/target/tizen-notls/libmonoserver.so --no-native-tls --wgt     # Tizen 4.0–5.5
python tizen3/build.py                                               # Tizen 2.4–3.0 (нужен Node.js с npm)
python rust/tools/build-webos.py --exe <linux-musl-arm MonoServer>
python rust/tools/build-vidaa.py --exe <linux-arm MonoServer> --ui <monoserver-ui>
```

Нужны rustup с целями, zig (`pip install ziglang`) и cargo-zigbuild; для Tizen ещё .NET SDK 8+,
для Android — NDK, JDK 11+ и Android SDK. Устройство сервера и отличия от C#-версии —
[rust/PORTING.md](https://github.com/cash94/MonoServer/blob/rust/rust/PORTING.md), сборка для Tizen 4.0–5.5 —
[rust/TIZEN45-WGT-BUILD.md](https://github.com/cash94/MonoServer/blob/rust/rust/TIZEN45-WGT-BUILD.md).

## Лицензия

MonoServer — [MIT](LICENSE). Сторонний код и его лицензии — `THIRD-PARTY-NOTICES.txt`
в пакетах (rqbit — Apache 2.0, крейты Rust — MIT, Apache 2.0, ISC).
