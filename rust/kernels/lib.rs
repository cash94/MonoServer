//! Вычислительные ядра C#-версии MonoServer (Tizen ниже 6, service/RustKernels.cs).
//!
//! Tizen 5.5 не исполняет машинный код приложения (ни .so, ни программу), поэтому
//! ядра — WebAssembly без импортов: WebAssembly.dll переводит модуль в IL, его
//! компилирует JIT .NET. Цель wasm32v1-none — только MVP (+ mutable-globals): других
//! расширений WebAssembly.dll не знает.
//!
//! Обмен — через рабочую область `ws()` (256 КБ): C# кладёт туда данные, зовёт ядро,
//! забирает результат. Вызовы — под замком на стороне C#.
#![no_std]

const WS_WORDS: usize = 32768;
static mut WS: [u64; WS_WORDS] = [0; WS_WORDS];

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    core::arch::wasm32::unreachable()
}

fn ws_i32(len: usize) -> &'static mut [i32] {
    let len = len.min(WS_WORDS * 2);
    unsafe { core::slice::from_raw_parts_mut(core::ptr::addr_of_mut!(WS) as *mut i32, len) }
}

fn ws_i64(len: usize) -> &'static mut [i64] {
    let len = len.min(WS_WORDS);
    unsafe { core::slice::from_raw_parts_mut(core::ptr::addr_of_mut!(WS) as *mut i64, len) }
}

/// Адрес рабочей области в памяти модуля
#[no_mangle]
pub extern "C" fn ws() -> i32 {
    core::ptr::addr_of!(WS) as i32
}

/// Размер рабочей области, байт
#[no_mangle]
pub extern "C" fn ws_size() -> i32 {
    (WS_WORDS * 8) as i32
}

/// Записанные байты куска — отрезки [начало, конец) парами i32, по возрастанию, без
/// пересечений и стыков. Отметить [start, end): новое число отрезков, или -1 — больше cap
#[no_mangle]
pub extern "C" fn cov_mark(n: i32, cap: i32, start: i32, end: i32) -> i32 {
    if n < 0 || cap < n || start >= end {
        return n;
    }
    let (n, cap) = (n as usize, cap as usize);
    let r = ws_i32(cap * 2);
    if n > cap || cap * 2 > r.len() {
        return -1;
    }
    let (mut start, mut end) = (start, end);
    // i — первый, кто кончается не раньше start; j — первый, кто начинается после end
    let mut i = 0;
    while i < n && r[i * 2 + 1] < start {
        i += 1;
    }
    let mut j = i;
    while j < n && r[j * 2] <= end {
        j += 1;
    }
    if i < j {
        start = start.min(r[i * 2]);
        end = end.max(r[(j - 1) * 2 + 1]);
    }
    let count = n + 1 - (j - i);
    if count > cap {
        return -1;
    }
    if j != i + 1 {
        r.copy_within(j * 2..n * 2, (i + 1) * 2);
    }
    r[i * 2] = start;
    r[i * 2 + 1] = end;
    count as i32
}

/// Сколько байт записано подряд с off (отрезки — как у cov_mark)
#[no_mangle]
pub extern "C" fn cov_from(n: i32, off: i32) -> i32 {
    if n <= 0 {
        return 0;
    }
    let n = n as usize;
    let r = ws_i32(n * 2);
    let n = r.len() / 2;
    // Первый отрезок, кончающийся после off
    let (mut lo, mut hi) = (0, n);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if r[mid * 2 + 1] <= off {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    if lo < n && r[lo * 2] <= off {
        r[lo * 2 + 1] - off
    } else {
        0
    }
}

/// Записи по три i64: [порядок, фильтр, метка]. Оставить те, у кого фильтр < threshold,
/// и поставить в начало take наименьших по порядку — устойчиво (равные — как были,
/// как OrderBy и первый найденный в C#). Возвращает, сколько поставлено
#[no_mangle]
pub extern "C" fn take_smallest(n: i32, take: i32, threshold: i64) -> i32 {
    if n <= 0 || take <= 0 {
        return 0;
    }
    let e = ws_i64(n as usize * 3);
    let n = e.len() / 3;
    let mut m = 0;
    for i in 0..n {
        if e[i * 3 + 1] < threshold {
            if i != m {
                e.copy_within(i * 3..i * 3 + 3, m * 3);
            }
            m += 1;
        }
    }
    let k = (take as usize).min(m);
    for i in 0..k {
        let mut best = i;
        for j in i + 1..m {
            if e[j * 3] < e[best * 3] {
                best = j;
            }
        }
        if best != i {
            // Сдвиг вместо обмена — порядок остальных не меняется
            let (o, f, t) = (e[best * 3], e[best * 3 + 1], e[best * 3 + 2]);
            e.copy_within(i * 3..best * 3, (i + 1) * 3);
            e[i * 3] = o;
            e[i * 3 + 1] = f;
            e[i * 3 + 2] = t;
        }
    }
    k as i32
}
