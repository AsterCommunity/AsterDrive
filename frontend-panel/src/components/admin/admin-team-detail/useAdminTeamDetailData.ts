import { useCallback, useEffect, useRef, useState } from "react";
import { handleApiError } from "@/hooks/useApiError";
import type { SortOrder } from "@/lib/pagination";
import { adminTeamService } from "@/services/adminService";
import type { AdminTeamMemberSortBy } from "@/types/adminSort";
import type {
	AdminTeamInfo,
	TeamAuditEntryInfo,
	TeamMemberInfo,
	TeamMemberRole,
	UserStatus,
} from "@/types/api";
import {
	ADMIN_TEAM_DETAIL_AUDIT_PAGE_SIZE,
	ADMIN_TEAM_DETAIL_MEMBER_PAGE_SIZE,
} from "./adminTeamDetailState";

interface AdminTeamMemberFilters {
	keyword?: string;
	role?: TeamMemberRole;
	status?: UserStatus;
}

interface AdminTeamAuditPosition {
	cursor: string | undefined;
	nextCursor: string | null;
	teamId: number;
}

interface UseAdminTeamDetailDataArgs {
	auditCursor: string | undefined;
	memberFilters: AdminTeamMemberFilters;
	memberOffset: number;
	memberSortBy: AdminTeamMemberSortBy;
	memberSortOrder: SortOrder;
	teamId: number;
}

export function useAdminTeamDetailData({
	auditCursor,
	memberFilters,
	memberOffset,
	memberSortBy,
	memberSortOrder,
	teamId,
}: UseAdminTeamDetailDataArgs) {
	const [auditEntries, setAuditEntries] = useState<TeamAuditEntryInfo[]>([]);
	const [auditLoading, setAuditLoading] = useState(false);
	const [auditPosition, setAuditPosition] =
		useState<AdminTeamAuditPosition | null>(null);
	const [auditTotal, setAuditTotal] = useState(0);
	const [detailLoading, setDetailLoading] = useState(false);
	const [memberLoading, setMemberLoading] = useState(false);
	const [memberTotal, setMemberTotal] = useState(0);
	const [members, setMembers] = useState<TeamMemberInfo[]>([]);
	const [managerCount, setManagerCount] = useState(0);
	const [ownerCount, setOwnerCount] = useState(0);
	const [team, setTeam] = useState<AdminTeamInfo | null>(null);
	const auditRequestIdRef = useRef(0);
	const detailRequestIdRef = useRef(0);
	const memberRequestIdRef = useRef(0);
	// The loaded page's next cursor only applies while the same team and page are shown.
	const auditNextCursor =
		auditPosition?.teamId === teamId && auditPosition.cursor === auditCursor
			? auditPosition.nextCursor
			: null;

	const loadTeamDetail = useCallback(async (nextTeamId: number) => {
		const requestId = ++detailRequestIdRef.current;
		setDetailLoading(true);
		try {
			const detail = await adminTeamService.get(nextTeamId);
			if (requestId !== detailRequestIdRef.current) {
				return;
			}
			setTeam(detail);
		} catch (error) {
			if (requestId !== detailRequestIdRef.current) {
				return;
			}
			setTeam(null);
			handleApiError(error);
		} finally {
			if (requestId === detailRequestIdRef.current) {
				setDetailLoading(false);
			}
		}
	}, []);

	const loadMembers = useCallback(
		async (
			nextTeamId: number,
			nextOffset = memberOffset,
			nextFilters: AdminTeamMemberFilters = memberFilters,
			nextSortBy: AdminTeamMemberSortBy = memberSortBy,
			nextSortOrder: SortOrder = memberSortOrder,
		) => {
			const requestId = ++memberRequestIdRef.current;
			setMemberLoading(true);
			try {
				const page = await adminTeamService.listMembers(nextTeamId, {
					keyword: nextFilters.keyword,
					role: nextFilters.role,
					status: nextFilters.status,
					limit: ADMIN_TEAM_DETAIL_MEMBER_PAGE_SIZE,
					offset: nextOffset,
					sort_by: nextSortBy,
					sort_order: nextSortOrder,
				});
				if (requestId !== memberRequestIdRef.current) {
					return;
				}
				setMembers(page.items);
				setMemberTotal(page.total);
				setOwnerCount(page.owner_count);
				setManagerCount(page.manager_count);
			} catch (error) {
				if (requestId !== memberRequestIdRef.current) {
					return;
				}
				setMembers([]);
				setMemberTotal(0);
				setOwnerCount(0);
				setManagerCount(0);
				handleApiError(error);
			} finally {
				if (requestId === memberRequestIdRef.current) {
					setMemberLoading(false);
				}
			}
		},
		[memberFilters, memberOffset, memberSortBy, memberSortOrder],
	);

	const loadAuditEntries = useCallback(
		async (nextTeamId: number, cursor = auditCursor) => {
			const requestId = ++auditRequestIdRef.current;
			setAuditLoading(true);
			try {
				const page = await adminTeamService.listAuditLogs(nextTeamId, {
					limit: ADMIN_TEAM_DETAIL_AUDIT_PAGE_SIZE,
					cursor,
				});
				if (requestId !== auditRequestIdRef.current) {
					return;
				}
				setAuditEntries(page.items);
				setAuditTotal(page.total);
				setAuditPosition({
					cursor,
					nextCursor: page.next_cursor ?? null,
					teamId: nextTeamId,
				});
			} catch (error) {
				if (requestId !== auditRequestIdRef.current) {
					return;
				}
				setAuditEntries([]);
				setAuditTotal(0);
				setAuditPosition(null);
				handleApiError(error);
			} finally {
				if (requestId === auditRequestIdRef.current) {
					setAuditLoading(false);
				}
			}
		},
		[auditCursor],
	);

	useEffect(() => {
		setTeam(null);
		void loadTeamDetail(teamId);
		return () => {
			detailRequestIdRef.current += 1;
		};
	}, [loadTeamDetail, teamId]);

	useEffect(() => {
		void loadAuditEntries(teamId, auditCursor);
		return () => {
			auditRequestIdRef.current += 1;
		};
	}, [auditCursor, loadAuditEntries, teamId]);

	useEffect(() => {
		void loadMembers(
			teamId,
			memberOffset,
			memberFilters,
			memberSortBy,
			memberSortOrder,
		);
		return () => {
			memberRequestIdRef.current += 1;
		};
	}, [
		memberFilters,
		memberOffset,
		memberSortBy,
		memberSortOrder,
		teamId,
		loadMembers,
	]);

	return {
		auditEntries,
		auditLoading,
		auditNextCursor,
		auditTotal,
		detailLoading,
		loadAuditEntries,
		loadMembers,
		loadTeamDetail,
		managerCount,
		memberLoading,
		memberTotal,
		members,
		ownerCount,
		team,
	};
}
