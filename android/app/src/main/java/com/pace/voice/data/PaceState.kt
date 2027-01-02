package com.pace.voice.data

import kotlinx.serialization.decodeFromString
import kotlinx.serialization.json.JsonObject

enum class AppRoute {
    PAIR,
    SETUP_KEYS,
    WALK,
}

enum class CallSessionState {
    IDLE,
    JOINING,
    ACTIVE,
    RECONNECTING,
}

enum class SheetTab {
    AUDIO,
    SETTINGS,
}

enum class ModelCategory {
    AGENT,
    SPEECH,
    VOICE,
}

enum class VoicePhase {
    LISTENING,
    ACTIVE,
    SPEAKING,
    THINKING,
    MUTED,
    STANDBY,
    ENROLLING,
    CONNECTING,
    SETUP_NEEDED,
    REVOKED,
    DISCONNECTED,
}

enum class AudioRoute {
    BUDS,
    SPEAKER,
    PHONE,
}

enum class TurnRole {
    USER,
    ASSISTANT,
    STATUS,
}

data class ConversationTurn(
    val id: String,
    val role: TurnRole,
    val authorHandle: String,
    val text: String,
    val timestampMs: Long,
    val isFinal: Boolean,
    val statusOk: Boolean = false,
)

data class AcousticTapeState(
    val samplesDb: List<Float> = List(DEFAULT_SAMPLE_COUNT) { MIN_DB },
    val gateDb: Float = -24f,
    val currentDb: Float = -60f,
    val peakActive: Boolean = false,
) {
    fun pushSample(db: Float): AcousticTapeState {
        val clamped = db.coerceIn(MIN_DB, MAX_DB)
        val capacity = samplesDb.size.coerceAtLeast(1)
        val nextSamples = ArrayList<Float>(capacity)
        if (samplesDb.size >= capacity) {
            nextSamples.addAll(samplesDb.subList(samplesDb.size - capacity + 1, samplesDb.size))
        } else {
            nextSamples.addAll(samplesDb)
        }
        nextSamples.add(clamped)
        return copy(
            samplesDb = nextSamples,
            currentDb = clamped,
            peakActive = clamped >= gateDb,
        )
    }

    companion object {
        const val DEFAULT_SAMPLE_COUNT = 44
        const val MIN_DB = -60f
        const val MAX_DB = 0f
    }
}

data class AssetDownloadState(
    val jobId: String,
    val assetId: String,
    val assetIndex: Int,
    val assetCount: Int,
    val stage: String,
    val bytesDone: Long,
    val bytesTotal: Long?,
    val error: String? = null,
) {
    val progressFraction: Float?
        get() = when {
            bytesTotal != null && bytesTotal > 0L ->
                (bytesDone.toFloat() / bytesTotal.toFloat()).coerceIn(0f, 1f)
            assetCount > 0 ->
                (assetIndex.toFloat() / assetCount.toFloat()).coerceIn(0f, 1f)
            else -> null
        }
}

data class EnrollmentUiState(
    val active: Boolean = false,
    val status: String = "",
    val clipIndex: Int = 0,
    val targetClips: Int = 5,
    val message: String? = null,
)

data class NoticeBanner(
    val title: String,
    val body: String,
    val timestampMs: Long = 0L,
)

data class PaceUiState(
    val route: AppRoute = AppRoute.PAIR,
    val callSession: CallSessionState = CallSessionState.IDLE,
    val connectionState: GatewayConnectionState = GatewayConnectionState.DISCONNECTED,
    val pairedHost: StoredPairedHost? = null,
    val hostName: String = "",
    val hostVersion: String = "",
    val hostArch: String = "",
    val hostCpuAvx2: Boolean = false,
    val onboardingComplete: Boolean = false,
    val setupPending: Boolean = false,
    val activeConfig: ActiveConfigDto = ActiveConfigDto(),
    val keys: List<ApiKeyStatusDto> = emptyList(),
    val voiceprint: VoiceprintSummaryDto = VoiceprintSummaryDto(),
    val assets: JsonObject = JsonObject(emptyMap()),
    val harnesses: List<HarnessStatusDto> = emptyList(),
    val catalog: ModelsCatalogDto? = null,
    val devices: List<PairedDeviceDto> = emptyList(),
    val workspaceBrowser: WorkspacesBrowseResponseDto? = null,
    val voicePhase: VoicePhase = VoicePhase.DISCONNECTED,
    val listeningMode: String = "voiceprint-smart",
    val effectiveListeningMode: String = "voiceprint-smart",
    val muted: Boolean = false,
    val windowRemainingMs: Long? = null,
    val audioRoute: AudioRoute = AudioRoute.PHONE,
    val clientNsActive: Boolean = false,
    val acousticTape: AcousticTapeState = AcousticTapeState(),
    val turns: List<ConversationTurn> = emptyList(),
    val assetDownload: AssetDownloadState? = null,
    val enrollment: EnrollmentUiState = EnrollmentUiState(),
    val activeSheetTab: SheetTab = SheetTab.AUDIO,
    val activeModelCategory: ModelCategory = ModelCategory.AGENT,
    val audioStats: GatewayAudioStats = GatewayAudioStats(),
    val rttMs: Int? = null,
    val notice: NoticeBanner? = null,
    val lastError: String? = null,
    val isBusy: Boolean = false,
    val isInitialized: Boolean = false,
) {
    val isConnected: Boolean
        get() = connectionState == GatewayConnectionState.CONNECTED

    val isInCall: Boolean
        get() = callSession != CallSessionState.IDLE

    val isCallActive: Boolean
        get() = callSession == CallSessionState.ACTIVE

    val isRevoked: Boolean
        get() = connectionState == GatewayConnectionState.REVOKED || voicePhase == VoicePhase.REVOKED

    val jitterMs: Double
        get() = audioStats.jitterMs

    val lossPercent: Double
        get() {
            val total = audioStats.packetsReceived + audioStats.packetsLost
            if (total <= 0L) return 0.0
            return (audioStats.packetsLost.toDouble() * 100.0) / total.toDouble()
        }

    val opusBitrateLabel: String
        get() = "Opus 28k"

    val denoiserLabel: String
        get() = when {
            clientNsActive -> "Client NS"
            activeConfig.audio.hostDenoiser.equals("gtcrn", ignoreCase = true) -> "GTCRN"
            else -> "Off"
        }

    val activeModelSlug: String
        get() {
            val rawModel = activeConfig.coordinator.model?.trim().orEmpty()
            if (rawModel.isEmpty()) {
                return activeConfig.coordinator.harness.ifBlank { "pace" }
            }
            val tail = rawModel.substringAfterLast('/').trim()
            val strippedClaude = if (tail.startsWith("claude-", ignoreCase = true)) {
                val remainder = tail.substring("claude-".length)
                if (
                    remainder.startsWith("sonnet", ignoreCase = true) ||
                    remainder.startsWith("opus", ignoreCase = true) ||
                    remainder.startsWith("haiku", ignoreCase = true)
                ) {
                    remainder
                } else {
                    tail
                }
            } else {
                tail
            }
            return strippedClaude.ifBlank { activeConfig.coordinator.harness.ifBlank { "pace" } }
        }

    val shortWorkspaceName: String
        get() {
            val raw = activeConfig.coordinator.workspaceDir?.trim().orEmpty()
            if (raw.isEmpty()) return ""
            val segments = raw.replace('\\', '/')
                .trimEnd('/')
                .split('/')
                .filter { it.isNotEmpty() }
            return when {
                segments.isEmpty() -> ""
                segments.size == 1 -> segments.first()
                else -> "${segments[segments.size - 2]}/${segments.last()}"
            }
        }

    val hasAnyConfiguredKey: Boolean
        get() = keys.any { it.configured }

    val isVoiceprintEnrolled: Boolean
        get() = voiceprint.enrolled
}

private const val MAX_TRANSCRIPT_TURNS = 200

/**
 * Single source of truth mapping the host's `audio.host_denoiser` setting to client-side NS state
 * so the Android client and host can never silently desync into zero noise suppression.
 */
fun clientNsActiveForHostDenoiser(hostDenoiser: String): Boolean =
    hostDenoiser.trim().equals("off", ignoreCase = true)

/**
 * Pure reducer for connection state transitions emitted by the gateway.
 */
fun reduceConnectionState(
    state: PaceUiState,
    connectionState: GatewayConnectionState,
): PaceUiState {
    val nextPhase = when (connectionState) {
        GatewayConnectionState.CONNECTING,
        GatewayConnectionState.PAIRING,
        -> VoicePhase.CONNECTING
        GatewayConnectionState.REVOKED -> VoicePhase.REVOKED
        GatewayConnectionState.DISCONNECTED -> VoicePhase.DISCONNECTED
        GatewayConnectionState.CONNECTED -> when (state.voicePhase) {
            VoicePhase.DISCONNECTED,
            VoicePhase.CONNECTING,
            VoicePhase.REVOKED,
            -> when {
                state.setupPending -> VoicePhase.SETUP_NEEDED
                state.muted -> VoicePhase.MUTED
                else -> VoicePhase.STANDBY
            }
            else -> state.voicePhase
        }
    }
    return state.copy(
        callSession = if (connectionState == GatewayConnectionState.REVOKED) {
            CallSessionState.IDLE
        } else {
            state.callSession
        },
        connectionState = connectionState,
        voicePhase = nextPhase,
    )
}

/**
 * Pure reducer applying a decoded `host.get_snapshot` payload onto [PaceUiState].
 */
fun reduceHostSnapshot(
    state: PaceUiState,
    snapshot: HostSnapshotDto,
): PaceUiState {
    val configuredMode = snapshot.activeConfig.listening.mode.ifBlank { state.listeningMode }
    val nextEffectiveMode = if (
        state.effectiveListeningMode.isBlank() ||
        state.listeningMode != configuredMode
    ) {
        configuredMode
    } else {
        state.effectiveListeningMode
    }

    val nextPhase = when {
        state.connectionState == GatewayConnectionState.REVOKED -> VoicePhase.REVOKED
        snapshot.setupPending -> VoicePhase.SETUP_NEEDED
        state.voicePhase == VoicePhase.SETUP_NEEDED ||
            state.voicePhase == VoicePhase.CONNECTING ||
            state.voicePhase == VoicePhase.DISCONNECTED ->
            if (state.muted) VoicePhase.MUTED else VoicePhase.STANDBY
        else -> state.voicePhase
    }

    val nextRoute = when {
        snapshot.setupPending && !snapshot.onboardingComplete -> AppRoute.SETUP_KEYS
        state.route == AppRoute.PAIR -> AppRoute.WALK
        state.route == AppRoute.SETUP_KEYS && !snapshot.setupPending && snapshot.onboardingComplete ->
            AppRoute.WALK
        else -> state.route
    }

    return state.copy(
        route = nextRoute,
        hostName = snapshot.hostName.ifBlank { state.hostName },
        hostVersion = snapshot.version,
        hostArch = snapshot.arch,
        hostCpuAvx2 = snapshot.cpuAvx2,
        onboardingComplete = snapshot.onboardingComplete,
        setupPending = snapshot.setupPending,
        activeConfig = snapshot.activeConfig,
        keys = snapshot.keys,
        voiceprint = snapshot.voiceprint,
        assets = snapshot.assets,
        harnesses = snapshot.harnesses,
        listeningMode = configuredMode,
        effectiveListeningMode = nextEffectiveMode,
        clientNsActive = clientNsActiveForHostDenoiser(snapshot.activeConfig.audio.hostDenoiser),
        voicePhase = nextPhase,
    )
}

/**
 * Pure reducer storing the latest decoded `models.catalog` payload.
 */
fun reduceModelsCatalog(
    state: PaceUiState,
    catalog: ModelsCatalogDto,
): PaceUiState = state.copy(catalog = catalog)

/**
 * Pure reducer handling all host push events delivered via `onEventJson(eventName, dataJson)`.
 * Malformed payloads or unknown event names leave [state] unchanged.
 */
fun reduceEventJson(
    state: PaceUiState,
    eventName: String,
    dataJson: String,
    nowMs: Long = System.currentTimeMillis(),
): PaceUiState = when (eventName) {
    "voice.state" -> {
        val ev = decodeOrNull<VoiceStateEventDto>(dataJson) ?: return state
        reduceVoiceStateEvent(state, ev)
    }

    "voice.transcript" -> {
        val ev = decodeOrNull<VoiceTranscriptEventDto>(dataJson) ?: return state
        reduceTranscriptEvent(state, ev, nowMs)
    }

    "voice.enroll.progress" -> {
        val ev = decodeOrNull<VoiceEnrollProgressEventDto>(dataJson) ?: return state
        reduceEnrollProgressEvent(state, ev)
    }

    "voice.voiceprint.updated" -> {
        val ev = decodeOrNull<VoiceVoiceprintUpdatedEventDto>(dataJson) ?: return state
        val nextProfiles = ev.profiles ?: run {
            val remainingSet = ev.remainingProfiles.toSet()
            state.voiceprint.profiles.filter { it.name in remainingSet }
        }
        state.copy(
            voiceprint = state.voiceprint.copy(
                enrolled = ev.enrolled,
                activeProfile = if (ev.enrolled) (ev.activeProfile ?: state.voiceprint.activeProfile) else null,
                profiles = nextProfiles,
            ),
        )
    }

    "assets.progress" -> {
        val ev = decodeOrNull<AssetsProgressEventDto>(dataJson) ?: return state
        reduceAssetsProgressEvent(state, ev)
    }

    "config.updated" -> {
        val ev = decodeOrNull<ConfigUpdatedEventDto>(dataJson) ?: return state
        val newMode = ev.activeConfig.listening.mode.ifBlank { state.listeningMode }
        state.copy(
            activeConfig = ev.activeConfig,
            listeningMode = newMode,
            clientNsActive = clientNsActiveForHostDenoiser(ev.activeConfig.audio.hostDenoiser),
        )
    }

    "keys.updated" -> {
        val ev = decodeOrNull<KeysUpdatedEventDto>(dataJson) ?: return state
        reduceKeysUpdatedEvent(state, ev, nowMs)
    }

    "devices.revoked" -> {
        val ev = decodeOrNull<DevicesRevokedEventDto>(dataJson) ?: return state
        reduceDevicesRevokedEvent(state, ev)
    }

    "notice" -> {
        val ev = decodeOrNull<NoticeEventDto>(dataJson) ?: return state
        state.copy(
            notice = NoticeBanner(
                title = ev.title,
                body = ev.body,
                timestampMs = nowMs,
            ),
        )
    }

    else -> state
}

private inline fun <reified T> decodeOrNull(json: String): T? =
    runCatching { PaceJson.decodeFromString<T>(json) }.getOrNull()

private fun reduceVoiceStateEvent(
    state: PaceUiState,
    ev: VoiceStateEventDto,
): PaceUiState {
    val phase = if (ev.muted) {
        VoicePhase.MUTED
    } else {
        when (ev.listeningState.trim().lowercase()) {
            "muted" -> VoicePhase.MUTED
            "enrolling" -> VoicePhase.ENROLLING
            "speaking" -> VoicePhase.SPEAKING
            "thinking" -> VoicePhase.THINKING
            "listening" -> VoicePhase.LISTENING
            "active" -> VoicePhase.ACTIVE
            "standby", "soft_muted" -> VoicePhase.STANDBY
            else -> state.voicePhase
        }
    }
    return state.copy(
        voicePhase = phase,
        listeningMode = ev.mode.ifBlank { state.listeningMode },
        effectiveListeningMode = ev.effectiveMode.ifBlank { state.effectiveListeningMode },
        muted = ev.muted,
        windowRemainingMs = ev.windowRemainingMs,
        setupPending = false,
    )
}

private fun reduceTranscriptEvent(
    state: PaceUiState,
    ev: VoiceTranscriptEventDto,
    nowMs: Long,
): PaceUiState {
    val cleanText = ev.text.trim()
    if (cleanText.isEmpty()) return state
    if (ev.ddsdDecision.equals("ignore", ignoreCase = true)) return state

    val role = when (ev.role.trim().lowercase()) {
        "user" -> TurnRole.USER
        "assistant" -> TurnRole.ASSISTANT
        else -> TurnRole.STATUS
    }
    val handle = when (role) {
        TurnRole.USER -> "@voice"
        TurnRole.ASSISTANT -> "@${state.activeModelSlug.ifBlank { "pace" }}"
        TurnRole.STATUS -> "@pace"
    }
    val statusOk = role == TurnRole.STATUS &&
        !cleanText.contains("error", ignoreCase = true) &&
        !cleanText.contains("fail", ignoreCase = true) &&
        !cleanText.contains("cancel", ignoreCase = true)

    val turns = state.turns.toMutableList()
    if (ev.turnId > 0L) {
        val turnKey = "${role.name.lowercase()}:${ev.turnId}"
        val existingIdx = turns.indexOfLast { it.id == turnKey }
        if (existingIdx >= 0) {
            val existing = turns[existingIdx]
            turns[existingIdx] = existing.copy(
                authorHandle = handle,
                text = cleanText,
                isFinal = ev.isFinal,
                statusOk = statusOk,
            )
        } else {
            turns.add(
                ConversationTurn(
                    id = turnKey,
                    role = role,
                    authorHandle = handle,
                    text = cleanText,
                    timestampMs = nowMs,
                    isFinal = ev.isFinal,
                    statusOk = statusOk,
                ),
            )
        }
    } else {
        val lastIdx = turns.lastIndex
        if (lastIdx >= 0 && turns[lastIdx].role == role && !turns[lastIdx].isFinal) {
            val existing = turns[lastIdx]
            turns[lastIdx] = existing.copy(
                authorHandle = handle,
                text = cleanText,
                isFinal = ev.isFinal,
                statusOk = statusOk,
            )
        } else {
            val uniqueId = "${role.name.lowercase()}:0:$nowMs:${turns.size}"
            turns.add(
                ConversationTurn(
                    id = uniqueId,
                    role = role,
                    authorHandle = handle,
                    text = cleanText,
                    timestampMs = nowMs,
                    isFinal = ev.isFinal,
                    statusOk = statusOk,
                ),
            )
        }
    }

    val boundedTurns = if (turns.size > MAX_TRANSCRIPT_TURNS) {
        turns.subList(turns.size - MAX_TRANSCRIPT_TURNS, turns.size).toList()
    } else {
        turns.toList()
    }
    return state.copy(turns = boundedTurns)
}

private fun reduceEnrollProgressEvent(
    state: PaceUiState,
    ev: VoiceEnrollProgressEventDto,
): PaceUiState {
    val normalizedStatus = ev.status.trim().lowercase()
    val isTerminal = normalizedStatus == "completed" ||
        normalizedStatus == "cancelled" ||
        normalizedStatus == "failed"
    val isActive = !isTerminal

    val nextVoiceprint = if (normalizedStatus == "completed") {
        state.voiceprint.copy(enrolled = true)
    } else {
        state.voiceprint
    }

    val nextPhase = when {
        isActive -> VoicePhase.ENROLLING
        normalizedStatus == "completed" && state.voicePhase == VoicePhase.ENROLLING ->
            if (state.muted) VoicePhase.MUTED else VoicePhase.ACTIVE
        isTerminal && state.voicePhase == VoicePhase.ENROLLING ->
            if (state.muted) VoicePhase.MUTED else VoicePhase.STANDBY
        else -> state.voicePhase
    }

    val nextMuted = if (isActive) false else state.muted

    return state.copy(
        voicePhase = nextPhase,
        muted = nextMuted,
        voiceprint = nextVoiceprint,
        enrollment = EnrollmentUiState(
            active = isActive,
            status = ev.status,
            clipIndex = ev.clipIndex,
            targetClips = ev.targetClips,
            message = ev.message.ifBlank { null },
        ),
    )
}

private fun reduceAssetsProgressEvent(
    state: PaceUiState,
    ev: AssetsProgressEventDto,
): PaceUiState {
    val activeJobId = state.assetDownload?.jobId
    val stageLower = ev.stage.trim().lowercase()
    val isTerminalFailureOrCancel = stageLower == "cancelled" || stageLower == "error"
    if (
        isTerminalFailureOrCancel &&
        !activeJobId.isNullOrBlank() &&
        ev.jobId.isNotBlank() &&
        ev.jobId != activeJobId
    ) {
        return state
    }

    val nextAssets = ev.assets ?: state.assets
    val nextDownload = if (stageLower == "completed" || stageLower == "cancelled") {
        null
    } else {
        AssetDownloadState(
            jobId = ev.jobId,
            assetId = ev.assetId,
            assetIndex = ev.assetIndex,
            assetCount = ev.assetCount,
            stage = ev.stage,
            bytesDone = ev.bytesDone,
            bytesTotal = ev.bytesTotal,
            error = ev.error,
        )
    }
    return state.copy(
        assets = nextAssets,
        assetDownload = nextDownload,
    )
}

private fun reduceKeysUpdatedEvent(
    state: PaceUiState,
    ev: KeysUpdatedEventDto,
    nowMs: Long,
): PaceUiState {
    val updatedKeys = state.keys.toMutableList()
    val existingIdx = updatedKeys.indexOfFirst { it.provider.equals(ev.provider, ignoreCase = true) }
    val existing = if (existingIdx >= 0) updatedKeys[existingIdx] else null

    val validatedAt = when {
        !ev.configured -> null
        ev.validationStatus.equals("verified", ignoreCase = true) -> nowMs / 1000L
        else -> existing?.validatedAtUnix
    }
    val nextEntry = ApiKeyStatusDto(
        provider = existing?.provider ?: ev.provider,
        envKey = ev.envKey.ifBlank { existing?.envKey.orEmpty() },
        configured = ev.configured,
        source = if (ev.configured) {
            existing?.source?.takeUnless { it == "none" } ?: "secrets_file"
        } else {
            "none"
        },
        maskedHint = if (ev.configured) ev.maskedHint else null,
        validatedAtUnix = validatedAt,
    )
    if (existingIdx >= 0) {
        updatedKeys[existingIdx] = nextEntry
    } else {
        updatedKeys.add(nextEntry)
    }

    val updatedCatalog = state.catalog?.let { cat ->
        val envKey = nextEntry.envKey
        if (envKey.isBlank()) {
            cat
        } else {
            cat.copy(
                stt = cat.stt.map { item ->
                    if (item.requiresKey == envKey) item.copy(keyConfigured = ev.configured) else item
                },
                tts = cat.tts.map { item ->
                    if (item.requiresKey == envKey) item.copy(keyConfigured = ev.configured) else item
                },
                ddsd = cat.ddsd.map { item ->
                    if (item.requiresKey == envKey) item.copy(keyConfigured = ev.configured) else item
                },
            )
        }
    }

    return state.copy(
        keys = updatedKeys,
        catalog = updatedCatalog,
    )
}

private fun reduceDevicesRevokedEvent(
    state: PaceUiState,
    ev: DevicesRevokedEventDto,
): PaceUiState {
    val remainingDevices = state.devices.filterNot { it.deviceId == ev.deviceId }
    val isCurrentDeviceRevoked = state.pairedHost?.deviceId == ev.deviceId ||
        state.devices.any { it.deviceId == ev.deviceId && it.isCurrent }

    return if (isCurrentDeviceRevoked) {
        state.copy(
            devices = remainingDevices,
            callSession = CallSessionState.IDLE,
            connectionState = GatewayConnectionState.REVOKED,
            voicePhase = VoicePhase.REVOKED,
        )
    } else {
        state.copy(devices = remainingDevices)
    }
}
