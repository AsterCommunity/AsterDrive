import { useContext, useEffect, useMemo, useRef, useState } from "react";
import { AdminLookupContext } from "@/hooks/adminLookupContext";
import { useDebouncedValue } from "@/hooks/useDebouncedValue";
import type {
	AdminLookupKind,
	AdminLookupOption,
} from "@/services/adminLookupService";
import type { StringIdCursor } from "@/types/api";

export function useAdminLookup(
	kind: AdminLookupKind,
	value: number | undefined,
	open: boolean,
) {
	const resource = useContext(AdminLookupContext);
	if (!resource) throw new Error("Admin lookup requires AdminLookupProvider");
	const [search, setSearch] = useState("");
	const keyword = useDebouncedValue(search);
	const [page, setPage] = useState({
		keyword: "",
		items: [] as AdminLookupOption[],
		nextCursor: null as StringIdCursor | null,
		total: 0,
	});
	const [requestedCursor, setRequestedCursor] = useState<StringIdCursor | null>(
		null,
	);
	const [selected, setSelected] = useState<AdminLookupOption | null>(null);
	const [loading, setLoading] = useState(false);
	const [selectedLoading, setSelectedLoading] = useState(value != null);
	const [searchFailed, setSearchFailed] = useState(false);
	const [selectedFailed, setSelectedFailed] = useState(false);
	const [searchRetry, setSearchRetry] = useState(0);
	const [selectedRetry, setSelectedRetry] = useState(0);
	const selectedRetryRef = useRef(0);
	const searchRetryRef = useRef(0);
	useEffect(() => {
		setSelectedFailed(false);
		if (value == null) {
			setSelected(null);
			setSelectedLoading(false);
			return;
		}
		const controller = new AbortController();
		setSelected((current) => (current?.id === value ? current : null));
		setSelectedLoading(true);
		const force = selectedRetryRef.current !== selectedRetry;
		selectedRetryRef.current = selectedRetry;
		resource
			.get(kind, value, controller.signal, force)
			.then((option) => {
				if (!controller.signal.aborted) setSelected(option);
			})
			.catch(() => {
				if (!controller.signal.aborted) setSelectedFailed(true);
			})
			.finally(() => {
				if (!controller.signal.aborted) setSelectedLoading(false);
			});
		return () => controller.abort();
	}, [kind, value, selectedRetry, resource]);
	useEffect(() => {
		if (!open || search !== keyword) return;
		const controller = new AbortController();
		setLoading(true);
		setSearchFailed(false);
		const force = searchRetryRef.current !== searchRetry;
		searchRetryRef.current = searchRetry;
		resource
			.search(kind, keyword, requestedCursor, controller.signal, force)
			.then((result) => {
				if (controller.signal.aborted) return;
				setPage((previous) => ({
					keyword,
					items:
						requestedCursor != null && previous.keyword === keyword
							? [...previous.items, ...result.items]
							: result.items,
					nextCursor: result.nextCursor,
					total: result.total,
				}));
			})
			.catch(() => {
				if (!controller.signal.aborted) setSearchFailed(true);
			})
			.finally(() => {
				if (!controller.signal.aborted) setLoading(false);
			});
		return () => controller.abort();
	}, [kind, open, keyword, search, requestedCursor, searchRetry, resource]);
	const options = useMemo(() => {
		const items = page.keyword === search ? page.items : [];
		const current = selected?.id === value ? selected : null;
		return current && !items.some((item) => item.id === current.id)
			? [current, ...items]
			: items;
	}, [page, search, selected, value]);
	return {
		options,
		selectedLoading,
		rememberSelection: (option: AdminLookupOption | null) => {
			setSelected(option);
			setSelectedFailed(false);
		},
		selected: selected?.id === value ? selected : null,
		search,
		setSearch: (value: string) => {
			setSearch(value);
			setRequestedCursor(null);
		},
		loading: loading || search !== keyword,
		failed: searchFailed || selectedFailed,
		hasMore: page.keyword === search && page.nextCursor != null,
		loadMore: () => {
			if (page.nextCursor != null) setRequestedCursor(page.nextCursor);
		},
		retry: () => {
			if (searchFailed || requestedCursor === null) {
				setSearchRetry((value) => value + 1);
			}
			if (selectedFailed) setSelectedRetry((value) => value + 1);
		},
	};
}
