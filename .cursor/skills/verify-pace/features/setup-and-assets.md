# Setup and assets

`pace setup` runs a 5-step interactive onboarding wizard (or a `--non-interactive` scriptable mode) that configures Discord Voice or SIP over Tailscale, applies a speech and brain preset, writes secrets atomically with mode `0600`, auto-detects local agent backends (`:3773`, `:4096`, `codex`, `claude`), downloads SHA-256-verified runtime assets into XDG data paths, runs local warm-up smoke checks, and optionally writes a user service unit.

## Sub-features

- `setup-discord-preset` writes a Discord Voice config for any supported preset (`hybrid-opencode-go`, `hybrid-groq`, `hybrid-deepgram`, `local-lightweight`, `local-smart`, `cloud`, plus aliases `hybrid` and `local`).
- `setup-sip-secrets` detects Tailscale IPv4 when available, auto-generates a SIP password, and writes `secrets.json` atomically with Unix mode `0600`.
- `setup-unknown-preset-guard` rejects invalid `--preset` names without creating the target config file.
- `setup-xdg-isolation` resolves default config and data locations under `$XDG_CONFIG_HOME/pace` and `$XDG_DATA_HOME/pace`.
- `assets-verified-download` supports Range resume (with HTTP `416` clean restart), SHA-256 validation with tamper deletion, regular-file-only tar.gz extraction (skipping symlinks), and `manifest.lock.json`.

## How to get to it (user POV)

- Run `pace setup` in an interactive terminal to complete the 5-step `cliclack` wizard.
- Run `pace setup --non-interactive [--transport discord|sip] [--preset <name>] [--skip-download] [--config <file>] [--assets-dir <dir>]` for scripted setup.

## Driving it with control-pace

Preconditions:

- Release binary exists at `target/release/pace`.
- Disposable proof dir exists at `/tmp/pace-verify-proof`.

- **Non-interactive Discord config.** Run `PACE_CAPTURE_NAME=setup-discord .cursor/skills/verify-pace/scripts/control-pace.sh cli -- setup --non-interactive --transport discord --preset hybrid-opencode-go --skip-download --config /tmp/pace-verify-proof/setup-discord.json --assets-dir /tmp/pace-verify-proof/setup-assets`. Exit code is `0`, stdout prints `PACE setup complete: ... transport=discord speech=cloud/opencode-go brain=cloud/opencode-go`, generated JSON sets `speech.stt.provider` to `"opencode-go"` and `speech.tts.mode` to `"local"`, and `control-pace.sh cli -- doctor --config /tmp/pace-verify-proof/setup-discord.json --json` reports `config_valid: true`.
- **Non-interactive SIP config with `0600` secrets.** Run `PACE_CAPTURE_NAME=setup-sip .cursor/skills/verify-pace/scripts/control-pace.sh cli -- setup --non-interactive --transport sip --preset local-lightweight --skip-download --config /tmp/pace-verify-proof/setup-sip/pace.json --assets-dir /tmp/pace-verify-proof/setup-assets`. Exit code is `0`, `stat -c %a /tmp/pace-verify-proof/setup-sip/secrets.json` prints `600`, and `doctor --config /tmp/pace-verify-proof/setup-sip/pace.json --json` reports `secrets_present.PACE_SIP_PASSWORD: true` without printing the password.
- **Reject unknown preset.** Run `PACE_CAPTURE_NAME=setup-bad-preset .cursor/skills/verify-pace/scripts/control-pace.sh cli -- setup --non-interactive --preset bogus --skip-download --config /tmp/pace-verify-proof/setup-bad.json`. Exit code is `1`, stderr cites `Unknown preset 'bogus'`, and `/tmp/pace-verify-proof/setup-bad.json` is not created.
- **Verify XDG default isolation.** Run `XDG_CONFIG_HOME=/tmp/pace-verify-proof/xdg-cfg XDG_DATA_HOME=/tmp/pace-verify-proof/xdg-data PACE_CAPTURE_NAME=setup-xdg .cursor/skills/verify-pace/scripts/control-pace.sh cli -- setup --non-interactive --skip-download`. Exit code is `0` and writes `/tmp/pace-verify-proof/xdg-cfg/pace/pace.json` with default `transport=discord`, `speech=cloud/groq`, and `brain=cloud/groq`.

## Gotchas

- **Verified-unreachable live asset downloads:** Running `pace setup` without `--skip-download` requires outbound internet access to `github.com`, `raw.githubusercontent.com`, and `huggingface.co`, plus ~145 MB to 800 MB free disk under `--assets-dir`. Unit tests (`assets::tests`) cover SHA-256 tamper deletion, tar.gz symlink skipping, and atomic `0600` writes offline.
- **Verified-unreachable interactive wizard and service install:** The interactive `cliclack` flow, Discord REST auto-discovery (`/oauth2/applications/@me`, guilds, channels), and writing `~/.config/systemd/user/pace.service` or `~/Library/LaunchAgents/dev.pace.daemon.plist` require an interactive PTY, a real `DISCORD_BOT_TOKEN` with network reachability, and user intent to install a service unit.
- `pace setup` uses separate HTTP clients for 10 s API/probe calls and long asset downloads (15 s connect, 60 s read timeout, no total cap).
