import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { UserDetailEditorBody } from "@/components/admin/user-detail/UserDetailEditorBody";
import type { StoragePolicyGroup, UserInfo } from "@/types/api";

vi.mock("react-i18next", () => ({
	useTranslation: () => ({
		t: (key: string) => key.replace(/^core:/, ""),
	}),
}));

vi.mock("sonner", () => ({
	toast: {
		success: vi.fn(),
	},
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

vi.mock("@/components/layout/AdminPageHeader", () => ({
	AdminPageHeader: ({
		actions,
		description,
		title,
	}: {
		actions?: React.ReactNode;
		description?: string;
		title: string;
	}) => (
		<header>
			<h1>{title}</h1>
			<p>{description}</p>
			{actions}
		</header>
	),
}));

vi.mock("@/components/ui/icon", () => ({
	Icon: ({ name }: { name: string }) => <span>{name}</span>,
}));

vi.mock("@/components/ui/input", () => ({
	Input: ({ ...props }: React.InputHTMLAttributes<HTMLInputElement>) => (
		<input {...props} />
	),
}));

vi.mock("@/components/ui/label", () => ({
	Label: ({
		children,
		htmlFor,
	}: {
		children: React.ReactNode;
		htmlFor?: string;
	}) => <label htmlFor={htmlFor}>{children}</label>,
}));

vi.mock("@/components/ui/switch", () => ({
	Switch: ({
		"aria-label": ariaLabel,
		checked,
		disabled,
		onCheckedChange,
	}: {
		"aria-label"?: string;
		checked?: boolean;
		disabled?: boolean;
		onCheckedChange?: (value: boolean) => void;
	}) => (
		<button
			type="button"
			role="switch"
			aria-checked={checked}
			aria-label={ariaLabel}
			disabled={disabled}
			onClick={() => onCheckedChange?.(!checked)}
		/>
	),
}));

vi.mock("@/hooks/useApiError", () => ({
	handleApiError: vi.fn(),
}));

vi.mock("@/lib/validation", () => ({
	passwordSchema: {
		safeParse: (value: string) =>
			value.length >= 8
				? { success: true }
				: {
						success: false,
						error: { issues: [{ message: "password-short" }] },
					},
	},
}));

vi.mock("@/services/adminService", () => ({
	adminUserService: {
		resetMfa: vi.fn(),
		resetPassword: vi.fn(),
		revokeSessions: vi.fn(),
	},
}));

vi.mock("@/components/admin/user-detail/UserDetailSidebar", () => ({
	UserDetailSidebar: ({ user }: { user: UserInfo }) => (
		<aside>{user.username}</aside>
	),
}));

vi.mock("@/components/admin/user-detail/UserProfileSection", () => ({
	UserProfileSection: ({
		children,
		onDraftEmailVerifiedChange,
		onDraftRoleChange,
		onDraftStatusChange,
	}: {
		children: React.ReactNode;
		onDraftEmailVerifiedChange: (value: boolean) => void;
		onDraftRoleChange: (value: "admin" | "user") => void;
		onDraftStatusChange: (value: "active" | "disabled") => void;
	}) => (
		<section>
			profile-section
			<button type="button" onClick={() => onDraftEmailVerifiedChange(false)}>
				mark-unverified
			</button>
			<button type="button" onClick={() => onDraftRoleChange("admin")}>
				make-admin
			</button>
			<button type="button" onClick={() => onDraftStatusChange("disabled")}>
				disable-user
			</button>
			{children}
		</section>
	),
}));

vi.mock("@/components/admin/user-detail/UserPolicyGroupSection", () => ({
	UserPolicyGroupSection: ({
		onDraftPolicyGroupIdChange,
	}: {
		onDraftPolicyGroupIdChange: (value: number | null) => void;
	}) => (
		<section>
			policy-section
			<button type="button" onClick={() => onDraftPolicyGroupIdChange(9)}>
				assign-policy-group
			</button>
		</section>
	),
}));

function user(overrides: Partial<UserInfo> = {}): UserInfo {
	return {
		created_at: "2026-03-28T00:00:00Z",
		email: "alice@example.com",
		email_standing: "assumed",
		email_verified: true,
		email_verified_at: null,
		id: 11,
		must_change_password: false,
		email_change_pending: false,
		policy_group_id: null,
		profile: {
			avatar: {
				source: "none",
				url_512: null,
				url_1024: null,
				version: 0,
			},
			display_name: null,
		},
		role: "user",
		status: "active",
		storage_quota: 0,
		storage_used: 0,
		updated_at: "2026-03-28T00:00:00Z",
		username: "alice",
		...overrides,
	};
}

function renderEditor(overrides: Partial<UserInfo> = {}) {
	const currentUser = user(overrides);
	const onUpdate = vi.fn().mockResolvedValue(currentUser);
	render(
		<UserDetailEditorBody
			onBack={vi.fn()}
			onRefreshPolicyGroups={vi.fn().mockResolvedValue(undefined)}
			onUpdate={onUpdate}
			policyGroups={[] satisfies StoragePolicyGroup[]}
			policyGroupsLoading={false}
			user={currentUser}
		/>,
	);
	return { onUpdate };
}

describe("UserDetailEditorBody forced password-change control", () => {
	beforeEach(() => {
		vi.clearAllMocks();
	});

	it("saves enabling the forced password-change flag through the user PATCH payload", async () => {
		const { onUpdate } = renderEditor();

		expect(
			screen.queryByRole("button", { name: /save_changes/i }),
		).not.toBeInTheDocument();

		fireEvent.click(
			screen.getByRole("switch", { name: "force_password_change" }),
		);
		fireEvent.click(
			screen.getAllByRole("button", { name: /save_changes/i })[0],
		);

		await waitFor(() => {
			expect(onUpdate).toHaveBeenCalledWith(11, {
				must_change_password: true,
			});
		});
	});

	it("saves clearing an existing forced password-change flag", async () => {
		const { onUpdate } = renderEditor({ must_change_password: true });

		expect(
			screen.getByText("force_password_change_enabled"),
		).toBeInTheDocument();
		fireEvent.click(
			screen.getByRole("switch", { name: "force_password_change" }),
		);
		fireEvent.click(
			screen.getAllByRole("button", { name: /save_changes/i })[0],
		);

		await waitFor(() => {
			expect(onUpdate).toHaveBeenCalledWith(11, {
				must_change_password: false,
			});
		});
	});

	it("saves profile field and policy group changes into one PATCH payload", async () => {
		const currentUser = user();
		const onUpdate = vi.fn().mockResolvedValue(currentUser);
		render(
			<UserDetailEditorBody
				onBack={vi.fn()}
				onRefreshPolicyGroups={vi.fn().mockResolvedValue(undefined)}
				onUpdate={onUpdate}
				policyGroups={[
					{
						created_at: "2026-04-01T00:00:00Z",
						description: "",
						id: 9,
						is_default: false,
						is_enabled: true,
						items: [
							{
								id: 1,
								max_file_size: 0,
								min_file_size: 0,
								policy: {
									id: 3,
									name: "Primary",
								},
								policy_id: 3,
								priority: 1,
							},
						],
						name: "Primary",
						updated_at: "2026-04-01T00:00:00Z",
					},
				]}
				policyGroupsLoading={false}
				user={currentUser}
			/>,
		);

		fireEvent.click(screen.getByRole("button", { name: "mark-unverified" }));
		fireEvent.click(screen.getByRole("button", { name: "make-admin" }));
		fireEvent.click(screen.getByRole("button", { name: "disable-user" }));
		fireEvent.click(
			screen.getByRole("button", { name: "assign-policy-group" }),
		);
		fireEvent.click(
			screen.getAllByRole("button", { name: /save_changes/i })[0],
		);

		await waitFor(() => {
			expect(onUpdate).toHaveBeenCalledWith(11, {
				email_verified: false,
				policy_group_id: 9,
				role: "admin",
				status: "disabled",
			});
		});
	});

	it("does not show a save action when the toggle returns to its original value", () => {
		renderEditor();

		const toggle = screen.getByRole("switch", {
			name: "force_password_change",
		});
		fireEvent.click(toggle);
		expect(
			screen.getAllByRole("button", { name: /save_changes/i })[0],
		).toBeInTheDocument();
		fireEvent.click(toggle);

		expect(
			screen.queryByRole("button", { name: /save_changes/i }),
		).not.toBeInTheDocument();
	});
});
