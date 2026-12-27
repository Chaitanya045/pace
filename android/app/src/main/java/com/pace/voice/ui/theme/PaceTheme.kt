package com.pace.voice.ui.theme

import android.provider.Settings
import androidx.compose.animation.core.CubicBezierEasing
import androidx.compose.animation.core.TweenSpec
import androidx.compose.animation.core.tween
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.LocalContentColor
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Shapes
import androidx.compose.material3.Typography
import androidx.compose.material3.darkColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.Immutable
import androidx.compose.runtime.remember
import androidx.compose.runtime.staticCompositionLocalOf
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.Font
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.pace.voice.R

/**
 * Locked matte graphite color ramp for PACE (`heydamir/unslop` design system).
 */
@Immutable
object PaceColors {
    /** Recessed acoustic tape well, sheet shadow plane. */
    val Deep = Color(0xFF0F0F10)

    /** Primary screen background. */
    val Canvas = Color(0xFF141415)

    /** Sheets, dock, cards. */
    val Card = Color(0xFF19191B)

    /** Active segment, monogram avatar fill, pressed hover. */
    val Raised = Color(0xFF232325)

    /** Ambient noise floor bars below gate. */
    val BarAmbient = Color(0xFF3A3A3F)

    /** X-style 2dp vertical thread rail between Y and P turns. */
    val ThreadRail = Color(0xFF333639)

    /** 8% #EDEDED subtle hairline divider. */
    val Hairline = Color(0x14EDEDED)

    /** 14% #EDEDED emphasized hairline divider. */
    val HairlineStrong = Color(0x24EDEDED)

    /** 12% #EDEDED input border. */
    val InputBorder = Color(0x1FEDEDED)

    /** 10% top inner bezel highlight. */
    val EdgeHighlight = Color(0x1AFFFFFF)

    /** Primary text and off-white primary CTA fill. */
    val Ink = Color(0xFFEDEDED)

    /** Secondary text (WCAG AA >= 4.5:1 on Canvas and Card). */
    val InkSecondary = Color(0xFFA1A1A6)

    /** Handles, ticks, muted metadata (WCAG AA on #141415). */
    val InkMuted = Color(0xFF85858B)

    /** Single accent: speech peaks above gate, active check, corner brackets. */
    val Accent = Color(0xFFE86F3A)

    /** Connected dot, verified key, passed check. */
    val Positive = Color(0xFF4CC38A)

    /** Revoked, errors, decline/destructive (WCAG AA >= 4.5:1). */
    val Negative = Color(0xFFF06065)

    /** Ink rendered on #EDEDED primary CTA surfaces. */
    val CtaInk = Color(0xFF141415)
}

/**
 * Strict 4dp spatial rhythm tokens.
 */
@Immutable
object PaceSpacing {
    val Xxs = 4.dp
    val Xs = 8.dp
    val Sm = 12.dp
    val Md = 16.dp
    val Lg = 20.dp
    val Xl = 24.dp
    val Xxl = 32.dp
}

/**
 * Nested corner radius tokens obeying `outer - padding = inner >= 4.dp`.
 */
@Immutable
object PaceRadius {
    val Inner = 4.dp
    val Control = 8.dp
    val Card = 12.dp
    val Dock = 16.dp
    val Sheet = 20.dp
    val Full = 999.dp
}

/**
 * Unified motion choreography tokens.
 */
@Immutable
object PaceMotion {
    val Easing = CubicBezierEasing(0.22f, 1f, 0.36f, 1f)

    const val MeterMs = 110
    const val PressMs = 140
    const val ToggleMs = 180
    const val SheetMs = 360

    const val PressScale = 0.975f
    const val SheetBackdropScale = 0.94f
    val SheetBackdropOffsetY = 12.dp

    fun duration(ms: Int, reducedMotion: Boolean): Int = if (reducedMotion) 0 else ms

    fun <T> spec(durationMs: Int, reducedMotion: Boolean = false): TweenSpec<T> = tween(
        durationMillis = duration(durationMs, reducedMotion),
        easing = Easing,
    )
}

val IbmPlexSansFamily = FontFamily(
    Font(R.font.ibm_plex_sans_regular, FontWeight.Normal),
    Font(R.font.ibm_plex_sans_medium, FontWeight.Medium),
    Font(R.font.ibm_plex_sans_semibold, FontWeight.SemiBold),
)

val JetBrainsMonoFamily = FontFamily(
    Font(R.font.jetbrains_mono_regular, FontWeight.Normal),
    Font(R.font.jetbrains_mono_medium, FontWeight.Medium),
)

/**
 * Typography scale using IBM Plex Sans and JetBrains Mono.
 * Sentence case everywhere; strictly Normal (400) and Medium (500), with SemiBold (600)
 * reserved only for monograms and primary numeric/display readouts. Zero Bold (700+).
 */
@Immutable
object PaceTypography {
    val readoutLarge = TextStyle(
        fontFamily = IbmPlexSansFamily,
        fontWeight = FontWeight.SemiBold,
        fontSize = 28.sp,
        lineHeight = 32.sp,
        letterSpacing = (-0.5).sp,
        fontFeatureSettings = "tnum",
    )

    val stateHeadline = TextStyle(
        fontFamily = IbmPlexSansFamily,
        fontWeight = FontWeight.Medium,
        fontSize = 20.sp,
        lineHeight = 26.sp,
        letterSpacing = (-0.3).sp,
        fontFeatureSettings = "tnum",
    )

    val sheetTitle = TextStyle(
        fontFamily = IbmPlexSansFamily,
        fontWeight = FontWeight.Medium,
        fontSize = 18.sp,
        lineHeight = 24.sp,
        letterSpacing = (-0.2).sp,
    )

    val sectionTitle = TextStyle(
        fontFamily = IbmPlexSansFamily,
        fontWeight = FontWeight.Medium,
        fontSize = 15.sp,
        lineHeight = 20.sp,
        letterSpacing = (-0.1).sp,
    )

    val body = TextStyle(
        fontFamily = IbmPlexSansFamily,
        fontWeight = FontWeight.Normal,
        fontSize = 15.sp,
        lineHeight = 22.sp,
        letterSpacing = 0.sp,
    )

    val bodyMedium = TextStyle(
        fontFamily = IbmPlexSansFamily,
        fontWeight = FontWeight.Medium,
        fontSize = 15.sp,
        lineHeight = 20.sp,
        letterSpacing = 0.sp,
    )

    val bodySmall = TextStyle(
        fontFamily = IbmPlexSansFamily,
        fontWeight = FontWeight.Normal,
        fontSize = 13.sp,
        lineHeight = 18.sp,
        letterSpacing = 0.sp,
    )

    val label = TextStyle(
        fontFamily = IbmPlexSansFamily,
        fontWeight = FontWeight.Medium,
        fontSize = 13.sp,
        lineHeight = 18.sp,
        letterSpacing = 0.sp,
    )

    val caption = TextStyle(
        fontFamily = IbmPlexSansFamily,
        fontWeight = FontWeight.Normal,
        fontSize = 12.sp,
        lineHeight = 16.sp,
        letterSpacing = 0.sp,
        fontFeatureSettings = "tnum",
    )

    val monogram = TextStyle(
        fontFamily = IbmPlexSansFamily,
        fontWeight = FontWeight.SemiBold,
        fontSize = 12.sp,
        lineHeight = 14.sp,
        letterSpacing = 0.sp,
    )

    val monoBody = TextStyle(
        fontFamily = JetBrainsMonoFamily,
        fontWeight = FontWeight.Normal,
        fontSize = 13.sp,
        lineHeight = 18.sp,
        letterSpacing = 0.sp,
        fontFeatureSettings = "tnum",
    )

    val monoMedium = TextStyle(
        fontFamily = JetBrainsMonoFamily,
        fontWeight = FontWeight.Medium,
        fontSize = 13.sp,
        lineHeight = 18.sp,
        letterSpacing = 0.sp,
        fontFeatureSettings = "tnum",
    )

    val monoSmall = TextStyle(
        fontFamily = JetBrainsMonoFamily,
        fontWeight = FontWeight.Normal,
        fontSize = 11.sp,
        lineHeight = 15.sp,
        letterSpacing = 0.sp,
        fontFeatureSettings = "tnum",
    )

    val material: Typography = Typography(
        displayLarge = readoutLarge.copy(fontSize = 32.sp, lineHeight = 36.sp),
        displayMedium = readoutLarge,
        displaySmall = stateHeadline.copy(fontSize = 24.sp, lineHeight = 30.sp),
        headlineLarge = stateHeadline.copy(fontSize = 22.sp, lineHeight = 28.sp),
        headlineMedium = stateHeadline,
        headlineSmall = sheetTitle,
        titleLarge = sheetTitle,
        titleMedium = sectionTitle,
        titleSmall = label,
        bodyLarge = body,
        bodyMedium = bodySmall,
        bodySmall = caption,
        labelLarge = bodyMedium,
        labelMedium = label,
        labelSmall = monoSmall,
    )
}

/**
 * True when Android's global animator duration scale is set to 0 (Reduce Motion / Remove Animations).
 */
val LocalReducedMotion = staticCompositionLocalOf { false }

private val PaceDarkColorScheme = darkColorScheme(
    primary = PaceColors.Ink,
    onPrimary = PaceColors.CtaInk,
    primaryContainer = PaceColors.Raised,
    onPrimaryContainer = PaceColors.Ink,
    inversePrimary = PaceColors.Canvas,
    secondary = PaceColors.Accent,
    onSecondary = PaceColors.CtaInk,
    secondaryContainer = PaceColors.Raised,
    onSecondaryContainer = PaceColors.Ink,
    tertiary = PaceColors.Positive,
    onTertiary = PaceColors.CtaInk,
    tertiaryContainer = PaceColors.Raised,
    onTertiaryContainer = PaceColors.Ink,
    background = PaceColors.Canvas,
    onBackground = PaceColors.Ink,
    surface = PaceColors.Canvas,
    onSurface = PaceColors.Ink,
    surfaceVariant = PaceColors.Card,
    onSurfaceVariant = PaceColors.InkSecondary,
    surfaceTint = Color.Transparent,
    inverseSurface = PaceColors.Ink,
    inverseOnSurface = PaceColors.CtaInk,
    error = PaceColors.Negative,
    onError = PaceColors.CtaInk,
    errorContainer = PaceColors.Raised,
    onErrorContainer = PaceColors.Negative,
    outline = PaceColors.HairlineStrong,
    outlineVariant = PaceColors.Hairline,
    scrim = PaceColors.Deep,
    surfaceBright = PaceColors.Raised,
    surfaceDim = PaceColors.Deep,
    surfaceContainerLowest = PaceColors.Deep,
    surfaceContainerLow = PaceColors.Canvas,
    surfaceContainer = PaceColors.Card,
    surfaceContainerHigh = PaceColors.Raised,
    surfaceContainerHighest = PaceColors.Raised,
)

private val PaceShapes = Shapes(
    extraSmall = RoundedCornerShape(PaceRadius.Inner),
    small = RoundedCornerShape(PaceRadius.Control),
    medium = RoundedCornerShape(PaceRadius.Card),
    large = RoundedCornerShape(PaceRadius.Dock),
    extraLarge = RoundedCornerShape(PaceRadius.Sheet),
)

@Composable
fun PaceTheme(
    reducedMotion: Boolean? = null,
    content: @Composable () -> Unit,
) {
    val context = LocalContext.current
    val systemReducedMotion = remember(context) {
        try {
            val scale = Settings.Global.getFloat(
                context.contentResolver,
                Settings.Global.ANIMATOR_DURATION_SCALE,
                1f,
            )
            scale == 0f
        } catch (_: Throwable) {
            false
        }
    }
    val effectiveReducedMotion = reducedMotion ?: systemReducedMotion

    MaterialTheme(
        colorScheme = PaceDarkColorScheme,
        typography = PaceTypography.material,
        shapes = PaceShapes,
    ) {
        CompositionLocalProvider(
            LocalReducedMotion provides effectiveReducedMotion,
            LocalContentColor provides PaceColors.Ink,
            content = content,
        )
    }
}
