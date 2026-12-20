// agentLineUi.js — Monaco side of the quiet "---" line → agent feature.
//
// * Text from a "---" marker to the end of its line is faded almost
//   invisible, except on the line the cursor is on, so requests to the agent
//   stay out of the way of the code. Ordinary "--" comments are untouched.
// * Edits the agent makes on disk arrive through the workspace watcher and
//   are applied with applyMinimalEdit() as ONE undo step (Ctrl+Z reverts).

import { agentMarkerColumn, extractLineTask } from "../agentLine.js";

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

/**
 * Remove a "---" request comment from `line` (1-based) in `model` immediately
 * as a single undoable edit. Keeps any code before the "---" marker; if the
 * line held only the "---" comment, deletes the entire line cleanly.
 * Returns true when the model was edited.
 */
export function removeLineTask(model, monaco, line) {
    if (!model || !monaco) return false;
    const count = model.getLineCount();
    if (line < 1 || line > count) return false;
    const text = model.getLineContent(line);
    const parsed = extractLineTask(text);
    if (!parsed) return false;
    let range;
    if (parsed.code) {
        range = new monaco.Range(line, parsed.code.length + 1, line, text.length + 1);
    } else if (line < count) {
        range = new monaco.Range(line, 1, line + 1, 1);
    } else if (line > 1) {
        const prevEnd = model.getLineMaxColumn(line - 1);
        range = new monaco.Range(line - 1, prevEnd, line, text.length + 1);
    } else {
        range = new monaco.Range(1, 1, 1, text.length + 1);
    }
    model.pushStackElement();
    model.pushEditOperations([], [{ range, text: "" }], () => null);
    model.pushStackElement();
    return true;
}

/**
 * Fade every "---" request on the visible model, except on the cursor line.
 * Decorations are recomputed on content, cursor and model changes (cheap: one
 * pass over the lines, debounced for typing in big files).
 */
export function createAgentLineFade(editor, monaco) {
    const fade = editor.createDecorationsCollection([]);
    let timer = 0;

    function refresh() {
        timer = 0;
        const model = editor.getModel();
        if (!model) { fade.clear(); return; }
        const cursorLine = editor.hasTextFocus?.() === false ? -1 : (editor.getPosition()?.lineNumber ?? -1);
        const marks = [];
        const count = model.getLineCount();
        for (let ln = 1; ln <= count; ln += 1) {
            if (ln === cursorLine) continue;
            const text = model.getLineContent(ln);
            const col = agentMarkerColumn(text);
            if (col < 1) continue;
            marks.push({
                range: new monaco.Range(ln, col, ln, text.length + 1),
                options: { inlineClassName: "ep-agent-ghost", stickiness: 1 },
            });
        }
        fade.set(marks);
    }

    const schedule = (delay = 0) => {
        if (timer) clearTimeout(timer);
        timer = setTimeout(refresh, delay);
    };
    editor.onDidChangeModelContent?.(() => schedule(60));
    editor.onDidChangeCursorPosition?.(() => schedule(0));
    editor.onDidChangeModel?.(() => schedule(0));
    editor.onDidFocusEditorText?.(() => schedule(0));
    editor.onDidBlurEditorText?.(() => schedule(0));
    schedule(0);
    return { refresh };
}
