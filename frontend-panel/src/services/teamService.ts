import { withQuery } from "@/lib/queryParams";
import { api, downloadFile } from "@/services/http";
import type {
	AddTeamMemberRequest,
	CreateTeamRequest,
	TeamAuditLogListQuery,
	TeamAuditPage,
	TeamInfo,
	TeamInfoPage,
	TeamListQuery,
	TeamMemberListQuery,
	TeamMemberPage,
	UpdateTeamMemberRequest,
	UpdateTeamRequest,
} from "@/types/api";

const TEAM_LIST_ALL_PAGE_SIZE = 200;

export const teamService = {
	list: (params?: TeamListQuery) =>
		api.get<TeamInfoPage>(
			withQuery("/teams", {
				archived: params?.archived,
				keyword: params?.keyword,
				limit: params?.limit,
				after_value: params?.after_value,
				after_id: params?.after_id,
			}),
		),

	listAll: async (
		params: Omit<TeamListQuery, "limit" | "after_value" | "after_id"> = {},
	) => {
		const teams: TeamInfo[] = [];
		let cursor: TeamInfoPage["next_cursor"] = null;
		let pageCount = 0;
		let total = Number.POSITIVE_INFINITY;
		const maxPages = () =>
			Math.max(1, Math.ceil(total / TEAM_LIST_ALL_PAGE_SIZE)) + 2;

		do {
			pageCount += 1;
			if (pageCount > maxPages()) {
				throw new Error("pagination exceeded max iterations");
			}
			const page = await teamService.list({
				...params,
				limit: TEAM_LIST_ALL_PAGE_SIZE,
				after_value: cursor?.value,
				after_id: cursor?.id,
			});
			teams.push(...page.items);
			total = Number.isFinite(page.total) ? page.total : teams.length;
			const nextCursor = page.next_cursor ?? null;
			if (nextCursor == null) break;
			if (
				cursor != null &&
				nextCursor.value === cursor.value &&
				nextCursor.id === cursor.id
			) {
				throw new Error("pagination did not make progress");
			}
			if (page.items.length === 0) {
				throw new Error("incomplete pages from teamService.list");
			}
			cursor = nextCursor;
		} while (teams.length < total && cursor != null);

		return teams;
	},
	get: (id: number) => api.get<TeamInfo>(`/teams/${id}`),
	create: (data: CreateTeamRequest) => api.post<TeamInfo>("/teams", data),
	update: (id: number, data: UpdateTeamRequest) =>
		api.patch<TeamInfo>(`/teams/${id}`, data),
	delete: (id: number) => api.delete<void>(`/teams/${id}`),
	restore: (id: number) => api.post<TeamInfo>(`/teams/${id}/restore`),
	listAuditLogs: (id: number, params: TeamAuditLogListQuery = {}) => {
		const { limit, after_value, after_id, ...filters } = params;

		return api.get<TeamAuditPage>(
			withQuery(`/teams/${id}/audit-logs`, {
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
			TeamAuditLogListQuery,
			"limit" | "after_value" | "after_id"
		> = {},
	) =>
		downloadFile(
			withQuery(`/teams/${id}/audit-logs/export`, params),
			undefined,
			`asterdrive-team-${id}-audit.csv`,
		),
	listMembers: (id: number, params: TeamMemberListQuery = {}) => {
		const { limit, after_value, after_id, ...filters } = params;

		return api.get<TeamMemberPage>(
			withQuery(`/teams/${id}/members`, {
				limit,
				after_value,
				after_id,
				...filters,
			}),
		);
	},
	addMember: (id: number, data: AddTeamMemberRequest) =>
		api.post<TeamMemberPage["items"][number]>(`/teams/${id}/members`, data),
	updateMember: (
		id: number,
		memberUserId: number,
		data: UpdateTeamMemberRequest,
	) =>
		api.patch<TeamMemberPage["items"][number]>(
			`/teams/${id}/members/${memberUserId}`,
			data,
		),
	removeMember: (id: number, memberUserId: number) =>
		api.delete<void>(`/teams/${id}/members/${memberUserId}`),
};
