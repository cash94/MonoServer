// Кэш в памяти — как PieceStore (MemoryStorage.cs) у C#-версии: «Размер кэша» на
// торрент, окно главного читателя и байты под позициями читателей не вытесняются
// (hard), окна прочих — в последнюю очередь (soft); начало и конец смотрящегося файла
// (pinned) не вытесняются тоже, но место занимают в том же лимите: окно меньше на них.
// Память занимают блоки по 256 КБ, а не целые куски: кусок бывает и 16, и 32 МБ, и
// прочитанное его начало уходит, пока остальное ещё качается, а от последнего куска
// окна в памяти только то, что в окно попало. Расход от размера куска не зависит.
// Вытесняет движок (Engine::evict): rqbit забывает блоки (forget_chunks), мы отдаём их
// память. Кэши принадлежат фабрике — по info hash торрента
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

/// Чем кэш берёт и отдаёт память: доля, которую форк rqbit поручает одному пиру
const BLOCK: u32 = 256 * 1024;
const CHUNK: u32 = 16 * 1024;
const BLOCK_CHUNKS: u32 = BLOCK / CHUNK;
/// Сколько свободных блоков держать наготове
const POOL_MAX: u64 = 1 << 20;
/// Вытесняем сразу с запасом — не по блоку на каждый пришедший
pub const EVICT_SLACK: u64 = 1 << 20;

/// Байты торрента [начало, конец)
pub type Bytes = std::ops::Range<u64>;

fn clock() -> u64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

struct Block {
    data: Box<[u8]>,
    /// Какие 16 КБ пришли
    got: u16,
    touched: u64,
}

impl Block {
    fn size(&self) -> u64 {
        self.data.len() as u64
    }
    fn chunks(&self) -> u32 {
        (self.data.len() as u32).div_ceil(CHUNK)
    }
    fn written(&self) -> u64 {
        if self.full() {
            self.size()
        } else {
            (self.got.count_ones() as u64 * CHUNK as u64).min(self.size())
        }
    }
    fn full(&self) -> bool {
        self.got.count_ones() >= self.chunks()
    }
}

#[derive(Default)]
struct Slot {
    blocks: Vec<Option<Block>>,
    /// Хэш сошёлся, и с тех пор ничего не вытеснено
    verified: bool,
}

#[derive(Default)]
struct State {
    slots: HashMap<u32, Slot>,
    pinned: Vec<Bytes>,
    hard: Vec<Bytes>,
    soft: Vec<Bytes>,
    capacity: u64,
    /// Сколько держат все блоки, с закреплёнными
    used: u64,
    closed: bool,
}

fn overlaps(list: &[Bytes], r: &Bytes) -> bool {
    list.iter().any(|x| x.start < r.end && r.start < x.end)
}

impl State {
    fn protection(&self, r: &Bytes) -> u8 {
        if overlaps(&self.hard, r) {
            PROTECT_HARD
        } else if overlaps(&self.soft, r) {
            PROTECT_SOFT
        } else {
            PROTECT_NONE
        }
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

/// Свободные блоки: вытесненный отдаёт память следующему, а не munmap + mmap +
/// обнуление страниц каждый раз (как пул TorrCrab). Закрытие торрента опустошает пул
#[derive(Default)]
struct Pool {
    blocks: Vec<Box<[u8]>>,
}

impl Pool {
    // Не обнуляем: читается только то, что пришло
    fn take(pool: &Mutex<Pool>, len: usize) -> Box<[u8]> {
        let reused = if len == BLOCK as usize { pool.lock().blocks.pop() } else { None };
        reused.unwrap_or_else(|| vec![0u8; len].into_boxed_slice())
    }

    fn give(pool: &Mutex<Pool>, b: Box<[u8]>) {
        let mut g = pool.lock();
        if b.len() == BLOCK as usize && (g.blocks.len() as u64 + 1) * BLOCK as u64 <= POOL_MAX {
            g.blocks.push(b);
        }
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

    pub fn set_protect(&self, hard: Vec<Bytes>, soft: Vec<Bytes>) {
        let mut g = self.st.lock();
        g.hard = hard;
        g.soft = soft;
    }

    /// Что держать, где бы ни стоял читатель (прежнее становится обычным)
    pub fn set_pinned(&self, ranges: Vec<Bytes>) {
        self.st.lock().pinned = ranges;
        self.wake.notify_one();
    }

    fn block_range(&self, p: u32, b: usize, len: u64) -> Bytes {
        let start = p as u64 * self.piece_len as u64 + b as u64 * BLOCK as u64;
        start..start + len
    }

    // Все блоки: кусок, номер в нём, закреплён ли, сам блок
    fn blocks<'a>(&'a self, g: &'a State) -> impl Iterator<Item = (u32, usize, bool, &'a Block)> + 'a {
        g.slots.iter().flat_map(move |(p, s)| {
            s.blocks.iter().enumerate().filter_map(move |(i, b)| {
                let b = b.as_ref()?;
                Some((*p, i, overlaps(&g.pinned, &self.block_range(*p, i, b.size())), b))
            })
        })
    }

    /// Сколько скачано байт в незакреплённых блоках (cache.Filled у TorrServer)
    pub fn downloaded(&self) -> u64 {
        let g = self.st.lock();
        self.blocks(&g).filter(|b| !b.2).map(|b| b.3.written()).sum()
    }

    /// Сколько байт держат незакреплённые блоки
    pub fn filled(&self) -> u64 {
        self.unpinned(&self.st.lock())
    }

    fn unpinned(&self, g: &State) -> u64 {
        self.blocks(g).filter(|b| !b.2).map(|b| b.3.size()).sum()
    }

    /// Сколько скачано в закреплённых блоках
    pub fn pinned_bytes(&self) -> u64 {
        let g = self.st.lock();
        self.blocks(&g).filter(|b| b.2).map(|b| b.3.written()).sum()
    }

    pub fn is_verified(&self, p: u32) -> bool {
        self.st.lock().slots.get(&p).is_some_and(|s| s.verified)
    }

    /// Сколько байт подряд готово к чтению с абсолютного смещения (не больше limit).
    /// unchecked — читатель берёт блоки, не дожидаясь проверки куска
    pub fn ready_run(&self, offset: u64, limit: u64, unchecked: bool) -> u64 {
        let g = self.st.lock();
        let pl = self.piece_len as u64;
        let mut at = offset;
        while at - offset < limit && at < self.total {
            let p = (at / pl) as u32;
            let Some(s) = g.slots.get(&p) else { break };
            let piece_end = p as u64 * pl + self.piece_size(p) as u64;
            if s.verified {
                at = piece_end;
                continue;
            }
            let b = ((at % pl) / BLOCK as u64) as usize;
            match s.blocks.get(b) {
                Some(Some(block)) if unchecked && block.full() => at = self.block_range(p, b, block.size()).end,
                _ => break,
            }
        }
        (at - offset).min(limit)
    }

    pub fn snapshot(&self) -> Vec<PieceInfo> {
        let g = self.st.lock();
        let mut v: Vec<PieceInfo> = g
            .slots
            .iter()
            .map(|(k, s)| PieceInfo {
                id: *k,
                verified: s.verified,
                length: self.piece_size(*k),
                size: s.blocks.iter().flatten().map(|b| b.written()).sum::<u64>() as u32,
            })
            .collect();
        v.sort_by_key(|p| p.id);
        v
    }

    fn excess(&self, g: &State) -> u64 {
        if g.closed {
            return 0;
        }
        g.used.saturating_sub(g.capacity)
    }

    /// Сколько памяти держат закреплённые блоки вне этих байтов
    pub fn pinned_outside(&self, window: &Bytes) -> u64 {
        let g = self.st.lock();
        let mut sum = 0;
        for (p, s) in &g.slots {
            let start = *p as u64 * self.piece_len as u64;
            // Целые куски мимо закреплённого — без перебора их блоков
            if !overlaps(&g.pinned, &(start..start + self.piece_len as u64)) {
                continue;
            }
            for (i, b) in s.blocks.iter().enumerate() {
                let Some(b) = b else { continue };
                let r = self.block_range(*p, i, b.size());
                if overlaps(&g.pinned, &r) && !(r.start < window.end && window.start < r.end) {
                    sum += b.size();
                }
            }
        }
        sum
    }

    /// Вытеснить сверх «Размера кэша»: сначала никому не нужное, самое давнее, затем
    /// окна второстепенных читателей. rqbit забывает блоки (не те, что нужны потоку, и не
    /// в куске, который пишется или проверяется) — их память отдаём мы.
    /// Сколько байт вытеснено
    pub fn evict(&self, torrent: &Arc<ManagedTorrent>) -> u64 {
        // Куски, от которых можно взять часть, и те, что отдаются только целиком
        let (parts, whole) = {
            let g = self.st.lock();
            let excess = self.excess(&g);
            if excess == 0 {
                return 0;
            }
            let mut c: Vec<(u8, u64, u32, u32, u64)> = Vec::new();
            let mut held: HashSet<u32> = HashSet::new();
            for (p, i, pinned, b) in self.blocks(&g) {
                let prot = g.protection(&self.block_range(p, i, b.size()));
                if pinned || prot == PROTECT_HARD {
                    held.insert(p);
                } else {
                    c.push((prot, b.touched, p, i as u32, b.size()));
                }
            }
            c.sort_unstable();
            let mut sum = 0;
            let mut take: Vec<(u32, u32)> = Vec::new();
            for (_, _, p, i, size) in c {
                if sum >= excess + EVICT_SLACK {
                    break;
                }
                sum += size;
                take.push((p, i));
            }
            take.sort_unstable();
            let mut parts: Vec<(u32, std::ops::Range<u32>)> = Vec::new();
            for (p, i) in take {
                let chunks = i * BLOCK_CHUNKS..((i + 1) * BLOCK_CHUNKS).min(self.piece_size(p).div_ceil(CHUNK));
                match parts.last_mut() {
                    Some((last, r)) if *last == p && r.end == chunks.start => r.end = chunks.end,
                    _ => parts.push((p, chunks)),
                }
            }
            let mut whole: Vec<u32> = parts.iter().map(|x| x.0).filter(|p| !held.contains(p)).collect();
            whole.dedup();
            (parts, whole)
        };
        let mut freed = 0;
        let mut gone: HashSet<u32> = HashSet::new();
        torrent.forget_chunks(&parts, |n| {
            let (p, chunks) = &parts[n];
            gone.insert(*p);
            freed += self.release(*p, chunks);
        });
        // Часть куска не отдали: его читают только проверенным. Целиком — можно,
        // если он уже никому не нужен
        let whole: Vec<(u32, std::ops::Range<u32>)> = whole
            .into_iter()
            .filter(|p| !gone.contains(p))
            .map(|p| (p, 0..self.piece_size(p).div_ceil(CHUNK)))
            .collect();
        if !whole.is_empty() {
            torrent.forget_chunks(&whole, |n| freed += self.release(whole[n].0, &whole[n].1));
        }
        freed
    }

    // Под блокировкой торрента в rqbit: ни записи, ни чтения этих блоков сейчас нет
    fn release(&self, p: u32, chunks: &std::ops::Range<u32>) -> u64 {
        let mut g = self.st.lock();
        let Some(s) = g.slots.get_mut(&p) else { return 0 };
        let mut freed = 0;
        for i in chunks.start / BLOCK_CHUNKS..chunks.end.div_ceil(BLOCK_CHUNKS) {
            if let Some(b) = s.blocks.get_mut(i as usize).and_then(Option::take) {
                freed += b.size();
                Pool::give(&self.pool, b.data);
            }
        }
        s.verified = false;
        if s.blocks.iter().all(Option::is_none) {
            g.slots.remove(&p);
        }
        g.used -= freed;
        freed
    }

    /// Торрент закрыт: память — сразу
    pub fn close(&self) {
        let mut g = self.st.lock();
        g.closed = true;
        g.slots = HashMap::new();
        g.pinned = Vec::new();
        g.used = 0;
    }

    fn touch_read(&self, abs: u64, buf: &mut [u8]) -> anyhow::Result<()> {
        let pl = self.piece_len as u64;
        let now = clock();
        let mut g = self.st.lock();
        let mut at = abs;
        let mut done = 0usize;
        while done < buf.len() {
            let p = (at / pl) as u32;
            let inp = (at % pl) as u32;
            let b = g
                .slots
                .get_mut(&p)
                .and_then(|s| s.blocks.get_mut((inp / BLOCK) as usize))
                .and_then(Option::as_mut)
                .ok_or_else(|| anyhow::anyhow!("piece {} at {} is not in memory", p, inp))?;
            let inb = (inp % BLOCK) as usize;
            let n = (buf.len() - done).min(b.data.len().saturating_sub(inb));
            anyhow::ensure!(n > 0, "read past piece {}", p);
            buf[done..done + n].copy_from_slice(&b.data[inb..inb + n]);
            b.touched = now;
            done += n;
            at += n as u64;
        }
        Ok(())
    }

    fn write(&self, abs: u64, buf: &[u8]) -> anyhow::Result<()> {
        let pl = self.piece_len as u64;
        let now = clock();
        let mut over = false;
        {
            let mut guard = self.st.lock();
            let g = &mut *guard;
            if g.closed {
                return Ok(());
            }
            let mut at = abs;
            let mut done = 0usize;
            let mut grew = false;
            while done < buf.len() {
                let p = (at / pl) as u32;
                anyhow::ensure!(p < self.piece_count, "write past the end");
                let inp = (at % pl) as u32;
                let size = self.piece_size(p);
                anyhow::ensure!(inp < size, "write past piece {}", p);
                let s = g.slots.entry(p).or_default();
                if s.blocks.is_empty() {
                    s.blocks.resize_with(size.div_ceil(BLOCK) as usize, || None);
                }
                let i = inp / BLOCK;
                let b = s.blocks[i as usize].get_or_insert_with(|| {
                    grew = true;
                    let len = BLOCK.min(size - i * BLOCK) as usize;
                    g.used += len as u64;
                    Block { data: Pool::take(&self.pool, len), got: 0, touched: now }
                });
                let inb = (inp % BLOCK) as usize;
                let n = (buf.len() - done).min(b.data.len() - inb);
                b.data[inb..inb + n].copy_from_slice(&buf[done..done + n]);
                // 16 КБ на границе файлов пишутся по частям: пришли, когда записан их конец
                let end = inb + n;
                for c in inb / CHUNK as usize..end.div_ceil(CHUNK as usize) {
                    if end >= ((c + 1) * CHUNK as usize).min(b.data.len()) {
                        b.got |= 1 << c;
                    }
                }
                b.touched = now;
                done += n;
                at += n as u64;
            }
            if grew {
                over = self.excess(g) > 0;
            }
        }
        if over {
            self.wake.notify_one();
        }
        Ok(())
    }

    fn completed(&self, p: u32) {
        if let Some(s) = self.st.lock().slots.get_mut(&p) {
            s.verified = true;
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
    pub fn new(capacity: u64, trace: &crate::ffi::StartupTrace) -> Self {
        trace.mark(b"Rust cache: map begin\n");
        let caches = Default::default();
        trace.mark(b"Rust cache: map ok; pool begin\n");
        let pool = Default::default();
        trace.mark(b"Rust cache: pool ok; atomic capacity begin\n");
        let capacity = Arc::new(std::sync::atomic::AtomicU64::new(capacity));
        trace.mark(b"Rust cache: atomic capacity ok; notify begin\n");
        let wake = Arc::new(tokio::sync::Notify::new());
        trace.mark(b"Rust cache: notify ok\n");
        Self { caches, pool, capacity, wake }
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
        self.pool.lock().blocks.len() as u64 * BLOCK as u64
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

    fn is_in_memory(&self) -> bool {
        true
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
