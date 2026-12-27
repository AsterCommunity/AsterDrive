import {
	act,
	fireEvent,
	render,
	screen,
	waitFor,
} from "@testing-library/react";
import { cloneElement, createContext, isValidElement, use } from "react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { invalidateAdminPolicyGroupLookup } from "@/lib/adminPolicyGroupLookup";
import { invalidateAdminPolicyLookup } from "@/lib/adminPolicyLookup";
import AdminPolicyGroupsPage from "@/pages/admin/AdminPolicyGroupsPage";
import { deferred } from "@/test/deferred";

const MB = 1024 * 1024;

const mockState = vi.hoisted(() => ({
	createGroup: vi.fn(),
	deleteGroup: vi.fn(),
	groupItems: [] as Array<Record<string, unknown>>,
	handleApiError: vi.fn(),
	listGroups: vi.fn(),
	listPolicies: vi.fn(),
	migrateAssignments: vi.fn(),
	navigate: vi.fn(),
	policies: [] as Array<Record<string, unknown>>,
	searchParams: "",
	setSearchParams: vi.fn(),
	simulateGroup: vi.fn(),
	toastSuccess: vi.fn(),
	updateGroup: vi.fn(),
}));

vi.mock("react-router-dom", () => ({
	useNavigate: () => mockState.navigate,
	useSearchParams: () => [
		new URLSearchParams(mockState.searchParams),
		mockState.setSearchParams,
	],
}));

vi.mock("react-i18next", () => ({
	useTranslation: () => ({
		t: (key: string, params?: Record<string, unknown>) => {
			if (key === "policy_group_more_rules" && params?.count != null) {
				return `+${params.count} more`;
			}
			if (key === "policy_group_priority_short" && params?.priority != null) {
				return `Priority ${params.priority}`;
			}
			return key;
		},
	}),
	initReactI18next: {
		type: "3rdParty",
		init: () => undefined,
	},
}));

vi.mock("sonner", () => ({
	toast: {
		success: (...args: unknown[]) => mockState.toastSuccess(...args),
	},
}));

vi.mock("@/components/common/AdminTableList", () => ({
	AdminTableList: ({
		items,
		loading,
		emptyTitle,
		emptyDescription,
		headerRow,
		renderRow,
	}: {
		items: unknown[];
		loading: boolean;
		emptyTitle: string;
		emptyDescription?: string;
		headerRow: React.ReactNode;
		renderRow: (item: never) => React.ReactNode;
	}) =>
		loading ? (
			<div>loading</div>
		) : items.length === 0 ? (
			<div>{`${emptyTitle}:${emptyDescription}`}</div>
		) : (
			<table>
				{headerRow}
				<tbody>{items.map((item) => renderRow(item as never))}</tbody>
			</table>
		),
}));

vi.mock("@/components/common/ConfirmDialog", () => ({
	ConfirmDialog: ({
		open,
		title,
		description,
		confirmLabel,
		onConfirm,
	}: {
		open: boolean;
		title: string;
		description?: string;
		confirmLabel?: string;
		onConfirm: () => void;
	}) =>
		open ? (
			<div>
				<div>{title}</div>
				<div>{description}</div>
				<button type="button" onClick={onConfirm}>
					{confirmLabel}
				</button>
			</div>
		) : null,
}));

vi.mock("@/components/layout/AdminLayout", () => ({
	AdminLayout: ({ children }: { children: React.ReactNode }) => (
		<div>{children}</div>
	),
}));

vi.mock("@/components/layout/AdminPageHeader", () => ({
	AdminPageHeader: ({
		title,
		description,
		actions,
	}: {
		title: string;
		description: string;
		actions?: React.ReactNode;
	}) => (
		<div>
			<h1>{title}</h1>
			<p>{description}</p>
			<div>{actions}</div>
		</div>
	),
}));

vi.mock("@/components/layout/AdminPageShell", () => ({
	AdminPageShell: ({ children }: { children: React.ReactNode }) => (
		<div>{children}</div>
	),
}));

vi.mock("@/components/ui/badge", () => ({
	Badge: ({
		children,
		className,
		variant,
	}: {
		children: React.ReactNode;
		className?: string;
		variant?: string;
	}) => (
		<span className={className} data-variant={variant}>
			{children}
		</span>
	),
}));

vi.mock("@/components/ui/button", () => ({
	Button: ({
		children,
		className,
		disabled,
		onClick,
		type,
		variant,
		...props
	}: {
		[key: string]: unknown;
		children: React.ReactNode;
		className?: string;
		disabled?: boolean;
		onClick?: () => void;
		type?: "button" | "submit";
		variant?: string;
	}) => (
		<button
			type={type ?? "button"}
			className={className}
			data-variant={variant}
			disabled={disabled}
			onClick={onClick}
			{...props}
		>
			{children}
		</button>
	),
}));

vi.mock("@/components/ui/dialog", () => ({
	Dialog: ({ children, open }: { children: React.ReactNode; open: boolean }) =>
		open ? <div>{children}</div> : null,
	DialogContent: ({
		children,
		className,
	}: {
		children: React.ReactNode;
		className?: string;
	}) => <div className={className}>{children}</div>,
	DialogDescription: ({ children }: { children: React.ReactNode }) => (
		<div>{children}</div>
	),
	DialogFooter: ({
		children,
		className,
	}: {
		children: React.ReactNode;
		className?: string;
	}) => <div className={className}>{children}</div>,
	DialogHeader: ({
		children,
		className,
	}: {
		children: React.ReactNode;
		className?: string;
	}) => <div className={className}>{children}</div>,
	DialogTitle: ({ children }: { children: React.ReactNode }) => (
		<h2>{children}</h2>
	),
}));

vi.mock("@/components/ui/icon", () => ({
	Icon: ({ name }: { name: string }) => <span>{name}</span>,
}));

vi.mock("@/components/ui/input", () => ({
	Input: ({
		"aria-invalid": ariaInvalid,
		className,
		id,
		onChange,
		placeholder,
		type,
		value,
	}: {
		"aria-invalid"?: boolean;
		className?: string;
		id?: string;
		onChange?: (event: { target: { value: string } }) => void;
		placeholder?: string;
		type?: string;
		value?: string;
	}) => (
		<input
			aria-invalid={ariaInvalid}
			className={className}
			id={id}
			onChange={(event) =>
				onChange?.({ target: { value: event.target.value } })
			}
			placeholder={placeholder}
			type={type}
			value={value}
		/>
	),
}));

vi.mock("@/components/ui/label", () => ({
	Label: ({
		children,
		htmlFor,
	}: {
		children: React.ReactNode;
		htmlFor?: string;
	}) => <label htmlFor={htmlFor}>{children}</label>,
}));

vi.mock("@/components/ui/select", () => {
	type SelectOption = {
		label: string;
		value: string;
	};
	const SelectContext = createContext<{
		onValueChange?: (value: string) => void;
		onOpenChange?: (open: boolean) => void;
		disabled?: boolean;
		items?: SelectOption[];
		value?: string;
	}>({});

	return {
		Select: ({
			children,
			disabled,
			items,
			onOpenChange,
			onValueChange,
			value,
		}: {
			children: React.ReactNode;
			disabled?: boolean;
			items?: SelectOption[];
			onOpenChange?: (open: boolean) => void;
			onValueChange?: (value: string) => void;
			value?: string;
		}) => (
			<SelectContext.Provider
				value={{ disabled, items, onOpenChange, onValueChange, value }}
			>
				<div data-value={value}>{children}</div>
			</SelectContext.Provider>
		),
		SelectContent: ({
			children,
			className,
			onScroll,
		}: {
			children: React.ReactNode;
			className?: string;
			onScroll?: (event: React.UIEvent<HTMLDivElement>) => void;
		}) => (
			<div
				data-testid="select-content"
				className={className}
				onScroll={onScroll}
			>
				{children}
			</div>
		),
		SelectGroup: ({ children }: { children: React.ReactNode }) => (
			<div>{children}</div>
		),
		SelectItem: ({
			children,
			value,
		}: {
			children: React.ReactNode;
			value: string;
		}) => {
			const context = use(SelectContext);

			return (
				<button
					type="button"
					aria-label={`select-item:${value}`}
					disabled={context.disabled}
					onClick={() => context.onValueChange?.(value)}
				>
					{children}
				</button>
			);
		},
		SelectTrigger: ({
			children,
			className,
		}: {
			children: React.ReactNode;
			className?: string;
		}) => <div className={className}>{children}</div>,
		SelectValue: ({ placeholder }: { placeholder?: string }) => {
			const context = use(SelectContext);
			const selectedLabel = context.items?.find(
				(option) => option.value === context.value,
			)?.label;
			return <span>{selectedLabel ?? placeholder ?? "select-value"}</span>;
		},
		SelectLabel: ({ children }: { children: React.ReactNode }) => (
			<div>{children}</div>
		),
		SelectSeparator: () => <hr />,
	};
});

vi.mock("@/components/ui/switch", () => ({
	Switch: ({
		checked,
		id,
		onCheckedChange,
	}: {
		checked: boolean;
		id?: string;
		onCheckedChange?: (checked: boolean) => void;
	}) => (
		<button
			type="button"
			aria-label={`switch:${id ?? "toggle"}:${checked}`}
			onClick={() => onCheckedChange?.(!checked)}
		/>
	),
}));

vi.mock("@/components/ui/tooltip", () => ({
	Tooltip: ({ children }: { children: React.ReactNode }) => (
		<div>{children}</div>
	),
	TooltipContent: ({ children }: { children: React.ReactNode }) => (
		<div>{children}</div>
	),
	TooltipProvider: ({ children }: { children: React.ReactNode }) => (
		<div>{children}</div>
	),
	TooltipTrigger: ({
		children,
		render,
	}: {
		children?: React.ReactNode;
		render?: React.ReactNode;
	}) => {
		if (render && isValidElement(render)) {
			return cloneElement(render, undefined, children);
		}

		return <>{render ?? children}</>;
	},
}));

vi.mock("@/components/ui/table", () => ({
	TableCell: ({
		children,
		className,
		onClick,
		onKeyDown,
	}: {
		children: React.ReactNode;
		className?: string;
		onClick?: (event: { stopPropagation?: () => void }) => void;
		onKeyDown?: (event: {
			key: string;
			preventDefault?: () => void;
			stopPropagation?: () => void;
		}) => void;
	}) => (
		<td className={className} onClick={onClick} onKeyDown={onKeyDown}>
			{children}
		</td>
	),
	TableHead: ({
		children,
		className,
	}: {
		children: React.ReactNode;
		className?: string;
	}) => <th className={className}>{children}</th>,
	TableHeader: ({ children }: { children: React.ReactNode }) => (
		<thead>{children}</thead>
	),
	TableRow: ({
		children,
		className,
		onClick,
		onKeyDown,
		tabIndex,
	}: {
		children: React.ReactNode;
		className?: string;
		onClick?: () => void;
		onKeyDown?: (event: {
			key: string;
			preventDefault?: () => void;
			stopPropagation?: () => void;
		}) => void;
		tabIndex?: number;
	}) => (
		<tr
			className={className}
			onClick={onClick}
			onKeyDown={onKeyDown}
			tabIndex={tabIndex}
		>
			{children}
		</tr>
	),
}));

vi.mock("@/hooks/useApiError", () => ({
	getApiErrorMessage: (error: unknown) =>
		error instanceof Error ? error.message : String(error),
	handleApiError: (...args: unknown[]) => mockState.handleApiError(...args),
}));

vi.mock("@/lib/format", () => ({
	formatBytes: (value: number) => `${value} B`,
	formatDateAbsolute: (value: string) => `formatted:${value}`,
}));

vi.mock("@/services/adminService", () => ({
	adminPolicyGroupService: {
		create: (...args: unknown[]) => mockState.createGroup(...args),
		delete: (...args: unknown[]) => mockState.deleteGroup(...args),
		list: (...args: unknown[]) => mockState.listGroups(...args),
		listAll: async (pageSize = 100) => {
			const allGroups: Array<Record<string, unknown>> = [];
			let cursor: { id: number; value: string } | null = null;
			let total = 0;

			do {
				const page = await mockState.listGroups({
					after_id: cursor?.id,
					after_value: cursor?.value,
					limit: pageSize,
					sort_by: "id",
					sort_order: "asc",
				});
				allGroups.push(...page.items);
				total = page.total;
				cursor = page.next_cursor ?? null;
				if (page.items.length === 0) {
					break;
				}
			} while (allGroups.length < total && cursor != null);

			return allGroups;
		},
		migrateAssignments: (...args: unknown[]) =>
			mockState.migrateAssignments(...args),
		simulate: (...args: unknown[]) => mockState.simulateGroup(...args),
		update: (...args: unknown[]) => mockState.updateGroup(...args),
	},
	adminPolicyService: {
		list: (...args: unknown[]) => mockState.listPolicies(...args),
	},
}));

function createPolicy(overrides: Record<string, unknown> = {}) {
	return {
		allowed_types: [],
		base_path: "",
		bucket: "",
		chunk_size: 5 * MB,
		created_at: "2026-03-28T00:00:00Z",
		connector_id: "asterdrive.storage.local",
		endpoint: "",
		id: 1,
		is_default: false,
		max_file_size: 0,
		name: "Local Policy",
		options: {},
		updated_at: "2026-03-28T00:00:00Z",
		...overrides,
	};
}

function createGroup(overrides: Record<string, unknown> = {}) {
	return {
		created_at: "2026-03-28T00:00:00Z",
		description: "",
		id: 1,
		is_default: false,
		is_enabled: true,
		rules: [
			{
				id: 11,
				name: "Rule 1",
				description: "",
				priority: 1,
				is_enabled: true,
				matcher: {
					min_file_size: 0,
					max_file_size: 0,
					extensions: [],
					compound_extensions: [],
					extensionless: null,
					categories: [],
				},
				selection_mode: "first_available",
				unavailable_behavior: "next_rule",
				targets: [
					{
						id: 21,
						policy_id: 1,
						weight: 100,
						accepting_new_writes: true,
						stable_order: 1,
						policy: createPolicy(),
					},
				],
			},
		],
		name: "Default Group",
		updated_at: "2026-03-28T00:00:00Z",
		...overrides,
	};
}

describe("AdminPolicyGroupsPage", () => {
	beforeEach(() => {
		mockState.createGroup.mockReset();
		mockState.deleteGroup.mockReset();
		invalidateAdminPolicyGroupLookup();
		invalidateAdminPolicyLookup();
		mockState.groupItems = [];
		mockState.handleApiError.mockReset();
		mockState.listGroups.mockReset();
		mockState.listPolicies.mockReset();
		mockState.migrateAssignments.mockReset();
		mockState.navigate.mockReset();
		mockState.policies = [createPolicy()];
		mockState.searchParams = "";
		mockState.setSearchParams.mockReset();
		mockState.simulateGroup.mockReset();
		mockState.toastSuccess.mockReset();
		mockState.updateGroup.mockReset();

		mockState.createGroup.mockResolvedValue(createGroup({ id: 99 }));
		mockState.deleteGroup.mockResolvedValue(undefined);
		mockState.listGroups.mockImplementation(
			async (params?: {
				limit?: number;
				after_id?: number;
				after_value?: string;
			}) => {
				const limit = params?.limit ?? 20;
				const start =
					params?.after_id == null
						? 0
						: mockState.groupItems.findIndex(
								(item) => item.id === params.after_id,
							) + 1;
				const items = mockState.groupItems.slice(start, start + limit);
				const last = items.at(-1);
				return {
					items,
					limit,
					next_cursor:
						last && start + limit < mockState.groupItems.length
							? { id: Number(last.id), value: String(last.id) }
							: null,
					total: mockState.groupItems.length,
				};
			},
		);
		mockState.listPolicies.mockImplementation(
			async (params?: {
				limit?: number;
				after_id?: number;
				after_value?: string;
			}) => {
				const limit = params?.limit ?? 100;
				const start =
					params?.after_id == null
						? 0
						: mockState.policies.findIndex(
								(item) => item.id === params.after_id,
							) + 1;
				const items = mockState.policies.slice(start, start + limit);
				const last = items.at(-1);
				return {
					items,
					limit,
					next_cursor:
						last && start + limit < mockState.policies.length
							? { id: Number(last.id), value: String(last.id) }
							: null,
					total: mockState.policies.length,
				};
			},
		);
		mockState.migrateAssignments.mockResolvedValue({
			affected_teams: 1,
			affected_users: 2,
			migrated_assignments: 3,
			source_group_id: 1,
			target_group_id: 2,
		});
		mockState.simulateGroup.mockResolvedValue({
			admitted: true,
			classification: {
				category: "archive",
				compound_extension: "tar.gz",
				extension: "gz",
				file_size: 2 * MB,
				filename: "archive.tar.gz",
			},
			decision: {
				evaluated_rules: [{ matched: true, reason_code: null, rule_id: 11 }],
				excluded_targets: [],
				execution_preference: "automatic",
				folder_override: false,
				policy_id: 1,
				profile_id: 1,
				revision: 3,
				rule_id: 11,
				selection_mode: "first_available",
			},
			evaluated_rules: [{ matched: true, reason_code: null, rule_id: 11 }],
			excluded_targets: [],
			rejection_code: null,
		});
		mockState.updateGroup.mockImplementation(async (id, payload) =>
			createGroup({
				...(payload as Record<string, unknown>),
				id,
			}),
		);
	});

	it("renders groups and navigates to the edit page when a row is clicked", async () => {
		mockState.groupItems = [
			createGroup({
				name: "Default Group",
				description: "Primary uploads",
				is_default: true,
			}),
		];

		render(<AdminPolicyGroupsPage />);

		await waitFor(() => {
			expect(screen.getByText("Default Group")).toBeInTheDocument();
		});
		expect(screen.getByText("Primary uploads")).toBeInTheDocument();
		expect(
			screen.getByText("formatted:2026-03-28T00:00:00Z"),
		).toBeInTheDocument();

		fireEvent.click(screen.getByText("Default Group"));

		expect(mockState.navigate).toHaveBeenCalledWith("/admin/policy-groups/1", {
			viewTransition: false,
		});
	});

	it("navigates to the create page from the new policy group button", async () => {
		render(<AdminPolicyGroupsPage />);

		fireEvent.click(
			await screen.findByRole("button", { name: /new_policy_group/i }),
		);

		expect(mockState.navigate).toHaveBeenCalledWith(
			"/admin/policy-groups/new",
			{ viewTransition: false },
		);
	});

	it("allows deleting the default group from the table", async () => {
		mockState.groupItems = [
			createGroup({
				name: "System Default",
				is_default: true,
			}),
		];

		render(<AdminPolicyGroupsPage />);

		const deleteButton = await screen.findByRole("button", {
			name: "delete_policy_group",
		});
		expect(deleteButton).toBeEnabled();

		fireEvent.click(deleteButton);

		fireEvent.click(screen.getByRole("button", { name: "core:delete" }));
		await waitFor(() => {
			expect(mockState.deleteGroup).toHaveBeenCalledWith(1);
		});
		expect(
			screen.queryByText('delete_policy_group "System Default"?'),
		).not.toBeInTheDocument();
	});

	it("migrates users from one policy group to another", async () => {
		mockState.groupItems = [
			createGroup({ id: 1, name: "Hot Group" }),
			createGroup({ id: 2, name: "Archive Group" }),
		];

		render(<AdminPolicyGroupsPage />);

		const migrateButtons = await screen.findAllByRole("button", {
			name: "migrate_policy_group_assignments",
		});
		fireEvent.click(migrateButtons[0]);

		expect(screen.getByText("policy_group_migration_desc")).toBeInTheDocument();
		expect(screen.getAllByText("Hot Group")).not.toHaveLength(0);

		fireEvent.click(screen.getByRole("button", { name: "select-item:2" }));
		fireEvent.click(
			screen.getByRole("button", {
				name: /policy_group_migration_confirm/i,
			}),
		);

		await waitFor(() => {
			expect(mockState.migrateAssignments).toHaveBeenCalledWith(1, {
				target_group_id: 2,
			});
		});
		expect(mockState.toastSuccess).toHaveBeenCalledWith(
			"policy_group_migration_success",
		);
	});

	it("runs backend placement simulation and renders its classification", async () => {
		mockState.groupItems = [createGroup({ id: 1, name: "Routing Group" })];

		render(<AdminPolicyGroupsPage />);

		fireEvent.click(
			await screen.findByRole("button", {
				name: "policy_group_simulator_open",
			}),
		);
		fireEvent.change(screen.getByLabelText("policy_group_simulator_filename"), {
			target: { value: "archive.tar.gz" },
		});
		fireEvent.change(screen.getByLabelText("policy_group_simulator_size_mb"), {
			target: { value: "2" },
		});
		fireEvent.click(
			screen.getByRole("button", { name: /policy_group_simulator_run/ }),
		);

		await waitFor(() => {
			expect(mockState.simulateGroup).toHaveBeenCalledWith(1, {
				filename: "archive.tar.gz",
				file_size: 2 * MB,
				folder_policy_id: null,
				mime_type: "application/octet-stream",
			});
		});
		expect(screen.getByText("archive")).toBeInTheDocument();
		expect(screen.getByText("tar.gz")).toBeInTheDocument();
		expect(
			screen.getByText("policy_group_simulator_selected"),
		).toBeInTheDocument();
		expect(
			screen.getByText("policy_group_simulator_rule_matched"),
		).toBeInTheDocument();
	});

	it("renders routing rejection and excluded target diagnostics", async () => {
		mockState.groupItems = [createGroup({ id: 1, name: "Routing Group" })];
		mockState.simulateGroup.mockResolvedValue({
			admitted: true,
			classification: {
				category: "archive",
				compound_extension: "tar.gz",
				extension: "gz",
				file_size: MB,
				filename: "archive.tar.gz",
			},
			decision: null,
			evaluated_rules: [{ matched: true, reason_code: null, rule_id: 11 }],
			excluded_targets: [[1, "target_draining"]],
			rejection_code: "placement_no_eligible_target",
		});

		render(<AdminPolicyGroupsPage />);
		fireEvent.click(
			await screen.findByRole("button", {
				name: "policy_group_simulator_open",
			}),
		);
		fireEvent.click(
			screen.getByRole("button", { name: /policy_group_simulator_run/ }),
		);

		await waitFor(() => {
			expect(
				screen.getByText("placement_no_eligible_target"),
			).toBeInTheDocument();
		});
		expect(screen.getByText("target_draining")).toBeInTheDocument();
		expect(
			screen.getByText("policy_group_simulator_rejected"),
		).toBeInTheDocument();
		expect(
			screen.getByText("policy_group_simulator_admission_passed"),
		).toBeInTheDocument();
	});

	it("loads all policy groups for migration targets when the current page is incomplete", async () => {
		mockState.groupItems = Array.from({ length: 21 }, (_, index) => {
			const id = 21 - index;
			return createGroup({
				id,
				name: `Group ${id}`,
			});
		});

		render(<AdminPolicyGroupsPage />);

		const [migrateButton] = await screen.findAllByRole("button", {
			name: "migrate_policy_group_assignments",
		});
		expect(migrateButton).not.toBeDisabled();

		fireEvent.click(migrateButton);

		await waitFor(() => {
			expect(
				screen.getByRole("button", { name: "select-item:1" }),
			).toBeEnabled();
			expect(
				screen.getByRole("button", {
					name: /policy_group_migration_confirm/i,
				}),
			).toBeEnabled();
		});

		fireEvent.click(screen.getByRole("button", { name: "select-item:1" }));
		fireEvent.click(
			screen.getByRole("button", {
				name: /policy_group_migration_confirm/i,
			}),
		);

		await waitFor(() => {
			expect(mockState.migrateAssignments).toHaveBeenCalledWith(21, {
				target_group_id: 1,
			});
		});
	});

	it("disables migration when there is no target policy group", async () => {
		mockState.groupItems = [createGroup({ id: 1, name: "Only Group" })];

		render(<AdminPolicyGroupsPage />);

		const migrateButton = await screen.findByRole("button", {
			name: "migrate_policy_group_assignments",
		});

		expect(migrateButton).toBeDisabled();
	});

	it("ignores unsupported page sizes and reports policy lookup failures", async () => {
		mockState.groupItems = [createGroup()];
		mockState.searchParams = "pageSize=999";
		mockState.listPolicies.mockRejectedValueOnce(
			new Error("policy lookup failed"),
		);
		render(<AdminPolicyGroupsPage />);
		await waitFor(() => {
			expect(mockState.handleApiError).toHaveBeenCalledWith(
				expect.objectContaining({ message: "policy lookup failed" }),
			);
		});
	});

	it("refreshes groups and policies together", async () => {
		mockState.groupItems = [createGroup({ id: 1, name: "Refreshable" })];
		render(<AdminPolicyGroupsPage />);
		await screen.findByText("Refreshable");
		mockState.listGroups.mockClear();
		mockState.listPolicies.mockClear();
		fireEvent.click(screen.getByRole("button", { name: /core:refresh/ }));
		await waitFor(() => {
			expect(mockState.listGroups).toHaveBeenCalled();
			expect(mockState.listPolicies).toHaveBeenCalled();
		});
	});

	it("shows simulation validation errors and routes delete failures", async () => {
		mockState.groupItems = [createGroup({ id: 1, name: "Routing Group" })];
		render(<AdminPolicyGroupsPage />);
		fireEvent.click(
			await screen.findByRole("button", {
				name: "policy_group_simulator_open",
			}),
		);
		fireEvent.change(screen.getByLabelText("policy_group_simulator_filename"), {
			target: { value: " " },
		});
		fireEvent.click(
			screen.getByRole("button", { name: /policy_group_simulator_run/ }),
		);
		expect(
			screen.getByText("policy_group_simulator_filename_required"),
		).toBeInTheDocument();

		mockState.deleteGroup.mockRejectedValueOnce(new Error("delete failed"));
		fireEvent.click(screen.getByRole("button", { name: "core:cancel" }));
		const deleteButton = await screen.findByRole("button", {
			name: "delete_policy_group",
		});
		fireEvent.click(deleteButton);
		fireEvent.click(screen.getByRole("button", { name: "core:delete" }));
		await waitFor(() => {
			expect(mockState.handleApiError).toHaveBeenCalledWith(
				expect.objectContaining({ message: "delete failed" }),
			);
		});
	});

	it("rejects invalid simulation sizes before calling the service", async () => {
		mockState.groupItems = [createGroup({ id: 1, name: "Routing Group" })];
		render(<AdminPolicyGroupsPage />);
		fireEvent.click(
			await screen.findByRole("button", {
				name: "policy_group_simulator_open",
			}),
		);
		fireEvent.change(screen.getByLabelText("policy_group_simulator_size_mb"), {
			target: { value: "-1" },
		});
		fireEvent.click(
			screen.getByRole("button", { name: /policy_group_simulator_run/ }),
		);
		expect(
			screen.getByText("policy_group_simulator_size_invalid"),
		).toBeInTheDocument();
		expect(mockState.simulateGroup).not.toHaveBeenCalled();
	});

	it("reports failures while loading migration targets", async () => {
		mockState.groupItems = [
			createGroup({ id: 1, name: "Source" }),
			createGroup({ id: 2, name: "Target" }),
		];
		mockState.listGroups
			.mockImplementationOnce(async () => ({
				items: mockState.groupItems,
				limit: 20,
				next_cursor: null,
				total: 3,
			}))
			.mockRejectedValueOnce(new Error("migration lookup failed"));
		render(<AdminPolicyGroupsPage />);
		fireEvent.click(
			(
				await screen.findAllByRole("button", {
					name: "migrate_policy_group_assignments",
				})
			)[0],
		);
		await waitFor(() => {
			expect(mockState.handleApiError).toHaveBeenCalledWith(
				expect.objectContaining({ message: "migration lookup failed" }),
			);
		});
	});
	it.each(["active", "unmounted"])(
		"limits assignment-migration failure feedback to the %s owner",
		async (state) => {
			const pending = deferred<never>();
			mockState.migrateAssignments.mockReturnValueOnce(pending.promise);
			mockState.groupItems = [
				createGroup({ id: 1, name: "Hot" }),
				createGroup({ id: 2, name: "Cold" }),
			];
			const { unmount } = render(<AdminPolicyGroupsPage />);
			const buttons = await screen.findAllByRole("button", {
				name: "migrate_policy_group_assignments",
			});
			fireEvent.click(buttons[0]);
			fireEvent.click(screen.getByRole("button", { name: "select-item:2" }));
			fireEvent.click(
				screen.getByRole("button", { name: /policy_group_migration_confirm/i }),
			);
			if (state === "unmounted") unmount();
			const error = new Error("migration failed");
			await act(async () => {
				pending.reject(error);
				await pending.promise.catch(() => {});
			});
			if (state === "active")
				expect(mockState.handleApiError).toHaveBeenCalledWith(error);
			else expect(mockState.handleApiError).not.toHaveBeenCalled();
		},
	);
});
