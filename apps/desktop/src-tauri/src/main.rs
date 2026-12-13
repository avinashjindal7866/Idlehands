// No console window on Windows release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod core;
mod discovery;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("tokio runtime");

    // The app binary is also the `idlehands` command: Claude Code's MCP server,
    // hooks and the in-job guard call it with a subcommand.
    if args.get(1).is_some_and(|a| idlehands::cli::COMMANDS.contains(&a.as_str())) {
        std::process::exit(rt.block_on(idlehands::cli::run(args)));
    }

    init_logging();
    tauri::async_runtime::set(rt.handle().clone());
    let _guard = rt.enter();
    app::run(args.iter().any(|a| a == "--background"));
}

/// Log to ~/.idlehands/logs/app.log (shown in Settings for support).
fn init_logging() {
    let dir = idlehands::config::home().join("logs");
    let _ = std::fs::create_dir_all(&dir);
    let Ok(file) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("app.log")) else { return };
    let _ = tracing_subscriber::fmt()
        .with_writer(std::sync::Mutex::new(file))
        .with_ansi(false)
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "idlehands=info,idlehands_desktop=info,idlehands_server=info".into()))
        .try_init();
}
