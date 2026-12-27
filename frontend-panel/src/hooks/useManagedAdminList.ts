import { useCallback, useEffect, useState } from "react";
import { useApiList } from "@/hooks/useApiList";

export type ManagedAdminListQuery = {
	pageSize: number;
};

export type ManagedAdminListPage<Item, Cursor = unknown> = {
	items: Item[];
	total?: number;
	next_cursor?: Cursor | null;
};

type CursorPageState<Cursor> = {
	cursor: Cursor | null;
	history: Array<Cursor | null>;
	key: string;
	nextCursor: Cursor | null;
};

function createInitialCursorPageState<Cursor>(
	key: string,
): CursorPageState<Cursor> {
	return {
		cursor: null,
		history: [],
		key,
		nextCursor: null,
	};
}

export function useManagedAdminList<
	Item,
	Query extends ManagedAdminListQuery,
	Cursor = unknown,
>({
	deps = [],
	loadPage,
	query,
}: {
	// Extra dependencies for loadPage values that are not represented in query.
	deps?: unknown[];
	loadPage: (
		query: Query,
		cursor: Cursor | null,
	) => Promise<ManagedAdminListPage<Item, Cursor>>;
	query: Query;
}) {
	const reloadValues = [...Object.values(query), ...deps];
	const queryKey = JSON.stringify(reloadValues);
	const [storedState, setStoredState] = useState<CursorPageState<Cursor>>(() =>
		createInitialCursorPageState<Cursor>(queryKey),
	);
	const state =
		storedState.key === queryKey
			? storedState
			: createInitialCursorPageState<Cursor>(queryKey);

	useEffect(() => {
		setStoredState((previous) =>
			previous.key === queryKey
				? previous
				: createInitialCursorPageState<Cursor>(queryKey),
		);
	}, [queryKey]);

	const requestCursor = state.cursor;
	// biome-ignore lint/correctness/useExhaustiveDependencies: managed query values, explicit deps and the active cursor define reload boundaries
	const fetchPage = useCallback(async () => {
		const page = await loadPage(query, requestCursor);
		setStoredState((previous) => {
			if (previous.key !== queryKey || previous.cursor !== requestCursor) {
				return previous;
			}
			return {
				...previous,
				nextCursor: page.next_cursor ?? null,
			};
		});
		return {
			items: page.items,
			total: page.total,
		};
	}, [...reloadValues, queryKey, requestCursor]);

	const { items, loading, reload, setItems, setTotal, total } =
		useApiList<Item>(fetchPage, [...reloadValues, queryKey, requestCursor]);

	const { history, nextCursor } = state;

	const goNextPage = useCallback(() => {
		if (loading || nextCursor == null) return;
		setStoredState({
			cursor: nextCursor,
			history: [...history, requestCursor],
			key: queryKey,
			nextCursor: null,
		});
	}, [history, loading, nextCursor, queryKey, requestCursor]);

	const goPreviousPage = useCallback(() => {
		if (loading || history.length === 0) return;
		const previousCursor = history[history.length - 1] ?? null;
		setStoredState({
			cursor: previousCursor,
			history: history.slice(0, -1),
			key: queryKey,
			nextCursor: null,
		});
	}, [history, loading, queryKey]);

	const goToFirstPage = useCallback(() => {
		if (history.length === 0 && requestCursor == null) {
			reload();
			return;
		}
		setStoredState(createInitialCursorPageState<Cursor>(queryKey));
	}, [history.length, queryKey, reload, requestCursor]);

	useEffect(() => {
		if (loading || items.length > 0 || total <= 0 || history.length === 0) {
			return;
		}
		goPreviousPage();
	}, [goPreviousPage, history.length, items.length, loading, total]);

	const { pageSize } = query;
	return {
		currentPage: history.length + 1,
		goNextPage,
		goPreviousPage,
		goToFirstPage,
		items,
		loading,
		nextPageDisabled: nextCursor == null,
		prevPageDisabled: history.length === 0,
		reload,
		setItems,
		setTotal,
		total,
		totalPages: Math.max(1, Math.ceil(total / pageSize)),
	};
}

export function useManagedAdminListDetailDialog<Detail>() {
	const [detail, setDetail] = useState<Detail | null>(null);
	const handleOpenChange = useCallback((open: boolean) => {
		if (!open) {
			setDetail(null);
		}
	}, []);

	return {
		detail,
		open: detail !== null,
		onOpenChange: handleOpenChange,
		setDetail,
	};
}
