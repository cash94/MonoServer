// Порядок и номера файлов как у TorrServer (utils.CompareStrings, FileOrder.cs):
// по пути, числа как числа («Серия 2» раньше «Серия 10»), сравнение по байтам
// UTF-8; id — место в этом списке, с 1
fn number_prefix(s: &[u8], from: usize) -> Option<i64> {
    let mut n: i64 = 0;
    let mut i = from;
    while i < s.len() && s[i].is_ascii_digit() {
        n = n * 10 + (s[i] - b'0') as i64;
        if n > i64::MAX / 10 {
            return None;
        }
        i += 1;
    }
    if i > from {
        Some(n)
    } else {
        None
    }
}

fn compare_bytes(a: &[u8], b: &[u8]) -> i64 {
    for i in 0..a.len().min(b.len()) {
        if a[i] != b[i] {
            return a[i] as i64 - b[i] as i64;
        }
    }
    a.len() as i64 - b.len() as i64
}

pub fn less(first: &str, second: &str) -> bool {
    let a = first.as_bytes();
    let b = second.as_bytes();
    let mut p = 0;
    while p < a.len() && p < b.len() && a[p] == b[p] {
        p += 1;
    }
    // Число, на котором кончается общее начало, сравниваем целиком («1» и «10»)
    while p > 0 && a[p - 1].is_ascii_digit() {
        p -= 1;
    }
    match (number_prefix(a, p), number_prefix(b, p)) {
        (Some(x), Some(y)) => {
            if x == y {
                compare_bytes(&a[p..], &b[p..]) < 0
            } else {
                x < y
            }
        }
        (Some(_), None) => true,
        (None, Some(_)) => false,
        _ => compare_bytes(&a[p..], &b[p..]) < 0,
    }
}

pub fn sort_by_path<T>(list: &mut [T], path: impl Fn(&T) -> &str) {
    list.sort_by(|x, y| {
        if less(path(x), path(y)) {
            std::cmp::Ordering::Less
        } else if less(path(y), path(x)) {
            std::cmp::Ordering::Greater
        } else {
            std::cmp::Ordering::Equal
        }
    });
}
