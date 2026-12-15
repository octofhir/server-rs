//! Canonical package bootstrap, schema preparation and runtime installation.
//!
//! # Contents
//! Registry publication, configured registry/URL/local sources, FHIR release checks,
//! embedded packages and conversion into database-backed validation schemas.
//!
//! # Invariants
//! Local sources use their published manifest and are required when configured.
//! Package resources and compiled schemas remain on the existing canonical-manager
//! boundary; incompatible core releases are not compiled into the active model.

use std::sync::{Arc, OnceLock, RwLock};

use crate::config::{AppConfig, PackageSpec};
use arc_swap::ArcSwap;
use octofhir_core::fhir::FhirVersion;
use octofhir_db_postgres::PostgresPackageStore;
use octofhir_fhirschema::types::StructureDefinition;
use std::str::FromStr;

/// Information about a loaded canonical package.
#[derive(Debug, Clone)]
pub struct LoadedPackage {
    pub id: String,
    pub version: Option<String>,
    pub path: Option<String>,
    pub url: Option<String>,
}

/// Minimal, internal registry abstraction. This intentionally hides the
/// external canonical manager so we can evolve integration without
/// touching the rest of the codebase.
#[derive(Debug, Default, Clone)]
pub struct CanonicalRegistry {
    packages: Vec<LoadedPackage>,
    // Configured pins after resolving archive manifests, before adding implicit packages.
    pub(crate) configured_roots: Vec<(String, String)>,
    offline: bool,
    storage_provider_ids: std::collections::BTreeSet<String>,
    manager: Option<std::sync::Arc<octofhir_canonical_core::CanonicalManager>>,
}

impl CanonicalRegistry {
    pub fn new() -> Self {
        Self {
            packages: Vec::new(),
            configured_roots: Vec::new(),
            offline: false,
            storage_provider_ids: Default::default(),
            manager: None,
        }
    }

    pub fn list(&self) -> &[LoadedPackage] {
        &self.packages
    }

    fn add(&mut self, pkg: LoadedPackage) {
        self.packages.push(pkg)
    }
}

static REGISTRY: OnceLock<Arc<RwLock<CanonicalRegistry>>> = OnceLock::new();

/// Lock-free manager access using ArcSwap for high-performance reads.
/// This avoids RwLock contention in the hot path of terminology lookups.
static MANAGER: OnceLock<ArcSwap<Option<Arc<octofhir_canonical_core::CanonicalManager>>>> =
    OnceLock::new();

pub fn set_registry(reg: Arc<RwLock<CanonicalRegistry>>) {
    // Initialize the lock-free manager cache from the registry
    if let Ok(guard) = reg.read() {
        let manager_opt = guard.manager.clone();
        let _ = MANAGER.get_or_init(|| ArcSwap::from_pointee(manager_opt));
    }
    let _ = REGISTRY.set(reg);
}

/// Update the lock-free manager cache. Called when rebuilding the registry.
fn update_manager_cache(manager: Option<Arc<octofhir_canonical_core::CanonicalManager>>) {
    if let Some(swap) = MANAGER.get() {
        swap.store(Arc::new(manager));
    } else {
        let _ = MANAGER.get_or_init(|| ArcSwap::from_pointee(manager));
    }
}

pub fn get_registry() -> Option<&'static Arc<RwLock<CanonicalRegistry>>> {
    REGISTRY.get()
}

pub fn with_registry<R>(f: impl FnOnce(&CanonicalRegistry) -> R) -> Option<R> {
    get_registry().and_then(|arc| arc.read().ok().map(|g| f(&g)))
}

/// Initialize the canonical registry from configuration. This performs
/// best-effort loading: it logs failures but keeps successfully loaded packages.
/// Configured local packages must install and prepare all their schemas; failures
/// in those required sources prevent startup.
pub async fn init_from_config_async(
    cfg: &AppConfig,
) -> Result<Arc<RwLock<CanonicalRegistry>>, String> {
    let reg = Box::pin(build_registry_with_manager(cfg)).await?;
    Ok(Arc::new(RwLock::new(reg)))
}

/// Rebuild the registry from configuration and atomically swap its contents.
/// If a global registry is not yet set, this initializes it.
pub async fn rebuild_from_config_async(cfg: &AppConfig) -> Result<(), String> {
    let new_val = Box::pin(build_registry_with_manager(cfg)).await?;
    // Update lock-free manager cache first
    update_manager_cache(new_val.manager.clone());
    if let Some(global) = get_registry() {
        if let Ok(mut guard) = global.write() {
            *guard = new_val;
        }
    } else {
        set_registry(Arc::new(RwLock::new(new_val)));
    }
    Ok(())
}

fn configured_storage_provider_ids(cfg: &AppConfig) -> std::collections::BTreeSet<String> {
    cfg.packages
        .load
        .iter()
        .filter_map(|spec| match spec {
            PackageSpec::S3 { s3, .. } => Some(s3.provider.clone()),
            _ => None,
        })
        .collect()
}
pub(crate) fn storage_provider_referenced(id: &str) -> bool {
    with_registry(|registry| registry.storage_provider_ids.contains(id)).unwrap_or(false)
}

fn build_registry(cfg: &AppConfig) -> CanonicalRegistry {
    let mut registry = CanonicalRegistry::new();
    registry.offline = cfg.packages.offline;
    registry.storage_provider_ids = configured_storage_provider_ids(cfg);
    for item in &cfg.packages.load {
        match normalize_spec(item) {
            Ok(pkg) => registry.add(pkg),
            Err(e) => tracing::error!(error.kind = "package-parse", message = %e),
        }
    }
    registry
}

/// Get a clone of the underlying canonical manager, if available.
///
/// Uses lock-free ArcSwap for high-performance reads without RwLock contention.
/// This is critical for terminology lookups which happen on every validation.
pub fn get_manager() -> Option<Arc<octofhir_canonical_core::CanonicalManager>> {
    // Fast path: use lock-free ArcSwap
    if let Some(swap) = MANAGER.get() {
        let guard = swap.load();
        if let Some(ref manager) = **guard {
            return Some(Arc::clone(manager));
        }
    }
    // Fallback: check registry (for initialization edge cases)
    get_registry().and_then(|arc| arc.read().ok().and_then(|g| g.manager.clone()))
}

async fn build_registry_with_manager(cfg: &AppConfig) -> Result<CanonicalRegistry, String> {
    use octofhir_canonical_core::traits::PackageStore;
    use octofhir_canonical_core::{CanonicalManager, FcmConfig};

    // Start with default FCM config; allow env overrides and quick init flags
    let mut fcm_cfg = FcmConfig::default();
    fcm_cfg.apply_env_overrides();
    let desired = parse_fhir_version(&cfg.fhir.version)
        .ok_or_else(|| format!("unsupported fhir.version: {}", cfg.fhir.version))?;
    let base_dir = cfg
        .packages
        .path
        .clone()
        .unwrap_or_else(|| ".fhir".to_string());
    let base = std::path::PathBuf::from(&base_dir);
    fcm_cfg.storage.packages_dir = base.join("packages");
    fcm_cfg.storage.cache_dir = base.join("cache");
    let policy = Arc::new(crate::egress::EgressPolicy::from_server_config(
        &cfg.server,
    )?);
    // Initialize PostgreSQL storage FIRST to check for already-installed packages
    let pg_cfg = cfg
        .storage
        .postgres
        .as_ref()
        .ok_or_else(|| "storage.postgres configuration is required".to_string())?;

    // Create PostgreSQL pool for FCM (separate from main storage pool)
    let pg_pool = create_fcm_postgres_pool(pg_cfg)
        .await
        .map_err(|e| format!("failed to create FCM PostgreSQL pool: {e}"))?;

    crate::storage_providers::store::bootstrap(&pg_pool, &cfg.storage_providers, &policy).await?;
    let mut sources = crate::package_source::PreparedSources::load(
        cfg.packages.load.clone(),
        desired,
        fcm_cfg.storage.cache_dir.clone(),
        policy,
        &pg_pool,
    )
    .await?;

    tracing::info!(
        base_dir = %base_dir,
        packages_dir = %fcm_cfg.storage.packages_dir.display(),
        cache_dir = %fcm_cfg.storage.cache_dir.display(),
        "canonical manager directory configuration"
    );

    // Ensure required directories exist (including index dir mentioned in config comments)
    let index_dir = base.join("index");
    for dir in [
        &base,
        &fcm_cfg.storage.packages_dir,
        &fcm_cfg.storage.cache_dir,
        &index_dir,
    ] {
        match tokio::fs::create_dir_all(dir).await {
            Ok(()) => {
                tracing::debug!("created/verified directory: {:?}", dir);
            }
            Err(e) => {
                tracing::error!(
                    "FAILED to create directory {:?}: {} (this may cause package installation to fail)",
                    dir,
                    e
                );
            }
        }
    }

    // Collect installable specs (require id and version)
    let mut install_specs: Vec<LoadedPackage> = Vec::new();
    for (index, item) in cfg.packages.load.iter().enumerate() {
        match normalize_spec(item) {
            Ok(mut pkg) => {
                if let Some(local) = sources.configured(index) {
                    pkg.id = local.name.clone();
                    pkg.version = Some(local.version.clone());
                }
                if let (id, Some(ver)) = (pkg.id.clone(), pkg.version.clone()) {
                    fcm_cfg.add_package(&id, &ver, Some(1));
                    install_specs.push(pkg);
                } else if cfg.packages.offline {
                    return Err(format!(
                        "Offline package {} requires an exact version",
                        pkg.id
                    ));
                } else {
                    tracing::warn!("skipping package without version for canonical manager");
                }
            }
            Err(e) if cfg.packages.offline => return Err(e),
            Err(e) => tracing::error!(error.kind = "package-parse", message = %e),
        }
    }

    tracing::info!(fhir.version = %display_fhir(desired), configured = %cfg.fhir.version, "FHIR version resolved");

    let configured_roots = package_pins(&install_specs);

    // If no packages configured, add the default FHIR core package for the chosen version
    if install_specs.is_empty() {
        let (core_id, core_ver) = default_core_for(desired);
        tracing::info!(
            "no packages configured; using default core {}@{}",
            core_id,
            core_ver
        );
        fcm_cfg.add_package(&core_id, &core_ver, Some(1));
        install_specs.push(LoadedPackage {
            id: core_id,
            version: Some(core_ver),
            path: None,
            url: None,
        });
    }

    // Add SQL on FHIR package when feature is enabled
    if cfg.sql_on_fhir.enabled {
        // SQL on FHIR 3.0.0 (HL7 continuous build): ViewDefinition as a
        // resource (http://hl7.org/fhir/StructureDefinition/ViewDefinition)
        // with its search parameters, the SQLQuery / SQLView profiles, the
        // SQLRun / SQLExport operations and their code systems.
        let sof_id = SOF_PACKAGE.to_string();
        let sof_ver = SOF_PACKAGE_VERSION.to_string();
        let sof_url = Some(SOF_PACKAGE_URL.to_string());

        // Check if not already in the list
        let already_added = install_specs.iter().any(|pkg| pkg.id == sof_id);
        if !already_added {
            tracing::info!(
                "SQL on FHIR enabled; adding package {}@{} from URL",
                sof_id,
                sof_ver
            );
            // Note: We don't call fcm_cfg.add_package for URL-based packages
            // since they're not in the registry
            install_specs.push(LoadedPackage {
                id: sof_id,
                version: Some(sof_ver),
                path: None,
                url: sof_url,
            });
        }
    }

    // Auto-load HL7 terminology package for the FHIR version
    // This provides local ValueSets/CodeSystems and prevents remote calls to tx.fhir.org
    {
        let (term_id, term_ver) = default_terminology_for(desired);

        // Check if not already in the list
        let already_added = install_specs.iter().any(|pkg| pkg.id == term_id);
        if !already_added {
            tracing::info!(
                "Auto-loading terminology package {}@{} for FHIR {}",
                term_id,
                term_ver,
                display_fhir(desired)
            );
            fcm_cfg.add_package(&term_id, &term_ver, Some(1));
            install_specs.push(LoadedPackage {
                id: term_id,
                version: Some(term_ver),
                path: None,
                url: None,
            });
        }
    }

    // NOTE: For R4/R4B, SubscriptionTopic is loaded via our internal octofhir-subscription IG
    // (see load_embedded_package calls below). The external hl7.fhir.uv.subscriptions-backport
    // IG only provides profiles/extensions, not the base SubscriptionTopic resource definition.

    // Package install and schema conversion check-then-write shared tables;
    // other instances booting against this database wait until we finish.
    let _bootstrap_lock = octofhir_db_postgres::BootstrapLock::acquire(&pg_pool)
        .await
        .map_err(|e| format!("failed to acquire bootstrap lock: {e}"))?;

    // Create PostgresPackageStore (implements both PackageStore and SearchStorage)
    let postgres_store = Arc::new(PostgresPackageStore::new(pg_pool));

    // Check which packages are already installed in the database
    let installed_packages: std::collections::HashSet<String> =
        match postgres_store.list_packages().await {
            Ok(pkgs) => pkgs
                .iter()
                .map(|p| format!("{}@{}", p.name, p.version))
                .collect(),
            Err(e) if cfg.packages.offline => {
                return Err(format!(
                    "Cannot list installed packages in offline mode: {e}"
                ));
            }
            Err(e) => {
                tracing::warn!("failed to list installed packages: {}", e);
                std::collections::HashSet::new()
            }
        };

    if cfg.packages.offline {
        let roots = install_specs.clone();
        let installed = installed_packages.clone();
        let cache = fcm_cfg.storage.cache_dir.clone();
        sources = tokio::task::spawn_blocking(move || {
            sources.prepare_offline(&roots, &installed, &cache, desired)?;
            Ok::<_, String>(sources)
        })
        .await
        .map_err(|e| format!("Offline package preparation failed: {e}"))??;
        // URL origins may be cached/installed, but offline installation never uses HTTP.
        for spec in &mut install_specs {
            spec.url = None;
        }
    }
    fcm_cfg.local_packages = sources.local_packages();
    let local_packages = fcm_cfg.local_packages.clone();

    // Filter out already-installed packages from preflight check
    // Skip preflight for URL-based packages as they don't come from registry
    let packages_to_validate: Vec<(String, String)> = install_specs
        .iter()
        .filter(|pkg| {
            if cfg.packages.offline
                || pkg.url.is_some()
                || pkg.path.is_some()
                || local_packages.iter().any(|local| {
                    local.name == pkg.id && pkg.version.as_deref() == Some(&local.version)
                })
            {
                // Local manifests were validated before manager construction; private
                // package names must never be looked up in the public registry.
                return false;
            }
            if let Some(ref version) = pkg.version {
                let key = format!("{}@{}", pkg.id, version);
                if installed_packages.contains(&key) {
                    tracing::info!(package = %key, "package already installed, skipping preflight");
                    false
                } else {
                    true
                }
            } else {
                false
            }
        })
        .map(|pkg| (pkg.id.clone(), pkg.version.clone().unwrap()))
        .collect();

    // Only do network preflight for packages that aren't already installed
    let storage = fcm_cfg.get_expanded_storage_config();
    let registry_client = if cfg.packages.offline {
        tracing::info!("Package registry access disabled (offline)");
        None
    } else {
        let client = octofhir_canonical_core::registry::RegistryClient::new(
            &fcm_cfg.registry,
            storage.cache_dir.clone(),
        )
        .await
        .map_err(|e| format!("registry init error: {e}"))?;
        if !packages_to_validate.is_empty() {
            preflight_validate_all(&client, &packages_to_validate, desired).await?;
        }
        Some(client)
    };
    let source_registry = crate::package_source::SourceRegistry::new(registry_client, sources);

    // Create manager with PostgreSQL storage
    let manager: std::sync::Arc<CanonicalManager> = match CanonicalManager::new_with_components(
        fcm_cfg,
        postgres_store.clone(),
        Arc::new(source_registry),
        postgres_store.clone(),
    )
    .await
    {
        Ok(m) => {
            tracing::info!("canonical manager initialized with PostgreSQL storage");
            std::sync::Arc::new(m)
        }
        Err(e) => {
            tracing::error!("failed to initialize canonical manager: {}", e);
            if cfg.packages.offline || !local_packages.is_empty() {
                return Err(format!(
                    "Cannot initialize required local package manager: {e}"
                ));
            }
            return Ok(build_registry(cfg));
        }
    };

    // Install configured packages (manager handles dependencies)
    // Only install packages that aren't already in the database
    let fhir_version_str = desired.release_name();

    // Collect packages to install (filter out already installed)
    let packages_to_install: Vec<&LoadedPackage> = install_specs
        .iter()
        .filter(|pkg| {
            if let Some(ref version) = pkg.version {
                let key = format!("{}@{}", pkg.id, version);
                if installed_packages.contains(&key) {
                    tracing::debug!(package = %key, "package already installed, skipping install");
                    false
                } else {
                    true
                }
            } else {
                false
            }
        })
        .collect();

    // Install all packages in a single batch call for efficiency
    let install_start = std::time::Instant::now();
    let batch_specs: Vec<octofhir_canonical_core::PackageSpec> = packages_to_install
        .iter()
        .map(|pkg| {
            tracing::info!(
                package = %pkg.id,
                version = ?pkg.version,
                url = ?pkg.url,
                "queued package for batch installation"
            );
            octofhir_canonical_core::PackageSpec {
                name: pkg.id.clone(),
                version: pkg.version.clone().unwrap_or_default(),
                priority: 1,
                url: pkg.url.clone(),
            }
        })
        .collect();

    let mut successfully_installed: Vec<(String, String)> = Vec::new();
    if !batch_specs.is_empty() {
        // Split: registry-resolvable packages get the parallel pipeline
        // (concurrent downloads + extracts + one DB batch); URL-pinned
        // packages bypass it because `install_packages_parallel`'s Stage 0
        // resolves dependencies via the registry and fails on URL-only
        // entries (no metadata route). Doing them sequentially via the
        // batch path keeps the URL package working while letting the
        // registry-side packages parallelise.
        let (url_specs, registry_specs): (Vec<_>, Vec<_>) =
            batch_specs.into_iter().partition(|s| s.url.is_some());

        tracing::info!(
            registry = registry_specs.len(),
            url = url_specs.len(),
            "Installing packages: registry batch in parallel, URL packages sequential"
        );

        // Registry batch
        if !registry_specs.is_empty() {
            let spec_names: Vec<_> = registry_specs
                .iter()
                .map(|s| (s.name.clone(), s.version.clone()))
                .collect();
            match manager.install_packages_parallel(registry_specs).await {
                Ok(()) => {
                    tracing::info!(
                        count = spec_names.len(),
                        elapsed_ms = install_start.elapsed().as_millis(),
                        "Registry packages installed via parallel pipeline"
                    );
                    successfully_installed.extend(spec_names);
                }
                Err(e) => {
                    if cfg.packages.offline || !local_packages.is_empty() {
                        return Err(format!(
                            "Required local package dependency installation failed: {e}"
                        ));
                    }
                    tracing::error!(
                        error = %e,
                        "Parallel pipeline failed; falling back to per-package install"
                    );
                    for (name, version) in spec_names {
                        let spec = octofhir_canonical_core::PackageSpec {
                            name: name.clone(),
                            version: version.clone(),
                            priority: 1,
                            url: None,
                        };
                        match manager.install_packages_batch(vec![spec]).await {
                            Ok(()) => {
                                tracing::info!(package = %name, version = %version, "installed package");
                                successfully_installed.push((name, version));
                            }
                            Err(e) => {
                                tracing::error!(package = %name, version = %version, error = %e, "failed to install package");
                            }
                        }
                    }
                }
            }
        }

        // URL packages — must go via batch (no registry metadata).
        // Send them all in one batch call so they pipeline internally.
        if !url_specs.is_empty() {
            let url_names: Vec<_> = url_specs
                .iter()
                .map(|s| (s.name.clone(), s.version.clone()))
                .collect();
            match manager.install_packages_batch(url_specs).await {
                Ok(()) => {
                    tracing::info!(count = url_names.len(), "URL-pinned packages installed");
                    successfully_installed.extend(url_names);
                }
                Err(e) => {
                    if cfg.packages.offline || !local_packages.is_empty() {
                        return Err(format!("Required package URL installation failed: {e}"));
                    }
                    tracing::error!(
                        error = %e,
                        "URL-pinned package batch install failed"
                    );
                }
            }
        }
    }

    // Configured local packages are required: startup must not silently omit a private IG.
    for local in &local_packages {
        if !manager
            .storage()
            .has_package(&local.name, &local.version)
            .await
            .map_err(|e| e.to_string())?
        {
            return Err(format!(
                "Required local package {}@{} failed to install",
                local.name, local.version
            ));
        }
    }

    // Convert schemas for all packages concurrently
    let conversion_start = std::time::Instant::now();
    let schema_packages: Vec<_> = manager
        .storage()
        .list_packages()
        .await
        .map_err(|e| e.to_string())?
        .into_iter()
        // Explicit non-core IG roots may intentionally supply cross-release
        // definitions (for example additional resources with embedded backports).
        // Dependency core packages must never replace the active release's types.
        .filter(|package| {
            let is_core = package.name.starts_with("hl7.fhir.") && package.name.ends_with(".core");
            parse_fhir_version(&package.fhir_version) == Some(desired)
                || !is_core
                    && install_specs.iter().any(|root| {
                        root.id == package.name
                            && root.version.as_deref() == Some(package.version.as_str())
                    })
        })
        .collect();
    let conversion_count = schema_packages.len();
    tracing::info!(
        count = conversion_count,
        "converting schemas for all packages concurrently"
    );

    let conversion_futures: Vec<_> = schema_packages
        .iter()
        .map(|pkg| {
            let store = postgres_store.clone();
            let pkg_id = pkg.name.clone();
            let version = pkg.version.clone();
            let fhir_ver = fhir_version_str.to_string();
            async move {
                if let Err(e) =
                    convert_and_store_package_schemas(&store, &pkg_id, &version, &fhir_ver).await
                {
                    tracing::warn!(
                        package = %pkg_id,
                        version = %version,
                        error = %e,
                        "failed to convert schemas for package"
                    );
                }
            }
        })
        .collect();

    futures::future::join_all(conversion_futures).await;
    for local in local_packages.iter().filter(|local| {
        schema_packages
            .iter()
            .any(|package| package.name == local.name && package.version == local.version)
    }) {
        let definitions = postgres_store
            .find_resources_by_package_and_type(&local.name, &local.version, "StructureDefinition")
            .await
            .map_err(|e| e.to_string())?;
        let converted = postgres_store
            .count_fhirschemas_for_package_version(&local.name, &local.version, fhir_version_str)
            .await
            .map_err(|e| e.to_string())?;
        if converted as usize != definitions.len() {
            return Err(format!(
                "Local package {}@{} has unconverted StructureDefinitions ({}/{})",
                local.name,
                local.version,
                converted,
                definitions.len()
            ));
        }
    }
    tracing::info!(
        count = conversion_count,
        elapsed_ms = conversion_start.elapsed().as_millis(),
        "schema conversion completed"
    );

    // Load embedded packages: octofhir-auth and octofhir-app
    // These packages are split for better organization: auth resources vs app resources
    let fhir_version = desired.release_name();

    // Helper function to load an embedded package
    async fn load_embedded_package(
        postgres_store: &PostgresPackageStore,
        package_name: &str,
        package_version: &str,
        fhir_version: &str,
        resources_list: &[(&str, &str)],
    ) -> bool {
        tracing::info!(
            package = package_name,
            version = package_version,
            fhir_version = fhir_version,
            "Loading embedded package"
        );

        let embedded_resources: Result<Vec<(String, serde_json::Value)>, String> = resources_list
            .iter()
            .map(|(filename, content)| {
                let resource: serde_json::Value = serde_json::from_str(content)
                    .map_err(|e| format!("Failed to parse {}: {}", filename, e))?;
                let resource_type = resource["resourceType"]
                    .as_str()
                    .ok_or_else(|| format!("Missing resourceType in {}", filename))?
                    .to_string();
                Ok((resource_type, resource))
            })
            .collect();

        match embedded_resources {
            Ok(resources) => {
                let loaded_ok = {
                    match postgres_store
                        .load_from_embedded(package_name, package_version, fhir_version, resources)
                        .await
                    {
                        Ok(()) => {
                            tracing::info!(
                                package = package_name,
                                version = package_version,
                                fhir_version = fhir_version,
                                "Successfully loaded embedded package"
                            );
                            true
                        }
                        Err(e) => {
                            tracing::error!(
                                package = package_name,
                                version = package_version,
                                error = %e,
                                "Failed to load embedded package"
                            );
                            false
                        }
                    }
                };

                // Convert and store FHIRSchemas
                if loaded_ok
                    && let Err(e) = convert_and_store_package_schemas(
                        postgres_store,
                        package_name,
                        package_version,
                        fhir_version,
                    )
                    .await
                {
                    tracing::warn!(
                        package = package_name,
                        version = package_version,
                        error = %e,
                        "Failed to convert schemas for embedded package"
                    );
                }

                loaded_ok
            }
            Err(e) => {
                tracing::error!(
                    package = package_name,
                    error = %e,
                    "Failed to parse embedded resources"
                );
                false
            }
        }
    }

    // Load embedded packages concurrently — each writes to disjoint package
    // rows so there's no DB-side contention. Hot path on cold-boot.
    let embedded_start = std::time::Instant::now();
    let auth_fut = load_embedded_package(
        &postgres_store,
        "octofhir-auth",
        "0.1.0",
        fhir_version,
        crate::bootstrap::EMBEDDED_AUTH_RESOURCES,
    );
    let app_fut = load_embedded_package(
        &postgres_store,
        "octofhir-app",
        "0.1.0",
        fhir_version,
        crate::bootstrap::EMBEDDED_APP_RESOURCES,
    );
    let notif_fut = load_embedded_package(
        &postgres_store,
        "octofhir-notifications",
        "0.1.0",
        fhir_version,
        crate::bootstrap::EMBEDDED_NOTIFICATIONS_RESOURCES,
    );
    let ui_fut = load_embedded_package(
        &postgres_store,
        "octofhir-ui",
        "0.1.0",
        fhir_version,
        crate::bootstrap::EMBEDDED_UI_RESOURCES,
    );
    let console_fut = load_embedded_package(
        &postgres_store,
        "octofhir-console",
        "0.1.0",
        fhir_version,
        crate::bootstrap::EMBEDDED_CONSOLE_RESOURCES,
    );
    let notebooks_fut = load_embedded_package(
        &postgres_store,
        "octofhir-notebooks",
        "0.1.0",
        fhir_version,
        crate::bootstrap::EMBEDDED_NOTEBOOKS_RESOURCES,
    );
    let need_subscription = fhir_version == "R4" || fhir_version == "R4B";
    let need_sof_compat = cfg.sql_on_fhir.enabled && fhir_version == "R4";

    // Build optional futures behind tokio::join! by lifting them to Option-returning closures.
    let sub_fut = async {
        if need_subscription {
            load_embedded_package(
                &postgres_store,
                "octofhir-subscription",
                "0.1.0",
                fhir_version,
                crate::bootstrap::EMBEDDED_SUBSCRIPTION_RESOURCES,
            )
            .await;
        }
    };
    let sof_fut = async {
        if need_sof_compat {
            load_embedded_package(
                &postgres_store,
                "octofhir-sof-compat",
                "0.1.0",
                fhir_version,
                crate::bootstrap::EMBEDDED_SOF_COMPAT_RESOURCES,
            )
            .await;
        }
        if cfg.sql_on_fhir.enabled {
            load_embedded_package(
                &postgres_store,
                "octofhir-sof",
                "0.1.0",
                fhir_version,
                crate::bootstrap::EMBEDDED_SOF_RESOURCES,
            )
            .await;
        }
    };

    let bulk_fut = async {
        if cfg.bulk_export.enabled {
            let (version, resources) = match cfg.bulk_export.spec_version {
                crate::config::BulkSpecVersion::Stu3 => {
                    ("3.0.0", crate::bootstrap::EMBEDDED_BULK_STU3_RESOURCES)
                }
                crate::config::BulkSpecVersion::Stu4 => (
                    "4.0.0-ballot",
                    crate::bootstrap::EMBEDDED_BULK_STU4_RESOURCES,
                ),
            };
            load_embedded_package(
                &postgres_store,
                "octofhir-bulk",
                version,
                fhir_version,
                resources,
            )
            .await;
        }
        if cfg.bulk_submit.enabled {
            load_embedded_package(
                &postgres_store,
                "octofhir-bulk-submit",
                "4.0.0-ballot",
                fhir_version,
                crate::bootstrap::EMBEDDED_BULK_SUBMIT_RESOURCES,
            )
            .await;
        }
    };

    let _ = tokio::join!(
        auth_fut,
        app_fut,
        notif_fut,
        ui_fut,
        console_fut,
        notebooks_fut,
        sub_fut,
        sof_fut,
        bulk_fut
    );
    tracing::info!(
        elapsed_ms = embedded_start.elapsed().as_millis(),
        "Embedded packages loaded (parallel)"
    );

    // Populate our registry view from manager
    let mut reg = CanonicalRegistry::new();
    #[allow(unused_mut)]
    let mut pkgs_vec = Vec::new();
    match manager.storage().list_packages().await {
        Ok(pkgs) => {
            for p in pkgs {
                pkgs_vec.push(LoadedPackage {
                    id: p.name,
                    version: Some(p.version),
                    path: None,
                    url: None,
                });
            }
        }
        Err(e) => tracing::warn!("failed to list packages: {}", e),
    }
    reg.configured_roots = configured_roots;
    reg.packages = pkgs_vec;
    reg.manager = Some(manager);
    reg.offline = cfg.packages.offline;
    reg.storage_provider_ids = configured_storage_provider_ids(cfg);
    tracing::info!(packages_loaded = %reg.packages.len(), storage = "PostgreSQL", "canonical manager initialized with packages");
    Ok(reg)
}

/// Creates a PostgreSQL connection pool for FCM storage.
async fn create_fcm_postgres_pool(
    pg_cfg: &crate::config::PostgresStorageConfig,
) -> Result<sqlx_postgres::PgPool, String> {
    use sqlx_postgres::PgPoolOptions;
    use std::time::Duration;

    let pool = PgPoolOptions::new()
        .max_connections(pg_cfg.pool_size)
        .acquire_timeout(Duration::from_millis(pg_cfg.connect_timeout_ms))
        .test_before_acquire(false)
        .idle_timeout(pg_cfg.idle_timeout_ms.map(Duration::from_millis))
        .connect(&pg_cfg.connection_url())
        .await
        .map_err(|e| format!("failed to connect to PostgreSQL for FCM: {e}"))?;

    // Run FCM migrations
    octofhir_db_postgres::migrations::run(&pool, &pg_cfg.connection_url())
        .await
        .map_err(|e| format!("failed to run FCM migrations: {e}"))?;

    Ok(pool)
}

/// Convert StructureDefinitions from a package to FhirSchemas and store them in the database.
///
/// This is called after a package is installed to pre-compute FhirSchemas from
/// StructureDefinitions. The model provider then loads these on-demand.
pub async fn convert_and_store_package_schemas(
    postgres_store: &PostgresPackageStore,
    package_name: &str,
    package_version: &str,
    fhir_version: &str,
) -> Result<usize, String> {
    let release = parse_fhir_version(fhir_version)
        .ok_or_else(|| format!("unsupported fhir.version: {fhir_version}"))?;
    let fhir_version = release.release_name();
    // Warm-DB fast path: if this package already has FHIRSchemas stored, the
    // expensive translate+serialize+INSERT pipeline is wasted work.
    // FHIRSchemas are invalidated when a package is reinstalled (DELETE in
    // load_from_embedded / canonical-manager paths), so non-zero count means
    // the cache is current.
    if let Ok(existing) = postgres_store
        .count_fhirschemas_for_package_version(package_name, package_version, fhir_version)
        .await
        && existing > 0
    {
        tracing::info!(
            package = %package_name,
            version = %package_version,
            existing = existing,
            "FHIRSchemas already stored — skipping conversion"
        );
        return Ok(existing as usize);
    }

    tracing::info!(
        package = %package_name,
        version = %package_version,
        "converting StructureDefinitions to FhirSchemas"
    );

    // Query StructureDefinitions from the package
    let sds: Vec<StructureDefinition> = match postgres_store
        .find_resources_by_package_and_type(package_name, package_version, "StructureDefinition")
        .await
    {
        Ok(resources) => resources
            .into_iter()
            .filter_map(|resource| serde_json::from_value::<StructureDefinition>(resource).ok())
            .collect(),
        Err(e) => {
            tracing::warn!(
                package = %package_name,
                version = %package_version,
                error = %e,
                "failed to query StructureDefinitions"
            );
            return Err(format!("failed to query StructureDefinitions: {}", e));
        }
    };

    if sds.is_empty() {
        tracing::debug!(
            package = %package_name,
            version = %package_version,
            "no StructureDefinitions found in package"
        );
        return Ok(0);
    }

    tracing::info!(
        package = %package_name,
        version = %package_version,
        count = sds.len(),
        "converting StructureDefinitions to FhirSchemas"
    );

    // Convert StructureDefinitions to FhirSchemas
    // Store as tuples matching the batch function signature
    let mut schemas_to_store: Vec<(
        String,            // url
        Option<String>,    // version
        String,            // package_name
        String,            // package_version
        String,            // fhir_version
        String,            // schema_type
        serde_json::Value, // content
    )> = Vec::new();
    let mut success_count = 0;
    let mut error_count = 0;

    for sd in &sds {
        match octofhir_fhirschema::translate(sd.clone(), None) {
            Ok(schema) => {
                // Determine schema_type from SD metadata
                let schema_type = determine_schema_type(sd);
                let schema_json = match serde_json::to_value(&schema) {
                    Ok(json) => json,
                    Err(e) => {
                        tracing::warn!(
                            sd_url = %sd.url,
                            error = %e,
                            "failed to serialize FhirSchema"
                        );
                        error_count += 1;
                        continue;
                    }
                };

                schemas_to_store.push((
                    sd.url.clone(),
                    sd.version.clone(),
                    package_name.to_string(),
                    package_version.to_string(),
                    fhir_version.to_string(),
                    schema_type,
                    schema_json,
                ));
                success_count += 1;
            }
            Err(e) => {
                tracing::trace!(
                    sd_url = %sd.url,
                    error = %e,
                    "failed to convert StructureDefinition to FhirSchema"
                );
                error_count += 1;
            }
        }
    }

    // Batch store all schemas
    if !schemas_to_store.is_empty() {
        // Convert to references for the batch function
        let refs: Vec<_> = schemas_to_store
            .iter()
            .map(
                |(url, version, pkg_name, pkg_version, fhir_ver, schema_type, content)| {
                    (
                        url.as_str(),
                        version.as_deref(),
                        pkg_name.as_str(),
                        pkg_version.as_str(),
                        fhir_ver.as_str(),
                        schema_type.as_str(),
                        content,
                    )
                },
            )
            .collect();

        match postgres_store.store_fhirschemas_batch(&refs).await {
            Ok(stored) => {
                tracing::info!(
                    package = %package_name,
                    version = %package_version,
                    stored = stored,
                    converted = success_count,
                    errors = error_count,
                    "stored FhirSchemas in database"
                );
            }
            Err(e) => {
                tracing::error!(
                    package = %package_name,
                    version = %package_version,
                    error = %e,
                    "failed to store FhirSchemas"
                );
                return Err(format!("failed to store FhirSchemas: {}", e));
            }
        }
    }

    Ok(success_count)
}

/// Determine the schema_type from StructureDefinition metadata.
fn determine_schema_type(sd: &StructureDefinition) -> String {
    let kind = sd.kind.as_str();
    let derivation = sd.derivation.as_deref();

    match (kind, derivation) {
        ("resource", Some("specialization")) => "resource".to_string(),
        ("resource", Some("constraint")) => "profile".to_string(),
        ("complex-type", _) => "complex-type".to_string(),
        ("primitive-type", _) => "primitive-type".to_string(),
        ("logical", _) => "logical".to_string(),
        _ => {
            // Check if it's an Extension
            let type_name = sd.type_name.as_str();
            if type_name == "Extension"
                || sd
                    .base_definition
                    .as_ref()
                    .is_some_and(|b| b.contains("Extension"))
            {
                "extension".to_string()
            } else {
                "resource".to_string() // Default
            }
        }
    }
}

fn package_pins(packages: &[LoadedPackage]) -> Vec<(String, String)> {
    packages
        .iter()
        .filter_map(|pkg| Some((pkg.id.clone(), pkg.version.clone()?)))
        .collect()
}

#[test]
fn configured_pins_preserve_versions_and_skip_unversioned_requests() {
    let specs =
        ["test.ig#1.0.0", "other.ig", "test.ig#2.0.0"].map(|spec| parse_simple_spec(spec).unwrap());
    assert_eq!(
        package_pins(&specs),
        vec![
            ("test.ig".into(), "1.0.0".into()),
            ("test.ig".into(), "2.0.0".into())
        ]
    );
}

fn normalize_spec(spec: &PackageSpec) -> Result<LoadedPackage, String> {
    match spec {
        PackageSpec::Simple(s) => parse_simple_spec(s),
        PackageSpec::S3 { id, version, s3 } => Ok(LoadedPackage {
            id: id.clone().unwrap_or_default(),
            version: version.clone(),
            path: Some(format!("s3://{}/{}", s3.bucket, s3.key)),
            url: None,
        }),
        PackageSpec::Table {
            id,
            version,
            path,
            url,
        } => {
            if id.as_deref().unwrap_or("").is_empty()
                && path.as_deref().unwrap_or("").is_empty()
                && url.is_none()
            {
                return Err("package table requires either 'id', 'path', or 'url'".into());
            }
            Ok(LoadedPackage {
                id: id.clone().unwrap_or_default(),
                version: version.clone(),
                path: path.clone(),
                url: url.clone(),
            })
        }
    }
}

fn parse_simple_spec(s: &str) -> Result<LoadedPackage, String> {
    if s.trim().is_empty() {
        return Err("empty package spec".into());
    }
    // Support "pkg#ver" or just "pkg"
    let (id, version) = match s.split_once('#') {
        Some((id, ver)) => (id.trim().to_string(), Some(ver.trim().to_string())),
        None => (s.trim().to_string(), None),
    };
    Ok(LoadedPackage {
        id,
        version,
        path: None,
        url: None,
    })
}

/// Attempts at a package registry request that fails at the network level.
const REGISTRY_ATTEMPTS: u32 = 4;

/// Package metadata, retried with backoff (0.5, 1, 2 s) when the registry can't be reached.
/// packages.fhir.org drops connections now and then; one blip shouldn't fail a server start
/// (or a test fixture). Errors the registry answers with are returned at once.
async fn fetch_metadata_with_retry(
    client: &octofhir_canonical_core::registry::RegistryClient,
    name: &str,
    version: &str,
) -> octofhir_canonical_core::Result<octofhir_canonical_core::registry::PackageMetadata> {
    let mut attempt = 1;
    loop {
        match client.get_package_metadata(name, version).await {
            Err(octofhir_canonical_core::FcmError::Network(error))
                if attempt < REGISTRY_ATTEMPTS =>
            {
                let delay = std::time::Duration::from_millis(500 << (attempt - 1));
                tracing::warn!(package = %format!("{name}@{version}"), attempt, error = %error, "package registry unreachable, retrying");
                tokio::time::sleep(delay).await;
                attempt += 1;
            }
            result => return result,
        }
    }
}

/// R6 has no terminology package yet, so it reuses the one published for R5: code systems and
/// value sets, nothing tied to the resource model.
fn shared_terminology(package: &str, desired: FhirVersion) -> bool {
    desired == FhirVersion::R6 && package == default_terminology_for(desired).0
}

async fn preflight_validate_all(
    client: &octofhir_canonical_core::registry::RegistryClient,
    roots: &[(String, String)],
    desired: FhirVersion,
) -> Result<(), String> {
    use std::collections::{HashSet, VecDeque};
    let mut visited: HashSet<String> = HashSet::new();
    let mut queue: VecDeque<(String, String)> = roots.iter().cloned().collect();

    while let Some((name, version)) = queue.pop_front() {
        let key = format!("{name}@{version}");
        if !visited.insert(key.clone()) {
            continue;
        }
        let meta = fetch_metadata_with_retry(client, &name, &version)
            .await
            .map_err(|e| format!("failed to fetch package metadata for {key}: {e}"))?;
        let pkg_ver = map_metadata_version(&meta.fhir_version);
        if pkg_ver != desired && !shared_terminology(&name, desired) {
            // Use improved error formatting for better user experience
            let error_msg = format_version_mismatch_error(
                &name,
                &version,
                display_fhir(pkg_ver),
                display_fhir(desired),
                roots,
            );
            return Err(error_msg);
        }
        for (dep_name, dep_version) in meta.dependencies {
            queue.push_back((dep_name, dep_version));
        }
    }
    Ok(())
}

fn parse_fhir_version(s: &str) -> Option<FhirVersion> {
    FhirVersion::from_str(s).ok()
}

fn map_metadata_version(s: &str) -> FhirVersion {
    // Registries publish either release names ("R4B") or versions ("4.3.0")
    if let Some(version) = parse_fhir_version(s) {
        return version;
    }
    // Map remaining registry metadata versions (e.g. "4.0.0") to enum by prefix
    if s.starts_with("4.0") {
        FhirVersion::R4
    } else if s.starts_with("4.3") {
        FhirVersion::R4B
    } else if s.starts_with("5.0") {
        FhirVersion::R5
    } else if s.starts_with("6.0") {
        FhirVersion::R6
    } else {
        FhirVersion::R4
    }
}

/// Get the FHIR registry URL for a package.
fn get_package_registry_url(package_id: &str) -> String {
    format!("https://registry.fhir.org/package/{}", package_id)
}

/// Format a user-friendly error message for FHIR version mismatches.
///
/// This function creates a detailed error message that:
/// - Clearly states the problem
/// - Shows which package is affected
/// - Provides actionable remediation steps
/// - Lists all configured packages for context
fn format_version_mismatch_error(
    package_id: &str,
    package_version: &str,
    package_fhir_version: &str,
    server_fhir_version: &str,
    all_packages: &[(String, String)],
) -> String {
    let registry_url = get_package_registry_url(package_id);
    let packages_list = all_packages
        .iter()
        .map(|(name, ver)| format!("  - {}@{}", name, ver))
        .collect::<Vec<_>>()
        .join("\n");

    format!(
        r#"
========================================================================
FHIR VERSION MISMATCH DETECTED
========================================================================

Package: {}@{}
Package FHIR Version: {}
Server FHIR Version: {}

All packages must target the same FHIR version as the server.

To fix this issue:

Option 1: Change server configuration to use FHIR {}
  - Update your config file:
    [fhir]
    version = "{}"

Option 2: Use a {}-compatible version of {}
  - Check {} for available versions
  - Update your config file to use a compatible version

Currently configured packages:
{}

For more information about FHIR package versions, see:
https://confluence.hl7.org/display/FHIR/NPM+Package+Specification

========================================================================
"#,
        package_id,
        package_version,
        package_fhir_version,
        server_fhir_version,
        package_fhir_version,
        package_fhir_version,
        server_fhir_version,
        package_id,
        registry_url,
        packages_list
    )
}

fn display_fhir(v: FhirVersion) -> &'static str {
    v.release_name()
}

/// The SQL on FHIR package installed when SQL on FHIR is enabled: 3.0.0 of
/// the HL7 continuous build.
pub(crate) const SOF_PACKAGE: &str = "hl7.fhir.uv.sql-on-fhir";
pub(crate) const SOF_PACKAGE_VERSION: &str = "3.0.0-ballot";
const SOF_PACKAGE_URL: &str = "https://build.fhir.org/ig/HL7/sql-on-fhir/package.tgz";

fn default_core_for(v: FhirVersion) -> (String, String) {
    match v {
        FhirVersion::R4 => ("hl7.fhir.r4.core".to_string(), "4.0.1".to_string()),
        FhirVersion::R4B => ("hl7.fhir.r4b.core".to_string(), "4.3.0".to_string()),
        FhirVersion::R5 => ("hl7.fhir.r5.core".to_string(), "5.0.0".to_string()),
        FhirVersion::R6 => (
            "hl7.fhir.r6.core".to_string(),
            octofhir_core::fhir::FhirVersion::R6.version().to_string(),
        ),
    }
}

/// Returns the default HL7 terminology package for a given FHIR version.
/// These packages contain standard ValueSets and CodeSystems used by FHIR core.
/// Loading them locally prevents remote calls to tx.fhir.org for common terminology.
fn default_terminology_for(v: FhirVersion) -> (String, String) {
    match v {
        FhirVersion::R4 => ("hl7.terminology.r4".to_string(), "7.0.1".to_string()),
        FhirVersion::R4B => ("hl7.terminology.r4b".to_string(), "6.0.2".to_string()),
        FhirVersion::R5 => ("hl7.terminology.r5".to_string(), "7.0.1".to_string()),
        // R6 doesn't have its own terminology package yet, use R5
        FhirVersion::R6 => ("hl7.terminology.r5".to_string(), "7.0.1".to_string()),
    }
}

// ============================================================================
// Runtime Package Installation
// ============================================================================

/// Result of a runtime package installation.
#[derive(Debug, Clone)]
pub struct InstallResult {
    /// Package name that was installed
    pub name: String,
    /// Package version that was installed
    pub version: String,
    /// FHIR version of the package
    pub fhir_version: String,
    /// Number of resources in the package
    pub resource_count: usize,
    /// Whether search parameters were reloaded
    pub search_registry_rebuilt: bool,
}

/// Information about an installed package (used for dependencies).
#[derive(Debug, Clone, serde::Serialize)]
pub struct InstalledPackageInfo {
    pub name: String,
    pub version: String,
    pub fhir_version: String,
    pub resource_count: usize,
}

/// Result of a parallel package installation with dependencies.
#[derive(Debug, Clone)]
pub struct ParallelInstallResult {
    /// Main package name that was requested
    pub name: String,
    /// Main package version that was requested
    pub version: String,
    /// FHIR version of the main package
    pub fhir_version: String,
    /// Number of resources in the main package
    pub resource_count: usize,
    /// Dependencies that were also installed
    pub dependencies_installed: Vec<InstalledPackageInfo>,
}

/// Install a package at runtime without requiring a server restart.
///
/// This function:
/// 1. Downloads and installs the package via canonical manager
/// 2. Rebuilds the canonical index
/// 3. Updates the global canonical registry
///
/// Note: FHIR version validation happens during installation by the canonical manager.
///
/// # Arguments
/// * `name` - Package name (e.g., "hl7.fhir.us.core")
/// * `version` - Package version (e.g., "6.1.0")
/// * `_server_fhir_version` - The server's configured FHIR version (for future validation)
///
/// # Errors
/// Returns an error if:
/// - The canonical manager is not available
/// - The package doesn't exist in the registry
/// - Package installation fails
pub async fn install_package_runtime(
    name: &str,
    version: &str,
    _server_fhir_version: &str,
) -> Result<InstallResult, String> {
    let manager = get_manager().ok_or_else(|| "canonical manager not available".to_string())?;

    tracing::info!(
        package = %name,
        version = %version,
        "installing package at runtime"
    );

    // Install the package (manager handles validation and dependencies)
    manager
        .install_package(name, version)
        .await
        .map_err(|e| format!("failed to install package {}@{}: {e}", name, version))?;

    // Get package info from storage to retrieve fhir_version and resource_count
    let packages = manager
        .storage()
        .list_packages()
        .await
        .map_err(|e| format!("failed to list packages after install: {e}"))?;

    let pkg_info = packages
        .iter()
        .find(|p| p.name == name && p.version == version)
        .ok_or_else(|| format!("package {}@{} not found after installation", name, version))?;

    let fhir_version = pkg_info.fhir_version.clone();
    let resource_count = pkg_info.resource_count;

    // Note: Old FHIRSchemas are deleted automatically in add_package (PostgresPackageStore)
    // and will be regenerated on-demand when needed

    // Update global registry
    let search_registry_rebuilt = update_global_registry_with_package(name, version).await;

    tracing::info!(
        package = %name,
        version = %version,
        fhir_version = %fhir_version,
        resource_count = resource_count,
        search_rebuilt = search_registry_rebuilt,
        "package installed successfully at runtime"
    );

    Ok(InstallResult {
        name: name.to_string(),
        version: version.to_string(),
        fhir_version,
        resource_count,
        search_registry_rebuilt,
    })
}

/// Install a package at runtime with full parallel download/extraction and background indexing.
///
/// This function uses a 4-stage parallel pipeline (handled by canonical-manager):
/// 1. Resolve all dependencies for the package
/// 2. Download ALL packages (main + deps) in parallel (8 concurrent)
/// 3. Extract ALL packages in parallel (using CPU cores)
/// 4. Batch index all packages
/// 5. Spawn background task for search index rebuild (non-blocking)
///
/// # Arguments
/// * `name` - Package name (e.g., "hl7.fhir.us.core")
/// * `version` - Package version (e.g., "6.1.0")
/// * `server_fhir_version` - The server's configured FHIR version
///
/// # Returns
/// Result containing main package info and list of installed dependencies
pub async fn install_package_parallel_runtime(
    name: &str,
    version: &str,
    _server_fhir_version: &str,
) -> Result<ParallelInstallResult, String> {
    use octofhir_canonical_core::PackageSpec;

    let manager = get_manager().ok_or_else(|| "canonical manager not available".to_string())?;

    // Get packages before installation to detect what's new
    let packages_before: std::collections::HashSet<String> = manager
        .storage()
        .list_packages()
        .await
        .map_err(|e| format!("failed to list packages: {e}"))?
        .iter()
        .map(|p| format!("{}@{}", p.name, p.version))
        .collect();

    tracing::info!(
        package = %name,
        version = %version,
        "starting parallel installation with dependency resolution"
    );

    // Install with full parallel pipeline (resolves deps internally)
    let spec = PackageSpec {
        name: name.to_string(),
        version: version.to_string(),
        priority: 1,
        url: None,
    };

    manager
        .install_packages_parallel(vec![spec])
        .await
        .map_err(|e| format!("failed parallel installation of {}@{}: {e}", name, version))?;

    // Get packages after installation to find what was installed
    let packages_after = manager
        .storage()
        .list_packages()
        .await
        .map_err(|e| format!("failed to list packages after install: {e}"))?;

    let main_pkg = packages_after
        .iter()
        .find(|p| p.name == name && p.version == version)
        .ok_or_else(|| format!("main package {}@{} not found after install", name, version))?;

    // Find newly installed dependencies
    let dependencies_installed: Vec<InstalledPackageInfo> = packages_after
        .iter()
        .filter(|p| {
            let key = format!("{}@{}", p.name, p.version);
            !(packages_before.contains(&key) || p.name == name && p.version == version)
        })
        .map(|p| InstalledPackageInfo {
            name: p.name.clone(),
            version: p.version.clone(),
            fhir_version: p.fhir_version.clone(),
            resource_count: p.resource_count,
        })
        .collect();

    let newly_installed_count = dependencies_installed.len() + 1; // +1 for main package

    // Spawn background task to update global registry
    let main_name = name.to_string();
    let main_version = version.to_string();
    let deps_for_registry: Vec<(String, String)> = dependencies_installed
        .iter()
        .map(|d| (d.name.clone(), d.version.clone()))
        .collect();

    tokio::spawn(async move {
        tracing::info!(
            package = %main_name,
            newly_installed = newly_installed_count,
            "updating global registry in background"
        );

        // Note: Old FHIRSchemas are deleted automatically in add_package (PostgresPackageStore)
        // and will be regenerated on-demand when needed

        // Update global registry
        update_global_registry_with_package(&main_name, &main_version).await;
        for (dep_name, dep_version) in &deps_for_registry {
            update_global_registry_with_package(dep_name, dep_version).await;
        }

        tracing::info!(
            package = %main_name,
            "global registry update completed"
        );
    });

    tracing::info!(
        package = %name,
        version = %version,
        dependencies = dependencies_installed.len(),
        "parallel package installation completed"
    );

    Ok(ParallelInstallResult {
        name: name.to_string(),
        version: version.to_string(),
        fhir_version: main_pkg.fhir_version.clone(),
        resource_count: main_pkg.resource_count,
        dependencies_installed,
    })
}

/// Update the global canonical registry after a package installation.
/// Returns true if the registry was updated successfully.
async fn update_global_registry_with_package(name: &str, version: &str) -> bool {
    if let Some(global) = get_registry()
        && let Ok(mut guard) = global.write()
    {
        // Add the new package to the registry
        let already_exists = guard
            .packages
            .iter()
            .any(|p| p.id == name && p.version.as_deref() == Some(version));
        if !already_exists {
            guard.packages.push(LoadedPackage {
                id: name.to_string(),
                version: Some(version.to_string()),
                path: None,
                url: None,
            });
        }
        return true;
    }
    false
}

/// Install a package at runtime with progress streaming via a channel.
///
/// This function spawns a background task that installs the package and sends
/// progress events through a channel. The caller can consume these events to
/// stream progress to clients via SSE.
///
/// # Arguments
/// * `name` - Package name (e.g., "hl7.fhir.us.core")
/// * `version` - Package version (e.g., "6.1.0")
///
/// # Returns
/// A receiver that yields `InstallEvent` messages during installation.
pub async fn install_package_runtime_with_progress(
    name: &str,
    version: &str,
) -> Result<tokio::sync::mpsc::UnboundedReceiver<octofhir_canonical_core::InstallEvent>, String> {
    use octofhir_canonical_core::ChannelCallback;

    let manager = get_manager().ok_or_else(|| "canonical manager not available".to_string())?;

    let (callback, receiver) = ChannelCallback::new();
    let callback = std::sync::Arc::new(callback);
    let name = name.to_string();
    let version = version.to_string();

    // Spawn background task to perform the installation
    tokio::spawn(async move {
        tracing::info!(
            package = %name,
            version = %version,
            "installing package at runtime with progress"
        );

        let result = manager
            .install_package_with_callback(&name, &version, callback.clone())
            .await;

        match &result {
            Ok(()) => {
                tracing::info!(
                    package = %name,
                    version = %version,
                    "package installed successfully with progress tracking"
                );

                // Note: Old FHIRSchemas are deleted automatically in add_package (PostgresPackageStore)
                // and will be regenerated on-demand when needed

                // Update global registry
                let _ = update_global_registry_with_package(&name, &version).await;
            }
            Err(e) => {
                tracing::error!(
                    package = %name,
                    version = %version,
                    error = %e,
                    "package installation failed"
                );
            }
        }
    });

    Ok(receiver)
}

/// Uninstall a package at runtime.
///
/// # Note
/// This is a placeholder for future implementation. Currently, packages
/// cannot be uninstalled without a server restart.
pub async fn uninstall_package_runtime(_name: &str, _version: &str) -> Result<(), String> {
    Err("package uninstallation is not yet supported at runtime".to_string())
}

/// Lookup available versions for a package from the FHIR registry.
///
/// # Arguments
/// * `name` - Package name (e.g., "hl7.fhir.us.core")
///
/// # Returns
/// * `Ok(Vec<String>)` - List of available versions sorted by semver (newest first)
/// * `Err(String)` - Error message if lookup fails
pub async fn lookup_package_versions(name: &str) -> Result<Vec<String>, String> {
    let manager = get_manager().ok_or_else(|| "canonical manager not available".to_string())?;

    tracing::info!(package = %name, "looking up available versions from registry");

    manager
        .list_registry_versions(name)
        .await
        .map_err(|e| format!("failed to lookup package {}: {}", name, e))
}

/// Download `name@version` from the package registry into the package cache, without
/// installing it: nothing is written to the package store, so the server's profiles, search
/// parameters and validation stay as they are. Returns the tarball's path.
pub async fn download_registry_package(
    cfg: &AppConfig,
    name: &str,
    version: &str,
) -> Result<std::path::PathBuf, String> {
    use octofhir_canonical_core::{FcmConfig, PackageSpec};

    if cfg.packages.offline || with_registry(|registry| registry.offline).unwrap_or(false) {
        return Err("Package downloads disabled by packages.offline".into());
    }

    let mut fcm_cfg = FcmConfig::default();
    fcm_cfg.apply_env_overrides();
    let base = std::path::PathBuf::from(cfg.packages.path.as_deref().unwrap_or(".fhir"));
    let client = octofhir_canonical_core::registry::RegistryClient::new(
        &fcm_cfg.registry,
        base.join("cache"),
    )
    .await
    .map_err(|e| format!("registry init error: {e}"))?;
    let spec = PackageSpec {
        name: name.to_owned(),
        version: version.to_owned(),
        priority: 1,
        url: None,
    };
    client
        .download_package(&spec)
        .await
        .map(|download| download.file_path)
        .map_err(|e| format!("cannot download {name}@{version}: {e}"))
}

/// Search result for a package in the registry.
#[derive(Debug, Clone)]
pub struct RegistrySearchResult {
    /// Package name
    pub name: String,
    /// Available versions (sorted by semver, newest first)
    pub versions: Vec<String>,
    /// Package description
    pub description: Option<String>,
    /// Latest version
    pub latest_version: String,
}

/// Search for packages in the FHIR registry.
///
/// This uses the fs.get-ig.org `/-/v1/search` endpoint which supports
/// partial matching (ILIKE). Spaces in the query are treated as wildcards.
///
/// # Arguments
/// * `query` - Search query string (e.g., "us core", "hl7.fhir")
///
/// # Returns
/// * `Ok(Vec<RegistrySearchResult>)` - List of matching packages
/// * `Err(String)` - Error message if search fails
pub async fn search_registry_packages(query: &str) -> Result<Vec<RegistrySearchResult>, String> {
    let manager = get_manager().ok_or_else(|| "canonical manager not available".to_string())?;

    tracing::info!(query = %query, "searching registry for packages");

    let results = manager
        .search_registry(query)
        .await
        .map_err(|e| format!("failed to search registry: {}", e))?;

    Ok(results
        .into_iter()
        .map(|pkg| RegistrySearchResult {
            name: pkg.name,
            versions: pkg.versions,
            description: pkg.description,
            latest_version: pkg.latest_version,
        })
        .collect())
}
