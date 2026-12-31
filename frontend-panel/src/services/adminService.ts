import { withQuery } from "@/lib/queryParams";
import { type ApiRequestConfig, api, downloadFile } from "@/services/http";
import type {
	ActionMessageResp,
	AddTeamMemberRequest,
	AdminConfigListQuery,
	AdminCreateTeamRequest,
	AdminExternalAuthProviderInfo,
	AdminExternalAuthProviderKindInfo,
	AdminExternalAuthProviderListQuery,
	AdminExternalAuthProviderPage,
	AdminFileBlobDetail,
	AdminFileBlobListQuery,
	AdminFileBlobPage,
	AdminFileDetail,
	AdminFileListQuery,
	AdminFilePage,
	AdminLockListQuery,
	AdminOverview,
	AdminOverviewQuery,
	AdminPolicyGroupListQuery,
	AdminPolicyListQuery,
	AdminRemoteNodeListQuery,
	AdminShareListQuery,
	AdminSharePage,
	AdminTaskCleanupRequest,
	AdminTaskListQuery,
	AdminTeamAuditLogListQuery,
	AdminTeamInfo,
	AdminTeamListQuery,
	AdminTeamMemberListQuery,
	AdminTeamPage,
	AdminUpdateTeamRequest,
	AdminUserInvitationInfo,
	AdminUserInvitationListQuery,
	AdminUserInvitationPage,
	AdminUserListQuery,
	ConfigActionType,
	ConfigSchemaItem,
	ConfigVisibility,
	CreateBlobMaintenanceTaskRequest,
	CreateExternalAuthProviderInput,
	CreatePolicyGroupRequest,
	CreatePolicyRequest,
	CreateRemoteNodeRequest,
	CreateStoragePolicyForcedPurgeRequest,
	CreateStoragePolicyMigrationRequest,
	CreateUserInvitationRequest,
	CreateUserReq,
	CreateUserResponse,
	DeletePolicyQuery,
	DryRunStoragePolicyMigrationRequest,
	ExecuteConfigActionRequest,
	ExecuteConfigActionResponse,
	ExecuteDraftStoragePolicyActionRequest,
	ExecuteSavedStoragePolicyActionRequest,
	ExternalAuthProviderTestParamsInput,
	ExternalAuthProviderTestResult,
	FolderInfo,
	ForceDeleteUserResponse,
	LockPage,
	MediaProcessingRuntimeStatus,
	MigratePolicyGroupAssignmentsRequest,
	PolicyGroupAssignmentMigrationResult,
	PromoteStoragePolicyConnectorRequest,
	RemoteCreateStorageTargetRequest,
	RemoteEnrollmentCommandInfo,
	RemoteNodeInfo,
	RemoteNodePage,
	RemoteStorageCapabilities,
	RemoteStorageTargetConnectorCatalog,
	RemoteStorageTargetInfo,
	RemoteUpdateStorageTargetRequest,
	RemovedCountResponse,
	ResetUserPasswordRequest,
	ShareInfo,
	StorageAuthorizationStartResponse,
	StorageConnectorCatalogQuery,
	StorageConnectorCredentialInfo,
	StorageConnectorDescriptor,
	StorageConnectorLocalizationCatalog,
	StorageConnectorLocalizationCatalogQuery,
	StoragePlacementSimulationInput,
	StoragePlacementSimulationResult,
	StoragePolicy,
	StoragePolicyActionResult,
	StoragePolicyCapacityInfo,
	StoragePolicyConnectionTestResult,
	StoragePolicyCredentialValidationResult,
	StoragePolicyForcedPurgePreview,
	StoragePolicyGroup,
	StoragePolicyGroupPage,
	StoragePolicyMigrationDryRun,
	StoragePolicyPage,
	StoragePolicyRecoveryProbe,
	SystemConfig,
	SystemConfigPage,
	SystemInfoResponse,
	TaskInfo,
	TaskPage,
	TeamAuditPage,
	TeamMemberPage,
	TemplateVariableGroup,
	TestPolicyParamsRequest,
	TestRemoteNodeParamsReq,
	UpdateExternalAuthProviderInput,
	UpdatePolicyGroupRequest,
	UpdatePolicyRequest,
	UpdateRemoteNodeRequest,
	UpdateTeamMemberRequest,
	UpdateUserRequest,
	UserInfo,
	UserPage,
} from "@/types/api";

export interface SetFolderPolicyRequest {
	policy_id: number | null;
}

// The admin PATCH endpoint rejects `policy_group_id: null`, and current callers
// only support assigning a group or leaving it unchanged. Strip accidental nulls
// here so broader callers cannot request an unsupported clear operation.
function sanitizeUpdateUserRequest(data: UpdateUserRequest): UpdateUserRequest {
	const rawData = data as UpdateUserRequest & {
		policy_group_id?: number | null;
	};
	if (rawData.policy_group_id != null) {
		return data;
	}

	const { policy_group_id: _policyGroupId, ...payload } = rawData;
	return payload;
}

export const adminOverviewService = {
	get: (params?: AdminOverviewQuery) =>
		api.get<AdminOverview>(
			withQuery("/admin/overview", {
				days: params?.days,
				timezone: params?.timezone,
				event_limit: params?.event_limit,
			}),
		),
};

export const adminSystemService = {
	getInfo: () => api.get<SystemInfoResponse>("/admin/system-info"),
};

// --- Users ---

export const adminUserService = {
	list: (params?: AdminUserListQuery, config?: ApiRequestConfig) =>
		api.get<UserPage>(
			withQuery("/admin/users", {
				limit: params?.limit,
				after_value: params?.after_value,
				after_id: params?.after_id,
				keyword: params?.keyword,
				role: params?.role,
				standing: params?.standing,
				status: params?.status,
				sort_by: params?.sort_by,
				sort_order: params?.sort_order,
			}),
			config,
		),

	get: (id: number, config?: ApiRequestConfig) =>
		api.get<UserInfo>(`/admin/users/${id}`, config),

	create: (data: CreateUserReq) =>
		api.post<CreateUserResponse>("/admin/users", data),

	update: (id: number, data: UpdateUserRequest) =>
		api.patch<UserInfo>(`/admin/users/${id}`, sanitizeUpdateUserRequest(data)),

	resetPassword: (id: number, data: ResetUserPasswordRequest) =>
		api.put<void>(`/admin/users/${id}/password`, data),

	revokeSessions: (id: number) =>
		api.post<void>(`/admin/users/${id}/sessions/revoke`),

	resetMfa: (id: number) => api.delete<void>(`/admin/users/${id}/mfa`),

	delete: (id: number) =>
		api.delete<ForceDeleteUserResponse>(`/admin/users/${id}`),

	listInvitations: (params?: AdminUserInvitationListQuery) =>
		api.get<AdminUserInvitationPage>(
			withQuery("/admin/users/invitations", {
				limit: params?.limit,
				after_created_at: params?.after_created_at,
				after_id: params?.after_id,
			}),
		),

	createInvitation: (data: CreateUserInvitationRequest) =>
		api.post<AdminUserInvitationInfo>("/admin/users/invitations", data),

	revokeInvitation: (id: number) =>
		api.post<AdminUserInvitationInfo>(`/admin/users/invitations/${id}/revoke`),
};

// --- Teams ---

export const adminTeamService = {
	list: (params?: AdminTeamListQuery) =>
		api.get<AdminTeamPage>(
			withQuery("/admin/teams", {
				limit: params?.limit,
				after_value: params?.after_value,
				after_id: params?.after_id,
				keyword: params?.keyword,
				archived: params?.archived,
				sort_by: params?.sort_by,
				sort_order: params?.sort_order,
			}),
		),

	get: (id: number) => api.get<AdminTeamInfo>(`/admin/teams/${id}`),

	create: (data: AdminCreateTeamRequest) =>
		api.post<AdminTeamInfo>("/admin/teams", data),

	update: (id: number, data: AdminUpdateTeamRequest) =>
		api.patch<AdminTeamInfo>(`/admin/teams/${id}`, data),

	delete: (id: number) => api.delete<void>(`/admin/teams/${id}`),
	restore: (id: number) =>
		api.post<AdminTeamInfo>(`/admin/teams/${id}/restore`),
	listAuditLogs: (id: number, params: AdminTeamAuditLogListQuery = {}) => {
		const { limit, after_value, after_id, ...filters } = params;

		return api.get<TeamAuditPage>(
			withQuery(`/admin/teams/${id}/audit-logs`, {
				limit,
				after_value,
				after_id,
				...filters,
			}),
		);
	},
	exportAuditLogs: (
		id: number,
		params: Omit<
			AdminTeamAuditLogListQuery,
			"limit" | "after_value" | "after_id"
		> = {},
	) =>
		downloadFile(
			withQuery(`/admin/teams/${id}/audit-logs/export`, params),
			undefined,
			`asterdrive-admin-team-${id}-audit.csv`,
		),
	listMembers: (id: number, params: AdminTeamMemberListQuery = {}) => {
		const { limit, after_value, after_id, sort_by, sort_order, ...filters } =
			params;

		return api.get<TeamMemberPage>(
			withQuery(`/admin/teams/${id}/members`, {
				limit,
				after_value,
				after_id,
				sort_by,
				sort_order,
				...filters,
			}),
		);
	},
	addMember: (id: number, data: AddTeamMemberRequest) =>
		api.post<TeamMemberPage["items"][number]>(
			`/admin/teams/${id}/members`,
			data,
		),
	updateMember: (
		id: number,
		memberUserId: number,
		data: UpdateTeamMemberRequest,
	) =>
		api.patch<TeamMemberPage["items"][number]>(
			`/admin/teams/${id}/members/${memberUserId}`,
			data,
		),
	removeMember: (id: number, memberUserId: number) =>
		api.delete<void>(`/admin/teams/${id}/members/${memberUserId}`),
};

// --- Policies ---

export const adminPolicyService = {
	list: (params?: AdminPolicyListQuery, config?: ApiRequestConfig) =>
		api.get<StoragePolicyPage>(
			withQuery("/admin/policies", {
				limit: params?.limit,
				after_value: params?.after_value,
				after_id: params?.after_id,
				keyword: params?.keyword,
				sort_by: params?.sort_by,
				sort_order: params?.sort_order,
			}),
			config,
		),

	listAll: async (pageSize = 100) => {
		if (!Number.isInteger(pageSize) || pageSize <= 0) {
			throw new Error("pageSize must be a positive integer");
		}

		const allPolicies: StoragePolicy[] = [];
		let cursor: StoragePolicyPage["next_cursor"] = null;
		let total = 0;
		let pageCount = 0;
		let maxPages = Number.POSITIVE_INFINITY;

		do {
			pageCount += 1;
			if (pageCount > maxPages) {
				throw new Error("pagination exceeded max iterations");
			}

			const previousCursor = cursor;
			const previousCount = allPolicies.length;
			const page = await adminPolicyService.list({
				limit: pageSize,
				after_value: cursor?.value,
				after_id: cursor?.id,
				sort_by: "id",
				sort_order: "asc",
			});
			allPolicies.push(...page.items);
			total = page.total;
			maxPages = Math.max(1, Math.ceil(total / pageSize)) + 2;
			cursor = page.next_cursor ?? null;
			if (cursor == null) {
				if (allPolicies.length < total && page.items.length === 0) {
					throw new Error("incomplete pages from adminPolicyService.list");
				}
				break;
			}
			if (page.items.length === 0) {
				throw new Error("incomplete pages from adminPolicyService.list");
			}
			if (
				previousCursor != null &&
				cursor.value === previousCursor.value &&
				cursor.id === previousCursor.id
			) {
				throw new Error("pagination did not make progress");
			}
			if (allPolicies.length <= previousCount) {
				throw new Error("pagination did not make progress");
			}
		} while (allPolicies.length < total && cursor != null);

		return allPolicies;
	},

	get: (id: number, config?: ApiRequestConfig) =>
		api.get<StoragePolicy>(`/admin/policies/${id}`, config),

	getCapacity: (id: number) =>
		api.get<StoragePolicyCapacityInfo>(`/admin/policies/${id}/capacity`),

	listStorageDriverDescriptors: (query?: StorageConnectorCatalogQuery) =>
		api.get<StorageConnectorDescriptor[]>(
			withQuery("/admin/policies/storage-drivers", {
				context: query?.context,
			}),
		),

	listStorageDriverLocalizations: (
		query?: StorageConnectorLocalizationCatalogQuery,
	) =>
		api.get<StorageConnectorLocalizationCatalog>(
			withQuery("/admin/policies/storage-drivers/localizations", {
				context: query?.context,
				locale: query?.locale,
			}),
		),

	create: (data: CreatePolicyRequest) =>
		api.post<StoragePolicy>("/admin/policies", data),

	update: (id: number, data: UpdatePolicyRequest) =>
		api.patch<StoragePolicy>(`/admin/policies/${id}`, data),

	delete: (id: number, params?: DeletePolicyQuery) =>
		api.delete<void>(
			withQuery(`/admin/policies/${id}`, {
				force: params?.force,
			}),
		),

	testConnection: (id: number) =>
		api.post<StoragePolicyConnectionTestResult>(`/admin/policies/${id}/test`),

	probeRecovery: (id: number) =>
		api.post<StoragePolicyRecoveryProbe>(
			`/admin/policies/${id}/recovery-probe`,
		),

	previewForcedPurge: (id: number) =>
		api.post<StoragePolicyForcedPurgePreview>(
			`/admin/policies/${id}/forced-purge-preview`,
		),

	createForcedPurge: (
		id: number,
		data: CreateStoragePolicyForcedPurgeRequest,
	) => api.post<TaskInfo>(`/admin/policies/${id}/forced-purge`, data),

	testParams: (data: TestPolicyParamsRequest) =>
		api.post<StoragePolicyConnectionTestResult>("/admin/policies/test", data),

	executeDraftPolicyAction: (data: ExecuteDraftStoragePolicyActionRequest) =>
		api.post<StoragePolicyActionResult>("/admin/policies/action", data),

	executeSavedPolicyAction: (
		id: number,
		data: ExecuteSavedStoragePolicyActionRequest,
	) =>
		api.post<StoragePolicyActionResult>(`/admin/policies/${id}/action`, data),

	promoteConnector: (id: number, data: PromoteStoragePolicyConnectorRequest) =>
		api.post<StoragePolicy>(`/admin/policies/${id}/promote-connector`, data),

	startStorageAuthorization: (id: number) =>
		api.post<StorageAuthorizationStartResponse>(
			`/admin/policies/${id}/storage-authorization/start`,
		),

	listStorageCredentials: (id: number) =>
		api.get<StorageConnectorCredentialInfo[]>(
			`/admin/policies/${id}/storage-credentials`,
		),

	validateStorageCredential: (id: number) =>
		api.post<StoragePolicyCredentialValidationResult>(
			`/admin/policies/${id}/storage-credentials/validate`,
		),

	createMigration: (data: CreateStoragePolicyMigrationRequest) =>
		api.post<TaskInfo>("/admin/storage-migrations", data),

	dryRunMigration: (data: DryRunStoragePolicyMigrationRequest) =>
		api.post<StoragePolicyMigrationDryRun>(
			"/admin/storage-migrations/dry-run",
			data,
		),
};

export const adminFolderService = {
	setPolicy: (id: number, data: SetFolderPolicyRequest) =>
		api.put<FolderInfo>(`/admin/folders/${id}/policy`, data),
};

export const adminRemoteNodeService = {
	list: (params?: AdminRemoteNodeListQuery) =>
		api.get<RemoteNodePage>(
			withQuery("/admin/remote-nodes", {
				limit: params?.limit,
				after_value: params?.after_value,
				after_id: params?.after_id,
				sort_by: params?.sort_by,
				sort_order: params?.sort_order,
			}),
		),

	get: (id: number) => api.get<RemoteNodeInfo>(`/admin/remote-nodes/${id}`),

	create: (data: CreateRemoteNodeRequest) =>
		api.post<RemoteNodeInfo>("/admin/remote-nodes", data),

	update: (id: number, data: UpdateRemoteNodeRequest) =>
		api.patch<RemoteNodeInfo>(`/admin/remote-nodes/${id}`, data),

	delete: (id: number) => api.delete<void>(`/admin/remote-nodes/${id}`),

	testConnection: (id: number) =>
		api.post<RemoteNodeInfo>(`/admin/remote-nodes/${id}/test`),

	testParams: (data: TestRemoteNodeParamsReq) =>
		api.post<RemoteStorageCapabilities>("/admin/remote-nodes/test", data),

	createEnrollmentCommand: (id: number) =>
		api.post<RemoteEnrollmentCommandInfo>(
			`/admin/remote-nodes/${id}/enrollment-token`,
		),

	listStorageTargets: (id: number) =>
		api.get<RemoteStorageTargetInfo[]>(
			`/admin/remote-nodes/${id}/storage-targets`,
		),

	listStorageTargetConnectors: (id: number, locale: string) =>
		api.get<RemoteStorageTargetConnectorCatalog>(
			withQuery(`/admin/remote-nodes/${id}/storage-target-connectors`, {
				locale,
			}),
		),

	createStorageTarget: (id: number, data: RemoteCreateStorageTargetRequest) =>
		api.post<RemoteStorageTargetInfo>(
			`/admin/remote-nodes/${id}/storage-targets`,
			data,
		),

	updateStorageTarget: (
		id: number,
		targetKey: string,
		data: RemoteUpdateStorageTargetRequest,
	) =>
		api.patch<RemoteStorageTargetInfo>(
			`/admin/remote-nodes/${id}/storage-targets/${encodeURIComponent(targetKey)}`,
			data,
		),

	deleteStorageTarget: (id: number, targetKey: string) =>
		api.delete<void>(
			`/admin/remote-nodes/${id}/storage-targets/${encodeURIComponent(targetKey)}`,
		),
};

// --- External Auth Providers ---

export const adminExternalAuthService = {
	listKinds: () =>
		api.get<AdminExternalAuthProviderKindInfo[]>(
			"/admin/external-auth/provider-kinds",
		),

	list: (params?: AdminExternalAuthProviderListQuery) =>
		api.get<AdminExternalAuthProviderPage>(
			withQuery("/admin/external-auth/providers", {
				limit: params?.limit,
				after_value: params?.after_value,
				after_id: params?.after_id,
			}),
		),

	get: (id: number) =>
		api.get<AdminExternalAuthProviderInfo>(
			`/admin/external-auth/providers/${id}`,
		),

	create: (data: CreateExternalAuthProviderInput) =>
		api.post<AdminExternalAuthProviderInfo>(
			"/admin/external-auth/providers",
			data,
		),

	update: (id: number, data: UpdateExternalAuthProviderInput) =>
		api.patch<AdminExternalAuthProviderInfo>(
			`/admin/external-auth/providers/${id}`,
			data,
		),

	delete: (id: number) =>
		api.delete<void>(`/admin/external-auth/providers/${id}`),

	test: (id: number) =>
		api.post<ExternalAuthProviderTestResult>(
			`/admin/external-auth/providers/${id}/test`,
		),

	testParams: (data: ExternalAuthProviderTestParamsInput) =>
		api.post<ExternalAuthProviderTestResult>(
			"/admin/external-auth/providers/test",
			data,
		),
};

// --- Policy Groups ---

export const adminPolicyGroupService = {
	list: (params?: AdminPolicyGroupListQuery) =>
		api.get<StoragePolicyGroupPage>(
			withQuery("/admin/policy-groups", {
				limit: params?.limit,
				after_value: params?.after_value,
				after_id: params?.after_id,
				sort_by: params?.sort_by,
				sort_order: params?.sort_order,
			}),
		),

	listAll: async (pageSize = 100) => {
		if (!Number.isInteger(pageSize) || pageSize <= 0) {
			throw new Error("pageSize must be a positive integer");
		}

		const allGroups: StoragePolicyGroup[] = [];
		let cursor: StoragePolicyGroupPage["next_cursor"] = null;
		let total = 0;
		let pageCount = 0;
		let maxPages = Number.POSITIVE_INFINITY;

		do {
			pageCount += 1;
			if (pageCount > maxPages) {
				throw new Error("pagination exceeded max iterations");
			}

			const previousCursor = cursor;
			const previousCount = allGroups.length;
			const page = await adminPolicyGroupService.list({
				limit: pageSize,
				after_value: cursor?.value,
				after_id: cursor?.id,
				sort_by: "id",
				sort_order: "asc",
			});
			allGroups.push(...page.items);
			total = page.total;
			maxPages = Math.max(1, Math.ceil(total / pageSize)) + 2;
			cursor = page.next_cursor ?? null;
			if (cursor == null) {
				if (allGroups.length < total && page.items.length === 0) {
					throw new Error("incomplete pages from adminPolicyGroupService.list");
				}
				break;
			}
			if (page.items.length === 0) {
				throw new Error("incomplete pages from adminPolicyGroupService.list");
			}
			if (
				previousCursor != null &&
				cursor.value === previousCursor.value &&
				cursor.id === previousCursor.id
			) {
				throw new Error("pagination did not make progress");
			}
			if (allGroups.length <= previousCount) {
				throw new Error("pagination did not make progress");
			}
		} while (allGroups.length < total && cursor != null);

		return allGroups;
	},

	get: (id: number) =>
		api.get<StoragePolicyGroup>(`/admin/policy-groups/${id}`),

	create: (data: CreatePolicyGroupRequest) =>
		api.post<StoragePolicyGroup>("/admin/policy-groups", data),

	update: (id: number, data: UpdatePolicyGroupRequest) =>
		api.patch<StoragePolicyGroup>(`/admin/policy-groups/${id}`, data),

	delete: (id: number) => api.delete<void>(`/admin/policy-groups/${id}`),

	simulate: (id: number, data: StoragePlacementSimulationInput) =>
		api.post<StoragePlacementSimulationResult>(
			`/admin/policy-groups/${id}/simulate`,
			data,
		),

	migrateAssignments: (
		id: number,
		data: MigratePolicyGroupAssignmentsRequest,
	) =>
		api.post<PolicyGroupAssignmentMigrationResult>(
			`/admin/policy-groups/${id}/migrate-assignments`,
			data,
		),
};

// --- WebDAV Locks ---

export type WebdavLock = LockPage["items"][number];
export type AdminShare = ShareInfo;

export const adminShareService = {
	list: (params?: AdminShareListQuery) =>
		api.get<AdminSharePage>(
			withQuery("/admin/shares", {
				limit: params?.limit,
				after_value: params?.after_value,
				after_id: params?.after_id,
				target_type: params?.target_type,
				user_id: params?.user_id,
				sort_by: params?.sort_by,
				sort_order: params?.sort_order,
			}),
		),

	delete: (id: number) => api.delete<void>(`/admin/shares/${id}`),
};

export const adminFileService = {
	listFiles: (params?: AdminFileListQuery) =>
		api.get<AdminFilePage>(
			withQuery("/admin/files", {
				limit: params?.limit,
				after_value: params?.after_value,
				after_id: params?.after_id,
				name: params?.name,
				blob_id: params?.blob_id,
				policy_id: params?.policy_id,
				owner_user_id: params?.owner_user_id,
				team_id: params?.team_id,
				deleted: params?.deleted,
				sort_by: params?.sort_by,
				sort_order: params?.sort_order,
			}),
		),

	getFile: (id: number) => api.get<AdminFileDetail>(`/admin/files/${id}`),

	listBlobs: (params?: AdminFileBlobListQuery) =>
		api.get<AdminFileBlobPage>(
			withQuery("/admin/file-blobs", {
				limit: params?.limit,
				after_value: params?.after_value,
				after_id: params?.after_id,
				hash: params?.hash,
				uploader_user_id: params?.uploader_user_id,
				health: params?.health,
				hash_kind: params?.hash_kind,
				policy_id: params?.policy_id,
				storage_path: params?.storage_path,
				ref_count_min: params?.ref_count_min,
				ref_count_max: params?.ref_count_max,
				size_min: params?.size_min,
				size_max: params?.size_max,
				sort_by: params?.sort_by,
				sort_order: params?.sort_order,
			}),
		),

	getBlob: (id: number) =>
		api.get<AdminFileBlobDetail>(`/admin/file-blobs/${id}`),

	createBlobMaintenanceTask: (body: CreateBlobMaintenanceTaskRequest) =>
		api.post<TaskInfo>("/admin/file-blobs/maintenance", body),
};

export const adminTaskService = {
	list: (params?: AdminTaskListQuery) =>
		api.get<TaskPage>(
			withQuery("/admin/tasks", {
				limit: params?.limit,
				after_id: params?.after_id,
				kind: params?.kind,
				status: params?.status,
			}),
		),

	cleanupCompleted: (data: AdminTaskCleanupRequest) =>
		api.post<RemovedCountResponse>("/admin/tasks/cleanup", data),

	resumeStoragePolicyMigration: (taskId: number) =>
		api.post<TaskInfo>(`/admin/storage-migrations/${taskId}/resume`),
};

export const adminLockService = {
	list: (params?: AdminLockListQuery) =>
		api.get<LockPage>(
			withQuery("/admin/locks", {
				limit: params?.limit,
				after_value: params?.after_value,
				after_id: params?.after_id,
				sort_by: params?.sort_by,
				sort_order: params?.sort_order,
			}),
		),

	forceUnlock: (id: number) => api.delete<void>(`/admin/locks/${id}`),

	cleanupExpired: () =>
		api.delete<RemovedCountResponse>("/admin/locks/expired"),
};

export const adminConfigService = {
	list: (params?: AdminConfigListQuery) =>
		api.get<SystemConfigPage>(
			withQuery("/admin/config", {
				limit: params?.limit,
				after_id: params?.after_id,
			}),
		),

	schema: () => api.get<ConfigSchemaItem[]>("/admin/config/schema"),

	templateVariables: () =>
		api.get<TemplateVariableGroup[]>("/admin/config/template-variables"),

	mediaProcessingStatus: () =>
		api.get<MediaProcessingRuntimeStatus>(
			"/admin/config/media-processing-status",
		),

	get: (key: string) => api.get<SystemConfig>(`/admin/config/${key}`),

	set: (key: string, value: string | string[], visibility?: ConfigVisibility) =>
		api.put<SystemConfig>(
			`/admin/config/${key}`,
			visibility ? { value, visibility } : { value },
		),

	delete: (key: string) => api.delete<void>(`/admin/config/${key}`),

	action: (key: string, data: ExecuteConfigActionRequest) =>
		api.post<ExecuteConfigActionResponse>(`/admin/config/${key}/action`, data),

	sendTestEmail: (targetEmail?: string) =>
		api.post<ActionMessageResp>("/admin/config/mail/action", {
			action: "send_test_email" satisfies ConfigActionType,
			target_email: targetEmail,
		}),
};
