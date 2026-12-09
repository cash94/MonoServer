// Чтение базы LiteDB 5 (monoserver.db C#-версии) — только для разового переноса
// в monoserver.json. Своя библиотека не нужна: файл — страницы по 8 КБ, документы
// — BSON в блоках страниц данных (цепочкой, если не влезли в одну). Журнал
// monoserver-log.db (неперенесённые транзакции) — поверх: его подтверждённые
// страницы заменяют страницы файла. Имена коллекций — в заголовке (страница 0).
use crate::json::Obj;
use serde_json::{Map, Number, Value};
use std::collections::HashMap;
use std::path::Path;

const PAGE: usize = 8192;
const HEADER_INFO: &[u8] = b"** This is a LiteDB file **";
const P_COLLECTIONS: usize = 192;
const PAGE_DATA: u8 = 4;
const NO_PAGE: u32 = u32::MAX;

fn u16_at(b: &[u8], o: usize) -> usize {
    u16::from_le_bytes([b[o], b[o + 1]]) as usize
}

fn u32_at(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

fn i32_at(b: &[u8], o: usize) -> Result<i32, String> {
    b.get(o..o + 4).map(|x| i32::from_le_bytes([x[0], x[1], x[2], x[3]])).ok_or_else(|| "BSON обрывается".to_string())
}

/// Документы базы: (коллекция, документ)
pub fn read(path: &Path) -> Result<Vec<(String, Obj)>, String> {
    let data = std::fs::read(path).map_err(|e| e.to_string())?;
    if data.len() < PAGE || &data[32..32 + HEADER_INFO.len()] != HEADER_INFO {
        return Err("не файл LiteDB".into());
    }
    if data[59] != 8 {
        return Err(format!("версия файла LiteDB {} (ожидалась 8 — LiteDB 5)", data[59]));
    }
    let mut pages: HashMap<u32, Vec<u8>> = HashMap::new();
    for (i, p) in data.chunks_exact(PAGE).enumerate() {
        pages.insert(i as u32, p.to_vec());
    }
    // Журнал: страницы транзакции действуют, если транзакция подтверждена
    let stem = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let log = path.with_file_name(format!("{}-log.db", stem));
    if let Ok(log) = std::fs::read(&log) {
        let mut pending: HashMap<u32, Vec<(u32, Vec<u8>)>> = HashMap::new();
        for p in log.chunks_exact(PAGE) {
            let (id, tx, confirmed) = (u32_at(p, 0), u32_at(p, 14), p[18] != 0);
            pending.entry(tx).or_default().push((id, p.to_vec()));
            if confirmed {
                for (id, p) in pending.remove(&tx).unwrap_or_default() {
                    pages.insert(id, p);
                }
            }
        }
    }
    let header = pages.get(&0).ok_or("нет заголовка")?;
    let cols = bson_doc(header, P_COLLECTIONS)?;
    let names: HashMap<u32, String> = cols.iter().filter_map(|(k, v)| Some((v.as_u64()? as u32, k.clone()))).collect();
    let mut ids: Vec<&u32> = pages.keys().collect();
    ids.sort();
    let mut out = Vec::new();
    for id in ids {
        let p = &pages[id];
        if p[4] != PAGE_DATA {
            continue;
        }
        let Some(col) = names.get(&u32_at(p, 19)) else { continue };
        let highest = p[30];
        if highest == 255 {
            continue;
        }
        for slot in 0..=highest as usize {
            let Some((pos, len)) = segment(p, slot) else { continue };
            // Первый блок документа (не продолжение)
            if p[pos] != 0 {
                continue;
            }
            let mut buf = p[pos + 6..pos + len].to_vec();
            let (mut next, mut index) = (u32_at(p, pos + 1), p[pos + 5] as usize);
            let mut hops = 0;
            while next != NO_PAGE {
                hops += 1;
                let q = pages.get(&next).filter(|_| hops < 10000).ok_or("оборванная цепочка блоков")?;
                let (qp, ql) = segment(q, index).ok_or("нет блока продолжения")?;
                buf.extend_from_slice(&q[qp + 6..qp + ql]);
                next = u32_at(q, qp + 1);
                index = q[qp + 5] as usize;
            }
            match bson_doc(&buf, 0) {
                Ok(d) => out.push((col.clone(), d)),
                Err(e) => return Err(format!("документ в {}: {}", col, e)),
            }
        }
    }
    Ok(out)
}

// Слот в конце страницы: длина и позиция (по 2 байта); пустой — нули
fn segment(p: &[u8], slot: usize) -> Option<(usize, usize)> {
    let at = PAGE.checked_sub((slot + 1) * 4)?;
    let (len, pos) = (u16_at(p, at), u16_at(p, at + 2));
    (pos >= 32 && len >= 6 && pos + len <= PAGE).then_some((pos, len))
}

fn cstring(b: &[u8], o: usize) -> Result<(String, usize), String> {
    let end = b[o..].iter().position(|x| *x == 0).ok_or("BSON: нет конца имени")? + o;
    Ok((String::from_utf8_lossy(&b[o..end]).into_owned(), end + 1))
}

fn bson_doc(b: &[u8], o: usize) -> Result<Obj, String> {
    let len = i32_at(b, o)? as usize;
    let end = o + len;
    if len < 5 || end > b.len() {
        return Err("BSON: неверная длина".into());
    }
    let mut map = Map::new();
    let mut at = o + 4;
    while at < end - 1 {
        let t = b[at];
        let (key, next) = cstring(b, at + 1)?;
        at = next;
        let (v, size) = match t {
            0x01 => {
                let f = f64::from_le_bytes(b.get(at..at + 8).ok_or("BSON обрывается")?.try_into().unwrap());
                (Number::from_f64(f).map(Value::Number).unwrap_or(Value::Null), 8)
            }
            0x02 => {
                let n = i32_at(b, at)? as usize;
                let s = b.get(at + 4..at + 4 + n.saturating_sub(1)).ok_or("BSON обрывается")?;
                (Value::String(String::from_utf8_lossy(s).into_owned()), 4 + n)
            }
            0x03 | 0x04 => {
                let n = i32_at(b, at)? as usize;
                let d = bson_doc(b, at)?;
                (if t == 0x04 { Value::Array(d.into_iter().map(|x| x.1).collect()) } else { Value::Object(d) }, n)
            }
            0x05 => (Value::Null, 5 + i32_at(b, at)? as usize),
            0x07 => (Value::String(crate::accounts::hex(b.get(at..at + 12).ok_or("BSON обрывается")?)), 12),
            0x08 => (Value::Bool(b.get(at).copied().unwrap_or(0) != 0), 1),
            0x09 | 0x12 => (Value::Number(i64::from_le_bytes(b.get(at..at + 8).ok_or("BSON обрывается")?.try_into().unwrap()).into()), 8),
            0x0A | 0x7F | 0xFF => (Value::Null, 0),
            0x10 => (Value::Number(i32_at(b, at)?.into()), 4),
            0x13 => (Value::Null, 16),
            _ => return Err(format!("BSON: тип {:#x}", t)),
        };
        map.insert(key, v);
        at += size;
    }
    Ok(map)
}
