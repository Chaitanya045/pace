package com.pace.voice.ui.theme

import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.graphics.StrokeCap
import androidx.compose.ui.graphics.StrokeJoin
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.graphics.vector.PathBuilder
import androidx.compose.ui.graphics.vector.path
import androidx.compose.ui.unit.dp

/**
 * Single-family Lucide-style 24x24 stroke icon set for PACE.
 * Consistent 1.5dp rounded stroke geometry with zero emoji or Unicode icon glyphs.
 */
object PaceIcons {
    private val IconStroke = SolidColor(Color.White)

    val Mic: ImageVector by lazy {
        lucideIcon("Mic") {
            strokePath {
                roundRect(9f, 2f, 6f, 11f, 3f)
            }
            strokePath {
                moveTo(19f, 10f)
                verticalLineTo(12f)
                arcTo(7f, 7f, 0f, isMoreThanHalf = false, isPositiveArc = true, 5f, 12f)
                verticalLineTo(10f)
            }
            strokePath {
                moveTo(12f, 19f)
                verticalLineTo(22f)
            }
        }
    }

    val MicOff: ImageVector by lazy {
        lucideIcon("MicOff") {
            strokePath {
                moveTo(2f, 2f)
                lineTo(22f, 22f)
            }
            strokePath {
                moveTo(9f, 5f)
                arcTo(3f, 3f, 0f, isMoreThanHalf = false, isPositiveArc = true, 15f, 5f)
                verticalLineTo(9.34f)
            }
            strokePath {
                moveTo(9f, 9f)
                verticalLineTo(12f)
                arcTo(3f, 3f, 0f, isMoreThanHalf = false, isPositiveArc = false, 14.12f, 14.12f)
            }
            strokePath {
                moveTo(19f, 10f)
                verticalLineTo(12f)
                arcTo(7f, 7f, 0f, isMoreThanHalf = false, isPositiveArc = true, 18.47f, 14.66f)
            }
            strokePath {
                moveTo(16.95f, 16.95f)
                arcTo(7f, 7f, 0f, isMoreThanHalf = false, isPositiveArc = true, 5f, 12f)
                verticalLineTo(10f)
            }
            strokePath {
                moveTo(12f, 19f)
                verticalLineTo(22f)
            }
        }
    }

    val Pause: ImageVector by lazy {
        lucideIcon("Pause") {
            strokePath {
                roundRect(6f, 4f, 4f, 16f, 1f)
            }
            strokePath {
                roundRect(14f, 4f, 4f, 16f, 1f)
            }
        }
    }

    val Play: ImageVector by lazy {
        lucideIcon("Play") {
            strokePath {
                moveTo(6f, 3f)
                lineTo(20f, 12f)
                lineTo(6f, 21f)
                close()
            }
        }
    }

    val Square: ImageVector by lazy {
        lucideIcon("Square") {
            strokePath {
                roundRect(3f, 3f, 18f, 18f, 2f)
            }
        }
    }

    val Sliders: ImageVector by lazy {
        lucideIcon("Sliders") {
            strokePath {
                moveTo(21f, 4f)
                horizontalLineTo(14f)
                moveTo(10f, 4f)
                horizontalLineTo(3f)
                moveTo(14f, 2f)
                verticalLineTo(6f)
            }
            strokePath {
                moveTo(21f, 12f)
                horizontalLineTo(12f)
                moveTo(8f, 12f)
                horizontalLineTo(3f)
                moveTo(8f, 10f)
                verticalLineTo(14f)
            }
            strokePath {
                moveTo(21f, 20f)
                horizontalLineTo(16f)
                moveTo(12f, 20f)
                horizontalLineTo(3f)
                moveTo(16f, 18f)
                verticalLineTo(22f)
            }
        }
    }

    val Headphones: ImageVector by lazy {
        lucideIcon("Headphones") {
            strokePath {
                moveTo(3f, 14f)
                horizontalLineTo(6f)
                arcTo(2f, 2f, 0f, isMoreThanHalf = false, isPositiveArc = true, 8f, 16f)
                verticalLineTo(19f)
                arcTo(2f, 2f, 0f, isMoreThanHalf = false, isPositiveArc = true, 6f, 21f)
                horizontalLineTo(5f)
                arcTo(2f, 2f, 0f, isMoreThanHalf = false, isPositiveArc = true, 3f, 19f)
                verticalLineTo(12f)
                arcTo(9f, 9f, 0f, isMoreThanHalf = false, isPositiveArc = true, 21f, 12f)
                verticalLineTo(19f)
                arcTo(2f, 2f, 0f, isMoreThanHalf = false, isPositiveArc = true, 19f, 21f)
                horizontalLineTo(18f)
                arcTo(2f, 2f, 0f, isMoreThanHalf = false, isPositiveArc = true, 16f, 19f)
                verticalLineTo(16f)
                arcTo(2f, 2f, 0f, isMoreThanHalf = false, isPositiveArc = true, 18f, 14f)
                horizontalLineTo(21f)
            }
        }
    }

    val Volume2: ImageVector by lazy {
        lucideIcon("Volume2") {
            strokePath {
                moveTo(11f, 5f)
                lineTo(6f, 9f)
                horizontalLineTo(2f)
                verticalLineTo(15f)
                horizontalLineTo(6f)
                lineTo(11f, 19f)
                close()
            }
            strokePath {
                moveTo(15.54f, 8.46f)
                arcTo(5f, 5f, 0f, isMoreThanHalf = false, isPositiveArc = true, 15.54f, 15.54f)
            }
            strokePath {
                moveTo(19.07f, 4.93f)
                arcTo(10f, 10f, 0f, isMoreThanHalf = false, isPositiveArc = true, 19.07f, 19.07f)
            }
        }
    }

    val Smartphone: ImageVector by lazy {
        lucideIcon("Smartphone") {
            strokePath {
                roundRect(5f, 2f, 14f, 20f, 2f)
            }
            strokePath {
                moveTo(12f, 18f)
                horizontalLineTo(12.01f)
            }
        }
    }

    val Check: ImageVector by lazy {
        lucideIcon("Check") {
            strokePath {
                moveTo(20f, 6f)
                lineTo(9f, 17f)
                lineTo(4f, 12f)
            }
        }
    }

    val X: ImageVector by lazy {
        lucideIcon("X") {
            strokePath {
                moveTo(18f, 6f)
                lineTo(6f, 18f)
                moveTo(6f, 6f)
                lineTo(18f, 18f)
            }
        }
    }

    val QrCode: ImageVector by lazy {
        lucideIcon("QrCode") {
            strokePath {
                roundRect(3f, 3f, 5f, 5f, 1f)
            }
            strokePath {
                roundRect(16f, 3f, 5f, 5f, 1f)
            }
            strokePath {
                roundRect(3f, 16f, 5f, 5f, 1f)
            }
            strokePath {
                moveTo(21f, 16f)
                horizontalLineTo(18f)
                arcTo(2f, 2f, 0f, isMoreThanHalf = false, isPositiveArc = false, 16f, 18f)
                verticalLineTo(21f)
            }
            strokePath {
                moveTo(21f, 21f)
                verticalLineTo(21.01f)
                moveTo(12f, 7f)
                verticalLineTo(3f)
                horizontalLineTo(11f)
                moveTo(3f, 12f)
                horizontalLineTo(3.01f)
                moveTo(7f, 12f)
                horizontalLineTo(8f)
                moveTo(12f, 12f)
                horizontalLineTo(12.01f)
                moveTo(16f, 12f)
                horizontalLineTo(17f)
                moveTo(21f, 12f)
                verticalLineTo(12.01f)
                moveTo(12f, 16f)
                verticalLineTo(15f)
                moveTo(12f, 21f)
                verticalLineTo(20f)
            }
        }
    }

    val Key: ImageVector by lazy {
        lucideIcon("Key") {
            strokePath {
                circle(7.5f, 15.5f, 5.5f)
            }
            strokePath {
                moveTo(11.39f, 11.61f)
                lineTo(21f, 2f)
                moveTo(15.5f, 7.5f)
                lineTo(18.5f, 10.5f)
                moveTo(18.5f, 4.5f)
                lineTo(21f, 7f)
            }
        }
    }

    val Folder: ImageVector by lazy {
        lucideIcon("Folder") {
            strokePath {
                moveTo(4f, 20f)
                horizontalLineTo(20f)
                arcTo(2f, 2f, 0f, isMoreThanHalf = false, isPositiveArc = false, 22f, 18f)
                verticalLineTo(8f)
                arcTo(2f, 2f, 0f, isMoreThanHalf = false, isPositiveArc = false, 20f, 6f)
                horizontalLineTo(12.1f)
                arcTo(2f, 2f, 0f, isMoreThanHalf = false, isPositiveArc = true, 10.41f, 5.1f)
                lineTo(9.6f, 3.9f)
                arcTo(2f, 2f, 0f, isMoreThanHalf = false, isPositiveArc = false, 7.93f, 3f)
                horizontalLineTo(4f)
                arcTo(2f, 2f, 0f, isMoreThanHalf = false, isPositiveArc = false, 2f, 5f)
                verticalLineTo(18f)
                arcTo(2f, 2f, 0f, isMoreThanHalf = false, isPositiveArc = false, 4f, 20f)
                close()
            }
        }
    }

    val ChevronRight: ImageVector by lazy {
        lucideIcon("ChevronRight") {
            strokePath {
                moveTo(9f, 18f)
                lineTo(15f, 12f)
                lineTo(9f, 6f)
            }
        }
    }

    val ChevronLeft: ImageVector by lazy {
        lucideIcon("ChevronLeft") {
            strokePath {
                moveTo(15f, 18f)
                lineTo(9f, 12f)
                lineTo(15f, 6f)
            }
        }
    }

    val RefreshCw: ImageVector by lazy {
        lucideIcon("RefreshCw") {
            strokePath {
                moveTo(3f, 12f)
                arcTo(9f, 9f, 0f, isMoreThanHalf = false, isPositiveArc = true, 18.36f, 5.64f)
                lineTo(21f, 8f)
            }
            strokePath {
                moveTo(21f, 3f)
                verticalLineTo(8f)
                horizontalLineTo(16f)
            }
            strokePath {
                moveTo(21f, 12f)
                arcTo(9f, 9f, 0f, isMoreThanHalf = false, isPositiveArc = true, 5.64f, 18.36f)
                lineTo(3f, 16f)
            }
            strokePath {
                moveTo(3f, 21f)
                verticalLineTo(16f)
                horizontalLineTo(8f)
            }
        }
    }

    val Trash2: ImageVector by lazy {
        lucideIcon("Trash2") {
            strokePath {
                moveTo(3f, 6f)
                horizontalLineTo(21f)
            }
            strokePath {
                moveTo(8f, 6f)
                verticalLineTo(4f)
                arcTo(2f, 2f, 0f, isMoreThanHalf = false, isPositiveArc = true, 10f, 2f)
                horizontalLineTo(14f)
                arcTo(2f, 2f, 0f, isMoreThanHalf = false, isPositiveArc = true, 16f, 4f)
                verticalLineTo(6f)
            }
            strokePath {
                moveTo(19f, 6f)
                verticalLineTo(20f)
                arcTo(2f, 2f, 0f, isMoreThanHalf = false, isPositiveArc = true, 17f, 22f)
                horizontalLineTo(7f)
                arcTo(2f, 2f, 0f, isMoreThanHalf = false, isPositiveArc = true, 5f, 20f)
                verticalLineTo(6f)
            }
            strokePath {
                moveTo(10f, 11f)
                verticalLineTo(17f)
                moveTo(14f, 11f)
                verticalLineTo(17f)
            }
        }
    }

    val Shield: ImageVector by lazy {
        lucideIcon("Shield") {
            strokePath {
                moveTo(12f, 22f)
                curveTo(12f, 22f, 20f, 18f, 20f, 12f)
                verticalLineTo(5f)
                lineTo(12f, 2f)
                lineTo(4f, 5f)
                verticalLineTo(12f)
                curveTo(4f, 18f, 12f, 22f, 12f, 22f)
                close()
            }
        }
    }

    val Sparkles: ImageVector by lazy {
        lucideIcon("Sparkles") {
            strokePath {
                moveTo(12f, 3f)
                quadTo(12.5f, 11.5f, 21f, 12f)
                quadTo(12.5f, 12.5f, 12f, 21f)
                quadTo(11.5f, 12.5f, 3f, 12f)
                quadTo(11.5f, 11.5f, 12f, 3f)
                close()
            }
            strokePath {
                moveTo(19f, 3f)
                verticalLineTo(7f)
                moveTo(17f, 5f)
                horizontalLineTo(21f)
            }
            strokePath {
                moveTo(5f, 17f)
                verticalLineTo(20f)
                moveTo(3.5f, 18.5f)
                horizontalLineTo(6.5f)
            }
        }
    }

    val Wifi: ImageVector by lazy {
        lucideIcon("Wifi") {
            strokePath {
                moveTo(12f, 20f)
                horizontalLineTo(12.01f)
            }
            strokePath {
                moveTo(8.5f, 16.43f)
                arcTo(5f, 5f, 0f, isMoreThanHalf = false, isPositiveArc = true, 15.5f, 16.43f)
            }
            strokePath {
                moveTo(5f, 12.86f)
                arcTo(10f, 10f, 0f, isMoreThanHalf = false, isPositiveArc = true, 19f, 12.86f)
            }
            strokePath {
                moveTo(2f, 8.82f)
                arcTo(15f, 15f, 0f, isMoreThanHalf = false, isPositiveArc = true, 22f, 8.82f)
            }
        }
    }

    val WifiOff: ImageVector by lazy {
        lucideIcon("WifiOff") {
            strokePath {
                moveTo(12f, 20f)
                horizontalLineTo(12.01f)
            }
            strokePath {
                moveTo(2f, 2f)
                lineTo(22f, 22f)
            }
            strokePath {
                moveTo(8.5f, 16.43f)
                arcTo(5f, 5f, 0f, isMoreThanHalf = false, isPositiveArc = true, 15.5f, 16.43f)
            }
            strokePath {
                moveTo(5f, 12.86f)
                arcTo(10f, 10f, 0f, isMoreThanHalf = false, isPositiveArc = true, 10.17f, 10.17f)
            }
            strokePath {
                moveTo(16.72f, 11.19f)
                arcTo(10f, 10f, 0f, isMoreThanHalf = false, isPositiveArc = true, 19f, 12.86f)
            }
            strokePath {
                moveTo(2f, 8.82f)
                arcTo(15f, 15f, 0f, isMoreThanHalf = false, isPositiveArc = true, 5.3f, 6.57f)
            }
            strokePath {
                moveTo(10.66f, 5.06f)
                arcTo(15f, 15f, 0f, isMoreThanHalf = false, isPositiveArc = true, 22f, 8.82f)
            }
        }
    }

    val Download: ImageVector by lazy {
        lucideIcon("Download") {
            strokePath {
                moveTo(21f, 15f)
                verticalLineTo(19f)
                arcTo(2f, 2f, 0f, isMoreThanHalf = false, isPositiveArc = true, 19f, 21f)
                horizontalLineTo(5f)
                arcTo(2f, 2f, 0f, isMoreThanHalf = false, isPositiveArc = true, 3f, 19f)
                verticalLineTo(15f)
            }
            strokePath {
                moveTo(7f, 10f)
                lineTo(12f, 15f)
                lineTo(17f, 10f)
            }
            strokePath {
                moveTo(12f, 15f)
                verticalLineTo(3f)
            }
        }
    }

    val AlertCircle: ImageVector by lazy {
        lucideIcon("AlertCircle") {
            strokePath {
                circle(12f, 12f, 10f)
            }
            strokePath {
                moveTo(12f, 8f)
                verticalLineTo(12f)
                moveTo(12f, 16f)
                horizontalLineTo(12.01f)
            }
        }
    }

    val Eye: ImageVector by lazy {
        lucideIcon("Eye") {
            strokePath {
                moveTo(2f, 12f)
                curveTo(4.5f, 7f, 8f, 5f, 12f, 5f)
                curveTo(16f, 5f, 19.5f, 7f, 22f, 12f)
                curveTo(19.5f, 17f, 16f, 19f, 12f, 19f)
                curveTo(8f, 19f, 4.5f, 17f, 2f, 12f)
                close()
            }
            strokePath {
                circle(12f, 12f, 3f)
            }
        }
    }

    val EyeOff: ImageVector by lazy {
        lucideIcon("EyeOff") {
            strokePath {
                moveTo(2f, 2f)
                lineTo(22f, 22f)
            }
            strokePath {
                moveTo(10.73f, 5.08f)
                curveTo(11.15f, 5.03f, 11.57f, 5f, 12f, 5f)
                curveTo(16f, 5f, 19.5f, 7f, 22f, 12f)
                curveTo(21.14f, 13.72f, 20.11f, 15.14f, 18.93f, 16.24f)
            }
            strokePath {
                moveTo(16.61f, 17.89f)
                curveTo(15.2f, 18.62f, 13.65f, 19f, 12f, 19f)
                curveTo(8f, 19f, 4.5f, 17f, 2f, 12f)
                curveTo(3.22f, 9.56f, 4.78f, 7.77f, 6.61f, 6.61f)
            }
            strokePath {
                moveTo(9.88f, 9.88f)
                arcTo(3f, 3f, 0f, isMoreThanHalf = false, isPositiveArc = false, 14.12f, 14.12f)
            }
        }
    }

    val User: ImageVector by lazy {
        lucideIcon("User") {
            strokePath {
                circle(12f, 7f, 4f)
            }
            strokePath {
                moveTo(19f, 21f)
                verticalLineTo(19f)
                arcTo(4f, 4f, 0f, isMoreThanHalf = false, isPositiveArc = false, 15f, 15f)
                horizontalLineTo(9f)
                arcTo(4f, 4f, 0f, isMoreThanHalf = false, isPositiveArc = false, 5f, 19f)
                verticalLineTo(21f)
            }
        }
    }

    val Phone: ImageVector by lazy {
        lucideIcon("Phone") {
            strokePath {
                moveTo(22f, 16.92f)
                verticalLineToRelative(3f)
                arcToRelative(2f, 2f, 0f, isMoreThanHalf = false, isPositiveArc = true, -2.18f, 2f)
                arcToRelative(19.79f, 19.79f, 0f, isMoreThanHalf = false, isPositiveArc = true, -8.63f, -3.07f)
                arcToRelative(19.5f, 19.5f, 0f, isMoreThanHalf = false, isPositiveArc = true, -6f, -6f)
                arcToRelative(19.79f, 19.79f, 0f, isMoreThanHalf = false, isPositiveArc = true, -3.07f, -8.67f)
                arcTo(2f, 2f, 0f, isMoreThanHalf = false, isPositiveArc = true, 4.11f, 2f)
                horizontalLineToRelative(3f)
                arcToRelative(2f, 2f, 0f, isMoreThanHalf = false, isPositiveArc = true, 2f, 1.72f)
                arcToRelative(12.84f, 12.84f, 0f, isMoreThanHalf = false, isPositiveArc = false, 0.7f, 2.81f)
                arcToRelative(2f, 2f, 0f, isMoreThanHalf = false, isPositiveArc = true, -0.45f, 2.11f)
                lineTo(8.09f, 9.91f)
                arcToRelative(16f, 16f, 0f, isMoreThanHalf = false, isPositiveArc = false, 6f, 6f)
                lineToRelative(1.27f, -1.27f)
                arcToRelative(2f, 2f, 0f, isMoreThanHalf = false, isPositiveArc = true, 2.11f, -0.45f)
                arcToRelative(12.84f, 12.84f, 0f, isMoreThanHalf = false, isPositiveArc = false, 2.81f, 0.7f)
                arcTo(2f, 2f, 0f, isMoreThanHalf = false, isPositiveArc = true, 22f, 16.92f)
                close()
            }
        }
    }

    val PhoneOff: ImageVector by lazy {
        lucideIcon("PhoneOff") {
            strokePath {
                moveTo(10.68f, 13.31f)
                arcToRelative(16f, 16f, 0f, isMoreThanHalf = false, isPositiveArc = false, 3.41f, 2.6f)
                lineToRelative(1.27f, -1.27f)
                arcToRelative(2f, 2f, 0f, isMoreThanHalf = false, isPositiveArc = true, 2.11f, -0.45f)
                arcToRelative(12.84f, 12.84f, 0f, isMoreThanHalf = false, isPositiveArc = false, 2.81f, 0.7f)
                arcToRelative(2f, 2f, 0f, isMoreThanHalf = false, isPositiveArc = true, 1.72f, 2f)
                verticalLineToRelative(3f)
                arcToRelative(2f, 2f, 0f, isMoreThanHalf = false, isPositiveArc = true, -2.18f, 2f)
                arcToRelative(19.79f, 19.79f, 0f, isMoreThanHalf = false, isPositiveArc = true, -8.63f, -3.07f)
                arcToRelative(19.42f, 19.42f, 0f, isMoreThanHalf = false, isPositiveArc = true, -3.33f, -2.67f)
            }
            strokePath {
                moveTo(5.19f, 12.83f)
                arcToRelative(19.79f, 19.79f, 0f, isMoreThanHalf = false, isPositiveArc = true, -3.07f, -8.63f)
                arcTo(2f, 2f, 0f, isMoreThanHalf = false, isPositiveArc = true, 4.11f, 2f)
                horizontalLineToRelative(3f)
                arcToRelative(2f, 2f, 0f, isMoreThanHalf = false, isPositiveArc = true, 2f, 1.72f)
                arcToRelative(12.84f, 12.84f, 0f, isMoreThanHalf = false, isPositiveArc = false, 0.7f, 2.81f)
                arcToRelative(2f, 2f, 0f, isMoreThanHalf = false, isPositiveArc = true, -0.45f, 2.11f)
                lineTo(8.09f, 9.91f)
            }
            strokePath {
                moveTo(22f, 2f)
                lineTo(2f, 22f)
            }
        }
    }

    private inline fun lucideIcon(
        name: String,
        block: ImageVector.Builder.() -> Unit,
    ): ImageVector = ImageVector.Builder(
        name = "PaceIcons.$name",
        defaultWidth = 24.dp,
        defaultHeight = 24.dp,
        viewportWidth = 24f,
        viewportHeight = 24f,
    ).apply(block).build()

    private inline fun ImageVector.Builder.strokePath(
        pathBuilder: PathBuilder.() -> Unit,
    ) {
        path(
            fill = null,
            stroke = IconStroke,
            strokeLineWidth = 1.5f,
            strokeLineCap = StrokeCap.Round,
            strokeLineJoin = StrokeJoin.Round,
            pathBuilder = pathBuilder,
        )
    }

    private fun PathBuilder.circle(cx: Float, cy: Float, r: Float) {
        moveTo(cx + r, cy)
        arcTo(r, r, 0f, isMoreThanHalf = false, isPositiveArc = true, cx - r, cy)
        arcTo(r, r, 0f, isMoreThanHalf = false, isPositiveArc = true, cx + r, cy)
        close()
    }

    private fun PathBuilder.roundRect(x: Float, y: Float, w: Float, h: Float, r: Float) {
        val rr = r.coerceAtMost(minOf(w, h) / 2f)
        moveTo(x + rr, y)
        lineTo(x + w - rr, y)
        if (rr > 0f) {
            arcTo(rr, rr, 0f, isMoreThanHalf = false, isPositiveArc = true, x + w, y + rr)
        }
        lineTo(x + w, y + h - rr)
        if (rr > 0f) {
            arcTo(rr, rr, 0f, isMoreThanHalf = false, isPositiveArc = true, x + w - rr, y + h)
        }
        lineTo(x + rr, y + h)
        if (rr > 0f) {
            arcTo(rr, rr, 0f, isMoreThanHalf = false, isPositiveArc = true, x, y + h - rr)
        }
        lineTo(x, y + rr)
        if (rr > 0f) {
            arcTo(rr, rr, 0f, isMoreThanHalf = false, isPositiveArc = true, x + rr, y)
        }
        close()
    }
}
