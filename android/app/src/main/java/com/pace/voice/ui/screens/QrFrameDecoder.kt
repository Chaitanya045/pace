package com.pace.voice.ui.screens

import com.google.zxing.BarcodeFormat
import com.google.zxing.BinaryBitmap
import com.google.zxing.DecodeHintType
import com.google.zxing.LuminanceSource
import com.google.zxing.MultiFormatReader
import com.google.zxing.PlanarYUVLuminanceSource
import com.google.zxing.ReaderException
import com.google.zxing.common.GlobalHistogramBinarizer
import com.google.zxing.common.HybridBinarizer
import java.util.EnumMap

/**
 * Pure Kotlin + ZXing QR decoder for camera Y-plane luminance frames.
 *
 * Uses a multi-pass strategy tuned for real-world terminal and monitor glare:
 * 1. Centered 88% square ROI (raw luminance) across Hybrid/Global binarizers and normal/inverted polarities.
 * 2. Percentile contrast-normalized centered ROI (5th..95th percentile linear stretch) for bright glare
 *    washout and dim low-contrast screens.
 * 3. Full-frame fallback when the frame is non-square or ROI differs from frame bounds.
 */
object QrFrameDecoder {
    private const val CENTER_ROI_FRACTION = 0.88f
    private const val HISTOGRAM_STRIDE = 2
    private const val MIN_STRETCH_SPAN = 4
    private const val MAX_STRETCH_SPAN = 210

    fun createReader(): MultiFormatReader = MultiFormatReader().apply {
        val hints = EnumMap<DecodeHintType, Any>(DecodeHintType::class.java).apply {
            put(DecodeHintType.POSSIBLE_FORMATS, listOf(BarcodeFormat.QR_CODE))
            put(DecodeHintType.TRY_HARDER, true)
        }
        setHints(hints)
    }

    fun decode(
        yBytes: ByteArray,
        width: Int,
        height: Int,
        reader: MultiFormatReader = createReader(),
    ): String? {
        if (width <= 0 || height <= 0 || yBytes.size.toLong() < width.toLong() * height.toLong()) {
            return null
        }

        val side = (minOf(width, height) * CENTER_ROI_FRACTION).toInt().coerceAtLeast(1)
        val left = (width - side) / 2
        val top = (height - side) / 2

        // Pass 1: Center ROI raw luminance.
        val centerSource = PlanarYUVLuminanceSource(
            yBytes,
            width,
            height,
            left,
            top,
            side,
            side,
            false,
        )
        tryDecodeSource(reader, centerSource)?.let { return it }

        // Pass 2: Contrast-normalized center ROI for glare washout and low-contrast screens.
        val normalizedRoi = normalizeRoiContrast(
            yBytes = yBytes,
            width = width,
            left = left,
            top = top,
            side = side,
        )
        if (normalizedRoi != null) {
            val normalizedSource = PlanarYUVLuminanceSource(
                normalizedRoi,
                side,
                side,
                0,
                0,
                side,
                side,
                false,
            )
            tryDecodeSource(reader, normalizedSource)?.let { return it }
        }

        // Pass 3: Full-frame fallback when the ROI does not already cover the whole frame.
        if (side != width || side != height) {
            val fullSource = PlanarYUVLuminanceSource(
                yBytes,
                width,
                height,
                0,
                0,
                width,
                height,
                false,
            )
            tryDecodeSource(reader, fullSource)?.let { return it }
        }

        return null
    }

    private fun tryDecodeSource(
        reader: MultiFormatReader,
        source: LuminanceSource,
    ): String? {
        val invertedSource by lazy { source.invert() }
        val attempts: Array<() -> BinaryBitmap> = arrayOf(
            { BinaryBitmap(HybridBinarizer(source)) },
            { BinaryBitmap(HybridBinarizer(invertedSource)) },
            { BinaryBitmap(GlobalHistogramBinarizer(source)) },
            { BinaryBitmap(GlobalHistogramBinarizer(invertedSource)) },
        )
        for (bitmapFactory in attempts) {
            try {
                val text = reader.decodeWithState(bitmapFactory()).text
                if (!text.isNullOrEmpty()) {
                    return text
                }
            } catch (_: ReaderException) {
                // Continue to next binarizer or polarity.
            } finally {
                reader.reset()
            }
        }
        return null
    }

    private fun normalizeRoiContrast(
        yBytes: ByteArray,
        width: Int,
        left: Int,
        top: Int,
        side: Int,
    ): ByteArray? {
        val histogram = IntArray(256)
        val bottom = top + side
        val right = left + side
        var samples = 0

        var row = top
        while (row < bottom) {
            val rowOffset = row * width
            var col = left
            while (col < right) {
                histogram[yBytes[rowOffset + col].toInt() and 0xFF]++
                samples++
                col += HISTOGRAM_STRIDE
            }
            row += HISTOGRAM_STRIDE
        }

        if (samples == 0) return null

        val p5Target = (samples * 5) / 100
        val p95Target = (samples * 95) / 100
        var cumulative = 0
        var p5 = 0
        var p95 = 255
        var foundP5 = false

        for (value in 0 until 256) {
            cumulative += histogram[value]
            if (!foundP5 && cumulative > p5Target) {
                p5 = value
                foundP5 = true
            }
            if (cumulative > p95Target) {
                p95 = value
                break
            }
        }

        val span = p95 - p5
        if (span !in MIN_STRETCH_SPAN..MAX_STRETCH_SPAN) {
            return null
        }

        val stretched = ByteArray(side * side)
        var dstIndex = 0
        for (y in top until bottom) {
            val rowOffset = y * width
            for (x in left until right) {
                val raw = yBytes[rowOffset + x].toInt() and 0xFF
                val scaled = (((raw - p5) * 255) / span).coerceIn(0, 255)
                stretched[dstIndex++] = scaled.toByte()
            }
        }
        return stretched
    }
}
