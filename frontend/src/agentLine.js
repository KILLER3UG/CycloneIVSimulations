// agentLine.js — pure helpers for the editor's quiet "---" line → agent feature.
//
// A student writes a request after "---" (three dashes: still a VHDL
// comment, so the file keeps compiling), e.g.
//     led <= count(25 downto 22);  --- LEDs are active-low here, fix it
// and presses Ctrl+Alt+Enter. The backend runs the CLI agent headless
// (`claude -p ...`) in the project folder; the agent edits the file on disk
// and the workspace watcher brings the edit into the editor. Ordinary "--"
// comments are never sent, and a "---" line is sent only by the shortcut or
// the context menu (never while typing).
//
// Everything here is DOM- and Monaco-free so it can be unit-tested.

/** Index of the "--" that starts a VHDL comment, ignoring "--" inside "strings". */
export function commentStart(line) {
    const s = String(line ?? "");
    let inString = false;
    for (let i = 0; i < s.length; i += 1) {
        const ch = s[i];
        if (ch === '"') {
            inString = !inString; // VHDL escapes a quote by doubling it: "" toggles twice
        } else if (!inString && ch === "-" && s[i + 1] === "-") {
            return i;
        }
    }
    return -1;
}

/** The marker that turns a comment into an agent request. */
export const TASK_MARKER = "---";

/**
 * Split a line into the code before the "---" marker and the task text after
 * it. Returns null when the line has no comment, when the comment is an
 * ordinary "--" comment (it must START with "---"), or when the text is empty
 * / only punctuation (a "-----" separator line is not a task).
 */
export function extractLineTask(line) {
    const s = String(line ?? "");
    const at = commentStart(s);
    if (at < 0 || !s.startsWith(TASK_MARKER, at)) return null;
    const rawRequest = s.slice(at).trim();
    const task = rawRequest.replace(/^-+/, "").trim();
    if (!task || /^[-=*#~_\s]+$/.test(task)) return null;
    return { code: s.slice(0, at).trimEnd(), task, column: at + 1, rawRequest };
}

/**
 * Find a "---" task in `lines` (array of line strings), preferring
 * `preferredLine` (1-based) first and otherwise picking the nearest "---"
 * line anywhere in the file. Returns `{ line, code, task, column, rawRequest }`
 * or null when no "---" task exists in the file.
 */
export function findLineTask(lines, preferredLine = 1) {
    const arr = Array.isArray(lines) ? lines : String(lines ?? "").replace(/\r\n?/g, "\n").split("\n");
    if (!arr.length) return null;
    const pref = Math.min(Math.max(1, Number(preferredLine) || 1), arr.length);
    const first = extractLineTask(arr[pref - 1]);
    if (first) return { line: pref, ...first };
    let best = null;
    let bestDist = Infinity;
    for (let i = 0; i < arr.length; i += 1) {
        const parsed = extractLineTask(arr[i]);
        if (!parsed) continue;
        const ln = i + 1;
        const dist = Math.abs(ln - pref);
        if (dist < bestDist) {
            bestDist = dist;
            best = { line: ln, ...parsed };
        }
    }
    return best;
}

/** One-line, control-character-free text (a newline would submit early in a TUI). */
export function oneLine(text, max = 600) {
    const flat = String(text ?? "")
        .replace(/[\u0000-\u001f\u007f]+/g, " ")
        .replace(/\s+/g, " ")
        .trim();
    return flat.length > max ? `${flat.slice(0, max - 1)}…` : flat;
}

/**
 * 1-based column where a "---" request marker starts on `line`, or -1. Exactly
 * three dashes start a request, so a "----------" separator stays visible;
 * the marker alone counts too, so the text fades as soon as "---" is typed.
 */
export function agentMarkerColumn(line) {
    const s = String(line ?? "");
    const at = commentStart(s);
    if (at < 0 || !s.startsWith(TASK_MARKER, at) || s[at + TASK_MARKER.length] === "-") return -1;
    return at + 1;
}

/** "led1=PIN_87; KEY1=PIN_88; ..." from /api/pins/table rows. */
export function formatPinTable(pins) {
    return (Array.isArray(pins) ? pins : [])
        .filter((p) => p && p.pin)
        .map((p) => `${oneLine(p.label || p.role || "?", 40)}=${p.pin}`)
        .join("; ");
}

/**
 * The prompt for the headless agent run. It names the file and line, quotes
 * the request and the code on that line, gives the board's pin table, and
 * says how to edit (code first; the .qsf kept in step with the ports).
 */
export function buildQuietPrompt({ task, code = "", file, absPath, line, topEntity = "", pins = [], boardName = "" }) {
    const target = absPath || file;
    const where = `${target}` + (line ? ` (request written at line ${line})` : "") + (topEntity ? ` (top-level entity ${topEntity})` : "");
    const table = formatPinTable(pins);
    // Rules for the headless agent: it runs on a copy of the whole project
    // with edits auto-accepted and no shell, and its text output is never
    // shown, so the result must be written directly into the project files.
    const rules = [
        `Read the entire file ${target} (and any other project files in the current folder if relevant) before editing.`,
        `This request applies to the whole file ${target}, no matter which line the "---" comment was placed on: you may freely edit, refactor, or rewrite any part of ${target} (entity, ports, generics, signals, architecture, processes, etc.) and edit or create other project files when the task needs it.`,
        `The request often describes behavior on the app's simulated 3D devboard (LEDs, 7-segment, buzzer, keys): make sure the whole design in ${target} behaves correctly on the board.`,
        !boardName || /easyfpga|rz/i.test(boardName)
            ? `Board: RZ-EasyFPGA A2.2 (Cyclone IV EP4CE6E22C8, 50 MHz clock, see FPGA_CLK in the pin table); LEDs, keys, RESET, DIP switches, 7-segment segments and digit selects and the buzzer are active-low.`
            : `Board: ${oneLine(boardName, 80)}.`,
        `Pins: every top-level port must be assigned in the project's .qsf ("set_location_assignment PIN_<number> -to port", vector bits as "name[i]", plus "set_instance_assignment -name IO_STANDARD \"3.3-V LVTTL\" -to port"). If you add, rename or remove ports, update the .qsf to match: one pin per port bit, never reuse a pin, and keep pins the user already set unless they are wrong for the port's function.`,
        table ? `Board pin table: ${table}.` : "",
        `Keep all edited files valid VHDL/Verilog with no "---" request comments left behind. Do not ask questions and do not explain: nobody reads your reply, only the edited files.`,
    ];
    const parts = [
        `[Cyclone IV Studio editor request] For ${where} (paths are relative to the current folder), the user's request is: "${oneLine(task, 400)}".`,
        code ? `The code on line ${line} next to the request was: ${oneLine(code, 200)} (note: you may edit anywhere in the whole file, not only that line).` : "",
        ...rules,
    ];
    return oneLine(parts.filter(Boolean).join(" "), 6000);
}

/** Text with CRLF / CR line endings turned into LF. */
export function normEol(text) {
    return String(text ?? "").replace(/\r\n?/g, "\n");
}

/** Lines added / removed between two texts (common leading and trailing lines ignored). */
export function lineDelta(before, after) {
    const a = normEol(before).split("\n");
    const b = normEol(after).split("\n");
    let pre = 0;
    while (pre < a.length && pre < b.length && a[pre] === b[pre]) pre += 1;
    let suf = 0;
    while (suf < a.length - pre && suf < b.length - pre && a[a.length - 1 - suf] === b[b.length - 1 - suf]) suf += 1;
    return { added: b.length - pre - suf, removed: a.length - pre - suf };
}
