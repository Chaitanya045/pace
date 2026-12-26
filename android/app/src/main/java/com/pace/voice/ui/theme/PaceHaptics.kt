package com.pace.voice.ui.theme

import android.content.Context
import android.os.Build
import android.os.VibrationAttributes
import android.os.VibrationEffect
import android.os.Vibrator
import android.os.VibratorManager
import android.provider.Settings
import android.view.HapticFeedbackConstants
import android.view.View
import androidx.compose.runtime.Composable
import androidx.compose.runtime.remember
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalView
import java.lang.ref.WeakReference

/**
 * Tactile feedback engine covering Android API 26 through API 36.
 * Respects the system haptic feedback setting and safely no-ops on devices
 * or headless test environments without a vibrator.
 */
class PaceHaptics(
    private val context: Context,
    view: View? = null,
) {
    private val appContext: Context = context.applicationContext ?: context
    private val viewRef: WeakReference<View>? = view?.let(::WeakReference)

    private val vibrator: Vibrator? by lazy {
        try {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
                val manager = appContext.getSystemService(Context.VIBRATOR_MANAGER_SERVICE) as? VibratorManager
                manager?.defaultVibrator
            } else {
                @Suppress("DEPRECATION")
                appContext.getSystemService(Context.VIBRATOR_SERVICE) as? Vibrator
            }
        } catch (_: Throwable) {
            null
        }
    }

    /**
     * Microphone mute toggle feedback.
     * Uses TOGGLE_ON (unmuting) / TOGGLE_OFF (muting) on API 34+, falling back to
     * CONTEXT_CLICK / CLOCK_TICK on API 26–33.
     */
    fun muteToggle(muted: Boolean, view: View? = null) {
        val targetView = resolveView(view)
        val constant = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
            if (muted) HapticFeedbackConstants.TOGGLE_OFF else HapticFeedbackConstants.TOGGLE_ON
        } else {
            if (muted) HapticFeedbackConstants.CLOCK_TICK else HapticFeedbackConstants.CONTEXT_CLICK
        }
        if (performViewHaptic(targetView, constant)) return
        vibrateSimpleClick(heavy = false, subtle = muted)
    }

    /**
     * Session standby toggle feedback.
     * Uses TOGGLE_OFF (entering standby) / TOGGLE_ON (resuming) on API 34+, falling back to
     * CONTEXT_CLICK on API 26–33.
     */
    fun standbyToggle(standby: Boolean, view: View? = null) {
        val targetView = resolveView(view)
        val constant = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
            if (standby) HapticFeedbackConstants.TOGGLE_OFF else HapticFeedbackConstants.TOGGLE_ON
        } else {
            HapticFeedbackConstants.CONTEXT_CLICK
        }
        if (performViewHaptic(targetView, constant)) return
        vibrateSimpleClick(heavy = false, subtle = false)
    }

    /**
     * Barge-in / stop playback feedback.
     * Prefers PRIMITIVE_THUD on API 31+ when supported, then GESTURE_END on API 30+,
     * falling back to EFFECT_HEAVY_CLICK / LONG_PRESS / one-shot vibration.
     */
    fun bargeInStop(view: View? = null) {
        val targetView = resolveView(view)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            if (vibratePrimitive(VibrationEffect.Composition.PRIMITIVE_THUD, scale = 0.85f)) {
                return
            }
        }
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            if (performViewHaptic(targetView, HapticFeedbackConstants.GESTURE_END)) {
                return
            }
        }
        if (vibrateSimpleClick(heavy = true, subtle = false)) return
        performViewHaptic(targetView, HapticFeedbackConstants.LONG_PRESS)
    }

    /**
     * Segmented control or picker tick feedback.
     * Uses SEGMENT_TICK on API 34+, falling back to CLOCK_TICK on API 26–33.
     */
    fun segmentTick(view: View? = null) {
        val targetView = resolveView(view)
        val constant = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
            HapticFeedbackConstants.SEGMENT_TICK
        } else {
            HapticFeedbackConstants.CLOCK_TICK
        }
        if (performViewHaptic(targetView, constant)) return
        vibrateSimpleClick(heavy = false, subtle = true)
    }

    /**
     * Bottom sheet detent settle feedback.
     * Prefers PRIMITIVE_LOW_TICK on API 31+ when supported, falling back to CLOCK_TICK.
     */
    fun sheetDetent(view: View? = null) {
        val targetView = resolveView(view)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            if (vibratePrimitive(VibrationEffect.Composition.PRIMITIVE_LOW_TICK, scale = 0.65f)) {
                return
            }
        }
        if (performViewHaptic(targetView, HapticFeedbackConstants.CLOCK_TICK)) return
        vibrateSimpleClick(heavy = false, subtle = true)
    }

    /**
     * Positive confirmation feedback.
     * Uses CONFIRM on API 30+, falling back to CONTEXT_CLICK on API 26–29.
     */
    fun confirm(view: View? = null) {
        val targetView = resolveView(view)
        val constant = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            HapticFeedbackConstants.CONFIRM
        } else {
            HapticFeedbackConstants.CONTEXT_CLICK
        }
        if (performViewHaptic(targetView, constant)) return
        vibrateSimpleClick(heavy = false, subtle = false)
    }

    /**
     * Rejection / error feedback.
     * Uses REJECT on API 30+, falling back to a subtle double pulse waveform on API 26–29.
     */
    fun reject(view: View? = null) {
        val targetView = resolveView(view)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            if (performViewHaptic(targetView, HapticFeedbackConstants.REJECT)) {
                return
            }
        }
        val vib = activeVibrator()
        if (vib != null && isTouchHapticsEnabled()) {
            val effect = try {
                if (vib.hasAmplitudeControl()) {
                    VibrationEffect.createWaveform(
                        longArrayOf(0L, 16L, 48L, 16L),
                        intArrayOf(0, 110, 0, 140),
                        -1,
                    )
                } else {
                    VibrationEffect.createWaveform(
                        longArrayOf(0L, 16L, 48L, 16L),
                        -1,
                    )
                }
            } catch (_: Throwable) {
                null
            }
            if (effect != null && dispatchVibration(vib, effect)) {
                return
            }
        }
        performViewHaptic(targetView, HapticFeedbackConstants.LONG_PRESS)
    }

    private fun resolveView(view: View?): View? = view ?: viewRef?.get()

    private fun performViewHaptic(view: View?, feedbackConstant: Int): Boolean {
        if (view == null) return false
        return try {
            view.performHapticFeedback(feedbackConstant)
            true
        } catch (_: Throwable) {
            false
        }
    }

    private fun activeVibrator(): Vibrator? {
        val vib = vibrator ?: return null
        return try {
            if (vib.hasVibrator()) vib else null
        } catch (_: Throwable) {
            null
        }
    }

    private fun isTouchHapticsEnabled(): Boolean {
        // API 33+ uses VibrationAttributes.USAGE_TOUCH, which automatically obeys touch feedback settings.
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) return true
        return try {
            @Suppress("DEPRECATION")
            Settings.System.getInt(
                appContext.contentResolver,
                Settings.System.HAPTIC_FEEDBACK_ENABLED,
                1,
            ) != 0
        } catch (_: Throwable) {
            true
        }
    }

    private fun vibratePrimitive(primitiveId: Int, scale: Float): Boolean {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.R) return false
        val vib = activeVibrator() ?: return false
        if (!isTouchHapticsEnabled()) return false
        val supported = try {
            val flags = vib.arePrimitivesSupported(primitiveId)
            flags.isNotEmpty() && flags[0]
        } catch (_: Throwable) {
            false
        }
        if (!supported) return false
        val effect = try {
            VibrationEffect.startComposition()
                .addPrimitive(primitiveId, scale)
                .compose()
        } catch (_: Throwable) {
            return false
        }
        return dispatchVibration(vib, effect)
    }

    private fun vibrateSimpleClick(heavy: Boolean, subtle: Boolean): Boolean {
        val vib = activeVibrator() ?: return false
        if (!isTouchHapticsEnabled()) return false
        val effect = try {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                val predefined = when {
                    heavy -> VibrationEffect.EFFECT_HEAVY_CLICK
                    subtle -> VibrationEffect.EFFECT_TICK
                    else -> VibrationEffect.EFFECT_CLICK
                }
                VibrationEffect.createPredefined(predefined)
            } else {
                val durationMs = when {
                    heavy -> 26L
                    subtle -> 8L
                    else -> 14L
                }
                val amplitude = when {
                    !vib.hasAmplitudeControl() -> VibrationEffect.DEFAULT_AMPLITUDE
                    heavy -> 180
                    subtle -> 64
                    else -> 115
                }
                VibrationEffect.createOneShot(durationMs, amplitude)
            }
        } catch (_: Throwable) {
            return false
        }
        return dispatchVibration(vib, effect)
    }

    private fun dispatchVibration(vib: Vibrator, effect: VibrationEffect): Boolean {
        return try {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                val attrs = VibrationAttributes.createForUsage(VibrationAttributes.USAGE_TOUCH)
                vib.vibrate(effect, attrs)
            } else {
                @Suppress("DEPRECATION")
                vib.vibrate(effect)
            }
            true
        } catch (_: Throwable) {
            false
        }
    }
}

@Composable
fun rememberPaceHaptics(): PaceHaptics {
    val context = LocalContext.current
    val view = LocalView.current
    return remember(context, view) {
        PaceHaptics(context = context, view = view)
    }
}
