// MonoServer 2.0 для Samsung Tizen: служба-обвязка. Сам сервер — Rust
// (libmonoserver.so, rust/src/ffi.rs): грузим его в свой процесс dlopen'ом и
// зовём monoserver_run на своей нити — это не запуск программы, которого Tizen
// 5.5 службе не даёт. Не загрузился или упал — на 8090 отвечает сама обвязка
// причиной (503), плюс уведомление на экране.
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
        const int Port = 8090;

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
                Fail("MonoServer не загрузился: " + error);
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
            // Не из пакета — сказать, каким способом (пока tpk пробный: что работает на каких Tizen)
            if (how != "lib") ShowToast("MonoServer: библиотека загружена (" + how + ")");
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

        // Причина — в журнал, на экран и на 8090: TorrStream («Об устройстве» →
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
                Tizen.Log.Error(LogTag, "8090: " + e.Message);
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
