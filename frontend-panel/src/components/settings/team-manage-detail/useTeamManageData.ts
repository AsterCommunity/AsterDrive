import { useCallback, useEffect, useRef, useState } from "react";
import { handleApiError } from "@/hooks/useApiError";
import { useCursorPageState } from "@/hooks/useCursorPageState";
import { isTeamManager, isTeamOwner } from "@/lib/team";
import { teamService } from "@/services/teamService";
import type {
	StringIdCursor,
	TeamAuditEntryInfo,
	TeamInfo,
	TeamMemberInfo,
	TeamMemberRole,
	UserStatus,
} from "@/types/api";
import {
	TEAM_MANAGE_AUDIT_PAGE_SIZE,
	TEAM_MANAGE_MEMBER_PAGE_SIZE,
} from "./teamManageDetailState";

interface TeamManageMemberFilters {
	keyword?: string;
	role?: TeamMemberRole;
	status?: UserStatus;
}

interface UseTeamManageDataArgs {
	memberFilters: TeamManageMemberFilters;
	teamId: number;
	teamSummary: TeamInfo | null;
}

function cursorKey(prefix: string, cursor: StringIdCursor | null) {
	return cursor == null
		? `${prefix}:first`
		: `${prefix}:${cursor.value}:${cursor.id}`;
}

export function useTeamManageData({
	memberFilters,
	teamId,
	teamSummary,
}: UseTeamManageDataArgs) {
	const [auditEntries, setAuditEntries] = useState<TeamAuditEntryInfo[]>([]);
	const [auditLoading, setAuditLoading] = useState(false);
	const [auditTotal, setAuditTotal] = useState(0);
	const [detailLoading, setDetailLoading] = useState(false);
	const [memberLoading, setMemberLoading] = useState(false);
	const [memberTotal, setMemberTotal] = useState(0);
	const [members, setMembers] = useState<TeamMemberInfo[]>([]);
	const [managerCount, setManagerCount] = useState(0);
	const [ownerCount, setOwnerCount] = useState(0);
	const [teamDetail, setTeamDetail] = useState<TeamInfo | null>(null);
	const auditRequestIdRef = useRef(0);
	const auditLoadedKeyRef = useRef<string | null>(null);
	const detailRequestIdRef = useRef(0);
	const memberRequestIdRef = useRef(0);
	const memberLoadedKeyRef = useRef<string | null>(null);

	const memberKey = JSON.stringify([
		teamId,
		memberFilters.keyword ?? "",
		memberFilters.role ?? "",
		memberFilters.status ?? "",
	]);
	const auditKey = `team:${teamId}`;
	const memberPage = useCursorPageState<StringIdCursor>(memberKey);
	const auditPage = useCursorPageState<StringIdCursor>(auditKey);
	const memberCursor = memberPage.cursor;
	const auditCursor = auditPage.cursor;
	const setMemberNextCursor = memberPage.setNextCursor;
	const setAuditNextCursor = auditPage.setNextCursor;

	const displayTeam = teamDetail ?? teamSummary;
	const viewerRole = displayTeam?.my_role ?? null;
	const canManageTeam = isTeamManager(viewerRole);
	const canAssignOwner = isTeamOwner(viewerRole);
	const canArchiveTeam = isTeamOwner(viewerRole);
	const detailRequestStarted = detailRequestIdRef.current > 0;

	const loadTeamDetail = useCallback(async (nextTeamId: number) => {
		const requestId = ++detailRequestIdRef.current;
		setDetailLoading(true);
		try {
			const detail = await teamService.get(nextTeamId);
			if (requestId !== detailRequestIdRef.current) {
				return;
			}

			setTeamDetail(detail);
		} catch (error) {
			if (requestId !== detailRequestIdRef.current) {
				return;
			}

			setTeamDetail(null);
			handleApiError(error);
		} finally {
			if (requestId === detailRequestIdRef.current) {
				setDetailLoading(false);
			}
		}
	}, []);

	const loadMembers = useCallback(
		async (cursor: StringIdCursor | null, nextTeamId = teamId) => {
			const requestId = ++memberRequestIdRef.current;
			memberLoadedKeyRef.current = cursorKey(memberKey, cursor);
			setMemberLoading(true);
			try {
				const page = await teamService.listMembers(nextTeamId, {
					keyword: memberFilters.keyword,
					role: memberFilters.role,
					status: memberFilters.status,
					limit: TEAM_MANAGE_MEMBER_PAGE_SIZE,
					after_value: cursor?.value,
					after_id: cursor?.id,
				});
				if (requestId !== memberRequestIdRef.current) {
					return;
				}

				setMembers(page.items);
				setMemberTotal(page.total);
				setOwnerCount(page.owner_count);
				setManagerCount(page.manager_count);
				setMemberNextCursor(page.next_cursor ?? null, cursor);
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
		[
			memberFilters.keyword,
			memberFilters.role,
			memberFilters.status,
			memberKey,
			setMemberNextCursor,
			teamId,
		],
	);

	const loadAuditEntries = useCallback(
		async (cursor: StringIdCursor | null, nextTeamId = teamId) => {
			const requestId = ++auditRequestIdRef.current;
			auditLoadedKeyRef.current = cursorKey(auditKey, cursor);
			setAuditLoading(true);
			try {
				const page = await teamService.listAuditLogs(nextTeamId, {
					limit: TEAM_MANAGE_AUDIT_PAGE_SIZE,
					after_value: cursor?.value,
					after_id: cursor?.id,
				});
				if (requestId !== auditRequestIdRef.current) {
					return;
				}

				setAuditEntries(page.items);
				setAuditTotal(page.total);
				setAuditNextCursor(page.next_cursor ?? null, cursor);
			} catch (error) {
				if (requestId !== auditRequestIdRef.current) {
					return;
				}

				setAuditEntries([]);
				setAuditTotal(0);
				handleApiError(error);
			} finally {
				if (requestId === auditRequestIdRef.current) {
					setAuditLoading(false);
				}
			}
		},
		[auditKey, setAuditNextCursor, teamId],
	);

	const reloadMembers = useCallback(
		() => loadMembers(memberCursor),
		[loadMembers, memberCursor],
	);
	const resetMembers = useCallback(async () => {
		memberPage.reset();
		await loadMembers(null);
	}, [loadMembers, memberPage.reset]);
	const reloadAuditEntries = useCallback(
		() => loadAuditEntries(auditCursor),
		[auditCursor, loadAuditEntries],
	);

	useEffect(() => {
		void loadTeamDetail(teamId);
	}, [loadTeamDetail, teamId]);

	useEffect(() => {
		if (!canManageTeam) {
			auditRequestIdRef.current += 1;
			setAuditEntries([]);
			setAuditTotal(0);
			setAuditLoading(false);
			return;
		}
		if (auditLoadedKeyRef.current === cursorKey(auditKey, auditCursor)) {
			return;
		}
		void loadAuditEntries(auditCursor);
	}, [auditCursor, auditKey, canManageTeam, loadAuditEntries]);

	useEffect(() => {
		if (memberLoadedKeyRef.current === cursorKey(memberKey, memberCursor)) {
			return;
		}
		void loadMembers(memberCursor);
	}, [loadMembers, memberCursor, memberKey]);

	useEffect(
		() => () => {
			auditRequestIdRef.current += 1;
			detailRequestIdRef.current += 1;
			memberRequestIdRef.current += 1;
		},
		[],
	);

	useEffect(() => {
		if (
			memberLoading ||
			members.length > 0 ||
			memberTotal <= 0 ||
			memberPage.prevDisabled
		) {
			return;
		}
		memberPage.goPrevious();
	}, [memberLoading, memberPage, members.length, memberTotal]);

	return {
		auditCurrentPage: auditPage.currentPage,
		auditEntries,
		auditLoading,
		auditTotal,
		auditTotalPages: Math.max(
			1,
			Math.ceil(auditTotal / TEAM_MANAGE_AUDIT_PAGE_SIZE),
		),
		canArchiveTeam,
		canAssignOwner,
		canManageTeam,
		detailLoading,
		detailRequestStarted,
		displayTeam,
		goNextAuditPage: auditPage.goNext,
		goNextMemberPage: memberPage.goNext,
		goPreviousAuditPage: auditPage.goPrevious,
		goPreviousMemberPage: memberPage.goPrevious,
		loadAuditEntries: reloadAuditEntries,
		loadMembers: reloadMembers,
		loadTeamDetail,
		managerCount,
		memberCurrentPage: memberPage.currentPage,
		memberLoading,
		memberTotal,
		memberTotalPages: Math.max(
			1,
			Math.ceil(memberTotal / TEAM_MANAGE_MEMBER_PAGE_SIZE),
		),
		members,
		nextAuditPageDisabled: auditPage.nextDisabled,
		nextMemberPageDisabled: memberPage.nextDisabled,
		ownerCount,
		prevAuditPageDisabled: auditPage.prevDisabled,
		prevMemberPageDisabled: memberPage.prevDisabled,
		resetMembers,
		teamDetail,
		viewerRole,
	};
}
