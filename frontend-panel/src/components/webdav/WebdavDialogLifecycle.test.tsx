import {
	act,
	fireEvent,
	render,
	renderHook,
	screen,
	waitFor,
	within,
} from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { TeamManageWebdavSection } from "@/components/settings/team-manage-detail/TeamManageWebdavSection";
import { useWebdavAccountDialogState } from "@/components/webdav/useWebdavAccountDialogState";
import WebdavAccountsPage from "@/pages/WebdavAccountsPage";
import { DialogTestRoot } from "@/test/DialogTestRoot";
import { deferred } from "@/test/deferred";

const mock = vi.hoisted(() => ({
	create: vi.fn(),
	update: vi.fn(),
	test: vi.fn(),
	reload: vi.fn(),
	root: vi.fn(),
	error: vi.fn(),
	success: vi.fn(),
	toastError: vi.fn(),
	copy: vi.fn(),
	items: [] as Array<Record<string, unknown>>,
}));
vi.mock("react-i18next", async (original) => ({
	...(await original<typeof import("react-i18next")>()),
	useTranslation: () => ({ t: (key: string) => key.replace(/^core:/, "") }),
}));
vi.mock("sonner", () => ({
	toast: { success: mock.success, error: mock.toastError },
}));
vi.mock("@/hooks/useApiError", () => ({ handleApiError: mock.error }));
vi.mock("@/hooks/useApiList", () => ({
	useApiList: () => ({
		items: mock.items,
		loading: false,
		reload: mock.reload,
	}),
}));
vi.mock("@/hooks/usePageTitle", () => ({ usePageTitle: vi.fn() }));
vi.mock("@/components/layout/AppLayout", () => ({
	AppLayout: ({ children }: { children: React.ReactNode }) => children,
}));
vi.mock("@/components/ui/dialog", () => ({
	Dialog: (props: React.ComponentProps<typeof DialogTestRoot>) => (
		<DialogTestRoot {...props} />
	),
	DialogContent: ({ children }: { children: React.ReactNode }) => (
		<div>{children}</div>
	),
	DialogHeader: ({ children }: { children: React.ReactNode }) => (
		<div>{children}</div>
	),
	DialogFooter: ({ children }: { children: React.ReactNode }) => (
		<div>{children}</div>
	),
	DialogTitle: ({ children }: { children: React.ReactNode }) => (
		<h2>{children}</h2>
	),
	DialogDescription: ({ children }: { children: React.ReactNode }) => (
		<p>{children}</p>
	),
}));
vi.mock("@/components/ui/select", () => ({
	Select: ({
		children,
		items,
		onValueChange,
		value,
	}: {
		children: React.ReactNode;
		items: ReadonlyArray<{ label: string; value: string }>;
		onValueChange: (value: string) => void;
		value: string;
	}) => (
		<div>
			<select
				data-testid="lifecycle-select"
				value={value}
				onChange={(event) => onValueChange(event.target.value)}
			>
				{items.map((item) => (
					<option key={item.value} value={item.value}>
						{item.label}
					</option>
				))}
			</select>
			{children}
		</div>
	),
	SelectContent: () => null,
	SelectItem: () => null,
	SelectTrigger: () => null,
	SelectValue: () => null,
}));
vi.mock("@/stores/authStore", () => ({
	useAuthStore: <T,>(selector: (state: { user: { id: number } }) => T) =>
		selector({ user: { id: 1 } }),
}));
vi.mock("@/lib/clipboard", () => ({ writeTextToClipboard: mock.copy }));
vi.mock("@/services/fileService", () => ({
	createFileService: () => ({ listRoot: mock.root }),
	fileService: { listRoot: mock.root },
}));
vi.mock("@/services/webdavAccountService", () => ({
	webdavAccountService: {
		create: mock.create,
		createForTeam: (_id: number, payload: unknown) => mock.create(payload),
		update: mock.update,
		updateForTeam: (_teamId: number, id: number, payload: unknown) =>
			mock.update(id, payload),
		test: mock.test,
		settings: async () => ({ prefix: "/webdav" }),
	},
}));

function activeDialog() {
	const node = document.querySelector<HTMLElement>(
		'[data-testid="dialog"][data-open="true"]',
	);
	if (!node) throw new Error("No active WebDAV dialog");
	return within(node);
}

function openCreate() {
	fireEvent.click(
		screen.getByRole("button", { name: "webdav:create_webdav_account" }),
	);
	fireEvent.change(activeDialog().getByLabelText("username"), {
		target: { value: "draft-user" },
	});
}

function closeAndDispose() {
	fireEvent.click(activeDialog().getByRole("button", { name: "dialog-close" }));
	for (const node of document.querySelectorAll<HTMLElement>(
		'[data-testid="dialog"][data-open="false"]',
	)) {
		fireEvent.click(
			within(node).getByRole("button", { name: "complete-close" }),
		);
	}
}

describe("WebDAV creation draft ownership", () => {
	it("collects overlapping successful credentials and clears the whole collection on close", () => {
		const { result } = renderHook(() => useWebdavAccountDialogState());
		act(() => {
			result.current.setCreateDialogOpen(true);
			result.current.showCreatedCredentials(
				{ username: "first", password: "one" },
				false,
			);
			result.current.showCreatedCredentials(
				{ username: "second", password: "two" },
				false,
			);
		});
		expect(result.current.showPassword).toEqual([
			{ username: "first", password: "one" },
			{ username: "second", password: "two" },
		]);
		expect(result.current.credentialsDialogOpen).toBe(true);
		act(() => result.current.clearCredentials());
		expect(result.current.showPassword).toEqual([]);
	});

	it.each(["active", "closed", "reopened"])(
		"clears only completed drafts when the creation session is %s",
		(session) => {
			const { result } = renderHook(() => useWebdavAccountDialogState());
			act(() => {
				result.current.setCreateDialogOpen(true);
				result.current.setNewUsername("submitted-user");
				result.current.setNewPassword("submitted-password");
				result.current.setSelectedFolderId(7);
				result.current.setCreating(true);
			});
			if (session !== "active") {
				act(() => result.current.setCreateDialogOpen(false));
			}
			if (session === "reopened") {
				act(() => {
					result.current.setCreateDialogOpen(true);
					result.current.setNewUsername("new-draft");
					result.current.setNewPassword("new-password");
					result.current.setSelectedFolderId(9);
					result.current.setCreating(true);
				});
			}
			const credentials = {
				username: "submitted-user",
				password: "one-time-password",
			};
			act(() =>
				result.current.showCreatedCredentials(
					credentials,
					session === "active",
				),
			);
			expect(result.current.showPassword).toEqual([credentials]);
			expect(result.current.credentialsDialogOpen).toBe(true);
			expect(result.current).toMatchObject(
				session === "reopened"
					? {
							newUsername: "new-draft",
							newPassword: "new-password",
							selectedFolderId: 9,
							createDialogOpen: true,
							creating: true,
						}
					: {
							newUsername: "",
							newPassword: "",
							selectedFolderId: undefined,
							createDialogOpen: false,
							creating: false,
						},
			);
		},
	);
});

describe("WebDAV edit draft state", () => {
	it("initializes the enabled state from the opened account and accepts edits", () => {
		const { result } = renderHook(() => useWebdavAccountDialogState());
		act(() =>
			result.current.openEditDialog({
				id: 3,
				user_id: 1,
				team_id: null,
				username: "disabled-dav",
				root_folder_id: null,
				root_folder_path: null,
				access_mode: "read_write",
				is_active: false,
				created_at: "2026-03-29T00:00:00Z",
				updated_at: "2026-03-29T00:00:00Z",
				user: null,
			}),
		);
		expect(result.current.editIsActive).toBe(false);
		act(() => result.current.setEditIsActive(true));
		expect(result.current.editIsActive).toBe(true);
	});
});

describe.each(["personal", "team"])("%s WebDAV dialog lifecycle", (scope) => {
	beforeEach(() => {
		vi.clearAllMocks();
		mock.items = [];
		mock.root.mockResolvedValue({ folders: [] });
		mock.create.mockResolvedValue({
			username: "created-user",
			password: "created-secret",
		});
		mock.update.mockResolvedValue(undefined);
		mock.test.mockResolvedValue(undefined);
		mock.reload.mockResolvedValue(undefined);
		mock.copy.mockResolvedValue(undefined);
	});
	function mount() {
		return render(
			scope === "personal" ? (
				<WebdavAccountsPage />
			) : (
				<TeamManageWebdavSection
					teamId={4}
					currentUserId={1}
					canManageTeam
					webdavPrefix="/webdav"
				/>
			),
		);
	}
	async function createCredentials() {
		openCreate();
		fireEvent.click(activeDialog().getByRole("button", { name: "create" }));
		await screen.findByDisplayValue("created-secret");
	}

	it("clears the completed draft when creation closed without reopening", async () => {
		const pending = deferred<{ username: string; password: string }>();
		mock.create.mockReturnValueOnce(pending.promise);
		mount();
		openCreate();
		fireEvent.change(activeDialog().getByLabelText("password"), {
			target: { value: "submitted-password" },
		});
		fireEvent.click(activeDialog().getByRole("button", { name: "create" }));
		closeAndDispose();
		await act(async () => {
			pending.resolve({
				username: "draft-user",
				password: "submitted-password",
			});
			await pending.promise;
		});
		expect(screen.getByDisplayValue("submitted-password")).toBeInTheDocument();
		closeAndDispose();
		fireEvent.click(
			screen.getByRole("button", { name: "webdav:create_webdav_account" }),
		);
		expect(activeDialog().getByLabelText("username")).toHaveValue("");
		expect(activeDialog().getByLabelText("password")).toHaveValue("");
		expect(
			activeDialog().getByRole("button", { name: "create" }),
		).toBeDisabled();
	});

	it("displays every successful overlapping creation and tests the latest credentials", async () => {
		const first = deferred<{ username: string; password: string }>();
		const second = deferred<{ username: string; password: string }>();
		mock.create
			.mockReturnValueOnce(first.promise)
			.mockReturnValueOnce(second.promise);
		mount();
		openCreate();
		fireEvent.click(activeDialog().getByRole("button", { name: "create" }));
		closeAndDispose();
		openCreate();
		fireEvent.click(activeDialog().getByRole("button", { name: "create" }));
		await act(async () => {
			first.resolve({ username: "first-user", password: "first-secret" });
			await first.promise;
		});
		await screen.findByDisplayValue("first-secret");
		await act(async () => {
			second.resolve({ username: "second-user", password: "second-secret" });
			await second.promise;
		});
		expect(screen.getByDisplayValue("first-user")).toBeInTheDocument();
		expect(screen.getByDisplayValue("first-secret")).toBeInTheDocument();
		expect(screen.getByDisplayValue("second-user")).toBeInTheDocument();
		expect(screen.getByDisplayValue("second-secret")).toBeInTheDocument();
		mock.test.mockClear();
		fireEvent.click(
			activeDialog().getByRole("button", { name: "admin:test_connection" }),
		);
		await waitFor(() =>
			expect(mock.test).toHaveBeenCalledWith({
				username: "second-user",
				password: "second-secret",
			}),
		);
	});

	it("reports active create/test failures and allows retry", async () => {
		const createError = new Error("create failed");
		mock.create.mockRejectedValueOnce(createError);
		mount();
		openCreate();
		fireEvent.click(activeDialog().getByRole("button", { name: "create" }));
		await waitFor(() => expect(mock.error).toHaveBeenCalledWith(createError));
		expect(activeDialog().getByLabelText("username")).toHaveValue("draft-user");
		fireEvent.click(activeDialog().getByRole("button", { name: "create" }));
		await screen.findByDisplayValue("created-secret");
		mock.test.mockRejectedValueOnce(new Error("connection failed"));
		fireEvent.click(
			activeDialog().getByRole("button", { name: "admin:test_connection" }),
		);
		await waitFor(() =>
			expect(mock.toastError).toHaveBeenCalledWith(
				"admin:connection_test_failed",
			),
		);
		fireEvent.click(
			activeDialog().getByRole("button", { name: "admin:test_connection" }),
		);
		await waitFor(() =>
			expect(mock.success).toHaveBeenCalledWith("admin:connection_success"),
		);
	});

	it.each(["success", "failure"])(
		"does not replace reopened create form with old %s",
		async (outcome) => {
			const pending = deferred<{ username: string; password: string }>();
			mock.create.mockReturnValueOnce(pending.promise);
			mount();
			openCreate();
			fireEvent.click(activeDialog().getByRole("button", { name: "create" }));
			closeAndDispose();
			openCreate();
			await act(async () => {
				if (outcome === "success")
					pending.resolve({ username: "old-user", password: "old-secret" });
				else pending.reject(new Error("old failure"));
				await pending.promise.catch(() => {});
			});
			if (outcome === "success") {
				expect(screen.getByDisplayValue("old-secret")).toBeInTheDocument();
				// The credential modal temporarily covers the new draft without clearing it.
				closeAndDispose();
			} else expect(screen.queryByDisplayValue("old-secret")).toBeNull();
			expect(activeDialog().getByLabelText("username")).toHaveValue(
				"draft-user",
			);
			expect(
				activeDialog().getByRole("button", { name: "create" }),
			).toBeEnabled();

			expect(mock.error).not.toHaveBeenCalled();
			if (outcome === "success") expect(mock.reload).toHaveBeenCalledTimes(1);
		},
	);

	it.each(["success", "failure"])(
		"ignores a connection %s from a closed credentials session",
		async (outcome) => {
			mount();
			await createCredentials();
			const pending = deferred<void>();
			mock.test.mockReturnValueOnce(pending.promise);
			fireEvent.click(
				activeDialog().getByRole("button", { name: "admin:test_connection" }),
			);
			closeAndDispose();
			await createCredentials();
			mock.success.mockClear();
			await act(async () => {
				if (outcome === "success") pending.resolve();
				else pending.reject(new Error("old connection"));
				await pending.promise.catch(() => {});
			});
			expect(mock.success).not.toHaveBeenCalledWith("admin:connection_success");
			expect(mock.toastError).not.toHaveBeenCalled();
			expect(
				activeDialog().getByRole("button", { name: "admin:test_connection" }),
			).toBeEnabled();
		},
	);

	it("masks closing credentials and stops copy actions before disposal", async () => {
		mount();
		await createCredentials();
		const dialog = activeDialog();
		const copyButtons = dialog.getAllByRole("button");
		for (const button of copyButtons.slice(0, -1)) fireEvent.click(button);
		await waitFor(() =>
			expect(mock.copy).toHaveBeenCalledWith("created-secret"),
		);
		fireEvent.click(dialog.getByRole("button", { name: "dialog-close" }));
		const masked = screen.getByDisplayValue("••••••••");
		expect(screen.queryByDisplayValue("created-secret")).toBeNull();
		mock.copy.mockClear();
		const row = masked.parentElement;
		if (row) fireEvent.click(within(row).getByRole("button"));
		expect(mock.copy).not.toHaveBeenCalled();
	});

	it("clears only the folder when the mode was changed and reverted", async () => {
		mock.items = [
			{
				id: 101,
				user_id: 1,
				team_id: scope === "team" ? 4 : null,
				username: "scoped",
				root_folder_id: 5,
				root_folder_path: "/Docs",
				access_mode: "read_only",
				is_active: true,
				created_at: "2026-03-29T00:00:00Z",
			},
		];
		mount();
		fireEvent.click(screen.getByRole("button", { name: "edit" }));
		const [mode, folder] = activeDialog().getAllByTestId("lifecycle-select");
		fireEvent.change(mode, { target: { value: "read_write" } });
		fireEvent.change(mode, { target: { value: "read_only" } });
		const save = activeDialog().getByRole("button", { name: "save" });
		expect(save).toBeDisabled();
		fireEvent.change(folder, { target: { value: "__all__" } });
		fireEvent.click(save);
		await waitFor(() => expect(mock.reload).toHaveBeenCalledTimes(1));
		expect(mock.update.mock.calls).toStrictEqual([
			[101, { root_folder_id: null }],
		]);
	});

	it.each(["success", "failure"])(
		"ignores stale edit %s after switching to another account",
		async (outcome) => {
			mock.items = [
				{
					id: 101,
					user_id: 1,
					team_id: scope === "team" ? 4 : null,
					username: "account-one",
					root_folder_id: null,
					root_folder_path: null,
					access_mode: "read_write",
					is_active: true,
					created_at: "2026-03-29T00:00:00Z",
					updated_at: "2026-03-29T00:00:00Z",
					user: null,
				},
				{
					id: 102,
					user_id: 1,
					team_id: scope === "team" ? 4 : null,
					username: "account-two",
					root_folder_id: null,
					root_folder_path: null,
					access_mode: "read_write",
					is_active: true,
					created_at: "2026-03-28T00:00:00Z",
					updated_at: "2026-03-28T00:00:00Z",
					user: null,
				},
			];
			const pending = deferred<void>();
			mock.update.mockReturnValueOnce(pending.promise);
			mount();

			// Open edit for account-one, change access mode, submit.
			const editButtons = screen.getAllByRole("button", { name: "edit" });
			fireEvent.click(editButtons[0]);
			expect(activeDialog().getByLabelText("username")).toHaveValue(
				"account-one",
			);
			const selects = activeDialog().getAllByTestId("lifecycle-select");
			fireEvent.change(selects[0], { target: { value: "read_only" } });
			fireEvent.click(activeDialog().getByRole("button", { name: "save" }));
			expect(mock.update.mock.calls).toStrictEqual([
				[101, { access_mode: "read_only" }],
			]);

			// Close and switch to editing account-two while the first PATCH is in flight.
			closeAndDispose();
			fireEvent.click(screen.getAllByRole("button", { name: "edit" })[1]);
			expect(activeDialog().getByLabelText("username")).toHaveValue(
				"account-two",
			);

			await act(async () => {
				if (outcome === "success") pending.resolve();
				else pending.reject(new Error("stale edit failure"));
				await pending.promise.catch(() => {});
			});

			// The newly opened edit dialog for account-two must stay open and untouched.
			expect(activeDialog().getByLabelText("username")).toHaveValue(
				"account-two",
			);
			expect(mock.error).not.toHaveBeenCalled();
			if (outcome === "success") {
				expect(mock.reload).toHaveBeenCalledTimes(1);
			}
		},
	);
});
