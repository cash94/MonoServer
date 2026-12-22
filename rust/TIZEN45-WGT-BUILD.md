# MonoServer-Tizen45: как собран WGT (записка для Claude)

> С 2.0.16 `MonoServer-Tizen.wgt` собирается из библиотеки **без ELF TLS**
> (`build.py --tizen-so-no-tls`, `build-tizen40.py --no-native-tls`): с TLS служба
> падала на Tizen 4. `libtlshelper.so` в пакет больше не входит. Ниже — прежняя сборка.

Дата сборки: 2026-12-21. База: `origin/rust`, коммит `3322cf2`
(MonoServer 2.0.12, движок rqbit). Итог: `MonoServer-Tizen45.wgt` и
`MonoServer-Tizen45.tpk` в `dist/`.

**На реальном телевизоре Tizen 4/5 пакет не проверялся.** Проверены сборка,
состав пакетов, XML-манифесты, подписи (их нет) и ELF-файлы внутри.

## Что внутри

`MonoServer-Tizen45.wgt` — гибрид, как прежний `MonoServer-Tizen.wgt`:

```
config.xml                    корень WGT (пакет TorrServr1, страница TorrServr1.TorrServer)
tizen-manifest.xml            служба online.torrstream.torrserver, exec MonoServer.dll
bin/MonoServer.dll            .NET-обвязка (TFM tizen40)
res/libmonoserver.so          Rust-сервер (rqbit), armv7 soft-float, glibc 2.17+
res/libtlshelper.so           TLS-помощник для запасного ELF-загрузчика
res/THIRD-PARTY-NOTICES.txt
shared/res/icon.png
res/wgt/                      страница app/* (config.xml, index.html, icon.png)
```

`MonoServer-Tizen45.tpk` — то же самое без страницы `app/`, то есть только служба.

Package `TorrServr1`, служба `online.torrstream.torrserver`, порт **8099** — как
у 1.0.x и Tizen 6+. Поэтому WGT ставится поверх старого C#-пакета и сохраняет
`monoserver.json` и журналы. TPK и WGT имеют один package id: ставить нужно
только один.

## Зачем отдельный хост

На Tizen 6+ `MonoServer-Tizen6.wgt` грузит `libmonoserver.so` обычным `dlopen`.
На Tizen 4/5 UEP не даёт исполнять `.so` из файла (ни из пакета, ни из `data/` —
«failed to map segment»), но разрешает исполняемую **анонимную** память.
Поэтому сделан `rust/tizen40/Program.cs`:

1. `memfd_create` (syscall 385 для ARM EABI; в libc Tizen 4/5 символа
   `memfd_create` нет) → запись всего `.so` → `dlopen("/proc/self/fd/N")`.
   fd остаётся открытым до конца процесса. Это обычный загрузчик glibc,
   TLS делает glibc.
2. `dlopen` файла из пакета — на случай прошивки, где UEP мягче.
3. Свой загрузчик ELF32 ARM в анонимную память (`rust/tizen40/ElfLoader.cs`):
   `mmap` RW, копирование PT_LOAD, релокации, `mprotect` по страницам,
   `__ARM_NR_cacheflush` (syscall `0x0f0002`), вызов `DT_INIT_ARRAY`.

Служба не запускает программы, поэтому `exec.bin`, `fork`, `process.*` в
манифесте не нужны. `monoserver_run(8099, data, flags=1)` вызывается из
отдельного потока.

### Свой TLS вместо `__tls_get_addr`

Готовый `libmonoserver.so` использует TLS только моделью **local-dynamic**:
есть `R_ARM_TLS_DTPMOD32` и `__tls_get_addr`, нет `R_ARM_TLS_TPOFF32`/LE32.
Загрузчик поэтому:

- при `R_ARM_TLS_DTPMOD32` пишет свой номер модуля (1);
- `__tls_get_addr` из библиотеки резолвит не в glibc, а в `res/libtlshelper.so`;
- в helper: `ms_tls_init(template, filesz, memsz, align, module)` и
  `__tls_get_addr`; блок TLS выделяется каждому потоку через `pthread_key`
  и `mmap`, живёт до конца процесса (деструктор не ставится — Rust может сам
  регистрировать TLS-деструкторы через `__cxa_thread_atexit_impl`).

Важно: шаблон TLS — это только первые **PT_TLS p_filesz** байт. Остальное
(`p_memsz - p_filesz`, tbss) обязано быть нулями. В памяти по адресу PT_TLS
может лежать `.data.rel.ro` — копировать `memsz` из образа нельзя. В сборке
2.0.12: `p_filesz=120`, `p_memsz=262576`; helper копирует 120 байт и
остальное оставляет нулевым.

Загрузчик умеет релокации только `{0, 2, 17, 18, 21, 22, 23}`. Сборка
`build-tizen40.py` проверяет типы релокаций и наличие `DT_HASH`, а для helper —
отсутствие `PT_TLS`; если Rust в будущем начнёт генерировать TPOFF32/IRELATIVE,
сборка упадёт с понятной ошибкой. Неизвестные типы загрузчик не пропускает
молча.

`ElfLoader.cs` — свой код (идею маршрута подсказал nuvio-native-legacy, но их
репозиторий GPL-3.0; код оттуда копировать в MIT-проект нельзя).

## Исходники

В worktree `rust-branch` (от `origin/rust`) добавлены:

- `rust/tizen40/Program.cs` — служба-обвязка;
- `rust/tizen40/ElfLoader.cs` — ELF32 ARM загрузчик;
- `rust/tizen40/tlshelper.c` — TLS-помощник;
- `rust/tizen40/MonoServer.csproj`, `tizen-manifest.xml`, `res/`, `shared/res/`;
- `rust/tools/build-tizen40.py` — сборка TPK и (с `--wgt`) WGT;
- правки `.github/workflows/build.yml`, `README.md`, `rust/PORTING.md`.

Патч: `dist/monoserver-tizen45-source.patch` (проверялся `git apply --check` на
чистом `origin/rust`).

## Сборка — обычный путь (Linux / CI)

Нужны Rust с целью `armv7-unknown-linux-gnueabi`, `zig` и `cargo-zigbuild`,
.NET SDK 8+.

```bash
rustup target add armv7-unknown-linux-gnueabi
pip install ziglang cargo-zigbuild
python rust/tools/build.py --tizen-so
python rust/tools/build-tizen40.py --so rust/target/tizen/libmonoserver.so --version 2.0.12 --wgt
```

Результат — `dist/MonoServer-Tizen45.tpk` и `.wgt` (плюс копии с версией в
имени). `build-tizen40.py` без `--zig` берёт `zig` из PATH и сам компилирует
`tlshelper.c`:

```
zig cc -target arm-linux-gnueabi.2.17 -O2 -fPIC -shared -fno-stack-protector \
  -Wl,--hash-style=both -pthread tlshelper.c -o libtlshelper.so
```

В CI (`.github/workflows/build.yml`) добавлен шаг `Tizen 4-5.5` после обычного
Tizen-шага; в Release добавлены `dist/MonoServer-Tizen45.tpk` и `.wgt`.
В текущей сессии изменения не пушились.

## Сборка на Windows без WSL (как это делалось здесь)

В этой среде не было Docker/WSL, а `rustup target add` не мог писать в
`~/.rustup` из-за ограничений на файлы. Поэтому:

1. Rust 1.100.1 (хост `x86_64-pc-windows-gnu`) уже был в `~/.cargo/bin`.
   Цель `armv7-unknown-linux-gnueabi` и `armv7-unknown-linux-musleabihf`
   скачаны отдельно как `rust-std-1.100.1-*.tar.gz` с
   `static.rust-lang.org` и распакованы в
   `_tools/sysroot/lib/rustlib/<target>`. Туда же скопированы из установленного
   toolchain каталоги `x86_64-pc-windows-gnu` и `etc`. `RUSTFLAGS`:
   `--sysroot=<root>/_tools/sysroot`.
2. `CARGO_HOME` скопирован в `_tools/cargo-home` (registry + git), чтобы Cargo
   мог писать. В git-кэш `cash94/rqbit` ветки `monoserver` подтянут нужный
   коммит `4c8a65f2`; без него `--offline` падал на `librqbit`.
3. Для C-зависимостей цели (`aws-lc-sys` и т. п.) нужен `CC`/`AR`:
   - `zig 0.17.1` → `_tools/zig`;
   - `CC_armv7_unknown_linux_gnueabi` — обёртка, вызывающая
     `zig cc -target arm-linux-gnueabi.2.17 ...`;
   - `AR_armv7_unknown_linux_gnueabi` — обёртка `zig ar`.
   cc-rs передаёт `--target=armv7-unknown-linux-gnueabi`, а Zig понимает
   `arm-linux-gnueabi`. Поэтому обёртка `zigcc_arm.py` удаляет такие
   `--target=armv7-unknown-linux*` из аргументов перед вызовом Zig.
   Установка `CC_x86_64_pc_windows_gnu`/`AR_...` тоже нужна.
4. Хостовые build-скрипты на Windows надо линковать. Zig как линкер
   `x86_64-windows-gnu` не нашёл `synchronization`/`msvcrt`-импорт-библиотеки,
   поэтому взят **MinGW-w64 GCC 16.2.0 msvcrt** (WinLibs,
   `winlibs-x86_64-posix-seh-gcc-16.2.0-mingw-w64msvcrt-14.0.0-r2.zip`).
   `CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER` = его `gcc.exe`, и его `bin`
   в PATH. С ним хостовые build-скрипты собрались.
5. Переменные примерно такие (подставить свой `$root`):

```powershell
$root = 'C:\work\MonoServer'
$env:CARGO_HOME = "$root\_tools\cargo-home"
$env:RUSTFLAGS = "--sysroot=$root\_tools\sysroot"
$env:CARGO_TARGET_ARMV7_UNKNOWN_LINUX_GNUEABI_LINKER = "$root\_tools\zigcc-arm.cmd"
$env:CC_armv7_unknown_linux_gnueabi = "$root\_tools\zigcc-arm.cmd"
$env:AR_armv7_unknown_linux_gnueabi = "$root\_tools\zigar.cmd"
$env:CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER = "$root\_tools\mingw\bin\gcc.exe"
$env:CC_x86_64_pc_windows_gnu = "$root\_tools\mingw\bin\gcc.exe"
$env:AR_x86_64_pc_windows_gnu = "$root\_tools\zigar.cmd"
$env:ZIG_GLOBAL_CACHE_DIR = "$root\_tools\zig-cache"
$env:ZIG_LOCAL_CACHE_DIR = "$root\_tools\zig-cache"
$env:Path = "$root\_tools\mingw\bin;$env:USERPROFILE\.cargo\bin;$env:Path"
Set-Location "$root\rust-branch\rust"
cargo build --release --lib --target armv7-unknown-linux-gnueabi --offline
```

`zigcc-arm.cmd` — это `.cmd`, который запускает Python-обёртку; она убирает
`--target=armv7-unknown-linux*` и делает
`zig.exe cc -target arm-linux-gnueabi.2.17 <остальные аргументы>`.
Сокращённо обёртка выглядит так:

```python
import subprocess, sys
ZIG = r'C:\work\MonoServer\_tools\zig\zig.exe'
args = [a for a in sys.argv[1:] if not a.startswith('--target=armv7-unknown-linux')]
sys.exit(subprocess.call([ZIG, 'cc', '-target', 'arm-linux-gnueabi.2.17'] + args))
```

`.cmd`:
`C:\Python314\python.exe C:\work\MonoServer\_tools\zigcc_arm.py %*`
`zigar.cmd` — `zig.exe ar %*`.

Получившийся `.so` лежит в
`rust-branch/rust/target/armv7-unknown-linux-gnueabi/release/libmonoserver.so`.
В этой сессии временные toolchain-каталоги `_tools` после сборки удалены —
для повторной сборки на Windows их нужно создать заново или собирать в CI.

## Сборка самих пакетов

```powershell
$root = 'C:\work\MonoServer'
# --work нужен, если tempfile.mkdtemp() создаёт каталог, недоступный дочерним
# процессам (наблюдалось в DSH sandbox); в обычной системе можно без него.
python rust/tools/build-tizen40.py `
  --so rust/target/armv7-unknown-linux-gnueabi/release/libmonoserver.so `
  --zig "$root\_tools\zig\zig.exe" `
  --version 2.0.12 --out dist --work "$root\_tools\work\tizen40" --wgt
```

Что делает `build-tizen40.py`:

1. компилирует helper (или берёт `--helper`), проверяет helper и серверный `.so`;
2. копирует проект `rust/tizen40` во временный каталог, кладёт
   `res/libmonoserver.so` и `res/libtlshelper.so`;
3. вызывает `tools/build.py:build_tpk` — это `Tizen.NET.Sdk` (`dotnet build -c Release`,
   Tizen-проект `tizen40`), который сам собирает `.tpk`;
4. удаляет из TPK `author-signature.xml`/`signature*.xml` (Tizen.NET.Sdk
   подписывает пакет дефолтными сертификатами — в релиз они не идут) и пишет
   `MonoServer-Tizen45[_версия].tpk`;
5. с `--wgt` вызывает `tools/build.py:build_wgt` с `service=rust/tizen40`:
   добавляет `app/` как `res/wgt/`, подставляет версию, переписывает package
   службы на package страницы (`TorrServr1`) — получаются WGT-файлы.

Итоговые имена: `MonoServer-Tizen45.tpk`, `MonoServer-Tizen45.wgt` и копии
`MonoServer-Tizen45_2.0.12.{tpk,wgt}`.

## Что проверялось

- TPK/WGT: XML-манифесты разбираются; версия 2.0.12; package `TorrServr1`;
  service appid `online.torrstream.torrserver`; `api-version=4.0`; привилегии
  только internet/network.get/appmanager.launch; подписей нет; список файлов
  соответствует ожидаемому.
- `libmonoserver.so`: ELF32 ARM ET_DYN, `e_flags=0x5000200` (soft-float),
  `PT_TLS` есть, `DT_HASH` есть, NEEDED `libc/libm/libpthread/libdl/ld-linux`;
  максимальная требуемая версия glibc — `GLIBC_2.17`; релокации только
  `{23,17,21,22}` (REL-таблицы), `__tls_get_addr` импортируется,
  `monoserver_run/stop` экспортируются.
- `libtlshelper.so`: ELF32 ARM, `PT_TLS` нет, `DT_HASH` есть, релокации только
  JUMP_SLOT, экспорты `ms_tls_init` и `__tls_get_addr`.
- `dotnet build` для `rust/tizen40`: TPK собрался (предупреждения NU1900 про
  недоступный индекс nuget.org безвредны).
- Патч исходников: `git apply --check` на чистом `origin/rust` проходит.

## Установка и диагностика на ТВ

- WGT — Apps2Samsung → «Custom WGT», или Tizen Studio с сертификатом под DUID:
  `tizen package -t wgt -s <профиль> -- MonoServer-Tizen45.wgt` →
  `tizen install -n MonoServer-Tizen45.wgt -t <устройство>`.
- TPK — подписать Tizen Studio (`tizen package -t tpk -s <профиль> -- MonoServer-Tizen45.tpk`)
  и поставить `tizen install ...`; у TPK нет значка в меню, служба стартует
  `on-boot` или её запускает TorrStream/страница по appid.
- Проверка: `http://<IP_ТВ>:8099/version` и `http://<IP_ТВ>:8099/`.
- Если `.so` не загрузилась, `Program.cs` не падает молча: поднимает
  fallback-HTTP на 8099 и отдаёт **503** с текстом ошибки и всеми попытками
  (`memfd`, файл, `elf-loader`), пишет то же в
  `<data>/monoserver-tizen40.log`, показывает toast, название шага пишет в
  Tizen.Log. Если прилетел такой текст — прежде всего смотреть, на каком шаге
  остановилось.

## Подводные камни, которые уже пойманы

- **csproj/XML**: в `.csproj` комментарий не должен содержать `--` (сборка
  падает MSB4025).
- **PowerShell 5.1 и UTF-8**: `Get-Content`/`Set-Content` без `-Encoding`
  портят кириллицу в исходниках; для правок использовать инструменты с UTF-8.
  `>` в PowerShell пишет UTF-16 — патч `git diff` через `>` непригоден для
  `git apply`; писать через `cmd /c "... > file"` или Python.
- **`tempfile.mkdtemp()` и sandbox**: созданный этим каталог может быть
  недоступен дочерним процессам (в этой среде — AccessDenied для Zig/Dotnet).
  Помогал `--work` с каталогом, созданным `New-Item -ItemType Directory`.
- **cc-rs + Zig**: `aws-lc-sys` передаёт `--target=armv7-unknown-linux-gnueabi`;
  Zig его не понимает, нужна обёртка, переписывающая на `arm-linux-gnueabi`.
- **host link на Windows**: без MinGW GCC сборка build-скриптов падает
  (`synchronization`, `msvcrt`, `libpthread.a` не найдены); нужен MinGW-w64 GCC
  (msvcrt), одного Zig недостаточно.
- **LTO/`strip`**: release-профиль Rust-библиотеки задан в `Cargo.toml`;
  `PT_TLS` и динамические символы при этом сохраняются, но проверять
  `__tls_get_addr`/релокации надо после сборки.
- **helper и TLS**: helper нельзя компилировать с TLS/`-fstack-protector`;
  сборка проверяет отсутствие `PT_TLS`. В `__tls_get_addr` нельзя копировать
  `memsz` из образа (см. выше про `p_filesz`).
- **Не путать с nuvio**: их загрузчик не поддерживает TLS компилятора, поэтому
  они собирают отдельную `.so` без TLS. Наш сервер — Rust с TLS, поэтому взят
  другой путь: helper для `__tls_get_addr` и поддержка `R_ARM_TLS_DTPMOD32`.

## Что осталось сделать

1. Проверить на реальном Tizen 4.0/5.5: WGT → reboot → `http://<IP>:8099/version`.
2. Если memfd работает — запасной ELF-загрузчик не участвует; если нет —
   прислать текст 503/`monoserver-tizen40.log`, по нему править `ElfLoader.cs`.
3. При обновлении Rust проверить, что `build-tizen40.py` не упал на типах
   релокаций; если появились TPOFF32/IRELATIVE — расширять загрузчик или
   искать другой маршрут.
4. Собрать/запушить ветку с изменениями (сейчас они в worktree и патче, не
   запушены); CI после пуша соберёт `MonoServer-Tizen45.{tpk,wgt}` сам.
