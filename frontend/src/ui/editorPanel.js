// editorPanel.js — Quartus-style right sidebar:
// Project/file list (+ Add .vhd/.v, Set as Top-Level, Delete with Undo toast),
// Top-level indicator + Device selector, Monaco editor with tabs & empty state,
// single Compile button, and clickable Messages panel with compile summary.

import * as monaco from "monaco-editor";
import EditorWorker from "../monaco-editor.worker.js?worker";
import JSZip from "jszip";
import { icon } from "./icons.js";
import { registerLanguages, languageForFile } from "./grammars.js";
import { dialog, toast } from "./toast.js";
import { parseEntitiesWithPorts } from "../pinPlanner.js";
import { extractLineTask } from "../agentLine.js";
import { applyMinimalEdit, createAgentLineUi, toModelEol } from "./agentLineUi.js";

self.MonacoEnvironment = { getWorker: () => new EditorWorker() };
registerLanguages(monaco);

const ALLOWED = [".vhd", ".vhdl", ".v", ".sv", ".qsf", ".qpf", ".mif", ".hex"];
const DEVICES = [
    { key: "ep4ce6", label: "EP4CE6E22C8N" },
    { key: "ep4ce10", label: "EP4CE10E22C8N" },
];
const BOARD_MODELS = new Set(["at24c08", "hd44780", "ir_nec", "lm75", "ps2_keyboard"]);
const VERILOG_BUILTIN = new Set([
    "if", "else", "case", "casex", "casez", "for", "while", "repeat", "forever",
    "always", "initial", "assign", "module", "endmodule", "function", "task",
    "begin", "end", "and", "or", "nand", "nor", "xor", "xnor", "buf", "not",
    "bufif0", "bufif1", "notif0", "notif1", "pulldown", "pullup", "posedge", "negedge",
]);

function escHtml(s) {
    return String(s ?? "").replace(/[&<>"']/g, (ch) => (
        { "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[ch]
    ));
}

function stripCommentsKeepLines(code, fileName) {
    if (/\.(v|sv)$/i.test(fileName || "")) {
        return String(code || "")
            .replace(/\/\*[\s\S]*?\*\//g, (m) => "\n".repeat((m.match(/\n/g) || []).length))
            .replace(/\/\/.*/g, "");
    }
    return String(code || "").replace(/--.*/g, "");
}

function lineAtOffset(text, idx) {
    return (text.slice(0, idx).match(/\n/g) || []).length + 1;
}

function vhdlSkeleton(entityName) {
    return [
        "library IEEE;",
        "use IEEE.STD_LOGIC_1164.ALL;",
        "use IEEE.NUMERIC_STD.ALL;",
        "",
        `entity ${entityName} is`,
        "    port (",
        "        clk : in  std_logic;",
        "        led : out std_logic_vector(3 downto 0)",
        "    );",
        `end entity ${entityName};`,
        "",
        `architecture rtl of ${entityName} is`,
        "begin",
        '    led <= (others => \'1\');',
        "end architecture rtl;",
        "",
    ].join("\n");
}

function verilogSkeleton(moduleName) {
    return [
        `module ${moduleName} (`,
        "    input  wire       clk,",
        "    output wire [3:0] led",
        ");",
        "    assign led = 4'b1111;",
        "endmodule",
        "",
    ].join("\n");
}

export function createEditorPanel(root, h) {
    root.classList.add("editor-panel");
    root.innerHTML = `
        <div class="ep-resizer" aria-hidden="true" title="Drag to resize"></div>
        <div class="ep-tabs-wrap">
            <div class="ep-tabs" id="ep-tabs" role="tablist"></div>
            <span class="ep-head-actions">
                <button type="button" class="ep-mod-btn" data-act="add-vhd" title="Add new VHDL file (.vhd)">+ .vhd</button>
                <button type="button" class="ep-mod-btn ep-mod-v" data-act="add-v" title="Add new Verilog file (.v)">+ .v</button>
                <button class="icon-btn" data-act="upload" title="Open / Upload files (.vhd .v .sv .qsf .mif .hex)">${icon("qOpen")}</button>
                <button class="icon-btn" data-act="rename" title="Rename active file">${icon("pencil")}</button>
                <button class="icon-btn" data-act="delete" title="Delete active file">${icon("trash")}</button>
                <button class="icon-btn" data-act="zip" title="Download project as zip">${icon("zip")}</button>
                <select id="ep-device" class="ep-dev-select hidden" aria-label="Target device">
                    ${DEVICES.map((d) => `<option value="${d.key}">${d.label}</option>`).join("")}
                </select>
            </span>
        </div>

        <div class="ep-subbar" aria-label="Text editor toolbar">
            <button type="button" class="ep-sub-btn" data-act="find-next" title="Bookmarks / Next Match (F3)">${icon("qEdBookmark")}</button>
            <button type="button" class="ep-sub-btn" data-act="find" title="Find / Replace (Ctrl+F)">${icon("qFind")}</button>
            <span class="ep-sub-sep"></span>
            <button type="button" class="ep-sub-btn" data-act="comment" title="Toggle Line Comment (Ctrl+/)">${icon("qEdBrace")}</button>
            <button type="button" class="ep-sub-btn" data-act="outdent" title="Outdent Lines">${icon("qEdOutdent")}</button>
            <button type="button" class="ep-sub-btn" data-act="indent" title="Indent Lines">${icon("qEdIndent")}</button>
            <span class="ep-sub-sep"></span>
            <button type="button" class="ep-sub-btn active" id="ep-toggle-ln" data-act="toggle-ln" title="Toggle Line Numbers">${icon("qEdLineNum")}</button>
            <button type="button" class="ep-sub-btn" id="ep-toggle-wrap" data-act="toggle-wrap" title="Toggle Word Wrap">${icon("qEdWrap")}</button>
            <span class="ep-sub-sep"></span>
            <button type="button" class="ep-sub-btn" data-act="fontdown" title="Decrease Font Size">A-</button>
            <button type="button" class="ep-sub-btn" data-act="fontup" title="Increase Font Size">A+</button>
        </div>

        <div class="ep-editor-wrap" id="ep-drop">
            <div id="ep-editor"></div>
            <div class="ep-empty hidden" id="ep-empty">
                <p>No files in project</p>
                <div class="ep-empty-actions">
                    <button type="button" class="btn btn-primary" data-act="add-vhd">+ Add VHDL file (.vhd)</button>
                    <button type="button" class="btn" data-act="add-v">+ Add Verilog file (.v)</button>
                </div>
            </div>
            <div class="ep-drop-hint hidden" id="ep-drop-hint">Drop VHDL / Verilog / QSF / MIF / HEX files here</div>
        </div>

        <input type="file" id="ep-file" multiple accept=".vhd,.vhdl,.v,.sv,.qsf,.qpf,.mif,.hex" class="hidden">
    `;

    const editorHost = root.querySelector("#ep-editor");
    const emptyEl = root.querySelector("#ep-empty");
    const tabsEl = root.querySelector("#ep-tabs");
    const collapseBtn = root.querySelector('[data-act="collapse"]');

    let lineNumbersOn = true;
    let wordWrapOn = false;

    const editor = monaco.editor.create(editorHost, {
        value: "",
        language: "c4-vhdl",
        theme: "c4-light",
        minimap: { enabled: false },
        fontFamily: "'Courier New', Consolas, 'Cascadia Code', ui-monospace, monospace",
        fontSize: 13,
        lineHeight: 19,
        folding: true,
        showFoldingControls: "always",
        guides: { indentation: true, highlightActiveIndentation: true },
        automaticLayout: true,
        scrollBeyondLastLine: false,
        renderWhitespace: "selection",
        tabSize: 4,
        find: { addExtraSpaceOnTop: true, autoFindInSelection: "never" },
        lineNumbers: "on",
        lineNumbersMinChars: 3,
        // Margin for the ✦ "send this -- line to the terminal agent" glyph.
        glyphMargin: true,
    });
    // Status-bar cursor mirror (Ln X, Col Y).
    if (typeof editor.onDidChangeCursorPosition === "function") {
        editor.onDidChangeCursorPosition((e) => {
            h.onCursor?.(e.position?.lineNumber || 1, e.position?.column || 1);
        });
    }

    // Monaco measures its container when it is created, which can still be
    // display:none during startup or a workbench-tab switch. Keep it sized on
    // init, on tab switches and on every container/window resize so the code
    // never renders into a stale zero-width box.
    const layoutEditor = () => {
        try { editor.layout(); } catch { /* not mounted yet */ }
    };
    requestAnimationFrame(layoutEditor);
    if (typeof ResizeObserver !== "undefined") {
        new ResizeObserver(layoutEditor).observe(editorHost);
    }
    window.addEventListener("resize", layoutEditor);

    const models = new Map(); // name -> monaco.editor.ITextModel
    let files = [];
    let activeFile = -1;
    let fontSize = 13;
    let entity = null; // last compiled or parsed top entity
    let pinnedTop = null; // { fileName, entityName } | null
    let hasUserProject = false;
    let suppressModify = false;
    let refreshTimer = 0;
    let lastUndo = null;
    let lastNotifiedActive = null;

    function notifyActiveFile() {
        const nextName = files[activeFile]?.name || "";
        if (nextName === lastNotifiedActive) return;
        lastNotifiedActive = nextName;
        h.onActiveFileChanged?.(nextName);
    }

    // -- "---" line -> terminal agent (see agentLine.js / agentLineUi.js) ------
    // Only comments that START with "---" are requests; ordinary "--"
    // comments never are. Nothing is sent while typing: a "---" line goes to
    // the agent only on Ctrl+Alt+Enter, the ✦ glyph, or the context menu.
    const agentUi = createAgentLineUi(editor, monaco, {
        onSend: (line) => sendLineToAgent(line),
        onShowTerminal: () => h.onShowTerminal?.(),
        notify: (message, kind = "info") => toast(message, { kind }),
    });

    function sendLineToAgent(lineNumber) {
        const model = editor.getModel();
        const f = files[activeFile];
        if (!model || !f) return false;
        const line = lineNumber || editor.getPosition()?.lineNumber || 1;
        const parsed = extractLineTask(model.getLineContent(line));
        if (!parsed) {
            toast('Only "---" lines go to the agent: write your question or task after "---" on this line, then press Ctrl+Alt+Enter. ("--" stays an ordinary comment.)', { kind: "warn" });
            return false;
        }
        h.onAgentLine?.({ file: f.name, line, model, task: parsed.task, code: parsed.code });
        return true;
    }

    editor.addAction({
        id: "cyclone.agentLine.send",
        label: 'Send "---" Line to Terminal Agent',
        keybindings: [monaco.KeyMod.CtrlCmd | monaco.KeyMod.Alt | monaco.KeyCode.Enter],
        contextMenuGroupId: "navigation",
        contextMenuOrder: 0.5,
        run: () => { sendLineToAgent(); },
    });
    editor.addAction({
        id: "cyclone.agentLine.configure",
        label: "Set Terminal Agent Command...",
        contextMenuGroupId: "navigation",
        contextMenuOrder: 0.6,
        run: () => { h.onConfigureAgent?.(); },
    });

    function snapshotFiles() {
        return files.map((f) => ({
            name: f.name,
            content: models.get(f.name)?.getValue() ?? f.content,
        }));
    }

    function isHdl(name) {
        return /\.(vhd|vhdl|v|sv)$/i.test(name || "");
    }

    // Parse declarations + instantiations in one HDL file for dependency resolution.
    function scanHdlFile(fileName, rawContent) {
        const entities = parseEntitiesWithPorts(rawContent, fileName);
        const clean = stripCommentsKeepLines(rawContent, fileName);
        const packages = [];
        const refs = [];
        const verilog = /\.(v|sv)$/i.test(fileName);

        if (!verilog) {
            let m;
            const pkgRe = /\bpackage\s+(?!body\b)([A-Za-z][A-Za-z0-9_]*)\s+is\b/gi;
            while ((m = pkgRe.exec(clean)) !== null) packages.push(m[1]);

            const useRe = /\buse\s+work\.([A-Za-z][A-Za-z0-9_]*)\b/gi;
            while ((m = useRe.exec(clean)) !== null) {
                refs.push({ kind: "package", name: m[1], line: lineAtOffset(clean, m.index) });
            }

            const directRe = /\bentity\s+(?:[A-Za-z][A-Za-z0-9_]*\.)?([A-Za-z][A-Za-z0-9_]*)\b(?!\s+is\b)/gi;
            while ((m = directRe.exec(clean)) !== null) {
                refs.push({ kind: "entity", name: m[1], line: lineAtOffset(clean, m.index) });
            }

            const compInstRe = /^\s*[A-Za-z][A-Za-z0-9_]*\s*:\s*(?:component\s+)?([A-Za-z][A-Za-z0-9_]*)\b[\s\S]*?(?:\bgeneric\s+map\b|\bport\s+map\b)/gim;
            while ((m = compInstRe.exec(clean)) !== null) {
                refs.push({ kind: "entity", name: m[1], line: lineAtOffset(clean, m.index) });
            }
        } else {
            // Strip module header parameter/port parentheses before scanning body instantiations
            const instRe = /\b([A-Za-z_][A-Za-z0-9_$]*)\s+(?:#\s*\([\s\S]*?\)\s*)?([A-Za-z_][A-Za-z0-9_$]*)\s*\(/g;
            let m;
            while ((m = instRe.exec(clean)) !== null) {
                const modName = m[1];
                const instName = m[2];
                if (VERILOG_BUILTIN.has(modName.toLowerCase())) continue;
                if (VERILOG_BUILTIN.has(instName.toLowerCase())) continue;
                // Exclude `module name (` declaration itself
                if (modName.toLowerCase() === "module") continue;
                // Exclude primitive gates or declarations
                refs.push({ kind: "entity", name: modName, line: lineAtOffset(clean, m.index) });
            }
        }

        // Deduplicate refs per file preserving earliest line
        const seen = new Set();
        const uniqueRefs = [];
        for (const r of refs) {
            const k = `${r.kind}:${r.name.toLowerCase()}`;
            if (!seen.has(k)) {
                seen.add(k);
                uniqueRefs.push(r);
            }
        }
        return { name: fileName, entities, packages, refs: uniqueRefs };
    }

    function resolveCompilePlan() {
        const snap = snapshotFiles();
        const hdls = snap.filter((f) => isHdl(f.name));
        if (!hdls.length) {
            return {
                ok: false,
                topFile: "",
                topEntity: "",
                topEntityObj: null,
                includedFiles: [],
                ignoredFiles: [],
                ignoreInfos: [],
                missingErrors: [{ file: "", line: 1, column: 1, severity: "error", message: "No VHDL or Verilog source files in project." }],
            };
        }

        const scanned = new Map();
        const entityOwner = new Map(); // lower(entity) -> { fileName, ent }
        const pkgOwner = new Map();    // lower(pkg) -> fileName

        for (const f of hdls) {
            const info = scanHdlFile(f.name, f.content);
            scanned.set(f.name, info);
            for (const ent of info.entities) {
                if (!entityOwner.has(ent.name.toLowerCase())) {
                    entityOwner.set(ent.name.toLowerCase(), { fileName: f.name, ent });
                }
            }
            for (const pkg of info.packages) {
                if (!pkgOwner.has(pkg.toLowerCase())) pkgOwner.set(pkg.toLowerCase(), f.name);
            }
        }

        // Top-level selection: pinnedTop if set & valid, else active open HDL file (nearest HDL if QSF active)
        let topFileRec = null;
        if (pinnedTop) {
            topFileRec = hdls.find((f) => f.name === pinnedTop.fileName) || null;
            if (!topFileRec) pinnedTop = null;
        }
        if (!topFileRec) {
            const active = files[activeFile];
            if (active && isHdl(active.name)) {
                topFileRec = hdls.find((f) => f.name === active.name) || hdls[0];
            } else {
                topFileRec = hdls[0];
            }
        }

        const topScan = scanned.get(topFileRec.name);
        let topEntObj = null;
        if (pinnedTop?.entityName) {
            topEntObj = topScan.entities.find((e) => e.name.toLowerCase() === pinnedTop.entityName.toLowerCase()) || null;
        }
        if (!topEntObj && topScan.entities.length) {
            if (topScan.entities.length > 1) {
                const refSet = new Set(topScan.refs.map((r) => r.name.toLowerCase()));
                const nonTb = topScan.entities.filter((e) => !/^tb_/i.test(e.name));
                const pool = nonTb.length ? nonTb : topScan.entities;
                topEntObj = pool.find((e) => !refSet.has(e.name.toLowerCase())) || pool[0];
            } else {
                topEntObj = topScan.entities[0];
            }
        }
        const topEntityName = topEntObj?.name || pinnedTop?.entityName || topFileRec.name.replace(/\.[^.]+$/, "");

        // BFS dependency walk from topFileRec
        const includedOrder = [];
        const includedSet = new Set([topFileRec.name]);
        const queue = [topFileRec.name];
        const missingErrors = [];

        while (queue.length) {
            const curName = queue.shift();
            includedOrder.push(curName);
            const curScan = scanned.get(curName);
            if (!curScan) continue;

            for (const ref of curScan.refs) {
                const low = ref.name.toLowerCase();
                if (ref.kind === "package") {
                    const owner = pkgOwner.get(low);
                    if (owner && !includedSet.has(owner)) {
                        includedSet.add(owner);
                        queue.push(owner);
                    }
                    continue;
                }
                const found = entityOwner.get(low);
                if (found) {
                    if (!includedSet.has(found.fileName)) {
                        includedSet.add(found.fileName);
                        queue.push(found.fileName);
                    }
                } else if (!BOARD_MODELS.has(low)) {
                    missingErrors.push({
                        file: curName,
                        line: ref.line || 1,
                        column: 1,
                        severity: "error",
                        message: `Referenced entity/module '${ref.name}' could not be found in any project file.`,
                    });
                }
            }
        }

        // Order dependencies leaves-first, top-level last
        const includedFiles = [];
        for (const fn of [...includedOrder].reverse()) {
            const rec = hdls.find((x) => x.name === fn);
            if (rec) includedFiles.push(rec);
        }
        const ignoredFiles = hdls.filter((f) => !includedSet.has(f.name));
        const ignoreInfos = ignoredFiles.map((f) => ({
            file: f.name,
            line: 1,
            column: 1,
            severity: "info",
            message: `Ignored '${f.name}' — not in top-level '${topEntityName}' dependency tree.`,
        }));

        return {
            ok: missingErrors.length === 0,
            topFile: topFileRec.name,
            topEntity: topEntityName,
            topEntityObj: topEntObj,
            isPinned: Boolean(pinnedTop),
            includedSet,
            includedFiles,
            ignoredFiles,
            ignoreInfos,
            missingErrors,
            scanned,
        };
    }

    function getTopContext() {
        const plan = resolveCompilePlan();
        return {
            topFile: plan.topFile,
            topEntity: plan.topEntity,
            entityObj: plan.topEntityObj,
            isPinned: plan.isPinned,
            includedSet: plan.includedSet,
            ignoredFiles: plan.ignoredFiles,
        };
    }

    function refreshHierarchy(notifyTopChange = false) {
        const ctx = getTopContext();
        renderTabs(ctx);
        if (notifyTopChange) h.onTopContextChanged?.(ctx);
    }

    function scheduleHierarchyRefresh() {
        clearTimeout(refreshTimer);
        refreshTimer = setTimeout(() => refreshHierarchy(true), 120);
    }

    function modelFor(name, content) {
        let m = models.get(name);
        if (!m) {
            m = monaco.editor.createModel(
                content ?? "",
                languageForFile(name),
                monaco.Uri.parse(`inmemory://project/${encodeURIComponent(name)}`),
            );
            m.updateOptions({ tabSize: 4 });
            m.onDidChangeContent(() => {
                if (suppressModify) return;
                hasUserProject = true;
                scheduleHierarchyRefresh();
                h.onModify?.(name, m.getValue());
            });
            models.set(name, m);
        } else if (typeof content === "string" && m.getValue() !== toModelEol(m, content)) {
            // Line-ending-only differences are not content: setValue() would
            // wipe the undo stack and every decoration (agent task anchors).
            m.setValue(content);
        }
        return m;
    }

    function renderTabs(ctx = getTopContext()) {
        tabsEl.innerHTML = "";
        tabsEl.classList.toggle("hidden", !files.length);
        files.forEach((f, i) => {
            const isTop = f.name === ctx.topFile;
            const hdl = isHdl(f.name);
            const isPinnedHere = pinnedTop?.fileName === f.name;
            const tab = document.createElement("div");
            tab.className = `ep-tab ${i === activeFile ? "active" : ""}`;
            tab.setAttribute("role", "tab");
            tab.setAttribute("aria-selected", String(i === activeFile));
            tab.title = isTop ? `${f.name} (Top-Level)` : f.name;
            tab.innerHTML = `
                <button type="button" class="ep-tab-main" data-i="${i}">
                    <span class="ep-tab-lang">${langBadge(f.name)}</span>
                    <span class="ep-tab-name">${escHtml(f.name)}</span>
                    ${isTop ? `<span class="ep-tab-top" title="Top-Level">TOP</span>` : ""}
                </button>
                ${hdl ? `<button type="button" class="ep-tab-settop ${isPinnedHere ? "pinned" : ""}" data-set-top="${i}" title="${isPinnedHere ? "Pinned as Top-Level (click to unpin)" : "Set as Top-Level"}" aria-label="Set as Top-Level">${isPinnedHere ? "★" : "☆"}</button>` : ""}
                <button type="button" class="ep-tab-del" data-del="${i}" title="Delete ${escHtml(f.name)}" aria-label="Delete ${escHtml(f.name)}">×</button>
            `;
            tab.querySelector(".ep-tab-main").addEventListener("click", () => selectFile(i));
            tab.querySelector("[data-set-top]")?.addEventListener("click", (e) => {
                e.stopPropagation();
                if (pinnedTop?.fileName === f.name) {
                    pinnedTop = null;
                    h.log?.("Top-level now follows the active file", "info");
                } else {
                    const ents = parseEntitiesWithPorts(models.get(f.name)?.getValue() ?? f.content, f.name);
                    const ent = ents[0]?.name || "";
                    pinnedTop = { fileName: f.name, entityName: ent };
                    h.log?.(`Set top-level to ${ent || f.name} (${f.name})`, "cmd");
                }
                refreshHierarchy(true);
            });
            tab.querySelector(".ep-tab-del").addEventListener("click", (e) => {
                e.stopPropagation();
                deleteFileAt(i);
            });
            tabsEl.appendChild(tab);
        });
    }

    function langBadge(name) {
        const l = languageForFile(name);
        if (l === "c4-vhdl") return "VHD";
        if (l === "c4-verilog") return "VLG";
        if (l === "c4-qsf") return "QSF";
        return "DAT";
    }

    function syncEmptyState() {
        const isEmpty = files.length === 0;
        editorHost.classList.toggle("hidden", isEmpty);
        emptyEl.classList.toggle("hidden", !isEmpty);
    }

    function selectFile(i) {
        if (!files.length) {
            activeFile = -1;
            syncEmptyState();
            refreshHierarchy(true);
            notifyActiveFile();
            return;
        }
        if (i < 0 || i >= files.length) return;
        const changed = activeFile !== i;
        activeFile = i;
        syncEmptyState();
        const f = files[i];
        editor.setModel(modelFor(f.name, f.content));
        requestAnimationFrame(layoutEditor);
        refreshHierarchy(changed && !pinnedTop);
        notifyActiveFile();
    }

    function setFiles(next, keepActive = true, { userAction = false } = {}) {
        const list = Array.isArray(next) ? next : [];
        const names = new Set(list.map((f) => f.name));
        for (const [name, m] of models) {
            if (!names.has(name)) {
                m.dispose();
                models.delete(name);
            }
        }
        files = list.map((f) => ({ ...f }));
        suppressModify = true;
        try {
            for (const f of files) modelFor(f.name, f.content);
        } finally {
            suppressModify = false;
        }
        hasUserProject = Boolean(userAction);
        if (!userAction) pinnedTop = null;

        if (!files.length) {
            activeFile = -1;
            syncEmptyState();
            refreshHierarchy(true);
            notifyActiveFile();
            h.onFilesChanged?.(files);
            return;
        }
        const curIdx = keepActive ? Math.min(Math.max(activeFile, 0), files.length - 1) : 0;
        activeFile = -1;
        selectFile(curIdx);
        h.onFilesChanged?.(files);
    }

    function nextUntitledName(ext) {
        const existing = new Set(files.map((f) => f.name.toLowerCase()));
        let idx = 1;
        while (true) {
            const stem = idx === 1 ? "untitled" : `untitled${idx}`;
            const candidate = `${stem}${ext}`;
            if (!existing.has(candidate.toLowerCase())) return { fileName: candidate, modName: stem };
            idx += 1;
        }
    }

    function addNewSourceFile(kind = "vhd") {
        const ext = kind === "v" ? ".v" : ".vhd";
        const { fileName, modName } = nextUntitledName(ext);
        const content = kind === "v" ? verilogSkeleton(modName) : vhdlSkeleton(modName);
        const cur = snapshotFiles();
        const next = [...cur, { name: fileName, content }];
        setFiles(next, false, { userAction: true });
        const idx = files.findIndex((f) => f.name === fileName);
        if (idx >= 0) selectFile(idx);
        h.onModify?.(fileName, content);
        h.log?.(`Created ${fileName} (${kind === "v" ? "module" : "entity"} ${modName})`, "ok");
    }

    function deleteFileAt(index) {
        if (index < 0 || index >= files.length) return;
        const cur = snapshotFiles();
        const removed = cur[index];
        const prevPinned = pinnedTop ? { ...pinnedTop } : null;
        const prevActive = activeFile;

        if (pinnedTop?.fileName === removed.name) {
            pinnedTop = null;
        }

        const remaining = cur.filter((_, i) => i !== index);
        const nearest = remaining.length
            ? (index === activeFile
                ? Math.min(index, remaining.length - 1)
                : (index < activeFile ? activeFile - 1 : activeFile))
            : -1;

        lastUndo = { removed, index, prevActive, prevPinned };
        setFiles(remaining, false, { userAction: true });
        if (nearest >= 0) selectFile(nearest);
        h.onFileDeleted?.(removed.name);

        toast(`Deleted ${removed.name}`, {
            kind: "info",
            timeout: 6500,
            action: {
                label: "Undo",
                onClick: () => {
                    if (!lastUndo) return;
                    const snap = snapshotFiles();
                    if (!snap.some((f) => f.name === lastUndo.removed.name)) {
                        snap.splice(Math.min(lastUndo.index, snap.length), 0, lastUndo.removed);
                    }
                    pinnedTop = lastUndo.prevPinned;
                    setFiles(snap, false, { userAction: true });
                    const rIdx = files.findIndex((f) => f.name === lastUndo.removed.name);
                    if (rIdx >= 0) selectFile(rIdx);
                    lastUndo = null;
                },
            },
        });
        h.log?.(`Deleted ${removed.name}`, "info");
    }

    function openRenameDialog() {
        const f = files[activeFile];
        if (!f) return;
        const body = document.createElement("div");
        body.innerHTML = `
            <label style="display:flex;flex-direction:column;gap:6px;font-size:12px;">
                <span>New file name (<code>.vhd</code> or <code>.v</code>):</span>
                <input type="text" id="ep-rename-inp" value="${escHtml(f.name)}" spellcheck="false">
            </label>
        `;
        const inp = body.querySelector("#ep-rename-inp");
        const applyRename = () => {
            const name = inp.value.trim();
            if (!name || name === f.name) return;
            if (!ALLOWED.some((ext) => name.toLowerCase().endsWith(ext))) {
                toast(`Allowed file types: ${ALLOWED.join(" ")}`, { kind: "error" });
                return;
            }
            if (files.some((x) => x.name !== f.name && x.name.toLowerCase() === name.toLowerCase())) {
                toast("A file with that name already exists", { kind: "error" });
                return;
            }
            const cur = snapshotFiles();
            if (pinnedTop?.fileName === f.name) pinnedTop.fileName = name;
            const old = models.get(f.name);
            const next = cur.map((x) => (x.name === f.name ? { ...x, name } : x));
            if (old) { models.delete(f.name); old.dispose(); }
            setFiles(next, true, { userAction: true });
        };
        const close = dialog({
            title: "Rename file",
            body,
            actions: [
                { label: "Cancel" },
                { label: "Rename", kind: "primary", onClick: applyRename },
            ],
        });
        setTimeout(() => { inp.focus(); inp.select(); }, 20);
        inp.addEventListener("keydown", (e) => {
            if (e.key === "Enter") { e.preventDefault(); applyRename(); close(); }
        });
    }

    // ------------------------------------------------------------- upload --
    function addFiles(fileList) {
        const incoming = Array.from(fileList || []);
        const rejected = [];
        const added = [];
        let pending = incoming.length;
        if (!pending) return;
        for (const file of incoming) {
            const lower = file.name.toLowerCase();
            if (!ALLOWED.some((ext) => lower.endsWith(ext))) {
                rejected.push(file.name);
                pending -= 1;
                continue;
            }
            const reader = new FileReader();
            reader.onload = () => {
                added.push({ name: file.name, content: String(reader.result || "") });
                pending -= 1;
                if (pending === 0) finishAdd();
            };
            reader.onerror = () => {
                pending -= 1;
                if (pending === 0) finishAdd();
            };
            reader.readAsText(file);
        }
        function finishAdd() {
            if (rejected.length) {
                toast(`Unsupported file type: ${rejected.join(", ")} — allowed: ${ALLOWED.join(" ")}`, { kind: "error", timeout: 5200 });
                h.log?.(`Rejected upload: ${rejected.join(", ")}`, "warn");
            }
            if (!added.length) return;
            const qsfFile = added.find((a) => /\.qsf$/i.test(a.name));
            const hdlsAdded = added.filter((a) => !/\.qsf$/i.test(a.name));

            const isUntouchedDefault = !hasUserProject && files.length <= 1;
            if (isUntouchedDefault && hdlsAdded.length >= 1) {
                setFiles(hdlsAdded, false, { userAction: true });
            } else if (hdlsAdded.length) {
                const cur = snapshotFiles();
                const merged = cur.filter((f) => !hdlsAdded.some((a) => a.name === f.name));
                merged.push(...hdlsAdded);
                setFiles(merged, false, { userAction: true });
                const idx = files.findIndex((f) => f.name === hdlsAdded[0].name);
                if (idx >= 0) selectFile(idx);
            }
            if (qsfFile) {
                h.onQsfUploaded?.(qsfFile.content, qsfFile.name);
            }
            h.log?.(`Added ${added.length} file(s): ${added.map((a) => a.name).join(", ")}`, "ok");
            h.onFilesUploaded?.(added, files);
        }
    }

    root.querySelector("#ep-file").addEventListener("change", (e) => {
        addFiles(e.target.files);
        e.target.value = "";
    });

    const dropZone = root.querySelector("#ep-drop");
    const dropHint = root.querySelector("#ep-drop-hint");
    ["dragenter", "dragover"].forEach((ev) => dropZone.addEventListener(ev, (e) => {
        e.preventDefault();
        dropZone.classList.add("dragover");
        dropHint.classList.remove("hidden");
    }));
    dropZone.addEventListener("dragleave", (e) => {
        if (!dropZone.contains(e.relatedTarget)) {
            dropZone.classList.remove("dragover");
            dropHint.classList.add("hidden");
        }
    });
    dropZone.addEventListener("drop", (e) => {
        e.preventDefault();
        dropZone.classList.remove("dragover");
        dropHint.classList.add("hidden");
        addFiles(e.dataTransfer?.files);
    });

    // ------------------------------------------------------- collapse & acts --
    function setCollapsed(collapsed) {
        root.classList.toggle("collapsed", collapsed);
        if (collapseBtn) {
            const label = collapsed ? "Expand panel" : "Collapse panel";
            collapseBtn.title = label;
            collapseBtn.setAttribute("aria-label", label);
        }
        h.onCollapsed?.(collapsed);
    }

    function expand() {
        setCollapsed(false);
    }

    // Drag handle on the sidebar's left edge: resizes the 3D viewport column.
    const resizer = root.querySelector(".ep-resizer");
    if (resizer) {
        let drag = null;
        const applyWidth = (px, persist) => {
            const w = Math.min(900, Math.max(340, Math.round(px)));
            document.documentElement.style.setProperty("--right-w", `${w}px`);
            if (persist) {
                try { localStorage.setItem("c4_right_w", String(w)); } catch { /* ignore */ }
            }
            h.onResized?.();
        };
        resizer.addEventListener("pointerdown", (e) => {
            if (e.button !== 0) return;
            e.preventDefault();
            drag = { x: e.clientX, w: root.getBoundingClientRect().width };
            try { resizer.setPointerCapture(e.pointerId); } catch { /* ignore */ }
            document.body.classList.add("resizing");
        });
        resizer.addEventListener("pointermove", (e) => {
            if (!drag) return;
            applyWidth(drag.w - (e.clientX - drag.x), false);
        });
        const endDrag = (e) => {
            if (!drag) return;
            const w = drag.w - (e.clientX - drag.x);
            drag = null;
            document.body.classList.remove("resizing");
            try { resizer.releasePointerCapture(e.pointerId); } catch { /* ignore */ }
            applyWidth(Number.isFinite(w) ? w : root.getBoundingClientRect().width, true);
        };
        resizer.addEventListener("pointerup", endDrag);
        resizer.addEventListener("pointercancel", endDrag);
        try {
            const saved = parseInt(localStorage.getItem("c4_right_w"), 10);
            if (Number.isFinite(saved)) applyWidth(saved, false);
        } catch { /* ignore */ }
    }

    root.addEventListener("click", (e) => {
        const btn = e.target.closest("[data-act]");
        if (!btn) {
            if (root.classList.contains("collapsed") && e.target.closest(".ep-head")) expand();
            return;
        }
        switch (btn.dataset.act) {
            case "add-vhd": addNewSourceFile("vhd"); break;
            case "add-v": addNewSourceFile("v"); break;
            case "upload":
                if (typeof h.onRequestOpen === "function") h.onRequestOpen();
                else root.querySelector("#ep-file").click();
                break;
            case "rename": openRenameDialog(); break;
            case "delete": deleteFileAt(activeFile); break;
            case "zip": downloadZip(); break;
            case "fontup": setFontSize(fontSize + 1); break;
            case "fontdown": setFontSize(fontSize - 1); break;
            case "find": editor.getAction("actions.find")?.run(); break;
            case "find-next": editor.getAction("editor.action.nextMatchFindAction")?.run(); break;
            case "comment": editor.getAction("editor.action.commentLine")?.run(); break;
            case "indent": editor.getAction("editor.action.indentLines")?.run(); break;
            case "outdent": editor.getAction("editor.action.outdentLines")?.run(); break;
            case "toggle-ln":
                lineNumbersOn = !lineNumbersOn;
                editor.updateOptions({ lineNumbers: lineNumbersOn ? "on" : "off" });
                btn.classList.toggle("active", lineNumbersOn);
                break;
            case "toggle-wrap":
                wordWrapOn = !wordWrapOn;
                editor.updateOptions({ wordWrap: wordWrapOn ? "on" : "off" });
                btn.classList.toggle("active", wordWrapOn);
                break;
            case "collapse":
                if (document.body.classList.contains("drawer-right")) {
                    document.body.classList.remove("drawer-right");
                    document.getElementById("drawer-backdrop")?.setAttribute("hidden", "");
                    setCollapsed(false);
                } else {
                    setCollapsed(!root.classList.contains("collapsed"));
                }
                break;
            default: break;
        }
    });

    async function downloadZip() {
        if (!files.length) return;
        const zip = new JSZip();
        for (const f of files) zip.file(f.name, modelFor(f.name).getValue());
        const blob = await zip.generateAsync({ type: "blob" });
        const a = document.createElement("a");
        a.href = URL.createObjectURL(blob);
        a.download = "cyclone4-project.zip";
        a.click();
        setTimeout(() => URL.revokeObjectURL(a.href), 4000);
        h.log?.(`Exported ${files.length} file(s) to cyclone4-project.zip`, "ok");
    }

    function setFontSize(px) {
        fontSize = Math.max(9, Math.min(28, px));
        editor.updateOptions({ fontSize });
        const label = root.querySelector("#ep-fontsize");
        if (label) label.textContent = `${fontSize}px`;
    }

    // --------------------------------------------------------- run setup ---
    const DEFAULT_SETUP = {
        // 50 MHz board clock: 1,310,920 ns / 20 ns = 65,546 cycles, the same
        // cycle window as before (so cycle-indexed tests/expectations hold),
        // but at the hardware-correct timebase. Long enough for one full
        // 800 Hz buzz1 period (1.25 ms) to be measured.
        duration: 1_310_920,
        clockPeriod: 20,
        resetCycles: 2,
        resetActiveLow: true,
    };

    function readSetup() {
        return { ...DEFAULT_SETUP };
    }

    const stimConfig = new Map();
    function defaultInputVal(portName, width = 1) {
        // Feature round 2 §4: active-low keys & switches default open -> logic 1
        // (btn1/btn2 included — buzz1.vhd uses those names).
        const isKeyOrSw = /^(?:key|sw|switch|btn|dip|ckey)[_]?\d+$|^(?:[sk][1-4])$|^(?:nrst|reset_?n)/i.test(portName || "");
        if (isKeyOrSw) return String((1 << Math.min(width, 16)) - 1);
        return "0";
    }

    function getConfig(port, width = 1) {
        if (!stimConfig.has(port)) {
            stimConfig.set(port, { kind: "constant", value: defaultInputVal(port, width), period: "1" });
        }
        return stimConfig.get(port);
    }

    function getStimulusValue(port) {
        const p = entity?.ports?.find((x) => x.name === port);
        const cfg = getConfig(port, p?.width || 1);
        const raw = String(cfg?.value ?? "0").trim();
        if (/^0x[0-9a-f]+$/i.test(raw)) return parseInt(raw.slice(2), 16);
        if (/^0b[01]+$/i.test(raw)) return parseInt(raw.slice(2), 2);
        const n = Number(raw);
        return Number.isFinite(n) ? Math.trunc(n) : 0;
    }

    function setStimulusValue(port, value) {
        const p = entity?.ports?.find((x) => x.name === port);
        const cfg = getConfig(port, p?.width || 1);
        cfg.kind = "constant";
        cfg.value = String(value);
    }

    // One press followed by a permanent release. Used when a key is released so
    // the design sees the edge that starts its own countdown (buzz1: 1 s).
    function setStimulusPulseOnce(port, holdCycles = 1) {
        const p = entity?.ports?.find((x) => x.name === port);
        const cfg = getConfig(port, p?.width || 1);
        const first = getStimulusValue(port) & 1;
        cfg.kind = "pulse_once";
        cfg.values = [first, first ? 0 : 1];
        cfg.value = String(first);
        cfg.holdCycles = Math.max(1, holdCycles | 0);
    }

    function buildStimuli(clockPort, resetPort) {
        const out = [];
        for (const [port, cfg] of stimConfig) {
            if (port === clockPort || port === resetPort) continue;
            const p = entity?.ports?.find((x) => x.name === port);
            if (!p || p.direction !== "in") continue;
            const width = p?.width || 1;
            const parse = (text) => {
                const raw = String(text ?? "").trim();
                if (width === 1) return /^1|true/i.test(raw) ? 1 : 0;
                if (/^0x[0-9a-f]+$/i.test(raw)) return parseInt(raw.slice(2), 16);
                if (/^0b[01]+$/i.test(raw)) return parseInt(raw.slice(2), 2);
                const n = Number(raw);
                return Number.isFinite(n) ? Math.trunc(n) : 0;
            };
            const seq = Array.isArray(cfg.values) && cfg.values.length
                ? cfg.values.map(parse)
                : String(cfg.value).split(",").map((s) => parse(s)).filter((v) => Number.isFinite(v));
            out.push({
                port,
                kind: cfg.kind,
                value: parse(cfg.value),
                values: cfg.kind === "sequence" || cfg.kind === "pulse_once" ? seq : [],
                periodCycles: Math.max(1, parseInt(cfg.period, 10) || 1),
                pulseCycles: Math.max(1, parseInt(cfg.period, 10) || 1),
                holdCycles: Math.max(1, parseInt(cfg.holdCycles, 10) || 1),
            });
        }
        return out;
    }

    // -------------------------------------------------------------- run ----
    function setEntity(e) {
        entity = e;
        if (e) for (const port of e.ports) {
            if (port.direction === "in") getConfig(port.name, port.width || 1);
        }
        refreshHierarchy(false);
    }

    function setProblems(problems) {
        for (const [, model] of models) monaco.editor.setModelMarkers(model, "compile", []);
        const byFile = new Map();
        for (const p of problems) {
            const file = p.file || files[activeFile]?.name || files[0]?.name;
            if (!file || !models.has(file)) continue;
            if (!byFile.has(file)) byFile.set(file, []);
            byFile.get(file).push(p);
        }
        for (const [file, list] of byFile) {
            const model = models.get(file);
            if (!model) continue;
            monaco.editor.setModelMarkers(model, "compile", list.map((p) => {
                const line = Math.min(Math.max(1, p.line || 1), model.getLineCount());
                const col = Math.max(1, p.column || 1);
                const lineLen = model.getLineMaxColumn(line);
                return {
                    startLineNumber: line,
                    startColumn: Math.min(col, lineLen),
                    endLineNumber: line,
                    endColumn: Math.max(Math.min(col + 1, lineLen + 1), Math.min(col, lineLen) + 1),
                    message: p.message || String(p),
                    severity: /warn/i.test(p.severity || "")
                        ? monaco.MarkerSeverity.Warning
                        : monaco.MarkerSeverity.Error,
                };
            }));
        }
    }

    function setTheme(dark) {
        monaco.editor.setTheme(dark ? "c4-dark" : "c4-light");
    }

    function setDevice(key) {
        root.querySelector("#ep-device").value = key;
    }

    root.querySelector("#ep-device").addEventListener("change", (e) => {
        h.onDevice?.(e.target.value);
    });

    function applyExternalFiles(diskFiles = []) {
        const incoming = (Array.isArray(diskFiles) ? diskFiles : []).filter((f) => {
            const lower = String(f?.name || "").toLowerCase();
            return ALLOWED.some((ext) => lower.endsWith(ext)) || lower.endsWith(".sdc");
        });
        const byName = new Map(incoming.map((f) => [f.name, String(f.content ?? "")]));
        const changed = [];
        const added = [];
        const removed = [];

        suppressModify = true;
        try {
            const existingNames = new Set(files.map((f) => f.name));
            // Update modified open files in-place without clobbering cursor/undo stack
            for (const f of files) {
                if (!byName.has(f.name)) continue;
                const model = models.get(f.name);
                // Compare in the model's line endings: a CRLF rewrite of an LF
                // file (common for Windows tools/agents) is not a change.
                const nextContent = model ? toModelEol(model, byName.get(f.name)) : byName.get(f.name);
                const curContent = model ? model.getValue() : f.content;
                if (curContent !== nextContent) {
                    if (model) {
                        // Touch only the changed characters, as one undo step:
                        // Ctrl+Z reverts an agent's / external editor's change
                        // exactly, and the caret outside the change stays put.
                        const before = model.getValue();
                        applyMinimalEdit(model, monaco, nextContent);
                        agentUi.recordEdit(f.name, before, model.getValue());
                    }
                    changed.push(f.name);
                }
                // Keep the stored copy identical to the model so a later
                // modelFor()/setModel() never falls back to setValue().
                f.content = model ? model.getValue() : nextContent;
            }
            // Add newly created HDL/data files created on disk by external tools/agents
            for (const f of incoming) {
                if (existingNames.has(f.name)) continue;
                if (/\.(qpf|qsf|sdc)$/i.test(f.name)) continue;
                files.push({ name: f.name, content: String(f.content ?? "") });
                modelFor(f.name, f.content);
                added.push(f.name);
            }
            // Remove files deleted on disk (only when workspace scan returned entries or explicit empty)
            const activeName = files[activeFile]?.name || "";
            if (incoming.length > 0) {
                for (let i = files.length - 1; i >= 0; i -= 1) {
                    const name = files[i].name;
                    if (!byName.has(name)) {
                        files.splice(i, 1);
                        const m = models.get(name);
                        if (m) { m.dispose(); models.delete(name); }
                        removed.push(name);
                    }
                }
            }
            if (changed.length || added.length || removed.length) {
                syncEmptyState();
                if (files.length) {
                    const nextIdx = Math.max(0, files.findIndex((f) => f.name === activeName));
                    activeFile = nextIdx;
                    editor.setModel(modelFor(files[nextIdx].name, files[nextIdx].content));
                    requestAnimationFrame(layoutEditor);
                } else {
                    activeFile = -1;
                }
                refreshHierarchy(true);
                notifyActiveFile();
                h.onFilesChanged?.(snapshotFiles());
            }
        } finally {
            suppressModify = false;
        }
        return { changed, added, removed };
    }

    function openFile(name, line, col) {
        const i = files.findIndex((f) => f.name === name);
        if (i >= 0) selectFile(i);
        if (line && files.length) {
            editor.revealLineInCenter(line);
            editor.setPosition({ lineNumber: line, column: Math.max(1, col || 1) });
            editor.focus();
        }
    }

    setFiles([{ name: "counter.vhd", content: h.initialSource || "" }], false);

    return {
        root, editor,
        setFiles, applyExternalFiles, selectFile, openFile,
        agentLine: {
            send: sendLineToAgent,
            addTask: (t) => agentUi.addTask(t),
            setState: (id, state, extra) => agentUi.setState(id, state, extra),
            dismiss: (id) => agentUi.dismiss(id),
            hasTask: (id) => agentUi.hasTask(id),
        },
        layout: layoutEditor,
        addNewSourceFile, deleteFileAt,
        getFiles: snapshotFiles,
        getActiveFile: () => files[activeFile]?.name || "",
        resolveCompilePlan,
        getTopContext,
        setPinnedTop: (fileName, entityName = "") => {
            pinnedTop = fileName ? { fileName, entityName } : null;
            refreshHierarchy(true);
        },
        getTopEntity: () => getTopContext().topEntity,
        setTopEntity: () => refreshHierarchy(false),
        setEntity, setProblems,
        setTheme, setDevice,
        openFind: () => editor.getAction("actions.find")?.run(),
        findNext: () => editor.getAction("editor.action.nextMatchFindAction")?.run(),
        gotoLine: () => editor.getAction("editor.action.gotoLine")?.run(),
        undo: () => { editor.focus(); editor.trigger("toolbar", "undo", null); },
        redo: () => { editor.focus(); editor.trigger("toolbar", "redo", null); },
        cut: () => { editor.focus(); editor.getAction("editor.action.clipboardCutAction")?.run(); },
        copy: () => { editor.focus(); editor.getAction("editor.action.clipboardCopyAction")?.run(); },
        paste: async () => {
            editor.focus();
            try {
                const txt = await navigator.clipboard.readText();
                if (txt) editor.trigger("toolbar", "type", { text: txt });
            } catch { /* clipboard permission */ }
        },
        triggerUpload: () => root.querySelector("#ep-file")?.click(),
        downloadZip,
        saveActiveFile: () => {
            const f = files[activeFile];
            if (!f) return;
            const content = models.get(f.name)?.getValue() ?? f.content;
            if (typeof h.onSave === "function") {
                h.onSave(f.name, content);
                return;
            }
            const blob = new Blob([content], { type: "text/plain" });
            const a = document.createElement("a");
            a.href = URL.createObjectURL(blob);
            a.download = f.name;
            a.click();
            setTimeout(() => URL.revokeObjectURL(a.href), 1500);
            h.log?.(`Saved ${f.name}`, "ok");
        },
        readSetup, buildStimuli, getStimulusValue, setStimulusValue,
        setStimulusPulseOnce,
        setCollapsed, expand,
    };
}
