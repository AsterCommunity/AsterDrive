import { describe, expect, it } from "vitest";
import {
	ACCESS_REVIEW_PATH,
	restrictedSessionTarget,
} from "@/lib/sessionStatus";

describe("restrictedSessionTarget", () => {
	it("routes an access-review session to the review step", () => {
		expect(restrictedSessionTarget("access_review_required", false)).toBe(
			ACCESS_REVIEW_PATH,
		);
		expect(restrictedSessionTarget("access_review_required", true)).toBe(
			ACCESS_REVIEW_PATH,
		);
	});

	it("routes a password-change session to forced change", () => {
		expect(restrictedSessionTarget("password_change_required", false)).toBe(
			"/force-password-change",
		);
		expect(restrictedSessionTarget("authenticated", true)).toBe(
			"/force-password-change",
		);
	});

	it("leaves a full session alone", () => {
		expect(restrictedSessionTarget("authenticated", false)).toBeNull();
		expect(restrictedSessionTarget(undefined, false)).toBeNull();
	});
});
