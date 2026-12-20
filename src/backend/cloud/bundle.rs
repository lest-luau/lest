//! The Luau bundler for the cloud backend.
//!
//! The bundle assumes nothing about the target place: everything lest needs
//! is inlined into one self-contained chunk that Open Cloud runs and whose
//! return value (the collector's buffered events) it ships back as JSON, so an
//! empty place works. A *populated* place (rojo-built fixtures, say) is
//! supported too — a require of a ModuleScript Instance is delegated to the
//! engine's own `require`, so place modules load through the native cache and
//! keep module identity shared with the rest of the place's code. Two sources
//! feed the bundle: lest/core and the specs come from the user's project (their
//! transitive closure, read off disk), while the in-engine runtime that collects
//! and returns events (see `EMBEDDED`) is compiled into the CLI. Running engine
//! tests therefore needs nothing installed beyond lest/core — the collector and
//! scheduler are lest's own plumbing, not something a user writes against.
//!
//! Each module body is wrapped in a factory `function()` given a private
//! `require` bound to a precomputed arg→module-id map, so `require('@self/x')`,
//! `require('./x')`, and relative string requires resolve among the inlined set
//! *without rewriting the module source*. A shared cache preserves singleton
//! module semantics (requiring the same module twice returns the same table),
//! so a spec and the entrypoint share one lest/core instance and its
//! registrations — exactly as the native and spawned-runtime backends arrange.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::resolve::{
    ResolveError, Resolved, Resolver, VirtualDataModel, normalize, scan_requires,
    scan_requires_spanned,
};

use crate::error::ToolError;

/// One spec file to run in the bundle, with the display name used in event
/// paths and snapshot attribution.
pub struct SpecEntry {
    pub name: String,
    pub path: PathBuf,
}

/// A bundled entrypoint plus what the bundler noticed while building it.
pub struct Bundle {
    /// The self-contained Luau script an Open Cloud task runs.
    pub script: String,
    /// String requires that failed to resolve, in module-emission order. Not
    /// an error — the require may be dead code in the engine (a shared module
    /// branching on runtime) — but worth a warning with a real source
    /// position, because the alternative is the shim's runtime error at a
    /// bundle coordinate no reader can use.
    pub unresolved: Vec<UnresolvedRequire>,
    /// Where each module's source lines sit in `script`, so an engine error
    /// position — a bundle coordinate — can be translated back to the disk
    /// file and line it came from.
    pub source_map: SourceMap,
}

/// The bundle-line spans of every inlined module body, in emission order.
#[derive(Debug, Default)]
pub struct SourceMap {
    spans: Vec<SourceSpan>,
}

/// One module body's position in the emitted bundle. Spans cover the verbatim
/// source only; the factory scaffolding around it (the module comment, the
/// `__map` line, the require shim) belongs to no source line.
#[derive(Debug)]
pub struct SourceSpan {
    /// The module's file on disk; `None` for the CLI-embedded runtime
    /// modules, which have no path a user could open.
    pub file: Option<PathBuf>,
    /// The label the bundle's module comment carries — what to print when
    /// there is no file.
    pub label: String,
    /// 1-based bundle line where the module's source line 1 was emitted.
    start_line: usize,
    /// How many lines of source the module occupies.
    line_count: usize,
}

impl SourceMap {
    /// Translates a 1-based bundle line into the span containing it and the
    /// module-local (1-based) line. Bundle lines in scaffolding — the
    /// prelude, factory preambles, the entrypoint — belong to no module and
    /// return `None`, so callers leave those coordinates as they arrived.
    pub fn resolve(&self, bundle_line: usize) -> Option<(&SourceSpan, usize)> {
        // Emission order means `start_line`s are strictly increasing, so the
        // only candidate is the last span starting at or before the line.
        let candidates = self.spans.partition_point(|s| s.start_line <= bundle_line);
        let span = self.spans[..candidates].last()?;
        let offset = bundle_line - span.start_line;
        (offset < span.line_count).then_some((span, offset + 1))
    }

    fn push(&mut self, span: SourceSpan) {
        self.spans.push(span);
    }
}

/// A string require the bundler could not resolve, omitted from the emitted
/// `__map` exactly as before — this is the report, not a behavior change.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct UnresolvedRequire {
    /// The requiring module, normalized — the same spelling used as its
    /// closure key.
    pub file: PathBuf,
    /// 1-based line of the `require` call site.
    pub line: usize,
    pub spec: String,
    /// A one-line reason, already phrased for a warning body.
    pub reason: String,
}

/// Compresses a [`ResolveError`] into a fragment a one-line warning can carry
/// — the error's own `Display` runs multi-line for some variants (`NotFound`
/// lists every probed path).
fn brief_reason(error: &ResolveError) -> String {
    match error {
        ResolveError::UnsupportedSpec { .. } => {
            "require paths start with \"./\", \"../\", or an \"@\" alias".to_string()
        }
        ResolveError::UnknownAlias { .. } => "unknown alias".to_string(),
        ResolveError::InvalidSelf { .. } => "@self is only valid from an init module".to_string(),
        ResolveError::GameAliasWithoutProject { .. } => {
            "`@game` requires `[place] rojo` in lest.toml".to_string()
        }
        ResolveError::InvalidGamePath { reason, .. } => reason.clone(),
        ResolveError::AliasConfig { path, .. } => {
            // "Unusable", not "unreadable": the variant also covers the
            // RFC-forbidden state of `.luaurc` and `.config.luau` sharing a
            // directory, where both files read fine.
            format!("unusable alias config at {}", path.display())
        }
        ResolveError::Project { path, .. } => {
            format!("unreadable rojo project at {}", path.display())
        }
        ResolveError::NotFound { .. } => "no matching file on disk".to_string(),
        ResolveError::InitRelative { suggestion, .. } => {
            format!("no matching file beside the init module's folder (did you mean {suggestion}?)")
        }
    }
}

/// Which entrypoint tail the bundle ends with. The module factories, require
/// shim, and source map are identical for every consumer; only the code that
/// *drives* the suite differs per execution environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Head {
    /// Open Cloud task: events buffer in the embedded collector and the task
    /// returns them as JSON (`output.results[0]`).
    Cloud,
    /// Launched Studio run: events print as sentinel-framed lines into the
    /// output file `--task RunScript` writes, decoded by the CLI afterward.
    /// A done marker after the last spec is the completion authority — a
    /// GUI quit is a weaker signal than a process exit.
    Studio,
    /// Spawned Gargantuan engine run (`--script … --headless`): events print
    /// as sentinel-framed stdout lines, decoded live like lune/lute. The
    /// done marker is the completion authority; after it the head exits the
    /// engine cleanly via `ProcessService:ExitAsync` where the engine has
    /// it, and falls back to padding stdout until the CLI's kill on engines
    /// that predate the service (see [`emit_gargantuan_head`]).
    Gargantuan,
}

/// Everything the bundler needs to emit one self-contained entrypoint.
pub struct BundleInput<'a> {
    pub core_entry: &'a Path,
    pub specs: &'a [SpecEntry],
    pub name_filter: Option<&'a str>,
    /// The entrypoint tail to emit; see [`Head`].
    pub head: Head,
    /// Per-spec scheduler deadline inside the engine, in milliseconds.
    pub deadline_ms: u64,
    /// The rojo project mapping (`[place] rojo`), when configured. A string
    /// require whose target it maps to a place ModuleScript is *delegated*:
    /// the generated require resolves the live instance and hands it to the
    /// engine's `require`, so the spec and in-place code share one module
    /// through the engine's own cache — instead of the spec receiving a
    /// silently bundled private copy with its own state.
    pub place: Option<&'a VirtualDataModel>,
}

/// The DataModel path a require target delegates to, when the project file
/// maps it to a ModuleScript in the place.
///
/// Two exclusions guard correctness. Files under lest/core's own directory
/// never delegate: the framework must be the copy this CLI bundled, or a
/// stale place would run the suite against a second, older lest/core — the
/// version skew embedding the framework exists to make impossible. And
/// non-ModuleScript classes (a mapped `Script`, `LocalScript`, or folder)
/// keep bundling like any unmapped file, because the engine's `require`
/// rejects them.
fn place_delegation<'a>(
    place: Option<&'a VirtualDataModel>,
    core_dir: Option<&Path>,
    target: &Path,
) -> Option<&'a [String]> {
    let place = place?;
    if core_dir.is_some_and(|dir| target.starts_with(dir)) {
        return None;
    }
    let node = place.node_for_file(target)?;
    (node.is_module() && node.class_name == "ModuleScript").then_some(node.path.as_slice())
}

/// Module sources read off disk, reusable across the bundles of one suite.
///
/// Cloud submits **one task per spec file** (that is what buys per-spec
/// attribution), so lest/core and every shared dependency is emitted into every
/// task. Uploading them each time is inherent to that choice; re-reading them
/// from disk each time is not, and a suite of N specs otherwise reads the whole
/// framework N times.
#[derive(Default)]
pub struct SourceCache {
    files: HashMap<PathBuf, String>,
}

impl SourceCache {
    fn read(&mut self, path: &Path) -> Result<&str, ToolError> {
        use std::collections::hash_map::Entry;
        let key = normalize(path);
        match self.files.entry(key) {
            Entry::Occupied(entry) => Ok(entry.into_mut().as_str()),
            Entry::Vacant(entry) => {
                let source = std::fs::read_to_string(path).map_err(|e| {
                    ToolError::new(format!(
                        "cannot read {} while bundling the cloud suite: {e}",
                        path.display()
                    ))
                })?;
                // Windows editors love UTF-8 BOMs; the Luau parser does not.
                // Written as a `starts_with` test rather than `strip_prefix` so
                // the untouched case can move the string instead of copying it.
                let source = if source.starts_with('\u{feff}') {
                    source['\u{feff}'.len_utf8()..].to_string()
                } else {
                    source
                };
                Ok(entry.insert(source).as_str())
            }
        }
    }
}

/// Builds the self-contained Luau entrypoint for `input`, reading every module
/// fresh. Production always bundles a whole suite and shares a [`SourceCache`]
/// via [`bundle_with_cache`], so this convenience form exists for tests only.
#[cfg(test)]
pub fn bundle(input: &BundleInput) -> Result<Bundle, ToolError> {
    bundle_with_cache(input, &mut SourceCache::default())
}

/// Builds the self-contained Luau entrypoint for `input`. Reads every module in
/// the transitive closure from disk (through `cache`); a missing/unreadable
/// module is a tool error rather than a broken upload.
pub fn bundle_with_cache(
    input: &BundleInput,
    cache: &mut SourceCache,
) -> Result<Bundle, ToolError> {
    let core = normalize(input.core_entry);
    // The delegation guard for the framework's own files (see
    // `place_delegation`); `core` is normalized, so the prefix test compares
    // like with like.
    let core_dir = core.parent().map(Path::to_path_buf);
    let resolver = Resolver::with_place_result(input.place.cloned().map(|dm| Ok(Arc::new(dm))));

    // Roots whose transitive closure we inline from the project: lest/core and
    // the specs. The in-engine collector/scheduler are not here — they are
    // embedded in the CLI, so the run needs nothing extra installed.
    let mut roots: Vec<PathBuf> = vec![core.clone()];
    for spec in input.specs {
        roots.push(normalize(&spec.path));
    }

    // One walk over every root with one shared visited set — an independent
    // closure per root re-reads every shared dependency (the whole framework
    // included) once per root. The walk follows resolvable string requires
    // transitively and ignores builtins, which the cloud backend never has to
    // inline (engine specs use ambient globals). Every read goes through
    // `cache` — the same read `emit_module` will get — so the closure and the
    // emitted source can never disagree about a file's content; two
    // independent reads left a window where an edit between them produced a
    // require missing from `__map`.
    let mut closure: HashSet<PathBuf> = HashSet::new();
    let mut queue: Vec<PathBuf> = roots;
    while let Some(file) = queue.pop() {
        if !closure.insert(file.clone()) {
            continue;
        }
        let requires = scan_requires(cache.read(&file)?);
        for spec in requires {
            if let Ok(Resolved::File(path)) = resolver.resolve(&file, &spec) {
                // A target the place provides is not walked: neither it nor
                // its dependencies are bundled — the whole subtree loads
                // in-engine, through the engine's require and cache. (Roots
                // are pushed above this loop, so a *spec* the project maps
                // still bundles, and its emitted `__map` entry wins over
                // delegation.)
                if place_delegation(input.place, core_dir.as_deref(), &path).is_some() {
                    continue;
                }
                if !closure.contains(&path) {
                    queue.push(path);
                }
            }
        }
    }

    // Deterministic id assignment for stable, testable output.
    let mut modules: Vec<PathBuf> = closure.into_iter().collect();
    modules.sort();
    let mut id_of: BTreeMap<PathBuf, String> = BTreeMap::new();
    for (index, path) in modules.iter().enumerate() {
        id_of.insert(path.clone(), format!("m{index}"));
    }

    let module_id = |path: &Path| -> Result<String, ToolError> {
        id_of.get(&normalize(path)).cloned().ok_or_else(|| {
            ToolError::new(format!(
                "cannot bundle {} for the cloud suite: it is not in the computed require closure",
                path.display()
            ))
        })
    };

    let mut out = String::new();
    out.push_str(PRELUDE);

    let mut unresolved = Vec::new();
    let mut source_map = SourceMap::default();
    let context = EmitContext {
        id_of: &id_of,
        resolver: &resolver,
        place: input.place,
        core_dir: core_dir.as_deref(),
    };
    for path in &modules {
        emit_module(
            &mut out,
            path,
            &context,
            cache,
            &mut unresolved,
            &mut source_map,
        )?;
    }
    // The CLI-embedded in-engine runtime, inlined from compiled-in source
    // under fixed `lr_*` ids — but only the modules this head actually
    // drives. Cloud submits one bundle per spec file, so an unused module
    // is not just dead bytes on disk but dead bytes uploaded N times.
    let embedded_ids = embedded_ids_for(input.head);
    for module in EMBEDDED {
        if embedded_ids.contains(&module.id) {
            emit_embedded(&mut out, module, &mut source_map);
        }
    }

    // ── Entrypoint ──────────────────────────────────────────────────────────
    let core_id = module_id(&core)?;
    match input.head {
        Head::Cloud => emit_cloud_head(&mut out, input, &core_id, &id_of)?,
        Head::Studio => emit_studio_head(&mut out, input, &core_id, &id_of)?,
        Head::Gargantuan => emit_gargantuan_head(&mut out, input, &core_id, &id_of)?,
    }

    Ok(Bundle {
        script: out,
        unresolved,
        source_map,
    })
}

/// The Open Cloud entrypoint tail: drive every spec through the embedded
/// collector and scheduler, then return the buffered events as the task
/// result. Appended after every module factory, so none of these lines carry
/// source-map entries (scaffolding belongs to no module).
fn emit_cloud_head(
    out: &mut String,
    input: &BundleInput,
    core_id: &str,
    id_of: &BTreeMap<PathBuf, String>,
) -> Result<(), ToolError> {
    // The same lookup `bundle_with_cache` uses; a spec missing from its own
    // closure is a bundler bug surfaced as a tool error, not a panic.
    let module_id = |path: &Path| -> Result<String, ToolError> {
        id_of.get(&normalize(path)).cloned().ok_or_else(|| {
            ToolError::new(format!(
                "cannot bundle {} for the cloud suite: it is not in the computed require closure",
                path.display()
            ))
        })
    };
    out.push_str(
        "-- Entrypoint: run each spec through the embedded collector, return its events.\n",
    );
    out.push_str(&format!("local Lest = __lest_require('{core_id}')\n"));
    out.push_str(&format!(
        "local Collector = __lest_require('{COLLECTOR_ID}')\n"
    ));
    out.push_str(&format!(
        "local Scheduler = __lest_require('{SCHEDULER_ID}')\n"
    ));
    out.push_str("local collector = Collector.new()\n");
    out.push_str("local __lest_specs = {\n");
    for spec in input.specs {
        let spec_id = module_id(&spec.path)?;
        out.push_str(&format!(
            "\t{{ name = '{}', load = function () return __lest_require('{spec_id}') end }},\n",
            luau_escape(&spec.name),
        ));
    }
    out.push_str("}\n");

    let name_filter = match input.name_filter {
        Some(filter) => format!("'{}'", luau_escape(filter)),
        None => "nil".to_string(),
    };

    out.push_str(&format!(
        r#"for _, spec in __lest_specs do
	Lest.reset()
	local ok, err = pcall(spec.load)
	if not ok then
		collector.emit({{
			kind = 'test_fail', path = {{ spec.name }}, name = '(load)',
			durationMs = 0,
			failure = {{ type = 'error', message = tostring(err), trace = '' }},
		}})
	else
		local result = Scheduler.runSuite(function ()
			Lest.run(collector.emit, {{ nameFilter = {name_filter} }})
		end, {{ task = task, deadlineMs = {deadline} }})
		if result.timedOut then
			collector.emit({{
				kind = 'test_fail', path = {{ spec.name }}, name = '(timeout)',
				durationMs = result.durationMs,
				failure = {{ type = 'error', message = 'spec exceeded its deadline', trace = '' }},
			}})
		elseif result.error ~= nil then
			-- Scheduler.runSuite captures a raised error rather than re-raising
			-- it, so without this branch a mid-run error after some tests passed
			-- leaves outcomes > 0, disarms the zero-outcome guard, and reports a
			-- green run with the remaining tests silently missing — on the
			-- backend CI turns on by itself.
			collector.emit({{
				kind = 'test_fail', path = {{ spec.name }}, name = '(error)',
				durationMs = result.durationMs,
				failure = {{ type = 'error', message = tostring(result.error), trace = '' }},
			}})
		end
	end
end

return collector.events()
"#,
        name_filter = name_filter,
        deadline = input.deadline_ms,
    ));

    Ok(())
}

/// A marker as split Luau string concatenation, so the generated source
/// never contains the complete marker text. Studio dumps an erroring
/// script's source into the same output channel the markers frame, and a
/// source line carrying a whole marker would decode as a broken event —
/// the harness template's never-spell-a-complete-marker rule, applied to
/// codegen.
fn split_marker(marker: &str) -> String {
    let mid = marker.len() / 2;
    format!("'{}' .. '{}'", &marker[..mid], &marker[mid..])
}

/// The studio entrypoint tail: the same per-spec drive as the cloud head,
/// but events leave as sentinel-framed `print` lines (the spawned-runtime
/// framing, decoded by the same CLI code) instead of buffering for a task
/// return. Sanitize keeps every event JSON-encodable; the engine's
/// `HttpService:JSONEncode` does the encoding, since an injected server
/// Script always has it.
fn emit_studio_head(
    out: &mut String,
    input: &BundleInput,
    core_id: &str,
    id_of: &BTreeMap<PathBuf, String>,
) -> Result<(), ToolError> {
    use crate::backend::runtime::{DONE_SENTINEL, SENTINEL, SPEC_SENTINEL};

    let module_id = |path: &Path| -> Result<String, ToolError> {
        id_of.get(&normalize(path)).cloned().ok_or_else(|| {
            ToolError::new(format!(
                "cannot bundle {} for the studio suite: it is not in the computed require closure",
                path.display()
            ))
        })
    };

    out.push_str("-- Entrypoint: stream each spec's events as sentinel-framed print lines.\n");
    out.push_str(&format!("local Lest = __lest_require('{core_id}')\n"));
    out.push_str(&format!(
        "local Scheduler = __lest_require('{SCHEDULER_ID}')\n"
    ));
    out.push_str(&format!(
        "local Sanitize = __lest_require('{SANITIZE_ID}')\n"
    ));
    out.push_str("local __lest_http = game:GetService('HttpService')\n");
    out.push_str(&format!(
        "local function __lest_emit (event)\n\tprint({sent} .. __lest_http:JSONEncode(Sanitize.value(event)))\nend\n",
        sent = split_marker(SENTINEL)
    ));

    out.push_str("local __lest_specs = {\n");
    for spec in input.specs {
        let spec_id = module_id(&spec.path)?;
        out.push_str(&format!(
            "\t{{ name = '{}', load = function () return __lest_require('{spec_id}') end }},\n",
            luau_escape(&spec.name),
        ));
    }
    out.push_str("}\n");

    let name_filter = match input.name_filter {
        Some(filter) => format!("'{}'", luau_escape(filter)),
        None => "nil".to_string(),
    };

    // The same load/timeout/error synthesis as the cloud head; the boundary
    // marker is 1-based, matching the spawned-runtime harness the decoder
    // already parses.
    out.push_str(&format!(
        r#"for __lest_index, spec in __lest_specs do
	print({spec_sentinel} .. tostring(__lest_index))
	Lest.reset()
	local ok, err = pcall(spec.load)
	if not ok then
		__lest_emit({{
			kind = 'test_fail', path = {{ spec.name }}, name = '(load)',
			durationMs = 0,
			failure = {{ type = 'error', message = tostring(err), trace = '' }},
		}})
	else
		local result = Scheduler.runSuite(function ()
			Lest.run(__lest_emit, {{ nameFilter = {name_filter} }})
		end, {{ task = task, deadlineMs = {deadline} }})
		if result.timedOut then
			__lest_emit({{
				kind = 'test_fail', path = {{ spec.name }}, name = '(timeout)',
				durationMs = result.durationMs,
				failure = {{ type = 'error', message = 'spec exceeded its deadline', trace = '' }},
			}})
		elseif result.error ~= nil then
			-- Same guard as the cloud head: a captured mid-run error must
			-- surface, or the remaining tests vanish behind a green run.
			__lest_emit({{
				kind = 'test_fail', path = {{ spec.name }}, name = '(error)',
				durationMs = result.durationMs,
				failure = {{ type = 'error', message = tostring(result.error), trace = '' }},
			}})
		end
	end
end
print({done_sentinel})
"#,
        spec_sentinel = split_marker(SPEC_SENTINEL),
        done_sentinel = split_marker(DONE_SENTINEL),
        deadline = input.deadline_ms,
    ));

    Ok(())
}

/// The gargantuan entrypoint tail: the studio head's per-spec drive and
/// sentinel framing, with two engine-shaped differences. Gargantuan has no
/// HttpService, so the embedded pure-Luau encoder does the JSON. And both
/// halves of the engine's stdio contract are *probed*, never assumed —
/// the engine is pre-release, so each capability is tried once up front and
/// the head degrades a step at a time rather than requiring a version:
///
/// - `ProcessService:WriteToStdout` puts protocol lines on stdout verbatim.
///   Without it, `print` carries them instead, and the engine's logger wraps
///   each one in `[INFO] Lua:` decoration plus a timestamp — still decodable
///   (the CLI finds markers mid-line), but only because that decoration
///   happens to break where it does.
/// - `ProcessService:FlushStdout` puts each event on the wire as it happens.
///   Without it, output sits in the pipe buffer, so the head pads stdout in
///   a `task.wait` loop after the done marker: a killed process discards its
///   stdio buffer and pipe buffer sizes vary by platform, so an unpadded
///   tail could strand the marker there forever and turn every completed run
///   into a budget expiry. With a flush, the padding is pointless and skipped.
/// - `ProcessService:ExitAsync` ends the run cleanly, exit code and all.
///   Without it, the CLI kills the process after its grace window.
///
/// The CLI stops echoing output once the marker is seen, so neither the
/// padding nor anything after it reaches the terminal.
fn emit_gargantuan_head(
    out: &mut String,
    input: &BundleInput,
    core_id: &str,
    id_of: &BTreeMap<PathBuf, String>,
) -> Result<(), ToolError> {
    use crate::backend::runtime::{DONE_SENTINEL, SENTINEL, SPEC_SENTINEL};

    let module_id = |path: &Path| -> Result<String, ToolError> {
        id_of.get(&normalize(path)).cloned().ok_or_else(|| {
            ToolError::new(format!(
                "cannot bundle {} for the gargantuan suite: it is not in the computed require \
                 closure",
                path.display()
            ))
        })
    };

    out.push_str("-- Entrypoint: stream each spec's events as sentinel-framed stdout lines.\n");
    out.push_str(&format!("local Lest = __lest_require('{core_id}')\n"));
    out.push_str(&format!(
        "local Scheduler = __lest_require('{SCHEDULER_ID}')\n"
    ));
    out.push_str(&format!(
        "local Sanitize = __lest_require('{SANITIZE_ID}')\n"
    ));
    out.push_str(&format!("local Encode = __lest_require('{ENCODE_ID}')\n"));
    // One capability probe for the whole run, before any spec loads: each
    // method is *called*, not merely looked up, because a name can exist on
    // an engine whose implementation still raises (ExitAsync shipped with an
    // argument-index bug that did exactly that). Probing with an empty write
    // and a no-op flush costs nothing and produces no output.
    out.push_str(
        "local __lest_process = nil\n\
         local __lest_can_write = false\n\
         local __lest_can_flush = false\n\
         do\n\
         \tlocal ok, service = pcall(function ()\n\
         \t\treturn game:GetService('ProcessService')\n\
         \tend)\n\
         \tif ok and service ~= nil then\n\
         \t\t__lest_process = service\n\
         \t\t__lest_can_write = pcall(function ()\n\
         \t\t\tservice:WriteToStdout('')\n\
         \t\tend)\n\
         \t\tif __lest_can_write then\n\
         \t\t\t__lest_can_flush = pcall(function ()\n\
         \t\t\t\tservice:FlushStdout()\n\
         \t\t\tend)\n\
         \t\tend\n\
         \tend\n\
         end\n\
         local function __lest_write (line)\n\
         \tif __lest_can_write then\n\
         \t\t__lest_process:WriteToStdout(line, '\\n')\n\
         \t\tif __lest_can_flush then\n\
         \t\t\t__lest_process:FlushStdout()\n\
         \t\tend\n\
         \telse\n\
         \t\tprint(line)\n\
         \tend\n\
         end\n",
    );
    // Gargantuan's `task.cancel` errors ("not yet implemented"), so a spec
    // the scheduler abandons at its deadline is not actually stopped — the
    // engine resumes it on later frames, and its late events would stream
    // into the *next* spec's attribution (misfiled snapshots included).
    // Each spec therefore emits through a generation-stamped closure:
    // bumping the generation orphans every closure handed to earlier specs,
    // so a stale thread's emissions drop instead of misattributing.
    out.push_str(&format!(
        "local __lest_generation = 0\n\
         local function __lest_make_emit ()\n\
         \tlocal generation = __lest_generation\n\
         \treturn function (event)\n\
         \t\tif generation ~= __lest_generation then\n\
         \t\t\treturn\n\
         \t\tend\n\
         \t\t__lest_write({sent} .. Encode.value(Sanitize.value(event)))\n\
         \tend\n\
         end\n",
        sent = split_marker(SENTINEL)
    ));

    out.push_str("local __lest_specs = {\n");
    for spec in input.specs {
        let spec_id = module_id(&spec.path)?;
        out.push_str(&format!(
            "\t{{ name = '{}', load = function () return __lest_require('{spec_id}') end }},\n",
            luau_escape(&spec.name),
        ));
    }
    out.push_str("}\n");

    let name_filter = match input.name_filter {
        Some(filter) => format!("'{}'", luau_escape(filter)),
        None => "nil".to_string(),
    };

    // The same load/timeout/error synthesis as the studio head; the padding
    // loop after the done marker is what the module doc above explains.
    out.push_str(&format!(
        r#"for __lest_index, spec in __lest_specs do
	__lest_write({spec_sentinel} .. tostring(__lest_index))
	__lest_generation += 1
	local __lest_emit = __lest_make_emit()
	Lest.reset()
	local ok, err = pcall(spec.load)
	if not ok then
		__lest_emit({{
			kind = 'test_fail', path = {{ spec.name }}, name = '(load)',
			durationMs = 0,
			failure = {{ type = 'error', message = tostring(err), trace = '' }},
		}})
	else
		local result = Scheduler.runSuite(function ()
			Lest.run(__lest_emit, {{ nameFilter = {name_filter} }})
		end, {{ task = task, deadlineMs = {deadline} }})
		if result.timedOut then
			__lest_emit({{
				kind = 'test_fail', path = {{ spec.name }}, name = '(timeout)',
				durationMs = result.durationMs,
				failure = {{ type = 'error', message = 'spec exceeded its deadline', trace = '' }},
			}})
		elseif result.error ~= nil then
			-- Same guard as the cloud head: a captured mid-run error must
			-- surface, or the remaining tests vanish behind a green run.
			__lest_emit({{
				kind = 'test_fail', path = {{ spec.name }}, name = '(error)',
				durationMs = result.durationMs,
				failure = {{ type = 'error', message = tostring(result.error), trace = '' }},
			}})
		end
	end
end
-- Orphan the last spec's emitter too: a straggler resuming during whatever
-- follows must stay silent, not write between the lines below.
__lest_generation += 1
-- The completion authority goes out first: nothing below may run before it.
__lest_write({done_sentinel})
if __lest_process ~= nil then
	-- ExitAsync parks this thread and the engine exits with our code, so
	-- control never returns here. It raises on engines carrying the
	-- argument-index bug it shipped with, hence the pcall: that failure has
	-- to leave the fallback below reachable.
	pcall(function ()
		__lest_process:ExitAsync(0)
	end)
end
if not __lest_can_flush then
	-- No flush to force the done marker out of the pipe buffer, and the exit
	-- above did not happen — pad until the CLI's kill lands.
	local __lest_pad = string.rep('=', 1024)
	while true do
		print(__lest_pad)
		task.wait()
	end
end
"#,
        spec_sentinel = split_marker(SPEC_SENTINEL),
        done_sentinel = split_marker(DONE_SENTINEL),
        deadline = input.deadline_ms,
    ));

    Ok(())
}

/// One module of the CLI-embedded in-engine runtime.
struct EmbeddedModule {
    /// Base name, matched against `require('./name')` / `require('@self/name')`.
    name: &'static str,
    id: &'static str,
    source: &'static str,
}

const COLLECTOR_ID: &str = "lr_collector";
const SCHEDULER_ID: &str = "lr_scheduler";
const SANITIZE_ID: &str = "lr_sanitize";
const ENCODE_ID: &str = "lr_encode";

/// The in-engine runtime the cloud entrypoint drives: a collector that buffers
/// protocol events for the task to return, the task-scheduler integration that
/// runs a suite under real engine async, and the collector's JSON sanitizer.
///
/// These files live in `luau/runtime/cloud/` and are compiled into the binary,
/// same way the spawned-runtime harness template is — this is lest's own
/// plumbing, not a package a user installs or writes against. An engine run
/// therefore needs nothing beyond lest/core in the project.
///
/// Ids live in a dedicated `lr_*` namespace, disjoint from disk modules' `mN`.
const EMBEDDED: &[EmbeddedModule] = &[
    EmbeddedModule {
        name: "collector",
        id: COLLECTOR_ID,
        source: include_str!("../../../luau/runtime/cloud/collector.luau"),
    },
    EmbeddedModule {
        name: "scheduler",
        id: SCHEDULER_ID,
        source: include_str!("../../../luau/runtime/cloud/scheduler.luau"),
    },
    EmbeddedModule {
        name: "sanitize",
        id: "lr_sanitize",
        source: include_str!("../../../luau/runtime/cloud/sanitize.luau"),
    },
    // Not under cloud/: the encoder serves any head whose engine offers no
    // JSON service (gargantuan today), and lives next to the harness template
    // whose inline encoder it mirrors.
    EmbeddedModule {
        name: "encode",
        id: ENCODE_ID,
        source: include_str!("../../../luau/runtime/encode.luau"),
    },
];

/// The embedded modules a head's generated tail actually requires,
/// transitively (the collector requires sanitize as a sibling). Kept next to
/// the head emitters that hold the matching `__lest_require` lines — a head
/// that gains a require must gain an id here, and the module-reference
/// completeness test catches the mismatch.
fn embedded_ids_for(head: Head) -> &'static [&'static str] {
    match head {
        Head::Cloud => &[COLLECTOR_ID, SCHEDULER_ID, SANITIZE_ID],
        Head::Studio => &[SCHEDULER_ID, SANITIZE_ID],
        Head::Gargantuan => &[SCHEDULER_ID, SANITIZE_ID, ENCODE_ID],
    }
}

/// Resolves an embedded module's require arg (`./sanitize`, `@self/sanitize`)
/// to a sibling embedded module id by its final path segment.
fn embedded_id_for(arg: &str) -> Option<&'static str> {
    let base = arg.rfind('/').map_or(arg, |slash| &arg[slash + 1..]);
    EMBEDDED.iter().find(|m| m.name == base).map(|m| m.id)
}

/// The per-bundle lookups every module factory is emitted against.
struct EmitContext<'a> {
    id_of: &'a BTreeMap<PathBuf, String>,
    resolver: &'a Resolver,
    place: Option<&'a VirtualDataModel>,
    /// lest/core's directory, exempt from delegation (see [`place_delegation`]).
    core_dir: Option<&'a Path>,
}

/// Emits a factory for a project module (lest/core, a spec, or a dependency),
/// taking its source from `cache` — always a hit, since the closure walk read
/// every module through the same cache — and resolving its requires against
/// the on-disk closure. A require the closure bundled maps to a module id; a
/// require the project file maps into the place delegates to the engine; one
/// that fails to resolve is reported into `unresolved` with its call-site
/// line, since the alternative report is the shim's runtime error at a bundle
/// coordinate.
fn emit_module(
    out: &mut String,
    path: &Path,
    context: &EmitContext,
    cache: &mut SourceCache,
    unresolved: &mut Vec<UnresolvedRequire>,
    source_map: &mut SourceMap,
) -> Result<(), ToolError> {
    let id = context
        .id_of
        .get(&normalize(path))
        .expect("every module has an id")
        .clone();
    let source = cache.read(path)?;

    // Build the arg→id and arg→instance-path maps from this module's own
    // requires, resolved relative to it. The bundled set is consulted first:
    // a module that is *both* emitted (a root the project happens to map) and
    // mapped must load its bundled copy, or the entrypoint and the place
    // would each run their own.
    let mut mappings: BTreeMap<String, String> = BTreeMap::new();
    let mut place_mappings: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for found in scan_requires_spanned(source) {
        if mappings.contains_key(&found.spec) || place_mappings.contains_key(&found.spec) {
            continue;
        }
        match context.resolver.resolve(path, &found.spec) {
            Ok(Resolved::File(target)) => {
                let target = normalize(&target);
                if let Some(target_id) = context.id_of.get(&target) {
                    mappings.insert(found.spec, target_id.clone());
                } else if let Some(instance_path) =
                    place_delegation(context.place, context.core_dir, &target)
                {
                    place_mappings.insert(found.spec, instance_path.to_vec());
                }
            }
            // Builtins (`@lune/*`, `@lute/*`) are deliberate in modules shared
            // across runtimes, where the engine branch never reaches them —
            // legal dead code, not worth a warning. One that *is* reached
            // still hits the shim's loud runtime error.
            Ok(Resolved::Builtin { .. }) => {}
            Err(error) => unresolved.push(UnresolvedRequire {
                file: path.to_path_buf(),
                line: found.line,
                spec: found.spec,
                reason: brief_reason(&error),
            }),
        }
    }
    let label = path.display().to_string();
    let (start_line, line_count) =
        write_module_factory(out, &label, &id, source, &mappings, &place_mappings);
    source_map.push(SourceSpan {
        file: Some(path.to_path_buf()),
        label,
        start_line,
        line_count,
    });
    Ok(())
}

/// Emits a factory for an embedded runtime module, resolving its sibling
/// requires among the embedded set rather than against the filesystem.
fn emit_embedded(out: &mut String, module: &EmbeddedModule, source_map: &mut SourceMap) {
    let source = module
        .source
        .strip_prefix('\u{feff}')
        .unwrap_or(module.source);
    let mut mappings: BTreeMap<String, String> = BTreeMap::new();
    for spec in scan_requires(source) {
        if mappings.contains_key(&spec) {
            continue;
        }
        if let Some(id) = embedded_id_for(&spec) {
            mappings.insert(spec, id.to_string());
        }
    }
    let label = format!("embedded lest/roblox: {}", module.name);
    let (start_line, line_count) =
        write_module_factory(out, &label, module.id, source, &mappings, &BTreeMap::new());
    source_map.push(SourceSpan {
        file: None,
        label,
        start_line,
        line_count,
    });
}

/// Writes one `__lest_modules['id'] = function() <require map> <source> end`
/// factory. The injected `require` shadows the global for the module body,
/// mapping each require literal to an inlined module id. Returns the
/// (1-based bundle start line, line count) of the verbatim body — the span
/// the source map needs, measured here because only this function knows where
/// scaffolding ends and source begins.
fn write_module_factory(
    out: &mut String,
    label: &str,
    id: &str,
    source: &str,
    mappings: &BTreeMap<String, String>,
    place_mappings: &BTreeMap<String, Vec<String>>,
) -> (usize, usize) {
    // The label goes through the same escaping as every other interpolation in
    // this file. It is only a comment, but it is built from a filesystem path,
    // and a path containing a newline would end the comment early and splice
    // whatever followed into the chunk as code.
    out.push_str(&format!(
        "-- Module: {}\n__lest_modules['{id}'] = (function ()\n",
        luau_escape(label)
    ));
    out.push_str("\tlocal __map = {");
    let mut first = true;
    for (arg, target_id) in mappings {
        if !first {
            out.push_str(", ");
        }
        first = false;
        out.push_str(&format!("['{}'] = '{target_id}'", luau_escape(arg)));
    }
    out.push_str("}\n");
    out.push_str("\tlocal __place = {");
    let mut first = true;
    for (arg, segments) in place_mappings {
        if !first {
            out.push_str(", ");
        }
        first = false;
        let path = segments
            .iter()
            .map(|segment| format!("'{}'", luau_escape(segment)))
            .collect::<Vec<_>>()
            .join(", ");
        out.push_str(&format!("['{}'] = {{{path}}}", luau_escape(arg)));
    }
    out.push_str("}\n");
    out.push_str(&format!(
        "\tlocal function require (spec)\n\
         \t\tlocal id = __map[spec]\n\
         \t\tif id ~= nil then\n\
         \t\t\treturn __lest_require(id)\n\
         \t\tend\n\
         \t\tlocal place = __place[spec]\n\
         \t\tif place ~= nil then\n\
         \t\t\treturn __lest_native_require(__lest_place_instance(place, spec))\n\
         \t\tend\n\
         \t\tif type(spec) ~= 'string' then\n\
         \t\t\treturn __lest_native_require(spec)\n\
         \t\tend\n\
         \t\terror('lest cloud bundle: unresolved require(' .. spec .. ') in {label}; string requires must resolve at bundle time, instance requires are delegated to the engine', 2)\n\
         \tend\n\
         \treturn function (...)\n",
        label = luau_escape(label)
    ));
    let start_line = count_newlines(out) + 1;
    let line_count = count_newlines(source) + usize::from(!source.ends_with(['\n', '\r']));
    out.push_str(source);
    if !source.ends_with('\n') {
        out.push('\n');
    }
    out.push_str("\tend\nend)()\n\n");
    (start_line, line_count)
}

fn count_newlines(text: &str) -> usize {
    let bytes = text.as_bytes();
    let mut count = 0usize;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\r' {
            count += 1;
            if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                i += 2;
            } else {
                i += 1;
            }
        } else if bytes[i] == b'\n' {
            count += 1;
            i += 1;
        } else {
            i += 1;
        }
    }
    count
}

/// Escapes a string for a single-quoted Luau literal, including `\0` and all
/// C0 control characters so paths or labels cannot break generated syntax.
fn luau_escape(s: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                let _ = write!(out, "\\x{:02x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

const PRELUDE: &str = r#"-- Generated by lest — self-contained cloud bundle. Do not edit.
-- Every lest module is inlined as a lazily-evaluated factory keyed by a
-- synthetic id; a shared cache preserves singleton module semantics so the
-- entrypoint and the specs share one lest/core instance and its registrations.

-- The engine's own require, captured before any module factory shadows it.
-- Strings are the bundler's domain; anything else (a ModuleScript Instance, a
-- legacy asset id) is the engine's, and goes through here so the native module
-- cache owns identity — a place fixture and a spec requiring the same
-- ModuleScript must get the same table.
local __lest_native_require = require

-- Resolves a rojo-mapped require to the live instance the project file
-- promised, walking from the segment's service down. A hole in the walk means
-- the uploaded place does not match the project file — a stale place, named
-- precisely here rather than left to a nil index somewhere downstream. Level 0
-- on purpose: the message is self-contained, and the alternative position is a
-- bundle coordinate in scaffolding no source map covers.
local function __lest_place_instance (segments, spec)
	local node = game:GetService(segments[1])
	for i = 2, #segments do
		local child = node:FindFirstChild(segments[i])
		if child == nil then
			error(
				'lest cloud bundle: require(' .. tostring(spec) .. ') maps to '
					.. table.concat(segments, '.') .. ' in the rojo project, but nothing exists at '
					.. table.concat(segments, '.', 1, i) .. ' — is the uploaded place current?',
				0
			)
		end
		node = child
	end
	return node
end

local __lest_modules = {}
local __lest_cache = {}
local __lest_loading = {}

local function __lest_require (id)
	local cached = __lest_cache[id]
	if cached ~= nil then
		return cached.value
	end
	local factory = __lest_modules[id]
	if factory == nil then
		error('lest cloud bundle: unknown module id ' .. tostring(id), 2)
	end
	-- The cache entry is only written after the factory returns, so a cyclic
	-- require would otherwise recurse until the engine's C stack overflows —
	-- surfacing as an opaque FAILED task after a full network round trip. The
	-- native backend catches the same mistake locally; this makes the cloud
	-- backend say the same thing. The marker is cleared even when the factory
	-- raises, so one module's load error cannot make a later require of it look
	-- like a cycle.
	if __lest_loading[id] then
		error('lest cloud bundle: cyclic require of ' .. id, 2)
	end
	__lest_loading[id] = true
	local ok, value = pcall(factory)
	__lest_loading[id] = nil
	if not ok then
		error(value, 0)
	end
	__lest_cache[id] = { value = value }
	return value
end

"#;

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// The crate is the repo, so the manifest directory *is* the root. These
    /// tests bundle lest's own core and specs, so they need the real tree.
    fn repo_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
    }

    fn core_entry(root: &Path) -> PathBuf {
        root.join("luau/core/init.luau")
    }

    #[test]
    fn studio_head_streams_sentinel_lines_instead_of_returning() {
        let root = repo_root();
        let spec = root.join("tests/core/expect.spec.luau");
        let specs = vec![SpecEntry {
            name: "tests/core/expect.spec".to_string(),
            path: spec.clone(),
        }];
        let input = BundleInput {
            core_entry: &core_entry(&root),
            specs: &specs,
            name_filter: Some("only these"),
            head: Head::Studio,
            deadline_ms: 1234,
            place: None,
        };
        let bundle = bundle(&input).expect("bundle should succeed");
        let script = bundle.script;

        // The studio tail prints framed events and a done marker; the cloud
        // entrypoint (and its collector return) is absent. Matched on the
        // entry banners: the embedded collector module's own doc comment
        // legitimately contains collector-usage text in every bundle.
        // The source must NOT contain any complete marker: Studio echoes
        // erroring source into the decoded channel, and a whole marker in
        // source would decode as a broken event. Split concatenation only.
        assert!(!script.contains(crate::backend::runtime::SENTINEL));
        assert!(!script.contains(crate::backend::runtime::SPEC_SENTINEL));
        assert!(!script.contains(crate::backend::runtime::DONE_SENTINEL));
        assert!(script.contains("'@@LE' .. 'ST@@'"));
        assert!(script.contains("JSONEncode(Sanitize.value(event))"));
        assert!(script.contains("-- Entrypoint: stream each spec's events"));
        assert!(!script.contains("-- Entrypoint: run each spec through the embedded collector"));
        assert!(!script.ends_with("return collector.events()\n"));
        // Shared machinery is still there: scheduler deadline, name filter,
        // per-spec load, and the embedded runtime modules.
        assert!(script.contains("Scheduler.runSuite"));
        assert!(script.contains("deadlineMs = 1234"));
        assert!(script.contains("'only these'"));
        for id in ["lr_scheduler", "lr_sanitize"] {
            assert!(
                script.contains(&format!("__lest_modules['{id}']")),
                "embedded module {id} must inline"
            );
        }
    }

    #[test]
    fn gargantuan_head_encodes_without_httpservice_and_pads_after_done() {
        let root = repo_root();
        let spec = root.join("tests/core/expect.spec.luau");
        let specs = vec![SpecEntry {
            name: "tests/core/expect.spec".to_string(),
            path: spec.clone(),
        }];
        let input = BundleInput {
            core_entry: &core_entry(&root),
            specs: &specs,
            name_filter: None,
            head: Head::Gargantuan,
            deadline_ms: 4321,
            place: None,
        };
        let bundle = bundle(&input).expect("bundle should succeed");
        let script = bundle.script;

        // The marker discipline studio established holds here for the same
        // reason: erroring source can end up echoed into the framed channel,
        // and a whole marker in source would decode as a broken event.
        assert!(!script.contains(crate::backend::runtime::SENTINEL));
        assert!(!script.contains(crate::backend::runtime::SPEC_SENTINEL));
        assert!(!script.contains(crate::backend::runtime::DONE_SENTINEL));
        assert!(script.contains("'@@LE' .. 'ST@@'"));
        // No engine JSON service: the embedded encoder does the work. The
        // negative is matched on the studio head's local (embedded module
        // doc comments legitimately mention JSONEncode in every bundle).
        assert!(script.contains("Encode.value(Sanitize.value(event))"));
        assert!(!script.contains("__lest_http"));
        // The two-mode ending, with the order pinned: the done marker
        // precedes the exit attempt (nothing may run before the completion
        // authority), which precedes the padding fallback. The guard and
        // the pcall around ExitAsync are asserted literally — a raising
        // ExitAsync (the current upstream argument-index bug) must fall
        // through to the padding, not kill the head.
        let done_at = script
            .find("'@@LEST_STU' .. 'DIO_DONE@@'")
            .expect("split done marker in the head");
        let exit_at = script
            .find("__lest_process:ExitAsync(0)")
            .expect("exit call in the head");
        let pad_at = script.find("local __lest_pad").expect("padding fallback");
        assert!(done_at < exit_at && exit_at < pad_at);
        assert!(script.contains("pcall(function ()\n\t\t__lest_process:ExitAsync(0)"));
        // Every stdio capability is probed by *calling* it, since a method
        // can exist on an engine whose implementation raises.
        let probe_at = script
            .find("game:GetService('ProcessService')")
            .expect("service probe");
        assert!(script.contains("service:WriteToStdout('')"));
        assert!(script.contains("service:FlushStdout()"));
        assert!(probe_at < done_at, "the probe must precede any emission");
        // Protocol lines go through the writer, never bare `print`: on
        // engines with WriteToStdout that keeps the frame free of the
        // logger's decoration.
        assert!(
            script.contains(
                "__lest_write({sent} .. Encode.value(Sanitize.value(event))"
                    .replace("{sent}", "'@@LE' .. 'ST@@'")
                    .as_str()
            )
        );
        assert!(script.contains("__lest_process:WriteToStdout(line, '\\n')"));
        assert!(!script.contains("print('@@LE' .. 'ST@@'"));
        // The padding fallback exists only for engines that cannot flush.
        assert!(script.contains("if not __lest_can_flush then"));
        assert!(script.contains("task.wait()"));
        // Shared machinery: scheduler deadline and the embedded modules,
        // the encoder among them.
        assert!(script.contains("deadlineMs = 4321"));
        for id in ["lr_scheduler", "lr_sanitize", "lr_encode"] {
            assert!(
                script.contains(&format!("__lest_modules['{id}']")),
                "embedded module {id} must inline"
            );
        }
    }

    #[test]
    fn bundles_real_core_and_embedded_roblox_with_a_spec() {
        let root = repo_root();
        let spec = root.join("tests/core/expect.spec.luau");
        assert!(
            spec.is_file(),
            "fixture spec must exist: {}",
            spec.display()
        );

        let specs = vec![SpecEntry {
            name: "tests/core/expect.spec".to_string(),
            path: spec.clone(),
        }];
        let input = BundleInput {
            core_entry: &core_entry(&root),
            specs: &specs,
            name_filter: None,
            head: Head::Cloud,
            deadline_ms: 30000,
            place: None,
        };
        let bundle = bundle(&input).expect("bundle should succeed");
        // Every require in lest's own core and specs resolves — a warning here
        // would mean the framework ships a require its own bundler cannot see.
        assert_eq!(bundle.unresolved, vec![]);
        let script = bundle.script;

        // Structural properties of a self-contained bundle:
        assert!(script.contains("__lest_modules"));
        assert!(script.contains("__lest_require"));
        assert!(script.contains("return collector.events()"));
        assert!(script.contains("Collector.new()"));
        assert!(script.contains("Scheduler.runSuite"));
        // Core's own dependencies come off disk.
        assert!(script.contains("expect.luau"), "core's expect must inline");
        // The in-engine runtime comes from the CLI's embedded source, not disk.
        for id in ["lr_collector", "lr_scheduler", "lr_sanitize"] {
            assert!(
                script.contains(&format!("__lest_modules['{id}']")),
                "embedded module {id} must inline"
            );
        }
        // The embedded collector's sibling require resolves within the set.
        assert!(script.contains("['./sanitize'] = 'lr_sanitize'"));
        // The spec's own require of core resolves within the inlined set.
        assert!(script.contains("expect.spec"), "the spec body must inline");

        // Every module referenced by an id must be defined. Collect the ids
        // used in requires and ensure each is declared as a module.
        for id in 0..40 {
            let marker = format!("__lest_require('m{id}')");
            if script.contains(&marker) {
                assert!(
                    script.contains(&format!("__lest_modules['m{id}']")),
                    "referenced module m{id} must be defined"
                );
            }
        }
    }

    #[test]
    fn shim_delegates_non_string_requires_to_the_engine() {
        let root = repo_root();
        let spec = root.join("tests/core/expect.spec.luau");
        let specs = vec![SpecEntry {
            name: "expect.spec".to_string(),
            path: spec,
        }];
        let input = BundleInput {
            core_entry: &core_entry(&root),
            specs: &specs,
            name_filter: None,
            head: Head::Cloud,
            deadline_ms: 30000,
            place: None,
        };
        let script = bundle(&input).unwrap().script;

        // The engine's require is captured in the prelude, before any factory
        // shadows the name — a capture after the first factory would grab the
        // shim instead.
        let capture = script
            .find("local __lest_native_require = require")
            .expect("prelude must capture the native require");
        let first_factory = script
            .find("__lest_modules['")
            .expect("bundle must define modules");
        assert!(
            capture < first_factory,
            "native require must be captured before the first module factory"
        );

        // Every shim delegates non-string arguments and still errors loudly on
        // an unresolved string.
        assert!(script.contains("return __lest_native_require(spec)"));
        assert!(script.contains("string requires must resolve at bundle time"));
    }

    /// Executes the generated shim in an embedded Luau VM instead of just
    /// grepping the output: a table stands in for a ModuleScript Instance
    /// (both are non-strings, which is all the shim discriminates on), and the
    /// stubbed global `require` plays the engine's.
    #[test]
    fn generated_shim_delegates_at_runtime_and_stays_loud_on_string_misses() {
        use mlua::{Lua, Table, Value};

        let mut script = String::new();
        script.push_str(PRELUDE);
        write_module_factory(
            &mut script,
            "synthetic",
            "t0",
            "local dynamicRequire = require\n\
             return { attempt = function (target) return dynamicRequire(target) end }\n",
            &BTreeMap::new(),
            &BTreeMap::new(),
        );
        script.push_str("return __lest_require('t0')\n");

        let lua = Lua::new();
        let native = lua
            .create_function(|_, value: Value| Ok(format!("native:{}", value.type_name())))
            .unwrap();
        lua.globals().set("require", native).unwrap();

        let module: Table = lua.load(&script).eval().expect("bundle chunk must load");
        let attempt: mlua::Function = module.get("attempt").unwrap();

        // A non-string argument reaches the captured native require.
        let delegated: String = attempt.call(lua.create_table().unwrap()).unwrap();
        assert_eq!(delegated, "native:table");

        // An unresolved *string* is still a loud bundler error, not a
        // fallback — and it names the requiring module, since the argument
        // value alone makes two call sites print identically.
        let err = attempt.call::<Value>("nope").unwrap_err();
        let message = err.to_string();
        assert!(
            message.contains("lest cloud bundle: unresolved require(nope) in synthetic"),
            "string miss must stay a loud error naming the module, got: {message}"
        );
    }

    /// The exact shape from the field report: a require of a DataModel path is
    /// invisible to the static scan and must not block bundling — it resolves
    /// at runtime through the delegation path.
    #[test]
    fn dynamic_instance_requires_do_not_block_bundling() {
        let root = repo_root();
        let dir = tempfile::tempdir().unwrap();
        let spec = dir.path().join("dynamic.spec.luau");
        std::fs::write(
            &spec,
            "local ServerStorage = game:GetService('ServerStorage')\n\
             local Bin = require(ServerStorage.ChiefTests.packages.bin.src)\n\
             return Bin\n",
        )
        .unwrap();

        let specs = vec![SpecEntry {
            name: "dynamic.spec".to_string(),
            path: spec,
        }];
        let input = BundleInput {
            core_entry: &core_entry(&root),
            specs: &specs,
            name_filter: None,
            head: Head::Cloud,
            deadline_ms: 1000,
            place: None,
        };
        let bundle = bundle(&input).expect("a dynamic instance require must not block bundling");
        assert!(
            bundle.script.contains("ChiefTests"),
            "the spec body must inline"
        );
        // Invisible to the static scan means unwarned too — a dynamic
        // instance require is the supported pattern, not a miss.
        assert_eq!(bundle.unresolved, vec![]);
    }

    /// The headline of the rojo-mapping milestone: a string require of a
    /// module the project file maps into the place delegates to the engine —
    /// and neither the module nor its dependencies are bundled, because the
    /// place provides that whole subtree.
    #[test]
    fn mapped_requires_delegate_to_the_place_and_are_not_bundled() {
        let root = repo_root();
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("fixtures")).unwrap();
        std::fs::write(
            dir.path().join("spec.spec.luau"),
            "--!strict\nlocal Recorder = require('./fixtures/recorder')\nreturn nil\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("fixtures/recorder.luau"),
            "--!strict\nlocal Dep = require('./dep')\nreturn { marker = 'RECORDER_BODY', dep = Dep }\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("fixtures/dep.luau"),
            "return { marker = 'DEP_BODY' }\n",
        )
        .unwrap();
        let place = VirtualDataModel::from_json(
            dir.path(),
            r#"{"name":"t","tree":{"$className":"DataModel",
                "ServerStorage":{"ChiefTests":{"$path":"fixtures"}}}}"#,
        )
        .unwrap();

        let specs = vec![SpecEntry {
            name: "spec.spec".to_string(),
            path: dir.path().join("spec.spec.luau"),
        }];
        let input = BundleInput {
            core_entry: &core_entry(&root),
            specs: &specs,
            name_filter: None,
            head: Head::Cloud,
            deadline_ms: 1000,
            place: Some(&place),
        };
        let bundle = bundle(&input).unwrap();

        assert!(
            bundle
                .script
                .contains("['./fixtures/recorder'] = {'ServerStorage', 'ChiefTests', 'recorder'}"),
            "the spec's require must delegate by DataModel path"
        );
        // The place provides the module and everything below it.
        assert!(!bundle.script.contains("RECORDER_BODY"));
        assert!(!bundle.script.contains("DEP_BODY"));
        // A delegated require is not an unresolved one.
        assert_eq!(bundle.unresolved, vec![]);
    }

    /// A project file that maps lest/core itself (a repo-root `$path` will)
    /// must not delegate the framework: the suite has to run against the copy
    /// this CLI bundled, or a stale place supplies a second, older lest/core.
    #[test]
    fn core_never_delegates_even_when_mapped() {
        let root = repo_root();
        let spec = root.join("tests/core/expect.spec.luau");
        // Map the framework's own directory into the place.
        let place = VirtualDataModel::from_json(
            &root,
            r#"{"name":"t","tree":{"$className":"DataModel",
                "ServerStorage":{"core":{"$path":"luau/core"}}}}"#,
        )
        .unwrap();
        let specs = vec![SpecEntry {
            name: "expect.spec".to_string(),
            path: spec,
        }];
        let input = BundleInput {
            core_entry: &core_entry(&root),
            specs: &specs,
            name_filter: None,
            head: Head::Cloud,
            deadline_ms: 1000,
            place: Some(&place),
        };
        let bundle = bundle(&input).unwrap();
        // Core still inlines in full…
        assert!(bundle.script.contains("expect.luau"));
        // …and no require anywhere delegated (every `__place` stays empty).
        assert!(
            !bundle.script.contains("__place = {["),
            "a delegated framework module would run the place's copy"
        );
    }

    /// Executes the generated delegation in an embedded VM: pure-Luau stubs
    /// stand in for `game` and the engine's `require`, proving the emitted
    /// walk finds the instance — and names the exact missing segment when the
    /// place is stale.
    #[test]
    fn generated_place_delegation_walks_instances_at_runtime() {
        use mlua::{Lua, Table};

        let mut script = String::new();
        script.push_str(PRELUDE);
        let mut place_mappings = BTreeMap::new();
        place_mappings.insert(
            "./fixtures/recorder".to_string(),
            vec![
                "ServerStorage".to_string(),
                "ChiefTests".to_string(),
                "recorder".to_string(),
            ],
        );
        write_module_factory(
            &mut script,
            "synthetic",
            "t0",
            "return { load = function () return require('./fixtures/recorder') end }\n",
            &BTreeMap::new(),
            &place_mappings,
        );
        script.push_str("return __lest_require('t0')\n");

        let stubs = |with_recorder: bool| {
            format!(
                "local function node (name, children)\n\
                 \treturn {{ Name = name, FindFirstChild = function (self, child) return children[child] end }}\n\
                 end\n\
                 local chief = node('ChiefTests', {{}})\n\
                 if {with_recorder} then\n\
                 \tchief = node('ChiefTests', {{ recorder = node('recorder', {{}}) }})\n\
                 end\n\
                 local storage = node('ServerStorage', {{ ChiefTests = chief }})\n\
                 game = {{ GetService = function (self, name) return storage end }}\n\
                 require = function (instance) return 'native:' .. instance.Name end\n",
            )
        };

        // The instance exists: the walk reaches it and the engine's require
        // receives the Instance itself.
        let lua = Lua::new();
        lua.load(stubs(true)).exec().unwrap();
        let module: Table = lua.load(&script).eval().expect("bundle chunk must load");
        let load: mlua::Function = module.get("load").unwrap();
        let delegated: String = load.call(()).unwrap();
        assert_eq!(delegated, "native:recorder");

        // The instance is missing: a precise stale-place error, not a nil
        // index downstream.
        let lua = Lua::new();
        lua.load(stubs(false)).exec().unwrap();
        let module: Table = lua.load(&script).eval().expect("bundle chunk must load");
        let load: mlua::Function = module.get("load").unwrap();
        let err = load.call::<mlua::Value>(()).unwrap_err().to_string();
        assert!(
            err.contains("nothing exists at ServerStorage.ChiefTests.recorder"),
            "{err}"
        );
        assert!(err.contains("is the uploaded place current?"), "{err}");
    }

    /// The source map's core invariant, verified against the emitted script
    /// itself so the line accounting cannot drift from what
    /// `write_module_factory` really wrote: every span's bundle lines are
    /// exactly its module's source lines, for disk and embedded modules both.
    #[test]
    fn source_map_spans_reproduce_each_module_verbatim() {
        let root = repo_root();
        let spec = root.join("tests/core/expect.spec.luau");
        let specs = vec![SpecEntry {
            name: "expect.spec".to_string(),
            path: spec,
        }];
        let input = BundleInput {
            core_entry: &core_entry(&root),
            specs: &specs,
            name_filter: None,
            head: Head::Cloud,
            deadline_ms: 1000,
            place: None,
        };
        let bundle = bundle(&input).unwrap();

        let lines: Vec<&str> = bundle.script.lines().collect();
        assert!(!bundle.source_map.spans.is_empty());
        for span in &bundle.source_map.spans {
            let source = match &span.file {
                Some(file) => std::fs::read_to_string(file).unwrap(),
                None => {
                    let embedded = EMBEDDED
                        .iter()
                        .find(|m| span.label.ends_with(m.name))
                        .expect("a file-less span must be an embedded module");
                    embedded.source.to_string()
                }
            };
            let source = source.strip_prefix('\u{feff}').unwrap_or(&source);
            let mut src_lines = 0;
            for (offset, src_line) in source.lines().enumerate() {
                assert_eq!(
                    lines[span.start_line - 1 + offset],
                    src_line,
                    "span for {} drifted at offset {offset}",
                    span.label
                );
                src_lines += 1;
            }
            assert_eq!(span.line_count, src_lines, "line count for {}", span.label);
        }
    }

    #[test]
    fn source_map_rejects_scaffolding_lines() {
        let root = repo_root();
        let spec = root.join("tests/core/expect.spec.luau");
        let specs = vec![SpecEntry {
            name: "expect.spec".to_string(),
            path: spec,
        }];
        let input = BundleInput {
            core_entry: &core_entry(&root),
            specs: &specs,
            name_filter: None,
            head: Head::Cloud,
            deadline_ms: 1000,
            place: None,
        };
        let map = bundle(&input).unwrap().source_map;

        let span = &map.spans[0];
        // Body edges resolve to module-local lines…
        let (first, line) = map.resolve(span.start_line).unwrap();
        assert_eq!((first.label.as_str(), line), (span.label.as_str(), 1));
        let last = span.start_line + span.line_count - 1;
        assert_eq!(map.resolve(last).unwrap().1, span.line_count);
        // …while the factory scaffolding on either side belongs to no module:
        // the shim above the body, the `end` below it.
        assert!(map.resolve(span.start_line - 1).is_none());
        assert!(map.resolve(last + 1).is_none());
        // The prelude and out-of-range coordinates map nowhere.
        assert!(map.resolve(1).is_none());
        assert!(map.resolve(0).is_none());
        assert!(map.resolve(usize::MAX).is_none());
    }

    /// The other half of the field report: `require('src')` failed in the
    /// engine with neither the file nor the line. The bundler knows both at
    /// bundle time; it reports them so the CLI can warn before the upload.
    #[test]
    fn unresolvable_string_requires_are_reported_with_call_sites() {
        let root = repo_root();
        let dir = tempfile::tempdir().unwrap();
        let spec = dir.path().join("bad.spec.luau");
        std::fs::write(
            &spec,
            "--!strict\n\
             local bare = require('src')\n\
             local missing = require('./missing')\n\
             local fs = require('@lune/fs')\n\
             return nil\n",
        )
        .unwrap();

        let specs = vec![SpecEntry {
            name: "bad.spec".to_string(),
            path: spec.clone(),
        }];
        let input = BundleInput {
            core_entry: &core_entry(&root),
            specs: &specs,
            name_filter: None,
            head: Head::Cloud,
            deadline_ms: 1000,
            place: None,
        };
        let bundle = bundle(&input).expect("unresolvable requires must not block bundling");

        let spec_key = normalize(&spec);
        let misses: Vec<(&str, usize)> = bundle
            .unresolved
            .iter()
            .filter(|miss| miss.file == spec_key)
            .map(|miss| (miss.spec.as_str(), miss.line))
            .collect();
        // The builtin is absent: legal dead code in a shared module, so it
        // earns no warning. The other two carry their call-site lines.
        assert_eq!(misses, vec![("src", 2), ("./missing", 3)]);
        // Reasons are one-line fragments a warning body can carry.
        for miss in &bundle.unresolved {
            assert!(!miss.reason.contains('\n'), "multi-line: {}", miss.reason);
        }
    }

    #[test]
    fn name_filter_is_embedded_when_present() {
        let root = repo_root();
        let spec = root.join("tests/core/expect.spec.luau");
        let specs = vec![SpecEntry {
            name: "expect.spec".to_string(),
            path: spec,
        }];
        let input = BundleInput {
            core_entry: &core_entry(&root),
            specs: &specs,
            name_filter: Some("adds numbers"),
            head: Head::Cloud,
            deadline_ms: 5000,
            place: None,
        };
        let script = bundle(&input).unwrap().script;
        assert!(script.contains("nameFilter = 'adds numbers'"));
        assert!(script.contains("deadlineMs = 5000"));
    }

    #[test]
    fn escaping_survives_quotes_in_filter() {
        assert_eq!(luau_escape("it's fine"), "it\\'s fine");
        assert_eq!(luau_escape("a\nb"), "a\\nb");
    }

    #[test]
    fn game_requires_delegate_to_place_and_report_invalid_paths() {
        let root = repo_root();
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src/shared")).unwrap();
        std::fs::write(
            dir.path().join("src/shared/Util.luau"),
            "return { marker = 'UTIL_BODY' }\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join(".luaurc"),
            r#"{ "aliases": { "shared": "@game/ReplicatedStorage/Shared" } }"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("spec.spec.luau"),
            "--!strict\n\
             local a = require('@game/ReplicatedStorage/Shared/Util')\n\
             local b = require('@shared/Util')\n\
             local c = require('@game/ReplicatedStorage/Nope')\n\
             return nil\n",
        )
        .unwrap();
        let place = VirtualDataModel::from_json(
            dir.path(),
            r#"{"name":"t","tree":{"$className":"DataModel",
                "ReplicatedStorage":{"Shared":{"$path":"src/shared"}}}}"#,
        )
        .unwrap();
        let specs = vec![SpecEntry {
            name: "spec.spec".to_string(),
            path: dir.path().join("spec.spec.luau"),
        }];
        let input = BundleInput {
            core_entry: &core_entry(&root),
            specs: &specs,
            name_filter: None,
            head: Head::Cloud,
            deadline_ms: 1000,
            place: Some(&place),
        };
        let built = bundle(&input).unwrap();
        assert!(built.script.contains(
            "['@game/ReplicatedStorage/Shared/Util'] = {'ReplicatedStorage', 'Shared', 'Util'}"
        ));
        assert!(
            built
                .script
                .contains("['@shared/Util'] = {'ReplicatedStorage', 'Shared', 'Util'}")
        );
        assert!(!built.script.contains("UTIL_BODY"));
        assert_eq!(built.unresolved.len(), 1);
        assert_eq!(built.unresolved[0].spec, "@game/ReplicatedStorage/Nope");
        assert!(
            built.unresolved[0]
                .reason
                .contains("no instance at `ReplicatedStorage.Nope`")
        );
    }
}
