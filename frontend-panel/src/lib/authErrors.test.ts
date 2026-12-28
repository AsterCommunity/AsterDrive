import { describe, expect, it } from "vitest";
import {
	isAccessReviewNotDueError,
	isAccessReviewPendingError,
	isLinkExpiredAuthError,
	isLinkInvalidAuthError,
	isPasswordChangeRequiredError,
	isSessionAuthFailure,
	isStaleRefreshTokenError,
	isTokenAuthError,
	mfaSecondFactorFailure,
} from "@/lib/authErrors";
import { ApiErrorCode } from "@/types/api-helpers";

describe("isTokenAuthError", () => {
	it("returns false for primitive errors and responses without API data", () => {
		expect(isTokenAuthError(null)).toBe(false);
		expect(isTokenAuthError("token expired")).toBe(false);
		expect(isTokenAuthError({ response: null })).toBe(false);
		expect(isTokenAuthError({ response: { data: "bad" } })).toBe(false);
	});

	it("detects token auth errors from direct and nested API codes", () => {
		expect(isTokenAuthError({ code: ApiErrorCode.TokenExpired })).toBe(true);
		expect(isTokenAuthError({ code: String(ApiErrorCode.TokenExpired) })).toBe(
			true,
		);
		expect(isTokenAuthError({ code: ApiErrorCode.TokenMissing })).toBe(true);
		expect(
			isTokenAuthError({
				response: {
					data: {
						code: ApiErrorCode.TokenInvalid,
					},
				},
			}),
		).toBe(true);
		expect(
			isTokenAuthError({ code: ApiErrorCode.RefreshTokenReuseDetected }),
		).toBe(true);
		expect(isTokenAuthError({ code: ApiErrorCode.CredentialsFailed })).toBe(
			false,
		);
		expect(isTokenAuthError({ code: ApiErrorCode.RefreshTokenStale })).toBe(
			false,
		);
	});

	it("detects stale refresh token errors separately", () => {
		expect(
			isStaleRefreshTokenError({ code: ApiErrorCode.RefreshTokenStale }),
		).toBe(true);
		expect(
			isStaleRefreshTokenError({
				code: String(ApiErrorCode.RefreshTokenStale),
			}),
		).toBe(true);
		expect(
			isStaleRefreshTokenError({
				response: {
					data: {
						code: ApiErrorCode.RefreshTokenStale,
					},
				},
			}),
		).toBe(true);
		expect(isStaleRefreshTokenError({ code: ApiErrorCode.TokenInvalid })).toBe(
			false,
		);
	});

	it("recognizes invalid and expired mailed link errors", () => {
		expect(
			isLinkInvalidAuthError({
				code: ApiErrorCode.ContactVerificationInvalid,
			}),
		).toBe(true);
		expect(isLinkInvalidAuthError({ code: "auth.link_not_valid" })).toBe(true);
		expect(
			isLinkInvalidAuthError({
				response: { data: { code: "auth.link_not_valid" } },
			}),
		).toBe(true);
		expect(
			isLinkInvalidAuthError({
				code: ApiErrorCode.ContactVerificationExpired,
			}),
		).toBe(false);
		expect(isLinkInvalidAuthError(null)).toBe(false);

		expect(
			isLinkExpiredAuthError({
				code: ApiErrorCode.ContactVerificationExpired,
			}),
		).toBe(true);
		expect(
			isLinkExpiredAuthError({
				response: { data: { code: ApiErrorCode.ContactVerificationExpired } },
			}),
		).toBe(true);
		expect(
			isLinkExpiredAuthError({
				code: ApiErrorCode.ContactVerificationInvalid,
			}),
		).toBe(false);
	});

	it("treats only explicit auth failures as session auth failures", () => {
		expect(
			isSessionAuthFailure({ code: ApiErrorCode.RefreshTokenReuseDetected }),
		).toBe(true);
		expect(
			isSessionAuthFailure({
				response: {
					status: 502,
				},
			}),
		).toBe(false);
		expect(
			isSessionAuthFailure({
				response: {
					status: 503,
				},
			}),
		).toBe(false);
		expect(
			isSessionAuthFailure({
				response: {
					status: 504,
				},
			}),
		).toBe(false);
		expect(
			isSessionAuthFailure({
				response: {
					status: 401,
				},
			}),
		).toBe(true);
		expect(
			isSessionAuthFailure({
				response: {
					status: 403,
				},
			}),
		).toBe(true);
		expect(isSessionAuthFailure({ status: 401 })).toBe(true);
		expect(isSessionAuthFailure({ status: 403 })).toBe(true);
		expect(isSessionAuthFailure({ status: 502 })).toBe(false);
		expect(isSessionAuthFailure(null)).toBe(false);
		expect(isSessionAuthFailure("offline")).toBe(false);
		expect(isSessionAuthFailure({ status: "401" })).toBe(false);
		expect(isSessionAuthFailure({ response: null })).toBe(false);
		expect(isSessionAuthFailure({ response: {} })).toBe(false);
		expect(isSessionAuthFailure({ response: { status: "401" } })).toBe(false);
		expect(
			isSessionAuthFailure({
				status: "ignored",
				response: { status: 401 },
			}),
		).toBe(true);
	});
	it("recognizes access-review and forced-password-change auth errors", () => {
		expect(
			isAccessReviewPendingError({
				code: ApiErrorCode.AuthAccessReviewPending,
			}),
		).toBe(true);
		expect(
			isAccessReviewPendingError({
				response: { data: { code: ApiErrorCode.AuthAccessReviewPending } },
			}),
		).toBe(true);
		expect(isAccessReviewPendingError(null)).toBe(false);

		expect(
			isAccessReviewNotDueError({
				code: ApiErrorCode.AuthAccessReviewNotDue,
			}),
		).toBe(true);
		expect(
			isAccessReviewNotDueError({
				response: { data: { code: ApiErrorCode.AuthAccessReviewNotDue } },
			}),
		).toBe(true);
		expect(
			isAccessReviewNotDueError({
				code: ApiErrorCode.AuthAccessReviewPending,
			}),
		).toBe(false);

		expect(
			isPasswordChangeRequiredError({
				code: ApiErrorCode.AuthPasswordChangeRequired,
			}),
		).toBe(true);
		expect(
			isPasswordChangeRequiredError({
				response: {
					data: { code: ApiErrorCode.AuthPasswordChangeRequired },
				},
			}),
		).toBe(true);
		expect(isPasswordChangeRequiredError({ code: "auth.token_invalid" })).toBe(
			false,
		);
	});

	it("classifies MFA second-factor failures for password changes", () => {
		expect(
			mfaSecondFactorFailure({
				response: { data: { code: ApiErrorCode.AuthMfaFactorRequired } },
			}),
		).toBe("required");
		expect(
			mfaSecondFactorFailure({ code: ApiErrorCode.AuthMfaCodeInvalid }),
		).toBe("invalid");
		expect(
			mfaSecondFactorFailure({ code: "auth.credentials_failed" }),
		).toBeNull();
		expect(mfaSecondFactorFailure(null)).toBeNull();
	});
});
