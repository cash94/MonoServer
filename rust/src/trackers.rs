// Ретрекеры ngosang (trackers_best_ip.txt): встроенный список, файл, GitHub (TrackerList.cs)
use crate::log::Log;
use parking_lot::RwLock;
use std::path::PathBuf;
use std::sync::Arc;

pub const URL: &str = "https://raw.githubusercontent.com/ngosang/trackerslist/master/trackers_best_ip.txt";

const BUILT_IN: &[&str] = &[
    "udp://93.158.213.92:1337/announce",
    "udp://151.242.104.187:80/announce",
    "udp://89.234.156.205:451/announce",
    "udp://185.121.168.96:1337/announce",
    "udp://208.83.20.20:6969/announce",
    "udp://43.250.54.126:6969/announce",
    "udp://34.66.57.33:80/announce",
    "udp://34.66.57.33:1337/announce",
    "udp://109.201.134.183:80/announce",
    "udp://83.102.180.21:80/announce",
    "udp://23.157.120.14:6969/announce",
    "udp://135.125.198.235:1984/announce",
    "udp://211.75.205.188:6969/announce",
    "udp://45.137.199.107:6969/announce",
    "udp://211.75.205.187:80/announce",
    "http://211.75.205.187:6969/announce",
    "udp://209.141.59.25:6969/announce",
    "udp://65.109.28.17:6969/announce",
    "udp://95.217.80.20:6969/announce",
    "udp://95.217.80.22:6969/announce",
];

struct State {
    list: Arc<Vec<String>>,
    source: String,
    updated: Option<String>,
}

pub struct TrackerList {
    path: PathBuf,
    state: RwLock<State>,
}

fn parse(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for l in text.split('\n') {
        let l = l.trim();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        let ok = ["udp://", "http://", "https://"].iter().any(|p| l.starts_with(p) && l.len() > p.len());
        if ok && !out.iter().any(|x| x == l) {
            out.push(l.to_string());
        }
    }
    out
}

impl TrackerList {
    pub fn new(path: PathBuf, log: &Log) -> Arc<TrackerList> {
        let mut st = State { list: Arc::new(BUILT_IN.iter().map(|s| s.to_string()).collect()), source: "встроенный".into(), updated: None };
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                let saved = parse(&text);
                if !saved.is_empty() {
                    st.list = Arc::new(saved);
                    st.source = "файл".into();
                    st.updated = std::fs::metadata(&path).ok().and_then(|m| m.modified().ok()).map(crate::log::dd_mm_hh_mm);
                }
            }
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => log.add(&format!("ретрекеры: {}", e)),
            Err(_) => {}
        }
        Arc::new(TrackerList { path, state: RwLock::new(st) })
    }

    pub fn current(&self) -> Arc<Vec<String>> {
        self.state.read().list.clone()
    }

    /// «20 (GitHub, 09.12 10:00)» — для /version
    pub fn describe(&self) -> String {
        let g = self.state.read();
        format!("{} ({}{})", g.list.len(), g.source, g.updated.as_ref().map(|u| format!(", {}", u)).unwrap_or_default())
    }

    pub fn refresh_in_background(self: &Arc<Self>, log: Log) {
        let me = self.clone();
        tokio::spawn(async move {
            let t = std::time::Instant::now();
            let (n, source) = {
                let g = me.state.read();
                (g.list.len(), g.source.clone())
            };
            let client = match reqwest::Client::builder().timeout(std::time::Duration::from_secs(8)).build() {
                Ok(c) => c,
                Err(e) => return log.add(&format!("ретрекеры: {}", e)),
            };
            let text = match client.get(URL).send().await {
                Ok(r) => match r.text().await {
                    Ok(t) => t,
                    Err(e) => return log.add(&format!("ретрекеры: GitHub недоступен ({}) — список «{}», {} шт.", e, source, n)),
                },
                Err(e) if e.is_timeout() => {
                    return log.add(&format!("ретрекеры: GitHub не ответил за 8 с — список «{}», {} шт.", source, n))
                }
                Err(e) => return log.add(&format!("ретрекеры: GitHub недоступен ({}) — список «{}», {} шт.", e, source, n)),
            };
            let list = parse(&text);
            if list.len() < 3 {
                return log.add(&format!("ретрекеры: в ответе GitHub {} адресов — оставлен список «{}»", list.len(), source));
            }
            let count = list.len();
            if let Err(e) = std::fs::write(&me.path, list.join("\n") + "\n") {
                log.add(&format!("ретрекеры: {}", e));
            }
            *me.state.write() = State {
                list: Arc::new(list),
                source: "GitHub".into(),
                updated: Some(crate::log::dd_mm_hh_mm(std::time::SystemTime::now())),
            };
            log.add(&format!("ретрекеры: с GitHub {} шт. за {:.1} с", count, t.elapsed().as_secs_f64()));
        });
    }
}
