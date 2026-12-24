package com.agentc2.companion

import okhttp3.*
import okhttp3.ResponseBody.Companion.toResponseBody
import okhttp3.mockwebserver.MockResponse
import okhttp3.mockwebserver.MockWebServer
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config
import java.net.InetSocketAddress
import java.net.Proxy
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.TimeUnit

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class NativeGatewayTest {
    private val credentials = object : DeviceCredentials {
        val values = mutableMapOf<String, String>()
        override fun read(origin: String) = values[origin]
        override fun save(origin: String, cookie: String) { values[origin] = cookie }
        override fun forget(origin: String) { values.remove(origin) }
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
}
