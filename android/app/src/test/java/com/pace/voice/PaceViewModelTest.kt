package com.pace.voice

import androidx.lifecycle.ViewModel
import androidx.lifecycle.ViewModelProvider
import androidx.lifecycle.ViewModelStore
import com.pace.voice.data.AcousticTapeState
import com.pace.voice.data.AppRoute
import com.pace.voice.data.AudioRoute
import com.pace.voice.data.CallSessionState
import com.pace.voice.data.GatewayAudioStats
import com.pace.voice.data.GatewayConnectionState
import com.pace.voice.data.GatewayEventListener
import com.pace.voice.data.GatewayException
import com.pace.voice.data.GatewayListeningMode
import com.pace.voice.data.GatewayPairingPreview
import com.pace.voice.data.GatewayVoiceAction
import com.pace.voice.data.InMemoryPaceVault
import com.pace.voice.data.ModelCategory
import com.pace.voice.data.PaceClientGateway
import com.pace.voice.data.PaceJson
import com.pace.voice.data.SheetTab
import com.pace.voice.data.StoredPairedHost
import com.pace.voice.data.TurnRole
import com.pace.voice.data.VoicePhase
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.TestScope
import kotlinx.coroutines.test.advanceTimeBy
import kotlinx.coroutines.test.advanceUntilIdle
import kotlinx.coroutines.test.resetMain
import kotlinx.coroutines.test.runCurrent
import kotlinx.coroutines.test.runTest
import kotlinx.coroutines.test.setMain
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.contentOrNull
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertSame
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test

@OptIn(ExperimentalCoroutinesApi::class)
class PaceViewModelTest {

    private val testDispatcher = StandardTestDispatcher()
    private var nowMs: Long = 1_745_000_000_000L

    @Before
    fun setUp() {
        Dispatchers.setMain(testDispatcher)
    }

    @After
    fun tearDown() {
        Dispatchers.resetMain()
    }

    // -----------------------------------------------------------------------
    // Lifecycle & pairing
    // -----------------------------------------------------------------------

    @Test
    fun firstLaunchWithEmptyVaultStaysOnPairScreen() = runTest(testDispatcher) {
        val vault = InMemoryPaceVault()
        val gateways = mutableListOf<FakePaceClientGateway>()
        val vm = createViewModel(vault = vault, createdGateways = gateways)

        vm.initialize()
        advanceUntilIdle()

        val state = vm.uiState.value
        assertEquals(AppRoute.PAIR, state.route)
        assertEquals(CallSessionState.IDLE, state.callSession)
        assertEquals(GatewayConnectionState.DISCONNECTED, state.connectionState)
        assertEquals(VoicePhase.DISCONNECTED, state.voicePhase)
        assertNull(state.pairedHost)
        assertTrue(gateways.isEmpty())
        assertEquals(TEST_SECRET_KEY, vault.loadOrCreateSecretKeyHex { "unused" })
    }

    @Test
    fun initializeWithSavedHostStaysIdleWithoutConnectingAndIgnoresNetworkChanges() = runTest(testDispatcher) {
        val vault = InMemoryPaceVault(
            pairedHost = StoredPairedHost(
                hostEndpointId = "ep_host_01",
                deviceId = "dev_me",
                hostName = "pace-host",
            ),
            clientNsActive = true,
        )
        val gateways = mutableListOf<FakePaceClientGateway>()
        val vm = createViewModel(vault = vault, createdGateways = gateways)

        vm.initialize()
        advanceUntilIdle()

        val state = vm.uiState.value
        assertEquals(AppRoute.WALK, state.route)
        assertEquals(CallSessionState.IDLE, state.callSession)
        assertFalse(state.isInCall)
        assertFalse(state.isCallActive)
        assertEquals(GatewayConnectionState.DISCONNECTED, state.connectionState)
        assertEquals(VoicePhase.DISCONNECTED, state.voicePhase)
        assertEquals("pace-host", state.hostName)
        assertNotNull(state.pairedHost)
        assertTrue(state.clientNsActive)
        assertNull(state.lastError)
        assertNull(vm.activeGateway.value)
        assertTrue(gateways.isEmpty())

        // Network changes while IDLE must be a no-op.
        vm.onNetworkChanged()
        advanceUntilIdle()
        assertTrue(gateways.isEmpty())
        assertEquals(CallSessionState.IDLE, vm.uiState.value.callSession)
    }

    @Test
    fun pairWithQrUriRoutesToSetupKeysWhenSetupPendingTrue() = runTest(testDispatcher) {
        val vault = InMemoryPaceVault()
        val gateways = mutableListOf<FakePaceClientGateway>()
        val vm = createViewModel(
            vault = vault,
            createdGateways = gateways,
            configureGateway = { gw ->
                gw.snapshotJson = buildSnapshotJson(setupPending = true, onboardingComplete = false)
            },
        )

        val qrUri = "pace://p1?e=ep_host_qr&t=TokenQR99&r=https%3A%2F%2Frelay.example.com%2F"
        vm.pairWithInput(qrUri)
        advanceUntilIdle()

        assertEquals(1, gateways.size)
        val gw = gateways.single()
        assertEquals(listOf(qrUri), gw.parsedUris)
        assertEquals(listOf(qrUri to "Pixel Test"), gw.pairCalls)
        assertEquals(1, gw.connectCalls.size)
        assertEquals(1, gw.snapshotCalls)
        assertEquals(listOf(false), gw.catalogRefreshFlags)
        assertNotNull(vault.loadPairedHost())
        assertSame(gw, vm.activeGateway.value)
        assertEquals(0, gw.closeCount)

        val state = vm.uiState.value
        assertEquals(AppRoute.SETUP_KEYS, state.route)
        assertEquals(CallSessionState.IDLE, state.callSession)
        assertEquals(GatewayConnectionState.CONNECTED, state.connectionState)
        assertTrue(state.setupPending)
        assertEquals("pace-host", state.hostName)
        assertNotNull(state.catalog)
        assertEquals(2, state.devices.size)
        assertNull(vm.pairingError.value)
        assertFalse(vm.isPairing.value)
    }

    @Test
    fun pairWithQrUriRoutesToIdleWalkAndDisconnectsTemporaryGatewayWhenSetupPendingFalse() = runTest(testDispatcher) {
        val vault = InMemoryPaceVault()
        val gateways = mutableListOf<FakePaceClientGateway>()
        val vm = createViewModel(
            vault = vault,
            createdGateways = gateways,
            configureGateway = { gw ->
                gw.snapshotJson = buildSnapshotJson(setupPending = false, onboardingComplete = true)
            },
        )

        vm.pairWithInput("pace://p1?e=ep_host_ready&t=ReadyToken")
        advanceUntilIdle()

        val gw = gateways.single()
        assertTrue(gw.disconnectCount >= 1)
        assertEquals(1, gw.closeCount)
        assertNull(vm.activeGateway.value)

        val state = vm.uiState.value
        assertEquals(AppRoute.WALK, state.route)
        assertEquals(CallSessionState.IDLE, state.callSession)
        assertEquals(GatewayConnectionState.DISCONNECTED, state.connectionState)
        assertEquals(VoicePhase.DISCONNECTED, state.voicePhase)
        assertFalse(state.setupPending)
        assertNotNull(state.pairedHost)
        assertEquals("pace-host", state.hostName)
        assertEquals("work/pace", state.shortWorkspaceName)
        assertEquals("sonnet-4.5", state.activeModelSlug)
        assertNotNull(state.catalog)
        assertEquals(2, state.devices.size)
        assertTrue(state.keys.isNotEmpty())
        assertTrue(state.voiceprint.enrolled)
        assertTrue(state.harnesses.isNotEmpty())
    }

    @Test
    fun manualPairingNormalizesUriAndPairsCleanly() = runTest(testDispatcher) {
        val vault = InMemoryPaceVault()
        val gateways = mutableListOf<FakePaceClientGateway>()
        val vm = createViewModel(
            vault = vault,
            createdGateways = gateways,
            configureGateway = { gw ->
                gw.snapshotJson = buildSnapshotJson(setupPending = false, onboardingComplete = true)
            },
        )

        vm.pairWithInput(rawUriOrHostId = "  ep_manual_host  ", manualCode = " abcd-23 ")
        advanceUntilIdle()

        val expectedUri = "pace://p1?e=ep_manual_host&t=ABCD-23"
        val gw = gateways.single()
        assertEquals(listOf(expectedUri), gw.parsedUris)
        assertEquals(listOf(expectedUri to "Pixel Test"), gw.pairCalls)
        assertEquals(AppRoute.WALK, vm.uiState.value.route)
        assertEquals(CallSessionState.IDLE, vm.uiState.value.callSession)
        assertEquals("ep_host_01", vault.loadPairedHost()?.hostEndpointId)
    }

    // -----------------------------------------------------------------------
    // API keys (write-only security invariant)
    // -----------------------------------------------------------------------

    @Test
    fun saveApiKeyUpdatesMaskedHintWithoutStoringRawKeyInState() = runTest(testDispatcher) {
        val (vm, gw) = createConnectedViewModel()
        val rawSecret = "sk-or-v1-super-secret-do-not-store-9876543210"
        gw.setApiKeyResponse = """
            {
              "valid": true,
              "validation_status": "verified",
              "masked_hint": "sk-or-••••3210",
              "provider": "openrouter",
              "env_key": "OPENROUTER_API_KEY"
            }
        """.trimIndent()
        gw.snapshotJson = buildSnapshotJson(
            setupPending = false,
            onboardingComplete = true,
            openRouterConfigured = true,
            openRouterHint = "sk-or-••••3210",
        )

        vm.saveApiKey(provider = "openrouter", apiKey = rawSecret, validate = true)
        advanceUntilIdle()

        assertEquals(listOf(Triple("openrouter", rawSecret, true)), gw.setApiKeyCalls)
        assertEquals("Saved and verified", vm.keyStatusFeedback.value["openrouter"])
        assertNull(vm.savingProvider.value)

        val state = vm.uiState.value
        val keyStatus = state.keys.first { it.provider == "openrouter" }
        assertTrue(keyStatus.configured)
        assertEquals("sk-or-••••3210", keyStatus.maskedHint)

        // Security invariant: raw secret must NEVER appear anywhere in PaceUiState or feedback.
        assertFalse(state.toString().contains(rawSecret))
        assertFalse(vm.keyStatusFeedback.value.toString().contains(rawSecret))
    }

    @Test
    fun saveApiKeyHandlesRpcErrorAndRedactsSecretIfEchoed() = runTest(testDispatcher) {
        val (vm, gw) = createConnectedViewModel()
        val rawSecret = "sk-or-v1-invalid-secret-key"
        gw.nextSetApiKeyError = GatewayException.Rpc(
            code = "INVALID_KEY",
            rawMessage = "Provider rejected key $rawSecret",
        )

        vm.saveApiKey(provider = "openrouter", apiKey = rawSecret, validate = true)
        advanceUntilIdle()

        val feedback = vm.keyStatusFeedback.value["openrouter"]
        assertNotNull(feedback)
        assertFalse(feedback!!.contains(rawSecret))
        assertTrue(feedback.contains("[redacted]"))
        assertFalse(vm.uiState.value.toString().contains(rawSecret))
        assertNull(vm.savingProvider.value)
    }

    // -----------------------------------------------------------------------
    // Voice actions & optimistic rollback
    // -----------------------------------------------------------------------

    @Test
    fun voiceActionsSendExpectedCommandsAndRollBackOnRpcFailure() = runTest(testDispatcher) {
        val (vm, gw) = createConnectedViewModel()

        // Start in LISTENING via host event.
        gw.emitEvent("voice.state", """{"listening_state":"listening","muted":false}""")
        assertEquals(VoicePhase.LISTENING, vm.uiState.value.voicePhase)

        // toggleMute: LISTENING -> MUTE
        vm.toggleMute()
        assertEquals(VoicePhase.MUTED, vm.uiState.value.voicePhase)
        assertTrue(vm.uiState.value.muted)
        advanceUntilIdle()
        assertEquals(GatewayVoiceAction.MUTE, gw.voiceActions.last())

        // toggleMute: MUTED -> UNMUTE
        vm.toggleMute()
        assertEquals(VoicePhase.LISTENING, vm.uiState.value.voicePhase)
        assertFalse(vm.uiState.value.muted)
        advanceUntilIdle()
        assertEquals(GatewayVoiceAction.UNMUTE, gw.voiceActions.last())

        // toggleStandby: LISTENING -> STANDBY
        vm.toggleStandby()
        assertEquals(VoicePhase.STANDBY, vm.uiState.value.voicePhase)
        advanceUntilIdle()
        assertEquals(GatewayVoiceAction.STANDBY, gw.voiceActions.last())

        // toggleStandby: STANDBY -> LISTEN
        vm.toggleStandby()
        assertEquals(VoicePhase.LISTENING, vm.uiState.value.voicePhase)
        advanceUntilIdle()
        assertEquals(GatewayVoiceAction.LISTEN, gw.voiceActions.last())

        // handlePrimaryDockAction: LISTENING -> STANDBY
        vm.handlePrimaryDockAction()
        advanceUntilIdle()
        assertEquals(GatewayVoiceAction.STANDBY, gw.voiceActions.last())
        assertEquals(VoicePhase.STANDBY, vm.uiState.value.voicePhase)

        // handlePrimaryDockAction: STANDBY -> LISTEN
        vm.handlePrimaryDockAction()
        advanceUntilIdle()
        assertEquals(GatewayVoiceAction.LISTEN, gw.voiceActions.last())
        assertEquals(VoicePhase.LISTENING, vm.uiState.value.voicePhase)

        // handlePrimaryDockAction: SPEAKING -> BARGE_IN_STOP
        gw.emitEvent("voice.state", """{"listening_state":"speaking","muted":false}""")
        assertEquals(VoicePhase.SPEAKING, vm.uiState.value.voicePhase)
        vm.handlePrimaryDockAction()
        advanceUntilIdle()
        assertEquals(GatewayVoiceAction.BARGE_IN_STOP, gw.voiceActions.last())
        assertEquals(VoicePhase.LISTENING, vm.uiState.value.voicePhase)

        // Direct bargeInStop
        gw.emitEvent("voice.state", """{"listening_state":"speaking","muted":false}""")
        vm.bargeInStop()
        advanceUntilIdle()
        assertEquals(GatewayVoiceAction.BARGE_IN_STOP, gw.voiceActions.last())

        // Failure rolls back optimistic mute state and surfaces error.
        gw.emitEvent("voice.state", """{"listening_state":"listening","muted":false}""")
        gw.nextVoiceActionError = GatewayException.Rpc("PIPELINE_BUSY", "Pipeline busy")
        vm.toggleMute()
        assertEquals(VoicePhase.MUTED, vm.uiState.value.voicePhase)
        advanceUntilIdle()

        assertEquals(VoicePhase.LISTENING, vm.uiState.value.voicePhase)
        assertFalse(vm.uiState.value.muted)
        assertEquals("Pipeline busy", vm.uiState.value.lastError)
    }

    // -----------------------------------------------------------------------
    // Noise suppression toggle
    // -----------------------------------------------------------------------

    @Test
    fun setNoiseSuppressionPersistsVaultUpdatesGatewayAndPatchesHostDenoiser() = runTest(testDispatcher) {
        val vault = InMemoryPaceVault(
            pairedHost = StoredPairedHost(
                hostEndpointId = "ep_host_01",
                deviceId = "dev_me",
                hostName = "pace-host",
            ),
            clientNsActive = false,
        )
        val (vm, gw) = createConnectedViewModel(vault = vault)

        // Switch to Client NS -> host_denoiser = "off"
        vm.setNoiseSuppression(clientNsActive = true)
        advanceUntilIdle()

        assertTrue(vault.loadClientNsActive())
        assertTrue(vm.uiState.value.clientNsActive)
        assertEquals(listOf(true), gw.clientNsValues)
        val offPatch = PaceJson.parseToJsonElement(gw.configPatches.last()).jsonObject
        assertEquals("off", offPatch["host_denoiser"]?.jsonPrimitive?.content)
        assertEquals("Client NS", vm.uiState.value.denoiserLabel)

        // Switch back to Host GTCRN -> host_denoiser = "gtcrn"
        vm.setNoiseSuppression(clientNsActive = false)
        advanceUntilIdle()

        assertFalse(vault.loadClientNsActive())
        assertFalse(vm.uiState.value.clientNsActive)
        assertEquals(listOf(true, false), gw.clientNsValues)
        val gtcrnPatch = PaceJson.parseToJsonElement(gw.configPatches.last()).jsonObject
        assertEquals("gtcrn", gtcrnPatch["host_denoiser"]?.jsonPrimitive?.content)
        assertEquals("GTCRN", vm.uiState.value.denoiserLabel)
    }

    @Test
    fun connectReconcilesClientNsWhenHostDenoiserIsOff() = runTest(testDispatcher) {
        val vault = InMemoryPaceVault(
            pairedHost = StoredPairedHost(
                hostEndpointId = "ep_host_01",
                deviceId = "dev_me",
                hostName = "pace-host",
            ),
            clientNsActive = false,
        )
        val gateways = mutableListOf<FakePaceClientGateway>()
        val vm = createViewModel(
            vault = vault,
            createdGateways = gateways,
            configureGateway = { gw ->
                gw.snapshotJson = buildSnapshotJson(
                    setupPending = false,
                    onboardingComplete = true,
                    hostDenoiser = "off",
                )
            },
        )

        vm.initialize()
        vm.joinCall()
        advanceUntilIdle()

        val gw = gateways.single()
        assertTrue(vm.uiState.value.clientNsActive)
        assertEquals("Client NS", vm.uiState.value.denoiserLabel)
        assertTrue(vault.loadClientNsActive())
        assertEquals(true, gw.clientNsValues.lastOrNull())
    }

    @Test
    fun configUpdatedReconcilesClientNsWithHostDenoiser() = runTest(testDispatcher) {
        val vault = InMemoryPaceVault(
            pairedHost = StoredPairedHost(
                hostEndpointId = "ep_host_01",
                deviceId = "dev_me",
                hostName = "pace-host",
            ),
            clientNsActive = false,
        )
        val (vm, gw) = createConnectedViewModel(vault = vault)
        assertFalse(vm.uiState.value.clientNsActive)

        gw.emitEvent(
            "config.updated",
            """{"active_config":{"audio":{"host_denoiser":"off"}}}""",
        )
        advanceUntilIdle()

        assertTrue(vm.uiState.value.clientNsActive)
        assertEquals("Client NS", vm.uiState.value.denoiserLabel)
        assertTrue(vault.loadClientNsActive())
        assertEquals(true, gw.clientNsValues.lastOrNull())

        gw.emitEvent(
            "config.updated",
            """{"active_config":{"audio":{"host_denoiser":"gtcrn"}}}""",
        )
        advanceUntilIdle()

        assertFalse(vm.uiState.value.clientNsActive)
        assertEquals("GTCRN", vm.uiState.value.denoiserLabel)
        assertFalse(vault.loadClientNsActive())
        assertEquals(false, gw.clientNsValues.lastOrNull())
    }

    @Test
    fun offlineNoiseSuppressionTogglePushesHostDenoiserOnReconnect() = runTest(testDispatcher) {
        val vault = InMemoryPaceVault(
            pairedHost = StoredPairedHost(
                hostEndpointId = "ep_host_01",
                deviceId = "dev_me",
                hostName = "pace-host",
            ),
            clientNsActive = true,
        )
        val gateways = mutableListOf<FakePaceClientGateway>()
        val vm = createViewModel(
            vault = vault,
            createdGateways = gateways,
            configureGateway = { gw ->
                gw.snapshotJson = buildSnapshotJson(
                    setupPending = false,
                    onboardingComplete = true,
                    hostDenoiser = "off",
                )
            },
        )

        // Toggle to Host GTCRN while disconnected, then join a host still configured "off".
        vm.setNoiseSuppression(clientNsActive = false)
        advanceUntilIdle()
        assertFalse(vault.loadClientNsActive())

        vm.joinCall()
        advanceUntilIdle()

        val gw = gateways.single()
        val appliedPatch = gw.configPatches.lastOrNull()?.let {
            PaceJson.parseToJsonElement(it).jsonObject
        }
        assertNotNull(appliedPatch)
        assertEquals("gtcrn", appliedPatch!!["host_denoiser"]?.jsonPrimitive?.content)
        assertFalse(vm.uiState.value.clientNsActive)
        assertEquals("gtcrn", vm.uiState.value.activeConfig.audio.hostDenoiser)
        assertEquals("GTCRN", vm.uiState.value.denoiserLabel)
    }

    @Test
    fun offlineNoiseSuppressionToggleFallsBackToHostDenoiserIfReconnectPatchFails() = runTest(testDispatcher) {
        val vault = InMemoryPaceVault(
            pairedHost = StoredPairedHost(
                hostEndpointId = "ep_host_01",
                deviceId = "dev_me",
                hostName = "pace-host",
            ),
            clientNsActive = true,
        )
        val gateways = mutableListOf<FakePaceClientGateway>()
        val vm = createViewModel(
            vault = vault,
            createdGateways = gateways,
            configureGateway = { gw ->
                gw.snapshotJson = buildSnapshotJson(
                    setupPending = false,
                    onboardingComplete = true,
                    hostDenoiser = "off",
                )
                gw.nextApplyConfigError = GatewayException.Rpc("RELOAD_FAILED", "GTCRN unavailable")
            },
        )

        vm.setNoiseSuppression(clientNsActive = false)
        advanceUntilIdle()

        vm.joinCall()
        advanceUntilIdle()

        val gw = gateways.single()
        assertTrue(vm.uiState.value.clientNsActive)
        assertEquals("off", vm.uiState.value.activeConfig.audio.hostDenoiser)
        assertEquals("Client NS", vm.uiState.value.denoiserLabel)
        assertTrue(vault.loadClientNsActive())
        assertEquals(true, gw.clientNsValues.lastOrNull())
        assertEquals("GTCRN unavailable", vm.uiState.value.lastError)
    }

    // -----------------------------------------------------------------------
    // Models, workspaces, enrollment, and devices
    // -----------------------------------------------------------------------

    @Test
    fun configEnrollmentAndDeviceActionsSendExpectedPatchesAndCalls() = runTest(testDispatcher) {
        val (vm, gw) = createConnectedViewModel()

        // selectAgentModel with structured T3 model_selection + thought_level
        vm.selectAgentModel(
            harnessId = "t3code",
            modelId = "gemini-4-neon",
            providerInstanceId = "antigravity",
            reasoningOptionId = "thought_level",
            reasoningValue = "high",
        )
        advanceUntilIdle()
        val t3Patch = PaceJson.parseToJsonElement(gw.configPatches.last()).jsonObject
        val t3Coord = t3Patch["coordinator"]!!.jsonObject
        assertEquals("t3code", t3Coord["harness"]?.jsonPrimitive?.content)
        assertEquals("gemini-4-neon", t3Coord["model"]?.jsonPrimitive?.content)
        val selObj = t3Coord["model_selection"]!!.jsonObject
        assertEquals("antigravity", selObj["instanceId"]?.jsonPrimitive?.content)
        assertEquals("gemini-4-neon", selObj["model"]?.jsonPrimitive?.content)
        assertEquals("high", selObj["options"]!!.jsonObject["thought_level"]?.jsonPrimitive?.content)

        // Switching to CLI harness clears stale T3 model_selection
        vm.selectAgentModel(harnessId = "claude", modelId = "opus")
        advanceUntilIdle()
        val cliPatch = PaceJson.parseToJsonElement(gw.configPatches.last()).jsonObject
        val cliCoord = cliPatch["coordinator"]!!.jsonObject
        assertEquals("claude", cliCoord["harness"]?.jsonPrimitive?.content)
        assertEquals("opus", cliCoord["model"]?.jsonPrimitive?.content)
        assertEquals("null", cliCoord["model_selection"].toString())

        // selectWorkspace
        vm.selectWorkspace("/workspace/work/other-repo")
        advanceUntilIdle()
        val wsPatch = PaceJson.parseToJsonElement(gw.configPatches.last()).jsonObject
        assertEquals(
            "/workspace/work/other-repo",
            wsPatch["coordinator"]!!.jsonObject["workspace_dir"]?.jsonPrimitive?.content,
        )

        // startEnrollment while muted unmutes optimistically, and rolls back mute on error.
        gw.emitEvent(
            "voice.state",
            """{"listening_state":"muted","mode":"voiceprint-smart","effective_mode":"wake-window","muted":true}""",
        )
        assertTrue(vm.uiState.value.muted)
        assertEquals(VoicePhase.MUTED, vm.uiState.value.voicePhase)

        gw.nextStartEnrollmentError = GatewayException.Rpc("ENROLL_FAILED", "CAM++ missing")
        vm.startEnrollment(profile = "owner")
        assertFalse(vm.uiState.value.muted)
        assertEquals(VoicePhase.ENROLLING, vm.uiState.value.voicePhase)
        advanceUntilIdle()
        assertTrue(vm.uiState.value.muted)
        assertEquals(VoicePhase.MUTED, vm.uiState.value.voicePhase)
        assertFalse(vm.uiState.value.enrollment.active)

        // startEnrollment while muted succeeds -> stays unmuted in ENROLLING, then cancelEnrollment.
        vm.startEnrollment(profile = "owner")
        assertFalse(vm.uiState.value.muted)
        assertEquals(VoicePhase.ENROLLING, vm.uiState.value.voicePhase)
        assertTrue(vm.uiState.value.enrollment.active)
        advanceUntilIdle()
        assertEquals(listOf("owner", "owner"), gw.enrollStartProfiles)

        vm.cancelEnrollment()
        advanceUntilIdle()
        assertEquals(1, gw.enrollCancelCount)
        assertFalse(vm.uiState.value.enrollment.active)
        assertEquals(VoicePhase.STANDBY, vm.uiState.value.voicePhase)

        // revokeDevice (another device) -> stays connected and removes it from list
        vm.revokeDevice("dev_other")
        advanceUntilIdle()
        assertEquals(listOf("dev_other"), gw.revokedDeviceIds)
        assertTrue(vm.uiState.value.isConnected)
        assertFalse(vm.uiState.value.devices.any { it.deviceId == "dev_other" })

        // revokeDevice (current device) -> transitions to REVOKED and disconnects cleanly
        vm.revokeDevice("dev_me")
        advanceUntilIdle()
        assertEquals(listOf("dev_other", "dev_me"), gw.revokedDeviceIds)
        assertEquals(GatewayConnectionState.REVOKED, vm.uiState.value.connectionState)
        assertEquals(VoicePhase.REVOKED, vm.uiState.value.voicePhase)
        assertTrue(gw.disconnectCount >= 1)
    }

    // -----------------------------------------------------------------------
    // Gateway push events & connection state callbacks
    // -----------------------------------------------------------------------

    @Test
    fun gatewayEventsAndRevokedConnectionStateUpdateUiState() = runTest(testDispatcher) {
        val (vm, gw) = createConnectedViewModel()

        gw.emitEvent(
            "voice.state",
            """{"listening_state":"listening","mode":"voiceprint-smart","effective_mode":"wake-window","muted":false,"window_remaining_ms":9000}""",
        )
        assertEquals(VoicePhase.LISTENING, vm.uiState.value.voicePhase)
        assertEquals("wake-window", vm.uiState.value.effectiveListeningMode)
        assertEquals(9_000L, vm.uiState.value.windowRemainingMs)

        gw.emitEvent(
            "voice.transcript",
            """{"role":"user","turn_id":42,"text":"Run the tests","is_final":true}""",
        )
        assertEquals(1, vm.uiState.value.turns.size)
        assertEquals(TurnRole.USER, vm.uiState.value.turns.first().role)
        assertEquals("Run the tests", vm.uiState.value.turns.first().text)

        gw.emitEvent("devices.revoked", """{"device_id":"dev_other"}""")
        assertEquals(1, vm.uiState.value.devices.size)
        assertFalse(vm.uiState.value.isRevoked)

        gw.emitConnectionState(GatewayConnectionState.REVOKED)
        assertEquals(GatewayConnectionState.REVOKED, vm.uiState.value.connectionState)
        assertEquals(VoicePhase.REVOKED, vm.uiState.value.voicePhase)
        assertTrue(vm.uiState.value.isRevoked)

        // Trailing DISCONNECTED callback must not downgrade REVOKED -> DISCONNECTED.
        gw.emitConnectionState(GatewayConnectionState.DISCONNECTED)
        assertEquals(GatewayConnectionState.REVOKED, vm.uiState.value.connectionState)
        assertEquals(VoicePhase.REVOKED, vm.uiState.value.voicePhase)
    }

    // -----------------------------------------------------------------------
    // Acoustic tape audio level gating
    // -----------------------------------------------------------------------

    @Test
    fun onAudioLevelDbAnimatesInActivePhasesAndStaysFlatInMutedAndStandby() = runTest(testDispatcher) {
        val (vm, gw) = createConnectedViewModel()

        // LISTENING animates tape
        gw.emitEvent("voice.state", """{"listening_state":"listening","muted":false}""")
        vm.onAudioLevelDb(-14f)
        assertEquals(-14f, vm.uiState.value.acousticTape.currentDb, 0.001f)
        assertTrue(vm.uiState.value.acousticTape.peakActive)

        // SPEAKING animates tape
        gw.emitEvent("voice.state", """{"listening_state":"speaking","muted":false}""")
        vm.onAudioLevelDb(-18f)
        assertEquals(-18f, vm.uiState.value.acousticTape.currentDb, 0.001f)
        assertTrue(vm.uiState.value.acousticTape.peakActive)

        // MUTED forces quiet floor -60f
        gw.emitEvent("voice.state", """{"listening_state":"muted","muted":true}""")
        vm.onAudioLevelDb(-8f)
        assertEquals(AcousticTapeState.MIN_DB, vm.uiState.value.acousticTape.currentDb, 0.001f)
        assertFalse(vm.uiState.value.acousticTape.peakActive)

        // STANDBY forces quiet floor -60f
        gw.emitEvent("voice.state", """{"listening_state":"standby","muted":false}""")
        vm.onAudioLevelDb(-10f)
        assertEquals(AcousticTapeState.MIN_DB, vm.uiState.value.acousticTape.currentDb, 0.001f)
        assertFalse(vm.uiState.value.acousticTape.peakActive)

        // Audio route updates cleanly
        vm.onAudioRouteChanged(AudioRoute.BUDS)
        assertEquals(AudioRoute.BUDS, vm.uiState.value.audioRoute)
    }

    // -----------------------------------------------------------------------
    // Unpair & reset, stats polling, and debug preview fixtures
    // -----------------------------------------------------------------------

    @Test
    fun unpairAndResetClearsVaultClosesGatewayAndReturnsToPair() = runTest(testDispatcher) {
        val vault = InMemoryPaceVault(
            pairedHost = StoredPairedHost(
                hostEndpointId = "ep_host_01",
                deviceId = "dev_me",
                hostName = "pace-host",
            ),
        )
        val (vm, gw) = createConnectedViewModel(vault = vault)
        vm.openSheet(SheetTab.SETTINGS)
        assertTrue(vm.isSheetOpen.value)

        vm.unpairAndReset()
        advanceUntilIdle()

        assertNull(vault.loadPairedHost())
        assertTrue(gw.disconnectCount >= 1)
        assertEquals(1, gw.closeCount)
        assertNull(vm.activeGateway.value)
        assertFalse(vm.isSheetOpen.value)
        assertEquals(AppRoute.PAIR, vm.uiState.value.route)
        assertEquals(GatewayConnectionState.DISCONNECTED, vm.uiState.value.connectionState)
        assertNull(vm.uiState.value.pairedHost)
    }

    @Test
    fun reinitializingAfterUnpairAndRepairPreservesSetupKeysSession() = runTest(testDispatcher) {
        val vault = InMemoryPaceVault(
            pairedHost = StoredPairedHost(
                hostEndpointId = "ep_host_01",
                deviceId = "dev_me",
                hostName = "pace-host",
            ),
        )
        val gateways = mutableListOf<FakePaceClientGateway>()
        val vm = createViewModel(
            vault = vault,
            createdGateways = gateways,
            configureGateway = { gw ->
                gw.snapshotJson = buildSnapshotJson(setupPending = true, onboardingComplete = false)
            },
        )

        vm.initialize()
        advanceUntilIdle()
        assertEquals(AppRoute.WALK, vm.uiState.value.route)

        vm.unpairAndReset()
        advanceUntilIdle()
        assertEquals(AppRoute.PAIR, vm.uiState.value.route)

        vm.pairWithInput("pace://p1?e=ep_host_qr&t=TokenQR99&r=https%3A%2F%2Frelay.example.com%2F")
        advanceUntilIdle()

        val gw = gateways.single()
        assertEquals(AppRoute.SETUP_KEYS, vm.uiState.value.route)
        assertEquals(GatewayConnectionState.CONNECTED, vm.uiState.value.connectionState)
        assertSame(gw, vm.activeGateway.value)

        // Simulating Activity recreation (e.g. rotation) calling initialize() while on SETUP_KEYS.
        vm.initialize()
        advanceUntilIdle()

        assertEquals(AppRoute.SETUP_KEYS, vm.uiState.value.route)
        assertEquals(GatewayConnectionState.CONNECTED, vm.uiState.value.connectionState)
        assertSame(gw, vm.activeGateway.value)
        assertTrue(vm.uiState.value.setupPending)
    }

    @Test
    fun initializeDefersReadyFlagUntilVaultLoadCompletesAndRestoresWalkOnFreshViewModel() = runTest(testDispatcher) {
        val storedHost = StoredPairedHost(
            hostEndpointId = "ep_host_01",
            deviceId = "dev_me",
            hostName = "pace-host",
        )
        val vault = InMemoryPaceVault(
            pairedHost = storedHost,
            clientNsActive = true,
        )
        val vm = createViewModel(vault = vault)

        assertFalse(vm.uiState.value.isInitialized)
        vm.initialize()
        assertFalse(vm.uiState.value.isInitialized)

        advanceUntilIdle()
        assertTrue(vm.uiState.value.isInitialized)
        assertEquals(AppRoute.WALK, vm.uiState.value.route)

        // Fresh ViewModel against the same persisted vault (simulating OS process death).
        val freshVm = createViewModel(vault = vault)
        assertFalse(freshVm.uiState.value.isInitialized)

        freshVm.initialize()
        advanceUntilIdle()

        val restored = freshVm.uiState.value
        assertTrue(restored.isInitialized)
        assertEquals(AppRoute.WALK, restored.route)
        assertEquals(CallSessionState.IDLE, restored.callSession)
        assertEquals(storedHost, restored.pairedHost)
        assertEquals("pace-host", restored.hostName)
        assertTrue(restored.clientNsActive)

        // unpairAndReset() keeps isInitialized == true so PairScreen stays mounted without flicker.
        freshVm.unpairAndReset()
        advanceUntilIdle()
        assertTrue(freshVm.uiState.value.isInitialized)
        assertEquals(AppRoute.PAIR, freshVm.uiState.value.route)

        // Debug preview branches keep isInitialized == true.
        val previewVm = createViewModel(vault = InMemoryPaceVault())
        assertFalse(previewVm.uiState.value.isInitialized)
        if (BuildConfig.DEBUG) {
            for (screen in listOf("walk", "idle", "sheet", "settings", "pair", "keys")) {
                previewVm.loadDebugPreviewState(screen)
                assertTrue("Expected isInitialized=true for preview '$screen'", previewVm.uiState.value.isInitialized)
            }
        }
    }

    @Test
    fun initializeRecoversToPairScreenWhenVaultThrows() = runTest(testDispatcher) {
        val throwingVault = object : com.pace.voice.data.PaceVault {
            override fun loadOrCreateSecretKeyHex(generator: () -> String): String =
                throw IllegalStateException("Keystore unavailable")
            override fun loadPairedHost(): StoredPairedHost? = null
            override fun savePairedHost(host: StoredPairedHost) = Unit
            override fun clearPairedHost() = Unit
            override fun loadClientNsActive(): Boolean = false
            override fun saveClientNsActive(active: Boolean) = Unit
        }
        val vm = PaceViewModel(
            vault = throwingVault,
            gatewayFactory = { _, listener -> FakePaceClientGateway(initialListener = listener) },
            secretKeyGenerator = { TEST_SECRET_KEY },
            deviceNameProvider = { "Pixel Test" },
            clockMs = { nowMs },
            ioDispatcher = testDispatcher,
            statsPollIntervalMs = 0L,
        )

        vm.initialize()
        advanceUntilIdle()

        val state = vm.uiState.value
        assertTrue(state.isInitialized)
        assertEquals(AppRoute.PAIR, state.route)
        assertEquals(CallSessionState.IDLE, state.callSession)
        assertEquals("Keystore unavailable", state.lastError)
    }

    @Test
    fun statsPollingUpdatesAudioStatsWhileConnectedAndStopsOnDisconnect() = runTest(testDispatcher) {
        val vault = InMemoryPaceVault(
            pairedHost = StoredPairedHost(
                hostEndpointId = "ep_host_01",
                deviceId = "dev_me",
                hostName = "pace-host",
            ),
        )
        val gateways = mutableListOf<FakePaceClientGateway>()
        val vm = createViewModel(
            vault = vault,
            createdGateways = gateways,
            statsPollIntervalMs = 1_000L,
            configureGateway = { gw ->
                gw.audioStatsValue = GatewayAudioStats(jitterMs = 3.5, packetsReceived = 100L)
            },
        )

        vm.initialize()
        runCurrent()
        assertTrue(gateways.isEmpty())
        assertEquals(CallSessionState.IDLE, vm.uiState.value.callSession)

        vm.joinCall()
        runCurrent()

        val gw = gateways.single()
        assertEquals(CallSessionState.ACTIVE, vm.uiState.value.callSession)
        assertEquals(3.5, vm.uiState.value.audioStats.jitterMs, 0.001)

        gw.audioStatsValue = GatewayAudioStats(jitterMs = 6.2, packetsReceived = 200L)
        advanceTimeBy(1_000L)
        runCurrent()
        assertEquals(6.2, vm.uiState.value.audioStats.jitterMs, 0.001)

        vm.leaveCall()
        assertEquals(CallSessionState.IDLE, vm.uiState.value.callSession)
        assertEquals(GatewayConnectionState.DISCONNECTED, vm.uiState.value.connectionState)
        assertNull(vm.activeGateway.value)
        runCurrent()
        assertTrue(gw.disconnectCount >= 1)
        assertEquals(1, gw.closeCount)

        // Further time advance should not poll again.
        val pollsAtDisconnect = gw.audioStatsCalls
        advanceTimeBy(3_000L)
        runCurrent()
        assertEquals(pollsAtDisconnect, gw.audioStatsCalls)
    }

    @Test
    fun debugPreviewLoaderPopulatesExpectedScreensWhenDebugEnabled() = runTest(testDispatcher) {
        val vm = createViewModel(vault = InMemoryPaceVault())

        vm.loadDebugPreviewState("walk")
        if (BuildConfig.DEBUG) {
            val walk = vm.uiState.value
            assertEquals(AppRoute.WALK, walk.route)
            assertEquals(CallSessionState.ACTIVE, walk.callSession)
            assertEquals("pace", walk.hostName)
            assertEquals("work/pace", walk.shortWorkspaceName)
            assertEquals(VoicePhase.LISTENING, walk.voicePhase)
            assertEquals(-18f, walk.acousticTape.currentDb, 0.001f)
            assertEquals(3, walk.turns.size)
            assertFalse(vm.isSheetOpen.value)

            vm.loadDebugPreviewState("idle")
            val idle = vm.uiState.value
            assertEquals(AppRoute.WALK, idle.route)
            assertEquals(CallSessionState.IDLE, idle.callSession)
            assertEquals(GatewayConnectionState.DISCONNECTED, idle.connectionState)
            assertEquals(VoicePhase.DISCONNECTED, idle.voicePhase)
            assertNull(idle.rttMs)
            assertTrue(idle.turns.isEmpty())
            assertFalse(vm.isSheetOpen.value)

            vm.loadDebugPreviewState("sheet")
            assertTrue(vm.isSheetOpen.value)
            assertEquals(CallSessionState.ACTIVE, vm.uiState.value.callSession)
            assertEquals(SheetTab.AUDIO, vm.uiState.value.activeSheetTab)
            assertEquals(ModelCategory.AGENT, vm.uiState.value.activeModelCategory)

            vm.loadDebugPreviewState("settings")
            assertTrue(vm.isSheetOpen.value)
            assertEquals(CallSessionState.ACTIVE, vm.uiState.value.callSession)
            assertEquals(SheetTab.SETTINGS, vm.uiState.value.activeSheetTab)

            vm.loadDebugPreviewState("keys")
            assertFalse(vm.isSheetOpen.value)
            assertEquals(AppRoute.SETUP_KEYS, vm.uiState.value.route)
            assertEquals(CallSessionState.IDLE, vm.uiState.value.callSession)

            vm.loadDebugPreviewState("pair")
            assertEquals(AppRoute.PAIR, vm.uiState.value.route)
            assertEquals(CallSessionState.IDLE, vm.uiState.value.callSession)
        }
    }

    // -----------------------------------------------------------------------
    // Lifecycle guards, StateFlow gateway tracking, and additional actions
    // -----------------------------------------------------------------------

    @Test
    fun initializeAndJoinAndLeaveAreIdempotentAndPreserveSessionLifecycle() = runTest(testDispatcher) {
        val vault = InMemoryPaceVault(
            pairedHost = StoredPairedHost(
                hostEndpointId = "ep_host_01",
                deviceId = "dev_me",
                hostName = "pace-host",
            ),
        )
        val gateways = mutableListOf<FakePaceClientGateway>()
        val vm = createViewModel(vault = vault, createdGateways = gateways)

        vm.initialize()
        advanceUntilIdle()
        assertTrue(gateways.isEmpty())
        assertEquals(AppRoute.WALK, vm.uiState.value.route)
        assertEquals(CallSessionState.IDLE, vm.uiState.value.callSession)

        // Calling joinCall() twice back-to-back creates only one gateway and one connect call.
        vm.joinCall()
        vm.joinCall()
        advanceUntilIdle()

        assertEquals(1, gateways.size)
        val firstGw = gateways.single()
        assertSame(firstGw, vm.activeGateway.value)
        assertEquals(1, firstGw.connectCalls.size)
        assertEquals(0, firstGw.closeCount)
        assertEquals(CallSessionState.ACTIVE, vm.uiState.value.callSession)

        // Calling joinCall() again while ACTIVE is a no-op.
        vm.joinCall()
        advanceUntilIdle()
        assertEquals(1, gateways.size)
        assertSame(firstGw, vm.activeGateway.value)
        assertEquals(1, firstGw.connectCalls.size)

        // Second initialize() (e.g. Activity rotation) must not tear down or reconnect.
        vm.initialize()
        advanceUntilIdle()

        assertEquals(1, gateways.size)
        assertSame(firstGw, vm.activeGateway.value)
        assertEquals(1, firstGw.connectCalls.size)
        assertEquals(0, firstGw.closeCount)
        assertEquals(GatewayConnectionState.CONNECTED, vm.uiState.value.connectionState)
        assertEquals(CallSessionState.ACTIVE, vm.uiState.value.callSession)

        // Explicit leaveCall() is idempotent and stays IDLE even after initialize().
        vm.leaveCall()
        vm.leaveCall()
        assertEquals(CallSessionState.IDLE, vm.uiState.value.callSession)
        assertEquals(GatewayConnectionState.DISCONNECTED, vm.uiState.value.connectionState)
        assertNull(vm.activeGateway.value)
        advanceUntilIdle()
        assertEquals(1, firstGw.disconnectCount)
        assertEquals(1, firstGw.closeCount)

        vm.initialize()
        advanceUntilIdle()

        assertEquals(1, gateways.size)
        assertEquals(1, firstGw.connectCalls.size)
        assertEquals(CallSessionState.IDLE, vm.uiState.value.callSession)
        assertEquals(GatewayConnectionState.DISCONNECTED, vm.uiState.value.connectionState)

        // unpairAndReset() resets initialization guard so initialize() can run again.
        vm.unpairAndReset()
        advanceUntilIdle()
        assertNull(vm.activeGateway.value)

        vm.initialize()
        advanceUntilIdle()
        assertEquals(AppRoute.PAIR, vm.uiState.value.route)
        assertEquals(CallSessionState.IDLE, vm.uiState.value.callSession)
    }

    @Test
    fun activeGatewayStateFlowEmitsOnJoinLeavePairUnpairAndSelfRevoked() = runTest(testDispatcher) {
        val vault = InMemoryPaceVault()
        val gateways = mutableListOf<FakePaceClientGateway>()
        val vm = createViewModel(vault = vault, createdGateways = gateways)

        assertNull(vm.activeGateway.value)

        // Pairing when setupPending=false disconnects temporary gateway and lands IDLE on WALK.
        vm.pairWithInput("pace://p1?e=ep_host_ready&t=ReadyToken")
        advanceUntilIdle()
        assertEquals(1, gateways.size)
        val pairGw = gateways[0]
        assertNull(vm.activeGateway.value)
        assertEquals(1, pairGw.closeCount)
        assertEquals(CallSessionState.IDLE, vm.uiState.value.callSession)

        // joinCall() emits non-null activeGateway.
        vm.joinCall()
        advanceUntilIdle()
        assertEquals(2, gateways.size)
        val joinedGw = gateways[1]
        assertSame(joinedGw, vm.activeGateway.value)
        assertEquals(CallSessionState.ACTIVE, vm.uiState.value.callSession)

        // unpairAndReset() emits null and closes gateway.
        vm.unpairAndReset()
        advanceUntilIdle()
        assertNull(vm.activeGateway.value)
        assertEquals(1, joinedGw.closeCount)

        // Re-pair + joinCall() emits new non-null activeGateway.
        vm.pairWithInput("pace://p1?e=ep_host_ready&t=ReadyToken2")
        advanceUntilIdle()
        vm.joinCall()
        advanceUntilIdle()
        assertEquals(4, gateways.size)
        val secondCallGw = gateways[3]
        assertSame(secondCallGw, vm.activeGateway.value)

        // Self-revocation detaches & closes gateway and keeps REVOKED + IDLE state.
        vm.revokeDevice("dev_me")
        advanceUntilIdle()
        assertNull(vm.activeGateway.value)
        assertEquals(1, secondCallGw.closeCount)
        assertEquals(CallSessionState.IDLE, vm.uiState.value.callSession)
        assertEquals(GatewayConnectionState.REVOKED, vm.uiState.value.connectionState)
        assertEquals(VoicePhase.REVOKED, vm.uiState.value.voicePhase)
    }

    @Test
    fun onClearedClosesActiveGatewayCleanly() = runTest(testDispatcher) {
        val vault = InMemoryPaceVault(
            pairedHost = StoredPairedHost(
                hostEndpointId = "ep_host_01",
                deviceId = "dev_me",
                hostName = "pace-host",
            ),
        )
        val gateways = mutableListOf<FakePaceClientGateway>()
        val store = ViewModelStore()
        val factory = object : ViewModelProvider.Factory {
            @Suppress("UNCHECKED_CAST")
            override fun <T : ViewModel> create(modelClass: Class<T>): T =
                createViewModel(vault = vault, createdGateways = gateways) as T
        }
        val vm = ViewModelProvider(store, factory)[PaceViewModel::class.java]

        vm.initialize()
        vm.joinCall()
        advanceUntilIdle()

        val gw = gateways.single()
        assertSame(gw, vm.activeGateway.value)
        assertEquals(0, gw.closeCount)

        store.clear()

        assertNull(vm.activeGateway.value)
        assertEquals(1, gw.closeCount)
    }

    @Test
    fun setListeningModeUpdatesStateAndRollsBackOnError() = runTest(testDispatcher) {
        val (vm, gw) = createConnectedViewModel()

        vm.setListeningMode(GatewayListeningMode.OPEN_FILTERED)
        assertEquals("open-filtered", vm.uiState.value.listeningMode)
        advanceUntilIdle()
        assertEquals(listOf(GatewayListeningMode.OPEN_FILTERED), gw.listeningModes)
        assertEquals("open-filtered", vm.uiState.value.listeningMode)

        gw.nextSetListeningModeError = GatewayException.Rpc("INVALID_MODE", "Mode not allowed")
        vm.setListeningMode(GatewayListeningMode.WAKE_WINDOW)
        assertEquals("wake-window", vm.uiState.value.listeningMode)
        advanceUntilIdle()

        assertEquals("open-filtered", vm.uiState.value.listeningMode)
        assertEquals("Mode not allowed", vm.uiState.value.lastError)
    }

    @Test
    fun selectSttModelAndSelectTtsModelSendExpectedConfigPatches() = runTest(testDispatcher) {
        val (vm, gw) = createConnectedViewModel()

        vm.selectSttModel(mode = "cloud", provider = "openrouter", modelId = "deepgram/nova-3")
        advanceUntilIdle()

        val sttPatch = PaceJson.parseToJsonElement(gw.configPatches.last()).jsonObject["stt"]!!.jsonObject
        assertEquals("cloud", sttPatch["mode"]?.jsonPrimitive?.content)
        assertEquals("openrouter", sttPatch["provider"]?.jsonPrimitive?.content)
        assertEquals("deepgram/nova-3", sttPatch["model"]?.jsonPrimitive?.content)
        assertEquals("cloud", vm.uiState.value.activeConfig.speech.stt.mode)
        assertEquals("openrouter", vm.uiState.value.activeConfig.speech.stt.provider)
        assertEquals("deepgram/nova-3", vm.uiState.value.activeConfig.speech.stt.model)

        vm.selectTtsModel(mode = "local", provider = "phonon", modelId = null, voice = "Easton")
        advanceUntilIdle()

        val ttsPatch = PaceJson.parseToJsonElement(gw.configPatches.last()).jsonObject["tts"]!!.jsonObject
        assertEquals("local", ttsPatch["mode"]?.jsonPrimitive?.content)
        assertEquals("phonon", ttsPatch["provider"]?.jsonPrimitive?.content)
        assertNull(ttsPatch["model"]?.jsonPrimitive?.contentOrNull)
        assertEquals("Easton", ttsPatch["voice"]?.jsonPrimitive?.content)
        assertEquals("local", vm.uiState.value.activeConfig.speech.tts.mode)
        assertEquals("phonon", vm.uiState.value.activeConfig.speech.tts.provider)
        assertEquals("Easton", vm.uiState.value.activeConfig.speech.tts.voice)
    }

    @Test
    fun deleteApiKeyClearsConfiguredEntryAndUpdatesFeedback() = runTest(testDispatcher) {
        val (vm, gw) = createConnectedViewModel()
        assertTrue(vm.uiState.value.keys.first { it.provider == "openrouter" }.configured)

        gw.snapshotJson = buildSnapshotJson(
            setupPending = true,
            onboardingComplete = true,
            openRouterConfigured = false,
            openRouterHint = null,
        )

        vm.deleteApiKey("openrouter")
        advanceUntilIdle()

        assertEquals(listOf("openrouter"), gw.deleteApiKeyCalls)
        assertEquals("Removed", vm.keyStatusFeedback.value["openrouter"])
        assertNull(vm.savingProvider.value)

        val keyEntry = vm.uiState.value.keys.first { it.provider == "openrouter" }
        assertFalse(keyEntry.configured)
        assertEquals("none", keyEntry.source)
        assertNull(keyEntry.maskedHint)
    }

    @Test
    fun saveApiKeySanitizesValidationStatusIfSecretEchoed() = runTest(testDispatcher) {
        val (vm, gw) = createConnectedViewModel()
        val rawSecret = "sk-or-v1-echoed-validation-secret"
        gw.setApiKeyResponse = """
            {
              "valid": false,
              "validation_status": "Rejected key $rawSecret by upstream",
              "masked_hint": "sk-or-••••cret",
              "provider": "openrouter",
              "env_key": "OPENROUTER_API_KEY"
            }
        """.trimIndent()

        vm.saveApiKey(provider = "openrouter", apiKey = rawSecret, validate = true)
        advanceUntilIdle()

        val feedback = vm.keyStatusFeedback.value["openrouter"]
        assertNotNull(feedback)
        assertFalse(feedback!!.contains(rawSecret))
        assertTrue(feedback.contains("[redacted]"))
    }

    @Test
    fun joinCallRestoresSavedHostAndRoutesToPairWhenVaultEmpty() = runTest(testDispatcher) {
        val vault = InMemoryPaceVault(
            pairedHost = StoredPairedHost(
                hostEndpointId = "ep_host_01",
                deviceId = "dev_me",
                hostName = "pace-host",
            ),
        )
        val gateways = mutableListOf<FakePaceClientGateway>()
        val vm = createViewModel(vault = vault, createdGateways = gateways)

        vm.initialize()
        advanceUntilIdle()
        assertTrue(gateways.isEmpty())

        vm.joinCall()
        advanceUntilIdle()
        val firstGw = gateways.single()
        assertSame(firstGw, vm.activeGateway.value)
        assertEquals(CallSessionState.ACTIVE, vm.uiState.value.callSession)

        vm.leaveCall()
        advanceUntilIdle()
        assertEquals(CallSessionState.IDLE, vm.uiState.value.callSession)
        assertEquals(GatewayConnectionState.DISCONNECTED, vm.uiState.value.connectionState)
        assertNull(vm.activeGateway.value)
        assertEquals(1, firstGw.closeCount)

        vm.joinCall()
        advanceUntilIdle()

        assertEquals(2, gateways.size)
        val secondGw = gateways[1]
        assertSame(secondGw, vm.activeGateway.value)
        assertEquals(CallSessionState.ACTIVE, vm.uiState.value.callSession)
        assertEquals(GatewayConnectionState.CONNECTED, vm.uiState.value.connectionState)

        // Empty vault joinCall routes back to PAIR with descriptive error.
        val emptyVm = createViewModel(vault = InMemoryPaceVault())
        emptyVm.joinCall()
        advanceUntilIdle()
        assertEquals(AppRoute.PAIR, emptyVm.uiState.value.route)
        assertEquals(CallSessionState.IDLE, emptyVm.uiState.value.callSession)
        assertEquals(GatewayConnectionState.DISCONNECTED, emptyVm.uiState.value.connectionState)
        assertNotNull(emptyVm.uiState.value.lastError)
    }

    @Test
    fun leaveCallWhileJoiningCancelsInFlightJoinAndClosesGatewayWithoutLeaking() = runTest(testDispatcher) {
        val vault = InMemoryPaceVault(
            pairedHost = StoredPairedHost(
                hostEndpointId = "ep_host_01",
                deviceId = "dev_me",
                hostName = "pace-host",
            ),
        )
        val connectGate = CompletableDeferred<Unit>()
        val gateways = mutableListOf<FakePaceClientGateway>()
        val vm = createViewModel(
            vault = vault,
            createdGateways = gateways,
            configureGateway = { gw ->
                gw.connectGate = connectGate
            },
        )

        vm.initialize()
        advanceUntilIdle()

        vm.joinCall()
        runCurrent()

        assertEquals(1, gateways.size)
        val inFlightGw = gateways.single()
        assertEquals(CallSessionState.JOINING, vm.uiState.value.callSession)
        assertEquals(GatewayConnectionState.CONNECTING, vm.uiState.value.connectionState)
        assertEquals(1, inFlightGw.connectCalls.size)

        // User leaves while join is still in flight.
        vm.leaveCall()
        assertEquals(CallSessionState.IDLE, vm.uiState.value.callSession)
        assertEquals(GatewayConnectionState.DISCONNECTED, vm.uiState.value.connectionState)
        assertEquals(VoicePhase.DISCONNECTED, vm.uiState.value.voicePhase)
        assertNull(vm.activeGateway.value)
        assertFalse(vm.uiState.value.isBusy)

        connectGate.complete(Unit)
        advanceUntilIdle()

        assertEquals(CallSessionState.IDLE, vm.uiState.value.callSession)
        assertEquals(GatewayConnectionState.DISCONNECTED, vm.uiState.value.connectionState)
        assertNull(vm.activeGateway.value)
        assertTrue(inFlightGw.disconnectCount >= 1)
        assertEquals(1, inFlightGw.closeCount)
        assertEquals(0, inFlightGw.snapshotCalls)
    }

    @Test
    fun finishSetupAndWalkRefreshesSnapshotRoutesToWalkAndActivatesCall() = runTest(testDispatcher) {
        val vault = InMemoryPaceVault()
        val gateways = mutableListOf<FakePaceClientGateway>()
        val vm = createViewModel(
            vault = vault,
            createdGateways = gateways,
            configureGateway = { gw ->
                gw.snapshotJson = buildSnapshotJson(setupPending = true, onboardingComplete = false)
            },
        )

        vm.pairWithInput("pace://p1?e=ep_host_setup&t=SetupToken")
        advanceUntilIdle()
        assertEquals(AppRoute.SETUP_KEYS, vm.uiState.value.route)
        assertEquals(CallSessionState.IDLE, vm.uiState.value.callSession)

        val gw = gateways.single()
        gw.snapshotJson = buildSnapshotJson(setupPending = false, onboardingComplete = true)

        vm.finishSetupAndWalk()
        advanceUntilIdle()

        assertEquals(AppRoute.WALK, vm.uiState.value.route)
        assertEquals(CallSessionState.ACTIVE, vm.uiState.value.callSession)
        assertFalse(vm.uiState.value.setupPending)
        assertEquals(GatewayVoiceAction.LISTEN, gw.voiceActions.last())
        assertEquals(VoicePhase.LISTENING, vm.uiState.value.voicePhase)
        assertFalse(vm.uiState.value.muted)
        assertFalse(vm.uiState.value.isBusy)
    }

    @Test
    fun connectSnapshotFailureClosesGatewayReturnsIdleWithoutAutoReconnect() = runTest(testDispatcher) {
        val vault = InMemoryPaceVault(
            pairedHost = StoredPairedHost(
                hostEndpointId = "ep_host_01",
                deviceId = "dev_me",
                hostName = "pace-host",
            ),
        )
        val gateways = mutableListOf<FakePaceClientGateway>()
        val vm = createViewModel(
            vault = vault,
            createdGateways = gateways,
            reconnectBackoffMs = listOf(1_000L, 2_000L),
            configureGateway = { gw ->
                gw.nextSnapshotError = GatewayException.Transport("Snapshot timed out")
            },
        )

        vm.initialize()
        vm.joinCall()
        advanceUntilIdle()

        val gw = gateways.single()
        assertNull(vm.activeGateway.value)
        assertEquals(1, gw.closeCount)
        assertTrue(gw.disconnectCount >= 1)
        assertEquals(CallSessionState.IDLE, vm.uiState.value.callSession)
        assertEquals(GatewayConnectionState.DISCONNECTED, vm.uiState.value.connectionState)
        assertEquals("Snapshot timed out", vm.uiState.value.lastError)

        // No auto-reconnect retries after initial join failure.
        advanceTimeBy(10_000L)
        advanceUntilIdle()
        assertEquals(1, gateways.size)
        assertEquals(CallSessionState.IDLE, vm.uiState.value.callSession)
    }

    // -----------------------------------------------------------------------
    // Auto-reconnect, network handoff, and foreground stats throttling
    // -----------------------------------------------------------------------

    @Test
    fun unexpectedDisconnectTriggersExponentialBackoffReconnectAndPreservesWalkRoute() = runTest(testDispatcher) {
        val vault = InMemoryPaceVault(
            pairedHost = StoredPairedHost(
                hostEndpointId = "ep_host_01",
                deviceId = "dev_me",
                hostName = "pace-host",
            ),
        )
        val gateways = mutableListOf<FakePaceClientGateway>()
        var createdCount = 0
        val vm = createViewModel(
            vault = vault,
            createdGateways = gateways,
            reconnectBackoffMs = listOf(1_000L, 2_000L, 4_000L),
            configureGateway = { gw ->
                createdCount += 1
                when (createdCount) {
                    1 -> gw.snapshotJson = buildSnapshotJson(setupPending = false, onboardingComplete = true)
                    2 -> gw.nextConnectError = GatewayException.Transport("Network unreachable")
                    3 -> gw.snapshotJson = buildSnapshotJson(setupPending = true, onboardingComplete = false)
                }
            },
        )

        vm.initialize()
        vm.joinCall()
        advanceUntilIdle()
        assertEquals(1, gateways.size)
        assertEquals(CallSessionState.ACTIVE, vm.uiState.value.callSession)
        assertEquals(GatewayConnectionState.CONNECTED, vm.uiState.value.connectionState)
        assertEquals(AppRoute.WALK, vm.uiState.value.route)

        // Simulate unexpected transport drop mid-walk.
        gateways[0].emitConnectionState(GatewayConnectionState.DISCONNECTED)
        assertEquals(CallSessionState.RECONNECTING, vm.uiState.value.callSession)
        assertEquals(GatewayConnectionState.DISCONNECTED, vm.uiState.value.connectionState)

        // First backoff step (1_000 ms) must not fire early.
        advanceTimeBy(999L)
        runCurrent()
        assertEquals(1, gateways.size)

        // Attempt 1 fires at 1_000 ms and fails -> remains RECONNECTING.
        advanceTimeBy(1L)
        runCurrent()
        assertEquals(2, gateways.size)
        assertEquals(CallSessionState.RECONNECTING, vm.uiState.value.callSession)
        assertEquals(GatewayConnectionState.DISCONNECTED, vm.uiState.value.connectionState)

        // Second backoff step (2_000 ms) must not fire early.
        advanceTimeBy(1_999L)
        runCurrent()
        assertEquals(2, gateways.size)

        // Attempt 2 fires at +2_000 ms, succeeds, recovers to ACTIVE, and preserves AppRoute.WALK.
        advanceTimeBy(1L)
        runCurrent()
        assertEquals(3, gateways.size)
        assertEquals(CallSessionState.ACTIVE, vm.uiState.value.callSession)
        assertEquals(GatewayConnectionState.CONNECTED, vm.uiState.value.connectionState)
        assertEquals(AppRoute.WALK, vm.uiState.value.route)
        assertSame(gateways[2], vm.activeGateway.value)

        // No trailing retries after recovery.
        advanceUntilIdle()
        assertEquals(3, gateways.size)
    }

    @Test
    fun leaveCallDuringReconnectingCancelsBackoffAndReturnsIdle() = runTest(testDispatcher) {
        val vault = InMemoryPaceVault(
            pairedHost = StoredPairedHost(
                hostEndpointId = "ep_host_01",
                deviceId = "dev_me",
                hostName = "pace-host",
            ),
        )
        val gateways = mutableListOf<FakePaceClientGateway>()
        val vm = createViewModel(
            vault = vault,
            createdGateways = gateways,
            reconnectBackoffMs = listOf(1_000L, 2_000L),
        )

        vm.initialize()
        vm.joinCall()
        advanceUntilIdle()
        assertEquals(CallSessionState.ACTIVE, vm.uiState.value.callSession)

        gateways[0].emitConnectionState(GatewayConnectionState.DISCONNECTED)
        assertEquals(CallSessionState.RECONNECTING, vm.uiState.value.callSession)

        advanceTimeBy(500L)
        runCurrent()
        vm.leaveCall()
        assertEquals(CallSessionState.IDLE, vm.uiState.value.callSession)
        assertNull(vm.activeGateway.value)

        // Backoff timer must not fire after leaveCall().
        advanceTimeBy(10_000L)
        advanceUntilIdle()
        assertEquals(1, gateways.size)
        assertEquals(CallSessionState.IDLE, vm.uiState.value.callSession)
    }

    @Test
    fun exhaustingReconnectRetriesReturnsCleanlyToIdle() = runTest(testDispatcher) {
        val vault = InMemoryPaceVault(
            pairedHost = StoredPairedHost(
                hostEndpointId = "ep_host_01",
                deviceId = "dev_me",
                hostName = "pace-host",
            ),
        )
        val gateways = mutableListOf<FakePaceClientGateway>()
        var createdCount = 0
        val vm = createViewModel(
            vault = vault,
            createdGateways = gateways,
            reconnectBackoffMs = listOf(1_000L, 2_000L),
            configureGateway = { gw ->
                createdCount += 1
                if (createdCount >= 2) {
                    gw.nextConnectError = GatewayException.Transport("Host offline")
                }
            },
        )

        vm.initialize()
        vm.joinCall()
        advanceUntilIdle()
        assertEquals(CallSessionState.ACTIVE, vm.uiState.value.callSession)

        gateways[0].emitConnectionState(GatewayConnectionState.DISCONNECTED)
        assertEquals(CallSessionState.RECONNECTING, vm.uiState.value.callSession)

        // Exhaust both retries (1s + 2s).
        advanceTimeBy(1_000L)
        runCurrent()
        assertEquals(2, gateways.size)
        assertEquals(CallSessionState.RECONNECTING, vm.uiState.value.callSession)

        advanceTimeBy(2_000L)
        runCurrent()
        assertEquals(3, gateways.size)
        assertEquals(CallSessionState.IDLE, vm.uiState.value.callSession)
        assertEquals(GatewayConnectionState.DISCONNECTED, vm.uiState.value.connectionState)
        assertNull(vm.activeGateway.value)

        // Subsequent network change must NOT auto-reconnect once back in IDLE.
        vm.onNetworkChanged()
        advanceUntilIdle()
        assertEquals(3, gateways.size)
        assertEquals(CallSessionState.IDLE, vm.uiState.value.callSession)
    }

    @Test
    fun leaveCallDisarmsAutoReconnectAndIgnoresNetworkChanges() = runTest(testDispatcher) {
        val vault = InMemoryPaceVault(
            pairedHost = StoredPairedHost(
                hostEndpointId = "ep_host_01",
                deviceId = "dev_me",
                hostName = "pace-host",
            ),
        )
        val gateways = mutableListOf<FakePaceClientGateway>()
        val vm = createViewModel(
            vault = vault,
            createdGateways = gateways,
            reconnectBackoffMs = listOf(1_000L, 2_000L),
        )

        vm.initialize()
        vm.joinCall()
        advanceUntilIdle()
        assertEquals(1, gateways.size)
        assertEquals(1, gateways.single().connectCalls.size)

        vm.leaveCall()
        advanceUntilIdle()
        assertEquals(CallSessionState.IDLE, vm.uiState.value.callSession)
        assertEquals(GatewayConnectionState.DISCONNECTED, vm.uiState.value.connectionState)
        assertNull(vm.activeGateway.value)
        assertEquals(1, gateways.size)
        assertEquals(1, gateways.single().connectCalls.size)
        assertEquals(1, gateways.single().closeCount)

        // Network changes after leaveCall must not reconnect.
        vm.onNetworkChanged()
        advanceUntilIdle()
        assertEquals(CallSessionState.IDLE, vm.uiState.value.callSession)
        assertEquals(GatewayConnectionState.DISCONNECTED, vm.uiState.value.connectionState)
        assertEquals(1, gateways.size)
        assertEquals(1, gateways.single().connectCalls.size)
        assertEquals(0, gateways.single().networkChangeCalls)
    }

    @Test
    fun revokedStateDisarmsAutoReconnectAndIgnoresNetworkChanges() = runTest(testDispatcher) {
        val vault = InMemoryPaceVault(
            pairedHost = StoredPairedHost(
                hostEndpointId = "ep_host_01",
                deviceId = "dev_me",
                hostName = "pace-host",
            ),
        )
        val gateways = mutableListOf<FakePaceClientGateway>()
        val vm = createViewModel(
            vault = vault,
            createdGateways = gateways,
            reconnectBackoffMs = listOf(1_000L, 2_000L),
        )

        vm.initialize()
        vm.joinCall()
        advanceUntilIdle()
        val gw = gateways.single()
        assertEquals(1, gw.connectCalls.size)

        gw.emitConnectionState(GatewayConnectionState.REVOKED)
        gw.emitConnectionState(GatewayConnectionState.DISCONNECTED)
        advanceUntilIdle()

        assertEquals(CallSessionState.IDLE, vm.uiState.value.callSession)
        assertEquals(GatewayConnectionState.REVOKED, vm.uiState.value.connectionState)
        assertEquals(1, gateways.size)
        assertEquals(1, gw.connectCalls.size)

        vm.onNetworkChanged()
        advanceUntilIdle()

        assertEquals(CallSessionState.IDLE, vm.uiState.value.callSession)
        assertEquals(GatewayConnectionState.REVOKED, vm.uiState.value.connectionState)
        assertEquals(1, gateways.size)
        assertEquals(1, gw.connectCalls.size)
        assertEquals(0, gw.networkChangeCalls)
    }

    @Test
    fun onNetworkChangedNotifiesWhenActiveAndReconnectsImmediatelyOnlyWhenReconnecting() = runTest(testDispatcher) {
        val vault = InMemoryPaceVault(
            pairedHost = StoredPairedHost(
                hostEndpointId = "ep_host_01",
                deviceId = "dev_me",
                hostName = "pace-host",
            ),
        )
        val gateways = mutableListOf<FakePaceClientGateway>()
        val vm = createViewModel(
            vault = vault,
            createdGateways = gateways,
            reconnectBackoffMs = listOf(10_000L, 20_000L),
        )

        vm.initialize()
        advanceUntilIdle()
        // While IDLE: no-op.
        vm.onNetworkChanged()
        runCurrent()
        assertTrue(gateways.isEmpty())

        vm.joinCall()
        advanceUntilIdle()
        val firstGw = gateways.single()
        assertEquals(CallSessionState.ACTIVE, vm.uiState.value.callSession)
        assertEquals(GatewayConnectionState.CONNECTED, vm.uiState.value.connectionState)

        // While ACTIVE + CONNECTED: notifyNetworkChanged() is called in-place without disconnecting.
        vm.onNetworkChanged()
        runCurrent()
        assertEquals(1, firstGw.networkChangeCalls)
        assertEquals(0, firstGw.disconnectCount)
        assertEquals(1, gateways.size)
        assertEquals(GatewayConnectionState.CONNECTED, vm.uiState.value.connectionState)

        // Unexpected DISCONNECTED transitions to RECONNECTING with 10s backoff; onNetworkChanged() reconnects immediately.
        firstGw.emitConnectionState(GatewayConnectionState.DISCONNECTED)
        runCurrent()
        assertEquals(CallSessionState.RECONNECTING, vm.uiState.value.callSession)
        assertEquals(GatewayConnectionState.DISCONNECTED, vm.uiState.value.connectionState)
        assertEquals(1, gateways.size)

        vm.onNetworkChanged()
        runCurrent()
        assertEquals(2, gateways.size)
        assertSame(gateways[1], vm.activeGateway.value)
        assertEquals(CallSessionState.ACTIVE, vm.uiState.value.callSession)
        assertEquals(GatewayConnectionState.CONNECTED, vm.uiState.value.connectionState)
        assertEquals(AppRoute.WALK, vm.uiState.value.route)

        advanceUntilIdle()
        assertEquals(2, gateways.size)
    }

    @Test
    fun setUiForegroundPausesAndResumesAudioStatsPolling() = runTest(testDispatcher) {
        val vault = InMemoryPaceVault(
            pairedHost = StoredPairedHost(
                hostEndpointId = "ep_host_01",
                deviceId = "dev_me",
                hostName = "pace-host",
            ),
        )
        val gateways = mutableListOf<FakePaceClientGateway>()
        val vm = createViewModel(
            vault = vault,
            createdGateways = gateways,
            statsPollIntervalMs = 1_000L,
            configureGateway = { gw ->
                gw.audioStatsValue = GatewayAudioStats(jitterMs = 3.5, packetsReceived = 100L)
            },
        )

        vm.initialize()
        vm.joinCall()
        runCurrent()
        val gw = gateways.single()
        assertEquals(3.5, vm.uiState.value.audioStats.jitterMs, 0.001)
        assertTrue(gw.audioStatsCalls >= 1)

        // Backgrounding stops audioStats() polling while connected.
        vm.setUiForeground(false)
        runCurrent()
        val pollsAtBackground = gw.audioStatsCalls
        gw.audioStatsValue = GatewayAudioStats(jitterMs = 9.1, packetsReceived = 500L)

        advanceTimeBy(5_000L)
        runCurrent()
        assertEquals(pollsAtBackground, gw.audioStatsCalls)
        assertEquals(3.5, vm.uiState.value.audioStats.jitterMs, 0.001)

        // Returning to foreground resumes audioStats() polling immediately.
        vm.setUiForeground(true)
        runCurrent()
        assertEquals(pollsAtBackground + 1, gw.audioStatsCalls)
        assertEquals(9.1, vm.uiState.value.audioStats.jitterMs, 0.001)

        advanceTimeBy(1_000L)
        runCurrent()
        assertEquals(pollsAtBackground + 2, gw.audioStatsCalls)

        vm.leaveCall()
        runCurrent()
    }

    // -----------------------------------------------------------------------
    // Helpers
    // -----------------------------------------------------------------------

    private fun createViewModel(
        vault: InMemoryPaceVault,
        createdGateways: MutableList<FakePaceClientGateway> = mutableListOf(),
        statsPollIntervalMs: Long = 0L,
        reconnectBackoffMs: List<Long> = PaceViewModel.DEFAULT_RECONNECT_BACKOFF_MS,
        configureGateway: (FakePaceClientGateway) -> Unit = {},
    ): PaceViewModel = PaceViewModel(
        vault = vault,
        gatewayFactory = { _, listener ->
            FakePaceClientGateway(initialListener = listener).also { gw ->
                configureGateway(gw)
                createdGateways += gw
            }
        },
        secretKeyGenerator = { TEST_SECRET_KEY },
        deviceNameProvider = { "Pixel Test" },
        clockMs = { nowMs },
        ioDispatcher = testDispatcher,
        statsPollIntervalMs = statsPollIntervalMs,
        reconnectBackoffMs = reconnectBackoffMs,
    )

    private fun TestScope.createConnectedViewModel(
        vault: InMemoryPaceVault = InMemoryPaceVault(
            pairedHost = StoredPairedHost(
                hostEndpointId = "ep_host_01",
                deviceId = "dev_me",
                hostName = "pace-host",
            ),
        ),
        configureGateway: (FakePaceClientGateway) -> Unit = {},
    ): Pair<PaceViewModel, FakePaceClientGateway> {
        val gateways = mutableListOf<FakePaceClientGateway>()
        val vm = createViewModel(
            vault = vault,
            createdGateways = gateways,
            configureGateway = configureGateway,
        )
        vm.initialize()
        vm.joinCall()
        advanceUntilIdle()
        return vm to gateways.single()
    }

    private class FakePaceClientGateway(
        initialListener: GatewayEventListener? = null,
    ) : PaceClientGateway {
        private var listener: GatewayEventListener? = initialListener
        private var currentState: GatewayConnectionState = GatewayConnectionState.DISCONNECTED

        val parsedUris = mutableListOf<String>()
        val pairCalls = mutableListOf<Pair<String, String>>()
        val connectCalls = mutableListOf<Pair<StoredPairedHost, Boolean>>()
        val voiceActions = mutableListOf<GatewayVoiceAction>()
        val listeningModes = mutableListOf<GatewayListeningMode>()
        val clientNsValues = mutableListOf<Boolean>()
        val hardwareDspCalls = mutableListOf<Triple<Boolean, Boolean, Boolean>>()
        val configPatches = mutableListOf<String>()
        val setApiKeyCalls = mutableListOf<Triple<String, String, Boolean>>()
        val deleteApiKeyCalls = mutableListOf<String>()
        val catalogRefreshFlags = mutableListOf<Boolean>()
        val browseWorkspacePaths = mutableListOf<String?>()
        val enrollStartProfiles = mutableListOf<String?>()
        val enrollResetProfiles = mutableListOf<String?>()
        val revokedDeviceIds = mutableListOf<String>()

        var snapshotCalls: Int = 0
        var disconnectCount: Int = 0
        var networkChangeCalls: Int = 0
        var closeCount: Int = 0
        var enrollCancelCount: Int = 0
        var audioStatsCalls: Int = 0

        var pairedHostResult: StoredPairedHost = StoredPairedHost(
            hostEndpointId = "ep_host_01",
            deviceId = "dev_me",
            hostName = "pace-host",
        )
        var snapshotJson: String = buildSnapshotJson(setupPending = false, onboardingComplete = true)
        var catalogJson: String = DEFAULT_CATALOG_JSON
        var devicesJson: String = DEFAULT_DEVICES_JSON
        var workspacesJson: String = """{"cwd":"/workspace/work","entries":[],"truncated":false}"""
        var setApiKeyResponse: String = """{"valid":true,"validation_status":"verified","masked_hint":"sk-••••9999","provider":"openrouter","env_key":"OPENROUTER_API_KEY"}"""
        var deleteApiKeyResponse: String = """{"deleted":true,"provider":"openrouter","env_key":"OPENROUTER_API_KEY"}"""
        var audioStatsValue: GatewayAudioStats = GatewayAudioStats()

        var nextVoiceActionError: GatewayException? = null
        var nextSetListeningModeError: GatewayException? = null
        var nextApplyConfigError: GatewayException? = null
        var nextSetApiKeyError: GatewayException? = null
        var nextStartEnrollmentError: GatewayException? = null
        var nextRevokeError: GatewayException? = null
        var nextSnapshotError: GatewayException? = null
        var nextConnectError: GatewayException? = null
        var connectGate: CompletableDeferred<Unit>? = null

        fun emitConnectionState(state: GatewayConnectionState) {
            currentState = state
            listener?.onConnectionStateChanged(state)
        }

        fun emitEvent(eventName: String, dataJson: String) {
            listener?.onEventJson(eventName, dataJson)
        }

        fun emitError(message: String) {
            listener?.onError(message)
        }

        override fun setListener(listener: GatewayEventListener?) {
            this.listener = listener
        }

        override fun state(): GatewayConnectionState = currentState

        override fun endpointId(): String = "ep_client_fake"

        override fun parsePairingQr(uri: String): GatewayPairingPreview {
            parsedUris += uri
            return GatewayPairingPreview(
                hostEndpointId = "ep_host_01",
                relayUrl = null,
                directAddrs = emptyList(),
                isManualCode = !uri.contains("r="),
            )
        }

        override fun pushCapturePcm16(sampleRateHz: Int, pcm16: List<Short>) = Unit

        override fun pollPlaybackPcm16(): List<Short> = emptyList()

        override fun setStreamDelayMs(delayMs: Int) = Unit

        override fun setClientNsActive(active: Boolean) {
            clientNsValues += active
        }

        override fun setHardwareDspActive(
            aecActive: Boolean,
            agcActive: Boolean,
            nsActive: Boolean,
        ) {
            hardwareDspCalls += Triple(aecActive, agcActive, nsActive)
        }

        override fun audioStats(): GatewayAudioStats {
            audioStatsCalls += 1
            return audioStatsValue
        }

        override suspend fun pairWithQr(pairingUri: String, deviceName: String): StoredPairedHost {
            pairCalls += pairingUri to deviceName
            return pairedHostResult
        }

        override suspend fun connect(host: StoredPairedHost, clientNsActive: Boolean) {
            connectCalls += host to clientNsActive
            connectGate?.await()
            nextConnectError?.let { err ->
                nextConnectError = null
                throw err
            }
            currentState = GatewayConnectionState.CONNECTED
            listener?.onConnectionStateChanged(GatewayConnectionState.CONNECTED)
        }

        override suspend fun disconnect() {
            disconnectCount += 1
            currentState = GatewayConnectionState.DISCONNECTED
            listener?.onConnectionStateChanged(GatewayConnectionState.DISCONNECTED)
        }

        override suspend fun notifyNetworkChanged() {
            networkChangeCalls += 1
        }

        override suspend fun getSnapshotJson(): String {
            snapshotCalls += 1
            nextSnapshotError?.let { err ->
                nextSnapshotError = null
                throw err
            }
            return snapshotJson
        }

        override suspend fun listDevicesJson(): String = devicesJson

        override suspend fun revokeDeviceJson(deviceId: String): String {
            revokedDeviceIds += deviceId
            nextRevokeError?.let { err ->
                nextRevokeError = null
                throw err
            }
            if (deviceId == "dev_other") {
                devicesJson = """{"devices":[{"device_id":"dev_me","name":"Pixel Test","platform":"android","is_current":true}]}"""
            }
            return """{"revoked":true,"device_id":"$deviceId"}"""
        }

        override suspend fun listKeysJson(): String = """{"keys":[]}"""

        override suspend fun setApiKeyJson(
            provider: String,
            apiKey: String,
            validate: Boolean,
        ): String {
            setApiKeyCalls += Triple(provider, apiKey, validate)
            nextSetApiKeyError?.let { err ->
                nextSetApiKeyError = null
                throw err
            }
            return setApiKeyResponse
        }

        override suspend fun deleteApiKeyJson(provider: String): String {
            deleteApiKeyCalls += provider
            return deleteApiKeyResponse
        }

        override suspend fun getModelsCatalogJson(refreshLive: Boolean): String {
            catalogRefreshFlags += refreshLive
            return catalogJson
        }

        override suspend fun browseWorkspacesJson(path: String?): String {
            browseWorkspacePaths += path
            return workspacesJson
        }

        override suspend fun applyConfigJson(patchJson: String): String {
            configPatches += patchJson
            nextApplyConfigError?.let { err ->
                nextApplyConfigError = null
                throw err
            }
            val parsed = PaceJson.parseToJsonElement(patchJson) as? JsonObject
            val hostDenoiser = parsed?.get("host_denoiser")?.jsonPrimitive?.contentOrNull ?: "gtcrn"
            val coord = parsed?.get("coordinator") as? JsonObject
            val harness = coord?.get("harness")?.jsonPrimitive?.contentOrNull ?: "t3code"
            val model = coord?.get("model")?.jsonPrimitive?.contentOrNull
                ?: "openrouter/anthropic/claude-sonnet-4.5"
            val workspace = coord?.get("workspace_dir")?.jsonPrimitive?.contentOrNull
                ?: "/workspace/work/pace"
            val stt = parsed?.get("stt") as? JsonObject
            val sttMode = stt?.get("mode")?.jsonPrimitive?.contentOrNull ?: "local"
            val sttProvider = stt?.get("provider")?.jsonPrimitive?.contentOrNull ?: "moonshine-v2-small"
            val sttModelJson = stt?.get("model")?.jsonPrimitive?.contentOrNull?.let { "\"$it\"" } ?: "null"
            val tts = parsed?.get("tts") as? JsonObject
            val ttsMode = tts?.get("mode")?.jsonPrimitive?.contentOrNull ?: "local"
            val ttsProvider = tts?.get("provider")?.jsonPrimitive?.contentOrNull ?: "pocket"
            val ttsModelJson = tts?.get("model")?.jsonPrimitive?.contentOrNull?.let { "\"$it\"" } ?: "null"
            val ttsVoiceJson = tts?.get("voice")?.jsonPrimitive?.contentOrNull?.let { "\"$it\"" } ?: "null"
            return """
                {
                  "applied": true,
                  "active_config": {
                    "speech": {
                      "stt": {
                        "mode": "$sttMode",
                        "provider": "$sttProvider",
                        "model": $sttModelJson
                      },
                      "tts": {
                        "mode": "$ttsMode",
                        "provider": "$ttsProvider",
                        "model": $ttsModelJson,
                        "voice": $ttsVoiceJson
                      }
                    },
                    "coordinator": {
                      "harness": "$harness",
                      "workspace_dir": "$workspace",
                      "model": "$model"
                    },
                    "audio": {
                      "host_denoiser": "$hostDenoiser"
                    }
                  }
                }
            """.trimIndent()
        }

        override suspend fun ensureAssetsJson(assetIds: List<String>?): String =
            """{"already_ready":true,"missing_count":0}"""

        override suspend fun cancelAssetsJson(jobId: String?): String = """{"cancelled":true}"""

        override suspend fun setVoiceStateJson(action: GatewayVoiceAction): String {
            voiceActions += action
            nextVoiceActionError?.let { err ->
                nextVoiceActionError = null
                throw err
            }
            return """{"ok":true}"""
        }

        override suspend fun setListeningModeJson(mode: GatewayListeningMode): String {
            listeningModes += mode
            nextSetListeningModeError?.let { err ->
                nextSetListeningModeError = null
                throw err
            }
            return """{"mode":"${mode.wireName}"}"""
        }

        override suspend fun startEnrollmentJson(profile: String?): String {
            enrollStartProfiles += profile
            nextStartEnrollmentError?.let { err ->
                nextStartEnrollmentError = null
                throw err
            }
            return """{"started":true}"""
        }

        override suspend fun cancelEnrollmentJson(): String {
            enrollCancelCount += 1
            return """{"cancelled":true}"""
        }

        override suspend fun resetEnrollmentJson(profile: String?): String {
            enrollResetProfiles += profile
            return """{"enrolled":false}"""
        }

        override fun close() {
            closeCount += 1
            listener = null
        }
    }

    companion object {
        private const val TEST_SECRET_KEY =
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"

        private val DEFAULT_CATALOG_JSON = """
            {
              "live_refreshed": false,
              "stt": [
                {
                  "id": "deepgram/nova-3",
                  "provider": "openrouter",
                  "mode": "cloud",
                  "label": "Deepgram Nova-3",
                  "requires_key": "OPENROUTER_API_KEY",
                  "key_configured": true
                }
              ],
              "tts": [
                {
                  "id": "phonon",
                  "provider": "phonon",
                  "mode": "local",
                  "label": "Gradium Phonon 31M",
                  "installed": true,
                  "supported_on_host": true,
                  "key_configured": true
                }
              ],
              "ddsd": [],
              "agent": [
                {
                  "id": "t3code",
                  "label": "T3 Code",
                  "available": true,
                  "models": [
                    { "id": "openrouter/anthropic/claude-sonnet-4.5", "label": "Sonnet 4.5" },
                    { "id": "google/gemini-2.5-pro", "label": "Gemini 2.5 Pro" }
                  ]
                }
              ]
            }
        """.trimIndent()

        private val DEFAULT_DEVICES_JSON = """
            {
              "devices": [
                {
                  "device_id": "dev_me",
                  "name": "Pixel Test",
                  "platform": "android",
                  "is_current": true
                },
                {
                  "device_id": "dev_other",
                  "name": "Old Phone",
                  "platform": "android",
                  "is_current": false
                }
              ]
            }
        """.trimIndent()

        private fun buildSnapshotJson(
            setupPending: Boolean,
            onboardingComplete: Boolean,
            openRouterConfigured: Boolean = !setupPending,
            openRouterHint: String? = if (!setupPending) "sk-or-••••1234" else null,
            hostDenoiser: String = "gtcrn",
        ): String {
            val hintJson = openRouterHint?.let { "\"$it\"" } ?: "null"
            return """
                {
                  "version": "0.9.4",
                  "host_name": "pace-host",
                  "host_endpoint_id": "ep_host_01",
                  "arch": "x86_64",
                  "cpu_avx2": true,
                  "onboarding_complete": $onboardingComplete,
                  "setup_pending": $setupPending,
                  "active_config": {
                    "coordinator": {
                      "harness": "t3code",
                      "workspace_dir": "/workspace/work/pace",
                      "model": "openrouter/anthropic/claude-sonnet-4.5"
                    },
                    "listening": {
                      "mode": "voiceprint-smart"
                    },
                    "audio": {
                      "host_denoiser": "$hostDenoiser"
                    }
                  },
                  "keys": [
                    {
                      "provider": "openrouter",
                      "env_key": "OPENROUTER_API_KEY",
                      "configured": $openRouterConfigured,
                      "source": "${if (openRouterConfigured) "secrets_file" else "none"}",
                      "masked_hint": $hintJson
                    }
                  ],
                  "voiceprint": {
                    "enrolled": true,
                    "profiles": [
                      { "name": "default", "clip_count": 5 }
                    ]
                  },
                  "assets": { "silero_vad": true },
                  "harnesses": [
                    { "id": "t3code", "available": true }
                  ]
                }
            """.trimIndent()
        }
    }
}
