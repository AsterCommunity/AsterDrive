import { withQuery } from "@/lib/queryParams";
import { api, downloadFile } from "@/services/http";
import type { AuditLogListQuery, AuditLogPage } from "@/types/api";

export const auditService = {
	list: (params: AuditLogListQuery = {}) => {
		const { limit, after_value, after_id, sort_by, sort_order, ...filters } =
			params;

		return api.get<AuditLogPage>(
			withQuery("/admin/audit-logs", {
				limit,
				after_value,
				after_id,
				sort_by,
				sort_order,
				...filters,
			}),
		);
	},
	export: (
		params: Omit<AuditLogListQuery, "limit" | "after_value" | "after_id"> = {},
	) =>
		downloadFile(
			withQuery("/admin/audit-logs/export", params),
			undefined,
			"asterdrive-audit.csv",
		),
};
