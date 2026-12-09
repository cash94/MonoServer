MonoServer 2.0 — тот же TorrServer с API MatriX, веб-интерфейсом и учётными записями, но на Rust и движке rqbit вместо C# и MonoTorrent: памяти в простое 14 МБ вместо 66, старт и перемотки быстрее, данные и база пользователей переносятся сами (monoserver.db → monoserver.json, старый файл остаётся — откат на 1.0.x возможен). Отличия — в rust/PORTING.md.

**Samsung Tizen — MonoServer-Tizen.tpk (пробный).** Вместо гибридного wgt: .NET-служба грузит Rust-сервер библиотекой в свой процесс (программ не запускает). Перед установкой удалите прежний MonoServer-Tizen.wgt (порт 8090 один). Ставить через Apps2Samsung или Tizen Studio (подписывает ваш сертификат Samsung). Если сервер не загрузится, на http://IP-телевизора:8090 будет причина, и она же — уведомлением на экране.

**Linux** (x64, arm64, armv7; glibc 2.17+ и musl — Alpine, OpenWRT) — служба systemd: распакуйте MonoServer-linux-*.tar.gz и `bash monoserver.sh install`.

**Windows** (x64): распакуйте MonoServer-windows-x64.zip и запустите monoserver.cmd.

**Android:** MonoServer-Android-armeabi-v7a.apk (большинство приставок) или -arm64-v8a.apk, порт 8099.

**NAS ASUSTOR** (ADM 4+): MonoServer-ASUSTOR-x64.apk или -arm64.apk через App Central → Установка вручную.
