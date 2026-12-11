#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod dialogs;
mod pty;

use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use tauri::{Manager, RunEvent, Url};

use cyclone_core::board::BoardRegistry;
use cyclone_core::process::detect_toolchains;
use cyclone_server::{default_user_data_dir, router, AppState};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

/// The in-process native backend: bound URL, graceful-shutdown trigger and the
/// shared state (whose live GHDL session is closed on exit).
struct NativeServer {
    url: String,
    shutdown: Mutex<Option<oneshot::Sender<()>>>,
    state: Arc<AppState>,
}

fn resolve_user_data_dir() -> PathBuf {
    if let Ok(v) = env::var("CYCLONE_USER_DATA_DIR") {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    if let Ok(appdata) = env::var("APPDATA") {
        if !appdata.trim().is_empty() {
            return PathBuf::from(appdata).join("CycloneIVStudio");
        }
    }
    if let Ok(profile) = env::var("USERPROFILE") {
        return PathBuf::from(profile)
            .join("AppData")
            .join("Roaming")
            .join("CycloneIVStudio");
    }
    default_user_data_dir()
}

fn append_log(log_path: &Path, line: &str) {
    if let Some(parent) = log_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(log_path) {
        let _ = writeln!(f, "{line}");
    }
}

fn js_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '<' => out.push_str("\\u003c"),
            '>' => out.push_str("\\u003e"),
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

/// Locate the asset root that contains `board/board.json`: the Tauri resource
/// directory first, then the executable directory and its ancestors, the
/// current directory and its ancestors, and finally the dev-checkout root.
fn resolve_asset_root(resource_dir: Option<PathBuf>) -> PathBuf {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(resource) = resource_dir {
        candidates.push(resource);
    }
    if let Ok(exe) = env::current_exe() {
        let mut current = exe.parent().map(Path::to_path_buf);
        for _ in 0..4 {
            let Some(dir) = current else { break };
            candidates.push(dir.clone());
            current = dir.parent().map(Path::to_path_buf);
        }
    }
    if let Ok(cwd) = env::current_dir() {
        let mut current = Some(cwd);
        for _ in 0..4 {
            let Some(dir) = current else { break };
            candidates.push(dir.clone());
            current = dir.parent().map(Path::to_path_buf);
        }
    }
    candidates.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(".."));
    candidates
        .into_iter()
        .find(|candidate| candidate.join("board").join("board.json").is_file())
        .unwrap_or_else(|| env::current_dir().unwrap_or_default())
}

fn start_native_server(
    resource_dir: Option<PathBuf>,
    user_data_dir: &Path,
) -> Result<NativeServer, String> {
    if env::var("CYCLONE_FORCE_BACKEND_FAIL").as_deref() == Ok("1") {
        return Err("Simulated backend startup failure (CYCLONE_FORCE_BACKEND_FAIL=1)".to_string());
    }
    let root = resolve_asset_root(resource_dir);
    let registry = BoardRegistry::load(&root).map_err(|e| e.to_string())?;
    let tools = tauri::async_runtime::block_on(detect_toolchains());
    let state = AppState::with_root(registry, tools, root)
        .with_user_data(user_data_dir.to_path_buf());
    // The desktop app owns the native PTY commands: keep the network terminal
    // disabled exactly like the Python sidecar launch did.
    env::set_var("CYCLONE_DISABLE_NETWORK_TERMINAL", "1");

    let listener = tauri::async_runtime::block_on(TcpListener::bind(("127.0.0.1", 0)))
        .map_err(|e| e.to_string())?;
    let addr = listener.local_addr().map_err(|e| e.to_string())?;
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let server_state = Arc::clone(&state);
    tauri::async_runtime::spawn(async move {
        let served = axum::serve(listener, router(server_state))
            .with_graceful_shutdown(async {
                let _ = shutdown_rx.await;
            })
            .await;
        if let Err(err) = served {
            eprintln!("[tauri] native cyclone-server stopped: {err}");
        }
    });
    Ok(NativeServer {
        url: format!("http://{addr}/"),
        shutdown: Mutex::new(Some(shutdown_tx)),
        state,
    })
}

fn main() {
    let pty_manager = pty::PtyManager::new();
    // The updater polls this repository's published releases (the latest.json
    // asset uploaded by the release workflow); endpoint + minisign pubkey are
    // configured in tauri.conf.json.
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .manage(pty_manager)
        .invoke_handler(tauri::generate_handler![
            pty::pty_list_shells,
            pty::pty_create,
            pty::pty_write,
            pty::pty_resize,
            pty::pty_kill,
            dialogs::dialog_pick_folder,
            dialogs::dialog_open_files,
            dialogs::dialog_save_file,
        ])
        .setup(|app| {
            let handle = app.handle().clone();
            if let Some(win) = app.get_webview_window("main") {
                let _ = win.set_theme(Some(tauri::Theme::Light));
            }
            let resource_dir = app.path().resource_dir().ok();
            let user_data = resolve_user_data_dir();
            let _ = fs::create_dir_all(user_data.join("logs"));
            let _ = fs::create_dir_all(user_data.join("projects"));
            let log_path = user_data.join("logs").join("backend.log");
            match start_native_server(resource_dir, &user_data) {
                Ok(server) => {
                    append_log(&log_path, &format!("[tauri] Native cyclone-server at {}", server.url));
                    let url = server.url.clone();
                    app.manage(server);
                    if let (Some(win), Ok(url)) = (handle.get_webview_window("main"), Url::parse(&url)) {
                        let _ = win.navigate(url);
                    }
                }
                Err(message) => {
                    append_log(&log_path, &format!("[tauri] ERROR: {message}"));
                    if let Some(win) = handle.get_webview_window("main") {
                        let js = format!(
                            "window.showBackendError && window.showBackendError({}, {});",
                            js_quote(&message),
                            js_quote(&log_path.to_string_lossy())
                        );
                        let _ = win.eval(&js);
                    }
                }
            }
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error building Cyclone IV Studio desktop app");

    app.run(|app_handle, event| {
        if matches!(event, RunEvent::ExitRequested { .. } | RunEvent::Exit) {
            app_handle.state::<pty::PtyManager>().kill_all();
            if let Some(server) = app_handle.try_state::<NativeServer>() {
                if let Ok(mut slot) = server.shutdown.lock() {
                    if let Some(tx) = slot.take() {
                        let _ = tx.send(());
                    }
                }
                // Close any active live GHDL session before the process exits.
                let state = Arc::clone(&server.state);
                tauri::async_runtime::block_on(async move {
                    if let Some(session) = state.live.lock().await.take() {
                        session.close().await;
                    }
                });
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asset_root_resolves_to_the_repo_root() {
        let root = resolve_asset_root(None);
        assert!(root.join("board").join("board.json").is_file(), "root={}", root.display());
        assert!(root.join("frontend").join("dist").is_dir() || root.join("frontend").is_dir());
    }

    #[test]
    fn user_data_dir_env_override_wins() {
        // Read-only check of the documented precedence without mutating env.
        let expected = std::env::var("CYCLONE_USER_DATA_DIR").ok();
        let resolved = resolve_user_data_dir();
        if let Some(expected) = expected.filter(|v| !v.trim().is_empty()) {
            assert_eq!(resolved, PathBuf::from(expected));
        } else {
            assert!(!resolved.as_os_str().is_empty());
        }
    }
}
