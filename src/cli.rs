use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser, Debug)]
#[command(
    name = "pace",
    version,
    about = "PACE (Pocket Agent Control Engine): hands-free walking voice bridge for any coding agent"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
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
    /// Read-only diagnostics for assets, config, secrets, transports, and T3 Code reachability.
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
    /// Start the live voice bridge daemon (Discord Voice DAVE or SIP/RTP over Tailscale).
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
    /// Run the self-contained simulator verification suite (S1-S5, T3 v2 wire fidelity, SIP).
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
    /// Run the hardened RFC 3261 SIP/RTP loopback self-test.
    SipSelftest {
        #[arg(long, default_value_t = true)]
        json: bool,
    },
}
