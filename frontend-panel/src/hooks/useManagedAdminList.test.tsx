import { act, renderHook } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { useManagedAdminList } from "@/hooks/useManagedAdminList";

const mockState = vi.hoisted(() => ({
	fetcher: undefined as undefined | (() => Promise<unknown>),
	items: [] as string[],
	lastDeps: [] as unknown[],
	loading: false,
	reload: vi.fn(),
	setItems: vi.fn(),
	setTotal: vi.fn(),
	total: 0,
}));

vi.mock("@/hooks/useApiList", () => ({
	useApiList: (fetcher: () => Promise<unknown>, deps: unknown[]) => {
		mockState.fetcher = fetcher;
		mockState.lastDeps = deps;
		return mockState;
	},
}));

type TestCursor = { id: number; value: string };

function page(items: string[], total: number, next_cursor: TestCursor | null) {
	return { items, next_cursor, total };
}

describe("useManagedAdminList", () => {
	beforeEach(() => {
		mockState.fetcher = undefined;
		mockState.items = [];
		mockState.lastDeps = [];
		mockState.loading = false;
		mockState.reload.mockReset();
		mockState.setItems.mockReset();
		mockState.setTotal.mockReset();
		mockState.total = 0;
	});

	it("loads the first page without a cursor and exposes next/previous actions", async () => {
		const loadPage = vi.fn().mockResolvedValue({
			items: ["a"],
			next_cursor: { id: 1, value: "a" },
			total: 2,
		});
		const { result } = renderHook(() =>
			useManagedAdminList<string, { pageSize: number }, TestCursor>({
				loadPage,
				query: { pageSize: 1 },
			}),
		);

		await act(async () => {
			await mockState.fetcher?.();
		});
		expect(loadPage).toHaveBeenCalledWith({ pageSize: 1 }, null);
		expect(result.current.nextPageDisabled).toBe(false);
		expect(result.current.prevPageDisabled).toBe(true);

		loadPage.mockResolvedValueOnce({
			items: ["b"],
			next_cursor: null,
			total: 2,
		});
		act(() => result.current.goNextPage());
		await act(async () => {
			await mockState.fetcher?.();
		});
		expect(loadPage).toHaveBeenLastCalledWith(
			{ pageSize: 1 },
			{ id: 1, value: "a" },
		);
		expect(result.current.currentPage).toBe(2);
		expect(result.current.nextPageDisabled).toBe(true);
		expect(result.current.prevPageDisabled).toBe(false);

		loadPage.mockResolvedValueOnce(page(["a"], 2, { id: 1, value: "a" }));
		act(() => result.current.goPreviousPage());
		await act(async () => {
			await mockState.fetcher?.();
		});
		expect(loadPage).toHaveBeenLastCalledWith({ pageSize: 1 }, null);
	});

	it("resets the cursor when the query changes", async () => {
		const loadPage = vi.fn().mockResolvedValue({
			items: ["a"],
			next_cursor: { id: 1, value: "a" },
			total: 2,
		});
		const { result, rerender } = renderHook(
			({ keyword }) =>
				useManagedAdminList<
					string,
					{ keyword: string; pageSize: number },
					TestCursor
				>({
					loadPage,
					query: { keyword, pageSize: 1 },
				}),
			{ initialProps: { keyword: "draft" } },
		);
		await mockState.fetcher?.();
		act(() => result.current.goNextPage());
		rerender({ keyword: "report" });
		expect(mockState.fetcher).toBeDefined();
		await mockState.fetcher?.();
		expect(loadPage).toHaveBeenLastCalledWith(
			{ keyword: "report", pageSize: 1 },
			null,
		);
	});

	it("derives reload dependencies from query values and explicit deps", () => {
		renderHook(() =>
			useManagedAdminList({
				deps: ["files"],
				loadPage: vi.fn(),
				query: { pageSize: 10, keyword: "report" },
			}),
		);

		expect(mockState.lastDeps).toEqual([
			10,
			"report",
			"files",
			JSON.stringify([10, "report", "files"]),
			null,
		]);
	});

	it("steps back to the previous page when an empty later page is returned", async () => {
		mockState.loading = false;
		mockState.items = ["a"];
		mockState.total = 5;
		const loadPage = vi
			.fn()
			.mockResolvedValueOnce({
				items: ["a"],
				next_cursor: { id: 1, value: "a" },
				total: 5,
			})
			.mockResolvedValueOnce({ items: [], next_cursor: null, total: 5 });
		const { result } = renderHook(() =>
			useManagedAdminList<string, { pageSize: number }, TestCursor>({
				loadPage,
				query: { pageSize: 1 },
			}),
		);
		await act(async () => {
			await mockState.fetcher?.();
		});
		act(() => result.current.goNextPage());
		mockState.items = [];
		await act(async () => {
			await mockState.fetcher?.();
		});
		expect(result.current.currentPage).toBe(1);
	});
});
