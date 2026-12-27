package com.pace.voice

import android.Manifest
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.ServiceConnection
import android.content.pm.PackageManager
import android.os.Build
import android.os.Bundle
import android.os.IBinder
import androidx.activity.ComponentActivity
import androidx.activity.SystemBarStyle
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.contract.ActivityResultContracts
import androidx.core.content.ContextCompat
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.ViewModelProvider
import androidx.lifecycle.lifecycleScope
import androidx.lifecycle.repeatOnLifecycle
import com.pace.voice.audio.PaceWalkCallbacks
import com.pace.voice.audio.PaceWalkService
import com.pace.voice.audio.WalkServiceCommand
import com.pace.voice.data.AppRoute
import com.pace.voice.data.CallSessionState
import com.pace.voice.data.GatewayConnectionState
import com.pace.voice.data.PaceUiState
import com.pace.voice.data.VoicePhase
import com.pace.voice.network.PaceNetworkMonitor
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.launch

class MainActivity : ComponentActivity() {

    private data class ServiceSyncSnapshot(
        val route: AppRoute,
        val callSession: CallSessionState,
        val connectionState: GatewayConnectionState,
        val voicePhase: VoicePhase,
        val muted: Boolean,
        val hasActiveGateway: Boolean,
    )

    private data class NotificationKey(
        val statusText: String,
        val muted: Boolean,
        val standby: Boolean,
    )

    private lateinit var viewModel: PaceViewModel

    private var boundService: PaceWalkService? = null
    private var networkMonitor: PaceNetworkMonitor? = null
    private var isServiceBound: Boolean = false
    @Volatile
    private var isDebugPreviewMode: Boolean = false
    private var walkForegroundRequested: Boolean = false
    private var walkPermissionsRequested: Boolean = false
    private var lastNotificationKey: NotificationKey? = null

    private val permissionLauncher = registerForActivityResult(
        ActivityResultContracts.RequestMultiplePermissions(),
    ) {
        if (!isDebugPreviewMode) {
            boundService?.audioEngine?.refreshRoute()
            syncWalkServiceWithState(viewModel.uiState.value)
        }
    }

    private val walkServiceConnection = object : ServiceConnection {
        override fun onServiceConnected(name: ComponentName?, service: IBinder?) {
            val localBinder = service as? PaceWalkService.LocalBinder ?: return
            boundService = localBinder.service()
            if (!isDebugPreviewMode) {
                syncWalkServiceWithState(viewModel.uiState.value)
            }
        }

        override fun onServiceDisconnected(name: ComponentName?) {
            boundService = null
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        enableEdgeToEdge(
            statusBarStyle = SystemBarStyle.dark(0xFF141415.toInt()),
            navigationBarStyle = SystemBarStyle.dark(0xFF141415.toInt()),
        )
        super.onCreate(savedInstanceState)

        viewModel = ViewModelProvider(
            this,
            PaceViewModel.factory(applicationContext),
        )[PaceViewModel::class.java]

        val previewScreen = extractDebugPreviewScreen(intent)
        if (previewScreen != null) {
            isDebugPreviewMode = true
            viewModel.loadDebugPreviewState(previewScreen)
        } else if (
            savedInstanceState == null &&
            viewModel.activeGateway.value == null &&
            viewModel.uiState.value.connectionState == GatewayConnectionState.DISCONNECTED
        ) {
            viewModel.initialize()
        }

        if (!isDebugPreviewMode) {
            networkMonitor = PaceNetworkMonitor(
                context = applicationContext,
                onNetworkChanged = {
                    if (!isDebugPreviewMode) {
                        viewModel.onNetworkChanged()
                    }
                },
            ).also { it.start() }
        }

        observeRuntimeBridges()

        setContent {
            PaceApp(viewModel = viewModel)
        }
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)

        val previewScreen = extractDebugPreviewScreen(intent)
        if (previewScreen != null) {
            isDebugPreviewMode = true
            teardownWalkServiceForPreview()
            viewModel.loadDebugPreviewState(previewScreen)
        }
    }

    override fun onStart() {
        super.onStart()
        viewModel.setUiForeground(true)
        val state = viewModel.uiState.value
        if (state.isCallActive) {
            boundService?.audioEngine?.tryReacquireAudioFocus()
        }
        if (!isDebugPreviewMode && state.isInCall) {
            bindWalkServiceIfNeeded()
            syncWalkServiceWithState(state)
        }
    }

    override fun onStop() {
        viewModel.setUiForeground(false)
        super.onStop()
        unbindWalkServiceIfBound()
    }

    override fun onDestroy() {
        networkMonitor?.stop()
        networkMonitor = null
        super.onDestroy()
    }

    private fun observeRuntimeBridges() {
        // Project only service-relevant fields so 50 Hz acoustic meter ticks never spam notifications.
        lifecycleScope.launch {
            combine(
                viewModel.uiState.map { state ->
                    ServiceSyncSnapshot(
                        route = state.route,
                        callSession = state.callSession,
                        connectionState = state.connectionState,
                        voicePhase = state.voicePhase,
                        muted = state.muted,
                        hasActiveGateway = false,
                    )
                }.distinctUntilChanged(),
                viewModel.activeGateway,
            ) { snapshot, gateway ->
                snapshot.copy(hasActiveGateway = gateway != null)
            }
                .distinctUntilChanged()
                .collect { snapshot ->
                    if (isDebugPreviewMode) return@collect
                    if (
                        snapshot.route == AppRoute.WALK &&
                        (
                            snapshot.callSession == CallSessionState.JOINING ||
                                snapshot.callSession == CallSessionState.ACTIVE
                            )
                    ) {
                        requestWalkPermissionsIfNeeded()
                    }
                    syncWalkServiceWithState(snapshot)
                }
        }

        lifecycleScope.launch {
            PaceWalkCallbacks.commands.collect { command ->
                if (isDebugPreviewMode) return@collect
                when (command) {
                    WalkServiceCommand.TOGGLE_MUTE -> viewModel.toggleMute()
                    WalkServiceCommand.TOGGLE_STANDBY -> viewModel.toggleStandby()
                    WalkServiceCommand.BARGE_IN_OR_TOGGLE -> viewModel.handlePrimaryDockAction()
                    WalkServiceCommand.STOP_SESSION -> {
                        walkForegroundRequested = false
                        lastNotificationKey = null
                        boundService?.stopAudio()
                        viewModel.leaveCall()
                        PaceWalkService.stopWalk(this@MainActivity)
                        unbindWalkServiceIfBound()
                    }
                }
            }
        }

        lifecycleScope.launch {
            PaceWalkService.audioRoute.collect { route ->
                if (!isDebugPreviewMode) {
                    viewModel.onAudioRouteChanged(route)
                }
            }
        }

        lifecycleScope.launch {
            repeatOnLifecycle(Lifecycle.State.STARTED) {
                PaceWalkService.captureLevelDb.collect { db ->
                    if (!isDebugPreviewMode) {
                        viewModel.onAudioLevelDb(db)
                    }
                }
            }
        }
    }

    private fun requestWalkPermissionsIfNeeded() {
        if (walkPermissionsRequested || isDebugPreviewMode) return
        val missing = buildList {
            if (!hasPermission(Manifest.permission.RECORD_AUDIO)) {
                add(Manifest.permission.RECORD_AUDIO)
            }
            if (
                Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
                !hasPermission(Manifest.permission.POST_NOTIFICATIONS)
            ) {
                add(Manifest.permission.POST_NOTIFICATIONS)
            }
            if (
                Build.VERSION.SDK_INT >= Build.VERSION_CODES.S &&
                !hasPermission(Manifest.permission.BLUETOOTH_CONNECT)
            ) {
                add(Manifest.permission.BLUETOOTH_CONNECT)
            }
        }
        if (missing.isEmpty()) return
        walkPermissionsRequested = true
        permissionLauncher.launch(missing.toTypedArray())
    }

    private fun bindWalkServiceIfNeeded() {
        if (isDebugPreviewMode || isServiceBound) return
        if (!lifecycle.currentState.isAtLeast(Lifecycle.State.STARTED)) return
        val serviceIntent = Intent(this, PaceWalkService::class.java)
        isServiceBound = runCatching {
            bindService(serviceIntent, walkServiceConnection, Context.BIND_AUTO_CREATE)
        }.getOrDefault(false)
    }

    private fun unbindWalkServiceIfBound() {
        if (!isServiceBound) return
        runCatching { unbindService(walkServiceConnection) }
        isServiceBound = false
        boundService = null
    }

    private fun syncWalkServiceWithState(state: PaceUiState) {
        syncWalkServiceWithState(
            ServiceSyncSnapshot(
                route = state.route,
                callSession = state.callSession,
                connectionState = state.connectionState,
                voicePhase = state.voicePhase,
                muted = state.muted,
                hasActiveGateway = viewModel.activeGateway.value != null,
            ),
        )
    }

    private fun syncWalkServiceWithState(snapshot: ServiceSyncSnapshot) {
        if (isDebugPreviewMode) return

        val shouldBind = snapshot.callSession == CallSessionState.ACTIVE ||
            snapshot.callSession == CallSessionState.RECONNECTING
        if (shouldBind) {
            bindWalkServiceIfNeeded()
        }

        val isCallActive = snapshot.route == AppRoute.WALK &&
            snapshot.callSession == CallSessionState.ACTIVE &&
            snapshot.connectionState == GatewayConnectionState.CONNECTED &&
            snapshot.voicePhase != VoicePhase.SETUP_NEEDED
        if (isCallActive) {
            val statusText = notificationStatusFor(snapshot.voicePhase)
            val muted = snapshot.muted || snapshot.voicePhase == VoicePhase.MUTED
            val standby = snapshot.voicePhase == VoicePhase.STANDBY
            val notificationKey = NotificationKey(statusText = statusText, muted = muted, standby = standby)

            val hasMicPermission = hasPermission(Manifest.permission.RECORD_AUDIO)
            if (hasMicPermission) {
                val running = walkForegroundRequested && PaceWalkService.isServiceRunning.value
                if (!running) {
                    if (lifecycle.currentState.isAtLeast(Lifecycle.State.STARTED)) {
                        PaceWalkService.startWalk(
                            context = this,
                            statusText = statusText,
                            muted = muted,
                            standby = standby,
                        )
                        walkForegroundRequested = true
                        lastNotificationKey = notificationKey
                    }
                } else if (lastNotificationKey != notificationKey) {
                    PaceWalkService.updateStatus(
                        context = this,
                        statusText = statusText,
                        muted = muted,
                        standby = standby,
                    )
                    lastNotificationKey = notificationKey
                }
            }

            val service = boundService
            val gateway = viewModel.activeGateway.value
            if (service != null && gateway != null && hasMicPermission) {
                service.audioEngine.setMuted(muted)
                if (!muted && !standby) {
                    service.audioEngine.tryReacquireAudioFocus()
                }
                service.startAudio(gateway)
            }
        } else {
            val shouldTearDown = snapshot.callSession == CallSessionState.IDLE ||
                snapshot.route == AppRoute.PAIR ||
                snapshot.connectionState == GatewayConnectionState.DISCONNECTED ||
                snapshot.connectionState == GatewayConnectionState.REVOKED ||
                snapshot.voicePhase == VoicePhase.SETUP_NEEDED
            if (shouldTearDown) {
                boundService?.stopAudio()
                lastNotificationKey = null
                if (walkForegroundRequested || PaceWalkService.isServiceRunning.value) {
                    PaceWalkService.stopWalk(this)
                    walkForegroundRequested = false
                }
            }
            if (
                snapshot.callSession == CallSessionState.IDLE ||
                snapshot.route == AppRoute.PAIR ||
                snapshot.connectionState == GatewayConnectionState.REVOKED
            ) {
                unbindWalkServiceIfBound()
            }
        }
    }

    private fun teardownWalkServiceForPreview() {
        networkMonitor?.stop()
        networkMonitor = null
        boundService?.stopAudio()
        lastNotificationKey = null
        unbindWalkServiceIfBound()
        if (walkForegroundRequested || PaceWalkService.isServiceRunning.value) {
            PaceWalkService.stopWalk(this)
            walkForegroundRequested = false
        }
    }

    private fun extractDebugPreviewScreen(intent: Intent?): String? {
        if (!BuildConfig.DEBUG) return null
        return intent?.getStringExtra(EXTRA_PREVIEW_SCREEN)?.trim()?.takeIf { it.isNotEmpty() }
    }

    private fun hasPermission(permission: String): Boolean =
        ContextCompat.checkSelfPermission(this, permission) == PackageManager.PERMISSION_GRANTED

    private fun notificationStatusFor(phase: VoicePhase): String = when (phase) {
        VoicePhase.LISTENING,
        VoicePhase.ACTIVE,
        -> "Listening"
        VoicePhase.SPEAKING -> "Speaking"
        VoicePhase.THINKING -> "Thinking"
        VoicePhase.MUTED -> "Muted"
        VoicePhase.STANDBY -> "Standby"
        VoicePhase.ENROLLING -> "Enrolling voice"
        VoicePhase.CONNECTING -> "Connecting"
        VoicePhase.SETUP_NEEDED -> "Setup needed"
        VoicePhase.REVOKED -> "Device revoked"
        VoicePhase.DISCONNECTED -> "Disconnected"
    }

    companion object {
        const val EXTRA_PREVIEW_SCREEN = "preview_screen"
    }
}
