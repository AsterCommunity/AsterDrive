import { useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import { useNavigate } from "react-router-dom";
import { toast } from "sonner";
import { Button } from "@/components/ui/button";
import { Icon } from "@/components/ui/icon";
import { handleApiError } from "@/hooks/useApiError";
import { usePageTitle } from "@/hooks/usePageTitle";
import { useRecentSignIn } from "@/hooks/useRecentSignIn";
import { isLinkInvalidAuthError } from "@/lib/authErrors";
import { authService } from "@/services/authService";
import type { ExternalLinkDescription } from "@/types/api";
import { LoginHeader } from "./LoginHeader";

type LinkView =
	| { kind: "loading" }
	| { kind: "ready"; description: ExternalLinkDescription }
	| { kind: "start-again" };

/**
 * The link page of an external sign-in whose address an account here already
 * has: the account's owner signs in and links the identity in the browser that
 * started the sign-in, or declines it.
 */
export function ExternalAuthLinkPanel({
	pending,
	signedIn,
	returnPath,
}: {
	pending: string;
	signedIn: boolean;
	returnPath: string;
}) {
	const { t } = useTranslation(["login", "core"]);
	const navigate = useNavigate();
	const [view, setView] = useState<LinkView>(
		pending.length > 0 ? { kind: "loading" } : { kind: "start-again" },
	);
	const [busy, setBusy] = useState<"none" | "link" | "decline">("none");
	const { withRecentSignIn, reverifyDialog } = useRecentSignIn();

	usePageTitle(t("external_auth_link_title"));

	useEffect(() => {
		if (!signedIn || pending.length === 0) return;
		const controller = new AbortController();
		setView({ kind: "loading" });
		authService
			.describeExternalAuthLink(pending, controller.signal)
			.then((description) => {
				if (!controller.signal.aborted) {
					setView({ kind: "ready", description });
				}
			})
			.catch((error: unknown) => {
				if (controller.signal.aborted) return;
				if (!isLinkInvalidAuthError(error)) {
					handleApiError(error);
				}
				setView({ kind: "start-again" });
			});
		return () => controller.abort();
	}, [pending, signedIn]);

	const description = view.kind === "ready" ? view.description : null;
	const startAgain = view.kind === "start-again";
	const here = `/login?external_auth=link_required&pending=${encodeURIComponent(
		pending,
	)}&return_path=${encodeURIComponent(returnPath)}`;

	const handleLink = async () => {
		if (!description || busy !== "none") return;
		try {
			setBusy("link");
			const outcome = await withRecentSignIn(() =>
				authService.completeExternalAuthLink(pending),
			);
			if (outcome.status === "cancelled") return;
			const status = outcome.value;
			toast.success(
				t(
					status === "already_linked"
						? "external_auth_link_already_linked"
						: "external_auth_link_success",
				),
			);
			navigate(returnPath, { replace: true });
		} catch (error) {
			if (isLinkInvalidAuthError(error)) {
				setView({ kind: "start-again" });
				return;
			}
			handleApiError(error);
		} finally {
			setBusy("none");
		}
	};

	const handleDecline = async () => {
		if (busy !== "none") return;
		try {
			setBusy("decline");
			await authService.declineExternalAuthLink(pending);
			toast.success(t("external_auth_link_declined"));
			navigate(signedIn ? returnPath : "/login", { replace: true });
		} catch (error) {
			handleApiError(error);
		} finally {
			setBusy("none");
		}
	};

	const title = startAgain
		? t("external_auth_link_start_again_title")
		: t("external_auth_link_title");
	const text = startAgain
		? t("external_auth_link_start_again_desc")
		: !signedIn
			? t("external_auth_link_signed_out_desc")
			: description
				? t("external_auth_link_desc", {
						account: description.external_account,
						provider: description.provider_display_name,
					})
				: "";

	return (
		<>
			{reverifyDialog}
			<LoginHeader title={title} description={text} />
			{description ? (
				<div className="mb-4 space-y-1 rounded-lg bg-muted/30 p-3 text-xs text-muted-foreground">
					<p>
						{t("external_auth_link_provider", {
							provider: description.provider_display_name,
						})}
					</p>
					{description.address.kind !== "none" ? (
						<p>
							{t("external_auth_link_email", {
								email: description.address.email,
							})}
						</p>
					) : null}
					{description.address.kind === "another_account" ? (
						<p>{t("external_auth_link_address_other_account")}</p>
					) : null}
				</div>
			) : null}
			<div className="space-y-3">
				{!startAgain && !signedIn ? (
					<Button
						type="button"
						className="h-10 w-full"
						onClick={() =>
							navigate(`/login?${new URLSearchParams({ next: here })}`)
						}
					>
						<Icon name="SignIn" className="mr-2 size-4" />
						{t("external_auth_link_sign_in")}
					</Button>
				) : null}
				{!startAgain && signedIn && description ? (
					<Button
						type="button"
						className="h-10 w-full"
						disabled={busy !== "none"}
						onClick={() => void handleLink()}
					>
						{busy === "link" ? (
							<Icon name="Spinner" className="mr-2 size-4 animate-spin" />
						) : (
							<Icon name="Link" className="mr-2 size-4" />
						)}
						{t("external_auth_link_submit")}
					</Button>
				) : null}
				{!startAgain && signedIn && view.kind === "loading" ? (
					<div className="flex h-10 items-center justify-center text-muted-foreground">
						<Icon name="Spinner" className="size-4 animate-spin" />
					</div>
				) : null}
				{!startAgain ? (
					<Button
						type="button"
						variant="outline"
						className="h-10 w-full"
						disabled={busy !== "none" || pending.length === 0}
						onClick={() => void handleDecline()}
					>
						{busy === "decline" ? (
							<Icon name="Spinner" className="mr-2 size-4 animate-spin" />
						) : null}
						{t("external_auth_link_decline")}
					</Button>
				) : (
					<Button
						type="button"
						variant="outline"
						className="h-10 w-full"
						onClick={() => navigate(signedIn ? returnPath : "/login")}
					>
						{t("back_to_sign_in")}
					</Button>
				)}
			</div>
		</>
	);
}
