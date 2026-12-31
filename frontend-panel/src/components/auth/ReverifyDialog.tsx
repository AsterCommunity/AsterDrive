import { type FormEvent, useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import { useNavigate } from "react-router-dom";
import { toast } from "sonner";
import { Button } from "@/components/ui/button";
import {
	Dialog,
	DialogContent,
	DialogDescription,
	DialogFooter,
	DialogHeader,
	DialogTitle,
} from "@/components/ui/dialog";
import { Icon } from "@/components/ui/icon";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { getApiErrorMessage, handleApiError } from "@/hooks/useApiError";
import { cn } from "@/lib/utils";
import {
	getPasskeyCredential,
	isWebAuthnSupported,
	WebAuthnCancelledError,
	WebAuthnUnsupportedError,
} from "@/lib/webauthn";
import { authService } from "@/services/authService";
import { ApiError } from "@/services/http";
import { forceLogout, useAuthStore } from "@/stores/authStore";

type ReverifyDialogProps = {
	open: boolean;
	onVerified: () => void;
	onCancel: () => void;
};

/**
 * "Confirm it's you": proves the signed-in user is present again, with the
 * password, a TOTP code or a passkey, without signing out. The form mounts only while
 * the dialog is open, so every opening starts empty.
 */
export function ReverifyDialog({
	open,
	onVerified,
	onCancel,
}: ReverifyDialogProps) {
	const { t } = useTranslation(["auth", "core"]);

	return (
		<Dialog
			open={open}
			onOpenChange={(next) => {
				if (!next) onCancel();
			}}
		>
			<DialogContent className="sm:max-w-md">
				<DialogHeader>
					<DialogTitle>{t("auth:reverify_title")}</DialogTitle>
					<DialogDescription>{t("auth:reverify_desc")}</DialogDescription>
				</DialogHeader>
				<ReverifyForm onVerified={onVerified} onCancel={onCancel} />
			</DialogContent>
		</Dialog>
	);
}

type Busy = "none" | "primary" | "passkey";

type Refusal = { kind: "none" } | { kind: "text"; text: string };

const NO_REFUSAL: Refusal = { kind: "none" };

function ReverifyForm({
	onVerified,
	onCancel,
}: Omit<ReverifyDialogProps, "open">) {
	const { t } = useTranslation(["auth", "core"]);
	const navigate = useNavigate();
	const method = useAuthStore(
		(state) => state.user?.reverify_method ?? "unavailable",
	);
	const [password, setPassword] = useState("");
	const [code, setCode] = useState("");
	const [refusal, setRefusal] = useState<Refusal>(NO_REFUSAL);
	const [busy, setBusy] = useState<Busy>("none");
	const [hasPasskey, setHasPasskey] = useState(false);
	const passkeySupported = isWebAuthnSupported();
	const canConfirmInPlace =
		method === "password" || method === "totp" || method === "passkey";

	useEffect(() => {
		if (
			!passkeySupported ||
			method === "provider_only" ||
			method === "unavailable"
		) {
			return;
		}
		const controller = new AbortController();
		authService
			.listPasskeys()
			.then((passkeys) => {
				if (!controller.signal.aborted) setHasPasskey(passkeys.length > 0);
			})
			// Without the list the password still works; the passkey button stays hidden.
			.catch(() => undefined);
		return () => controller.abort();
	}, [method, passkeySupported]);

	/**
	 * Re-reads `/auth/me` for the window the confirmation renewed, then hands
	 * over. A failed read only leaves the old window: the operation still judges
	 * it, and the fallback asks again if needed.
	 */
	async function verified() {
		await authService.me().catch(() => undefined);
		onVerified();
	}

	/** Handles a refused confirmation; `true` when the error was handled. */
	function refused(error: unknown) {
		if (!(error instanceof ApiError)) return false;
		if (error.code === "auth.sign_in_again") {
			toast.error(t("auth:reverify_session_ended"));
			forceLogout();
			onCancel();
			navigate("/login", { replace: true });
			return true;
		}
		if (error.code === "auth.credentials_failed") {
			setRefusal({ kind: "text", text: t("auth:reverify_failed") });
			return true;
		}
		if (error.code === "rate_limited") {
			setRefusal({
				kind: "text",
				text: getApiErrorMessage(error) || t("auth:reverify_rate_limited"),
			});
			return true;
		}
		return false;
	}

	async function confirmWithPrimary(event: FormEvent<HTMLFormElement>) {
		event.preventDefault();
		if (method === "password") {
			if (password.length === 0) return;
			setBusy("primary");
			setRefusal(NO_REFUSAL);
			try {
				await authService.reverify({ password: password });
				await verified();
			} catch (error) {
				if (!refused(error)) handleApiError(error);
			} finally {
				setBusy("none");
			}
			return;
		}
		if (method === "totp") {
			if (code.trim().length === 0) return;
			setBusy("primary");
			setRefusal(NO_REFUSAL);
			try {
				await authService.reverify({ code: code.trim() });
				await verified();
			} catch (error) {
				if (!refused(error)) handleApiError(error);
			} finally {
				setBusy("none");
			}
		}
	}

	async function confirmWithPasskey() {
		setBusy("passkey");
		setRefusal(NO_REFUSAL);
		try {
			const start = await authService.startPasskeyReverify();
			const credential = await getPasskeyCredential(start.public_key);
			await authService.finishPasskeyReverify(start.flow_id, credential);
			await verified();
		} catch (error) {
			if (error instanceof WebAuthnUnsupportedError) {
				toast.error(t("auth:reverify_passkey_unsupported"));
			} else if (error instanceof WebAuthnCancelledError) {
				toast.error(t("auth:reverify_passkey_cancelled"));
			} else if (!refused(error)) {
				handleApiError(error);
			}
		} finally {
			setBusy("none");
		}
	}

	const refusalText = refusal.kind === "text" ? refusal.text : null;
	const showPasskeyButton =
		passkeySupported && (method === "passkey" || hasPasskey);

	if (!canConfirmInPlace) {
		return (
			<div className="grid gap-4">
				<p className="text-sm text-muted-foreground">
					{method === "provider_only"
						? t("auth:reverify_provider_only")
						: t("auth:reverify_unavailable")}
				</p>
				<DialogFooter>
					<Button
						type="button"
						variant="outline"
						onClick={() => {
							onCancel();
							forceLogout();
							navigate("/login", { replace: true });
						}}
					>
						{t("auth:reverify_cancel")}
					</Button>
				</DialogFooter>
			</div>
		);
	}

	return (
		<form className="grid gap-4" onSubmit={confirmWithPrimary}>
			{method === "password" ? (
				<div className="grid gap-2">
					<Label
						htmlFor="reverify-password"
						className="text-xs font-medium text-muted-foreground"
					>
						{t("auth:reverify_password_label")}
					</Label>
					<Input
						id="reverify-password"
						type="password"
						value={password}
						onChange={(event) => {
							setPassword(event.target.value);
							setRefusal(NO_REFUSAL);
						}}
						autoComplete="current-password"
						autoFocus
						aria-invalid={refusal.kind === "text"}
						aria-describedby={refusalText ? "reverify-error" : undefined}
					/>
					{refusalText ? (
						<p
							id="reverify-error"
							role="alert"
							className="text-xs leading-5 text-destructive"
						>
							{refusalText}
						</p>
					) : null}
				</div>
			) : method === "totp" ? (
				<div className="grid gap-2">
					<Label
						htmlFor="reverify-code"
						className="text-xs font-medium text-muted-foreground"
					>
						{t("auth:reverify_code_label")}
					</Label>
					<Input
						id="reverify-code"
						type="text"
						inputMode="numeric"
						autoComplete="one-time-code"
						maxLength={6}
						placeholder={t("auth:reverify_code_placeholder")}
						value={code}
						onChange={(event) => {
							setCode(event.target.value);
							setRefusal(NO_REFUSAL);
						}}
						autoFocus
						aria-invalid={refusal.kind === "text"}
						aria-describedby={refusalText ? "reverify-error" : undefined}
					/>
					{refusalText ? (
						<p
							id="reverify-error"
							role="alert"
							className="text-xs leading-5 text-destructive"
						>
							{refusalText}
						</p>
					) : null}
				</div>
			) : refusalText ? (
				<p role="alert" className="text-xs leading-5 text-destructive">
					{refusalText}
				</p>
			) : null}
			{showPasskeyButton ? (
				<Button
					type="button"
					variant="outline"
					disabled={busy !== "none"}
					onClick={() => void confirmWithPasskey()}
				>
					<Icon
						name={busy === "passkey" ? "Spinner" : "Key"}
						className={cn("mr-2 size-4", busy === "passkey" && "animate-spin")}
					/>
					{t("auth:reverify_use_passkey")}
				</Button>
			) : null}
			<DialogFooter>
				<Button type="button" variant="outline" onClick={onCancel}>
					{t("auth:reverify_cancel")}
				</Button>
				{method !== "passkey" ? (
					<Button
						type="submit"
						disabled={
							busy !== "none" ||
							(method === "password"
								? password.length === 0
								: code.trim().length === 0)
						}
					>
						<Icon
							name={busy === "primary" ? "Spinner" : "Shield"}
							className={cn(
								"mr-2 size-4",
								busy === "primary" && "animate-spin",
							)}
						/>
						{t("auth:reverify_confirm")}
					</Button>
				) : null}
			</DialogFooter>
		</form>
	);
}
