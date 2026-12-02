// materials.js — PBR material set + lighting for the board scene.
// Board material colours never change with theme; only background/ground do.

import * as THREE from "three";
import { RoomEnvironment } from "three/examples/jsm/environments/RoomEnvironment.js";

/** Default solder-mask colour: RZ-EasyFPGA A2.2 deep matte charcoal. */
export const DEFAULT_PCB_COLOR = "#111315";

function shadeHex(hex, factor) {
    const r = Math.max(0, Math.min(255, Math.round(((hex >> 16) & 0xff) * factor)));
    const g = Math.max(0, Math.min(255, Math.round(((hex >> 8) & 0xff) * factor)));
    const b = Math.max(0, Math.min(255, Math.round((hex & 0xff) * factor)));
    return (r << 16) | (g << 8) | b;
}

/** Read layout3d.pcbColor from either the wrapped or the flattened profile. */
export function pcbColorHex(profile = null) {
    const board = (profile && (profile.board || profile)) || {};
    const raw = board.layout3d?.pcbColor || profile?.layout3d?.pcbColor || DEFAULT_PCB_COLOR;
    if (typeof raw === "number") return raw;
    const parsed = parseInt(String(raw).trim().replace(/^#/, ""), 16);
    return Number.isFinite(parsed) ? parsed : parseInt(DEFAULT_PCB_COLOR.slice(1), 16);
}

export function pcbColorCss(profile = null) {
    return `#${pcbColorHex(profile).toString(16).padStart(6, "0")}`;
}

/** Re-apply the active board colour after a live board switch. */
export function applyPcbColor(mats, profile = null) {
    const hex = pcbColorHex(profile);
    if (mats?.pcbTop) mats.pcbTop.color.setHex(hex);
    if (mats?.pcbSide) mats.pcbSide.color.setHex(shadeHex(hex, 0.55));
    return hex;
}

export function createMaterials(profile = null) {
    const physical = (opts) => new THREE.MeshPhysicalMaterial(opts);
    const pcbHex = pcbColorHex(profile);

    return {
        // PCB (map is assigned by pcb.js silkscreen atlas). Deep matte charcoal:
        // low metalness/clearcoat and a cool environment so the black stays
        // black and the white silkscreen stays crisp (no grey wash).
        pcbTop: physical({
            color: pcbHex, roughness: 0.7, metalness: 0.04,
            clearcoat: 0.1, clearcoatRoughness: 0.7, envMapIntensity: 0.12,
        }),
        pcbSide: new THREE.MeshStandardMaterial({ color: shadeHex(pcbHex, 0.55), roughness: 0.78, metalness: 0.04 }),

        // metals
        gold: physical({ color: 0xd8b04a, metalness: 1.0, roughness: 0.28, envMapIntensity: 1.15 }),
        goldDark: physical({ color: 0xa8842e, metalness: 1.0, roughness: 0.4, envMapIntensity: 0.9 }),
        brass: physical({ color: 0xb99244, metalness: 1.0, roughness: 0.34, envMapIntensity: 1.0 }),
        silver: physical({ color: 0xc9cdd2, metalness: 1.0, roughness: 0.3, envMapIntensity: 1.1 }),
        steel: physical({ color: 0x9aa0a6, metalness: 0.9, roughness: 0.42, envMapIntensity: 0.9 }),

        // plastics / epoxy
        plasticBlack: physical({ color: 0x15171a, roughness: 0.55, metalness: 0.04, clearcoat: 0.12, clearcoatRoughness: 0.6, envMapIntensity: 0.3 }),
        // EQFP packages read dark grey (lighter than the PCB) in the photos
        chipBlack: physical({ color: 0x1a1c20, roughness: 0.46, metalness: 0.05, clearcoat: 0.22, clearcoatRoughness: 0.5, envMapIntensity: 0.35 }),
        // White connectors: envMapIntensity clamped to the black plastics so
        // key-lit faces stay under the bloom threshold — crisp matte parts,
        // no white halo (only the hardware emissives glow).
        plasticWhite: physical({ color: 0xe9e7df, roughness: 0.5, metalness: 0.0, envMapIntensity: 0.3 }),
        // photo headers are saturated warm yellow
        headerYellow: physical({ color: 0xf0c11c, roughness: 0.52, metalness: 0.0 }),
        red: physical({ color: 0xc42b1f, roughness: 0.42, metalness: 0.0, clearcoat: 0.3, clearcoatRoughness: 0.45 }),
        // VGA hood: vivid medium blue (vendor photo)
        blue: physical({ color: 0x1a6ad0, roughness: 0.42, metalness: 0.0, clearcoat: 0.3, clearcoatRoughness: 0.4 }),
        darkEpoxy: physical({ color: 0x24272b, roughness: 0.55, metalness: 0.02, envMapIntensity: 0.3 }),

        // passives
        resistor: new THREE.MeshStandardMaterial({ color: 0x1b1b1e, roughness: 0.55, metalness: 0.1 }),
        capacitor: new THREE.MeshStandardMaterial({ color: 0x9a7b4f, roughness: 0.55, metalness: 0.05 }),
        // photo tantalums are bright yellow-orange
        tantalum: physical({ color: 0xd69a1e, roughness: 0.45, metalness: 0.1 }),
        electrolytic: physical({ color: 0x171a1e, roughness: 0.4, metalness: 0.15, clearcoat: 0.3 }),
        // tact-key actuator caps: near-black round buttons on silver shells
        keyCap: physical({ color: 0x1f2226, roughness: 0.48, metalness: 0.04, clearcoat: 0.22, clearcoatRoughness: 0.5, envMapIntensity: 0.35 }),

        // emissives (per-instance clones where needed): dark smoked ruby when
        // OFF so unlit diodes contrast cleanly against their white SMD carrier,
        // shifting to vivid saturated crimson + halo when driven ON.
        ledLens: physical({
            color: 0x3b1214, roughness: 0.22, metalness: 0.0, transparent: true, opacity: 0.94,
            clearcoat: 0.85, clearcoatRoughness: 0.18, emissive: 0xff1818, emissiveIntensity: 0,
        }),
        segmentBase: new THREE.MeshBasicMaterial({ color: 0xffffff, toneMapped: false }),
    };
}

const THEME = {
    dark: {
        background: 0x0a0a0b, // Studio Monochrome backdrop
        ground: 0x101114,
        groundRoughness: 0.95,
        hemi: 0.5,
    },
    light: {
        background: 0xe3ded4, // photo-studio tan, like the reference shot
        ground: 0xd8d2c6,
        groundRoughness: 0.9,
        hemi: 0.7,
    },
};

export function setupEnvironment(renderer, scene) {
    const pmrem = new THREE.PMREMGenerator(renderer);
    const room = new RoomEnvironment();
    const env = pmrem.fromScene(room, 0.04).texture;
    scene.environment = env;
    pmrem.dispose();
    return env;
}

export function setupLights(scene, quality) {
    const hemi = new THREE.HemisphereLight(0x9fb4c8, 0x20242a, 0.5);
    scene.add(hemi);

    const key = new THREE.DirectionalLight(0xfff1de, 2.6);
    key.position.set(70, 150, 60);
    key.castShadow = quality !== "performance";
    const shadowSize = quality === "high" ? 2048 : 1024;
    key.shadow.mapSize.set(shadowSize, shadowSize);
    key.shadow.camera.left = -120;
    key.shadow.camera.right = 120;
    key.shadow.camera.top = 120;
    key.shadow.camera.bottom = -120;
    key.shadow.camera.near = 20;
    key.shadow.camera.far = 420;
    key.shadow.bias = -0.00035;
    key.shadow.normalBias = 0.6;
    scene.add(key);

    // Cool fill/rim are kept low: they lift the black solder mask towards grey
    // and wash out the white silkscreen. The key light carries the contrast.
    const fill = new THREE.DirectionalLight(0xc7d8ff, 0.35);
    fill.position.set(-90, 70, -50);
    scene.add(fill);

    const rim = new THREE.DirectionalLight(0xaec4ff, 0.4);
    rim.position.set(-50, 90, 120);
    scene.add(rim);

    const ground = new THREE.Mesh(
        new THREE.CircleGeometry(700, 64),
        new THREE.MeshStandardMaterial({ color: 0x14181d, roughness: 0.95, metalness: 0.0 }),
    );
    ground.rotation.x = -Math.PI / 2;
    ground.position.y = 0;
    ground.receiveShadow = true;
    scene.add(ground);

    return { hemi, key, fill, rim, ground };
}

export function applyTheme(scene, lights, theme) {
    const t = THEME[theme] || THEME.dark;
    scene.background = new THREE.Color(t.background);
    // No scene.fog: any fog puts a hazy film between the camera and the board
    // and washes out the silkscreen (the board fits well inside the frustum).
    scene.fog = null;
    if (lights) {
        if (lights.ground) {
            lights.ground.material.color.setHex(t.ground);
            lights.ground.material.roughness = t.groundRoughness;
        }
        if (lights.hemi) lights.hemi.intensity = t.hemi;
    }
    return t;
}
