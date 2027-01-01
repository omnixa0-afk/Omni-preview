package org.omni.android.core

import android.content.Context
import android.net.*
import java.net.Inet6Address
import java.net.InetAddress
import java.net.NetworkInterface
import java.net.SocketException
import org.json.JSONArray
import org.json.JSONObject

/** Our addresses and routers on local networks, and tunnel addresses. Never request or bind a network. */
internal class MeshAdapters(context: Context) {
    private val manager = context.getSystemService(ConnectivityManager::class.java)
    private var observer: Observer? = null

    private inner class Observer : ConnectivityManager.NetworkCallback() {
        val caps = mutableMapOf<Network, NetworkCapabilities>()
        val links = mutableMapOf<Network, LinkProperties>()
        private var last = ""

        override fun onCapabilitiesChanged(network: Network, capabilities: NetworkCapabilities) =
            update { caps[network] = capabilities }

        override fun onLinkPropertiesChanged(network: Network, properties: LinkProperties) =
            update { links[network] = properties }

        override fun onLost(network: Network) = update {
            caps.remove(network)
            links.remove(network)
        }

        private fun update(change: () -> Unit) = synchronized(this@MeshAdapters) {
            if (observer !== this) return@synchronized
            change()
            publish()
        }

        fun publish() {
            val rows = JSONArray()
            for ((network, link) in links) {
                val transport = caps[network] ?: continue
                val name = link.interfaceName ?: continue
                // VPN capabilities can include the underlying Wi-Fi transport.
                val vpn = transport.hasTransport(NetworkCapabilities.TRANSPORT_VPN)
                if (!vpn && !transport.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) &&
                    !transport.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET)) continue
                val addresses = link.linkAddresses.map { it.address }
                    .filter { !it.isLoopbackAddress && !it.isAnyLocalAddress && !it.isLinkLocalAddress }
                    .map(::text).distinct()
                if (addresses.isEmpty()) continue
                val gateways = if (vpn) emptyList() else link.routes.filter { it.isDefaultRoute }
                    .mapNotNull { it.gateway }.filter { !it.isAnyLocalAddress }
                    .map { endpoint(it, name) }.distinct()
                rows.put(JSONObject().put("name", name).put("hardware", !vpn)
                    .put("gateways", JSONArray(gateways)).put("addresses", JSONArray(addresses)))
            }
            val snapshot = rows.toString()
            if (snapshot != last && NativeBridge.adapters(snapshot.encodeToByteArray())) {
                last = snapshot
                Trace.line("android/adapters", snapshot)
            }
        }
    }

    private fun text(address: InetAddress) = address.hostAddress.orEmpty().substringBefore('%')

    /** As the core reads it: port 0, and the interface for a link-local IPv6. */
    private fun endpoint(address: InetAddress, interfaceName: String): String {
        if (address !is Inet6Address) return "${text(address)}:0"
        if (!address.isLinkLocalAddress) return "[${text(address)}]:0"
        val index = try {
            NetworkInterface.getByName(interfaceName)?.index ?: 0
        } catch (_: SocketException) {
            0
        }
        return "[${text(address)}%$index]:0"
    }

    @Synchronized
    @Suppress("DEPRECATION")
    fun start() {
        if (observer != null) return
        val current = Observer()
        val request = NetworkRequest.Builder()
            .addTransportType(NetworkCapabilities.TRANSPORT_WIFI)
            .addTransportType(NetworkCapabilities.TRANSPORT_ETHERNET)
            .addTransportType(NetworkCapabilities.TRANSPORT_VPN)
            .removeCapability(NetworkCapabilities.NET_CAPABILITY_NOT_VPN)
            .build()
        try {
            manager.registerNetworkCallback(request, current)
            observer = current
            // Seed once on the IO thread before Rust creates the first invitation.
            // Registration comes first so callbacks repair races during this read.
            for (network in manager.allNetworks) {
                val caps = manager.getNetworkCapabilities(network) ?: continue
                if (android.os.Build.VERSION.SDK_INT >= 30 && !request.canBeSatisfiedBy(caps)) continue
                if (!caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_RESTRICTED) ||
                    !caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_TRUSTED)) continue
                current.caps[network] = caps
                current.links[network] = manager.getLinkProperties(network) ?: continue
            }
            current.publish()
        } catch (_: RuntimeException) {
            // Connectivity information is optional. Keep the OS route as fallback.
        }
    }

    @Synchronized
    fun stop() {
        val current = observer ?: return
        observer = null
        try {
            manager.unregisterNetworkCallback(current)
        } catch (_: RuntimeException) {
            // A callback already in flight is ignored by identity.
        }
        NativeBridge.adapters("[]".encodeToByteArray())
    }
}
