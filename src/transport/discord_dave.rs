//! Discord Voice DAVE E2EE transport (`songbird 0.6.1` + `davey` + `serenity 0.12.5`)
//! with owner-allowlisted `VoiceTick` receive, synthetic silence feeding for VAD commit,
//! anti-aliased `rubato` 48 kHz -> 16 kHz resampling, DAVE receive-health watchdog,
//! `RawAdapter` playback with instant `TrackHandle::stop()` barge-in, and companion text cards.

#[cfg(feature = "discord-dave")]
use crate::backend::{ConversationBackend, ConversationEvent, HydratedApproval};
#[cfg(feature = "discord-dave")]
use crate::config::{DiscordConfig, ListeningMode};
#[cfg(feature = "discord-dave")]
use crate::speech::vad::IngressAudio;
#[cfg(feature = "discord-dave")]
use crate::voice_loop::{CompanionNotice, OutboundTurn, PipelineControl};
#[cfg(feature = "discord-dave")]
use anyhow::{Context, Result, bail};
#[cfg(feature = "discord-dave")]
use rubato::{FftFixedInOut, Resampler};
#[cfg(feature = "discord-dave")]
use serenity::{
    all::{
        ButtonStyle, ChannelId, CommandOptionType, CreateActionRow, CreateButton, CreateCommand,
        CreateCommandOption, CreateEmbed, CreateInteractionResponse,
        CreateInteractionResponseMessage, CreateMessage, GuildId, Interaction, Ready, VoiceState,
    },
    client::{Context as SerenityContext, EventHandler as SerenityEventHandler},
    model::gateway::GatewayIntents,
};
#[cfg(feature = "discord-dave")]
use songbird::{
    Config as SongbirdConfig, CoreEvent, Event, EventContext, EventHandler as VoiceEventHandler,
    SerenityInit, TrackEvent,
    driver::{DecodeConfig, DecodeMode, MixMode},
    events::context_data::VoiceTick,
    input::{Input, RawAdapter},
    model::payload::{ClientDisconnect, Speaking},
    tracks::TrackHandle,
};
#[cfg(feature = "discord-dave")]
use std::collections::{HashMap, HashSet};
#[cfg(feature = "discord-dave")]
use std::num::NonZeroU8;
#[cfg(feature = "discord-dave")]
use std::str::FromStr;
#[cfg(feature = "discord-dave")]
use std::sync::Arc;
#[cfg(feature = "discord-dave")]
use std::time::{Duration, Instant};
#[cfg(feature = "discord-dave")]
use tokio::sync::{Mutex, mpsc};
#[cfg(feature = "discord-dave")]
use tokio_util::sync::CancellationToken;

/// Recommended non-privileged OAuth2 bot permissions bitmask:
/// VIEW_CHANNEL | SEND_MESSAGES | EMBED_LINKS | ATTACH_FILES | READ_MESSAGE_HISTORY
/// | CONNECT | SPEAK | USE_VAD | SEND_MESSAGES_IN_THREADS.
#[allow(dead_code)]
pub const DISCORD_RECOMMENDED_PERMISSIONS: u64 = 274_914_724_864;

/// Strictly non-privileged gateway intents: GUILDS | GUILD_VOICE_STATES (129).
#[cfg(feature = "discord-dave")]
pub fn pace_gateway_intents() -> GatewayIntents {
    GatewayIntents::GUILDS | GatewayIntents::GUILD_VOICE_STATES
}

#[allow(dead_code)]
pub fn build_discord_invite_url(application_id: u64) -> String {
    format!(
        "https://discord.com/oauth2/authorize?client_id={application_id}&permissions={DISCORD_RECOMMENDED_PERMISSIONS}&integration_type=0&scope=bot+applications.commands"
    )
}

/// Honest readiness reporting for Discord Voice DAVE E2EE.
pub struct DiscordDaveTransport;

impl DiscordDaveTransport {
    pub fn is_ready() -> bool {
        cfg!(feature = "discord-dave")
    }
}

/// Fail-closed SSRC -> Discord User ID mapping with owner allowlist enforcement.
#[cfg_attr(not(feature = "discord-dave"), allow(dead_code))]
#[derive(Debug, Default)]
pub struct SsrcAllowlist {
    allowed_users: std::collections::HashSet<u64>,
    ssrc_to_user: std::collections::HashMap<u32, u64>,
    user_to_ssrc: std::collections::HashMap<u64, u32>,
}

#[cfg_attr(not(feature = "discord-dave"), allow(dead_code))]
impl SsrcAllowlist {
    pub fn new(allowed_users: impl IntoIterator<Item = u64>) -> Self {
        Self {
            allowed_users: allowed_users.into_iter().collect(),
            ssrc_to_user: std::collections::HashMap::new(),
            user_to_ssrc: std::collections::HashMap::new(),
        }
    }

    pub fn clear(&mut self) {
        self.ssrc_to_user.clear();
        self.user_to_ssrc.clear();
    }

    pub fn bind_ssrc(&mut self, ssrc: u32, user_id: u64) {
        if let Some(old_ssrc) = self.user_to_ssrc.insert(user_id, ssrc)
            && old_ssrc != ssrc
        {
            self.ssrc_to_user.remove(&old_ssrc);
        }
        self.ssrc_to_user.insert(ssrc, user_id);
    }

    pub fn remove_user(&mut self, user_id: u64) {
        if let Some(old_ssrc) = self.user_to_ssrc.remove(&user_id) {
            self.ssrc_to_user.remove(&old_ssrc);
        }
    }

    pub fn is_ssrc_allowed(&self, ssrc: u32) -> Option<u64> {
        let &uid = self.ssrc_to_user.get(&ssrc)?;
        if self.allowed_users.contains(&uid) {
            Some(uid)
        } else {
            None
        }
    }
}

/// Feeds synthetic 20 ms zero-PCM frames whenever Discord stops sending packets
/// (after 5 Opus silence frames / DTX) so PACE's Silero VAD + Smart Turn commit timers fire.
#[cfg_attr(not(feature = "discord-dave"), allow(dead_code))]
#[derive(Debug)]
pub struct SilenceFeeder {
    remaining_ticks: usize,
    max_ticks_after_speech: usize,
}

#[cfg_attr(not(feature = "discord-dave"), allow(dead_code))]
impl SilenceFeeder {
    pub fn new(max_silence_ms: usize) -> Self {
        Self {
            remaining_ticks: 0,
            max_ticks_after_speech: (max_silence_ms / 20).max(1),
        }
    }

    pub fn on_voice_frame(&mut self) {
        self.remaining_ticks = self.max_ticks_after_speech;
    }

    pub fn on_silent_tick(&mut self) -> Option<Vec<i16>> {
        if self.remaining_ticks > 0 {
            self.remaining_ticks -= 1;
            // 20 ms at 16 kHz mono = 320 zero samples.
            Some(vec![0i16; 320])
        } else {
            None
        }
    }
}

/// Bounded watchdog mitigating Songbird 0.6.1 DAVE silent receive stalls (upstream issue #310).
#[cfg_attr(not(feature = "discord-dave"), allow(dead_code))]
#[derive(Debug)]
pub struct DaveReceiveWatchdog {
    last_speaking_at: Option<std::time::Instant>,
    last_pcm_at: Option<std::time::Instant>,
    rejoin_attempts: u32,
    max_rejoins: u32,
    stall_threshold: std::time::Duration,
}

#[cfg_attr(not(feature = "discord-dave"), allow(dead_code))]
impl DaveReceiveWatchdog {
    pub fn new(stall_threshold: std::time::Duration, max_rejoins: u32) -> Self {
        Self {
            last_speaking_at: None,
            last_pcm_at: None,
            rejoin_attempts: 0,
            max_rejoins,
            stall_threshold,
        }
    }

    pub fn note_speaking(&mut self, now: std::time::Instant) {
        if self.last_speaking_at.is_none() {
            self.last_speaking_at = Some(now);
        }
    }

    pub fn note_pcm(&mut self, now: std::time::Instant) {
        self.last_pcm_at = Some(now);
        self.last_speaking_at = None;
        self.rejoin_attempts = 0;
    }

    pub fn should_rejoin(&mut self, now: std::time::Instant) -> bool {
        if self.rejoin_attempts >= self.max_rejoins {
            return false;
        }
        let Some(spk) = self.last_speaking_at else {
            return false;
        };
        let pcm_after_spk = self.last_pcm_at.is_some_and(|p| p >= spk);
        if !pcm_after_spk && now.duration_since(spk) >= self.stall_threshold {
            self.rejoin_attempts += 1;
            self.last_speaking_at = None;
            return true;
        }
        false
    }
}

/// Anti-aliased 48 kHz stereo -> 16 kHz mono resampler backed by `rubato 0.16`
/// when `discord-dave` is enabled (pure-Rust decimation fallback when compiled without it).
#[cfg(feature = "discord-dave")]
pub struct Stereo48kToMono16k {
    resampler: FftFixedInOut<f32>,
    pending_mono_48k: Vec<f32>,
    chunk_in: usize,
}

#[cfg(feature = "discord-dave")]
impl Stereo48kToMono16k {
    pub fn new() -> Result<Self> {
        let chunk_in = 960usize; // 20 ms at 48 kHz
        let resampler = FftFixedInOut::<f32>::new(48_000, 16_000, chunk_in, 1)
            .context("Failed to construct rubato 48k->16k resampler")?;
        Ok(Self {
            resampler,
            pending_mono_48k: Vec::with_capacity(chunk_in * 2),
            chunk_in,
        })
    }

    pub fn process_interleaved(&mut self, stereo_48k: &[i16]) -> Vec<i16> {
        for pair in stereo_48k.as_chunks::<2>().0 {
            let mono = ((pair[0] as f32 + pair[1] as f32) * 0.5) / 32_768.0;
            self.pending_mono_48k.push(mono);
        }
        let mut out = Vec::new();
        while self.pending_mono_48k.len() >= self.chunk_in {
            let block: Vec<f32> = self.pending_mono_48k.drain(..self.chunk_in).collect();
            if let Ok(resampled) = self.resampler.process(&[block], None)
                && let Some(ch0) = resampled.first()
            {
                for &s in ch0 {
                    out.push((s * 32_767.0).round().clamp(-32_767.0, 32_767.0) as i16);
                }
            }
        }
        out
    }

    pub fn reset(&mut self) {
        self.pending_mono_48k.clear();
        self.resampler.reset();
    }
}

#[cfg(not(feature = "discord-dave"))]
#[allow(dead_code)]
pub fn downsample_48k_stereo_to_16k_mono_fallback(stereo_48k: &[i16]) -> Vec<i16> {
    let mut mono = Vec::with_capacity(stereo_48k.len() / 2);
    for pair in stereo_48k.as_chunks::<2>().0 {
        mono.push(((pair[0] as i32 + pair[1] as i32) / 2) as i16);
    }
    let mut out = Vec::with_capacity(mono.len() / 3);
    for tri in mono.as_chunks::<3>().0 {
        out.push(((tri[0] as i32 + tri[1] as i32 + tri[2] as i32) / 3) as i16);
    }
    out
}

#[cfg(feature = "discord-dave")]
enum AudioIngressEvent {
    OwnerPcm { pcm_48k_stereo: Vec<i16> },
    OwnerSpeaking,
    SilentTick,
    Reset { reconnected: bool },
}

#[cfg(feature = "discord-dave")]
#[derive(Clone)]
struct PaceVoiceReceiver {
    inner: Arc<PaceReceiverInner>,
}

#[cfg(feature = "discord-dave")]
struct PaceReceiverInner {
    allowlist: std::sync::Mutex<SsrcAllowlist>,
    ingress_tx: mpsc::Sender<AudioIngressEvent>,
}

#[cfg(feature = "discord-dave")]
#[serenity::async_trait]
impl VoiceEventHandler for PaceVoiceReceiver {
    async fn act(&self, ctx: &EventContext<'_>) -> Option<Event> {
        match ctx {
            EventContext::DriverConnect(_) => {
                if let Ok(mut al) = self.inner.allowlist.lock() {
                    al.clear();
                }
                let _ = self
                    .inner
                    .ingress_tx
                    .try_send(AudioIngressEvent::Reset { reconnected: false });
            }
            EventContext::DriverReconnect(_) => {
                if let Ok(mut al) = self.inner.allowlist.lock() {
                    al.clear();
                }
                let _ = self
                    .inner
                    .ingress_tx
                    .try_send(AudioIngressEvent::Reset { reconnected: true });
            }
            EventContext::SpeakingStateUpdate(Speaking {
                ssrc,
                user_id: Some(uid),
                speaking,
                ..
            }) => {
                let raw_uid = uid.0;
                let allowed = self.inner.allowlist.lock().ok().is_some_and(|mut al| {
                    al.bind_ssrc(*ssrc, raw_uid);
                    al.is_ssrc_allowed(*ssrc).is_some()
                });
                if allowed && !speaking.is_empty() {
                    let _ = self
                        .inner
                        .ingress_tx
                        .try_send(AudioIngressEvent::OwnerSpeaking);
                }
            }
            EventContext::ClientDisconnect(ClientDisconnect { user_id, .. }) => {
                if let Ok(mut al) = self.inner.allowlist.lock() {
                    al.remove_user(user_id.0);
                }
            }
            EventContext::VoiceTick(VoiceTick { speaking, .. }) => {
                let mut heard_allowed = false;
                if let Ok(al) = self.inner.allowlist.lock() {
                    for (ssrc, voice_data) in speaking {
                        if al.is_ssrc_allowed(*ssrc).is_none() {
                            continue;
                        }
                        if let Some(pcm) = &voice_data.decoded_voice
                            && !pcm.is_empty()
                        {
                            heard_allowed = true;
                            let _ = self.inner.ingress_tx.try_send(AudioIngressEvent::OwnerPcm {
                                pcm_48k_stereo: pcm.clone(),
                            });
                        }
                    }
                }
                if !heard_allowed {
                    let _ = self
                        .inner
                        .ingress_tx
                        .try_send(AudioIngressEvent::SilentTick);
                }
            }
            _ => {}
        }
        None
    }
}

#[cfg(feature = "discord-dave")]
struct PaceDiscordHandler {
    cfg: DiscordConfig,
    allowed_users: HashSet<u64>,
    active_channel: Arc<Mutex<Option<(GuildId, ChannelId)>>>,
    active_track: Arc<Mutex<Option<TrackHandle>>>,
    ingress_tx: mpsc::Sender<AudioIngressEvent>,
    call_started_tx: mpsc::UnboundedSender<()>,
    control_tx: mpsc::UnboundedSender<PipelineControl>,
    unmute_opens_window: bool,
    pending_approvals: Arc<Mutex<HashMap<String, HydratedApproval>>>,
    backend: Arc<dyn ConversationBackend>,
    http_slot: Arc<Mutex<Option<Arc<serenity::http::Http>>>>,
    songbird_slot: Arc<Mutex<Option<Arc<songbird::Songbird>>>>,
    verbose: bool,
}

#[cfg(feature = "discord-dave")]
impl PaceDiscordHandler {
    async fn join_channel(
        &self,
        ctx: &SerenityContext,
        guild_id: GuildId,
        channel_id: ChannelId,
    ) -> Result<()> {
        let manager = songbird::get(ctx)
            .await
            .context("Songbird voice client not registered")?;
        let call_lock = manager.join(guild_id, channel_id).await?;
        let receiver = PaceVoiceReceiver {
            inner: Arc::new(PaceReceiverInner {
                allowlist: std::sync::Mutex::new(SsrcAllowlist::new(
                    self.allowed_users.iter().copied(),
                )),
                ingress_tx: self.ingress_tx.clone(),
            }),
        };
        {
            let mut handler = call_lock.lock().await;
            handler.remove_all_global_events();
            handler.add_global_event(CoreEvent::DriverConnect.into(), receiver.clone());
            handler.add_global_event(CoreEvent::DriverReconnect.into(), receiver.clone());
            handler.add_global_event(CoreEvent::SpeakingStateUpdate.into(), receiver.clone());
            handler.add_global_event(CoreEvent::ClientDisconnect.into(), receiver.clone());
            handler.add_global_event(CoreEvent::VoiceTick.into(), receiver);
        }
        *self.active_channel.lock().await = Some((guild_id, channel_id));
        let _ = self.call_started_tx.send(());
        if self.verbose {
            eprintln!("[pace:discord] joined voice channel {channel_id} in guild {guild_id}");
        }
        Ok(())
    }

    async fn leave_guild(&self, ctx: &SerenityContext, guild_id: GuildId) {
        if let Some(prev) = self.active_track.lock().await.take() {
            let _ = prev.stop();
        }
        if let Some(manager) = songbird::get(ctx).await {
            let _ = manager.leave(guild_id).await;
        }
        let mut active = self.active_channel.lock().await;
        if active.is_some_and(|(g, _)| g == guild_id) {
            *active = None;
        }
        if self.verbose {
            eprintln!("[pace:discord] left voice channel in guild {guild_id}");
        }
    }
}

#[cfg(feature = "discord-dave")]
#[serenity::async_trait]
impl SerenityEventHandler for PaceDiscordHandler {
    async fn ready(&self, ctx: SerenityContext, ready: Ready) {
        *self.http_slot.lock().await = Some(ctx.http.clone());
        *self.songbird_slot.lock().await = songbird::get(&ctx).await;
        if self.verbose {
            eprintln!("[pace:discord] connected as {}", ready.user.name);
        }
        if let Some(gid) = self.cfg.guild_id {
            let commands = vec![
                CreateCommand::new("join").description("Have PACE join your current voice channel"),
                CreateCommand::new("leave").description("Disconnect PACE from voice"),
                CreateCommand::new("status").description("Show active coding agent threads"),
                CreateCommand::new("mode")
                    .description("Switch PACE intentional-voice listening mode")
                    .add_option(
                        CreateCommandOption::new(
                            CommandOptionType::String,
                            "mode",
                            "Listening mode",
                        )
                        .required(true)
                        .add_string_choice("voiceprint-smart", "voiceprint-smart")
                        .add_string_choice("wake-window", "wake-window")
                        .add_string_choice("open-filtered", "open-filtered"),
                    ),
                CreateCommand::new("listen").description("Open the active listening window now"),
                CreateCommand::new("standby").description("Return PACE to standby listening"),
                CreateCommand::new("enroll")
                    .description("Start 5-clip live voiceprint enrollment in voice")
                    .add_option(
                        CreateCommandOption::new(
                            CommandOptionType::String,
                            "profile",
                            "Voiceprint profile name (default: default)",
                        )
                        .required(false),
                    ),
            ];
            if let Err(e) = GuildId::new(gid).set_commands(&ctx.http, commands).await
                && self.verbose
            {
                eprintln!("[pace:discord] failed to register guild slash commands: {e}");
            }
        }
    }

    async fn voice_state_update(
        &self,
        ctx: SerenityContext,
        old: Option<VoiceState>,
        new: VoiceState,
    ) {
        if !self.allowed_users.contains(&new.user_id.get()) {
            return;
        }
        let was_self_muted = old.as_ref().is_some_and(|o| o.self_mute);
        let Some(guild_id) = new.guild_id.or_else(|| old.and_then(|o| o.guild_id)) else {
            return;
        };
        if let Some(cfg_gid) = self.cfg.guild_id
            && guild_id.get() != cfg_gid
        {
            return;
        }
        if self.unmute_opens_window && was_self_muted && !new.self_mute {
            let _ = self.control_tx.send(PipelineControl::OpenActiveWindow);
        }

        let mut joined_this_event = false;
        if let Some(chan_id) = new.channel_id {
            let matches_target = self
                .cfg
                .voice_channel_id
                .is_none_or(|target| target == chan_id.get());
            if self.cfg.auto_join && matches_target {
                joined_this_event = true;
                let already_there = *self.active_channel.lock().await == Some((guild_id, chan_id));
                if !already_there
                    && let Err(e) = self.join_channel(&ctx, guild_id, chan_id).await
                    && self.verbose
                {
                    eprintln!("[pace:discord] auto-join error: {e}");
                }
            }
        }
        if !joined_this_event && self.cfg.auto_leave_when_empty {
            let bot_chan = (*self.active_channel.lock().await)
                .filter(|(g, _)| *g == guild_id)
                .map(|(_, c)| c);
            if let Some(bc) = bot_chan
                && new.channel_id != Some(bc)
            {
                let any_owner_left = ctx.cache.guild(guild_id).is_some_and(|g| {
                    g.voice_states.values().any(|vs| {
                        vs.channel_id == Some(bc) && self.allowed_users.contains(&vs.user_id.get())
                    })
                });
                if !any_owner_left {
                    self.leave_guild(&ctx, guild_id).await;
                }
            }
        }
    }

    async fn interaction_create(&self, ctx: SerenityContext, interaction: Interaction) {
        match interaction {
            Interaction::Command(cmd) => {
                if !self.allowed_users.contains(&cmd.user.id.get()) {
                    let _ = cmd
                        .create_response(
                            &ctx.http,
                            CreateInteractionResponse::Message(
                                CreateInteractionResponseMessage::new()
                                    .content("Not authorized for this PACE instance.")
                                    .ephemeral(true),
                            ),
                        )
                        .await;
                    return;
                }
                let reply = match cmd.data.name.as_str() {
                    "join" => {
                        let target = cmd.guild_id.and_then(|gid| {
                            ctx.cache.guild(gid).and_then(|g| {
                                g.voice_states
                                    .get(&cmd.user.id)
                                    .and_then(|vs| vs.channel_id)
                                    .map(|cid| (gid, cid))
                            })
                        });
                        match target {
                            Some((gid, cid)) => match self.join_channel(&ctx, gid, cid).await {
                                Ok(()) => format!("Joined <#{}>.", cid.get()),
                                Err(e) => format!("Failed to join: {e}"),
                            },
                            None => "Join a voice channel first, then run `/join`.".to_string(),
                        }
                    }
                    "leave" => {
                        if let Some(gid) = cmd.guild_id {
                            self.leave_guild(&ctx, gid).await;
                            "Left the voice channel.".to_string()
                        } else {
                            "Not in a server.".to_string()
                        }
                    }
                    "status" => self
                        .backend
                        .status_summary()
                        .await
                        .unwrap_or_else(|e| format!("Status unavailable: {e}")),
                    "mode" => {
                        let mode_raw = cmd
                            .data
                            .options
                            .iter()
                            .find(|o| o.name == "mode")
                            .and_then(|o| o.value.as_str())
                            .unwrap_or("");
                        match ListeningMode::from_str(mode_raw) {
                            Ok(mode) => {
                                let _ = self.control_tx.send(PipelineControl::SetMode(mode));
                                format!("Listening mode switched to **{mode}**.")
                            }
                            Err(e) => format!("Invalid mode: {e}"),
                        }
                    }
                    "listen" => {
                        let _ = self.control_tx.send(PipelineControl::OpenActiveWindow);
                        "Active listening window opened.".to_string()
                    }
                    "standby" => {
                        let _ = self.control_tx.send(PipelineControl::EnterStandby);
                        "PACE entered standby listening.".to_string()
                    }
                    "enroll" => {
                        let profile = cmd
                            .data
                            .options
                            .iter()
                            .find(|o| o.name == "profile")
                            .and_then(|o| o.value.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .unwrap_or("default")
                            .to_string();
                        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
                        if self
                            .control_tx
                            .send(PipelineControl::StartEnrollment {
                                profile: profile.clone(),
                                reply_tx,
                            })
                            .is_err()
                        {
                            "Voice pipeline is not running.".to_string()
                        } else {
                            let http_bg = ctx.http.clone();
                            let follow_cid = self
                                .cfg
                                .companion_text_channel_id
                                .map(ChannelId::new)
                                .unwrap_or(cmd.channel_id);
                            tokio::spawn(async move {
                                if let Ok(res) = reply_rx.await {
                                    let msg = match res {
                                        Ok(summary) => {
                                            format!("Voice enrollment complete: {summary}")
                                        }
                                        Err(e) => format!("Voice enrollment failed: {e}"),
                                    };
                                    let _ = follow_cid.say(&http_bg, msg).await;
                                }
                            });
                            format!(
                                "Started 5-clip voice enrollment for profile **{profile}** in voice. Speak 5 short sentences when prompted."
                            )
                        }
                    }
                    _ => "Unknown command.".to_string(),
                };
                let _ = cmd
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new().content(reply),
                        ),
                    )
                    .await;
            }
            Interaction::Component(comp) => {
                if !self.allowed_users.contains(&comp.user.id.get()) {
                    let _ = comp
                        .create_response(
                            &ctx.http,
                            CreateInteractionResponse::Message(
                                CreateInteractionResponseMessage::new()
                                    .content("Not authorized.")
                                    .ephemeral(true),
                            ),
                        )
                        .await;
                    return;
                }
                let custom = comp.data.custom_id.as_str();
                let (decision, req_id) = if let Some(rid) = custom.strip_prefix("approve_once:") {
                    ("accept", rid)
                } else if let Some(rid) = custom.strip_prefix("decline:") {
                    ("decline", rid)
                } else {
                    return;
                };
                let appr_opt = self.pending_approvals.lock().await.get(req_id).cloned();
                let msg = match appr_opt {
                    Some(appr) => {
                        match self
                            .backend
                            .respond_approval(&appr.thread_id, &appr.request_id, decision)
                            .await
                        {
                            Ok(()) => {
                                self.pending_approvals.lock().await.remove(&appr.request_id);
                                if decision == "accept" {
                                    format!("Approved once for **{}**.", appr.thread_title)
                                } else {
                                    format!("Declined command for **{}**.", appr.thread_title)
                                }
                            }
                            Err(e) => format!("Failed to respond: {e}"),
                        }
                    }
                    None => "That approval request is no longer pending.".to_string(),
                };
                let _ = comp
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::UpdateMessage(
                            CreateInteractionResponseMessage::new()
                                .content(msg)
                                .components(Vec::new()),
                        ),
                    )
                    .await;
            }
            _ => {}
        }
    }
}

#[cfg(feature = "discord-dave")]
#[allow(clippy::too_many_arguments)]
pub async fn serve_discord_daemon(
    cfg: DiscordConfig,
    bot_token: String,
    shutdown: CancellationToken,
    in_tx: mpsc::UnboundedSender<IngressAudio>,
    mut out_rx: mpsc::UnboundedReceiver<OutboundTurn>,
    call_started_tx: mpsc::UnboundedSender<()>,
    control_tx: mpsc::UnboundedSender<PipelineControl>,
    unmute_opens_window: bool,
    backend: Arc<dyn ConversationBackend>,
    verbose: bool,
) -> Result<()> {
    if cfg.allowed_user_ids.is_empty() {
        bail!(
            "discord.allowed_user_ids is empty; refusing to start Discord voice daemon without an owner allowlist"
        );
    }

    let allowed_users: HashSet<u64> = cfg.allowed_user_ids.iter().copied().collect();
    let (ingress_tx, mut ingress_rx) = mpsc::channel::<AudioIngressEvent>(256);
    let active_channel: Arc<Mutex<Option<(GuildId, ChannelId)>>> = Arc::new(Mutex::new(None));
    let active_track: Arc<Mutex<Option<TrackHandle>>> = Arc::new(Mutex::new(None));
    let http_slot: Arc<Mutex<Option<Arc<serenity::http::Http>>>> = Arc::new(Mutex::new(None));
    let songbird_slot: Arc<Mutex<Option<Arc<songbird::Songbird>>>> = Arc::new(Mutex::new(None));
    let initial_pending: HashMap<String, HydratedApproval> = backend
        .pending_approvals()
        .await
        .into_iter()
        .map(|a| (a.request_id.clone(), a))
        .collect();
    let pending_approvals: Arc<Mutex<HashMap<String, HydratedApproval>>> =
        Arc::new(Mutex::new(initial_pending));

    let appr_task = {
        let mut ev_rx = backend.subscribe_events();
        let pa = pending_approvals.clone();
        let sd = shutdown.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = sd.cancelled() => break,
                    ev = ev_rx.recv() => match ev {
                        Ok(ConversationEvent::ApprovalPending(appr)) => {
                            pa.lock().await.insert(appr.request_id.clone(), appr);
                        }
                        Ok(ConversationEvent::ApprovalCleared { request_id }) => {
                            pa.lock().await.remove(&request_id);
                        }
                        Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        })
    };

    // Dedicated audio ingress task: anti-aliased resampling, synthetic silence feeding, DAVE watchdog.
    let in_tx_bg = in_tx.clone();
    let sd_in = shutdown.clone();
    let active_ch_wd = active_channel.clone();
    let sb_wd = songbird_slot.clone();
    let http_wd = http_slot.clone();
    let comp_chan_wd = cfg.companion_text_channel_id;
    let call_started_wd = call_started_tx.clone();
    let ingress_tx_wd = ingress_tx.clone();
    let allowed_wd = allowed_users.clone();
    let ingress_task = tokio::spawn(async move {
        let mut resampler = match Stereo48kToMono16k::new() {
            Ok(r) => r,
            Err(e) => {
                eprintln!("[pace:discord] resampler init failed: {e}");
                return;
            }
        };
        let mut silence = SilenceFeeder::new(3_500);
        let mut watchdog = DaveReceiveWatchdog::new(Duration::from_secs(5), 3);

        loop {
            tokio::select! {
                biased;
                _ = sd_in.cancelled() => break,
                ev = ingress_rx.recv() => {
                    let Some(ev) = ev else { break };
                    match ev {
                        AudioIngressEvent::Reset { reconnected } => {
                            resampler.reset();
                            silence = SilenceFeeder::new(3_500);
                            if reconnected && verbose {
                                eprintln!("[pace:discord] voice driver reconnected; reset resampler & VAD");
                            }
                        }
                        AudioIngressEvent::OwnerSpeaking => {
                            watchdog.note_speaking(Instant::now());
                        }
                        AudioIngressEvent::OwnerPcm { pcm_48k_stereo } => {
                            watchdog.note_pcm(Instant::now());
                            silence.on_voice_frame();
                            let mono_16k = resampler.process_interleaved(&pcm_48k_stereo);
                            if !mono_16k.is_empty() {
                                let _ = in_tx_bg.send(IngressAudio::live(mono_16k));
                            }
                        }
                        AudioIngressEvent::SilentTick => {
                            if let Some(zeros) = silence.on_silent_tick() {
                                let _ = in_tx_bg.send(IngressAudio::synthetic_silence(zeros));
                            }
                            if watchdog.should_rejoin(Instant::now()) {
                                if verbose {
                                    eprintln!("[pace:discord] DAVE receive stall detected; attempting bounded rejoin");
                                }
                                let target = *active_ch_wd.lock().await;
                                let mgr = sb_wd.lock().await.clone();
                                if let (Some((gid, cid)), Some(manager)) = (target, mgr) {
                                    let _ = manager.leave(gid).await;
                                    tokio::time::sleep(Duration::from_millis(400)).await;
                                    if let Ok(call_lock) = manager.join(gid, cid).await {
                                        let receiver = PaceVoiceReceiver {
                                            inner: Arc::new(PaceReceiverInner {
                                                allowlist: std::sync::Mutex::new(
                                                    SsrcAllowlist::new(allowed_wd.iter().copied()),
                                                ),
                                                ingress_tx: ingress_tx_wd.clone(),
                                            }),
                                        };
                                        let mut h = call_lock.lock().await;
                                        h.remove_all_global_events();
                                        h.add_global_event(CoreEvent::DriverConnect.into(), receiver.clone());
                                        h.add_global_event(CoreEvent::DriverReconnect.into(), receiver.clone());
                                        h.add_global_event(CoreEvent::SpeakingStateUpdate.into(), receiver.clone());
                                        h.add_global_event(CoreEvent::ClientDisconnect.into(), receiver.clone());
                                        h.add_global_event(CoreEvent::VoiceTick.into(), receiver);
                                        drop(h);
                                        let _ = call_started_wd.send(());
                                    }
                                    if let Some(http) = http_wd.lock().await.clone() {
                                        let notice_cid = comp_chan_wd.map(ChannelId::new).unwrap_or(cid);
                                        let _ = notice_cid.say(&http, "Reconnected voice after detecting a DAVE audio stall.").await;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    });

    // Outbound TTS playout + companion text channel card task.
    let sd_out = shutdown.clone();
    let active_ch_out = active_channel.clone();
    let active_track_out = active_track.clone();
    let sb_out = songbird_slot.clone();
    let http_out = http_slot.clone();
    let comp_chan_out = cfg.companion_text_channel_id;
    let egress_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                _ = sd_out.cancelled() => break,
                maybe_turn = out_rx.recv() => {
                    let Some(turn) = maybe_turn else { break };
                    if let Some(http) = http_out.lock().await.clone() {
                        let dest_cid = comp_chan_out
                            .map(ChannelId::new)
                            .or_else(|| {
                                active_ch_out.try_lock().ok().and_then(|g| g.map(|(_, c)| c))
                            });
                        if let Some(cid) = dest_cid {
                            let note_rx = turn.companion_note_rx;
                            tokio::spawn(async move {
                                if let Ok(Some(note)) = note_rx.await
                                    && let Err(e) = post_companion_notice(&http, cid, note).await
                                {
                                    eprintln!("[pace:discord] companion notice post failed: {e}");
                                }
                            });
                        }
                    }
                    if turn.cancel.is_cancelled() {
                        continue;
                    }
                    let target = *active_ch_out.lock().await;
                    let mgr = sb_out.lock().await.clone();
                    if let (Some((gid, _)), Some(manager)) = (target, mgr)
                        && let Some(call_lock) = manager.get(gid)
                    {
                        let sr = turn.sample_rate;
                        let input: Input = RawAdapter::new(turn.pipe_reader, sr, 1).into();
                        let track_handle = {
                            let mut handler = call_lock.lock().await;
                            handler.play_only_input(input)
                        };
                        let _ = track_handle.add_event(
                            Event::Track(TrackEvent::Error),
                            TrackPlayoutLogger {
                                label: "error",
                                verbose: true,
                            },
                        );
                        if verbose {
                            let _ = track_handle.add_event(
                                Event::Track(TrackEvent::Playable),
                                TrackPlayoutLogger {
                                    label: "playable",
                                    verbose,
                                },
                            );
                        }
                        if let Some(prev) = active_track_out.lock().await.replace(track_handle.clone()) {
                            let _ = prev.stop();
                        }
                        let stop_h = track_handle.clone();
                        let cancel_tok = turn.cancel;
                        let mut vol_rx = turn.volume_rx;
                        let tel = turn.telemetry;
                        tokio::spawn(async move {
                            loop {
                                tokio::select! {
                                    biased;
                                    _ = cancel_tok.cancelled() => {
                                        tel.mark_stopped();
                                        let _ = stop_h.stop();
                                        break;
                                    }
                                    res = vol_rx.changed() => {
                                        if res.is_err() {
                                            break;
                                        }
                                        let v = *vol_rx.borrow();
                                        let _ = stop_h.set_volume(v);
                                    }
                                }
                            }
                        });
                        if verbose {
                            eprintln!("[pace:discord] streaming reply ({sr} Hz)");
                        }
                    }
                }
            }
        }
    });

    let songbird_cfg = SongbirdConfig::default()
        // Safe default on songbird 0.6.1 (avoids mono PLC bug #321).
        .decode_mode(DecodeMode::Decode(DecodeConfig::default()))
        .playout_buffer_length(NonZeroU8::new(2).unwrap())
        .mix_mode(MixMode::Stereo);

    let handler = PaceDiscordHandler {
        cfg,
        allowed_users,
        active_channel,
        active_track,
        ingress_tx,
        call_started_tx,
        control_tx,
        unmute_opens_window,
        pending_approvals,
        backend,
        http_slot,
        songbird_slot,
        verbose,
    };

    let mut client = serenity::Client::builder(&bot_token, pace_gateway_intents())
        .event_handler(handler)
        .register_songbird_from_config(songbird_cfg)
        .await
        .context("Failed to initialize Discord client")?;

    let shard_mgr = client.shard_manager.clone();
    let sd_client = shutdown.clone();
    tokio::spawn(async move {
        sd_client.cancelled().await;
        shard_mgr.shutdown_all().await;
    });

    let res = client.start().await.map_err(Into::into);
    appr_task.abort();
    ingress_task.abort();
    egress_task.abort();
    res
}

#[cfg(feature = "discord-dave")]
struct TrackPlayoutLogger {
    label: &'static str,
    verbose: bool,
}

#[cfg(feature = "discord-dave")]
#[serenity::async_trait]
impl VoiceEventHandler for TrackPlayoutLogger {
    async fn act(&self, ctx: &EventContext<'_>) -> Option<Event> {
        if self.verbose {
            if let EventContext::Track(states) = ctx {
                for (state, _) in *states {
                    eprintln!("[pace:discord] track {}: {:?}", self.label, state.playing);
                }
            } else {
                eprintln!("[pace:discord] track {}", self.label);
            }
        }
        None
    }
}

/// Discord embed limits (API error 50035 rejects longer fields with HTTP 400).
#[cfg_attr(not(feature = "discord-dave"), allow(dead_code))]
const DISCORD_EMBED_TITLE_MAX_CHARS: usize = 256;
#[cfg_attr(not(feature = "discord-dave"), allow(dead_code))]
const DISCORD_EMBED_DESC_MAX_CHARS: usize = 4096;

#[cfg_attr(not(feature = "discord-dave"), allow(dead_code))]
pub fn truncate_discord_embed_field(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    if max_chars == 1 {
        return "…".to_string();
    }
    let mut out: String = text.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

#[cfg(feature = "discord-dave")]
async fn post_companion_notice(
    http: &serenity::http::Http,
    channel_id: ChannelId,
    notice: CompanionNotice,
) -> Result<()> {
    match notice {
        CompanionNotice::Status { title, body } => {
            let safe_title = truncate_discord_embed_field(&title, DISCORD_EMBED_TITLE_MAX_CHARS);
            let safe_body = truncate_discord_embed_field(&body, DISCORD_EMBED_DESC_MAX_CHARS);
            let embed = CreateEmbed::new().title(safe_title).description(safe_body);
            channel_id
                .send_message(http, CreateMessage::new().embed(embed))
                .await?;
        }
        CompanionNotice::Approval {
            request_id,
            thread_title,
            project_title,
            command,
        } => {
            let safe_title = truncate_discord_embed_field(
                &format!("Approval needed: {thread_title}"),
                DISCORD_EMBED_TITLE_MAX_CHARS,
            );
            let raw_desc = if crate::registry::is_placeholder_project_title(&project_title) {
                format!("```\n{command}\n```")
            } else {
                format!("Project: **{project_title}**\n```\n{command}\n```")
            };
            let desc = if raw_desc.chars().count() <= DISCORD_EMBED_DESC_MAX_CHARS {
                raw_desc
            } else {
                let prefix = if crate::registry::is_placeholder_project_title(&project_title) {
                    "```\n".to_string()
                } else {
                    format!("Project: **{project_title}**\n```\n")
                };
                let suffix = "\n```";
                let budget = DISCORD_EMBED_DESC_MAX_CHARS
                    .saturating_sub(prefix.chars().count() + suffix.chars().count());
                let clipped = truncate_discord_embed_field(&command, budget);
                format!("{prefix}{clipped}{suffix}")
            };
            let embed = CreateEmbed::new().title(safe_title).description(desc);
            let row = CreateActionRow::Buttons(vec![
                CreateButton::new(format!("approve_once:{request_id}"))
                    .label("Approve Once")
                    .style(ButtonStyle::Success),
                CreateButton::new(format!("decline:{request_id}"))
                    .label("Decline")
                    .style(ButtonStyle::Danger),
            ]);
            channel_id
                .send_message(
                    http,
                    CreateMessage::new().embed(embed).components(vec![row]),
                )
                .await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discord_dave_invite_and_readiness_match_feature_gate() {
        assert_eq!(
            DiscordDaveTransport::is_ready(),
            cfg!(feature = "discord-dave")
        );
        let url = build_discord_invite_url(1234567890);
        assert!(url.contains("client_id=1234567890"));
        assert!(url.contains("permissions=274914724864"));
        assert!(url.contains("scope=bot+applications.commands"));
    }

    #[test]
    fn ssrc_allowlist_fails_closed_and_clears_on_reconnect() {
        let mut al = SsrcAllowlist::new([42u64]);
        assert_eq!(al.is_ssrc_allowed(100), None);
        al.bind_ssrc(100, 99);
        assert_eq!(al.is_ssrc_allowed(100), None);
        al.bind_ssrc(200, 42);
        assert_eq!(al.is_ssrc_allowed(200), Some(42));
        // Rebind evicts old SSRC.
        al.bind_ssrc(201, 42);
        assert_eq!(al.is_ssrc_allowed(200), None);
        assert_eq!(al.is_ssrc_allowed(201), Some(42));
        al.remove_user(42);
        assert_eq!(al.is_ssrc_allowed(201), None);
        al.bind_ssrc(202, 42);
        al.clear();
        assert_eq!(al.is_ssrc_allowed(202), None);
    }

    #[test]
    fn silence_feeder_emits_zero_pcm_only_within_open_window() {
        let mut sf = SilenceFeeder::new(60);
        assert!(sf.on_silent_tick().is_none());
        sf.on_voice_frame();
        assert_eq!(sf.on_silent_tick().unwrap().len(), 320);
        assert_eq!(sf.on_silent_tick().unwrap().len(), 320);
        assert_eq!(sf.on_silent_tick().unwrap().len(), 320);
        assert!(sf.on_silent_tick().is_none());
    }

    #[test]
    fn dave_watchdog_caps_rejoins_and_resets_on_pcm() {
        let mut wd = DaveReceiveWatchdog::new(std::time::Duration::from_secs(5), 3);
        let t0 = std::time::Instant::now();
        wd.note_speaking(t0);
        assert!(!wd.should_rejoin(t0 + std::time::Duration::from_secs(3)));
        assert!(wd.should_rejoin(t0 + std::time::Duration::from_secs(6)));
        wd.note_speaking(t0 + std::time::Duration::from_secs(7));
        assert!(wd.should_rejoin(t0 + std::time::Duration::from_secs(13)));
        wd.note_speaking(t0 + std::time::Duration::from_secs(14));
        assert!(wd.should_rejoin(t0 + std::time::Duration::from_secs(20)));
        // Capped at 3 rejoins until PCM resumes.
        wd.note_speaking(t0 + std::time::Duration::from_secs(21));
        assert!(!wd.should_rejoin(t0 + std::time::Duration::from_secs(30)));
        wd.note_pcm(t0 + std::time::Duration::from_secs(31));
        wd.note_speaking(t0 + std::time::Duration::from_secs(32));
        assert!(wd.should_rejoin(t0 + std::time::Duration::from_secs(38)));
    }

    #[test]
    fn dave_watchdog_stays_idle_during_quiet_periods_without_speaking_event() {
        let mut wd = DaveReceiveWatchdog::new(std::time::Duration::from_secs(5), 3);
        let t0 = std::time::Instant::now();
        wd.note_speaking(t0);
        wd.note_pcm(t0 + std::time::Duration::from_millis(20));
        // Models stop-speaking (SpeakingState::empty()), which must not call note_speaking.
        assert!(!wd.should_rejoin(t0 + std::time::Duration::from_secs(12)));
        assert!(!wd.should_rejoin(t0 + std::time::Duration::from_secs(60)));
        // Real stall: active speaking resumes with no PCM arriving.
        wd.note_speaking(t0 + std::time::Duration::from_secs(61));
        assert!(!wd.should_rejoin(t0 + std::time::Duration::from_secs(65)));
        assert!(wd.should_rejoin(t0 + std::time::Duration::from_secs(66)));
    }

    #[cfg(feature = "discord-dave")]
    #[test]
    fn rubato_resampler_converts_48k_stereo_to_16k_mono() {
        let mut rs = Stereo48kToMono16k::new().unwrap();
        let stereo_20ms = vec![4000i16; 960 * 2];
        let mut produced = 0usize;
        for _ in 0..4 {
            produced += rs.process_interleaved(&stereo_20ms).len();
        }
        assert!(produced > 0);
        assert!(produced <= 4 * 320);
    }

    #[cfg(feature = "discord-dave")]
    #[tokio::test]
    async fn raw_adapter_input_promotes_and_decodes_with_songbird_registry() {
        let mut f32_bytes = Vec::with_capacity(480 * 4);
        for i in 0..480 {
            let s = ((i as f32) * 0.05).sin() * 0.25;
            f32_bytes.extend_from_slice(&s.to_le_bytes());
        }
        let source =
            songbird::input::core::io::ReadOnlySource::new(std::io::Cursor::new(f32_bytes));
        let input: Input = RawAdapter::new(source, 24_000, 1).into();
        let playable = input
            .make_playable_async(
                songbird::input::codecs::get_codec_registry(),
                songbird::input::codecs::get_probe(),
            )
            .await
            .expect("RawAdapter PCM input must promote with symphonia/pcm");
        let Input::Live(mut live, _) = playable else {
            panic!("Expected Input::Live");
        };
        let parsed = live
            .parsed_mut()
            .expect("Expected parsed RawAdapter stream");
        let pkt = parsed.format.next_packet().expect("Expected PCM packet");
        let decoded = parsed
            .decoder
            .decode(&pkt)
            .expect("PCM f32le packet must decode cleanly");
        assert!(decoded.frames() > 0);
    }

    #[test]
    fn truncate_discord_embed_field_preserves_utf8_and_caps_discord_limits() {
        assert_eq!(truncate_discord_embed_field("hello", 10), "hello");

        let long_reply = "🚀".repeat(5000);
        let capped = truncate_discord_embed_field(&long_reply, DISCORD_EMBED_DESC_MAX_CHARS);
        assert_eq!(capped.chars().count(), DISCORD_EMBED_DESC_MAX_CHARS);
        assert!(capped.ends_with('…'));

        let long_title = "A".repeat(400);
        let capped_title = truncate_discord_embed_field(&long_title, DISCORD_EMBED_TITLE_MAX_CHARS);
        assert_eq!(capped_title.chars().count(), DISCORD_EMBED_TITLE_MAX_CHARS);
        assert!(capped_title.ends_with('…'));
    }
}
