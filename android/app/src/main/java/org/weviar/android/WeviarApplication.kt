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
        val notices = StorageNotices(applicationContext)
        runCatching { notices.register() }
        runCatching { AssistantNotifier.register(applicationContext) }
        StorageStore.onEvent = notices::enqueue
    }
}

/** Do not touch the system accessibility grant or the user's local stop switch. */
class PackageUpdatedReceiver : android.content.BroadcastReceiver() {
    override fun onReceive(context: Context, intent: android.content.Intent) {
        if (intent.action == android.content.Intent.ACTION_MY_PACKAGE_REPLACED) {
            AndroidUpdater.apk(context).delete()
            runCatching { CoreService.restoreContinuous(context) }
            // If the OEM blocks background start, the next visible bind retries.
        }
    }
}
