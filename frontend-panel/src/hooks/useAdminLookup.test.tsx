import { act, renderHook, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { AdminLookupProvider } from "@/components/admin/AdminLookupProvider";
import { useAdminLookup } from "@/hooks/useAdminLookup";

const mocks = vi.hoisted(() => ({ get: vi.fn(), search: vi.fn() }));
vi.mock("@/services/adminLookupService", () => ({ adminLookupService: mocks }));
const renderLookupHook: typeof renderHook = (callback, options) =>
	renderHook(callback, { ...options, wrapper: AdminLookupProvider });
beforeEach(() => {
	mocks.get.mockReset();
	mocks.search.mockReset();
});
describe("useAdminLookup", () => {
	it("retries failed searches and clears a selected identity without leaking it into later pages", async () => {
		const selected = { id: 99, label: "Archive", description: "#99" };
		mocks.get.mockResolvedValue(selected);
		mocks.search
			.mockRejectedValueOnce(new Error("offline"))
			.mockResolvedValue({ items: [selected], nextCursor: null, total: 1 });
		const { result, rerender } = renderLookupHook(
			({ value }) => useAdminLookup("policies", value, true),
			{ initialProps: { value: 99 as number | undefined } },
		);
		await waitFor(() => expect(result.current.failed).toBe(true));
		act(() => result.current.retry());
		await waitFor(() => expect(result.current.failed).toBe(false));
		await waitFor(() => expect(result.current.options).toEqual([selected]));
		act(() => result.current.rememberSelection(selected));
		expect(result.current.selected).toEqual(selected);
		rerender({ value: undefined });
		expect(result.current.selected).toBeNull();
		expect(result.current.selectedLoading).toBe(false);
	});
	it("keeps a failed selected identity retryable after a successful search", async () => {
		const selected = { id: 99, label: "Archive", description: "#99" };
		mocks.get
			.mockRejectedValueOnce(new Error("offline"))
			.mockResolvedValue(selected);
		mocks.search.mockResolvedValue({ items: [], nextCursor: null, total: 0 });
		const { result, rerender } = renderLookupHook(
			({ open }) => useAdminLookup("policies", 99, open),
			{ initialProps: { open: false } },
		);
		await waitFor(() => expect(result.current.failed).toBe(true));
		rerender({ open: true });
		await waitFor(() => expect(result.current.loading).toBe(false));
		expect(result.current.failed).toBe(true);
		act(() => result.current.retry());
		await waitFor(() => expect(result.current.selected).toEqual(selected));
		expect(result.current.failed).toBe(false);
	});
	it("restores a selected label outside the loaded page and preserves remote pagination", async () => {
		const selected = { id: 99, label: "Archive", description: "#99" };
		mocks.get.mockResolvedValue(selected);
		mocks.search
			.mockResolvedValueOnce({
				items: [{ id: 1, label: "First", description: "#1" }],
				nextCursor: { id: 1, value: "1" },
				total: 2,
			})
			.mockResolvedValueOnce({
				items: [{ id: 2, label: "Second", description: "#2" }],
				nextCursor: null,
				total: 2,
			});
		const { result } = renderLookupHook(() =>
			useAdminLookup("policies", 99, true),
		);
		await waitFor(() => expect(result.current.loading).toBe(false));
		expect(result.current.selected).toEqual(selected);
		expect(result.current.options.map((item) => item.id)).toEqual([99, 1]);
		act(() => result.current.loadMore());
		await waitFor(() => expect(result.current.options).toHaveLength(3));
		expect(mocks.search).toHaveBeenLastCalledWith(
			"policies",
			"",
			{ id: 1, value: "1" },
			expect.any(AbortSignal),
		);
		expect(result.current.hasMore).toBe(false);
	});
	it("reuses a completed search across close/reopen and fetches again after retry", async () => {
		mocks.search.mockResolvedValue({
			items: [{ id: 1, label: "First", description: "#1" }],
			nextCursor: { id: 1, value: "1" },
			total: 1,
		});
		const { result, rerender } = renderLookupHook(
			({ open }) => useAdminLookup("users", undefined, open),
			{ initialProps: { open: true } },
		);
		await waitFor(() => expect(result.current.loading).toBe(false));
		rerender({ open: false });
		rerender({ open: true });
		await waitFor(() => expect(result.current.loading).toBe(false));
		expect(mocks.search).toHaveBeenCalledTimes(1);
		act(() => result.current.retry());
		await waitFor(() => expect(mocks.search).toHaveBeenCalledTimes(2));
		rerender({ open: false });
		rerender({ open: true });
		await waitFor(() => expect(result.current.loading).toBe(false));
		expect(mocks.search).toHaveBeenCalledTimes(2);
	});

	it("aborts stale requests on typing, closing and unmount and ignores late results", async () => {
		let finish!: (value: unknown) => void;
		mocks.search
			.mockImplementationOnce(
				() =>
					new Promise((resolve) => {
						finish = resolve;
					}),
			)
			.mockImplementation(() => new Promise(() => {}));
		const { result, rerender, unmount } = renderLookupHook(
			({ open }) => useAdminLookup("users", undefined, open),
			{ initialProps: { open: true } },
		);
		const firstSignal = mocks.search.mock.calls[0]?.[3] as AbortSignal;
		act(() => result.current.setSearch("new"));
		expect(firstSignal.aborted).toBe(true);
		await act(async () =>
			finish({ items: [{ id: 1, label: "stale", description: "" }], total: 1 }),
		);
		expect(result.current.options).toEqual([]);
		await waitFor(() => expect(mocks.search).toHaveBeenCalledTimes(2));
		const signal = mocks.search.mock.calls[1]?.[3] as AbortSignal;
		rerender({ open: false });
		expect(signal.aborted).toBe(true);
		rerender({ open: true });
		const finalSignal = mocks.search.mock.lastCall?.[3] as AbortSignal;
		unmount();
		expect(finalSignal.aborted).toBe(true);
	});
});
