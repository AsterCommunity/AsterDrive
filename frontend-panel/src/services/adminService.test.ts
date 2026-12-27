import { beforeEach, describe, expect, it, vi } from "vitest";
import {
	adminConfigService,
	adminExternalAuthService,
	adminFileService,
	adminFolderService,
	adminLockService,
	adminOverviewService,
	adminPolicyGroupService,
	adminPolicyService,
	adminRemoteNodeService,
	adminShareService,
	adminSystemService,
	adminTaskService,
	adminTeamService,
	adminUserService,
} from "@/services/adminService";

const mockState = vi.hoisted(() => ({
	delete: vi.fn(),
	get: vi.fn(),
	patch: vi.fn(),
	post: vi.fn(),
	put: vi.fn(),
	downloadFile: vi.fn(),
}));

vi.mock("@/services/http", () => ({
	api: {
		delete: mockState.delete,
		get: mockState.get,
		patch: mockState.patch,
		post: mockState.post,
		put: mockState.put,
	},
	downloadFile: mockState.downloadFile,
}));

describe("adminService", () => {
	beforeEach(() => {
		mockState.delete.mockReset();
		mockState.get.mockReset();
		mockState.patch.mockReset();
		mockState.post.mockReset();
		mockState.put.mockReset();
		mockState.downloadFile.mockReset();
	});

	it("loads media processor runtime status separately from persisted config", () => {
		adminConfigService.mediaProcessingStatus();

		expect(mockState.get).toHaveBeenCalledWith(
			"/admin/config/media-processing-status",
		);
	});

	it("posts placement simulation input to the policy group endpoint", () => {
		const input = {
			filename: "photo.jpg",
			file_size: 1024,
			mime_type: "image/jpeg",
			folder_policy_id: null,
		};
		adminPolicyGroupService.simulate(7, input);
		expect(mockState.post).toHaveBeenCalledWith(
			"/admin/policy-groups/7/simulate",
			input,
		);
	});

	it("sends lookup cancellation and the new list filters to their owning APIs", () => {
		const config = { signal: new AbortController().signal };
		adminUserService.list(
			{ keyword: "alice", limit: 20, after_value: "alice", after_id: 20 },
			config,
		);
		adminUserService.get(5, config);
		adminPolicyService.list(
			{ keyword: "Archive", limit: 20, after_value: "Archive", after_id: 40 },
			config,
		);
		adminPolicyService.get(7, config);
		adminShareService.list({
			user_id: 5,
			target_type: "folder",
			after_value: "share",
			after_id: 20,
		});
		adminFileService.listBlobs({
			uploader_user_id: 5,
			health: "orphan",
			hash_kind: "content_sha256",
			size_min: 1536,
			size_max: 3072,
		});
		expect(mockState.get.mock.calls).toEqual([
			[
				"/admin/users?limit=20&after_value=alice&after_id=20&keyword=alice",
				config,
			],
			["/admin/users/5", config],
			[
				"/admin/policies?limit=20&after_value=Archive&after_id=40&keyword=Archive",
				config,
			],
			["/admin/policies/7", config],
			[
				"/admin/shares?after_value=share&after_id=20&target_type=folder&user_id=5",
			],
			[
				"/admin/file-blobs?uploader_user_id=5&health=orphan&hash_kind=content_sha256&size_min=1536&size_max=3072",
			],
		]);
	});

	it("builds list endpoints with optional query strings", () => {
		adminUserService.list({
			limit: 20,
			after_value: "alice",
			after_id: 40,
			keyword: "alice",
			role: "admin" as never,
			status: "active" as never,
			sort_by: "username",
			sort_order: "asc",
		});
		adminPolicyService.list({
			limit: 5,
			after_value: "name",
			after_id: 10,
			sort_by: "name",
		});
		adminRemoteNodeService.list({
			limit: 7,
			after_value: "node",
			after_id: 14,
			sort_order: "desc",
		});
		adminPolicyGroupService.list({
			limit: 6,
			after_value: "group",
			after_id: 12,
			sort_by: "updated_at",
			sort_order: "asc",
		});
		adminShareService.list({
			limit: 8,
			after_value: "share",
			after_id: 16,
			sort_by: "created_at",
		});
		adminLockService.list({
			limit: 9,
			after_value: "lock",
			after_id: 3,
			sort_by: "lockroot_path",
		});
		adminConfigService.list({ after_id: 3 });

		expect(mockState.get).toHaveBeenNthCalledWith(
			1,
			"/admin/users?limit=20&after_value=alice&after_id=40&keyword=alice&role=admin&status=active&sort_by=username&sort_order=asc",
			undefined,
		);
		expect(mockState.get).toHaveBeenNthCalledWith(
			2,
			"/admin/policies?limit=5&after_value=name&after_id=10&sort_by=name",
			undefined,
		);
		expect(mockState.get).toHaveBeenNthCalledWith(
			3,
			"/admin/remote-nodes?limit=7&after_value=node&after_id=14&sort_order=desc",
		);
		expect(mockState.get).toHaveBeenNthCalledWith(
			4,
			"/admin/policy-groups?limit=6&after_value=group&after_id=12&sort_by=updated_at&sort_order=asc",
		);
		expect(mockState.get).toHaveBeenNthCalledWith(
			5,
			"/admin/shares?limit=8&after_value=share&after_id=16&sort_by=created_at",
		);
		expect(mockState.get).toHaveBeenNthCalledWith(
			6,
			"/admin/locks?limit=9&after_value=lock&after_id=3&sort_by=lockroot_path",
		);
		expect(mockState.get).toHaveBeenNthCalledWith(
			7,
			"/admin/config?after_id=3",
		);
	});

	it("exports a team audit log through the binary download service", () => {
		adminTeamService.exportAuditLogs(42, { action: "team_update" });
		expect(mockState.downloadFile).toHaveBeenCalledWith(
			"/admin/teams/42/audit-logs/export?action=team_update",
			undefined,
			"asterdrive-admin-team-42-audit.csv",
		);
	});

	it("uses bare list endpoints when no query params are provided", () => {
		adminSystemService.getInfo();
		adminUserService.list();
		adminUserService.listInvitations();
		adminPolicyService.list();
		adminPolicyService.listStorageDriverDescriptors();
		adminPolicyService.listStorageDriverLocalizations();
		adminRemoteNodeService.list();
		adminPolicyGroupService.list();
		adminShareService.list();
		adminLockService.list();
		adminConfigService.list();

		expect(mockState.get).toHaveBeenNthCalledWith(1, "/admin/system-info");
		expect(mockState.get).toHaveBeenNthCalledWith(2, "/admin/users", undefined);
		expect(mockState.get).toHaveBeenNthCalledWith(
			3,
			"/admin/users/invitations",
		);
		expect(mockState.get).toHaveBeenNthCalledWith(
			4,
			"/admin/policies",
			undefined,
		);
		expect(mockState.get).toHaveBeenNthCalledWith(
			5,
			"/admin/policies/storage-drivers",
		);
		expect(mockState.get).toHaveBeenNthCalledWith(
			6,
			"/admin/policies/storage-drivers/localizations",
		);
		expect(mockState.get).toHaveBeenNthCalledWith(7, "/admin/remote-nodes");
		expect(mockState.get).toHaveBeenNthCalledWith(8, "/admin/policy-groups");
		expect(mockState.get).toHaveBeenNthCalledWith(9, "/admin/shares");
		expect(mockState.get).toHaveBeenNthCalledWith(10, "/admin/locks");
		expect(mockState.get).toHaveBeenNthCalledWith(11, "/admin/config");
	});

	it("passes the backend-owned storage connector catalog context", () => {
		adminPolicyService.listStorageDriverDescriptors({ context: "create" });
		adminPolicyService.listStorageDriverDescriptors({ context: "setup" });

		expect(mockState.get).toHaveBeenNthCalledWith(
			1,
			"/admin/policies/storage-drivers?context=create",
		);
		expect(mockState.get).toHaveBeenNthCalledWith(
			2,
			"/admin/policies/storage-drivers?context=setup",
		);
	});

	it("passes connector localization context and normalized locale", () => {
		adminPolicyService.listStorageDriverLocalizations({
			context: "create",
			locale: "zh-CN",
		});

		expect(mockState.get).toHaveBeenCalledWith(
			"/admin/policies/storage-drivers/localizations?context=create&locale=zh-CN",
		);
	});

	it("uses admin user invitation endpoints", () => {
		adminUserService.listInvitations({
			limit: 10,
			after_created_at: "2026-04-01T00:00:00Z",
			after_id: 20,
		});
		adminUserService.createInvitation({ email: "invitee@example.com" });
		adminUserService.revokeInvitation(42);

		expect(mockState.get).toHaveBeenCalledWith(
			"/admin/users/invitations?limit=10&after_created_at=2026-04-01T00%3A00%3A00Z&after_id=20",
		);
		expect(mockState.post).toHaveBeenNthCalledWith(
			1,
			"/admin/users/invitations",
			{ email: "invitee@example.com" },
		);
		expect(mockState.post).toHaveBeenNthCalledWith(
			2,
			"/admin/users/invitations/42/revoke",
		);
	});

	it("tests external auth provider draft parameters without an id", () => {
		adminExternalAuthService.testParams({
			client_id: "client-id",
			issuer_url: "https://idp.example.com",
			provider_kind: "oidc" as never,
			scopes: "openid email profile",
		});

		expect(mockState.post).toHaveBeenCalledWith(
			"/admin/external-auth/providers/test",
			{
				client_id: "client-id",
				issuer_url: "https://idp.example.com",
				provider_kind: "oidc",
				scopes: "openid email profile",
			},
		);
	});

	it("loads all policy groups across multiple pages", async () => {
		mockState.get
			.mockResolvedValueOnce({
				items: [{ id: 1 }, { id: 2 }],
				limit: 2,
				next_cursor: { id: 2, value: "2" },
				total: 3,
			})
			.mockResolvedValueOnce({
				items: [{ id: 3 }],
				limit: 2,
				next_cursor: null,
				total: 3,
			});

		await expect(adminPolicyGroupService.listAll(2)).resolves.toEqual([
			{ id: 1 },
			{ id: 2 },
			{ id: 3 },
		]);
		expect(mockState.get).toHaveBeenNthCalledWith(
			1,
			"/admin/policy-groups?limit=2&sort_by=id&sort_order=asc",
		);
		expect(mockState.get).toHaveBeenNthCalledWith(
			2,
			"/admin/policy-groups?limit=2&after_value=2&after_id=2&sort_by=id&sort_order=asc",
		);
	});

	it("fails when policy group pagination returns an empty page before total is reached", async () => {
		mockState.get
			.mockResolvedValueOnce({
				items: [{ id: 1 }, { id: 2 }],
				limit: 2,
				next_cursor: { id: 2, value: "2" },
				total: 3,
			})
			.mockResolvedValueOnce({
				items: [],
				limit: 2,
				next_cursor: null,
				total: 3,
			});

		await expect(adminPolicyGroupService.listAll(2)).rejects.toThrow(
			"incomplete pages from adminPolicyGroupService.list",
		);
	});

	it("fails when policy group pagination exceeds the safety cap", async () => {
		let cursorId = 0;
		mockState.get.mockImplementation(async () => {
			cursorId += 1;
			return {
				items: [{ id: cursorId }],
				limit: 100,
				next_cursor: { id: cursorId, value: String(cursorId) },
				total: 1_000_000,
			};
		});

		await expect(adminPolicyGroupService.listAll(100)).rejects.toThrow(
			"pagination exceeded max iterations",
		);
	});

	it("rejects invalid policy group page sizes", async () => {
		await expect(adminPolicyGroupService.listAll(0)).rejects.toThrow(
			"pageSize must be a positive integer",
		);
		await expect(adminPolicyGroupService.listAll(-1)).rejects.toThrow(
			"pageSize must be a positive integer",
		);
		await expect(adminPolicyGroupService.listAll(1.5)).rejects.toThrow(
			"pageSize must be a positive integer",
		);
	});

	it("builds admin task list endpoints", () => {
		adminTaskService.list({
			limit: 12,
			after_id: 24,
			kind: "storage_policy_migration" as never,
			status: "running" as never,
		});
		adminTaskService.list();
		adminTaskService.cleanupCompleted({
			older_than_days: 7,
			statuses: ["completed"] as never,
		});

		expect(mockState.get).toHaveBeenNthCalledWith(
			1,
			"/admin/tasks?limit=12&after_id=24&kind=storage_policy_migration&status=running",
		);
		expect(mockState.get).toHaveBeenNthCalledWith(2, "/admin/tasks");
		expect(mockState.post).toHaveBeenCalledWith("/admin/tasks/cleanup", {
			older_than_days: 7,
			statuses: ["completed"],
		});
	});

	it("executes storage policy actions against draft params or saved policies", () => {
		adminPolicyService.executeDraftPolicyAction({
			action: "configure_tencent_cos_cors",
			driver_type: "tencent_cos" as never,
			endpoint: "https://cos.ap-guangzhou.myqcloud.com",
			bucket: "media-1250000000",
		});
		adminPolicyService.executeSavedPolicyAction(3, {
			action: "configure_tencent_cos_cors",
		});
		adminPolicyService.promoteConnector(3, {
			promotion_id: "promote_from_s3",
			target_connector_id: "asterdrive.storage.tencent_cos",
		});

		expect(mockState.post).toHaveBeenNthCalledWith(
			1,
			"/admin/policies/action",
			{
				action: "configure_tencent_cos_cors",
				driver_type: "tencent_cos",
				endpoint: "https://cos.ap-guangzhou.myqcloud.com",
				bucket: "media-1250000000",
			},
		);
		expect(mockState.post).toHaveBeenNthCalledWith(
			2,
			"/admin/policies/3/action",
			{
				action: "configure_tencent_cos_cors",
			},
		);
		expect(mockState.post).toHaveBeenNthCalledWith(
			3,
			"/admin/policies/3/promote-connector",
			{
				promotion_id: "promote_from_s3",
				target_connector_id: "asterdrive.storage.tencent_cos",
			},
		);
	});

	it("uses the expected detail and mutation endpoints", () => {
		adminOverviewService.get({
			days: 30,
			timezone: "Asia/Shanghai",
			event_limit: 16,
		});
		adminUserService.get(5);
		adminUserService.create({
			username: "alice",
			email: "alice@example.com",
			password: "secret",
		});
		adminUserService.update(5, {
			storage_quota: 1024,
			policy_group_id: 7,
		});
		adminUserService.resetPassword(5, { password: "newsecret" });
		adminUserService.revokeSessions(5);
		adminUserService.resetMfa(5);
		adminUserService.delete(5);

		adminPolicyService.get(3);
		adminPolicyService.getCapacity(3);
		adminPolicyService.create({
			name: "Primary",
			driver_type: "s3" as never,
			bucket: "bucket-a",
		});
		adminPolicyService.update(3, { is_default: true });
		adminPolicyService.delete(3);
		adminPolicyService.testConnection(3);
		adminPolicyService.testParams({
			driver_type: "s3" as never,
			endpoint: "https://example.com",
		});
		adminRemoteNodeService.get(6);
		adminRemoteNodeService.create({
			name: "Remote A",
			base_url: "https://remote.example.com",
		});
		adminRemoteNodeService.update(6, {
			base_url: "https://remote-b.example.com",
		});
		adminRemoteNodeService.delete(6);
		adminRemoteNodeService.testConnection(6);
		adminRemoteNodeService.testParams({
			base_url: "https://remote.example.com",
			access_key: "REMOTE",
			secret_key: "SECRET",
		});
		adminRemoteNodeService.createEnrollmentCommand(6);
		adminExternalAuthService.listKinds();
		adminExternalAuthService.list({
			limit: 20,
			after_value: "provider",
			after_id: 1,
		});
		adminExternalAuthService.get(15);
		adminExternalAuthService.create({
			client_id: "client-id",
			display_name: "Example IDP",
			icon_url: "/static/external-auth/example.svg",
			issuer_url: "https://idp.example.com",
			provider_kind: "oidc" as never,
		});
		adminExternalAuthService.update(15, {
			display_name: "Example IDP",
			enabled: true,
			icon_url: null,
		});
		adminExternalAuthService.test(15);
		adminExternalAuthService.delete(15);
		adminPolicyGroupService.get(4);
		adminPolicyGroupService.create({
			name: "Default Group",
			items: [{ policy_id: 3, priority: 1 }],
		});
		adminPolicyGroupService.update(4, { is_default: true });
		adminPolicyGroupService.migrateAssignments(4, { target_group_id: 8 });
		adminPolicyGroupService.delete(4);

		adminShareService.delete(11);

		adminLockService.forceUnlock(12);
		adminLockService.cleanupExpired();

		adminConfigService.schema();
		adminConfigService.templateVariables();
		adminConfigService.get("mail.host");
		adminConfigService.set("mail.host", "smtp.example.com");
		adminConfigService.set(
			"site.allowed_origins",
			["https://drive.example.com"],
			"public" as never,
		);
		adminConfigService.action("mail.host", {
			action: "reload" as never,
		});
		adminConfigService.sendTestEmail("ops@example.com");
		adminConfigService.sendTestEmail();
		adminConfigService.delete("mail.host");

		expect(mockState.get).toHaveBeenNthCalledWith(
			1,
			"/admin/overview?days=30&timezone=Asia%2FShanghai&event_limit=16",
		);
		expect(mockState.get).toHaveBeenNthCalledWith(
			2,
			"/admin/users/5",
			undefined,
		);
		expect(mockState.post).toHaveBeenNthCalledWith(1, "/admin/users", {
			username: "alice",
			email: "alice@example.com",
			password: "secret",
		});
		expect(mockState.patch).toHaveBeenNthCalledWith(1, "/admin/users/5", {
			storage_quota: 1024,
			policy_group_id: 7,
		});
		expect(mockState.put).toHaveBeenNthCalledWith(
			1,
			"/admin/users/5/password",
			{
				password: "newsecret",
			},
		);
		expect(mockState.post).toHaveBeenNthCalledWith(
			2,
			"/admin/users/5/sessions/revoke",
		);
		expect(mockState.delete).toHaveBeenNthCalledWith(1, "/admin/users/5/mfa");
		expect(mockState.delete).toHaveBeenNthCalledWith(2, "/admin/users/5");

		expect(mockState.get).toHaveBeenNthCalledWith(
			3,
			"/admin/policies/3",
			undefined,
		);
		expect(mockState.post).toHaveBeenNthCalledWith(3, "/admin/policies", {
			name: "Primary",
			driver_type: "s3",
			bucket: "bucket-a",
		});
		expect(mockState.patch).toHaveBeenNthCalledWith(2, "/admin/policies/3", {
			is_default: true,
		});
		expect(mockState.delete).toHaveBeenNthCalledWith(3, "/admin/policies/3");
		expect(mockState.post).toHaveBeenNthCalledWith(4, "/admin/policies/3/test");
		expect(mockState.get).toHaveBeenNthCalledWith(
			4,
			"/admin/policies/3/capacity",
		);
		expect(mockState.post).toHaveBeenNthCalledWith(5, "/admin/policies/test", {
			driver_type: "s3",
			endpoint: "https://example.com",
		});
		expect(mockState.get).toHaveBeenNthCalledWith(5, "/admin/remote-nodes/6");
		expect(mockState.post).toHaveBeenNthCalledWith(6, "/admin/remote-nodes", {
			name: "Remote A",
			base_url: "https://remote.example.com",
		});
		expect(mockState.patch).toHaveBeenNthCalledWith(
			3,
			"/admin/remote-nodes/6",
			{
				base_url: "https://remote-b.example.com",
			},
		);
		expect(mockState.delete).toHaveBeenNthCalledWith(
			4,
			"/admin/remote-nodes/6",
		);
		expect(mockState.post).toHaveBeenNthCalledWith(
			7,
			"/admin/remote-nodes/6/test",
		);
		expect(mockState.post).toHaveBeenNthCalledWith(
			8,
			"/admin/remote-nodes/test",
			{
				base_url: "https://remote.example.com",
				access_key: "REMOTE",
				secret_key: "SECRET",
			},
		);
		expect(mockState.post).toHaveBeenNthCalledWith(
			9,
			"/admin/remote-nodes/6/enrollment-token",
		);
		expect(mockState.get).toHaveBeenNthCalledWith(
			6,
			"/admin/external-auth/provider-kinds",
		);
		expect(mockState.get).toHaveBeenNthCalledWith(
			7,
			"/admin/external-auth/providers?limit=20&after_value=provider&after_id=1",
		);
		expect(mockState.get).toHaveBeenNthCalledWith(
			8,
			"/admin/external-auth/providers/15",
		);
		expect(mockState.post).toHaveBeenNthCalledWith(
			10,
			"/admin/external-auth/providers",
			{
				client_id: "client-id",
				display_name: "Example IDP",
				icon_url: "/static/external-auth/example.svg",
				issuer_url: "https://idp.example.com",
				provider_kind: "oidc",
			},
		);
		expect(mockState.patch).toHaveBeenNthCalledWith(
			4,
			"/admin/external-auth/providers/15",
			{
				display_name: "Example IDP",
				enabled: true,
				icon_url: null,
			},
		);
		expect(mockState.post).toHaveBeenNthCalledWith(
			11,
			"/admin/external-auth/providers/15/test",
		);
		expect(mockState.delete).toHaveBeenNthCalledWith(
			5,
			"/admin/external-auth/providers/15",
		);

		expect(mockState.get).toHaveBeenNthCalledWith(9, "/admin/policy-groups/4");
		expect(mockState.post).toHaveBeenNthCalledWith(12, "/admin/policy-groups", {
			name: "Default Group",
			items: [{ policy_id: 3, priority: 1 }],
		});
		expect(mockState.patch).toHaveBeenNthCalledWith(
			5,
			"/admin/policy-groups/4",
			{
				is_default: true,
			},
		);
		expect(mockState.post).toHaveBeenNthCalledWith(
			13,
			"/admin/policy-groups/4/migrate-assignments",
			{
				target_group_id: 8,
			},
		);
		expect(mockState.delete).toHaveBeenNthCalledWith(
			6,
			"/admin/policy-groups/4",
		);

		expect(mockState.delete).toHaveBeenNthCalledWith(7, "/admin/shares/11");
		expect(mockState.delete).toHaveBeenNthCalledWith(8, "/admin/locks/12");
		expect(mockState.delete).toHaveBeenNthCalledWith(9, "/admin/locks/expired");

		expect(mockState.get).toHaveBeenNthCalledWith(10, "/admin/config/schema");
		expect(mockState.get).toHaveBeenNthCalledWith(
			11,
			"/admin/config/template-variables",
		);
		expect(mockState.get).toHaveBeenNthCalledWith(
			12,
			"/admin/config/mail.host",
		);
		expect(mockState.put).toHaveBeenNthCalledWith(
			2,
			"/admin/config/mail.host",
			{
				value: "smtp.example.com",
			},
		);
		expect(mockState.put).toHaveBeenNthCalledWith(
			3,
			"/admin/config/site.allowed_origins",
			{
				value: ["https://drive.example.com"],
				visibility: "public",
			},
		);
		expect(mockState.post).toHaveBeenNthCalledWith(
			14,
			"/admin/config/mail.host/action",
			{
				action: "reload",
			},
		);
		expect(mockState.post).toHaveBeenNthCalledWith(
			15,
			"/admin/config/mail/action",
			{
				action: "send_test_email",
				target_email: "ops@example.com",
			},
		);
		expect(mockState.post).toHaveBeenNthCalledWith(
			16,
			"/admin/config/mail/action",
			{
				action: "send_test_email",
				target_email: undefined,
			},
		);
		expect(mockState.delete).toHaveBeenNthCalledWith(
			10,
			"/admin/config/mail.host",
		);
	});

	it("uses the expected remote storage target endpoints", () => {
		adminRemoteNodeService.listStorageTargetConnectors(6, "zh-CN");
		adminRemoteNodeService.listStorageTargets(6);
		adminRemoteNodeService.createStorageTarget(6, {
			name: "Ingress A",
			connection: {
				connector_config: {
					format_version: 1,
					connector_id: "asterdrive.storage.local",
					schema_version: 1,
					values: { base_path: "tenant-a/incoming" },
				},
				credential: { mode: "none" },
			},
		});
		adminRemoteNodeService.updateStorageTarget(6, "igp_demo", {
			name: "Ingress B",
		});
		adminRemoteNodeService.deleteStorageTarget(6, "igp_demo");

		expect(mockState.get).toHaveBeenCalledWith(
			"/admin/remote-nodes/6/storage-target-connectors?locale=zh-CN",
		);
		expect(mockState.get).toHaveBeenCalledWith(
			"/admin/remote-nodes/6/storage-targets",
		);
		expect(mockState.post).toHaveBeenCalledWith(
			"/admin/remote-nodes/6/storage-targets",
			{
				name: "Ingress A",
				connection: {
					connector_config: {
						format_version: 1,
						connector_id: "asterdrive.storage.local",
						schema_version: 1,
						values: { base_path: "tenant-a/incoming" },
					},
					credential: { mode: "none" },
				},
			},
		);
		expect(mockState.patch).toHaveBeenCalledWith(
			"/admin/remote-nodes/6/storage-targets/igp_demo",
			{ name: "Ingress B" },
		);
		expect(mockState.delete).toHaveBeenCalledWith(
			"/admin/remote-nodes/6/storage-targets/igp_demo",
		);
	});

	it("creates storage policy migration tasks", () => {
		adminPolicyService.createMigration({
			source_policy_id: 3,
			target_policy_id: 9,
		});

		expect(mockState.post).toHaveBeenCalledWith("/admin/storage-migrations", {
			source_policy_id: 3,
			target_policy_id: 9,
		});
	});

	it("probes recovery and creates a confirmed forced purge task", () => {
		adminPolicyService.probeRecovery(7);
		adminPolicyService.previewForcedPurge(7);
		adminPolicyService.createForcedPurge(7, {
			impact_digest: "impact-hash",
			confirmation: "DELETE Lost policy",
			reason: "",
		});

		expect(mockState.post).toHaveBeenNthCalledWith(
			1,
			"/admin/policies/7/recovery-probe",
		);
		expect(mockState.post).toHaveBeenNthCalledWith(
			2,
			"/admin/policies/7/forced-purge-preview",
		);
		expect(mockState.post).toHaveBeenNthCalledWith(
			3,
			"/admin/policies/7/forced-purge",
			{
				impact_digest: "impact-hash",
				confirmation: "DELETE Lost policy",
				reason: "",
			},
		);
	});

	it("sets and clears folder policy bindings", () => {
		adminFolderService.setPolicy(9, { policy_id: 3 });
		adminFolderService.setPolicy(9, { policy_id: null });

		expect(mockState.put).toHaveBeenNthCalledWith(
			1,
			"/admin/folders/9/policy",
			{ policy_id: 3 },
		);
		expect(mockState.put).toHaveBeenNthCalledWith(
			2,
			"/admin/folders/9/policy",
			{ policy_id: null },
		);
	});

	it("creates blob maintenance tasks", () => {
		adminFileService.listFiles({
			limit: 25,
			after_value: "file",
			after_id: 50,
			name: "report",
			blob_id: 31,
			policy_id: 3,
			owner_user_id: 5,
			team_id: 8,
			deleted: true,
			sort_by: "size",
			sort_order: "desc",
		});
		adminFileService.getFile(21);
		adminFileService.listBlobs({
			limit: 10,
			after_value: "blob",
			after_id: 20,
			hash: "sha256:abc",
			policy_id: 3,
			storage_path: "tenant-a/archive.bin",
			ref_count_min: 0,
			ref_count_max: 2,
			size_min: 1024,
			size_max: 4096,
			sort_by: "size",
			sort_order: "asc",
		});
		adminFileService.getBlob(31);
		adminFileService.createBlobMaintenanceTask({
			action: "orphan_cleanup",
			blob_ids: [31, 32],
		});
		adminFileService.createBlobMaintenanceTask({
			action: "ref_count_reconcile",
		});

		expect(mockState.get).toHaveBeenNthCalledWith(
			1,
			"/admin/files?limit=25&after_value=file&after_id=50&name=report&blob_id=31&policy_id=3&owner_user_id=5&team_id=8&deleted=true&sort_by=size&sort_order=desc",
		);
		expect(mockState.get).toHaveBeenNthCalledWith(2, "/admin/files/21");
		expect(mockState.get).toHaveBeenNthCalledWith(
			3,
			"/admin/file-blobs?limit=10&after_value=blob&after_id=20&hash=sha256%3Aabc&policy_id=3&storage_path=tenant-a%2Farchive.bin&ref_count_min=0&ref_count_max=2&size_min=1024&size_max=4096&sort_by=size&sort_order=asc",
		);
		expect(mockState.get).toHaveBeenNthCalledWith(4, "/admin/file-blobs/31");
		expect(mockState.post).toHaveBeenCalledWith(
			"/admin/file-blobs/maintenance",
			{
				action: "orphan_cleanup",
				blob_ids: [31, 32],
			},
		);
		expect(mockState.post).toHaveBeenCalledWith(
			"/admin/file-blobs/maintenance",
			{
				action: "ref_count_reconcile",
			},
		);
	});

	it("checks and resumes storage policy migrations", () => {
		adminPolicyService.dryRunMigration({
			source_policy_id: 3,
			target_policy_id: 9,
		});
		adminTaskService.resumeStoragePolicyMigration(42);

		expect(mockState.post).toHaveBeenNthCalledWith(
			1,
			"/admin/storage-migrations/dry-run",
			{
				source_policy_id: 3,
				target_policy_id: 9,
			},
		);
		expect(mockState.post).toHaveBeenNthCalledWith(
			2,
			"/admin/storage-migrations/42/resume",
		);
	});

	it("omits null policy_group_id values from update user payloads", () => {
		adminUserService.update(5, {
			role: "admin" as never,
			policy_group_id: null,
		} as never);

		expect(mockState.patch).toHaveBeenCalledWith("/admin/users/5", {
			role: "admin",
		});
	});
});
