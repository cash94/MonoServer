package online.torrstream.monoserver

import android.annotation.SuppressLint
import android.content.res.Configuration
import android.graphics.Bitmap
import android.graphics.Color
import android.graphics.drawable.ClipDrawable
import android.graphics.drawable.LayerDrawable
import android.net.Uri
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.text.TextUtils
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.view.WindowManager
import android.widget.Button
import android.widget.FrameLayout
import android.widget.ImageView
import android.widget.LinearLayout
import android.widget.ProgressBar
import android.widget.ScrollView
import android.widget.TextView
import androidx.appcompat.app.AppCompatActivity
import org.json.JSONObject
import java.net.HttpURLConnection
import java.util.Locale

/**
 * Просмотр по magnet-ссылке: её присылает любое приложение, где нет своего клиента
 * TorrServer (в системном окне «Открыть с помощью» выбирают MonoServer).
 *
 * Сервер (свой или внешний — Server.current) получает торрент, и окно предзагрузки
 * показывает, как набираются пиры и буфер. Набрался — поток уходит выбранному плееру
 * (Players). В раздаче несколько видео — сначала список файлов; в него же возвращаются
 * из плеера, чтобы включить следующую серию.
 */
class PlayActivity : AppCompatActivity() {

    private class VideoFile(val id: Long, val path: String, val length: Long) {
        val name = path.substringAfterLast('/')
    }

    private enum class Step { CONNECT, FILES, PRELOAD, READY, ERROR }

    private val handler = Handler(Looper.getMainLooper())
    private lateinit var server: Server.Target
    private lateinit var magnet: String

    // ── Состояние: разметка собирается из него заново при повороте экрана ──
    private var step = Step.CONNECT
    private var title = ""
    private var message = ""
    private var hash = ""
    private var poster: Bitmap? = null
    private var files = emptyList<VideoFile>()
    private var current: VideoFile? = null
    private var stats = JSONObject()
    /** Плеер уже открывали: по возврату из него — список файлов или закрыть окно */
    private var launched = false
    private var leftForPlayer = false
    /** Буфер набран целиком (а не «Смотреть» раньше времени) */
    private var buffered = false

    /** Номер текущей работы: ответы прошлых (отменённых) потоков не принимаем */
    @Volatile private var job = 0
    @Volatile private var preloadConn: HttpURLConnection? = null
    /** На телефоне окно собирается под новый размер, без запросов заново */
    private var layoutStep: Step? = null

    private lateinit var content: LinearLayout
    private lateinit var posterView: ImageView
    private var titleView: TextView? = null
    private var fileView: TextView? = null
    private var stateView: TextView? = null
    private var bar: ProgressBar? = null
    private var percentView: TextView? = null
    private var bufferView: TextView? = null
    private var peersView: TextView? = null
    private var seedsView: TextView? = null
    private var speedView: TextView? = null

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        ServerService.init(this)
        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        server = Server.current(this)
        // toString, а не path: у magnet всё содержимое — в части после «:»
        magnet = intent?.data?.toString().orEmpty()
        title = extra("title", "Title", "displayName") ?: magnetName(magnet)
        launched = savedInstanceState?.getBoolean("launched") ?: false
        // Пока смотрели, система выгрузила окно: фильм уже открывали — запускать заново не нужно
        if (launched && savedInstanceState?.getBoolean("single") == true) { finish(); return }
        rebuild()
        if (!magnet.startsWith("magnet:", ignoreCase = true)) { fail("Это не magnet-ссылка"); return }
        extra("poster", "Poster")?.takeIf { it.startsWith("http") }?.let { loadPoster(it) }
        connect()
    }

    private fun extra(vararg names: String): String? =
        names.firstNotNullOfOrNull { n -> intent?.extras?.get(n)?.toString()?.trim()?.takeIf { it.isNotEmpty() } }

    override fun onSaveInstanceState(out: Bundle) {
        super.onSaveInstanceState(out)
        out.putBoolean("launched", launched)
        out.putBoolean("single", files.size < 2)
    }

    override fun onConfigurationChanged(c: Configuration) {
        super.onConfigurationChanged(c)
        layoutStep = null
        rebuild()
    }

    // Не onStop/onStart: плеер, закрытый сразу (файл не открылся), до onStop не доводит
    override fun onPause() {
        super.onPause()
        if (launched) leftForPlayer = true
    }

    override fun onResume() {
        super.onResume()
        if (!leftForPlayer) return
        leftForPlayer = false
        // Вернулись из плеера: сериал — к списку серий, фильм — туда, откуда пришли
        if (files.size > 1) go(Step.FILES) else finish()
    }

    // Не в onDestroy: система зовёт его с опозданием до нескольких секунд, и снятие
    // доставалось бы этой же раздаче, открытой за это время заново
    override fun finish() {
        if (!isFinishing) {
            job++
            closePreload()
            if (!launched && hash.isNotEmpty()) drop(hash)
        }
        super.finish()
    }

    override fun onDestroy() {
        job++
        closePreload()
        super.onDestroy()
    }

    /** Передумали смотреть — сервер не должен качать дальше */
    private fun drop(h: String) {
        val ctx = applicationContext
        val t = server
        Thread({
            try { Server.torrents(ctx, t, JSONObject().put("action", "drop").put("hash", h)) } catch (_: Exception) { }
        }, "torrent-drop").start()
    }

    // ==================== РАБОТА ====================

    /** Поток работы; ui — выполнить на экране, если работу не отменили */
    private fun work(name: String, body: (id: Int, ui: (() -> Unit) -> Unit) -> Unit) {
        val id = ++job
        Thread({
            fun post(f: () -> Unit) { handler.post { if (id == job && !isFinishing) f() } }
            try {
                body(id, ::post)
            } catch (e: Exception) {
                ServerService.log("Magnet: ${e.message ?: e.javaClass.simpleName}")
                post { fail(explain(e)) }
            }
        }, name).start()
    }

    private fun explain(e: Exception): String = when (e) {
        is Server.HttpException -> e.message ?: "Ошибка сервера"
        is java.io.IOException ->
            if (server.external) "Внешний сервер ${server.base} не отвечает" else "Сервер не отвечает — подробности в журнале"
        else -> e.message ?: e.javaClass.simpleName
    }

    /** Сервер → торрент → метаданные */
    private fun connect() {
        go(Step.CONNECT)
        message = if (server.external) "Подключение к ${server.base}…" else "Запуск сервера…"
        if (!server.external && !ServerService.running) ServerService.start(this)
        renderStats()
        val ctx = applicationContext
        val asked = title
        work("magnet-add") { id, ui ->
            if (!waitServer(id)) {
                if (id == job) ui { fail(if (server.external) "Внешний сервер ${server.base} не отвечает" else "Сервер не запустился: ${ServerService.state}") }
                return@work
            }
            ui { message = "Поиск раздачи…"; renderStats() }
            val added = JSONObject(Server.torrents(ctx, server, JSONObject()
                .put("action", "add").put("link", magnet).put("title", asked)
                .put("poster", extra("poster", "Poster") ?: "")
                .put("save_to_db", Players.saveTorrents(ctx))))
            val h = added.optString("hash")
            if (h.isEmpty()) throw IllegalStateException("Сервер не принял magnet-ссылку")
            // Окно закрыли, пока сервер отвечал: finish() ещё не знал, что снимать
            if (id != job) { if (isFinishing) drop(h); return@work }
            ui { hash = h }
            var o = added
            val until = System.currentTimeMillis() + INFO_TIMEOUT_MS
            while (id == job && videos(o) == null) {
                if (System.currentTimeMillis() > until) {
                    ui { fail("Не нашлось ни одного пира с этой раздачей — возможно, её никто не раздаёт") }
                    return@work
                }
                Thread.sleep(POLL_MS)
                o = JSONObject(Server.torrents(ctx, server, JSONObject().put("action", "get").put("hash", h)))
                val now = o
                ui { stats = now; message = "Получение списка файлов…"; renderStats() }
            }
            val name = o.optString("title").ifEmpty { o.optString("name") }
            val list = videos(o).orEmpty()
            val serverPoster = o.optString("poster")
            ui {
                if (title.isEmpty()) title = name
                files = list
                if (poster == null) loadPoster(serverPoster.takeIf { it.startsWith("http") })
                when {
                    list.isEmpty() -> fail("В раздаче нет видео")
                    launched -> if (list.size > 1) go(Step.FILES) else finish()
                    list.size == 1 -> preload(list[0])
                    else -> go(Step.FILES)
                }
            }
        }
    }

    private fun waitServer(id: Int): Boolean {
        val until = System.currentTimeMillis() + if (server.external) EXTERNAL_WAIT_MS else LOCAL_WAIT_MS
        while (id == job) {
            if (Server.echo(server.base) != null) return true
            if (System.currentTimeMillis() > until) return false
            Thread.sleep(400)
        }
        return false
    }

    /** Видео раздачи по порядку серий; null — метаданных ещё нет */
    private fun videos(o: JSONObject): List<VideoFile>? {
        val a = o.optJSONArray("file_stats") ?: return null
        if (a.length() == 0) return null
        return (0 until a.length()).map { a.getJSONObject(it) }
            .map { VideoFile(it.optLong("id"), it.optString("path"), it.optLong("length")) }
            .filter { it.name.substringAfterLast('.', "").lowercase() in VIDEO }
            // Ролик-образец рядом с фильмом — не повод спрашивать, что включить
            .let { all -> all.filterNot { SAMPLE.containsMatchIn(it.name) }.ifEmpty { all } }
            .sortedWith { x, y -> natural(x.path, y.path) }
    }

    private fun preload(f: VideoFile) {
        current = f
        stats = JSONObject()
        buffered = false
        message = "Предзагрузка…"
        go(Step.PRELOAD)
        val ctx = applicationContext
        val h = hash
        work("magnet-preload") { id, ui ->
            // Запрос держится, пока сервер набирает буфер; ход — из состояния торрента
            Thread({
                while (id == job) {
                    try {
                        val o = JSONObject(Server.torrents(ctx, server, JSONObject().put("action", "get").put("hash", h), 5000))
                        ui { if (step == Step.PRELOAD) { stats = o; renderStats() } }
                    } catch (_: Exception) {
                        // Один пропущенный ответ не страшен: об ошибке скажет сама предзагрузка
                    }
                    Thread.sleep(POLL_MS)
                }
            }, "magnet-stats").start()
            val c = Server.connect(ctx, server, "/stream/${Uri.encode(f.name)}?link=$h&index=${f.id}&preload", 0)
            preloadConn = c
            try {
                if (id != job) return@work
                Server.read(c)
            } finally {
                c.disconnect()
                if (preloadConn === c) preloadConn = null
            }
            ui { buffered = true; open(f) }
        }
    }

    /** Отключение — из потока: close() сокета на экране Android считает сетью в главном потоке */
    private fun closePreload() {
        val c = preloadConn ?: return
        preloadConn = null
        Thread({ try { c.disconnect() } catch (_: Exception) { } }, "preload-close").start()
    }

    /** Поток — плееру: предзагрузка готова или нажали «Смотреть сейчас» */
    private fun open(f: VideoFile) {
        go(Step.READY)
        message = "Открываю плеер…"
        renderStats()
        val ctx = applicationContext
        val h = hash
        work("magnet-open") { id, ui ->
            val url = Server.streamUrl(ctx, server, h, f.id, f.name)
            ui {
                val name = if (files.size > 1) f.name.substringBeforeLast('.') else title.ifEmpty { f.name }
                Players.play(this, url, name) { ok ->
                    if (id != job || isFinishing) return@play
                    if (ok) launched = true
                    message = if (ok) "Видео открыто в плеере" else "Буфер готов"
                    renderStats()
                }
            }
        }
    }

    private fun loadPoster(url: String?) {
        val name = magnetName(magnet).ifEmpty { title }
        Thread({
            val b = url?.let { Posters.load(it) } ?: Posters.find(title.ifEmpty { name })?.let { Posters.load(it) }
                ?: if (name != title && name.isNotEmpty()) Posters.find(name)?.let { Posters.load(it) } else null
            if (b != null) handler.post { if (!isFinishing) { poster = b; showPoster() } }
        }, "poster").start()
    }

    private fun fail(text: String) {
        job++
        closePreload()
        message = text
        go(Step.ERROR)
    }

    // ==================== ЭКРАН ====================

    private fun go(s: Step) {
        if (s == Step.FILES) { job++; closePreload() }
        step = s
        rebuild()
    }

    private fun dp(v: Int) = Ui.dp(this, v)

    private fun rebuild() {
        // Предзагрузка, готовность и подключение — один экран: пересборка сбросила бы фокус пульта
        val same = layoutStep != null && (layoutStep == step || (layoutStep == Step.PRELOAD && step == Step.READY))
        if (same && step != Step.FILES && step != Step.ERROR) { renderStats(); return }
        layoutStep = step
        val wide = resources.configuration.screenWidthDp >= 600
        Ui.compact = wide
        val side = dp(if (Ui.isTv(this)) 48 else 20)
        val root = LinearLayout(this).apply {
            orientation = if (wide) LinearLayout.HORIZONTAL else LinearLayout.VERTICAL
            gravity = if (wide) Gravity.CENTER_VERTICAL else Gravity.CENTER_HORIZONTAL
            setPadding(side, dp(24), side, dp(24))
        }
        posterView = ImageView(this).apply {
            scaleType = ImageView.ScaleType.CENTER_CROP
            background = Ui.rounded(Ui.CARD, dp(14), Ui.CARD_LINE, dp(1))
            clipToOutline = true
            contentDescription = "Постер"
        }
        // Список серий на телефоне нужнее крупного постера
        val small = !wide && step == Step.FILES
        val h = if (wide) minOf(dp(390), (resources.displayMetrics.heightPixels * 0.72f).toInt()) else dp(if (small) 120 else 270)
        root.addView(posterView, LinearLayout.LayoutParams(h * 2 / 3, h).apply {
            if (wide) rightMargin = dp(32) else bottomMargin = dp(if (small) 14 else 22)
        })
        content = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        // Список файлов занимает всю высоту и прокручивается внутри, остальное — по центру
        val high = if (step == Step.FILES) ViewGroup.LayoutParams.MATCH_PARENT else ViewGroup.LayoutParams.WRAP_CONTENT
        root.addView(content, if (wide) LinearLayout.LayoutParams(0, high, 1f) else Ui.matchWidth())
        titleView = null; fileView = null; stateView = null; bar = null; percentView = null
        bufferView = null; peersView = null; seedsView = null; speedView = null

        titleView = Ui.text(this, if (wide) 26f else 20f, bold = true).apply {
            maxLines = 3
            ellipsize = TextUtils.TruncateAt.END
            if (!wide) gravity = Gravity.CENTER_HORIZONTAL
        }
        content.addView(titleView, Ui.matchWidth())
        val focus = when (step) {
            Step.FILES -> buildFiles(wide)
            Step.ERROR -> buildError()
            else -> buildProgress(wide)
        }
        setContentView(FrameLayout(this).apply {
            setBackgroundColor(Ui.BG)
            // Список серий на телевизоре прокручивается сам (buildFiles), постер стоит на месте
            if (wide) addView(root, FrameLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT))
            else addView(ScrollView(this@PlayActivity).apply { isFillViewport = true; isFocusable = false; addView(root) })
        })
        showPoster()
        renderStats()
        // При управлении касанием ничего не делает; приставки не всегда называют себя ТВ
        focus?.requestFocus()
    }

    private fun showPoster() {
        val b = poster
        if (b != null) {
            posterView.scaleType = ImageView.ScaleType.CENTER_CROP
            posterView.setImageBitmap(b)
        } else {
            posterView.scaleType = ImageView.ScaleType.CENTER_INSIDE
            posterView.setImageResource(R.mipmap.ic_launcher)
        }
    }

    private fun buildProgress(wide: Boolean): View {
        fileView = Ui.text(this, 14f, Ui.MUTED).apply {
            maxLines = 2
            ellipsize = TextUtils.TruncateAt.MIDDLE
            setPadding(0, dp(6), 0, 0)
            if (!wide) gravity = Gravity.CENTER_HORIZONTAL
        }
        content.addView(fileView, Ui.matchWidth())

        val line = LinearLayout(this).apply { orientation = LinearLayout.HORIZONTAL; gravity = Gravity.CENTER_VERTICAL }
        stateView = Ui.text(this, 16f)
        line.addView(stateView, LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f))
        percentView = Ui.text(this, 18f, Ui.ACCENT, bold = true)
        line.addView(percentView)
        content.addView(line, Ui.matchWidth(dp(22)))

        bar = ProgressBar(this, null, android.R.attr.progressBarStyleHorizontal).apply {
            max = 1000
            isIndeterminate = false
            val fill = ClipDrawable(Ui.rounded(Ui.ACCENT, dp(5)), Gravity.START, ClipDrawable.HORIZONTAL)
            progressDrawable = LayerDrawable(arrayOf(Ui.rounded(Color.parseColor("#26262E"), dp(5)), fill)).apply {
                setId(0, android.R.id.background)
                setId(1, android.R.id.progress)
            }
        }
        content.addView(bar, LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, dp(10)).apply { topMargin = dp(10) })

        val tiles = LinearLayout(this).apply { orientation = LinearLayout.HORIZONTAL }
        fun tile(label: String): TextView {
            val v = Ui.text(this, if (wide) 18f else 16f, bold = true).apply { maxLines = 1 }
            tiles.addView(LinearLayout(this).apply {
                orientation = LinearLayout.VERTICAL
                background = Ui.rounded(Ui.CARD, dp(12), Ui.CARD_LINE, dp(1))
                setPadding(dp(12), dp(10), dp(8), dp(10))
                addView(Ui.text(this@PlayActivity, 12f, Ui.MUTED).apply { text = label; maxLines = 1 })
                addView(v)
            }, LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f).apply { if (tiles.childCount > 0) leftMargin = dp(8) })
            return v
        }
        peersView = tile("Пиры")
        seedsView = tile("Сиды")
        speedView = tile("Скорость")
        content.addView(tiles, Ui.matchWidth(dp(18)))
        bufferView = Ui.text(this, 13f, Ui.MUTED).apply { setPadding(0, dp(10), 0, 0) }
        content.addView(bufferView, Ui.matchWidth())

        val row = LinearLayout(this).apply { orientation = LinearLayout.HORIZONTAL }
        val watch = Ui.button(this, "Смотреть", Ui.Kind.PRIMARY) { current?.let { open(it) } }
        val player = Ui.button(this, "") { }
        fun playerLabel() { player.text = "Плеер: ${Players.label(this)}" }
        playerLabel()
        player.setOnClickListener { Players.showChoice(this) { playerLabel() } }
        player.maxLines = 1
        player.ellipsize = TextUtils.TruncateAt.END
        val cancel = Ui.button(this, "Отмена") { back() }
        val showWatch = step == Step.PRELOAD || step == Step.READY
        val parts = if (showWatch) listOf(watch, player, cancel) else listOf(player, cancel)
        if (wide) {
            parts.forEachIndexed { i, b ->
                row.addView(b, LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f).apply { if (i > 0) leftMargin = dp(10) })
            }
            content.addView(row, Ui.matchWidth(dp(22)))
        } else {
            parts.forEachIndexed { i, b -> content.addView(b, Ui.matchWidth(dp(if (i == 0) 20 else 10))) }
        }
        return if (showWatch) watch else cancel
    }

    private fun buildFiles(wide: Boolean): View? {
        content.addView(Ui.text(this, 14f, Ui.MUTED).apply {
            text = "Выберите видео · ${files.size}"
            setPadding(0, dp(6), 0, dp(12))
            if (!wide) gravity = Gravity.CENTER_HORIZONTAL
        }, Ui.matchWidth())
        val list = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        var focus: View? = null
        files.forEachIndexed { i, f ->
            val now = f.id == current?.id
            val b = Ui.button(this, "${f.name.substringBeforeLast('.')}\n${size(f.length)}" + if (now) " · открывали" else "") { preload(f) }
            b.gravity = Gravity.START or Gravity.CENTER_VERTICAL
            if (now) b.setTextColor(Ui.ACCENT)
            list.addView(b, Ui.matchWidth(if (i == 0) 0 else dp(8)))
            if (focus == null || now) focus = b
        }
        if (wide) content.addView(ScrollView(this).apply { isFocusable = false; addView(list) }, LinearLayout.LayoutParams(
            ViewGroup.LayoutParams.MATCH_PARENT, 0, 1f))
        else content.addView(list, Ui.matchWidth())
        return focus
    }

    private fun buildError(): View {
        content.addView(Ui.text(this, 16f, Ui.ERR).apply { text = message; setPadding(0, dp(16), 0, dp(20)) }, Ui.matchWidth())
        val retry = Ui.button(this, "Повторить", Ui.Kind.PRIMARY) {
            val f = current
            if (f != null && hash.isNotEmpty()) preload(f) else { server = Server.current(this); connect() }
        }
        val close = Ui.button(this, "Закрыть") { finish() }
        if (magnet.startsWith("magnet:", ignoreCase = true)) content.addView(retry, Ui.matchWidth())
        content.addView(close, Ui.matchWidth(dp(10)))
        return if (retry.parent != null) retry else close
    }

    /** Числа на экране предзагрузки; на остальных — только название */
    @SuppressLint("SetTextI18n")
    private fun renderStats() {
        titleView?.text = title.ifEmpty { if (hash.isEmpty()) "Раздача по magnet-ссылке" else hash }
        val state = stateView ?: return
        state.text = message
        val f = current
        fileView?.text = if (f == null) "" else (if (files.size > 1) "${f.name} · " else "") + size(f.length)
        val need = stats.optLong("preload_size")
        // Последний опрос был до конца предзагрузки — на готовом экране он бы отставал
        val got = if (buffered) need else stats.optLong("preloaded_bytes")
        val part = when {
            buffered -> 1.0
            need <= 0 -> 0.0
            else -> (got.toDouble() / need).coerceIn(0.0, 1.0)
        }
        bar?.progress = (part * 1000).toInt()
        percentView?.text = if (step == Step.CONNECT) "" else "${(part * 100).toInt()} %"
        peersView?.text = "${stats.optInt("active_peers")} / ${stats.optInt("total_peers")}"
        seedsView?.text = "${stats.optInt("connected_seeders")}"
        speedView?.text = speed(stats.optDouble("download_speed", 0.0))
        bufferView?.text = if (need > 0) "Загружено ${size(minOf(got, need))} из ${size(need)}" else " "
    }

    /** «Отмена» и «Назад»: из предзагрузки серии — к списку, иначе закрыть окно */
    private fun back() {
        if (files.size > 1 && (step == Step.PRELOAD || step == Step.READY || step == Step.ERROR)) go(Step.FILES) else finish()
    }

    @Deprecated("Deprecated in Java")
    override fun onBackPressed() = back()

    private fun size(b: Long): String = when {
        b >= 1L shl 30 -> String.format(Locale("ru"), "%.2f ГБ", b / 1073741824.0)
        b >= 1L shl 20 -> String.format(Locale("ru"), "%.0f МБ", b / 1048576.0)
        else -> "${b / 1024} КБ"
    }

    private fun speed(b: Double): String =
        if (b >= 1048576) String.format(Locale("ru"), "%.1f МБ/с", b / 1048576) else "${(b / 1024).toInt()} КБ/с"

    companion object {
        private const val POLL_MS = 700L
        private const val LOCAL_WAIT_MS = 40_000L
        private const val EXTERNAL_WAIT_MS = 8_000L
        private const val INFO_TIMEOUT_MS = 180_000L
        private val SAMPLE = Regex("(^|[^a-zа-я])sample([^a-zа-я]|$)", RegexOption.IGNORE_CASE)
        private val VIDEO = setOf("mkv", "mk3d", "mp4", "m4v", "avi", "ts", "m2ts", "mts", "webm", "mov", "wmv",
            "flv", "mpg", "mpeg", "vob", "ogv", "3gp", "divx")

        /** Название из magnet-ссылки (dn); её вид «magnet:?…» Uri считает непрозрачным — разбираем сами */
        fun magnetName(link: String): String = link.substringAfter('?', "").split('&')
            .firstOrNull { it.startsWith("dn=", ignoreCase = true) }
            ?.let { try { java.net.URLDecoder.decode(it.substring(3), "UTF-8").trim() } catch (_: Exception) { "" } } ?: ""

        /** «Серия 2» раньше «Серия 10» */
        fun natural(a: String, b: String): Int {
            val parts = Regex("\\d+|\\D+")
            val x = parts.findAll(a.lowercase()).map { it.value }.toList()
            val y = parts.findAll(b.lowercase()).map { it.value }.toList()
            for (i in 0 until minOf(x.size, y.size)) {
                val c = if (x[i][0].isDigit() && y[i][0].isDigit())
                    java.math.BigInteger(x[i]).compareTo(java.math.BigInteger(y[i])) else x[i].compareTo(y[i])
                if (c != 0) return c
            }
            return x.size - y.size
        }
    }
}
