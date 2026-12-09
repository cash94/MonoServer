// MonoServer на Rust: API TorrServer MatriX, движок rqbit, кэш в памяти.
// Запуск: MonoServer ПОРТ КАТАЛОГ_ДАННЫХ (как pc/Main.cs)
mod avi;
mod cache;
mod engine;
mod file_order;
mod http;
mod json;
mod log;
mod net;
mod poster;
mod settings;
mod trackers;

use std::path::PathBuf;

pub const DEFAULT_PORT: u16 = 8090;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let port: u16 = args.get(1).and_then(|p| p.parse().ok()).unwrap_or(DEFAULT_PORT);
    let data = args.get(2).map(PathBuf::from).unwrap_or_else(|| std::env::temp_dir().join("torrstream-torrserver"));
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_name("monoserver").build().expect("tokio");
    rt.block_on(run(port, data));
}

async fn run(port: u16, data: PathBuf) {
    let log = log::Log::new();
    if let Err(e) = std::fs::create_dir_all(&data) {
        log.add(&format!("каталог данных {}: {}", data.display(), e));
    }
    log.add(&format!("MonoServer {} (rqbit), данные {}", engine::SERVICE_VERSION, data.display()));
    let engine = engine::Engine::new(data, log.clone());
    engine.start().await;
    let api = http::Http::new(engine.clone(), port);
    let server = tokio::spawn(api.serve());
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
    tokio::select! {
        r = server => {
            if let Ok(Err(e)) = r {
                log.add(&format!("HTTP не запустился: {:#}", e));
            }
        }
        _ = stop => {}
    }
    log.add("остановка");
    engine.stop_all().await;
    log.add("служба остановлена");
}
