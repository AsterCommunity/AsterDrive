import { describe, expect, it } from "vitest";
import {
	parsePageSizeOption,
	parsePageSizeSearchParam,
	parseSortOrderSearchParam,
	parseSortSearchParam,
} from "@/lib/pagination";

describe("pagination helpers", () => {
	it("accepts only supported page sizes", () => {
		expect(parsePageSizeSearchParam("50", [10, 20, 50] as const, 20)).toBe(50);
		expect(parsePageSizeSearchParam("99", [10, 20, 50] as const, 20)).toBe(20);
		expect(parsePageSizeOption("10", [10, 20, 50] as const)).toBe(10);
		expect(parsePageSizeOption("11", [10, 20, 50] as const)).toBeNull();
	});

	it("parses sort values with defaults", () => {
		expect(parseSortSearchParam("name", ["id", "name"] as const, "id")).toBe(
			"name",
		);
		expect(parseSortSearchParam("other", ["id", "name"] as const, "id")).toBe(
			"id",
		);
		expect(parseSortOrderSearchParam("asc", "desc")).toBe("asc");
		expect(parseSortOrderSearchParam("sideways", "desc")).toBe("desc");
	});
});
