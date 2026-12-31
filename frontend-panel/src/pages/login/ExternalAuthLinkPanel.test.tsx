import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { ExternalAuthLinkPanel } from "@/pages/login/ExternalAuthLinkPanel";

const mockRecentSignIn = vi.hoisted(() => ({
	withRecentSignIn: vi.fn(),
}));

const mockState = vi.hoisted(() => ({
	completeExternalAuthLink: vi.fn(),
	declineExternalAuthLink: vi.fn(),
	describeExternalAuthLink: vi.fn(),
	handleApiError: vi.fn(),
	navigate: vi.fn(),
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

vi.mock("@/hooks/useRecentSignIn", () => ({
	useRecentSignIn: () => ({
		reverifyDialog: null,
		withRecentSignIn: (...args: [() => Promise<unknown>]) =>
			mockRecentSignIn.withRecentSignIn(...args),
	}),
}));

vi.mock("@/services/authService", () => ({
	authService: {
		completeExternalAuthLink: (...args: unknown[]) =>
			mockState.completeExternalAuthLink(...args),
		declineExternalAuthLink: (...args: unknown[]) =>
			mockState.declineExternalAuthLink(...args),
		describeExternalAuthLink: (...args: unknown[]) =>
			mockState.describeExternalAuthLink(...args),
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

function description() {
	return {
		address: { kind: "no_other_account", email: "user@example.com" },
		external_account: "external-login",
		provider_display_name: "Example IDP",
		provider_icon_url: null,
		provider_kind: "oidc",
	};
}

describe("ExternalAuthLinkPanel", () => {
	beforeEach(() => {
		mockState.completeExternalAuthLink.mockReset();
		mockState.completeExternalAuthLink.mockResolvedValue("linked");
		mockState.declineExternalAuthLink.mockReset();
		mockState.declineExternalAuthLink.mockResolvedValue(undefined);
		mockState.describeExternalAuthLink.mockReset();
		mockState.describeExternalAuthLink.mockResolvedValue(description());
		mockState.handleApiError.mockReset();
		mockState.navigate.mockReset();
		mockState.toastSuccess.mockReset();
		mockRecentSignIn.withRecentSignIn.mockReset();
		mockRecentSignIn.withRecentSignIn.mockImplementation(
			async (action: () => Promise<unknown>) => ({
				status: "done",
				value: await action(),
			}),
		);
	});

	it("asks a signed-out visitor to sign in and returns to the link page", () => {
		render(
			<ExternalAuthLinkPanel
				pending="pend-1"
				returnPath="/files"
				signedIn={false}
			/>,
		);

		expect(
			screen.getByText("external_auth_link_signed_out_desc"),
		).toBeInTheDocument();
		expect(mockState.describeExternalAuthLink).not.toHaveBeenCalled();

		fireEvent.click(
			screen.getByRole("button", { name: /external_auth_link_sign_in/ }),
		);
		expect(mockState.navigate).toHaveBeenCalledWith(
			"/login?next=%2Flogin%3Fexternal_auth%3Dlink_required%26pending%3Dpend-1%26return_path%3D%252Ffiles",
		);
	});

	it("describes and links the external sign-in for a signed-in account", async () => {
		render(
			<ExternalAuthLinkPanel
				pending="pend-1"
				returnPath="/files"
				signedIn={true}
			/>,
		);

		expect(
			await screen.findByText("external_auth_link_desc"),
		).toBeInTheDocument();
		expect(
			screen.queryByText("external_auth_link_address_other_account"),
		).not.toBeInTheDocument();
		expect(mockState.describeExternalAuthLink).toHaveBeenCalledWith(
			"pend-1",
			expect.any(AbortSignal),
		);

		fireEvent.click(
			screen.getByRole("button", { name: /external_auth_link_submit/ }),
		);

		await waitFor(() => {
			expect(mockState.completeExternalAuthLink).toHaveBeenCalledWith("pend-1");
		});
		expect(mockState.toastSuccess).toHaveBeenCalledWith(
			"external_auth_link_success",
		);
		expect(mockState.navigate).toHaveBeenCalledWith("/files", {
			replace: true,
		});
	});

	it("declines a pending external sign-in", async () => {
		render(
			<ExternalAuthLinkPanel
				pending="pend-1"
				returnPath="/files"
				signedIn={false}
			/>,
		);

		fireEvent.click(
			screen.getByRole("button", { name: /external_auth_link_decline/ }),
		);

		await waitFor(() => {
			expect(mockState.declineExternalAuthLink).toHaveBeenCalledWith("pend-1");
		});
		expect(mockState.toastSuccess).toHaveBeenCalledWith(
			"external_auth_link_declined",
		);
		expect(mockState.navigate).toHaveBeenCalledWith("/login", {
			replace: true,
		});
	});

	it("shows the start-again state when the link is no longer valid", async () => {
		mockState.describeExternalAuthLink.mockRejectedValueOnce(
			Object.assign(new Error("invalid"), {
				code: "auth.contact_verification_invalid",
			}),
		);
		render(
			<ExternalAuthLinkPanel pending="pend-1" returnPath="/" signedIn={true} />,
		);

		expect(
			await screen.findByText("external_auth_link_start_again_title"),
		).toBeInTheDocument();
		expect(mockState.handleApiError).not.toHaveBeenCalled();
	});

	it("shows the start-again state when pending is missing", () => {
		render(<ExternalAuthLinkPanel pending="" returnPath="/" signedIn={true} />);

		expect(
			screen.getByText("external_auth_link_start_again_title"),
		).toBeInTheDocument();
		expect(mockState.describeExternalAuthLink).not.toHaveBeenCalled();
	});

	it("abandons linking when the recent sign-in confirmation is cancelled", async () => {
		mockRecentSignIn.withRecentSignIn.mockResolvedValueOnce({
			status: "cancelled",
		});
		render(
			<ExternalAuthLinkPanel
				pending="pend-1"
				returnPath="/files"
				signedIn={true}
			/>,
		);
		const submit = await screen.findByRole("button", {
			name: /external_auth_link_submit/,
		});
		fireEvent.click(submit);

		await waitFor(() =>
			expect(mockRecentSignIn.withRecentSignIn).toHaveBeenCalledTimes(1),
		);
		expect(mockState.completeExternalAuthLink).not.toHaveBeenCalled();
		expect(mockState.toastSuccess).not.toHaveBeenCalled();
		expect(mockState.navigate).not.toHaveBeenCalled();
	});
});
