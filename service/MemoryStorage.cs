// Куски торрента — только в памяти, как кэш TorrServer: на диск телевизора
// ничего не пишем (мало места, износ флеш-памяти). MonoTorrent пишет и читает
// через IPieceWriter — это он и есть (MemoryStorage), а данные каждого торрента
// лежат в своём PieceStore: кусок целиком в своём буфере вне кучи .NET
// (PieceBuffer), лимит — «Размер кэша».
//
// Места не хватает — вытесняем проверенный кусок, который дольше всех не
// трогали и который не нужен ни одному читателю (окно вокруг позиции, см.
// TorrEngine.EnsureStore). Таких нет — кусок из окна второстепенного читателя
// (мягкая защита): иначе каждый открытый читатель (предзагрузка рядом с
// плеером) добавлял к памяти своё окно, и на телевизоре с 1,5 ГБ службу
// закрывала система. Сверх лимита — только окно главного читателя, куски под
// позициями читателей и недокачанное за последние 30 с. Вытеснили — об этом
// узнаёт TorrEngine и снимает бит куска в bitfield MonoTorrent: иначе тот
// считал бы кусок скачанным и не стал бы качать его снова при перемотке назад.
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Threading;
using MonoTorrent;
using MonoTorrent.PieceWriter;
using ReusableTasks;

namespace TorrStreamTorrServer
{
    public class PieceStore
    {
        // Недокачанный кусок вне окон читателей, который так долго не трогали,
        // тоже можно выкинуть: запрос к нему отменили (перемотка), а память он
        // держит — у раздач с кусками по 8–16 МБ это заметно
        const long StaleUnverifiedMs = 30000;

        class Slot
        {
            public PieceBuffer Data;
            public bool Verified;
            public long Touched;     // Now() последнего обращения, мс
            public int Written;      // байт записано — сколько скачано (для /cache)
            public Coverage Got;     // какие байты куска уже пришли (ResponsiveMode)
        }

        /// <summary>
        /// Какие байты куска записаны: блоки по 16 КБ целиком, а блок на стыке
        /// файлов MonoTorrent пишет двумя частями — для них отрезки. Повторно
        /// присланный блок не считается дважды
        /// </summary>
        sealed class Coverage
        {
            const int Block = 16384;
            readonly int size;
            readonly bool[] full;
            readonly Dictionary<int, List<int[]>> part = new Dictionary<int, List<int[]>>();
            // Ядра Rust (RustKernels): отрезки [начало, конец) всего куска парами — без
            // списков и сортировки на каждую запись
            readonly bool rust = RustKernels.Enabled;
            int[] ranges;
            int count;

            public Coverage(int size)
            {
                this.size = size;
                if (rust) ranges = new int[8];
                else full = new bool[(size + Block - 1) / Block];
            }

            int BlockLen(int b) { return Math.Min(Block, size - b * Block); }

            public void Mark(int off, int len)
            {
                int end = Math.Min(size, off + len);
                if (rust)
                {
                    if (end > off)
                    {
                        int n = RustKernels.Mark(ref ranges, count, off, end);
                        if (n >= 0) count = n;
                    }
                    return;
                }
                while (off < end)
                {
                    int b = off / Block, bs = b * Block, blen = BlockLen(b);
                    int st = off - bs, en = Math.Min(end - bs, blen);
                    if (!full[b])
                    {
                        if (st == 0 && en == blen) { full[b] = true; part.Remove(b); }
                        else
                        {
                            if (!part.TryGetValue(b, out var iv)) part[b] = iv = new List<int[]>();
                            iv.Add(new[] { st, en });
                            iv.Sort((x, y) => x[0].CompareTo(y[0]));
                            var merged = new List<int[]>();
                            foreach (var x in iv)
                            {
                                if (merged.Count > 0 && x[0] <= merged[merged.Count - 1][1])
                                    merged[merged.Count - 1][1] = Math.Max(merged[merged.Count - 1][1], x[1]);
                                else merged.Add(new[] { x[0], x[1] });
                            }
                            if (merged.Count == 1 && merged[0][0] == 0 && merged[0][1] >= blen) { full[b] = true; part.Remove(b); }
                            else part[b] = merged;
                        }
                    }
                    off = bs + en;
                }
            }

            /// <summary>Сколько байт записано подряд с этого места куска</summary>
            public int From(int off)
            {
                if (rust) return RustKernels.From(ranges, count, off);
                int pos = off;
                while (pos < size)
                {
                    int b = pos / Block, bs = b * Block;
                    if (full[b]) { pos = bs + BlockLen(b); continue; }
                    if (part.TryGetValue(b, out var iv))
                        foreach (var x in iv)
                            if (x[0] <= pos - bs && x[1] > pos - bs) { pos = bs + x[1]; break; }
                    break;
                }
                return pos - off;
            }
        }

        /// <summary>Кусок в памяти — для /cache и страницы отладки</summary>
        public struct PieceInfo
        {
            public int Id;
            public bool Verified;
            public int Size;         // скачано байт; проверен — весь кусок
            public int Length;       // длина куска (последний короче)
        }

        public readonly int PieceLength;
        public readonly int PieceCount;
        public readonly long TotalSize;
        readonly object sync = new object();
        readonly Dictionary<int, Slot> slots = new Dictionary<int, Slot>();
        readonly Stack<PieceBuffer> spare = new Stack<PieceBuffer>();
        // Служебный кэш: начало и конец файла, который смотрят (заголовок, индекс
        // MKV / moov MP4) — в Capacity не считаются и не вытесняются (SetPinned)
        HashSet<int> pinned = new HashSet<int>();
        long capacity;
        bool disposed;

        public const int ProtectNone = 0, ProtectSoft = 1, ProtectHard = 2;
        /// <summary>
        /// Нужен ли кусок читателям (TorrEngine): ProtectHard — не вытеснять,
        /// ProtectSoft — только когда вытеснить больше нечего
        /// </summary>
        public Func<int, int> Protection = _ => ProtectNone;
        // Сколько свободных буферов держать под следующие куски. Остальные — сборщику
        // мусора: после пика (несколько читателей разом) их набиралось на десятки
        // мегабайт, и процесс держал их до закрытия торрента
        const int SpareKeep = 2;
        /// <summary>Кусок вытеснен — снять бит в MonoTorrent (зовётся вне блокировки)</summary>
        public Action<int> Evicted = _ => { };

        public PieceStore(int pieceLength, int pieceCount, long totalSize, long capacity)
        {
            PieceLength = pieceLength;
            PieceCount = pieceCount;
            TotalSize = totalSize;
            this.capacity = capacity;
        }

        static readonly System.Diagnostics.Stopwatch clock = System.Diagnostics.Stopwatch.StartNew();
        static long Now() { return clock.ElapsedMilliseconds; }

        public long Capacity
        {
            get { lock (sync) return capacity; }
            set { lock (sync) capacity = value; }
        }

        /// <summary>Сколько скачано байт в памяти (у TorrServer это cache.Filled)</summary>
        public long Downloaded
        {
            get
            {
                lock (sync)
                {
                    long sum = 0;
                    foreach (var kv in slots)
                        if (!pinned.Contains(kv.Key)) sum += kv.Value.Verified ? PieceSize(kv.Key) : kv.Value.Written;
                    return sum;
                }
            }
        }

        /// <summary>Сколько байт держат куски (выделенные буферы)</summary>
        public long Filled
        {
            get { lock (sync) return (long)UnpinnedCount() * PieceLength; }
        }

        /// <summary>Сколько скачано в закреплённых кусках (начало и конец файла)</summary>
        public long PinnedBytes
        {
            get
            {
                lock (sync)
                {
                    long sum = 0;
                    foreach (var kv in slots)
                        if (pinned.Contains(kv.Key)) sum += kv.Value.Verified ? PieceSize(kv.Key) : kv.Value.Written;
                    return sum;
                }
            }
        }

        int UnpinnedCount()
        {
            int n = 0;
            foreach (var k in slots.Keys) if (!pinned.Contains(k)) n++;
            return n;
        }

        /// <summary>Какие куски держать отдельно от кэша (прежние становятся обычными)</summary>
        public void SetPinned(IEnumerable<int> pieces)
        {
            var set = new HashSet<int>(pieces);
            lock (sync) pinned = set;
        }

        public bool IsPinned(int piece) { lock (sync) return pinned.Contains(piece); }

        int PieceSize(int piece)
        {
            if (piece == PieceCount - 1)
            {
                long rest = TotalSize - (long)piece * PieceLength;
                return (int)rest;
            }
            return PieceLength;
        }

        /// <summary>Запись блока от MonoTorrent: смещение — от начала торрента</summary>
        public void Write(long offset, ReadOnlySpan<byte> data)
        {
            List<int> evicted = null;
            lock (sync)
            {
                if (disposed) return;
                while (data.Length > 0)
                {
                    int piece = (int)(offset / PieceLength);
                    int inPiece = (int)(offset - (long)piece * PieceLength);
                    int n = Math.Min(data.Length, PieceLength - inPiece);
                    Slot slot;
                    if (!slots.TryGetValue(piece, out slot))
                    {
                        slot = new Slot { Data = Allocate(piece, ref evicted) };
                        slots[piece] = slot;
                    }
                    data.Slice(0, n).CopyTo(slot.Data.Span(inPiece, n));
                    slot.Touched = Now();
                    slot.Written = Math.Min(PieceSize(piece), slot.Written + n);
                    (slot.Got ?? (slot.Got = new Coverage(PieceSize(piece)))).Mark(inPiece, n);
                    offset += n;
                    data = data.Slice(n);
                }
                // Читатель в ResponsiveMode ждёт блоки, а не весь кусок
                Monitor.PulseAll(sync);
            }
            if (evicted != null)
                foreach (int p in evicted) Evicted(p);
        }

        /// <summary>
        /// Чтение для MonoTorrent (проверка хэша, отдача пирам): сколько байт есть
        /// подряд с этого места. Кусок вытеснен — меньше, чем просили
        /// </summary>
        public int Read(long offset, Span<byte> dst)
        {
            lock (sync) return ReadLocked(offset, dst, false);
        }

        /// <summary>
        /// ResponsiveMode, как у TorrServer: для плеера — сколько байт этого куска
        /// пришло подряд с этого места, не дожидаясь проверки всего куска
        /// </summary>
        public int ReadAvailable(long offset, Span<byte> dst)
        {
            lock (sync)
            {
                int piece = (int)(offset / PieceLength);
                int inPiece = (int)(offset - (long)piece * PieceLength);
                int n = Math.Min(dst.Length, AvailableLocked(piece, inPiece));
                if (n <= 0) return 0;
                Slot slot = slots[piece];
                slot.Data.Span(inPiece, n).CopyTo(dst);
                slot.Touched = Now();
                return n;
            }
        }

        int AvailableLocked(int piece, int inPiece)
        {
            Slot slot;
            if (!slots.TryGetValue(piece, out slot)) return 0;
            if (slot.Verified) return PieceSize(piece) - inPiece;
            return slot.Got != null ? slot.Got.From(inPiece) : 0;
        }

        /// <summary>Ждать хотя бы байт с этого места не дольше timeoutMs (ResponsiveMode)</summary>
        public bool WaitAvailable(long offset, int timeoutMs)
        {
            int piece = (int)(offset / PieceLength);
            int inPiece = (int)(offset - (long)piece * PieceLength);
            lock (sync)
            {
                if (AvailableLocked(piece, inPiece) > 0) return true;
                if (disposed) return false;
                Monitor.Wait(sync, timeoutMs);
                return AvailableLocked(piece, inPiece) > 0;
            }
        }

        /// <summary>То же, но только из проверенных кусков — для плеера</summary>
        public int ReadVerified(long offset, Span<byte> dst)
        {
            lock (sync) return ReadLocked(offset, dst, true);
        }

        int ReadLocked(long offset, Span<byte> dst, bool verifiedOnly)
        {
            int done = 0;
            while (dst.Length > 0)
            {
                int piece = (int)(offset / PieceLength);
                int inPiece = (int)(offset - (long)piece * PieceLength);
                Slot slot;
                if (!slots.TryGetValue(piece, out slot) || (verifiedOnly && !slot.Verified)) break;
                int n = Math.Min(dst.Length, PieceSize(piece) - inPiece);
                if (n <= 0) break;
                slot.Data.Span(inPiece, n).CopyTo(dst);
                slot.Touched = Now();
                done += n;
                offset += n;
                dst = dst.Slice(n);
            }
            return done;
        }

        /// <summary>
        /// MonoTorrent проверил хэш куска (TorrentManager.PieceHashed). true — кусок
        /// был в памяти с данными (а не начальная проверка пустого торрента)
        /// </summary>
        public bool MarkHashed(int piece, bool passed)
        {
            lock (sync)
            {
                Slot slot;
                bool had = slots.TryGetValue(piece, out slot) && slot.Written > 0;
                if (slot != null)
                {
                    slot.Verified = passed;
                    slot.Touched = Now();
                    if (!passed) { slot.Written = 0; slot.Got = null; }   // скачается заново
                }
                Monitor.PulseAll(sync);
                return had;
            }
        }

        public bool IsVerified(int piece)
        {
            lock (sync)
            {
                Slot slot;
                return slots.TryGetValue(piece, out slot) && slot.Verified;
            }
        }

        /// <summary>Ждать проверенный кусок не дольше timeoutMs; true — есть</summary>
        public bool WaitVerified(int piece, int timeoutMs)
        {
            lock (sync)
            {
                Slot slot;
                if (slots.TryGetValue(piece, out slot) && slot.Verified) return true;
                if (disposed) return false;
                Monitor.Wait(sync, timeoutMs);
                return slots.TryGetValue(piece, out slot) && slot.Verified;
            }
        }

        /// <summary>Сколько байт подряд скачано и проверено с этого места (не дальше limit)</summary>
        public long VerifiedRun(long offset, long limit)
        {
            lock (sync)
            {
                long end = Math.Min(TotalSize, offset + limit), pos = offset;
                while (pos < end)
                {
                    int piece = (int)(pos / PieceLength);
                    Slot slot;
                    if (!slots.TryGetValue(piece, out slot) || !slot.Verified) break;
                    pos = (long)(piece + 1) * PieceLength;
                }
                return Math.Max(0, Math.Min(pos, end) - offset);
            }
        }

        /// <summary>Сколько байт есть подряд с этого места (и непроверенных), не дальше limit</summary>
        public long AvailableRun(long offset, long limit)
        {
            lock (sync)
            {
                long end = Math.Min(TotalSize, offset + limit), pos = offset;
                while (pos < end)
                {
                    int piece = (int)(pos / PieceLength);
                    int inPiece = (int)(pos - (long)piece * PieceLength);
                    int got = AvailableLocked(piece, inPiece);
                    if (got <= 0) break;
                    pos += got;
                    if (inPiece + got < PieceSize(piece)) break;   // кусок дальше не докачан
                }
                return Math.Max(0, Math.Min(pos, end) - offset);
            }
        }

        /// <summary>Куски в памяти по порядку (для /cache)</summary>
        public List<PieceInfo> Snapshot()
        {
            lock (sync)
            {
                var list = new List<PieceInfo>(slots.Count);
                foreach (var kv in slots)
                {
                    int len = PieceSize(kv.Key);
                    list.Add(new PieceInfo { Id = kv.Key, Verified = kv.Value.Verified, Length = len, Size = kv.Value.Verified ? len : kv.Value.Written });
                }
                list.Sort((a, b) => a.Id.CompareTo(b.Id));
                return list;
            }
        }

        public void Dispose()
        {
            lock (sync)
            {
                if (disposed) return;
                disposed = true;
                FreeAllLocked();
                Monitor.PulseAll(sync);
            }
            GC.SuppressFinalize(this);
        }

        // Забыли Dispose — буферы не должны остаться в памяти навсегда
        ~PieceStore() { FreeAllLocked(); }

        void FreeAllLocked()
        {
            foreach (var slot in slots.Values) slot.Data.Free();
            slots.Clear();
            while (spare.Count > 0) spare.Pop().Free();
        }

        // Буфер вытесненного куска — в запас под следующий или сразу системе
        void Release(PieceBuffer data)
        {
            if (spare.Count < SpareKeep) spare.Push(data);
            else data.Free();
        }

        // Буфер под новый кусок; не влезает в лимит — сначала вытеснить.
        // Вытеснить нечего (всё нужно читателям) — всё равно выделяем: лимит
        // мягкий, а размер окна читателей и так от него считается
        PieceBuffer Allocate(int piece, ref List<int> evicted)
        {
            // Закреплённый кусок места в кэше не занимает — и ничего не вытесняет
            if (!pinned.Contains(piece))
                EvictDownTo(capacity - PieceLength, piece, ref evicted);
            PieceBuffer data = spare.Count > 0 ? spare.Pop() : new PieceBuffer(PieceLength);
            while (spare.Count > SpareKeep) spare.Pop().Free();
            return data;
        }

        // Вытеснять, пока незакреплённые куски занимают больше target байт: сначала
        // никому не нужные, затем окна второстепенных читателей. Под sync
        void EvictDownTo(long target, int forPiece, ref List<int> evicted)
        {
            if (RustKernels.Enabled && EvictWithKernels(target, forPiece, ref evicted)) return;
            while ((long)UnpinnedCount() * PieceLength > target)
            {
                int victim = PickVictim(forPiece, ProtectNone);
                if (victim < 0) victim = PickVictim(forPiece, ProtectSoft);
                if (victim < 0) break;
                var data = slots[victim].Data;
                slots.Remove(victim);
                Release(data);
                (evicted ?? (evicted = new List<int>())).Add(victim);
            }
        }

        long[] victims = new long[48];

        // То же, что цикл EvictDownTo, за один проход: кандидаты — те, кого выбрал бы
        // PickVictim (ProtectNone, затем ProtectSoft; проверенные раньше; самые давние
        // раньше; при равенстве — первый в slots), порядок — ядром Rust. false — не влезло
        bool EvictWithKernels(long target, int forPiece, ref List<int> evicted)
        {
            int unpinned = UnpinnedCount();
            int need = target < 0 ? unpinned : unpinned - (int)Math.Min(int.MaxValue, target / PieceLength);
            if (need <= 0) return true;
            if (victims.Length < slots.Count * 3) victims = new long[slots.Count * 3 * 2];
            long now = Now();
            int n = 0;
            foreach (var kv in slots)
            {
                if (kv.Key == forPiece || pinned.Contains(kv.Key)) continue;
                var s = kv.Value;
                if (!s.Verified && now - s.Touched < StaleUnverifiedMs) continue;
                int protection = Protection(kv.Key);
                if (protection > ProtectSoft) continue;
                // Порядок: защита, затем непроверенный, затем время обращения (мс с запуска)
                victims[n * 3] = ((long)(protection * 2 + (s.Verified ? 0 : 1)) << 56) | (s.Touched & 0xFFFFFFFFFFFFFFL);
                victims[n * 3 + 1] = 0;
                victims[n * 3 + 2] = kv.Key;
                n++;
            }
            int got = RustKernels.TakeSmallest(victims, n, need, long.MaxValue);
            if (got < 0) return false;
            for (int i = 0; i < got; i++)
            {
                int victim = (int)victims[i * 3 + 2];
                var data = slots[victim].Data;
                slots.Remove(victim);
                Release(data);
                (evicted ?? (evicted = new List<int>())).Add(victim);
            }
            return true;
        }

        /// <summary>
        /// Отдать память сейчас (нехватка памяти у системы): вытеснить всё, что не
        /// под жёсткой защитой, сверх target байт (0 — всё такое), и свободные буферы.
        /// Байт освобождено
        /// </summary>
        public long Shrink(long target)
        {
            List<int> evicted = null;
            long freed;
            lock (sync)
            {
                if (disposed) return 0;
                long before = (long)(slots.Count + spare.Count) * PieceLength;
                EvictDownTo(Math.Max(0, target), -1, ref evicted);
                while (spare.Count > 0) spare.Pop().Free();
                freed = before - (long)slots.Count * PieceLength;
            }
            if (evicted != null)
                foreach (int p in evicted) Evicted(p);
            return freed;
        }

        int PickVictim(int forPiece, int maxProtection)
        {
            long now = Now();
            int best = -1;
            long bestTouched = long.MaxValue;
            bool bestVerified = false;
            foreach (var kv in slots)
            {
                if (kv.Key == forPiece || pinned.Contains(kv.Key)) continue;
                var s = kv.Value;
                if (!s.Verified && now - s.Touched < StaleUnverifiedMs) continue;
                if (Protection(kv.Key) > maxProtection) continue;
                // Проверенные — в первую очередь, среди них — самый давний
                if (best < 0 || (s.Verified && !bestVerified) || (s.Verified == bestVerified && s.Touched < bestTouched))
                {
                    best = kv.Key;
                    bestTouched = s.Touched;
                    bestVerified = s.Verified;
                }
            }
            return best;
        }
    }

    /// <summary>
    /// Буфер куска вне кучи .NET. Куски по 0,25–16 МБ в byte[] попадали в кучу
    /// больших объектов, и после закрытия торрента сборщик мусора держал её у себя:
    /// на VPS (.NET 8) живая куча 1 МБ, а закоммичено ~55 МБ — процесс 182 МБ против
    /// 6 МБ «после» у Rust. Здесь память возвращается системе сразу при Free.
    /// Linux — mmap/munmap (не зависит от порога mmap в glibc: тот после первого
    /// free растёт, и куски оседали бы в аренах malloc); прочие ОС и мелкие куски —
    /// Marshal.AllocHGlobal. Все обращения — под блокировкой PieceStore
    /// </summary>
    public sealed unsafe class PieceBuffer
    {
        const int MmapFrom = 256 * 1024;
        const int PROT_READ = 1, PROT_WRITE = 2, MAP_PRIVATE = 2, MAP_ANONYMOUS = 0x20;
        // MAP_ANONYMOUS = 0x20 — у x86, x64, ARM; на прочих (MIPS…) — AllocHGlobal
        static bool useMmap = RuntimeInformation.IsOSPlatform(OSPlatform.Linux) &&
            (RuntimeInformation.ProcessArchitecture == Architecture.Arm || RuntimeInformation.ProcessArchitecture == Architecture.Arm64 ||
             RuntimeInformation.ProcessArchitecture == Architecture.X86 || RuntimeInformation.ProcessArchitecture == Architecture.X64);

        [DllImport("libc.so.6", EntryPoint = "mmap")]
        static extern IntPtr Mmap(IntPtr addr, UIntPtr length, int prot, int flags, int fd, IntPtr offset);
        [DllImport("libc.so.6", EntryPoint = "munmap")]
        static extern int Munmap(IntPtr addr, UIntPtr length);

        IntPtr ptr;
        readonly bool mapped;
        public readonly int Length;

        public PieceBuffer(int length)
        {
            Length = length;
            if (useMmap && length >= MmapFrom)
            {
                try
                {
                    var p = Mmap(IntPtr.Zero, (UIntPtr)(uint)length, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, IntPtr.Zero);
                    if (p != new IntPtr(-1) && p != IntPtr.Zero) { ptr = p; mapped = true; return; }
                }
                catch (Exception) { useMmap = false; }   // нет libc.so.6 — дальше без mmap
            }
            ptr = Marshal.AllocHGlobal(length);   // нет памяти — OutOfMemoryException, как у new byte[]
        }

        public Span<byte> Span(int offset, int length)
        {
            if (ptr == IntPtr.Zero) throw new ObjectDisposedException("PieceBuffer");
            if ((uint)offset > (uint)Length || (uint)length > (uint)(Length - offset)) throw new ArgumentOutOfRangeException(nameof(offset));
            return new Span<byte>((byte*)ptr + offset, length);
        }

        public void Free()
        {
            var p = ptr;
            if (p == IntPtr.Zero) return;
            ptr = IntPtr.Zero;
            if (mapped) Munmap(p, (UIntPtr)(uint)Length);
            else Marshal.FreeHGlobal(p);
        }
    }

    /// <summary>
    /// IPieceWriter для MonoTorrent: файлы торрента → PieceStore этого торрента.
    /// Какой торрент — по пути файла (у каждого свой каталог, TorrEngine.Resolve)
    /// </summary>
    public class MemoryStorage : IPieceWriter
    {
        readonly Func<ITorrentManagerFile, PieceStore> resolve;

        public MemoryStorage(Func<ITorrentManagerFile, PieceStore> resolve)
        {
            this.resolve = resolve;
        }

        public int OpenFiles => 0;
        public int MaximumOpenFiles => 0;

        public ReusableTask CloseAsync(ITorrentManagerFile file) => ReusableTask.CompletedTask;
        // Файлов «нет»: при запуске MonoTorrent не проверяет хэши — проверять нечего
        public ReusableTask<bool> ExistsAsync(ITorrentManagerFile file) => ReusableTask.FromResult(false);
        public ReusableTask FlushAsync(ITorrentManagerFile file) => ReusableTask.CompletedTask;
        public ReusableTask MoveAsync(ITorrentManagerFile file, string fullPath, bool overwrite) => ReusableTask.CompletedTask;
        public ReusableTask SetMaximumOpenFilesAsync(int maximumOpenFiles) => ReusableTask.CompletedTask;

        public ReusableTask<int> ReadAsync(ITorrentManagerFile file, long offset, Memory<byte> buffer)
        {
            var store = resolve(file);
            if (store == null) return ReusableTask.FromResult(0);
            return ReusableTask.FromResult(store.Read(file.OffsetInTorrent + offset, buffer.Span));
        }

        public ReusableTask WriteAsync(ITorrentManagerFile file, long offset, ReadOnlyMemory<byte> buffer)
        {
            var store = resolve(file);
            if (store != null) store.Write(file.OffsetInTorrent + offset, buffer.Span);
            return ReusableTask.CompletedTask;
        }

        public void Dispose() { }
    }
}
