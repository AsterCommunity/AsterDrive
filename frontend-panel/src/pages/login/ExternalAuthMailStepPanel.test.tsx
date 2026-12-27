import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { ExternalAuthMailStepPanel } from "@/pages/login/ExternalAuthMailStepPanel";

const mockState = vi.hoisted(() => ({
	assign: vi.fn(),
	confirmExternalAuthEmailVerification: vi.fn(),
	handleApiError: vi.fn(),
	navigate: vi.fn(),
}));

vi.mock("react-i18next", () => ({
	useTranslation: () => ({
		t: (key: string) => key.replace(/^core:/, ""),
	}),
}));

vi.mock("react-router-dom", () => ({
	useNavigate: () => mockState.navigate,
}));

vi.mock("@/hooks/useApiError", () => ({
	handleApiError: (...args: unknown[]) => mockState.handleApiError(...args),
}));

vi.mock("@/hooks/usePageTitle", () => ({
	usePageTitle: vi.fn(),
}));

vi.mock("@/services/authService", () => ({
	authService: {
		confirmExternalAuthEmailVerification: (...args: unknown[]) =>
			mockState.confirmExternalAuthEmailVerification(...args),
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

vi.mock("@/components/ui/icon", () => ({
	Icon: ({ name }: { name: string }) => <span>{name}</span>,
}));

vi.mock("@/pages/login/LoginHeader", () => ({
	LoginHeader: ({
		description,
		title,
	}: {
		description: string;
		title: string;
	}) => (
		<header>
			<h1>{title}</h1>
			<p>{description}</p>
		</header>
	),
}));

describe("ExternalAuthMailStepPanel", () => {
	beforeEach(() => {
		mockState.assign.mockReset();
		mockState.confirmExternalAuthEmailVerification.mockReset();
		mockState.confirmExternalAuthEmailVerification.mockResolvedValue(
			"http://localhost/",
		);
		mockState.handleApiError.mockReset();
		mockState.navigate.mockReset();
		Object.defineProperty(window, "location", {
			configurable: true,
			value: { ...window.location, assign: mockState.assign },
		});
	});

	it("shows a missing-token state without a confirm action", () => {
		render(<ExternalAuthMailStepPanel pending="" token="token" />);

		expect(
			screen.getByText("external_auth_email_verification_missing_token_title"),
		).toBeInTheDocument();
		expect(
			screen.queryByRole("button", {
				name: /external_auth_email_confirm_submit/,
			}),
		).not.toBeInTheDocument();
	});

	it("confirms the mail step and follows the returned redirect target", async () => {
		mockState.confirmExternalAuthEmailVerification.mockResolvedValueOnce(
			"http://localhost/settings/security",
		);
		render(
			<ExternalAuthMailStepPanel pending="pending-1" token="mail-token" />,
		);

		fireEvent.click(
			screen.getByRole("button", {
				name: /external_auth_email_confirm_submit/,
			}),
		);

		await waitFor(() => {
			expect(
				mockState.confirmExternalAuthEmailVerification,
			).toHaveBeenCalledWith("pending-1", "mail-token");
		});
		expect(mockState.assign).toHaveBeenCalledWith(
			"http://localhost/settings/security",
		);
	});

	it.each(["auth.contact_verification_invalid", "auth.link_not_valid"])(
		"shows the invalid state for %s",
		async (code) => {
			mockState.confirmExternalAuthEmailVerification.mockRejectedValueOnce(
				Object.assign(new Error("invalid"), { code }),
			);
			render(
				<ExternalAuthMailStepPanel pending="pending-1" token="mail-token" />,
			);

			fireEvent.click(
				screen.getByRole("button", {
					name: /external_auth_email_confirm_submit/,
				}),
			);

			expect(
				await screen.findByText(
					"external_auth_email_verification_invalid_title",
				),
			).toBeInTheDocument();
			expect(mockState.handleApiError).not.toHaveBeenCalled();
		},
	);

	it("reports other failures through the shared API error handler", async () => {
		const error = new Error("network");
		mockState.confirmExternalAuthEmailVerification.mockRejectedValueOnce(error);
		render(
			<ExternalAuthMailStepPanel pending="pending-1" token="mail-token" />,
		);

		fireEvent.click(
			screen.getByRole("button", {
				name: /external_auth_email_confirm_submit/,
			}),
		);

		await waitFor(() => {
			expect(mockState.handleApiError).toHaveBeenCalledWith(error);
		});
	});
});
