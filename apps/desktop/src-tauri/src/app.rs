//! The window, menu bar icon, notifications and launch-at-login around `Core`.

use crate::core::{Core, SendAgent, SendCommand, Settings};
use idlehands_proto::AccessLevel;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager, RunEvent, State, WindowEvent};
use tauri_plugin_autostart::{MacosLauncher, ManagerExt};
use tauri_plugin_notification::NotificationExt;

type Res<T> = Result<T, String>;

fn e(err: anyhow::Error) -> String {
    format!("{err:#}")
}

#[tauri::command]
fn status(core: State<'_, Arc<Core>>, app: AppHandle) -> Value {
    let mut v = serde_json::to_value(core.status()).unwrap_or_default();
    v["autostart"] = json!(app.autolaunch().is_enabled().unwrap_or(false));
    v
}

#[tauri::command]
async fn overview(core: State<'_, Arc<Core>>) -> Res<Value> {
    Ok(core.overview().await)
}

#[tauri::command]
async fn job(core: State<'_, Arc<Core>>, id: String, after: i64) -> Res<Value> {
    core.job(&id, after).await.map_err(e)
}

#[tauri::command]
async fn create_team(core: State<'_, Arc<Core>>, app: AppHandle, team_name: String, your_name: String, level: AccessLevel) -> Res<()> {
    core.create_team(&team_name, &your_name, level, true).await.map_err(e)?;
    let _ = app.autolaunch().enable();
    Ok(())
}

#[tauri::command]
async fn discover(core: State<'_, Arc<Core>>) -> Res<Value> {
    let c = core.inner().clone();
    let found = tokio::task::spawn_blocking(move || c.discover(Duration::from_millis(2500))).await.map_err(|x| x.to_string())?;
    Ok(serde_json::to_value(found).unwrap_or_default())
}

#[tauri::command]
async fn join_team(core: State<'_, Arc<Core>>, app: AppHandle, url: String, code: String, level: AccessLevel) -> Res<()> {
    core.join_team(&url, &code, level, true).await.map_err(e)?;
    let _ = app.autolaunch().enable();
    Ok(())
}

#[tauri::command]
async fn leave_team(core: State<'_, Arc<Core>>) -> Res<()> {
    core.leave_team().await.map_err(e)
}

#[tauri::command]
async fn send_command(core: State<'_, Arc<Core>>, req: SendCommand) -> Res<String> {
    core.send_command(req).await.map_err(e)
}

#[tauri::command]
async fn send_agent(core: State<'_, Arc<Core>>, req: SendAgent) -> Res<String> {
    core.send_agent(req).await.map_err(e)
}

#[tauri::command]
async fn cancel(core: State<'_, Arc<Core>>, id: String) -> Res<()> {
    core.cancel(&id).await.map_err(e)
}

#[tauri::command]
async fn confirm(core: State<'_, Arc<Core>>, id: String, proceed: bool) -> Res<()> {
    core.confirm(&id, proceed).await.map_err(e)
}

#[tauri::command]
async fn apply(core: State<'_, Arc<Core>>, id: String, folder: String) -> Res<Value> {
    core.apply(&id, &folder).await.map_err(e)
}

#[tauri::command]
async fn save_results(core: State<'_, Arc<Core>>, id: String, folder: String) -> Res<Value> {
    core.save_results(&id, &folder).await.map_err(e)
}

#[tauri::command]
fn take_join_link(core: State<'_, Arc<Core>>) -> Option<Value> {
    core.take_join_link().map(|(url, code)| json!({ "url": url, "code": code }))
}

#[tauri::command]
async fn evict(core: State<'_, Arc<Core>>, id: String) -> Res<()> {
    core.evict(&id).await.map_err(e)
}

#[tauri::command]
async fn invite(core: State<'_, Arc<Core>>, name: String) -> Res<Value> {
    core.invite(&name).await.map_err(e)
}

#[tauri::command]
async fn usage(core: State<'_, Arc<Core>>, month: Option<String>) -> Res<Value> {
    core.usage(month).await.map_err(e)
}

#[tauri::command]
async fn open_dashboard(core: State<'_, Arc<Core>>) -> Res<()> {
    let url = core.dashboard_link().await.map_err(e)?;
    open_path(url)
}

#[tauri::command]
async fn audit(core: State<'_, Arc<Core>>) -> Res<Value> {
    core.audit().await.map_err(e)
}

#[tauri::command]
async fn messages(core: State<'_, Arc<Core>>) -> Res<Value> {
    core.messages().await.map_err(e)
}

#[tauri::command]
async fn send_message(core: State<'_, Arc<Core>>, to: String, text: String) -> Res<()> {
    core.send_message(&to, &text).await.map_err(e)
}

#[tauri::command]
fn settings(core: State<'_, Arc<Core>>) -> Res<Value> {
    core.settings().map(|s| serde_json::to_value(s).unwrap_or_default()).map_err(e)
}

#[tauri::command]
fn save_settings(core: State<'_, Arc<Core>>, settings: Settings) -> Res<()> {
    core.save_settings(&settings).map_err(e)
}

#[tauri::command]
fn set_paused(core: State<'_, Arc<Core>>, app: AppHandle, paused: bool) -> Res<()> {
    core.set_paused(paused).map_err(e)?;
    refresh_tray(&app);
    Ok(())
}

#[tauri::command]
async fn setup_safe_mode(core: State<'_, Arc<Core>>) -> Res<()> {
    let c = core.inner().clone();
    tokio::task::spawn_blocking(move || c.setup_safe_mode()).await.map_err(|x| x.to_string())?.map_err(e)
}

#[tauri::command]
fn connect_claude(core: State<'_, Arc<Core>>, on: bool) -> Res<()> {
    core.connect_claude(on).map_err(e)
}

#[tauri::command]
fn set_autostart(app: AppHandle, on: bool) -> Res<()> {
    let a = app.autolaunch();
    if on { a.enable() } else { a.disable() }.map_err(|x| x.to_string())
}

#[tauri::command]
fn open_path(path: String) -> Res<()> {
    idlehands::platform::open(&path).map_err(|x| x.to_string())?;
    Ok(())
}

// ---------- menu bar ----------

struct Tray {
    status: MenuItem<tauri::Wry>,
    pause: MenuItem<tauri::Wry>,
}

fn tray_text(core: &Core) -> (String, String, bool) {
    let st = core.status();
    let l = &st.local;
    if !st.setup {
        return ("Not on a team yet".into(), "Pause lending".into(), false);
    }
    let here = core.running_here();
    let line = if let Some(j) = here.first() {
        let more = if here.len() > 1 { format!(" (+{} more)", here.len() - 1) } else { String::new() };
        let mut title: String = j["title"].as_str().unwrap_or("").chars().take(40).collect();
        if j["title"].as_str().is_some_and(|t| t.chars().count() > 40) {
            title.push('…');
        }
        format!("Running {}'s job: {title}{more}", j["requester"].as_str().unwrap_or("a teammate"))
    } else if l.paused {
        "Paused".to_string()
    } else if l.lending {
        format!("Lending · CPU {:.0}% · memory {:.0}%", l.cpu, l.mem)
    } else {
        l.reason.clone()
    };
    (line, if l.paused { "Resume lending".into() } else { "Pause lending".into() }, true)
}

fn refresh_tray(app: &AppHandle) {
    let (Some(core), Some(tray)) = (app.try_state::<Arc<Core>>(), app.try_state::<Tray>()) else { return };
    let (line, pause, enabled) = tray_text(&core);
    let _ = tray.status.set_text(line);
    let _ = tray.pause.set_text(pause);
    let _ = tray.pause.set_enabled(enabled);
}

fn show_main(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
}

fn build_tray(app: &AppHandle) -> tauri::Result<()> {
    let status = MenuItem::with_id(app, "status", "Starting…", false, None::<&str>)?;
    let pause = MenuItem::with_id(app, "pause", "Pause lending", true, None::<&str>)?;
    let open = MenuItem::with_id(app, "open", "Open Idlehands", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Quit Idlehands", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&status, &PredefinedMenuItem::separator(app)?, &pause, &open, &PredefinedMenuItem::separator(app)?, &quit])?;
    let icon = tauri::image::Image::from_bytes(include_bytes!("../icons/tray.png"))?;
    TrayIconBuilder::with_id("idlehands")
        .icon(icon)
        .icon_as_template(true)
        .tooltip("Idlehands")
        .menu(&menu)
        .show_menu_on_left_click(true)
        .on_menu_event(|app, ev| match ev.id().as_ref() {
            "pause" => {
                if let Some(core) = app.try_state::<Arc<Core>>() {
                    let paused = core.local().paused;
                    let _ = core.set_paused(!paused);
                }
                refresh_tray(app);
            }
            "open" => show_main(app),
            "quit" => request_quit(app),
            _ => {}
        })
        .on_tray_icon_event(|tray, ev| {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = ev {
                refresh_tray(tray.app_handle());
            }
        })
        .build(app)?;
    app.manage(Tray { status, pause });
    Ok(())
}

// ---------- updates ----------

/// Look for a newer signed release; install it if nothing borrowed runs here
/// (or `force`), then restart. Returns the version found, if any.
async fn update_if_quiet(app: &AppHandle, force: bool) -> Result<Option<String>, String> {
    use tauri_plugin_updater::UpdaterExt;
    let Some(update) = app.updater().map_err(|x| x.to_string())?.check().await.map_err(|x| x.to_string())? else { return Ok(None) };
    let version = update.version.clone();
    let busy = app.try_state::<Arc<Core>>().is_some_and(|c| !c.running_here().is_empty());
    if busy && !force {
        tracing::info!("update {version} waits: a teammate's job is running here");
        return Ok(Some(version));
    }
    update.download_and_install(|_, _| {}, || {}).await.map_err(|x| x.to_string())?;
    tracing::info!("updated to {version}; restarting");
    notify(app, "Idlehands updated", &format!("Now on version {version}."));
    app.restart();
}

#[tauri::command]
async fn check_update(app: AppHandle) -> Res<Value> {
    use tauri_plugin_updater::UpdaterExt;
    let current = app.package_info().version.to_string();
    let latest = match app.updater() {
        Ok(u) => u.check().await.ok().flatten().map(|u| u.version),
        Err(_) => None,
    };
    Ok(json!({ "current": current, "latest": latest }))
}

#[tauri::command]
async fn install_update(app: AppHandle) -> Res<()> {
    update_if_quiet(&app, true).await.map(|_| ())
}

fn spawn_updater(app: AppHandle) {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(60)).await;
        loop {
            if let Err(e) = update_if_quiet(&app, false).await {
                tracing::debug!("update check: {e}");
            }
            tokio::time::sleep(Duration::from_secs(6 * 3600)).await;
        }
    });
}

// ---------- quitting ----------

static QUITTING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Quit without dropping teammates' work: the engine hands borrowed jobs to
/// other machines, then the process exits. A fallback
/// timer quits anyway if that takes too long.
fn request_quit(app: &AppHandle) {
    let running = app.try_state::<Arc<Core>>().is_some_and(|c| c.engine_running());
    if !running || QUITTING.swap(true, std::sync::atomic::Ordering::SeqCst) {
        app.exit(0);
        return;
    }
    // The engine hands borrowed jobs to other machines, then the process exits.
    idlehands::worker::request_shutdown();
    let app = app.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(10)).await;
        app.exit(0);
    });
}

// ---------- notifications ----------

fn notify(app: &AppHandle, title: &str, body: &str) {
    let _ = app.notification().builder().title(title).body(body).show();
}

fn job_title(j: &Value) -> String {
    let k = &j["spec"]["kind"];
    let t = k["command"].as_str().or(k["prompt"].as_str()).unwrap_or("Job");
    let first = t.lines().next().unwrap_or(t);
    if first.chars().count() > 60 { format!("{}…", first.chars().take(60).collect::<String>()) } else { first.to_string() }
}

/// Tell the person when their jobs finish or need them, and keep the tray fresh.
fn spawn_watchers(app: AppHandle, core: Arc<Core>) {
    tokio::spawn(async move {
        let mut seen: HashMap<String, String> = HashMap::new();
        let mut first = true;
        let msgs_seen = Mutex::new(0i64);
        loop {
            refresh_tray(&app);
            let ov = core.overview().await;
            if let Some(jobs) = ov["jobs"].as_array() {
                for j in jobs {
                    let (Some(id), Some(st)) = (j["id"].as_str(), j["status"].as_str()) else { continue };
                    let prev = seen.insert(id.to_string(), st.to_string());
                    if first || prev.as_deref() == Some(st) {
                        continue;
                    }
                    let on = j["machine_name"].as_str().unwrap_or("a teammate's machine");
                    match st {
                        "done" => notify(&app, "Job finished", &format!("{} · on {on}", job_title(j))),
                        "failed" => notify(&app, "Job failed", &format!("{} · on {on}", job_title(j))),
                        "waiting_confirm" => notify(&app, "Your OK is needed", &format!("{} was interrupted before a once-only step", job_title(j))),
                        _ => {}
                    }
                }
            }
            if let Ok(Value::Array(msgs)) = core.messages().await {
                let mut last = msgs_seen.lock().unwrap_or_else(|p| p.into_inner());
                let me = core.status().user.unwrap_or_default();
                for m in &msgs {
                    let id = m["id"].as_i64().unwrap_or(0);
                    if id > *last && !first && m["from"].as_str() != Some(me.as_str()) {
                        let kind = m["kind"].as_str().unwrap_or("");
                        let title = if kind == "stop" { format!("STOP from {}", m["from"].as_str().unwrap_or("teammate")) } else { format!("Message from {}", m["from"].as_str().unwrap_or("teammate")) };
                        notify(&app, &title, m["text"].as_str().unwrap_or(""));
                    }
                    *last = (*last).max(id);
                }
            }
            first = false;
            tokio::time::sleep(Duration::from_secs(4)).await;
        }
    });
}

/// A clicked `idlehands://join…` link: open the Join screen with it filled in.
fn handle_link(app: &AppHandle, link: &str) {
    let Some(core) = app.try_state::<Arc<Core>>() else { return };
    tracing::info!("join link received");
    if core.status().setup {
        notify(app, "Already on a team", "This Mac is already on a team. Leave it in Settings to join another.");
    } else if core.offer_join_link(link) {
        show_main(app);
    } else {
        notify(app, "That invite link doesn't look right", "Ask for a new invite.");
    }
}

pub fn run(background: bool) {
    let core = Core::new();
    let boot_core = core.clone();
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            // A link clicked while the app runs arrives as an argument (Windows/Linux).
            match args.iter().find(|a| a.starts_with("idlehands://")) {
                Some(link) => handle_link(app, link),
                None => show_main(app),
            }
        }))
        .plugin(tauri_plugin_deep_link::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_autostart::init(MacosLauncher::LaunchAgent, Some(vec!["--background"])))
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_dialog::init())
        .manage(core)
        .invoke_handler(tauri::generate_handler![
            status, overview, job, create_team, discover, join_team, leave_team, send_command, send_agent, cancel, confirm, apply, save_results, evict, take_join_link, invite,
            usage, audit, open_dashboard, check_update, install_update, messages, send_message, settings, save_settings, set_paused, setup_safe_mode, connect_claude, set_autostart, open_path
        ])
        .setup(move |app| {
            build_tray(app.handle())?;
            {
                use tauri_plugin_deep_link::DeepLinkExt;
                let h = app.handle().clone();
                app.deep_link().on_open_url(move |ev| {
                    for u in ev.urls() {
                        handle_link(&h, u.as_str());
                    }
                });
                // Opened by clicking a link.
                if let Ok(Some(urls)) = app.deep_link().get_current() {
                    for u in urls {
                        handle_link(app.handle(), u.as_str());
                    }
                }
                #[cfg(any(target_os = "linux", windows))]
                let _ = app.deep_link().register_all();
            }
            spawn_updater(app.handle().clone());
            let handle = app.handle().clone();
            let c = boot_core.clone();
            tokio::spawn(async move {
                c.boot(true).await;
                spawn_watchers(handle, c);
            });
            if background {
                if let Some(w) = app.get_webview_window("main") {
                    let _ = w.hide();
                }
            }
            Ok(())
        })
        .on_window_event(|w, ev| {
            // Closing the window keeps lending in the menu bar.
            if let WindowEvent::CloseRequested { api, .. } = ev {
                api.prevent_close();
                let _ = w.hide();
            }
        })
        .build(tauri::generate_context!())
        .expect("failed to start Idlehands");
    app.run(|app, ev| match ev {
        #[cfg(target_os = "macos")]
        RunEvent::Reopen { .. } => show_main(app),
        // ⌘Q or logout: hand borrowed jobs off first.
        RunEvent::ExitRequested { api, code: None, .. }
            if !QUITTING.load(std::sync::atomic::Ordering::SeqCst) && app.try_state::<Arc<Core>>().is_some_and(|c| c.engine_running()) =>
        {
            api.prevent_exit();
            request_quit(app);
        }
        _ => {}
    });
}
