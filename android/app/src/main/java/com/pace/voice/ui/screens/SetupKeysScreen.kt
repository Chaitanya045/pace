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
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.BasicTextField
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Icon
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.focus.onFocusChanged
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.text.input.VisualTransformation
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import com.pace.voice.data.ApiKeyStatusDto
import com.pace.voice.data.AssetDownloadState
import com.pace.voice.data.PaceUiState
import com.pace.voice.ui.components.HairlineDivider
import com.pace.voice.ui.components.PressScaleButton
import com.pace.voice.ui.components.SectionLabel
import com.pace.voice.ui.theme.PaceColors
import com.pace.voice.ui.theme.PaceIcons
import com.pace.voice.ui.theme.PaceRadius
import com.pace.voice.ui.theme.PaceSpacing
import com.pace.voice.ui.theme.PaceTypography
import com.pace.voice.ui.theme.rememberPaceHaptics
import kotlin.math.roundToInt

private data class ProviderKeySpec(
    val id: String,
    val label: String,
    val recommended: Boolean = false,
)

private val ORDERED_PROVIDERS = listOf(
    ProviderKeySpec(id = "openrouter", label = "OpenRouter", recommended = true),
    ProviderKeySpec(id = "t3code", label = "T3 Code token"),
    ProviderKeySpec(id = "deepgram", label = "Deepgram"),
    ProviderKeySpec(id = "anthropic", label = "Anthropic"),
    ProviderKeySpec(id = "openai", label = "OpenAI"),
    ProviderKeySpec(id = "groq", label = "Groq"),
    ProviderKeySpec(id = "inworld", label = "Inworld"),
)

@Composable
fun SetupKeysScreen(
    state: PaceUiState,
    keyStatusFeedback: Map<String, String>,
    savingProvider: String?,
    onSaveApiKey: (provider: String, apiKey: String) -> Unit,
    onDeleteApiKey: (provider: String) -> Unit,
    onOpenModelsSheet: () -> Unit,
    onEnsureAssets: () -> Unit,
    onCancelAssets: () -> Unit,
    onStartWalking: () -> Unit,
    onBackToWalk: (() -> Unit)?,
    modifier: Modifier = Modifier,
) {
    val haptics = rememberPaceHaptics()
    val keysByProvider = remember(state.keys) {
        state.keys.associateBy { it.provider.trim().lowercase() }
    }

    Column(
        modifier = modifier
            .fillMaxSize()
            .background(PaceColors.Canvas)
            .statusBarsPadding()
            .navigationBarsPadding()
            .imePadding(),
    ) {
        SetupHeader(
            onBackToWalk = onBackToWalk,
        )

        HairlineDivider()

        Column(
            modifier = Modifier
                .weight(1f)
                .verticalScroll(rememberScrollState())
                .padding(horizontal = PaceSpacing.Lg, vertical = PaceSpacing.Md),
            verticalArrangement = Arrangement.spacedBy(PaceSpacing.Lg),
        ) {
            Column(verticalArrangement = Arrangement.spacedBy(PaceSpacing.Xs)) {
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.SpaceBetween,
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    SectionLabel(text = "API keys")
                    if (!state.isConnected) {
                        Text(
                            text = "Connect to save keys",
                            style = PaceTypography.caption,
                            color = PaceColors.InkMuted,
                            maxLines = 1,
                        )
                    }
                }

                val cardShape = RoundedCornerShape(PaceRadius.Card)
                Column(
                    modifier = Modifier
                        .fillMaxWidth()
                        .clip(cardShape)
                        .background(PaceColors.Card)
                        .border(1.dp, PaceColors.Hairline, cardShape),
                ) {
                    ORDERED_PROVIDERS.forEachIndexed { index, spec ->
                        val status = keysByProvider[spec.id]
                        val feedback = keyStatusFeedback[spec.id]
                        val isSavingThis = savingProvider?.equals(spec.id, ignoreCase = true) == true

                        ProviderKeyRow(
                            spec = spec,
                            status = status,
                            feedback = feedback,
                            isConnected = state.isConnected,
                            isSaving = isSavingThis,
                            onSave = { rawKey ->
                                haptics.confirm()
                                onSaveApiKey(spec.id, rawKey)
                            },
                            onDelete = {
                                haptics.segmentTick()
                                onDeleteApiKey(spec.id)
                            },
                        )

                        if (index < ORDERED_PROVIDERS.lastIndex) {
                            HairlineDivider()
                        }
                    }
                }
            }

            DefaultsSummaryCard(
                state = state,
                onOpenModelsSheet = onOpenModelsSheet,
            )

            if (state.setupPending || state.assetDownload != null) {
                AssetsReadinessCard(
                    setupPending = state.setupPending,
                    download = state.assetDownload,
                    onEnsureAssets = {
                        haptics.confirm()
                        onEnsureAssets()
                    },
                    onCancelAssets = {
                        haptics.segmentTick()
                        onCancelAssets()
                    },
                )
            }

            Spacer(modifier = Modifier.height(PaceSpacing.Xs))
        }

        HairlineDivider()

        Box(
            modifier = Modifier
                .fillMaxWidth()
                .background(PaceColors.Canvas)
                .padding(horizontal = PaceSpacing.Lg, vertical = PaceSpacing.Sm),
        ) {
            PressScaleButton(
                onClick = {
                    haptics.confirm()
                    onStartWalking()
                },
                containerColor = PaceColors.Ink,
                contentColor = PaceColors.CtaInk,
                borderColor = null,
                modifier = Modifier.fillMaxWidth(),
            ) {
                Text(
                    text = "Start walking",
                    style = PaceTypography.bodyMedium,
                    color = PaceColors.CtaInk,
                )
            }
        }
    }
}

@Composable
private fun SetupHeader(
    onBackToWalk: (() -> Unit)?,
) {
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .padding(
                start = if (onBackToWalk != null) PaceSpacing.Xs else PaceSpacing.Lg,
                end = PaceSpacing.Lg,
                top = PaceSpacing.Sm,
                bottom = PaceSpacing.Md,
            ),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        if (onBackToWalk != null) {
            Box(
                modifier = Modifier
                    .size(48.dp)
                    .clip(RoundedCornerShape(PaceRadius.Control))
                    .clickable(
                        interactionSource = remember { MutableInteractionSource() },
                        indication = null,
                        role = Role.Button,
                        onClick = onBackToWalk,
                    ),
                contentAlignment = Alignment.Center,
            ) {
                Icon(
                    imageVector = PaceIcons.ChevronLeft,
                    contentDescription = "Back",
                    tint = PaceColors.Ink,
                    modifier = Modifier.size(20.dp),
                )
            }
            Spacer(modifier = Modifier.width(PaceSpacing.Xxs))
        }

        Column(verticalArrangement = Arrangement.spacedBy(PaceSpacing.Xxs)) {
            Text(
                text = "API keys & defaults",
                style = PaceTypography.stateHeadline,
                color = PaceColors.Ink,
            )
            Text(
                text = "Keys stay encrypted on your host",
                style = PaceTypography.bodySmall,
                color = PaceColors.InkSecondary,
            )
        }
    }
}

@Composable
private fun ProviderKeyRow(
    spec: ProviderKeySpec,
    status: ApiKeyStatusDto?,
    feedback: String?,
    isConnected: Boolean,
    isSaving: Boolean,
    onSave: (String) -> Unit,
    onDelete: () -> Unit,
) {
    // Strictly local write-only draft state; cleared immediately on Save so raw keys never linger.
    var draftKey by remember(spec.id) { mutableStateOf("") }
    var revealKey by remember(spec.id) { mutableStateOf(false) }
    var focused by remember(spec.id) { mutableStateOf(false) }

    val configured = status?.configured == true
    val maskedHint = status?.maskedHint?.takeIf { it.isNotBlank() }

    val submitKey = {
        val trimmed = draftKey.trim()
        if (trimmed.isNotEmpty() && isConnected && !isSaving) {
            draftKey = ""
            revealKey = false
            onSave(trimmed)
        }
    }

    Column(
        modifier = Modifier
            .fillMaxWidth()
            .padding(PaceSpacing.Md),
        verticalArrangement = Arrangement.spacedBy(PaceSpacing.Xs),
    ) {
        Row(
            modifier = Modifier.fillMaxWidth(),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.SpaceBetween,
        ) {
            Row(
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(PaceSpacing.Xs),
                modifier = Modifier.weight(1f),
            ) {
                Text(
                    text = spec.label,
                    style = PaceTypography.bodyMedium,
                    color = PaceColors.Ink,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
                if (spec.recommended) {
                    Text(
                        text = "Recommended",
                        style = PaceTypography.caption,
                        color = PaceColors.Accent,
                    )
                }
            }

            if (configured) {
                Row(
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(PaceSpacing.Xxs),
                ) {
                    Icon(
                        imageVector = PaceIcons.Check,
                        contentDescription = null,
                        tint = PaceColors.Positive,
                        modifier = Modifier.size(14.dp),
                    )
                    Text(
                        text = "Configured",
                        style = PaceTypography.caption,
                        color = PaceColors.Positive,
                    )
                    Box(
                        modifier = Modifier
                            .defaultMinSize(minWidth = 48.dp, minHeight = 48.dp)
                            .clip(RoundedCornerShape(PaceRadius.Control))
                            .clickable(
                                interactionSource = remember { MutableInteractionSource() },
                                indication = null,
                                enabled = isConnected && !isSaving,
                                role = Role.Button,
                                onClick = onDelete,
                            ),
                        contentAlignment = Alignment.CenterEnd,
                    ) {
                        Icon(
                            imageVector = PaceIcons.Trash2,
                            contentDescription = "Remove ${spec.label} key",
                            tint = if (!isConnected || isSaving) PaceColors.InkMuted else PaceColors.InkSecondary,
                            modifier = Modifier.size(16.dp),
                        )
                    }
                }
            }
        }

        if (configured && maskedHint != null) {
            Text(
                text = maskedHint,
                style = PaceTypography.monoSmall,
                color = PaceColors.InkMuted,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
        }

        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.spacedBy(PaceSpacing.Xs),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            val inputShape = RoundedCornerShape(PaceRadius.Control)
            val borderColor = if (focused) PaceColors.InkSecondary else PaceColors.InputBorder

            Row(
                modifier = Modifier
                    .weight(1f)
                    .defaultMinSize(minHeight = 48.dp)
                    .clip(inputShape)
                    .background(PaceColors.Deep)
                    .border(1.dp, borderColor, inputShape)
                    .padding(start = PaceSpacing.Sm),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                BasicTextField(
                    value = draftKey,
                    onValueChange = { draftKey = it },
                    enabled = !isSaving,
                    singleLine = true,
                    textStyle = PaceTypography.monoBody.copy(color = PaceColors.Ink),
                    cursorBrush = SolidColor(PaceColors.Accent),
                    visualTransformation = if (revealKey) {
                        VisualTransformation.None
                    } else {
                        PasswordVisualTransformation()
                    },
                    keyboardOptions = KeyboardOptions(
                        keyboardType = KeyboardType.Password,
                        autoCorrectEnabled = false,
                        imeAction = ImeAction.Done,
                    ),
                    keyboardActions = KeyboardActions(onDone = { submitKey() }),
                    modifier = Modifier
                        .weight(1f)
                        .onFocusChanged { focused = it.isFocused },
                    decorationBox = { innerTextField ->
                        if (draftKey.isEmpty()) {
                            Text(
                                text = when {
                                    configured && spec.id == "t3code" -> "Enter new token to replace"
                                    configured -> "Enter new key to replace"
                                    spec.id == "t3code" -> "Paste T3 session token"
                                    else -> "Paste API key"
                                },
                                style = PaceTypography.bodySmall,
                                color = PaceColors.InkMuted,
                                maxLines = 1,
                                overflow = TextOverflow.Ellipsis,
                            )
                        }
                        innerTextField()
                    },
                )

                Box(
                    modifier = Modifier
                        .size(48.dp)
                        .clip(RoundedCornerShape(PaceRadius.Control))
                        .clickable(
                            interactionSource = remember { MutableInteractionSource() },
                            indication = null,
                            role = Role.Button,
                            onClick = { revealKey = !revealKey },
                        ),
                    contentAlignment = Alignment.Center,
                ) {
                    Icon(
                        imageVector = if (revealKey) PaceIcons.EyeOff else PaceIcons.Eye,
                        contentDescription = if (revealKey) "Hide key" else "Show key",
                        tint = PaceColors.InkSecondary,
                        modifier = Modifier.size(18.dp),
                    )
                }
            }

            PressScaleButton(
                onClick = submitKey,
                enabled = draftKey.isNotBlank() && isConnected && !isSaving,
                containerColor = PaceColors.Raised,
                contentColor = PaceColors.Ink,
                contentPadding = PaddingValues(horizontal = PaceSpacing.Md),
            ) {
                Text(
                    text = if (isSaving) "Saving…" else "Save",
                    style = PaceTypography.label,
                    color = PaceColors.Ink,
                )
            }
        }

        if (!feedback.isNullOrBlank()) {
            val feedbackColor = when {
                feedback.startsWith("Saved", ignoreCase = true) -> PaceColors.Positive
                feedback.equals("Removed", ignoreCase = true) -> PaceColors.InkSecondary
                else -> PaceColors.Negative
            }
            Text(
                text = feedback,
                style = PaceTypography.caption,
                color = feedbackColor,
            )
        }
    }
}

@Composable
private fun DefaultsSummaryCard(
    state: PaceUiState,
    onOpenModelsSheet: () -> Unit,
) {
    val coordinator = state.activeConfig.coordinator
    val selectedModel = coordinator.modelSelection?.model?.trim()?.ifEmpty { null }
        ?: coordinator.model?.trim()?.ifEmpty { null }
    val selectedEffort = coordinator.modelSelection?.firstReasoningValue()
    val agentValue = when {
        selectedModel != null && selectedEffort != null -> "$selectedModel ($selectedEffort)"
        selectedModel != null -> selectedModel
        else -> coordinator.harness.ifBlank { "Default" }
    }
    val speechValue = state.activeConfig.speech.stt.model?.trim()?.ifEmpty { null }
        ?: state.activeConfig.speech.stt.provider.ifBlank { "Default" }
    val voiceValue = state.activeConfig.speech.tts.voice?.trim()?.ifEmpty { null }
        ?: state.activeConfig.speech.tts.provider.ifBlank { "Default" }
    val workspaceValue = state.shortWorkspaceName.ifBlank { "Not set" }

    Column(verticalArrangement = Arrangement.spacedBy(PaceSpacing.Xs)) {
        Row(
            modifier = Modifier.fillMaxWidth(),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.SpaceBetween,
        ) {
            SectionLabel(text = "Defaults")

            PressScaleButton(
                onClick = onOpenModelsSheet,
                containerColor = PaceColors.Card,
                contentColor = PaceColors.Ink,
                borderColor = PaceColors.Hairline,
                contentPadding = PaddingValues(horizontal = PaceSpacing.Sm),
            ) {
                Text(
                    text = "Change",
                    style = PaceTypography.label,
                    color = PaceColors.Ink,
                )
            }
        }

        val cardShape = RoundedCornerShape(PaceRadius.Card)
        Column(
            modifier = Modifier
                .fillMaxWidth()
                .clip(cardShape)
                .background(PaceColors.Deep)
                .border(1.dp, PaceColors.Hairline, cardShape),
        ) {
            DefaultSummaryRow(label = "Agent", value = agentValue)
            HairlineDivider()
            DefaultSummaryRow(label = "Speech", value = speechValue)
            HairlineDivider()
            DefaultSummaryRow(label = "Voice", value = voiceValue)
            HairlineDivider()
            DefaultSummaryRow(label = "Workspace", value = workspaceValue)
        }
    }
}

@Composable
private fun DefaultSummaryRow(
    label: String,
    value: String,
) {
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .padding(horizontal = PaceSpacing.Md, vertical = PaceSpacing.Sm),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.SpaceBetween,
    ) {
        Text(
            text = label,
            style = PaceTypography.bodySmall,
            color = PaceColors.InkSecondary,
        )
        Spacer(modifier = Modifier.width(PaceSpacing.Md))
        Text(
            text = value,
            style = PaceTypography.monoBody,
            color = PaceColors.Ink,
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
        )
    }
}

@Composable
private fun AssetsReadinessCard(
    setupPending: Boolean,
    download: AssetDownloadState?,
    onEnsureAssets: () -> Unit,
    onCancelAssets: () -> Unit,
) {
    val cardShape = RoundedCornerShape(PaceRadius.Card)

    Column(
        modifier = Modifier
            .fillMaxWidth()
            .clip(cardShape)
            .background(PaceColors.Card)
            .border(1.dp, PaceColors.Hairline, cardShape)
            .padding(PaceSpacing.Md),
        verticalArrangement = Arrangement.spacedBy(PaceSpacing.Sm),
    ) {
        if (download != null) {
            val fraction = download.progressFraction
            val stageLabel = buildString {
                val cleanStage = download.stage.trim().ifEmpty { "downloading" }
                    .replace('_', ' ')
                    .replaceFirstChar { it.uppercaseChar() }
                append(cleanStage)
                if (download.assetId.isNotBlank()) {
                    append(": ")
                    append(download.assetId)
                }
            }

            Row(
                modifier = Modifier.fillMaxWidth(),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.SpaceBetween,
            ) {
                Text(
                    text = stageLabel,
                    style = PaceTypography.bodySmall,
                    color = PaceColors.Ink,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                    modifier = Modifier.weight(1f),
                )
                if (fraction != null) {
                    Spacer(modifier = Modifier.width(PaceSpacing.Xs))
                    Text(
                        text = "${(fraction * 100f).roundToInt()}%",
                        style = PaceTypography.monoSmall,
                        color = PaceColors.InkSecondary,
                    )
                }
            }

            Box(
                modifier = Modifier
                    .fillMaxWidth()
                    .height(4.dp)
                    .clip(RoundedCornerShape(PaceRadius.Full))
                    .background(PaceColors.Deep),
            ) {
                Box(
                    modifier = Modifier
                        .fillMaxWidth(fraction = (fraction ?: 0.25f).coerceIn(0.04f, 1f))
                        .fillMaxHeight()
                        .clip(RoundedCornerShape(PaceRadius.Full))
                        .background(PaceColors.Accent),
                )
            }

            if (!download.error.isNullOrBlank()) {
                Text(
                    text = download.error,
                    style = PaceTypography.caption,
                    color = PaceColors.Negative,
                )
            }

            PressScaleButton(
                onClick = onCancelAssets,
                containerColor = PaceColors.Raised,
                contentColor = PaceColors.Ink,
                contentPadding = PaddingValues(horizontal = PaceSpacing.Md),
            ) {
                Text(
                    text = "Cancel",
                    style = PaceTypography.label,
                    color = PaceColors.Ink,
                )
            }
        } else if (setupPending) {
            Text(
                text = "Speech models need to be downloaded on your host before walking.",
                style = PaceTypography.bodySmall,
                color = PaceColors.InkSecondary,
            )
            PressScaleButton(
                onClick = onEnsureAssets,
                containerColor = PaceColors.Raised,
                contentColor = PaceColors.Ink,
                modifier = Modifier.fillMaxWidth(),
            ) {
                Icon(
                    imageVector = PaceIcons.Download,
                    contentDescription = null,
                    tint = PaceColors.Ink,
                    modifier = Modifier.size(16.dp),
                )
                Spacer(modifier = Modifier.width(PaceSpacing.Xs))
                Text(
                    text = "Download required speech models",
                    style = PaceTypography.label,
                    color = PaceColors.Ink,
                )
            }
        }
    }
}
