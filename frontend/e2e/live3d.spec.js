// Live 3D WebGL smoke gate:
//  * page loads with zero console/WebGL errors,
//  * Run is blocked by the Pin Planner gate until every port has a pin,
//  * after auto-assigning defaults, Run reaches live co-simulation (pace pill),
//  * the 3D canvas keeps rendering while the board is active (FPS > 0),
//  * keyboard shortcut "1" (KEY1) drives a live input without errors,
//  * screenshots of both board profiles.
import { test, expect } from "@playwright/test";

test("live 3D board smoke", async ({ page }) => {
    const consoleErrors = [];
    page.on("console", (m) => { if (m.type() === "error") consoleErrors.push(m.text()); });
    page.on("pageerror", (e) => consoleErrors.push(String(e)));

    await page.goto("/");
    await expect(page.locator("#board-host canvas")).toBeVisible({ timeout: 30_000 });

    // Load an example design. The Pin Planner ships empty, and like a real
    // Quartus -> FPGA flow the 3D Devboard stays locked (overlay shown,
    // simulation controls disabled) until every port has a valid pin.
    const exampleSelect = page.locator("#tb-examples");
    await exampleSelect.selectOption({ index: 1 }).catch(() => {});
    await expect(page.locator("#board-pin-lock")).toBeVisible({ timeout: 30_000 });
    await expect(page.locator("#bpl-badge")).toContainText("pins configured");
    await expect(page.locator("#btn-sim-fast")).toBeDisabled();

    // Unlock with the board's default pin assignments, then simulate.
    await page.locator("#bpl-auto-defaults").click();
    await expect(page.locator(".toast").filter({ hasText: "3D Devboard unlocked" }))
        .toBeVisible({ timeout: 10_000 });
    await expect(page.locator("#board-pin-lock")).toBeHidden();
    await expect(page.locator("#btn-sim-fast")).toBeEnabled();
    await page.locator("#btn-sim-fast").click();

    // The live pill appears once the batch capture hands over to live mode.
    await expect(page.locator("#tb-live-pill")).toBeVisible({ timeout: 60_000 });

    // Quartus Tasks pane: once the batch capture hands over to live mode,
    // every stage shows a finished check (no spinner left running).
    await expect(page.locator(".tk-glyph.spin")).toHaveCount(0, { timeout: 30_000 });

    // Hold KEY1 (keyboard shortcut "1") — the live input must not error, and
    // the interactive board keeps rendering (FPS counter > 0; a static board
    // legitimately sleeps its loop, so check AFTER driving an input).
    await page.keyboard.down("1");
    await page.waitForTimeout(1500);
    const fps = await page.evaluate(
        () => window.__cyclone?.board?.stats?.()?.fps ?? 0,
    );
    expect(fps).toBeGreaterThan(0);
    await page.keyboard.up("1");

    // Screenshots of the active (A2.2) board.
    await page.screenshot({ path: "../docs/evidence/live-smoke-a22.png", fullPage: false });

    // Switch to the DE0-Nano profile and screenshot it too. The toolbar's
    // board <select> is hidden in the Quartus UI, so go through the app hook.
    const nanoValue = await page.locator("#tb-board-select").evaluate(
        (sel) => (Array.from(sel.options).find((o) => /de0-nano/i.test(o.value || o.text)) || {}).value || "",
    );
    if (nanoValue) {
        await page.evaluate((id) => window.__cyclone.selectBoard(id), nanoValue);
        await page.waitForTimeout(1500);
        await page.screenshot({ path: "../docs/evidence/live-smoke-de0nano.png", fullPage: false });
    }

    expect(consoleErrors).toEqual([]);
});
