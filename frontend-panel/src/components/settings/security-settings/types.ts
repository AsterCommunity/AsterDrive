export type SecurityFormErrors = Partial<
	Record<
		"confirmPassword" | "currentPassword" | "email" | "newPassword" | "totp",
		string
	>
>;
