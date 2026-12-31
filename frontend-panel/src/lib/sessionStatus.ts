import type { AuthTokenStatus } from "@/types/api";

/** Where a session restricted to reviewing the account's access must go first. */
export const ACCESS_REVIEW_PATH = "/reset-password?review=required";

/** Where a session restricted to changing its password must go first. */
export const PASSWORD_CHANGE_PATH = "/force-password-change";

/** The path a restricted session must finish before using the app, if any. */
export function restrictedSessionTarget(
	sessionStatus: AuthTokenStatus | undefined,
	mustChangePassword: boolean,
): string | null {
	if (sessionStatus === "access_review_required") {
		return ACCESS_REVIEW_PATH;
	}
	if (sessionStatus === "password_change_required" || mustChangePassword) {
		return PASSWORD_CHANGE_PATH;
	}
	return null;
}
