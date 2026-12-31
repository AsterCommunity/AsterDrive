import { useCallback, useEffect, useRef, useState } from "react";
import { ReverifyDialog } from "@/components/auth/ReverifyDialog";
import {
	needsRecentSignIn,
	type RecentSignInOutcome,
	withRecentSignIn,
} from "@/lib/recentSignIn";

/**
 * Runs actions that may need a recent sign-in: when the window `/auth/me`
 * answered is over or about to be, it opens the "confirm it's you" dialog
 * before the action; otherwise an `auth.recent_sign_in_required` answer opens
 * it and the action runs once more after the user confirms. Render `reverifyDialog`
 * in the calling component.
 */
export function useRecentSignIn() {
	const [open, setOpen] = useState(false);
	const pending = useRef<((verified: boolean) => void) | null>(null);

	const settle = useCallback((verified: boolean) => {
		const resolve = pending.current;
		pending.current = null;
		setOpen(false);
		resolve?.(verified);
	}, []);

	const reverify = useCallback(
		() =>
			new Promise<boolean>((resolve) => {
				pending.current?.(false);
				pending.current = resolve;
				setOpen(true);
			}),
		[],
	);

	// A caller that unmounts mid-confirmation abandons its action.
	useEffect(
		() => () => {
			pending.current?.(false);
			pending.current = null;
		},
		[],
	);

	const run = useCallback(
		<T,>(action: () => Promise<T>): Promise<RecentSignInOutcome<T>> =>
			withRecentSignIn(action, reverify, needsRecentSignIn),
		[reverify],
	);

	return {
		withRecentSignIn: run,
		reverifyDialog: (
			<ReverifyDialog
				open={open}
				onVerified={() => settle(true)}
				onCancel={() => settle(false)}
			/>
		),
	};
}
