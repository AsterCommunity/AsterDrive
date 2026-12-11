import {
	act,
	fireEvent,
	render,
	screen,
	waitFor,
	within,
} from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { AdminTeamDetailEditor } from "@/components/admin/AdminTeamDetailEditor";
import { formatStorageQuotaDraft } from "@/lib/storageQuota";
import { createTeamAuditPage } from "@/test/fixtures";
import type { AdminTeamAuditLogListQuery, UserSummary } from "@/types/api";

vi.mock("@/components/files/WorkspaceActivityFeed", () => ({
	WorkspaceActivityFeed: () => <div data-testid="workspace-activity-feed" />,
}));

const mockState = vi.hoisted(() => ({
	handleApiError: vi.fn(),
	toastError: vi.fn(),
	toastSuccess: vi.fn(),
}));

const adminTeamServiceMocks = vi.hoisted(() => ({
	addMember: vi.fn(),
	delete: vi.fn(),
	get: vi.fn(),
	listAuditLogs: vi.fn(),
	listMembers: vi.fn(),
	removeMember: vi.fn(),
	restore: vi.fn(),
	update: vi.fn(),
	updateMember: vi.fn(),
}));

function createUserSummary(): UserSummary {
	return {
		id: 1,
		username: "root",
		profile: {
			display_name: "Root",
			avatar: {
				source: "none",
				url_1024: null,
				url_512: null,
				version: 0,
			},
		},
	};
}

vi.mock("react-i18next", () => ({
	useTranslation: () => ({
		t: (key: string) => key,
	}),
}));

vi.mock("sonner", () => ({
	toast: {
		error: (...args: unknown[]) => mockState.toastError(...args),
		success: (...args: unknown[]) => mockState.toastSuccess(...args),
	},
}));

vi.mock("@/hooks/useApiError", () => ({
	handleApiError: (...args: unknown[]) => mockState.handleApiError(...args),
}));

vi.mock("@/services/adminService", () => ({
	adminTeamService: adminTeamServiceMocks,
}));

describe("AdminTeamDetailEditor", () => {
	beforeEach(() => {
		mockState.handleApiError.mockReset();
		mockState.toastError.mockReset();
		mockState.toastSuccess.mockReset();
		adminTeamServiceMocks.addMember.mockReset();
		adminTeamServiceMocks.delete.mockReset();
		adminTeamServiceMocks.get.mockReset();
		adminTeamServiceMocks.listAuditLogs.mockReset();
		adminTeamServiceMocks.listMembers.mockReset();
		adminTeamServiceMocks.removeMember.mockReset();
		adminTeamServiceMocks.restore.mockReset();
		adminTeamServiceMocks.update.mockReset();
		adminTeamServiceMocks.updateMember.mockReset();

		adminTeamServiceMocks.get.mockResolvedValue({
			archived_at: null,
			created_at: "2026-04-01T00:00:00Z",
			created_by: createUserSummary(),
			description: "Team description",
			id: 14,
			member_count: 8,
			name: "Product",
			policy_group_id: 5,
			storage_quota: 1024,
			storage_used: 512,
			updated_at: "2026-04-02T00:00:00Z",
		});
		adminTeamServiceMocks.listMembers.mockResolvedValue({
			items: [],
			manager_count: 1,
			owner_count: 1,
			total: 0,
		});
		adminTeamServiceMocks.listAuditLogs.mockResolvedValue({
			items: [],
			total: 0,
		});
	});

	it("withholds the workspace link until team lookup completes", async () => {
		const team = await adminTeamServiceMocks.get(14);
		let resolve!: (value: unknown) => void;
		adminTeamServiceMocks.get.mockReturnValueOnce(
			new Promise((done) => {
				resolve = done;
			}),
		);
		render(
			<AdminTeamDetailEditor
				teamId={14}
				onBack={vi.fn()}
				onPageTabChange={vi.fn()}
				onRefreshPolicyGroups={async () => {}}
				pageTab="overview"
				policyGroups={[]}
				policyGroupsLoading={false}
			/>,
		);
		expect(
			screen.queryByRole("link", { name: "content_view_workspace" }),
		).not.toBeInTheDocument();
		await act(async () => resolve(team));
		const link = await screen.findByRole("link", {
			name: "content_view_workspace",
		});
		expect(link).toHaveAttribute("href", "/admin/teams/14/files");
		expect(link).toHaveAttribute("target", "_blank");
		expect(link).toHaveAttribute("rel", "noopener noreferrer");
	});

	it("uses a fixed shell and a native scrollable detail column in page layout", async () => {
		const { container } = render(
			<AdminTeamDetailEditor
				onBack={vi.fn()}
				onPageTabChange={vi.fn()}
				onRefreshPolicyGroups={async () => undefined}
				pageTab="overview"
				policyGroups={[
					{
						created_at: "2026-04-01T00:00:00Z",
						description: "",
						id: 5,
						is_default: false,
						is_enabled: true,
						items: [
							{
								id: 1,
								max_file_size: 0,
								min_file_size: 0,
								policy: {
									id: 7,
									name: "Default",
								},
								policy_id: 7,
								priority: 1,
							},
						],
						name: "Primary",
						updated_at: "2026-04-01T00:00:00Z",
					},
				]}
				policyGroupsLoading={false}
				teamId={14}
			/>,
		);

		await waitFor(() => {
			expect(adminTeamServiceMocks.get).toHaveBeenCalledWith(14);
			expect(adminTeamServiceMocks.listMembers).toHaveBeenCalled();
			expect(adminTeamServiceMocks.listAuditLogs).toHaveBeenCalled();
		});

		expect(
			container.querySelector(
				".flex.min-h-0.flex-1.flex-col.overflow-y-auto.lg\\:overflow-hidden",
			),
		).not.toBeNull();
		expect(
			container.querySelector(
				".grid.min-h-full.gap-8.lg\\:h-full.lg\\:min-h-0.lg\\:flex-1",
			),
		).not.toBeNull();
		expect(
			container.querySelector(
				"aside.rounded-xl.bg-muted\\/30.lg\\:overflow-y-auto",
			),
		).not.toBeNull();
		expect(
			container.querySelector(
				".min-h-0.min-w-0.lg\\:flex.lg\\:h-full.lg\\:flex-col.lg\\:overflow-hidden",
			),
		).not.toBeNull();
		expect(
			container.querySelector(
				".flex.flex-col.lg\\:h-full.lg\\:min-h-0.lg\\:flex-1.lg\\:overflow-hidden",
			),
		).not.toBeNull();
		expect(
			container.querySelector(
				".px-6.pt-4.pb-6.lg\\:min-h-0.lg\\:flex-1.lg\\:overflow-y-auto",
			),
		).not.toBeNull();
		expect(container.querySelector('[data-slot="scroll-area"]')).toBeNull();

		const membersTab = screen.getByRole("tab", {
			name: "settings:settings_team_members",
		});
		expect(membersTab).toHaveClass("min-w-0");
		expect(membersTab).toHaveClass("flex-none");
		expect(membersTab.parentElement).toHaveClass("w-full", "gap-5", "border-b");
		expect(membersTab.parentElement).not.toHaveClass("overflow-x-auto");
	});

	it("keeps the overview name input mounted while editing in page layout", async () => {
		render(
			<AdminTeamDetailEditor
				onBack={vi.fn()}
				onPageTabChange={vi.fn()}
				onRefreshPolicyGroups={async () => undefined}
				pageTab="overview"
				policyGroups={[
					{
						created_at: "2026-04-01T00:00:00Z",
						description: "",
						id: 5,
						is_default: false,
						is_enabled: true,
						items: [
							{
								id: 1,
								max_file_size: 0,
								min_file_size: 0,
								policy: {
									id: 7,
									name: "Default",
								},
								policy_id: 7,
								priority: 1,
							},
						],
						name: "Primary",
						updated_at: "2026-04-01T00:00:00Z",
					},
				]}
				policyGroupsLoading={false}
				teamId={14}
			/>,
		);

		const input = (await screen.findByLabelText(
			"core:name",
		)) as HTMLInputElement;
		await waitFor(() => {
			expect(input).not.toBeDisabled();
		});
		fireEvent.change(input, { target: { value: "Product Ops" } });

		expect(input.isConnected).toBe(true);
		expect(screen.getByLabelText("core:name")).toBe(input);
		expect(input.value).toBe("Product Ops");
	});

	it("converts the overview quota field from MB to bytes when saving", async () => {
		adminTeamServiceMocks.get.mockResolvedValueOnce({
			archived_at: null,
			created_at: "2026-04-01T00:00:00Z",
			created_by: createUserSummary(),
			description: "Team description",
			id: 14,
			member_count: 8,
			name: "Product",
			policy_group_id: 5,
			storage_quota: 10 * 1024 * 1024,
			storage_used: 512,
			updated_at: "2026-04-02T00:00:00Z",
		});

		render(
			<AdminTeamDetailEditor
				onBack={vi.fn()}
				onPageTabChange={vi.fn()}
				onRefreshPolicyGroups={async () => undefined}
				pageTab="overview"
				policyGroups={[
					{
						created_at: "2026-04-01T00:00:00Z",
						description: "",
						id: 5,
						is_default: false,
						is_enabled: true,
						items: [
							{
								id: 1,
								max_file_size: 0,
								min_file_size: 0,
								policy: {
									id: 7,
									name: "Default",
								},
								policy_id: 7,
								priority: 1,
							},
						],
						name: "Primary",
						updated_at: "2026-04-01T00:00:00Z",
					},
				]}
				policyGroupsLoading={false}
				teamId={14}
			/>,
		);

		const quotaInput = (await screen.findByLabelText(
			"quota",
		)) as HTMLInputElement;
		expect(formatStorageQuotaDraft(10 * 1024 * 1024)).toEqual({
			unit: "megabytes",
			value: "10",
		});
		expect(quotaInput).toHaveValue(10);

		fireEvent.change(quotaInput, { target: { value: "010" } });
		await waitFor(() => {
			expect(quotaInput).toHaveValue(10);
			expect(
				screen.getByRole("button", { name: "save_changes" }),
			).toBeDisabled();
		});

		fireEvent.change(quotaInput, { target: { value: "4" } });
		await waitFor(() => {
			expect(quotaInput).toHaveValue(4);
			expect(
				screen.getByRole("button", { name: "save_changes" }),
			).not.toBeDisabled();
		});
		const saveButton = screen.getByRole("button", { name: "save_changes" });
		fireEvent.click(saveButton);

		await waitFor(() => {
			expect(adminTeamServiceMocks.update).toHaveBeenCalledWith(14, {
				name: "Product",
				description: "Team description",
				storage_quota: 4 * 1024 * 1024,
				policy_group_id: 5,
			});
		});
	});

	it("sends zero quota when the overview quota field is set to zero", async () => {
		render(
			<AdminTeamDetailEditor
				onBack={vi.fn()}
				onPageTabChange={vi.fn()}
				onRefreshPolicyGroups={async () => undefined}
				pageTab="overview"
				policyGroups={[
					{
						created_at: "2026-04-01T00:00:00Z",
						description: "",
						id: 5,
						is_default: false,
						is_enabled: true,
						items: [
							{
								id: 1,
								max_file_size: 0,
								min_file_size: 0,
								policy: {
									id: 7,
									name: "Default",
								},
								policy_id: 7,
								priority: 1,
							},
						],
						name: "Primary",
						updated_at: "2026-04-01T00:00:00Z",
					},
				]}
				policyGroupsLoading={false}
				teamId={14}
			/>,
		);

		const quotaInput = (await screen.findByLabelText(
			"quota",
		)) as HTMLInputElement;
		await waitFor(() => {
			expect(screen.getByDisplayValue("Product")).toBeInTheDocument();
			expect(quotaInput).toHaveValue(
				Number(formatStorageQuotaDraft(1024).value),
			);
		});
		fireEvent.change(quotaInput, { target: { value: "0" } });
		const saveButton = screen.getByRole("button", { name: "save_changes" });
		await waitFor(() => {
			expect(quotaInput).toHaveValue(0);
			expect(saveButton).toBeEnabled();
		});
		fireEvent.click(saveButton);

		await waitFor(() => {
			expect(adminTeamServiceMocks.update).toHaveBeenCalledWith(14, {
				name: "Product",
				description: "Team description",
				storage_quota: 0,
				policy_group_id: 5,
			});
		});
	});

	it("does not treat zero text as a change when the team quota is already unlimited", async () => {
		adminTeamServiceMocks.get.mockResolvedValueOnce({
			archived_at: null,
			created_at: "2026-04-01T00:00:00Z",
			created_by: createUserSummary(),
			description: "Team description",
			id: 14,
			member_count: 8,
			name: "Product",
			policy_group_id: 5,
			storage_quota: 0,
			storage_used: 512,
			updated_at: "2026-04-02T00:00:00Z",
		});

		render(
			<AdminTeamDetailEditor
				onBack={vi.fn()}
				onPageTabChange={vi.fn()}
				onRefreshPolicyGroups={async () => undefined}
				pageTab="overview"
				policyGroups={[
					{
						created_at: "2026-04-01T00:00:00Z",
						description: "",
						id: 5,
						is_default: false,
						is_enabled: true,
						items: [
							{
								id: 1,
								max_file_size: 0,
								min_file_size: 0,
								policy: {
									id: 7,
									name: "Default",
								},
								policy_id: 7,
								priority: 1,
							},
						],
						name: "Primary",
						updated_at: "2026-04-01T00:00:00Z",
					},
				]}
				policyGroupsLoading={false}
				teamId={14}
			/>,
		);

		const quotaInput = (await screen.findByLabelText(
			"quota",
		)) as HTMLInputElement;
		fireEvent.change(quotaInput, { target: { value: "0" } });

		expect(screen.getByRole("button", { name: "save_changes" })).toBeDisabled();
		expect(adminTeamServiceMocks.update).not.toHaveBeenCalled();
	});

	it("preserves non-integer MB quota bytes when saving unrelated overview edits", async () => {
		adminTeamServiceMocks.get.mockResolvedValueOnce({
			archived_at: null,
			created_at: "2026-04-01T00:00:00Z",
			created_by: createUserSummary(),
			description: "Team description",
			id: 14,
			member_count: 8,
			name: "Product",
			policy_group_id: 5,
			storage_quota: 1024,
			storage_used: 512,
			updated_at: "2026-04-02T00:00:00Z",
		});

		render(
			<AdminTeamDetailEditor
				onBack={vi.fn()}
				onPageTabChange={vi.fn()}
				onRefreshPolicyGroups={async () => undefined}
				pageTab="overview"
				policyGroups={[
					{
						created_at: "2026-04-01T00:00:00Z",
						description: "",
						id: 5,
						is_default: false,
						is_enabled: true,
						items: [
							{
								id: 1,
								max_file_size: 0,
								min_file_size: 0,
								policy: {
									id: 7,
									name: "Default",
								},
								policy_id: 7,
								priority: 1,
							},
						],
						name: "Primary",
						updated_at: "2026-04-01T00:00:00Z",
					},
				]}
				policyGroupsLoading={false}
				teamId={14}
			/>,
		);

		const quotaInput = (await screen.findByLabelText(
			"quota",
		)) as HTMLInputElement;
		expect(quotaInput.value).toBe("1");
		fireEvent.change(await screen.findByDisplayValue("Team description"), {
			target: { value: "Updated description" },
		});
		const saveButton = screen.getByRole("button", { name: "save_changes" });
		await waitFor(() => {
			expect(saveButton).not.toBeDisabled();
		});
		fireEvent.click(saveButton);

		await waitFor(() => {
			expect(adminTeamServiceMocks.update).toHaveBeenCalledWith(14, {
				name: "Product",
				description: "Updated description",
				storage_quota: 1024,
				policy_group_id: 5,
			});
		});
	});

	it("rejects overflowing overview quota values before saving", async () => {
		render(
			<AdminTeamDetailEditor
				onBack={vi.fn()}
				onPageTabChange={vi.fn()}
				onRefreshPolicyGroups={async () => undefined}
				pageTab="overview"
				policyGroups={[
					{
						created_at: "2026-04-01T00:00:00Z",
						description: "",
						id: 5,
						is_default: false,
						is_enabled: true,
						items: [
							{
								id: 1,
								max_file_size: 0,
								min_file_size: 0,
								policy: {
									id: 7,
									name: "Default",
								},
								policy_id: 7,
								priority: 1,
							},
						],
						name: "Primary",
						updated_at: "2026-04-01T00:00:00Z",
					},
				]}
				policyGroupsLoading={false}
				teamId={14}
			/>,
		);

		const quotaInput = (await screen.findByLabelText(
			"quota",
		)) as HTMLInputElement;
		fireEvent.change(quotaInput, {
			target: { value: "999999999999999999999999" },
		});

		expect(screen.getByText("team_quota_invalid")).toBeInTheDocument();
		expect(screen.getByRole("button", { name: "save_changes" })).toBeDisabled();
		expect(adminTeamServiceMocks.update).not.toHaveBeenCalled();
		expect(mockState.toastError).not.toHaveBeenCalled();
	});

	it("pages the admin team audit log by cursor", async () => {
		adminTeamServiceMocks.listAuditLogs.mockImplementation(
			async (_teamId: number, query: AdminTeamAuditLogListQuery) =>
				query.cursor === undefined
					? createTeamAuditPage({
							count: 10,
							nextCursor: "cursor-page-2",
							total: 15,
						})
					: createTeamAuditPage({
							count: 5,
							firstId: 11,
							nextCursor: null,
							total: 15,
						}),
		);
		render(
			<AdminTeamDetailEditor
				onBack={vi.fn()}
				onPageTabChange={vi.fn()}
				onRefreshPolicyGroups={async () => undefined}
				pageTab="audit"
				policyGroups={[]}
				policyGroupsLoading={false}
				teamId={14}
			/>,
		);
		// The audit section's buttons are: export, previous page, next page.
		const pageButton = (direction: "previous" | "next") => {
			const section = screen
				.getByRole("heading", { name: "team_audit_title" })
				.closest("section");
			if (!section) throw new Error("missing audit section");
			const buttons = within(section).getAllByRole("button");
			expect(buttons).toHaveLength(3);
			return buttons[direction === "previous" ? 1 : 2];
		};

		await waitFor(() => expect(pageButton("next")).toBeEnabled());
		expect(adminTeamServiceMocks.listAuditLogs.mock.calls).not.toHaveLength(0);
		for (const [teamId, query] of adminTeamServiceMocks.listAuditLogs.mock
			.calls) {
			expect(teamId).toBe(14);
			expect(query).toEqual({ limit: 10, cursor: undefined });
		}
		expect(pageButton("previous")).toBeDisabled();

		fireEvent.click(pageButton("next"));

		await waitFor(() =>
			expect(adminTeamServiceMocks.listAuditLogs).toHaveBeenLastCalledWith(14, {
				limit: 10,
				cursor: "cursor-page-2",
			}),
		);
		await waitFor(() => expect(pageButton("previous")).toBeEnabled());
		expect(pageButton("next")).toBeDisabled();

		fireEvent.click(pageButton("previous"));

		await waitFor(() =>
			expect(adminTeamServiceMocks.listAuditLogs).toHaveBeenLastCalledWith(14, {
				limit: 10,
				cursor: undefined,
			}),
		);
		await waitFor(() => expect(pageButton("next")).toBeEnabled());
		expect(pageButton("previous")).toBeDisabled();
	});
});

vi.mock("@/components/admin/content-access/AdminWorkspaceBrowser", () => ({
	AdminWorkspaceBrowser: () => null,
}));
