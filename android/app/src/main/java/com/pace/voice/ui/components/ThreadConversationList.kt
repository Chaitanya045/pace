package com.pace.voice.ui.components

import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.IntrinsicSize
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.itemsIndexed
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.material3.Icon
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import com.pace.voice.data.ConversationTurn
import com.pace.voice.data.TurnRole
import com.pace.voice.ui.theme.LocalReducedMotion
import com.pace.voice.ui.theme.PaceColors
import com.pace.voice.ui.theme.PaceIcons
import com.pace.voice.ui.theme.PaceSpacing
import com.pace.voice.ui.theme.PaceTypography

private val AVATAR_SIZE = 32.dp
private val RAIL_WIDTH = 2.dp

/**
 * X-style thread-connected conversation transcript list.
 *
 * Renders 32dp circular `Y` / `P` monogram avatars linked vertically by a 2dp
 * [PaceColors.ThreadRail] line with zero card boxes around individual turns,
 * plus compact inline [TurnRole.STATUS] confirmation lines.
 */
@Composable
fun ThreadConversationList(
    turns: List<ConversationTurn>,
    activeModelSlug: String,
    modifier: Modifier = Modifier,
    nowMs: Long = System.currentTimeMillis(),
    emptyMessage: String = "Ready when you are",
) {
    if (turns.isEmpty()) {
        Box(
            modifier = modifier.fillMaxWidth(),
            contentAlignment = Alignment.Center,
        ) {
            Text(
                text = emptyMessage,
                style = PaceTypography.bodySmall,
                color = PaceColors.InkMuted,
                maxLines = 1,
            )
        }
        return
    }

    val listState = rememberLazyListState()
    val reducedMotion = LocalReducedMotion.current
    val lastTurn = turns.lastOrNull()
    val lastTurnId = lastTurn?.id
    val lastTurnText = lastTurn?.text

    LaunchedEffect(lastTurnId, lastTurnText) {
        if (turns.isNotEmpty()) {
            val targetIndex = turns.lastIndex
            if (reducedMotion) {
                listState.scrollToItem(targetIndex)
            } else {
                listState.animateScrollToItem(targetIndex)
            }
        }
    }

    LazyColumn(
        state = listState,
        modifier = modifier.fillMaxWidth(),
        contentPadding = PaddingValues(vertical = PaceSpacing.Xs),
    ) {
        itemsIndexed(
            items = turns,
            key = { _, turn -> turn.id },
        ) { index, turn ->
            val isLast = index == turns.lastIndex
            val hasFollowingTurn = hasFollowingConversationalTurn(turns, index)

            when (turn.role) {
                TurnRole.STATUS -> StatusThreadRow(
                    turn = turn,
                    showRailContinuation = !isLast && hasFollowingTurn,
                )

                TurnRole.USER,
                TurnRole.ASSISTANT,
                -> ConversationThreadRow(
                    turn = turn,
                    activeModelSlug = activeModelSlug,
                    nowMs = nowMs,
                    showBottomRail = hasFollowingTurn,
                    nextItemIsStatus = turns.getOrNull(index + 1)?.role == TurnRole.STATUS,
                )
            }
        }
    }
}

@Composable
private fun ConversationThreadRow(
    turn: ConversationTurn,
    activeModelSlug: String,
    nowMs: Long,
    showBottomRail: Boolean,
    nextItemIsStatus: Boolean,
) {
    val isUser = turn.role == TurnRole.USER
    val monogram = if (isUser) "Y" else "P"
    val authorName = if (isUser) "You" else "pace"
    val handle = resolveAuthorHandle(turn, activeModelSlug)
    val ageLabel = formatRelativeAge(nowMs, turn.timestampMs)
    val bodyText = if (turn.isFinal) turn.text else "${turn.text}…"

    Row(
        modifier = Modifier
            .fillMaxWidth()
            .height(IntrinsicSize.Min),
    ) {
        Column(
            modifier = Modifier
                .width(AVATAR_SIZE)
                .fillMaxHeight(),
            horizontalAlignment = Alignment.CenterHorizontally,
        ) {
            Box(
                modifier = Modifier
                    .size(AVATAR_SIZE)
                    .clip(CircleShape)
                    .background(PaceColors.Raised)
                    .border(1.dp, PaceColors.HairlineStrong, CircleShape),
                contentAlignment = Alignment.Center,
            ) {
                Text(
                    text = monogram,
                    style = PaceTypography.monogram,
                    color = PaceColors.Ink,
                    maxLines = 1,
                )
            }

            if (showBottomRail) {
                Box(
                    modifier = Modifier
                        .padding(
                            top = PaceSpacing.Xxs,
                            bottom = if (nextItemIsStatus) 0.dp else PaceSpacing.Xxs,
                        )
                        .width(RAIL_WIDTH)
                        .weight(1f)
                        .background(PaceColors.ThreadRail),
                )
            }
        }

        Column(
            modifier = Modifier
                .weight(1f)
                .padding(
                    start = PaceSpacing.Sm,
                    bottom = if (showBottomRail) PaceSpacing.Md else PaceSpacing.Xs,
                ),
        ) {
            Row(
                modifier = Modifier.fillMaxWidth(),
            ) {
                Text(
                    text = authorName,
                    style = PaceTypography.bodyMedium,
                    color = PaceColors.Ink,
                    maxLines = 1,
                    modifier = Modifier.alignByBaseline(),
                )
                Spacer(modifier = Modifier.width(PaceSpacing.Xxs))
                Text(
                    text = handle,
                    style = PaceTypography.bodySmall,
                    color = PaceColors.InkMuted,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                    modifier = Modifier
                        .weight(1f)
                        .alignByBaseline(),
                )
                Spacer(modifier = Modifier.width(PaceSpacing.Xs))
                Text(
                    text = ageLabel,
                    style = PaceTypography.monoSmall,
                    color = PaceColors.InkMuted,
                    maxLines = 1,
                    modifier = Modifier.alignByBaseline(),
                )
            }

            Text(
                text = bodyText,
                style = PaceTypography.body,
                color = PaceColors.Ink,
                modifier = Modifier.padding(top = PaceSpacing.Xxs),
            )
        }
    }
}

@Composable
private fun StatusThreadRow(
    turn: ConversationTurn,
    showRailContinuation: Boolean,
) {
    val accentColor = if (turn.statusOk) PaceColors.Positive else PaceColors.Negative
    val textColor = if (turn.statusOk) PaceColors.Positive else PaceColors.InkMuted
    val statusIcon = if (turn.statusOk) PaceIcons.Check else PaceIcons.AlertCircle

    Row(
        modifier = Modifier
            .fillMaxWidth()
            .height(IntrinsicSize.Min),
    ) {
        Box(
            modifier = Modifier
                .width(AVATAR_SIZE)
                .fillMaxHeight(),
            contentAlignment = Alignment.Center,
        ) {
            if (showRailContinuation) {
                Box(
                    modifier = Modifier
                        .width(RAIL_WIDTH)
                        .fillMaxHeight()
                        .background(PaceColors.ThreadRail),
                )
            }
        }

        Row(
            modifier = Modifier
                .weight(1f)
                .padding(
                    start = PaceSpacing.Sm,
                    top = PaceSpacing.Xxs,
                    bottom = if (showRailContinuation) PaceSpacing.Sm else PaceSpacing.Xs,
                ),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Icon(
                imageVector = statusIcon,
                contentDescription = null,
                tint = accentColor,
                modifier = Modifier.size(14.dp),
            )
            Spacer(modifier = Modifier.width(PaceSpacing.Xxs))
            Text(
                text = turn.text,
                style = PaceTypography.monoSmall,
                color = textColor,
                modifier = Modifier.weight(1f),
            )
        }
    }
}

private fun hasFollowingConversationalTurn(
    turns: List<ConversationTurn>,
    currentIndex: Int,
): Boolean {
    for (i in (currentIndex + 1) until turns.size) {
        if (turns[i].role == TurnRole.USER || turns[i].role == TurnRole.ASSISTANT) {
            return true
        }
    }
    return false
}

private fun resolveAuthorHandle(
    turn: ConversationTurn,
    activeModelSlug: String,
): String {
    val raw = turn.authorHandle.trim()
    if (raw.isNotEmpty()) {
        val normalized = if (raw.startsWith("@")) raw else "@$raw"
        return if (normalized.equals("@you", ignoreCase = true)) "@voice" else normalized
    }
    return when (turn.role) {
        TurnRole.USER -> "@voice"
        TurnRole.ASSISTANT -> "@${activeModelSlug.trim().ifEmpty { "pace" }}"
        TurnRole.STATUS -> "@pace"
    }
}

/**
 * Formats a compact relative age string (`now`, `12s`, `3m`, `2h`, `4d`) for thread headers.
 */
fun formatRelativeAge(nowMs: Long, timestampMs: Long): String {
    if (timestampMs <= 0L) return "now"
    val elapsedSeconds = ((nowMs - timestampMs) / 1000L).coerceAtLeast(0L)
    return when {
        elapsedSeconds < 5L -> "now"
        elapsedSeconds < 60L -> "${elapsedSeconds}s"
        elapsedSeconds < 3600L -> "${elapsedSeconds / 60L}m"
        elapsedSeconds < 86_400L -> "${elapsedSeconds / 3600L}h"
        else -> "${elapsedSeconds / 86_400L}d"
    }
}
