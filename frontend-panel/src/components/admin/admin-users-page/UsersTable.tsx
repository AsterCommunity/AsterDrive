import { useTranslation } from "react-i18next";
import {
	ADMIN_INTERACTIVE_TABLE_ROW_CLASS,
	ADMIN_TABLE_BADGE_CELL_CLASS,
	ADMIN_TABLE_MONO_TEXT_CLASS,
	ADMIN_TABLE_STACKED_CELL_CLASS,
	ADMIN_TABLE_TEXT_CELL_CLASS,
	AdminSortableTableHead,
	AdminTableShell,
	AdminTable as Table,
	AdminTableBody as TableBody,
	AdminTableCell as TableCell,
	AdminTableHead as TableHead,
	AdminTableHeader as TableHeader,
	AdminTableRow as TableRow,
} from "@/components/common/AdminTable";
import { UserAvatarImage } from "@/components/common/UserAvatarImage";
import {
	getRoleBadgeClass,
	getStatusBadgeClass,
} from "@/components/common/userBadgeClasses";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Icon } from "@/components/ui/icon";
import { Progress } from "@/components/ui/progress";
import {
	Tooltip,
	TooltipContent,
	TooltipProvider,
	TooltipTrigger,
} from "@/components/ui/tooltip";
import { ADMIN_ICON_BUTTON_CLASS } from "@/lib/constants";
import { formatBytes } from "@/lib/format";
import type { SortOrder } from "@/lib/pagination";
import { getNormalizedDisplayName, getUserDisplayName } from "@/lib/user";
import type { AdminUserSortBy } from "@/types/adminSort";
import type { UserInfo } from "@/types/api";

interface UsersTableProps {
	deletingUserId: number | null;
	users: UserInfo[];
	sortBy: AdminUserSortBy;
	sortOrder: SortOrder;
	onDeleteUser: (userId: number) => void;
	onOpenUserDetail: (userId: number) => void;
	onSortChange: (sortBy: AdminUserSortBy, sortOrder: SortOrder) => void;
}

interface UsersTableHeaderProps {
	sortBy: AdminUserSortBy;
	sortOrder: SortOrder;
	onSortChange: (sortBy: AdminUserSortBy, sortOrder: SortOrder) => void;
}

interface UsersTableRowProps {
	deletingUserId: number | null;
	onDeleteUser: (userId: number) => void;
	onOpenUserDetail: (userId: number) => void;
	user: UserInfo;
}

function QuotaCell({ user }: { user: UserInfo }) {
	const { t } = useTranslation("admin");
	const quota = user.storage_quota ?? 0;
	const used = user.storage_used ?? 0;
	const pct = quota > 0 ? Math.min((used / quota) * 100, 100) : 0;

	return (
		<div className="flex w-full flex-col gap-1.5 text-left">
			<div className="flex items-center justify-between gap-3 text-xs">
				<span className="font-medium text-foreground">
					{formatBytes(used)}
					{quota > 0 ? ` / ${formatBytes(quota)}` : ` / ${t("core:unlimited")}`}
				</span>
			</div>
			{quota > 0 ? <Progress value={pct} className="h-1.5" /> : null}
		</div>
	);
}

export function UsersTableHeader({
	onSortChange,
	sortBy,
	sortOrder,
}: UsersTableHeaderProps) {
	const { t } = useTranslation("admin");

	return (
		<TableHeader>
			<TableRow>
				<AdminSortableTableHead
					className="w-16"
					sortKey="id"
					sortBy={sortBy}
					sortOrder={sortOrder}
					onSortChange={onSortChange}
				>
					{t("id")}
				</AdminSortableTableHead>
				<AdminSortableTableHead
					sortKey="username"
					sortBy={sortBy}
					sortOrder={sortOrder}
					onSortChange={onSortChange}
				>
					{t("core:username")}
				</AdminSortableTableHead>
				<AdminSortableTableHead
					sortKey="email"
					sortBy={sortBy}
					sortOrder={sortOrder}
					onSortChange={onSortChange}
				>
					{t("core:email")}
				</AdminSortableTableHead>
				<AdminSortableTableHead
					className="w-32"
					sortKey="role"
					sortBy={sortBy}
					sortOrder={sortOrder}
					onSortChange={onSortChange}
				>
					{t("role")}
				</AdminSortableTableHead>
				<AdminSortableTableHead
					className="w-32"
					sortKey="status"
					sortBy={sortBy}
					sortOrder={sortOrder}
					onSortChange={onSortChange}
				>
					{t("core:status")}
				</AdminSortableTableHead>
				<AdminSortableTableHead
					className="w-[220px]"
					sortKey="storage_used"
					sortBy={sortBy}
					sortOrder={sortOrder}
					onSortChange={onSortChange}
				>
					{t("storage")}
				</AdminSortableTableHead>
				<TableHead className="w-20">{t("core:actions")}</TableHead>
			</TableRow>
		</TableHeader>
	);
}

export function UsersTableRow({
	deletingUserId,
	onDeleteUser,
	onOpenUserDetail,
	user,
}: UsersTableRowProps) {
	const { t } = useTranslation("admin");
	const isDeleting = deletingUserId === user.id;
	const deleteLabel = isDeleting ? t("user_deleting") : t("delete_user");

	return (
		<TableRow
			key={user.id}
			className={ADMIN_INTERACTIVE_TABLE_ROW_CLASS}
			onClick={() => {
				if (!isDeleting) onOpenUserDetail(user.id);
			}}
			onKeyDown={(event) => {
				if (event.key === "Enter" || event.key === " ") {
					event.preventDefault();
					if (!isDeleting) onOpenUserDetail(user.id);
				}
			}}
			tabIndex={0}
		>
			<TableCell>
				<span className={ADMIN_TABLE_MONO_TEXT_CLASS}>{user.id}</span>
			</TableCell>
			<TableCell>
				<div className={ADMIN_TABLE_TEXT_CELL_CLASS}>
					<UserAvatarImage
						avatar={user.profile.avatar}
						name={getUserDisplayName(user)}
						alt=""
						size="sm"
						className="mr-3 size-7 rounded-lg text-[11px]"
					/>
					<div className={ADMIN_TABLE_STACKED_CELL_CLASS}>
						<div className="truncate font-medium text-foreground">
							{getUserDisplayName(user)}
						</div>
						{getNormalizedDisplayName(user.profile.display_name) &&
						getUserDisplayName(user) !== user.username ? (
							<div className="truncate text-xs text-muted-foreground">
								@{user.username}
							</div>
						) : null}
					</div>
				</div>
			</TableCell>
			<TableCell>
				<div className={ADMIN_TABLE_TEXT_CELL_CLASS}>
					<div className="truncate text-sm text-muted-foreground">
						{user.email}
					</div>
					<Badge variant="outline" className="mt-1 text-[11px]">
						{t(`standing_${user.email_standing}`)}
					</Badge>
				</div>
			</TableCell>
			<TableCell>
				<div className={ADMIN_TABLE_BADGE_CELL_CLASS}>
					<Badge variant="outline" className={getRoleBadgeClass(user.role)}>
						{user.role === "admin" ? "Admin" : "User"}
					</Badge>
				</div>
			</TableCell>
			<TableCell>
				<div className={ADMIN_TABLE_BADGE_CELL_CLASS}>
					<Badge variant="outline" className={getStatusBadgeClass(user.status)}>
						{user.status === "active"
							? t("core:active")
							: t("core:disabled_status")}
					</Badge>
				</div>
			</TableCell>
			<TableCell>
				<div className="w-full text-left">
					<QuotaCell user={user} />
				</div>
			</TableCell>
			<TableCell
				onClick={(event) => event.stopPropagation()}
				onKeyDown={(event) => event.stopPropagation()}
			>
				<div className="flex justify-end">
					<TooltipProvider>
						<Tooltip>
							<TooltipTrigger
								render={<span className="inline-flex size-8 shrink-0" />}
							>
								<Button
									variant="ghost"
									size="icon"
									className={`${ADMIN_ICON_BUTTON_CLASS} text-destructive`}
									onClick={() => onDeleteUser(user.id)}
									aria-label={deleteLabel}
									title={deleteLabel}
									disabled={user.id === 1 || isDeleting}
								>
									<Icon
										name={isDeleting ? "Spinner" : "Trash"}
										className={`size-3.5 ${isDeleting ? "animate-spin" : ""}`}
									/>
								</Button>
							</TooltipTrigger>
							{user.id === 1 ? (
								<TooltipContent>
									{t("initial_admin_delete_blocked")}
								</TooltipContent>
							) : null}
						</Tooltip>
					</TooltipProvider>
				</div>
			</TableCell>
		</TableRow>
	);
}

export function UsersTable({
	deletingUserId,
	onDeleteUser,
	onOpenUserDetail,
	onSortChange,
	sortBy,
	sortOrder,
	users,
}: UsersTableProps) {
	return (
		<AdminTableShell>
			<Table>
				<UsersTableHeader
					sortBy={sortBy}
					sortOrder={sortOrder}
					onSortChange={onSortChange}
				/>
				<TableBody>
					{users.map((user) => (
						<UsersTableRow
							key={user.id}
							deletingUserId={deletingUserId}
							onDeleteUser={onDeleteUser}
							onOpenUserDetail={onOpenUserDetail}
							user={user}
						/>
					))}
				</TableBody>
			</Table>
		</AdminTableShell>
	);
}
