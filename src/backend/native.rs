//! The native backend: the embedded Luau VM, lest's fast path for pure-logic
//! suites and the only backend fast enough for watch mode.
//!
//! Each spec file gets a fresh Luau VM and a fresh [`Loader`] — its own module
//! cache — and files are distributed across a worker pool. Nothing is shared
//! between spec files: isolation is per-VM, and a module required by two specs
//! is read and compiled once per spec, not once per run. That is the price of
//! real isolation, and it is deliberate; one spec's mutation of a shared module
//! table must not be visible to the next.
//!
//! Within one VM the framework is loaded first; the spec's own relative require
//! of lest/core resolves to the same normalized path and hits *that VM's* module
//! cache, so the spec and the runner share one framework instance. Runtime
//! builtins (`@lune/*`, `@lute/*`) are refused with a pointer to the backend
//! that has them — no environment is ever faked.
//!
//! Coverage (native-only) compiles every module with Luau's statement-coverage
//! level and, after the run, walks each loaded function's recorded hit counts
//! into a per-file line map. Aggregation across the worker pool sums hit counts
//! and unions the instrumentable-line set.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use crate::report::{Event, Failure, check_protocol_version};
use crate::resolve::{
    ResolveError, Resolved, Resolver, VirtualDataModel, normalize, on_disk_spelling,
};
use mlua::luau::InterruptHandle;
use mlua::{Error as LuaError, Function, Lua, Table, Value, VmState, chunk::Compiler};

use crate::backend::{EventSink, SuitePlan, display_rel};
use crate::error::ToolError;

/// Per-file instrumentable line → hit count, aggregated for a whole run.
pub type CoverageMap = HashMap<PathBuf, BTreeMap<u32, u64>>;

/// One spec file's execution result: its event stream plus (when coverage is
/// on) the per-file line hits recorded in its VM. Extracted as an alias to keep
/// the parallel result-slot type readable (and clippy's `type_complexity`
/// quiet).
type SpecOutput = (Vec<Event>, CoverageMap);
type SpecResult = Result<SpecOutput, ToolError>;

/// Require bookkeeping for one VM: the stack of files currently being loaded
/// (for relative resolution and cycle detection), the module cache keyed by
/// normalized absolute path, and — when coverage is on — the loaded functions
/// retained so their hit counts can be read after the run.
struct Loader {
    stack: RefCell<Vec<PathBuf>>,
    cache: RefCell<HashMap<PathBuf, Value>>,
    coverage: bool,
    /// Retained `(attribution path, function)` pairs. The path here is the
    /// file's *on-disk spelling*, never the folded cache key: coverage display
    /// paths and the case-sensitive `[coverage] exclude` globs consume it.
    functions: RefCell<Vec<(PathBuf, Function)>>,
    /// Folded identity key → on-disk spelling, memoized so every load of one
    /// file attributes coverage to exactly one spelling (two spellings of one
    /// file in the map would double-count its lines).
    spellings: RefCell<HashMap<PathBuf, PathBuf>>,
    /// Memoizes `.luaurc` lookups for this VM's lifetime; discarded with it.
    resolver: Resolver,
}

pub fn run(
    plan: &SuitePlan,
    on_event: &mut EventSink,
    mut coverage_out: Option<&mut CoverageMap>,
) -> Result<(), ToolError> {
    let place: Option<Result<Arc<VirtualDataModel>, ResolveError>> = plan
        .rojo_project
        .as_deref()
        .map(|project| VirtualDataModel::from_project_file(project).map(Arc::new));
    let watchdog = Watchdog::start(plan.timeout);
    let workers = effective_workers(plan);
    let results = if workers <= 1 {
        plan.specs
            .iter()
            .map(|spec| run_spec_caught(plan, spec, place.as_ref(), &watchdog))
            .collect::<Vec<_>>()
    } else {
        run_parallel(plan, workers, place.as_ref(), &watchdog)
    };

    // A run that loaded spec files but never produced one test outcome means
    // the framework or the specs failed to register anything — a false green we
    // refuse, matching the spawned-runtime and cloud guards. Native is the
    // *default* backend, so this is the one place the guard matters most.
    let mut outcomes = 0usize;

    for (spec, result) in plan.specs.iter().zip(results) {
        let (events, coverage) = result.map_err(|e| {
            ToolError::new(format!(
                "cannot run {} on the native backend: {e}",
                display_rel(spec, &plan.root)
            ))
        })?;
        for event in &events {
            if let Event::RunStart {
                protocol_version, ..
            } = event
            {
                check_protocol_version(*protocol_version).map_err(|e| {
                    ToolError::new(format!(
                        "framework/CLI protocol mismatch in {}: {e}",
                        display_rel(spec, &plan.root)
                    ))
                })?;
            }
            if matches!(
                event,
                Event::TestPass { .. } | Event::TestFail { .. } | Event::TestSkip { .. }
            ) {
                outcomes += 1;
            }
            on_event(Some(spec), event);
        }
        if let Some(out) = coverage_out.as_deref_mut() {
            merge_coverage(out, coverage);
        }
    }

    // A name filter legitimately produces zero outcomes, so it disarms the
    // guard — the CLI reports the no-match case itself, with a message that
    // names the real cause instead of blaming the framework.
    if !plan.specs.is_empty() && outcomes == 0 && plan.name_filter.is_none() {
        return Err(ToolError::new(format!(
            "native suite \"{}\" ran {} spec file(s) but produced no test outcomes — the specs \
             likely registered nothing, or reached a second copy of lest/core",
            plan.name,
            plan.specs.len()
        )));
    }
    Ok(())
}

/// Sums `incoming` hit counts into `acc`, unioning the instrumentable-line set.
fn merge_coverage(acc: &mut CoverageMap, incoming: CoverageMap) {
    for (file, lines) in incoming {
        let entry = acc.entry(file).or_default();
        for (line, hits) in lines {
            *entry.entry(line).or_insert(0) += hits;
        }
    }
}

fn effective_workers(plan: &SuitePlan) -> usize {
    let configured = if plan.workers == 0 {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
    } else {
        plan.workers
    };
    configured.min(plan.specs.len().max(1))
}

/// Work-steals spec files across a scoped thread pool. Each worker owns its
/// VMs outright (`Lua` never crosses threads); results are collected per
/// file and replayed in file order so output stays deterministic.
fn run_parallel(
    plan: &SuitePlan,
    workers: usize,
    place: Option<&Result<Arc<VirtualDataModel>, ResolveError>>,
    watchdog: &Watchdog,
) -> Vec<SpecResult> {
    let next = AtomicUsize::new(0);
    let slots: Mutex<Vec<Option<SpecResult>>> =
        Mutex::new((0..plan.specs.len()).map(|_| None).collect());

    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    if index >= plan.specs.len() {
                        break;
                    }
                    let result = run_spec_caught(plan, &plan.specs[index], place, watchdog);
                    let mut slots = slots.lock().unwrap_or_else(PoisonError::into_inner);
                    slots[index] = Some(result);
                }
            });
        }
    });

    slots
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner)
        .into_iter()
        .map(|slot| slot.expect("every spec slot filled"))
        .collect()
}

/// Best-effort rendering of a panic payload; `panic!` produces a `&str` or a
/// `String` and nothing else in practice.
fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic payload".to_string()
    }
}

const VM_MEMORY_LIMIT_BYTES: usize = 512 * 1024 * 1024;

fn now_nanos(origin: Instant) -> u64 {
    u64::try_from(origin.elapsed().as_nanos())
        .unwrap_or(u64::MAX)
        .max(1)
}

/// Shared deadline slot watched by [`Watchdog`] for a single VM.
/// `deadline_nanos == 0` means disarmed; otherwise it is nanoseconds since
/// `Watchdog::origin` (`>= 1`).
struct DeadlineSlot {
    deadline_nanos: AtomicU64,
    handle: InterruptHandle,
}

impl DeadlineSlot {
    fn arm_after(&self, origin: Instant, timeout: Duration) {
        let now = now_nanos(origin);
        let delta = u64::try_from(timeout.as_nanos()).unwrap_or(u64::MAX);
        self.deadline_nanos
            .store(now.saturating_add(delta).max(1), Ordering::Release);
    }

    fn clear(&self) {
        self.deadline_nanos.store(0, Ordering::Release);
    }
}

struct WatchdogState {
    shutdown: bool,
    slots: Vec<Arc<DeadlineSlot>>,
}

/// Single per-suite watchdog thread that leaves Luau's native `interrupt`
/// callback unset while tests run within budget (zero safepoint overhead) and
/// only arms `InterruptHandle` after a VM's deadline expires.
struct Watchdog {
    origin: Instant,
    shared: Arc<(Mutex<WatchdogState>, Condvar)>,
    thread: Option<std::thread::JoinHandle<()>>,
}

struct SlotGuard {
    slot: Arc<DeadlineSlot>,
    shared: Arc<(Mutex<WatchdogState>, Condvar)>,
}

impl Drop for SlotGuard {
    fn drop(&mut self) {
        self.slot.clear();
        self.slot.handle.disarm();
        let (lock, _) = &*self.shared;
        let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
        state.slots.retain(|entry| !Arc::ptr_eq(entry, &self.slot));
    }
}

impl Watchdog {
    fn start(timeout: Duration) -> Self {
        let origin = Instant::now();
        let shared = Arc::new((
            Mutex::new(WatchdogState {
                shutdown: false,
                slots: Vec::new(),
            }),
            Condvar::new(),
        ));
        let poll = (timeout / 4).clamp(Duration::from_millis(1), Duration::from_millis(25));
        let recheck = poll.min(Duration::from_millis(20));
        let thread_shared = Arc::clone(&shared);
        let thread = std::thread::Builder::new()
            .name("lest-watchdog".to_string())
            .spawn(move || {
                let (lock, cvar) = &*thread_shared;
                let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
                loop {
                    if state.shutdown {
                        return;
                    }
                    let now = now_nanos(origin);
                    let mut min_wait = poll;
                    for slot in &state.slots {
                        let deadline = slot.deadline_nanos.load(Ordering::Acquire);
                        if deadline == 0 {
                            continue;
                        }
                        if now >= deadline {
                            slot.handle.arm();
                            min_wait = min_wait.min(recheck);
                        } else {
                            let remaining =
                                Duration::from_nanos(deadline - now).max(Duration::from_millis(1));
                            min_wait = min_wait.min(remaining);
                        }
                    }
                    let (next_state, _) = cvar
                        .wait_timeout(state, min_wait)
                        .unwrap_or_else(PoisonError::into_inner);
                    state = next_state;
                }
            })
            .ok();
        Self {
            origin,
            shared,
            thread,
        }
    }

    fn register(&self, handle: InterruptHandle) -> SlotGuard {
        let slot = Arc::new(DeadlineSlot {
            deadline_nanos: AtomicU64::new(0),
            handle,
        });
        let (lock, _) = &*self.shared;
        let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
        state.slots.push(Arc::clone(&slot));
        drop(state);
        SlotGuard {
            slot,
            shared: Arc::clone(&self.shared),
        }
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.shared;
        let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
        state.shutdown = true;
        cvar.notify_all();
        drop(state);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn run_spec_caught(
    plan: &SuitePlan,
    spec: &Path,
    place: Option<&Result<Arc<VirtualDataModel>, ResolveError>>,
    watchdog: &Watchdog,
) -> SpecResult {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run_spec_file(plan, spec, place, watchdog)
    }))
    .unwrap_or_else(|payload| {
        Err(ToolError::new(format!(
            "the native worker panicked: {}",
            panic_message(&*payload)
        )))
    })
}

fn run_spec_file(
    plan: &SuitePlan,
    spec: &Path,
    place: Option<&Result<Arc<VirtualDataModel>, ResolveError>>,
    watchdog: &Watchdog,
) -> SpecResult {
    let lua = Lua::new();
    let _ = lua.set_memory_limit(VM_MEMORY_LIMIT_BYTES);
    if plan.coverage {
        // Statement-level coverage is enough for line hits and keeps the
        // recorded data small; expression coverage (level 2) is verbose.
        lua.set_compiler(Compiler::new().set_coverage_level(1));
    }
    let timeout = plan.timeout;
    let origin = watchdog.origin;
    // Timeout detection is this flag, never the error message text: a test
    // that raises the same phrase the interrupt uses must not be misreported
    // as a timeout, so only the interrupt path may arm it.
    let timed_out = Rc::new(Cell::new(false));
    let slot_ref: Rc<RefCell<Option<Arc<DeadlineSlot>>>> = Rc::new(RefCell::new(None));

    let handle = {
        let timed_out = Rc::clone(&timed_out);
        let slot_ref = Rc::clone(&slot_ref);
        lua.set_interrupt_oneshot(move |_| {
            let Some(slot) = slot_ref.borrow().clone() else {
                return Ok(VmState::Continue);
            };
            let deadline = slot.deadline_nanos.load(Ordering::Acquire);
            if deadline == 0 || now_nanos(origin) < deadline {
                return Ok(VmState::Continue);
            }
            if timed_out.get() {
                // Strike 2: user code swallowed Strike 1 in a `pcall`; keep
                // re-arming until execution unwinds out of the runaway test.
                slot.handle.arm();
            } else {
                timed_out.set(true);
            }
            Err(LuaError::RuntimeError(format!(
                "test timed out after {}ms",
                timeout.as_millis()
            )))
        })
    };
    let slot_guard = watchdog.register(handle);
    *slot_ref.borrow_mut() = Some(Arc::clone(&slot_guard.slot));

    let loader = Rc::new(Loader {
        stack: RefCell::new(Vec::new()),
        cache: RefCell::new(HashMap::new()),
        coverage: plan.coverage,
        functions: RefCell::new(Vec::new()),
        spellings: RefCell::new(HashMap::new()),
        resolver: Resolver::with_place_result(place.cloned()),
    });

    let require = {
        let loader = Rc::clone(&loader);
        lua.create_function(move |lua, spec_str: String| {
            let from = loader.stack.borrow().last().cloned().ok_or_else(|| {
                // The loader stack is only populated while a module is
                // loading, so a require from a test body (or any deferred
                // function) lands here. The bare "outside of a module"
                // phrasing cost a consumer a debugging round — say what
                // to do, not just what happened.
                LuaError::runtime(
                    "require() on the native backend resolves only while a spec file is \
                         loading — move this require to the top of the file",
                )
            })?;
            match loader.resolver.resolve(&from, &spec_str) {
                Ok(Resolved::File(path)) => load_module(lua, &loader, &path),
                Ok(Resolved::Builtin { runtime, module }) => Err(LuaError::runtime(format!(
                    "require(\"{module}\") needs the {runtime} runtime — the native backend has \
                     no runtime APIs; set `backend = \"{runtime}\"` on this suite in lest.toml"
                ))),
                Err(err) => Err(LuaError::runtime(err.to_string())),
            }
        })
        .map_err(|e| ToolError::new(format!("cannot install require into the VM: {e}")))?
    };
    lua.globals()
        .set("require", require)
        .map_err(|e| ToolError::new(e.to_string()))?;

    let core_value = load_module(&lua, &loader, &plan.core_entry).map_err(|e| {
        ToolError::new(format!(
            "cannot load lest/core from {}: {e}",
            plan.core_entry.display()
        ))
    })?;
    let core = match core_value {
        Value::Table(table) => table,
        other => {
            return Err(ToolError::new(format!(
                "lest/core returned a {} instead of a table",
                other.type_name()
            )));
        }
    };
    core.get::<Function>("reset")
        .and_then(|f| f.call::<()>(()))
        .map_err(|e| ToolError::new(format!("cannot reset lest/core: {e}")))?;

    let events: Rc<RefCell<Vec<Event>>> = Rc::new(RefCell::new(Vec::new()));

    // Collection phase: loading the spec registers its tests. A spec that
    // fails to load is a failing spec, not a broken tool.
    slot_guard.slot.arm_after(origin, timeout);
    if let Err(load_err) = load_module(&lua, &loader, spec) {
        slot_guard.slot.clear();
        slot_guard.slot.handle.disarm();
        events.borrow_mut().push(Event::TestFail {
            path: vec![display_rel(spec, &plan.root)],
            name: "(load)".to_string(),
            duration_ms: 0.0,
            failure: Failure::Error {
                message: load_err.to_string(),
                trace: None,
            },
            origin: None,
        });
        let collected = std::mem::take(&mut *events.borrow_mut());
        lua.remove_interrupt();
        return Ok((collected, collect_coverage(plan, &loader)));
    }

    let emit = {
        let events = Rc::clone(&events);
        let timed_out = Rc::clone(&timed_out);
        let slot = Arc::clone(&slot_guard.slot);
        lua.create_function(move |_, table: Table| {
            let event = event_from_table(&table).map_err(LuaError::runtime)?;
            match event {
                Event::TestStart { .. }
                | Event::TestPass { .. }
                | Event::TestFail { .. }
                | Event::TestSkip { .. } => {
                    timed_out.set(false);
                    slot.handle.disarm();
                    slot.arm_after(origin, timeout);
                }
                _ => {}
            }
            events.borrow_mut().push(event);
            Ok(())
        })
        .map_err(|e| ToolError::new(e.to_string()))?
    };

    let options = match &plan.name_filter {
        Some(filter) => {
            let table = lua
                .create_table()
                .map_err(|e| ToolError::new(e.to_string()))?;
            table
                .set("nameFilter", filter.as_str())
                .map_err(|e| ToolError::new(e.to_string()))?;
            Value::Table(table)
        }
        None => Value::Nil,
    };

    // A timeout swallowed by a pcall during collection must not pre-arm the
    // flag before a single test has run.
    timed_out.set(false);
    slot_guard.slot.handle.disarm();
    slot_guard.slot.arm_after(origin, timeout);
    if let Err(err) = core
        .get::<Function>("run")
        .and_then(|f| f.call::<()>((emit, options)))
    {
        // core wraps each `it` body in a pcall, so an ordinary test error is
        // already reported as a `test_fail`. A timeout interrupt, however, can
        // escape core.run (it fires between tests or unwinds through code core
        // does not pcall). That is still a *test* failure — surfacing it as a
        // tool error would misclassify a slow test as a broken tool — so it
        // becomes a synthetic `test_fail` (exit 1). Anything else is a genuine
        // tool error (exit 2). The `timed_out` flag, set only by the interrupt
        // path, is what distinguishes the two — matching on the message text
        // would let a test that raises the same phrase forge a timeout.
        let message = err.to_string();
        if timed_out.get() {
            events.borrow_mut().push(Event::TestFail {
                path: vec![display_rel(spec, &plan.root)],
                name: "(timeout)".to_string(),
                duration_ms: timeout.as_millis() as f64,
                failure: Failure::Error {
                    message: format!("test timed out after {}ms", timeout.as_millis()),
                    trace: None,
                },
                origin: None,
            });
        } else {
            return Err(ToolError::new(format!("test run aborted: {message}")));
        }
    }

    // Take rather than clone: the Rc is still shared with the `emit` closure the
    // VM holds, so `try_unwrap` is not available and a full clone of every
    // event would be pure waste.
    slot_guard.slot.clear();
    slot_guard.slot.handle.disarm();
    lua.remove_interrupt();
    let collected = std::mem::take(&mut *events.borrow_mut());
    Ok((collected, collect_coverage(plan, &loader)))
}

/// Reads coverage back out of the retained functions. Empty when coverage was
/// not requested. Line index maps directly to source line number; Luau reports
/// `-1` for non-instrumentable lines, which are dropped.
fn collect_coverage(plan: &SuitePlan, loader: &Loader) -> CoverageMap {
    if !plan.coverage {
        return CoverageMap::new();
    }
    let mut map = CoverageMap::new();
    for (path, function) in loader.functions.borrow().iter() {
        let lines = map.entry(path.clone()).or_default();
        function.coverage(|info| {
            for (line, &hits) in info.hits.iter().enumerate() {
                if hits >= 0 {
                    *lines.entry(line as u32).or_insert(0) += hits as u64;
                }
            }
        });
    }
    map
}

fn load_module(lua: &Lua, loader: &Loader, path: &Path) -> mlua::Result<Value> {
    // Identity is the *folded* key, per the Loader contract. Spec files arrive
    // here in their on-disk spelling (from `plan.specs`) while everything the
    // resolver produces arrives folded — on a case-insensitive host those are
    // one module, and an unfolded key would let a cycle back through the spec
    // (spec → helper → spec) miss both the cache and the cycle check and
    // re-execute the spec body. `normalize` is idempotent for keys the
    // resolver already folded.
    let key = normalize(path);
    if let Some(cached) = loader.cache.borrow().get(&key) {
        return Ok(cached.clone());
    }
    if loader.stack.borrow().iter().any(|entry| entry == &key) {
        return Err(LuaError::runtime(format!(
            "cyclic require detected at {}",
            path.display()
        )));
    }
    let source = std::fs::read_to_string(path)
        .map_err(|e| LuaError::runtime(format!("cannot read {}: {e}", path.display())))?;
    // Windows editors love UTF-8 BOMs; the Luau parser does not.
    let source = source.strip_prefix('\u{feff}').unwrap_or(&source);

    struct StackGuard<'a>(&'a RefCell<Vec<PathBuf>>);
    impl Drop for StackGuard<'_> {
        fn drop(&mut self) {
            self.0.borrow_mut().pop();
        }
    }

    loader.stack.borrow_mut().push(key.clone());
    let _stack_guard = StackGuard(&loader.stack);
    let compiled = lua
        .load(source)
        .set_name(format!("@{}", path.display()))
        .into_function();
    let result = compiled.and_then(|f| {
        let value = f.call::<Value>(())?;
        if loader.coverage {
            let attribution = attribution_spelling(loader, &key, path);
            loader.functions.borrow_mut().push((attribution, f));
        }
        Ok(value)
    });

    let value = result?;
    loader.cache.borrow_mut().insert(key, value.clone());
    Ok(value)
}

/// One on-disk spelling per module, memoized under its folded identity key —
/// however a file is reached (original spelling from `plan.specs`, folded from
/// the resolver), its coverage lands on a single map entry, so one file can
/// never appear under two casings and double-count its lines.
fn attribution_spelling(loader: &Loader, key: &Path, path: &Path) -> PathBuf {
    if let Some(known) = loader.spellings.borrow().get(key) {
        return known.clone();
    }
    let spelling = on_disk_spelling(path);
    loader
        .spellings
        .borrow_mut()
        .insert(key.to_path_buf(), spelling.clone());
    spelling
}

/// Manual event decoding instead of serde-through-Lua: explicit field errors,
/// and an empty Luau table decodes as an empty path rather than an ambiguous
/// empty map.
fn event_from_table(table: &Table) -> Result<Event, String> {
    let kind = get_string(table, "kind")?;
    let event = match kind.as_str() {
        "run_start" => Event::RunStart {
            spec_count: get_u32(table, "specCount")?,
            protocol_version: get_u32(table, "protocolVersion")?,
        },
        "suite_start" => Event::SuiteStart {
            path: get_path(table)?,
        },
        "test_start" => Event::TestStart {
            path: get_path(table)?,
            name: get_string(table, "name")?,
        },
        "test_pass" => Event::TestPass {
            path: get_path(table)?,
            name: get_string(table, "name")?,
            duration_ms: get_f64(table, "durationMs")?,
        },
        "test_fail" => Event::TestFail {
            path: get_path(table)?,
            name: get_string(table, "name")?,
            duration_ms: get_f64(table, "durationMs")?,
            failure: failure_from_table(table)?,
            origin: get_opt_string(table, "origin")?,
        },
        "test_skip" => Event::TestSkip {
            path: get_path(table)?,
            name: get_string(table, "name")?,
            reason: get_opt_string(table, "reason")?,
            focus_excluded: get_bool(table, "focusExcluded")?,
        },
        "snapshot" => Event::Snapshot {
            path: get_path(table)?,
            name: get_string(table, "name")?,
            key: get_string(table, "key")?,
            received: get_string(table, "received")?,
        },
        "run_end" => Event::RunEnd {
            passed: get_u32(table, "passed")?,
            failed: get_u32(table, "failed")?,
            skipped: get_u32(table, "skipped")?,
            focus_used: get_bool(table, "focusUsed")?,
        },
        other => return Err(format!("unknown event kind \"{other}\"")),
    };
    Ok(event)
}

fn failure_from_table(event: &Table) -> Result<Failure, String> {
    let failure: Table = event
        .get("failure")
        .map_err(|e| format!("test_fail event without failure table: {e}"))?;
    let failure_type = get_string(&failure, "type")?;
    match failure_type.as_str() {
        "assertion" => Ok(Failure::Assertion {
            message: get_string(&failure, "message")?,
            expected: get_opt_string(&failure, "expected")?,
            received: get_opt_string(&failure, "received")?,
        }),
        "error" => Ok(Failure::Error {
            message: get_string(&failure, "message")?,
            trace: get_opt_string(&failure, "trace")?,
        }),
        other => Err(format!("unknown failure type \"{other}\"")),
    }
}

fn get_string(table: &Table, key: &str) -> Result<String, String> {
    table
        .get::<String>(key)
        .map_err(|e| format!("event field \"{key}\": {e}"))
}

fn get_opt_string(table: &Table, key: &str) -> Result<Option<String>, String> {
    table
        .get::<Option<String>>(key)
        .map_err(|e| format!("event field \"{key}\": {e}"))
}

/// An absent optional boolean reads as `false`, matching the wire rule that a
/// nil field is simply off the wire.
fn get_bool(table: &Table, key: &str) -> Result<bool, String> {
    table
        .get::<Option<bool>>(key)
        .map(|value| value.unwrap_or(false))
        .map_err(|e| format!("event field \"{key}\": {e}"))
}

fn get_f64(table: &Table, key: &str) -> Result<f64, String> {
    table
        .get::<f64>(key)
        .map(|v| if v.is_finite() { v } else { 0.0 })
        .map_err(|e| format!("event field \"{key}\": {e}"))
}

fn get_u32(table: &Table, key: &str) -> Result<u32, String> {
    table
        .get::<u32>(key)
        .map_err(|e| format!("event field \"{key}\": {e}"))
}

fn get_path(table: &Table) -> Result<Vec<String>, String> {
    let path: Table = table
        .get("path")
        .map_err(|e| format!("event field \"path\": {e}"))?;
    let mut segments = Vec::with_capacity(path.raw_len());
    for segment in path.sequence_values::<String>() {
        segments.push(segment.map_err(|e| format!("event field \"path\": {e}"))?);
    }
    Ok(segments)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn write(path: &Path, contents: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    /// A minimal stand-in for lest/core: enough surface for `run_spec_file`
    /// (a `reset` and a `run`) without dragging the real framework into a
    /// fixture that only exists to exercise the loader's key production.
    const FAKE_CORE: &str =
        "return {\n\treset = function () end,\n\trun = function (emit, options) end,\n}\n";

    /// Coverage keys must carry the on-disk spelling, produced by the *real*
    /// loader — a fabricated map cannot catch the folded keys `resolve()`
    /// hands `load_module`, which broke the case-sensitive `Packages/**`
    /// exclude on Windows/macOS and lowercased every displayed path.
    #[test]
    fn coverage_keys_keep_on_disk_casing_through_the_real_loader() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(&root.join("core/init.luau"), FAKE_CORE);
        write(&root.join("Packages/Dep.luau"), "return { answer = 42 }\n");
        write(
            &root.join("Specs/Case.spec.luau"),
            "local dep = require('../Packages/Dep')\nreturn dep\n",
        );

        let spec = root.join("Specs/Case.spec.luau");
        let plan = SuitePlan {
            name: "unit".to_string(),
            specs: vec![spec.clone()],
            root: root.to_path_buf(),
            core_entry: normalize(&root.join("core/init.luau")),
            timeout: Duration::from_secs(5),
            workers: 1,
            name_filter: None,
            coverage: true,
            rojo_project: None,
            studio_executable: None,
            dotenv: HashMap::new(),
        };
        // On case-insensitive hosts, hand the loader a deliberately mangled
        // spelling — the filesystem still finds the file, and attribution must
        // come out in the on-disk spelling regardless of how it was reached.
        let spec_arg = if cfg!(any(windows, target_os = "macos")) {
            root.join("specs/CASE.SPEC.LUAU")
        } else {
            spec.clone()
        };
        let watchdog = Watchdog::start(plan.timeout);
        let (_events, coverage) = run_spec_file(&plan, &spec_arg, None, &watchdog).unwrap();

        let displays: Vec<String> = coverage
            .keys()
            .map(|key| key.to_string_lossy().replace('\\', "/"))
            .collect();
        // core + dependency + spec, each under exactly one spelling — a folded
        // and an unfolded key for one file would double-count its lines.
        assert_eq!(displays.len(), 3, "one key per file: {displays:?}");
        assert!(
            displays
                .iter()
                .any(|display| display.ends_with("Packages/Dep.luau")),
            "dependency must keep its on-disk casing: {displays:?}"
        );
        assert!(
            displays
                .iter()
                .any(|display| display.ends_with("Specs/Case.spec.luau")),
            "spec must keep its on-disk casing: {displays:?}"
        );
    }

    /// The audit's fix 3: a require cycle back through the spec file must hit
    /// the cycle check even though the spec entered the loader in its on-disk
    /// spelling while the resolver hands back a folded path.
    #[test]
    fn a_cycle_back_through_the_spec_is_detected_not_reexecuted() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(&root.join("core/init.luau"), FAKE_CORE);
        write(
            &root.join("Specs/Loop.spec.luau"),
            "local helper = require('./helper')\nreturn nil\n",
        );
        write(
            &root.join("Specs/helper.luau"),
            "return require('./Loop.spec')\n",
        );

        let spec = root.join("Specs/Loop.spec.luau");
        let plan = SuitePlan {
            name: "unit".to_string(),
            specs: vec![spec.clone()],
            root: root.to_path_buf(),
            core_entry: normalize(&root.join("core/init.luau")),
            timeout: Duration::from_secs(5),
            workers: 1,
            name_filter: None,
            coverage: false,
            rojo_project: None,
            studio_executable: None,
            dotenv: HashMap::new(),
        };
        let watchdog = Watchdog::start(plan.timeout);
        let (events, _coverage) = run_spec_file(&plan, &spec, None, &watchdog).unwrap();
        // The cycle surfaces as the spec's load failure — and it must be
        // caught *at the spec*: an unfolded spec key would miss the cycle
        // check there, re-execute the spec body, and only trip on the helper
        // one lap later.
        assert!(
            events.iter().any(|event| matches!(
                event,
                Event::TestFail { failure: Failure::Error { message, .. }, .. }
                    if message.contains("cyclic require")
                        && message.to_lowercase().contains("loop.spec")
            )),
            "expected a cyclic-require load failure at the spec: {events:?}"
        );
    }

    #[test]
    fn native_resolves_game_and_luaurc_game_aliases_via_rojo_project() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(&root.join("core/init.luau"), FAKE_CORE);
        write(
            &root.join("src/shared/Value.luau"),
            "return { answer = 42 }\n",
        );
        write(
            &root.join(".luaurc"),
            r#"{ "aliases": { "shared": "@game/ReplicatedStorage/Shared" } }"#,
        );
        write(
            &root.join("default.project.json"),
            r#"{
                "name": "native-game",
                "tree": {
                    "ReplicatedStorage": {
                        "Shared": { "$path": "src/shared" }
                    }
                }
            }"#,
        );
        write(
            &root.join("Specs/Game.spec.luau"),
            "local a = require('@game/ReplicatedStorage/Shared/Value')\n\
             local b = require('@shared/Value')\n\
             assert(a == b and a.answer == 42)\n\
             return nil\n",
        );

        let spec = root.join("Specs/Game.spec.luau");
        let plan_with_rojo = SuitePlan {
            name: "unit".to_string(),
            specs: vec![spec.clone()],
            root: root.to_path_buf(),
            core_entry: normalize(&root.join("core/init.luau")),
            timeout: Duration::from_secs(5),
            workers: 1,
            name_filter: None,
            coverage: false,
            rojo_project: Some(root.join("default.project.json")),
            studio_executable: None,
            dotenv: HashMap::new(),
        };
        let place = Some(
            VirtualDataModel::from_project_file(&root.join("default.project.json")).map(Arc::new),
        );
        let watchdog = Watchdog::start(plan_with_rojo.timeout);
        let (events, _) = run_spec_file(&plan_with_rojo, &spec, place.as_ref(), &watchdog).unwrap();
        assert!(
            !events.iter().any(|e| matches!(e, Event::TestFail { .. })),
            "expected @game requires to load cleanly: {events:?}"
        );

        let (events_no_rojo, _) = run_spec_file(&plan_with_rojo, &spec, None, &watchdog).unwrap();
        assert!(
            events_no_rojo.iter().any(|e| matches!(
                e,
                Event::TestFail { failure: Failure::Error { message, .. }, .. }
                    if message.contains("[place] rojo")
            )),
            "expected clear error without rojo project: {events_no_rojo:?}"
        );
    }

    #[test]
    fn watchdog_times_out_infinite_loop_and_runs_subsequent_tests() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let core_entry =
            normalize(&PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("luau/core/init.luau"));
        let core_dir = core_entry.parent().unwrap();
        write(
            &root.join(".luaurc"),
            &format!(
                r#"{{ "aliases": {{ "lest": "{}" }} }}"#,
                core_dir.display().to_string().replace('\\', "/")
            ),
        );
        let spec = root.join("timeout.spec.luau");
        write(
            &spec,
            "local Lest = require('@lest')\n\
             Lest.it('hangs', function ()\n\
             \twhile true do end\n\
             end)\n\
             Lest.it('passes after timeout', function ()\n\
             \tLest.expect(1 + 1).toBe(2)\n\
             end)\n\
             return nil\n",
        );
        let plan = SuitePlan {
            name: "unit".to_string(),
            specs: vec![spec.clone()],
            root: root.to_path_buf(),
            core_entry,
            timeout: Duration::from_millis(50),
            workers: 1,
            name_filter: None,
            coverage: false,
            rojo_project: None,
            studio_executable: None,
            dotenv: HashMap::new(),
        };
        let started = Instant::now();
        let watchdog = Watchdog::start(plan.timeout);
        let (events, _) = run_spec_file(&plan, &spec, None, &watchdog).unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "timeout took too long: {:?}",
            started.elapsed()
        );
        assert!(
            events.iter().any(|e| matches!(
                e,
                Event::TestFail { name, failure: Failure::Error { message, .. }, .. }
                    if name == "hangs" && message.contains("test timed out")
            )),
            "expected timeout failure for `hangs`: {events:?}"
        );
        assert!(
            events.iter().any(
                |e| matches!(e, Event::TestPass { name, .. } if name == "passes after timeout")
            ),
            "expected subsequent test to pass: {events:?}"
        );
    }

    #[test]
    fn watchdog_breaks_out_of_pcall_swallowed_infinite_loop() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let core_entry =
            normalize(&PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("luau/core/init.luau"));
        let core_dir = core_entry.parent().unwrap();
        write(
            &root.join(".luaurc"),
            &format!(
                r#"{{ "aliases": {{ "lest": "{}" }} }}"#,
                core_dir.display().to_string().replace('\\', "/")
            ),
        );
        let spec = root.join("pcall_timeout.spec.luau");
        write(
            &spec,
            "local Lest = require('@lest')\n\
             Lest.it('swallows in pcall', function ()\n\
             \twhile true do\n\
             \t\tpcall(function ()\n\
             \t\t\twhile true do end\n\
             \t\tend)\n\
             \tend\n\
             end)\n\
             return nil\n",
        );
        let plan = SuitePlan {
            name: "unit".to_string(),
            specs: vec![spec.clone()],
            root: root.to_path_buf(),
            core_entry,
            timeout: Duration::from_millis(50),
            workers: 1,
            name_filter: None,
            coverage: false,
            rojo_project: None,
            studio_executable: None,
            dotenv: HashMap::new(),
        };
        let started = Instant::now();
        let watchdog = Watchdog::start(plan.timeout);
        let (events, _) = run_spec_file(&plan, &spec, None, &watchdog).unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "pcall-swallowed timeout took too long: {:?}",
            started.elapsed()
        );
        assert!(
            events.iter().any(|e| matches!(
                e,
                Event::TestFail { failure: Failure::Error { message, .. }, .. }
                    if message.contains("test timed out")
            )),
            "expected timeout failure: {events:?}"
        );
    }
}
