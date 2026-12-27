import { fireEvent, render, screen } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import { ExternalAuthRecoveryPanel } from "@/pages/login/ExternalAuthRecoveryPanel";

const validEmailSchema = {
	safeParse: () => ({ success: true }),
};
const invalidEmailSchema = {
	safeParse: () => ({
		error: { issues: [{ message: "invalid-email" }] },
		success: false,
	}),
};

function renderPanel(
	overrides: Partial<
		React.ComponentProps<typeof ExternalAuthRecoveryPanel>
	> = {},
) {
	return render(
		<ExternalAuthRecoveryPanel
			email="verify@example.com"
			emailError=""
			emailSchema={validEmailSchema as never}
			sent={false}
			submittingEmail={false}
			t={(key) => key.replace(/^core:/, "")}
			onBack={vi.fn()}
			onEmailChange={vi.fn()}
			{...overrides}
		/>,
	);
}

describe("ExternalAuthRecoveryPanel", () => {
	it("associates the email error only when present", () => {
		const view = renderPanel({ emailError: "invalid email" });
		expect(screen.getByLabelText("email")).toHaveAccessibleDescription(
			"invalid email",
		);
		view.unmount();
		renderPanel();
		expect(screen.getByLabelText("email")).not.toHaveAttribute(
			"aria-describedby",
		);
	});

	it("uses a submit button so Enter submits the parent form", () => {
		renderPanel();

		expect(
			screen.getByRole("button", {
				name: /external_auth_email_verification_send/,
			}),
		).toHaveAttribute("type", "submit");
	});

	it("validates email edits and forwards field updates", () => {
		const onEmailChange = vi.fn();
		renderPanel({
			emailSchema: invalidEmailSchema as never,
			onEmailChange,
		});

		fireEvent.change(screen.getByLabelText("email"), {
			target: { value: "not-email" },
		});

		expect(onEmailChange).toHaveBeenCalledWith("not-email", "invalid-email");
	});

	it("forwards the back action", () => {
		const onBack = vi.fn();
		renderPanel({ onBack });

		fireEvent.click(screen.getByRole("button", { name: /back_to_sign_in/ }));

		expect(onBack).toHaveBeenCalledTimes(1);
	});

	it("disables the submit action while the input is incomplete, invalid, or busy", () => {
		const { rerender } = renderPanel({ email: "" });
		expect(
			screen.getByRole("button", {
				name: /external_auth_email_verification_send/,
			}),
		).toBeDisabled();

		rerender(
			<ExternalAuthRecoveryPanel
				email="verify@example.com"
				emailError=""
				emailSchema={validEmailSchema as never}
				sent={false}
				submittingEmail={true}
				t={(key) => key.replace(/^core:/, "")}
				onBack={vi.fn()}
				onEmailChange={vi.fn()}
			/>,
		);
		expect(
			screen.getByRole("button", {
				name: /external_auth_email_verification_sending/,
			}),
		).toBeDisabled();

		rerender(
			<ExternalAuthRecoveryPanel
				email="not-email"
				emailError="invalid-email"
				emailSchema={validEmailSchema as never}
				sent={false}
				submittingEmail={false}
				t={(key) => key.replace(/^core:/, "")}
				onBack={vi.fn()}
				onEmailChange={vi.fn()}
			/>,
		);
		expect(
			screen.getByRole("button", {
				name: /external_auth_email_verification_send/,
			}),
		).toBeDisabled();
	});

	it("shows the sent state and hides the email form", () => {
		renderPanel({
			email: "sent@example.com",
			sent: true,
		});

		expect(
			screen.getByText("external_auth_email_verification_sent_title"),
		).toBeInTheDocument();
		expect(screen.getByText("email: sent@example.com")).toBeInTheDocument();
		expect(
			screen.queryByRole("button", {
				name: /external_auth_email_verification_send/,
			}),
		).not.toBeInTheDocument();
	});
});
