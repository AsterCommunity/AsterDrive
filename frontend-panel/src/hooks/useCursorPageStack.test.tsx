import { act, renderHook } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import { useCursorPageStack } from "@/hooks/useCursorPageStack";

describe("useCursorPageStack", () => {
	it("pushes next cursors, pops back to earlier ones, and stays put on the last page", () => {
		const { result } = renderHook(() => useCursorPageStack("query"));

		expect(result.current.cursor).toBeUndefined();
		expect(result.current.pageNumber).toBe(1);
		expect(result.current.hasPreviousPage).toBe(false);

		act(() => result.current.goToNextPage("cursor-2"));
		act(() => result.current.goToNextPage("cursor-3"));
		expect(result.current.cursor).toBe("cursor-3");
		expect(result.current.pageNumber).toBe(3);

		act(() => result.current.goToNextPage(null));
		expect(result.current.cursor).toBe("cursor-3");

		act(() => result.current.goToPreviousPage());
		expect(result.current.cursor).toBe("cursor-2");
		expect(result.current.hasPreviousPage).toBe(true);

		act(() => result.current.goToPreviousPage());
		expect(result.current.cursor).toBeUndefined();
		expect(result.current.hasPreviousPage).toBe(false);

		act(() => result.current.goToPreviousPage());
		expect(result.current.cursor).toBeUndefined();
		expect(result.current.pageNumber).toBe(1);
	});

	it("restarts at the first page when the reset key changes", () => {
		const { result, rerender } = renderHook(
			({ resetKey }) => useCursorPageStack(resetKey),
			{ initialProps: { resetKey: "sort=created_at" } },
		);

		act(() => result.current.goToNextPage("cursor-2"));
		expect(result.current.cursor).toBe("cursor-2");

		rerender({ resetKey: "sort=action" });
		expect(result.current.cursor).toBeUndefined();
		expect(result.current.pageNumber).toBe(1);

		act(() => result.current.goToNextPage("cursor-action-2"));
		expect(result.current.cursor).toBe("cursor-action-2");
		expect(result.current.pageNumber).toBe(2);

		// Returning to an earlier key does not revive its old stack.
		rerender({ resetKey: "sort=created_at" });
		expect(result.current.cursor).toBeUndefined();
	});
});
