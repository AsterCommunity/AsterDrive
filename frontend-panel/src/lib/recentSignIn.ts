/** How an action run through {@link withRecentSignIn} ended. */
export type RecentSignInOutcome<T> =
	| { status: "done"; value: T }
	| { status: "cancelled" };

/** The server refused an action until the user proves it is them again. */
export function isRecentSignInRequired(error: unknown): boolean {
	return (
		typeof error === "object" &&
		error !== null &&
		"code" in error &&
		error.code === "auth.recent_sign_in_required"
	);
}

/**
 * Runs `action` behind a confirmation of the user ("confirm it's you"), at
 * most once:
 *
 * - when `stale` says the session is no longer recently signed in, `reverify`
 *   asks first and `action` runs after it;
 * - otherwise `action` runs, and an `auth.recent_sign_in_required` answer asks
 *   then and runs `action` once more (the check ahead can be wrong).
 *
 * A cancelled confirmation abandons the action. Any other error, and a refusal
 * after the user already confirmed, is rethrown.
 */
export async function withRecentSignIn<T>(
	action: () => Promise<T>,
	reverify: () => Promise<boolean>,
	stale: () => boolean,
): Promise<RecentSignInOutcome<T>> {
	const askedFirst = stale();
	if (askedFirst && !(await reverify())) return { status: "cancelled" };
	try {
		return { status: "done", value: await action() };
	} catch (error) {
		if (askedFirst || !isRecentSignInRequired(error)) throw error;
	}
	if (!(await reverify())) return { status: "cancelled" };
	return { status: "done", value: await action() };
}

/** How much of the recent window must be left to skip asking ahead. */
export const RECENT_SIGN_IN_MARGIN_MS = 60_000;

/**
 * The recent window `/auth/me` last answered: what was left of it by the
 * server's own clock, and when (by this browser's clock) the answer arrived.
 * `remainingMs` is `null` when the session was no longer recent.
 */
type RecentWindow = { remainingMs: number | null; receivedAt: number };

let lastWindow: RecentWindow | null = null;

/**
 * Records `/auth/me`'s recent window. The time left is measured between its
 * `recent_until` and its `now`, so a browser clock that differs from the
 * server's does not move it.
 */
export function recordRecentSignIn(answer: {
	now: string;
	recent_until?: string | null;
}) {
	const remaining =
		answer.recent_until == null
			? null
			: Date.parse(answer.recent_until) - Date.parse(answer.now);
	lastWindow = {
		remainingMs:
			remaining !== null && Number.isFinite(remaining) ? remaining : null,
		receivedAt: Date.now(),
	};
}

/** Drops the recorded window: the next `/auth/me` answer records a new one. */
export function forgetRecentSignIn() {
	lastWindow = null;
}

/**
 * Whether an operation that needs a recent sign-in (adding a passkey, asking
 * for a new email address, linking an external account) should confirm the
 * user before it starts: the window is unknown, over, or has less than
 * {@link RECENT_SIGN_IN_MARGIN_MS} left by now.
 */
export function needsRecentSignIn(): boolean {
	if (lastWindow?.remainingMs == null) return true;
	const elapsed = Date.now() - lastWindow.receivedAt;
	return lastWindow.remainingMs - elapsed < RECENT_SIGN_IN_MARGIN_MS;
}
