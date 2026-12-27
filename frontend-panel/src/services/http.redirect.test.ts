import { afterEach, describe, expect, it, vi } from "vitest";
import { ApiError, postForRedirect } from "@/services/http";

describe("postForRedirect", () => {
	afterEach(() => {
		vi.unstubAllGlobals();
	});

	it("posts JSON with credentials and returns the redirect target URL", async () => {
		const fetchMock = vi.fn().mockResolvedValue({
			json: async () => ({}),
			ok: true,
			status: 200,
			url: "http://localhost:3000/settings/security",
		});
		vi.stubGlobal("fetch", fetchMock);

		await expect(postForRedirect("/auth/demo", { token: "abc" })).resolves.toBe(
			"http://localhost:3000/settings/security",
		);
		expect(fetchMock).toHaveBeenCalledWith("/api/v1/auth/demo", {
			body: JSON.stringify({ token: "abc" }),
			credentials: "include",
			headers: { "Content-Type": "application/json" },
			method: "POST",
		});
	});

	it("maps an API error envelope to ApiError", async () => {
		const fetchMock = vi.fn().mockResolvedValue({
			json: async () => ({
				code: "auth.contact_verification_invalid",
				msg: "link invalid",
			}),
			ok: false,
			status: 400,
			url: "http://localhost:3000/api/v1/auth/demo",
		});
		vi.stubGlobal("fetch", fetchMock);

		await expect(postForRedirect("/auth/demo", {})).rejects.toMatchObject({
			code: "auth.contact_verification_invalid",
			message: "link invalid",
			status: 400,
		});
	});

	it("falls back to a status error when the response is not an API envelope", async () => {
		const fetchMock = vi.fn().mockResolvedValue({
			json: async () => Promise.reject(new Error("not json")),
			ok: false,
			status: 502,
			url: "http://localhost:3000/api/v1/auth/demo",
		});
		vi.stubGlobal("fetch", fetchMock);

		const error = await postForRedirect("/auth/demo", {}).catch(
			(caught: unknown) => caught,
		);
		expect(error).toBeInstanceOf(ApiError);
		expect(error).toMatchObject({
			code: "internal_server_error",
			status: 502,
		});
	});
});
