//! Hex (Elixir and Erlang) scanner.
//!
//! An origin is a Mix project (a directory with `mix.exs` and either `mix.lock` or a `deps` directory) or a rebar3 project (`rebar.config` and either `rebar.lock` or `_build/default/lib`). Umbrella applications (`apps/*/mix.exs`) share their root's lockfile and dependencies and are not origins of their own. Sites follow the "installed where it exists, else lockfile" rule: the fetched dependencies (Mix `deps`, rebar3 `_build/default/lib`; `SiteKind::Installed`), and the lockfile (`SiteKind::Lockfile`).
//!
//! A fetched Hex package has a `hex_metadata.config` (Erlang terms) with its name and version. A fetched git dependency has none; it is named by its directory and versioned by the commit the lockfile records (a SHA, which OSV cannot match, so it is not audited). Lockfiles are read without an Elixir or Erlang parser: `mix.lock` has one entry per line (`"app": {:hex, :name, "version", …, "repo", …}` or `{:git, url, commit, opts}`), and `rebar.lock` entries are `{<<"app">>,{pkg,<<"name">>,<<"version">>},level}` or `{<<"app">>,{git,url,{ref,commit}},level}`. A package from a private organization (repository `hexpm:org`) carries the organization as provenance.
//!
//! Versions are SemVer 2.0. A requirement follows Elixir's `Version` requirements: comparisons (`==`, `!=`, `>`, `>=`, `<`, `<=`, and a bare version for `==`) joined by `and` and `or`, and `~>`, which allows changes to the last given part (`~> 2.1` is `>= 2.1.0 and < 3.0.0`, `~> 2.1.3` is `>= 2.1.3 and < 2.2.0`) and excludes pre-releases of its upper bound.
//!
//! Not read: a custom `deps_path`, and code that runs at compile time (Mix compilers, rebar3 hooks), which is too common to be a signal.

use std::collections::HashMap;
use std::collections::HashSet;
use std::env;
use std::fs;
use std::path::Path;
use std::path::PathBuf;

use crate::eco::Artifacts;
use crate::eco::Detect;
use crate::eco::DirItem;
use crate::eco::EcosystemScanner;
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

const MIX_EXS: &str = "mix.exs";
const MIX_LOCK: &str = "mix.lock";
const MIX_DEPS: &str = "deps";
const REBAR_CONFIG: &str = "rebar.config";
const REBAR_LOCK: &str = "rebar.lock";
const BUILD: &str = "_build";
const REBAR_LIB: &str = "_build/default/lib";
const HEX_METADATA: &str = "hex_metadata.config";
/// The public Hex repository.
const HEXPM: &str = "hexpm";

//------------------------------------------------------------------------------
// requirements (Elixir Version.Requirement)

#[derive(Debug, Clone, Copy, PartialEq)]
enum Op {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    /// `<` that also excludes pre-releases of its version (the upper bound of `~>`).
    LtNoPre,
}

/// An Elixir version requirement: alternatives (`or`) of clauses that must all hold (`and`).
#[derive(Debug, Clone)]
pub(crate) struct HexReq(Vec<Vec<(Op, semver::Version)>>);

/// A version of a requirement: SemVer, or (for `~>` only) `MAJOR.MINOR`, which is returned with a flag.
fn req_version(s: &str, allow_short: bool) -> Option<(semver::Version, bool)> {
    if let Ok(v) = semver::Version::parse(s) {
        return Some((v, false));
    }
    if !allow_short {
        return None;
    }
    let (major, minor) = s.split_once('.')?;
    let num = |x: &str| {
        (!x.is_empty() && x.bytes().all(|b| b.is_ascii_digit()))
            .then(|| x.parse::<u64>().ok())
            .flatten()
    };
    Some((semver::Version::new(num(major)?, num(minor)?, 0), true))
}

impl HexReq {
    pub(crate) fn parse(s: &str) -> Result<Self, String> {
        let err = || format!("Invalid Hex version requirement {s:?}");
        // `*` is any version, fetter's convention in every ecosystem
        if s.trim() == "*" {
            return Ok(HexReq(vec![Vec::new()]));
        }
        let tokens: Vec<&str> = s.split_whitespace().collect();
        if tokens.is_empty() {
            return Err(err());
        }
        let mut alternatives = Vec::new();
        let mut clauses = Vec::new();
        let mut i = 0;
        loop {
            // a clause: an operator and a version, possibly written together (`>=1.0.0`)
            let tok = *tokens.get(i).ok_or_else(err)?;
            let ops = ["==", "!=", ">=", "<=", "~>", ">", "<"];
            let (op, version) = match ops.iter().find(|o| tok.starts_with(**o)) {
                Some(o) if tok.len() > o.len() => (*o, &tok[o.len()..]),
                Some(o) => {
                    i += 1;
                    (*o, *tokens.get(i).ok_or_else(err)?)
                }
                None => ("==", tok),
            };
            i += 1;
            let (v, short) = req_version(version, op == "~>").ok_or_else(err)?;
            match op {
                "~>" => {
                    let hi = if short {
                        semver::Version::new(v.major + 1, 0, 0)
                    } else {
                        semver::Version::new(v.major, v.minor + 1, 0)
                    };
                    clauses.push((Op::Ge, v));
                    clauses.push((Op::LtNoPre, hi));
                }
                _ => clauses.push((
                    match op {
                        "==" => Op::Eq,
                        "!=" => Op::Ne,
                        ">=" => Op::Ge,
                        "<=" => Op::Le,
                        ">" => Op::Gt,
                        _ => Op::Lt,
                    },
                    v,
                )),
            }
            match tokens.get(i) {
                None => break,
                Some(&"and") => {}
                Some(&"or") => alternatives.push(std::mem::take(&mut clauses)),
                Some(_) => return Err(err()),
            }
            i += 1;
        }
        alternatives.push(clauses);
        Ok(HexReq(alternatives))
    }

    pub(crate) fn matches(&self, version: &str) -> bool {
        let Ok(v) = semver::Version::parse(version) else {
            return false;
        };
        self.0.iter().any(|clauses| {
            clauses.iter().all(|(op, b)| match op {
                Op::Eq => v == *b,
                Op::Ne => v != *b,
                Op::Lt => v < *b,
                Op::Le => v <= *b,
                Op::Gt => v > *b,
                Op::Ge => v >= *b,
                Op::LtNoPre => {
                    v < *b
                        && !(!v.pre.is_empty()
                            && (v.major, v.minor, v.patch) == (b.major, b.minor, b.patch))
                }
            })
        })
    }

    /// The version, if this requirement is exactly one version (`== 1.2.3`, or `1.2.3`).
    pub(crate) fn exact(&self) -> Option<String> {
        match self.0.as_slice() {
            [c] => match c.as_slice() {
                [(Op::Eq, v)] => Some(v.to_string()),
                _ => None,
            },
            _ => None,
        }
    }
}

//------------------------------------------------------------------------------
// lockfiles and metadata

/// A locked or fetched dependency, keyed by its application name.
#[derive(Debug, Clone, PartialEq)]
enum Locked {
    Hex {
        name: String,
        version: String,
        repo: String,
    },
    Git {
        url: String,
        commit: String,
    },
}

fn hex_package(name: &str, version: &str, repo: &str) -> Package {
    // a private organization's repository (`hexpm:acme`) is not the public one
    let direct_url = (repo != HEXPM).then(|| DirectURL {
        url: format!(
            "https://repo.hex.pm/repos/{}",
            repo.trim_start_matches("hexpm:")
        ),
        vcs_info: None,
    });
    Package::new(Ecosystem::Hex, name, VersionSpec::new(version), direct_url)
}

fn git_package(app: &str, url: &str, commit: &str) -> Package {
    Package::new(
        Ecosystem::Hex,
        app,
        VersionSpec::new(commit),
        Some(DirectURL {
            url: url.to_string(),
            vcs_info: Some(VcsInfo {
                commit_id: commit.to_string(),
                vcs: "git".to_string(),
                revision: None,
            }),
        }),
    )
}

impl Locked {
    fn package(&self, app: &str) -> Package {
        match self {
            Locked::Hex {
                name,
                version,
                repo,
            } => hex_package(name, version, repo),
            Locked::Git { url, commit } => git_package(app, url, commit),
        }
    }
}

/// The top-level elements of a term's body (between its outer delimiters), split at commas outside nested brackets and strings.
fn split_elements(body: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let (mut depth, mut in_str, mut escaped, mut start) = (0i32, false, false, 0);
    for (i, c) in body.char_indices() {
        if in_str {
            match c {
                '\\' if !escaped => escaped = true,
                '"' if !escaped => in_str = false,
                _ => escaped = false,
            }
            continue;
        }
        match c {
            '"' => in_str = true,
            '{' | '[' | '(' => depth += 1,
            '}' | ']' | ')' => depth -= 1,
            ',' if depth == 0 => {
                out.push(body[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    let last = body[start..].trim();
    if !last.is_empty() {
        out.push(last);
    }
    out
}

fn unquote(s: &str) -> Option<&str> {
    s.strip_prefix('"')?.strip_suffix('"')
}

/// The entries of a `mix.lock` (one per line: `"app": {:hex, …}` or `"app": {:git, …}`).
fn mix_lock(content: &str) -> HashMap<String, Locked> {
    let mut out = HashMap::new();
    for line in content.lines() {
        let line = line.trim().trim_end_matches(',');
        let Some((key, value)) = line.split_once(": {") else {
            continue;
        };
        let Some(app) = unquote(key.trim()) else {
            continue;
        };
        let Some(body) = value.trim_end().strip_suffix('}') else {
            continue;
        };
        let e = split_elements(body);
        let locked = match e.first() {
            Some(&":hex") if e.len() >= 3 => {
                let (Some(name), Some(version)) = (e[1].strip_prefix(':'), unquote(e[2]))
                else {
                    continue;
                };
                // `{:hex, :name, "1.0.0", "hash", tools, deps, "repo", "hash"}`; older locks end before the repository
                let repo = e.get(6).and_then(|r| unquote(r)).unwrap_or(HEXPM);
                Locked::Hex {
                    name: name.trim_matches('"').to_string(),
                    version: version.to_string(),
                    repo: repo.to_string(),
                }
            }
            Some(&":git") if e.len() >= 3 => {
                let (Some(url), Some(commit)) = (unquote(e[1]), unquote(e[2])) else {
                    continue;
                };
                Locked::Git {
                    url: url.to_string(),
                    commit: commit.to_string(),
                }
            }
            _ => continue,
        };
        out.insert(app.to_string(), locked);
    }
    out
}

/// The text of an Erlang binary `<<"x">>`.
fn binary(s: &str) -> Option<&str> {
    s.trim().strip_prefix("<<\"")?.strip_suffix("\">>")
}

/// The entries of a `rebar.lock` (`{<<"app">>,{pkg,<<"name">>,<<"version">>},level}` and `{<<"app">>,{git,"url",{ref,"commit"}},level}`).
fn rebar_lock(content: &str) -> HashMap<String, Locked> {
    let mut out = HashMap::new();
    let mut rest = content;
    while let Some(i) = rest.find("{<<\"") {
        rest = &rest[i..];
        // the entry is the term from this `{` to its matching `}`
        let mut depth = 0;
        let mut end = None;
        for (j, c) in rest.char_indices() {
            match c {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        end = Some(j);
                        break;
                    }
                }
                _ => {}
            }
        }
        let Some(end) = end else {
            break;
        };
        let e = split_elements(&rest[1..end]);
        rest = &rest[1..];
        let (Some(app), Some(source)) = (e.first().and_then(|a| binary(a)), e.get(1))
        else {
            continue;
        };
        let Some(source) = source.strip_prefix('{').and_then(|s| s.strip_suffix('}'))
        else {
            continue;
        };
        let s = split_elements(source);
        let locked = match s.first() {
            Some(&"pkg") if s.len() >= 3 => match (binary(s[1]), binary(s[2])) {
                (Some(name), Some(version)) => Locked::Hex {
                    name: name.to_string(),
                    version: version.to_string(),
                    repo: s
                        .get(3)
                        .and_then(|r| binary(r))
                        .unwrap_or(HEXPM)
                        .to_string(),
                },
                _ => continue,
            },
            Some(&"git") if s.len() >= 3 => {
                let r = s[2].trim_start_matches('{').trim_end_matches('}');
                let rs = split_elements(r);
                let (Some(url), Some(commit)) =
                    (unquote(s[1]), rs.get(1).and_then(|c| unquote(c)))
                else {
                    continue;
                };
                Locked::Git {
                    url: url.to_string(),
                    commit: commit.to_string(),
                }
            }
            _ => continue,
        };
        out.insert(app.to_string(), locked);
    }
    out
}

/// The `name` and `version` of a `hex_metadata.config`.
fn hex_metadata(content: &str) -> Option<(String, String)> {
    let compact: String = content.chars().filter(|c| !c.is_whitespace()).collect();
    let field = |k: &str| {
        let key = format!("{{<<\"{k}\">>,<<\"");
        let start = compact.find(&key)? + key.len();
        let end = compact[start..].find("\">>")? + start;
        Some(compact[start..end].to_string())
    };
    Some((field("name")?, field("version")?))
}

/// The lockfile entries of a project (`mix.lock`, else `rebar.lock`).
fn project_lock(project: &Path) -> HashMap<String, Locked> {
    if let Ok(c) = fs::read_to_string(project.join(MIX_LOCK)) {
        return mix_lock(&c);
    }
    fs::read_to_string(project.join(REBAR_LOCK))
        .map(|c| rebar_lock(&c))
        .unwrap_or_default()
}

/// The fetched dependencies in a `deps` or `_build/default/lib` directory, with their directories: Hex packages from their metadata, git dependencies from the project's lockfile.
fn fetched(dir: &Path, project: &Path) -> Vec<(Package, PathBuf)> {
    let lock = project_lock(project);
    let mut out: Vec<(Package, PathBuf)> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| {
            let path = e.path();
            let app = e.file_name().to_str()?.to_string();
            if let Some((name, version)) = fs::read_to_string(path.join(HEX_METADATA))
                .ok()
                .and_then(|c| hex_metadata(&c))
            {
                let repo = match lock.get(&app) {
                    Some(Locked::Hex { repo, .. }) => repo.as_str(),
                    _ => HEXPM,
                };
                return Some((hex_package(&name, &version, repo), path));
            }
            match lock.get(&app)? {
                l @ Locked::Git { .. } => Some((l.package(&app), path)),
                Locked::Hex { .. } => None,
            }
        })
        .collect();
    out.sort_by(|a, b| a.1.cmp(&b.1));
    out
}

//------------------------------------------------------------------------------
// origins

fn env_or_home(var: &str, home_child: &str) -> Option<PathBuf> {
    match env::var_os(var) {
        Some(p) if !p.is_empty() => Some(PathBuf::from(p)),
        _ => path_home().map(|h| h.join(home_child)),
    }
}

fn is_mix_project(dir: &Path) -> bool {
    dir.join(MIX_EXS).is_file()
        && (dir.join(MIX_LOCK).is_file() || dir.join(MIX_DEPS).is_dir())
}

fn is_rebar_project(dir: &Path) -> bool {
    dir.join(REBAR_CONFIG).is_file()
        && (dir.join(REBAR_LOCK).is_file() || dir.join(REBAR_LIB).is_dir())
}

fn origin(dir: PathBuf) -> Origin {
    Origin::new(Ecosystem::Hex, PathShared::from(dir))
}

fn site(kind: SiteKind, path: PathBuf) -> Site {
    Site::new(Ecosystem::Hex, kind, PathShared::from(path))
}

/// The project of an Installed site: the parent of `deps`, or of `_build/default/lib`.
fn site_project(site_dir: &Path) -> Option<&Path> {
    if site_dir.ends_with(REBAR_LIB) {
        site_dir.parent()?.parent()?.parent()
    } else {
        site_dir.parent()
    }
}

//------------------------------------------------------------------------------
pub(crate) struct HexScanner;

impl EcosystemScanner for HexScanner {
    /// Hex's package cache (`$HEX_HOME`, default `~/.hex`) and Mix's archives (`$MIX_HOME`, default `~/.mix`).
    fn cache_dirs(&self) -> Vec<PathBuf> {
        [
            env_or_home("HEX_HOME", ".hex"),
            env_or_home("MIX_HOME", ".mix"),
        ]
        .into_iter()
        .flatten()
        .collect()
    }

    fn detect(&self, dir: &Path, items: &[DirItem]) -> Detect {
        // another user's Hex and Mix homes (with `--all-users`)
        if dir.file_name().is_some_and(|n| n == ".hex" || n == ".mix") {
            return Detect {
                prune: true,
                ..Default::default()
            };
        }
        let has = |name: &str| items.iter().any(|i| i.file_name() == Some(name));
        if !has(MIX_EXS) && !has(REBAR_CONFIG) {
            return Detect::default();
        }
        // fetched dependencies and build output have project files of their own
        Detect {
            origins: if is_mix_project(dir) || is_rebar_project(dir) {
                vec![origin(dir.to_path_buf())]
            } else {
                Vec::new()
            },
            prune: false,
            skip_children: vec![MIX_DEPS, BUILD],
        }
    }

    /// Accept a `mix.exs`, `mix.lock`, `rebar.config` or `rebar.lock`, or a project directory.
    fn accepts(&self, path: &Path) -> bool {
        let Ok(p) = path_normalize(path, false) else {
            return false;
        };
        if p.is_file() {
            return p.file_name().is_some_and(|n| {
                n == MIX_EXS || n == MIX_LOCK || n == REBAR_CONFIG || n == REBAR_LOCK
            });
        }
        p.is_dir() && (is_mix_project(&p) || is_rebar_project(&p))
    }

    fn normalize_origin(&self, path: &Path) -> ResultDynError<Origin> {
        let p = path_normalize(path, true)?;
        let dir = if p.is_file() {
            p.parent()
                .ok_or("Cannot get parent directory")?
                .to_path_buf()
        } else {
            p
        };
        if is_mix_project(&dir) || is_rebar_project(&dir) {
            Ok(origin(dir))
        } else {
            Err(format!(
                "No mix.lock, rebar.lock or fetched dependencies found in {dir:?}; run `mix deps.get` or `rebar3 get-deps`"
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
        if dir.join(MIX_EXS).is_file() && dir.join(MIX_DEPS).is_dir() {
            sites.push(site(SiteKind::Installed, dir.join(MIX_DEPS)));
        }
        if dir.join(REBAR_CONFIG).is_file() && dir.join(REBAR_LIB).is_dir() {
            sites.push(site(SiteKind::Installed, dir.join(REBAR_LIB)));
        }
        for lock in [MIX_LOCK, REBAR_LOCK] {
            let fp = dir.join(lock);
            if fp.is_file() {
                sites.push(site(SiteKind::Lockfile, fp));
            }
        }
        sites
    }

    fn site_to_packages(&self, site: &Site) -> Vec<Package> {
        let path = site.as_path();
        let packages: Vec<Package> = if site.kind == SiteKind::Installed {
            let Some(project) = site_project(path) else {
                return Vec::new();
            };
            fetched(path, project).into_iter().map(|(p, _)| p).collect()
        } else {
            let Ok(content) = fs::read_to_string(path) else {
                return Vec::new();
            };
            let lock = match path.file_name().and_then(|n| n.to_str()) {
                Some(REBAR_LOCK) => rebar_lock(&content),
                _ => mix_lock(&content),
            };
            lock.iter().map(|(app, l)| l.package(app)).collect()
        };
        let unique: HashSet<Package> = packages.into_iter().collect();
        unique.into_iter().collect()
    }

    /// Each fetched dependency's directory.
    fn site_to_artifacts(
        &self,
        site: &Site,
        wanted: &HashSet<&Package>,
    ) -> Vec<(Package, Artifacts)> {
        if site.kind != SiteKind::Installed {
            return Vec::new();
        }
        let Some(project) = site_project(site.as_path()) else {
            return Vec::new();
        };
        fetched(site.as_path(), project)
            .into_iter()
            .filter(|(p, _)| wanted.contains(p))
            .map(|(p, d)| (p, Artifacts::from_dirs(vec![d], &[])))
            .collect()
    }
}

//------------------------------------------------------------------------------
#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_hex_req_a() {
        let r = HexReq::parse("~> 2.1").unwrap();
        assert!(r.matches("2.1.0"));
        assert!(r.matches("2.9.9"));
        assert!(!r.matches("3.0.0"));
        assert!(!r.matches("3.0.0-rc.0"));
        assert!(!r.matches("2.0.9"));
        let r = HexReq::parse("~> 2.1.3").unwrap();
        assert!(r.matches("2.1.9"));
        assert!(!r.matches("2.2.0"));
        assert!(!r.matches("2.2.0-dev"));
        assert!(!r.matches("2.1.2"));

        let r = HexReq::parse(">= 1.0.0 and < 2.0.0 or == 3.0.0").unwrap();
        assert!(r.matches("1.5.0"));
        assert!(!r.matches("2.0.0"));
        assert!(r.matches("3.0.0"));
        assert!(HexReq::parse(">=1.0.0").unwrap().matches("1.0.0"));
        assert!(!HexReq::parse("!= 1.0.0").unwrap().matches("1.0.0"));

        assert_eq!(
            HexReq::parse("== 1.14.0").unwrap().exact(),
            Some("1.14.0".to_string())
        );
        assert_eq!(
            HexReq::parse("1.14.0").unwrap().exact(),
            Some("1.14.0".to_string())
        );
        assert_eq!(HexReq::parse("~> 1.14").unwrap().exact(), None);

        // short versions only with `~>`
        for bad in ["", ">= 1.0", "~>", "1.0.0 and", "1.0.0 xor 2.0.0", ">= x"] {
            assert!(HexReq::parse(bad).is_err(), "{bad}");
        }
    }

    const MIX_LOCK_A: &str = r#"%{
  "cowboy": {:hex, :cowboy, "2.10.0", "ff9ffeff91dae4ae270dd975642997afe2a1179d94b1887863e43f681a203e26", [:make, :rebar3], [{:cowlib, "2.12.1", [hex: :cowlib, repo: "hexpm", optional: false]}, {:ranch, "1.8.0", [hex: :ranch, repo: "hexpm", optional: false]}], "hexpm", "3afdccb7183cc6f143cb14d3cf51fa00e53db9ec80cdcd525482f5e99bc41d6b"},
  "plug": {:hex, :plug, "1.3.0", "6e2b01afc5db3fd011ca4a16efd9cb424528c157c30a44a0186bcc92c7b2e8f3", [:mix], [], "hexpm"},
  "old": {:hex, :old, "0.1.0", "abc"},
  "secret": {:hex, :secret_lib, "1.0.0", "x", [:mix], [], "hexpm:acme", "y"},
  "live": {:git, "https://github.com/phoenixframework/phoenix_live_view.git", "0123456789abcdef0123456789abcdef01234567", [branch: "main"]},
}
"#;

    const REBAR_LOCK_A: &str = r#"{"1.2.0",
[{<<"cowboy">>,{pkg,<<"cowboy">>,<<"2.9.0">>},0},
 {<<"cowlib">>,{pkg,<<"cowlib">>,<<"2.11.0">>},1},
 {<<"mylib">>,
  {git,"https://github.com/o/mylib.git",
       {ref,"0123456789abcdef0123456789abcdef01234567"}},
  0}]}.
[
{pkg_hash,[
 {<<"cowboy">>, <<"865DD8B6607E14CF03282E10E934023A1BD8BE6F6BACF921A7E2A96D800CD452">>},
 {<<"cowlib">>, <<"0B9FF9C346629256C42EBE1EEB769A83C6CB771A6EE5960BD110AB0B9B872063">>}]}
].
"#;

    fn names(packages: &[Package]) -> Vec<String> {
        let mut out: Vec<String> = packages.iter().map(|p| p.to_string()).collect();
        out.sort();
        out
    }

    fn lock_packages(lock: &HashMap<String, Locked>) -> Vec<Package> {
        lock.iter().map(|(a, l)| l.package(a)).collect()
    }

    #[test]
    fn test_mix_lock_a() {
        let lock = mix_lock(MIX_LOCK_A);
        let packages = lock_packages(&lock);
        assert_eq!(
            names(&packages),
            vec![
                "cowboy-2.10.0",
                "live-0123456789abcdef0123456789abcdef01234567",
                "old-0.1.0",
                "plug-1.3.0",
                "secret_lib-1.0.0"
            ]
        );
        let secret = packages.iter().find(|p| p.name == "secret_lib").unwrap();
        assert_eq!(
            secret.direct_url.as_ref().unwrap().url,
            "https://repo.hex.pm/repos/acme"
        );
        assert!(packages
            .iter()
            .find(|p| p.name == "plug")
            .unwrap()
            .direct_url
            .is_none());
        assert!(mix_lock("not a lock").is_empty());
    }

    #[test]
    fn test_rebar_lock_a() {
        let packages = lock_packages(&rebar_lock(REBAR_LOCK_A));
        assert_eq!(
            names(&packages),
            vec![
                "cowboy-2.9.0",
                "cowlib-2.11.0",
                "mylib-0123456789abcdef0123456789abcdef01234567"
            ]
        );
        // the format before rebar3 3.x: a bare list
        let old = r#"[{<<"jsx">>,{pkg,<<"jsx">>,<<"2.8.0">>},0}]."#;
        assert_eq!(names(&lock_packages(&rebar_lock(old))), vec!["jsx-2.8.0"]);
    }

    #[test]
    fn test_hex_metadata_a() {
        let m = r#"{<<"app">>,<<"plug">>}.
{<<"build_tools">>,[<<"mix">>]}.
{<<"description">>,<<"Compose web applications with functions">>}.
{<<"name">>, <<"plug">>}.
{<<"version">>,<<"1.14.0">>}.
"#;
        assert_eq!(
            hex_metadata(m),
            Some(("plug".to_string(), "1.14.0".to_string()))
        );
        assert_eq!(hex_metadata("{<<\"app\">>,<<\"x\">>}."), None);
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

    fn metadata(name: &str, version: &str) -> String {
        format!(
            "{{<<\"name\">>,<<\"{name}\">>}}.\n{{<<\"version\">>,<<\"{version}\">>}}.\n"
        )
    }

    #[test]
    fn test_mix_project_a() {
        let dir = tempdir().unwrap();
        let proj = dir.path().join("app");
        write(&proj.join(MIX_EXS), "defmodule App.MixProject do end");
        let config = ScanConfig::new(false, false);

        // a project with neither lockfile nor dependencies is not an origin; nor is an umbrella app
        let d = HexScanner.detect(&proj, &items_of(&proj));
        assert!(d.origins.is_empty());
        assert_eq!(d.skip_children, vec![MIX_DEPS, BUILD]);

        write(&proj.join(MIX_LOCK), MIX_LOCK_A);
        let d = HexScanner.detect(&proj, &items_of(&proj));
        assert_eq!(d.origins.len(), 1);
        let o = &d.origins[0];
        let sites = HexScanner.origin_to_sites(o, &config, FlagLog(false));
        assert_eq!(sites.len(), 1);
        assert_eq!(sites[0].kind, SiteKind::Lockfile);

        // fetched: two Hex packages (one from an organization) and a git dependency; `old` was not fetched
        let deps = proj.join(MIX_DEPS);
        write(
            &deps.join("plug").join(HEX_METADATA),
            &metadata("plug", "1.3.0"),
        );
        write(
            &deps.join("cowboy").join(HEX_METADATA),
            &metadata("cowboy", "2.10.0"),
        );
        write(
            &deps.join("secret").join(HEX_METADATA),
            &metadata("secret_lib", "1.0.0"),
        );
        write(&deps.join("live/mix.exs"), "");
        let sites = HexScanner.origin_to_sites(o, &config, FlagLog(false));
        assert_eq!(sites[0], site(SiteKind::Installed, deps.clone()));
        let packages = HexScanner.site_to_packages(&sites[0]);
        assert_eq!(
            names(&packages),
            vec![
                "cowboy-2.10.0",
                "live-0123456789abcdef0123456789abcdef01234567",
                "plug-1.3.0",
                "secret_lib-1.0.0"
            ]
        );
        let secret = packages.iter().find(|p| p.name == "secret_lib").unwrap();
        assert!(secret.direct_url.is_some());

        let plug = packages.iter().find(|p| p.name == "plug").unwrap();
        let arts = HexScanner.site_to_artifacts(&sites[0], &[plug].into_iter().collect());
        assert_eq!(arts[0].1.dirs, vec![deps.join("plug")]);
        assert!(HexScanner.accepts(&proj.join(MIX_LOCK)));
    }

    #[test]
    fn test_rebar_project_a() {
        let dir = tempdir().unwrap();
        let proj = dir.path().join("erl");
        write(&proj.join(REBAR_CONFIG), "{deps, []}.");
        write(&proj.join(REBAR_LOCK), REBAR_LOCK_A);
        let lib = proj.join(REBAR_LIB);
        write(
            &lib.join("cowboy").join(HEX_METADATA),
            &metadata("cowboy", "2.9.0"),
        );
        write(&lib.join("mylib/rebar.config"), "");
        // the project's own application is built there too
        write(&lib.join("erl/ebin/erl.app"), "");
        let d = HexScanner.detect(&proj, &items_of(&proj));
        let sites = HexScanner.origin_to_sites(
            &d.origins[0],
            &ScanConfig::new(false, false),
            FlagLog(false),
        );
        assert_eq!(sites[0], site(SiteKind::Installed, lib));
        assert_eq!(sites[1].kind, SiteKind::Lockfile);
        assert_eq!(
            names(&HexScanner.site_to_packages(&sites[0])),
            vec![
                "cowboy-2.9.0",
                "mylib-0123456789abcdef0123456789abcdef01234567"
            ]
        );
    }

    #[test]
    fn test_hex_home_pruned_a() {
        let dir = tempdir().unwrap();
        let home = dir.path().join("other");
        write(&home.join(".mix/archives/hex-2.0.6/hex-2.0.6/mix.exs"), "");
        write(
            &home.join(".mix/archives/hex-2.0.6/hex-2.0.6/mix.lock"),
            MIX_LOCK_A,
        );
        write(&home.join(".hex/packages/hexpm/plug-1.3.0.tar"), "");
        let scanners: Vec<&dyn EcosystemScanner> = vec![&HexScanner];
        let found = crate::walk::discover(&scanners, false, &[dir.path().to_path_buf()]);
        assert!(found.is_empty());
    }
}
