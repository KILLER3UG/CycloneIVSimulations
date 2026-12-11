import { describe, expect, it } from "vitest";
import {
    buildAgentPrompt, buildLaunchCommand, changedBlock, commentStart, deliveryMode, extractLineTask,
    looksLikeAgentTui, looksLikeShellPrompt, newTaskId, oneLine, quoteForShell,
} from "./agentLine.js";

describe("commentStart / extractLineTask", () => {
    it("finds the comment after code", () => {
        const t = extractLineTask("    count <= count + 1;  --- why does this overflow?");
        expect(t).toEqual({ code: "    count <= count + 1;", task: "why does this overflow?", column: 26 });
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

describe("prompt building", () => {
    it("is a single line with file, line, task and answer path", () => {
        const p = buildAgentPrompt({
            task: "add a 2-FF\nsynchronizer", code: "if btn = '0' then", file: "buzz.vhd",
            absPath: "C:\\proj\\buzz.vhd", line: 12, answerPath: "C:\\proj\\.cyclone-agent\\answer-t1.md",
            topEntity: "buzz",
        });
        expect(p).not.toMatch(/[\r\n]/);
        expect(p).toContain("C:\\proj\\buzz.vhd line 12");
        expect(p).toContain("top-level entity buzz");
        expect(p).toContain('"add a 2-FF synchronizer"');
        expect(p).toContain("if btn = '0' then");
        expect(p).toContain("answer-t1.md");
    });

    it("oneLine strips control characters and caps length", () => {
        expect(oneLine("a\tb\u001b[31mc")).toBe("a b [31mc");
        expect(oneLine("x".repeat(50), 10)).toHaveLength(10);
    });

    it("task ids satisfy the backend pattern", () => {
        for (let i = 0; i < 50; i += 1) expect(newTaskId()).toMatch(/^[A-Za-z0-9_-]{4,64}$/);
    });
});

describe("shell detection and quoting", () => {
    it("recognizes shell prompts", () => {
        expect(looksLikeShellPrompt("Windows PowerShell\nPS C:\\proj> ")).toBe(true);
        expect(looksLikeShellPrompt("C:\\proj>")).toBe(true);
        expect(looksLikeShellPrompt("ace@pc:~/proj$ ")).toBe(true);
        expect(looksLikeShellPrompt("")).toBe(true);
    });

    it("treats an agent TUI as not-a-shell", () => {
        expect(looksLikeShellPrompt("╭────╮\n│ > │\n╰────╯\n  ? for shortcuts")).toBe(false);
        expect(looksLikeShellPrompt("PS C:\\proj> claude\n Welcome to Claude Code!\n>")).toBe(false);
    });

    it("picks launch vs type", () => {
        // The real ConPTY mirror right after startup: no visible PS prompt.
        expect(deliveryMode("shell ready · C:\\proj\nPowerShell 7.6.11\n")).toBe("launch");
        expect(deliveryMode("PS C:\\proj> ")).toBe("launch");
        expect(deliveryMode("PS C:\\proj> claude\n✻ Welcome to Claude Code!\n> \n  ? for shortcuts")).toBe("type");
        expect(deliveryMode(">_ OpenAI Codex (v0.40)\n▌")).toBe("type");
        // Agent exited back to the shell: its old banner must not count.
        expect(looksLikeAgentTui("Welcome to Claude Code!\n? for shortcuts\nPS C:\\proj> ")).toBe(false);
        // Unknown output: launching is the safe default.
        expect(deliveryMode("some build output\nDone.")).toBe("launch");
    });

    it("quotes per shell", () => {
        expect(quoteForShell("it's", "powershell")).toBe("'it''s'");
        expect(quoteForShell("it's", "gitbash")).toBe("'it'\\''s'");
        expect(quoteForShell('say "hi" 100%', "cmd")).toBe("\"say 'hi' 100 percent\"");
        expect(buildLaunchCommand("", "fix it", "powershell")).toBe("claude 'fix it'");
        expect(buildLaunchCommand("codex", "fix it", "powershell")).toBe("codex 'fix it'");
    });
});

describe("changedBlock", () => {
    it("returns null for equal texts", () => {
        expect(changedBlock("a\nb", "a\nb")).toBeNull();
    });

    it("finds a modified middle line", () => {
        expect(changedBlock("a\nb\nc", "a\nB\nc")).toEqual({ startLine: 2, oldEndLine: 2, newEndLine: 2, text: "B" });
    });

    it("handles inserted lines", () => {
        expect(changedBlock("a\nc", "a\nb1\nb2\nc")).toEqual({ startLine: 2, oldEndLine: 1, newEndLine: 3, text: "b1\nb2" });
    });

    it("handles deleted lines", () => {
        expect(changedBlock("a\nb\nc", "a\nc")).toEqual({ startLine: 2, oldEndLine: 2, newEndLine: 1, text: "" });
    });

    it("handles edits at both ends as one block", () => {
        const blk = changedBlock("x\nm\ny", "X\nm\nY");
        expect(blk).toEqual({ startLine: 1, oldEndLine: 3, newEndLine: 3, text: "X\nm\nY" });
    });
});
