package online.torrstream.monoserver

import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.net.Uri
import org.json.JSONObject
import java.net.HttpURLConnection
import java.net.URL

/**
 * Постер для окна предзагрузки. В magnet-ссылке его нет: если не прислало приложение и
 * нет у сервера, ищем фильм в TMDB по названию раздачи — через зеркала TorrStream.
 */
object Posters {
    private const val MIRRORS_URL = "https://cash94.github.io/apiproxy.json"
    private const val KEY = "064ea5b59beec7eccb3fe99059d58a50"
    private const val IMAGES = "http://nl.imagetmdb.com/t/p/w342"
    private const val MAX_IMAGE = 8 * 1024 * 1024

    private fun fetch(url: String): ByteArray {
        val c = URL(url).openConnection() as HttpURLConnection
        c.connectTimeout = 5000
        c.readTimeout = 10000
        try {
            if (c.responseCode != 200) throw java.io.IOException("HTTP ${c.responseCode}")
            return c.inputStream.use { s ->
                val out = java.io.ByteArrayOutputStream()
                val buf = ByteArray(16384)
                while (true) {
                    val n = s.read(buf)
                    if (n < 0) break
                    out.write(buf, 0, n)
                    if (out.size() > MAX_IMAGE) throw java.io.IOException("слишком большой ответ")
                }
                out.toByteArray()
            }
        } finally {
            c.disconnect()
        }
    }

    fun load(url: String): Bitmap? = try {
        val b = fetch(url)
        val size = BitmapFactory.Options().apply { inJustDecodeBounds = true }
        BitmapFactory.decodeByteArray(b, 0, b.size, size)
        // Постер на экране — до 300 dp: оригиналы TMDB (2000×3000) на приставке съели бы память
        var sample = 1
        while (size.outWidth / (sample * 2) >= 500) sample *= 2
        BitmapFactory.decodeByteArray(b, 0, b.size, BitmapFactory.Options().apply { inSampleSize = sample })
    } catch (_: Exception) {
        null
    }

    private val YEAR = Regex("(?<!\\d)(19[2-9]\\d|20[0-4]\\d)(?!\\d)")
    // Всё от качества, сезона или кодека и дальше — уже не название
    private val TAIL = Regex(
        "(?i)(?<![\\p{L}\\d])(s\\d{1,2}(e\\d{1,3})?|\\d{1,2}x\\d{2}|season|сезон|серии|серия|2160p?|1080[pi]?|720p?|480p?|4k|uhd|bdremux|bdrip|blu-?ray|web-?dl(rip)?|webrip|hdrip|hdtv|dvdrip|dvd|remux|hevc|x26[45]|h\\.?26[45])(?![\\p{L}\\d]).*$"
    )

    /** Название и год из имени раздачи: «Имя / Name (2020) BDRip 1080p» → [Имя, Name], 2020 */
    fun parse(name: String): Pair<List<String>, String?> {
        val s = name.replace(Regex("(?i)\\.(mkv|mp4|avi|ts|m2ts|mov|torrent)$"), "").replace(Regex("[._]+"), " ")
            .replace(Regex("^\\s*(\\[[^]]*]\\s*)+"), "")
        // Год в самом начале — часть названия («2012», «1917»)
        val y = YEAR.findAll(s).filter { it.range.first > 1 }.lastOrNull()
        val head = if (y != null) s.substring(0, y.range.first) else s
        val titles = head.split('/', '|').map { part ->
            part.replace(TAIL, "").replace(Regex("[(\\[].*$"), "").replace(Regex("\\s+"), " ").trim(' ', '-', ',', '.')
        }.filter { it.length > 1 }.distinct()
        return titles.take(2) to y?.value
    }

    /** Ссылка на постер по имени раздачи или null */
    fun find(name: String): String? {
        val (titles, year) = parse(name)
        if (titles.isEmpty()) return null
        for ((api, key) in mirrors()) {
            try {
                for (t in titles) {
                    val found = JSONObject(String(fetch("$api/search/multi?api_key=$key&language=ru-RU&query=${Uri.encode(t)}")))
                        .optJSONArray("results") ?: continue
                    val list = (0 until found.length()).map { found.getJSONObject(it) }
                        .filter { it.optString("media_type") != "person" && it.optString("poster_path").startsWith("/") }
                    // Год известен — только он (±1: премьера и выход в прокат расходятся),
                    // иначе у однофамильца из другого года был бы чужой постер
                    val hit = if (year == null) list.firstOrNull() else {
                        fun diff(o: JSONObject) = (o.optString("release_date") + o.optString("first_air_date")).take(4)
                            .toIntOrNull()?.let { Math.abs(it - year.toInt()) } ?: 99
                        list.firstOrNull { diff(it) == 0 } ?: list.firstOrNull { diff(it) == 1 }
                            ?: list.firstOrNull { it.optString("media_type") == "tv" }
                    }
                    if (hit != null) return IMAGES + hit.optString("poster_path")
                }
                return null
            } catch (_: Exception) {
                // Зеркало молчит — следующее
            }
        }
        return null
    }

    private fun mirrors(): List<Pair<String, String>> {
        try {
            val a = JSONObject(String(fetch(MIRRORS_URL))).optJSONArray("tmdb")
            val list = (0 until (a?.length() ?: 0)).map { a!!.getJSONObject(it) }
                .filter { it.optString("api").startsWith("http") }
                .map { it.optString("api").trimEnd('/') to it.optString("key", KEY) }
            if (list.isNotEmpty()) return list
        } catch (_: Exception) {
        }
        return listOf("http://tsapi.torrstream.online" to KEY, "http://nmapi.duckdns.org" to KEY)
    }
}
