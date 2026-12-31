import type { FormEvent } from "react";
import { useReducer, useState } from "react";
import { useTranslation } from "react-i18next";
import { Navigate, useNavigate } from "react-router-dom";
import { toast } from "sonner";
import { AuthPageShell } from "@/components/auth/AuthPageShell";
import { Button } from "@/components/ui/button";
import { Icon } from "@/components/ui/icon";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { handleApiError } from "@/hooks/useApiError";
import { usePageTitle } from "@/hooks/usePageTitle";
import {
	isCurrentPasswordRequiredError,
	mfaSecondFactorFailure,
} from "@/lib/authErrors";
import { logger } from "@/lib/logger";
import { ACCESS_REVIEW_PATH } from "@/lib/sessionStatus";
import {
	firstPasswordSchema,
	passwordChangeMatchSchema,
	passwordChangeSchema,
} from "@/lib/validation";
import { authService } from "@/services/authService";
import { useAuthStore } from "@/stores/authStore";

type PasswordChangeField =
	| "confirmPassword"
	| "currentPassword"
	| "newPassword";

type PasswordChangeErrors = {
	confirm?: string;
	current?: string;
	next?: string;
};

type ValidationIssue = {
	message: string;
	path: PropertyKey[];
};

type PasswordChangeFormState = {
	confirmPassword: string;
	currentPassword: string;
	errors: PasswordChangeErrors;
	newPassword: string;
};

type PasswordChangeFormAction =
	| {
			type: "fieldChanged";
			confirmMismatchMessage: string;
			field: PasswordChangeField;
			matchErrors: PasswordChangeErrors;
			samePasswordMessage: string;
			value: string;
	  }
	| { type: "validated"; errors: PasswordChangeErrors };

const initialPasswordChangeFormState: PasswordChangeFormState = {
	confirmPassword: "",
	currentPassword: "",
	errors: {},
	newPassword: "",
};

function errorsFromIssues(issues: ValidationIssue[]): PasswordChangeErrors {
	const nextErrors: PasswordChangeErrors = {};
	for (const issue of issues) {
		const field = issue.path[0];
		if (field === "currentPassword") {
			nextErrors.current ??= issue.message;
		} else if (field === "newPassword") {
			nextErrors.next ??= issue.message;
		} else if (field === "confirmPassword") {
			nextErrors.confirm ??= issue.message;
		}
	}
	return nextErrors;
}

function passwordChangeFormReducer(
	state: PasswordChangeFormState,
	action: PasswordChangeFormAction,
): PasswordChangeFormState {
	switch (action.type) {
		case "fieldChanged": {
			const nextErrors = { ...state.errors };
			if (action.field === "currentPassword") {
				delete nextErrors.current;
				if (nextErrors.next === action.samePasswordMessage) {
					delete nextErrors.next;
				}
			} else if (action.field === "newPassword") {
				delete nextErrors.next;
				if (nextErrors.confirm === action.confirmMismatchMessage) {
					delete nextErrors.confirm;
				}
			} else {
				delete nextErrors.confirm;
			}
			return {
				...state,
				[action.field]: action.value,
				errors: {
					...nextErrors,
					...action.matchErrors,
				},
			};
		}
		case "validated":
			return { ...state, errors: action.errors };
	}
}

export default function ForcePasswordChangePage() {
	const { t } = useTranslation(["auth", "core", "settings", "validation"]);
	const navigate = useNavigate();
	const isAuthenticated = useAuthStore((s) => s.isAuthenticated);
	const isChecking = useAuthStore((s) => s.isChecking);
	const logout = useAuthStore((s) => s.logout);
	const mustChangePassword = useAuthStore(
		(s) => s.user?.must_change_password ?? false,
	);
	const sessionStatus = useAuthStore((s) => s.user?.session_status);
	const hasPassword = useAuthStore((s) => s.user?.has_password ?? true);
	const refreshUser = useAuthStore((s) => s.refreshUser);
	const syncSession = useAuthStore((s) => s.syncSession);
	const [formState, dispatchForm] = useReducer(
		passwordChangeFormReducer,
		initialPasswordChangeFormState,
	);
	const [submitting, setSubmitting] = useState(false);
	const [signingOut, setSigningOut] = useState(false);
	const [totpCode, setTotpCode] = useState("");
	const [totpError, setTotpError] = useState<string | null>(null);
	const [totpRequired, setTotpRequired] = useState(false);
	const { confirmPassword, currentPassword, errors, newPassword } = formState;

	usePageTitle(
		t(
			hasPassword
				? "force_password_change_title"
				: "force_first_password_title",
		),
	);

	if (isChecking) {
		return (
			<div className="flex min-h-screen items-center justify-center bg-background">
				<Icon
					name="Spinner"
					className="size-6 animate-spin text-muted-foreground"
				/>
			</div>
		);
	}
	if (!isAuthenticated) return <Navigate to="/login" replace />;
	if (sessionStatus === "access_review_required") {
		return <Navigate to={ACCESS_REVIEW_PATH} replace />;
	}
	if (!mustChangePassword && sessionStatus !== "password_change_required") {
		return <Navigate to="/" replace />;
	}

	const validate = () => {
		const result = hasPassword
			? passwordChangeSchema.safeParse({
					confirmPassword,
					currentPassword,
					newPassword,
				})
			: firstPasswordSchema.safeParse({
					confirmPassword,
					newPassword,
				});
		const nextErrors = result.success
			? {}
			: errorsFromIssues(result.error.issues);
		dispatchForm({ type: "validated", errors: nextErrors });
		if (!result.success) return false;
		if (totpRequired && !totpCode.trim()) {
			setTotpError(t("settings:settings_password_totp_required"));
			return false;
		}
		return true;
	};

	const updateField = (
		field: "confirmPassword" | "currentPassword" | "newPassword",
		value: string,
	) => {
		const samePasswordMessage = t("validation:password_same_as_current");
		const confirmMismatchMessage = t("validation:password_confirm_mismatch");
		const nextValues = {
			confirmPassword,
			currentPassword,
			newPassword,
			[field]: value,
		};
		const matchResult = passwordChangeMatchSchema.safeParse(nextValues);
		dispatchForm({
			type: "fieldChanged",
			confirmMismatchMessage,
			field,
			matchErrors: matchResult.success
				? {}
				: errorsFromIssues(matchResult.error.issues),
			samePasswordMessage,
			value,
		});
	};

	const handleSubmit = async (event: FormEvent<HTMLFormElement>) => {
		event.preventDefault();
		if (!validate()) return;

		try {
			setSubmitting(true);
			const code = totpCode.trim();
			const session = await authService.changePassword({
				current_password: hasPassword ? currentPassword : null,
				new_password: newPassword,
				...(code ? { code } : {}),
			});
			syncSession(session.expiresIn);
			toast.success(
				t(
					hasPassword
						? "force_password_change_success"
						: "force_first_password_success",
				),
			);
			try {
				await refreshUser();
			} catch (error) {
				logger.warn("refreshUser after password change failed", error);
			}
			navigate("/", { replace: true });
		} catch (error) {
			if (!hasPassword && isCurrentPasswordRequiredError(error)) {
				// No current-password field exists in first-password mode: the account
				// got a password meanwhile (another tab), so refresh to the change form.
				handleApiError(error);
				await Promise.resolve(refreshUser()).catch(() => undefined);
				return;
			}
			const failure = mfaSecondFactorFailure(error);
			if (failure) {
				setTotpRequired(true);
				setTotpError(
					t(
						failure === "required"
							? "settings:settings_password_totp_required"
							: "settings:settings_password_totp_invalid",
					),
				);
			} else {
				handleApiError(error);
			}
		} finally {
			setSubmitting(false);
		}
	};

	const handleLogout = async () => {
		try {
			setSigningOut(true);
			await logout();
			navigate("/login", { replace: true });
		} catch (error) {
			setSigningOut(false);
			handleApiError(error);
		} finally {
			setSigningOut(false);
		}
	};

	return (
		<AuthPageShell>
			<div className="mb-6 space-y-2">
				<h1 className="text-xl font-semibold tracking-tight">
					{t(
						hasPassword
							? "force_password_change_title"
							: "force_first_password_title",
					)}
				</h1>
				<p className="text-sm text-muted-foreground">
					{t(
						hasPassword
							? "force_password_change_desc"
							: "force_first_password_desc",
					)}
				</p>
			</div>
			<form onSubmit={handleSubmit} className="space-y-4">
				{hasPassword ? (
					<div className="space-y-1.5">
						<Label htmlFor="force-current-password">
							{t("settings:settings_password_current")}
						</Label>
						<Input
							id="force-current-password"
							type="password"
							value={currentPassword}
							onChange={(event) => {
								updateField("currentPassword", event.target.value);
							}}
							autoComplete="current-password"
							aria-invalid={errors.current ? true : undefined}
						/>
						{errors.current ? (
							<p className="text-xs text-destructive">{errors.current}</p>
						) : null}
					</div>
				) : null}

				<div className="space-y-1.5">
					<Label htmlFor="force-new-password">
						{t("settings:settings_password_new")}
					</Label>
					<Input
						id="force-new-password"
						type="password"
						value={newPassword}
						onChange={(event) => {
							updateField("newPassword", event.target.value);
						}}
						autoComplete="new-password"
						aria-invalid={errors.next ? true : undefined}
					/>
					{errors.next ? (
						<p className="text-xs text-destructive">{errors.next}</p>
					) : (
						<p className="text-xs text-muted-foreground">
							{t("settings:settings_password_hint")}
						</p>
					)}
				</div>
				<div className="space-y-1.5">
					<Label htmlFor="force-confirm-password">
						{t("settings:settings_password_confirm")}
					</Label>
					<Input
						id="force-confirm-password"
						type="password"
						value={confirmPassword}
						onChange={(event) => {
							updateField("confirmPassword", event.target.value);
						}}
						autoComplete="new-password"
						aria-invalid={errors.confirm ? true : undefined}
					/>
					{errors.confirm ? (
						<p className="text-xs text-destructive">{errors.confirm}</p>
					) : null}
				</div>
				{totpRequired ? (
					<div className="space-y-1.5">
						<Label htmlFor="force-totp-code">
							{t("settings:settings_password_totp_code")}
						</Label>
						<Input
							id="force-totp-code"
							type="text"
							inputMode="numeric"
							maxLength={6}
							value={totpCode}
							onChange={(event) => {
								setTotpCode(event.target.value);
								setTotpError(null);
							}}
							autoComplete="one-time-code"
							aria-invalid={totpError ? true : undefined}
						/>
						{totpError ? (
							<p className="text-xs text-destructive">{totpError}</p>
						) : null}
					</div>
				) : null}
				<Button type="submit" disabled={submitting} className="h-10 w-full">
					{submitting ? (
						<Icon name="Spinner" className="mr-1 size-4 animate-spin" />
					) : (
						<Icon name="Key" className="mr-1 size-4" />
					)}
					{t(
						hasPassword
							? "force_password_change_submit"
							: "force_first_password_submit",
					)}
				</Button>
			</form>
			<div className="mt-6 border-t pt-4">
				<Button
					type="button"
					variant="outline"
					onClick={() => void handleLogout()}
					disabled={signingOut}
					className="w-full"
				>
					{signingOut ? (
						<Icon name="Spinner" className="mr-1 size-4 animate-spin" />
					) : (
						<Icon name="SignOut" className="mr-1 size-4" />
					)}
					{t("core:logout")}
				</Button>
			</div>
		</AuthPageShell>
	);
}
