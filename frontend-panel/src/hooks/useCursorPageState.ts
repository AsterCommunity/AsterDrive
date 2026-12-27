import { useCallback, useEffect, useRef, useState } from "react";

type CursorPageInternalState<Cursor> = {
	cursor: Cursor | null;
	history: Array<Cursor | null>;
	key: string;
	nextCursor: Cursor | null;
};

function createInitialState<Cursor>(
	key: string,
): CursorPageInternalState<Cursor> {
	return { cursor: null, history: [], key, nextCursor: null };
}

export function useCursorPageState<Cursor>(key: string) {
	const keyRef = useRef(key);
	keyRef.current = key;
	const [stored, setStored] = useState<CursorPageInternalState<Cursor>>(() =>
		createInitialState<Cursor>(key),
	);
	const state = stored.key === key ? stored : createInitialState<Cursor>(key);

	useEffect(() => {
		setStored((previous) =>
			previous.key === key ? previous : createInitialState<Cursor>(key),
		);
	}, [key]);

	const setNextCursor = useCallback(
		(nextCursor: Cursor | null, expectedCursor?: Cursor | null) => {
			const currentKey = keyRef.current;
			setStored((previous) => {
				if (previous.key !== currentKey) return previous;
				if (
					expectedCursor !== undefined &&
					previous.cursor !== expectedCursor
				) {
					return previous;
				}
				return previous.nextCursor === nextCursor
					? previous
					: { ...previous, nextCursor };
			});
		},
		[],
	);

	const reset = useCallback(() => {
		setStored(createInitialState<Cursor>(keyRef.current));
	}, []);

	const goNext = useCallback(() => {
		setStored((previous) => {
			if (previous.key !== keyRef.current || previous.nextCursor == null) {
				return previous;
			}
			return {
				cursor: previous.nextCursor,
				history: [...previous.history, previous.cursor],
				key: previous.key,
				nextCursor: null,
			};
		});
	}, []);

	const goPrevious = useCallback(() => {
		setStored((previous) => {
			if (previous.key !== keyRef.current || previous.history.length === 0) {
				return previous;
			}
			return {
				cursor: previous.history[previous.history.length - 1] ?? null,
				history: previous.history.slice(0, -1),
				key: previous.key,
				nextCursor: null,
			};
		});
	}, []);

	return {
		cursor: state.cursor,
		currentPage: state.history.length + 1,
		goNext,
		goPrevious,
		nextDisabled: state.nextCursor == null,
		prevDisabled: state.history.length === 0,
		reset,
		setNextCursor,
	};
}
