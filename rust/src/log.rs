// Журнал: строки «HH:mm:ss текст» — в консоль, в кольцо последних 2000 (GET /log)
// и в файл (logfile.rs), когда он подключён
use crate::json::W;
use crate::logfile::LogFile;
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::SystemTime;

const MAX: usize = 2000;

#[derive(Clone)]
pub struct Log(Arc<Mutex<Ring>>, Arc<std::sync::OnceLock<Arc<LogFile>>>);

struct Ring {
    lines: VecDeque<(i64, String)>,
    seq: i64,
}

impl Log {
    pub fn new() -> Log {
        Log(Arc::new(Mutex::new(Ring { lines: VecDeque::new(), seq: 0 })), Arc::new(std::sync::OnceLock::new()))
    }

    pub fn set_file(&self, f: Arc<LogFile>) {
        let _ = self.1.set(f);
    }

    pub fn file(&self) -> Option<&Arc<LogFile>> {
        self.1.get()
    }

    pub fn add(&self, text: &str) {
        let line = format!("{} {}", hh_mm_ss(SystemTime::now()), text);
        println!("{}", line);
        if let Some(f) = self.1.get() {
            f.add(text);
        }
        let mut g = self.0.lock();
        g.seq += 1;
        let seq = g.seq;
        g.lines.push_back((seq, line));
        while g.lines.len() > MAX {
            g.lines.pop_front();
        }
    }

    pub fn text(&self) -> String {
        let g = self.0.lock();
        g.lines.iter().map(|l| l.1.as_str()).collect::<Vec<_>>().join("\n")
    }

    /// {"seq": последний номер, "lines": [строки после after]}
    pub fn json(&self, after: i64) -> String {
        let g = self.0.lock();
        let after = if after > g.seq { 0 } else { after };
        let mut w = W::new();
        w.obj().pi("seq", g.seq).key("lines").arr();
        for l in &g.lines {
            if l.0 > after {
                w.str(&l.1);
            }
        }
        w.end_arr().end_obj().done()
    }
}

/// Местное время: (год, месяц, день, час, минута, секунда)
pub fn local(t: SystemTime) -> (i32, u32, u32, u32, u32, u32) {
    let secs = t.duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    #[cfg(unix)]
    unsafe {
        let tt: libc::time_t = secs as libc::time_t;
        let mut tm: libc::tm = std::mem::zeroed();
        if !libc::localtime_r(&tt, &mut tm).is_null() {
            return (tm.tm_year + 1900, tm.tm_mon as u32 + 1, tm.tm_mday as u32, tm.tm_hour as u32, tm.tm_min as u32, tm.tm_sec as u32);
        }
    }
    // UTC: дни от эпохи в дату (Howard Hinnant, civil_from_days)
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = (yoe + era * 400 + if m <= 2 { 1 } else { 0 }) as i32;
    (y, m, d, (rem / 3600) as u32, (rem % 3600 / 60) as u32, (rem % 60) as u32)
}

pub fn hh_mm_ss(t: SystemTime) -> String {
    let (_, _, _, h, m, s) = local(t);
    format!("{:02}:{:02}:{:02}", h, m, s)
}

pub fn dd_mm_hh_mm(t: SystemTime) -> String {
    let (_, mo, d, h, m, _) = local(t);
    format!("{:02}.{:02} {:02}:{:02}", d, mo, h, m)
}

pub fn unix_now() -> i64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// «12,3 с» — как Sec в C#
pub fn sec(ms: i64) -> String {
    format!("{:.1} с", ms as f64 / 1000.0).replace('.', ",")
}

/// «12.3 МБ» — как Mb в HttpApi
pub fn mb(bytes: i64) -> String {
    format!("{:.1} МБ", bytes as f64 / 1048576.0)
}
