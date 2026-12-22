// MonoServer 2.0 для Samsung Tizen 4.0–5.5 (MonoServer-Tizen45.tpk).
//
// Служба-обвязка вокруг того же Rust-сервера (rqbit), что и в MonoServer-Tizen6.wgt,
// но на Tizen 4/5 UEP запрещает PROT_EXEC у файла (и из пакета, и из data/, и из
// /tmp). Разрешена исполняемая АНОНИМНАЯ память. Поэтому libmonoserver.so читается
// в память и грузится так:
//
//   1. memfd_create(syscall 385) -> write .so -> dlopen("/proc/self/fd/N").
//      Обычный dlopen, glibc сама делает TLS; fd живёт до конца процесса.
//   2. если UEP не пускает и это — свой ELF-загрузчик в анонимную память
//      (ElfLoader.cs); TLS-сегмент при наличии обслуживает tlshelper.c.
//   3. до этого — обычный dlopen файла (вдруг на конкретной прошивке можно),
//      копии в data/ и /tmp.
//
// .so лежит в пакете (res/); сборка без ELF TLS не требует tlshelper.so.
// Программы служба не запускает:
// exec.bin/fork/process.* в манифесте не нужны. Идентификатор службы и порт
// 8099 те же, что у 1.0.x и 2.0 (Tizen 6+), — TorrStream и прежняя страница
// находят её как раньше.
using System;
using System.Collections.Generic;
using System.IO;
using System.Net;
using System.Net.Sockets;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;
using Tizen.Applications;

namespace MonoServerTizen40
{
    class Program : ServiceApplication
    {
        const string LogTag = "MonoServer";
        const int Port = 8099;

        [DllImport("libdl.so.2")] static extern IntPtr dlopen(string file, int mode);
        [DllImport("libdl.so.2")] static extern IntPtr dlsym(IntPtr handle, string name);
        [DllImport("libdl.so.2")] static extern IntPtr dlerror();
        // memfd_create на 32-битном ARM (EABI): в glibc ТВ своей обёртки нет.
        const int SysMemfdCreateArm = 385;
        [DllImport("libc.so.6", EntryPoint = "syscall", SetLastError = true)]
        static extern int syscall_memfd(int number, IntPtr name, int flags);
        [DllImport("libc.so.6", SetLastError = true)] static extern int write(int fd, IntPtr buf, IntPtr count);
        [DllImport("libc.so.6", SetLastError = true)] static extern int close(int fd);
        [DllImport("libc.so.6")] static extern IntPtr gnu_get_libc_version();
        [DllImport("libc.so.6")] static extern int getpagesize();

        const int RTLD_NOW = 2, RTLD_GLOBAL = 0x100;

        [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
        delegate int RunFn(ushort port, byte[] dataDir, uint flags);
        [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
        delegate void StopFn();
        [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
        delegate void TlsInitFn(IntPtr template, uint fileSize, uint size, uint align, uint module);
        [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
        delegate IntPtr TlsGetAddrFn(IntPtr index);

        static string dataDir;
        static string resDir;
        static string logFile;
        static readonly object traceLock = new object();
        static readonly StringBuilder trace = new StringBuilder();
        static int memfdFd = -1;
        static string diagnosticFile;

        RunFn runFn;
        StopFn stopFn;
        volatile bool stopping;
        Thread serverThread;
        TcpListener fallback;

        protected override void OnCreate()
        {
            base.OnCreate();
            try
            {
                var dir = Application.Current.DirectoryInfo;
                dataDir = dir.Data;
                resDir = dir.Resource.TrimEnd('/');
                Directory.CreateDirectory(dataDir);
                logFile = Path.Combine(dataDir, "monoserver-tizen40.log");
                bool noTlsDiagnostic = File.Exists(Path.Combine(resDir, "monoserver-diag-notls"));
                bool noNativeTls = noTlsDiagnostic || File.Exists(Path.Combine(resDir, "monoserver-notls"));
                if (noTlsDiagnostic || File.Exists(Path.Combine(resDir, "monoserver-diag")))
                {
                    string marker = Path.Combine(resDir, noTlsDiagnostic ? "monoserver-diag-notls" : "monoserver-diag");
                    string buildLine = "DIAG build " + File.ReadAllText(marker).Trim();
                    diagnosticFile = Path.Combine(dataDir, noTlsDiagnostic ? "monoserver-tizen40-diag-notls.pending" : "monoserver-tizen40-diag.pending");
                    if (File.Exists(diagnosticFile))
                    {
                        string previous = File.ReadAllText(diagnosticFile);
                        File.WriteAllText(diagnosticFile + ".previous", previous);
                        File.Delete(diagnosticFile);
                        if (previous.StartsWith(buildLine + "\n", StringComparison.Ordinal))
                        {
                            diagnosticFile = null;
                            Trace("Предыдущая диагностическая попытка:\n" + previous);
                            Fail("DIAG: предыдущий запуск прервался. Последний шаг: " + LastLine(previous));
                            return;
                        }
                    }
                    Trace(buildLine);
                }
                Trace("start ptr " + IntPtr.Size + " data " + dataDir + " res " + resDir);
                if (diagnosticFile != null)
                {
                    try { Trace("glibc=" + Marshal.PtrToStringAnsi(gnu_get_libc_version()) + " page=" + getpagesize()); }
                    catch (Exception e) { Trace("libc info: " + e.Message); }
                    try { Trace("kernel=" + File.ReadAllText("/proc/version").Trim()); }
                    catch (Exception e) { Trace("kernel info: " + e.Message); }
                }

                string soPath = FindFile("libmonoserver.so");
                if (soPath == null)
                {
                    Fail("libmonoserver.so нет в пакете (" + resDir + ")");
                    return;
                }
                string helperPath = noNativeTls ? null : FindFile("libtlshelper.so");
                Trace("read " + soPath);
                byte[] so = File.ReadAllBytes(soPath);
                Trace("read ok bytes=" + so.Length + " helper=" + helperPath);
                IntPtr handle = IntPtr.Zero;
                string how = null;
                string lastError = null;

                // 1. Анонимная память: memfd + обычный dlopen (TLS делает glibc).
                if (IntPtr.Size == 4)
                {
                    string e;
                    handle = TryMemfd(so, out e);
                    if (handle != IntPtr.Zero) how = "memfd";
                    else { lastError = e; Trace("memfd: " + e); }
                }

                // 2. Файл из пакета — на случай прошивки, где UEP мягче (на
                // Tizen 4/5 обычно "failed to map segment"). Копии в data/ и /tmp
                // не делаем: проверено (nuvio-native-legacy, #137), что и они закрыты.
                if (handle == IntPtr.Zero)
                {
                    string e;
                    handle = TryDlopenFile(soPath, out e);
                    if (handle != IntPtr.Zero) how = "file";
                    else { lastError = e; Trace("file " + soPath + ": " + e); }
                }

                // 3. Свой ELF-загрузчик в анонимную память (запасной путь).
                IntPtr runAddr = IntPtr.Zero, stopAddr = IntPtr.Zero;
                if (handle == IntPtr.Zero)
                {
                    string e;
                    runAddr = TryElfLoader(so, helperPath, out stopAddr, out e);
                    if (runAddr != IntPtr.Zero) how = "elf-loader";
                    else { lastError = e; Trace("elf-loader: " + e); }
                }
                else
                {
                    Trace("dlsym monoserver_run/monoserver_stop begin");
                    runAddr = dlsym(handle, "monoserver_run");
                    stopAddr = dlsym(handle, "monoserver_stop");
                }
                if (runAddr == IntPtr.Zero || stopAddr == IntPtr.Zero)
                {
                    Fail("MonoServer не загрузился: " + (lastError ?? "нет monoserver_run/monoserver_stop"));
                    return;
                }
                Trace("Marshal.GetDelegateForFunctionPointer begin");
                runFn = (RunFn)Marshal.GetDelegateForFunctionPointer(runAddr, typeof(RunFn));
                stopFn = (StopFn)Marshal.GetDelegateForFunctionPointer(stopAddr, typeof(StopFn));
                Trace("loaded via " + how);
                Tizen.Log.Info(LogTag, "libmonoserver.so: " + how);

                serverThread = new Thread(() =>
                {
                    int code;
                    try
                    {
                        // flags 1 — код первого входа странице приложения (/api/setup/code)
                        byte[] path = Encoding.UTF8.GetBytes(dataDir + "\0");
                        Trace("monoserver_run begin (" + how + ")");
                        code = runFn(Port, path, noTlsDiagnostic ? 3u : 1u);
                        Trace("monoserver_run returned " + code);
                    }
                    catch (Exception x)
                    {
                        Fail("MonoServer упал: " + x.GetType().Name + ": " + x.Message);
                        return;
                    }
                    if (code == 1) Fail("MonoServer не запустился: порт " + Port + " занят другим TorrServer");
                    else if (code != 0) Fail("MonoServer остановился с ошибкой (код " + code + "), журнал: " + dataDir + "log/");
                }) { IsBackground = true, Name = "monoserver" };
                serverThread.Start();
            }
            catch (Exception e)
            {
                Fail("MonoServer не загрузился: " + e.GetType().Name + ": " + e.Message);
            }
        }

        protected override void OnTerminate()
        {
            try
            {
                stopping = true;
                if (stopFn != null) stopFn();
                if (serverThread != null && serverThread.Join(5000) && diagnosticFile != null)
                    File.Delete(diagnosticFile);
                if (fallback != null) fallback.Stop();
            }
            catch (Exception e)
            {
                Tizen.Log.Error(LogTag, "stop: " + e.Message);
            }
            base.OnTerminate();
        }

        static string FindFile(string name)
        {
            string root = Path.GetDirectoryName(resDir);
            foreach (var d in new[] { resDir, Path.Combine(root, "lib"), Path.Combine(root, "res") })
            {
                try
                {
                    string p = Path.Combine(d, name);
                    if (File.Exists(p)) return p;
                }
                catch { }
            }
            return null;
        }

        // ---- путь 1: memfd + dlopen(/proc/self/fd/N) ----
        static IntPtr TryMemfd(byte[] elf, out string error)
        {
            error = null;
            int fd = -1;
            IntPtr name = IntPtr.Zero;
            try
            {
                name = Marshal.StringToHGlobalAnsi("monoserver");
                Trace("memfd syscall begin");
                fd = syscall_memfd(SysMemfdCreateArm, name, 0);
                if (fd < 0)
                {
                    error = "syscall(385): errno " + Marshal.GetLastWin32Error();
                    return IntPtr.Zero;
                }
                Trace("memfd write begin fd=" + fd);
                GCHandle pin = GCHandle.Alloc(elf, GCHandleType.Pinned);
                try
                {
                    IntPtr p = pin.AddrOfPinnedObject();
                    int off = 0;
                    while (off < elf.Length)
                    {
                        int n = write(fd, new IntPtr(p.ToInt64() + off), new IntPtr(elf.Length - off));
                        if (n < 0)
                        {
                            int err = Marshal.GetLastWin32Error();
                            if (err == 4) continue; // EINTR
                            error = "write: errno " + err;
                            close(fd);
                            return IntPtr.Zero;
                        }
                        if (n == 0)
                        {
                            error = "write: 0";
                            close(fd);
                            return IntPtr.Zero;
                        }
                        off += n;
                    }
                }
                finally { pin.Free(); }

                string path = "/proc/self/fd/" + fd;
                Trace("memfd dlopen begin " + path);
                dlerror();
                IntPtr h = dlopen(path, RTLD_NOW | RTLD_GLOBAL);
                if (h == IntPtr.Zero)
                {
                    error = "dlopen(" + path + "): " + LastDlError();
                    close(fd);
                    return IntPtr.Zero;
                }
                // fd не закрываем: /proc/self/fd/N живёт, пока жив дескриптор.
                memfdFd = fd;
                return h;
            }
            catch (Exception e)
            {
                error = e.GetType().Name + ": " + e.Message;
                if (fd >= 0) close(fd);
                return IntPtr.Zero;
            }
            finally
            {
                if (name != IntPtr.Zero) Marshal.FreeHGlobal(name);
            }
        }

        static IntPtr TryDlopenFile(string path, out string error)
        {
            error = null;
            Trace("file dlopen begin " + path);
            dlerror();
            IntPtr h = dlopen(path, RTLD_NOW | RTLD_GLOBAL);
            if (h == IntPtr.Zero) error = LastDlError();
            return h;
        }

        // ---- путь 3: свой ELF-загрузчик + tlshelper ----
        static IntPtr TryElfLoader(byte[] so, string helperPath, out IntPtr stopAddr, out string error)
        {
            stopAddr = IntPtr.Zero;
            error = null;
            try
            {
                Trace("elf-loader preload begin");
                ElfLoader.PreloadLibraries(Trace);
                string e;
                int initAddr = 0, tlsAddr = 0;
                if (helperPath != null)
                {
                    ElfImage helper = ElfLoader.Load(File.ReadAllBytes(helperPath), "libtlshelper.so", 0, Trace, out e);
                    if (helper == null) { error = "tlshelper: " + e; return IntPtr.Zero; }
                    initAddr = ElfLoader.FindSymbol(helper, "ms_tls_init");
                    tlsAddr = ElfLoader.FindSymbol(helper, "__tls_get_addr");
                    if (initAddr == 0 || tlsAddr == 0)
                    {
                        error = "tlshelper: нет ms_tls_init/__tls_get_addr";
                        return IntPtr.Zero;
                    }
                    ElfLoader.RunInit(helper, Trace);
                }

                ElfImage img = ElfLoader.Load(so, "libmonoserver.so", tlsAddr, Trace, out e);
                if (img == null) { error = "libmonoserver.so: " + e; return IntPtr.Zero; }
                if (img.TlsSize > 0)
                {
                    Trace("ms_tls_init begin (filesz=" + img.TlsFileSize + ", memsz=" + img.TlsSize + ", align=" + img.TlsAlign + ")");
                    var initTls = (TlsInitFn)Marshal.GetDelegateForFunctionPointer(new IntPtr(initAddr), typeof(TlsInitFn));
                    initTls(new IntPtr(img.TlsAddress), (uint)img.TlsFileSize, (uint)img.TlsSize, (uint)img.TlsAlign, ElfLoader.ModuleId);
                    Trace("ms_tls_init ok");
                    if (diagnosticFile != null) CheckTls(img, tlsAddr);
                }
                else Trace("libmonoserver.so: no PT_TLS");
                ElfLoader.RunInit(img, Trace);
                int run = ElfLoader.FindSymbol(img, "monoserver_run");
                stopAddr = new IntPtr(ElfLoader.FindSymbol(img, "monoserver_stop"));
                if (run == 0 || stopAddr == IntPtr.Zero)
                {
                    error = "libmonoserver.so: нет monoserver_run/monoserver_stop";
                    return IntPtr.Zero;
                }
                return new IntPtr(run);
            }
            catch (Exception e)
            {
                error = e.GetType().Name + ": " + e.Message;
                return IntPtr.Zero;
            }
        }

        static string LastDlError()
        {
            IntPtr e = dlerror();
            return e == IntPtr.Zero ? "?" : Marshal.PtrToStringAnsi(e);
        }

        static void CheckTls(ElfImage img, int tlsAddr)
        {
            Trace("__tls_get_addr probe begin");
            var getTls = (TlsGetAddrFn)Marshal.GetDelegateForFunctionPointer(new IntPtr(tlsAddr), typeof(TlsGetAddrFn));
            IntPtr index = Marshal.AllocHGlobal(8);
            try
            {
                Marshal.WriteInt32(index, 0, (int)ElfLoader.ModuleId);
                Marshal.WriteInt32(index, 4, 0);
                IntPtr block = getTls(index);
                if (block == IntPtr.Zero) throw new Exception("__tls_get_addr returned NULL");
                if ((block.ToInt64() & (img.TlsAlign - 1)) != 0) throw new Exception("TLS alignment mismatch");
                for (int i = 0; i < img.TlsSize; i++)
                {
                    byte expected = i < img.TlsFileSize ? Marshal.ReadByte(new IntPtr(img.TlsAddress), i) : (byte)0;
                    if (Marshal.ReadByte(block, i) != expected) throw new Exception("TLS template mismatch at " + i);
                }
                if (getTls(index) != block) throw new Exception("TLS block changed on the same thread");
                Trace("__tls_get_addr probe ok");
            }
            finally { Marshal.FreeHGlobal(index); }
        }

        // Причина — в журнал, на экран и на 8099: TorrStream и браузер увидят её.
        void Fail(string text)
        {
            if (stopping) return;
            Trace("FAIL " + text);
            try { Tizen.Log.Error(LogTag, text); } catch { }
            try
            {
                var l = new TcpListener(IPAddress.Any, Port);
                l.Start();
                fallback = l;
            }
            catch (Exception e)
            {
                try { Tizen.Log.Error(LogTag, Port + ": " + e.Message); } catch { }
                return;
            }
            new Thread(() =>
            {
                while (!stopping)
                {
                    TcpClient c;
                    try { c = fallback.AcceptTcpClient(); }
                    catch { return; }
                    try
                    {
                        c.ReceiveTimeout = 2000;
                        var s = c.GetStream();
                        var request = new byte[4096];
                        int count = s.Read(request, 0, request.Length);
                        string line = Encoding.ASCII.GetString(request, 0, count);
                        bool version = line.StartsWith("GET /version ") || line.StartsWith("GET /version?");
                        bool echo = line.StartsWith("GET /echo ") || line.StartsWith("GET /echo?");
                        string bodyText = version
                            ? "{\"name\":\"MonoServer\",\"engine\":\"Rust\",\"runtime\":\".NET\",\"starting\":false,\"error\":" + JsonString(text) + ",\"problem\":" + JsonString(TraceText()) + "}"
                            : echo ? "MonoServer" : text + "\n\n" + TraceText();
                        byte[] body = Encoding.UTF8.GetBytes(bodyText);
                        byte[] head = Encoding.ASCII.GetBytes("HTTP/1.1 " + (echo ? "200 OK" : "503 Service Unavailable") + "\r\nContent-Type: " + (version ? "application/json" : "text/plain") + "; charset=utf-8\r\nAccess-Control-Allow-Origin: *\r\nConnection: close\r\nContent-Length: " + body.Length + "\r\n\r\n");
                        s.Write(head, 0, head.Length);
                        s.Write(body, 0, body.Length);
                    }
                    catch { }
                    finally { c.Close(); }
                }
            }) { IsBackground = true, Name = "fallback" }.Start();
            ShowToast(text);
        }

        static string TraceText()
        {
            if (diagnosticFile != null)
            {
                try { return File.ReadAllText(diagnosticFile); }
                catch { }
            }
            lock (traceLock) return trace.ToString();
        }

        static void Trace(string line)
        {
            lock (traceLock)
            {
                if (trace.Length > 20000) trace.Clear();
                trace.AppendLine(line);
            }
            if (diagnosticFile != null)
            {
                try { File.AppendAllText(diagnosticFile, line + "\n"); }
                catch { }
            }
            if (logFile == null) return;
            try
            {
                File.AppendAllText(logFile, DateTime.Now.ToString("yyyy-MM-dd HH:mm:ss ") + line + "\n");
            }
            catch { }
        }

        static string LastLine(string text)
        {
            text = text.TrimEnd('\r', '\n');
            return text.Substring(text.LastIndexOf('\n') + 1);
        }

        static string JsonString(string text)
        {
            var json = new StringBuilder("\"");
            foreach (char c in text)
            {
                if (c == '\\' || c == '"') json.Append('\\').Append(c);
                else if (c < 32) json.Append("\\u").Append(((int)c).ToString("x4"));
                else json.Append(c);
            }
            return json.Append('"').ToString();
        }

        // Системное уведомление (org.tizen.alert-syspopup), как у службы 1.0.x
        static void ShowToast(string text)
        {
            try
            {
                var ctrl = new AppControl { ApplicationId = "org.tizen.alert-syspopup" };
                ctrl.ExtraData.Add("type", "toast");
                ctrl.ExtraData.Add("timeout", "8");
                ctrl.ExtraData.Add("text", text);
                AppControl.SendLaunchRequest(ctrl);
            }
            catch (Exception e)
            {
                try { Tizen.Log.Error(LogTag, "toast: " + e.Message); } catch { }
            }
        }

        static void Main(string[] args)
        {
            new Program().Run(args);
        }
    }
}
