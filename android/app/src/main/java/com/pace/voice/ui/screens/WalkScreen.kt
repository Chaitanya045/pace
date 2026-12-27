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
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.Icon
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.pace.voice.data.AssetDownloadState
import com.pace.voice.data.AudioRoute
import com.pace.voice.data.CallSessionState
import com.pace.voice.data.NoticeBanner
import com.pace.voice.data.PaceUiState
import com.pace.voice.data.VoicePhase
import com.pace.voice.ui.components.AcousticLevelTape
import com.pace.voice.ui.components.PressScaleButton
import com.pace.voice.ui.components.StatusDot
import com.pace.voice.ui.components.ThreadConversationList
import com.pace.voice.ui.theme.PaceColors
import com.pace.voice.ui.theme.PaceIcons
import com.pace.voice.ui.theme.PaceRadius
import com.pace.voice.ui.theme.PaceSpacing
import com.pace.voice.ui.theme.PaceTypography
import com.pace.voice.ui.theme.rememberPaceHaptics
import kotlin.math.roundToInt
import kotlinx.coroutines.delay

/**
 * Primary hands-free walking screen for PACE.
 *
 * Renders the quiet top bar, calm status headline with mono dB readout, the rolling
 * [AcousticLevelTape] signature moment, conditional inline banners (hidden during normal
 * walking), X-style [ThreadConversationList], and the thumb-zone bottom dock.
 */
@Composable
fun WalkScreen(
    state: PaceUiState,
    onToggleMute: () -> Unit,
    onPrimaryAction: () -> Unit,
    onOpenModels: () -> Unit,
    onJoinCall: () -> Unit,
    onLeaveCall: () -> Unit,
    onPairAgain: () -> Unit,
    onCancelAssetDownload: () -> Unit,
    onOpenSetup: () -> Unit,
    onDismissError: () -> Unit,
    onDismissNotice: () -> Unit,
    modifier: Modifier = Modifier,
) {
    val haptics = rememberPaceHaptics()

    val isMeterActive = state.isCallActive && (
        state.voicePhase == VoicePhase.LISTENING ||
            state.voicePhase == VoicePhase.ACTIVE ||
            state.voicePhase == VoicePhase.SPEAKING ||
            state.voicePhase == VoicePhase.ENROLLING
        )

    var nowMs by remember { mutableLongStateOf(System.currentTimeMillis()) }
    LaunchedEffect(state.turns.size) {
        nowMs = System.currentTimeMillis()
        while (state.turns.isNotEmpty()) {
            delay(15_000L)
            nowMs = System.currentTimeMillis()
        }
    }

    Column(
        modifier = modifier
            .fillMaxSize()
            .background(PaceColors.Canvas)
            .statusBarsPadding()
            .navigationBarsPadding()
            .padding(horizontal = PaceSpacing.Md),
    ) {
        WalkTopBar(
            workspaceName = state.shortWorkspaceName,
            audioRoute = state.audioRoute,
            statusDotColor = resolveStatusDotColor(state),
            onOpenModels = {
                haptics.sheetDetent()
                onOpenModels()
            },
        )

        WalkStatusHeadlineRow(
            headline = resolveHeadline(state),
            dbReadout = if (isMeterActive) {
                "${state.acousticTape.currentDb.roundToInt()} dB"
            } else {
                "— dB"
            },
        )

        AcousticLevelTape(
            tape = state.acousticTape,
            denoiserLabel = state.denoiserLabel,
            rttMs = state.rttMs,
            active = isMeterActive,
        )

        WalkConditionalBanner(
            state = state,
            onPairAgain = onPairAgain,
            onCancelAssetDownload = onCancelAssetDownload,
            onOpenSetup = onOpenSetup,
            onDismissError = onDismissError,
            onDismissNotice = onDismissNotice,
        )

        ThreadConversationList(
            turns = state.turns,
            activeModelSlug = state.activeModelSlug,
            nowMs = nowMs,
            emptyMessage = if (state.callSession == CallSessionState.IDLE) {
                "Tap Join to start a call"
            } else {
                "Ready when you are"
            },
            modifier = Modifier
                .weight(1f)
                .fillMaxWidth()
                .padding(top = PaceSpacing.Md),
        )

        WalkThumbDock(
            state = state,
            onToggleMute = {
                val currentlyMuted = state.muted || state.voicePhase == VoicePhase.MUTED
                haptics.muteToggle(!currentlyMuted)
                onToggleMute()
            },
            onPrimaryAction = {
                when (state.voicePhase) {
                    VoicePhase.SPEAKING -> haptics.bargeInStop()
                    VoicePhase.STANDBY -> haptics.standbyToggle(false)
                    else -> haptics.standbyToggle(true)
                }
                onPrimaryAction()
            },
            onJoinCall = {
                haptics.confirm()
                onJoinCall()
            },
            onLeaveCall = {
                haptics.bargeInStop()
                onLeaveCall()
            },
            modifier = Modifier
                .fillMaxWidth()
                .padding(top = PaceSpacing.Sm, bottom = PaceSpacing.Md),
        )
    }
}

@Composable
private fun WalkTopBar(
    workspaceName: String,
    audioRoute: AudioRoute,
    statusDotColor: Color,
    onOpenModels: () -> Unit,
) {
    val routeIcon = when (audioRoute) {
        AudioRoute.BUDS -> PaceIcons.Headphones
        AudioRoute.SPEAKER -> PaceIcons.Volume2
        AudioRoute.PHONE -> PaceIcons.Smartphone
    }
    val routeDescription = when (audioRoute) {
        AudioRoute.BUDS -> "Bluetooth earbuds audio route"
        AudioRoute.SPEAKER -> "Speakerphone audio route"
        AudioRoute.PHONE -> "Phone earpiece audio route"
    }

    Row(
        modifier = Modifier
            .fillMaxWidth()
            .height(48.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Text(
            text = "pace",
            style = PaceTypography.bodyMedium,
            color = PaceColors.Ink,
            maxLines = 1,
        )

        Spacer(modifier = Modifier.width(PaceSpacing.Md))

        Row(
            modifier = Modifier.weight(1f),
            horizontalArrangement = Arrangement.End,
            verticalAlignment = Alignment.CenterVertically,
        ) {
            if (workspaceName.isNotBlank()) {
                Text(
                    text = workspaceName,
                    style = PaceTypography.monoSmall,
                    color = PaceColors.InkMuted,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                    modifier = Modifier.weight(1f, fill = false),
                )
                Spacer(modifier = Modifier.width(PaceSpacing.Xs))
            }

            Icon(
                imageVector = routeIcon,
                contentDescription = routeDescription,
                tint = PaceColors.InkSecondary,
                modifier = Modifier.size(16.dp),
            )

            Spacer(modifier = Modifier.width(PaceSpacing.Xs))

            StatusDot(
                color = statusDotColor,
                size = 8.dp,
            )

            Spacer(modifier = Modifier.width(PaceSpacing.Xxs))

            Box(
                modifier = Modifier
                    .size(48.dp)
                    .clip(RoundedCornerShape(PaceRadius.Control))
                    .semantics { contentDescription = "Models & audio" }
                    .clickable(
                        interactionSource = remember { MutableInteractionSource() },
                        indication = null,
                        role = Role.Button,
                        onClick = onOpenModels,
                    ),
                contentAlignment = Alignment.CenterEnd,
            ) {
                Icon(
                    imageVector = PaceIcons.Sliders,
                    contentDescription = null,
                    tint = PaceColors.InkSecondary,
                    modifier = Modifier.size(18.dp),
                )
            }
        }
    }
}

@Composable
private fun WalkStatusHeadlineRow(
    headline: String,
    dbReadout: String,
) {
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .padding(top = PaceSpacing.Xs, bottom = PaceSpacing.Sm),
        horizontalArrangement = Arrangement.SpaceBetween,
    ) {
        Text(
            text = headline,
            style = PaceTypography.stateHeadline.copy(
                fontSize = 28.sp,
                lineHeight = 34.sp,
                letterSpacing = (-0.5).sp,
            ),
            color = PaceColors.Ink,
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
            modifier = Modifier
                .weight(1f, fill = false)
                .alignByBaseline(),
        )

        Spacer(modifier = Modifier.width(PaceSpacing.Sm))

        Text(
            text = dbReadout,
            style = PaceTypography.monoMedium,
            color = PaceColors.InkSecondary,
            maxLines = 1,
            modifier = Modifier.alignByBaseline(),
        )
    }
}

@Composable
private fun WalkConditionalBanner(
    state: PaceUiState,
    onPairAgain: () -> Unit,
    onCancelAssetDownload: () -> Unit,
    onOpenSetup: () -> Unit,
    onDismissError: () -> Unit,
    onDismissNotice: () -> Unit,
) {
    val bannerModifier = Modifier
        .fillMaxWidth()
        .padding(top = PaceSpacing.Sm)

    when {
        state.isRevoked -> ActionInlineBanner(
            message = "This phone was revoked",
            actionLabel = "Pair again",
            borderColor = PaceColors.Negative.copy(alpha = 0.45f),
            messageColor = PaceColors.Negative,
            onAction = onPairAgain,
            modifier = bannerModifier,
        )

        state.voicePhase == VoicePhase.SETUP_NEEDED -> ActionInlineBanner(
            message = "Finish setup to start talking",
            actionLabel = "Setup",
            borderColor = PaceColors.Hairline,
            messageColor = PaceColors.Ink,
            onAction = onOpenSetup,
            modifier = bannerModifier,
        )

        state.assetDownload != null -> AssetDownloadInlineBanner(
            download = state.assetDownload,
            onCancel = onCancelAssetDownload,
            modifier = bannerModifier,
        )

        !state.lastError.isNullOrBlank() -> DismissibleInlineBanner(
            text = state.lastError,
            textColor = PaceColors.Negative,
            borderColor = PaceColors.Negative.copy(alpha = 0.35f),
            onDismiss = onDismissError,
            modifier = bannerModifier,
        )

        state.notice != null -> NoticeInlineBanner(
            notice = state.notice,
            onDismiss = onDismissNotice,
            modifier = bannerModifier,
        )
    }
}

@Composable
private fun ActionInlineBanner(
    message: String,
    actionLabel: String,
    borderColor: Color,
    messageColor: Color,
    onAction: () -> Unit,
    modifier: Modifier = Modifier,
) {
    val shape = RoundedCornerShape(PaceRadius.Card)
    Row(
        modifier = modifier
            .clip(shape)
            .background(PaceColors.Card)
            .border(1.dp, borderColor, shape)
            .padding(start = PaceSpacing.Sm, end = PaceSpacing.Xs, top = PaceSpacing.Xs, bottom = PaceSpacing.Xs),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Text(
            text = message,
            style = PaceTypography.bodySmall,
            color = messageColor,
            maxLines = 2,
            overflow = TextOverflow.Ellipsis,
            modifier = Modifier
                .weight(1f)
                .padding(end = PaceSpacing.Xs),
        )
        PressScaleButton(
            onClick = onAction,
            containerColor = PaceColors.Raised,
            contentColor = PaceColors.Ink,
            borderColor = PaceColors.Hairline,
            shape = RoundedCornerShape(PaceRadius.Inner),
            minHeight = 48.dp,
            contentPadding = PaddingValues(horizontal = PaceSpacing.Sm),
        ) {
            Text(
                text = actionLabel,
                style = PaceTypography.label,
                color = PaceColors.Ink,
                maxLines = 1,
            )
        }
    }
}

@Composable
private fun AssetDownloadInlineBanner(
    download: AssetDownloadState,
    onCancel: () -> Unit,
    modifier: Modifier = Modifier,
) {
    val shape = RoundedCornerShape(PaceRadius.Card)
    val totalCount = download.assetCount.coerceAtLeast(1)
    val currentIndex = (download.assetIndex + 1).coerceIn(1, totalCount)
    val stageTitle = buildString {
        val cleanStage = download.stage.trim().ifEmpty { "downloading" }
            .replace('_', ' ')
            .replaceFirstChar { it.uppercase() }
        append(cleanStage)
        if (download.assetId.isNotBlank()) {
            append(" · ")
            append(download.assetId)
        }
    }
    val hasError = !download.error.isNullOrBlank()
    val headerText = if (hasError) download.error.orEmpty() else stageTitle
    val progress = download.progressFraction ?: 0.15f

    Column(
        modifier = modifier
            .clip(shape)
            .background(PaceColors.Card)
            .border(1.dp, PaceColors.Hairline, shape)
            .padding(start = PaceSpacing.Sm, end = PaceSpacing.Xs, top = PaceSpacing.Xs, bottom = PaceSpacing.Xs),
    ) {
        Row(
            modifier = Modifier.fillMaxWidth(),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Column(
                modifier = Modifier
                    .weight(1f)
                    .padding(end = PaceSpacing.Xs),
            ) {
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.SpaceBetween,
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Text(
                        text = headerText,
                        style = PaceTypography.bodySmall,
                        color = if (hasError) PaceColors.Negative else PaceColors.Ink,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                        modifier = Modifier.weight(1f, fill = false),
                    )
                    Spacer(modifier = Modifier.width(PaceSpacing.Xs))
                    Text(
                        text = "$currentIndex/$totalCount",
                        style = PaceTypography.monoSmall,
                        color = PaceColors.InkMuted,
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
                            .fillMaxWidth(progress.coerceIn(0.04f, 1f))
                            .fillMaxHeight()
                            .clip(RoundedCornerShape(PaceRadius.Full))
                            .background(PaceColors.Accent),
                    )
                }
            }

            Box(
                modifier = Modifier
                    .defaultMinSize(minWidth = 48.dp, minHeight = 48.dp)
                    .clip(RoundedCornerShape(PaceRadius.Inner))
                    .clickable(
                        interactionSource = remember { MutableInteractionSource() },
                        indication = null,
                        role = Role.Button,
                        onClick = onCancel,
                    )
                    .padding(horizontal = PaceSpacing.Xs),
                contentAlignment = Alignment.Center,
            ) {
                Text(
                    text = "Cancel",
                    style = PaceTypography.label,
                    color = PaceColors.InkSecondary,
                    maxLines = 1,
                )
            }
        }
    }
}

@Composable
private fun DismissibleInlineBanner(
    text: String,
    textColor: Color,
    borderColor: Color,
    onDismiss: () -> Unit,
    modifier: Modifier = Modifier,
) {
    val shape = RoundedCornerShape(PaceRadius.Card)
    Row(
        modifier = modifier
            .clip(shape)
            .background(PaceColors.Card)
            .border(1.dp, borderColor, shape)
            .padding(start = PaceSpacing.Sm, end = PaceSpacing.Xxs),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Text(
            text = text,
            style = PaceTypography.bodySmall,
            color = textColor,
            maxLines = 2,
            overflow = TextOverflow.Ellipsis,
            modifier = Modifier
                .weight(1f)
                .padding(vertical = PaceSpacing.Sm),
        )
        Box(
            modifier = Modifier
                .defaultMinSize(minWidth = 48.dp, minHeight = 48.dp)
                .clip(RoundedCornerShape(PaceRadius.Control))
                .semantics { contentDescription = "Dismiss message" }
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
private fun NoticeInlineBanner(
    notice: NoticeBanner,
    onDismiss: () -> Unit,
    modifier: Modifier = Modifier,
) {
    val message = when {
        notice.title.isNotBlank() && notice.body.isNotBlank() -> "${notice.title}: ${notice.body}"
        notice.body.isNotBlank() -> notice.body
        else -> notice.title
    }
    if (message.isBlank()) return
    DismissibleInlineBanner(
        text = message,
        textColor = PaceColors.InkSecondary,
        borderColor = PaceColors.Hairline,
        onDismiss = onDismiss,
        modifier = modifier,
    )
}

@Composable
private fun WalkThumbDock(
    state: PaceUiState,
    onToggleMute: () -> Unit,
    onPrimaryAction: () -> Unit,
    onJoinCall: () -> Unit,
    onLeaveCall: () -> Unit,
    modifier: Modifier = Modifier,
) {
    val dockShape = RoundedCornerShape(PaceRadius.Dock)
    val buttonShape = RoundedCornerShape(PaceRadius.Control)
    val isMuted = state.muted || state.voicePhase == VoicePhase.MUTED
    val controlsActive = state.isCallActive &&
        state.isConnected &&
        !state.isRevoked &&
        state.voicePhase != VoicePhase.SETUP_NEEDED

    val (primaryIcon, primaryLabel) = when (state.voicePhase) {
        VoicePhase.SPEAKING -> PaceIcons.Square to "Stop"
        VoicePhase.STANDBY -> PaceIcons.Play to "Listen"
        else -> PaceIcons.Pause to "Standby"
    }

    Row(
        modifier = modifier
            .clip(dockShape)
            .background(PaceColors.Card)
            .border(1.dp, PaceColors.Hairline, dockShape)
            .padding(PaceSpacing.Xs),
        horizontalArrangement = Arrangement.spacedBy(PaceSpacing.Xs),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        when (state.callSession) {
            CallSessionState.IDLE -> {
                PressScaleButton(
                    onClick = onJoinCall,
                    enabled = !state.isRevoked && state.pairedHost != null,
                    containerColor = PaceColors.Ink,
                    contentColor = PaceColors.CtaInk,
                    borderColor = null,
                    shape = buttonShape,
                    minHeight = 48.dp,
                    contentPadding = PaddingValues(horizontal = PaceSpacing.Sm),
                    modifier = Modifier.fillMaxWidth(),
                ) {
                    Icon(
                        imageVector = PaceIcons.Phone,
                        contentDescription = null,
                        tint = PaceColors.CtaInk,
                        modifier = Modifier.size(16.dp),
                    )
                    Spacer(modifier = Modifier.width(PaceSpacing.Xs))
                    Text(
                        text = "Join",
                        style = PaceTypography.label,
                        color = PaceColors.CtaInk,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                }
            }

            CallSessionState.JOINING,
            CallSessionState.RECONNECTING,
            -> {
                PressScaleButton(
                    onClick = onLeaveCall,
                    containerColor = PaceColors.Deep,
                    contentColor = PaceColors.Negative,
                    borderColor = PaceColors.Negative.copy(alpha = 0.45f),
                    shape = buttonShape,
                    minHeight = 48.dp,
                    contentPadding = PaddingValues(horizontal = PaceSpacing.Sm),
                    modifier = Modifier.fillMaxWidth(),
                ) {
                    Icon(
                        imageVector = PaceIcons.PhoneOff,
                        contentDescription = null,
                        tint = PaceColors.Negative,
                        modifier = Modifier.size(16.dp),
                    )
                    Spacer(modifier = Modifier.width(PaceSpacing.Xs))
                    Text(
                        text = "Leave",
                        style = PaceTypography.label,
                        color = PaceColors.Negative,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                }
            }

            CallSessionState.ACTIVE -> {
                PressScaleButton(
                    onClick = onToggleMute,
                    enabled = controlsActive,
                    containerColor = PaceColors.Raised,
                    contentColor = PaceColors.Ink,
                    borderColor = if (isMuted) PaceColors.Accent.copy(alpha = 0.45f) else PaceColors.Hairline,
                    shape = buttonShape,
                    minHeight = 48.dp,
                    contentPadding = PaddingValues(horizontal = PaceSpacing.Xs),
                    modifier = Modifier.weight(1f),
                ) {
                    Icon(
                        imageVector = PaceIcons.MicOff,
                        contentDescription = null,
                        tint = if (isMuted) PaceColors.Accent else PaceColors.Ink,
                        modifier = Modifier.size(16.dp),
                    )
                    Spacer(modifier = Modifier.width(PaceSpacing.Xxs))
                    Text(
                        text = if (isMuted) "Unmute" else "Mute",
                        style = PaceTypography.label,
                        color = PaceColors.Ink,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                }

                PressScaleButton(
                    onClick = onPrimaryAction,
                    enabled = controlsActive,
                    containerColor = PaceColors.Ink,
                    contentColor = PaceColors.CtaInk,
                    borderColor = null,
                    shape = buttonShape,
                    minHeight = 48.dp,
                    contentPadding = PaddingValues(horizontal = PaceSpacing.Xs),
                    modifier = Modifier.weight(1.1f),
                ) {
                    Icon(
                        imageVector = primaryIcon,
                        contentDescription = null,
                        tint = PaceColors.CtaInk,
                        modifier = Modifier.size(16.dp),
                    )
                    Spacer(modifier = Modifier.width(PaceSpacing.Xxs))
                    Text(
                        text = primaryLabel,
                        style = PaceTypography.label,
                        color = PaceColors.CtaInk,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                }

                PressScaleButton(
                    onClick = onLeaveCall,
                    containerColor = PaceColors.Deep,
                    contentColor = PaceColors.Negative,
                    borderColor = PaceColors.Negative.copy(alpha = 0.45f),
                    shape = buttonShape,
                    minHeight = 48.dp,
                    contentPadding = PaddingValues(horizontal = PaceSpacing.Xs),
                    modifier = Modifier.weight(1f),
                ) {
                    Icon(
                        imageVector = PaceIcons.PhoneOff,
                        contentDescription = null,
                        tint = PaceColors.Negative,
                        modifier = Modifier.size(16.dp),
                    )
                    Spacer(modifier = Modifier.width(PaceSpacing.Xxs))
                    Text(
                        text = "Leave",
                        style = PaceTypography.label,
                        color = PaceColors.Negative,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                }
            }
        }
    }
}

private fun resolveHeadline(state: PaceUiState): String = when {
    state.isRevoked -> "Access revoked"
    state.callSession == CallSessionState.IDLE -> "Ready"
    state.callSession == CallSessionState.JOINING -> "Joining"
    state.callSession == CallSessionState.RECONNECTING -> "Reconnecting"
    else -> resolveVoicePhaseHeadline(state.voicePhase)
}

private fun resolveVoicePhaseHeadline(phase: VoicePhase): String = when (phase) {
    VoicePhase.LISTENING,
    VoicePhase.ACTIVE,
    -> "Listening"
    VoicePhase.SPEAKING -> "Speaking"
    VoicePhase.THINKING -> "Thinking"
    VoicePhase.MUTED -> "Muted"
    VoicePhase.STANDBY -> "Standby"
    VoicePhase.ENROLLING -> "Enrolling"
    VoicePhase.CONNECTING -> "Connecting"
    VoicePhase.SETUP_NEEDED -> "Setup needed"
    VoicePhase.REVOKED -> "Access revoked"
    VoicePhase.DISCONNECTED -> "Offline"
}

private fun resolveStatusDotColor(state: PaceUiState): Color = when {
    state.isRevoked -> PaceColors.Negative
    state.callSession == CallSessionState.ACTIVE && (
        state.voicePhase == VoicePhase.LISTENING ||
            state.voicePhase == VoicePhase.ACTIVE ||
            state.voicePhase == VoicePhase.SPEAKING
        ) -> PaceColors.Positive
    state.callSession == CallSessionState.JOINING ||
        state.callSession == CallSessionState.RECONNECTING ||
        state.voicePhase == VoicePhase.ENROLLING ||
        state.voicePhase == VoicePhase.THINKING -> PaceColors.Accent
    else -> PaceColors.InkMuted
}
