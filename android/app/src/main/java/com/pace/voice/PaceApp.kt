package com.pace.voice

import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.pace.voice.data.AppRoute
import com.pace.voice.data.SheetTab
import com.pace.voice.ui.components.VaulBackdropContainer
import com.pace.voice.ui.screens.ModelsAudioSheet
import com.pace.voice.ui.screens.PairScreen
import com.pace.voice.ui.screens.SetupKeysScreen
import com.pace.voice.ui.screens.WalkScreen
import com.pace.voice.ui.theme.PaceColors
import com.pace.voice.ui.theme.PaceTheme

@Composable
fun PaceApp(
    viewModel: PaceViewModel,
    modifier: Modifier = Modifier,
) {
    val state by viewModel.uiState.collectAsStateWithLifecycle()
    val isSheetOpen by viewModel.isSheetOpen.collectAsStateWithLifecycle()
    val keyStatusFeedback by viewModel.keyStatusFeedback.collectAsStateWithLifecycle()
    val savingProvider by viewModel.savingProvider.collectAsStateWithLifecycle()
    val pairingError by viewModel.pairingError.collectAsStateWithLifecycle()
    val isPairing by viewModel.isPairing.collectAsStateWithLifecycle()

    var sheetProgress by remember { mutableFloatStateOf(0f) }

    PaceTheme {
        if (!state.isInitialized) {
            Box(
                modifier = modifier
                    .fillMaxSize()
                    .background(PaceColors.Canvas),
            )
            return@PaceTheme
        }

        Box(modifier = modifier.fillMaxSize()) {
            VaulBackdropContainer(
                sheetProgress = sheetProgress,
                modifier = Modifier.fillMaxSize(),
            ) {
                when (state.route) {
                    AppRoute.PAIR -> {
                        PairScreen(
                            isPairing = isPairing,
                            pairingError = pairingError,
                            onSubmitPairingInput = { rawUriOrHostId, manualCode ->
                                viewModel.pairWithInput(rawUriOrHostId, manualCode)
                            },
                            onClearError = viewModel::clearError,
                        )
                    }

                    AppRoute.SETUP_KEYS -> {
                        SetupKeysScreen(
                            state = state,
                            keyStatusFeedback = keyStatusFeedback,
                            savingProvider = savingProvider,
                            onSaveApiKey = { provider, apiKey ->
                                viewModel.saveApiKey(provider, apiKey)
                            },
                            onDeleteApiKey = viewModel::deleteApiKey,
                            onOpenModelsSheet = { viewModel.openSheet(SheetTab.AUDIO) },
                            onEnsureAssets = { viewModel.ensureAssets() },
                            onCancelAssets = { viewModel.cancelAssets() },
                            onStartWalking = viewModel::finishSetupAndWalk,
                            onBackToWalk = if (!state.setupPending) {
                                { viewModel.openRoute(AppRoute.WALK) }
                            } else {
                                null
                            },
                        )
                    }

                    AppRoute.WALK -> {
                        WalkScreen(
                            state = state,
                            onToggleMute = viewModel::toggleMute,
                            onPrimaryAction = viewModel::handlePrimaryDockAction,
                            onOpenModels = { viewModel.openSheet(SheetTab.AUDIO) },
                            onJoinCall = viewModel::joinCall,
                            onLeaveCall = viewModel::leaveCall,
                            onPairAgain = viewModel::unpairAndReset,
                            onCancelAssetDownload = { viewModel.cancelAssets() },
                            onOpenSetup = { viewModel.openRoute(AppRoute.SETUP_KEYS) },
                            onDismissError = viewModel::clearError,
                            onDismissNotice = viewModel::clearNotice,
                        )
                    }
                }
            }

            ModelsAudioSheet(
                visible = isSheetOpen,
                state = state,
                onDismiss = viewModel::closeSheet,
                onSheetProgressChange = { progress -> sheetProgress = progress },
                onSelectTab = viewModel::selectSheetTab,
                onSelectCategory = viewModel::selectModelCategory,
                onSelectListeningMode = viewModel::setListeningMode,
                onSelectNoiseSuppression = viewModel::setNoiseSuppression,
                onRefreshCatalog = { viewModel.refreshCatalog(refreshLive = true) },
                onSelectAgentModel = viewModel::selectAgentModel,
                onSelectSttModel = viewModel::selectSttModel,
                onSelectTtsModel = viewModel::selectTtsModel,
                onBrowseWorkspaces = { path -> viewModel.browseWorkspaces(path) },
                onSelectWorkspace = viewModel::selectWorkspace,
                onOpenApiKeys = {
                    viewModel.closeSheet()
                    viewModel.openRoute(AppRoute.SETUP_KEYS)
                },
                onStartEnrollment = { viewModel.startEnrollment() },
                onCancelEnrollment = viewModel::cancelEnrollment,
                onResetEnrollment = { viewModel.resetEnrollment() },
                onRefreshDevices = viewModel::refreshDevices,
                onRevokeDevice = viewModel::revokeDevice,
                onJoinCall = viewModel::joinCall,
                onLeaveCall = viewModel::leaveCall,
                onUnpair = viewModel::unpairAndReset,
                onDismissError = viewModel::clearError,
            )
        }
    }
}
