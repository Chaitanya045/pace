package com.pace.voice.data

import kotlinx.serialization.decodeFromString
import kotlinx.serialization.json.booleanOrNull
import kotlinx.serialization.json.jsonPrimitive
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Assert.fail
import org.junit.Test

class HostModelsAndReducerTest {

    @Test
    fun decodesHostSnapshotWithExtraFutureFields() {
        val json = """
            {
              "version": "0.9.4",
              "host_name": "dev-workstation",
              "host_endpoint_id": "ep_abcdef123456",
              "arch": "x86_64",
              "cpu_avx2": true,
              "onboarding_complete": true,
              "setup_pending": false,
              "future_host_flag": "ignored_gracefully",
              "active_config": {
                "speech": {
                  "backend": "auto",
                  "stt": {
                    "mode": "cloud",
                    "provider": "openrouter",
                    "model": "deepgram/nova-3",
                    "language": "en-IN",
                    "endpoint": null,
                    "hotwords_enabled": true
                  },
                  "tts": {
                    "mode": "local",
                    "provider": "pocket",
                    "model": null,
                    "voice": "michael",
                    "endpoint": null
                  }
                },
                "listening": {
                  "mode": "voiceprint-smart",
                  "ddsd": {
                    "enabled": true,
                    "provider": "openrouter",
                    "model": "openai/gpt-oss-20b",
                    "fallback_model": "nvidia/nemotron-3.5-lightning",
                    "timeout_ms": 1400
                  }
                },
                "coordinator": {
                  "harness": "t3code",
                  "workspace_dir": "/home/dev/work/pace",
                  "model": "openrouter/anthropic/claude-sonnet-4.5",
                  "title": "PACE Voice"
                },
                "audio": {
                  "host_denoiser": "gtcrn"
                },
                "unrecognized_nested": { "x": 1 }
              },
              "keys": [
                {
                  "provider": "openrouter",
                  "env_key": "OPENROUTER_API_KEY",
                  "configured": true,
                  "source": "secrets_file",
                  "masked_hint": "sk-or-••••9876",
                  "validated_at_unix": 1735200000
                },
                {
                  "provider": "deepgram",
                  "env_key": "DEEPGRAM_API_KEY",
                  "configured": false,
                  "source": "none",
                  "masked_hint": null,
                  "validated_at_unix": null
                }
              ],
              "voiceprint": {
                "enrolled": true,
                "path": "/home/dev/.config/pace/voiceprint.json",
                "profiles": [
                  {
                    "name": "default",
                    "clip_count": 5,
                    "enrolled_at_unix": 1735100000,
                    "t_base": 0.42,
                    "t_strict": 0.61
                  }
                ]
              },
              "assets": {
                "silero_vad": true,
                "pocket_tts": true,
                "phonon_31m": false
              },
              "harnesses": [
                { "id": "t3code", "available": true, "url": "http://127.0.0.1:3773" },
                { "id": "claude", "available": true, "binary": "/usr/local/bin/claude" }
              ],
              "pending_approvals": []
            }
        """.trimIndent()

        val snapshot = PaceJson.decodeFromString<HostSnapshotDto>(json)
        assertEquals("0.9.4", snapshot.version)
        assertEquals("dev-workstation", snapshot.hostName)
        assertTrue(snapshot.cpuAvx2)
        assertTrue(snapshot.onboardingComplete)
        assertFalse(snapshot.setupPending)
        assertEquals("deepgram/nova-3", snapshot.activeConfig.speech.stt.model)
        assertEquals("michael", snapshot.activeConfig.speech.tts.voice)
        assertTrue(snapshot.activeConfig.listening.ddsd.enabled)
        assertEquals("gtcrn", snapshot.activeConfig.audio.hostDenoiser)
        assertEquals(2, snapshot.keys.size)
        assertEquals("sk-or-••••9876", snapshot.keys[0].maskedHint)
        assertTrue(snapshot.voiceprint.enrolled)
        assertEquals(5, snapshot.voiceprint.profiles.first().clipCount)
        assertTrue(snapshot.isAssetReady("pocket_tts"))
        assertFalse(snapshot.isAssetReady("phonon_31m"))
        assertEquals(2, snapshot.harnesses.size)

        val reduced = reduceHostSnapshot(
            PaceUiState(connectionState = GatewayConnectionState.CONNECTED),
            snapshot,
        )
        assertEquals(AppRoute.WALK, reduced.route)
        assertEquals("sonnet-4.5", reduced.activeModelSlug)
        assertEquals("work/pace", reduced.shortWorkspaceName)
        assertEquals("GTCRN", reduced.denoiserLabel)
        assertEquals("Opus 28k", reduced.opusBitrateLabel)
        assertTrue(reduced.isConnected)
        assertFalse(reduced.isRevoked)

        val clientNsState = reduced.copy(clientNsActive = true)
        assertEquals("Client NS", clientNsState.denoiserLabel)

        val offDenoiserState = reduced.copy(
            activeConfig = reduced.activeConfig.copy(audio = AudioConfigDto(hostDenoiser = "off")),
        )
        assertEquals("Off", offDenoiserState.denoiserLabel)

        // Reconciling a host snapshot with host_denoiser="off" enables Client NS instead of
        // leaving both sides off.
        val hostOffSnapshot = snapshot.copy(
            activeConfig = snapshot.activeConfig.copy(audio = AudioConfigDto(hostDenoiser = "off")),
        )
        val reducedHostOff = reduceHostSnapshot(
            PaceUiState(connectionState = GatewayConnectionState.CONNECTED, clientNsActive = false),
            hostOffSnapshot,
        )
        assertTrue(reducedHostOff.clientNsActive)
        assertEquals("Client NS", reducedHostOff.denoiserLabel)

        val reducedBackToGtcrn = reduceEventJson(
            state = reducedHostOff,
            eventName = "config.updated",
            dataJson = """{"active_config":{"audio":{"host_denoiser":"gtcrn"}}}""",
        )
        assertFalse(reducedBackToGtcrn.clientNsActive)
        assertEquals("GTCRN", reducedBackToGtcrn.denoiserLabel)
    }

    @Test
    fun decodesModelsCatalogDevicesAndWorkspacesWithUnknownKeys() {
        val catalogJson = """
            {
              "recommended": {
                "profile": "hybrid-openrouter",
                "listening_mode": "voiceprint-smart",
                "coordinator_harness": "t3code"
              },
              "live_refreshed": true,
              "stt": [
                {
                  "id": "deepgram/nova-3",
                  "provider": "openrouter",
                  "mode": "cloud",
                  "label": "Deepgram Nova-3 (OpenRouter)",
                  "languages": ["en-IN", "en"],
                  "installed": null,
                  "requires_key": "OPENROUTER_API_KEY",
                  "key_configured": true,
                  "badges": ["Cloud", "Recommended"],
                  "future_metric": 42
                }
              ],
              "tts": [
                {
                  "id": "phonon",
                  "provider": "phonon",
                  "mode": "local",
                  "label": "Gradium Phonon 31M Q8",
                  "voices": ["Easton", "Zoey"],
                  "installed": false,
                  "supported_on_host": true,
                  "requires_key": null,
                  "key_configured": true,
                  "badges": ["Local", "Fast"]
                }
              ],
              "ddsd": [
                {
                  "id": "openai/gpt-oss-20b",
                  "provider": "openrouter",
                  "label": "GPT-OSS 20B (OpenRouter)",
                  "requires_key": "OPENROUTER_API_KEY",
                  "key_configured": true,
                  "badges": ["Recommended", "DDSD"]
                }
              ],
              "agent": [
                {
                  "id": "t3code",
                  "label": "T3 Code",
                  "available": true,
                  "badges": ["Coordinator"],
                  "url": "http://127.0.0.1:3773",
                  "models": [
                    { "id": "gemini-4-neon", "label": "Gemini 4 Neon", "badges": ["Recommended"] }
                  ]
                }
              ]
            }
        """.trimIndent()

        val catalog = PaceJson.decodeFromString<ModelsCatalogDto>(catalogJson)
        assertTrue(catalog.liveRefreshed)
        assertEquals(1, catalog.stt.size)
        assertEquals(listOf("en-IN", "en"), catalog.stt.first().languages)
        assertEquals(true, catalog.tts.first().supportedOnHost)
        assertEquals("openai/gpt-oss-20b", catalog.ddsd.first().id)
        assertEquals("gemini-4-neon", catalog.agent.first().models.first().id)

        val stateWithCatalog = reduceModelsCatalog(PaceUiState(), catalog)
        assertEquals(catalog, stateWithCatalog.catalog)

        val devicesJson = """
            {
              "devices": [
                {
                  "device_id": "dev_pixel9",
                  "name": "Pixel 9 Pro",
                  "platform": "android",
                  "paired_at_unix": 1735000000,
                  "last_seen_unix": 1735200000,
                  "is_current": true,
                  "extra": "ignored"
                },
                {
                  "device_id": "dev_tablet",
                  "name": "Pixel Tablet",
                  "platform": "android",
                  "paired_at_unix": 1735001000,
                  "last_seen_unix": 1735100000,
                  "is_current": false
                }
              ]
            }
        """.trimIndent()
        val devices = PaceJson.decodeFromString<DevicesListResponseDto>(devicesJson)
        assertEquals(2, devices.devices.size)
        assertTrue(devices.devices[0].isCurrent)
        assertFalse(devices.devices[1].isCurrent)

        val workspacesJson = """
            {
              "cwd": "/home/dev/work",
              "entries": [
                { "name": "pace", "path": "/home/dev/work/pace", "is_git_repo": true },
                { "name": "notes", "path": "/home/dev/work/notes", "is_git_repo": false }
              ],
              "truncated": false
            }
        """.trimIndent()
        val workspaces = PaceJson.decodeFromString<WorkspacesBrowseResponseDto>(workspacesJson)
        assertEquals("/home/dev/work", workspaces.cwd)
        assertEquals(2, workspaces.entries.size)
        assertTrue(workspaces.entries[0].isGitRepo)
        assertFalse(workspaces.truncated)
    }

    @Test
    fun reducesVoiceStateAndMutedTransitions() {
        var state = PaceUiState(
            connectionState = GatewayConnectionState.CONNECTED,
            setupPending = true,
            voicePhase = VoicePhase.SETUP_NEEDED,
        )

        state = reduceEventJson(
            state = state,
            eventName = "voice.state",
            dataJson = """
                {
                  "listening_state": "listening",
                  "mode": "voiceprint-smart",
                  "effective_mode": "wake-window",
                  "muted": false,
                  "window_remaining_ms": 12000,
                  "extra_field": 123
                }
            """.trimIndent(),
            nowMs = 1_000L,
        )
        assertEquals(VoicePhase.LISTENING, state.voicePhase)
        assertFalse(state.muted)
        assertFalse(state.setupPending)
        assertEquals("voiceprint-smart", state.listeningMode)
        assertEquals("wake-window", state.effectiveListeningMode)
        assertEquals(12_000L, state.windowRemainingMs)

        state = reduceEventJson(
            state = state,
            eventName = "voice.state",
            dataJson = """
                {
                  "listening_state": "active",
                  "mode": "voiceprint-smart",
                  "effective_mode": "voiceprint-smart",
                  "muted": true,
                  "window_remaining_ms": null
                }
            """.trimIndent(),
            nowMs = 2_000L,
        )
        assertEquals(VoicePhase.MUTED, state.voicePhase)
        assertTrue(state.muted)
        assertNull(state.windowRemainingMs)

        state = reduceEventJson(
            state = state,
            eventName = "voice.state",
            dataJson = """
                {
                  "listening_state": "speaking",
                  "mode": "voiceprint-smart",
                  "effective_mode": "voiceprint-smart",
                  "muted": false
                }
            """.trimIndent(),
            nowMs = 3_000L,
        )
        assertEquals(VoicePhase.SPEAKING, state.voicePhase)
        assertFalse(state.muted)
    }

    @Test
    fun reducesStreamingTranscriptTurnsAndDeduplicatesEmptyText() {
        var state = PaceUiState(
            activeConfig = ActiveConfigDto(
                coordinator = CoordinatorConfigDto(
                    harness = "t3code",
                    model = "gemini-4-neon",
                ),
            ),
        )

        // Empty / whitespace-only transcript must be ignored.
        state = reduceEventJson(
            state = state,
            eventName = "voice.transcript",
            dataJson = """{"role":"user","turn_id":7,"text":"   ","is_final":false}""",
            nowMs = 100L,
        )
        assertTrue(state.turns.isEmpty())

        // Streaming partial assistant turn (is_final = false).
        state = reduceEventJson(
            state = state,
            eventName = "voice.transcript",
            dataJson = """{"role":"assistant","turn_id":7,"text":"Checking the build","is_final":false}""",
            nowMs = 200L,
        )
        assertEquals(1, state.turns.size)
        assertEquals(TurnRole.ASSISTANT, state.turns[0].role)
        assertEquals("@gemini-4-neon", state.turns[0].authorHandle)
        assertEquals("Checking the build", state.turns[0].text)
        assertFalse(state.turns[0].isFinal)
        assertEquals(200L, state.turns[0].timestampMs)

        // Final update for same turn_id + role merges in place and preserves original timestamp.
        state = reduceEventJson(
            state = state,
            eventName = "voice.transcript",
            dataJson = """{"role":"assistant","turn_id":7,"text":"Checking the build now. All tests pass.","is_final":true,"ttfa_ms":310.5}""",
            nowMs = 500L,
        )
        assertEquals(1, state.turns.size)
        assertEquals("Checking the build now. All tests pass.", state.turns[0].text)
        assertTrue(state.turns[0].isFinal)
        assertEquals(200L, state.turns[0].timestampMs)

        // Same turn_id but different role ("user") creates a distinct turn.
        state = reduceEventJson(
            state = state,
            eventName = "voice.transcript",
            dataJson = """{"role":"user","turn_id":7,"text":"Run the tests","is_final":true,"stt_ms":145.0,"ddsd_decision":"accept"}""",
            nowMs = 600L,
        )
        assertEquals(2, state.turns.size)
        assertEquals(TurnRole.USER, state.turns[1].role)
        assertEquals("@voice", state.turns[1].authorHandle)
        assertEquals("Run the tests", state.turns[1].text)
    }

    @Test
    fun reducesDevicesRevokedKeysUpdatedEnrollmentAndAssetsCompletion() {
        var state = PaceUiState(
            connectionState = GatewayConnectionState.CONNECTED,
            voicePhase = VoicePhase.ACTIVE,
            pairedHost = StoredPairedHost(
                hostEndpointId = "ep_host",
                deviceId = "dev_me",
                hostName = "workstation",
            ),
            keys = listOf(
                ApiKeyStatusDto(
                    provider = "openrouter",
                    envKey = "OPENROUTER_API_KEY",
                    configured = false,
                    source = "none",
                ),
            ),
            catalog = ModelsCatalogDto(
                stt = listOf(
                    SttModelEntryDto(
                        id = "deepgram/nova-3",
                        provider = "openrouter",
                        mode = "cloud",
                        label = "Deepgram Nova-3",
                        requiresKey = "OPENROUTER_API_KEY",
                        keyConfigured = false,
                    ),
                ),
            ),
            devices = listOf(
                PairedDeviceDto(deviceId = "dev_me", name = "My Phone", isCurrent = true),
                PairedDeviceDto(deviceId = "dev_other", name = "Old Phone", isCurrent = false),
            ),
        )

        // keys.updated marks key configured and updates catalog readiness.
        state = reduceEventJson(
            state = state,
            eventName = "keys.updated",
            dataJson = """
                {
                  "provider": "openrouter",
                  "env_key": "OPENROUTER_API_KEY",
                  "configured": true,
                  "masked_hint": "sk-or-••••1234",
                  "validation_status": "verified"
                }
            """.trimIndent(),
            nowMs = 1_735_200_000_000L,
        )
        val openRouterKey = state.keys.first { it.provider == "openrouter" }
        assertTrue(openRouterKey.configured)
        assertEquals("sk-or-••••1234", openRouterKey.maskedHint)
        assertEquals(1_735_200_000L, openRouterKey.validatedAtUnix)
        assertTrue(state.catalog!!.stt.first().keyConfigured)

        // voice.enroll.progress active -> completed updates enrollment and voiceprint.
        state = reduceEventJson(
            state = state,
            eventName = "voice.enroll.progress",
            dataJson = """
                {
                  "status": "clip_accepted",
                  "clip_index": 3,
                  "target_clips": 5,
                  "voiced_ms": 2100,
                  "message": "Got it, 3 of 5."
                }
            """.trimIndent(),
        )
        assertTrue(state.enrollment.active)
        assertEquals(3, state.enrollment.clipIndex)
        assertEquals(VoicePhase.ENROLLING, state.voicePhase)

        state = reduceEventJson(
            state = state,
            eventName = "voice.enroll.progress",
            dataJson = """
                {
                  "status": "completed",
                  "clip_index": 5,
                  "target_clips": 5,
                  "loo_mean": 0.78,
                  "t_base": 0.45,
                  "t_strict": 0.62,
                  "message": "Voice enrollment complete."
                }
            """.trimIndent(),
        )
        assertFalse(state.enrollment.active)
        assertTrue(state.voiceprint.enrolled)
        assertEquals(VoicePhase.ACTIVE, state.voicePhase)

        // assets.progress downloading -> completed clears banner and updates asset readiness.
        state = reduceEventJson(
            state = state,
            eventName = "assets.progress",
            dataJson = """
                {
                  "job_id": "dl_1",
                  "asset_id": "pocket-tts",
                  "asset_index": 0,
                  "asset_count": 2,
                  "stage": "downloading",
                  "bytes_done": 500,
                  "bytes_total": 1000
                }
            """.trimIndent(),
        )
        assertNotNull(state.assetDownload)
        assertEquals(0.5f, state.assetDownload!!.progressFraction!!, 0.001f)

        state = reduceEventJson(
            state = state,
            eventName = "assets.progress",
            dataJson = """
                {
                  "job_id": "dl_1",
                  "asset_id": "",
                  "asset_index": 2,
                  "asset_count": 2,
                  "stage": "completed",
                  "bytes_done": 0,
                  "bytes_total": null,
                  "assets": { "pocket_tts": true }
                }
            """.trimIndent(),
        )
        assertNull(state.assetDownload)
        assertEquals(true, state.assets["pocket_tts"]?.jsonPrimitive?.booleanOrNull)

        // voice.voiceprint.updated clears enrolled status when remaining_profiles is empty.
        state = reduceEventJson(
            state = state,
            eventName = "voice.voiceprint.updated",
            dataJson = """{"enrolled":false,"remaining_profiles":[]}""",
        )
        assertFalse(state.voiceprint.enrolled)
        assertTrue(state.voiceprint.profiles.isEmpty())

        // voice.voiceprint.updated with full profiles array populates metadata immediately on completion.
        state = reduceEventJson(
            state = state,
            eventName = "voice.voiceprint.updated",
            dataJson = """
                {
                  "enrolled": true,
                  "active_profile": "owner",
                  "remaining_profiles": ["owner"],
                  "profiles": [
                    {
                      "name": "owner",
                      "clip_count": 5,
                      "enrolled_at_unix": 1735200000,
                      "t_base": 0.51,
                      "t_strict": 0.56
                    }
                  ]
                }
            """.trimIndent(),
        )
        assertTrue(state.voiceprint.enrolled)
        assertEquals(1, state.voiceprint.profiles.size)
        assertEquals("owner", state.voiceprint.profiles.first().name)
        assertEquals(5, state.voiceprint.profiles.first().clipCount)

        // Active voice.enroll.progress clears muted so capture audio streams during enrollment.
        state = state.copy(muted = true, voicePhase = VoicePhase.MUTED)
        state = reduceEventJson(
            state = state,
            eventName = "voice.enroll.progress",
            dataJson = """
                {
                  "status": "prompt",
                  "clip_index": 0,
                  "target_clips": 5,
                  "message": "Clip 1 of 5."
                }
            """.trimIndent(),
        )
        assertFalse(state.muted)
        assertEquals(VoicePhase.ENROLLING, state.voicePhase)

        // config.updated reconciles clientNsActive with host_denoiser so host_denoiser="off"
        // enables Client NS instead of leaving both sides off; malformed JSON is ignored.
        state = reduceEventJson(
            state = state,
            eventName = "config.updated",
            dataJson = """{"active_config":{"listening":{"mode":"wake-window"},"audio":{"host_denoiser":"off"}}}""",
        )
        assertEquals("wake-window", state.listeningMode)
        assertTrue(state.clientNsActive)
        assertEquals("Client NS", state.denoiserLabel)

        state = reduceEventJson(
            state = state,
            eventName = "notice",
            dataJson = """{"title":"Reload ready","body":"Speech pipeline restarted."}""",
            nowMs = 999L,
        )
        assertEquals("Reload ready", state.notice?.title)
        assertEquals(state, reduceEventJson(state, "voice.state", "{broken json"))

        // Revoking another device removes it without revoking current session.
        state = state.copy(callSession = CallSessionState.ACTIVE)
        assertTrue(state.isInCall)
        assertTrue(state.isCallActive)
        state = reduceEventJson(
            state = state,
            eventName = "devices.revoked",
            dataJson = """{"device_id":"dev_other"}""",
        )
        assertEquals(1, state.devices.size)
        assertFalse(state.isRevoked)
        assertEquals(CallSessionState.ACTIVE, state.callSession)

        // Revoking current device transitions state to REVOKED and clears callSession to IDLE.
        state = reduceEventJson(
            state = state,
            eventName = "devices.revoked",
            dataJson = """{"device_id":"dev_me"}""",
        )
        assertTrue(state.devices.isEmpty())
        assertTrue(state.isRevoked)
        assertEquals(CallSessionState.IDLE, state.callSession)
        assertFalse(state.isInCall)
        assertFalse(state.isCallActive)
        assertEquals(GatewayConnectionState.REVOKED, state.connectionState)
        assertEquals(VoicePhase.REVOKED, state.voicePhase)
    }

    @Test
    fun callSessionHelpersAndRevokedConnectionReducerTransitionCleanly() {
        val idle = PaceUiState()
        assertEquals(CallSessionState.IDLE, idle.callSession)
        assertFalse(idle.isInCall)
        assertFalse(idle.isCallActive)

        val joining = idle.copy(callSession = CallSessionState.JOINING)
        assertTrue(joining.isInCall)
        assertFalse(joining.isCallActive)

        val active = idle.copy(
            callSession = CallSessionState.ACTIVE,
            connectionState = GatewayConnectionState.CONNECTED,
            voicePhase = VoicePhase.LISTENING,
        )
        assertTrue(active.isInCall)
        assertTrue(active.isCallActive)

        val reconnecting = active.copy(callSession = CallSessionState.RECONNECTING)
        assertTrue(reconnecting.isInCall)
        assertFalse(reconnecting.isCallActive)

        // Pure reduceConnectionState preserves callSession on normal transitions,
        // and resets callSession to IDLE on REVOKED.
        val disconnected = reduceConnectionState(active, GatewayConnectionState.DISCONNECTED)
        assertEquals(CallSessionState.ACTIVE, disconnected.callSession)
        assertEquals(VoicePhase.DISCONNECTED, disconnected.voicePhase)

        val revoked = reduceConnectionState(active, GatewayConnectionState.REVOKED)
        assertEquals(CallSessionState.IDLE, revoked.callSession)
        assertEquals(GatewayConnectionState.REVOKED, revoked.connectionState)
        assertEquals(VoicePhase.REVOKED, revoked.voicePhase)
        assertFalse(revoked.isInCall)
    }

    @Test
    fun buildsAndNormalizesManualAndQrPairingUris() {
        val manual = buildManualPairingUri(
            hostEndpointId = "  endpoint12345  ",
            manualCode = " abcd-23 ",
        )
        assertEquals("pace://p1?e=endpoint12345&t=ABCD-23", manual)

        val manualWithExtras = buildManualPairingUri(
            hostEndpointId = "ep_abc",
            manualCode = "xy 12 9z",
            relayUrl = " https://relay.example.com/ ",
            directAddrs = listOf("  ", "192.168.1.5:5555"),
        )
        assertEquals(
            "pace://p1?e=ep_abc&t=XY129Z&r=https%3A%2F%2Frelay.example.com%2F&a=192.168.1.5%3A5555",
            manualWithExtras,
        )

        val manualOmitsBlankOptionalParams = buildManualPairingUri(
            hostEndpointId = "ep_abc",
            manualCode = "abcd-ef",
            relayUrl = "   ",
            directAddrs = listOf("", "  "),
        )
        assertEquals("pace://p1?e=ep_abc&t=ABCD-EF", manualOmitsBlankOptionalParams)

        val qrPassthrough = parseManualOrQrInput(
            rawUriOrHostId = "  pace://p1?e=ep_abc&t=TokenValue123&r=https%3A%2F%2Frelay.example.com%2F  ",
        )
        assertEquals(
            "pace://p1?e=ep_abc&t=TokenValue123&r=https%3A%2F%2Frelay.example.com%2F",
            qrPassthrough,
        )

        val manualViaParse = parseManualOrQrInput(
            rawUriOrHostId = "ep_abc",
            manualCode = "k9m2-p4",
        )
        assertEquals("pace://p1?e=ep_abc&t=K9M2-P4", manualViaParse)

        assertIllegalArgument { buildManualPairingUri("   ", "ABCD-23") }
        assertIllegalArgument { buildManualPairingUri("ep_abc", "   ") }
        assertIllegalArgument { buildManualPairingUri("ep abc", "ABCD-23") }
        assertIllegalArgument { parseManualOrQrInput("   ") }
        assertIllegalArgument { parseManualOrQrInput("pace://p2?e=ep_abc&t=123") }
        assertIllegalArgument { parseManualOrQrInput("pace://p1?") }
        assertIllegalArgument { parseManualOrQrInput("pace://p1?e=ep_abc&t=bad token") }
    }

    @Test
    fun filtersDdsdIgnoredTranscriptsAndIgnoresStaleAssetCancel() {
        val ignored = reduceEventJson(
            state = PaceUiState(),
            eventName = "voice.transcript",
            dataJson = """
                {
                  "role": "user",
                  "turn_id": 0,
                  "text": "Pass me the coffee",
                  "is_final": true,
                  "ddsd_decision": "ignore"
                }
            """.trimIndent(),
            nowMs = 1_000L,
        )
        assertTrue(ignored.turns.isEmpty())

        val activeDl = PaceUiState(
            assetDownload = AssetDownloadState(
                jobId = "dl_new",
                assetId = "pocket-tts",
                assetIndex = 0,
                assetCount = 1,
                stage = "downloading",
                bytesDone = 512L,
                bytesTotal = 1024L,
                error = null,
            ),
        )
        val afterStaleCancel = reduceEventJson(
            state = activeDl,
            eventName = "assets.progress",
            dataJson = """
                {
                  "job_id": "dl_old",
                  "asset_id": "moonshine-v2-small",
                  "asset_index": 0,
                  "asset_count": 1,
                  "stage": "cancelled",
                  "bytes_done": 0,
                  "bytes_total": null
                }
            """.trimIndent(),
            nowMs = 2_000L,
        )
        assertEquals("dl_new", afterStaleCancel.assetDownload?.jobId)
    }

    @Test
    fun acousticTapeMaintainsFixedWidthAndPeakGate() {
        val initial = AcousticTapeState()
        assertEquals(44, initial.samplesDb.size)
        assertFalse(initial.peakActive)

        val quiet = initial.pushSample(-42f)
        assertEquals(44, quiet.samplesDb.size)
        assertEquals(-42f, quiet.currentDb, 0.001f)
        assertFalse(quiet.peakActive)

        val loud = quiet.pushSample(-12f)
        assertEquals(44, loud.samplesDb.size)
        assertEquals(-12f, loud.currentDb, 0.001f)
        assertTrue(loud.peakActive)
    }

    @Test
    fun decodesT3LiveCatalogReasoningOptionsAndCoordinatorModelSelection() {
        val catalogJson = """
            {
              "live_refreshed": false,
              "agent": [
                {
                  "id": "t3code",
                  "label": "T3 Code",
                  "available": true,
                  "models": [
                    {
                      "id": "gemini-4-neon",
                      "label": "Gemini Neon",
                      "provider_instance_id": "antigravity",
                      "provider_label": "Antigravity",
                      "badges": ["Antigravity", "Default"],
                      "reasoning_option": {
                        "id": "thought_level",
                        "label": "Thinking Level",
                        "default_value": "high",
                        "values": [
                          { "id": "low", "label": "Low" },
                          { "id": "medium", "label": "Medium" },
                          { "id": "high", "label": "High" },
                          { "id": "xhigh", "label": "Extra" }
                        ]
                      }
                    }
                  ]
                }
              ]
            }
        """.trimIndent()
        val catalog = PaceJson.decodeFromString<ModelsCatalogDto>(catalogJson)
        val neon = catalog.agent.single().models.single()
        assertEquals("antigravity", neon.providerInstanceId)
        assertEquals("thought_level", neon.reasoningOption?.id)
        assertEquals("high", neon.reasoningOption?.defaultValue)
        assertEquals(listOf("low", "medium", "high", "xhigh"), neon.reasoningOption?.values?.map { it.id })

        val cfgJson = """
            {
              "coordinator": {
                "harness": "t3code",
                "model": "gemini-4-neon",
                "model_selection": {
                  "instanceId": "antigravity",
                  "model": "gemini-4-neon",
                  "options": { "thought_level": "high" }
                }
              }
            }
        """.trimIndent()
        val activeCfg = PaceJson.decodeFromString<ActiveConfigDto>(cfgJson)
        assertEquals("antigravity", activeCfg.coordinator.modelSelection?.instanceId)
        assertEquals("gemini-4-neon", activeCfg.coordinator.modelSelection?.model)
        assertEquals("high", activeCfg.coordinator.modelSelection?.optionValue("thought_level"))
        assertEquals("high", activeCfg.coordinator.modelSelection?.firstReasoningValue())
    }

    private fun assertIllegalArgument(block: () -> Unit) {
        try {
            block()
            fail("Expected IllegalArgumentException")
        } catch (_: IllegalArgumentException) {
            // Expected
        }
    }
}
