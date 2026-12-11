// Кэш кусков в памяти — как PieceStore (MemoryStorage.cs) у C#-версии:
// «Размер кэша» на торрент, куски окна главного читателя и под позициями
// читателей не вытесняются (hard), окна прочих — в последнюю очередь (soft),
// начало и конец смотрящегося файла держатся отдельно от лимита (pinned).
// Вытесняет движок (Engine::evict): rqbit снимает кусок (drop_pieces), мы
// отдаём его память. Куски принадлежат фабрике — по info hash торрента
use librqbit::dht::Id20;
use librqbit::storage::{BoxStorageFactory, StorageFactory, StorageFactoryExt, TorrentStorage};
use librqbit::{FileInfos, ManagedTorrent, ManagedTorrentShared, TorrentMetadata};
use librqbit_core::lengths::ValidPieceIndex;
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

pub const PROTECT_NONE: u8 = 0;
pub const PROTECT_SOFT: u8 = 1;
pub const PROTECT_HARD: u8 = 2;

// Недокачанный кусок вне окон, который так долго не трогали, тоже можно выкинуть
const STALE_UNVERIFIED_MS: u64 = 30000;

fn clock() -> u64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

struct Slot {
    data: Box<[u8]>,
    verified: bool,
    touched: u64,
    written: u32,
}

#[derive(Default)]
struct State {
    slots: HashMap<u32, Slot>,
    pinned: HashSet<u32>,
    // Пары [начало, конец] в кусках (концы включительно, начало может быть < 0)
    hard: Vec<(i64, i64)>,
    soft: Vec<(i64, i64)>,
    capacity: u64,
    closed: bool,
}

impl State {
    fn protection(&self, p: u32) -> u8 {
        let p = p as i64;
        if self.hard.iter().any(|r| p >= r.0 && p <= r.1) {
            return PROTECT_HARD;
        }
        if self.soft.iter().any(|r| p >= r.0 && p <= r.1) {
            return PROTECT_SOFT;
        }
        PROTECT_NONE
    }
    fn unpinned(&self) -> u64 {
        self.slots.keys().filter(|k| !self.pinned.contains(k)).count() as u64
    }
}

pub struct PieceInfo {
    pub id: u32,
    pub verified: bool,
    pub length: u32,
    pub size: u32,
}

pub struct PieceCache {
    pub piece_len: u32,
    pub piece_count: u32,
    pub total: u64,
    st: Mutex<State>,
    wake: Arc<tokio::sync::Notify>,
    pool: Arc<Mutex<Pool>>,
}

/// Свободные буферы кусков, по длине: вытесненный кусок отдаёт память следующему,
/// а не munmap + mmap + обнуление страниц на каждый кусок (как пул TorrCrab).
/// Не больше 1/8 «Размера кэша»; закрытие торрента опустошает пул — память ОС
#[derive(Default)]
struct Pool {
    bytes: u64,
    by_len: HashMap<usize, Vec<Box<[u8]>>>,
}

impl Pool {
    // Не обнуляем: недокачанный кусок не читают (хэш — после записи всех блоков)
    fn take(pool: &Mutex<Pool>, len: usize) -> Box<[u8]> {
        let reused = {
            let mut g = pool.lock();
            let b = g.by_len.get_mut(&len).and_then(Vec::pop);
            if b.is_some() {
                g.bytes -= len as u64;
            }
            b
        };
        reused.unwrap_or_else(|| vec![0u8; len].into_boxed_slice())
    }

    fn give(pool: &Mutex<Pool>, b: Box<[u8]>, cap: u64) {
        let len = b.len() as u64;
        let mut g = pool.lock();
        if g.bytes + len > cap / 8 {
            return;
        }
        g.bytes += len;
        g.by_len.entry(b.len()).or_default().push(b);
    }
}

impl PieceCache {
    pub fn piece_size(&self, p: u32) -> u32 {
        if p + 1 == self.piece_count {
            (self.total - p as u64 * self.piece_len as u64) as u32
        } else {
            self.piece_len
        }
    }

    pub fn set_capacity(&self, c: u64) {
        self.st.lock().capacity = c;
        self.wake.notify_one();
    }
    pub fn capacity(&self) -> u64 {
        self.st.lock().capacity
    }

    pub fn set_protect(&self, hard: Vec<(i64, i64)>, soft: Vec<(i64, i64)>) {
        let mut g = self.st.lock();
        g.hard = hard;
        g.soft = soft;
    }

    /// Какие куски держать отдельно от лимита (прежние становятся обычными)
    pub fn set_pinned(&self, pieces: HashSet<u32>) {
        self.st.lock().pinned = pieces;
        self.wake.notify_one();
    }

    /// Сколько скачано байт в незакреплённых кусках (cache.Filled у TorrServer)
    pub fn downloaded(&self) -> u64 {
        let g = self.st.lock();
        g.slots
            .iter()
            .filter(|(k, _)| !g.pinned.contains(k))
            .map(|(k, s)| if s.verified { self.piece_size(*k) as u64 } else { s.written as u64 })
            .sum()
    }

    /// Сколько байт держат незакреплённые куски
    pub fn filled(&self) -> u64 {
        self.st.lock().unpinned() * self.piece_len as u64
    }

    /// Сколько скачано в закреплённых кусках
    pub fn pinned_bytes(&self) -> u64 {
        let g = self.st.lock();
        g.slots
            .iter()
            .filter(|(k, _)| g.pinned.contains(k))
            .map(|(k, s)| if s.verified { self.piece_size(*k) as u64 } else { s.written as u64 })
            .sum()
    }

    pub fn is_verified(&self, p: u32) -> bool {
        self.st.lock().slots.get(&p).is_some_and(|s| s.verified)
    }

    /// Сколько байт подряд проверено с абсолютного смещения (не больше limit)
    pub fn verified_run(&self, offset: u64, limit: u64) -> u64 {
        let g = self.st.lock();
        let pl = self.piece_len as u64;
        let mut run = 0u64;
        let mut at = offset;
        while run < limit && at < self.total {
            let p = (at / pl) as u32;
            if !g.slots.get(&p).is_some_and(|s| s.verified) {
                break;
            }
            let end = (p as u64 + 1) * pl;
            run += end.min(self.total) - at;
            at = end;
        }
        run.min(limit)
    }

    pub fn snapshot(&self) -> Vec<PieceInfo> {
        let g = self.st.lock();
        let mut v: Vec<PieceInfo> = g
            .slots
            .iter()
            .map(|(k, s)| {
                let len = self.piece_size(*k);
                PieceInfo { id: *k, verified: s.verified, length: len, size: if s.verified { len } else { s.written } }
            })
            .collect();
        v.sort_by_key(|p| p.id);
        v
    }

    fn over(&self) -> bool {
        let g = self.st.lock();
        g.unpinned() * self.piece_len as u64 > g.capacity
    }

    /// Вытеснить сверх «Размера кэша»: сначала никому не нужные (проверенные,
    /// самые давние), затем окна второстепенных читателей. rqbit снимает кусок
    /// (не отдаёт тот, что качается или нужен потоку) — его память отдаём мы.
    /// Сколько вытеснено
    pub fn evict(&self, torrent: &Arc<ManagedTorrent>) -> usize {
        if !self.over() {
            return 0;
        }
        let (excess, candidates) = {
            let g = self.st.lock();
            if g.closed {
                return 0;
            }
            let pl = self.piece_len as u64;
            let excess = (g.unpinned() * pl).saturating_sub(g.capacity).div_ceil(pl) as usize;
            let now = clock();
            let mut c: Vec<(u8, bool, u64, u32)> = g
                .slots
                .iter()
                .filter(|(k, s)| !g.pinned.contains(k) && (s.verified || now - s.touched >= STALE_UNVERIFIED_MS))
                .filter_map(|(k, s)| {
                    let prot = g.protection(*k);
                    if prot == PROTECT_HARD {
                        None
                    } else {
                        Some((prot, !s.verified, s.touched, *k))
                    }
                })
                .collect();
            // Без защиты раньше мягкой, проверенные раньше недокачанных, давние раньше свежих
            c.sort();
            (excess, c)
        };
        let mut done = 0;
        for (_, _, _, p) in candidates {
            if done >= excess {
                break;
            }
            let Ok(dropped) = torrent.drop_pieces(p..p + 1) else { break };
            if dropped.pieces().contains(&p) {
                let (slot, cap) = {
                    let mut g = self.st.lock();
                    (g.slots.remove(&p), g.capacity)
                };
                if let Some(slot) = slot {
                    done += 1;
                    Pool::give(&self.pool, slot.data, cap);
                }
            }
            drop(dropped);
        }
        done
    }

    /// Торрент закрыт: память — сразу
    pub fn close(&self) {
        let mut g = self.st.lock();
        g.closed = true;
        g.slots = HashMap::new();
        g.pinned = HashSet::new();
    }

    fn touch_read(&self, abs: u64, buf: &mut [u8]) -> anyhow::Result<()> {
        let pl = self.piece_len as u64;
        let now = clock();
        let mut g = self.st.lock();
        let mut at = abs;
        let mut done = 0usize;
        while done < buf.len() {
            let p = (at / pl) as u32;
            let inp = (at - p as u64 * pl) as usize;
            let s = g.slots.get_mut(&p).ok_or_else(|| anyhow::anyhow!("piece {} is not in memory", p))?;
            let n = (buf.len() - done).min(s.data.len().saturating_sub(inp));
            anyhow::ensure!(n > 0, "read past piece {}", p);
            buf[done..done + n].copy_from_slice(&s.data[inp..inp + n]);
            s.touched = now;
            done += n;
            at += n as u64;
        }
        Ok(())
    }

    fn write(&self, abs: u64, buf: &[u8]) -> anyhow::Result<()> {
        let pl = self.piece_len as u64;
        let now = clock();
        let mut grew = false;
        {
            let mut g = self.st.lock();
            if g.closed {
                return Ok(());
            }
            let mut at = abs;
            let mut done = 0usize;
            while done < buf.len() {
                let p = (at / pl) as u32;
                anyhow::ensure!(p < self.piece_count, "write past the end");
                let inp = (at - p as u64 * pl) as usize;
                let size = self.piece_size(p) as usize;
                let s = g.slots.entry(p).or_insert_with(|| {
                    grew = true;
                    Slot { data: Pool::take(&self.pool, size), verified: false, touched: now, written: 0 }
                });
                let n = (buf.len() - done).min(size - inp);
                s.data[inp..inp + n].copy_from_slice(&buf[done..done + n]);
                s.touched = now;
                s.written = (s.written + n as u32).min(size as u32);
                done += n;
                at += n as u64;
            }
        }
        if grew && self.over() {
            self.wake.notify_one();
        }
        Ok(())
    }

    fn completed(&self, p: u32) {
        if let Some(s) = self.st.lock().slots.get_mut(&p) {
            s.verified = true;
            s.written = self.piece_size(p);
        }
    }
}

#[derive(Clone)]
pub struct CacheFactory {
    caches: Arc<Mutex<HashMap<Id20, Arc<PieceCache>>>>,
    pool: Arc<Mutex<Pool>>,
    capacity: Arc<std::sync::atomic::AtomicU64>,
    /// Какой-то кэш вырос сверх лимита — будит Engine::evict
    pub wake: Arc<tokio::sync::Notify>,
}

impl CacheFactory {
    pub fn new(capacity: u64) -> Self {
        Self {
            caches: Default::default(),
            pool: Default::default(),
            capacity: Arc::new(std::sync::atomic::AtomicU64::new(capacity)),
            wake: Arc::new(tokio::sync::Notify::new()),
        }
    }

    pub fn set_capacity(&self, c: u64) {
        self.capacity.store(c, std::sync::atomic::Ordering::Relaxed);
        for cache in self.caches.lock().values() {
            cache.set_capacity(c);
        }
    }

    pub fn get(&self, ih: &Id20) -> Option<Arc<PieceCache>> {
        self.caches.lock().get(ih).cloned()
    }

    fn get_or_create(&self, ih: Id20, piece_len: u32, piece_count: u32, total: u64) -> Arc<PieceCache> {
        let mut g = self.caches.lock();
        if let Some(c) = g.get(&ih) {
            if c.piece_len == piece_len && c.total == total {
                return c.clone();
            }
        }
        let st = State { capacity: self.capacity.load(std::sync::atomic::Ordering::Relaxed), ..Default::default() };
        let c = Arc::new(PieceCache { piece_len, piece_count, total, st: Mutex::new(st), wake: self.wake.clone(), pool: self.pool.clone() });
        g.insert(ih, c.clone());
        c
    }

    /// Торрент удалён — кэш долой (память сразу, даже если rqbit ещё держит хранилище)
    pub fn remove(&self, ih: &Id20) {
        if let Some(c) = self.caches.lock().remove(ih) {
            c.close();
        }
        let freed = std::mem::take(&mut *self.pool.lock());
        drop(freed);
    }

    /// Сколько байт ждут в пуле свободных буферов
    pub fn pooled(&self) -> u64 {
        self.pool.lock().bytes
    }

    pub fn total_filled(&self) -> u64 {
        self.caches.lock().values().map(|c| c.filled()).sum()
    }
}

impl StorageFactory for CacheFactory {
    type Storage = CacheStorage;

    fn create(&self, shared: &ManagedTorrentShared, metadata: &TorrentMetadata) -> anyhow::Result<CacheStorage> {
        let l = metadata.lengths();
        let cache = self.get_or_create(shared.info_hash, l.default_piece_length(), l.total_pieces(), l.total_length());
        Ok(CacheStorage { cache, file_infos: metadata.file_infos.clone() })
    }

    fn ensure_persistable(&self) -> anyhow::Result<()> {
        Ok(())
    }

    fn ensure_can_release_pieces(&self) -> anyhow::Result<()> {
        Ok(())
    }

    fn clone_box(&self) -> BoxStorageFactory {
        self.clone().boxed()
    }
}

pub struct CacheStorage {
    cache: Arc<PieceCache>,
    file_infos: FileInfos,
}

impl CacheStorage {
    fn abs(&self, file_id: usize, offset: u64) -> anyhow::Result<u64> {
        let fi = self.file_infos.get(file_id).ok_or_else(|| anyhow::anyhow!("no such file"))?;
        Ok(fi.offset_in_torrent + offset)
    }
}

impl TorrentStorage for CacheStorage {
    fn pread_exact(&self, file_id: usize, offset: u64, buf: &mut [u8]) -> anyhow::Result<()> {
        if buf.is_empty() {
            return Ok(());
        }
        self.cache.touch_read(self.abs(file_id, offset)?, buf)
    }

    fn pwrite_all(&self, file_id: usize, offset: u64, buf: &[u8]) -> anyhow::Result<()> {
        // Пустой кусок в конце блока — не запись (см. InMemoryPieceStorage)
        if buf.is_empty() {
            return Ok(());
        }
        self.cache.write(self.abs(file_id, offset)?, buf)
    }

    fn on_piece_completed(&self, piece_index: ValidPieceIndex) -> anyhow::Result<()> {
        self.cache.completed(piece_index.get());
        Ok(())
    }

    fn has_piece(&self, piece_index: ValidPieceIndex) -> anyhow::Result<bool> {
        Ok(self.cache.is_verified(piece_index.get()))
    }

    fn remove_file(&self, _file_id: usize, _filename: &Path) -> anyhow::Result<()> {
        Ok(())
    }

    fn ensure_file_length(&self, _file_id: usize, _length: u64) -> anyhow::Result<()> {
        Ok(())
    }

    fn take(&self) -> anyhow::Result<Box<dyn TorrentStorage>> {
        Ok(Box::new(CacheStorage { cache: self.cache.clone(), file_infos: self.file_infos.clone() }))
    }

    fn init(&mut self, _shared: &ManagedTorrentShared, _metadata: &TorrentMetadata) -> anyhow::Result<()> {
        Ok(())
    }

    fn remove_directory_if_empty(&self, _path: &Path) -> anyhow::Result<()> {
        Ok(())
    }
}
