import { Suspense } from "react";
import { Navigate, Outlet } from "react-router-dom";
import { restrictedSessionTarget } from "@/lib/sessionStatus";
import { useAuthStore } from "@/stores/authStore";
import { Loading } from "./Loading";

export function ProtectedRoute() {
	const isAuthenticated = useAuthStore((s) => s.isAuthenticated);
	const isChecking = useAuthStore((s) => s.isChecking);
	const sessionStatus = useAuthStore((s) => s.user?.session_status);
	const mustChangePassword = useAuthStore(
		(s) => s.user?.must_change_password ?? false,
	);
	if (!isAuthenticated && isChecking) return <Loading />;
	if (!isAuthenticated) return <Navigate to="/login" replace />;
	const target = restrictedSessionTarget(sessionStatus, mustChangePassword);
	if (target) return <Navigate to={target} replace />;
	return (
		<div
			className="animate-in fade-in duration-300"
			aria-busy={isChecking || undefined}
		>
			<Suspense fallback={<Loading />}>
				<Outlet />
			</Suspense>
		</div>
	);
}
