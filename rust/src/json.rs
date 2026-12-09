// JSON как у JsonWriter в C#-версии: порядок полей тот же, целые double — без
// «.0», строки — те же экранирования. Разбор — serde_json с сохранением порядка
use serde_json::{Map, Value};

pub type Obj = Map<String, Value>;

pub fn quote(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

#[derive(Default)]
pub struct W {
    s: String,
    has: Vec<bool>,
    after_key: bool,
}

impl W {
    pub fn new() -> Self {
        Self::default()
    }
    fn sep(&mut self) {
        if self.after_key {
            self.after_key = false;
            return;
        }
        if let Some(h) = self.has.last_mut() {
            if *h {
                self.s.push(',');
            }
            *h = true;
        }
    }
    pub fn obj(&mut self) -> &mut Self {
        self.sep();
        self.s.push('{');
        self.has.push(false);
        self
    }
    pub fn arr(&mut self) -> &mut Self {
        self.sep();
        self.s.push('[');
        self.has.push(false);
        self
    }
    pub fn end_obj(&mut self) -> &mut Self {
        self.has.pop();
        self.s.push('}');
        self
    }
    pub fn end_arr(&mut self) -> &mut Self {
        self.has.pop();
        self.s.push(']');
        self
    }
    pub fn key(&mut self, k: &str) -> &mut Self {
        self.sep();
        quote(k, &mut self.s);
        self.s.push(':');
        self.after_key = true;
        self
    }
    pub fn raw(&mut self, json: &str) -> &mut Self {
        self.sep();
        self.s.push_str(json);
        self
    }
    pub fn str(&mut self, v: &str) -> &mut Self {
        self.sep();
        quote(v, &mut self.s);
        self
    }
    pub fn int(&mut self, v: i64) -> &mut Self {
        self.sep();
        self.s.push_str(&v.to_string());
        self
    }
    pub fn num(&mut self, v: f64) -> &mut Self {
        self.sep();
        self.s.push_str(&fmt_f64(v));
        self
    }
    pub fn bool(&mut self, v: bool) -> &mut Self {
        self.sep();
        self.s.push_str(if v { "true" } else { "false" });
        self
    }
    pub fn val(&mut self, v: &Value) -> &mut Self {
        match v {
            Value::Null => self.raw("null"),
            Value::Bool(b) => self.bool(*b),
            Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    self.int(i)
                } else {
                    let d = n.as_f64().unwrap_or(0.0);
                    if d == d.floor() && d.abs() < 1e15 {
                        self.int(d as i64)
                    } else {
                        self.num(d)
                    }
                }
            }
            Value::String(s) => self.str(s),
            Value::Array(a) => {
                self.arr();
                for x in a {
                    self.val(x);
                }
                self.end_arr()
            }
            Value::Object(o) => {
                self.obj();
                for (k, x) in o {
                    self.key(k).val(x);
                }
                self.end_obj()
            }
        }
    }
    pub fn ps(&mut self, k: &str, v: &str) -> &mut Self {
        self.key(k).str(v)
    }
    pub fn pi(&mut self, k: &str, v: i64) -> &mut Self {
        self.key(k).int(v)
    }
    pub fn pf(&mut self, k: &str, v: f64) -> &mut Self {
        self.key(k).num(v)
    }
    pub fn pb(&mut self, k: &str, v: bool) -> &mut Self {
        self.key(k).bool(v)
    }
    pub fn done(&mut self) -> String {
        std::mem::take(&mut self.s)
    }
}

// double.ToString("R"): целое — без дробной части
pub fn fmt_f64(v: f64) -> String {
    if !v.is_finite() {
        return "0".into();
    }
    format!("{}", v)
}

/// Тело запроса — объект; пустое — пустой объект
pub fn parse_obj(text: &str) -> Result<Obj, String> {
    if text.trim().is_empty() {
        return Ok(Obj::new());
    }
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(o)) => Ok(o),
        Ok(_) => Err("expected JSON object".into()),
        Err(e) => Err(e.to_string()),
    }
}

pub fn get_str(o: &Obj, k: &str) -> Option<String> {
    match o.get(k)? {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(num_text(n)),
        Value::Bool(b) => Some(if *b { "true" } else { "false" }.into()),
        _ => None,
    }
}

fn num_text(n: &serde_json::Number) -> String {
    if let Some(i) = n.as_i64() {
        return i.to_string();
    }
    fmt_f64(n.as_f64().unwrap_or(0.0))
}

/// Как Num в C#: число — целая часть, строка — только целое
pub fn get_num(o: &Obj, k: &str) -> Option<i64> {
    match o.get(k)? {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => s.parse::<i64>().ok(),
        _ => None,
    }
}

pub fn get_bool(o: &Obj, k: &str) -> Option<bool> {
    match o.get(k)? {
        Value::Bool(b) => Some(*b),
        Value::Number(n) => Some(n.as_f64().unwrap_or(0.0) != 0.0),
        Value::String(s) => Some(s == "true" || s == "1"),
        _ => None,
    }
}

/// id в TMDB (TorrMeta.TmdbId): число 1..1e12 или строка с целым > 0
pub fn tmdb_id(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Number(n)) => {
            let d = n.as_f64().unwrap_or(0.0);
            if (1.0..1e12).contains(&d) {
                d as i64
            } else {
                0
            }
        }
        Some(Value::String(s)) => s.trim().parse::<i64>().ok().filter(|n| *n > 0).unwrap_or(0),
        _ => 0,
    }
}

type Set = std::collections::BTreeSet<i64>;

fn add_range(set: &mut Set, a: i64, b: i64) {
    let (a, b) = if a > b { (b, a) } else { (a, b) };
    let mut i = a.max(0);
    while i <= b.min(999) && set.len() < 1000 {
        set.insert(i);
        i += 1;
    }
}

/// Сезоны (TorrMeta.Seasons): массив чисел/строк, число или «1,3-5»; None — не трогать
pub fn seasons(v: Option<&Value>) -> Option<Vec<i64>> {
    let mut set = Set::new();
    match v? {
        Value::Array(list) => {
            for x in list {
                match x {
                    Value::Number(n) => {
                        let d = n.as_f64().unwrap_or(0.0) as i64;
                        add_range(&mut set, d, d)
                    }
                    Value::String(s) => {
                        if let Ok(n) = s.trim().parse::<i64>() {
                            add_range(&mut set, n, n)
                        }
                    }
                    _ => {}
                }
            }
        }
        Value::Number(n) => {
            let d = n.as_f64().unwrap_or(0.0) as i64;
            add_range(&mut set, d, d)
        }
        Value::String(s) => {
            for part in s.split(',') {
                let p = part.trim();
                let from = if p.len() > 1 { 1 } else { 0 };
                let dash = p.get(from..).and_then(|t| t.find('-')).map(|i| i + from);
                if let Some(d) = dash.filter(|d| *d > 0) {
                    if let (Ok(a), Ok(b)) = (p[..d].trim().parse::<i64>(), p[d + 1..].trim().parse::<i64>()) {
                        add_range(&mut set, a, b);
                        continue;
                    }
                }
                if let Ok(n) = p.parse::<i64>() {
                    add_range(&mut set, n, n);
                }
            }
        }
        _ => return None,
    }
    Some(set.into_iter().collect())
}

/// Сезоны из строки запроса (?seasons=1,2); нет параметра — не трогать
pub fn seasons_q(s: Option<&str>) -> Option<Vec<i64>> {
    seasons(Some(&Value::String(s?.to_string())))
}
