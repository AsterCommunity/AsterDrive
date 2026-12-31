import { lazy, Suspense, useEffect, useState } from "react";
import { Navigate, Outlet } from "react-router-dom";
import { AdminLookupProvider } from "@/components/admin/AdminLookupProvider";
import { ensureI18nNamespaces } from "@/i18n";
import { logger } from "@/lib/logger";
import { restrictedSessionTarget } from "@/lib/sessionStatus";
import { useAuthStore } from "@/stores/authStore";
import { Loading } from "./Loading";

const AdminSiteUrlMismatchPrompt = lazy(() =>
	import("@/components/layout/AdminSiteUrlMismatchPrompt").then((module) => ({
		default: module.AdminSiteUrlMismatchPrompt,
	})),
);

export function AdminRoute() {
	const user = useAuthStore((s) => s.user);
	const isChecking = useAuthStore((s) => s.isChecking);
	const isAuthenticated = useAuthStore((s) => s.isAuthenticated);
	const [adminLocaleReady, setAdminLocaleReady] = useState(false);

	useEffect(() => {
		if (!isAuthenticated || user?.role !== "admin") {
			setAdminLocaleReady(false);
			return;
		}

		let cancelled = false;
		void (async () => {
			try {
				await ensureI18nNamespaces(["admin", "core"]);
			} catch (error) {
				if (!cancelled) {
					logger.warn("failed to load admin locale namespaces", error);
				}
			}
			if (!cancelled) {
				setAdminLocaleReady(true);
			}
		})();

		return () => {
			cancelled = true;
		};
	}, [isAuthenticated, user?.role]);

	if (!isAuthenticated && isChecking) return <Loading />;
	if (!isAuthenticated) return <Navigate to="/login" replace />;
	if (!user && isChecking) return <Loading />;
	const restrictedTarget = restrictedSessionTarget(
		user?.session_status,
		user?.must_change_password ?? false,
	);
	if (restrictedTarget) {
		return <Navigate to={restrictedTarget} replace />;
	}
	if (user?.role !== "admin") return <Navigate to="/" replace />;
	if (!adminLocaleReady) return <Loading />;
	return (
		<div aria-busy={isChecking || undefined}>
			<Suspense fallback={<Loading />}>
				<AdminSiteUrlMismatchPrompt />
				<AdminLookupProvider key={user.id}>
					<Outlet />
				</AdminLookupProvider>
			</Suspense>
		</div>
	);
}
