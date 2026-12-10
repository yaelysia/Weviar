package org.weviar.android

import android.app.Activity
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.ServiceConnection
import android.os.Bundle
import android.os.IBinder
import android.widget.Button
import android.widget.CheckBox
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import org.json.JSONObject

class MainActivity : Activity() {
    private var service: CoreService? = null
    private var bound = false
    private lateinit var output: TextView
    private lateinit var directOnly: CheckBox
    private val connection = object : ServiceConnection {
        override fun onServiceConnected(name: ComponentName, binder: IBinder) {
            service = (binder as CoreService.LocalBinder).service
            output.text = "A1 核心已加载，点击启动以查看节点身份。"
        }
        override fun onServiceDisconnected(name: ComponentName) { service = null }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val layout = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(24, 32, 24, 24)
        }
        layout.addView(TextView(this).apply { text = "织域 Android · A1 协议验证"; textSize = 22f })
        directOnly = CheckBox(this).apply { text = "仅使用直连（实验）"; isChecked = true }
        layout.addView(directOnly)
        for ((label, op) in listOf("启动节点" to "start", "查询状态" to "status", "停止节点" to "stop")) {
            layout.addView(Button(this).apply {
                text = label
                setOnClickListener {
                    val request = JSONObject().put("op", op)
                    if (op == "start") request.put("options", JSONObject().put("direct_only", directOnly.isChecked))
                    val current = service
                    if (current == null) output.text = "服务尚未连接。"
                    else current.submit(request) { response ->
                        runOnUiThread { if (!isFinishing) output.text = response.toString(2) }
                    }
                }
            })
        }
        output = TextView(this).apply { text = "正在连接本机核心…"; setTextIsSelectable(true) }
        layout.addView(output)
        setContentView(ScrollView(this).apply { addView(layout) })
    }

    override fun onStart() {
        super.onStart()
        bound = bindService(Intent(this, CoreService::class.java), connection, Context.BIND_AUTO_CREATE)
    }

    override fun onStop() {
        if (bound) unbindService(connection)
        bound = false
        service = null
        super.onStop()
    }
}
