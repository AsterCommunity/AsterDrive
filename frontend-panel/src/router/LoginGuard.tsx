import { Suspense } from "react";
import { Navigate, Outlet, useLocation } from "react-router-dom";
import { hasLinkTokenParam } from "@/lib/linkToken";
import { restrictedSessionTarget } from "@/lib/sessionStatus";
import { isExternalAuthLinkFlow } from "@/pages/login/authUrlAdapter";
import { useAuthStore } from "@/stores/authStore";
import { Loading } from "./Loading";

export function LoginGuard() {
	const { hash, search } = useLocation();
	const isAuthenticated = useAuthStore((s) => s.isAuthenticated);
	const isChecking = useAuthStore((s) => s.isChecking);
	const sessionStatus = useAuthStore((s) => s.user?.session_status);
	const mustChangePassword = useAuthStore(
		(s) => s.user?.must_change_password ?? false,
	);
	const restrictedTarget = restrictedSessionTarget(
		sessionStatus,
		mustChangePassword,
	);
	if (isAuthenticated && restrictedTarget) {
		return <Navigate to={restrictedTarget} replace />;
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
