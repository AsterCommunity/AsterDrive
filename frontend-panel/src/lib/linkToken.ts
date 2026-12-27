/**
 * Reads the one-time secret a mailed account link carries in its URL fragment
 * (`#token=...`), as Forge's account flows build the link: the fragment never
 * reaches the server or a `Referer`. Empty when the link carries no token.
 */
export function readLinkToken(hash: string): string {
	return new URLSearchParams(hash.replace(/^#/, "")).get("token")?.trim() ?? "";
}

/** Reads one named value from the fragment, trimmed; empty when absent. */
export function readFragmentParam(hash: string, name: string): string {
	return new URLSearchParams(hash.replace(/^#/, "")).get(name)?.trim() ?? "";
}

/** Whether the fragment names a `token` parameter at all, even when empty. */
export function hasLinkTokenParam(hash: string): boolean {
	return new URLSearchParams(hash.replace(/^#/, "")).has("token");
}
