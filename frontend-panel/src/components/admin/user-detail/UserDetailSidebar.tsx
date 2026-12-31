import { useTranslation } from "react-i18next";
import { UserAvatarImage } from "@/components/common/UserAvatarImage";
import {
	getRoleBadgeClass,
	getStatusBadgeClass,
} from "@/components/common/userBadgeClasses";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Icon } from "@/components/ui/icon";
import { Progress } from "@/components/ui/progress";
import { formatBytes, formatDateAbsolute } from "@/lib/format";
import { getNormalizedDisplayName, getUserDisplayName } from "@/lib/user";
import type { UserInfo } from "@/types/api";

interface UserDetailSidebarProps {
	onViewWorkspace?: () => void;
	quota: number;
	usagePercentage: number;
	used: number;
	user: UserInfo;
}

export function UserDetailSidebar({
	onViewWorkspace,
	quota,
	usagePercentage,
	used,
	user,
}: UserDetailSidebarProps) {
	const { t } = useTranslation(["admin", "core"]);
	const displayName = getUserDisplayName(user);
	const showUsernameSecondary =
		getNormalizedDisplayName(user.profile.display_name) !== null &&
		displayName !== user.username;

	return (
		<aside className="animate-in fade-in slide-in-from-top-1 duration-200 fill-mode-backwards motion-reduce:animate-none rounded-xl bg-muted/30 p-4 lg:sticky lg:top-6 lg:self-start">
			<div className="space-y-5">
				<div className="flex flex-col gap-y-3 max-lg:flex-row max-lg:items-start max-lg:gap-3">
					<UserAvatarImage
						avatar={user.profile.avatar}
						name={displayName}
						size="xl"
						className="aspect-square w-full max-w-[220px] max-lg:size-20 max-lg:max-w-none max-lg:rounded-xl max-lg:text-2xl"
					/>
					<div className="space-y-3 max-lg:min-w-0 max-lg:flex-1">
						<div className="space-y-1">
							<h3 className="text-lg font-semibold text-foreground">
								{displayName}
							</h3>
							{showUsernameSecondary ? (
								<p className="text-sm text-muted-foreground">
									@{user.username}
								</p>
							) : null}
							<p className="text-sm text-muted-foreground max-lg:break-all">
								{user.email}
							</p>
						</div>
						<div className="flex flex-wrap gap-2">
							<Badge variant="outline" className={getRoleBadgeClass(user.role)}>
								{user.role === "admin" ? "Admin" : "User"}
							</Badge>
							<Badge
								variant="outline"
								className={getStatusBadgeClass(user.status)}
							>
								{user.status === "active"
									? t("core:active")
									: t("core:disabled_status")}
							</Badge>
							<Badge variant="outline">
								{t(`standing_${user.email_standing}`)}
							</Badge>
						</div>
					</div>
				</div>

				<div className="grid gap-y-3 max-lg:grid-cols-2 max-lg:gap-3">
					<div className="space-y-3 border-t pt-5 max-lg:space-y-2">
						<div className="space-y-1">
							<p className="text-xs uppercase tracking-wide text-muted-foreground">
								ID
							</p>
							<p className="font-mono text-sm text-foreground">{user.id}</p>
						</div>
						<div className="space-y-1">
							<p className="text-xs uppercase tracking-wide text-muted-foreground">
								{t("core:created_at")}
							</p>
							<p className="text-sm text-foreground">
								{formatDateAbsolute(user.created_at)}
							</p>
						</div>
						{user.email_verified_at ? (
							<div className="space-y-1">
								<p className="text-xs uppercase tracking-wide text-muted-foreground">
									{t("email_verified_at")}
								</p>
								<p className="text-sm text-foreground">
									{formatDateAbsolute(user.email_verified_at)}
								</p>
							</div>
						) : null}
					</div>

					<div className="space-y-3 border-t pt-5 max-lg:space-y-2">
						<div>
							<p className="text-sm font-medium text-foreground">
								{t("storage")}
							</p>
							<p className="text-xs text-muted-foreground">
								{formatBytes(used)}
								{quota > 0
									? ` / ${formatBytes(quota)}`
									: ` / ${t("core:unlimited")}`}
							</p>
						</div>
						{quota > 0 ? (
							<Progress value={usagePercentage} className="h-2" />
						) : null}
					</div>
				</div>
				{onViewWorkspace ? (
					<div className="border-t pt-4">
						<Button
							variant="outline"
							className="w-full justify-start"
							onClick={onViewWorkspace}
						>
							<Icon name="Folder" className="mr-2 size-4" />
							{t("content_view_workspace")}
							<Icon
								name="ArrowSquareOut"
								className="ml-auto size-3.5 shrink-0 text-muted-foreground"
								aria-hidden="true"
							/>
						</Button>
					</div>
				) : null}
			</div>
		</aside>
	);
}
