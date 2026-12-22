// Вход для службы, которой нельзя запускать программы (Tizen: .NET-служба
// грузит libmonoserver.so через dlopen и зовёт отсюда):
//   monoserver_run(port, data_dir, flags) — служба целиком, возвращается после
//     monoserver_stop (код выхода: 0, 1 — порт занят, 2 — неверные аргументы,
//     3 — паника, 4 — ошибка инициализации HTTP-клиента); звать на своей нити;
//   monoserver_stop() — остановить (из любой нити).
// flags: 1 — код первого входа странице приложения (/api/setup/code),
// 2 — журнал запуска диагностического пакета Tizen без ELF TLS.
use std::ffi::{c_char, CStr};
use std::path::PathBuf;
use std::sync::Mutex;

static STOP: Mutex<Option<tokio::sync::oneshot::Sender<()>>> = Mutex::new(None);

pub(crate) struct StartupTrace(i32);

impl StartupTrace {
    pub(crate) const fn disabled() -> Self { Self(-1) }

    fn open(data_dir: *const c_char, flags: u32) -> Self {
        // Запись первых шагов через libc: Rust std и runtime ещё могут быть
        // не инициализированы. Журнал читает .NET-хост после аварии процесса.
        #[cfg(all(target_os = "linux", target_arch = "arm"))]
        if flags & 2 != 0 && !data_dir.is_null() {
            unsafe {
                let dir = libc::open(data_dir, libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC);
                if dir >= 0 {
                    let fd = libc::openat(dir, c"monoserver-tizen40-diag-notls.pending".as_ptr(),
                        libc::O_WRONLY | libc::O_APPEND | libc::O_CREAT | libc::O_CLOEXEC, 0o600);
                    libc::close(dir);
                    return Self(fd);
                }
            }
        }
        let _ = (data_dir, flags);
        Self::disabled()
    }

    pub(crate) fn mark(&self, line: &[u8]) {
        #[cfg(all(target_os = "linux", target_arch = "arm"))]
        if self.0 >= 0 {
            unsafe { libc::write(self.0, line.as_ptr().cast(), line.len()); }
        }
        let _ = (self.0, line);
    }

    pub(crate) fn duplicate(&self) -> Self {
        #[cfg(all(target_os = "linux", target_arch = "arm"))]
        if self.0 >= 0 { return Self(unsafe { libc::dup(self.0) }); }
        Self::disabled()
    }

    pub(crate) fn mark_panic(&self, info: &std::panic::PanicHookInfo<'_>) {
        if self.0 < 0 { return; }
        self.mark(b"Rust panic: ");
        if let Some(text) = info.payload().downcast_ref::<&str>() {
            self.mark(text.as_bytes());
        } else if let Some(text) = info.payload().downcast_ref::<String>() {
            self.mark(text.as_bytes());
        }
        self.mark(b"\n");
        if let Some(location) = info.location() {
            self.mark(format!("Rust panic location: {location}\n").as_bytes());
        }
    }
}

impl Drop for StartupTrace {
    fn drop(&mut self) {
        #[cfg(all(target_os = "linux", target_arch = "arm"))]
        if self.0 >= 0 { unsafe { libc::close(self.0); } }
    }
}

#[no_mangle]
pub extern "C" fn monoserver_run(port: u16, data_dir: *const c_char, flags: u32) -> i32 {
    if data_dir.is_null() {
        return 2;
    }
    let trace = StartupTrace::open(data_dir, flags);
    trace.mark(b"Rust: monoserver_run entered\n");
    let data = match unsafe { CStr::from_ptr(data_dir) }.to_str() {
        Ok(s) => PathBuf::from(s),
        Err(_) => return 2,
    };
    trace.mark(b"Rust: data path ok; oneshot begin\n");
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    trace.mark(b"Rust: oneshot ok; STOP lock begin\n");
    *STOP.lock().unwrap_or_else(|e| e.into_inner()) = Some(tx);
    trace.mark(b"Rust: STOP lock ok; catch_unwind begin\n");
    let code = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        trace.mark(b"Rust: tokio runtime build begin\n");
        let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_name("monoserver").build().expect("tokio");
        trace.mark(b"Rust: tokio runtime ok; block_on begin\n");
        let code = rt.block_on(crate::run_with_trace(port, data, flags & 1 != 0, async move {
            let _ = rx.await;
        }, &trace));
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
