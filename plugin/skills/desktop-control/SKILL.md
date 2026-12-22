---
name: desktop-control
description: Control and inspect Windows desktop applications via parallel UI Automation trees, selective local Windows OCR (window or full-screen), natural verified workflows (`fill_form`, `navigate`, `expect`, `pace`), and on-demand visual capture.
---

# Desktop Control Workflow (Structured-First, Low-Token, Parallel)

Use the `glance-desktop` MCP tools (`windows`, `observe`, `find`, `act`, `fill_form`, `navigate`, `read`, `wait`, `capture`) to perceive and control Windows applications without sending unnecessary screenshots.

## 1. Choosing the Right Perception Mode (`observe`)

| Situation | Recommended parameters |
| :--- | :--- |
| Native Windows apps, Explorer, Settings, standard web forms | `source="uia"` or `source="auto"` (default) |
| Heavy SPAs / PWAs with empty `Document` (e.g. WhatsApp Web), canvas, RDP, games | `source="ocr"` or `source="hybrid"` |
| "What is happening on my screen right now?" (popups, taskbar, multiple windows) | `scope="screen"` (returns full-screen OCR `o*` IDs + visible windows list) |
| Focused inspection of a small visual box | `scope="region", region={x,y,w,h}` |

- Always check `coverage` and `hint` in the `#` header of `observe`: if UIA coverage is low or a `Document` is empty, the server explicitly tells you to switch to `source="ocr"` or `source="hybrid"`.
- Keep `diff=true` on repeat calls to receive minimal deltas (~10–150 tokens).
- **Avoid manual scroll loops:**
  - On Chromium/Electron/Steam pages with long lists, pass `include_offscreen=true` (and optional `root_id="e44"`) to read all items in **1 single call** without scrolling!
  - On virtualized tables that only materialize rows while scrolling (e.g., Steam Properties DLC table), pass `scroll_collect_pages=5` (with `root_id="e44"`) so Rust collects and deduplicates every row locally in **1 single call**.
  - To jump to a specific section on a long page without overshoot, use `act` with `action="scroll_into_view", text="Conteúdo adicional"` or `action="scroll_to", delta_y=40` (uses UIA `ScrollPattern` / `scroll=XX%`).
- **Auto-detected dialogs:** When `act` opens a new window/dialog (e.g., clicking "Propriedades..."), the response already includes `# new_window=[w8] ...` with its UI tree — no need to call `windows` + `observe` separately.
- Window-scoped OCR uses `PrintWindow`, so even occluded background windows are read cleanly.

## 2. Natural, Verified Flows (`fill_form`, `navigate`, `expect`, `pace`)

- **Web navigation:** use `navigate(window=..., url=..., new_tab=true, wait_text=...)` so the server handles focusing, typing the URL, and waiting until the page title/URL actually settles.
- **Forms:** use `fill_form(window=..., fields=[{label, value}, ...], submit=..., pace="natural")` to match fields fuzzily, trigger JS/React `onChange` and input masks cleanly, and verify each field's resulting value.
- **Verified multi-step actions (`act`):** attach `expect` (`appears`, `gone`, `value_contains`, `url_or_title_contains`, `changed`) to critical steps so a batch **fails fast** if an intermediate step doesn't produce the expected state instead of blindly clicking the wrong screen.
- **Cadence (`pace`):** use `pace="instant"` (default) for fast native UIA Patterns and `pace="natural"` when interacting with React inputs, masked fields (CPF/phone/dates), hover menus, or live autocomplete.
- **Mouse verbs:** `click` (UIA Invoke first, mouse fallback), `mouse_click`, `double_click`, `right_click`, `middle_click`, `hover`, `drag` (`to_id` or `to_x`/`to_y`), and `scroll`.
- To click elements returned by `observe(scope="screen")`, pass `window="screen"` to `act(window="screen", steps=[{action:"mouse_click", id:"o5"}])` (hard-denylist coordinates are still enforced automatically).

## 3. Parallel Multi-Window Execution

- Perception (`observe`/`find`) and UIA Pattern actions (`invoke`, `set_value`, `toggle`, `select`) run **in parallel across different windows** via the sharded MTA worker pool.
- Pass `async_job=true` to `act`, `fill_form`, or `navigate` to dispatch a background job (`job_id="j1"`) while observing or acting on another window, then collect the result with `wait(condition="job", job_id="j1")`.

## 4. Safety & Visual Fallback

- Reserve `capture` strictly for tasks requiring true visual judgment (charts, images, icons without text) — never call `capture` in a loop.
- If `act` reports `aborted=true` (real human mouse/keyboard input detected), stop immediately and hand control back to the user.
- For elevated (Administrator) apps, never ask the user for passwords in chat — instruct them to run `glance-cli unlock --ttl 900` in their own terminal.
