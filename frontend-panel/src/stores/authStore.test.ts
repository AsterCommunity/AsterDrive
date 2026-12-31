import { HttpResponse, http } from "msw";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { apiResponse, createMeResponse } from "@/test/fixtures";
import { server } from "@/test/server";
import { ApiErrorCode } from "@/types/api-helpers";

const changeLanguage = vi.fn(async () => undefined);

vi.mock("@/i18n", () => ({
	default: {
		changeLanguage,
		language: "en",
	},
}));

async function loadStores() {
	vi.resetModules();
	const [
		{ useAuthStore },
		{ useDisplayTimeZoneStore },
		{ useFileStore },
		{ useThemeStore },
	] = await Promise.all([
		import("@/stores/authStore"),
		import("@/stores/displayTimeZoneStore"),
		import("@/stores/fileStore"),
		import("@/stores/themeStore"),
	]);

	return { useAuthStore, useDisplayTimeZoneStore, useFileStore, useThemeStore };
}

describe("useAuthStore", () => {
	beforeEach(() => {
		localStorage.clear();
		sessionStorage.clear();
		vi.useRealTimers();
	});

	afterEach(() => {
		vi.useRealTimers();
	});

	it("clears private listings, pending downloads and playback before logout completes", async () => {
		let finishLogout!: () => void;
		const pendingLogout = new Promise<void>((resolve) => {
			finishLogout = resolve;
		});
		server.use(
			http.post("*/api/v1/auth/logout", async () => {
				await pendingLogout;
				return HttpResponse.json(apiResponse(null));
			}),
		);
		const { useAuthStore, useFileStore } = await loadStores();
		const { useDownloadStore } = await import("@/stores/downloadStore");
		const { useMusicPlayerStore } = await import("@/stores/musicPlayerStore");
		const controller = new AbortController();
		useFileStore.setState({
			lastFolderContents: {
				folderId: null,
				folders: [],
				sortBy: "name",
				sortOrder: "asc",
				workspaceRevision: 0,
			},
			_workspaceRequestController: controller,
		});
		useDownloadStore.getState().requestSelection({
			workspace: { kind: "personal" },
			files: [{ id: 7, name: "private.txt" }],
			folders: [],
		});
		useMusicPlayerStore.getState().playTrack({
			id: "private",
			mimeType: "audio/mpeg",
			name: "private.mp3",
			path: "/files/7/download",
		});
		const logout = useAuthStore.getState().logout();
		expect(controller.signal.aborted).toBe(true);
		expect(useFileStore.getState().lastFolderContents).toBeNull();
		expect(useDownloadStore.getState()).toMatchObject({
			pendingSelection: null,
			tasks: [],
		});
		expect(useMusicPlayerStore.getState()).toMatchObject({
			queue: [],
			activeTrackId: null,
			isPlaying: false,
			playRequested: false,
		});
		finishLogout();
		await logout;
	});

	it("logs in, caches the user, and applies server preferences", async () => {
		changeLanguage.mockClear();

		let loginPayload: unknown;
		const user = createMeResponse();

		server.use(
			http.post("*/api/v1/auth/login", async ({ request }) => {
				loginPayload = await request.json();
				return HttpResponse.json(apiResponse({ expires_in: 900 }));
			}),
			http.get("*/api/v1/auth/me", () => HttpResponse.json(apiResponse(user))),
		);

		const {
			useAuthStore,
			useDisplayTimeZoneStore,
			useFileStore,
			useThemeStore,
		} = await loadStores();

		await useAuthStore.getState().login("alice@example.com", "secret");

		expect(loginPayload).toEqual({
			identifier: "alice@example.com",
			password: "secret",
		});
		expect(useAuthStore.getState()).toMatchObject({
			isAuthenticated: true,
			isChecking: false,
			isAuthStale: false,
			bootOffline: false,
			user,
		});
		expect(useAuthStore.getState().expiresAt).toEqual(expect.any(Number));
		expect(localStorage.getItem("aster-cached-user")).not.toBeNull();
		const cached = JSON.parse(
			localStorage.getItem("aster-cached-user") ?? "{}",
		);
		expect(cached).toEqual({
			access_token_expires_at: user.access_token_expires_at,
			preferences: user.preferences,
			profile: user.profile,
		});
		expect(cached.id).toBeUndefined();
		expect(cached.email).toBeUndefined();
		expect(cached.role).toBeUndefined();
		expect(cached.storage_quota).toBeUndefined();
		expect(cached.storage_used).toBeUndefined();
		expect(sessionStorage.getItem("aster-auth-expires-at")).not.toBeNull();
		expect(useThemeStore.getState()).toMatchObject({
			mode: "dark",
			colorPreset: "#f97316",
		});
		await vi.waitFor(() => {
			expect(useFileStore.getState()).toMatchObject({
				viewMode: "grid",
				browserOpenMode: "double_click",
				sortBy: "updated_at",
				sortOrder: "desc",
			});
		});
		expect(useDisplayTimeZoneStore.getState().preference).toBe("Asia/Shanghai");
		expect(localStorage.getItem("aster-display-time-zone")).toBe(
			"Asia/Shanghai",
		);
		expect(changeLanguage).toHaveBeenCalledWith("zh");
	});

	it("rethrows pending-activation login responses as ApiError", async () => {
		server.use(
			http.post("*/api/v1/auth/login", () =>
				HttpResponse.json(
					{
						code: ApiErrorCode.PendingActivation,
						msg: "account pending activation",
						data: null,
					},
					{ status: 403 },
				),
			),
		);

		const { useAuthStore } = await loadStores();

		await expect(
			useAuthStore.getState().login("alice@example.com", "secret"),
		).rejects.toEqual(
			expect.objectContaining({
				code: ApiErrorCode.PendingActivation,
				message: "account pending activation",
			}),
		);
		expect(useAuthStore.getState()).toMatchObject({
			isAuthenticated: false,
			isChecking: true,
			isAuthStale: false,
			bootOffline: false,
			user: null,
		});
	});

	it("keeps the cached user when auth check fails offline", async () => {
		const cachedUser = createMeResponse({
			username: "offline-user",
			email: "offline@example.com",
		});
		localStorage.setItem("aster-cached-user", JSON.stringify(cachedUser));

		server.use(http.get("*/api/v1/auth/me", () => HttpResponse.error()));

		const { useAuthStore } = await loadStores();

		await useAuthStore.getState().checkAuth();

		expect(useAuthStore.getState()).toMatchObject({
			isAuthenticated: true,
			isChecking: false,
			isAuthStale: true,
			bootOffline: false,
			user: {
				email: "",
				role: "user",
				storage_quota: 0,
				storage_used: 0,
				access_token_expires_at: cachedUser.access_token_expires_at,
				preferences: cachedUser.preferences,
				profile: cachedUser.profile,
			},
		});
		const stored = JSON.parse(
			localStorage.getItem("aster-cached-user") ?? "{}",
		);
		expect(stored.email).toBeUndefined();
		expect(stored.role).toBeUndefined();
		expect(stored.storage_quota).toBeUndefined();
	});

	it("hydrates expiresAt from auth me when bootstrapping auth state", async () => {
		const accessTokenExpiresAt = Math.floor(Date.now() / 1000) + 900;
		const user = createMeResponse({
			access_token_expires_at: accessTokenExpiresAt,
		});

		server.use(
			http.get("*/api/v1/auth/me", () => HttpResponse.json(apiResponse(user))),
		);

		const { useAuthStore } = await loadStores();

		await useAuthStore.getState().checkAuth();

		expect(useAuthStore.getState().expiresAt).toBe(accessTokenExpiresAt * 1000);
		expect(sessionStorage.getItem("aster-auth-expires-at")).toBe(
			String(accessTokenExpiresAt * 1000),
		);
	});

	it("probes a public-page session without refreshing a near-expiry token", async () => {
		let refreshCount = 0;
		const user = createMeResponse({
			access_token_expires_at: Math.floor(Date.now() / 1000) + 10,
		});
		server.use(
			http.get("*/api/v1/auth/me", () => HttpResponse.json(apiResponse(user))),
			http.post("*/api/v1/auth/refresh", () => {
				refreshCount += 1;
				return HttpResponse.json(apiResponse({ expires_in: 900 }));
			}),
		);

		const { useAuthStore } = await loadStores();
		await useAuthStore.getState().probePublicSession();

		expect(useAuthStore.getState()).toMatchObject({
			isAuthenticated: true,
			isChecking: false,
			isAuthStale: false,
			bootOffline: false,
			user,
		});
		expect(refreshCount).toBe(0);
		useAuthStore.getState().stopAutoRefresh();
	});

	it("tries refresh once before treating a missing public-page session as logged out", async () => {
		let refreshCount = 0;
		server.use(
			http.get("*/api/v1/auth/me", () =>
				HttpResponse.json(
					{
						code: ApiErrorCode.TokenMissing,
						msg: "missing token",
						data: null,
					},
					{ status: 401 },
				),
			),
			http.post("*/api/v1/auth/refresh", () => {
				refreshCount += 1;
				return HttpResponse.json(apiResponse({ expires_in: 900 }));
			}),
		);

		const { useAuthStore } = await loadStores();
		await useAuthStore.getState().probePublicSession();

		expect(useAuthStore.getState()).toMatchObject({
			isAuthenticated: false,
			isChecking: false,
			isAuthStale: false,
			bootOffline: false,
			user: null,
		});
		expect(refreshCount).toBe(1);
	});

	it("refreshes access token before expiry", async () => {
		vi.useFakeTimers();

		let refreshCount = 0;
		const user = createMeResponse();

		server.use(
			http.post("*/api/v1/auth/login", () =>
				HttpResponse.json(apiResponse({ expires_in: 900 })),
			),
			http.post("*/api/v1/auth/refresh", () => {
				refreshCount += 1;
				return HttpResponse.json(apiResponse({ expires_in: 900 }));
			}),
			http.get("*/api/v1/auth/me", () => HttpResponse.json(apiResponse(user))),
		);

		const { useAuthStore } = await loadStores();

		await useAuthStore.getState().login("alice@example.com", "secret");
		await vi.advanceTimersByTimeAsync(780_000);

		expect(refreshCount).toBe(1);
		useAuthStore.getState().stopAutoRefresh();
	});

	it("waits for another tab refresh and syncs the local session expiry", async () => {
		vi.useFakeTimers();

		let refreshCount = 0;
		const accessTokenExpiresAt = Math.floor(Date.now() / 1000) + 900;
		const user = createMeResponse({
			access_token_expires_at: accessTokenExpiresAt,
		});

		localStorage.setItem(
			"aster-auth-refresh-lock",
			JSON.stringify({
				ownerId: "peer-tab",
				lockId: "peer-lock",
				expiresAt: Date.now() + 15_000,
				updatedAt: Date.now(),
			}),
		);

		server.use(
			http.post("*/api/v1/auth/refresh", () => {
				refreshCount += 1;
				return HttpResponse.json(apiResponse({ expires_in: 900 }));
			}),
			http.get("*/api/v1/auth/me", ({ request }) => {
				const url = new URL(request.url);
				expect(url.searchParams.get("fields")).toBe("session");
				return HttpResponse.json(apiResponse(user));
			}),
		);

		const { useAuthStore } = await loadStores();

		const refresh = useAuthStore.getState().refreshToken();
		window.dispatchEvent(
			new StorageEvent("storage", {
				key: "aster-auth-refresh-event",
				newValue: JSON.stringify({
					ownerId: "peer-tab",
					lockId: "peer-lock",
					status: "success",
					createdAt: Date.now(),
				}),
			}),
		);

		await refresh;

		expect(refreshCount).toBe(0);
		expect(useAuthStore.getState().expiresAt).toBe(accessTokenExpiresAt * 1000);
		expect(sessionStorage.getItem("aster-auth-expires-at")).toBe(
			String(accessTokenExpiresAt * 1000),
		);
		expect(localStorage.getItem("aster-cached-user")).toBeNull();
		useAuthStore.getState().stopAutoRefresh();
	});

	it("updates the cached user when toggling storage event stream locally", async () => {
		const cachedUser = createMeResponse();
		localStorage.setItem("aster-cached-user", JSON.stringify(cachedUser));

		const { useAuthStore } = await loadStores();

		useAuthStore.getState().setStorageEventStreamEnabled(false);

		expect(
			useAuthStore.getState().user?.preferences?.storage_event_stream_enabled,
		).toBe(false);
		expect(
			JSON.parse(localStorage.getItem("aster-cached-user") ?? "{}").preferences
				?.storage_event_stream_enabled,
		).toBe(false);
	});

	it("applies an authoritative profile without replacing the current user", async () => {
		const user = createMeResponse({
			username: "profile-owner",
			storage_used: 42,
		});
		server.use(
			http.get("*/api/v1/auth/me", () => HttpResponse.json(apiResponse(user))),
		);

		const { useAuthStore } = await loadStores();
		await useAuthStore.getState().checkAuth();
		const nextProfile = {
			avatar: {
				source: "upload" as const,
				url_512: "/avatars/1/7/512.webp",
				url_1024: "/avatars/1/7/1024.webp",
				version: 7,
			},
			display_name: "Updated profile",
		};

		useAuthStore.getState().applyUserProfile(nextProfile);

		expect(useAuthStore.getState().user).toEqual({
			...user,
			profile: nextProfile,
		});
		const cached = JSON.parse(
			localStorage.getItem("aster-cached-user") ?? "{}",
		);
		expect(cached).toEqual({
			access_token_expires_at: user.access_token_expires_at,
			preferences: user.preferences,
			profile: nextProfile,
		});
	});

	it("keeps a newer profile when an older full refresh completes later", async () => {
		const initialUser = createMeResponse({ storage_used: 10 });
		const staleRefreshUser = createMeResponse({ storage_used: 42 });
		let requestCount = 0;
		let signalRefreshStarted: (() => void) | undefined;
		const refreshStarted = new Promise<void>((resolve) => {
			signalRefreshStarted = resolve;
		});
		let releaseRefresh: (() => void) | undefined;
		const refreshRelease = new Promise<void>((resolve) => {
			releaseRefresh = resolve;
		});
		server.use(
			http.get("*/api/v1/auth/me", async () => {
				requestCount += 1;
				if (requestCount === 1) {
					return HttpResponse.json(apiResponse(initialUser));
				}
				signalRefreshStarted?.();
				await refreshRelease;
				return HttpResponse.json(apiResponse(staleRefreshUser));
			}),
		);
		const { useAuthStore } = await loadStores();
		await useAuthStore.getState().checkAuth();

		const refresh = useAuthStore.getState().refreshUser();
		await refreshStarted;
		const newerProfile = {
			avatar: {
				source: "upload" as const,
				url_512: "/avatars/1/9/512.webp",
				url_1024: "/avatars/1/9/1024.webp",
				version: 9,
			},
			display_name: "Newest profile",
		};
		useAuthStore.getState().applyUserProfile(newerProfile);
		releaseRefresh?.();
		await refresh;

		expect(useAuthStore.getState().user).toMatchObject({
			storage_used: 42,
			profile: newerProfile,
		});
		expect(
			JSON.parse(localStorage.getItem("aster-cached-user") ?? "{}").profile,
		).toEqual(newerProfile);
	});

	it("ignores a profile result when there is no current user", async () => {
		const { useAuthStore } = await loadStores();

		useAuthStore.getState().applyUserProfile({
			avatar: {
				source: "none",
				url_512: null,
				url_1024: null,
				version: 0,
			},
			display_name: null,
		});

		expect(useAuthStore.getState().user).toBeNull();
		expect(localStorage.getItem("aster-cached-user")).toBeNull();
	});

	it("resets the display time zone to browser default when the server has no preferences", async () => {
		const user = createMeResponse({ preferences: null });
		server.use(
			http.get("*/api/v1/auth/me", () => HttpResponse.json(apiResponse(user))),
		);
		const { useAuthStore, useDisplayTimeZoneStore } = await loadStores();

		useDisplayTimeZoneStore.getState()._applyFromServer("Asia/Shanghai");
		await useAuthStore.getState().checkAuth();

		expect(useDisplayTimeZoneStore.getState().preference).toBe("browser");
		expect(localStorage.getItem("aster-display-time-zone")).toBe("browser");
	});

	it("merges partial quota refreshes without dropping profile or preferences", async () => {
		const user = createMeResponse({
			storage_used: 10,
			storage_quota: 100,
			session_status: "authenticated",
			reverify_method: "unavailable",
		});
		server.use(
			http.get("*/api/v1/auth/me", ({ request }) => {
				const url = new URL(request.url);
				if (url.searchParams.get("fields") === "quota") {
					return HttpResponse.json(
						apiResponse({
							id: user.id,
							username: user.username,
							email: user.email,
							email_verified: user.email_verified,
							email_change_pending: user.email_change_pending,
							role: user.role,
							status: user.status,
							session_status: "access_review_required",
							reverify_method: "password",
							recent_until: null,
							now: user.now,
							policy_group_id: user.policy_group_id,
							created_at: user.created_at,
							updated_at: user.updated_at,
							storage_used: 42,
							storage_quota: 100,
						}),
					);
				}
				return HttpResponse.json(apiResponse(user));
			}),
		);
		const { useAuthStore } = await loadStores();

		await useAuthStore.getState().checkAuth();
		await useAuthStore.getState().refreshUser({ fields: ["quota"] });

		expect(useAuthStore.getState().user).toMatchObject({
			storage_used: 42,
			storage_quota: 100,
			session_status: "access_review_required",
			reverify_method: "password",
			profile: user.profile,
			preferences: user.preferences,
		});
	});
});
