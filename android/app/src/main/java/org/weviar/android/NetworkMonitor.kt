package org.weviar.android

import android.content.Context
import android.net.ConnectivityManager
import android.net.LinkProperties
import android.net.Network
import android.net.NetworkCapabilities
import android.os.Handler
import android.os.Build
import org.json.JSONArray
import org.json.JSONObject

/** Default-network observations are hints for Iroh re-detection, not member authorization. */
internal class NetworkMonitor(context: Context, private val handler: Handler, private val changed: () -> Unit) {
    private val manager = context.getSystemService(ConnectivityManager::class.java)
    private var current: Network? = null
    private var capabilities: NetworkCapabilities? = null
    private var links: LinkProperties? = null
    private var blocked: Boolean? = null
    private var registered = false
    private var revision = 0L
    private var fingerprint: String? = null
    private val notifyChange = Runnable { if (registered) changed() }

    private fun record() {
        // Signal-strength/bandwidth fluctuations need not trigger route re-detection.
        val next = listOf(current?.networkHandle, transports(),
            capabilities?.hasCapability(NetworkCapabilities.NET_CAPABILITY_VALIDATED),
            capabilities?.hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_METERED), blocked,
            links?.interfaceName, links?.linkAddresses, links?.dnsServers, links?.routes).toString()
        if (next == fingerprint) return
        fingerprint = next
        revision++
        handler.removeCallbacks(notifyChange)
        handler.postDelayed(notifyChange, 300)
    }

    private val callback = object : ConnectivityManager.NetworkCallback() {
        override fun onAvailable(network: Network) {
            current = network; capabilities = null; links = null; blocked = null
            // API 30+ delivers the matching capability/link callbacks next. Do not
            // synchronously query ConnectivityManager here: those values can be stale.
            record()
        }
        override fun onCapabilitiesChanged(network: Network, value: NetworkCapabilities) {
            if (network == current) { capabilities = NetworkCapabilities(value); record() }
        }
        override fun onLinkPropertiesChanged(network: Network, value: LinkProperties) {
            if (network == current) { links = value; record() }
        }
        override fun onBlockedStatusChanged(network: Network, value: Boolean) {
            if (network == current) { blocked = value; record() }
        }
        override fun onLost(network: Network) {
            if (network == current) { current = null; capabilities = null; links = null; blocked = null; record() }
        }
    }

    fun start() {
        if (registered) return
        registered = true
        try {
            manager.registerDefaultNetworkCallback(callback, handler)
        } catch (error: Exception) { registered = false; throw error }
        // One initial sample outside a callback; later values come from callbacks.
        runCatching {
            current = manager.activeNetwork
            current?.let { capabilities = manager.getNetworkCapabilities(it); links = manager.getLinkProperties(it) }
        }
        record()
    }

    fun close() {
        handler.removeCallbacks(notifyChange)
        if (registered) { registered = false; manager.unregisterNetworkCallback(callback) }
    }

    private fun transports(): List<String> = (listOf(
        NetworkCapabilities.TRANSPORT_WIFI to "wifi", NetworkCapabilities.TRANSPORT_CELLULAR to "cellular",
        NetworkCapabilities.TRANSPORT_ETHERNET to "ethernet", NetworkCapabilities.TRANSPORT_VPN to "vpn",
        NetworkCapabilities.TRANSPORT_BLUETOOTH to "bluetooth",
    ) + if (Build.VERSION.SDK_INT >= 31) listOf(NetworkCapabilities.TRANSPORT_USB to "usb") else emptyList())
        .filter { capabilities?.hasTransport(it.first) == true }.map { it.second }

    // Called on the same main Handler as all network callbacks; workers receive a copy.
    fun snapshot(): JSONObject = JSONObject().put("supported", registered)
        .put("available", current != null).put("capabilities_known", capabilities != null)
        .put("validated", capabilities?.hasCapability(NetworkCapabilities.NET_CAPABILITY_VALIDATED) ?: JSONObject.NULL)
        .put("internet_capability", capabilities?.hasCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET) ?: JSONObject.NULL)
        .put("metered", capabilities?.let { !it.hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_METERED) } ?: JSONObject.NULL)
        .put("blocked", blocked ?: JSONObject.NULL).put("transports", JSONArray(transports()))
        .put("revision", revision).put("sampled_at_ms", System.currentTimeMillis())
}
