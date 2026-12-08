import {
	type SetStateAction,
	useCallback,
	useEffect,
	useRef,
	useState,
} from "react";
import { handleApiError } from "@/hooks/useApiError";
import { useApiList } from "@/hooks/useApiList";
import { useCursorPageStack } from "@/hooks/useCursorPageStack";
import type { ManagedListQueryUpdate } from "@/hooks/useManagedListQueryState";

export type ManagedAdminListQuery = {
	offset: number;
	pageSize: number;
};

export type ManagedAdminListPage<Item> = {
	items: Item[];
	total?: number;
};

type ManagedListQuerySetter<Query extends ManagedAdminListQuery> = (
	updates: ManagedListQueryUpdate<Query>,
) => void;

function normalizeManagedOffset(offset: number) {
	return Math.max(0, Math.floor(offset));
}

export function useManagedOffset<Query extends ManagedAdminListQuery>(
	setQuery: ManagedListQuerySetter<Query>,
	normalize: (offset: number) => number = normalizeManagedOffset,
) {
	return useCallback(
		(value: SetStateAction<number>) => {
			setQuery(
				(current) =>
					({
						offset: normalize(
							typeof value === "function" ? value(current.offset) : value,
						),
					}) as Partial<Query>,
			);
		},
		[normalize, setQuery],
	);
}

export function useManagedAdminList<Item, Query extends ManagedAdminListQuery>({
	deps = [],
	loadPage,
	query,
	setOffset,
}: {
	// Extra dependencies for loadPage values that are not represented in query.
	deps?: unknown[];
	loadPage: (query: Query) => Promise<ManagedAdminListPage<Item>>;
	query: Query;
	setOffset: (value: SetStateAction<number>) => void;
}) {
	const reloadDeps = [...Object.values(query), ...deps];
	const fetchPage = useCallback(
		() => loadPage(query),
		// biome-ignore lint/correctness/useExhaustiveDependencies: managed query values plus explicit extra deps define reload boundaries
		reloadDeps,
	);
	const { items, loading, reload, setItems, setTotal, total } = useApiList(
		fetchPage,
		reloadDeps,
	);
	const { offset, pageSize } = query;
	const totalPages = Math.max(1, Math.ceil(total / pageSize));
	const currentPage = Math.floor(offset / pageSize) + 1;

	useEffect(() => {
		if (loading || items.length > 0 || total <= 0) {
			return;
		}

		const maxOffset = Math.floor((total - 1) / pageSize) * pageSize;
		if (offset > maxOffset) {
			setOffset(maxOffset);
		}
	}, [items.length, loading, offset, pageSize, setOffset, total]);

	return {
		currentPage,
		items,
		loading,
		nextPageDisabled: offset + pageSize >= total,
		prevPageDisabled: offset === 0,
		reload,
		setItems,
		setTotal,
		total,
		totalPages,
	};
}

export type ManagedCursorAdminListQuery = {
	pageSize: number;
};

export type ManagedCursorAdminListPage<Item> = {
	items: Item[];
	next_cursor?: string | null;
	total: number;
};

type LoadedCursorPage<Item> = {
	items: Item[];
	nextCursor: string | null;
	// Query and cursor the page was fetched with; its next cursor is only valid for that request.
	requestKey: string | null;
	total: number;
};

/**
 * Cursor-paged admin list driven by a URL-managed query.
 *
 * Any change to a query value (filters, sort, page size) starts over at the first page, because
 * the backend refuses a cursor issued under a different query.
 */
export function useManagedCursorAdminList<
	Item,
	Query extends ManagedCursorAdminListQuery,
>({
	loadPage,
	query,
}: {
	loadPage: (
		query: Query,
		cursor: string | undefined,
	) => Promise<ManagedCursorAdminListPage<Item>>;
	query: Query;
}) {
	const queryKey = JSON.stringify(Object.values(query));
	const pages = useCursorPageStack(queryKey);
	const { cursor } = pages;
	const requestKey = JSON.stringify([queryKey, cursor ?? null]);
	const [page, setPage] = useState<LoadedCursorPage<Item>>({
		items: [],
		nextCursor: null,
		requestKey: null,
		total: 0,
	});
	const [loading, setLoading] = useState(true);
	const requestIdRef = useRef(0);

	// biome-ignore lint/correctness/useExhaustiveDependencies: requestKey covers every query value and the cursor
	const load = useCallback(async () => {
		const requestId = ++requestIdRef.current;
		setLoading(true);
		try {
			const data = await loadPage(query, cursor);
			if (requestId !== requestIdRef.current) {
				return;
			}
			setPage({
				items: data.items,
				nextCursor: data.next_cursor ?? null,
				requestKey,
				total: data.total,
			});
		} catch (error) {
			if (requestId === requestIdRef.current) {
				handleApiError(error);
			}
		} finally {
			if (requestId === requestIdRef.current) {
				setLoading(false);
			}
		}
	}, [requestKey]);

	useEffect(() => {
		void load();
		return () => {
			requestIdRef.current += 1;
		};
	}, [load]);

	// While the current request is in flight (or after it failed) the loaded page belongs to
	// another position, so its next cursor must not be followed.
	const nextCursor = page.requestKey === requestKey ? page.nextCursor : null;

	return {
		currentPage: pages.pageNumber,
		goToNextPage: () => pages.goToNextPage(nextCursor),
		goToPreviousPage: pages.goToPreviousPage,
		items: page.items,
		loading,
		nextPageDisabled: nextCursor === null,
		prevPageDisabled: !pages.hasPreviousPage,
		reload: load,
		total: page.total,
		totalPages: Math.max(1, Math.ceil(page.total / query.pageSize)),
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
