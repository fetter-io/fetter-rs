use std::collections::HashMap;
use std::collections::HashSet;
use std::env;
use std::fs::File;
use std::io;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use rayon::prelude::*;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::allow_list::AllowList;
use crate::audit_report::AuditReport;
use crate::cli::CvssFilter;
use crate::count_report::CountReport;
#[cfg(test)]
use crate::dep_manifest::DepManifest;
use crate::eco::infer_origins;
use crate::eco::scanner_for;
use crate::eco::scanners;
use crate::eco::EcosystemScanner;
use crate::eco::Hook;
use crate::ecosystem::Ecosystem;
use crate::env_marker::EnvMarkerState;
use crate::origin_site::Origin;
use crate::origin_site::Site;
use crate::origin_site::SiteKind;
use crate::package::Package;
use crate::package_match::match_str;
#[cfg(test)]
use crate::path_shared::PathShared;
use crate::scan_report::ScanReport;
use crate::site_customize::install_validation;
use crate::site_customize::uninstall_validation;
use crate::unpack_report::UnpackReport;
use crate::ureq_client::UreqClient;
use crate::util::hash_paths;
use crate::util::logger;
use crate::util::path_is_component;
use crate::util::path_normalize;
use crate::util::path_within_duration;
use crate::util::Anchor;
use crate::util::CacheConfig;
use crate::util::FlagCacheRefresh;
use crate::util::FlagLog;
use crate::util::FlagRetainPassing;
use crate::util::ResultDynError;
use crate::util::ScanConfig;
use crate::util::SiteSelect;
use crate::util::DURATION_0;
use crate::validation_report::ValidationFlags;
use crate::validation_report::ValidationReport;
use crate::walk::discover;

//------------------------------------------------------------------------------

//------------------------------------------------------------------------------

// The result of a file-system scan.
//
// Invariant: every inner `Vec` is sorted (and so deterministic) after construction; all constructors must end by calling `ScanFS::from_parts`.
#[derive(Clone, Debug, PartialEq)]
pub struct ScanFS {
    // NOTE: these attributes are used by reporters
    /// A mapping of Origin (e.g. a Python executable) to Sites (e.g. site-packages dirs).
    pub origin_to_sites: HashMap<Origin, Vec<Site>>,
    /// A mapping of Package to the Sites in which it was found.
    pub package_to_sites: HashMap<Package, Vec<Site>>,
    /// A mapping of Site to the Origins that use it; derived from `origin_to_sites`.
    pub site_to_origins: HashMap<Site, Vec<Origin>>,
    /// Optionally populate EnvMarkerState for all Python Origins, only if env markers are found. Local to the installation: not serialized.
    pub origin_to_ems: Option<HashMap<Origin, EnvMarkerState>>,
    /// Optionally, the hooks of each site (for `inspect`), when collected with `load_hooks` (as `monitor-scan` does) or read from a payload; sites without hooks are absent. Serialized when present.
    pub site_to_hooks: Option<HashMap<Site, Vec<Hook>>>,
    /// Scan configuration
    pub(crate) config: ScanConfig,
    /// Store the hash of the un-normalized origin inputs for cache lookup.
    pub(crate) origins_hash: String,
}

impl Serialize for ScanFS {
    /// The schema 1 scan object (see `transmit`).
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        crate::transmit::serialize_scan(self, serializer)
    }
}

impl<'de> Deserialize<'de> for ScanFS {
    /// From the schema 1 scan object; origins, sites and packages of unknown ecosystems or site kinds are skipped (`MonitorPayload::from_json` reports them).
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let w = crate::transmit::ScanIn::deserialize(deserializer)?;
        crate::transmit::scan_from_wire(w)
            .map(|(sfs, _)| sfs)
            .map_err(serde::de::Error::custom)
    }
}

/// Return true if this package's installed artifacts may be removed by `purge-*`. Artifacts of all ecosystems can be read (`unpack-*`), but removal is Python-only for now.
fn supports_purge(package: &Package) -> bool {
    package.ecosystem == Ecosystem::Python
}

/// Collect packages from a Site, dispatching to its ecosystem's scanner; a `.pre-commit-config.yaml` read for another ecosystem gives its hooks' pinned `additional_dependencies`.
fn site_to_packages(site: &Site) -> Vec<Package> {
    if crate::eco::precommit::is_dependency_site(site) {
        return crate::eco::precommit::dependency_site_packages(site);
    }
    scanner_for(site.ecosystem)
        .map(|s| s.site_to_packages(site))
        .unwrap_or_default()
}

/// The Sites reported for an origin under `config.sites`; `None` if the origin had Sites but none are reported. With `--sites primary`, a discovered origin reports only its ecosystem's primary kinds; an `explicit` origin (named with `--origin`) reports them where it has any, and otherwise all its Sites, so that naming an unbuilt project's lockfile reads it.
fn select_sites(
    scanner: &dyn EcosystemScanner,
    sites: Vec<Site>,
    config: &ScanConfig,
    explicit: bool,
) -> Option<Vec<Site>> {
    if config.sites == SiteSelect::All || sites.is_empty() {
        return Some(sites);
    }
    let kinds = scanner.primary_site_kinds();
    let (selected, rest): (Vec<Site>, Vec<Site>) =
        sites.into_iter().partition(|s| kinds.contains(&s.kind));
    match (selected.is_empty(), explicit) {
        (false, _) => Some(selected),
        (true, true) => Some(rest),
        (true, false) => None,
    }
}

impl ScanFS {
    /// Final assembly of a ScanFS: derives `site_to_origins` and sorts all inner Vecs so that all downstream output is deterministic. All constructors must end here.
    pub(crate) fn from_parts(
        mut origin_to_sites: HashMap<Origin, Vec<Site>>,
        mut package_to_sites: HashMap<Package, Vec<Site>>,
        config: ScanConfig,
        origins_hash: String,
    ) -> Self {
        let mut site_to_origins: HashMap<Site, Vec<Origin>> = HashMap::new();
        for (origin, sites) in &origin_to_sites {
            for site in sites {
                site_to_origins
                    .entry(site.clone())
                    .or_default()
                    .push(origin.clone());
            }
        }
        // NOTE: slice sort returns early for len < 2, so no need to guard here
        for sites in origin_to_sites.values_mut() {
            sites.sort();
            sites.dedup();
        }
        for sites in package_to_sites.values_mut() {
            sites.sort();
            sites.dedup();
        }
        for origins in site_to_origins.values_mut() {
            origins.sort();
            origins.dedup();
        }
        ScanFS {
            origin_to_sites,
            package_to_sites,
            site_to_origins,
            origin_to_ems: None,
            site_to_hooks: None,
            config,
            origins_hash,
        }
    }

    /// Given a mapping of Origins to Sites, read all packages from all Sites.
    fn from_origin_to_sites(
        origin_to_sites: HashMap<Origin, Vec<Site>>,
        config: &ScanConfig,
        origins_hash: String,
    ) -> ResultDynError<Self> {
        // Collect unique sites so that each site (which might be shared by multiple origins) is only read once
        let sites: HashSet<&Site> = origin_to_sites.values().flatten().collect();
        let site_to_packages: Vec<(Site, Vec<Package>)> = sites
            .into_par_iter()
            .map(|site| (site.clone(), site_to_packages(site)))
            .collect();

        let mut package_to_sites: HashMap<Package, Vec<Site>> = HashMap::new();
        for (site, packages) in site_to_packages {
            for package in packages {
                package_to_sites
                    .entry(package)
                    .or_default()
                    .push(site.clone());
            }
        }
        Ok(Self::from_parts(
            origin_to_sites,
            package_to_sites,
            config.clone(),
            origins_hash,
        ))
    }

    /// Create a ScanFS from a cache: exes provided here should be pre-normalization.
    pub(crate) fn from_cache(
        exes: &[PathBuf],
        config: &ScanConfig,
        cache_config: &CacheConfig,
        log: FlagLog,
    ) -> ResultDynError<Self> {
        if cache_config.duration == DURATION_0 {
            Err("Cache disabled by duration".into())
        } else {
            let origins_hash = hash_paths(exes, config);
            let cache_fp = Self::cache_path(cache_config, &origins_hash);

            if path_within_duration(&cache_fp, cache_config.duration) {
                logger!(log, module_path!(), "Loading ScanFS cache: {:?}", cache_fp);

                let mut file = File::open(cache_fp)?;
                let mut contents = String::new();
                file.read_to_string(&mut contents)?;
                let data: ScanFS = serde_json::from_str(&contents)?;
                Ok(data)
            } else if cache_fp.exists() {
                // NOTE: could remove cache_fp to clean up
                Err("Cache expired".into())
            } else {
                Err("Cache file does not exist".into())
            }
        }
    }

    /// Path of the cache file for a given hash; the `v6` marker (the schema 1 scan object) ensures caches from prior formats are never read.
    fn cache_path(cache_config: &CacheConfig, origins_hash: &str) -> PathBuf {
        cache_config
            .directory
            .join(format!("scan_fs_v6_{origins_hash}"))
            .with_extension("json")
    }

    /// Given user-provided origin paths, collect all Sites and Packages. Provided paths are assigned an ecosystem (among those enabled in `config`) and normalized to absolute paths; if a path is "*", a search for Origins of all enabled ecosystems is conducted with a single filesystem walk.
    pub(crate) fn from_origin_paths(
        paths: &Vec<PathBuf>,
        config: &ScanConfig,
        log: FlagLog,
    ) -> ResultDynError<Self> {
        let path_wild = PathBuf::from("*");
        let mut origins: HashSet<Origin> = HashSet::new();
        // origins named with `--origin`, rather than discovered
        let mut explicit: HashSet<Origin> = HashSet::new();
        for p in paths {
            if path_is_component(p) && *p == path_wild {
                origins.extend(discover(
                    &scanners(&config.ecosystems),
                    config.all_users,
                    &config.roots,
                ));
            } else {
                explicit.extend(infer_origins(p, &config.ecosystems)?);
            }
        }
        origins.extend(explicit.iter().cloned());

        let origin_to_sites: HashMap<Origin, Vec<Site>> = origins
            .into_par_iter()
            .filter_map(|origin| {
                let sites = match scanner_for(origin.ecosystem) {
                    Some(s) => {
                        // an origin left without Sites by `--sites primary` is not reported
                        let sites = s.origin_to_sites(&origin, config, log);
                        select_sites(s, sites, config, explicit.contains(&origin))?
                    }
                    None => Vec::new(),
                };
                Some((origin, sites))
            })
            .collect();

        let origins_hash = hash_paths(paths, config);
        Self::from_origin_to_sites(origin_to_sites, config, origins_hash)
    }

    /// Alternative constructor from in-memory objects, only for testing. Here we provide notional exe and site paths, and focus just on collecting Packages.
    #[cfg(test)]
    pub(crate) fn from_exe_site_packages(
        exe: PathBuf,
        site: PathBuf,
        packages: Vec<Package>,
    ) -> ResultDynError<Self> {
        let site = Site::python(PathShared::from_path_buf(site));
        let mut origin_to_sites = HashMap::new();
        origin_to_sites.insert(
            Origin::new(Ecosystem::Python, PathShared::from(exe.clone())),
            vec![site.clone()],
        );
        let mut package_to_sites = HashMap::new();
        for package in packages {
            package_to_sites
                .entry(package)
                .or_insert_with(Vec::new)
                .push(site.clone());
        }
        let config = ScanConfig::new(false, false);
        let origins_hash = hash_paths(&[exe], &config);
        Ok(Self::from_parts(
            origin_to_sites,
            package_to_sites,
            config,
            origins_hash,
        ))
    }

    //--------------------------------------------------------------------------

    // If not set, optionally load EnvMarkerState for each Python Origin
    /// Collect the hooks of every site (as `inspect` reports them), for serialization.
    pub(crate) fn load_hooks(&mut self) {
        let mut sites: Vec<&Site> = self.site_to_origins.keys().collect();
        sites.sort();
        let found: HashMap<Site, Vec<Hook>> = sites
            .into_par_iter()
            .filter_map(|s| {
                let hooks = crate::eco::site_hooks(s);
                (!hooks.is_empty()).then(|| (s.clone(), hooks))
            })
            .collect();
        self.site_to_hooks = Some(found);
    }

    pub(crate) fn load_env_marker_state(&mut self, log: FlagLog) {
        logger!(log, module_path!(), "Fetching EnvMarkerState");

        if self.origin_to_ems.is_none() {
            let ems_map: HashMap<Origin, EnvMarkerState> = self
                .origin_to_sites
                .keys()
                .filter(|o| o.ecosystem == Ecosystem::Python)
                .cloned()
                .collect::<Vec<_>>()
                .into_par_iter()
                .map(|origin| {
                    let ems = EnvMarkerState::from_exe(origin.as_path()).unwrap();
                    (origin, ems)
                })
                .collect();

            self.origin_to_ems = Some(ems_map);
        }
    }

    // searching
    pub(crate) fn search_by_match(
        &self,
        pattern: &str,
        case_insensitive: bool,
    ) -> Vec<Package> {
        // take ownership of Package in the result of get_packages
        let matched = self
            .get_packages()
            .into_par_iter()
            .filter(|package| {
                match_str(pattern, package.to_string().as_str(), case_insensitive)
            })
            .collect();
        matched
    }

    /// The ecosystems enabled for this scan.
    pub(crate) fn ecosystems(&self) -> &[Ecosystem] {
        &self.config.ecosystems
    }

    /// Return sorted packages.
    pub fn get_packages(&self) -> Vec<Package> {
        let mut packages: Vec<Package> = self.package_to_sites.keys().cloned().collect();
        packages.sort();
        packages
    }

    //--------------------------------------------------------------------------

    pub(crate) fn to_cache(
        &self,
        cache_config: &CacheConfig,
        log: FlagLog,
    ) -> ResultDynError<()> {
        // use hash of exes observed at initialization
        let cache_fp = Self::cache_path(cache_config, &self.origins_hash);

        // only write if cache does not exist or it is out of duration
        if !cache_fp.exists() || !path_within_duration(&cache_fp, cache_config.duration) {
            logger!(log, module_path!(), "Writing ScanFS cache: {:?}", cache_fp);

            let json = serde_json::to_string(self)?;
            let mut file = File::create(cache_fp)?;
            file.write_all(json.as_bytes())?;
            Ok(())
        } else {
            logger!(log, module_path!(), "Keeping ScanFS cache {:?}", cache_fp);
            Ok(())
        }
    }

    //--------------------------------------------------------------------------

    /// Validate this scan against the provided DepManifest.
    #[allow(clippy::wrong_self_convention)]
    /// Validate against a Python-only manifest (used by tests).
    #[cfg(test)]
    pub(crate) fn to_validation_report(
        &mut self,
        dm: DepManifest,
        vf: ValidationFlags,
        ignore: Option<&HashSet<String>>,
        log: FlagLog,
    ) -> ValidationReport {
        self.to_allow_list_validation(&AllowList::from_python(dm), vf, ignore, false, log)
    }

    /// Validate this scan against an allow list. Each enabled ecosystem with a section in the allow list is validated; an ecosystem without one is skipped, unless `strict`, in which case it is validated against an empty section (all its packages are Unrequired, unless `permit_superset`). Python uses its existing semantics (env markers included); other ecosystems use `ValidationReport::records_from_section`.
    #[allow(clippy::wrong_self_convention)]
    pub(crate) fn to_allow_list_validation(
        &mut self,
        al: &AllowList,
        vf: ValidationFlags,
        ignore: Option<&HashSet<String>>,
        strict: bool,
        log: FlagLog,
    ) -> ValidationReport {
        if al.python.as_ref().is_some_and(|dm| dm.env_marker_active)
            && self.ecosystems().contains(&Ecosystem::Python)
        {
            self.load_env_marker_state(log);
        }
        ValidationReport::from_allow_list(
            self.ecosystems(),
            &self.get_packages(),
            &self.package_to_sites,
            &self.site_to_origins,
            &self.origin_to_ems,
            al,
            &vf,
            ignore,
            strict,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn to_audit_report(
        &self,
        pattern: &str,
        client: Arc<dyn UreqClient>,
        case_insensitive: bool,
        cache_refresh: FlagCacheRefresh,
        cache_config: &CacheConfig,
        log: FlagLog,
        filter_cvss: CvssFilter,
        retain_passing: FlagRetainPassing,
    ) -> ResultDynError<AuditReport> {
        let packages = self.search_by_match(pattern, case_insensitive);
        // NOTE: packages is sorted upstream
        AuditReport::from_packages(
            client,
            &packages,
            cache_refresh,
            cache_config,
            log,
            filter_cvss,
            retain_passing,
        )
    }

    /// The `count` Boolean determine what type of UnpackReport is returned
    pub(crate) fn to_unpack_report(
        &self,
        pattern: &str,
        case_insensitive: bool,
        count: bool,
    ) -> UnpackReport {
        let packages = self.search_by_match(pattern, case_insensitive);
        let package_to_sites = packages
            .iter()
            .map(|p| (p.clone(), self.package_to_sites.get(p).unwrap().clone()))
            .collect();

        UnpackReport::from_package_to_sites(count, &package_to_sites)
    }

    /// Given an `anchor`, produce a DepManifest based ont the packages observed in this scan.
    /// Given an `anchor`, derive an allow list from all packages observed in this scan.
    pub(crate) fn to_allow_list(&self, anchor: Anchor) -> ResultDynError<AllowList> {
        AllowList::from_packages(self.get_packages(), anchor)
    }

    /// Purl entries with VERS ranges, one per observed package, per `purl::purl_ranges`.
    pub(crate) fn to_purl_ranges(&self, anchor: Anchor) -> (Vec<String>, usize) {
        crate::purl::purl_ranges(self.package_to_sites.keys(), anchor)
    }

    /// A CycloneDX 1.6 BOM of all observed packages, and the number of packages without a purl.
    pub(crate) fn to_cyclonedx(&self) -> (serde_json::Value, usize) {
        crate::cyclonedx::to_bom(&self.package_to_sites, None)
    }

    /// The purls of all observed packages, sorted and unique, and the number of packages without a purl (a pre-commit hook not on GitHub, a Swift registry identity).
    pub(crate) fn to_purls(&self) -> (Vec<String>, usize) {
        let mut out = Vec::new();
        let mut without = 0;
        for p in self.package_to_sites.keys() {
            match crate::purl::package_purl(p) {
                Some(u) => out.push(u.to_string()),
                None => without += 1,
            }
        }
        out.sort();
        out.dedup();
        (out, without)
    }

    pub(crate) fn to_scan_report(&self) -> ScanReport {
        ScanReport::from_package_to_sites(&self.package_to_sites)
    }

    pub(crate) fn to_count_report(&self) -> CountReport {
        CountReport::from_scan_fs(self)
    }

    pub(crate) fn to_search_report(
        &self,
        pattern: &str,
        case_insensitive: bool,
    ) -> ScanReport {
        let packages = self.search_by_match(pattern, case_insensitive);
        // println!("packages: {:?}", packages);
        ScanReport::from_packages(&packages, &self.package_to_sites)
    }

    pub(crate) fn to_purge_pattern(
        &self,
        pattern: &Option<String>,
        case_insensitive: bool,
        log: FlagLog,
    ) -> io::Result<()> {
        let mut packages: Vec<Package> = match pattern {
            Some(p) => self.search_by_match(p, case_insensitive),
            None => self.package_to_sites.keys().cloned().collect(),
        };
        packages.retain(supports_purge);
        // packages.sort();
        let package_to_sites = packages
            .iter()
            .map(|p| (p.clone(), self.installed_sites(p)))
            .collect();

        let sr = UnpackReport::from_package_to_sites(false, &package_to_sites);
        sr.remove(log)
    }

    /// The sites where a package is installed (not a lockfile or manifest that names it): the only sites `purge-*` removes from.
    fn installed_sites(&self, package: &Package) -> Vec<Site> {
        self.package_to_sites
            .get(package)
            .into_iter()
            .flatten()
            .filter(|s| s.kind == SiteKind::Installed)
            .cloned()
            .collect()
    }

    #[allow(clippy::wrong_self_convention)]
    pub(crate) fn to_purge_invalid(
        &mut self,
        al: &AllowList,
        vf: ValidationFlags,
        log: FlagLog,
    ) -> io::Result<()> {
        let vr = self.to_allow_list_validation(al, vf, None, false, log);
        let packages: Vec<Package> = vr
            .records
            .iter()
            .filter_map(|r| r.package.as_ref().cloned())
            .filter(supports_purge)
            .collect();
        // packages.sort();
        let package_to_sites = packages
            .iter()
            .map(|p| (p.clone(), self.installed_sites(p)))
            .collect();

        let sr = UnpackReport::from_package_to_sites(false, &package_to_sites);
        sr.remove(log)
    }

    pub(crate) fn site_validate_install(
        &self,
        bound: &Path,
        bound_options: &Option<Vec<String>>,
        ignore: &[String],
        vf: &ValidationFlags,
        exit_else_warn: Option<i32>,
        log: FlagLog,
    ) -> ResultDynError<()> {
        if self.origin_to_sites.len() > 1 {
            return Err(format!("site-install will not operate on multiple ({}) Python environments; use `--origin` to specify a single Python environment.", self.origin_to_sites.len()).into());
        }
        let ba = path_normalize(bound, true)?;
        // only a single exe, so no need to parallelize
        for (exe, sites) in &self.origin_to_sites {
            // NOTE: taking the first site, but might prioritize by some other criteria
            if let Some(site) = sites.first() {
                install_validation(
                    exe.as_path(),
                    &ba,
                    bound_options,
                    ignore,
                    vf,
                    exit_else_warn,
                    &site.path,
                    env::current_dir().ok(), // as option type
                    log,
                )?;
            }
        }
        Ok(())
    }

    pub(crate) fn site_validate_uninstall(&self, log: FlagLog) -> ResultDynError<()> {
        if self.origin_to_sites.len() > 1 {
            return Err(format!("site-install will not operate on multiple ({}) Python environments; use `--origin` to specify a single Python environment.", self.origin_to_sites.len()).into());
        }
        for sites in self.origin_to_sites.values() {
            if let Some(site) = sites.first() {
                uninstall_validation(&site.path, log)?;
            }
        }
        Ok(())
    }
}

//------------------------------------------------------------------------------
#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::fs::File;
    use tempfile::tempdir;
    // use rand::seq::SliceRandom;
    // use rand::rng;

    /// Resolve a real interpreter path the way production code does, so tests
    /// that evaluate environment markers spawn an interpreter that actually
    /// exists on this platform (Windows often has "python", not "python3").
    fn resolved_python_exe() -> PathBuf {
        crate::util::default_python_exe_names()
            .iter()
            .find_map(|name| crate::util::get_absolute_path_from_exe(name))
            .expect("no python interpreter found on PATH")
    }

    #[test]
    fn test_select_sites_a() {
        let site = |e, k, p: &str| Site::new(e, k, PathShared::from(p));
        let primary = ScanConfig::new(false, false);
        let all = ScanConfig::new(false, false).with_sites(SiteSelect::All);
        let npm = scanner_for(Ecosystem::Npm).unwrap();
        let cargo = scanner_for(Ecosystem::Cargo).unwrap();
        let gha = scanner_for(Ecosystem::Gha).unwrap();

        // an npm project known only from its lockfile is not reported by default
        let lock = vec![site(
            Ecosystem::Npm,
            SiteKind::Lockfile,
            "/p/package-lock.json",
        )];
        assert_eq!(select_sites(npm, lock.clone(), &primary, false), None);
        assert_eq!(select_sites(npm, lock.clone(), &all, false), Some(lock));
        let nm = vec![site(Ecosystem::Npm, SiteKind::Installed, "/p/node_modules")];
        assert_eq!(select_sites(npm, nm.clone(), &primary, false), Some(nm));

        // a built Cargo project reports its target directory, not its lockfile; GHA reports manifests
        let target = site(Ecosystem::Cargo, SiteKind::Installed, "/c/target");
        let lock = site(Ecosystem::Cargo, SiteKind::Lockfile, "/c/Cargo.lock");
        assert_eq!(
            select_sites(cargo, vec![target.clone(), lock.clone()], &primary, false),
            Some(vec![target])
        );
        assert_eq!(select_sites(cargo, vec![lock], &primary, false), None);
        let wf = vec![site(
            Ecosystem::Gha,
            SiteKind::Manifest,
            "/r/.github/workflows/ci.yml",
        )];
        assert_eq!(select_sites(gha, wf.clone(), &primary, false), Some(wf));

        // a named origin falls back to its other Sites, but keeps only primary ones where it has them
        let lock = site(Ecosystem::Cargo, SiteKind::Lockfile, "/c/Cargo.lock");
        let target = site(Ecosystem::Cargo, SiteKind::Installed, "/c/target");
        assert_eq!(
            select_sites(cargo, vec![lock.clone()], &primary, true),
            Some(vec![lock.clone()])
        );
        assert_eq!(
            select_sites(cargo, vec![target.clone(), lock], &primary, true),
            Some(vec![target])
        );

        // an origin with no Sites is unchanged
        assert_eq!(
            select_sites(npm, Vec::new(), &primary, false),
            Some(Vec::new())
        );
    }

    #[test]
    fn test_from_origin_paths_explicit_a() {
        // an unbuilt Cargo project: dropped when discovered, read when named
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path().join("proj");
        fs::create_dir(&proj).unwrap();
        fs::write(
            proj.join("Cargo.lock"),
            "version = 4\n\n[[package]]\nname = \"serde\"\nversion = \"1.0.200\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n",
        )
        .unwrap();
        let config = ScanConfig::new(false, false)
            .with_ecosystems(&[Ecosystem::Cargo])
            .with_roots(vec![dir.path().to_path_buf()]);

        let discovered =
            ScanFS::from_origin_paths(&vec![PathBuf::from("*")], &config, FlagLog(false))
                .unwrap();
        assert!(discovered.origin_to_sites.is_empty());

        let named =
            ScanFS::from_origin_paths(&vec![proj.clone()], &config, FlagLog(false))
                .unwrap();
        assert_eq!(named.origin_to_sites.len(), 1);
        let names: Vec<String> = named
            .package_to_sites
            .keys()
            .map(|p| p.to_string())
            .collect();
        assert_eq!(names, vec!["serde-1.0.200"]);
    }

    #[test]
    fn test_hash_sites_a() {
        let paths = vec![PathBuf::from("*")];
        let primary = ScanConfig::new(false, false);
        let all = ScanConfig::new(false, false).with_sites(SiteSelect::All);
        assert_ne!(hash_paths(&paths, &primary), hash_paths(&paths, &all));
    }

    #[test]
    fn test_from_exe_to_sites_a() {
        let fp_dir = tempdir().unwrap();
        let fp_exe = fp_dir.path().join("python");
        let _ = File::create(fp_exe.clone()).unwrap();

        let fp_sp = fp_dir.path().join("site-packages");
        fs::create_dir(fp_sp.clone()).unwrap();

        let fp_p1 = fp_sp.join("numpy-1.19.1.dist-info");
        fs::create_dir(&fp_p1).unwrap();

        let fp_p2 = fp_sp.join("foo-3.0.dist-info");
        fs::create_dir(&fp_p2).unwrap();

        let mut origin_to_sites = HashMap::<Origin, Vec<Site>>::new();
        origin_to_sites.insert(
            Origin::new(Ecosystem::Python, PathShared::from(fp_exe.clone())),
            vec![Site::python(PathShared::from_path_buf(fp_sp.to_path_buf()))],
        );
        let config = ScanConfig::new(false, false);
        let mut sfs =
            ScanFS::from_origin_to_sites(origin_to_sites, &config, "".to_string())
                .unwrap();
        assert_eq!(sfs.package_to_sites.len(), 2);

        let dm1 = DepManifest::try_from_iter(vec!["numpy >= 1.19", "foo==3"]).unwrap();
        assert_eq!(dm1.len(), 2);
        let invalid1 = sfs.to_validation_report(
            dm1,
            ValidationFlags {
                permit_superset: false,
                permit_subset: false,
            },
            None,
            FlagLog(false),
        );
        assert_eq!(invalid1.len(), 0);

        let dm2 = DepManifest::try_from_iter(vec!["numpy >= 2", "foo==3"]).unwrap();
        let invalid2 = sfs.to_validation_report(
            dm2,
            ValidationFlags {
                permit_superset: false,
                permit_subset: false,
            },
            None,
            FlagLog(false),
        );
        assert_eq!(invalid2.len(), 1);
    }
    //--------------------------------------------------------------------------
    #[test]
    fn from_exe_site_packages_a() {
        let exe = PathBuf::from("/usr/bin/python3");
        let site = PathBuf::from("/usr/lib/python3.8/site-packages");
        let packages = vec![
            Package::from_name_version_durl("numpy", "1.19.3", None).unwrap(),
            Package::from_name_version_durl("numpy", "1.20.1", None).unwrap(),
            Package::from_name_version_durl("numpy", "2.1.1", None).unwrap(),
            Package::from_name_version_durl("requests", "0.7.6", None).unwrap(),
            Package::from_name_version_durl("requests", "2.32.3", None).unwrap(),
            Package::from_name_version_durl("flask", "3.0.3", None).unwrap(),
            Package::from_name_version_durl("flask", "1.1.3", None).unwrap(),
        ];
        let sfs = ScanFS::from_exe_site_packages(exe, site, packages).unwrap();
        assert_eq!(sfs.package_to_sites.len(), 7);
        // sfs.report();
        let al = sfs.to_allow_list(Anchor::Lower).unwrap();
        assert_eq!(al.python.as_ref().unwrap().len(), 3);
        assert!(al.is_python_only());
    }

    #[test]
    fn test_to_allow_list_both_a() {
        let exe = PathBuf::from("/usr/bin/python3");
        let site = PathBuf::from("/usr/lib/python3.8/site-packages");
        let packages = vec![
            Package::from_name_version_durl("numpy", "1.19.3", None).unwrap(),
            Package::from_name_version_durl("numpy", "2.1.1", None).unwrap(),
            Package::from_name_version_durl("flask", "3.0.3", None).unwrap(),
        ];
        let mut sfs = ScanFS::from_exe_site_packages(exe, site, packages).unwrap();
        let al = sfs.to_allow_list(Anchor::Both).unwrap();
        let dm = al.python.clone().unwrap();
        assert_eq!(
            dm.get_dep_specs("numpy")
                .unwrap()
                .next()
                .unwrap()
                .to_string(),
            "numpy>=1.19.3,<=2.1.1"
        );
        assert_eq!(
            dm.get_dep_specs("flask")
                .unwrap()
                .next()
                .unwrap()
                .to_string(),
            "flask==3.0.3"
        );
        // every observed package validates against its derived bound
        let vf = ValidationFlags {
            permit_superset: false,
            permit_subset: false,
        };
        let vr = sfs.to_allow_list_validation(&al, vf, None, false, FlagLog(false));
        assert_eq!(vr.len(), 0, "{:?}", vr.records);
    }

    //--------------------------------------------------------------------------
    #[test]
    fn test_validation_a() {
        let exe = PathBuf::from("/usr/bin/python3");
        let site = PathBuf::from("/usr/lib/python3/site-packages");
        let packages = vec![
            Package::from_name_version_durl("numpy", "1.19.3", None).unwrap(),
            Package::from_name_version_durl("requests", "0.7.6", None).unwrap(),
            Package::from_name_version_durl("flask", "1.1.3", None).unwrap(),
        ];
        let dm = DepManifest::try_from_iter(
            ["numpy>1.19", "requests==0.7.6", "flask> 1"].iter(),
        )
        .unwrap();

        let mut sfs = ScanFS::from_exe_site_packages(exe, site, packages).unwrap();
        let vr = sfs.to_validation_report(
            dm,
            ValidationFlags {
                permit_superset: false,
                permit_subset: false,
            },
            None,
            FlagLog(false),
        );
        assert_eq!(vr.len(), 0);
    }
    #[test]
    fn test_validation_b() {
        let exe = PathBuf::from("/usr/bin/python3");
        let site = PathBuf::from("/usr/lib/python3/site-packages");
        let packages = vec![
            Package::from_name_version_durl("numpy", "1.19.3", None).unwrap(),
            Package::from_name_version_durl("requests", "0.7.6", None).unwrap(),
            Package::from_name_version_durl("flask", "1.1.3", None).unwrap(),
        ];
        let dm = DepManifest::try_from_iter(
            ["numpy>1.19", "requests==0.7.6", "flask> 2"].iter(),
        )
        .unwrap();

        let mut sfs = ScanFS::from_exe_site_packages(exe, site, packages).unwrap();
        let vr = sfs.to_validation_report(
            dm,
            ValidationFlags {
                permit_superset: false,
                permit_subset: false,
            },
            None,
            FlagLog(false),
        );

        let json = serde_json::to_string(&vr.to_validation_digest()).unwrap();
        assert_eq!(
            json,
            r#"[{"ecosystem":"python","package":"flask-1.1.3","dependency":"flask>2","explain":"Misdefined","sites":["/usr/lib/python3/site-packages"]}]"#
        );
    }
    #[test]
    fn test_validation_c() {
        let exe = PathBuf::from("/usr/bin/python3");
        let site = PathBuf::from("/usr/lib/python3/site-packages");
        let packages = vec![
            Package::from_name_version_durl("numpy", "1.19.3", None).unwrap(),
            Package::from_name_version_durl("requests", "0.7.6", None).unwrap(),
            Package::from_name_version_durl("flask", "1.1.3", None).unwrap(),
        ];
        let dm = DepManifest::try_from_iter(
            ["numpy>2", "requests==0.7.1", "flask> 2,<3"].iter(),
        )
        .unwrap();

        let mut sfs =
            ScanFS::from_exe_site_packages(exe.clone(), site, packages).unwrap();
        let vr = sfs.to_validation_report(
            dm,
            ValidationFlags {
                permit_superset: false,
                permit_subset: false,
            },
            None,
            FlagLog(false),
        );
        assert_eq!(
            sfs.origin_to_sites
                .get(&Origin::new(Ecosystem::Python, PathShared::from(exe)))
                .unwrap()[0]
                .path
                .strong_count(),
            8
        );
        let json = serde_json::to_string(&vr.to_validation_digest()).unwrap();
        assert_eq!(
            json,
            r#"[{"ecosystem":"python","package":"flask-1.1.3","dependency":"flask>2,<3","explain":"Misdefined","sites":["/usr/lib/python3/site-packages"]},{"ecosystem":"python","package":"numpy-1.19.3","dependency":"numpy>2","explain":"Misdefined","sites":["/usr/lib/python3/site-packages"]},{"ecosystem":"python","package":"requests-0.7.6","dependency":"requests==0.7.1","explain":"Misdefined","sites":["/usr/lib/python3/site-packages"]}]"#
        );
    }

    #[test]
    fn test_validation_d() {
        let exe = PathBuf::from("/usr/bin/python3");
        let site = PathBuf::from("/usr/lib/python3/site-packages");
        let packages = vec![
            Package::from_name_version_durl("numpy", "1.19.3", None).unwrap(),
            Package::from_name_version_durl("requests", "0.7.6", None).unwrap(),
            Package::from_name_version_durl("flask", "1.1.3", None).unwrap(),
        ];
        let dm = DepManifest::try_from_iter(["numpy>2", "flask> 2,<3"].iter()).unwrap();

        let mut sfs = ScanFS::from_exe_site_packages(exe, site, packages).unwrap();

        let vr = sfs.to_validation_report(
            dm,
            ValidationFlags {
                permit_superset: true,
                permit_subset: false,
            },
            None,
            FlagLog(false),
        );
        let json = serde_json::to_string(&vr.to_validation_digest()).unwrap();
        assert_eq!(
            json,
            r#"[{"ecosystem":"python","package":"flask-1.1.3","dependency":"flask>2,<3","explain":"Misdefined","sites":["/usr/lib/python3/site-packages"]},{"ecosystem":"python","package":"numpy-1.19.3","dependency":"numpy>2","explain":"Misdefined","sites":["/usr/lib/python3/site-packages"]}]"#
        );
    }
    #[test]
    fn test_validation_e() {
        let exe = PathBuf::from("/usr/bin/python3");
        let site = PathBuf::from("/usr/lib/python3/site-packages");
        let packages = vec![
            Package::from_name_version_durl("numpy", "1.19.3", None).unwrap(),
            Package::from_name_version_durl("static-frame", "2.13.0", None).unwrap(),
            Package::from_name_version_durl("flask", "1.1.3", None).unwrap(),
        ];
        let mut sfs = ScanFS::from_exe_site_packages(exe, site, packages).unwrap();

        // hyphen / underscore are normalized
        let dm = DepManifest::try_from_iter(
            ["numpy==1.19.3", "flask>1,<2", "static_frame==2.13.0"].iter(),
        )
        .unwrap();
        let vr = sfs.to_validation_report(
            dm,
            ValidationFlags {
                permit_superset: false,
                permit_subset: false,
            },
            None,
            FlagLog(false),
        );
        assert_eq!(vr.len(), 0);
    }
    #[test]
    fn test_validation_f() {
        let exe = PathBuf::from("/usr/bin/python3");
        let site = PathBuf::from("/usr/lib/python3/site-packages");
        let packages = vec![
            Package::from_name_version_durl("numpy", "1.19.3", None).unwrap(),
            Package::from_name_version_durl("static-frame", "2.13.0", None).unwrap(),
        ];
        let mut sfs = ScanFS::from_exe_site_packages(exe, site, packages).unwrap();

        // hyphen / underscore are normalized
        let dm = DepManifest::try_from_iter(
            ["numpy==1.19.3", "flask>1,<2", "static_frame==2.13.0"].iter(),
        )
        .unwrap();
        let vr = sfs.to_validation_report(
            dm,
            ValidationFlags {
                permit_superset: false,
                permit_subset: false,
            },
            None,
            FlagLog(false),
        );
        assert_eq!(vr.len(), 1);
        let json = serde_json::to_string(&vr.to_validation_digest()).unwrap();
        assert_eq!(
            json,
            r#"[{"ecosystem":"python","package":null,"dependency":"flask>1,<2","explain":"Missing","sites":null}]"#
        );
    }
    #[test]
    fn test_validation_g() {
        let exe = PathBuf::from("/usr/bin/python3");
        let site = PathBuf::from("/usr/lib/python3/site-packages");
        let packages = vec![
            Package::from_name_version_durl("numpy", "1.19.3", None).unwrap(),
            Package::from_name_version_durl("static-frame", "2.13.0", None).unwrap(),
        ];
        let mut sfs = ScanFS::from_exe_site_packages(exe, site, packages).unwrap();
        let dm = DepManifest::try_from_iter(["numpy==1.19.3"].iter()).unwrap();
        let vr1 = sfs.to_validation_report(
            dm.clone(),
            ValidationFlags {
                permit_superset: false,
                permit_subset: false,
            },
            None,
            FlagLog(false),
        );
        assert_eq!(vr1.len(), 1);
        let json = serde_json::to_string(&vr1.to_validation_digest()).unwrap();
        assert_eq!(
            json,
            r#"[{"ecosystem":"python","package":"static-frame-2.13.0","dependency":null,"explain":"Unrequired","sites":["/usr/lib/python3/site-packages"]}]"#
        );

        let vr2 = sfs.to_validation_report(
            dm,
            ValidationFlags {
                permit_superset: true,
                permit_subset: false,
            },
            None,
            FlagLog(false),
        );
        assert_eq!(vr2.len(), 0);
    }
    #[test]
    fn test_validation_h() {
        let exe = PathBuf::from("/usr/bin/python3");
        let site = PathBuf::from("/usr/lib/python3/site-packages");
        let packages = vec![
            Package::from_name_version_durl("numpy", "1.19.3", None).unwrap(),
            Package::from_name_version_durl("static-frame", "2.13.0", None).unwrap(),
        ];
        let mut sfs = ScanFS::from_exe_site_packages(exe, site, packages).unwrap();

        // hyphen / underscore are normalized
        let dm = DepManifest::try_from_iter(
            ["numpy==1.19.3", "flask>1,<2", "static_frame==2.13.0"].iter(),
        )
        .unwrap();
        let vr1 = sfs.to_validation_report(
            dm.clone(),
            ValidationFlags {
                permit_superset: false,
                permit_subset: false,
            },
            None,
            FlagLog(false),
        );
        let json = serde_json::to_string(&vr1.to_validation_digest()).unwrap();
        assert_eq!(
            json,
            r#"[{"ecosystem":"python","package":null,"dependency":"flask>1,<2","explain":"Missing","sites":null}]"#
        );

        let vr2 = sfs.to_validation_report(
            dm,
            ValidationFlags {
                permit_superset: false,
                permit_subset: true,
            },
            None,
            FlagLog(false),
        );
        assert_eq!(vr2.len(), 0);
    }

    //--------------------------------------------------------------------------

    #[test]
    fn test_validation_evn_marker_a() {
        let exe = PathBuf::from("python3");
        let site = PathBuf::from("/usr/lib/python3/site-packages");
        let mut packages =
            vec![
                Package::from_name_version_durl("static-frame", "2.13.0", None).unwrap(),
            ];
        if env::consts::OS == "macos" {
            packages
                .push(Package::from_name_version_durl("numpy", "1.19.3", None).unwrap());
        }
        if env::consts::OS == "linux" {
            packages.push(Package::from_name_version_durl("numpy", "2.1", None).unwrap());
        }
        let mut sfs = ScanFS::from_exe_site_packages(exe, site, packages).unwrap();

        let dm = DepManifest::try_from_iter(
            [
                "numpy==1.19.3; platform_system == 'Darwin'",
                "numpy==2.1; platform_system == 'Linux'",
                "static_frame==2.13.0",
            ]
            .iter(),
        )
        .unwrap();
        let vr = sfs.to_validation_report(
            dm,
            ValidationFlags {
                permit_superset: false,
                permit_subset: false,
            },
            None,
            FlagLog(false),
        );
        let json = serde_json::to_string(&vr.to_validation_digest()).unwrap();
        assert_eq!(json, r#"[]"#);
    }

    #[test]
    fn test_validation_evn_marker_b1() {
        let exe = PathBuf::from("python3");
        let site = PathBuf::from("/usr/lib/python3/site-packages");
        let packages = vec![
            Package::from_name_version_durl("static-frame", "2.13.0", None).unwrap(),
            Package::from_name_version_durl("numpy", "2.0", None).unwrap(),
        ];

        let mut sfs = ScanFS::from_exe_site_packages(exe, site, packages).unwrap();

        // this DM means that we only need NumPy if Python < 3,
        let dm = DepManifest::try_from_iter(
            [
                "numpy==1.19.3; python_version < '3.0'",
                "static_frame==2.13.0",
            ]
            .iter(),
        )
        .unwrap();

        let vr = sfs.to_validation_report(
            dm,
            ValidationFlags {
                permit_superset: false,
                permit_subset: false,
            },
            None,
            FlagLog(false),
        );
        let json = serde_json::to_string(&vr.to_validation_digest()).unwrap();
        assert_eq!(
            json,
            r#"[{"ecosystem":"python","package":"numpy-2.0","dependency":null,"explain":"Unrequired","sites":["/usr/lib/python3/site-packages"]}]"#
        );
    }

    #[test]
    fn test_validation_evn_marker_b2() {
        let exe = PathBuf::from("python3");
        let site = PathBuf::from("/usr/lib/python3/site-packages");
        let packages = vec![
            Package::from_name_version_durl("static-frame", "2.13.0", None).unwrap(),
            Package::from_name_version_durl("numpy", "2.0", None).unwrap(),
        ];

        let mut sfs = ScanFS::from_exe_site_packages(exe, site, packages).unwrap();

        // this DM means that we only need NumPy if Python < 3,
        let dm = DepManifest::try_from_iter(
            [
                "numpy==1.19.3; python_version < '3.0'",
                "static_frame==2.13.0",
            ]
            .iter(),
        )
        .unwrap();

        let vr = sfs.to_validation_report(
            dm,
            ValidationFlags {
                permit_superset: true,
                permit_subset: false,
            },
            None,
            FlagLog(false),
        );
        let json = serde_json::to_string(&vr.to_validation_digest()).unwrap();
        assert_eq!(json, r#"[]"#);
    }

    #[test]
    fn test_validation_evn_marker_b3() {
        let exe = PathBuf::from("python3");
        let site = PathBuf::from("/usr/lib/python3/site-packages");
        let packages = vec![
            Package::from_name_version_durl("static-frame", "2.13.0", None).unwrap(),
            Package::from_name_version_durl("numpy", "2.0", None).unwrap(),
        ];

        let mut sfs = ScanFS::from_exe_site_packages(exe, site, packages).unwrap();

        // this DM means that we only need NumPy if Python < 3,
        let dm = DepManifest::try_from_iter(
            [
                "numpy==1.19.3; python_version < '3.0'",
                "static_frame==2.13.0; python_version >= '3.0'",
            ]
            .iter(),
        )
        .unwrap();

        let vr = sfs.to_validation_report(
            dm,
            ValidationFlags {
                permit_superset: true,
                permit_subset: false,
            },
            None,
            FlagLog(false),
        );
        let json = serde_json::to_string(&vr.to_validation_digest()).unwrap();
        assert_eq!(json, r#"[]"#);
    }

    #[test]
    fn test_validation_evn_marker_b4() {
        let exe = PathBuf::from("python3");
        let site = PathBuf::from("/usr/lib/python3/site-packages");
        let packages = vec![
            Package::from_name_version_durl("static-frame", "2.13.0", None).unwrap(),
            Package::from_name_version_durl("numpy", "2.0", None).unwrap(),
        ];

        let mut sfs = ScanFS::from_exe_site_packages(exe, site, packages).unwrap();

        // this DM means that we only need NumPy if Python < 3,
        let dm = DepManifest::try_from_iter(
            [
                "numpy==1.19.3; python_version < '3.0'",
                "static_frame==2.13.0; python_version >= '20.0'",
            ]
            .iter(),
        )
        .unwrap();

        let vr = sfs.to_validation_report(
            dm,
            ValidationFlags {
                permit_superset: false,
                permit_subset: false,
            },
            None,
            FlagLog(false),
        );
        let json = serde_json::to_string(&vr.to_validation_digest()).unwrap();
        assert_eq!(
            json,
            r#"[{"ecosystem":"python","package":"numpy-2.0","dependency":null,"explain":"Unrequired","sites":["/usr/lib/python3/site-packages"]},{"ecosystem":"python","package":"static-frame-2.13.0","dependency":null,"explain":"Unrequired","sites":["/usr/lib/python3/site-packages"]}]"#
        );
    }

    #[test]
    fn test_validation_evn_marker_b5() {
        let exe = PathBuf::from("python3");
        let site = PathBuf::from("/usr/lib/python3/site-packages");
        let packages = vec![
            Package::from_name_version_durl("static-frame", "2.13.0", None).unwrap(),
            Package::from_name_version_durl("numpy", "2.0", None).unwrap(),
        ];

        let mut sfs = ScanFS::from_exe_site_packages(exe, site, packages).unwrap();

        // this DM means that we only need NumPy if Python < 3,
        let dm = DepManifest::try_from_iter(
            [
                "numpy==1.19.3; python_version < '3.0'",
                "static_frame==2.13.0; python_version >= '20.0'",
            ]
            .iter(),
        )
        .unwrap();

        let vr = sfs.to_validation_report(
            dm,
            ValidationFlags {
                permit_superset: false,
                permit_subset: true,
            },
            None,
            FlagLog(false),
        );
        let json = serde_json::to_string(&vr.to_validation_digest()).unwrap();
        assert_eq!(
            json,
            r#"[{"ecosystem":"python","package":"numpy-2.0","dependency":null,"explain":"Unrequired","sites":["/usr/lib/python3/site-packages"]},{"ecosystem":"python","package":"static-frame-2.13.0","dependency":null,"explain":"Unrequired","sites":["/usr/lib/python3/site-packages"]}]"#
        );
    }

    #[test]
    fn test_validation_evn_marker_b6() {
        let exe = PathBuf::from("python3");
        let site = PathBuf::from("/usr/lib/python3/site-packages");
        let packages = vec![
            Package::from_name_version_durl("static-frame", "2.13.0", None).unwrap(),
            Package::from_name_version_durl("numpy", "2.0", None).unwrap(),
        ];

        let mut sfs = ScanFS::from_exe_site_packages(exe, site, packages).unwrap();

        // this DM means that we only need NumPy if Python < 3,
        let dm = DepManifest::try_from_iter(
            [
                "numpy==1.19.3; python_version < '3.0'",
                "static_frame==2.13.0; python_version >= '20.0'",
            ]
            .iter(),
        )
        .unwrap();

        let vr = sfs.to_validation_report(
            dm,
            ValidationFlags {
                permit_superset: true,
                permit_subset: true,
            },
            None,
            FlagLog(false),
        );
        let json = serde_json::to_string(&vr.to_validation_digest()).unwrap();
        assert_eq!(json, r#"[]"#);
    }

    #[test]
    fn test_validation_evn_marker_c1() {
        let exe = PathBuf::from("python3");
        let site = PathBuf::from("/usr/lib/python3/site-packages");
        let packages = vec![
            Package::from_name_version_durl("static-frame", "2.13.0", None).unwrap(),
            Package::from_name_version_durl("numpy", "1.19.3", None).unwrap(),
        ];

        let mut sfs = ScanFS::from_exe_site_packages(exe, site, packages).unwrap();

        let dm = DepManifest::try_from_iter(
            [
                "numpy==1.2; python_version > '20'",
                "numpy==1.19.3; python_version > '3.0' and python_version < '20'",
                "numpy==2.0; python_version < '3.0'",
                "static_frame==2.13.0",
            ]
            .iter(),
        )
        .unwrap();

        let vr = sfs.to_validation_report(
            dm,
            ValidationFlags {
                permit_superset: false,
                permit_subset: false,
            },
            None,
            FlagLog(false),
        );
        let json = serde_json::to_string(&vr.to_validation_digest()).unwrap();
        assert_eq!(json, r#"[]"#);
    }

    #[test]
    fn test_validation_evn_marker_c2() {
        let exe = PathBuf::from("python3");
        let site = PathBuf::from("/usr/lib/python3/site-packages");
        let packages = vec![
            Package::from_name_version_durl("static-frame", "2.13.0", None).unwrap(),
            Package::from_name_version_durl("numpy", "1.19.3", None).unwrap(),
        ];

        let mut sfs = ScanFS::from_exe_site_packages(exe, site, packages).unwrap();

        let dm = DepManifest::try_from_iter(
            [
                "numpy==1.2; python_version > '20'",
                "numpy==1.19.1; python_version > '3.0' and python_version < '20'",
                "numpy==2.0; python_version < '3.0'",
                "static_frame==2.13.0",
            ]
            .iter(),
        )
        .unwrap();

        let vr = sfs.to_validation_report(
            dm,
            ValidationFlags {
                permit_superset: false,
                permit_subset: false,
            },
            None,
            FlagLog(false),
        );
        let json = serde_json::to_string(&vr.to_validation_digest()).unwrap();
        assert_eq!(
            json,
            r#"[{"ecosystem":"python","package":"numpy-1.19.3","dependency":"numpy==1.19.1; python_version > '3.0' and python_version < '20'","explain":"Misdefined","sites":["/usr/lib/python3/site-packages"]}]"#
        );
    }

    #[test]
    fn test_validation_evn_marker_c3() {
        let exe = PathBuf::from("python3");
        let site = PathBuf::from("/usr/lib/python3/site-packages");
        let packages =
            vec![
                Package::from_name_version_durl("static-frame", "2.13.0", None).unwrap(),
            ];

        let mut sfs = ScanFS::from_exe_site_packages(exe, site, packages).unwrap();

        let dm = DepManifest::try_from_iter(
            [
                "numpy==1.2; python_version > '20'",
                "numpy==1.19.1; python_version > '3.0' and python_version < '20'",
                "numpy==2.0; python_version < '3.0'",
                "static_frame==2.13.0",
            ]
            .iter(),
        )
        .unwrap();

        let vr = sfs.to_validation_report(
            dm,
            ValidationFlags {
                permit_superset: false,
                permit_subset: false,
            },
            None,
            FlagLog(false),
        );
        let json = serde_json::to_string(&vr.to_validation_digest()).unwrap();
        assert_eq!(
            json,
            r#"[{"ecosystem":"python","package":null,"dependency":"numpy==1.19.1; python_version > '3.0' and python_version < '20'","explain":"Missing","sites":null}]"#
        );
    }

    #[test]
    fn test_validation_evn_marker_c4() {
        let exe = PathBuf::from("python3");
        let site = PathBuf::from("/usr/lib/python3/site-packages");
        let packages =
            vec![
                Package::from_name_version_durl("static-frame", "2.13.0", None).unwrap(),
            ];

        let mut sfs = ScanFS::from_exe_site_packages(exe, site, packages).unwrap();

        let dm = DepManifest::try_from_iter(
            [
                "numpy==1.2; python_version > '20'",
                "numpy==1.19.1; python_version > '3.0' and python_version < '20'",
                "numpy==2.0; python_version < '3.0'",
                "static_frame==2.13.0",
            ]
            .iter(),
        )
        .unwrap();

        let vr = sfs.to_validation_report(
            dm,
            ValidationFlags {
                permit_superset: false,
                permit_subset: true,
            },
            None,
            FlagLog(false),
        );
        let json = serde_json::to_string(&vr.to_validation_digest()).unwrap();
        assert_eq!(json, r#"[]"#);
    }

    #[test]
    fn test_validation_evn_marker_c5() {
        let exe = PathBuf::from("python3");
        let site = PathBuf::from("/usr/lib/python3/site-packages");
        let packages = vec![
            Package::from_name_version_durl("static-frame", "2.13.0", None).unwrap(),
            Package::from_name_version_durl("numpy", "1.19.3", None).unwrap(),
        ];

        let mut sfs = ScanFS::from_exe_site_packages(exe, site, packages).unwrap();

        let dm = DepManifest::try_from_iter(
            [
                "numpy==1.2; python_version > '20'",
                "numpy==2.0; python_version < '3.0'",
                "static_frame==2.13.0",
            ]
            .iter(),
        )
        .unwrap();

        let vr = sfs.to_validation_report(
            dm,
            ValidationFlags {
                permit_superset: false,
                permit_subset: false,
            },
            None,
            FlagLog(false),
        );
        let json = serde_json::to_string(&vr.to_validation_digest()).unwrap();
        assert_eq!(
            json,
            r#"[{"ecosystem":"python","package":"numpy-1.19.3","dependency":null,"explain":"Unrequired","sites":["/usr/lib/python3/site-packages"]}]"#
        );
    }

    #[test]
    fn test_validation_evn_marker_c6() {
        let exe = PathBuf::from("python3");
        let site = PathBuf::from("/usr/lib/python3/site-packages");
        let packages = vec![
            Package::from_name_version_durl("static-frame", "2.13.0", None).unwrap(),
            Package::from_name_version_durl("numpy", "1.19.3", None).unwrap(),
        ];

        let mut sfs = ScanFS::from_exe_site_packages(exe, site, packages).unwrap();

        let dm = DepManifest::try_from_iter(
            [
                "numpy==1.2; python_version > '20'",
                "numpy==2.0; python_version < '3.0'",
                "static_frame==2.13.0",
            ]
            .iter(),
        )
        .unwrap();

        let vr = sfs.to_validation_report(
            dm,
            ValidationFlags {
                permit_superset: true,
                permit_subset: false,
            },
            None,
            FlagLog(false),
        );
        let json = serde_json::to_string(&vr.to_validation_digest()).unwrap();
        assert_eq!(json, r#"[]"#);
    }

    #[test]
    fn test_validation_evn_marker_d1() {
        let exe = PathBuf::from("python3");
        let site = PathBuf::from("/usr/lib/python3/site-packages");
        let packages = vec![
            Package::from_name_version_durl("static-frame", "2.13.0", None).unwrap(),
            Package::from_name_version_durl("numpy", "2.0", None).unwrap(),
        ];

        let mut sfs = ScanFS::from_exe_site_packages(exe, site, packages).unwrap();

        let dm = DepManifest::try_from_iter(
            ["numpy==1.2", "numpy==2.0", "static_frame==2.13.0"].iter(),
        )
        .unwrap();

        let vr = sfs.to_validation_report(
            dm,
            ValidationFlags {
                permit_superset: true,
                permit_subset: false,
            },
            None,
            FlagLog(false),
        );
        let json = serde_json::to_string(&vr.to_validation_digest()).unwrap();
        assert_eq!(json, r#"[]"#);
    }

    #[test]
    fn test_validation_evn_marker_d2() {
        let exe = PathBuf::from("python3");
        let site = PathBuf::from("/usr/lib/python3/site-packages");
        let packages = vec![
            Package::from_name_version_durl("static-frame", "2.13.0", None).unwrap(),
            Package::from_name_version_durl("numpy", "2.2", None).unwrap(),
        ];

        let mut sfs = ScanFS::from_exe_site_packages(exe, site, packages).unwrap();

        let dm = DepManifest::try_from_iter(
            ["numpy==1.2", "numpy==2.0", "static_frame==2.13.0"].iter(),
        )
        .unwrap();

        let vr = sfs.to_validation_report(
            dm,
            ValidationFlags {
                permit_superset: true,
                permit_subset: false,
            },
            None,
            FlagLog(false),
        );
        let json = serde_json::to_string(&vr.to_validation_digest()).unwrap();
        assert_eq!(
            json,
            r#"[{"ecosystem":"python","package":null,"dependency":"numpy==1.2","explain":"Missing","sites":null},{"ecosystem":"python","package":null,"dependency":"numpy==2.0","explain":"Missing","sites":null}]"#
        );
    }

    #[test]
    fn test_validation_evn_marker_e() {
        // Resolve a real interpreter so the win32 markers evaluate against this
        // platform (a bare "python3" may not be spawnable on Windows).
        let exe = resolved_python_exe();
        let site = PathBuf::from("/usr/lib/python3/site-packages");
        let packages = vec![];
        let mut sfs = ScanFS::from_exe_site_packages(exe, site, packages).unwrap();

        let content = r#"
# This file is automatically @generated by Poetry 2.1.1 and should not be changed by hand.

[[package]]
name = "pathlib2"
version = "2.3.7.post1"
description = "Object-oriented filesystem paths"
optional = false
python-versions = "*"
groups = ["main"]
markers = "sys_platform == \"win32\""
files = [
    {file = "pathlib2-2.3.7.post1-py2.py3-none-any.whl", hash = "sha256:5266a0fd000452f1b3467d782f079a4343c63aaa119221fbdc4e39577489ca5b"},
    {file = "pathlib2-2.3.7.post1.tar.gz", hash = "sha256:9fe0edad898b83c0c3e199c842b27ed216645d2e177757b2dd67384d4113c641"},
]

[package.dependencies]
six = "*"

[[package]]
name = "six"
version = "1.17.0"
description = "Python 2 and 3 compatibility utilities"
optional = false
python-versions = "!=3.0.*,!=3.1.*,!=3.2.*,>=2.7"
groups = ["main"]
markers = "sys_platform == \"win32\""
files = [
    {file = "six-1.17.0-py2.py3-none-any.whl", hash = "sha256:4721f391ed90541fddacab5acf947aa0d3dc7d27b2e1e8eda2be8970586c3274"},
    {file = "six-1.17.0.tar.gz", hash = "sha256:ff70335d468e7eb6ec65b95b99d3a2836546063f63acc5171de367e834932a81"},
]

[metadata]
lock-version = "2.1"
python-versions = ">=3.13"
content-hash = "f05bd817b200790c9d7fdfecc11143473da90202f39a4a185ba66e28b04e079a"
"#;

        let fp_dir = tempdir().unwrap();
        let fp_lock = fp_dir.path().join("poetry.lock");
        let mut file = File::create(&fp_lock).unwrap();
        write!(file, "{}", content).unwrap();
        let dm = DepManifest::from_path(&fp_lock, None).unwrap();

        let vr = sfs.to_validation_report(
            dm,
            ValidationFlags {
                permit_superset: false,
                permit_subset: false,
            },
            None,
            FlagLog(false),
        );
        let json = serde_json::to_string(&vr.to_validation_digest()).unwrap();
        // Both dependencies are gated on `sys_platform == "win32"`, so they are
        // required (and Missing) on Windows but excluded on other platforms.
        #[cfg(windows)]
        let expected = r#"[{"ecosystem":"python","package":null,"dependency":"pathlib2==2.3.7.post1; sys_platform == \"win32\"","explain":"Missing","sites":null},{"ecosystem":"python","package":null,"dependency":"six==1.17.0; python_version != '3.0.*' and python_version != '3.1.*' and python_version != '3.2.*' and python_version >= '2.7' and sys_platform == \"win32\"","explain":"Missing","sites":null}]"#;
        #[cfg(not(windows))]
        let expected = r#"[]"#;
        assert_eq!(json, expected);
    }

    //--------------------------------------------------------------------------
    #[test]
    fn test_validation_ignore_a() {
        let exe = PathBuf::from("/usr/bin/python3");
        let site = PathBuf::from("/usr/lib/python3/site-packages");
        let packages = vec![
            Package::from_name_version_durl("numpy", "1.19.3", None).unwrap(),
            Package::from_name_version_durl("static-frame", "2.13.2", None).unwrap(),
            Package::from_name_version_durl("pip", "23.1.2", None).unwrap(),
        ];
        let mut sfs = ScanFS::from_exe_site_packages(exe, site, packages).unwrap();

        // hyphen / underscore are normalized
        let dm =
            DepManifest::try_from_iter(["numpy==1.19.3", "static_frame>=2.13.0"].iter())
                .unwrap();

        let vr1 = sfs.to_validation_report(
            dm.clone(),
            ValidationFlags {
                permit_superset: false,
                permit_subset: false,
            },
            None,
            FlagLog(false),
        );
        let json1 = serde_json::to_string(&vr1.to_validation_digest()).unwrap();
        assert_eq!(
            json1,
            r#"[{"ecosystem":"python","package":"pip-23.1.2","dependency":null,"explain":"Unrequired","sites":["/usr/lib/python3/site-packages"]}]"#
        );

        let mut ignore: HashSet<String> = HashSet::new();
        ignore.insert("pip".to_string());

        let vr2 = sfs.to_validation_report(
            dm.clone(),
            ValidationFlags {
                permit_superset: false,
                permit_subset: false,
            },
            Some(&ignore),
            FlagLog(false),
        );
        let json2 = serde_json::to_string(&vr2.to_validation_digest()).unwrap();
        assert_eq!(json2, r#"[]"#);
    }

    #[test]
    fn test_validation_ignore_b() {
        let exe = PathBuf::from("/usr/bin/python3");
        let site = PathBuf::from("/usr/lib/python3/site-packages");
        let packages = vec![
            Package::from_name_version_durl("numpy", "1.19.3", None).unwrap(),
            Package::from_name_version_durl("static-frame", "2.13.2", None).unwrap(),
        ];
        let mut sfs = ScanFS::from_exe_site_packages(exe, site, packages).unwrap();

        // hyphen / underscore are normalized
        let dm = DepManifest::try_from_iter(
            ["numpy==1.19.3", "static_frame>=2.13.0", "pip==23.1.2"].iter(),
        )
        .unwrap();

        let vr1 = sfs.to_validation_report(
            dm.clone(),
            ValidationFlags {
                permit_superset: false,
                permit_subset: false,
            },
            None,
            FlagLog(false),
        );
        let json1 = serde_json::to_string(&vr1.to_validation_digest()).unwrap();
        assert_eq!(
            json1,
            r#"[{"ecosystem":"python","package":null,"dependency":"pip==23.1.2","explain":"Missing","sites":null}]"#
        );

        let mut ignore: HashSet<String> = HashSet::new();
        ignore.insert("pip".to_string());

        let vr2 = sfs.to_validation_report(
            dm.clone(),
            ValidationFlags {
                permit_superset: false,
                permit_subset: false,
            },
            Some(&ignore),
            FlagLog(false),
        );
        let json2 = serde_json::to_string(&vr2.to_validation_digest()).unwrap();
        assert_eq!(json2, r#"[]"#);
    }

    //--------------------------------------------------------------------------
    #[test]
    fn test_search_a() {
        let exe = PathBuf::from("/usr/bin/python3");
        let site = PathBuf::from("/usr/lib/python3/site-packages");
        let packages = vec![
            Package::from_name_version_durl("numpy", "1.19.3", None).unwrap(),
            Package::from_name_version_durl("static-frame", "2.13.0", None).unwrap(),
            Package::from_name_version_durl("flask", "1.1.3", None).unwrap(),
        ];
        let sfs = ScanFS::from_exe_site_packages(exe, site, packages.clone()).unwrap();
        let matched = sfs.search_by_match("*.3", true);
        assert_eq!(matched, vec![packages[2].clone(), packages[0].clone()]);
    }

    #[test]
    fn test_search_b() {
        let exe = PathBuf::from("/usr/bin/python3");
        let site = PathBuf::from("/usr/lib/python3/site-packages");
        let packages = vec![
            Package::from_name_version_durl("numpy", "1.19.3", None).unwrap(),
            Package::from_name_version_durl("static-frame", "2.13.0", None).unwrap(),
            Package::from_name_version_durl("flask", "1.1.3", None).unwrap(),
        ];
        let sfs = ScanFS::from_exe_site_packages(exe, site, packages.clone()).unwrap();
        let matched = sfs.search_by_match("*frame*", true);
        assert_eq!(matched, vec![packages[1].clone()]);
    }

    //--------------------------------------------------------------------------

    #[test]
    fn test_serialize_a() {
        let exe = PathBuf::from("/usr/bin/python3");
        let site = PathBuf::from("/usr/lib/python3/site-packages");
        let packages = vec![
            Package::from_name_version_durl("numpy", "1.19.3", None).unwrap(),
            Package::from_name_version_durl("static-frame", "2.13.0", None).unwrap(),
            Package::from_name_version_durl("flask", "1.1.3", None).unwrap(),
        ];
        let sfs = ScanFS::from_exe_site_packages(exe, site, packages.clone()).unwrap();
        let json = serde_json::to_string(&sfs).unwrap();
        assert_eq!(
            json,
            r#"{"paths":["/usr/bin/python3","/usr/lib/python3/site-packages"],"origins":[{"ecosystem":"python","path":0}],"sites":[{"ecosystem":"python","kind":"installed","path":1}],"origin_sites":[{"origin":0,"sites":[0]}],"packages":[{"package":{"ecosystem":"python","name":"flask","key":"flask","version":"1.1.3","direct_url":null,"purl":"pkg:pypi/flask@1.1.3"},"sites":[0]},{"package":{"ecosystem":"python","name":"numpy","key":"numpy","version":"1.19.3","direct_url":null,"purl":"pkg:pypi/numpy@1.19.3"},"sites":[0]},{"package":{"ecosystem":"python","name":"static-frame","key":"static_frame","version":"2.13.0","direct_url":null,"purl":"pkg:pypi/static-frame@2.13.0"},"sites":[0]}],"config":{"force_usite":false,"all_users":false,"ecosystems":["python","npm","cargo","gha","vscode","go","ruby","php","precommit","swift","chromium","firefox","nuget","pub","hex"],"roots":[],"sites":"primary"},"origins_hash":"e5b0eec10c389f09020e67eff3117f9873358ba5d2e94048e517e9c4d77fe3f0"}"#
        );

        let sfsd: ScanFS = serde_json::from_str(&json).unwrap();
        assert_eq!(sfsd.origin_to_sites.len(), 1);
        assert_eq!(sfsd.package_to_sites.len(), 3);
        assert_eq!(sfsd, sfs);
    }

    #[test]
    fn test_serialize_b() {
        let exe1 = PathBuf::from("/usr/bin/python3");
        let exe2 = PathBuf::from("/opt/venv/bin/python");
        let site1 = PathBuf::from("/usr/lib/python3/site-packages");
        let site2 = PathBuf::from("/opt/venv/lib/python3.9/site-packages");

        let pkg_numpy = Package::from_name_version_durl("numpy", "1.21.0", None).unwrap();
        let pkg_pandas =
            Package::from_name_version_durl("pandas", "1.3.0", None).unwrap();
        let pkg_flask = Package::from_name_version_durl("flask", "2.0.1", None).unwrap();
        let pkg_requests =
            Package::from_name_version_durl("requests", "2.25.1", None).unwrap();

        let o1 = Origin::new(Ecosystem::Python, PathShared::from(&exe1));
        let o2 = Origin::new(Ecosystem::Python, PathShared::from(&exe2));
        let s1 = Site::python(PathShared::from(&site1));
        let s2 = Site::python(PathShared::from(&site2));

        let mut origin_to_sites = HashMap::new();
        origin_to_sites.insert(o1.clone(), vec![s1.clone()]);
        // provide sites out of order to test sorting
        origin_to_sites.insert(o2.clone(), vec![s2.clone(), s1.clone()]);

        let mut package_to_sites = HashMap::new();
        package_to_sites.insert(pkg_numpy.clone(), vec![s2.clone(), s1.clone()]);
        package_to_sites.insert(pkg_pandas.clone(), vec![s2.clone()]);
        package_to_sites.insert(pkg_flask.clone(), vec![s1.clone()]);
        package_to_sites.insert(pkg_requests.clone(), vec![s2.clone()]);

        let sfs = ScanFS::from_parts(
            origin_to_sites,
            package_to_sites,
            ScanConfig::new(false, false),
            "hash".to_string(),
        );

        let json = serde_json::to_string(&sfs).unwrap();
        let expected_json = r#"{"paths":["/opt/venv/bin/python","/usr/bin/python3","/opt/venv/lib/python3.9/site-packages","/usr/lib/python3/site-packages"],"origins":[{"ecosystem":"python","path":0},{"ecosystem":"python","path":1}],"sites":[{"ecosystem":"python","kind":"installed","path":2},{"ecosystem":"python","kind":"installed","path":3}],"origin_sites":[{"origin":0,"sites":[0,1]},{"origin":1,"sites":[1]}],"packages":[{"package":{"ecosystem":"python","name":"flask","key":"flask","version":"2.0.1","direct_url":null,"purl":"pkg:pypi/flask@2.0.1"},"sites":[1]},{"package":{"ecosystem":"python","name":"numpy","key":"numpy","version":"1.21.0","direct_url":null,"purl":"pkg:pypi/numpy@1.21.0"},"sites":[0,1]},{"package":{"ecosystem":"python","name":"pandas","key":"pandas","version":"1.3.0","direct_url":null,"purl":"pkg:pypi/pandas@1.3.0"},"sites":[0]},{"package":{"ecosystem":"python","name":"requests","key":"requests","version":"2.25.1","direct_url":null,"purl":"pkg:pypi/requests@2.25.1"},"sites":[0]}],"config":{"force_usite":false,"all_users":false,"ecosystems":["python","npm","cargo","gha","vscode","go","ruby","php","precommit","swift","chromium","firefox","nuget","pub","hex"],"roots":[],"sites":"primary"},"origins_hash":"hash"}"#;
        assert_eq!(json, expected_json);

        let sfsd: ScanFS = serde_json::from_str(&json).unwrap();
        assert_eq!(sfsd, sfs);
        // Check deserialized sizes
        assert_eq!(sfsd.origin_to_sites.len(), 2);
        assert_eq!(sfsd.package_to_sites.len(), 4);
        assert_eq!(sfsd.site_to_origins.len(), 2);

        // Check that numpy maps to both sites, sorted by path
        let numpy_sites = sfsd.package_to_sites.get(&pkg_numpy).unwrap();
        assert_eq!(numpy_sites, &vec![s2.clone(), s1.clone()]);

        // Check site_to_origins mapping, sorted by path
        assert_eq!(
            sfsd.site_to_origins.get(&s1),
            Some(&vec![o2.clone(), o1.clone()])
        );
        assert_eq!(sfsd.site_to_origins.get(&s2), Some(&vec![o2.clone()]));
    }

    #[test]
    fn test_to_hash_a() {
        let exe = PathBuf::from("/usr/bin/python3");
        let site = PathBuf::from("/usr/lib/python3/site-packages");
        let packages = vec![
            Package::from_name_version_durl("numpy", "1.19.3", None).unwrap(),
            Package::from_name_version_durl("static-frame", "2.13.0", None).unwrap(),
            Package::from_name_version_durl("flask", "1.1.3", None).unwrap(),
        ];
        let sfs = ScanFS::from_exe_site_packages(exe, site, packages.clone()).unwrap();
        assert_eq!(
            sfs.origins_hash,
            "e5b0eec10c389f09020e67eff3117f9873358ba5d2e94048e517e9c4d77fe3f0"
        );
    }

    #[test]
    fn test_to_hash_b() {
        let exe = PathBuf::from("/usr/local/bin/python3");
        let site = PathBuf::from("/usr/lib/python3/site-packages");
        let packages = vec![
            Package::from_name_version_durl("numpy", "1.19.3", None).unwrap(),
            Package::from_name_version_durl("static-frame", "2.13.0", None).unwrap(),
            Package::from_name_version_durl("flask", "1.1.3", None).unwrap(),
        ];
        let sfs = ScanFS::from_exe_site_packages(exe, site, packages.clone()).unwrap();
        assert_eq!(
            sfs.origins_hash,
            "8f64b39b66c66a229ca5d508566656bfa5a271728d1b0ef15fb2857599401de1"
        );
    }

    /// A scan with one Python site (numpy, flask) and one Cargo lockfile (serde).
    fn mixed_scan() -> ScanFS {
        let py_site =
            Site::python(PathShared::from("/venv/lib/python3.12/site-packages"));
        let cargo_site = Site::new(
            Ecosystem::Cargo,
            SiteKind::Lockfile,
            PathShared::from("/src/proj/Cargo.lock"),
        );
        let mut origin_to_sites = HashMap::new();
        origin_to_sites.insert(
            Origin::new(Ecosystem::Python, PathShared::from("/venv/bin/python3")),
            vec![py_site.clone()],
        );
        origin_to_sites.insert(
            Origin::new(Ecosystem::Cargo, PathShared::from("/src/proj")),
            vec![cargo_site.clone()],
        );
        let mut package_to_sites = HashMap::new();
        for (name, version) in [("numpy", "2.1.0"), ("flask", "3.0.0")] {
            package_to_sites.insert(
                Package::from_name_version_durl(name, version, None).unwrap(),
                vec![py_site.clone()],
            );
        }
        package_to_sites.insert(
            Package::new(
                Ecosystem::Cargo,
                "serde",
                crate::version_spec::VersionSpec::new("1.0.200"),
                None,
            ),
            vec![cargo_site],
        );
        ScanFS::from_parts(
            origin_to_sites,
            package_to_sites,
            ScanConfig::new(false, false),
            "hash".to_string(),
        )
    }

    #[test]
    fn test_mixed_derive_a() {
        let sfs = mixed_scan();
        let al = sfs.to_allow_list(Anchor::Lower).unwrap();
        // Python requirements hold only Python packages; the cargo crate is in its own section
        assert_eq!(al.python.as_ref().unwrap().len(), 2);
        assert!(!al.is_python_only());
        assert!(al
            .to_toml()
            .contains("[cargo]\n\"serde\" = \">=1.0.200\"\n"));
    }

    #[test]
    fn test_mixed_validate_allow_list_a() {
        let mut sfs = mixed_scan();
        let vf = || ValidationFlags {
            permit_superset: false,
            permit_subset: false,
        };
        // a Python-only bound: cargo is not validated (no section), unless strict
        let al = AllowList::from_python(
            DepManifest::try_from_iter(vec!["numpy>=2", "flask>=3"]).unwrap(),
        );
        assert!(sfs
            .to_allow_list_validation(&al, vf(), None, false, FlagLog(false))
            .is_empty());
        let vr = sfs.to_allow_list_validation(&al, vf(), None, true, FlagLog(false));
        assert_eq!(vr.records.len(), 1);
        assert_eq!(vr.records[0].ecosystem, Ecosystem::Cargo);
        assert_eq!(vr.records[0].explain().to_string(), "Unrequired");

        // a fetter.toml: misdefined, missing, and a satisfied requirement
        let al = AllowList::from_fetter_toml(
            "[python]\nrequirements = [\"numpy>=2\", \"flask>=3\"]\n[cargo]\n\"serde\" = \"2\"\n\"tokio\" = \"1\"\n",
        )
        .unwrap();
        let vr = sfs.to_allow_list_validation(&al, vf(), None, false, FlagLog(false));
        let explain: Vec<(String, String, String)> = vr
            .records
            .iter()
            .map(|r| {
                (
                    r.ecosystem.to_string(),
                    r.dependency
                        .as_ref()
                        .map(|d| d.to_string())
                        .unwrap_or_default(),
                    r.explain().to_string(),
                )
            })
            .collect();
        assert_eq!(
            explain,
            vec![
                (
                    "cargo".to_string(),
                    "serde 2".to_string(),
                    "Misdefined".to_string()
                ),
                (
                    "cargo".to_string(),
                    "tokio 1".to_string(),
                    "Missing".to_string()
                ),
            ]
        );
        // subset permits the missing one; superset permits unrequired
        let vr = sfs.to_allow_list_validation(
            &al,
            ValidationFlags {
                permit_superset: false,
                permit_subset: true,
            },
            None,
            false,
            FlagLog(false),
        );
        assert_eq!(vr.records.len(), 1);
    }

    #[test]
    fn test_mixed_validate_python_only_a() {
        let mut sfs = mixed_scan();
        let dm = DepManifest::try_from_iter(vec!["numpy>=2", "flask>=3"]).unwrap();
        let vr = sfs.to_validation_report(
            dm,
            ValidationFlags {
                permit_superset: false,
                permit_subset: false,
            },
            None,
            FlagLog(false),
        );
        // serde is not reported as Unrequired against a Python bound
        assert!(vr.is_empty(), "{:?}", vr.records);
    }

    #[test]
    fn test_mixed_search_and_count_a() {
        let sfs = mixed_scan();
        // search and scan include all ecosystems
        assert_eq!(sfs.search_by_match("*", true).len(), 3);
        let packages = sfs.get_packages();
        // sorted by ecosystem first: python before cargo
        assert_eq!(packages[0].ecosystem, Ecosystem::Python);
        assert_eq!(packages[2].ecosystem, Ecosystem::Cargo);
    }

    #[test]
    fn test_site_install_a() {
        let site_shared1 = Site::python(PathShared::from("foo"));
        let site_shared2 = Site::python(PathShared::from("bar"));
        let exe1 = PathBuf::from("a");
        let exe2 = PathBuf::from("b");

        let p1 = Package::from_name_version_durl("numpy", "1.19.3", None).unwrap();
        let p2 = Package::from_name_version_durl("static-frame", "2.13.0", None).unwrap();
        let p3 = Package::from_name_version_durl("flask", "1.1.3", None).unwrap();

        let mut origin_to_sites = HashMap::new();
        origin_to_sites.insert(
            Origin::new(Ecosystem::Python, exe1.clone().into()),
            vec![site_shared1.clone()],
        );
        origin_to_sites.insert(
            Origin::new(Ecosystem::Python, exe2.clone().into()),
            vec![site_shared2.clone()],
        );

        let exes = vec![exe1.clone(), exe2.clone()];

        let mut package_to_sites = HashMap::new();
        package_to_sites.insert(p1, vec![site_shared1.clone()]);
        package_to_sites.insert(p2, vec![site_shared1.clone()]);
        package_to_sites.insert(p3, vec![site_shared1.clone(), site_shared2.clone()]);

        let config = ScanConfig::new(false, false);
        let origins_hash = hash_paths(&exes, &config);
        let sfs =
            ScanFS::from_parts(origin_to_sites, package_to_sites, config, origins_hash);

        let bound = PathBuf::from("foo");
        let bound_options = None;
        let vf = ValidationFlags {
            permit_superset: false,
            permit_subset: false,
        };
        let ignore = vec![];
        // ensure this retruns an error when multiple exe are defined
        assert!(sfs
            .site_validate_install(
                &bound,
                &bound_options,
                &ignore,
                &vf,
                None,
                FlagLog(false)
            )
            .is_err());
    }

    #[test]
    fn test_from_exes_a() {
        let exe1 = PathBuf::from("a");
        let exe2 = PathBuf::from("b");
        let exes = vec![exe1, exe2];
        let config = ScanConfig::new(false, false);
        let post = ScanFS::from_origin_paths(&exes, &config, FlagLog(false));
        // error for bad exe
        assert!(post.is_err());
    }

    #[test]
    fn test_from_exes_equality_comparison() {
        // Use a bare interpreter name so exe_path_normalize resolves it to a real,
        // existing path on every platform (a hardcoded /usr/bin/python3 does not
        // exist on Windows).
        let name = crate::util::default_python_exe_names()[0];
        let exe1 = PathBuf::from(name);
        let exe2 = PathBuf::from(name);

        let exes = vec![exe1.clone(), exe2.clone()];

        let config = ScanConfig::new(false, false);
        let scan1 = ScanFS::from_origin_paths(&exes, &config, FlagLog(false))
            .expect("Failed to build ScanFS from the first ordering");
        let scan2 = ScanFS::from_origin_paths(&exes, &config, FlagLog(false))
            .expect("Failed to build ScanFS from the shuffled executables");

        let json1 = serde_json::to_string(&scan1).expect("Failed to serialize scan1");
        let json2 = serde_json::to_string(&scan2).expect("Failed to serialize scan2");

        assert_eq!(
            json1, json2,
            "Non-deterministic serialization! ScanFS outputs differ between runs.
             json1: {}
             json2: {}",
            json1, json2
        );
    }
}
