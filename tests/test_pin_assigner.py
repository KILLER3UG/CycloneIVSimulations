"""Smart pin assigner: roles come from what the code does, not port names."""

from pathlib import Path

from fastapi.testclient import TestClient

from backend import device
from backend.agent_bridge import GUIDE_MARK, ensure_agent_guide
from backend.pin_assigner import apply_to_qsf, auto_assign, read_qsf_assignments
from backend.server import app

ROOT = Path(__file__).resolve().parent.parent

# Deliberately meaningless names: every role must come from behaviour.
WEIRD_VHDL = """
library ieee; use ieee.std_logic_1164.all; use ieee.numeric_std.all;
entity thing is port (
  osc   : in  std_logic;
  nr    : in  std_logic;
  p, q  : in  std_logic;
  out_a : out std_logic;
  noise : out std_logic;
  pat   : out std_logic_vector(6 downto 0);
  which : out std_logic_vector(3 downto 0)
); end thing;
architecture rtl of thing is
  constant HALF : integer := 25_000;
  constant SLOW : integer := 12_500_000;
  signal c1 : integer range 0 to HALF := 0;
  signal c2 : integer range 0 to SLOW := 0;
  signal w, blink : std_logic := '0';
  signal scan : unsigned(1 downto 0) := (others => '0');
begin
  process(osc, nr) begin
    if nr = '0' then
      c1 <= 0; w <= '0';
    elsif rising_edge(osc) then
      if c1 = HALF - 1 then c1 <= 0; w <= not w; else c1 <= c1 + 1; end if;
    end if;
  end process;
  process(osc) begin
    if rising_edge(osc) then
      if c2 = SLOW then c2 <= 0; blink <= not blink; scan <= scan + 1; else c2 <= c2 + 1; end if;
    end if;
  end process;
  out_a <= blink;
  noise <= w and not p;
  with scan select which <= "1110" when "00", "1101" when "01", "1011" when "10", "0111" when others;
  process(scan) begin
    case scan is
      when "00" => pat <= "1000000";
      when "01" => pat <= "1111001";
      when "10" => pat <= "0100100";
      when others => pat <= "0110000";
    end case;
  end process;
end rtl;
"""

WEIRD_VERILOG = """
module top2(input wire ck, input wire rn, input wire [1:0] sw, output reg piezo, output reg [3:0] lamp);
  localparam DIV = 28409;
  reg [15:0] cnt;
  always @(posedge ck or negedge rn) begin
    if (!rn) begin cnt <= 0; piezo <= 1'b0; end
    else if (cnt == DIV) begin cnt <= 0; piezo <= ~piezo; end
    else cnt <= cnt + 1;
  end
  always @(posedge ck) lamp <= {sw, sw};
endmodule
"""


def _roles(result):
    return {p["port"]: p["role"] for p in result["ports"]}


def test_roles_inferred_from_behaviour_not_names():
    r = auto_assign([("thing.vhd", WEIRD_VHDL)], device.BOARD)
    assert r["ok"] and r["top"] == "thing"
    roles = _roles(r)
    assert roles["osc"] == "clock"
    assert roles["nr"] == "reset"
    assert roles["noise"] == "buzzer"  # 50 MHz / (2*25000) = 1 kHz tone
    assert roles["out_a"] == "led"     # ~2 Hz blink
    assert roles["pat"] == "segment"
    assert roles["which"] == "digit"
    assert roles["p"] == roles["q"] == "button"
    a = r["assignments"]
    assert a["osc"] == "PIN_23" and a["nr"] == "PIN_25" and a["noise"] == "PIN_110"
    assert [a[f"pat[{i}]"] for i in range(7)] == device.BOARD["displays"]["pins"]["SEG"][:7]
    assert [a[f"which[{i}]"] for i in range(4)] == device.BOARD["displays"]["pins"]["DIG"]
    assert len(set(a.values())) == len(a), "a pin must never be used twice"
    assert set(r["needsReview"]) == {"p", "q"}


def test_verilog_roles():
    r = auto_assign([("top2.v", WEIRD_VERILOG)], device.BOARD)
    roles = _roles(r)
    assert roles["ck"] == "clock" and roles["rn"] == "reset" and roles["piezo"] == "buzzer"
    assert r["assignments"]["piezo"] == "PIN_110"


def test_instructor_table_examples():
    """Bundled examples land on the instructor's RZ-EasyFPGA pin numbers."""
    src = (ROOT / "examples" / "buzzb.vhd").read_text(encoding="utf-8")
    r = auto_assign([("buzzb.vhd", src)], device.BOARD)
    a = r["assignments"]
    assert a["clk"] == "PIN_23" and a["buzzerb"] == "PIN_110"
    assert [a[f"btn{i}"] for i in range(1, 5)] == ["PIN_88", "PIN_89", "PIN_90", "PIN_91"]
    assert _roles(r)["btn1"] == "button"  # a tone key, not a reset


def test_only_missing_keeps_user_pins():
    src = (ROOT / "examples" / "sevseg_keys.vhd").read_text(encoding="utf-8")
    r = auto_assign([("s.vhd", src)], device.BOARD, existing={"s1": "PIN_91"})
    assert r["assignments"]["s1"] == "PIN_91"
    assert "PIN_91" not in [v for k, v in r["assignments"].items() if k != "s1"]


def test_qsf_merge_preserves_user_lines(tmp_path):
    qsf = tmp_path / "thing.qsf"
    qsf.write_text(
        "set_global_assignment -name TOP_LEVEL_ENTITY thing\n"
        "set_location_assignment PIN_1 -to osc\n"
        "set_global_assignment -name LAST_QUARTUS_VERSION 18.1\n",
        encoding="utf-8",
    )
    r = auto_assign([("thing.vhd", WEIRD_VHDL)], device.BOARD)
    out = apply_to_qsf(tmp_path, "thing", r["assignments"])
    text = out.read_text(encoding="utf-8")
    assert out == qsf
    assert "LAST_QUARTUS_VERSION 18.1" in text
    assert "PIN_1 -to osc" not in text
    assert read_qsf_assignments(tmp_path, "thing") == r["assignments"]
    # Idempotent: a second run does not duplicate lines.
    apply_to_qsf(tmp_path, "thing", r["assignments"])
    assert out.read_text(encoding="utf-8").count("-to osc") == 2  # location + IO standard


def test_endpoint_writes_qsf_for_agents(tmp_path):
    (tmp_path / "thing.vhd").write_text(WEIRD_VHDL, encoding="utf-8")
    client = TestClient(app)
    res = client.post("/api/pins/auto-assign", json={"dir": str(tmp_path)})
    assert res.status_code == 200
    body = res.json()
    assert body["ok"] and body["qsf"].endswith("thing.qsf")
    assert "osc" in body["report"]
    assert read_qsf_assignments(tmp_path, "thing")["noise"] == "PIN_110"
    # Dry run from the UI (files, no write) leaves the folder alone.
    other = tmp_path / "dry"
    other.mkdir()
    res = client.post("/api/pins/auto-assign", json={"files": [{"name": "t.vhd", "content": WEIRD_VHDL}]})
    assert res.status_code == 200 and "qsf" not in res.json()
    assert client.get("/api/pins/table").json()["pins"]


def test_agent_guide_created_but_user_files_untouched(tmp_path):
    assert ensure_agent_guide(tmp_path, device.BOARD)
    agents = (tmp_path / "AGENTS.md").read_text(encoding="utf-8")
    assert agents.startswith(GUIDE_MARK)
    assert "/api/pins/auto-assign" in agents and "PIN_110" in agents
    assert "@AGENTS.md" in (tmp_path / "CLAUDE.md").read_text(encoding="utf-8")

    own = tmp_path / "own"
    own.mkdir()
    (own / "AGENTS.md").write_text("my notes", encoding="utf-8")
    ensure_agent_guide(own, device.BOARD)
    assert (own / "AGENTS.md").read_text(encoding="utf-8") == "my notes"
