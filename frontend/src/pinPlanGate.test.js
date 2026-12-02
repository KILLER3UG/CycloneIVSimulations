import { describe, expect, it } from "vitest";
import { evaluateBoardPinGate, pinPlanHasAssignments } from "./pinPlanGate.js";
import { exportPlannerToQsf, parseEntitiesWithPorts } from "./pinPlanner.js";

describe("pinPlanHasAssignments", () => {
    it("is false for an untouched/empty Pin Planner", () => {
        expect(pinPlanHasAssignments(null)).toBe(false);
        expect(pinPlanHasAssignments(undefined)).toBe(false);
        expect(pinPlanHasAssignments({})).toBe(false);
        expect(pinPlanHasAssignments({ qsfText: "", validation: { assignedCount: 0 } })).toBe(false);
        expect(pinPlanHasAssignments({ qsfText: "  " })).toBe(false);
    });

    it("is false for the header-only QSF a fresh planner produces", () => {
        // exportPlannerToQsf always emits a header even with zero assignments;
        // the gate must see through it (this is the exact empty-planner bug).
        const [ent] = parseEntitiesWithPorts(
            `entity demo is port (clk : in bit; led : out bit); end entity demo;`,
            "demo.vhd",
        );
        const qsfText = exportPlannerToQsf("demo", [{ nodeName: "clk", portName: "clk", width: 1 }], {}, "EP4CE6E22C8");
        expect(qsfText).toContain("set_global_assignment");
        expect(qsfText).not.toContain("set_location_assignment");
        expect(pinPlanHasAssignments({ qsfText, validation: { assignedCount: 0 } })).toBe(false);
    });

    it("is true when a QSF body carries location assignments", () => {
        expect(pinPlanHasAssignments({
            qsfText: "set_location_assignment PIN_110 -to buzzerb",
        })).toBe(true);
        expect(pinPlanHasAssignments({
            qsfText: [
                `set_global_assignment -name FAMILY "Cyclone IV E"`,
                "set_location_assignment PIN_88 -to btn1",
                'set_instance_assignment -name IO_STANDARD "3.3-V LVTTL" -to btn1',
            ].join("\n"),
        })).toBe(true);
    });

    it("is true when the planner validated assignments", () => {
        expect(pinPlanHasAssignments({ validation: { assignedCount: 3 } })).toBe(true);
    });
});

describe("evaluateBoardPinGate", () => {
    const mkNodes = (names) => names.map((nodeName) => ({ nodeName, portName: nodeName, width: 1 }));

    it("locks the board when no entity/ports exist", () => {
        const res = evaluateBoardPinGate({ nodes: [], validation: { assignedCount: 0, errors: [] } });
        expect(res.allowed).toBe(false);
        expect(res.reason).toBe("no-entity");
    });

    it("locks the board when zero or only some pins are assigned", () => {
        const nodes = mkNodes(["clk", "s1", "led1"]);
        const partial = evaluateBoardPinGate({
            entity: { name: "demo" },
            nodes,
            validation: {
                assignedCount: 1,
                unassignedCount: 2,
                errors: [],
                validByNode: new Map([["clk", "PIN_23"]]),
            },
        });
        expect(partial.allowed).toBe(false);
        expect(partial.reason).toBe("unassigned");
        expect(partial.assigned).toBe(1);
        expect(partial.total).toBe(3);
        expect(partial.missingNodes).toEqual(["s1", "led1"]);
    });

    it("locks the board when pin validation reports conflicts or errors", () => {
        const nodes = mkNodes(["s1", "s2"]);
        const res = evaluateBoardPinGate({
            entity: { name: "demo" },
            nodes,
            validation: {
                assignedCount: 2,
                unassignedCount: 0,
                errors: [{ message: "Duplicate pin conflict: PIN_88" }],
                validByNode: new Map([["s1", "PIN_88"]]),
            },
        });
        expect(res.allowed).toBe(false);
        expect(res.reason).toBe("errors");
        expect(res.errorCount).toBe(1);
    });

    it("unlocks the board only when every port has a valid, conflict-free pin", () => {
        const nodes = mkNodes(["clk", "s1", "led1"]);
        const ok = evaluateBoardPinGate({
            entity: { name: "demo" },
            nodes,
            validation: {
                assignedCount: 3,
                unassignedCount: 0,
                errors: [],
                validByNode: new Map([["clk", "PIN_23"], ["s1", "PIN_88"], ["led1", "PIN_87"]]),
            },
        });
        expect(ok.allowed).toBe(true);
        expect(ok.reason).toBe("ok");
        expect(ok.assigned).toBe(3);
        expect(ok.total).toBe(3);
        expect(ok.missingNodes).toEqual([]);
    });
});
