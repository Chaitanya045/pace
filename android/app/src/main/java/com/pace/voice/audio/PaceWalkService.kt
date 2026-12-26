package com.pace.voice.audio

import android.Manifest
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.content.pm.ServiceInfo
import android.os.Binder
import android.os.Build
import android.os.IBinder
import android.os.PowerManager
import android.support.v4.media.session.MediaSessionCompat
import android.support.v4.media.session.PlaybackStateCompat
import android.util.Log
import android.view.KeyEvent
import androidx.core.app.NotificationCompat
import androidx.core.app.ServiceCompat
import androidx.core.content.ContextCompat
import androidx.core.content.IntentCompat
import com.pace.voice.data.AudioRoute
import com.pace.voice.data.PaceClientGateway
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.channels.BufferOverflow
import kotlinx.coroutines.flow.MutableSharedFlow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.SharedFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asSharedFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.launch

/**
 * High-level commands emitted by [PaceWalkService] from ongoing notification actions and
 * Bluetooth earbud [MediaSessionCompat] hardware button presses.
 */
enum class WalkServiceCommand {
    TOGGLE_MUTE,
    TOGGLE_STANDBY,
    BARGE_IN_OR_TOGGLE,
    STOP_SESSION,
}

/**
 * Process-local event bridge for [PaceWalkService] notification and earbud media controls so
 * ViewModels and Activities can observe commands without leaking Activity references.
 */
object PaceWalkCallbacks {
    private val _commands = MutableSharedFlow<WalkServiceCommand>(
        replay = 0,
        extraBufferCapacity = 16,
        onBufferOverflow = BufferOverflow.DROP_OLDEST,
    )
    val commands: SharedFlow<WalkServiceCommand> = _commands.asSharedFlow()

    fun emit(command: WalkServiceCommand) {
        _commands.tryEmit(command)
    }
}

/**
 * Foreground service keeping the hands-free PACE walking voice session alive when the screen locks,
 * providing compact ongoing notification controls, partial wake lock management, Bluetooth earbud
 * [MediaSessionCompat] hardware button handling, and an owned [PaceAudioEngine] instance.
 */
class PaceWalkService : Service() {

    inner class LocalBinder : Binder() {
        fun service(): PaceWalkService = this@PaceWalkService
    }

    private val binder = LocalBinder()
    private val serviceScope = CoroutineScope(SupervisorJob() + Dispatchers.Default)
    private val stateLock = Any()

    lateinit var audioEngine: PaceAudioEngine
        private set

    private var mediaSession: MediaSessionCompat? = null
    private var wakeLock: PowerManager.WakeLock? = null

    private var currentStatusText: String = DEFAULT_STATUS_TEXT
    private var currentMuted: Boolean = false
    private var currentStandby: Boolean = false
    private var isForegrounded: Boolean = false

    override fun onCreate() {
        super.onCreate()
        activeInstance = this
        audioEngine = PaceAudioEngine(applicationContext)

        ensureNotificationChannel()
        initMediaSession()
        initWakeLock()
        mirrorAudioEngineFlows()
        _isServiceRunning.value = true
    }

    override fun onBind(intent: Intent?): IBinder = binder

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        when (intent?.action) {
            ACTION_START_WALK, null -> {
                val mutedSnapshot: Boolean
                synchronized(stateLock) {
                    currentStatusText = intent?.getStringExtra(EXTRA_STATUS_TEXT)
                        ?.takeIf { it.isNotBlank() }
                        ?: currentStatusText
                    currentMuted = intent?.getBooleanExtra(EXTRA_MUTED, currentMuted) ?: currentMuted
                    currentStandby = intent?.getBooleanExtra(EXTRA_STANDBY, currentStandby) ?: currentStandby
                    mutedSnapshot = currentMuted
                }
                audioEngine.setMuted(mutedSnapshot)

                if (!promoteToForeground()) {
                    return START_NOT_STICKY
                }
                synchronized(stateLock) {
                    acquireWakeLockLocked()
                    runCatching { mediaSession?.isActive = true }
                    updateMediaSessionStateLocked()
                }
                _isServiceRunning.value = true
            }

            ACTION_UPDATE_STATUS -> {
                val mutedSnapshot: Boolean
                val alreadyForegrounded: Boolean
                synchronized(stateLock) {
                    currentStatusText = intent.getStringExtra(EXTRA_STATUS_TEXT)
                        ?.takeIf { it.isNotBlank() }
                        ?: currentStatusText
                    currentMuted = intent.getBooleanExtra(EXTRA_MUTED, currentMuted)
                    currentStandby = intent.getBooleanExtra(EXTRA_STANDBY, currentStandby)
                    mutedSnapshot = currentMuted
                    alreadyForegrounded = isForegrounded
                }
                audioEngine.setMuted(mutedSnapshot)

                if (!alreadyForegrounded) {
                    if (!promoteToForeground()) {
                        return START_NOT_STICKY
                    }
                    synchronized(stateLock) {
                        acquireWakeLockLocked()
                        runCatching { mediaSession?.isActive = true }
                        updateMediaSessionStateLocked()
                    }
                    _isServiceRunning.value = true
                } else {
                    synchronized(stateLock) {
                        if (isForegrounded) {
                            refreshNotificationLocked()
                        }
                        updateMediaSessionStateLocked()
                    }
                }
            }

            ACTION_TOGGLE_MUTE -> {
                val mutedSnapshot: Boolean
                synchronized(stateLock) {
                    currentMuted = !currentMuted
                    mutedSnapshot = currentMuted
                    if (isForegrounded) {
                        refreshNotificationLocked()
                    }
                    updateMediaSessionStateLocked()
                }
                audioEngine.setMuted(mutedSnapshot)
                PaceWalkCallbacks.emit(WalkServiceCommand.TOGGLE_MUTE)
            }

            ACTION_TOGGLE_STANDBY -> {
                synchronized(stateLock) {
                    currentStandby = !currentStandby
                    if (isForegrounded) {
                        refreshNotificationLocked()
                    }
                    updateMediaSessionStateLocked()
                }
                PaceWalkCallbacks.emit(WalkServiceCommand.TOGGLE_STANDBY)
            }

            ACTION_STOP_SESSION -> {
                PaceWalkCallbacks.emit(WalkServiceCommand.STOP_SESSION)
                stopWalkInternal()
                return START_NOT_STICKY
            }
        }

        return START_NOT_STICKY
    }

    override fun onDestroy() {
        activeInstance = null
        _isServiceRunning.value = false
        _isAudioRunning.value = false
        _captureLevelDb.value = PaceAudioEngine.QUIET_FLOOR_DB

        runCatching { audioEngine.stop() }
        synchronized(stateLock) {
            releaseMediaSessionLocked()
            releaseWakeLockLocked()
            wakeLock = null
            isForegrounded = false
        }
        serviceScope.cancel()
        super.onDestroy()
    }

    /**
     * Starts full-duplex audio capture/playback on the service-owned [PaceAudioEngine].
     */
    fun startAudio(gateway: PaceClientGateway) {
        audioEngine.start(gateway)
    }

    /**
     * Stops full-duplex audio capture/playback on the service-owned [PaceAudioEngine].
     */
    fun stopAudio() {
        audioEngine.stop()
    }

    /**
     * Updates the ongoing notification copy and action labels in-process.
     */
    fun updateNotification(
        statusText: String,
        muted: Boolean = synchronized(stateLock) { currentMuted },
        standby: Boolean = synchronized(stateLock) { currentStandby },
    ) {
        synchronized(stateLock) {
            if (statusText.isNotBlank()) {
                currentStatusText = statusText
            }
            currentMuted = muted
            currentStandby = standby
            if (isForegrounded) {
                refreshNotificationLocked()
            }
            updateMediaSessionStateLocked()
        }
        audioEngine.setMuted(muted)
    }

    private fun stopWalkInternal() {
        runCatching { audioEngine.stop() }
        synchronized(stateLock) {
            runCatching { mediaSession?.isActive = false }
            releaseWakeLockLocked()
            isForegrounded = false
        }
        _isServiceRunning.value = false
        runCatching {
            ServiceCompat.stopForeground(this, ServiceCompat.STOP_FOREGROUND_REMOVE)
        }
        stopSelf()
    }

    private fun promoteToForeground(): Boolean {
        val serviceType = resolveForegroundServiceType()
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R && serviceType == 0) {
            Log.w(TAG, "Unable to enter foreground on API ${Build.VERSION.SDK_INT}: no permitted foreground service type")
            stopWalkInternal()
            return false
        }

        val notification = synchronized(stateLock) { buildNotificationLocked() }
        return try {
            ServiceCompat.startForeground(this, NOTIFICATION_ID, notification, serviceType)
            synchronized(stateLock) {
                isForegrounded = true
            }
            true
        } catch (err: SecurityException) {
            Log.e(TAG, "Unable to enter foreground (type=$serviceType): ${err.message}")
            stopWalkInternal()
            false
        } catch (err: IllegalStateException) {
            Log.e(TAG, "Unable to enter foreground: ${err.message}")
            stopWalkInternal()
            false
        }
    }

    private fun resolveForegroundServiceType(): Int {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.Q) {
            return 0
        }

        val hasRecordAudio = ContextCompat.checkSelfPermission(
            this,
            Manifest.permission.RECORD_AUDIO,
        ) == PackageManager.PERMISSION_GRANTED
        val hasBluetoothConnect = Build.VERSION.SDK_INT < Build.VERSION_CODES.S ||
            ContextCompat.checkSelfPermission(
                this,
                Manifest.permission.BLUETOOTH_CONNECT,
            ) == PackageManager.PERMISSION_GRANTED

        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            var mask = 0
            if (hasRecordAudio) {
                mask = mask or ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE
            }
            if (hasBluetoothConnect) {
                mask = mask or ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE
            }
            return mask
        }

        // API 29: FOREGROUND_SERVICE_TYPE_MICROPHONE was introduced in API 30.
        return ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE
    }

    private fun ensureNotificationChannel() {
        val manager = getSystemService(NotificationManager::class.java) ?: return
        val existing = manager.getNotificationChannel(CHANNEL_ID)
        if (existing != null) return

        val channel = NotificationChannel(
            CHANNEL_ID,
            CHANNEL_NAME,
            NotificationManager.IMPORTANCE_LOW,
        ).apply {
            description = CHANNEL_DESCRIPTION
            setShowBadge(false)
            setSound(null, null)
            enableVibration(false)
            enableLights(false)
        }
        manager.createNotificationChannel(channel)
    }

    private fun buildNotificationLocked(): Notification {
        val contentIntent = PendingIntent.getActivity(
            this,
            REQ_OPEN_APP,
            buildMainActivityIntent(),
            PENDING_INTENT_FLAGS,
        )

        val muteLabel = if (currentMuted) "Unmute" else "Mute"
        val standbyLabel = if (currentStandby) "Listen" else "Standby"

        return NotificationCompat.Builder(this, CHANNEL_ID)
            .setSmallIcon(android.R.drawable.stat_sys_headset)
            .setContentTitle(NOTIFICATION_TITLE)
            .setContentText(currentStatusText)
            .setContentIntent(contentIntent)
            .setOngoing(true)
            .setOnlyAlertOnce(true)
            .setSilent(true)
            .setCategory(NotificationCompat.CATEGORY_SERVICE)
            .setVisibility(NotificationCompat.VISIBILITY_PUBLIC)
            .setPriority(NotificationCompat.PRIORITY_LOW)
            .addAction(
                0,
                muteLabel,
                buildServiceActionIntent(ACTION_TOGGLE_MUTE, REQ_TOGGLE_MUTE),
            )
            .addAction(
                0,
                standbyLabel,
                buildServiceActionIntent(ACTION_TOGGLE_STANDBY, REQ_TOGGLE_STANDBY),
            )
            .addAction(
                0,
                "Stop",
                buildServiceActionIntent(ACTION_STOP_SESSION, REQ_STOP_SESSION),
            )
            .build()
    }

    private fun refreshNotificationLocked() {
        if (!canPostNotifications()) return
        val manager = getSystemService(NotificationManager::class.java) ?: return
        runCatching {
            manager.notify(NOTIFICATION_ID, buildNotificationLocked())
        }
    }

    private fun canPostNotifications(): Boolean =
        Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU ||
            ContextCompat.checkSelfPermission(
                this,
                Manifest.permission.POST_NOTIFICATIONS,
            ) == PackageManager.PERMISSION_GRANTED

    private fun buildMainActivityIntent(): Intent {
        val launch = packageManager.getLaunchIntentForPackage(packageName)
        return (launch ?: Intent(Intent.ACTION_MAIN).setClassName(packageName, "$packageName.MainActivity"))
            .apply {
                addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP)
            }
    }

    private fun buildServiceActionIntent(action: String, requestCode: Int): PendingIntent {
        val intent = Intent(this, PaceWalkService::class.java).setAction(action)
        return PendingIntent.getService(this, requestCode, intent, PENDING_INTENT_FLAGS)
    }

    private fun initMediaSession() {
        val session = MediaSessionCompat(this, MEDIA_SESSION_TAG).apply {
            setCallback(
                object : MediaSessionCompat.Callback() {
                    override fun onMediaButtonEvent(mediaButtonEvent: Intent): Boolean {
                        val keyEvent = IntentCompat.getParcelableExtra(
                            mediaButtonEvent,
                            Intent.EXTRA_KEY_EVENT,
                            KeyEvent::class.java,
                        ) ?: return super.onMediaButtonEvent(mediaButtonEvent)

                        val command = when (keyEvent.keyCode) {
                            KeyEvent.KEYCODE_MEDIA_PLAY_PAUSE,
                            KeyEvent.KEYCODE_HEADSETHOOK,
                            -> WalkServiceCommand.BARGE_IN_OR_TOGGLE
                            KeyEvent.KEYCODE_MEDIA_PAUSE,
                            KeyEvent.KEYCODE_MEDIA_PLAY,
                            -> WalkServiceCommand.TOGGLE_STANDBY
                            KeyEvent.KEYCODE_MEDIA_STOP -> WalkServiceCommand.STOP_SESSION
                            else -> return super.onMediaButtonEvent(mediaButtonEvent)
                        }

                        if (keyEvent.action != KeyEvent.ACTION_DOWN || keyEvent.repeatCount > 0) {
                            return true
                        }

                        PaceWalkCallbacks.emit(command)
                        return true
                    }

                    override fun onPlay() {
                        PaceWalkCallbacks.emit(WalkServiceCommand.BARGE_IN_OR_TOGGLE)
                    }

                    override fun onPause() {
                        PaceWalkCallbacks.emit(WalkServiceCommand.TOGGLE_STANDBY)
                    }

                    override fun onStop() {
                        PaceWalkCallbacks.emit(WalkServiceCommand.STOP_SESSION)
                    }
                },
            )
            isActive = true
        }
        synchronized(stateLock) {
            mediaSession = session
            updateMediaSessionStateLocked()
        }
    }

    private fun updateMediaSessionStateLocked() {
        val session = mediaSession ?: return
        val playbackState = if (currentMuted || currentStandby) {
            PlaybackStateCompat.STATE_PAUSED
        } else {
            PlaybackStateCompat.STATE_PLAYING
        }
        val state = PlaybackStateCompat.Builder()
            .setActions(
                PlaybackStateCompat.ACTION_PLAY_PAUSE or
                    PlaybackStateCompat.ACTION_PLAY or
                    PlaybackStateCompat.ACTION_PAUSE or
                    PlaybackStateCompat.ACTION_STOP,
            )
            .setState(playbackState, PlaybackStateCompat.PLAYBACK_POSITION_UNKNOWN, 1f)
            .build()
        session.setPlaybackState(state)
    }

    private fun releaseMediaSessionLocked() {
        val session = mediaSession ?: return
        runCatching {
            session.isActive = false
            session.release()
        }
        mediaSession = null
    }

    private fun initWakeLock() {
        val powerManager = getSystemService(PowerManager::class.java) ?: return
        val lock = runCatching {
            powerManager.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, WAKE_LOCK_TAG).apply {
                setReferenceCounted(false)
            }
        }.getOrNull()
        synchronized(stateLock) {
            wakeLock = lock
        }
    }

    private fun acquireWakeLockLocked() {
        val lock = wakeLock ?: return
        runCatching {
            if (!lock.isHeld) {
                lock.acquire(WAKE_LOCK_TIMEOUT_MS)
            }
        }
    }

    private fun releaseWakeLockLocked() {
        val lock = wakeLock ?: return
        runCatching {
            if (lock.isHeld) {
                lock.release()
            }
        }
    }

    private fun mirrorAudioEngineFlows() {
        serviceScope.launch {
            audioEngine.audioRoute.collect { route ->
                _audioRoute.value = route
            }
        }
        serviceScope.launch {
            audioEngine.captureLevelDb.collect { db ->
                _captureLevelDb.value = db
            }
        }
        serviceScope.launch {
            audioEngine.isRunning.collect { running ->
                _isAudioRunning.value = running
            }
        }
    }

    companion object {
        private const val TAG = "PaceWalkService"

        const val CHANNEL_ID = "pace_walk_channel"
        private const val CHANNEL_NAME = "PACE Walk Session"
        private const val CHANNEL_DESCRIPTION = "Hands-free walking voice session controls"
        const val NOTIFICATION_ID = 4101
        private const val NOTIFICATION_TITLE = "pace"
        const val DEFAULT_STATUS_TEXT = "Listening"

        const val ACTION_START_WALK = "com.pace.voice.audio.action.START_WALK"
        const val ACTION_UPDATE_STATUS = "com.pace.voice.audio.action.UPDATE_STATUS"
        const val ACTION_TOGGLE_MUTE = "com.pace.voice.audio.action.TOGGLE_MUTE"
        const val ACTION_TOGGLE_STANDBY = "com.pace.voice.audio.action.TOGGLE_STANDBY"
        const val ACTION_STOP_SESSION = "com.pace.voice.audio.action.STOP_SESSION"

        private const val EXTRA_STATUS_TEXT = "extra_status_text"
        private const val EXTRA_MUTED = "extra_muted"
        private const val EXTRA_STANDBY = "extra_standby"

        private const val MEDIA_SESSION_TAG = "PaceWalkSession"
        private const val WAKE_LOCK_TAG = "pace:walk_session"
        private const val WAKE_LOCK_TIMEOUT_MS = 4L * 60L * 60L * 1000L // 4 hours

        private const val REQ_OPEN_APP = 4100
        private const val REQ_TOGGLE_MUTE = 4102
        private const val REQ_TOGGLE_STANDBY = 4103
        private const val REQ_STOP_SESSION = 4104

        private const val PENDING_INTENT_FLAGS =
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT

        @Volatile
        private var activeInstance: PaceWalkService? = null

        private val _isServiceRunning = MutableStateFlow(false)
        val isServiceRunning: StateFlow<Boolean> = _isServiceRunning.asStateFlow()

        private val _audioRoute = MutableStateFlow(AudioRoute.PHONE)
        val audioRoute: StateFlow<AudioRoute> = _audioRoute.asStateFlow()

        private val _captureLevelDb = MutableStateFlow(PaceAudioEngine.QUIET_FLOOR_DB)
        val captureLevelDb: StateFlow<Float> = _captureLevelDb.asStateFlow()

        private val _isAudioRunning = MutableStateFlow(false)
        val isAudioRunning: StateFlow<Boolean> = _isAudioRunning.asStateFlow()

        val commands: SharedFlow<WalkServiceCommand>
            get() = PaceWalkCallbacks.commands

        /**
         * Starts [PaceWalkService] in the foreground with the given walk status copy.
         */
        fun startWalk(
            context: Context,
            statusText: String = DEFAULT_STATUS_TEXT,
            muted: Boolean = false,
            standby: Boolean = false,
        ) {
            val appContext = context.applicationContext
            if (ContextCompat.checkSelfPermission(
                    appContext,
                    Manifest.permission.RECORD_AUDIO,
                ) != PackageManager.PERMISSION_GRANTED
            ) {
                Log.w(TAG, "startWalk skipped: RECORD_AUDIO permission not granted")
                return
            }

            val intent = Intent(appContext, PaceWalkService::class.java).apply {
                action = ACTION_START_WALK
                putExtra(EXTRA_STATUS_TEXT, statusText)
                putExtra(EXTRA_MUTED, muted)
                putExtra(EXTRA_STANDBY, standby)
            }
            runCatching {
                ContextCompat.startForegroundService(appContext, intent)
            }.onFailure { err ->
                Log.w(TAG, "startWalk failed: ${err.message}")
            }
        }

        /**
         * Updates the ongoing notification status and action labels when the service is active.
         */
        fun updateStatus(
            context: Context,
            statusText: String,
            muted: Boolean = false,
            standby: Boolean = false,
        ) {
            val instance = activeInstance
            if (instance != null) {
                instance.updateNotification(statusText = statusText, muted = muted, standby = standby)
                return
            }
            if (!_isServiceRunning.value) return

            val intent = Intent(context.applicationContext, PaceWalkService::class.java).apply {
                action = ACTION_UPDATE_STATUS
                putExtra(EXTRA_STATUS_TEXT, statusText)
                putExtra(EXTRA_MUTED, muted)
                putExtra(EXTRA_STANDBY, standby)
            }
            runCatching {
                context.applicationContext.startService(intent)
            }.onFailure { err ->
                Log.w(TAG, "updateStatus failed: ${err.message}")
            }
        }

        /**
         * Stops the running [PaceWalkService] and removes its ongoing notification.
         */
        fun stopWalk(context: Context) {
            activeInstance?.stopWalkInternal()
            runCatching {
                context.applicationContext.stopService(
                    Intent(context.applicationContext, PaceWalkService::class.java),
                )
            }
        }
    }
}
