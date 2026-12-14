package org.weviar.android

import android.app.Application
import android.content.Context

internal object NativeBootstrap {
    init { System.loadLibrary("weviar_core") }
    @JvmStatic external fun initialize(context: Context)
}

class WeviarApplication : Application() {
    override fun onCreate() {
        super.onCreate()
        NativeBootstrap.initialize(applicationContext)
    }
}
