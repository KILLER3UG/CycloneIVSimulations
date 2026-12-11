// agentLineUi.js — Monaco side of the "---" line → terminal agent feature.
//
// * A ✦ glyph appears in the margin of every line whose comment starts with
//   "---" (an agent request). Ordinary "--" comments get no glyph.
// * Each sent line gets a task card (a Monaco view zone) right under it:
//   "sent to agent…" while waiting, then the agent's answer.
// * Edits the agent makes on disk arrive through the workspace watcher; the
//   changed lines are highlighted and the card offers "Revert agent edit",
//   which is itself an undoable edit (Ctrl+Z / Ctrl+Y keep working).
//
// Task anchors and highlights are MODEL decorations (they survive tab
// switches and move with the line as code is edited); the cards are editor
// view zones, re-rendered for whichever model is visible.

import { changedBlock, extractLineTask } from "../agentLine.js";

const MAX_CARD_LINES = 14;

function el(tag, cls, text) {
    const n = document.createElement(tag);
    if (cls) n.className = cls;
    if (text != null) n.textContent = text;
    return n;
}

/**
 * Replace a model's text with `nextText` as ONE undo step that touches only
 * the characters that differ (common prefix/suffix kept), so the caret,
 * scroll position and other decorations outside the change stay put.
 * Returns true when the model changed.
 */
/**
 * `text` with its line endings converted to the model's EOL. Agents and
 * editors on Windows often rewrite a whole LF file as CRLF; that is not a
 * content change and must not flip the model's EOL or mark every line edited.
 */
export function toModelEol(model, text) {
    const lf = String(text ?? "").replace(/\r\n?/g, "\n");
    const eol = model.getEOL();
    return eol === "\n" ? lf : lf.replace(/\n/g, eol);
}

export function applyMinimalEdit(model, monaco, nextText) {
    const cur = model.getValue();
    const next = toModelEol(model, nextText);
    if (cur === next) return false;
    let p = 0;
    const max = Math.min(cur.length, next.length);
    while (p < max && cur.charCodeAt(p) === next.charCodeAt(p)) p += 1;
    let s = 0;
    while (s < cur.length - p && s < next.length - p
        && cur.charCodeAt(cur.length - 1 - s) === next.charCodeAt(next.length - 1 - s)) s += 1;
    // Never split a CRLF pair: back the prefix off a lone '\r'.
    if (p > 0 && cur[p - 1] === "\r") p -= 1;
    const start = model.getPositionAt(p);
    const end = model.getPositionAt(cur.length - s);
    model.pushStackElement();
    model.pushEditOperations([], [{
        range: new monaco.Range(start.lineNumber, start.column, end.lineNumber, end.column),
        text: next.slice(p, next.length - s),
    }], () => null);
    if (model.getValue() !== next) {
        // EOL normalisation made the minimal edit inexact: exact full restore,
        // still the same single undo step.
        model.pushEditOperations([], [{ range: model.getFullModelRange(), text: next }], () => null);
    }
    model.pushStackElement();
    return true;
}

export function createAgentLineUi(editor, monaco, h = {}) {
    const tasks = new Map(); // id -> task
    let zoneIds = [];
    const glyph = editor.createDecorationsCollection([]);

    // -- ✦ glyph on every "---" request line --------------------------------------
    let glyphTimer = 0;
    function refreshGlyph() {
        const model = editor.getModel();
        if (!model) { glyph.clear(); return; }
        const marks = [];
        const lines = model.getLinesContent();
        for (let i = 0; i < lines.length; i += 1) {
            if (!lines[i].includes("---") || !extractLineTask(lines[i])) continue;
            marks.push({
                range: new monaco.Range(i + 1, 1, i + 1, 1),
                options: {
                    glyphMarginClassName: "ep-agent-glyph",
                    glyphMarginHoverMessage: { value: 'Send this "---" request to the terminal agent (click, or **Ctrl+Alt+Enter** on the line)' },
                },
            });
        }
        glyph.set(marks);
    }
    editor.onDidChangeModelContent(() => {
        clearTimeout(glyphTimer);
        glyphTimer = setTimeout(refreshGlyph, 120);
    });
    editor.onDidChangeModel(() => { refreshGlyph(); render(); });
    let lastWidth = 0;
    editor.onDidLayoutChange((lay) => {
        if (Math.abs(lay.contentWidth - lastWidth) < 8 || !tasks.size) return;
        lastWidth = lay.contentWidth;
        render();
    });

    editor.onMouseDown((e) => {
        const t = e.target;
        if (t?.type !== monaco.editor.MouseTargetType.GUTTER_GLYPH_MARGIN) return;
        const line = t.position?.lineNumber;
        const model = editor.getModel();
        if (!line || !model || !extractLineTask(model.getLineContent(line))) return;
        h.onSend?.(line);
    });

    // -- task lifecycle -------------------------------------------------------
    function anchorLine(task) {
        const r = task.model.isDisposed() ? null : task.model.getDecorationRange(task.anchor[0]);
        return r ? r.startLineNumber : task.line;
    }

    function addTask({ id, file, model, line, task }) {
        const anchor = model.deltaDecorations([], [{
            range: new monaco.Range(line, 1, line, 1),
            options: {
                isWholeLine: true,
                className: "ep-agent-line",
                stickiness: monaco.editor.TrackedRangeStickiness.NeverGrowsWhenTypingAtEdges,
            },
        }]);
        tasks.set(id, {
            id, file, model, line, task, anchor,
            state: "pending", answer: "", note: "Sent to the terminal agent - waiting for its answer...",
            highlights: [], edits: [], sentAt: Date.now(),
        });
        render();
    }

    function setState(id, state, { answer, note } = {}) {
        const t = tasks.get(id);
        if (!t) return;
        t.state = state;
        if (answer != null) t.answer = answer;
        if (note != null) t.note = note;
        // A finished task keeps the agent's edit summary but not "waiting...".
        else if (state !== "pending" && !t.edits.length) t.note = "";
        render();
    }

    /** Most recent unfinished-or-answered task for `file` (edits are attributed to it). */
    function taskForFile(file) {
        let best = null;
        for (const t of tasks.values()) {
            if (t.file !== file || t.state === "dismissed") continue;
            if (!best || t.sentAt > best.sentAt) best = t;
        }
        return best;
    }

    /** Called after an external (on-disk) edit was applied to `file`'s model. */
    function recordEdit(file, beforeText, afterText) {
        const t = taskForFile(file);
        if (!t || t.model.isDisposed()) return false;
        const blk = changedBlock(beforeText, afterText);
        if (!blk) return false;
        t.edits.push({ before: beforeText, after: afterText });
        if (blk.newEndLine >= blk.startLine) {
            const ids = t.model.deltaDecorations([], [{
                range: new monaco.Range(blk.startLine, 1, blk.newEndLine, 1),
                options: {
                    isWholeLine: true,
                    className: "ep-agent-edited",
                    linesDecorationsClassName: "ep-agent-edited-bar",
                    overviewRuler: { color: "#2e9b5a", position: monaco.editor.OverviewRulerLane.Left },
                },
            }]);
            t.highlights.push(...ids);
        }
        const n = Math.max(0, blk.newEndLine - blk.startLine + 1);
        t.note = `Agent edited ${file}: lines ${blk.startLine}-${Math.max(blk.startLine, blk.newEndLine)}`
            + ` (${n} line${n === 1 ? "" : "s"} now). Ctrl+Z undoes it like any edit.`;
        render();
        return true;
    }

    function clearHighlights(t) {
        if (!t.model.isDisposed() && t.highlights.length) t.model.deltaDecorations(t.highlights, []);
        t.highlights = [];
    }

    /** Undo every agent edit of this task as ONE new undoable edit. */
    function revert(id) {
        const t = tasks.get(id);
        if (!t || !t.edits.length || t.model.isDisposed()) return false;
        const first = t.edits[0].before;
        const last = t.edits[t.edits.length - 1].after;
        if (t.model.getValue() !== last) {
            h.notify?.("The file changed after the agent's edit - use Ctrl+Z to step back instead.", "warn");
            return false;
        }
        applyMinimalEdit(t.model, monaco, first);
        clearHighlights(t);
        t.edits = [];
        t.note = "Agent edit reverted (Ctrl+Z brings it back).";
        h.onReverted?.(t.file, t.model.getValue());
        render();
        return true;
    }

    function dismiss(id) {
        const t = tasks.get(id);
        if (!t) return;
        clearHighlights(t);
        if (!t.model.isDisposed()) t.model.deltaDecorations(t.anchor, []);
        t.state = "dismissed";
        tasks.delete(id);
        h.onDismiss?.(id);
        render();
    }

    // -- cards ------------------------------------------------------------------
    function card(t) {
        const root = el("div", `ep-agent-card ep-agent-${t.state}`);
        const head = el("div", "ep-agent-head");
        const badge = el("span", "ep-agent-badge",
            t.state === "pending" ? "✦ Agent - working" : t.state === "error" ? "✦ Agent - problem" : "✦ Agent answer");
        head.appendChild(badge);
        head.appendChild(el("span", "ep-agent-task", `"${t.task}"`));
        const actions = el("span", "ep-agent-actions");
        const button = (label, title, fn) => {
            const b = el("button", "ep-agent-btn", label);
            b.type = "button";
            b.title = title;
            // Monaco handles mousedown on its view; act there and stop it so
            // the click does not just move the caret.
            b.addEventListener("mousedown", (ev) => { ev.preventDefault(); ev.stopPropagation(); fn(); });
            return b;
        };
        if (t.edits.length) actions.appendChild(button("Revert agent edit", "Undo the agent's changes to this file (undoable)", () => revert(t.id)));
        if (t.state === "pending") actions.appendChild(button("Terminal", "Show the agent in the terminal", () => h.onShowTerminal?.()));
        actions.appendChild(button("Dismiss", "Close this card (keeps the code as it is)", () => dismiss(t.id)));
        head.appendChild(actions);
        root.appendChild(head);
        if (t.note) root.appendChild(el("div", "ep-agent-note", t.note));
        if (t.answer) root.appendChild(el("pre", "ep-agent-answer", t.answer));
        return root;
    }

    function cardLines(t) {
        const answerLines = t.answer ? t.answer.split("\n").length : 0;
        return Math.min(MAX_CARD_LINES, 2 + (t.note ? 1 : 0) + answerLines);
    }

    function render() {
        const model = editor.getModel();
        editor.changeViewZones((acc) => {
            for (const id of zoneIds) acc.removeZone(id);
            zoneIds = [];
            if (!model) return;
            // A zone is as wide as the SCROLLABLE content; size the card to the
            // visible width so its buttons are never scrolled out of view.
            const lay = editor.getLayoutInfo();
            const width = Math.max(220, lay.contentWidth - lay.verticalScrollbarWidth - 64);
            for (const t of tasks.values()) {
                if (t.model !== model) continue;
                // Monaco forces the zone node to width:100% of the scroll
                // width, so the card lives in a wrapper it does not touch.
                const node = el("div", "ep-agent-zone");
                const c = card(t);
                c.style.width = `${width}px`;
                node.appendChild(c);
                zoneIds.push(acc.addZone({
                    afterLineNumber: anchorLine(t),
                    heightInLines: cardLines(t),
                    domNode: node,
                    suppressMouseDown: false,
                }));
            }
        });
    }

    return {
        addTask, setState, recordEdit, revert, dismiss, render, refreshGlyph,
        hasTask: (id) => tasks.has(id),
        pendingCount: () => Array.from(tasks.values()).filter((t) => t.state === "pending").length,
    };
}
