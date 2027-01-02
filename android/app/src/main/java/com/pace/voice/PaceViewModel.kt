package com.pace.voice

import android.content.Context
import android.os.Build
import androidx.lifecycle.ViewModel
import androidx.lifecycle.ViewModelProvider
import androidx.lifecycle.viewModelScope
import com.pace.voice.data.AcousticTapeState
import com.pace.voice.data.ActiveConfigDto
import com.pace.voice.data.AgentHarnessCatalogDto
import com.pace.voice.data.AgentModelOptionDto
import com.pace.voice.data.AndroidKeystoreVault
import com.pace.voice.data.ApiKeyStatusDto
import com.pace.voice.data.AppRoute
import com.pace.voice.data.AssetDownloadState
import com.pace.voice.data.AssetsEnsureResponseDto
import com.pace.voice.data.AudioConfigDto
import com.pace.voice.data.AudioRoute
import com.pace.voice.data.CallSessionState
import com.pace.voice.data.ConfigApplyResponseDto
import com.pace.voice.data.ConversationTurn
import com.pace.voice.data.CoordinatorConfigDto
import com.pace.voice.data.DdsdConfigDto
import com.pace.voice.data.DdsdModelEntryDto
import com.pace.voice.data.DevicesListResponseDto
import com.pace.voice.data.EnrollmentUiState
import com.pace.voice.data.GatewayAudioStats
import com.pace.voice.data.GatewayConnectionState
import com.pace.voice.data.GatewayEventListener
import com.pace.voice.data.GatewayException
import com.pace.voice.data.GatewayListeningMode
import com.pace.voice.data.GatewayVoiceAction
import com.pace.voice.data.HarnessStatusDto
import com.pace.voice.data.HostSnapshotDto
import com.pace.voice.data.KeysDeleteResponseDto
import com.pace.voice.data.KeysSetResponseDto
import com.pace.voice.data.ListeningConfigDto
import com.pace.voice.data.ModelCategory
import com.pace.voice.data.ModelsCatalogDto
import com.pace.voice.data.PaceClientGateway
import com.pace.voice.data.PaceJson
import com.pace.voice.data.PaceUiState
import com.pace.voice.data.PaceVault
import com.pace.voice.data.PairedDeviceDto
import com.pace.voice.data.RealPaceClientGateway
import com.pace.voice.data.SheetTab
import com.pace.voice.data.SpeechConfigDto
import com.pace.voice.data.StoredPairedHost
import com.pace.voice.data.SttConfigDto
import com.pace.voice.data.SttModelEntryDto
import com.pace.voice.data.TtsConfigDto
import com.pace.voice.data.TtsModelEntryDto
import com.pace.voice.data.TurnRole
import com.pace.voice.data.VoicePhase
import com.pace.voice.data.VoiceprintProfileDto
import com.pace.voice.data.VoiceprintSummaryDto
import com.pace.voice.data.WorkspaceEntryDto
import com.pace.voice.data.WorkspacesBrowseResponseDto
import com.pace.voice.data.clientNsActiveForHostDenoiser
import com.pace.voice.data.parseManualOrQrInput
import com.pace.voice.data.reduceConnectionState
import com.pace.voice.data.reduceEventJson
import com.pace.voice.data.reduceHostSnapshot
import com.pace.voice.data.reduceModelsCatalog
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicLong
import java.util.concurrent.atomic.AtomicReference
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineDispatcher
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import kotlinx.serialization.decodeFromString
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.put

/**
 * Primary ViewModel coordinating [PaceVault], [PaceClientGateway], and [PaceUiState]
 * across pairing, API key onboarding, live walk voice controls, model/workspace/audio
 * configuration, voiceprint enrollment, paired device management, and debug preview fixtures.
 */
class PaceViewModel(
    private val vault: PaceVault,
    private val gatewayFactory: (secretKeyHex: String, listener: GatewayEventListener) -> PaceClientGateway,
    private val secretKeyGenerator: () -> String,
    private val deviceNameProvider: () -> String = { "Android" },
    private val clockMs: () -> Long = { System.currentTimeMillis() },
    private val ioDispatcher: CoroutineDispatcher = Dispatchers.IO,
    private val statsPollIntervalMs: Long = 1_000L,
    private val reconnectBackoffMs: List<Long> = DEFAULT_RECONNECT_BACKOFF_MS,
) : ViewModel() {

    private val _uiState = MutableStateFlow(PaceUiState())
    val uiState: StateFlow<PaceUiState> = _uiState.asStateFlow()

    private val _isSheetOpen = MutableStateFlow(false)
    val isSheetOpen: StateFlow<Boolean> = _isSheetOpen.asStateFlow()

    private val _keyStatusFeedback = MutableStateFlow<Map<String, String>>(emptyMap())
    val keyStatusFeedback: StateFlow<Map<String, String>> = _keyStatusFeedback.asStateFlow()

    private val _savingProvider = MutableStateFlow<String?>(null)
    val savingProvider: StateFlow<String?> = _savingProvider.asStateFlow()

    private val _pairingError = MutableStateFlow<String?>(null)
    val pairingError: StateFlow<String?> = _pairingError.asStateFlow()

    private val _isPairing = MutableStateFlow(false)
    val isPairing: StateFlow<Boolean> = _isPairing.asStateFlow()

    private val _activeGateway = MutableStateFlow<PaceClientGateway?>(null)
    val activeGateway: StateFlow<PaceClientGateway?> = _activeGateway.asStateFlow()

    private val connectionMutex = Mutex()
    private val gatewayGeneration = AtomicLong(0L)
    private val cleared = AtomicBoolean(false)
    private val pairingInProgress = AtomicBoolean(false)
    private val uiForeground = AtomicBoolean(true)
    private val activeConnectJob = AtomicReference<Job?>(null)
    private val reconnectJob = AtomicReference<Job?>(null)
    private val pendingNoiseSuppressionSync = AtomicReference<Boolean?>(null)

    private val gatewayRef = AtomicReference<PaceClientGateway?>(null)
    private val gateway: PaceClientGateway?
        get() = gatewayRef.get()

    private var initialized = false
    private var cachedSecretKeyHex: String? = null
    private val statsPollJob = AtomicReference<Job?>(null)
    private var phaseBeforeMute: VoicePhase? = null

    // -----------------------------------------------------------------------
    // Lifecycle, pairing, and connection management
    // -----------------------------------------------------------------------

    fun initialize() {
        if (initialized || cleared.get() || pairingInProgress.get()) return
        initialized = true
        viewModelScope.launch {
            connectionMutex.withLock {
                if (
                    cleared.get() ||
                    pairingInProgress.get() ||
                    gateway != null ||
                    _uiState.value.connectionState != GatewayConnectionState.DISCONNECTED
                ) {
                    if (!cleared.get()) {
                        _uiState.update { it.copy(isInitialized = true) }
                    }
                    return@withLock
                }
                try {
                    val clientNs = withContext(ioDispatcher) { vault.loadClientNsActive() }
                    ensureSecretKeyLocked()
                    val savedHost = withContext(ioDispatcher) { vault.loadPairedHost() }

                    if (savedHost != null) {
                        _uiState.update {
                            it.copy(
                                route = AppRoute.WALK,
                                callSession = CallSessionState.IDLE,
                                connectionState = GatewayConnectionState.DISCONNECTED,
                                voicePhase = VoicePhase.DISCONNECTED,
                                pairedHost = savedHost,
                                hostName = savedHost.hostName,
                                clientNsActive = clientNs,
                                lastError = null,
                                isInitialized = true,
                            )
                        }
                    } else {
                        _uiState.update {
                            it.copy(
                                route = AppRoute.PAIR,
                                callSession = CallSessionState.IDLE,
                                connectionState = GatewayConnectionState.DISCONNECTED,
                                voicePhase = VoicePhase.DISCONNECTED,
                                pairedHost = null,
                                clientNsActive = clientNs,
                                isInitialized = true,
                            )
                        }
                    }
                } catch (ce: CancellationException) {
                    throw ce
                } catch (e: Exception) {
                    if (!cleared.get()) {
                        _uiState.update {
                            it.copy(
                                route = AppRoute.PAIR,
                                callSession = CallSessionState.IDLE,
                                connectionState = GatewayConnectionState.DISCONNECTED,
                                voicePhase = VoicePhase.DISCONNECTED,
                                pairedHost = null,
                                lastError = e.message?.takeIf { msg -> msg.isNotBlank() }
                                    ?: "Failed to load saved pairing.",
                                isInitialized = true,
                            )
                        }
                    }
                }
            }
        }
    }

    fun pairWithInput(rawUriOrHostId: String, manualCode: String? = null) {
        if (cleared.get()) return
        if (!pairingInProgress.compareAndSet(false, true)) return
        initialized = true
        cancelActiveConnect()
        cancelAutoReconnect()
        _isPairing.value = true
        _pairingError.value = null
        _uiState.update {
            it.copy(
                callSession = CallSessionState.IDLE,
                lastError = null,
                isBusy = true,
                isInitialized = true,
            )
        }

        viewModelScope.launch {
            try {
                // Validate input format before acquiring the mutex or tearing down any gateway.
                val normalizedUri = parseManualOrQrInput(rawUriOrHostId, manualCode)

                connectionMutex.withLock {
                    cancelAutoReconnect()
                    val gw = replaceGatewayLocked()
                    val gen = gatewayGeneration.get()
                    try {
                        withContext(ioDispatcher) { gw.parsePairingQr(normalizedUri) }

                        _uiState.update {
                            reduceConnectionState(it, GatewayConnectionState.PAIRING)
                                .copy(callSession = CallSessionState.IDLE)
                        }

                        val deviceName = deviceNameProvider().trim().ifEmpty { "Android" }
                        val pairedHost = withContext(ioDispatcher) {
                            gw.pairWithQr(normalizedUri, deviceName)
                        }
                        val clientNs = withContext(ioDispatcher) {
                            vault.savePairedHost(pairedHost)
                            vault.loadClientNsActive()
                        }

                        _uiState.update {
                            it.copy(
                                pairedHost = pairedHost,
                                hostName = pairedHost.hostName,
                                clientNsActive = clientNs,
                                callSession = CallSessionState.IDLE,
                                connectionState = GatewayConnectionState.CONNECTING,
                                voicePhase = VoicePhase.CONNECTING,
                                lastError = null,
                            )
                        }

                        withContext(ioDispatcher) { gw.connect(pairedHost, clientNs) }
                        if (gatewayGeneration.get() != gen) return@withLock
                        _uiState.update { reduceConnectionState(it, GatewayConnectionState.CONNECTED) }

                        syncHostAfterConnectLocked(gw, enforceSetupRouting = true, expectedGen = gen)
                        if (gatewayGeneration.get() != gen) return@withLock
                        cancelAutoReconnect()

                        if (_uiState.value.setupPending) {
                            _uiState.update {
                                it.copy(
                                    route = AppRoute.SETUP_KEYS,
                                    callSession = CallSessionState.IDLE,
                                )
                            }
                        } else {
                            disconnectAndCloseGatewayLocked()
                            _uiState.update {
                                it.copy(
                                    route = AppRoute.WALK,
                                    callSession = CallSessionState.IDLE,
                                    connectionState = GatewayConnectionState.DISCONNECTED,
                                    voicePhase = VoicePhase.DISCONNECTED,
                                )
                            }
                        }
                    } catch (ce: CancellationException) {
                        throw ce
                    } catch (e: Exception) {
                        disconnectAndCloseGatewayLocked()
                        throw e
                    }
                }
            } catch (ce: CancellationException) {
                throw ce
            } catch (e: IllegalArgumentException) {
                _pairingError.value = e.message ?: "Invalid pairing code or URI."
                _uiState.update { it.copy(callSession = CallSessionState.IDLE, isBusy = false) }
            } catch (e: GatewayException.Revoked) {
                cancelAutoReconnect()
                stopStatsPolling()
                _pairingError.value = e.message
                _uiState.update {
                    reduceConnectionState(it, GatewayConnectionState.REVOKED)
                        .copy(callSession = CallSessionState.IDLE, lastError = e.message, isBusy = false)
                }
            } catch (e: GatewayException) {
                stopStatsPolling()
                _pairingError.value = e.message
                _uiState.update {
                    reduceConnectionState(it, GatewayConnectionState.DISCONNECTED)
                        .copy(callSession = CallSessionState.IDLE, lastError = e.message, isBusy = false)
                }
            } catch (e: Exception) {
                stopStatsPolling()
                val msg = e.message?.takeIf { it.isNotBlank() } ?: "Pairing failed."
                _pairingError.value = msg
                _uiState.update {
                    reduceConnectionState(it, GatewayConnectionState.DISCONNECTED)
                        .copy(callSession = CallSessionState.IDLE, lastError = msg, isBusy = false)
                }
            } finally {
                pairingInProgress.set(false)
                _isPairing.value = false
                _uiState.update { it.copy(isBusy = false) }
            }
        }
    }

    fun joinCall() {
        if (cleared.get() || pairingInProgress.get()) return
        val currentSession = _uiState.value.callSession
        if (currentSession == CallSessionState.JOINING || currentSession == CallSessionState.ACTIVE) {
            return
        }
        if (activeConnectJob.get()?.let { !it.isCompleted && !it.isCancelled } == true) {
            return
        }
        cancelAutoReconnect()

        val newJob = viewModelScope.launch(start = CoroutineStart.LAZY) {
            val currentJob = currentCoroutineContext()[Job]
            try {
                connectionMutex.withLock {
                    initialized = true
                    val savedHost = withContext(ioDispatcher) { vault.loadPairedHost() }
                        ?: _uiState.value.pairedHost
                    if (savedHost == null) {
                        _uiState.update {
                            it.copy(
                                route = AppRoute.PAIR,
                                callSession = CallSessionState.IDLE,
                                connectionState = GatewayConnectionState.DISCONNECTED,
                                voicePhase = VoicePhase.DISCONNECTED,
                                lastError = "No paired host saved. Pair a host first.",
                                isBusy = false,
                                isInitialized = true,
                            )
                        }
                        return@withLock
                    }
                    val clientNs = withContext(ioDispatcher) { vault.loadClientNsActive() }
                    connectToHostLocked(
                        host = savedHost,
                        clientNsActive = clientNs,
                        enforceSetupRouting = true,
                        cancelPendingReconnect = true,
                        connectingSession = CallSessionState.JOINING,
                    )
                }
            } finally {
                activeConnectJob.compareAndSet(currentJob, null)
            }
        }

        while (true) {
            val existing = activeConnectJob.get()
            if (existing != null && !existing.isCompleted && !existing.isCancelled) {
                newJob.cancel()
                return
            }
            if (activeConnectJob.compareAndSet(existing, newJob)) break
        }

        if (cleared.get() || pairingInProgress.get()) {
            if (activeConnectJob.compareAndSet(newJob, null)) {
                newJob.cancel()
            }
            return
        }
        newJob.start()
    }

    fun leaveCall() {
        cancelActiveConnect()
        cancelAutoReconnect()
        stopStatsPolling()
        gatewayGeneration.incrementAndGet()
        val old = detachGateway()
        phaseBeforeMute = null
        _uiState.update {
            it.copy(
                callSession = CallSessionState.IDLE,
                connectionState = GatewayConnectionState.DISCONNECTED,
                voicePhase = VoicePhase.DISCONNECTED,
                muted = false,
                windowRemainingMs = null,
                rttMs = null,
                isBusy = false,
                lastError = null,
            )
        }
        if (old != null) {
            viewModelScope.launch(ioDispatcher + NonCancellable) {
                runCatching { old.disconnect() }
                runCatching { old.close() }
            }
        }
    }

    fun unpairAndReset() {
        cancelActiveConnect()
        cancelAutoReconnect()
        viewModelScope.launch {
            connectionMutex.withLock {
                disconnectAndCloseGatewayLocked()
                val clientNs = withContext(ioDispatcher) {
                    vault.clearPairedHost()
                    vault.loadClientNsActive()
                }
                initialized = false
                phaseBeforeMute = null
                pendingNoiseSuppressionSync.set(null)
                _isSheetOpen.value = false
                _isPairing.value = false
                _pairingError.value = null
                _savingProvider.value = null
                _keyStatusFeedback.value = emptyMap()
                _uiState.value = PaceUiState(
                    route = AppRoute.PAIR,
                    callSession = CallSessionState.IDLE,
                    clientNsActive = clientNs,
                    isInitialized = true,
                )
            }
        }
    }

    fun setUiForeground(foreground: Boolean) {
        uiForeground.set(foreground)
        if (foreground) {
            val state = _uiState.value
            if (state.callSession == CallSessionState.ACTIVE &&
                state.connectionState == GatewayConnectionState.CONNECTED
            ) {
                startStatsPollingIfConnected()
            }
        } else {
            stopStatsPolling()
        }
    }

    fun onNetworkChanged() {
        if (cleared.get() || pairingInProgress.get()) return
        val state = _uiState.value
        when {
            state.callSession == CallSessionState.ACTIVE &&
                state.connectionState == GatewayConnectionState.CONNECTED -> {
                val gw = gateway ?: return
                viewModelScope.launch {
                    withContext(ioDispatcher) {
                        runCatching { gw.notifyNetworkChanged() }
                    }
                }
            }
            state.callSession == CallSessionState.RECONNECTING &&
                state.pairedHost != null -> {
                scheduleAutoReconnect(immediate = true)
            }
        }
    }

    // -----------------------------------------------------------------------
    // Navigation & bottom sheet controls
    // -----------------------------------------------------------------------

    fun openRoute(route: AppRoute) {
        _uiState.update { it.copy(route = route) }
    }

    fun openSheet(tab: SheetTab = SheetTab.AUDIO) {
        _uiState.update { it.copy(activeSheetTab = tab) }
        _isSheetOpen.value = true
    }

    fun closeSheet() {
        _isSheetOpen.value = false
    }

    fun selectSheetTab(tab: SheetTab) {
        _uiState.update { it.copy(activeSheetTab = tab) }
    }

    fun selectModelCategory(category: ModelCategory) {
        _uiState.update { it.copy(activeModelCategory = category) }
    }

    // -----------------------------------------------------------------------
    // Voice controls (optimistic UI + rollback on RPC error)
    // -----------------------------------------------------------------------

    fun toggleMute() {
        val current = _uiState.value
        val isMuted = current.voicePhase == VoicePhase.MUTED
        val action = if (isMuted) GatewayVoiceAction.UNMUTE else GatewayVoiceAction.MUTE
        val optimisticPhase = if (isMuted) {
            phaseBeforeMute?.takeUnless {
                it == VoicePhase.MUTED ||
                    it == VoicePhase.DISCONNECTED ||
                    it == VoicePhase.CONNECTING ||
                    it == VoicePhase.REVOKED
            } ?: VoicePhase.LISTENING
        } else {
            phaseBeforeMute = current.voicePhase
            VoicePhase.MUTED
        }
        sendVoiceAction(
            action = action,
            optimisticPhase = optimisticPhase,
            optimisticMuted = !isMuted,
        )
    }

    fun toggleStandby() {
        val current = _uiState.value
        val enteringListen = current.voicePhase == VoicePhase.STANDBY
        val action = if (enteringListen) GatewayVoiceAction.LISTEN else GatewayVoiceAction.STANDBY
        val optimisticPhase = if (enteringListen) VoicePhase.LISTENING else VoicePhase.STANDBY
        sendVoiceAction(
            action = action,
            optimisticPhase = optimisticPhase,
            optimisticMuted = false,
        )
    }

    fun bargeInStop() {
        sendVoiceAction(
            action = GatewayVoiceAction.BARGE_IN_STOP,
            optimisticPhase = VoicePhase.LISTENING,
            optimisticMuted = false,
        )
    }

    fun handlePrimaryDockAction() {
        when (_uiState.value.voicePhase) {
            VoicePhase.SPEAKING -> bargeInStop()
            VoicePhase.STANDBY -> sendVoiceAction(
                action = GatewayVoiceAction.LISTEN,
                optimisticPhase = VoicePhase.LISTENING,
                optimisticMuted = false,
            )
            else -> sendVoiceAction(
                action = GatewayVoiceAction.STANDBY,
                optimisticPhase = VoicePhase.STANDBY,
                optimisticMuted = false,
            )
        }
    }

    fun setListeningMode(mode: GatewayListeningMode) {
        val gen = gatewayGeneration.get()
        val previousMode = _uiState.value.listeningMode
        _uiState.update { it.copy(listeningMode = mode.wireName, lastError = null) }

        viewModelScope.launch {
            if (gatewayGeneration.get() != gen) return@launch
            val gw = gateway
            if (gw == null) {
                if (gatewayGeneration.get() != gen) return@launch
                _uiState.update {
                    it.copy(
                        listeningMode = previousMode,
                        lastError = GatewayException.NotConnected().message,
                    )
                }
                return@launch
            }
            try {
                withContext(ioDispatcher) { gw.setListeningModeJson(mode) }
            } catch (ce: CancellationException) {
                throw ce
            } catch (e: GatewayException) {
                if (gatewayGeneration.get() != gen) return@launch
                _uiState.update {
                    it.copy(
                        listeningMode = previousMode,
                        lastError = e.message,
                    )
                }
            } catch (e: Exception) {
                if (gatewayGeneration.get() != gen) return@launch
                _uiState.update {
                    it.copy(
                        listeningMode = previousMode,
                        lastError = e.message ?: "Failed to update listening mode.",
                    )
                }
            }
        }
    }

    fun setNoiseSuppression(clientNsActive: Boolean) {
        val gen = gatewayGeneration.get()
        val previousNs = _uiState.value.clientNsActive
        val previousConfig = _uiState.value.activeConfig
        val desiredHostDenoiser = if (clientNsActive) "off" else "gtcrn"

        _uiState.update { state ->
            state.copy(
                clientNsActive = clientNsActive,
                activeConfig = state.activeConfig.copy(
                    audio = state.activeConfig.audio.copy(hostDenoiser = desiredHostDenoiser),
                ),
                lastError = null,
            )
        }

        viewModelScope.launch {
            if (gatewayGeneration.get() != gen) return@launch
            try {
                withContext(ioDispatcher) { vault.saveClientNsActive(clientNsActive) }
                if (gatewayGeneration.get() != gen) return@launch
                val gw = gateway
                if (gw == null || !_uiState.value.isConnected) {
                    pendingNoiseSuppressionSync.set(clientNsActive)
                    if (gw != null) {
                        withContext(ioDispatcher) { gw.setClientNsActive(clientNsActive) }
                    }
                    return@launch
                }
                pendingNoiseSuppressionSync.set(null)
                withContext(ioDispatcher) { gw.setClientNsActive(clientNsActive) }
                if (gatewayGeneration.get() != gen) return@launch

                val patchJson = buildJsonObject {
                    put("host_denoiser", desiredHostDenoiser)
                }.toString()
                val respJson = withContext(ioDispatcher) { gw.applyConfigJson(patchJson) }
                if (gatewayGeneration.get() != gen) return@launch
                applyConfigResponse(respJson)
            } catch (ce: CancellationException) {
                throw ce
            } catch (e: GatewayException) {
                if (gatewayGeneration.get() != gen) return@launch
                _uiState.update {
                    it.copy(
                        clientNsActive = previousNs,
                        activeConfig = previousConfig,
                        lastError = e.message,
                    )
                }
                runCatching {
                    withContext(ioDispatcher) {
                        if (gatewayGeneration.get() != gen) return@withContext
                        vault.saveClientNsActive(previousNs)
                        gateway?.setClientNsActive(previousNs)
                    }
                }
            } catch (e: Exception) {
                if (gatewayGeneration.get() != gen) return@launch
                _uiState.update {
                    it.copy(
                        clientNsActive = previousNs,
                        activeConfig = previousConfig,
                        lastError = e.message ?: "Failed to update noise suppression.",
                    )
                }
                runCatching {
                    withContext(ioDispatcher) {
                        if (gatewayGeneration.get() != gen) return@withContext
                        vault.saveClientNsActive(previousNs)
                        gateway?.setClientNsActive(previousNs)
                    }
                }
            }
        }
    }

    // -----------------------------------------------------------------------
    // API keys (strictly write-only: raw key is NEVER persisted in UI state)
    // -----------------------------------------------------------------------

    fun saveApiKey(provider: String, apiKey: String, validate: Boolean = true) {
        val cleanProvider = provider.trim().lowercase().ifEmpty { "auto" }
        val cleanKey = apiKey.trim()
        if (cleanKey.isEmpty()) {
            setProviderFeedback(cleanProvider, "Enter an API key first.")
            return
        }

        val gen = gatewayGeneration.get()
        viewModelScope.launch {
            if (gatewayGeneration.get() != gen) return@launch
            val gw = gateway
            if (gw == null) {
                val msg = GatewayException.NotConnected().message
                setProviderFeedback(cleanProvider, msg)
                _uiState.update { it.copy(lastError = msg) }
                return@launch
            }

            _savingProvider.value = cleanProvider
            clearProviderFeedback(cleanProvider)

            try {
                val respJson = withContext(ioDispatcher) {
                    gw.setApiKeyJson(cleanProvider, cleanKey, validate)
                }
                if (gatewayGeneration.get() != gen) return@launch
                val resp = decodeJsonOrNull<KeysSetResponseDto>(respJson)
                val resolvedProvider = resp?.provider?.trim()?.lowercase()?.ifEmpty { cleanProvider }
                    ?: cleanProvider

                if (resp != null) {
                    updateKeyStatusFromSetResponse(resolvedProvider, resp)
                }

                val feedback = when {
                    resp == null -> "Saved"
                    resp.valid || resp.validationStatus.equals("verified", ignoreCase = true) ->
                        "Saved and verified"
                    resp.validationStatus.equals("saved_unverified", ignoreCase = true) || !validate ->
                        "Saved"
                    resp.validationStatus.isNotBlank() ->
                        sanitizeMessageFromSecret(resp.validationStatus, cleanKey)
                    else -> "Saved"
                }
                setProviderFeedback(cleanProvider, feedback)
                if (resolvedProvider != cleanProvider) {
                    setProviderFeedback(resolvedProvider, feedback)
                }

                // Refresh catalog (and snapshot metadata while preserving current route) so
                // keyConfigured flags and setupPending stay authoritative.
                refreshCatalogBestEffort(gw, refreshLive = false, expectedGen = gen)
                refreshSnapshotPreservingRouteBestEffort(gw, expectedGen = gen)
            } catch (ce: CancellationException) {
                throw ce
            } catch (e: GatewayException) {
                if (gatewayGeneration.get() != gen) return@launch
                val safeMsg = sanitizeMessageFromSecret(e.message, cleanKey)
                setProviderFeedback(cleanProvider, safeMsg)
                _uiState.update { it.copy(lastError = safeMsg) }
            } catch (e: Exception) {
                if (gatewayGeneration.get() != gen) return@launch
                val safeMsg = sanitizeMessageFromSecret(
                    e.message ?: "Failed to save API key.",
                    cleanKey,
                )
                setProviderFeedback(cleanProvider, safeMsg)
                _uiState.update { it.copy(lastError = safeMsg) }
            } finally {
                if (gatewayGeneration.get() == gen && _savingProvider.value == cleanProvider) {
                    _savingProvider.value = null
                }
            }
        }
    }

    fun deleteApiKey(provider: String) {
        val cleanProvider = provider.trim().lowercase()
        if (cleanProvider.isEmpty()) return

        val gen = gatewayGeneration.get()
        viewModelScope.launch {
            if (gatewayGeneration.get() != gen) return@launch
            val gw = gateway
            if (gw == null) {
                val msg = GatewayException.NotConnected().message
                setProviderFeedback(cleanProvider, msg)
                _uiState.update { it.copy(lastError = msg) }
                return@launch
            }

            _savingProvider.value = cleanProvider
            clearProviderFeedback(cleanProvider)

            try {
                val respJson = withContext(ioDispatcher) { gw.deleteApiKeyJson(cleanProvider) }
                if (gatewayGeneration.get() != gen) return@launch
                val resp = decodeJsonOrNull<KeysDeleteResponseDto>(respJson)
                val resolvedProvider = resp?.provider?.trim()?.lowercase()?.ifEmpty { cleanProvider }
                    ?: cleanProvider

                _uiState.update { state ->
                    val nextKeys = state.keys.map { existing ->
                        if (existing.provider.equals(resolvedProvider, ignoreCase = true)) {
                            existing.copy(
                                configured = false,
                                source = "none",
                                maskedHint = null,
                                validatedAtUnix = null,
                            )
                        } else {
                            existing
                        }
                    }
                    state.copy(keys = nextKeys, lastError = null)
                }

                setProviderFeedback(cleanProvider, "Removed")
                refreshSnapshotPreservingRouteBestEffort(gw, expectedGen = gen)
                refreshCatalogBestEffort(gw, refreshLive = false, expectedGen = gen)
            } catch (ce: CancellationException) {
                throw ce
            } catch (e: GatewayException) {
                if (gatewayGeneration.get() != gen) return@launch
                setProviderFeedback(cleanProvider, e.message)
                _uiState.update { it.copy(lastError = e.message) }
            } catch (e: Exception) {
                if (gatewayGeneration.get() != gen) return@launch
                val msg = e.message ?: "Failed to remove API key."
                setProviderFeedback(cleanProvider, msg)
                _uiState.update { it.copy(lastError = msg) }
            } finally {
                if (gatewayGeneration.get() == gen && _savingProvider.value == cleanProvider) {
                    _savingProvider.value = null
                }
            }
        }
    }

    // -----------------------------------------------------------------------
    // Models, harness, workspace, and assets
    // -----------------------------------------------------------------------

    fun refreshCatalog(refreshLive: Boolean = true) {
        val gen = gatewayGeneration.get()
        viewModelScope.launch {
            if (gatewayGeneration.get() != gen) return@launch
            val gw = requireConnectedGateway() ?: return@launch
            _uiState.update { it.copy(isBusy = true, lastError = null) }
            try {
                val json = withContext(ioDispatcher) { gw.getModelsCatalogJson(refreshLive) }
                if (gatewayGeneration.get() != gen) return@launch
                val catalog = PaceJson.decodeFromString<ModelsCatalogDto>(json)
                _uiState.update { reduceModelsCatalog(it, catalog).copy(isBusy = false) }
            } catch (ce: CancellationException) {
                throw ce
            } catch (e: GatewayException) {
                if (gatewayGeneration.get() != gen) return@launch
                _uiState.update { it.copy(lastError = e.message, isBusy = false) }
            } catch (e: Exception) {
                if (gatewayGeneration.get() != gen) return@launch
                _uiState.update {
                    it.copy(
                        lastError = e.message ?: "Failed to refresh models catalog.",
                        isBusy = false,
                    )
                }
            }
        }
    }

    fun selectAgentModel(
        harnessId: String,
        modelId: String,
        providerInstanceId: String? = null,
        reasoningOptionId: String? = null,
        reasoningValue: String? = null,
    ) {
        val cleanHarness = harnessId.trim()
        val cleanModel = modelId.trim()
        val cleanProvider = providerInstanceId?.trim()?.ifEmpty { null }
        val cleanOptionId = reasoningOptionId?.trim()?.ifEmpty { null }
        val cleanOptionValue = reasoningValue?.trim()?.ifEmpty { null }
        val patchJson = buildJsonObject {
            put(
                "coordinator",
                buildJsonObject {
                    put("harness", cleanHarness)
                    put("model", cleanModel)
                    if (cleanHarness.equals("t3code", ignoreCase = true) && cleanProvider != null) {
                        put(
                            "model_selection",
                            buildJsonObject {
                                put("instanceId", cleanProvider)
                                put("model", cleanModel)
                                if (cleanOptionId != null && cleanOptionValue != null) {
                                    put(
                                        "options",
                                        buildJsonObject {
                                            put(cleanOptionId, cleanOptionValue)
                                        },
                                    )
                                }
                            },
                        )
                    } else if (!cleanHarness.equals("t3code", ignoreCase = true)) {
                        put("model_selection", kotlinx.serialization.json.JsonNull)
                    }
                },
            )
        }.toString()
        applyConfigPatchAsync(patchJson)
    }

    fun selectSttModel(mode: String, provider: String, modelId: String?) {
        val patchJson = buildJsonObject {
            put(
                "stt",
                buildJsonObject {
                    put("mode", mode.trim())
                    put("provider", provider.trim())
                    put("model", modelId?.trim()?.ifEmpty { null })
                },
            )
        }.toString()
        applyConfigPatchAsync(patchJson)
    }

    fun selectTtsModel(mode: String, provider: String, modelId: String?, voice: String?) {
        val patchJson = buildJsonObject {
            put(
                "tts",
                buildJsonObject {
                    put("mode", mode.trim())
                    put("provider", provider.trim())
                    put("model", modelId?.trim()?.ifEmpty { null })
                    put("voice", voice?.trim()?.ifEmpty { null })
                },
            )
        }.toString()
        applyConfigPatchAsync(patchJson)
    }

    fun browseWorkspaces(path: String? = null) {
        val gen = gatewayGeneration.get()
        viewModelScope.launch {
            if (gatewayGeneration.get() != gen) return@launch
            val gw = requireConnectedGateway() ?: return@launch
            _uiState.update { it.copy(isBusy = true, lastError = null) }
            try {
                val json = withContext(ioDispatcher) { gw.browseWorkspacesJson(path) }
                if (gatewayGeneration.get() != gen) return@launch
                val response = PaceJson.decodeFromString<WorkspacesBrowseResponseDto>(json)
                _uiState.update { it.copy(workspaceBrowser = response, isBusy = false) }
            } catch (ce: CancellationException) {
                throw ce
            } catch (e: GatewayException) {
                if (gatewayGeneration.get() != gen) return@launch
                _uiState.update { it.copy(lastError = e.message, isBusy = false) }
            } catch (e: Exception) {
                if (gatewayGeneration.get() != gen) return@launch
                _uiState.update {
                    it.copy(
                        lastError = e.message ?: "Failed to browse workspaces.",
                        isBusy = false,
                    )
                }
            }
        }
    }

    fun selectWorkspace(path: String) {
        val cleanPath = path.trim()
        if (cleanPath.isEmpty()) return
        val patchJson = buildJsonObject {
            put(
                "coordinator",
                buildJsonObject {
                    put("workspace_dir", cleanPath)
                },
            )
        }.toString()
        applyConfigPatchAsync(patchJson)
    }

    fun ensureAssets(assetIds: List<String>? = null) {
        val gen = gatewayGeneration.get()
        viewModelScope.launch {
            if (gatewayGeneration.get() != gen) return@launch
            val gw = requireConnectedGateway() ?: return@launch
            _uiState.update { it.copy(lastError = null) }
            try {
                val json = withContext(ioDispatcher) { gw.ensureAssetsJson(assetIds) }
                if (gatewayGeneration.get() != gen) return@launch
                val resp = decodeJsonOrNull<AssetsEnsureResponseDto>(json)
                if (resp != null) {
                    _uiState.update { state ->
                        val nextAssets = resp.assets ?: state.assets
                        val nextDownload = when {
                            resp.alreadyReady -> null
                            !resp.jobId.isNullOrBlank() -> AssetDownloadState(
                                jobId = resp.jobId,
                                assetId = assetIds?.firstOrNull().orEmpty(),
                                assetIndex = 0,
                                assetCount = resp.missingCount.coerceAtLeast(1),
                                stage = "queued",
                                bytesDone = 0L,
                                bytesTotal = null,
                            )
                            else -> state.assetDownload
                        }
                        state.copy(assets = nextAssets, assetDownload = nextDownload)
                    }
                }
            } catch (ce: CancellationException) {
                throw ce
            } catch (e: GatewayException) {
                if (gatewayGeneration.get() != gen) return@launch
                _uiState.update { it.copy(lastError = e.message) }
            } catch (e: Exception) {
                if (gatewayGeneration.get() != gen) return@launch
                _uiState.update { it.copy(lastError = e.message ?: "Failed to download assets.") }
            }
        }
    }

    fun cancelAssets(jobId: String? = null) {
        val gen = gatewayGeneration.get()
        viewModelScope.launch {
            if (gatewayGeneration.get() != gen) return@launch
            val gw = requireConnectedGateway() ?: return@launch
            val targetJobId = jobId ?: _uiState.value.assetDownload?.jobId
            try {
                withContext(ioDispatcher) { gw.cancelAssetsJson(targetJobId) }
                if (gatewayGeneration.get() != gen) return@launch
                _uiState.update { it.copy(assetDownload = null, lastError = null) }
            } catch (ce: CancellationException) {
                throw ce
            } catch (e: GatewayException) {
                if (gatewayGeneration.get() != gen) return@launch
                _uiState.update { it.copy(lastError = e.message) }
            } catch (e: Exception) {
                if (gatewayGeneration.get() != gen) return@launch
                _uiState.update { it.copy(lastError = e.message ?: "Failed to cancel download.") }
            }
        }
    }

    fun finishSetupAndWalk() {
        val gen = gatewayGeneration.get()
        viewModelScope.launch {
            if (gatewayGeneration.get() != gen) return@launch
            val gw = gateway
            if (gw == null) {
                _uiState.update { it.copy(route = AppRoute.WALK) }
                return@launch
            }
            _uiState.update { it.copy(isBusy = true, lastError = null) }
            try {
                val snapJson = withContext(ioDispatcher) { gw.getSnapshotJson() }
                if (gatewayGeneration.get() != gen) return@launch
                val snapshot = PaceJson.decodeFromString<HostSnapshotDto>(snapJson)
                val previousClientNs = _uiState.value.clientNsActive
                _uiState.update {
                    reduceHostSnapshot(it, snapshot).copy(
                        route = AppRoute.WALK,
                        isBusy = false,
                    )
                }
                val reconciledClientNs = clientNsActiveForHostDenoiser(
                    snapshot.activeConfig.audio.hostDenoiser,
                )
                if (reconciledClientNs != previousClientNs) {
                    withContext(ioDispatcher) {
                        gw.setClientNsActive(reconciledClientNs)
                        vault.saveClientNsActive(reconciledClientNs)
                    }
                }
                if (!snapshot.setupPending) {
                    withContext(ioDispatcher) { gw.setVoiceStateJson(GatewayVoiceAction.LISTEN) }
                    if (gatewayGeneration.get() != gen) return@launch
                    _uiState.update {
                        it.copy(
                            route = AppRoute.WALK,
                            callSession = CallSessionState.ACTIVE,
                            voicePhase = VoicePhase.LISTENING,
                            muted = false,
                        )
                    }
                    startStatsPollingIfConnected()
                }
            } catch (ce: CancellationException) {
                throw ce
            } catch (e: GatewayException) {
                if (gatewayGeneration.get() != gen) return@launch
                _uiState.update {
                    it.copy(
                        route = AppRoute.WALK,
                        lastError = e.message,
                        isBusy = false,
                    )
                }
            } catch (e: Exception) {
                if (gatewayGeneration.get() != gen) return@launch
                _uiState.update {
                    it.copy(
                        route = AppRoute.WALK,
                        lastError = e.message ?: "Failed to start walking session.",
                        isBusy = false,
                    )
                }
            }
        }
    }

    // -----------------------------------------------------------------------
    // Voiceprint enrollment & paired devices
    // -----------------------------------------------------------------------

    fun startEnrollment(profile: String? = null) {
        val gen = gatewayGeneration.get()
        val previousEnrollment = _uiState.value.enrollment
        val previousPhase = _uiState.value.voicePhase
        val previousMuted = _uiState.value.muted
        _uiState.update {
            it.copy(
                voicePhase = VoicePhase.ENROLLING,
                muted = false,
                enrollment = EnrollmentUiState(
                    active = true,
                    status = "starting",
                    clipIndex = 0,
                    targetClips = previousEnrollment.targetClips.coerceAtLeast(1),
                    message = "Speak normally to enroll your voice.",
                ),
                lastError = null,
            )
        }

        viewModelScope.launch {
            if (gatewayGeneration.get() != gen) return@launch
            val gw = gateway
            if (gw == null) {
                _uiState.update {
                    it.copy(
                        voicePhase = previousPhase,
                        muted = previousMuted,
                        enrollment = previousEnrollment,
                        lastError = GatewayException.NotConnected().message,
                    )
                }
                return@launch
            }
            try {
                withContext(ioDispatcher) { gw.startEnrollmentJson(profile) }
            } catch (ce: CancellationException) {
                throw ce
            } catch (e: GatewayException) {
                if (gatewayGeneration.get() != gen) return@launch
                _uiState.update {
                    it.copy(
                        voicePhase = previousPhase,
                        muted = previousMuted,
                        enrollment = previousEnrollment,
                        lastError = e.message,
                    )
                }
            } catch (e: Exception) {
                if (gatewayGeneration.get() != gen) return@launch
                _uiState.update {
                    it.copy(
                        voicePhase = previousPhase,
                        muted = previousMuted,
                        enrollment = previousEnrollment,
                        lastError = e.message ?: "Failed to start voiceprint enrollment.",
                    )
                }
            }
        }
    }

    fun cancelEnrollment() {
        val gen = gatewayGeneration.get()
        viewModelScope.launch {
            if (gatewayGeneration.get() != gen) return@launch
            val gw = requireConnectedGateway() ?: return@launch
            try {
                withContext(ioDispatcher) { gw.cancelEnrollmentJson() }
                if (gatewayGeneration.get() != gen) return@launch
                _uiState.update { state ->
                    val nextPhase = if (state.voicePhase == VoicePhase.ENROLLING) {
                        if (state.muted) VoicePhase.MUTED else VoicePhase.STANDBY
                    } else {
                        state.voicePhase
                    }
                    state.copy(
                        voicePhase = nextPhase,
                        enrollment = state.enrollment.copy(
                            active = false,
                            status = "cancelled",
                            message = null,
                        ),
                        lastError = null,
                    )
                }
            } catch (ce: CancellationException) {
                throw ce
            } catch (e: GatewayException) {
                if (gatewayGeneration.get() != gen) return@launch
                _uiState.update { it.copy(lastError = e.message) }
            } catch (e: Exception) {
                if (gatewayGeneration.get() != gen) return@launch
                _uiState.update {
                    it.copy(lastError = e.message ?: "Failed to cancel enrollment.")
                }
            }
        }
    }

    fun resetEnrollment(profile: String? = null) {
        val gen = gatewayGeneration.get()
        viewModelScope.launch {
            if (gatewayGeneration.get() != gen) return@launch
            val gw = requireConnectedGateway() ?: return@launch
            try {
                withContext(ioDispatcher) { gw.resetEnrollmentJson(profile) }
                if (gatewayGeneration.get() != gen) return@launch
                _uiState.update { state ->
                    val nextProfiles = if (profile.isNullOrBlank()) {
                        emptyList()
                    } else {
                        state.voiceprint.profiles.filterNot { it.name == profile.trim() }
                    }
                    state.copy(
                        voiceprint = state.voiceprint.copy(
                            enrolled = nextProfiles.isNotEmpty(),
                            profiles = nextProfiles,
                        ),
                        enrollment = EnrollmentUiState(),
                        lastError = null,
                    )
                }
            } catch (ce: CancellationException) {
                throw ce
            } catch (e: GatewayException) {
                if (gatewayGeneration.get() != gen) return@launch
                _uiState.update { it.copy(lastError = e.message) }
            } catch (e: Exception) {
                if (gatewayGeneration.get() != gen) return@launch
                _uiState.update {
                    it.copy(lastError = e.message ?: "Failed to reset voiceprint.")
                }
            }
        }
    }

    fun refreshDevices() {
        val gen = gatewayGeneration.get()
        viewModelScope.launch {
            if (gatewayGeneration.get() != gen) return@launch
            val gw = requireConnectedGateway() ?: return@launch
            try {
                val json = withContext(ioDispatcher) { gw.listDevicesJson() }
                if (gatewayGeneration.get() != gen) return@launch
                val resp = PaceJson.decodeFromString<DevicesListResponseDto>(json)
                _uiState.update { it.copy(devices = resp.devices, lastError = null) }
            } catch (ce: CancellationException) {
                throw ce
            } catch (e: GatewayException) {
                if (gatewayGeneration.get() != gen) return@launch
                _uiState.update { it.copy(lastError = e.message) }
            } catch (e: Exception) {
                if (gatewayGeneration.get() != gen) return@launch
                _uiState.update {
                    it.copy(lastError = e.message ?: "Failed to load paired devices.")
                }
            }
        }
    }

    fun revokeDevice(deviceId: String) {
        val cleanId = deviceId.trim()
        if (cleanId.isEmpty()) return

        val gen = gatewayGeneration.get()
        viewModelScope.launch {
            if (gatewayGeneration.get() != gen) return@launch
            val gw = requireConnectedGateway() ?: return@launch
            val stateBefore = _uiState.value
            val revokingSelf = stateBefore.pairedHost?.deviceId == cleanId ||
                stateBefore.devices.any { it.deviceId == cleanId && it.isCurrent }

            try {
                withContext(ioDispatcher) { gw.revokeDeviceJson(cleanId) }
                if (gatewayGeneration.get() != gen) return@launch
                if (revokingSelf) {
                    handleSelfRevoked(cleanId, gw, expectedGen = gen)
                } else {
                    _uiState.update { state ->
                        state.copy(
                            devices = state.devices.filterNot { it.deviceId == cleanId },
                            lastError = null,
                        )
                    }
                    refreshDevicesBestEffort(gw, expectedGen = gen)
                }
            } catch (ce: CancellationException) {
                throw ce
            } catch (e: GatewayException.Revoked) {
                if (gatewayGeneration.get() != gen) return@launch
                handleSelfRevoked(cleanId, gw, expectedGen = gen, errorMessage = e.message)
            } catch (e: GatewayException) {
                if (gatewayGeneration.get() != gen) return@launch
                _uiState.update { it.copy(lastError = e.message) }
            } catch (e: Exception) {
                if (gatewayGeneration.get() != gen) return@launch
                _uiState.update {
                    it.copy(lastError = e.message ?: "Failed to revoke device.")
                }
            }
        }
    }

    // -----------------------------------------------------------------------
    // Audio bridge hooks & transient banners
    // -----------------------------------------------------------------------

    fun onAudioRouteChanged(route: AudioRoute) {
        _uiState.update { it.copy(audioRoute = route) }
    }

    fun onAudioLevelDb(db: Float) {
        _uiState.update { state ->
            val effectiveDb = when (state.voicePhase) {
                VoicePhase.LISTENING,
                VoicePhase.ACTIVE,
                VoicePhase.SPEAKING,
                VoicePhase.ENROLLING,
                -> db
                else -> AcousticTapeState.MIN_DB
            }
            state.copy(acousticTape = state.acousticTape.pushSample(effectiveDb))
        }
    }

    fun clearError() {
        _pairingError.value = null
        _uiState.update { it.copy(lastError = null) }
    }

    fun clearNotice() {
        _uiState.update { it.copy(notice = null) }
    }

    // -----------------------------------------------------------------------
    // Debug-only visual preview fixtures
    // -----------------------------------------------------------------------

    fun loadDebugPreviewState(screen: String) {
        if (!BuildConfig.DEBUG) return

        initialized = true
        cancelActiveConnect()
        cancelAutoReconnect()
        stopStatsPolling()
        val now = clockMs()
        val baseState = buildDebugWalkPreviewState(now)

        when (screen.trim().lowercase()) {
            "walk" -> {
                _uiState.value = baseState.copy(
                    route = AppRoute.WALK,
                    callSession = CallSessionState.ACTIVE,
                )
                _isSheetOpen.value = false
            }

            "idle" -> {
                _uiState.value = baseState.copy(
                    route = AppRoute.WALK,
                    callSession = CallSessionState.IDLE,
                    connectionState = GatewayConnectionState.DISCONNECTED,
                    voicePhase = VoicePhase.DISCONNECTED,
                    rttMs = null,
                    turns = emptyList(),
                )
                _isSheetOpen.value = false
            }

            "sheet" -> {
                _uiState.value = baseState.copy(
                    route = AppRoute.WALK,
                    callSession = CallSessionState.ACTIVE,
                    activeSheetTab = SheetTab.AUDIO,
                    activeModelCategory = ModelCategory.AGENT,
                )
                _isSheetOpen.value = true
            }

            "settings" -> {
                _uiState.value = baseState.copy(
                    route = AppRoute.WALK,
                    callSession = CallSessionState.ACTIVE,
                    activeSheetTab = SheetTab.SETTINGS,
                )
                _isSheetOpen.value = true
            }

            "pair" -> {
                _uiState.value = PaceUiState(
                    route = AppRoute.PAIR,
                    callSession = CallSessionState.IDLE,
                    connectionState = GatewayConnectionState.DISCONNECTED,
                    voicePhase = VoicePhase.DISCONNECTED,
                    isInitialized = true,
                )
                _isSheetOpen.value = false
                _pairingError.value = null
            }

            "keys" -> {
                _uiState.value = baseState.copy(
                    route = AppRoute.SETUP_KEYS,
                    callSession = CallSessionState.IDLE,
                    setupPending = true,
                    onboardingComplete = false,
                    voicePhase = VoicePhase.SETUP_NEEDED,
                )
                _isSheetOpen.value = false
            }

            else -> {
                _uiState.value = baseState.copy(
                    route = AppRoute.WALK,
                    callSession = CallSessionState.ACTIVE,
                )
                _isSheetOpen.value = false
            }
        }
    }

    // -----------------------------------------------------------------------
    // Internal helpers
    // -----------------------------------------------------------------------

    override fun onCleared() {
        cleared.set(true)
        cancelActiveConnect()
        cancelAutoReconnect()
        stopStatsPolling()
        gatewayGeneration.incrementAndGet()
        val old = detachGateway()
        cachedSecretKeyHex = null
        runCatching { old?.close() }
        super.onCleared()
    }

    private fun setGateway(gw: PaceClientGateway?) {
        gatewayRef.set(gw)
        _activeGateway.value = gw
    }

    private fun detachGateway(): PaceClientGateway? {
        val old = gatewayRef.getAndSet(null)
        _activeGateway.value = null
        return old
    }

    private suspend fun ensureSecretKeyLocked(): String {
        cachedSecretKeyHex?.let { return it }
        val loaded = withContext(ioDispatcher) {
            vault.loadOrCreateSecretKeyHex(secretKeyGenerator)
        }
        cachedSecretKeyHex = loaded
        return loaded
    }

    private suspend fun replaceGatewayLocked(): PaceClientGateway {
        val outerJob = currentCoroutineContext()[Job]
        if (cleared.get() || outerJob?.isActive == false) {
            throw CancellationException("ViewModel cleared")
        }
        closeGatewayLocked()
        val secretKey = ensureSecretKeyLocked()
        val gen = gatewayGeneration.incrementAndGet()
        val listener = createGatewayListener(gen)
        val created = withContext(ioDispatcher + NonCancellable) {
            val instance = gatewayFactory(secretKey, listener)
            if (cleared.get() || gatewayGeneration.get() != gen || outerJob?.isActive == false) {
                runCatching { instance.close() }
                null
            } else {
                instance
            }
        }
        if (created == null || cleared.get() || gatewayGeneration.get() != gen || outerJob?.isActive == false) {
            if (created != null) {
                withContext(ioDispatcher + NonCancellable) {
                    runCatching { created.close() }
                }
            }
            throw CancellationException("Gateway superseded or ViewModel cleared")
        }
        setGateway(created)
        if (cleared.get() || gatewayGeneration.get() != gen || outerJob?.isActive == false) {
            val detached = detachGateway()
            if (detached != null) {
                withContext(ioDispatcher + NonCancellable) {
                    runCatching { detached.close() }
                }
            }
            throw CancellationException("Gateway superseded or ViewModel cleared")
        }
        return created
    }

    private fun closeGatewayLocked() {
        stopStatsPolling()
        gatewayGeneration.incrementAndGet()
        val old = detachGateway()
        if (old != null) {
            runCatching { old.close() }
        }
    }

    private suspend fun disconnectAndCloseGatewayLocked() {
        stopStatsPolling()
        gatewayGeneration.incrementAndGet()
        val old = detachGateway()
        if (old != null) {
            withContext(ioDispatcher + NonCancellable) {
                runCatching { old.disconnect() }
                runCatching { old.close() }
            }
        }
    }

    private fun cancelActiveConnect() {
        activeConnectJob.getAndSet(null)?.cancel()
    }

    private fun cancelAutoReconnect() {
        reconnectJob.getAndSet(null)?.cancel()
    }

    private fun scheduleAutoReconnect(immediate: Boolean) {
        if (cleared.get() || pairingInProgress.get()) return
        if (_uiState.value.callSession != CallSessionState.RECONNECTING) return
        if (reconnectBackoffMs.isEmpty() && !immediate) {
            _uiState.update { state ->
                if (state.callSession == CallSessionState.RECONNECTING) {
                    state.copy(callSession = CallSessionState.IDLE)
                } else {
                    state
                }
            }
            return
        }
        if (!immediate && reconnectJob.get()?.let { !it.isCompleted && !it.isCancelled } == true) return

        val schedule = if (immediate) listOf(0L) + reconnectBackoffMs else reconnectBackoffMs
        val newJob = viewModelScope.launch(start = CoroutineStart.LAZY) {
            val currentJob = currentCoroutineContext()[Job]
            try {
                var finished = false
                for (waitMs in schedule) {
                    if (waitMs > 0L) {
                        delay(waitMs)
                    }
                    if (
                        !isActive ||
                        cleared.get() ||
                        pairingInProgress.get() ||
                        _uiState.value.callSession != CallSessionState.RECONNECTING
                    ) {
                        finished = true
                        break
                    }
                    connectionMutex.withLock {
                        val snapshot = _uiState.value
                        if (
                            snapshot.callSession != CallSessionState.RECONNECTING ||
                            snapshot.connectionState == GatewayConnectionState.CONNECTED ||
                            snapshot.connectionState == GatewayConnectionState.REVOKED ||
                            cleared.get() ||
                            pairingInProgress.get()
                        ) {
                            finished = true
                            return@withLock
                        }
                        val savedHost = withContext(ioDispatcher) { vault.loadPairedHost() }
                            ?: snapshot.pairedHost
                        if (savedHost == null) {
                            _uiState.update { state ->
                                if (state.callSession == CallSessionState.RECONNECTING) {
                                    state.copy(callSession = CallSessionState.IDLE)
                                } else {
                                    state
                                }
                            }
                            finished = true
                            return@withLock
                        }
                        val clientNs = withContext(ioDispatcher) { vault.loadClientNsActive() }
                        connectToHostLocked(
                            host = savedHost,
                            clientNsActive = clientNs,
                            enforceSetupRouting = false,
                            cancelPendingReconnect = false,
                            connectingSession = CallSessionState.RECONNECTING,
                        )
                        val after = _uiState.value
                        if (
                            after.callSession != CallSessionState.RECONNECTING ||
                            after.connectionState == GatewayConnectionState.CONNECTED ||
                            after.connectionState == GatewayConnectionState.REVOKED
                        ) {
                            finished = true
                        }
                    }
                    if (finished) break
                }

                if (!finished && isActive && !cleared.get() && !pairingInProgress.get()) {
                    _uiState.update { state ->
                        if (
                            state.callSession == CallSessionState.RECONNECTING &&
                            state.connectionState != GatewayConnectionState.CONNECTED
                        ) {
                            state.copy(
                                callSession = CallSessionState.IDLE,
                                isBusy = false,
                            )
                        } else {
                            state
                        }
                    }
                }
            } finally {
                reconnectJob.compareAndSet(currentJob, null)
            }
        }

        if (!immediate) {
            while (true) {
                val existing = reconnectJob.get()
                if (existing != null && !existing.isCompleted && !existing.isCancelled) {
                    newJob.cancel()
                    return
                }
                if (reconnectJob.compareAndSet(existing, newJob)) break
            }
        } else {
            reconnectJob.getAndSet(newJob)?.cancel()
        }

        if (
            cleared.get() ||
            pairingInProgress.get() ||
            _uiState.value.callSession != CallSessionState.RECONNECTING
        ) {
            if (reconnectJob.compareAndSet(newJob, null)) {
                newJob.cancel()
            }
            return
        }
        newJob.start()
    }

    private suspend fun connectToHostLocked(
        host: StoredPairedHost,
        clientNsActive: Boolean,
        enforceSetupRouting: Boolean = true,
        cancelPendingReconnect: Boolean = true,
        connectingSession: CallSessionState = CallSessionState.JOINING,
    ) {
        val failureSession = if (connectingSession == CallSessionState.RECONNECTING) {
            CallSessionState.RECONNECTING
        } else {
            CallSessionState.IDLE
        }
        _uiState.update {
            it.copy(
                callSession = connectingSession,
                connectionState = GatewayConnectionState.CONNECTING,
                voicePhase = VoicePhase.CONNECTING,
                pairedHost = host,
                hostName = host.hostName,
                clientNsActive = clientNsActive,
                lastError = null,
                isBusy = true,
                isInitialized = true,
            )
        }
        var gen = -1L
        try {
            val gw = replaceGatewayLocked()
            gen = gatewayGeneration.get()
            withContext(ioDispatcher) { gw.connect(host, clientNsActive) }
            if (gatewayGeneration.get() != gen) return
            _uiState.update { reduceConnectionState(it, GatewayConnectionState.CONNECTED) }
            syncHostAfterConnectLocked(gw, enforceSetupRouting = enforceSetupRouting, expectedGen = gen)
            if (gatewayGeneration.get() != gen) return
            if (cancelPendingReconnect) {
                cancelAutoReconnect()
            }
            var becameActive = false
            _uiState.update { state ->
                val nextSession = if (enforceSetupRouting && state.setupPending) {
                    CallSessionState.IDLE
                } else {
                    CallSessionState.ACTIVE
                }
                becameActive = nextSession == CallSessionState.ACTIVE
                state.copy(
                    callSession = nextSession,
                    isBusy = false,
                )
            }
            if (becameActive) {
                startStatsPollingIfConnected()
            } else {
                stopStatsPolling()
            }
        } catch (ce: CancellationException) {
            if (gen != -1L && gatewayGeneration.get() == gen) {
                withContext(NonCancellable) {
                    disconnectAndCloseGatewayLocked()
                }
                _uiState.update { it.copy(isBusy = false) }
            }
            throw ce
        } catch (e: GatewayException.Revoked) {
            if (gen != -1L && gatewayGeneration.get() != gen) return
            if (cancelPendingReconnect) {
                cancelAutoReconnect()
            }
            disconnectAndCloseGatewayLocked()
            _uiState.update {
                reduceConnectionState(it, GatewayConnectionState.REVOKED)
                    .copy(
                        callSession = CallSessionState.IDLE,
                        lastError = e.message,
                        isBusy = false,
                    )
            }
        } catch (e: GatewayException) {
            if (gen != -1L && gatewayGeneration.get() != gen) return
            disconnectAndCloseGatewayLocked()
            _uiState.update {
                reduceConnectionState(it, GatewayConnectionState.DISCONNECTED)
                    .copy(
                        callSession = failureSession,
                        lastError = e.message,
                        isBusy = false,
                    )
            }
        } catch (e: Exception) {
            if (gen != -1L && gatewayGeneration.get() != gen) return
            disconnectAndCloseGatewayLocked()
            _uiState.update {
                reduceConnectionState(it, GatewayConnectionState.DISCONNECTED)
                    .copy(
                        callSession = failureSession,
                        lastError = e.message ?: "Failed to connect to host.",
                        isBusy = false,
                    )
            }
        }
    }

    private suspend fun syncHostAfterConnectLocked(
        gw: PaceClientGateway,
        enforceSetupRouting: Boolean,
        expectedGen: Long = gatewayGeneration.get(),
    ) {
        val gen = expectedGen
        val snapJson = withContext(ioDispatcher) { gw.getSnapshotJson() }
        if (gatewayGeneration.get() != gen) return
        val snapshot = PaceJson.decodeFromString<HostSnapshotDto>(snapJson)
        val connectedClientNs = _uiState.value.clientNsActive
        val hostClientNs = clientNsActiveForHostDenoiser(snapshot.activeConfig.audio.hostDenoiser)

        _uiState.update { state ->
            val reduced = reduceHostSnapshot(state, snapshot)
            if (enforceSetupRouting) {
                val targetRoute = if (snapshot.setupPending) AppRoute.SETUP_KEYS else AppRoute.WALK
                reduced.copy(route = targetRoute)
            } else {
                reduced.copy(route = state.route)
            }
        }

        val pendingNs = pendingNoiseSuppressionSync.get()
        if (pendingNs != null) {
            if (pendingNs == hostClientNs) {
                pendingNoiseSuppressionSync.compareAndSet(pendingNs, null)
                if (hostClientNs != connectedClientNs) {
                    withContext(ioDispatcher) {
                        gw.setClientNsActive(hostClientNs)
                        vault.saveClientNsActive(hostClientNs)
                    }
                }
            } else {
                val desiredHostDenoiser = if (pendingNs) "off" else "gtcrn"
                val patchJson = buildJsonObject {
                    put("host_denoiser", desiredHostDenoiser)
                }.toString()
                try {
                    val respJson = withContext(ioDispatcher) { gw.applyConfigJson(patchJson) }
                    if (gatewayGeneration.get() != gen) return
                    pendingNoiseSuppressionSync.compareAndSet(pendingNs, null)
                    applyConfigResponse(respJson)
                    val appliedNs = _uiState.value.clientNsActive
                    withContext(ioDispatcher) {
                        gw.setClientNsActive(appliedNs)
                        vault.saveClientNsActive(appliedNs)
                    }
                } catch (ce: CancellationException) {
                    throw ce
                } catch (e: Exception) {
                    if (gatewayGeneration.get() != gen) return
                    pendingNoiseSuppressionSync.compareAndSet(pendingNs, null)
                    withContext(ioDispatcher) {
                        gw.setClientNsActive(hostClientNs)
                        vault.saveClientNsActive(hostClientNs)
                    }
                    _uiState.update {
                        it.copy(
                            clientNsActive = hostClientNs,
                            lastError = e.message ?: "Failed to sync noise suppression with host.",
                        )
                    }
                }
            }
        } else if (hostClientNs != connectedClientNs) {
            withContext(ioDispatcher) {
                gw.setClientNsActive(hostClientNs)
                vault.saveClientNsActive(hostClientNs)
            }
        }

        refreshCatalogBestEffort(gw, refreshLive = false, expectedGen = gen)
        refreshDevicesBestEffort(gw, expectedGen = gen)
    }

    private fun createGatewayListener(generation: Long): GatewayEventListener =
        object : GatewayEventListener {
            override fun onConnectionStateChanged(state: GatewayConnectionState) {
                if (gatewayGeneration.get() != generation) return
                var shouldScheduleReconnect = false
                _uiState.update { current ->
                    shouldScheduleReconnect = false
                    if (current.connectionState == GatewayConnectionState.REVOKED &&
                        state == GatewayConnectionState.DISCONNECTED
                    ) {
                        current
                    } else {
                        val reduced = reduceConnectionState(current, state)
                        if (
                            state == GatewayConnectionState.DISCONNECTED &&
                            current.callSession == CallSessionState.ACTIVE &&
                            !pairingInProgress.get() &&
                            !cleared.get() &&
                            current.pairedHost != null
                        ) {
                            shouldScheduleReconnect = true
                            reduced.copy(callSession = CallSessionState.RECONNECTING)
                        } else {
                            reduced
                        }
                    }
                }
                when (state) {
                    GatewayConnectionState.CONNECTED -> startStatsPollingIfConnected()
                    GatewayConnectionState.DISCONNECTED -> {
                        stopStatsPolling()
                        if (shouldScheduleReconnect) {
                            scheduleAutoReconnect(immediate = false)
                        }
                    }
                    GatewayConnectionState.REVOKED -> {
                        cancelActiveConnect()
                        cancelAutoReconnect()
                        stopStatsPolling()
                        _isSheetOpen.value = false
                    }
                    GatewayConnectionState.CONNECTING,
                    GatewayConnectionState.PAIRING,
                    -> Unit
                }
            }

            override fun onEventJson(eventName: String, dataJson: String) {
                if (gatewayGeneration.get() != generation) return
                val now = clockMs()
                val previousClientNs = _uiState.value.clientNsActive
                _uiState.update { reduceEventJson(it, eventName, dataJson, now) }
                if (eventName == "config.updated") {
                    val updatedClientNs = _uiState.value.clientNsActive
                    if (updatedClientNs != previousClientNs) {
                        pendingNoiseSuppressionSync.set(null)
                        viewModelScope.launch {
                            if (gatewayGeneration.get() != generation) return@launch
                            val gw = gateway
                            withContext(ioDispatcher) {
                                vault.saveClientNsActive(updatedClientNs)
                                gw?.setClientNsActive(updatedClientNs)
                            }
                        }
                    }
                }
                if (eventName == "devices.revoked" && _uiState.value.isRevoked) {
                    cancelActiveConnect()
                    cancelAutoReconnect()
                    stopStatsPolling()
                    _isSheetOpen.value = false
                }
            }

            override fun onError(message: String) {
                if (gatewayGeneration.get() != generation) return
                val clean = message.trim()
                if (clean.isNotEmpty()) {
                    _uiState.update { it.copy(lastError = clean) }
                }
            }
        }

    private fun startStatsPollingIfConnected() {
        if (!uiForeground.get() || statsPollIntervalMs <= 0L || cleared.get()) return
        val current = _uiState.value
        if (current.callSession != CallSessionState.ACTIVE ||
            current.connectionState != GatewayConnectionState.CONNECTED
        ) {
            return
        }
        if (statsPollJob.get()?.isActive == true) return
        val gen = gatewayGeneration.get()
        val newJob = viewModelScope.launch {
            while (
                isActive &&
                uiForeground.get() &&
                gatewayGeneration.get() == gen &&
                _uiState.value.callSession == CallSessionState.ACTIVE &&
                _uiState.value.connectionState == GatewayConnectionState.CONNECTED
            ) {
                val gw = gateway ?: break
                try {
                    val stats = withContext(ioDispatcher) { gw.audioStats() }
                    if (gatewayGeneration.get() != gen) break
                    _uiState.update { it.copy(audioStats = stats) }
                } catch (ce: CancellationException) {
                    throw ce
                } catch (_: Exception) {
                    // Non-fatal; retry on next poll tick.
                }
                delay(statsPollIntervalMs)
            }
        }
        statsPollJob.getAndSet(newJob)?.cancel()
        if (
            cleared.get() ||
            !uiForeground.get() ||
            gatewayGeneration.get() != gen ||
            _uiState.value.callSession != CallSessionState.ACTIVE ||
            _uiState.value.connectionState != GatewayConnectionState.CONNECTED
        ) {
            if (statsPollJob.compareAndSet(newJob, null)) {
                newJob.cancel()
            }
        }
    }

    private fun stopStatsPolling() {
        statsPollJob.getAndSet(null)?.cancel()
    }

    private fun sendVoiceAction(
        action: GatewayVoiceAction,
        optimisticPhase: VoicePhase,
        optimisticMuted: Boolean,
    ) {
        val gen = gatewayGeneration.get()
        val previousPhase = _uiState.value.voicePhase
        val previousMuted = _uiState.value.muted

        _uiState.update {
            it.copy(
                voicePhase = optimisticPhase,
                muted = optimisticMuted,
                lastError = null,
            )
        }

        viewModelScope.launch {
            if (gatewayGeneration.get() != gen) return@launch
            val gw = gateway
            if (gw == null) {
                _uiState.update {
                    it.copy(
                        voicePhase = previousPhase,
                        muted = previousMuted,
                        lastError = GatewayException.NotConnected().message,
                    )
                }
                return@launch
            }
            try {
                withContext(ioDispatcher) { gw.setVoiceStateJson(action) }
            } catch (ce: CancellationException) {
                throw ce
            } catch (e: GatewayException) {
                if (gatewayGeneration.get() != gen) return@launch
                _uiState.update {
                    it.copy(
                        voicePhase = previousPhase,
                        muted = previousMuted,
                        lastError = e.message,
                    )
                }
            } catch (e: Exception) {
                if (gatewayGeneration.get() != gen) return@launch
                _uiState.update {
                    it.copy(
                        voicePhase = previousPhase,
                        muted = previousMuted,
                        lastError = e.message ?: "Voice action failed.",
                    )
                }
            }
        }
    }

    private fun applyConfigPatchAsync(patchJson: String) {
        val gen = gatewayGeneration.get()
        viewModelScope.launch {
            if (gatewayGeneration.get() != gen) return@launch
            val gw = requireConnectedGateway() ?: return@launch
            _uiState.update { it.copy(isBusy = true, lastError = null) }
            try {
                val respJson = withContext(ioDispatcher) { gw.applyConfigJson(patchJson) }
                if (gatewayGeneration.get() != gen) return@launch
                applyConfigResponse(respJson)
                _uiState.update { it.copy(isBusy = false) }
            } catch (ce: CancellationException) {
                throw ce
            } catch (e: GatewayException) {
                if (gatewayGeneration.get() != gen) return@launch
                _uiState.update { it.copy(lastError = e.message, isBusy = false) }
            } catch (e: Exception) {
                if (gatewayGeneration.get() != gen) return@launch
                _uiState.update {
                    it.copy(
                        lastError = e.message ?: "Failed to apply host configuration.",
                        isBusy = false,
                    )
                }
            }
        }
    }

    private fun applyConfigResponse(respJson: String) {
        val root = runCatching { PaceJson.parseToJsonElement(respJson) as? JsonObject }.getOrNull()
            ?: return
        val resp = decodeJsonOrNull<ConfigApplyResponseDto>(respJson) ?: return
        val hasActiveConfig = root.containsKey("active_config")
        _uiState.update { state ->
            val nextConfig = if (hasActiveConfig) resp.activeConfig else state.activeConfig
            val nextMode = nextConfig.listening.mode.ifBlank { state.listeningMode }
            val nextClientNs = if (hasActiveConfig) {
                clientNsActiveForHostDenoiser(nextConfig.audio.hostDenoiser)
            } else {
                state.clientNsActive
            }
            val nextDownload = if (!resp.downloadJobId.isNullOrBlank() && state.assetDownload == null) {
                AssetDownloadState(
                    jobId = resp.downloadJobId,
                    assetId = "",
                    assetIndex = 0,
                    assetCount = 1,
                    stage = "queued",
                    bytesDone = 0L,
                    bytesTotal = null,
                )
            } else {
                state.assetDownload
            }
            state.copy(
                activeConfig = nextConfig,
                listeningMode = nextMode,
                clientNsActive = nextClientNs,
                assetDownload = nextDownload,
            )
        }
    }

    private fun updateKeyStatusFromSetResponse(
        resolvedProvider: String,
        resp: KeysSetResponseDto,
    ) {
        val nowSec = clockMs() / 1_000L
        _uiState.update { state ->
            val updated = state.keys.toMutableList()
            val idx = updated.indexOfFirst { it.provider.equals(resolvedProvider, ignoreCase = true) }
            val existing = if (idx >= 0) updated[idx] else null
            val verified = resp.valid || resp.validationStatus.equals("verified", ignoreCase = true)
            val entry = ApiKeyStatusDto(
                provider = existing?.provider ?: resolvedProvider,
                envKey = resp.envKey.ifBlank { existing?.envKey.orEmpty() },
                configured = true,
                source = existing?.source?.takeUnless { it == "none" } ?: "secrets_file",
                maskedHint = resp.maskedHint.ifBlank { existing?.maskedHint },
                validatedAtUnix = if (verified) nowSec else existing?.validatedAtUnix,
            )
            if (idx >= 0) {
                updated[idx] = entry
            } else {
                updated.add(entry)
            }
            state.copy(keys = updated, lastError = null)
        }
    }

    private suspend fun refreshCatalogBestEffort(
        gw: PaceClientGateway,
        refreshLive: Boolean,
        expectedGen: Long = gatewayGeneration.get(),
    ) {
        try {
            val catalogJson = withContext(ioDispatcher) { gw.getModelsCatalogJson(refreshLive) }
            if (gatewayGeneration.get() != expectedGen) return
            val catalog = PaceJson.decodeFromString<ModelsCatalogDto>(catalogJson)
            _uiState.update { reduceModelsCatalog(it, catalog) }
        } catch (ce: CancellationException) {
            throw ce
        } catch (_: Exception) {
            // Best-effort secondary fetch; primary operation already succeeded.
        }
    }

    private suspend fun refreshDevicesBestEffort(
        gw: PaceClientGateway,
        expectedGen: Long = gatewayGeneration.get(),
    ) {
        try {
            val devicesJson = withContext(ioDispatcher) { gw.listDevicesJson() }
            if (gatewayGeneration.get() != expectedGen) return
            val devices = PaceJson.decodeFromString<DevicesListResponseDto>(devicesJson)
            _uiState.update { it.copy(devices = devices.devices) }
        } catch (ce: CancellationException) {
            throw ce
        } catch (_: Exception) {
            // Best-effort secondary fetch.
        }
    }

    private suspend fun refreshSnapshotPreservingRouteBestEffort(
        gw: PaceClientGateway,
        expectedGen: Long = gatewayGeneration.get(),
    ) {
        try {
            val snapJson = withContext(ioDispatcher) { gw.getSnapshotJson() }
            if (gatewayGeneration.get() != expectedGen) return
            val snapshot = PaceJson.decodeFromString<HostSnapshotDto>(snapJson)
            val previousClientNs = _uiState.value.clientNsActive
            _uiState.update { state ->
                val savedRoute = state.route
                reduceHostSnapshot(state, snapshot).copy(route = savedRoute)
            }
            val reconciledClientNs = clientNsActiveForHostDenoiser(
                snapshot.activeConfig.audio.hostDenoiser,
            )
            if (reconciledClientNs != previousClientNs) {
                withContext(ioDispatcher) {
                    gw.setClientNsActive(reconciledClientNs)
                    vault.saveClientNsActive(reconciledClientNs)
                }
            }
        } catch (ce: CancellationException) {
            throw ce
        } catch (_: Exception) {
            // Best-effort secondary fetch.
        }
    }

    private suspend fun handleSelfRevoked(
        deviceId: String,
        gw: PaceClientGateway,
        expectedGen: Long,
        errorMessage: String? = null,
    ) {
        connectionMutex.withLock {
            if (gatewayGeneration.get() != expectedGen) return@withLock
            cancelActiveConnect()
            cancelAutoReconnect()
            stopStatsPolling()
            gatewayGeneration.incrementAndGet()
            val detached = detachGateway()
            val target = detached ?: gw
            withContext(ioDispatcher + NonCancellable) {
                runCatching { target.disconnect() }
                runCatching { target.close() }
            }
            _isSheetOpen.value = false
            _uiState.update { state ->
                state.copy(
                    devices = state.devices.filterNot { it.deviceId == deviceId },
                    callSession = CallSessionState.IDLE,
                    connectionState = GatewayConnectionState.REVOKED,
                    voicePhase = VoicePhase.REVOKED,
                    lastError = errorMessage ?: state.lastError,
                )
            }
        }
    }

    private fun requireConnectedGateway(): PaceClientGateway? {
        val gw = gateway
        if (gw == null) {
            _uiState.update { it.copy(lastError = GatewayException.NotConnected().message) }
        }
        return gw
    }

    private fun setProviderFeedback(provider: String, message: String) {
        _keyStatusFeedback.update { it + (provider to message) }
    }

    private fun clearProviderFeedback(provider: String) {
        _keyStatusFeedback.update { it - provider }
    }

    private fun sanitizeMessageFromSecret(message: String, secret: String): String {
        if (secret.isEmpty() || !message.contains(secret)) return message
        return message.replace(secret, "[redacted]")
    }

    private inline fun <reified T> decodeJsonOrNull(raw: String): T? =
        runCatching { PaceJson.decodeFromString<T>(raw) }.getOrNull()

    private fun buildDebugWalkPreviewState(nowMs: Long): PaceUiState {
        val tapeSamples = listOf(
            -54f, -52f, -49f, -45f, -38f, -29f, -21f, -16f, -19f, -26f,
            -35f, -44f, -48f, -42f, -31f, -22f, -14f, -11f, -17f, -25f,
            -34f, -43f, -47f, -46f, -39f, -28f, -20f, -15f, -18f, -23f,
            -30f, -40f, -46f, -41f, -33f, -24f, -17f, -13f, -16f, -21f,
            -27f, -22f, -19f, -18f,
        )
        return PaceUiState(
            route = AppRoute.WALK,
            callSession = CallSessionState.ACTIVE,
            connectionState = GatewayConnectionState.CONNECTED,
            pairedHost = StoredPairedHost(
                hostEndpointId = "ep_preview_host_01",
                deviceId = "dev_pixel9",
                hostName = "pace",
                pairedAtMs = nowMs - 86_400_000L,
            ),
            hostName = "pace",
            hostVersion = "0.9.4",
            hostArch = "x86_64",
            hostCpuAvx2 = true,
            onboardingComplete = true,
            setupPending = false,
            activeConfig = ActiveConfigDto(
                speech = SpeechConfigDto(
                    backend = "auto",
                    stt = SttConfigDto(
                        mode = "cloud",
                        provider = "openrouter",
                        model = "deepgram/nova-3",
                        language = "en",
                    ),
                    tts = TtsConfigDto(
                        mode = "local",
                        provider = "phonon",
                        model = null,
                        voice = "Easton",
                    ),
                ),
                listening = ListeningConfigDto(
                    mode = "voiceprint-smart",
                    ddsd = DdsdConfigDto(
                        enabled = true,
                        provider = "openrouter",
                        model = "openai/gpt-oss-20b",
                    ),
                ),
                coordinator = CoordinatorConfigDto(
                    harness = "t3code",
                    workspaceDir = "/workspace/work/pace",
                    model = "openrouter/anthropic/claude-sonnet-4.5",
                    title = "PACE Voice",
                ),
                audio = AudioConfigDto(hostDenoiser = "gtcrn"),
            ),
            keys = listOf(
                ApiKeyStatusDto(
                    provider = "openrouter",
                    envKey = "OPENROUTER_API_KEY",
                    configured = true,
                    source = "secrets_file",
                    maskedHint = "sk-or-••••4f2a",
                    validatedAtUnix = (nowMs / 1_000L) - 3_600L,
                ),
                ApiKeyStatusDto(
                    provider = "deepgram",
                    envKey = "DEEPGRAM_API_KEY",
                    configured = false,
                    source = "none",
                ),
                ApiKeyStatusDto(
                    provider = "openai",
                    envKey = "OPENAI_API_KEY",
                    configured = false,
                    source = "none",
                ),
                ApiKeyStatusDto(
                    provider = "anthropic",
                    envKey = "ANTHROPIC_API_KEY",
                    configured = false,
                    source = "none",
                ),
            ),
            voiceprint = VoiceprintSummaryDto(
                enrolled = true,
                profiles = listOf(
                    VoiceprintProfileDto(
                        name = "default",
                        clipCount = 5,
                        enrolledAtUnix = (nowMs / 1_000L) - 86_400L,
                        tBase = 0.44f,
                        tStrict = 0.62f,
                    ),
                ),
            ),
            assets = JsonObject(
                mapOf(
                    "silero_vad" to JsonPrimitive(true),
                    "gtcrn" to JsonPrimitive(true),
                    "phonon_31m" to JsonPrimitive(true),
                ),
            ),
            harnesses = listOf(
                HarnessStatusDto(id = "t3code", available = true, url = "http://127.0.0.1:3773"),
                HarnessStatusDto(id = "claude", available = true, binary = "/usr/local/bin/claude"),
            ),
            catalog = ModelsCatalogDto(
                liveRefreshed = true,
                stt = listOf(
                    SttModelEntryDto(
                        id = "deepgram/nova-3",
                        provider = "openrouter",
                        mode = "cloud",
                        label = "Deepgram Nova-3",
                        languages = listOf("en", "en-IN"),
                        requiresKey = "OPENROUTER_API_KEY",
                        keyConfigured = true,
                        badges = listOf("Cloud", "Fast"),
                    ),
                    SttModelEntryDto(
                        id = "moonshine-v2-small",
                        provider = "moonshine-v2-small",
                        mode = "local",
                        label = "Moonshine v2 Small",
                        languages = listOf("en"),
                        installed = true,
                        keyConfigured = true,
                        badges = listOf("Local"),
                    ),
                ),
                tts = listOf(
                    TtsModelEntryDto(
                        id = "phonon",
                        provider = "phonon",
                        mode = "local",
                        label = "Gradium Phonon 31M",
                        voices = listOf("Easton", "Zoey"),
                        installed = true,
                        supportedOnHost = true,
                        keyConfigured = true,
                        badges = listOf("Local", "Recommended"),
                    ),
                    TtsModelEntryDto(
                        id = "pocket",
                        provider = "pocket",
                        mode = "local",
                        label = "Pocket TTS",
                        voices = listOf("michael", "aria"),
                        installed = true,
                        supportedOnHost = true,
                        keyConfigured = true,
                        badges = listOf("Local"),
                    ),
                ),
                ddsd = listOf(
                    DdsdModelEntryDto(
                        id = "openai/gpt-oss-20b",
                        provider = "openrouter",
                        label = "GPT-OSS 20B",
                        requiresKey = "OPENROUTER_API_KEY",
                        keyConfigured = true,
                        badges = listOf("Recommended"),
                    ),
                ),
                agent = listOf(
                    AgentHarnessCatalogDto(
                        id = "t3code",
                        label = "T3 Code",
                        available = true,
                        badges = listOf("Coordinator"),
                        models = listOf(
                            AgentModelOptionDto(
                                id = "openrouter/anthropic/claude-sonnet-4.5",
                                label = "Sonnet 4.5",
                                badges = listOf("Recommended"),
                            ),
                            AgentModelOptionDto(
                                id = "google/gemini-2.5-pro",
                                label = "Gemini 2.5 Pro",
                                badges = listOf("Reasoning"),
                            ),
                            AgentModelOptionDto(
                                id = "openai/gpt-4.1",
                                label = "GPT-4.1",
                                badges = listOf("Fast"),
                            ),
                            AgentModelOptionDto(
                                id = "openrouter/anthropic/claude-haiku-4.5",
                                label = "Haiku 4.5",
                                badges = listOf("Low latency"),
                            ),
                        ),
                    ),
                ),
            ),
            devices = listOf(
                PairedDeviceDto(
                    deviceId = "dev_pixel9",
                    name = "Pixel 9 Pro",
                    platform = "android",
                    pairedAtUnix = (nowMs / 1_000L) - 86_400L,
                    lastSeenUnix = nowMs / 1_000L,
                    isCurrent = true,
                ),
                PairedDeviceDto(
                    deviceId = "dev_pixel8",
                    name = "Pixel 8",
                    platform = "android",
                    pairedAtUnix = (nowMs / 1_000L) - 432_000L,
                    lastSeenUnix = (nowMs / 1_000L) - 14_400L,
                    isCurrent = false,
                ),
            ),
            workspaceBrowser = WorkspacesBrowseResponseDto(
                cwd = "/workspace/work",
                entries = listOf(
                    WorkspaceEntryDto(name = "pace", path = "/workspace/work/pace", isGitRepo = true),
                    WorkspaceEntryDto(name = "docs", path = "/workspace/work/docs", isGitRepo = true),
                ),
            ),
            voicePhase = VoicePhase.LISTENING,
            listeningMode = "voiceprint-smart",
            effectiveListeningMode = "voiceprint-smart",
            muted = false,
            audioRoute = AudioRoute.BUDS,
            clientNsActive = false,
            acousticTape = AcousticTapeState(
                samplesDb = tapeSamples,
                gateDb = -24f,
                currentDb = -18f,
                peakActive = true,
            ),
            turns = listOf(
                ConversationTurn(
                    id = "user:1",
                    role = TurnRole.USER,
                    authorHandle = "@voice",
                    text = "Check why jitter spiked on handoff",
                    timestampMs = nowMs - 42_000L,
                    isFinal = true,
                ),
                ConversationTurn(
                    id = "assistant:1",
                    role = TurnRole.ASSISTANT,
                    authorHandle = "@sonnet-4.5",
                    text = "Opus PLC was not resetting. Clamped floor to 40\u00A0ms.",
                    timestampMs = nowMs - 28_000L,
                    isFinal = true,
                ),
                ConversationTurn(
                    id = "status:1",
                    role = TurnRole.STATUS,
                    authorHandle = "@pace",
                    text = "18 tests passed",
                    timestampMs = nowMs - 14_000L,
                    isFinal = true,
                    statusOk = true,
                ),
            ),
            audioStats = GatewayAudioStats(
                jitterMs = 4.2,
                targetDelayMs = 40,
                bufferedFrames = 2,
                packetsReceived = 4_820L,
                packetsLost = 3L,
                uplinkFramesSent = 4_810L,
                downlinkFramesReceived = 4_820L,
                clientNsActive = false,
                streamDelayMs = 40,
                captureSampleRateHz = 48_000,
            ),
            rttMs = 26,
            isInitialized = true,
        )
    }

    companion object {
        val DEFAULT_RECONNECT_BACKOFF_MS: List<Long> = listOf(1_000L, 2_000L, 4_000L, 8_000L, 15_000L)

        fun factory(context: Context): ViewModelProvider.Factory {
            val appContext = context.applicationContext
            return object : ViewModelProvider.Factory {
                @Suppress("UNCHECKED_CAST")
                override fun <T : ViewModel> create(modelClass: Class<T>): T {
                    require(modelClass.isAssignableFrom(PaceViewModel::class.java)) {
                        "Unsupported ViewModel class: ${modelClass.name}"
                    }
                    val vault = AndroidKeystoreVault(appContext)
                    return PaceViewModel(
                        vault = vault,
                        gatewayFactory = { secretKeyHex, listener ->
                            RealPaceClientGateway(
                                secretKeyHex = secretKeyHex,
                                initialListener = listener,
                            )
                        },
                        secretKeyGenerator = RealPaceClientGateway::generateSecretKeyHex,
                        deviceNameProvider = {
                            Build.MODEL?.trim()?.takeIf { it.isNotEmpty() } ?: "Android"
                        },
                    ) as T
                }
            }
        }
    }
}
