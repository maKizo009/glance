use crate::abort_hook::HumanAbortMonitor;
use crate::dpi::{init_dpi_awareness, virtual_screen_rect};
use crate::input::{self, MouseButton, PaceMode};
use crate::uia_worker::{
    PatternAction, UiaWorkerHandle, bump_pid_epoch, current_dirty_epoch, current_pid_epoch,
    wait_for_ui_settle_pid,
};
use crate::vision::{
    capture_screen_region, capture_window_or_region, encode_jpeg_base64, run_local_ocr_on_region,
    run_local_ocr_on_window,
};
use crate::windows_enum::{inspect_hwnd, is_self_elevated, list_windows, resolve_window};
use anyhow::{Result, anyhow, bail};
use compact_str::CompactString;
use glance_core::arena::ObserveMode;
use glance_core::{
    AdminPolicyStore, BrandConfig, ControlRole, ElevationDecision, FindMatch, FindOptions,
    FormatOptions, FuzzyFinder, NodeId, NodeSource, NodeState, PruneOptions, Rect, SpatialGrid,
    StableIdRegistry, TreeArena, TreeDiff, WindowInfo, compute_diff, estimate_tokens, format_diff,
    format_snapshot, format_windows, strip_diacritics,
};
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::UI::WindowsAndMessaging::{GA_ROOT, GetAncestor, WindowFromPoint};

/// Sentinel HWND used to store full-screen / region OCR snapshots in the cache.
const SCREEN_SENTINEL_HWND: isize = 0;

/// Legacy OCR policy enum kept for backwards compatibility with older callers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OcrPolicy {
    #[default]
    Auto,
    Off,
    Force,
}

/// Explicit perception source for `observe`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObserveSource {
    /// UIA tree first, automatically falling back to local OCR on empty Documents or UIA holes.
    #[default]
    Auto,
    /// Pure Windows UI Automation (fastest, lowest tokens on native apps & standard web forms).
    Uia,
    /// Pure local Windows OCR (best for empty browser Documents, canvas, games, RDP, or screen view).
    Ocr,
    /// UIA tree merged & deduplicated with local Windows OCR.
    Hybrid,
}

impl ObserveSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Uia => "uia",
            Self::Ocr => "ocr",
            Self::Hybrid => "hybrid",
        }
    }

    pub fn from_source_or_legacy(source: Option<&str>, legacy_ocr: Option<&str>) -> Self {
        if let Some(s) = source {
            return match s.trim().to_ascii_lowercase().as_str() {
                "uia" => Self::Uia,
                "ocr" => Self::Ocr,
                "hybrid" => Self::Hybrid,
                _ => Self::Auto,
            };
        }
        if let Some(o) = legacy_ocr {
            return match o.trim().to_ascii_lowercase().as_str() {
                "off" => Self::Uia,
                "force" => Self::Hybrid,
                _ => Self::Auto,
            };
        }
        Self::Auto
    }
}

/// Explicit perception scope for `observe`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObserveScope {
    /// Inspect a single target window (default).
    #[default]
    Window,
    /// Inspect the entire desktop screen as visible to the user (pop-ups, taskbar, multiple windows).
    Screen,
    /// Inspect a specific physical pixel rectangle via local OCR.
    Region,
}

impl ObserveScope {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Window => "window",
            Self::Screen => "screen",
            Self::Region => "region",
        }
    }

    pub fn parse(s: Option<&str>) -> Self {
        match s.map(str::trim).unwrap_or("window").to_ascii_lowercase().as_str() {
            "screen" | "desktop" => Self::Screen,
            "region" | "crop" => Self::Region,
            _ => Self::Window,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ObserveOptions {
    pub window: Option<String>,
    pub source: ObserveSource,
    pub scope: ObserveScope,
    pub region: Option<Rect>,
    pub mode: ObserveMode,
    pub diff: bool,
    pub max_nodes: usize,
    pub include_coords: bool,
    /// Retain offscreen / below-the-fold UIA elements (reads entire Chromium/Electron lists in 1 call).
    pub include_offscreen: bool,
    /// Optional subtree root element ID (e.g. `e44`) to inspect only a specific table/document.
    pub root_id: Option<NodeId>,
    /// Optional character cap to prevent tool-output overflow.
    pub max_chars: Option<usize>,
    /// When `Some(n)` (`1..=15`), scrolls locally up to `n` pages inside the window/root_id and
    /// returns the merged, deduplicated list of all seen items in ONE call!
    pub scroll_collect_pages: Option<usize>,
}

impl Default for ObserveOptions {
    fn default() -> Self {
        Self {
            window: None,
            source: ObserveSource::Auto,
            scope: ObserveScope::Window,
            region: None,
            mode: ObserveMode::Interactive,
            diff: true,
            max_nodes: 1_500,
            include_coords: false,
            include_offscreen: false,
            root_id: None,
            max_chars: None,
            scroll_collect_pages: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ObserveResult {
    pub text: String,
    pub window: WindowInfo,
    pub generation: u64,
    pub elapsed_ms: u64,
    pub node_count: usize,
    pub ocr_nodes_added: usize,
    pub estimated_tokens: usize,
    pub cache_hit: bool,
    pub source_used: ObserveSource,
    pub scope_used: ObserveScope,
    pub coverage_ratio: f32,
    pub hint: Option<String>,
}

/// Optional verification condition evaluated immediately after an `ActStep`.
/// If the expectation fails, the batch stops immediately (fail-fast) and reports the settled diff.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StepExpectation {
    /// Wait for an element or text matching this fuzzy query to appear.
    #[serde(default)]
    pub appears: Option<String>,
    /// Wait for an element ID (`e5`) or fuzzy text to disappear.
    #[serde(default)]
    pub gone: Option<String>,
    /// Assert that the targeted element's current value contains this substring (case/accent insensitive).
    #[serde(default)]
    pub value_contains: Option<String>,
    /// Wait for the window title or Document URL to contain this substring.
    #[serde(default)]
    pub url_or_title_contains: Option<String>,
    /// Assert that UIA dirty events fired or the tree changed after this step.
    #[serde(default)]
    pub changed: Option<bool>,
    /// Verification timeout in milliseconds (default: 1500, max: 15000).
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActStep {
    /// Action verb: click, mouse_click, double_click, right_click, middle_click, hover, drag,
    /// invoke, toggle, select, expand, collapse, set_value, type, hotkey, scroll, focus.
    pub action: String,
    /// Target element ID (`e5`, `o2`)
    #[serde(default)]
    pub id: Option<String>,
    /// Optional explicit physical pixel coordinates (used when no ID is supplied)
    #[serde(default)]
    pub x: Option<i32>,
    #[serde(default)]
    pub y: Option<i32>,
    /// Optional destination coordinates for `drag`
    #[serde(default)]
    pub to_x: Option<i32>,
    #[serde(default)]
    pub to_y: Option<i32>,
    /// Optional destination element ID for `drag`
    #[serde(default)]
    pub to_id: Option<String>,
    /// Text payload for `set_value` / `type` / `hotkey`
    #[serde(default)]
    pub text: Option<String>,
    /// Scroll delta in notches (positive = up, negative = down)
    #[serde(default)]
    pub delta_y: Option<i32>,
    #[serde(default)]
    pub delta_x: Option<i32>,
    /// Optional post-step verification expectation (fail-fast if unmet).
    #[serde(default)]
    pub expect: Option<StepExpectation>,
}

#[derive(Debug, Clone)]
pub struct ActResult {
    pub steps_executed: usize,
    pub total_steps: usize,
    pub aborted_by_human: bool,
    pub failed_step: Option<usize>,
    pub failure_reason: Option<String>,
    pub warning: Option<String>,
    pub diff_text: String,
    /// Automatically populated if the action opened a new visible non-blocked window/dialog!
    pub new_window_snapshot: Option<String>,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FillField {
    pub label: String,
    pub value: String,
}

#[derive(Debug, Clone)]
pub struct FillFieldResult {
    pub label: String,
    pub matched_id: Option<NodeId>,
    pub matched_name: String,
    pub verified: bool,
    pub detail: String,
}

#[derive(Debug, Clone)]
pub struct FillFormResult {
    pub fields: Vec<FillFieldResult>,
    pub submitted: bool,
    pub aborted_by_human: bool,
    pub diff_text: String,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone)]
pub struct NavigateResult {
    pub window: WindowInfo,
    pub final_title: String,
    pub final_url: Option<String>,
    pub settled: bool,
    pub snapshot_text: String,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone)]
pub enum WaitCondition {
    Appears { query: String, role: Option<ControlRole> },
    Gone { id: NodeId },
    Changed,
    Job { job_id: String },
}

#[derive(Debug, Clone)]
pub struct CaptureOptions {
    pub window: Option<String>,
    pub region: Option<Rect>,
    pub marks: bool,
    pub max_dim: u32,
}

impl Default for CaptureOptions {
    fn default() -> Self {
        Self {
            window: None,
            region: None,
            marks: true,
            max_dim: 1280,
        }
    }
}

#[derive(Debug, Clone)]
pub struct CaptureResult {
    pub unchanged: bool,
    pub jpeg_base64: Option<String>,
    pub width: u32,
    pub height: u32,
    pub dhash: u64,
    pub marks_drawn: usize,
    pub note: String,
}

struct WindowCache {
    registry: StableIdRegistry,
    arena: TreeArena,
    runtime_ids: FxHashMap<NodeId, Vec<i32>>,
    last_epoch: u64,
    last_mode: ObserveMode,
    last_source: ObserveSource,
    last_include_offscreen: bool,
    last_capture_dhash: Option<u64>,
}

struct JobSlot {
    done: Mutex<Option<Result<String, String>>>,
    cvar: Condvar,
}

impl JobSlot {
    fn new() -> Self {
        Self {
            done: Mutex::new(None),
            cvar: Condvar::new(),
        }
    }

    fn complete(&self, res: Result<String, String>) {
        let mut guard = self.done.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(res);
        self.cvar.notify_all();
    }

    fn wait_timeout(&self, timeout: Duration) -> Option<Result<String, String>> {
        let guard = self.done.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref res) = *guard {
            return Some(res.clone());
        }
        let (guard, _) = self
            .cvar
            .wait_timeout_while(guard, timeout, |val| val.is_none())
            .unwrap_or_else(|e| e.into_inner());
        guard.clone()
    }
}

/// Multi-lane desktop automation engine:
/// - **Perception Lane (parallel):** sharded MTA UIA pool + per-window cache locks (no global lock!)
/// - **UIA Pattern Lane (parallel across windows):** per-window pattern locks allow background
///   `Invoke` / `SetValue` / `Toggle` / `Select` on Window A and Window B simultaneously.
/// - **Physical Input Lane (serialized):** global mutex only for OS-global mouse/keyboard `SendInput`.
/// - **Async Job Scheduler:** dispatches background jobs with `job_id`s collected via `wait(job)`.
pub struct DesktopEngine {
    brand: BrandConfig,
    policy_store: AdminPolicyStore,
    uia: UiaWorkerHandle,
    windows: RwLock<FxHashMap<isize, Arc<Mutex<WindowCache>>>>,
    pattern_lanes: RwLock<FxHashMap<isize, Arc<Mutex<()>>>>,
    physical_input_lane: Mutex<()>,
    generation: AtomicU64,
    next_job_id: AtomicU64,
    jobs: Mutex<FxHashMap<String, Arc<JobSlot>>>,
}

impl DesktopEngine {
    pub fn new(brand: BrandConfig) -> Result<Self> {
        init_dpi_awareness();
        let policy_store = AdminPolicyStore::new(brand.clone());
        let uia = UiaWorkerHandle::start()?;

        if matches!(
            policy_store.load_policy().mode,
            glance_core::AdminAccessMode::AllowNoPassword
        ) {
            tracing::warn!(
                app = %brand.display_name,
                "SECURITY WARNING: allow_no_password admin policy is active!"
            );
        }

        Ok(Self {
            brand,
            policy_store,
            uia,
            windows: RwLock::new(FxHashMap::default()),
            pattern_lanes: RwLock::new(FxHashMap::default()),
            physical_input_lane: Mutex::new(()),
            generation: AtomicU64::new(0),
            next_job_id: AtomicU64::new(1),
            jobs: Mutex::new(FxHashMap::default()),
        })
    }

    pub fn brand(&self) -> &BrandConfig {
        &self.brand
    }

    pub fn policy_store(&self) -> &AdminPolicyStore {
        &self.policy_store
    }

    fn get_window_cache(&self, hwnd: isize) -> Option<Arc<Mutex<WindowCache>>> {
        let map = self.windows.read().unwrap_or_else(|e| e.into_inner());
        map.get(&hwnd).cloned()
    }

    fn get_or_create_window_cache(&self, hwnd: isize, rect: Rect) -> Arc<Mutex<WindowCache>> {
        if let Some(existing) = self.get_window_cache(hwnd) {
            return existing;
        }
        let mut map = self.windows.write().unwrap_or_else(|e| e.into_inner());
        map.entry(hwnd)
            .or_insert_with(|| {
                Arc::new(Mutex::new(WindowCache {
                    registry: StableIdRegistry::new(),
                    arena: TreeArena::empty(0, rect),
                    runtime_ids: FxHashMap::default(),
                    last_epoch: 0,
                    last_mode: ObserveMode::Interactive,
                    last_source: ObserveSource::Auto,
                    last_include_offscreen: false,
                    last_capture_dhash: None,
                }))
            })
            .clone()
    }

    fn pattern_lane_for(&self, hwnd: isize) -> Arc<Mutex<()>> {
        {
            let map = self.pattern_lanes.read().unwrap_or_else(|e| e.into_inner());
            if let Some(lock) = map.get(&hwnd) {
                return lock.clone();
            }
        }
        let mut map = self.pattern_lanes.write().unwrap_or_else(|e| e.into_inner());
        map.entry(hwnd)
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    /// Spawns an asynchronous background job and returns its `job_id` immediately (`j1`, `j2`...).
    pub fn spawn_async_job<F>(self: &Arc<Self>, work: F) -> String
    where
        F: FnOnce(&DesktopEngine) -> Result<String> + Send + 'static,
    {
        let num = self.next_job_id.fetch_add(1, Ordering::Relaxed);
        let job_id = format!("j{num}");
        let slot = Arc::new(JobSlot::new());
        {
            let mut jobs = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
            // Keep job table bounded
            if jobs.len() > 64 {
                jobs.clear();
            }
            jobs.insert(job_id.clone(), Arc::clone(&slot));
        }

        let eng = Arc::clone(self);
        let jid_log = job_id.clone();
        let _ = std::thread::Builder::new()
            .name(format!("glance-job-{num}"))
            .spawn(move || {
                let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(&eng)));
                let outcome = match res {
                    Ok(Ok(text)) => Ok(text),
                    Ok(Err(e)) => Err(e.to_string()),
                    Err(_) => Err(format!("Job {jid_log} panicked internally")),
                };
                slot.complete(outcome);
            });
        job_id
    }

    pub fn list_windows_formatted(&self) -> (Vec<WindowInfo>, String) {
        let wins = list_windows();
        let self_elev = is_self_elevated();
        let summary = self.policy_store.summary_line(self_elev);
        let mut out = String::with_capacity(2048);
        format_windows(&wins, self_elev, &summary, &mut out);
        (wins, out)
    }

    pub fn observe(&self, opts: &ObserveOptions) -> Result<ObserveResult> {
        match opts.scope {
            ObserveScope::Screen | ObserveScope::Region => self.observe_screen_or_region(opts),
            ObserveScope::Window => {
                if let Some(pages) = opts.scroll_collect_pages
                    && pages > 0
                {
                    return self.observe_scroll_collect(opts, pages.clamp(1, 15));
                }
                self.observe_window(opts)
            }
        }
    }

    /// Scrolls a virtualized table/list/page locally in Rust up to `max_pages` pages, collecting
    /// and deduplicating every visible item by stable `NodeId`, and returns the complete list
    /// in ONE single MCP round-trip!
    fn observe_scroll_collect(
        &self,
        opts: &ObserveOptions,
        max_pages: usize,
    ) -> Result<ObserveResult> {
        let start = Instant::now();
        let mut single_opts = opts.clone();
        single_opts.scroll_collect_pages = None;
        single_opts.diff = false;

        let first = self.observe_window(&single_opts)?;
        let win = first.window.clone();
        let hwnd = HWND(win.hwnd as *mut _);

        let mut seen_ids: FxHashSet<NodeId> = FxHashSet::default();
        let mut collected_lines: Vec<String> = Vec::with_capacity(256);
        let fmt_opts = FormatOptions {
            include_coords: opts.include_coords,
            include_automation_id: false,
            root_id: None,
            max_chars: None,
        };

        let mut collect_from_cache = || -> usize {
            let mut newly_added = 0usize;
            if let Some(c) = self.get_window_cache(win.hwnd) {
                let wc = c.lock().unwrap_or_else(|e| e.into_inner());
                let scope_set: Option<FxHashSet<u32>> = opts.root_id.and_then(|rid| {
                    let &root_idx = wc.arena.id_to_index.get(&rid)?;
                    let mut set = FxHashSet::default();
                    let mut stack = vec![root_idx];
                    while let Some(idx) = stack.pop() {
                        set.insert(idx);
                        for kid in wc.arena.children(idx) {
                            stack.push(kid);
                        }
                    }
                    Some(set)
                });
                let mut line_buf = String::with_capacity(160);
                for (idx, node) in wc.arena.nodes.iter().enumerate() {
                    if let Some(ref allowed) = scope_set
                        && !allowed.contains(&(idx as u32))
                    {
                        continue;
                    }
                    if idx as u32 == wc.arena.root {
                        continue;
                    }
                    if seen_ids.insert(node.id) {
                        line_buf.clear();
                        glance_core::format::format_node_line(node, fmt_opts, &mut line_buf);
                        collected_lines.push(line_buf.clone());
                        newly_added += 1;
                    }
                }
            }
            newly_added
        };

        collect_from_cache();

        // Determine scroll target point (center of root_id if provided, else center of window)
        let scroll_pt = opts
            .root_id
            .and_then(|rid| {
                self.get_window_cache(win.hwnd).and_then(|c| {
                    c.lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .arena
                        .get_by_id(rid)
                        .filter(|n| !n.rect.is_empty())
                        .map(|n| n.rect.center())
                })
            })
            .unwrap_or_else(|| win.rect.center());

        let mut pages_scrolled = 0usize;
        let mut stale_pages = 0usize;
        let _abort_guard = HumanAbortMonitor::arm();

        for _ in 0..max_pages {
            if HumanAbortMonitor::is_aborted() {
                break;
            }
            {
                let _phys = self
                    .physical_input_lane
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                input::bring_to_foreground(hwnd);
                let _ = input::scroll_at(scroll_pt.0, scroll_pt.1, -8, 0);
            }
            pages_scrolled += 1;
            bump_pid_epoch(win.pid);
            wait_for_ui_settle_pid(win.pid, 55, 350);

            if self.observe_window(&single_opts).is_err() {
                break;
            }
            let added = collect_from_cache();
            if added == 0 {
                stale_pages += 1;
                if stale_pages >= 2 {
                    break;
                }
            } else {
                stale_pages = 0;
            }
        }

        let char_cap = opts.max_chars.unwrap_or(40_000);
        let mut text = format!(
            "win {} \"{}\" scroll_collected pages={} unique_nodes={}\n",
            win.id,
            win.title,
            pages_scrolled,
            collected_lines.len()
        );
        for line in &collected_lines {
            if text.len() + line.len() + 1 > char_cap {
                text.push_str("# output_capped (increase max_chars or narrow root_id)\n");
                break;
            }
            text.push_str(line);
            text.push('\n');
        }
        let est = estimate_tokens(&text);
        Ok(ObserveResult {
            text,
            window: win,
            generation: first.generation,
            elapsed_ms: start.elapsed().as_millis() as u64,
            node_count: collected_lines.len(),
            ocr_nodes_added: first.ocr_nodes_added,
            estimated_tokens: est,
            cache_hit: false,
            source_used: first.source_used,
            scope_used: ObserveScope::Window,
            coverage_ratio: first.coverage_ratio,
            hint: None,
        })
    }

    fn observe_screen_or_region(&self, opts: &ObserveOptions) -> Result<ObserveResult> {
        let start = Instant::now();
        let rect = match opts.scope {
            ObserveScope::Region => opts
                .region
                .filter(|r| !r.is_empty())
                .ok_or_else(|| anyhow!("scope='region' requires a non-empty region {{x, y, w, h}}."))?,
            _ => virtual_screen_rect(),
        };

        let boxes = run_local_ocr_on_region(rect)?;
        let next_gen = self.generation.fetch_add(1, Ordering::Relaxed) + 1;

        let cache_arc = self.get_or_create_window_cache(SCREEN_SENTINEL_HWND, rect);
        let mut wc = cache_arc.lock().unwrap_or_else(|e| e.into_inner());
        let prev_arena = if wc.arena.generation > 0 {
            Some(wc.arena.clone())
        } else {
            None
        };
        wc.registry.clear_if_oversized(20_000);

        let mut arena = TreeArena::empty(next_gen, rect);
        let items: Vec<(CompactString, Rect)> =
            boxes.into_iter().map(|b| (b.text, b.rect)).collect();
        let ocr_added = arena.append_ocr_nodes(&items, &mut wc.registry);

        let label = if opts.scope == ObserveScope::Screen {
            "screen"
        } else {
            "region"
        };
        let fmt_opts = FormatOptions {
            include_coords: true,
            include_automation_id: false,
            root_id: None,
            max_chars: opts.max_chars,
        };
        let mut text = String::with_capacity(8 * 1024);
        if opts.diff
            && let Some(ref prev) = prev_arena
        {
            let diff = compute_diff(prev, &arena);
            format_diff(&diff, &arena, prev.generation, label, fmt_opts, &mut text);
        } else {
            // For full screen scope, also prepend compact list of visible top-level windows!
            if opts.scope == ObserveScope::Screen {
                let wins = list_windows();
                text.push_str("# visible_windows:\n");
                for w in &wins {
                    if !w.is_minimized {
                        text.push_str(&format!(
                            "  [{}] {} \"{}\" ({}x{}){}\n",
                            w.id,
                            w.process_name,
                            w.title,
                            w.rect.w,
                            w.rect.h,
                            if w.is_focused { " focus" } else { "" }
                        ));
                    }
                }
            }
            let mut snap = String::with_capacity(4096);
            format_snapshot(&arena, label, label, fmt_opts, &mut snap);
            text.push_str(&snap);
        }

        let node_count = arena.nodes.len();
        wc.arena = arena;
        wc.last_epoch = current_dirty_epoch();
        wc.last_mode = opts.mode;
        wc.last_source = ObserveSource::Ocr;

        let synthetic_win = WindowInfo {
            id: CompactString::const_new(if opts.scope == ObserveScope::Screen {
                "screen"
            } else {
                "region"
            }),
            hwnd: SCREEN_SENTINEL_HWND,
            title: CompactString::const_new("Desktop Screen"),
            process_name: CompactString::const_new("desktop"),
            class_name: CompactString::default(),
            pid: 0,
            rect,
            is_focused: true,
            is_minimized: false,
            is_elevated: false,
            is_blocked: false,
            block_reason: None,
        };

        let est = estimate_tokens(&text);
        Ok(ObserveResult {
            text,
            window: synthetic_win,
            generation: next_gen,
            elapsed_ms: start.elapsed().as_millis() as u64,
            node_count,
            ocr_nodes_added: ocr_added,
            estimated_tokens: est,
            cache_hit: false,
            source_used: ObserveSource::Ocr,
            scope_used: opts.scope,
            coverage_ratio: 1.0,
            hint: None,
        })
    }

    fn observe_window(&self, opts: &ObserveOptions) -> Result<ObserveResult> {
        let start = Instant::now();
        let win = resolve_window(opts.window.as_deref())
            .ok_or_else(|| anyhow!("No matching visible window found."))?;
        if win.is_blocked {
            bail!(
                "{}",
                win.block_reason
                    .as_deref()
                    .unwrap_or("Target window is on the immutable hard denylist.")
            );
        }

        let epoch_before = current_pid_epoch(win.pid);
        let cache_arc = self.get_or_create_window_cache(win.hwnd, win.rect);

        // Fast path: O(1) per-window cache hit if target process had zero UI events since last observe
        {
            let wc = cache_arc.lock().unwrap_or_else(|e| e.into_inner());
            if opts.diff
                && opts.root_id.is_none()
                && wc.arena.generation > 0
                && wc.last_epoch == epoch_before
                && wc.last_mode == opts.mode
                && wc.last_source == opts.source
                && wc.last_include_offscreen == opts.include_offscreen
            {
                let prev_gen = wc.arena.generation;
                let node_count = wc.arena.nodes.len();
                let mut text = String::with_capacity(64);
                format_diff(
                    &TreeDiff::Unchanged,
                    &wc.arena,
                    prev_gen,
                    &win.id,
                    FormatOptions::default(),
                    &mut text,
                );
                let est = estimate_tokens(&text);
                return Ok(ObserveResult {
                    text,
                    window: win,
                    generation: prev_gen,
                    elapsed_ms: start.elapsed().as_millis() as u64,
                    node_count,
                    ocr_nodes_added: 0,
                    estimated_tokens: est,
                    cache_hit: true,
                    source_used: opts.source,
                    scope_used: ObserveScope::Window,
                    coverage_ratio: 1.0,
                    hint: None,
                });
            }
        }

        let hwnd = HWND(win.hwnd as *mut _);
        let next_gen = self.generation.fetch_add(1, Ordering::Relaxed) + 1;

        // 1. Collect UIA snapshot unless caller explicitly requested pure `ocr`
        let (snap_opt, mut arena, runtime_ids) = if opts.source == ObserveSource::Ocr {
            (
                None,
                TreeArena::empty(next_gen, win.rect),
                FxHashMap::default(),
            )
        } else {
            let max_raw = if opts.include_offscreen {
                (opts.max_nodes * 4).clamp(4_000, 12_000)
            } else {
                (opts.max_nodes * 3).clamp(1_500, 6_000)
            };
            let snap = self.uia.snapshot(win.hwnd, max_raw, 1_800)?;
            let prune_opts = PruneOptions {
                mode: opts.mode,
                max_nodes: opts.max_nodes.clamp(50, 5_000),
                max_list_items: if opts.include_offscreen { 250 } else { 30 },
                include_offscreen: opts.include_offscreen,
                ..PruneOptions::default()
            };
            let mut wc = cache_arc.lock().unwrap_or_else(|e| e.into_inner());
            wc.registry.clear_if_oversized(20_000);
            let mut arena = TreeArena::build_pruned(
                &snap.raw_nodes,
                win.rect,
                next_gen,
                prune_opts,
                &mut wc.registry,
            );
            if snap.truncated {
                arena.truncated = true;
            }
            drop(wc);

            let mut runtime_ids: FxHashMap<NodeId, Vec<i32>> = FxHashMap::default();
            let mut raw_by_key: FxHashMap<u64, &Vec<i32>> = FxHashMap::default();
            for rn in &snap.raw_nodes {
                if !rn.runtime_id.is_empty() {
                    let mut buf = Vec::with_capacity(1 + rn.runtime_id.len() * 4);
                    buf.push(0x01);
                    for &v in &rn.runtime_id {
                        buf.extend_from_slice(&v.to_le_bytes());
                    }
                    let k = xxhash_rust::xxh3::xxh3_64(&buf);
                    raw_by_key.insert(k, &rn.runtime_id);
                }
            }
            for n in &arena.nodes {
                if n.source == NodeSource::Uia
                    && let Some(rid) = raw_by_key.get(&n.runtime_key)
                {
                    runtime_ids.insert(n.id, (*rid).clone());
                }
            }
            (Some(snap), arena, runtime_ids)
        };
        let _ = snap_opt;

        // 2. Analyze UIA coverage & run window-isolated local OCR (PrintWindow) when appropriate
        let grid = SpatialGrid::build(&arena);
        let cov = grid.analyze_coverage(&arena, win.rect);
        let mut ocr_nodes_added = 0usize;
        let mut ocr_ran = false;

        if !win.is_minimized && !win.rect.is_empty() {
            let ocr_regions: Option<Vec<Rect>> = match opts.source {
                ObserveSource::Uia => None,
                ObserveSource::Ocr | ObserveSource::Hybrid => Some(Vec::new()), // full window
                ObserveSource::Auto => {
                    if !cov.holes.is_empty() {
                        Some(cov.holes.clone())
                    } else {
                        None
                    }
                }
            };

            if let Some(sub_regions) = ocr_regions {
                // Window-isolated PrintWindow OCR (reads target window even if occluded!)
                if let Ok(boxes) = run_local_ocr_on_window(hwnd, win.rect, &sub_regions) {
                    ocr_ran = true;
                    let kept = if opts.source == ObserveSource::Ocr {
                        boxes.into_iter().map(|b| (b.text, b.rect)).collect()
                    } else {
                        grid.dedup_ocr(&arena, &boxes)
                    };
                    let mut wc = cache_arc.lock().unwrap_or_else(|e| e.into_inner());
                    ocr_nodes_added = arena.append_ocr_nodes(&kept, &mut wc.registry);
                }
            }
        }

        let effective_source = match (opts.source, ocr_ran) {
            (ObserveSource::Ocr, _) => ObserveSource::Ocr,
            (ObserveSource::Uia, _) => ObserveSource::Uia,
            (_, true) => ObserveSource::Hybrid,
            (_, false) => ObserveSource::Uia,
        };
        let hint = cov.hint(ocr_ran).map(str::to_string);

        let fmt_opts = FormatOptions {
            include_coords: opts.include_coords,
            include_automation_id: false,
            root_id: opts.root_id,
            max_chars: opts.max_chars,
        };

        let mut wc = cache_arc.lock().unwrap_or_else(|e| e.into_inner());
        let mut text = String::with_capacity(8 * 1024);
        if opts.diff && opts.root_id.is_none() && wc.arena.generation > 0 {
            let diff = compute_diff(&wc.arena, &arena);
            format_diff(&diff, &arena, wc.arena.generation, &win.id, fmt_opts, &mut text);
        } else {
            format_snapshot(&arena, &win.id, &win.title, fmt_opts, &mut text);
        }

        let node_count = arena.nodes.len();
        wc.arena = arena;
        wc.runtime_ids = runtime_ids;
        wc.last_epoch = epoch_before;
        wc.last_mode = opts.mode;
        wc.last_source = opts.source;
        wc.last_include_offscreen = opts.include_offscreen;

        let est = estimate_tokens(&text);
        Ok(ObserveResult {
            text,
            window: win,
            generation: next_gen,
            elapsed_ms: start.elapsed().as_millis() as u64,
            node_count,
            ocr_nodes_added,
            estimated_tokens: est,
            cache_hit: false,
            source_used: effective_source,
            scope_used: ObserveScope::Window,
            coverage_ratio: cov.coverage_ratio,
            hint,
        })
    }

    pub fn find(
        &self,
        window: Option<&str>,
        query: &str,
        role: Option<ControlRole>,
        interactive_only: bool,
        limit: usize,
    ) -> Result<(WindowInfo, Vec<FindMatch>)> {
        let win = resolve_window(window)
            .ok_or_else(|| anyhow!("No matching visible window found."))?;
        if win.is_blocked {
            bail!(
                "{}",
                win.block_reason
                    .as_deref()
                    .unwrap_or("Target window is hard-denied.")
            );
        }

        let needs_obs = self
            .get_window_cache(win.hwnd)
            .is_none_or(|c| c.lock().unwrap_or_else(|e| e.into_inner()).arena.generation == 0);
        if needs_obs {
            let _ = self.observe(&ObserveOptions {
                window: Some(win.id.to_string()),
                diff: false,
                ..Default::default()
            })?;
        }

        let cache_arc = self
            .get_window_cache(win.hwnd)
            .ok_or_else(|| anyhow!("Window snapshot missing"))?;
        let arena = cache_arc
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .arena
            .clone();
        let mut finder = FuzzyFinder::new();
        let hits = finder.find(
            &arena,
            &FindOptions {
                query: query.to_string(),
                role,
                interactive_only,
                limit: limit.clamp(1, 50),
            },
        );
        Ok((win, hits))
    }

    pub fn act(&self, window: Option<&str>, steps: &[ActStep], return_diff: bool) -> Result<ActResult> {
        self.act_with_options(window, steps, PaceMode::Instant, return_diff, |_, _, _| {})
    }

    pub fn act_with_options<F>(
        &self,
        window: Option<&str>,
        steps: &[ActStep],
        pace: PaceMode,
        return_diff: bool,
        mut on_progress: F,
    ) -> Result<ActResult>
    where
        F: FnMut(usize, usize, &str),
    {
        if steps.is_empty() {
            bail!("At least one action step is required.");
        }
        let start = Instant::now();
        let is_screen_target = window
            .map(str::trim)
            .is_some_and(|w| w.eq_ignore_ascii_case("screen") || w.eq_ignore_ascii_case("region"));

        let win = if is_screen_target {
            WindowInfo {
                id: CompactString::const_new("screen"),
                hwnd: SCREEN_SENTINEL_HWND,
                title: CompactString::const_new("Desktop Screen"),
                process_name: CompactString::const_new("desktop"),
                class_name: CompactString::default(),
                pid: 0,
                rect: virtual_screen_rect(),
                is_focused: true,
                is_minimized: false,
                is_elevated: false,
                is_blocked: false,
                block_reason: None,
            }
        } else {
            resolve_window(window)
                .ok_or_else(|| anyhow!("No matching visible window found."))?
        };

        // 1. Immutable hard denylist check
        if win.is_blocked {
            bail!(
                "{}",
                win.block_reason
                    .as_deref()
                    .unwrap_or("Target window is hard-denied.")
            );
        }

        // 2. Elevated (Administrator) window policy check
        let self_elev = is_self_elevated();
        let mut risk_warning: Option<String> = None;
        match self
            .policy_store
            .evaluate_elevated_access(win.is_elevated, self_elev)
        {
            ElevationDecision::Allowed => {}
            ElevationDecision::AllowedWithRiskWarning(w) => {
                tracing::warn!("{w}");
                risk_warning = Some(w);
            }
            ElevationDecision::DeniedDefault(msg)
            | ElevationDecision::LockedNeedsCliUnlock(msg)
            | ElevationDecision::NeedsProcessElevation(msg) => bail!("{msg}"),
        }

        // 3. Snapshot visible window HWNDs before acting so we can auto-detect newly opened dialogs/windows!
        let before_hwnds: FxHashSet<isize> = list_windows().into_iter().map(|w| w.hwnd).collect();

        // 4. Acquire per-window pattern lane (allows parallel UIA patterns across different windows!)
        let pattern_lane = self.pattern_lane_for(win.hwnd);
        let _pattern_guard = pattern_lane.lock().unwrap_or_else(|e| e.into_inner());
        let _abort_guard = HumanAbortMonitor::arm();
        let hwnd = HWND(win.hwnd as *mut _);

        let mut executed = 0usize;
        let mut aborted = false;
        let mut failed_step: Option<usize> = None;
        let mut failure_reason: Option<String> = None;
        let total = steps.len();

        for (idx, step) in steps.iter().enumerate() {
            if HumanAbortMonitor::is_aborted() {
                aborted = true;
                break;
            }

            if !is_screen_target
                && let Some(live) = inspect_hwnd(hwnd)
                && live.is_blocked
            {
                bail!("Aborted: target window became blocked.");
            }

            let step_label = match &step.id {
                Some(id) => format!("step {}/{}: {} [{}]", idx + 1, total, step.action, id),
                None => format!("step {}/{}: {}", idx + 1, total, step.action),
            };
            on_progress(idx, total, &step_label);

            let epoch_before = current_pid_epoch(win.pid);
            self.execute_single_step(&win, hwnd, step, pace, is_screen_target)?;
            executed += 1;
            bump_pid_epoch(win.pid);
            self.write_audit_entry(&win, step);

            // Evaluate optional per-step expectation (fail-fast!)
            if let Some(ref exp) = step.expect {
                if let Err(reason) =
                    self.verify_expectation(&win, step, exp, epoch_before, is_screen_target)
                {
                    failed_step = Some(idx + 1);
                    failure_reason = Some(reason);
                    break;
                }
            } else if total > 1 && idx + 1 < total {
                let gap = if pace == PaceMode::Natural { 75 } else { 25 };
                std::thread::sleep(Duration::from_millis(gap));
            }
        }
        on_progress(executed, total, "settling");

        wait_for_ui_settle_pid(win.pid, 55, 650);

        // Auto-detect if this action opened a brand-new visible non-blocked window/dialog!
        let new_window_snapshot = if !aborted {
            let after_wins = list_windows();
            let newly_opened = after_wins.into_iter().find(|w| {
                !before_hwnds.contains(&w.hwnd) && !w.is_blocked && !w.is_minimized
            });
            if let Some(nw) = newly_opened {
                match self.observe(&ObserveOptions {
                    window: Some(nw.id.to_string()),
                    diff: false,
                    max_nodes: 250,
                    max_chars: Some(6_000),
                    ..Default::default()
                }) {
                    Ok(obs) => Some(format!(
                        "# new_window=[{}] {} \"{}\" ({}ms, ~{} tokens)\n{}",
                        nw.id, nw.process_name, nw.title, obs.elapsed_ms, obs.estimated_tokens, obs.text
                    )),
                    Err(_) => Some(format!(
                        "# new_window=[{}] {} \"{}\"",
                        nw.id, nw.process_name, nw.title
                    )),
                }
            } else {
                None
            }
        } else {
            None
        };

        let diff_text = if aborted {
            "ABORTED: real human mouse/keyboard input detected; stopped immediately.".to_string()
        } else if return_diff && !is_screen_target {
            match self.observe(&ObserveOptions {
                window: Some(win.id.to_string()),
                diff: true,
                max_chars: Some(12_000),
                ..Default::default()
            }) {
                Ok(obs) => obs.text,
                Err(e) => format!("(diff unavailable: {e})"),
            }
        } else {
            "ok".to_string()
        };

        Ok(ActResult {
            steps_executed: executed,
            total_steps: total,
            aborted_by_human: aborted,
            failed_step,
            failure_reason,
            warning: risk_warning,
            diff_text,
            new_window_snapshot,
            elapsed_ms: start.elapsed().as_millis() as u64,
        })
    }

    fn verify_expectation(
        &self,
        win: &WindowInfo,
        step: &ActStep,
        exp: &StepExpectation,
        epoch_before: u64,
        is_screen_target: bool,
    ) -> Result<(), String> {
        let timeout = Duration::from_millis(exp.timeout_ms.unwrap_or(1_500).clamp(100, 15_000));
        let deadline = Instant::now() + timeout;

        loop {
            let mut all_ok = true;
            let mut last_err = String::new();

            if exp.changed == Some(true) && current_pid_epoch(win.pid) == epoch_before {
                all_ok = false;
                last_err = "Expected UI state change, but no UI event occurred for target window.".into();
            }

            if all_ok
                && let Some(ref needle) = exp.url_or_title_contains
                && !is_screen_target
            {
                let needle_l = strip_diacritics(needle).to_ascii_lowercase();
                let live_title = inspect_hwnd(HWND(win.hwnd as *mut _))
                    .map(|w| strip_diacritics(&w.title).to_ascii_lowercase())
                    .unwrap_or_default();
                let mut matched = live_title.contains(&needle_l);
                if !matched
                    && let Ok(obs) = self.observe(&ObserveOptions {
                        window: Some(win.id.to_string()),
                        diff: false,
                        source: ObserveSource::Uia,
                        ..Default::default()
                    })
                {
                    matched = strip_diacritics(&obs.text).to_ascii_lowercase().contains(&needle_l);
                }
                if !matched {
                    all_ok = false;
                    last_err = format!("Expected title/URL containing '{needle}'");
                }
            }

            if all_ok
                && let Some(ref val_sub) = exp.value_contains
                && let Some(ref id_s) = step.id
                && !is_screen_target
            {
                let needle_l = strip_diacritics(val_sub).to_ascii_lowercase();
                let cur_val = self
                    .read_element(Some(&win.id), id_s, 0, 2000)
                    .unwrap_or_default();
                if !strip_diacritics(&cur_val)
                    .to_ascii_lowercase()
                    .contains(&needle_l)
                {
                    all_ok = false;
                    last_err = format!(
                        "Expected [{id_s}] value containing '{val_sub}', got '{cur_val}'"
                    );
                }
            }

            if all_ok && let Some(ref query) = exp.appears {
                // Offscreen-aware UIA check first so below-the-fold sections (like Steam DLCs)
                // succeed in ~200ms instead of timing out!
                let obs_res = if is_screen_target {
                    self.observe(&ObserveOptions {
                        scope: ObserveScope::Screen,
                        source: ObserveSource::Ocr,
                        diff: false,
                        ..Default::default()
                    })
                } else {
                    self.observe(&ObserveOptions {
                        window: Some(win.id.to_string()),
                        diff: false,
                        source: ObserveSource::Uia,
                        include_offscreen: true,
                        max_nodes: 2_500,
                        ..Default::default()
                    })
                };
                let found = match obs_res {
                    Ok(o) => {
                        let q_norm = strip_diacritics(query).to_ascii_lowercase();
                        strip_diacritics(&o.text).to_ascii_lowercase().contains(&q_norm)
                    }
                    Err(_) => false,
                };
                if !found {
                    all_ok = false;
                    last_err = format!("Expected '{query}' to appear");
                }
            }

            if all_ok && let Some(ref gone_spec) = exp.gone && !is_screen_target {
                let still_present = if let Ok(o) = self.observe(&ObserveOptions {
                    window: Some(win.id.to_string()),
                    diff: false,
                    ..Default::default()
                }) {
                    if let Some(nid) = NodeId::parse(gone_spec) {
                        self.get_window_cache(win.hwnd).is_some_and(|c| {
                            c.lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .arena
                                .get_by_id(nid)
                                .is_some()
                        })
                    } else {
                        let q_norm = strip_diacritics(gone_spec).to_ascii_lowercase();
                        strip_diacritics(&o.text).to_ascii_lowercase().contains(&q_norm)
                    }
                } else {
                    false
                };
                if still_present {
                    all_ok = false;
                    last_err = format!("Expected '{gone_spec}' to disappear");
                }
            }

            if all_ok {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(last_err);
            }
            std::thread::sleep(Duration::from_millis(120));
        }
    }

    /// Safety guard for `scope=screen` physical clicks: verifies the window under `(x, y)` is
    /// NOT on the hard denylist (Antigravity, UAC, Credential UI) and obeys elevation policy!
    fn check_point_safety(&self, x: i32, y: i32) -> Result<()> {
        unsafe {
            let hit = WindowFromPoint(POINT { x, y });
            if hit.is_invalid() {
                return Ok(());
            }
            let root = GetAncestor(hit, GA_ROOT);
            let target = if root.is_invalid() { hit } else { root };
            if let Some(info) = inspect_hwnd(target) {
                if info.is_blocked {
                    bail!(
                        "{}",
                        info.block_reason
                            .as_deref()
                            .unwrap_or("Target coordinates land on a hard-denied window.")
                    );
                }
                match self
                    .policy_store
                    .evaluate_elevated_access(info.is_elevated, is_self_elevated())
                {
                    ElevationDecision::Allowed | ElevationDecision::AllowedWithRiskWarning(_) => {}
                    ElevationDecision::DeniedDefault(m)
                    | ElevationDecision::LockedNeedsCliUnlock(m)
                    | ElevationDecision::NeedsProcessElevation(m) => bail!("{m}"),
                }
            }
        }
        Ok(())
    }

    fn execute_single_step(
        &self,
        win: &WindowInfo,
        hwnd: HWND,
        step: &ActStep,
        pace: PaceMode,
        is_screen_target: bool,
    ) -> Result<()> {
        let verb = step.action.trim().to_ascii_lowercase();

        let (node_rect, runtime_id, is_password) = if let Some(ref id_str) = step.id {
            let nid = NodeId::parse(id_str)
                .ok_or_else(|| anyhow!("Invalid element id '{id_str}' (expected e.g. 'e5' or 'o2')"))?;
            let cache_arc = self
                .get_window_cache(win.hwnd)
                .or_else(|| self.get_window_cache(SCREEN_SENTINEL_HWND))
                .ok_or_else(|| anyhow!("No cached snapshot for {}; call observe first.", win.id))?;
            let wc = cache_arc.lock().unwrap_or_else(|e| e.into_inner());
            let node = wc
                .arena
                .get_by_id(nid)
                .ok_or_else(|| anyhow!("Element '{id_str}' not found in current snapshot of {}", win.id))?;
            let rid = wc.runtime_ids.get(&nid).cloned();
            (
                Some(node.rect),
                rid,
                node.state.contains(NodeState::PASSWORD),
            )
        } else {
            (None, None, false)
        };

        let target_point = match (step.x, step.y, node_rect) {
            (Some(x), Some(y), _) => Some((x, y)),
            (_, _, Some(r)) if !r.is_empty() => Some(r.center()),
            _ => None,
        };

        // Helper for physical actions: acquires global physical input lane & checks screen-point safety
        let run_physical = |pt: Option<(i32, i32)>, f: Box<dyn FnOnce() -> Result<()>>| -> Result<()> {
            if let Some((px, py)) = pt
                && is_screen_target
            {
                self.check_point_safety(px, py)?;
            }
            let _phys = self
                .physical_input_lane
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !is_screen_target {
                input::bring_to_foreground(hwnd);
            }
            f()
        };

        match verb.as_str() {
            "invoke" | "click" => {
                // Parallel background UIA Pattern path (no global physical_input_lane needed!)
                if pace == PaceMode::Instant
                    && let Some(rid) = runtime_id
                    && self
                        .uia
                        .exec_pattern(win.hwnd, rid, PatternAction::Invoke)
                        .unwrap_or(false)
                {
                    return Ok(());
                }
                let (x, y) = target_point
                    .ok_or_else(|| anyhow!("click requires an element id or (x, y) coordinates"))?;
                run_physical(
                    Some((x, y)),
                    Box::new(move || input::click_point_paced(x, y, MouseButton::Left, false, pace)),
                )
            }
            "mouse_click" => {
                let (x, y) = target_point
                    .ok_or_else(|| anyhow!("mouse_click requires an element id or (x, y)"))?;
                run_physical(
                    Some((x, y)),
                    Box::new(move || input::click_point_paced(x, y, MouseButton::Left, false, pace)),
                )
            }
            "middle_click" => {
                let (x, y) = target_point
                    .ok_or_else(|| anyhow!("middle_click requires id or (x, y)"))?;
                run_physical(
                    Some((x, y)),
                    Box::new(move || {
                        input::click_point_paced(x, y, MouseButton::Middle, false, pace)
                    }),
                )
            }
            "hover" | "move_mouse" | "move" => {
                let (x, y) = target_point
                    .ok_or_else(|| anyhow!("hover/move_mouse requires id or (x, y)"))?;
                run_physical(
                    Some((x, y)),
                    Box::new(move || input::move_mouse_paced(x, y, pace)),
                )
            }
            "drag" => {
                let (x1, y1) = target_point
                    .ok_or_else(|| anyhow!("drag requires starting id or (x, y)"))?;
                let end_point = if let (Some(tx), Some(ty)) = (step.to_x, step.to_y) {
                    Some((tx, ty))
                } else if let Some(ref tid) = step.to_id {
                    let nid = NodeId::parse(tid)
                        .ok_or_else(|| anyhow!("Invalid drag destination id '{tid}'"))?;
                    self.get_window_cache(win.hwnd)
                        .and_then(|c| {
                            c.lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .arena
                                .get_by_id(nid)
                                .filter(|n| !n.rect.is_empty())
                                .map(|n| n.rect.center())
                        })
                } else {
                    None
                };
                let (x2, y2) = end_point
                    .ok_or_else(|| anyhow!("drag requires destination to_id or (to_x, to_y)"))?;
                run_physical(
                    Some((x1, y1)),
                    Box::new(move || input::drag_mouse(x1, y1, x2, y2)),
                )
            }
            "double_click" | "dblclick" => {
                let (x, y) = target_point
                    .ok_or_else(|| anyhow!("double_click requires id or (x, y)"))?;
                run_physical(
                    Some((x, y)),
                    Box::new(move || input::click_point_paced(x, y, MouseButton::Left, true, pace)),
                )
            }
            "right_click" | "rclick" => {
                let (x, y) = target_point
                    .ok_or_else(|| anyhow!("right_click requires id or (x, y)"))?;
                run_physical(
                    Some((x, y)),
                    Box::new(move || {
                        input::click_point_paced(x, y, MouseButton::Right, false, pace)
                    }),
                )
            }
            "toggle" => {
                if let Some(rid) = runtime_id
                    && self
                        .uia
                        .exec_pattern(win.hwnd, rid, PatternAction::Toggle)
                        .unwrap_or(false)
                {
                    return Ok(());
                }
                let (x, y) = target_point.ok_or_else(|| anyhow!("toggle fallback needs coordinates"))?;
                run_physical(
                    Some((x, y)),
                    Box::new(move || input::click_point_paced(x, y, MouseButton::Left, false, pace)),
                )
            }
            "select" => {
                if let Some(rid) = runtime_id
                    && self
                        .uia
                        .exec_pattern(win.hwnd, rid, PatternAction::Select)
                        .unwrap_or(false)
                {
                    return Ok(());
                }
                let (x, y) = target_point.ok_or_else(|| anyhow!("select fallback needs coordinates"))?;
                run_physical(
                    Some((x, y)),
                    Box::new(move || input::click_point_paced(x, y, MouseButton::Left, false, pace)),
                )
            }
            "expand" => {
                if let Some(rid) = runtime_id
                    && self
                        .uia
                        .exec_pattern(win.hwnd, rid, PatternAction::Expand)
                        .unwrap_or(false)
                {
                    return Ok(());
                }
                let (x, y) = target_point.ok_or_else(|| anyhow!("expand fallback needs coordinates"))?;
                run_physical(
                    Some((x, y)),
                    Box::new(move || input::click_point_paced(x, y, MouseButton::Left, false, pace)),
                )
            }
            "collapse" => {
                if let Some(rid) = runtime_id
                    && self
                        .uia
                        .exec_pattern(win.hwnd, rid, PatternAction::Collapse)
                        .unwrap_or(false)
                {
                    return Ok(());
                }
                let (x, y) = target_point.ok_or_else(|| anyhow!("collapse fallback needs coordinates"))?;
                run_physical(
                    Some((x, y)),
                    Box::new(move || input::click_point_paced(x, y, MouseButton::Left, false, pace)),
                )
            }
            "focus" => {
                let _phys = self
                    .physical_input_lane
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if !is_screen_target {
                    input::bring_to_foreground(hwnd);
                }
                if let Some(rid) = runtime_id {
                    let _ = self.uia.exec_pattern(win.hwnd, rid, PatternAction::Focus);
                }
                Ok(())
            }
            "set_value" => {
                let text = step
                    .text
                    .as_deref()
                    .ok_or_else(|| anyhow!("set_value requires 'text'"))?
                    .to_string();
                // Under `Instant`, prefer UIA ValuePattern (background-safe, parallel!).
                // Under `Natural`, click + Ctrl+A + human-paced typing so React onChange & masks fire!
                if pace == PaceMode::Instant
                    && !is_password
                    && let Some(rid) = runtime_id.clone()
                    && self
                        .uia
                        .set_value(win.hwnd, rid, text.clone())
                        .unwrap_or(false)
                {
                    return Ok(());
                }
                run_physical(
                    target_point,
                    Box::new(move || {
                        if let Some((x, y)) = target_point {
                            input::click_point_paced(x, y, MouseButton::Left, false, pace)?;
                        }
                        input::send_hotkey("ctrl+a")?;
                        input::type_unicode_paced(&text, pace)
                    }),
                )
            }
            "type" => {
                let text = step
                    .text
                    .as_deref()
                    .ok_or_else(|| anyhow!("type requires 'text'"))?
                    .to_string();
                let rid_opt = runtime_id.clone();
                let win_hwnd = win.hwnd;
                run_physical(
                    target_point,
                    Box::new(move || {
                        if let Some(rid) = rid_opt {
                            let focused = self
                                .uia
                                .exec_pattern(win_hwnd, rid, PatternAction::Focus)
                                .unwrap_or(false);
                            if !focused && let Some((x, y)) = target_point {
                                input::click_point_paced(x, y, MouseButton::Left, false, pace)?;
                            }
                        } else if let Some((x, y)) = target_point {
                            input::click_point_paced(x, y, MouseButton::Left, false, pace)?;
                        }
                        input::type_unicode_paced(&text, pace)
                    }),
                )
            }
            "hotkey" | "key" => {
                let keys = step
                    .text
                    .as_deref()
                    .ok_or_else(|| anyhow!("hotkey requires 'text' (e.g. 'ctrl+s', 'enter')"))?
                    .to_string();
                run_physical(None, Box::new(move || input::send_hotkey(&keys)))
            }
            "scroll" => {
                if let Some(rid) = runtime_id
                    && step.delta_y.is_none()
                    && step.delta_x.is_none()
                    && self
                        .uia
                        .exec_pattern(win.hwnd, rid, PatternAction::ScrollIntoView)
                        .unwrap_or(false)
                {
                    return Ok(());
                }
                let (x, y) = target_point.unwrap_or_else(|| win.rect.center());
                let dy = step.delta_y.unwrap_or(-3);
                let dx = step.delta_x.unwrap_or(0);
                run_physical(
                    Some((x, y)),
                    Box::new(move || input::scroll_at(x, y, dy, dx)),
                )
            }
            "scroll_to" => {
                let pct = step
                    .delta_y
                    .ok_or_else(|| anyhow!("scroll_to requires delta_y as vertical percent (0..=100)"))?
                    .clamp(0, 100) as f64;
                if let Some(rid) = runtime_id
                    && self
                        .uia
                        .exec_pattern(win.hwnd, rid, PatternAction::SetVerticalScrollPercent(pct))
                        .unwrap_or(false)
                {
                    return Ok(());
                }
                // Fallback: find the first vertically scrollable node in the cached window
                let fallback_rid = self.get_window_cache(win.hwnd).and_then(|c| {
                    let wc = c.lock().unwrap_or_else(|e| e.into_inner());
                    wc.arena
                        .nodes
                        .iter()
                        .find(|n| n.scroll_v_pct.is_some())
                        .and_then(|n| wc.runtime_ids.get(&n.id).cloned())
                });
                if let Some(rid) = fallback_rid
                    && self
                        .uia
                        .exec_pattern(win.hwnd, rid, PatternAction::SetVerticalScrollPercent(pct))
                        .unwrap_or(false)
                {
                    return Ok(());
                }
                bail!("No ScrollPattern-capable container found for scroll_to({pct}%)")
            }
            "scroll_into_view" => {
                // Direct ID path
                if let Some(rid) = runtime_id
                    && self
                        .uia
                        .exec_pattern(win.hwnd, rid, PatternAction::ScrollIntoView)
                        .unwrap_or(false)
                {
                    return Ok(());
                }
                // Fuzzy query path across offscreen UIA nodes (zero blind scrolling!)
                let query = step
                    .text
                    .as_deref()
                    .ok_or_else(|| anyhow!("scroll_into_view requires 'id' or 'text' query"))?;
                let _ = self.observe(&ObserveOptions {
                    window: Some(win.id.to_string()),
                    diff: false,
                    source: ObserveSource::Uia,
                    include_offscreen: true,
                    max_nodes: 3_000,
                    ..Default::default()
                })?;
                let (_, hits) = self.find(Some(&win.id), query, None, false, 5)?;
                let target_hit = hits
                    .first()
                    .ok_or_else(|| anyhow!("scroll_into_view: no element matching '{query}' found"))?;
                let rid = self
                    .get_window_cache(win.hwnd)
                    .and_then(|c| {
                        c.lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .runtime_ids
                            .get(&target_hit.id)
                            .cloned()
                    })
                    .ok_or_else(|| anyhow!("scroll_into_view: missing UIA handle for {}", target_hit.id))?;
                if self
                    .uia
                    .exec_pattern(win.hwnd, rid, PatternAction::ScrollIntoView)
                    .unwrap_or(false)
                {
                    return Ok(());
                }
                bail!("Element [{}] does not support UIA ScrollItemPattern", target_hit.id)
            }
            other => bail!("Unsupported action '{other}'"),
        }
    }

    /// High-level intent helper: matches `{label -> value}` pairs to interactive form fields,
    /// fills each one (with `instant` or `natural` cadence), verifies every field, and optionally submits.
    pub fn fill_form<F>(
        &self,
        window: Option<&str>,
        fields: &[FillField],
        submit_label: Option<&str>,
        pace: PaceMode,
        mut on_progress: F,
    ) -> Result<FillFormResult>
    where
        F: FnMut(usize, usize, &str),
    {
        let start = Instant::now();
        let obs = self.observe(&ObserveOptions {
            window: window.map(str::to_string),
            diff: false,
            source: ObserveSource::Auto,
            ..Default::default()
        })?;
        let win = obs.window;

        let cache_arc = self
            .get_window_cache(win.hwnd)
            .ok_or_else(|| anyhow!("Window snapshot missing"))?;
        let arena = cache_arc
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .arena
            .clone();

        let mut finder = FuzzyFinder::new();
        let mut results = Vec::with_capacity(fields.len());
        let total = fields.len() + usize::from(submit_label.is_some());
        let mut aborted = false;

        for (i, field) in fields.iter().enumerate() {
            on_progress(i, total, &format!("fill '{}'", field.label));
            let hits = finder.find(
                &arena,
                &FindOptions {
                    query: field.label.clone(),
                    role: None,
                    interactive_only: true,
                    limit: 8,
                },
            );
            // Prefer form-input controls over generic links/text
            let best = hits
                .iter()
                .find(|h| {
                    matches!(
                        h.role,
                        ControlRole::Edit
                            | ControlRole::ComboBox
                            | ControlRole::CheckBox
                            | ControlRole::RadioButton
                            | ControlRole::Spinner
                            | ControlRole::Document
                    )
                })
                .or_else(|| hits.first());

            let Some(target) = best else {
                results.push(FillFieldResult {
                    label: field.label.clone(),
                    matched_id: None,
                    matched_name: String::new(),
                    verified: false,
                    detail: "no matching interactive control found".into(),
                });
                continue;
            };

            let node_state = arena
                .get_by_id(target.id)
                .map(|n| n.state)
                .unwrap_or(NodeState::NONE);

            let step = match target.role {
                ControlRole::CheckBox => {
                    let want_checked = matches!(
                        field.value.trim().to_ascii_lowercase().as_str(),
                        "true" | "1" | "yes" | "sim" | "on" | "check" | "checked"
                    );
                    let is_checked = node_state.contains(NodeState::CHECKED);
                    if want_checked == is_checked {
                        results.push(FillFieldResult {
                            label: field.label.clone(),
                            matched_id: Some(target.id),
                            matched_name: target.name.to_string(),
                            verified: true,
                            detail: format!("already checked={is_checked}"),
                        });
                        continue;
                    }
                    ActStep {
                        action: "toggle".into(),
                        id: Some(target.id.to_string()),
                        x: None,
                        y: None,
                        to_x: None,
                        to_y: None,
                        to_id: None,
                        text: None,
                        delta_y: None,
                        delta_x: None,
                        expect: None,
                    }
                }
                ControlRole::RadioButton => ActStep {
                    action: "select".into(),
                    id: Some(target.id.to_string()),
                    x: None,
                    y: None,
                    to_x: None,
                    to_y: None,
                    to_id: None,
                    text: None,
                    delta_y: None,
                    delta_x: None,
                    expect: None,
                },
                ControlRole::Spinner => ActStep {
                    action: "type".into(),
                    id: Some(target.id.to_string()),
                    x: None,
                    y: None,
                    to_x: None,
                    to_y: None,
                    to_id: None,
                    text: Some(field.value.clone()),
                    delta_y: None,
                    delta_x: None,
                    expect: None,
                },
                _ => ActStep {
                    action: "set_value".into(),
                    id: Some(target.id.to_string()),
                    x: None,
                    y: None,
                    to_x: None,
                    to_y: None,
                    to_id: None,
                    text: Some(field.value.clone()),
                    delta_y: None,
                    delta_x: None,
                    expect: None,
                },
            };

            let act_res = self.act_with_options(
                Some(&win.id),
                &[step],
                pace,
                false,
                |_, _, _| {},
            )?;
            if act_res.aborted_by_human {
                aborted = true;
                break;
            }

            // Verify filled value on text/value inputs
            let (verified, detail) = match target.role {
                ControlRole::Edit | ControlRole::ComboBox | ControlRole::Document => {
                    let actual = self
                        .read_element(Some(&win.id), &target.id.to_string(), 0, 500)
                        .unwrap_or_default();
                    let ok = strip_diacritics(&actual)
                        .to_ascii_lowercase()
                        .contains(&strip_diacritics(&field.value).to_ascii_lowercase());
                    (
                        ok,
                        if ok {
                            format!("verified val=\"{actual}\"")
                        } else {
                            format!("mismatch: actual=\"{actual}\"")
                        },
                    )
                }
                _ => (true, format!("applied ({})", target.role.as_str())),
            };

            results.push(FillFieldResult {
                label: field.label.clone(),
                matched_id: Some(target.id),
                matched_name: target.name.to_string(),
                verified,
                detail,
            });
        }

        let mut submitted = false;
        if !aborted && let Some(sub_lbl) = submit_label {
            on_progress(fields.len(), total, &format!("submit '{sub_lbl}'"));
            let hits = finder.find(
                &arena,
                &FindOptions {
                    query: sub_lbl.to_string(),
                    role: Some(ControlRole::Button),
                    interactive_only: true,
                    limit: 5,
                },
            );
            if let Some(btn) = hits.first() {
                let step = ActStep {
                    action: "click".into(),
                    id: Some(btn.id.to_string()),
                    x: None,
                    y: None,
                    to_x: None,
                    to_y: None,
                    to_id: None,
                    text: None,
                    delta_y: None,
                    delta_x: None,
                    expect: None,
                };
                let res = self.act_with_options(
                    Some(&win.id),
                    &[step],
                    pace,
                    false,
                    |_, _, _| {},
                )?;
                submitted = !res.aborted_by_human;
                aborted = res.aborted_by_human;
            }
        }

        wait_for_ui_settle_pid(win.pid, 90, 1_100);
        let diff_text = match self.observe(&ObserveOptions {
            window: Some(win.id.to_string()),
            diff: true,
            ..Default::default()
        }) {
            Ok(o) => o.text,
            Err(e) => format!("(diff unavailable: {e})"),
        };

        Ok(FillFormResult {
            fields: results,
            submitted,
            aborted_by_human: aborted,
            diff_text,
            elapsed_ms: start.elapsed().as_millis() as u64,
        })
    }

    /// High-level browser intent helper: focuses the browser window, navigates to `url` (optionally
    /// in a new tab), waits until the page title/URL changes and settles, and returns the snapshot.
    pub fn navigate(
        &self,
        window: Option<&str>,
        url: &str,
        new_tab: bool,
        wait_text: Option<&str>,
        timeout_ms: u64,
        pace: PaceMode,
    ) -> Result<NavigateResult> {
        let start = Instant::now();
        let win = resolve_window(window)
            .ok_or_else(|| anyhow!("No matching browser window found."))?;
        if win.is_blocked {
            bail!(
                "{}",
                win.block_reason
                    .as_deref()
                    .unwrap_or("Target window is hard-denied.")
            );
        }

        let initial_title = win.title.to_string();
        let mut steps = vec![ActStep {
            action: "focus".into(),
            id: None,
            x: None,
            y: None,
            to_x: None,
            to_y: None,
            to_id: None,
            text: None,
            delta_y: None,
            delta_x: None,
            expect: None,
        }];
        steps.push(ActStep {
            action: "hotkey".into(),
            id: None,
            x: None,
            y: None,
            to_x: None,
            to_y: None,
            to_id: None,
            text: Some(if new_tab { "ctrl+t" } else { "ctrl+l" }.into()),
            delta_y: None,
            delta_x: None,
            expect: None,
        });
        steps.push(ActStep {
            action: "type".into(),
            id: None,
            x: None,
            y: None,
            to_x: None,
            to_y: None,
            to_id: None,
            text: Some(url.to_string()),
            delta_y: None,
            delta_x: None,
            expect: None,
        });
        steps.push(ActStep {
            action: "hotkey".into(),
            id: None,
            x: None,
            y: None,
            to_x: None,
            to_y: None,
            to_id: None,
            text: Some("enter".into()),
            delta_y: None,
            delta_x: None,
            expect: None,
        });

        let _ = self.act_with_options(Some(&win.id), &steps, pace, false, |_, _, _| {})?;

        // Wait until page title changes (or wait_text appears) and UI settles
        let deadline = Instant::now() + Duration::from_millis(timeout_ms.clamp(1_000, 20_000));
        let hwnd = HWND(win.hwnd as *mut _);
        let mut settled = false;
        let mut final_obs = None;

        // Brief grace period for navigation to start
        std::thread::sleep(Duration::from_millis(250));

        while Instant::now() < deadline {
            let live_title = inspect_hwnd(hwnd)
                .map(|w| w.title.to_string())
                .unwrap_or_default();
            let title_changed = !live_title.is_empty()
                && live_title != initial_title
                && !live_title.eq_ignore_ascii_case("Nova guia")
                && !live_title.eq_ignore_ascii_case("New Tab");

            if let Some(needle) = wait_text {
                if let Ok(obs) = self.observe(&ObserveOptions {
                    window: Some(win.id.to_string()),
                    diff: false,
                    ..Default::default()
                }) {
                    let q = strip_diacritics(needle).to_ascii_lowercase();
                    if strip_diacritics(&obs.text).to_ascii_lowercase().contains(&q) {
                        settled = true;
                        final_obs = Some(obs);
                        break;
                    }
                }
            } else if title_changed {
                wait_for_ui_settle_pid(win.pid, 110, 900);
                if let Ok(obs) = self.observe(&ObserveOptions {
                    window: Some(win.id.to_string()),
                    diff: false,
                    ..Default::default()
                }) {
                    settled = true;
                    final_obs = Some(obs);
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(120));
        }

        let obs = match final_obs {
            Some(o) => o,
            None => self.observe(&ObserveOptions {
                window: Some(win.id.to_string()),
                diff: false,
                ..Default::default()
            })?,
        };

        let final_url = self.get_window_cache(win.hwnd).and_then(|c| {
            let wc = c.lock().unwrap_or_else(|e| e.into_inner());
            wc.arena
                .nodes
                .iter()
                .find(|n| n.role == ControlRole::Document)
                .and_then(|n| n.value.as_ref().map(|v| v.to_string()))
        });

        Ok(NavigateResult {
            final_title: obs.window.title.to_string(),
            window: obs.window,
            final_url,
            settled,
            snapshot_text: obs.text,
            elapsed_ms: start.elapsed().as_millis() as u64,
        })
    }

    pub fn read_element(
        &self,
        window: Option<&str>,
        id_str: &str,
        offset: usize,
        max_chars: usize,
    ) -> Result<String> {
        let win = resolve_window(window)
            .ok_or_else(|| anyhow!("No matching visible window found."))?;
        if win.is_blocked {
            bail!(
                "{}",
                win.block_reason
                    .as_deref()
                    .unwrap_or("Target window is hard-denied.")
            );
        }
        let nid = NodeId::parse(id_str)
            .ok_or_else(|| anyhow!("Invalid element id '{id_str}'"))?;
        let cache_arc = self
            .get_window_cache(win.hwnd)
            .ok_or_else(|| anyhow!("No cached snapshot for {}; call observe first.", win.id))?;
        let (rid_opt, fallback_text, is_password) = {
            let wc = cache_arc.lock().unwrap_or_else(|e| e.into_inner());
            let node = wc
                .arena
                .get_by_id(nid)
                .ok_or_else(|| anyhow!("Element '{id_str}' not found"))?;
            let is_pwd = node.state.contains(NodeState::PASSWORD);
            let fb = node
                .value
                .clone()
                .map(|v| v.to_string())
                .unwrap_or_else(|| node.name.to_string());
            (wc.runtime_ids.get(&nid).cloned(), fb, is_pwd)
        };
        if is_password {
            bail!("Refused: element is a password field.");
        }
        let full = match rid_opt {
            Some(rid) => self
                .uia
                .read_text(win.hwnd, rid)
                .unwrap_or(fallback_text),
            None => fallback_text,
        };
        let slice: String = full.chars().skip(offset).take(max_chars.clamp(1, 32_000)).collect();
        Ok(slice)
    }

    pub fn wait_for(
        &self,
        window: Option<&str>,
        cond: WaitCondition,
        timeout_ms: u64,
    ) -> Result<(bool, String)> {
        let timeout = Duration::from_millis(timeout_ms.clamp(100, 30_000));
        if let WaitCondition::Job { job_id } = cond {
            let slot = {
                let jobs = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
                jobs.get(&job_id)
                    .cloned()
                    .ok_or_else(|| anyhow!("Unknown job_id '{job_id}'"))?
            };
            return match slot.wait_timeout(timeout) {
                Some(Ok(text)) => Ok((true, format!("# job={job_id} status=completed\n{text}"))),
                Some(Err(err)) => bail!("Job {job_id} failed: {err}"),
                None => Ok((false, format!("job={job_id} still running after {timeout_ms}ms"))),
            };
        }

        let deadline = Instant::now() + timeout;
        let start_epoch = current_dirty_epoch();

        while Instant::now() < deadline {
            match &cond {
                WaitCondition::Changed => {
                    if current_dirty_epoch() != start_epoch {
                        let obs = self.observe(&ObserveOptions {
                            window: window.map(str::to_string),
                            diff: true,
                            ..Default::default()
                        })?;
                        return Ok((true, obs.text));
                    }
                }
                WaitCondition::Appears { query, role } => {
                    let obs = self.observe(&ObserveOptions {
                        window: window.map(str::to_string),
                        diff: false,
                        ..Default::default()
                    })?;
                    let (_, hits) =
                        self.find(Some(&obs.window.id), query, *role, false, 5)?;
                    if !hits.is_empty() {
                        let top = &hits[0];
                        return Ok((
                            true,
                            format!(
                                "appeared [{}] {} \"{}\"",
                                top.id,
                                top.role.as_str(),
                                top.name
                            ),
                        ));
                    }
                }
                WaitCondition::Gone { id } => {
                    let obs = self.observe(&ObserveOptions {
                        window: window.map(str::to_string),
                        diff: false,
                        ..Default::default()
                    })?;
                    let still_there = self.get_window_cache(obs.window.hwnd).is_some_and(|c| {
                        c.lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .arena
                            .get_by_id(*id)
                            .is_some()
                    });
                    if !still_there {
                        return Ok((true, format!("gone [{id}]")));
                    }
                }
                WaitCondition::Job { .. } => unreachable!(),
            }
            std::thread::sleep(Duration::from_millis(90));
        }

        Ok((false, format!("timeout after {timeout_ms}ms")))
    }

    pub fn capture(&self, opts: &CaptureOptions) -> Result<CaptureResult> {
        let win = resolve_window(opts.window.as_deref())
            .ok_or_else(|| anyhow!("No matching visible window found."))?;
        if win.is_blocked {
            bail!(
                "{}",
                win.block_reason
                    .as_deref()
                    .unwrap_or("Target window is hard-denied.")
            );
        }

        let target_rect = opts.region.unwrap_or(win.rect);
        let hwnd = HWND(win.hwnd as *mut _);
        let mut img = if opts.region.is_some() {
            capture_screen_region(target_rect)?
        } else {
            capture_window_or_region(hwnd, target_rect)?
        };

        let dhash = img.dhash();

        if let Some(cache_arc) = self.get_window_cache(win.hwnd) {
            let mut wc = cache_arc.lock().unwrap_or_else(|e| e.into_inner());
            if wc.last_capture_dhash == Some(dhash) && !opts.marks {
                return Ok(CaptureResult {
                    unchanged: true,
                    jpeg_base64: None,
                    width: img.width,
                    height: img.height,
                    dhash,
                    marks_drawn: 0,
                    note: "Visual frame unchanged (matching dHash); skipped re-sending image."
                        .into(),
                });
            }
            wc.last_capture_dhash = Some(dhash);
        }

        let mut marks_drawn = 0usize;
        if opts.marks {
            let marks: Vec<(String, Rect)> = self
                .get_window_cache(win.hwnd)
                .map(|c| {
                    let wc = c.lock().unwrap_or_else(|e| e.into_inner());
                    wc.arena
                        .nodes
                        .iter()
                        .filter(|n| n.is_interactive() && !n.rect.is_empty())
                        .take(60)
                        .map(|n| (n.id.to_string(), n.rect))
                        .collect()
                })
                .unwrap_or_default();
            marks_drawn = marks.len();
            img.draw_set_of_marks(&marks);
        }

        let img = img.downscale_if_needed(opts.max_dim.clamp(320, 1920));
        let b64 = encode_jpeg_base64(&img)?;

        Ok(CaptureResult {
            unchanged: false,
            jpeg_base64: Some(b64),
            width: img.width,
            height: img.height,
            dhash,
            marks_drawn,
            note: format!(
                "Captured {} ({}x{}, marks={})",
                win.id, img.width, img.height, marks_drawn
            ),
        })
    }

    fn write_audit_entry(&self, win: &WindowInfo, step: &ActStep) {
        let path = self.brand.audit_log_path();
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let entry = serde_json::json!({
            "ts": ts,
            "app": self.brand.slug,
            "window_id": win.id,
            "process": win.process_name,
            "elevated": win.is_elevated,
            "action": step.action,
            "target_id": step.id,
            "has_coords": step.x.is_some() && step.y.is_some(),
        });
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) {
            let _ = writeln!(f, "{entry}");
        }
    }
}
