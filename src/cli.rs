use clap::{ArgAction, Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser, Debug)]
#[command(
    name = "pace",
    version = crate::PACE_VERSION,
    about = "PACE (Pocket Agent Control Engine): hands-free walking voice bridge for any coding agent"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Commands>,
}

#[derive(Subcommand, Debug, PartialEq, Eq)]
pub enum DevicesAction {
    /// List paired Android devices.
    List {
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Revoke a single paired device by its device_id.
    Revoke { device_id: String },
    /// Revoke all paired devices.
    RevokeAll,
}

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// Interactive 5-step onboarding wizard (transport, speech, harness & workspace, approvals, assets).
    Setup {
        #[arg(long, default_value_t = false)]
        non_interactive: bool,
        #[arg(long)]
        transport: Option<String>,
        #[arg(long)]
        preset: Option<String>,
        #[arg(long)]
        harness: Option<String>,
        #[arg(long)]
        workspace: Option<PathBuf>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long, default_value_t = false)]
        skip_download: bool,
        #[arg(long)]
        config: Option<PathBuf>,
        #[arg(long)]
        assets_dir: Option<PathBuf>,
        #[arg(long)]
        listening_mode: Option<String>,
    },
    /// Enroll or test the owner speaker voiceprint for intentional-voice filtering.
    Enroll {
        #[arg(long)]
        profile: Option<String>,
        #[arg(long, num_args = 1..)]
        from_wavs: Vec<PathBuf>,
        #[arg(long)]
        test: Option<PathBuf>,
        #[arg(long, default_value_t = false)]
        reset: bool,
        #[arg(long)]
        config: Option<PathBuf>,
        #[arg(long)]
        assets_dir: Option<PathBuf>,
        #[arg(long)]
        models_dir: Option<PathBuf>,
        #[arg(long)]
        lib_dir: Option<PathBuf>,
    },
    /// Install the portable `pace-voice` Agent Skill into global coding-agent skill directories.
    InstallSkill {
        #[arg(long)]
        harness: Option<String>,
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    /// Write a starter PACE configuration file.
    Init {
        #[arg(long, default_value = "pace.json")]
        path: PathBuf,
        #[arg(long, default_value = "local-pocket")]
        preset: String,
        #[arg(long, default_value_t = false)]
        force: bool,
    },
    /// Read-only diagnostics for assets, config, secrets, transports, and harness reachability.
    Doctor {
        #[arg(long)]
        config: Option<PathBuf>,
        #[arg(long)]
        assets_dir: Option<PathBuf>,
        #[arg(long)]
        models_dir: Option<PathBuf>,
        #[arg(long)]
        bin_dir: Option<PathBuf>,
        #[arg(long)]
        lib_dir: Option<PathBuf>,
        #[arg(long)]
        t3_url: Option<String>,
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Start the live voice bridge daemon for the PACE Android app (default when run with no subcommand).
    Start {
        #[arg(long)]
        config: Option<PathBuf>,
        #[arg(long)]
        transport: Option<String>,
        #[arg(long)]
        harness: Option<String>,
        #[arg(long)]
        workspace: Option<PathBuf>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        thread_id: Option<String>,
        #[arg(long)]
        project: Option<String>,
        #[arg(long)]
        approval_policy: Option<String>,
        #[arg(long)]
        ack_policy: Option<String>,
        #[arg(long)]
        listening_mode: Option<String>,
        #[arg(long)]
        assets_dir: Option<PathBuf>,
        #[arg(long)]
        models_dir: Option<PathBuf>,
        #[arg(long)]
        bin_dir: Option<PathBuf>,
        #[arg(long)]
        lib_dir: Option<PathBuf>,
        #[arg(long, default_value_t = false)]
        verbose: bool,
    },
    /// Start the PACE daemon in pairing mode, printing a fresh QR code even if devices are already paired.
    Pair {
        #[arg(long)]
        config: Option<PathBuf>,
        #[arg(long)]
        assets_dir: Option<PathBuf>,
        #[arg(long)]
        models_dir: Option<PathBuf>,
        #[arg(long)]
        bin_dir: Option<PathBuf>,
        #[arg(long)]
        lib_dir: Option<PathBuf>,
        #[arg(long, default_value_t = false)]
        verbose: bool,
    },
    /// Manage paired PACE Android devices (list, revoke, revoke-all).
    Devices {
        #[command(subcommand)]
        action: DevicesAction,
        #[arg(long, global = true)]
        config: Option<PathBuf>,
    },
    /// Run the deterministic loopback Iroh QUIC + Opus + RPC transport self-test.
    AppSelftest {
        #[arg(
            long,
            default_value_t = true,
            default_missing_value = "true",
            num_args = 0..=1,
            action = ArgAction::Set
        )]
        json: bool,
    },
    /// Interactive text REPL against a configured coding-agent harness or simulator.
    Repl {
        #[arg(long)]
        config: Option<PathBuf>,
        #[arg(long)]
        sim_port: Option<u16>,
        #[arg(long)]
        cloud_base_url: Option<String>,
        #[arg(long)]
        harness: Option<String>,
        #[arg(long)]
        workspace: Option<PathBuf>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        thread_id: Option<String>,
        #[arg(long)]
        project: Option<String>,
        #[arg(long)]
        approval_policy: Option<String>,
        #[arg(long)]
        ack_policy: Option<String>,
    },
    /// Run the self-contained simulator verification suite (S1-S6, T3 v2 wire fidelity, app transport).
    Sim {
        #[arg(long, default_value_t = 18770)]
        sim_port: u16,
        #[arg(long)]
        config: Option<PathBuf>,
        #[arg(long)]
        speech_mode: Option<String>,
        #[arg(long)]
        speech_backend: Option<String>,
        #[arg(long)]
        approval_policy: Option<String>,
        #[arg(long)]
        ack_policy: Option<String>,
        #[arg(long)]
        listening_mode: Option<String>,
        #[arg(long)]
        device: Option<String>,
        #[arg(long)]
        cloud_base_url: Option<String>,
        #[arg(long)]
        coalesce_ms: Option<u64>,
        #[arg(long)]
        assets_dir: Option<PathBuf>,
        #[arg(long)]
        models_dir: Option<PathBuf>,
        #[arg(long)]
        bin_dir: Option<PathBuf>,
        #[arg(long)]
        lib_dir: Option<PathBuf>,
        #[arg(long)]
        fixtures_dir: Option<PathBuf>,
        #[arg(long)]
        scenarios_file: Option<PathBuf>,
        #[arg(long)]
        out: Option<PathBuf>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_bare_defaults_and_app_subcommands_parse() {
        let bare = Cli::try_parse_from(["pace"]).unwrap();
        assert!(bare.command.is_none());

        let pair = Cli::try_parse_from(["pace", "pair", "--verbose"]).unwrap();
        assert!(matches!(
            pair.command,
            Some(Commands::Pair { verbose: true, .. })
        ));

        let dev_list = Cli::try_parse_from(["pace", "devices", "list", "--json"]).unwrap();
        assert!(matches!(
            dev_list.command,
            Some(Commands::Devices {
                action: DevicesAction::List { json: true },
                config: None
            })
        ));

        let dev_revoke = Cli::try_parse_from([
            "pace",
            "devices",
            "--config",
            "custom.json",
            "revoke",
            "dev_1234",
        ])
        .unwrap();
        assert!(matches!(
            dev_revoke.command,
            Some(Commands::Devices {
                action: DevicesAction::Revoke { ref device_id },
                config: Some(_)
            }) if device_id == "dev_1234"
        ));

        let dev_revoke_all = Cli::try_parse_from(["pace", "devices", "revoke-all"]).unwrap();
        assert!(matches!(
            dev_revoke_all.command,
            Some(Commands::Devices {
                action: DevicesAction::RevokeAll,
                ..
            })
        ));

        let st_default = Cli::try_parse_from(["pace", "app-selftest"]).unwrap();
        assert!(matches!(
            st_default.command,
            Some(Commands::AppSelftest { json: true })
        ));

        let st_false = Cli::try_parse_from(["pace", "app-selftest", "--json=false"]).unwrap();
        assert!(matches!(
            st_false.command,
            Some(Commands::AppSelftest { json: false })
        ));

        let st_flag = Cli::try_parse_from(["pace", "app-selftest", "--json"]).unwrap();
        assert!(matches!(
            st_flag.command,
            Some(Commands::AppSelftest { json: true })
        ));
    }
}
