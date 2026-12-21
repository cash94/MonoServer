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
//      (ElfLoader.cs) с tlshelper.c вместо __tls_get_addr.
//   3. до этого — обычный dlopen файла (вдруг на конкретной прошивке можно),
//      копии в data/ и /tmp.
//
// .so и tlshelper.so лежат в пакете (res/), программы служба не запускает:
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

        const int RTLD_NOW = 2, RTLD_GLOBAL = 0x100;

        [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
        delegate int RunFn(ushort port, byte[] dataDir, uint flags);
        [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
        delegate void StopFn();
        [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
        delegate void TlsInitFn(IntPtr template, uint fileSize, uint size, uint align, uint module);

        static string dataDir;
        static string resDir;
        static string logFile;
        static readonly object traceLock = new object();
        static readonly StringBuilder trace = new StringBuilder();
        static int memfdFd = -1;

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
                Trace("start ptr " + IntPtr.Size + " data " + dataDir + " res " + resDir);

                string soPath = FindFile("libmonoserver.so");
                if (soPath == null)
                {
                    Fail("libmonoserver.so нет в пакете (" + resDir + ")");
                    return;
                }
                string helperPath = FindFile("libtlshelper.so");
                byte[] so = File.ReadAllBytes(soPath);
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
                    runAddr = dlsym(handle, "monoserver_run");
                    stopAddr = dlsym(handle, "monoserver_stop");
                }
                if (runAddr == IntPtr.Zero || stopAddr == IntPtr.Zero)
                {
                    Fail("MonoServer не загрузился: " + (lastError ?? "нет monoserver_run/monoserver_stop"));
                    return;
                }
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
                        code = runFn(Port, Encoding.UTF8.GetBytes(dataDir + "\0"), 1);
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
                if (serverThread != null) serverThread.Join(5000);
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
                fd = syscall_memfd(SysMemfdCreateArm, name, 0);
                if (fd < 0)
                {
                    error = "syscall(385): errno " + Marshal.GetLastWin32Error();
                    return IntPtr.Zero;
                }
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
                if (helperPath == null) { error = "нет libtlshelper.so в пакете"; return IntPtr.Zero; }
                ElfLoader.PreloadLibraries();
                string e;
                ElfImage helper = ElfLoader.Load(File.ReadAllBytes(helperPath), "libtlshelper.so", 0, out e);
                if (helper == null) { error = "tlshelper: " + e; return IntPtr.Zero; }
                int initAddr = ElfLoader.FindSymbol(helper, "ms_tls_init");
                int tlsAddr = ElfLoader.FindSymbol(helper, "__tls_get_addr");
                if (initAddr == 0 || tlsAddr == 0)
                {
                    error = "tlshelper: нет ms_tls_init/__tls_get_addr";
                    return IntPtr.Zero;
                }
                ElfLoader.RunInit(helper);

                ElfImage img = ElfLoader.Load(so, "libmonoserver.so", tlsAddr, out e);
                if (img == null) { error = "libmonoserver.so: " + e; return IntPtr.Zero; }
                var initTls = (TlsInitFn)Marshal.GetDelegateForFunctionPointer(new IntPtr(initAddr), typeof(TlsInitFn));
                initTls(new IntPtr(img.TlsAddress), (uint)img.TlsFileSize, (uint)img.TlsSize, (uint)img.TlsAlign, ElfLoader.ModuleId);
                ElfLoader.RunInit(img);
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

        // Причина — в журнал, на экран и на 8099: TorrStream и браузер увидят её.
        void Fail(string text)
        {
            if (stopping) return;
            Trace("FAIL " + text);
            try { Tizen.Log.Error(LogTag, text); } catch { }
            ShowToast(text);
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
            string bodyText = text + "\n\n" + TraceText();
            byte[] body = Encoding.UTF8.GetBytes(bodyText);
            byte[] head = Encoding.ASCII.GetBytes("HTTP/1.1 503 Service Unavailable\r\nContent-Type: text/plain; charset=utf-8\r\nAccess-Control-Allow-Origin: *\r\nConnection: close\r\nContent-Length: " + body.Length + "\r\n\r\n");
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
                        s.Read(new byte[4096], 0, 4096);
                        s.Write(head, 0, head.Length);
                        s.Write(body, 0, body.Length);
                    }
                    catch { }
                    finally { c.Close(); }
                }
            }) { IsBackground = true, Name = "fallback" }.Start();
        }

        static string TraceText()
        {
            lock (traceLock) return trace.ToString();
        }

        static void Trace(string line)
        {
            lock (traceLock)
            {
                if (trace.Length > 20000) trace.Clear();
                trace.AppendLine(line);
            }
            if (logFile == null) return;
            try
            {
                File.AppendAllText(logFile, DateTime.Now.ToString("yyyy-MM-dd HH:mm:ss ") + line + "\n");
            }
            catch { }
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
