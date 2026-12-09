// TorrServer для Samsung Tizen 5.5 — обвязка Tizen. На Tizen 5.5 служба не может
// запустить ни одну программу и загрузить свою .so (см. ffprobe-service в TorrStream-Tizen), так что
// официальный TorrServer (Go) там не работает. Эта служба — TorrServer на C#:
// MonoTorrent (TorrEngine.cs) и API TorrServer MatriX на 8090 (HttpApi.cs), так
// что TorrStream и Lampa видят её как обычный TorrServer.
// Стартует вместе с телевизором (on-boot), ещё её будит страница пакета
// (app/). Данные — каталог данных приложения: база торрентов,
// настройки, кэш DHT и метаданных; сами фильмы — только в памяти.
using System;
using Tizen.Applications;

namespace TorrStreamTorrServer
{
    class Program : ServiceApplication
    {
        const string LogTag = "TorrStreamTorrServer";

        TorrServerHost host;

        // glibc: не больше 4 арен (по умолчанию — по одной на нить, до 8 на ядро) и
        // буферы от 256 КБ всегда через mmap — иначе освобождённое остаётся внутри
        // арен и «Прочее» растёт (то же в MonoServer 2.0, rust/src/lib.rs tune_malloc)
        [System.Runtime.InteropServices.DllImport("libc.so.6")]
        static extern int mallopt(int param, int value);
        const int M_MMAP_THRESHOLD = -3, M_ARENA_MAX = -8;

        protected override void OnCreate()
        {
            base.OnCreate();
            try
            {
                mallopt(M_MMAP_THRESHOLD, 256 * 1024);
                mallopt(M_ARENA_MAX, 4);
            }
            catch (Exception e)
            {
                Tizen.Log.Error(LogTag, "mallopt: " + e.Message);
            }
            // Журнал службы на телевизоре не прочитать — код первого входа покажет страница пакета (app/)
            host = new TorrServerHost { LocalSetupCode = true };
            try
            {
                host.Start(Application.Current.DirectoryInfo.Data, TorrServerHost.DefaultPort, msg => Tizen.Log.Info(LogTag, msg));
            }
            catch (Exception e)
            {
                Tizen.Log.Error(LogTag, "start: " + e);
                // Чаще всего — порт 8090 уже занят другим TorrServer (служба no-cover)
                ShowToast("MonoServer не запустился: " + e.Message);
            }
        }

        protected override void OnTerminate()
        {
            if (host != null) host.Stop();
            base.OnTerminate();
        }

        // Служба одна (multiple="false"): запуск при живом процессе — страница пакета,
        // sdb execute, клиент — приходит сюда, а не новым процессом. Порт перестал
        // отвечать — запуск это и должен чинить: проверить и открыть заново
        protected override void OnAppControlReceived(AppControlReceivedEventArgs e)
        {
            base.OnAppControlReceived(e);
            var api = host?.Api;
            if (api == null) return;
            // Подключение к себе ждёт до 2 с на адрес — не на главной нити
            System.Threading.ThreadPool.QueueUserWorkItem(_ =>
            {
                try { api.EnsureListening(); }
                catch (Exception ex) { Tizen.Log.Error(LogTag, "EnsureListening: " + ex.Message); }
            });
        }

        // Системе мало памяти: фоновую службу она закрывает первой — отдать, что можно
        protected override void OnLowMemory(LowMemoryEventArgs e)
        {
            base.OnLowMemory(e);
            var engine = host?.Engine;
            if (engine == null) return;
            if (e.LowMemoryStatus == LowMemoryStatus.SoftWarning || e.LowMemoryStatus == LowMemoryStatus.HardWarning)
            {
                try { engine.ReleaseMemory(e.LowMemoryStatus == LowMemoryStatus.HardWarning); }
                catch (Exception ex) { Tizen.Log.Error(LogTag, "ReleaseMemory: " + ex.Message); }
            }
        }

        // Системное уведомление (org.tizen.alert-syspopup) — как у службы ffprobe;
        // только при ошибке, чтобы не мелькать на каждом включении телевизора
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
