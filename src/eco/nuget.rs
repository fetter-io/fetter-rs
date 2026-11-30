//! NuGet (.NET) scanner.
//!
//! Origins are (1) project directories (with an MSBuild project file: `*.csproj`, `*.fsproj`, `*.vbproj`, `*.sqlproj`, `*.vcxproj`, or any other `*.*proj`) that were restored or have a lockfile, (2) legacy project directories with a `packages.config`, and (3) installed applications: a directory with `*.deps.json` files (published apps, `dotnet tool` installs, the .NET SDK's own tools) that is not a project.
//!
//! Sites follow the "installed where it exists, else lockfile" rule:
//! - `obj/project.assets.json` (`SiteKind::Installed`), written by `dotnet restore`: the packages resolved into the global packages folder;
//! - each `*.deps.json` of an installed application (`SiteKind::Installed`): the packages it was built with and runs;
//! - for `packages.config` projects, the solution's `packages` folder (`SiteKind::Installed`), found in the project directory or one of its ancestors, whose `<Id>.<Version>` directories are the installed packages;
//! - `packages.lock.json` and `packages.config` (`SiteKind::Lockfile`).
//!
//! Package ids keep the case they are written in (OSV and nuget.org compare them case-insensitively). Versions follow NuGet: one to four numbers (`1.0` is `1.0.0.0`), an optional pre-release compared case-insensitively, and build metadata that is ignored. A version range uses interval notation (`[1.0,2.0)`, `(,1.0]`, `[1.2.3]`); a bare version is a minimum (`1.0` is `>= 1.0`), as in a `PackageReference`.
//!
//! Not read: a redirected intermediate directory (`BaseIntermediateOutputPath`, the .NET 8 `artifacts` layout), MSBuild `build/*.targets` of packages (code that runs during builds), and floating versions (`1.*`).

use std::cmp::Ordering;
use std::collections::HashSet;
use std::env;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::sync::OnceLock;

use serde_json::Value as JsonValue;

use crate::eco::Artifacts;
use crate::eco::Detect;
use crate::eco::DirItem;
use crate::eco::EcosystemScanner;
use crate::ecosystem::Ecosystem;
use crate::origin_site::Origin;
use crate::origin_site::Site;
use crate::origin_site::SiteKind;
use crate::package::Package;
use crate::path_shared::PathShared;
use crate::util::path_home;
use crate::util::path_normalize;
use crate::util::FlagLog;
use crate::util::ResultDynError;
use crate::util::ScanConfig;
use crate::version_spec::VersionSpec;

const OBJ: &str = "obj";
const BIN: &str = "bin";
const PROJECT_ASSETS: &str = "project.assets.json";
const PACKAGES_LOCK: &str = "packages.lock.json";
const PACKAGES_CONFIG: &str = "packages.config";
const PACKAGES_DIR: &str = "packages";
const DEPS_JSON_SUFFIX: &str = ".deps.json";
/// How many ancestors of a `packages.config` project are searched for the solution's `packages` folder.
const PACKAGES_DIR_DEPTH: usize = 4;

//------------------------------------------------------------------------------
// versions (NuGet.Versioning NuGetVersion)

/// A NuGet version: up to four numbers and a pre-release; build metadata is ignored.
#[derive(Debug, Clone)]
pub(crate) struct NuGetVersion {
    nums: [u64; 4],
    pre: Vec<String>,
}

impl NuGetVersion {
    pub(crate) fn parse(v: &str) -> Option<Self> {
        let v = v.trim();
        let v = v.split_once('+').map_or(v, |(a, _)| a);
        let (release, pre) = match v.split_once('-') {
            Some((r, p)) => (r, Some(p)),
            None => (v, None),
        };
        let parts: Vec<&str> = release.split('.').collect();
        if parts.is_empty() || parts.len() > 4 {
            return None;
        }
        let mut nums = [0u64; 4];
        for (i, p) in parts.iter().enumerate() {
            if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            nums[i] = p.parse().ok()?;
        }
        let pre = match pre {
            Some(p) => {
                let ids: Vec<String> = p.split('.').map(str::to_string).collect();
                if ids.iter().any(|i| {
                    i.is_empty()
                        || !i.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                }) {
                    return None;
                }
                ids
            }
            None => Vec::new(),
        };
        Some(NuGetVersion { nums, pre })
    }
}

/// Compare pre-release identifiers: numeric ones numerically and below alphanumeric ones, which compare case-insensitively.
fn cmp_pre_id(a: &str, b: &str) -> Ordering {
    let num = |s: &str| {
        s.bytes()
            .all(|c| c.is_ascii_digit())
            .then(|| s.parse::<u64>().ok())
            .flatten()
    };
    match (num(a), num(b)) {
        (Some(x), Some(y)) => x.cmp(&y),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase()),
    }
}

impl Ord for NuGetVersion {
    fn cmp(&self, other: &Self) -> Ordering {
        self.nums.cmp(&other.nums).then_with(|| {
            match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => {
                    for (a, b) in self.pre.iter().zip(&other.pre) {
                        let o = cmp_pre_id(a, b);
                        if o != Ordering::Equal {
                            return o;
                        }
                    }
                    self.pre.len().cmp(&other.pre.len())
                }
            }
        })
    }
}
impl PartialOrd for NuGetVersion {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl PartialEq for NuGetVersion {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl Eq for NuGetVersion {}

//------------------------------------------------------------------------------
// ranges (NuGet.Versioning VersionRange)

/// A NuGet version range: interval notation, or a bare version as a minimum.
#[derive(Debug, Clone)]
pub(crate) struct NuGetRange {
    /// The lower bound and whether it is inclusive.
    min: Option<(NuGetVersion, bool)>,
    /// The upper bound and whether it is inclusive.
    max: Option<(NuGetVersion, bool)>,
    /// The version as written, if the range is exactly one version (`[1.2.3]`).
    exact: Option<String>,
}

impl NuGetRange {
    pub(crate) fn parse(s: &str) -> Result<Self, String> {
        let t: String = s.chars().filter(|c| !c.is_whitespace()).collect();
        let err = || format!("Invalid NuGet version range {s:?}");
        let version = |v: &str| NuGetVersion::parse(v).ok_or_else(err);
        // `*` is any version (fetter's convention in every ecosystem); floating versions (`1.*`) are not supported
        if t == "*" {
            return Ok(NuGetRange {
                min: None,
                max: None,
                exact: None,
            });
        }
        if t.is_empty() || t.contains('*') {
            return Err(err());
        }
        let first = t.chars().next().ok_or_else(err)?;
        if first != '[' && first != '(' {
            let v = version(&t)?;
            return Ok(NuGetRange {
                min: Some((v, true)),
                max: None,
                exact: None,
            });
        }
        let last = t.chars().last().ok_or_else(err)?;
        if t.len() < 2 || (last != ']' && last != ')') {
            return Err(err());
        }
        let inner = &t[1..t.len() - 1];
        let (lo_inc, hi_inc) = (first == '[', last == ']');
        match inner.split_once(',') {
            None => {
                // `[1.2.3]`: exactly one version
                if !(lo_inc && hi_inc) {
                    return Err(err());
                }
                let v = version(inner)?;
                Ok(NuGetRange {
                    min: Some((v.clone(), true)),
                    max: Some((v, true)),
                    exact: Some(inner.to_string()),
                })
            }
            Some((lo, hi)) => {
                if hi.contains(',') || (lo.is_empty() && hi.is_empty()) {
                    return Err(err());
                }
                let min = if lo.is_empty() {
                    None
                } else {
                    Some((version(lo)?, lo_inc))
                };
                let max = if hi.is_empty() {
                    None
                } else {
                    Some((version(hi)?, hi_inc))
                };
                if let (Some((a, _)), Some((b, _))) = (&min, &max) {
                    if a > b {
                        return Err(err());
                    }
                }
                Ok(NuGetRange {
                    min,
                    max,
                    exact: None,
                })
            }
        }
    }

    pub(crate) fn matches(&self, version: &str) -> bool {
        let Some(v) = NuGetVersion::parse(version) else {
            return false;
        };
        let above = match &self.min {
            Some((m, true)) => v >= *m,
            Some((m, false)) => v > *m,
            None => true,
        };
        let below = match &self.max {
            Some((m, true)) => v <= *m,
            Some((m, false)) => v < *m,
            None => true,
        };
        above && below
    }

    /// The version, if this range is exactly one version (`[1.2.3]`).
    pub(crate) fn exact(&self) -> Option<&str> {
        self.exact.as_deref()
    }
}

//------------------------------------------------------------------------------
// files

fn package(name: &str, version: &str) -> Package {
    Package::new(Ecosystem::NuGet, name, VersionSpec::new(version), None)
}

/// The package libraries of a `project.assets.json` or `*.deps.json`: keys `Id/Version` of entries with `"type": "package"` (projects and references are the application's own code), with each library's `path` (`id/version`, lowercased) in the packages folder.
fn libraries(content: &str) -> Vec<(Package, Option<String>)> {
    let Ok(v) = serde_json::from_str::<JsonValue>(content) else {
        return Vec::new();
    };
    let Some(libs) = v.get("libraries").and_then(JsonValue::as_object) else {
        return Vec::new();
    };
    libs.iter()
        .filter(|(_, e)| e.get("type").and_then(JsonValue::as_str) == Some("package"))
        .filter_map(|(k, e)| {
            let (name, version) = k.split_once('/')?;
            let path = e
                .get("path")
                .and_then(JsonValue::as_str)
                .map(str::to_string);
            Some((package(name, version), path))
        })
        .collect()
}

/// The packages of a `packages.lock.json`, for every target framework; project references are excluded.
fn packages_from_lock(content: &str) -> Vec<Package> {
    let Ok(v) = serde_json::from_str::<JsonValue>(content) else {
        return Vec::new();
    };
    let Some(frameworks) = v.get("dependencies").and_then(JsonValue::as_object) else {
        return Vec::new();
    };
    frameworks
        .values()
        .filter_map(JsonValue::as_object)
        .flatten()
        .filter(|(_, e)| e.get("type").and_then(JsonValue::as_str) != Some("Project"))
        .filter_map(|(name, e)| {
            let version = e.get("resolved").and_then(JsonValue::as_str)?;
            Some(package(name, version))
        })
        .collect()
}

/// The value of an XML attribute in an element's text (`id="x"`, or single-quoted).
fn xml_attr<'a>(element: &'a str, name: &str) -> Option<&'a str> {
    let mut rest = element;
    while let Some(i) = rest.find(name) {
        let before_ok = i == 0 || rest.as_bytes()[i - 1].is_ascii_whitespace();
        let after = rest[i + name.len()..].trim_start();
        if before_ok {
            if let Some(after_eq) = after.strip_prefix('=') {
                let after_eq = after_eq.trim_start();
                let quote = after_eq.chars().next()?;
                if quote == '"' || quote == '\'' {
                    let body = &after_eq[1..];
                    return body.find(quote).map(|j| &body[..j]);
                }
            }
        }
        rest = &rest[i + name.len()..];
    }
    None
}

/// The `<package id="…" version="…"/>` entries of a `packages.config`; comments are skipped.
fn packages_from_config(content: &str) -> Vec<Package> {
    let mut text = String::with_capacity(content.len());
    let mut rest = content;
    while let Some(i) = rest.find("<!--") {
        text.push_str(&rest[..i]);
        rest = rest[i..].find("-->").map_or("", |j| &rest[i + j + 3..]);
    }
    text.push_str(rest);
    text.split('<')
        .filter(|e| e.starts_with("package") && e[7..].starts_with(char::is_whitespace))
        .filter_map(|e| {
            let element = e.split('>').next()?;
            Some(package(
                xml_attr(element, "id")?,
                xml_attr(element, "version")?,
            ))
        })
        .collect()
}

/// Split a legacy packages folder entry `<Id>.<Version>` at the first `.` whose remainder is a NuGet version.
fn split_id_version(name: &str) -> Option<(&str, &str)> {
    name.match_indices('.').find_map(|(i, _)| {
        let (id, v) = (&name[..i], &name[i + 1..]);
        (!id.is_empty() && v.starts_with(|c: char| c.is_ascii_digit()))
            .then(|| NuGetVersion::parse(v).map(|_| (id, v)))
            .flatten()
    })
}

/// The packages of a legacy `packages` folder: each `<Id>.<Version>` directory that holds a `.nupkg`.
fn packages_from_folder(dir: &Path) -> Vec<(Package, PathBuf)> {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| {
            let path = e.path();
            let name = e.file_name().to_str()?.to_string();
            let has_nupkg = fs::read_dir(&path)
                .into_iter()
                .flatten()
                .flatten()
                .any(|f| f.path().extension().is_some_and(|x| x == "nupkg"));
            if !has_nupkg {
                return None;
            }
            let (id, version) = split_id_version(&name)?;
            Some((package(id, version), path))
        })
        .collect()
}

//------------------------------------------------------------------------------
// origins

/// The global packages folder (`$NUGET_PACKAGES`, default `~/.nuget/packages`).
fn global_packages() -> Option<&'static Path> {
    static DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    DIR.get_or_init(|| match env::var_os("NUGET_PACKAGES") {
        Some(p) if !p.is_empty() => Some(PathBuf::from(p)),
        _ => path_home().map(|h| h.join(".nuget").join("packages")),
    })
    .as_deref()
}

/// NuGet's HTTP and plugin caches (`~/.local/share/NuGet`; Windows `%LOCALAPPDATA%\NuGet`).
fn local_cache() -> Option<PathBuf> {
    if env::consts::OS == "windows" {
        env::var_os("LOCALAPPDATA").map(|p| PathBuf::from(p).join("NuGet"))
    } else {
        path_home().map(|h| h.join(".local").join("share").join("NuGet"))
    }
}

/// True if `dir` is a global packages folder: the configured one, or a `.nuget` directory's `packages` (another user's, with `--all-users`).
fn is_global_packages(dir: &Path) -> bool {
    global_packages() == Some(dir)
        || (dir.file_name().is_some_and(|n| n == PACKAGES_DIR)
            && dir
                .parent()
                .and_then(Path::file_name)
                .is_some_and(|n| n == ".nuget"))
}

/// An MSBuild project file: an extension ending in `proj` (`csproj`, `fsproj`, `vbproj`, `sqlproj`, `vcxproj`, `proj`, …).
fn is_project_file(name: &str) -> bool {
    Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.ends_with("proj"))
}

fn is_deps_json(name: &str) -> bool {
    name.ends_with(DEPS_JSON_SUFFIX) && name.len() > DEPS_JSON_SUFFIX.len()
}

fn has_project_file(dir: &Path) -> bool {
    fs::read_dir(dir).into_iter().flatten().flatten().any(|e| {
        e.file_type().is_ok_and(|t| t.is_file())
            && e.file_name().to_str().is_some_and(is_project_file)
    })
}

fn deps_json_files(dir: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .filter(|e| e.file_name().to_str().is_some_and(is_deps_json))
        .map(|e| e.path())
        .collect();
    out.sort();
    out
}

/// The solution's legacy `packages` folder for a `packages.config` project: the nearest `packages` directory in the project directory or its ancestors that holds one of the project's packages (`<Id>.<Version>`). An unrelated `packages` directory is not taken, such as Windows' `%LOCALAPPDATA%\Packages` (store apps) on a case-insensitive filesystem.
fn packages_folder(project: &Path) -> Option<PathBuf> {
    let content = fs::read_to_string(project.join(PACKAGES_CONFIG)).ok()?;
    let entries: Vec<String> = packages_from_config(&content)
        .iter()
        .map(|p| format!("{}.{}", p.name, p.version))
        .collect();
    project
        .ancestors()
        .take(PACKAGES_DIR_DEPTH + 1)
        .map(|a| a.join(PACKAGES_DIR))
        .find(|p| {
            p.is_dir()
                && !is_global_packages(p)
                && entries.iter().any(|e| p.join(e).is_dir())
        })
}

/// True if `dir` is a project with something to read: a restore, a lockfile, or a `packages.config`.
fn is_project(dir: &Path) -> bool {
    dir.join(PACKAGES_CONFIG).is_file()
        || (has_project_file(dir)
            && (dir.join(OBJ).join(PROJECT_ASSETS).is_file()
                || dir.join(PACKAGES_LOCK).is_file()))
}

fn origin(dir: PathBuf) -> Origin {
    Origin::new(Ecosystem::NuGet, PathShared::from(dir))
}

fn site(kind: SiteKind, path: PathBuf) -> Site {
    Site::new(Ecosystem::NuGet, kind, PathShared::from(path))
}

//------------------------------------------------------------------------------
pub(crate) struct NuGetScanner;

impl EcosystemScanner for NuGetScanner {
    fn cache_dirs(&self) -> Vec<PathBuf> {
        global_packages()
            .map(Path::to_path_buf)
            .into_iter()
            .chain(local_cache())
            .collect()
    }

    fn detect(&self, dir: &Path, items: &[DirItem]) -> Detect {
        // extracted packages (with their own project and `.deps.json` files) are not projects or applications
        if is_global_packages(dir) {
            return Detect {
                prune: true,
                ..Default::default()
            };
        }
        let file = |f: fn(&str) -> bool| {
            items
                .iter()
                .any(|i| i.file_type.is_file() && i.file_name().is_some_and(f))
        };
        if file(is_project_file) || file(|n| n == PACKAGES_CONFIG) {
            // build output holds `.deps.json` files of the project itself
            return Detect {
                origins: if is_project(dir) {
                    vec![origin(dir.to_path_buf())]
                } else {
                    Vec::new()
                },
                prune: false,
                skip_children: vec![BIN, OBJ],
            };
        }
        if file(is_deps_json) {
            return Detect {
                origins: vec![origin(dir.to_path_buf())],
                ..Default::default()
            };
        }
        Detect::default()
    }

    /// Accept a project file, `packages.lock.json`, `packages.config`, `project.assets.json`, a `*.deps.json`, or a directory with any of these.
    fn accepts(&self, path: &Path) -> bool {
        let Ok(p) = path_normalize(path, false) else {
            return false;
        };
        if p.is_file() {
            return p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                is_project_file(n)
                    || is_deps_json(n)
                    || n == PACKAGES_LOCK
                    || n == PACKAGES_CONFIG
                    || n == PROJECT_ASSETS
            });
        }
        p.is_dir() && (is_project(&p) || !deps_json_files(&p).is_empty())
    }

    fn normalize_origin(&self, path: &Path) -> ResultDynError<Origin> {
        let p = path_normalize(path, true)?;
        let mut dir = if p.is_file() {
            p.parent()
                .ok_or("Cannot get parent directory")?
                .to_path_buf()
        } else {
            p.clone()
        };
        // `obj/project.assets.json` belongs to the project above `obj`
        if p.file_name().is_some_and(|n| n == PROJECT_ASSETS)
            && dir.file_name().is_some_and(|n| n == OBJ)
        {
            if let Some(parent) = dir.parent() {
                dir = parent.to_path_buf();
            }
        }
        if is_project(&dir) || !deps_json_files(&dir).is_empty() {
            Ok(origin(dir))
        } else {
            Err(format!(
                "No restored project, lockfile or .deps.json found in {dir:?}; run `dotnet restore`"
            )
            .into())
        }
    }

    fn origin_to_sites(
        &self,
        origin: &Origin,
        _config: &ScanConfig,
        _log: FlagLog,
    ) -> Vec<Site> {
        let dir = origin.as_path();
        let mut sites = Vec::new();
        let is_project_dir = has_project_file(dir) || dir.join(PACKAGES_CONFIG).is_file();
        if !is_project_dir {
            // an installed application
            return deps_json_files(dir)
                .into_iter()
                .map(|f| site(SiteKind::Installed, f))
                .collect();
        }
        let assets = dir.join(OBJ).join(PROJECT_ASSETS);
        if assets.is_file() {
            sites.push(site(SiteKind::Installed, assets));
        }
        let config = dir.join(PACKAGES_CONFIG);
        if config.is_file() {
            if let Some(folder) = packages_folder(dir) {
                sites.push(site(SiteKind::Installed, folder));
            }
        }
        let lock = dir.join(PACKAGES_LOCK);
        if lock.is_file() {
            sites.push(site(SiteKind::Lockfile, lock));
        }
        if config.is_file() {
            sites.push(site(SiteKind::Lockfile, config));
        }
        sites
    }

    fn site_to_packages(&self, site: &Site) -> Vec<Package> {
        let path = site.as_path();
        let packages: Vec<Package> = if path.is_dir() {
            packages_from_folder(path)
                .into_iter()
                .map(|(p, _)| p)
                .collect()
        } else {
            let Ok(content) = fs::read_to_string(path) else {
                return Vec::new();
            };
            match path.file_name().and_then(|n| n.to_str()) {
                Some(PACKAGES_LOCK) => packages_from_lock(&content),
                Some(PACKAGES_CONFIG) => packages_from_config(&content),
                _ => libraries(&content).into_iter().map(|(p, _)| p).collect(),
            }
        };
        let unique: HashSet<Package> = packages.into_iter().collect();
        unique.into_iter().collect()
    }

    /// For a restored project, each package's directory in the global packages folder (`packageFolders`); for a legacy `packages` folder, each package's directory there.
    fn site_to_artifacts(
        &self,
        site: &Site,
        wanted: &HashSet<&Package>,
    ) -> Vec<(Package, Artifacts)> {
        let path = site.as_path();
        let dirs: Vec<(Package, PathBuf)> = if path.is_dir() {
            packages_from_folder(path)
        } else if path.file_name().is_some_and(|n| n == PROJECT_ASSETS) {
            let Ok(content) = fs::read_to_string(path) else {
                return Vec::new();
            };
            let folders: Vec<PathBuf> = serde_json::from_str::<JsonValue>(&content)
                .ok()
                .and_then(|v| {
                    v.get("packageFolders")
                        .and_then(JsonValue::as_object)
                        .map(|o| o.keys().map(PathBuf::from).collect())
                })
                .unwrap_or_default();
            libraries(&content)
                .into_iter()
                .filter_map(|(p, rel)| {
                    let rel = rel?;
                    let dir =
                        folders.iter().map(|f| f.join(&rel)).find(|d| d.is_dir())?;
                    Some((p, dir))
                })
                .collect()
        } else {
            return Vec::new();
        };
        let mut seen = HashSet::new();
        dirs.into_iter()
            .filter(|(p, _)| wanted.contains(p) && seen.insert(p.clone()))
            .map(|(p, d)| (p, Artifacts::from_dirs(vec![d], &[])))
            .collect()
    }
}

//------------------------------------------------------------------------------
#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn tests_of(content: &str) -> Vec<JsonValue> {
        let v: JsonValue = serde_json::from_str(content).unwrap();
        v["tests"].as_array().unwrap().clone()
    }

    #[test]
    fn test_nuget_version_spec_a() {
        // vers-spec NuGet comparison vectors
        let tests = tests_of(include_str!(
            "../../tests/fixtures/vers-spec/nuget_version_cmp_test.json"
        ));
        let mut n = 0;
        for t in tests {
            let vs: Vec<&str> = t["input"]["versions"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap())
                .collect();
            let a = NuGetVersion::parse(vs[0]).unwrap();
            let b = NuGetVersion::parse(vs[1]).unwrap();
            match t["test_type"].as_str().unwrap() {
                "equality" => {
                    assert_eq!(a == b, t["expected_output"].as_bool().unwrap(), "{vs:?}")
                }
                "comparison" => {
                    // the expected output is the two versions sorted
                    let first = t["expected_output"][0].as_str().unwrap();
                    let lower = if a <= b { vs[0] } else { vs[1] };
                    assert!(lower.eq_ignore_ascii_case(first), "{vs:?}");
                }
                other => panic!("{other}"),
            }
            n += 1;
        }
        assert_eq!(n, 33);
    }

    #[test]
    fn test_nuget_version_parse_a() {
        assert!(NuGetVersion::parse("1").is_some());
        assert!(NuGetVersion::parse("1.2.3.4").is_some());
        assert!(NuGetVersion::parse("1.2.3.4.5").is_none());
        assert!(NuGetVersion::parse("1.x").is_none());
        assert!(NuGetVersion::parse("1.0-").is_none());
        assert!(NuGetVersion::parse("").is_none());
        assert!(!NuGetVersion::parse("1.0.0-rc.1").unwrap().pre.is_empty());
    }

    #[test]
    fn test_nuget_range_a() {
        let r = NuGetRange::parse("[1.0,2.0)").unwrap();
        assert!(r.matches("1.0"));
        assert!(r.matches("1.9.9"));
        assert!(!r.matches("2.0.0"));
        assert!(!r.matches("0.9"));
        assert_eq!(r.exact(), None);

        // a bare version is a minimum
        let r = NuGetRange::parse("6.0.1").unwrap();
        assert!(r.matches("6.0.1"));
        assert!(r.matches("13.0.1"));
        assert!(!r.matches("6.0.0"));

        let r = NuGetRange::parse("(,1.0]").unwrap();
        assert!(r.matches("0.1"));
        assert!(r.matches("1.0.0.0"));
        assert!(!r.matches("1.0.1"));
        let r = NuGetRange::parse("(1.0, )").unwrap();
        assert!(!r.matches("1.0"));
        assert!(r.matches("1.0.1"));

        let r = NuGetRange::parse("[13.0.1]").unwrap();
        assert_eq!(r.exact(), Some("13.0.1"));
        assert!(r.matches("13.0.1.0"));
        assert!(!r.matches("13.0.2"));

        for bad in ["", "1.*", "(1.0)", "[,]", "[2.0,1.0]", "[1.0,2.0", "foo"] {
            assert!(NuGetRange::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn test_nuget_range_from_native_spec_a() {
        // the upstream conversion of a native range contains the same versions as NuGet's own
        for t in tests_of(include_str!(
            "../../tests/fixtures/vers-spec/nuget_range_from_native_test.json"
        )) {
            let native = t["input"]["native_range"].as_str().unwrap();
            let v =
                crate::vers::Vers::parse(t["expected_output"].as_str().unwrap()).unwrap();
            let r = NuGetRange::parse(native).unwrap();
            for version in ["0.9", "1.0.0", "1.5", "2.0.0-rc.1", "2.0.0", "3.0"] {
                assert_eq!(
                    v.contains(version),
                    r.matches(version),
                    "{native} {version}"
                );
            }
        }
    }

    const ASSETS: &str = r#"{
  "version": 3,
  "targets": {"net8.0": {}},
  "libraries": {
    "Newtonsoft.Json/12.0.3": {"sha512": "x", "type": "package", "path": "newtonsoft.json/12.0.3", "files": []},
    "Serilog/3.1.1": {"sha512": "y", "type": "package", "path": "serilog/3.1.1"},
    "MyLib/1.0.0": {"type": "project", "path": "../MyLib/MyLib.csproj", "msbuildProject": "../MyLib/MyLib.csproj"}
  },
  "packageFolders": {"PACKAGES/": {}}
}"#;

    const LOCK: &str = r#"{
  "version": 1,
  "dependencies": {
    "net8.0": {
      "Newtonsoft.Json": {"type": "Direct", "requested": "[12.0.3, )", "resolved": "12.0.3", "contentHash": "x"},
      "Serilog": {"type": "Transitive", "resolved": "3.1.1", "contentHash": "y"},
      "MyLib": {"type": "Project"}
    },
    "net48": {
      "Newtonsoft.Json": {"type": "Direct", "requested": "[12.0.3, )", "resolved": "12.0.3", "contentHash": "x"}
    }
  }
}"#;

    const CONFIG: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<packages>
  <!-- <package id="Commented" version="1.0.0" /> -->
  <package id="Newtonsoft.Json" version="9.0.1" targetFramework="net48" />
  <package version='2.2.29' id='Microsoft.Net.Http' targetFramework="net45" developmentDependency="true"/>
</packages>
"#;

    fn names(packages: &[Package]) -> Vec<String> {
        let mut out: Vec<String> = packages.iter().map(|p| p.to_string()).collect();
        out.sort();
        out
    }

    #[test]
    fn test_parsers_a() {
        let libs: Vec<Package> = libraries(ASSETS).into_iter().map(|(p, _)| p).collect();
        assert_eq!(
            names(&libs),
            vec!["Newtonsoft.Json-12.0.3", "Serilog-3.1.1"]
        );
        let mut lock = packages_from_lock(LOCK);
        lock.sort();
        lock.dedup();
        assert_eq!(
            names(&lock),
            vec!["Newtonsoft.Json-12.0.3", "Serilog-3.1.1"]
        );
        assert_eq!(
            names(&packages_from_config(CONFIG)),
            vec!["Microsoft.Net.Http-2.2.29", "Newtonsoft.Json-9.0.1"]
        );
        assert!(libraries("not json").is_empty());
        assert!(packages_from_lock("{}").is_empty());
        assert!(packages_from_config("").is_empty());
        assert_eq!(xml_attr(r#"<package xid="a" id="b"/>"#, "id"), Some("b"));
    }

    #[test]
    fn test_is_project_file_a() {
        for n in [
            "App.csproj",
            "Lib.fsproj",
            "Sql.sqlproj",
            "Native.vcxproj",
            "build.proj",
        ] {
            assert!(is_project_file(n), "{n}");
        }
        for n in ["App.sln", "proj", "App.csproj.user", "projects.json"] {
            assert!(!is_project_file(n), "{n}");
        }
    }

    #[test]
    fn test_split_id_version_a() {
        assert_eq!(
            split_id_version("Microsoft.Net.Http.2.2.29"),
            Some(("Microsoft.Net.Http", "2.2.29"))
        );
        assert_eq!(
            split_id_version("Lib.3D.1.0.0-beta"),
            Some(("Lib.3D", "1.0.0-beta"))
        );
        assert_eq!(split_id_version("NoVersion"), None);
    }

    fn items_of(dir: &Path) -> Vec<DirItem> {
        fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| DirItem {
                path: e.path(),
                file_type: e.file_type().unwrap(),
            })
            .collect()
    }

    fn write(fp: &Path, content: &str) {
        fs::create_dir_all(fp.parent().unwrap()).unwrap();
        fs::write(fp, content).unwrap();
    }

    #[test]
    fn test_sdk_project_a() {
        let dir = tempdir().unwrap();
        let proj = dir.path().join("App");
        write(
            &proj.join("App.csproj"),
            "<Project Sdk=\"Microsoft.NET.Sdk\"/>",
        );
        let config = ScanConfig::new(false, false);

        // not restored and no lockfile: not an origin
        let d = NuGetScanner.detect(&proj, &items_of(&proj));
        assert!(d.origins.is_empty());
        assert_eq!(d.skip_children, vec![BIN, OBJ]);
        assert!(NuGetScanner.normalize_origin(&proj).is_err());

        // a lockfile only
        write(&proj.join(PACKAGES_LOCK), LOCK);
        let d = NuGetScanner.detect(&proj, &items_of(&proj));
        assert_eq!(d.origins.len(), 1);
        let o = &d.origins[0];
        let sites = NuGetScanner.origin_to_sites(o, &config, FlagLog(false));
        assert_eq!(sites.len(), 1);
        assert_eq!(sites[0].kind, SiteKind::Lockfile);

        // restored: the assets file is installed, and listed first
        let pkgs = dir.path().join("nuget-packages");
        // a JSON string of the folder (escaped, for Windows paths), with a trailing separator as NuGet writes it
        let folder = serde_json::to_string(&format!(
            "{}{}",
            pkgs.display(),
            std::path::MAIN_SEPARATOR
        ))
        .unwrap();
        let assets = ASSETS.replace("\"PACKAGES/\"", &folder);
        write(&proj.join(OBJ).join(PROJECT_ASSETS), &assets);
        write(
            &pkgs.join("newtonsoft.json/12.0.3/lib/Newtonsoft.Json.dll"),
            "",
        );
        // the project's own build output is skipped
        write(&proj.join("bin/Debug/net8.0/App.deps.json"), ASSETS);
        let sites = NuGetScanner.origin_to_sites(o, &config, FlagLog(false));
        assert_eq!(sites[0].kind, SiteKind::Installed);
        assert_eq!(sites[1].kind, SiteKind::Lockfile);
        assert_eq!(
            names(&NuGetScanner.site_to_packages(&sites[0])),
            vec!["Newtonsoft.Json-12.0.3", "Serilog-3.1.1"]
        );

        // artifacts are the package's directory in the global packages folder
        let packages = NuGetScanner.site_to_packages(&sites[0]);
        let nj = packages
            .iter()
            .find(|p| p.name == "Newtonsoft.Json")
            .unwrap();
        let arts = NuGetScanner.site_to_artifacts(&sites[0], &[nj].into_iter().collect());
        assert_eq!(arts.len(), 1);
        assert_eq!(arts[0].1.dirs, vec![pkgs.join("newtonsoft.json/12.0.3")]);

        // named by its assets file
        let o2 = NuGetScanner
            .normalize_origin(&proj.join(OBJ).join(PROJECT_ASSETS))
            .unwrap();
        assert_eq!(o2.as_path(), fs::canonicalize(&proj).unwrap());
        assert!(NuGetScanner.accepts(&proj.join("App.csproj")));
    }

    #[test]
    fn test_legacy_project_a() {
        let dir = tempdir().unwrap();
        let sln = dir.path().join("Solution");
        let proj = sln.join("Web");
        write(&proj.join("Web.csproj"), "<Project/>");
        write(&proj.join(PACKAGES_CONFIG), CONFIG);
        let config = ScanConfig::new(false, false);
        let o = origin(proj.clone());

        // not yet restored: only the lockfile; an unrelated `packages` directory above is not the solution's folder
        write(
            &dir.path()
                .join("packages/Microsoft.WindowsStore_8wekyb3d8bbwe/x"),
            "",
        );
        let sites = NuGetScanner.origin_to_sites(&o, &config, FlagLog(false));
        assert_eq!(sites.len(), 1);
        assert_eq!(sites[0].kind, SiteKind::Lockfile);
        assert_eq!(NuGetScanner.site_to_packages(&sites[0]).len(), 2);

        // restored into the solution's packages folder
        let folder = sln.join(PACKAGES_DIR);
        write(
            &folder.join("Newtonsoft.Json.9.0.1/Newtonsoft.Json.9.0.1.nupkg"),
            "",
        );
        write(&folder.join("repositories.config/x"), "");
        let sites = NuGetScanner.origin_to_sites(&o, &config, FlagLog(false));
        assert_eq!(sites[0], site(SiteKind::Installed, folder.clone()));
        let packages = NuGetScanner.site_to_packages(&sites[0]);
        assert_eq!(names(&packages), vec!["Newtonsoft.Json-9.0.1"]);
        let arts = NuGetScanner.site_to_artifacts(&sites[0], &packages.iter().collect());
        assert_eq!(arts[0].1.dirs, vec![folder.join("Newtonsoft.Json.9.0.1")]);
    }

    #[test]
    fn test_installed_app_a() {
        let dir = tempdir().unwrap();
        let app = dir
            .path()
            .join("tools/.store/dotnet-ef/8.0.0/tools/net8.0/any");
        write(&app.join("dotnet-ef.deps.json"), ASSETS);
        write(&app.join("dotnet-ef.dll"), "");
        let d = NuGetScanner.detect(&app, &items_of(&app));
        assert_eq!(d.origins.len(), 1);
        let sites = NuGetScanner.origin_to_sites(
            &d.origins[0],
            &ScanConfig::new(false, false),
            FlagLog(false),
        );
        assert_eq!(
            sites,
            vec![site(SiteKind::Installed, app.join("dotnet-ef.deps.json"))]
        );
        assert_eq!(NuGetScanner.site_to_packages(&sites[0]).len(), 2);
        assert!(NuGetScanner.accepts(&app));
    }

    #[test]
    fn test_global_packages_pruned_a() {
        // another user's global packages folder, whose packages include `.deps.json` and project files
        let dir = tempdir().unwrap();
        let gp = dir.path().join("other/.nuget/packages");
        write(&gp.join("x/1.0.0/x.deps.json"), ASSETS);
        let d = NuGetScanner.detect(&gp, &items_of(&gp));
        assert!(d.prune);
        let scanners: Vec<&dyn EcosystemScanner> = vec![&NuGetScanner];
        let found = crate::walk::discover(&scanners, false, &[dir.path().to_path_buf()]);
        assert!(found.is_empty());
    }
}
