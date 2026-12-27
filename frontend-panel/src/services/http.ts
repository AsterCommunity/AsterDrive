import type {
	AxiosInstance,
	AxiosRequestConfig,
	InternalAxiosRequestConfig,
} from "axios";
import axios, { AxiosHeaders } from "axios";
import { config } from "@/config/app";
import { isSessionAuthFailure, isTokenAuthError } from "@/lib/authErrors";
import { isCrossTabRefreshAuthFailure } from "@/lib/crossTabRefresh";
import type {
	ApiErrorCode,
	ApiErrorInfo as ApiErrorInfoPayload,
	ApiResponse,
} from "@/types/api";
import {
	ApiErrorCode as ApiErrorCodeValue,
	isApiErrorCode,
} from "@/types/api-helpers";
import { CSRF_HEADER_NAME, getCsrfToken } from "./csrf";

const client: AxiosInstance = axios.create({
	baseURL: config.apiBaseUrl,
	timeout: 30000,
	headers: { "Content-Type": "application/json" },
	withCredentials: true,
});

// Keep error-body parsing bounded; backend API error JSON should be tiny.
const MAX_ERROR_BLOB_SIZE_BYTES = 1_048_576;

// 不需要自动 refresh 的路径
// FIXME: 如果登录流程新增/调整未认证端点，同步检查 passkey 登录路径是否仍应跳过 refresh。
const SKIP_REFRESH_PATHS = [
	"/auth/refresh",
	"/auth/login",
	"/auth/mfa/challenge/verify",
	"/auth/mfa/challenge/email-code/send",
	"/auth/passkeys/login/start",
	"/auth/passkeys/login/finish",
	"/auth/register",
	"/auth/register/activate",
	"/auth/register/resend",
	"/auth/logout",
	"/auth/check",
	"/auth/contact-verification/confirm",
	"/auth/password/reset/request",
	"/auth/password/reset/confirm",
	"/auth/external-auth/providers",
	"/auth/external-auth/email-verification/start",
	"/auth/external-auth/email-verification/confirm",
	"/auth/setup",
];

function shouldSkipRefresh(url: string) {
	const pathOnly = url.split(/[?#]/, 1)[0] ?? url;
	if (SKIP_REFRESH_PATHS.some((path) => pathOnly.endsWith(path))) return true;
	if (pathOnly.includes("/auth/invitations/")) {
		return true;
	}
	if (
		pathOnly.includes("/auth/external-auth/") &&
		(pathOnly.endsWith("/start") || pathOnly.endsWith("/callback"))
	) {
		return true;
	}
	return pathOnly.includes("/s/") || pathOnly.includes("/public/");
}

function isUnsafeMethod(method?: string) {
	return !["get", "head", "options", "trace"].includes(
		(method ?? "get").toLowerCase(),
	);
}

function hasHeader(
	headers: InternalAxiosRequestConfig["headers"],
	name: string,
): boolean {
	if (!headers) {
		return false;
	}

	if ("get" in headers && typeof headers.get === "function") {
		return headers.get(name) != null;
	}

	return Object.keys(headers).some(
		(key) => key.toLowerCase() === name.toLowerCase(),
	);
}

function setHeader(
	request: InternalAxiosRequestConfig,
	name: string,
	value: string,
) {
	if (
		request.headers &&
		"set" in request.headers &&
		typeof request.headers.set === "function"
	) {
		request.headers.set(name, value);
		return;
	}

	request.headers = AxiosHeaders.from(request.headers ?? {});
	request.headers.set(name, value);
}

let isRefreshing = false;
let refreshPromise: Promise<void> | null = null;

export type ApiRequestConfig = Pick<
	AxiosRequestConfig,
	"data" | "headers" | "params" | "signal" | "responseType" | "timeout"
> & {
	/** Optional auth may refresh a session, but must never redirect a public page. */
	optionalAuth?: boolean;
	/** Receive successful 202 JSON data from endpoints that enqueue durable tasks. */
	accept202?: boolean;
};

type ApiErrorDetails = {
	diagnostic?: ApiErrorInfoPayload["diagnostic"];
	retryable?: boolean;
	status?: number;
};

export function isRequestCanceled(error: unknown): boolean {
	if (typeof axios.isCancel === "function" && axios.isCancel(error)) {
		return true;
	}

	if (typeof error !== "object" || error === null) {
		return false;
	}

	const code = "code" in error ? error.code : null;
	const name = "name" in error ? error.name : null;
	return code === "ERR_CANCELED" || name === "AbortError";
}

client.interceptors.request.use((request) => {
	const csrfToken = getCsrfToken();
	if (!csrfToken || !isUnsafeMethod(request.method)) {
		return request;
	}

	if (!hasHeader(request.headers, CSRF_HEADER_NAME)) {
		setHeader(request, CSRF_HEADER_NAME, csrfToken);
	}
	return request;
});

client.interceptors.response.use(
	(res) => res,
	async (error) => {
		if (isRequestCanceled(error)) {
			return Promise.reject(error);
		}

		const original = error.config as
			| (InternalAxiosRequestConfig & {
					_retry?: boolean;
					optionalAuth?: boolean;
			  })
			| undefined;
		const url = original?.url || "";
		let apiError = extractApiError(error);

		// 跳过公开端点的自动 refresh（避免把分享页误当成登录态接口）
		const shouldSkip = shouldSkipRefresh(url);
		const shouldTryRefresh =
			error.response?.status === 401 &&
			original &&
			!original._retry &&
			!shouldSkip;
		if (shouldTryRefresh && !apiError) {
			apiError = await extractApiErrorAsync(error);
		}
		if (shouldTryRefresh && isRefreshableAuthError(apiError ?? error)) {
			original._retry = true;

			if (!isRefreshing) {
				isRefreshing = true;
				refreshPromise = (async () => {
					const { useAuthStore } = await import("@/stores/authStore");
					await useAuthStore.getState().refreshToken();
				})().finally(() => {
					isRefreshing = false;
					refreshPromise = null;
				});
			}

			try {
				await refreshPromise;
				return client(original);
			} catch (refreshError) {
				if (original.optionalAuth) {
					return Promise.reject(error);
				}
				// 网络错误（离线）时不强制登出
				if (
					!isCrossTabRefreshAuthFailure(refreshError) &&
					!isSessionAuthFailure(refreshError)
				) {
					return Promise.reject(error);
				}
				const { forceLogout } = await import("@/stores/authStore");
				forceLogout();
				window.location.href = "/login";
				return Promise.reject(error);
			}
		}
		return Promise.reject(apiError ?? error);
	},
);

function isRefreshableAuthError(error: unknown): boolean {
	return isTokenAuthError(extractApiError(error) ?? error);
}

export class ApiError extends Error {
	code: ApiErrorCode;
	diagnostic?: ApiErrorInfoPayload["diagnostic"];
	retryable?: boolean;
	status?: number;

	constructor(
		code: ApiErrorCode,
		message: string,
		details: ApiErrorDetails = {},
	) {
		super(message);
		this.code = code;
		this.diagnostic = details.diagnostic;
		this.retryable = details.retryable;
		this.status = details.status;
	}
}

export function isApiErrorWithCode(
	error: unknown,
	code: ApiErrorCode,
): error is ApiError {
	return (
		typeof error === "object" &&
		error !== null &&
		"code" in error &&
		error.code === code
	);
}

export class ApiPendingError extends Error {
	retryAfterSeconds: number;

	constructor(message = "Request is still processing", retryAfterSeconds = 2) {
		super(message);
		this.retryAfterSeconds = retryAfterSeconds;
	}
}

function parseRetryAfterSeconds(value: string | null | undefined): number {
	if (!value) {
		return 2;
	}
	const seconds = Number.parseInt(value, 10);
	return Number.isFinite(seconds) && seconds > 0 ? seconds : 2;
}

function normalizeApiErrorInfo(
	value: ApiErrorInfoPayload | null | undefined,
): ApiErrorDetails {
	if (!value || typeof value !== "object") {
		return {};
	}

	return {
		diagnostic: "diagnostic" in value ? value.diagnostic : undefined,
		retryable:
			typeof value.retryable === "boolean" ? value.retryable : undefined,
	};
}

function extractApiErrorFromData(
	data: unknown,
	status: number | undefined,
): ApiError | null {
	if (typeof data === "string") {
		try {
			return extractApiErrorFromData(JSON.parse(data) as unknown, status);
		} catch {
			return null;
		}
	}

	if (typeof data !== "object" || data === null) {
		return null;
	}

	const code = "code" in data ? data.code : null;
	const message = "msg" in data ? data.msg : null;
	if (
		typeof code !== "string" ||
		!isApiErrorCode(code) ||
		typeof message !== "string"
	) {
		return null;
	}

	const errorInfo =
		"error" in data && typeof data.error === "object" ? data.error : null;

	return new ApiError(code, message, {
		...normalizeApiErrorInfo(errorInfo as ApiErrorInfoPayload | null),
		status,
	});
}

function extractApiError(error: unknown): ApiError | null {
	if (typeof error !== "object" || error === null) {
		return null;
	}

	const response =
		"response" in error && typeof error.response === "object"
			? error.response
			: null;
	if (response === null || response === undefined) {
		return null;
	}

	const data = "data" in response ? response.data : null;
	const status = "status" in response ? response.status : null;

	return extractApiErrorFromData(
		data,
		typeof status === "number" ? status : undefined,
	);
}

async function extractApiErrorAsync(error: unknown): Promise<ApiError | null> {
	const apiError = extractApiError(error);
	if (apiError) {
		return apiError;
	}

	if (typeof error !== "object" || error === null) {
		return null;
	}

	const response =
		"response" in error && typeof error.response === "object"
			? error.response
			: null;
	if (response === null || response === undefined) {
		return null;
	}

	const data = "data" in response ? response.data : null;
	if (!(data instanceof Blob)) {
		return null;
	}
	if (data.size > MAX_ERROR_BLOB_SIZE_BYTES) {
		return null;
	}

	try {
		const parsed = JSON.parse(await data.text()) as unknown;
		const status = "status" in response ? response.status : null;
		return extractApiErrorFromData(
			parsed,
			typeof status === "number" ? status : undefined,
		);
	} catch {
		return null;
	}
}

async function unwrap<T>(
	promise: Promise<{
		status: number;
		headers?: { [key: string]: unknown };
		data: ApiResponse<T>;
	}>,
	accept202 = false,
): Promise<T> {
	const { status, headers, data: resp } = await promise;
	if (status === 202 && !accept202) {
		const retryAfter =
			typeof headers?.["retry-after"] === "string"
				? headers["retry-after"]
				: undefined;
		throw new ApiPendingError(
			"Request is still processing",
			parseRetryAfterSeconds(retryAfter),
		);
	}
	if (resp.code !== ApiErrorCodeValue.Success) {
		throw new ApiError(resp.code, resp.msg, {
			...normalizeApiErrorInfo(resp.error),
			status,
		});
	}
	return resp.data as T;
}

/**
 * POSTs JSON to a route that answers with a redirect (cookie-intent flows).
 * The browser fetch follows the redirect and keeps its Set-Cookie headers;
 * resolves to the final URL the caller should navigate to.
 */
export async function postForRedirect(
	url: string,
	data: unknown,
): Promise<string> {
	const headers: Record<string, string> = {
		"Content-Type": "application/json",
	};
	const csrfToken = getCsrfToken();
	if (csrfToken) {
		headers[CSRF_HEADER_NAME] = csrfToken;
	}
	const response = await fetch(`${config.apiBaseUrl}${url}`, {
		body: JSON.stringify(data ?? {}),
		credentials: "include",
		headers,
		method: "POST",
	});
	if (!response.ok) {
		let payload: unknown = null;
		try {
			payload = await response.json();
		} catch {
			// Non-JSON error bodies fall through to the status-only error.
		}
		const apiError = extractApiErrorFromData(payload, response.status);
		if (apiError) {
			throw apiError;
		}
		throw new ApiError(
			ApiErrorCodeValue.InternalServerError,
			`request failed with status ${response.status}`,
			{ status: response.status },
		);
	}
	const finalUrl = new URL(response.url || url, window.location.href);
	return finalUrl.href;
}

export const api = {
	get: <T>(url: string, config?: ApiRequestConfig) =>
		unwrap<T>(client.get(url, config), config?.accept202),
	post: <T>(url: string, data?: unknown, config?: ApiRequestConfig) =>
		unwrap<T>(client.post(url, data, config), config?.accept202),
	put: <T>(url: string, data?: unknown, config?: ApiRequestConfig) =>
		unwrap<T>(client.put(url, data, config), config?.accept202),
	patch: <T>(url: string, data?: unknown, config?: ApiRequestConfig) =>
		unwrap<T>(client.patch(url, data, config), config?.accept202),
	delete: <T>(url: string, config?: ApiRequestConfig) =>
		unwrap<T>(client.delete(url, config), config?.accept202),
	download: (url: string, config?: ApiRequestConfig) =>
		client.get<Blob>(url, {
			...config,
			responseType: "blob",
			timeout: config?.timeout ?? 0,
		}),
	client,
};

function filenameFromContentDisposition(value: unknown): string | undefined {
	if (typeof value !== "string") return undefined;
	const encoded = value.match(/filename\*=UTF-8''([^;]+)/i)?.[1];
	if (encoded) {
		try {
			return decodeURIComponent(encoded.replace(/^"|"$/g, ""));
		} catch {
			return undefined;
		}
	}
	return (
		value.match(/filename="([^"]+)"/i)?.[1] ??
		value.match(/filename=([^;]+)/i)?.[1]?.trim()
	);
}

export async function downloadFile(
	url: string,
	config: ApiRequestConfig | undefined,
	fallbackFilename: string,
): Promise<void> {
	const response = await api.download(url, config);
	const filename =
		filenameFromContentDisposition(response.headers["content-disposition"]) ??
		fallbackFilename;
	const objectUrl = URL.createObjectURL(response.data);
	try {
		const link = document.createElement("a");
		link.href = objectUrl;
		link.download = filename;
		link.rel = "noopener";
		document.body.appendChild(link);
		link.click();
		link.remove();
	} finally {
		URL.revokeObjectURL(objectUrl);
	}
}
