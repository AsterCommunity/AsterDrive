import { useTranslation } from "react-i18next";
import { TestConnectionButton } from "@/components/admin/TestConnectionButton";
import { Badge } from "@/components/ui/badge";
import { Icon } from "@/components/ui/icon";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import {
	Select,
	SelectContent,
	SelectItem,
	SelectTrigger,
	SelectValue,
} from "@/components/ui/select";
import { Switch } from "@/components/ui/switch";
import { cn } from "@/lib/utils";
import type {
	AdminExternalAuthProviderInfo,
	AdminExternalAuthProviderKindInfo,
	ExternalAuthProviderKind,
} from "@/types/api";
import { ExternalAuthClaimFields } from "./ExternalAuthClaimFields";
import { ExternalAuthConnectionFields } from "./ExternalAuthConnectionFields";
import {
	CallbackUrlField,
	defaultScopesForKind,
	type ExternalAuthProviderFieldChange,
	type ExternalAuthProviderFormData,
	ExternalAuthProviderIcon,
	formClaimSummary,
	formConnectionSummary,
	GITHUB_CLAIMS,
	GOOGLE_CLAIMS,
	isGitHubProviderKind,
	isGoogleProviderKind,
	isMicrosoftProviderKind,
	isQqProviderKind,
	kindDescription,
	kindDisplayName,
	MICROSOFT_CLAIMS,
	MICROSOFT_CUSTOM_TENANT_MODE,
	MICROSOFT_TENANT_PRESETS,
	type MicrosoftTenantMode,
	parseAllowedDomains,
	providerIconSummary,
	QQ_CLAIMS,
} from "./shared";

interface ExternalAuthAccessPolicyPanelProps {
	form: ExternalAuthProviderFormData;
	onFieldChange: ExternalAuthProviderFieldChange;
}

export function ExternalAuthAccessPolicyPanel({
	form,
	onFieldChange,
}: ExternalAuthAccessPolicyPanelProps) {
	const { t } = useTranslation("admin");

	return (
		<section>
			<h3 className="text-sm font-semibold">
				{t("external_auth_provider_access_title")}
			</h3>
			<div className="mt-4 space-y-4">
				<div className="space-y-2">
					<div className="flex items-center gap-2">
						<Switch
							id="external-auth-provider-enabled"
							checked={form.enabled}
							onCheckedChange={(value) => onFieldChange("enabled", value)}
						/>
						<Label htmlFor="external-auth-provider-enabled">
							{t("external_auth_provider_enabled")}
						</Label>
					</div>
					<p className="text-xs text-muted-foreground">
						{t("external_auth_provider_enabled_desc")}
					</p>
				</div>
				<div className="space-y-2">
					<div className="flex items-center gap-2">
						<Switch
							id="external-auth-provider-auto-provision"
							checked={form.autoProvisionEnabled}
							onCheckedChange={(value) =>
								onFieldChange("autoProvisionEnabled", value)
							}
						/>
						<Label htmlFor="external-auth-provider-auto-provision">
							{t("external_auth_provider_auto_provision")}
						</Label>
					</div>
					<p className="text-xs text-muted-foreground">
						{t("external_auth_provider_auto_provision_desc")}
					</p>
				</div>
			</div>
		</section>
	);
}

interface ExternalAuthConnectionTestPanelProps {
	disabled: boolean;
	onTestConnection: () => Promise<boolean>;
	testResult: string | null;
}

export function ExternalAuthConnectionTestPanel({
	disabled,
	onTestConnection,
	testResult,
}: ExternalAuthConnectionTestPanelProps) {
	const { t } = useTranslation("admin");

	return (
		<div className="min-w-0 space-y-2 md:col-span-2">
			<div className="flex min-w-0 flex-wrap items-center gap-3">
				<TestConnectionButton disabled={disabled} onTest={onTestConnection} />
				{testResult ? (
					<p className="min-w-0 flex-1 text-sm text-emerald-700 dark:text-emerald-300">
						{testResult}
					</p>
				) : null}
			</div>
			<p className="text-xs text-muted-foreground">
				{t("external_auth_provider_test_scope_hint")}
			</p>
		</div>
	);
}

interface ExternalAuthSummaryPanelProps {
	currentCallbackUrl: string;
	legacyCallbackUrl: string;
	unifiedCallbackUrl: string;
	form: ExternalAuthProviderFormData;
	isCreate: boolean;
	providerKind: ExternalAuthProviderKind;
	providerKinds: AdminExternalAuthProviderKindInfo[];
	selectedKind: AdminExternalAuthProviderKindInfo | null;
}

export function ExternalAuthSummaryPanel({
	currentCallbackUrl,
	legacyCallbackUrl,
	unifiedCallbackUrl,
	form,
	providerKind,
	providerKinds,
	selectedKind,
}: ExternalAuthSummaryPanelProps) {
	const { t } = useTranslation("admin");
	const providerKindLabel = kindDisplayName(t, providerKind, providerKinds);
	const summaryConnection = formConnectionSummary(form, selectedKind);
	const summaryClaims = formClaimSummary(form, selectedKind);
	const isGitHub = isGitHubProviderKind(selectedKind ?? providerKind);
	const isGoogle = isGoogleProviderKind(selectedKind ?? providerKind);
	const isMicrosoft = isMicrosoftProviderKind(selectedKind ?? providerKind);
	const isQq = isQqProviderKind(selectedKind ?? providerKind);

	return (
		<section>
			<h3 className="text-sm font-semibold">
				{t("external_auth_provider_summary_title")}
			</h3>
			<dl className="mt-4 space-y-3 text-sm">
				<div>
					<dt className="text-xs text-muted-foreground">
						{t("external_auth_provider_type")}
					</dt>
					<dd className="mt-1 text-xs font-medium">{providerKindLabel}</dd>
				</div>
				<div>
					<dt className="text-xs text-muted-foreground">
						{t("external_auth_provider_icon_url")}
					</dt>
					<dd className="mt-1 break-words text-xs">
						{providerIconSummary(form)}
					</dd>
				</div>
				<div>
					<dt className="text-xs text-muted-foreground">
						{t("external_auth_provider_primary_endpoint")}
					</dt>
					<dd className="mt-1 break-words text-xs">{summaryConnection}</dd>
				</div>
				{isGitHub ? (
					<div className="rounded-lg bg-background/60 p-3">
						<dt className="text-xs font-medium">
							{t("external_auth_provider_github_email_title")}
						</dt>
						<dd className="mt-1 text-xs leading-5 text-muted-foreground">
							{t("external_auth_provider_github_email_desc")}
						</dd>
					</div>
				) : null}
				{isGoogle ? (
					<div className="rounded-lg bg-background/60 p-3">
						<dt className="text-xs font-medium">
							{t("external_auth_provider_google_email_title")}
						</dt>
						<dd className="mt-1 text-xs leading-5 text-muted-foreground">
							{t("external_auth_provider_google_email_desc")}
						</dd>
					</div>
				) : null}
				{isMicrosoft ? (
					<div className="rounded-lg bg-background/60 p-3">
						<dt className="text-xs font-medium">
							{t("external_auth_provider_microsoft_email_title")}
						</dt>
						<dd className="mt-1 text-xs leading-5 text-muted-foreground">
							{t("external_auth_provider_microsoft_email_desc")}
						</dd>
					</div>
				) : null}
				{isQq ? (
					<div className="rounded-lg bg-background/60 p-3">
						<dt className="text-xs font-medium">
							{t("external_auth_provider_qq_email_title")}
						</dt>
						<dd className="mt-1 text-xs leading-5 text-muted-foreground">
							{t("external_auth_provider_qq_email_desc")}
						</dd>
					</div>
				) : null}
				<div>
					<dt className="text-xs text-muted-foreground">
						{t("external_auth_provider_claims")}
					</dt>
					<dd className="mt-1 break-words text-xs">{summaryClaims}</dd>
				</div>
				<div>
					<dt className="text-xs text-muted-foreground">
						{t("external_auth_provider_scopes")}
					</dt>
					<dd className="mt-1 break-words text-xs">
						{form.scopes.trim() || defaultScopesForKind(selectedKind)}
					</dd>
				</div>
				<div>
					<dt className="text-xs text-muted-foreground">
						{t("external_auth_provider_allowed_domains")}
					</dt>
					<dd className="mt-1 text-xs">
						{parseAllowedDomains(form.allowedDomains).join(", ") ||
							t("external_auth_provider_allowed_domains_all")}
					</dd>
				</div>
				<div>
					<dt className="text-xs text-muted-foreground">
						{t("external_auth_provider_authoritative_domains")}
					</dt>
					<dd className="mt-1 text-xs">
						{parseAllowedDomains(form.authoritativeDomains).join(", ") ||
							t("external_auth_provider_authoritative_domains_none")}
					</dd>
				</div>
				{isMicrosoft ? (
					<div>
						<dt className="text-xs text-muted-foreground">
							{t("external_auth_provider_trusted_tenant")}
						</dt>
						<dd className="mt-1 break-all font-mono text-xs">
							{form.trustedTenant.trim() || "-"}
						</dd>
					</div>
				) : null}
				<div>
					<dt className="text-xs text-muted-foreground">
						{t("external_auth_provider_callback_url")}
					</dt>
					<dd className="mt-1 break-all font-mono text-xs">
						{currentCallbackUrl || "-"}
					</dd>
				</div>
				<div>
					<dt className="text-xs text-muted-foreground">
						{t("external_auth_provider_unified_callback_url")}
					</dt>
					<dd className="mt-1 break-all font-mono text-xs">
						{unifiedCallbackUrl || "-"}
					</dd>
				</div>
				<div>
					<dt className="text-xs text-muted-foreground">
						{t("external_auth_provider_legacy_callback_url")}
					</dt>
					<dd className="mt-1 break-all font-mono text-xs">
						{legacyCallbackUrl || "-"}
					</dd>
				</div>
			</dl>
		</section>
	);
}

interface ExternalAuthProviderKindPanelProps {
	form: ExternalAuthProviderFormData;
	onProviderKindChange: (kind: ExternalAuthProviderKind) => void;
	providerKinds: AdminExternalAuthProviderKindInfo[];
}

export function ExternalAuthProviderKindPanel({
	form,
	onProviderKindChange,
	providerKinds,
}: ExternalAuthProviderKindPanelProps) {
	const { t } = useTranslation("admin");
	const selectedKind =
		providerKinds.find((kind) => kind.kind === form.providerKind) ??
		providerKinds[0] ??
		null;

	return (
		<div className="grid gap-6 lg:grid-cols-[17rem_minmax(0,1fr)]">
			<div className="space-y-1 rounded-xl bg-muted/30 p-2">
				{providerKinds.map((kind) => (
					<button
						type="button"
						key={kind.kind}
						aria-pressed={form.providerKind === kind.kind}
						onClick={() => onProviderKindChange(kind.kind)}
						className={cn(
							"flex w-full items-center gap-3 rounded-lg px-3 py-2.5 text-left transition-colors hover:bg-background/70 focus-visible:outline-none focus-visible:ring-3 focus-visible:ring-ring/30",
							form.providerKind === kind.kind
								? "bg-background text-foreground shadow-xs"
								: "text-muted-foreground",
						)}
					>
						<div className="flex size-9 shrink-0 items-center justify-center rounded-lg bg-white shadow-xs ring-1 ring-black/5">
							<ExternalAuthProviderIcon
								kind={kind.kind}
								className="max-h-6 max-w-6"
							/>
						</div>
						<span className="min-w-0 flex-1 truncate text-sm font-medium">
							{kindDisplayName(t, kind.kind, providerKinds)}
						</span>
						{form.providerKind === kind.kind ? (
							<Icon name="Check" className="size-4 shrink-0 text-primary" />
						) : null}
					</button>
				))}
			</div>

			{selectedKind ? (
				<section
					key={selectedKind.kind}
					className="animate-in fade-in slide-in-from-right-2 flex min-h-72 flex-col justify-center px-1 py-4 duration-200 motion-reduce:animate-none sm:px-4"
				>
					<div className="flex items-start gap-5">
						<div className="flex size-16 shrink-0 items-center justify-center rounded-xl bg-white shadow-sm ring-1 ring-black/5">
							<ExternalAuthProviderIcon
								kind={selectedKind.kind}
								className="max-h-10 max-w-10"
							/>
						</div>
						<div className="min-w-0 space-y-2">
							<div className="flex flex-wrap items-center gap-2">
								<h3 className="text-lg font-semibold">
									{kindDisplayName(t, selectedKind.kind, providerKinds)}
								</h3>
								<Badge variant="secondary">
									{selectedKind.protocol.toUpperCase()}
								</Badge>
							</div>
							<p className="max-w-2xl text-sm leading-6 text-muted-foreground">
								{kindDescription(t, selectedKind)}
							</p>
						</div>
					</div>
					<div className="mt-7 grid gap-x-8 gap-y-4 sm:grid-cols-2">
						<ProviderKindCapability
							enabled={selectedKind.supports_discovery}
							label={t("external_auth_provider_capability_discovery")}
						/>
						<ProviderKindCapability
							enabled={selectedKind.supports_pkce}
							label={t("external_auth_provider_capability_pkce")}
						/>
						<ProviderKindCapability
							enabled={selectedKind.manual_endpoint_configuration_supported}
							label={t("external_auth_provider_capability_manual_endpoints")}
						/>
						<ProviderKindCapability
							enabled={selectedKind.supports_email_verified_claim}
							label={t("external_auth_provider_capability_verified_email")}
						/>
					</div>
				</section>
			) : null}
		</div>
	);
}

function ProviderKindCapability({
	enabled,
	label,
}: {
	enabled: boolean;
	label: string;
}) {
	return (
		<div className="flex items-center gap-2 text-sm">
			<Icon
				name={enabled ? "Check" : "Minus"}
				className={cn(
					"size-4 shrink-0",
					enabled ? "text-emerald-600" : "text-muted-foreground/60",
				)}
			/>
			<span className={enabled ? "text-foreground" : "text-muted-foreground"}>
				{label}
			</span>
		</div>
	);
}

interface ExternalAuthProviderIdentityPanelProps {
	connectionMissing: boolean;
	formTouched: boolean;
	currentCallbackUrl: string;
	legacyCallbackUrl: string;
	unifiedCallbackUrl: string;
	form: ExternalAuthProviderFormData;
	identityMissing: boolean;
	isCreate: boolean;
	onCopyCallbackUrl: (value: string) => void;
	onFieldChange: ExternalAuthProviderFieldChange;
	onTestConnection: () => Promise<boolean>;
	provider: AdminExternalAuthProviderInfo | null;
	providerKindLabel: string;
	selectedKind: AdminExternalAuthProviderKindInfo | null;
	showIssuerUrl: boolean;
	showManualEndpoints: boolean;
	testDisabled: boolean;
	testResult: string | null;
}

export function ExternalAuthProviderIdentityPanel({
	connectionMissing,
	formTouched,
	currentCallbackUrl,
	legacyCallbackUrl,
	unifiedCallbackUrl,
	form,
	identityMissing,
	isCreate,
	onCopyCallbackUrl,
	onFieldChange,
	onTestConnection,
	provider,
	providerKindLabel,
	selectedKind,
	showIssuerUrl,
	showManualEndpoints,
	testDisabled,
	testResult,
}: ExternalAuthProviderIdentityPanelProps) {
	const { t } = useTranslation("admin");
	const isMicrosoft = Boolean(selectedKind?.create_defaults.options.microsoft);
	const microsoftTenantOptions = isMicrosoft
		? [
				...MICROSOFT_TENANT_PRESETS.map((value) => ({
					label: t(`external_auth_provider_microsoft_tenant_${value}`),
					value,
				})),
				{
					label: t("external_auth_provider_microsoft_tenant_custom"),
					value: MICROSOFT_CUSTOM_TENANT_MODE,
				},
			]
		: [];
	const callbackModeOptions = [
		{
			label: t("external_auth_provider_callback_mode_unified"),
			value: "unified" as const,
		},
		{
			label: t("external_auth_provider_callback_mode_legacy"),
			value: "legacy" as const,
		},
	];

	return (
		<section className="rounded-xl bg-muted/30 p-5">
			<div className="space-y-1">
				<h3 className="text-sm font-semibold">
					{t("external_auth_provider_identity_title")}
				</h3>
				<p className="text-sm text-muted-foreground">
					{t("external_auth_provider_identity_desc")}
				</p>
			</div>
			<div className="mt-4 grid gap-4 md:grid-cols-2">
				{isCreate ? null : (
					<div className="space-y-2">
						<p className="text-sm font-medium">
							{t("external_auth_provider_type")}
						</p>
						<div className="flex h-9 items-center">
							<Badge variant="outline">{providerKindLabel}</Badge>
						</div>
					</div>
				)}
				<div className={isCreate ? "space-y-2 md:col-span-2" : "space-y-2"}>
					<Label htmlFor="external-auth-provider-display-name">
						{t("external_auth_provider_display_name")}
					</Label>
					<Input
						id="external-auth-provider-display-name"
						value={form.displayName}
						maxLength={128}
						placeholder="Authentik"
						aria-invalid={
							formTouched && !form.displayName.trim() ? true : undefined
						}
						onChange={(event) =>
							onFieldChange("displayName", event.target.value)
						}
					/>
				</div>
				<div className="space-y-2 md:col-span-2">
					<Label htmlFor="external-auth-provider-icon-url">
						{t("external_auth_provider_icon_url")}
					</Label>
					<Input
						id="external-auth-provider-icon-url"
						value={form.iconUrl}
						placeholder="/static/external-auth/acme.svg"
						maxLength={2048}
						onChange={(event) => onFieldChange("iconUrl", event.target.value)}
					/>
					<p className="text-xs text-muted-foreground">
						{t("external_auth_provider_icon_url_hint")}
					</p>
				</div>
				{isMicrosoft ? (
					<div className="space-y-2 md:col-span-2">
						<Label htmlFor="external-auth-provider-microsoft-tenant-mode">
							{t("external_auth_provider_microsoft_tenant")}
						</Label>
						<Select
							items={microsoftTenantOptions}
							value={form.microsoftTenantMode}
							onValueChange={(value) => {
								const tenantMode = value as MicrosoftTenantMode;
								onFieldChange("microsoftTenantMode", tenantMode);
								onFieldChange(
									"microsoftTenant",
									tenantMode === MICROSOFT_CUSTOM_TENANT_MODE ? "" : tenantMode,
								);
							}}
						>
							<SelectTrigger id="external-auth-provider-microsoft-tenant-mode">
								<SelectValue />
							</SelectTrigger>
							<SelectContent>
								{microsoftTenantOptions.map((option) => (
									<SelectItem key={option.value} value={option.value}>
										{option.label}
									</SelectItem>
								))}
							</SelectContent>
						</Select>
						<p className="text-xs text-muted-foreground">
							{t("external_auth_provider_microsoft_tenant_hint")}
						</p>
					</div>
				) : null}
				{isMicrosoft &&
				form.microsoftTenantMode === MICROSOFT_CUSTOM_TENANT_MODE ? (
					<div className="space-y-2 md:col-span-2">
						<Label htmlFor="external-auth-provider-microsoft-custom-tenant">
							{t("external_auth_provider_microsoft_tenant_custom_label")}
						</Label>
						<Input
							id="external-auth-provider-microsoft-custom-tenant"
							value={form.microsoftTenant}
							placeholder="11111111-2222-3333-4444-555555555555"
							maxLength={256}
							aria-invalid={
								formTouched && !form.microsoftTenant.trim() ? true : undefined
							}
							onChange={(event) =>
								onFieldChange("microsoftTenant", event.target.value)
							}
						/>
						<p className="text-xs text-muted-foreground">
							{t("external_auth_provider_microsoft_tenant_custom_hint")}
						</p>
					</div>
				) : null}
				<ExternalAuthConnectionFields
					formTouched={formTouched}
					form={form}
					onFieldChange={onFieldChange}
					provider={provider}
					selectedKind={selectedKind}
					showIssuerUrl={showIssuerUrl}
					showManualEndpoints={showManualEndpoints}
				/>
				<ExternalAuthConnectionTestPanel
					disabled={testDisabled}
					onTestConnection={onTestConnection}
					testResult={testResult}
				/>
				{isCreate && formTouched && (identityMissing || connectionMissing) ? (
					<p className="text-xs text-destructive md:col-span-2">
						{t("external_auth_provider_required")}
					</p>
				) : null}
				<div className="min-w-0 space-y-2 md:col-span-2">
					<Label>{t("external_auth_provider_callback_url")}</Label>
					<CallbackUrlField
						value={currentCallbackUrl}
						onCopy={onCopyCallbackUrl}
					/>
					<p className="text-xs text-muted-foreground">
						{t("external_auth_provider_callback_url_hint")}
					</p>
					{isCreate ? null : (
						<div className="mt-4 space-y-2">
							<Label htmlFor="external-auth-provider-callback-mode">
								{t("external_auth_provider_callback_mode")}
							</Label>
							<Select
								items={callbackModeOptions}
								value={form.callbackMode}
								onValueChange={(value) => {
									if (value === "legacy" || value === "unified") {
										onFieldChange("callbackMode", value);
									}
								}}
							>
								<SelectTrigger id="external-auth-provider-callback-mode">
									<SelectValue />
								</SelectTrigger>
								<SelectContent>
									{callbackModeOptions.map((option) => (
										<SelectItem key={option.value} value={option.value}>
											{option.label}
										</SelectItem>
									))}
								</SelectContent>
							</Select>
							<p className="text-xs text-muted-foreground">
								{t("external_auth_provider_callback_mode_hint", {
									legacy: legacyCallbackUrl,
									unified: unifiedCallbackUrl,
								})}
							</p>
						</div>
					)}
				</div>
			</div>
		</section>
	);
}

function GitHubClaimInfoPanel() {
	const { t } = useTranslation("admin");

	return (
		<div className="md:col-span-2 rounded-lg bg-background/60 p-4">
			<p className="text-sm font-medium">
				{t("external_auth_provider_github_claims_title")}
			</p>
			<p className="mt-1 text-xs leading-5 text-muted-foreground">
				{t("external_auth_provider_github_claims_desc")}
			</p>
			<dl className="mt-3 grid gap-2 text-xs sm:grid-cols-2">
				<div>
					<dt className="text-muted-foreground">
						{t("external_auth_provider_subject_claim")}
					</dt>
					<dd className="font-mono">{GITHUB_CLAIMS.subjectClaim}</dd>
				</div>
				<div>
					<dt className="text-muted-foreground">
						{t("external_auth_provider_username_claim")}
					</dt>
					<dd className="font-mono">{GITHUB_CLAIMS.usernameClaim}</dd>
				</div>
				<div>
					<dt className="text-muted-foreground">
						{t("external_auth_provider_display_name_claim")}
					</dt>
					<dd className="font-mono">{GITHUB_CLAIMS.displayNameClaim}</dd>
				</div>
				<div>
					<dt className="text-muted-foreground">
						{t("external_auth_provider_email_claim")}
					</dt>
					<dd className="font-mono">{GITHUB_CLAIMS.emailClaim}</dd>
				</div>
			</dl>
		</div>
	);
}

function GoogleClaimInfoPanel() {
	const { t } = useTranslation("admin");

	return (
		<div className="md:col-span-2 rounded-lg bg-background/60 p-4">
			<p className="text-sm font-medium">
				{t("external_auth_provider_google_claims_title")}
			</p>
			<p className="mt-1 text-xs leading-5 text-muted-foreground">
				{t("external_auth_provider_google_claims_desc")}
			</p>
			<dl className="mt-3 grid gap-2 text-xs sm:grid-cols-2">
				<div>
					<dt className="text-muted-foreground">
						{t("external_auth_provider_subject_claim")}
					</dt>
					<dd className="font-mono">{GOOGLE_CLAIMS.subjectClaim}</dd>
				</div>
				<div>
					<dt className="text-muted-foreground">
						{t("external_auth_provider_display_name_claim")}
					</dt>
					<dd className="font-mono">{GOOGLE_CLAIMS.displayNameClaim}</dd>
				</div>
				<div>
					<dt className="text-muted-foreground">
						{t("external_auth_provider_email_claim")}
					</dt>
					<dd className="font-mono">{GOOGLE_CLAIMS.emailClaim}</dd>
				</div>
				<div>
					<dt className="text-muted-foreground">
						{t("external_auth_provider_email_verified_claim")}
					</dt>
					<dd className="font-mono">{GOOGLE_CLAIMS.emailVerifiedClaim}</dd>
				</div>
				<div>
					<dt className="text-muted-foreground">
						{t("external_auth_provider_avatar_url_claim")}
					</dt>
					<dd className="font-mono">{GOOGLE_CLAIMS.avatarUrlClaim}</dd>
				</div>
			</dl>
		</div>
	);
}

function MicrosoftClaimInfoPanel() {
	const { t } = useTranslation("admin");

	return (
		<div className="md:col-span-2 rounded-lg bg-background/60 p-4">
			<p className="text-sm font-medium">
				{t("external_auth_provider_microsoft_claims_title")}
			</p>
			<p className="mt-1 text-xs leading-5 text-muted-foreground">
				{t("external_auth_provider_microsoft_claims_desc")}
			</p>
			<dl className="mt-3 grid gap-2 text-xs sm:grid-cols-2">
				<div>
					<dt className="text-muted-foreground">
						{t("external_auth_provider_subject_claim")}
					</dt>
					<dd className="font-mono">{MICROSOFT_CLAIMS.subjectClaim}</dd>
				</div>
				<div>
					<dt className="text-muted-foreground">
						{t("external_auth_provider_display_name_claim")}
					</dt>
					<dd className="font-mono">{MICROSOFT_CLAIMS.displayNameClaim}</dd>
				</div>
				<div>
					<dt className="text-muted-foreground">
						{t("external_auth_provider_email_claim")}
					</dt>
					<dd className="font-mono">{MICROSOFT_CLAIMS.emailClaim}</dd>
				</div>
			</dl>
		</div>
	);
}

function QqClaimInfoPanel() {
	const { t } = useTranslation("admin");

	return (
		<div className="md:col-span-2 rounded-lg bg-background/60 p-4">
			<p className="text-sm font-medium">
				{t("external_auth_provider_qq_claims_title")}
			</p>
			<p className="mt-1 text-xs leading-5 text-muted-foreground">
				{t("external_auth_provider_qq_claims_desc")}
			</p>
			<dl className="mt-3 grid gap-2 text-xs sm:grid-cols-2">
				<div>
					<dt className="text-muted-foreground">
						{t("external_auth_provider_subject_claim")}
					</dt>
					<dd className="font-mono">{QQ_CLAIMS.subjectClaim}</dd>
				</div>
				<div>
					<dt className="text-muted-foreground">
						{t("external_auth_provider_display_name_claim")}
					</dt>
					<dd className="font-mono">{QQ_CLAIMS.displayNameClaim}</dd>
				</div>
				<div>
					<dt className="text-muted-foreground">
						{t("external_auth_provider_email_claim")}
					</dt>
					<dd className="font-mono">{QQ_CLAIMS.emailClaim}</dd>
				</div>
			</dl>
		</div>
	);
}

interface ExternalAuthProviderRulesPanelProps {
	form: ExternalAuthProviderFormData;
	onFieldChange: ExternalAuthProviderFieldChange;
	selectedKind: AdminExternalAuthProviderKindInfo | null;
}

export function ExternalAuthProviderRulesPanel({
	form,
	onFieldChange,
	selectedKind,
}: ExternalAuthProviderRulesPanelProps) {
	const { t } = useTranslation("admin");
	const isGitHub = isGitHubProviderKind(selectedKind);
	const isGoogle = isGoogleProviderKind(selectedKind);
	const isMicrosoft = isMicrosoftProviderKind(selectedKind);
	const isQq = isQqProviderKind(selectedKind);

	return (
		<section className="rounded-xl bg-muted/30 p-5">
			<div className="space-y-1">
				<h3 className="text-sm font-semibold">
					{t("external_auth_provider_rules_title")}
				</h3>
				<p className="text-sm text-muted-foreground">
					{t("external_auth_provider_rules_desc")}
				</p>
			</div>
			<div className="mt-4 grid gap-4 md:grid-cols-2">
				<div className="space-y-2 md:col-span-2">
					<Label htmlFor="external-auth-provider-scopes">
						{t("external_auth_provider_scopes")}
					</Label>
					<Input
						id="external-auth-provider-scopes"
						value={form.scopes}
						placeholder={defaultScopesForKind(selectedKind)}
						onChange={(event) => onFieldChange("scopes", event.target.value)}
					/>
					<p className="text-xs text-muted-foreground">
						{t("external_auth_provider_scopes_hint")}
					</p>
				</div>
				<div className="space-y-2 md:col-span-2">
					<Label htmlFor="external-auth-provider-allowed-domains">
						{t("external_auth_provider_allowed_domains")}
					</Label>
					<Input
						id="external-auth-provider-allowed-domains"
						value={form.allowedDomains}
						placeholder="example.com, example.org"
						onChange={(event) =>
							onFieldChange("allowedDomains", event.target.value)
						}
					/>
					<p className="text-xs text-muted-foreground">
						{t("external_auth_provider_allowed_domains_hint")}
					</p>
				</div>
				<div className="space-y-2 md:col-span-2">
					<Label htmlFor="external-auth-provider-authoritative-domains">
						{t("external_auth_provider_authoritative_domains")}
					</Label>
					<Input
						id="external-auth-provider-authoritative-domains"
						value={form.authoritativeDomains}
						placeholder="example.com"
						onChange={(event) =>
							onFieldChange("authoritativeDomains", event.target.value)
						}
					/>
					<p className="text-xs text-muted-foreground">
						{t("external_auth_provider_authoritative_domains_hint")}
					</p>
				</div>
				{isMicrosoft ? (
					<div className="space-y-2 md:col-span-2">
						<Label htmlFor="external-auth-provider-trusted-tenant">
							{t("external_auth_provider_trusted_tenant")}
						</Label>
						<Input
							id="external-auth-provider-trusted-tenant"
							value={form.trustedTenant}
							placeholder="00000000-0000-0000-0000-000000000000"
							onChange={(event) =>
								onFieldChange("trustedTenant", event.target.value)
							}
						/>
						<p className="text-xs text-muted-foreground">
							{t("external_auth_provider_trusted_tenant_hint")}
						</p>
					</div>
				) : null}
				{isGitHub ? (
					<GitHubClaimInfoPanel />
				) : isGoogle ? (
					<GoogleClaimInfoPanel />
				) : isMicrosoft ? (
					<MicrosoftClaimInfoPanel />
				) : isQq ? (
					<QqClaimInfoPanel />
				) : (
					<ExternalAuthClaimFields
						form={form}
						onFieldChange={onFieldChange}
						selectedKind={selectedKind}
					/>
				)}
			</div>
		</section>
	);
}
