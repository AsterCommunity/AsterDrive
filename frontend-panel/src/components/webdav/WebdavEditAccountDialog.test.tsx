import { fireEvent, render, screen } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import {
	buildEditRootFolderOptions,
	WebdavEditAccountDialog,
} from "@/components/webdav/WebdavEditAccountDialog";
import { DialogTestRoot } from "@/test/DialogTestRoot";
import type { WebdavAccountInfo } from "@/types/api";

vi.mock("@/components/ui/dialog", () => ({
	Dialog: (props: React.ComponentProps<typeof DialogTestRoot>) => (
		<DialogTestRoot {...props} />
	),
	DialogContent: ({ children }: { children: React.ReactNode }) => (
		<div>{children}</div>
	),
	DialogHeader: ({ children }: { children: React.ReactNode }) => (
		<div>{children}</div>
	),
	DialogFooter: ({ children }: { children: React.ReactNode }) => (
		<div>{children}</div>
	),
	DialogTitle: ({ children }: { children: React.ReactNode }) => (
		<h2>{children}</h2>
	),
	DialogDescription: ({ children }: { children: React.ReactNode }) => (
		<p>{children}</p>
	),
}));

vi.mock("@/components/ui/select", () => ({
	Select: ({
		children,
		disabled,
		items,
		onValueChange,
		value,
	}: {
		children: React.ReactNode;
		disabled?: boolean;
		items: ReadonlyArray<{ label: string; value: string }>;
		onValueChange: (value: string) => void;
		value: string;
	}) => (
		<div>
			<select
				data-testid="mock-select"
				disabled={disabled}
				value={value}
				onChange={(event) => onValueChange(event.target.value)}
			>
				{items.map((item) => (
					<option key={item.value} value={item.value}>
						{item.label}
					</option>
				))}
			</select>
			{children}
		</div>
	),
	SelectContent: () => null,
	SelectItem: () => null,
	SelectTrigger: () => null,
	SelectValue: () => null,
}));

const baseAccount: WebdavAccountInfo = {
	id: 7,
	user_id: 1,
	team_id: null,
	username: "living_room_tv",
	root_folder_id: 88,
	root_folder_path: "/Movies/4K",
	access_mode: "read_only",
	is_active: true,
	created_at: "2026-11-28T00:00:00Z",
	updated_at: "2026-11-28T00:00:00Z",
	user: null,
};

const topLevelOptions = [
	{ label: "All files", value: "__all__" },
	{ label: "/Movies", value: "10" },
	{ label: "/Work", value: "20" },
];

const accessModeOptions = [
	{ label: "Read & write", value: "read_write" as const },
	{ label: "Read-only", value: "read_only" as const },
];

describe("buildEditRootFolderOptions", () => {
	it("merges a nested root folder path into options so raw IDs are never shown", () => {
		const merged = buildEditRootFolderOptions(topLevelOptions, baseAccount);
		expect(merged).toEqual([
			{ label: "All files", value: "__all__" },
			{ label: "/Movies/4K", value: "88" },
			{ label: "/Movies", value: "10" },
			{ label: "/Work", value: "20" },
		]);
	});

	it("returns options unchanged when the current root folder is already present or null", () => {
		expect(
			buildEditRootFolderOptions(topLevelOptions, {
				...baseAccount,
				root_folder_id: 10,
				root_folder_path: "/Movies",
			}),
		).toBe(topLevelOptions);

		expect(
			buildEditRootFolderOptions(topLevelOptions, {
				...baseAccount,
				root_folder_id: null,
				root_folder_path: null,
			}),
		).toBe(topLevelOptions);
	});
});

describe("WebdavEditAccountDialog", () => {
	it("renders username as read-only without any password input and toggles save on change", () => {
		const onSave = vi.fn();
		const onRootFolderChange = vi.fn();
		const onAccessModeChange = vi.fn();

		const { rerender } = render(
			<WebdavEditAccountDialog
				open
				account={baseAccount}
				accessMode="read_only"
				accessModeLabel="Access mode"
				accessModeOptions={accessModeOptions}
				cancelLabel="Cancel"
				description="Edit scope"
				loadingLabel="Saving"
				noFoldersLabel="No folders"
				onAccessModeChange={onAccessModeChange}
				onOpenChange={vi.fn()}
				onRootFolderChange={onRootFolderChange}
				onSave={onSave}
				rootFolderId={88}
				rootFolderLabel="Access Scope"
				rootFolderOptions={topLevelOptions}
				saveLabel="Save"
				saving={false}
				title="Edit WebDAV Account"
				usernameHint="Immutable"
				usernameLabel="Username"
			/>,
		);

		const usernameInput = screen.getByLabelText("Username");
		expect(usernameInput).toHaveValue("living_room_tv");
		expect(usernameInput).toBeDisabled();
		expect(usernameInput).toHaveAttribute("readonly");
		expect(document.querySelector('input[type="password"]')).toBeNull();

		// Nested folder path is merged into the select options.
		expect(
			screen.getByRole("option", { name: "/Movies/4K" }),
		).toBeInTheDocument();

		// No changes yet -> Save is disabled.
		expect(screen.getByRole("button", { name: "Save" })).toBeDisabled();

		// Simulate changing root folder to Work (20) -> Save becomes enabled and triggers onSave.
		const selects = screen.getAllByTestId("mock-select");
		fireEvent.change(selects[1], { target: { value: "20" } });
		expect(onRootFolderChange).toHaveBeenCalledWith(20);

		rerender(
			<WebdavEditAccountDialog
				open
				account={baseAccount}
				accessMode="read_only"
				accessModeLabel="Access mode"
				accessModeOptions={accessModeOptions}
				cancelLabel="Cancel"
				description="Edit scope"
				loadingLabel="Saving"
				noFoldersLabel="No folders"
				onAccessModeChange={onAccessModeChange}
				onOpenChange={vi.fn()}
				onRootFolderChange={onRootFolderChange}
				onSave={onSave}
				rootFolderId={20}
				rootFolderLabel="Access Scope"
				rootFolderOptions={topLevelOptions}
				saveLabel="Save"
				saving={false}
				title="Edit WebDAV Account"
				usernameHint="Immutable"
				usernameLabel="Username"
			/>,
		);

		const saveButton = screen.getByRole("button", { name: "Save" });
		expect(saveButton).toBeEnabled();
		fireEvent.click(saveButton);
		expect(onSave.mock.calls).toStrictEqual([[{ root_folder_id: 20 }]]);
	});

	it("disables both selects while a save is in flight", () => {
		render(
			<WebdavEditAccountDialog
				open
				account={baseAccount}
				accessMode="read_write"
				accessModeLabel="Access mode"
				accessModeOptions={accessModeOptions}
				cancelLabel="Cancel"
				description="Edit scope"
				loadingLabel="Saving"
				noFoldersLabel="No folders"
				onAccessModeChange={vi.fn()}
				onOpenChange={vi.fn()}
				onRootFolderChange={vi.fn()}
				onSave={vi.fn()}
				rootFolderId={20}
				rootFolderLabel="Access Scope"
				rootFolderOptions={topLevelOptions}
				saveLabel="Save"
				saving
				title="Edit WebDAV Account"
				usernameHint="Immutable"
				usernameLabel="Username"
			/>,
		);

		for (const select of screen.getAllByTestId("mock-select")) {
			expect(select).toBeDisabled();
		}
		expect(screen.getByRole("button", { name: "Cancel" })).toBeDisabled();
		expect(screen.getByRole("button", { name: "Saving" })).toBeDisabled();
	});
});
