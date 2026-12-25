import { withQuery } from "@/lib/queryParams";
import type {
	CreateWebdavAccountRequest,
	TeamWebdavAccountListQuery,
	TestWebdavConnectionRequest,
	UpdateWebdavAccountRequest,
	WebdavAccount,
	WebdavAccountCreated,
	WebdavAccountListQuery,
	WebdavAccountPage,
	WebdavSettingsInfo,
} from "@/types/api";
import { api } from "./http";

export const webdavAccountService = {
	settings: () => api.get<WebdavSettingsInfo>("/webdav-accounts/settings"),

	list: (params?: WebdavAccountListQuery) =>
		api.get<WebdavAccountPage>(withQuery("/webdav-accounts", params)),

	listForTeam: (teamId: number, params?: TeamWebdavAccountListQuery) =>
		api.get<WebdavAccountPage>(
			withQuery(`/teams/${teamId}/webdav-accounts`, params),
		),

	create: (data: CreateWebdavAccountRequest) =>
		api.post<WebdavAccountCreated>("/webdav-accounts", data),

	createForTeam: (teamId: number, data: CreateWebdavAccountRequest) =>
		api.post<WebdavAccountCreated>(`/teams/${teamId}/webdav-accounts`, data),

	update: (id: number, data: UpdateWebdavAccountRequest) =>
		api.patch<WebdavAccount>(`/webdav-accounts/${id}`, data),

	updateForTeam: (
		teamId: number,
		id: number,
		data: UpdateWebdavAccountRequest,
	) => api.patch<WebdavAccount>(`/teams/${teamId}/webdav-accounts/${id}`, data),

	delete: (id: number) => api.delete<void>(`/webdav-accounts/${id}`),

	deleteForTeam: (teamId: number, id: number) =>
		api.delete<void>(`/teams/${teamId}/webdav-accounts/${id}`),

	test: (data: TestWebdavConnectionRequest) =>
		api.post<void>("/webdav-accounts/test", data),
};
