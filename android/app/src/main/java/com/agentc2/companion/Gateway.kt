package com.agentc2.companion

import android.content.Context
import android.net.ConnectivityManager
import android.net.NetworkCapabilities
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.util.Base64
import okhttp3.*
import okhttp3.MediaType.Companion.toMediaType
import okhttp3.RequestBody.Companion.toRequestBody
import org.json.JSONArray
import org.json.JSONObject
import java.net.Proxy
import java.security.KeyStore
import java.util.concurrent.TimeUnit
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

internal fun JSONArray?.rows(): List<JSONObject> =
    if (this == null) emptyList() else (0 until length()).mapNotNull { optJSONObject(it) }

internal fun obj(vararg fields: Pair<String, Any?>) =
    JSONObject().apply { fields.forEach { (name, value) -> put(name, value) } }

internal interface DeviceCredentials {
    fun save(origin: String, cookie: String)
    fun read(origin: String): String?
    /** True when the confirmed credential was removed or the pairing was already absent. */
    fun forget(origin: String, expectedCookie: String): Boolean
}

internal class Pairings(context: Context) : DeviceCredentials {
    private companion object { val credentialWrites = Any() }

    // Keep the Activity's original address book. Browser cookies have no
    // reliable device/origin binding and must be replaced by a fresh invite.
    val prefs = context.getSharedPreferences("MainActivity", Context.MODE_PRIVATE)
    private fun addressesFor(origin: String): List<String> = prefs.getStringSet("origins", null).orEmpty()
        .filter { ConnectionPolicy.parse(it)?.origin == origin }

    fun knows(origin: String): Boolean = addressesFor(origin).isNotEmpty()

    private fun credentialOrigin(origin: String): String? {
        if (prefs.contains("device.$origin")) return origin
        return addressesFor(origin).singleOrNull { prefs.contains("device.$it") }
    }

    fun hasCredential(origin: String): Boolean = credentialOrigin(origin) != null
    private fun key(): SecretKey {
        val store = KeyStore.getInstance("AndroidKeyStore").apply { load(null) }
        val alias = "agentc2.device"
        (store.getKey(alias, null) as? SecretKey)?.let { return it }
        return KeyGenerator.getInstance("AES", "AndroidKeyStore").run {
            init(KeyGenParameterSpec.Builder(alias, KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT)
                .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
                .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE).build())
            generateKey()
        }
    }
    override fun save(origin: String, cookie: String) {
        val cipher = Cipher.getInstance("AES/GCM/NoPadding")
        cipher.init(Cipher.ENCRYPT_MODE, key())
        cipher.updateAAD(origin.toByteArray())
        val saved = Base64.encodeToString(cipher.iv + cipher.doFinal(cookie.toByteArray()), Base64.NO_WRAP)
        synchronized(credentialWrites) {
            check(prefs.edit().putString("device.$origin", saved)
                .putStringSet("origins", prefs.getStringSet("origins", null).orEmpty() + origin)
                .putString("origin", origin).commit())
        }
    }
    override fun read(origin: String): String? = runCatching {
        val storedOrigin = credentialOrigin(origin) ?: return null
        val bytes = Base64.decode(prefs.getString("device.$storedOrigin", null) ?: return null, Base64.NO_WRAP)
        val cipher = Cipher.getInstance("AES/GCM/NoPadding")
        cipher.init(Cipher.DECRYPT_MODE, key(), GCMParameterSpec(128, bytes, 0, 12))
        cipher.updateAAD(storedOrigin.toByteArray())
        String(cipher.doFinal(bytes, 12, bytes.size - 12))
    }.getOrNull()
    override fun forget(origin: String, expectedCookie: String): Boolean = synchronized(credentialWrites) {
        if (!hasCredential(origin)) return@synchronized true
        if (read(origin) != expectedCookie) return@synchronized false
        val changes = prefs.edit()
        for (address in addressesFor(origin) + origin) {
            for (prefix in listOf("device", "baseline", "summary", "sync")) changes.remove("$prefix.$address")
        }
        changes.apply()
        true
    }
}

/** Only an authenticated revocation frame proves a pairing should be forgotten. */
internal class CompanionSocketListener(
    private val message: (String) -> Unit,
    private val disconnected: (Boolean) -> Unit
) : WebSocketListener() {
    private var forgetCredential: () -> Boolean = { false }

    fun bindCredentialRevocation(forget: () -> Boolean) {
        forgetCredential = forget
    }

    override fun onMessage(webSocket: WebSocket, text: String) = message(text)

    override fun onFailure(webSocket: WebSocket, t: Throwable, response: Response?) = disconnected(false)

    override fun onClosing(webSocket: WebSocket, code: Int, reason: String) {
        webSocket.close(1000, null)
        disconnected(code == 4001 && forgetCredential())
    }
}

internal class VpnRequired : IllegalStateException() {
    override val message = "Connect Tailscale before using an HTTP desktop address."
}

internal class Gateway private constructor(
    private val pairings: DeviceCredentials,
    val policy: ConnectionPolicy,
    private val clientForRequest: () -> OkHttpClient
) {
    constructor(pairings: DeviceCredentials, policy: ConnectionPolicy, client: OkHttpClient) :
        this(pairings, policy, { client })
    constructor(pairings: DeviceCredentials, policy: ConnectionPolicy, context: Context) :
        this(pairings, policy, { routedClient(context, policy) })

    val origin = policy.origin
    private val wireOrigin = origin.removeSuffix(if (origin.startsWith("https://")) ":443" else ":80")
    private fun request(path: String, credential: String? = null): Request.Builder {
        return Request.Builder().url("$origin/api/v1/$path").header("Origin", wireOrigin)
            .apply { if (credential != null) header("Cookie", credential) }
    }
    fun pair() {
        val token = policy.url.substringAfter("#pair=", "")
        if (token.isEmpty()) {
            require(pairings.read(origin) != null) { "Paste a fresh invitation from Remote access." }
            return
        }
        val json = obj("token" to token, "name" to "Android Companion")
        val request = request("pair").post(json.toString().toRequestBody("application/json".toMediaType())).build()
        clientForRequest().newCall(request).execute().use { response ->
            check(response.isSuccessful) { "Pairing failed. Request a new invitation." }
            val expected = if (origin.startsWith("https://")) "__Host-agenthq=" else "agenthq-tailnet="
            val cookie = response.headers("Set-Cookie").map { it.substringBefore(';') }.single { it.startsWith(expected) }
            require(cookie.length > expected.length)
            pairings.save(origin, cookie)
        }
    }
    fun socket(listener: WebSocketListener, alerts: Boolean = false): WebSocket {
        val cookie = requireNotNull(pairings.read(origin)) { "Pair this device again." }
        if (listener is CompanionSocketListener) {
            listener.bindCredentialRevocation { pairings.forget(origin, cookie) }
        }
        return clientForRequest().newWebSocket(request(if (alerts) "alerts" else "socket", cookie).build(), listener)
    }
    fun logout(): Boolean {
        val cookie = pairings.read(origin) ?: return false
        val post = request("logout", cookie).post("{}".toRequestBody("application/json".toMediaType())).build()
        clientForRequest().newCall(post).execute().use {
            check(it.isSuccessful || it.code == 401) { "Desktop unreachable. Revoke this device on the desktop." }
        }
        return pairings.forget(origin, cookie)
    }
    companion object {
        private val sharedClient = OkHttpClient.Builder().followRedirects(false).followSslRedirects(false)
            .retryOnConnectionFailure(false).pingInterval(20, TimeUnit.SECONDS).build()

        internal fun routedClient(context: Context, policy: ConnectionPolicy): OkHttpClient {
            if (policy.origin.startsWith("https://")) return sharedClient
            val connectivity = context.getSystemService(ConnectivityManager::class.java)
            val network = connectivity.activeNetwork ?: throw VpnRequired()
            if (connectivity.getNetworkCapabilities(network)?.hasTransport(NetworkCapabilities.TRANSPORT_VPN) != true) {
                throw VpnRequired()
            }
            return sharedClient.newBuilder()
                .proxy(Proxy.NO_PROXY)
                .socketFactory(network.socketFactory)
                .dns(object : Dns {
                    override fun lookup(hostname: String) = network.getAllByName(hostname).toList()
                })
                .build()
        }
    }
}
