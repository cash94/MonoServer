# MonoServer на Rust — перенос

Цель: тот же MonoServer (API TorrServer MatriX, веб-интерфейс, учётные записи),
но на движке **rqbit** вместо MonoTorrent: памяти меньше, старт и перемотки быстрее.
Движок — форк [cash94/rqbit](https://github.com/cash94/rqbit), ветка `monoserver`
(от zond/rqbit: `piece_reclaim`, `drop_pieces`, `FileStreamOptions`).

Сборка (Linux, нужен Rust 1.85+):

    cd rust && cargo build --release
    ./target/release/MonoServer 8090 ./data      # ПОРТ КАТАЛОГ_ДАННЫХ, как у C#-версии

Веб-интерфейс встраивается из `service/web` (`include_str!`), отдельных файлов не нужно.

## Этапы

### 1. Движок — готово

- [x] Кэш в памяти `cache.rs`: «Размер кэша» на торрент, блоками по 256 КБ, а не целыми
      кусками — расход не зависит от размера куска (`ManagedTorrent::forget_chunks` в
      форке забывает часть куска). Вытеснение как у PieceStore — свободные, затем окна
      второстепенных читателей, давние раньше свежих; окно главного читателя и места под
      позициями не трогаются; начало и конец смотрящегося файла (по 8 МБ) — сверх лимита
      (pinned)
- [x] Окно главного читателя по ReaderReadAHead в байтах, у прочих — 4 МБ от позиции
      (`FileStream::set_lookahead` в форке, без переоткрытия потока). Без ResponsiveMode
      и после первого битого куска окна и вытеснение — целыми кусками, как раньше
- [x] Только окна потоков — без фоновой докачки всего торрента (`stream_only` в форке)
- [x] Предзагрузка по PreloadCache: начало + конец 8 МБ, уступает плееру через 10 с,
      торрент держится 120 с после неё, стоп через 3 мин без прогресса
- [x] Закрытие по простою (TorrentDisconnectTimeout; без метаданных — 3 мин)
- [x] Призрак читателя 15 с после запроса, отданного до конца (1.0.39)
- [x] Память после закрытия: кэш торрента сразу, malloc_trim через 10 и 120 с
- [x] Ретрекеры (RetrackersMode = 1) + список ngosang (trackers_best_ip.txt, GitHub)
- [x] Порядок файлов как у TorrServer (FileOrder), id с 1, заполнители BEP 47 в списке
- [x] AviFix (Samsung, XviD/DivX → MP4V)
- [x] db.json, settings.json, cache/metadata/<hash>.torrent — те же файлы, что у C#
- [x] DHT с сохранением узлов (dht.json) — холодный старт быстрее
- [ ] MSE/PE (шифрование пиров) — PR ikatson/rqbit#633, перенести в форк

### 2. API TorrServer MatriX — готово

- [x] /echo /version /torrents (add get set rem drop wipe list) /stream (play stat m3u preload save)
      /play /cache /settings (get set def) /download /viewed /shutdown /log
- [x] Range (в т. ч. `bytes=-N`), 416, HEAD, CORS (Private-Network), keep-alive,
      `transferMode.dlna.org`, X-MonoServer
- [x] Сравнение с C# 1.0.39: `tools/compare_api.py` — совпадает всё, кроме намеренного (ниже)

### 3. Учётные записи и админка — готово

- [x] Роли, ключи, Basic (кэш 10 мин), Bearer, ?token, cookie ms_session, local.key,
      код первого входа (журнал + setup-code.txt), 10 неверных за 10 мин — 429
- [x] Свой список торрентов у каждого пользователя поверх общего движка, «открытые без
      базы», owners в списке админа, сверка db.json со списками при запуске
- [x] Трафик (HTTP по пользователям, BitTorrent из счётчиков сессии rqbit), домашняя сеть
      без входа, блокировка адресов (blocked-ips.txt), мастер/узлы (302 с подписью
      HMAC-SHA256, опрос /api/node/status), журнал запросов и сводка сканеров
- [x] Все /api/* (info login logout setup setup/code me node/status users traffic streams
      access master torrents blocklist)
- [x] Журнал в файле: log/current.log, previous.log, /log?prev, «прошлый запуск оборвался»
- [x] Хранилище monoserver.json (формат JsonAccountsStore, .bak) + разовый импорт из
      LiteDB monoserver.db (`litedb.rs`: страницы, BSON, журнал -log.db; файл не трогается)
- [x] Сверка с C# 1.0.39: `tools/compare_auth.py` — 76 проверок, различий 0; импорт настоящей
      monoserver.db — пароли C# подходят (PBKDF2-SHA1 20000); Rust-мастер → C#-узел — подпись принята

### 4. Сборки

- [x] `tools/build.py` (Linux, zig + cargo-zigbuild): Linux glibc 2.17+ и musl для x64/arm64/armv7
      (имена архивов прежние + linux-arm, linux-musl-arm), Windows x64/arm64 (`windows-gnu`/`gnullvm`),
      Android arm64-v8a/armeabi-v7a (NDK; программа в jniLibs как libmonoserver.so — вместо Mono
      из Termux), libmonoserver.so для Tizen (armv7 soft-float, glibc 2.17)
- [x] Tizen 6+ — `MonoServer-Tizen6+.wgt` (`tizen/`, `tools/build-tizen.py`, гибрид как у
      C#-версии): .NET-служба грузит libmonoserver.so dlopen'ом (`src/ffi.rs`), не вышло —
      запускает статическую программу armv7 дочерним процессом. **На ТВ 6+ не проверено.**
      Tizen 5.5 не даёт ни dlopen файла, ни exec — для него теперь Tizen45 (ниже).
- [x] Tizen 4.0–5.5 — `MonoServer-Tizen4-5.5.tpk` / `.wgt` (`tizen40/`, `tools/build-tizen40.py`):
      та же Rust-служба, `libmonoserver.so` в анонимной памяти — memfd_create (syscall 385) +
      dlopen(`/proc/self/fd/N`), запасной путь — свой ELF-загрузчик + `tlshelper.c` вместо
      `__tls_get_addr` (блок TLS на поток через pthread_key). exec.bin/fork не нужны.
      **На реальном ТВ 4/5 не проверено.** C# `MonoServer-Tizen.wgt` остаётся для отката.
- [x] ASUSTOR — прежний `tools/build-asustor.py` из архивов Linux
- [x] CI `.github/workflows/build.yml` по тегу, предрелиз при дефисе (v2.0.0-beta1)
- [ ] Проверить на ТВ (5.5, 6+, 9), Android, Windows

## Отличия от C#-версии (намеренные)

- **ConnectionsLimit → лимит пиров rqbit ×4 (64…512).** В лимит rqbit входят и
  подключающиеся, у TorrServer — только установленные соединения. С лимитом 25 на VPS:
  первый байт 0,55 с и 12 МБ/с подряд; со 128 — 0,08 с и 60 МБ/с.
  `MS_PEER_LIMIT` в окружении задаёт число напрямую (для замеров).
- **ResponsiveMode (включён по умолчанию):** плеер получает блоки по 16 КБ, как только они
  пришли, не дожидаясь проверки всего куска. После первого куска, не прошедшего проверку,
  раздача до закрытия отдаёт только проверенное. Выключено — только проверенное всегда.
  Кусок, в середину которого перемотали, целиком не докачивается и не проверяется.
- **/cache → Diag:** вместо счётчиков MonoTorrent (PeerRotation, HolePunch, Guard…) —
  `Peers` из rqbit (queued, connecting, live, tcp, utp, seeders, seen, dead…) и `State`.
- **/version:** engine «rqbit 9.1.0», runtime «Rust»; gc_mb = память кэша, gc_count — нули.
- **Нет:** веб-сидов из magnet (rqbit их не качает), сохранённых пиров (SavedPeers),
  повторных анонсов при нехватке пиров (Boost), uTP поверх общего с DHT сокета,
  своих PEX, uTP и пробивки NAT (BEP 55) — всё это в rqbit (ветка monoserver).
- **База пользователей — monoserver.json на всех платформах** (как на Tizen), не LiteDB.
  monoserver.db при первом запуске переносится и остаётся на месте (откат на 1.0.x возможен).
- **/api/setup/code** (код первого входа странице приложения) — при
  `MONOSERVER_LOCAL_SETUP_CODE=1` в окружении, как сборка для Tizen.
- **Нет:** RequestGuard (заплатка MonoTorrent), предела в 64 соединения, сторожа нити приёма.
- **Tizen — три варианта:** 6+ — Rust (MonoServer-Tizen6+.wgt); 4.0–5.5 — та же Rust-служба
  в анонимной памяти (MonoServer-Tizen4-5.5.tpk / .wgt); C# 1.0.x (MonoServer-Tizen.wgt) —
  откат и старые сборки. Package TorrServr1 и appid `online.torrstream.torrserver` одни
  и те же — ставятся поверх друг друга.
- **Заголовки** — в виде Title-Case (hyper): `X-Monoserver`, `Transfermode.dlna.org`;
  у 204 нет `Content-Length: 0`. Имена заголовков в HTTP регистронезависимы.

## Замеры (VPS, свежий процесс, кэш 64 МБ)

`~/rs-bench/bench.py` (движок `ms2`): magnet Ubuntu 24.04.5.1 и Debian 13, метаданные,
первый байт, 3 перемотки, 150 МБ подряд.

| | MonoServer 1.0.39 (C#) | MonoServer 2.0 (Rust) |
|---|---|---|
| Память в простое | 66 МБ | 14 МБ |
| Пик при просмотре | 183–216 МБ | 122–131 МБ |
| После закрытия | 113–145 МБ | 13–31 МБ |
| Первый байт | 0,27–1,8 с | 0,11–0,27 с |
| Перемотка (первый байт) | 0,07–0,56 с | 0,04–0,15 с |
| Подряд | 38–53 МБ/с | 69–143 МБ/с |
| ЦП за прогон | 11–15 с | 3,2–3,9 с |

Нагрузочный A/B (`~/ms-test/load_test.py`, 5 раздач, перемотки на 50 и 85 %, 200 МБ
просмотра): без остановок у обоих; на редких раздачах (Ubuntu 14.04/16.04, 1–3 пира)
C# список файлов 28–60 с или не дождался, Rust — 2,4–2,8 с и досмотрел; на живых
полный старт 0,3–0,7 с против 1,5–3,4 с.

Предзагрузка как у Lampa (`~/ms-test/lampa_preload.py`, локальный рой) — 32 МБ за 15 с,
stat «Torrent preload» → «Torrent working». Призрак (`linger_test.py`): в паузах между
запросами читатель не пропадал ни разу.

## Тесты на VPS

Только тестовые порты 18190/18191 (рабочий 18090 не трогать). `~/ms-rust`:
исходники, `restart.sh [both]` (Rust на 18191, с `both` — C# 1.0.39 на 18190),
`compare_api.py`, `linger_test.py`.
