import type { ZodType } from "zod/v4";
import { Button } from "@/components/ui/button";
import { Icon } from "@/components/ui/icon";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { AnimateHeight } from "./authAnimations";

type Translate = (key: string) => string;

interface ExternalAuthRecoveryPanelProps {
	email: string;
	emailError: string;
	emailSchema: ZodType;
	sent: boolean;
	submittingEmail: boolean;
	t: Translate;
	onBack: () => void;
	onEmailChange: (value: string, error: string) => void;
}

export function ExternalAuthRecoveryPanel({
	email,
	emailError,
	emailSchema,
	sent,
	submittingEmail,
	t,
	onBack,
	onEmailChange,
}: ExternalAuthRecoveryPanelProps) {
	return (
		<div className="space-y-4">
			<div className="flex items-start gap-3">
				<div className="rounded-xl bg-primary/10 p-2 text-primary">
					<Icon name={sent ? "Check" : "Link"} className="size-5" />
				</div>
				<div className="space-y-1">
					<p className="text-sm font-medium">
						{sent
							? t("external_auth_email_verification_sent_title")
							: t("external_auth_email_verification_panel_title")}
					</p>
					<p className="text-sm text-muted-foreground">
						{sent
							? t("external_auth_email_verification_sent_hint")
							: t("external_auth_email_verification_hint")}
					</p>
					{sent && email ? (
						<p className="text-xs text-muted-foreground">
							{t("core:email")}: {email}
						</p>
					) : null}
				</div>
			</div>

			<AnimateHeight show={!sent}>
				<div className="space-y-4">
					<div className="space-y-1.5">
						<Label htmlFor="external-auth-recovery-email" className="text-sm">
							{t("core:email")}
						</Label>
						<Input
							id="external-auth-recovery-email"
							placeholder="you@example.com"
							value={email}
							onChange={(event) => {
								const nextValue = event.target.value;
								const result = emailSchema.safeParse(nextValue);
								onEmailChange(
									nextValue,
									result.success ? "" : (result.error.issues[0]?.message ?? ""),
								);
							}}
							autoFocus
							autoComplete="email"
							aria-invalid={!!emailError}
							aria-describedby={
								emailError ? "external-auth-email-error" : undefined
							}
							className="h-10"
						/>
						{emailError ? (
							<p
								id="external-auth-email-error"
								className="text-xs text-destructive"
							>
								{emailError}
							</p>
						) : null}
					</div>

					<Button
						type="submit"
						className="h-10 w-full"
						disabled={
							submittingEmail || email.trim().length === 0 || !!emailError
						}
					>
						{submittingEmail ? (
							<Icon name="Spinner" className="mr-2 size-4 animate-spin" />
						) : (
							<Icon name="EnvelopeSimple" className="mr-2 size-4" />
						)}
						{submittingEmail
							? t("external_auth_email_verification_sending")
							: t("external_auth_email_verification_send")}
					</Button>
				</div>
			</AnimateHeight>

			<Button
				type="button"
				variant="outline"
				className="h-10 w-full"
				onClick={onBack}
			>
				<Icon name="ArrowLeft" className="mr-2 size-4" />
				{t("back_to_sign_in")}
			</Button>
		</div>
	);
}
