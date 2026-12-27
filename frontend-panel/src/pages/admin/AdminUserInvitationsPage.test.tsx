import {
	act,
	fireEvent,
	render,
	screen,
	waitFor,
} from "@testing-library/react";
import { MemoryRouter, useLocation, useNavigate } from "react-router-dom";
import { beforeEach, describe, expect, it, vi } from "vitest";
import AdminUserInvitationsPage from "@/pages/admin/AdminUserInvitationsPage";
import { deferred } from "@/test/deferred";
import type {
	AdminUserInvitationInfo,
	CreateUserInvitationRequest,
} from "@/types/api";

const mockState = vi.hoisted(() => ({
	createInvitation: vi.fn(),
	handleApiError: vi.fn(),
	listInvitations: vi.fn(),
	revokeInvitation: vi.fn(),
	toastSuccess: vi.fn(),
}));

vi.mock("react-i18next", () => ({
	useTranslation: () => ({
		t: (key: string, options?: Record<string, unknown>) => {
			if (key === "entries_page") {
				return `entries:${options?.current}/${options?.pages}/${options?.total}`;
			}
			if (key === "page_size_option") {
				return `page-size:${options?.count}`;
			}
			if (key === "confirm_revoke_invitation") {
				return `confirm_revoke_invitation:${options?.email}`;
			}
			return key.replace(/^core:/, "");
		},
	}),
}));

vi.mock("@/i18n", () => ({
	default: {
		language: "en",
		t: (key: string) => key.replace(/^core:/, ""),
	},
	ensureAllI18nNamespaces: vi.fn().mockResolvedValue(undefined),
	ensureI18nNamespaces: vi.fn().mockResolvedValue(undefined),
}));

vi.mock("sonner", () => ({
	toast: {
		success: (...args: unknown[]) => mockState.toastSuccess(...args),
	},
}));

vi.mock("@/components/admin/AdminPagination", () => ({
	AdminPagination: ({
		onNext,
		onPageSizeChange,
		onPrevious,
		pageSizeOptions,
		total,
	}: {
		onNext: () => void;
		onPageSizeChange: (value: string | null) => void;
		onPrevious: () => void;
		pageSizeOptions: Array<{ label: string; value: string }>;
		total: number;
	}) =>
		total > 0 ? (
			<div>
				<button type="button" onClick={onPrevious}>
					prev-page
				</button>
				<button type="button" onClick={onNext}>
					next-page
				</button>
				<button
					type="button"
					onClick={() => onPageSizeChange(pageSizeOptions[0]?.value ?? null)}
				>
					page-size
				</button>
			</div>
		) : null,
}));

vi.mock("@/components/admin/admin-users-page/InviteUserDialog", () => ({
	InviteUserDialog: ({
		createdInvitation,
		errors,
		form,
		onFieldChange,
		onFieldValidate,
		onOpenChange,
		onSubmit,
		open,
	}: {
		createdInvitation: AdminUserInvitationInfo | null;
		errors: Partial<CreateUserInvitationRequest>;
		form: CreateUserInvitationRequest;
		onFieldChange: (
			key: keyof CreateUserInvitationRequest,
			value: string,
		) => void;
		onFieldValidate: (
			key: keyof CreateUserInvitationRequest,
			value: string,
		) => void;
		onOpenChange: (open: boolean) => void;
		onSubmit: React.FormEventHandler<HTMLFormElement>;
		open: boolean;
	}) =>
		open ? (
			<form onSubmit={onSubmit}>
				<label htmlFor="invite-email">email</label>
				<input
					id="invite-email"
					value={form.email}
					onChange={(event) => {
						onFieldChange("email", event.target.value);
						onFieldValidate("email", event.target.value.trim());
					}}
				/>
				{errors.email ? <div>{errors.email}</div> : null}
				{createdInvitation ? (
					<div>created:{createdInvitation.email}</div>
				) : null}
				<button type="button" onClick={() => onOpenChange(false)}>
					close-invite
				</button>
				<button type="submit">send_invitation</button>
			</form>
		) : null,
}));

vi.mock("@/components/admin/admin-users-page/UserInvitationsTable", () => ({
	UserInvitationsTableHeader: () => <div>invitation-header</div>,
	UserInvitationsTableRow: ({
		invitation,
		onRevokeInvitation,
		revokingInvitationId,
	}: {
		invitation: AdminUserInvitationInfo;
		onRevokeInvitation: (invitation: AdminUserInvitationInfo) => void;
		revokingInvitationId: number | null;
	}) => (
		<div>
			<span>{invitation.email}</span>
			<span>{invitation.status}</span>
			<button
				type="button"
				disabled={revokingInvitationId === invitation.id}
				onClick={() => onRevokeInvitation(invitation)}
			>
				revoke:{invitation.id}
			</button>
		</div>
	),
	UserInvitationsTable: ({
		invitations,
		onRevokeInvitation,
		revokingInvitationId,
	}: {
		invitations: AdminUserInvitationInfo[];
		onRevokeInvitation: (invitation: AdminUserInvitationInfo) => void;
		revokingInvitationId: number | null;
	}) => (
		<div>
			{invitations.map((invitation) => (
				<div key={invitation.id}>
					<span>{invitation.email}</span>
					<span>{invitation.status}</span>
					<button
						type="button"
						disabled={revokingInvitationId === invitation.id}
						onClick={() => onRevokeInvitation(invitation)}
					>
						revoke:{invitation.id}
					</button>
				</div>
			))}
		</div>
	),
}));

vi.mock("@/components/common/ConfirmDialog", () => ({
	ConfirmDialog: ({
		confirmLabel,
		description,
		onConfirm,
		open,
		title,
	}: {
		confirmLabel: string;
		description?: string;
		onConfirm: () => void;
		open: boolean;
		title: string;
	}) =>
		open ? (
			<div>
				<div>{title}</div>
				<div>{description}</div>
				<button type="button" onClick={onConfirm}>
					{confirmLabel}
				</button>
			</div>
		) : null,
}));

vi.mock("@/components/common/EmptyState", () => ({
	EmptyState: ({
		action,
		description,
		title,
	}: {
		action?: React.ReactNode;
		description?: string;
		title: string;
	}) => (
		<div>
			<div>{title}</div>
			<div>{description}</div>
			<div>{action}</div>
		</div>
	),
}));

vi.mock("@/components/common/SkeletonTable", () => ({
	SkeletonTable: ({ columns, rows }: { columns: number; rows: number }) => (
		<div>{`skeleton:${columns}:${rows}`}</div>
	),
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
	}: {
		actions?: React.ReactNode;
		description: string;
		title: string;
	}) => (
		<div>
			<h1>{title}</h1>
			<p>{description}</p>
			<div>{actions}</div>
		</div>
	),
}));

vi.mock("@/components/layout/AdminPageShell", () => ({
	AdminPageShell: ({ children }: { children: React.ReactNode }) => (
		<div>{children}</div>
	),
}));

vi.mock("@/components/ui/button", () => ({
	Button: ({
		children,
		disabled,
		onClick,
		type,
	}: {
		children?: React.ReactNode;
		disabled?: boolean;
		onClick?: () => void;
		type?: "button" | "submit";
	}) => (
		<button type={type ?? "button"} disabled={disabled} onClick={onClick}>
			{children}
		</button>
	),
}));

vi.mock("@/components/ui/icon", () => ({
	Icon: ({ name }: { name: string }) => <span>{name}</span>,
}));

vi.mock("@/hooks/useApiError", () => ({
	handleApiError: (...args: unknown[]) => mockState.handleApiError(...args),
}));

vi.mock("@/hooks/usePageTitle", () => ({
	usePageTitle: vi.fn(),
}));

vi.mock("@/lib/clipboard", () => ({}));

vi.mock("@/services/adminService", () => ({
	adminUserService: {
		createInvitation: (...args: unknown[]) =>
			mockState.createInvitation(...args),
		listInvitations: (...args: unknown[]) => mockState.listInvitations(...args),
		revokeInvitation: (...args: unknown[]) =>
			mockState.revokeInvitation(...args),
	},
}));

function createInvitation(
	overrides: Partial<AdminUserInvitationInfo> = {},
): AdminUserInvitationInfo {
	return {
		accepted_at: null,
		accepted_user_id: null,
		created_at: "2026-06-07T10:00:00Z",
		email: "invitee@example.com",
		expires_at: "2026-06-10T10:00:00Z",
		id: 101,
		invited_by: 1,
		mail_queued: false,
		revoked_at: null,
		status: "pending",
		updated_at: "2026-06-07T10:00:00Z",
		...overrides,
	};
}

function LocationProbe() {
	const location = useLocation();
	const navigate = useNavigate();

	return (
		<>
			<div data-testid="location-path">{location.pathname}</div>
			<div data-testid="location-search">{location.search}</div>
			<button
				type="button"
				onClick={() =>
					navigate("/admin/users/invitations?offset=40&pageSize=10")
				}
			>
				go-to-offset-40
			</button>
		</>
	);
}

function renderPage(initialEntry = "/admin/users/invitations") {
	return render(
		<MemoryRouter initialEntries={[initialEntry]}>
			<LocationProbe />
			<AdminUserInvitationsPage />
		</MemoryRouter>,
	);
}

describe("AdminUserInvitationsPage", () => {
	beforeEach(() => {
		mockState.createInvitation.mockReset();
		mockState.handleApiError.mockReset();
		mockState.listInvitations.mockReset();
		mockState.revokeInvitation.mockReset();
		mockState.toastSuccess.mockReset();

		mockState.createInvitation.mockResolvedValue(createInvitation());
		mockState.listInvitations.mockResolvedValue({
			items: [createInvitation()],
			total: 1,
		});
		mockState.revokeInvitation.mockImplementation(async (id) =>
			createInvitation({
				id,
				revoked_at: "2026-06-07T11:00:00Z",
				status: "revoked",
			}),
		);
	});

	it("loads invitations from query params and navigates back to users", async () => {
		renderPage("/admin/users/invitations?pageSize=10");

		await waitFor(() => {
			expect(mockState.listInvitations).toHaveBeenCalledWith({
				after_created_at: undefined,
				after_id: undefined,
				limit: 10,
			});
		});
		expect(screen.getByText("user_invitations")).toBeInTheDocument();
		expect(await screen.findByText("invitee@example.com")).toBeInTheDocument();

		fireEvent.click(screen.getByRole("button", { name: /back_to_users/i }));

		expect(screen.getByTestId("location-path").textContent).toBe(
			"/admin/users",
		);
	});

	it("revokes pending invitations in place", async () => {
		renderPage();

		expect(await screen.findByText("invitee@example.com")).toBeInTheDocument();

		fireEvent.click(screen.getByRole("button", { name: "revoke:101" }));

		expect(
			screen.getByText("confirm_revoke_invitation:invitee@example.com"),
		).toBeInTheDocument();

		fireEvent.click(screen.getByRole("button", { name: "revoke_invitation" }));

		await waitFor(() => {
			expect(mockState.revokeInvitation).toHaveBeenCalledWith(101);
		});
		expect(await screen.findByText("revoked")).toBeInTheDocument();
		expect(mockState.toastSuccess).toHaveBeenCalledWith("invitation_revoked");
	});

	it("paginates with backend cursors and keeps page size in the URL", async () => {
		mockState.listInvitations.mockResolvedValue({
			items: [createInvitation()],
			next_cursor: { id: 20, value: "2026-06-07T10:00:00Z" },
			total: 100,
		});

		renderPage("/admin/users/invitations?pageSize=10");

		await waitFor(() => {
			expect(mockState.listInvitations).toHaveBeenCalledWith({
				after_created_at: undefined,
				after_id: undefined,
				limit: 10,
			});
		});
		expect(screen.getByTestId("location-search").textContent).toBe(
			"?pageSize=10",
		);

		fireEvent.click(screen.getByRole("button", { name: "next-page" }));

		await waitFor(() => {
			expect(mockState.listInvitations).toHaveBeenLastCalledWith({
				after_created_at: "2026-06-07T10:00:00Z",
				after_id: 20,
				limit: 10,
			});
		});
		expect(screen.getByTestId("location-search").textContent).toBe(
			"?pageSize=10",
		);

		fireEvent.click(screen.getByRole("button", { name: "prev-page" }));

		await waitFor(() => {
			expect(mockState.listInvitations).toHaveBeenLastCalledWith({
				after_created_at: undefined,
				after_id: undefined,
				limit: 10,
			});
		});
	});

	it("normalizes invalid pagination params in the URL", async () => {
		mockState.listInvitations.mockResolvedValue({
			items: [createInvitation()],
			total: 1,
		});

		renderPage("/admin/users/invitations?pageSize=999");

		await waitFor(() => {
			expect(mockState.listInvitations).toHaveBeenCalledWith({
				after_created_at: undefined,
				after_id: undefined,
				limit: 20,
			});
		});
		await waitFor(() => {
			expect(screen.getByTestId("location-search").textContent).toBe("");
		});
	});

	it("returns to the previous cursor page when a later page is empty", async () => {
		mockState.listInvitations
			.mockResolvedValueOnce({
				items: [createInvitation()],
				next_cursor: { id: 20, value: "2026-06-07T10:00:00Z" },
				total: 25,
			})
			.mockResolvedValueOnce({
				items: [],
				next_cursor: null,
				total: 25,
			})
			.mockResolvedValueOnce({
				items: [createInvitation({ email: "back@example.com" })],
				next_cursor: { id: 20, value: "2026-06-07T10:00:00Z" },
				total: 25,
			});

		renderPage("/admin/users/invitations?pageSize=10");
		await screen.findByText("invitee@example.com");

		fireEvent.click(screen.getByRole("button", { name: "next-page" }));

		await waitFor(() => {
			expect(mockState.listInvitations).toHaveBeenLastCalledWith({
				after_created_at: undefined,
				after_id: undefined,
				limit: 10,
			});
		});
		expect(await screen.findByText("back@example.com")).toBeInTheDocument();
	});

	it("creates an invitation and refreshes the current list", async () => {
		mockState.listInvitations
			.mockResolvedValueOnce({
				items: [],
				total: 0,
			})
			.mockResolvedValueOnce({
				items: [createInvitation({ email: "new@example.com" })],
				total: 1,
			});
		mockState.createInvitation.mockResolvedValueOnce(
			createInvitation({ email: "new@example.com" }),
		);

		renderPage();

		expect(await screen.findByText("no_invitations")).toBeInTheDocument();

		fireEvent.click(
			screen.getAllByRole("button", { name: /invite_user/i })[0] as HTMLElement,
		);
		fireEvent.change(screen.getByLabelText("email"), {
			target: { value: " new@example.com " },
		});
		fireEvent.click(screen.getByRole("button", { name: "send_invitation" }));

		await waitFor(() => {
			expect(mockState.createInvitation).toHaveBeenCalledWith({
				email: "new@example.com",
			});
		});
		await waitFor(() => {
			expect(mockState.listInvitations).toHaveBeenCalledTimes(2);
		});
		expect(await screen.findByText("new@example.com")).toBeInTheDocument();
		expect(mockState.toastSuccess).toHaveBeenCalledWith("invitation_created");
	});

	it("resets pagination after creating an invitation away from the first page", async () => {
		mockState.listInvitations.mockResolvedValue({
			items: [createInvitation()],
			next_cursor: { id: 20, value: "2026-06-07T10:00:00Z" },
			total: 50,
		});
		mockState.createInvitation.mockResolvedValueOnce(
			createInvitation({
				email: "page-reset@example.com",
			}),
		);

		renderPage("/admin/users/invitations?pageSize=10");
		await screen.findByText("invitee@example.com");
		fireEvent.click(screen.getByRole("button", { name: "next-page" }));
		await waitFor(() => {
			expect(mockState.listInvitations).toHaveBeenLastCalledWith({
				after_created_at: "2026-06-07T10:00:00Z",
				after_id: 20,
				limit: 10,
			});
		});

		fireEvent.click(
			screen.getAllByRole("button", { name: /invite_user/i })[0] as HTMLElement,
		);
		fireEvent.change(screen.getByLabelText("email"), {
			target: { value: " page-reset@example.com " },
		});
		fireEvent.click(screen.getByRole("button", { name: "send_invitation" }));

		await waitFor(() => {
			expect(mockState.createInvitation).toHaveBeenCalledWith({
				email: "page-reset@example.com",
			});
		});
		await waitFor(() => {
			expect(screen.getByTestId("location-search").textContent).toBe(
				"?pageSize=10",
			);
		});
		await waitFor(() => {
			expect(mockState.listInvitations).toHaveBeenLastCalledWith({
				after_created_at: undefined,
				after_id: undefined,
				limit: 10,
			});
		});

		expect(
			screen.getByText("created:page-reset@example.com"),
		).toBeInTheDocument();
	});

	it("validates invite email and resets the dialog when closed", async () => {
		mockState.listInvitations.mockResolvedValue({
			items: [],
			total: 0,
		});

		renderPage();

		expect(await screen.findByText("no_invitations")).toBeInTheDocument();

		fireEvent.click(
			screen.getAllByRole("button", { name: /invite_user/i })[0] as HTMLElement,
		);
		fireEvent.change(screen.getByLabelText("email"), {
			target: { value: "bad" },
		});
		fireEvent.click(screen.getByRole("button", { name: "send_invitation" }));

		expect(mockState.createInvitation).not.toHaveBeenCalled();
		expect(screen.getByText("email_format")).toBeInTheDocument();

		fireEvent.click(screen.getByRole("button", { name: "close-invite" }));
		fireEvent.click(
			screen.getAllByRole("button", { name: /invite_user/i })[0] as HTMLElement,
		);

		expect(screen.queryByText("email_format")).not.toBeInTheDocument();
		expect(screen.getByLabelText("email")).toHaveValue("");
	});
	it.each(["active", "unmounted"])(
		"limits invitation failure feedback to the %s owner",
		async (state) => {
			const pending = deferred<AdminUserInvitationInfo>();
			mockState.createInvitation.mockReturnValueOnce(pending.promise);
			const { unmount } = renderPage();
			await screen.findByRole("button", { name: /invite_user/i });
			fireEvent.click(
				screen.getAllByRole("button", { name: /invite_user/i })[0],
			);
			fireEvent.change(screen.getByLabelText("email"), {
				target: { value: "new@example.com" },
			});
			fireEvent.click(screen.getByRole("button", { name: "send_invitation" }));
			if (state === "unmounted") unmount();
			const error = new Error("invitation rejected");
			await act(async () => {
				pending.reject(error);
				await pending.promise.catch(() => {});
			});
			if (state === "active")
				expect(mockState.handleApiError).toHaveBeenCalledWith(error);
			else expect(mockState.handleApiError).not.toHaveBeenCalled();
		},
	);
});
