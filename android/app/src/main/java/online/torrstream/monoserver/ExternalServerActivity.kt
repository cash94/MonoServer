package online.torrstream.monoserver

import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.text.InputType
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.view.inputmethod.EditorInfo
import android.widget.Button
import android.widget.EditText
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import android.widget.Toast
import androidx.appcompat.app.AlertDialog
import androidx.appcompat.app.AppCompatActivity

/**
 * Внешний сервер: MonoServer (или TorrServer) на другом устройстве — приставке, NAS,
 * компьютере. Перед сохранением адрес проверяется запросом /echo и, если задан логин, /torrents.
 */
class ExternalServerActivity : AppCompatActivity() {

    private val handler = Handler(Looper.getMainLooper())
    private lateinit var address: EditText
    private lateinit var login: EditText
    private lateinit var password: EditText
    private lateinit var status: TextView
    private lateinit var saveBtn: Button
    private var busy = false

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setContentView(buildLayout())
    }

    private fun dp(v: Int) = Ui.dp(this, v)

    private fun buildLayout(): View {
        val tv = Ui.isTv(this)
        Ui.compact = Ui.wide(this)
        val side = dp(if (tv) 48 else 16)
        val root = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(side, dp(if (tv) 24 else 16), side, dp(if (tv) 24 else 16))
        }
        val bar = LinearLayout(this).apply { orientation = LinearLayout.HORIZONTAL; gravity = Gravity.CENTER_VERTICAL }
        bar.addView(Ui.button(this, "←") { finish() }.apply { minWidth = dp(56) })
        bar.addView(Ui.text(this, 22f, bold = true).apply { text = "Внешний сервер"; setPadding(dp(16), 0, 0, 0) })
        root.addView(bar)

        val card = Ui.card(this, null)
        card.addView(Ui.text(this, 13f, Ui.MUTED).apply {
            text = "MonoServer или TorrServer на другом устройстве. Magnet-ссылки будут открываться через него, " +
                "а сервер на этом устройстве остановится и сам запускаться не будет."
            setLineSpacing(0f, 1.15f)
        })
        address = field(card, "Адрес", "192.168.1.10 или https://example.com:8090",
            InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_URI, Server.address(this))
        card.addView(Ui.text(this, 12f, Ui.MUTED).apply {
            text = "Можно с http:// или https:// и без. Порт не указан — проверю 8099 и 8090."
            setPadding(dp(2), dp(4), 0, 0)
        })
        login = field(card, "Логин", "Если на сервере включён вход", InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS, Server.login(this))
        password = field(card, "Пароль", "", InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_PASSWORD, Server.password(this))
        password.imeOptions = EditorInfo.IME_ACTION_DONE
        status = Ui.text(this, 14f, Ui.MUTED).apply { setPadding(dp(2), dp(12), 0, 0); setLineSpacing(0f, 1.15f) }
        card.addView(status)
        saveBtn = Ui.button(this, "Проверить и использовать", Ui.Kind.PRIMARY) { check() }
        card.addView(saveBtn, Ui.matchWidth(dp(14)))
        if (Server.external(this)) {
            card.addView(Ui.button(this, "Вернуться к серверу на этом устройстве") { useLocal() }, Ui.matchWidth(dp(10)))
            status.text = "Сейчас используется ${Server.address(this)}"
        }
        root.addView(card, Ui.matchWidth(dp(14)))
        if (tv) handler.post { address.requestFocus() }
        return ScrollView(this).apply {
            setBackgroundColor(Ui.BG)
            isFillViewport = true
            isFocusable = false
            isVerticalScrollBarEnabled = !tv
            addView(root)
        }
    }

    private fun field(card: LinearLayout, label: String, hintText: String, type: Int, value: String): EditText {
        card.addView(Ui.text(this, 13f, Ui.MUTED).apply { text = label; setPadding(dp(2), dp(14), 0, dp(4)) })
        return EditText(this).apply {
            // setSingleLine раньше inputType: он снимает с поля точки вместо пароля
            setSingleLine()
            inputType = type
            hint = hintText
            setText(value)
            setTextColor(Ui.TEXT)
            setHintTextColor(Ui.IDLE)
            textSize = 17f
            // Пульт: рамка фокуса, как у кнопок
            background = Ui.focusable(this@ExternalServerActivity, 0xFF1F1F26.toInt(), 0xFF2A2A33.toInt())
            setPadding(dp(14), dp(12), dp(14), dp(12))
            card.addView(this, Ui.matchWidth())
        }
    }

    private fun say(text: String, color: Int) {
        status.text = text
        status.setTextColor(color)
    }

    private fun check() {
        if (busy) return
        val bases = Server.candidates(address.text.toString())
        if (bases.isEmpty()) { say("Укажите адрес, например 192.168.1.10:8099", Ui.ERR); return }
        val (user, pass) = login.text.toString().trim() to password.text.toString()
        busy = true
        saveBtn.isEnabled = false
        say("Проверяю…", Ui.MUTED)
        val ctx = applicationContext
        Thread({
            var base = bases[0]
            var version: String? = null
            for (b in bases) {
                version = Server.echo(b)
                if (version != null) { base = b; break }
            }
            val problem = if (version == null) null else try {
                Server.torrents(ctx, Server.Target(base, true, user, pass), org.json.JSONObject().put("action", "list"))
                null
            } catch (e: Server.HttpException) {
                when {
                    e.code != 401 -> e.message
                    user.isEmpty() -> "На сервере включён вход — укажите логин и пароль"
                    else -> "Логин или пароль не подходят"
                }
            } catch (e: Exception) {
                e.message ?: e.javaClass.simpleName
            }
            handler.post {
                busy = false
                saveBtn.isEnabled = true
                if (isFinishing) return@post
                when {
                    version == null -> {
                        say("Не отвечает: ${bases.joinToString(", ") { it.substringAfter("://") }}", Ui.ERR)
                        askAnyway(base, user, pass)
                    }
                    problem != null -> say(problem, Ui.ERR)
                    else -> {
                        Toast.makeText(this, "Подключено: $version", Toast.LENGTH_LONG).show()
                        use(base, user, pass)
                    }
                }
            }
        }, "external-check").start()
    }

    /** Сервер может быть просто выключен сейчас — сохранить адрес всё равно можно */
    private fun askAnyway(base: String, user: String, pass: String) {
        AlertDialog.Builder(this, R.style.DialogTheme)
            .setTitle("Сервер не отвечает")
            .setMessage("Сохранить $base всё равно? Magnet-ссылки заработают, когда сервер включится.")
            .setPositiveButton("Сохранить") { _, _ -> use(base, user, pass) }
            .setNegativeButton("Отмена", null)
            .show()
    }

    private fun use(base: String, user: String, pass: String) {
        Server.setExternal(this, base, user, pass)
        if (ServerService.running) ServerService.stop(this)
        finish()
    }

    private fun useLocal() {
        Server.setLocal(this)
        if (!ServerService.running) ServerService.start(this)
        finish()
    }
}
