//! Headless agent host. Loads a TOML config, wires the model gateway and the
//! filesystem + shell tools through the composite executor and the policy gate, and
//! serves agent sessions over the IPC protocol on a localhost socket. This is what a UI
//! (or a CLI client) connects to; it runs without any GUI toolchain.
//!
//! ## Usage
//!
//! ### Serve mode (existing default — back-compat preserved)
//! ```text
//! agent-host serve [CONFIG_PATH] [BIND_ADDR]
//! agent-host [CONFIG_PATH] [BIND_ADDR]      # legacy positional form
//! ```
//! Defaults: `agent.toml`  `127.0.0.1:8771`
//!
//! ### Spine CLI subcommands (INT-5)
//! ```text
//! agent-host interpret --skill <path.json> [--task <path.json>] [--config agent.toml]
//!                      [--store ./spine-runs.db] [--unsafe-auto-approve-for-test]
//! agent-host resume    --run-id <id> [--approve | --approval <receipt.json>]
//!                      [--config agent.toml] [--store ./spine-runs.db]
//! agent-host status    --run-id <id> [--config agent.toml] [--store ./spine-runs.db]
//! agent-host trace     --run-id <id> [--config agent.toml] [--store ./spine-runs.db]
//! ```
//!
//! Dispatch: the first argument selects the mode.  `serve` (or any unrecognised
//! first arg, for back-compat) enters the TCP serve loop.  The four Spine
//! subcommands route to `spine::cli::run` — all logic lives there, not here.
//!
//! The host MVP serves one session at a time and supports a local default provider;
//! concurrency and cloud-default routing are follow-ups.

use std::time::Duration;

use agent_host::registry::build_registry;
use agent_host::spine::cli as spine_cli;
use agent_runtime::config::ProviderKindConfig;
use agent_runtime::{
    AgentSession, CompositeExecutor, Config, LlamaProvider, ShellExecutor, WorkspaceExecutor, serve,
};
use anyhow::{Result, bail};

#[tokio::main]
async fn main() -> Result<()> {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();

    // Dispatch on the first argument.
    match raw_args.first().map(String::as_str) {
        // Spine CLI subcommands (INT-5) — all logic in spine::cli.
        Some("interpret") | Some("resume") | Some("status") | Some("trace") => {
            if let Err(e) = spine_cli::run(raw_args).await {
                eprintln!("error: {e}");
                std::process::exit(1);
            }
            return Ok(());
        }
        // "serve" or any unrecognised first arg → fall through to the TCP serve loop.
        // Back-compat: the old positional `agent-host [config] [addr]` form still works
        // because the first arg is treated as CONFIG_PATH when it is not a known
        // subcommand.
        _ => {}
    }

    // --- TCP serve loop (existing path — unchanged) ---
    // Skip a leading "serve" keyword; the remaining args are [config] [addr].
    let mut iter = raw_args.into_iter().peekable();
    if iter.peek().map(String::as_str) == Some("serve") {
        iter.next(); // consume "serve"
    }
    let config_path = iter.next().unwrap_or_else(|| "agent.toml".into());
    let addr = iter.next().unwrap_or_else(|| "127.0.0.1:8771".into());

    let source = std::fs::read_to_string(&config_path)?;
    let config = Config::from_toml(&source)?;

    let listener = tokio::net::TcpListener::bind(&addr).await?;
    eprintln!(
        "agent-host listening on {addr} (workspace {})",
        config.workspace.root
    );

    loop {
        let (stream, _peer) = listener.accept().await?;
        match build_session(&config) {
            Ok(session) => {
                let (reader, writer) = stream.into_split();
                if let Err(error) = serve(reader, writer, session).await {
                    eprintln!("session error: {error}");
                }
            }
            Err(error) => eprintln!("could not build session: {error}"),
        }
    }
}

fn build_session(config: &Config) -> Result<AgentSession<LlamaProvider, CompositeExecutor>> {
    let root = config.workspace.root.clone();

    let provider = config
        .model
        .providers
        .iter()
        .find(|p| p.id == config.model.default)
        .expect("validated: default model exists among providers");
    if provider.kind != ProviderKindConfig::Local {
        bail!("agent-host MVP supports a local default provider; configure a local model");
    }
    let model = LlamaProvider::new(&provider.endpoint, &provider.model, 0.1);

    let registry = build_registry(&root);
    let executor = CompositeExecutor::new()
        .route("fs", WorkspaceExecutor::new(&root)?)
        .route("shell", ShellExecutor::new(&root, Duration::from_secs(30)));

    Ok(AgentSession::new(model, registry, executor))
}
