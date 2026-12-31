import type { FormEvent } from "react";
import { useEffect, useMemo, useState } from "react";
import { useTranslation } from "react-i18next";
import { useNavigate, useSearchParams } from "react-router-dom";
import { toast } from "sonner";
import { AdminPagination } from "@/components/admin/AdminPagination";
import { CreateUserDialog } from "@/components/admin/admin-users-page/CreateUserDialog";
import { GeneratedPasswordDialog } from "@/components/admin/admin-users-page/GeneratedPasswordDialog";
import { InviteUserDialog } from "@/components/admin/admin-users-page/InviteUserDialog";
import {
	UsersTableHeader,
	UsersTableRow,
} from "@/components/admin/admin-users-page/UsersTable";
import { UsersToolbar } from "@/components/admin/admin-users-page/UsersToolbar";
import { AdminTableList } from "@/components/common/AdminTableList";
import { ConfirmDialog } from "@/components/common/ConfirmDialog";
import { AdminLayout } from "@/components/layout/AdminLayout";
import { AdminPageHeader } from "@/components/layout/AdminPageHeader";
import { AdminPageShell } from "@/components/layout/AdminPageShell";
import { Button } from "@/components/ui/button";
import { useDialogActivity } from "@/components/ui/dialog-lifecycle";
import { Icon } from "@/components/ui/icon";
import { handleApiError } from "@/hooks/useApiError";
import { useConfirmDialog } from "@/hooks/useConfirmDialog";
import { useManagedAdminList } from "@/hooks/useManagedAdminList";
import {
	type ManagedListQuerySchema,
	managedPageSizeQueryField,
	managedSortByQueryField,
	managedSortOrderQueryField,
	managedStringQueryField,
	useManagedListQueryState,
} from "@/hooks/useManagedListQueryState";
import { usePageTitle } from "@/hooks/usePageTitle";
import { usePendingAction } from "@/hooks/usePendingAction";
import { usePendingId } from "@/hooks/usePendingId";
import { loadAdminPolicyGroupLookup } from "@/lib/adminPolicyGroupLookup";
import { writeTextToClipboard } from "@/lib/clipboard";
import { ADMIN_CONTROL_HEIGHT_CLASS } from "@/lib/constants";
import { runWhenIdle } from "@/lib/idleTask";
import { parsePageSizeOption, type SortOrder } from "@/lib/pagination";
import { emailSchema, passwordSchema, usernameSchema } from "@/lib/validation";
import { adminUserService } from "@/services/adminService";
import type { AdminUserSortBy } from "@/types/adminSort";
import type {
	AdminUserInvitationInfo,
	CreateUserInvitationRequest,
	CreateUserReq,
	StringIdCursor,
	UserEmailStanding,
	UserInfo,
	UserRole,
	UserStatus,
} from "@/types/api";

interface GeneratedCreatePassword {
	password: string;
	username: string;
}

type CreateUserTextField = "email" | "password" | "username";

const USER_PAGE_SIZE_OPTIONS = [10, 20, 50] as const;
const DEFAULT_USER_PAGE_SIZE = 20 as const;
const USER_SORT_BY_OPTIONS = [
	"id",
	"username",
	"email",
	"role",
	"status",
	"storage_used",
	"storage_quota",
	"created_at",
	"updated_at",
] as const satisfies readonly AdminUserSortBy[];
const DEFAULT_USER_SORT_BY = "created_at" as const satisfies AdminUserSortBy;
const DEFAULT_USER_SORT_ORDER = "desc" as const satisfies SortOrder;

const USER_EMAIL_STANDINGS = [
	"awaiting_activation",
	"unchecked",
	"assumed",
	"proven",
] as const satisfies readonly UserEmailStanding[];

type ManagedUserQuery = {
	keyword: string;
	pageSize: (typeof USER_PAGE_SIZE_OPTIONS)[number];
	role: "__all__" | UserRole;
	sortBy: AdminUserSortBy;
	sortOrder: SortOrder;
	standing: "__all__" | UserEmailStanding;
	status: "__all__" | UserStatus;
};

function parseRoleSearchParam(value: string | null): "__all__" | UserRole {
	return value === "admin" || value === "user" ? value : "__all__";
}

function parseStatusSearchParam(value: string | null): "__all__" | UserStatus {
	return value === "active" || value === "disabled" ? value : "__all__";
}

function parseStandingSearchParam(
	value: string | null,
): "__all__" | UserEmailStanding {
	return (
		USER_EMAIL_STANDINGS.find((standing) => standing === value) ?? "__all__"
	);
}

const MANAGED_USER_QUERY_DEFAULTS = {
	keyword: "",
	pageSize: DEFAULT_USER_PAGE_SIZE,
	role: "__all__",
	sortBy: DEFAULT_USER_SORT_BY,
	sortOrder: DEFAULT_USER_SORT_ORDER,
	standing: "__all__",
	status: "__all__",
} satisfies ManagedUserQuery;

const MANAGED_USER_QUERY_SCHEMA = {
	keyword: managedStringQueryField({ key: "keyword" }),
	pageSize: managedPageSizeQueryField(
		USER_PAGE_SIZE_OPTIONS,
		DEFAULT_USER_PAGE_SIZE,
	),
	role: {
		keys: ["role"],
		parse: (searchParams) => parseRoleSearchParam(searchParams.get("role")),
		serialize: (value) => (value !== "__all__" ? value : undefined),
	},
	sortBy: managedSortByQueryField(USER_SORT_BY_OPTIONS, DEFAULT_USER_SORT_BY),
	sortOrder: managedSortOrderQueryField(DEFAULT_USER_SORT_ORDER),
	standing: {
		keys: ["standing"],
		parse: (searchParams) =>
			parseStandingSearchParam(searchParams.get("standing")),
		serialize: (value) => (value !== "__all__" ? value : undefined),
	},
	status: {
		keys: ["status"],
		parse: (searchParams) => parseStatusSearchParam(searchParams.get("status")),
		serialize: (value) => (value !== "__all__" ? value : undefined),
	},
} satisfies ManagedListQuerySchema<ManagedUserQuery>;

export default function AdminUsersPage() {
	const { t } = useTranslation("admin");
	usePageTitle(t("users"));
	const navigate = useNavigate();
	const [searchParams, setSearchParams] = useSearchParams();
	const { query, setQuery } = useManagedListQueryState({
		defaults: MANAGED_USER_QUERY_DEFAULTS,
		schema: MANAGED_USER_QUERY_SCHEMA,
		searchParams,
		setSearchParams,
	});
	const {
		keyword: debouncedKeyword,
		pageSize,
		role: roleFilter,
		sortBy,
		sortOrder,
		standing: standingFilter,
		status: statusFilter,
	} = query;
	const [keyword, setKeyword] = useState(debouncedKeyword);
	const [createDialogOpen, setCreateDialogOpen] = useState(false);
	const [createErrors, setCreateErrors] = useState<Partial<CreateUserReq>>({});
	const [createForm, setCreateForm] = useState<CreateUserReq>({
		username: "",
		email: "",
		password: "",
		must_change_password: false,
	});
	const [generatedCreatePassword, setGeneratedCreatePassword] =
		useState<GeneratedCreatePassword | null>(null);
	const [inviteDialogOpen, setInviteDialogOpen] = useState(false);
	const [inviting, setInviting] = useState(false);
	const [inviteErrors, setInviteErrors] = useState<
		Partial<CreateUserInvitationRequest>
	>({});
	const [inviteForm, setInviteForm] = useState<CreateUserInvitationRequest>({
		email: "",
	});
	const [createdInvitation, setCreatedInvitation] =
		useState<AdminUserInvitationInfo | null>(null);

	useEffect(() => {
		if (keyword === debouncedKeyword) {
			return;
		}
		const timer = window.setTimeout(() => {
			setQuery({ keyword });
		}, 300);
		return () => window.clearTimeout(timer);
	}, [debouncedKeyword, keyword, setQuery]);

	useEffect(() => {
		setKeyword((current) =>
			current === debouncedKeyword ? current : debouncedKeyword,
		);
	}, [debouncedKeyword]);

	useEffect(() => {
		return runWhenIdle(() => {
			void loadAdminPolicyGroupLookup().catch(() => undefined);
		});
	}, []);

	const {
		currentPage,
		goNextPage,
		goPreviousPage,
		items: users,
		loading,
		nextPageDisabled,
		prevPageDisabled,
		reload: reloadUsers,
		setItems: setUsers,
		setTotal,
		total,
		totalPages,
	} = useManagedAdminList<UserInfo, ManagedUserQuery, StringIdCursor>({
		loadPage: (query, cursor) =>
			adminUserService.list({
				limit: query.pageSize,
				after_value: cursor?.value,
				after_id: cursor?.id,
				keyword: query.keyword.trim() || undefined,
				role: query.role === "__all__" ? undefined : query.role,
				standing: query.standing === "__all__" ? undefined : query.standing,
				status: query.status === "__all__" ? undefined : query.status,
				sort_by: query.sortBy,
				sort_order: query.sortOrder,
			}),
		query,
	});
	const { pendingId: deletingUserId, runWithPending: runWithDeletingUser } =
		usePendingId<number>();
	const { pending: creating, runWithPending: runWithCreatingUser } =
		usePendingAction();

	const activeFilterCount =
		(debouncedKeyword.trim().length > 0 ? 1 : 0) +
		(roleFilter !== "__all__" ? 1 : 0) +
		(standingFilter !== "__all__" ? 1 : 0) +
		(statusFilter !== "__all__" ? 1 : 0);
	const hasServerFilters = activeFilterCount > 0;

	const resetFilters = () => {
		setKeyword("");
		setQuery({
			keyword: "",
			role: "__all__",
			standing: "__all__",
			status: "__all__",
		});
	};

	const handlePageSizeChange = (value: string | null) => {
		const next = parsePageSizeOption(value, USER_PAGE_SIZE_OPTIONS);
		if (next == null) return;
		setQuery({ pageSize: next });
	};

	const handleKeywordChange = (value: string) => {
		setKeyword(value);
	};

	const handleRoleFilterChange = (value: string | null) => {
		if (!value) return;
		setQuery({ role: value as "__all__" | UserRole });
	};

	const handleStatusFilterChange = (value: string | null) => {
		if (!value) return;
		setQuery({ status: value as "__all__" | UserStatus });
	};

	const handleStandingFilterChange = (value: string | null) => {
		if (!value) return;
		setQuery({ standing: value as "__all__" | UserEmailStanding });
	};

	const handleSortChange = (
		nextSortBy: AdminUserSortBy,
		nextOrder: SortOrder,
	) => {
		setQuery({ sortBy: nextSortBy, sortOrder: nextOrder });
	};

	const resetCreateForm = () => {
		setCreateForm({
			username: "",
			email: "",
			password: "",
			must_change_password: false,
		});
		setCreateErrors({});
	};

	const validateCreateField = (field: CreateUserTextField, value: string) => {
		const schema =
			field === "username"
				? usernameSchema
				: field === "email"
					? emailSchema
					: passwordSchema;
		const result = schema.safeParse(value);
		setCreateErrors((prev) => {
			if (result.success) {
				const next = { ...prev };
				delete next[field];
				return next;
			}
			return { ...prev, [field]: result.error.issues[0]?.message ?? "" };
		});
	};

	const validateCreateForm = () => {
		const nextErrors: Partial<CreateUserReq> = {};
		const usernameResult = usernameSchema.safeParse(createForm.username.trim());
		if (!usernameResult.success) {
			nextErrors.username = usernameResult.error.issues[0]?.message ?? "";
		}
		const emailResult = emailSchema.safeParse(createForm.email.trim());
		if (!emailResult.success) {
			nextErrors.email = emailResult.error.issues[0]?.message ?? "";
		}
		const trimmedCreatePassword = (createForm.password ?? "").trim();
		if (trimmedCreatePassword.length > 0) {
			const passwordResult = passwordSchema.safeParse(trimmedCreatePassword);
			if (!passwordResult.success) {
				nextErrors.password = passwordResult.error.issues[0]?.message ?? "";
			}
		}
		setCreateErrors(nextErrors);
		return Object.keys(nextErrors).length === 0;
	};

	const handleCreateFormChange = (
		key: keyof CreateUserReq,
		value: boolean | string,
	) => {
		setCreateForm((prev) => ({ ...prev, [key]: value }));
	};

	const copyGeneratedPassword = async () => {
		if (!generatedCreatePassword?.password) {
			return;
		}
		try {
			await writeTextToClipboard(generatedCreatePassword.password);
			toast.success(t("core:copied_to_clipboard"));
		} catch (error) {
			handleApiError(error);
		}
	};

	const resetInviteForm = () => {
		setInviteForm({ email: "" });
		setInviteErrors({});
		setCreatedInvitation(null);
	};

	const validateInviteField = (
		field: keyof CreateUserInvitationRequest,
		value: string,
	) => {
		const result = emailSchema.safeParse(value);
		setInviteErrors((prev) => {
			if (result.success) {
				const next = { ...prev };
				delete next[field];
				return next;
			}
			return { ...prev, [field]: result.error.issues[0]?.message ?? "" };
		});
	};

	const validateInviteForm = () => {
		const nextErrors: Partial<CreateUserInvitationRequest> = {};
		const emailResult = emailSchema.safeParse(inviteForm.email.trim());
		if (!emailResult.success) {
			nextErrors.email = emailResult.error.issues[0]?.message ?? "";
		}
		setInviteErrors(nextErrors);
		return Object.keys(nextErrors).length === 0;
	};

	const handleInviteFormChange = (
		key: keyof CreateUserInvitationRequest,
		value: string,
	) => {
		setInviteForm((prev) => ({ ...prev, [key]: value }));
		if (createdInvitation) {
			setCreatedInvitation(null);
		}
	};

	const isCreateCurrent = useDialogActivity(undefined, createDialogOpen);
	const isInviteCurrent = useDialogActivity(undefined, inviteDialogOpen);
	const handleCreateUser = async (event: FormEvent<HTMLFormElement>) => {
		event.preventDefault();
		if (!validateCreateForm()) return;
		try {
			const result = await runWithCreatingUser(async () => {
				const trimmedCreatePassword = (createForm.password ?? "").trim();
				const password = trimmedCreatePassword || undefined;
				const result = await adminUserService.create({
					username: createForm.username.trim(),
					email: createForm.email.trim(),
					password,
					must_change_password: createForm.must_change_password,
				});
				toast.success(t("user_created"));
				if (isCreateCurrent()) {
					setCreateDialogOpen(false);
					resetCreateForm();
				}
				if (result.generated_password) {
					setGeneratedCreatePassword({
						password: result.generated_password,
						username: result.user.username,
					});
				}
				await reloadUsers();
			});
			if (!result.entered) return;
		} catch (e) {
			if (isCreateCurrent()) handleApiError(e);
		}
	};

	const handleInviteUser = async (event: FormEvent<HTMLFormElement>) => {
		event.preventDefault();
		if (!validateInviteForm()) return;
		try {
			setInviting(true);
			const invitation = await adminUserService.createInvitation({
				email: inviteForm.email.trim(),
			});
			if (isInviteCurrent()) {
				setCreatedInvitation(invitation);
				setInviteForm({ email: invitation.email ?? "" });
			}
			toast.success(t("invitation_created"));
		} catch (e) {
			if (isInviteCurrent()) handleApiError(e);
		} finally {
			if (isInviteCurrent()) setInviting(false);
		}
	};

	const deleteUser = async (id: number) => {
		await runWithDeletingUser(id, async () => {
			try {
				const deleted = await adminUserService.delete(id);
				const isLastItemOnPage = users.length === 1;
				if (isLastItemOnPage && !prevPageDisabled) {
					goPreviousPage();
				} else {
					setUsers((prev) => prev.filter((u) => u.id !== id));
					setTotal((prev) => Math.max(0, prev - 1));
				}
				toast.success(t("user_deleted_named", { username: deleted.username }));
			} catch (e) {
				handleApiError(e);
			}
		});
	};
	const {
		confirmId: deleteUserId,
		requestConfirm: requestDeleteUserConfirm,
		dialogProps: deleteDialogProps,
	} = useConfirmDialog<number>(async (id) => {
		if (id !== 1) {
			await deleteUser(id);
		}
	});

	const deleteTargetUser = useMemo(
		() => users.find((user) => user.id === deleteUserId) ?? null,
		[users, deleteUserId],
	);
	const roleFilterOptions = [
		{ label: t("all_roles"), value: "__all__" },
		{ label: t("role_admin"), value: "admin" },
		{ label: t("role_user"), value: "user" },
	] satisfies ReadonlyArray<{ label: string; value: string }>;
	const statusFilterOptions = [
		{ label: t("all_statuses"), value: "__all__" },
		{ label: t("core:active"), value: "active" },
		{ label: t("core:disabled_status"), value: "disabled" },
	] satisfies ReadonlyArray<{ label: string; value: string }>;
	const standingFilterOptions = [
		{ label: t("all_standings"), value: "__all__" },
		{ label: t("standing_awaiting_activation"), value: "awaiting_activation" },
		{ label: t("standing_unchecked"), value: "unchecked" },
		{ label: t("standing_assumed"), value: "assumed" },
		{ label: t("standing_proven"), value: "proven" },
	] satisfies ReadonlyArray<{ label: string; value: string }>;
	const pageSizeOptions = USER_PAGE_SIZE_OPTIONS.map((size) => ({
		label: t("page_size_option", { count: size }),
		value: String(size),
	}));
	const usersEmptyIcon = <Icon name="ListBullets" className="size-10" />;
	const usersFilteredEmptyAction = (
		<Button variant="outline" onClick={resetFilters}>
			{t("clear_filters")}
		</Button>
	);
	const usersTableHeader = (
		<UsersTableHeader
			sortBy={sortBy}
			sortOrder={sortOrder}
			onSortChange={handleSortChange}
		/>
	);
	const usersPagination = (
		<AdminPagination
			total={total}
			currentPage={currentPage}
			totalPages={totalPages}
			pageSize={String(pageSize)}
			pageSizeOptions={pageSizeOptions}
			onPageSizeChange={handlePageSizeChange}
			prevDisabled={prevPageDisabled}
			nextDisabled={nextPageDisabled}
			onPrevious={goPreviousPage}
			onNext={goNextPage}
		/>
	);

	return (
		<AdminLayout>
			<AdminPageShell>
				<AdminPageHeader
					className="px-0 md:px-0"
					title={t("users")}
					description={t("users_intro")}
					actions={
						<>
							<Button
								variant="outline"
								size="sm"
								className={ADMIN_CONTROL_HEIGHT_CLASS}
								onClick={() => setInviteDialogOpen(true)}
							>
								<Icon name="EnvelopeSimple" className="mr-1 size-4" />
								{t("invite_user")}
							</Button>
							<Button
								variant="outline"
								size="sm"
								className={ADMIN_CONTROL_HEIGHT_CLASS}
								onClick={() => navigate("/admin/users/invitations")}
							>
								<Icon name="ListBullets" className="mr-1 size-4" />
								{t("invitation_records")}
							</Button>
							<Button
								size="sm"
								className={ADMIN_CONTROL_HEIGHT_CLASS}
								onClick={() => {
									resetCreateForm();
									setCreateDialogOpen(true);
								}}
							>
								<Icon name="Plus" className="mr-1 size-4" />
								{t("new_user")}
							</Button>
							<Button
								variant="outline"
								size="sm"
								className={ADMIN_CONTROL_HEIGHT_CLASS}
								onClick={() => void reloadUsers()}
								disabled={loading}
							>
								<Icon
									name={loading ? "Spinner" : "ArrowsClockwise"}
									className={`mr-1 size-3.5 ${loading ? "animate-spin" : ""}`}
								/>
								{t("core:refresh")}
							</Button>
						</>
					}
					toolbar={
						<UsersToolbar
							activeFilterCount={activeFilterCount}
							keyword={keyword}
							roleFilter={roleFilter}
							roleFilterOptions={roleFilterOptions}
							standingFilter={standingFilter}
							standingFilterOptions={standingFilterOptions}
							statusFilter={statusFilter}
							statusFilterOptions={statusFilterOptions}
							onKeywordChange={handleKeywordChange}
							onResetFilters={resetFilters}
							onRoleFilterChange={handleRoleFilterChange}
							onStandingFilterChange={handleStandingFilterChange}
							onStatusFilterChange={handleStatusFilterChange}
						/>
					}
				/>
				<AdminTableList
					frameless
					loading={loading}
					items={users}
					columns={7}
					rows={6}
					emptyIcon={usersEmptyIcon}
					emptyTitle={t("no_users")}
					filtered={hasServerFilters}
					filteredEmptyTitle={t("no_filtered_users")}
					filteredEmptyDescription={t("no_filtered_users_desc")}
					filteredEmptyAction={usersFilteredEmptyAction}
					headerRow={usersTableHeader}
					pagination={usersPagination}
					renderRow={(user) => (
						<UsersTableRow
							key={user.id}
							deletingUserId={deletingUserId}
							onDeleteUser={requestDeleteUserConfirm}
							onOpenUserDetail={(userId) =>
								navigate(`/admin/users/${userId}`, {
									viewTransition: false,
								})
							}
							user={user}
						/>
					)}
				/>
			</AdminPageShell>
			<CreateUserDialog
				open={createDialogOpen}
				onOpenChange={(open) => {
					setCreateDialogOpen(open);
					if (!open && !creating) {
						resetCreateForm();
					}
				}}
				form={createForm}
				createErrors={createErrors}
				creating={creating}
				onFieldChange={handleCreateFormChange}
				onFieldValidate={validateCreateField}
				onSubmit={handleCreateUser}
			/>
			<GeneratedPasswordDialog
				open={generatedCreatePassword !== null}
				password={generatedCreatePassword?.password ?? null}
				username={generatedCreatePassword?.username ?? ""}
				onCopy={() => void copyGeneratedPassword()}
				onOpenChange={(open) => {
					if (!open) {
						setGeneratedCreatePassword(null);
					}
				}}
			/>
			<InviteUserDialog
				open={inviteDialogOpen}
				onOpenChange={(open) => {
					setInviteDialogOpen(open);
					if (!open && !inviting) {
						resetInviteForm();
					}
				}}
				form={inviteForm}
				errors={inviteErrors}
				inviting={inviting}
				createdInvitation={createdInvitation}
				onFieldChange={handleInviteFormChange}
				onFieldValidate={validateInviteField}
				onSubmit={handleInviteUser}
			/>
			<ConfirmDialog
				{...deleteDialogProps}
				title={t("delete_user")}
				description={
					deleteTargetUser?.id === 1
						? t("initial_admin_delete_blocked")
						: t("confirm_force_delete")
				}
				confirmLabel={t("core:delete")}
				variant="destructive"
			/>
		</AdminLayout>
	);
}
