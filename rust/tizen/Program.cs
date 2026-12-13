// MonoServer 2.0 для Samsung Tizen 6+ (MonoServer-Tizen6.wgt): служба-обвязка.
// Сам сервер — Rust: libmonoserver.so (rust/src/ffi.rs) в своём процессе через
// dlopen, а не вышло — программа res/monoserver-armv7 дочерним процессом. На Tizen 5.5
// не работает ни то, ни другое — там MonoServer-Tizen.wgt (C#, MonoTorrent).
// Не запустился — на 8099 отвечает сама обвязка причиной (503), плюс уведомление.
using System;
using System.IO;
using System.Net;
using System.Net.Sockets;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;
using Tizen.Applications;

namespace MonoServerTizen
{
    class Program : ServiceApplication
    {
        const string LogTag = "MonoServer";
        const int Port = 8099;

        [DllImport("libdl.so.2")] static extern IntPtr dlopen(string file, int mode);
        [DllImport("libdl.so.2")] static extern IntPtr dlsym(IntPtr handle, string name);
        [DllImport("libdl.so.2")] static extern IntPtr dlerror();
        const int RTLD_NOW = 2;
        // memfd_create на 32-битном ARM (EABI); в glibc ТВ своей обёртки может не быть
        const int SysMemfdCreateArm = 385;
        [DllImport("libc.so.6", SetLastError = true)] static extern int syscall(int number, string name, uint flags);

        [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
        delegate int RunFn(ushort port, byte[] dataDir, uint flags);
        [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
        delegate void StopFn();

        [DllImport("libc.so.6", SetLastError = true)] static extern int chmod(string path, int mode);
        [DllImport("libc.so.6")] static extern int kill(int pid, int sig);

        System.Diagnostics.Process child;
        volatile bool stopping;
        RunFn runFn;
        StopFn stopFn;
        Thread serverThread;
        TcpListener fallback;

        protected override void OnCreate()
        {
            base.OnCreate();
            string how, error;
            IntPtr h = LoadLibrary(out how, out error);
            if (h == IntPtr.Zero)
            {
                // Запасной путь — та же служба отдельной программой (res/monoserver-armv7, статическая
                // armv7): на Tizen 6+ запуск программ службе разрешён (exec.bin, fork, process.*)
                string childError = StartChild();
                if (childError == null)
                {
                    Tizen.Log.Info(LogTag, "библиотека не загрузилась (" + error + ") — сервер отдельной программой");
                    return;
                }
                Fail("MonoServer не загрузился: " + error + "; программа: " + childError);
                return;
            }
            try
            {
                runFn = Get<RunFn>(h, "monoserver_run");
                stopFn = Get<StopFn>(h, "monoserver_stop");
            }
            catch (Exception e)
            {
                Fail("MonoServer не загрузился: " + e.Message);
                return;
            }
            Tizen.Log.Info(LogTag, "libmonoserver.so: " + how);
            if (how != "lib") Tizen.Log.Info(LogTag, "библиотека загружена не из пакета: " + how);
            string data = Application.Current.DirectoryInfo.Data;
            serverThread = new Thread(() =>
            {
                int code;
                try
                {
                    // flags 1 — код первого входа странице приложения (/api/setup/code)
                    code = runFn(Port, Encoding.UTF8.GetBytes(data + "\0"), 1);
                }
                catch (Exception e)
                {
                    Fail("MonoServer упал: " + e.Message);
                    return;
                }
                if (code == 1) Fail("MonoServer не запустился: порт " + Port + " занят другим TorrServer");
                else if (code != 0) Fail("MonoServer остановился с ошибкой (код " + code + "), журнал: " + data + "log/");
            }) { IsBackground = true, Name = "monoserver" };
            serverThread.Start();
        }

        protected override void OnTerminate()
        {
            try
            {
                stopping = true;
                if (stopFn != null) stopFn();
                var c = child;
                if (c != null)
                {
                    // SIGTERM — служба сохранит базу и закроет торренты; не успела — добить
                    kill(c.Id, 15);
                    if (!c.WaitForExit(5000)) c.Kill();
                }
                if (serverThread != null) serverThread.Join(5000);
                if (fallback != null) fallback.Stop();
            }
            catch (Exception e)
            {
                Tizen.Log.Error(LogTag, "stop: " + e.Message);
            }
            base.OnTerminate();
        }

        // Сервер отдельной программой: копия res/monoserver-armv7 в данных (из пакета может не
        // запускаться), сторож — раз в 5 с по /proc: умерла — запустить снова через 10 с.
        // null — запущена, иначе причина
        string StartChild()
        {
            try
            {
                string src = Path.Combine(Application.Current.DirectoryInfo.Resource, "monoserver-armv7");
                if (!File.Exists(src)) return "нет " + src;
                string data = Application.Current.DirectoryInfo.Data;
                string dir = Path.Combine(data, "bin");
                Directory.CreateDirectory(dir);
                string exe = Path.Combine(dir, "MonoServer");
                if (!File.Exists(exe) || new FileInfo(exe).Length != new FileInfo(src).Length || File.GetLastWriteTimeUtc(exe) < File.GetLastWriteTimeUtc(src))
                    File.Copy(src, exe, true);
                if (chmod(exe, 0x1ED) != 0) return "chmod: errno " + Marshal.GetLastWin32Error();
                Launch(exe, data);
                new Thread(() => Watch(exe, data)) { IsBackground = true, Name = "watch" }.Start();
                return null;
            }
            catch (Exception e)
            {
                return e.Message;
            }
        }

        void Launch(string exe, string data)
        {
            var psi = new System.Diagnostics.ProcessStartInfo(exe, Port + " " + data.TrimEnd('/')) { UseShellExecute = false, WorkingDirectory = data };
            psi.Environment["MONOSERVER_LOCAL_SETUP_CODE"] = "1";
            child = System.Diagnostics.Process.Start(psi);
        }

        // Не WaitForExit: на Tizen 9 среда сама забирает дочерние (SIGCHLD), и .NET не узнаёт о выходе
        void Watch(string exe, string data)
        {
            while (!stopping)
            {
                Thread.Sleep(5000);
                var c = child;
                if (stopping || c == null || Directory.Exists("/proc/" + c.Id)) continue;
                Tizen.Log.Error(LogTag, "сервер (pid " + c.Id + ") завершился — перезапуск через 10 с");
                Thread.Sleep(10000);
                if (stopping) return;
                try { Launch(exe, data); }
                catch (Exception e) { Tizen.Log.Error(LogTag, "перезапуск: " + e.Message); }
            }
        }

        // Способы по очереди: файл из пакета (lib/, res/), копия в данных и в /tmp, копия
        // в памяти (memfd). Tizen 5.5 не даёт отобразить файл пакета с исполнением
        // («failed to map segment»), а исполняемую память без файла даёт — на ней JIT .NET
        static IntPtr LoadLibrary(out string how, out string error)
        {
            var errors = new System.Collections.Generic.List<string>();
            how = null;
            string res = Application.Current.DirectoryInfo.Resource.TrimEnd('/');
            string root = Path.GetDirectoryName(res);
            string src = null;
            foreach (var c in new[] { new[] { "lib", Path.Combine(root, "lib", "libmonoserver.so") }, new[] { "res", Path.Combine(res, "libmonoserver.so") } })
            {
                if (!File.Exists(c[1])) continue;
                if (src == null) src = c[1];
                IntPtr h = TryOpen(c[0], c[1], errors);
                if (h != IntPtr.Zero) { how = c[0]; error = null; return h; }
            }
            if (src == null)
            {
                error = "libmonoserver.so нет в пакете (" + root + ")";
                return IntPtr.Zero;
            }
            foreach (var c in new[] { new[] { "data", Application.Current.DirectoryInfo.Data }, new[] { "tmp", "/tmp" } })
            {
                try
                {
                    string dest = Path.Combine(c[1], "libmonoserver.so");
                    File.Copy(src, dest, true);
                    IntPtr h = TryOpen(c[0], dest, errors);
                    if (h != IntPtr.Zero) { how = c[0]; error = null; return h; }
                }
                catch (Exception e) { errors.Add(c[0] + ": " + e.Message); }
            }
            if (RuntimeInformation.ProcessArchitecture == Architecture.Arm)
            {
                try
                {
                    int fd = syscall(SysMemfdCreateArm, "monoserver", 0);
                    if (fd < 0) throw new Exception("memfd_create: errno " + Marshal.GetLastWin32Error());
                    byte[] bytes = File.ReadAllBytes(src);
                    using (var fs = new FileStream(new Microsoft.Win32.SafeHandles.SafeFileHandle((IntPtr)fd, false), FileAccess.Write))
                        fs.Write(bytes, 0, bytes.Length);
                    // fd не закрываем: загрузчик держит своё отображение, но так надёжнее
                    IntPtr h = TryOpen("memfd", "/proc/self/fd/" + fd, errors);
                    if (h != IntPtr.Zero) { how = "memfd"; error = null; return h; }
                }
                catch (Exception e) { errors.Add("memfd: " + e.Message); }
            }
            error = string.Join("; ", errors);
            return IntPtr.Zero;
        }

        static IntPtr TryOpen(string how, string path, System.Collections.Generic.List<string> errors)
        {
            // Пустой dlerror() до dlopen: .NET сам зовёт dlopen при первом P/Invoke
            // и стирает нашу ошибку (на 5.5 вместо причины было «?»)
            dlerror();
            IntPtr h = dlopen(path, RTLD_NOW);
            if (h == IntPtr.Zero)
            {
                string e = LastDlError();
                // «путь: путь: причина» — путь один раз
                errors.Add(how + ": " + e.Replace(path + ": ", ""));
            }
            return h;
        }

        static T Get<T>(IntPtr h, string name) where T : class
        {
            IntPtr p = dlsym(h, name);
            if (p == IntPtr.Zero) throw new Exception("dlsym " + name + ": " + LastDlError());
            return Marshal.GetDelegateForFunctionPointer(p, typeof(T)) as T;
        }

        static string LastDlError()
        {
            IntPtr e = dlerror();
            return e == IntPtr.Zero ? "?" : Marshal.PtrToStringAnsi(e);
        }

        // Причина — в журнал, на экран и на 8099: TorrStream («Об устройстве» →
        // TorrServer на ТВ) и браузер с телефона увидят её по адресу службы
        void Fail(string text)
        {
            Tizen.Log.Error(LogTag, text);
            ShowToast(text);
            try
            {
                var l = new TcpListener(IPAddress.Any, Port);
                l.Start();
                fallback = l;
            }
            catch (Exception e)
            {
                Tizen.Log.Error(LogTag, Port + ": " + e.Message);
                return;
            }
            byte[] body = Encoding.UTF8.GetBytes(text + "\n");
            byte[] head = Encoding.ASCII.GetBytes("HTTP/1.1 503 Service Unavailable\r\nContent-Type: text/plain; charset=utf-8\r\nAccess-Control-Allow-Origin: *\r\nConnection: close\r\nContent-Length: " + body.Length + "\r\n\r\n");
            new Thread(() =>
            {
                while (true)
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
                Tizen.Log.Error(LogTag, "toast: " + e.Message);
            }
        }

        static void Main(string[] args)
        {
            new Program().Run(args);
        }
    }
}
