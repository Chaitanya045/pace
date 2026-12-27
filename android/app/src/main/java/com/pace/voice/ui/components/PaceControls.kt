package com.pace.voice.ui.components

import androidx.activity.compose.BackHandler
import androidx.compose.animation.animateColorAsState
import androidx.compose.animation.core.Animatable
import androidx.compose.animation.core.animateDpAsState
import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.gestures.detectTapGestures
import androidx.compose.foundation.gestures.detectVerticalDragGestures
import androidx.compose.foundation.interaction.MutableInteractionSource
import androidx.compose.foundation.interaction.collectIsPressedAsState
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.RowScope
import androidx.compose.foundation.layout.defaultMinSize
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.LocalContentColor
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.draw.drawWithContent
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.Shape
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.input.pointer.util.VelocityTracker
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.selected
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.IntOffset
import androidx.compose.ui.unit.dp
import com.pace.voice.ui.theme.LocalReducedMotion
import com.pace.voice.ui.theme.PaceColors
import com.pace.voice.ui.theme.PaceMotion
import com.pace.voice.ui.theme.PaceRadius
import com.pace.voice.ui.theme.PaceSpacing
import com.pace.voice.ui.theme.PaceTypography
import com.pace.voice.ui.theme.rememberPaceHaptics
import kotlinx.coroutines.launch

private const val SHEET_SCRIM_MAX_ALPHA = 0.56f
private const val SHEET_DISMISS_FRACTION = 0.22f
private const val SHEET_DISMISS_VELOCITY_PX_PER_SEC = 1200f

/**
 * 1dp horizontal hairline divider defaulting to 8% `#EDEDED` ([PaceColors.Hairline]).
 */
@Composable
fun HairlineDivider(
    modifier: Modifier = Modifier,
    color: Color = PaceColors.Hairline,
) {
    Box(
        modifier = modifier
            .fillMaxWidth()
            .height(1.dp)
            .background(color),
    )
}

/**
 * Tactile matte button that compresses to [PaceMotion.PressScale] (`0.975f`) in
 * [PaceMotion.PressMs] (`140ms`) with [PaceMotion.Easing], enforcing >= 48dp touch height.
 */
@Composable
fun PressScaleButton(
    onClick: () -> Unit,
    modifier: Modifier = Modifier,
    enabled: Boolean = true,
    containerColor: Color = PaceColors.Raised,
    contentColor: Color = PaceColors.Ink,
    borderColor: Color? = PaceColors.Hairline,
    shape: Shape = RoundedCornerShape(PaceRadius.Control),
    minHeight: Dp = 48.dp,
    contentPadding: PaddingValues = PaddingValues(horizontal = PaceSpacing.Sm),
    content: @Composable RowScope.() -> Unit,
) {
    val reducedMotion = LocalReducedMotion.current
    val interactionSource = remember { MutableInteractionSource() }
    val isPressed by interactionSource.collectIsPressedAsState()

    val targetScale = if (enabled && isPressed && !reducedMotion) PaceMotion.PressScale else 1f
    val scale by animateFloatAsState(
        targetValue = targetScale,
        animationSpec = PaceMotion.spec(PaceMotion.PressMs, reducedMotion),
        label = "pressScale",
    )

    val effectiveMinHeight = minHeight.coerceAtLeast(48.dp)

    Box(
        modifier = modifier
            .graphicsLayer {
                scaleX = scale
                scaleY = scale
                alpha = if (enabled) 1f else 0.45f
            }
            .defaultMinSize(minHeight = effectiveMinHeight)
            .clip(shape)
            .background(containerColor, shape)
            .then(
                if (borderColor != null) {
                    Modifier.border(1.dp, borderColor, shape)
                } else {
                    Modifier
                },
            )
            .drawWithContent {
                drawContent()
                if (enabled && isPressed) {
                    drawRect(Color.White.copy(alpha = 0.04f))
                }
            }
            .clickable(
                interactionSource = interactionSource,
                indication = null,
                enabled = enabled,
                role = Role.Button,
                onClick = onClick,
            ),
        contentAlignment = Alignment.Center,
    ) {
        CompositionLocalProvider(LocalContentColor provides contentColor) {
            Row(
                modifier = Modifier.padding(contentPadding),
                horizontalArrangement = Arrangement.Center,
                verticalAlignment = Alignment.CenterVertically,
                content = content,
            )
        }
    }
}

/**
 * Recessed matte segmented control obeying nested radius math (`8dp - 4dp = 4dp`).
 * Slides an elevated [PaceColors.Raised] indicator pill with a subtle top bezel highlight
 * and triggers [com.pace.voice.ui.theme.PaceHaptics.segmentTick] on selection change.
 */
@Composable
fun <T> SegmentedControl(
    options: List<T>,
    selected: T,
    label: (T) -> String,
    onSelect: (T) -> Unit,
    modifier: Modifier = Modifier,
) {
    val reducedMotion = LocalReducedMotion.current
    val haptics = rememberPaceHaptics()
    val outerShape = RoundedCornerShape(PaceRadius.Control)
    val innerShape = RoundedCornerShape(PaceRadius.Inner)

    Box(
        modifier = modifier
            .fillMaxWidth()
            .height(48.dp)
            .clip(outerShape)
            .background(PaceColors.Deep)
            .border(1.dp, PaceColors.Hairline, outerShape),
    ) {
        if (options.isEmpty()) return@Box

        BoxWithConstraints(
            modifier = Modifier
                .fillMaxSize()
                .padding(PaceSpacing.Xxs),
        ) {
            val count = options.size
            val selectedIndex = options.indexOf(selected).coerceAtLeast(0)
            val segmentWidth = maxWidth / count
            val indicatorOffset by animateDpAsState(
                targetValue = segmentWidth * selectedIndex,
                animationSpec = PaceMotion.spec(PaceMotion.ToggleMs, reducedMotion),
                label = "segmentIndicatorOffset",
            )

            Box(
                modifier = Modifier
                    .offset { IntOffset(indicatorOffset.roundToPx(), 0) }
                    .width(segmentWidth)
                    .fillMaxHeight()
                    .clip(innerShape)
                    .background(PaceColors.Raised)
                    .drawWithContent {
                        drawContent()
                        val strokePx = 1.dp.toPx()
                        drawLine(
                            color = PaceColors.EdgeHighlight,
                            start = Offset(0f, strokePx * 0.5f),
                            end = Offset(size.width, strokePx * 0.5f),
                            strokeWidth = strokePx,
                        )
                    },
            )
        }

        Row(modifier = Modifier.fillMaxSize()) {
            options.forEach { option ->
                val isSelected = option == selected
                val textColor by animateColorAsState(
                    targetValue = if (isSelected) PaceColors.Ink else PaceColors.InkSecondary,
                    animationSpec = PaceMotion.spec(PaceMotion.ToggleMs, reducedMotion),
                    label = "segmentTextColor",
                )

                Box(
                    modifier = Modifier
                        .weight(1f)
                        .fillMaxHeight()
                        .semantics { this.selected = isSelected }
                        .clickable(
                            interactionSource = remember { MutableInteractionSource() },
                            indication = null,
                            role = Role.Tab,
                        ) {
                            if (!isSelected) {
                                haptics.segmentTick()
                                onSelect(option)
                            }
                        },
                    contentAlignment = Alignment.Center,
                ) {
                    Text(
                        text = label(option),
                        style = if (isSelected) PaceTypography.label else PaceTypography.bodySmall,
                        color = textColor,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                        modifier = Modifier.padding(horizontal = PaceSpacing.Xs),
                    )
                }
            }
        }
    }
}

/**
 * Companion backdrop container for [VaulBottomSheet].
 *
 * Smoothly recesses the underlying screen to `scale(0.94f)`, `translationY(12.dp)`, and
 * `16.dp` rounded corners over [PaceColors.Deep] as [sheetProgress] transitions from `0f` to `1f`.
 */
@Composable
fun VaulBackdropContainer(
    sheetProgress: Float,
    modifier: Modifier = Modifier,
    content: @Composable () -> Unit,
) {
    val reducedMotion = LocalReducedMotion.current
    val clamped = sheetProgress.coerceIn(0f, 1f)
    val shouldRecess = !reducedMotion && clamped > 0.001f

    val scale = if (shouldRecess) {
        1f - (1f - PaceMotion.SheetBackdropScale) * clamped
    } else {
        1f
    }
    val offsetY = if (shouldRecess) {
        PaceMotion.SheetBackdropOffsetY * clamped
    } else {
        0.dp
    }
    val cornerRadius = if (shouldRecess) {
        PaceRadius.Dock * clamped
    } else {
        0.dp
    }

    Box(
        modifier = modifier
            .fillMaxSize()
            .background(PaceColors.Deep),
    ) {
        Box(
            modifier = Modifier
                .fillMaxSize()
                .graphicsLayer {
                    scaleX = scale
                    scaleY = scale
                    translationY = offsetY.toPx()
                    clip = shouldRecess
                    if (shouldRecess) {
                        shape = RoundedCornerShape(cornerRadius)
                    }
                },
        ) {
            content()
        }
    }
}

/**
 * Vaul-style modal bottom sheet with dimmed scrim, 360ms [PaceMotion.Easing] slide choreography,
 * vertical swipe-to-dismiss with detent haptic feedback, and Android navigation/IME inset handling.
 */
@Composable
fun VaulBottomSheet(
    visible: Boolean,
    onDismiss: () -> Unit,
    modifier: Modifier = Modifier,
    onProgressChange: ((Float) -> Unit)? = null,
    content: @Composable ColumnScope.() -> Unit,
) {
    val reducedMotion = LocalReducedMotion.current
    val haptics = rememberPaceHaptics()
    val coroutineScope = rememberCoroutineScope()

    val openProgress by animateFloatAsState(
        targetValue = if (visible) 1f else 0f,
        animationSpec = PaceMotion.spec(PaceMotion.SheetMs, reducedMotion),
        label = "vaulSheetOpenProgress",
    )

    val dragOffsetPx = remember { Animatable(0f) }
    var sheetHeightPx by remember { mutableFloatStateOf(0f) }
    var crossedDetent by remember { mutableStateOf(false) }

    LaunchedEffect(visible) {
        if (visible) {
            crossedDetent = false
            dragOffsetPx.snapTo(0f)
        }
    }

    val dragFraction = if (sheetHeightPx > 1f) {
        (dragOffsetPx.value / sheetHeightPx).coerceIn(0f, 1f)
    } else {
        0f
    }
    val effectiveProgress = (openProgress * (1f - dragFraction)).coerceIn(0f, 1f)

    LaunchedEffect(effectiveProgress) {
        onProgressChange?.invoke(effectiveProgress)
    }

    if (!visible && openProgress <= 0.001f) {
        return
    }

    BackHandler(enabled = visible) {
        onDismiss()
    }

    val sheetShape = RoundedCornerShape(
        topStart = PaceRadius.Sheet,
        topEnd = PaceRadius.Sheet,
    )

    Box(modifier = Modifier.fillMaxSize()) {
        // Dimmed backdrop scrim; clicking outside dismisses the sheet.
        Box(
            modifier = Modifier
                .fillMaxSize()
                .background(Color.Black.copy(alpha = SHEET_SCRIM_MAX_ALPHA * effectiveProgress))
                .clickable(
                    interactionSource = remember { MutableInteractionSource() },
                    indication = null,
                    enabled = visible,
                    onClick = onDismiss,
                ),
        )

        Column(
            modifier = modifier
                .align(Alignment.BottomCenter)
                .fillMaxWidth()
                .onSizeChanged { size ->
                    if (size.height > 0) {
                        sheetHeightPx = size.height.toFloat()
                    }
                }
                .graphicsLayer {
                    val measuredHeight = if (sheetHeightPx > 0f) sheetHeightPx else size.height
                    translationY = (1f - openProgress) * measuredHeight +
                        dragOffsetPx.value * openProgress
                }
                .clip(sheetShape)
                .background(PaceColors.Card)
                .border(1.dp, PaceColors.Hairline, sheetShape)
                .pointerInput(Unit) {
                    detectTapGestures { }
                }
                .pointerInput(visible, reducedMotion) {
                    if (!visible) return@pointerInput
                    val velocityTracker = VelocityTracker()
                    var cumulativeDragY = 0f

                    detectVerticalDragGestures(
                        onDragStart = {
                            velocityTracker.resetTracking()
                            cumulativeDragY = dragOffsetPx.value
                            crossedDetent = false
                        },
                        onVerticalDrag = { change, dragAmount ->
                            change.consume()
                            cumulativeDragY = (cumulativeDragY + dragAmount).coerceAtLeast(0f)
                            velocityTracker.addPosition(
                                change.uptimeMillis,
                                Offset(0f, cumulativeDragY),
                            )
                            coroutineScope.launch {
                                dragOffsetPx.snapTo(cumulativeDragY)
                            }
                            val threshold = (sheetHeightPx * SHEET_DISMISS_FRACTION)
                                .coerceAtLeast(48.dp.toPx())
                            val nowCrossed = cumulativeDragY > threshold
                            if (nowCrossed != crossedDetent) {
                                crossedDetent = nowCrossed
                                haptics.sheetDetent()
                            }
                        },
                        onDragEnd = {
                            val velocityY = velocityTracker.calculateVelocity().y
                            val threshold = (sheetHeightPx * SHEET_DISMISS_FRACTION)
                                .coerceAtLeast(48.dp.toPx())
                            val shouldDismiss = dragOffsetPx.value > threshold ||
                                velocityY > SHEET_DISMISS_VELOCITY_PX_PER_SEC
                            if (shouldDismiss) {
                                if (!crossedDetent) {
                                    haptics.sheetDetent()
                                }
                                onDismiss()
                            } else {
                                coroutineScope.launch {
                                    dragOffsetPx.animateTo(
                                        targetValue = 0f,
                                        animationSpec = PaceMotion.spec(
                                            PaceMotion.SheetMs,
                                            reducedMotion,
                                        ),
                                    )
                                }
                            }
                        },
                        onDragCancel = {
                            coroutineScope.launch {
                                dragOffsetPx.animateTo(
                                    targetValue = 0f,
                                    animationSpec = PaceMotion.spec(
                                        PaceMotion.SheetMs,
                                        reducedMotion,
                                    ),
                                )
                            }
                        },
                    )
                }
                .navigationBarsPadding()
                .imePadding(),
        ) {
            // Centered 36dp x 4dp drag handle pill.
            Box(
                modifier = Modifier
                    .fillMaxWidth()
                    .padding(top = PaceSpacing.Sm, bottom = PaceSpacing.Xs),
                contentAlignment = Alignment.Center,
            ) {
                Box(
                    modifier = Modifier
                        .width(36.dp)
                        .height(4.dp)
                        .clip(RoundedCornerShape(PaceRadius.Full))
                        .background(PaceColors.HairlineStrong),
                )
            }

            content()
        }
    }
}

/**
 * Small solid circular status indicator dot.
 */
@Composable
fun StatusDot(
    color: Color,
    modifier: Modifier = Modifier,
    size: Dp = 8.dp,
) {
    Box(
        modifier = modifier
            .size(size)
            .clip(CircleShape)
            .background(color),
    )
}

/**
 * Quiet sentence-case section label with zero uppercase transforms or expanded tracking.
 */
@Composable
fun SectionLabel(
    text: String,
    modifier: Modifier = Modifier,
) {
    Text(
        text = text,
        style = PaceTypography.bodySmall,
        color = PaceColors.InkMuted,
        modifier = modifier,
    )
}
