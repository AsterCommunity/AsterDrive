import { describe, expect, it } from "vitest";
import {
	hasLinkTokenParam,
	readFragmentParam,
	readLinkToken,
} from "./linkToken";

describe("readLinkToken", () => {
	it("reads the token from the fragment", () => {
		expect(readLinkToken("#token=abc-DEF_123")).toBe("abc-DEF_123");
		expect(readLinkToken("#token=%20spaced%20")).toBe("spaced");
	});

	it("ignores other fragment fields and surrounding markup", () => {
		expect(readLinkToken("#token=abc&pending=42")).toBe("abc");
		expect(readLinkToken("#pending=42&token=abc")).toBe("abc");
		expect(readLinkToken("token=abc")).toBe("abc");
	});

	it("returns an empty token when the fragment has none", () => {
		expect(readLinkToken("")).toBe("");
		expect(readLinkToken("#")).toBe("");
		expect(readLinkToken("#token=")).toBe("");
		expect(readLinkToken("#other=1")).toBe("");
	});
});

describe("hasLinkTokenParam", () => {
	it("distinguishes a missing token parameter from an empty one", () => {
		expect(hasLinkTokenParam("#token=abc")).toBe(true);
		expect(hasLinkTokenParam("#token=")).toBe(true);
		expect(hasLinkTokenParam("#other=1")).toBe(false);
		expect(hasLinkTokenParam("")).toBe(false);
	});
});

describe("readFragmentParam", () => {
	it("reads and trims a named fragment value", () => {
		expect(readFragmentParam("#token=abc&pending=pend-1", "pending")).toBe(
			"pend-1",
		);
		expect(readFragmentParam("#pending=%20p%20", "pending")).toBe("p");
		expect(readFragmentParam("#token=abc", "pending")).toBe("");
	});
});
