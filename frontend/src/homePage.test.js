import { describe, expect, it } from "vitest";
import { addRecentProject } from "./ui/homePage.js";

describe("addRecentProject", () => {
    it("puts the newest project first and normalises the path", () => {
        const list = addRecentProject([], "C:\\School\\HDL\\Practicum3\\", "");
        expect(list).toEqual([{ dir: "C:/School/HDL/Practicum3", name: "Practicum3" }]);
    });

    it("dedupes case-insensitively and moves the entry to the top", () => {
        let list = addRecentProject([], "C:/a/One", "One");
        list = addRecentProject(list, "C:/a/Two", "Two");
        list = addRecentProject(list, "c:\\A\\one", "One");
        expect(list.map((p) => p.name)).toEqual(["One", "Two"]);
        expect(list).toHaveLength(2);
    });

    it("keeps at most 8 projects", () => {
        let list = [];
        for (let i = 0; i < 12; i += 1) list = addRecentProject(list, `C:/p/${i}`, `P${i}`);
        expect(list).toHaveLength(8);
        expect(list[0].name).toBe("P11");
    });

    it("ignores an empty directory", () => {
        expect(addRecentProject([{ dir: "C:/x", name: "x" }], "", "y")).toEqual([{ dir: "C:/x", name: "x" }]);
    });
});
