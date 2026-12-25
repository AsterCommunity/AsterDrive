import { createFolderViaApi, createTeamViaApi } from "./support/api";
import { authenticate, gotoAdminPage } from "./support/auth";
import { dialogByTitle, tableRowByCellText } from "./support/files";
import { uniqueAccountName, uniqueName } from "./support/fixtures";
import {
	apiJsonInPage,
	basicAuth,
	normalizeWebdavPrefix,
	webdavRequest,
} from "./support/network";
import { expect, test } from "./support/test";

test("retains generated credentials after closing creation and restores a newer draft", async ({
	page,
	request,
}) => {
	await authenticate(page, request);
	await page.goto("/settings/webdav");
	const username = uniqueAccountName("late-dav");
	let release = () => {};
	const responseGate = new Promise<void>((resolve) => {
		release = resolve;
	});
	let requestArrived = () => {};
	const arrived = new Promise<void>((resolve) => {
		requestArrived = resolve;
	});
	await page.route("**/api/v1/webdav-accounts", async (route) => {
		if (route.request().method() !== "POST") return route.continue();
		const response = await route.fetch();
		requestArrived();
		await responseGate;
		await route.fulfill({ response });
	});
	await page.getByRole("button", { name: "Create WebDAV Account" }).click();
	const createDialog = dialogByTitle(page, "Create WebDAV Account");
	await createDialog.getByLabel("Username", { exact: true }).fill(username);
	await createDialog
		.getByRole("button", { name: "Create", exact: true })
		.click();
	await arrived;
	await page.keyboard.press("Escape");
	await expect(createDialog).toHaveCount(0);
	await page.getByRole("button", { name: "Create WebDAV Account" }).click();
	await createDialog
		.getByLabel("Username", { exact: true })
		.fill("another-draft");
	release();
	const credentials = dialogByTitle(page, "Latest Credentials");
	await expect(credentials).toBeVisible();
	await expect(credentials.locator("input").nth(0)).toHaveValue(username);
	const passwordInputs = credentials.locator("input");
	const password = await passwordInputs.last().inputValue();
	expect(password.length).toBeGreaterThan(0);
	await expect(createDialog).toHaveCount(0);
	await page.keyboard.press("Escape");
	await expect(credentials).toHaveCount(0);
	await expect(
		createDialog.getByLabel("Username", { exact: true }),
	).toHaveValue("another-draft");
});

for (const scope of ["personal", "team"] as const) {
	test(`edits a ${scope} WebDAV account without undoing concurrent changes`, async ({
		page,
		request,
	}) => {
		await authenticate(page, request);
		const team =
			scope === "team" ? await createTeamViaApi(page, uniqueName("dav")) : null;
		const workspace = team ? `/api/v1/teams/${team.id}` : "/api/v1";
		const folder = await createFolderViaApi(page, workspace, uniqueName("dav"));
		const username = uniqueAccountName("edit-dav");
		const accounts = `${workspace}/webdav-accounts`;
		const account = await apiJsonInPage<{ id: number }>(page, accounts, {
			body: { username, access_mode: "read_write", root_folder_id: null },
			method: "POST",
			withCsrf: true,
		});
		const url = `${accounts}/${account.id}`;
		await page.goto(
			team ? `/settings/teams/${team.id}/webdav` : "/settings/webdav",
		);
		const row = tableRowByCellText(page, username);
		const edit = row.getByRole("button", { name: "Edit", exact: true });
		const dialog = dialogByTitle(page, "Edit WebDAV Account");
		const save = dialog.getByRole("button", { name: "Save", exact: true });
		async function saveEdit() {
			const pending = page.waitForResponse(
				(response) =>
					response.request().method() === "PATCH" &&
					new URL(response.url()).pathname === url,
			);
			await save.click();
			const response = await pending;
			expect(response.status()).toBe(200);
			await expect(dialog).toBeHidden();
			return response.request().postDataJSON();
		}

		await edit.click();
		await expect(dialog.locator("#webdav-edit-username")).toBeDisabled();
		await expect(dialog.locator('input[type="password"]')).toHaveCount(0);
		await expect(save).toBeDisabled();
		await apiJsonInPage(page, url, {
			body: { access_mode: "read_only" },
			method: "PATCH",
			withCsrf: true,
		});
		await dialog.locator("#webdav-edit-root-folder").click();
		await page
			.getByRole("option", { name: `/${folder.name}`, exact: true })
			.click();
		expect(await saveEdit()).toEqual({ root_folder_id: folder.id });
		await expect(row).toContainText("Read-only");
		await expect(row).toContainText(`/${folder.name}`);

		await edit.click();
		await dialog.locator("#webdav-edit-root-folder").click();
		await page.getByRole("option", { name: "All files (full access)" }).click();
		expect(await saveEdit()).toEqual({ root_folder_id: null });
		await expect(row).toContainText("All files");

		await edit.click();
		await expect(dialog).toBeVisible();
		await apiJsonInPage(page, url, {
			body: { root_folder_id: folder.id },
			method: "PATCH",
			withCsrf: true,
		});
		await dialog.locator("#webdav-edit-access-mode").click();
		await page.getByRole("option", { name: "Read & write" }).click();
		expect(await saveEdit()).toEqual({ access_mode: "read_write" });
		await page.reload();
		await expect(row).toContainText("Read & write");
		await expect(row).toContainText(`/${folder.name}`);

		// A missing root remains restricted until the user explicitly clears it.
		for (const path of ["folders", "trash/folder"]) {
			await apiJsonInPage(page, `${workspace}/${path}/${folder.id}`, {
				method: "DELETE",
				withCsrf: true,
			});
		}
		await page.reload();
		await expect(row).toContainText(`#${folder.id}`);
		await edit.click();
		const root = dialog.locator("#webdav-edit-root-folder");
		await expect(root).toContainText(`#${folder.id}`);
		await root.click();
		await page.getByRole("option", { name: "All files (full access)" }).click();
		expect(await saveEdit()).toEqual({ root_folder_id: null });
		await expect(row).toContainText("All files");

		const action = team
			? "team_webdav_account_update"
			: "webdav_account_update";
		await gotoAdminPage(page, `/admin/audit?action=${action}`, "Audit Log");
		const updates = page.getByRole("row").filter({ hasText: username });
		await expect(
			updates.filter({ hasText: `/${folder.name} → All files` }),
		).toHaveCount(1);
		await expect(
			updates.filter({ hasText: `All files → /${folder.name}` }),
		).toHaveCount(2);
		await expect(
			updates.filter({ hasText: `#${folder.id} → All files` }),
		).toHaveCount(1);
		await expect(updates.filter({ hasText: "{{" })).toHaveCount(0);

		await page.goto(
			team ? `/settings/teams/${team.id}/webdav` : "/settings/webdav",
		);
		await edit.click();
		await dialog.locator("#webdav-edit-active").click();
		expect(await saveEdit()).toEqual({ is_active: false });
		await expect(row).toContainText("Disabled");

		await edit.click();
		await dialog.locator("#webdav-edit-active").click();
		expect(await saveEdit()).toEqual({ is_active: true });
		await expect(row).toContainText("Active");
	});
}

test.describe
	.serial("WebDAV E2E", () => {
		test("creates a WebDAV account and exercises basic WebDAV methods", async ({
			page,
			request,
		}) => {
			await authenticate(page, request);

			const username = uniqueAccountName("pwdav");
			const password = "PlaywrightDav123!";
			const settings = await apiJsonInPage<{
				endpoint: string;
				prefix: string;
			}>(page, "/api/v1/webdav-accounts/settings");
			const prefix = normalizeWebdavPrefix(settings.prefix);
			const authHeader = basicAuth(username, password);
			const directoryName = uniqueName("pw-dav-dir");
			const fileName = `${uniqueName("pw-dav-file")}.txt`;
			const copiedFileName = `${uniqueName("pw-dav-copy")}.txt`;
			const movedFileName = `${uniqueName("pw-dav-moved")}.txt`;
			const fileContent = "WebDAV content from Playwright";
			const rootPath = `${prefix}/`;
			const directoryPath = `${rootPath}${directoryName}/`;
			const filePath = `${directoryPath}${fileName}`;
			const copiedFilePath = `${directoryPath}${copiedFileName}`;
			const movedFilePath = `${directoryPath}${movedFileName}`;

			await page.goto("/settings/webdav");
			await expect(
				page.getByRole("heading", { exact: true, name: "WebDAV" }),
			).toBeVisible();
			await page.getByRole("button", { name: "Create WebDAV Account" }).click();

			const createDialog = dialogByTitle(page, "Create WebDAV Account");
			await expect(createDialog).toBeVisible();
			await createDialog.getByLabel("Username", { exact: true }).fill(username);
			await createDialog.getByLabel("Password", { exact: true }).fill(password);
			await createDialog.getByRole("button", { name: "Create" }).click();

			const credentialsDialog = dialogByTitle(page, "Latest Credentials");
			await expect(credentialsDialog).toBeVisible();
			await credentialsDialog
				.getByRole("button", { name: "Test Connection" })
				.click();
			await expect(
				credentialsDialog.getByText("Connection successful", {
					exact: true,
				}),
			).toBeVisible({
				timeout: 30_000,
			});

			const rootListing = await webdavRequest(page, rootPath, {
				headers: {
					Authorization: authHeader,
					Depth: "0",
				},
				method: "PROPFIND",
			});
			expect(rootListing.status).toBe(207);

			const createDirectory = await webdavRequest(page, directoryPath, {
				headers: {
					Authorization: authHeader,
				},
				method: "MKCOL",
			});
			expect(createDirectory.status).toBe(201);

			const nestedListing = await webdavRequest(page, rootPath, {
				headers: {
					Authorization: authHeader,
					Depth: "1",
				},
				method: "PROPFIND",
			});
			expect(nestedListing.status).toBe(207);
			expect(nestedListing.text).toContain(directoryName);

			const putFile = await webdavRequest(page, filePath, {
				body: fileContent,
				headers: {
					Authorization: authHeader,
					"Content-Type": "text/plain",
				},
				method: "PUT",
			});
			expect([201, 204]).toContain(putFile.status);

			const getFile = await webdavRequest(page, filePath, {
				headers: {
					Authorization: authHeader,
				},
				method: "GET",
			});
			expect(getFile.status).toBe(200);
			expect(getFile.text).toContain(fileContent);

			const copyFile = await webdavRequest(page, filePath, {
				headers: {
					Authorization: authHeader,
					Destination: copiedFilePath,
				},
				method: "COPY",
			});
			expect([201, 204]).toContain(copyFile.status);

			const moveFile = await webdavRequest(page, copiedFilePath, {
				headers: {
					Authorization: authHeader,
					Destination: movedFilePath,
				},
				method: "MOVE",
			});
			expect([201, 204]).toContain(moveFile.status);

			const getMovedFile = await webdavRequest(page, movedFilePath, {
				headers: {
					Authorization: authHeader,
				},
				method: "GET",
			});
			expect(getMovedFile.status).toBe(200);
			expect(getMovedFile.text).toContain(fileContent);

			const lockResponse = await webdavRequest(page, filePath, {
				body: [
					'<?xml version="1.0" encoding="utf-8" ?>',
					'<D:lockinfo xmlns:D="DAV:">',
					"<D:lockscope><D:exclusive/></D:lockscope>",
					"<D:locktype><D:write/></D:locktype>",
					"<D:owner><D:href>playwright</D:href></D:owner>",
					"</D:lockinfo>",
				].join(""),
				headers: {
					Authorization: authHeader,
					"Content-Type": "application/xml",
					Depth: "0",
					Timeout: "Second-600",
				},
				method: "LOCK",
			});
			expect(lockResponse.status).toBe(200);
			expect(lockResponse.text).toContain("locktoken");

			await page.goto("/admin/locks");
			await expect(
				page.getByRole("heading", { exact: true, name: "WebDAV Locks" }),
			).toBeVisible({ timeout: 30_000 });
			const lockRow = tableRowByCellText(page, `/${directoryName}/${fileName}`);
			await expect(lockRow).toBeVisible({ timeout: 30_000 });
			await lockRow.getByRole("button").last().click();
			const unlockDialog = page.getByRole("alertdialog");
			await expect(unlockDialog).toBeVisible();
			await unlockDialog
				.getByRole("button", { exact: true, name: "Confirm" })
				.click();
			await expect(lockRow).toHaveCount(0, { timeout: 30_000 });

			const deleteMovedFile = await webdavRequest(page, movedFilePath, {
				headers: {
					Authorization: authHeader,
				},
				method: "DELETE",
			});
			expect([200, 204]).toContain(deleteMovedFile.status);

			const deleteFile = await webdavRequest(page, filePath, {
				headers: {
					Authorization: authHeader,
				},
				method: "DELETE",
			});
			expect([200, 204]).toContain(deleteFile.status);

			const deleteDirectory = await webdavRequest(page, directoryPath, {
				headers: {
					Authorization: authHeader,
				},
				method: "DELETE",
			});
			expect([200, 204]).toContain(deleteDirectory.status);
		});
	});
