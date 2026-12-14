package org.weviar.android

import android.app.Activity
import android.content.Intent
import android.content.pm.ActivityInfo
import android.content.res.Configuration
import android.os.Bundle
import android.text.Editable
import android.text.InputType
import android.text.TextWatcher
import android.util.AtomicFile
import android.view.View
import android.view.ViewGroup
import android.view.WindowManager
import android.webkit.WebView
import android.widget.*
import org.json.JSONObject
import java.io.File

/** Synthetic, debug-only controls for real accessibility and screenshot acceptance. */
class ComputerUseFixtureActivity : Activity() {
    private var clicks = 0
    private var longClicks = 0
    private var inputText = ""
    private var secure = false
    private var webMode = false
    private var web: WebView? = null
    private lateinit var counter: TextView

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        savedInstanceState?.let {
            clicks = it.getInt("clicks"); longClicks = it.getInt("long_clicks")
            inputText = it.getString("input", ""); secure = it.getBoolean("secure")
            webMode = it.getBoolean("web_mode")
        }
        render()
    }

    private fun dp(value: Int) = (value * resources.displayMetrics.density).toInt()
    private fun label(value: String) = TextView(this).apply { text = value; textSize = 16f; setPadding(0, dp(6), 0, dp(6)) }
    private fun button(idValue: Int, value: String, action: () -> Unit) = Button(this).apply {
        id = idValue; text = value; setOnClickListener { action() }
    }
    private fun row(vararg views: View) = LinearLayout(this).apply {
        orientation = LinearLayout.HORIZONTAL
        views.forEach { addView(it, LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f)) }
    }

    private fun render() {
        releaseWeb()
        if (secure) window.addFlags(WindowManager.LayoutParams.FLAG_SECURE)
        else window.clearFlags(WindowManager.LayoutParams.FLAG_SECURE)
        val body = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL; setPadding(dp(16), dp(12), dp(16), dp(16))
            importantForAutofill = View.IMPORTANT_FOR_AUTOFILL_NO_EXCLUDE_DESCENDANTS
        }
        body.addView(label("织域 A4 合成测试页"))
        body.addView(button(R.id.cu_fixture_home, "返回织域主页面") {
            startActivity(Intent(this, MainActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_CLEAR_TOP or Intent.FLAG_ACTIVITY_SINGLE_TOP))
            finish()
        })
        if (webMode) {
            body.addView(button(R.id.cu_fixture_web_mode, "返回原生控件") { webMode = false; render() })
            web = WebView(this).apply {
                id = R.id.cu_fixture_webview
                settings.javaScriptEnabled = false; settings.blockNetworkLoads = true
                settings.allowFileAccess = false; settings.allowContentAccess = false
                loadDataWithBaseURL(null, "<!doctype html><html lang='zh'><meta name='viewport' content='width=device-width,initial-scale=1'><title>A4 local fixture</title><h1>合成本地页面</h1><label>Web 输入 <input aria-label='Web 合成输入' value='fixture'></label><p><label><input type='checkbox'>合成复选框</label></p><a href='#last'>跳到末尾</a><div style='height:500px'></div><p id='last'>页面末尾</p></html>", "text/html", "UTF-8", null)
            }
            body.addView(web, LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, dp(440)))
        } else {
            counter = label("").apply { id = R.id.cu_fixture_counter }
            body.addView(counter); updateCounter()
            val longButton = button(R.id.cu_fixture_long_click, "长按计数") {}
            longButton.setOnLongClickListener { longClicks++; updateCounter(); persist(); true }
            body.addView(row(button(R.id.cu_fixture_click, "点击计数") { clicks++; updateCounter(); persist() }, longButton))
            val echo = label("输入回显：$inputText").apply { id = R.id.cu_fixture_echo }
            body.addView(EditText(this).apply {
                id = R.id.cu_fixture_input; hint = "合成输入"; setSingleLine(); setText(inputText)
                addTextChangedListener(object : TextWatcher {
                    override fun beforeTextChanged(s: CharSequence?, start: Int, count: Int, after: Int) {}
                    override fun onTextChanged(s: CharSequence?, start: Int, before: Int, count: Int) {
                        inputText = s?.toString() ?: ""; echo.text = "输入回显：$inputText"; persist()
                    }
                    override fun afterTextChanged(s: Editable?) {}
                })
            })
            body.addView(echo)
            body.addView(EditText(this).apply {
                id = R.id.cu_fixture_password; hint = "合成密码（脱敏检查）"; setSingleLine()
                inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_PASSWORD
                isSaveEnabled = false; setText("synthetic-secret")
            })
            body.addView(row(
                button(R.id.cu_fixture_secure, if (secure) "关闭安全窗口" else "开启安全窗口") { secure = !secure; render() },
                button(R.id.cu_fixture_rotate, "切换横竖屏") {
                    requestedOrientation = if (resources.configuration.orientation == Configuration.ORIENTATION_PORTRAIT)
                        ActivityInfo.SCREEN_ORIENTATION_LANDSCAPE else ActivityInfo.SCREEN_ORIENTATION_PORTRAIT
                }))
            body.addView(row(
                button(R.id.cu_fixture_rotation_reset, "跟随系统方向") { requestedOrientation = ActivityInfo.SCREEN_ORIENTATION_UNSPECIFIED },
                button(R.id.cu_fixture_web_mode, "本地 WebView") { webMode = true; render() }))
            body.addView(ScrollView(this).apply {
                id = R.id.cu_fixture_list
                addView(LinearLayout(this@ComputerUseFixtureActivity).apply {
                    orientation = LinearLayout.VERTICAL
                    for (index in 1..20) addView(label("合成列表条目 $index").apply { minimumHeight = dp(42) })
                })
            }, LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, dp(168)))
        }
        setContentView(ScrollView(this).apply { addView(body) })
        window.decorView.post { persist() }
    }

    private fun updateCounter() { counter.text = "点击次数：$clicks；长按次数：$longClicks" }
    private fun persist() {
        val config = resources.configuration
        val state = JSONObject().put("clicks", clicks).put("long_clicks", longClicks).put("input", inputText)
            .put("secure", secure).put("web_mode", webMode).put("rotation", display?.rotation ?: 0)
            .put("orientation", config.orientation).put("width_dp", config.screenWidthDp).put("height_dp", config.screenHeightDp)
            .put("density_dpi", config.densityDpi).put("multi_window", isInMultiWindowMode)
            .put("window_width", window.decorView.width).put("window_height", window.decorView.height)
        val file = AtomicFile(File(filesDir, "a4-fixture-state.json"))
        val stream = file.startWrite()
        try { stream.write(state.toString().toByteArray(Charsets.UTF_8)); file.finishWrite(stream) }
        catch (error: Exception) { file.failWrite(stream); throw error }
    }

    override fun onResume() { super.onResume(); window.decorView.post { persist() } }
    override fun onMultiWindowModeChanged(inMultiWindowMode: Boolean, newConfig: Configuration) {
        super.onMultiWindowModeChanged(inMultiWindowMode, newConfig); window.decorView.post { persist() }
    }
    override fun onSaveInstanceState(outState: Bundle) {
        outState.putInt("clicks", clicks); outState.putInt("long_clicks", longClicks); outState.putString("input", inputText)
        outState.putBoolean("secure", secure); outState.putBoolean("web_mode", webMode); super.onSaveInstanceState(outState)
    }
    private fun releaseWeb() { web?.let { (it.parent as? ViewGroup)?.removeView(it); it.destroy() }; web = null }
    override fun onDestroy() { releaseWeb(); window.clearFlags(WindowManager.LayoutParams.FLAG_SECURE); super.onDestroy() }
}
