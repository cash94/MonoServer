**2.0.2:** «Ограничение соединений» снова считает только подключённых пиров — было до 100 при 25; попытки подключения идут шире, поэтому скорость прежняя. Tizen ниже 6: расчёты кэша и выбора пиров — ядрами Rust (WebAssembly).

MonoServer 2.0 — тот же TorrServer с API MatriX, веб-интерфейсом и учётными записями, но на Rust и движке rqbit вместо C# и MonoTorrent: памяти в простое 14 МБ вместо 66, старт и перемотки быстрее, данные и база пользователей переносятся сами (monoserver.db → monoserver.json, старый файл остаётся — откат на 1.0.x возможен). Отличия — в rust/PORTING.md.

**Samsung Tizen** — через Apps2Samsung (Custom WGT) или Tizen Studio, поверх прежнего MonoServer-Tizen.wgt; в TorrStream — «Использовать TorrServer, установленный на этом устройстве»:
- **Tizen 6 и новее — MonoServer-Tizen6.wgt** (Rust). Служба грузит сервер библиотекой в свой процесс, не выйдет — запускает его отдельной программой. Если не запустится ни так, ни так, причина будет на http://IP-телевизора:8090 и уведомлением на экране.
- **Tizen ниже 6 (5.5 и старше) — MonoServer-Tizen.wgt** (C# и MonoTorrent, как 1.0.x): Rust там исполнять нельзя. Память glibc ограничена 4 аренами.

**Linux** (x64, arm64, armv7; glibc 2.17+ и musl — Alpine, OpenWRT) — служба systemd: распакуйте MonoServer-linux-*.tar.gz и `bash monoserver.sh install`.

**Windows** (x64): распакуйте MonoServer-windows-x64.zip и запустите monoserver.cmd.

**Android:** MonoServer-Android-armeabi-v7a.apk (большинство приставок) или -arm64-v8a.apk, порт 8099.

**NAS ASUSTOR** (ADM 4+): MonoServer-ASUSTOR-x64.apk или -arm64.apk через App Central → Установка вручную.
