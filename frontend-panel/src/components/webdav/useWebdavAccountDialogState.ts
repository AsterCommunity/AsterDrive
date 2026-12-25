import { useReducer } from "react";
import type { WebdavAccessMode, WebdavAccountInfo } from "@/types/api";

export interface WebdavCredentials {
	password: string;
	username: string;
}

interface WebdavAccountDialogState {
	accessMode: WebdavAccessMode;
	createDialogOpen: boolean;
	credentialsDialogOpen: boolean;
	creating: boolean;
	editAccessMode: WebdavAccessMode;
	editDialogOpen: boolean;
	editIsActive: boolean;
	editRootFolderId: number | undefined;
	editingAccount: WebdavAccountInfo | null;
	newPassword: string;
	newUsername: string;
	savingEdit: boolean;
	selectedFolderId: number | undefined;
	showPassword: WebdavCredentials[];
	testing: boolean;
	testResult: boolean | null;
}

type WebdavAccountDialogAction =
	| { type: "createOpenChanged"; open: boolean }
	| { type: "credentialsOpenChanged"; open: boolean }
	| { type: "creatingChanged"; creating: boolean }
	| { type: "usernameChanged"; username: string }
	| { type: "passwordChanged"; password: string }
	| { type: "folderChanged"; folderId: number | undefined }
	| { type: "accessModeChanged"; accessMode: WebdavAccessMode }
	| { type: "created"; credentials: WebdavCredentials; finishCreate: boolean }
	| { type: "credentialsCleared" }
	| { type: "editOpened"; account: WebdavAccountInfo }
	| { type: "editOpenChanged"; open: boolean }
	| { type: "editFolderChanged"; folderId: number | undefined }
	| { type: "editAccessModeChanged"; accessMode: WebdavAccessMode }
	| { type: "editActiveChanged"; isActive: boolean }
	| { type: "savingEditChanged"; saving: boolean }
	| { type: "editCompleted"; closeDialog: boolean }
	| { type: "testingChanged"; testing: boolean }
	| { type: "testResultChanged"; result: boolean | null };

const initialWebdavAccountDialogState: WebdavAccountDialogState = {
	accessMode: "read_write",
	createDialogOpen: false,
	credentialsDialogOpen: false,
	creating: false,
	editAccessMode: "read_write",
	editDialogOpen: false,
	editIsActive: true,
	editRootFolderId: undefined,
	editingAccount: null,
	newPassword: "",
	newUsername: "",
	savingEdit: false,
	selectedFolderId: undefined,
	showPassword: [],
	testing: false,
	testResult: null,
};

function webdavAccountDialogReducer(
	state: WebdavAccountDialogState,
	action: WebdavAccountDialogAction,
): WebdavAccountDialogState {
	switch (action.type) {
		case "createOpenChanged":
			return {
				...state,
				createDialogOpen: action.open,
				creating: action.open ? false : state.creating,
			};
		case "credentialsOpenChanged":
			return {
				...state,
				credentialsDialogOpen: action.open,
				testing: action.open ? false : state.testing,
			};
		case "creatingChanged":
			return { ...state, creating: action.creating };
		case "usernameChanged":
			return { ...state, newUsername: action.username };
		case "passwordChanged":
			return { ...state, newPassword: action.password };
		case "folderChanged":
			return { ...state, selectedFolderId: action.folderId };
		case "accessModeChanged":
			return { ...state, accessMode: action.accessMode };
		case "created":
			return {
				...state,
				credentialsDialogOpen: true,
				...(action.finishCreate || !state.createDialogOpen
					? {
							createDialogOpen: false,
							creating: false,
							newPassword: "",
							newUsername: "",
							selectedFolderId: undefined,
						}
					: {}),
				showPassword: [...state.showPassword, action.credentials],
				testing: false,
				testResult: null,
			};
		case "credentialsCleared":
			return { ...state, showPassword: [] };
		case "editOpened":
			return {
				...state,
				editDialogOpen: true,
				editingAccount: action.account,
				editRootFolderId: action.account.root_folder_id ?? undefined,
				editAccessMode: action.account.access_mode,
				editIsActive: action.account.is_active,
				savingEdit: false,
			};
		case "editOpenChanged":
			return {
				...state,
				editDialogOpen: action.open,
				savingEdit: action.open ? false : state.savingEdit,
			};
		case "editFolderChanged":
			return { ...state, editRootFolderId: action.folderId };
		case "editAccessModeChanged":
			return { ...state, editAccessMode: action.accessMode };
		case "editActiveChanged":
			return { ...state, editIsActive: action.isActive };
		case "savingEditChanged":
			return { ...state, savingEdit: action.saving };
		case "editCompleted":
			return action.closeDialog
				? {
						...state,
						editDialogOpen: false,
						savingEdit: false,
					}
				: state;
		case "testingChanged":
			return { ...state, testing: action.testing };
		case "testResultChanged":
			return { ...state, testResult: action.result };
	}
}

export function useWebdavAccountDialogState() {
	const [state, dispatch] = useReducer(
		webdavAccountDialogReducer,
		initialWebdavAccountDialogState,
	);

	return {
		...state,
		clearCredentials: () => dispatch({ type: "credentialsCleared" }),
		finishEdit: (closeDialog = true) =>
			dispatch({ type: "editCompleted", closeDialog }),
		openEditDialog: (account: WebdavAccountInfo) =>
			dispatch({ type: "editOpened", account }),
		setCreateDialogOpen: (open: boolean) =>
			dispatch({ type: "createOpenChanged", open }),
		setCredentialsDialogOpen: (open: boolean) =>
			dispatch({ type: "credentialsOpenChanged", open }),
		setCreating: (creating: boolean) =>
			dispatch({ type: "creatingChanged", creating }),
		setEditAccessMode: (accessMode: WebdavAccessMode) =>
			dispatch({ type: "editAccessModeChanged", accessMode }),
		setEditIsActive: (isActive: boolean) =>
			dispatch({ type: "editActiveChanged", isActive }),
		setEditDialogOpen: (open: boolean) =>
			dispatch({ type: "editOpenChanged", open }),
		setEditRootFolderId: (folderId: number | undefined) =>
			dispatch({ type: "editFolderChanged", folderId }),
		setNewPassword: (password: string) =>
			dispatch({ type: "passwordChanged", password }),
		setNewUsername: (username: string) =>
			dispatch({ type: "usernameChanged", username }),
		setSavingEdit: (saving: boolean) =>
			dispatch({ type: "savingEditChanged", saving }),
		setSelectedFolderId: (folderId: number | undefined) =>
			dispatch({ type: "folderChanged", folderId }),
		setAccessMode: (accessMode: WebdavAccessMode) =>
			dispatch({ type: "accessModeChanged", accessMode }),
		setTestResult: (result: boolean | null) =>
			dispatch({ type: "testResultChanged", result }),
		setTesting: (testing: boolean) =>
			dispatch({ type: "testingChanged", testing }),
		showCreatedCredentials: (
			credentials: WebdavCredentials,
			finishCreate = true,
		) => dispatch({ type: "created", credentials, finishCreate }),
	};
}
