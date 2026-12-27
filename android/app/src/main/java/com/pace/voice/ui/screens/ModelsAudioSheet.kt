package com.pace.voice.ui.screens

import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.interaction.MutableInteractionSource
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.defaultMinSize
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Icon
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.selected
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import com.pace.voice.data.AgentHarnessCatalogDto
import com.pace.voice.data.GatewayListeningMode
import com.pace.voice.data.ModelCategory
import com.pace.voice.data.PaceUiState
import com.pace.voice.data.PairedDeviceDto
import com.pace.voice.data.SheetTab
import com.pace.voice.data.SttModelEntryDto
import com.pace.voice.data.TtsModelEntryDto
import com.pace.voice.ui.components.HairlineDivider
import com.pace.voice.ui.components.PressScaleButton
import com.pace.voice.ui.components.SectionLabel
import com.pace.voice.ui.components.SegmentedControl
import com.pace.voice.ui.components.StatusDot
import com.pace.voice.ui.components.VaulBottomSheet
import com.pace.voice.ui.theme.PaceColors
import com.pace.voice.ui.theme.PaceIcons
import com.pace.voice.ui.theme.PaceRadius
import com.pace.voice.ui.theme.PaceSpacing
import com.pace.voice.ui.theme.PaceTypography
import com.pace.voice.ui.theme.rememberPaceHaptics
import java.util.Locale
import kotlinx.coroutines.delay

/**
 * Vaul-style modal bottom sheet exposing PACE's Audio controls (listening mode, noise
 * suppression, live Agent / Speech / Voice model catalog, link telemetry) and Settings
 * (workspace browser, API keys entry, voiceprint enrollment, paired devices, connection).
 */
@Composable
fun ModelsAudioSheet(
    visible: Boolean,
    state: PaceUiState,
    onDismiss: () -> Unit,
    onSheetProgressChange: (Float) -> Unit,
    onSelectTab: (SheetTab) -> Unit,
    onSelectCategory: (ModelCategory) -> Unit,
    onSelectListeningMode: (GatewayListeningMode) -> Unit,
    onSelectNoiseSuppression: (clientNsActive: Boolean) -> Unit,
    onRefreshCatalog: () -> Unit,
    onSelectAgentModel: (
        harnessId: String,
        modelId: String,
        providerInstanceId: String?,
        reasoningOptionId: String?,
        reasoningValue: String?,
    ) -> Unit,
    onSelectSttModel: (mode: String, provider: String, modelId: String?) -> Unit,
    onSelectTtsModel: (mode: String, provider: String, modelId: String?, voice: String?) -> Unit,
    onBrowseWorkspaces: (path: String?) -> Unit,
    onSelectWorkspace: (path: String) -> Unit,
    onOpenApiKeys: () -> Unit,
    onStartEnrollment: () -> Unit,
    onCancelEnrollment: () -> Unit,
    onResetEnrollment: () -> Unit,
    onRefreshDevices: () -> Unit,
    onRevokeDevice: (deviceId: String) -> Unit,
    onJoinCall: () -> Unit,
    onLeaveCall: () -> Unit,
    onUnpair: () -> Unit,
    modifier: Modifier = Modifier,
    onDismissError: () -> Unit = {},
) {
    val haptics = rememberPaceHaptics()
    val maxSheetHeight = (LocalConfiguration.current.screenHeightDp * 0.86f).dp

    VaulBottomSheet(
        visible = visible,
        onDismiss = onDismiss,
        onProgressChange = onSheetProgressChange,
        modifier = modifier.heightIn(max = maxSheetHeight),
    ) {
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .padding(horizontal = PaceSpacing.Md)
                .padding(bottom = PaceSpacing.Sm),
            horizontalArrangement = Arrangement.SpaceBetween,
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Text(
                text = "Models & audio",
                style = PaceTypography.sheetTitle,
                color = PaceColors.Ink,
                maxLines = 1,
            )

            Box(
                modifier = Modifier
                    .defaultMinSize(minWidth = 48.dp, minHeight = 48.dp)
                    .clip(RoundedCornerShape(PaceRadius.Control))
                    .clickable(
                        interactionSource = remember { MutableInteractionSource() },
                        indication = null,
                        role = Role.Button,
                    ) {
                        haptics.sheetDetent()
                        onDismiss()
                    }
                    .padding(horizontal = PaceSpacing.Xs),
                contentAlignment = Alignment.CenterEnd,
            ) {
                Text(
                    text = "Done",
                    style = PaceTypography.bodyMedium,
                    color = PaceColors.InkSecondary,
                    maxLines = 1,
                )
            }
        }

        // Lighter underline tab strip keeps the Audio tab calm (only 2 segmented pills below).
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .padding(horizontal = PaceSpacing.Md),
            horizontalArrangement = Arrangement.spacedBy(PaceSpacing.Lg),
        ) {
            listOf(
                SheetTab.AUDIO to "Audio",
                SheetTab.SETTINGS to "Settings",
            ).forEach { (tab, label) ->
                val isSelected = state.activeSheetTab == tab
                Column(
                    modifier = Modifier
                        .defaultMinSize(minHeight = 48.dp)
                        .clickable(
                            interactionSource = remember { MutableInteractionSource() },
                            indication = null,
                            role = Role.Tab,
                        ) {
                            if (!isSelected) {
                                haptics.segmentTick()
                                onSelectTab(tab)
                            }
                        }
                        .padding(vertical = PaceSpacing.Xs),
                    verticalArrangement = Arrangement.Center,
                ) {
                    Text(
                        text = label,
                        style = PaceTypography.bodyMedium,
                        color = if (isSelected) PaceColors.Ink else PaceColors.InkMuted,
                        maxLines = 1,
                    )
                    Spacer(modifier = Modifier.height(PaceSpacing.Xxs))
                    Box(
                        modifier = Modifier
                            .width(if (tab == SheetTab.AUDIO) 38.dp else 54.dp)
                            .height(2.dp)
                            .background(
                                if (isSelected) PaceColors.Accent else Color.Transparent,
                                RoundedCornerShape(PaceRadius.Full),
                            ),
                    )
                }
            }
        }
        HairlineDivider(modifier = Modifier.padding(horizontal = PaceSpacing.Md))

        if (!state.lastError.isNullOrBlank()) {
            Spacer(modifier = Modifier.height(PaceSpacing.Sm))
            SheetInlineErrorBanner(
                message = state.lastError,
                onDismiss = {
                    haptics.segmentTick()
                    onDismissError()
                },
                modifier = Modifier
                    .fillMaxWidth()
                    .padding(horizontal = PaceSpacing.Md),
            )
            Spacer(modifier = Modifier.height(PaceSpacing.Sm))
        } else {
            Spacer(modifier = Modifier.height(PaceSpacing.Md))
        }

        Column(
            modifier = Modifier
                .weight(1f, fill = false)
                .fillMaxWidth()
                .verticalScroll(rememberScrollState())
                .padding(horizontal = PaceSpacing.Md)
                .padding(bottom = PaceSpacing.Md),
        ) {
            when (state.activeSheetTab) {
                SheetTab.AUDIO -> AudioTabContent(
                    state = state,
                    onSelectCategory = onSelectCategory,
                    onSelectListeningMode = onSelectListeningMode,
                    onSelectNoiseSuppression = onSelectNoiseSuppression,
                    onRefreshCatalog = onRefreshCatalog,
                    onSelectAgentModel = onSelectAgentModel,
                    onSelectSttModel = onSelectSttModel,
                    onSelectTtsModel = onSelectTtsModel,
                )

                SheetTab.SETTINGS -> SettingsTabContent(
                    visible = visible,
                    state = state,
                    onBrowseWorkspaces = onBrowseWorkspaces,
                    onSelectWorkspace = onSelectWorkspace,
                    onOpenApiKeys = onOpenApiKeys,
                    onStartEnrollment = onStartEnrollment,
                    onCancelEnrollment = onCancelEnrollment,
                    onResetEnrollment = onResetEnrollment,
                    onRefreshDevices = onRefreshDevices,
                    onRevokeDevice = onRevokeDevice,
                    onJoinCall = onJoinCall,
                    onLeaveCall = onLeaveCall,
                    onUnpair = onUnpair,
                )
            }
        }
    }
}

@Composable
private fun AudioTabContent(
    state: PaceUiState,
    onSelectCategory: (ModelCategory) -> Unit,
    onSelectListeningMode: (GatewayListeningMode) -> Unit,
    onSelectNoiseSuppression: (clientNsActive: Boolean) -> Unit,
    onRefreshCatalog: () -> Unit,
    onSelectAgentModel: (
        harnessId: String,
        modelId: String,
        providerInstanceId: String?,
        reasoningOptionId: String?,
        reasoningValue: String?,
    ) -> Unit,
    onSelectSttModel: (mode: String, provider: String, modelId: String?) -> Unit,
    onSelectTtsModel: (mode: String, provider: String, modelId: String?, voice: String?) -> Unit,
) {
    val haptics = rememberPaceHaptics()

    SectionLabel(
        text = "Listening mode",
        modifier = Modifier.padding(bottom = PaceSpacing.Xxs),
    )
    SegmentedControl(
        options = listOf(
            GatewayListeningMode.VOICEPRINT_SMART,
            GatewayListeningMode.WAKE_WINDOW,
            GatewayListeningMode.OPEN_FILTERED,
        ),
        selected = GatewayListeningMode.fromWireName(state.listeningMode),
        label = { mode ->
            when (mode) {
                GatewayListeningMode.VOICEPRINT_SMART -> "Smart"
                GatewayListeningMode.WAKE_WINDOW -> "Wake"
                GatewayListeningMode.OPEN_FILTERED -> "Open"
            }
        },
        onSelect = onSelectListeningMode,
    )

    Spacer(modifier = Modifier.height(PaceSpacing.Sm))

    SectionLabel(
        text = "Noise suppression",
        modifier = Modifier.padding(bottom = PaceSpacing.Xxs),
    )
    SegmentedControl(
        options = listOf(true, false),
        selected = state.clientNsActive,
        label = { clientNs -> if (clientNs) "Client" else "Host GTCRN" },
        onSelect = onSelectNoiseSuppression,
    )

    Spacer(modifier = Modifier.height(PaceSpacing.Md))

    Row(
        modifier = Modifier.fillMaxWidth(),
        horizontalArrangement = Arrangement.spacedBy(PaceSpacing.Xs),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        SegmentedControl(
            options = listOf(ModelCategory.AGENT, ModelCategory.SPEECH, ModelCategory.VOICE),
            selected = state.activeModelCategory,
            label = { category ->
                when (category) {
                    ModelCategory.AGENT -> "Agent"
                    ModelCategory.SPEECH -> "Speech"
                    ModelCategory.VOICE -> "Voice"
                }
            },
            onSelect = onSelectCategory,
            modifier = Modifier.weight(1f),
        )

        PressScaleButton(
            onClick = {
                haptics.segmentTick()
                onRefreshCatalog()
            },
            enabled = state.isConnected,
            containerColor = PaceColors.Deep,
            contentColor = PaceColors.InkSecondary,
            borderColor = PaceColors.Hairline,
            shape = RoundedCornerShape(PaceRadius.Control),
            minHeight = 48.dp,
            contentPadding = PaddingValues(0.dp),
            modifier = Modifier
                .size(48.dp)
                .semantics { contentDescription = "Refresh model catalog" },
        ) {
            Icon(
                imageVector = PaceIcons.RefreshCw,
                contentDescription = null,
                tint = PaceColors.InkSecondary,
                modifier = Modifier.size(16.dp),
            )
        }
    }

    Spacer(modifier = Modifier.height(PaceSpacing.Xs))

    ModelCatalogList(
        state = state,
        onSelectAgentModel = { harnessId, modelId, providerInstanceId, reasoningOptionId, reasoningValue ->
            haptics.segmentTick()
            onSelectAgentModel(
                harnessId,
                modelId,
                providerInstanceId,
                reasoningOptionId,
                reasoningValue,
            )
        },
        onSelectSttModel = { mode, provider, modelId ->
            haptics.segmentTick()
            onSelectSttModel(mode, provider, modelId)
        },
        onSelectTtsModel = { mode, provider, modelId, voice ->
            haptics.segmentTick()
            onSelectTtsModel(mode, provider, modelId, voice)
        },
    )

    Spacer(modifier = Modifier.height(PaceSpacing.Md))

    LinkTelemetryBox(state = state)
}

@Composable
private fun ModelCatalogList(
    state: PaceUiState,
    onSelectAgentModel: (
        harnessId: String,
        modelId: String,
        providerInstanceId: String?,
        reasoningOptionId: String?,
        reasoningValue: String?,
    ) -> Unit,
    onSelectSttModel: (mode: String, provider: String, modelId: String?) -> Unit,
    onSelectTtsModel: (mode: String, provider: String, modelId: String?, voice: String?) -> Unit,
) {
    val catalog = state.catalog
    if (catalog == null) {
        Box(
            modifier = Modifier
                .fillMaxWidth()
                .defaultMinSize(minHeight = 48.dp),
            contentAlignment = Alignment.CenterStart,
        ) {
            Text(
                text = if (state.isConnected) "Loading models…" else "Connect to load models",
                style = PaceTypography.bodySmall,
                color = PaceColors.InkMuted,
                maxLines = 1,
            )
        }
        return
    }

    when (state.activeModelCategory) {
        ModelCategory.AGENT -> {
            val activeHarness = state.activeConfig.coordinator.harness
            val harnesses = resolveDisplayHarnesses(catalog.agent, activeHarness)
            if (harnesses.isEmpty()) {
                EmptyCatalogRow("No agent models available")
                return
            }
            val showGroupLabels = harnesses.size > 1 || harnesses.any { !it.available }
            val activeModel = state.activeConfig.coordinator.model.orEmpty()
            val activeSelection = state.activeConfig.coordinator.modelSelection

            harnesses.forEachIndexed { groupIndex, harness ->
                if (showGroupLabels) {
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .padding(
                                top = if (groupIndex == 0) PaceSpacing.Xs else PaceSpacing.Sm,
                                bottom = PaceSpacing.Xxs,
                            ),
                        horizontalArrangement = Arrangement.SpaceBetween,
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        SectionLabel(text = harness.label.ifBlank { harness.id })
                        if (!harness.available) {
                            Text(
                                text = if (harness.id.equals("t3code", ignoreCase = true)) {
                                    "Needs token"
                                } else {
                                    "Unavailable"
                                },
                                style = PaceTypography.caption,
                                color = PaceColors.InkMuted,
                                maxLines = 1,
                            )
                        }
                    }
                }
                harness.models.forEachIndexed { idx, option ->
                    val harnessMatches = activeHarness.isBlank() ||
                        harness.id.equals(activeHarness, ignoreCase = true)
                    val isActive = harnessMatches && if (
                        harness.id.equals("t3code", ignoreCase = true) &&
                        activeSelection != null &&
                        activeSelection.model.isNotBlank()
                    ) {
                        option.id.equals(activeSelection.model, ignoreCase = true) &&
                            (
                                option.providerInstanceId.isNullOrBlank() ||
                                    activeSelection.instanceId.isBlank() ||
                                    option.providerInstanceId.equals(
                                        activeSelection.instanceId,
                                        ignoreCase = true,
                                    )
                                )
                    } else {
                        option.id.equals(activeModel, ignoreCase = true)
                    }
                    val reasoning = option.reasoningOption?.takeIf { it.values.isNotEmpty() }
                    val selectedReasoningId = reasoning?.let { opt ->
                        activeSelection?.optionValue(opt.id)?.takeIf { currentVal ->
                            opt.values.any { it.id.equals(currentVal, ignoreCase = true) }
                        } ?: opt.defaultValue?.takeIf { defVal ->
                            opt.values.any { it.id.equals(defVal, ignoreCase = true) }
                        } ?: opt.values.first().id
                    }
                    val badge = option.badges.firstOrNull()
                        ?: option.providerLabel?.takeIf { it.isNotBlank() }
                        ?: harness.badges.firstOrNull { it.equals("CLI", ignoreCase = true) }

                    ModelSelectionRow(
                        label = option.label.ifBlank { option.id },
                        tag = badge,
                        tagColor = PaceColors.InkMuted,
                        selected = isActive,
                        onClick = {
                            onSelectAgentModel(
                                harness.id,
                                option.id,
                                option.providerInstanceId,
                                reasoning?.id,
                                selectedReasoningId,
                            )
                        },
                    )
                    if (isActive && reasoning != null && selectedReasoningId != null) {
                        val selectedValueObj = reasoning.values.firstOrNull {
                            it.id.equals(selectedReasoningId, ignoreCase = true)
                        } ?: reasoning.values.first()
                        Column(
                            modifier = Modifier
                                .fillMaxWidth()
                                .padding(bottom = PaceSpacing.Sm),
                            verticalArrangement = Arrangement.spacedBy(PaceSpacing.Xxs),
                        ) {
                            SectionLabel(text = reasoning.label.ifBlank { "Reasoning" })
                            SegmentedControl(
                                options = reasoning.values,
                                selected = selectedValueObj,
                                label = { item -> item.label.ifBlank { item.id } },
                                onSelect = { chosen ->
                                    onSelectAgentModel(
                                        harness.id,
                                        option.id,
                                        option.providerInstanceId,
                                        reasoning.id,
                                        chosen.id,
                                    )
                                },
                            )
                        }
                    }
                    if (idx < harness.models.lastIndex || groupIndex < harnesses.lastIndex) {
                        HairlineDivider()
                    }
                }
            }
        }

        ModelCategory.SPEECH -> {
            val entries = catalog.stt
            if (entries.isEmpty()) {
                EmptyCatalogRow("No speech models available")
                return
            }
            val activeStt = state.activeConfig.speech.stt
            entries.forEachIndexed { idx, entry ->
                val isActive = isSttEntryActive(
                    entry = entry,
                    entries = entries,
                    activeMode = activeStt.mode,
                    activeProvider = activeStt.provider,
                    activeModel = activeStt.model,
                )
                val needsKey = !entry.requiresKey.isNullOrBlank() && !entry.keyConfigured
                val (tag, tagColor) = when {
                    needsKey -> "Key needed" to PaceColors.Accent
                    entry.mode.equals("cloud", ignoreCase = true) -> "Cloud" to PaceColors.InkMuted
                    else -> "Local" to PaceColors.InkMuted
                }
                val modelArg = if (entry.id.equals(entry.provider, ignoreCase = true)) null else entry.id

                ModelSelectionRow(
                    label = entry.label.ifBlank { entry.id },
                    tag = tag,
                    tagColor = tagColor,
                    selected = isActive,
                    onClick = { onSelectSttModel(entry.mode, entry.provider, modelArg) },
                )
                if (idx < entries.lastIndex) {
                    HairlineDivider()
                }
            }
        }

        ModelCategory.VOICE -> {
            val entries = catalog.tts
            if (entries.isEmpty()) {
                EmptyCatalogRow("No voice models available")
                return
            }
            val activeTts = state.activeConfig.speech.tts
            entries.forEachIndexed { idx, entry ->
                val isActive = isTtsEntryActive(
                    entry = entry,
                    entries = entries,
                    activeMode = activeTts.mode,
                    activeProvider = activeTts.provider,
                    activeModel = activeTts.model,
                )
                val needsKey = !entry.requiresKey.isNullOrBlank() && !entry.keyConfigured
                val (tag, tagColor) = when {
                    entry.supportedOnHost == false -> "Unsupported" to PaceColors.InkMuted
                    needsKey -> "Key needed" to PaceColors.Accent
                    entry.mode.equals("cloud", ignoreCase = true) -> "Cloud" to PaceColors.InkMuted
                    else -> "Local" to PaceColors.InkMuted
                }
                val modelArg = if (entry.id.equals(entry.provider, ignoreCase = true)) null else entry.id
                val chosenVoice = entry.voices.firstOrNull {
                    it.equals(activeTts.voice, ignoreCase = true)
                } ?: entry.voices.firstOrNull()

                ModelSelectionRow(
                    label = entry.label.ifBlank { entry.id },
                    tag = tag,
                    tagColor = tagColor,
                    selected = isActive,
                    enabled = entry.supportedOnHost != false,
                    onClick = { onSelectTtsModel(entry.mode, entry.provider, modelArg, chosenVoice) },
                )
                if (idx < entries.lastIndex) {
                    HairlineDivider()
                }
            }
        }
    }
}

@Composable
private fun EmptyCatalogRow(message: String) {
    Box(
        modifier = Modifier
            .fillMaxWidth()
            .defaultMinSize(minHeight = 48.dp),
        contentAlignment = Alignment.CenterStart,
    ) {
        Text(
            text = message,
            style = PaceTypography.bodySmall,
            color = PaceColors.InkMuted,
            maxLines = 1,
        )
    }
}

@Composable
private fun ModelSelectionRow(
    label: String,
    tag: String?,
    tagColor: Color,
    selected: Boolean,
    enabled: Boolean = true,
    onClick: () -> Unit,
) {
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .defaultMinSize(minHeight = 48.dp)
            .semantics { this.selected = selected }
            .clickable(
                interactionSource = remember { MutableInteractionSource() },
                indication = null,
                enabled = enabled,
                role = Role.RadioButton,
                onClick = onClick,
            )
            .padding(vertical = PaceSpacing.Xs),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Text(
            text = label,
            style = if (selected) PaceTypography.bodyMedium else PaceTypography.body,
            color = when {
                !enabled -> PaceColors.InkMuted
                selected -> PaceColors.Ink
                else -> PaceColors.InkSecondary
            },
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
            modifier = Modifier.weight(1f),
        )

        if (!tag.isNullOrBlank()) {
            Spacer(modifier = Modifier.width(PaceSpacing.Xs))
            Text(
                text = tag,
                style = PaceTypography.monoSmall,
                color = tagColor,
                maxLines = 1,
            )
        }

        if (selected) {
            Spacer(modifier = Modifier.width(PaceSpacing.Xs))
            Icon(
                imageVector = PaceIcons.Check,
                contentDescription = "Selected",
                tint = PaceColors.Accent,
                modifier = Modifier.size(16.dp),
            )
        }
    }
}

@Composable
private fun LinkTelemetryBox(state: PaceUiState) {
    val boxShape = RoundedCornerShape(PaceRadius.Card)
    val rttText = state.rttMs?.let { "$it ms RTT" } ?: "— ms RTT"
    val jitterText = "${String.format(Locale.US, "%.0f", state.jitterMs)} ms jitter"
    val lossText = "${String.format(Locale.US, "%.1f", state.lossPercent)}% loss"

    Column(
        modifier = Modifier
            .fillMaxWidth()
            .clip(boxShape)
            .background(PaceColors.Deep)
            .border(1.dp, PaceColors.Hairline, boxShape)
            .padding(PaceSpacing.Sm),
        verticalArrangement = Arrangement.spacedBy(PaceSpacing.Xs),
    ) {
        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.SpaceBetween,
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Text(
                text = rttText,
                style = PaceTypography.monoSmall,
                color = PaceColors.InkSecondary,
                maxLines = 1,
            )
            Text(
                text = jitterText,
                style = PaceTypography.monoSmall,
                color = PaceColors.InkSecondary,
                maxLines = 1,
            )
        }

        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.SpaceBetween,
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Text(
                text = lossText,
                style = PaceTypography.monoSmall,
                color = PaceColors.InkSecondary,
                maxLines = 1,
            )
            Text(
                text = state.opusBitrateLabel,
                style = PaceTypography.monoSmall,
                color = PaceColors.InkSecondary,
                maxLines = 1,
            )
        }
    }
}

@Composable
private fun SettingsTabContent(
    visible: Boolean,
    state: PaceUiState,
    onBrowseWorkspaces: (path: String?) -> Unit,
    onSelectWorkspace: (path: String) -> Unit,
    onOpenApiKeys: () -> Unit,
    onStartEnrollment: () -> Unit,
    onCancelEnrollment: () -> Unit,
    onResetEnrollment: () -> Unit,
    onRefreshDevices: () -> Unit,
    onRevokeDevice: (deviceId: String) -> Unit,
    onJoinCall: () -> Unit,
    onLeaveCall: () -> Unit,
    onUnpair: () -> Unit,
) {
    val haptics = rememberPaceHaptics()
    var workspaceExpanded by remember { mutableStateOf(false) }
    var confirmUnpair by remember { mutableStateOf(false) }
    var confirmRevokeDeviceId by remember { mutableStateOf<String?>(null) }

    LaunchedEffect(visible) {
        if (!visible) {
            confirmUnpair = false
            confirmRevokeDeviceId = null
            workspaceExpanded = false
        }
    }

    LaunchedEffect(state.isConnected) {
        if (!state.isConnected) {
            confirmRevokeDeviceId = null
        }
    }

    LaunchedEffect(confirmUnpair) {
        if (confirmUnpair) {
            delay(4_000L)
            confirmUnpair = false
        }
    }

    LaunchedEffect(confirmRevokeDeviceId) {
        if (confirmRevokeDeviceId != null) {
            delay(4_000L)
            confirmRevokeDeviceId = null
        }
    }

    // 1. Workspace section
    SectionLabel(text = "Workspace")
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .defaultMinSize(minHeight = 48.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Text(
            text = state.shortWorkspaceName.ifBlank { "Not set" },
            style = if (state.shortWorkspaceName.isNotBlank()) {
                PaceTypography.monoBody
            } else {
                PaceTypography.body
            },
            color = if (state.shortWorkspaceName.isNotBlank()) PaceColors.Ink else PaceColors.InkMuted,
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
            modifier = Modifier.weight(1f),
        )
        Spacer(modifier = Modifier.width(PaceSpacing.Xs))
        Box(
            modifier = Modifier
                .defaultMinSize(minWidth = 48.dp, minHeight = 48.dp)
                .clip(RoundedCornerShape(PaceRadius.Control))
                .clickable(
                    interactionSource = remember { MutableInteractionSource() },
                    indication = null,
                    enabled = state.isConnected || workspaceExpanded,
                    role = Role.Button,
                ) {
                    haptics.segmentTick()
                    val nextExpanded = !workspaceExpanded
                    workspaceExpanded = nextExpanded
                    if (nextExpanded) {
                        onBrowseWorkspaces(state.activeConfig.coordinator.workspaceDir)
                    }
                }
                .padding(horizontal = PaceSpacing.Xs),
            contentAlignment = Alignment.CenterEnd,
        ) {
            Text(
                text = if (workspaceExpanded) "Close" else "Change",
                style = PaceTypography.label,
                color = if (state.isConnected || workspaceExpanded) {
                    PaceColors.InkSecondary
                } else {
                    PaceColors.InkMuted
                },
                maxLines = 1,
            )
        }
    }

    if (workspaceExpanded) {
        WorkspaceInlineBrowser(
            state = state,
            onBrowseWorkspaces = { path ->
                haptics.segmentTick()
                onBrowseWorkspaces(path)
            },
            onSelectWorkspace = { path ->
                haptics.confirm()
                onSelectWorkspace(path)
                workspaceExpanded = false
            },
        )
        Spacer(modifier = Modifier.height(PaceSpacing.Sm))
    }

    HairlineDivider()

    // 2. API keys row
    val configuredKeyCount = state.keys.count { it.configured }
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .defaultMinSize(minHeight = 48.dp)
            .clickable(
                interactionSource = remember { MutableInteractionSource() },
                indication = null,
                role = Role.Button,
            ) {
                haptics.segmentTick()
                onOpenApiKeys()
            }
            .padding(vertical = PaceSpacing.Xs),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Icon(
            imageVector = PaceIcons.Key,
            contentDescription = null,
            tint = PaceColors.InkSecondary,
            modifier = Modifier.size(16.dp),
        )
        Spacer(modifier = Modifier.width(PaceSpacing.Xs))
        Text(
            text = "Provider API keys",
            style = PaceTypography.body,
            color = PaceColors.Ink,
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
            modifier = Modifier.weight(1f),
        )
        Spacer(modifier = Modifier.width(PaceSpacing.Xs))
        Text(
            text = "$configuredKeyCount configured",
            style = PaceTypography.monoSmall,
            color = PaceColors.InkMuted,
            maxLines = 1,
        )
        Spacer(modifier = Modifier.width(PaceSpacing.Xxs))
        Icon(
            imageVector = PaceIcons.ChevronRight,
            contentDescription = null,
            tint = PaceColors.InkMuted,
            modifier = Modifier.size(16.dp),
        )
    }

    HairlineDivider()

    // 3. Voiceprint section
    Spacer(modifier = Modifier.height(PaceSpacing.Sm))
    VoiceprintSettingsSection(
        state = state,
        onStartEnrollment = {
            haptics.confirm()
            onStartEnrollment()
        },
        onCancelEnrollment = {
            haptics.reject()
            onCancelEnrollment()
        },
        onResetEnrollment = {
            haptics.segmentTick()
            onResetEnrollment()
        },
    )

    Spacer(modifier = Modifier.height(PaceSpacing.Sm))
    HairlineDivider()

    // 4. Paired devices section
    Spacer(modifier = Modifier.height(PaceSpacing.Xs))
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .defaultMinSize(minHeight = 48.dp),
        horizontalArrangement = Arrangement.SpaceBetween,
        verticalAlignment = Alignment.CenterVertically,
    ) {
        SectionLabel(text = "Paired devices")
        Box(
            modifier = Modifier
                .defaultMinSize(minWidth = 48.dp, minHeight = 48.dp)
                .clip(RoundedCornerShape(PaceRadius.Control))
                .semantics { contentDescription = "Refresh paired devices" }
                .clickable(
                    interactionSource = remember { MutableInteractionSource() },
                    indication = null,
                    enabled = state.isConnected,
                    role = Role.Button,
                ) {
                    haptics.segmentTick()
                    onRefreshDevices()
                },
            contentAlignment = Alignment.CenterEnd,
        ) {
            Icon(
                imageVector = PaceIcons.RefreshCw,
                contentDescription = null,
                tint = if (state.isConnected) PaceColors.InkSecondary else PaceColors.InkMuted,
                modifier = Modifier.size(16.dp),
            )
        }
    }

    if (state.devices.isEmpty()) {
        Box(
            modifier = Modifier
                .fillMaxWidth()
                .defaultMinSize(minHeight = 48.dp)
                .clickable(
                    interactionSource = remember { MutableInteractionSource() },
                    indication = null,
                    enabled = state.isConnected,
                    role = Role.Button,
                ) {
                    haptics.segmentTick()
                    onRefreshDevices()
                },
            contentAlignment = Alignment.CenterStart,
        ) {
            Text(
                text = "Refresh to load devices",
                style = PaceTypography.bodySmall,
                color = PaceColors.InkMuted,
                maxLines = 1,
            )
        }
    } else {
        state.devices.forEachIndexed { idx, device ->
            val isConfirmingRevoke = confirmRevokeDeviceId == device.deviceId
            PairedDeviceRow(
                device = device,
                enabled = state.isConnected,
                confirmingRevoke = isConfirmingRevoke,
                onRevokeTap = {
                    haptics.reject()
                    if (isConfirmingRevoke) {
                        confirmRevokeDeviceId = null
                        onRevokeDevice(device.deviceId)
                    } else {
                        confirmRevokeDeviceId = device.deviceId
                    }
                },
            )
            if (idx < state.devices.lastIndex) {
                HairlineDivider()
            }
        }
    }

    Spacer(modifier = Modifier.height(PaceSpacing.Sm))
    HairlineDivider()

    // 5. Connection section
    Spacer(modifier = Modifier.height(PaceSpacing.Sm))
    SectionLabel(text = "Connection")
    Spacer(modifier = Modifier.height(PaceSpacing.Xs))

    val canLeave = state.isInCall || state.isConnected
    PressScaleButton(
        onClick = {
            if (canLeave) {
                haptics.bargeInStop()
                onLeaveCall()
            } else {
                haptics.confirm()
                onJoinCall()
            }
        },
        enabled = canLeave || (!state.isRevoked && state.pairedHost != null),
        containerColor = PaceColors.Raised,
        contentColor = PaceColors.Ink,
        borderColor = PaceColors.Hairline,
        shape = RoundedCornerShape(PaceRadius.Control),
        minHeight = 48.dp,
        modifier = Modifier.fillMaxWidth(),
    ) {
        Text(
            text = if (canLeave) "Leave call" else "Join call",
            style = PaceTypography.label,
            color = PaceColors.Ink,
            maxLines = 1,
        )
    }

    Spacer(modifier = Modifier.height(PaceSpacing.Xs))

    PressScaleButton(
        onClick = {
            haptics.reject()
            if (confirmUnpair) {
                confirmUnpair = false
                onUnpair()
            } else {
                confirmUnpair = true
            }
        },
        containerColor = PaceColors.Deep,
        contentColor = PaceColors.Negative,
        borderColor = if (confirmUnpair) {
            PaceColors.Negative.copy(alpha = 0.6f)
        } else {
            PaceColors.Hairline
        },
        shape = RoundedCornerShape(PaceRadius.Control),
        minHeight = 48.dp,
        modifier = Modifier.fillMaxWidth(),
    ) {
        Text(
            text = if (confirmUnpair) "Tap again to unpair" else "Unpair this phone",
            style = PaceTypography.label,
            color = PaceColors.Negative,
            maxLines = 1,
        )
    }
}

@Composable
private fun WorkspaceInlineBrowser(
    state: PaceUiState,
    onBrowseWorkspaces: (path: String?) -> Unit,
    onSelectWorkspace: (path: String) -> Unit,
) {
    val browser = state.workspaceBrowser
    val boxShape = RoundedCornerShape(PaceRadius.Card)

    Column(
        modifier = Modifier
            .fillMaxWidth()
            .clip(boxShape)
            .background(PaceColors.Deep)
            .border(1.dp, PaceColors.Hairline, boxShape)
            .padding(horizontal = PaceSpacing.Sm, vertical = PaceSpacing.Xs),
    ) {
        if (browser == null) {
            Box(
                modifier = Modifier
                    .fillMaxWidth()
                    .defaultMinSize(minHeight = 48.dp),
                contentAlignment = Alignment.CenterStart,
            ) {
                Text(
                    text = "Loading folders…",
                    style = PaceTypography.bodySmall,
                    color = PaceColors.InkMuted,
                    maxLines = 1,
                )
            }
            return
        }

        if (browser.cwd.isNotBlank()) {
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .defaultMinSize(minHeight = 48.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Text(
                    text = browser.cwd,
                    style = PaceTypography.monoSmall,
                    color = PaceColors.InkMuted,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                    modifier = Modifier.weight(1f),
                )
                Spacer(modifier = Modifier.width(PaceSpacing.Xs))
                Box(
                    modifier = Modifier
                        .defaultMinSize(minWidth = 48.dp, minHeight = 48.dp)
                        .clip(RoundedCornerShape(PaceRadius.Control))
                        .clickable(
                            interactionSource = remember { MutableInteractionSource() },
                            indication = null,
                            role = Role.Button,
                        ) {
                            onSelectWorkspace(browser.cwd)
                        }
                        .padding(horizontal = PaceSpacing.Xs),
                    contentAlignment = Alignment.CenterEnd,
                ) {
                    Text(
                        text = "Use here",
                        style = PaceTypography.label,
                        color = PaceColors.Accent,
                        maxLines = 1,
                    )
                }
            }
            HairlineDivider()
        }

        val parent = resolveParentDirectory(browser.cwd)
        if (parent != null) {
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .defaultMinSize(minHeight = 48.dp)
                    .clickable(
                        interactionSource = remember { MutableInteractionSource() },
                        indication = null,
                        role = Role.Button,
                    ) {
                        onBrowseWorkspaces(parent)
                    },
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Icon(
                    imageVector = PaceIcons.ChevronLeft,
                    contentDescription = "Parent folder",
                    tint = PaceColors.InkMuted,
                    modifier = Modifier.size(16.dp),
                )
                Spacer(modifier = Modifier.width(PaceSpacing.Xs))
                Text(
                    text = "..",
                    style = PaceTypography.monoBody,
                    color = PaceColors.InkSecondary,
                    maxLines = 1,
                )
            }
            if (browser.entries.isNotEmpty()) {
                HairlineDivider()
            }
        }

        if (browser.entries.isEmpty()) {
            Box(
                modifier = Modifier
                    .fillMaxWidth()
                    .defaultMinSize(minHeight = 48.dp),
                contentAlignment = Alignment.CenterStart,
            ) {
                Text(
                    text = "No subfolders here",
                    style = PaceTypography.bodySmall,
                    color = PaceColors.InkMuted,
                    maxLines = 1,
                )
            }
        } else {
            browser.entries.forEachIndexed { idx, entry ->
                Row(
                    modifier = Modifier
                        .fillMaxWidth()
                        .defaultMinSize(minHeight = 48.dp),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Row(
                        modifier = Modifier
                            .weight(1f)
                            .defaultMinSize(minHeight = 48.dp)
                            .clickable(
                                interactionSource = remember { MutableInteractionSource() },
                                indication = null,
                                role = Role.Button,
                            ) {
                                onSelectWorkspace(entry.path)
                            },
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Icon(
                            imageVector = PaceIcons.Folder,
                            contentDescription = null,
                            tint = PaceColors.InkSecondary,
                            modifier = Modifier.size(16.dp),
                        )
                        Spacer(modifier = Modifier.width(PaceSpacing.Xs))
                        Text(
                            text = entry.name,
                            style = PaceTypography.body,
                            color = PaceColors.Ink,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                            modifier = Modifier.weight(1f, fill = false),
                        )
                        if (entry.isGitRepo) {
                            Spacer(modifier = Modifier.width(PaceSpacing.Xs))
                            Text(
                                text = "git",
                                style = PaceTypography.monoSmall,
                                color = PaceColors.Positive,
                                maxLines = 1,
                            )
                        }
                    }

                    Box(
                        modifier = Modifier
                            .defaultMinSize(minWidth = 48.dp, minHeight = 48.dp)
                            .clip(RoundedCornerShape(PaceRadius.Control))
                            .semantics { contentDescription = "Open ${entry.name}" }
                            .clickable(
                                interactionSource = remember { MutableInteractionSource() },
                                indication = null,
                                role = Role.Button,
                            ) {
                                onBrowseWorkspaces(entry.path)
                            },
                        contentAlignment = Alignment.CenterEnd,
                    ) {
                        Icon(
                            imageVector = PaceIcons.ChevronRight,
                            contentDescription = null,
                            tint = PaceColors.InkMuted,
                            modifier = Modifier.size(16.dp),
                        )
                    }
                }
                if (idx < browser.entries.lastIndex) {
                    HairlineDivider()
                }
            }
        }
    }
}

@Composable
private fun VoiceprintSettingsSection(
    state: PaceUiState,
    onStartEnrollment: () -> Unit,
    onCancelEnrollment: () -> Unit,
    onResetEnrollment: () -> Unit,
) {
    val totalClips = state.voiceprint.profiles.sumOf { it.clipCount }
    val statusText = when {
        state.isVoiceprintEnrolled && totalClips > 0 -> "Enrolled · $totalClips clips"
        state.isVoiceprintEnrolled -> "Enrolled"
        else -> "Not enrolled"
    }

    SectionLabel(text = "Voiceprint")
    Spacer(modifier = Modifier.height(PaceSpacing.Xxs))

    Row(
        modifier = Modifier.fillMaxWidth(),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        if (state.isVoiceprintEnrolled) {
            StatusDot(
                color = PaceColors.Positive,
                size = 6.dp,
            )
            Spacer(modifier = Modifier.width(PaceSpacing.Xs))
        }
        Text(
            text = statusText,
            style = PaceTypography.body,
            color = if (state.isVoiceprintEnrolled) PaceColors.Ink else PaceColors.InkSecondary,
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
        )
    }

    if (state.enrollment.active) {
        val targetClips = state.enrollment.targetClips.coerceAtLeast(1)
        val clipIndex = state.enrollment.clipIndex.coerceIn(0, targetClips)
        val progress = (clipIndex.toFloat() / targetClips.toFloat()).coerceIn(0.05f, 1f)

        Spacer(modifier = Modifier.height(PaceSpacing.Xs))

        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.SpaceBetween,
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Text(
                text = state.enrollment.message?.takeIf { it.isNotBlank() }
                    ?: "Speak naturally to enroll",
                style = PaceTypography.bodySmall,
                color = PaceColors.InkSecondary,
                maxLines = 2,
                overflow = TextOverflow.Ellipsis,
                modifier = Modifier.weight(1f),
            )
            Spacer(modifier = Modifier.width(PaceSpacing.Xs))
            Text(
                text = "$clipIndex/$targetClips",
                style = PaceTypography.monoSmall,
                color = PaceColors.Accent,
                maxLines = 1,
            )
        }

        Spacer(modifier = Modifier.height(PaceSpacing.Xs))

        Box(
            modifier = Modifier
                .fillMaxWidth()
                .height(4.dp)
                .clip(RoundedCornerShape(PaceRadius.Full))
                .background(PaceColors.Deep),
        ) {
            Box(
                modifier = Modifier
                    .fillMaxWidth(progress)
                    .fillMaxHeight()
                    .clip(RoundedCornerShape(PaceRadius.Full))
                    .background(PaceColors.Accent),
            )
        }

        Spacer(modifier = Modifier.height(PaceSpacing.Sm))

        PressScaleButton(
            onClick = onCancelEnrollment,
            enabled = state.isConnected,
            containerColor = PaceColors.Raised,
            contentColor = PaceColors.Ink,
            borderColor = PaceColors.Hairline,
            shape = RoundedCornerShape(PaceRadius.Control),
            minHeight = 48.dp,
            modifier = Modifier.fillMaxWidth(),
        ) {
            Text(
                text = "Cancel",
                style = PaceTypography.label,
                color = PaceColors.Ink,
                maxLines = 1,
            )
        }
    } else {
        Spacer(modifier = Modifier.height(PaceSpacing.Sm))
        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.spacedBy(PaceSpacing.Xs),
        ) {
            PressScaleButton(
                onClick = onStartEnrollment,
                enabled = state.isConnected,
                containerColor = PaceColors.Raised,
                contentColor = PaceColors.Ink,
                borderColor = PaceColors.Hairline,
                shape = RoundedCornerShape(PaceRadius.Control),
                minHeight = 48.dp,
                modifier = Modifier.weight(1f),
            ) {
                Text(
                    text = "Enroll",
                    style = PaceTypography.label,
                    color = PaceColors.Ink,
                    maxLines = 1,
                )
            }

            if (state.isVoiceprintEnrolled) {
                PressScaleButton(
                    onClick = onResetEnrollment,
                    enabled = state.isConnected,
                    containerColor = PaceColors.Deep,
                    contentColor = PaceColors.InkSecondary,
                    borderColor = PaceColors.Hairline,
                    shape = RoundedCornerShape(PaceRadius.Control),
                    minHeight = 48.dp,
                    modifier = Modifier.weight(1f),
                ) {
                    Text(
                        text = "Reset",
                        style = PaceTypography.label,
                        color = PaceColors.InkSecondary,
                        maxLines = 1,
                    )
                }
            }
        }
    }
}

@Composable
private fun SheetInlineErrorBanner(
    message: String,
    onDismiss: () -> Unit,
    modifier: Modifier = Modifier,
) {
    val shape = RoundedCornerShape(PaceRadius.Card)
    Row(
        modifier = modifier
            .clip(shape)
            .background(PaceColors.Deep)
            .border(1.dp, PaceColors.Negative.copy(alpha = 0.45f), shape)
            .padding(start = PaceSpacing.Sm, end = PaceSpacing.Xxs),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Text(
            text = message,
            style = PaceTypography.bodySmall,
            color = PaceColors.Negative,
            maxLines = 2,
            overflow = TextOverflow.Ellipsis,
            modifier = Modifier
                .weight(1f)
                .padding(vertical = PaceSpacing.Xs),
        )
        Box(
            modifier = Modifier
                .defaultMinSize(minWidth = 48.dp, minHeight = 48.dp)
                .clip(RoundedCornerShape(PaceRadius.Control))
                .semantics { contentDescription = "Dismiss error" }
                .clickable(
                    interactionSource = remember { MutableInteractionSource() },
                    indication = null,
                    role = Role.Button,
                    onClick = onDismiss,
                ),
            contentAlignment = Alignment.Center,
        ) {
            Icon(
                imageVector = PaceIcons.X,
                contentDescription = null,
                tint = PaceColors.InkMuted,
                modifier = Modifier.size(16.dp),
            )
        }
    }
}

@Composable
private fun PairedDeviceRow(
    device: PairedDeviceDto,
    enabled: Boolean,
    confirmingRevoke: Boolean,
    onRevokeTap: () -> Unit,
) {
    val subtitle = if (device.isCurrent) {
        "This phone"
    } else {
        formatDeviceLastSeen(device.lastSeenUnix)
    }
    val actionShape = RoundedCornerShape(PaceRadius.Control)

    Row(
        modifier = Modifier
            .fillMaxWidth()
            .defaultMinSize(minHeight = 48.dp)
            .padding(vertical = PaceSpacing.Xxs),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Column(
            modifier = Modifier
                .weight(1f)
                .padding(end = PaceSpacing.Xs),
        ) {
            Text(
                text = device.name.ifBlank { device.deviceId },
                style = if (device.isCurrent) PaceTypography.bodyMedium else PaceTypography.body,
                color = PaceColors.Ink,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
            Text(
                text = subtitle,
                style = PaceTypography.caption,
                color = if (device.isCurrent) PaceColors.Positive else PaceColors.InkMuted,
                maxLines = 1,
            )
        }

        Box(
            modifier = Modifier
                .defaultMinSize(minWidth = 48.dp, minHeight = 48.dp)
                .clip(actionShape)
                .then(
                    if (confirmingRevoke && enabled) {
                        Modifier
                            .background(PaceColors.Deep)
                            .border(1.dp, PaceColors.Negative.copy(alpha = 0.6f), actionShape)
                    } else {
                        Modifier
                    },
                )
                .clickable(
                    interactionSource = remember { MutableInteractionSource() },
                    indication = null,
                    enabled = enabled,
                    role = Role.Button,
                    onClick = onRevokeTap,
                )
                .padding(horizontal = if (confirmingRevoke) PaceSpacing.Sm else PaceSpacing.Xs),
            contentAlignment = if (confirmingRevoke) Alignment.Center else Alignment.CenterEnd,
        ) {
            Text(
                text = if (confirmingRevoke) "Confirm" else "Revoke",
                style = PaceTypography.label,
                color = if (enabled) PaceColors.Negative else PaceColors.InkMuted,
                maxLines = 1,
            )
        }
    }
}

internal fun resolveDisplayHarnesses(
    harnesses: List<AgentHarnessCatalogDto>,
    activeHarness: String = "",
): List<AgentHarnessCatalogDto> {
    val withModels = harnesses.filter { it.models.isNotEmpty() }
    val visible = withModels.filter {
        it.available || (activeHarness.isNotBlank() && it.id.equals(activeHarness, ignoreCase = true))
    }
    return if (visible.isNotEmpty()) visible else withModels
}

private fun isSttEntryActive(
    entry: SttModelEntryDto,
    entries: List<SttModelEntryDto>,
    activeMode: String,
    activeProvider: String,
    activeModel: String?,
): Boolean {
    if (!entry.mode.equals(activeMode, ignoreCase = true)) return false
    if (!entry.provider.equals(activeProvider, ignoreCase = true)) return false
    val cleanActiveModel = activeModel?.trim().orEmpty()
    if (cleanActiveModel.isNotEmpty()) {
        return entry.id.equals(cleanActiveModel, ignoreCase = true)
    }
    val sameProviderCount = entries.count {
        it.mode.equals(activeMode, ignoreCase = true) &&
            it.provider.equals(activeProvider, ignoreCase = true)
    }
    return entry.id.equals(entry.provider, ignoreCase = true) || sameProviderCount == 1
}

private fun isTtsEntryActive(
    entry: TtsModelEntryDto,
    entries: List<TtsModelEntryDto>,
    activeMode: String,
    activeProvider: String,
    activeModel: String?,
): Boolean {
    if (!entry.mode.equals(activeMode, ignoreCase = true)) return false
    if (!entry.provider.equals(activeProvider, ignoreCase = true)) return false
    val cleanActiveModel = activeModel?.trim().orEmpty()
    if (cleanActiveModel.isNotEmpty()) {
        return entry.id.equals(cleanActiveModel, ignoreCase = true)
    }
    val sameProviderCount = entries.count {
        it.mode.equals(activeMode, ignoreCase = true) &&
            it.provider.equals(activeProvider, ignoreCase = true)
    }
    return entry.id.equals(entry.provider, ignoreCase = true) || sameProviderCount == 1
}

private fun resolveParentDirectory(path: String): String? {
    val normalized = path.trim().replace('\\', '/').trimEnd('/')
    if (normalized.isEmpty()) return null
    val slashIdx = normalized.lastIndexOf('/')
    return when {
        slashIdx < 0 -> null
        slashIdx == 0 -> "/"
        else -> normalized.substring(0, slashIdx)
    }
}

private fun formatDeviceLastSeen(lastSeenUnix: Long): String {
    if (lastSeenUnix <= 0L) return "Last seen unknown"
    val nowSec = System.currentTimeMillis() / 1_000L
    val elapsed = (nowSec - lastSeenUnix).coerceAtLeast(0L)
    val age = when {
        elapsed < 60L -> "just now"
        elapsed < 3_600L -> "${elapsed / 60L}m ago"
        elapsed < 86_400L -> "${elapsed / 3_600L}h ago"
        else -> "${elapsed / 86_400L}d ago"
    }
    return "Last seen $age"
}
