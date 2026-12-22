// Загрузчик ELF32 ARM в анонимную память — запасной путь для Tizen 4/5,
// когда UEP не даёт dlopen ни файла пакета, ни memfd. Загрузчик свой, поэтому
// он не входит в link_map glibc: extern-функции ищутся через dlsym(RTLD_DEFAULT).
//
// Обычный libmonoserver.so (rustc, glibc 2.17) использует TLS только моделью
// local-dynamic: записи tls_index (R_ARM_TLS_DTPMOD32) и __tls_get_addr,
// без R_ARM_TLS_TPOFF32/LE32. Свою статическую TLS он не делает; вместо этого
// __tls_get_addr ведёт в tlshelper.c — там блок TLS на поток через pthread_key.
// Сборка build-tizen40.py проверяет набор типов релокаций и падает, если он
// вышел за пределы поддерживаемого. Сборка без ELF TLS грузится этим же
// загрузчиком без TLS-помощника и без TLS-релокаций.
//
// Чего загрузчик НЕ умеет и на чём честно останавливается: R_ARM_TLS_TPOFF32,
// R_ARM_TLS_LE32, IRELATIVE/COPY и незнакомые типы релокаций, отсутствие
// DT_HASH, неразрешённый сильный символ. Неизвестное не пропускается молча.
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;

namespace MonoServerTizen40
{
    sealed class ElfImage
    {
        public string Name;
        public byte[] File;
        public int MapBase;
        public int MapSize;
        public int Bias;

        public int TlsAddress;
        public int TlsFileSize;
        public int TlsSize;
        public int TlsAlign;

        public int Symtab;
        public int Strtab;
        public int StrSz;
        public int Hash;
        public int Syment;
        public int DynSymCount;

        public int Init;
        public int InitArray;
        public int InitArraySize;

        public List<int[]> Segments;
    }

    static class ElfLoader
    {
        const int PT_LOAD = 1, PT_DYNAMIC = 2, PT_TLS = 7;
        const int PF_X = 1, PF_W = 2, PF_R = 4;
        const int PROT_NONE = 0, PROT_READ = 1, PROT_WRITE = 2, PROT_EXEC = 4;
        const int MAP_PRIVATE = 2, MAP_ANONYMOUS = 0x20;
        const int PAGE = 4096;
        const int SYS_cacheflush = 0x0f0002;

        // Номер модуля для ti_module: свой, не пересекается с настоящим
        // загрузчиком glibc — наш __tls_get_addr обслуживает только его.
        public const uint ModuleId = 1;

        const int STB_WEAK = 2, STT_TLS = 6;

        [DllImport("libc.so.6", SetLastError = true)] static extern IntPtr mmap(IntPtr addr, IntPtr len, int prot, int flags, int fd, IntPtr off);
        [DllImport("libc.so.6", SetLastError = true)] static extern int mprotect(IntPtr addr, IntPtr len, int prot);
        [DllImport("libc.so.6", SetLastError = true)] static extern int munmap(IntPtr addr, IntPtr len);
        [DllImport("libdl.so.2")] static extern IntPtr dlopen(string file, int mode);
        [DllImport("libdl.so.2")] static extern IntPtr dlsym(IntPtr handle, string name);
        [DllImport("libdl.so.2")] static extern IntPtr dlerror();
        [DllImport("libc.so.6", EntryPoint = "syscall", SetLastError = true)]
        static extern int syscall_cache(int number, IntPtr arg1, IntPtr arg2, int flags);

        const int RTLD_NOW = 2, RTLD_GLOBAL = 0x100;

        // Все загруженные образы живут до конца процесса: адреса функций и
        // TLS-шаблона должны оставаться валидными.
        public static readonly List<ElfImage> Loaded = new List<ElfImage>();
        static readonly Dictionary<string, int> dlsymCache = new Dictionary<string, int>();
        static int tlsGetAddr;
        static bool preloaded;

        public static int TlsGetAddr { get { return tlsGetAddr; } }

        // libm/libpthread/libdl могут быть не в глобальном пространстве имён
        // процесса .NET — поднимаем их GLOBAL, чтобы их символы видел dlsym.
        public static void PreloadLibraries(Action<string> trace)
        {
            if (preloaded) return;
            preloaded = true;
            foreach (var name in new[] { "libc.so.6", "libm.so.6", "libpthread.so.0", "libdl.so.2" })
            {
                trace("preload begin " + name);
                try
                {
                    dlerror();
                    var handle = dlopen(name, RTLD_NOW | RTLD_GLOBAL);
                    trace(handle != IntPtr.Zero ? "preload ok " + name : "preload failed " + name + ": " + Marshal.PtrToStringAnsi(dlerror()));
                }
                catch (Exception e) { trace("preload failed " + name + ": " + e.Message); }
            }
        }

        public static ElfImage Load(byte[] file, string name, int tlsGetAddrAddress, Action<string> trace, out string error)
        {
            error = null;
            ElfImage img = null;
            try
            {
                trace(name + " mmap/copy begin");
                img = Map(file, name, tlsGetAddrAddress);
                trace(name + " relocate begin");
                Relocate(img);
                trace(name + " mprotect begin");
                Protect(img);
                trace(name + " cacheflush begin");
                CacheFlush(img, trace);
                trace(name + " mapped ok");
                Loaded.Add(img);
                return img;
            }
            catch (Exception e)
            {
                error = e.Message;
                if (img != null && img.MapBase != 0)
                {
                    try { munmap(new IntPtr(img.MapBase), new IntPtr(img.MapSize)); } catch { }
                }
                return null;
            }
        }

        static ElfImage Map(byte[] f, string name, int tlsGetAddrAddress)
        {
            if (f.Length < 52 || f[0] != 0x7F || f[1] != (byte)'E' || f[2] != (byte)'L' || f[3] != (byte)'F')
                throw new Exception("not an ELF file");
            if (f[4] != 1) throw new Exception("not ELFCLASS32");
            if (f[5] != 1) throw new Exception("not little-endian");
            if (U16(f, 18) != 40) throw new Exception("not ARM (e_machine=" + U16(f, 18) + ")");
            if (U16(f, 16) != 3) throw new Exception("not ET_DYN");
            if (IntPtr.Size != 4) throw new Exception("ELF32 loader needs a 32-bit process");

            int phoff = (int)U32(f, 28);
            int phentsize = U16(f, 42);
            int phnum = U16(f, 44);
            if (phentsize < 32 || phoff < 0 || (long)phoff + (long)phentsize * phnum > f.Length)
                throw new Exception("bad program headers");

            var segs = new List<int[]>();
            int dynFile = -1, dynVaddr = 0;
            int tlsVaddr = 0, tlsFilesz = 0, tlsMemsz = 0, tlsAlign = 1;
            int minVa = int.MaxValue, maxVa = 0;
            for (int i = 0; i < phnum; i++)
            {
                int p = phoff + i * phentsize;
                int type = (int)U32(f, p);
                int offset = (int)U32(f, p + 4);
                int vaddr = (int)U32(f, p + 8);
                int filesz = (int)U32(f, p + 16);
                int memsz = (int)U32(f, p + 20);
                int flags = (int)U32(f, p + 24);
                int align = (int)U32(f, p + 28);
                if (type == PT_LOAD)
                {
                    if (memsz == 0) continue;
                    if (offset < 0 || filesz < 0 || (long)offset + filesz > f.Length)
                        throw new Exception("PT_LOAD is outside the file");
                    segs.Add(new[] { offset, vaddr, filesz, memsz, flags });
                    if (vaddr < minVa) minVa = vaddr;
                    if (vaddr + memsz > maxVa) maxVa = vaddr + memsz;
                }
                else if (type == PT_DYNAMIC)
                {
                    dynFile = offset;
                    dynVaddr = vaddr;
                }
                else if (type == PT_TLS)
                {
                    tlsVaddr = vaddr;
                    tlsFilesz = filesz;
                    tlsMemsz = memsz;
                    tlsAlign = align > 0 ? align : 1;
                }
            }
            if (segs.Count == 0) throw new Exception("no PT_LOAD");
            if (dynFile < 0) throw new Exception("no PT_DYNAMIC");

            int mapStart = minVa & ~(PAGE - 1);
            int mapEnd = (maxVa + PAGE - 1) & ~(PAGE - 1);
            int mapSize = mapEnd - mapStart;
            IntPtr raw = mmap(IntPtr.Zero, new IntPtr(mapSize), PROT_READ | PROT_WRITE,
                              MAP_PRIVATE | MAP_ANONYMOUS, -1, IntPtr.Zero);
            if (raw.ToInt32() == -1 || raw.ToInt32() == 0)
                throw new Exception("mmap(" + mapSize + "): errno " + Marshal.GetLastWin32Error());

            var img = new ElfImage();
            img.Name = name;
            img.File = f;
            img.MapBase = raw.ToInt32();
            img.MapSize = mapSize;
            img.Bias = img.MapBase - mapStart;

            foreach (var s in segs)
            {
                if (s[2] > 0)
                    Marshal.Copy(f, s[0], new IntPtr(img.Bias + s[1]), s[2]);
            }
            img.Segments = segs; // поле только для Protect() ниже

            ParseDynamic(img, dynVaddr, tlsVaddr, tlsFilesz, tlsMemsz, tlsAlign);
            if (img.TlsSize > 0 && tlsGetAddrAddress == 0)
                throw new Exception("image has PT_TLS but no __tls_get_addr helper was supplied");
            if (img.TlsSize == 0 && tlsGetAddrAddress == 0)
                tlsGetAddrAddress = 0;
            tlsGetAddr = tlsGetAddrAddress;
            return img;
        }

        static void ParseDynamic(ElfImage img, int dynVaddr, int tlsVaddr, int tlsFilesz, int tlsMemsz, int tlsAlign)
        {
            // Шаблон TLS — только первые p_filesz байт; остальное (tbss) должно быть нулями.
            // В памяти по адресу PT_TLS может лежать .data.rel.ro — memsz копировать нельзя.
            img.TlsAddress = img.Bias + tlsVaddr;
            img.TlsFileSize = tlsFilesz;
            img.TlsSize = tlsMemsz;
            img.TlsAlign = tlsAlign;
            img.Syment = 16;

            int p = img.Bias + dynVaddr;
            for (int n = 0; n < 4096; n++)
            {
                int tag = R32(p);
                int val = R32(p + 4);
                p += 8;
                if (tag == 0) break;
                switch (tag)
                {
                    case 4: img.Hash = img.Bias + val; break;          // DT_HASH
                    case 5: img.Strtab = img.Bias + val; break;        // DT_STRTAB
                    case 6: img.Symtab = img.Bias + val; break;        // DT_SYMTAB
                    case 10: img.StrSz = val; break;                   // DT_STRSZ
                    case 11: img.Syment = val > 0 ? val : 16; break;   // DT_SYMENT
                    case 12: if (val != 0) img.Init = img.Bias + val; break;      // DT_INIT
                    case 25: if (val != 0) img.InitArray = img.Bias + val; break; // DT_INIT_ARRAY
                    case 27: img.InitArraySize = val; break;                      // DT_INIT_ARRAYSZ
                    case 7: if (val != 0) throw new Exception("DT_RELA is not supported (REL only)"); break;
                    case 8: if (val != 0) throw new Exception("DT_RELASZ is not supported (REL only)"); break;
                }
            }
            if (img.Hash == 0 || img.Symtab == 0 || img.Strtab == 0)
                throw new Exception("no DT_HASH / DT_SYMTAB / DT_STRTAB");
            img.DynSymCount = R32(img.Hash + 4);
            if (img.DynSymCount <= 0 || img.DynSymCount > 1000000)
                throw new Exception("bad DT_HASH nchain");
        }

        static void Relocate(ElfImage img)
        {
            // Перечитываем динамику: нужны DT_REL/DT_JMPREL, которых нет в ElfImage.
            int rel = 0, relSz = 0, relEnt = 8, jmprel = 0, jmpSz = 0, pltRel = 17;
            int dyn = FindDynamic(img);
            int p = img.Bias + dyn;
            for (int n = 0; n < 4096; n++)
            {
                int tag = R32(p);
                int val = R32(p + 4);
                p += 8;
                if (tag == 0) break;
                switch (tag)
                {
                    case 17: rel = img.Bias + val; break;
                    case 18: relSz = val; break;
                    case 19: relEnt = val; break;
                    case 20: pltRel = val; break;
                    case 23: jmprel = img.Bias + val; break;
                    case 2: jmpSz = val; break;
                }
            }
            if (rel != 0) ApplyTable(img, rel, relSz, relEnt);
            if (jmprel != 0)
            {
                if (pltRel != 17) throw new Exception("DT_PLTREL is not DT_REL");
                ApplyTable(img, jmprel, jmpSz, 8);
            }
        }

        static int FindDynamic(ElfImage img)
        {
            int phoff = (int)U32(img.File, 28);
            int phentsize = U16(img.File, 42);
            int phnum = U16(img.File, 44);
            for (int i = 0; i < phnum; i++)
            {
                int p = phoff + i * phentsize;
                if ((int)U32(img.File, p) == PT_DYNAMIC) return (int)U32(img.File, p + 8);
            }
            throw new Exception("no PT_DYNAMIC");
        }

        static void ApplyTable(ElfImage img, int table, int size, int ent)
        {
            if (ent < 8) ent = 8;
            for (int p = table; p + 8 <= table + size; p += ent)
            {
                int offset = R32(p);
                int info = R32(p + 4);
                int type = info & 0xFF;
                int sym = info >> 8;
                int loc = img.Bias + offset;
                if (type == 0) continue;
                switch (type)
                {
                    case 23: // R_ARM_RELATIVE
                        W32(loc, unchecked(R32(loc) + img.Bias));
                        break;
                    case 21: // R_ARM_GLOB_DAT
                    case 22: // R_ARM_JUMP_SLOT
                        W32(loc, Resolve(img, sym));
                        break;
                    case 17: // R_ARM_TLS_DTPMOD32
                        if (tlsGetAddr == 0) throw new Exception("TLS_DTPMOD32 without helper");
                        W32(loc, unchecked((int)ModuleId));
                        break;
                    case 2: // R_ARM_ABS32
                        W32(loc, unchecked(Resolve(img, sym) + R32(loc)));
                        break;
                    case 18: // R_ARM_TLS_DTPOFF32
                    {
                        if (tlsGetAddr == 0) throw new Exception("TLS_DTPOFF32 without helper");
                        var s = ReadSym(img, sym);
                        if (s.Shndx == 0) throw new Exception("TLS_DTPOFF32 to undefined symbol");
                        W32(loc, unchecked(s.Value + R32(loc)));
                        break;
                    }
                    default:
                        throw new Exception("unsupported ARM relocation type " + type + " at 0x" + offset.ToString("x"));
                }
            }
        }

        static int Resolve(ElfImage img, int symIdx)
        {
            if (symIdx == 0) return 0;
            var s = ReadSym(img, symIdx);
            if (s.Shndx != 0)
            {
                if (s.Type == STT_TLS) throw new Exception("TLS symbol " + Name(img, s) + " in a non-TLS relocation");
                return unchecked(img.Bias + s.Value);
            }
            string name = Name(img, s);
            if (name == "__tls_get_addr")
            {
                if (tlsGetAddr == 0) throw new Exception("__tls_get_addr: no helper");
                return tlsGetAddr;
            }
            int addr;
            if (!dlsymCache.TryGetValue(name, out addr))
            {
                dlerror();
                addr = dlsym(IntPtr.Zero, name).ToInt32();
                dlsymCache[name] = addr;
            }
            if (addr == 0 && s.Bind != STB_WEAK)
                throw new Exception("unresolved symbol " + name);
            return addr;
        }

        struct SymInfo
        {
            public int Value;
            public int Shndx;
            public int Type;
            public int Bind;
            public int NameOff;
        }

        static SymInfo ReadSym(ElfImage img, int idx)
        {
            int p = img.Symtab + idx * img.Syment;
            var s = new SymInfo();
            s.NameOff = R32(p);
            s.Value = R32(p + 4);
            int info = R8(p + 12);
            s.Type = info & 0xF;
            s.Bind = info >> 4;
            s.Shndx = R16(p + 14);
            return s;
        }

        static string Name(ElfImage img, SymInfo s)
        {
            return Marshal.PtrToStringAnsi(new IntPtr(img.Strtab + s.NameOff)) ?? "";
        }

        public static int FindSymbol(ElfImage img, string name)
        {
            for (int i = 1; i < img.DynSymCount; i++)
            {
                var s = ReadSym(img, i);
                if (s.Shndx == 0 || s.NameOff == 0) continue;
                if (Name(img, s) == name) return unchecked(img.Bias + s.Value);
            }
            return 0;
        }

        public static void RunInit(ElfImage img, Action<string> trace)
        {
            if (img.Init != 0)
            {
                trace(img.Name + " DT_INIT begin");
                CallVoid(img.Init);
            }
            if (img.InitArray != 0 && img.InitArraySize > 0)
            {
                int n = img.InitArraySize / 4;
                for (int i = 0; i < n; i++)
                {
                    int fn = R32(img.InitArray + i * 4);
                    if (fn != 0)
                    {
                        trace(img.Name + " DT_INIT_ARRAY[" + i + "] begin");
                        CallVoid(fn);
                    }
                }
            }
            trace(img.Name + " init ok");
        }

        [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
        delegate void VoidFn();

        static void CallVoid(int addr)
        {
            var fn = (VoidFn)Marshal.GetDelegateForFunctionPointer(new IntPtr(addr), typeof(VoidFn));
            fn();
        }

        static void Protect(ElfImage img)
        {
            // Права — объединение по странице (сегменты могут делить страницу).
            int pages = img.MapSize / PAGE;
            var prot = new byte[pages];
            foreach (var s in img.Segments)
            {
                int vaddr = s[1], memsz = s[3], flags = s[4];
                int b = vaddr & ~(PAGE - 1);
                int e = (vaddr + memsz + PAGE - 1) & ~(PAGE - 1);
                byte p = 0;
                if ((flags & PF_R) != 0) p |= PROT_READ;
                if ((flags & PF_W) != 0) p |= PROT_WRITE;
                if ((flags & PF_X) != 0) p |= PROT_EXEC;
                for (int a = b; a < e; a += PAGE)
                {
                    int i = (img.Bias + a - img.MapBase) / PAGE;
                    if (i >= 0 && i < pages) prot[i] |= p;
                }
            }
            int start = 0;
            while (start < pages)
            {
                byte p = prot[start];
                int end = start + 1;
                while (end < pages && prot[end] == p) end++;
                int addr = img.MapBase + start * PAGE;
                if (mprotect(new IntPtr(addr), new IntPtr((end - start) * PAGE), p) != 0)
                    throw new Exception("mprotect(" + addr.ToString("x") + "): errno " + Marshal.GetLastWin32Error());
                start = end;
            }
        }

        static void CacheFlush(ElfImage img, Action<string> trace)
        {
            // LLD оставляет между PT_LOAD зазоры, которые Protect помечает PROT_NONE.
            // Cacheflush нужен только для скопированных исполняемых инструкций.
            foreach (var segment in img.Segments)
            {
                if ((segment[4] & PF_X) == 0) continue;
                int start = img.Bias + segment[1];
                int end = start + segment[2];
                if (syscall_cache(SYS_cacheflush, new IntPtr(start), new IntPtr(end), 0) == 0) continue;
                int errno = Marshal.GetLastWin32Error();
                // На всякий случай — __clear_cache от компиляторной библиотеки, если есть.
                int fn = dlsym(IntPtr.Zero, "__clear_cache").ToInt32();
                if (fn != 0)
                {
                    var clear = (ClearCacheFn)Marshal.GetDelegateForFunctionPointer(new IntPtr(fn), typeof(ClearCacheFn));
                    clear(start, end);
                }
                else trace(img.Name + " cacheflush: errno " + errno + "; __clear_cache unavailable");
            }
        }

        [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
        delegate void ClearCacheFn(int start, int end);

        static int U16(byte[] b, int o) { return b[o] | (b[o + 1] << 8); }
        static uint U32(byte[] b, int o) { return (uint)(b[o] | (b[o + 1] << 8) | (b[o + 2] << 16) | (b[o + 3] << 24)); }
        static int R32(int addr) { return Marshal.ReadInt32(new IntPtr(addr)); }
        static void W32(int addr, int value) { Marshal.WriteInt32(new IntPtr(addr), value); }
        static int R16(int addr) { return (int)Marshal.ReadInt16(new IntPtr(addr)) & 0xFFFF; }
        static int R8(int addr) { return Marshal.ReadByte(new IntPtr(addr)); }
    }
}
