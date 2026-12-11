//! VHDL live-stepping co-simulation wrapper generator.
//!
//! The wrapper instantiates the elaborated entity, owns an internal clock,
//! drives inputs from a `std.textio` command protocol and emits one telemetry
//! frame per `T<n>` step. It is EOF-safe and reuses [`crate::elaboration`] for
//! every port/type fact (no duplicate VHDL parsing) and [`crate::board_map`] for
//! peripheral roles/polarities.

use std::collections::{BTreeMap, BTreeSet};

use crate::board::BoardProfile;
use crate::board_map::BoardMap;
use crate::elaboration::{ElaboratedEntity, ElaboratedPort, PortDirection};
use crate::sim_batch::{sanitize, vhdl_type};

pub const PROTOCOL_VERSION: &str = "live-rust/1";

#[derive(Debug, Clone, Default)]
pub struct LiveWrapperOptions {
    pub generics: BTreeMap<String, i64>,
    pub clock_port: Option<String>,
    pub clock_period_ns: f64,
    pub reset_port: Option<String>,
    pub reset_active_high: bool,
    pub reset_cycles: u32,
    pub needs_altpll: bool,
}

#[derive(Debug, Clone)]
pub struct LiveWrapper {
    pub vhdl: String,
    pub entity: String,
    pub inputs: Vec<String>,
    pub int_inputs: Vec<String>,
    pub outputs: Vec<String>,
    pub widths: BTreeMap<String, usize>,
    pub models: Vec<String>,
}

fn is_bit_type(port: &ElaboratedPort) -> bool {
    matches!(port.type_name.to_ascii_lowercase().as_str(), "bit" | "bit_vector")
}

fn is_vector(port: &ElaboratedPort) -> bool {
    port.is_vector || port.width.unwrap_or(1) > 1
}

fn is_logic(port: &ElaboratedPort) -> bool {
    matches!(
        port.type_name.to_ascii_lowercase().as_str(),
        "std_logic" | "std_ulogic" | "bit" | "std_logic_vector" | "std_ulogic_vector"
            | "bit_vector" | "unsigned" | "signed"
    )
}

fn signal_ref(port: &ElaboratedPort) -> String {
    format!("p_{}", sanitize(&port.name))
}

fn element(port: &ElaboratedPort, bit: usize) -> String {
    let name = format!("p_{}", sanitize(&port.name));
    if port.width.unwrap_or(1) <= 1 {
        return name;
    }
    match port.right {
        Some(right) if port.downto => format!("{name}({})", right + bit as i64),
        Some(right) => format!("{name}({})", right - bit as i64),
        None => format!("{name}({bit})"),
    }
}

fn bit_expr(port: &ElaboratedPort, bit: usize) -> String {
    let expr = element(port, bit);
    if is_bit_type(port) {
        format!("to_stdulogic({expr})")
    } else {
        expr
    }
}

fn whole_expr(port: &ElaboratedPort) -> String {
    let name = format!("p_{}", sanitize(&port.name));
    match port.type_name.to_ascii_lowercase().as_str() {
        "unsigned" | "signed" | "std_ulogic_vector" => format!("std_logic_vector({name})"),
        "bit_vector" => format!("to_stdlogicvector({name})"),
        _ => name,
    }
}

fn signal_type(port: &ElaboratedPort, generics: &BTreeMap<String, i64>) -> String {
    let text = port.type_text.to_ascii_lowercase();
    if generics.keys().any(|g| text.contains(&g.to_ascii_lowercase())) {
        port.type_text.clone()
    } else {
        vhdl_type(port).unwrap_or_else(|| port.type_text.clone())
    }
}

fn default_value(port: &ElaboratedPort) -> String {
    let t = port.type_name.to_ascii_lowercase();
    if is_vector(port) {
        "(others => '0')".into()
    } else if matches!(t.as_str(), "integer" | "natural" | "positive") {
        "0".into()
    } else if matches!(t.as_str(), "std_logic" | "std_ulogic" | "bit") {
        "'0'".into()
    } else {
        "(others => '0')".into()
    }
}

/// Build the live wrapper for one elaborated entity.
pub fn build_live_wrapper(
    entity: &ElaboratedEntity,
    board: &BoardProfile,
    map: &BoardMap,
    options: &LiveWrapperOptions,
) -> Result<LiveWrapper, String> {
    if entity.ports.is_empty() {
        return Err("design has no ports to wrap".into());
    }
    let clock = options
        .clock_port
        .clone()
        .or_else(|| map.clock.clone());
    let clock_port = clock.as_ref().and_then(|c| entity.port(c));
    if let Some(clock_name) = &clock {
        if clock_port.is_none() {
            return Err(format!("clock input '{clock_name}' not found"));
        }
    }
    if options.clock_period_ns <= 0.0 {
        return Err("clock period must be positive".into());
    }

    let inputs: Vec<&ElaboratedPort> = entity
        .ports
        .iter()
        .filter(|p| {
            // Reset stays addressable at runtime via S commands; the initial
            // power-on pulse is driven in the main process before the loop.
            p.direction == PortDirection::In && is_logic(p) && Some(*p) != clock_port
        })
        .collect();
    let int_inputs: Vec<&ElaboratedPort> = entity.ports.iter().filter(|p| {
        p.direction == PortDirection::In
            && matches!(p.type_name.to_ascii_lowercase().as_str(), "integer" | "natural" | "positive")
    }).collect();
    let outputs: Vec<&ElaboratedPort> = entity
        .ports
        .iter()
        .filter(|p| matches!(p.direction, PortDirection::Out | PortDirection::InOut | PortDirection::Buffer))
        .collect();

    // Board device models: the same profile-driven open-drain bus + weak
    // pull-up pattern as the batch engine. PS/2, IR and the LCD are driven
    // and sampled directly by the command protocol, so only the I2C devices
    // and the SDRAM data bus need model instances here.
    let mut overrides: BTreeMap<String, String> = BTreeMap::new();
    let mut model_decls: Vec<String> = Vec::new();
    let mut model_insts: Vec<String> = Vec::new();
    let mut models: Vec<String> = Vec::new();
    let find = |names: &[&str]| -> Option<&ElaboratedPort> {
        entity
            .ports
            .iter()
            .find(|p| names.iter().any(|n| p.name.eq_ignore_ascii_case(n)))
    };
    let has_pins = |key: &str| !board.pins_for(key).is_empty() || !board.bus_pins(key).is_empty();
    let mut ambient: Option<String> = None;
    let uart_rx = find(&["UART_RXD", "UART_RX", "RXD", "RX"]);
    let uart_tx = find(&["UART_TXD", "UART_TX", "TXD", "TX"]);
    let ps2_clock = find(&["PS_CLOCK", "PS_CLK"]);
    let ps2_data = find(&["PS_DATA"]);
    let ir_port = find(&["IR"]);
    let vga_hs = find(&["VGA_HSYNC", "HSYNC", "HS"]);
    let vga_vs = find(&["VGA_VSYNC", "VSYNC", "VS"]);
    let vga_r = find(&["VGA_R", "RED"]);
    let vga_g = find(&["VGA_G", "GREEN"]);
    let vga_b = find(&["VGA_B", "BLUE"]);
    let vga_wired = vga_hs.is_some() && vga_vs.is_some() && vga_r.is_some() && vga_g.is_some() && vga_b.is_some();
    let lcd_rs = find(&["LCD_RS", "RS"]);
    let lcd_rw = find(&["LCD_RW", "RW"]);
    let lcd_e = find(&["LCD_E", "E"]);
    let lcd_data = find(&["LCD_D", "LCD_D0"]);
    let lcd_wired = lcd_rs.is_some() && lcd_e.is_some() && lcd_data.is_some();
    // Serial/open-collector inputs idle HIGH: the first start bit / leader
    // burst must be a real falling edge for the DUT.
    let idle_high_ports: Vec<String> = [uart_rx, ps2_clock, ps2_data, ir_port]
        .into_iter()
        .flatten()
        .map(|p| p.name.clone())
        .collect();
    if has_pins("I2C_SCL") || has_pins("I2C_SDA") {
        if let (Some(scl), Some(sda)) = (find(&["I2C_SCL", "SCL"]), find(&["I2C_SDA", "SDA"])) {
            if !scl.name.eq_ignore_ascii_case(&sda.name) {
                let scl_b = format!("{}_bus", scl.name);
                let sda_b = format!("{}_bus", sda.name);
                let wp = if crate::sim_batch::eeprom_write_protected(board) { '1' } else { '0' };
                models.push("at24c08".to_owned());
                model_decls.push(format!("    signal {scl_b} : std_logic := 'H';"));
                model_decls.push(format!("    signal {sda_b} : std_logic := 'H';"));
                model_insts.push(format!("    {scl_b} <= 'H';"));
                model_insts.push(format!("    {sda_b} <= 'H';"));
                model_insts.push(format!(
                    "    u_eeprom : entity work.at24c08 port map (scl => {scl_b}, sda => {sda_b}, wp => '{wp}');"
                ));
                overrides.insert(scl.name.to_ascii_lowercase(), scl_b);
                overrides.insert(sda.name.to_ascii_lowercase(), sda_b);
            }
        }
    }
    if has_pins("FPGA_SCL") || has_pins("FPGA_SDA") {
        if let (Some(scl), Some(sda)) = (find(&["FPGA_SCL"]), find(&["FPGA_SDA"])) {
            if !scl.name.eq_ignore_ascii_case(&sda.name) {
                let scl_b = format!("{}_bus", scl.name);
                let sda_b = format!("{}_bus", sda.name);
                let temperature = crate::sim_batch::lm75_temperature(board);
                let literal = if temperature.fract() == 0.0 {
                    format!("{temperature:.1}")
                } else {
                    temperature.to_string()
                };
                let amb = format!("ambient_{}", models.len());
                models.push("lm75".to_owned());
                model_decls.push(format!("    signal {scl_b} : std_logic := 'H';"));
                model_decls.push(format!("    signal {sda_b} : std_logic := 'H';"));
                model_decls.push(format!("    signal {amb} : integer := {};", temperature as i64));
                model_insts.push(format!("    {scl_b} <= 'H';"));
                model_insts.push(format!("    {sda_b} <= 'H';"));
                model_insts.push(format!(
                    "    u_lm75 : entity work.lm75 generic map (TEMPERATURE => {literal}) \
                     port map (scl => {scl_b}, sda => {sda_b}, ambient_c => {amb});"
                ));
                overrides.insert(scl.name.to_ascii_lowercase(), scl_b);
                overrides.insert(sda.name.to_ascii_lowercase(), sda_b);
                ambient = Some(amb);
            }
        }
    }
    if has_pins("SDRAM_CLK") {
        if let (Some(clk), Some(cs), Some(ras), Some(cas), Some(we), Some(ba), Some(addr), Some(dq)) = (
            find(&["SDRAM_CLK", "DRAM_CLK", "SD_CLK"]),
            find(&["SDRAM_CS_N", "SDRAM_CS", "DRAM_CS_N", "SD_CS_N"]),
            find(&["SDRAM_RAS_N", "SDRAM_RAS", "DRAM_RAS_N", "SD_RAS_N"]),
            find(&["SDRAM_CAS_N", "SDRAM_CAS", "DRAM_CAS_N", "SD_CAS_N"]),
            find(&["SDRAM_WE_N", "SDRAM_WE", "DRAM_WE_N", "SD_WE_N"]),
            find(&["SDRAM_BA", "SDRAM_BS", "DRAM_BA", "SD_BA"]),
            find(&["SDRAM_ADDR", "SDRAM_A", "DRAM_ADDR", "SD_ADDR"]),
            find(&["SDRAM_DQ", "DRAM_DQ", "SD_DQ"]),
        ) {
            let dq_b = format!("{}_bus", dq.name);
            let width = dq.width.unwrap_or(16).max(1);
            let cke = find(&["SDRAM_CKE", "DRAM_CKE", "SD_CKE"])
                .map(signal_ref)
                .unwrap_or_else(|| "'1'".to_owned());
            let ldqm = find(&["SDRAM_LDQM", "DRAM_LDQM", "SD_LDQM"])
                .map(signal_ref)
                .unwrap_or_else(|| "'0'".to_owned());
            let udqm = find(&["SDRAM_UDQM", "DRAM_UDQM", "SD_UDQM"])
                .map(signal_ref)
                .unwrap_or_else(|| "'0'".to_owned());
            models.push("hy57v641620".to_owned());
            model_decls.push(format!(
                "    signal {dq_b} : std_logic_vector({} downto 0) := (others => 'Z');",
                width - 1
            ));
            model_insts.push(format!(
                "    u_sdram : entity work.hy57v641620 port map (clk => {}, cke => {cke}, cs_n => {}, \
                 ras_n => {}, cas_n => {}, we_n => {}, ba => {}, addr => {}, ldqm => {ldqm}, \
                 udqm => {udqm}, dq => {dq_b});",
                signal_ref(clk),
                signal_ref(cs),
                signal_ref(ras),
                signal_ref(cas),
                signal_ref(we),
                signal_ref(ba),
                signal_ref(addr)
            ));
            overrides.insert(dq.name.to_ascii_lowercase(), dq_b);
        }
    }

    let mut lines: Vec<String> = Vec::new();
    fn add(lines: &mut Vec<String>, text: impl Into<String>) {
        lines.push(text.into());
    }
    add(&mut lines, "library ieee;");
    add(&mut lines, "use ieee.std_logic_1164.all;");
    add(&mut lines, "use ieee.numeric_std.all;");
    add(&mut lines, "use std.textio.all;");
    add(&mut lines, "");
    add(&mut lines, format!("entity live_{} is", entity.name.to_ascii_lowercase()));
    add(&mut lines, "end entity;");
    add(&mut lines, "");
    add(&mut lines, format!("architecture sim of live_{} is", entity.name.to_ascii_lowercase()));
    add(&mut lines, format!("    constant CLK_PER : time := {} ns;", options.clock_period_ns));
    add(&mut lines, "    constant CLK_HALF : time := CLK_PER / 2;");
    add(&mut lines, "    constant ONE_NS : time := 1 ns;");
    add(&mut lines, "    constant ONE_S : time := 1 sec;");
    add(&mut lines, "    function dig(s : string; pos : natural) return integer is");
    add(&mut lines, "    begin");
    add(&mut lines, "        return character'pos(s(pos)) - character'pos('0');");
    add(&mut lines, "    end function;");
    add(&mut lines, "    function num(s : string; pos : natural; len : natural) return natural is");
    add(&mut lines, "        variable r : natural := 0;");
    add(&mut lines, "    begin");
    add(&mut lines, "        for i in 0 to len - 1 loop r := r * 10 + dig(s, pos + i); end loop;");
    add(&mut lines, "        return r;");
    add(&mut lines, "    end function;");
    add(&mut lines, "    function hexval(c : character) return integer is");
    add(&mut lines, "        variable r : integer := 0;");
    add(&mut lines, "    begin");
    add(&mut lines, "        if c >= '0' and c <= '9' then r := character'pos(c) - character'pos('0');");
    add(&mut lines, "        elsif c >= 'A' and c <= 'F' then r := 10 + character'pos(c) - character'pos('A');");
    add(&mut lines, "        elsif c >= 'a' and c <= 'f' then r := 10 + character'pos(c) - character'pos('a');");
    add(&mut lines, "        end if;");
    add(&mut lines, "        return r;");
    add(&mut lines, "    end function;");
    add(&mut lines, "    function hexbyte(s : string; pos : natural) return integer is");
    add(&mut lines, "    begin");
    add(&mut lines, "        return hexval(s(pos)) * 16 + hexval(s(pos + 1));");
    add(&mut lines, "    end function;");
    add(&mut lines, "    function metastr(v : std_logic_vector) return string is");
    add(&mut lines, "        variable r : string(1 to v'length);");
    add(&mut lines, "        variable k : positive := 1;");
    add(&mut lines, "    begin");
    add(&mut lines, "        for i in v'range loop");
    add(&mut lines, "            r(k) := std_ulogic'image(to_x01(v(i)))(2);");
    add(&mut lines, "            k := k + 1;");
    add(&mut lines, "        end loop;");
    add(&mut lines, "        return r;");
    add(&mut lines, "    end function;");
    add(&mut lines, "    function permille(v : integer; total : integer) return integer is");
    add(&mut lines, "        variable r : real;");
    add(&mut lines, "    begin");
    add(&mut lines, "        if total <= 0 then return 0; end if;");
    add(&mut lines, "        r := real(v) * 1000.0 / real(total);");
    add(&mut lines, "        if r >= 1000.0 then return 1000; elsif r <= 0.0 then return 0; else return integer(r); end if;");
    add(&mut lines, "    end function;");
    // Generic constants (overrides layered over defaults).
    for generic in &entity.generics {
        let value = options
            .generics
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(&generic.name))
            .map(|(_, v)| v.to_string())
            .or_else(|| generic.default_value.map(|v| v.to_string()))
            .or_else(|| generic.default_expr.clone())
            .unwrap_or_else(|| "0".into());
        // Keep the DECLARED type: a `time` generic rendered as integer breaks
        // GHDL analysis (`constant HALFPERIOD : integer := 5 us`).
        let ty = if generic.type_name.trim().is_empty() {
            "integer".to_owned()
        } else {
            generic.type_name.clone()
        };
        add(&mut lines, format!("    constant {} : {} := {};", generic.name, ty, value));
    }
    add(&mut lines, "    signal clk : std_logic := '0';");
    add(&mut lines, "    signal done : boolean := false;");
    for port in &entity.ports {
        let ty = signal_type(port, &options.generics);
        let idle_high = map
            .ports
            .iter()
            .find(|mp| mp.port.eq_ignore_ascii_case(&port.name))
            .map(|mp| mp.active_low && matches!(mp.role.as_str(), "button" | "switch" | "reset"))
            .unwrap_or(false);
        let init = if port.direction == PortDirection::In {
            let force_high = idle_high_ports
                .iter()
                .any(|name| name.eq_ignore_ascii_case(&port.name));
            crate::sim_batch::init_value(port, idle_high || force_high)
        } else {
            default_value(port)
        };
        add(&mut lines, format!("    signal p_{} : {} := {};", sanitize(&port.name), ty, init));
    }
    lines.extend(model_decls.iter().cloned());
    // Buzzer / 7-seg bookkeeping.
    let buzzer = map
        .ports
        .iter()
        .find(|p| p.role == "buzzer")
        .map(|p| p.port.clone());
    let seg_port = map.ports.iter().find(|p| p.role == "segment").map(|p| p.port.clone());
    let dig_port = map.ports.iter().find(|p| p.role == "digit").map(|p| p.port.clone());
    let n_seg = board
        .board
        .displays
        .as_ref()
        .and_then(|d| d.segments_per_digit)
        .map(|v| v as usize)
        .unwrap_or_else(|| board.bus_pins("SEG").len().max(1));
    let n_dig = board
        .board
        .displays
        .as_ref()
        .and_then(|d| d.count)
        .map(|v| v as usize)
        .unwrap_or_else(|| board.bus_pins("DIG").len().max(1));
    let seg_active = board.board.displays.as_ref().and_then(|d| d.segment_active_low).unwrap_or(true);
    let dig_active = board.board.displays.as_ref().and_then(|d| d.digit_active_low).unwrap_or(true);
    let buzzer_active_low = board.board.buzzer.as_ref().and_then(|b| b.active_low).unwrap_or(true);
    add(&mut lines, format!("    constant N_DIG : integer := {n_dig};"));
    add(&mut lines, format!("    constant N_SEG : integer := {n_seg};"));

    let mut total_bits = 0usize;
    let mut layout: Vec<(String, usize, usize)> = Vec::new(); // port, base, width
    for port in &outputs {
        if !is_logic(port) {
            continue;
        }
        let width = port.width.unwrap_or(1).max(1) as usize;
        layout.push((port.name.clone(), total_bits, width));
        total_bits += width;
    }
    add(&mut lines, "begin");
    if clock_port.is_some() {
        add(&mut lines, "    clk <= not clk after CLK_HALF when not done else '0';");
    }
    add(&mut lines, format!("    uut : entity work.{}", entity.name));
    if !entity.generics.is_empty() {
        let maps: Vec<String> = entity
            .generics
            .iter()
            .map(|g| format!("{} => {}", g.name, g.name))
            .collect();
        add(&mut lines, format!("        generic map ({})", maps.join(", ")));
    }
    let port_maps: Vec<String> = entity
        .ports
        .iter()
        .map(|p| {
            let driver = if Some(p) == clock_port {
                if is_bit_type(p) { "to_bit(clk)".to_owned() } else { "clk".to_owned() }
            } else {
                overrides
                    .get(&p.name.to_ascii_lowercase())
                    .cloned()
                    .unwrap_or_else(|| format!("p_{}", sanitize(&p.name)))
            };
            format!("{} => {}", p.name, driver)
        })
        .collect();
    add(&mut lines, format!("        port map ({});", port_maps.join(", ")));
    lines.extend(model_insts.iter().cloned());
    add(&mut lines, "");

    // Optional ALTPLL model: the design instantiates altpll itself, so only
    // the model file must be analyzed (a second instance would contend).
    if options.needs_altpll && !models.iter().any(|m| m == "altpll") {
        models.push("altpll".to_owned());
    }

    // Main textio command process.
    add(&mut lines, "    main : process");
    add(&mut lines, "        variable l : line;");
    add(&mut lines, "        variable buf : string(1 to 256);");
    add(&mut lines, "        variable blen : natural := 0;");
    add(&mut lines, "        variable n : natural := 0;");
    add(&mut lines, "        variable nv : integer := 0;");
    add(&mut lines, "        variable pi : integer := 0;");
    add(&mut lines, "        variable bi : integer := 0;");
    add(&mut lines, "        variable vi : integer := 0;");
    add(&mut lines, format!("        constant N_BITS : integer := {total_bits};"));
    add(&mut lines, "        variable obs : std_logic_vector(0 to N_BITS - 1);");
    if total_bits > 0 {
        add(&mut lines, format!("        type intarr_t is array (0 to {}) of integer;", total_bits - 1));
        add(&mut lines, "        variable highv : intarr_t := (others => 0);");
    }
    if seg_port.is_some() && dig_port.is_some() {
        add(&mut lines, format!("        type coinar_t is array (0 to {}) of integer;", n_dig * n_seg - 1));
        add(&mut lines, "        variable coin : coinar_t := (others => 0);");
        add(&mut lines, "        variable inst_seg : coinar_t := (others => 0);");
        add(&mut lines, format!("        type boolarr_t is array (0 to {}) of boolean;", n_dig - 1));
        add(&mut lines, "        variable prev_dig : boolarr_t := (others => false);");
        add(&mut lines, format!("        type digst_t is array (0 to {}) of std_logic;", n_dig - 1));
        add(&mut lines, format!("        type segst_t is array (0 to {}) of std_logic;", n_seg - 1));
        add(&mut lines, "        variable dig_prev : digst_t := (others => 'U');");
        add(&mut lines, "        variable seg_prev : segst_t := (others => 'U');");
        add(&mut lines, format!("        type ghost_t is array (0 to {}) of integer;", n_dig * n_seg - 1));
        add(&mut lines, "        variable ghost_cnt : ghost_t := (others => 0);");
        add(&mut lines, "        variable any_ghost : boolean := false;");
        add(&mut lines, "        variable seg_chg : boolean := false;");
        add(&mut lines, "        variable dig_chg : boolean := false;");
        add(&mut lines, "        variable prev_dig_on : boolean := false;");
        add(&mut lines, "        variable dig_edges : integer := 0;");
    }
    if lcd_wired {
        add(&mut lines, "        variable lcd_e_prev : std_logic := '0';");
    }
    if uart_tx.is_some() {
        add(&mut lines, "        variable utx_prev : std_logic := 'U';");
        add(&mut lines, "        variable utx_now : std_logic := 'U';");
        add(&mut lines, "        variable utx_count : integer := 0;");
    }
    if vga_wired {
        add(&mut lines, "        variable vs_now : std_logic := '0';");
        add(&mut lines, "        variable hs_now : std_logic := '0';");
        add(&mut lines, "        variable vs_prev : std_logic := '0';");
        add(&mut lines, "        variable hs_prev : std_logic := '0';");
        add(&mut lines, "        variable vga_line : integer := 0;");
        add(&mut lines, "        variable vga_slice : integer := 0;");
        add(&mut lines, "        variable vga_col : integer := 0;");
        add(&mut lines, "        variable vga_htick : integer := 0;");
        add(&mut lines, "        variable vga_hlen : integer := 0;");
        add(&mut lines, "        variable vga_next_t : integer := 0;");
        add(&mut lines, "        variable vga_step_t : integer := 1;");
        add(&mut lines, "        type vgasamp_t is array (0 to 7) of integer;");
        add(&mut lines, "        variable vga_samp : vgasamp_t := (others => 0);");
    }
    add(&mut lines, "        variable bz_prev : std_logic := 'U';");
    add(&mut lines, "        variable bz_edges : integer := 0;");
    add(&mut lines, "        variable bz_toggles : integer := 0;");
    add(&mut lines, "        variable bz_active : integer := 0;");
    add(&mut lines, "        variable bz_t1 : time := 0 fs;");
    add(&mut lines, "        variable bz_t2 : time := 0 fs;");
    add(&mut lines, "        variable bval : integer := 0;");
    add(&mut lines, "        variable pbit : integer := 0;");
    add(&mut lines, "        variable ones : integer := 0;");
    add(&mut lines, "        variable ir_addr : integer := 0;");
    add(&mut lines, "        variable ir_cmd : integer := 0;");
    add(&mut lines, "        variable ir_byte : integer := 0;");
    add(&mut lines, "        variable bit_time : time := 8680 ns;");
    add(&mut lines, "    begin");
    if let Some(reset) = &options.reset_port {
        let active = if options.reset_active_high { "'1'" } else { "'0'" };
        let idle = if options.reset_active_high { "'0'" } else { "'1'" };
        add(&mut lines, format!("        p_{} <= {active};", sanitize(reset)));
        add(&mut lines, format!("        wait for CLK_PER * {};", options.reset_cycles));
        add(&mut lines, format!("        p_{} <= {idle};", sanitize(reset)));
        add(&mut lines, "        wait for 1 ns;");
    }
    add(&mut lines, "        loop");
    // GHDL's pipe-backed `input` can report `endfile` true before any command
    // has been written, so block on readline first; at real EOF it returns a
    // null line (length 0) and the loop exits instead of spinning.
    add(&mut lines, "            readline(input, l);");
    add(&mut lines, "            exit when l'length = 0;");
    add(&mut lines, "            blen := l'length;");
    add(&mut lines, "            if blen > 256 then blen := 256; end if;");
    add(&mut lines, "            for j in 1 to blen loop buf(j) := l(j); end loop;");
    add(&mut lines, "            if l'length >= 1 and l(1) = 'S' then");
    add(&mut lines, "                pi := num(buf, 2, 3); bi := num(buf, 5, 2); vi := dig(buf, 7);");
    add(&mut lines, "                if vi /= 0 then vi := 1; end if;");
    for (i, port) in inputs.iter().enumerate() {
        let cond = if i == 0 { "if" } else { "elsif" };
        let target = element(port, 0);
        let target = if is_vector(port) {
            // bit index expression from the command
            let idx = if port.downto {
                match port.right { Some(r) => format!("{} + bi", r), None => "bi".into() }
            } else {
                match port.right { Some(r) => format!("{} - bi", r), None => "bi".into() }
            };
            format!("p_{}({})", sanitize(&port.name), idx)
        } else {
            target
        };
        add(&mut lines, format!("                {cond} pi = {i} then"));
        add(&mut lines, format!("                    {target} <= '1' when vi = 1 else '0';"));
    }
    if !inputs.is_empty() {
        add(&mut lines, "                end if;");
    }
    add(&mut lines, "                wait for 1 ns;");
    add(&mut lines, "            elsif l'length >= 1 and l(1) = 'I' then");
    add(&mut lines, "                pi := num(buf, 2, 3); nv := num(buf, 6, 8);");
    add(&mut lines, "                if dig(buf, 5) = 1 then nv := -nv; end if;");
    for (i, port) in int_inputs.iter().enumerate() {
        let cond = if i == 0 { "if" } else { "elsif" };
        add(&mut lines, format!("                {cond} pi = {i} then"));
        add(&mut lines, format!("                    p_{} <= nv;", sanitize(&port.name)));
    }
    if !int_inputs.is_empty() {
        add(&mut lines, "                end if;");
    }
    add(&mut lines, "                wait for 1 ns;");
    add(&mut lines, "            elsif l'length >= 1 and l(1) = 'T' then");
    add(&mut lines, "                n := num(buf, 2, 7);");
    add(&mut lines, "                if n > 0 then");
    if total_bits > 0 {
        add(&mut lines, "                    for i in highv'range loop highv(i) := 0; end loop;");
    }
    if seg_port.is_some() && dig_port.is_some() {
        add(&mut lines, "                    for i in coin'range loop coin(i) := 0; inst_seg(i) := 0; end loop;");
        add(&mut lines, "                    for i in ghost_cnt'range loop ghost_cnt(i) := 0; end loop;");
        add(&mut lines, "                    any_ghost := false; dig_edges := 0; prev_dig := (others => false);");
    }
    add(&mut lines, "                    bz_edges := 0; bz_toggles := 0; bz_active := 0;");
    if uart_tx.is_some() {
        // The 512-transition X cap is per frame, not per session.
        add(&mut lines, "                    utx_count := 0;");
    }
    add(&mut lines, "                    for k in 1 to n loop");
    if clock_port.is_some() {
        add(&mut lines, "                        wait until falling_edge(clk);");
        // Let combinational outputs settle after the edge delta.
        add(&mut lines, "                        wait for 0 ns;");
    } else {
        // Combinational design: advance one clock period per sample.
        add(&mut lines, "                        wait for CLK_PER;");
    }
    // Aggregate current outputs.
    for (port_name, base, width) in &layout {
        if let Some(port) = entity.port(port_name) {
            for bit in 0..*width {
                add(&mut lines, format!("                        obs({}) := {};", base + bit, bit_expr(port, bit)));
            }
        }
    }
    if total_bits > 0 {
        add(&mut lines, "                        for i in obs'range loop");
        add(&mut lines, "                            if to_x01(obs(i)) = '1' then highv(i) := highv(i) + 1; end if;");
        add(&mut lines, "                        end loop;");
    }
    if let (Some(seg), Some(dig)) = (&seg_port, &dig_port) {
        let seg_p = entity.port(seg).unwrap();
        let dig_p = entity.port(dig).unwrap();
        let seg_w = n_seg.min(seg_p.width.unwrap_or(1).max(1) as usize);
        let dig_w = n_dig.min(dig_p.width.unwrap_or(1).max(1) as usize);
        let seg_act = if seg_active { "'0'" } else { "'1'" };
        let dig_act = if dig_active { "'0'" } else { "'1'" };
        add(&mut lines, "                        seg_chg := false; dig_chg := false; prev_dig_on := false;");
        for s in 0..seg_w {
            let se = bit_expr(seg_p, s);
            add(&mut lines, format!(
                "                        if seg_prev({s}) /= 'U' and {se} /= seg_prev({s}) then seg_chg := true; end if;"
            ));
        }
        for d in 0..dig_w {
            let de = bit_expr(dig_p, d);
            add(&mut lines, format!("                        if dig_prev({d}) = {dig_act} then prev_dig_on := true; end if;"));
            add(&mut lines, format!(
                "                        if dig_prev({d}) /= 'U' and {de} = {dig_act} and dig_prev({d}) /= {dig_act} then"
            ));
            add(&mut lines, "                            dig_edges := dig_edges + 1;");
            add(&mut lines, "                            dig_chg := true;");
            add(&mut lines, "                        end if;");
        }
        for d in 0..dig_w {
            let de = bit_expr(dig_p, d);
            add(&mut lines, format!("                        if to_x01({de}) = {dig_act} then"));
            add(&mut lines, format!("                            prev_dig({d}) := true;"));
            for s in 0..seg_w {
                let se = bit_expr(seg_p, s);
                let cell = d * n_seg + s;
                add(&mut lines, format!("                            if to_x01({se}) = {seg_act} then"));
                add(&mut lines, format!("                                coin({cell}) := coin({cell}) + 1;"));
                add(&mut lines, format!("                                if k = n then inst_seg({cell}) := 1; end if;"));
                add(&mut lines, "                            end if;");
                add(&mut lines, format!(
                    "                            if prev_dig_on and dig_chg and seg_chg and dig_prev({d}) /= {dig_act} and seg_prev({s}) = {seg_act} and {se} /= {seg_act} then"
                ));
                add(&mut lines, format!("                                ghost_cnt({cell}) := ghost_cnt({cell}) + 1;"));
                add(&mut lines, "                                any_ghost := true;");
                add(&mut lines, "                            end if;");
            }
            add(&mut lines, "                        else");
            add(&mut lines, format!("                            prev_dig({d}) := false;"));
            add(&mut lines, "                        end if;");
        }
        for d in 0..dig_w {
            add(&mut lines, format!("                        dig_prev({d}) := {};", bit_expr(dig_p, d)));
        }
        for s in 0..seg_w {
            add(&mut lines, format!("                        seg_prev({s}) := {};", bit_expr(seg_p, s)));
        }
    }
    if let Some(buzzer) = &buzzer {
        if let Some(port) = entity.port(buzzer) {
            let expr = bit_expr(port, 0);
            let act = if buzzer_active_low { '0' } else { '1' };
            add(&mut lines, format!("                        if to_x01({expr}) = '{act}' then bz_active := bz_active + 1; end if;"));
            add(&mut lines, format!("                        if to_x01({expr}) /= bz_prev then"));
            add(&mut lines, "                            bz_toggles := bz_toggles + 1;");
            add(&mut lines, format!(
                "                            if (bz_prev = '0' or bz_prev = '1') and to_x01({expr}) /= 'X' then"
            ));
            add(&mut lines, "                                bz_edges := bz_edges + 1;");
            add(&mut lines, "                                if bz_edges = 1 then bz_t1 := now; end if;");
            add(&mut lines, "                                bz_t2 := now;");
            add(&mut lines, "                            end if;");
            add(&mut lines, format!("                            bz_prev := to_x01({expr});"));
            add(&mut lines, "                        end if;");
        }
    }
    if lcd_wired {
        let e = bit_expr(lcd_e.unwrap(), 0);
        let rs = bit_expr(lcd_rs.unwrap(), 0);
        let rw = lcd_rw
            .map(|p| bit_expr(p, 0))
            .unwrap_or_else(|| "'0'".to_owned());
        let data = lcd_data.unwrap();
        add(&mut lines, format!("                        if lcd_e_prev = '1' and to_x01({e}) = '0' then"));
        add(&mut lines, "                            nv := 0;");
        for bit in 0..8.min(data.width.unwrap_or(1).max(1) as usize) {
            if let Some(port) = entity.port(&data.name) {
                let de = bit_expr(port, bit);
                add(&mut lines, format!("                            if to_x01({de}) = '1' then nv := nv + 2 ** {bit}; end if;"));
            }
        }
        add(&mut lines, "                            l := null;");
        add(&mut lines, "                            write(l, string'(\"L \"));");
        add(&mut lines, format!("                            write(l, std_logic'image(to_x01({rs}))(2));"));
        add(&mut lines, "                            write(l, string'(\" \"));");
        add(&mut lines, format!("                            write(l, std_logic'image(to_x01({rw}))(2));"));
        add(&mut lines, "                            write(l, string'(\" \"));");
        add(&mut lines, "                            write(l, nv);");
        add(&mut lines, "                            writeline(output, l);");
        add(&mut lines, "                        end if;");
        add(&mut lines, format!("                        lcd_e_prev := to_x01({e});"));
    }
    if let Some(port) = uart_tx {
        let e = bit_expr(port, 0);
        add(&mut lines, format!("                        utx_now := to_x01({e});"));
        add(&mut lines, "                        if utx_prev /= utx_now then");
        add(&mut lines, "                            utx_count := utx_count + 1;");
        add(&mut lines, "                            if utx_count <= 512 then");
        add(&mut lines, "                                l := null;");
        add(&mut lines, "                                write(l, string'(\"X \"));");
        add(&mut lines, "                                write(l, integer(now / ONE_S));");
        add(&mut lines, "                                write(l, string'(\" \"));");
        add(&mut lines, "                                write(l, integer((now mod ONE_S) / ONE_NS));");
        add(&mut lines, "                                write(l, string'(\" \"));");
        add(&mut lines, "                                write(l, std_logic'image(utx_now)(2));");
        add(&mut lines, "                                writeline(output, l);");
        add(&mut lines, "                            end if;");
        add(&mut lines, "                            utx_prev := utx_now;");
        add(&mut lines, "                        end if;");
    }
    if vga_wired {
        let hs = bit_expr(vga_hs.unwrap(), 0);
        let vs = bit_expr(vga_vs.unwrap(), 0);
        let r = bit_expr(vga_r.unwrap(), 0);
        let g = bit_expr(vga_g.unwrap(), 0);
        let b = bit_expr(vga_b.unwrap(), 0);
        add(&mut lines, format!("                        vs_now := to_x01({vs});"));
        add(&mut lines, format!("                        hs_now := to_x01({hs});"));
        add(&mut lines, "                        if vs_prev = '1' and vs_now = '0' then");
        add(&mut lines, "                            vga_line := 0; vga_slice := 0; vga_htick := 0;");
        add(&mut lines, "                        end if;");
        add(&mut lines, "                        if hs_prev = '1' and hs_now = '0' then");
        add(&mut lines, "                            if vga_slice >= 8 and vga_line < 525 then");
        add(&mut lines, "                                vga_col := 0;");
        add(&mut lines, "                                for s in 0 to 7 loop vga_col := vga_col * 8 + vga_samp(s); end loop;");
        add(&mut lines, "                                l := null;");
        add(&mut lines, "                                write(l, string'(\"G \"));");
        add(&mut lines, "                                write(l, vga_line);");
        add(&mut lines, "                                write(l, string'(\" \"));");
        add(&mut lines, "                                write(l, vga_col);");
        add(&mut lines, "                                writeline(output, l);");
        add(&mut lines, "                            end if;");
        add(&mut lines, "                            if vga_htick >= 16 then vga_hlen := vga_htick; end if;");
        add(&mut lines, "                            vga_line := vga_line + 1;");
        add(&mut lines, "                            vga_slice := 0; vga_htick := 0;");
        add(&mut lines, "                            if vga_hlen >= 32 then");
        add(&mut lines, "                                vga_next_t := (vga_hlen * 18) / 100;");
        add(&mut lines, "                                vga_step_t := (vga_hlen * 80) / 800;");
        add(&mut lines, "                                if vga_step_t < 1 then vga_step_t := 1; end if;");
        add(&mut lines, "                            else");
        add(&mut lines, "                                vga_next_t := 0; vga_step_t := 1;");
        add(&mut lines, "                            end if;");
        add(&mut lines, "                            for s in 0 to 7 loop vga_samp(s) := 0; end loop;");
        add(&mut lines, "                        else");
        add(&mut lines, "                            if vga_slice < 8 and vga_htick >= vga_next_t then");
        add(&mut lines, "                                vga_samp(vga_slice) := 0;");
        add(&mut lines, format!("                                if to_x01({r}) = '1' then vga_samp(vga_slice) := vga_samp(vga_slice) + 4; end if;"));
        add(&mut lines, format!("                                if to_x01({g}) = '1' then vga_samp(vga_slice) := vga_samp(vga_slice) + 2; end if;"));
        add(&mut lines, format!("                                if to_x01({b}) = '1' then vga_samp(vga_slice) := vga_samp(vga_slice) + 1; end if;"));
        add(&mut lines, "                                vga_slice := vga_slice + 1;");
        add(&mut lines, "                                vga_next_t := vga_next_t + vga_step_t;");
        add(&mut lines, "                            end if;");
        add(&mut lines, "                            vga_htick := vga_htick + 1;");
        add(&mut lines, "                        end if;");
        add(&mut lines, "                        vs_prev := vs_now; hs_prev := hs_now;");
    }
    add(&mut lines, "                    end loop;");
    // Frame emission.
    add(&mut lines, "                    l := null;");
    add(&mut lines, "                    write(l, string'(\"F \"));");
    add(&mut lines, "                    write(l, integer(now / ONE_S));");
    add(&mut lines, "                    write(l, string'(\" \"));");
    add(&mut lines, "                    write(l, integer((now mod ONE_S) / ONE_NS));");
    add(&mut lines, "                    writeline(output, l);");
    add(&mut lines, "                    write(l, string'(\"N \"));");
    add(&mut lines, "                    write(l, n);");
    add(&mut lines, "                    writeline(output, l);");
    for port in &outputs {
        let t = port.type_name.to_ascii_lowercase();
        if is_vector(port) && is_logic(port) {
            add(&mut lines, format!("                    write(l, string'(\"V {}=\" & metastr({})));", port.name, whole_expr(port)));
        } else if matches!(t.as_str(), "std_logic" | "std_ulogic" | "bit") {
            let img = format!("std_ulogic'image({})", bit_expr(port, 0));
            add(&mut lines, format!("                    write(l, string'(\"V {}=\" & {img}(2)));", port.name));
        } else if matches!(t.as_str(), "integer" | "natural" | "positive") {
            add(&mut lines, format!("                    write(l, string'(\"V {}=\" & integer'image(p_{})));", port.name, sanitize(&port.name)));
        }
        add(&mut lines, "                    writeline(output, l);");
    }
    for (port_name, base, width) in &layout {
        add(&mut lines, format!("                    write(l, string'(\"D {port_name} \"));"));
        for bit in 0..*width {
            add(&mut lines, format!("                    write(l, permille(highv({}), n));", base + bit));
            if bit + 1 < *width {
                add(&mut lines, "                    write(l, string'(\",\"));");
            }
        }
        add(&mut lines, "                    writeline(output, l);");
    }
    if seg_port.is_some() && dig_port.is_some() {
        add(&mut lines, "                    write(l, string'(\"C \"));");
        add(&mut lines, "                    for i in coin'range loop");
        add(&mut lines, "                        write(l, permille(coin(i), n));");
        add(&mut lines, "                        if i < coin'length - 1 then write(l, string'(\",\")); end if;");
        add(&mut lines, "                    end loop;");
        add(&mut lines, "                    writeline(output, l);");
        add(&mut lines, "                    write(l, string'(\"E \"));");
        add(&mut lines, "                    write(l, dig_edges);");
        add(&mut lines, "                    writeline(output, l);");
        add(&mut lines, "                    write(l, string'(\"I \"));");
        add(&mut lines, "                    for i in inst_seg'range loop");
        add(&mut lines, "                        write(l, inst_seg(i));");
        add(&mut lines, "                        if i < inst_seg'length - 1 then write(l, string'(\",\")); end if;");
        add(&mut lines, "                    end loop;");
        add(&mut lines, "                    writeline(output, l);");
        add(&mut lines, "                    if any_ghost then");
        add(&mut lines, "                        write(l, string'(\"H \"));");
        add(&mut lines, "                        for i in ghost_cnt'range loop");
        add(&mut lines, "                            if ghost_cnt(i) > 0 then write(l, 180); else write(l, 0); end if;");
        add(&mut lines, "                            if i < ghost_cnt'length - 1 then write(l, string'(\",\")); end if;");
        add(&mut lines, "                        end loop;");
        add(&mut lines, "                        writeline(output, l);");
        add(&mut lines, "                    end if;");
    }
    if buzzer.is_some() {
        add(&mut lines, "                    write(l, string'(\"B \"));");
        add(&mut lines, "                    write(l, bz_toggles);");
        add(&mut lines, "                    write(l, string'(\" \"));");
        add(&mut lines, "                    write(l, bz_active);");
        add(&mut lines, "                    if bz_edges > 0 and (now - bz_t1) < 2000 ms then");
        add(&mut lines, "                        write(l, string'(\" \"));");
        add(&mut lines, "                        write(l, integer((now - bz_t1) / ONE_NS));");
        add(&mut lines, "                        write(l, string'(\" \"));");
        add(&mut lines, "                        write(l, integer((now - bz_t2) / ONE_NS));");
        add(&mut lines, "                    else");
        add(&mut lines, "                        write(l, string'(\" -1 -1\"));");
        add(&mut lines, "                    end if;");
        add(&mut lines, "                    write(l, string'(\" \"));");
        add(&mut lines, "                    write(l, bz_edges);");
        add(&mut lines, "                    writeline(output, l);");
    }
    add(&mut lines, "                    write(l, string'(\"END\"));");
    add(&mut lines, "                    writeline(output, l);");
    add(&mut lines, "                    flush(output);");
    add(&mut lines, "                end if;");
    // U<baud8><hex2>: one 8N1 UART frame onto the RXD pin.
    if let Some(port) = uart_rx {
        let sig = format!("p_{}", sanitize(&port.name));
        add(&mut lines, "            elsif l'length >= 11 and l(1) = 'U' then");
        add(&mut lines, "                nv := num(buf, 2, 8);");
        add(&mut lines, "                if nv > 0 then");
        add(&mut lines, "                    bit_time := (1_000_000_000 / nv) * 1 ns;");
        add(&mut lines, "                    bval := hexbyte(buf, 10);");
        add(&mut lines, format!("                    {sig} <= '0';           -- start bit"));
        add(&mut lines, "                    wait for bit_time;");
        add(&mut lines, "                    for b in 0 to 7 loop");
        add(&mut lines, "                        if ((bval / 2 ** b) mod 2) = 1 then");
        add(&mut lines, format!("                            {sig} <= '1';"));
        add(&mut lines, "                        else");
        add(&mut lines, format!("                            {sig} <= '0';"));
        add(&mut lines, "                        end if;");
        add(&mut lines, "                        wait for bit_time;");
        add(&mut lines, "                    end loop;");
        add(&mut lines, format!("                    {sig} <= '1';           -- stop bit"));
        add(&mut lines, "                    wait for bit_time;");
        add(&mut lines, "                    wait for bit_time;     -- inter-frame gap");
        add(&mut lines, "                end if;");
    }
    // P<hex2>: one PS/2 scancode frame (device-clocked, odd parity).
    if let (Some(clock), Some(data)) = (ps2_clock, ps2_data) {
        let clk = format!("p_{}", sanitize(&clock.name));
        let dat = format!("p_{}", sanitize(&data.name));
        add(&mut lines, "            elsif l'length >= 3 and l(1) = 'P' then");
        add(&mut lines, "                bval := hexbyte(buf, 2);");
        add(&mut lines, "                ones := 0;");
        add(&mut lines, "                for b in 0 to 7 loop");
        add(&mut lines, "                    ones := ones + ((bval / 2 ** b) mod 2);");
        add(&mut lines, "                end loop;");
        add(&mut lines, format!("                {dat} <= '0';           -- start bit"));
        add(&mut lines, "                wait for 5 us;");
        add(&mut lines, format!("                {clk} <= '0';"));
        add(&mut lines, "                wait for 30 us;");
        add(&mut lines, format!("                {clk} <= '1';"));
        add(&mut lines, "                wait for 30 us;");
        add(&mut lines, "                for b in 0 to 7 loop");
        add(&mut lines, "                    if ((bval / 2 ** b) mod 2) = 1 then");
        add(&mut lines, format!("                        {dat} <= '1';"));
        add(&mut lines, "                    else");
        add(&mut lines, format!("                        {dat} <= '0';"));
        add(&mut lines, "                    end if;");
        add(&mut lines, "                    wait for 5 us;");
        add(&mut lines, format!("                    {clk} <= '0';"));
        add(&mut lines, "                    wait for 30 us;");
        add(&mut lines, format!("                    {clk} <= '1';"));
        add(&mut lines, "                    wait for 30 us;");
        add(&mut lines, "                end loop;");
        add(&mut lines, "                if (ones mod 2) = 0 then");
        add(&mut lines, format!("                    {dat} <= '1';       -- odd parity"));
        add(&mut lines, "                else");
        add(&mut lines, format!("                    {dat} <= '0';"));
        add(&mut lines, "                end if;");
        add(&mut lines, "                wait for 5 us;");
        add(&mut lines, format!("                {clk} <= '0';"));
        add(&mut lines, "                wait for 30 us;");
        add(&mut lines, format!("                {clk} <= '1';"));
        add(&mut lines, "                wait for 30 us;");
        add(&mut lines, format!("                {dat} <= '1';           -- stop bit"));
        add(&mut lines, "                wait for 5 us;");
        add(&mut lines, format!("                {clk} <= '0';"));
        add(&mut lines, "                wait for 30 us;");
        add(&mut lines, format!("                {clk} <= '1';"));
        add(&mut lines, "                wait for 30 us;");
        add(&mut lines, "                wait for 200 us;       -- inter-frame gap");
    }
    // R<addr2><cmd2>: one NEC IR frame, active-low bursts.
    if let Some(port) = ir_port {
        let sig = format!("p_{}", sanitize(&port.name));
        add(&mut lines, "            elsif l'length >= 5 and l(1) = 'R' then");
        add(&mut lines, "                ir_addr := hexbyte(buf, 2);");
        add(&mut lines, "                ir_cmd := hexbyte(buf, 4);");
        add(&mut lines, format!("                {sig} <= '0';"));
        add(&mut lines, "                wait for 9000 us;                  -- 9 ms leader burst");
        add(&mut lines, format!("                {sig} <= '1';"));
        add(&mut lines, "                wait for 4500 us;                  -- 4.5 ms space");
        add(&mut lines, "                for b in 0 to 31 loop");
        add(&mut lines, "                    if b < 8 then ir_byte := ir_addr;");
        add(&mut lines, "                    elsif b < 16 then ir_byte := 255 - ir_addr;");
        add(&mut lines, "                    elsif b < 24 then ir_byte := ir_cmd;");
        add(&mut lines, "                    else ir_byte := 255 - ir_cmd; end if;");
        add(&mut lines, "                    pbit := (ir_byte / 2 ** (b mod 8)) mod 2;");
        add(&mut lines, format!("                    {sig} <= '0';"));
        add(&mut lines, "                    wait for 560 us;");
        add(&mut lines, format!("                    {sig} <= '1';"));
        add(&mut lines, "                    if pbit = 1 then");
        add(&mut lines, "                        wait for 1690 us;");
        add(&mut lines, "                    else");
        add(&mut lines, "                        wait for 560 us;");
        add(&mut lines, "                    end if;");
        add(&mut lines, "                end loop;");
        add(&mut lines, format!("                {sig} <= '1';"));
        add(&mut lines, "                wait for 5000 us;                  -- trailing gap");
    }
    // M<sign><magnitude8>: live LM75 ambient temperature (C).
    if let Some(ambient) = &ambient {
        add(&mut lines, "            elsif l'length >= 9 and l(1) = 'M' then");
        add(&mut lines, "                nv := num(buf, 3, 8);");
        add(&mut lines, "                if dig(buf, 2) = 1 then");
        add(&mut lines, "                    nv := -nv;");
        add(&mut lines, "                end if;");
        add(&mut lines, format!("                {ambient} <= nv;"));
        add(&mut lines, "                wait for 1 us;");
    }
    add(&mut lines, "            elsif l'length >= 1 and l(1) = 'Q' then");
    add(&mut lines, "                exit;");
    add(&mut lines, "            end if;");
    add(&mut lines, "        end loop;");
    add(&mut lines, "        done <= true;");
    add(&mut lines, "        wait;");
    add(&mut lines, "    end process;");
    add(&mut lines, "end architecture;");

    Ok(LiveWrapper {
        vhdl: lines.join("\n") + "\n",
        entity: entity.name.clone(),
        inputs: inputs.iter().map(|p| p.name.clone()).collect(),
        int_inputs: int_inputs.iter().map(|p| p.name.clone()).collect(),
        outputs: outputs.iter().map(|p| p.name.clone()).collect(),
        widths: outputs.iter().map(|p| (p.name.clone(), p.width.unwrap_or(1).max(1) as usize)).collect(),
        models,
    })
}

/// Ports that must be driven by the wrapper (for tests).
pub fn drivable_ports(entity: &ElaboratedEntity) -> BTreeSet<String> {
    entity
        .ports
        .iter()
        .filter(|p| p.direction == PortDirection::In)
        .map(|p| p.name.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::BoardRegistry;
    use crate::board_map::map_board;
    use crate::elaboration::{elaborate, ElaborationOptions};
    use std::path::PathBuf;

    fn repo_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
    }

    fn board() -> BoardProfile {
        BoardRegistry::load(&repo_root()).unwrap().default_board().unwrap().clone()
    }

    fn wrapper_for(src: &str, generics: BTreeMap<String, i64>) -> LiveWrapper {
        let b = board();
        let entity = elaborate(&[("d.vhd".into(), src.into())], &ElaborationOptions { board: Some(b.clone()), ..Default::default() })
            .entities
            .remove(0);
        let map = map_board(&entity, None, &b, false);
        build_live_wrapper(
            &entity,
            &b,
            &map,
            &LiveWrapperOptions { generics, clock_period_ns: 20.0, clock_port: map.clock.clone(), ..Default::default() },
        )
        .unwrap()
    }

    const SRC: &str = r#"
library ieee; use ieee.std_logic_1164.all; use ieee.numeric_std.all;
entity demo is generic(NSEG: integer := 8);
  port(clk: in std_logic; key: in std_logic_vector(3 downto 0);
       seg: out std_logic_vector(NSEG-1 downto 0); dig: out std_logic_vector(3 downto 0));
end;
architecture rtl of demo is signal c: unsigned(17 downto 0) := (others => '0');
begin
  process(clk) begin if rising_edge(clk) then c <= c + 1; end if; end process;
  process(c) begin
    dig <= "1110"; seg <= (others => '0');
    if c(17 downto 16) = 0 then dig <= "1110";
    elsif c(17 downto 16) = 1 then dig <= "1101";
    elsif c(17 downto 16) = 2 then dig <= "1011";
    else dig <= "0111"; end if;
  end process;
end;
"#;

    #[test]
    fn wrapper_contains_eof_guard_and_time_split() {
        let w = wrapper_for(SRC, BTreeMap::new());
        assert!(w.vhdl.contains("exit when l'length = 0;"), "EOF-safe loop required");
        assert!(w.vhdl.contains("now / ONE_S"), "time split required");
        assert!(w.vhdl.contains("now mod ONE_S"));
        assert!(w.vhdl.contains("flush(output);"));
        assert!(w.vhdl.contains("N_DIG"));
        assert!(w.vhdl.contains("N_SEG"));
    }

    #[test]
    fn generic_override_reaches_constant_and_type() {
        let mut generics = BTreeMap::new();
        generics.insert("NSEG".to_owned(), 12);
        let w = wrapper_for(SRC, generics);
        assert!(w.vhdl.contains("constant NSEG : integer := 12;"), "constants: {}", w.vhdl.lines().filter(|l| l.contains("constant")).collect::<Vec<_>>().join(" | "));
        assert!(w.vhdl.contains("std_logic_vector(NSEG"), "type text must stay generic: {}", w.vhdl);
    }

    #[test]
    fn altpll_model_is_requested() {
        let b = board();
        let entity = elaborate(&[("d.vhd".into(), SRC.into())], &ElaborationOptions { board: Some(b.clone()), ..Default::default() })
            .entities
            .remove(0);
        let map = map_board(&entity, None, &b, false);
        let w = build_live_wrapper(
            &entity,
            &b,
            &map,
            &LiveWrapperOptions { clock_period_ns: 20.0, clock_port: map.clock.clone(), needs_altpll: true, ..Default::default() },
        )
        .unwrap();
        assert_eq!(w.models, vec!["altpll".to_owned()]);
        assert!(!w.vhdl.contains("u_model_altpll"), "must not double-instantiate altpll");
    }

    #[test]
    fn step_reset_is_per_frame_and_dig_edges_counts_once() {
        let w = wrapper_for(SRC, BTreeMap::new());
        // One increment per unrolled digit block (the fixture has 4 digits);
        // the old double-count had TWO inside each block.
        assert_eq!(
            w.vhdl.matches("dig_edges := dig_edges + 1;").count(),
            4,
            "dig_edges must increment exactly once per digit turn-on"
        );
        assert!(
            !w.vhdl.contains("if not prev_dig"),
            "the duplicate prev_dig-based increment must be gone"
        );
        let uart_src = r#"
library ieee; use ieee.std_logic_1164.all;
entity uart_demo is port (clk : in std_logic; UART_TXD : out std_logic); end;
architecture rtl of uart_demo is begin UART_TXD <= clk; end;
"#;
        let w = wrapper_for(uart_src, BTreeMap::new());
        assert!(
            w.vhdl.contains("utx_count := 0;"),
            "utx_count must reset at the start of every step"
        );
    }

    #[test]
    fn drivable_ports_are_inputs_only() {
        let b = board();
        let entity = elaborate(&[("d.vhd".into(), SRC.into())], &ElaborationOptions { board: Some(b), ..Default::default() })
            .entities
            .remove(0);
        let ports = drivable_ports(&entity);
        assert!(ports.contains("clk"));
        assert!(ports.contains("key"));
        assert!(!ports.contains("seg"));
    }
}
