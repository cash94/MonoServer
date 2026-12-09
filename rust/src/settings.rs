// Настройки с именами BTSets TorrServer MatriX — как TorrSettings.cs: что не
// понимаем, храним как пришло и отдаём обратно. Файл — settings.json
use crate::json::{get_bool, get_num, get_str, Obj, W};

pub const MIN_CACHE: i64 = 8 << 20;
pub const MAX_CACHE: i64 = 1024 << 20;
const SETTINGS_VERSION: i64 = 4;

#[derive(Clone)]
pub struct Settings {
    pub cache_size: i64,
    pub reader_read_ahead: i64,
    pub preload_cache: i64,
    pub connections_limit: i64,
    pub torrent_disconnect_timeout: i64,
    pub peers_listen_port: i64,
    pub enable_dht: bool,
    pub enable_upnp: bool,
    pub enable_utp: bool,
    pub enable_ipv6: bool,
    pub download_rate_limit: i64,
    pub upload_rate_limit: i64,
    pub retrackers_mode: i64,
    pub responsive_mode: bool,
    pub public_ipv4: String,
    pub public_port: i64,
    extra: Obj,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            cache_size: 64 << 20,
            reader_read_ahead: 95,
            preload_cache: 50,
            connections_limit: 25,
            torrent_disconnect_timeout: 30,
            peers_listen_port: 0,
            enable_dht: true,
            enable_upnp: true,
            enable_utp: true,
            enable_ipv6: true,
            download_rate_limit: 0,
            upload_rate_limit: 0,
            retrackers_mode: 1,
            responsive_mode: true,
            public_ipv4: String::new(),
            public_port: 0,
            extra: Obj::new(),
        }
    }
}

fn clamp(v: i64, min: i64, max: i64) -> i64 {
    v.max(min).min(max)
}

impl Settings {
    pub fn load(path: &std::path::Path) -> Settings {
        let mut s = Settings::default();
        if let Ok(text) = std::fs::read_to_string(path) {
            if let Ok(o) = crate::json::parse_obj(&text) {
                s.apply(&o);
                let ver = get_num(&o, "TorrStreamSettingsVersion").unwrap_or(1);
                if ver < 3 {
                    s.responsive_mode = true;
                }
                if ver < 4 && s.connections_limit == 50 {
                    s.connections_limit = 25;
                }
            }
        }
        s
    }

    pub fn save(&self, path: &std::path::Path) -> std::io::Result<()> {
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, self.to_json())?;
        std::fs::rename(&tmp, path)
    }

    pub fn apply(&mut self, o: &Obj) {
        for (k, v) in o {
            match k.as_str() {
                "CacheSize" => self.cache_size = clamp(get_num(o, k).unwrap_or(self.cache_size), MIN_CACHE, MAX_CACHE),
                "ReaderReadAHead" => self.reader_read_ahead = clamp(get_num(o, k).unwrap_or(self.reader_read_ahead), 5, 100),
                "PreloadCache" => self.preload_cache = clamp(get_num(o, k).unwrap_or(self.preload_cache), 0, 100),
                "ConnectionsLimit" => self.connections_limit = clamp(get_num(o, k).unwrap_or(self.connections_limit), 5, 200),
                "TorrentDisconnectTimeout" => {
                    self.torrent_disconnect_timeout = clamp(get_num(o, k).unwrap_or(self.torrent_disconnect_timeout), 5, 3600)
                }
                "PeersListenPort" => self.peers_listen_port = clamp(get_num(o, k).unwrap_or(self.peers_listen_port), 0, 65535),
                "EnableDHT" => self.enable_dht = get_bool(o, k).unwrap_or(self.enable_dht),
                "EnableUPNP" => self.enable_upnp = get_bool(o, k).unwrap_or(self.enable_upnp),
                "EnableUTP" => self.enable_utp = get_bool(o, k).unwrap_or(self.enable_utp),
                "DisableUTP" => {
                    if !o.contains_key("EnableUTP") {
                        self.enable_utp = !get_bool(o, k).unwrap_or(!self.enable_utp)
                    }
                }
                "EnableIPv6" => self.enable_ipv6 = get_bool(o, k).unwrap_or(self.enable_ipv6),
                "DownloadRateLimit" => self.download_rate_limit = clamp(get_num(o, k).unwrap_or(0), 0, i32::MAX as i64 / 1024),
                "UploadRateLimit" => self.upload_rate_limit = clamp(get_num(o, k).unwrap_or(0), 0, i32::MAX as i64 / 1024),
                "RetrackersMode" => self.retrackers_mode = clamp(get_num(o, k).unwrap_or(self.retrackers_mode), 0, 3),
                "ResponsiveMode" => self.responsive_mode = get_bool(o, k).unwrap_or(self.responsive_mode),
                "PublicIPv4" => self.public_ipv4 = get_str(o, k).unwrap_or_default().trim().to_string(),
                "PublicPort" => self.public_port = clamp(get_num(o, k).unwrap_or(0), 0, 65535),
                "TorrStreamSettingsVersion" => {}
                _ => {
                    self.extra.insert(k.clone(), v.clone());
                }
            }
        }
    }

    /// Внешний адрес из PublicIPv4/PublicPort: хост и порт; None — не задан
    pub fn public_end_point(&self) -> Option<(String, u16)> {
        let mut s = self.public_ipv4.trim().to_string();
        if s.is_empty() {
            return None;
        }
        let mut port = if self.public_port > 0 { self.public_port } else { self.peers_listen_port };
        if let Some(colon) = s.rfind(':') {
            if colon > 0 && s.find(':') == Some(colon) {
                if let Ok(p) = s[colon + 1..].parse::<i64>() {
                    if p > 0 && p < 65536 {
                        port = p;
                        s.truncate(colon);
                    }
                }
            }
        }
        Some((s, port as u16))
    }

    pub fn to_json(&self) -> String {
        let mut w = W::new();
        w.obj()
            .pi("CacheSize", self.cache_size)
            .pi("ReaderReadAHead", self.reader_read_ahead)
            .pi("PreloadCache", self.preload_cache)
            .pi("ConnectionsLimit", self.connections_limit)
            .pi("TorrentDisconnectTimeout", self.torrent_disconnect_timeout)
            .pi("PeersListenPort", self.peers_listen_port)
            .pb("EnableDHT", self.enable_dht)
            .pb("EnableUPNP", self.enable_upnp)
            .pb("EnableUTP", self.enable_utp)
            .pb("DisableUTP", !self.enable_utp)
            .pb("EnableIPv6", self.enable_ipv6)
            .pi("DownloadRateLimit", self.download_rate_limit)
            .pi("UploadRateLimit", self.upload_rate_limit)
            .pi("RetrackersMode", self.retrackers_mode)
            .pb("ResponsiveMode", self.responsive_mode)
            .ps("PublicIPv4", &self.public_ipv4)
            .pi("PublicPort", self.public_port)
            // Кэш всегда в памяти — на диск не пишем
            .pb("UseDisk", false)
            .pi("TorrStreamSettingsVersion", SETTINGS_VERSION);
        for (k, v) in &self.extra {
            if k != "UseDisk" && k != "TorrStreamSettingsVersion" {
                w.key(k).val(v);
            }
        }
        w.end_obj().done()
    }

    /// «По умолчанию» — с тем же портом пиров
    pub fn reset(&self) -> Settings {
        Settings { peers_listen_port: self.peers_listen_port, ..Settings::default() }
    }
}
