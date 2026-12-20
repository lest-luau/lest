use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use indexmap::IndexMap;
use serde::Deserialize;

use crate::error::ToolError;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
#[clap(rename_all = "lowercase")]
pub enum BackendKind {
    /// The embedded Luau VM — the backend native to lest.
    Native,
    Lune,
    Lute,
    Zune,
    Cloud,
    /// Roblox Studio, launched per run via its official CLI.
    Studio,
    /// The Gargantuan engine, spawned headless per run. Experimental — the
    /// engine itself is pre-release.
    Gargantuan,
}

impl fmt::Display for BackendKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            BackendKind::Native => "native",
            BackendKind::Lune => "lune",
            BackendKind::Lute => "lute",
            BackendKind::Zune => "zune",
            BackendKind::Cloud => "cloud",
            BackendKind::Studio => "studio",
            BackendKind::Gargantuan => "gargantuan",
        };
        f.write_str(name)
    }
}

/// `lest.toml` as written by the user. Unknown keys are tolerated so configs
/// written for later versions still parse — but tolerated is not the same as
/// unmentioned, so [`unknown_keys`] names them back to the reader.
#[derive(Debug, Default, Deserialize)]
struct RawConfig {
    #[serde(default)]
    suites: IndexMap<String, RawSuite>,
    #[serde(default)]
    settings: RawSettings,
    #[serde(default)]
    coverage: RawCoverage,
    #[serde(default)]
    place: RawPlace,
    #[serde(default)]
    studio: RawStudio,
    #[serde(default)]
    gargantuan: RawGargantuan,
}

/// The `[place]` table: the Roblox place engine suites run in, agnostic of
/// which backend runs them — cloud uploads/pins `file` and targets the
/// ids; studio launches `file` (or the published ids); `rojo` maps string
/// requires into the place for both.
#[derive(Debug, Default, Clone, Deserialize)]
struct RawPlace {
    universe_id: Option<CloudId>,
    place_id: Option<CloudId>,
    /// Root-relative path to a built place file (`.rbxl`/`.rbxlx`).
    file: Option<String>,
    /// Root-relative rojo project file mapping the filesystem into the
    /// place, enabling string-require delegation to live instances.
    rojo: Option<String>,
}

/// The `[studio]` table: settings for launching Roblox Studio. Only the
/// executable override today (for non-standard install locations).
#[derive(Debug, Default, Deserialize)]
struct RawStudio {
    executable: Option<String>,
}

/// The `[gargantuan]` table: settings for spawning the Gargantuan engine.
/// Only the binary path today — the engine has no releases, so most projects
/// point this at a local build.
#[derive(Debug, Default, Deserialize)]
struct RawGargantuan {
    binary: Option<String>,
}

/// A validated positive numeric Roblox identifier (universe ID or place ID).
/// Guaranteed to contain only 1..=20 ASCII digits representing a value > 0, so
/// it is always safe to interpolate into Open Cloud URLs and Studio CLI flags.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RobloxId(String);

impl RobloxId {
    pub fn parse(raw: &str, field: &str) -> Result<Self, ToolError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.len() > 20 || !trimmed.bytes().all(|b| b.is_ascii_digit())
        {
            return Err(ToolError::new(format!(
                "invalid `{field}` \"{raw}\" — must be a positive numeric Roblox ID"
            )));
        }
        let value = trimmed.parse::<u64>().map_err(|_| {
            ToolError::new(format!(
                "invalid `{field}` \"{raw}\" — value does not fit in a 64-bit unsigned integer"
            ))
        })?;
        if value == 0 {
            return Err(ToolError::new(format!(
                "invalid `{field}` \"{raw}\" — must be greater than zero"
            )));
        }
        Ok(Self(value.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RobloxId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A Roblox identifier that may be written as a bare TOML integer or a quoted
/// string; both normalize and validate into [`RobloxId`].
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum CloudId {
    Int(i64),
    Text(String),
}

impl CloudId {
    fn into_roblox_id(self, field: &str) -> Result<RobloxId, ToolError> {
        match self {
            CloudId::Int(n) if n > 0 => RobloxId::parse(&n.to_string(), field),
            CloudId::Int(n) => Err(ToolError::new(format!(
                "invalid `{field}` {n} — must be a positive numeric Roblox ID"
            ))),
            CloudId::Text(s) => RobloxId::parse(&s, field),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
struct RawCoverage {
    include: Option<Vec<String>>,
    exclude: Option<Vec<String>>,
    min: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct RawSuite {
    include: Vec<String>,
    backend: Option<BackendKind>,
    default: Option<bool>,
    /// Per-suite place, overriding the top-level `[place]` block.
    #[serde(default)]
    place: RawPlace,
}

#[derive(Debug, Default, Deserialize)]
struct RawSettings {
    /// Default backend for suites that don't declare one.
    backend: Option<BackendKind>,
    timeout_ms: Option<u64>,
    workers: Option<usize>,
    core: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Suite {
    pub name: String,
    pub include: Vec<String>,
    pub backend: BackendKind,
    /// Suites with `default = false` only run when named explicitly or when
    /// CI is detected.
    pub default_enabled: bool,
    /// The place this suite's engine tests run in: per-suite `[suites.X.place]`
    /// overriding the top-level `[place]`, field by field. Consulted by the
    /// cloud and studio backends.
    pub place: PlaceTarget,
}

/// The place resolved for a suite (per-suite overriding top-level). Ids may
/// still be `None` when nothing supplied them; the engine backends turn a
/// missing target into a clear tool error at run time. Never holds the API
/// key — that is environment-only.
#[derive(Debug, Clone, Default)]
pub struct PlaceTarget {
    pub universe_id: Option<RobloxId>,
    pub place_id: Option<RobloxId>,
    /// Root-relative path to a built place file. Cloud uploads it as a new
    /// saved version (hash-skipped) and pins tasks to it; studio launches
    /// it. `None` means the published place (cloud: latest version).
    pub file: Option<String>,
    /// Root-relative rojo project file for string-require delegation into
    /// the place.
    pub rojo: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub suites: Vec<Suite>,
    pub timeout: Duration,
    /// Native-backend worker threads; `0` means one per CPU.
    pub workers: usize,
    /// Path (relative to the project root) of the lest/core framework entry.
    /// `None` — the usual case — means the copy embedded in this binary,
    /// materialized into `.lest/core`. Setting it opts out, which is how this
    /// repo dogfoods its own working copy of the framework.
    pub core: Option<String>,
    /// Coverage settings (native suites only).
    pub coverage: Coverage,
    /// `[studio] executable` — a path to the Roblox Studio binary, for
    /// non-standard installs. `None` means the platform default location.
    pub studio_executable: Option<String>,
    /// `[gargantuan] binary` — a path to the Gargantuan engine executable.
    /// `None` means `gargantuan` on PATH.
    pub gargantuan_binary: Option<String>,
    /// The `lest.toml` this config was read from, or `None` in zero-config
    /// mode. Carried so callers can point at the real file (watch mode watches
    /// it by identity; the empty-discovery message only mentions a config file
    /// when one exists).
    pub file: Option<PathBuf>,
}

/// Line-coverage configuration. `include`/`exclude` globs are matched against
/// the root-relative, forward-slashed spec/source path; `min` gates CI when set.
#[derive(Debug, Clone)]
pub struct Coverage {
    /// When `Some`, only files matching one of these globs are reported —
    /// `exclude` still applies on top. `None` (the usual case) means every
    /// file the run loaded is a candidate. Never `Some` of an empty list: a
    /// present-but-empty `include` is rejected at load, because reading it as
    /// "cover nothing" and reading it as "cover everything" are both defensible
    /// and the config would silently mean one of them.
    pub include: Option<Vec<String>>,
    pub exclude: Vec<String>,
    pub min: Option<f64>,
}

const DEFAULT_TIMEOUT_MS: u64 = 5000;
const MAX_WORKERS: usize = 256;
/// Files that are never the user's own code under test, excluded from coverage
/// unless the config overrides `[coverage] exclude`. Visible to the crate so
/// `coverage`'s tests exercise the real defaults rather than a copy of them.
pub const DEFAULT_COVERAGE_EXCLUDE: &[&str] = &["**/*.spec.luau", "**/*.spec.lua", "Packages/**"];

/// Loads `lest.toml`. Without an explicit `--config`, a `lest.toml` in the
/// working directory is used when present; otherwise everything defaults to
/// one native suite over `**/*.spec.luau` (zero configuration for a standard
/// project). Returns the config plus the project root (the config's
/// directory).
pub fn load(explicit: Option<&Path>, cwd: &Path) -> Result<(Config, PathBuf), ToolError> {
    let path = match explicit {
        Some(path) => {
            let path = if path.is_absolute() {
                path.to_path_buf()
            } else {
                cwd.join(path)
            };
            if !path.is_file() {
                return Err(ToolError::new(format!(
                    "config file not found: {}",
                    path.display()
                )));
            }
            Some(path)
        }
        None => {
            let candidate = cwd.join("lest.toml");
            candidate.is_file().then_some(candidate)
        }
    };

    let (raw, root, file) = match path {
        Some(path) => {
            let text = fs::read_to_string(&path)
                .map_err(|e| ToolError::new(format!("cannot read {}: {e}", path.display())))?;
            let table: toml::Table = toml::from_str(&text)
                .map_err(|e| ToolError::new(format!("cannot parse {}:\n{e}", path.display())))?;
            let unknown = unknown_keys(&table);
            if !unknown.is_empty() {
                crate::report::warn_to_stderr(&unknown_keys_message(&unknown, &path));
            }
            let raw: RawConfig = toml::Value::Table(table)
                .try_into()
                .map_err(|e| ToolError::new(format!("cannot parse {}:\n{e}", path.display())))?;
            let root = path.parent().unwrap_or(cwd).to_path_buf();
            (raw, root, Some(path))
        }
        None => (RawConfig::default(), cwd.to_path_buf(), None),
    };

    let mut config = resolve_raw(raw)?;
    config.file = file;
    Ok((config, root))
}

/// The unknown-key warning body — a lowercase fragment, capitalized by the
/// warning renderer. Split out so the wording is testable without capturing
/// stderr.
fn unknown_keys_message(unknown: &[String], path: &Path) -> String {
    format!(
        "ignoring unrecognized key{} in {}: {}",
        if unknown.len() == 1 { "" } else { "s" },
        path.display(),
        unknown.join(", ")
    )
}

/// Every key in `root` that lest does not understand, as a dotted path.
fn unknown_keys(root: &toml::Table) -> Vec<String> {
    const TOP: &[&str] = &[
        "suites",
        "settings",
        "coverage",
        "place",
        "studio",
        "gargantuan",
    ];
    const SUITE: &[&str] = &["include", "backend", "default", "place"];
    const SETTINGS: &[&str] = &["backend", "timeout_ms", "workers", "core"];
    const COVERAGE: &[&str] = &["include", "exclude", "min"];
    const PLACE: &[&str] = &["universe_id", "place_id", "file", "rojo"];
    const STUDIO: &[&str] = &["executable"];
    const GARGANTUAN: &[&str] = &["binary"];

    fn collect(prefix: &str, table: &toml::Table, known: &[&str], out: &mut Vec<String>) {
        for key in table.keys() {
            if !known.contains(&key.as_str()) {
                out.push(format!("{prefix}{key}"));
            }
        }
    }
    fn table<'a>(parent: &'a toml::Table, key: &str) -> Option<&'a toml::Table> {
        parent.get(key).and_then(toml::Value::as_table)
    }

    let mut out = Vec::new();
    collect("", root, TOP, &mut out);
    if let Some(settings) = table(root, "settings") {
        collect("settings.", settings, SETTINGS, &mut out);
    }
    if let Some(coverage) = table(root, "coverage") {
        collect("coverage.", coverage, COVERAGE, &mut out);
    }
    if let Some(place) = table(root, "place") {
        collect("place.", place, PLACE, &mut out);
    }
    if let Some(studio) = table(root, "studio") {
        collect("studio.", studio, STUDIO, &mut out);
    }
    if let Some(gargantuan) = table(root, "gargantuan") {
        collect("gargantuan.", gargantuan, GARGANTUAN, &mut out);
    }
    if let Some(suites) = table(root, "suites") {
        for (name, suite) in suites {
            let Some(suite) = suite.as_table() else {
                continue;
            };
            collect(&format!("suites.{name}."), suite, SUITE, &mut out);
            if let Some(place) = table(suite, "place") {
                collect(&format!("suites.{name}.place."), place, PLACE, &mut out);
            }
        }
    }
    out
}

pub fn validate_coverage_min(min: f64, source: &str) -> Result<f64, ToolError> {
    if !min.is_finite() || !(0.0..=100.0).contains(&min) {
        return Err(ToolError::new(format!(
            "invalid {source} ({min}) — must be a finite percentage between 0 and 100"
        )));
    }
    Ok(min)
}

fn resolve_raw(raw: RawConfig) -> Result<Config, ToolError> {
    let default_backend = raw.settings.backend.unwrap_or(BackendKind::Native);
    let top = PlaceTarget {
        universe_id: raw
            .place
            .universe_id
            .map(|id| id.into_roblox_id("place.universe_id"))
            .transpose()?,
        place_id: raw
            .place
            .place_id
            .map(|id| id.into_roblox_id("place.place_id"))
            .transpose()?,
        file: raw.place.file,
        rojo: raw.place.rojo,
    };

    let mut suites: Vec<Suite> = Vec::with_capacity(raw.suites.len());
    for (name, suite) in raw.suites {
        if suite.include.is_empty() {
            return Err(ToolError::new(format!(
                "suite \"{name}\" has an empty `include` list"
            )));
        }
        let universe_field = format!("suites.{name}.place.universe_id");
        let place_field = format!("suites.{name}.place.place_id");
        let place = PlaceTarget {
            universe_id: match suite.place.universe_id {
                Some(id) => Some(id.into_roblox_id(&universe_field)?),
                None => top.universe_id.clone(),
            },
            place_id: match suite.place.place_id {
                Some(id) => Some(id.into_roblox_id(&place_field)?),
                None => top.place_id.clone(),
            },
            file: suite.place.file.or_else(|| top.file.clone()),
            rojo: suite.place.rojo.or_else(|| top.rojo.clone()),
        };
        suites.push(Suite {
            name,
            include: suite.include,
            backend: suite.backend.unwrap_or(default_backend),
            default_enabled: suite.default.unwrap_or(true),
            place,
        });
    }

    if suites.is_empty() {
        suites.push(Suite {
            name: "specs".to_string(),
            include: vec!["**/*.spec.luau".to_string()],
            backend: default_backend,
            default_enabled: true,
            place: top,
        });
    }

    if raw.coverage.include.as_ref().is_some_and(Vec::is_empty) {
        return Err(ToolError::new(
            "`[coverage] include` is an empty list; remove the key to report every covered file",
        ));
    }

    let timeout_ms = raw.settings.timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS);
    if timeout_ms == 0 {
        return Err(ToolError::new("`[settings] timeout_ms` must be at least 1"));
    }
    let workers = raw.settings.workers.unwrap_or(0);
    if workers > MAX_WORKERS {
        return Err(ToolError::new(format!(
            "`[settings] workers` ({workers}) exceeds the maximum of {MAX_WORKERS}"
        )));
    }
    let min = raw
        .coverage
        .min
        .map(|m| validate_coverage_min(m, "`[coverage] min`"))
        .transpose()?;

    let coverage = Coverage {
        include: raw.coverage.include,
        exclude: raw.coverage.exclude.unwrap_or_else(|| {
            DEFAULT_COVERAGE_EXCLUDE
                .iter()
                .map(|s| s.to_string())
                .collect()
        }),
        min,
    };

    Ok(Config {
        suites,
        timeout: Duration::from_millis(timeout_ms),
        workers,
        core: raw.settings.core,
        coverage,
        studio_executable: raw.studio.executable,
        gargantuan_binary: raw.gargantuan.binary,
        // Filled in by `load`, which is the only place that knows the path.
        file: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Config {
        resolve_raw(toml::from_str(text).unwrap()).unwrap()
    }

    #[test]
    fn minimal_config_gets_defaults() {
        let config = parse(
            r#"
            [suites.unit]
            include = ["src/**/*.spec.luau"]
            "#,
        );
        assert_eq!(config.suites.len(), 1);
        let suite = &config.suites[0];
        assert_eq!(suite.name, "unit");
        assert_eq!(suite.backend, BackendKind::Native);
        assert!(suite.default_enabled);
        assert_eq!(config.timeout, Duration::from_millis(5000));
    }

    #[test]
    fn per_suite_backend_overrides_top_level_default() {
        let config = parse(
            r#"
            [settings]
            backend = "native"

            [suites.unit]
            include = ["src/**"]

            [suites.scripts]
            include = ["tests/scripts/**"]
            backend = "lute"

            [suites.engine]
            include = ["tests/engine/**"]
            backend = "cloud"
            default = false
            "#,
        );
        assert_eq!(config.suites[0].backend, BackendKind::Native);
        assert_eq!(config.suites[1].backend, BackendKind::Lute);
        assert_eq!(config.suites[2].backend, BackendKind::Cloud);
        assert!(!config.suites[2].default_enabled);
    }

    #[test]
    fn empty_config_synthesizes_default_suite() {
        let config = parse("");
        assert_eq!(config.suites.len(), 1);
        assert_eq!(config.suites[0].include, vec!["**/*.spec.luau"]);
    }

    #[test]
    fn suite_order_follows_the_file() {
        let config = parse(
            r#"
            [suites.zeta]
            include = ["z/**"]

            [suites.alpha]
            include = ["a/**"]
            "#,
        );
        let names: Vec<_> = config.suites.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["zeta", "alpha"]);
    }

    #[test]
    fn core_defaults_to_the_embedded_framework() {
        assert_eq!(parse("").core, None);
        let configured = parse(
            r#"
            [settings]
            core = "luau/core"
            "#,
        );
        assert_eq!(configured.core.as_deref(), Some("luau/core"));
    }

    #[test]
    fn every_documented_setting_parses() {
        let config = parse(
            r#"
            [suites.unit]
            include = ["src/**"]

            [settings]
            timeout_ms = 1000
            workers = 4

            [place]
            rojo = "default.project.json"

            [coverage]
            include = ["src/**"]
            exclude = ["Packages/**"]
            min = 80
            "#,
        );
        assert_eq!(config.timeout, Duration::from_millis(1000));
        assert_eq!(config.workers, 4);
        assert_eq!(config.coverage.min, Some(80.0));
        assert_eq!(
            config.coverage.include.as_deref(),
            Some(&["src/**".to_string()][..])
        );
        assert_eq!(config.coverage.exclude, vec!["Packages/**"]);
    }

    /// Absent `include` must stay absent rather than defaulting to something
    /// broad: `None` is what tells the coverage filter not to narrow at all.
    #[test]
    fn include_is_unset_by_default() {
        let config = parse("[coverage]\nmin = 80\n");
        assert_eq!(config.coverage.include, None);
        assert_eq!(config.coverage.exclude, DEFAULT_COVERAGE_EXCLUDE);
    }

    #[test]
    fn removed_legacy_keys_are_reported_as_unrecognized() {
        let table: toml::Table = toml::from_str(
            r#"
            backend = "lune"

            [suites.engine]
            include = ["tests/engine/**"]

            [suites.engine.cloud]
            universe_id = 1

            [cloud]
            universe_id = 1
            place_id = 2
            place_file = "p.rbxl"

            [settings]
            rojo = "default.project.json"
            "#,
        )
        .unwrap();
        let unknown = unknown_keys(&table);
        assert!(unknown.contains(&"backend".to_string()), "{unknown:?}");
        assert!(unknown.contains(&"cloud".to_string()), "{unknown:?}");
        assert!(
            unknown.contains(&"settings.rojo".to_string()),
            "{unknown:?}"
        );
        assert!(
            unknown.contains(&"suites.engine.cloud".to_string()),
            "{unknown:?}"
        );
    }

    #[test]
    fn roblox_id_rejects_injection_and_non_positive_values() {
        for bad in [
            "",
            "0",
            "-1",
            "123/versions?versionType=Published#",
            "../../etc/passwd",
            "123 456",
            "12a",
            "999999999999999999999",
        ] {
            assert!(
                RobloxId::parse(bad, "place.place_id").is_err(),
                "should reject {bad:?}"
            );
        }
        assert_eq!(
            RobloxId::parse("10469641725", "place.universe_id")
                .unwrap()
                .as_str(),
            "10469641725"
        );
        let neg: RawConfig = toml::from_str("[place]\nplace_id = -42\n").unwrap();
        assert!(resolve_raw(neg).is_err());
    }

    #[test]
    fn numeric_bounds_are_enforced() {
        for bad in [
            "[settings]\ntimeout_ms = 0\n",
            "[settings]\nworkers = 257\n",
            "[coverage]\nmin = -1\n",
            "[coverage]\nmin = 100.1\n",
            "[coverage]\nmin = nan\n",
            "[coverage]\nmin = inf\n",
        ] {
            let raw: RawConfig = toml::from_str(bad).unwrap();
            assert!(resolve_raw(raw).is_err(), "should reject {bad:?}");
        }
    }

    #[test]
    fn suite_place_overrides_everything_field_by_field() {
        let config = parse(
            r#"
            [suites.engine]
            include = ["tests/engine/**"]

            [suites.engine.place]
            place_id = 9
            rojo = "engine.project.json"

            [place]
            universe_id = 1
            place_id = 2
            file = "top.rbxl"
            rojo = "top.project.json"
        "#,
        );
        let place = &config.suites[0].place;
        assert_eq!(place.place_id.as_ref().map(RobloxId::as_str), Some("9"));
        assert_eq!(place.rojo.as_deref(), Some("engine.project.json"));
        assert_eq!(place.universe_id.as_ref().map(RobloxId::as_str), Some("1"));
        assert_eq!(place.file.as_deref(), Some("top.rbxl"));
    }

    #[test]
    fn the_place_table_earns_no_warnings() {
        let text = r#"
            [suites.engine]
            include = ["tests/engine/**"]

            [place]
            universe_id = 1
            place_id = 2
            file = "new-place.rbxl"
            rojo = "new.project.json"
        "#;
        let table: toml::Table = toml::from_str(text).unwrap();
        assert!(unknown_keys(&table).is_empty());
        let config = parse(text);
        let place = &config.suites[0].place;
        assert_eq!(place.universe_id.as_ref().map(RobloxId::as_str), Some("1"));
        assert_eq!(place.place_id.as_ref().map(RobloxId::as_str), Some("2"));
        assert_eq!(place.file.as_deref(), Some("new-place.rbxl"));
        assert_eq!(place.rojo.as_deref(), Some("new.project.json"));
    }

    #[test]
    fn settings_backend_sets_the_default() {
        let config = parse(
            r#"
            [suites.unit]
            include = ["src/**/*.spec.luau"]

            [settings]
            backend = "lute"
            "#,
        );
        assert_eq!(config.suites[0].backend, BackendKind::Lute);
    }

    #[test]
    fn studio_executable_is_parsed_and_defaults_to_none() {
        let config = parse(
            r#"
            [suites.unit]
            include = ["src/**/*.spec.luau"]

            [studio]
            executable = "C:/Tools/RobloxStudioBeta.exe"
            "#,
        );
        assert_eq!(
            config.studio_executable.as_deref(),
            Some("C:/Tools/RobloxStudioBeta.exe")
        );
        let config = parse(
            r#"
            [suites.unit]
            include = ["src/**/*.spec.luau"]
            "#,
        );
        assert_eq!(config.studio_executable, None);
    }

    #[test]
    fn gargantuan_backend_and_binary_are_parsed() {
        let config = parse(
            r#"
            [suites.engine-gg]
            include = ["tests/gg/**/*.spec.luau"]
            backend = "gargantuan"
            default = false

            [gargantuan]
            binary = "vendor/gargantuan/build/gargantuan"
            "#,
        );
        assert_eq!(config.suites[0].backend, BackendKind::Gargantuan);
        assert!(!config.suites[0].default_enabled);
        assert_eq!(
            config.gargantuan_binary.as_deref(),
            Some("vendor/gargantuan/build/gargantuan")
        );
        let config = parse(
            r#"
            [suites.unit]
            include = ["src/**/*.spec.luau"]
            "#,
        );
        assert_eq!(config.gargantuan_binary, None);
    }

    #[test]
    fn gargantuan_table_keys_are_checked() {
        let table: toml::Table = toml::from_str(
            r#"
            [gargantuan]
            binary = "x"
            executable = "y"
            "#,
        )
        .unwrap();
        assert_eq!(
            unknown_keys(&table),
            vec!["gargantuan.executable".to_string()]
        );
    }

    #[test]
    fn studio_table_keys_are_checked() {
        let table: toml::Table = toml::from_str(
            r#"
            [studio]
            excutable = "x"
            "#,
        )
        .unwrap();
        assert_eq!(unknown_keys(&table), vec!["studio.excutable".to_string()]);
    }

    /// A typo'd key parses fine and does nothing, which is the failure mode
    /// worth naming: `bakcend` runs the suite on native, `deafult` leaves a
    /// cloud suite enabled, and neither looks wrong.
    #[test]
    fn unknown_keys_are_tolerated_but_named() {
        let table: toml::Table = toml::from_str(
            r#"
            bakcend = "lune"

            [suites.engine]
            include = ["tests/engine/**"]
            deafult = false

            [suites.engine.place]
            univese_id = 1

            [settings]
            timeout_ms = 1000
            wrokers = 4

            [coverage]
            mim = 80
            "#,
        )
        .unwrap();
        let found = unknown_keys(&table);
        assert_eq!(
            found,
            [
                "bakcend",
                "settings.wrokers",
                "coverage.mim",
                "suites.engine.deafult",
                "suites.engine.place.univese_id",
            ]
        );
        assert_eq!(
            unknown_keys_message(&found, Path::new("lest.toml")),
            "ignoring unrecognized keys in lest.toml: bakcend, settings.wrokers, coverage.mim, \
             suites.engine.deafult, suites.engine.place.univese_id"
        );
        assert_eq!(
            unknown_keys_message(&["bakcend".to_string()], Path::new("lest.toml")),
            "ignoring unrecognized key in lest.toml: bakcend"
        );
        let valid: toml::Table = toml::from_str(
            r#"
            [suites.unit]
            include = ["src/**"]
            backend = "lune"
            default = false

            [suites.unit.place]
            universe_id = 1
            place_id = 2

            [place]
            universe_id = 1
            place_id = 2
            rojo = "default.project.json"

            [settings]
            backend = "native"
            timeout_ms = 1
            workers = 0
            core = "luau/core"

            [coverage]
            include = ["src/**"]
            exclude = []
            min = 0
            "#,
        )
        .unwrap();
        assert!(unknown_keys(&valid).is_empty());
    }

    #[test]
    fn cloud_ids_inherit_top_level_and_suite_overrides_win() {
        let config = parse(
            r#"
            [place]
            universe_id = 10469641725
            place_id = "102831964562199"

            [suites.engine]
            include = ["tests/engine/**"]
            backend = "cloud"
            default = false

            [suites.other]
            include = ["tests/other/**"]
            backend = "cloud"

            [suites.other.place]
            place_id = "999"
            "#,
        );
        let engine = config.suites.iter().find(|s| s.name == "engine").unwrap();
        assert_eq!(
            engine.place.universe_id.as_ref().map(RobloxId::as_str),
            Some("10469641725")
        );
        assert_eq!(
            engine.place.place_id.as_ref().map(RobloxId::as_str),
            Some("102831964562199")
        );

        let other = config.suites.iter().find(|s| s.name == "other").unwrap();
        assert_eq!(
            other.place.universe_id.as_ref().map(RobloxId::as_str),
            Some("10469641725")
        );
        assert_eq!(
            other.place.place_id.as_ref().map(RobloxId::as_str),
            Some("999")
        );
    }

    #[test]
    fn empty_include_is_rejected() {
        let raw: RawConfig = toml::from_str(
            r#"
            [suites.unit]
            include = []
            "#,
        )
        .unwrap();
        assert!(resolve_raw(raw).is_err());
    }
}
