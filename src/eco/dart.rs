//! Pub (Dart and Flutter) scanner. The module is not named `pub`, a Rust keyword.
//!
//! An origin is a package directory with a `pubspec.yaml` and either a resolution (`.dart_tool/package_config.json`, written by `dart pub get` or `flutter pub get`) or a `pubspec.lock`. Its sites follow the "installed where it exists, else lockfile" rule: `.dart_tool/package_config.json` (`SiteKind::Installed`) and `pubspec.lock` (`SiteKind::Lockfile`).
//!
//! The resolution names each package's root directory in the pub cache: `…/hosted/<host>/<name>-<version>/` for a hosted package, and `…/git/<repo>-<commit>/` for a git package, whose version is read from its own `pubspec.yaml`. Packages in other places (the package itself, path dependencies, the Flutter SDK's `flutter` and `sky_engine`) are not dependencies from a registry and are excluded, as are `path` and `sdk` entries of the lockfile. A package from a host other than pub.dev carries its host as provenance.
//!
//! Versions are SemVer 2.0. A version constraint is `any`, a version (exactly that version), `^1.2.3`, or comparisons (`>=1.0.0 <2.0.0`) that must all hold, as in pub_semver: `^` allows up to the next breaking version (the next minor version for `0.x`, else the next major), and `<v` excludes pre-releases of `v`.
//!
//! A package with a build hook (`hook/build.dart`) runs it when the depending application is built or run (reported by `inspect`).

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
use crate::eco::Hook;
use crate::ecosystem::Ecosystem;
use crate::origin_site::Origin;
use crate::origin_site::Site;
use crate::origin_site::SiteKind;
use crate::package::Package;
use crate::package_durl::DirectURL;
use crate::package_durl::VcsInfo;
use crate::path_shared::PathShared;
use crate::util::path_home;
use crate::util::path_normalize;
use crate::util::FlagLog;
use crate::util::ResultDynError;
use crate::util::ScanConfig;
use crate::version_spec::VersionSpec;

const PUBSPEC_YAML: &str = "pubspec.yaml";
const PUBSPEC_LOCK: &str = "pubspec.lock";
const DART_TOOL: &str = ".dart_tool";
const PACKAGE_CONFIG: &str = "package_config.json";
/// The default host of hosted packages.
const PUB_DEV: &str = "pub.dev";
const BUILD_HOOK: &str = "hook/build.dart";

//------------------------------------------------------------------------------
// version constraints (pub_semver VersionConstraint.parse)

#[derive(Debug, Clone, Copy, PartialEq)]
enum Op {
    Lt,
    Le,
    Gt,
    Ge,
}

/// A pub version constraint: comparisons that must all hold, or `any`.
#[derive(Debug, Clone)]
pub(crate) struct PubReq {
    bounds: Vec<(Op, semver::Version)>,
    exact: Option<semver::Version>,
}

/// pub_semver's `nextBreaking`: the next minor version for `0.x`, else the next major.
fn next_breaking(v: &semver::Version) -> semver::Version {
    if v.major == 0 {
        semver::Version::new(0, v.minor + 1, 0)
    } else {
        semver::Version::new(v.major + 1, 0, 0)
    }
}

impl PubReq {
    pub(crate) fn parse(s: &str) -> Result<Self, String> {
        let t = s.trim();
        let err = || format!("Invalid pub version constraint {s:?}");
        let version = |v: &str| semver::Version::parse(v.trim()).map_err(|_| err());
        // `*` is any version, fetter's convention in every ecosystem
        if t == "any" || t == "*" {
            return Ok(PubReq {
                bounds: Vec::new(),
                exact: None,
            });
        }
        if t.is_empty() {
            return Err(err());
        }
        if let Some(v) = t.strip_prefix('^') {
            let v = version(v)?;
            let hi = next_breaking(&v);
            return Ok(PubReq {
                bounds: vec![(Op::Ge, v), (Op::Lt, hi)],
                exact: None,
            });
        }
        if !t.starts_with(['<', '>', '=']) {
            let v = version(t)?;
            return Ok(PubReq {
                bounds: vec![(Op::Ge, v.clone()), (Op::Le, v.clone())],
                exact: Some(v),
            });
        }
        // comparisons, possibly separated by spaces or written together (`>=1.0.0<2.0.0`)
        let mut bounds = Vec::new();
        let mut rest = t;
        while !rest.is_empty() {
            let (op, after) = if let Some(r) = rest.strip_prefix(">=") {
                (Op::Ge, r)
            } else if let Some(r) = rest.strip_prefix("<=") {
                (Op::Le, r)
            } else if let Some(r) = rest.strip_prefix('>') {
                (Op::Gt, r)
            } else if let Some(r) = rest.strip_prefix('<') {
                (Op::Lt, r)
            } else {
                return Err(err());
            };
            let after = after.trim_start();
            let end = after
                .find(|c: char| c.is_whitespace() || c == '<' || c == '>')
                .unwrap_or(after.len());
            bounds.push((op, version(&after[..end])?));
            rest = after[end..].trim_start();
        }
        Ok(PubReq {
            bounds,
            exact: None,
        })
    }

    pub(crate) fn matches(&self, version: &str) -> bool {
        let Ok(v) = semver::Version::parse(version) else {
            return false;
        };
        self.bounds.iter().all(|(op, b)| match op {
            Op::Ge => v >= *b,
            Op::Gt => v > *b,
            Op::Le => v <= *b,
            // `<2.0.0` excludes pre-releases of 2.0.0 (unless the bound is itself a pre-release)
            Op::Lt => {
                v < *b
                    && !(b.pre.is_empty()
                        && !v.pre.is_empty()
                        && (v.major, v.minor, v.patch) == (b.major, b.minor, b.patch))
            }
        })
    }

    /// The version, if this constraint is exactly one version.
    pub(crate) fn exact(&self) -> Option<String> {
        self.exact.as_ref().map(ToString::to_string)
    }
}

//------------------------------------------------------------------------------
// resolutions and lockfiles

fn package(name: &str, version: &str, direct_url: Option<DirectURL>) -> Package {
    Package::new(Ecosystem::Pub, name, VersionSpec::new(version), direct_url)
}

/// A host's provenance: None for pub.dev.
fn host_url(host: &str) -> Option<DirectURL> {
    let h = host
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_end_matches('/');
    (h != PUB_DEV && h != "pub.dartlang.org").then(|| DirectURL {
        url: format!("https://{h}"),
        vcs_info: None,
    })
}

/// The path of a `file:` URI (as written in `package_config.json`), percent-decoded; None for other or relative URIs.
fn file_uri_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let mut bytes = Vec::with_capacity(rest.len());
    let b = rest.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(x) = u8::from_str_radix(&rest[i + 1..i + 3], 16) {
                bytes.push(x);
                i += 3;
                continue;
            }
        }
        bytes.push(b[i]);
        i += 1;
    }
    let s = String::from_utf8(bytes).ok()?;
    // `file:///C:/x` on Windows
    let s = match s.as_bytes() {
        [b'/', d, b':', ..] if d.is_ascii_alphabetic() => s[1..].to_string(),
        _ => s,
    };
    Some(PathBuf::from(s))
}

/// The `version` of a package's `pubspec.yaml`.
fn pubspec_version(dir: &Path) -> Option<String> {
    let content = fs::read_to_string(dir.join(PUBSPEC_YAML)).ok()?;
    let doc: JsonValue = serde_saphyr::from_str(&content).ok()?;
    match doc.get("version")? {
        JsonValue::String(s) => Some(s.clone()),
        JsonValue::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// A package from a resolved root directory in the pub cache: `hosted/<host>/<name>-<version>` or `git/<repo>-<commit>`; None for anything else.
fn root_package(name: &str, root: &Path) -> Option<Package> {
    let comps: Vec<&str> = root.iter().filter_map(|c| c.to_str()).collect();
    let n = comps.len();
    if n >= 3 && comps[n - 3] == "hosted" {
        let version = comps[n - 1].strip_prefix(name)?.strip_prefix('-')?;
        return Some(package(name, version, host_url(comps[n - 2])));
    }
    // a git checkout: `git/<repo>-<commit>`, possibly with a path within the repository
    let gi = comps.iter().rposition(|c| *c == "git")?;
    let checkout = comps.get(gi + 1)?;
    let (_, commit) = checkout.rsplit_once('-')?;
    if commit.len() != 40 || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let version = pubspec_version(root)?;
    Some(package(
        name,
        &version,
        Some(DirectURL {
            url: String::new(),
            vcs_info: Some(VcsInfo {
                commit_id: commit.to_string(),
                vcs: "git".to_string(),
                revision: None,
            }),
        }),
    ))
}

/// The resolved packages of a `package_config.json`, with their root directories.
fn packages_from_config(content: &str) -> Vec<(Package, PathBuf)> {
    let Ok(v) = serde_json::from_str::<JsonValue>(content) else {
        return Vec::new();
    };
    v.get("packages")
        .and_then(JsonValue::as_array)
        .into_iter()
        .flatten()
        .filter_map(|e| {
            let name = e.get("name")?.as_str()?;
            let root = file_uri_path(e.get("rootUri")?.as_str()?)?;
            Some((root_package(name, &root)?, root))
        })
        .collect()
}

/// The hosted and git packages of a `pubspec.lock`.
fn packages_from_lock(content: &str) -> Vec<Package> {
    let Ok(doc) = serde_saphyr::from_str::<JsonValue>(content) else {
        return Vec::new();
    };
    let Some(packages) = doc.get("packages").and_then(JsonValue::as_object) else {
        return Vec::new();
    };
    packages
        .iter()
        .filter_map(|(name, e)| {
            let version = e.get("version")?.as_str()?;
            let desc = e.get("description");
            let field = |k: &str| desc.and_then(|d| d.get(k)).and_then(JsonValue::as_str);
            let direct_url = match e.get("source")?.as_str()? {
                "hosted" => field("url").and_then(host_url),
                "git" => Some(DirectURL {
                    url: field("url").unwrap_or_default().to_string(),
                    vcs_info: field("resolved-ref").map(|c| VcsInfo {
                        commit_id: c.to_string(),
                        vcs: "git".to_string(),
                        revision: field("ref").map(str::to_string),
                    }),
                }),
                _ => return None,
            };
            let name = field("name").unwrap_or(name);
            Some(package(name, version, direct_url))
        })
        .collect()
}

//------------------------------------------------------------------------------
// origins

/// The pub cache (`$PUB_CACHE`, default `~/.pub-cache`; Windows `%LOCALAPPDATA%\Pub\Cache`).
fn pub_cache() -> Option<&'static Path> {
    static DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    DIR.get_or_init(|| match env::var_os("PUB_CACHE") {
        Some(p) if !p.is_empty() => Some(PathBuf::from(p)),
        _ if env::consts::OS == "windows" => env::var_os("LOCALAPPDATA")
            .map(|p| PathBuf::from(p).join("Pub").join("Cache")),
        _ => path_home().map(|h| h.join(".pub-cache")),
    })
    .as_deref()
}

/// True if `dir` is a pub cache: the configured one, or a `.pub-cache` with `hosted` or `git` (another user's, with `--all-users`).
fn is_pub_cache(dir: &Path, items: &[DirItem]) -> bool {
    pub_cache() == Some(dir)
        || (dir.file_name().is_some_and(|n| n == ".pub-cache")
            && items.iter().any(|i| {
                i.file_type.is_dir()
                    && matches!(i.file_name(), Some("hosted") | Some("git"))
            }))
}

fn config_path(dir: &Path) -> PathBuf {
    dir.join(DART_TOOL).join(PACKAGE_CONFIG)
}

fn is_project(dir: &Path) -> bool {
    dir.join(PUBSPEC_YAML).is_file()
        && (config_path(dir).is_file() || dir.join(PUBSPEC_LOCK).is_file())
}

fn origin(dir: PathBuf) -> Origin {
    Origin::new(Ecosystem::Pub, PathShared::from(dir))
}

//------------------------------------------------------------------------------
pub(crate) struct PubScanner;

impl EcosystemScanner for PubScanner {
    fn cache_dirs(&self) -> Vec<PathBuf> {
        pub_cache().map(Path::to_path_buf).into_iter().collect()
    }

    fn detect(&self, dir: &Path, items: &[DirItem]) -> Detect {
        if is_pub_cache(dir, items) {
            return Detect {
                prune: true,
                ..Default::default()
            };
        }
        if !items.iter().any(|i| i.file_name() == Some(PUBSPEC_YAML)) {
            return Detect::default();
        }
        Detect {
            origins: if is_project(dir) {
                vec![origin(dir.to_path_buf())]
            } else {
                Vec::new()
            },
            prune: false,
            // tool state and build output contain no packages of their own
            skip_children: vec![DART_TOOL, "build"],
        }
    }

    /// Accept a `pubspec.yaml`, `pubspec.lock` or `package_config.json`, or a package directory.
    fn accepts(&self, path: &Path) -> bool {
        let Ok(p) = path_normalize(path, false) else {
            return false;
        };
        if p.is_file() {
            return p.file_name().is_some_and(|n| {
                n == PUBSPEC_YAML || n == PUBSPEC_LOCK || n == PACKAGE_CONFIG
            });
        }
        p.is_dir() && is_project(&p)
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
        // `.dart_tool/package_config.json` belongs to the package above `.dart_tool`
        if dir.file_name().is_some_and(|n| n == DART_TOOL) {
            if let Some(parent) = dir.parent() {
                dir = parent.to_path_buf();
            }
        }
        if is_project(&dir) {
            Ok(origin(dir))
        } else {
            Err(format!(
                "No pubspec.lock or .dart_tool/package_config.json found in {dir:?}; run `dart pub get`"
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
        let site =
            |kind, p: PathBuf| Site::new(Ecosystem::Pub, kind, PathShared::from(p));
        let mut sites = Vec::new();
        let config = config_path(dir);
        if config.is_file() {
            sites.push(site(SiteKind::Installed, config));
        }
        let lock = dir.join(PUBSPEC_LOCK);
        if lock.is_file() {
            sites.push(site(SiteKind::Lockfile, lock));
        }
        sites
    }

    fn site_to_packages(&self, site: &Site) -> Vec<Package> {
        let Ok(content) = fs::read_to_string(site.as_path()) else {
            return Vec::new();
        };
        let packages: Vec<Package> = match site.kind {
            SiteKind::Installed => packages_from_config(&content)
                .into_iter()
                .map(|(p, _)| p)
                .collect(),
            _ => packages_from_lock(&content),
        };
        let unique: HashSet<Package> = packages.into_iter().collect();
        unique.into_iter().collect()
    }

    /// Resolved packages with a build hook (`hook/build.dart`), which runs when the application is built or run.
    fn site_to_hooks(&self, site: &Site) -> Vec<Hook> {
        if site.kind != SiteKind::Installed {
            return Vec::new();
        }
        let Ok(content) = fs::read_to_string(site.as_path()) else {
            return Vec::new();
        };
        let mut hooks: Vec<Hook> = packages_from_config(&content)
            .into_iter()
            .filter(|(_, root)| root.join(BUILD_HOOK).is_file())
            .map(|(p, root)| Hook {
                name: format!("{p} build-hook"),
                detail: root.join(BUILD_HOOK).display().to_string(),
            })
            .collect();
        hooks.sort();
        hooks.dedup();
        hooks
    }

    /// Each resolved package's root directory in the pub cache.
    fn site_to_artifacts(
        &self,
        site: &Site,
        wanted: &HashSet<&Package>,
    ) -> Vec<(Package, Artifacts)> {
        if site.kind != SiteKind::Installed {
            return Vec::new();
        }
        let Ok(content) = fs::read_to_string(site.as_path()) else {
            return Vec::new();
        };
        let mut seen = HashSet::new();
        packages_from_config(&content)
            .into_iter()
            .filter(|(p, root)| {
                wanted.contains(p) && root.is_dir() && seen.insert(p.clone())
            })
            .map(|(p, root)| (p, Artifacts::from_dirs(vec![root], &[])))
            .collect()
    }
}

//------------------------------------------------------------------------------
#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_pub_req_a() {
        let r = PubReq::parse("^1.2.3").unwrap();
        assert!(r.matches("1.2.3"));
        assert!(r.matches("1.9.0"));
        assert!(!r.matches("2.0.0"));
        assert!(!r.matches("1.2.2"));
        // for 0.x, up to the next minor version
        let r = PubReq::parse("^0.13.2").unwrap();
        assert!(r.matches("0.13.6"));
        assert!(!r.matches("0.14.0"));
        let r = PubReq::parse("^0.0.3").unwrap();
        assert!(r.matches("0.0.9"));
        assert!(!r.matches("0.1.0"));

        let r = PubReq::parse(">=1.0.0 <2.0.0").unwrap();
        assert!(r.matches("1.5.0"));
        assert!(!r.matches("2.0.0"));
        // `<2.0.0` excludes 2.0.0's pre-releases, but not 1.x pre-releases
        assert!(!r.matches("2.0.0-dev.1"));
        assert!(r.matches("1.5.0-beta"));
        assert!(PubReq::parse(">=1.0.0<2.0.0").unwrap().matches("1.0.0"));
        assert!(PubReq::parse("<2.0.0-dev.3")
            .unwrap()
            .matches("2.0.0-dev.2"));

        assert!(PubReq::parse("any").unwrap().matches("0.0.1"));
        let r = PubReq::parse("1.2.3").unwrap();
        assert_eq!(r.exact(), Some("1.2.3".to_string()));
        assert!(!r.matches("1.2.4"));
        assert_eq!(PubReq::parse("^1.2.3").unwrap().exact(), None);

        for bad in ["", "^", "~1.0.0", ">=x", "1.2", "=>1.0.0"] {
            assert!(PubReq::parse(bad).is_err(), "{bad}");
        }
    }

    const LOCK: &str = r#"# Generated by pub
# See https://dart.dev/tools/pub/glossary#lockfile
packages:
  async:
    dependency: transitive
    description:
      name: async
      sha256: "947bfcf187f74dbc5e146c9eb9c0f10c9f8b30743e341481c1e2ed3ecc18c20c"
      url: "https://pub.dev"
    source: hosted
    version: "2.11.0"
  http:
    dependency: "direct main"
    description:
      name: http
      sha256: "x"
      url: "https://pub.dev"
    source: hosted
    version: "0.13.2"
  private_pkg:
    dependency: "direct main"
    description:
      name: private_pkg
      sha256: "y"
      url: "https://dart.example.com"
    source: hosted
    version: "1.0.0"
  forked:
    dependency: "direct main"
    description:
      path: "."
      ref: main
      resolved-ref: "0123456789abcdef0123456789abcdef01234567"
      url: "https://github.com/o/forked.git"
    source: git
    version: "2.0.0"
  local_pkg:
    dependency: "direct main"
    description:
      path: "../local_pkg"
      relative: true
    source: path
    version: "0.1.0"
  flutter:
    dependency: "direct main"
    description: flutter
    source: sdk
    version: "0.0.0"
sdks:
  dart: ">=3.0.0 <4.0.0"
"#;

    fn names(packages: &[Package]) -> Vec<String> {
        let mut out: Vec<String> = packages.iter().map(|p| p.to_string()).collect();
        out.sort();
        out
    }

    #[test]
    fn test_packages_from_lock_a() {
        let packages = packages_from_lock(LOCK);
        assert_eq!(
            names(&packages),
            vec![
                "async-2.11.0",
                "forked-2.0.0",
                "http-0.13.2",
                "private_pkg-1.0.0"
            ]
        );
        let private = packages.iter().find(|p| p.name == "private_pkg").unwrap();
        assert_eq!(
            private.direct_url.as_ref().unwrap().url,
            "https://dart.example.com"
        );
        assert!(packages
            .iter()
            .find(|p| p.name == "http")
            .unwrap()
            .direct_url
            .is_none());
        let forked = packages.iter().find(|p| p.name == "forked").unwrap();
        let vcs = forked
            .direct_url
            .as_ref()
            .unwrap()
            .vcs_info
            .as_ref()
            .unwrap();
        assert_eq!(vcs.commit_id, "0123456789abcdef0123456789abcdef01234567");
        assert!(packages_from_lock("not: [yaml").is_empty());
    }

    #[test]
    fn test_file_uri_path_a() {
        assert_eq!(
            file_uri_path("file:///home/me/.pub-cache/hosted/pub.dev/http-1.2.0"),
            Some(PathBuf::from(
                "/home/me/.pub-cache/hosted/pub.dev/http-1.2.0"
            ))
        );
        assert_eq!(
            file_uri_path("file:///home/me/my%20app"),
            Some(PathBuf::from("/home/me/my app"))
        );
        assert_eq!(
            file_uri_path("file:///C:/Users/me/x"),
            Some(PathBuf::from("C:/Users/me/x"))
        );
        assert_eq!(file_uri_path("../"), None);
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

    /// A `file:` URI as pub writes it: forward slashes, and `file:///C:/…` for a Windows drive.
    fn uri(p: &Path) -> String {
        let s = p.display().to_string().replace('\\', "/");
        if s.starts_with('/') {
            format!("file://{s}")
        } else {
            format!("file:///{s}")
        }
    }

    #[test]
    fn test_project_a() {
        let dir = tempdir().unwrap();
        let app = dir.path().join("app");
        let cache = dir.path().join("cache");
        write(&app.join(PUBSPEC_YAML), "name: app\n");
        let config = ScanConfig::new(false, false);

        // a pubspec alone is not an origin
        let d = PubScanner.detect(&app, &items_of(&app));
        assert!(d.origins.is_empty());
        assert_eq!(d.skip_children, vec![DART_TOOL, "build"]);

        write(&app.join(PUBSPEC_LOCK), LOCK);
        let d = PubScanner.detect(&app, &items_of(&app));
        assert_eq!(d.origins.len(), 1);
        let o = &d.origins[0];
        let sites = PubScanner.origin_to_sites(o, &config, FlagLog(false));
        assert_eq!(sites.len(), 1);
        assert_eq!(sites[0].kind, SiteKind::Lockfile);

        // resolved: hosted packages (one with a build hook), a git package, the app itself, and the Flutter SDK
        let http = cache.join("hosted/pub.dev/http-0.13.2");
        let ffi = cache.join("hosted/pub.dev/native_toolchain-0.1.0");
        let private = cache.join("hosted/dart.example.com%47443/private_pkg-1.0.0");
        let git =
            cache.join("git/forked-0123456789abcdef0123456789abcdef01234567/pkgs/forked");
        write(&http.join("lib/http.dart"), "");
        write(&ffi.join(BUILD_HOOK), "void main() {}");
        write(&private.join("lib/p.dart"), "");
        write(&git.join(PUBSPEC_YAML), "name: forked\nversion: 2.0.1\n");
        let pc = format!(
            r#"{{"configVersion": 2, "packages": [
  {{"name": "http", "rootUri": "{}", "packageUri": "lib/", "languageVersion": "2.12"}},
  {{"name": "native_toolchain", "rootUri": "{}", "packageUri": "lib/"}},
  {{"name": "private_pkg", "rootUri": "{}", "packageUri": "lib/"}},
  {{"name": "forked", "rootUri": "{}", "packageUri": "lib/"}},
  {{"name": "flutter", "rootUri": "file:///opt/flutter/packages/flutter", "packageUri": "lib/"}},
  {{"name": "app", "rootUri": "../", "packageUri": "lib/"}}
]}}"#,
            uri(&http),
            uri(&ffi),
            uri(&private),
            uri(&git)
        );
        write(&config_path(&app), &pc);
        let sites = PubScanner.origin_to_sites(o, &config, FlagLog(false));
        assert_eq!(sites.len(), 2);
        assert_eq!(sites[0].kind, SiteKind::Installed);
        let packages = PubScanner.site_to_packages(&sites[0]);
        assert_eq!(
            names(&packages),
            vec![
                "forked-2.0.1",
                "http-0.13.2",
                "native_toolchain-0.1.0",
                "private_pkg-1.0.0"
            ]
        );
        let private_pkg = packages.iter().find(|p| p.name == "private_pkg").unwrap();
        assert!(private_pkg.direct_url.is_some());

        let hooks = PubScanner.site_to_hooks(&sites[0]);
        assert_eq!(hooks.len(), 1);
        assert_eq!(hooks[0].name, "native_toolchain-0.1.0 build-hook");
        assert!(PubScanner.site_to_hooks(&sites[1]).is_empty());

        let h = packages.iter().find(|p| p.name == "http").unwrap();
        let arts = PubScanner.site_to_artifacts(&sites[0], &[h].into_iter().collect());
        assert_eq!(arts[0].1.dirs, vec![http.clone()]);

        // named by its resolution
        let o2 = PubScanner.normalize_origin(&config_path(&app)).unwrap();
        assert_eq!(o2.as_path(), fs::canonicalize(&app).unwrap());
    }

    #[test]
    fn test_pub_cache_pruned_a() {
        // another user's pub cache: hosted packages have pubspecs and some ship lockfiles
        let dir = tempdir().unwrap();
        let pkg = dir
            .path()
            .join("other/.pub-cache/hosted/pub.dev/http-1.2.0");
        write(&pkg.join(PUBSPEC_YAML), "name: http\n");
        write(&pkg.join(PUBSPEC_LOCK), LOCK);
        let cache = dir.path().join("other/.pub-cache");
        assert!(PubScanner.detect(&cache, &items_of(&cache)).prune);
        let scanners: Vec<&dyn EcosystemScanner> = vec![&PubScanner];
        let found = crate::walk::discover(&scanners, false, &[dir.path().to_path_buf()]);
        assert!(found.is_empty());
    }
}
