import {
	useCallback,
	useEffect,
	useMemo,
	useReducer,
	useRef,
	useState,
} from "react";
import { useTranslation } from "react-i18next";
import { useNavigate, useSearchParams } from "react-router-dom";
import { toast } from "sonner";
import {
	connectionRequirementsMissing,
	createPayload,
	DEFAULT_EXTERNAL_AUTH_PAGE_SIZE,
	EXTERNAL_AUTH_PAGE_SIZE_OPTIONS,
	type ExternalAuthCreateStep,
	type ExternalAuthProviderFormData,
	emptyForm,
	formatTestResultSummary,
	formConnectionChanged,
	formFromProvider,
	formFromProviderKind,
	requiredFieldsMissing,
	sortExternalAuthProviderKinds,
	testParamsPayload,
	updatePayload,
} from "@/components/admin/admin-external-auth-page/shared";
import { handleApiError } from "@/hooks/useApiError";
import { useConfirmDialog } from "@/hooks/useConfirmDialog";
import {
	type ManagedListQuerySchema,
	managedPageSizeQueryField,
	useManagedListQueryState,
} from "@/hooks/useManagedListQueryState";
import { usePageTitle } from "@/hooks/usePageTitle";
import { writeTextToClipboard } from "@/lib/clipboard";
import { parsePageSizeOption } from "@/lib/pagination";
import { adminExternalAuthService } from "@/services/adminService";
import type {
	AdminExternalAuthProviderInfo,
	AdminExternalAuthProviderKindInfo,
	ExternalAuthProviderKind,
	ExternalAuthProviderTestResult,
	StringIdCursor,
} from "@/types/api";

type AdminExternalAuthUiState = {
	createStep: number;
	createStepTouched: boolean;
	formTouched: boolean;
	deletingId: number | null;
	editingProvider: AdminExternalAuthProviderInfo | null;
	form: ExternalAuthProviderFormData;
	loading: boolean;
	providerKinds: AdminExternalAuthProviderKindInfo[];
	providers: AdminExternalAuthProviderInfo[];
	submitting: boolean;
	testResult: string | null;
	testingId: number | null;
	total: number;
};

type ManagedExternalAuthQuery = {
	pageSize: (typeof EXTERNAL_AUTH_PAGE_SIZE_OPTIONS)[number];
};

const MANAGED_EXTERNAL_AUTH_QUERY_DEFAULTS = {
	pageSize: DEFAULT_EXTERNAL_AUTH_PAGE_SIZE,
} satisfies ManagedExternalAuthQuery;

const MANAGED_EXTERNAL_AUTH_QUERY_SCHEMA = {
	pageSize: managedPageSizeQueryField(
		EXTERNAL_AUTH_PAGE_SIZE_OPTIONS,
		DEFAULT_EXTERNAL_AUTH_PAGE_SIZE,
	),
} satisfies ManagedListQuerySchema<ManagedExternalAuthQuery>;

type SetExternalAuthFormFieldAction<
	K extends
		keyof ExternalAuthProviderFormData = keyof ExternalAuthProviderFormData,
> = {
	key: K;
	type: "set_form_field";
	value: ExternalAuthProviderFormData[K];
};

type AdminExternalAuthUiAction =
	| { loading: boolean; type: "set_loading" }
	| {
			providerKinds: AdminExternalAuthProviderKindInfo[];
			providers: AdminExternalAuthProviderInfo[];
			total: number;
			type: "providers_loaded";
	  }
	| {
			providerKinds: AdminExternalAuthProviderKindInfo[];
			type: "create_provider_kinds_loaded";
	  }
	| {
			form: ExternalAuthProviderFormData;
			type: "initialize_create";
	  }
	| {
			form: ExternalAuthProviderFormData;
			provider: AdminExternalAuthProviderInfo;
			type: "initialize_edit";
	  }
	| SetExternalAuthFormFieldAction
	| {
			form: ExternalAuthProviderFormData;
			type: "replace_create_form";
	  }
	| { step: number; type: "set_create_step" }
	| { touched: boolean; type: "set_create_step_touched" }
	| { touched: boolean; type: "set_form_touched" }
	| { submitting: boolean; type: "set_submitting" }
	| { id: number | null; type: "set_testing_id" }
	| { id: number | null; type: "set_deleting_id" }
	| { result: string | null; type: "set_test_result" }
	| {
			provider: AdminExternalAuthProviderInfo;
			type: "provider_updated";
	  }
	| {
			providerId: number;
			updatedAt: string;
			type: "provider_timestamp_touched";
	  };

function createInitialAdminExternalAuthUiState(): AdminExternalAuthUiState {
	return {
		createStep: 0,
		createStepTouched: false,
		formTouched: false,
		deletingId: null,
		editingProvider: null,
		form: emptyForm,
		loading: true,
		providerKinds: [],
		providers: [],
		submitting: false,
		testResult: null,
		testingId: null,
		total: 0,
	};
}

function adminExternalAuthUiReducer(
	state: AdminExternalAuthUiState,
	action: AdminExternalAuthUiAction,
): AdminExternalAuthUiState {
	switch (action.type) {
		case "set_loading":
			return { ...state, loading: action.loading };
		case "providers_loaded":
			return {
				...state,
				providerKinds: sortExternalAuthProviderKinds(action.providerKinds),
				providers: action.providers,
				total: action.total,
			};
		case "create_provider_kinds_loaded": {
			const providerKinds = sortExternalAuthProviderKinds(action.providerKinds);
			const nextKind = providerKinds[0];
			return {
				...state,
				form: nextKind ? formFromProviderKind(nextKind) : state.form,
				providerKinds,
			};
		}
		case "initialize_create":
			return {
				...state,
				createStep: 0,
				createStepTouched: false,
				formTouched: false,
				editingProvider: null,
				form: action.form,
				testResult: null,
			};
		case "initialize_edit":
			return {
				...state,
				createStep: 0,
				createStepTouched: false,
				formTouched: false,
				editingProvider: action.provider,
				form: action.form,
				testResult: null,
			};
		case "set_form_field":
			return {
				...state,
				form: {
					...state.form,
					[action.key]: action.value,
				} as ExternalAuthProviderFormData,
				testResult: null,
			};
		case "replace_create_form":
			return {
				...state,
				createStepTouched: false,
				formTouched: false,
				form: action.form,
				testResult: null,
			};
		case "set_form_touched":
			return { ...state, formTouched: action.touched };
		case "set_create_step":
			return {
				...state,
				createStep: Math.max(0, Math.min(action.step, 2)),
				createStepTouched: false,
			};
		case "set_create_step_touched":
			return { ...state, createStepTouched: action.touched };
		case "set_submitting":
			return { ...state, submitting: action.submitting };
		case "set_testing_id":
			return { ...state, testingId: action.id };
		case "set_deleting_id":
			return { ...state, deletingId: action.id };
		case "set_test_result":
			return { ...state, testResult: action.result };
		case "provider_updated":
			return {
				...state,
				editingProvider:
					state.editingProvider?.id === action.provider.id
						? action.provider
						: state.editingProvider,
				form:
					state.editingProvider?.id === action.provider.id
						? formFromProvider(action.provider)
						: state.form,
				providers: state.providers.map((provider) =>
					provider.id === action.provider.id ? action.provider : provider,
				),
			};
		case "provider_timestamp_touched":
			return {
				...state,
				providers: state.providers.map((provider) =>
					provider.id === action.providerId
						? { ...provider, updated_at: action.updatedAt }
						: provider,
				),
			};
	}
}

export type AdminExternalAuthPageVariant = "create" | "detail" | "list";

export function useAdminExternalAuthPageController({
	providerId,
	variant = "list",
}: {
	providerId?: number;
	variant?: AdminExternalAuthPageVariant;
} = {}) {
	const { t } = useTranslation("admin");
	const navigate = useNavigate();
	const [searchParams, setSearchParams] = useSearchParams();
	const { query, setQuery } = useManagedListQueryState({
		defaults: MANAGED_EXTERNAL_AUTH_QUERY_DEFAULTS,
		schema: MANAGED_EXTERNAL_AUTH_QUERY_SCHEMA,
		searchParams,
		setSearchParams,
	});
	const { pageSize } = query;
	const [uiState, dispatchUi] = useReducer(
		adminExternalAuthUiReducer,
		undefined,
		createInitialAdminExternalAuthUiState,
	);
	const {
		createStep,
		createStepTouched,
		formTouched,
		deletingId,
		editingProvider,
		form,
		loading,
		providerKinds,
		providers,
		submitting,
		testResult,
		testingId,
		total,
	} = uiState;
	const initialCreateFormRef = useRef(JSON.stringify(emptyForm));
	usePageTitle(
		variant === "create"
			? t("external_auth_provider_create")
			: variant === "detail"
				? (editingProvider?.display_name ?? t("external_auth_provider_edit"))
				: t("external_auth"),
	);
	const pageKey = String(pageSize);
	const [storedPageState, setStoredPageState] = useState<{
		cursor: StringIdCursor | null;
		history: Array<StringIdCursor | null>;
		key: string;
		nextCursor: StringIdCursor | null;
	}>({ cursor: null, history: [], key: pageKey, nextCursor: null });
	const pageState =
		storedPageState.key === pageKey
			? storedPageState
			: { cursor: null, history: [], key: pageKey, nextCursor: null };
	useEffect(() => {
		setStoredPageState((previous) =>
			previous.key === pageKey
				? previous
				: { cursor: null, history: [], key: pageKey, nextCursor: null },
		);
	}, [pageKey]);
	const selectedKind = useMemo(
		() =>
			providerKinds.find((kind) => kind.kind === form.providerKind) ??
			providerKinds[0] ??
			null,
		[form.providerKind, providerKinds],
	);
	const totalPages = Math.max(1, Math.ceil(total / pageSize));
	const currentPage = pageState.history.length + 1;
	const prevPageDisabled = pageState.history.length === 0;
	const nextPageDisabled = pageState.nextCursor == null;
	const pageSizeOptions = EXTERNAL_AUTH_PAGE_SIZE_OPTIONS.map((size) => ({
		label: t("page_size_option", { count: size }),
		value: String(size),
	}));
	const createSteps: ExternalAuthCreateStep[] = useMemo(
		() => [
			{
				title: t("external_auth_provider_wizard_step_type_title"),
				description: t("external_auth_provider_type_desc"),
			},
			{
				title: t("external_auth_provider_wizard_step_connection_title"),
				description: t("external_auth_provider_wizard_step_connection_desc"),
			},
			{
				title: t("external_auth_provider_wizard_step_rules_title"),
				description: t("external_auth_provider_wizard_step_rules_desc"),
			},
		],
		[t],
	);
	const previousCreateStepRef = useRef(createStep);
	const stepAnimationRef = useRef<{
		direction: "idle" | "forward" | "backward";
		step: number;
	}>({ direction: "idle", step: createStep });
	if (createStep !== previousCreateStepRef.current) {
		stepAnimationRef.current = {
			direction:
				createStep > previousCreateStepRef.current ? "forward" : "backward",
			step: createStep,
		};
	}
	const createStepDirection = stepAnimationRef.current.direction;
	const loadProviders = useCallback(async () => {
		const requestCursor = pageState.cursor;
		try {
			dispatchUi({ loading: true, type: "set_loading" });
			const [kinds, providerList] = await Promise.all([
				adminExternalAuthService.listKinds(),
				adminExternalAuthService.list({
					limit: pageSize,
					after_value: requestCursor?.value,
					after_id: requestCursor?.id,
				}),
			]);
			if (providerList.items.length === 0 && providerList.total > 0) {
				if (pageState.history.length > 0) {
					const previousCursor =
						pageState.history[pageState.history.length - 1] ?? null;
					setStoredPageState({
						cursor: previousCursor,
						history: pageState.history.slice(0, -1),
						key: pageKey,
						nextCursor: null,
					});
					return;
				}
			}
			setStoredPageState((previous) =>
				previous.key === pageKey && previous.cursor === requestCursor
					? {
							...previous,
							nextCursor: providerList.next_cursor ?? null,
						}
					: previous,
			);
			dispatchUi({
				providerKinds: kinds,
				providers: providerList.items,
				total: providerList.total,
				type: "providers_loaded",
			});
		} catch (error) {
			handleApiError(error);
		} finally {
			dispatchUi({ loading: false, type: "set_loading" });
		}
	}, [pageKey, pageSize, pageState.cursor, pageState.history]);

	const goNextPage = () => {
		if (loading || pageState.nextCursor == null) return;
		setStoredPageState({
			cursor: pageState.nextCursor,
			history: [...pageState.history, pageState.cursor],
			key: pageKey,
			nextCursor: null,
		});
	};

	const goPreviousPage = () => {
		if (loading || pageState.history.length === 0) return;
		const previousCursor =
			pageState.history[pageState.history.length - 1] ?? null;
		setStoredPageState({
			cursor: previousCursor,
			history: pageState.history.slice(0, -1),
			key: pageKey,
			nextCursor: null,
		});
	};

	useEffect(() => {
		if (variant === "list") {
			void loadProviders();
			return;
		}

		let cancelled = false;
		dispatchUi({ loading: true, type: "set_loading" });
		const resource =
			variant === "detail" && providerId != null
				? Promise.all([
						adminExternalAuthService.listKinds(),
						adminExternalAuthService.get(providerId),
					]).then(([kinds, provider]) => {
						if (cancelled) return;
						dispatchUi({
							providerKinds: kinds,
							providers: [provider],
							total: 1,
							type: "providers_loaded",
						});
						dispatchUi({
							form: formFromProvider(provider),
							provider,
							type: "initialize_edit",
						});
					})
				: adminExternalAuthService.listKinds().then((kinds) => {
						if (cancelled) return;
						const sortedKinds = sortExternalAuthProviderKinds(kinds);
						const firstKind = sortedKinds[0];
						const initialForm = firstKind
							? formFromProviderKind(firstKind)
							: emptyForm;
						initialCreateFormRef.current = JSON.stringify(initialForm);
						dispatchUi({
							providerKinds: sortedKinds,
							type: "create_provider_kinds_loaded",
						});
						dispatchUi({
							form: initialForm,
							type: "initialize_create",
						});
					});

		void resource
			.catch((error) => {
				if (!cancelled) handleApiError(error);
			})
			.finally(() => {
				if (!cancelled) dispatchUi({ loading: false, type: "set_loading" });
			});
		return () => {
			cancelled = true;
		};
	}, [loadProviders, providerId, variant]);

	useEffect(() => {
		if (variant !== "create" || editingProvider) {
			previousCreateStepRef.current = 0;
			stepAnimationRef.current = { direction: "idle", step: 0 };
			return;
		}
		previousCreateStepRef.current = createStep;
	}, [createStep, editingProvider, variant]);

	const handlePageSizeChange = (value: string | null) => {
		const next = parsePageSizeOption(value, EXTERNAL_AUTH_PAGE_SIZE_OPTIONS);
		if (next == null) return;
		setQuery({ pageSize: next });
	};

	const setField = <K extends keyof ExternalAuthProviderFormData>(
		key: K,
		value: ExternalAuthProviderFormData[K],
	) => {
		dispatchUi({
			key,
			type: "set_form_field",
			value,
		});
	};

	const setProviderKind = (kind: ExternalAuthProviderKind) => {
		if (kind === form.providerKind) {
			return;
		}
		const descriptor = providerKinds.find((item) => item.kind === kind);
		if (!descriptor) return;
		dispatchUi({
			form: formFromProviderKind(descriptor),
			type: "replace_create_form",
		});
	};

	const copyCallbackUrl = async (value: string) => {
		try {
			await writeTextToClipboard(value);
			toast.success(t("core:copied_to_clipboard"));
		} catch {
			toast.error(t("errors:unexpected_error"));
		}
	};

	const navigateBackToProviders = () => {
		navigate("/admin/external-auth", { viewTransition: false });
	};

	const canAdvanceCreateStep = () => {
		if (createStep === 0) return providerKinds.length > 0;
		if (createStep === 1) return !requiredFieldsMissing(form, selectedKind);
		return true;
	};

	const goCreateNext = () => {
		dispatchUi({ touched: true, type: "set_create_step_touched" });
		if (!canAdvanceCreateStep()) return;
		dispatchUi({
			step: Math.min(createStep + 1, createSteps.length - 1),
			type: "set_create_step",
		});
	};

	const goCreateBack = () => {
		dispatchUi({ step: Math.max(createStep - 1, 0), type: "set_create_step" });
	};

	const goCreateStep = (step: number) => {
		dispatchUi({
			step: Math.max(0, Math.min(step, createSteps.length - 1)),
			type: "set_create_step",
		});
	};

	const submitCreateProvider = async () => {
		if (
			submitting ||
			variant !== "create" ||
			editingProvider ||
			createStep < 2
		) {
			return;
		}
		dispatchUi({ touched: true, type: "set_form_touched" });
		if (
			requiredFieldsMissing(form, selectedKind) ||
			providerKinds.length === 0
		) {
			return;
		}
		dispatchUi({ submitting: true, type: "set_submitting" });
		try {
			const created = await adminExternalAuthService.create(
				createPayload(form, selectedKind),
			);
			toast.success(t("external_auth_provider_created"));
			navigate(`/admin/external-auth/${created.id}`, {
				replace: true,
				viewTransition: false,
			});
		} catch (error) {
			handleApiError(error);
		} finally {
			dispatchUi({ submitting: false, type: "set_submitting" });
		}
	};

	const submitEditedProvider = async () => {
		if (submitting || variant !== "detail" || !editingProvider) return;

		dispatchUi({ touched: true, type: "set_form_touched" });
		if (requiredFieldsMissing(form, selectedKind)) return;
		dispatchUi({ submitting: true, type: "set_submitting" });
		try {
			const updated = await adminExternalAuthService.update(
				editingProvider.id,
				updatePayload(form, selectedKind),
			);
			dispatchUi({ provider: updated, type: "provider_updated" });
			toast.success(t("external_auth_provider_updated"));
		} catch (error) {
			handleApiError(error);
		} finally {
			dispatchUi({ submitting: false, type: "set_submitting" });
		}
	};

	const applyTestResult = (
		result: ExternalAuthProviderTestResult,
		options: { touchedProviderId?: number } = {},
	) => {
		dispatchUi({
			result: formatTestResultSummary(t, result),
			type: "set_test_result",
		});
		toast.success(t("external_auth_provider_test_success"));
		if (options.touchedProviderId != null) {
			dispatchUi({
				providerId: options.touchedProviderId,
				type: "provider_timestamp_touched",
				updatedAt: new Date().toISOString(),
			});
		}
	};

	const testFormConnection = async () => {
		dispatchUi({ touched: true, type: "set_form_touched" });
		if (connectionRequirementsMissing(form, selectedKind)) {
			return false;
		}

		try {
			if (
				editingProvider &&
				!formConnectionChanged(form, editingProvider, selectedKind)
			) {
				const result = await adminExternalAuthService.test(editingProvider.id);
				applyTestResult(result, { touchedProviderId: editingProvider.id });
				return true;
			}

			const result = await adminExternalAuthService.testParams(
				testParamsPayload(form, selectedKind),
			);
			applyTestResult(result);
			return true;
		} catch (error) {
			handleApiError(error);
			return false;
		}
	};

	const testProvider = async (provider: AdminExternalAuthProviderInfo) => {
		try {
			dispatchUi({ id: provider.id, type: "set_testing_id" });
			const result = await adminExternalAuthService.test(provider.id);
			applyTestResult(result, { touchedProviderId: provider.id });
		} catch (error) {
			handleApiError(error);
		} finally {
			dispatchUi({ id: null, type: "set_testing_id" });
		}
	};

	const deleteProvider = async (id: number) => {
		try {
			dispatchUi({ id, type: "set_deleting_id" });
			await adminExternalAuthService.delete(id);
			const isLastItemOnPage = providers.length === 1;
			if (isLastItemOnPage && !prevPageDisabled) {
				goPreviousPage();
			} else {
				await loadProviders();
			}
			toast.success(t("external_auth_provider_deleted"));
		} catch (error) {
			handleApiError(error);
		} finally {
			dispatchUi({ id: null, type: "set_deleting_id" });
		}
	};
	const {
		confirmId: deleteId,
		requestConfirm,
		dialogProps,
	} = useConfirmDialog<number>(deleteProvider);
	const deleteProviderName =
		deleteId == null
			? ""
			: (providers.find((provider) => provider.id === deleteId)?.display_name ??
				"");
	const createDirty =
		variant === "create" &&
		!submitting &&
		(createStep > 0 || JSON.stringify(form) !== initialCreateFormRef.current);

	return {
		copyCallbackUrl,
		createDirty,
		createStep,
		createStepDirection,
		createStepTouched,
		createSteps,
		formTouched,
		currentPage,
		goNextPage,
		goPreviousPage,
		deleteProviderName,
		deletingId,
		dialogProps,
		editingProvider,
		form,
		goCreateBack,
		goCreateNext,
		goCreateStep,
		navigateBackToProviders,
		handlePageSizeChange,
		loadProviders,
		loading,
		nextPageDisabled,
		pageSize,
		pageSizeOptions,
		prevPageDisabled,
		providerKinds,
		providers,
		requestConfirm,
		setField,
		setProviderKind,
		submitCreateProvider,
		submitEditedProvider,
		submitting,
		t,
		testFormConnection,
		testProvider,
		testResult,
		testingId,
		total,
		totalPages,
	};
}
