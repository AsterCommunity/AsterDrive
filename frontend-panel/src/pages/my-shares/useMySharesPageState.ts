import { useCallback, useReducer } from "react";
import type { DateTimeIdCursor, MyShareInfo } from "@/types/api";

interface MySharesPageState {
	cursor: DateTimeIdCursor | null;
	cursorHistory: Array<DateTimeIdCursor | null>;
	editTarget: MyShareInfo | null;
	loading: boolean;
	nextCursor: DateTimeIdCursor | null;
	selectedShareIds: Set<number>;
	shares: MyShareInfo[];
	total: number;
}

type MySharesPageAction =
	| { type: "loadStarted" }
	| { type: "loadFinished" }
	| {
			type: "pageLoaded";
			items: MyShareInfo[];
			nextCursor: DateTimeIdCursor | null;
			total: number;
	  }
	| { type: "pageNext" }
	| { type: "pagePrev" }
	| { type: "selectionCleared" }
	| { type: "allSelected"; shareIds: number[] }
	| { type: "shareSelectionToggled"; shareId: number }
	| { type: "editTargetChanged"; share: MyShareInfo | null };

const initialMySharesPageState: MySharesPageState = {
	cursor: null,
	cursorHistory: [],
	editTarget: null,
	loading: true,
	nextCursor: null,
	selectedShareIds: new Set(),
	shares: [],
	total: 0,
};

function mySharesPageReducer(
	state: MySharesPageState,
	action: MySharesPageAction,
): MySharesPageState {
	switch (action.type) {
		case "loadStarted":
			return { ...state, loading: true };
		case "loadFinished":
			return { ...state, loading: false };
		case "pageLoaded":
			return {
				...state,
				nextCursor: action.nextCursor,
				selectedShareIds: new Set(),
				shares: action.items,
				total: action.total,
			};
		case "pageNext":
			return state.nextCursor == null
				? state
				: {
						...state,
						cursor: state.nextCursor,
						cursorHistory: [...state.cursorHistory, state.cursor],
						nextCursor: null,
					};
		case "pagePrev": {
			if (state.cursorHistory.length === 0) return state;
			return {
				...state,
				cursor: state.cursorHistory[state.cursorHistory.length - 1] ?? null,
				cursorHistory: state.cursorHistory.slice(0, -1),
				nextCursor: null,
			};
		}
		case "selectionCleared":
			return { ...state, selectedShareIds: new Set() };
		case "allSelected":
			return { ...state, selectedShareIds: new Set(action.shareIds) };
		case "shareSelectionToggled": {
			const selectedShareIds = new Set(state.selectedShareIds);
			if (selectedShareIds.has(action.shareId)) {
				selectedShareIds.delete(action.shareId);
			} else {
				selectedShareIds.add(action.shareId);
			}
			return { ...state, selectedShareIds };
		}
		case "editTargetChanged":
			return { ...state, editTarget: action.share };
	}
}

export function useMySharesPageState() {
	const [state, dispatch] = useReducer(
		mySharesPageReducer,
		initialMySharesPageState,
	);
	const clearSelection = useCallback(
		() => dispatch({ type: "selectionCleared" }),
		[],
	);
	const finishLoading = useCallback(
		() => dispatch({ type: "loadFinished" }),
		[],
	);
	const goNextPage = useCallback(() => dispatch({ type: "pageNext" }), []);
	const goPreviousPage = useCallback(() => dispatch({ type: "pagePrev" }), []);
	const selectAll = useCallback(
		(shareIds: number[]) => dispatch({ type: "allSelected", shareIds }),
		[],
	);
	const setEditTarget = useCallback(
		(share: MyShareInfo | null) =>
			dispatch({ type: "editTargetChanged", share }),
		[],
	);
	const setPageData = useCallback(
		(
			items: MyShareInfo[],
			total: number,
			nextCursor: DateTimeIdCursor | null,
		) => dispatch({ type: "pageLoaded", items, nextCursor, total }),
		[],
	);
	const startLoading = useCallback(() => dispatch({ type: "loadStarted" }), []);
	const toggleShareSelection = useCallback(
		(shareId: number) => dispatch({ type: "shareSelectionToggled", shareId }),
		[],
	);

	return {
		...state,
		clearSelection,
		currentPage: state.cursorHistory.length + 1,
		finishLoading,
		goNextPage,
		goPreviousPage,
		nextPageDisabled: state.nextCursor == null,
		prevPageDisabled: state.cursorHistory.length === 0,
		selectAll,
		setEditTarget,
		setPageData,
		startLoading,
		toggleShareSelection,
	};
}
