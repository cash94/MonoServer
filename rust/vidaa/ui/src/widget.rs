// Виджет MonoServer в VidaApp Launcher (Developer API v1, http://127.0.0.1:8770, только loopback).
//
// start_monoserver.sh запускает `monoserver-ui --widget <data>` фоном (setsid) при каждом
// открытии плитки; второй экземпляр выходит по flock. Раз в 5 с смотрим, что с сервером на
// 8099, и шлём POST /api/v1/widget при смене состояния и раз в минуту (ttlSeconds 150:
// пропадёт процесс — лаунчер сам покажет «Не в сети»). Нажатие на виджет — диплинк
// {"action":"toggle"}: лаунчер запускает MonoServer, start_monoserver.sh включает или
// выключает сервер. Произвольный shell в action лаунчер не принимает.
//
// Плюс статический провайдер /var/local/vidaapp-launcher/providers/<AppId>.json: виджет есть
// и без нашего процесса (после перезагрузки ТВ) и включает сервер. Пишем в него то же, что
// шлём POST'ом, и вместе с ним: провайдер с вечным «Выключен» лаунчер перечитывал поверх
// живого состояния — виджет мигал «Работает»/«Выключен» при работающем сервере.

use crate::{flock, http_get, json_bool, json_str, local_ip, log, open_log, APP_ID, PORT};
use std::fs::File;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

const LAUNCHER_PORT: u16 = 8770;
const LAUNCHER_DIR: &str = "/var/local/vidaapp-launcher";
const WIDGET_ID: &str = "monoserver";
const TTL: u32 = 150;
const TICK: Duration = Duration::from_secs(5);
const REFRESH: Duration = Duration::from_secs(60);

#[derive(Clone, PartialEq, Debug)]
enum Srv {
    Off,
    Starting,
    On(String),
    Error(String),
}

// Процесс сервера есть, но порт ещё не отвечает — запускается
fn server_alive() -> bool {
    let Ok(dir) = std::fs::read_dir("/proc") else { return false };
    dir.flatten().any(|e| {
        let mut s = Vec::new();
        e.file_name().to_string_lossy().bytes().all(|b| b.is_ascii_digit())
            && File::open(e.path().join("cmdline")).and_then(|mut f| f.read_to_end(&mut s)).is_ok()
            && String::from_utf8_lossy(&s).contains("/bin/MonoServer")
    })
}

fn status() -> Srv {
    let addr_of = |lan: Option<String>| lan.or_else(local_ip).map(|ip| format!("{}:{}", ip, PORT)).unwrap_or_else(|| format!("порт {}", PORT));
    match http_get("/version") {
        Ok((200, body)) if json_str(&body, "name").as_deref() == Some("MonoServer") => {
            let addr = addr_of(json_str(&body, "lan_ips"));
            if json_bool(&body, "starting") {
                Srv::Starting
            } else if json_str(&body, "error").is_some_and(|e| !e.is_empty()) {
                Srv::Error(addr)
            } else {
                Srv::On(addr)
            }
        }
        Ok(_) => Srv::Error(addr_of(None)),
        Err(_) if server_alive() => Srv::Starting,
        Err(_) => Srv::Off,
    }
}

fn widget_json(s: &Srv, ttl: u32) -> String {
    let (subtitle, badge, state, color) = match s {
        Srv::On(a) => (format!("Работает · {}", a), "Вкл", "online", "#3DC566"),
        Srv::Starting => ("Запускается…".to_string(), "…", "online", "#FF8C00"),
        Srv::Error(a) => (format!("Ошибка · {}", a), "Ошибка", "online", "#FF6A6A"),
        Srv::Off => ("Выключен · нажмите, чтобы включить".to_string(), "Выкл", "offline", "#8B8B98"),
    };
    format!(
        concat!(
            r#"{{"appId":"{id}","widgetId":"{wid}","slot":"topbar","title":"MonoServer","subtitle":"{sub}","#,
            r#""badge":"{badge}","state":"{state}","badgeColor":"{color}","ttlSeconds":{ttl},"#,
            r#""action":{{"type":"deeplink","appId":"{id}","deeplink":"{{\"action\":\"toggle\"}}"}}}}"#
        ),
        id = APP_ID,
        wid = WIDGET_ID,
        sub = subtitle.replace('"', "'"),
        badge = badge,
        state = state,
        color = color,
        ttl = ttl
    )
}

fn http_post(port: u16, path: &str, body: &str) -> Result<u16, String> {
    let addr: SocketAddr = ([127, 0, 0, 1], port).into();
    let mut s = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).map_err(|e| e.to_string())?;
    s.set_read_timeout(Some(Duration::from_secs(4))).ok();
    let req = format!(
        "POST {} HTTP/1.0\r\nHost: 127.0.0.1:{}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        path,
        port,
        body.len(),
        body
    );
    s.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
    let mut buf = Vec::new();
    s.read_to_end(&mut buf).map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&buf);
    Ok(text.split(' ').nth(1).and_then(|c| c.parse().ok()).unwrap_or(0))
}

// Статический drop-in с текущим состоянием. «Выключен» — без ttl; работающий — с ttl, как
// POST: после перезагрузки ТВ (процесса нет) лаунчер покажет «Не в сети», а не «Работает»
fn write_provider(s: &Srv) -> Result<(), String> {
    let dir = format!("{}/providers", LAUNCHER_DIR);
    let _ = std::fs::create_dir_all(&dir);
    let path = format!("{}/{}.json", dir, APP_ID);
    let ttl = if *s == Srv::Off { 0 } else { TTL };
    let body = format!("{{\"schema\":1,\"appId\":\"{}\",\"widget\":{}}}\n", APP_ID, widget_json(s, ttl));
    let tmp = format!("{}.tmp", path);
    std::fs::write(&tmp, body).and_then(|_| std::fs::rename(&tmp, &path)).map_err(|e| format!("провайдер {}: {}", path, e))
}

pub fn run(data: &str) {
    let _ = std::fs::create_dir_all(data);
    open_log(data, "widget.log");
    let lock = File::create("/tmp/monoserver-widget.lock");
    if let Ok(f) = &lock {
        use std::os::unix::io::AsRawFd;
        if unsafe { flock(f.as_raw_fd(), 2 | 4) } != 0 {
            return; // уже работает
        }
    }
    log(&format!("виджет лаунчера, monoserver-ui {} pid={}", env!("CARGO_PKG_VERSION"), std::process::id()));
    let provider = std::path::Path::new(LAUNCHER_DIR).is_dir();
    if !provider {
        log("лаунчера нет (нет /var/local/vidaapp-launcher) — провайдер не пишу");
    }

    let mut sent: Option<(Srv, Instant)> = None;
    let mut last_err = String::new();
    loop {
        let s = status();
        let due = match &sent {
            Some((prev, at)) => *prev != s || at.elapsed() >= REFRESH,
            None => true,
        };
        if due {
            let changed = sent.as_ref().map_or(true, |(p, _)| *p != s);
            // Провайдер — первым: лаунчер, перечитав его, увидит то же, что пришло POST'ом
            let file_err = if provider { write_provider(&s).err() } else { None };
            let mut err = match http_post(LAUNCHER_PORT, "/api/v1/widget", &widget_json(&s, TTL)) {
                Ok(code) if (200..300).contains(&code) => String::new(),
                Ok(code) => format!("лаунчер ответил HTTP {}", code),
                Err(e) => format!("лаунчер недоступен: {}", e),
            };
            if let Some(e) = file_err {
                err = if err.is_empty() { e } else { format!("{}; {}", err, e) };
            }
            if err.is_empty() && (changed || !last_err.is_empty()) {
                log(&format!("виджет: {:?}", s));
            } else if !err.is_empty() && err != last_err {
                log(&err);
            }
            last_err = err;
            // И при ошибке не долбим лаунчер каждые 5 с: повтор при смене состояния или через минуту
            sent = Some((s, Instant::now()));
        }
        std::thread::sleep(TICK);
    }
}
