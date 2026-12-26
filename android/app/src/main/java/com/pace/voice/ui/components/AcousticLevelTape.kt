package com.pace.voice.ui.components

import androidx.compose.animation.core.Animatable
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.remember
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.PathEffect
import androidx.compose.ui.graphics.StrokeCap
import androidx.compose.ui.layout.Layout
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import com.pace.voice.data.AcousticTapeState
import com.pace.voice.ui.theme.LocalReducedMotion
import com.pace.voice.ui.theme.PaceColors
import com.pace.voice.ui.theme.PaceMotion
import com.pace.voice.ui.theme.PaceRadius
import com.pace.voice.ui.theme.PaceSpacing
import com.pace.voice.ui.theme.PaceTypography
import kotlin.math.roundToInt

private const val BAR_COUNT = AcousticTapeState.DEFAULT_SAMPLE_COUNT
private const val IDLE_AMBIENT_DB = -56f
private val TICK_MARKS_DB = floatArrayOf(0f, -24f, -48f)

/**
 * Rolling 44-bar acoustic dB level tape with split-color gate threshold metering.
 *
 * Bars below [AcousticTapeState.gateDb] render in [PaceColors.BarAmbient]; bars crossing
 * the gate split into an ambient floor segment below the gate and a speech peak segment
 * in [PaceColors.Accent] above it.
 */
@Composable
fun AcousticLevelTape(
    tape: AcousticTapeState,
    denoiserLabel: String,
    rttMs: Int?,
    active: Boolean,
    modifier: Modifier = Modifier,
) {
    val reducedMotion = LocalReducedMotion.current
    val containerShape = RoundedCornerShape(PaceRadius.Card)
    val gateDash = remember { PathEffect.dashPathEffect(floatArrayOf(6f, 6f), 0f) }

    val targetSamples = remember(tape.samplesDb, active) {
        normalizeSamples(tape.samplesDb, active)
    }

    val startSamples = remember {
        FloatArray(BAR_COUNT) { idx -> targetSamples[idx] }
    }
    val endSamples = remember {
        FloatArray(BAR_COUNT) { idx -> targetSamples[idx] }
    }
    val animProgress = remember { Animatable(1f) }

    LaunchedEffect(targetSamples, reducedMotion) {
        if (reducedMotion) {
            for (i in 0 until BAR_COUNT) {
                val next = targetSamples[i]
                startSamples[i] = next
                endSamples[i] = next
            }
            animProgress.snapTo(1f)
            return@LaunchedEffect
        }
        val currentProgress = animProgress.value
        var changed = false
        for (i in 0 until BAR_COUNT) {
            val current = startSamples[i] + (endSamples[i] - startSamples[i]) * currentProgress
            startSamples[i] = current
            val next = targetSamples[i]
            if (current != next) {
                changed = true
            }
            endSamples[i] = next
        }
        if (!changed) {
            animProgress.snapTo(1f)
        } else {
            animProgress.snapTo(0f)
            animProgress.animateTo(
                targetValue = 1f,
                animationSpec = PaceMotion.spec(PaceMotion.MeterMs, reducedMotion = false),
            )
        }
    }

    val rttLabel = rttMs?.let { "$it ms RTT" } ?: "— RTT"
    val metadataLeft = "$denoiserLabel · $rttLabel"
    val gateLabel = "${tape.gateDb.roundToInt()} dB"
    val accessibilitySummary = if (active) {
        "Acoustic meter active at ${tape.currentDb.roundToInt()} dB, gate $gateLabel, $metadataLeft"
    } else {
        "Acoustic meter idle, gate $gateLabel, $metadataLeft"
    }

    Column(
        modifier = modifier
            .fillMaxWidth()
            .semantics(mergeDescendants = true) {
                contentDescription = accessibilitySummary
            },
    ) {
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .clip(containerShape)
                .background(PaceColors.Deep)
                .border(1.dp, PaceColors.Hairline, containerShape)
                .padding(PaceSpacing.Sm)
                .height(88.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            DecibelAxisLabels(
                modifier = Modifier
                    .widthIn(min = 28.dp)
                    .fillMaxHeight(),
            )

            Spacer(modifier = Modifier.width(PaceSpacing.Xs))

            Canvas(
                modifier = Modifier
                    .weight(1f)
                    .fillMaxHeight(),
            ) {
                val minDb = AcousticTapeState.MIN_DB
                val maxDb = AcousticTapeState.MAX_DB
                val spanDb = (maxDb - minDb).coerceAtLeast(1f)
                val verticalPad = 2.dp.toPx()
                val plotHeight = (size.height - verticalPad * 2f).coerceAtLeast(1f)
                val bottomY = verticalPad + plotHeight

                fun dbToY(db: Float): Float {
                    val normalized = ((db.coerceIn(minDb, maxDb) - minDb) / spanDb)
                    return verticalPad + plotHeight * (1f - normalized)
                }

                val gateY = dbToY(tape.gateDb)

                // Dashed horizontal speech gate threshold line.
                drawLine(
                    color = PaceColors.HairlineStrong,
                    start = Offset(0f, gateY),
                    end = Offset(size.width, gateY),
                    strokeWidth = 1.dp.toPx(),
                    pathEffect = gateDash,
                )

                val slotWidth = size.width / BAR_COUNT.toFloat()
                val barWidth = (slotWidth * 0.48f).coerceIn(2.dp.toPx(), 3.dp.toPx())
                val minVisibleBarY = (bottomY - barWidth * 0.6f).coerceAtLeast(verticalPad)
                val progress = if (reducedMotion) 1f else animProgress.value

                for (i in 0 until BAR_COUNT) {
                    val sampleDb = if (reducedMotion) {
                        targetSamples[i]
                    } else {
                        startSamples[i] + (endSamples[i] - startSamples[i]) * progress
                    }
                    val x = slotWidth * (i + 0.5f)
                    val topY = dbToY(sampleDb).coerceAtMost(minVisibleBarY)

                    if (!active || sampleDb <= tape.gateDb) {
                        drawLine(
                            color = PaceColors.BarAmbient,
                            start = Offset(x, bottomY),
                            end = Offset(x, topY),
                            strokeWidth = barWidth,
                            cap = StrokeCap.Round,
                        )
                    } else {
                        // Ambient floor up to the gate threshold.
                        drawLine(
                            color = PaceColors.BarAmbient,
                            start = Offset(x, bottomY),
                            end = Offset(x, gateY),
                            strokeWidth = barWidth,
                            cap = StrokeCap.Round,
                        )
                        // Speech peak above the gate threshold in single accent orange.
                        drawLine(
                            color = PaceColors.Accent,
                            start = Offset(x, gateY),
                            end = Offset(x, topY),
                            strokeWidth = barWidth,
                            cap = StrokeCap.Round,
                        )
                    }
                }
            }
        }

        Row(
            modifier = Modifier
                .fillMaxWidth()
                .padding(top = PaceSpacing.Xs),
            horizontalArrangement = Arrangement.SpaceBetween,
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Text(
                text = metadataLeft,
                style = PaceTypography.monoSmall,
                color = PaceColors.InkMuted,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
                modifier = Modifier.weight(1f, fill = false),
            )
            Spacer(modifier = Modifier.width(PaceSpacing.Xs))
            Text(
                text = gateLabel,
                style = PaceTypography.monoSmall,
                color = PaceColors.InkMuted,
                maxLines = 1,
            )
        }
    }
}

@Composable
private fun DecibelAxisLabels(modifier: Modifier = Modifier) {
    Layout(
        modifier = modifier,
        content = {
            TICK_MARKS_DB.forEach { db ->
                Text(
                    text = db.roundToInt().toString(),
                    style = PaceTypography.monoSmall,
                    color = PaceColors.InkMuted,
                    maxLines = 1,
                )
            }
        },
    ) { measurables, constraints ->
        val childConstraints = constraints.copy(minWidth = 0, minHeight = 0)
        val placeables = measurables.map { it.measure(childConstraints) }
        val maxPlaceableWidth = placeables.maxOfOrNull { it.width } ?: 0
        val width = maxOf(constraints.minWidth, maxPlaceableWidth).coerceAtMost(constraints.maxWidth)
        val height = constraints.maxHeight
        val minDb = AcousticTapeState.MIN_DB
        val maxDb = AcousticTapeState.MAX_DB
        val spanDb = (maxDb - minDb).coerceAtLeast(1f)
        val verticalPad = 2.dp.roundToPx()
        val plotHeight = (height - verticalPad * 2).coerceAtLeast(1)

        layout(width, height) {
            placeables.forEachIndexed { index, placeable ->
                val db = TICK_MARKS_DB[index]
                val fractionFromTop = 1f - ((db - minDb) / spanDb).coerceIn(0f, 1f)
                val targetCenterY = verticalPad + (plotHeight * fractionFromTop).roundToInt()
                val y = (targetCenterY - placeable.height / 2)
                    .coerceIn(0, (height - placeable.height).coerceAtLeast(0))
                val x = (width - placeable.width).coerceAtLeast(0)
                placeable.placeRelative(x = x, y = y)
            }
        }
    }
}

private fun normalizeSamples(samplesDb: List<Float>, active: Boolean): List<Float> {
    if (!active) {
        return List(BAR_COUNT) { IDLE_AMBIENT_DB }
    }
    if (samplesDb.size == BAR_COUNT) {
        return samplesDb.map { it.coerceIn(AcousticTapeState.MIN_DB, AcousticTapeState.MAX_DB) }
    }
    val out = ArrayList<Float>(BAR_COUNT)
    if (samplesDb.size < BAR_COUNT) {
        repeat(BAR_COUNT - samplesDb.size) {
            out.add(AcousticTapeState.MIN_DB)
        }
        samplesDb.forEach { out.add(it.coerceIn(AcousticTapeState.MIN_DB, AcousticTapeState.MAX_DB)) }
    } else {
        val start = samplesDb.size - BAR_COUNT
        for (i in start until samplesDb.size) {
            out.add(samplesDb[i].coerceIn(AcousticTapeState.MIN_DB, AcousticTapeState.MAX_DB))
        }
    }
    return out
}
