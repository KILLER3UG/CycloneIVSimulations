//! Profile-driven mapping of design ports onto board resources.
//!
//! Mirrors `backend/waveform.py::map_board` / `backend/board_detect.py`:
//! explicit `.qsf` assignments win, then port-name aliases, then a peripheral
//! classifier. Every pin pool, digit/segment count and polarity comes from
//! [`BoardProfile`]; no board literal lives here.

use std::collections::BTreeMap;

use serde_json::{json, Value};

use crate::board::{BoardProfile, PeripheralSpec};
use crate::elaboration::{ElaboratedEntity, ElaboratedPort, PortDirection};
use crate::qsf::QsfDocument;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MappedPort {
    pub port: String,
    pub role: String,
    /// Bit index -> pin. `None` keeps a sparse assignment sparse (a QSF that
    /// only assigns `LED[1]` must map to index 1, not collapse to index 0).
    pub pins: Vec<Option<String>>,
    pub active_low: bool,
    pub width: usize,
}

#[derive(Debug, Clone, Default)]
pub struct BoardMap {
    pub clock: Option<String>,
    pub clock_hz: Option<f64>,
    pub reset: Option<String>,
    pub reset_active_high: bool,
    pub led_active_low: bool,
    pub switches_shared: bool,
    /// Board port name the DIP switches share with the push buttons.
    pub shared_switch_port: Option<String>,
    /// port -> pins in bit order (index 0 = rightmost/lowest VHDL bit).
    pub pins: BTreeMap<String, Vec<Option<String>>>,
    pub ports: Vec<MappedPort>,
}

impl BoardMap {
    pub fn role_of(&self, port: &str) -> Option<&str> {
        self.ports
            .iter()
            .find(|p| p.port.eq_ignore_ascii_case(port))
            .map(|p| p.role.as_str())
    }

    pub fn as_json(&self) -> Value {
        let list = |role: &str| -> Vec<String> {
            self.ports
                .iter()
                .filter(|p| p.role == role)
                .map(|p| p.port.clone())
                .collect()
        };
        let buttons = list("button");
        let mut switches = list("switch");
        // Python waveform.map_board: on a shared DIP/KEY board the DIP is
        // exposed through the key port only when the design has buttons and
        // no real switch port.
        if !buttons.is_empty() && self.switches_shared && switches.is_empty() {
            if let Some(shared) = &self.shared_switch_port {
                if buttons.iter().any(|b| b.eq_ignore_ascii_case(shared)) {
                    switches.push(shared.clone());
                }
            }
        }
        json!({
            "clock": self.clock,
            "clockHz": self.clock_hz,
            "reset": self.reset,
            "resetActiveHigh": self.reset_active_high,
            "pins": self.pins,
            "leds": list("led"),
            "buttons": buttons,
            "switches": switches,
            "sharedWithButtons": self.switches_shared,
            "ledConfig": json!({"activeLow": self.led_active_low}),
            "displays": list("segment"),
            "digits": list("digit"),
            "buzzer": list("buzzer"),
            "uartTx": list("uart_tx"),
            "uartRx": list("uart_rx"),
            "lcd": list("lcd"),
            "vga": list("vga"),
            "i2c": list("i2c"),
            "ps2": list("ps2"),
            "ir": list("ir"),
            "sdram": list("sdram"),
            "ports": self.ports.iter().map(|p| json!({
                "port": p.port, "role": p.role, "pins": p.pins,
                "activeLow": p.active_low, "width": p.width,
            })).collect::<Vec<_>>(),
        })
    }
}

fn lower(s: &str) -> String {
    s.to_ascii_lowercase()
}

fn object_pins(spec: &PeripheralSpec, group: &str) -> BTreeMap<String, Vec<String>> {
    let mut out = BTreeMap::new();
    if let Some(Value::Object(map)) = spec.get(group) {
        for (key, value) in map {
            let pins = match value {
                Value::String(s) => vec![s.clone()],
                Value::Array(items) => items.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect(),
                _ => Vec::new(),
            };
            out.insert(key.to_ascii_uppercase(), pins);
        }
    }
    out
}

fn field_pins(spec: &PeripheralSpec, key: &str) -> Vec<String> {
    match spec.get(key) {
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(items)) => items.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect(),
        _ => Vec::new(),
    }
}

/// Map a design entity onto the active board profile.
pub fn map_board(
    entity: &ElaboratedEntity,
    qsf: Option<&QsfDocument>,
    board: &BoardProfile,
    strict_pins: bool,
) -> BoardMap {
    let qsf_doc = qsf.cloned().unwrap_or_default();
    let bit_pins = qsf_doc.bit_pins();
    let flat_pins = qsf_doc.pins();

    let mut map = BoardMap {
        clock_hz: board.clock_hz(),
        led_active_low: board.active_low("leds").unwrap_or(true),
        switches_shared: board.board.switches.as_ref().map(|s| s.get("sharedWithButtons").and_then(Value::as_bool).unwrap_or(false)).unwrap_or(false),
        shared_switch_port: board
            .board
            .switches
            .as_ref()
            .and_then(|s| s.get("port"))
            .and_then(Value::as_str)
            .map(str::to_owned),
        ..Default::default()
    };

    for port in &entity.ports {
        if matches!(port.direction, PortDirection::Buffer | PortDirection::Linkage) {
            continue;
        }
        let width = port.width.unwrap_or(1).max(0) as usize;
        if width == 0 {
            continue;
        }
        let role = classify_port(port, board);
        let active_low = role_active_low(&role, board);

        // 1. Explicit QSF assignment (case-insensitive node names).
        let mut pins: Vec<Option<String>> = Vec::new();
        if let Some(bits) = bit_pins
            .iter()
            .find(|(base, _)| base.eq_ignore_ascii_case(&port.name))
            .map(|(_, bits)| bits)
        {
            // QSF nodes use VHDL element indexes (LED[4:1]), while the value
            // bit offset is right-based: offset = bit - right (downto).
            let mut ordered: Vec<Option<String>> = vec![None; width];
            for (node_bit, pin) in bits {
                let offset = match port.right {
                    Some(right) if port.downto => (*node_bit as i64 - right).max(0) as usize,
                    Some(right) => (right - *node_bit as i64).max(0) as usize,
                    None => *node_bit as usize,
                };
                if offset < ordered.len() {
                    ordered[offset] = Some(pin.clone());
                }
            }
            pins = ordered;
        } else if let Some(pin) = flat_pins
            .iter()
            .find(|(node, _)| node.eq_ignore_ascii_case(&port.name))
            .map(|(_, pin)| pin.clone())
        {
            pins.push(Some(pin));
        }
        if pins.iter().all(Option::is_none) && !strict_pins {
            // 2. Exact profile name / bus.
            let mut resolved = board.pins_for(&port.name);
            if resolved.is_empty() {
                resolved = board.bus_pins(&port.name);
            }
            // 3. Peripheral role pool.
            if resolved.is_empty() {
                resolved = pins_for_role(&role, board);
            }
            pins = resolved.into_iter().map(Some).collect();
        }
        // Keep `None` holes but drop empty pin tokens.
        pins.retain(|p| p.as_ref().map(|s| !s.trim().is_empty()).unwrap_or(true));
        if pins.iter().all(Option::is_none) && strict_pins {
            continue;
        }
        if pins.len() > width {
            pins.truncate(width);
        }
        if role == "clock" && map.clock.is_none() {
            map.clock = Some(port.name.clone());
        }
        if role == "reset" && map.reset.is_none() {
            map.reset = Some(port.name.clone());
        }
        map.pins.insert(port.name.clone(), pins.clone());
        map.ports.push(MappedPort {
            port: port.name.clone(),
            role,
            pins,
            active_low,
            width,
        });
    }

    if map.reset.is_some() {
        map.reset_active_high = !board.reset_active_low();
    }
    map
}

/// Find the design port/bit driven by one physical pin.
pub fn design_bit_for_pin(map: &BoardMap, pin: &str) -> Option<(String, usize)> {
    for (port, pins) in &map.pins {
        for (bit, p) in pins.iter().enumerate() {
            if let Some(p) = p {
                if p.eq_ignore_ascii_case(pin) {
                    return Some((port.clone(), bit));
                }
            }
        }
    }
    None
}

fn classify_port(port: &ElaboratedPort, board: &BoardProfile) -> String {
    let n = lower(&port.name);
    let clock_names: Vec<String> = board.board.clock_port_names().into_iter().map(|s| lower(&s)).collect();
    let looks_like_clock = clock_names.iter().any(|c| c == &n) || n.contains("clk") || n.contains("clock");
    if looks_like_clock && !n.ends_with("en") && !n.ends_with("out") && !n.ends_with("div") {
        return "clock".into();
    }
    if let Some(reset) = board.reset_port() {
        if n == lower(reset) {
            return "reset".into();
        }
    }
    if n.contains("reset") || n.contains("rst") {
        return "reset".into();
    }
    if n.contains("led") {
        return "led".into();
    }
    if n.contains("seg") || n.contains("seven") || n.contains("hex") || n.contains("display") {
        if n.contains("dig") || n.contains("tube") || n.contains("sel") {
            return "digit".into();
        }
        return "segment".into();
    }
    if n.contains("dig") || n.contains("tube") {
        return "digit".into();
    }
    if n.contains("buzz") || n.contains("beep") || n.contains("spk") || n.contains("speaker") {
        return "buzzer".into();
    }
    if n.contains("key") || n.contains("btn") || n.contains("button") || n.contains("push") {
        return "button".into();
    }
    if n.contains("dip") || n.contains("switch") || n == "sw" || n.starts_with("sw") {
        return "switch".into();
    }
    if n.contains("uart") || n.contains("txd") || n.contains("rxd") || n == "tx" || n == "rx" {
        if n.contains("rx") || n.contains("rxd") {
            return "uart_rx".into();
        }
        return "uart_tx".into();
    }
    if n.contains("lcd") {
        return "lcd".into();
    }
    if n.contains("vga") || n.contains("hsync") || n.contains("vsync") || n.contains("hs") || n.contains("vs") {
        return "vga".into();
    }
    if n.contains("scl") || n.contains("sda") {
        return "i2c".into();
    }
    if n.contains("ps2") || n.contains("ps_") {
        return "ps2".into();
    }
    if n.contains("ir") || n.contains("nec") {
        return "ir".into();
    }
    // Only the explicit bus prefix: short substrings ("cke" is inside
    // "locked", "dq" inside many words) produce false positives.
    if n.contains("sdram") {
        return "sdram".into();
    }
    if port.direction == PortDirection::In {
        "button".into()
    } else {
        "led".into()
    }
}

fn role_active_low(role: &str, board: &BoardProfile) -> bool {
    let section = match role {
        "led" => "leds",
        "button" => "buttons",
        "switch" => "switches",
        "segment" | "digit" => "displays",
        "buzzer" => "buzzer",
        _ => return false,
    };
    board.active_low(section).unwrap_or(false)
}

fn i2c_buses(board: &BoardProfile) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if let Some(spec) = &board.board.i2c {
        if let Some(Value::Array(buses)) = spec.get("buses") {
            for bus in buses {
                let scl = bus.get("scl").and_then(Value::as_str).unwrap_or("").to_owned();
                let sda = bus.get("sda").and_then(Value::as_str).unwrap_or("").to_owned();
                if !scl.is_empty() && !sda.is_empty() {
                    out.push((scl, sda));
                }
            }
        }
    }
    out
}

pub fn pins_for_role(role: &str, board: &BoardProfile) -> Vec<String> {
    match role {
        "clock" => {
            let mut pins: Vec<String> = board.board.clock_pin.clone().into_iter().collect();
            if pins.is_empty() {
                if let Some(clock_port) = &board.board.clock_port {
                    pins = board.pins_for(clock_port);
                }
            }
            pins
        }
        "reset" => board.board.reset_pin.clone().into_iter().collect(),
        "led" => {
            let bus = board.bus_pins("LED");
            if bus.is_empty() {
                board.board.leds.as_ref().map(|l| l.pins()).unwrap_or_default()
            } else {
                bus
            }
        }
        "button" => {
            let bus = board.bus_pins("KEY");
            if bus.is_empty() {
                board.board.buttons.as_ref().map(|l| l.pins()).unwrap_or_default()
            } else {
                bus
            }
        }
        "switch" => {
            let spec = board.board.switches.as_ref();
            let pins = spec.map(|s| s.pins()).unwrap_or_default();
            if pins.is_empty() {
                board.bus_pins("KEY")
            } else {
                pins
            }
        }
        "segment" => display_pins(board, "SEG"),
        "digit" => display_pins(board, "DIG"),
        "buzzer" => board
            .board
            .buzzer
            .as_ref()
            .and_then(|b| b.pin.clone())
            .into_iter()
            .collect(),
        "uart_tx" | "uart_rx" => {
            let key = if role == "uart_tx" { "UART_TXD" } else { "UART_RXD" };
            board
                .board
                .uart
                .as_ref()
                .map(|u| object_pins(u, "pins").remove(key).unwrap_or_default())
                .unwrap_or_default()
        }
        "lcd" => {
            let mut out = Vec::new();
            if let Some(lcd) = &board.board.lcd {
                let pins = object_pins(lcd, "pins");
                for key in ["LCD_RS", "LCD_RW", "LCD_E"] {
                    out.extend(pins.get(key).cloned().unwrap_or_default());
                }
                for bit in 0..8 {
                    out.extend(pins.get(&format!("LCD_D{bit}")).cloned().unwrap_or_default());
                }
            }
            out
        }
        "vga" => board
            .board
            .vga
            .as_ref()
            .map(|v| object_pins(v, "pins").into_values().flatten().collect())
            .unwrap_or_default(),
        "i2c" => i2c_buses(board).into_iter().flat_map(|(scl, sda)| [scl, sda]).collect(),
        "ps2" => board
            .board
            .ps2
            .as_ref()
            .map(|p| p.pins().iter().flat_map(|name| board.pins_for(name)).collect())
            .unwrap_or_default(),
        "ir" => board
            .board
            .infrared
            .as_ref()
            .and_then(|i| i.pin().map(str::to_owned))
            .into_iter()
            .collect(),
        "sdram" => {
            let mut out = Vec::new();
            if let Some(sd) = &board.board.sdram {
                for key in ["A", "DQ", "BS"] {
                    out.extend(field_pins(sd, key));
                }
                for key in ["CKE", "CLK", "CS", "RAS", "CAS", "WE", "LDQM", "UDQM"] {
                    out.extend(field_pins(sd, key));
                }
            }
            out
        }
        _ => Vec::new(),
    }
}

fn display_pins(board: &BoardProfile, group: &str) -> Vec<String> {
    if let Some(displays) = &board.board.displays {
        if let Some(Value::Object(map)) = displays.extra.get("pins") {
            if let Some(value) = map.get(group) {
                return match value {
                    Value::Array(items) => items.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect(),
                    Value::String(s) => vec![s.clone()],
                    _ => Vec::new(),
                };
            }
        }
    }
    board.bus_pins(group)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::BoardRegistry;
    use crate::elaboration::{elaborate, ElaborationOptions};
    use std::path::PathBuf;

    fn repo_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
    }

    fn board() -> BoardProfile {
        BoardRegistry::load(&repo_root()).unwrap().default_board().unwrap().clone()
    }

    fn entity(src: &str) -> crate::elaboration::ElaboratedEntity {
        elaborate(&[("d.vhd".into(), src.into())], &ElaborationOptions { board: Some(board()), ..Default::default() })
            .entities
            .remove(0)
    }

    const DESIGN: &str = r#"
library ieee; use ieee.std_logic_1164.all;
entity demo is port(
  clk: in std_logic; rst: in std_logic;
  led: out std_logic_vector(3 downto 0);
  seg: out std_logic_vector(7 downto 0);
  dig: out std_logic_vector(3 downto 0);
  key: in std_logic_vector(3 downto 0);
  beep: out std_logic);
end;
architecture rtl of demo is begin led <= (others => '0'); seg <= (others => '0');
 dig <= (others => '0'); beep <= '0'; end;
"#;

    #[test]
    fn maps_ports_to_profile_pins() {
        let b = board();
        let e = entity(DESIGN);
        let m = map_board(&e, None, &b, false);
        assert_eq!(m.clock.as_deref(), Some("clk"));
        assert_eq!(m.reset.as_deref(), Some("rst"));
        assert_eq!(m.clock_hz, b.clock_hz());
        let expected_leds: Vec<Option<String>> = b.bus_pins("LED").into_iter().take(4).map(Some).collect();
        assert_eq!(m.pins.get("led").unwrap(), &expected_leds);
        assert_eq!(m.pins.get("seg").unwrap().len(), 8);
        assert_eq!(m.pins.get("dig").unwrap().len(), 4);
        assert_eq!(m.role_of("seg"), Some("segment"));
        assert_eq!(m.role_of("dig"), Some("digit"));
        assert_eq!(m.role_of("beep"), Some("buzzer"));
        // Polarity comes from board.json.
        let led = m.ports.iter().find(|p| p.port == "led").unwrap();
        assert_eq!(led.active_low, b.active_low("leds").unwrap());
    }

    #[test]
    fn strict_mode_uses_only_explicit_qsf() {
        let b = board();
        let e = entity(DESIGN);
        let qsf = crate::qsf::parse_qsf_text("set_location_assignment PIN_1 -to led[0]\n");
        let m = map_board(&e, Some(&qsf), &b, true);
        assert_eq!(m.pins.get("led").unwrap()[0], Some("PIN_1".to_owned()));
        assert!(!m.pins.contains_key("seg"));
    }

    #[test]
    fn sparse_qsf_bit_keeps_its_index() {
        let b = board();
        let e = entity(DESIGN);
        let qsf = crate::qsf::parse_qsf_text("set_location_assignment PIN_2 -to LED[1]\n");
        let m = map_board(&e, Some(&qsf), &b, true);
        let pins = m.pins.get("led").unwrap();
        assert_eq!(pins.get(1), Some(&Some("PIN_2".to_owned())), "LED[1] must map to bit 1");
        assert_eq!(pins.first(), Some(&None), "LED[0] must stay unmapped (not collapsed)");
    }

    #[test]
    fn mapping_follows_the_active_profile() {
        let registry = BoardRegistry::load(&repo_root()).unwrap();
        let first = registry.default_board().unwrap().clone();
        let second = registry.boards().find(|b| b.id != first.id).unwrap().clone();
        let e = entity(DESIGN);
        let a = map_board(&e, None, &first, false);
        let b = map_board(&e, None, &second, false);
        assert_ne!(a.pins.get("led"), b.pins.get("led"), "LED pool must come from the active board");
        let allowed: std::collections::BTreeSet<String> = second
            .pin_map
            .values()
            .flat_map(|v| crate::board::PinEntry::from_value(v).map(|p| p.pins()).unwrap_or_default())
            .collect();
        for pins in b.pins.values() {
            for pin in pins.iter().flatten() {
                assert!(allowed.contains(pin), "pin {pin} is not in the active profile");
            }
        }
    }

    #[test]
    fn explicit_qsf_wins_over_profile() {
        let b = board();
        let e = entity(DESIGN);
        let qsf = crate::qsf::parse_qsf_text("set_location_assignment PIN_2 -to LED[1]\n");
        let m = map_board(&e, Some(&qsf), &b, false);
        assert_eq!(m.pins.get("led").unwrap()[1].as_deref(), Some("PIN_2"));
    }
}
