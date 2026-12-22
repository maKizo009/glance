use anyhow::{Result, bail};
use clap::{Parser, Subcommand};
use glance_core::arena::ObserveMode;
use glance_core::{AdminPolicyStore, BrandConfig, ControlRole};
use glance_win::{
    ActStep, DesktopEngine, ObserveOptions, ObserveScope, ObserveSource, is_self_elevated,
};
use std::io::{self, Write};
use windows::Win32::System::Console::{
    CONSOLE_MODE, ENABLE_ECHO_INPUT, GetConsoleMode, GetStdHandle, STD_INPUT_HANDLE, SetConsoleMode,
};

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[derive(Parser)]
#[command(name = "glance-cli", about = "Diagnostics, benchmarks, and admin policy CLI")]
struct Cli {
    #[command(subcommand)]
    cmd: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Show active brand configuration (controlled via DESKTOP_AGENT_APP_NAME).
    Brand,
    /// List visible top-level windows.
    Windows,
    /// Dump structured pruned UIA (+ optional OCR) representation of a window or full screen.
    Dump {
        #[arg(long)]
        window: Option<String>,
        #[arg(long, default_value = "auto")]
        source: String,
        #[arg(long, default_value = "window")]
        scope: String,
        #[arg(long, default_value = "interactive")]
        mode: String,
        #[arg(long)]
        coords: bool,
        #[arg(long, default_value_t = 1500)]
        max_nodes: usize,
    },
    /// Benchmark cold snapshot, warm cache hit, and token savings vs screenshot baseline.
    Bench {
        #[arg(long)]
        window: Option<String>,
        #[arg(long, default_value_t = 5)]
        runs: usize,
    },
    /// Fuzzy-search elements in a window.
    Find {
        query: String,
        #[arg(long)]
        window: Option<String>,
        #[arg(long)]
        role: Option<String>,
        #[arg(long, default_value_t = 10)]
        limit: usize,
    },
    /// Execute a single action on a window.
    Act {
        #[arg(long)]
        window: Option<String>,
        #[arg(long)]
        action: String,
        #[arg(long)]
        id: Option<String>,
        #[arg(long)]
        text: Option<String>,
    },
    /// Manage policy for interacting with elevated (Administrator) apps.
    AdminPolicy {
        #[command(subcommand)]
        sub: AdminPolicyCmd,
    },
    /// Unlock password-protected admin window access for a limited TTL (interactive masked prompt).
    Unlock {
        /// Unlock duration in seconds (default: 900 = 15 min, max: 86400).
        #[arg(long, default_value_t = 900)]
        ttl: u64,
    },
    /// Immediately revoke any active admin unlock session.
    Lock,
}

#[derive(Subcommand)]
enum AdminPolicyCmd {
    /// Show current policy and process elevation status.
    Show,
    /// Set policy mode: deny | password | allow-no-password.
    Set {
        /// Mode: deny, password, allow-no-password.
        mode: String,
        /// Required flag when enabling allow-no-password to explicitly acknowledge security risks.
        #[arg(long)]
        i_understand_the_risks: bool,
    },
}

fn read_password_masked(prompt: &str) -> Result<String> {
    print!("{prompt}");
    io::stdout().flush()?;
    let mut input = String::new();
    unsafe {
        if let Ok(handle) = GetStdHandle(STD_INPUT_HANDLE) {
            let mut mode = CONSOLE_MODE(0);
            if GetConsoleMode(handle, &mut mode).is_ok() {
                let masked = CONSOLE_MODE(mode.0 & !ENABLE_ECHO_INPUT.0);
                let _ = SetConsoleMode(handle, masked);
                let res = io::stdin().read_line(&mut input);
                let _ = SetConsoleMode(handle, mode);
                println!();
                res?;
                return Ok(input.trim_end_matches(&['\r', '\n'][..]).to_string());
            }
        }
    }
    io::stdin().read_line(&mut input)?;
    Ok(input.trim_end_matches(&['\r', '\n'][..]).to_string())
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let brand = BrandConfig::from_env();

    match cli.cmd {
        Command::Brand => {
            println!("Display Name : {}", brand.display_name);
            println!("Slug         : {}", brand.slug);
            println!("MCP Server   : {}", brand.mcp_server_name());
            println!("Data Dir     : {}", brand.data_dir().display());
            println!("Logs Dir     : {}", brand.logs_dir().display());
            println!("Policy File  : {}", brand.admin_policy_path().display());
            println!("Self Elevated: {}", is_self_elevated());
        }
        Command::AdminPolicy { sub } => {
            let store = AdminPolicyStore::new(brand.clone());
            match sub {
                AdminPolicyCmd::Show => {
                    let p = store.load_policy();
                    println!("{}", store.summary_line(is_self_elevated()));
                    println!("policy_file={}", brand.admin_policy_path().display());
                    println!("mode={:?}", p.mode);
                }
                AdminPolicyCmd::Set {
                    mode,
                    i_understand_the_risks,
                } => match mode.as_str() {
                    "deny" => {
                        store.set_deny()?;
                        println!("Admin policy set to 'deny' (default safe mode).");
                    }
                    "password" => {
                        let p1 = read_password_masked("New admin-access password (min 6 chars): ")?;
                        let p2 = read_password_masked("Confirm password: ")?;
                        if p1 != p2 {
                            bail!("Passwords do not match.");
                        }
                        store.set_password_mode(&p1)?;
                        println!(
                            "Admin policy set to 'password' (PBKDF2-HMAC-SHA256 hash stored locally).\n\
                             Run `glance-cli unlock --ttl 900` whenever you want to authorize a timed session.\n\
                             Note: Windows UIPI also requires starting the MCP server with Administrator elevation (UAC) to control elevated apps."
                        );
                    }
                    "allow-no-password" => {
                        if !i_understand_the_risks {
                            bail!(
                                "RISK WARNING: Enabling passwordless control over Administrator windows means any \
                                 prompt injection or mistaken click can execute with full system privileges.\n\
                                 Re-run with `--i-understand-the-risks` to confirm."
                            );
                        }
                        store.set_allow_no_password()?;
                        println!(
                            "[SECURITY WARNING] Admin policy set to 'allow_no_password'.\n\
                             Every elevated action will emit a visible risk warning and be recorded in audit.jsonl.\n\
                             Hard denylist (Antigravity, UAC/consent.exe, Credential UI, Lock Screen) remains permanently enforced."
                        );
                    }
                    other => bail!("Invalid mode '{other}'. Expected: deny | password | allow-no-password"),
                },
            }
        }
        Command::Unlock { ttl } => {
            let store = AdminPolicyStore::new(brand);
            let pwd = read_password_masked("Admin-access password: ")?;
            let until = store.unlock_with_password(&pwd, ttl)?;
            println!(
                "Unlocked elevated-window access for {ttl}s (until unix={until}).\n\
                 Run `glance-cli lock` to revoke early."
            );
        }
        Command::Lock => {
            let store = AdminPolicyStore::new(brand);
            store.lock()?;
            println!("Admin unlock session locked/revoked.");
        }
        Command::Windows => {
            let eng = DesktopEngine::new(brand)?;
            let (_, text) = eng.list_windows_formatted();
            print!("{text}");
        }
        Command::Dump {
            window,
            source,
            scope,
            mode,
            coords,
            max_nodes,
        } => {
            let eng = DesktopEngine::new(brand)?;
            let opts = ObserveOptions {
                window,
                source: ObserveSource::from_source_or_legacy(Some(&source), None),
                scope: ObserveScope::parse(Some(&scope)),
                region: None,
                mode: match mode.as_str() {
                    "full" => ObserveMode::Full,
                    "text" => ObserveMode::Text,
                    _ => ObserveMode::Interactive,
                },
                diff: false,
                max_nodes,
                include_coords: coords,
                include_offscreen: false,
                root_id: None,
                max_chars: None,
                scroll_collect_pages: None,
            };
            let res = eng.observe(&opts)?;
            println!(
                "# {} | elapsed={}ms | source={} | scope={} | coverage={:.2} | nodes={} | ocr={} | ~tokens={}{}",
                res.window.title,
                res.elapsed_ms,
                res.source_used.as_str(),
                res.scope_used.as_str(),
                res.coverage_ratio,
                res.node_count,
                res.ocr_nodes_added,
                res.estimated_tokens,
                res.hint
                    .as_deref()
                    .map(|h| format!(" | hint=\"{h}\""))
                    .unwrap_or_default()
            );
            print!("{}", res.text);
        }
        Command::Bench { window, runs } => {
            let eng = DesktopEngine::new(brand)?;
            let mut full_times = Vec::new();
            let mut full_tokens = 0usize;
            let mut node_count = 0usize;
            let mut title = String::new();

            for _ in 0..runs.max(1) {
                let res = eng.observe(&ObserveOptions {
                    window: window.clone(),
                    diff: false,
                    source: ObserveSource::Auto,
                    ..Default::default()
                })?;
                full_times.push(res.elapsed_ms);
                full_tokens = res.estimated_tokens;
                node_count = res.node_count;
                title = res.window.title.to_string();
            }

            let warm = eng.observe(&ObserveOptions {
                window: window.clone(),
                diff: true,
                source: ObserveSource::Auto,
                ..Default::default()
            })?;

            full_times.sort_unstable();
            let p50 = full_times[full_times.len() / 2];
            let p95 = full_times[(full_times.len() * 95 / 100).min(full_times.len() - 1)];
            let screenshot_baseline_tokens = 1800usize;
            let savings_x = screenshot_baseline_tokens as f64 / full_tokens.max(1) as f64;

            println!("=== Live Benchmark: \"{title}\" ===");
            println!("Runs               : {}", full_times.len());
            println!("Nodes (pruned)     : {node_count}");
            println!("Full snapshot p50  : {p50} ms");
            println!("Full snapshot p95  : {p95} ms");
            println!("Warm diff/cache    : {} ms (cache_hit={}, ~{} tokens)", warm.elapsed_ms, warm.cache_hit, warm.estimated_tokens);
            println!("Snapshot ~tokens   : {full_tokens} (vs ~{screenshot_baseline_tokens} for 1 screenshot -> {savings_x:.1}x cheaper)");
        }
        Command::Find {
            query,
            window,
            role,
            limit,
        } => {
            let eng = DesktopEngine::new(brand)?;
            let role_filter = role.as_deref().and_then(ControlRole::from_name_ci);
            let (win, hits) = eng.find(window.as_deref(), &query, role_filter, false, limit)?;
            println!("# find win={} hits={}", win.id, hits.len());
            for h in hits {
                println!(
                    "[{}] {} \"{}\" score={} @({},{},{},{})",
                    h.id,
                    h.role.as_str(),
                    h.name,
                    h.score,
                    h.rect.x,
                    h.rect.y,
                    h.rect.w,
                    h.rect.h
                );
            }
        }
        Command::Act {
            window,
            action,
            id,
            text,
        } => {
            let eng = DesktopEngine::new(brand)?;
            let _ = eng.observe(&ObserveOptions {
                window: window.clone(),
                diff: false,
                ..Default::default()
            })?;
            let step = ActStep {
                action,
                id,
                x: None,
                y: None,
                to_x: None,
                to_y: None,
                to_id: None,
                text,
                delta_y: None,
                delta_x: None,
                expect: None,
            };
            let res = eng.act(window.as_deref(), &[step], true)?;
            if let Some(w) = res.warning {
                println!("{w}");
            }
            println!(
                "# steps={} aborted={} elapsed={}ms",
                res.steps_executed, res.aborted_by_human, res.elapsed_ms
            );
            print!("{}", res.diff_text);
        }
    }
    Ok(())
}
