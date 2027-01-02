// MonoServer на Rust: API TorrServer MatriX, движок rqbit, кэш в памяти.
// Библиотека: программа (main.rs) и libmonoserver.so для служб, которым нельзя
// запускать программы (Tizen: .NET-служба грузит её в свой процесс, ffi.rs).
mod accounts;
mod auth;
mod avi;
mod balancer;
mod blocklist;
mod cache;
mod engine;
mod ffi;
mod file_order;
mod http;
mod json;
mod litedb;
mod log;
mod logfile;
mod net;
mod poster;
mod settings;
mod trackers;
mod views;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

pub const DEFAULT_PORT: u16 = 8099;

/// Нити службы: две, сколько бы ни было ядер. Замер (25 пиров, 8 ядер): скорость и
/// перемотка те же, что на восьми, а памяти после закрытия торрента вдвое меньше
/// (17 МБ вместо 33) и процессора на гигабайт — на шестую часть меньше
pub fn runtime() -> std::io::Result<tokio::runtime::Runtime> {
    let workers = std::thread::available_parallelism().map_or(1, |n| n.get()).min(2);
    tokio::runtime::Builder::new_multi_thread().worker_threads(workers).enable_all().thread_name("monoserver").build()
}

/// Служба целиком до `stop`; код выхода (1 — порт занят)
pub async fn run(port: u16, data: PathBuf, local_setup_code: bool, stop: impl std::future::Future<Output = ()>) -> i32 {
    run_with_trace(port, data, local_setup_code, stop, &ffi::StartupTrace::disabled()).await
}

async fn run_with_trace(port: u16, data: PathBuf, local_setup_code: bool,
                        stop: impl std::future::Future<Output = ()>, trace: &ffi::StartupTrace) -> i32 {
    trace.mark(b"Rust: async run entered; mallopt begin\n");
    tune_malloc();
    trace.mark(b"Rust: mallopt ok; log init begin\n");
    let log = log::Log::new();
    if let Err(e) = std::fs::create_dir_all(&data) {
        log.add(&format!("каталог данных {}: {}", data.display(), e));
    }
    // Файл — первым: если служба упадёт на старте, причина останется в previous.log
    let file = logfile::LogFile::new(&data);
    log.set_file(file.clone());
    std::panic::set_hook(Box::new({
        let log = log.clone();
        let file = file.clone();
        let panic_trace = trace.duplicate();
        move |p| {
            panic_trace.mark_panic(p);
            log.add(&format!("необработанная ошибка: {}", p));
            file.flush();
        }
    }));
    log.add(&format!("MonoServer {} (rqbit), данные {}", engine::SERVICE_VERSION, data.display()));
    match (file.previous_run, file.previous_last.as_deref().unwrap_or("?")) {
        (Some("crashed"), last) => log.add(&format!("прошлый запуск упал (последняя запись {}) — журнал: /log?prev", last)),
        (Some("killed"), last) => log.add(&format!(
            "прошлый запуск оборвался без остановки (последняя запись {}): процесс закрыла система — нехватка памяти, сторож — или пропало питание; журнал: /log?prev",
            last
        )),
        _ => {}
    }
    trace.mark(b"Rust: log ok; engine init begin\n");
    let engine = match engine::Engine::new(data.clone(), log.clone(), trace) {
        Ok(engine) => engine,
        Err(e) => {
            let message = format!("HTTP client initialization failed: {e:?}");
            trace.mark(message.as_bytes());
            trace.mark(b"\n");
            log.add(&message);
            file.flush();
            return 4;
        }
    };
    trace.mark(b"Rust: engine init ok; accounts init begin\n");
    let accounts = accounts::Accounts::new(data.clone(), log.clone());
    // HTTP — первым: занят порт — движок и не нужен, и базу второй экземпляр не трогает
    let local_key = accounts::random_hex(16);
    let api = http::Http::new(engine.clone(), accounts.clone(), port, local_key.clone(), &data, local_setup_code);
    trace.mark(b"Rust: HTTP bind begin\n");
    let listener = match api.bind().await {
        Ok(l) => l,
        Err(e) => {
            log.add(&format!("HTTP не запустился (порт {} занят?): {}", port, e));
            file.flush();
            return 1;
        }
    };
    let server = tokio::spawn(api.clone().serve(listener));
    trace.mark(b"Rust: HTTP launched\n");
    // Ключ приложения на этом же устройстве: файл в данных службы, читает только владелец данных
    if let Err(e) = std::fs::write(data.join("local.key"), &local_key) {
        log.add(&format!("local.key: {}", e));
    }
    trace.mark(b"Rust: torrent engine start begin\n");
    engine.start().await;
    trace.mark(b"Rust: torrent engine start returned\n");
    if let Some(e) = engine.start_error() {
        api.problem(&format!("торрент-движок: {}", e));
    }
    accounts.load();
    reconcile(&engine, &accounts, &log);
    // Трафик BitTorrent — в статистику раз в 10 с
    {
        let (engine, accounts) = (engine.clone(), accounts.clone());
        tokio::spawn(async move {
            let mut seen = (0i64, 0i64);
            loop {
                tokio::time::sleep(Duration::from_secs(10)).await;
                let now = engine.bt_totals();
                accounts.add_bt(now.0 - seen.0, now.1 - seen.1);
                seen = now;
            }
        });
    }
    // Память процесса — в журнал, когда заметно меняется (и раз в 10 минут)
    {
        let (engine, log) = (engine.clone(), log.clone());
        tokio::spawn(async move {
            let (mut logged, mut logged_at) = (-1000i64, std::time::Instant::now());
            loop {
                tokio::time::sleep(Duration::from_secs(30)).await;
                let rss = engine::process_memory().0;
                if rss < 0 || ((rss - logged).abs() < 16 && logged_at.elapsed() < Duration::from_secs(600)) {
                    continue;
                }
                logged = rss;
                logged_at = std::time::Instant::now();
                log.add(&format!("память: процесс {} МБ, торрентов открыто {}{}", rss, engine.open_count(), engine::heap_info()));
            }
        });
    }
    let problems = api.problems();
    log.add(&format!("служба готова{}", problems.map(|p| format!(" с ошибками: {}", p)).unwrap_or_default()));
    trace.mark(b"Rust: ready\n");
    stop.await;
    server.abort();
    log.add("остановка");
    engine.stop_all().await;
    accounts.close();
    // Последней строкой: по ней следующий запуск поймёт, что этот не оборвался
    log.add(logfile::STOP_LINE);
    file.flush();
    0
}

// glibc: буферы кусков (у раздач фильмов 4–16 МБ) — всегда через mmap. Иначе порог mmap
// после первого освобождения сам растёт до размера куска, куски ложатся в арены, и после
// закрытия торрента сотни МБ остаются свободными внутри арен (malloc_trim отдаёт не всё):
// на VPS 220 МБ при занятых 3 МБ. Арена — одна: нитей две, мешать друг другу им негде,
// а свободное в каждой арене — память, которую не отдать
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn tune_malloc() {
    unsafe {
        libc::mallopt(libc::M_MMAP_THRESHOLD, 256 * 1024);
        libc::mallopt(libc::M_ARENA_MAX, 1);
    }
}
#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn tune_malloc() {}

// Базы движка и пользователей — заодно: торрент в db.json, но ни у кого в списке
// (прежние версии, одна база на всех) — admin; в списке пользователя, но не в
// db.json — вернуть
fn reconcile(engine: &Arc<engine::Engine>, accounts: &Arc<accounts::Accounts>, log: &log::Log) {
    let owners = accounts.owners_all();
    let mut adopted = 0;
    for h in engine.list() {
        let Some((in_db, data)) = engine.with(&h, |e| (e.in_db, e.data.clone())) else { continue };
        if !in_db || owners.contains_key(&h) {
            continue;
        }
        if let Some(info) = engine.info(&h) {
            let (title, category, tmdb, seasons) = (info.title.clone(), info.category.clone(), info.tmdb_id, info.seasons.clone());
            accounts.keep(accounts::ADMIN, &info, Some(&title), Some(&data), Some(&category), tmdb, Some(seasons));
            adopted += 1;
        }
    }
    if adopted > 0 {
        log.add(&format!("торренты из общей базы — в список admin: {}", adopted));
    }
    for u in accounts.logins() {
        for t in accounts.own_list(&u) {
            if !engine.with(&t.hash, |e| e.in_db).unwrap_or(false) {
                engine.remember(&t);
            }
        }
    }
}
