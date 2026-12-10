// Вычислительные ядра на Rust (rust/kernels) для C#-версии. Tizen ниже 6 машинный
// код приложения не исполняет (ни .so, ни программу), поэтому ядра — WebAssembly:
// WebAssembly.dll переводит модуль в IL, дальше его компилирует тот же JIT .NET.
// Выгода — меньше мусора для сборщика и плотные циклы, а не скорость машинного кода.
// Модуль не загрузился или не прошёл проверку — работает прежний код на C#.
// Выключить для сравнения: MONOSERVER_KERNELS=0.
using System;
using System.Runtime.InteropServices;
using WebAssembly;
using WebAssembly.Runtime;

namespace TorrStreamTorrServer
{
    public static class RustKernels
    {
        /// <summary>Экспорты модуля (имена — как в rust/kernels/lib.rs)</summary>
        public abstract class Exports
        {
            public abstract UnmanagedMemory memory { get; }
            public abstract int ws();
            public abstract int ws_size();
            public abstract int cov_mark(int n, int cap, int start, int end);
            public abstract int cov_from(int n, int off);
            public abstract int take_smallest(int n, int take, long threshold);
        }

        static readonly object Sync = new object();
        static Instance<Exports> instance;
        static Exports k;
        static IntPtr ws;
        static int wsSize;

        /// <summary>Для журнала: включены ли ядра и почему нет</summary>
        public static string Status { get; private set; }

        public static readonly bool Enabled = Load();

        static bool Load()
        {
            try
            {
                if (Environment.GetEnvironmentVariable("MONOSERVER_KERNELS") == "0")
                {
                    Status = "выключены (MONOSERVER_KERNELS=0)";
                    return false;
                }
                using (var s = typeof(RustKernels).Assembly.GetManifestResourceStream("monoserver.kernels.wasm"))
                {
                    if (s == null) { Status = "нет модуля в сборке"; return false; }
                    instance = Compile.FromBinary<Exports>(s)(new ImportDictionary());
                }
                k = instance.Exports;
                ws = IntPtr.Add(k.memory.Start, k.ws());
                wsSize = k.ws_size();
                if (k.ws() < 0 || (long)k.ws() + wsSize > k.memory.Size || !SelfCheck())
                {
                    k = null;
                    Status = "не прошли проверку";
                    return false;
                }
                Status = "включены";
                return true;
            }
            catch (Exception e)
            {
                k = null;
                Status = "не загрузились: " + e.GetBaseException().Message;
                return false;
            }
        }

        static bool SelfCheck()
        {
            var r = new[] { 0, 10, 20, 30 };
            if (Mark(ref r, 2, 15, 20) != 2 || r[2] != 15 || r[3] != 30 || From(r, 2, 16) != 14 || From(r, 2, 12) != 0)
                return false;
            var e = new long[] { 5, 0, 0, 1, 0, 1, 5, 0, 2, 0, 9, 3 };
            return TakeSmallest(e, 4, 3, 1) == 3 && e[2] == 1 && e[5] == 0 && e[8] == 2;
        }

        /// <summary>
        /// Отметить [start, end) в отрезках ranges (пары [начало, конец) по возрастанию,
        /// count штук); места мало — массив растёт. Новое число отрезков, -1 — не влезло
        /// в рабочую область модуля
        /// </summary>
        public static int Mark(ref int[] ranges, int count, int start, int end)
        {
            lock (Sync)
            {
                while (true)
                {
                    int cap = ranges.Length / 2;
                    if (cap * 8 > wsSize) return -1;
                    Marshal.Copy(ranges, 0, ws, count * 2);
                    int n = k.cov_mark(count, cap, start, end);
                    if (n >= 0)
                    {
                        Marshal.Copy(ws, ranges, 0, n * 2);
                        return n;
                    }
                    Array.Resize(ref ranges, ranges.Length * 2);
                }
            }
        }

        /// <summary>Сколько байт отмечено подряд с off (отрезки — как у Mark)</summary>
        public static int From(int[] ranges, int count, int off)
        {
            if (count <= 0) return 0;
            lock (Sync)
            {
                Marshal.Copy(ranges, 0, ws, count * 2);
                return k.cov_from(count, off);
            }
        }

        /// <summary>
        /// entries — n записей по три long: [порядок, фильтр, метка]. Из тех, у кого
        /// фильтр меньше threshold, take наименьших по порядку ставит в начало —
        /// устойчиво, как OrderBy. Сколько поставлено; -1 — не влезло в модуль
        /// </summary>
        public static int TakeSmallest(long[] entries, int n, int take, long threshold)
        {
            if (n <= 0 || take <= 0) return 0;
            if ((long)n * 24 > wsSize) return -1;
            lock (Sync)
            {
                Marshal.Copy(entries, 0, ws, n * 3);
                int got = k.take_smallest(n, take, threshold);
                Marshal.Copy(ws, entries, 0, got * 3);
                return got;
            }
        }
    }
}
