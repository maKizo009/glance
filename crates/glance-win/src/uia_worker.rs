use anyhow::{Context, Result, anyhow, bail};
use compact_str::CompactString;
use crossbeam_channel::{Receiver, Sender, bounded};
use glance_core::{ControlRole, NodeSource, NodeState, PatternFlags, RawNode, Rect};
use rustc_hash::FxHashMap;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, SAFEARRAY,
};
use windows::Win32::System::Ole::{
    SafeArrayAccessData, SafeArrayGetLBound, SafeArrayGetUBound, SafeArrayUnaccessData,
};
use windows::Win32::System::Variant::{VARIANT, VT_I4};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, CUIAutomation8, CoalesceEventsOptions_Enabled,
    ConnectionRecoveryBehaviorOptions_Enabled, ExpandCollapseState_Collapsed,
    ExpandCollapseState_Expanded, HWINEVENTHOOK, IUIAutomation, IUIAutomation2, IUIAutomation6,
    IUIAutomationCacheRequest, IUIAutomationElement, IUIAutomationExpandCollapsePattern,
    IUIAutomationFocusChangedEventHandler, IUIAutomationFocusChangedEventHandler_Impl,
    IUIAutomationInvokePattern, IUIAutomationLegacyIAccessiblePattern,
    IUIAutomationPropertyChangedEventHandler, IUIAutomationPropertyChangedEventHandler_Impl,
    IUIAutomationScrollItemPattern, IUIAutomationScrollPattern, IUIAutomationSelectionItemPattern,
    IUIAutomationStructureChangedEventHandler, IUIAutomationStructureChangedEventHandler_Impl,
    IUIAutomationTextPattern, IUIAutomationTogglePattern, IUIAutomationValuePattern,
    SetWinEventHook, StructureChangeType, ToggleState_Indeterminate, ToggleState_On, TreeScope,
    TreeScope_Children, TreeScope_Element, TreeScope_Subtree, UIA_AutomationIdPropertyId,
    UIA_BoundingRectanglePropertyId, UIA_ClassNamePropertyId, UIA_ControlTypePropertyId,
    UIA_ExpandCollapseExpandCollapseStatePropertyId, UIA_ExpandCollapsePatternId,
    UIA_FrameworkIdPropertyId, UIA_HasKeyboardFocusPropertyId, UIA_InvokePatternId,
    UIA_IsEnabledPropertyId, UIA_IsExpandCollapsePatternAvailablePropertyId,
    UIA_IsInvokePatternAvailablePropertyId, UIA_IsKeyboardFocusablePropertyId,
    UIA_IsLegacyIAccessiblePatternAvailablePropertyId, UIA_IsOffscreenPropertyId,
    UIA_IsPasswordPropertyId, UIA_IsScrollItemPatternAvailablePropertyId,
    UIA_IsScrollPatternAvailablePropertyId, UIA_IsSelectionItemPatternAvailablePropertyId,
    UIA_IsTextPatternAvailablePropertyId, UIA_IsTogglePatternAvailablePropertyId,
    UIA_IsValuePatternAvailablePropertyId, UIA_LegacyIAccessiblePatternId, UIA_NamePropertyId,
    UIA_RuntimeIdPropertyId, UIA_ScrollItemPatternId, UIA_ScrollPatternId,
    UIA_ScrollVerticalScrollPercentPropertyId, UIA_ScrollVerticallyScrollablePropertyId,
    UIA_SelectionItemIsSelectedPropertyId, UIA_SelectionItemPatternId, UIA_TextPatternId,
    UIA_TogglePatternId, UIA_ToggleToggleStatePropertyId, UIA_ValueIsReadOnlyPropertyId,
    UIA_ValuePatternId, UIA_ValueValuePropertyId, UIA_WindowIsModalPropertyId, UnhookWinEvent,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, EVENT_OBJECT_CREATE, EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE,
    EVENT_OBJECT_NAMECHANGE, EVENT_OBJECT_SHOW, EVENT_OBJECT_STATECHANGE, EVENT_OBJECT_VALUECHANGE,
    EVENT_SYSTEM_DIALOGSTART, EVENT_SYSTEM_FOREGROUND, GetMessageW, GetWindowThreadProcessId, MSG,
    TranslateMessage, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS,
};
use windows::core::{BSTR, Interface, Ref, implement};

/// Global monotonic counter incremented by UIA event handlers whenever anything on screen changes.
static GLOBAL_DIRTY_EPOCH: AtomicU64 = AtomicU64::new(1);
/// Unix timestamp in milliseconds of the last global UIA event.
static LAST_EVENT_MS: AtomicU64 = AtomicU64::new(0);

const PID_SLOTS: usize = 64;
/// Lock-free per-PID dirty epoch & last event timestamp (populated by WinEventHook with ZERO COM!).
/// Prevents background apps (e.g. YouTube in Brave) from delaying settle waits or busting caches
/// for the active target app (e.g. Steam).
static PID_DIRTY_EPOCH: [AtomicU64; PID_SLOTS] = [const { AtomicU64::new(1) }; PID_SLOTS];
static PID_LAST_EVENT_MS: [AtomicU64; PID_SLOTS] = [const { AtomicU64::new(0) }; PID_SLOTS];

#[inline]
fn pid_slot(pid: u32) -> usize {
    (pid as usize).wrapping_mul(0x9E37_79B9) % PID_SLOTS
}

#[inline]
pub fn current_dirty_epoch() -> u64 {
    GLOBAL_DIRTY_EPOCH.load(Ordering::Acquire)
}

#[inline]
pub fn current_pid_epoch(pid: u32) -> u64 {
    if pid == 0 {
        return current_dirty_epoch();
    }
    PID_DIRTY_EPOCH[pid_slot(pid)].load(Ordering::Acquire)
}

#[inline]
pub fn bump_dirty_epoch() {
    GLOBAL_DIRTY_EPOCH.fetch_add(1, Ordering::Release);
    LAST_EVENT_MS.store(now_ms(), Ordering::Release);
}

#[inline]
pub fn bump_pid_epoch(pid: u32) {
    let now = now_ms();
    if pid != 0 {
        let s = pid_slot(pid);
        PID_DIRTY_EPOCH[s].fetch_add(1, Ordering::Release);
        PID_LAST_EVENT_MS[s].store(now, Ordering::Release);
    }
    GLOBAL_DIRTY_EPOCH.fetch_add(1, Ordering::Release);
    LAST_EVENT_MS.store(now, Ordering::Release);
}

#[inline]
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Waits until UI events settle (no events for `quiet_ms`) up to `max_wait_ms`.
/// When `target_pid != 0`, tracks ONLY events belonging to that process so background animations
/// (e.g. video playing in another window) never stall the settle wait!
pub fn wait_for_ui_settle_pid(target_pid: u32, quiet_ms: u64, max_wait_ms: u64) {
    let start = Instant::now();
    let max_dur = Duration::from_millis(max_wait_ms);
    let initial_settle_floor = Duration::from_millis(30);
    let slot = pid_slot(target_pid);

    while start.elapsed() < max_dur {
        let elapsed = start.elapsed();
        if elapsed >= initial_settle_floor {
            let last = if target_pid != 0 {
                PID_LAST_EVENT_MS[slot].load(Ordering::Acquire)
            } else {
                LAST_EVENT_MS.load(Ordering::Acquire)
            };
            let now = now_ms();
            if now.saturating_sub(last) >= quiet_ms {
                return;
            }
        }
        thread::sleep(Duration::from_millis(10));
    }
}

pub fn wait_for_ui_settle(quiet_ms: u64, max_wait_ms: u64) {
    wait_for_ui_settle_pid(0, quiet_ms, max_wait_ms);
}

#[derive(Debug, Clone, Copy)]
pub enum PatternAction {
    Invoke,
    Toggle,
    Select,
    Expand,
    Collapse,
    Focus,
    ScrollIntoView,
    SetVerticalScrollPercent(f64),
}

#[derive(Debug)]
pub struct SnapshotPayload {
    pub raw_nodes: Vec<RawNode>,
    pub truncated: bool,
    pub elapsed_ms: u64,
}

enum WorkerCmd {
    Snapshot {
        hwnd: isize,
        max_raw_nodes: usize,
        budget_ms: u64,
        reply: Sender<Result<SnapshotPayload>>,
    },
    ExecPattern {
        hwnd: isize,
        runtime_id: Vec<i32>,
        action: PatternAction,
        reply: Sender<Result<bool>>,
    },
    SetValue {
        hwnd: isize,
        runtime_id: Vec<i32>,
        value: String,
        reply: Sender<Result<bool>>,
    },
    ReadText {
        hwnd: isize,
        runtime_id: Vec<i32>,
        reply: Sender<Result<String>>,
    },
}

const WORKER_SHARDS: usize = 3;

/// Supervised sharded pool of dedicated MTA UIA worker threads.
/// Each window (`hwnd`) hashes deterministically to a shard so:
/// - Different windows observe & execute UIA Patterns in **true parallel**.
/// - Each shard retains a hot local COM element cache without sharing COM pointers across threads.
/// - If a hung app stalls one shard past its deadline, only that shard is respawned.
pub struct UiaWorkerHandle {
    shards: Vec<std::sync::Mutex<Sender<WorkerCmd>>>,
}

impl UiaWorkerHandle {
    pub fn start() -> Result<Self> {
        let mut shards = Vec::with_capacity(WORKER_SHARDS);
        // Initialize shards sequentially so UIAutomationCore.dll never hits a first-init race.
        for i in 0..WORKER_SHARDS {
            let tx = spawn_worker_thread(i)?;
            shards.push(std::sync::Mutex::new(tx));
        }
        start_event_monitor_thread();
        start_winevent_hook_thread();
        Ok(Self { shards })
    }

    #[inline]
    fn shard_idx(&self, hwnd: isize) -> usize {
        ((hwnd as usize).wrapping_mul(0x9E37_79B9) >> 4) % self.shards.len()
    }

    fn send_with_deadline<T>(
        &self,
        hwnd: isize,
        deadline: Duration,
        build: impl FnOnce(Sender<Result<T>>) -> WorkerCmd,
    ) -> Result<T> {
        let idx = self.shard_idx(hwnd);
        let (reply_tx, reply_rx) = bounded::<Result<T>>(1);
        let cmd = build(reply_tx);
        {
            let guard = self.shards[idx].lock().unwrap_or_else(|e| e.into_inner());
            if guard.send(cmd).is_err() {
                drop(guard);
                let _ = self.respawn(idx);
                bail!("UIA worker shard {idx} disconnected and was respawned; please retry.");
            }
        }
        match reply_rx.recv_timeout(deadline) {
            Ok(res) => res,
            Err(_) => {
                tracing::warn!(
                    shard = idx,
                    timeout_ms = deadline.as_millis() as u64,
                    "UIA worker shard exceeded request deadline; respawning fresh supervisor worker"
                );
                let _ = self.respawn(idx);
                bail!(
                    "UIA request timed out after {}ms on shard {idx} (target app may be hung); worker respawned.",
                    deadline.as_millis()
                );
            }
        }
    }

    fn respawn(&self, idx: usize) -> Result<()> {
        let new_tx = spawn_worker_thread(idx)?;
        let mut guard = self.shards[idx].lock().unwrap_or_else(|e| e.into_inner());
        *guard = new_tx;
        Ok(())
    }

    pub fn snapshot(
        &self,
        hwnd: isize,
        max_raw_nodes: usize,
        budget_ms: u64,
    ) -> Result<SnapshotPayload> {
        let deadline = Duration::from_millis(budget_ms.saturating_add(1_500));
        self.send_with_deadline(hwnd, deadline, |reply| WorkerCmd::Snapshot {
            hwnd,
            max_raw_nodes,
            budget_ms,
            reply,
        })
    }

    pub fn exec_pattern(
        &self,
        hwnd: isize,
        runtime_id: Vec<i32>,
        action: PatternAction,
    ) -> Result<bool> {
        self.send_with_deadline(hwnd, Duration::from_millis(2_500), |reply| {
            WorkerCmd::ExecPattern {
                hwnd,
                runtime_id,
                action,
                reply,
            }
        })
    }

    pub fn set_value(&self, hwnd: isize, runtime_id: Vec<i32>, value: String) -> Result<bool> {
        self.send_with_deadline(hwnd, Duration::from_millis(2_500), |reply| {
            WorkerCmd::SetValue {
                hwnd,
                runtime_id,
                value,
                reply,
            }
        })
    }

    pub fn read_text(&self, hwnd: isize, runtime_id: Vec<i32>) -> Result<String> {
        self.send_with_deadline(hwnd, Duration::from_millis(2_500), |reply| {
            WorkerCmd::ReadText {
                hwnd,
                runtime_id,
                reply,
            }
        })
    }
}

fn spawn_worker_thread(shard_idx: usize) -> Result<Sender<WorkerCmd>> {
    let (tx, rx) = bounded::<WorkerCmd>(32);
    let (ready_tx, ready_rx) = bounded::<Result<()>>(1);
    thread::Builder::new()
        .name(format!("glance-uia-worker-{shard_idx}"))
        .spawn(move || {
            if let Err(e) = run_worker_loop(rx, ready_tx) {
                tracing::error!(shard = shard_idx, error = %format!("{e:#}"), "UIA worker exited with error");
            }
        })
        .context("Failed to spawn UIA worker thread")?;

    match ready_rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(())) => Ok(tx),
        Ok(Err(e)) => Err(e),
        Err(_) => bail!("Timed out waiting for UIA worker shard {shard_idx} initialization"),
    }
}

fn create_automation() -> Result<IUIAutomation> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let uia: IUIAutomation =
            CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)
                .or_else(|_| CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER))
                .context("Failed to create IUIAutomation COM instance")?;

        if let Ok(uia2) = uia.cast::<IUIAutomation2>() {
            let _ = uia2.SetConnectionTimeout(1000);
            let _ = uia2.SetTransactionTimeout(2000);
        }
        if let Ok(uia6) = uia.cast::<IUIAutomation6>() {
            let _ = uia6.SetConnectionRecoveryBehavior(ConnectionRecoveryBehaviorOptions_Enabled);
            let _ = uia6.SetCoalesceEvents(CoalesceEventsOptions_Enabled);
        }
        Ok(uia)
    }
}

fn build_cache_request(uia: &IUIAutomation, subtree: bool) -> Result<IUIAutomationCacheRequest> {
    unsafe {
        let req = uia
            .CreateCacheRequest()
            .context("IUIAutomation::CreateCacheRequest failed")?;
        let scope = if subtree {
            TreeScope_Subtree
        } else {
            TreeScope(TreeScope_Element.0 | TreeScope_Children.0)
        };
        req.SetTreeScope(scope)
            .with_context(|| format!("CacheRequest::SetTreeScope(subtree={subtree}) failed"))?;
        if let Ok(filter) = uia.ControlViewCondition() {
            let _ = req.SetTreeFilter(&filter);
        }

        let props = [
            UIA_ControlTypePropertyId,
            UIA_NamePropertyId,
            UIA_AutomationIdPropertyId,
            UIA_ClassNamePropertyId,
            UIA_FrameworkIdPropertyId,
            UIA_BoundingRectanglePropertyId,
            UIA_IsEnabledPropertyId,
            UIA_IsOffscreenPropertyId,
            UIA_HasKeyboardFocusPropertyId,
            UIA_IsKeyboardFocusablePropertyId,
            UIA_IsPasswordPropertyId,
            UIA_RuntimeIdPropertyId,
            UIA_ValueValuePropertyId,
            UIA_ValueIsReadOnlyPropertyId,
            UIA_ToggleToggleStatePropertyId,
            UIA_ExpandCollapseExpandCollapseStatePropertyId,
            UIA_SelectionItemIsSelectedPropertyId,
            UIA_WindowIsModalPropertyId,
            UIA_IsInvokePatternAvailablePropertyId,
            UIA_IsValuePatternAvailablePropertyId,
            UIA_IsTogglePatternAvailablePropertyId,
            UIA_IsSelectionItemPatternAvailablePropertyId,
            UIA_IsExpandCollapsePatternAvailablePropertyId,
            UIA_IsScrollPatternAvailablePropertyId,
            UIA_IsScrollItemPatternAvailablePropertyId,
            UIA_ScrollVerticallyScrollablePropertyId,
            UIA_ScrollVerticalScrollPercentPropertyId,
            UIA_IsTextPatternAvailablePropertyId,
            UIA_IsLegacyIAccessiblePatternAvailablePropertyId,
        ];
        for p in props {
            let _ = req.AddProperty(p);
        }
        Ok(req)
    }
}

fn run_worker_loop(rx: Receiver<WorkerCmd>, ready_tx: Sender<Result<()>>) -> Result<()> {
    let init_res = (|| -> Result<(IUIAutomation, IUIAutomationCacheRequest, IUIAutomationCacheRequest)> {
        let uia = create_automation()?;
        let subtree_req = build_cache_request(&uia, true)?;
        let children_req = build_cache_request(&uia, false)?;
        Ok((uia, subtree_req, children_req))
    })();

    let (uia, subtree_req, children_req) = match init_res {
        Ok(tuple) => {
            let _ = ready_tx.send(Ok(()));
            tuple
        }
        Err(e) => {
            let msg = format!("{e:#}");
            let _ = ready_tx.send(Err(anyhow!("{msg}")));
            return Err(e);
        }
    };
    // Cache live COM element handles by (hwnd, runtime_id) from the latest snapshot for instant O(1) actions
    let mut element_cache: FxHashMap<(isize, Vec<i32>), IUIAutomationElement> =
        FxHashMap::default();

    while let Ok(cmd) = rx.recv() {
        match cmd {
            WorkerCmd::Snapshot {
                hwnd,
                max_raw_nodes,
                budget_ms,
                reply,
            } => {
                let res = take_snapshot(
                    &uia,
                    &subtree_req,
                    &children_req,
                    hwnd,
                    max_raw_nodes,
                    budget_ms,
                    &mut element_cache,
                );
                let _ = reply.send(res);
            }
            WorkerCmd::ExecPattern {
                hwnd,
                runtime_id,
                action,
                reply,
            } => {
                let res = exec_pattern_cached(&element_cache, hwnd, &runtime_id, action);
                let _ = reply.send(res);
            }
            WorkerCmd::SetValue {
                hwnd,
                runtime_id,
                value,
                reply,
            } => {
                let res = set_value_cached(&element_cache, hwnd, &runtime_id, &value);
                let _ = reply.send(res);
            }
            WorkerCmd::ReadText {
                hwnd,
                runtime_id,
                reply,
            } => {
                let res = read_text_cached(&element_cache, hwnd, &runtime_id);
                let _ = reply.send(res);
            }
        }
    }
    Ok(())
}

fn take_snapshot(
    uia: &IUIAutomation,
    subtree_req: &IUIAutomationCacheRequest,
    children_req: &IUIAutomationCacheRequest,
    hwnd_val: isize,
    max_raw_nodes: usize,
    budget_ms: u64,
    element_cache: &mut FxHashMap<(isize, Vec<i32>), IUIAutomationElement>,
) -> Result<SnapshotPayload> {
    let start = Instant::now();
    let budget = Duration::from_millis(budget_ms.max(150));
    let hwnd = HWND(hwnd_val as *mut _);

    // Prune previous cached elements for this window before refreshing
    element_cache.retain(|(h, _), _| *h != hwnd_val);

    // Fast path: single cross-process TreeScope_Subtree CacheRequest
    let root_elem = unsafe { uia.ElementFromHandleBuildCache(hwnd, subtree_req) };

    let mut raw_nodes: Vec<RawNode> = Vec::with_capacity(256);
    let mut truncated = false;

    match root_elem {
        Ok(root) => {
            // Walk cached in-process tree iteratively (zero COM IPC per node!)
            let mut stack: Vec<(IUIAutomationElement, Option<usize>)> = vec![(root, None)];
            while let Some((elem, parent_idx)) = stack.pop() {
                if raw_nodes.len() >= max_raw_nodes || start.elapsed() >= budget {
                    truncated = true;
                    break;
                }
                let node = extract_cached_node(&elem, parent_idx);
                let my_idx = raw_nodes.len();
                if !node.runtime_id.is_empty() {
                    element_cache.insert((hwnd_val, node.runtime_id.clone()), elem.clone());
                }
                raw_nodes.push(node);

                if let Ok(children) = unsafe { elem.GetCachedChildren() } {
                    let len = unsafe { children.Length().unwrap_or(0) };
                    for i in (0..len).rev() {
                        if let Ok(child) = unsafe { children.GetElement(i) } {
                            stack.push((child, Some(my_idx)));
                        }
                    }
                }
            }
        }
        Err(_) => {
            // Fallback: breadth-first level-by-level cache walk (resilient on huge Electron/Chromium trees)
            let root = unsafe { uia.ElementFromHandleBuildCache(hwnd, children_req) }
                .context("ElementFromHandleBuildCache failed for window")?;
            let mut queue: VecDeque<(IUIAutomationElement, Option<usize>)> = VecDeque::new();
            queue.push_back((root, None));

            while let Some((elem, parent_idx)) = queue.pop_front() {
                if raw_nodes.len() >= max_raw_nodes || start.elapsed() >= budget {
                    truncated = true;
                    break;
                }
                let node = extract_cached_node(&elem, parent_idx);
                let my_idx = raw_nodes.len();
                if !node.runtime_id.is_empty() {
                    element_cache.insert((hwnd_val, node.runtime_id.clone()), elem.clone());
                }
                raw_nodes.push(node);

                // Fetch children with one cached call per parent
                if let Ok(children) = unsafe { elem.GetCachedChildren() } {
                    let len = unsafe { children.Length().unwrap_or(0) };
                    for i in 0..len {
                        if let Ok(child) = unsafe { children.GetElement(i) } {
                            if let Ok(refreshed) =
                                unsafe { child.BuildUpdatedCache(children_req) }
                            {
                                queue.push_back((refreshed, Some(my_idx)));
                            } else {
                                queue.push_back((child, Some(my_idx)));
                            }
                        }
                    }
                }
            }
        }
    }

    Ok(SnapshotPayload {
        raw_nodes,
        truncated,
        elapsed_ms: start.elapsed().as_millis() as u64,
    })
}

fn extract_cached_node(elem: &IUIAutomationElement, parent: Option<usize>) -> RawNode {
    unsafe {
        let role = elem
            .CachedControlType()
            .map(|ct| ControlRole::from_uia_id(ct.0))
            .unwrap_or(ControlRole::Unknown);

        let name = elem
            .CachedName()
            .map(|b| CompactString::from(bstr_to_string(&b)))
            .unwrap_or_default();
        let automation_id = elem
            .CachedAutomationId()
            .map(|b| CompactString::from(bstr_to_string(&b)))
            .unwrap_or_default();
        let class_name = elem
            .CachedClassName()
            .map(|b| CompactString::from(bstr_to_string(&b)))
            .unwrap_or_default();
        let framework_id = elem
            .CachedFrameworkId()
            .map(|b| CompactString::from(bstr_to_string(&b)))
            .unwrap_or_default();

        let rect = elem
            .CachedBoundingRectangle()
            .map(|r| Rect::from_ltrb(r.left, r.top, r.right, r.bottom))
            .unwrap_or_default();

        let is_enabled = elem.CachedIsEnabled().map(|b| b.as_bool()).unwrap_or(true);
        let is_offscreen = elem
            .CachedIsOffscreen()
            .map(|b| b.as_bool())
            .unwrap_or(false);
        let has_focus = elem
            .CachedHasKeyboardFocus()
            .map(|b| b.as_bool())
            .unwrap_or(false);
        let is_focusable = elem
            .CachedIsKeyboardFocusable()
            .map(|b| b.as_bool())
            .unwrap_or(false);
        let is_password = elem
            .CachedIsPassword()
            .map(|b| b.as_bool())
            .unwrap_or(false);

        let mut state = NodeState::NONE;
        if is_enabled {
            state = state.union(NodeState::ENABLED);
        }
        if is_offscreen {
            state = state.union(NodeState::OFFSCREEN);
        }
        if has_focus {
            state = state.union(NodeState::FOCUSED);
        }
        if is_focusable {
            state = state.union(NodeState::FOCUSABLE);
        }
        if is_password {
            state = state.union(NodeState::PASSWORD);
        }

        let mut patterns = PatternFlags::NONE;
        if cached_bool(elem, UIA_IsInvokePatternAvailablePropertyId) {
            patterns = patterns.union(PatternFlags::INVOKE);
        }
        if cached_bool(elem, UIA_IsValuePatternAvailablePropertyId) {
            patterns = patterns.union(PatternFlags::VALUE);
        }
        if cached_bool(elem, UIA_IsTogglePatternAvailablePropertyId) {
            patterns = patterns.union(PatternFlags::TOGGLE);
        }
        if cached_bool(elem, UIA_IsSelectionItemPatternAvailablePropertyId) {
            patterns = patterns.union(PatternFlags::SELECTION_ITEM);
        }
        if cached_bool(elem, UIA_IsExpandCollapsePatternAvailablePropertyId) {
            patterns = patterns.union(PatternFlags::EXPAND_COLLAPSE);
        }
        if cached_bool(elem, UIA_IsScrollPatternAvailablePropertyId) {
            patterns = patterns.union(PatternFlags::SCROLL);
        }
        if cached_bool(elem, UIA_IsScrollItemPatternAvailablePropertyId) {
            patterns = patterns.union(PatternFlags::SCROLL_ITEM);
        }
        if cached_bool(elem, UIA_IsTextPatternAvailablePropertyId) {
            patterns = patterns.union(PatternFlags::TEXT);
        }
        if cached_bool(elem, UIA_IsLegacyIAccessiblePatternAvailablePropertyId) {
            patterns = patterns.union(PatternFlags::LEGACY_DEFAULT);
        }

        if cached_bool(elem, UIA_WindowIsModalPropertyId) {
            state = state.union(NodeState::MODAL);
        }
        // Only read pattern-specific states when the element actually supports that pattern
        // (avoids Chromium emitting noisy `mixed readonly` on every Pane/Button/Group).
        if patterns.contains(PatternFlags::VALUE) && cached_bool(elem, UIA_ValueIsReadOnlyPropertyId)
        {
            state = state.union(NodeState::READONLY);
        }
        if patterns.contains(PatternFlags::SELECTION_ITEM)
            && cached_bool(elem, UIA_SelectionItemIsSelectedPropertyId)
        {
            state = state.union(NodeState::SELECTED);
        }
        if patterns.contains(PatternFlags::TOGGLE)
            && let Some(ts) = cached_i32(elem, UIA_ToggleToggleStatePropertyId)
        {
            if ts == ToggleState_On.0 {
                state = state.union(NodeState::CHECKED);
            } else if ts == ToggleState_Indeterminate.0 {
                state = state.union(NodeState::INDETERMINATE);
            }
        }
        if patterns.contains(PatternFlags::EXPAND_COLLAPSE)
            && let Some(ec) = cached_i32(elem, UIA_ExpandCollapseExpandCollapseStatePropertyId)
        {
            if ec == ExpandCollapseState_Expanded.0 {
                state = state.union(NodeState::EXPANDED);
            } else if ec == ExpandCollapseState_Collapsed.0 {
                state = state.union(NodeState::COLLAPSED);
            }
        }

        // SECURITY: NEVER read Value when IsPassword is true!
        let value = if is_password {
            None
        } else {
            cached_string(elem, UIA_ValueValuePropertyId)
        };

        let runtime_id = elem
            .GetCachedPropertyValue(UIA_RuntimeIdPropertyId)
            .ok()
            .and_then(|v| variant_to_i32_vec(&v))
            .unwrap_or_default();

        let scroll_v_pct = if patterns.contains(PatternFlags::SCROLL)
            && cached_bool(elem, UIA_ScrollVerticallyScrollablePropertyId)
        {
            cached_f64(elem, UIA_ScrollVerticalScrollPercentPropertyId)
                .filter(|p| *p >= 0.0 && *p <= 100.0)
                .map(|p| p.round() as u8)
        } else {
            None
        };

        RawNode {
            parent,
            runtime_id,
            role,
            name,
            automation_id,
            class_name,
            framework_id,
            value,
            rect,
            patterns,
            state,
            source: NodeSource::Uia,
            scroll_v_pct,
        }
    }
}

unsafe fn cached_bool(
    elem: &IUIAutomationElement,
    prop: windows::Win32::UI::Accessibility::UIA_PROPERTY_ID,
) -> bool {
    unsafe {
        elem.GetCachedPropertyValue(prop)
            .ok()
            .and_then(|v| bool::try_from(&v).ok())
            .unwrap_or(false)
    }
}

unsafe fn cached_i32(
    elem: &IUIAutomationElement,
    prop: windows::Win32::UI::Accessibility::UIA_PROPERTY_ID,
) -> Option<i32> {
    unsafe {
        elem.GetCachedPropertyValue(prop)
            .ok()
            .and_then(|v| i32::try_from(&v).ok())
    }
}

unsafe fn cached_f64(
    elem: &IUIAutomationElement,
    prop: windows::Win32::UI::Accessibility::UIA_PROPERTY_ID,
) -> Option<f64> {
    unsafe {
        elem.GetCachedPropertyValue(prop)
            .ok()
            .and_then(|v| f64::try_from(&v).ok())
    }
}

#[inline]
fn bstr_to_string(b: &BSTR) -> String {
    String::from_utf16_lossy(b)
}

unsafe fn cached_string(
    elem: &IUIAutomationElement,
    prop: windows::Win32::UI::Accessibility::UIA_PROPERTY_ID,
) -> Option<CompactString> {
    unsafe {
        let v = elem.GetCachedPropertyValue(prop).ok()?;
        let b = BSTR::try_from(&v).ok()?;
        let s = bstr_to_string(&b);
        if s.is_empty() {
            None
        } else {
            Some(CompactString::from(s))
        }
    }
}

unsafe fn variant_to_i32_vec(var: &VARIANT) -> Option<Vec<i32>> {
    unsafe {
        let inner = &var.Anonymous.Anonymous;
        let vt = inner.vt.0;
        // VT_ARRAY (0x2000) | VT_I4 (3)
        if (vt & 0x2000) == 0 || (vt & 0x0FFF) != VT_I4.0 {
            return None;
        }
        let psa: *const SAFEARRAY = inner.Anonymous.parray;
        if psa.is_null() {
            return None;
        }
        let lbound = SafeArrayGetLBound(psa, 1).ok()?;
        let ubound = SafeArrayGetUBound(psa, 1).ok()?;
        if ubound < lbound {
            return Some(Vec::new());
        }
        let count = (ubound - lbound + 1) as usize;
        if count > 64 {
            return None;
        }
        let mut data_ptr = std::ptr::null_mut();
        SafeArrayAccessData(psa, &mut data_ptr).ok()?;
        let slice = std::slice::from_raw_parts(data_ptr as *const i32, count);
        let out = slice.to_vec();
        let _ = SafeArrayUnaccessData(psa);
        Some(out)
    }
}

fn exec_pattern_cached(
    cache: &FxHashMap<(isize, Vec<i32>), IUIAutomationElement>,
    hwnd: isize,
    runtime_id: &[i32],
    action: PatternAction,
) -> Result<bool> {
    let Some(elem) = cache.get(&(hwnd, runtime_id.to_vec())) else {
        return Ok(false);
    };
    unsafe {
        match action {
            PatternAction::Invoke => {
                if let Ok(p) = elem.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
                {
                    p.Invoke()?;
                    return Ok(true);
                }
                if let Ok(p) = elem
                    .GetCurrentPatternAs::<IUIAutomationLegacyIAccessiblePattern>(
                        UIA_LegacyIAccessiblePatternId,
                    )
                {
                    p.DoDefaultAction()?;
                    return Ok(true);
                }
                Ok(false)
            }
            PatternAction::Toggle => {
                if let Ok(p) = elem.GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
                {
                    p.Toggle()?;
                    return Ok(true);
                }
                Ok(false)
            }
            PatternAction::Select => {
                if let Ok(p) = elem.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(
                    UIA_SelectionItemPatternId,
                ) {
                    p.Select()?;
                    return Ok(true);
                }
                Ok(false)
            }
            PatternAction::Expand => {
                if let Ok(p) = elem.GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(
                    UIA_ExpandCollapsePatternId,
                ) {
                    p.Expand()?;
                    return Ok(true);
                }
                Ok(false)
            }
            PatternAction::Collapse => {
                if let Ok(p) = elem.GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(
                    UIA_ExpandCollapsePatternId,
                ) {
                    p.Collapse()?;
                    return Ok(true);
                }
                Ok(false)
            }
            PatternAction::Focus => {
                elem.SetFocus()?;
                Ok(true)
            }
            PatternAction::ScrollIntoView => {
                if let Ok(p) =
                    elem.GetCurrentPatternAs::<IUIAutomationScrollItemPattern>(UIA_ScrollItemPatternId)
                {
                    p.ScrollIntoView()?;
                    return Ok(true);
                }
                Ok(false)
            }
            PatternAction::SetVerticalScrollPercent(pct) => {
                if let Ok(p) =
                    elem.GetCurrentPatternAs::<IUIAutomationScrollPattern>(UIA_ScrollPatternId)
                {
                    // -1.0 = UIA_ScrollPatternNoScroll for horizontal axis
                    p.SetScrollPercent(-1.0, pct.clamp(0.0, 100.0))?;
                    return Ok(true);
                }
                Ok(false)
            }
        }
    }
}

fn set_value_cached(
    cache: &FxHashMap<(isize, Vec<i32>), IUIAutomationElement>,
    hwnd: isize,
    runtime_id: &[i32],
    value: &str,
) -> Result<bool> {
    let Some(elem) = cache.get(&(hwnd, runtime_id.to_vec())) else {
        return Ok(false);
    };
    unsafe {
        if let Ok(p) = elem.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) {
            p.SetValue(&BSTR::from(value))?;
            return Ok(true);
        }
        Ok(false)
    }
}

fn read_text_cached(
    cache: &FxHashMap<(isize, Vec<i32>), IUIAutomationElement>,
    hwnd: isize,
    runtime_id: &[i32],
) -> Result<String> {
    let elem = cache
        .get(&(hwnd, runtime_id.to_vec()))
        .ok_or_else(|| anyhow!("Element handle not in active cache; call observe first."))?;
    unsafe {
        if elem.CurrentIsPassword().map(|b| b.as_bool()).unwrap_or(false) {
            bail!("Refused: element is a password field.");
        }
        if let Ok(tp) = elem.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId)
            && let Ok(range) = tp.DocumentRange()
            && let Ok(text) = range.GetText(-1)
        {
            return Ok(bstr_to_string(&text));
        }
        if let Ok(vp) = elem.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
            && let Ok(val) = vp.CurrentValue()
        {
            return Ok(bstr_to_string(&val));
        }
        let name = elem
            .CurrentName()
            .map(|b| bstr_to_string(&b))
            .unwrap_or_default();
        Ok(name)
    }
}

// ---------- UIA Event Monitor Thread (dirty flags only, zero COM calls inside callbacks) ----------

#[implement(IUIAutomationStructureChangedEventHandler)]
struct StructureHandler;

impl IUIAutomationStructureChangedEventHandler_Impl for StructureHandler_Impl {
    fn HandleStructureChangedEvent(
        &self,
        _sender: Ref<'_, IUIAutomationElement>,
        _changetype: StructureChangeType,
        _runtimeid: *const SAFEARRAY,
    ) -> windows::core::Result<()> {
        bump_dirty_epoch();
        Ok(())
    }
}

#[implement(IUIAutomationFocusChangedEventHandler)]
struct FocusHandler;

impl IUIAutomationFocusChangedEventHandler_Impl for FocusHandler_Impl {
    fn HandleFocusChangedEvent(
        &self,
        _sender: Ref<'_, IUIAutomationElement>,
    ) -> windows::core::Result<()> {
        bump_dirty_epoch();
        Ok(())
    }
}

#[implement(IUIAutomationPropertyChangedEventHandler)]
struct PropertyHandler;

impl IUIAutomationPropertyChangedEventHandler_Impl for PropertyHandler_Impl {
    fn HandlePropertyChangedEvent(
        &self,
        _sender: Ref<'_, IUIAutomationElement>,
        _propertyid: windows::Win32::UI::Accessibility::UIA_PROPERTY_ID,
        _newvalue: &VARIANT,
    ) -> windows::core::Result<()> {
        bump_dirty_epoch();
        Ok(())
    }
}

fn start_event_monitor_thread() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        let _ = thread::Builder::new()
            .name("glance-uia-events".into())
            .spawn(|| unsafe {
                let Ok(uia) = create_automation() else {
                    return;
                };
                let Ok(root) = uia.GetRootElement() else {
                    return;
                };
                let s_handler: IUIAutomationStructureChangedEventHandler = StructureHandler.into();
                let f_handler: IUIAutomationFocusChangedEventHandler = FocusHandler.into();
                let p_handler: IUIAutomationPropertyChangedEventHandler = PropertyHandler.into();

                let _ = uia.AddStructureChangedEventHandler(
                    &root,
                    TreeScope_Subtree,
                    None,
                    &s_handler,
                );
                let _ = uia.AddFocusChangedEventHandler(None, &f_handler);
                let props = [
                    UIA_NamePropertyId,
                    UIA_ValueValuePropertyId,
                    UIA_ToggleToggleStatePropertyId,
                    UIA_IsOffscreenPropertyId,
                ];
                let _ = uia.AddPropertyChangedEventHandlerNativeArray(
                    &root,
                    TreeScope_Subtree,
                    None,
                    &p_handler,
                    &props,
                );

                // Keep COM apartment & handlers alive until process exit
                let keep_alive = Arc::new((uia, s_handler, f_handler, p_handler));
                loop {
                    thread::sleep(Duration::from_secs(60));
                    let _ = Arc::strong_count(&keep_alive);
                }
            });
    });
}

// ---------- Per-PID WinEventHook Thread (Zero COM inside callbacks!) ----------

unsafe extern "system" fn win_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    _id_object: i32,
    _id_child: i32,
    _id_event_thread: u32,
    _dwms_event_time: u32,
) {
    // Only track meaningful UI mutations (never cursor/location chatter)
    let meaningful = matches!(
        event,
        EVENT_SYSTEM_FOREGROUND
            | EVENT_SYSTEM_DIALOGSTART
            | EVENT_OBJECT_CREATE
            | EVENT_OBJECT_DESTROY
            | EVENT_OBJECT_SHOW
            | EVENT_OBJECT_HIDE
            | EVENT_OBJECT_NAMECHANGE
            | EVENT_OBJECT_VALUECHANGE
            | EVENT_OBJECT_STATECHANGE
    );
    if !meaningful || hwnd.is_invalid() {
        return;
    }
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    if pid != 0 {
        let now = now_ms();
        let s = pid_slot(pid);
        PID_DIRTY_EPOCH[s].fetch_add(1, Ordering::Release);
        PID_LAST_EVENT_MS[s].store(now, Ordering::Release);
    }
}

fn start_winevent_hook_thread() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        let _ = thread::Builder::new()
            .name("glance-winevent-hook".into())
            .spawn(|| unsafe {
                let flags = WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS;
                let h1 = SetWinEventHook(
                    EVENT_SYSTEM_FOREGROUND,
                    EVENT_SYSTEM_DIALOGSTART,
                    None,
                    Some(win_event_proc),
                    0,
                    0,
                    flags,
                );
                let h2 = SetWinEventHook(
                    EVENT_OBJECT_CREATE,
                    EVENT_OBJECT_VALUECHANGE,
                    None,
                    Some(win_event_proc),
                    0,
                    0,
                    flags,
                );
                if h1.is_invalid() && h2.is_invalid() {
                    return;
                }
                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                if !h1.is_invalid() {
                    let _ = UnhookWinEvent(h1);
                }
                if !h2.is_invalid() {
                    let _ = UnhookWinEvent(h2);
                }
            });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uia_worker_initializes_cleanly() {
        crate::dpi::init_dpi_awareness();
        let handle = UiaWorkerHandle::start().expect("UIA worker should initialize cleanly");
        drop(handle);
    }
}
