import {
	act,
	fireEvent,
	render,
	screen,
	waitFor,
} from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import LoginPage from "@/pages/LoginPage";
import { useThemeStore } from "@/stores/themeStore";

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

const MockWebAuthnCancelledError = vi.hoisted(
	() =>
		class MockWebAuthnCancelledError extends Error {
			constructor(message = "cancelled") {
				super(message);
				this.name = "WebAuthnCancelledError";
			}
		},
);

const MockWebAuthnUnsupportedError = vi.hoisted(
	() =>
		class MockWebAuthnUnsupportedError extends Error {
			constructor(message = "unsupported") {
				super(message);
				this.name = "WebAuthnUnsupportedError";
			}
		},
);

const mockTranslate = vi.hoisted(
	() => (key: string, options?: Record<string, unknown>) => {
		const normalized = key.replace(/^core:/, "");
		if (
			normalized === "external_auth_sign_in_with" &&
			typeof options?.provider === "string"
		) {
			return `external_auth_sign_in_with ${options.provider}`;
		}
		if (
			normalized === "mfa_flow_remaining" &&
			typeof options?.seconds === "number"
		) {
			return `mfa_flow_remaining ${options.seconds}`;
		}
		return normalized;
	},
);

const mockState = vi.hoisted(() => ({
	activateAccount: vi.fn(),
	check: vi.fn(),
	confirmEmailChange: vi.fn(),
	conditionalPasskeyError: null as Error | null,
	handleApiError: vi.fn(),
	allowUserRegistration: true,
	validationIssuesEmpty: false,
	conditionalPasskeySupported: false,
	forceEnableDisabledButtons: false,
	passkeyLoginEnabled: true,
	passwordLoginEnabled: true,
	finishAccessReview: vi.fn(),
	finishPasskeyLogin: vi.fn(),
	getPasskeyCredential: vi.fn(),
	invalidateSystemSetupState: vi.fn(),
	isAuthenticated: false,
	locationAssign: vi.fn(),
	listExternalAuthProviders: vi.fn(),
	login: vi.fn(),
	loggerWarn: vi.fn(),
	me: vi.fn(),
	location: {
		hash: "",
		pathname: "/login",
		search: "",
	},
	navigate: vi.fn(),
	refreshUser: vi.fn(),
	register: vi.fn(),
	requestPasswordReset: vi.fn(),
	resendRegisterActivation: vi.fn(),
	sendMfaEmailCode: vi.fn(),
	setSystemSetupState: vi.fn(),
	setup: vi.fn(),
	startExternalAuthEmailVerification: vi.fn(),
	startExternalAuthLogin: vi.fn(),
	startPasskeyLogin: vi.fn(),
	syncSession: vi.fn(),
	toastError: vi.fn(),
	toastSuccess: vi.fn(),
	verifyMfaChallenge: vi.fn(),
	warmupLoginSuccessPath: vi.fn(),
	webAuthnSupported: false,
}));

function requestAnimationFrameCallback(callback: FrameRequestCallback) {
	callback(0);
	return 0;
}

vi.mock("react-i18next", () => ({
	useTranslation: () => ({
		t: mockTranslate,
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
		AuthAccessReviewPending: "auth.access_review_pending",
		AuthAccountDisabled: "auth.account_disabled",
		AuthPasswordChangeRequired: "auth.password_change_required",
		CredentialsFailed: "auth.credentials_failed",
		PendingActivation: "auth.pending_activation",
	},
}));

vi.mock("sonner", () => ({
	toast: {
		error: (...args: unknown[]) => mockState.toastError(...args),
		success: (...args: unknown[]) => mockState.toastSuccess(...args),
	},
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
			disabled={disabled && !mockState.forceEnableDisabledButtons}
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

vi.mock("@/hooks/useApiError", () => ({
	handleApiError: (...args: unknown[]) => mockState.handleApiError(...args),
}));

vi.mock("@/lib/validation", () => ({
	emailSchema: {
		safeParse: (value: string) =>
			/^[^@]+@[^@]+\.[^@]+$/.test(value)
				? { success: true }
				: {
						error: {
							issues: mockState.validationIssuesEmpty
								? []
								: [{ message: "invalid-email" }],
						},
						success: false,
					},
	},
	existingPasswordSchema: {
		safeParse: (value: string) =>
			value.length > 0
				? { success: true }
				: {
						error: { issues: [{ message: "password-required" }] },
						success: false,
					},
	},
	passwordSchema: {
		safeParse: (value: string) =>
			value.length >= 8
				? { success: true }
				: {
						error: { issues: [{ message: "invalid-password" }] },
						success: false,
					},
	},
	usernameSchema: {
		safeParse: (value: string) =>
			/^[a-zA-Z0-9_-]{4,16}$/.test(value)
				? { success: true }
				: {
						error: { issues: [{ message: "invalid-username" }] },
						success: false,
					},
	},
}));

vi.mock("@/lib/logger", () => ({
	logger: {
		warn: (...args: unknown[]) => mockState.loggerWarn(...args),
	},
}));

vi.mock("@/lib/pwaWarmup", () => ({
	warmupLoginSuccessPath: () => mockState.warmupLoginSuccessPath(),
}));

vi.mock("@/pages/login/ExternalAuthRecoveryPanel", () => ({
	ExternalAuthRecoveryPanel: ({
		email,
		emailError,
		onBack,
		onEmailChange,
		sent,
		t,
	}: {
		email: string;
		emailError: string;
		onBack: () => void;
		onEmailChange: (value: string, error: string) => void;
		sent: boolean;
		t: (key: string) => string;
	}) => (
		<div>
			<div>external_auth_email_verification_title</div>
			<div>{sent ? "external_auth_email_verification_sent_title" : ""}</div>
			{!sent ? (
				<div>
					<label htmlFor="external-auth-recovery-email">email</label>
					<input
						id="external-auth-recovery-email"
						value={email}
						onChange={(event) => {
							const value = event.target.value;
							onEmailChange(
								value,
								/^[^@]+@[^@]+\.[^@]+$/.test(value) ? "" : "invalid-email",
							);
						}}
					/>
					<div>{emailError}</div>
					<button type="submit">
						{t("external_auth_email_verification_send")}
					</button>
				</div>
			) : null}
			<div>{sent && email ? `email: ${email}` : ""}</div>
			<button type="button" onClick={onBack}>
				back_to_sign_in
			</button>
		</div>
	),
}));

vi.mock("@/pages/login/ExternalAuthMailStepPanel", () => ({
	ExternalAuthMailStepPanel: ({
		pending,
		token,
	}: {
		pending: string;
		token: string;
	}) => (
		<div>
			mail-step:{pending}:{token}
		</div>
	),
}));

vi.mock("@/pages/login/ExternalAuthLinkPanel", () => ({
	ExternalAuthLinkPanel: ({
		pending,
		returnPath,
		signedIn,
	}: {
		pending: string;
		returnPath: string;
		signedIn: boolean;
	}) => (
		<div>
			link-panel:{pending}:{String(signedIn)}:{returnPath}
		</div>
	),
}));

vi.mock("@/services/authService", () => ({
	authService: {
		activateAccount: (...args: unknown[]) => mockState.activateAccount(...args),
		check: (...args: unknown[]) => mockState.check(...args),
		confirmEmailChange: (...args: unknown[]) =>
			mockState.confirmEmailChange(...args),
		finishAccessReview: (...args: unknown[]) =>
			mockState.finishAccessReview(...args),
		finishPasskeyLogin: (...args: unknown[]) =>
			mockState.finishPasskeyLogin(...args),
		listExternalAuthProviders: (...args: unknown[]) =>
			mockState.listExternalAuthProviders(...args),
		login: (...args: unknown[]) => mockState.login(...args),
		me: (...args: unknown[]) => mockState.me(...args),
		requestPasswordReset: (...args: unknown[]) =>
			mockState.requestPasswordReset(...args),
		register: (...args: unknown[]) => mockState.register(...args),
		resendRegisterActivation: (...args: unknown[]) =>
			mockState.resendRegisterActivation(...args),
		sendMfaEmailCode: (...args: unknown[]) =>
			mockState.sendMfaEmailCode(...args),
		setup: (...args: unknown[]) => mockState.setup(...args),
		startExternalAuthEmailVerification: (...args: unknown[]) =>
			mockState.startExternalAuthEmailVerification(...args),
		startExternalAuthLogin: (...args: unknown[]) =>
			mockState.startExternalAuthLogin(...args),
		startPasskeyLogin: (...args: unknown[]) =>
			mockState.startPasskeyLogin(...args),
		verifyMfaChallenge: (...args: unknown[]) =>
			mockState.verifyMfaChallenge(...args),
	},
}));

vi.mock("@/stores/authStore", () => ({
	useAuthStore: (
		selector: (state: {
			isAuthenticated: boolean;
			refreshUser: typeof mockState.refreshUser;
			syncSession: typeof mockState.syncSession;
		}) => unknown,
	) =>
		selector({
			isAuthenticated: mockState.isAuthenticated,
			refreshUser: mockState.refreshUser,
			syncSession: mockState.syncSession,
		}),
}));

vi.mock("@/stores/systemSetupStore", () => ({
	useSystemSetupStore: (
		selector: (state: {
			invalidate: typeof mockState.invalidateSystemSetupState;
			setSetupState: typeof mockState.setSystemSetupState;
		}) => unknown,
	) =>
		selector({
			invalidate: mockState.invalidateSystemSetupState,
			setSetupState: mockState.setSystemSetupState,
		}),
}));

vi.mock("@/lib/webauthn", () => ({
	getPasskeyCredential: (...args: unknown[]) =>
		mockState.getPasskeyCredential(...args),
	isConditionalPasskeyLoginAvailable: () =>
		mockState.conditionalPasskeyError
			? Promise.reject(mockState.conditionalPasskeyError)
			: Promise.resolve(mockState.conditionalPasskeySupported),
	isWebAuthnSupported: () => mockState.webAuthnSupported,
	WebAuthnCancelledError: MockWebAuthnCancelledError,
	WebAuthnUnsupportedError: MockWebAuthnUnsupportedError,
}));

vi.mock("@/stores/frontendConfigStore", () => ({
	useFrontendConfigStore: (
		selector: (state: {
			allowUserRegistration: boolean;
			branding: {
				title: string;
				wordmarkDarkUrl: string;
				wordmarkLightUrl: string;
			};
			passkeyLoginEnabled: boolean;
			passwordLoginEnabled: boolean;
		}) => unknown,
	) =>
		selector({
			allowUserRegistration: mockState.allowUserRegistration,
			branding: {
				title: "AsterDrive",
				wordmarkDarkUrl: "/static/asterdrive/asterdrive-dark.svg",
				wordmarkLightUrl: "/static/asterdrive/asterdrive-light.svg",
			},
			passkeyLoginEnabled: mockState.passkeyLoginEnabled,
			passwordLoginEnabled: mockState.passwordLoginEnabled,
		}),
}));

describe("LoginPage", () => {
	beforeEach(() => {
		vi.spyOn(window, "requestAnimationFrame").mockImplementation(
			requestAnimationFrameCallback,
		);
		Object.defineProperty(window, "location", {
			configurable: true,
			value: {
				...window.location,
				assign: mockState.locationAssign,
			},
		});
		document.documentElement.classList.remove("dark");
		mockState.allowUserRegistration = true;
		mockState.validationIssuesEmpty = false;
		mockState.conditionalPasskeyError = null;
		mockState.conditionalPasskeySupported = false;
		mockState.forceEnableDisabledButtons = false;
		mockState.passkeyLoginEnabled = true;
		mockState.passwordLoginEnabled = true;
		mockState.activateAccount.mockReset();
		mockState.check.mockReset();
		mockState.confirmEmailChange.mockReset();
		mockState.finishAccessReview.mockReset();
		mockState.finishPasskeyLogin.mockReset();
		mockState.getPasskeyCredential.mockReset();
		mockState.handleApiError.mockReset();
		mockState.isAuthenticated = false;
		mockState.locationAssign.mockReset();
		mockState.listExternalAuthProviders.mockReset();
		mockState.login.mockReset();
		mockState.loggerWarn.mockReset();
		mockState.me.mockReset();
		mockState.invalidateSystemSetupState.mockReset();
		mockState.location = {
			hash: "",
			pathname: "/login",
			search: "",
		};
		mockState.navigate.mockReset();
		mockState.refreshUser.mockReset();
		mockState.register.mockReset();
		mockState.requestPasswordReset.mockReset();
		mockState.resendRegisterActivation.mockReset();
		mockState.sendMfaEmailCode.mockReset();
		mockState.setSystemSetupState.mockReset();
		mockState.setup.mockReset();
		mockState.startExternalAuthEmailVerification.mockReset();
		mockState.startExternalAuthLogin.mockReset();
		mockState.startPasskeyLogin.mockReset();
		mockState.syncSession.mockReset();
		mockState.toastError.mockReset();
		mockState.toastSuccess.mockReset();
		mockState.verifyMfaChallenge.mockReset();
		mockState.warmupLoginSuccessPath.mockReset();
		mockState.webAuthnSupported = false;
		mockState.finishAccessReview.mockResolvedValue({ expiresIn: 900 });
		mockState.finishPasskeyLogin.mockResolvedValue({
			status: "authenticated",
			expiresIn: 900,
		});
		mockState.getPasskeyCredential.mockResolvedValue({ id: "credential-1" });
		mockState.listExternalAuthProviders.mockResolvedValue([]);
		mockState.login.mockResolvedValue({
			status: "authenticated",
			expiresIn: 900,
		});
		mockState.me.mockResolvedValue({ must_change_password: true });
		mockState.refreshUser.mockResolvedValue(undefined);
		mockState.register.mockResolvedValue({ email_verified: false });
		mockState.requestPasswordReset.mockResolvedValue(undefined);
		mockState.resendRegisterActivation.mockResolvedValue(undefined);
		mockState.sendMfaEmailCode.mockResolvedValue({
			expires_in: 600,
			resend_after: 60,
		});
		mockState.setup.mockResolvedValue(undefined);
		mockState.startExternalAuthEmailVerification.mockResolvedValue({
			message: "sent",
		});
		mockState.startExternalAuthLogin.mockResolvedValue({
			authorization_url: "https://idp.example.com/authorize",
		});
		mockState.startPasskeyLogin.mockResolvedValue({
			flow_id: "flow-1",
			public_key: { publicKey: { challenge: "AQID" } },
		});
		mockState.syncSession.mockReturnValue(undefined);
		mockState.verifyMfaChallenge.mockResolvedValue({
			status: "authenticated",
			expiresIn: 900,
		});
		mockState.check.mockResolvedValue({
			setup_state: "ready",
			has_users: true,
			allow_user_registration: true,
			passkey_login_enabled: true,
			password_login_enabled: true,
		});
		useThemeStore.setState({ resolvedTheme: "light" });
	});

	afterEach(() => {
		vi.useRealTimers();
	});

	it("renders the activation form for an unauthenticated login link", () => {
		mockState.location = {
			hash: "#token=activation-token",
			pathname: "/login",
			search: "",
		};

		render(<LoginPage />);

		expect(screen.getByText("activate_account_title")).toBeInTheDocument();
		expect(
			screen.getByRole("button", { name: "activate_account_submit" }),
		).toBeInTheDocument();
		expect(mockState.check).not.toHaveBeenCalled();
	});

	it("renders the email-change confirmation for a signed-in login link", () => {
		mockState.isAuthenticated = true;
		mockState.location = {
			hash: "#token=change-token",
			pathname: "/login",
			search: "",
		};

		render(<LoginPage />);

		expect(screen.getByText("email_change_confirm_title")).toBeInTheDocument();
		expect(
			screen.getByRole("button", { name: /email_change_confirm_submit/ }),
		).toBeInTheDocument();
		expect(mockState.check).not.toHaveBeenCalled();
	});

	it("routes an external mail-step fragment to the mail-step panel", () => {
		mockState.location = {
			hash: "#token=mail-token&pending=pend-1",
			pathname: "/login",
			search: "",
		};

		render(<LoginPage />);

		expect(screen.getByText("mail-step:pend-1:mail-token")).toBeInTheDocument();
		expect(mockState.check).not.toHaveBeenCalled();
	});

	it("routes link_required to the external auth link panel", () => {
		mockState.isAuthenticated = true;
		mockState.location = {
			hash: "",
			pathname: "/login",
			search:
				"?external_auth=link_required&pending=pend-2&return_path=%2Ffiles",
		};

		render(<LoginPage />);

		expect(
			screen.getByText("link-panel:pend-2:true:/files"),
		).toBeInTheDocument();
		expect(mockState.check).not.toHaveBeenCalled();
	});

	it("warms the likely login success path after the login page becomes idle", async () => {
		vi.useFakeTimers();
		render(<LoginPage />);

		expect(mockState.warmupLoginSuccessPath).not.toHaveBeenCalled();

		await vi.advanceTimersByTimeAsync(899);
		expect(mockState.warmupLoginSuccessPath).not.toHaveBeenCalled();

		await vi.advanceTimersByTimeAsync(1);
		await Promise.resolve();
		await Promise.resolve();
		expect(mockState.warmupLoginSuccessPath).toHaveBeenCalledTimes(1);
	});

	it("loads public auth state and signs users in from the default login mode", async () => {
		render(<LoginPage />);

		await waitFor(() => {
			expect(mockState.check).toHaveBeenCalledWith();
		});
		expect(
			await screen.findByRole("button", { name: "sign_in" }),
		).toBeInTheDocument();

		fireEvent.change(screen.getByLabelText("email_or_username"), {
			target: { value: "user@example.com" },
		});

		fireEvent.change(screen.getByLabelText("password"), {
			target: { value: "secret7" },
		});
		fireEvent.click(screen.getByRole("button", { name: "sign_in" }));

		await waitFor(() => {
			expect(mockState.login).toHaveBeenCalledWith(
				"user@example.com",
				"secret7",
			);
		});
		await waitFor(() => {
			expect(mockState.navigate).toHaveBeenCalledWith("/", { replace: true });
		});
		expect(mockState.syncSession).toHaveBeenCalledWith(900);
		expect(mockState.refreshUser).toHaveBeenCalledTimes(1);
		expect(mockState.toastSuccess).toHaveBeenCalledWith("login_success");
	});

	it("routes password logins requiring a password change to the forced change screen", async () => {
		mockState.login.mockResolvedValueOnce({
			status: "password_change_required",
			expiresIn: 900,
		});

		render(<LoginPage />);

		fireEvent.change(await screen.findByLabelText("email_or_username"), {
			target: { value: "user@example.com" },
		});
		fireEvent.change(screen.getByLabelText("password"), {
			target: { value: "temporary123" },
		});
		fireEvent.click(screen.getByRole("button", { name: "sign_in" }));

		await waitFor(() => {
			expect(mockState.navigate).toHaveBeenCalledWith(
				"/force-password-change",
				{ replace: true },
			);
		});
		expect(mockState.syncSession).toHaveBeenCalledWith(900);
		expect(mockState.refreshUser).toHaveBeenCalledTimes(1);
		expect(mockState.toastSuccess).not.toHaveBeenCalledWith("login_success");
	});

	it("routes reset-session password change logins to the access review page", async () => {
		mockState.login.mockResolvedValueOnce({
			status: "password_change_required",
			expiresIn: 900,
		});
		mockState.me.mockResolvedValueOnce({ must_change_password: false });

		render(<LoginPage />);

		fireEvent.change(await screen.findByLabelText("email_or_username"), {
			target: { value: "user@example.com" },
		});
		fireEvent.change(screen.getByLabelText("password"), {
			target: { value: "newsecret123" },
		});
		fireEvent.click(screen.getByRole("button", { name: "sign_in" }));

		await waitFor(() => {
			expect(mockState.navigate).toHaveBeenCalledWith(
				"/reset-password?review=required",
				{ replace: true },
			);
		});
		expect(mockState.me).toHaveBeenCalledTimes(1);
		expect(mockState.syncSession).not.toHaveBeenCalled();
		expect(mockState.refreshUser).not.toHaveBeenCalled();
		expect(mockState.toastSuccess).not.toHaveBeenCalledWith("login_success");
	});

	it("routes reset-session MFA completions to the access review page", async () => {
		mockState.login.mockResolvedValueOnce({
			status: "mfa_required",
			flowToken: "mfa-flow",
			expiresIn: 300,
			methods: ["totp"],
		});
		mockState.verifyMfaChallenge.mockResolvedValueOnce({
			status: "password_change_required",
			expiresIn: 900,
		});
		mockState.me.mockResolvedValueOnce({ must_change_password: false });

		render(<LoginPage />);

		fireEvent.change(await screen.findByLabelText("email_or_username"), {
			target: { value: "user@example.com" },
		});
		fireEvent.change(screen.getByLabelText("password"), {
			target: { value: "newsecret123" },
		});
		fireEvent.click(screen.getByRole("button", { name: "sign_in" }));

		await screen.findByText("mfa_required_title");
		fireEvent.change(await screen.findByLabelText("mfa_totp_code_label"), {
			target: { value: "123456" },
		});
		fireEvent.click(await screen.findByRole("button", { name: /mfa_verify/ }));

		await waitFor(() => {
			expect(mockState.navigate).toHaveBeenCalledWith(
				"/reset-password?review=required",
				{ replace: true },
			);
		});
		expect(mockState.syncSession).not.toHaveBeenCalled();
		expect(mockState.refreshUser).not.toHaveBeenCalled();
	});

	it("finishes a pending access review when the user signs in again", async () => {
		mockState.login.mockRejectedValueOnce(
			new MockApiError("auth.access_review_pending", "pending"),
		);
		mockState.me.mockResolvedValueOnce({ must_change_password: false });

		render(<LoginPage />);

		fireEvent.change(await screen.findByLabelText("email_or_username"), {
			target: { value: "user@example.com" },
		});
		fireEvent.change(screen.getByLabelText("password"), {
			target: { value: "newsecret123" },
		});
		fireEvent.click(screen.getByRole("button", { name: "sign_in" }));

		await waitFor(() => {
			expect(mockState.finishAccessReview).toHaveBeenCalledTimes(1);
		});
		await waitFor(() => {
			expect(mockState.navigate).toHaveBeenCalledWith("/", { replace: true });
		});
		expect(mockState.syncSession).toHaveBeenCalledWith(900);
		expect(mockState.me).toHaveBeenCalledTimes(1);
		expect(mockState.refreshUser).toHaveBeenCalledTimes(1);
		expect(mockState.toastSuccess).toHaveBeenCalledWith("login_success");
		expect(mockState.handleApiError).not.toHaveBeenCalled();
	});

	it("routes a finished pending access review to forced password change", async () => {
		mockState.login.mockRejectedValueOnce(
			new MockApiError("auth.access_review_pending", "pending"),
		);
		mockState.me.mockResolvedValueOnce({ must_change_password: true });

		render(<LoginPage />);

		fireEvent.change(await screen.findByLabelText("email_or_username"), {
			target: { value: "user@example.com" },
		});
		fireEvent.change(screen.getByLabelText("password"), {
			target: { value: "newsecret123" },
		});
		fireEvent.click(screen.getByRole("button", { name: "sign_in" }));

		await waitFor(() => {
			expect(mockState.navigate).toHaveBeenCalledWith(
				"/force-password-change",
				{ replace: true },
			);
		});
		expect(mockState.syncSession).toHaveBeenCalledWith(900);
		expect(mockState.refreshUser).toHaveBeenCalledTimes(1);
	});

	it("reports the pending access review error when finishing it fails", async () => {
		const pending = new MockApiError("auth.access_review_pending", "pending");
		mockState.login.mockRejectedValueOnce(pending);
		mockState.finishAccessReview.mockRejectedValueOnce(
			new MockApiError("auth.token_invalid", "expired"),
		);

		render(<LoginPage />);

		fireEvent.change(await screen.findByLabelText("email_or_username"), {
			target: { value: "user@example.com" },
		});
		fireEvent.change(screen.getByLabelText("password"), {
			target: { value: "newsecret123" },
		});
		fireEvent.click(screen.getByRole("button", { name: "sign_in" }));

		await waitFor(() => {
			expect(mockState.finishAccessReview).toHaveBeenCalledTimes(1);
		});
		await waitFor(() => {
			expect(mockState.handleApiError).toHaveBeenCalledWith(pending);
		});
		expect(mockState.navigate).not.toHaveBeenCalled();
		expect(mockState.syncSession).not.toHaveBeenCalled();
		expect(mockState.refreshUser).not.toHaveBeenCalled();
	});

	it("moves password login into the MFA panel and signs in after verification", async () => {
		mockState.login.mockResolvedValueOnce({
			status: "mfa_required",
			flowToken: "mfa-flow",
			expiresIn: 300,
			methods: ["totp", "recovery_code"],
		});

		render(<LoginPage />);

		fireEvent.change(await screen.findByLabelText("email_or_username"), {
			target: { value: "user@example.com" },
		});
		fireEvent.change(screen.getByLabelText("password"), {
			target: { value: "secret123" },
		});
		fireEvent.click(screen.getByRole("button", { name: "sign_in" }));

		expect(await screen.findByText("mfa_required_title")).toBeInTheDocument();
		expect(mockState.syncSession).not.toHaveBeenCalled();

		fireEvent.change(await screen.findByLabelText("mfa_totp_code_label"), {
			target: { value: "123456" },
		});
		fireEvent.click(await screen.findByRole("button", { name: /mfa_verify/ }));

		await waitFor(() => {
			expect(mockState.verifyMfaChallenge).toHaveBeenCalledWith({
				flow_token: "mfa-flow",
				method: "totp",
				code: "123456",
			});
		});
		expect(mockState.syncSession).toHaveBeenCalledWith(900);
		expect(mockState.refreshUser).toHaveBeenCalledTimes(1);
		expect(mockState.toastSuccess).toHaveBeenCalledWith("login_success");
		await waitFor(() => {
			expect(mockState.navigate).toHaveBeenCalledWith("/", { replace: true });
		});
	});

	it("routes MFA completions requiring a password change to the forced change screen", async () => {
		mockState.login.mockResolvedValueOnce({
			status: "mfa_required",
			flowToken: "mfa-flow",
			expiresIn: 300,
			methods: ["totp"],
		});
		mockState.verifyMfaChallenge.mockResolvedValueOnce({
			status: "password_change_required",
			expiresIn: 900,
		});

		render(<LoginPage />);

		fireEvent.change(await screen.findByLabelText("email_or_username"), {
			target: { value: "user@example.com" },
		});
		fireEvent.change(screen.getByLabelText("password"), {
			target: { value: "temporary123" },
		});
		fireEvent.click(screen.getByRole("button", { name: "sign_in" }));

		await screen.findByText("mfa_required_title");
		fireEvent.change(await screen.findByLabelText("mfa_totp_code_label"), {
			target: { value: "123456" },
		});
		fireEvent.click(await screen.findByRole("button", { name: /mfa_verify/ }));

		await waitFor(() => {
			expect(mockState.navigate).toHaveBeenCalledWith(
				"/force-password-change",
				{ replace: true },
			);
		});
		expect(mockState.syncSession).toHaveBeenCalledWith(900);
		expect(mockState.refreshUser).toHaveBeenCalledTimes(1);
		expect(mockState.toastSuccess).not.toHaveBeenCalledWith("login_success");
	});

	it("submits recovery codes from the single MFA field", async () => {
		mockState.login.mockResolvedValueOnce({
			status: "mfa_required",
			flowToken: "mfa-flow",
			expiresIn: 300,
			methods: ["totp", "recovery_code"],
		});

		render(<LoginPage />);

		fireEvent.change(await screen.findByLabelText("email_or_username"), {
			target: { value: "user@example.com" },
		});
		fireEvent.change(screen.getByLabelText("password"), {
			target: { value: "secret123" },
		});
		fireEvent.click(screen.getByRole("button", { name: "sign_in" }));

		await screen.findByText("mfa_required_title");
		fireEvent.click(
			await screen.findByRole("button", { name: /mfa_method_recovery_code/ }),
		);
		fireEvent.change(await screen.findByLabelText("mfa_recovery_code_label"), {
			target: { value: "G3THI-TMIHN" },
		});
		fireEvent.click(await screen.findByRole("button", { name: /mfa_verify/ }));

		await waitFor(() => {
			expect(mockState.verifyMfaChallenge).toHaveBeenCalledWith({
				flow_token: "mfa-flow",
				method: "recovery_code",
				code: "G3THI-TMIHN",
			});
		});
	});

	it("sends and verifies an email MFA code", async () => {
		mockState.login.mockResolvedValueOnce({
			status: "mfa_required",
			flowToken: "mfa-flow",
			expiresIn: 300,
			methods: ["email_code"],
		});
		mockState.sendMfaEmailCode.mockResolvedValueOnce({
			expires_in: 600,
			resend_after: 60,
		});

		render(<LoginPage />);

		fireEvent.change(await screen.findByLabelText("email_or_username"), {
			target: { value: "user@example.com" },
		});
		fireEvent.change(screen.getByLabelText("password"), {
			target: { value: "secret123" },
		});
		fireEvent.click(screen.getByRole("button", { name: "sign_in" }));

		expect(await screen.findByText("mfa_required_title")).toBeInTheDocument();
		fireEvent.click(
			await screen.findByRole("button", { name: /mfa_email_code_send/ }),
		);

		await waitFor(() => {
			expect(mockState.sendMfaEmailCode).toHaveBeenCalledWith({
				flow_token: "mfa-flow",
			});
		});
		expect(mockState.toastSuccess).toHaveBeenCalledWith("mfa_email_code_sent");

		fireEvent.change(await screen.findByLabelText("mfa_email_code_label"), {
			target: { value: "12345678" },
		});
		fireEvent.click(screen.getByRole("button", { name: /mfa_verify/ }));

		await waitFor(() => {
			expect(mockState.verifyMfaChallenge).toHaveBeenCalledWith({
				flow_token: "mfa-flow",
				method: "email_code",
				code: "12345678",
			});
		});
	});

	it("does not verify email MFA before a code has been sent", async () => {
		mockState.forceEnableDisabledButtons = true;
		mockState.login.mockResolvedValueOnce({
			status: "mfa_required",
			flowToken: "mfa-flow",
			expiresIn: 300,
			methods: ["email_code"],
		});

		render(<LoginPage />);

		fireEvent.change(await screen.findByLabelText("email_or_username"), {
			target: { value: "user@example.com" },
		});
		fireEvent.change(screen.getByLabelText("password"), {
			target: { value: "secret123" },
		});
		fireEvent.click(screen.getByRole("button", { name: "sign_in" }));

		await screen.findByText("mfa_required_title");
		fireEvent.click(await screen.findByRole("button", { name: /mfa_verify/ }));

		expect(
			await screen.findByText("mfa_email_code_required_send"),
		).toBeInTheDocument();
		expect(mockState.verifyMfaChallenge).not.toHaveBeenCalled();
		expect(mockState.sendMfaEmailCode).not.toHaveBeenCalled();
	});

	it("strips email MFA input to eight digits before verification", async () => {
		mockState.login.mockResolvedValueOnce({
			status: "mfa_required",
			flowToken: "mfa-flow",
			expiresIn: 300,
			methods: ["email_code"],
		});

		render(<LoginPage />);

		fireEvent.change(await screen.findByLabelText("email_or_username"), {
			target: { value: "user@example.com" },
		});
		fireEvent.change(screen.getByLabelText("password"), {
			target: { value: "secret123" },
		});
		fireEvent.click(screen.getByRole("button", { name: "sign_in" }));

		await screen.findByText("mfa_required_title");
		fireEvent.click(
			await screen.findByRole("button", { name: /mfa_email_code_send/ }),
		);

		await waitFor(() => {
			expect(mockState.sendMfaEmailCode).toHaveBeenCalledTimes(1);
		});
		const codeInput = screen.getByLabelText(
			"mfa_email_code_label",
		) as HTMLInputElement;
		fireEvent.change(codeInput, {
			target: { value: "12ab34567890" },
		});
		expect(codeInput).toHaveValue("12345678");
		fireEvent.click(screen.getByRole("button", { name: /mfa_verify/ }));

		await waitFor(() => {
			expect(mockState.verifyMfaChallenge).toHaveBeenCalledWith({
				flow_token: "mfa-flow",
				method: "email_code",
				code: "12345678",
			});
		});
	});

	it("reports email MFA send failures without enabling verification", async () => {
		const error = new Error("mail unavailable");
		mockState.login.mockResolvedValueOnce({
			status: "mfa_required",
			flowToken: "mfa-flow",
			expiresIn: 300,
			methods: ["email_code"],
		});
		mockState.sendMfaEmailCode.mockRejectedValueOnce(error);

		render(<LoginPage />);

		fireEvent.change(await screen.findByLabelText("email_or_username"), {
			target: { value: "user@example.com" },
		});
		fireEvent.change(screen.getByLabelText("password"), {
			target: { value: "secret123" },
		});
		fireEvent.click(screen.getByRole("button", { name: "sign_in" }));

		await screen.findByText("mfa_required_title");
		fireEvent.click(
			await screen.findByRole("button", { name: /mfa_email_code_send/ }),
		);

		await waitFor(() => {
			expect(mockState.handleApiError).toHaveBeenCalledWith(error);
		});
		expect(mockState.toastSuccess).not.toHaveBeenCalledWith(
			"mfa_email_code_sent",
		);
		expect(await screen.findByLabelText("mfa_email_code_label")).toBeDisabled();
		expect(mockState.verifyMfaChallenge).not.toHaveBeenCalled();
	});

	it("clears email-code sending after another MFA command advances the generation", async () => {
		let resolveSend!: (value: {
			expires_in: number;
			resend_after: number;
		}) => void;
		mockState.forceEnableDisabledButtons = true;
		mockState.login.mockResolvedValueOnce({
			status: "mfa_required",
			flowToken: "mfa-flow",
			expiresIn: 300,
			methods: ["email_code"],
		});
		mockState.sendMfaEmailCode.mockImplementationOnce(
			() =>
				new Promise((resolve) => {
					resolveSend = resolve;
				}),
		);

		render(<LoginPage />);
		fireEvent.change(await screen.findByLabelText("email_or_username"), {
			target: { value: "user@example.com" },
		});
		fireEvent.change(screen.getByLabelText("password"), {
			target: { value: "secret123" },
		});
		fireEvent.click(screen.getByRole("button", { name: "sign_in" }));
		await screen.findByText("mfa_required_title");
		fireEvent.click(
			await screen.findByRole("button", { name: /mfa_email_code_send/ }),
		);
		await screen.findByText("mfa_email_code_sending");
		fireEvent.click(screen.getByRole("button", { name: /mfa_verify/ }));
		resolveSend({ expires_in: 600, resend_after: 60 });

		await waitFor(() => {
			expect(
				screen.queryByText("mfa_email_code_sending"),
			).not.toBeInTheDocument();
		});
	});

	it("rejects sending an expired email MFA challenge", async () => {
		vi.useFakeTimers({ shouldAdvanceTime: true });
		vi.setSystemTime(new Date("2026-05-24T08:00:00.000Z"));
		mockState.forceEnableDisabledButtons = true;
		mockState.login.mockResolvedValueOnce({
			status: "mfa_required",
			flowToken: "expired-email-flow",
			expiresIn: 300,
			methods: ["email_code"],
		});

		render(<LoginPage />);

		fireEvent.change(await screen.findByLabelText("email_or_username"), {
			target: { value: "user@example.com" },
		});
		fireEvent.change(screen.getByLabelText("password"), {
			target: { value: "secret123" },
		});
		fireEvent.click(screen.getByRole("button", { name: "sign_in" }));
		await screen.findByText("mfa_required_title");

		act(() => {
			vi.setSystemTime(new Date("2026-05-24T08:06:00.000Z"));
			vi.advanceTimersByTime(1000);
		});
		await screen.findByText("mfa_flow_expired");
		fireEvent.click(
			screen.getByRole("button", { name: /mfa_email_code_send/ }),
		);

		expect(mockState.sendMfaEmailCode).not.toHaveBeenCalled();
		expect(screen.getAllByText("mfa_flow_expired").length).toBeGreaterThan(0);
	});

	it("ignores email MFA resend clicks during cooldown", async () => {
		mockState.forceEnableDisabledButtons = true;
		mockState.login.mockResolvedValueOnce({
			status: "mfa_required",
			flowToken: "mfa-flow",
			expiresIn: 300,
			methods: ["email_code"],
		});

		render(<LoginPage />);

		fireEvent.change(await screen.findByLabelText("email_or_username"), {
			target: { value: "user@example.com" },
		});
		fireEvent.change(screen.getByLabelText("password"), {
			target: { value: "secret123" },
		});
		fireEvent.click(screen.getByRole("button", { name: "sign_in" }));

		await screen.findByText("mfa_required_title");
		fireEvent.click(
			await screen.findByRole("button", { name: /mfa_email_code_send/ }),
		);
		await waitFor(() => {
			expect(mockState.sendMfaEmailCode).toHaveBeenCalledTimes(1);
		});

		fireEvent.click(
			screen.getByRole("button", { name: /mfa_email_code_resend_in/ }),
		);
		expect(mockState.sendMfaEmailCode).toHaveBeenCalledTimes(1);
	});

	it("opens an email MFA challenge from redirect methods", async () => {
		mockState.location = {
			hash: "",
			pathname: "/login",
			search:
				"?mfa=required&flow=redirect-email-flow&expires_in=120&methods=email_code,unknown&return_path=%2Ffiles",
		};

		render(<LoginPage />);

		expect(await screen.findByText("mfa_required_title")).toBeInTheDocument();
		expect(await screen.findByLabelText("mfa_email_code_label")).toBeDisabled();
		fireEvent.click(
			await screen.findByRole("button", { name: /mfa_email_code_send/ }),
		);

		await waitFor(() => {
			expect(mockState.sendMfaEmailCode).toHaveBeenCalledWith({
				flow_token: "redirect-email-flow",
			});
		});
		expect(
			screen.queryByLabelText("mfa_totp_code_label"),
		).not.toBeInTheDocument();
	});

	it("opens an MFA challenge from the redirect query and verifies back to the requested return path", async () => {
		vi.useFakeTimers({ shouldAdvanceTime: true });
		vi.setSystemTime(new Date("2026-05-24T08:00:00.000Z"));
		mockState.location = {
			hash: "#top",
			pathname: "/login",
			search:
				"?mfa=required&flow=redirect-flow&expires_in=120&return_path=%2Fsettings%2Fsecurity",
		};

		render(<LoginPage />);

		expect(await screen.findByText("mfa_required_title")).toBeInTheDocument();
		expect(
			await screen.findByText("mfa_flow_remaining 120"),
		).toBeInTheDocument();
		expect(mockState.navigate).toHaveBeenCalledWith(
			{
				hash: "#top",
				pathname: "/login",
				search: "",
			},
			{ replace: true },
		);

		await screen.findByRole("button", { name: /mfa_verify/ });
		fireEvent.change(await screen.findByLabelText("mfa_totp_code_label"), {
			target: { value: "123456" },
		});
		fireEvent.click(screen.getByRole("button", { name: /mfa_verify/ }));

		await waitFor(() => {
			expect(mockState.verifyMfaChallenge).toHaveBeenCalledWith({
				code: "123456",
				flow_token: "redirect-flow",
				method: "totp",
			});
		});
		await waitFor(() => {
			expect(mockState.navigate).toHaveBeenCalledWith("/settings/security", {
				replace: true,
			});
		});
	});

	it("validates MFA challenge expiry and required code before verification", async () => {
		vi.useFakeTimers({ shouldAdvanceTime: true });
		vi.setSystemTime(new Date("2026-05-24T08:00:00.000Z"));
		mockState.login.mockResolvedValueOnce({
			status: "mfa_required",
			flowToken: "mfa-flow",
			expiresIn: 300,
			methods: ["totp"],
		});

		render(<LoginPage />);

		fireEvent.change(await screen.findByLabelText("email_or_username"), {
			target: { value: "user@example.com" },
		});
		fireEvent.change(screen.getByLabelText("password"), {
			target: { value: "secret123" },
		});
		fireEvent.click(screen.getByRole("button", { name: "sign_in" }));

		await screen.findByText("mfa_required_title");
		await screen.findByRole("button", { name: /mfa_verify/ });
		const mfaForm = screen
			.getByLabelText("mfa_totp_code_label")
			.closest("form");
		if (!mfaForm) {
			throw new Error("MFA form not found");
		}
		fireEvent.submit(mfaForm);
		expect(screen.getByText("mfa_code_required")).toBeInTheDocument();
		expect(mockState.verifyMfaChallenge).not.toHaveBeenCalled();

		fireEvent.change(await screen.findByLabelText("mfa_totp_code_label"), {
			target: { value: "123456" },
		});
		act(() => {
			vi.setSystemTime(new Date("2026-05-24T08:06:00.000Z"));
			vi.advanceTimersByTime(1000);
		});
		await screen.findByText("mfa_flow_expired");
		fireEvent.submit(mfaForm);

		expect(screen.getAllByText("mfa_flow_expired").length).toBeGreaterThan(0);
		expect(mockState.verifyMfaChallenge).not.toHaveBeenCalled();
	});

	it("reports MFA verification failures and allows returning to sign-in", async () => {
		const error = new Error("invalid mfa");
		mockState.login.mockResolvedValueOnce({
			status: "mfa_required",
			flowToken: "mfa-flow",
			expiresIn: 300,
			methods: [],
		});
		mockState.verifyMfaChallenge.mockRejectedValueOnce(error);

		render(<LoginPage />);

		fireEvent.change(await screen.findByLabelText("email_or_username"), {
			target: { value: "user@example.com" },
		});
		fireEvent.change(screen.getByLabelText("password"), {
			target: { value: "secret123" },
		});
		fireEvent.click(screen.getByRole("button", { name: "sign_in" }));

		await screen.findByText("mfa_required_title");
		await screen.findByRole("button", { name: /mfa_verify/ });
		fireEvent.change(await screen.findByLabelText("mfa_totp_code_label"), {
			target: { value: "123456" },
		});
		fireEvent.click(screen.getByRole("button", { name: /mfa_verify/ }));

		await waitFor(() => {
			expect(mockState.verifyMfaChallenge).toHaveBeenCalledWith({
				code: "123456",
				flow_token: "mfa-flow",
				method: "totp",
			});
		});
		expect(mockState.handleApiError).toHaveBeenCalledWith(error);
		expect(screen.getByText("mfa_required_title")).toBeInTheDocument();

		fireEvent.click(screen.getByRole("button", { name: /back_to_sign_in/ }));
		await waitFor(() => {
			expect(
				screen.getByRole("button", { name: "sign_in" }),
			).toBeInTheDocument();
		});
	});

	it("preserves caret position when editing login fields in the middle", async () => {
		render(<LoginPage />);

		const identifierInput = (await screen.findByLabelText(
			"email_or_username",
		)) as HTMLInputElement;
		fireEvent.change(identifierInput, {
			target: { value: "esap" },
		});
		identifierInput.focus();
		identifierInput.setSelectionRange(2, 2);
		fireEvent.change(identifierInput, {
			target: { selectionEnd: 3, selectionStart: 3, value: "esXap" },
		});

		await waitFor(() => {
			expect(identifierInput).toHaveValue("esXap");
			expect(identifierInput.selectionStart).toBe(3);
			expect(identifierInput.selectionEnd).toBe(3);
		});

		const passwordInput = screen.getByLabelText("password") as HTMLInputElement;
		fireEvent.change(passwordInput, {
			target: { value: "secret" },
		});
		passwordInput.focus();
		passwordInput.setSelectionRange(3, 3);
		fireEvent.change(passwordInput, {
			target: { selectionEnd: 4, selectionStart: 4, value: "secXret" },
		});

		await waitFor(() => {
			expect(passwordInput).toHaveValue("secXret");
			expect(passwordInput.selectionStart).toBe(4);
			expect(passwordInput.selectionEnd).toBe(4);
		});
	});

	it("shows the passkey fallback when WebAuthn is unavailable", async () => {
		render(<LoginPage />);

		const passkeyButton = await screen.findByRole("button", {
			name: /passkey_sign_in/,
		});
		expect(screen.getByLabelText("email_or_username")).toHaveAttribute(
			"autocomplete",
			"username webauthn",
		);
		expect(passkeyButton).toBeDisabled();
		expect(screen.getByText("passkey_unsupported")).toBeInTheDocument();
	});

	it("hides passkey login and WebAuthn autocomplete when the public policy disables it", async () => {
		mockState.webAuthnSupported = true;
		mockState.conditionalPasskeySupported = true;
		mockState.passkeyLoginEnabled = false;
		mockState.check.mockResolvedValueOnce({
			has_users: true,
			allow_user_registration: true,
			passkey_login_enabled: false,
		});

		render(<LoginPage />);

		await screen.findByRole("button", { name: "sign_in" });
		expect(screen.getByLabelText("email_or_username")).toHaveAttribute(
			"autocomplete",
			"username",
		);
		expect(
			screen.queryByRole("button", { name: /passkey_sign_in/ }),
		).not.toBeInTheDocument();
		expect(screen.queryByText("passkey_unsupported")).not.toBeInTheDocument();
		await waitFor(() => {
			expect(mockState.startPasskeyLogin).not.toHaveBeenCalled();
		});
	});

	it("uses the auth check response to stop conditional passkey login even when cached branding still allows it", async () => {
		mockState.webAuthnSupported = true;
		mockState.conditionalPasskeySupported = true;
		mockState.passkeyLoginEnabled = true;
		mockState.check.mockResolvedValueOnce({
			has_users: true,
			allow_user_registration: true,
			passkey_login_enabled: false,
		});

		render(<LoginPage />);

		await screen.findByRole("button", { name: "sign_in" });
		expect(screen.getByLabelText("email_or_username")).toHaveAttribute(
			"autocomplete",
			"username",
		);
		expect(
			screen.queryByRole("button", { name: /passkey_sign_in/ }),
		).not.toBeInTheDocument();
		await waitFor(() => {
			expect(mockState.startPasskeyLogin).not.toHaveBeenCalled();
		});
	});

	it("uses the auth check response to re-enable password login over stale cached branding", async () => {
		mockState.passwordLoginEnabled = false;
		mockState.check.mockResolvedValueOnce({
			has_users: true,
			allow_user_registration: true,
			passkey_login_enabled: false,
			password_login_enabled: true,
		});

		render(<LoginPage />);

		expect(
			await screen.findByRole("button", { name: "sign_in" }),
		).toBeInTheDocument();
		expect(screen.getByLabelText("password")).toBeInTheDocument();
	});

	it("defaults a missing cached password policy to enabled when auth check fails", async () => {
		mockState.passwordLoginEnabled = undefined as never;
		mockState.check.mockRejectedValueOnce(new Error("offline"));

		render(<LoginPage />);

		expect(await screen.findByLabelText("password")).toBeInTheDocument();
		expect(
			screen.getByRole("button", { name: "forgot_password" }),
		).toBeInTheDocument();
	});

	it("ignores a bootstrap response after the component is unmounted", async () => {
		let resolveCheck!: (value: unknown) => void;
		mockState.setSystemSetupState.mockImplementationOnce(() => {
			throw new Error("stale setup state update");
		});
		mockState.check.mockImplementationOnce(
			() =>
				new Promise((resolve) => {
					resolveCheck = resolve;
				}),
		);

		const view = render(<LoginPage />);
		await waitFor(() => expect(mockState.check).toHaveBeenCalledWith());
		view.unmount();
		resolveCheck({
			allow_user_registration: true,
			has_users: true,
			passkey_login_enabled: true,
			password_login_enabled: true,
			setup_state: "ready",
		});
		await Promise.resolve();
		await Promise.resolve();
	});

	it("clears bootstrap checking after a callback error", async () => {
		const error = new Error("setup state update failed");
		mockState.setSystemSetupState.mockImplementationOnce(() => {
			throw error;
		});

		render(<LoginPage />);

		await waitFor(() => {
			expect(mockState.loggerWarn).toHaveBeenCalledWith(
				"failed to load auth bootstrap",
				error,
			);
		});
		expect(
			await screen.findByRole("button", { name: "sign_in" }),
		).toBeInTheDocument();
	});

	it("ignores a bootstrap rejection after the component is unmounted", async () => {
		mockState.check.mockImplementationOnce(() => {
			throw new Error("stale bootstrap rejection");
		});

		const view = render(<LoginPage />);
		view.unmount();
		await Promise.resolve();
		await Promise.resolve();
		expect(mockState.loggerWarn).not.toHaveBeenCalledWith(
			"failed to load auth bootstrap",
			expect.anything(),
		);
	});

	it("reports password validation failures before calling login", async () => {
		render(<LoginPage />);
		fireEvent.change(await screen.findByLabelText("email_or_username"), {
			target: { value: "user@example.com" },
		});
		fireEvent.change(screen.getByLabelText("password"), {
			target: { value: "" },
		});
		const form = screen.getByLabelText("password").closest("form");
		if (!form) throw new Error("login form not found");
		fireEvent.submit(form);

		expect(await screen.findByText("password-required")).toBeInTheDocument();
		expect(mockState.login).not.toHaveBeenCalled();
	});

	it("handles empty validation issue lists across recovery forms", async () => {
		mockState.forceEnableDisabledButtons = true;
		mockState.validationIssuesEmpty = true;

		const activationView = render(<LoginPage />);
		fireEvent.click(
			await screen.findByRole("button", { name: "resend_activation" }),
		);
		await screen.findByText("activation_resend_hint");
		fireEvent.change(screen.getByLabelText("email"), {
			target: { value: "invalid" },
		});
		fireEvent.click(screen.getByRole("button", { name: /resend_activation/ }));
		activationView.unmount();

		const passwordResetView = render(<LoginPage />);
		fireEvent.click(
			await screen.findByRole("button", { name: "forgot_password" }),
		);
		fireEvent.change(await screen.findByLabelText("email"), {
			target: { value: "invalid" },
		});
		fireEvent.click(
			screen.getByRole("button", { name: /send_password_reset/ }),
		);
		passwordResetView.unmount();

		mockState.location.search =
			"?external_auth=email_required&pending=flow-token";
		const externalView = render(<LoginPage />);
		fireEvent.change(await screen.findByLabelText("email"), {
			target: { value: "invalid" },
		});
		fireEvent.click(
			screen.getByRole("button", {
				name: /external_auth_email_verification_send/,
			}),
		);
		externalView.unmount();
	});

	it("does not flash cached-disabled password controls while auth check is pending", async () => {
		mockState.passwordLoginEnabled = false;
		mockState.check.mockImplementationOnce(() => new Promise(() => undefined));

		const view = render(<LoginPage />);

		expect(
			await screen.findByLabelText("email_or_username"),
		).toBeInTheDocument();
		expect(screen.queryByLabelText("password")).not.toBeInTheDocument();
		expect(
			screen.queryByRole("button", { name: "sign_in" }),
		).not.toBeInTheDocument();
		view.unmount();
	});

	it("disables password sign-in and hides local password recovery entry points", async () => {
		mockState.webAuthnSupported = true;
		mockState.listExternalAuthProviders.mockResolvedValue([
			{
				display_name: "Example IDP",
				icon_url: null,
				key: "example",
				kind: "oidc",
			},
		]);
		mockState.check.mockResolvedValueOnce({
			has_users: true,
			allow_user_registration: true,
			passkey_login_enabled: true,
			password_login_enabled: false,
		});

		render(<LoginPage />);

		await screen.findByRole("button", { name: /passkey_sign_in/ });
		expect(screen.queryByLabelText("password")).not.toBeInTheDocument();
		expect(
			screen.queryByRole("button", { name: "sign_in" }),
		).not.toBeInTheDocument();
		expect(
			screen.queryByRole("button", { name: "forgot_password" }),
		).not.toBeInTheDocument();
		expect(
			screen.queryByRole("button", { name: "resend_activation" }),
		).not.toBeInTheDocument();
		expect(
			await screen.findByRole("button", { name: /Example IDP/ }),
		).toBeInTheDocument();
		expect(await screen.findByText("choose_login_method")).toBeInTheDocument();

		const form = screen.getByLabelText("email_or_username").closest("form");
		if (!form) throw new Error("login form not found");
		fireEvent.submit(form);
		expect(mockState.login).not.toHaveBeenCalled();

		expect(
			screen.queryByRole("button", { name: "sign_up" }),
		).not.toBeInTheDocument();
	});

	it("shows an explicit state when every login method is disabled or unavailable", async () => {
		mockState.check.mockResolvedValueOnce({
			has_users: true,
			allow_user_registration: true,
			passkey_login_enabled: false,
			password_login_enabled: false,
		});

		render(<LoginPage />);

		const unavailableMethodsMessage = await screen.findByText(
			"no_login_methods_available",
		);
		expect(unavailableMethodsMessage).toHaveAttribute("role", "status");
		expect(screen.queryByLabelText("password")).not.toBeInTheDocument();
		expect(
			screen.queryByRole("button", { name: "sign_in" }),
		).not.toBeInTheDocument();
		expect(
			screen.queryByRole("button", { name: /passkey_sign_in/ }),
		).not.toBeInTheDocument();
	});

	it("renders external auth email verification without password-link UI", async () => {
		mockState.location = {
			hash: "",
			pathname: "/login",
			search: "?external_auth=email_required&pending=flow-token",
		};

		render(<LoginPage />);

		expect(await screen.findByLabelText("email")).toBeInTheDocument();
		expect(
			screen.queryByRole("button", {
				name: /external_auth_password_link_submit/,
			}),
		).not.toBeInTheDocument();
	});

	it("handles passkey support detection failures and blocked explicit passkey requests", async () => {
		const detectionError = new Error("conditional detection failed");
		mockState.conditionalPasskeyError = detectionError;
		mockState.forceEnableDisabledButtons = true;

		render(<LoginPage />);

		await screen.findByRole("button", { name: /passkey_sign_in/ });
		await waitFor(() => {
			expect(mockState.loggerWarn).toHaveBeenCalledWith(
				"conditional passkey support detection failed",
				detectionError,
			);
		});

		fireEvent.click(screen.getByRole("button", { name: /passkey_sign_in/ }));

		await waitFor(() => {
			expect(mockState.toastError).toHaveBeenCalledWith("passkey_unsupported");
		});
		expect(mockState.startPasskeyLogin).not.toHaveBeenCalled();
	});

	it("signs users in with a supported passkey without an identifier", async () => {
		mockState.webAuthnSupported = true;

		render(<LoginPage />);

		fireEvent.click(
			await screen.findByRole("button", { name: /passkey_sign_in/ }),
		);

		await waitFor(() => {
			expect(mockState.startPasskeyLogin).toHaveBeenCalledWith();
		});
		await waitFor(() => {
			expect(mockState.getPasskeyCredential).toHaveBeenCalledWith({
				publicKey: { challenge: "AQID" },
			});
			expect(mockState.finishPasskeyLogin).toHaveBeenCalledWith("flow-1", {
				id: "credential-1",
			});
			expect(mockState.syncSession).toHaveBeenCalledWith(900);
			expect(mockState.refreshUser).toHaveBeenCalledTimes(1);
			expect(mockState.toastSuccess).toHaveBeenCalledWith("login_success");
		});
		await waitFor(() => {
			expect(mockState.navigate).toHaveBeenCalledWith("/", { replace: true });
		});
	});

	it("routes passkey logins requiring a password change to the forced change screen", async () => {
		mockState.webAuthnSupported = true;
		mockState.finishPasskeyLogin.mockResolvedValueOnce({
			status: "password_change_required",
			expiresIn: 900,
		});

		render(<LoginPage />);

		fireEvent.click(
			await screen.findByRole("button", { name: /passkey_sign_in/ }),
		);

		await waitFor(() => {
			expect(mockState.finishPasskeyLogin).toHaveBeenCalledWith("flow-1", {
				id: "credential-1",
			});
		});
		await waitFor(() => {
			expect(mockState.navigate).toHaveBeenCalledWith(
				"/force-password-change",
				{ replace: true },
			);
		});
		expect(mockState.syncSession).toHaveBeenCalledWith(900);
		expect(mockState.refreshUser).toHaveBeenCalledTimes(1);
		expect(mockState.toastSuccess).not.toHaveBeenCalledWith("login_success");
	});

	it("signs in with the selected passkey regardless of the typed identifier", async () => {
		mockState.webAuthnSupported = true;

		render(<LoginPage />);

		fireEvent.change(await screen.findByLabelText("email_or_username"), {
			target: { value: "  user@example.com  " },
		});
		fireEvent.click(screen.getByRole("button", { name: /passkey_sign_in/ }));

		await waitFor(() => {
			expect(mockState.startPasskeyLogin).toHaveBeenCalledWith();
			expect(mockState.finishPasskeyLogin).toHaveBeenCalledWith("flow-1", {
				id: "credential-1",
			});
			expect(mockState.navigate).toHaveBeenCalledWith("/", { replace: true });
		});
	});

	it("starts conditional passkey login from the username field", async () => {
		mockState.webAuthnSupported = true;
		mockState.conditionalPasskeySupported = true;

		render(<LoginPage />);

		const identifierInput = await screen.findByLabelText("email_or_username");
		await waitFor(() => {
			expect(identifierInput).toHaveAttribute(
				"autocomplete",
				"username webauthn",
			);
		});

		await waitFor(() => {
			expect(mockState.startPasskeyLogin).toHaveBeenCalledWith({
				conditional: true,
			});
		});
		await waitFor(() => {
			expect(mockState.getPasskeyCredential).toHaveBeenCalledWith(
				{ publicKey: { challenge: "AQID" } },
				"conditional",
				expect.any(AbortSignal),
			);
		});
		await waitFor(() => {
			expect(mockState.finishPasskeyLogin).toHaveBeenCalledWith("flow-1", {
				id: "credential-1",
			});
		});
		expect(mockState.syncSession).toHaveBeenCalledWith(900);
		expect(mockState.refreshUser).toHaveBeenCalledTimes(1);
		expect(mockState.toastSuccess).toHaveBeenCalledWith("login_success");
		await waitFor(() => {
			expect(mockState.navigate).toHaveBeenCalledWith("/", { replace: true });
		});
	});

	it("aborts conditional passkey login before starting explicit passkey login", async () => {
		mockState.webAuthnSupported = true;
		mockState.conditionalPasskeySupported = true;
		let conditionalSignal: AbortSignal | undefined;
		mockState.getPasskeyCredential.mockImplementation(
			(
				_options: unknown,
				mediation?: CredentialMediationRequirement,
				signal?: AbortSignal,
			) => {
				if (mediation === "conditional") {
					conditionalSignal = signal;
					return new Promise(() => undefined);
				}
				return Promise.resolve({ id: "credential-1" });
			},
		);

		render(<LoginPage />);

		const passkeyButton = await screen.findByRole("button", {
			name: /passkey_sign_in/,
		});
		await waitFor(() => {
			expect(conditionalSignal).toBeDefined();
		});

		fireEvent.click(passkeyButton);

		await waitFor(() => {
			expect(conditionalSignal?.aborted).toBe(true);
		});
		await waitFor(() => {
			expect(mockState.getPasskeyCredential).toHaveBeenCalledWith({
				publicKey: { challenge: "AQID" },
			});
		});
		expect(mockState.finishPasskeyLogin).toHaveBeenCalledWith("flow-1", {
			id: "credential-1",
		});
		expect(mockState.toastSuccess).toHaveBeenCalledWith("login_success");
	});

	it("ignores a conditional passkey result after the request has been aborted", async () => {
		mockState.webAuthnSupported = true;
		mockState.conditionalPasskeySupported = true;
		let conditionalSignal: AbortSignal | undefined;
		let resolveConditionalCredential:
			| ((credential: { id: string }) => void)
			| undefined;
		const conditionalCredentialPromise = new Promise<{ id: string }>(
			(resolve) => {
				resolveConditionalCredential = resolve;
			},
		);
		mockState.getPasskeyCredential.mockImplementation(
			(
				_options: unknown,
				mediation?: CredentialMediationRequirement,
				signal?: AbortSignal,
			) => {
				if (mediation === "conditional") {
					conditionalSignal = signal;
					return conditionalCredentialPromise;
				}
				return Promise.resolve({ id: "credential-1" });
			},
		);

		const view = render(<LoginPage />);

		await waitFor(() => {
			expect(conditionalSignal).toBeDefined();
		});
		view.unmount();
		await act(async () => {
			resolveConditionalCredential?.({ id: "late-credential" });
			await conditionalCredentialPromise;
		});

		expect(mockState.finishPasskeyLogin).not.toHaveBeenCalled();
		expect(mockState.navigate).not.toHaveBeenCalled();
	});

	it("shows explicit passkey login errors for unsupported, cancelled, and API failures", async () => {
		mockState.webAuthnSupported = true;

		render(<LoginPage />);

		await screen.findByRole("button", { name: /passkey_sign_in/ });
		mockState.getPasskeyCredential.mockRejectedValueOnce(
			new MockWebAuthnUnsupportedError(),
		);
		fireEvent.click(screen.getByRole("button", { name: /passkey_sign_in/ }));

		await waitFor(() =>
			expect(mockState.toastError).toHaveBeenCalledWith("passkey_unsupported"),
		);

		mockState.getPasskeyCredential.mockRejectedValueOnce(
			new MockWebAuthnCancelledError(),
		);
		fireEvent.click(screen.getByRole("button", { name: /passkey_sign_in/ }));

		await waitFor(() =>
			expect(mockState.toastError).toHaveBeenCalledWith("passkey_cancelled"),
		);

		const error = new Error("passkey login failed");
		mockState.getPasskeyCredential.mockRejectedValueOnce(error);
		fireEvent.click(screen.getByRole("button", { name: /passkey_sign_in/ }));

		await waitFor(() =>
			expect(mockState.handleApiError).toHaveBeenCalledWith(error),
		);
	});

	it("ignores cancelled conditional passkey login and reports API failures", async () => {
		mockState.webAuthnSupported = true;
		mockState.conditionalPasskeySupported = true;
		mockState.getPasskeyCredential.mockRejectedValueOnce(
			new MockWebAuthnCancelledError(),
		);

		const firstView = render(<LoginPage />);

		await waitFor(() => {
			expect(mockState.getPasskeyCredential).toHaveBeenCalledWith(
				{ publicKey: { challenge: "AQID" } },
				"conditional",
				expect.any(AbortSignal),
			);
		});
		await waitFor(() => {
			expect(mockState.handleApiError).not.toHaveBeenCalled();
		});
		firstView.unmount();

		const error = new Error("conditional start failed");
		mockState.getPasskeyCredential.mockReset();
		mockState.startPasskeyLogin.mockRejectedValueOnce(error);

		render(<LoginPage />);

		await waitFor(() =>
			expect(mockState.handleApiError).toHaveBeenCalledWith(error),
		);
	});

	it("shows a query toast passed from the verification redirect", async () => {
		mockState.location = {
			hash: "",
			pathname: "/login",
			search: "?contact_verification=email-changed&email=changed%40example.com",
		};

		render(<LoginPage />);

		await waitFor(() =>
			expect(mockState.toastSuccess).toHaveBeenCalledWith(
				"verify_contact_email_changed_login_hint",
				{
					id: "contact-verification-email-changed-login:changed@example.com",
				},
			),
		);
		expect(mockState.navigate).toHaveBeenCalledWith(
			{
				hash: "",
				pathname: "/login",
				search: "",
			},
			{ replace: true },
		);
	});

	it("shows an error toast for expired verification redirects", async () => {
		mockState.location = {
			hash: "",
			pathname: "/login",
			search: "?contact_verification=expired",
		};

		render(<LoginPage />);

		await waitFor(() =>
			expect(mockState.toastError).toHaveBeenCalledWith(
				"verify_contact_expired_title",
				{
					description: "verify_contact_expired_desc",
					id: "contact-verification-expired-login",
				},
			),
		);
		expect(mockState.navigate).toHaveBeenCalledWith(
			{
				hash: "",
				pathname: "/login",
				search: "",
			},
			{ replace: true },
		);
	});

	it("shows query toasts for invalid, missing, and activated verification redirects", async () => {
		const cases = [
			{
				id: "contact-verification-invalid-login",
				search: "?contact_verification=invalid",
				title: "verify_contact_invalid_title",
				description: "verify_contact_invalid_desc",
			},
			{
				id: "contact-verification-missing-login",
				search: "?contact_verification=missing",
				title: "verify_contact_missing_token_title",
				description: "verify_contact_missing_token_desc",
			},
		];

		for (const item of cases) {
			mockState.location = {
				hash: "",
				pathname: "/login",
				search: item.search,
			};
			mockState.navigate.mockReset();
			mockState.toastError.mockReset();

			const view = render(<LoginPage />);

			await waitFor(() =>
				expect(mockState.toastError).toHaveBeenCalledWith(item.title, {
					description: item.description,
					id: item.id,
				}),
			);
			expect(mockState.navigate).toHaveBeenCalledWith(
				{
					hash: "",
					pathname: "/login",
					search: "",
				},
				{ replace: true },
			);
			view.unmount();
		}

		mockState.location = {
			hash: "",
			pathname: "/login",
			search: "?contact_verification=register-activated",
		};
		mockState.navigate.mockReset();
		mockState.toastSuccess.mockReset();

		render(<LoginPage />);

		await waitFor(() =>
			expect(mockState.toastSuccess).toHaveBeenCalledWith(
				"activation_confirmed",
				{
					id: "contact-verification-register-activated-login",
				},
			),
		);
	});

	it("shows a success toast for password reset redirects", async () => {
		mockState.location = {
			hash: "",
			pathname: "/login",
			search: "?password_reset=success",
		};

		render(<LoginPage />);

		await waitFor(() =>
			expect(mockState.toastSuccess).toHaveBeenCalledWith(
				"password_reset_success_login",
				{
					id: "password-reset-success-login",
				},
			),
		);
		expect(mockState.navigate).toHaveBeenCalledWith(
			{
				hash: "",
				pathname: "/login",
				search: "",
			},
			{ replace: true },
		);
	});

	it("shows an external auth error toast and clears the redirect query", async () => {
		mockState.location = {
			hash: "",
			pathname: "/login",
			search: "?external_auth=error&code=2003&return_path=%2Ffiles",
		};

		render(<LoginPage />);

		await waitFor(() =>
			expect(mockState.toastError).toHaveBeenCalledWith(
				"external_auth_login_failed",
				{
					description: "external_auth_login_failed_desc",
					id: "external-auth-login-error",
				},
			),
		);
		expect(mockState.navigate).toHaveBeenCalledWith(
			{
				hash: "",
				pathname: "/login",
				search: "",
			},
			{ replace: true },
		);
	});

	it("opens the external auth recovery panel from an email-required redirect", async () => {
		mockState.location = {
			hash: "",
			pathname: "/login",
			search:
				"?external_auth=email_required&pending=flow-token&return_path=%2Fsettings%2Fsecurity",
		};

		render(<LoginPage />);

		expect(
			await screen.findByRole("heading", {
				name: "external_auth_email_verification_title",
			}),
		).toBeInTheDocument();
		expect(await screen.findByLabelText("email")).toBeInTheDocument();
		expect(mockState.navigate).toHaveBeenCalledWith(
			{
				hash: "",
				pathname: "/login",
				search: "",
			},
			{ replace: true },
		);
	});

	it("sends external auth email verification and shows the sent state", async () => {
		mockState.location = {
			hash: "",
			pathname: "/login",
			search: "?external_auth=email_required&pending=flow-token",
		};

		render(<LoginPage />);

		const emailInput = await waitFor(() => {
			const input = document.querySelector<HTMLInputElement>(
				"#external-auth-recovery-email",
			);
			if (!input) throw new Error("email recovery field not ready");
			return input;
		});
		fireEvent.change(emailInput, {
			target: { value: "verify@example.com" },
		});
		fireEvent.click(
			screen.getByRole("button", {
				name: /external_auth_email_verification_send/,
			}),
		);

		await waitFor(() => {
			expect(mockState.startExternalAuthEmailVerification).toHaveBeenCalledWith(
				{
					email: "verify@example.com",
					pending: "flow-token",
				},
			);
		});
		expect(mockState.toastSuccess).toHaveBeenCalledWith(
			"external_auth_email_verification_sent_toast",
		);
		expect(
			await screen.findByText("external_auth_email_verification_sent_title"),
		).toBeInTheDocument();
		expect(screen.getByText("email: verify@example.com")).toBeInTheDocument();
	});

	it("validates and reports external auth email verification failures", async () => {
		const error = new Error("email verification failed");
		mockState.startExternalAuthEmailVerification.mockRejectedValueOnce(error);
		mockState.location = {
			hash: "",
			pathname: "/login",
			search: "?external_auth=email_required&pending=flow-token",
		};

		render(<LoginPage />);

		const emailInput = await waitFor(() => {
			const input = document.querySelector<HTMLInputElement>(
				"#external-auth-recovery-email",
			);
			if (!input) throw new Error("email recovery field not ready");
			return input;
		});
		fireEvent.change(emailInput, {
			target: { value: "bad" },
		});
		fireEvent.click(
			screen.getByRole("button", {
				name: /external_auth_email_verification_send/,
			}),
		);

		expect(screen.getByText("invalid-email")).toBeInTheDocument();
		expect(mockState.startExternalAuthEmailVerification).not.toHaveBeenCalled();

		fireEvent.change(emailInput, {
			target: { value: "verify@example.com" },
		});
		fireEvent.click(
			screen.getByRole("button", {
				name: /external_auth_email_verification_send/,
			}),
		);

		await waitFor(() => {
			expect(mockState.handleApiError).toHaveBeenCalledWith(error);
		});
	});

	it("closes external auth recovery and returns to the sign-in form", async () => {
		mockState.location = {
			hash: "",
			pathname: "/login",
			search: "?external_auth=email_required&pending=flow-token",
		};

		render(<LoginPage />);

		fireEvent.click(
			await screen.findByRole("button", { name: /back_to_sign_in/ }),
		);

		await waitFor(() => {
			expect(
				screen.getByRole("button", { name: "sign_in" }),
			).toBeInTheDocument();
		});
	});

	it("shows external auth recovery redirect error toasts", async () => {
		const cases = [
			{
				description: "external_auth_email_verification_missing_token_desc",
				id: "external-auth-recovery-missing",
				search: "?external_auth=email_verification_missing",
				title: "external_auth_email_verification_missing_token_title",
			},
			{
				description: "external_auth_email_verification_invalid_desc",
				id: "external-auth-recovery-invalid",
				search: "?external_auth=email_verification_invalid",
				title: "external_auth_email_verification_invalid_title",
			},
			{
				description: "external_auth_email_verification_expired_desc",
				id: "external-auth-recovery-expired",
				search: "?external_auth=email_verification_expired",
				title: "external_auth_email_verification_expired_title",
			},
		];

		for (const item of cases) {
			mockState.location = {
				hash: "",
				pathname: "/login",
				search: item.search,
			};
			mockState.navigate.mockReset();
			mockState.toastError.mockReset();

			const view = render(<LoginPage />);

			await waitFor(() => {
				expect(mockState.toastError).toHaveBeenCalledWith(item.title, {
					description: item.description,
					id: item.id,
				});
			});
			expect(mockState.navigate).toHaveBeenCalledWith(
				{ hash: "", pathname: "/login", search: "" },
				{ replace: true },
			);
			view.unmount();
		}
	});

	it("starts external auth login with the provider kind and key", async () => {
		const provider = {
			display_name: "Example IDP",
			icon_url: "/static/external-auth/example.svg",
			key: "example",
			kind: "oidc",
		};
		mockState.listExternalAuthProviders.mockResolvedValue([provider]);

		render(<LoginPage />);

		const externalAuthButton = await screen.findByRole("button", {
			name: /Example IDP/,
		});
		expect(externalAuthButton.querySelector("img")).toHaveAttribute(
			"src",
			"/static/external-auth/example.svg",
		);
		fireEvent.click(externalAuthButton);

		await waitFor(() =>
			expect(mockState.startExternalAuthLogin).toHaveBeenCalledWith(provider, {
				return_path: "/?external_auth=success",
			}),
		);
		expect(mockState.locationAssign).toHaveBeenCalledWith(
			"https://idp.example.com/authorize",
		);
	});

	it("returns external auth to storage setup while initialization is incomplete", async () => {
		const provider = {
			display_name: "Example IDP",
			icon_url: null,
			key: "example",
			kind: "oidc",
		};
		mockState.check.mockResolvedValue({
			setup_state: "needs_storage",
			has_users: true,
			allow_user_registration: true,
			passkey_login_enabled: true,
		});
		mockState.listExternalAuthProviders.mockResolvedValue([provider]);

		render(<LoginPage />);

		fireEvent.click(await screen.findByRole("button", { name: /Example IDP/ }));

		await waitFor(() =>
			expect(mockState.startExternalAuthLogin).toHaveBeenCalledWith(provider, {
				return_path: "/setup/storage?external_auth=success",
			}),
		);
		expect(mockState.locationAssign).toHaveBeenCalledWith(
			"https://idp.example.com/authorize",
		);
	});

	it("reports external auth provider loading and login start failures", async () => {
		const loadError = new Error("providers failed");
		mockState.listExternalAuthProviders.mockRejectedValueOnce(loadError);

		const firstView = render(<LoginPage />);

		await waitFor(() => {
			expect(mockState.loggerWarn).toHaveBeenCalledWith(
				"failed to load external auth providers",
				loadError,
			);
		});
		firstView.unmount();

		const provider = {
			display_name: "Example IDP",
			icon_url: null,
			key: "example",
			kind: "oidc",
		};
		const startError = new Error("start failed");
		mockState.listExternalAuthProviders.mockResolvedValueOnce([provider]);
		mockState.startExternalAuthLogin.mockRejectedValueOnce(startError);

		render(<LoginPage />);

		fireEvent.click(await screen.findByRole("button", { name: /Example IDP/ }));

		await waitFor(() => {
			expect(mockState.handleApiError).toHaveBeenCalledWith(startError);
		});
		expect(mockState.locationAssign).not.toHaveBeenCalled();
	});

	it("matches both brand wordmarks to the active theme", () => {
		render(<LoginPage />);

		const [desktopLogo, mobileLogo] = screen.getAllByRole("img", {
			name: "AsterDrive",
		});

		expect(desktopLogo).toHaveAttribute(
			"src",
			"/static/asterdrive/asterdrive-dark.svg",
		);
		expect(mobileLogo).toHaveAttribute(
			"src",
			"/static/asterdrive/asterdrive-dark.svg",
		);
	});

	it("commits setup and logs in without a second public auth check", async () => {
		mockState.check.mockReset();
		mockState.check
			.mockResolvedValueOnce({
				setup_state: "needs_admin",
				has_users: false,
				allow_user_registration: true,
				passkey_login_enabled: true,
			})
			.mockRejectedValueOnce(new Error("transient setup-state failure"));

		render(<LoginPage />);

		fireEvent.change(screen.getByLabelText("email_or_username"), {
			target: { value: "admin@example.com" },
		});

		expect(await screen.findByLabelText("username")).toBeInTheDocument();
		expect(
			screen.getByRole("button", { name: "create_admin" }),
		).toBeInTheDocument();

		fireEvent.change(screen.getByLabelText("username"), {
			target: { value: "adminuser" },
		});
		fireEvent.change(screen.getByLabelText("password"), {
			target: { value: "secret123" },
		});
		fireEvent.click(screen.getByRole("button", { name: "create_admin" }));

		await waitFor(() => {
			expect(mockState.setup).toHaveBeenCalledWith(
				"adminuser",
				"admin@example.com",
				"secret123",
			);
		});
		expect(mockState.toastSuccess).toHaveBeenCalledWith("setup_admin_created");
		expect(mockState.invalidateSystemSetupState).toHaveBeenCalledTimes(1);
		expect(mockState.check).toHaveBeenCalledTimes(1);
		expect(mockState.login).toHaveBeenCalledWith(
			"admin@example.com",
			"secret123",
		);
		await waitFor(() => {
			expect(mockState.navigate).toHaveBeenCalledWith("/", { replace: true });
		});
	});

	it("keeps the committed administrator in a recoverable login state", async () => {
		const loginError = new Error("temporary login failure");
		mockState.check.mockResolvedValueOnce({
			setup_state: "needs_admin",
			has_users: false,
			allow_user_registration: true,
			passkey_login_enabled: true,
		});
		mockState.login.mockRejectedValueOnce(loginError);

		render(<LoginPage />);
		fireEvent.change(await screen.findByLabelText("email_or_username"), {
			target: { value: "cluster-admin@example.com" },
		});
		fireEvent.change(await screen.findByLabelText("username"), {
			target: { value: "clusteradmin" },
		});
		fireEvent.change(screen.getByLabelText("password"), {
			target: { value: "secret123" },
		});
		fireEvent.click(screen.getByRole("button", { name: "create_admin" }));

		await waitFor(() => {
			expect(mockState.handleApiError).toHaveBeenCalledWith(loginError);
		});
		expect(mockState.setup).toHaveBeenCalledTimes(1);
		expect(mockState.check).toHaveBeenCalledTimes(1);
		expect(mockState.invalidateSystemSetupState).toHaveBeenCalledTimes(1);
		expect(
			await screen.findByRole("button", { name: "sign_in" }),
		).toBeVisible();
		expect(await screen.findByLabelText("email_or_username")).toHaveValue(
			"cluster-admin@example.com",
		);
		expect(await screen.findByLabelText("password")).toHaveValue("secret123");

		fireEvent.click(screen.getByRole("button", { name: "sign_in" }));
		await waitFor(() => {
			expect(mockState.login).toHaveBeenCalledTimes(2);
		});
		expect(mockState.setup).toHaveBeenCalledTimes(1);
		await waitFor(() => {
			expect(mockState.navigate).toHaveBeenCalledWith("/", { replace: true });
		});
	});

	it("keeps setup available without attempting a disabled password login", async () => {
		mockState.check.mockResolvedValueOnce({
			setup_state: "needs_admin",
			has_users: false,
			allow_user_registration: true,
			passkey_login_enabled: false,
			password_login_enabled: false,
		});

		render(<LoginPage />);
		fireEvent.change(await screen.findByLabelText("email_or_username"), {
			target: { value: "passwordless-admin@example.com" },
		});
		fireEvent.change(await screen.findByLabelText("username"), {
			target: { value: "passwordless" },
		});
		fireEvent.change(screen.getByLabelText("password"), {
			target: { value: "secret123" },
		});
		fireEvent.click(screen.getByRole("button", { name: "create_admin" }));

		await waitFor(() => {
			expect(mockState.setup).toHaveBeenCalledWith(
				"passwordless",
				"passwordless-admin@example.com",
				"secret123",
			);
		});
		expect(mockState.login).not.toHaveBeenCalled();
		expect(mockState.invalidateSystemSetupState).toHaveBeenCalledTimes(1);
		expect(await screen.findByText("choose_login_method")).toBeInTheDocument();
		expect(
			await screen.findByText("no_login_methods_available"),
		).toHaveAttribute("role", "status");
		expect(screen.queryByLabelText("password")).not.toBeInTheDocument();
		expect(
			screen.queryByRole("button", { name: "sign_in" }),
		).not.toBeInTheDocument();
	});

	it("validates the setup password even when password login is disabled", async () => {
		mockState.check.mockResolvedValueOnce({
			setup_state: "needs_admin",
			has_users: false,
			allow_user_registration: true,
			passkey_login_enabled: false,
			password_login_enabled: false,
		});

		render(<LoginPage />);
		fireEvent.change(await screen.findByLabelText("email_or_username"), {
			target: { value: "passwordless-admin@example.com" },
		});
		fireEvent.change(await screen.findByLabelText("username"), {
			target: { value: "passwordless" },
		});
		fireEvent.change(screen.getByLabelText("password"), {
			target: { value: "" },
		});
		const form = screen.getByLabelText("password").closest("form");
		if (!form) throw new Error("setup form not found");
		fireEvent.submit(form);

		expect(await screen.findByText("invalid-password")).toBeInTheDocument();
		expect(mockState.setup).not.toHaveBeenCalled();
	});

	it("routes an existing bootstrap administrator to storage setup after login", async () => {
		mockState.check.mockResolvedValueOnce({
			setup_state: "needs_storage",
			has_users: true,
			allow_user_registration: true,
			passkey_login_enabled: true,
		});

		render(<LoginPage />);

		expect(
			await screen.findByText("storage_setup_login_title"),
		).toBeInTheDocument();
		expect(screen.getByText("storage_setup_login_desc")).toBeInTheDocument();
		fireEvent.change(screen.getByLabelText("email_or_username"), {
			target: { value: "cluster-admin@example.com" },
		});
		fireEvent.change(screen.getByLabelText("password"), {
			target: { value: "secret123" },
		});
		fireEvent.click(screen.getByRole("button", { name: "sign_in" }));

		await waitFor(() => {
			expect(mockState.navigate).toHaveBeenCalledWith("/setup/storage", {
				replace: true,
			});
		});
		expect(mockState.setSystemSetupState).toHaveBeenCalledWith("needs_storage");
	});

	it("uses a username placeholder for the first setup identifier field", async () => {
		mockState.check.mockResolvedValueOnce({
			setup_state: "needs_admin",
			has_users: false,
			allow_user_registration: true,
			passkey_login_enabled: true,
		});

		render(<LoginPage />);

		const usernameInput = await screen.findByLabelText("username");
		expect(usernameInput).toHaveAttribute("placeholder", "choose_username");
		expect(usernameInput).not.toHaveAttribute("placeholder", "you@example.com");
	});

	it("shows an activation waiting state after register instead of logging in", async () => {
		mockState.check.mockResolvedValueOnce({
			has_users: true,
			allow_user_registration: true,
			passkey_login_enabled: true,
		});

		render(<LoginPage />);

		fireEvent.click(await screen.findByRole("button", { name: "sign_up" }));
		fireEvent.change(screen.getByLabelText("email_or_username"), {
			target: { value: "new@example.com" },
		});

		fireEvent.change(await screen.findByLabelText("username"), {
			target: { value: "newuser" },
		});
		fireEvent.change(screen.getByLabelText("password"), {
			target: { value: "secret123" },
		});
		fireEvent.click(screen.getByRole("button", { name: "sign_up" }));

		await waitFor(() => {
			expect(mockState.register).toHaveBeenCalledWith(
				"newuser",
				"new@example.com",
				"secret123",
			);
		});
		expect(mockState.login).not.toHaveBeenCalled();
		expect(
			await screen.findByText("activation_pending_title"),
		).toBeInTheDocument();

		fireEvent.click(
			await screen.findByRole("button", { name: /resend_activation/ }),
		);

		await waitFor(() => {
			expect(mockState.resendRegisterActivation).toHaveBeenCalledWith(
				"new@example.com",
			);
		});
		expect(mockState.toastSuccess).toHaveBeenCalledWith("register_success");
		expect(mockState.toastSuccess).toHaveBeenCalledWith("activation_resent");

		fireEvent.click(screen.getByRole("button", { name: /not_you/ }));
		expect(
			await screen.findByRole("button", { name: "sign_in" }),
		).toBeInTheDocument();
	});

	it("returns to sign-in mode when registration does not require activation", async () => {
		mockState.check.mockResolvedValueOnce({
			has_users: true,
			allow_user_registration: true,
			passkey_login_enabled: true,
		});
		mockState.register.mockResolvedValueOnce({ email_verified: true });

		render(<LoginPage />);

		fireEvent.click(await screen.findByRole("button", { name: "sign_up" }));
		fireEvent.change(screen.getByLabelText("email_or_username"), {
			target: { value: "direct@example.com" },
		});
		fireEvent.change(await screen.findByLabelText("username"), {
			target: { value: "directuser" },
		});
		fireEvent.change(screen.getByLabelText("password"), {
			target: { value: "secret123" },
		});
		fireEvent.click(screen.getByRole("button", { name: "sign_up" }));

		await waitFor(() => {
			expect(mockState.register).toHaveBeenCalledWith(
				"directuser",
				"direct@example.com",
				"secret123",
			);
		});
		expect(mockState.toastSuccess).toHaveBeenCalledWith(
			"register_success_direct",
		);
		expect(mockState.login).not.toHaveBeenCalled();
		expect(
			screen.queryByText("activation_pending_title"),
		).not.toBeInTheDocument();
		await waitFor(() => {
			expect(
				screen.getByRole("button", { name: "sign_in" }),
			).toBeInTheDocument();
		});
		expect(screen.getByLabelText("email")).toHaveValue("direct@example.com");
	});

	it.each([["auth.credentials_failed"], ["auth.account_disabled"]])(
		"keeps %s login failures on the generic login flow",
		async (errorCode) => {
			mockState.login.mockRejectedValueOnce(
				new MockApiError(errorCode, "login unavailable"),
			);

			render(<LoginPage />);
			await screen.findByRole("button", { name: "sign_in" });

			fireEvent.change(screen.getByLabelText("email_or_username"), {
				target: { value: "user@example.com" },
			});
			fireEvent.change(screen.getByLabelText("password"), {
				target: { value: "secret123" },
			});

			await screen.findByRole("button", { name: "sign_in" });
			fireEvent.click(screen.getByRole("button", { name: "sign_in" }));

			await waitFor(() => {
				expect(mockState.toastError).toHaveBeenCalledWith(
					"login_failed_unavailable",
				);
			});
			expect(
				screen.queryByText("activation_pending_title"),
			).not.toBeInTheDocument();
			expect(mockState.handleApiError).not.toHaveBeenCalled();
			expect(mockState.resendRegisterActivation).not.toHaveBeenCalled();
		},
	);

	it("resends activation from an independent non-enumerating login entry", async () => {
		render(<LoginPage />);

		fireEvent.change(screen.getByLabelText("email_or_username"), {
			target: { value: "user@example.com" },
		});

		fireEvent.click(
			await screen.findByRole("button", { name: "resend_activation" }),
		);

		expect(
			await screen.findByText("activation_resend_hint"),
		).toBeInTheDocument();
		expect(screen.getByLabelText("email")).toHaveValue("user@example.com");

		fireEvent.click(
			await screen.findByRole("button", { name: /resend_activation/ }),
		);

		await waitFor(() => {
			expect(mockState.resendRegisterActivation).toHaveBeenCalledWith(
				"user@example.com",
			);
		});
		expect(mockState.toastSuccess).toHaveBeenCalledWith(
			"activation_resend_request_sent",
		);
		await waitFor(() => {
			expect(
				screen.queryByText("activation_resend_hint"),
			).not.toBeInTheDocument();
		});
	});

	it("validates and handles failures in the independent activation resend panel", async () => {
		const error = new Error("mail service offline");
		mockState.forceEnableDisabledButtons = true;
		mockState.resendRegisterActivation.mockRejectedValueOnce(error);

		render(<LoginPage />);

		fireEvent.change(screen.getByLabelText("email_or_username"), {
			target: { value: "not-an-email" },
		});
		fireEvent.click(
			await screen.findByRole("button", { name: "resend_activation" }),
		);

		expect(
			await screen.findByText("activation_resend_desc"),
		).toBeInTheDocument();
		expect(await screen.findByRole("textbox", { name: "email" })).toHaveValue(
			"",
		);

		fireEvent.change(screen.getByRole("textbox", { name: "email" }), {
			target: { value: "invalid" },
		});
		fireEvent.click(screen.getByRole("button", { name: /resend_activation/ }));

		expect(await screen.findByText("invalid-email")).toBeInTheDocument();
		expect(mockState.resendRegisterActivation).not.toHaveBeenCalled();

		fireEvent.change(screen.getByRole("textbox", { name: "email" }), {
			target: { value: "user@example.com" },
		});
		fireEvent.click(screen.getByRole("button", { name: /resend_activation/ }));

		await waitFor(() => {
			expect(mockState.resendRegisterActivation).toHaveBeenCalledWith(
				"user@example.com",
			);
		});
		expect(mockState.handleApiError).toHaveBeenCalledWith(error);
		expect(screen.getByText("activation_resend_hint")).toBeInTheDocument();
	});

	it("returns from the independent activation resend panel to sign-in", async () => {
		render(<LoginPage />);

		fireEvent.click(
			await screen.findByRole("button", { name: "resend_activation" }),
		);
		expect(
			await screen.findByText("activation_resend_hint"),
		).toBeInTheDocument();

		fireEvent.click(screen.getByRole("button", { name: /back_to_sign_in/ }));

		expect(
			await screen.findByRole("button", { name: "sign_in" }),
		).toBeInTheDocument();
		expect(
			screen.queryByText("activation_resend_hint"),
		).not.toBeInTheDocument();
	});

	it("requests a password reset from the login view", async () => {
		render(<LoginPage />);

		fireEvent.change(screen.getByLabelText("email_or_username"), {
			target: { value: "user@example.com" },
		});

		await screen.findByRole("button", { name: "sign_in" });
		fireEvent.click(screen.getByRole("button", { name: "forgot_password" }));

		fireEvent.change(await screen.findByLabelText("email"), {
			target: { value: "invalid" },
		});
		fireEvent.click(
			screen.getByRole("button", { name: /send_password_reset/ }),
		);
		expect(screen.getByText("invalid-email")).toBeInTheDocument();
		fireEvent.click(screen.getByRole("button", { name: /back_to_sign_in/ }));
		await screen.findByRole("button", { name: "sign_in" });
		fireEvent.click(screen.getByRole("button", { name: "forgot_password" }));

		fireEvent.change(await screen.findByLabelText("email"), {
			target: { value: "user@example.com" },
		});

		fireEvent.click(
			await screen.findByRole("button", { name: /send_password_reset/ }),
		);

		await waitFor(() => {
			expect(mockState.requestPasswordReset).toHaveBeenCalledWith({
				email: "user@example.com",
			});
		});
		expect(mockState.toastSuccess).toHaveBeenCalledWith(
			"password_reset_request_sent",
		);
	});

	it("keeps forgot password visible in register mode and prefills the email field", async () => {
		mockState.check.mockResolvedValueOnce({
			has_users: true,
			allow_user_registration: true,
			passkey_login_enabled: true,
		});

		render(<LoginPage />);

		fireEvent.click(await screen.findByRole("button", { name: "sign_up" }));
		fireEvent.change(screen.getByLabelText("email_or_username"), {
			target: { value: "newuser" },
		});

		const emailField = await screen.findByLabelText("email");
		fireEvent.change(emailField, {
			target: { value: "new@example.com" },
		});

		fireEvent.click(screen.getByRole("button", { name: "forgot_password" }));

		expect(await screen.findByLabelText("email")).toHaveValue(
			"new@example.com",
		);
	});

	it("shows validation errors and reports submit failures without navigating", async () => {
		const error = new Error("login failed");
		mockState.login.mockRejectedValueOnce(error);

		render(<LoginPage />);

		await waitFor(() => {
			expect(mockState.check).toHaveBeenCalledWith();
		});

		fireEvent.change(screen.getByLabelText("email_or_username"), {
			target: { value: "bad" },
		});
		fireEvent.change(screen.getByLabelText("password"), {
			target: { value: "123" },
		});
		fireEvent.click(screen.getByRole("button", { name: "sign_in" }));

		expect(screen.getByText("invalid-username")).toBeInTheDocument();

		fireEvent.change(screen.getByLabelText("email_or_username"), {
			target: { value: "user@example.com" },
		});
		fireEvent.change(screen.getByLabelText("password"), {
			target: { value: "secret123" },
		});
		await screen.findByRole("button", { name: "sign_in" });

		fireEvent.click(screen.getByRole("button", { name: "sign_in" }));

		await waitFor(() => {
			expect(mockState.handleApiError).toHaveBeenCalledWith(error);
		});
		expect(mockState.navigate).not.toHaveBeenCalled();
	});

	it("keeps submit disabled until login fields are filled", async () => {
		render(<LoginPage />);

		const submitButton = await screen.findByRole("button", { name: "sign_in" });
		expect(submitButton).toBeDisabled();

		fireEvent.change(screen.getByLabelText("email_or_username"), {
			target: { value: "user@example.com" },
		});
		expect(submitButton).toBeDisabled();

		fireEvent.change(screen.getByLabelText("password"), {
			target: { value: "secret123" },
		});

		await waitFor(() => {
			expect(screen.getByRole("button", { name: "sign_in" })).toBeEnabled();
		});
	});

	it("keeps submit disabled until register fields are filled", async () => {
		mockState.check.mockResolvedValueOnce({
			has_users: true,
			allow_user_registration: true,
			passkey_login_enabled: true,
		});

		render(<LoginPage />);

		fireEvent.click(await screen.findByRole("button", { name: "sign_up" }));
		fireEvent.change(screen.getByLabelText("email_or_username"), {
			target: { value: "new@example.com" },
		});
		fireEvent.change(screen.getByLabelText("password"), {
			target: { value: "secret123" },
		});

		await waitFor(() => {
			expect(screen.getByRole("button", { name: "sign_up" })).toBeDisabled();
		});

		fireEvent.change(await screen.findByLabelText("username"), {
			target: { value: "newuser" },
		});

		await waitFor(() => {
			expect(screen.getByRole("button", { name: "sign_up" })).toBeEnabled();
		});
	});

	it("falls back to sign-in mode when the initial auth-state check fails", async () => {
		mockState.check.mockRejectedValueOnce(new Error("network error"));

		render(<LoginPage />);

		await waitFor(() => {
			expect(mockState.check).toHaveBeenCalledWith();
		});
		expect(
			await screen.findByRole("button", { name: "sign_in" }),
		).toBeInTheDocument();
	});

	it("falls back to the normal sign-in mode when public registration is disabled", async () => {
		mockState.check.mockResolvedValueOnce({
			has_users: true,
			allow_user_registration: false,
			passkey_login_enabled: true,
		});

		render(<LoginPage />);

		await waitFor(() => {
			expect(mockState.check).toHaveBeenCalledWith();
		});
		expect(
			await screen.findByRole("button", { name: "sign_in" }),
		).toBeInTheDocument();
		expect(
			screen.queryByRole("button", { name: "sign_up" }),
		).not.toBeInTheDocument();
		expect(screen.queryByLabelText("username")).not.toBeInTheDocument();
		await waitFor(() => {
			expect(screen.getByText("enter_password")).toBeInTheDocument();
		});
		expect(
			screen.queryByText("registration_closed_desc"),
		).not.toBeInTheDocument();
	});
});
