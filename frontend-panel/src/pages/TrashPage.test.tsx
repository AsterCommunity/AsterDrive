import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { MemoryRouter, useLocation } from "react-router-dom";
import { beforeEach, describe, expect, it, vi } from "vitest";
import type { FileBrowserContextValue } from "@/components/files/FileBrowserContext";
import { useFileBrowserContext } from "@/components/files/FileBrowserContext";
import { STORAGE_KEYS } from "@/config/app";
import TrashPage from "@/pages/TrashPage";
import { useFileStore } from "@/stores/fileStore";
import { useUploadAreaControlsStore } from "@/stores/uploadAreaControlsStore";

const mockState = vi.hoisted(() => ({
	formatBatchToast: vi.fn(
		(
			_: unknown,
			operation: string,
		): {
			title: string;
			variant: "success" | "error";
			description?: string;
		} => ({
			title: `toast:${operation}`,
			variant: "success",
		}),
	),
	handleApiError: vi.fn(),
	list: vi.fn(),
	listeners: new Set<(event: unknown) => void>(),
	purgeAll: vi.fn(),
	purgeFile: vi.fn(),
	purgeFolder: vi.fn(),
	refreshUser: vi.fn(),
	restoreFile: vi.fn(),
	restoreFolder: vi.fn(),
	selectionShortcuts: vi.fn(),
	toastError: vi.fn(),
	toastSuccess: vi.fn(),
}));

class MockIntersectionObserver {
	static instances: MockIntersectionObserver[] = [];

	disconnect = vi.fn();
	observe = vi.fn();
	root = null;
	rootMargin = "";
	thresholds: number[] = [];
	unobserve = vi.fn();

	private readonly callback: IntersectionObserverCallback;

	constructor(
		callback: IntersectionObserverCallback,
		options: IntersectionObserverInit = {},
	) {
		this.callback = callback;
		this.root = (options.root as Element | Document | null | undefined) ?? null;
		this.rootMargin = options.rootMargin ?? "";
		this.thresholds = Array.isArray(options.threshold)
			? options.threshold
			: options.threshold !== undefined
				? [options.threshold]
				: [];
		MockIntersectionObserver.instances.push(this);
	}

	takeRecords() {
		return [];
	}

	trigger(target: Element, isIntersecting = true) {
		this.callback(
			[
				{
					boundingClientRect: DOMRect.fromRect(),
					intersectionRatio: isIntersecting ? 1 : 0,
					intersectionRect: DOMRect.fromRect(),
					isIntersecting,
					rootBounds: null,
					target,
					time: 0,
				} as IntersectionObserverEntry,
			],
			this as unknown as IntersectionObserver,
		);
	}

	static reset() {
		MockIntersectionObserver.instances = [];
	}
}

vi.mock("react-i18next", () => ({
	useTranslation: () => ({
		t: (key: string, opts?: Record<string, unknown>) => {
			if (key === "selected_count") return `selected:${opts?.count}`;
			if (key === "items_count") return `items:${opts?.count}`;
			if (key === "files:trash_purge_confirm_title") {
				return `purge-title:${opts?.count}`;
			}
			return key;
		},
	}),
}));

vi.mock("sonner", () => ({
	toast: {
		error: (...args: unknown[]) => mockState.toastError(...args),
		success: (...args: unknown[]) => mockState.toastSuccess(...args),
	},
}));

vi.mock("@/components/common/ConfirmDialog", () => ({
	ConfirmDialog: ({
		open,
		title,
		description,
		confirmLabel,
		onConfirm,
		onOpenChange,
	}: {
		open: boolean;
		title: string;
		description: string;
		confirmLabel: string;
		onConfirm: () => void;
		onOpenChange: (open: boolean) => void;
	}) =>
		open ? (
			<div data-testid="confirm-dialog">
				<h2>{title}</h2>
				<p>{description}</p>
				<button type="button" onClick={onConfirm}>
					{confirmLabel}
				</button>
				<button type="button" onClick={() => onOpenChange(false)}>
					close-confirm
				</button>
			</div>
		) : null,
}));

vi.mock("@/components/common/EmptyState", () => ({
	EmptyState: ({
		title,
		description,
	}: {
		title: string;
		description: string;
	}) => <div>{`${title}:${description}`}</div>,
}));

vi.mock("@/components/common/SkeletonFileGrid", () => ({
	SkeletonFileGrid: () => <div>skeleton-grid</div>,
}));

vi.mock("@/components/common/SkeletonFileTable", () => ({
	SkeletonFileTable: () => <div>skeleton-table</div>,
}));

vi.mock("@/components/common/ViewToggle", () => ({
	ViewToggle: ({
		value,
		onChange,
	}: {
		value: string;
		onChange: (value: "grid" | "list") => void;
	}) => (
		<div>
			<div>{`view:${value}`}</div>
			<button type="button" onClick={() => onChange("grid")}>
				grid
			</button>
			<button type="button" onClick={() => onChange("list")}>
				list
			</button>
		</div>
	),
}));

vi.mock("@/components/layout/AppLayout", () => ({
	AppLayout: ({ children }: { children: React.ReactNode }) => (
		<div data-testid="app-layout">{children}</div>
	),
}));

vi.mock("@/components/trash/TrashBatchActionBar", () => ({
	TrashBatchActionBar: ({
		count,
		onRestore,
		onPurge,
		onClearSelection,
	}: {
		count: number;
		onRestore: () => void;
		onPurge: () => void;
		onClearSelection: () => void;
	}) =>
		count > 0 ? (
			<div>
				<div>{`batch-count:${count}`}</div>
				<button type="button" onClick={onRestore}>
					restore-selected
				</button>
				<button type="button" onClick={onPurge}>
					purge-selected
				</button>
				<button type="button" onClick={onClearSelection}>
					clear-selection
				</button>
			</div>
		) : null,
}));

/** FileGrid/FileTable 的渲染细节由它们自己的测试覆盖；
 *  这里只把 browser context 的条目与操作暴露成按钮，验证页面编排。 */
function MockBrowserItems({ ctx }: { ctx: FileBrowserContextValue }) {
	return (
		<div>
			{ctx.folders.map((folder) => (
				<div key={`folder-${folder.id}`}>
					<button
						type="button"
						onClick={() => ctx.onFolderOpen(folder.id, folder.name)}
					>
						{`select:${folder.name}`}
					</button>
					<button
						type="button"
						onClick={() => ctx.onTrashRestore?.("folder", folder.id)}
					>
						{`restore:${folder.name}`}
					</button>
					<button
						type="button"
						onClick={() => ctx.onTrashPurge?.("folder", folder.id)}
					>
						{`purge:${folder.name}`}
					</button>
				</div>
			))}
			{ctx.files.map((file) => (
				<div key={`file-${file.id}`}>
					<button type="button" onClick={() => ctx.onFileClick(file)}>
						{`select:${file.name}`}
					</button>
					<button
						type="button"
						onClick={() => ctx.onTrashRestore?.("file", file.id)}
					>
						{`restore:${file.name}`}
					</button>
					<button
						type="button"
						onClick={() => ctx.onTrashPurge?.("file", file.id)}
					>
						{`purge:${file.name}`}
					</button>
				</div>
			))}
		</div>
	);
}

vi.mock("@/components/files/FileGrid", () => ({
	FileGrid: () => <MockBrowserItems ctx={useFileBrowserContext()} />,
}));

vi.mock("@/components/files/FileTable", () => ({
	FileTable: () => <MockBrowserItems ctx={useFileBrowserContext()} />,
}));

vi.mock("@/components/ui/button", () => ({
	Button: ({
		children,
		type,
		disabled,
		onClick,
		className,
		title,
	}: {
		children: React.ReactNode;
		type?: "button" | "submit";
		disabled?: boolean;
		onClick?: () => void;
		className?: string;
		title?: string;
	}) => (
		<button
			type={type ?? "button"}
			disabled={disabled}
			onClick={onClick}
			className={className}
			title={title}
		>
			{children}
		</button>
	),
}));

vi.mock("@/components/ui/icon", () => ({
	Icon: ({ name }: { name: string }) => <span>{name}</span>,
}));

vi.mock("@/components/ui/item-checkbox", () => ({
	ItemCheckbox: ({
		checked,
		onChange,
	}: {
		checked: boolean;
		onChange: () => void;
	}) => (
		<button
			type="button"
			aria-label={`checkbox:${checked ? "checked" : "unchecked"}`}
			onClick={onChange}
		/>
	),
}));

vi.mock("@/components/ui/scroll-area", () => ({
	ScrollArea: ({
		children,
		className,
		viewportProps,
	}: {
		children: React.ReactNode;
		className?: string;
		viewportProps?: {
			className?: string;
		};
	}) => (
		<div
			className={className}
			data-viewport-class={viewportProps?.className ?? ""}
		>
			{children}
		</div>
	),
}));

vi.mock("@/hooks/useApiError", () => ({
	getApiErrorMessage: (error: Error) => error.message,
	handleApiError: (...args: unknown[]) => mockState.handleApiError(...args),
}));

vi.mock("@/hooks/useSelectionShortcuts", () => ({
	useSelectionShortcuts: (...args: unknown[]) =>
		mockState.selectionShortcuts(...args),
}));

vi.mock("@/lib/formatBatchToast", () => ({
	formatBatchToast: (...args: unknown[]) => mockState.formatBatchToast(...args),
}));

vi.mock("@/lib/storageChangeBus", () => ({
	subscribeStorageChange: (listener: (event: unknown) => void) => {
		mockState.listeners.add(listener);
		return () => {
			mockState.listeners.delete(listener);
		};
	},
}));

vi.mock("@/services/trashService", () => ({
	trashService: {
		list: (...args: unknown[]) => mockState.list(...args),
		purgeAll: (...args: unknown[]) => mockState.purgeAll(...args),
		purgeFile: (...args: unknown[]) => mockState.purgeFile(...args),
		purgeFolder: (...args: unknown[]) => mockState.purgeFolder(...args),
		restoreFile: (...args: unknown[]) => mockState.restoreFile(...args),
		restoreFolder: (...args: unknown[]) => mockState.restoreFolder(...args),
	},
}));

vi.mock("@/stores/authStore", () => ({
	useAuthStore: (
		selector: (state: { refreshUser: typeof mockState.refreshUser }) => unknown,
	) => selector({ refreshUser: mockState.refreshUser }),
}));

const fileItem = {
	created_at: "2026-04-01T00:00:00Z",
	expires_at: "2026-04-08T00:00:00Z",
	id: 1,
	lock_state: { state: "unlocked" },
	mime_type: "application/pdf",
	name: "report.pdf",
	original_path: "/Docs",
	size: 12,
	updated_at: "2026-04-01T00:00:00Z",
} as never;

function folderItem(id: number, name: string, expiresAt: string) {
	return {
		created_at: "2026-04-01T00:00:00Z",
		expires_at: expiresAt,
		id,
		lock_state: { state: "unlocked" },
		name,
		original_path: "/",
		updated_at: "2026-04-01T00:00:00Z",
	} as never;
}

function emptyTrashContents() {
	return {
		files: [],
		files_total: 0,
		folders: [],
		folders_total: 0,
		next_file_cursor: null,
	} as never;
}

function LocationProbe() {
	return <p data-testid="trash-location">{useLocation().pathname}</p>;
}

describe("TrashPage", () => {
	beforeEach(() => {
		localStorage.clear();
		mockState.formatBatchToast.mockClear();
		mockState.handleApiError.mockReset();
		mockState.list.mockReset();
		mockState.listeners.clear();
		mockState.purgeAll.mockReset();
		mockState.purgeFile.mockReset();
		mockState.purgeFolder.mockReset();
		mockState.refreshUser.mockReset();
		mockState.restoreFile.mockReset();
		mockState.restoreFolder.mockReset();
		mockState.selectionShortcuts.mockReset();
		mockState.toastError.mockReset();
		mockState.toastSuccess.mockReset();
		MockIntersectionObserver.reset();
		useFileStore.getState().clearSelection();
		useUploadAreaControlsStore.getState().setUploadPanelPresence({
			open: false,
			visible: false,
		});

		mockState.list.mockResolvedValue(emptyTrashContents());
		mockState.purgeAll.mockResolvedValue({
			display_name: "Empty trash",
		});
		mockState.purgeFile.mockResolvedValue(undefined);
		mockState.purgeFolder.mockResolvedValue(undefined);
		mockState.refreshUser.mockResolvedValue(undefined);
		mockState.restoreFile.mockResolvedValue(undefined);
		mockState.restoreFolder.mockResolvedValue(undefined);
	});

	it("navigates from the recycle bin breadcrumb back to the workspace root", async () => {
		render(
			<MemoryRouter initialEntries={["/trash"]}>
				<LocationProbe />
				<TrashPage />
			</MemoryRouter>,
		);
		await screen.findByText("files:trash_empty_title:files:trash_empty_desc");
		fireEvent.click(screen.getByText("files:root"));
		expect(screen.getByTestId("trash-location")).toHaveTextContent(/^\/$/);
	});

	it("uses the stored grid preference and persists view mode changes", async () => {
		localStorage.setItem(STORAGE_KEYS.trashViewMode, "grid");

		render(
			<MemoryRouter>
				<TrashPage />
			</MemoryRouter>,
		);

		expect(
			await screen.findByText("files:trash_empty_title:files:trash_empty_desc"),
		).toBeInTheDocument();
		expect(screen.getByText("view:grid")).toBeInTheDocument();

		fireEvent.click(screen.getByRole("button", { name: "list" }));

		expect(localStorage.getItem(STORAGE_KEYS.trashViewMode)).toBe("list");
		expect(screen.getByText("view:list")).toBeInTheDocument();
	});

	it("refreshes through the file toolbar and disables refresh while a reload is pending", async () => {
		let resolve: (value: ReturnType<typeof emptyTrashContents>) => void =
			() => {};
		mockState.list
			.mockResolvedValueOnce(emptyTrashContents())
			.mockReturnValueOnce(
				new Promise((done) => {
					resolve = done;
				}),
			);
		render(
			<MemoryRouter>
				<TrashPage />
			</MemoryRouter>,
		);
		const refresh = screen.getByRole("button", { name: "core:refresh" });
		await waitFor(() => expect(refresh).toBeEnabled());
		fireEvent.click(refresh);
		expect(mockState.list).toHaveBeenCalledTimes(2);
		expect(refresh).toBeDisabled();
		fireEvent.click(refresh);
		expect(mockState.list).toHaveBeenCalledTimes(2);
		resolve(emptyTrashContents());
		await waitFor(() => expect(refresh).toBeEnabled());
	});

	it("restores selected items through the batch action bar and reloads the list", async () => {
		mockState.list
			.mockResolvedValueOnce({
				files: [fileItem],
				files_total: 1,
				folders: [],
				folders_total: 0,
				next_file_cursor: null,
			} as never)
			.mockResolvedValueOnce(emptyTrashContents());

		render(
			<MemoryRouter>
				<TrashPage />
			</MemoryRouter>,
		);

		await screen.findByText("select:report.pdf");
		fireEvent.click(screen.getByRole("button", { name: "select:report.pdf" }));

		expect(screen.getByText("batch-count:1")).toBeInTheDocument();
		expect(
			screen.getByText("select:report.pdf").closest(".min-h-0"),
		).toHaveAttribute(
			"data-viewport-class",
			expect.stringContaining("pb-[calc(5.5rem"),
		);
		fireEvent.click(screen.getByRole("button", { name: "restore-selected" }));

		await waitFor(() => {
			expect(mockState.restoreFile).toHaveBeenCalledWith(1);
		});
		expect(mockState.formatBatchToast).toHaveBeenCalledWith(
			expect.any(Function),
			"restore",
			{
				errors: [],
				failed: 0,
				succeeded: 1,
			},
		);
		expect(mockState.toastSuccess).toHaveBeenCalledWith("toast:restore");
		await waitFor(() => {
			expect(mockState.list).toHaveBeenCalledTimes(2);
		});
		expect(mockState.refreshUser).not.toHaveBeenCalled();
	});

	it("restores a single item from the item menu action", async () => {
		mockState.list
			.mockResolvedValueOnce({
				files: [fileItem],
				files_total: 1,
				folders: [],
				folders_total: 0,
				next_file_cursor: null,
			} as never)
			.mockResolvedValueOnce(emptyTrashContents());

		render(
			<MemoryRouter>
				<TrashPage />
			</MemoryRouter>,
		);

		fireEvent.click(
			await screen.findByRole("button", { name: "restore:report.pdf" }),
		);

		await waitFor(() => {
			expect(mockState.restoreFile).toHaveBeenCalledWith(1);
		});
		expect(mockState.toastSuccess).toHaveBeenCalledWith("toast:restore");
	});

	it("preserves the server rejection reason for failed restores", async () => {
		mockState.list.mockResolvedValue({
			files: [fileItem],
			files_total: 1,
			folders: [],
			folders_total: 0,
			next_file_cursor: null,
		});
		mockState.restoreFile.mockRejectedValue(
			new Error("Trash is being emptied"),
		);
		mockState.formatBatchToast.mockReturnValueOnce({
			title: "Restore failed",
			variant: "error",
			description: "Trash is being emptied",
		});
		render(
			<MemoryRouter>
				<TrashPage />
			</MemoryRouter>,
		);
		fireEvent.click(
			await screen.findByRole("button", { name: "restore:report.pdf" }),
		);
		await waitFor(() =>
			expect(mockState.formatBatchToast).toHaveBeenCalledWith(
				expect.any(Function),
				"restore",
				{
					succeeded: 0,
					failed: 1,
					errors: [
						{
							entity_type: "file",
							entity_id: 1,
							error: "Trash is being emptied",
						},
					],
				},
			),
		);
		expect(mockState.list).toHaveBeenCalledTimes(1);
		expect(mockState.toastError).toHaveBeenCalledWith("Restore failed", {
			description: "Trash is being emptied",
		});
		expect(mockState.toastSuccess).not.toHaveBeenCalled();
	});

	it("reports a queued folder restore as task creation and retains the trash item", async () => {
		mockState.list.mockResolvedValue({
			files: [],
			files_total: 0,
			folders: [folderItem(11, "queued", "2026-04-08T00:00:00Z")],
			folders_total: 1,
			next_file_cursor: null,
		});
		mockState.restoreFolder.mockResolvedValue({
			id: 77,
			display_name: "Restore folder tree",
		});
		render(
			<MemoryRouter>
				<TrashPage />
			</MemoryRouter>,
		);
		fireEvent.click(
			await screen.findByRole("button", { name: "restore:queued" }),
		);
		await waitFor(() =>
			expect(mockState.toastSuccess).toHaveBeenCalledWith(
				"tasks:task_created_success",
				{ description: "Restore folder tree" },
			),
		);
		expect(mockState.formatBatchToast).not.toHaveBeenCalled();
		expect(mockState.list).toHaveBeenCalledTimes(1);
		expect(
			screen.getByRole("button", { name: "restore:queued" }),
		).toBeInTheDocument();
	});

	it("counts completed restores separately from queued folder tasks", async () => {
		mockState.list.mockResolvedValue({
			files: [fileItem],
			files_total: 1,
			folders: [folderItem(11, "queued", "2026-04-08T00:00:00Z")],
			folders_total: 1,
			next_file_cursor: null,
		});
		mockState.restoreFolder.mockResolvedValue({
			id: 77,
			display_name: "Restore folder tree",
		});
		render(
			<MemoryRouter>
				<TrashPage />
			</MemoryRouter>,
		);
		fireEvent.click(
			await screen.findByRole("button", { name: "select:queued" }),
		);
		fireEvent.click(screen.getByRole("button", { name: "select:report.pdf" }));
		fireEvent.click(screen.getByRole("button", { name: "restore-selected" }));
		await waitFor(() =>
			expect(mockState.formatBatchToast).toHaveBeenCalledWith(
				expect.any(Function),
				"restore",
				{ succeeded: 1, failed: 0, errors: [] },
			),
		);
		expect(mockState.toastSuccess).toHaveBeenCalledWith(
			"tasks:task_created_success",
			{ description: "Restore folder tree" },
		);
		expect(mockState.toastSuccess).toHaveBeenCalledWith("toast:restore");
		expect(mockState.toastSuccess).toHaveBeenCalledTimes(2);
		expect(mockState.toastError).not.toHaveBeenCalled();
		await waitFor(() => expect(mockState.list).toHaveBeenCalledTimes(2));
	});

	it("counts rejected restores separately from queued folder tasks", async () => {
		mockState.list.mockResolvedValue({
			files: [fileItem],
			files_total: 1,
			folders: [folderItem(11, "queued", "2026-04-08T00:00:00Z")],
			folders_total: 1,
			next_file_cursor: null,
		});
		mockState.restoreFile.mockRejectedValue(
			new Error("Trash is being emptied"),
		);
		mockState.restoreFolder.mockResolvedValue({
			id: 77,
			display_name: "Restore folder tree",
		});
		mockState.formatBatchToast.mockReturnValueOnce({
			title: "Restore failed",
			variant: "error",
			description: "Trash is being emptied",
		});
		render(
			<MemoryRouter>
				<TrashPage />
			</MemoryRouter>,
		);
		fireEvent.click(
			await screen.findByRole("button", { name: "select:queued" }),
		);
		fireEvent.click(screen.getByRole("button", { name: "select:report.pdf" }));
		fireEvent.click(screen.getByRole("button", { name: "restore-selected" }));
		await waitFor(() =>
			expect(mockState.formatBatchToast).toHaveBeenCalledWith(
				expect.any(Function),
				"restore",
				{
					succeeded: 0,
					failed: 1,
					errors: [
						{
							entity_type: "file",
							entity_id: 1,
							error: "Trash is being emptied",
						},
					],
				},
			),
		);
		expect(mockState.toastSuccess).toHaveBeenCalledTimes(1);
		expect(mockState.toastSuccess).toHaveBeenCalledWith(
			"tasks:task_created_success",
			{ description: "Restore folder tree" },
		);
		expect(mockState.toastError).toHaveBeenCalledWith("Restore failed", {
			description: "Trash is being emptied",
		});
		expect(mockState.list).toHaveBeenCalledTimes(1);
	});

	it("asks for confirmation before purging a single item", async () => {
		mockState.list
			.mockResolvedValueOnce({
				files: [fileItem],
				files_total: 1,
				folders: [],
				folders_total: 0,
				next_file_cursor: null,
			} as never)
			.mockResolvedValueOnce(emptyTrashContents());

		render(
			<MemoryRouter>
				<TrashPage />
			</MemoryRouter>,
		);

		fireEvent.click(
			await screen.findByRole("button", { name: "purge:report.pdf" }),
		);

		expect(await screen.findByText("purge-title:1")).toBeInTheDocument();
		expect(mockState.purgeFile).not.toHaveBeenCalled();

		fireEvent.click(
			screen.getByRole("button", { name: "files:trash_delete_permanently" }),
		);

		await waitFor(() => {
			expect(mockState.purgeFile).toHaveBeenCalledWith(1);
		});
		await waitFor(() => {
			expect(mockState.refreshUser).toHaveBeenCalledWith({
				fields: ["quota"],
			});
		});
	});

	it("reserves bottom space when the collapsed upload panel is visible", async () => {
		useUploadAreaControlsStore.getState().setUploadPanelPresence({
			open: false,
			visible: true,
		});
		mockState.list.mockResolvedValueOnce({
			files: [fileItem],
			files_total: 1,
			folders: [],
			folders_total: 0,
			next_file_cursor: null,
		} as never);

		render(
			<MemoryRouter>
				<TrashPage />
			</MemoryRouter>,
		);

		await screen.findByText("select:report.pdf");

		expect(
			screen.getByText("select:report.pdf").closest(".min-h-0"),
		).toHaveAttribute(
			"data-viewport-class",
			expect.stringContaining(
				"pb-[calc(var(--bottom-right-activity-shell-height,0px)+2rem",
			),
		);
	});

	it("reserves expanded bottom space when the upload panel is open", async () => {
		useUploadAreaControlsStore.getState().setUploadPanelPresence({
			open: true,
			visible: true,
		});
		mockState.list.mockResolvedValueOnce({
			files: [fileItem],
			files_total: 1,
			folders: [],
			folders_total: 0,
			next_file_cursor: null,
		} as never);

		render(
			<MemoryRouter>
				<TrashPage />
			</MemoryRouter>,
		);

		await screen.findByText("select:report.pdf");

		expect(
			screen.getByText("select:report.pdf").closest(".min-h-0"),
		).toHaveAttribute(
			"data-viewport-class",
			expect.stringContaining(
				"pb-[calc(var(--bottom-right-activity-shell-height,0px)+2rem",
			),
		);
	});

	it("confirms and schedules trash purge without reloading before completion", async () => {
		mockState.list
			.mockResolvedValueOnce({
				files: [fileItem],
				files_total: 1,
				folders: [],
				folders_total: 0,
				next_file_cursor: null,
			} as never)
			.mockResolvedValueOnce(emptyTrashContents());

		render(
			<MemoryRouter>
				<TrashPage />
			</MemoryRouter>,
		);

		await screen.findByRole("button", { name: "select:report.pdf" });
		fireEvent.click(screen.getByRole("button", { name: /admin:empty_trash/i }));

		expect(await screen.findByText("are_you_sure")).toBeInTheDocument();
		fireEvent.click(screen.getByRole("button", { name: "admin:empty_trash" }));

		await waitFor(() => {
			expect(mockState.purgeAll).toHaveBeenCalledTimes(1);
		});
		expect(mockState.toastSuccess).toHaveBeenCalledWith(
			"tasks:task_created_success",
			{
				description: "Empty trash",
			},
		);
		expect(mockState.list).toHaveBeenCalledTimes(1);
		await waitFor(() => {
			expect(mockState.refreshUser).not.toHaveBeenCalled();
		});
	});

	it.each(["sync.required", "trash.purged_all"] as const)(
		"reloads trash contents and quota when a %s event arrives",
		async (kind) => {
			mockState.list
				.mockResolvedValueOnce({
					files: [fileItem],
					files_total: 1,
					folders: [],
					folders_total: 0,
					next_file_cursor: null,
				} as never)
				.mockResolvedValueOnce(emptyTrashContents());

			render(
				<MemoryRouter>
					<TrashPage />
				</MemoryRouter>,
			);

			await screen.findByText("select:report.pdf");

			for (const listener of mockState.listeners) {
				listener({
					kind,
					workspace: { kind: "personal" },
					file_ids: [],
					folder_ids: [],
					affected_parent_ids: [],
					root_affected: false,
					affects_quota: true,
					storage_delta: null,
					at: "2026-05-19T00:00:00Z",
				});
			}

			await waitFor(() => {
				expect(mockState.list).toHaveBeenCalledTimes(2);
			});
			expect(mockState.refreshUser).toHaveBeenCalledWith({ fields: ["quota"] });
		},
	);

	it("ignores storage events that do not require a full sync", async () => {
		mockState.list.mockResolvedValueOnce({
			files: [fileItem],
			files_total: 1,
			folders: [],
			folders_total: 0,
			next_file_cursor: null,
		} as never);

		render(
			<MemoryRouter>
				<TrashPage />
			</MemoryRouter>,
		);

		await screen.findByText("select:report.pdf");

		for (const listener of mockState.listeners) {
			listener({
				kind: "file.trashed",
				workspace: { kind: "personal" },
				file_ids: [1],
				folder_ids: [],
				affected_parent_ids: [],
				root_affected: false,
				affects_quota: true,
				storage_delta: null,
				at: "2026-05-19T00:00:00Z",
			});
		}

		await waitFor(() => {
			expect(mockState.list).toHaveBeenCalledTimes(1);
		});
		expect(mockState.refreshUser).not.toHaveBeenCalled();
	});

	it("skips concurrent sync.required reloads while one is in flight", async () => {
		let resolveReload:
			| ((value: ReturnType<typeof emptyTrashContents>) => void)
			| null = null;
		mockState.list
			.mockResolvedValueOnce({
				files: [fileItem],
				files_total: 1,
				folders: [],
				folders_total: 0,
				next_file_cursor: null,
			} as never)
			.mockImplementationOnce(
				() =>
					new Promise((resolve) => {
						resolveReload = resolve;
					}) as never,
			);

		render(
			<MemoryRouter>
				<TrashPage />
			</MemoryRouter>,
		);

		await screen.findByText("select:report.pdf");

		const event = {
			kind: "sync.required",
			workspace: { kind: "personal" },
			file_ids: [],
			folder_ids: [],
			affected_parent_ids: [],
			root_affected: false,
			affects_quota: true,
			storage_delta: null,
			at: "2026-05-19T00:00:00Z",
		};
		for (const listener of mockState.listeners) {
			listener(event);
			listener(event);
		}

		await waitFor(() => {
			expect(mockState.list).toHaveBeenCalledTimes(2);
		});
		expect(mockState.refreshUser).toHaveBeenCalledTimes(1);

		resolveReload?.(emptyTrashContents());

		await waitFor(() => {
			expect(screen.queryByText("select:report.pdf")).not.toBeInTheDocument();
		});
	});

	it("queues trash.purged_all received during an active reload", async () => {
		let resolveReload:
			| ((value: ReturnType<typeof emptyTrashContents>) => void)
			| null = null;
		mockState.list
			.mockResolvedValueOnce({
				files: [fileItem],
				files_total: 1,
				folders: [],
				folders_total: 0,
				next_file_cursor: null,
			} as never)
			.mockImplementationOnce(
				() =>
					new Promise((resolve) => {
						resolveReload = resolve;
					}) as never,
			)
			.mockResolvedValueOnce(emptyTrashContents());

		render(
			<MemoryRouter>
				<TrashPage />
			</MemoryRouter>,
		);
		await screen.findByText("select:report.pdf");

		for (const listener of mockState.listeners) {
			listener({ kind: "sync.required" });
			listener({ kind: "trash.purged_all" });
			listener({ kind: "trash.purged_all" });
		}

		await waitFor(() => {
			expect(mockState.list).toHaveBeenCalledTimes(2);
		});
		resolveReload?.(emptyTrashContents());

		await waitFor(() => {
			expect(mockState.list).toHaveBeenCalledTimes(3);
		});
		expect(mockState.refreshUser).toHaveBeenCalledTimes(2);
	});

	it("shows the server total even when only the first trash page is loaded", async () => {
		mockState.list.mockResolvedValueOnce({
			files: [fileItem],
			files_total: 150,
			folders: [],
			folders_total: 2,
			next_file_cursor: {
				expires_at: "2026-04-08T00:00:00Z",
				id: 1,
			},
		} as never);

		render(
			<MemoryRouter>
				<TrashPage />
			</MemoryRouter>,
		);

		expect(await screen.findByText("items:152")).toBeInTheDocument();
		expect(screen.queryByText("items:1")).not.toBeInTheDocument();
	});

	it("loads additional folders when the first trash page has more folders but no more files", async () => {
		const originalIntersectionObserver = window.IntersectionObserver;
		Object.defineProperty(window, "IntersectionObserver", {
			writable: true,
			value: MockIntersectionObserver,
		});

		try {
			mockState.list
				.mockResolvedValueOnce({
					files: [],
					files_total: 0,
					folders: [folderItem(11, "folder-a", "2026-04-08T00:00:00Z")],
					folders_total: 2,
					next_file_cursor: null,
					next_folder_cursor: {
						expires_at: "2026-04-08T00:00:00Z",
						id: 11,
					},
				} as never)
				.mockResolvedValueOnce({
					files: [],
					files_total: 0,
					folders: [folderItem(12, "folder-b", "2026-04-07T00:00:00Z")],
					folders_total: 2,
					next_file_cursor: null,
					next_folder_cursor: null,
				} as never);

			render(
				<MemoryRouter>
					<TrashPage />
				</MemoryRouter>,
			);

			await screen.findByText("select:folder-a");
			await waitFor(() => {
				expect(MockIntersectionObserver.instances).toHaveLength(1);
			});

			const observer = MockIntersectionObserver.instances[0];
			const target = observer?.observe.mock.calls[0]?.[0] as
				| Element
				| undefined;
			expect(target).toBeInstanceOf(HTMLElement);

			if (observer && target) {
				observer.trigger(target);
			}

			await screen.findByText("select:folder-b");
			expect(mockState.list).toHaveBeenLastCalledWith({
				file_after_expires_at: undefined,
				file_after_id: undefined,
				file_limit: 0,
				folder_after_expires_at: "2026-04-08T00:00:00Z",
				folder_after_id: 11,
				folder_limit: 1000,
			});
		} finally {
			Object.defineProperty(window, "IntersectionObserver", {
				writable: true,
				value: originalIntersectionObserver,
			});
		}
	});
});
