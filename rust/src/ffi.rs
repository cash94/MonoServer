// Вход для службы, которой нельзя запускать программы (Tizen: .NET-служба
// грузит libmonoserver.so через dlopen и зовёт отсюда):
//   monoserver_run(port, data_dir, flags) — служба целиком, возвращается после
//     monoserver_stop (код выхода: 0, 1 — порт занят, 2 — неверные аргументы,
//     3 — паника); звать на своей нити;
//   monoserver_stop() — остановить (из любой нити).
// flags: 1 — код первого входа странице приложения (/api/setup/code)
use std::ffi::{c_char, CStr};
use std::path::PathBuf;
use std::sync::Mutex;

static STOP: Mutex<Option<tokio::sync::oneshot::Sender<()>>> = Mutex::new(None);

#[no_mangle]
pub extern "C" fn monoserver_run(port: u16, data_dir: *const c_char, flags: u32) -> i32 {
    if data_dir.is_null() {
        return 2;
    }
    let data = match unsafe { CStr::from_ptr(data_dir) }.to_str() {
        Ok(s) => PathBuf::from(s),
        Err(_) => return 2,
    };
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    *STOP.lock().unwrap_or_else(|e| e.into_inner()) = Some(tx);
    let code = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_name("monoserver").build().expect("tokio");
        let code = rt.block_on(crate::run(port, data, flags & 1 != 0, async move {
            let _ = rx.await;
        }));
        // Нити движка, что ещё не закончили, — не ждать: служба закрывается
        rt.shutdown_timeout(std::time::Duration::from_secs(2));
        code
    }))
    .unwrap_or(3);
    STOP.lock().unwrap_or_else(|e| e.into_inner()).take();
    code
}

#[no_mangle]
pub extern "C" fn monoserver_stop() {
    if let Some(tx) = STOP.lock().unwrap_or_else(|e| e.into_inner()).take() {
        let _ = tx.send(());
    }
}
