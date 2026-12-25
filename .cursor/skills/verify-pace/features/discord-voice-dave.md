# Discord Voice DAVE

Discord Voice DAVE E2EE (`songbird 0.6.1`, `davey`, `serenity 0.12.5`, `opus2`, `rubato 0.16`, `symphonia 0.5`) is PACE's default mobile walking transport, enabled by the default Cargo feature `discord-dave` (optional `discord-dave-bundled-opus`). It uses strictly non-privileged gateway intents (`GUILDS | GUILD_VOICE_STATES`), owner-allowlisted SSRC receive forwarding `IngressAudio::live` and `IngressAudio::synthetic_silence`, `discord.auto_join`, `discord.auto_leave_when_empty`, opt-in `listening.unmute_opens_window`, 7 guild slash commands (`/join` and `/leave` for channel membership, `/status` for `backend.status_summary()`, and `/mode <voiceprint-smart|wake-window|open-filtered>`, `/listen`, `/standby`, `/enroll [profile]` wired to `PipelineControl`), streaming `RawAdapter` playout with speech-only barge-in gating, live `volume_rx` ducking and provisional `0.0` muting (restoring `1.0` on false alarms and invoking `TrackHandle::stop()` only once an interrupting turn is approved or pauses listening), and companion text embeds posted immediately on `TurnComplete` (UTF-8 truncated to Discord's 256-char title / 4096-char description limits via `truncate_discord_embed_field`, omitting the `Project:` line for `"No project"` placeholders, unconditionally logging `[pace:discord] companion notice post failed:` on HTTP errors, and attaching `Approve Once` / `Decline` buttons without `acceptAlways` or `acceptForSession`).

## Sub-features

- `discord-readiness-flag` reports `transports.discord_dave_ready: true` in `doctor` and `transport_ready.discord_dave: true` in `sim` when built with default features.
- `discord-missing-token-guard` refuses `pace start --transport discord` before model loading when no token resolves from `discord.bot_token_env` (default `DISCORD_BOT_TOKEN`), `secrets_file`, or inline `discord.bot_token`.
- `discord-empty-allowlist-guard` refuses `pace start --transport discord` before model loading when `discord.allowed_user_ids` is empty.
- `discord-inline-token-0600` rejects a config carrying a non-empty inline `discord.bot_token` on Unix when `mode & 0o077 != 0` (advising `chmod 600`).
- `discord-feature-gate` disables Discord Voice cleanly when compiled with `--no-default-features` (`doctor` `transports.discord_dave_ready: false`, `sim` `transport_ready.discord_dave: false`), refusing startup with `discord_dave_ready=false`.

## How to get to it (user POV)

- Configure a bot with interactive `pace setup --transport discord` (prompts for token, runs REST discovery, and writes `0600` `secrets.json`; `--non-interactive` writes only the config JSON with empty `allowed_user_ids` unless secrets already exist).
- Run `pace start --config pace.json --transport discord [--listening-mode voiceprint-smart|wake-window|open-filtered] [--harness <name>] [--workspace <dir>] [--model <slug>] [--thread-id <id>] [--project <id-or-title>] [--approval-policy notify-only|voice-strict] [--ack-policy earcon|reflex-ack|none] [--assets-dir <dir>] [--models-dir <dir>] [--bin-dir <dir>] [--lib-dir <dir>] [--verbose]` and join the configured voice channel from Discord mobile or desktop, or run `/join`, `/leave`, `/status`, `/mode <voiceprint-smart|wake-window|open-filtered>`, `/listen`, `/standby`, and `/enroll [profile]`.
- Check readiness with `pace doctor --json` (`.transports.discord_dave_ready`).

## Driving it with control-pace

Preconditions:

- Release binary exists at `target/release/pace` (built with default features).
- Disposable proof dir exists at `/tmp/pace-verify-proof`, with `setup-discord.json` created by the `setup-and-assets` recipe (empty `allowed_user_ids`).

- **Confirm default readiness.** Run `PACE_CAPTURE_NAME=doctor-discord .cursor/skills/verify-pace/scripts/control-pace.sh cli -- doctor --t3-url http://127.0.0.1:1 --json`. Exit code is `0`, `transports.discord_dave_ready` is `true`, and `secrets_present.DISCORD_BOT_TOKEN` is boolean.
- **Refuse missing bot token.** Run `env -u DISCORD_BOT_TOKEN PACE_CAPTURE_NAME=discord-no-token .cursor/skills/verify-pace/scripts/control-pace.sh cli -- start --transport discord`. Exit code is `1` and stderr cites `Set DISCORD_BOT_TOKEN`.
- **Refuse empty owner allowlist.** Run `DISCORD_BOT_TOKEN=dummy PACE_CAPTURE_NAME=discord-no-owner .cursor/skills/verify-pace/scripts/control-pace.sh cli -- start --transport discord`. Exit code is `1` immediately (before loading ONNX models) and stderr cites `discord.allowed_user_ids is empty; refusing to start Discord voice daemon without an owner allowlist`.
- **Enforce `0600` on inline `bot_token`.** Create `/tmp/pace-verify-proof/discord-inline.json` (`0644`) with `{"discord":{"bot_token":"discord_secret_test_value"}}` and run `PACE_CAPTURE_NAME=discord-inline-0644 .cursor/skills/verify-pace/scripts/control-pace.sh cli -- doctor --config /tmp/pace-verify-proof/discord-inline.json --t3-url http://127.0.0.1:1 --json`. Exit code is `1` and stderr cites `chmod 600`. After `chmod 600`, run with `env -u DISCORD_BOT_TOKEN PACE_CAPTURE_NAME=discord-inline-0600`; exit code is `0`, `secrets_present.DISCORD_BOT_TOKEN` is `true`, and stdout omits `discord_secret_test_value`.

## Gotchas

- **Verified-unreachable live Discord voice session:** Live gateway connection, DAVE E2EE voice receive (`IngressAudio::live` / `synthetic_silence`) and playout (`volume_rx` ducking and provisional `0.0` muting), `/join`, `/leave`, `/status`, `/mode`, `/listen`, `/standby`, and `/enroll [profile]` slash commands, `PipelineControl` updates, `auto_join`, `auto_leave_when_empty`, `unmute_opens_window`, confirmed barge-in `TrackHandle::stop()`, `DaveReceiveWatchdog` recovery, companion embed HTTP posting/error logging, and `Approve Once` / `Decline` button clicks require a real `DISCORD_BOT_TOKEN`, a real guild and voice channel, an owner user ID in `allowed_user_ids`, outbound TLS and UDP access to Discord servers, and a live Discord mobile or desktop client. Offline unit tests cover UTF-8 embed field truncation (`truncate_discord_embed_field_preserves_utf8_and_caps_discord_limits`), immediate `TurnComplete` companion notice posting (`turn_complete_posts_companion_notice_even_if_tts_cancelled_before_drain`), and speech-only barge-in muting/unmuting (`speech_playout_telemetry_excludes_earcons_and_pauses_on_tool_wait_underrun`, `silent_thinking_turn_is_not_actively_speaking_and_false_barge_in_unmutes_cleanly`).
- `SpeakingState::empty()` stop-speaking events bind SSRC mappings without arming `DaveReceiveWatchdog`, preventing false 5-second reconnect loops during silence.
- Guild slash commands (`/join`, `/leave`, `/status`, `/mode`, `/listen`, `/standby`, `/enroll`) register in `ready()` only when `discord.guild_id` is configured.
- Compiling with `--no-default-features` turns both `doctor` `transports.discord_dave_ready` and `sim` `transport_ready.discord_dave` to `false` and restores the `discord_dave_ready=false` refusal in `pace start --transport discord`.
