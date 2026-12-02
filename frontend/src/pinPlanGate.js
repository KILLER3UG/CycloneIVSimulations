// pinPlanGate.js — strictPins gating for the Pin Planner.
//
// With an untouched Pin Planner (no QSF, no assignments) the backend must be
// free to resolve board pins from port names (buzzerb→PIN_110, btn1→PIN_88,
// …).  strictPins=true would wipe that alias map and mute the whole board, so
// it is only sent when the user actually assigned pins.
//
// Note: exportPlannerToQsf() always emits a QSF header (FAMILY/DEVICE/
// TOP_LEVEL_ENTITY), so bare qsfText truthiness would ALWAYS be true and the
// gate would never open the auto-alias path.  Assignments are therefore
// detected by the validated count or by an actual set_location_assignment
// line in the generated QSF body.
const LOCATION_RE = /set_location_assignment\s+\S+\s+-to\s+\S+/;

export function pinPlanHasAssignments(pinPlan) {
    if ((pinPlan?.validation?.assignedCount || 0) > 0) return true;
    return LOCATION_RE.test(String(pinPlan?.qsfText || ""));
}

/**
 * Decide whether the 3D Devboard may be accessed/simulated for the active
 * design. Like a physical Quartus Prime -> FPGA workflow, the board stays
 * locked until the top-level entity has ports and EVERY port/bit has a valid,
 * conflict-free pin assignment in the Pin Planner.
 */
export function evaluateBoardPinGate(pinPlan) {
    const nodes = Array.isArray(pinPlan?.nodes) ? pinPlan.nodes : [];
    const total = nodes.length;
    const entityName = String(pinPlan?.entity?.name || "");
    const validation = pinPlan?.validation || {};
    const validByNode = validation.validByNode instanceof Map ? validation.validByNode : null;
    const errors = Array.isArray(validation.errors) ? validation.errors : [];

    if (total === 0) {
        return {
            allowed: false,
            reason: "no-entity",
            entityName,
            assigned: 0,
            total: 0,
            missingNodes: [],
            errorCount: 0,
            firstError: "",
            summary: "Open or write a VHDL/Verilog design with ports, then assign pins in Pin Planner.",
        };
    }

    const missingNodes = [];
    for (const n of nodes) {
        const hasValid = validByNode
            ? validByNode.has(n.nodeName)
            : Boolean(String(pinPlan?.assignments?.[n.nodeName]?.location || "").trim());
        if (!hasValid) missingNodes.push(n.nodeName);
    }

    const assigned = Number.isFinite(validation.assignedCount)
        ? Number(validation.assignedCount)
        : (total - missingNodes.length);

    if (errors.length > 0) {
        const firstError = String(errors[0]?.message || errors[0] || "Invalid pin assignment");
        return {
            allowed: false,
            reason: "errors",
            entityName,
            assigned,
            total,
            missingNodes,
            errorCount: errors.length,
            firstError,
            summary: `${errors.length} pin assignment error${errors.length > 1 ? "s" : ""} must be fixed before accessing the board.`,
        };
    }

    if (missingNodes.length > 0 || assigned < total) {
        const rem = Math.max(missingNodes.length, total - assigned);
        return {
            allowed: false,
            reason: "unassigned",
            entityName,
            assigned,
            total,
            missingNodes,
            errorCount: 0,
            firstError: "",
            summary: `${assigned}/${total} pins configured — assign the remaining ${rem} port${rem > 1 ? "s" : ""} in Pin Planner to unlock the 3D Devboard.`,
        };
    }

    return {
        allowed: true,
        reason: "ok",
        entityName,
        assigned: total,
        total,
        missingNodes: [],
        errorCount: 0,
        firstError: "",
        summary: `${total}/${total} pins configured`,
    };
}
