import { describe, expect, it } from "vitest";
import {
    agentMarkerColumn, buildQuietPrompt, commentStart, extractLineTask, findLineTask, formatPinTable, lineDelta, oneLine,
} from "./agentLine.js";
import { removeLineTask } from "./ui/agentLineUi.js";

describe("commentStart / extractLineTask", () => {
    it("finds the comment after code", () => {
        const t = extractLineTask("    count <= count + 1;  --- why does this overflow?");
        expect(t).toEqual({
            code: "    count <= count + 1;",
            task: "why does this overflow?",
            column: 26,
            rawRequest: "--- why does this overflow?",
        });
    });

    it("ignores -- inside a string literal", () => {
        expect(commentStart('report "a -- b";')).toBe(-1);
        expect(extractLineTask('report "a --- b"; --- explain this')?.task).toBe("explain this");
        expect(extractLineTask('report "--- not me";')).toBeNull();
        expect(commentStart('x <= "--""--"; -- t')).toBe(15);
    });

    it("never treats an ordinary -- comment as a request", () => {
        expect(extractLineTask("count <= count + 1;  -- why does this overflow?")).toBeNull();
        expect(extractLineTask("-- just a comment")).toBeNull();
        expect(extractLineTask("-- note --- not a request either")).toBeNull();
    });

    it("rejects lines without a task", () => {
        expect(extractLineTask("led <= sw;")).toBeNull();
        expect(extractLineTask("---")).toBeNull();
        expect(extractLineTask("-----------------------------")).toBeNull();
        expect(extractLineTask("-- ======== ")).toBeNull();
    });

    it("strips extra leading dashes", () => {
        expect(extractLineTask("--- add a debouncer")?.task).toBe("add a debouncer");
        expect(extractLineTask("---- add a debouncer")?.task).toBe("add a debouncer");
    });

    it("minus signs in arithmetic are not comments", () => {
        expect(extractLineTask("y <= a - b - 1;")).toBeNull();
    });
});

describe("findLineTask", () => {
    it("prefers the cursor line, otherwise finds the nearest --- anywhere in the file", () => {
        const lines = [
            "--- top request",
            "library ieee;",
            "entity top is end;",
            "--- bottom request",
        ];
        expect(findLineTask(lines, 1)?.task).toBe("top request");
        expect(findLineTask(lines, 2)?.task).toBe("top request");
        expect(findLineTask(lines, 3)?.task).toBe("bottom request");
        expect(findLineTask(lines, 4)?.task).toBe("bottom request");
        expect(findLineTask(["library ieee;", "-- plain comment"], 1)).toBeNull();
    });
});

describe("removeLineTask", () => {
    function makeFakeModel(text) {
        let lines = text.split("\n");
        const monaco = {
            Range: class Range {
                constructor(sl, sc, el, ec) { this.sl = sl; this.sc = sc; this.el = el; this.ec = ec; }
            },
        };
        const model = {
            getLineCount: () => lines.length,
            getLineContent: (n) => lines[n - 1],
            getLineMaxColumn: (n) => lines[n - 1].length + 1,
            getValue: () => lines.join("\n"),
            pushStackElement: () => {},
            pushEditOperations: (_sel, edits) => {
                for (const { range: r, text: ins } of edits) {
                    const before = lines[r.sl - 1].slice(0, r.sc - 1);
                    const after = lines[r.el - 1].slice(r.ec - 1);
                    lines.splice(r.sl - 1, r.el - r.sl + 1, ...(before + ins + after).split("\n"));
                }
            },
        };
        return { model, monaco };
    }

    it("strips inline --- comment while preserving code before it", () => {
        const { model, monaco } = makeFakeModel("begin\n  led <= x;  --- invert\nend;");
        expect(removeLineTask(model, monaco, 2)).toBe(true);
        expect(model.getValue()).toBe("begin\n  led <= x;\nend;");
    });

    it("deletes a standalone --- line cleanly (middle, last, or only line)", () => {
        const mid = makeFakeModel("begin\n  --- rewrite whole file\nend;");
        expect(removeLineTask(mid.model, mid.monaco, 2)).toBe(true);
        expect(mid.model.getValue()).toBe("begin\nend;");

        const last = makeFakeModel("begin\n--- at end");
        expect(removeLineTask(last.model, last.monaco, 2)).toBe(true);
        expect(last.model.getValue()).toBe("begin");

        const only = makeFakeModel("--- build a counter");
        expect(removeLineTask(only.model, only.monaco, 1)).toBe(true);
        expect(only.model.getValue()).toBe("");
    });
});

describe("agentMarkerColumn (what gets faded)", () => {
    it("marks a request from its three dashes, even before any text is typed", () => {
        expect(agentMarkerColumn("led <= x; --- fix polarity")).toBe(11);
        expect(agentMarkerColumn("    ---")).toBe(5);
        expect(agentMarkerColumn("---fix")).toBe(1);
    });

    it("leaves ordinary comments, separators and strings alone", () => {
        expect(agentMarkerColumn("a <= b; -- plain comment")).toBe(-1);
        expect(agentMarkerColumn("-----------------")).toBe(-1);
        expect(agentMarkerColumn("---- section ----")).toBe(-1);
        expect(agentMarkerColumn('report "--- not a comment";')).toBe(-1);
        expect(agentMarkerColumn("")).toBe(-1);
    });
});

describe("quiet prompt", () => {
    it("is a single line instructing whole-file editing regardless of marker position", () => {
        const p = buildQuietPrompt({
            task: "add a 2-FF\nsynchronizer", code: "if btn = '0' then", file: "buzz.vhd",
            absPath: "C:\\proj\\buzz.vhd", line: 12, topEntity: "buzz",
        });
        expect(p).not.toMatch(/[\r\n]/);
        expect(p).toContain("C:\\proj\\buzz.vhd");
        expect(p).toContain("request written at line 12");
        expect(p).toContain("top-level entity buzz");
        expect(p).toContain('"add a 2-FF synchronizer"');
        expect(p).toContain("if btn = '0' then");
        expect(p).toContain("Read the entire file C:\\proj\\buzz.vhd");
        expect(p).toContain("applies to the whole file C:\\proj\\buzz.vhd");
        expect(p).not.toContain("Keep unrelated code unchanged");
    });

    it("oneLine strips control characters and caps length", () => {
        expect(oneLine("a\tb\u001b[31mc")).toBe("a b [31mc");
        expect(oneLine("x".repeat(50), 10)).toHaveLength(10);
    });
});

describe("quiet prompt pins", () => {
    const pins = [{ role: "led", label: "led1", pin: "P_87" }, { role: "key", label: "KEY1", pin: "P_88" }];

    it("carries the pin table and the .qsf rules", () => {
        const p = buildQuietPrompt({ task: "fix leds", file: "a.vhd", line: 3, pins, boardName: "RZ-EasyFPGA A2.2" });
        expect(formatPinTable(pins)).toBe("led1=P_87; KEY1=P_88");
        expect(p).toContain("Board pin table: led1=P_87; KEY1=P_88.");
        expect(p).toContain("set_location_assignment PIN_<number> -to port");
        expect(p).toContain("active-low");
    });

    it("does not claim RZ facts for another board", () => {
        const p = buildQuietPrompt({ task: "x", file: "a.vhd", line: 1, pins, boardName: "DE0-Nano" });
        expect(p).toContain("Board: DE0-Nano.");
        expect(p).not.toContain("RZ-EasyFPGA");
    });
});

describe("lineDelta", () => {
    it("counts changed lines, ignoring line endings", () => {
        expect(lineDelta("a\nb\nc\n", "a\nB\nc\n")).toEqual({ added: 1, removed: 1 });
        expect(lineDelta("a\r\nb\r\n", "a\nb\nc\n")).toEqual({ added: 1, removed: 0 });
        expect(lineDelta("same", "same")).toEqual({ added: 0, removed: 0 });
    });
});
