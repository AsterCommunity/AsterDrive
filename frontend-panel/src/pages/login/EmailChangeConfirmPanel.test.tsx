import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { EmailChangeConfirmPanel } from "@/pages/login/EmailChangeConfirmPanel";

const mockState = vi.hoisted(() => ({
	confirmEmailChange: vi.fn(),
	handleApiError: vi.fn(),
	navigate: vi.fn(),
	refreshUser: vi.fn(),
	toastSuccess: vi.fn(),
}));

vi.mock("react-i18next", () => ({
	useTranslation: () => ({
		t: (key: string) => key.replace(/^core:/, ""),
	}),
}));

vi.mock("react-router-dom", () => ({
	useNavigate: () => mockState.navigate,
}));

vi.mock("sonner", () => ({
	toast: {
		success: (...args: unknown[]) => mockState.toastSuccess(...args),
	},
}));

vi.mock("@/hooks/useApiError", () => ({
	handleApiError: (...args: unknown[]) => mockState.handleApiError(...args),
}));

vi.mock("@/hooks/usePageTitle", () => ({
	usePageTitle: vi.fn(),
}));

vi.mock("@/services/authService", () => ({
	authService: {
		confirmEmailChange: (...args: unknown[]) =>
			mockState.confirmEmailChange(...args),
	},
}));

vi.mock("@/stores/authStore", () => ({
	useAuthStore: (
		selector: (state: { refreshUser: typeof mockState.refreshUser }) => unknown,
	) =>
		selector({
			refreshUser: mockState.refreshUser,
		}),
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

describe("EmailChangeConfirmPanel", () => {
	beforeEach(() => {
		mockState.confirmEmailChange.mockReset();
		mockState.confirmEmailChange.mockResolvedValue("changed");
		mockState.handleApiError.mockReset();
		mockState.navigate.mockReset();
		mockState.refreshUser.mockReset();
		mockState.refreshUser.mockResolvedValue(undefined);
		mockState.toastSuccess.mockReset();
	});

	it("shows an invalid state when the fragment has no token", () => {
		render(<EmailChangeConfirmPanel token="" />);

		expect(screen.getByText("email_change_invalid_title")).toBeInTheDocument();
		expect(
			screen.queryByRole("button", { name: /email_change_confirm_submit/ }),
		).not.toBeInTheDocument();

		fireEvent.click(
			screen.getByRole("button", { name: "email_change_back_to_settings" }),
		);
		expect(mockState.navigate).toHaveBeenCalledWith("/settings/security", {
			replace: true,
		});
	});

	it("confirms a changed email and refreshes the signed-in user", async () => {
		render(<EmailChangeConfirmPanel token="change-token" />);

		fireEvent.click(
			screen.getByRole("button", { name: /email_change_confirm_submit/ }),
		);

		await waitFor(() => {
			expect(mockState.confirmEmailChange).toHaveBeenCalledWith("change-token");
		});
		expect(mockState.refreshUser).toHaveBeenCalledTimes(1);
		expect(mockState.toastSuccess).toHaveBeenCalledWith(
			"email_change_confirmed_success",
		);
		expect(mockState.navigate).toHaveBeenCalledWith("/settings/security", {
			replace: true,
		});
	});

	it("reports a proven address with its own success message", async () => {
		mockState.confirmEmailChange.mockResolvedValueOnce("proven");
		render(<EmailChangeConfirmPanel token="change-token" />);

		fireEvent.click(
			screen.getByRole("button", { name: /email_change_confirm_submit/ }),
		);

		await waitFor(() => {
			expect(mockState.toastSuccess).toHaveBeenCalledWith(
				"email_change_proven_success",
			);
		});
	});

	it("shows the choose-another state when the address was taken meanwhile", async () => {
		mockState.confirmEmailChange.mockResolvedValueOnce("choose_another");
		render(<EmailChangeConfirmPanel token="change-token" />);

		fireEvent.click(
			screen.getByRole("button", { name: /email_change_confirm_submit/ }),
		);

		expect(
			await screen.findByText("email_change_choose_another_title"),
		).toBeInTheDocument();
		expect(mockState.refreshUser).toHaveBeenCalledTimes(1);
		expect(mockState.navigate).not.toHaveBeenCalled();
	});

	it.each(["auth.contact_verification_invalid", "auth.link_not_valid"])(
		"shows the invalid state for %s",
		async (code) => {
			mockState.confirmEmailChange.mockRejectedValueOnce(
				Object.assign(new Error("invalid"), { code }),
			);
			render(<EmailChangeConfirmPanel token="change-token" />);

			fireEvent.click(
				screen.getByRole("button", { name: /email_change_confirm_submit/ }),
			);

			expect(
				await screen.findByText("email_change_invalid_title"),
			).toBeInTheDocument();
			expect(mockState.handleApiError).not.toHaveBeenCalled();
		},
	);

	it("reports other failures through the shared API error handler", async () => {
		const error = new Error("session expired");
		mockState.confirmEmailChange.mockRejectedValueOnce(error);
		render(<EmailChangeConfirmPanel token="change-token" />);

		fireEvent.click(
			screen.getByRole("button", { name: /email_change_confirm_submit/ }),
		);

		await waitFor(() => {
			expect(mockState.handleApiError).toHaveBeenCalledWith(error);
		});
	});
});
