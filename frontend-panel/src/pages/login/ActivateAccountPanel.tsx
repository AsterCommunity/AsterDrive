import { useState } from "react";
import { useTranslation } from "react-i18next";
import { useNavigate } from "react-router-dom";
import { toast } from "sonner";
import { Button } from "@/components/ui/button";
import { Icon } from "@/components/ui/icon";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { handleApiError } from "@/hooks/useApiError";
import { usePageTitle } from "@/hooks/usePageTitle";
import {
	isLinkExpiredAuthError,
	isLinkInvalidAuthError,
} from "@/lib/authErrors";
import { ACCESS_REVIEW_PATH, PASSWORD_CHANGE_PATH } from "@/lib/sessionStatus";
import { existingPasswordSchema } from "@/lib/validation";
import { authService } from "@/services/authService";
import { useAuthStore } from "@/stores/authStore";
import { LoginHeader } from "./LoginHeader";

type ActivationStatus = "form" | "missing" | "invalid";

/**
 * The page an activation mail links to. The mailed link carries its secret in
 * the URL fragment; the account's password proves the owner, activates the
 * account and signs it in.
 */
export function ActivateAccountPanel({ token }: { token: string }) {
	const { t } = useTranslation(["login", "core"]);
	const navigate = useNavigate();
	const syncSession = useAuthStore((state) => state.syncSession);
	const refreshUser = useAuthStore((state) => state.refreshUser);
	const [status, setStatus] = useState<ActivationStatus>(
		token.length > 0 ? "form" : "missing",
	);
	const [password, setPassword] = useState("");
	const [showPassword, setShowPassword] = useState(false);
	const [passwordError, setPasswordError] = useState("");
	const [submitting, setSubmitting] = useState(false);

	usePageTitle(t("activate_account_title"));

	const title =
		status === "missing"
			? t("activate_account_missing_title")
			: status === "invalid"
				? t("activate_account_invalid_title")
				: t("activate_account_title");
	const description =
		status === "missing"
			? t("activate_account_missing_desc")
			: status === "invalid"
				? t("activate_account_invalid_desc")
				: t("activate_account_desc");

	const handleSubmit = async (event: React.FormEvent) => {
		event.preventDefault();
		if (status !== "form" || submitting) {
			return;
		}
		const validation = existingPasswordSchema.safeParse(password);
		if (!validation.success) {
			setPasswordError(validation.error.issues[0]?.message ?? "");
			return;
		}
		try {
			setSubmitting(true);
			const result = await authService.activateAccount(token, password);
			if (result.status === "mfa_required") {
				const params = new URLSearchParams({
					expires_in: String(result.expiresIn),
					flow: result.flowToken,
					methods: result.methods.join(","),
					mfa: "required",
					return_path: "/",
				});
				navigate(
					{ pathname: "/login", search: `?${params.toString()}` },
					{ replace: true },
				);
				return;
			}
			syncSession(result.expiresIn);
			await refreshUser();
			if (result.status === "access_review_required") {
				navigate(ACCESS_REVIEW_PATH, { replace: true });
				return;
			}
			if (result.status === "password_change_required") {
				navigate(PASSWORD_CHANGE_PATH, { replace: true });
				return;
			}
			toast.success(t("activate_account_success"));
			navigate("/", { replace: true });
		} catch (error) {
			if (isLinkInvalidAuthError(error) || isLinkExpiredAuthError(error)) {
				setStatus("invalid");
				return;
			}
			handleApiError(error);
		} finally {
			setSubmitting(false);
		}
	};

	return (
		<>
			<LoginHeader title={title} description={description} />
			{status === "form" ? (
				<form onSubmit={handleSubmit} className="space-y-4">
					<div className="space-y-1.5">
						<Label htmlFor="activate-account-password" className="text-sm">
							{t("core:password")}
						</Label>
						<div className="relative">
							<Input
								id="activate-account-password"
								type={showPassword ? "text" : "password"}
								value={password}
								onChange={(event) => {
									const value = event.target.value;
									setPassword(value);
									if (passwordError) {
										const validation = existingPasswordSchema.safeParse(value);
										setPasswordError(
											validation.success
												? ""
												: (validation.error.issues[0]?.message ?? ""),
										);
									}
								}}
								autoComplete="current-password"
								autoFocus
								aria-invalid={!!passwordError}
								aria-describedby={
									passwordError ? "activate-account-password-error" : undefined
								}
								className="pr-10"
							/>
							<button
								type="button"
								className="absolute right-3 top-1/2 -translate-y-1/2 text-muted-foreground transition-colors hover:text-foreground"
								onClick={() => setShowPassword((value) => !value)}
								tabIndex={-1}
								aria-label={
									showPassword
										? t("core:hide_password")
										: t("core:show_password")
								}
							>
								{showPassword ? (
									<Icon name="EyeSlash" className="size-4" />
								) : (
									<Icon name="Eye" className="size-4" />
								)}
							</button>
						</div>
						{passwordError ? (
							<p
								id="activate-account-password-error"
								className="text-xs text-destructive"
							>
								{passwordError}
							</p>
						) : null}
					</div>
					<Button
						type="submit"
						className="h-10 w-full"
						disabled={submitting || password.length === 0}
					>
						{submitting ? (
							<Icon name="Spinner" className="mr-2 size-4 animate-spin" />
						) : null}
						{submitting
							? t("activate_account_submitting")
							: t("activate_account_submit")}
					</Button>
				</form>
			) : (
				<div className="space-y-3">
					<Button
						type="button"
						variant="outline"
						className="h-10 w-full"
						onClick={() => navigate("/login", { replace: true })}
					>
						{t("back_to_sign_in")}
					</Button>
				</div>
			)}
		</>
	);
}
