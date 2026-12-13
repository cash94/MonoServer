package online.torrstream.monoserver

import android.content.Context
import android.net.Uri
import android.util.Base64
import org.json.JSONObject
import java.io.File
import java.io.IOException
import java.net.HttpURLConnection
import java.net.URL

/**
 * Сервер, с которым работает приложение: свой, на этом устройстве (ServerService), или
 * внешний — MonoServer либо TorrServer на другом устройстве (ExternalServerActivity).
 * На внешний уходят magnet-ссылки (PlayActivity), сервер на самом устройстве тогда не нужен
 * и сам не запускается (Autostart).
 */
object Server {
    /** base — «http://192.168.1.10:8099», без слэша в конце */
    class Target(val base: String, val external: Boolean, val login: String, val password: String)

    /** Ответ сервера не 200; code 401 — нужен логин и пароль */
    class HttpException(val code: Int, text: String) : IOException(text)

    private fun prefs(ctx: Context) = ctx.getSharedPreferences("external", Context.MODE_PRIVATE)

    fun external(ctx: Context) = prefs(ctx).getBoolean("on", false) && address(ctx).isNotEmpty()
    fun address(ctx: Context): String = prefs(ctx).getString("url", "") ?: ""
    fun login(ctx: Context): String = prefs(ctx).getString("login", "") ?: ""
    fun password(ctx: Context): String = prefs(ctx).getString("password", "") ?: ""

    fun setExternal(ctx: Context, url: String, login: String, password: String) = prefs(ctx).edit()
        .putBoolean("on", true).putString("url", url).putString("login", login).putString("password", password).apply()

    /** Снова сервер этого устройства; адрес внешнего помним — пригодится в следующий раз */
    fun setLocal(ctx: Context) = prefs(ctx).edit().putBoolean("on", false).apply()

    fun local(ctx: Context) = Target("http://127.0.0.1:${Env.port(ctx)}", false, "", "")

    fun current(ctx: Context) =
        if (external(ctx)) Target(address(ctx), true, login(ctx), password(ctx)) else local(ctx)

    /**
     * Адреса, по которым пробовать введённое. Протокол и порт можно не писать: без
     * протокола — http, без обоих — порты MonoServer (8099 на Android, 8090 на остальных),
     * затем 80. Пусто — адрес не похож на адрес.
     */
    fun candidates(input: String): List<String> {
        val m = Regex("^(https?)://", RegexOption.IGNORE_CASE).find(input.trim())
        val rest = input.trim().substring(m?.value?.length ?: 0).substringBefore('?').substringBefore('#').trimEnd('/')
        val authority = rest.substringBefore('/')
        if (authority.isEmpty() || rest.any { it.isWhitespace() } || authority.contains('@') || rest.contains("://")) return emptyList()
        val hasPort = Regex(":\\d{1,5}$").containsMatchIn(authority)
        val scheme = m?.groupValues?.get(1)?.lowercase() ?: "http"
        if (m != null || hasPort || rest.contains('/')) return listOf("$scheme://$rest")
        return listOf("http://$rest:${Env.DEFAULT_PORT}", "http://$rest:8090", "http://$rest")
    }

    // ==================== ЗАПРОСЫ ====================

    /** Соединение с входом, который нужен серверу; body — POST с JSON */
    fun connect(ctx: Context, t: Target, path: String, readTimeoutMs: Int, auth: Boolean = true): HttpURLConnection {
        val c = URL(t.base + path).openConnection() as HttpURLConnection
        c.connectTimeout = 5000
        c.readTimeout = readTimeoutMs
        if (!auth) return c
        if (t.external) {
            if (t.login.isNotEmpty()) {
                c.setRequestProperty("Authorization", "Basic " +
                    Base64.encodeToString("${t.login}:${t.password}".toByteArray(), Base64.NO_WRAP))
            }
        } else {
            // Ключ приложения (служба пишет его в local.key при запуске): с ним свой
            // сервер пускает и при включённом входе — пароль admin приложению не нужен
            val key = try { File(Env.dataDir(ctx), "local.key").readText().trim() } catch (_: Exception) { "" }
            if (key.isNotEmpty()) c.setRequestProperty("X-MonoServer-Local", key)
        }
        return c
    }

    /** Ответ текстом; не 200 — [HttpException] с текстом сервера */
    fun read(c: HttpURLConnection): String {
        val code = c.responseCode
        if (code == 200) return c.inputStream.bufferedReader().readText()
        val text = try { c.errorStream?.bufferedReader()?.readText()?.trim()?.take(200) } catch (_: Exception) { null }
        throw HttpException(code, when (code) {
            401 -> "Серверу нужны логин и пароль — укажите их в настройках внешнего сервера"
            else -> "Сервер ответил $code" + if (text.isNullOrEmpty()) "" else ": $text"
        })
    }

    fun get(ctx: Context, t: Target, path: String, readTimeoutMs: Int = 10000, auth: Boolean = true): String {
        val c = connect(ctx, t, path, readTimeoutMs, auth)
        try { return read(c) } finally { c.disconnect() }
    }

    /** POST /torrents: {"action":…} */
    fun torrents(ctx: Context, t: Target, body: JSONObject, readTimeoutMs: Int = 20000): String {
        val c = connect(ctx, t, "/torrents", readTimeoutMs)
        try {
            c.requestMethod = "POST"
            c.doOutput = true
            c.setRequestProperty("Content-Type", "application/json")
            c.outputStream.use { it.write(body.toString().toByteArray()) }
            return read(c)
        } finally {
            c.disconnect()
        }
    }

    /** Версия сервера («MatriX.136 (MonoServer 2.0.6)») или null — не отвечает */
    fun echo(base: String): String? = try {
        val c = URL("$base/echo").openConnection() as HttpURLConnection
        c.connectTimeout = 3000
        c.readTimeout = 3000
        try {
            if (c.responseCode != 200) null
            // Чужая страница на этом порту — не сервер: /echo отдаёт одну короткую строку
            else c.inputStream.bufferedReader().readText().trim().takeIf { it.length in 1..120 && !it.contains('<') }
        } finally {
            c.disconnect()
        }
    } catch (_: Exception) {
        null
    }

    // ==================== ССЫЛКА ДЛЯ ПЛЕЕРА ====================

    /**
     * Прямая ссылка на файл. Плеер пароля не знает, поэтому на сервере со входом ссылка
     * несёт ключ пользователя MonoServer (token), а у TorrServer, где ключей нет, —
     * логин и пароль в самом адресе.
     */
    fun streamUrl(ctx: Context, t: Target, hash: String, fileId: Long, fileName: String): String {
        val path = "/stream/${Uri.encode(fileName)}?link=$hash&index=$fileId&play"
        val needAuth = if (t.external) t.login.isNotEmpty() else try {
            // Без ключа приложения — так же, как придёт плеер
            JSONObject(get(ctx, t, "/api/info", auth = false)).optBoolean("auth_required")
        } catch (_: Exception) {
            false
        }
        if (!needAuth) return t.base + path
        val token = try { JSONObject(get(ctx, t, "/api/me")).optString("token") } catch (_: Exception) { "" }
        if (token.isNotEmpty()) return "${t.base}$path&token=${Uri.encode(token)}"
        if (!t.external) return t.base + path
        return t.base.replaceFirst("://", "://${Uri.encode(t.login)}:${Uri.encode(t.password)}@") + path
    }
}
