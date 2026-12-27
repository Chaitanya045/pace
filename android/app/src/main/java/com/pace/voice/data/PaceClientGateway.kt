package com.pace.voice.data

import uniffi.pace_client_core.AudioStatsFfi
import uniffi.pace_client_core.ConnectionStateFfi
import uniffi.pace_client_core.ListeningModeFfi
import uniffi.pace_client_core.PaceClient
import uniffi.pace_client_core.PaceClientConfigFfi
import uniffi.pace_client_core.PaceClientException
import uniffi.pace_client_core.PaceEventListener
import uniffi.pace_client_core.PairingPreview
import uniffi.pace_client_core.VoiceActionFfi
import uniffi.pace_client_core.generateClientSecretKey as ffiGenerateClientSecretKey
import uniffi.pace_client_core.parsePairingQr as ffiParsePairingQr

sealed class GatewayException(
    override val message: String,
    cause: Throwable? = null,
) : Exception(message, cause) {
    class InvalidInput(message: String, cause: Throwable? = null) : GatewayException(message, cause)
    class NotConnected(cause: Throwable? = null) :
        GatewayException("Not connected to your host.", cause)
    class Revoked(cause: Throwable? = null) :
        GatewayException("This phone was revoked. Pair again to reconnect.", cause)
    class PairingFailed(message: String, cause: Throwable? = null) : GatewayException(message, cause)
    class AuthFailed(message: String, cause: Throwable? = null) : GatewayException(message, cause)
    class Timeout(val method: String, val timeoutMs: Long, cause: Throwable? = null) :
        GatewayException("Host timed out waiting for $method (${timeoutMs} ms).", cause)
    class Rpc(val code: String, val rawMessage: String, cause: Throwable? = null) :
        GatewayException(rawMessage.ifBlank { "Host request failed ($code)." }, cause)
    class Transport(message: String, cause: Throwable? = null) : GatewayException(message, cause)
    class Audio(message: String, cause: Throwable? = null) : GatewayException(message, cause)
    class Internal(message: String, cause: Throwable? = null) : GatewayException(message, cause)
}

enum class GatewayConnectionState {
    DISCONNECTED,
    CONNECTING,
    PAIRING,
    CONNECTED,
    REVOKED,
}

enum class GatewayVoiceAction {
    LISTEN,
    STANDBY,
    MUTE,
    UNMUTE,
    BARGE_IN_STOP,
}

enum class GatewayListeningMode(val wireName: String) {
    VOICEPRINT_SMART("voiceprint-smart"),
    WAKE_WINDOW("wake-window"),
    OPEN_FILTERED("open-filtered");

    companion object {
        fun fromWireName(raw: String?): GatewayListeningMode = when (raw?.trim()?.lowercase()) {
            "wake-window" -> WAKE_WINDOW
            "open-filtered" -> OPEN_FILTERED
            else -> VOICEPRINT_SMART
        }
    }
}

data class GatewayPairingPreview(
    val hostEndpointId: String,
    val relayUrl: String?,
    val directAddrs: List<String>,
    val isManualCode: Boolean,
)

data class GatewayAudioStats(
    val jitterMs: Double = 0.0,
    val targetDelayMs: Int = 0,
    val bufferedFrames: Int = 0,
    val packetsReceived: Long = 0L,
    val packetsLost: Long = 0L,
    val packetsDroppedLate: Long = 0L,
    val packetsDroppedOverflow: Long = 0L,
    val plcFrames: Long = 0L,
    val fecRecovered: Long = 0L,
    val uplinkFramesSent: Long = 0L,
    val downlinkFramesReceived: Long = 0L,
    val clientNsActive: Boolean = false,
    val softwareAecActive: Boolean = true,
    val softwareAgcActive: Boolean = true,
    val softwareNsActive: Boolean = false,
    val streamDelayMs: Int = 0,
    val captureSampleRateHz: Int = 48_000,
)

interface GatewayEventListener {
    fun onConnectionStateChanged(state: GatewayConnectionState)
    fun onEventJson(eventName: String, dataJson: String)
    fun onError(message: String)
}

/**
 * Pure Kotlin gateway over `uniffi.pace_client_core.PaceClient` so ViewModels, audio engine,
 * and JVM unit tests remain decoupled from UniFFI JNI native library loading.
 */
interface PaceClientGateway : AutoCloseable {
    fun setListener(listener: GatewayEventListener?)
    fun state(): GatewayConnectionState
    fun endpointId(): String
    fun parsePairingQr(uri: String): GatewayPairingPreview

    fun pushCapturePcm16(sampleRateHz: Int, pcm16: List<Short>)
    fun pollPlaybackPcm16(): List<Short>
    fun setStreamDelayMs(delayMs: Int)
    fun setClientNsActive(active: Boolean)
    fun setHardwareDspActive(aecActive: Boolean, agcActive: Boolean, nsActive: Boolean)
    fun audioStats(): GatewayAudioStats

    suspend fun pairWithQr(pairingUri: String, deviceName: String): StoredPairedHost
    suspend fun connect(host: StoredPairedHost, clientNsActive: Boolean)
    suspend fun disconnect()
    suspend fun notifyNetworkChanged()

    suspend fun getSnapshotJson(): String
    suspend fun listDevicesJson(): String
    suspend fun revokeDeviceJson(deviceId: String): String
    suspend fun listKeysJson(): String
    suspend fun setApiKeyJson(provider: String, apiKey: String, validate: Boolean = true): String
    suspend fun deleteApiKeyJson(provider: String): String
    suspend fun getModelsCatalogJson(refreshLive: Boolean = false): String
    suspend fun browseWorkspacesJson(path: String? = null): String
    suspend fun applyConfigJson(patchJson: String): String
    suspend fun ensureAssetsJson(assetIds: List<String>? = null): String
    suspend fun cancelAssetsJson(jobId: String? = null): String
    suspend fun setVoiceStateJson(action: GatewayVoiceAction): String
    suspend fun setListeningModeJson(mode: GatewayListeningMode): String
    suspend fun startEnrollmentJson(profile: String? = null): String
    suspend fun cancelEnrollmentJson(): String
    suspend fun resetEnrollmentJson(profile: String? = null): String

    override fun close()
}

/**
 * Production [PaceClientGateway] backed by UniFFI 0.33 `uniffi.pace_client_core.PaceClient`.
 */
class RealPaceClientGateway(
    secretKeyHex: String,
    captureSampleRateHz: Int = DEFAULT_CAPTURE_SAMPLE_RATE_HZ,
    useN0Discovery: Boolean = true,
    relayUrl: String? = null,
    rpcTimeoutMs: Long = DEFAULT_RPC_TIMEOUT_MS,
    initialListener: GatewayEventListener? = null,
) : PaceClientGateway {
    private val client: PaceClient = run {
        require(captureSampleRateHz > 0) { "captureSampleRateHz must be positive" }
        require(rpcTimeoutMs > 0L) { "rpcTimeoutMs must be positive" }
        withGatewayErrors {
            PaceClient(
                secretKeyHex = secretKeyHex,
                config = PaceClientConfigFfi(
                    captureSampleRateHz = captureSampleRateHz.toUInt(),
                    useN0Discovery = useN0Discovery,
                    relayUrl = relayUrl,
                    rpcTimeoutMs = rpcTimeoutMs.toULong(),
                ),
                listener = initialListener?.toFfiListener(),
            )
        }
    }

    override fun setListener(listener: GatewayEventListener?) = withGatewayErrors {
        client.setListener(listener?.toFfiListener())
    }

    override fun state(): GatewayConnectionState = withGatewayErrors {
        client.state().toGateway()
    }

    override fun endpointId(): String = withGatewayErrors {
        client.endpointId()
    }

    override fun parsePairingQr(uri: String): GatewayPairingPreview = withGatewayErrors {
        ffiParsePairingQr(uri = uri).toGateway()
    }

    override fun pushCapturePcm16(sampleRateHz: Int, pcm16: List<Short>) {
        require(sampleRateHz > 0) { "sampleRateHz must be positive" }
        withGatewayErrors {
            client.pushCapturePcm16(sampleRateHz.toUInt(), pcm16)
        }
    }

    override fun pollPlaybackPcm16(): List<Short> = withGatewayErrors {
        client.pollPlaybackPcm16()
    }

    override fun setStreamDelayMs(delayMs: Int) = withGatewayErrors {
        client.setStreamDelayMs(delayMs)
    }

    override fun setClientNsActive(active: Boolean) = withGatewayErrors {
        client.setClientNsActive(active)
    }

    override fun setHardwareDspActive(
        aecActive: Boolean,
        agcActive: Boolean,
        nsActive: Boolean,
    ) = withGatewayErrors {
        client.setHardwareDspActive(aecActive, agcActive, nsActive)
    }

    override fun audioStats(): GatewayAudioStats = withGatewayErrors {
        client.audioStats().toGateway()
    }

    override suspend fun pairWithQr(pairingUri: String, deviceName: String): StoredPairedHost =
        withGatewayErrors {
            StoredPairedHost.fromFfi(client.pairWithQr(pairingUri, deviceName))
        }

    override suspend fun connect(host: StoredPairedHost, clientNsActive: Boolean) =
        withGatewayErrors {
            client.connect(host.toFfi(), clientNsActive)
        }

    override suspend fun disconnect() = withGatewayErrors {
        client.disconnect()
    }

    override suspend fun notifyNetworkChanged() = withGatewayErrors {
        client.notifyNetworkChange()
    }

    override suspend fun getSnapshotJson(): String = withGatewayErrors {
        client.getSnapshotJson()
    }

    override suspend fun listDevicesJson(): String = withGatewayErrors {
        client.listDevicesJson()
    }

    override suspend fun revokeDeviceJson(deviceId: String): String = withGatewayErrors {
        client.revokeDeviceJson(deviceId)
    }

    override suspend fun listKeysJson(): String = withGatewayErrors {
        client.listKeysJson()
    }

    override suspend fun setApiKeyJson(
        provider: String,
        apiKey: String,
        validate: Boolean,
    ): String = withGatewayErrors {
        client.setApiKeyJson(provider, apiKey, validate)
    }

    override suspend fun deleteApiKeyJson(provider: String): String = withGatewayErrors {
        client.deleteApiKeyJson(provider)
    }

    override suspend fun getModelsCatalogJson(refreshLive: Boolean): String = withGatewayErrors {
        client.getModelsCatalogJson(refreshLive)
    }

    override suspend fun browseWorkspacesJson(path: String?): String = withGatewayErrors {
        client.browseWorkspacesJson(path)
    }

    override suspend fun applyConfigJson(patchJson: String): String = withGatewayErrors {
        client.applyConfigJson(patchJson)
    }

    override suspend fun ensureAssetsJson(assetIds: List<String>?): String = withGatewayErrors {
        client.ensureAssetsJson(assetIds)
    }

    override suspend fun cancelAssetsJson(jobId: String?): String = withGatewayErrors {
        client.cancelAssetsJson(jobId)
    }

    override suspend fun setVoiceStateJson(action: GatewayVoiceAction): String = withGatewayErrors {
        client.setVoiceStateJson(action.toFfi())
    }

    override suspend fun setListeningModeJson(mode: GatewayListeningMode): String =
        withGatewayErrors {
            client.setListeningModeJson(mode.toFfi())
        }

    override suspend fun startEnrollmentJson(profile: String?): String = withGatewayErrors {
        client.startEnrollmentJson(profile)
    }

    override suspend fun cancelEnrollmentJson(): String = withGatewayErrors {
        client.cancelEnrollmentJson()
    }

    override suspend fun resetEnrollmentJson(profile: String?): String = withGatewayErrors {
        client.resetEnrollmentJson(profile)
    }

    override fun close() {
        runCatching { client.setListener(null) }
        runCatching { client.close() }
    }

    companion object {
        const val DEFAULT_CAPTURE_SAMPLE_RATE_HZ = 48_000
        const val DEFAULT_RPC_TIMEOUT_MS = 15_000L

        fun generateSecretKeyHex(): String = withGatewayErrors { ffiGenerateClientSecretKey() }
    }
}

private inline fun <T> withGatewayErrors(block: () -> T): T = try {
    block()
} catch (e: PaceClientException) {
    throw e.toGatewayException()
}

private fun PaceClientException.toGatewayException(): GatewayException = when (this) {
    is PaceClientException.InvalidInput -> GatewayException.InvalidInput(this.detail, this)
    is PaceClientException.NotConnected -> GatewayException.NotConnected(this)
    is PaceClientException.Revoked -> GatewayException.Revoked(this)
    is PaceClientException.PairingFailed -> GatewayException.PairingFailed(this.detail, this)
    is PaceClientException.AuthFailed -> GatewayException.AuthFailed(this.detail, this)
    is PaceClientException.Timeout ->
        GatewayException.Timeout(this.method, this.timeoutMs.toLong(), this)
    is PaceClientException.Rpc -> GatewayException.Rpc(this.code, this.detail, this)
    is PaceClientException.Transport -> GatewayException.Transport(this.detail, this)
    is PaceClientException.Audio -> GatewayException.Audio(this.detail, this)
    is PaceClientException.Internal -> GatewayException.Internal(this.detail, this)
}

private const val PAIRING_URI_PREFIX = "pace://p1?"

/**
 * Builds a normalized `pace://p1?e=<hostEndpointId>&t=<CODE>` pairing URI from manual
 * inputs, validating non-blank fields, stripping whitespace, uppercasing the manual code,
 * percent-encoding query values, and omitting empty optional parameters.
 */
fun buildManualPairingUri(
    hostEndpointId: String,
    manualCode: String,
    relayUrl: String? = null,
    directAddrs: List<String> = emptyList(),
): String {
    val cleanEndpointId = hostEndpointId.trim()
    require(cleanEndpointId.isNotEmpty()) { "Host endpoint ID must not be blank" }
    require(cleanEndpointId.none { it.isWhitespace() || it.isISOControl() }) {
        "Host endpoint ID must not contain whitespace or control characters"
    }

    val cleanCode = manualCode.filterNot { it.isWhitespace() }.uppercase()
    require(cleanCode.isNotEmpty()) { "Manual pairing code must not be blank" }
    require(cleanCode.none { it.isISOControl() }) {
        "Manual pairing code must not contain control characters"
    }

    val params = mutableListOf(
        "e=${percentEncodeQueryValue(cleanEndpointId)}",
        "t=${percentEncodeQueryValue(cleanCode)}",
    )

    val cleanRelay = relayUrl?.trim().orEmpty()
    if (cleanRelay.isNotEmpty()) {
        require(cleanRelay.none { it.isWhitespace() || it.isISOControl() }) {
            "Relay URL must not contain whitespace or control characters"
        }
        params += "r=${percentEncodeQueryValue(cleanRelay)}"
    }

    for (rawAddr in directAddrs) {
        val cleanAddr = rawAddr.trim()
        if (cleanAddr.isEmpty()) continue
        require(cleanAddr.none { it.isWhitespace() || it.isISOControl() }) {
            "Direct address must not contain whitespace or control characters"
        }
        params += "a=${percentEncodeQueryValue(cleanAddr)}"
    }

    return PAIRING_URI_PREFIX + params.joinToString("&")
}

/**
 * Accepts either a full `pace://p1?...` QR URI OR a (`hostEndpointId`, `manualCode`) pair
 * and returns a normalized `pace://p1?...` pairing URI.
 */
fun parseManualOrQrInput(
    rawUriOrHostId: String,
    manualCode: String? = null,
): String {
    val trimmed = rawUriOrHostId.trim()
    require(trimmed.isNotEmpty()) { "Pairing URI or host endpoint ID must not be blank" }

    if (trimmed.startsWith("pace://", ignoreCase = true)) {
        require(trimmed.startsWith(PAIRING_URI_PREFIX, ignoreCase = true)) {
            "Pairing URI must start with '$PAIRING_URI_PREFIX'"
        }
        val query = trimmed.substring(PAIRING_URI_PREFIX.length)
        require(query.isNotEmpty()) { "Pairing URI query must not be empty" }
        require(query.none { it.isWhitespace() || it.isISOControl() }) {
            "Pairing URI must not contain whitespace or control characters"
        }
        return PAIRING_URI_PREFIX + query
    }

    return buildManualPairingUri(
        hostEndpointId = trimmed,
        manualCode = manualCode.orEmpty(),
    )
}

private fun percentEncodeQueryValue(value: String): String {
    val bytes = value.toByteArray(Charsets.UTF_8)
    val sb = StringBuilder(bytes.size)
    for (byte in bytes) {
        val b = byte.toInt() and 0xFF
        val isUnreserved = (b in 'A'.code..'Z'.code) ||
            (b in 'a'.code..'z'.code) ||
            (b in '0'.code..'9'.code) ||
            b == '-'.code || b == '.'.code || b == '_'.code || b == '~'.code
        if (isUnreserved) {
            sb.append(b.toChar())
        } else {
            sb.append('%')
            sb.append(HEX_DIGITS[b ushr 4])
            sb.append(HEX_DIGITS[b and 0x0F])
        }
    }
    return sb.toString()
}

private val HEX_DIGITS = charArrayOf(
    '0', '1', '2', '3', '4', '5', '6', '7',
    '8', '9', 'A', 'B', 'C', 'D', 'E', 'F',
)

private fun GatewayEventListener.toFfiListener(): PaceEventListener =
    object : PaceEventListener {
        override fun onConnectionStateChanged(state: ConnectionStateFfi) {
            runCatching { this@toFfiListener.onConnectionStateChanged(state.toGateway()) }
        }

        override fun onEventJson(eventName: String, dataJson: String) {
            runCatching { this@toFfiListener.onEventJson(eventName, dataJson) }
        }

        override fun onError(message: String) {
            runCatching { this@toFfiListener.onError(message) }
        }
    }

private fun ConnectionStateFfi.toGateway(): GatewayConnectionState = when (this) {
    ConnectionStateFfi.DISCONNECTED -> GatewayConnectionState.DISCONNECTED
    ConnectionStateFfi.CONNECTING -> GatewayConnectionState.CONNECTING
    ConnectionStateFfi.PAIRING -> GatewayConnectionState.PAIRING
    ConnectionStateFfi.CONNECTED -> GatewayConnectionState.CONNECTED
    ConnectionStateFfi.REVOKED -> GatewayConnectionState.REVOKED
}

private fun GatewayVoiceAction.toFfi(): VoiceActionFfi = when (this) {
    GatewayVoiceAction.LISTEN -> VoiceActionFfi.LISTEN
    GatewayVoiceAction.STANDBY -> VoiceActionFfi.STANDBY
    GatewayVoiceAction.MUTE -> VoiceActionFfi.MUTE
    GatewayVoiceAction.UNMUTE -> VoiceActionFfi.UNMUTE
    GatewayVoiceAction.BARGE_IN_STOP -> VoiceActionFfi.BARGE_IN_STOP
}

private fun GatewayListeningMode.toFfi(): ListeningModeFfi = when (this) {
    GatewayListeningMode.VOICEPRINT_SMART -> ListeningModeFfi.VOICEPRINT_SMART
    GatewayListeningMode.WAKE_WINDOW -> ListeningModeFfi.WAKE_WINDOW
    GatewayListeningMode.OPEN_FILTERED -> ListeningModeFfi.OPEN_FILTERED
}

private fun PairingPreview.toGateway(): GatewayPairingPreview = GatewayPairingPreview(
    hostEndpointId = hostEndpointId,
    relayUrl = relayUrl,
    directAddrs = directAddrs,
    isManualCode = isManualCode,
)

private fun AudioStatsFfi.toGateway(): GatewayAudioStats = GatewayAudioStats(
    jitterMs = jitterMs,
    targetDelayMs = targetDelayMs.toInt(),
    bufferedFrames = bufferedFrames.toInt(),
    packetsReceived = packetsReceived.toLong(),
    packetsLost = packetsLost.toLong(),
    packetsDroppedLate = packetsDroppedLate.toLong(),
    packetsDroppedOverflow = packetsDroppedOverflow.toLong(),
    plcFrames = plcFrames.toLong(),
    fecRecovered = fecRecovered.toLong(),
    uplinkFramesSent = uplinkFramesSent.toLong(),
    downlinkFramesReceived = downlinkFramesReceived.toLong(),
    clientNsActive = clientNsActive,
    softwareAecActive = softwareAecActive,
    softwareAgcActive = softwareAgcActive,
    softwareNsActive = softwareNsActive,
    streamDelayMs = streamDelayMs,
    captureSampleRateHz = captureSampleRateHz.toInt(),
)
