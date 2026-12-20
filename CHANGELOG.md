# Changelog

All notable changes to **Cyclone IV Studio** are documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.1.12] - 2026-12-20

### Changed
- **Lower `---` ghost-comment opacity**: reduced off-cursor `---` request text opacity in the editor from `0.13` to `0.03` (light) / `0.035` (dark) so request lines stay barely perceptible until edited.

## [0.1.11] - 2026-12-20

### Added
- **In-process native Rust backend (`cyclone-server`)**: the Tauri desktop app now hosts `cyclone-server` natively in-process instead of bundling a frozen Python sidecar, alongside a smart HDL pin auto-assigner and a project Home page.
- **Board-reality design-rule checks (DRC)**: catches hardware-level issues for practicum designs (active-low polarity mismatches, clock/reset issues, and board wiring pitfalls) directly in the Problems pane.
- **Quiet `---` headless editor requests**: writing a `---` comment anywhere in a file and pressing `Ctrl+Alt+Enter` immediately deletes the `---` marker from the editor, sends the full file and project context to the configured CLI agent (`claude`, `codex`, or `gemini`) with whole-file edit permissions, and silently applies the returned edits in place as a single `Ctrl+Z` undo step (with automatic pin assignment for any new ports).

## [0.1.10] - 2026-12-03

### Added
- **Pin Planner gate for the 3D Devboard**: like a real Quartus Prime → FPGA flow, the board stays locked (overlay, disabled simulation controls) until every port has a valid, conflict-free pin. One-click **Auto-Assign Defaults**, **Import .qsf** and **Open Pin Planner** actions unlock it.

### Changed
- **Lower CPU use while simulating**: the 3D board redraws only when the live image actually changes (LEDs, 7-segment, buzzer ring, LCD), so a steady design idles at 0 fps instead of a constant 60 fps; WebGL now requests the high-performance GPU.
- **Cheaper live sync with AI agents and external editors**: the workspace watcher polls a stat-only fingerprint and reads + hashes sources only after a file actually changes (previously every source was re-read every 0.4 s).
- **Steadier live buzzer**: tone is accumulated across short low-latency frames, so low tones no longer stutter or drop out.

### Fixed
- Quartus **Tasks** pane during Simulate: Analysis & Synthesis and Timing Analysis no longer spin forever, the Compile Design row shows the total time, and the status bar ends on "Full Compilation was successful · 100%".
- Notifications moved to the bottom-right so they no longer cover the 3D Devboard dock title bar and its close button.

## [0.1.9] - 2026-12-01

### Added
- **Behavioral HY57V641620 SDRAM model** (CAS 2/3, burst 1–8, DQM byte masks, 64 ms refresh decay), auto-attached in both batch and live simulation.
- **Live 7-segment scan rate, flicker and unblanked ghosting** telemetry, and active-region live VGA sampling.
- **Live waveform streaming**, Deeds-style clock heartbeat, sustained 3D `RESET` hold, and direct 3D key clicks without camera drag.
- Clockless combinational live mode, QSF Pin Planner honoring in live mode, auto `-fsynopsys` for legacy `std_logic_unsigned/arith` designs, and generic-expression vector widths.

### Changed
- **RZ-EasyFPGA A2.2 physical accuracy**: active-low LED/KEY/DIP/7-seg/buzzer polarity, 50 MHz default clock, correct 136×106 mm board, header silkscreen, and removed fake capacitors.
- **Near-zero input latency**: adaptive GHDL frame budget with an urgent input probe, event-driven pace loop, and 60 fps demand-driven 3D I/O updates (no more 100 ms polling); optional millisecond switch bounce.

### Fixed
- Uppercase `STD_LOGIC_VECTOR` parsing, `WIDTH - 1 downto 0` ranges, and Quartus `DEVICE AUTO` QSF handling.

## [0.1.8] - 2026-11-24

### Added
- **Dynamic Terminal Working Directory Sync**: The embedded ConPTY terminal automatically `cd`s to the active editor file's directory (including nested subfolders) when selecting files, opening folders/files, or switching examples so CLI agents can edit files directly in place, and falls back to the user's Home directory when no file is open.
- **Native Windows File Explorer Dialogs**: Added `rfd`-backed native dialogs for `Open...` (files), `Open Project...` (folder), `New Project Wizard...`, `Save As...`, and Settings `Browse...`.

### Changed
- **Quartus Prime Light UI & Removable Pin Planner**: Light native Windows window theme, single-row Quartus document tab strip (`buzzb.vhd` | closeable `Compilation Report` | closeable `Pin Planner` opened from `#tb-pin-planner`), Quartus `Project Navigator` hierarchy + 3-column `Task | Time` grid, exact `Flow Summary` Compilation Report, and full `File` menu without `.sdc` clutter or bottom-middle Pin Planner toasts.

### Fixed
- **In-App Updater Version & Progress**: Resolved `@tauri-apps/api/app` `getVersion()` cleanly so the updater dialog displays the real `v0.1.x` version instead of `vundefined` and handles download/install progress events reliably.

## [0.1.7] - 2026-11-24

### Added
- **Quartus Prime Standard Edition Light UI**: Replicated the Quartus layout, menus (`File`..`Help`), colored toolbar, Project Navigator (`Cyclone IV E: EP4CE6E22C8`), Tasks tree with live step spinners and green checkmarks, `Compilation Report` tab, case-insensitive Quartus VHDL/Verilog/QSF syntax highlighting, collapsible 3D Devboard right sidebar, left-rail icon controls for Terminal/Waveform/Serial-VGA-LCD alongside `System`/`Processing` bottom tabs, and status bar progress/elapsed timer.
- **Real Quartus CLI & ModelSim Netlist Flow**: Added Settings dialog with Quartus/ModelSim path auto-detection and validation, real `quartus_map`/`quartus_fit`/`quartus_asm`/`quartus_sta`/`quartus_eda` compilation generating `.qpf`/`.qsf`/`.vho`/`.sdo`, streaming clickable Messages rows, Stop cancellation, `Open in Quartus`, and ModelSim `.vho` simulation (`vlib`/`vcom`/`vsim`).
- **Multi-Tab White ConPTY Terminal**: Real PTY terminal (`xterm.js` + Rust `portable-pty` over Tauri IPC, with network terminal endpoints disabled in desktop mode) starting in the user's default profile (`%USERPROFILE%`/`$HOME`), inheriting PATH + configured Quartus/ModelSim/GHDL paths, supporting PowerShell/cmd/Git Bash switching and `cd Project`.
- **Two-Way Disk Workspace Sync**: Added `/api/workspace/*` and WebSocket `workspace_watch` + `File > Open Folder / Workspace...` so external editors and CLI coding agents (Claude Code, Codex CLI, etc.) editing files on disk live-update Monaco editor tabs, Project Navigator, and Pin Planner.

### Fixed
- Resolved VCD parser multi-directive header & inline token issues, QSF parser Tcl braced/continuation handling, and VHDL testbench generator generic vector widths, uppercase std_logic literals, and character generic literals uncovered by the `fpga-lab` test suite.
- Preserved SP1 buzzer pulse ring visual driving in live mode, dock splitter delta drag sizing, `#sidebar-host` Pin Planner relocation, and zero-HTTP live input delivery.

## [0.1.3] - 2026-11-20

### Fixed
- `updater-e2e.mjs` reconnects to WebView2 CDP after the relaunch kills the previous debug session, so the auto-relaunch is asserted reliably.

## [0.1.2] - 2026-11-20

### Fixed
- **Auto-relaunch after update**: the updater-driven (silent) NSIS install closes the running app, so the in-app `relaunch()` never fired and the app stayed closed. A `POSTINSTALL` hook now relaunches the freshly installed build, and `PREINSTALL` also stops the app executable itself.

## [0.1.1] - 2026-11-20

### Added
- **Desktop auto-update**: the toolbar gained a **Check for updates** button. The installed app queries this repository's GitHub releases (`latest.json`), downloads the minisign-signed installer with a live progress bar, installs it and relaunches. Release builds are signed (`createUpdaterArtifacts` + `TAURI_SIGNING_PRIVATE_KEY` secret) and every release ships an updater manifest (`latest.json`).
- `frontend/scripts/updater-e2e.mjs` drives the full update flow against the installed app via CDP.

### Fixed
- Interactive **terminal bridge** could hang forever: the pipe-backed `cmd.exe` fallback read the pipe with `BufferedReader.read(4096)` (blocks until the buffer fills), and `winpty` was not declared in `requirements.txt`, so CI never exercised the ConPTY path. The fallback now uses `read1()`, the PTY spawn is bounded (15 s) and runs off the event loop, and test WebSocket reads are hard-bounded.
- Multi-board audit fixes: cancelled GHDL runs return a clean "Simulation cancelled" instead of raising `AttributeError`; I²C device models are skipped on boards without them instead of crashing; the QSF validator follows the selected board (package pin range, BGA ball names, fitted devices); imported boards get real Cyclone IV E resource figures; switch aliases resolve per board; plus smaller pin-resolution, classifier, strictPins and cache fixes.

## [0.1.0] - 2026-11-16

### Added
- **Interactive 3D RZ-EasyFPGA A2.2 Board Simulator**: Three.js hardware model featuring EP4CE6E22C8N / EP4CE10E22C8N FPGA packages, 4 active-low red LEDs, 4 momentary active-low push keys (`KEY1`–`KEY4`) pulled up via 10 kΩ resistors sharing nets with 4 latching DIP switches, 4-digit common-anode red 7-segment display with persistence-of-vision multiplexing, piezo buzzer, and expandable board inspection overlay.
- **Quartus-Style IDE & Project Manager**:
  - Multi-file VHDL-2008 and Verilog-2001 project tree and editor tabs (`+ Add file` `.vhd`, `.v`), inline rename, confirmation-free file delete with Undo toast, top-level entity pinning (`Set as Top-Level`), automatic transitive dependency resolution, ignored-file reporting, and empty-project state.
  - Single unified **Compile** button that compiles, validates pin assignments, programs the virtual JTAG board, and runs GHDL simulation while preserving previous board state when compilation fails.
  - Scrollable Quartus-style **Messages** panel with severity filters (`All` / `Err` / `Warn` / `Info`), summary metrics, and click-to-jump `file:line` navigation.
  - Collapsible left and right sidebars with persistent rail toggles, keyboard shortcuts (`Ctrl+B`, `Ctrl+\`, `Ctrl+Enter`), and reload state preservation.
- **Editable Pin Planner & QSF Support**:
  - Per-bit expansion for bus ports (`led[3..0]`), valid EQFP-144 pin catalog dropdown with connected board peripheral labels, custom pin entry, I/O standard selection, optional `Apply board defaults` helper, and `.qsf` import/export round-trip persisted in `localStorage`.
  - Pre-compile validation matching Quartus rules: warnings for unassigned ports (no-op on hardware) and errors for duplicate pin assignments, nonexistent pins, and direction conflicts.
- **Waveform & Peripheral Inspectors**: Interactive VCD waveform viewer with zoom/pan/cursor/probes plus live decoded UART, VGA, character LCD, buzzer, and I2C EEPROM/temperature sensor analyzers.
- **Windows Desktop Distribution**: Standalone PyInstaller + GHDL backend sidecar managed by a native Tauri v2 shell, Windows NSIS/MSI installer (`v0.1.0`), per-user storage in `%APPDATA%\CycloneIVStudio`, `THIRD_PARTY_LICENSES.md`, and draft GitHub Release CI workflow.
