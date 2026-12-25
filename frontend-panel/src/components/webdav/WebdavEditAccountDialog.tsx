import { useMemo } from "react";
import { Button } from "@/components/ui/button";
import {
	Dialog,
	DialogContent,
	DialogDescription,
	DialogFooter,
	DialogHeader,
	DialogTitle,
} from "@/components/ui/dialog";
import { DialogLifecycle } from "@/components/ui/dialog-lifecycle";
import { Icon } from "@/components/ui/icon";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import {
	Select,
	SelectContent,
	SelectItem,
	SelectTrigger,
	SelectValue,
} from "@/components/ui/select";
import { Switch } from "@/components/ui/switch";
import type {
	UpdateWebdavAccountRequest,
	WebdavAccessMode,
	WebdavAccountInfo,
} from "@/types/api";

interface WebdavEditAccountDialogProps {
	account: WebdavAccountInfo | null;
	accessMode: WebdavAccessMode;
	accessModeLabel: string;
	accessModeOptions: ReadonlyArray<{
		label: string;
		value: WebdavAccessMode;
	}>;
	activeHint: string;
	activeLabel: string;
	cancelLabel: string;
	description: string;
	isActive: boolean;
	loadingLabel: string;
	noFoldersLabel: string;
	onAccessModeChange: (accessMode: WebdavAccessMode) => void;
	onActiveChange: (isActive: boolean) => void;
	onOpenChange: (open: boolean) => void;
	onRootFolderChange: (folderId: number | undefined) => void;
	onSave: (changes: UpdateWebdavAccountRequest) => void;
	open: boolean;
	rootFolderId: number | undefined;
	rootFolderLabel: string;
	rootFolderOptions: ReadonlyArray<{ label: string; value: string }>;
	saveLabel: string;
	saving: boolean;
	title: string;
	usernameHint: string;
	usernameLabel: string;
}

export function buildEditRootFolderOptions(
	rootFolderOptions: ReadonlyArray<{ label: string; value: string }>,
	account: WebdavAccountInfo,
): ReadonlyArray<{ label: string; value: string }> {
	if (account.root_folder_id == null) {
		return rootFolderOptions;
	}
	const currentValue = String(account.root_folder_id);
	if (rootFolderOptions.some((option) => option.value === currentValue)) {
		return rootFolderOptions;
	}
	const fallbackOption = {
		label: account.root_folder_path ?? `#${account.root_folder_id}`,
		value: currentValue,
	};
	if (rootFolderOptions.length === 0) {
		return [fallbackOption];
	}
	return [rootFolderOptions[0], fallbackOption, ...rootFolderOptions.slice(1)];
}

export function WebdavEditAccountDialog(props: WebdavEditAccountDialogProps) {
	return (
		<DialogLifecycle
			open={props.open && props.account != null}
			target={props.account}
			identity={props.account?.id}
			onOpenChange={props.onOpenChange}
		>
			{({ target, active, onOpenChange }) =>
				target ? (
					<WebdavEditAccountDialogContent
						{...props}
						account={target}
						open={active}
						onOpenChange={onOpenChange}
					/>
				) : null
			}
		</DialogLifecycle>
	);
}

interface WebdavEditAccountDialogContentProps
	extends Omit<WebdavEditAccountDialogProps, "account"> {
	account: WebdavAccountInfo;
}

function WebdavEditAccountDialogContent({
	account,
	accessMode,
	accessModeLabel,
	accessModeOptions,
	activeHint,
	activeLabel,
	cancelLabel,
	description,
	isActive,
	loadingLabel,
	noFoldersLabel,
	onAccessModeChange,
	onActiveChange,
	onOpenChange,
	onRootFolderChange,
	onSave,
	open,
	rootFolderId,
	rootFolderLabel,
	rootFolderOptions,
	saveLabel,
	saving,
	title,
	usernameHint,
	usernameLabel,
}: WebdavEditAccountDialogContentProps) {
	const mergedRootFolderOptions = useMemo(
		() => buildEditRootFolderOptions(rootFolderOptions, account),
		[rootFolderOptions, account],
	);
	// Compare with the opening snapshot so a concurrent edit to the other field survives.
	const changes: UpdateWebdavAccountRequest = {};
	if ((rootFolderId ?? null) !== (account.root_folder_id ?? null)) {
		changes.root_folder_id = rootFolderId ?? null;
	}
	if (accessMode !== account.access_mode) {
		changes.access_mode = accessMode;
	}
	if (isActive !== account.is_active) {
		changes.is_active = isActive;
	}

	return (
		<Dialog open={open} onOpenChange={onOpenChange}>
			<DialogContent className="max-w-md">
				<DialogHeader>
					<DialogTitle>{title}</DialogTitle>
					<DialogDescription>{description}</DialogDescription>
				</DialogHeader>
				<div className="space-y-4 py-2">
					<div className="space-y-1.5">
						<Label htmlFor="webdav-edit-username">{usernameLabel}</Label>
						<Input
							id="webdav-edit-username"
							value={account.username}
							readOnly
							disabled
							className="font-mono"
						/>
						<p className="text-xs text-muted-foreground">{usernameHint}</p>
					</div>
					<div className="space-y-1.5">
						<Label htmlFor="webdav-edit-access-mode">{accessModeLabel}</Label>
						<Select
							items={accessModeOptions}
							value={accessMode}
							disabled={saving}
							onValueChange={(value) =>
								onAccessModeChange(value as WebdavAccessMode)
							}
						>
							<SelectTrigger id="webdav-edit-access-mode">
								<SelectValue />
							</SelectTrigger>
							<SelectContent>
								{accessModeOptions.map((option) => (
									<SelectItem key={option.value} value={option.value}>
										{option.label}
									</SelectItem>
								))}
							</SelectContent>
						</Select>
					</div>
					<div className="space-y-1.5">
						<Label htmlFor="webdav-edit-root-folder">{rootFolderLabel}</Label>
						<Select
							items={mergedRootFolderOptions}
							value={rootFolderId != null ? String(rootFolderId) : "__all__"}
							disabled={saving}
							onValueChange={(value) =>
								onRootFolderChange(
									value === "__all__" ? undefined : Number(value),
								)
							}
						>
							<SelectTrigger id="webdav-edit-root-folder">
								<SelectValue />
							</SelectTrigger>
							<SelectContent>
								{mergedRootFolderOptions.map((option) => (
									<SelectItem key={option.value} value={option.value}>
										{option.label}
									</SelectItem>
								))}
							</SelectContent>
						</Select>
						{mergedRootFolderOptions.length === 1 ? (
							<p className="text-xs text-muted-foreground">{noFoldersLabel}</p>
						) : null}
					</div>
					<div className="space-y-1.5">
						<div className="flex items-center gap-2">
							<Switch
								id="webdav-edit-active"
								checked={isActive}
								disabled={saving}
								onCheckedChange={onActiveChange}
							/>
							<Label htmlFor="webdav-edit-active">{activeLabel}</Label>
						</div>
						<p className="text-xs text-muted-foreground">{activeHint}</p>
					</div>
				</div>
				<DialogFooter>
					<Button
						type="button"
						variant="outline"
						onClick={() => onOpenChange(false)}
						disabled={saving}
					>
						{cancelLabel}
					</Button>
					<Button
						type="button"
						onClick={() => onSave(changes)}
						disabled={saving || Object.keys(changes).length === 0}
					>
						<Icon name={saving ? "Spinner" : "Check"} className="size-4" />
						{saving ? loadingLabel : saveLabel}
					</Button>
				</DialogFooter>
			</DialogContent>
		</Dialog>
	);
}
