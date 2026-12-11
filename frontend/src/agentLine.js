// agentLine.js — pure helpers for the editor's "--" line → terminal agent feature.
//
// A student writes a question or task after "---" (three dashes: still a
// VHDL comment, so the file keeps compiling), e.g.
//     count <= count + 1;  --- why does this never reach 9 on the board?
// and presses Ctrl+Alt+Enter (or the ✦ glyph). The text after "---" is sent
// as ONE line to the CLI agent running in the app's terminal (Claude Code,
// Codex, Gemini CLI, ...). The agent edits the file on disk — the workspace
// watcher brings those edits into the editor — and writes its answer to
// <project>/.cyclone-agent/answer-<id>.md, which the editor shows under the
// line. Ordinary "--" comments are never sent, and even a "---" line is sent
// only by an explicit trigger (never while typing).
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
    const task = s.slice(at).replace(/^-+/, "").trim();
    if (!task || /^[-=*#~_\s]+$/.test(task)) return null;
    return { code: s.slice(0, at).trimEnd(), task, column: at + 1 };
}

/** One-line, control-character-free text (a newline would submit early in a TUI). */
export function oneLine(text, max = 600) {
    const flat = String(text ?? "")
        .replace(/[\u0000-\u001f\u007f]+/g, " ")
        .replace(/\s+/g, " ")
        .trim();
    return flat.length > max ? `${flat.slice(0, max - 1)}…` : flat;
}

/** Short random id, safe for the backend's ^[A-Za-z0-9_-]{4,64}$ check. */
export function newTaskId(now = Date.now(), rand = Math.random) {
    const r = Math.floor(rand() * 0xffffff).toString(36).padStart(5, "0");
    return `t${now.toString(36)}${r}`.slice(0, 32);
}

/**
 * The single-line prompt typed into the agent. It names the file and line,
 * quotes the task and the code on that line, and asks for (1) in-place edits
 * of the file and (2) a short answer written to `answerPath`.
 */
export function buildAgentPrompt({ task, code = "", file, absPath, line, answerPath, topEntity = "" }) {
    const parts = [
        `[Cyclone IV Studio editor task] In ${absPath || file} line ${line}`
            + (topEntity ? ` (top-level entity ${topEntity})` : "")
            + `, the user wrote this request as a VHDL "---" comment: "${oneLine(task, 400)}".`,
        code ? `The code on that line is: ${oneLine(code, 200)}` : "",
        `If code changes are needed, edit ${absPath || file} directly and keep unrelated code unchanged;`
            + ` you may delete that "---" request comment once it is handled.`,
        `Then write a short plain-text answer (what you changed and why, or the explanation if nothing`
            + ` needed changing) to ${answerPath} - the editor shows that file to the user.`,
    ];
    return oneLine(parts.filter(Boolean).join(" "), 2000);
}

/**
 * True when the terminal is sitting at a plain shell prompt (no agent
 * running): PowerShell "PS C:\x>", cmd "C:\x>", bash "user@host:~$" / "$ ".
 * Only the last non-empty line of the mirror is inspected.
 */
export function looksLikeShellPrompt(mirrorText) {
    const lines = String(mirrorText ?? "").split(/\n/).map((l) => l.replace(/\s+$/, ""));
    let last = "";
    for (let i = lines.length - 1; i >= 0; i -= 1) {
        if (lines[i].trim()) { last = lines[i]; break; }
    }
    if (!last) return true; // nothing printed yet: a fresh shell
    return /^PS [^>]*>$/.test(last)          // PowerShell
        || /^[A-Za-z]:\\[^>]*>$/.test(last)  // cmd.exe
        || /^[^\s]*@[^\s]*:[^$#]*[$#]$/.test(last) // bash user@host:dir$
        || /^[$#]$/.test(last.trim());       // bare $ / #
}

// Text that agent TUIs keep on screen (status lines, banners, key hints).
const AGENT_SIGNATURES = [
    /\? for shortcuts/i, /esc to interrupt/i, /Welcome to Claude/i, /Claude Code/i,
    /accept edits on/i, /bypass permissions/i, /auto-accept/i,              // Claude Code
    /OpenAI Codex/i, /codex>/i, /\bctrl\s*\+?\s*c to quit\b/i,             // Codex CLI
    /Gemini CLI/i, /Using:? \d+ GEMINI\.md/i,                              // Gemini CLI
    /\baider v\d/i,                                                        // aider
];

/**
 * True when the terminal is showing an agent's TUI. Only the text AFTER the
 * last shell prompt counts, so an agent that already exited back to the
 * shell is not mistaken for a running one.
 */
export function looksLikeAgentTui(mirrorText) {
    const text = String(mirrorText ?? "");
    const lines = text.split(/\n/);
    let from = 0;
    for (let i = lines.length - 1; i >= 0; i -= 1) {
        const l = lines[i].replace(/\s+$/, "");
        if (/^PS [^>]*>/.test(l) || /^[A-Za-z]:\\[^>]*>$/.test(l)) { from = i + 1; break; }
    }
    const tail = lines.slice(from).join("\n");
    return AGENT_SIGNATURES.some((re) => re.test(tail));
}

/**
 * How to deliver a prompt: "type" it into a running agent, or "launch" the
 * agent with it. Launching is the default: typing a launch command into an
 * agent is still a readable request for it, whereas typing a raw prompt into
 * a shell would run it as a (failing) command.
 */
export function deliveryMode(mirrorText) {
    if (looksLikeShellPrompt(mirrorText)) return "launch";
    return looksLikeAgentTui(mirrorText) ? "type" : "launch";
}

/** Quote one argument for the given shell id ("powershell" | "cmd" | "gitbash"). */
export function quoteForShell(text, shellId = "powershell") {
    const s = oneLine(text, 4000);
    if (shellId === "cmd") {
        // cmd has no reliable escape for " inside "..."; % and ^ would expand.
        return `"${s.replace(/"/g, "'").replace(/%/g, " percent").replace(/\^/g, "")}"`;
    }
    // PowerShell and bash: single quotes are literal; double an embedded quote
    // (PowerShell) or close-escape-reopen it (bash).
    if (shellId === "gitbash" || shellId === "bash") return `'${s.replace(/'/g, "'\\''")}'`;
    return `'${s.replace(/'/g, "''")}'`;
}

/** Command that starts the agent with the prompt as its first message. */
export function buildLaunchCommand(agentCommand, prompt, shellId = "powershell") {
    const cmd = String(agentCommand || "claude").trim() || "claude";
    return `${cmd} ${quoteForShell(prompt, shellId)}`;
}

/**
 * Smallest single block that differs between two texts, by line:
 * `{ startLine, oldEndLine, newEndLine, text }` (1-based, inclusive end;
 * an end before start means "no lines" on that side). `text` is the
 * replacement for lines startLine..oldEndLine of the old text. Returns null
 * when the texts are equal.
 */
export function changedBlock(oldText, newText) {
    const a = String(oldText ?? "");
    const b = String(newText ?? "");
    if (a === b) return null;
    const al = a.split("\n");
    const bl = b.split("\n");
    let pre = 0;
    while (pre < al.length && pre < bl.length && al[pre] === bl[pre]) pre += 1;
    let suf = 0;
    while (suf < al.length - pre && suf < bl.length - pre
        && al[al.length - 1 - suf] === bl[bl.length - 1 - suf]) suf += 1;
    return {
        startLine: pre + 1,
        oldEndLine: al.length - suf,
        newEndLine: bl.length - suf,
        text: bl.slice(pre, bl.length - suf).join("\n"),
    };
}
