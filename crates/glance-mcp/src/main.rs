use anyhow::Result;
use glance_core::arena::ObserveMode;
use glance_core::{BrandConfig, ControlRole, NodeId, Rect};
use glance_win::{
    ActStep, CaptureOptions, DesktopEngine, FillField, ObserveOptions, ObserveScope,
    ObserveSource, PaceMode, StepExpectation, WaitCondition,
};
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolResult, ContentBlock as Content, Implementation, ProgressNotificationParam,
    ServerCapabilities, ServerConfig,
};
use rmcp::schemars::{self, JsonSchema};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::{ErrorData as McpError, ServerHandler, ServiceExt, tool, tool_handler, tool_router};
use serde::Deserialize;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[derive(Debug, Deserialize, JsonSchema)]
struct RegionParam {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ObserveParams {
    /// Window selector: short ID ("w1"), "focused" (default), or title/process substring. Ignored when scope="screen" or "region".
    #[serde(default)]
    window: Option<String>,
    /// Perception source: "auto" (UIA + auto OCR on empty Documents/holes, default), "uia" (fastest on native apps/web forms), "ocr" (pure local Windows OCR for canvas/SPAs/RDP/screen), or "hybrid" (UIA + OCR merged).
    #[serde(default)]
    source: Option<String>,
    /// Perception scope: "window" (single window, default), "screen" (entire visible desktop with popups/taskbar/multi-windows), or "region" (crop rect).
    #[serde(default)]
    scope: Option<String>,
    /// Crop rectangle in physical pixels (used when scope="region").
    #[serde(default)]
    region: Option<RegionParam>,
    /// Detail level for UIA: "interactive" (default, fewest tokens), "full", or "text".
    #[serde(default)]
    mode: Option<String>,
    /// Return only changes since last snapshot when available (default: true).
    #[serde(default)]
    diff: Option<bool>,
    /// Legacy alias for `source`: "auto" | "off" (uia) | "force" (hybrid). Prefer `source`.
    #[serde(default)]
    ocr: Option<String>,
    /// Maximum pruned nodes to return (default: 1500).
    #[serde(default)]
    max_nodes: Option<usize>,
    /// Include physical pixel coordinates on every node (default: false).
    #[serde(default)]
    include_coords: Option<bool>,
    /// Include offscreen / below-the-fold UIA nodes (lets you read full Chromium/Steam/Electron lists of 100+ items in 1 call without scrolling!). Default: false.
    #[serde(default)]
    include_offscreen: Option<bool>,
    /// Optional subtree root element ID (e.g. "e44") to inspect only a specific table/document/section.
    #[serde(default)]
    root_id: Option<String>,
    /// Optional character cap (default: 14000 for normal observe; 60000 when include_offscreen or scroll_collect_pages is used).
    #[serde(default)]
    max_chars: Option<usize>,
    /// For virtualized tables/lists that only materialize rows while scrolling, scroll locally up to N pages (1..15) inside Rust and return all unique items deduplicated in 1 call!
    #[serde(default)]
    scroll_collect_pages: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct FindParams {
    /// Fuzzy search query (accent-insensitive, e.g. "configuracoes" matches "Configurações").
    query: String,
    /// Optional window selector (default: focused).
    #[serde(default)]
    window: Option<String>,
    /// Optional control role filter (e.g. "Button", "Edit", "MenuItem", "TabItem").
    #[serde(default)]
    role: Option<String>,
    /// Restrict to interactive elements (default: false).
    #[serde(default)]
    interactive_only: Option<bool>,
    /// Maximum matches to return (default: 10).
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ExpectParam {
    /// Wait for text/element matching this query to appear after the step.
    #[serde(default)]
    appears: Option<String>,
    /// Wait for an element ID ("e5") or text to disappear after the step.
    #[serde(default)]
    gone: Option<String>,
    /// Assert the targeted element's value contains this substring.
    #[serde(default)]
    value_contains: Option<String>,
    /// Wait for the window title or Document URL to contain this substring.
    #[serde(default)]
    url_or_title_contains: Option<String>,
    /// Assert UI state changed after this step.
    #[serde(default)]
    changed: Option<bool>,
    /// Verification timeout in ms (default: 1500, max: 15000).
    #[serde(default)]
    timeout_ms: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ActStepParam {
    /// Action: click, mouse_click, double_click, right_click, middle_click, hover, drag, invoke, toggle, select, expand, collapse, set_value, type, hotkey, scroll, scroll_to (delta_y=0..100%), scroll_into_view (by id or text query), focus.
    action: String,
    /// Element ID from observe/find (e.g. "e5" or "o2").
    #[serde(default)]
    id: Option<String>,
    /// Optional physical X coordinate (used when no ID is given).
    #[serde(default)]
    x: Option<i32>,
    /// Optional physical Y coordinate (used when no ID is given).
    #[serde(default)]
    y: Option<i32>,
    /// Destination X coordinate for `drag`.
    #[serde(default)]
    to_x: Option<i32>,
    /// Destination Y coordinate for `drag`.
    #[serde(default)]
    to_y: Option<i32>,
    /// Destination element ID for `drag`.
    #[serde(default)]
    to_id: Option<String>,
    /// Text for set_value/type, or chord for hotkey (e.g. "ctrl+s", "enter").
    #[serde(default)]
    text: Option<String>,
    /// Vertical scroll notches (positive=up, negative=down).
    #[serde(default)]
    delta_y: Option<i32>,
    /// Horizontal scroll notches.
    #[serde(default)]
    delta_x: Option<i32>,
    /// Optional post-step expectation; if unmet, batch halts immediately and returns diff.
    #[serde(default)]
    expect: Option<ExpectParam>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ActParams {
    /// Target window selector (default: focused). Pass "screen" to act on IDs from observe(scope="screen").
    #[serde(default)]
    window: Option<String>,
    /// Ordered list of 1..N steps executed sequentially with optional per-step verification (`expect`).
    steps: Vec<ActStepParam>,
    /// Execution cadence: "instant" (fast UIA patterns/batched input, default) or "natural" (curved mouse glide + human typing cadence so React/JS masks & autocomplete fire cleanly).
    #[serde(default)]
    pace: Option<String>,
    /// Return resulting UI diff after event-driven settle (default: true).
    #[serde(default)]
    return_diff: Option<bool>,
    /// Dispatch asynchronously in background and return a `job_id` immediately for parallel multi-window workflows (collect via wait(condition="job", job_id=...)). Default: false.
    #[serde(default)]
    async_job: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct FillFieldParam {
    /// Visible label or placeholder of the field (matched fuzzily, accent-insensitive).
    label: String,
    /// Value to enter (or "true"/"false" for checkboxes).
    value: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct FillFormParams {
    /// Target window selector (default: focused).
    #[serde(default)]
    window: Option<String>,
    /// List of {label, value} pairs to fill and verify field-by-field.
    fields: Vec<FillFieldParam>,
    /// Optional submit button label to click after filling (e.g. "Submit", "Enviar").
    #[serde(default)]
    submit: Option<String>,
    /// Cadence: "instant" (default) or "natural" (triggers JS masks/autocomplete reliably).
    #[serde(default)]
    pace: Option<String>,
    /// Run asynchronously and return `job_id` immediately (default: false).
    #[serde(default)]
    async_job: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct NavigateParams {
    /// Target URL to open (e.g. "https://example.com").
    url: String,
    /// Target browser window selector (default: focused).
    #[serde(default)]
    window: Option<String>,
    /// Open in a new tab via Ctrl+T instead of current tab via Ctrl+L (default: false).
    #[serde(default)]
    new_tab: Option<bool>,
    /// Optional text to wait for on the loaded page before returning.
    #[serde(default)]
    wait_text: Option<String>,
    /// Navigation settle timeout in ms (default: 8000).
    #[serde(default)]
    timeout_ms: Option<u64>,
    /// Typing cadence: "instant" (default) or "natural".
    #[serde(default)]
    pace: Option<String>,
    /// Run asynchronously and return `job_id` immediately (default: false).
    #[serde(default)]
    async_job: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ReadParams {
    /// Element ID (e.g. "e5").
    id: String,
    /// Optional window selector (default: focused).
    #[serde(default)]
    window: Option<String>,
    /// Character offset (default: 0).
    #[serde(default)]
    offset: Option<usize>,
    /// Maximum characters to return (default: 4000).
    #[serde(default)]
    max_chars: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct WaitParams {
    /// Condition: "appears", "gone", "changed", or "job" (collects async job_id result).
    condition: String,
    /// Window selector (default: focused).
    #[serde(default)]
    window: Option<String>,
    /// Fuzzy query for "appears".
    #[serde(default)]
    query: Option<String>,
    /// Optional role filter for "appears".
    #[serde(default)]
    role: Option<String>,
    /// Element ID for "gone".
    #[serde(default)]
    id: Option<String>,
    /// Async job ID ("j1", "j2"...) for condition="job".
    #[serde(default)]
    job_id: Option<String>,
    /// Timeout in milliseconds (default: 5000, max: 30000).
    #[serde(default)]
    timeout_ms: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct CaptureParams {
    /// Window selector (default: focused).
    #[serde(default)]
    window: Option<String>,
    /// Optional crop region in physical desktop pixels.
    #[serde(default)]
    region: Option<RegionParam>,
    /// Overlay Set-of-Marks element ID tags on the image (default: true).
    #[serde(default)]
    marks: Option<bool>,
    /// Maximum longest side in pixels (default: 1280).
    #[serde(default)]
    max_dim: Option<u32>,
}

#[derive(Clone)]
struct DesktopMcpServer {
    engine: Arc<DesktopEngine>,
    tool_router: ToolRouter<Self>,
}

impl DesktopMcpServer {
    fn new(engine: Arc<DesktopEngine>) -> Self {
        Self {
            engine,
            tool_router: Self::tool_router(),
        }
    }

    async fn run_guarded<T, F>(&self, f: F) -> Result<T, McpError>
    where
        T: Send + 'static,
        F: FnOnce(&DesktopEngine) -> Result<T> + Send + 'static,
    {
        let eng = Arc::clone(&self.engine);
        let join = tokio::task::spawn_blocking(move || {
            catch_unwind(AssertUnwindSafe(|| f(&eng)))
        })
        .await
        .map_err(|e| McpError::internal_error(format!("worker join error: {e}"), None))?;

        match join {
            Ok(Ok(val)) => Ok(val),
            Ok(Err(err)) => Err(McpError::invalid_params(err.to_string(), None)),
            Err(_) => Err(McpError::internal_error(
                "Internal panic caught inside tool handler; server remains healthy.",
                None,
            )),
        }
    }
}

fn parse_pace(s: Option<&str>) -> PaceMode {
    match s.map(str::trim).unwrap_or("instant").to_ascii_lowercase().as_str() {
        "natural" | "human" => PaceMode::Natural,
        _ => PaceMode::Instant,
    }
}

fn format_act_result(res: &glance_win::ActResult) -> String {
    let mut text = String::new();
    if let Some(ref warn) = res.warning {
        text.push_str(warn);
        text.push('\n');
    }
    text.push_str(&format!(
        "# steps={}/{} aborted={} elapsed={}ms",
        res.steps_executed, res.total_steps, res.aborted_by_human, res.elapsed_ms
    ));
    if let Some(fs) = res.failed_step {
        text.push_str(&format!(" failed_step={fs}"));
    }
    text.push('\n');
    if let Some(ref reason) = res.failure_reason {
        text.push_str(&format!("EXPECTATION_FAILED: {reason}\n"));
    }
    if let Some(ref new_win) = res.new_window_snapshot {
        text.push_str(new_win);
        if !new_win.ends_with('\n') {
            text.push('\n');
        }
    }
    text.push_str(&res.diff_text);
    text
}

fn format_fill_form_result(res: &glance_win::FillFormResult) -> String {
    let mut out = format!(
        "# fill_form fields={} submitted={} aborted={} elapsed={}ms\n",
        res.fields.len(),
        res.submitted,
        res.aborted_by_human,
        res.elapsed_ms
    );
    for f in &res.fields {
        let mark = if f.verified { "OK" } else { "WARN" };
        let id_str = f
            .matched_id
            .map(|id| id.to_string())
            .unwrap_or_else(|| "-".into());
        out.push_str(&format!(
            "  [{mark}] \"{}\" -> [{}] \"{}\" ({})\n",
            f.label, id_str, f.matched_name, f.detail
        ));
    }
    out.push_str(&res.diff_text);
    out
}

fn make_progress_sender(
    ctx: &RequestContext<RoleServer>,
) -> Box<dyn FnMut(usize, usize, &str) + Send> {
    let Some(token) = ctx.meta.get_progress_token() else {
        return Box::new(|_, _, _| {});
    };
    let peer = ctx.peer.clone();
    let handle = tokio::runtime::Handle::current();
    Box::new(move |done: usize, total: usize, msg: &str| {
        let mut param = ProgressNotificationParam::new(token.clone(), done as f64);
        param.total = Some(total as f64);
        param.message = Some(msg.to_string());
        let peer_c = peer.clone();
        handle.spawn(async move {
            let _ = peer_c.notify_progress(param).await;
        });
    })
}

#[tool_router]
impl DesktopMcpServer {
    #[tool(description = "List visible Windows desktop windows with short IDs (w1..), focus, elevation, and policy status.")]
    async fn windows(&self) -> Result<CallToolResult, McpError> {
        let text = self
            .run_guarded(|eng| Ok(eng.list_windows_formatted().1))
            .await?;
        Ok(CallToolResult::success(vec![Content::text(text)]))
    }

    #[tool(description = "Inspect desktop UI as compact structured text (no screenshots). Guide: source='uia' for native apps/web forms; source='ocr' for empty browser Documents, SPAs, canvas, RDP, or games; source='hybrid' for both; source='auto' (default). Use scope='screen' for whole-monitor view, include_offscreen=true to read full Chromium/Steam lists in 1 call, root_id='e44' to focus on one container, or scroll_collect_pages=5 for virtualized tables.")]
    async fn observe(
        &self,
        Parameters(p): Parameters<ObserveParams>,
    ) -> Result<CallToolResult, McpError> {
        let mode = match p.mode.as_deref().unwrap_or("interactive") {
            "full" => ObserveMode::Full,
            "text" => ObserveMode::Text,
            _ => ObserveMode::Interactive,
        };
        let source = ObserveSource::from_source_or_legacy(p.source.as_deref(), p.ocr.as_deref());
        let scope = ObserveScope::parse(p.scope.as_deref());
        let root_id = match p.root_id.as_deref() {
            Some(s) if !s.trim().is_empty() => Some(NodeId::parse(s).ok_or_else(|| {
                McpError::invalid_params(format!("Invalid root_id '{s}' (expected e.g. 'e44')"), None)
            })?),
            _ => None,
        };
        let include_offscreen = p.include_offscreen.unwrap_or(false);
        let default_max_chars = if include_offscreen || p.scroll_collect_pages.is_some() {
            60_000
        } else {
            14_000
        };
        let opts = ObserveOptions {
            window: p.window,
            source,
            scope,
            region: p.region.map(|r| Rect::new(r.x, r.y, r.w, r.h)),
            mode,
            diff: p.diff.unwrap_or(true),
            max_nodes: p.max_nodes.unwrap_or(if include_offscreen { 3_000 } else { 1_500 }),
            include_coords: p.include_coords.unwrap_or(false),
            include_offscreen,
            root_id,
            max_chars: Some(p.max_chars.unwrap_or(default_max_chars).clamp(1_000, 200_000)),
            scroll_collect_pages: p.scroll_collect_pages,
        };
        let res = self.run_guarded(move |eng| eng.observe(&opts)).await?;
        let mut header = format!(
            "# elapsed={}ms source={} scope={} coverage={:.2} nodes={} ocr={} ~tokens={} cache={}",
            res.elapsed_ms,
            res.source_used.as_str(),
            res.scope_used.as_str(),
            res.coverage_ratio,
            res.node_count,
            res.ocr_nodes_added,
            res.estimated_tokens,
            res.cache_hit
        );
        if let Some(ref hint) = res.hint {
            header.push_str(&format!(" hint=\"{hint}\""));
        }
        header.push('\n');
        header.push_str(&res.text);
        Ok(CallToolResult::success(vec![Content::text(header)]))
    }

    #[tool(description = "Accent-insensitive fuzzy search in a window's cached UI tree; returns top matching IDs without dumping the screen.")]
    async fn find(
        &self,
        Parameters(p): Parameters<FindParams>,
    ) -> Result<CallToolResult, McpError> {
        let role = p.role.as_deref().and_then(ControlRole::from_name_ci);
        let limit = p.limit.unwrap_or(10);
        let interactive_only = p.interactive_only.unwrap_or(false);
        let window = p.window;
        let query = p.query;

        let out = self
            .run_guarded(move |eng| {
                let (win, hits) =
                    eng.find(window.as_deref(), &query, role, interactive_only, limit)?;
                let mut s = format!("# find win={} hits={}\n", win.id, hits.len());
                for h in hits {
                    s.push_str(&format!(
                        "[{}] {} \"{}\" score={} @({},{},{},{})\n",
                        h.id,
                        h.role.as_str(),
                        h.name,
                        h.score,
                        h.rect.x,
                        h.rect.y,
                        h.rect.w,
                        h.rect.h
                    ));
                }
                Ok(s)
            })
            .await?;
        Ok(CallToolResult::success(vec![Content::text(out)]))
    }

    #[tool(description = "Execute 1..N UI actions with optional per-step verification (`expect`), `pace` ('instant'|'natural'), progress notifications, and `async_job=true` for parallel multi-window execution.")]
    async fn act(
        &self,
        Parameters(p): Parameters<ActParams>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let steps: Vec<ActStep> = p
            .steps
            .into_iter()
            .map(|s| ActStep {
                action: s.action,
                id: s.id,
                x: s.x,
                y: s.y,
                to_x: s.to_x,
                to_y: s.to_y,
                to_id: s.to_id,
                text: s.text,
                delta_y: s.delta_y,
                delta_x: s.delta_x,
                expect: s.expect.map(|e| StepExpectation {
                    appears: e.appears,
                    gone: e.gone,
                    value_contains: e.value_contains,
                    url_or_title_contains: e.url_or_title_contains,
                    changed: e.changed,
                    timeout_ms: e.timeout_ms,
                }),
            })
            .collect();
        let window = p.window;
        let pace = parse_pace(p.pace.as_deref());
        let return_diff = p.return_diff.unwrap_or(true);

        if p.async_job.unwrap_or(false) {
            let jid = self.engine.spawn_async_job(move |eng| {
                let res =
                    eng.act_with_options(window.as_deref(), &steps, pace, return_diff, |_, _, _| {})?;
                Ok(format_act_result(&res))
            });
            return Ok(CallToolResult::success(vec![Content::text(format!(
                "# dispatched job_id={jid}\nCall wait(condition='job', job_id='{jid}') to collect result."
            ))]));
        }

        let mut progress_cb = make_progress_sender(&ctx);
        let res = self
            .run_guarded(move |eng| {
                eng.act_with_options(window.as_deref(), &steps, pace, return_diff, |i, t, m| {
                    progress_cb(i, t, m);
                })
            })
            .await?;

        Ok(CallToolResult::success(vec![Content::text(
            format_act_result(&res),
        )]))
    }

    #[tool(description = "High-level form filler: fuzzily matches each {label, value} to form controls, fills with 'instant' or 'natural' cadence (triggers JS masks/onChange), verifies every field, and optionally clicks submit.")]
    async fn fill_form(
        &self,
        Parameters(p): Parameters<FillFormParams>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let fields: Vec<FillField> = p
            .fields
            .into_iter()
            .map(|f| FillField {
                label: f.label,
                value: f.value,
            })
            .collect();
        let window = p.window;
        let submit = p.submit;
        let pace = parse_pace(p.pace.as_deref());

        if p.async_job.unwrap_or(false) {
            let jid = self.engine.spawn_async_job(move |eng| {
                let res = eng.fill_form(
                    window.as_deref(),
                    &fields,
                    submit.as_deref(),
                    pace,
                    |_, _, _| {},
                )?;
                Ok(format_fill_form_result(&res))
            });
            return Ok(CallToolResult::success(vec![Content::text(format!(
                "# dispatched job_id={jid}\nCall wait(condition='job', job_id='{jid}') to collect form verification."
            ))]));
        }

        let mut progress_cb = make_progress_sender(&ctx);
        let res = self
            .run_guarded(move |eng| {
                eng.fill_form(
                    window.as_deref(),
                    &fields,
                    submit.as_deref(),
                    pace,
                    |i, t, m| progress_cb(i, t, m),
                )
            })
            .await?;
        Ok(CallToolResult::success(vec![Content::text(
            format_fill_form_result(&res),
        )]))
    }

    #[tool(description = "High-level browser navigation: focuses window, opens URL (current or new tab), waits until the page title/URL changes and settles, and returns the fresh structured snapshot.")]
    async fn navigate(
        &self,
        Parameters(p): Parameters<NavigateParams>,
    ) -> Result<CallToolResult, McpError> {
        let url = p.url;
        let window = p.window;
        let new_tab = p.new_tab.unwrap_or(false);
        let wait_text = p.wait_text;
        let timeout_ms = p.timeout_ms.unwrap_or(8_000);
        let pace = parse_pace(p.pace.as_deref());

        let format_nav = |res: glance_win::NavigateResult| {
            format!(
                "# navigate win={} settled={} elapsed={}ms title=\"{}\" url={}\n{}",
                res.window.id,
                res.settled,
                res.elapsed_ms,
                res.final_title,
                res.final_url.as_deref().unwrap_or("-"),
                res.snapshot_text
            )
        };

        if p.async_job.unwrap_or(false) {
            let jid = self.engine.spawn_async_job(move |eng| {
                let res = eng.navigate(
                    window.as_deref(),
                    &url,
                    new_tab,
                    wait_text.as_deref(),
                    timeout_ms,
                    pace,
                )?;
                Ok(format_nav(res))
            });
            return Ok(CallToolResult::success(vec![Content::text(format!(
                "# dispatched job_id={jid}\nCall wait(condition='job', job_id='{jid}') to collect loaded page."
            ))]));
        }

        let res = self
            .run_guarded(move |eng| {
                eng.navigate(
                    window.as_deref(),
                    &url,
                    new_tab,
                    wait_text.as_deref(),
                    timeout_ms,
                    pace,
                )
            })
            .await?;
        Ok(CallToolResult::success(vec![Content::text(format_nav(res))]))
    }

    #[tool(description = "Read full or sliced text content from a cached element ID (refuses password fields).")]
    async fn read(
        &self,
        Parameters(p): Parameters<ReadParams>,
    ) -> Result<CallToolResult, McpError> {
        let text = self
            .run_guarded(move |eng| {
                eng.read_element(
                    p.window.as_deref(),
                    &p.id,
                    p.offset.unwrap_or(0),
                    p.max_chars.unwrap_or(4_000),
                )
            })
            .await?;
        Ok(CallToolResult::success(vec![Content::text(text)]))
    }

    #[tool(description = "Event-driven wait for a condition: 'appears' (with query), 'gone' (with id), 'changed', or 'job' (collects an async_job result via job_id).")]
    async fn wait(
        &self,
        Parameters(p): Parameters<WaitParams>,
    ) -> Result<CallToolResult, McpError> {
        let cond = match p.condition.trim().to_ascii_lowercase().as_str() {
            "changed" => WaitCondition::Changed,
            "appears" => {
                let q = p.query.unwrap_or_default();
                let role = p.role.as_deref().and_then(ControlRole::from_name_ci);
                WaitCondition::Appears { query: q, role }
            }
            "gone" => {
                let id_s = p.id.unwrap_or_default();
                let id = NodeId::parse(&id_s).ok_or_else(|| {
                    McpError::invalid_params("wait(gone) requires valid 'id' (e.g. 'e5')", None)
                })?;
                WaitCondition::Gone { id }
            }
            "job" => {
                let jid = p.job_id.ok_or_else(|| {
                    McpError::invalid_params("wait(job) requires 'job_id' (e.g. 'j1')", None)
                })?;
                WaitCondition::Job { job_id: jid }
            }
            other => {
                return Err(McpError::invalid_params(
                    format!("Unknown wait condition '{other}' (expected appears|gone|changed|job)"),
                    None,
                ));
            }
        };
        let timeout_ms = p.timeout_ms.unwrap_or(5_000);
        let window = p.window;
        let (matched, msg) = self
            .run_guarded(move |eng| eng.wait_for(window.as_deref(), cond, timeout_ms))
            .await?;
        Ok(CallToolResult::success(vec![Content::text(format!(
            "matched={matched}\n{msg}"
        ))]))
    }

    #[tool(description = "Last-resort visual fallback: capture cropped JPEG screenshot of a window or region with optional Set-of-Marks ID overlays.")]
    async fn capture(
        &self,
        Parameters(p): Parameters<CaptureParams>,
    ) -> Result<CallToolResult, McpError> {
        let opts = CaptureOptions {
            window: p.window,
            region: p.region.map(|r| Rect::new(r.x, r.y, r.w, r.h)),
            marks: p.marks.unwrap_or(true),
            max_dim: p.max_dim.unwrap_or(1280),
        };
        let res = self.run_guarded(move |eng| eng.capture(&opts)).await?;
        let mut contents = vec![Content::text(res.note)];
        if let Some(b64) = res.jpeg_base64 {
            contents.push(Content::image(b64, "image/jpeg"));
        }
        Ok(CallToolResult::success(contents))
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for DesktopMcpServer {
    fn get_info(&self) -> ServerConfig {
        let brand = self.engine.brand();
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(
                Implementation::new(brand.mcp_server_name(), env!("CARGO_PKG_VERSION"))
                    .with_title(brand.display_name.clone()),
            )
            .with_instructions(format!(
                "{}: fast Windows desktop control via parallel UIA + selective local OCR. \
                 Use observe(source='auto'|'uia'|'ocr'|'hybrid', scope='window'|'screen'|'region'), \
                 find, fill_form, navigate, and act(pace='instant'|'natural', expect=..., async_job=...). \
                 Use capture only as a visual last resort.",
                brand.display_name
            ))
    }
}

fn init_file_logging(brand: &BrandConfig) -> Option<tracing_appender::non_blocking::WorkerGuard> {
    use tracing_appender::rolling::{RollingFileAppender, Rotation};

    let candidates = [
        brand.logs_dir(),
        std::env::temp_dir().join(&brand.slug).join("logs"),
    ];
    for dir in candidates {
        if std::fs::create_dir_all(&dir).is_ok()
            && let Ok(appender) = RollingFileAppender::builder()
                .rotation(Rotation::DAILY)
                .filename_prefix(&brand.slug)
                .filename_suffix("log")
                .build(&dir)
        {
            let (non_blocking, guard) = tracing_appender::non_blocking(appender);
            let _ = tracing_subscriber::fmt()
                .with_writer(non_blocking)
                .with_ansi(false)
                .with_env_filter(
                    tracing_subscriber::EnvFilter::try_from_default_env()
                        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
                )
                .try_init();
            return Some(guard);
        }
    }
    None
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let brand = BrandConfig::from_env();
    let _log_guard = init_file_logging(&brand);
    tracing::info!(
        app = %brand.display_name,
        slug = %brand.slug,
        version = env!("CARGO_PKG_VERSION"),
        "Starting MCP desktop server (multi-lane parallel pool)"
    );

    let engine = Arc::new(DesktopEngine::new(brand)?);
    let server = DesktopMcpServer::new(engine);

    let running = server.serve(rmcp::transport::stdio()).await?;
    running.waiting().await?;
    Ok(())
}
