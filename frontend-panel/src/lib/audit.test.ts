import { describe, expect, it } from "vitest";
import {
	formatAuditAction,
	formatAuditDetail,
	formatAuditEntityType,
	formatAuditSummary,
	formatAuditTarget,
	formatAuditTargetType,
	getAuditActionBadgeClass,
	isAuditEntityType,
} from "@/lib/audit";
import { createMockTWithInterpolation } from "@/test/i18n";
import type { AuditLogEntry } from "@/types/api";

describe("audit i18n formatting", () => {
	it("uses admin audit translations before falling back to raw keys", () => {
		const t = createMockTWithInterpolation({
			"admin:audit_action_file_delete": "Deleted file",
			"admin:audit_action_offline_download": "Created link import task",
			"admin:audit_action_follower_object_write": "Follower wrote object",
			"admin:audit_action_tag_attach": "Attached tag",
			"admin:audit_action_team_webdav_account_create":
				"Created team WebDAV account",
			"admin:audit_action_webdav_account_create": "Created WebDAV account",
			"admin:audit_entity_type_resource_lock": "Resource lock",
			"admin:audit_entity_type_tag": "Tag",
		});

		expect(formatAuditAction(t, "file_delete")).toBe("Deleted file");
		expect(formatAuditAction(t, "offline_download")).toBe(
			"Created link import task",
		);
		expect(formatAuditAction(t, "follower_object_write")).toBe(
			"Follower wrote object",
		);
		expect(formatAuditAction(t, "tag_attach")).toBe("Attached tag");
		expect(formatAuditAction(t, "webdav_account_create")).toBe(
			"Created WebDAV account",
		);
		expect(formatAuditAction(t, "team_webdav_account_create")).toBe(
			"Created team WebDAV account",
		);
		expect(formatAuditEntityType(t, "resource_lock")).toBe("Resource lock");
		expect(formatAuditEntityType(t, "tag")).toBe("Tag");
	});

	it("keeps legacy settings translations as a fallback for team audit entries", () => {
		const t = createMockTWithInterpolation({
			"settings:team_member_add": "Member added",
		});

		expect(formatAuditAction(t, "team_member_add")).toBe("Member added");
	});

	it("falls back to raw values when no translation exists", () => {
		const t = createMockTWithInterpolation();

		expect(formatAuditAction(t, "unknown_action")).toBe("unknown_action");
		expect(formatAuditEntityType(t, "unknown_entity")).toBe("unknown_entity");
		expect(formatAuditEntityType(t, null)).toBe("---");
	});

	it("maps common audit actions to the same badge palette used by admin pages", () => {
		expect(getAuditActionBadgeClass("file_delete")).toContain("border-red-200");
		expect(getAuditActionBadgeClass("file_upload")).toContain(
			"border-emerald-200",
		);
		expect(getAuditActionBadgeClass("share_create")).toContain(
			"border-sky-200",
		);
		expect(getAuditActionBadgeClass("tag_delete")).toContain("border-red-200");
		expect(getAuditActionBadgeClass("tag_attach")).toContain("border-sky-200");
		expect(getAuditActionBadgeClass("user_login")).toContain(
			"border-amber-200",
		);
		expect(getAuditActionBadgeClass("config_update")).toContain(
			"border-border",
		);
	});

	it("falls back to the neutral palette for uncategorized actions", () => {
		expect(getAuditActionBadgeClass("admin_create_user")).toContain(
			"border-border",
		);
		expect(getAuditActionBadgeClass("team_member_add")).toContain(
			"border-border",
		);
		expect(getAuditActionBadgeClass("unknown_action")).toContain(
			"border-border",
		);
	});

	it("prefers structured presentation messages when they are available", () => {
		const t = createMockTWithInterpolation({
			"admin:audit_entity_type_file": "File",
			"admin:audit_presentation_config_value_updated":
				"Value changed to {{value}}",
			"admin:audit_presentation_file": "{{name}} · File",
			"admin:audit_presentation_file_upload": "Uploaded via presentation",
		});
		const entry = {
			action: "file_upload",
			entity_name: "legacy.txt",
			entity_type: "folder",
			presentation: {
				detail: {
					code: "config_value_updated",
					params: { value: "enabled" },
				},
				summary: { code: "file_upload" },
				target: {
					code: "file",
					params: { name: "report.pdf" },
				},
			},
		} as AuditLogEntry;

		expect(formatAuditSummary(t, entry)).toBe("Uploaded via presentation");
		expect(formatAuditTarget(t, entry)).toBe("report.pdf · File");
		expect(formatAuditTargetType(t, entry)).toBe("File");
		expect(formatAuditDetail(t, entry)).toBe("Value changed to enabled");
	});

	it.each([
		[
			"webdav_account_updated",
			{ new_root_folder_path: "/Docs" },
			"All files → /Docs",
		],
		[
			"team_webdav_account_updated",
			{ old_root_folder_path: "/Work" },
			"/Work → All files",
		],
		["webdav_account_updated", {}, "All files → All files"],
		[
			"team_webdav_account_updated",
			{ old_root_folder_id: 42 },
			"#42 → All files",
		],
	] as const)(
		"formats %s scope with missing paths (%j)",
		(code, params, expected) => {
			const t = createMockTWithInterpolation({
				"core:all_files": "All files",
				[`admin:audit_presentation_${code}`]:
					"{{old_root_folder_path}} → {{new_root_folder_path}}",
			});
			expect(
				formatAuditDetail(t, {
					action:
						code === "webdav_account_updated"
							? "webdav_account_update"
							: "team_webdav_account_update",
					presentation: { detail: { code, params } },
				}),
			).toBe(expected);
		},
	);

	it("formats the enabled-state transition of a unified WebDAV account update", () => {
		const t = createMockTWithInterpolation({
			"core:all_files": "All files",
			"admin:audit_presentation_webdav_account_updated":
				"{{old_root_folder_path}} → {{new_root_folder_path}}, active {{old_is_active}} → {{new_is_active}}",
		});
		expect(
			formatAuditDetail(t, {
				action: "webdav_account_update",
				presentation: {
					detail: {
						code: "webdav_account_updated",
						params: {
							new_root_folder_path: "/Work",
							old_is_active: true,
							new_is_active: false,
						},
					},
				},
			}),
		).toBe("All files → /Work, active true → false");
	});

	it("formats presentation summary codes as actions before matching detail templates", () => {
		const t = createMockTWithInterpolation({
			"admin:audit_action_mail_delivery_failed": "Email delivery failed",
			"admin:audit_presentation_mail_delivery_failed":
				"{{template_code}} to {{to_address}} failed: {{error}}",
		});
		const entry = {
			action: "mail_delivery_failed",
			entity_name: "mail",
			entity_type: "mail",
			presentation: {
				detail: {
					code: "mail_delivery_failed",
					params: {
						error: "smtp unavailable",
						template_code: "smtp_test",
						to_address: "alice@example.com",
					},
				},
				summary: { code: "mail_delivery_failed" },
				target: {
					code: "mail",
					params: { name: "mail" },
				},
			},
		} as AuditLogEntry;

		expect(formatAuditSummary(t, entry)).toBe("Email delivery failed");
		expect(formatAuditDetail(t, entry)).toBe(
			"smtp_test to alice@example.com failed: smtp unavailable",
		);
	});

	it("renders forced policy purge audit details from the exposed fields", () => {
		const t = createMockTWithInterpolation({
			"admin:audit_presentation_storage_policy_forced_purge_task_created":
				"Task {{task_id}}, impact digest {{impact_digest}}",
		});
		const entry = {
			action: "admin_create_storage_policy_forced_purge_task",
			presentation: {
				detail: {
					code: "storage_policy_forced_purge_task_created",
					params: { impact_digest: "impact-hash", task_id: 42 },
				},
			},
		} as AuditLogEntry;

		expect(formatAuditDetail(t, entry)).toBe(
			"Task 42, impact digest impact-hash",
		);
	});

	it("falls back safely when presentation codes are unknown or missing", () => {
		const t = createMockTWithInterpolation({
			"admin:audit_action_file_delete": "Deleted file",
			"admin:audit_entity_type_file": "File",
		});
		const entry = {
			action: "file_delete",
			entity_name: null,
			entity_type: "file",
			presentation: {
				detail: { code: "unknown_detail" },
				summary: { code: "unknown_summary" },
				target: { code: "unknown_target" },
			},
		} as AuditLogEntry;

		expect(formatAuditSummary(t, entry)).toBe("Deleted file");
		expect(formatAuditTarget(t, entry)).toBe("File");
		expect(formatAuditTargetType(t, entry)).toBe("File");
		expect(formatAuditDetail(t, entry)).toBeUndefined();
	});

	it("ignores array params in presentation messages", () => {
		const t = createMockTWithInterpolation({
			"admin:audit_presentation_config_value_updated": "Value {{0}}",
		});
		const entry = {
			action: "file_delete",
			entity_name: null,
			entity_type: "file",
			presentation: {
				detail: {
					code: "config_value_updated",
					params: ["unexpected"],
				},
			},
		} as AuditLogEntry;

		expect(formatAuditDetail(t, entry)).toBe("Value {{0}}");
	});

	it("formats offline download presentation details from structured params", () => {
		const t = createMockTWithInterpolation({
			"admin:audit_presentation_offline_download_created":
				"Import from {{source}} to folder {{target_folder_id}}",
		});
		const entry = {
			action: "offline_download",
			presentation: {
				detail: {
					code: "offline_download_created",
					params: {
						source: "https://example.test/archive.zip",
						target_folder_id: 42,
					},
				},
			},
		} as AuditLogEntry;

		expect(formatAuditDetail(t, entry)).toBe(
			"Import from https://example.test/archive.zip to folder 42",
		);
	});

	it("interpolates storage action connector ids from structured params", () => {
		const t = createMockTWithInterpolation({
			"admin:audit_presentation_storage_policy_action_triggered":
				"Triggered {{connector_id}} action {{action}}, draft {{used_draft_values}}, remote mutation {{mutates_remote_state}}",
		});
		const entry = {
			action: "admin_trigger_storage_action",
			presentation: {
				detail: {
					code: "storage_policy_action_triggered",
					params: {
						action: "storage_credential_oauth",
						connector_id: "asterdrive.storage.onedrive",
						mutates_remote_state: false,
						used_draft_values: false,
					},
				},
			},
		} as AuditLogEntry;

		expect(formatAuditDetail(t, entry)).toBe(
			"Triggered asterdrive.storage.onedrive action storage_credential_oauth, draft false, remote mutation false",
		);
	});
});

describe("administrator content inspection presentation", () => {
	it("shows a distinct target account and localizes reason/result while retaining the supplied remark", () => {
		const t = createMockTWithInterpolation({
			"admin:audit_entity_type_user": "用户",
			"admin:content_reason_security_investigation": "安全调查",
			"admin:content_result_authorized": "已授权查看",
			"admin:audit_presentation_admin_content_access":
				"原因 {{reason}} · 结果 {{result}}",
			"admin:content_audit_remark": "备注：",
		});
		expect(
			formatAuditTarget(t, {
				entity_name: "target-user",
				entity_type: "user",
				presentation: {
					target: {
						code: "user",
						params: { id: 42, name: "target-user", display_identity: true },
					},
				},
			}),
		).toBe("target-user (#42)");
		expect(
			formatAuditTarget(t, {
				entity_name: null,
				entity_type: "user",
				presentation: {
					target: { code: "user", params: { id: 42, display_identity: true } },
				},
			}),
		).toBe("#42");
		expect(
			formatAuditDetail(t, {
				action: "admin_workspace_inspect",
				presentation: {
					detail: {
						code: "admin_content_access",
						params: {
							reason: "security_investigation",
							result: "authorized",
							remark: "用户报告 <case-42>",
						},
					},
				},
			}),
		).toBe("原因 安全调查 · 结果 已授权查看 · 备注：用户报告 <case-42>");
	});
	it("omits absent remarks and preserves unknown historical enum values", () => {
		const t = createMockTWithInterpolation({
			"admin:audit_presentation_admin_content_access":
				"{{reason}} · {{result}}",
		});
		expect(
			formatAuditDetail(t, {
				action: "admin_workspace_inspect",
				presentation: {
					detail: {
						code: "admin_content_access",
						params: {
							reason: "historical_reason",
							result: "historical_result",
							remark: "  ",
						},
					},
				},
			}),
		).toBe("historical_reason · historical_result");
	});
});

it("renders missing inspection reason/result and partial target identity without inventing evidence", () => {
	const t = createMockTWithInterpolation({
		"admin:audit_entity_type_user": "用户",
		"admin:audit_presentation_admin_content_access": "{{reason}} · {{result}}",
	});
	expect(
		formatAuditDetail(t, {
			action: "admin_file_download",
			presentation: { detail: { code: "admin_content_access", params: {} } },
		}),
	).toBe("— · —");
	expect(
		formatAuditTarget(t, {
			entity_type: "user",
			presentation: {
				target: {
					code: "user",
					params: { display_identity: true, name: "snapshot-name" },
				},
			},
		}),
	).toBe("snapshot-name");
	expect(
		formatAuditTarget(t, {
			entity_type: "user",
			presentation: {
				target: { code: "user", params: { display_identity: true } },
			},
		}),
	).toBe("用户");
});

describe("remote storage target audit names", () => {
	it("uses current filter, translation, and badge keys", () => {
		const t = createMockTWithInterpolation({
			"admin:audit_action_admin_delete_remote_storage_target":
				"Deleted remote target",
			"admin:audit_entity_type_remote_storage_target": "Remote storage target",
			"admin:audit_presentation_remote_storage_target_snapshot":
				"{{target_key}} uses {{driver_type}}",
		});
		expect(isAuditEntityType("remote_storage_target")).toBe(true);
		expect(isAuditEntityType("remote_ingress_profile")).toBe(false);
		expect(formatAuditAction(t, "admin_delete_remote_storage_target")).toBe(
			"Deleted remote target",
		);
		expect(formatAuditEntityType(t, "remote_storage_target")).toBe(
			"Remote storage target",
		);
		expect(
			getAuditActionBadgeClass("admin_delete_remote_storage_target"),
		).toContain("border-red-200");
		const entry = {
			action: "admin_create_remote_storage_target",
			entity_type: "remote_storage_target",
			presentation: {
				detail: {
					code: "remote_storage_target_snapshot",
					params: { target_key: "rst_history", driver_type: "s3" },
				},
			},
		} as AuditLogEntry;
		expect(formatAuditDetail(t, entry)).toBe("rst_history uses s3");
	});
});
