// Отметки просмотра (/viewed): у каждого пользователя — что смотрел и где остановился.
// Веб-плеер присылает секунды. Lampa, TorrStream и внешние плееры ничего не присылают —
// для них место считается по отданным байтам (Http::note_bytes).
use crate::json::{self, Obj, W};
use std::collections::HashMap;

/// Больше — забываем самые старые
const KEEP: usize = 1000;
/// С этой доли файл досмотрен: дальше титры
const DONE_TIME: f64 = 0.95;
/// То же по байтам: плеер читает вперёд, поэтому порог выше
const DONE_BYTES: f64 = 0.97;
/// Меньше — открыли и закрыли, отмечать нечего
const MIN_TIME: f64 = 30.0;

#[derive(Clone, Default, Debug, PartialEq)]
pub struct View {
    /// Досматривали до конца хоть раз
    pub done: bool,
    /// Где остановились, с; 0 — досмотрено или известны только байты
    pub time: f64,
    pub duration: f64,
    /// Где остановились в файле; 0 — досмотрено
    pub byte: i64,
    pub size: i64,
    pub timestamp: i64,
}

#[derive(Default)]
pub struct Views {
    map: HashMap<(String, i64), View>,
    pub dirty: bool,
}

impl Views {
    fn put(&mut self, hash: &str, file: i64, v: View) {
        self.dirty = true;
        self.map.insert((hash.to_string(), file), v);
        if self.map.len() > KEEP {
            if let Some(old) = self.map.iter().min_by_key(|x| x.1.timestamp).map(|x| x.0.clone()) {
                self.map.remove(&old);
            }
        }
    }

    /// Отметка плеера: секунды. Начало файла — не смотрели (или смотрят заново)
    pub fn progress(&mut self, hash: &str, file: i64, time: f64, duration: f64, size: i64, now: i64) {
        let was = self.map.get(&(hash.to_string(), file)).cloned();
        let mut v = View { done: was.as_ref().is_some_and(|w| w.done), duration, size, timestamp: now, ..Default::default() };
        if time >= duration * DONE_TIME {
            v.done = true;
        } else if time > MIN_TIME {
            v.time = time;
            v.byte = (size as f64 * (time / duration)) as i64;
        } else if !v.done {
            if was.is_some() {
                self.remove(hash, file);
            }
            return;
        }
        self.put(hash, file, v);
    }

    /// Плеер без отметок дочитал файл до места pos
    pub fn bytes(&mut self, hash: &str, file: i64, pos: i64, size: i64, now: i64) {
        if size <= 0 {
            return;
        }
        let was = self.map.get(&(hash.to_string(), file)).cloned().unwrap_or_default();
        let end = pos as f64 >= size as f64 * DONE_BYTES;
        self.put(hash, file, View { done: was.done || end, time: 0.0, byte: if end { 0 } else { pos }, size, timestamp: now, ..was });
    }

    /// Отметить просмотренным вручную (так же ставит отметку клиент TorrServer)
    pub fn finish(&mut self, hash: &str, file: i64, size: i64, now: i64) {
        let duration = self.map.get(&(hash.to_string(), file)).map(|w| w.duration).unwrap_or(0.0);
        self.put(hash, file, View { done: true, duration, size, timestamp: now, ..Default::default() });
    }

    /// file < 0 — весь торрент
    pub fn remove(&mut self, hash: &str, file: i64) {
        self.map.retain(|k, _| k.0 != hash || (file >= 0 && k.1 != file));
        self.dirty = true;
    }

    /// Список: hash пустой — все торренты
    pub fn write(&self, w: &mut W, hash: &str) {
        let mut list: Vec<_> = self.map.iter().filter(|x| hash.is_empty() || x.0 .0 == hash).collect();
        list.sort_by(|a, b| a.0.cmp(b.0));
        w.arr();
        for ((h, file), v) in list {
            w.obj()
                .ps("hash", h)
                .pi("file_index", *file)
                .pb("done", v.done)
                .pf("time", v.time)
                .pf("duration", v.duration)
                .pi("byte", v.byte)
                .pi("size", v.size)
                .pi("timestamp", v.timestamp)
                .end_obj();
        }
        w.end_arr();
    }

    pub fn read(&mut self, o: &Obj) {
        let num = |k: &str| json::get_num(o, k).unwrap_or(0);
        let secs = |k: &str| o.get(k).and_then(|v| v.as_f64()).unwrap_or(0.0);
        let hash = json::get_str(o, "hash").unwrap_or_default();
        if hash.is_empty() {
            return;
        }
        let v = View {
            done: json::get_bool(o, "done").unwrap_or(false),
            time: secs("time"),
            duration: secs("duration"),
            byte: num("byte"),
            size: num("size"),
            timestamp: num("timestamp"),
        };
        self.map.insert((hash, num("file_index")), v);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GB: i64 = 1 << 30;

    fn get(v: &Views, file: i64) -> Option<View> {
        v.map.get(&("h".to_string(), file)).cloned()
    }

    #[test]
    fn player_position_is_kept_until_the_end() {
        let mut v = Views::default();
        v.progress("h", 1, 10.0, 1000.0, GB, 100);
        assert_eq!(get(&v, 1), None, "открыли и закрыли");
        v.progress("h", 1, 500.0, 1000.0, GB, 110);
        let x = get(&v, 1).unwrap();
        assert!(!x.done && x.time == 500.0 && x.byte == GB / 2);
        v.progress("h", 1, 960.0, 1000.0, GB, 120);
        let x = get(&v, 1).unwrap();
        assert!(x.done && x.time == 0.0 && x.byte == 0);
        // Смотрят заново: место есть, а «досмотрено» не теряется
        v.progress("h", 1, 100.0, 1000.0, GB, 130);
        let x = get(&v, 1).unwrap();
        assert!(x.done && x.time == 100.0);
        v.progress("h", 1, 5.0, 1000.0, GB, 140);
        let x = get(&v, 1).unwrap();
        assert!(x.done && x.time == 0.0);
    }

    #[test]
    fn rewound_to_the_start_is_not_watched() {
        let mut v = Views::default();
        v.progress("h", 1, 500.0, 1000.0, GB, 100);
        v.progress("h", 1, 3.0, 1000.0, GB, 110);
        assert_eq!(get(&v, 1), None);
    }

    #[test]
    fn another_player_goes_on_by_bytes() {
        let mut v = Views::default();
        v.progress("h", 1, 500.0, 1000.0, GB, 100);
        v.bytes("h", 1, GB * 9 / 10, GB, 200);
        let x = get(&v, 1).unwrap();
        assert!(x.time == 0.0 && x.byte == GB * 9 / 10 && x.duration == 1000.0 && !x.done);
        v.bytes("h", 1, GB, GB, 210);
        let x = get(&v, 1).unwrap();
        assert!(x.done && x.byte == 0);
    }

    #[test]
    fn survives_the_disk_and_forgets_the_oldest() {
        let mut v = Views::default();
        v.progress("h", 7, 500.5, 1000.0, GB, 100);
        v.finish("h", 8, GB, 101);
        let mut w = W::new();
        v.write(&mut w, "");
        let list: serde_json::Value = serde_json::from_str(&w.done()).unwrap();
        let mut back = Views::default();
        for o in list.as_array().unwrap() {
            back.read(o.as_object().unwrap());
        }
        assert_eq!(get(&back, 7).unwrap().time, 500.5);
        assert!(get(&back, 8).unwrap().done);
        for i in 0..KEEP as i64 {
            back.finish("h", 100 + i, GB, 200 + i);
        }
        assert_eq!(back.map.len(), KEEP);
        assert_eq!(get(&back, 7), None);
        back.remove("h", 100);
        assert_eq!(back.map.len(), KEEP - 1);
        back.remove("h", -1);
        assert!(back.map.is_empty());
    }
}
