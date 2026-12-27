export const CSRF_COOKIE_NAME = "drive-csrf";
export const CSRF_HEADER_NAME = "X-CSRF-Token";

let csrfCookieName =
	typeof window !== "undefined" && window.location.protocol === "https:"
		? `__Host-${CSRF_COOKIE_NAME}`
		: CSRF_COOKIE_NAME;

export function setCsrfCookieName(name: string): void {
	if (name) {
		csrfCookieName = name;
	}
}

export function getCsrfCookieName(): string {
	return csrfCookieName;
}

export function readCookie(name: string): string | null {
	if (typeof document === "undefined") {
		return null;
	}

	const encodedName = `${encodeURIComponent(name)}=`;
	for (const part of document.cookie.split(";")) {
		const trimmed = part.trim();
		if (!trimmed.startsWith(encodedName)) {
			continue;
		}

		const value = trimmed.slice(encodedName.length);
		return decodeURIComponent(value);
	}

	return null;
}

export function getCsrfToken(): string | null {
	return readCookie(csrfCookieName);
}
