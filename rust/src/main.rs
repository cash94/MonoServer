// MonoServer на Rust: API TorrServer MatriX, движок rqbit, кэш в памяти.
// Запуск: MonoServer ПОРТ КАТАЛОГ_ДАННЫХ (как pc/Main.cs).
// MONOSERVER_LOCAL_SETUP_CODE=1 — отдавать код первого входа странице приложения
// на этом устройстве (/api/setup/code, как сборка для Tizen)
use std::path::PathBuf;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let port: u16 = args.get(1).and_then(|p| p.parse().ok()).unwrap_or(monoserver::DEFAULT_PORT);
    let data = args.get(2).map(PathBuf::from).unwrap_or_else(|| std::env::temp_dir().join("torrstream-torrserver"));
    let local_setup_code = std::env::var("MONOSERVER_LOCAL_SETUP_CODE").is_ok_and(|v| v == "1");
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_name("monoserver").build().expect("tokio");
    let code = rt.block_on(monoserver::run(port, data, local_setup_code, stop()));
    std::process::exit(code);
}

async fn stop() {
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("SIGTERM");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
            _ = stdin_stop() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

// Android (ServerService): остановка — строка «stop» или конец stdin, как у службы
// 1.0.x под Mono: процесс приложения убит — служба не остаётся с занятым портом
#[cfg(target_os = "android")]
async fn stdin_stop() {
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    std::thread::spawn(move || {
        use std::io::BufRead;
        for line in std::io::stdin().lock().lines() {
            match line {
                Ok(l) if l.trim() != "stop" => continue,
                _ => break,
            }
        }
        let _ = tx.send(());
    });
    let _ = rx.await;
}

#[cfg(all(unix, not(target_os = "android")))]
async fn stdin_stop() {
    std::future::pending::<()>().await
}
