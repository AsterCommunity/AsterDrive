import { useCallback, useEffect, useMemo, useReducer } from "react";
import { useTranslation } from "react-i18next";
import { useNavigate } from "react-router-dom";
import { toast } from "sonner";
import { ConfirmDialog } from "@/components/common/ConfirmDialog";
import { EmptyState } from "@/components/common/EmptyState";
import { AppLayout } from "@/components/layout/AppLayout";
import { Button } from "@/components/ui/button";
import { Icon } from "@/components/ui/icon";
import { handleApiError } from "@/hooks/useApiError";
import { useConfirmDialog } from "@/hooks/useConfirmDialog";
import { usePageTitle } from "@/hooks/usePageTitle";
import { PAGE_SECTION_PADDING_CLASS } from "@/lib/constants";
import {
	buildWorkspacePath,
	type Workspace,
	workspaceFolderPath,
} from "@/lib/workspace";
import { createTaskService } from "@/services/taskService";
import { useWorkspaceStore } from "@/stores/workspaceStore";
import type { IdCursor, TaskEntry, TaskInfo } from "@/types/api";
import { TaskCard } from "./tasks/TaskCard";
import { taskHasExpandableDetails } from "./tasks/taskDetails";
import { ACTIVE_TASK_STATUSES } from "./tasks/taskPresentation";

const PAGE_SIZE = 20;
const TASK_POLL_INTERVAL_MS = 3000;

type TasksPageState = {
	cancelingTaskIds: Set<number>;
	cursor: IdCursor | null;
	cursorHistory: Array<IdCursor | null>;
	expandedTaskIds: Set<number>;
	loading: boolean;
	nextCursor: IdCursor | null;
	retryingTaskId: number | null;
	tasks: TaskEntry[];
	total: number;
};

type TasksPageAction =
	| { type: "cancel_start" | "cancel_finish"; taskId: number }
	| { type: "task_update"; task: TaskInfo }
	| {
			type: "load_finish";
			tasks: TaskEntry[];
			total: number;
			nextCursor: IdCursor | null;
	  }
	| { type: "loading"; loading: boolean }
	| { type: "page_next" }
	| { type: "page_prev" }
	| { type: "retrying"; taskId: number | null }
	| { type: "toggle_details"; taskId: number };

const initialTasksPageState: TasksPageState = {
	cancelingTaskIds: new Set(),
	cursor: null,
	cursorHistory: [],
	expandedTaskIds: new Set(),
	loading: true,
	nextCursor: null,
	retryingTaskId: null,
	tasks: [],
	total: 0,
};

function tasksPageReducer(
	state: TasksPageState,
	action: TasksPageAction,
): TasksPageState {
	switch (action.type) {
		case "cancel_start":
			return {
				...state,
				cancelingTaskIds: new Set([...state.cancelingTaskIds, action.taskId]),
			};
		case "cancel_finish": {
			const ids = new Set(state.cancelingTaskIds);
			ids.delete(action.taskId);
			return { ...state, cancelingTaskIds: ids };
		}
		case "task_update":
			return {
				...state,
				tasks: state.tasks.map((task) =>
					task.entry === "task" && task.id === action.task.id
						? { ...action.task, entry: "task" as const }
						: task,
				),
			};

		case "load_finish":
			return {
				...state,
				nextCursor: action.nextCursor,
				tasks: action.tasks,
				total: action.total,
			};
		case "loading":
			return { ...state, loading: action.loading };
		case "page_next":
			return state.nextCursor == null
				? state
				: {
						...state,
						cursor: state.nextCursor,
						cursorHistory: [...state.cursorHistory, state.cursor],
						nextCursor: null,
					};
		case "page_prev": {
			if (state.cursorHistory.length === 0) return state;
			return {
				...state,
				cursor: state.cursorHistory[state.cursorHistory.length - 1] ?? null,
				cursorHistory: state.cursorHistory.slice(0, -1),
				nextCursor: null,
			};
		}
		case "retrying":
			return { ...state, retryingTaskId: action.taskId };
		case "toggle_details": {
			const expandedTaskIds = new Set(state.expandedTaskIds);
			if (expandedTaskIds.has(action.taskId)) {
				expandedTaskIds.delete(action.taskId);
			} else {
				expandedTaskIds.add(action.taskId);
			}
			return { ...state, expandedTaskIds };
		}
	}
}

export default function TasksPage() {
	const workspace = useWorkspaceStore((s) => s.workspace);
	return (
		<WorkspaceTasksPage
			key={buildWorkspacePath(workspace, "/tasks")}
			workspace={workspace}
		/>
	);
}

function WorkspaceTasksPage({ workspace }: { workspace: Workspace }) {
	const { t } = useTranslation(["core", "tasks"]);
	const navigate = useNavigate();
	const taskService = useMemo(() => createTaskService(workspace), [workspace]);
	usePageTitle(t("tasks:title"));
	const [state, dispatch] = useReducer(tasksPageReducer, initialTasksPageState);
	const {
		cursor,
		cursorHistory,
		expandedTaskIds,
		loading,
		nextCursor,
		retryingTaskId,
		tasks,
		total,
	} = state;
	const currentPage = cursorHistory.length + 1;

	const loadPage = useCallback(
		async (targetCursor: IdCursor | null, options?: { silent?: boolean }) => {
			const silent = options?.silent ?? false;
			try {
				if (!silent) {
					dispatch({ loading: true, type: "loading" });
				}
				const data = await taskService.listInWorkspace({
					limit: PAGE_SIZE,
					after_id: targetCursor?.id,
				});
				dispatch({
					nextCursor: data.next_cursor ?? null,
					tasks: data.items,
					total: data.total,
					type: "load_finish",
				});
				return data;
			} catch (error) {
				if (!silent) {
					handleApiError(error);
				}
				return null;
			} finally {
				if (!silent) {
					dispatch({ loading: false, type: "loading" });
				}
			}
		},
		[taskService],
	);

	useEffect(() => {
		void loadPage(cursor);
	}, [cursor, loadPage]);

	const hasActiveTasks = useMemo(
		() =>
			tasks.some(
				(task) =>
					task.entry === "task" && ACTIVE_TASK_STATUSES.has(task.status),
			),
		[tasks],
	);

	useEffect(() => {
		if (!hasActiveTasks) {
			return;
		}

		const timer = window.setInterval(() => {
			void loadPage(cursor, { silent: true });
		}, TASK_POLL_INTERVAL_MS);

		return () => window.clearInterval(timer);
	}, [cursor, hasActiveTasks, loadPage]);

	const totalPages = Math.max(1, Math.ceil(total / PAGE_SIZE));

	const handleRetry = useCallback(
		async (taskId: number) => {
			try {
				dispatch({ taskId, type: "retrying" });
				await taskService.retryTask(taskId);
				toast.success(t("tasks:retry_success"));
				await loadPage(cursor, { silent: true });
			} catch (error) {
				handleApiError(error);
			} finally {
				dispatch({ taskId: null, type: "retrying" });
			}
		},
		[cursor, loadPage, t, taskService],
	);

	const handleCancel = useCallback(
		async ({
			taskId,
			workspace: target,
		}: {
			taskId: number;
			workspace: Workspace;
		}) => {
			dispatch({ type: "cancel_start", taskId });
			try {
				const task = await createTaskService(target).cancelTask(taskId);
				if (
					buildWorkspacePath(
						useWorkspaceStore.getState().workspace,
						"/tasks",
					) === buildWorkspacePath(target, "/tasks")
				) {
					dispatch({ type: "task_update", task });
					toast.success(
						t(
							task.status === "canceling"
								? "tasks:cancel_requested"
								: "tasks:cancel_success",
						),
					);
				}
			} catch (error) {
				handleApiError(error);
			} finally {
				dispatch({ type: "cancel_finish", taskId });
			}
		},
		[t],
	);
	const cancelDialog = useConfirmDialog<{
		taskId: number;
		workspace: Workspace;
	}>(handleCancel);
	const toggleTaskDetails = useCallback((taskId: number) => {
		dispatch({ taskId, type: "toggle_details" });
	}, []);

	const openTaskTargetFolder = useCallback(
		(targetFolderId: number | null) => {
			navigate(workspaceFolderPath(workspace, targetFolderId), {
				viewTransition: false,
			});
		},
		[navigate, workspace],
	);

	return (
		<AppLayout>
			<ConfirmDialog
				{...cancelDialog.dialogProps}
				title={t("tasks:cancel_title")}
				description={t("tasks:cancel_description")}
				confirmLabel={t("tasks:cancel_task")}
			/>
			<div className="flex min-h-0 flex-1 flex-col overflow-auto">
				<div
					className={`mx-auto flex w-full max-w-4xl flex-col gap-4 py-3 md:py-5 ${PAGE_SECTION_PADDING_CLASS}`}
				>
					<div className="flex flex-wrap items-center gap-3">
						<h1 className="text-2xl font-semibold tracking-tight">
							{t("tasks:title")}
						</h1>
						<Button
							variant="ghost"
							size="icon-sm"
							onClick={() => void loadPage(cursor)}
							disabled={loading}
							aria-label={t("core:refresh")}
							title={t("core:refresh")}
						>
							<Icon
								name={loading ? "Spinner" : "ArrowsClockwise"}
								className={`size-4 ${loading ? "animate-spin" : ""}`}
							/>
						</Button>
						{hasActiveTasks ? (
							<span className="text-sm text-muted-foreground">
								{t("tasks:active_polling_hint")}
							</span>
						) : null}
					</div>

					{loading ? (
						<div className="space-y-2.5">
							{["task-s1", "task-s2", "task-s3"].map((key) => (
								<div
									key={key}
									className="h-40 animate-pulse rounded-xl bg-muted/30"
								/>
							))}
						</div>
					) : tasks.length === 0 ? (
						<div className="py-12">
							<EmptyState
								icon={<Icon name="Clock" className="size-10" />}
								title={t("tasks:empty_title")}
								description={t("tasks:empty_desc")}
							/>
						</div>
					) : (
						<div className="space-y-2.5">
							{tasks.map((task) =>
								task.entry === "task" ? (
									<TaskCard
										key={task.id}
										task={task}
										detailsExpanded={
											expandedTaskIds.has(task.id) &&
											taskHasExpandableDetails(task)
										}
										retrying={retryingTaskId === task.id}
										onOpenTargetFolder={openTaskTargetFolder}
										onRetry={(taskId) => void handleRetry(taskId)}
										onCancel={(taskId) =>
											cancelDialog.requestConfirm({ taskId, workspace })
										}
										canceling={state.cancelingTaskIds.has(task.id)}
										onToggleDetails={toggleTaskDetails}
									/>
								) : (
									<div
										key={task.id}
										className="rounded-xl border border-dashed border-muted-foreground/30 p-4"
									>
										<p className="text-sm font-medium text-muted-foreground">
											{t("tasks:undecodable_title", { id: task.id })}
										</p>
										<p className="mt-1 text-xs text-muted-foreground">
											{t("tasks:undecodable_desc")}
										</p>
									</div>
								),
							)}
						</div>
					)}

					{tasks.length > 0 ? (
						<div className="flex flex-wrap items-center justify-between gap-3 text-sm text-muted-foreground">
							<span>
								{t("tasks:pagination_desc", {
									current: currentPage,
									total: totalPages,
									count: total,
								})}
							</span>
							<div className="flex items-center gap-2">
								<Button
									variant="outline"
									size="sm"
									onClick={() => dispatch({ type: "page_prev" })}
									disabled={cursorHistory.length === 0}
								>
									{t("tasks:prev_page")}
								</Button>
								<Button
									variant="outline"
									size="sm"
									onClick={() => dispatch({ type: "page_next" })}
									disabled={nextCursor == null}
								>
									{t("tasks:next_page")}
								</Button>
							</div>
						</div>
					) : null}
				</div>
			</div>
		</AppLayout>
	);
}
