import type { MfaMethod } from "@/services/authService";

const MFA_METHODS: MfaMethod[] = ["totp", "recovery_code", "email_code"];
const DEFAULT_MFA_TTL_SECONDS = 300;
const MAX_MFA_TTL_SECONDS = 600;

export type RecoverableAuthUrlFlow =
	| {
			kind: "external-auth-recovery";
			pending: string;
			returnPath: string;
	  }
	| {
			expiresAt: number;
			flowToken: string;
			kind: "mfa";
			methods: MfaMethod[];
			returnPath: string;
	  };

export function parseRecoverableAuthUrlFlow(
	search: string,
	now = Date.now(),
): RecoverableAuthUrlFlow | null {
	const params = new URLSearchParams(search);
	const returnPath = normalizeReturnPath(params.get("return_path"));

	if (params.get("mfa") === "required") {
		const flowToken = params.get("flow")?.trim();
		if (!flowToken) return null;
		return {
			expiresAt: now + parseMfaTtlSeconds(params.get("expires_in")) * 1000,
			flowToken,
			kind: "mfa",
			methods: parseMfaMethods(params.get("methods")),
			returnPath,
		};
	}
	if (params.get("external_auth") === "email_required") {
		const pending = params.get("pending")?.trim();
		if (!pending) return null;
		return {
			kind: "external-auth-recovery",
			pending,
			returnPath,
		};
	}
	return null;
}

export function clearAuthFlowRedirectSearch(search: string) {
	const params = new URLSearchParams(search);
	for (const key of [
		"external_auth",
		"mfa",
		"code",
		"message",
		"invitation",
		"flow",
		"pending",
		"expires_in",
		"methods",
		"return_path",
	]) {
		params.delete(key);
	}
	const cleaned = params.toString();
	return cleaned ? `?${cleaned}` : "";
}

export function isExternalAuthLinkFlow(search: string): boolean {
	return new URLSearchParams(search).get("external_auth") === "link_required";
}

export function externalAuthLinkPending(search: string): string {
	return new URLSearchParams(search).get("pending")?.trim() ?? "";
}

export function readLoginReturnPath(search: string): string {
	const params = new URLSearchParams(search);
	return normalizeReturnPath(params.get("next") ?? params.get("return_path"));
}

function normalizeReturnPath(value: string | null) {
	if (!value?.startsWith("/") || /^[\\/]{2}/.test(value)) return "/";
	return value;
}

function parseMfaMethods(value: string | null): MfaMethod[] {
	if (!value) return ["totp", "recovery_code"];
	const methods = value
		.split(",")
		.map((method) => method.trim())
		.filter((method): method is MfaMethod =>
			MFA_METHODS.includes(method as MfaMethod),
		);
	return methods.length > 0 ? [...new Set(methods)] : ["totp", "recovery_code"];
}

function parseMfaTtlSeconds(value: string | null) {
	const parsed = Number(value);
	if (!Number.isFinite(parsed) || parsed <= 0) return DEFAULT_MFA_TTL_SECONDS;
	return Math.min(Math.floor(parsed), MAX_MFA_TTL_SECONDS);
}
