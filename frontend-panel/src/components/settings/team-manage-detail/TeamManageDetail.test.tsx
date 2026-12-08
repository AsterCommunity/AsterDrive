import {
	fireEvent,
	render,
	screen,
	waitFor,
	within,
} from "@testing-library/react";
import { StrictMode } from "react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { TeamManageDetail } from "@/components/settings/team-manage-detail/TeamManageDetail";
import { createTeamAuditPage } from "@/test/fixtures";
import type { TeamAuditLogListQuery, UserSummary } from "@/types/api";

vi.mock("@/components/files/WorkspaceActivityFeed", () => ({
	WorkspaceActivityFeed: () => <div data-testid="workspace-activity-feed" />,
}));

const mockState = vi.hoisted(() => ({
	handleApiError: vi.fn(),
	navigate: vi.fn(),
}));

const teamServiceMocks = vi.hoisted(() => ({
	addMember: vi.fn(),
	delete: vi.fn(),
	exportAuditLogs: vi.fn(),
	get: vi.fn(),
	listAuditLogs: vi.fn(),
	listMembers: vi.fn(),
	removeMember: vi.fn(),
	update: vi.fn(),
	updateMember: vi.fn(),
}));

function createUserSummary(): UserSummary {
	return {
		id: 1,
		username: "owner",
		profile: {
			display_name: "Owner",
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

vi.mock("react-router-dom", () => ({
	useNavigate: () => mockState.navigate,
}));

vi.mock("sonner", () => ({
	toast: {
		error: vi.fn(),
		success: vi.fn(),
	},
}));

vi.mock("@/hooks/useApiError", () => ({
	handleApiError: (...args: unknown[]) => mockState.handleApiError(...args),
}));

vi.mock("@/services/teamService", () => ({
	teamService: teamServiceMocks,
}));

const teamSummary = {
	archived_at: null,
	created_at: "2026-04-01T00:00:00Z",
	created_by: createUserSummary(),
	description: "Team description",
	id: 11,
	member_count: 8,
	my_role: "owner",
	name: "Product",
	policy_group_id: null,
	storage_quota: 1024,
	storage_used: 512,
	updated_at: "2026-04-02T00:00:00Z",
};

function renderDetail(
	pageTab: "overview" | "members" | "webdav" | "audit" = "overview",
) {
	return render(
		<StrictMode>
			<TeamManageDetail
				currentUserId={1}
				onExit={vi.fn()}
				onPageTabChange={vi.fn()}
				onTeamsReload={async () => undefined}
				pageTab={pageTab}
				teamId={11}
				teamSummary={teamSummary}
			/>
		</StrictMode>,
	);
}

describe("TeamManageDetail", () => {
	beforeEach(() => {
		mockState.handleApiError.mockReset();
		mockState.navigate.mockReset();
		teamServiceMocks.addMember.mockReset();
		teamServiceMocks.delete.mockReset();
		teamServiceMocks.exportAuditLogs.mockReset();
		teamServiceMocks.get.mockReset();
		teamServiceMocks.listAuditLogs.mockReset();
		teamServiceMocks.listMembers.mockReset();
		teamServiceMocks.removeMember.mockReset();
		teamServiceMocks.update.mockReset();
		teamServiceMocks.updateMember.mockReset();

		teamServiceMocks.get.mockResolvedValue({
			archived_at: null,
			created_at: "2026-04-01T00:00:00Z",
			created_by: createUserSummary(),
			description: "Team description",
			id: 11,
			member_count: 8,
			my_role: "owner",
			name: "Product",
			policy_group_id: null,
			storage_quota: 1024,
			storage_used: 512,
			updated_at: "2026-04-02T00:00:00Z",
		});
		teamServiceMocks.listMembers.mockResolvedValue({
			items: [],
			manager_count: 1,
			owner_count: 1,
			total: 0,
		});
		teamServiceMocks.listAuditLogs.mockResolvedValue({
			items: [],
			total: 0,
		});
		teamServiceMocks.exportAuditLogs.mockResolvedValue(undefined);
	});

	it("uses a fixed shell and a native scrollable detail column", async () => {
		const { container } = renderDetail();

		await waitFor(() => {
			expect(teamServiceMocks.get).toHaveBeenCalledWith(11);
			expect(teamServiceMocks.listMembers).toHaveBeenCalled();
			expect(teamServiceMocks.listAuditLogs).toHaveBeenCalled();
		});

		expect(
			container.querySelector(
				".flex.min-h-0.flex-1.flex-col.overflow-y-auto.lg\\:overflow-hidden",
			),
		).not.toBeNull();
		expect(
			container.querySelector(
				".flex.min-h-full.flex-col.lg\\:h-full.lg\\:min-h-0.lg\\:flex-1.lg\\:flex-row",
			),
		).not.toBeNull();
		expect(
			container.querySelector(
				".border-b.lg\\:min-h-0.lg\\:w-80.lg\\:flex-none.lg\\:overflow-y-auto",
			),
		).not.toBeNull();
		expect(
			container.querySelector(
				".min-h-0.min-w-0.lg\\:flex.lg\\:h-full.lg\\:flex-1.lg\\:flex-col.lg\\:overflow-hidden",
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

	it("keeps the overview name input mounted while editing", async () => {
		renderDetail();

		const input = (await screen.findByLabelText(
			"core:name",
		)) as HTMLInputElement;
		fireEvent.change(input, { target: { value: "Product Ops" } });

		expect(input.isConnected).toBe(true);
		expect(screen.getByLabelText("core:name")).toBe(input);
		expect(input.value).toBe("Product Ops");
	});

	it("exports the current team audit scope and disables the button while pending", async () => {
		let resolveExport!: () => void;
		teamServiceMocks.exportAuditLogs.mockReturnValue(
			new Promise<void>((resolve) => {
				resolveExport = resolve;
			}),
		);
		renderDetail("audit");
		await waitFor(() =>
			expect(teamServiceMocks.listAuditLogs).toHaveBeenCalled(),
		);
		const button = await screen.findByRole("button", {
			name: /core:export_csv/,
		});
		fireEvent.click(button);
		await waitFor(() => {
			expect(teamServiceMocks.exportAuditLogs).toHaveBeenCalledWith(11);
			expect(button).toBeDisabled();
		});
		resolveExport();
		await waitFor(() => expect(button).not.toBeDisabled());
	});

	it("routes team audit export failures through the shared API error handler", async () => {
		const error = new Error("team export failed");
		teamServiceMocks.exportAuditLogs.mockRejectedValue(error);
		renderDetail("audit");
		const button = await screen.findByRole("button", {
			name: /core:export_csv/,
		});
		fireEvent.click(button);
		await waitFor(() =>
			expect(mockState.handleApiError).toHaveBeenCalledWith(error),
		);
	});

	it("pages the team audit log by cursor", async () => {
		teamServiceMocks.listAuditLogs.mockImplementation(
			async (_teamId: number, query: TeamAuditLogListQuery) =>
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
		renderDetail("audit");
		// The audit section's buttons are: export, previous page, next page.
		const pageButton = (direction: "previous" | "next") => {
			const section = screen
				.getByRole("heading", { name: "settings:settings_team_audit_title" })
				.closest("section");
			if (!section) throw new Error("missing audit section");
			const buttons = within(section).getAllByRole("button");
			expect(buttons).toHaveLength(3);
			return buttons[direction === "previous" ? 1 : 2];
		};

		await waitFor(() => expect(pageButton("next")).toBeEnabled());
		expect(teamServiceMocks.listAuditLogs.mock.calls).not.toHaveLength(0);
		for (const [teamId, query] of teamServiceMocks.listAuditLogs.mock.calls) {
			expect(teamId).toBe(11);
			expect(query).toEqual({ limit: 10, cursor: undefined });
		}
		expect(pageButton("previous")).toBeDisabled();

		fireEvent.click(pageButton("next"));

		await waitFor(() =>
			expect(teamServiceMocks.listAuditLogs).toHaveBeenLastCalledWith(11, {
				limit: 10,
				cursor: "cursor-page-2",
			}),
		);
		await waitFor(() => expect(pageButton("previous")).toBeEnabled());
		expect(pageButton("next")).toBeDisabled();

		fireEvent.click(pageButton("previous"));

		await waitFor(() =>
			expect(teamServiceMocks.listAuditLogs).toHaveBeenLastCalledWith(11, {
				limit: 10,
				cursor: undefined,
			}),
		);
		await waitFor(() => expect(pageButton("next")).toBeEnabled());
		expect(pageButton("previous")).toBeDisabled();
	});
});
