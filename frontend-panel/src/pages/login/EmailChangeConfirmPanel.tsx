import { useState } from "react";
import { useTranslation } from "react-i18next";
import { useNavigate } from "react-router-dom";
import { toast } from "sonner";
import { Button } from "@/components/ui/button";
import { Icon } from "@/components/ui/icon";
import { handleApiError } from "@/hooks/useApiError";
import { usePageTitle } from "@/hooks/usePageTitle";
import {
	isLinkExpiredAuthError,
	isLinkInvalidAuthError,
} from "@/lib/authErrors";
import { authService } from "@/services/authService";
import { useAuthStore } from "@/stores/authStore";
import { LoginHeader } from "./LoginHeader";

type EmailChangeStatus = "ready" | "invalid" | "choose_another";

/**
 * Confirms a pending email change in the signed-in session. The mailed link's
 * token comes from the URL fragment; an explicit click confirms, so opening
 * the link alone changes nothing.
 */
export function EmailChangeConfirmPanel({ token }: { token: string }) {
	const { t } = useTranslation(["login", "core"]);
	const navigate = useNavigate();
	const refreshUser = useAuthStore((state) => state.refreshUser);
	const [status, setStatus] = useState<EmailChangeStatus>(
		token.length > 0 ? "ready" : "invalid",
	);
	const [submitting, setSubmitting] = useState(false);

	usePageTitle(t("email_change_confirm_title"));

	const title =
		status === "choose_another"
			? t("email_change_choose_another_title")
			: status === "invalid"
				? t("email_change_invalid_title")
				: t("email_change_confirm_title");
	const description =
		status === "choose_another"
			? t("email_change_choose_another_desc")
			: status === "invalid"
				? t("email_change_invalid_desc")
				: t("email_change_confirm_desc");

	const handleConfirm = async () => {
		if (status !== "ready" || submitting) {
			return;
		}
		try {
			setSubmitting(true);
			const answer = await authService.confirmEmailChange(token);
			await refreshUser();
			if (answer === "choose_another") {
				setStatus("choose_another");
				return;
			}
			toast.success(
				t(
					answer === "proven"
						? "email_change_proven_success"
						: "email_change_confirmed_success",
				),
			);
			navigate("/settings/security", { replace: true });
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
							? t("email_change_confirm_submitting")
							: t("email_change_confirm_submit")}
					</Button>
				) : null}
				<Button
					type="button"
					variant="outline"
					className="h-10 w-full"
					onClick={() => navigate("/settings/security", { replace: true })}
				>
					{t("email_change_back_to_settings")}
				</Button>
			</div>
		</>
	);
}
