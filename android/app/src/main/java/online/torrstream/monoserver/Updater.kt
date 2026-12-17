package online.torrstream.monoserver

import android.app.Activity
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.provider.Settings
import android.widget.Toast
import androidx.appcompat.app.AlertDialog
import androidx.core.content.FileProvider
import org.json.JSONArray
import org.json.JSONObject
import java.io.File
import java.net.HttpURLConnection
import java.net.URL

/**
 * Обновление приложения из релизов GitHub, как в клиенте TorrStream: при открытии
 * (и кнопкой «Проверить обновления») смотрим последний релиз cash94/MonoServer;
 * версия новее установленной — окно с описанием, «Обновить» скачивает APK и
 * открывает установщик системы. Пререлизы и черновики не предлагаем.
 *
 * После установки BootReceiver ловит MY_PACKAGE_REPLACED и поднимает сервер снова.
 */
object Updater {
    private const val RELEASES = "https://api.github.com/repos/cash94/MonoServer/releases?per_page=10"
    /** Только APK приложения: в релизе лежат ещё пакеты ASUSTOR с тем же .apk */
    private const val APK_PREFIX = "MonoServer-Android-"

    class Release(val version: String, val notes: String, val apkUrl: String)

    /** Скачанный APK, который ждёт разрешения на установку (Android 8+) */
    private var pending: File? = null

    /** «v2.0.8», «2.0.8-beta1» → [2, 0, 8] */
    private fun parts(raw: String): List<Int> =
        raw.trim().removePrefix("v").substringBefore('-').split('.').map { p -> p.filter(Char::isDigit).toIntOrNull() ?: 0 }

    private fun newer(tag: String, current: String): Boolean {
        val a = parts(tag)
        val b = parts(current)
        for (i in 0 until maxOf(a.size, b.size)) {
            val x = a.getOrElse(i) { 0 }
            val y = b.getOrElse(i) { 0 }
            if (x != y) return x > y
        }
        return false
    }

    fun currentVersion(ctx: Context): String =
        try { ctx.packageManager.getPackageInfo(ctx.packageName, 0).versionName ?: "" } catch (e: Exception) { "" }

    private fun open(link: String): HttpURLConnection =
        (URL(link).openConnection() as HttpURLConnection).apply {
            connectTimeout = 15000
            readTimeout = 30000
            setRequestProperty("User-Agent", "MonoServer-Android")
            setRequestProperty("Accept", "application/vnd.github+json")
        }

    private fun fetch(link: String): String {
        val c = open(link)
        try {
            if (c.responseCode != 200) throw IllegalStateException("HTTP " + c.responseCode)
            return c.inputStream.bufferedReader().use { it.readText() }
        } finally {
            c.disconnect()
        }
    }

    private fun apkUrl(assets: JSONArray?): String? {
        if (assets == null) return null
        for (i in 0 until assets.length()) {
            val a = assets.optJSONObject(i) ?: continue
            val name = a.optString("name")
            if (name.startsWith(APK_PREFIX) && name.endsWith(".apk")) return a.optString("browser_download_url")
        }
        return null
    }

    /**
     * Самый новый релиз новее установленной версии. Бросает исключение, если GitHub
     * не ответил; null — стоит последняя. Вызывать не в основном потоке.
     */
    fun check(ctx: Context): Release? {
        val current = currentVersion(ctx)
        val list = JSONArray(fetch(RELEASES))
        for (i in 0 until list.length()) {
            val r: JSONObject = list.optJSONObject(i) ?: continue
            if (r.optBoolean("draft") || r.optBoolean("prerelease")) continue
            val tag = r.optString("tag_name")
            if (!newer(tag, current)) return null
            // Список релизов иногда приходит с пустым assets — тогда вложения по assets_url
            val url = apkUrl(r.optJSONArray("assets"))
                ?: r.optString("assets_url").takeIf { it.isNotEmpty() }?.let { apkUrl(JSONArray(fetch(it))) }
                ?: continue
            val notes = if (r.isNull("body")) "" else r.optString("body")
            return Release(tag.removePrefix("v"), notes, url)
        }
        return null
    }

    /** При открытии приложения: молча, окно — только если есть новая версия */
    fun checkOnLaunch(activity: Activity) {
        Thread {
            val rel = try { check(activity) } catch (e: Exception) { null }
            if (rel != null) activity.runOnUiThread { if (!activity.isFinishing) offer(activity, rel) }
        }.start()
    }

    /** Кнопка «Проверить обновления»: говорим и когда обновлять нечего */
    fun checkNow(activity: Activity) {
        Toast.makeText(activity, "Проверяю обновления…", Toast.LENGTH_SHORT).show()
        Thread {
            val result = try { Result.success(check(activity)) } catch (e: Exception) { Result.failure(e) }
            activity.runOnUiThread {
                if (activity.isFinishing) return@runOnUiThread
                val rel = result.getOrNull()
                when {
                    rel != null -> offer(activity, rel)
                    result.isFailure -> Toast.makeText(activity, "Не удалось проверить обновления: нет связи с GitHub", Toast.LENGTH_LONG).show()
                    else -> Toast.makeText(activity, "Установлена последняя версия " + currentVersion(activity), Toast.LENGTH_LONG).show()
                }
            }
        }.start()
    }

    private fun offer(activity: Activity, rel: Release) {
        // Описание релиза — Markdown; жирный выделяем просто убрав звёздочки
        val notes = rel.notes.replace("**", "").trim()
        AlertDialog.Builder(activity, R.style.DialogTheme)
            .setTitle("Доступна версия " + rel.version)
            .setMessage("Установлена " + currentVersion(activity) + ".\n\n" + notes +
                "\n\nСервер остановится на время установки и запустится снова.")
            .setPositiveButton("Обновить") { _, _ -> download(activity, rel) }
            .setNegativeButton("Позже", null)
            .show()
    }

    private fun download(activity: Activity, rel: Release) {
        val progress = AlertDialog.Builder(activity, R.style.DialogTheme)
            .setTitle("Обновление " + rel.version)
            .setMessage("Загрузка…")
            .setCancelable(false)
            .show()
        val dir = File(activity.getExternalFilesDir(null) ?: activity.filesDir, "update")
        val file = File(dir, "MonoServer.apk")
        Thread {
            var ok = false
            try {
                dir.mkdirs()
                file.delete()
                val c = open(rel.apkUrl)
                try {
                    if (c.responseCode != 200) throw IllegalStateException("HTTP " + c.responseCode)
                    val total = c.contentLength.toLong()
                    var done = 0L
                    var shown = -1
                    c.inputStream.use { input ->
                        file.outputStream().use { out ->
                            val buf = ByteArray(64 * 1024)
                            while (true) {
                                val n = input.read(buf)
                                if (n < 0) break
                                out.write(buf, 0, n)
                                done += n
                                val prc = if (total > 0) (done * 100 / total).toInt() else -1
                                if (prc != shown) {
                                    shown = prc
                                    val text = if (prc >= 0) "Загрузка: $prc %" else "Загрузка: " + (done shr 20) + " МБ"
                                    activity.runOnUiThread { progress.setMessage(text) }
                                }
                            }
                        }
                    }
                    ok = total <= 0 || done == total
                } finally {
                    c.disconnect()
                }
            } catch (e: Exception) {
                ok = false
            }
            activity.runOnUiThread {
                if (progress.isShowing) progress.dismiss()
                if (activity.isFinishing) return@runOnUiThread
                if (ok) install(activity, file)
                else Toast.makeText(activity, "Не удалось скачать обновление", Toast.LENGTH_LONG).show()
            }
        }.start()
    }

    /** Вернулись из экрана разрешений: установку разрешили — ставим скачанное */
    fun resume(activity: Activity) {
        val file = pending ?: return
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O && !activity.packageManager.canRequestPackageInstalls()) return
        if (file.exists()) install(activity, file) else pending = null
    }

    private fun install(activity: Activity, file: File) {
        // Android 8+: установка из приложения — отдельное разрешение пользователя
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O && !activity.packageManager.canRequestPackageInstalls()) {
            Toast.makeText(activity, "Разрешите MonoServer устанавливать приложения и вернитесь назад", Toast.LENGTH_LONG).show()
            pending = file
            val ask = Intent(Settings.ACTION_MANAGE_UNKNOWN_APP_SOURCES, Uri.parse("package:" + activity.packageName))
            if (!Autostart.open(activity, ask)) {
                Toast.makeText(activity, "На устройстве нет такого экрана — разрешите установку в настройках системы", Toast.LENGTH_LONG).show()
            }
            return
        }
        pending = null
        val uri = FileProvider.getUriForFile(activity, activity.packageName + ".update_provider", file)
        val intent = Intent(Intent.ACTION_VIEW).apply {
            setDataAndType(uri, "application/vnd.android.package-archive")
            addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_ACTIVITY_NEW_TASK)
        }
        if (!Autostart.open(activity, intent)) {
            Toast.makeText(activity, "На устройстве нет установщика приложений", Toast.LENGTH_LONG).show()
        }
    }
}
