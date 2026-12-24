# Setup and assets

`pace setup` runs a 5-step interactive onboarding wizard (or a `--non-interactive` scriptable mode) that configures Discord Voice or SIP over Tailscale, applies one of the 6 speech presets (local or cloud including OpenRouter) and acknowledgment sound (`earcon` default), selects a coding agent harness (`t3code`, `opencode`, `claude`, `codex`, or `custom-cli`) and user-chosen workspace directory, installs the portable `pace-voice` Agent Skill globally without writing workspace `AGENTS.md`, preserves and writes secrets atomically with mode `0600`, downloads SHA-256-verified runtime assets into XDG data paths, runs local warm-up smoke checks, and optionally writes a user service unit.

## Sub-features

- `setup-discord-preset` writes a Discord Voice config for any of the 6 speech presets (`local-pocket`, `local-phonon`, `hybrid-openrouter`, `hybrid-deepgram`, `featherweight-cloud`, `t3-audio-cpp`, plus aliases `local`, `openrouter`, and `cloud`) with `ack_policy: "earcon"`.
- `setup-sip-secrets` detects Tailscale IPv4 when available, generates a SIP password if missing, preserves existing secrets, and writes `secrets.json` atomically with Unix mode `0600`.
- `setup-multi-harness-and-skill` configures `coordinator.harness`, `coordinator.workspace_dir`, and optional `coordinator.model`, installs `$HOME/.agents/skills/pace-voice/SKILL.md` (mirroring into existing harness skill dirs and creating the selected `--harness`'s skill dir if absent), and never creates or modifies `AGENTS.md` in any workspace.
- `setup-unknown-preset-guard` rejects invalid `--preset` names without creating the target config file.
- `setup-xdg-isolation` resolves default config and data locations under `$XDG_CONFIG_HOME/pace` and `$XDG_DATA_HOME/pace`.
- `assets-verified-download` supports Range resume (with HTTP `416` clean restart), SHA-256 validation with tamper deletion, regular-file-only tar.gz extraction (skipping symlinks), and `manifest.lock.json`.

## How to get to it (user POV)

- Run `pace setup` in an interactive terminal to complete the 5-step `cliclack` wizard.
- Run `pace setup --non-interactive [--transport discord|sip] [--preset <name>] [--harness <name>] [--workspace <dir>] [--model <slug>] [--skip-download] [--config <file>] [--assets-dir <dir>]` for scripted setup.
- Run `pace install-skill [--harness <name>] [--dir <path>]` to install or refresh the portable `pace-voice` Agent Skill independently.

## Driving it with control-pace

Preconditions:

- Release binary exists at `target/release/pace`.
- Disposable proof dir exists at `/tmp/pace-verify-proof`.

- **Non-interactive Discord + OpenRouter + OpenCode config.** Run `HOME=/tmp/pace-verify-proof/home XDG_DATA_HOME=/tmp/pace-verify-proof/xdg-data-discord PACE_CAPTURE_NAME=setup-discord .cursor/skills/verify-pace/scripts/control-pace.sh cli -- setup --non-interactive --transport discord --preset hybrid-openrouter --harness opencode --workspace /tmp/pace-verify-proof/ws --model openrouter/deepseek/deepseek-v4.1-flash-1214 --skip-download --config /tmp/pace-verify-proof/setup-discord.json --assets-dir /tmp/pace-verify-proof/setup-assets`. Exit code is `0`, stdout prints `PACE setup complete: ... transport=discord speech=cloud/openrouter harness=opencode ... approval_policy=notify-only ack_policy=earcon`, generated JSON sets `speech.stt.provider` to `"openrouter"`, `speech.tts.mode` to `"local"`, `coordinator.harness` to `"opencode"`, `ack_policy` to `"earcon"`, and `approval_policy` to `"notify-only"`, `/tmp/pace-verify-proof/home/.agents/skills/pace-voice/SKILL.md` exists, no `AGENTS.md` was created under `/tmp/pace-verify-proof/ws`, and `HOME=/tmp/pace-verify-proof/home .cursor/skills/verify-pace/scripts/control-pace.sh cli -- doctor --config /tmp/pace-verify-proof/setup-discord.json --t3-url http://127.0.0.1:1 --json` reports `config_valid: true`, `coordinator.harness: "opencode"`, and `coordinator.skill_installed: true`.
- **Non-interactive SIP config with `0600` secrets.** Run `HOME=/tmp/pace-verify-proof/home XDG_DATA_HOME=/tmp/pace-verify-proof/xdg-data-sip PACE_CAPTURE_NAME=setup-sip .cursor/skills/verify-pace/scripts/control-pace.sh cli -- setup --non-interactive --transport sip --preset local-pocket --skip-download --config /tmp/pace-verify-proof/setup-sip/pace.json --assets-dir /tmp/pace-verify-proof/setup-assets`. Exit code is `0`, stdout prints `transport=sip speech=local/moonshine-v2-small`, `stat -c %a /tmp/pace-verify-proof/setup-sip/secrets.json` prints `600`, and `.cursor/skills/verify-pace/scripts/control-pace.sh cli -- doctor --config /tmp/pace-verify-proof/setup-sip/pace.json --t3-url http://127.0.0.1:1 --json` reports `secrets_present.PACE_SIP_PASSWORD: true` without printing the password.
- **Reject unknown preset.** Run `PACE_CAPTURE_NAME=setup-bad-preset .cursor/skills/verify-pace/scripts/control-pace.sh cli -- setup --non-interactive --preset bogus --skip-download --config /tmp/pace-verify-proof/setup-bad.json`. Exit code is `1`, stderr cites `Unknown preset 'bogus'`, and `/tmp/pace-verify-proof/setup-bad.json` is not created.
- **Verify XDG default isolation.** Run `HOME=/tmp/pace-verify-proof/home XDG_CONFIG_HOME=/tmp/pace-verify-proof/xdg-cfg XDG_DATA_HOME=/tmp/pace-verify-proof/xdg-data PACE_CAPTURE_NAME=setup-xdg .cursor/skills/verify-pace/scripts/control-pace.sh cli -- setup --non-interactive --skip-download --workspace /tmp/pace-verify-proof/ws`. Exit code is `0`, writes `/tmp/pace-verify-proof/xdg-cfg/pace/pace.json` with default `transport=discord`, `speech=local/moonshine-v2-small`, `harness=t3code`, `approval_policy=notify-only`, and `ack_policy=earcon`, and installs `/tmp/pace-verify-proof/home/.agents/skills/pace-voice/SKILL.md`.

## Gotchas

- **Verified-unreachable live asset downloads:** Running `pace setup` without `--skip-download` requires outbound internet access to `github.com`, `raw.githubusercontent.com`, and `huggingface.co`, plus ~145 MB to 800 MB free disk under `--assets-dir`. Unit tests (`assets::tests`) cover SHA-256 tamper deletion, tar.gz symlink skipping, and atomic `0600` writes offline.
- **Verified-unreachable interactive wizard and service install:** The interactive `cliclack` flow, Discord REST auto-discovery (`/oauth2/applications/@me`, guilds, channels), and writing `~/.config/systemd/user/pace.service` or `~/Library/LaunchAgents/dev.pace.daemon.plist` require an interactive PTY, a real `DISCORD_BOT_TOKEN` with network reachability, and user intent to install a service unit.
- Always set `HOME` to a disposable directory in verification runs so `pace setup` and `pace install-skill` do not modify real `~/.agents/skills`, provider skill directories, or read `$HOME/.t3/userdata/server-runtime.json` when `harness == "t3code"` invokes best-effort `register_t3_project` (`t3 project add`).
- For standalone `pace install-skill` driving and symlink deduplication checks, see [CLI harnesses and voice skill](./cli-harnesses-and-skill.md).
- `pace setup` uses separate HTTP clients for 10 s API and probe calls and long asset downloads (15 s connect, 60 s read timeout, no total cap).
