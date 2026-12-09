// Журнал службы в файле (LogFile.cs) — переживает падение и перезапуск. В
// каталоге данных, log/: current.log (+ current.1.log, когда перевалил за 1 МБ)
// — этот запуск; previous.log (+ previous.1.log) — прошлый, отдаёт GET /log?prev.
// Пишет пачкой раз в 2 с; при остановке — сразу.
use crate::log;
use parking_lot::Mutex;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

const MAX_BYTES: u64 = 1 << 20;
/// Последняя строка штатной остановки — по ней видно, что прошлый запуск не оборвался
pub const STOP_LINE: &str = "служба остановлена";

pub struct LogFile {
    current: PathBuf,
    current_old: PathBuf,
    previous: PathBuf,
    previous_old: PathBuf,
    pending: Mutex<String>,
    write: Mutex<()>,
    broken: bool,
    /// Чем кончился прошлый запуск: None — журнала нет, stopped, crashed, killed
    pub previous_run: Option<&'static str>,
    /// Время последней строки прошлого запуска
    pub previous_last: Option<String>,
}

fn replace(from: &Path, to: &Path) -> std::io::Result<()> {
    if to.exists() {
        std::fs::remove_file(to)?;
    }
    if from.exists() {
        std::fs::rename(from, to)?;
    }
    Ok(())
}

impl LogFile {
    pub fn new(data_dir: &Path) -> Arc<LogFile> {
        let dir = data_dir.join("log");
        let mut f = LogFile {
            current: dir.join("current.log"),
            current_old: dir.join("current.1.log"),
            previous: dir.join("previous.log"),
            previous_old: dir.join("previous.1.log"),
            pending: Mutex::new(String::new()),
            write: Mutex::new(()),
            broken: false,
            previous_run: None,
            previous_last: None,
        };
        // Этот запуск начинается — журнал прошлого в previous
        let ok = std::fs::create_dir_all(&dir).is_ok() && replace(&f.current, &f.previous).is_ok() && replace(&f.current_old, &f.previous_old).is_ok();
        if ok {
            f.inspect();
        } else {
            f.broken = true;
        }
        let f = Arc::new(f);
        let me = f.clone();
        std::thread::Builder::new()
            .name("log-file".into())
            .spawn(move || loop {
                std::thread::sleep(Duration::from_secs(2));
                me.flush();
            })
            .ok();
        f
    }

    // Прошлый запуск по хвосту previous.log: последняя строка — штатная остановка?
    fn inspect(&mut self) {
        let path = if self.previous.exists() { &self.previous } else if self.previous_old.exists() { &self.previous_old } else { return };
        let Ok(data) = std::fs::read(path) else { return };
        let tail = String::from_utf8_lossy(&data[data.len().saturating_sub(16384)..]).into_owned();
        let lines: Vec<&str> = tail.split('\n').filter(|l| !l.is_empty()).collect();
        let Some(last) = lines.last() else { return };
        // Время — последней строки со временем
        let dated = |l: &str| {
            let b = l.as_bytes();
            b.len() > 20 && b[4] == b'-' && b[7] == b'-' && b[10] == b' ' && b[13] == b':' && b[16] == b':' && b[19] == b' ' && b[..4].iter().all(|c| c.is_ascii_digit())
        };
        self.previous_last = lines.iter().rev().find(|l| dated(l)).map(|l| l[..19].to_string());
        self.previous_run = Some(if last.contains(STOP_LINE) {
            "stopped"
        } else if tail.contains("необработанная ошибка:") {
            "crashed"
        } else {
            "killed"
        });
    }

    pub fn add(&self, line: &str) {
        if self.broken {
            return;
        }
        let mut p = self.pending.lock();
        // Не пишет (диск полон и т. п.) — не копить в памяти без конца
        if p.len() as u64 > MAX_BYTES {
            return;
        }
        let (y, mo, d, h, mi, s) = log::local(SystemTime::now());
        p.push_str(&format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02} {}\n", y, mo, d, h, mi, s, line));
    }

    /// Записать накопленное сейчас (остановка)
    pub fn flush(&self) {
        if self.broken {
            return;
        }
        let _g = self.write.lock();
        let text = std::mem::take(&mut *self.pending.lock());
        if text.is_empty() {
            return;
        }
        if std::fs::metadata(&self.current).map(|m| m.len() > MAX_BYTES).unwrap_or(false) {
            let _ = replace(&self.current, &self.current_old);
        }
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&self.current) {
            let _ = f.write_all(text.as_bytes());
        }
    }

    /// Журнал прошлого запуска целиком (до 2 МБ)
    pub fn previous(&self) -> Option<String> {
        let mut s = String::new();
        for p in [&self.previous_old, &self.previous] {
            if let Ok(t) = std::fs::read(p) {
                s.push_str(&String::from_utf8_lossy(&t));
            }
        }
        (!s.is_empty()).then_some(s)
    }
}
