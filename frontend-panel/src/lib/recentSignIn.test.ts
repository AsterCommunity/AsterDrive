import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
	forgetRecentSignIn,
	isRecentSignInRequired,
	needsRecentSignIn,
	recordRecentSignIn,
	withRecentSignIn,
} from "@/lib/recentSignIn";
import { ApiError } from "@/services/http";

function staleError() {
	return new ApiError(
		"auth.recent_sign_in_required" as never,
		"confirm it's you",
	);
}

describe("recentSignIn", () => {
	beforeEach(() => {
		forgetRecentSignIn();
	});

	afterEach(() => {
		vi.useRealTimers();
	});

	it("records the server's remaining window and forgets it on demand", () => {
		expect(needsRecentSignIn()).toBe(true);
		recordRecentSignIn({
			now: "2026-04-01T08:00:00Z",
			recent_until: "2026-04-01T08:10:00Z",
		});
		expect(needsRecentSignIn()).toBe(false);
		recordRecentSignIn({ now: "2026-04-01T08:00:00Z", recent_until: null });
		expect(needsRecentSignIn()).toBe(true);
		recordRecentSignIn({
			now: "2026-04-01T08:00:00Z",
			recent_until: "2026-04-01T08:00:30Z",
		});
		expect(needsRecentSignIn()).toBe(true);
		forgetRecentSignIn();
		expect(needsRecentSignIn()).toBe(true);
	});

	it("runs the action directly while the window is fresh", async () => {
		recordRecentSignIn({
			now: "2026-04-01T08:00:00Z",
			recent_until: "2026-04-01T08:10:00Z",
		});
		const action = vi.fn().mockResolvedValue("ok");
		const reverify = vi.fn();
		await expect(
			withRecentSignIn(action, reverify, needsRecentSignIn),
		).resolves.toEqual({ status: "done", value: "ok" });
		expect(reverify).not.toHaveBeenCalled();
		expect(action).toHaveBeenCalledTimes(1);
	});

	it("asks before a stale action and abandons it when cancelled", async () => {
		const action = vi.fn().mockResolvedValue("ok");
		const reverify = vi.fn().mockResolvedValue(false);
		await expect(
			withRecentSignIn(action, reverify, needsRecentSignIn),
		).resolves.toEqual({ status: "cancelled" });
		expect(reverify).toHaveBeenCalledTimes(1);
		expect(action).not.toHaveBeenCalled();

		reverify.mockResolvedValue(true);
		await expect(
			withRecentSignIn(action, reverify, needsRecentSignIn),
		).resolves.toEqual({ status: "done", value: "ok" });
		expect(action).toHaveBeenCalledTimes(1);
	});

	it("asks and retries once when a fresh action answers recent-sign-in-required", async () => {
		recordRecentSignIn({
			now: "2026-04-01T08:00:00Z",
			recent_until: "2026-04-01T08:10:00Z",
		});
		const action = vi
			.fn()
			.mockRejectedValueOnce(staleError())
			.mockResolvedValueOnce("retried");
		const reverify = vi.fn().mockResolvedValue(true);
		await expect(
			withRecentSignIn(action, reverify, needsRecentSignIn),
		).resolves.toEqual({ status: "done", value: "retried" });
		expect(reverify).toHaveBeenCalledTimes(1);
		expect(action).toHaveBeenCalledTimes(2);
	});

	it("does not ask twice after the user already confirmed", async () => {
		const action = vi.fn().mockRejectedValue(staleError());
		const reverify = vi.fn().mockResolvedValue(true);
		await expect(
			withRecentSignIn(action, reverify, () => true),
		).rejects.toBeInstanceOf(ApiError);
		expect(reverify).toHaveBeenCalledTimes(1);
		expect(action).toHaveBeenCalledTimes(1);
	});

	it("rethrows unrelated errors without asking", async () => {
		const failure = new Error("network");
		const action = vi.fn().mockRejectedValue(failure);
		const reverify = vi.fn();
		await expect(withRecentSignIn(action, reverify, () => false)).rejects.toBe(
			failure,
		);
		expect(reverify).not.toHaveBeenCalled();
		expect(isRecentSignInRequired(failure)).toBe(false);
	});
});
