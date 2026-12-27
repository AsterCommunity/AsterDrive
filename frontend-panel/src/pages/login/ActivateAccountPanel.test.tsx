import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { ActivateAccountPanel } from "@/pages/login/ActivateAccountPanel";

const mockState = vi.hoisted(() => ({
	activateAccount: vi.fn(),
	handleApiError: vi.fn(),
	navigate: vi.fn(),
	refreshUser: vi.fn(),
	syncSession: vi.fn(),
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

vi.mock("@/lib/validation", () => ({
	existingPasswordSchema: {
		safeParse: (value: string) =>
			value.length >= 4
				? { success: true }
				: {
						error: { issues: [{ message: "password-invalid" }] },
						success: false,
					},
	},
}));

vi.mock("@/services/authService", () => ({
	authService: {
		activateAccount: (...args: unknown[]) => mockState.activateAccount(...args),
	},
}));

vi.mock("@/stores/authStore", () => ({
	useAuthStore: (
		selector: (state: {
			refreshUser: typeof mockState.refreshUser;
			syncSession: typeof mockState.syncSession;
		}) => unknown,
	) =>
		selector({
			refreshUser: mockState.refreshUser,
			syncSession: mockState.syncSession,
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

describe("ActivateAccountPanel", () => {
	beforeEach(() => {
		mockState.activateAccount.mockReset();
		mockState.activateAccount.mockResolvedValue({
			status: "authenticated",
			expiresIn: 900,
		});
		mockState.handleApiError.mockReset();
		mockState.navigate.mockReset();
		mockState.refreshUser.mockReset();
		mockState.refreshUser.mockResolvedValue(undefined);
		mockState.syncSession.mockReset();
		mockState.toastSuccess.mockReset();
	});

	it("shows a missing-token state without submitting", () => {
		render(<ActivateAccountPanel token="" />);

		expect(
			screen.getByText("activate_account_missing_title"),
		).toBeInTheDocument();
		expect(screen.queryByLabelText("password")).not.toBeInTheDocument();

		fireEvent.click(screen.getByRole("button", { name: "back_to_sign_in" }));
		expect(mockState.navigate).toHaveBeenCalledWith("/login", {
			replace: true,
		});
		expect(mockState.activateAccount).not.toHaveBeenCalled();
	});

	it("validates the password before activating", () => {
		render(<ActivateAccountPanel token="activation-token" />);

		fireEvent.change(screen.getByLabelText("password"), {
			target: { value: "abc" },
		});
		fireEvent.click(
			screen.getByRole("button", { name: "activate_account_submit" }),
		);

		expect(screen.getByText("password-invalid")).toBeInTheDocument();
		expect(mockState.activateAccount).not.toHaveBeenCalled();
	});

	it("activates with the fragment token and signs the account in", async () => {
		render(<ActivateAccountPanel token="activation-token" />);

		fireEvent.change(screen.getByLabelText("password"), {
			target: { value: "secret123" },
		});
		fireEvent.click(
			screen.getByRole("button", { name: "activate_account_submit" }),
		);

		await waitFor(() => {
			expect(mockState.activateAccount).toHaveBeenCalledWith(
				"activation-token",
				"secret123",
			);
		});
		expect(mockState.syncSession).toHaveBeenCalledWith(900);
		expect(mockState.refreshUser).toHaveBeenCalledTimes(1);
		expect(mockState.toastSuccess).toHaveBeenCalledWith(
			"activate_account_success",
		);
		expect(mockState.navigate).toHaveBeenCalledWith("/", { replace: true });
	});

	it("routes activated accounts that must change their password", async () => {
		mockState.activateAccount.mockResolvedValueOnce({
			status: "password_change_required",
			expiresIn: 600,
		});
		render(<ActivateAccountPanel token="activation-token" />);

		fireEvent.change(screen.getByLabelText("password"), {
			target: { value: "secret123" },
		});
		fireEvent.click(
			screen.getByRole("button", { name: "activate_account_submit" }),
		);

		await waitFor(() => {
			expect(mockState.navigate).toHaveBeenCalledWith(
				"/force-password-change",
				{ replace: true },
			);
		});
		expect(mockState.syncSession).toHaveBeenCalledWith(600);
	});

	it("hands an MFA challenge to the sign-in page", async () => {
		mockState.activateAccount.mockResolvedValueOnce({
			status: "mfa_required",
			flowToken: "mfa-flow",
			expiresIn: 300,
			methods: ["totp", "recovery_code"],
		});
		render(<ActivateAccountPanel token="activation-token" />);

		fireEvent.change(screen.getByLabelText("password"), {
			target: { value: "secret123" },
		});
		fireEvent.click(
			screen.getByRole("button", { name: "activate_account_submit" }),
		);

		await waitFor(() => {
			expect(mockState.navigate).toHaveBeenCalledWith(
				{
					pathname: "/login",
					search:
						"?expires_in=300&flow=mfa-flow&methods=totp%2Crecovery_code&mfa=required&return_path=%2F",
				},
				{ replace: true },
			);
		});
		expect(mockState.syncSession).not.toHaveBeenCalled();
	});

	it.each(["auth.contact_verification_invalid", "auth.link_not_valid"])(
		"shows the invalid state for %s",
		async (code) => {
			mockState.activateAccount.mockRejectedValueOnce(
				Object.assign(new Error("invalid"), { code }),
			);
			render(<ActivateAccountPanel token="activation-token" />);

			fireEvent.change(screen.getByLabelText("password"), {
				target: { value: "secret123" },
			});
			fireEvent.click(
				screen.getByRole("button", { name: "activate_account_submit" }),
			);

			expect(
				await screen.findByText("activate_account_invalid_title"),
			).toBeInTheDocument();
			expect(mockState.handleApiError).not.toHaveBeenCalled();
		},
	);

	it("reports other failures through the shared API error handler", async () => {
		const error = new Error("backoff");
		mockState.activateAccount.mockRejectedValueOnce(error);
		render(<ActivateAccountPanel token="activation-token" />);

		fireEvent.change(screen.getByLabelText("password"), {
			target: { value: "secret123" },
		});
		fireEvent.click(
			screen.getByRole("button", { name: "activate_account_submit" }),
		);

		await waitFor(() => {
			expect(mockState.handleApiError).toHaveBeenCalledWith(error);
		});
	});
});
