//! Axum surface exposing `cyclone-core` with parity to the Python backend.

pub mod agent_run;
pub mod quartus;
pub mod terminal;
pub mod workspace;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path as AxPath, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use cyclone_core::board::{BoardProfile, BoardRegistry, DeviceSpec, PinEntry};
use cyclone_core::elaboration::{elaborate, ElaborationOptions};
use cyclone_core::process::ToolInfo;
use cyclone_core::qsf::{parse_qsf_text, validate_qsf};
use cyclone_core::board_map::{design_bit_for_pin, map_board, BoardMap};
use cyclone_core::live_session::{LcdState, LiveConfig, LiveSession, Pace, Pacer};
use cyclone_core::pin_assigner::{
    apply_to_qsf, auto_assign, pin_table_value, read_all_qsf_assignments, PinAssignOptions,
};
use cyclone_core::sim_batch::{compile_source, simulate, SimulationRequest, ToolPaths};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
#[cfg(windows)]
use cyclone_core::process::JobGuard;

pub struct AppState {
    pub registry: std::sync::RwLock<BoardRegistry>,
    pub active_board: Mutex<String>,
    /// Runtime device variant override (`POST /api/device/select`).
    pub active_device: Mutex<Option<String>>,
    pub toolchains: Vec<ToolInfo>,
    /// Repository/bundle root, when known (used for the `/api/health` paths).
    pub root: Option<PathBuf>,
    /// Per-user data directory (`--user-data-dir`, `CYCLONE_USER_DATA_DIR`).
    pub user_data_dir: PathBuf,
    /// At most one live session (the REST transport serializes commands).
    pub live: tokio::sync::Mutex<Option<LiveSession>>,
    pub live_pace: Mutex<Pace>,
}

/// Platform default for mutable user data, matching the Python `paths.py`.
pub fn default_user_data_dir() -> PathBuf {
    if let Ok(value) = std::env::var("CYCLONE_USER_DATA_DIR") {
        if !value.trim().is_empty() {
            return PathBuf::from(value);
        }
    }
    if let Ok(appdata) = std::env::var("APPDATA") {
        if !appdata.trim().is_empty() {
            return PathBuf::from(appdata).join("CycloneIVStudio");
        }
    }
    if let Ok(profile) = std::env::var("USERPROFILE") {
        return PathBuf::from(profile).join("AppData").join("Roaming").join("CycloneIVStudio");
    }
    std::env::temp_dir().join("CycloneIVStudio")
}

impl AppState {
    pub fn new(registry: BoardRegistry, toolchains: Vec<ToolInfo>) -> Arc<Self> {
        let active = registry.default_id().to_owned();
        Arc::new(AppState {
            registry: std::sync::RwLock::new(registry),
            active_board: Mutex::new(active),
            active_device: Mutex::new(None),
            toolchains,
            root: None,
            user_data_dir: default_user_data_dir(),
            live: tokio::sync::Mutex::new(None),
            live_pace: Mutex::new(Pace::Max),
        })
    }

    pub fn with_root(registry: BoardRegistry, toolchains: Vec<ToolInfo>, root: PathBuf) -> Arc<Self> {
        let active = registry.default_id().to_owned();
        Arc::new(AppState {
            registry: std::sync::RwLock::new(registry),
            active_board: Mutex::new(active),
            active_device: Mutex::new(None),
            toolchains,
            root: Some(root),
            user_data_dir: default_user_data_dir(),
            live: tokio::sync::Mutex::new(None),
            live_pace: Mutex::new(Pace::Max),
        })
    }

    /// Override the user-data directory (CLI `--user-data-dir`) and load any
    /// boards imported there in a previous run.
    pub fn with_user_data(self: Arc<Self>, dir: PathBuf) -> Arc<Self> {
        let mut state = self;
        let inner = Arc::get_mut(&mut state).expect("state is not shared yet");
        inner.user_data_dir = dir.clone();
        if let Ok(registry) = inner.registry.get_mut() {
            registry.load_extra_dir(&dir.join("boards"));
        }
        state
    }

    pub fn active_board(&self) -> Option<BoardProfile> {
        let id = self.active_board.lock().ok()?.clone();
        let mut profile = {
            let registry = self.registry.read().ok()?;
            registry
                .get(&id)
                .or_else(|| registry.default_board())?
                .clone()
        };
        if let Some(key) = self.active_device.lock().ok().and_then(|g| g.clone()) {
            if profile.devices.keys().any(|k| k.eq_ignore_ascii_case(&key)) {
                profile.board.fpga = Some(json!(key));
            }
        }
        Some(profile)
    }

    pub fn active_id(&self) -> String {
        self.active_board
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|_| {
                self.registry
                    .read()
                    .map(|r| r.default_id().to_owned())
                    .unwrap_or_default()
            })
    }

    pub fn set_active(&self, id: &str) -> Result<(), String> {
        let profile = {
            let registry = self.registry.read().map_err(|_| "board registry poisoned".to_owned())?;
            let profile = registry.get(id).ok_or_else(|| format!("unknown board '{id}'"))?;
            profile.id.clone()
        };
        *self.active_board.lock().map_err(|_| "board state poisoned".to_owned())? = profile;
        Ok(())
    }
}

fn error_response(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({"ok": false, "message": message.into(), "errors": []}))).into_response()
}

fn device_json(board: &BoardProfile) -> Value {
    let Some(device) = board.device() else { return Value::Null };
    let key = device.key.clone().unwrap_or_default();
    json!({
        "family": device.family,
        "part": device.part,
        "quartusDevice": device.quartus_device,
        "package": device.package,
        "speedGrade": device.speed_grade,
        "logicElements": device.logic_elements,
        "m9kBlocks": device.m9k_blocks,
        "m9kKbit": device.memory_kbit,
        "multipliers18x18": device.multipliers18x18,
        "plls": device.plls,
        "userIo": device.user_io,
        "defaultIoStandard": device.io_standard,
        "coreVoltage": device.core_voltage,
        "pinMap": Value::Null,
        "modelNotes": board.board.model_notes,
        "selected": key,
    })
}

fn device_list_json(board: &BoardProfile) -> Value {
    let mut map = serde_json::Map::new();
    for (key, device) in &board.devices {
        map.insert(key.clone(), serde_json::to_value(device).unwrap_or(Value::Null));
    }
    Value::Object(map)
}

fn board_profile_json(board: &BoardProfile) -> Value {
    let mut profile = board
        .raw
        .get("board")
        .cloned()
        .unwrap_or_else(|| json!({}));
    if let Value::Object(map) = &mut profile {
        map.insert("pinMap".into(), serde_json::to_value(&board.pin_map).unwrap_or(json!({})));
        map.insert("facts".into(), board.raw.get("facts").cloned().unwrap_or(json!([])));
        map.entry("id").or_insert_with(|| json!(board.id));
        map.entry("layout3d").or_insert_with(|| board.raw.get("layout3d").cloned().unwrap_or(json!({})));
    }
    profile
}

fn board_summary(board: &BoardProfile, default_id: &str) -> Value {
    let part = board.device().and_then(|d| d.part.clone()).unwrap_or_default();
    let fpga = board
        .board
        .fpga
        .clone()
        .filter(|v| !v.is_null())
        .unwrap_or_else(|| json!(part));
    json!({
        "id": board.id,
        "name": if board.board.name.is_empty() { board.id.clone() } else { board.board.name.clone() },
        "vendor": board.board.vendor.clone().unwrap_or_default(),
        "fpga": fpga,
        "part": part,
        "clockHz": board.clock_hz().unwrap_or(0.0),
        "leds": board.board.leds.as_ref().map(|l| l.pins().len()).unwrap_or(0),
        "buttons": board.board.buttons.as_ref().map(|l| l.pins().len()).unwrap_or(0),
        "switches": board.board.switches.as_ref().map(|l| l.pins().len()).unwrap_or(0),
        "hasLayout3d": board.raw.get("layout3d").map(|v| !v.is_null()).unwrap_or(false)
            || board.board.layout_3d.is_some(),
        "default": board.id == default_id,
    })
}

pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/api/version", get(version))
        .route("/api/health", get(health))
        .route("/api/boards", get(boards))
        .route("/api/boards/select", post(select_board))
        .route("/api/boards/import", post(boards_import))
        .route("/api/board", get(board))
        .route("/api/device", get(device))
        .route("/api/device/select", post(device_select))
        .route("/api/examples", get(examples))
        .route("/api/examples/{id}", get(example))
        .route("/api/settings", get(get_settings).post(save_settings))
        .route("/api/workspace/files", get(workspace_files))
        .route("/api/workspace/open", post(workspace_open))
        .route("/api/workspace/open-files", post(workspace_open_files))
        .route("/api/workspace/write", post(workspace_write))
        .route("/api/workspace/delete", post(workspace_delete))
        .route("/api/agent-line/run", post(agent_line_run))
        .route("/api/qsf/validate", post(qsf_validate))
        .route("/api/elaborate", post(elaborate_endpoint))
        .route("/api/simulate", get(simulate_options).post(simulate_endpoint))
        .route("/api/quartus/compile", post(quartus_compile))
        .route("/api/quartus/open-gui", post(quartus_open_gui))
        .route("/api/quartus/programmer", post(quartus_programmer))
        .route("/api/quartus/simulate-netlist", post(quartus_simulate_netlist))
        .route("/api/terminal/shells", get(terminal_shells))
        .route("/api/terminal/exec", post(terminal_exec))
        .route("/ws/terminal", get(ws_terminal))
        .route("/api/compile", post(compile_endpoint))
        .route("/api/live/start", post(live_start))
        .route("/api/live/step", post(live_step))
        .route("/api/live/input", post(live_input))
        .route("/api/live/pace", post(live_pace))
        .route("/api/live/state", get(live_state))
        .route("/api/live/stop", post(live_stop))
        .route("/api/pins/auto-assign", post(pins_auto_assign))
        .route("/api/pins/table", get(pins_table).post(pins_table))
        .route("/ws", get(ws_handler))
        .route("/", get(index))
        .route("/static/{*path}", get(static_under_prefix))
        .fallback(static_fallback)
        .with_state(state)
}

async fn version() -> Json<Value> {
    Json(json!({"ok": true, "version": env!("CARGO_PKG_VERSION")}))
}

async fn health(State(state): State<Arc<AppState>>) -> Json<Value> {
    let board = state.active_board();
    let ghdl = state.toolchains.iter().find(|t| t.name == "ghdl");
    let tools: Vec<Value> = state
        .toolchains
        .iter()
        .map(|t| {
            json!({
                "name": t.name,
                "available": t.available(),
                "path": t.path.as_ref().map(|p| p.to_string_lossy().to_string()),
                "version": t.version,
            })
        })
        .collect();
    Json(json!({
        "ok": ghdl.map(|t| t.available()).unwrap_or(false),
        "engine": "rust",
        "appVersion": env!("CARGO_PKG_VERSION"),
        "version": ghdl.and_then(|t| t.version.clone()),
        "ghdl": ghdl.and_then(|t| t.path.as_ref().map(|p| p.to_string_lossy().to_string())),
        "toolchains": tools,
        "frontend": state.root.as_ref().map(|r| r.join("frontend").to_string_lossy().to_string()),
        "userDataDir": state.user_data_dir.to_string_lossy(),
        "activeBoard": state.active_id(),
        "device": board.as_ref().map(device_json).unwrap_or(Value::Null),
    }))
}

async fn boards(State(state): State<Arc<AppState>>) -> Json<Value> {
    let summaries: Vec<Value> = match state.registry.read() {
        Ok(registry) => {
            let default_id = registry.default_id().to_owned();
            registry.boards().map(|b| board_summary(b, &default_id)).collect()
        }
        Err(_) => Vec::new(),
    };
    Json(json!({"ok": true, "activeBoard": state.active_id(), "boards": summaries}))
}

async fn select_board(State(state): State<Arc<AppState>>, Json(payload): Json<Value>) -> Response {
    let id = payload
        .get("board")
        .or_else(|| payload.get("id"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    match state.set_active(id) {
        Ok(()) => {
            let board = state.active_board();
            Json(json!({
                "ok": true,
                "activeBoard": state.active_id(),
                "board": board.as_ref().map(board_profile_json).unwrap_or(Value::Null),
                "device": board.as_ref().map(device_json).unwrap_or(Value::Null),
            }))
            .into_response()
        }
        Err(message) => error_response(StatusCode::BAD_REQUEST, message),
    }
}

async fn board(State(state): State<Arc<AppState>>) -> Json<Value> {
    let board = state.active_board();
    Json(json!({
        "ok": true,
        "board": board.as_ref().map(board_profile_json).unwrap_or(Value::Null),
        "device": board.as_ref().map(device_json).unwrap_or(Value::Null),
    }))
}

async fn device(State(state): State<Arc<AppState>>) -> Json<Value> {
    let board = state.active_board();
    Json(json!({
        "ok": true,
        "device": board.as_ref().map(device_json).unwrap_or(Value::Null),
        "devices": board.as_ref().map(device_list_json).unwrap_or(Value::Null),
    }))
}

async fn device_select(State(state): State<Arc<AppState>>, Json(payload): Json<Value>) -> Response {
    let key = payload
        .get("device")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let Some(board) = state.active_board() else {
        return error_response(StatusCode::BAD_REQUEST, "no board profile loaded");
    };
    if !board.devices.keys().any(|k| k.eq_ignore_ascii_case(&key)) {
        let mut known: Vec<String> = board.devices.keys().cloned().collect();
        known.sort();
        return error_response(
            StatusCode::BAD_REQUEST,
            format!("unknown device '{key}'; expected one of {known:?}"),
        );
    }
    if let Ok(mut guard) = state.active_device.lock() {
        *guard = Some(key.clone());
    }
    let board = state.active_board().unwrap_or(board);
    Json(json!({"ok": true, "device": device_json(&board), "selected": key})).into_response()
}

fn summaries(state: &AppState) -> Vec<Value> {
    match state.registry.read() {
        Ok(registry) => {
            let default_id = registry.default_id().to_owned();
            registry.boards().map(|b| board_summary(b, &default_id)).collect()
        }
        Err(_) => Vec::new(),
    }
}

async fn boards_import(State(state): State<Arc<AppState>>, Json(payload): Json<Value>) -> Response {
    if !payload.is_object() {
        return error_response(StatusCode::BAD_REQUEST, "Expected a board manifest object");
    }
    let manifest = payload
        .get("manifest")
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or_else(|| payload.clone());
    let select = match payload.get("select") {
        Some(Value::Bool(flag)) => *flag,
        Some(other) => match other.as_str() {
            Some(text) => matches!(text.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"),
            None => false,
        },
        None => true,
    };
    let provisional = state.user_data_dir.join("boards").join("import").join("board.json");
    let profile = match cyclone_core::board::profile_from_value(manifest.clone(), &provisional, None) {
        Ok(profile) => profile,
        Err(err) => return error_response(StatusCode::BAD_REQUEST, err.to_string()),
    };
    let id = profile.id.clone();
    let path = state.user_data_dir.join("boards").join(&id).join("board.json");
    let profile = match cyclone_core::board::profile_from_value(manifest.clone(), &path, Some(&id)) {
        Ok(profile) => profile,
        Err(err) => return error_response(StatusCode::BAD_REQUEST, err.to_string()),
    };
    if let Some(parent) = path.parent() {
        if let Err(err) = std::fs::create_dir_all(parent) {
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, format!("cannot save board: {err}"));
        }
    }
    let text = serde_json::to_string_pretty(&manifest).unwrap_or_default();
    if let Err(err) = std::fs::write(&path, text) {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, format!("cannot save board: {err}"));
    }
    if let Ok(mut registry) = state.registry.write() {
        registry.register(profile);
    }
    if select {
        let _ = state.set_active(&id);
    }
    let active = state.active_board();
    Json(json!({
        "ok": true,
        "activeBoard": state.active_id(),
        "board": active.as_ref().map(board_profile_json),
        "device": active.as_ref().map(device_json),
        "boards": summaries(&state),
    }))
    .into_response()
}

const EXAMPLE_DESCRIPTIONS: &[(&str, &str)] = &[
    ("counter", "8-bit free-running counter with synchronous reset, wired to the LEDs."),
    ("gated_counter", "Counter that only runs while `enable` is high; try a toggle stimulus."),
    ("seven_segment", "Hex input decoded onto a 7-segment display."),
    ("traffic_light", "Moore finite state machine driving red / yellow / green LEDs."),
    ("uart_tx", "Continuous 8N1 UART transmitter with a simulation-friendly TX_DIV."),
    ("debounce", "Synchroniser and edge detector for a mechanical push button."),
    ("sevseg_keys", "4-digit display driven by the DIP/keys (s1..s4)."),
    ("buzzb", "Real 4-tone latched buzzer with a 5 s release-hold timer."),
];

fn list_examples(root: &Path) -> Vec<Value> {
    let dir = root.join("examples");
    let Ok(entries) = std::fs::read_dir(&dir) else { return Vec::new() };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().map(|e| e.eq_ignore_ascii_case("vhd")).unwrap_or(false))
        .collect();
    paths.sort();
    let mut out = Vec::new();
    for path in paths {
        let Ok(source) = std::fs::read_to_string(&path) else { continue };
        let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        let entity = elaborate(
            &[(path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(), source.clone())],
            &ElaborationOptions::default(),
        )
        .top;
        let description = EXAMPLE_DESCRIPTIONS
            .iter()
            .find(|(name, _)| *name == stem)
            .map(|(_, text)| *text)
            .unwrap_or("Example design.");
        out.push(json!({
            "id": stem,
            "name": stem,
            "file": path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
            "entity": entity,
            "description": description,
            "source": source,
        }));
    }
    out
}

async fn examples(State(state): State<Arc<AppState>>) -> Json<Value> {
    let root = state.root.clone().unwrap_or_else(|| PathBuf::from("."));
    Json(json!({"ok": true, "examples": list_examples(&root)}))
}

async fn example(State(state): State<Arc<AppState>>, AxPath(id): AxPath<String>) -> Response {
    let root = state.root.clone().unwrap_or_else(|| PathBuf::from("."));
    match list_examples(&root)
        .into_iter()
        .find(|item| item["id"].as_str().unwrap_or("").eq_ignore_ascii_case(&id))
    {
        Some(item) => Json(json!({"ok": true, "example": item})).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({"ok": false, "message": format!("Unknown example '{id}'"), "errors": []})),
        )
            .into_response(),
    }
}

fn settings_path(state: &AppState) -> PathBuf {
    state.user_data_dir.join("settings.json")
}

fn read_settings_file(state: &AppState) -> BTreeMap<String, String> {
    let defaults = || -> BTreeMap<String, String> {
        BTreeMap::from([
            ("quartusPath".to_owned(), String::new()),
            ("modelsimPath".to_owned(), String::new()),
            ("defaultShell".to_owned(), "powershell".to_owned()),
            (
                "projectDir".to_owned(),
                state.user_data_dir.join("projects").to_string_lossy().into_owned(),
            ),
        ])
    };
    let mut merged = defaults();
    let text = std::fs::read_to_string(settings_path(state)).unwrap_or_default();
    if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&text) {
        for key in ["quartusPath", "modelsimPath", "defaultShell", "projectDir"] {
            if let Some(value) = map.get(key).and_then(Value::as_str) {
                if !value.is_empty() || key.ends_with("Path") {
                    merged.insert(key.to_owned(), value.to_owned());
                }
            }
        }
    }
    merged
}

fn settings_payload(state: &AppState) -> Value {
    let settings = read_settings_file(state);
    let quartus = quartus::probe_quartus(settings.get("quartusPath").map(String::as_str));
    let modelsim = quartus::probe_modelsim(
        settings.get("modelsimPath").map(String::as_str),
        quartus.get("path").and_then(Value::as_str),
    );
    json!({"settings": settings, "quartus": quartus, "modelsim": modelsim})
}

async fn get_settings(State(state): State<Arc<AppState>>) -> Json<Value> {
    let mut body = settings_payload(&state);
    if let Value::Object(map) = &mut body {
        map.insert("ok".into(), json!(true));
    }
    Json(body)
}

async fn save_settings(State(state): State<Arc<AppState>>, Json(payload): Json<Value>) -> Response {
    if !payload.is_object() {
        return error_response(StatusCode::BAD_REQUEST, "Expected a settings JSON object");
    }
    let mut merged = read_settings_file(&state);
    if let Value::Object(map) = &payload {
        for key in ["quartusPath", "modelsimPath", "defaultShell", "projectDir"] {
            if let Some(value) = map.get(key) {
                if !value.is_null() {
                    let text = match value {
                        Value::String(text) => text.trim().to_owned(),
                        other => other.to_string(),
                    };
                    merged.insert(key.to_owned(), text);
                }
            }
        }
    }
    let _ = std::fs::create_dir_all(&state.user_data_dir);
    let text = serde_json::to_string_pretty(&merged).unwrap_or_default();
    if let Err(err) = std::fs::write(settings_path(&state), text) {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, format!("cannot save settings: {err}"));
    }
    let mut body = settings_payload(&state);
    if let Value::Object(map) = &mut body {
        map.insert("ok".into(), json!(true));
    }
    Json(body).into_response()
}

#[derive(serde::Deserialize)]
struct DirQuery {
    dir: Option<String>,
}

async fn workspace_files(Query(query): Query<DirQuery>) -> Response {
    match workspace::scan_workspace(query.dir.as_deref().unwrap_or(""), 3) {
        Ok(value) => Json(value).into_response(),
        Err(message) => error_response(StatusCode::BAD_REQUEST, message),
    }
}

async fn workspace_open(Json(payload): Json<Value>) -> Response {
    let raw = payload.get("dir").and_then(Value::as_str).unwrap_or("").trim().to_owned();
    if raw.is_empty() {
        return error_response(StatusCode::BAD_REQUEST, "Workspace directory path is required");
    }
    let target = match PathBuf::from(&raw).canonicalize() {
        Ok(path) if path.is_dir() => path,
        _ => return error_response(StatusCode::BAD_REQUEST, format!("Directory does not exist: {raw}")),
    };
    match workspace::scan_workspace(&target.to_string_lossy(), 3) {
        Ok(value) => Json(value).into_response(),
        Err(message) => error_response(StatusCode::BAD_REQUEST, message),
    }
}

async fn workspace_open_files(Json(payload): Json<Value>) -> Response {
    let paths: Vec<String> = payload
        .get("paths")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    match workspace::open_files(&paths) {
        Ok(value) => Json(value).into_response(),
        Err(message) => error_response(StatusCode::BAD_REQUEST, message),
    }
}

async fn workspace_write(Json(payload): Json<Value>) -> Response {
    let dir = payload.get("dir").and_then(Value::as_str).unwrap_or("");
    let files = payload.get("files").and_then(Value::as_array).cloned().unwrap_or_default();
    match workspace::write_workspace_files(dir, &files) {
        Ok(value) => Json(value).into_response(),
        Err(message) => error_response(StatusCode::BAD_REQUEST, message),
    }
}

async fn workspace_delete(Json(payload): Json<Value>) -> Response {
    let dir = payload.get("dir").and_then(Value::as_str).unwrap_or("");
    let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
    match workspace::delete_workspace_file(dir, name) {
        Ok(value) => Json(value).into_response(),
        Err(message) => error_response(StatusCode::BAD_REQUEST, message),
    }
}

/// Quiet "---" line: run the agent headless and wait for it (see agent_run.rs).
async fn agent_line_run(Json(payload): Json<Value>) -> Response {
    let field = |k: &str| payload.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
    match agent_run::run_line_agent(
        &field("dir"), &field("file"), &field("prompt"), &field("request"), &field("agent"),
        agent_run::AGENT_RUN_TIMEOUT,
    )
    .await
    {
        Ok(value) => Json(value).into_response(),
        Err(message) => error_response(StatusCode::BAD_REQUEST, message),
    }
}

// ---------------------------------------------------------------------------
// Quartus / ModelSim / Terminal
// ---------------------------------------------------------------------------

fn configured_quartus(state: &AppState, payload: &Value) -> String {
    payload
        .get("quartusPath")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .filter(|s| !s.trim().is_empty())
        .or_else(|| read_settings_file(state).get("quartusPath").cloned())
        .unwrap_or_default()
}

fn configured_modelsim(state: &AppState, payload: &Value) -> Option<String> {
    payload
        .get("modelsimPath")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .filter(|s| !s.trim().is_empty())
        .or_else(|| read_settings_file(state).get("modelsimPath").cloned())
        .filter(|s| !s.trim().is_empty())
}

fn project_from_payload(
    state: &AppState,
    payload: &Value,
    board: &BoardProfile,
) -> Result<Value, Response> {
    let files: Vec<Value> = payload
        .get("files")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let files = if files.is_empty() {
        payload
            .get("vhdl")
            .and_then(Value::as_str)
            .map(|vhdl| vec![json!({"name": "design.vhd", "content": vhdl})])
            .unwrap_or_default()
    } else {
        files
    };
    if files.is_empty() {
        return Err(error_response(StatusCode::BAD_REQUEST, "No HDL files to build"));
    }
    let top = payload
        .get("top")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .filter(|t| !t.trim().is_empty())
        .unwrap_or_else(|| {
            files
                .first()
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str)
                .and_then(|name| Path::new(name).file_stem())
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "design".to_owned())
        });
    let project_name = quartus::sanitize_project_name(
        payload.get("projectName").and_then(Value::as_str).unwrap_or(&top),
    );
    let project_root = payload
        .get("projectDir")
        .and_then(Value::as_str)
        .filter(|p| !p.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| state.user_data_dir.join("projects"));
    let project_dir = project_root.join(&project_name);
    let device = board
        .device()
        .and_then(|d| d.quartus_device.clone().or_else(|| d.part.clone()))
        .unwrap_or_default();
    let family = board.device().and_then(|d| d.family.clone()).unwrap_or_default();
    quartus::sync_quartus_project(
        &project_dir,
        &project_name,
        &files,
        &top,
        payload.get("qsf").and_then(Value::as_str).unwrap_or(""),
        &device,
        &family,
        quartus::sdc_clock_period_ns(board),
    )
    .map_err(|e| error_response(StatusCode::BAD_REQUEST, e))
}

async fn quartus_compile(State(state): State<Arc<AppState>>, Json(payload): Json<Value>) -> Response {
    let Some(board) = state.active_board() else {
        return error_response(StatusCode::BAD_REQUEST, "no board profile loaded");
    };
    let q_path = configured_quartus(&state, &payload);
    let q_info = quartus::probe_quartus(Some(&q_path));
    if q_info["valid"] != true {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "ok": false, "missingQuartus": true,
                "error": q_info["error"], "quartus": q_info,
            })),
        )
            .into_response();
    }
    let project = match project_from_payload(&state, &payload, &board) {
        Ok(project) => project,
        Err(response) => return response,
    };
    let project_dir = PathBuf::from(project["projectDir"].as_str().unwrap_or_default());
    let project_name = project["projectName"].as_str().unwrap_or("design");
    let mut result = quartus::run_quartus_compile(
        q_info["path"].as_str().unwrap_or(&q_path),
        &project_dir,
        project_name,
        payload.get("stage").and_then(Value::as_str),
    )
    .await;
    result["project"] = project;
    let status = if result["ok"] == true { StatusCode::OK } else { StatusCode::BAD_REQUEST };
    (status, Json(result)).into_response()
}

async fn quartus_open_gui(State(state): State<Arc<AppState>>, Json(payload): Json<Value>) -> Response {
    let q_path = configured_quartus(&state, &payload);
    let qpf = match payload.get("qpfPath").and_then(Value::as_str).filter(|p| !p.trim().is_empty()) {
        Some(path) => Some(PathBuf::from(path)),
        None => {
            if payload.get("files").is_some() || payload.get("vhdl").is_some() {
                let Some(board) = state.active_board() else {
                    return error_response(StatusCode::BAD_REQUEST, "no board profile loaded");
                };
                match project_from_payload(&state, &payload, &board) {
                    Ok(project) => project["qpfPath"].as_str().map(PathBuf::from),
                    Err(response) => return response,
                }
            } else {
                None
            }
        }
    };
    let result = quartus::launch_quartus_gui(qpf.as_deref(), &q_path);
    let status = if result["ok"] == true { StatusCode::OK } else { StatusCode::BAD_REQUEST };
    (status, Json(result)).into_response()
}

async fn quartus_programmer(State(state): State<Arc<AppState>>, Json(payload): Json<Value>) -> Response {
    let q_path = configured_quartus(&state, &payload);
    let sof = payload.get("sofPath").and_then(Value::as_str).filter(|p| !p.trim().is_empty()).map(PathBuf::from);
    let result = quartus::launch_quartus_programmer(&q_path, sof.as_deref());
    let status = if result["ok"] == true { StatusCode::OK } else { StatusCode::BAD_REQUEST };
    (status, Json(result)).into_response()
}

async fn quartus_simulate_netlist(State(state): State<Arc<AppState>>, Json(payload): Json<Value>) -> Response {
    let vho = payload.get("vhoPath").and_then(Value::as_str).unwrap_or("").trim().to_owned();
    if !vho.is_empty() && Path::new(&vho).is_file() {
        let ms_path = configured_modelsim(&state, &payload);
        let q_path = configured_quartus(&state, &payload);
        let duration = payload.get("duration").and_then(Value::as_f64).unwrap_or(2000.0);
        let result = quartus::simulate_vho(
            Path::new(&vho),
            ms_path.as_deref(),
            if q_path.is_empty() { None } else { Some(q_path.as_str()) },
            duration,
        )
        .await;
        if result["ok"] == true {
            return (StatusCode::OK, Json(result)).into_response();
        }
    }
    // Fallback: the built-in GHDL simulator over the same sources.
    let sources = sources_from_payload(&payload);
    if sources.is_empty() {
        return error_response(
            StatusCode::BAD_REQUEST,
            "No EDA netlist or HDL source available to simulate",
        );
    }
    let Some(board) = state.active_board() else {
        return error_response(StatusCode::BAD_REQUEST, "no board profile loaded");
    };
    let request: SimulationRequest = match serde_json::from_value(payload) {
        Ok(request) => request,
        Err(err) => return error_response(StatusCode::BAD_REQUEST, format!("invalid simulation request: {err}")),
    };
    let mut result = simulate(request, &board, &tool_paths(&state)).await;
    result.engine = "builtin-ghdl".to_owned();
    let status = if result.ok { StatusCode::OK } else { StatusCode::BAD_REQUEST };
    (status, Json(serde_json::to_value(result).unwrap_or(Value::Null))).into_response()
}

async fn simulate_options() -> Json<Value> {
    Json(json!({
        "ok": true,
        "options": {
            "duration": {"min": 10, "max": 1000000, "default": 1000},
            "clockPeriod": {"min": 1, "max": 1000, "default": 10},
            "resetCycles": {"min": 0, "max": 1000, "default": 2},
            "stimulusKinds": ["constant", "toggle", "pulse", "sequence"],
        },
    }))
}

async fn terminal_shells() -> Json<Value> {
    Json(json!({"ok": true, "shells": terminal::list_available_shells()}))
}

async fn terminal_exec(State(state): State<Arc<AppState>>, Json(payload): Json<Value>) -> Response {
    if terminal::terminal_disabled() {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"ok": false, "error": "Network terminal disabled in desktop mode"})),
        )
            .into_response();
    }
    let command = payload.get("command").and_then(Value::as_str).unwrap_or("");
    if command.trim().is_empty() {
        return Json(json!({"ok": false, "error": "No command provided"})).into_response();
    }
    let cwd = terminal::resolve_cwd(
        payload.get("cwd").and_then(Value::as_str),
        state.root.as_deref(),
        &state.user_data_dir,
    );
    let timeout = payload.get("timeout").and_then(Value::as_f64).unwrap_or(15.0);
    Json(terminal::exec_terminal_command(command, &cwd, timeout).await).into_response()
}

// ---------------------------------------------------------------------------
// Static frontend serving
// ---------------------------------------------------------------------------

fn frontend_root(state: &AppState) -> Option<PathBuf> {
    let bases: Vec<PathBuf> = state
        .root
        .clone()
        .into_iter()
        .chain(std::env::var("CYCLONE_BUNDLE_DIR").ok().map(PathBuf::from))
        .collect();
    for base in bases {
        let dist = base.join("frontend").join("dist");
        if dist.is_dir() {
            return Some(dist);
        }
        let plain = base.join("frontend");
        if plain.is_dir() {
            return Some(plain);
        }
    }
    None
}

fn content_type(path: &Path) -> &'static str {
    match path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default()
        .as_str()
    {
        "html" | "htm" => "text/html; charset=utf-8",
        "js" | "mjs" => "application/javascript",
        "css" => "text/css",
        "json" | "map" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        "woff" => "font/woff",
        "ttf" => "font/ttf",
        "wasm" => "application/wasm",
        "txt" | "md" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn safe_static(root: &Path, rel: &str) -> Option<PathBuf> {
    let rel_path = Path::new(rel);
    if rel_path.is_absolute()
        || rel_path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir | std::path::Component::RootDir | std::path::Component::Prefix(_)))
    {
        return None;
    }
    let root = root.canonicalize().ok()?;
    let target = root.join(rel_path);
    let canonical = target.canonicalize().ok()?;
    if !canonical.starts_with(&root) || !canonical.is_file() {
        return None;
    }
    Some(canonical)
}

fn serve_frontend(state: &AppState, rel: &str, spa_fallback: bool) -> Response {
    let Some(root) = frontend_root(state) else {
        return error_response(StatusCode::NOT_FOUND, "frontend not found");
    };
    let requested = rel.trim_start_matches('/');
    if requested.split(['/', '\\']).any(|part| part == "..") {
        return error_response(StatusCode::BAD_REQUEST, "invalid path");
    }
    let file = if requested.is_empty() {
        safe_static(&root, "index.html")
    } else {
        safe_static(&root, requested)
    }
    .or_else(|| if spa_fallback { safe_static(&root, "index.html") } else { None });
    let Some(file) = file else {
        return error_response(StatusCode::NOT_FOUND, "not found");
    };
    match std::fs::read(&file) {
        Ok(bytes) => (
            StatusCode::OK,
            [(axum::http::header::CONTENT_TYPE, content_type(&file))],
            bytes,
        )
            .into_response(),
        Err(_) => error_response(StatusCode::NOT_FOUND, "not found"),
    }
}

async fn index(State(state): State<Arc<AppState>>) -> Response {
    serve_frontend(&state, "", true)
}

async fn static_under_prefix(State(state): State<Arc<AppState>>, AxPath(path): AxPath<String>) -> Response {
    serve_frontend(&state, &path, false)
}

async fn static_fallback(State(state): State<Arc<AppState>>, uri: axum::http::Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    if path == "api" || path.starts_with("api/") || path == "ws" || path.starts_with("ws/") {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"ok": false, "message": "Not found", "errors": []})),
        )
            .into_response();
    }
    serve_frontend(&state, path, true)
}

fn sources_from_payload(payload: &Value) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if let Some(files) = payload.get("files").and_then(Value::as_array) {
        for item in files {
            let name = item.get("name").and_then(Value::as_str).unwrap_or("design.vhd");
            let content = item
                .get("content")
                .or_else(|| item.get("vhdl"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            out.push((name.to_owned(), content.to_owned()));
        }
    }
    if out.is_empty() {
        if let Some(vhdl) = payload.get("vhdl").and_then(Value::as_str) {
            out.push((format!("design{}.vhd", if vhdl.is_empty() { 0 } else { 1 }), vhdl.to_owned()));
        }
    }
    out
}

async fn qsf_validate(State(state): State<Arc<AppState>>, Json(payload): Json<Value>) -> Response {
    let Some(board) = state.active_board() else {
        return error_response(StatusCode::BAD_REQUEST, "no board profile loaded");
    };
    let text = payload
        .get("qsf")
        .or_else(|| payload.get("text"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    if text.trim().is_empty() {
        return error_response(StatusCode::BAD_REQUEST, "No QSF text provided");
    }
    let known: Option<BTreeSet<String>> = payload.get("knownPorts").and_then(Value::as_array).map(|items| {
        items.iter().filter_map(Value::as_str).map(|s| s.to_ascii_uppercase()).collect()
    });
    let doc = parse_qsf_text(text);
    let val = validate_qsf(&doc, &board, known.as_ref());
    Json(json!({
        "ok": val.ok(),
        "errors": val.errors,
        "warnings": val.warnings,
        "assignments": val.assignments,
        "pins": val.pins,
        "bitPins": val.bit_pins,
        "top": val.top,
        "device": val.device,
        "family": val.family,
        "files": val.files,
    }))
    .into_response()
}

async fn elaborate_endpoint(State(state): State<Arc<AppState>>, Json(payload): Json<Value>) -> Response {
    let sources = sources_from_payload(&payload);
    if sources.is_empty() {
        return error_response(StatusCode::BAD_REQUEST, "No VHDL source provided");
    }
    let mut options = ElaborationOptions::default();
    if let Some(generics) = payload.get("generics").and_then(Value::as_object) {
        for (key, value) in generics {
            if let Some(v) = value.as_i64() {
                options.generics.insert(key.clone(), v);
            }
        }
    }
    options.top = payload.get("top").and_then(Value::as_str).map(str::to_owned);
    let board = match payload.get("boardId").and_then(Value::as_str) {
        Some(id) => state.registry.read().ok().and_then(|r| r.get(id).cloned()),
        None => state.active_board(),
    };
    options.board = board;
    let result = elaborate(&sources, &options);
    let ok = result.diagnostics.is_empty();
    Json(json!({
        "ok": ok,
        "entities": result.entities,
        "top": result.top,
        "warnings": result.warnings,
        "diagnostics": result.diagnostics,
    }))
    .into_response()
}

/// Build the toolchain paths from the state's discovered tools and root.
pub fn tool_paths(state: &AppState) -> ToolPaths {
    let find = |name: &str| {
        state
            .toolchains
            .iter()
            .find(|t| t.name == name)
            .and_then(|t| t.path.clone())
    };
    ToolPaths {
        ghdl: find("ghdl"),
        iverilog: find("iverilog"),
        vvp: find("vvp"),
        models_dir: state.root.as_ref().map(|r| r.join("board").join("models")),
    }
}

async fn compile_endpoint(State(state): State<Arc<AppState>>, Json(payload): Json<Value>) -> Response {
    let requested_board = payload.get("boardId").and_then(Value::as_str);
    let board = match board_for(&state, requested_board) {
        Ok(board) => board,
        Err(response) => return response,
    };
    let request: SimulationRequest = match serde_json::from_value(payload) {
        Ok(request) => request,
        Err(err) => return error_response(StatusCode::BAD_REQUEST, format!("invalid compile request: {err}")),
    };
    let result = compile_source(&request, &board, &tool_paths(&state)).await;
    let status = if result.ok { StatusCode::OK } else { StatusCode::BAD_REQUEST };
    (status, Json(serde_json::to_value(result).unwrap_or(Value::Null))).into_response()
}

async fn simulate_endpoint(State(state): State<Arc<AppState>>, Json(payload): Json<Value>) -> Response {
    let requested_board = payload.get("boardId").and_then(Value::as_str);
    let board = match requested_board {
        Some(id) => match state.registry.read().ok().and_then(|r| r.get(id).cloned()) {
            Some(board) => board,
            None => return error_response(StatusCode::BAD_REQUEST, format!("unknown board '{id}'")),
        },
        None => match state.active_board() {
            Some(board) => board,
            None => return error_response(StatusCode::BAD_REQUEST, "no board profile loaded"),
        },
    };
    let request: SimulationRequest = match serde_json::from_value(payload) {
        Ok(request) => request,
        Err(err) => return error_response(StatusCode::BAD_REQUEST, format!("invalid simulation request: {err}")),
    };
    let result = simulate(request, &board, &tool_paths(&state)).await;
    let status = if result.ok { StatusCode::OK } else { StatusCode::BAD_REQUEST };
    (status, Json(serde_json::to_value(result).unwrap_or(Value::Null))).into_response()
}

// ---------------------------------------------------------------------------
// Phase 3: live-session and pin-assigner routes
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct LiveStartPayload {
    files: Vec<cyclone_core::sim_batch::SourceFile>,
    vhdl: String,
    top: Option<String>,
    generics: BTreeMap<String, i64>,
    qsf: Option<String>,
    clock_period_ns: Option<f64>,
    clock_port: Option<String>,
    reset_port: Option<String>,
    reset_active_high: Option<bool>,
    reset_cycles: Option<u32>,
    board_id: Option<String>,
    strict_pins: bool,
}

fn board_for(state: &AppState, board_id: Option<&str>) -> Result<BoardProfile, Response> {
    match board_id {
        Some(id) => state
            .registry
            .read()
            .ok()
            .and_then(|registry| registry.get(id).cloned())
            .ok_or_else(|| error_response(StatusCode::BAD_REQUEST, format!("unknown board '{id}'"))),
        None => state
            .active_board()
            .ok_or_else(|| error_response(StatusCode::BAD_REQUEST, "no board profile loaded")),
    }
}

async fn live_start(State(state): State<Arc<AppState>>, Json(payload): Json<Value>) -> Response {
    let payload: LiveStartPayload = match serde_json::from_value(payload) {
        Ok(payload) => payload,
        Err(err) => return error_response(StatusCode::BAD_REQUEST, format!("invalid live request: {err}")),
    };
    let board = match board_for(&state, payload.board_id.as_deref()) {
        Ok(board) => board,
        Err(response) => return response,
    };
    let Some(ghdl) = tool_paths(&state).ghdl else {
        return error_response(StatusCode::BAD_REQUEST, "GHDL not found on PATH");
    };
    let mut sources: Vec<(String, String)> = payload
        .files
        .iter()
        .map(|f| (f.name.clone(), f.content.clone()))
        .collect();
    if sources.is_empty() && !payload.vhdl.trim().is_empty() {
        sources.push(("design.vhd".into(), payload.vhdl));
    }
    if sources.is_empty() {
        return error_response(StatusCode::BAD_REQUEST, "No VHDL source provided");
    }
    let models_dir = state
        .root
        .as_ref()
        .map(|r| r.join("board").join("models"))
        .or_else(|| {
            // The board profile knows where it was loaded from; this keeps
            // model resolution correct regardless of the process cwd.
            board
                .source_path
                .parent()
                .map(|p| p.join("models"))
                .filter(|p| p.is_dir())
        })
        .unwrap_or_else(|| PathBuf::from("board/models"));
    let config = LiveConfig {
        ghdl,
        models_dir,
        clock_period_ns: payload.clock_period_ns,
        clock_port: payload.clock_port,
        reset_port: payload.reset_port,
        reset_active_high: payload.reset_active_high,
        reset_cycles: payload.reset_cycles,
        strict_pins: payload.strict_pins,
        generics: payload.generics,
        top: payload.top,
        qsf: payload.qsf,
        ..Default::default()
    };
    let mut guard = state.live.lock().await;
    if let Some(old) = guard.take() {
        old.close().await;
    }
    match LiveSession::start(&board, &sources, &config).await {
        Ok(session) => {
            let wrapper = session.wrapper();
            let info = json!({
                "entity": wrapper.entity,
                "inputs": wrapper.inputs,
                "intInputs": wrapper.int_inputs,
                "outputs": wrapper.outputs,
                "widths": wrapper.widths,
                "models": wrapper.models,
                "protocol": cyclone_core::live_wrapper::PROTOCOL_VERSION,
            });
            *guard = Some(session);
            Json(json!({"ok": true, "live": info})).into_response()
        }
        Err(err) => error_response(StatusCode::BAD_REQUEST, err.to_string()),
    }
}

async fn live_step(State(state): State<Arc<AppState>>, Json(payload): Json<Value>) -> Response {
    let cycles = payload.get("cycles").and_then(Value::as_u64).unwrap_or(1);
    let mut guard = state.live.lock().await;
    let Some(session) = guard.as_mut() else {
        return error_response(StatusCode::CONFLICT, "live_start first");
    };
    match session.step(cycles).await {
        Ok(seq) => {
            let frame = session.next_frame(std::time::Duration::from_secs(10)).await;
            Json(json!({
                "ok": true,
                "seq": seq,
                "frame": frame,
                "pendingFrames": session.pending_frames(),
            }))
            .into_response()
        }
        Err(err) => error_response(StatusCode::BAD_REQUEST, err.to_string()),
    }
}

async fn live_input(State(state): State<Arc<AppState>>, Json(payload): Json<Value>) -> Response {
    let mut guard = state.live.lock().await;
    let Some(session) = guard.as_mut() else {
        return error_response(StatusCode::CONFLICT, "live_start first");
    };
    if let Some(port) = payload.get("port").and_then(Value::as_str) {
        let bit = payload.get("bit").and_then(Value::as_u64).unwrap_or(0) as u32;
        let value = payload
            .get("value")
            .map(|v| v.as_bool().unwrap_or_else(|| v.as_i64().unwrap_or(0) != 0))
            .unwrap_or(false);
        if let Some(index) = session.wrapper().inputs.iter().position(|p| p.eq_ignore_ascii_case(port)) {
            return match session.set_input_bit(index as u32, bit, value).await {
                Ok(()) => Json(json!({"ok": true})).into_response(),
                Err(err) => error_response(StatusCode::BAD_REQUEST, err.to_string()),
            };
        }
        if let Some(index) = session.wrapper().int_inputs.iter().position(|p| p.eq_ignore_ascii_case(port)) {
            let value = payload.get("value").and_then(Value::as_i64).unwrap_or(0);
            return match session.set_int_input(index as u32, value).await {
                Ok(()) => Json(json!({"ok": true})).into_response(),
                Err(err) => error_response(StatusCode::BAD_REQUEST, err.to_string()),
            };
        }
        return error_response(StatusCode::BAD_REQUEST, format!("unknown input port '{port}'"));
    }
    let index = payload.get("index").and_then(Value::as_u64).unwrap_or(0) as u32;
    let bit = payload.get("bit").and_then(Value::as_u64).unwrap_or(0) as u32;
    let value = payload
        .get("value")
        .map(|v| v.as_bool().unwrap_or_else(|| v.as_i64().unwrap_or(0) != 0))
        .unwrap_or(false);
    match session.set_input_bit(index, bit, value).await {
        Ok(()) => Json(json!({"ok": true})).into_response(),
        Err(err) => error_response(StatusCode::BAD_REQUEST, err.to_string()),
    }
}

async fn live_pace(State(state): State<Arc<AppState>>, Json(payload): Json<Value>) -> Response {
    let requested = payload.get("pace").and_then(Value::as_str).unwrap_or("max");
    let Some(pace) = Pace::parse(requested) else {
        return error_response(StatusCode::BAD_REQUEST, format!("unknown pace '{requested}'"));
    };
    if let Ok(mut current) = state.live_pace.lock() {
        *current = pace;
    }
    Json(json!({"ok": true, "pace": format!("{pace:?}").to_ascii_lowercase()})).into_response()
}

async fn live_state(State(state): State<Arc<AppState>>) -> Json<Value> {
    let guard = state.live.lock().await;
    match guard.as_ref() {
        Some(session) => {
            let wrapper = session.wrapper();
            Json(json!({
                "ok": true,
                "alive": session.alive(),
                "pendingFrames": session.pending_frames(),
                "entity": wrapper.entity,
                "inputs": wrapper.inputs,
                "intInputs": wrapper.int_inputs,
                "outputs": wrapper.outputs,
            }))
        }
        None => Json(json!({"ok": false, "alive": false, "message": "no live session"})),
    }
}

async fn live_stop(State(state): State<Arc<AppState>>) -> Json<Value> {
    let mut guard = state.live.lock().await;
    if let Some(session) = guard.take() {
        session.close().await;
    }
    Json(json!({"ok": true}))
}

#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct PinsPayload {
    files: Vec<cyclone_core::sim_batch::SourceFile>,
    dir: Option<String>,
    top: Option<String>,
    write: Option<bool>,
    only_missing: Option<bool>,
    existing: BTreeMap<String, String>,
    board_id: Option<String>,
}

pub fn read_hdl_dir(dir: &Path) -> std::io::Result<Vec<(String, String)>> {
    fn walk(dir: &Path, out: &mut Vec<(String, String)>, depth: usize) -> std::io::Result<()> {
        if depth > 6 || out.len() >= 500 {
            return Ok(());
        }
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_dir() {
                let name = path.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
                if matches!(name.as_str(), "node_modules" | ".git" | "target" | "dist") {
                    continue;
                }
                walk(&path, out, depth + 1)?;
            } else if let Some(ext) = path.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()) {
                if matches!(ext.as_str(), "vhd" | "vhdl" | "v" | "sv") {
                    let content = std::fs::read_to_string(&path).unwrap_or_default();
                    out.push((path.to_string_lossy().to_string(), content));
                }
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    walk(dir, &mut out, 0)?;
    Ok(out)
}

async fn pins_auto_assign(State(state): State<Arc<AppState>>, Json(payload): Json<Value>) -> Response {
    let payload: PinsPayload = match serde_json::from_value(payload) {
        Ok(payload) => payload,
        Err(err) => return error_response(StatusCode::BAD_REQUEST, format!("invalid pins request: {err}")),
    };
    let board = match board_for(&state, payload.board_id.as_deref()) {
        Ok(board) => board,
        Err(response) => return response,
    };
    let project_dir = payload.dir.as_ref().map(PathBuf::from);
    let mut sources: Vec<(String, String)> = payload
        .files
        .iter()
        .map(|f| (f.name.clone(), f.content.clone()))
        .collect();
    if sources.is_empty() {
        if let Some(dir) = &project_dir {
            match read_hdl_dir(dir) {
                Ok(files) => sources = files,
                Err(err) => return error_response(StatusCode::BAD_REQUEST, format!("cannot read project folder: {err}")),
            }
        }
    }
    if sources.is_empty() {
        return error_response(StatusCode::BAD_REQUEST, "Provide 'files' or a project 'dir' with VHDL/Verilog sources");
    }
    let only_missing = payload.only_missing.unwrap_or(true);
    let mut existing = payload.existing;
    if only_missing {
        if let Some(dir) = &project_dir {
            // Never reassign an already-occupied physical pin.
            for (node, pin) in read_all_qsf_assignments(dir) {
                existing.entry(node).or_insert(pin);
            }
        }
    }
    let options = PinAssignOptions { top: payload.top, only_missing, existing };
    let result = auto_assign(&sources, &board, &options);
    let mut qsf_path: Option<String> = None;
    if payload.write.unwrap_or(false) {
        if let Some(dir) = &project_dir {
            if let Some(top) = &result.top {
                match apply_to_qsf(dir, &board, top, &result.assignments, only_missing) {
                    Ok(path) => qsf_path = Some(path.to_string_lossy().to_string()),
                    Err(err) => return error_response(StatusCode::BAD_REQUEST, format!("cannot write .qsf: {err}")),
                }
            }
        }
    }
    Json(json!({
        "ok": result.ok,
        "top": result.top,
        "ports": result.ports,
        "assignments": result.assignments,
        "unassigned": result.unassigned,
        "warnings": result.warnings,
        "needsReview": result.needs_review,
        "report": result.report(),
        "qsf": qsf_path,
    }))
    .into_response()
}

async fn pins_table(State(state): State<Arc<AppState>>) -> Json<Value> {
    match state.active_board() {
        Some(board) => {
            let mut value = pin_table_value(&board);
            if let Some(device) = board.device() {
                value["device"] = json!({
                    "part": device.part,
                    "family": device.family,
                    "ioStandard": device.io_standard,
                });
            }
            Json(value)
        }
        None => Json(json!({"board": null, "pins": []})),
    }
}

// ---------------------------------------------------------------------------
// Phase 4: /ws WebSocket live transport
// ---------------------------------------------------------------------------

async fn ws_handler(ws: WebSocketUpgrade, State(state): State<Arc<AppState>>) -> Response {
    ws.on_upgrade(move |socket| ws_connection(socket, state))
}

async fn ws_connection(socket: WebSocket, state: Arc<AppState>) {
    let (mut sink, mut stream) = socket.split();
    let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let mut command_tx: Option<tokio::sync::mpsc::UnboundedSender<Value>> = None;
    let mut worker: Option<tokio::task::JoinHandle<()>> = None;
    loop {
        tokio::select! {
            incoming = stream.next() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        let Ok(message) = serde_json::from_str::<Value>(&text) else { continue };
                        let kind = message.get("type").and_then(Value::as_str).unwrap_or("");
                        if kind == "live_start" {
                            if let Some(existing) = worker.take() { existing.abort(); }
                            match start_ws_live(&state, &message).await {
                                Ok((session, map, board, period)) => {
                                    let _ = out_tx.send(json!({
                                        "type": "live_ready",
                                        "entity": session.wrapper().entity,
                                        "clockPort": map.clock,
                                        "combinational": map.clock.is_none(),
                                        "clockPeriodNs": period,
                                        "board": map.as_json(),
                                        "inputs": session.wrapper().inputs,
                                        "intInputs": session.wrapper().int_inputs,
                                        "outputs": session.wrapper().outputs,
                                        "pace": "max",
                                    }));
                                    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
                                    command_tx = Some(tx);
                                    worker = Some(tokio::spawn(live_worker(session, map, board, period, rx, out_tx.clone())));
                                }
                                Err(message) => { let _ = out_tx.send(json!({"type": "live_error", "message": message})); }
                            }
                        } else if let Some(tx) = &command_tx {
                            let _ = tx.send(message);
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => break,
                    _ => {}
                }
            }
            outgoing = out_rx.recv() => {
                if let Some(value) = outgoing {
                    if sink.send(Message::Text(value.to_string().into())).await.is_err() { break; }
                }
            }
        }
    }
    if let Some(tx) = &command_tx {
        let _ = tx.send(json!({"type": "live_stop"}));
    }
    if let Some(worker) = worker {
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), worker).await;
    }
}

async fn ws_terminal(
    ws: WebSocketUpgrade,
    State(state): State<Arc<AppState>>,
    Query(query): Query<BTreeMap<String, String>>,
) -> Response {
    ws.on_upgrade(move |socket| terminal_connection(socket, state, query))
}

async fn terminal_connection(socket: WebSocket, state: Arc<AppState>, query: BTreeMap<String, String>) {
    let (mut sink, mut stream) = socket.split();
    if terminal::terminal_disabled() {
        let _ = sink
            .send(Message::Close(Some(axum::extract::ws::CloseFrame {
                code: 1008,
                reason: "Network terminal disabled in desktop mode".into(),
            })))
            .await;
        return;
    }
    let shell = terminal::resolve_shell(query.get("shell").map(String::as_str));
    let cwd = terminal::resolve_cwd(
        query.get("cwd").map(String::as_str),
        state.root.as_deref(),
        &state.user_data_dir,
    );
    let mut command = tokio::process::Command::new(&shell);
    command
        .current_dir(&cwd)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // No console flash for the pipe-backed shell.
        command.as_std_mut().creation_flags(0x0800_0000);
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(err) => {
            let _ = sink
                .send(Message::Text(json!({"type": "error", "message": err.to_string()}).to_string().into()))
                .await;
            return;
        }
    };
    #[cfg(windows)]
    let job = {
        let job = JobGuard::new();
        if let Some(guard) = &job {
            guard.assign(&child);
        }
        job
    };
    let _ = sink
        .send(Message::Text(
            json!({
                "type": "ready",
                "cwd": cwd,
                "home": std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME")).unwrap_or_default(),
                "ghdlOnPath": terminal::ghdl_on_path(),
                "pid": child.id(),
            })
            .to_string()
            .into(),
        ))
        .await;
    let mut stdin = child.stdin.take();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    if let Some(mut stdout) = child.stdout.take() {
        let tx = tx.clone();
        tokio::spawn(async move {
            let mut buf = [0u8; 4096];
            loop {
                match stdout.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if tx.send(String::from_utf8_lossy(&buf[..n]).into_owned()).is_err() {
                            break;
                        }
                    }
                }
            }
        });
    }
    if let Some(mut stderr) = child.stderr.take() {
        let tx = tx.clone();
        tokio::spawn(async move {
            let mut buf = [0u8; 4096];
            loop {
                match stderr.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if tx.send(String::from_utf8_lossy(&buf[..n]).into_owned()).is_err() {
                            break;
                        }
                    }
                }
            }
        });
    }
    drop(tx);
    loop {
        tokio::select! {
            incoming = stream.next() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        let Ok(value) = serde_json::from_str::<Value>(&text) else { continue };
                        match value.get("type").and_then(Value::as_str).unwrap_or("") {
                            "input" => {
                                if let (Some(stdin), Some(data)) = (stdin.as_mut(), value.get("data").and_then(Value::as_str)) {
                                    let _ = stdin.write_all(data.as_bytes()).await;
                                    let _ = stdin.flush().await;
                                }
                            }
                            "interrupt" => {
                                if let Some(stdin) = stdin.as_mut() {
                                    let _ = stdin.write_all(b"\x03").await;
                                    let _ = stdin.flush().await;
                                }
                            }
                            "resize" => { /* pipe-backed shell: no PTY to resize */ }
                            "kill" | "restart" => { let _ = child.start_kill(); }
                            other => {
                                let _ = sink.send(Message::Text(
                                    json!({"type": "error", "message": format!("Unknown message type '{other}'")})
                                        .to_string().into()
                                )).await;
                            }
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => break,
                    _ => {}
                }
            }
            chunk = rx.recv() => {
                match chunk {
                    Some(data) => {
                        if sink.send(Message::Text(json!({"type": "output", "data": data}).to_string().into())).await.is_err() {
                            break;
                        }
                    }
                    None => break,
                }
            }
        }
    }
    drop(stdin);
    let code = child.wait().await.ok().and_then(|status| status.code()).unwrap_or(-1);
    let _ = sink
        .send(Message::Text(json!({"type": "exit", "code": code}).to_string().into()))
        .await;
    let _ = child.kill().await;
    #[cfg(windows)]
    drop(job);
}

async fn start_ws_live(state: &AppState, message: &Value) -> Result<(LiveSession, BoardMap, BoardProfile, f64), String> {
    let payload: LiveStartPayload = serde_json::from_value(message.clone()).map_err(|e| e.to_string())?;
    let board = board_for(state, payload.board_id.as_deref()).map_err(|_| "unknown board".to_string())?;
    let ghdl = tool_paths(state).ghdl.ok_or_else(|| "GHDL not found on PATH".to_string())?;
    let mut sources: Vec<(String, String)> = payload
        .files
        .iter()
        .map(|f| (f.name.clone(), f.content.clone()))
        .collect();
    if sources.is_empty() && !payload.vhdl.trim().is_empty() {
        sources.push(("design.vhd".into(), payload.vhdl.clone()));
    }
    if sources.is_empty() {
        return Err("No VHDL source provided".into());
    }
    let elaborated = cyclone_core::elaboration::elaborate(
        &sources,
        &cyclone_core::elaboration::ElaborationOptions {
            generics: payload.generics.clone(),
            top: payload.top.clone(),
            board: Some(board.clone()),
        },
    );
    let top = elaborated
        .top
        .clone()
        .and_then(|t| elaborated.entities.iter().find(|e| e.name == t))
        .or_else(|| elaborated.entities.first())
        .cloned()
        .ok_or_else(|| elaborated.diagnostics.join("\n"))?;
    let qsf = payload.qsf.as_ref().map(|t| parse_qsf_text(t));
    let mut map = map_board(&top, qsf.as_ref(), &board, payload.strict_pins);
    if let Some((_, active_high)) = cyclone_core::elaboration::detect_reset(&top, Some(&board)) {
        map.reset_active_high = active_high;
    }
    let clock_period = payload
        .clock_period_ns
        .filter(|p| *p > 0.0)
        .or_else(|| board.clock_hz().map(|hz| 1e9 / hz))
        .ok_or_else(|| "board profile has no clockHz".to_string())?;
    let models_dir = state
        .root
        .as_ref()
        .map(|r| r.join("board").join("models"))
        .or_else(|| {
            // The board profile knows where it was loaded from; this keeps
            // model resolution correct regardless of the process cwd.
            board
                .source_path
                .parent()
                .map(|p| p.join("models"))
                .filter(|p| p.is_dir())
        })
        .unwrap_or_else(|| PathBuf::from("board/models"));
    let config = LiveConfig {
        ghdl,
        models_dir,
        clock_period_ns: Some(clock_period),
        clock_port: payload.clock_port.clone(),
        reset_port: payload.reset_port.clone(),
        reset_active_high: payload.reset_active_high,
        reset_cycles: payload.reset_cycles,
        generics: payload.generics.clone(),
        top: payload.top.clone(),
        qsf: payload.qsf.clone(),
        strict_pins: payload.strict_pins,
        ..Default::default()
    };
    let session = LiveSession::start(&board, &sources, &config).await.map_err(|e| e.to_string())?;
    Ok((session, map, board, clock_period))
}

#[derive(Default)]
struct VgaAccum {
    max_line: u32,
    wraps: u32,
}

/// Serialize one telemetry frame and add the derived fields the frontend reads
/// (`scanHz`, decoded `uartBytes`, incremental `vga`, decoded `lcd`, board image).
fn frame_json(
    frame: cyclone_core::live_session::LiveFrame,
    clock_period_ns: f64,
    uart_baud: Option<u32>,
    lcd: &mut LcdState,
    vga: &mut VgaAccum,
    board: &cyclone_core::board::BoardProfile,
) -> Value {
    let n_dig = board
        .board
        .displays
        .as_ref()
        .and_then(|d| d.count)
        .map(|c| c as usize)
        .unwrap_or_else(|| board.bus_pins("DIG").len().max(1));
    let n_seg = board
        .board
        .displays
        .as_ref()
        .and_then(|d| d.segments_per_digit)
        .map(|c| c as usize)
        .unwrap_or_else(|| board.bus_pins("SEG").len().max(1));
    let cycles = frame.cycles.max(1);
    let frame_s = cycles as f64 * clock_period_ns * 1e-9;
    let active_digits = (0..n_dig)
        .filter(|d| (0..n_seg).any(|s| frame.coin.get(d * n_seg + s).copied().unwrap_or(0) > 0))
        .count()
        .max(1);
    let scan_hz = if frame.dig_edges > 0 && frame_s > 0.0 {
        ((frame.dig_edges as f64 / active_digits as f64) / frame_s * 10.0).round() / 10.0
    } else {
        0.0
    };
    let uart_bytes = if frame.uart_transitions.is_empty() {
        Vec::new()
    } else {
        let hint = uart_baud.map(|baud| 1e9 / baud as f64);
        let transitions: Vec<cyclone_core::decoders::Transition> = frame
            .uart_transitions
            .iter()
            .map(|(t, v)| (*t, if *v == 1 { "1".to_owned() } else { "0".to_owned() }))
            .collect();
        cyclone_core::decoders::decode_uart(&transitions, 0, true, hint).bytes
    };
    let lcd_frame = lcd.apply(&frame.lcd_events);
    let mut vga_lines = serde_json::Map::new();
    for (line, packed) in &frame.vga_lines {
        if *line < vga.max_line {
            vga.wraps += 1;
        }
        vga.max_line = vga.max_line.max(*line);
        vga_lines.insert(line.to_string(), json!(packed));
    }
    let vga_value = if frame.vga_lines.is_empty() {
        None
    } else {
        Some(json!({"lines": vga_lines, "wraps": vga.wraps}))
    };
    let board_image = json!({
        "leds": frame.duty,
        "segments": frame.coin,
        "buzzer": frame.buzzer.as_ref().map(|b| json!({
            "toggles": b.toggles,
            "activeCycles": b.active_cycles,
            "frequencyHz": b.frequency_hz(),
        })),
        "scanHz": scan_hz,
        "uartBytes": uart_bytes,
    });
    let mut value = serde_json::to_value(&frame).unwrap_or(Value::Null);
    if let Value::Object(map) = &mut value {
        map.insert("type".into(), json!("live_frame"));
        map.insert("scanHz".into(), json!(scan_hz));
        if !uart_bytes.is_empty() {
            map.insert("uartBytes".into(), json!(uart_bytes));
        }
        if let Some(vga) = vga_value {
            map.insert("vga".into(), vga);
        }
        if let Some(lcd) = lcd_frame {
            map.insert("lcd".into(), json!(lcd));
        }
        map.insert("boardImage".into(), board_image);
    }
    value
}

async fn live_worker(
    mut session: LiveSession,
    map: BoardMap,
    board: BoardProfile,
    clock_period_ns: f64,
    mut commands: tokio::sync::mpsc::UnboundedReceiver<Value>,
    out: tokio::sync::mpsc::UnboundedSender<Value>,
) {
    let mut pacer = Pacer::new(clock_period_ns);
    let mut pace = Pace::Max;
    let mut suspended = false;
    let mut uart_baud: Option<u32> = None;
    let mut lcd = LcdState::default();
    let mut vga = VgaAccum::default();
    // (wall-clock start, cycles) of the single in-flight step.
    let mut in_flight: Option<(std::time::Instant, u64)> = None;
    loop {
        // Issue at most ONE step while none is in flight.
        if !suspended && pace != Pace::Single && session.pending_frames() == 0 {
            let tick = if pace == Pace::Max { 0.016 } else { 1.0 / 30.0 };
            let cycles = pacer.cycles_for_tick(tick);
            if cycles > 0 && session.step(cycles).await.is_ok() {
                in_flight = Some((std::time::Instant::now(), cycles));
            }
        }
        // Non-destructive frame poll: a miss NEVER resets pending_frames.
        if let Some(frame) = session.try_next_frame() {
            if let Some((started, cycles)) = in_flight.take() {
                pacer.observe_frame(cycles, started.elapsed());
            }
            let _ = out.send(frame_json(frame, clock_period_ns, uart_baud, &mut lcd, &mut vga, &board));
        }
        // Explicit recovery only after a real 5 s stall.
        if let Some((started, _)) = in_flight {
            if started.elapsed() > std::time::Duration::from_secs(5) {
                session.recover_stalled();
                in_flight = None;
                let _ = out.send(json!({"type": "live_warning", "message": "live step stalled for 5 s; recovered"}));
            }
        }

        // True event-driven wait: wake on a command or on GHDL's next frame;
        // the watchdog is armed only while a step is in flight.
        let mut pending: Option<Value> = None;
        let mut disconnected = false;
        let mut process_exited = false;
        let mut received: Option<cyclone_core::live_session::LiveFrame> = None;
        let deadline = if in_flight.is_some() {
            std::time::Duration::from_secs(5)
        } else {
            std::time::Duration::from_secs(86_400)
        };
        let outcome = tokio::time::timeout(deadline, async {
            tokio::select! {
                command = commands.recv() => {
                    match command {
                        Some(message) => pending = Some(message),
                        None => disconnected = true,
                    }
                }
                frame = session.recv_frame_wait(), if in_flight.is_some() => {
                    match frame {
                        Some(frame) => received = Some(frame),
                        None => process_exited = true,
                    }
                }
            }
        })
        .await;
        if process_exited {
            let _ = out.send(json!({"type": "live_error", "message": "live simulation process exited"}));
            session.close().await;
            return;
        }
        if outcome.is_err() {
            session.recover_stalled();
            in_flight = None;
            let _ = out.send(json!({"type": "live_warning", "message": "live step stalled for 5 s; recovered"}));
        }
        if let Some(frame) = received {
            if let Some((started, cycles)) = in_flight.take() {
                pacer.observe_frame(cycles, started.elapsed());
            }
            let _ = out.send(frame_json(frame, clock_period_ns, uart_baud, &mut lcd, &mut vga, &board));
        }
        if disconnected {
            session.close().await;
            return;
        }
        let Some(message) = pending else { continue };
        let kind = message.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "live_input" => {
                if let Err(err) = apply_live_input(&mut session, &map, &board, &message).await {
                    let _ = out.send(json!({"type": "live_error", "message": err}));
                }
            }
            "live_pace" => {
                if let Some(parsed) = message.get("pace").and_then(Value::as_str).and_then(Pace::parse) {
                    pace = parsed;
                    pacer.pace = parsed;
                }
            }
            "live_suspend" => {
                suspended = message.get("suspended").and_then(Value::as_bool).unwrap_or(true);
            }
            "live_step" => {
                if in_flight.is_some() || session.pending_frames() > 0 {
                    let _ = out.send(json!({"type": "live_warning", "message": "step rejected: a paced step is in flight"}));
                } else {
                    let cycles = message.get("cycles").and_then(Value::as_u64).unwrap_or(1);
                    if session.step(cycles).await.is_ok() {
                        if let Some(frame) = session.recv_frame(std::time::Duration::from_secs(10)).await {
                            let _ = out.send(frame_json(frame, clock_period_ns, uart_baud, &mut lcd, &mut vga, &board));
                        }
                    }
                }
            }
            "live_stop" => {
                session.close().await;
                return;
            }
            "live_uart_tx" => {
                let bytes: Vec<u8> = message
                    .get("bytes")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(|v| v.as_u64().map(|x| x as u8)).collect())
                    .or_else(|| {
                        message
                            .get("byte")
                            .and_then(Value::as_u64)
                            .map(|b| vec![b as u8])
                    })
                    .unwrap_or_default();
                let baud = message.get("baud").and_then(Value::as_u64).unwrap_or(115200) as u32;
                let mut error = None;
                for byte in &bytes {
                    if let Err(err) = session.uart_tx(*byte, baud).await {
                        error = Some(err.to_string());
                        break;
                    }
                }
                match error {
                    Some(err) => {
                        let _ = out.send(json!({"type": "live_error", "message": err}));
                    }
                    None => {
                        uart_baud = Some(baud);
                        let _ = out.send(json!({"type": "live_uart_tx", "bytes": bytes, "baud": baud}));
                    }
                }
            }
            "live_ps2" => {
                let code = message
                    .get("code")
                    .or_else(|| message.get("scancode"))
                    .or_else(|| message.get("byte"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0x5A) as u8;
                match session.ps2_inject(code).await {
                    Ok(()) => {
                        let _ = out.send(json!({"type": "live_ps2", "ok": true}));
                    }
                    Err(err) => {
                        let _ = out.send(json!({"type": "live_error", "message": err.to_string()}));
                    }
                }
            }
            "live_ir" => {
                let address = message.get("address").and_then(Value::as_u64).unwrap_or(0) as u8;
                let command = message.get("command").and_then(Value::as_u64).unwrap_or(1) as u8;
                match session.ir_trigger(address, command).await {
                    Ok(()) => {
                        let _ = out.send(json!({"type": "live_ir", "ok": true}));
                    }
                    Err(err) => {
                        let _ = out.send(json!({"type": "live_error", "message": err.to_string()}));
                    }
                }
            }
            "live_temp" => {
                let celsius = message.get("celsius").and_then(Value::as_i64).unwrap_or(25) as i32;
                match session.set_temperature_c(celsius).await {
                    Ok(()) => {
                        let _ = out.send(json!({"type": "live_temp", "celsius": celsius}));
                    }
                    Err(err) => {
                        let _ = out.send(json!({"type": "live_error", "message": err.to_string()}));
                    }
                }
            }
            _ => {}
        }
    }
}

async fn apply_live_input(
    session: &mut LiveSession,
    map: &BoardMap,
    board: &BoardProfile,
    message: &Value,
) -> Result<(), String> {
    let keys: Vec<bool> = message
        .get("keys")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(|v| v.as_bool().unwrap_or(false)).collect())
        .unwrap_or_default();
    let dip: Vec<bool> = message
        .get("dip")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(|v| v.as_bool().unwrap_or(false)).collect())
        .unwrap_or_default();
    let reset = message.get("reset").and_then(Value::as_bool).unwrap_or(false);
    let bounce_ms = message.get("bounceMs").and_then(Value::as_f64).unwrap_or(0.0);

    // Physical pin -> wired-AND level (shared key/DIP nets).
    let mut pin_levels: BTreeMap<String, bool> = BTreeMap::new();
    let mut contribute = |pin: &str, level: bool| {
        pin_levels
            .entry(pin.to_owned())
            .and_modify(|v| *v &= level)
            .or_insert(level);
    };
    if let Some(buttons) = &board.board.buttons {
        let pins = buttons.pins();
        let active_low = buttons.active_low().unwrap_or(true);
        for (index, pressed) in keys.iter().enumerate() {
            if let Some(pin) = pins.get(index) {
                contribute(pin, if *pressed { !active_low } else { active_low });
            }
        }
    }
    if let Some(switches) = &board.board.switches {
        let pins = switches.pins();
        let active_low = switches.active_low().unwrap_or(true);
        for (index, on) in dip.iter().enumerate() {
            if let Some(pin) = pins.get(index) {
                contribute(pin, if *on { !active_low } else { active_low });
            }
        }
    }
    if let Some(pin) = &board.board.reset_pin {
        // Design polarity (detected in the HDL) wins over the board default.
        let active_high = map.reset_active_high;
        contribute(pin, if reset { active_high } else { !active_high });
    }

    let resolved: Vec<(usize, u32, bool)> = pin_levels
        .iter()
        .filter_map(|(pin, level)| {
            let (port, bit) = design_bit_for_pin(map, pin)?;
            let index = session
                .wrapper()
                .inputs
                .iter()
                .position(|p| p.eq_ignore_ascii_case(&port))?;
            Some((index, bit as u32, *level))
        })
        .collect();

    if bounce_ms > 0.0 {
        for _ in 0..3 {
            for (index, bit, level) in &resolved {
                let _ = session.set_input_bit(*index as u32, *bit, !*level).await;
            }
            tokio::time::sleep(std::time::Duration::from_secs_f64(bounce_ms / 5000.0)).await;
        }
    }
    for (index, bit, level) in resolved {
        session
            .set_input_bit(index as u32, bit, level)
            .await
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Parsed document helper used by the CLI and parity tests.
pub fn qsf_report(board: &BoardProfile, text: &str, known: Option<&BTreeSet<String>>) -> Value {
    let doc = parse_qsf_text(text);
    let val = validate_qsf(&doc, board, known);
    json!({
        "ok": val.ok(),
        "errors": val.errors,
        "warnings": val.warnings,
        "assignments": val.assignments,
        "pins": val.pins,
        "bitPins": val.bit_pins,
        "top": val.top,
        "device": val.device,
        "family": val.family,
        "files": val.files,
    })
}

/// Board summaries used by the CLI.
pub fn board_summaries(registry: &BoardRegistry) -> Value {
    let default_id = registry.default_id();
    Value::Array(registry.boards().map(|b| board_summary(b, default_id)).collect())
}

/// Generic `NAME=VALUE` override parser for the CLI.
pub fn parse_generic_overrides(items: &[String]) -> Result<BTreeMap<String, i64>, String> {
    let mut out = BTreeMap::new();
    for item in items {
        let (name, value) = item
            .split_once('=')
            .ok_or_else(|| format!("generic override '{item}' must be NAME=VALUE"))?;
        let value: i64 = value
            .trim()
            .parse()
            .map_err(|_| format!("generic override '{item}' has a non-integer value"))?;
        out.insert(name.trim().to_owned(), value);
    }
    Ok(out)
}

/// Unused-import guard for the typed pin enum (public API surface).
pub fn pin_entry_pins(entry: &PinEntry) -> Vec<String> {
    entry.pins()
}

/// Device helper used by callers that need the selected spec directly.
pub fn selected_device(board: &BoardProfile) -> Option<&DeviceSpec> {
    board.device()
}

/// Convenience path helper for the CLI default root.
pub fn default_root() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// Writable per-user data directory, mirroring `backend.paths.user_data_dir`
/// (an explicit `CYCLONE_USER_DATA_DIR` wins).
pub fn user_data_dir() -> String {
    if let Ok(dir) = std::env::var("CYCLONE_USER_DATA_DIR") {
        if !dir.trim().is_empty() {
            return dir;
        }
    }
    if cfg!(windows) {
        if let Ok(appdata) = std::env::var("APPDATA") {
            return PathBuf::from(appdata).join("CycloneIVStudio").to_string_lossy().to_string();
        }
    }
    let base = std::env::var("XDG_DATA_HOME").unwrap_or_else(|_| {
        let home = std::env::var("HOME").unwrap_or_default();
        format!("{home}/.local/share")
    });
    PathBuf::from(base).join("CycloneIVStudio").to_string_lossy().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    fn state() -> Arc<AppState> {
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let tools = ["ghdl", "iverilog", "vvp"]
            .iter()
            .map(|name| cyclone_core::process::ToolInfo {
                name: (*name).to_owned(),
                path: cyclone_core::process::find_in_path(name),
                version: None,
            })
            .collect();
        AppState::new(BoardRegistry::load(&root).expect("registry"), tools)
    }

    async fn json_body(resp: axum::response::Response) -> Value {
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    fn get_uri(uri: &str) -> Request<Body> {
        Request::builder().uri(uri).body(Body::empty()).unwrap()
    }

    fn state_with_user(tag: &str) -> Arc<AppState> {
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let user = std::env::temp_dir().join(format!("cyclone_srv_{}_{}", std::process::id(), tag));
        let _ = std::fs::remove_dir_all(&user);
        std::fs::create_dir_all(&user).unwrap();
        let tools = ["ghdl", "iverilog", "vvp"]
            .iter()
            .map(|name| cyclone_core::process::ToolInfo {
                name: (*name).to_owned(),
                path: cyclone_core::process::find_in_path(name),
                version: None,
            })
            .collect();
        AppState::with_root(BoardRegistry::load(&root).expect("registry"), tools, root)
            .with_user_data(user)
    }

    fn post_json(uri: &str, payload: Value) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri(uri)
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&payload).unwrap()))
            .unwrap()
    }

    #[tokio::test]
    async fn boards_endpoint_lists_every_profile() {
        let app = router(state());
        let resp = app
            .oneshot(Request::builder().uri("/api/boards").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = json_body(resp).await;
        assert_eq!(body["ok"], true);
        assert!(body["boards"].as_array().unwrap().len() >= 2);
    }

    #[tokio::test]
    async fn board_endpoint_exposes_profile_and_device() {
        let app = router(state());
        let resp = app
            .oneshot(Request::builder().uri("/api/board").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let body = json_body(resp).await;
        assert_eq!(body["ok"], true);
        assert!(!body["board"]["pinMap"].as_object().unwrap().is_empty());
        assert!(body["device"]["part"].is_string());
    }

    #[tokio::test]
    async fn health_reports_rust_engine() {
        let app = router(state());
        let resp = app
            .oneshot(Request::builder().uri("/api/health").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let body = json_body(resp).await;
        assert_eq!(body["engine"], "rust");
        assert_eq!(body["appVersion"], env!("CARGO_PKG_VERSION"));
        assert!(body["toolchains"].is_array());
    }

    #[tokio::test]
    async fn qsf_validation_accepts_and_rejects() {
        let app = router(state());
        let good = json!({"qsf": "set_location_assignment PIN_1 -to clk\nset_global_assignment -name TOP_LEVEL_ENTITY top\n"});
        let resp = app.clone().oneshot(post_json("/api/qsf/validate", good)).await.unwrap();
        let body = json_body(resp).await;
        assert_eq!(body["ok"], true, "{body}");
        assert_eq!(body["top"], "top");

        let bad = json!({"qsf": "set_location_assignment PIN_1 -to a\nset_location_assignment PIN_1 -to b\n"});
        let resp = app.oneshot(post_json("/api/qsf/validate", bad)).await.unwrap();
        let body = json_body(resp).await;
        assert_eq!(body["ok"], false);
        assert!(!body["errors"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn elaborate_endpoint_resolves_generic_widths() {
        let app = router(state());
        let payload = json!({
            "files": [{"name": "acc.vhd", "content": "library ieee; use ieee.std_logic_1164.all;\nentity acc is generic(N: integer := 8); port(p: out std_logic_vector(N-1 downto 0)); end;\narchitecture rtl of acc is begin p <= (others => '0'); end;"}],
            "generics": {"N": 12}
        });
        let resp = app.oneshot(post_json("/api/elaborate", payload)).await.unwrap();
        let body = json_body(resp).await;
        assert_eq!(body["ok"], true, "{body}");
        assert_eq!(body["entities"][0]["ports"][0]["width"], 12);
        assert_eq!(body["top"], "acc");
    }

    #[tokio::test]
    async fn simulate_endpoint_runs_a_counter() {
        let app = router(state());
        let payload = json!({
            "files": [{
                "name": "counter.vhd",
                "content": "library ieee; use ieee.std_logic_1164.all; use ieee.numeric_std.all;\nentity counter is port(clk: in std_logic; reset: in std_logic; led: out std_logic_vector(7 downto 0)); end;\narchitecture rtl of counter is signal c: unsigned(7 downto 0) := (others=>'0'); begin process(clk, reset) begin if reset='1' then c <= (others=>'0'); elsif rising_edge(clk) then c <= c + 1; end if; end process; led <= std_logic_vector(c); end;"
            }],
            "durationNs": 200.0,
            "clockPeriodNs": 10.0
        });
        let resp = app.oneshot(post_json("/api/simulate", payload)).await.unwrap();
        let status = resp.status();
        let body = json_body(resp).await;
        if cyclone_core::process::tool_available("ghdl") {
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["ok"], true);
            assert_eq!(body["top"], "counter");
            assert_eq!(body["engine"], "ghdl");
        } else {
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(body["ok"], false);
        }
    }

    #[tokio::test]
    async fn websocket_live_roundtrip() {
        if !cyclone_core::process::tool_available("ghdl") {
            return;
        }
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message as WsMessage;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = router(state());
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws"))
            .await
            .expect("ws connect");
        let start = json!({
            "type": "live_start",
            "files": [{
                "name": "ws_demo.vhd",
                "content": "library ieee; use ieee.std_logic_1164.all;\nentity ws_demo is port(clk: in std_logic; key: in std_logic; led: out std_logic); end;\narchitecture rtl of ws_demo is begin led <= key; end;"
            }],
            "clockPeriodNs": 20.0
        });
        ws.send(WsMessage::Text(start.to_string().into())).await.unwrap();
        ws.send(WsMessage::Text(
            json!({"type": "live_input", "keys": [true], "dip": [], "reset": false}).to_string().into(),
        ))
        .await
        .unwrap();

        let mut saw_frame = false;
        let mut saw_key_low = false;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(40);
        while tokio::time::Instant::now() < deadline {
            let msg = tokio::time::timeout(std::time::Duration::from_secs(10), ws.next()).await;
            let Ok(Some(Ok(WsMessage::Text(text)))) = msg else { continue };
            let value: Value = serde_json::from_str(&text).unwrap();
            if value.get("type").and_then(Value::as_str) == Some("live_frame") {
                saw_frame = true;
                if value["values"]["led"] == "0" {
                    saw_key_low = true;
                    break;
                }
            }
            if let Some(err) = value.get("message") {
                panic!("ws error: {err}");
            }
        }
        assert!(saw_frame, "no live frame over websocket");
        assert!(saw_key_low, "live_input never reached the design");
        ws.send(WsMessage::Text(json!({"type": "live_stop"}).to_string().into())).await.unwrap();
        let _ = ws.close(None).await;
        server.abort();
    }

    #[tokio::test]
    async fn websocket_live_peripheral_commands_roundtrip() {
        if !cyclone_core::process::tool_available("ghdl") {
            return;
        }
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message as WsMessage;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = router(state());
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws"))
            .await
            .expect("ws connect");
        let start = json!({
            "type": "live_start",
            "files": [{
                "name": "ws_periph.vhd",
                "content": "library ieee; use ieee.std_logic_1164.all;\nentity ws_periph is port(clk: in std_logic; FPGA_SCL: inout std_logic; FPGA_SDA: inout std_logic; UART_RXD: in std_logic; led: out std_logic); end;\narchitecture rtl of ws_periph is begin FPGA_SCL <= 'Z'; FPGA_SDA <= 'Z'; led <= UART_RXD; end;"
            }],
            "clockPeriodNs": 20.0
        });
        ws.send(WsMessage::Text(start.to_string().into())).await.unwrap();
        ws.send(WsMessage::Text(json!({"type": "live_temp", "celsius": 30}).to_string().into()))
            .await
            .unwrap();
        ws.send(WsMessage::Text(
            json!({"type": "live_uart_tx", "bytes": [0x55], "baud": 115200}).to_string().into(),
        ))
        .await
        .unwrap();

        let mut saw_ready = false;
        let mut saw_temp_ack = false;
        let mut saw_uart_ack = false;
        let mut saw_frame_with_board_image = false;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
        while tokio::time::Instant::now() < deadline {
            let msg = tokio::time::timeout(std::time::Duration::from_secs(10), ws.next()).await;
            let Ok(Some(Ok(WsMessage::Text(text)))) = msg else { continue };
            let value: Value = serde_json::from_str(&text).unwrap();
            match value.get("type").and_then(Value::as_str).unwrap_or("") {
                "live_error" => panic!("live_error: {}", value["message"]),
                "live_ready" => saw_ready = true,
                "live_temp" => saw_temp_ack = true,
                "live_uart_tx" => saw_uart_ack = true,
                "live_frame" => {
                    saw_frame_with_board_image = value.get("boardImage").is_some()
                        && value["boardImage"].get("leds").is_some();
                    if saw_temp_ack && saw_uart_ack && saw_frame_with_board_image {
                        break;
                    }
                }
                _ => {}
            }
        }
        assert!(saw_ready, "no live_ready message");
        assert!(saw_temp_ack, "live_temp was not acknowledged");
        assert!(saw_uart_ack, "live_uart_tx was not acknowledged");
        assert!(saw_frame_with_board_image, "live_frame lacks boardImage");
        ws.send(WsMessage::Text(json!({"type": "live_stop"}).to_string().into())).await.unwrap();
        let _ = ws.close(None).await;
        server.abort();
    }

    #[tokio::test]
    async fn selecting_unknown_board_is_a_400() {
        let app = router(state());
        let resp = app
            .oneshot(post_json("/api/boards/select", json!({"board": "does-not-exist"})))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn generic_override_parser() {
        let parsed = parse_generic_overrides(&["N=12".into(), "W = 3".into()]).unwrap();
        assert_eq!(parsed.get("N"), Some(&12));
        assert_eq!(parsed.get("W"), Some(&3));
        assert!(parse_generic_overrides(&["bad".into()]).is_err());
    }

    #[tokio::test]
    async fn device_select_switches_variant_and_rejects_unknown() {
        let app = router(state());
        let resp = app
            .clone()
            .oneshot(post_json("/api/device/select", json!({"device": "ep4ce10"})))
            .await
            .unwrap();
        let body = json_body(resp).await;
        assert_eq!(body["ok"], true, "{body}");
        assert_eq!(body["selected"], "ep4ce10");
        assert_eq!(body["device"]["selected"], "ep4ce10");

        let resp = app
            .oneshot(post_json("/api/device/select", json!({"device": "not-a-chip"})))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn board_import_registers_and_lists() {
        let state = state_with_user("import");
        let app = router(state.clone());
        let manifest = json!({
            "id": "qa_imported",
            "board": {"name": "QA Imported", "clockHz": 50_000_000},
            "devices": {"ep4ce6": {"part": "EP4CE6E22C8N", "quartusDevice": "EP4CE6E22C8"}},
            "pinMap": {"CLOCK_50": ["PIN_23"]}
        });
        let resp = app
            .clone()
            .oneshot(post_json("/api/boards/import", json!({"manifest": manifest, "select": true})))
            .await
            .unwrap();
        let body = json_body(resp).await;
        assert_eq!(body["ok"], true, "{body}");
        assert_eq!(body["activeBoard"], "qa_imported");
        assert!(state.user_data_dir.join("boards").join("qa_imported").join("board.json").is_file());

        let resp = app
            .clone()
            .oneshot(get_uri("/api/boards"))
            .await
            .unwrap();
        let body = json_body(resp).await;
        assert!(
            body["boards"].as_array().unwrap().iter().any(|b| b["id"] == "qa_imported"),
            "{body}"
        );

        let resp = app
            .oneshot(post_json("/api/boards/import", json!({"board": "not-an-object"})))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn examples_list_and_lookup() {
        let app = router(state_with_user("examples"));
        let resp = app.clone().oneshot(get_uri("/api/examples")).await.unwrap();
        let body = json_body(resp).await;
        let first = body["examples"].as_array().unwrap().first().expect("no examples").clone();
        let id = first["id"].as_str().unwrap().to_owned();
        assert!(!first["source"].as_str().unwrap().is_empty());
        let resp = app
            .clone()
            .oneshot(get_uri(&format!("/api/examples/{id}")))
            .await
            .unwrap();
        let body = json_body(resp).await;
        assert_eq!(body["example"]["id"], id);
        let resp = app.oneshot(get_uri("/api/examples/does-not-exist")).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn settings_roundtrip_in_user_data_dir() {
        let state = state_with_user("settings");
        let app = router(state.clone());
        let resp = app.clone().oneshot(get_uri("/api/settings")).await.unwrap();
        let body = json_body(resp).await;
        assert_eq!(body["ok"], true, "{body}");
        assert_eq!(body["settings"]["defaultShell"], "powershell");

        let resp = app
            .clone()
            .oneshot(post_json(
                "/api/settings",
                json!({"defaultShell": "bash", "projectDir": "C:/tmp/qa"}),
            ))
            .await
            .unwrap();
        let body = json_body(resp).await;
        assert_eq!(body["settings"]["defaultShell"], "bash");
        assert_eq!(body["settings"]["projectDir"], "C:/tmp/qa");
        assert!(state.user_data_dir.join("settings.json").is_file());

        let resp = app.oneshot(get_uri("/api/settings")).await.unwrap();
        let body = json_body(resp).await;
        assert_eq!(body["settings"]["defaultShell"], "bash");
    }

    #[tokio::test]
    async fn workspace_http_lifecycle() {
        let root = std::env::temp_dir().join(format!("cyclone_ws_http_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let dir = root.to_string_lossy().replace('\\', "/");
        let app = router(state());

        let resp = app
            .clone()
            .oneshot(post_json("/api/workspace/open", json!({"dir": dir})))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let resp = app
            .clone()
            .oneshot(get_uri(&format!("/api/workspace/files?dir={dir}")))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let resp = app
            .clone()
            .oneshot(post_json(
                "/api/workspace/write",
                json!({"dir": dir, "files": [{"name": "top.vhd", "content": "entity top is end;"}]}),
            ))
            .await
            .unwrap();
        let body = json_body(resp).await;
        assert_eq!(body["files"].as_array().unwrap().len(), 1, "{body}");

        let file = root.join("top.vhd").to_string_lossy().replace('\\', "/");
        let resp = app
            .clone()
            .oneshot(post_json("/api/workspace/open-files", json!({"paths": [file]})))
            .await
            .unwrap();
        let body = json_body(resp).await;
        assert_eq!(body["selectedFiles"][0], "top.vhd", "{body}");

        let resp = app
            .oneshot(post_json("/api/workspace/delete", json!({"dir": dir, "name": "top.vhd"})))
            .await
            .unwrap();
        let body = json_body(resp).await;
        assert!(body["files"].as_array().unwrap().is_empty(), "{body}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn workspace_rejects_traversal_escape() {
        let root = std::env::temp_dir().join(format!("cyclone_ws_trav_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let dir = root.to_string_lossy().replace('\\', "/");
        let app = router(state());
        let resp = app
            .clone()
            .oneshot(post_json(
                "/api/workspace/write",
                json!({"dir": dir, "files": [{"name": "../escape.vhd", "content": "x"}]}),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let resp = app
            .oneshot(post_json("/api/workspace/delete", json!({"dir": dir, "name": "../escape.vhd"})))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn static_frontend_serving_and_api_404() {
        let app = router(state_with_user("static"));
        let resp = app.clone().oneshot(get_uri("/")).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let content_type = resp
            .headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        assert!(content_type.starts_with("text/html"), "{content_type}");
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        assert!(String::from_utf8_lossy(&bytes).to_lowercase().contains("<html"));

        let resp = app.clone().oneshot(get_uri("/api/does-not-exist")).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        assert!(resp
            .headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap()
            .contains("application/json"));

        let resp = app.oneshot(get_uri("/../secret")).await.unwrap();
        assert_ne!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn health_reflects_custom_user_data_dir() {
        let state = state_with_user("health");
        let expected = state.user_data_dir.to_string_lossy().into_owned();
        let app = router(state);
        let resp = app.oneshot(get_uri("/api/health")).await.unwrap();
        let body = json_body(resp).await;
        assert_eq!(body["userDataDir"], expected);
    }

    #[tokio::test]
    async fn imported_boards_reload_from_user_data_dir() {
        let state = state_with_user("reload");
        let app = router(state.clone());
        let manifest = json!({
            "id": "qa_reloaded",
            "board": {"name": "QA Reloaded", "clockHz": 50_000_000},
            "devices": {"ep4ce6": {"part": "EP4CE6E22C8N", "quartusDevice": "EP4CE6E22C8"}},
            "pinMap": {}
        });
        let resp = app
            .oneshot(post_json("/api/boards/import", json!({"manifest": manifest, "select": false})))
            .await
            .unwrap();
        assert_eq!(json_body(resp).await["ok"], true);

        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let tools = Vec::new();
        let reloaded = AppState::with_root(
            BoardRegistry::load(&root).expect("registry"),
            tools,
            root,
        )
        .with_user_data(state.user_data_dir.clone());
        assert!(
            reloaded
                .registry
                .read()
                .unwrap()
                .get("qa_reloaded")
                .is_some(),
            "imported board did not reload"
        );
    }

    #[tokio::test]
    async fn quartus_routes_return_structured_errors_without_tools() {
        let app = router(state_with_user("quartus-errors"));
        for (uri, payload) in [
            ("/api/quartus/compile", json!({"vhdl": "entity t is end;", "quartusPath": "C:/not/quartus"})),
            ("/api/quartus/open-gui", json!({"quartusPath": "C:/not/quartus"})),
            ("/api/quartus/programmer", json!({"quartusPath": "C:/not/quartus"})),
        ] {
            let resp = app.clone().oneshot(post_json(uri, payload)).await.unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{uri}");
            let body = json_body(resp).await;
            assert_eq!(body["ok"], false, "{uri}: {body}");
            assert!(body["error"].is_string(), "{uri}: {body}");
        }
        let resp = app
            .oneshot(post_json("/api/quartus/simulate-netlist", json!({})))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = json_body(resp).await;
        assert!(body["message"].as_str().unwrap().contains("No EDA netlist"));
    }

    #[tokio::test]
    async fn terminal_shells_and_exec() {
        let app = router(state_with_user("terminal"));
        let resp = app.clone().oneshot(get_uri("/api/terminal/shells")).await.unwrap();
        let body = json_body(resp).await;
        assert!(!body["shells"].as_array().unwrap().is_empty());

        let resp = app
            .oneshot(post_json("/api/terminal/exec", json!({"command": "echo hello"})))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = json_body(resp).await;
        assert_eq!(body["ok"], true, "{body}");
        assert_eq!(body["code"], 0, "{body}");
        assert!(
            body["output"].as_str().unwrap().to_lowercase().contains("hello"),
            "{body}"
        );
    }

    #[tokio::test]
    async fn websocket_terminal_roundtrip() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message as WsMessage;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = router(state_with_user("terminal-ws"));
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws/terminal"))
            .await
            .expect("ws connect");
        let mut ready = false;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
        while tokio::time::Instant::now() < deadline {
            let msg = tokio::time::timeout(std::time::Duration::from_secs(10), ws.next()).await;
            let Ok(Some(Ok(WsMessage::Text(text)))) = msg else { continue };
            let value: Value = serde_json::from_str(&text).unwrap();
            if value["type"] == "ready" {
                ready = true;
                break;
            }
        }
        assert!(ready, "no ready frame from /ws/terminal");
        ws.send(WsMessage::Text(
            json!({"type": "input", "data": "echo hello\r\n"}).to_string().into(),
        ))
        .await
        .unwrap();
        let mut saw_output = false;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
        while tokio::time::Instant::now() < deadline {
            let msg = tokio::time::timeout(std::time::Duration::from_secs(10), ws.next()).await;
            let Ok(Some(Ok(WsMessage::Text(text)))) = msg else { continue };
            let value: Value = serde_json::from_str(&text).unwrap();
            if value["type"] == "output"
                && value["data"].as_str().unwrap_or("").to_lowercase().contains("hello")
            {
                saw_output = true;
                break;
            }
        }
        assert!(saw_output, "no shell output over /ws/terminal");
        let _ = ws.close(None).await;
        server.abort();
    }

    #[tokio::test]
    async fn static_rejects_traversal() {
        let app = router(state_with_user("static-traversal"));
        let resp = app
            .oneshot(get_uri("/static/../../Cargo.toml"))
            .await
            .unwrap();
        assert_ne!(resp.status(), StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        assert!(!String::from_utf8_lossy(&bytes).contains("[package]"));
    }
}
