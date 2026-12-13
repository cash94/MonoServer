package online.torrstream.monoserver

import android.app.Activity
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.net.Uri
import androidx.appcompat.app.AlertDialog

/**
 * Видеоплееры устройства: какому отдать поток после предзагрузки. Выбор — на главном
 * экране и в окне предзагрузки; не выбран (или удалён) — спрашиваем при запуске.
 */
object Players {
    class Player(val component: ComponentName, val label: String)

    private fun prefs(ctx: Context) = ctx.getSharedPreferences("player", Context.MODE_PRIVATE)

    /** Сохранять торренты, открытые по magnet-ссылке, в списке сервера */
    fun saveTorrents(ctx: Context) = prefs(ctx).getBoolean("save", false)
    fun setSaveTorrents(ctx: Context, on: Boolean) = prefs(ctx).edit().putBoolean("save", on).apply()

    private fun intent(url: String) = Intent(Intent.ACTION_VIEW).setDataAndType(Uri.parse(url), "video/*")

    /** Все, кто открывает видео по http; у приложения с несколькими окнами — первое */
    fun installed(ctx: Context): List<Player> {
        val pm = ctx.packageManager
        return pm.queryIntentActivities(intent("http://127.0.0.1/video.mkv"), 0)
            .map { it.activityInfo }
            .filter { it.packageName != ctx.packageName && it.exported }
            .distinctBy { it.packageName }
            .map { Player(ComponentName(it.packageName, it.name), it.applicationInfo.loadLabel(pm).toString()) }
            .sortedBy { it.label.lowercase() }
    }

    /** Выбранный плеер; null — спрашивать каждый раз (или его удалили) */
    fun chosen(ctx: Context): Player? {
        val pkg = prefs(ctx).getString("package", null) ?: return null
        // По пакету, а не по окну: после обновления плеера окно может называться иначе
        return installed(ctx).firstOrNull { it.component.packageName == pkg }
    }

    private fun choose(ctx: Context, p: Player?) = prefs(ctx).edit().putString("package", p?.component?.packageName).apply()

    fun label(ctx: Context) = chosen(ctx)?.label ?: "спрашивать"

    /** Окно выбора: плеер по умолчанию или «Спрашивать каждый раз» */
    fun showChoice(activity: Activity, onDone: () -> Unit) {
        val list = installed(activity)
        if (list.isEmpty()) { showNoPlayers(activity); return }
        val names = arrayOf("Спрашивать каждый раз") + list.map { it.label }
        val now = chosen(activity)?.component?.packageName
        AlertDialog.Builder(activity, R.style.DialogTheme)
            .setTitle("Плеер для видео")
            .setSingleChoiceItems(names, 1 + list.indexOfFirst { it.component.packageName == now }) { d, i ->
                choose(activity, if (i == 0) null else list[i - 1])
                d.dismiss()
                onDone()
            }
            .setNegativeButton("Отмена", null)
            .show()
    }

    /**
     * Отдать поток плееру: выбранному, а если выбора нет — спросить.
     * onResult: true — плеер открыт, false — закрыли окно выбора или открыть нечем.
     */
    fun play(activity: Activity, url: String, title: String, onResult: (Boolean) -> Unit) {
        val chosen = chosen(activity)
        if (chosen != null) { onResult(start(activity, chosen, url, title)); return }
        val list = installed(activity)
        if (list.isEmpty()) { showNoPlayers(activity); onResult(false); return }
        if (list.size == 1) { onResult(start(activity, list[0], url, title)); return }
        var picked = false
        AlertDialog.Builder(activity, R.style.DialogTheme)
            .setTitle("Чем открыть?")
            .setItems(list.map { it.label }.toTypedArray()) { _, i ->
                picked = true
                onResult(start(activity, list[i], url, title))
            }
            .setOnDismissListener { if (!picked) onResult(false) }
            .show()
    }

    private fun start(activity: Activity, p: Player, url: String, title: String): Boolean = try {
        // Название читают VLC, MX Player, Just Player, mpv (title) и Vimu (forcename)
        activity.startActivity(intent(url).setComponent(p.component)
            .putExtra("title", title).putExtra("forcename", title))
        true
    } catch (e: Exception) {
        ServerService.log("Плеер ${p.label}: ${e.message}")
        AlertDialog.Builder(activity, R.style.DialogTheme)
            .setTitle("${p.label} не открылся").setMessage(e.message).setPositiveButton("OK", null).show()
        false
    }

    private fun showNoPlayers(activity: Activity) {
        AlertDialog.Builder(activity, R.style.DialogTheme)
            .setTitle("Нет видеоплеера")
            .setMessage("Установите плеер, который открывает видео по ссылке: VLC, MX Player, Just Player, mpv.")
            .setPositiveButton("OK", null)
            .show()
    }
}
