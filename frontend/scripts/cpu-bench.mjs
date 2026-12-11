// cpu-bench.mjs — UI CPU cost while a design runs in live mode.
// Usage: node scripts/cpu-bench.mjs [baseUrl] [design.vhd] [seconds]
// Reports Chrome main-thread time (script/layout/style/task) per wall second,
// live frames per second and the backend server + GHDL CPU if psutil-style
// numbers are not available (frontend-only metric).
import puppeteer from "puppeteer-core";
import { spawn, spawnSync } from "node:child_process";
import { existsSync, mkdtempSync, readFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, basename, resolve } from "node:path";

const EXE = [
    "C:/Program Files/Google/Chrome/Application/chrome.exe",
    "C:/Program Files (x86)/Google/Chrome/Application/chrome.exe",
    process.env.LOCALAPPDATA + "/Google/Chrome/Application/chrome.exe",
].find((p) => existsSync(p));
const BASE = process.argv[2] || "http://127.0.0.1:8080/";
const DESIGN = resolve(process.argv[3] || "../examples/sevseg_4tube.vhd");
const SECS = Number(process.argv[4] || 8);
const PORT = 9300 + Math.floor(Math.random() * 500);
const profileDir = mkdtempSync(join(tmpdir(), "cpu-bench-"));
const wait = (ms) => new Promise((r) => setTimeout(r, ms));
process.on("exit", () => {
    const ps = `Get-CimInstance Win32_Process -Filter "Name='chrome.exe'" | Where-Object { $_.CommandLine -match '${basename(profileDir)}' } | ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }`;
    try { spawnSync("powershell", ["-NoProfile", "-Command", ps], { stdio: "ignore" }); } catch { /* ignore */ }
});
const child = spawn(EXE, [
    "--headless=new", `--remote-debugging-port=${PORT}`, `--user-data-dir=${join(profileDir, "p")}`,
    "--no-first-run", "--autoplay-policy=no-user-gesture-required",
    "--enable-unsafe-swiftshader", "--use-angle=swiftshader", "--enable-webgl", "--ignore-gpu-blocklist",
    "--window-size=1440,900", "about:blank",
], { stdio: "ignore", detached: true });
child.unref();
for (let i = 0; i < 60; i += 1) {
    await wait(500);
    try { if ((await fetch(`http://127.0.0.1:${PORT}/json/version`)).ok) break; } catch { /* not yet */ }
}
const browser = await puppeteer.connect({ browserURL: `http://127.0.0.1:${PORT}`, defaultViewport: { width: 1440, height: 900 } });
const page = await browser.newPage();
await page.goto(BASE, { waitUntil: "domcontentloaded", timeout: 60000 });
await page.waitForFunction(() => window.__cyclone?.board && window.__cyclone?.state, { timeout: 60000 });
const src = readFileSync(DESIGN, "utf8");
const top = /entity\s+(\w+)\s+is/i.exec(src)[1];
await page.evaluate(({ s, t }) => {
    const c = window.__cyclone;
    c.editor.setFiles([{ name: "design.vhd", content: s }], false);
    c.editor.setPinnedTop("design.vhd", t);
    document.querySelector('[data-tab="pinmap"]')?.click();
    document.querySelector("#pp-clear")?.click();
    document.querySelector("#pp-defaults")?.click();
}, { s: src, t: top });
await page.click("#tb-compile");
await page.waitForFunction(() => window.__cyclone.state.liveActive === true && window.__cyclone.state.liveFrames > 20,
    { timeout: 180000 });
await wait(2000);
const cdp = await page.target().createCDPSession();
await cdp.send("Performance.enable");
const m = async () => Object.fromEntries((await cdp.send("Performance.getMetrics")).metrics.map((x) => [x.name, x.value]));
const f0 = await page.evaluate(() => window.__cyclone.state.liveFrames);
const a = await m();
await wait(SECS * 1000);
const b = await m();
const f1 = await page.evaluate(() => window.__cyclone.state.liveFrames);
if (process.env.PROFILE) {
    await cdp.send("Profiler.enable");
    await cdp.send("Profiler.start");
    await wait(5000);
    const { profile } = await cdp.send("Profiler.stop");
    const self = new Map();
    const dtMap = new Map();
    const ids = profile.samples || [];
    const deltas = profile.timeDeltas || [];
    const byId = new Map(profile.nodes.map((n) => [n.id, n]));
    ids.forEach((id, i) => dtMap.set(id, (dtMap.get(id) || 0) + (deltas[i] || 0)));
    for (const [id, us] of dtMap) {
        const n = byId.get(id);
        const cf = n.callFrame;
        const key = `${cf.functionName || "(anon)"} ${cf.url.split("/").pop()}:${cf.lineNumber + 1}`;
        self.set(key, (self.get(key) || 0) + us);
    }
    [...self.entries()].sort((x, y) => y[1] - x[1]).slice(0, 25)
        .forEach(([k, us]) => console.log(`  ${(us / 50000).toFixed(1).padStart(5)}%  ${k}`));
}
const pct = (k) => ((b[k] - a[k]) / SECS * 100).toFixed(1);
console.log(`${basename(DESIGN)}: frames/s=${((f1 - f0) / SECS).toFixed(1)} task=${pct("TaskDuration")}% script=${pct("ScriptDuration")}% layout=${pct("LayoutDuration")}% style=${pct("RecalcStyleDuration")}%`);
await browser.disconnect();
process.exit(0);
