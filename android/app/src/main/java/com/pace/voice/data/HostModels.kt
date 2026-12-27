package com.pace.voice.data

import kotlinx.serialization.ExperimentalSerializationApi
import kotlinx.serialization.SerialName
import kotlinx.serialization.Serializable
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.booleanOrNull
import kotlinx.serialization.json.contentOrNull
import kotlinx.serialization.json.jsonPrimitive

/**
 * Shared JSON serializer configured for forward compatibility with newer PACE host versions.
 */
@OptIn(ExperimentalSerializationApi::class)
val PaceJson: Json = Json {
    ignoreUnknownKeys = true
    explicitNulls = false
    coerceInputValues = true
}

// ---------------------------------------------------------------------------
// host.get_snapshot & active_config
// ---------------------------------------------------------------------------

@Serializable
data class HostSnapshotDto(
    @SerialName("version") val version: String = "",
    @SerialName("host_name") val hostName: String = "",
    @SerialName("host_endpoint_id") val hostEndpointId: String = "",
    @SerialName("arch") val arch: String = "",
    @SerialName("cpu_avx2") val cpuAvx2: Boolean = false,
    @SerialName("onboarding_complete") val onboardingComplete: Boolean = false,
    @SerialName("setup_pending") val setupPending: Boolean = false,
    @SerialName("active_config") val activeConfig: ActiveConfigDto = ActiveConfigDto(),
    @SerialName("keys") val keys: List<ApiKeyStatusDto> = emptyList(),
    @SerialName("voiceprint") val voiceprint: VoiceprintSummaryDto = VoiceprintSummaryDto(),
    @SerialName("assets") val assets: JsonObject = JsonObject(emptyMap()),
    @SerialName("harnesses") val harnesses: List<HarnessStatusDto> = emptyList(),
) {
    fun isAssetReady(assetKey: String): Boolean =
        assets[assetKey]?.jsonPrimitive?.booleanOrNull == true
}

@Serializable
data class ActiveConfigDto(
    @SerialName("speech") val speech: SpeechConfigDto = SpeechConfigDto(),
    @SerialName("listening") val listening: ListeningConfigDto = ListeningConfigDto(),
    @SerialName("coordinator") val coordinator: CoordinatorConfigDto = CoordinatorConfigDto(),
    @SerialName("audio") val audio: AudioConfigDto = AudioConfigDto(),
    @SerialName("ack_policy") val ackPolicy: String? = null,
    @SerialName("approval_policy") val approvalPolicy: String? = null,
)

@Serializable
data class SpeechConfigDto(
    @SerialName("backend") val backend: String = "auto",
    @SerialName("stt") val stt: SttConfigDto = SttConfigDto(),
    @SerialName("tts") val tts: TtsConfigDto = TtsConfigDto(),
)

@Serializable
data class SttConfigDto(
    @SerialName("mode") val mode: String = "local",
    @SerialName("provider") val provider: String = "moonshine-v2-small",
    @SerialName("model") val model: String? = null,
    @SerialName("language") val language: String? = null,
    @SerialName("endpoint") val endpoint: String? = null,
    @SerialName("hotwords_enabled") val hotwordsEnabled: Boolean? = null,
)

@Serializable
data class TtsConfigDto(
    @SerialName("mode") val mode: String = "local",
    @SerialName("provider") val provider: String = "pocket",
    @SerialName("model") val model: String? = null,
    @SerialName("voice") val voice: String? = null,
    @SerialName("endpoint") val endpoint: String? = null,
)

@Serializable
data class ListeningConfigDto(
    @SerialName("mode") val mode: String = "voiceprint-smart",
    @SerialName("ddsd") val ddsd: DdsdConfigDto = DdsdConfigDto(),
)

@Serializable
data class DdsdConfigDto(
    @SerialName("enabled") val enabled: Boolean = true,
    @SerialName("provider") val provider: String = "openrouter",
    @SerialName("model") val model: String = "openai/gpt-oss-20b",
    @SerialName("fallback_model") val fallbackModel: String = "nvidia/nemotron-3.5-lightning",
    @SerialName("timeout_ms") val timeoutMs: Long = 1500L,
    @SerialName("endpoint") val endpoint: String? = null,
)

@Serializable
data class T3ModelSelectionDto(
    @SerialName("instanceId") val instanceId: String = "",
    @SerialName("model") val model: String = "",
    @SerialName("options") val options: JsonObject? = null,
) {
    fun optionValue(optionId: String): String? =
        options?.get(optionId)?.jsonPrimitive?.contentOrNull?.trim()?.ifEmpty { null }

    fun firstReasoningValue(): String? =
        listOf("thought_level", "effort", "reasoningEffort", "variant")
            .firstNotNullOfOrNull { optionValue(it) }
}

@Serializable
data class CoordinatorConfigDto(
    @SerialName("harness") val harness: String = "t3code",
    @SerialName("workspace_dir") val workspaceDir: String? = null,
    @SerialName("model") val model: String? = null,
    @SerialName("title") val title: String = "PACE Voice",
    @SerialName("model_selection") val modelSelection: T3ModelSelectionDto? = null,
)

@Serializable
data class AudioConfigDto(
    @SerialName("host_denoiser") val hostDenoiser: String = "gtcrn",
)

@Serializable
data class ApiKeyStatusDto(
    @SerialName("provider") val provider: String,
    @SerialName("env_key") val envKey: String = "",
    @SerialName("configured") val configured: Boolean = false,
    @SerialName("source") val source: String = "none",
    @SerialName("masked_hint") val maskedHint: String? = null,
    @SerialName("validated_at_unix") val validatedAtUnix: Long? = null,
)

@Serializable
data class VoiceprintSummaryDto(
    @SerialName("enrolled") val enrolled: Boolean = false,
    @SerialName("active_profile") val activeProfile: String? = null,
    @SerialName("path") val path: String? = null,
    @SerialName("profiles") val profiles: List<VoiceprintProfileDto> = emptyList(),
)

@Serializable
data class VoiceprintProfileDto(
    @SerialName("name") val name: String,
    @SerialName("clip_count") val clipCount: Int = 0,
    @SerialName("enrolled_at_unix") val enrolledAtUnix: Long = 0L,
    @SerialName("t_base") val tBase: Float = 0f,
    @SerialName("t_strict") val tStrict: Float = 0f,
)

@Serializable
data class HarnessStatusDto(
    @SerialName("id") val id: String,
    @SerialName("available") val available: Boolean = false,
    @SerialName("binary") val binary: String? = null,
    @SerialName("url") val url: String? = null,
)

// ---------------------------------------------------------------------------
// models.catalog
// ---------------------------------------------------------------------------

@Serializable
data class ModelsCatalogDto(
    @SerialName("recommended") val recommended: JsonObject = JsonObject(emptyMap()),
    @SerialName("live_refreshed") val liveRefreshed: Boolean = false,
    @SerialName("stt") val stt: List<SttModelEntryDto> = emptyList(),
    @SerialName("tts") val tts: List<TtsModelEntryDto> = emptyList(),
    @SerialName("ddsd") val ddsd: List<DdsdModelEntryDto> = emptyList(),
    @SerialName("agent") val agent: List<AgentHarnessCatalogDto> = emptyList(),
)

@Serializable
data class SttModelEntryDto(
    @SerialName("id") val id: String,
    @SerialName("provider") val provider: String,
    @SerialName("mode") val mode: String,
    @SerialName("label") val label: String,
    @SerialName("languages") val languages: List<String> = emptyList(),
    @SerialName("installed") val installed: Boolean? = null,
    @SerialName("requires_key") val requiresKey: String? = null,
    @SerialName("key_configured") val keyConfigured: Boolean = false,
    @SerialName("badges") val badges: List<String> = emptyList(),
)

@Serializable
data class TtsModelEntryDto(
    @SerialName("id") val id: String,
    @SerialName("provider") val provider: String,
    @SerialName("mode") val mode: String,
    @SerialName("label") val label: String,
    @SerialName("voices") val voices: List<String> = emptyList(),
    @SerialName("installed") val installed: Boolean? = null,
    @SerialName("supported_on_host") val supportedOnHost: Boolean? = null,
    @SerialName("requires_key") val requiresKey: String? = null,
    @SerialName("key_configured") val keyConfigured: Boolean = false,
    @SerialName("badges") val badges: List<String> = emptyList(),
)

@Serializable
data class DdsdModelEntryDto(
    @SerialName("id") val id: String,
    @SerialName("provider") val provider: String,
    @SerialName("label") val label: String,
    @SerialName("requires_key") val requiresKey: String? = null,
    @SerialName("key_configured") val keyConfigured: Boolean = false,
    @SerialName("badges") val badges: List<String> = emptyList(),
)

@Serializable
data class AgentHarnessCatalogDto(
    @SerialName("id") val id: String,
    @SerialName("label") val label: String,
    @SerialName("available") val available: Boolean = false,
    @SerialName("badges") val badges: List<String> = emptyList(),
    @SerialName("binary") val binary: String? = null,
    @SerialName("url") val url: String? = null,
    @SerialName("models") val models: List<AgentModelOptionDto> = emptyList(),
)

@Serializable
data class AgentOptionValueDto(
    @SerialName("id") val id: String,
    @SerialName("label") val label: String = "",
)

@Serializable
data class AgentReasoningOptionDto(
    @SerialName("id") val id: String,
    @SerialName("label") val label: String = "Reasoning",
    @SerialName("default_value") val defaultValue: String? = null,
    @SerialName("values") val values: List<AgentOptionValueDto> = emptyList(),
)

@Serializable
data class AgentModelOptionDto(
    @SerialName("id") val id: String,
    @SerialName("label") val label: String,
    @SerialName("badges") val badges: List<String> = emptyList(),
    @SerialName("provider_instance_id") val providerInstanceId: String? = null,
    @SerialName("provider_label") val providerLabel: String? = null,
    @SerialName("reasoning_option") val reasoningOption: AgentReasoningOptionDto? = null,
)

// ---------------------------------------------------------------------------
// RPC responses (keys, workspaces, devices, config, assets)
// ---------------------------------------------------------------------------

@Serializable
data class KeysListResponseDto(
    @SerialName("keys") val keys: List<ApiKeyStatusDto> = emptyList(),
)

@Serializable
data class KeysSetResponseDto(
    @SerialName("valid") val valid: Boolean = false,
    @SerialName("validation_status") val validationStatus: String = "",
    @SerialName("masked_hint") val maskedHint: String = "",
    @SerialName("provider") val provider: String = "",
    @SerialName("env_key") val envKey: String = "",
    @SerialName("recommended_defaults") val recommendedDefaults: JsonObject? = null,
)

@Serializable
data class KeysDeleteResponseDto(
    @SerialName("deleted") val deleted: Boolean = false,
    @SerialName("provider") val provider: String = "",
    @SerialName("env_key") val envKey: String = "",
    @SerialName("fallback_defaults") val fallbackDefaults: JsonObject? = null,
)

@Serializable
data class WorkspacesBrowseResponseDto(
    @SerialName("cwd") val cwd: String = "",
    @SerialName("entries") val entries: List<WorkspaceEntryDto> = emptyList(),
    @SerialName("truncated") val truncated: Boolean = false,
)

@Serializable
data class WorkspaceEntryDto(
    @SerialName("name") val name: String,
    @SerialName("path") val path: String,
    @SerialName("is_git_repo") val isGitRepo: Boolean = false,
)

@Serializable
data class DevicesListResponseDto(
    @SerialName("devices") val devices: List<PairedDeviceDto> = emptyList(),
)

@Serializable
data class PairedDeviceDto(
    @SerialName("device_id") val deviceId: String,
    @SerialName("name") val name: String,
    @SerialName("platform") val platform: String = "",
    @SerialName("paired_at_unix") val pairedAtUnix: Long = 0L,
    @SerialName("last_seen_unix") val lastSeenUnix: Long = 0L,
    @SerialName("is_current") val isCurrent: Boolean = false,
)

@Serializable
data class ConfigApplyResponseDto(
    @SerialName("applied") val applied: Boolean = false,
    @SerialName("superseded") val superseded: Boolean? = null,
    @SerialName("reloading") val reloading: Boolean = false,
    @SerialName("download_job_id") val downloadJobId: String? = null,
    @SerialName("active_config") val activeConfig: ActiveConfigDto = ActiveConfigDto(),
)

@Serializable
data class AssetsEnsureResponseDto(
    @SerialName("job_id") val jobId: String? = null,
    @SerialName("missing_count") val missingCount: Int = 0,
    @SerialName("already_ready") val alreadyReady: Boolean = false,
    @SerialName("assets") val assets: JsonObject? = null,
)

// ---------------------------------------------------------------------------
// Host push events (onEventJson)
// ---------------------------------------------------------------------------

@Serializable
data class VoiceStateEventDto(
    @SerialName("listening_state") val listeningState: String = "",
    @SerialName("mode") val mode: String = "",
    @SerialName("effective_mode") val effectiveMode: String = "",
    @SerialName("muted") val muted: Boolean = false,
    @SerialName("window_remaining_ms") val windowRemainingMs: Long? = null,
)

@Serializable
data class VoiceTranscriptEventDto(
    @SerialName("role") val role: String = "",
    @SerialName("turn_id") val turnId: Long = 0L,
    @SerialName("text") val text: String = "",
    @SerialName("is_final") val isFinal: Boolean = true,
    @SerialName("stt_ms") val sttMs: Double? = null,
    @SerialName("ttfa_ms") val ttfaMs: Double? = null,
    @SerialName("ddsd_decision") val ddsdDecision: String? = null,
)

@Serializable
data class VoiceEnrollProgressEventDto(
    @SerialName("status") val status: String = "",
    @SerialName("clip_index") val clipIndex: Int = 0,
    @SerialName("target_clips") val targetClips: Int = 5,
    @SerialName("voiced_ms") val voicedMs: Int? = null,
    @SerialName("loo_mean") val looMean: Float? = null,
    @SerialName("t_base") val tBase: Float? = null,
    @SerialName("t_strict") val tStrict: Float? = null,
    @SerialName("message") val message: String = "",
)

@Serializable
data class VoiceVoiceprintUpdatedEventDto(
    @SerialName("enrolled") val enrolled: Boolean = false,
    @SerialName("active_profile") val activeProfile: String? = null,
    @SerialName("remaining_profiles") val remainingProfiles: List<String> = emptyList(),
    @SerialName("profiles") val profiles: List<VoiceprintProfileDto>? = null,
)

@Serializable
data class AssetsProgressEventDto(
    @SerialName("job_id") val jobId: String = "",
    @SerialName("asset_id") val assetId: String = "",
    @SerialName("asset_index") val assetIndex: Int = 0,
    @SerialName("asset_count") val assetCount: Int = 0,
    @SerialName("stage") val stage: String = "",
    @SerialName("bytes_done") val bytesDone: Long = 0L,
    @SerialName("bytes_total") val bytesTotal: Long? = null,
    @SerialName("error") val error: String? = null,
    @SerialName("assets") val assets: JsonObject? = null,
)

@Serializable
data class ConfigUpdatedEventDto(
    @SerialName("active_config") val activeConfig: ActiveConfigDto = ActiveConfigDto(),
)

@Serializable
data class KeysUpdatedEventDto(
    @SerialName("provider") val provider: String,
    @SerialName("env_key") val envKey: String = "",
    @SerialName("configured") val configured: Boolean = false,
    @SerialName("masked_hint") val maskedHint: String? = null,
    @SerialName("validation_status") val validationStatus: String? = null,
)

@Serializable
data class DevicesRevokedEventDto(
    @SerialName("device_id") val deviceId: String,
)

@Serializable
data class NoticeEventDto(
    @SerialName("title") val title: String = "",
    @SerialName("body") val body: String = "",
)
