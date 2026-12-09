package online.torrstream.monoserver

import android.content.Context
import android.util.Base64
import java.io.File
import java.net.Inet4Address
import java.net.NetworkInterface
import java.security.KeyStore
import java.security.cert.X509Certificate

/**
 * Пути, адреса и подготовка запуска службы.
 *
 * Служба — MonoServer 2.0 (Rust, rust/ этого репозитория), собранная под bionic
 * (rust/tools/build.py --android): программа лежит в APK как libmonoserver.so (jniLibs) —
 * система распаковывает её в nativeLibraryDir, откуда разрешён запуск.
 */
object Env {
    /** 8099, а не 8090: рядом может работать обычный TorrServer — он на 8090 */
    const val DEFAULT_PORT = 8099

    private fun prefs(ctx: Context) = ctx.getSharedPreferences("server", Context.MODE_PRIVATE)
    fun port(ctx: Context) = prefs(ctx).getInt("port", DEFAULT_PORT)
    fun setPort(ctx: Context, port: Int) = prefs(ctx).edit().putInt("port", port).apply()

    fun nativeDir(ctx: Context) = File(ctx.applicationInfo.nativeLibraryDir)
    fun server(ctx: Context) = File(nativeDir(ctx), "libmonoserver.so")
    /** Данные службы: база торрентов, settings.json, кэш DHT и метаданных */
    fun dataDir(ctx: Context) = File(ctx.filesDir, "data").apply { mkdirs() }
    fun settingsFile(ctx: Context) = File(dataDir(ctx), "settings.json")
    fun certFile(ctx: Context) = File(ctx.filesDir, "cacerts.pem")
    fun serverLog(ctx: Context) = File(ctx.filesDir, "server.log")

    /** Версия службы — версия APK (у них общая, build.gradle) */
    fun versions(ctx: Context): Pair<String?, String?> = try {
        ctx.packageManager.getPackageInfo(ctx.packageName, 0).versionName to null
    } catch (_: Exception) {
        null to null
    }

    /** IPv4-адреса устройства в локальной сети — по ним клиенты найдут службу */
    fun lanAddresses(): List<String> = try {
        NetworkInterface.getNetworkInterfaces()?.toList().orEmpty()
            .filter { it.isUp && !it.isLoopback }
            // Мобильный интернет (rmnet, ccmni…) из домашней сети недоступен — Wi-Fi, Ethernet и точка доступа впереди
            .sortedBy { if (it.name.startsWith("wlan") || it.name.startsWith("eth") || it.name.startsWith("ap") || it.name.startsWith("swlan")) 0 else 1 }
            .flatMap { ni -> ni.inetAddresses.toList().filterIsInstance<Inet4Address>().map { it.hostAddress ?: "" } }
            .filter { it.isNotEmpty() }
            .distinct()
    } catch (_: Exception) {
        emptyList()
    }

    /**
     * Корневые сертификаты для HTTPS службы: все доверенные из хранилища Android —
     * системные и добавленные пользователем — одним PEM-файлом (SSL_CERT_FILE, его читает
     * rust/src/net.rs http_client).
     */
    fun writeCerts(ctx: Context): File {
        val out = certFile(ctx)
        val sb = StringBuilder()
        try {
            val ks = KeyStore.getInstance("AndroidCAStore")
            ks.load(null, null)
            for (alias in ks.aliases()) {
                val cert = ks.getCertificate(alias) as? X509Certificate ?: continue
                sb.append("-----BEGIN CERTIFICATE-----\n")
                sb.append(Base64.encodeToString(cert.encoded, Base64.DEFAULT))
                sb.append("-----END CERTIFICATE-----\n")
            }
        } catch (_: Exception) {
            // Нет хранилища — хотя бы системные файлы как есть (в них PEM)
            File("/system/etc/security/cacerts").listFiles().orEmpty().forEach {
                try { sb.append(it.readText()).append('\n') } catch (_: Exception) { }
            }
        }
        out.writeText(sb.toString())
        return out
    }

    /** Строка цифр — порт, иначе null */
    fun parsePort(s: String): Int? = s.trim().toIntOrNull()?.takeIf { it in 1024..65535 }
}
