// monoserver-ui — нативный экран MonoServer для Hisense VIDAA 9.5+ (VidaApp Store, Runtime Native).
//
// start_monoserver.sh поднимает сервер в фоне и делает exec сюда. Без регистрации в менеджере
// приложений (APM, systemserver) плитка висит чёрным экраном (drawTopBlackWindow до 25 с),
// поэтому: регистрируемся как nativeType-приложение, рисуем окно DirectFB и показываем,
// что с сервером: адрес IP:8099, код первого входа, QR «Поддержать разработчика».
// «Назад» закрывает экран, сервер остаётся работать.
//
// Порядок и ABI — как у работающих приложений магазина (Zapret TV, TorrServe VIDAA):
//   DirectFBInit → APM (dlopen libapp-manager-client.so, ApmClientProxy, registerApp,
//   requestFocus) → DirectFBCreate → окно 1920×1080 → notifyAppStatusInfo(1);
//   onSuspend → 2, onResume → 1, выход → 4.
// DirectFB на ТВ — сборка MStar 1.4 с лишними методами в интерфейсах: номера слотов
// ниже сверены с Zapret и gstdfbvideosink из прошивки, заголовками upstream не пользоваться.
// Шрифтов в DirectFB нет — текст растеризуем сами (fontdue, DejaVu Sans в бинарнике).

use std::collections::HashMap;
use std::ffi::{c_void, CStr, CString};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, UdpSocket};
use std::os::raw::{c_char, c_int};
use std::ptr::{addr_of, addr_of_mut, null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering::SeqCst};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

mod widget;

const PORT: u16 = 8099;
const APP_ID: &str = "99010301"; // RegisterName в appconfig.json = AppId
const DEFAULT_DATA: &str = "/APPS/pkgs/tv.j0hnny94.monoserver/data";
const W: usize = 1920;
const H: usize = 1080;

// ───────────────────────────── журнал ─────────────────────────────
// Шелла на ТВ нет: всё, что происходит, пишем в data/ui.log (виден через веб сервера не будет,
// но остаётся для разбора) и дублируем важное на экран.

static LOG: Mutex<Option<File>> = Mutex::new(None);
static T0: Mutex<Option<Instant>> = Mutex::new(None);

fn log(msg: &str) {
    let ms = T0.lock().unwrap().map(|t| t.elapsed().as_millis()).unwrap_or(0);
    let line = format!("[{:>7}] {}\n", ms, msg);
    eprint!("{}", line);
    if let Some(f) = LOG.lock().unwrap().as_mut() {
        let _ = f.write_all(line.as_bytes());
    }
}

fn open_log(data: &str, name: &str) {
    *T0.lock().unwrap() = Some(Instant::now());
    let path = format!("{}/{}", data, name);
    let _ = std::fs::rename(&path, format!("{}.prev", path));
    if let Ok(f) = OpenOptions::new().create(true).write(true).truncate(true).open(&path) {
        *LOG.lock().unwrap() = Some(f);
    }
}

// ───────────────────────────── libc / libdl ─────────────────────────────

#[link(name = "dl")]
extern "C" {
    fn dlopen(name: *const c_char, flag: c_int) -> *mut c_void;
    fn dlsym(h: *mut c_void, name: *const c_char) -> *mut c_void;
    fn dlerror() -> *const c_char;
}
extern "C" {
    fn flock(fd: c_int, op: c_int) -> c_int;
}
const RTLD_NOW: c_int = 2;
const RTLD_GLOBAL: c_int = 0x100;

fn dl_open(paths: &[&str]) -> *mut c_void {
    for p in paths {
        let c = CString::new(*p).unwrap();
        let h = unsafe { dlopen(c.as_ptr(), RTLD_NOW | RTLD_GLOBAL) };
        if !h.is_null() {
            log(&format!("dlopen {} ok", p));
            return h;
        }
        let e = unsafe { dlerror() };
        let e = if e.is_null() { String::new() } else { unsafe { CStr::from_ptr(e) }.to_string_lossy().into_owned() };
        log(&format!("dlopen {}: {}", p, e));
    }
    null_mut()
}

fn dl_sym(h: *mut c_void, name: &str) -> *mut c_void {
    if h.is_null() {
        return null_mut();
    }
    let c = CString::new(name).unwrap();
    let p = unsafe { dlsym(h, c.as_ptr()) };
    if p.is_null() {
        log(&format!("dlsym {}: нет", name));
    }
    p
}

// ───────────────────────────── события от APM ─────────────────────────────
// Колбэки приходят из потоков клиента APM: только флаги и очередь, вызовы APM — из главного потока.

static WAKE: (Mutex<bool>, Condvar) = (Mutex::new(false), Condvar::new());
static KEYS: Mutex<Vec<(i32, u32)>> = Mutex::new(Vec::new());
static DESTROY: AtomicBool = AtomicBool::new(false);
static SUSPEND: AtomicBool = AtomicBool::new(false);
static RESUME: AtomicBool = AtomicBool::new(false);
static FOCUS: AtomicI32 = AtomicI32::new(1);

fn wake() {
    let (m, c) = &WAKE;
    *m.lock().unwrap() = true;
    c.notify_all();
}

fn wait(timeout: Duration) {
    let (m, c) = &WAKE;
    let g = m.lock().unwrap();
    let (mut g, _) = c.wait_timeout_while(g, timeout, |w| !*w).unwrap();
    *g = false;
}

// AppInterface (hs::appmanager) — C++-объект: первое слово — vtable. 32 слота «return 0»,
// свои обработчики: 2 onRunning, 3/4 onDestroy, 5 onSuspend, 7 onResume, 13 onGetFocus,
// 14 onLostFocus, 19 onKeyEvent(DFBInputEvent*). Слот 20 getName (sret) не вызывается — как у Zapret.
static mut IFACE_VT: [usize; 32] = [0; 32];
static mut IFACE_OBJ: [usize; 4] = [0; 4];
// boost::shared_ptr {px, pn}: pn — поддельный sp_counted_base {vtable, use 1, weak 1}, никогда не обнуляется
static mut CTRL_VT: [usize; 8] = [0; 8];
static mut CTRL: [usize; 3] = [0, 1, 1];
static mut SHARED: [usize; 2] = [0; 2];
// std::string (libstdc++ cxx11, 24 байта на armhf) с именем приложения — живёт всю программу
static mut NAME_STR: [u32; 8] = [0; 8];

unsafe extern "C" fn i_noop() -> c_int {
    0
}
unsafe extern "C" fn i_running(_t: *mut c_void, _a: *mut c_void, _b: *mut c_void) -> c_int {
    log("apm: onRunning");
    0
}
unsafe extern "C" fn i_destroy(_t: *mut c_void, _a: *mut c_void, _b: *mut c_void) -> c_int {
    log("apm: onDestroy");
    DESTROY.store(true, SeqCst);
    wake();
    0
}
unsafe extern "C" fn i_suspend(_t: *mut c_void, _a: *mut c_void, _b: *mut c_void) -> c_int {
    log("apm: onSuspend");
    SUSPEND.store(true, SeqCst);
    wake();
    0
}
unsafe extern "C" fn i_resume(_t: *mut c_void, _a: *mut c_void, _b: *mut c_void) -> c_int {
    log("apm: onResume");
    RESUME.store(true, SeqCst);
    wake();
    0
}
unsafe extern "C" fn i_focus(_t: *mut c_void) -> c_int {
    log("apm: onGetFocus");
    FOCUS.store(1, SeqCst);
    wake();
    0
}
unsafe extern "C" fn i_lost_focus(_t: *mut c_void) -> c_int {
    log("apm: onLostFocus");
    FOCUS.store(0, SeqCst);
    KEYS.lock().unwrap().clear();
    wake();
    0
}
// DFBInputEvent: type +4 (1 — нажатие), key_code +24 (коды Linux input), key_id +28, key_symbol +32
unsafe extern "C" fn i_key(_t: *mut c_void, ev: *const u8) -> c_int {
    if ev.is_null() {
        return 0;
    }
    let rd = |off: usize| (ev.add(off) as *const u32).read_unaligned();
    let (ty, code, id, sym) = (rd(4), rd(24), rd(28), rd(32));
    log(&format!("key type={} code=0x{:x} id=0x{:x} sym=0x{:x}", ty, code, id, sym));
    if ty == 1 {
        KEYS.lock().unwrap().push((code as i32, sym));
        wake();
    }
    0
}

type FnInst = unsafe extern "C" fn() -> *mut c_void;
type FnThis = unsafe extern "C" fn(*mut c_void) -> c_int;
type FnStrCtor = unsafe extern "C" fn(*mut c_void, *const c_char, *const c_void);
type FnRegister = unsafe extern "C" fn(*mut c_void, *const c_void, *mut c_void) -> c_int;
type FnNotify = unsafe extern "C" fn(*mut c_void, *const c_void, c_int) -> c_int;
type FnFocus = unsafe extern "C" fn(*mut c_void, *const c_void) -> c_int;

struct Apm {
    client: *mut c_void,
    notify: Option<FnNotify>,
}

impl Apm {
    // 1 — запущено, 2 — приостановлено, 4 — остановлено
    fn status(&self, st: c_int) {
        if let (false, Some(f)) = (self.client.is_null(), self.notify) {
            let r = unsafe { f(self.client, addr_of!(NAME_STR) as *const c_void, st) };
            log(&format!("apm: notifyAppStatusInfo({}) -> {}", st, r));
        }
    }
}

fn apm_init() -> Result<Apm, String> {
    unsafe {
        let dbg = dl_open(&["/usr/local/lib/libcsp-debug.so", "/mnt/tvroot/usrlocal/lib/libcsp-debug.so"]);
        let init = dl_sym(dbg, "cspDebugInit");
        if !init.is_null() {
            std::mem::transmute::<*mut c_void, unsafe extern "C" fn()>(init)();
            log("apm: cspDebugInit");
        }
        let cli = dl_open(&["/usr/local/lib/libapp-manager-client.so", "/mnt/tvroot/usrlocal/lib/libapp-manager-client.so"]);
        let cxx = dl_open(&["/lib/libstdc++.so.6", "libstdc++.so.6"]);
        if cli.is_null() || cxx.is_null() {
            return Err("нет libapp-manager-client.so или libstdc++".into());
        }
        let s = |n: &str| dl_sym(if n.starts_with("_ZNSt") { cxx } else { cli }, n);
        let str_ctor = s("_ZNSt7__cxx1112basic_stringIcSt11char_traitsIcESaIcEEC1EPKcRKS3_");
        let proxy_inst = s("_ZN2hs9apmclient14ApmClientProxy11getInstanceEv");
        let proxy_create = s("_ZN2hs9apmclient14ApmClientProxy21CreateAppManagerProxyEv");
        let stub_state = s("_ZN2hs9apmclient14ApmClientProxy19getStubConnectStateEv");
        let client_inst = s("_ZN2hs9apmclient16AppManagerClient11getInstanceEv");
        let register = s("_ZN2hs9apmclient16AppManagerClient11registerAppERKNSt7__cxx1112basic_stringIcSt11char_traitsIcESaIcEEERN5boost10shared_ptrINS_10appmanager12AppInterfaceEEE");
        let notify = s("_ZN2hs9apmclient16AppManagerClient19notifyAppStatusInfoERKNSt7__cxx1112basic_stringIcSt11char_traitsIcESaIcEEENS_10appmanager15APPStatusInfo_tE");
        let focus = s("_ZN2hs9apmclient16AppManagerClient12requestFocusERKNSt7__cxx1112basic_stringIcSt11char_traitsIcESaIcEEE");
        if str_ctor.is_null() || client_inst.is_null() || register.is_null() || notify.is_null() {
            return Err("в libapp-manager-client нет нужных функций".into());
        }

        // Связь с systemserver: прокси и до 300 мс ожидания, как у Zapret
        if !proxy_inst.is_null() {
            let proxy = std::mem::transmute::<_, FnInst>(proxy_inst)();
            log(&format!("apm: proxy={:p}", proxy));
            if !proxy.is_null() {
                if !proxy_create.is_null() {
                    std::mem::transmute::<_, FnThis>(proxy_create)(proxy);
                }
                if !stub_state.is_null() {
                    let mut ms = 0;
                    while ms <= 300 && std::mem::transmute::<_, FnThis>(stub_state)(proxy) == 0 {
                        std::thread::sleep(Duration::from_millis(5));
                        ms += 5;
                    }
                    log(&format!("apm: stub {} ({} мс)", if ms <= 300 { "connected" } else { "NOT connected" }, ms));
                }
            }
        }
        let client = std::mem::transmute::<_, FnInst>(client_inst)();
        log(&format!("apm: client={:p}", client));
        if client.is_null() {
            return Err("AppManagerClient::getInstance вернул NULL".into());
        }

        let name = CString::new(APP_ID).unwrap();
        let alloc = [0u32; 4]; // std::allocator<char> без состояния
        std::mem::transmute::<_, FnStrCtor>(str_ctor)(addr_of_mut!(NAME_STR) as *mut c_void, name.as_ptr(), alloc.as_ptr() as *const c_void);

        let vt = &mut *addr_of_mut!(IFACE_VT);
        for v in vt.iter_mut() {
            *v = i_noop as *const () as usize;
        }
        vt[2] = i_running as *const () as usize;
        vt[3] = i_destroy as *const () as usize;
        vt[4] = i_destroy as *const () as usize;
        vt[5] = i_suspend as *const () as usize;
        vt[7] = i_resume as *const () as usize;
        vt[13] = i_focus as *const () as usize;
        vt[14] = i_lost_focus as *const () as usize;
        vt[19] = i_key as *const () as usize;
        (*addr_of_mut!(IFACE_OBJ))[0] = vt.as_ptr() as usize;
        for v in (*addr_of_mut!(CTRL_VT)).iter_mut() {
            *v = i_noop as *const () as usize;
        }
        (*addr_of_mut!(CTRL))[0] = addr_of!(CTRL_VT) as usize;
        (*addr_of_mut!(SHARED))[0] = addr_of!(IFACE_OBJ) as usize;
        (*addr_of_mut!(SHARED))[1] = addr_of!(CTRL) as usize;

        let r = std::mem::transmute::<_, FnRegister>(register)(client, addr_of!(NAME_STR) as *const c_void, addr_of_mut!(SHARED) as *mut c_void);
        log(&format!("apm: registerApp({}) -> {}", APP_ID, r));
        if !focus.is_null() {
            let r = std::mem::transmute::<_, FnFocus>(focus)(client, addr_of!(NAME_STR) as *const c_void);
            log(&format!("apm: requestFocus -> {}", r));
        }
        Ok(Apm { client, notify: Some(std::mem::transmute::<_, FnNotify>(notify)) })
    }
}

// ───────────────────────────── DirectFB (MStar) ─────────────────────────────
// Интерфейс — структура указателей на функции (не vtable): метод = *(obj + слот*4).

unsafe fn method(obj: *mut c_void, slot: usize) -> *const c_void {
    *(obj as *const *const c_void).add(slot)
}

macro_rules! dfb {
    ($obj:expr, $slot:expr, fn($($t:ty),*) $(, $a:expr)*) => {{
        let f: unsafe extern "C" fn(*mut c_void $(, $t)*) -> c_int = std::mem::transmute(method($obj, $slot));
        f($obj $(, $a)*)
    }};
}

const DFB_RELEASE: usize = 4;
const DFB_GET_DISPLAY_LAYER: usize = 14;
const LAYER_CREATE_WINDOW: usize = 33;
const WIN_GET_SURFACE: usize = 10;
const WIN_SET_OPACITY: usize = 22;
const WIN_SET_STACKING: usize = 30;
const WIN_RAISE: usize = 31;
const SURF_GET_SIZE: usize = 7;
const SURF_LOCK: usize = 16;
const SURF_UNLOCK: usize = 18;
const SURF_FLIP: usize = 19;

struct Screen {
    create: *mut c_void,
    dfb: *mut c_void,
    layer: *mut c_void,
    win: *mut c_void,
    surf: *mut c_void,
}

impl Screen {
    fn open() -> Result<Screen, String> {
        unsafe {
            let lib = dl_open(&["libdirectfb-1.4.so.0", "/basic/lib/libdirectfb-1.4.so.0", "/basic/lib/directfb/libdirectfb-1.4.so.0"]);
            let init = dl_sym(lib, "DirectFBInit");
            let create = dl_sym(lib, "DirectFBCreate");
            if init.is_null() || create.is_null() {
                return Err("нет libdirectfb-1.4".into());
            }
            let r = std::mem::transmute::<_, unsafe extern "C" fn(*mut c_int, *mut c_void) -> c_int>(init)(null_mut(), null_mut());
            log(&format!("DirectFBInit -> {}", r));
            if r != 0 {
                return Err(format!("DirectFBInit: {}", r));
            }
            Ok(Screen { create, dfb: null_mut(), layer: null_mut(), win: null_mut(), surf: null_mut() })
        }
    }

    // DirectFBCreate — после регистрации в APM (порядок Zapret)
    fn create_window(&mut self) -> Result<(), String> {
        unsafe {
            let create = std::mem::transmute::<_, unsafe extern "C" fn(*mut *mut c_void) -> c_int>(self.create);
            let mut dfb = null_mut();
            let r = create(&mut dfb);
            log(&format!("DirectFBCreate -> {} {:p}", r, dfb));
            if r != 0 || dfb.is_null() {
                return Err(format!("DirectFBCreate: {}", r));
            }
            self.dfb = dfb;
            let mut layer = null_mut();
            let r = dfb!(dfb, DFB_GET_DISPLAY_LAYER, fn(c_int, *mut *mut c_void), 0, &mut layer);
            log(&format!("GetDisplayLayer -> {} {:p}", r, layer));
            if r != 0 || layer.is_null() {
                return Err(format!("GetDisplayLayer: {}", r));
            }
            self.layer = layer;
            // DFBWindowDescription (1.4.17): flags WIDTH|HEIGHT|POSX|POSY|SURFACE_CAPS|OPTIONS|STACKING,
            // surface_caps DSCAPS_DOUBLE, stacking DWSC_UPPER; у MStar структура длиннее — запас нулями
            let mut desc = [0u32; 32];
            desc[0] = 0x376;
            desc[2] = W as u32;
            desc[3] = H as u32;
            desc[7] = 0x10;
            desc[10] = 1;
            let mut win = null_mut();
            let r = dfb!(layer, LAYER_CREATE_WINDOW, fn(*const u32, *mut *mut c_void), desc.as_ptr(), &mut win);
            log(&format!("CreateWindow -> {} {:p}", r, win));
            if r != 0 || win.is_null() {
                return Err(format!("CreateWindow: {}", r));
            }
            self.win = win;
            dfb!(win, WIN_SET_OPACITY, fn(c_int), 0);
            dfb!(win, WIN_SET_STACKING, fn(c_int), 1);
            dfb!(win, WIN_RAISE, fn());
            let mut surf = null_mut();
            let r = dfb!(win, WIN_GET_SURFACE, fn(*mut *mut c_void), &mut surf);
            log(&format!("GetSurface -> {} {:p}", r, surf));
            if r != 0 || surf.is_null() {
                return Err(format!("GetSurface: {}", r));
            }
            self.surf = surf;
            let (mut w, mut h) = (0, 0);
            let r = dfb!(surf, SURF_GET_SIZE, fn(*mut c_int, *mut c_int), &mut w, &mut h);
            log(&format!("surface GetSize -> {} {}x{}", r, w, h));
            Ok(())
        }
    }

    fn present(&self, cv: &Canvas) -> bool {
        unsafe {
            let mut ptr: *mut u8 = null_mut();
            let mut pitch: c_int = 0;
            let r = dfb!(self.surf, SURF_LOCK, fn(c_int, *mut *mut u8, *mut c_int), 2, &mut ptr, &mut pitch);
            if r != 0 || ptr.is_null() || (pitch as usize) < W * 4 {
                log(&format!("surface Lock -> {} ptr={:p} pitch={}", r, ptr, pitch));
                return false;
            }
            for y in 0..H {
                std::ptr::copy_nonoverlapping(cv.px[y * W..].as_ptr() as *const u8, ptr.add(y * pitch as usize), W * 4);
            }
            dfb!(self.surf, SURF_UNLOCK, fn());
            dfb!(self.surf, SURF_FLIP, fn(*const c_void, c_int), null(), 0);
            true
        }
    }

    fn opacity(&self, a: c_int) {
        if !self.win.is_null() {
            unsafe { dfb!(self.win, WIN_SET_OPACITY, fn(c_int), a) };
        }
    }

    fn close(&self) {
        unsafe {
            for o in [self.surf, self.win, self.layer, self.dfb] {
                if !o.is_null() {
                    dfb!(o, DFB_RELEASE, fn());
                }
            }
        }
    }
}

// ───────────────────────────── рисование ─────────────────────────────

struct Canvas {
    px: Vec<u32>,
}

fn rgb(c: u32) -> u32 {
    0xff00_0000 | c
}

fn mix(dst: u32, src: u32, a: u32) -> u32 {
    if a >= 255 {
        return src | 0xff00_0000;
    }
    let ch = |s: u32| ((((src >> s) & 0xff) * a + ((dst >> s) & 0xff) * (255 - a)) / 255) << s;
    0xff00_0000 | ch(16) | ch(8) | ch(0)
}

impl Canvas {
    fn new() -> Canvas {
        Canvas { px: vec![rgb(0x0b0b0f); W * H] }
    }
    fn clear(&mut self, c: u32) {
        self.px.iter_mut().for_each(|p| *p = rgb(c));
    }
    fn blend(&mut self, x: i32, y: i32, c: u32, a: u32) {
        if x >= 0 && y >= 0 && (x as usize) < W && (y as usize) < H && a > 0 {
            let i = y as usize * W + x as usize;
            self.px[i] = mix(self.px[i], c, a);
        }
    }
    fn rect(&mut self, x: i32, y: i32, w: i32, h: i32, c: u32) {
        for yy in y.max(0)..(y + h).min(H as i32) {
            for xx in x.max(0)..(x + w).min(W as i32) {
                self.px[yy as usize * W + xx as usize] = rgb(c);
            }
        }
    }
    // Скруглённый прямоугольник со сглаживанием по краю угла
    fn round_rect(&mut self, x: i32, y: i32, w: i32, h: i32, r: i32, c: u32) {
        let rf = r as f32;
        for yy in y..y + h {
            for xx in x..x + w {
                let cx = if xx < x + r { x + r } else if xx >= x + w - r { x + w - r - 1 } else { xx };
                let cy = if yy < y + r { y + r } else if yy >= y + h - r { y + h - r - 1 } else { yy };
                let (dx, dy) = ((xx - cx) as f32, (yy - cy) as f32);
                let d = (dx * dx + dy * dy).sqrt();
                let a = ((rf + 0.5 - d).clamp(0.0, 1.0) * 255.0) as u32;
                self.blend(xx, yy, c, a);
            }
        }
    }
    fn frame(&mut self, x: i32, y: i32, w: i32, h: i32, r: i32, t: i32, border: u32, fill: u32) {
        self.round_rect(x, y, w, h, r, border);
        self.round_rect(x + t, y + t, w - 2 * t, h - 2 * t, (r - t).max(0), fill);
    }
}

struct Fonts {
    reg: fontdue::Font,
    bold: fontdue::Font,
    cache: HashMap<(char, u32, bool), (fontdue::Metrics, Vec<u8>)>,
}

static FONT_REGULAR: &[u8] = include_bytes!("../fonts/DejaVuSans.ttf");
static FONT_BOLD: &[u8] = include_bytes!("../fonts/DejaVuSans-Bold.ttf");

impl Fonts {
    fn new() -> Fonts {
        let st = fontdue::FontSettings::default;
        Fonts {
            reg: fontdue::Font::from_bytes(FONT_REGULAR, st()).expect("font"),
            bold: fontdue::Font::from_bytes(FONT_BOLD, st()).expect("font"),
            cache: HashMap::new(),
        }
    }
    fn glyph(&mut self, c: char, px: u32, bold: bool) -> &(fontdue::Metrics, Vec<u8>) {
        let (reg, bf) = (&self.reg, &self.bold);
        self.cache.entry((c, px, bold)).or_insert_with(|| if bold { bf.rasterize(c, px as f32) } else { reg.rasterize(c, px as f32) })
    }
    fn width(&mut self, s: &str, px: u32, bold: bool, spacing: i32) -> i32 {
        let mut w = 0.0;
        for c in s.chars() {
            w += self.glyph(c, px, bold).0.advance_width + spacing as f32;
        }
        (w - if s.is_empty() { 0.0 } else { spacing as f32 }).round() as i32
    }
    fn ascent(&self, px: u32) -> i32 {
        self.reg.horizontal_line_metrics(px as f32).map(|m| m.ascent.round() as i32).unwrap_or(px as i32 * 4 / 5)
    }
    // y — верх строки
    fn draw(&mut self, cv: &mut Canvas, x: i32, y: i32, s: &str, px: u32, bold: bool, color: u32, spacing: i32) -> i32 {
        let base = y + self.ascent(px);
        let mut pen = x as f32;
        for c in s.chars() {
            let (m, bmp) = self.glyph(c, px, bold).clone();
            let gx = pen.round() as i32 + m.xmin;
            let gy = base - (m.ymin + m.height as i32);
            for row in 0..m.height {
                for col in 0..m.width {
                    let a = bmp[row * m.width + col] as u32;
                    if a > 0 {
                        cv.blend(gx + col as i32, gy + row as i32, color, a);
                    }
                }
            }
            pen += m.advance_width + spacing as f32;
        }
        pen.round() as i32
    }
    fn center(&mut self, cv: &mut Canvas, cx: i32, y: i32, s: &str, px: u32, bold: bool, color: u32) {
        let w = self.width(s, px, bold, 0);
        self.draw(cv, cx - w / 2, y, s, px, bold, color, 0);
    }
    // Перенос по словам в ширину max (и по \n)
    fn wrap(&mut self, s: &str, px: u32, max: i32) -> Vec<String> {
        let mut out = Vec::new();
        for para in s.split('\n') {
            let mut line = String::new();
            for word in para.split(' ') {
                let cand = if line.is_empty() { word.to_string() } else { format!("{} {}", line, word) };
                if !line.is_empty() && self.width(&cand, px, false, 0) > max {
                    out.push(std::mem::replace(&mut line, word.to_string()));
                } else {
                    line = cand;
                }
            }
            out.push(line);
        }
        out
    }
}

// QR «Поддержать разработчика» — https://pay.cloudtips.ru/p/d3985402 (как qr-code.png на сайте), 29×29
const QR: [&str; 29] = [
    "#######.#..#...##..##.#######",
    "#.....#.###...##....#.#.....#",
    "#.###.#..#..####....#.#.###.#",
    "#.###.#.##.#.....#.#..#.###.#",
    "#.###.#..###.#...####.#.###.#",
    "#.....#..##.#.#.#.###.#.....#",
    "#######.#.#.#.#.#.#.#.#######",
    "........###..###.####........",
    "#.##.###..##.##..#.##.#..#.##",
    "..###..#.##.#....########...#",
    ".#.####...#...#...#.#..##.##.",
    "##.#.#.##...###.#.##.#.##...#",
    "..#.#.###......###..#....##..",
    ".##..#..###..#.#.###..##..###",
    "#..#..###.###.#.#..###.#..###",
    "#.#..#.#..#..#.##.#..#.....#.",
    "#..#..#.####....#..###..##.#.",
    ".####...###..#.###..#..#.###.",
    "#..##.#.#...#..###....###.#..",
    ".......#..###...###..###..#..",
    ".#######..#..#...##########..",
    "........##.#.##...###...#####",
    "#######.##..##...####.#.##.#.",
    "#.....#.#..##...#...#...##.#.",
    "#.###.#..##...#.###.#####.##.",
    "#.###.#.##...###.##.##.###..#",
    "#.###.#.#####....#...#.#..#.#",
    "#.....#..###.###....#...##.#.",
    "#######.#..###.##..###.#.#.#.",
];

// ───────────────────────────── состояние сервера ─────────────────────────────

#[derive(Clone, PartialEq, Default)]
struct State {
    status: String,
    tone: i32, // 0 обычный, 1 хорошо, 2 плохо
    addr: String,
    detail: String,
    setup_code: String,
}

fn http_get(path: &str) -> Result<(u16, String), String> {
    let addr: SocketAddr = ([127, 0, 0, 1], PORT).into();
    let mut s = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).map_err(|e| e.to_string())?;
    s.set_read_timeout(Some(Duration::from_secs(4))).ok();
    let req = format!("GET {} HTTP/1.0\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n", path, PORT);
    s.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
    let mut buf = Vec::new();
    s.read_to_end(&mut buf).map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&buf).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let code = head.split(' ').nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
    let body = if head.to_ascii_lowercase().contains("transfer-encoding: chunked") { dechunk(body) } else { body.to_string() };
    Ok((code, body))
}

fn dechunk(mut s: &str) -> String {
    let mut out = String::new();
    while let Some((size, rest)) = s.split_once("\r\n") {
        let n = usize::from_str_radix(size.trim(), 16).unwrap_or(0);
        if n == 0 || rest.len() < n {
            break;
        }
        out.push_str(&rest[..n]);
        s = rest[n..].trim_start_matches("\r\n");
    }
    out
}

// Мини-разбор плоского JSON /version и /api/setup/code
fn json_raw<'a>(j: &'a str, key: &str) -> Option<&'a str> {
    let k = format!("\"{}\"", key);
    let i = j.find(&k)? + k.len();
    let rest = j[i..].trim_start().strip_prefix(':')?;
    Some(rest.trim_start())
}

fn json_str(j: &str, key: &str) -> Option<String> {
    let v = json_raw(j, key)?;
    let v = if let Some(arr) = v.strip_prefix('[') { arr.trim_start() } else { v };
    let mut chars = v.strip_prefix('"')?.chars();
    let mut out = String::new();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(out),
            '\\' => match chars.next()? {
                'n' => out.push('\n'),
                't' => out.push(' '),
                'u' => {
                    let h: String = chars.by_ref().take(4).collect();
                    out.push(u32::from_str_radix(&h, 16).ok().and_then(char::from_u32).unwrap_or('?'));
                }
                o => out.push(o),
            },
            o => out.push(o),
        }
    }
    None
}

fn json_bool(j: &str, key: &str) -> bool {
    json_raw(j, key).is_some_and(|v| v.starts_with("true"))
}

fn json_num(j: &str, key: &str) -> Option<i64> {
    let v = json_raw(j, key)?;
    let n: String = v.chars().take_while(|c| c.is_ascii_digit() || *c == '-').collect();
    n.parse().ok()
}

fn local_ip() -> Option<String> {
    let s = UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("8.8.8.8:53").ok()?; // пакетов не шлёт — только выбор маршрута
    let ip = s.local_addr().ok()?.ip();
    (!ip.is_loopback() && !ip.is_unspecified()).then(|| ip.to_string())
}

fn out_tail(data: &str) -> String {
    let mut s = String::new();
    if let Ok(mut f) = File::open(format!("{}/monoserver.out", data)) {
        let _ = f.read_to_string(&mut s);
    }
    let lines: Vec<&str> = s.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(3)..].join("\n")
}

fn poll_server(data: &str, started: Instant) -> State {
    let mut st = State::default();
    let ip = local_ip();
    let addr_of = |lan: Option<String>| match lan.or(ip.clone()) {
        Some(ip) => format!("{}:{}", ip, PORT),
        None => format!("IP телевизора не определился · порт {}", PORT),
    };
    match http_get("/version") {
        Err(e) => {
            st.addr = addr_of(None);
            if started.elapsed() < Duration::from_secs(45) {
                st.status = "Запускаю сервер…".into();
                st.detail = format!("Жду ответа на порту {} ({} с)", PORT, started.elapsed().as_secs());
            } else {
                st.status = "Сервер не отвечает".into();
                st.tone = 2;
                let tail = out_tail(data);
                st.detail = format!("127.0.0.1:{} — {}{}", PORT, e, if tail.is_empty() { String::new() } else { format!("\n{}", tail) });
            }
        }
        Ok((code, body)) => {
            let name = json_str(&body, "name").unwrap_or_default();
            st.addr = addr_of(json_str(&body, "lan_ips"));
            if code != 200 || name != "MonoServer" {
                st.status = format!("На порту {} отвечает не MonoServer", PORT);
                st.tone = 2;
                st.detail = format!("HTTP {}: {}", code, body.chars().take(200).collect::<String>());
            } else if json_bool(&body, "starting") {
                st.status = "Сервер запускается…".into();
                st.detail = "Торрент-движок ещё не готов".into();
            } else if let Some(err) = json_str(&body, "error").filter(|e| !e.is_empty()) {
                st.status = "Сервер запущен, но торрент-движок нет".into();
                st.tone = 2;
                st.detail = err;
            } else {
                st.status = "MonoServer работает".into();
                st.tone = 1;
                let mut d = format!(
                    "{} {} · кэш {} МБ · торрентов {}",
                    name,
                    json_str(&body, "version").unwrap_or_default(),
                    json_num(&body, "cache_mb").unwrap_or(0),
                    json_num(&body, "torrents").unwrap_or(0)
                );
                if let Some(p) = json_str(&body, "problem").filter(|p| !p.is_empty()) {
                    d.push_str(&format!("\nВнимание: {}", p));
                }
                st.detail = d;
                if let Ok((200, sc)) = http_get("/api/setup/code") {
                    if json_bool(&sc, "needs_setup") {
                        st.setup_code = json_str(&sc, "code").unwrap_or_default();
                    }
                }
            }
        }
    }
    st
}

// ───────────────────────────── экран ─────────────────────────────

const ORANGE: u32 = 0xff8c00;

fn render(cv: &mut Canvas, f: &mut Fonts, st: &State, qr: bool, note: &str) {
    cv.clear(0x0b0b0f);
    let cx = W as i32 / 2;
    if qr {
        f.center(cv, cx, 150, "Спасибо за поддержку!", 44, true, 0xffffff);
        let (size, n) = (700, QR.len() as i32);
        let m = (size - 80) / n;
        let (x0, y0) = (cx - size / 2, 230);
        cv.round_rect(x0, y0, size, size, 28, 0xffffff);
        let off = (size - m * n) / 2;
        for (r, row) in QR.iter().enumerate() {
            for (c, b) in row.bytes().enumerate() {
                if b == b'#' {
                    cv.rect(x0 + off + c as i32 * m, y0 + off + r as i32 * m, m, m, 0x000000);
                }
            }
        }
        f.center(cv, cx, y0 + size + 40, "Наведите камеру телефона на код · «Назад» — закрыть", 30, false, 0x8b8b98);
        return;
    }

    let colw = 1300;
    let detail = f.wrap(&st.detail, 28, colw);
    let how = f.wrap(&format!("Откройте http://{}/ на телефоне или компьютере, введите этот код и задайте пароль администратора", st.addr.split(' ').next().unwrap_or("")), 28, 1060);
    let setup_h = if st.setup_code.is_empty() { 0 } else { 40 + 36 + 110 + how.len() as i32 * 38 + 40 };
    let total = 76 + 30 + 46 + 30 + 60 + 24 + detail.len() as i32 * 38 + if setup_h > 0 { 36 + setup_h } else { 0 } + 50 + 90 + 50 + 2 * 36;
    let mut y = ((H as i32 - total) / 2).max(30);

    // Заголовок «Mono» + оранжевый «Server»
    let (a, b) = (f.width("Mono", 76, true, 0), f.width("Server", 76, true, 0));
    let x = f.draw(cv, cx - (a + b) / 2, y, "Mono", 76, true, 0xffffff, 0);
    f.draw(cv, x, y, "Server", 76, true, ORANGE, 0);
    y += 76 + 30;

    let tone = match st.tone {
        1 => 0x5ad17a,
        2 => 0xff6a6a,
        _ => 0xc8c8d2,
    };
    f.center(cv, cx, y, &st.status, 40, false, tone);
    y += 46 + 30;
    f.center(cv, cx, y, &st.addr, 54, true, 0xffffff);
    y += 60 + 24;
    for l in &detail {
        f.center(cv, cx, y, l, 28, false, 0x8b8b98);
        y += 38;
    }

    if setup_h > 0 {
        y += 36;
        let (bw, bx) = (1160, cx - 580);
        cv.frame(bx, y, bw, setup_h, 22, 3, ORANGE, 0x1a1a22);
        let mut yy = y + 40;
        f.center(cv, cx, yy, "Первый вход в веб-интерфейс сервера", 34, false, 0xc8c8d2);
        yy += 36 + 10;
        let cw = f.width(&st.setup_code, 96, true, 12);
        f.draw(cv, cx - cw / 2, yy, &st.setup_code, 96, true, ORANGE, 12);
        yy += 110;
        for l in &how {
            f.center(cv, cx, yy, l, 28, false, 0x8b8b98);
            yy += 38;
        }
        y += setup_h;
    }

    // Единственная кнопка — фокус всегда на ней
    y += 50;
    let label = "Поддержать разработчика";
    let bw = f.width(label, 38, false, 0) + 2 * 56;
    cv.frame(cx - bw / 2, y, bw, 90, 20, 3, 0xffb050, ORANGE);
    f.center(cv, cx, y + 20, label, 38, false, 0x111111);
    y += 90 + 50;

    f.center(cv, cx, y, "Сервер работает в фоне: «Назад» закрывает только этот экран.", 28, false, 0x6b6b78);
    y += 36;
    f.center(cv, cx, y, &format!("В TorrStream или Lampa укажите адрес http://{}", st.addr.split(' ').next().unwrap_or("")), 28, false, 0x6b6b78);

    if !note.is_empty() {
        f.draw(cv, 40, H as i32 - 50, note, 22, false, 0xff6a6a, 0);
    }
    let ver = format!("MonoServer для VIDAA · экран {}", env!("CARGO_PKG_VERSION"));
    let vw = f.width(&ver, 22, false, 0);
    f.draw(cv, W as i32 - 40 - vw, H as i32 - 50, &ver, 22, false, 0x3a3a46, 0);
}

// Итог переключения сервера виджетом лаунчера (start_monoserver.sh --notice on|off)
fn render_notice(cv: &mut Canvas, f: &mut Fonts, on: bool, addr: &str) {
    cv.clear(0x0b0b0f);
    let cx = W as i32 / 2;
    let mut y = H as i32 / 2 - 170;
    let (a, b) = (f.width("Mono", 76, true, 0), f.width("Server", 76, true, 0));
    let x = f.draw(cv, cx - (a + b) / 2, y, "Mono", 76, true, 0xffffff, 0);
    f.draw(cv, x, y, "Server", 76, true, ORANGE, 0);
    y += 76 + 40;
    let (text, tone) = if on { ("Сервер включён", 0x5ad17a) } else { ("Сервер выключен", 0xc8c8d2) };
    f.center(cv, cx, y, text, 54, true, tone);
    y += 60 + 30;
    if on && !addr.is_empty() {
        f.center(cv, cx, y, &format!("http://{}", addr.split(' ').next().unwrap_or("")), 34, false, 0xffffff);
    }
    y += 40 + 40;
    f.center(cv, cx, y, "Экран закроется сам", 28, false, 0x6b6b78);
}

fn is_back(code: i32, sym: u32) -> bool {
    matches!(code, 158 | 174 | 1) || matches!(sym, 0xf048 | 0xf062 | 0x1b | 0x08)
}

fn is_ok(code: i32, sym: u32) -> bool {
    matches!(code, 28 | 96 | 352) || matches!(sym, 0xf00b | 0x0d)
}

// Проверка вёрстки без ТВ: monoserver-ui --render <каталог> — кадры в PPM
fn render_samples(dir: &str) {
    let mut f = Fonts::new();
    let mut cv = Canvas::new();
    let ok = State {
        status: "MonoServer работает".into(),
        tone: 1,
        addr: "192.168.1.57:8099".into(),
        detail: "MonoServer 2.0.2 · кэш 256 МБ · торрентов 0".into(),
        setup_code: "482913".into(),
    };
    let bad = State {
        status: "Сервер не отвечает".into(),
        tone: 2,
        addr: "192.168.1.57:8099".into(),
        detail: "127.0.0.1:8099 — Connection refused (os error 111)\nError: address already in use".into(),
        ..State::default()
    };
    for (name, st, qr) in [("ok", &ok, false), ("bad", &bad, false), ("qr", &ok, true)] {
        render(&mut cv, &mut f, st, qr, "");
        write_ppm(&cv, &format!("{}/{}.ppm", dir, name));
    }
    render_notice(&mut cv, &mut f, true, &ok.addr);
    write_ppm(&cv, &format!("{}/notice-on.ppm", dir));
    render_notice(&mut cv, &mut f, false, "");
    write_ppm(&cv, &format!("{}/notice-off.ppm", dir));
}

fn write_ppm(cv: &Canvas, path: &str) {
    let mut out = format!("P6\n{} {}\n255\n", W, H).into_bytes();
    for p in &cv.px {
        out.extend_from_slice(&[(p >> 16) as u8, (p >> 8) as u8, *p as u8]);
    }
    std::fs::write(path, out).unwrap();
}

fn main() {
    if std::env::args().nth(1).as_deref() == Some("--render") {
        render_samples(&std::env::args().nth(2).unwrap_or_else(|| ".".into()));
        return;
    }
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    // Фоном от start_monoserver.sh: виджет в VidaApp Launcher (src/widget.rs)
    if args.first().map(String::as_str) == Some("--widget") {
        widget::run(args.get(1).map(String::as_str).unwrap_or(DEFAULT_DATA));
        return;
    }
    // Диплинк виджета переключил сервер: показать итог пару секунд и закрыться
    let notice = if args.first().map(String::as_str) == Some("--notice") {
        args.remove(0);
        Some(!args.is_empty() && args.remove(0) == "on")
    } else {
        None
    };
    let data = args.into_iter().next().unwrap_or_else(|| DEFAULT_DATA.to_string());
    let _ = std::fs::create_dir_all(&data);
    open_log(&data, "ui.log");
    std::panic::set_hook(Box::new(|p| log(&format!("PANIC: {}", p))));
    log(&format!("monoserver-ui {} start pid={} data={}", env!("CARGO_PKG_VERSION"), std::process::id(), data));

    // Один экземпляр: повторное нажатие на плитку, пока экран открыт, второй процесс не плодит
    let lock = File::create("/tmp/monoserver-ui.lock");
    if let Ok(f) = &lock {
        use std::os::unix::io::AsRawFd;
        if unsafe { flock(f.as_raw_fd(), 2 | 4) } != 0 {
            log("уже запущен — выхожу");
            return;
        }
    }

    let mut screen = match Screen::open() {
        Ok(s) => s,
        Err(e) => {
            log(&format!("DirectFB: {} — выхожу", e));
            std::process::exit(1);
        }
    };
    let mut note = String::new();
    let apm = match apm_init() {
        Ok(a) => Some(a),
        Err(e) => {
            log(&format!("APM: {}", e));
            note = format!("Менеджер приложений ТВ недоступен: {}", e);
            None
        }
    };
    if let Err(e) = screen.create_window() {
        log(&format!("окно: {} — выхожу", e));
        if let Some(a) = &apm {
            a.status(4);
        }
        std::process::exit(1);
    }

    let mut fonts = Fonts::new();
    let mut cv = Canvas::new();
    let started = Instant::now();
    let shared: &'static Mutex<(State, bool)> = Box::leak(Box::new(Mutex::new((State::default(), false))));
    *shared.lock().unwrap() = (State { status: "Запускаю сервер…".into(), addr: local_ip().map(|i| format!("{}:{}", i, PORT)).unwrap_or_default(), ..State::default() }, true);
    if notice.is_none() {
        let data = data.clone();
        std::thread::spawn(move || loop {
            let st = poll_server(&data, started);
            let fast = st.tone == 0;
            {
                let mut g = shared.lock().unwrap();
                if g.0 != st {
                    log(&format!("состояние: {} | {} | {} | код {}", st.status, st.addr, st.detail.replace('\n', " / "), if st.setup_code.is_empty() { "-" } else { "есть" }));
                    *g = (st, true);
                    drop(g);
                    wake();
                }
            }
            std::thread::sleep(Duration::from_millis(if fast { 1000 } else { 4000 }));
        });
    }

    let mut qr = false;
    let mut visible = true;
    let mut first = true;
    let mut shown = false;
    let mut dirty = true;
    let mut shown_at: Option<Instant> = None;
    loop {
        if notice.is_some() && shown_at.is_some_and(|t| t.elapsed() >= Duration::from_millis(2500)) {
            log("итог переключения показан — выхожу");
            break;
        }
        if DESTROY.load(SeqCst) {
            log("выход по onDestroy");
            break;
        }
        if SUSPEND.swap(false, SeqCst) {
            visible = false;
            shown = false;
            screen.opacity(0);
            if let Some(a) = &apm {
                a.status(2);
            }
        }
        if RESUME.swap(false, SeqCst) {
            visible = true;
            dirty = true;
            if let Some(a) = &apm {
                a.status(1);
            }
        }
        let keys: Vec<(i32, u32)> = std::mem::take(&mut *KEYS.lock().unwrap());
        let mut quit = false;
        for (code, sym) in keys {
            if is_back(code, sym) {
                if qr {
                    qr = false;
                    dirty = true;
                } else {
                    quit = true;
                }
            } else if is_ok(code, sym) {
                qr = !qr;
                dirty = true;
            }
        }
        if quit {
            log("выход по «Назад»");
            break;
        }
        let st = {
            let mut g = shared.lock().unwrap();
            dirty |= std::mem::replace(&mut g.1, false);
            g.0.clone()
        };
        if dirty && visible {
            dirty = false;
            match notice {
                Some(on) => render_notice(&mut cv, &mut fonts, on, &st.addr),
                None => render(&mut cv, &mut fonts, &st, qr, &note),
            }
            // Окно создано прозрачным — показываем после первого целого кадра
            if screen.present(&cv) && !shown {
                shown = true;
                shown_at.get_or_insert_with(Instant::now);
                screen.opacity(255);
                if first {
                    first = false;
                    if let Some(a) = &apm {
                        a.status(1);
                    }
                    log("первый кадр показан");
                }
            }
        }
        wait(Duration::from_millis(500));
    }

    if let Some(a) = &apm {
        a.status(4);
    }
    screen.opacity(0);
    screen.close();
    log("готово");
    drop(lock);
    std::process::exit(0);
}
