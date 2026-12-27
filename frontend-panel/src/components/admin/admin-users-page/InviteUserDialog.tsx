import type { FormEvent } from "react";
import { useTranslation } from "react-i18next";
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
import { ADMIN_CONTROL_HEIGHT_CLASS } from "@/lib/constants";
import type {
	AdminUserInvitationInfo,
	CreateUserInvitationRequest,
} from "@/types/api";

interface InviteUserDialogProps {
	createdInvitation: AdminUserInvitationInfo | null;
	errors: Partial<CreateUserInvitationRequest>;
	form: CreateUserInvitationRequest;
	inviting: boolean;
	open: boolean;
	onFieldChange: (
		key: keyof CreateUserInvitationRequest,
		value: string,
	) => void;
	onFieldValidate: (
		field: keyof CreateUserInvitationRequest,
		value: string,
	) => void;
	onOpenChange: (open: boolean) => void;
	onSubmit: (event: FormEvent<HTMLFormElement>) => void;
}

export function InviteUserDialog(props: InviteUserDialogProps) {
	return (
		<DialogLifecycle
			open={props.open}
			target={props}
			onOpenChange={props.onOpenChange}
		>
			{({ target, active, onOpenChange }) => (
				<InviteUserDialogContent
					{...target}
					open={active}
					onOpenChange={onOpenChange}
				/>
			)}
		</DialogLifecycle>
	);
}

function InviteUserDialogContent({
	createdInvitation,
	errors,
	form,
	inviting,
	open,
	onFieldChange,
	onFieldValidate,
	onOpenChange,
	onSubmit,
}: InviteUserDialogProps) {
	const { t } = useTranslation(["admin", "core"]);
	const emailErrorId = "invite-user-email-error";
	const handleOpenChange = (nextOpen: boolean) => {
		if (inviting && !nextOpen) {
			return;
		}
		onOpenChange(nextOpen);
	};

	return (
		<Dialog open={open} onOpenChange={handleOpenChange}>
			<DialogContent keepMounted className="sm:max-w-md">
				<form onSubmit={onSubmit} autoComplete="off" className="space-y-4">
					<DialogHeader>
						<DialogTitle>{t("invite_user")}</DialogTitle>
						<DialogDescription>{t("invite_user_desc")}</DialogDescription>
					</DialogHeader>
					<div className="space-y-2">
						<Label htmlFor="invite-user-email">{t("core:email")}</Label>
						<Input
							id="invite-user-email"
							name="admin-invite-user-email"
							type="email"
							value={form.email}
							onChange={(event) => {
								const value = event.target.value;
								onFieldChange("email", value);
								onFieldValidate("email", value.trim());
							}}
							autoComplete="off"
							required
							className={ADMIN_CONTROL_HEIGHT_CLASS}
							aria-invalid={!!errors.email}
							aria-describedby={errors.email ? emailErrorId : undefined}
						/>
						{errors.email ? (
							<p id={emailErrorId} className="text-xs text-destructive">
								{errors.email}
							</p>
						) : null}
					</div>
					{createdInvitation ? (
						<div className="space-y-1 rounded-lg bg-muted/30 p-3">
							<p className="text-sm font-medium">{t("invitation_created")}</p>
							<p className="text-xs text-muted-foreground">
								{createdInvitation.mail_queued
									? t("invitation_email_sent", {
											email: createdInvitation.email ?? "",
										})
									: t("invitation_email_not_sent")}
							</p>
						</div>
					) : null}
					<DialogFooter>
						<Button
							type="button"
							variant="outline"
							onClick={() => handleOpenChange(false)}
							disabled={inviting}
						>
							{t("core:cancel")}
						</Button>
						<Button type="submit" disabled={inviting}>
							{inviting ? (
								<Icon name="Spinner" className="mr-1 size-4 animate-spin" />
							) : (
								<Icon name="EnvelopeSimple" className="mr-1 size-4" />
							)}
							{t("send_invitation")}
						</Button>
					</DialogFooter>
				</form>
			</DialogContent>
		</Dialog>
	);
}
