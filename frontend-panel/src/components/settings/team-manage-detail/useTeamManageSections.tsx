import type { FormEvent } from "react";
import type {
	TeamAuditEntryInfo,
	TeamInfo,
	TeamMemberInfo,
	TeamMemberRole,
	UserStatus,
} from "@/types/api";
import {
	TeamManageAuditSection,
	TeamManageDangerSection,
	TeamManageMembersSection,
	TeamManageOverviewSection,
	TeamManageWebdavSection,
} from "./TeamManageSections";

interface UseTeamManageSectionsArgs {
	archiveConfirmValue: string;
	auditCurrentPage: number;
	auditEntries: TeamAuditEntryInfo[];
	auditLoading: boolean;
	auditTotal: number;
	auditTotalPages: number;
	canArchiveTeam: boolean;
	canAssignOwner: boolean;
	canManageTeam: boolean;
	currentUserId: number | null;
	detailLoading: boolean;
	displayTeam: TeamInfo | null;
	handleArchiveTeam: () => Promise<void>;
	handleRemoveMember: (memberUserId: number) => Promise<void>;
	handleUpdateMemberRole: (
		memberUserId: number,
		role: TeamMemberRole,
	) => void | Promise<void>;
	hasMemberFilters: boolean;
	managerCount: number;
	memberCurrentPage: number;
	memberIdentifier: string;
	memberLoading: boolean;
	memberRole: TeamMemberRole;
	memberRoleFilter: "__all__" | TeamMemberRole;
	memberStatusFilter: "__all__" | UserStatus;
	memberQuery: string;
	memberTotal: number;
	memberTotalPages: number;
	members: TeamMemberInfo[];
	mutating: boolean;
	nextAuditPageDisabled: boolean;
	nextMemberPageDisabled: boolean;
	onAddMember: (event: FormEvent<HTMLFormElement>) => void;
	onNextAuditPage: () => void;
	onNextMemberPage: () => void;
	onPreviousAuditPage: () => void;
	onPreviousMemberPage: () => void;
	onUpdateTeam: (event: FormEvent<HTMLFormElement>) => void;
	ownerCount: number;
	prevAuditPageDisabled: boolean;
	prevMemberPageDisabled: boolean;
	roleFilterOptions: ReadonlyArray<{
		label: string;
		value: "__all__" | TeamMemberRole;
	}>;
	roleLabel: (role: TeamMemberRole) => string;
	roleOptions: TeamMemberRole[];
	setArchiveConfirmValue: (value: string) => void;
	setMemberIdentifier: (value: string) => void;
	setMemberQuery: (value: string) => void;
	setMemberRole: (value: TeamMemberRole) => void;
	setMemberRoleFilter: (value: "__all__" | TeamMemberRole) => void;
	setMemberStatusFilter: (value: "__all__" | UserStatus) => void;
	setTeamDescription: (description: string) => void;
	setTeamName: (name: string) => void;
	statusFilterOptions: ReadonlyArray<{
		label: string;
		value: "__all__" | UserStatus;
	}>;
	teamDescription: string;
	teamId: number;
	teamName: string;
	viewerRole: TeamMemberRole | null;
	webdavPrefix: string;
}

export function buildTeamManageSections({
	archiveConfirmValue,
	auditCurrentPage,
	auditEntries,
	auditLoading,
	auditTotal,
	auditTotalPages,
	canArchiveTeam,
	canAssignOwner,
	canManageTeam,
	currentUserId,
	detailLoading,
	displayTeam,
	handleArchiveTeam,
	handleRemoveMember,
	handleUpdateMemberRole,
	hasMemberFilters,
	managerCount,
	memberCurrentPage,
	memberIdentifier,
	memberLoading,
	memberQuery,
	memberRole,
	memberRoleFilter,
	memberStatusFilter,
	memberTotal,
	memberTotalPages,
	members,
	mutating,
	nextAuditPageDisabled,
	nextMemberPageDisabled,
	onAddMember,
	onNextAuditPage,
	onNextMemberPage,
	onPreviousAuditPage,
	onPreviousMemberPage,
	onUpdateTeam,
	ownerCount,
	prevAuditPageDisabled,
	prevMemberPageDisabled,
	roleFilterOptions,
	roleLabel,
	roleOptions,
	setArchiveConfirmValue,
	setMemberIdentifier,
	setMemberQuery,
	setMemberRole,
	setMemberRoleFilter,
	setMemberStatusFilter,
	setTeamDescription,
	setTeamName,
	statusFilterOptions,
	teamDescription,
	teamId,
	teamName,
	viewerRole,
	webdavPrefix,
}: UseTeamManageSectionsArgs) {
	const overviewSection = (
		<TeamManageOverviewSection
			canManageTeam={canManageTeam}
			detailLoading={detailLoading}
			mutating={mutating}
			onDescriptionChange={setTeamDescription}
			onSubmit={(event) => void onUpdateTeam(event)}
			onTeamNameChange={setTeamName}
			team={displayTeam}
			teamDescription={teamDescription}
			teamName={teamName}
		/>
	);
	const membersSection = (
		<TeamManageMembersSection
			canAssignOwner={canAssignOwner}
			canManageTeam={canManageTeam}
			currentUserId={currentUserId}
			hasMemberFilters={hasMemberFilters}
			managerCount={managerCount}
			memberCurrentPage={memberCurrentPage}
			memberIdentifier={memberIdentifier}
			memberLoading={memberLoading}
			memberQuery={memberQuery}
			memberRole={memberRole}
			memberRoleFilter={memberRoleFilter}
			memberStatusFilter={memberStatusFilter}
			memberTotal={memberTotal}
			memberTotalPages={memberTotalPages}
			members={members}
			mutating={mutating}
			nextMemberPageDisabled={nextMemberPageDisabled}
			onAddMember={(event) => void onAddMember(event)}
			onNextMemberPage={onNextMemberPage}
			onPreviousMemberPage={onPreviousMemberPage}
			onRemoveMember={handleRemoveMember}
			onUpdateMemberRole={handleUpdateMemberRole}
			ownerCount={ownerCount}
			prevMemberPageDisabled={prevMemberPageDisabled}
			roleFilterOptions={roleFilterOptions}
			roleLabel={roleLabel}
			roleOptions={roleOptions}
			setMemberIdentifier={setMemberIdentifier}
			setMemberQuery={setMemberQuery}
			setMemberRole={setMemberRole}
			setMemberRoleFilter={setMemberRoleFilter}
			setMemberStatusFilter={setMemberStatusFilter}
			statusFilterOptions={statusFilterOptions}
			team={displayTeam}
			viewerRole={viewerRole}
		/>
	);
	const auditSection = canManageTeam ? (
		<TeamManageAuditSection
			teamId={teamId}
			auditCurrentPage={auditCurrentPage}
			auditEntries={auditEntries}
			auditLoading={auditLoading}
			auditTotal={auditTotal}
			auditTotalPages={auditTotalPages}
			nextAuditPageDisabled={nextAuditPageDisabled}
			onNextAuditPage={onNextAuditPage}
			onPreviousAuditPage={onPreviousAuditPage}
			prevAuditPageDisabled={prevAuditPageDisabled}
			roleLabel={roleLabel}
		/>
	) : null;
	const dangerSection = canArchiveTeam ? (
		<TeamManageDangerSection
			archiveConfirmValue={archiveConfirmValue}
			managerCount={managerCount}
			mutating={mutating}
			ownerCount={ownerCount}
			setArchiveConfirmValue={setArchiveConfirmValue}
			team={displayTeam}
			onArchive={handleArchiveTeam}
		/>
	) : null;
	const webdavSection = (
		<TeamManageWebdavSection
			key={teamId}
			canManageTeam={canManageTeam}
			currentUserId={currentUserId}
			teamId={teamId}
			webdavPrefix={webdavPrefix}
		/>
	);

	return {
		auditSection,
		dangerSection,
		membersSection,
		overviewSection,
		webdavSection,
	};
}
