import { adminPolicyService, adminUserService } from "@/services/adminService";
import type { StoragePolicy, StringIdCursor, UserInfo } from "@/types/api";

export type AdminLookupKind = "users" | "policies";
export type AdminLookupOption = {
	id: number;
	label: string;
	description: string;
};
export type AdminLookupSearchResult = {
	items: AdminLookupOption[];
	total: number;
	nextCursor: StringIdCursor | null;
};

function userOption(user: UserInfo): AdminLookupOption {
	return { id: user.id, label: user.username, description: user.email };
}
function policyOption(policy: StoragePolicy): AdminLookupOption {
	return { id: policy.id, label: policy.name, description: `#${policy.id}` };
}

// HTTP adapter; the admin route owns the bounded, short-lived lookup cache.
export const adminLookupService = {
	async search(
		kind: AdminLookupKind,
		keyword: string,
		cursor: StringIdCursor | null,
		signal: AbortSignal,
	): Promise<AdminLookupSearchResult> {
		const params = {
			keyword: keyword.trim() || undefined,
			after_value: cursor?.value,
			after_id: cursor?.id,
			limit: 20,
			sort_by: "id" as const,
			sort_order: "asc" as const,
		};
		if (kind === "users") {
			const page = await adminUserService.list(params, { signal });
			return {
				items: page.items.map(userOption),
				nextCursor: page.next_cursor ?? null,
				total: page.total,
			};
		}
		const page = await adminPolicyService.list(params, { signal });
		return {
			items: page.items.map(policyOption),
			nextCursor: page.next_cursor ?? null,
			total: page.total,
		};
	},
	async get(kind: AdminLookupKind, id: number, signal: AbortSignal) {
		return kind === "users"
			? userOption(await adminUserService.get(id, { signal }))
			: policyOption(await adminPolicyService.get(id, { signal }));
	},
};
