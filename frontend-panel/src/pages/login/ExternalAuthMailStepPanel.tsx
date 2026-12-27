import { useState } from "react";
import { useTranslation } from "react-i18next";
import { useNavigate } from "react-router-dom";
import { Button } from "@/components/ui/button";
import { Icon } from "@/components/ui/icon";
import { handleApiError } from "@/hooks/useApiError";
import { usePageTitle } from "@/hooks/usePageTitle";
import {
	isLinkExpiredAuthError,
	isLinkInvalidAuthError,
} from "@/lib/authErrors";
import { authService } from "@/services/authService";
import { LoginHeader } from "./LoginHeader";

type MailStepStatus = "ready" | "missing" | "invalid";

/**
 * Confirms the mailed link of an external sign-in email step. The callback
 * sends the browser to `/login?external_auth=email_required&pending=...`, and
 * the mailed link carries `#token=...&pending=...`; the confirmation posts
 * both back in the browser that started the sign-in.
 */
export function ExternalAuthMailStepPanel({
	pending,
	token,
}: {
	pending: string;
	token: string;
}) {
	const { t } = useTranslation(["login", "core"]);
	const navigate = useNavigate();
	const [status, setStatus] = useState<MailStepStatus>(
		pending.length > 0 && token.length > 0 ? "ready" : "missing",
	);
	const [submitting, setSubmitting] = useState(false);

	usePageTitle(t("external_auth_email_verification_title"));

	const title =
		status === "missing"
			? t("external_auth_email_verification_missing_token_title")
			: status === "invalid"
				? t("external_auth_email_verification_invalid_title")
				: t("external_auth_email_verification_title");
	const description =
		status === "missing"
			? t("external_auth_email_verification_missing_token_desc")
			: status === "invalid"
				? t("external_auth_email_verification_invalid_desc")
				: t("external_auth_email_confirm_desc");

	const handleConfirm = async () => {
		if (status !== "ready" || submitting) return;
		try {
			setSubmitting(true);
			const target = await authService.confirmExternalAuthEmailVerification(
				pending,
				token,
			);
			window.location.assign(target);
		} catch (error) {
			if (isLinkInvalidAuthError(error) || isLinkExpiredAuthError(error)) {
				setStatus("invalid");
				return;
			}
			handleApiError(error);
		} finally {
			setSubmitting(false);
		}
	};

	return (
		<>
			<LoginHeader title={title} description={description} />
			<div className="space-y-3">
				{status === "ready" ? (
					<Button
						type="button"
						className="h-10 w-full"
						disabled={submitting}
						onClick={() => void handleConfirm()}
					>
						{submitting ? (
							<Icon name="Spinner" className="mr-2 size-4 animate-spin" />
						) : (
							<Icon name="EnvelopeSimple" className="mr-2 size-4" />
						)}
						{submitting
							? t("external_auth_email_confirm_submitting")
							: t("external_auth_email_confirm_submit")}
					</Button>
				) : null}
				<Button
					type="button"
					variant="outline"
					className="h-10 w-full"
					onClick={() => navigate("/login", { replace: true })}
				>
					{t("back_to_sign_in")}
				</Button>
			</div>
		</>
	);
}
