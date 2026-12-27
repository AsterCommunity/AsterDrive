import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { toast } from "sonner";
import {
	getMediaProcessingConfigIssuesFromString,
	MEDIA_PROCESSING_CONFIG_KEY,
} from "@/components/admin/mediaProcessingConfigEditorShared";
import {
	getOfflineDownloadEngineConfigIssuesFromString,
	OFFLINE_DOWNLOAD_ENGINE_REGISTRY_KEY,
} from "@/components/admin/offlineDownloadEngineRegistryShared";
import {
	getPreviewAppsConfigIssuesFromString,
	PREVIEW_APPS_CONFIG_KEY,
} from "@/components/admin/previewAppsConfigEditorShared";
import { executeAdminSettingsAction } from "@/components/admin/settings/adminSettingsActionRegistry";
import {
	buildDraftValues,
	configDraftValueChanged,
	configValueToString,
	configValueToStringArray,
	type DraftValues,
	formatSubcategoryLabel,
	getConfigDescription,
	getConfigIsSensitive,
	getConfigValueType,
	getMailTemplateGroupId,
	getMailTemplateGroupOrderIndex,
	getSubcategoryGroupKey,
	getTimeConfigBaseUnit,
	isNumberType,
	isRedactedConfigValue,
	isSizeConfig,
	isStringEnumSetType,
	isSystemConfigSource,
	type NewCustomDraft,
	normalizeCategory,
	normalizeSubcategory,
	SIZE_DISPLAY_UNITS,
	type SizeDisplayUnitValue,
	type SystemSubcategoryGroup,
	sortConfigsByKey,
	TIME_DISPLAY_UNITS,
	type TimeDisplayUnitValue,
} from "@/components/admin/settings/adminSettingsContentShared";
import { applyAdminSettingsInvalidations } from "@/components/admin/settings/adminSettingsInvalidation";
import { executeAdminSettingsSaveTransaction } from "@/components/admin/settings/adminSettingsSaveTransaction";
import {
	isMailDeliveryConfigReady,
	MAIL_DELIVERY_CONFIG_KEYS,
} from "@/components/admin/settings/mailDeliveryConfigReady";
import { useDialogActivity } from "@/components/ui/dialog-lifecycle";
import { handleApiError } from "@/hooks/useApiError";
import {
	loadAdminConfigSchema,
	loadAdminTemplateVariables,
	readAdminConfigSchemaCache,
	readAdminTemplateVariablesCache,
} from "@/lib/adminConfigMetadataCache";
import {
	convertNumberUnitValueToBaseUnit,
	numberUnitValueIsValid,
} from "@/lib/numberUnit";
import { adminConfigService } from "@/services/adminService";
import type {
	ConfigSchemaItem,
	ConfigVisibility,
	SystemConfig,
	TemplateVariableGroup,
} from "@/types/api";

const CONFIG_PAGE_SIZE = 100;
const CORS_ALLOWED_ORIGINS_KEY = "cors_allowed_origins";
const CORS_ALLOW_CREDENTIALS_KEY = "cors_allow_credentials";
const AUTH_EMAIL_CODE_LOGIN_ENABLED_KEY = "auth_email_code_login_enabled";
const LEGACY_OFFLINE_DOWNLOAD_ENGINE_KEY = "offline_download_engine";

function effectiveDraftValueForConfig(
	config: SystemConfig | undefined,
	value: DraftValues[string] | undefined,
) {
	if (
		config &&
		getConfigIsSensitive(config) &&
		isRedactedConfigValue(config.value) &&
		configValueToString(value).trim() === ""
	) {
		return config.value as DraftValues[string];
	}
	return value;
}

type TranslationFn = (key: string, options?: Record<string, unknown>) => string;

async function loadAllSystemConfigs() {
	const items: SystemConfig[] = [];
	let cursor: number | undefined;
	let total = 0;
	let pageCount = 0;
	let maxPages = Number.POSITIVE_INFINITY;

	do {
		pageCount += 1;
		if (pageCount > maxPages) {
			throw new Error("pagination exceeded max iterations");
		}
		const page = await adminConfigService.list({
			limit: CONFIG_PAGE_SIZE,
			after_id: cursor,
		});
		items.push(...page.items);
		total = page.total;
		maxPages = Math.max(1, Math.ceil(total / CONFIG_PAGE_SIZE)) + 2;
		const nextCursor = page.next_cursor?.id;
		if (nextCursor == null) break;
		if (cursor != null && nextCursor <= cursor) {
			throw new Error("pagination did not make progress");
		}
		cursor = nextCursor;
	} while (items.length < total);

	return items;
}

interface UseAdminSettingsDataProps {
	currentUserEmail: string;
	onPublicSiteUrlChanged: (value: string[] | null | undefined) => void;
	t: TranslationFn;
}

export function useAdminSettingsData({
	currentUserEmail,
	onPublicSiteUrlChanged,
	t,
}: UseAdminSettingsDataProps) {
	const customDraftIdRef = useRef(0);
	const [configs, setConfigs] = useState<SystemConfig[]>([]);
	const [schemas, setSchemas] = useState<ConfigSchemaItem[]>(
		() => readAdminConfigSchemaCache() ?? [],
	);
	const [templateVariableGroups, setTemplateVariableGroups] = useState<
		TemplateVariableGroup[]
	>(() => readAdminTemplateVariablesCache() ?? []);
	const [loading, setLoading] = useState(true);
	const [saving, setSaving] = useState(false);
	const [draftValues, setDraftValues] = useState<DraftValues>({});
	const [customVisibilityDrafts, setCustomVisibilityDrafts] = useState<
		Record<string, ConfigVisibility>
	>({});
	const [displayUnits, setDisplayUnits] = useState<
		Partial<Record<string, TimeDisplayUnitValue | SizeDisplayUnitValue>>
	>({});
	const [deletedCustomKeys, setDeletedCustomKeys] = useState<string[]>([]);
	const [newCustomRows, setNewCustomRows] = useState<NewCustomDraft[]>([]);
	const [expandedSubcategoryGroups, setExpandedSubcategoryGroups] = useState<
		Record<string, boolean>
	>({});
	const [expandedTemplateGroups, setExpandedTemplateGroups] = useState<
		Record<string, boolean>
	>({});
	const [testEmailDialogOpen, setTestEmailDialogOpen] = useState(false);
	const [activeTemplateVariableGroupCode, setActiveTemplateVariableGroupCode] =
		useState<string | null>(null);
	const [testEmailTarget, setTestEmailTarget] = useState("");
	const [sendingTestEmail, setSendingTestEmail] = useState(false);

	const resetEditableState = useCallback((nextConfigs: SystemConfig[]) => {
		setDraftValues(buildDraftValues(nextConfigs));
		setCustomVisibilityDrafts({});
		setDisplayUnits({});
		setDeletedCustomKeys([]);
		setNewCustomRows([]);
	}, []);

	const openTestEmailDialog = useCallback(() => {
		setSendingTestEmail(false);
		setTestEmailTarget(currentUserEmail);
		setTestEmailDialogOpen(true);
	}, [currentUserEmail]);

	const isTestEmailCurrent = useDialogActivity(undefined, testEmailDialogOpen);
	const handleSendTestEmail = useCallback(async () => {
		setSendingTestEmail(true);
		try {
			const targetEmail = testEmailTarget.trim() || currentUserEmail.trim();
			await executeAdminSettingsAction(
				{
					actionId: "send_test_email",
					targetEmail: targetEmail || undefined,
				},
				{ configs, draftValues, schemas },
			);
			toast.success(
				targetEmail
					? t("mail_test_email_sent", { email: targetEmail })
					: t("mail_test_email_sent_default"),
			);
			if (isTestEmailCurrent()) setTestEmailDialogOpen(false);
		} catch (error) {
			if (isTestEmailCurrent()) handleApiError(error);
		} finally {
			if (isTestEmailCurrent()) setSendingTestEmail(false);
		}
	}, [
		configs,
		currentUserEmail,
		draftValues,
		schemas,
		t,
		testEmailTarget,
		isTestEmailCurrent,
	]);

	const handleBuildWopiDiscoveryPreviewConfig = useCallback(
		async ({
			discoveryUrl,
			value,
		}: {
			discoveryUrl: string;
			value: string;
		}) => {
			try {
				const response = await executeAdminSettingsAction(
					{
						actionId: "build_wopi_discovery_preview_config",
						discoveryUrl,
						value,
					},
					{ configs, draftValues, schemas },
				);
				toast.success(t("preview_apps_wopi_discovery_success"));
				return response.value ?? value;
			} catch (error) {
				handleApiError(error);
				throw error;
			}
		},
		[configs, draftValues, schemas, t],
	);

	const handleTestMediaProcessingAction = useCallback(
		async (
			actionId: "test_vips_cli" | "test_ffmpeg_cli" | "test_ffprobe_cli",
			value: string,
		) => {
			try {
				const response = await executeAdminSettingsAction(
					{ actionId, value },
					{ configs, draftValues, schemas },
				);
				toast.success(response.message);
			} catch (error) {
				handleApiError(error);
				throw error;
			}
		},
		[configs, draftValues, schemas],
	);

	const handleTestVipsCliCommand = useCallback(
		(value: string) => handleTestMediaProcessingAction("test_vips_cli", value),
		[handleTestMediaProcessingAction],
	);

	const handleTestFfmpegCliCommand = useCallback(
		(value: string) =>
			handleTestMediaProcessingAction("test_ffmpeg_cli", value),
		[handleTestMediaProcessingAction],
	);

	const handleTestFfprobeCliCommand = useCallback(
		(value: string) =>
			handleTestMediaProcessingAction("test_ffprobe_cli", value),
		[handleTestMediaProcessingAction],
	);

	const handleTestAria2Rpc = useCallback(
		async (value: string) => {
			try {
				const response = await executeAdminSettingsAction(
					{ actionId: "test_aria2_rpc", value },
					{ configs, draftValues, schemas },
				);
				toast.success(response.message);
			} catch (error) {
				handleApiError(error);
				throw error;
			}
		},
		[configs, draftValues, schemas],
	);

	const load = useCallback(
		async (options?: { showLoading?: boolean }) => {
			const showLoading = options?.showLoading ?? true;

			try {
				if (showLoading) {
					setLoading(true);
				}
				const [cfgs, schemaList, nextTemplateVariableGroups] =
					await Promise.all([
						loadAllSystemConfigs(),
						loadAdminConfigSchema(),
						loadAdminTemplateVariables().catch((error) => {
							handleApiError(error);
							return [];
						}),
					]);
				setConfigs(cfgs);
				resetEditableState(cfgs);
				setSchemas(schemaList);
				setTemplateVariableGroups(nextTemplateVariableGroups);
			} catch (error) {
				handleApiError(error);
			} finally {
				if (showLoading) {
					setLoading(false);
				}
			}
		},
		[resetEditableState],
	);

	useEffect(() => {
		void load();
	}, [load]);

	const schemaMap = useMemo(() => {
		const map = new Map<string, ConfigSchemaItem>();
		for (const schema of schemas) {
			map.set(schema.key, schema);
		}
		return map;
	}, [schemas]);

	const resolveSchemaTranslation = useCallback(
		(translationKey: string | undefined, fallback?: string) => {
			if (!translationKey) {
				return fallback;
			}

			const translated = t(translationKey);
			return translated === translationKey ? fallback : translated;
		},
		[t],
	);

	const getSystemConfigLabel = useCallback(
		(config: SystemConfig) => {
			const schema = schemaMap.get(config.key);
			return (
				resolveSchemaTranslation(schema?.label_i18n_key, config.key) ??
				config.key
			);
		},
		[resolveSchemaTranslation, schemaMap],
	);

	const getSystemConfigDescription = useCallback(
		(config: SystemConfig) => {
			const schema = schemaMap.get(config.key);
			const fallback = schema?.description || getConfigDescription(config);
			return resolveSchemaTranslation(schema?.description_i18n_key, fallback);
		},
		[resolveSchemaTranslation, schemaMap],
	);

	const getSystemConfigSchema = useCallback(
		(config: SystemConfig) => schemaMap.get(config.key),
		[schemaMap],
	);

	const getSystemConfigSchemas = useCallback(() => schemas, [schemas]);

	const mailTemplateVariableGroups = useMemo(
		() =>
			[...templateVariableGroups]
				.filter((group) => group.category === "mail.template")
				.sort(
					(left, right) =>
						getMailTemplateGroupOrderIndex(left.template_code) -
							getMailTemplateGroupOrderIndex(right.template_code) ||
						left.template_code.localeCompare(right.template_code),
				),
		[templateVariableGroups],
	);

	const activeTemplateVariableGroup = useMemo(
		() =>
			activeTemplateVariableGroupCode
				? (mailTemplateVariableGroups.find(
						(group) => group.template_code === activeTemplateVariableGroupCode,
					) ?? null)
				: null,
		[activeTemplateVariableGroupCode, mailTemplateVariableGroups],
	);

	const getTemplateVariableGroupLabel = useCallback(
		(group: TemplateVariableGroup) =>
			resolveSchemaTranslation(
				group.label_i18n_key,
				formatSubcategoryLabel(group.template_code),
			) ?? formatSubcategoryLabel(group.template_code),
		[resolveSchemaTranslation],
	);

	const getTemplateVariableLabel = useCallback(
		(variable: TemplateVariableGroup["variables"][number]) =>
			resolveSchemaTranslation(variable.label_i18n_key, variable.token) ??
			variable.token,
		[resolveSchemaTranslation],
	);

	const getTemplateVariableDescription = useCallback(
		(variable: TemplateVariableGroup["variables"][number]) =>
			resolveSchemaTranslation(variable.description_i18n_key),
		[resolveSchemaTranslation],
	);

	const openTemplateVariablesDialog = useCallback((config: SystemConfig) => {
		setActiveTemplateVariableGroupCode(getMailTemplateGroupId(config.key));
	}, []);

	const systemConfigs = useMemo(() => {
		const hasOfflineDownloadRegistry = configs.some(
			(config) =>
				isSystemConfigSource(config.source) &&
				config.key === OFFLINE_DOWNLOAD_ENGINE_REGISTRY_KEY,
		);

		return configs
			.filter(
				(config) =>
					isSystemConfigSource(config.source) &&
					!(
						hasOfflineDownloadRegistry &&
						config.key === LEGACY_OFFLINE_DOWNLOAD_ENGINE_KEY
					),
			)
			.sort(sortConfigsByKey);
	}, [configs]);

	const customConfigs = useMemo(
		() =>
			configs
				.filter((config) => !isSystemConfigSource(config.source))
				.sort(sortConfigsByKey),
		[configs],
	);

	const systemGroups = useMemo(() => {
		const groups: Record<string, SystemConfig[]> = {};

		for (const config of systemConfigs) {
			const category = normalizeCategory(config.category);
			if (!groups[category]) {
				groups[category] = [];
			}
			groups[category].push(config);
		}

		return groups;
	}, [systemConfigs]);

	const systemCategories = useMemo(
		() => Object.keys(systemGroups),
		[systemGroups],
	);

	const systemSubcategoryGroups = useMemo(() => {
		const groups: Record<string, SystemSubcategoryGroup[]> = {};

		for (const category of systemCategories) {
			const grouped = new Map<string, SystemSubcategoryGroup>();

			for (const config of systemGroups[category] ?? []) {
				const subcategory = normalizeSubcategory(config.category);
				const groupKey = getSubcategoryGroupKey(category, subcategory);
				const existingGroup = grouped.get(groupKey);
				if (existingGroup) {
					existingGroup.configs.push(config);
					continue;
				}

				grouped.set(groupKey, {
					category,
					subcategory,
					configs: [config],
				});
			}

			groups[category] = Array.from(grouped.values()).sort((left, right) => {
				if (!left.subcategory && !right.subcategory) return 0;
				if (!left.subcategory) return -1;
				if (!right.subcategory) return 1;
				return left.subcategory.localeCompare(right.subcategory);
			});
		}

		return groups;
	}, [systemCategories, systemGroups]);

	const deletedCustomKeySet = useMemo(
		() => new Set(deletedCustomKeys),
		[deletedCustomKeys],
	);

	const visibleCustomConfigs = useMemo(
		() =>
			customConfigs.filter((config) => !deletedCustomKeySet.has(config.key)),
		[customConfigs, deletedCustomKeySet],
	);

	const deletedCustomConfigs = useMemo(
		() => customConfigs.filter((config) => deletedCustomKeySet.has(config.key)),
		[customConfigs, deletedCustomKeySet],
	);

	const activeNewCustomRows = useMemo(
		() =>
			newCustomRows.filter(
				(row) => row.key.trim().length > 0 || row.value.trim().length > 0,
			),
		[newCustomRows],
	);

	const configsByKey = useMemo(
		() => new Map(configs.map((config) => [config.key, config] as const)),
		[configs],
	);

	const newCustomRowErrors = useMemo(() => {
		const errors = new Map<string, string>();
		const keyCounts = new Map<string, number>();

		for (const row of activeNewCustomRows) {
			const trimmedKey = row.key.trim();
			if (!trimmedKey) continue;
			keyCounts.set(trimmedKey, (keyCounts.get(trimmedKey) ?? 0) + 1);
		}

		const existingKeys = new Set(
			visibleCustomConfigs.map((config) => config.key),
		);

		for (const row of activeNewCustomRows) {
			const trimmedKey = row.key.trim();
			if (!trimmedKey) {
				errors.set(row.id, t("custom_config_key_required"));
				continue;
			}
			if (
				existingKeys.has(trimmedKey) ||
				(keyCounts.get(trimmedKey) ?? 0) > 1
			) {
				errors.set(row.id, t("custom_config_key_duplicate"));
			}
		}

		return errors;
	}, [activeNewCustomRows, t, visibleCustomConfigs]);

	const changedExistingConfigs = useMemo(
		() =>
			configs.filter((config) => {
				if (deletedCustomKeySet.has(config.key)) {
					return false;
				}
				const valueChanged = configDraftValueChanged(
					config,
					draftValues[config.key] ?? (config.value as DraftValues[string]),
				);
				const visibilityChanged =
					!isSystemConfigSource(config.source) &&
					Object.hasOwn(customVisibilityDrafts, config.key) &&
					customVisibilityDrafts[config.key] !==
						((config.visibility as ConfigVisibility | undefined) ?? "private");
				return valueChanged || visibilityChanged;
			}),
		[configs, customVisibilityDrafts, deletedCustomKeySet, draftValues],
	);

	const previewAppsValidationIssues = useMemo(() => {
		const config = configs.find((item) => item.key === PREVIEW_APPS_CONFIG_KEY);
		if (!config) {
			return [];
		}

		return getPreviewAppsConfigIssuesFromString(
			configValueToString(
				draftValues[config.key] ?? (config.value as DraftValues[string]),
			),
		);
	}, [configs, draftValues]);

	const mediaProcessingValidationIssues = useMemo(() => {
		const config = configs.find(
			(item) => item.key === MEDIA_PROCESSING_CONFIG_KEY,
		);
		if (!config) {
			return [];
		}

		return getMediaProcessingConfigIssuesFromString(
			configValueToString(
				draftValues[config.key] ?? (config.value as DraftValues[string]),
			),
		);
	}, [configs, draftValues]);

	const offlineDownloadEngineValidationIssues = useMemo(() => {
		const config = configs.find(
			(item) => item.key === OFFLINE_DOWNLOAD_ENGINE_REGISTRY_KEY,
		);
		if (!config) {
			return [];
		}

		return getOfflineDownloadEngineConfigIssuesFromString(
			configValueToString(
				draftValues[config.key] ?? (config.value as DraftValues[string]),
			),
		);
	}, [configs, draftValues]);

	const getDraftValueForKey = useCallback(
		(key: string) => {
			const config = configsByKey.get(key);
			return effectiveDraftValueForConfig(
				config,
				draftValues[key] ?? (config?.value as DraftValues[string]),
			);
		},
		[configsByKey, draftValues],
	);

	const configValidationErrors = useMemo(() => {
		const errors = new Map<string, string>();
		const allowedOrigins = configValueToStringArray(
			getDraftValueForKey(CORS_ALLOWED_ORIGINS_KEY),
		).map((origin) => origin.trim());
		const allowCredentials =
			configValueToString(
				getDraftValueForKey(CORS_ALLOW_CREDENTIALS_KEY),
			).trim() === "true";
		const emailCodeLoginEnabled =
			configValueToString(
				getDraftValueForKey(AUTH_EMAIL_CODE_LOGIN_ENABLED_KEY),
			).trim() === "true";

		if (allowCredentials && allowedOrigins.includes("*")) {
			const message = t("cors_wildcard_credentials_validation_error");
			errors.set(CORS_ALLOWED_ORIGINS_KEY, message);
			errors.set(CORS_ALLOW_CREDENTIALS_KEY, message);
		}

		if (
			emailCodeLoginEnabled &&
			!isMailDeliveryConfigReady(getDraftValueForKey)
		) {
			errors.set(
				AUTH_EMAIL_CODE_LOGIN_ENABLED_KEY,
				t("email_code_mfa_mail_config_required"),
			);
		}

		for (const config of configs) {
			if (isNumberType(getConfigValueType(config))) {
				const draftValue = configValueToString(getDraftValueForKey(config.key));
				if (draftValue.trim() && !numberUnitValueIsValid(draftValue)) {
					errors.set(config.key, t("settings_number_invalid_value"));
				}
				const displayUnitValue = displayUnits[config.key];
				const units = isSizeConfig(config)
					? SIZE_DISPLAY_UNITS
					: TIME_DISPLAY_UNITS[getTimeConfigBaseUnit(config) ?? "seconds"];
				const displayUnit = units.find(
					(unit) => unit.value === displayUnitValue,
				);
				if (
					draftValue.trim() &&
					displayUnit &&
					convertNumberUnitValueToBaseUnit(draftValue, displayUnit) === null
				) {
					errors.set(config.key, t("settings_number_invalid_value"));
				}
			}

			if (!isStringEnumSetType(getConfigValueType(config))) {
				continue;
			}
			const schema = schemaMap.get(config.key);
			const options = schema?.options ?? [];
			const allowedValues = new Set(options.map((option) => option.value));
			const selectedValues = configValueToStringArray(
				getDraftValueForKey(config.key),
			);
			const seen = new Set<string>();
			const invalidValue = selectedValues.find((value) => {
				if (seen.has(value)) {
					return true;
				}
				seen.add(value);
				return !allowedValues.has(value);
			});
			if (invalidValue) {
				errors.set(
					config.key,
					t("settings_enum_set_invalid_value", { value: invalidValue }),
				);
			}
		}

		return errors;
	}, [configs, displayUnits, getDraftValueForKey, schemaMap, t]);

	const changedCount =
		changedExistingConfigs.length +
		deletedCustomConfigs.length +
		activeNewCustomRows.length;
	const hasValidationError =
		newCustomRowErrors.size > 0 ||
		previewAppsValidationIssues.length > 0 ||
		mediaProcessingValidationIssues.length > 0 ||
		offlineDownloadEngineValidationIssues.length > 0 ||
		configValidationErrors.size > 0;
	const hasUnsavedChanges = changedCount > 0;
	const hasAnyConfig = configs.length > 0;
	const validationMessage =
		configValidationErrors.values().next().value ??
		(mediaProcessingValidationIssues.length > 0
			? t("media_processing_validation_error")
			: offlineDownloadEngineValidationIssues.length > 0
				? t("offline_download_engine_validation_error")
				: previewAppsValidationIssues.length > 0
					? t("preview_apps_validation_error")
					: newCustomRowErrors.size > 0
						? t("custom_config_validation_error")
						: undefined);

	const getDraftValue = useCallback(
		(config: SystemConfig) =>
			draftValues[config.key] ?? (config.value as DraftValues[string]),
		[draftValues],
	);

	const getCustomVisibilityDraft = useCallback(
		(config: SystemConfig) =>
			customVisibilityDrafts[config.key] ??
			(config.visibility as ConfigVisibility | undefined) ??
			"private",
		[customVisibilityDrafts],
	);

	const getDraftValueByKey = useCallback(
		(key: string) => {
			if (Object.hasOwn(draftValues, key)) {
				return draftValues[key];
			}
			return configsByKey.get(key)?.value as DraftValues[string] | undefined;
		},
		[configsByKey, draftValues],
	);

	const updateDraftValue = useCallback(
		(key: string, value: DraftValues[string]) => {
			setDraftValues((previous) => {
				const next = { ...previous, [key]: value };
				const readNextValue = (lookupKey: string) => {
					const config = configsByKey.get(lookupKey);
					if (Object.hasOwn(next, lookupKey)) {
						return effectiveDraftValueForConfig(config, next[lookupKey]);
					}
					return config?.value as DraftValues[string] | undefined;
				};

				if (
					MAIL_DELIVERY_CONFIG_KEYS.has(key) &&
					configsByKey.has(AUTH_EMAIL_CODE_LOGIN_ENABLED_KEY) &&
					!isMailDeliveryConfigReady(readNextValue)
				) {
					next[AUTH_EMAIL_CODE_LOGIN_ENABLED_KEY] = "false";
				}

				return next;
			});
		},
		[configsByKey],
	);

	const updateCustomVisibilityDraft = useCallback(
		(key: string, visibility: ConfigVisibility) => {
			setCustomVisibilityDrafts((previous) => ({
				...previous,
				[key]: visibility,
			}));
		},
		[],
	);

	const toggleSubcategoryGroup = useCallback(
		(groupKey: string, nextExpanded: boolean) => {
			setExpandedSubcategoryGroups((previous) => ({
				...previous,
				[groupKey]: nextExpanded,
			}));
		},
		[],
	);

	const toggleTemplateGroup = useCallback(
		(groupKey: string, nextExpanded: boolean) => {
			setExpandedTemplateGroups((previous) => ({
				...previous,
				[groupKey]: nextExpanded,
			}));
		},
		[],
	);

	const discardChanges = useCallback(() => {
		resetEditableState(configs);
	}, [configs, resetEditableState]);

	const appendCustomDraftRow = useCallback(() => {
		customDraftIdRef.current += 1;
		setNewCustomRows((previous) => [
			...previous,
			{
				id: `new-custom-${customDraftIdRef.current}`,
				key: "",
				value: "",
				visibility: "private",
			},
		]);
	}, []);

	const updateNewCustomRow = useCallback(
		(id: string, field: keyof Omit<NewCustomDraft, "id">, value: string) => {
			setNewCustomRows((previous) =>
				previous.map((row) =>
					row.id === id ? { ...row, [field]: value } : row,
				),
			);
		},
		[],
	);

	const removeNewCustomRow = useCallback((id: string) => {
		setNewCustomRows((previous) => previous.filter((row) => row.id !== id));
	}, []);

	const markCustomDeleted = useCallback((key: string) => {
		setDeletedCustomKeys((previous) =>
			previous.includes(key) ? previous : [...previous, key],
		);
	}, []);

	const restoreDeletedCustom = useCallback((key: string) => {
		setDeletedCustomKeys((previous) => previous.filter((item) => item !== key));
	}, []);

	const handleSaveAll = useCallback(async () => {
		if (saving || hasValidationError || !hasUnsavedChanges) {
			return;
		}

		try {
			setSaving(true);
			const { invalidationTargets, nextConfigs, nextPublicSiteUrl } =
				await executeAdminSettingsSaveTransaction({
					activeNewCustomRows,
					changedExistingConfigs,
					configs,
					deletedCustomConfigs,
					getCustomVisibilityDraft,
					getDraftValue,
					schemas,
				});
			setConfigs(nextConfigs);
			resetEditableState(nextConfigs);
			if (Array.isArray(nextPublicSiteUrl)) {
				onPublicSiteUrlChanged(nextPublicSiteUrl);
			}
			applyAdminSettingsInvalidations(invalidationTargets);
			toast.success(t("settings_saved"));
		} catch (error) {
			handleApiError(error);
			try {
				await load({ showLoading: false });
			} catch (reloadError) {
				handleApiError(reloadError);
			}
		} finally {
			setSaving(false);
		}
	}, [
		activeNewCustomRows,
		changedExistingConfigs,
		configs,
		deletedCustomConfigs,
		getDraftValue,
		getCustomVisibilityDraft,
		hasUnsavedChanges,
		hasValidationError,
		load,
		onPublicSiteUrlChanged,
		resetEditableState,
		schemas,
		saving,
		t,
	]);

	return {
		activeTemplateVariableGroup,
		activeTemplateVariableGroupCode,
		appendCustomDraftRow,
		changedCount,
		configValidationErrors,
		configs,
		deletedCustomConfigs,
		displayUnits,
		discardChanges,
		expandedSubcategoryGroups,
		expandedTemplateGroups,
		getDraftValue,
		getDraftValueByKey,
		getCustomVisibilityDraft,
		getSystemConfigDescription,
		getSystemConfigLabel,
		getSystemConfigSchema,
		getSystemConfigSchemas,
		getTemplateVariableDescription,
		getTemplateVariableGroupLabel,
		getTemplateVariableLabel,
		handleBuildWopiDiscoveryPreviewConfig,
		handleTestAria2Rpc,
		handleTestFfmpegCliCommand,
		handleTestFfprobeCliCommand,
		handleSaveAll,
		handleSendTestEmail,
		handleTestVipsCliCommand,
		hasAnyConfig,
		hasUnsavedChanges,
		hasValidationError,
		loading,
		markCustomDeleted,
		newCustomRowErrors,
		newCustomRows,
		openTemplateVariablesDialog,
		openTestEmailDialog,
		previewAppsValidationIssues,
		removeNewCustomRow,
		restoreDeletedCustom,
		saving,
		setActiveTemplateVariableGroupCode,
		setDisplayUnits,
		setTestEmailDialogOpen,
		setTestEmailTarget,
		sendingTestEmail,
		systemCategories,
		systemGroups,
		systemSubcategoryGroups,
		testEmailDialogOpen,
		testEmailTarget,
		toggleSubcategoryGroup,
		toggleTemplateGroup,
		updateCustomVisibilityDraft,
		updateDraftValue,
		updateNewCustomRow,
		validationMessage,
		visibleCustomConfigs,
	};
}
