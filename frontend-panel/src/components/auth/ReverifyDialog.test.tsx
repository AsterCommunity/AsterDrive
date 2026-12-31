import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { ReverifyDialog } from "@/components/auth/ReverifyDialog";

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

const MockCancelledError = vi.hoisted(
	() =>
		class MockCancelledError extends Error {
			constructor(message = "cancelled") {
				super(message);
				this.name = "WebAuthnCancelledError";
			}
		},
);

const MockUnsupportedError = vi.hoisted(
	() =>
		class MockUnsupportedError extends Error {
			constructor(message = "unsupported") {
				super(message);
				this.name = "WebAuthnUnsupportedError";
			}
		},
);

const mockState = vi.hoisted(() => ({
	authService: {
		finishPasskeyReverify: vi.fn(),
		listPasskeys: vi.fn(),
		me: vi.fn(),
		reverify: vi.fn(),
		startPasskeyReverify: vi.fn(),
	},
	forceLogout: vi.fn(),
	getPasskeyCredential: vi.fn(),
	handleApiError: vi.fn(),
	method: "password" as
		| "password"
		| "passkey"
		| "totp"
		| "provider_only"
		| "unavailable",
	navigate: vi.fn(),
	passkeySupported: true,
	toastError: vi.fn(),
}));

vi.mock("react-i18next", () => ({
	useTranslation: () => ({
		t: (key: string) => key.replace(/^auth:/, ""),
	}),
}));

vi.mock("react-router-dom", () => ({
	useNavigate: () => mockState.navigate,
}));

vi.mock("sonner", () => ({
	toast: {
		error: (...args: unknown[]) => mockState.toastError(...args),
	},
}));

vi.mock("@/services/http", () => ({
	ApiError: MockApiError,
}));

vi.mock("@/hooks/useApiError", () => ({
	getApiErrorMessage: (error: Error) => error.message,
	handleApiError: (...args: unknown[]) => mockState.handleApiError(...args),
}));

vi.mock("@/services/authService", () => ({
	authService: {
		finishPasskeyReverify: (...args: unknown[]) =>
			mockState.authService.finishPasskeyReverify(...args),
		listPasskeys: (...args: unknown[]) =>
			mockState.authService.listPasskeys(...args),
		me: (...args: unknown[]) => mockState.authService.me(...args),
		reverify: (...args: unknown[]) => mockState.authService.reverify(...args),
		startPasskeyReverify: (...args: unknown[]) =>
			mockState.authService.startPasskeyReverify(...args),
	},
}));

vi.mock("@/lib/webauthn", () => ({
	getPasskeyCredential: (...args: unknown[]) =>
		mockState.getPasskeyCredential(...args),
	isWebAuthnSupported: () => mockState.passkeySupported,
	WebAuthnCancelledError: MockCancelledError,
	WebAuthnUnsupportedError: MockUnsupportedError,
}));

vi.mock("@/stores/authStore", () => ({
	forceLogout: (...args: unknown[]) => mockState.forceLogout(...args),
	useAuthStore: (
		selector: (state: {
			user: { reverify_method: typeof mockState.method };
		}) => unknown,
	) => selector({ user: { reverify_method: mockState.method } }),
}));

vi.mock("@/components/ui/dialog", () => ({
	Dialog: ({ children, open }: { children: React.ReactNode; open: boolean }) =>
		open ? <div role="dialog">{children}</div> : null,
	DialogContent: ({ children }: { children: React.ReactNode }) => (
		<div>{children}</div>
	),
	DialogDescription: ({ children }: { children: React.ReactNode }) => (
		<p>{children}</p>
	),
	DialogFooter: ({ children }: { children: React.ReactNode }) => (
		<div>{children}</div>
	),
	DialogHeader: ({ children }: { children: React.ReactNode }) => (
		<header>{children}</header>
	),
	DialogTitle: ({ children }: { children: React.ReactNode }) => (
		<h2>{children}</h2>
	),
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

describe("ReverifyDialog", () => {
	beforeEach(() => {
		mockState.authService.finishPasskeyReverify.mockReset();
		mockState.authService.finishPasskeyReverify.mockResolvedValue(undefined);
		mockState.authService.listPasskeys.mockReset();
		mockState.authService.listPasskeys.mockResolvedValue([]);
		mockState.authService.me.mockReset();
		mockState.authService.me.mockResolvedValue({});
		mockState.authService.reverify.mockReset();
		mockState.authService.reverify.mockResolvedValue(undefined);
		mockState.authService.startPasskeyReverify.mockReset();
		mockState.authService.startPasskeyReverify.mockResolvedValue({
			flow_id: "flow-1",
			public_key: {},
		});
		mockState.forceLogout.mockReset();
		mockState.getPasskeyCredential.mockReset();
		mockState.getPasskeyCredential.mockResolvedValue({ id: "cred" });
		mockState.handleApiError.mockReset();
		mockState.method = "password";
		mockState.navigate.mockReset();
		mockState.passkeySupported = true;
		mockState.toastError.mockReset();
	});

	it("confirms with the account password and re-reads /auth/me", async () => {
		const onVerified = vi.fn();
		render(<ReverifyDialog open onVerified={onVerified} onCancel={vi.fn()} />);
		fireEvent.change(screen.getByLabelText("reverify_password_label"), {
			target: { value: "newsecret456" },
		});
		fireEvent.click(screen.getByRole("button", { name: /reverify_confirm/ }));

		await waitFor(() => expect(onVerified).toHaveBeenCalledTimes(1));
		expect(mockState.authService.reverify).toHaveBeenCalledWith({
			password: "newsecret456",
		});
		expect(mockState.authService.me).toHaveBeenCalledTimes(1);
	});

	it("confirms a TOTP account with a code", async () => {
		mockState.method = "totp";
		const onVerified = vi.fn();
		render(<ReverifyDialog open onVerified={onVerified} onCancel={vi.fn()} />);
		fireEvent.change(screen.getByLabelText("reverify_code_label"), {
			target: { value: " 123456 " },
		});
		fireEvent.click(screen.getByRole("button", { name: /reverify_confirm/ }));

		await waitFor(() => expect(onVerified).toHaveBeenCalledTimes(1));
		expect(mockState.authService.reverify).toHaveBeenCalledWith({
			code: "123456",
		});
	});

	it("confirms with a passkey", async () => {
		mockState.method = "passkey";
		mockState.authService.listPasskeys.mockResolvedValue([
			{ id: 1, name: "Laptop" },
		]);
		const onVerified = vi.fn();
		render(<ReverifyDialog open onVerified={onVerified} onCancel={vi.fn()} />);
		fireEvent.click(
			screen.getByRole("button", { name: /reverify_use_passkey/ }),
		);

		await waitFor(() => expect(onVerified).toHaveBeenCalledTimes(1));
		expect(mockState.authService.startPasskeyReverify).toHaveBeenCalledTimes(1);
		expect(mockState.getPasskeyCredential).toHaveBeenCalledWith({});
		expect(mockState.authService.finishPasskeyReverify).toHaveBeenCalledWith(
			"flow-1",
			{ id: "cred" },
		);
	});

	it("shows a refusal without closing the dialog", async () => {
		mockState.authService.reverify.mockRejectedValueOnce(
			new MockApiError("auth.credentials_failed", "bad credentials"),
		);
		const onVerified = vi.fn();
		render(<ReverifyDialog open onVerified={onVerified} onCancel={vi.fn()} />);
		fireEvent.change(screen.getByLabelText("reverify_password_label"), {
			target: { value: "not-the-password" },
		});
		fireEvent.click(screen.getByRole("button", { name: /reverify_confirm/ }));

		expect(await screen.findByRole("alert")).toHaveTextContent(
			"reverify_failed",
		);
		expect(onVerified).not.toHaveBeenCalled();
		expect(mockState.handleApiError).not.toHaveBeenCalled();
	});

	it("signs out and returns to login when the session ended", async () => {
		mockState.authService.reverify.mockRejectedValueOnce(
			new MockApiError("auth.sign_in_again", "session ended"),
		);
		const onCancel = vi.fn();
		render(<ReverifyDialog open onVerified={vi.fn()} onCancel={onCancel} />);
		fireEvent.change(screen.getByLabelText("reverify_password_label"), {
			target: { value: "newsecret456" },
		});
		fireEvent.click(screen.getByRole("button", { name: /reverify_confirm/ }));

		await waitFor(() =>
			expect(mockState.navigate).toHaveBeenCalledWith("/login", {
				replace: true,
			}),
		);
		expect(mockState.forceLogout).toHaveBeenCalledTimes(1);
		expect(onCancel).toHaveBeenCalledTimes(1);
		expect(mockState.toastError).toHaveBeenCalledWith("reverify_session_ended");
	});

	it("explains provider-only accounts and signs out on cancel", () => {
		mockState.method = "provider_only";
		const onCancel = vi.fn();
		render(<ReverifyDialog open onVerified={vi.fn()} onCancel={onCancel} />);

		expect(screen.getByText("reverify_provider_only")).toBeInTheDocument();
		expect(
			screen.queryByLabelText("reverify_password_label"),
		).not.toBeInTheDocument();
		fireEvent.click(screen.getByRole("button", { name: /reverify_cancel/ }));
		expect(onCancel).toHaveBeenCalledTimes(1);
		expect(mockState.forceLogout).toHaveBeenCalledTimes(1);
		expect(mockState.navigate).toHaveBeenCalledWith("/login", {
			replace: true,
		});
	});
});
