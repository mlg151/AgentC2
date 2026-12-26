package com.agentc2.companion

import android.net.ConnectivityManager
import android.net.NetworkCapabilities
import android.os.Looper
import okhttp3.*
import okhttp3.ResponseBody.Companion.toResponseBody
import okhttp3.mockwebserver.MockResponse
import okhttp3.mockwebserver.MockWebServer
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.shadows.ShadowNetworkCapabilities
import java.net.InetAddress
import java.net.InetSocketAddress
import java.net.Proxy
import java.net.Socket
import java.net.SocketAddress
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.TimeUnit
import javax.net.SocketFactory

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class NativeGatewayTest {
    private val credentials = object : DeviceCredentials {
        val values = mutableMapOf<String, String>()
        @Synchronized override fun read(origin: String) = values[origin]
        @Synchronized override fun save(origin: String, cookie: String) { values[origin] = cookie }
        @Synchronized override fun forget(origin: String, expectedCookie: String): Boolean {
            if (origin !in values) return true
            if (values[origin] != expectedCookie) return false
            values.remove(origin)
            return true
        }
    }

    private fun awaitMain(predicate: () -> Boolean) {
        val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(5)
        do {
            shadowOf(Looper.getMainLooper()).idle()
            if (predicate()) return
            Thread.sleep(10)
        } while (System.nanoTime() < deadline)
        error("Expected connection transition did not occur")
    }

    @org.robolectric.annotation.Implements(android.net.Network::class)
    class LoopbackNetwork : org.robolectric.shadows.ShadowNetwork() {
        @org.robolectric.annotation.Implementation
        fun getAllByName(host: String): Array<InetAddress> {
            check(host == "fixture.tail.ts.net")
            return arrayOf(InetAddress.getLoopbackAddress())
        }
    }

    @Test fun logoutCompletionOnlyAffectsTheDesktopThatRequestedIt() {
        val origin = "https://desk.tail.ts.net:443"
        val next = "https://another.tail.ts.net:443"
        for (code in listOf(204, 503)) {
            val release = java.util.concurrent.CountDownLatch(1)
            val started = java.util.concurrent.CountDownLatch(1)
            val client = OkHttpClient.Builder().addInterceptor { chain ->
                started.countDown()
                check(release.await(5, TimeUnit.SECONDS))
                Response.Builder().request(chain.request()).protocol(Protocol.HTTP_1_1)
                    .code(code).message("Fixture").body("".toResponseBody()).build()
            }.build()
            val model = CompanionModel(RuntimeEnvironment.getApplication()) { _, policy -> Gateway(credentials, policy, client) }
            credentials.save(origin, "old")
            credentials.save(next, "replacement")
            model.leaveForeground()
            model.connect("$origin/")
            awaitMain { model.address == origin }
            val logout = requireNotNull(model.logout())
            assertTrue(started.await(5, TimeUnit.SECONDS))
            model.connect("$next/")
            awaitMain { model.address == next }
            model.paired = true
            model.status = "Replacement desktop"
            release.countDown()
            awaitMain { logout.isCompleted }
            assertTrue(model.paired)
            assertEquals("Replacement desktop", model.status)
            assertEquals("replacement", credentials.read(next))
            credentials.forget(next, "replacement")
            val missing = requireNotNull(model.logout())
            awaitMain { missing.isCompleted }
            assertTrue(model.paired)
        }
    }

    @Test fun delayedControlFramesCannotReviveAnObserverAfterLeavingTheForeground() {
        MockWebServer().use { server ->
            server.start()
            val client = OkHttpClient.Builder().proxy(Proxy(Proxy.Type.HTTP, InetSocketAddress("127.0.0.1", server.port)))
                .retryOnConnectionFailure(false).build()
            val origin = "http://100.64.0.1:43127"
            val peer = LinkedBlockingQueue<WebSocket>()
            val closed = java.util.concurrent.CountDownLatch(1)
            server.enqueue(MockResponse().withWebSocketUpgrade(object : WebSocketListener() {
                override fun onOpen(webSocket: WebSocket, response: Response) {
                    peer.add(webSocket)
                }
                override fun onClosing(webSocket: WebSocket, code: Int, reason: String) { closed.countDown() }
            }))
            credentials.save(origin, "agenthq-tailnet=fixture")
            val model = CompanionModel(RuntimeEnvironment.getApplication()) { _, policy ->
                Gateway(credentials, policy, client)
            }
            model.connect("$origin/")
            awaitMain { model.address == origin }
            model.enterForeground()
            val socket = requireNotNull(peer.poll(5, TimeUnit.SECONDS))
            socket.send("invalid")
            socket.send(obj("event" to "connected").toString())
            socket.close(1000, "fixture")
            // Keep the main looper paused until the peer acknowledges the close.
            assertTrue(closed.await(5, TimeUnit.SECONDS))
            model.leaveForeground()
            shadowOf(Looper.getMainLooper()).idleFor(4, TimeUnit.SECONDS)
            assertFalse(model.paired)
            assertFalse(model.connected)
            assertEquals(1, server.requestCount)
        }
    }

    @Test fun disconnectDuringVpnSetupDoesNotScheduleABackgroundReconnect() {
        val origin = "http://100.64.0.1:43127"
        val app = RuntimeEnvironment.getApplication()
        val reads = java.util.concurrent.atomic.AtomicInteger()
        lateinit var model: CompanionModel
        val delayed = object : DeviceCredentials by credentials {
            override fun read(origin: String): String {
                if (reads.incrementAndGet() == 2) {
                    model.leaveForeground()
                    model.status = "Paused"
                    throw VpnRequired()
                }
                return "fixture"
            }
        }
        model = CompanionModel(app) { _, policy -> Gateway(delayed, policy, app) }
        model.connect(origin)
        awaitMain { model.status == "Paused" }
        shadowOf(Looper.getMainLooper()).idleFor(4, TimeUnit.SECONDS)
        assertEquals(2, reads.get())
        assertEquals("Paused", model.status)
        assertFalse(model.connected)
    }

    @Test fun platformAlertConnectorUsesTheReceiveOnlyEndpointAndVpnRoute() {
        val app = RuntimeEnvironment.getApplication()
        val connectivity = app.getSystemService(ConnectivityManager::class.java)
        val network = requireNotNull(connectivity.activeNetwork)
        val vpn = ShadowNetworkCapabilities.newInstance()
        shadowOf(vpn).addTransportType(NetworkCapabilities.TRANSPORT_VPN)
        shadowOf(connectivity).setNetworkCapabilities(network, vpn)
        // No network is allowed to leave the fixture, even if the async
        // WebSocket handshake starts before cancel().
        shadowOf(network).setSocketFactory(object : SocketFactory() {
            override fun createSocket(): Socket = throw java.io.IOException("Offline fixture")
            override fun createSocket(host: String, port: Int) = createSocket()
            override fun createSocket(host: InetAddress, port: Int) = createSocket()
            override fun createSocket(host: String, port: Int, local: InetAddress, localPort: Int) = createSocket()
            override fun createSocket(host: InetAddress, port: Int, local: InetAddress, localPort: Int) = createSocket()
        })
        val policy = requireNotNull(ConnectionPolicy.parse("http://100.64.0.1:43127"))
        credentials.save(policy.origin, "agenthq-tailnet=fixture")
        val controller = org.robolectric.Robolectric.buildService(AlertService::class.java).create()
        try {
            val service = controller.get()
            val socket = service.openAlerts(service, credentials, policy, CompanionSocketListener({}, {}))
            try {
                assertEquals("/api/v1/alerts", socket.request().url.encodedPath)
                assertEquals(credentials.read(policy.origin), socket.request().header("Cookie"))
            } finally { socket.cancel() }
        } finally { controller.destroy() }
    }

    @Test fun cancelledPairingAndLogoutDoNotReportTransportFailureOrRemoveTheDesktop() {
        val app = RuntimeEnvironment.getApplication()
        val origin = "https://desk.tail.ts.net:443"
        val reads = java.util.concurrent.atomic.AtomicInteger()
        val cancelled = object : DeviceCredentials by credentials {
            override fun read(origin: String): String {
                if (reads.incrementAndGet() != 2) throw kotlinx.coroutines.CancellationException("cancelled")
                return "fixture"
            }
        }
        val model = CompanionModel(app) { _, policy -> Gateway(cancelled, policy, OkHttpClient()) }
        model.leaveForeground()
        model.connect(origin)
        awaitMain { reads.get() == 1 }
        model.connect("$origin/")
        awaitMain { model.address == origin }
        model.paired = true
        model.status = "Still paired"
        val logout = requireNotNull(model.logout())
        awaitMain { logout.isCompleted }
        assertTrue(logout.isCancelled)
        assertEquals("Still paired", model.status)
        assertTrue(model.paired)
        model.leaveForeground()
    }

    @Config(shadows = [LoopbackNetwork::class])
    @Test fun routesAreBoundToTheActiveVpnAndMissingNetworksFailClosed() {
        val app = RuntimeEnvironment.getApplication()
        val connectivity = app.getSystemService(ConnectivityManager::class.java)
        // Replace the network created during framework startup, before the
        // per-test DNS shadow was installed.
        val info = requireNotNull(connectivity.activeNetworkInfo)
        val active = org.robolectric.shadows.ShadowNetwork.newInstance(info.type)
        shadowOf(connectivity).addNetwork(active, info)
        assertSame(active, connectivity.activeNetwork)
        val http = requireNotNull(ConnectionPolicy.parse("http://100.64.0.1"))
        val https = requireNotNull(ConnectionPolicy.parse("https://fixture.tail.ts.net"))
        val vpn = ShadowNetworkCapabilities.newInstance()
        shadowOf(vpn).addTransportType(NetworkCapabilities.TRANSPORT_VPN)
        shadowOf(connectivity).setNetworkCapabilities(active, vpn)
        val routed = Gateway.routedClient(app, http)
        assertEquals(Proxy.NO_PROXY, routed.proxy)
        assertEquals(listOf(InetAddress.getLoopbackAddress()), routed.dns.lookup("fixture.tail.ts.net"))
        shadowOf(connectivity).setNetworkCapabilities(active, null)
        assertThrows(VpnRequired::class.java) { Gateway.routedClient(app, http) }
        shadowOf(connectivity).setActiveNetworkInfo(null)
        assertNull(connectivity.activeNetwork)
        assertThrows(VpnRequired::class.java) { Gateway.routedClient(app, http) }
        assertFalse(Gateway.routedClient(app, https).followRedirects)
    }

    @Test fun pairingIndexIgnoresMalformedEntriesAndMissingCookies() {
        val app = RuntimeEnvironment.getApplication()
        val keys = Pairings(app)
        val origin = "https://fixture.tail.ts.net:443"
        assertFalse(keys.knows(origin))
        keys.prefs.edit().putStringSet("origins", setOf("broken", origin)).commit()
        assertTrue(keys.knows(origin))
        assertNull(keys.read(origin))
        val missing = object : android.content.ContextWrapper(app) {
            override fun getSharedPreferences(name: String, mode: Int) =
                object : android.content.SharedPreferences by keys.prefs {
                    // Another client can remove a cookie between contains and read.
                    override fun contains(key: String?) = key == "device.$origin"
                }
        }
        assertNull(Pairings(missing).read(origin))
    }

    @Test fun productionHttpGatewayKeepsCredentialsOffTheDefaultNetworkWithoutVpn() {
        val app = RuntimeEnvironment.getApplication()
        val origin = "http://100.64.0.1:43127"
        credentials.save(origin, "agenthq-tailnet=fixture")
        val invited = Gateway(credentials, ConnectionPolicy.parse("$origin/#pair=fixture")!!, app)
        assertThrows(VpnRequired::class.java) { invited.pair() }
        val saved = Gateway(credentials, ConnectionPolicy.parse(origin)!!, app)
        val listener = object : WebSocketListener() {}
        assertThrows(VpnRequired::class.java) { saved.socket(listener) }
        assertThrows(VpnRequired::class.java) { saved.socket(listener, true) }
        assertThrows(VpnRequired::class.java) { saved.logout() }
        assertEquals("agenthq-tailnet=fixture", credentials.read(origin))
    }

    @Test fun productionHttpGatewayUsesVpnSocketsAndStopsAfterHandover() {
        MockWebServer().use { server ->
            val loopback = InetAddress.getByAddress(byteArrayOf(127, 0, 0, 1))
            server.start(loopback, 0)
            val app = RuntimeEnvironment.getApplication()
            val connectivity = app.getSystemService(ConnectivityManager::class.java)
            val active = requireNotNull(connectivity.activeNetwork)
            val vpn = ShadowNetworkCapabilities.newInstance()
            shadowOf(vpn).addTransportType(NetworkCapabilities.TRANSPORT_VPN)
            shadowOf(connectivity).setNetworkCapabilities(active, vpn)
            val created = java.util.concurrent.atomic.AtomicInteger()
            shadowOf(active).setSocketFactory(object : SocketFactory() {
                override fun createSocket(): Socket {
                    created.incrementAndGet()
                    return object : Socket() {
                        override fun connect(endpoint: SocketAddress, timeout: Int) {
                            val destination = endpoint as InetSocketAddress
                            check(destination.address.hostAddress == "100.64.0.1" && destination.port == server.port)
                            super.connect(InetSocketAddress(loopback, server.port), timeout)
                        }
                    }
                }

                override fun createSocket(host: String, port: Int): Socket = error("Expected an unconnected VPN socket")
                override fun createSocket(host: InetAddress, port: Int): Socket = error("Expected an unconnected VPN socket")
                override fun createSocket(host: String, port: Int, local: InetAddress, localPort: Int): Socket =
                    error("Expected an unconnected VPN socket")
                override fun createSocket(host: InetAddress, port: Int, local: InetAddress, localPort: Int): Socket =
                    error("Expected an unconnected VPN socket")
            })
            val origin = "http://100.64.0.1:${server.port}"
            val invite = Gateway(credentials, ConnectionPolicy.parse("$origin/#pair=fixture")!!, app)
            server.enqueue(MockResponse().addHeader("Set-Cookie", "agenthq-tailnet=fixture; HttpOnly"))
            invite.pair()
            assertEquals("/api/v1/pair", server.takeRequest(5, TimeUnit.SECONDS)?.path)
            assertEquals(1, created.get())
            val saved = Gateway(credentials, ConnectionPolicy.parse(origin)!!, app)
            val wifi = ShadowNetworkCapabilities.newInstance()
            shadowOf(wifi).addTransportType(NetworkCapabilities.TRANSPORT_WIFI)
            shadowOf(connectivity).setNetworkCapabilities(active, wifi)
            assertThrows(VpnRequired::class.java) { saved.logout() }
            assertEquals(1, server.requestCount)
            assertEquals("agenthq-tailnet=fixture", credentials.read(origin))
        }
    }

    @Test fun failedUpgradeDoesNotForgetTheSavedDesktop() {
        MockWebServer().use { server ->
            server.start()
            val client = OkHttpClient.Builder()
                .proxy(Proxy(Proxy.Type.HTTP, InetSocketAddress("127.0.0.1", server.port)))
                .retryOnConnectionFailure(false).followRedirects(false).build()
            val origin = "http://100.64.0.1:43127"
            credentials.save(origin, "agenthq-tailnet=fixture")
            val model = CompanionModel(RuntimeEnvironment.getApplication()) { _, policy ->
                Gateway(credentials, policy, client)
            }
            model.address = origin
            model.paired = true
            val main = shadowOf(Looper.getMainLooper())
            fun closeWith(code: Int) = MockResponse().withWebSocketUpgrade(object : WebSocketListener() {
                override fun onOpen(webSocket: WebSocket, response: Response) {
                    webSocket.close(code, null)
                }
            })
            try {
                server.enqueue(MockResponse().setResponseCode(401))
                server.enqueue(closeWith(4003))
                server.enqueue(closeWith(4001))
                model.connect(origin)
                awaitMain { model.status.startsWith("Offline") || model.status.startsWith("Device disconnected") }
                assertTrue(model.paired)
                assertNotNull(credentials.read(origin))
                assertEquals("agenthq-tailnet=fixture", server.takeRequest(5, TimeUnit.SECONDS)?.getHeader("Cookie"))

                main.idleFor(2, TimeUnit.SECONDS)
                assertEquals("agenthq-tailnet=fixture", server.takeRequest(5, TimeUnit.SECONDS)?.getHeader("Cookie"))
                awaitMain { model.status.startsWith("Offline") }
                assertNotNull(credentials.read(origin))

                model.leaveForeground()
                main.idleFor(60, TimeUnit.SECONDS)
                assertEquals(2, server.requestCount)
                model.enterForeground()
                assertEquals("agenthq-tailnet=fixture", server.takeRequest(5, TimeUnit.SECONDS)?.getHeader("Cookie"))
                awaitMain { model.status.startsWith("Device disconnected") }
                assertNull(credentials.read(origin))
                assertFalse(model.paired)
            } finally {
                model.leaveForeground()
            }
        }
    }

    @Test fun foregroundReconnectRetriesTransportSetupWithoutPairingAgain() {
        MockWebServer().use { server ->
            server.start()
            val client = OkHttpClient.Builder()
                .proxy(Proxy(Proxy.Type.HTTP, InetSocketAddress("127.0.0.1", server.port)))
                .retryOnConnectionFailure(false).build()
            val origin = "http://100.64.0.1:43127"
            val reads = java.util.concurrent.atomic.AtomicInteger()
            val locallyUnavailable = object : DeviceCredentials {
                override fun read(origin: String): String? = when (reads.incrementAndGet()) {
                    2, 3 -> null
                    else -> "agenthq-tailnet=fixture"
                }
                override fun save(origin: String, cookie: String) = error("Reconnect cannot pair")
                override fun forget(origin: String, expectedCookie: String) = error("Transport setup cannot revoke the pairing")
            }
            server.enqueue(MockResponse().withWebSocketUpgrade(object : WebSocketListener() {
                override fun onOpen(webSocket: WebSocket, response: Response) {
                    webSocket.send(obj("event" to "connected").toString())
                }
            }))
            val model = CompanionModel(RuntimeEnvironment.getApplication()) { _, policy ->
                Gateway(locallyUnavailable, policy, client)
            }
            model.address = origin
            model.keys.prefs.edit().putString("device.$origin", "fixture").commit()
            val main = shadowOf(Looper.getMainLooper())
            try {
                model.enterForeground()
                awaitMain { reads.get() == 2 && model.status.startsWith("Offline") }
                main.idleFor(2, TimeUnit.SECONDS)
                assertEquals(3, reads.get())
                assertEquals(0, server.requestCount)
                main.idleFor(3, TimeUnit.SECONDS)
                awaitMain { model.connected }
                assertEquals(4, reads.get())
                assertEquals("agenthq-tailnet=fixture", server.takeRequest(5, TimeUnit.SECONDS)?.getHeader("Cookie"))
            } finally {
                model.leaveForeground()
            }
        }
    }

    @Test fun savedDesktopAlertSwitchesToItsOwnDesktopAndRefreshesTheReview() {
        MockWebServer().use { server ->
            server.start()
            val client = OkHttpClient.Builder()
                .proxy(Proxy(Proxy.Type.HTTP, InetSocketAddress("127.0.0.1", server.port)))
                .retryOnConnectionFailure(false).followRedirects(false).build()
            val origin = "http://100.64.0.1:43127"
            credentials.save(origin, "agenthq-tailnet=fixture")
            val model = CompanionModel(RuntimeEnvironment.getApplication()) { _, policy ->
                Gateway(credentials, policy, client)
            }
            val previous = attachSocket(model)
            model.handle = "old-handle"
            model.keys.prefs.edit().putStringSet("origins", setOf(origin)).commit()
            fun intent() = android.content.Intent().putExtra("origin", origin)
                .putExtra("alert", "review-1:g1").putExtra("kind", "review")
            try {
                model.route(intent())
                assertEquals("old-handle", model.handle)
                assertTrue(model.status.startsWith("Pair with"))
                assertEquals(0, server.requestCount)

                model.keys.prefs.edit().putString("device.$origin", "fixture").commit()
                model.route(android.content.Intent().putExtra("origin", origin).putExtra("alert", ""))
                assertEquals("old-handle", model.handle)
                assertEquals(0, server.requestCount)

                val methods = LinkedBlockingQueue<String>()
                server.enqueue(MockResponse().withWebSocketUpgrade(object : WebSocketListener() {
                    override fun onOpen(webSocket: WebSocket, response: Response) {
                        webSocket.send(obj("event" to "connected", "value" to obj(
                            "capabilities" to org.json.JSONArray().put("centcom:state")
                        )).toString())
                        webSocket.send(obj("event" to "centcom:updated", "value" to obj(
                            "directives" to org.json.JSONArray().put(obj(
                                "id" to "review-1", "generation" to "old", "state" to "pending"
                            ))
                        )).toString())
                    }

                    override fun onMessage(webSocket: WebSocket, text: String) {
                        val request = JSONObject(text)
                        val method = request.getString("method")
                        methods.add(method)
                        if (method == "centcom:state") webSocket.send(obj("id" to request.getString("id"),
                            "result" to obj("directives" to org.json.JSONArray().put(obj(
                                "id" to "review-1", "generation" to "g1", "state" to "pending"
                            )))
                        ).toString())
                    }
                }))
                model.route(intent())
                awaitMain { model.connected && model.review == "review-1" }
                assertEquals(origin, model.address)
                assertEquals("CENTCOM", model.tab)
                assertEquals("", model.handle)
                assertTrue(previous.sent.isEmpty())
                assertEquals("state", methods.poll(5, TimeUnit.SECONDS))
                assertEquals("inventory", methods.poll(5, TimeUnit.SECONDS))
                assertEquals("centcom:state", methods.poll(5, TimeUnit.SECONDS))
                assertNull(methods.poll(100, TimeUnit.MILLISECONDS))
            } finally {
                model.leaveForeground()
            }
        }
    }

    @Test fun secureInvitationsRejectBadCookiesAndKeepPairingUntilLogoutIsConfirmed() {
        val origin = "https://desk.tail.ts.net:443"
        val requests = mutableListOf<Request>()
        var code = 403
        var cookie = "agenthq-tailnet=wrong"
        val client = OkHttpClient.Builder().addInterceptor { chain ->
            val request = chain.request()
            requests.add(request)
            Response.Builder().request(request).protocol(Protocol.HTTP_1_1).code(code).message("Fixture")
                .addHeader("Set-Cookie", cookie).body("".toResponseBody()).build()
        }.build()
        val gateway = Gateway(credentials, ConnectionPolicy.parse("$origin/#pair=invite")!!, client)
        gateway.logout()
        assertThrows(IllegalArgumentException::class.java) { gateway.socket(object : WebSocketListener() {}) }
        assertTrue(requests.isEmpty())
        assertThrows(IllegalStateException::class.java) { gateway.pair() }
        code = 200
        assertThrows(NoSuchElementException::class.java) { gateway.pair() }
        cookie = "__Host-agenthq="
        assertThrows(IllegalArgumentException::class.java) { gateway.pair() }
        assertNull(credentials.read(origin))
        cookie = "__Host-agenthq=fixture; Secure; HttpOnly"
        gateway.pair()
        assertTrue(requests.all { it.header("Origin") == "https://desk.tail.ts.net" && it.header("Cookie") == null })
        code = 503
        assertThrows(IllegalStateException::class.java) { gateway.logout() }
        assertEquals("__Host-agenthq=fixture", credentials.read(origin))
        code = 401
        gateway.logout()
        assertEquals("__Host-agenthq=fixture", requests.last().header("Cookie"))
        assertNull(credentials.read(origin))
    }

    @Test fun delayedLogoutCannotForgetAReplacementPairing() {
        val origin = "https://desk.tail.ts.net:443"
        val oldCookie = "__Host-agenthq=original-fixture"
        val newCookie = "__Host-agenthq=replacement-fixture"
        credentials.save(origin, oldCookie)
        val client = OkHttpClient.Builder().addInterceptor { chain ->
            val request = chain.request()
            assertEquals("/api/v1/logout", request.url.encodedPath)
            assertEquals(oldCookie, request.header("Cookie"))
            credentials.save(origin, newCookie)
            Response.Builder().request(request).protocol(Protocol.HTTP_1_1).code(204).message("Fixture")
                .body("".toResponseBody()).build()
        }.build()
        assertFalse(Gateway(credentials, ConnectionPolicy.parse(origin)!!, client).logout())
        assertEquals(newCookie, credentials.read(origin))
    }

    @Test fun revokingOldControlAndAlertSocketsCannotForgetAReplacementPairing() {
        MockWebServer().use { server ->
            server.start()
            val client = OkHttpClient.Builder()
                .proxy(Proxy(Proxy.Type.HTTP, InetSocketAddress("127.0.0.1", server.port)))
                .retryOnConnectionFailure(false).build()
            val origin = "http://100.64.0.1:43127"
            val current = "agenthq-tailnet=original-fixture"
            val replacement = "agenthq-tailnet=replacement-fixture"
            val gateway = Gateway(credentials, ConnectionPolicy.parse(origin)!!, client)
            for (alerts in listOf(false, true)) for (saved in listOf(replacement, current, null)) {
                credentials.save(origin, current)
                val peer = LinkedBlockingQueue<WebSocket>()
                val revoked = LinkedBlockingQueue<Boolean>()
                server.enqueue(MockResponse().withWebSocketUpgrade(object : WebSocketListener() {
                    override fun onOpen(webSocket: WebSocket, response: Response) { peer.add(webSocket) }
                }))
                val socket = gateway.socket(CompanionSocketListener({}, { revoked.add(it) }), alerts)
                try {
                    val request = requireNotNull(server.takeRequest(5, TimeUnit.SECONDS))
                    assertTrue(request.requestLine.contains(if (alerts) "/api/v1/alerts " else "/api/v1/socket "))
                    assertEquals(current, request.getHeader("Cookie"))
                    if (saved == null) assertTrue(credentials.forget(origin, current)) else credentials.save(origin, saved)
                    assertTrue(requireNotNull(peer.poll(5, TimeUnit.SECONDS)).close(4001, "fixture revoked"))
                    assertEquals(saved != replacement, revoked.poll(5, TimeUnit.SECONDS))
                    assertEquals(replacement.takeIf { saved == replacement }, credentials.read(origin))
                } finally { socket.cancel() }
            }
        }
    }

    @Test fun invitationControlAndAlertsUseOnlyAuthenticatedApiEndpoints() {
        MockWebServer().use { server ->
            server.start()
            // An explicit loopback proxy keeps even the private test IP off the network.
            val client = OkHttpClient.Builder()
                .proxy(Proxy(Proxy.Type.HTTP, InetSocketAddress("127.0.0.1", server.port)))
                .retryOnConnectionFailure(false).followRedirects(false).build()
            val origin = "http://100.64.0.1:43127"
            val gateway = Gateway(credentials, ConnectionPolicy.parse("$origin/companion.html#pair=abc")!!, client)
            val cookie = "agenthq-tailnet=fixture"
            server.enqueue(MockResponse().addHeader("Set-Cookie", "$cookie; Path=/; HttpOnly"))
            gateway.pair()
            val invitation = server.takeRequest()
            assertTrue(invitation.requestLine.contains("/api/v1/pair "))
            assertEquals(origin, invitation.getHeader("Origin"))
            assertNull(invitation.getHeader("Cookie"))
            assertEquals("abc", JSONObject(invitation.body.readUtf8()).getString("token"))
            assertEquals(cookie, credentials.read(origin))
            assertNull(credentials.read("http://100.64.0.2:43127"))
            val saved = Gateway(credentials, ConnectionPolicy.parse(origin)!!, client)
            saved.pair()
            for (alerts in listOf(false, true)) {
                val messages = LinkedBlockingQueue<String>()
                val payload = if (alerts) "alerts:snapshot" else "connected"
                server.enqueue(MockResponse().withWebSocketUpgrade(object : WebSocketListener() {
                    override fun onOpen(webSocket: WebSocket, response: Response) {
                        webSocket.send(obj("event" to payload).toString())
                    }
                    override fun onClosing(webSocket: WebSocket, code: Int, reason: String) {
                        webSocket.close(1000, null)
                    }
                }))
                val socket = saved.socket(object : WebSocketListener() {
                    override fun onMessage(webSocket: WebSocket, text: String) {
                        messages.add(JSONObject(text).getString("event"))
                    }
                }, alerts)
                val upgrade = requireNotNull(server.takeRequest(5, TimeUnit.SECONDS))
                assertTrue(upgrade.requestLine.contains(if (alerts) "/api/v1/alerts " else "/api/v1/socket "))
                assertEquals(origin, upgrade.getHeader("Origin"))
                assertEquals(cookie, upgrade.getHeader("Cookie"))
                assertEquals(payload, messages.poll(5, TimeUnit.SECONDS))
                socket.close(1000, null)
            }
            server.enqueue(MockResponse().setResponseCode(204))
            saved.logout()
            val logout = server.takeRequest()
            assertTrue(logout.requestLine.contains("/api/v1/logout "))
            assertNull(credentials.read(origin))
            assertThrows(IllegalArgumentException::class.java) { saved.pair() }
            assertEquals(4, server.requestCount)
        }
    }

    @Test fun foregroundPairingAndControlFailuresPreserveTheOriginalCredential() {
        val app = RuntimeEnvironment.getApplication()
        val origin = "http://100.64.0.1:43127"
        val model = CompanionModel(app) { _, policy -> Gateway(credentials, policy, app) }
        try {
            model.logout()
            model.connect(origin)
            awaitMain { model.status.startsWith("Check Tailscale") }
            model.enterForeground()
            model.connect("$origin/#pair=fixture")
            awaitMain { model.status.startsWith("Connect Tailscale") }
            assertNull(credentials.read(origin))
            credentials.save(origin, "agenthq-tailnet=fixture")
            model.connect(origin)
            awaitMain { model.status.startsWith("Connect Tailscale") }
            model.enterForeground()
            assertEquals("agenthq-tailnet=fixture", credentials.read(origin))
            model.leaveForeground()
            model.connect(origin)
            model.enterForeground()
            model.leaveForeground()
            model.enterForeground()
            assertFalse(model.connected)
        } finally { model.leaveForeground() }
    }

    @Test fun logoutRequiresServerConfirmationAndOnlyClearsTheMatchingDesktop() {
        val app = RuntimeEnvironment.getApplication()
        val origin = "https://desk.tail.ts.net:443"
        val other = "https://other.tail.ts.net:443"
        var code = 503
        val client = OkHttpClient.Builder().addInterceptor { chain ->
            val request = chain.request()
            check(request.url.encodedPath == "/api/v1/logout")
            Response.Builder().request(request).protocol(Protocol.HTTP_1_1).code(code)
                .message("Fixture").body("".toResponseBody()).build()
        }.build()
        val model = CompanionModel(app) { _, policy -> Gateway(credentials, policy, client) }
        model.address = origin
        model.paired = true
        model.monitor(true)
        credentials.save(origin, "__Host-agenthq=fixture")
        model.drafts["$origin/one"] = "this desktop"
        model.drafts["$other/two"] = "another desktop"
        try {
            // Let pairing read the saved cookie without opening a real socket.
            model.leaveForeground()
            model.connect("$origin/")
            awaitMain { model.address == origin }
            model.logout()
            awaitMain { model.status.startsWith("Logout failed") }
            assertTrue(model.monitoring)
            assertNotNull(credentials.read(origin))
            assertTrue(model.paired)
            code = 204
            model.logout()
            awaitMain { model.status.startsWith("Device disconnected") }
            assertFalse(model.monitoring)
            assertFalse(model.paired)
            assertNull(credentials.read(origin))
            assertEquals(mapOf("$other/two" to "another desktop"), model.drafts.toMap())
            for (monitor in listOf(null, "malformed", other)) {
                model.keys.prefs.edit().putString("monitor", monitor).commit()
                credentials.save(origin, "__Host-agenthq=fixture")
                model.connect("$origin/")
                awaitMain { model.address == origin }
                val logout = requireNotNull(model.logout())
                awaitMain { logout.isCompleted }
                assertEquals(monitor, model.keys.prefs.getString("monitor", null))
            }
        } finally { model.leaveForeground() }
    }
}
