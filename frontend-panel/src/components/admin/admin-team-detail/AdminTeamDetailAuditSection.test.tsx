import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { StrictMode } from "react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { AdminTeamDetailAuditSection } from "@/components/admin/admin-team-detail/AdminTeamDetailAuditSection";
import { createTeamAuditPage } from "@/test/fixtures";

vi.mock("@/components/files/WorkspaceActivityFeed", () => ({
	WorkspaceActivityFeed: () => <div data-testid="workspace-activity-feed" />,
}));

const mocks = vi.hoisted(() => ({
	exportAuditLogs: vi.fn(),
	handleApiError: vi.fn(),
}));

vi.mock("react-i18next", () => ({
	useTranslation: () => ({ t: (key: string) => key }),
}));

vi.mock("@/hooks/useApiError", () => ({
	handleApiError: (...args: unknown[]) => mocks.handleApiError(...args),
}));

vi.mock("@/services/adminService", () => ({
	adminTeamService: {
		exportAuditLogs: (...args: unknown[]) => mocks.exportAuditLogs(...args),
	},
}));

function renderSection(
	props: Partial<Parameters<typeof AdminTeamDetailAuditSection>[0]> = {},
) {
	return render(
		<StrictMode>
			<AdminTeamDetailAuditSection
				teamId={42}
				auditCurrentPage={1}
				auditEntries={[]}
				auditLoading={false}
				auditTotal={0}
				auditTotalPages={1}
				nextAuditPageDisabled
				onNextAuditPage={vi.fn()}
				onPreviousAuditPage={vi.fn()}
				prevAuditPageDisabled
				roleLabel={(role) => role}
				{...props}
			/>
		</StrictMode>,
	);
}

describe("AdminTeamDetailAuditSection", () => {
	beforeEach(() => {
		mocks.exportAuditLogs.mockReset();
		mocks.handleApiError.mockReset();
	});

	it("exports the team scope and disables duplicate clicks while pending", async () => {
		let resolveExport!: () => void;
		mocks.exportAuditLogs.mockReturnValue(
			new Promise<void>((resolve) => {
				resolveExport = resolve;
			}),
		);
		renderSection();
		const button = screen.getByRole("button", { name: /core:export_csv/ });
		fireEvent.click(button);

		await waitFor(() => {
			expect(mocks.exportAuditLogs).toHaveBeenCalledWith(42);
			expect(button).toBeDisabled();
		});
		fireEvent.click(button);
		expect(mocks.exportAuditLogs).toHaveBeenCalledTimes(1);
		resolveExport();
		await waitFor(() => expect(button).not.toBeDisabled());
	});

	it("routes export failures through the shared API error handler", async () => {
		const error = new Error("export failed");
		mocks.exportAuditLogs.mockRejectedValue(error);
		renderSection();
		fireEvent.click(screen.getByRole("button", { name: /core:export_csv/ }));
		await waitFor(() =>
			expect(mocks.handleApiError).toHaveBeenCalledWith(error),
		);
	});

	it("drives cursor navigation through the page callbacks", () => {
		const onNextAuditPage = vi.fn();
		const onPreviousAuditPage = vi.fn();
		const page = createTeamAuditPage({
			count: 10,
			nextCursor: "cursor-page-2",
			total: 15,
		});
		const { rerender } = renderSection({
			auditEntries: page.items,
			auditTotal: page.total,
			auditTotalPages: 2,
			nextAuditPageDisabled: false,
			onNextAuditPage,
			onPreviousAuditPage,
		});
		// Buttons in order: export, previous page, next page.
		const [, previous, next] = screen.getAllByRole("button");

		expect(previous).toBeDisabled();
		fireEvent.click(next);
		expect(onNextAuditPage).toHaveBeenCalledTimes(1);

		rerender(
			<StrictMode>
				<AdminTeamDetailAuditSection
					teamId={42}
					auditCurrentPage={2}
					auditEntries={page.items}
					auditLoading={false}
					auditTotal={page.total}
					auditTotalPages={2}
					nextAuditPageDisabled
					onNextAuditPage={onNextAuditPage}
					onPreviousAuditPage={onPreviousAuditPage}
					prevAuditPageDisabled={false}
					roleLabel={(role) => role}
				/>
			</StrictMode>,
		);

		expect(next).toBeDisabled();
		fireEvent.click(previous);
		expect(onPreviousAuditPage).toHaveBeenCalledTimes(1);
	});
});
