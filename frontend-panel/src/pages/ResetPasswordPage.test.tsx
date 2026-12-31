import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import ResetPasswordPage from "@/pages/ResetPasswordPage";

const MockApiError = vi.hoisted(
	() =>
		class MockApiError extends Error {
			code: string;
			constructor(code: string, message: string) {
				super(message);
				this.code = code;
			}
		},
);

const mockState = vi.hoisted(() => ({
	confirmPasswordReset: vi.fn(),
	finishAccessReview: vi.fn(),
	handleApiError: vi.fn(),
	location: {
		hash: "",
		pathname: "/reset-password",
		search: "",
	},
	me: vi.fn(),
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
	useLocation: () => mockState.location,
	useNavigate: () => mockState.navigate,
}));

vi.mock("@/services/http", () => ({
	ApiError: MockApiError,
}));

vi.mock("@/types/api-helpers", () => ({
	ApiErrorCode: {
		AuthAccessReviewNotDue: "auth.access_review_not_due",
		AuthPasswordChangeRequired: "auth.password_change_required",
		ContactVerificationExpired: "auth.contact_verification_expired",
		ContactVerificationInvalid: "auth.contact_verification_invalid",
		RefreshTokenReuseDetected: "auth.refresh_token_reuse_detected",
		TokenExpired: "auth.token_expired",
		TokenInvalid: "auth.token_invalid",
		TokenMissing: "auth.token_missing",
	},
	isApiErrorCode: (value: string) =>
		[
			"auth.access_review_not_due",
			"auth.password_change_required",
			"auth.contact_verification_expired",
			"auth.contact_verification_invalid",
			"auth.refresh_token_reuse_detected",
			"auth.token_expired",
			"auth.token_invalid",
			"auth.token_missing",
		].includes(value),
}));

vi.mock("@/hooks/useApiError", () => ({
	handleApiError: (...args: unknown[]) => mockState.handleApiError(...args),
}));

vi.mock("@/hooks/usePageTitle", () => ({
	usePageTitle: vi.fn(),
}));

vi.mock("@/components/common/AsterDriveWordmark", () => ({
	AsterDriveWordmark: ({ alt }: { alt: string }) => <img alt={alt} />,
}));

vi.mock("@/components/ui/button", () => ({
	Button: ({
		children,
		type,
		disabled,
		onClick,
		className,
	}: {
		children: React.ReactNode;
		type?: "button" | "submit";
		disabled?: boolean;
		onClick?: () => void;
		className?: string;
	}) => (
		<button
			type={type ?? "button"}
			disabled={disabled}
			onClick={onClick}
			className={className}
		>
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
		className,
	}: {
		children: React.ReactNode;
		htmlFor?: string;
		className?: string;
	}) => (
		<label htmlFor={htmlFor} className={className}>
			{children}
		</label>
	),
}));

vi.mock("@/lib/validation", () => ({
	passwordSchema: {
		safeParse: (value: string) =>
			value.length >= 8
				? { success: true }
				: {
						error: { issues: [{ message: "invalid-password" }] },
						success: false,
					},
	},
}));

vi.mock("@/services/authService", () => ({
	authService: {
		confirmPasswordReset: (...args: unknown[]) =>
			mockState.confirmPasswordReset(...args),
		finishAccessReview: (...args: unknown[]) =>
			mockState.finishAccessReview(...args),
		me: (...args: unknown[]) => mockState.me(...args),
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

vi.mock("sonner", () => ({
	toast: {
		success: (...args: unknown[]) => mockState.toastSuccess(...args),
	},
}));

describe("ResetPasswordPage", () => {
	beforeEach(() => {
		mockState.confirmPasswordReset.mockReset();
		mockState.confirmPasswordReset.mockResolvedValue({
			status: "access_review_required",
			expiresIn: 900,
		});
		mockState.finishAccessReview.mockReset();
		mockState.finishAccessReview.mockResolvedValue({ expiresIn: 900 });
		mockState.handleApiError.mockReset();
		mockState.location = {
			hash: "",
			pathname: "/reset-password",
			search: "",
		};
		mockState.me.mockReset();
		mockState.me.mockResolvedValue({ must_change_password: false });
		mockState.navigate.mockReset();
		mockState.refreshUser.mockReset();
		mockState.refreshUser.mockResolvedValue(undefined);
		mockState.syncSession.mockReset();
		mockState.toastSuccess.mockReset();
	});

	it("shows a missing-token state when no token is present", () => {
		render(<ResetPasswordPage />);

		expect(
			screen.getByText("reset_password_missing_token_title"),
		).toBeInTheDocument();
		expect(
			screen.getByRole("button", { name: "go_to_login" }),
		).toBeInTheDocument();
	});

	it("associates the password error and clears the description when corrected", () => {
		mockState.location.hash = "#token=reset-token";
		render(<ResetPasswordPage />);
		const input = screen.getByLabelText("password");
		expect(input).not.toHaveAttribute("aria-describedby");
		fireEvent.change(input, { target: { value: "short" } });
		fireEvent.click(
			screen.getByRole("button", { name: "reset_password_submit" }),
		);
		expect(input).toHaveAccessibleDescription("invalid-password");
		fireEvent.change(input, { target: { value: "long-enough" } });
		expect(input).not.toHaveAttribute("aria-describedby");
	});

	it("ignores a token in the query string", () => {
		mockState.location = {
			hash: "",
			pathname: "/reset-password",
			search: "?token=query-token",
		};

		render(<ResetPasswordPage />);

		expect(
			screen.getByText("reset_password_missing_token_title"),
		).toBeInTheDocument();
		expect(
			screen.queryByRole("button", { name: "reset_password_submit" }),
		).not.toBeInTheDocument();
	});

	it("submits a new password and enters the access review", async () => {
		mockState.location = {
			hash: "#token=reset-token",
			pathname: "/reset-password",
			search: "",
		};

		render(<ResetPasswordPage />);

		fireEvent.change(screen.getByLabelText("password"), {
			target: { value: "newsecret456" },
		});
		fireEvent.click(
			screen.getByRole("button", { name: "reset_password_submit" }),
		);

		await waitFor(() => {
			expect(mockState.confirmPasswordReset).toHaveBeenCalledWith({
				token: "reset-token",
				new_password: "newsecret456",
			});
		});
		await waitFor(() => {
			expect(mockState.refreshUser).toHaveBeenCalledTimes(1);
		});
		expect(mockState.syncSession).toHaveBeenCalledWith(900);
		expect(mockState.me).not.toHaveBeenCalled();
		expect(mockState.navigate).not.toHaveBeenCalled();
		expect(
			await screen.findByText("reset_password_review_title"),
		).toBeInTheDocument();
		expect(
			screen.getByRole("button", { name: "reset_password_review_submit" }),
		).toBeInTheDocument();
	});

	it("routes a reset session that still needs a password change to forced change", async () => {
		mockState.location = {
			hash: "#token=reset-token",
			pathname: "/reset-password",
			search: "",
		};
		mockState.confirmPasswordReset.mockResolvedValueOnce({
			status: "password_change_required",
			expiresIn: 900,
		});

		render(<ResetPasswordPage />);

		fireEvent.change(screen.getByLabelText("password"), {
			target: { value: "newsecret456" },
		});
		fireEvent.click(
			screen.getByRole("button", { name: "reset_password_submit" }),
		);

		await waitFor(() => {
			expect(mockState.navigate).toHaveBeenCalledWith(
				"/force-password-change",
				{ replace: true },
			);
		});
		expect(mockState.syncSession).toHaveBeenCalledWith(900);
		expect(mockState.refreshUser).toHaveBeenCalledTimes(1);
	});

	it("routes an unrestricted reset login directly into the app", async () => {
		mockState.location = {
			hash: "#token=reset-token",
			pathname: "/reset-password",
			search: "",
		};
		mockState.confirmPasswordReset.mockResolvedValueOnce({
			status: "authenticated",
			expiresIn: 900,
		});

		render(<ResetPasswordPage />);

		fireEvent.change(screen.getByLabelText("password"), {
			target: { value: "newsecret456" },
		});
		fireEvent.click(
			screen.getByRole("button", { name: "reset_password_submit" }),
		);

		await waitFor(() => {
			expect(mockState.navigate).toHaveBeenCalledWith("/", { replace: true });
		});
		expect(mockState.syncSession).toHaveBeenCalledWith(900);
		expect(mockState.refreshUser).toHaveBeenCalledTimes(1);
		expect(mockState.toastSuccess).toHaveBeenCalledWith(
			"reset_password_success_signed_in",
		);
	});

	it("continues a reset that requires MFA through the login challenge", async () => {
		mockState.location = {
			hash: "#token=reset-token",
			pathname: "/reset-password",
			search: "",
		};
		mockState.confirmPasswordReset.mockResolvedValueOnce({
			status: "mfa_required",
			expiresIn: 300,
			flowToken: "mfa-flow",
			methods: ["totp", "recovery_code"],
		});

		render(<ResetPasswordPage />);

		fireEvent.change(screen.getByLabelText("password"), {
			target: { value: "newsecret456" },
		});
		fireEvent.click(
			screen.getByRole("button", { name: "reset_password_submit" }),
		);

		await waitFor(() => {
			expect(mockState.navigate).toHaveBeenCalledWith(
				{
					pathname: "/login",
					search:
						"?expires_in=300&flow=mfa-flow&methods=totp%2Crecovery_code&mfa=required&return_path=%2Freset-password%3Freview%3Drequired",
				},
				{ replace: true },
			);
		});
		expect(mockState.syncSession).not.toHaveBeenCalled();
	});

	it("opens the access review directly from the review-required query", () => {
		mockState.location = {
			hash: "",
			pathname: "/reset-password",
			search: "?review=required",
		};

		render(<ResetPasswordPage />);

		expect(screen.getByText("reset_password_review_title")).toBeInTheDocument();
		expect(
			screen.getByRole("button", { name: "reset_password_review_submit" }),
		).toBeInTheDocument();
		expect(screen.queryByLabelText("password")).not.toBeInTheDocument();
	});

	it("finishes the access review and enters the app", async () => {
		mockState.location = {
			hash: "",
			pathname: "/reset-password",
			search: "?review=required",
		};

		render(<ResetPasswordPage />);
		fireEvent.click(
			screen.getByRole("button", { name: "reset_password_review_submit" }),
		);

		await waitFor(() => {
			expect(mockState.finishAccessReview).toHaveBeenCalledTimes(1);
		});
		await waitFor(() => {
			expect(mockState.navigate).toHaveBeenCalledWith("/", { replace: true });
		});
		expect(mockState.syncSession).toHaveBeenCalledWith(900);
		expect(mockState.me).toHaveBeenCalledTimes(1);
		expect(mockState.refreshUser).toHaveBeenCalledTimes(1);
		expect(mockState.toastSuccess).toHaveBeenCalledWith(
			"reset_password_review_success",
		);
	});

	it("routes access review completion to forced change while still due", async () => {
		mockState.location = {
			hash: "",
			pathname: "/reset-password",
			search: "?review=required",
		};
		mockState.me.mockResolvedValueOnce({ must_change_password: true });

		render(<ResetPasswordPage />);
		fireEvent.click(
			screen.getByRole("button", { name: "reset_password_review_submit" }),
		);

		await waitFor(() => {
			expect(mockState.navigate).toHaveBeenCalledWith(
				"/force-password-change",
				{ replace: true },
			);
		});
		expect(mockState.syncSession).toHaveBeenCalledWith(900);
		expect(mockState.refreshUser).toHaveBeenCalledTimes(1);
	});

	it("treats an already-finished access review as signed in", async () => {
		mockState.location = {
			hash: "",
			pathname: "/reset-password",
			search: "?review=required",
		};
		mockState.finishAccessReview.mockRejectedValueOnce(
			new MockApiError("auth.access_review_not_due", "not due"),
		);

		render(<ResetPasswordPage />);
		fireEvent.click(
			screen.getByRole("button", { name: "reset_password_review_submit" }),
		);

		await waitFor(() => {
			expect(mockState.navigate).toHaveBeenCalledWith("/", { replace: true });
		});
		expect(mockState.syncSession).not.toHaveBeenCalled();
		expect(mockState.me).toHaveBeenCalledTimes(1);
		expect(mockState.refreshUser).toHaveBeenCalledTimes(1);
		expect(mockState.toastSuccess).not.toHaveBeenCalled();
		expect(mockState.handleApiError).not.toHaveBeenCalled();
	});

	it("shows an expired state when the reset session is gone", async () => {
		mockState.location = {
			hash: "",
			pathname: "/reset-password",
			search: "?review=required",
		};
		mockState.finishAccessReview.mockRejectedValueOnce(
			new MockApiError("auth.token_invalid", "invalid"),
		);

		render(<ResetPasswordPage />);
		fireEvent.click(
			screen.getByRole("button", { name: "reset_password_review_submit" }),
		);

		expect(
			await screen.findByText("reset_password_review_expired_title"),
		).toBeInTheDocument();
		expect(
			screen.getByRole("button", { name: "go_to_login" }),
		).toBeInTheDocument();
		expect(mockState.handleApiError).not.toHaveBeenCalled();
	});

	it("routes a finish refusal for forced password change to that screen", async () => {
		mockState.location = {
			hash: "",
			pathname: "/reset-password",
			search: "?review=required",
		};
		mockState.finishAccessReview.mockRejectedValueOnce(
			new MockApiError("auth.password_change_required", "password change due"),
		);

		render(<ResetPasswordPage />);
		fireEvent.click(
			screen.getByRole("button", { name: "reset_password_review_submit" }),
		);

		await waitFor(() => {
			expect(mockState.navigate).toHaveBeenCalledWith(
				"/force-password-change",
				{ replace: true },
			);
		});
		expect(mockState.refreshUser).toHaveBeenCalledTimes(1);
	});

	it("reports unexpected access review failures", async () => {
		mockState.location = {
			hash: "",
			pathname: "/reset-password",
			search: "?review=required",
		};
		const failure = new MockApiError(
			"validation.request_origin_invalid",
			"untrusted",
		);
		mockState.finishAccessReview.mockRejectedValueOnce(failure);

		render(<ResetPasswordPage />);
		fireEvent.click(
			screen.getByRole("button", { name: "reset_password_review_submit" }),
		);

		await waitFor(() => {
			expect(mockState.handleApiError).toHaveBeenCalledWith(failure);
		});
		expect(mockState.navigate).not.toHaveBeenCalled();
	});

	it("switches to an invalid state for used or bad tokens", async () => {
		mockState.location = {
			hash: "#token=reset-token",
			pathname: "/reset-password",
			search: "",
		};
		mockState.confirmPasswordReset.mockRejectedValueOnce(
			new MockApiError("auth.contact_verification_invalid", "invalid"),
		);

		render(<ResetPasswordPage />);

		fireEvent.change(screen.getByLabelText("password"), {
			target: { value: "newsecret456" },
		});
		fireEvent.click(
			screen.getByRole("button", { name: "reset_password_submit" }),
		);

		expect(
			await screen.findByText("reset_password_invalid_title"),
		).toBeInTheDocument();
	});

	it("switches to an expired state for expired tokens", async () => {
		mockState.location = {
			hash: "#token=reset-token",
			pathname: "/reset-password",
			search: "",
		};
		mockState.confirmPasswordReset.mockRejectedValueOnce(
			new MockApiError("auth.contact_verification_expired", "expired"),
		);

		render(<ResetPasswordPage />);

		fireEvent.change(screen.getByLabelText("password"), {
			target: { value: "newsecret456" },
		});
		fireEvent.click(
			screen.getByRole("button", { name: "reset_password_submit" }),
		);

		expect(
			await screen.findByText("reset_password_expired_title"),
		).toBeInTheDocument();
	});

	it("maps Forge's generic link refusal to the invalid state", async () => {
		mockState.location = {
			hash: "#token=reset-token",
			pathname: "/reset-password",
			search: "",
		};
		mockState.confirmPasswordReset.mockRejectedValueOnce(
			new MockApiError("auth.link_not_valid", "invalid"),
		);

		render(<ResetPasswordPage />);

		fireEvent.change(screen.getByLabelText("password"), {
			target: { value: "newsecret456" },
		});
		fireEvent.click(
			screen.getByRole("button", { name: "reset_password_submit" }),
		);

		expect(
			await screen.findByText("reset_password_invalid_title"),
		).toBeInTheDocument();
	});
});
