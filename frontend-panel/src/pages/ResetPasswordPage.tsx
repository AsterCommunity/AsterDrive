import { useMemo, useState } from "react";
import { useTranslation } from "react-i18next";
import { useLocation, useNavigate } from "react-router-dom";
import { toast } from "sonner";
import { AuthPageShell } from "@/components/auth/AuthPageShell";
import { Button } from "@/components/ui/button";
import { Icon } from "@/components/ui/icon";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { handleApiError } from "@/hooks/useApiError";
import { usePageTitle } from "@/hooks/usePageTitle";
import {
	isAccessReviewNotDueError,
	isLinkExpiredAuthError,
	isLinkInvalidAuthError,
	isPasswordChangeRequiredError,
	isTokenAuthError,
} from "@/lib/authErrors";
import { readLinkToken } from "@/lib/linkToken";
import { passwordSchema } from "@/lib/validation";
import { authService } from "@/services/authService";
import { useAuthStore } from "@/stores/authStore";

type ResetStatus =
	| "form"
	| "missing"
	| "invalid"
	| "expired"
	| "review"
	| "review-expired";

export default function ResetPasswordPage() {
	const { t } = useTranslation(["auth", "core"]);
	const { hash, search } = useLocation();
	const navigate = useNavigate();
	const refreshUser = useAuthStore((state) => state.refreshUser);
	const syncSession = useAuthStore((state) => state.syncSession);
	const token = useMemo(() => readLinkToken(hash), [hash]);
	const reviewRequired = useMemo(
		() => new URLSearchParams(search).get("review") === "required",
		[search],
	);
	const [password, setPassword] = useState("");
	const [showPassword, setShowPassword] = useState(false);
	const [submitting, setSubmitting] = useState(false);
	const [finishingReview, setFinishingReview] = useState(false);
	const [passwordError, setPasswordError] = useState("");
	const [status, setStatus] = useState<ResetStatus>(() => {
		if (reviewRequired && !token) return "review";
		return token ? "form" : "missing";
	});

	usePageTitle(
		status === "review"
			? t("reset_password_review_title")
			: status === "review-expired"
				? t("reset_password_review_expired_title")
				: t("reset_password_title"),
	);

	const title =
		status === "missing"
			? t("reset_password_missing_token_title")
			: status === "invalid"
				? t("reset_password_invalid_title")
				: status === "expired"
					? t("reset_password_expired_title")
					: status === "review"
						? t("reset_password_review_title")
						: status === "review-expired"
							? t("reset_password_review_expired_title")
							: t("reset_password_title");

	const description =
		status === "missing"
			? t("reset_password_missing_token_desc")
			: status === "invalid"
				? t("reset_password_invalid_desc")
				: status === "expired"
					? t("reset_password_expired_desc")
					: status === "review"
						? t("reset_password_review_desc")
						: status === "review-expired"
							? t("reset_password_review_expired_desc")
							: t("auth:reset_password_desc");

	const completeSignIn = async (mustChangePassword: boolean) => {
		await refreshUser();
		navigate(mustChangePassword ? "/force-password-change" : "/", {
			replace: true,
		});
	};

	const handleSubmit = async (event: React.FormEvent) => {
		event.preventDefault();
		if (status !== "form") {
			return;
		}

		const result = passwordSchema.safeParse(password);
		if (!result.success) {
			setPasswordError(result.error.issues[0]?.message ?? "");
			return;
		}

		try {
			setSubmitting(true);
			const result = await authService.confirmPasswordReset({
				token,
				new_password: password,
			});
			if (result.status === "mfa_required") {
				const params = new URLSearchParams({
					expires_in: String(result.expiresIn),
					flow: result.flowToken,
					methods: result.methods.join(","),
					mfa: "required",
					return_path: "/reset-password?review=required",
				});
				navigate(
					{ pathname: "/login", search: `?${params.toString()}` },
					{ replace: true },
				);
				return;
			}
			if (result.status === "authenticated") {
				syncSession(result.expiresIn);
				await refreshUser();
				toast.success(t("reset_password_success_signed_in"));
				navigate("/", { replace: true });
				return;
			}
			if (result.status === "password_change_required") {
				syncSession(result.expiresIn);
				await completeSignIn(true);
				return;
			}
			syncSession(result.expiresIn);
			await refreshUser();
			setStatus("review");
		} catch (error) {
			if (isLinkInvalidAuthError(error)) {
				setStatus("invalid");
				return;
			}
			if (isLinkExpiredAuthError(error)) {
				setStatus("expired");
				return;
			}
			if (isTokenAuthError(error)) {
				setStatus("review-expired");
				return;
			}
			handleApiError(error);
		} finally {
			setSubmitting(false);
		}
	};

	const handleFinishAccessReview = async () => {
		if (status !== "review" || finishingReview) {
			return;
		}
		try {
			setFinishingReview(true);
			const session = await authService.finishAccessReview();
			syncSession(session.expiresIn);
			const user = await authService.me();
			await completeSignIn(user.must_change_password);
			toast.success(t("reset_password_review_success"));
		} catch (error) {
			if (isAccessReviewNotDueError(error)) {
				try {
					const user = await authService.me();
					await completeSignIn(user.must_change_password);
					return;
				} catch (resolveError) {
					if (isTokenAuthError(resolveError)) {
						setStatus("review-expired");
						return;
					}
					handleApiError(resolveError);
					return;
				}
			}
			if (isPasswordChangeRequiredError(error)) {
				await completeSignIn(true);
				return;
			}
			if (isTokenAuthError(error)) {
				setStatus("review-expired");
				return;
			}
			handleApiError(error);
		} finally {
			setFinishingReview(false);
		}
	};

	return (
		<AuthPageShell>
			<div className="mb-6 space-y-1">
				<h1 className="text-xl font-semibold tracking-tight">{title}</h1>
				<p className="text-sm text-muted-foreground">{description}</p>
			</div>

			{status === "form" ? (
				<form onSubmit={handleSubmit} className="space-y-4">
					<div className="space-y-1.5">
						<Label htmlFor="reset-password" className="text-sm">
							{t("core:password")}
						</Label>
						<div className="relative">
							<Input
								id="reset-password"
								type={showPassword ? "text" : "password"}
								value={password}
								onChange={(event) => {
									setPassword(event.target.value);
									if (passwordError) {
										const next = passwordSchema.safeParse(event.target.value);
										setPasswordError(
											next.success ? "" : (next.error.issues[0]?.message ?? ""),
										);
									}
								}}
								autoComplete="new-password"
								aria-invalid={!!passwordError}
								aria-describedby={
									passwordError ? "reset-password-error" : undefined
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
							<p id="reset-password-error" className="text-xs text-destructive">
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
						{submitting ? t("resetting_password") : t("reset_password_submit")}
					</Button>
				</form>
			) : status === "review" ? (
				<div className="space-y-3">
					<Button
						type="button"
						className="h-10 w-full"
						disabled={finishingReview}
						onClick={() => void handleFinishAccessReview()}
					>
						{finishingReview ? (
							<Icon name="Spinner" className="mr-2 size-4 animate-spin" />
						) : null}
						{finishingReview
							? t("reset_password_review_submitting")
							: t("reset_password_review_submit")}
					</Button>
				</div>
			) : (
				<div className="space-y-3">
					<Button
						type="button"
						className="h-10 w-full"
						onClick={() => navigate("/login")}
					>
						{t("go_to_login")}
					</Button>
					<Button
						type="button"
						variant="outline"
						className="h-10 w-full"
						onClick={() => navigate("/login")}
					>
						{t("forgot_password")}
					</Button>
				</div>
			)}
		</AuthPageShell>
	);
}
