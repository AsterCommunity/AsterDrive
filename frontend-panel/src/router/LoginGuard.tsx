import { Suspense } from "react";
import { Navigate, Outlet, useLocation } from "react-router-dom";
import { hasLinkTokenParam } from "@/lib/linkToken";
import { isExternalAuthLinkFlow } from "@/pages/login/authUrlAdapter";
import { useAuthStore } from "@/stores/authStore";
import { Loading } from "./Loading";

export function LoginGuard() {
	const { hash, search } = useLocation();
	const isAuthenticated = useAuthStore((s) => s.isAuthenticated);
	const isChecking = useAuthStore((s) => s.isChecking);
	const mustChangePassword = useAuthStore(
		(s) => s.user?.must_change_password ?? false,
	);
	if (isAuthenticated && mustChangePassword) {
		return <Navigate to="/force-password-change" replace />;
	}
	// A mailed link opens `/login#token=...`; a signed-in session confirms an
	// email change there instead of being bounced to the app shell.
	if (
		isAuthenticated &&
		!hasLinkTokenParam(hash) &&
		!isExternalAuthLinkFlow(search)
	) {
		return <Navigate to="/" replace />;
	}
	if (isChecking) return <Loading />;
	return (
		<Suspense fallback={<Loading />}>
			<Outlet />
		</Suspense>
	);
}
