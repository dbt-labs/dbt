use std::sync::Arc;

use dbt_loader::loader_hooks::{LoaderHooks, NoOpLoaderHooks};
use dbt_loader::managed_profile::{ManagedProfileResolver, UnsupportedManagedProfileResolver};
use fs_deps::private_package::{LocalPrivatePackageResolver, PrivatePackageResolver};

pub struct LoaderFeature {
    pub hooks: Arc<dyn LoaderHooks>,
    pub private_package_resolver: Arc<dyn PrivatePackageResolver>,
    pub managed_profile_resolver: Arc<dyn ManagedProfileResolver>,
}

impl Default for LoaderFeature {
    fn default() -> Self {
        Self {
            hooks: Arc::new(NoOpLoaderHooks),
            private_package_resolver: Arc::new(LocalPrivatePackageResolver),
            managed_profile_resolver: Arc::new(UnsupportedManagedProfileResolver),
        }
    }
}
