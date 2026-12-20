//! Require resolution for lest: given (requiring file, require argument),
//! produce a filesystem path or a terminal builtin.
//!
//! Phase 1 covers string requires: `./` and `../` relative paths with the
//! Luau extension and `init.luau` conventions, plus the terminal runtime
//! builtins `@lune/*` and `@lute/*`, which are never resolved to disk — the
//! native backend refuses them with a pointer to the right backend, and the
//! spawned backends pass them straight through to the real runtime.
//! Aliases resolve here too, from either config format the Luau ecosystem
//! uses: `.luaurc` (JSONC-lenient) or `.config.luau` (a Luau file returning
//! the config table, per the accepted RFC, evaluated in an isolated embedded
//! VM). `@self` requires as well. Rojo project
//! mapping (phase 4, [`VirtualDataModel`]) turns a `default.project.json` into
//! a bidirectional filesystem ↔ DataModel map for the cloud backend; the pesde
//! lockfile walk arrives in a later phase.
//!
//! # Cache-key case policy
//!
//! Module paths double as cache keys, so two spellings of the same file must
//! collapse to one key. On case-insensitive hosts (Windows, macOS) keys are
//! case-folded to lowercase, so `require("./Utils")` and `require("./utils")`
//! land on the same key as the on-disk `utils.luau`. See [`normalize`] and
//! [`cache_key_path`].
//!
//! # Why this module allows dead code
//!
//! Resolution is a self-contained unit with a complete public API, exercised
//! end to end by its own tests and kept importing nothing from the rest of the
//! crate — extracting it into its own crate stays a directory move plus a
//! manifest. Some of that API has no caller in the CLI *yet* (parts of
//! [`VirtualDataModel`] beyond the cloud bundler's mapping queries), and some
//! exists for callers rather than for us ([`cache_key`], [`content_hash`]).
//! Trimming to only what `main` reaches today would make the boundary a
//! fiction, so the lint is off here and nowhere else.

#![allow(dead_code)]

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

/// Whether the host filesystem treats paths case-insensitively. Cache keys are
/// case-folded on such hosts so differently-cased spellings share one key.
const CASE_INSENSITIVE: bool = cfg!(any(target_os = "windows", target_os = "macos"));

/// A spawned runtime whose builtin modules are terminal requires.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Runtime {
    Lune,
    Lute,
    Zune,
}

impl fmt::Display for Runtime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Runtime::Lune => write!(f, "lune"),
            Runtime::Lute => write!(f, "lute"),
            Runtime::Zune => write!(f, "zune"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolved {
    /// A module on disk, as a normalized (and, on case-insensitive hosts,
    /// case-folded) absolute path.
    File(PathBuf),
    /// A runtime builtin (`@lune/*`, `@lute/*`): terminal, never on disk.
    Builtin { runtime: Runtime, module: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolveError {
    /// Bare names like `require("foo")` — not valid Luau string requires.
    UnsupportedSpec {
        spec: String,
    },
    /// An `@` alias that is neither a runtime builtin, `@self`, nor defined
    /// in any `.luaurc` or `.config.luau` up the directory tree.
    UnknownAlias {
        spec: String,
    },
    /// `@self` used from a non-init module, or a bare `@self` (a module cannot
    /// require itself). `@self` is only meaningful as `@self/<module>` from an
    /// `init.luau`/`init.lua` reaching its own directory's siblings.
    InvalidSelf {
        spec: String,
    },
    /// `@game` or an alias targeting `@game/...` was used without a Rojo
    /// project configured via `[place] rojo`.
    GameAliasWithoutProject {
        spec: String,
    },
    /// A `@game/...` path was malformed, climbed above the DataModel root,
    /// did not exist in the Rojo project, or did not point at a `ModuleScript`
    /// backed by a file on disk.
    InvalidGamePath {
        spec: String,
        reason: String,
    },
    /// An alias config (`.luaurc` or `.config.luau`) on the lookup path could
    /// not be read, parsed, or evaluated — or a directory holds both, which
    /// the Luau config RFC forbids.
    AliasConfig {
        path: PathBuf,
        message: String,
    },
    /// A rojo project file (`*.project.json`) could not be read or parsed.
    Project {
        path: PathBuf,
        message: String,
    },
    NotFound {
        spec: String,
        tried: Vec<PathBuf>,
    },
    /// A `./` require from an init module that found nothing beside the
    /// module's folder but would have found `suggestion` (`@self/...`) inside
    /// it — the pre-RFC reading of init-relative requires.
    InitRelative {
        spec: String,
        tried: Vec<PathBuf>,
        suggestion: String,
    },
}

impl fmt::Display for ResolveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ResolveError::UnsupportedSpec { spec } => write!(
                f,
                "cannot resolve require(\"{spec}\"): require paths must start with \"./\", \"../\", or an \"@\" alias"
            ),
            ResolveError::UnknownAlias { spec } => write!(
                f,
                "cannot resolve require(\"{spec}\"): unknown alias — not a runtime builtin (@lune/*, @lute/*, @zune/*), not @self, and no `.luaurc` or `.config.luau` up the tree defines it"
            ),
            ResolveError::InvalidSelf { spec } => write!(
                f,
                "cannot resolve require(\"{spec}\"): `@self` is only valid as `@self/<module>` from within an init module"
            ),
            ResolveError::GameAliasWithoutProject { spec } => write!(
                f,
                "cannot resolve require(\"{spec}\"): `@game` requires a Rojo project file — set `[place] rojo = \"default.project.json\"` in lest.toml"
            ),
            ResolveError::InvalidGamePath { spec, reason } => {
                write!(f, "cannot resolve require(\"{spec}\"): {reason}")
            }
            ResolveError::AliasConfig { path, message } => {
                write!(f, "cannot read aliases from {}: {message}", path.display())
            }
            ResolveError::Project { path, message } => {
                write!(f, "cannot read rojo project {}: {message}", path.display())
            }
            ResolveError::NotFound { spec, tried } => {
                write!(f, "cannot resolve require(\"{spec}\"): no file at")?;
                for path in tried {
                    write!(f, "\n  {}", path.display())?;
                }
                Ok(())
            }
            ResolveError::InitRelative {
                spec,
                tried,
                suggestion,
            } => {
                write!(f, "cannot resolve require(\"{spec}\"): no file at")?;
                for path in tried {
                    write!(f, "\n  {}", path.display())?;
                }
                write!(
                    f,
                    "\nan init module stands for its folder, so `./` resolves beside the folder, \
                     not inside it — use require(\"{suggestion}\") to reach a file inside"
                )
            }
        }
    }
}

impl std::error::Error for ResolveError {}

/// Returns the runtime whose builtin namespace `spec` belongs to, if any.
/// Matched case-insensitively per the require-by-string RFC.
pub fn builtin_runtime(spec: &str) -> Option<Runtime> {
    let lower = spec.to_ascii_lowercase();
    if lower == "@lune" || lower.starts_with("@lune/") {
        Some(Runtime::Lune)
    } else if lower == "@lute" || lower.starts_with("@lute/") {
        Some(Runtime::Lute)
    } else if lower == "@zune" || lower.starts_with("@zune/") {
        Some(Runtime::Zune)
    } else {
        None
    }
}

/// Resolves a require argument relative to the file containing the require.
/// `requiring_file` must be an absolute path.
///
/// This is the uncached convenience form: each call builds (and discards) a
/// fresh [`Resolver`], so every `@alias` require re-walks and re-parses
/// `.luaurc` files. Callers that resolve many requires against one filesystem
/// state — a VM's `require`, a graph build, a bundle — should hold a
/// [`Resolver`] for that lifetime instead.
pub fn resolve(requiring_file: &Path, spec: &str) -> Result<Resolved, ResolveError> {
    Resolver::new().resolve(requiring_file, spec)
}

/// The parsed alias table of one directory's config (`.luaurc` or
/// `.config.luau`): alias names lowercased for the RFC's case-insensitive
/// matching. `None` means the directory has neither file; a parse or
/// evaluation failure is memoized too, so a broken file is read once and
/// reported on every resolution that reaches it.
type DirAliases = Option<Result<HashMap<String, String>, ResolveError>>;

/// Memoized resolution state, scoped to one "run" of resolution work: a native
/// VM's lifetime, one dependency-graph build, one cloud bundle.
///
/// Without it, every `@alias` require performs an upward directory walk with a
/// per-level `.luaurc` probe plus a full read-and-parse of each config it finds
/// — file IO multiplied by requires and directory depth on every watch
/// rebuild, against a sub-500ms watch target. The cache is deliberately *not*
/// process-global: it holds no invalidation hook, so its correctness comes
/// from being discarded with its owner (watch mode already re-runs — with
/// fresh resolvers — when a `.luaurc` changes).
#[derive(Debug, Default)]
pub struct Resolver {
    /// Normalized directory → its alias table (see [`DirAliases`]).
    aliases: RefCell<HashMap<PathBuf, DirAliases>>,
    /// Queried path → its canonical cache key, memoizing the
    /// `fs::canonicalize` syscall behind [`cache_key_path`].
    canonical: RefCell<HashMap<PathBuf, PathBuf>>,
    /// Optional Rojo project mapping used to resolve `@game/...` requires (and
    /// `.luaurc`/`.config.luau` aliases whose target begins with `@game`).
    place: Option<Result<Arc<VirtualDataModel>, ResolveError>>,
}

impl Resolver {
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a resolver backed by a parsed Rojo project for `@game/...`
    /// resolution.
    pub fn with_place(place: Arc<VirtualDataModel>) -> Self {
        Self {
            place: Some(Ok(place)),
            ..Self::default()
        }
    }

    /// Creates a resolver with an optional (possibly deferred-error) Rojo
    /// project load result. A load error is only surfaced when a require
    /// actually touches `@game/...`.
    pub fn with_place_result(place: Option<Result<Arc<VirtualDataModel>, ResolveError>>) -> Self {
        Self {
            place,
            ..Self::default()
        }
    }

    /// Resolves a require argument relative to the file containing the
    /// require, memoizing `.luaurc` lookups. `requiring_file` must be an
    /// absolute path.
    pub fn resolve(&self, requiring_file: &Path, spec: &str) -> Result<Resolved, ResolveError> {
        if let Some(runtime) = builtin_runtime(spec) {
            return Ok(Resolved::Builtin {
                runtime,
                module: spec.to_string(),
            });
        }

        // `@self` names the requiring module's own directory. It is only
        // meaningful from an init module reaching its siblings
        // (`@self/sibling`); anything else is an error rather than a
        // surprising self-cycle. See `resolve_self`.
        let spec_lower = spec.to_ascii_lowercase();
        if spec_lower == "@self" || spec_lower.starts_with("@self/") {
            return resolve_self(requiring_file, spec);
        }

        if is_game_spec(spec) {
            if self.place.is_some() {
                return self.resolve_game(spec, spec);
            }
            return match self.resolve_alias(requiring_file, spec) {
                Err(ResolveError::UnknownAlias { .. }) => {
                    Err(ResolveError::GameAliasWithoutProject {
                        spec: spec.to_string(),
                    })
                }
                other => other,
            };
        }

        if spec.starts_with('@') {
            return self.resolve_alias(requiring_file, spec);
        }

        if !(spec.starts_with("./") || spec.starts_with("../")) {
            return Err(ResolveError::UnsupportedSpec {
                spec: spec.to_string(),
            });
        }

        // An init module stands for its folder (Luau's "abstract module paths
        // and init.luau" RFC, matching Rojo/Roblox), so its relative requires
        // resolve from the folder's parent; `@self/` reaches inside.
        let dir = requiring_file.parent().unwrap_or_else(|| Path::new("."));
        if !is_init_module(requiring_file) {
            return resolve_target(spec, &normalize(&dir.join(spec)));
        }
        let base = dir.parent().unwrap_or(dir);
        match resolve_target(spec, &normalize(&base.join(spec))) {
            // Pre-RFC Luau resolved `./` from the init module's own folder.
            // When that old reading would have found a file, say how to spell
            // it now instead of leaving a bare candidate list.
            Err(ResolveError::NotFound { spec, tried }) => {
                let inner = spec
                    .strip_prefix("./")
                    .filter(|rest| resolve_target(&spec, &normalize(&dir.join(rest))).is_ok());
                match inner {
                    Some(rest) => Err(ResolveError::InitRelative {
                        suggestion: format!("@self/{rest}"),
                        spec,
                        tried,
                    }),
                    None => Err(ResolveError::NotFound { spec, tried }),
                }
            }
            other => other,
        }
    }

    /// Config aliases: walks up from the requiring file's directory; the
    /// nearest config defining the alias wins, and its value is a path
    /// relative to that config's own directory (per the require-by-string
    /// RFC). Missing keys fall through to ancestor configs by continuing the
    /// walk. Alias names are matched case-insensitively (the RFC treats them
    /// so).
    fn resolve_alias(&self, requiring_file: &Path, spec: &str) -> Result<Resolved, ResolveError> {
        let body = &spec[1..];
        let (alias, rest) = match body.split_once('/') {
            Some((alias, rest)) => (alias, Some(rest)),
            None => (body, None),
        };

        let mut dir = requiring_file.parent();
        while let Some(current) = dir {
            if let Some(value) = self.alias_in(current, alias)? {
                if is_game_spec(&value) {
                    let trimmed = value.trim_end_matches('/');
                    return match rest {
                        Some(rest) => {
                            if rest.starts_with('/')
                                || rest.starts_with('\\')
                                || Path::new(rest).is_absolute()
                            {
                                return Err(ResolveError::UnsupportedSpec {
                                    spec: spec.to_string(),
                                });
                            }
                            self.resolve_game(spec, &format!("{trimmed}/{rest}"))
                        }
                        None => self.resolve_game(spec, trimmed),
                    };
                }
                let base = normalize(&current.join(&value));
                let target = match rest {
                    Some(rest) => {
                        if rest.starts_with('/') || rest.starts_with('\\') {
                            return Err(ResolveError::UnsupportedSpec {
                                spec: spec.to_string(),
                            });
                        }
                        let joined = base.join(rest);
                        if Path::new(rest).is_absolute() {
                            return Err(ResolveError::UnsupportedSpec {
                                spec: spec.to_string(),
                            });
                        }
                        normalize(&joined)
                    }
                    None => base,
                };
                return resolve_target(spec, &target);
            }
            dir = current.parent();
        }
        Err(ResolveError::UnknownAlias {
            spec: spec.to_string(),
        })
    }

    /// Looks `alias` up in `dir`'s config (`.luaurc` or `.config.luau`),
    /// reading and parsing (or evaluating) the file at most once per resolver
    /// lifetime. `Ok(None)` means "keep walking up": either no config here,
    /// or one that does not define the alias. A directory holding both files
    /// is an error per the Luau config RFC — silently preferring one would
    /// have lest resolve differently from every RFC-conforming tool.
    fn alias_in(&self, dir: &Path, alias: &str) -> Result<Option<String>, ResolveError> {
        let key = normalize(dir);
        let mut cache = self.aliases.borrow_mut();
        let entry = cache.entry(key).or_insert_with(|| {
            let luaurc = dir.join(".luaurc");
            let config_luau = dir.join(".config.luau");
            match (luaurc.is_file(), config_luau.is_file()) {
                (false, false) => None,
                (true, true) => Some(Err(ResolveError::AliasConfig {
                    path: config_luau,
                    message: "this directory holds both `.luaurc` and `.config.luau`, which \
                              the Luau config RFC forbids — keep one"
                        .to_string(),
                })),
                (true, false) => Some(parse_luaurc_aliases(&luaurc)),
                (false, true) => Some(cached_config_luau_aliases(&config_luau)),
            }
        });
        match entry {
            None => Ok(None),
            Some(Err(err)) => Err(err.clone()),
            Some(Ok(aliases)) => Ok(aliases.get(&alias.to_lowercase()).cloned()),
        }
    }

    /// Resolves a `@game/...` path against the configured Rojo project.
    fn resolve_game(&self, original_spec: &str, game_spec: &str) -> Result<Resolved, ResolveError> {
        let dm = match &self.place {
            None => {
                return Err(ResolveError::GameAliasWithoutProject {
                    spec: original_spec.to_string(),
                });
            }
            Some(Err(err)) => return Err(err.clone()),
            Some(Ok(dm)) => dm,
        };
        let segments = parse_game_segments(original_spec, game_spec)?;
        let Some(node) = dm.node_at(&segments) else {
            return Err(ResolveError::InvalidGamePath {
                spec: original_spec.to_string(),
                reason: format!(
                    "no instance at `{}` in the Rojo project",
                    segments.join(".")
                ),
            });
        };
        if node.class_name != "ModuleScript" {
            return Err(ResolveError::InvalidGamePath {
                spec: original_spec.to_string(),
                reason: format!(
                    "`{}` is a {}, not a ModuleScript",
                    segments.join("."),
                    node.class_name
                ),
            });
        }
        match &node.source {
            Some(path) if path.is_file() => Ok(Resolved::File(normalize(path))),
            Some(path) => Err(ResolveError::NotFound {
                spec: original_spec.to_string(),
                tried: vec![normalize(path)],
            }),
            None => Err(ResolveError::InvalidGamePath {
                spec: original_spec.to_string(),
                reason: format!("`{}` has no backing file on disk", segments.join(".")),
            }),
        }
    }

    /// [`cache_key_path`] with the `fs::canonicalize` syscall memoized per
    /// resolver lifetime — graph builds and watch queries otherwise pay it
    /// once per edge.
    pub fn cache_key_path(&self, path: &Path) -> PathBuf {
        if let Some(known) = self.canonical.borrow().get(path) {
            return known.clone();
        }
        let key = cache_key_path(path);
        self.canonical
            .borrow_mut()
            .insert(path.to_path_buf(), key.clone());
        key
    }
}

fn is_game_spec(spec: &str) -> bool {
    spec.eq_ignore_ascii_case("@game")
        || (spec.len() >= 6 && spec[..6].eq_ignore_ascii_case("@game/"))
}

fn parse_game_segments(original_spec: &str, game_spec: &str) -> Result<Vec<String>, ResolveError> {
    if game_spec.len() <= 6 || !game_spec[..6].eq_ignore_ascii_case("@game/") {
        return Err(ResolveError::InvalidGamePath {
            spec: original_spec.to_string(),
            reason: "`@game` must name a ModuleScript path, e.g. `@game/ReplicatedStorage/Module`"
                .to_string(),
        });
    }
    let rest = &game_spec[6..];
    if rest.is_empty() || rest.starts_with('/') || rest.ends_with('/') || rest.contains('\\') {
        return Err(ResolveError::InvalidGamePath {
            spec: original_spec.to_string(),
            reason: format!("malformed `@game` path `{game_spec}`"),
        });
    }
    let mut segments = Vec::new();
    for part in rest.split('/') {
        if part.is_empty() {
            return Err(ResolveError::InvalidGamePath {
                spec: original_spec.to_string(),
                reason: format!("malformed `@game` path `{game_spec}`"),
            });
        }
        match part {
            "." => {}
            ".." => {
                if segments.pop().is_none() {
                    return Err(ResolveError::InvalidGamePath {
                        spec: original_spec.to_string(),
                        reason: "path climbs above the DataModel root".to_string(),
                    });
                }
            }
            seg => segments.push(seg.to_string()),
        }
    }
    if segments.is_empty() {
        return Err(ResolveError::InvalidGamePath {
            spec: original_spec.to_string(),
            reason: "`@game` must name a ModuleScript path, e.g. `@game/ReplicatedStorage/Module`"
                .to_string(),
        });
    }
    Ok(segments)
}

/// `@self`: valid only as `@self/<module>` from an init module, resolving the
/// remainder against the init module's own directory. A bare `@self`, or any
/// `@self` from a non-init file, is a self-require and errors.
///
/// "Init module" here means `init.luau`/`init.lua` only. Rojo's extra forms
/// (`init.server.luau`, `init.client.luau`) are a place-*building* concept —
/// they promote a directory to a `Script`/`LocalScript` instance — and are not
/// modules a string require can reach, so they are deliberately not recognized
/// here. See [`INIT_SCRIPT_NAMES`], which is the rojo-side list.
fn resolve_self(requiring_file: &Path, spec: &str) -> Result<Resolved, ResolveError> {
    if !is_init_module(requiring_file) {
        return Err(ResolveError::InvalidSelf {
            spec: spec.to_string(),
        });
    }
    let rest = if spec.len() > 6 && spec[..6].eq_ignore_ascii_case("@self/") {
        &spec[6..]
    } else {
        // Bare `@self` from an init module would require the init file itself.
        return Err(ResolveError::InvalidSelf {
            spec: spec.to_string(),
        });
    };
    if rest.is_empty()
        || rest == "."
        || rest.starts_with('/')
        || rest.starts_with('\\')
        || Path::new(rest).is_absolute()
    {
        return Err(ResolveError::InvalidSelf {
            spec: spec.to_string(),
        });
    }
    let base = requiring_file.parent().unwrap_or_else(|| Path::new("."));
    let target = normalize(&base.join(rest));
    resolve_target(spec, &target)
}

/// Whether `path` is an `init.luau`/`init.lua` module, which stands for its
/// directory. See [`resolve_self`] for why Rojo's `init.server`/`init.client`
/// forms are excluded.
fn is_init_module(path: &Path) -> bool {
    let has_luau_ext = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("luau") || ext.eq_ignore_ascii_case("lua"));
    has_luau_ext
        && path
            .file_stem()
            .and_then(|s| s.to_str())
            .is_some_and(|stem| stem.eq_ignore_ascii_case("init"))
}

/// Reads and parses one `.luaurc`'s alias table, lowercasing alias names for
/// the RFC's case-insensitive matching. Two keys that fold to the same name
/// keep the first (matching the pre-memoization "first match wins" scan).
fn parse_luaurc_aliases(path: &Path) -> Result<HashMap<String, String>, ResolveError> {
    let text = std::fs::read_to_string(path).map_err(|e| ResolveError::AliasConfig {
        path: path.to_path_buf(),
        message: e.to_string(),
    })?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let value: serde_json::Value =
        serde_json::from_str(&sanitize_luaurc(text)).map_err(|e| ResolveError::AliasConfig {
            path: path.to_path_buf(),
            message: e.to_string(),
        })?;
    let mut aliases = HashMap::new();
    if let Some(map) = value.get("aliases").and_then(|aliases| aliases.as_object()) {
        for (name, target) in map {
            let Some(target) = target.as_str() else {
                return Err(ResolveError::AliasConfig {
                    path: path.to_path_buf(),
                    message: format!("alias \"{name}\" must be a string"),
                });
            };
            aliases
                .entry(name.to_lowercase())
                .or_insert_with(|| target.to_string());
        }
    }
    Ok(aliases)
}

/// The RFC's default budget for evaluating a `.config.luau`. Generous for a
/// config file; the ceiling exists because the format is real Luau and a
/// stray `while true do end` must not hang every resolution forever.
const CONFIG_LUAU_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// [`eval_config_luau_aliases`] behind a process-wide memo keyed by
/// normalized path and invalidated by mtime. Resolvers are deliberately
/// short-lived (native builds one per spec VM), which is fine for reading
/// `.luaurc` but would boot a config VM per spec per directory here — and a
/// config that exhausts its time budget would then cost that budget times
/// the spec count. The mtime check keeps watch mode honest: an edited config
/// re-evaluates on the next pass, which builds fresh Resolvers but shares
/// this cache.
fn cached_config_luau_aliases(path: &Path) -> Result<HashMap<String, String>, ResolveError> {
    use std::sync::{LazyLock, Mutex};
    use std::time::SystemTime;

    const MAX_CONFIG_CACHE_ENTRIES: usize = 256;
    type Stamp = (Option<SystemTime>, Option<u64>);
    type Cache = HashMap<PathBuf, (Stamp, Result<HashMap<String, String>, ResolveError>)>;
    static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(Default::default);

    let key = normalize(path);
    let stamp = std::fs::metadata(path)
        .ok()
        .map(|m| (m.modified().ok(), Some(m.len())))
        .unwrap_or((None, None));
    {
        let cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((cached_stamp, result)) = cache.get(&key)
            && *cached_stamp == stamp
        {
            return result.clone();
        }
    }
    // Evaluate outside the global lock so one slow config cannot block other threads.
    let result = eval_config_luau_aliases(path, CONFIG_LUAU_TIMEOUT);
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if cache.len() >= MAX_CONFIG_CACHE_ENTRIES && !cache.contains_key(&key) {
        cache.clear();
    }
    cache.insert(key, (stamp, result.clone()));
    result
}

/// Evaluates one `.config.luau` and extracts its alias table
/// (`config.luau.aliases`, per the Luau config RFC), lowercasing alias names
/// for the same case-insensitive matching `.luaurc` gets.
///
/// The RFC's evaluation model, followed here: the file is real Luau, run "in
/// an isolated Luau VM with only the standard libraries enabled" — so
/// computed configs work, but there is no `require`, no filesystem, and no
/// escape hatch. The VM is fresh per file, sandboxed, memory-capped, and
/// interrupt-bounded by `timeout`; it is discarded as soon as the table is
/// read. Evaluating project-authored code at resolution time is not a new
/// trust boundary — lest exists to run the project's own test code.
fn eval_config_luau_aliases(
    path: &Path,
    timeout: std::time::Duration,
) -> Result<HashMap<String, String>, ResolveError> {
    use std::time::Instant;

    let fail = |message: String| ResolveError::AliasConfig {
        path: path.to_path_buf(),
        message,
    };

    let text = std::fs::read_to_string(path).map_err(|e| fail(e.to_string()))?;
    // Windows editors love UTF-8 BOMs; the Luau parser does not — same guard
    // module sources get in the native backend.
    let source = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let lua = mlua::Lua::new();
    lua.sandbox(true).map_err(|e| fail(e.to_string()))?;
    lua.set_memory_limit(64 * 1024 * 1024)
        .map_err(|e| fail(e.to_string()))?;
    let deadline = Instant::now() + timeout;
    lua.set_interrupt(move |_| {
        if Instant::now() >= deadline {
            return Err(mlua::Error::RuntimeError(
                "config evaluation exceeded its time budget".to_string(),
            ));
        }
        Ok(mlua::VmState::Continue)
    });

    // `@` marks the chunk name as a filename, so Luau renders positions as
    // `path:line:` and truncates long names at the head, keeping the file
    // name visible. The traceback is trimmed off the message: this error
    // reaches one-line diagnostics, and the trace is all inside the config
    // file the message already names.
    let value: mlua::Value = lua
        .load(source)
        .set_name(format!("@{}", path.display()))
        .eval()
        .map_err(|e| {
            let rendered = e.to_string();
            let message = rendered
                .split("\nstack traceback:")
                .next()
                .unwrap_or(&rendered);
            fail(message.trim_end().to_string())
        })?;
    let mlua::Value::Table(config) = value else {
        return Err(fail(
            "the file must return a table (`return { luau = { aliases = { … } } }`)".to_string(),
        ));
    };

    // Absent keys are valid configs with no aliases; wrongly-typed keys are
    // authoring mistakes worth naming, not silently empty alias sets.
    let mut aliases = HashMap::new();
    let luau: mlua::Value = config.get("luau").map_err(|e| fail(e.to_string()))?;
    let table = match luau {
        mlua::Value::Nil => return Ok(aliases),
        mlua::Value::Table(table) => table,
        other => {
            return Err(fail(format!(
                "the `luau` key must be a table, not {}",
                other.type_name()
            )));
        }
    };
    let raw: mlua::Value = table.get("aliases").map_err(|e| fail(e.to_string()))?;
    let map = match raw {
        mlua::Value::Nil => return Ok(aliases),
        mlua::Value::Table(map) => map,
        other => {
            return Err(fail(format!(
                "`luau.aliases` must be a table of string → string, not {}",
                other.type_name()
            )));
        }
    };
    let mut pairs: Vec<(String, String)> = Vec::new();
    map.for_each(|name: mlua::Value, target: mlua::Value| {
        if let (mlua::Value::String(name), mlua::Value::String(target)) = (name, target) {
            pairs.push((name.to_string_lossy(), target.to_string_lossy()));
        }
        Ok(())
    })
    .map_err(|e| fail(e.to_string()))?;
    // Luau table iteration is hash-ordered, so two names folding to the same
    // lowercase key would otherwise pick an arbitrary (if stable) winner.
    // Sorting first makes the rule deterministic and statable: the
    // lexicographically first original spelling wins. (`.luaurc` keeps
    // document order; a Luau table has no document order to keep.)
    pairs.sort();
    for (name, target) in pairs {
        aliases.entry(name.to_lowercase()).or_insert(target);
    }
    Ok(aliases)
}

/// Probes a resolved target path for an on-disk module. An explicit `.luau`/
/// `.lua` extension is accepted directly; otherwise the `init`/extension
/// candidates are tried in precedence order. Both the relative and alias
/// branches funnel through here so they treat explicit extensions alike, and
/// neither ever resolves a non-Luau file (`.json`, `.txt`) as a module.
fn resolve_target(spec: &str, target: &Path) -> Result<Resolved, ResolveError> {
    if let Some(ext) = target.extension().and_then(|e| e.to_str())
        && (ext.eq_ignore_ascii_case("luau") || ext.eq_ignore_ascii_case("lua"))
    {
        if target.is_file() {
            return Ok(Resolved::File(normalize(target)));
        }
        // An explicit Luau extension names exactly one file, so a miss is
        // final. Falling through to `candidates` would append *another*
        // extension and report `mod.luau.luau` / `mod.luau/init.luau` while
        // omitting the path the user actually typed — the least useful
        // possible error for the require they are debugging.
        return Err(ResolveError::NotFound {
            spec: spec.to_string(),
            tried: vec![target.to_path_buf()],
        });
    }
    let mut tried = Vec::new();
    for candidate in candidates(target) {
        if candidate.is_file() {
            return Ok(Resolved::File(normalize(&candidate)));
        }
        tried.push(candidate);
    }
    Err(ResolveError::NotFound {
        spec: spec.to_string(),
        tried,
    })
}

/// Luau's `.luaurc` parser is lenient: it allows `//` and `/* */` comments and
/// trailing commas that strict JSON rejects. This makes such a file parseable
/// by serde_json by stripping both.
///
/// Public because the CLI needs the same leniency when it edits a `.luaurc`
/// (`lest init`'s alias question) — and because a result that differs from the
/// input is exactly how it detects the comments it must not clobber.
pub fn sanitize_luaurc(text: &str) -> String {
    strip_trailing_commas(&strip_json_comments(text))
}

/// Removes `//` and `/* */` comments outside of strings.
///
/// Decoding is per-`char`, never per-byte: `bytes[i] as char` would reinterpret
/// each byte of a multi-byte UTF-8 sequence as a Latin-1 code point, so `é`
/// came back as `Ã©`. That corrupts alias paths, mojibakes rojo project files,
/// and — because `lest init` detects comments by asking whether sanitizing
/// changed the text — made any comment-free `.luaurc` holding one non-ASCII
/// character (or a BOM) look like it had comments. Byte-wise scanning is kept
/// only where the byte is necessarily ASCII (`/`, `*`, `\n`), which cannot
/// appear inside a multi-byte sequence.
fn strip_json_comments(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    let mut in_string = false;
    while i < bytes.len() {
        let c = text[i..].chars().next().expect("i is a char boundary");
        let width = c.len_utf8();
        if in_string {
            out.push(c);
            if c == '\\'
                && let Some(next) = text[i + width..].chars().next()
            {
                out.push(next);
                i += width + next.len_utf8();
                continue;
            }
            if c == '"' {
                in_string = false;
            }
            i += width;
        } else if c == '"' {
            in_string = true;
            out.push(c);
            i += width;
        } else if c == '/' && bytes.get(i + 1) == Some(&b'/') {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if c == '/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            let mut closed = false;
            while i + 1 < bytes.len() {
                if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    i += 2;
                    closed = true;
                    break;
                }
                if bytes[i] == b'\n' {
                    out.push('\n');
                }
                i += 1;
            }
            if !closed {
                i = bytes.len();
            }
        } else {
            out.push(c);
            i += width;
        }
    }
    out
}

/// Removes commas that immediately precede a `}` or `]` (ignoring whitespace),
/// outside of strings — the trailing commas Luau tolerates but JSON does not.
///
/// Per-`char` for the same reason as [`strip_json_comments`]: a byte-wise
/// `as char` mangles every non-ASCII character it copies through.
fn strip_trailing_commas(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    let mut in_string = false;
    while i < bytes.len() {
        let c = text[i..].chars().next().expect("i is a char boundary");
        let width = c.len_utf8();
        if in_string {
            out.push(c);
            if c == '\\'
                && let Some(next) = text[i + width..].chars().next()
            {
                out.push(next);
                i += width + next.len_utf8();
                continue;
            }
            if c == '"' {
                in_string = false;
            }
            i += width;
        } else if c == '"' {
            in_string = true;
            out.push(c);
            i += width;
        } else if c == ',' {
            let mut j = i + 1;
            while let Some(next) = text[j..].chars().next() {
                if !next.is_whitespace() {
                    break;
                }
                j += next.len_utf8();
            }
            if matches!(bytes.get(j), Some(b'}') | Some(b']')) {
                // Trailing comma: drop it.
                i += 1;
            } else {
                out.push(c);
                i += 1;
            }
        } else {
            out.push(c);
            i += width;
        }
    }
    out
}

/// Candidate order defines precedence: a sibling file beats a directory's
/// init module, and `.luau` beats `.lua`.
fn candidates(target: &Path) -> [PathBuf; 4] {
    [
        append_extension(target, "luau"),
        append_extension(target, "lua"),
        target.join("init.luau"),
        target.join("init.lua"),
    ]
}

/// The filenames rojo treats as a directory's own script — an `init.*` file
/// promotes its directory from a Folder to a script instance. Order is
/// precedence: `.luau` over `.lua`, plain module over server/client.
///
/// Used by the rojo directory walker ([`init_script_in_dir`]) only. String
/// requires deliberately recognize a *narrower* set: [`candidates`] probes just
/// `init.luau`/`init.lua`, because `init.server.luau`/`init.client.luau`
/// describe how a directory becomes a `Script`/`LocalScript` in a built place,
/// not a module another file can require. The two lists agree on the overlap
/// and are intentionally not shared.
const INIT_SCRIPT_NAMES: [&str; 6] = [
    "init.luau",
    "init.lua",
    "init.server.luau",
    "init.server.lua",
    "init.client.luau",
    "init.client.lua",
];

/// Appends an extension without clobbering dots already in the file name
/// (`./foo.config` must probe `foo.config.luau`, not `foo.luau`).
fn append_extension(path: &Path, ext: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".");
    os.push(ext);
    PathBuf::from(os)
}

/// Extracts the string literal from every `require("...")` in a source file.
/// Purely lexical — comments and dead code produce extra edges, dynamic
/// require arguments produce none — which errs on the side of re-running
/// more tests, exactly the right failure mode for watch mode. Also matches
/// the parenthesis-free `require "foo"` call form.
pub fn scan_requires(source: &str) -> Vec<String> {
    scan_requires_spanned(source)
        .into_iter()
        .map(|found| found.spec)
        .collect()
}

/// A require literal found by [`scan_requires_spanned`]: the spec string and
/// the 1-based line of the `require` keyword — the call site, so a literal
/// wrapped onto the next line still reports the line a reader would look at.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ScannedRequire {
    pub spec: String,
    pub line: usize,
}

/// [`scan_requires`] with source positions, for callers that turn a require
/// into a diagnostic (the cloud bundler warns on unresolvable literals) —
/// backed by the minimal Luau lexer in [`lexer`].
pub fn scan_requires_spanned(source: &str) -> Vec<ScannedRequire> {
    lexer::scan_requires_spanned(source)
}

/// Every file reachable from `entry` through resolvable string requires,
/// including `entry` itself. Builtins and unresolvable requires are ignored
/// (the spawned runtimes resolve their own world). This is the forward
/// closure; for watch-mode selection over many specs prefer
/// [`DependencyGraph`], which precomputes the inverse.
pub fn dependency_closure(entry: &Path) -> HashSet<PathBuf> {
    dependency_closure_all([entry])
}

/// The union of every entry's [`dependency_closure`], walked with one shared
/// visited set. Calling `dependency_closure` per entry re-reads and re-scans
/// every shared dependency once per entry; this reads each file exactly once,
/// which is what a caller enumerating a whole suite's sources wants.
///
/// Keys are [`normalize`]d, not [`cache_key_path`]ed — unlike
/// [`DependencyGraph`], whose canonicalized nodes are for identity comparison
/// rather than display. Callers that render these paths depend on that.
pub fn dependency_closure_all<I, P>(entries: I) -> HashSet<PathBuf>
where
    I: IntoIterator<Item = P>,
    P: AsRef<Path>,
{
    // One resolver for the whole walk, so shared `.luaurc` files are parsed
    // once instead of once per alias require encountered.
    let resolver = Resolver::new();
    let mut seen = HashSet::new();
    let mut queue: Vec<PathBuf> = entries
        .into_iter()
        .map(|entry| normalize(entry.as_ref()))
        .collect();
    while let Some(file) = queue.pop() {
        if !seen.insert(file.clone()) {
            continue;
        }
        let Ok(source) = std::fs::read_to_string(&file) else {
            continue;
        };
        for spec in scan_requires(&source) {
            if let Ok(Resolved::File(path)) = resolver.resolve(&file, &spec)
                && !seen.contains(&path)
            {
                queue.push(path);
            }
        }
    }
    seen
}

/// Lexically normalizes a path: removes `.` components, folds `..` into their
/// parent, and (on case-insensitive hosts) lowercases each component so
/// differently-cased spellings share one cache key. Purely textual — it never
/// touches the filesystem — so under symlinks it is not guaranteed to match
/// the real path; use [`cache_key_path`] when a symlink-stable key is needed.
///
/// A `..` that would escape an absolute path's root is dropped (clamped at the
/// root) rather than emitted, so a malformed `C:\..\b` never becomes a key.
pub fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    let mut poppable = 0usize;
    let mut has_root = false;
    for component in path.components() {
        match component {
            Component::Prefix(_) => out.push(fold_os(component.as_os_str())),
            Component::RootDir => {
                has_root = true;
                out.push(component.as_os_str());
            }
            Component::CurDir => {}
            Component::Normal(part) => {
                out.push(fold_os(part));
                poppable += 1;
            }
            Component::ParentDir => {
                if poppable > 0 {
                    out.pop();
                    poppable -= 1;
                } else if has_root {
                    // `..` above an absolute root is meaningless; clamp at root
                    // rather than emit a malformed `..`-above-root key.
                } else {
                    // `..` above a relative path's start is kept.
                    out.push("..");
                }
            }
        }
    }
    out
}

/// Case-folds a path component on case-insensitive hosts; a no-op elsewhere.
fn fold_os(part: &std::ffi::OsStr) -> std::ffi::OsString {
    if CASE_INSENSITIVE {
        std::ffi::OsString::from(part.to_string_lossy().to_lowercase())
    } else {
        part.to_os_string()
    }
}

/// Recovers a path's on-disk spelling on case-insensitive hosts by matching
/// each component case-insensitively against its parent's directory listing.
///
/// Identity and attribution are separate concerns: [`normalize`]'s case-folded
/// keys exist so two spellings of one file share a cache slot, but anything
/// *shown* to a user or matched against case-sensitive patterns — coverage
/// display paths, `[coverage] exclude` globs like `Packages/**` — needs the
/// file's actual spelling, and a folded key leaking into those silently stops
/// the globs matching. A component with no listing match (a deleted file, an
/// unreadable directory, an 8.3 short name) keeps the spelling it was given;
/// on case-sensitive hosts the path already *is* its spelling and is returned
/// unchanged.
pub fn on_disk_spelling(path: &Path) -> PathBuf {
    if !CASE_INSENSITIVE {
        return path.to_path_buf();
    }
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(name) => {
                let wanted = name.to_string_lossy().to_lowercase();
                let actual = std::fs::read_dir(&out).ok().and_then(|entries| {
                    entries
                        .filter_map(|entry| entry.ok())
                        .map(|entry| entry.file_name())
                        .find(|entry| entry.to_string_lossy().to_lowercase() == wanted)
                });
                match actual {
                    Some(actual) => out.push(actual),
                    None => out.push(name),
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// The canonical cache key for a module path: symlink-resolved where the file
/// exists on disk (via [`std::fs::canonicalize`]), then [`normalize`]d and
/// case-folded. Where the path does not exist, falls back to lexical
/// normalization — under symlinks such a key is only guaranteed canonical when
/// the file is present. This is the key [`DependencyGraph`] uses for nodes.
/// Strips the Windows verbatim drive prefix (`\\?\C:\...` -> `C:\...`) while
/// leaving UNC verbatim paths (`\\?\UNC\...`) intact so canonical paths match
/// lexical fallbacks for deleted files.
#[cfg(windows)]
fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\")
        && rest.len() >= 3
        && rest.as_bytes()[0].is_ascii_alphabetic()
        && rest.as_bytes()[1] == b':'
        && (rest.as_bytes()[2] == b'\\' || rest.as_bytes()[2] == b'/')
    {
        return PathBuf::from(rest);
    }
    path
}

pub fn cache_key_path(path: &Path) -> PathBuf {
    match std::fs::canonicalize(path) {
        #[cfg(windows)]
        Ok(real) => normalize(&strip_verbatim_prefix(real)),
        #[cfg(not(windows))]
        Ok(real) => normalize(&real),
        Err(_) => normalize(path),
    }
}

/// Deterministic 64-bit FNV-1a hash of `bytes`. Stable across runs and
/// platforms: identical input always yields the same value.
pub fn hash_bytes(bytes: &[u8]) -> u64 {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut hash = OFFSET;
    for &byte in bytes {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

/// Content hash of the file at `path` (FNV-1a over its bytes). Lets a
/// saved-but-unchanged file be told apart from a real edit: same content
/// always yields the same hash, so an invalidation can compare hashes instead
/// of trusting the filesystem's mtime.
pub fn content_hash(path: &Path) -> std::io::Result<u64> {
    let bytes = std::fs::read(path)?;
    Ok(hash_bytes(&bytes))
}

/// Cache key for a module: its [`cache_key_path`] paired with a
/// [`content_hash`] of the file's current bytes. A stored `(path, hash)` that
/// still matches means the file is unchanged; a differing hash means a real
/// edit even if the path is identical.
pub fn cache_key(path: &Path) -> std::io::Result<(PathBuf, u64)> {
    Ok((cache_key_path(path), content_hash(path)?))
}

/// A precomputed require graph over a set of spec files and their transitive
/// dependencies. Holds both forward edges (file → the files it requires) and
/// the inverted map (file → the files that directly require it), so
/// watch-mode / `--changed` selection is a walk of the precomputed inverse
/// rather than an O(specs × files) re-closure per query.
///
/// Nodes are keyed by [`cache_key_path`]. Runtime builtins (`@lune/*`,
/// `@lute/*`) are terminal and never appear as nodes. Cycles are handled
/// safely at both build and query time.
#[derive(Debug, Clone)]
pub struct DependencyGraph {
    root: PathBuf,
    /// file → the files it directly requires.
    forward: HashMap<PathBuf, HashSet<PathBuf>>,
    /// file → the files that directly require it (the inverted edges).
    reverse: HashMap<PathBuf, HashSet<PathBuf>>,
    /// the spec files this graph was built from (a subset of the nodes).
    specs: HashSet<PathBuf>,
}

impl DependencyGraph {
    /// Builds the graph by scanning each spec file's requires, resolving them,
    /// and following resolved file requires transitively. `root` is the project
    /// root (retained for context and future rojo/pesde resolution). Files that
    /// cannot be read, builtins, and unresolvable requires are skipped.
    pub fn build<I, P>(root: &Path, spec_files: I) -> Self
    where
        I: IntoIterator<Item = P>,
        P: AsRef<Path>,
    {
        Self::build_with_place(root, spec_files, None)
    }

    /// Builds the dependency graph with an optional Rojo project mapping so
    /// `@game/...` requires (and aliases targeting `@game/...`) are traced.
    pub fn build_with_place<I, P>(
        root: &Path,
        spec_files: I,
        place: Option<Arc<VirtualDataModel>>,
    ) -> Self
    where
        I: IntoIterator<Item = P>,
        P: AsRef<Path>,
    {
        // One resolver for the whole build: `.luaurc` parses and
        // `fs::canonicalize` calls are per-edge costs otherwise, and a graph
        // rebuild is on the watch-mode hot path.
        let resolver = Resolver::with_place_result(place.map(Ok));
        let mut forward: HashMap<PathBuf, HashSet<PathBuf>> = HashMap::new();
        let mut reverse: HashMap<PathBuf, HashSet<PathBuf>> = HashMap::new();
        let mut specs: HashSet<PathBuf> = HashSet::new();
        let mut visited: HashSet<PathBuf> = HashSet::new();
        let mut queue: VecDeque<PathBuf> = VecDeque::new();

        for spec in spec_files {
            let key = resolver.cache_key_path(spec.as_ref());
            specs.insert(key.clone());
            queue.push_back(key);
        }

        while let Some(file) = queue.pop_front() {
            if !visited.insert(file.clone()) {
                // Already expanded — cycle-safe.
                continue;
            }
            forward.entry(file.clone()).or_default();
            reverse.entry(file.clone()).or_default();

            let Ok(source) = std::fs::read_to_string(&file) else {
                continue;
            };
            for spec in scan_requires(&source) {
                if let Ok(Resolved::File(dep)) = resolver.resolve(&file, &spec) {
                    let dep_key = resolver.cache_key_path(&dep);
                    forward
                        .entry(file.clone())
                        .or_default()
                        .insert(dep_key.clone());
                    reverse
                        .entry(dep_key.clone())
                        .or_default()
                        .insert(file.clone());
                    if !visited.contains(&dep_key) {
                        queue.push_back(dep_key);
                    }
                }
            }
        }

        DependencyGraph {
            root: cache_key_path(root),
            forward,
            reverse,
            specs,
        }
    }

    /// The project root this graph was built for (as a cache-key path).
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The spec files this graph was built from.
    pub fn specs(&self) -> &HashSet<PathBuf> {
        &self.specs
    }

    /// Whether `path` is a node in the graph.
    pub fn contains(&self, path: &Path) -> bool {
        self.forward.contains_key(&cache_key_path(path))
    }

    /// The files `path` directly requires, if it is a node.
    pub fn dependencies(&self, path: &Path) -> Option<&HashSet<PathBuf>> {
        self.forward.get(&cache_key_path(path))
    }

    /// The files that directly require `path`, if it is a node.
    pub fn direct_dependents(&self, path: &Path) -> Option<&HashSet<PathBuf>> {
        self.reverse.get(&cache_key_path(path))
    }

    /// Given a set of changed files, returns the spec files transitively
    /// affected — every spec that requires a changed file (at any depth), plus
    /// any changed file that is itself a spec. This powers both watch-mode
    /// re-run selection and `--changed`. Walks only the precomputed inverse
    /// edges reachable from the changes; cycles are handled via a visited set.
    pub fn affected_specs<I, P>(&self, changed: I) -> HashSet<PathBuf>
    where
        I: IntoIterator<Item = P>,
        P: AsRef<Path>,
    {
        let mut affected: HashSet<PathBuf> = HashSet::new();
        let mut visited: HashSet<PathBuf> = HashSet::new();
        let mut queue: VecDeque<PathBuf> = VecDeque::new();

        for change in changed {
            queue.push_back(cache_key_path(change.as_ref()));
        }

        while let Some(file) = queue.pop_front() {
            if !visited.insert(file.clone()) {
                continue;
            }
            if self.specs.contains(&file) {
                affected.insert(file.clone());
            }
            if let Some(dependents) = self.reverse.get(&file) {
                for dependent in dependents {
                    if !visited.contains(dependent) {
                        queue.push_back(dependent.clone());
                    }
                }
            }
        }
        affected
    }
}

// ── Rojo project mapping (phase 4) ───────────────────────────────────────────
//
// A `default.project.json` describes how the filesystem maps into a Roblox
// DataModel tree. The cloud backend needs both directions: filesystem → the
// DataModel path a source file will occupy in the built place, and DataModel
// path → the file that backs an instance (for locating a module an
// instance-based require names). `VirtualDataModel` parses the project file,
// walks every `$path` directory once, and stores the resulting nodes with two
// lookup indexes so both directions are O(1).

/// One instance in the [`VirtualDataModel`]: where it lives in the DataModel,
/// its Roblox class, and the filesystem entry it is sourced from (if any).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataModelNode {
    /// DataModel path segments below the root `game`/`DataModel`, e.g.
    /// `["ReplicatedStorage", "Common", "Util"]`. The root itself is never a
    /// node; services are the shallowest nodes.
    pub path: Vec<String>,
    /// The Roblox class name: an explicit `$className`, a service class
    /// inferred from the service's own name, `Folder` for a plain directory, or
    /// the script class inferred from a file's extension (`ModuleScript`,
    /// `Script` for `*.server.*`, `LocalScript` for `*.client.*`).
    pub class_name: String,
    /// The filesystem entry backing this node: a script file for a module, the
    /// directory for a `Folder`, the `init.*` script for a directory promoted
    /// to a module, or `None` for a purely structural node (a service that only
    /// nests children). A missing `$path` target is still recorded so the
    /// intended mapping is visible.
    pub source: Option<PathBuf>,
}

impl DataModelNode {
    /// Whether this node is a Luau module on disk (a `.luau`/`.lua` source),
    /// i.e. something an instance-based `require` can resolve to.
    pub fn is_module(&self) -> bool {
        self.source.as_deref().is_some_and(is_script_file)
    }
}

/// A parsed rojo project file as a bidirectional filesystem ↔ DataModel map.
///
/// Build it with [`VirtualDataModel::from_project_file`] (reads
/// `default.project.json` from disk) or [`VirtualDataModel::from_json`] (parses
/// an in-memory string against a project root). Then query either direction:
/// [`datamodel_path`](Self::datamodel_path) maps a source file to its instance
/// path, [`filesystem_path`](Self::filesystem_path) maps an instance path back
/// to its file, and [`pairs`](Self::pairs) enumerates every mapping the cloud
/// backend assembles into a place.
///
/// Filesystem keys are canonicalized through [`cache_key_path`] so a query path
/// and the walked path collapse to one key regardless of case or 8.3 short
/// names on Windows. DataModel segments are matched exactly (Roblox instance
/// names are case-sensitive); use [`parse_datamodel_path`] to turn a
/// `"game.ReplicatedStorage.Common"` string into segments.
#[derive(Debug, Clone)]
pub struct VirtualDataModel {
    name: String,
    project_root: PathBuf,
    nodes: Vec<DataModelNode>,
    /// canonical filesystem key → index into `nodes`.
    by_fs: HashMap<PathBuf, usize>,
    /// DataModel path segments → index into `nodes`.
    by_dm: HashMap<Vec<String>, usize>,
}

impl VirtualDataModel {
    /// Parses the rojo project file at `project_file` (typically
    /// `default.project.json`), resolving `$path` entries relative to the file's
    /// own directory. Errors are [`ResolveError::Project`] for a missing or
    /// malformed file — never a panic.
    pub fn from_project_file(project_file: &Path) -> Result<Self, ResolveError> {
        let text = std::fs::read_to_string(project_file).map_err(|e| ResolveError::Project {
            path: project_file.to_path_buf(),
            message: e.to_string(),
        })?;
        let root = project_file
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        Self::from_json_at(&root, &text, project_file)
    }

    /// Parses project JSON held in memory, resolving `$path` entries relative to
    /// `project_root` (the directory the project file lives in). Useful for
    /// tests and for callers that already hold the file contents.
    pub fn from_json(project_root: &Path, json: &str) -> Result<Self, ResolveError> {
        Self::from_json_at(
            project_root,
            json,
            &project_root.join("default.project.json"),
        )
    }

    fn from_json_at(
        project_root: &Path,
        json: &str,
        error_path: &Path,
    ) -> Result<Self, ResolveError> {
        // Rojo project files are strict JSON, but tolerate the same comment /
        // trailing-comma leniency `.luaurc` gets — harmless and consistent.
        let json = json.strip_prefix('\u{feff}').unwrap_or(json);
        let value: serde_json::Value =
            serde_json::from_str(&sanitize_luaurc(json)).map_err(|e| ResolveError::Project {
                path: error_path.to_path_buf(),
                message: e.to_string(),
            })?;

        let name = value
            .get("name")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_string();

        let mut nodes = Vec::new();
        if let Some(tree) = value.get("tree") {
            // A missing `tree` yields an empty model rather than an error.
            walk_tree(tree, Vec::new(), project_root, &mut nodes)?;
        }

        let mut by_fs = HashMap::new();
        let mut by_dm = HashMap::new();
        for (index, node) in nodes.iter().enumerate() {
            if let Some(source) = &node.source {
                // Last writer wins on a collision (e.g. `foo.luau` beside a
                // `foo/` directory) — rojo would flag it; we stay total.
                by_fs.insert(cache_key_path(source), index);
            }
            by_dm.insert(node.path.clone(), index);
        }

        Ok(VirtualDataModel {
            name,
            project_root: cache_key_path(project_root),
            nodes,
            by_fs,
            by_dm,
        })
    }

    /// The project's `name` field (empty string if absent).
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The directory `$path` entries were resolved against (the project file's
    /// directory), as a canonical [`cache_key_path`].
    pub fn project_root(&self) -> &Path {
        &self.project_root
    }

    /// Every mapped instance, in walk order (services first, then their
    /// descendants depth-first).
    pub fn nodes(&self) -> &[DataModelNode] {
        &self.nodes
    }

    /// The DataModel path a source file occupies, or `None` if the file is not
    /// covered by any `$path` mapping. Accepts any spelling of the path — it is
    /// canonicalized to the same key the walk stored.
    pub fn datamodel_path(&self, fs_path: &Path) -> Option<&[String]> {
        self.by_fs
            .get(&cache_key_path(fs_path))
            .map(|&i| self.nodes[i].path.as_slice())
    }

    /// The filesystem entry backing a DataModel path, or `None` if no instance
    /// lives there or it is a structural node with no source. Segments are
    /// matched exactly.
    pub fn filesystem_path<S: AsRef<str>>(&self, dm_path: &[S]) -> Option<&Path> {
        let key: Vec<String> = dm_path.iter().map(|s| s.as_ref().to_string()).collect();
        self.by_dm
            .get(&key)
            .and_then(|&i| self.nodes[i].source.as_deref())
    }

    /// The node at a DataModel path, if one exists there.
    pub fn node_at<S: AsRef<str>>(&self, dm_path: &[S]) -> Option<&DataModelNode> {
        let key: Vec<String> = dm_path.iter().map(|s| s.as_ref().to_string()).collect();
        self.by_dm.get(&key).map(|&i| &self.nodes[i])
    }

    /// The node backed by a filesystem entry, if any.
    pub fn node_for_file(&self, fs_path: &Path) -> Option<&DataModelNode> {
        self.by_fs
            .get(&cache_key_path(fs_path))
            .map(|&i| &self.nodes[i])
    }

    /// Every `(datamodel_path, filesystem_path)` pair with a backing source, in
    /// node order. This is what the cloud backend walks to assemble the place —
    /// each file's destination instance and each folder's source directory.
    pub fn pairs(&self) -> impl Iterator<Item = (&[String], &Path)> {
        self.nodes.iter().filter_map(|node| {
            node.source
                .as_deref()
                .map(|source| (node.path.as_slice(), source))
        })
    }

    /// Resolves an instance-based require named by a DataModel path (e.g. the
    /// segments behind `require(game.ReplicatedStorage.Common.Util)`) to the
    /// module on disk. Mirrors [`resolve`]'s output ([`Resolved::File`]) so
    /// callers merge project and string requires into one graph. A path with no
    /// node, or one whose node is a folder rather than a module, is
    /// [`ResolveError::NotFound`].
    pub fn resolve<S: AsRef<str>>(&self, dm_path: &[S]) -> Result<Resolved, ResolveError> {
        let key: Vec<String> = dm_path.iter().map(|s| s.as_ref().to_string()).collect();
        let spec = key.join(".");
        match self.by_dm.get(&key).map(|&i| &self.nodes[i]) {
            Some(node) if node.is_module() => {
                // `is_module` guarantees a script source.
                Ok(Resolved::File(normalize(node.source.as_ref().unwrap())))
            }
            Some(node) => Err(ResolveError::NotFound {
                spec,
                tried: node.source.clone().into_iter().collect(),
            }),
            None => Err(ResolveError::NotFound {
                spec,
                tried: Vec::new(),
            }),
        }
    }
}

/// Splits a DataModel path string into segments, dropping a leading `game` or
/// `DataModel` root and empty parts. Accepts both `.` and `/` separators, so
/// `"game.ReplicatedStorage.Common"` and `"ReplicatedStorage/Common"` both
/// yield `["ReplicatedStorage", "Common"]`. The result feeds
/// [`VirtualDataModel::filesystem_path`], [`node_at`](VirtualDataModel::node_at),
/// and [`resolve`](VirtualDataModel::resolve).
pub fn parse_datamodel_path(path: &str) -> Vec<String> {
    let mut segments: Vec<String> = path
        .split(['.', '/'])
        .filter(|part| !part.is_empty())
        .map(str::to_string)
        .collect();
    if let Some(first) = segments.first()
        && (first.eq_ignore_ascii_case("game") || first.eq_ignore_ascii_case("DataModel"))
    {
        segments.remove(0);
    }
    segments
}

/// Recursively turns a project `tree` node into [`DataModelNode`]s. `segments`
/// is the DataModel path to `value` (empty at the root, which is never emitted).
/// Handles `$className`, `$path` (file vs directory vs missing), and structural
/// service/folder nodes, then recurses explicit child keys. A `$path` naming a
/// nested `*.project.json` is an error: lest does not compose sub-projects, and
/// silently mapping the project file itself as a `ModuleScript` was a wrong
/// node nothing would ever flag.
fn walk_tree(
    value: &serde_json::Value,
    segments: Vec<String>,
    project_root: &Path,
    out: &mut Vec<DataModelNode>,
) -> Result<(), ResolveError> {
    let Some(obj) = value.as_object() else {
        return Ok(());
    };
    let explicit_class = obj.get("$className").and_then(serde_json::Value::as_str);
    let path_val = obj.get("$path").and_then(|v| {
        v.as_str()
            .or_else(|| v.as_object().and_then(|o| o.get("optional")?.as_str()))
    });
    let is_optional_path = obj
        .get("$path")
        .and_then(serde_json::Value::as_object)
        .is_some_and(|o| o.contains_key("optional"));
    let is_root = segments.is_empty();

    if let Some(rel) = path_val {
        let fs = normalize(&project_root.join(rel));
        if is_optional_path && !fs.exists() {
            // Optional `$path` entries (Rojo 7.3+) are omitted when absent.
        } else if is_project_json(&fs) {
            return Err(ResolveError::Project {
                path: fs,
                message: "this `$path` names a nested rojo project file, which lest does not \
                          compose — point `$path` at the module or directory itself, or build \
                          the composed place with rojo first"
                    .to_string(),
            });
        } else if fs.is_dir() {
            let mut visited = HashSet::new();
            map_directory(&segments, &fs, explicit_class, &mut visited, 0, out);
        } else if !is_root {
            // A file `$path`, or a `$path` that does not exist on disk: record
            // the mapping so it is still visible either way. A *missing*
            // target keeps the filename heuristic (a name is all there is to
            // go on); an existing non-script file gets the class rojo would
            // give it, or is skipped explicitly when its class would need
            // parsing the file (`.rbxm` and friends) — never a bogus
            // `ModuleScript`.
            let inferred = if is_script_file(&fs) || !fs.exists() {
                Some(class_from_filename(&fs))
            } else {
                class_for_data_file(&fs)
            };
            let class = explicit_class
                .map(str::to_string)
                .or_else(|| inferred.map(str::to_string));
            if let Some(class) = class {
                out.push(DataModelNode {
                    path: segments.clone(),
                    class_name: class,
                    source: Some(fs),
                });
            }
        }
    } else if !is_root {
        // No `$path`: a structural node (a service at depth 1 or a Folder deeper down).
        let class = explicit_class.map(str::to_string).unwrap_or_else(|| {
            if segments.len() == 1 {
                segments[0].clone()
            } else {
                "Folder".to_string()
            }
        });
        out.push(DataModelNode {
            path: segments.clone(),
            class_name: class,
            source: None,
        });
    }

    for (key, child) in obj {
        if key.starts_with('$') {
            continue;
        }
        let mut child_segments = segments.clone();
        child_segments.push(key.clone());
        walk_tree(child, child_segments, project_root, out)?;
    }
    Ok(())
}

/// Maps a `$path` directory into the node at `segments` plus its descendants,
/// applying rojo's conventions: an `init.*` script promotes the directory to
/// that script (its siblings become children); otherwise the directory is a
/// `Folder`. Nested directories recurse; sibling `.luau`/`.lua` files become
/// script modules; everything else (`.rbxm`, `.json`, `.meta.json`, …) is
/// skipped for module mapping.
const MAX_PROJECT_DIR_DEPTH: usize = 64;

fn map_directory(
    segments: &[String],
    dir: &Path,
    explicit_class: Option<&str>,
    visited: &mut HashSet<PathBuf>,
    depth: usize,
    out: &mut Vec<DataModelNode>,
) {
    if depth >= MAX_PROJECT_DIR_DEPTH {
        return;
    }
    let dir_key = cache_key_path(dir);
    if !visited.insert(dir_key.clone()) {
        return;
    }

    let init = init_script_in_dir(dir);
    let init_key = init.as_deref().map(cache_key_path);
    let (class, source) = match &init {
        Some(init_file) => (
            explicit_class
                .map(str::to_string)
                .unwrap_or_else(|| class_from_filename(init_file).to_string()),
            Some(init_file.clone()),
        ),
        None => (
            explicit_class.unwrap_or("Folder").to_string(),
            Some(dir.to_path_buf()),
        ),
    };
    if !segments.is_empty() {
        out.push(DataModelNode {
            path: segments.to_vec(),
            class_name: class,
            source,
        });
    }

    let mut entries: Vec<PathBuf> = match std::fs::read_dir(dir) {
        Ok(read) => read.filter_map(|e| e.ok().map(|e| e.path())).collect(),
        Err(_) => {
            visited.remove(&dir_key);
            return;
        }
    };
    entries.sort();

    for entry in entries {
        if init_key
            .as_ref()
            .is_some_and(|key| &cache_key_path(&entry) == key)
        {
            continue;
        }
        if is_meta_json(&entry) {
            continue;
        }
        if entry.is_dir() {
            let name = file_name_string(&entry);
            let mut child = segments.to_vec();
            child.push(name);
            map_directory(&child, &entry, None, visited, depth + 1, out);
        } else if is_script_file(&entry) {
            let name = module_name(&entry);
            let mut child = segments.to_vec();
            child.push(name);
            out.push(DataModelNode {
                path: child,
                class_name: class_from_filename(&entry).to_string(),
                source: Some(entry),
            });
        }
    }
    visited.remove(&dir_key);
}

/// The `init.*` script that promotes `dir` to a module, if present, in
/// precedence order.
fn init_script_in_dir(dir: &Path) -> Option<PathBuf> {
    INIT_SCRIPT_NAMES
        .iter()
        .map(|name| dir.join(name))
        .find(|candidate| candidate.is_file())
}

/// The Roblox script class implied by a filename: `Script` for `*.server.*`,
/// `LocalScript` for `*.client.*`, else `ModuleScript`. Works for both
/// `init.*` files and plain modules.
fn class_from_filename(path: &Path) -> &'static str {
    let name = file_name_string(path).to_ascii_lowercase();
    if name.ends_with(".server.luau") || name.ends_with(".server.lua") {
        "Script"
    } else if name.ends_with(".client.luau") || name.ends_with(".client.lua") {
        "LocalScript"
    } else {
        "ModuleScript"
    }
}

/// The instance name for a script file: its filename with the Luau extension
/// and any `.server`/`.client` qualifier stripped, preserving the base's case.
fn module_name(path: &Path) -> String {
    let name = file_name_string(path);
    let lower = name.to_ascii_lowercase();
    for suffix in [
        ".server.luau",
        ".server.lua",
        ".client.luau",
        ".client.lua",
        ".luau",
        ".lua",
    ] {
        if lower.ends_with(suffix) {
            return name[..name.len() - suffix.len()].to_string();
        }
    }
    name
}

/// Whether `path` is a Luau source file (`.luau` or `.lua`).
fn is_script_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("luau") || ext.eq_ignore_ascii_case("lua"))
}

/// Whether `path` is a rojo `.meta.json` sidecar (decorates its sibling rather
/// than being its own instance).
fn is_meta_json(path: &Path) -> bool {
    file_name_string(path)
        .to_ascii_lowercase()
        .ends_with(".meta.json")
}

/// Whether `path` names a rojo project file (`*.project.json`) — a
/// sub-project, which lest does not compose.
fn is_project_json(path: &Path) -> bool {
    file_name_string(path)
        .to_ascii_lowercase()
        .ends_with(".project.json")
}

/// The class rojo assigns a non-script file mapped by `$path`, for the kinds
/// whose class the filename alone determines: JSON becomes a `ModuleScript`
/// returning the data, `.txt` a `StringValue`, `.csv` a `LocalizationTable`.
/// `None` for kinds whose instance class cannot be known without parsing the
/// file (`.rbxm`/`.rbxmx` models carry their own root class) — callers skip
/// those explicitly rather than mislabel them.
fn class_for_data_file(path: &Path) -> Option<&'static str> {
    let name = file_name_string(path).to_ascii_lowercase();
    if name.ends_with(".json") {
        Some("ModuleScript")
    } else if name.ends_with(".txt") {
        Some("StringValue")
    } else if name.ends_with(".csv") {
        Some("LocalizationTable")
    } else {
        None
    }
}

/// The final path component as an owned `String` (lossy on non-UTF-8), or the
/// empty string for a path with no filename.
fn file_name_string(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

mod lexer;

#[cfg(test)]
mod project_tests;
#[cfg(test)]
mod tests;
