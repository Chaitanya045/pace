package com.pace.voice.network

import android.content.Context
import android.net.ConnectivityManager
import android.net.LinkProperties
import android.net.Network
import android.util.Log

/**
 * Observes Android's active default network and fires callbacks on network handoffs
 * (for example Wi-Fi <-> cellular transitions or active interface/IP address changes)
 * and total loss of the active default network.
 *
 * The initial registration callback burst (`onAvailable` and the first `onLinkPropertiesChanged`
 * on that initial network) is suppressed so starting the monitor during session launch does not
 * trigger a spurious reconnect or socket migration.
 */
class PaceNetworkMonitor(
    context: Context,
    private val onNetworkChanged: () -> Unit,
    private val onNetworkLost: () -> Unit = {},
) {

    private val connectivityManager: ConnectivityManager? =
        context.applicationContext.getSystemService(Context.CONNECTIVITY_SERVICE) as? ConnectivityManager

    private val lock = Any()
    private var registered = false
    private var seenInitialNetwork = false
    private var activeNetworkHandle: Long? = null
    private var lastLinkSignature: String? = null

    private val networkCallback = object : ConnectivityManager.NetworkCallback() {
        override fun onAvailable(network: Network) {
            val handle = network.networkHandle
            val shouldNotify = synchronized(lock) {
                if (!registered) {
                    false
                } else if (!seenInitialNetwork) {
                    seenInitialNetwork = true
                    activeNetworkHandle = handle
                    lastLinkSignature = null
                    false
                } else if (activeNetworkHandle != handle) {
                    activeNetworkHandle = handle
                    lastLinkSignature = null
                    true
                } else {
                    false
                }
            }
            if (shouldNotify) {
                onNetworkChanged()
            }
        }

        override fun onLinkPropertiesChanged(network: Network, linkProperties: LinkProperties) {
            val handle = network.networkHandle
            val signature = buildLinkSignature(linkProperties)
            val shouldNotify = synchronized(lock) {
                if (!registered || activeNetworkHandle != handle) {
                    false
                } else if (lastLinkSignature == null) {
                    lastLinkSignature = signature
                    false
                } else if (lastLinkSignature != signature) {
                    lastLinkSignature = signature
                    true
                } else {
                    false
                }
            }
            if (shouldNotify) {
                onNetworkChanged()
            }
        }

        override fun onLost(network: Network) {
            val handle = network.networkHandle
            val shouldNotify = synchronized(lock) {
                if (!registered || activeNetworkHandle != handle) {
                    false
                } else {
                    activeNetworkHandle = null
                    lastLinkSignature = null
                    true
                }
            }
            if (shouldNotify) {
                onNetworkLost()
            }
        }
    }

    /**
     * Registers the default network callback. Idempotent if already started.
     */
    fun start() {
        val cm = connectivityManager ?: return
        synchronized(lock) {
            if (registered) return
            seenInitialNetwork = true
            activeNetworkHandle = runCatching { cm.activeNetwork?.networkHandle }.getOrNull()
            lastLinkSignature = null
            registered = true
            runCatching {
                cm.registerDefaultNetworkCallback(networkCallback)
            }.onFailure { err ->
                registered = false
                Log.w(TAG, "registerDefaultNetworkCallback failed: ${err.message}")
            }
        }
    }

    /**
     * Unregisters the default network callback and resets internal tracking state so a subsequent
     * [start] begins with a clean baseline. Idempotent if not currently started.
     */
    fun stop() {
        val cm = connectivityManager
        synchronized(lock) {
            if (!registered) return
            registered = false
            seenInitialNetwork = false
            activeNetworkHandle = null
            lastLinkSignature = null
            if (cm != null) {
                runCatching {
                    cm.unregisterNetworkCallback(networkCallback)
                }.onFailure { err ->
                    Log.w(TAG, "unregisterNetworkCallback failed: ${err.message}")
                }
            }
        }
    }

    companion object {
        private const val TAG = "PaceNetworkMonitor"

        internal fun buildLinkSignature(linkProperties: LinkProperties): String {
            val iface = linkProperties.interfaceName.orEmpty()
            val addresses = linkProperties.linkAddresses
                .mapNotNull { it.address?.hostAddress }
                .sorted()
                .joinToString(separator = ",")
            return "$iface:[$addresses]"
        }
    }
}
