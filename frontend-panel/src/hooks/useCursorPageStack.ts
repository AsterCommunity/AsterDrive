import { useCallback, useState } from "react";

interface CursorStackState {
	cursors: readonly string[];
	resetKey: unknown;
}

const NO_CURSORS: readonly string[] = [];

export interface CursorPageStack {
	/** Cursor that fetches the current page; `undefined` on the first page. */
	cursor: string | undefined;
	/** One-based number of the current page. */
	pageNumber: number;
	hasPreviousPage: boolean;
	/** Moves to the page after the current one; does nothing on the last page (`null`). */
	goToNextPage: (nextCursor: string | null) => void;
	goToPreviousPage: () => void;
}

/**
 * Previous/next navigation over an opaque-cursor list.
 *
 * The stack holds the cursor of every page after the first, so "previous" pops back to the cursor
 * the earlier page was fetched with. A cursor is only valid for the query it was issued under, so
 * the stack starts over at the first page whenever `resetKey` changes (filters, sort, page size or
 * the owning resource).
 */
export function useCursorPageStack(resetKey: unknown): CursorPageStack {
	const [state, setState] = useState<CursorStackState>({
		cursors: NO_CURSORS,
		resetKey,
	});
	const cursors = Object.is(state.resetKey, resetKey)
		? state.cursors
		: NO_CURSORS;

	const goToNextPage = useCallback(
		(nextCursor: string | null) => {
			if (nextCursor === null) {
				return;
			}
			setState((current) => ({
				cursors: [
					...(Object.is(current.resetKey, resetKey)
						? current.cursors
						: NO_CURSORS),
					nextCursor,
				],
				resetKey,
			}));
		},
		[resetKey],
	);

	const goToPreviousPage = useCallback(() => {
		setState((current) => ({
			cursors: Object.is(current.resetKey, resetKey)
				? current.cursors.slice(0, -1)
				: NO_CURSORS,
			resetKey,
		}));
	}, [resetKey]);

	return {
		cursor: cursors.at(-1),
		goToNextPage,
		goToPreviousPage,
		hasPreviousPage: cursors.length > 0,
		pageNumber: cursors.length + 1,
	};
}
