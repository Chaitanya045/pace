package com.pace.voice.ui.screens

import android.Manifest
import android.annotation.SuppressLint
import android.content.pm.PackageManager
import android.graphics.ImageFormat
import android.os.SystemClock
import android.util.Size
import android.view.MotionEvent
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.camera.core.Camera
import androidx.camera.core.CameraSelector
import androidx.camera.core.FocusMeteringAction
import androidx.camera.core.ImageAnalysis
import androidx.camera.core.ImageProxy
import androidx.camera.core.Preview
import androidx.camera.core.resolutionselector.ResolutionSelector
import androidx.camera.core.resolutionselector.ResolutionStrategy
import androidx.camera.lifecycle.ProcessCameraProvider
import androidx.camera.view.PreviewView
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.aspectRatio
import androidx.compose.foundation.layout.defaultMinSize
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.BasicTextField
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Icon
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.SideEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.focus.onFocusChanged
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.graphics.StrokeCap
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardCapitalization
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.core.content.ContextCompat
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import com.pace.voice.ui.components.PressScaleButton
import com.pace.voice.ui.components.SectionLabel
import com.pace.voice.ui.components.SegmentedControl
import com.pace.voice.ui.theme.PaceColors
import com.pace.voice.ui.theme.PaceIcons
import com.pace.voice.ui.theme.PaceRadius
import com.pace.voice.ui.theme.PaceSpacing
import com.pace.voice.ui.theme.PaceTypography
import com.pace.voice.ui.theme.rememberPaceHaptics
import kotlinx.coroutines.delay
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicReference
import kotlin.math.roundToInt

private enum class PairInputMode(val label: String) {
    SCAN_QR("Scan QR"),
    ENTER_CODE("Enter code"),
}

private const val PAIRING_QR_PREFIX = "pace://p1?"
private const val SAME_QR_DEBOUNCE_MS = 3_000L

@Composable
fun PairScreen(
    isPairing: Boolean,
    pairingError: String?,
    onSubmitPairingInput: (rawUriOrHostId: String, manualCode: String?) -> Unit,
    onClearError: () -> Unit,
    modifier: Modifier = Modifier,
) {
    val context = LocalContext.current
    val lifecycleOwner = LocalLifecycleOwner.current
    val haptics = rememberPaceHaptics()

    var mode by rememberSaveable { mutableStateOf(PairInputMode.SCAN_QR) }
    var hostOrUri by rememberSaveable { mutableStateOf("") }
    var manualCode by rememberSaveable { mutableStateOf("") }
    var errorDismissed by remember(pairingError, isPairing) { mutableStateOf(false) }

    val visiblePairingError = pairingError?.takeIf { it.isNotBlank() && !errorDismissed }
    val clearVisibleError = {
        errorDismissed = true
        onClearError()
    }

    var hasCameraPermission by remember {
        mutableStateOf(
            ContextCompat.checkSelfPermission(context, Manifest.permission.CAMERA) ==
                PackageManager.PERMISSION_GRANTED,
        )
    }
    var cameraError by remember { mutableStateOf<String?>(null) }

    val cameraPermissionLauncher = rememberLauncherForActivityResult(
        contract = ActivityResultContracts.RequestPermission(),
    ) { granted ->
        hasCameraPermission = granted
        if (granted) {
            cameraError = null
        }
    }

    DisposableEffect(lifecycleOwner, context) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_RESUME) {
                val granted = ContextCompat.checkSelfPermission(
                    context,
                    Manifest.permission.CAMERA,
                ) == PackageManager.PERMISSION_GRANTED
                hasCameraPermission = granted
                if (granted) {
                    cameraError = null
                }
            }
        }
        lifecycleOwner.lifecycle.addObserver(observer)
        onDispose {
            lifecycleOwner.lifecycle.removeObserver(observer)
        }
    }

    val trimmedFirst = hostOrUri.trim()
    val isFullUri = trimmedFirst.startsWith(PAIRING_QR_PREFIX, ignoreCase = true)
    val canSubmitManual = trimmedFirst.isNotEmpty() && (isFullUri || manualCode.trim().isNotEmpty())

    BoxWithConstraints(
        modifier = modifier
            .fillMaxSize()
            .background(PaceColors.Canvas)
            .statusBarsPadding()
            .navigationBarsPadding()
            .imePadding(),
    ) {
        val minContentHeight = maxHeight
        Column(
            modifier = Modifier
                .fillMaxSize()
                .verticalScroll(rememberScrollState()),
        ) {
            Column(
                modifier = Modifier
                    .fillMaxWidth()
                    .heightIn(min = minContentHeight)
                    .padding(horizontal = PaceSpacing.Lg, vertical = PaceSpacing.Md),
                verticalArrangement = Arrangement.SpaceBetween,
            ) {
                Column(modifier = Modifier.fillMaxWidth()) {
                    Text(
                        text = "pace",
                        style = PaceTypography.bodyMedium,
                        color = PaceColors.Ink,
                    )

                    Spacer(modifier = Modifier.height(PaceSpacing.Xl))

                    Text(
                        text = "Pair your host",
                        style = PaceTypography.stateHeadline,
                        color = PaceColors.Ink,
                    )

                    Spacer(modifier = Modifier.height(PaceSpacing.Xxs))

                    Text(
                        text = "Scan the QR code from your computer",
                        style = PaceTypography.body,
                        color = PaceColors.InkSecondary,
                    )

                    Spacer(modifier = Modifier.height(PaceSpacing.Lg))

                    SegmentedControl(
                        options = PairInputMode.entries,
                        selected = mode,
                        label = { it.label },
                        onSelect = { nextMode ->
                            mode = nextMode
                            if (visiblePairingError != null) {
                                clearVisibleError()
                            }
                        },
                    )

                    Spacer(modifier = Modifier.height(PaceSpacing.Xl))

                    when (mode) {
                        PairInputMode.SCAN_QR -> {
                            Box(
                                modifier = Modifier.fillMaxWidth(),
                                contentAlignment = Alignment.Center,
                            ) {
                                QrScannerViewfinder(
                                    hasCameraPermission = hasCameraPermission,
                                    cameraError = cameraError,
                                    isPairing = isPairing,
                                    pairingError = pairingError,
                                    onRequestCameraPermission = {
                                        cameraPermissionLauncher.launch(Manifest.permission.CAMERA)
                                    },
                                    onCameraError = { err -> cameraError = err },
                                    onSwitchToManual = {
                                        mode = PairInputMode.ENTER_CODE
                                        if (visiblePairingError != null) {
                                            clearVisibleError()
                                        }
                                    },
                                    onQrDecoded = { decodedUri ->
                                        haptics.confirm()
                                        onSubmitPairingInput(decodedUri, null)
                                    },
                                )
                            }
                        }

                        PairInputMode.ENTER_CODE -> {
                            Column(
                                modifier = Modifier.fillMaxWidth(),
                                verticalArrangement = Arrangement.spacedBy(PaceSpacing.Md),
                            ) {
                                Column(verticalArrangement = Arrangement.spacedBy(PaceSpacing.Xs)) {
                                    SectionLabel(text = "Host ID or pairing URI")
                                    PairTextInput(
                                        value = hostOrUri,
                                        onValueChange = { updated ->
                                            hostOrUri = updated
                                            if (visiblePairingError != null) {
                                                clearVisibleError()
                                            }
                                        },
                                        placeholder = "pace://p1?… or host endpoint ID",
                                        imeAction = if (isFullUri) ImeAction.Done else ImeAction.Next,
                                        capitalization = KeyboardCapitalization.None,
                                        enabled = !isPairing,
                                        onDone = {
                                            if (canSubmitManual && !isPairing) {
                                                haptics.confirm()
                                                onSubmitPairingInput(
                                                    trimmedFirst,
                                                    if (isFullUri) null else manualCode.trim(),
                                                )
                                            }
                                        },
                                    )
                                }

                                if (!isFullUri) {
                                    Column(verticalArrangement = Arrangement.spacedBy(PaceSpacing.Xs)) {
                                        SectionLabel(text = "Manual code")
                                        PairTextInput(
                                            value = manualCode,
                                            onValueChange = { updated ->
                                                manualCode = updated
                                                if (visiblePairingError != null) {
                                                    clearVisibleError()
                                                }
                                            },
                                            placeholder = "XXXX-XX",
                                            imeAction = ImeAction.Done,
                                            capitalization = KeyboardCapitalization.Characters,
                                            enabled = !isPairing,
                                            onDone = {
                                                if (canSubmitManual && !isPairing) {
                                                    haptics.confirm()
                                                    onSubmitPairingInput(trimmedFirst, manualCode.trim())
                                                }
                                            },
                                        )
                                    }
                                }

                                Spacer(modifier = Modifier.height(PaceSpacing.Xxs))

                                PressScaleButton(
                                    onClick = {
                                        haptics.confirm()
                                        onSubmitPairingInput(
                                            trimmedFirst,
                                            if (isFullUri) null else manualCode.trim(),
                                        )
                                    },
                                    enabled = canSubmitManual && !isPairing,
                                    containerColor = PaceColors.Ink,
                                    contentColor = PaceColors.CtaInk,
                                    borderColor = null,
                                    modifier = Modifier.fillMaxWidth(),
                                ) {
                                    Text(
                                        text = if (isPairing) "Pairing…" else "Pair host",
                                        style = PaceTypography.bodyMedium,
                                        color = PaceColors.CtaInk,
                                    )
                                }
                            }
                        }
                    }

                    if (visiblePairingError != null) {
                        Spacer(modifier = Modifier.height(PaceSpacing.Md))
                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            horizontalArrangement = Arrangement.spacedBy(PaceSpacing.Xs),
                            verticalAlignment = Alignment.Top,
                        ) {
                            Icon(
                                imageVector = PaceIcons.AlertCircle,
                                contentDescription = null,
                                tint = PaceColors.Negative,
                                modifier = Modifier
                                    .padding(top = PaceSpacing.Xxs)
                                    .size(16.dp),
                            )
                            Text(
                                text = visiblePairingError,
                                style = PaceTypography.bodySmall,
                                color = PaceColors.Negative,
                            )
                        }
                    }
                }

                Text(
                    text = "Run pace pair on your computer to generate a code.",
                    style = PaceTypography.bodySmall,
                    color = PaceColors.InkMuted,
                    textAlign = TextAlign.Start,
                    modifier = Modifier
                        .fillMaxWidth()
                        .padding(top = PaceSpacing.Xl),
                )
            }
        }
    }
}

@Composable
private fun QrScannerViewfinder(
    hasCameraPermission: Boolean,
    cameraError: String?,
    isPairing: Boolean,
    pairingError: String?,
    onRequestCameraPermission: () -> Unit,
    onCameraError: (String) -> Unit,
    onSwitchToManual: () -> Unit,
    onQrDecoded: (String) -> Unit,
) {
    val frameShape = RoundedCornerShape(PaceRadius.Card)
    val isActivelyScanning = hasCameraPermission && cameraError == null
    val bracketColor = if (isActivelyScanning) PaceColors.Accent else PaceColors.InkSecondary

    Box(
        modifier = Modifier
            .widthIn(max = 380.dp)
            .fillMaxWidth()
            .aspectRatio(1f)
            .clip(frameShape)
            .background(PaceColors.Deep)
            .border(1.dp, PaceColors.Hairline, frameShape),
        contentAlignment = Alignment.Center,
    ) {
        when {
            !hasCameraPermission -> {
                Column(
                    modifier = Modifier
                        .fillMaxSize()
                        .padding(PaceSpacing.Xl),
                    horizontalAlignment = Alignment.CenterHorizontally,
                    verticalArrangement = Arrangement.Center,
                ) {
                    Icon(
                        imageVector = PaceIcons.QrCode,
                        contentDescription = null,
                        tint = PaceColors.InkMuted,
                        modifier = Modifier.size(28.dp),
                    )
                    Spacer(modifier = Modifier.height(PaceSpacing.Sm))
                    Text(
                        text = "Camera access needed to scan",
                        style = PaceTypography.bodySmall,
                        color = PaceColors.InkSecondary,
                        textAlign = TextAlign.Center,
                    )
                    Spacer(modifier = Modifier.height(PaceSpacing.Md))
                    PressScaleButton(
                        onClick = onRequestCameraPermission,
                        containerColor = PaceColors.Ink,
                        contentColor = PaceColors.CtaInk,
                        borderColor = null,
                        contentPadding = PaddingValues(horizontal = PaceSpacing.Lg),
                    ) {
                        Text(
                            text = "Allow camera",
                            style = PaceTypography.bodyMedium,
                            color = PaceColors.CtaInk,
                        )
                    }
                }
            }

            cameraError != null -> {
                Column(
                    modifier = Modifier
                        .fillMaxSize()
                        .padding(PaceSpacing.Xl),
                    horizontalAlignment = Alignment.CenterHorizontally,
                    verticalArrangement = Arrangement.Center,
                ) {
                    Icon(
                        imageVector = PaceIcons.QrCode,
                        contentDescription = null,
                        tint = PaceColors.InkMuted,
                        modifier = Modifier.size(28.dp),
                    )
                    Spacer(modifier = Modifier.height(PaceSpacing.Sm))
                    Text(
                        text = cameraError,
                        style = PaceTypography.bodySmall,
                        color = PaceColors.InkSecondary,
                        textAlign = TextAlign.Center,
                    )
                    Spacer(modifier = Modifier.height(PaceSpacing.Md))
                    PressScaleButton(
                        onClick = onSwitchToManual,
                        containerColor = PaceColors.Raised,
                        contentColor = PaceColors.Ink,
                        contentPadding = PaddingValues(horizontal = PaceSpacing.Lg),
                    ) {
                        Text(
                            text = "Enter code",
                            style = PaceTypography.label,
                            color = PaceColors.Ink,
                        )
                    }
                }
            }

            else -> {
                CameraXQrPreview(
                    isPairing = isPairing,
                    pairingError = pairingError,
                    onCameraError = onCameraError,
                    onQrDecoded = onQrDecoded,
                    modifier = Modifier.fillMaxSize(),
                )

                if (isPairing) {
                    Box(
                        modifier = Modifier
                            .fillMaxSize()
                            .background(PaceColors.Deep.copy(alpha = 0.72f)),
                        contentAlignment = Alignment.Center,
                    ) {
                        Text(
                            text = "Pairing…",
                            style = PaceTypography.bodyMedium,
                            color = PaceColors.Ink,
                        )
                    }
                }
            }
        }

        ViewfinderCornerBrackets(
            color = bracketColor,
            modifier = Modifier
                .fillMaxSize()
                .padding(PaceSpacing.Md),
        )
    }
}

@SuppressLint("ClickableViewAccessibility")
@Composable
private fun CameraXQrPreview(
    isPairing: Boolean,
    pairingError: String?,
    onCameraError: (String) -> Unit,
    onQrDecoded: (String) -> Unit,
    modifier: Modifier = Modifier,
) {
    val context = LocalContext.current
    val lifecycleOwner = LocalLifecycleOwner.current
    val haptics = rememberPaceHaptics()

    val isPairingRef = remember { AtomicBoolean(isPairing) }
    SideEffect {
        isPairingRef.set(isPairing)
    }
    val currentOnQrDecoded by rememberUpdatedState(onQrDecoded)
    val currentOnCameraError by rememberUpdatedState(onCameraError)

    val decodeLocked = remember { AtomicBoolean(false) }
    val lastDecodedRef = remember { AtomicReference<Pair<String, Long>?>(null) }
    var activeCamera by remember { mutableStateOf<Camera?>(null) }
    val activeCameraRef = remember { AtomicReference<Camera?>(null) }
    SideEffect {
        activeCameraRef.set(activeCamera)
    }

    var lowGlareEnabled by remember(activeCamera) { mutableStateOf(false) }
    var torchEnabled by remember(activeCamera) { mutableStateOf(false) }
    val lastManualFocusMs = remember { AtomicReference(0L) }

    DisposableEffect(lifecycleOwner, activeCamera) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_STOP) {
                torchEnabled = false
            }
        }
        lifecycleOwner.lifecycle.addObserver(observer)
        onDispose {
            lifecycleOwner.lifecycle.removeObserver(observer)
        }
    }

    LaunchedEffect(isPairing, pairingError) {
        isPairingRef.set(isPairing)
        if (!isPairing) {
            decodeLocked.set(false)
        }
    }

    val previewView = remember(context) {
        PreviewView(context).apply {
            implementationMode = PreviewView.ImplementationMode.COMPATIBLE
            scaleType = PreviewView.ScaleType.FILL_CENTER
            setOnTouchListener { v, event ->
                when (event.actionMasked) {
                    MotionEvent.ACTION_DOWN -> true
                    MotionEvent.ACTION_UP -> {
                        v.performClick()
                        val camera = activeCameraRef.get()
                        if (camera != null && !isPairingRef.get()) {
                            runCatching {
                                lastManualFocusMs.set(SystemClock.elapsedRealtime())
                                val point = meteringPointFactory.createPoint(event.x, event.y)
                                val action = FocusMeteringAction.Builder(
                                    point,
                                    FocusMeteringAction.FLAG_AF or FocusMeteringAction.FLAG_AE,
                                )
                                    .setAutoCancelDuration(2, TimeUnit.SECONDS)
                                    .build()
                                camera.cameraControl.startFocusAndMetering(action)
                            }
                        }
                        true
                    }
                    else -> false
                }
            }
        }
    }

    // Periodic center autofocus & auto-exposure metering to recover from monitor glare/defocus.
    LaunchedEffect(activeCamera, isPairing) {
        val camera = activeCamera ?: return@LaunchedEffect
        if (isPairing) return@LaunchedEffect
        while (true) {
            delay(2_500L)
            val sinceManualTap = SystemClock.elapsedRealtime() - lastManualFocusMs.get()
            if (sinceManualTap < 2_500L) continue
            if (previewView.width > 0 && previewView.height > 0) {
                runCatching {
                    val point = previewView.meteringPointFactory.createPoint(
                        previewView.width * 0.5f,
                        previewView.height * 0.5f,
                    )
                    val action = FocusMeteringAction.Builder(
                        point,
                        FocusMeteringAction.FLAG_AF or FocusMeteringAction.FLAG_AE,
                    )
                        .setAutoCancelDuration(2, TimeUnit.SECONDS)
                        .build()
                    camera.cameraControl.startFocusAndMetering(action)
                }
            }
        }
    }

    Box(modifier = modifier) {
        AndroidView(
            factory = { previewView },
            modifier = Modifier.fillMaxSize(),
        )

        val camera = activeCamera
        if (camera != null && !isPairing) {
            val exposureState = camera.cameraInfo.exposureState
            val exposureRange = exposureState.exposureCompensationRange
            val exposureStep = exposureState.exposureCompensationStep.toFloat()
            val canStepNegative = exposureState.isExposureCompensationSupported &&
                exposureRange.lower < 0 &&
                exposureRange.lower < exposureRange.upper &&
                exposureStep.isFinite() &&
                exposureStep > 0f
            val lowGlareIndex = if (canStepNegative) {
                (-1f / exposureStep).roundToInt().coerceIn(exposureRange.lower, exposureRange.upper)
            } else {
                0
            }
            val supportsLowGlare = canStepNegative && lowGlareIndex < 0
            val supportsTorch = camera.cameraInfo.hasFlashUnit()

            if (supportsLowGlare || supportsTorch) {
                Row(
                    modifier = Modifier
                        .align(Alignment.BottomCenter)
                        .padding(horizontal = PaceSpacing.Lg, vertical = PaceSpacing.Md),
                    horizontalArrangement = Arrangement.spacedBy(PaceSpacing.Xs),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    if (supportsLowGlare) {
                        ViewfinderControlPill(
                            label = "Low glare",
                            active = lowGlareEnabled,
                            onClick = {
                                val next = !lowGlareEnabled
                                val targetIndex = if (next) lowGlareIndex else 0
                                runCatching {
                                    camera.cameraControl.setExposureCompensationIndex(targetIndex)
                                }.onSuccess {
                                    haptics.segmentTick()
                                    lowGlareEnabled = next
                                }
                            },
                        )
                    }
                    if (supportsTorch) {
                        ViewfinderControlPill(
                            label = "Torch",
                            active = torchEnabled,
                            onClick = {
                                val next = !torchEnabled
                                runCatching {
                                    camera.cameraControl.enableTorch(next)
                                }.onSuccess {
                                    haptics.segmentTick()
                                    torchEnabled = next
                                }
                            },
                        )
                    }
                }
            }
        }
    }

    DisposableEffect(lifecycleOwner, previewView) {
        val analysisExecutor = Executors.newSingleThreadExecutor()
        val mainExecutor = ContextCompat.getMainExecutor(context)
        val cameraProviderFuture = ProcessCameraProvider.getInstance(context)
        val disposed = AtomicBoolean(false)
        var boundProvider: ProcessCameraProvider? = null
        var boundCamera: Camera? = null

        val qrReader = QrFrameDecoder.createReader()

        cameraProviderFuture.addListener(
            {
                if (disposed.get()) return@addListener
                try {
                    val provider = cameraProviderFuture.get()
                    if (disposed.get()) return@addListener

                    val selector = when {
                        provider.hasCamera(CameraSelector.DEFAULT_BACK_CAMERA) ->
                            CameraSelector.DEFAULT_BACK_CAMERA
                        provider.hasCamera(CameraSelector.DEFAULT_FRONT_CAMERA) ->
                            CameraSelector.DEFAULT_FRONT_CAMERA
                        else -> null
                    }

                    if (selector == null) {
                        currentOnCameraError("Camera unavailable. Switch to Enter code.")
                        return@addListener
                    }

                    val preview = Preview.Builder().build().also {
                        it.surfaceProvider = previewView.surfaceProvider
                    }

                    val resolutionSelector = ResolutionSelector.Builder()
                        .setResolutionStrategy(
                            ResolutionStrategy(
                                Size(1280, 720),
                                ResolutionStrategy.FALLBACK_RULE_CLOSEST_HIGHER_THEN_LOWER,
                            ),
                        )
                        .build()

                    val analysis = ImageAnalysis.Builder()
                        .setResolutionSelector(resolutionSelector)
                        .setBackpressureStrategy(ImageAnalysis.STRATEGY_KEEP_ONLY_LATEST)
                        .build()
                        .also { imageAnalysis ->
                            imageAnalysis.setAnalyzer(analysisExecutor) { imageProxy ->
                                try {
                                    if (
                                        disposed.get() ||
                                        isPairingRef.get() ||
                                        decodeLocked.get() ||
                                        imageProxy.format != ImageFormat.YUV_420_888
                                    ) {
                                        return@setAnalyzer
                                    }

                                    val yBytes = extractYPlaneBytes(imageProxy) ?: return@setAnalyzer
                                    val decoded = QrFrameDecoder.decode(
                                        yBytes = yBytes,
                                        width = imageProxy.width,
                                        height = imageProxy.height,
                                        reader = qrReader,
                                    )?.trim()

                                    if (
                                        decoded != null &&
                                        decoded.startsWith(PAIRING_QR_PREFIX, ignoreCase = true)
                                    ) {
                                        val now = SystemClock.elapsedRealtime()
                                        val previous = lastDecodedRef.get()
                                        val isDuplicateCooldown = previous != null &&
                                            previous.first == decoded &&
                                            (now - previous.second) < SAME_QR_DEBOUNCE_MS
                                        if (!isDuplicateCooldown && decodeLocked.compareAndSet(false, true)) {
                                            lastDecodedRef.set(decoded to now)
                                            mainExecutor.execute {
                                                if (!disposed.get()) {
                                                    currentOnQrDecoded(decoded)
                                                }
                                            }
                                        }
                                    }
                                } catch (_: Throwable) {
                                    // Drop malformed frame and continue scanning.
                                } finally {
                                    imageProxy.close()
                                }
                            }
                        }

                    provider.unbindAll()
                    boundCamera = provider.bindToLifecycle(lifecycleOwner, selector, preview, analysis)
                    boundProvider = provider
                    activeCamera = boundCamera
                } catch (_: Throwable) {
                    if (!disposed.get()) {
                        currentOnCameraError("Camera unavailable. Switch to Enter code.")
                    }
                }
            },
            mainExecutor,
        )

        onDispose {
            disposed.set(true)
            runCatching { boundCamera?.cameraControl?.enableTorch(false) }
            activeCamera = null
            activeCameraRef.set(null)
            runCatching { boundProvider?.unbindAll() }
            runCatching { analysisExecutor.shutdown() }
        }
    }
}

@Composable
private fun ViewfinderControlPill(
    label: String,
    active: Boolean,
    onClick: () -> Unit,
    modifier: Modifier = Modifier,
) {
    val inkColor = if (active) PaceColors.Accent else PaceColors.Ink
    val borderColor = if (active) PaceColors.Accent else PaceColors.HairlineStrong
    PressScaleButton(
        onClick = onClick,
        containerColor = PaceColors.Canvas.copy(alpha = 0.82f),
        contentColor = inkColor,
        borderColor = borderColor,
        shape = RoundedCornerShape(PaceRadius.Full),
        minHeight = 48.dp,
        contentPadding = PaddingValues(horizontal = PaceSpacing.Md),
        modifier = modifier,
    ) {
        Text(
            text = label,
            style = PaceTypography.label,
            color = inkColor,
        )
    }
}

@Composable
private fun ViewfinderCornerBrackets(
    color: Color,
    modifier: Modifier = Modifier,
) {
    Canvas(modifier = modifier) {
        val arm = 24.dp.toPx()
        val stroke = 2.dp.toPx()
        val half = stroke * 0.5f
        val w = size.width
        val h = size.height

        // Top-left
        drawLine(color, Offset(half, half), Offset(arm, half), stroke, StrokeCap.Round)
        drawLine(color, Offset(half, half), Offset(half, arm), stroke, StrokeCap.Round)

        // Top-right
        drawLine(color, Offset(w - arm, half), Offset(w - half, half), stroke, StrokeCap.Round)
        drawLine(color, Offset(w - half, half), Offset(w - half, arm), stroke, StrokeCap.Round)

        // Bottom-left
        drawLine(color, Offset(half, h - arm), Offset(half, h - half), stroke, StrokeCap.Round)
        drawLine(color, Offset(half, h - half), Offset(arm, h - half), stroke, StrokeCap.Round)

        // Bottom-right
        drawLine(color, Offset(w - arm, h - half), Offset(w - half, h - half), stroke, StrokeCap.Round)
        drawLine(color, Offset(w - half, h - arm), Offset(w - half, h - half), stroke, StrokeCap.Round)
    }
}

@Composable
private fun PairTextInput(
    value: String,
    onValueChange: (String) -> Unit,
    placeholder: String,
    imeAction: ImeAction,
    capitalization: KeyboardCapitalization,
    enabled: Boolean,
    onDone: () -> Unit,
    modifier: Modifier = Modifier,
) {
    var focused by remember { mutableStateOf(false) }
    val shape = RoundedCornerShape(PaceRadius.Control)
    val borderColor = if (focused) PaceColors.InkSecondary else PaceColors.InputBorder

    Box(
        modifier = modifier
            .fillMaxWidth()
            .defaultMinSize(minHeight = 48.dp)
            .clip(shape)
            .background(PaceColors.Deep)
            .border(1.dp, borderColor, shape)
            .padding(horizontal = PaceSpacing.Sm, vertical = PaceSpacing.Sm),
        contentAlignment = Alignment.CenterStart,
    ) {
        BasicTextField(
            value = value,
            onValueChange = onValueChange,
            enabled = enabled,
            singleLine = true,
            textStyle = PaceTypography.monoBody.copy(color = PaceColors.Ink),
            cursorBrush = SolidColor(PaceColors.Accent),
            keyboardOptions = KeyboardOptions(
                capitalization = capitalization,
                autoCorrectEnabled = false,
                imeAction = imeAction,
            ),
            keyboardActions = KeyboardActions(onDone = { onDone() }),
            modifier = Modifier
                .fillMaxWidth()
                .onFocusChanged { focused = it.isFocused },
            decorationBox = { innerTextField ->
                if (value.isEmpty()) {
                    Text(
                        text = placeholder,
                        style = PaceTypography.monoBody,
                        color = PaceColors.InkMuted,
                    )
                }
                innerTextField()
            },
        )
    }
}

private fun extractYPlaneBytes(imageProxy: ImageProxy): ByteArray? {
    val width = imageProxy.width
    val height = imageProxy.height
    if (width <= 0 || height <= 0 || imageProxy.planes.isEmpty()) return null

    val yPlane = imageProxy.planes[0]
    val buffer = yPlane.buffer
    val rowStride = yPlane.rowStride
    val pixelStride = yPlane.pixelStride
    val output = ByteArray(width * height)

    buffer.rewind()
    if (pixelStride == 1 && rowStride == width) {
        val toCopy = minOf(output.size, buffer.remaining())
        buffer.get(output, 0, toCopy)
        return output
    }

    val rowBuffer = ByteArray(rowStride)
    val limit = buffer.limit()
    for (row in 0 until height) {
        val rowStart = row * rowStride
        if (rowStart >= limit) break
        buffer.position(rowStart)
        val remaining = limit - rowStart
        val copyLen = minOf(rowStride, remaining)
        buffer.get(rowBuffer, 0, copyLen)
        val dstOffset = row * width
        if (pixelStride == 1) {
            val cols = minOf(width, copyLen)
            System.arraycopy(rowBuffer, 0, output, dstOffset, cols)
        } else {
            for (col in 0 until width) {
                val srcIdx = col * pixelStride
                if (srcIdx < copyLen) {
                    output[dstOffset + col] = rowBuffer[srcIdx]
                }
            }
        }
    }
    return output
}
