# Discord Voice DAVE

Discord Voice DAVE E2EE (`songbird 0.6.1`, `davey`, `serenity 0.12.5`, `rubato 0.16`) is PACE's default mobile walking transport, enabled by the default Cargo feature `discord-dave`. It uses strictly non-privileged gateway intents (`GUILDS | GUILD_VOICE_STATES`), owner-allowlisted SSRC receive forwarding `IngressAudio::live` and `IngressAudio::synthetic_silence`, `auto_join`, `auto_leave_when_empty`, opt-in `unmute_opens_window`, 7 guild slash commands (`/join`, `/leave`, `/status`, `/mode`, `/listen`, `/standby`, `/enroll [profile]`) wired to `PipelineControl`, streaming `RawAdapter` playout with `TrackHandle::stop()` barge-in and live `volume_rx` ducking, and companion text embeds with `Approve Once` and `Decline` buttons (never `acceptAlways` or `acceptForSession`).

## Sub-features

- `discord-readiness-flag` reports `transports.discord_dave_ready: true` in `doctor` and `transport_ready.discord_dave: true` in `sim` when built with default features.
- `discord-missing-token-guard` refuses `pace start --transport discord` before model loading when `DISCORD_BOT_TOKEN` is unset.
- `discord-empty-allowlist-guard` refuses `pace start --transport discord` before model loading when `discord.allowed_user_ids` is empty.
- `discord-inline-token-0600` rejects a config carrying inline `discord.bot_token` unless its Unix mode is `0600`.
- `discord-feature-gate` disables Discord Voice cleanly when compiled with `--no-default-features`, refusing startup with `discord_dave_ready=false`.

## How to get to it (user POV)

- Configure a bot with `pace setup --transport discord` (creates config and `0600` `secrets.json`, no privileged intents needed).
- Run `pace start --config pace.json --transport discord [--listening-mode voiceprint-smart|wake-window|open-filtered] [--harness <name>] [--workspace <dir>] [--model <slug>] [--thread-id <id>] [--project <id-or-title>] [--approval-policy notify-only|voice-strict] [--ack-policy earcon|reflex-ack|none] [--assets-dir <dir>] [--models-dir <dir>] [--bin-dir <dir>] [--lib-dir <dir>] [--verbose]` and join the configured voice channel from Discord mobile or desktop, or run `/join`, `/leave`, `/status`, `/mode`, `/listen`, `/standby`, and `/enroll [profile]`.
- Check readiness with `pace doctor --json` (`.transports.discord_dave_ready`).

## Driving it with control-pace

Preconditions:

- Release binary exists at `target/release/pace` (built with default features).
- Disposable proof dir exists at `/tmp/pace-verify-proof`, with `setup-discord.json` created by the `setup-and-assets` recipe (empty `allowed_user_ids`).

- **Confirm default readiness.** Run `PACE_CAPTURE_NAME=doctor-discord .cursor/skills/verify-pace/scripts/control-pace.sh cli -- doctor --json`. Exit code is `0`, `transports.discord_dave_ready` is `true`, and `secrets_present.DISCORD_BOT_TOKEN` is boolean.
- **Refuse missing bot token.** Run `env -u DISCORD_BOT_TOKEN PACE_CAPTURE_NAME=discord-no-token .cursor/skills/verify-pace/scripts/control-pace.sh cli -- start --transport discord`. Exit code is `1` and stderr cites `Set DISCORD_BOT_TOKEN`.
- **Refuse empty owner allowlist.** Run `DISCORD_BOT_TOKEN=dummy PACE_CAPTURE_NAME=discord-no-owner .cursor/skills/verify-pace/scripts/control-pace.sh cli -- start --config /tmp/pace-verify-proof/setup-discord.json`. Exit code is `1` immediately (before loading ONNX models) and stderr cites `discord.allowed_user_ids is empty; refusing to start Discord voice daemon without an owner allowlist`.
- **Enforce `0600` on inline `bot_token`.** Create a `0644` JSON file with `{"discord":{"bot_token":"test"}}` and run `.cursor/skills/verify-pace/scripts/control-pace.sh cli -- doctor --config <file> --json`. Exit code is `1` and stderr cites `chmod 600`.

## Gotchas

- **Verified-unreachable live Discord voice session:** Live gateway connection, DAVE E2EE voice receive (`IngressAudio::live` / `synthetic_silence`) and playout (`volume_rx` ducking), `/join`, `/leave`, `/status`, `/mode`, `/listen`, `/standby`, and `/enroll [profile]` slash commands, `PipelineControl` updates, `auto_join`, `auto_leave_when_empty`, `unmute_opens_window`, barge-in `TrackHandle::stop()`, `DaveReceiveWatchdog` recovery, and companion `Approve Once` and `Decline` button clicks require a real `DISCORD_BOT_TOKEN`, a real guild and voice channel, an owner user ID in `allowed_user_ids`, outbound TLS and UDP access to Discord servers, and a live Discord mobile or desktop client.
- `SpeakingState::empty()` stop-speaking events bind SSRC mappings without arming `DaveReceiveWatchdog`, preventing false 5-second reconnect loops during silence.
- Guild slash commands (`/join`, `/leave`, `/status`, `/mode`, `/listen`, `/standby`, `/enroll`) register in `ready()` only when `discord.guild_id` is configured.
- Compiling with `--no-default-features` turns `transports.discord_dave_ready` to `false` and restores the `discord_dave_ready=false` refusal in `pace start --transport discord`.
