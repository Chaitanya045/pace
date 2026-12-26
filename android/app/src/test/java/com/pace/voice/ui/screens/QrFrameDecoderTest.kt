package com.pace.voice.ui.screens

import com.google.zxing.BarcodeFormat
import com.google.zxing.EncodeHintType
import com.google.zxing.common.BitMatrix
import com.google.zxing.qrcode.QRCodeWriter
import com.google.zxing.qrcode.decoder.ErrorCorrectionLevel
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test
import java.util.Random

class QrFrameDecoderTest {

    private companion object {
        const val TEST_URI =
            "pace://p1?e=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef" +
                "&t=PAIRTOKEN99&r=https%3A%2F%2Frelay.example.com%2F&a=192.168.1.42%3A41000"
    }

    private fun encodeTestQr(sizePx: Int = 440): BitMatrix {
        val hints = mapOf(
            EncodeHintType.MARGIN to 4,
            EncodeHintType.ERROR_CORRECTION to ErrorCorrectionLevel.M,
        )
        return QRCodeWriter().encode(TEST_URI, BarcodeFormat.QR_CODE, sizePx, sizePx, hints)
    }

    private fun renderCenteredQr(
        matrix: BitMatrix,
        frameWidth: Int,
        frameHeight: Int,
        darkLuma: Int,
        lightLuma: Int,
        background: (x: Int, y: Int) -> Int = { _, _ -> lightLuma },
    ): ByteArray {
        val bytes = ByteArray(frameWidth * frameHeight)
        val offsetX = (frameWidth - matrix.width) / 2
        val offsetY = (frameHeight - matrix.height) / 2
        for (y in 0 until frameHeight) {
            val rowOffset = y * frameWidth
            val my = y - offsetY
            for (x in 0 until frameWidth) {
                val mx = x - offsetX
                val luma = if (mx in 0 until matrix.width && my in 0 until matrix.height) {
                    if (matrix[mx, my]) darkLuma else lightLuma
                } else {
                    background(x, y)
                }
                bytes[rowOffset + x] = luma.coerceIn(0, 255).toByte()
            }
        }
        return bytes
    }

    private fun rotate90Clockwise(src: ByteArray, width: Int, height: Int): Triple<ByteArray, Int, Int> {
        val dstWidth = height
        val dstHeight = width
        val dst = ByteArray(dstWidth * dstHeight)
        for (y in 0 until height) {
            val srcRow = y * width
            for (x in 0 until width) {
                val dstX = height - 1 - y
                val dstY = x
                dst[dstY * dstWidth + dstX] = src[srcRow + x]
            }
        }
        return Triple(dst, dstWidth, dstHeight)
    }

    @Test
    fun decodesStandardDarkOnLightQr() {
        val matrix = encodeTestQr(sizePx = 440)
        val frame = renderCenteredQr(
            matrix = matrix,
            frameWidth = 640,
            frameHeight = 640,
            darkLuma = 18,
            lightLuma = 240,
        )

        val decoded = QrFrameDecoder.decode(frame, 640, 640)
        assertEquals(TEST_URI, decoded)
    }

    @Test
    fun decodesInvertedLightOnDarkTerminalQr() {
        val matrix = encodeTestQr(sizePx = 440)
        val frame = renderCenteredQr(
            matrix = matrix,
            frameWidth = 640,
            frameHeight = 640,
            darkLuma = 236,
            lightLuma = 20,
        )

        val decoded = QrFrameDecoder.decode(frame, 640, 640)
        assertEquals(TEST_URI, decoded)
    }

    @Test
    fun decodesUnderStrongDiagonalGlareWashout() {
        val width = 640
        val height = 640
        val matrix = encodeTestQr(sizePx = 440)
        val frame = renderCenteredQr(
            matrix = matrix,
            frameWidth = width,
            frameHeight = height,
            darkLuma = 25,
            lightLuma = 220,
        )

        // Apply a strong additive diagonal glare gradient that lifts dark modules
        // and saturates bright modules near 250.
        for (y in 0 until height) {
            val rowOffset = y * width
            for (x in 0 until width) {
                val base = frame[rowOffset + x].toInt() and 0xFF
                val diagonalRatio = (x + y).toFloat() / (width + height).toFloat()
                val glareBoost = (diagonalRatio * 155f).toInt()
                frame[rowOffset + x] = (base + glareBoost).coerceAtMost(250).toByte()
            }
        }

        val decoded = QrFrameDecoder.decode(frame, width, height)
        assertEquals(TEST_URI, decoded)
    }

    @Test
    fun decodesSevereLowContrastWashedOutMonitor() {
        val matrix = encodeTestQr(sizePx = 440)
        val frame = renderCenteredQr(
            matrix = matrix,
            frameWidth = 640,
            frameHeight = 640,
            darkLuma = 170,
            lightLuma = 208,
        )

        val decoded = QrFrameDecoder.decode(frame, 640, 640)
        assertEquals(TEST_URI, decoded)
    }

    @Test
    fun decodesWidescreen1280x720FrameWithCheckerboardClutter() {
        val width = 1280
        val height = 720
        val matrix = encodeTestQr(sizePx = 500)
        val frame = renderCenteredQr(
            matrix = matrix,
            frameWidth = width,
            frameHeight = height,
            darkLuma = 20,
            lightLuma = 238,
            background = { x, y ->
                if (((x / 10) + (y / 10)) % 2 == 0) 255 else 0
            },
        )

        val decoded = QrFrameDecoder.decode(frame, width, height)
        assertEquals(TEST_URI, decoded)
    }

    @Test
    fun decodesRotated90_180_And270DegreeFrames() {
        val matrix = encodeTestQr(sizePx = 440)
        val frame0 = renderCenteredQr(
            matrix = matrix,
            frameWidth = 720,
            frameHeight = 600,
            darkLuma = 20,
            lightLuma = 240,
        )

        val (frame90, w90, h90) = rotate90Clockwise(frame0, 720, 600)
        val (frame180, w180, h180) = rotate90Clockwise(frame90, w90, h90)
        val (frame270, w270, h270) = rotate90Clockwise(frame180, w180, h180)

        val reader = QrFrameDecoder.createReader()
        assertEquals(TEST_URI, QrFrameDecoder.decode(frame90, w90, h90, reader))
        assertEquals(TEST_URI, QrFrameDecoder.decode(frame180, w180, h180, reader))
        assertEquals(TEST_URI, QrFrameDecoder.decode(frame270, w270, h270, reader))
    }

    @Test
    fun returnsNullWithoutThrowingForNoiseBlankAndInvalidFrames() {
        val width = 320
        val height = 240
        val rng = Random(42L)
        val noise = ByteArray(width * height)
        rng.nextBytes(noise)

        val blankBlack = ByteArray(width * height) { 0 }
        val blankWhite = ByteArray(width * height) { 0xFF.toByte() }

        assertNull(QrFrameDecoder.decode(noise, width, height))
        assertNull(QrFrameDecoder.decode(blankBlack, width, height))
        assertNull(QrFrameDecoder.decode(blankWhite, width, height))
        assertNull(QrFrameDecoder.decode(ByteArray(0), 0, 0))
        assertNull(QrFrameDecoder.decode(ByteArray(10), width, height))
    }
}
