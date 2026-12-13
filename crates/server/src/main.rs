use clap::{Parser, Subcommand};
use idlehands_proto::now_ms;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Parser)]
#[command(name = "idlehands-server", about = "Idlehands coordinator")]
struct Cli {
    /// Where the database and uploaded snapshots live.
    #[arg(long, global = true, default_value = "./idlehands-data")]
    data: PathBuf,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the coordinator.
    Serve {
        #[arg(long, default_value = "127.0.0.1:8787")]
        listen: String,
        /// A machine silent for this long loses its jobs to other machines.
        #[arg(long, default_value_t = 90)]
        offline_secs: u64,
    },
    /// Create a one-time pairing code for a teammate (valid 24h).
    Invite { user: String },
    /// Limit how many jobs one person can run at once.
    SetLimit { user: String, max_running: usize },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();
    let cli = Cli::parse();
    match cli.cmd {
        Cmd::Serve { listen, offline_secs } => {
            let state = idlehands_server::open_state(&cli.data, offline_secs * 1000)?;
            state.store.lock().unwrap().startup_grace(now_ms()).map_err(|e| anyhow::anyhow!(e.msg))?;
            idlehands_server::spawn_sweeper(state.clone(), Duration::from_secs(5));
            let app = idlehands_server::api::router(state);
            let listener = tokio::net::TcpListener::bind(&listen).await?;
            tracing::info!("idlehands coordinator listening on http://{listen} (data: {})", cli.data.display());
            axum::serve(listener, app).await?;
        }
        Cmd::Invite { user } => {
            let state = idlehands_server::open_state(&cli.data, 90_000)?;
            let code = state.store.lock().unwrap().create_invite(&user, 24 * 3600 * 1000, now_ms()).map_err(|e| anyhow::anyhow!(e.msg))?;
            println!("Pairing code for {user}: {code}\nOn their machine: idlehands pair <server-url> {code}");
        }
        Cmd::SetLimit { user, max_running } => {
            let state = idlehands_server::open_state(&cli.data, 90_000)?;
            state.store.lock().unwrap().set_limit(&user, max_running, now_ms()).map_err(|e| anyhow::anyhow!(e.msg))?;
            println!("{user} can now run at most {max_running} job(s) at once");
        }
    }
    Ok(())
}
