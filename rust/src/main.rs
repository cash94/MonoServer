// MonoServer на Rust: API TorrServer MatriX, движок rqbit, кэш в памяти.
// Запуск: MonoServer ПОРТ КАТАЛОГ_ДАННЫХ (как pc/Main.cs).
// MONOSERVER_LOCAL_SETUP_CODE=1 — отдавать код первого входа странице приложения
// на этом устройстве (/api/setup/code, как сборка для Tizen)
mod accounts;
mod auth;
mod avi;
mod balancer;
mod blocklist;
mod cache;
mod engine;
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

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

pub const DEFAULT_PORT: u16 = 8090;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let port: u16 = args.get(1).and_then(|p| p.parse().ok()).unwrap_or(DEFAULT_PORT);
    let data = args.get(2).map(PathBuf::from).unwrap_or_else(|| std::env::temp_dir().join("torrstream-torrserver"));
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_name("monoserver").build().expect("tokio");
    let code = rt.block_on(run(port, data));
    std::process::exit(code);
}

async fn run(port: u16, data: PathBuf) -> i32 {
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
        move |p| {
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
    let engine = engine::Engine::new(data.clone(), log.clone());
    let accounts = accounts::Accounts::new(data.clone(), log.clone());
    // HTTP — первым: занят порт — движок и не нужен, и базу второй экземпляр не трогает
    let local_key = accounts::random_hex(16);
    let local_setup_code = std::env::var("MONOSERVER_LOCAL_SETUP_CODE").is_ok_and(|v| v == "1");
    let api = http::Http::new(engine.clone(), accounts.clone(), port, local_key.clone(), &data, local_setup_code);
    let listener = match api.bind().await {
        Ok(l) => l,
        Err(e) => {
            log.add(&format!("HTTP не запустился (порт {} занят?): {}", port, e));
            file.flush();
            return 1;
        }
    };
    let server = tokio::spawn(api.clone().serve(listener));
    // Ключ приложения на этом же устройстве: файл в данных службы, читает только владелец данных
    if let Err(e) = std::fs::write(data.join("local.key"), &local_key) {
        log.add(&format!("local.key: {}", e));
    }
    engine.start().await;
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
                log.add(&format!("память: процесс {} МБ, торрентов открыто {}", rss, engine.open_count()));
            }
        });
    }
    let problems = api.problems();
    log.add(&format!("служба готова{}", problems.map(|p| format!(" с ошибками: {}", p)).unwrap_or_default()));
    let stop = async {
        #[cfg(unix)]
        {
            let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("SIGTERM");
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
    };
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
