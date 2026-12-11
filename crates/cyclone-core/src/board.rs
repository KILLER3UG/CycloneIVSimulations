//! Profile-driven board registry.
//!
//! Every board fact (clock, reset, pin map, peripherals, device limits) is read
//! from the JSON manifests (`board/board.json` and `boards/*/board.json`).
//! Nothing in this module embeds a pin number, clock frequency, part number or
//! package. Unknown manifest fields are preserved in `extra` maps and in the
//! raw `serde_json::Value` kept by every [`BoardProfile`].

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Canonical directory (relative to the repository root) holding the default
/// board manifest. This is a *layout* location, not a board fact.
pub const CANONICAL_BOARD_DIR: &str = "board";
/// Directory holding additional built-in board manifests.
pub const EXTRA_BOARDS_DIR: &str = "boards";
/// File name of a board manifest.
pub const MANIFEST_NAME: &str = "board.json";

pub type ExtraMap = Map<String, Value>;

#[derive(Debug)]
pub enum BoardError {
    Io { path: PathBuf, source: std::io::Error },
    Json { path: PathBuf, source: serde_json::Error },
    MissingDefault(PathBuf),
    EmptyRegistry,
}

impl fmt::Display for BoardError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BoardError::Io { path, source } => write!(f, "cannot read {}: {source}", path.display()),
            BoardError::Json { path, source } => write!(f, "invalid JSON in {}: {source}", path.display()),
            BoardError::MissingDefault(p) => write!(f, "default board manifest not found: {}", p.display()),
            BoardError::EmptyRegistry => write!(f, "no board manifests discovered"),
        }
    }
}

impl std::error::Error for BoardError {}

fn read_json(path: &Path) -> Result<Value, BoardError> {
    let text = fs::read_to_string(path).map_err(|source| BoardError::Io { path: path.to_path_buf(), source })?;
    serde_json::from_str(&text).map_err(|source| BoardError::Json { path: path.to_path_buf(), source })
}

/// Slug derived from a board's display name: lower-case, spaces to `-`,
/// everything except `[a-z0-9._-]` removed. `"RZ-EasyFPGA A2.2"` becomes
/// `"rz-easyfpga-a2.2"` without any board-specific literal in the code.
pub fn slugify(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for ch in name.trim().chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
            out.push(ch.to_ascii_lowercase());
        } else if ch.is_whitespace() && !out.ends_with('-') {
            out.push('-');
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

/// A single `pinMap` entry: scalar pin, vector bus or a detailed object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PinEntry {
    Single(String),
    Bus(Vec<String>),
    Detailed(ExtraMap),
}

impl PinEntry {
    pub fn from_value(value: &Value) -> Option<Self> {
        match value {
            Value::String(s) => Some(PinEntry::Single(s.clone())),
            Value::Array(items) => {
                let pins: Vec<String> = items.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect();
                if pins.is_empty() { None } else { Some(PinEntry::Bus(pins)) }
            }
            Value::Object(map) => Some(PinEntry::Detailed(map.clone())),
            _ => None,
        }
    }

    /// Flat list of pin names in bit order.
    pub fn pins(&self) -> Vec<String> {
        match self {
            PinEntry::Single(p) => vec![p.clone()],
            PinEntry::Bus(pins) => pins.clone(),
            PinEntry::Detailed(map) => map
                .get("pins")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
                .or_else(|| map.get("pin").and_then(Value::as_str).map(|p| vec![p.to_owned()]))
                .unwrap_or_default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct PcbDimensions {
    pub w: Option<f64>,
    pub d: Option<f64>,
    pub note: Option<String>,
    #[serde(flatten)]
    pub extra: ExtraMap,
}

/// A peripheral section (`leds`, `buttons`, `uart`, …). Typed accessors cover
/// the known fields while `fields` keeps every extension key.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PeripheralSpec {
    pub fields: ExtraMap,
}

impl PeripheralSpec {
    pub fn from_map(fields: ExtraMap) -> Self {
        PeripheralSpec { fields }
    }

    pub fn get(&self, key: &str) -> Option<&Value> {
        self.fields.get(key)
    }

    pub fn str_field(&self, key: &str) -> Option<&str> {
        self.fields.get(key).and_then(Value::as_str)
    }

    pub fn port(&self) -> Option<&str> {
        self.str_field("port")
    }

    pub fn active_low(&self) -> Option<bool> {
        self.fields.get("activeLow").and_then(Value::as_bool)
    }

    pub fn pin(&self) -> Option<&str> {
        self.str_field("pin")
    }

    pub fn count(&self) -> Option<u64> {
        self.fields.get("count").and_then(Value::as_u64)
    }

    /// Flat pin list from `pins` (array) or a scalar `pin`.
    pub fn pins(&self) -> Vec<String> {
        match self.fields.get("pins") {
            Some(Value::Array(items)) => items.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect(),
            Some(Value::Object(map)) => map
                .values()
                .flat_map(|v| match v {
                    Value::Array(items) => items.iter().filter_map(|i| i.as_str().map(str::to_owned)).collect::<Vec<_>>(),
                    Value::String(s) => vec![s.clone()],
                    _ => Vec::new(),
                })
                .collect(),
            Some(Value::String(s)) => vec![s.clone()],
            _ => self.pin().map(|p| vec![p.to_owned()]).unwrap_or_default(),
        }
    }
}

impl Serialize for PeripheralSpec {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.fields.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for PeripheralSpec {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        match value {
            Value::Object(map) => Ok(PeripheralSpec { fields: map }),
            _ => Ok(PeripheralSpec::default()),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct DisplayConfig {
    pub part: Option<String>,
    pub ports: Vec<String>,
    pub digit_port: Option<String>,
    pub count: Option<u32>,
    pub segments_per_digit: Option<u32>,
    pub multiplexed: Option<bool>,
    pub segment_active_low: Option<bool>,
    pub digit_active_low: Option<bool>,
    pub seg_bit_map: Option<Value>,
    pub digit_order: Option<String>,
    #[serde(flatten)]
    pub extra: ExtraMap,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct BuzzerConfig {
    pub port: Option<String>,
    pub pin: Option<String>,
    #[serde(rename = "type")]
    pub kind: Option<String>,
    pub active_low: Option<bool>,
    pub pullup: Option<String>,
    pub drive: Option<String>,
    #[serde(flatten)]
    pub extra: ExtraMap,
}

/// Typed view of one FPGA device entry (`devices.<key>`).
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct DeviceSpec {
    pub key: Option<String>,
    pub family: Option<String>,
    pub part: Option<String>,
    pub quartus_device: Option<String>,
    pub package: Option<String>,
    pub speed_grade: Option<String>,
    pub logic_elements: Option<u64>,
    pub m9k_blocks: Option<u64>,
    pub memory_kbit: Option<u64>,
    pub multipliers18x18: Option<u64>,
    pub plls: Option<u64>,
    pub user_io: Option<u64>,
    pub core_voltage: Option<String>,
    pub io_standard: Option<String>,
    #[serde(flatten)]
    pub extra: ExtraMap,
}

impl DeviceSpec {
    /// Pin count encoded in the package name (e.g. `…-144`), if any.
    pub fn package_pin_count(&self) -> Option<u32> {
        self.package.as_deref().and_then(package_pin_count)
    }

    /// Ball-style package names (FBGA/UBGA/…) allow `PIN_R8` style pins.
    pub fn allows_ball_names(&self) -> bool {
        match self.package.as_deref() {
            Some(p) => {
                let upper = p.to_ascii_uppercase();
                upper.contains("BGA") || upper.contains("FBGA") || upper.contains("UBGA")
            }
            None => false,
        }
    }
}

/// Extract the trailing pin count from a package description such as
/// `"EQFP-144"` or `"FBGA-256"`.
pub fn package_pin_count(package: &str) -> Option<u32> {
    let digits: String = package
        .chars()
        .rev()
        .take_while(|c| c.is_ascii_digit())
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    digits.parse().ok()
}

/// Typed board section with a lossless `extra` map.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct BoardInfo {
    pub id: Option<String>,
    pub name: String,
    pub vendor: Option<String>,
    pub fpga: Option<Value>,
    pub dimensions: Option<String>,
    pub pcb_mm: Option<PcbDimensions>,
    pub input_voltage: Option<String>,
    pub clock_hz: Option<f64>,
    pub clock_port: Option<String>,
    pub clock_aliases: Vec<String>,
    pub clock_pin: Option<String>,
    pub clock_source: Option<String>,
    pub clock2_pin: Option<String>,
    pub reset_port: Option<String>,
    pub reset_pin: Option<String>,
    pub reset_active_low: Option<bool>,
    pub reset_pullup: Option<String>,
    pub leds: Option<PeripheralSpec>,
    pub buttons: Option<PeripheralSpec>,
    pub switches: Option<PeripheralSpec>,
    pub displays: Option<DisplayConfig>,
    pub buzzer: Option<BuzzerConfig>,
    pub vga: Option<PeripheralSpec>,
    pub ps2: Option<PeripheralSpec>,
    pub uart: Option<PeripheralSpec>,
    pub infrared: Option<PeripheralSpec>,
    pub i2c: Option<PeripheralSpec>,
    pub lcd: Option<PeripheralSpec>,
    pub sdram: Option<PeripheralSpec>,
    pub config: Option<PeripheralSpec>,
    pub rails: Option<PeripheralSpec>,
    pub headers: Option<PeripheralSpec>,
    pub layout_3d: Option<PeripheralSpec>,
    pub model_notes: Vec<Value>,
    #[serde(flatten)]
    pub extra: ExtraMap,
}

impl BoardInfo {
    pub fn clock_hz(&self) -> Option<f64> {
        self.clock_hz.filter(|hz| *hz > 0.0)
    }

    pub fn reset_active_low(&self) -> bool {
        self.reset_active_low.unwrap_or(true)
    }

    /// Port aliases for the board clock, de-duplicated.
    pub fn clock_port_names(&self) -> Vec<String> {
        let mut out = Vec::new();
        for name in self.clock_port.iter().chain(self.clock_aliases.iter()) {
            if !name.is_empty() && !out.iter().any(|n: &String| n.eq_ignore_ascii_case(name)) {
                out.push(name.clone());
            }
        }
        out
    }
}

/// One discovered board manifest.
#[derive(Debug, Clone)]
pub struct BoardProfile {
    pub id: String,
    pub source_path: PathBuf,
    pub schema: Option<String>,
    pub title: Option<String>,
    pub board: BoardInfo,
    pub devices: BTreeMap<String, DeviceSpec>,
    pub pin_map: BTreeMap<String, Value>,
    /// Complete manifest, preserved verbatim so no extension metadata is lost.
    pub raw: Value,
}

impl BoardProfile {
    pub fn clock_hz(&self) -> Option<f64> {
        self.board.clock_hz()
    }

    pub fn clock_port(&self) -> Option<&str> {
        self.board.clock_port.as_deref()
    }

    pub fn reset_port(&self) -> Option<&str> {
        self.board.reset_port.as_deref()
    }

    pub fn reset_active_low(&self) -> bool {
        self.board.reset_active_low()
    }

    /// Device matching the board's `fpga` part, falling back to the first one.
    pub fn device(&self) -> Option<&DeviceSpec> {
        let fpga_key = match &self.board.fpga {
            Some(Value::String(s)) => Some(s.as_str()),
            Some(Value::Object(map)) => map
                .get("part")
                .or_else(|| map.get("key"))
                .and_then(Value::as_str),
            _ => None,
        };
        if let Some(part) = fpga_key {
            let upper = part.to_ascii_uppercase();
            if let Some(dev) = self.devices.values().find(|d| {
                d.part.as_deref().map(|p| p.to_ascii_uppercase() == upper).unwrap_or(false)
                    || d.quartus_device.as_deref().map(|p| p.to_ascii_uppercase() == upper).unwrap_or(false)
                    || d.key.as_deref().map(|k| k.to_ascii_uppercase() == upper).unwrap_or(false)
            }) {
                return Some(dev);
            }
        }
        self.devices.values().next()
    }

    pub fn pin_entry(&self, name: &str) -> Option<PinEntry> {
        self.pin_map
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .and_then(|(_, v)| PinEntry::from_value(v))
    }

    pub fn pins_for(&self, name: &str) -> Vec<String> {
        self.pin_entry(name).map(|p| p.pins()).unwrap_or_default()
    }

    /// All pins of a bus prefix (`LED` -> LED[0], LED[1], … in bit order).
    pub fn bus_pins(&self, prefix: &str) -> Vec<String> {
        let mut entries: Vec<(u64, Vec<String>)> = Vec::new();
        let needle = format!("{}[", prefix.to_ascii_uppercase());
        for (key, value) in &self.pin_map {
            let upper = key.to_ascii_uppercase();
            if let Some(rest) = upper.strip_prefix(&needle) {
                if let Ok(bit) = rest.trim_end_matches(']').parse::<u64>() {
                    if let Some(entry) = PinEntry::from_value(value) {
                        entries.push((bit, entry.pins()));
                    }
                }
            }
        }
        entries.sort_by_key(|(bit, _)| *bit);
        entries.into_iter().flat_map(|(_, pins)| pins).collect()
    }

    /// Convenience: active-low resolution for a peripheral section.
    pub fn active_low(&self, peripheral: &str) -> Option<bool> {
        match peripheral {
            "leds" => self.board.leds.as_ref().and_then(|p| p.active_low()),
            "buttons" => self.board.buttons.as_ref().and_then(|p| p.active_low()),
            "switches" => self.board.switches.as_ref().and_then(|p| p.active_low()),
            "buzzer" => self.board.buzzer.as_ref().and_then(|b| b.active_low),
            "displays" => self.board.displays.as_ref().and_then(|d| d.segment_active_low),
            _ => None,
        }
    }
}

/// All discovered board manifests.
#[derive(Debug, Clone)]
pub struct BoardRegistry {
    default_id: String,
    boards: BTreeMap<String, BoardProfile>,
}

impl BoardRegistry {
    pub fn default_id(&self) -> &str {
        &self.default_id
    }

    pub fn get(&self, id: &str) -> Option<&BoardProfile> {
        self.boards
            .get(id)
            .or_else(|| self.boards.values().find(|b| b.id.eq_ignore_ascii_case(id)))
    }

    pub fn default_board(&self) -> Option<&BoardProfile> {
        self.get(&self.default_id).or_else(|| self.boards.values().next())
    }

    pub fn boards(&self) -> impl Iterator<Item = &BoardProfile> {
        self.boards.values()
    }

    /// Load every `<dir>/<board>/board.json` into the registry (imported
    /// boards persist across restarts). Built-in ids win on conflict.
    pub fn load_extra_dir(&mut self, dir: &Path) -> usize {
        let mut loaded = 0;
        let Ok(entries) = fs::read_dir(dir) else { return 0 };
        let mut paths: Vec<PathBuf> = entries
            .filter_map(|e| e.ok())
            .map(|e| e.path().join(MANIFEST_NAME))
            .filter(|p| p.is_file())
            .collect();
        paths.sort();
        for path in paths {
            let Ok(profile) = load_profile(&path, None) else { continue };
            if !self.boards.contains_key(&profile.id) {
                self.boards.insert(profile.id.clone(), profile);
                loaded += 1;
            }
        }
        loaded
    }

    /// Register a runtime-imported board profile (replaces an existing id).
    pub fn register(&mut self, profile: BoardProfile) -> &BoardProfile {
        let id = profile.id.clone();
        self.boards.insert(id.clone(), profile);
        self.boards.get(&id).expect("just inserted")
    }

    pub fn ids(&self) -> Vec<&str> {
        self.boards.values().map(|b| b.id.as_str()).collect()
    }

    pub fn len(&self) -> usize {
        self.boards.len()
    }

    pub fn is_empty(&self) -> bool {
        self.boards.is_empty()
    }

    /// Discover the canonical manifest plus every `boards/*/board.json`.
    pub fn load(root: &Path) -> Result<Self, BoardError> {
        let canonical = root.join(CANONICAL_BOARD_DIR).join(MANIFEST_NAME);
        if !canonical.is_file() {
            return Err(BoardError::MissingDefault(canonical));
        }
        let default_profile = load_profile(&canonical, None)?;
        let default_id = default_profile.id.clone();
        let mut boards = BTreeMap::new();
        boards.insert(default_id.clone(), default_profile);

        let extra_dir = root.join(EXTRA_BOARDS_DIR);
        if extra_dir.is_dir() {
            let mut paths: Vec<PathBuf> = fs::read_dir(&extra_dir)
                .map_err(|source| BoardError::Io { path: extra_dir.clone(), source })?
                .filter_map(|e| e.ok())
                .map(|e| e.path().join(MANIFEST_NAME))
                .filter(|p| p.is_file())
                .collect();
            paths.sort();
            for path in paths {
                // A malformed optional manifest must not break startup; the
                // canonical board stays usable (same policy as the Python
                // registry).
                let Ok(profile) = load_profile(&path, None) else { continue };
                boards.entry(profile.id.clone()).or_insert(profile);
            }
        }
        if boards.is_empty() {
            return Err(BoardError::EmptyRegistry);
        }
        Ok(BoardRegistry { default_id, boards })
    }
}

fn load_profile(path: &Path, explicit_id: Option<&str>) -> Result<BoardProfile, BoardError> {
    let raw = read_json(path)?;
    profile_from_value(raw, path, explicit_id)
}

/// Build a profile from an already-parsed manifest value.
pub fn profile_from_value(raw: Value, path: &Path, explicit_id: Option<&str>) -> Result<BoardProfile, BoardError> {
    let schema = raw.get("schema").and_then(Value::as_str).map(str::to_owned);
    let title = raw.get("title").and_then(Value::as_str).map(str::to_owned);

    let mut board: BoardInfo = match raw.get("board") {
        Some(v) => serde_json::from_value(v.clone()).map_err(|source| BoardError::Json { path: path.to_path_buf(), source })?,
        None => BoardInfo::default(),
    };
    // Simplified declarative SDK schema: snake_case keys at board level.
    if let Some(Value::Object(map)) = raw.get("board") {
        if board.clock_hz.is_none() {
            board.clock_hz = map.get("clock_hz").and_then(Value::as_f64);
        }
        if board.clock_port.is_none() {
            board.clock_port = map.get("clock_port").and_then(Value::as_str).map(str::to_owned);
        }
        if board.fpga.is_none() {
            board.fpga = map.get("fpga_part").cloned();
        }
    }

    let mut devices = BTreeMap::new();
    if let Some(Value::Object(map)) = raw.get("devices") {
        for (key, value) in map {
            let mut dev: DeviceSpec = serde_json::from_value(value.clone())
                .map_err(|source| BoardError::Json { path: path.to_path_buf(), source })?;
            if dev.key.is_none() {
                dev.key = Some(key.clone());
            }
            devices.insert(key.clone(), dev);
        }
    }

    let pin_map: BTreeMap<String, Value> = match raw.get("pinMap").or_else(|| raw.get("pins")) {
        Some(Value::Object(map)) => map.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
        _ => BTreeMap::new(),
    };

    let id = explicit_id
        .map(str::to_owned)
        .or_else(|| raw.get("id").and_then(Value::as_str).map(str::to_owned))
        .or_else(|| board.id.clone())
        .or_else(|| {
            if !board.name.is_empty() {
                Some(slugify(&board.name))
            } else {
                path.parent().and_then(|p| p.file_name()).map(|n| slugify(&n.to_string_lossy()))
            }
        })
        .unwrap_or_else(|| "board".to_owned());

    Ok(BoardProfile { id, source_path: path.to_path_buf(), schema, title, board, devices, pin_map, raw })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
    }

    #[test]
    fn loads_canonical_and_extra_boards() {
        let registry = BoardRegistry::load(&repo_root()).expect("registry");
        assert!(!registry.is_empty());
        // The canonical manifest is the default.
        let default = registry.default_board().unwrap();
        assert_eq!(default.id, registry.default_id());
        assert!(default.clock_hz().is_some());
        assert!(default.clock_port().is_some());
        assert!(default.reset_port().is_some());
        assert!(default.device().is_some());
        assert!(!default.pin_map.is_empty());
        // Every boards/* manifest is present too.
        let ids = registry.ids();
        assert!(ids.len() >= 2, "expected canonical + extra boards, got {ids:?}");
    }

    #[test]
    fn profile_facts_come_from_json() {
        let registry = BoardRegistry::load(&repo_root()).unwrap();
        for board_profile in registry.boards() {
            let raw_board = board_profile.raw.get("board").cloned().unwrap_or(Value::Null);
            if let Some(hz) = raw_board.get("clockHz").and_then(Value::as_f64) {
                assert_eq!(board_profile.clock_hz(), Some(hz));
            }
            if let Some(port) = raw_board.get("clockPort").and_then(Value::as_str) {
                assert_eq!(board_profile.clock_port(), Some(port));
            }
            if let Some(pin) = raw_board.get("clockPin").and_then(Value::as_str) {
                assert_eq!(board_profile.board.clock_pin.as_deref(), Some(pin));
            }
        }
    }

    #[test]
    fn pin_entry_shapes() {
        let single = PinEntry::from_value(&Value::String("PIN_1".into())).unwrap();
        assert_eq!(single.pins(), vec!["PIN_1"]);
        let bus = PinEntry::from_value(&serde_json::json!(["PIN_2", "PIN_3"])).unwrap();
        assert_eq!(bus.pins(), vec!["PIN_2", "PIN_3"]);
        assert!(PinEntry::from_value(&Value::Bool(true)).is_none());
    }

    #[test]
    fn slug_has_no_board_literals() {
        assert_eq!(slugify("My Board A1.2"), "my-board-a1.2");
        assert_eq!(slugify("  X  "), "x");
    }

    #[test]
    fn package_pin_count_parses() {
        assert_eq!(package_pin_count("EQFP-144"), Some(144));
        assert_eq!(package_pin_count("FBGA-256"), Some(256));
        assert_eq!(package_pin_count("no digits"), None);
    }
}
