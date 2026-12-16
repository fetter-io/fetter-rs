use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::fs;
use std::io;
use std::marker::Send;
use std::path::Path;
use std::path::PathBuf;

use rayon::prelude::*;

use crate::eco::scanner_for;
use crate::eco::Artifacts;
use crate::ecosystem::Ecosystem;
use crate::origin_site::Site;
use crate::package::Package;
use crate::table::ColumnFormat;
use crate::table::Rowable;
use crate::table::RowableContext;
use crate::table::Tableable;
use crate::util::logger;
use crate::util::FlagLog;

//------------------------------------------------------------------------------
/// Make a tree writable so it can be removed (Go's module cache is read-only). Symlinks are not followed.
fn make_writable(path: &Path) {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return;
    };
    if meta.file_type().is_symlink() {
        return;
    }
    let mut perms = meta.permissions();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        perms.set_mode(perms.mode() | 0o200);
    }
    #[cfg(not(unix))]
    {
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
    }
    let _ = fs::set_permissions(path, perms);
    if meta.is_dir() {
        for entry in fs::read_dir(path).into_iter().flatten().flatten() {
            make_writable(&entry.path());
        }
    }
}

/// Remove one file or directory (recursively; a symlink is removed, not followed). A path already gone counts as removed. On a permission error, the path (and, for a file, its directory) is made writable and removal is retried once.
fn remove_path(path: &Path, is_dir: bool) -> Result<(), String> {
    let remove = || {
        if is_dir {
            fs::remove_dir_all(path)
        } else {
            fs::remove_file(path)
        }
    };
    let result = match remove() {
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            make_writable(path);
            if let Some(parent) = path.parent() {
                if !is_dir {
                    make_writable_dir(parent);
                }
            }
            remove()
        }
        r => r,
    };
    match result {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

/// Make only this directory writable (not its contents), so an entry can be removed from it.
fn make_writable_dir(dir: &Path) {
    if let Ok(meta) = fs::symlink_metadata(dir) {
        let mut perms = meta.permissions();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            perms.set_mode(perms.mode() | 0o200);
        }
        #[cfg(not(unix))]
        {
            #[allow(clippy::permissions_set_readonly_false)]
            perms.set_readonly(false);
        }
        let _ = fs::set_permissions(dir, perms);
    }
}

/// True if `path` is below (or is) one of `dirs`.
fn under_any(path: &Path, dirs: &HashSet<&Path>) -> bool {
    path.ancestors().any(|a| dirs.contains(a))
}

/// What `purge-*` did with one package at one site.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PurgeResult {
    /// Every artifact is gone: the number of files and directories removed (or already absent).
    Removed { files: usize, dirs: usize },
    /// Not removed, for this reason.
    Skipped(&'static str),
    /// Some artifacts could not be removed.
    Failed(Vec<(PathBuf, String)>),
}

/// Remove the artifacts of each record. Paths listed by several records (a shared cache, such as NuGet's global packages folder, the pub cache or Go's module cache) are removed once; files below a directory being removed are not removed one by one; directories within another being removed are skipped. Kept artifacts (`Artifacts::keep`) are skipped.
fn purge_records(
    records: &[(Package, Site, Artifacts)],
    log: FlagLog,
) -> Vec<PurgeResult> {
    let active = || records.iter().filter(|(_, _, a)| a.keep.is_none());
    let all_dirs: HashSet<&Path> = active()
        .flat_map(|(_, _, a)| a.dirs.iter().map(PathBuf::as_path))
        .collect();
    // outermost directories, and files not below any of them
    let dirs: Vec<&Path> = all_dirs
        .iter()
        .copied()
        .filter(|d| !d.parent().is_some_and(|p| under_any(p, &all_dirs)))
        .collect();
    let files: HashSet<&Path> = active()
        .flat_map(|(_, _, a)| a.files.iter())
        .filter(|(f, exists)| *exists && !under_any(f, &all_dirs))
        .map(|(f, _)| f.as_path())
        .collect();
    let errors: HashMap<&Path, String> = dirs
        .par_iter()
        .map(|d| (*d, true))
        .chain(files.par_iter().map(|f| (*f, false)))
        .filter_map(|(path, is_dir)| {
            let r = remove_path(path, is_dir);
            match &r {
                Ok(()) => logger!(log, module_path!(), "Removed {:?}", path),
                Err(e) => {
                    logger!(log, module_path!(), "Failed to remove {:?}: {}", path, e)
                }
            }
            r.err().map(|e| (path, e))
        })
        .collect();
    records
        .iter()
        .map(|(_, _, a)| {
            if let Some(reason) = a.keep {
                return PurgeResult::Skipped(reason);
            }
            // a path failed if it, or a directory it is below, failed
            let failed = |p: &Path| {
                p.ancestors()
                    .find_map(|a| errors.get(a))
                    .map(|e| (p.to_path_buf(), e.clone()))
            };
            let mut failures: Vec<(PathBuf, String)> = a
                .dirs
                .iter()
                .map(PathBuf::as_path)
                .chain(a.files.iter().filter(|(_, e)| *e).map(|(f, _)| f.as_path()))
                .filter_map(failed)
                .collect();
            if failures.is_empty() {
                PurgeResult::Removed {
                    files: a.files.iter().filter(|(_, e)| *e).count(),
                    dirs: a.dirs.len(),
                }
            } else {
                failures.sort();
                failures.dedup();
                PurgeResult::Failed(failures)
            }
        })
        .collect()
}

//------------------------------------------------------------------------------
trait UnpackRecordTrait {
    /// Return a new record; caller must clone as needed.
    fn new(package: Package, site: Site, artifacts: Artifacts) -> Self;
}

//------------------------------------------------------------------------------
#[derive(Debug, Clone)]
pub(crate) struct UnpackFullRecord {
    package: Package,
    site: Site,
    artifacts: Artifacts,
}

impl UnpackRecordTrait for UnpackFullRecord {
    fn new(package: Package, site: Site, artifacts: Artifacts) -> Self {
        UnpackFullRecord {
            package,
            site,
            artifacts,
        }
    }
}

impl Rowable for UnpackFullRecord {
    fn to_rows(&self, context: &RowableContext) -> Vec<Vec<String>> {
        let is_tty = *context == RowableContext::Tty;

        let mut package_set = false;
        let mut package_display = || {
            if !is_tty || !package_set {
                package_set = true;
                (self.package.ecosystem.to_string(), self.package.to_string())
            } else {
                ("".to_string(), "".to_string())
            }
        };

        let mut site_set = false;
        let mut site_display = || {
            if !is_tty || !site_set {
                site_set = true;
                self.site.to_string()
            } else {
                "".to_string()
            }
        };

        let mut rows: Vec<Vec<String>> = Vec::new();
        for (fp, exists) in &self.artifacts.files {
            let (eco, package) = package_display();
            rows.push(vec![
                eco,
                package,
                site_display(),
                exists.to_string(),
                fp.display().to_string(),
            ]);
        }

        for dir in &self.artifacts.dirs {
            let (eco, package) = package_display();
            rows.push(vec![
                eco,
                package,
                site_display(),
                true.to_string(),
                dir.display().to_string(),
            ]);
        }

        rows
    }
}
//------------------------------------------------------------------------------
#[derive(Debug, Clone)]
pub(crate) struct UnpackCountRecord {
    package: Package,
    site: Site,
    artifacts: Artifacts,
}

impl UnpackRecordTrait for UnpackCountRecord {
    fn new(package: Package, site: Site, artifacts: Artifacts) -> Self {
        UnpackCountRecord {
            package,
            site,
            artifacts,
        }
    }
}

impl Rowable for UnpackCountRecord {
    fn to_rows(&self, _context: &RowableContext) -> Vec<Vec<String>> {
        vec![vec![
            self.package.ecosystem.to_string(),
            self.package.to_string(),
            self.site.to_string(),
            self.artifacts.files.len().to_string(),
            self.artifacts.dirs.len().to_string(),
        ]]
    }
}

//------------------------------------------------------------------------------
/// Read the artifacts of each package at each of its sites, asking each site's scanner once for all packages wanted there. Records are ordered by package, then site.
fn package_to_sites_to_records<R>(
    package_to_sites: &HashMap<Package, Vec<Site>>,
) -> Vec<R>
where
    R: UnpackRecordTrait + Sync + Send,
{
    package_to_sites_to_artifacts(package_to_sites)
        .into_iter()
        .map(|(p, site, a)| R::new(p, site, a))
        .collect()
}

fn package_to_sites_to_artifacts(
    package_to_sites: &HashMap<Package, Vec<Site>>,
) -> Vec<(Package, Site, Artifacts)> {
    let mut site_to_wanted: HashMap<&Site, HashSet<&Package>> = HashMap::new();
    for (package, sites) in package_to_sites {
        for site in sites {
            site_to_wanted.entry(site).or_default().insert(package);
        }
    }
    let mut found: Vec<(Package, Site, Artifacts)> = site_to_wanted
        .into_par_iter()
        .flat_map_iter(|(site, wanted)| {
            scanner_for(site.ecosystem)
                .map(|s| s.site_to_artifacts(site, &wanted))
                .unwrap_or_default()
                .into_iter()
                .map(move |(p, a)| (p, site.clone(), a))
        })
        .collect();
    found.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
    found
}

/// True if `site` is one where its ecosystem installs files (an installed site, or for Go, the `go.mod` through which the module cache is found).
pub(crate) fn is_artifact_site(site: &Site) -> bool {
    scanner_for(site.ecosystem)
        .is_some_and(|s| s.artifact_site_kinds().contains(&site.kind))
}

/// Per ecosystem, the number of packages found only at sites where their ecosystem installs no files (lockfiles, manifests), which have no installed artifacts.
fn count_without_artifacts(
    package_to_sites: &HashMap<Package, Vec<Site>>,
) -> Vec<(Ecosystem, usize)> {
    let mut counts: BTreeMap<Ecosystem, usize> = BTreeMap::new();
    for (package, sites) in package_to_sites {
        if !sites.iter().any(is_artifact_site) {
            *counts.entry(package.ecosystem).or_default() += 1;
        }
    }
    counts.into_iter().collect()
}

//------------------------------------------------------------------------------
pub(crate) struct UnpackFullReport {
    records: Vec<UnpackFullRecord>,
}

impl Tableable<UnpackFullRecord> for UnpackFullReport {
    fn get_header(&self) -> Vec<ColumnFormat> {
        vec![
            ColumnFormat::new("Ecosystem".to_string(), false, "#666666".to_string()),
            ColumnFormat::new("Package".to_string(), false, "#666666".to_string()),
            ColumnFormat::new("Site".to_string(), true, "#666666".to_string()),
            ColumnFormat::new("Exists".to_string(), false, "#666666".to_string()),
            ColumnFormat::new("Artifacts".to_string(), true, "#666666".to_string()),
        ]
    }
    fn get_records(&self) -> &Vec<UnpackFullRecord> {
        &self.records
    }
}

//------------------------------------------------------------------------------
pub(crate) struct UnpackCountReport {
    records: Vec<UnpackCountRecord>,
}

impl Tableable<UnpackCountRecord> for UnpackCountReport {
    fn get_header(&self) -> Vec<ColumnFormat> {
        vec![
            ColumnFormat::new("Ecosystem".to_string(), false, "#666666".to_string()),
            ColumnFormat::new("Package".to_string(), false, "#666666".to_string()),
            ColumnFormat::new("Site".to_string(), true, "#666666".to_string()),
            ColumnFormat::new("Files".to_string(), false, "#666666".to_string()),
            ColumnFormat::new("Dirs".to_string(), false, "#666666".to_string()),
        ]
    }
    fn get_records(&self) -> &Vec<UnpackCountRecord> {
        &self.records
    }
}

//------------------------------------------------------------------------------
enum UnpackBody {
    Full(UnpackFullReport),
    Count(UnpackCountReport),
}

pub(crate) struct UnpackReport {
    body: UnpackBody,
    /// Per ecosystem, the number of selected packages known only from lockfiles or manifests, which have no installed artifacts and so no records.
    pub(crate) without_artifacts: Vec<(Ecosystem, usize)>,
}

impl UnpackReport {
    pub(crate) fn from_package_to_sites(
        count: bool,
        package_to_sites: &HashMap<Package, Vec<Site>>,
    ) -> Self {
        let body = if count {
            let records = package_to_sites_to_records(package_to_sites);
            UnpackBody::Count(UnpackCountReport { records })
        } else {
            let records = package_to_sites_to_records(package_to_sites);
            UnpackBody::Full(UnpackFullReport { records })
        };
        UnpackReport {
            body,
            without_artifacts: count_without_artifacts(package_to_sites),
        }
    }

    pub(crate) fn to_writer(&self, stderr: bool) -> io::Result<()> {
        match &self.body {
            UnpackBody::Full(report) => report.to_writer(stderr),
            UnpackBody::Count(report) => report.to_writer(stderr),
        }
    }

    pub(crate) fn to_file(&self, file_path: &PathBuf, delimiter: char) -> io::Result<()> {
        match &self.body {
            UnpackBody::Full(report) => report.to_file(file_path, delimiter),
            UnpackBody::Count(report) => report.to_file(file_path, delimiter),
        }
    }

    /// Packages whose artifacts `purge-*` keeps: each package, site and reason.
    pub(crate) fn kept(&self) -> Vec<(&Package, &Site, &'static str)> {
        let UnpackBody::Full(report) = &self.body else {
            return Vec::new();
        };
        report
            .records
            .iter()
            .filter_map(|r| r.artifacts.keep.map(|k| (&r.package, &r.site, k)))
            .collect()
    }
}

//------------------------------------------------------------------------------
/// One package at one site, and what `purge-*` did with it.
#[derive(Debug, Clone)]
pub(crate) struct PurgeRecord {
    pub(crate) package: Package,
    pub(crate) site: Site,
    pub(crate) result: PurgeResult,
}

impl Rowable for PurgeRecord {
    fn to_rows(&self, _context: &RowableContext) -> Vec<Vec<String>> {
        let (result, detail) = match &self.result {
            PurgeResult::Removed { files, dirs } => {
                ("removed".to_string(), format!("{files} files, {dirs} dirs"))
            }
            PurgeResult::Skipped(reason) => ("skipped".to_string(), reason.to_string()),
            PurgeResult::Failed(errors) => (
                "failed".to_string(),
                errors
                    .iter()
                    .map(|(p, e)| format!("{}: {e}", p.display()))
                    .collect::<Vec<_>>()
                    .join("; "),
            ),
        };
        vec![vec![
            self.package.ecosystem.to_string(),
            self.package.to_string(),
            self.site.to_string(),
            result,
            detail,
        ]]
    }
}

/// The outcome of `purge-*`.
pub(crate) struct PurgeReport {
    pub(crate) records: Vec<PurgeRecord>,
    /// Per ecosystem, the number of selected packages with no installed artifacts.
    pub(crate) without_artifacts: Vec<(Ecosystem, usize)>,
}

impl PurgeReport {
    /// Remove the artifacts of each package at each of its sites.
    pub(crate) fn from_package_to_sites(
        package_to_sites: &HashMap<Package, Vec<Site>>,
        log: FlagLog,
    ) -> Self {
        let found = package_to_sites_to_artifacts(package_to_sites);
        let results = purge_records(&found, log);
        let records = found
            .into_iter()
            .zip(results)
            .map(|((package, site, _), result)| PurgeRecord {
                package,
                site,
                result,
            })
            .collect();
        PurgeReport {
            records,
            without_artifacts: count_without_artifacts(package_to_sites),
        }
    }

    fn count(&self, f: impl Fn(&PurgeResult) -> bool) -> usize {
        self.records.iter().filter(|r| f(&r.result)).count()
    }

    pub(crate) fn removed(&self) -> usize {
        self.count(|r| matches!(r, PurgeResult::Removed { .. }))
    }

    pub(crate) fn skipped(&self) -> usize {
        self.count(|r| matches!(r, PurgeResult::Skipped(_)))
    }

    pub(crate) fn failed(&self) -> usize {
        self.count(|r| matches!(r, PurgeResult::Failed(_)))
    }

    /// Ecosystems from which something was removed.
    pub(crate) fn removed_ecosystems(&self) -> Vec<Ecosystem> {
        let set: std::collections::BTreeSet<Ecosystem> = self
            .records
            .iter()
            .filter(|r| matches!(r.result, PurgeResult::Removed { .. }))
            .map(|r| r.package.ecosystem)
            .collect();
        set.into_iter().collect()
    }
}

impl Tableable<PurgeRecord> for PurgeReport {
    fn get_header(&self) -> Vec<ColumnFormat> {
        vec![
            ColumnFormat::new("Ecosystem".to_string(), false, "#666666".to_string()),
            ColumnFormat::new("Package".to_string(), false, "#666666".to_string()),
            ColumnFormat::new("Site".to_string(), true, "#666666".to_string()),
            ColumnFormat::new("Result".to_string(), false, "#666666".to_string()),
            ColumnFormat::new("Detail".to_string(), true, "#666666".to_string()),
        ]
    }
    fn get_records(&self) -> &Vec<PurgeRecord> {
        &self.records
    }
}

//------------------------------------------------------------------------------
#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::fs::File;
    use std::io::Write;
    use tempfile::tempdir;

    use crate::origin_site::SiteKind;
    use crate::path_shared::PathShared;
    use std::path::Path;

    fn write(fp: &Path, content: &str) {
        fs::create_dir_all(fp.parent().unwrap()).unwrap();
        let mut f = File::create(fp).unwrap();
        write!(f, "{}", content).unwrap();
    }

    fn pj(name: &str, version: &str) -> String {
        format!(r#"{{"name": "{name}", "version": "{version}"}}"#)
    }

    /// Map every package of each site to that site, as a ScanFS does.
    fn package_to_sites(sites: &[Site]) -> HashMap<Package, Vec<Site>> {
        let mut out: HashMap<Package, Vec<Site>> = HashMap::new();
        for site in sites {
            for p in scanner_for(site.ecosystem).unwrap().site_to_packages(site) {
                out.entry(p).or_default().push(site.clone());
            }
        }
        out
    }

    fn summary(records: &[UnpackFullRecord]) -> Vec<(String, usize, usize)> {
        records
            .iter()
            .map(|r| {
                (
                    r.package.to_string(),
                    r.artifacts.files.len(),
                    r.artifacts.dirs.len(),
                )
            })
            .collect()
    }

    #[test]
    fn test_npm_artifacts_a() {
        let dir = tempdir().unwrap();
        let nm = dir.path().join("node_modules");
        write(&nm.join("a/package.json"), &pj("a", "1.0.0"));
        write(&nm.join("a/index.js"), "");
        write(&nm.join("a/lib/x.js"), "");
        // nested dependency: its files belong to b, not a
        write(&nm.join("a/node_modules/b/package.json"), &pj("b", "2.0.0"));
        write(&nm.join("a/node_modules/b/b.js"), "");
        // the same b installed again at the top level
        write(&nm.join("b/package.json"), &pj("b", "2.0.0"));
        write(&nm.join("@s/c/package.json"), &pj("@s/c", "3.0.0"));
        write(&nm.join(".bin/tool"), "");

        let site = Site::new(
            Ecosystem::Npm,
            SiteKind::Installed,
            PathShared::from(nm.clone()),
        );
        let p2s = package_to_sites(&[site]);
        let records: Vec<UnpackFullRecord> = package_to_sites_to_records(&p2s);
        assert_eq!(
            summary(&records),
            vec![
                ("@s/c-3.0.0".to_string(), 1, 1),
                ("a-1.0.0".to_string(), 3, 1),
                ("b-2.0.0".to_string(), 3, 2),
            ]
        );
        let a = &records[1].artifacts;
        assert_eq!(a.dirs, vec![nm.join("a")]);
        assert!(a
            .files
            .iter()
            .all(|(fp, exists)| *exists && !fp.starts_with(nm.join("a/node_modules"))));
        assert!(count_without_artifacts(&p2s).is_empty());
    }

    #[test]
    fn test_cargo_and_lockfile_artifacts_a() {
        let dir = tempdir().unwrap();
        let home = dir.path().join("cargo");
        write(
            &home.join(".crates2.json"),
            r#"{"installs": {
                "ripgrep 14.1.0 (registry+https://github.com/rust-lang/crates.io-index)": {"bins": ["rg"]},
                "tool 1.0.0 (registry+https://github.com/rust-lang/crates.io-index)": {"bins": ["a", "b"]}
            }}"#,
        );
        write(&home.join("bin/rg"), "");
        write(&home.join("bin/a"), "");
        let installed = Site::new(
            Ecosystem::Cargo,
            SiteKind::Installed,
            PathShared::from(home.join(".crates2.json")),
        );
        let project = dir.path().join("proj");
        write(
            &project.join("Cargo.lock"),
            "version = 4\n\n[[package]]\nname = \"serde\"\nversion = \"1.0.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n",
        );
        let lock = Site::new(
            Ecosystem::Cargo,
            SiteKind::Lockfile,
            PathShared::from(project.join("Cargo.lock")),
        );
        let p2s = package_to_sites(&[installed, lock]);
        let records: Vec<UnpackFullRecord> = package_to_sites_to_records(&p2s);
        assert_eq!(
            summary(&records),
            vec![
                ("ripgrep-14.1.0".to_string(), 1, 0),
                ("tool-1.0.0".to_string(), 2, 0),
            ]
        );
        let exists: Vec<bool> =
            records[1].artifacts.files.iter().map(|(_, e)| *e).collect();
        assert_eq!(exists, vec![true, false]);
        assert_eq!(count_without_artifacts(&p2s), vec![(Ecosystem::Cargo, 1)]);
    }

    #[test]
    fn test_vscode_artifacts_a() {
        let dir = tempdir().unwrap();
        let ext_dir = dir.path().join("extensions");
        let ext = ext_dir.join("pub.ext-1.0.0");
        write(
            &ext.join("package.json"),
            r#"{"publisher": "Pub", "name": "ext", "version": "1.0.0"}"#,
        );
        write(&ext.join("out/main.js"), "");
        write(
            &ext.join("node_modules/dep/package.json"),
            &pj("dep", "0.1.0"),
        );
        let site = Site::new(
            Ecosystem::VsCode,
            SiteKind::Installed,
            PathShared::from(ext_dir),
        );
        let p2s = package_to_sites(&[site]);
        let records: Vec<UnpackFullRecord> = package_to_sites_to_records(&p2s);
        // the bundled node_modules is an npm site of its own
        assert_eq!(summary(&records), vec![("Pub.ext-1.0.0".to_string(), 2, 1)]);
        assert_eq!(records[0].artifacts.dirs, vec![ext]);
    }

    #[test]
    fn test_unpack_report_count_rows_a() {
        let dir = tempdir().unwrap();
        let nm = dir.path().join("node_modules");
        write(&nm.join("a/package.json"), &pj("a", "1.0.0"));
        let site = Site::new(
            Ecosystem::Npm,
            SiteKind::Installed,
            PathShared::from(nm.clone()),
        );
        let p2s = package_to_sites(&[site]);
        let report = UnpackReport::from_package_to_sites(true, &p2s);
        let UnpackBody::Count(r) = &report.body else {
            panic!("expected count report");
        };
        assert_eq!(
            r.records[0].to_rows(&RowableContext::Delimited),
            vec![vec![
                "npm".to_string(),
                "a-1.0.0".to_string(),
                nm.display().to_string(),
                "1".to_string(),
                "1".to_string(),
            ]]
        );
    }

    //--------------------------------------------------------------------------
    // purge

    fn npm_site(nm: &Path) -> Site {
        Site::new(
            Ecosystem::Npm,
            SiteKind::Installed,
            PathShared::from(nm.to_path_buf()),
        )
    }

    fn pkg(name: &str) -> Package {
        Package::new(
            Ecosystem::Npm,
            name,
            crate::version_spec::VersionSpec::new("1.0.0"),
            None,
        )
    }

    #[test]
    fn test_purge_records_a() {
        let dir = tempdir().unwrap();
        let shared = dir.path().join("cache/shared");
        write(&shared.join("a.txt"), "");
        write(&shared.join("sub/b.txt"), "");
        let kept = dir.path().join("src/dev");
        write(&kept.join("main.js"), "");
        let loose = dir.path().join("bin/tool");
        write(&loose, "");
        let site_a = npm_site(&dir.path().join("a"));
        let site_b = npm_site(&dir.path().join("b"));
        let records = vec![
            // a shared cache directory listed from two sites, with a nested dir listed too
            (
                pkg("shared"),
                site_a.clone(),
                Artifacts::from_dirs(vec![shared.clone(), shared.join("sub")], &[]),
            ),
            (
                pkg("shared"),
                site_b.clone(),
                Artifacts::from_dirs(vec![shared.clone()], &[]),
            ),
            // kept: never removed
            (
                pkg("dev"),
                site_a.clone(),
                Artifacts::from_dirs(vec![kept.clone()], &[]).kept("source"),
            ),
            // a file that exists, one already gone, and one recorded as missing
            (
                pkg("tool"),
                site_a.clone(),
                Artifacts {
                    files: vec![
                        (loose.clone(), true),
                        (dir.path().join("bin/gone"), true),
                        (dir.path().join("bin/missing"), false),
                    ],
                    dirs: Vec::new(),
                    keep: None,
                },
            ),
        ];
        let results = purge_records(&records, FlagLog(false));
        assert_eq!(
            results,
            vec![
                // sub/b.txt is listed through both directories
                PurgeResult::Removed { files: 3, dirs: 2 },
                PurgeResult::Removed { files: 2, dirs: 1 },
                PurgeResult::Skipped("source"),
                PurgeResult::Removed { files: 2, dirs: 0 },
            ]
        );
        assert!(!shared.exists());
        assert!(!loose.exists());
        assert!(kept.join("main.js").exists());
    }

    #[cfg(unix)]
    #[test]
    fn test_purge_records_symlink_a() {
        // a symlink inside a package directory is removed, not followed
        let dir = tempdir().unwrap();
        let outside = dir.path().join("mine");
        write(&outside.join("keep.txt"), "");
        let pkg_dir = dir.path().join("node_modules/a");
        write(&pkg_dir.join("index.js"), "");
        std::os::unix::fs::symlink(&outside, pkg_dir.join("link")).unwrap();
        let records = vec![(
            pkg("a"),
            npm_site(&dir.path().join("node_modules")),
            Artifacts::from_dirs(vec![pkg_dir.clone()], &[]),
        )];
        // the link is listed as a file, not walked
        assert_eq!(records[0].2.files.len(), 2);
        let results = purge_records(&records, FlagLog(false));
        assert!(matches!(results[0], PurgeResult::Removed { .. }));
        assert!(!pkg_dir.exists());
        assert!(outside.join("keep.txt").exists());
    }

    #[cfg(unix)]
    #[test]
    fn test_purge_records_read_only_a() {
        use std::os::unix::fs::PermissionsExt;
        // a read-only tree, as Go's module cache is written
        let dir = tempdir().unwrap();
        let m = dir.path().join("mod/example.com/m@v1.0.0");
        write(&m.join("sub/x.go"), "");
        for d in [m.join("sub"), m.clone()] {
            fs::set_permissions(&d, fs::Permissions::from_mode(0o555)).unwrap();
        }
        let records = vec![(
            pkg("m"),
            npm_site(dir.path()),
            Artifacts::from_dirs(vec![m.clone()], &[]),
        )];
        let results = purge_records(&records, FlagLog(false));
        assert_eq!(results[0], PurgeResult::Removed { files: 1, dirs: 1 });
        assert!(!m.exists());
    }

    #[test]
    fn test_purge_records_failure_a() {
        let dir = tempdir().unwrap();
        // a directory that cannot be removed. Unix: a path below a file (not a directory, while
        // Windows reports it not found, which counts as removed). Windows: a directory holding a
        // file open without delete sharing.
        #[cfg(unix)]
        let target = {
            let file = dir.path().join("f");
            write(&file, "");
            file.join("x")
        };
        #[cfg(windows)]
        let (target, _held) = {
            use std::os::windows::fs::OpenOptionsExt;
            let d = dir.path().join("busy");
            write(&d.join("open.txt"), "");
            let held = fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(d.join("open.txt"))
                .unwrap();
            (d, held)
        };
        let records = vec![(
            pkg("x"),
            npm_site(dir.path()),
            Artifacts {
                files: Vec::new(),
                dirs: vec![target.clone()],
                keep: None,
            },
        )];
        let results = purge_records(&records, FlagLog(false));
        match &results[0] {
            PurgeResult::Failed(errors) => assert_eq!(errors[0].0, target),
            r => panic!("not failed: {r:?}"),
        }
    }
}
