-- Behavioral VHDL-2008 model of the Hynix HY57V641620 64-Mbit SDRAM
-- fitted on the RZ-EasyFPGA A2.2 (4 banks x 4096 rows x 256 cols x 16 bits).
--
-- Models a compact backing array per bank (64 rows x 256 cols x 16 bits,
-- folded by row mod 64 for fast simulation RAM footprint) while faithfully
-- implementing:
--   * Mode Register Set (CAS latency 2 or 3, burst length 1/2/4/8)
--   * Bank ACTIVATE (row latch), PRECHARGE (single bank / all banks)
--   * READ (CAS latency pipeline + burst) & WRITE (with LDQM/UDQM byte masks)
--   * AUTO REFRESH with 64 ms refresh-decay tracking per bank
--   * CKE clock enable & high-Z bus release when idle/reading masked

library ieee;
use ieee.std_logic_1164.all;
use ieee.numeric_std.all;

entity hy57v641620 is
    generic (
        REFRESH_LIMIT : time := 64 ms
    );
    port (
        clk  : in    std_logic;
        cke  : in    std_logic := '1';
        cs_n : in    std_logic;
        ras_n: in    std_logic;
        cas_n: in    std_logic;
        we_n : in    std_logic;
        ba   : in    std_logic_vector(1 downto 0);
        addr : in    std_logic_vector(11 downto 0);
        ldqm : in    std_logic := '0';
        udqm : in    std_logic := '0';
        dq   : inout std_logic_vector(15 downto 0)
    );
end entity hy57v641620;

architecture beh of hy57v641620 is
    constant SIM_ROWS : integer := 64;
    constant SIM_COLS : integer := 256;
    type word_arr_t is array (0 to 4 * SIM_ROWS * SIM_COLS - 1) of std_logic_vector(15 downto 0);
    type int4_t     is array (0 to 3) of integer;
    type bool4_t    is array (0 to 3) of boolean;
    type time4_t    is array (0 to 3) of time;
    type pipe_val_t is array (0 to 3) of std_logic_vector(15 downto 0);
    type pipe_en_t  is array (0 to 3) of boolean;

    signal dq_out : std_logic_vector(15 downto 0) := (others => 'Z');
begin
    dq <= dq_out;

    process (clk)
        variable mem          : word_arr_t := (others => (others => '0'));
        variable row_open     : bool4_t := (others => false);
        variable active_row   : int4_t  := (others => 0);
        variable last_refresh : time4_t := (others => 0 ns);
        variable cas_lat      : integer := 2;
        variable burst_len    : integer := 1;
        variable rd_pipe_val  : pipe_val_t := (others => (others => 'Z'));
        variable rd_pipe_en   : pipe_en_t  := (others => false);
        variable rd_rem       : integer := 0;
        variable rd_bank      : integer := 0;
        variable rd_row       : integer := 0;
        variable rd_col       : integer := 0;
        variable cmd          : std_logic_vector(3 downto 0);
        variable b            : integer;
        variable col          : integer;
        variable cell_idx     : integer;
        variable word         : std_logic_vector(15 downto 0);
        variable dqm_prev_l   : std_logic := '0';
        variable dqm_prev_u   : std_logic := '0';
    begin
        if rising_edge(clk) then
            if to_x01(cke) = '1' then
                -- Advance read CAS-latency pipeline
                if rd_pipe_en(0) then
                    word := rd_pipe_val(0);
                    if dqm_prev_l = '1' then
                        word(7 downto 0) := (others => 'Z');
                    end if;
                    if dqm_prev_u = '1' then
                        word(15 downto 8) := (others => 'Z');
                    end if;
                    dq_out <= word;
                else
                    dq_out <= (others => 'Z');
                end if;
                for i in 0 to 2 loop
                    rd_pipe_val(i) := rd_pipe_val(i + 1);
                    rd_pipe_en(i)  := rd_pipe_en(i + 1);
                end loop;
                rd_pipe_val(3) := (others => 'Z');
                rd_pipe_en(3)  := false;

                -- Continue active read burst if any
                if rd_rem > 0 then
                    cell_idx := (rd_bank * SIM_ROWS + (rd_row mod SIM_ROWS)) * SIM_COLS + (rd_col mod SIM_COLS);
                    if (now - last_refresh(rd_bank)) > REFRESH_LIMIT and last_refresh(rd_bank) > 0 ns then
                        rd_pipe_val(cas_lat - 1) := (others => 'X');
                    else
                        rd_pipe_val(cas_lat - 1) := mem(cell_idx);
                    end if;
                    rd_pipe_en(cas_lat - 1) := true;
                    rd_col := (rd_col + 1) mod SIM_COLS;
                    rd_rem := rd_rem - 1;
                end if;

                dqm_prev_l := to_x01(ldqm);
                dqm_prev_u := to_x01(udqm);

                -- Decode SDRAM command: CS_N, RAS_N, CAS_N, WE_N
                cmd := to_x01(cs_n) & to_x01(ras_n) & to_x01(cas_n) & to_x01(we_n);
                if to_x01(ba(0)) /= 'X' and to_x01(ba(1)) /= 'X' then
                    b := to_integer(unsigned(to_x01(ba)));
                else
                    b := 0;
                end if;

                case cmd is
                    when "0000" => -- LOAD MODE REGISTER
                        case to_x01(addr(6 downto 4)) is
                            when "011"  => cas_lat := 3;
                            when others => cas_lat := 2;
                        end case;
                        case to_x01(addr(2 downto 0)) is
                            when "001"  => burst_len := 2;
                            when "010"  => burst_len := 4;
                            when "011"  => burst_len := 8;
                            when others => burst_len := 1;
                        end case;

                    when "0001" => -- AUTO REFRESH
                        for bi in 0 to 3 loop
                            last_refresh(bi) := now;
                        end loop;

                    when "0010" => -- PRECHARGE
                        if to_x01(addr(10)) = '1' then
                            row_open := (others => false);
                        else
                            row_open(b) := false;
                        end if;

                    when "0011" => -- ACTIVATE
                        row_open(b)   := true;
                        active_row(b) := to_integer(unsigned(to_x01(addr)));
                        if last_refresh(b) = 0 ns then
                            last_refresh(b) := now;
                        end if;

                    when "0100" => -- WRITE
                        rd_rem := 0;
                        if row_open(b) then
                            col := to_integer(unsigned(to_x01(addr(7 downto 0))));
                            cell_idx := (b * SIM_ROWS + (active_row(b) mod SIM_ROWS)) * SIM_COLS + (col mod SIM_COLS);
                            word := mem(cell_idx);
                            if to_x01(ldqm) = '0' then
                                word(7 downto 0) := dq(7 downto 0);
                            end if;
                            if to_x01(udqm) = '0' then
                                word(15 downto 8) := dq(15 downto 8);
                            end if;
                            mem(cell_idx) := word;
                            if to_x01(addr(10)) = '1' then
                                row_open(b) := false; -- auto-precharge
                            end if;
                        end if;

                    when "0101" => -- READ
                        if row_open(b) then
                            col := to_integer(unsigned(to_x01(addr(7 downto 0))));
                            cell_idx := (b * SIM_ROWS + (active_row(b) mod SIM_ROWS)) * SIM_COLS + (col mod SIM_COLS);
                            if (now - last_refresh(b)) > REFRESH_LIMIT and last_refresh(b) > 0 ns then
                                rd_pipe_val(cas_lat - 1) := (others => 'X');
                            else
                                rd_pipe_val(cas_lat - 1) := mem(cell_idx);
                            end if;
                            rd_pipe_en(cas_lat - 1) := true;
                            rd_bank := b;
                            rd_row  := active_row(b);
                            rd_col  := (col + 1) mod SIM_COLS;
                            rd_rem  := burst_len - 1;
                            if to_x01(addr(10)) = '1' then
                                row_open(b) := false; -- auto-precharge
                            end if;
                        end if;

                    when others =>
                        null;
                end case;
            end if;
        end if;
    end process;
end architecture beh;
