//! AsterDrive product capability projection for the Forge WebDAV protocol engine.

use aster_forge_webdav::dav_capability_profile;
use aster_forge_webdav::discovery::capability::{
    DavAutoVersion, DavCapabilityDeclaration, DavCapabilityPlanError, DavCapabilityProvider,
    DavCapabilitySnapshot, DavClass1Support, DavClass2Profile, DavClass2Support,
    DavCompatibilityCapabilities, DavComplianceClasses, DavLockingCapability, DavQuotaExtension,
    DavQuotaSupport, DavResourceState, DavVersionControlExtension, DavVersionControlSupport,
    DavVersioningCapabilities, DavVersioningState, plan_capabilities,
};
use aster_forge_webdav::discovery::extension::{DavExtensionPackage, DavExtensionSet};
use aster_forge_webdav::wire::request::{DavMethod, DavMethodSet};

use crate::webdav::backend::{DriveDavTarget, DriveDavTargetState};

pub(crate) struct DriveDavCapabilityProvider;

impl DriveDavCapabilityProvider {
    pub(crate) fn declaration_for(target: &DriveDavTarget) -> DavCapabilityDeclaration {
        let reserved_unmapped = target.reserved();
        let (resource, versioning) = match target.state() {
            DriveDavTargetState::Root => {
                (DavResourceState::MountRoot, DavVersioningState::Unsupported)
            }
            DriveDavTargetState::Folder(_) => (
                DavResourceState::Collection,
                DavVersioningState::Unsupported,
            ),
            DriveDavTargetState::File { versioning, .. } => (DavResourceState::File, *versioning),
            DriveDavTargetState::DeltavRevision(_) => {
                (DavResourceState::File, DavVersioningState::Version)
            }
            DriveDavTargetState::Unmapped => {
                (DavResourceState::Unmapped, DavVersioningState::Unsupported)
            }
        };
        Self::declaration_for_state(resource, versioning, reserved_unmapped)
    }

    pub(crate) fn declaration_for_state(
        resource: DavResourceState,
        versioning: DavVersioningState,
        reserved_unmapped: bool,
    ) -> DavCapabilityDeclaration {
        let methods = if reserved_unmapped {
            &[DavMethod::Options][..]
        } else {
            match (resource, versioning) {
                (DavResourceState::File, DavVersioningState::Version) => &[
                    DavMethod::Options,
                    DavMethod::Get,
                    DavMethod::Copy,
                    DavMethod::Propfind,
                    DavMethod::Report,
                ][..],
                (DavResourceState::MountRoot, _) => &[
                    DavMethod::Options,
                    DavMethod::Propfind,
                    DavMethod::Lock,
                    DavMethod::Unlock,
                ][..],
                (DavResourceState::Collection, _) => &[
                    DavMethod::Options,
                    DavMethod::Delete,
                    DavMethod::Copy,
                    DavMethod::Move,
                    DavMethod::Propfind,
                    DavMethod::Proppatch,
                    DavMethod::Lock,
                    DavMethod::Unlock,
                ][..],
                (DavResourceState::File, DavVersioningState::Versionable) => &[
                    DavMethod::Options,
                    DavMethod::Get,
                    DavMethod::Put,
                    DavMethod::Delete,
                    DavMethod::Copy,
                    DavMethod::Move,
                    DavMethod::Propfind,
                    DavMethod::Proppatch,
                    DavMethod::Lock,
                    DavMethod::Unlock,
                    DavMethod::VersionControl,
                ][..],
                (DavResourceState::File, DavVersioningState::Unsupported) => &[
                    DavMethod::Options,
                    DavMethod::Get,
                    DavMethod::Put,
                    DavMethod::Delete,
                    DavMethod::Copy,
                    DavMethod::Move,
                    DavMethod::Propfind,
                    DavMethod::Proppatch,
                    DavMethod::Lock,
                    DavMethod::Unlock,
                ][..],
                (
                    DavResourceState::File,
                    DavVersioningState::CheckedIn | DavVersioningState::CheckedOut,
                ) => &[
                    DavMethod::Options,
                    DavMethod::Get,
                    DavMethod::Put,
                    DavMethod::Delete,
                    DavMethod::Copy,
                    DavMethod::Move,
                    DavMethod::Propfind,
                    DavMethod::Proppatch,
                    DavMethod::Lock,
                    DavMethod::Unlock,
                    DavMethod::Report,
                    DavMethod::VersionControl,
                ][..],
                (DavResourceState::Unmapped, _) => &[
                    DavMethod::Options,
                    DavMethod::Put,
                    DavMethod::Mkcol,
                    DavMethod::Lock,
                    DavMethod::Unlock,
                ][..],
                (
                    DavResourceState::Principal
                    | DavResourceState::RedirectReference
                    | DavResourceState::AddMemberEndpoint,
                    _,
                ) => &[DavMethod::Options][..],
            }
        };
        let mut declaration =
            DavCapabilityDeclaration::new(resource, DavMethodSet::from_methods(methods));
        declaration.locking = if reserved_unmapped
            || versioning == DavVersioningState::Version
            || matches!(
                resource,
                DavResourceState::Principal
                    | DavResourceState::RedirectReference
                    | DavResourceState::AddMemberEndpoint
            ) {
            DavLockingCapability::Disabled
        } else {
            DavLockingCapability::Class2
        };
        declaration.compliance = DavComplianceClasses {
            class1: true,
            class3: false,
        };
        declaration.compatibility = DavCompatibilityCapabilities {
            ms_author_via: true,
        };
        if matches!(
            resource,
            DavResourceState::MountRoot | DavResourceState::Collection
        ) {
            declaration.extensions = DavExtensionSet::from_packages(&[DavExtensionPackage::Quota]);
        }
        if versioning != DavVersioningState::Unsupported {
            declaration.extensions =
                declaration
                    .extensions
                    .union(DavExtensionSet::from_packages(&[
                        DavExtensionPackage::VersionControl,
                    ]));
            declaration.versioning = DavVersioningCapabilities {
                state: versioning,
                auto_version: if versioning == DavVersioningState::CheckedIn {
                    DavAutoVersion::CheckoutCheckin
                } else {
                    DavAutoVersion::None
                },
                write_locked: false,
                auto_checkout_lock: false,
                allow_version_delete: false,
            };
        }
        declaration
    }

    pub(crate) fn snapshot_for_target(
        target: &DriveDavTarget,
    ) -> Result<DavCapabilitySnapshot, DavCapabilityPlanError> {
        plan_capabilities::<DriveDavCapabilityProvider>(Self::declaration_for(target))
    }

    pub(crate) fn snapshot_for(
        resource: DavResourceState,
        versioning: DavVersioningState,
    ) -> Result<DavCapabilitySnapshot, DavCapabilityPlanError> {
        plan_capabilities::<DriveDavCapabilityProvider>(Self::declaration_for_state(
            resource, versioning, false,
        ))
    }
}

impl DavClass1Support for DriveDavCapabilityProvider {}

impl DavClass2Support for DriveDavCapabilityProvider {}

impl DavQuotaSupport for DriveDavCapabilityProvider {}

impl DavVersionControlSupport for DriveDavCapabilityProvider {}

impl DavCapabilityProvider for DriveDavCapabilityProvider {
    type Profile = dav_capability_profile!(
        DavClass2Profile;
        DavQuotaExtension,
        DavVersionControlExtension
    );
}

#[cfg(test)]
mod tests {
    use super::DriveDavCapabilityProvider;
    use aster_forge_webdav::discovery::capability::{DavCapabilityProfile, DavCapabilityProvider};
    use aster_forge_webdav::discovery::extension::DavExtensionPackage;

    type Profile = <DriveDavCapabilityProvider as DavCapabilityProvider>::Profile;

    #[test]
    fn static_profile_allows_the_drive_extensions() {
        assert!(<Profile as DavCapabilityProfile<DriveDavCapabilityProvider>>::CLASS1);
        assert!(<Profile as DavCapabilityProfile<DriveDavCapabilityProvider>>::CLASS2);
        assert!(!<Profile as DavCapabilityProfile<DriveDavCapabilityProvider>>::CLASS3);
        assert!(
            <Profile as DavCapabilityProfile<DriveDavCapabilityProvider>>::EXTENSIONS
                .contains(DavExtensionPackage::Quota)
        );
        assert!(
            <Profile as DavCapabilityProfile<DriveDavCapabilityProvider>>::EXTENSIONS
                .contains(DavExtensionPackage::VersionControl)
        );
    }
}
