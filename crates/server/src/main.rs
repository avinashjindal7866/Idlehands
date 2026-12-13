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
        /// Announce the team on the local network (Bonjour), so machines can join
        /// without typing an address and follow it if this machine's address changes.
        #[arg(long)]
        advertise: bool,
    },
    /// Create a one-time pairing code for a teammate (valid 24h).
    Invite { user: String },
    /// Let a person invite others from the app (`--off` to remove).
    SetAdmin {
        user: String,
        #[arg(long)]
        off: bool,
    },
    /// Name the team (shown in the app and on the local network).
    SetName { name: String },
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
        Cmd::Serve { listen, offline_secs, advertise } => {
            let state = idlehands_server::open_state(&cli.data, offline_secs * 1000)?;
            state.store.lock().unwrap().startup_grace(now_ms()).map_err(|e| anyhow::anyhow!(e.msg))?;
            let _sweeper = idlehands_server::spawn_sweeper(state.clone(), Duration::from_secs(5));
            let app = idlehands_server::api::router(state.clone());
            let listener = tokio::net::TcpListener::bind(&listen).await?;
            let local = listener.local_addr()?;
            if advertise && local.ip().is_loopback() {
                tracing::warn!("not announcing the team: it listens on {local}, which other machines cannot reach (use --listen 0.0.0.0:{})", local.port());
            }
            let _advert = if advertise && !local.ip().is_loopback() {
                let team = state.store.lock().unwrap().team().map_err(|e| anyhow::anyhow!(e.msg))?;
                let port = listener.local_addr()?.port();
                match idlehands_discovery::advertise(&team.id, &team.name, &idlehands_discovery::hostname(), port) {
                    Ok(a) => Some(a),
                    Err(e) => {
                        tracing::warn!("could not announce the team on the network: {e}");
                        None
                    }
                }
            } else {
                None
            };
            tracing::info!("idlehands coordinator listening on http://{listen} (data: {})", cli.data.display());
            axum::serve(listener, app).await?;
        }
        Cmd::Invite { user } => {
            let state = idlehands_server::open_state(&cli.data, 90_000)?;
            let code = state.store.lock().unwrap().create_invite(&user, 24 * 3600 * 1000, now_ms()).map_err(|e| anyhow::anyhow!(e.msg))?;
            println!("Pairing code for {user}: {code}\nOn their machine: idlehands pair <server-url> {code}");
        }
        Cmd::SetAdmin { user, off } => {
            let state = idlehands_server::open_state(&cli.data, 90_000)?;
            state.store.lock().unwrap().set_admin(&user, !off, now_ms()).map_err(|e| anyhow::anyhow!(e.msg))?;
            println!("{user} is {}an admin", if off { "no longer " } else { "now " });
        }
        Cmd::SetName { name } => {
            let state = idlehands_server::open_state(&cli.data, 90_000)?;
            state.store.lock().unwrap().set_team_name(&name).map_err(|e| anyhow::anyhow!(e.msg))?;
            println!("team is now called {name}");
        }
        Cmd::SetLimit { user, max_running } => {
            let state = idlehands_server::open_state(&cli.data, 90_000)?;
            state.store.lock().unwrap().set_limit(&user, max_running, now_ms()).map_err(|e| anyhow::anyhow!(e.msg))?;
            println!("{user} can now run at most {max_running} job(s) at once");
        }
    }
    Ok(())
}
