import {
	act,
	fireEvent,
	render,
	screen,
	waitFor,
} from "@testing-library/react";
import { useEffect, useState } from "react";
import { MemoryRouter, useLocation, useNavigate } from "react-router-dom";
import { beforeEach, describe, expect, it, vi } from "vitest";
import AdminFilesPage from "@/pages/admin/AdminFilesPage";
import type {
	AdminFileBlobDetail,
	AdminFileBlobInfo,
	AdminFileDetail,
	AdminFileInfo,
	UserSummary,
} from "@/types/api";

const mockState = vi.hoisted(() => ({
	createBlobMaintenanceTask: vi.fn(),
	getBlob: vi.fn(),
	getFile: vi.fn(),
	handleApiError: vi.fn(),
	listBlobs: vi.fn(),
	listFiles: vi.fn(),
}));

vi.mock("@/components/admin/AdminSearchFilter", () => ({
	AdminSearchFilter: ({
		label,
		value,
		onChange,
	}: {
		label: string;
		value?: number;
		onChange: (value?: number) => void;
	}) => (
		<select
			aria-label={label}
			value={value ?? ""}
			onChange={(event) =>
				onChange(event.target.value ? Number(event.target.value) : undefined)
			}
		>
			<option value="">All</option>
			<option value="3">Archive policy</option>
			<option value="9">Root user</option>
			<option value="42">Other user</option>
		</select>
	),
}));

vi.mock("react-i18next", () => ({
	useTranslation: () => ({
		t: (key: string, options?: Record<string, unknown>) => {
			if (key === "page_size_option") return `size:${options?.count}`;
			return key;
		},
	}),
}));

vi.mock("@/components/admin/AdminPagination", () => ({
	AdminPagination: ({
		currentPage,
		nextDisabled,
		onNext,
		onPageSizeChange,
		onPrevious,
		pageSizeOptions,
		prevDisabled,
		total,
		totalPages,
	}: {
		currentPage: number;
		nextDisabled: boolean;
		onNext: () => void;
		onPageSizeChange: (value: string | null) => void;
		onPrevious: () => void;
		pageSizeOptions: Array<{ label: string; value: string }>;
		prevDisabled: boolean;
		total: number;
		totalPages: number;
	}) => (
		<div>
			<div>{`pagination:${currentPage}/${totalPages}/${total}`}</div>
			<button type="button" disabled={prevDisabled} onClick={onPrevious}>
				prev
			</button>
			<button type="button" disabled={nextDisabled} onClick={onNext}>
				next
			</button>
			{pageSizeOptions.map((option) => (
				<button
					key={option.value}
					type="button"
					onClick={() => onPageSizeChange(option.value)}
				>
					{option.label}
				</button>
			))}
		</div>
	),
}));

vi.mock("@/components/common/AdminTable", () => ({
	ADMIN_INTERACTIVE_TABLE_ROW_CLASS: "interactive-row",
	ADMIN_TABLE_BADGE_CELL_CLASS: "badge-cell",
	ADMIN_TABLE_MONO_TEXT_CLASS: "mono-cell",
	ADMIN_TABLE_STACKED_CELL_CLASS: "stacked-cell",
	ADMIN_TABLE_TEXT_CELL_CLASS: "text-cell",
	AdminSortableTableHead: ({
		children,
		onSortChange,
		sortKey,
	}: {
		children: React.ReactNode;
		onSortChange: (sortBy: string, sortOrder: "asc" | "desc") => void;
		sortKey: string;
	}) => (
		<th>
			<button type="button" onClick={() => onSortChange(sortKey, "asc")}>
				{children}
			</button>
		</th>
	),
	AdminTableCell: ({
		children,
		onClick,
	}: {
		children: React.ReactNode;
		onClick?: (event: { stopPropagation: () => void }) => void;
	}) => (
		<td
			onClick={() => onClick?.({ stopPropagation: vi.fn() })}
			onKeyDown={() => undefined}
		>
			{children}
		</td>
	),
	AdminTableHead: ({ children }: { children: React.ReactNode }) => (
		<th>{children}</th>
	),
	AdminTableHeader: ({ children }: { children: React.ReactNode }) => (
		<thead>{children}</thead>
	),
	AdminTableRow: ({
		children,
		onClick,
		onKeyDown,
		tabIndex,
	}: {
		children: React.ReactNode;
		onClick?: () => void;
		onKeyDown?: (event: {
			key: string;
			preventDefault: () => void;
			stopPropagation: () => void;
		}) => void;
		tabIndex?: number;
	}) => (
		<tr
			onClick={onClick}
			onKeyDown={(event) =>
				onKeyDown?.({
					key: event.key,
					preventDefault: vi.fn(),
					stopPropagation: vi.fn(),
				})
			}
			tabIndex={tabIndex}
		>
			{children}
		</tr>
	),
}));

vi.mock("@/components/common/AdminTableList", () => ({
	AdminTableList: ({
		emptyDescription,
		emptyTitle,
		headerRow,
		items,
		loading,
		renderRow,
	}: {
		emptyDescription: string;
		emptyTitle: string;
		headerRow: React.ReactNode;
		items: unknown[];
		loading: boolean;
		renderRow: (item: never) => React.ReactNode;
	}) =>
		loading ? (
			<div>loading</div>
		) : items.length === 0 ? (
			<div>{`${emptyTitle}:${emptyDescription}`}</div>
		) : (
			<table>
				{headerRow}
				<tbody>{items.map((item) => renderRow(item as never))}</tbody>
			</table>
		),
}));

vi.mock("@/components/common/ConfirmDialog", () => ({
	ConfirmDialog: ({
		confirmLabel,
		description,
		onConfirm,
		onOpenChange,
		open,
		title,
	}: {
		confirmLabel?: string;
		description?: string;
		onConfirm: () => void;
		onOpenChange?: (open: boolean) => void;
		open: boolean;
		title: string;
	}) =>
		open ? (
			<div>
				<h2>{title}</h2>
				{description ? <p>{description}</p> : null}
				<button type="button" onClick={() => onOpenChange?.(false)}>
					close-confirm
				</button>
				<button type="button" onClick={onConfirm}>
					{confirmLabel ?? "confirm"}
				</button>
			</div>
		) : null,
}));

vi.mock("@/components/layout/AdminLayout", () => ({
	AdminLayout: ({ children }: { children: React.ReactNode }) => (
		<div>{children}</div>
	),
}));

vi.mock("@/components/layout/AdminPageHeader", () => ({
	AdminPageHeader: ({
		actions,
		description,
		title,
		toolbar,
	}: {
		actions?: React.ReactNode;
		description: string;
		title: string;
		toolbar?: React.ReactNode;
	}) => (
		<header>
			<h1>{title}</h1>
			<p>{description}</p>
			<div>{actions}</div>
			<div>{toolbar}</div>
		</header>
	),
}));

vi.mock("@/components/layout/AdminPageShell", () => ({
	AdminPageShell: ({ children }: { children: React.ReactNode }) => (
		<div>{children}</div>
	),
}));

vi.mock("@/components/ui/badge", () => ({
	Badge: ({ children }: { children: React.ReactNode; variant?: string }) => (
		<span>{children}</span>
	),
}));

vi.mock("@/components/ui/button", () => ({
	Button: ({
		children,
		disabled,
		onClick,
		type,
	}: {
		children: React.ReactNode;
		disabled?: boolean;
		onClick?: () => void;
		type?: "button" | "submit";
	}) => (
		<button type={type ?? "button"} disabled={disabled} onClick={onClick}>
			{children}
		</button>
	),
}));

vi.mock("@/components/ui/dialog", () => ({
	Dialog: ({
		children,
		onOpenChange,
		open,
	}: {
		children: React.ReactNode;
		onOpenChange?: (open: boolean) => void;
		open: boolean;
	}) =>
		open ? (
			<div>
				{children}
				<button type="button" onClick={() => onOpenChange?.(false)}>
					close
				</button>
			</div>
		) : null,
	DialogContent: ({ children }: { children: React.ReactNode }) => (
		<div>{children}</div>
	),
	DialogHeader: ({ children }: { children: React.ReactNode }) => (
		<div>{children}</div>
	),
	DialogTitle: ({ children }: { children: React.ReactNode }) => (
		<h2>{children}</h2>
	),
}));

vi.mock("@/components/ui/dropdown-menu", () => ({
	DropdownMenu: ({ children }: { children: React.ReactNode }) => (
		<div>{children}</div>
	),
	DropdownMenuContent: ({ children }: { children: React.ReactNode }) => (
		<div>{children}</div>
	),
	DropdownMenuItem: ({
		children,
		onClick,
	}: {
		children: React.ReactNode;
		onClick?: () => void;
	}) => (
		<button type="button" onClick={onClick}>
			{children}
		</button>
	),
	DropdownMenuTrigger: ({ render }: { render: React.ReactNode }) => render,
}));

vi.mock("@/components/ui/icon", () => ({
	Icon: ({ name }: { name: string }) => <span>{name}</span>,
}));

vi.mock("@/components/ui/input", () => ({
	Input: ({
		className,
		onChange,
		placeholder,
		value,
	}: {
		className?: string;
		onChange?: (event: { target: { value: string } }) => void;
		placeholder?: string;
		value?: string;
	}) => (
		<input
			className={className}
			placeholder={placeholder}
			value={value}
			onChange={(event) =>
				onChange?.({ target: { value: event.target.value } })
			}
		/>
	),
}));

vi.mock("@/components/ui/select", () => {
	const { createContext, useContext } =
		require("react") as typeof import("react");

	const SelectContext = createContext<{
		onValueChange?: (value: string) => void;
	}>({});

	return {
		Select: ({
			children,
			onValueChange,
			value,
		}: {
			children: React.ReactNode;
			onValueChange?: (value: string) => void;
			value?: string;
		}) => (
			<SelectContext.Provider value={{ onValueChange }}>
				<div>
					<div>{`select:${value}`}</div>
					{children}
				</div>
			</SelectContext.Provider>
		),
		SelectContent: ({ children }: { children: React.ReactNode }) => (
			<div>{children}</div>
		),
		SelectItem: ({
			children,
			value,
		}: {
			children: React.ReactNode;
			value: string;
		}) => {
			const context = useContext(SelectContext);

			return (
				<button
					type="button"
					aria-label={`select:${value}`}
					onClick={() => context.onValueChange?.(value)}
				>
					{children}
				</button>
			);
		},
		SelectTrigger: ({ children }: { children: React.ReactNode }) => (
			<div>{children}</div>
		),
		SelectValue: ({ children }: { children?: React.ReactNode }) => (
			<span>{children ?? "select-value"}</span>
		),
	};
});

vi.mock("@/hooks/useApiError", () => ({
	handleApiError: (...args: unknown[]) => mockState.handleApiError(...args),
}));

vi.mock("@/hooks/useApiList", () => ({
	useApiList: (loader: () => Promise<{ items: unknown[]; total: number }>) => {
		const [items, setItems] = useState<unknown[]>([]);
		const [total, setTotal] = useState(0);
		const [loading, setLoading] = useState(true);

		useEffect(() => {
			let active = true;
			setLoading(true);
			void loader().then((page) => {
				if (!active) return;
				setItems(page.items);
				setTotal(page.total);
				setLoading(false);
			});
			return () => {
				active = false;
			};
		}, [loader]);

		return {
			items,
			loading,
			reload: async () => {
				const page = await loader();
				setItems(page.items);
				setTotal(page.total);
			},
			total,
		};
	},
}));

vi.mock("@/hooks/usePageTitle", () => ({
	usePageTitle: () => undefined,
}));

vi.mock("@/lib/format", () => ({
	formatBytes: (value: number) => `bytes:${value}`,
	formatDateAbsoluteWithOffset: (value: string) => `date:${value}`,
}));

vi.mock("@/services/adminService", () => ({
	adminFileService: {
		createBlobMaintenanceTask: (...args: unknown[]) =>
			mockState.createBlobMaintenanceTask(...args),
		getBlob: (...args: unknown[]) => mockState.getBlob(...args),
		getFile: (...args: unknown[]) => mockState.getFile(...args),
		listBlobs: (...args: unknown[]) => mockState.listBlobs(...args),
		listFiles: (...args: unknown[]) => mockState.listFiles(...args),
	},
}));

function createUserSummary(overrides: Partial<UserSummary> = {}): UserSummary {
	return {
		id: 1,
		profile: {
			avatar: {
				source: "none",
				url_1024: null,
				url_512: null,
				version: 0,
			},
			display_name: "Root User",
		},
		username: "root",
		...overrides,
	};
}

function createFile(overrides: Partial<AdminFileInfo> = {}): AdminFileInfo {
	return {
		blob: {
			hash: "abcdef1234567890abcdef",
			id: 9,
			policy_id: 3,
			size: 4096,
			storage_path: "ab/cd/abcdef",
		},
		blob_id: 9,
		compound_extension: null,
		created_at: "2026-05-01T00:00:00Z",
		created_by: createUserSummary(),
		created_by_user_id: 1,
		created_by_username: "root",
		deleted_at: null,
		extension: "txt",
		file_category: "text",
		folder_id: 2,
		id: 21,
		lock_state: { state: "unlocked" },
		mime_type: "text/plain",
		name: "report.txt",
		owner_user_id: 1,
		size: 4096,
		team_id: null,
		updated_at: "2026-05-01T01:00:00Z",
		...overrides,
	};
}

function createFileDetail(
	overrides: Partial<AdminFileDetail> = {},
): AdminFileDetail {
	return {
		...createFile(),
		versions: [
			{
				blob: {
					hash: "version-hash",
					id: 10,
					policy_id: 3,
					size: 1024,
					storage_path: "ve/rs/version-hash",
				},
				blob_id: 10,
				created_at: "2026-05-01T00:30:00Z",
				file_id: 21,
				id: 44,
				size: 1024,
				version: 2,
			},
		],
		...overrides,
	};
}

function createBlob(
	overrides: Partial<AdminFileBlobInfo> = {},
): AdminFileBlobInfo {
	return {
		actual_ref_count: 2,
		created_at: "2026-05-01T00:00:00Z",
		file_ref_count: 1,
		hash: "fedcba9876543210fedcba",
		hash_kind: "content_sha256",
		health: "healthy",
		id: 31,
		policy_id: 4,
		ref_count: 2,
		size: 8192,
		storage_path: "fe/dc/fedcba",
		thumbnail_path: null,
		thumbnail_processor: null,
		thumbnail_version: null,
		updated_at: "2026-05-01T01:00:00Z",
		uploader_count: 1,
		uploaders: [createUserSummary()],
		version_ref_count: 1,
		...overrides,
	};
}

function createBlobDetail(
	overrides: Partial<AdminFileBlobDetail> = {},
): AdminFileBlobDetail {
	return {
		...createBlob(),
		file_versions: [
			{
				created_at: "2026-05-01T00:20:00Z",
				file_id: 21,
				is_current: false,
				id: 45,
				size: 2048,
				version: 3,
			},
		],
		files: [
			{
				created_at: "2026-05-01T00:10:00Z",
				created_by: createUserSummary(),
				created_by_user_id: 1,
				created_by_username: "root",
				deleted_at: null,
				folder_id: 2,
				id: 21,
				mime_type: "text/plain",
				name: "report.txt",
				owner_user_id: 1,
				size: 4096,
				team_id: null,
				updated_at: "2026-05-01T01:00:00Z",
			},
		],
		...overrides,
	};
}

function LocationProbe() {
	const location = useLocation();
	const navigate = useNavigate();
	return (
		<>
			<div data-testid="location-search">{location.search}</div>
			<button
				type="button"
				onClick={() => navigate("?blobId=32&hash=retained")}
			>
				other-blob
			</button>
			<button type="button" onClick={() => navigate("?blobId=31")}>
				original-blob
			</button>
			<button
				type="button"
				onClick={() => navigate("?fileId=22&name=retained")}
			>
				other-file
			</button>
		</>
	);
}

function renderPage(kind: "files" | "blobs", initialEntry = "/admin/files") {
	return render(
		<MemoryRouter initialEntries={[initialEntry]}>
			<LocationProbe />
			<AdminFilesPage kind={kind} />
		</MemoryRouter>,
	);
}

beforeEach(() => {
	mockState.createBlobMaintenanceTask.mockReset();
	mockState.getBlob.mockReset();
	mockState.getFile.mockReset();
	mockState.handleApiError.mockReset();
	mockState.listBlobs.mockReset();
	mockState.listFiles.mockReset();

	mockState.createBlobMaintenanceTask.mockResolvedValue({ id: 9001 });
	mockState.getBlob.mockResolvedValue(createBlobDetail());
	mockState.getFile.mockResolvedValue(createFileDetail());
	mockState.listBlobs.mockResolvedValue({
		items: [createBlob()],
		total: 1,
	});
	mockState.listFiles.mockResolvedValue({
		items: [createFile()],
		total: 1,
	});
});

describe("AdminFilesPage", () => {
	it("lists files, syncs filters to the url, and opens file details", async () => {
		renderPage("files", "/admin/files?name=report&deleted=live");

		await waitFor(() => {
			expect(mockState.listFiles).toHaveBeenCalledWith({
				blob_id: undefined,
				deleted: false,
				limit: 20,
				name: "report",
				after_value: undefined,
				after_id: undefined,
				owner_user_id: undefined,
				policy_id: undefined,
				sort_by: "created_at",
				sort_order: "desc",
				team_id: undefined,
			});
		});
		expect(screen.getByText("report.txt")).toBeInTheDocument();
		expect(screen.getByText("bytes:4096")).toBeInTheDocument();
		expect(screen.getByText("abcdef1234...abcdef")).toBeInTheDocument();
		expect(screen.getByText("Root User")).toBeInTheDocument();
		expect(screen.getByText("@root")).toBeInTheDocument();
		fireEvent.click(screen.getByRole("button", { name: /show_filters/ }));
		expect(screen.getByText("select:live")).toBeInTheDocument();
		expect(screen.getAllByText("admin_deleted_live").length).toBeGreaterThan(0);
		expect(screen.queryByText("__all__")).not.toBeInTheDocument();

		fireEvent.change(screen.getByLabelText("filter_policy"), {
			target: { value: "3" },
		});
		fireEvent.click(screen.getByRole("button", { name: "select:deleted" }));

		await waitFor(() => {
			expect(mockState.listFiles).toHaveBeenLastCalledWith({
				blob_id: undefined,
				deleted: true,
				limit: 20,
				name: "report",
				after_value: undefined,
				after_id: undefined,
				owner_user_id: undefined,
				policy_id: 3,
				sort_by: "created_at",
				sort_order: "desc",
				team_id: undefined,
			});
		});
		await waitFor(() => {
			expect(screen.getByTestId("location-search").textContent).toContain(
				"policyId=3",
			);
			expect(screen.getByTestId("location-search").textContent).toContain(
				"deleted=deleted",
			);
		});

		fireEvent.click(screen.getByText("report.txt"));

		await waitFor(() => {
			expect(mockState.getFile).toHaveBeenCalledWith(21);
		});
		expect(await screen.findByText("admin_file_versions")).toBeInTheDocument();
		expect(screen.getByText(/v2/)).toBeInTheDocument();
		expect(screen.getByText(/version-hash/)).toBeInTheDocument();
		expect(screen.getAllByText("Root User").length).toBeGreaterThan(1);
	});

	it("opens file details from keyboard activation", async () => {
		renderPage("files");

		const fileCell = await screen.findByText("report.txt");
		const row = fileCell.closest("tr");
		if (!row) {
			throw new Error("Expected file row");
		}
		fireEvent.keyDown(row, { key: "Enter" });

		await waitFor(() => {
			expect(mockState.getFile).toHaveBeenCalledWith(21);
		});
	});

	it("lists blobs with numeric filters and opens blob details", async () => {
		renderPage(
			"blobs",
			"/admin/file-blobs?hash=fedcba&refCountMin=1&sizeMax=9000",
		);

		await waitFor(() => {
			expect(mockState.listBlobs).toHaveBeenCalledWith({
				hash: "fedcba",
				limit: 20,
				after_value: undefined,
				after_id: undefined,
				policy_id: undefined,
				ref_count_max: undefined,
				ref_count_min: 1,
				size_max: 9000,
				size_min: undefined,
				sort_by: "created_at",
				sort_order: "desc",
				storage_path: undefined,
			});
		});
		expect(screen.getByText("fedcba9876...fedcba")).toBeInTheDocument();
		expect(screen.getByText("admin_hash_kind_content")).toBeInTheDocument();
		expect(screen.getByText("admin_blob_health_healthy")).toBeInTheDocument();
		expect(screen.getByText("Root User")).toBeInTheDocument();
		expect(
			screen.getByText("admin_blob_actual_ref_count_short"),
		).toBeInTheDocument();

		fireEvent.click(screen.getByRole("button", { name: /show_filters/ }));
		fireEvent.change(screen.getByPlaceholderText("admin_storage_path"), {
			target: { value: "fe/dc" },
		});
		fireEvent.click(screen.getByText("clear_filters"));

		await waitFor(() => {
			expect(mockState.listBlobs).toHaveBeenLastCalledWith({
				hash: undefined,
				limit: 20,
				after_value: undefined,
				after_id: undefined,
				policy_id: undefined,
				ref_count_max: undefined,
				ref_count_min: undefined,
				size_max: undefined,
				size_min: undefined,
				sort_by: "created_at",
				sort_order: "desc",
				storage_path: undefined,
			});
		});

		fireEvent.click(screen.getByText("fedcba9876...fedcba"));

		await waitFor(() => {
			expect(mockState.getBlob).toHaveBeenCalledWith(31);
		});
		expect(await screen.findByText("Blob #31")).toBeInTheDocument();
		expect(screen.getByText("admin_blob_files")).toBeInTheDocument();
		expect(screen.getByText("admin_blob_versions")).toBeInTheDocument();
		expect(screen.getAllByText("Root User").length).toBeGreaterThan(1);
		expect(
			screen.getAllByText("admin_blob_health_healthy").length,
		).toBeGreaterThan(0);
		expect(screen.getByText("admin_actual_ref_count")).toBeInTheDocument();
		expect(screen.getAllByText(/#45/).length).toBeGreaterThan(0);
	});

	it("links current and historical blob references to stable logical targets", async () => {
		renderPage("blobs", "/admin/file-blobs");
		fireEvent.click(await screen.findByText("fedcba9876...fedcba"));
		const current = await screen.findByRole("link", {
			name: /report\.txt/,
		});
		expect(current).toHaveAttribute("href", "/admin/files?fileId=21");
		const revision = screen.getByRole("link", { name: /v3/ });
		expect(revision).toHaveAttribute(
			"href",
			"/admin/files?fileId=21&revisionId=45",
		);
		fireEvent.click(revision);
		await waitFor(() =>
			expect(screen.getByTestId("location-search")).toHaveTextContent(
				"fileId=21&revisionId=45",
			),
		);
		expect(screen.queryByText("Blob #31")).not.toBeInTheDocument();
	});

	it("keeps orphan blobs maintenance-only without a raw download entry", async () => {
		mockState.getBlob.mockResolvedValue(
			createBlobDetail({ files: [], file_versions: [] }),
		);
		renderPage("blobs", "/admin/file-blobs");
		fireEvent.click(await screen.findByText("fedcba9876...fedcba"));
		expect(
			await screen.findByText("content_orphan_explanation"),
		).toBeInTheDocument();
		expect(
			screen.queryByRole("link", { name: /download/i }),
		).not.toBeInTheDocument();
		expect(
			screen.queryByRole("button", { name: /download/i }),
		).not.toBeInTheDocument();
	});
	it("updates blob range filters, pagination, and detail dialog visibility", async () => {
		const cursor = { id: 31, value: "2026-03-28T00:00:00Z" };
		mockState.listBlobs
			.mockResolvedValueOnce({
				items: [createBlob()],
				next_cursor: cursor,
				total: 45,
			})
			.mockResolvedValue({
				items: [createBlob()],
				next_cursor: cursor,
				total: 45,
			});

		renderPage("blobs");

		await waitFor(() => {
			expect(mockState.listBlobs).toHaveBeenCalledWith({
				after_id: undefined,
				after_value: undefined,
				hash: undefined,
				limit: 20,
				policy_id: undefined,
				ref_count_max: undefined,
				ref_count_min: undefined,
				size_max: undefined,
				size_min: undefined,
				sort_by: "created_at",
				sort_order: "desc",
				storage_path: undefined,
			});
		});

		fireEvent.click(screen.getByRole("button", { name: "next" }));
		await waitFor(() => {
			expect(mockState.listBlobs).toHaveBeenLastCalledWith({
				after_id: 31,
				after_value: "2026-03-28T00:00:00Z",
				hash: undefined,
				limit: 20,
				policy_id: undefined,
				ref_count_max: undefined,
				ref_count_min: undefined,
				size_max: undefined,
				size_min: undefined,
				sort_by: "created_at",
				sort_order: "desc",
				storage_path: undefined,
			});
		});
		expect(screen.getByTestId("location-search").textContent).not.toContain(
			"offset",
		);

		fireEvent.click(screen.getByRole("button", { name: /show_filters/ }));
		fireEvent.change(screen.getByPlaceholderText("admin_ref_count_max"), {
			target: { value: "5" },
		});
		fireEvent.change(screen.getByPlaceholderText("admin_size_min"), {
			target: { value: "1024" },
		});

		await waitFor(() => {
			expect(mockState.listBlobs).toHaveBeenLastCalledWith({
				after_id: undefined,
				after_value: undefined,
				hash: undefined,
				limit: 20,
				policy_id: undefined,
				ref_count_max: 5,
				ref_count_min: undefined,
				size_max: undefined,
				size_min: 1024,
				sort_by: "created_at",
				sort_order: "desc",
				storage_path: undefined,
			});
		});

		fireEvent.click(await screen.findByText("fedcba9876...fedcba"));
		expect(await screen.findByText("Blob #31")).toBeInTheDocument();
		fireEvent.click(screen.getByText("close"));
		await waitFor(() => {
			expect(screen.queryByText("Blob #31")).not.toBeInTheDocument();
		});
	});

	it("falls back when a later cursor page comes back empty", async () => {
		const cursor = { id: 31, value: "2026-03-28T00:00:00Z" };
		mockState.listBlobs
			.mockResolvedValueOnce({
				items: [createBlob()],
				next_cursor: cursor,
				total: 21,
			})
			.mockResolvedValueOnce({
				items: [],
				next_cursor: null,
				total: 21,
			})
			.mockResolvedValue({
				items: [createBlob()],
				next_cursor: cursor,
				total: 21,
			});

		renderPage("blobs");
		await screen.findByText("fedcba9876...fedcba");
		fireEvent.click(screen.getByRole("button", { name: "next" }));

		await waitFor(() => {
			expect(mockState.listBlobs).toHaveBeenLastCalledWith(
				expect.objectContaining({
					after_id: undefined,
					after_value: undefined,
				}),
			);
		});
		expect(screen.getByTestId("location-search").textContent).not.toContain(
			"offset",
		);
	});

	it("resets pagination when changing file page size or sort", async () => {
		mockState.listFiles.mockResolvedValue({
			items: [createFile()],
			next_cursor: { id: 21, value: "2026-03-28T00:00:00Z" },
			total: 65,
		});

		renderPage("files");
		await waitFor(() => {
			expect(mockState.listFiles).toHaveBeenCalledWith(
				expect.objectContaining({
					after_id: undefined,
					after_value: undefined,
					limit: 20,
				}),
			);
		});
		fireEvent.click(screen.getByRole("button", { name: "next" }));
		await waitFor(() => {
			expect(mockState.listFiles).toHaveBeenLastCalledWith(
				expect.objectContaining({
					after_id: 21,
					after_value: "2026-03-28T00:00:00Z",
					limit: 20,
				}),
			);
		});

		fireEvent.click(screen.getByRole("button", { name: "size:50" }));

		await waitFor(() => {
			expect(mockState.listFiles).toHaveBeenLastCalledWith({
				after_id: undefined,
				after_value: undefined,
				blob_id: undefined,
				deleted: undefined,
				limit: 50,
				name: undefined,
				owner_user_id: undefined,
				policy_id: undefined,
				sort_by: "created_at",
				sort_order: "desc",
				team_id: undefined,
			});
		});
		await waitFor(() => {
			const search = screen.getByTestId("location-search").textContent ?? "";
			expect(search).toContain("pageSize=50");
			expect(search).not.toContain("offset");
		});

		fireEvent.click(screen.getByRole("button", { name: "core:name" }));

		await waitFor(() => {
			expect(mockState.listFiles).toHaveBeenLastCalledWith({
				after_id: undefined,
				after_value: undefined,
				blob_id: undefined,
				deleted: undefined,
				limit: 50,
				name: undefined,
				owner_user_id: undefined,
				policy_id: undefined,
				sort_by: "name",
				sort_order: "asc",
				team_id: undefined,
			});
		});
		await waitFor(() => {
			const search = screen.getByTestId("location-search").textContent ?? "";
			expect(search).toContain("pageSize=50");
			expect(search).toContain("sortBy=name");
			expect(search).toContain("sortOrder=asc");
			expect(search).not.toContain("offset");
		});
	});

	it("opens blob details from keyboard activation", async () => {
		renderPage("blobs");

		const blobCell = await screen.findByText("fedcba9876...fedcba");
		const row = blobCell.closest("tr");
		if (!row) {
			throw new Error("Expected blob row");
		}
		fireEvent.keyDown(row, { key: " " });

		await waitFor(() => {
			expect(mockState.getBlob).toHaveBeenCalledWith(31);
		});
	});

	it("renders every blob health state with reference counters", async () => {
		mockState.listBlobs.mockResolvedValue({
			items: [
				createBlob({
					actual_ref_count: 1,
					health: "healthy",
					id: 41,
					ref_count: 1,
				}),
				createBlob({
					actual_ref_count: 0,
					file_ref_count: 0,
					health: "orphan",
					id: 42,
					ref_count: 0,
					version_ref_count: 0,
				}),
				createBlob({
					actual_ref_count: 1,
					file_ref_count: 1,
					health: "ref_count_mismatch",
					id: 43,
					ref_count: 7,
					version_ref_count: 0,
				}),
				createBlob({
					actual_ref_count: 0,
					file_ref_count: 0,
					health: "cleanup_claimed",
					id: 44,
					ref_count: -1,
					version_ref_count: 0,
				}),
			],
			total: 4,
		});

		renderPage("blobs", "/admin/file-blobs");

		expect(
			await screen.findByText("admin_blob_health_healthy"),
		).toBeInTheDocument();
		expect(screen.getByText("admin_blob_health_orphan")).toBeInTheDocument();
		expect(
			screen.getByText("admin_blob_health_ref_count_mismatch"),
		).toBeInTheDocument();
		expect(
			screen.getByText("admin_blob_health_cleanup_claimed"),
		).toBeInTheDocument();
		expect(
			screen.getAllByText("admin_blob_actual_ref_count_short").length,
		).toBe(4);
	});

	it("shows blob detail reference counter boundaries", async () => {
		mockState.getBlob.mockResolvedValueOnce(
			createBlobDetail({
				actual_ref_count: 3,
				file_ref_count: 2,
				health: "ref_count_mismatch",
				ref_count: 9,
				uploader_count: 3,
				uploaders: [
					createUserSummary(),
					createUserSummary({
						id: 2,
						profile: {
							avatar: {
								source: "none",
								url_1024: null,
								url_512: null,
								version: 0,
							},
							display_name: "Second User",
						},
						username: "second",
					}),
				],
				version_ref_count: 1,
			}),
		);

		renderPage("blobs");
		fireEvent.click(await screen.findByText("fedcba9876...fedcba"));

		expect(await screen.findByText("Blob #31")).toBeInTheDocument();
		expect(screen.getByText("admin_actual_ref_count")).toBeInTheDocument();
		expect(screen.getByText("admin_file_ref_count")).toBeInTheDocument();
		expect(screen.getByText("admin_version_ref_count")).toBeInTheDocument();
		expect(
			screen.getAllByText("admin_blob_health_ref_count_mismatch").length,
		).toBeGreaterThan(0);
		expect(screen.getByText("9")).toBeInTheDocument();
		expect(screen.getByText("3")).toBeInTheDocument();
		expect(screen.getByText("+1")).toBeInTheDocument();
	});

	it("creates blob maintenance tasks from blob detail actions", async () => {
		renderPage("blobs");
		fireEvent.click(await screen.findByText("fedcba9876...fedcba"));

		expect(await screen.findByText("Blob #31")).toBeInTheDocument();
		fireEvent.click(
			screen.getAllByRole("button", {
				name: /admin_blob_action_integrity_check/,
			})[1],
		);

		await waitFor(() => {
			expect(mockState.createBlobMaintenanceTask).toHaveBeenCalledWith({
				action: "integrity_check",
				blob_ids: [31],
			});
		});
		expect(
			screen.getAllByRole("button", {
				name: /admin_blob_action_cleanup_orphan/,
			})[1],
		).toBeDisabled();
	});

	it("creates full blob maintenance tasks from the page action menu", async () => {
		renderPage("blobs");

		fireEvent.click(
			await screen.findByRole("button", {
				name: /admin_blob_action_reconcile_refs/,
			}),
		);
		expect(
			screen.getByText(
				"admin_blob_full_maintenance_confirm_desc_ref_count_reconcile",
			),
		).toBeInTheDocument();
		fireEvent.click(
			screen.getByRole("button", {
				name: "admin_blob_full_maintenance_confirm",
			}),
		);

		await waitFor(() => {
			expect(mockState.createBlobMaintenanceTask).toHaveBeenCalledWith({
				action: "ref_count_reconcile",
			});
		});
	});

	it("can cancel and confirm destructive full blob maintenance", async () => {
		renderPage("blobs");

		fireEvent.click(
			await screen.findByRole("button", {
				name: /admin_blob_action_cleanup_orphan/,
			}),
		);
		expect(
			screen.getByText(
				"admin_blob_full_maintenance_confirm_desc_orphan_cleanup",
			),
		).toBeInTheDocument();
		fireEvent.click(screen.getByText("close-confirm"));
		expect(
			screen.queryByText(
				"admin_blob_full_maintenance_confirm_desc_orphan_cleanup",
			),
		).not.toBeInTheDocument();

		fireEvent.click(
			screen.getByRole("button", {
				name: /admin_blob_action_cleanup_orphan/,
			}),
		);
		fireEvent.click(
			screen.getByRole("button", {
				name: "admin_blob_full_maintenance_confirm",
			}),
		);

		await waitFor(() => {
			expect(mockState.createBlobMaintenanceTask).toHaveBeenCalledWith({
				action: "orphan_cleanup",
			});
		});
	});

	it("only enables orphan cleanup for orphan blobs", async () => {
		mockState.listBlobs.mockResolvedValue({
			items: [
				createBlob({
					actual_ref_count: 0,
					file_ref_count: 0,
					health: "orphan",
					id: 32,
					ref_count: 0,
					version_ref_count: 0,
				}),
			],
			total: 1,
		});
		mockState.getBlob.mockResolvedValueOnce(
			createBlobDetail({
				actual_ref_count: 0,
				file_ref_count: 0,
				health: "orphan",
				id: 32,
				ref_count: 0,
				version_ref_count: 0,
			}),
		);

		renderPage("blobs");
		const blobCell = await screen.findByText("fedcba9876...fedcba");
		fireEvent.click(blobCell);
		await waitFor(() => {
			expect(mockState.getBlob).toHaveBeenCalledWith(32);
		});
		expect(await screen.findByText("Blob #32")).toBeInTheDocument();

		const cleanupButton = (
			await screen.findAllByRole("button", {
				name: /admin_blob_action_cleanup_orphan/,
			})
		)[1];
		expect(cleanupButton).toBeEnabled();
		fireEvent.click(cleanupButton);

		await waitFor(() => {
			expect(mockState.createBlobMaintenanceTask).toHaveBeenCalledWith({
				action: "orphan_cleanup",
				blob_ids: [32],
			});
		});
	});

	it("reports blob maintenance action failures through the shared API error handler", async () => {
		const error = new Error("maintenance failed");
		mockState.createBlobMaintenanceTask.mockRejectedValueOnce(error);

		renderPage("blobs");
		fireEvent.click(await screen.findByText("fedcba9876...fedcba"));
		expect(await screen.findByText("Blob #31")).toBeInTheDocument();
		fireEvent.click(
			(
				await screen.findAllByRole("button", {
					name: /admin_blob_action_integrity_check/,
				})
			)[1],
		);

		await waitFor(() => {
			expect(mockState.handleApiError).toHaveBeenCalledWith(error);
		});
	});

	it("reports detail loading failures through the shared API error handler", async () => {
		const error = new Error("detail failed");
		mockState.getFile.mockRejectedValueOnce(error);

		renderPage("files");

		fireEvent.click(await screen.findByText("report.txt"));

		await waitFor(() => {
			expect(mockState.handleApiError).toHaveBeenCalledWith(error);
		});
		expect(screen.queryByText("admin_file_versions")).not.toBeInTheDocument();
	});
});

vi.mock("@/components/admin/content-access/AdminFileDownloads", () => ({
	AdminFileDownloads: () => null,
}));

it("restores blob details from URL, keeps filters, and clears the id on close", async () => {
	renderPage("blobs", "/admin/file-blobs?blobId=31&policyId=4&hash=fedcba");
	await screen.findByText("Blob #31");
	expect(mockState.getBlob).toHaveBeenCalledWith(31);
	expect(screen.getByTestId("location-search")).toHaveTextContent("blobId=31");
	const label = screen
		.getAllByText("admin_uploaded_by")
		.find((node) => node.tagName === "DIV");
	if (!label) throw new Error("uploader detail missing");
	expect(label.parentElement).toHaveClass(
		"grid",
		"grid-cols-[140px_minmax(0,1fr)]",
	);
	fireEvent.click(screen.getByRole("button", { name: "close" }));
	await waitFor(() =>
		expect(screen.getByTestId("location-search")).not.toHaveTextContent(
			"blobId=",
		),
	);
	expect(screen.getByTestId("location-search")).toHaveTextContent("policyId=4");
	expect(screen.getByTestId("location-search")).toHaveTextContent(
		"hash=fedcba",
	);
});
it("makes the version metadata and card padding part of the navigation link", async () => {
	renderPage("files", "/admin/files?fileId=21");
	const link = await screen.findByRole("link", { name: /v2/ });
	expect(link).toHaveClass("block", "p-3");
	expect(link).toHaveTextContent("#44");
	fireEvent.click(link);
	await waitFor(() =>
		expect(screen.getByTestId("location-search")).toHaveTextContent(
			"revisionId=44",
		),
	);
});

it("removes file and revision selectors on close while retaining list filters", async () => {
	renderPage("files", "/admin/files?fileId=21&revisionId=44&name=report");
	await screen.findByText("admin_file_versions");
	fireEvent.click(screen.getByRole("button", { name: "close" }));
	await waitFor(() =>
		expect(screen.getByTestId("location-search")).not.toHaveTextContent(
			"fileId",
		),
	);
	expect(screen.getByTestId("location-search")).not.toHaveTextContent(
		"revisionId",
	);
	expect(screen.getByTestId("location-search")).toHaveTextContent(
		"name=report",
	);
	expect(screen.queryByText("admin_file_versions")).not.toBeInTheDocument();
});

it("shows blob URL lookup failure without offering raw content access", async () => {
	const error = new Error("blob missing");
	mockState.getBlob.mockRejectedValueOnce(error);
	renderPage("blobs", "/admin/file-blobs?blobId=31");
	expect(await screen.findByRole("alert")).toHaveTextContent(
		"content_blob_unavailable",
	);
	expect(mockState.handleApiError).toHaveBeenCalledWith(error);
	expect(screen.queryByText("Blob #31")).not.toBeInTheDocument();
	expect(
		screen.queryByRole("button", { name: /download/ }),
	).not.toBeInTheDocument();
});

it.each(["files", "blobs"] as const)(
	"ignores late %s detail success and failure after changing URL selection",
	async (kind) => {
		const service = kind === "files" ? mockState.getFile : mockState.getBlob;
		let resolve!: (value: unknown) => void;
		let reject!: (error: Error) => void;
		service
			.mockReturnValueOnce(
				new Promise((yes) => {
					resolve = yes;
				}),
			)
			.mockReturnValueOnce(
				new Promise((_, no) => {
					reject = no;
				}),
			)
			.mockResolvedValueOnce(
				kind === "files" ? createFileDetail() : createBlobDetail(),
			);
		const view = renderPage(
			kind,
			kind === "files"
				? "/admin/files?fileId=21"
				: "/admin/file-blobs?blobId=31",
		);
		fireEvent.click(
			screen.getByRole("button", {
				name: kind === "files" ? "other-file" : "other-blob",
			}),
		);
		await waitFor(() =>
			expect(service).toHaveBeenCalledWith(kind === "files" ? 22 : 32),
		);
		await act(async () =>
			resolve(
				kind === "files"
					? createFileDetail({ name: "stale-file" })
					: createBlobDetail({ id: 999 }),
			),
		);
		expect(screen.queryByText("stale-file")).not.toBeInTheDocument();
		expect(screen.queryByText("Blob #999")).not.toBeInTheDocument();
		view.unmount();
		await act(async () => reject(new Error("stale failure")));
		expect(mockState.handleApiError).not.toHaveBeenCalled();
	},
);

it("shows live/deleted and personal/team blob references and closes on a current-file link", async () => {
	const base = createBlobDetail();
	mockState.getBlob.mockResolvedValueOnce(
		createBlobDetail({
			files: [
				base.files[0],
				{
					...base.files[0],
					id: 22,
					name: "team-deleted",
					team_id: 9,
					deleted_at: "2026-10-30T00:00:00Z",
				},
			],
			file_versions: [
				base.file_versions[0],
				{
					...base.file_versions[0],
					id: 46,
					team_id: 9,
					is_current: true,
					deleted_at: "2026-10-30T00:00:00Z",
					file_name: "team-current",
				},
			],
		}),
	);
	renderPage("blobs", "/admin/file-blobs?blobId=31");
	const team = await screen.findByRole("link", { name: /team-deleted/ });
	expect(team).toHaveTextContent("content_team_owner");
	expect(team).toHaveTextContent("content_deleted");
	const current = screen.getByRole("link", { name: /team-current/ });
	expect(current).toHaveTextContent("content_current");
	expect(current).toHaveTextContent("content_deleted");
	fireEvent.click(screen.getByRole("link", { name: /report.txt/ }));
	await waitFor(() =>
		expect(screen.getByTestId("location-search")).toHaveTextContent(
			"fileId=21",
		),
	);
	expect(screen.queryByText("Blob #31")).not.toBeInTheDocument();
});

it.each(["switch", "close"] as const)(
	"does not refresh a disposed Blob selection when maintenance finishes after %s",
	async (action) => {
		let finish!: (value: { id: number }) => void;
		mockState.createBlobMaintenanceTask.mockReturnValueOnce(
			new Promise((done) => {
				finish = done;
			}),
		);
		mockState.getBlob.mockImplementation(async (id: number) =>
			createBlobDetail({ id }),
		);
		renderPage("blobs", "/admin/file-blobs?blobId=31");
		await screen.findByText("Blob #31");
		fireEvent.click(
			screen.getAllByRole("button", {
				name: /admin_blob_action_integrity_check/,
			})[1],
		);
		if (action === "switch") {
			fireEvent.click(screen.getByRole("button", { name: "other-blob" }));
			await screen.findByText("Blob #32");
		} else {
			fireEvent.click(screen.getByRole("button", { name: "close" }));
		}
		await act(async () => finish({ id: 9001 }));
		expect(
			mockState.getBlob.mock.calls.filter(([id]) => id === 31),
		).toHaveLength(1);
		expect(screen.queryByText("Blob #31")).not.toBeInTheDocument();
		if (action === "switch")
			expect(screen.getByText("Blob #32")).toBeInTheDocument();
	},
);

it.each(["switch", "close"] as const)(
	"ignores a maintenance detail response when selection changes during refresh (%s)",
	async (action) => {
		let finish!: (value: AdminFileBlobDetail) => void;
		mockState.getBlob
			.mockResolvedValueOnce(createBlobDetail())
			.mockReturnValueOnce(
				new Promise((done) => {
					finish = done;
				}),
			)
			.mockResolvedValueOnce(createBlobDetail({ id: 32 }));
		renderPage("blobs", "/admin/file-blobs?blobId=31");
		await screen.findByText("Blob #31");
		fireEvent.click(
			screen.getAllByRole("button", {
				name: /admin_blob_action_integrity_check/,
			})[1],
		);
		await waitFor(() => expect(mockState.getBlob).toHaveBeenCalledTimes(2));
		if (action === "switch") {
			fireEvent.click(screen.getByRole("button", { name: "other-blob" }));
			await screen.findByText("Blob #32");
		} else {
			fireEvent.click(screen.getByRole("button", { name: "close" }));
		}
		await act(async () => finish(createBlobDetail()));
		expect(screen.queryByText("Blob #31")).not.toBeInTheDocument();
		if (action === "switch")
			expect(screen.getByText("Blob #32")).toBeInTheDocument();
	},
);

it("does not replace a newly reopened selection with an older refresh of the same Blob", async () => {
	let finish!: (value: AdminFileBlobDetail) => void;
	mockState.getBlob
		.mockResolvedValueOnce(createBlobDetail())
		.mockReturnValueOnce(
			new Promise((done) => {
				finish = done;
			}),
		)
		.mockResolvedValueOnce(createBlobDetail({ id: 32 }))
		.mockResolvedValueOnce(createBlobDetail({ hash: "fresh-reopened-object" }));
	renderPage("blobs", "/admin/file-blobs?blobId=31");
	await screen.findByText("Blob #31");
	fireEvent.click(
		screen.getAllByRole("button", {
			name: /admin_blob_action_integrity_check/,
		})[1],
	);
	await waitFor(() => expect(mockState.getBlob).toHaveBeenCalledTimes(2));
	fireEvent.click(screen.getByRole("button", { name: "other-blob" }));
	await screen.findByText("Blob #32");
	fireEvent.click(screen.getByRole("button", { name: "original-blob" }));
	await screen.findByText("fresh-reopened-object");
	await act(async () =>
		finish(createBlobDetail({ hash: "stale-maintenance-object" })),
	);
	expect(screen.getByText("fresh-reopened-object")).toBeInTheDocument();
	expect(
		screen.queryByText("stale-maintenance-object"),
	).not.toBeInTheDocument();
});

it("refreshes the same open Blob after maintenance without changing its URL", async () => {
	mockState.getBlob
		.mockResolvedValueOnce(createBlobDetail())
		.mockResolvedValueOnce(
			createBlobDetail({ hash: "refreshed-after-maintenance" }),
		);
	renderPage("blobs", "/admin/file-blobs?blobId=31");
	await screen.findByText("Blob #31");
	fireEvent.click(
		screen.getAllByRole("button", {
			name: /admin_blob_action_integrity_check/,
		})[1],
	);
	expect(
		await screen.findByText("refreshed-after-maintenance"),
	).toBeInTheDocument();
	expect(screen.getByTestId("location-search")).toHaveTextContent("blobId=31");
});

it("debounces raw file input before changing URL and resets the page once", async () => {
	mockState.listFiles.mockResolvedValue({ items: [createFile()], total: 100 });
	renderPage("files");
	await screen.findByText("report.txt");
	fireEvent.click(screen.getByRole("button", { name: /show_filters/ }));
	const input = screen.getByPlaceholderText("admin_file_name_filter");
	const before = mockState.listFiles.mock.calls.length;
	fireEvent.change(input, { target: { value: "r" } });
	fireEvent.change(input, { target: { value: "re" } });
	fireEvent.change(input, { target: { value: "report " } });
	expect(input).toHaveValue("report ");
	expect(mockState.listFiles).toHaveBeenCalledTimes(before);
	await waitFor(() =>
		expect(mockState.listFiles).toHaveBeenCalledTimes(before + 1),
	);
	expect(mockState.listFiles).toHaveBeenLastCalledWith(
		expect.objectContaining({
			after_id: undefined,
			after_value: undefined,
			name: "report",
		}),
	);
	expect(input).toHaveValue("report ");
	expect(screen.getByTestId("location-search")).toHaveTextContent(
		"name=report",
	);
});

it("restores binary size units and combines Blob health, hash and uploader filters", async () => {
	renderPage(
		"blobs",
		"/admin/file-blobs?sizeUnit=MB&sizeMin=1572864&sizeMax=3145728&health=orphan&hashKind=opaque&uploaderUserId=9",
	);
	await waitFor(() =>
		expect(mockState.listBlobs).toHaveBeenCalledWith(
			expect.objectContaining({
				size_min: 1572864,
				size_max: 3145728,
				health: "orphan",
				hash_kind: "opaque",
				uploader_user_id: 9,
			}),
		),
	);
	fireEvent.click(screen.getByRole("button", { name: /show_filters/ }));
	expect(screen.getByPlaceholderText("admin_size_min")).toHaveValue("1.5");
	expect(screen.getByPlaceholderText("admin_size_max")).toHaveValue("3");
	const before = mockState.listBlobs.mock.calls.length;
	fireEvent.click(screen.getAllByRole("button", { name: "select:KB" })[0]);
	expect(screen.getByPlaceholderText("admin_size_min")).toHaveValue("1536");
	expect(screen.getByPlaceholderText("admin_size_max")).toHaveValue("3");
	await act(async () => {
		await new Promise((resolve) => setTimeout(resolve, 400));
	});
	expect(mockState.listBlobs).toHaveBeenCalledTimes(before);
	fireEvent.click(screen.getByRole("button", { name: "clear_filters" }));
	await waitFor(() =>
		expect(mockState.listBlobs).toHaveBeenLastCalledWith(
			expect.objectContaining({
				health: undefined,
				hash_kind: undefined,
				uploader_user_id: undefined,
				size_min: undefined,
				size_max: undefined,
			}),
		),
	);
	expect(screen.getByTestId("location-search")).toHaveTextContent("");
	expect(screen.getByPlaceholderText("admin_size_min")).toHaveValue("");
});

it("preserves pending Blob filters when converting units and debounces one combined query", async () => {
	renderPage(
		"blobs",
		"/admin/file-blobs?sizeUnit=MB&sizeMin=1048576&sizeMax=2097152",
	);
	await waitFor(() => expect(mockState.listBlobs).toHaveBeenCalled());
	fireEvent.click(screen.getByRole("button", { name: /show_filters/ }));
	const hash = screen.getByPlaceholderText("admin_blob_hash_filter");
	const path = screen.getByPlaceholderText("admin_storage_path");
	const refs = screen.getByPlaceholderText("admin_ref_count_min");
	const before = mockState.listBlobs.mock.calls.length;
	vi.useFakeTimers();
	try {
		fireEvent.change(hash, { target: { value: " pending-hash " } });
		fireEvent.change(path, { target: { value: " archive/ " } });
		fireEvent.change(refs, { target: { value: "2" } });
		await act(async () => vi.advanceTimersByTimeAsync(300));
		fireEvent.click(screen.getAllByRole("button", { name: "select:KB" })[0]);

		expect(hash).toHaveValue(" pending-hash ");
		expect(path).toHaveValue(" archive/ ");
		expect(refs).toHaveValue("2");
		expect(screen.getByPlaceholderText("admin_size_min")).toHaveValue("1024");
		expect(screen.getByPlaceholderText("admin_size_max")).toHaveValue("2");
		await act(async () => vi.advanceTimersByTimeAsync(50));
		expect(mockState.listBlobs).toHaveBeenCalledTimes(before);
		await act(async () => vi.advanceTimersByTimeAsync(300));
		expect(mockState.listBlobs).toHaveBeenCalledTimes(before + 1);
		expect(mockState.listBlobs).toHaveBeenLastCalledWith(
			expect.objectContaining({
				hash: "pending-hash",
				storage_path: "archive/",
				ref_count_min: 2,
				size_min: 1048576,
				size_max: 2097152,
			}),
		);
		expect(hash).toHaveValue(" pending-hash ");
		expect(screen.getByTestId("location-search")).toHaveTextContent(
			"sizeMinUnit=KB",
		);
	} finally {
		vi.useRealTimers();
	}
});

it("converts pending decimal bounds across units without submitting an older draft", async () => {
	renderPage(
		"blobs",
		"/admin/file-blobs?sizeUnit=MB&sizeMin=1048576&sizeMax=3145728",
	);
	await waitFor(() => expect(mockState.listBlobs).toHaveBeenCalled());
	fireEvent.click(screen.getByRole("button", { name: /show_filters/ }));
	const min = screen.getByPlaceholderText("admin_size_min");
	const max = screen.getByPlaceholderText("admin_size_max");
	const before = mockState.listBlobs.mock.calls.length;
	vi.useFakeTimers();
	try {
		fireEvent.change(min, { target: { value: "1.5" } });
		fireEvent.change(max, { target: { value: "2.25" } });
		await act(async () => vi.advanceTimersByTimeAsync(300));
		fireEvent.click(screen.getAllByRole("button", { name: "select:KB" })[0]);
		expect(min).toHaveValue("1536");
		expect(max).toHaveValue("2.25");
		fireEvent.click(screen.getAllByRole("button", { name: "select:B" })[0]);
		expect(min).toHaveValue("1572864");
		expect(max).toHaveValue("2.25");
		await act(async () => vi.advanceTimersByTimeAsync(50));
		expect(mockState.listBlobs).toHaveBeenCalledTimes(before);
		await act(async () => vi.advanceTimersByTimeAsync(300));
		expect(mockState.listBlobs).toHaveBeenCalledTimes(before + 1);
		expect(mockState.listBlobs).toHaveBeenLastCalledWith(
			expect.objectContaining({ size_min: 1572864, size_max: 2359296 }),
		);
		expect(screen.getByTestId("location-search")).toHaveTextContent(
			"sizeMin=1572864",
		);
	} finally {
		vi.useRealTimers();
	}
});

it.each(["clear", "navigate"] as const)(
	"does not revive pending filters or units after %s",
	async (action) => {
		renderPage("blobs", "/admin/file-blobs?sizeUnit=MB&sizeMin=1048576");
		await waitFor(() => expect(mockState.listBlobs).toHaveBeenCalled());
		fireEvent.click(screen.getByRole("button", { name: /show_filters/ }));
		vi.useFakeTimers();
		try {
			fireEvent.change(screen.getByPlaceholderText("admin_blob_hash_filter"), {
				target: { value: "pending-hash" },
			});
			fireEvent.click(screen.getAllByRole("button", { name: "select:KB" })[0]);
			fireEvent.click(
				screen.getByRole("button", {
					name: action === "clear" ? "clear_filters" : "other-blob",
				}),
			);
			await act(async () => vi.advanceTimersByTimeAsync(500));
			expect(screen.getByPlaceholderText("admin_blob_hash_filter")).toHaveValue(
				action === "clear" ? "" : "retained",
			);
			expect(screen.getByPlaceholderText("admin_size_min")).toHaveValue("");
			expect(mockState.listBlobs).toHaveBeenLastCalledWith(
				expect.objectContaining({
					hash: action === "clear" ? undefined : "retained",
					size_min: undefined,
				}),
			);
			expect(screen.getByTestId("location-search")).not.toHaveTextContent(
				"sizeMinUnit",
			);
		} finally {
			vi.useRealTimers();
		}
	},
);

it("combines Blob filter changes and waits for a valid size range before querying", async () => {
	mockState.listBlobs.mockResolvedValue({ items: [createBlob()], total: 100 });
	renderPage("blobs");
	await waitFor(() => expect(mockState.listBlobs).toHaveBeenCalled());
	fireEvent.click(screen.getByRole("button", { name: /show_filters/ }));
	fireEvent.change(screen.getByLabelText("filter_uploader"), {
		target: { value: "9" },
	});
	fireEvent.click(screen.getByRole("button", { name: "select:orphan" }));
	fireEvent.click(screen.getByRole("button", { name: "select:opaque" }));
	fireEvent.change(screen.getByPlaceholderText("admin_storage_path"), {
		target: { value: " archive/ " },
	});
	fireEvent.change(screen.getByPlaceholderText("admin_ref_count_min"), {
		target: { value: "0" },
	});
	fireEvent.change(screen.getByPlaceholderText("admin_ref_count_max"), {
		target: { value: "2" },
	});
	await waitFor(() =>
		expect(mockState.listBlobs).toHaveBeenLastCalledWith(
			expect.objectContaining({
				uploader_user_id: 9,
				health: "orphan",
				hash_kind: "opaque",
				storage_path: "archive/",
				ref_count_min: 0,
				ref_count_max: 2,
				after_id: undefined,
				after_value: undefined,
			}),
		),
	);
	const before = mockState.listBlobs.mock.calls.length;
	fireEvent.change(screen.getByPlaceholderText("admin_size_min"), {
		target: { value: "20" },
	});
	fireEvent.change(screen.getByPlaceholderText("admin_size_max"), {
		target: { value: "10" },
	});
	expect(screen.getAllByText("filter_size_invalid").length).toBeGreaterThan(0);
	await act(async () => {
		await new Promise((resolve) => setTimeout(resolve, 400));
	});
	expect(mockState.listBlobs).toHaveBeenCalledTimes(before);
	fireEvent.change(screen.getByPlaceholderText("admin_size_max"), {
		target: { value: "30" },
	});
	await waitFor(() =>
		expect(mockState.listBlobs).toHaveBeenLastCalledWith(
			expect.objectContaining({
				size_min: 20,
				size_max: 30,
				storage_path: "archive/",
				uploader_user_id: 9,
			}),
		),
	);
	expect(screen.queryByText("filter_size_invalid")).not.toBeInTheDocument();
});

it("combines file owner, Blob and team identities and resets pagination", async () => {
	mockState.listFiles.mockResolvedValue({ items: [createFile()], total: 100 });
	renderPage("files");
	await screen.findByText("report.txt");
	fireEvent.click(screen.getByRole("button", { name: /show_filters/ }));
	fireEvent.change(screen.getByLabelText("filter_owner"), {
		target: { value: "9" },
	});
	fireEvent.change(screen.getByPlaceholderText("admin_blob_id"), {
		target: { value: "31" },
	});
	fireEvent.change(screen.getByPlaceholderText("admin_team_id"), {
		target: { value: "7" },
	});
	await waitFor(() =>
		expect(mockState.listFiles).toHaveBeenLastCalledWith(
			expect.objectContaining({
				owner_user_id: 9,
				blob_id: 31,
				team_id: 7,
				after_id: undefined,
				after_value: undefined,
			}),
		),
	);
	fireEvent.click(screen.getByRole("button", { name: "clear_filters" }));
	await waitFor(() =>
		expect(mockState.listFiles).toHaveBeenLastCalledWith(
			expect.objectContaining({
				owner_user_id: undefined,
				blob_id: undefined,
				team_id: undefined,
				after_id: undefined,
				after_value: undefined,
			}),
		),
	);
	expect(screen.getByPlaceholderText("admin_team_id")).toHaveValue("");
});

it("restores independent size units and converts only the chosen bound", async () => {
	renderPage(
		"blobs",
		"/admin/file-blobs?sizeMinUnit=KB&sizeMaxUnit=MB&sizeMin=1536&sizeMax=3145728",
	);
	await waitFor(() => expect(mockState.listBlobs).toHaveBeenCalled());
	fireEvent.click(screen.getByRole("button", { name: /show_filters/ }));
	expect(screen.getByPlaceholderText("admin_size_min")).toHaveValue("1.5");
	expect(screen.getByPlaceholderText("admin_size_max")).toHaveValue("3");
	const before = mockState.listBlobs.mock.calls.length;
	fireEvent.click(screen.getAllByRole("button", { name: "select:GB" })[1]);
	expect(screen.getByPlaceholderText("admin_size_min")).toHaveValue("1.5");
	expect(screen.getByPlaceholderText("admin_size_max")).toHaveValue(
		"0.0029296875",
	);
	await waitFor(() =>
		expect(screen.getByTestId("location-search")).toHaveTextContent(
			"sizeMaxUnit=GB",
		),
	);
	expect(mockState.listBlobs).toHaveBeenCalledTimes(before);
	expect(screen.getByTestId("location-search")).toHaveTextContent(
		"sizeMinUnit=KB",
	);
});
