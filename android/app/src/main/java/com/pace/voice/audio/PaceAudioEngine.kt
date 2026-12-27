package com.pace.voice.audio

import android.Manifest
import android.annotation.SuppressLint
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.PackageManager
import android.media.AudioAttributes
import android.media.AudioDeviceCallback
import android.media.AudioDeviceInfo
import android.media.AudioFocusRequest
import android.media.AudioFormat
import android.media.AudioManager
import android.media.AudioRecord
import android.media.AudioTrack
import android.media.MediaRecorder
import android.media.audiofx.AcousticEchoCanceler
import android.media.audiofx.AutomaticGainControl
import android.media.audiofx.NoiseSuppressor
import android.os.Build
import android.os.Process
import android.os.SystemClock
import android.util.Log
import androidx.annotation.RequiresApi
import androidx.core.content.ContextCompat
import com.pace.voice.data.AudioRoute
import com.pace.voice.data.PaceClientGateway
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicLong
import kotlin.math.log10
import kotlin.math.sqrt
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow

/**
 * Full-duplex hands-free walking audio engine backed by Android [AudioRecord] and [AudioTrack].
 *
 * Streams 20 ms mono PCM16 capture frames (48 kHz preferred, 16 kHz fallback) into
 * [PaceClientGateway.pushCapturePcm16] and renders 24 kHz mono PCM16 downlink audio from
 * [PaceClientGateway.pollPlaybackPcm16], while managing Bluetooth/wired/earpiece/speaker
 * communication routing across Android API 26–36 and publishing live RMS dB levels for the
 * acoustic tape UI.
 */
class PaceAudioEngine(context: Context) {

    private val appContext: Context = context.applicationContext
    private val audioManager: AudioManager =
        appContext.getSystemService(Context.AUDIO_SERVICE) as AudioManager

    private val lifecycleLock = Any()
    private val stateLock = Any()
    private val running = AtomicBoolean(false)
    private val muted = AtomicBoolean(false)
    private val speakerphoneFallback = AtomicBoolean(false)
    private val audioFocusPaused = AtomicBoolean(false)

    private val _audioRoute = MutableStateFlow(AudioRoute.PHONE)
    val audioRoute: StateFlow<AudioRoute> = _audioRoute.asStateFlow()

    private val _uplinkLevelDb = MutableStateFlow(QUIET_FLOOR_DB)
    val uplinkLevelDb: StateFlow<Float> = _uplinkLevelDb.asStateFlow()

    private val _downlinkLevelDb = MutableStateFlow(QUIET_FLOOR_DB)
    val downlinkLevelDb: StateFlow<Float> = _downlinkLevelDb.asStateFlow()

    private val _isDownlinkActive = MutableStateFlow(false)
    val isDownlinkActive: StateFlow<Boolean> = _isDownlinkActive.asStateFlow()

    private val _captureLevelDb = MutableStateFlow(QUIET_FLOOR_DB)
    val captureLevelDb: StateFlow<Float> = _captureLevelDb.asStateFlow()

    private val _isRunning = MutableStateFlow(false)
    val isRunning: StateFlow<Boolean> = _isRunning.asStateFlow()

    private val _hardwareAecActive = MutableStateFlow(false)
    val hardwareAecActive: StateFlow<Boolean> = _hardwareAecActive.asStateFlow()

    private val _hardwareAgcActive = MutableStateFlow(false)
    val hardwareAgcActive: StateFlow<Boolean> = _hardwareAgcActive.asStateFlow()

    private val _hardwareNsActive = MutableStateFlow(false)
    val hardwareNsActive: StateFlow<Boolean> = _hardwareNsActive.asStateFlow()

    private val _isAudioFocusPaused = MutableStateFlow(false)
    val isAudioFocusPaused: StateFlow<Boolean> = _isAudioFocusPaused.asStateFlow()

    @Volatile
    var activeSampleRateHz: Int = PREFERRED_SAMPLE_RATE_HZ
        private set

    private var activeGateway: PaceClientGateway? = null
    private var audioRecord: AudioRecord? = null
    private var audioTrack: AudioTrack? = null
    private var captureThread: Thread? = null
    private var playbackThread: Thread? = null
    private var hardwareAec: AcousticEchoCanceler? = null
    private var hardwareNs: NoiseSuppressor? = null
    private var hardwareAgc: AutomaticGainControl? = null

    private var audioFocusRequest: AudioFocusRequest? = null
    private val audioFocusGeneration = AtomicLong(0L)
    private var previousAudioMode: Int? = null
    private var deviceCallbackRegistered = false
    private var legacyReceiverRegistered = false
    private var scoRequested = false
    private var scoErrorOccurred = false

    private val deviceCallback = object : AudioDeviceCallback() {
        override fun onAudioDevicesAdded(addedDevices: Array<out AudioDeviceInfo>) {
            synchronized(stateLock) {
                if (addedDevices.any { it.type == AudioDeviceInfo.TYPE_BLUETOOTH_SCO }) {
                    scoErrorOccurred = false
                }
            }
            refreshRoute()
        }

        override fun onAudioDevicesRemoved(removedDevices: Array<out AudioDeviceInfo>) {
            synchronized(stateLock) {
                if (removedDevices.any { it.type == AudioDeviceInfo.TYPE_BLUETOOTH_SCO }) {
                    scoErrorOccurred = false
                }
            }
            refreshRoute()
        }
    }

    private val legacyRouteReceiver = object : BroadcastReceiver() {
        @Suppress("DEPRECATION")
        override fun onReceive(context: Context?, intent: Intent?) {
            val action = intent?.action ?: return
            val isSticky = isInitialStickyBroadcast
            synchronized(stateLock) {
                if (!running.get()) return
                when (action) {
                    AudioManager.ACTION_SCO_AUDIO_STATE_UPDATED -> {
                        val state = intent.getIntExtra(
                            AudioManager.EXTRA_SCO_AUDIO_STATE,
                            AudioManager.SCO_AUDIO_STATE_ERROR,
                        )
                        when (state) {
                            AudioManager.SCO_AUDIO_STATE_CONNECTED -> {
                                scoErrorOccurred = false
                                _audioRoute.value = AudioRoute.BUDS
                            }
                            AudioManager.SCO_AUDIO_STATE_DISCONNECTED -> {
                                if (isSticky) {
                                    return
                                }
                                if (scoRequested) {
                                    scoRequested = false
                                    runCatching { audioManager.isBluetoothScoOn = false }
                                    applyRouteLegacy(allowScoRetry = false)
                                }
                            }
                            AudioManager.SCO_AUDIO_STATE_ERROR -> {
                                Log.w(TAG, "Bluetooth SCO audio state error; falling back from SCO")
                                scoRequested = false
                                scoErrorOccurred = true
                                runCatching { audioManager.isBluetoothScoOn = false }
                                runCatching { audioManager.stopBluetoothSco() }
                                applyRouteLegacy(allowScoRetry = false)
                            }
                        }
                    }
                    AudioManager.ACTION_HEADSET_PLUG -> {
                        applyPreferredRouteLocked()
                    }
                }
            }
        }
    }

    init {
        _audioRoute.value = detectPassiveRoute()
    }

    /**
     * Toggles uplink capture mute. When muted, route observation and downlink playback continue
     * running, capture PCM is not pushed to the gateway, and uplink dB drops to the quiet floor.
     */
    fun setMuted(muted: Boolean) {
        this.muted.set(muted)
        if (muted) {
            _uplinkLevelDb.value = QUIET_FLOOR_DB
            publishCombinedLevel()
        }
    }

    /**
     * Configures whether audio falls back to the built-in speakerphone instead of the earpiece
     * when no Bluetooth or wired headset is connected.
     */
    fun setSpeakerphoneFallback(enabled: Boolean) {
        val changed = speakerphoneFallback.getAndSet(enabled) != enabled
        if (changed) {
            refreshRoute()
        }
    }

    /**
     * Attempts to re-acquire audio focus if a running walk session was paused by
     * `AUDIOFOCUS_LOSS` (for example after returning from another media app).
     */
    fun tryReacquireAudioFocus() {
        val shouldRefresh = synchronized(stateLock) {
            if (!running.get() || !audioFocusPaused.get()) {
                return
            }
            val request = audioFocusRequest ?: run {
                requestAudioFocusLocked()
                audioFocusRequest
            } ?: return
            val result = runCatching { audioManager.requestAudioFocus(request) }
                .getOrDefault(AudioManager.AUDIOFOCUS_REQUEST_FAILED)
            if (result == AudioManager.AUDIOFOCUS_REQUEST_GRANTED) {
                audioFocusPaused.set(false)
                _isAudioFocusPaused.value = false
                true
            } else {
                false
            }
        }
        if (shouldRefresh) {
            refreshRoute()
        }
    }

    /**
     * Re-evaluates connected audio devices and applies the preferred communication route if active.
     */
    fun refreshRoute() {
        synchronized(stateLock) {
            if (running.get()) {
                applyPreferredRouteLocked()
            } else {
                _audioRoute.value = detectPassiveRoute()
            }
        }
    }

    /**
     * Starts full-duplex audio capture and playback against [gateway].
     *
     * Idempotent when already running with the same [gateway]. Restarts cleanly if a different
     * [gateway] is supplied. Returns without starting if `RECORD_AUDIO` permission is missing.
     */
    fun start(gateway: PaceClientGateway) {
        synchronized(lifecycleLock) {
            val alreadyRunningSame = synchronized(stateLock) {
                running.get() && activeGateway === gateway
            }
            if (alreadyRunningSame) {
                return
            }

            val hasLeftoverResources = synchronized(stateLock) {
                running.get() ||
                    audioRecord != null ||
                    audioTrack != null ||
                    captureThread != null ||
                    playbackThread != null ||
                    hardwareAec != null ||
                    hardwareNs != null ||
                    hardwareAgc != null ||
                    previousAudioMode != null ||
                    audioFocusRequest != null
            }
            if (hasLeftoverResources) {
                stopLocked()
            }

            if (!hasRecordAudioPermission()) {
                Log.w(TAG, "Cannot start PaceAudioEngine: RECORD_AUDIO permission not granted")
                _isRunning.value = false
                return
            }

            synchronized(stateLock) {
                configureAudioSessionLocked()
            }

            val initializedRecord = createAudioRecord()
            if (initializedRecord == null) {
                Log.e(TAG, "Failed to initialize AudioRecord at 48 kHz and 16 kHz")
                synchronized(stateLock) {
                    teardownAudioSessionLocked()
                }
                _isRunning.value = false
                return
            }
            val (record, sampleRateHz) = initializedRecord

            val track = createAudioTrack()
            if (track == null) {
                Log.e(TAG, "Failed to initialize AudioTrack at $PLAYBACK_SAMPLE_RATE_HZ Hz")
                runCatching { record.release() }
                synchronized(stateLock) {
                    teardownAudioSessionLocked()
                }
                _isRunning.value = false
                return
            }

            val capThread = Thread(
                { runCaptureLoop(record, sampleRateHz, gateway) },
                "pace-audio-capture",
            ).apply {
                isDaemon = true
            }
            val playThread = Thread(
                { runPlaybackLoop(track, gateway) },
                "pace-audio-playback",
            ).apply {
                isDaemon = true
            }

            val (hwAec, hwAgc, hwNs) = synchronized(stateLock) {
                activeGateway = gateway
                activeSampleRateHz = sampleRateHz
                audioRecord = record
                audioTrack = track
                captureThread = capThread
                playbackThread = playThread
                attachAudioEffectsLocked(record.audioSessionId)
                running.set(true)
                _isRunning.value = true
                Triple(_hardwareAecActive.value, _hardwareAgcActive.value, _hardwareNsActive.value)
            }

            runCatching {
                gateway.setHardwareDspActive(
                    aecActive = hwAec,
                    agcActive = hwAgc,
                    nsActive = hwNs,
                )
            }.onFailure { err ->
                Log.w(TAG, "Failed to sync hardware DSP state with core: ${err.message}")
            }

            capThread.start()
            playThread.start()
        }
    }

    /**
     * Stops capture and playback threads, releases hardware audio resources, unregisters route
     * observers, clears communication device / SCO, restores audio mode, and abandons audio focus.
     */
    fun stop() {
        synchronized(lifecycleLock) {
            stopLocked()
        }
    }

    private fun stopLocked() {
        val record: AudioRecord?
        val track: AudioTrack?
        val capThread: Thread?
        val playThread: Thread?
        val previousGateway: PaceClientGateway?
        val wasActive: Boolean

        synchronized(stateLock) {
            wasActive = running.getAndSet(false) ||
                audioRecord != null ||
                audioTrack != null ||
                hardwareAec != null ||
                hardwareNs != null ||
                hardwareAgc != null ||
                previousAudioMode != null ||
                audioFocusRequest != null

            _isRunning.value = false

            record = audioRecord
            track = audioTrack
            capThread = captureThread
            playThread = playbackThread
            previousGateway = activeGateway

            audioRecord = null
            audioTrack = null
            captureThread = null
            playbackThread = null
            activeGateway = null

            // Unblock any blocking AudioRecord.read / AudioTrack.write calls while
            // coordinated with startRecording() / play() checks on the worker threads.
            if (record != null) {
                runCatching {
                    if (record.recordingState == AudioRecord.RECORDSTATE_RECORDING) {
                        record.stop()
                    }
                }
            }
            if (track != null) {
                runCatching {
                    when (track.playState) {
                        AudioTrack.PLAYSTATE_PLAYING -> {
                            track.pause()
                            track.flush()
                            track.stop()
                        }
                        AudioTrack.PLAYSTATE_PAUSED -> {
                            track.flush()
                            track.stop()
                        }
                    }
                }
            }
        }

        capThread?.interrupt()
        playThread?.interrupt()

        joinThreadQuietly(capThread, THREAD_JOIN_TIMEOUT_MS)
        joinThreadQuietly(playThread, THREAD_JOIN_TIMEOUT_MS)

        synchronized(stateLock) {
            releaseAudioEffectsLocked()
        }
        runCatching {
            previousGateway?.setHardwareDspActive(
                aecActive = false,
                agcActive = false,
                nsActive = false,
            )
        }

        if (record != null) {
            runCatching { record.release() }
        }
        if (track != null) {
            runCatching { track.release() }
        }

        _uplinkLevelDb.value = QUIET_FLOOR_DB
        _downlinkLevelDb.value = QUIET_FLOOR_DB
        _isDownlinkActive.value = false
        _captureLevelDb.value = QUIET_FLOOR_DB

        synchronized(stateLock) {
            if (wasActive) {
                teardownAudioSessionLocked()
            }
            audioFocusPaused.set(false)
            _isAudioFocusPaused.value = false
        }
    }

    private fun handleLoopFailure(
        failedGateway: PaceClientGateway,
        failedRecord: AudioRecord?,
        failedTrack: AudioTrack?,
    ) {
        val recordToStop: AudioRecord?
        val trackToStop: AudioTrack?
        val capThreadToInterrupt: Thread?
        val playThreadToInterrupt: Thread?
        val expectedRecord: AudioRecord?
        val expectedTrack: AudioTrack?

        synchronized(stateLock) {
            val matchesActive = activeGateway === failedGateway ||
                (failedRecord != null && audioRecord === failedRecord) ||
                (failedTrack != null && audioTrack === failedTrack)
            if (!running.get() || !matchesActive) return

            running.set(false)
            _isRunning.value = false
            activeGateway = null

            recordToStop = audioRecord
            trackToStop = audioTrack
            expectedRecord = audioRecord
            expectedTrack = audioTrack
            capThreadToInterrupt = captureThread
            playThreadToInterrupt = playbackThread
        }

        if (recordToStop != null) {
            runCatching {
                if (recordToStop.recordingState == AudioRecord.RECORDSTATE_RECORDING) {
                    recordToStop.stop()
                }
            }
        }
        if (trackToStop != null) {
            runCatching {
                when (trackToStop.playState) {
                    AudioTrack.PLAYSTATE_PLAYING -> {
                        trackToStop.pause()
                        trackToStop.flush()
                        trackToStop.stop()
                    }
                    AudioTrack.PLAYSTATE_PAUSED -> {
                        trackToStop.flush()
                        trackToStop.stop()
                    }
                }
            }
        }

        val current = Thread.currentThread()
        if (capThreadToInterrupt != null && capThreadToInterrupt !== current) {
            capThreadToInterrupt.interrupt()
        }
        if (playThreadToInterrupt != null && playThreadToInterrupt !== current) {
            playThreadToInterrupt.interrupt()
        }

        _uplinkLevelDb.value = QUIET_FLOOR_DB
        _downlinkLevelDb.value = QUIET_FLOOR_DB
        _isDownlinkActive.value = false
        _captureLevelDb.value = QUIET_FLOOR_DB

        Thread(
            {
                synchronized(lifecycleLock) {
                    val shouldCleanup = synchronized(stateLock) {
                        !running.get() &&
                            ((expectedRecord != null && audioRecord === expectedRecord) ||
                                (expectedTrack != null && audioTrack === expectedTrack))
                    }
                    if (shouldCleanup) {
                        stopLocked()
                    }
                }
            },
            "pace-audio-cleanup",
        ).apply {
            isDaemon = true
            start()
        }
    }

    @SuppressLint("MissingPermission")
    private fun createAudioRecord(): Pair<AudioRecord, Int>? {
        if (!hasRecordAudioPermission()) return null

        for (sampleRate in intArrayOf(PREFERRED_SAMPLE_RATE_HZ, FALLBACK_SAMPLE_RATE_HZ)) {
            val minBufferBytes = AudioRecord.getMinBufferSize(
                sampleRate,
                AudioFormat.CHANNEL_IN_MONO,
                AudioFormat.ENCODING_PCM_16BIT,
            )
            if (minBufferBytes <= 0) {
                Log.w(TAG, "AudioRecord.getMinBufferSize failed ($minBufferBytes) for $sampleRate Hz")
                continue
            }

            val frameBytes = (sampleRate / FRAMES_PER_SECOND) * Short.SIZE_BYTES
            val bufferBytes = maxOf(minBufferBytes * 2, frameBytes * 4)

            val candidate = runCatching {
                AudioRecord(
                    MediaRecorder.AudioSource.VOICE_COMMUNICATION,
                    sampleRate,
                    AudioFormat.CHANNEL_IN_MONO,
                    AudioFormat.ENCODING_PCM_16BIT,
                    bufferBytes,
                )
            }.onFailure { err ->
                Log.w(TAG, "AudioRecord creation threw for $sampleRate Hz: ${err.message}")
            }.getOrNull() ?: continue

            if (candidate.state == AudioRecord.STATE_INITIALIZED) {
                return candidate to sampleRate
            }

            Log.w(TAG, "AudioRecord not initialized for $sampleRate Hz (state=${candidate.state})")
            runCatching { candidate.release() }
        }

        return null
    }

    private fun createAudioTrack(): AudioTrack? {
        val minBufferBytes = AudioTrack.getMinBufferSize(
            PLAYBACK_SAMPLE_RATE_HZ,
            AudioFormat.CHANNEL_OUT_MONO,
            AudioFormat.ENCODING_PCM_16BIT,
        )
        if (minBufferBytes <= 0) {
            Log.e(TAG, "AudioTrack.getMinBufferSize failed ($minBufferBytes)")
            return null
        }

        val frameBytes = PLAYBACK_FRAME_SAMPLES * Short.SIZE_BYTES
        val bufferBytes = maxOf(minBufferBytes * 2, frameBytes * 4)

        val attributes = AudioAttributes.Builder()
            .setUsage(AudioAttributes.USAGE_VOICE_COMMUNICATION)
            .setContentType(AudioAttributes.CONTENT_TYPE_SPEECH)
            .build()
        val format = AudioFormat.Builder()
            .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
            .setSampleRate(PLAYBACK_SAMPLE_RATE_HZ)
            .setChannelMask(AudioFormat.CHANNEL_OUT_MONO)
            .build()

        val performanceModes = intArrayOf(
            AudioTrack.PERFORMANCE_MODE_LOW_LATENCY,
            AudioTrack.PERFORMANCE_MODE_NONE,
        )

        for (perfMode in performanceModes) {
            val candidate = runCatching {
                AudioTrack.Builder()
                    .setAudioAttributes(attributes)
                    .setAudioFormat(format)
                    .setBufferSizeInBytes(bufferBytes)
                    .setTransferMode(AudioTrack.MODE_STREAM)
                    .setPerformanceMode(perfMode)
                    .build()
            }.onFailure { err ->
                Log.w(TAG, "AudioTrack build failed (perfMode=$perfMode): ${err.message}")
            }.getOrNull() ?: continue

            if (candidate.state == AudioTrack.STATE_INITIALIZED) {
                return candidate
            }

            runCatching { candidate.release() }
        }

        return null
    }

    private fun runCaptureLoop(
        record: AudioRecord,
        sampleRateHz: Int,
        gateway: PaceClientGateway,
    ) {
        runCatching { Process.setThreadPriority(Process.THREAD_PRIORITY_URGENT_AUDIO) }

        val frameSamples = sampleRateHz / FRAMES_PER_SECOND
        val pcmBuffer = ShortArray(frameSamples)
        val frameView: List<Short> = pcmBuffer.asList()
        var capturePushFailing = false
        var lastCapturePushErrorLogMs = 0L

        val started = synchronized(stateLock) {
            if (!running.get() || audioRecord !== record) {
                return
            }
            try {
                record.startRecording()
                true
            } catch (err: IllegalStateException) {
                Log.e(TAG, "AudioRecord.startRecording failed: ${err.message}")
                false
            }
        }
        if (!started) {
            handleLoopFailure(gateway, failedRecord = record, failedTrack = null)
            return
        }

        while (running.get() && !Thread.currentThread().isInterrupted) {
            var offset = 0
            var readFailed = false

            while (offset < frameSamples && running.get() && !Thread.currentThread().isInterrupted) {
                val read = record.read(
                    pcmBuffer,
                    offset,
                    frameSamples - offset,
                    AudioRecord.READ_BLOCKING,
                )
                when {
                    read > 0 -> offset += read
                    read == 0 -> sleepQuietly(5L)
                    else -> {
                        if (running.get()) {
                            Log.w(TAG, "AudioRecord.read error=$read")
                        }
                        readFailed = true
                        if (read == AudioRecord.ERROR_DEAD_OBJECT) {
                            handleLoopFailure(gateway, failedRecord = record, failedTrack = null)
                            return
                        }
                        sleepQuietly(20L)
                        break
                    }
                }
            }

            if (readFailed || offset < frameSamples || !running.get()) {
                continue
            }

            if (muted.get() || audioFocusPaused.get()) {
                _uplinkLevelDb.value = QUIET_FLOOR_DB
                publishCombinedLevel()
            } else {
                val db = computeRmsDb(pcmBuffer, frameSamples)
                _uplinkLevelDb.value = db
                publishCombinedLevel()
                val pushResult = runCatching {
                    gateway.pushCapturePcm16(sampleRateHz, frameView)
                }
                if (pushResult.isSuccess) {
                    if (capturePushFailing) {
                        capturePushFailing = false
                        Log.d(TAG, "pushCapturePcm16 recovered")
                    }
                } else if (running.get()) {
                    val nowMs = SystemClock.elapsedRealtime()
                    if (!capturePushFailing || nowMs - lastCapturePushErrorLogMs >= CAPTURE_PUSH_ERROR_LOG_INTERVAL_MS) {
                        capturePushFailing = true
                        lastCapturePushErrorLogMs = nowMs
                        Log.d(TAG, "pushCapturePcm16 skipped: ${pushResult.exceptionOrNull()?.message}")
                    }
                }
            }
        }
    }

    private fun runPlaybackLoop(
        track: AudioTrack,
        gateway: PaceClientGateway,
    ) {
        runCatching { Process.setThreadPriority(Process.THREAD_PRIORITY_URGENT_AUDIO) }

        var writeBuffer = ShortArray(PLAYBACK_FRAME_SAMPLES * 2)
        var lastDelayUpdateMs = 0L
        var lastDownlinkAudioMs = 0L

        val (initialPlaying, startOk) = synchronized(stateLock) {
            if (!running.get() || audioTrack !== track) {
                return
            }
            if (audioFocusPaused.get()) {
                false to true
            } else {
                try {
                    track.play()
                    true to true
                } catch (err: IllegalStateException) {
                    Log.e(TAG, "AudioTrack.play failed: ${err.message}")
                    false to false
                }
            }
        }
        if (!startOk) {
            handleLoopFailure(gateway, failedRecord = null, failedTrack = track)
            return
        }

        var trackPlaying = initialPlaying
        var lastNonSilentMs = SystemClock.elapsedRealtime()

        while (running.get() && !Thread.currentThread().isInterrupted) {
            if (audioFocusPaused.get()) {
                _downlinkLevelDb.value = QUIET_FLOOR_DB
                _isDownlinkActive.value = false
                publishCombinedLevel()
                if (trackPlaying) {
                    synchronized(stateLock) {
                        if (audioTrack === track) {
                            runCatching {
                                if (track.playState == AudioTrack.PLAYSTATE_PLAYING) {
                                    track.pause()
                                    track.flush()
                                }
                            }
                        }
                    }
                    trackPlaying = false
                }
                sleepQuietly(IDLE_PLAYBACK_POLL_SLEEP_MS)
                continue
            }

            if (trackPlaying &&
                runCatching { track.playState != AudioTrack.PLAYSTATE_PLAYING }.getOrDefault(false)
            ) {
                trackPlaying = false
            }

            val nowMs = SystemClock.elapsedRealtime()
            if (trackPlaying && nowMs - lastDelayUpdateMs >= STREAM_DELAY_UPDATE_INTERVAL_MS) {
                lastDelayUpdateMs = nowMs
                val estimatedDelayMs = estimateStreamDelayMs(track, _audioRoute.value)
                runCatching { gateway.setStreamDelayMs(estimatedDelayMs) }
            }

            val samples = runCatching { gateway.pollPlaybackPcm16() }.getOrElse { emptyList() }
            if (samples.isEmpty()) {
                if (_isDownlinkActive.value && (nowMs - lastDownlinkAudioMs >= DOWNLINK_IDLE_DECAY_MS)) {
                    _isDownlinkActive.value = false
                    _downlinkLevelDb.value = QUIET_FLOOR_DB
                    publishCombinedLevel()
                }
                if (trackPlaying && (nowMs - lastNonSilentMs >= PLAYBACK_IDLE_PAUSE_MS)) {
                    synchronized(stateLock) {
                        if (audioTrack === track) {
                            runCatching {
                                if (track.playState == AudioTrack.PLAYSTATE_PLAYING) {
                                    track.pause()
                                    track.flush()
                                }
                            }
                        }
                    }
                    trackPlaying = false
                }
                sleepQuietly(if (trackPlaying) EMPTY_PLAYBACK_POLL_SLEEP_MS else IDLE_PLAYBACK_POLL_SLEEP_MS)
                continue
            }

            val count = samples.size
            if (writeBuffer.size < count) {
                writeBuffer = ShortArray(count)
            }
            for (i in 0 until count) {
                writeBuffer[i] = samples[i]
            }

            val db = computeRmsDb(writeBuffer, count)
            if (db > DOWNLINK_ACTIVE_THRESHOLD_DB) {
                lastDownlinkAudioMs = nowMs
                lastNonSilentMs = nowMs
                _downlinkLevelDb.value = db
                _isDownlinkActive.value = true
                publishCombinedLevel()
                if (!trackPlaying) {
                    val resumed = synchronized(stateLock) {
                        if (!running.get() || audioTrack !== track || audioFocusPaused.get()) {
                            null
                        } else {
                            runCatching {
                                track.play()
                                true
                            }.onFailure { err ->
                                Log.e(TAG, "AudioTrack.play resume failed: ${err.message}")
                            }.getOrDefault(false)
                        }
                    }
                    when (resumed) {
                        null -> continue
                        false -> {
                            handleLoopFailure(gateway, failedRecord = null, failedTrack = track)
                            return
                        }
                        true -> trackPlaying = true
                    }
                }
            } else {
                if (_isDownlinkActive.value && (nowMs - lastDownlinkAudioMs >= DOWNLINK_IDLE_DECAY_MS)) {
                    _isDownlinkActive.value = false
                    _downlinkLevelDb.value = QUIET_FLOOR_DB
                } else {
                    _downlinkLevelDb.value = db
                }
                publishCombinedLevel()
                if (trackPlaying && (nowMs - lastNonSilentMs >= PLAYBACK_IDLE_PAUSE_MS)) {
                    synchronized(stateLock) {
                        if (audioTrack === track) {
                            runCatching {
                                if (track.playState == AudioTrack.PLAYSTATE_PLAYING) {
                                    track.pause()
                                    track.flush()
                                }
                            }
                        }
                    }
                    trackPlaying = false
                }
                if (!trackPlaying) {
                    sleepQuietly(IDLE_PLAYBACK_POLL_SLEEP_MS)
                    continue
                }
            }

            var written = 0
            while (
                written < count &&
                running.get() &&
                !audioFocusPaused.get() &&
                !Thread.currentThread().isInterrupted
            ) {
                val result = track.write(
                    writeBuffer,
                    written,
                    count - written,
                    AudioTrack.WRITE_BLOCKING,
                )
                when {
                    result > 0 -> written += result
                    result == 0 -> sleepQuietly(5L)
                    else -> {
                        if (running.get()) {
                            Log.w(TAG, "AudioTrack.write error=$result")
                        }
                        if (result == AudioTrack.ERROR_DEAD_OBJECT) {
                            handleLoopFailure(gateway, failedRecord = null, failedTrack = track)
                            return
                        }
                        sleepQuietly(20L)
                        break
                    }
                }
            }
        }
    }

    private fun publishCombinedLevel() {
        val focusPaused = audioFocusPaused.get()
        val downlinkActive = !focusPaused && _isDownlinkActive.value
        val downlinkDb = if (focusPaused) QUIET_FLOOR_DB else _downlinkLevelDb.value
        val uplinkDb = if (muted.get() || focusPaused) QUIET_FLOOR_DB else _uplinkLevelDb.value
        _captureLevelDb.value = if (downlinkActive) {
            maxOf(uplinkDb, downlinkDb)
        } else {
            uplinkDb
        }
    }

    private fun attachAudioEffectsLocked(audioSessionId: Int) {
        releaseAudioEffectsLocked()

        val aecAvailable = runCatching { AcousticEchoCanceler.isAvailable() }.getOrDefault(false)
        if (aecAvailable) {
            val aec = runCatching { AcousticEchoCanceler.create(audioSessionId) }
                .onFailure { err -> Log.w(TAG, "AcousticEchoCanceler.create failed: ${err.message}") }
                .getOrNull()
            if (aec != null) {
                runCatching { aec.enabled = true }
                    .onFailure { err -> Log.w(TAG, "AcousticEchoCanceler.enabled failed: ${err.message}") }
                hardwareAec = aec
                _hardwareAecActive.value = runCatching { aec.enabled }.getOrDefault(false)
            }
        }

        // Explicitly disable legacy platform AutomaticGainControl so sonora AGC2 is the single
        // gain controller (never double-stacked). Read back actual state in case a vendor HAL
        // refuses disabling so sonora can yield instead of stacking.
        val agcAvailable = runCatching { AutomaticGainControl.isAvailable() }.getOrDefault(false)
        if (agcAvailable) {
            val agc = runCatching { AutomaticGainControl.create(audioSessionId) }
                .onFailure { err -> Log.w(TAG, "AutomaticGainControl.create failed: ${err.message}") }
                .getOrNull()
            if (agc != null) {
                runCatching { agc.enabled = false }
                    .onFailure { err -> Log.w(TAG, "AutomaticGainControl.enabled failed: ${err.message}") }
                hardwareAgc = agc
                _hardwareAgcActive.value = runCatching { agc.enabled }.getOrDefault(false)
            }
        }

        // Explicitly disable platform NoiseSuppressor in both Host GTCRN and Client NS modes so
        // sonora WebRTC High NS owns Client NS (in canonical HPF -> AEC -> NS -> AGC2 order) and
        // Host GTCRN owns Host NS without double-denoising. Read back actual state in case a
        // vendor HAL forces it on so core can yield and signal the host to bypass GTCRN.
        val nsAvailable = runCatching { NoiseSuppressor.isAvailable() }.getOrDefault(false)
        if (nsAvailable) {
            val ns = runCatching { NoiseSuppressor.create(audioSessionId) }
                .onFailure { err -> Log.w(TAG, "NoiseSuppressor.create failed: ${err.message}") }
                .getOrNull()
            if (ns != null) {
                runCatching { ns.enabled = false }
                    .onFailure { err -> Log.w(TAG, "NoiseSuppressor.enabled failed: ${err.message}") }
                hardwareNs = ns
                _hardwareNsActive.value = runCatching { ns.enabled }.getOrDefault(false)
            }
        }
    }

    private fun releaseAudioEffectsLocked() {
        hardwareAec?.let { effect -> runCatching { effect.release() } }
        hardwareAec = null
        hardwareNs?.let { effect -> runCatching { effect.release() } }
        hardwareNs = null
        hardwareAgc?.let { effect -> runCatching { effect.release() } }
        hardwareAgc = null
        _hardwareAecActive.value = false
        _hardwareAgcActive.value = false
        _hardwareNsActive.value = false
    }

    private fun configureAudioSessionLocked() {
        if (previousAudioMode == null) {
            previousAudioMode = audioManager.mode
        }
        runCatching {
            audioManager.mode = AudioManager.MODE_IN_COMMUNICATION
        }

        audioFocusPaused.set(false)
        _isAudioFocusPaused.value = false
        requestAudioFocusLocked()

        if (!deviceCallbackRegistered) {
            runCatching {
                audioManager.registerAudioDeviceCallback(deviceCallback, null)
                deviceCallbackRegistered = true
            }
        }

        scoRequested = false
        scoErrorOccurred = false

        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.S && !legacyReceiverRegistered) {
            val filter = IntentFilter().apply {
                @Suppress("DEPRECATION")
                addAction(AudioManager.ACTION_SCO_AUDIO_STATE_UPDATED)
                addAction(AudioManager.ACTION_HEADSET_PLUG)
            }
            runCatching {
                ContextCompat.registerReceiver(
                    appContext,
                    legacyRouteReceiver,
                    filter,
                    ContextCompat.RECEIVER_NOT_EXPORTED,
                )
                legacyReceiverRegistered = true
            }
        }

        applyPreferredRouteLocked()
    }

    private fun teardownAudioSessionLocked() {
        if (deviceCallbackRegistered) {
            runCatching { audioManager.unregisterAudioDeviceCallback(deviceCallback) }
            deviceCallbackRegistered = false
        }

        if (legacyReceiverRegistered) {
            runCatching { appContext.unregisterReceiver(legacyRouteReceiver) }
            legacyReceiverRegistered = false
        }

        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            clearCommunicationDeviceApi31()
        } else {
            clearRouteLegacy()
        }

        previousAudioMode?.let { priorMode ->
            runCatching { audioManager.mode = priorMode }
        }
        previousAudioMode = null

        abandonAudioFocusLocked()
        audioFocusPaused.set(false)
        _isAudioFocusPaused.value = false
        _audioRoute.value = detectPassiveRoute()
    }

    private fun requestAudioFocusLocked() {
        if (audioFocusRequest != null) return
        val generation = audioFocusGeneration.incrementAndGet()
        val focusAttrs = AudioAttributes.Builder()
            .setUsage(AudioAttributes.USAGE_VOICE_COMMUNICATION)
            .setContentType(AudioAttributes.CONTENT_TYPE_SPEECH)
            .build()
        val request = AudioFocusRequest.Builder(AudioManager.AUDIOFOCUS_GAIN_TRANSIENT_EXCLUSIVE)
            .setAudioAttributes(focusAttrs)
            .setAcceptsDelayedFocusGain(false)
            .setWillPauseWhenDucked(false)
            .setOnAudioFocusChangeListener { focusChange ->
                when (focusChange) {
                    AudioManager.AUDIOFOCUS_LOSS,
                    AudioManager.AUDIOFOCUS_LOSS_TRANSIENT,
                    -> {
                        synchronized(stateLock) {
                            if (audioFocusGeneration.get() != generation || audioFocusRequest == null) {
                                return@setOnAudioFocusChangeListener
                            }
                            audioFocusPaused.set(true)
                            _isAudioFocusPaused.value = true
                            _uplinkLevelDb.value = QUIET_FLOOR_DB
                            _downlinkLevelDb.value = QUIET_FLOOR_DB
                            _isDownlinkActive.value = false
                            publishCombinedLevel()
                            runCatching {
                                val track = audioTrack
                                if (track != null && track.playState == AudioTrack.PLAYSTATE_PLAYING) {
                                    track.pause()
                                    track.flush()
                                }
                            }
                        }
                    }
                    AudioManager.AUDIOFOCUS_GAIN -> {
                        val shouldRefresh = synchronized(stateLock) {
                            if (audioFocusGeneration.get() != generation || audioFocusRequest == null) {
                                return@setOnAudioFocusChangeListener
                            }
                            audioFocusPaused.set(false)
                            _isAudioFocusPaused.value = false
                            running.get()
                        }
                        if (shouldRefresh) {
                            refreshRoute()
                        }
                    }
                }
            }
            .build()
        runCatching {
            audioManager.requestAudioFocus(request)
            audioFocusRequest = request
        }
    }

    private fun abandonAudioFocusLocked() {
        audioFocusGeneration.incrementAndGet()
        val request = audioFocusRequest ?: return
        runCatching { audioManager.abandonAudioFocusRequest(request) }
        audioFocusRequest = null
    }

    private fun applyPreferredRouteLocked() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            applyRouteApi31()
        } else {
            applyRouteLegacy()
        }
    }

    @RequiresApi(Build.VERSION_CODES.S)
    @SuppressLint("MissingPermission")
    private fun applyRouteApi31() {
        val canTouchBluetooth = hasBluetoothConnectPermission()
        val devices = runCatching { audioManager.availableCommunicationDevices }
            .getOrElse { emptyList() }

        val target = selectCommunicationDeviceApi31(
            devices = devices,
            allowBluetooth = canTouchBluetooth,
            preferSpeakerFallback = speakerphoneFallback.get(),
        )

        if (target == null) {
            _audioRoute.value = if (speakerphoneFallback.get()) {
                AudioRoute.SPEAKER
            } else {
                AudioRoute.PHONE
            }
            return
        }

        val currentDevice = runCatching { audioManager.communicationDevice }.getOrNull()
        val activeDevice = if (currentDevice?.id == target.id) {
            target
        } else {
            val applied = runCatching { audioManager.setCommunicationDevice(target) }
                .getOrDefault(false)
            if (applied) {
                target
            } else {
                Log.w(TAG, "setCommunicationDevice returned false for type=${target.type}")
                runCatching { audioManager.communicationDevice }.getOrNull() ?: currentDevice
            }
        }

        _audioRoute.value = if (activeDevice != null) {
            routeForDeviceType(activeDevice.type)
        } else if (speakerphoneFallback.get()) {
            AudioRoute.SPEAKER
        } else {
            AudioRoute.PHONE
        }
    }

    @RequiresApi(Build.VERSION_CODES.S)
    private fun clearCommunicationDeviceApi31() {
        runCatching { audioManager.clearCommunicationDevice() }
    }

    @Suppress("DEPRECATION")
    private fun applyRouteLegacy(allowScoRetry: Boolean = true) {
        val outputs = runCatching {
            audioManager.getDevices(AudioManager.GET_DEVICES_OUTPUTS)
        }.getOrElse { emptyArray() }

        val hasBluetoothSco = outputs.any {
            it.type == AudioDeviceInfo.TYPE_BLUETOOTH_SCO
        }
        val hasWiredHeadset = outputs.any {
            it.type == AudioDeviceInfo.TYPE_WIRED_HEADSET ||
                it.type == AudioDeviceInfo.TYPE_WIRED_HEADPHONES ||
                it.type == AudioDeviceInfo.TYPE_USB_HEADSET
        }

        when {
            hasBluetoothSco && allowScoRetry && !scoErrorOccurred -> {
                runCatching { audioManager.isSpeakerphoneOn = false }
                if (!scoRequested) {
                    runCatching {
                        audioManager.startBluetoothSco()
                        scoRequested = true
                    }.onFailure { err ->
                        Log.w(TAG, "startBluetoothSco failed: ${err.message}")
                        scoErrorOccurred = true
                    }
                }
                if (scoRequested) {
                    runCatching { audioManager.isBluetoothScoOn = true }
                    _audioRoute.value = AudioRoute.BUDS
                } else if (hasWiredHeadset) {
                    runCatching { audioManager.isSpeakerphoneOn = false }
                    _audioRoute.value = AudioRoute.BUDS
                } else if (speakerphoneFallback.get()) {
                    runCatching { audioManager.isSpeakerphoneOn = true }
                    _audioRoute.value = AudioRoute.SPEAKER
                } else {
                    runCatching { audioManager.isSpeakerphoneOn = false }
                    _audioRoute.value = AudioRoute.PHONE
                }
            }
            hasWiredHeadset -> {
                stopBluetoothScoLegacy()
                runCatching { audioManager.isSpeakerphoneOn = false }
                _audioRoute.value = AudioRoute.BUDS
            }
            speakerphoneFallback.get() -> {
                stopBluetoothScoLegacy()
                runCatching { audioManager.isSpeakerphoneOn = true }
                _audioRoute.value = AudioRoute.SPEAKER
            }
            else -> {
                stopBluetoothScoLegacy()
                runCatching { audioManager.isSpeakerphoneOn = false }
                _audioRoute.value = AudioRoute.PHONE
            }
        }
    }

    @Suppress("DEPRECATION")
    private fun clearRouteLegacy() {
        stopBluetoothScoLegacy()
        scoErrorOccurred = false
        runCatching { audioManager.isSpeakerphoneOn = false }
    }

    @Suppress("DEPRECATION")
    private fun stopBluetoothScoLegacy() {
        if (scoRequested || audioManager.isBluetoothScoOn) {
            runCatching { audioManager.isBluetoothScoOn = false }
            runCatching { audioManager.stopBluetoothSco() }
            scoRequested = false
        }
    }

    private fun detectPassiveRoute(): AudioRoute {
        val outputs = runCatching {
            audioManager.getDevices(AudioManager.GET_DEVICES_OUTPUTS)
        }.getOrElse { emptyArray() }

        val allowBluetooth = hasBluetoothConnectPermission()
        val hasHeadset = outputs.any { device ->
            when (device.type) {
                AudioDeviceInfo.TYPE_WIRED_HEADSET,
                AudioDeviceInfo.TYPE_WIRED_HEADPHONES,
                AudioDeviceInfo.TYPE_USB_HEADSET,
                -> true
                AudioDeviceInfo.TYPE_BLUETOOTH_SCO,
                AudioDeviceInfo.TYPE_BLUETOOTH_A2DP,
                -> allowBluetooth
                else -> Build.VERSION.SDK_INT >= Build.VERSION_CODES.S &&
                    allowBluetooth &&
                    device.type == AudioDeviceInfo.TYPE_BLE_HEADSET
            }
        }

        return when {
            hasHeadset -> AudioRoute.BUDS
            speakerphoneFallback.get() -> AudioRoute.SPEAKER
            else -> AudioRoute.PHONE
        }
    }

    private fun hasRecordAudioPermission(): Boolean =
        ContextCompat.checkSelfPermission(appContext, Manifest.permission.RECORD_AUDIO) ==
            PackageManager.PERMISSION_GRANTED

    private fun hasBluetoothConnectPermission(): Boolean =
        Build.VERSION.SDK_INT < Build.VERSION_CODES.S ||
            ContextCompat.checkSelfPermission(appContext, Manifest.permission.BLUETOOTH_CONNECT) ==
            PackageManager.PERMISSION_GRANTED

    companion object {
        private const val TAG = "PaceAudioEngine"

        const val PREFERRED_SAMPLE_RATE_HZ = 48_000
        const val FALLBACK_SAMPLE_RATE_HZ = 16_000
        const val PLAYBACK_SAMPLE_RATE_HZ = 24_000

        private const val FRAMES_PER_SECOND = 50 // 20 ms frames
        private const val PLAYBACK_FRAME_SAMPLES = PLAYBACK_SAMPLE_RATE_HZ / FRAMES_PER_SECOND // 480

        const val QUIET_FLOOR_DB = -60f
        const val PEAK_CEILING_DB = 0f

        private const val EMPTY_PLAYBACK_POLL_SLEEP_MS = 10L
        private const val IDLE_PLAYBACK_POLL_SLEEP_MS = 20L
        private const val PLAYBACK_IDLE_PAUSE_MS = 2_000L
        private const val DOWNLINK_IDLE_DECAY_MS = 350L
        private const val DOWNLINK_ACTIVE_THRESHOLD_DB = QUIET_FLOOR_DB + 0.5f
        private const val CAPTURE_PUSH_ERROR_LOG_INTERVAL_MS = 5_000L
        private const val STREAM_DELAY_UPDATE_INTERVAL_MS = 1_000L
        private const val THREAD_JOIN_TIMEOUT_MS = 1_000L

        private const val ROUTE_OFFSET_BUDS_MS = 120
        private const val ROUTE_OFFSET_LOCAL_MS = 40
        private const val MAX_STREAM_DELAY_MS = 500

        internal fun computeRmsDb(samples: ShortArray, count: Int = samples.size): Float {
            if (count <= 0) return QUIET_FLOOR_DB
            val n = minOf(count, samples.size)
            var sumSquares = 0.0
            for (i in 0 until n) {
                val sample = samples[i].toDouble()
                sumSquares += sample * sample
            }
            val rms = sqrt(sumSquares / n.toDouble())
            val normalized = maxOf(rms / 32768.0, 1e-3)
            return (20.0 * log10(normalized)).toFloat().coerceIn(QUIET_FLOOR_DB, PEAK_CEILING_DB)
        }

        internal fun estimateStreamDelayMs(track: AudioTrack, route: AudioRoute): Int {
            val bufferMs = runCatching {
                (track.bufferSizeInFrames * 1_000L / PLAYBACK_SAMPLE_RATE_HZ).toInt()
            }.getOrDefault(40)
            val routeOffsetMs = when (route) {
                AudioRoute.BUDS -> ROUTE_OFFSET_BUDS_MS
                AudioRoute.SPEAKER,
                AudioRoute.PHONE,
                -> ROUTE_OFFSET_LOCAL_MS
            }
            return (bufferMs + routeOffsetMs).coerceIn(0, MAX_STREAM_DELAY_MS)
        }

        @RequiresApi(Build.VERSION_CODES.S)
        private fun selectCommunicationDeviceApi31(
            devices: List<AudioDeviceInfo>,
            allowBluetooth: Boolean,
            preferSpeakerFallback: Boolean,
        ): AudioDeviceInfo? {
            if (allowBluetooth) {
                devices.firstOrNull { it.type == AudioDeviceInfo.TYPE_BLE_HEADSET }?.let { return it }
                devices.firstOrNull { it.type == AudioDeviceInfo.TYPE_BLUETOOTH_SCO }?.let { return it }
            }
            devices.firstOrNull { it.type == AudioDeviceInfo.TYPE_WIRED_HEADSET }?.let { return it }
            devices.firstOrNull { it.type == AudioDeviceInfo.TYPE_USB_HEADSET }?.let { return it }
            devices.firstOrNull { it.type == AudioDeviceInfo.TYPE_WIRED_HEADPHONES }?.let { return it }
            if (preferSpeakerFallback) {
                devices.firstOrNull { it.type == AudioDeviceInfo.TYPE_BUILTIN_SPEAKER }?.let { return it }
            }
            devices.firstOrNull { it.type == AudioDeviceInfo.TYPE_BUILTIN_EARPIECE }?.let { return it }
            return devices.firstOrNull { it.type == AudioDeviceInfo.TYPE_BUILTIN_SPEAKER }
        }

        private fun routeForDeviceType(deviceType: Int): AudioRoute = when (deviceType) {
            AudioDeviceInfo.TYPE_BLUETOOTH_SCO,
            AudioDeviceInfo.TYPE_BLUETOOTH_A2DP,
            AudioDeviceInfo.TYPE_WIRED_HEADSET,
            AudioDeviceInfo.TYPE_WIRED_HEADPHONES,
            AudioDeviceInfo.TYPE_USB_HEADSET,
            -> AudioRoute.BUDS
            AudioDeviceInfo.TYPE_BUILTIN_SPEAKER -> AudioRoute.SPEAKER
            else -> if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S &&
                deviceType == AudioDeviceInfo.TYPE_BLE_HEADSET
            ) {
                AudioRoute.BUDS
            } else {
                AudioRoute.PHONE
            }
        }

        private fun joinThreadQuietly(thread: Thread?, timeoutMs: Long) {
            if (thread == null || thread === Thread.currentThread()) return
            try {
                thread.join(timeoutMs)
            } catch (_: InterruptedException) {
                Thread.currentThread().interrupt()
            }
        }

        private fun sleepQuietly(durationMs: Long) {
            try {
                Thread.sleep(durationMs)
            } catch (_: InterruptedException) {
                Thread.currentThread().interrupt()
            }
        }
    }
}
