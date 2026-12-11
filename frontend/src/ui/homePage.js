// homePage.js — Quartus Prime "Home" start page (blue page with Recent
// Projects, New Project Wizard / Open Project and the resource tiles).

import { icon } from "./icons.js";

const RECENT_KEY = "c4_recent_projects";
const CLOSE_AFTER_LOAD_KEY = "c4_home_close_after_load";
const HIDE_KEY = "c4_home_hidden";
const MAX_RECENT = 8;

function esc(s) {
    return String(s ?? "").replace(/[&<>"']/g, (ch) => (
        { "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[ch]
    ));
}

function readJson(key, fallback) {
    try {
        const raw = localStorage.getItem(key);
        return raw == null ? fallback : JSON.parse(raw);
    } catch {
        return fallback;
    }
}

function writeJson(key, value) {
    try { localStorage.setItem(key, JSON.stringify(value)); } catch { /* ignore */ }
}

/** Recent projects, newest first: [{ dir, name }]. */
export function loadRecentProjects() {
    const list = readJson(RECENT_KEY, []);
    return Array.isArray(list) ? list.filter((p) => p && typeof p.dir === "string" && p.dir) : [];
}

/** Move/insert a project at the top of the recent list (deduped by dir). */
export function addRecentProject(list, dir, name) {
    const norm = String(dir || "").replace(/\\/g, "/").replace(/\/+$/, "");
    if (!norm) return list || [];
    const key = norm.toLowerCase();
    const projName = String(name || norm.split("/").pop() || "design");
    const rest = (list || []).filter((p) => String(p.dir).replace(/\\/g, "/").replace(/\/+$/, "").toLowerCase() !== key);
    return [{ dir: norm, name: projName }, ...rest].slice(0, MAX_RECENT);
}

export function homeHiddenAtStartup() {
    return readJson(HIDE_KEY, false) === true;
}

export function closeHomeAfterLoad() {
    return readJson(CLOSE_AFTER_LOAD_KEY, true) !== false;
}

const TILES = [
    { act: "shortcuts", label: "Documentation", icon: "qRepDoc" },
    { act: "examples", label: "Training", icon: "qCompile" },
    { act: "settings", label: "Support", icon: "qSettings" },
    { act: "about", label: "What's New", icon: "globe" },
    { act: "update", label: "Notifications", icon: "qHelpBubble" },
];

/**
 * @param {HTMLElement} root
 * @param {{ onOpenRecent: (dir: string) => void, onAction: (act: string) => void }} h
 */
export function createHomePage(root, h) {
    root.classList.add("home-page");
    root.innerHTML = `
        <div class="hp-main">
            <h2 class="hp-title">Recent Projects</h2>
            <ul class="hp-recent" id="hp-recent"></ul>
            <div class="hp-big-row">
                <button type="button" class="hp-big" data-home-act="new-project">
                    <span class="hp-big-ico">${icon("qProjNew")}</span><span>New Project Wizard</span>
                </button>
                <button type="button" class="hp-big" data-home-act="open-project">
                    <span class="hp-big-ico">${icon("qProjOpen")}</span><span>Open Project</span>
                </button>
            </div>
            <div class="hp-tile-row">
                ${TILES.map((t) => `
                    <button type="button" class="hp-tile" data-home-act="${t.act}">
                        <span class="hp-tile-ico">${icon(t.icon)}</span><span class="hp-tile-lbl">${t.label}</span>
                    </button>`).join("")}
            </div>
        </div>
        <div class="hp-foot">
            <label class="hp-check"><input type="checkbox" id="hp-close-after"> Close page after project load</label>
            <label class="hp-check"><input type="checkbox" id="hp-hide"> Don't show this screen again</label>
            <span class="hp-brand" aria-hidden="true">intel</span>
        </div>
    `;

    const listEl = root.querySelector("#hp-recent");
    const closeAfterEl = root.querySelector("#hp-close-after");
    const hideEl = root.querySelector("#hp-hide");
    closeAfterEl.checked = closeHomeAfterLoad();
    hideEl.checked = homeHiddenAtStartup();
    closeAfterEl.addEventListener("change", () => writeJson(CLOSE_AFTER_LOAD_KEY, closeAfterEl.checked));
    hideEl.addEventListener("change", () => writeJson(HIDE_KEY, hideEl.checked));

    function render() {
        const list = loadRecentProjects();
        listEl.innerHTML = list.length
            ? list.map((p) => {
                const file = `${p.name}.qpf`;
                return `<li><button type="button" class="hp-recent-item" data-recent="${esc(p.dir)}" title="Open ${esc(p.dir)}">
                    <span class="hp-recent-ico">${icon("qFileAbc")}</span>
                    <b>${esc(file)}</b> <span class="hp-recent-path">(${esc(`${p.dir}/${file}`)})</span>
                </button></li>`;
            }).join("")
            : `<li class="hp-recent-empty">No recent projects — use Open Project or New Project Wizard.</li>`;
    }

    root.addEventListener("click", (e) => {
        const rec = e.target.closest("[data-recent]");
        if (rec) { h.onOpenRecent(rec.dataset.recent); return; }
        const act = e.target.closest("[data-home-act]");
        if (act) h.onAction(act.dataset.homeAct);
    });

    function remember(dir, name) {
        writeJson(RECENT_KEY, addRecentProject(loadRecentProjects(), dir, name));
        render();
    }

    render();
    return { render, remember, root };
}
