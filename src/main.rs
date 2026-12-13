mod agents;
mod app;
mod config;
mod git;
#[cfg(feature = "gui")]
mod gui;
mod orchestrator;
mod providers;
mod quota;
mod setup;
mod storage;
mod tiers;
mod tui;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;
use clap::{Parser, Subcommand};
use tokio::sync::mpsc;

use crate::config::{Config, EffortLevel, PermissionMode, RoutingMode};
use crate::git::capture_git_snapshot;
use crate::orchestrator::executor::{ExecEvent, Executor};
use crate::orchestrator::router::{RouteDecision, Router};
use crate::providers::{discover_models, ProviderRegistry, StreamEvent};
use crate::quota::QuotaManager;
use crate::setup::{build_auto_config, format_setup_guide, inspect_providers};
use crate::storage::{Storage, UsageStats};

#[derive(Parser)]
#[command(
    name = "kern",
    version,
    about = "Multi-agent CLI orchestrator unifying agy, opencode, and claude"
)]
struct Cli {
    /// Workspace directory (defaults to current working directory)
    #[arg(short, long)]
    workspace: Option<PathBuf>,

    /// Routing mode: multi, council, pipeline, or single
    #[arg(long)]
    routing: Option<RoutingMode>,

    /// Shorthand to launch in single-CLI wrapper mode with a specific cli[:model] (e.g. claude:sonnet)
    #[arg(long)]
    single: Option<String>,

    /// Limit automatic model choice to a tier: cheap, mid, expensive, or off
    #[arg(long, global = true)]
    tier: Option<String>,

    /// Accepted for compatibility; the terminal UI is what runs without a subcommand
    #[arg(long, global = true, hide = true)]
    tui: bool,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Detect installed provider CLIs, discover models, and write ~/.config/kern/config.toml
    Init,
    /// Show installed vs. missing provider CLIs and setup/auth instructions
    Setup,
    /// Run a single prompt headlessly through the orchestrator
    Run {
        /// Prompt to send
        prompt: String,
        /// Force a specific provider[:model] (e.g. agy, claude:sonnet, opencode)
        #[arg(long = "use")]
        use_target: Option<String>,
        /// Permission mode: ask, code, yolo
        #[arg(long)]
        mode: Option<PermissionMode>,
        /// Effort level: low, medium, high, deep
        #[arg(long)]
        effort: Option<EffortLevel>,
        /// Resume an existing kern session by ID prefix, title, or "last"
        #[arg(short, long)]
        resume: Option<String>,
        /// Shorthand for --resume last (continues the most recent session)
        #[arg(short = 'c', long = "continue")]
        continue_last: bool,
    },
    /// Resume a saved kern session in the TUI (by ID prefix, title, or latest)
    Resume {
        /// Optional session ID prefix or title substring (defaults to latest)
        query: Option<String>,
    },
    /// Open the desktop window
    Gui {
        /// Session ID prefix or title to resume (defaults to this workspace's latest)
        query: Option<String>,
    },
    /// Show live provider quotas, today's usage/cost, and active cooldowns
    Limits,
    /// List saved kern sessions
    Sessions,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let workspace = cli
        .workspace
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let rt = tokio::runtime::Runtime::new()?;

    match cli.command {
        Some(Commands::Init) => rt.block_on(cmd_init(&workspace)),
        Some(Commands::Setup) => {
            let (cfg, _) = Config::load(&workspace)?;
            let infos = inspect_providers(&cfg);
            print!("{}", format_setup_guide(&infos));
            Ok(())
        }
        Some(Commands::Limits) => rt.block_on(cmd_limits(&workspace, cli.tier)),
        Some(Commands::Sessions) => rt.block_on(cmd_sessions()),
        Some(Commands::Run {
            prompt,
            use_target,
            mode,
            effort,
            resume,
            continue_last,
        }) => {
            let effective_resume = resume.or_else(|| continue_last.then(|| "last".to_string()));
            rt.block_on(cmd_run(
                &workspace,
                prompt,
                use_target,
                mode,
                effort,
                cli.routing,
                cli.single,
                cli.tier,
                effective_resume,
            ))
        }
        Some(Commands::Resume { query }) => {
            let ui = Launch::new(&workspace, cli.tier, cli.routing, cli.single)?;
            let resume = Some(query.unwrap_or_else(|| "last".to_string()));
            rt.block_on(tui::run_tui(
                workspace,
                ui.config,
                ui.first_run,
                resume,
                ui.storage,
                ui.registry,
                ui.quota,
            ))
        }
        Some(Commands::Gui { query }) => {
            #[cfg(feature = "gui")]
            {
                let ui = Launch::new(&workspace, cli.tier, cli.routing, cli.single)?;
                // The window owns this thread; background turns still need the runtime.
                let _runtime = rt.enter();
                gui::run(
                    workspace,
                    ui.config,
                    ui.first_run,
                    query,
                    ui.storage,
                    ui.registry,
                    ui.quota,
                )
            }
            #[cfg(not(feature = "gui"))]
            {
                let _ = query;
                anyhow::bail!("This build has no desktop window; rebuild with `--features gui`")
            }
        }
        None => {
            let ui = Launch::new(&workspace, cli.tier, cli.routing, cli.single)?;
            rt.block_on(tui::run_tui(
                workspace,
                ui.config,
                ui.first_run,
                None,
                ui.storage,
                ui.registry,
                ui.quota,
            ))
        }
    }
}

/// What either interface needs to start, with command-line overrides applied.
struct Launch {
    config: Config,
    first_run: bool,
    storage: Storage,
    registry: Arc<ProviderRegistry>,
    quota: Arc<QuotaManager>,
}

impl Launch {
    fn new(
        workspace: &Path,
        tier: Option<String>,
        routing: Option<RoutingMode>,
        single: Option<String>,
    ) -> Result<Self> {
        let (mut config, existed) = Config::load(workspace)?;
        apply_tier(&mut config, tier);
        if let Some(mode) = routing {
            config.routing_mode = mode;
        }
        if let Some(ref spec) = single {
            config.routing_mode = RoutingMode::Single;
            config.single_target = config.parse_target_spec(spec, EffortLevel::Medium);
        }
        let storage = Storage::open(&Config::default_db_path()?)?;
        let registry = Arc::new(ProviderRegistry::from_config(&config));
        let quota = Arc::new(QuotaManager::new(
            config.clone(),
            storage.clone(),
            registry.clone(),
        ));
        Ok(Self {
            config,
            first_run: !existed,
            storage,
            registry,
            quota,
        })
    }
}

fn apply_tier(cfg: &mut Config, tier: Option<String>) {
    if let Some(t) = tier {
        cfg.tier = (t != "off").then_some(t);
    }
}

async fn cmd_init(workspace: &Path) -> Result<()> {
    let (existing, _) = Config::load(workspace)?;
    let infos = inspect_providers(&existing);
    print!("{}", format_setup_guide(&infos));

    let registry = ProviderRegistry::from_config(&existing);
    let agy_models = match registry.get("agy") {
        Some(a) => a.list_models().await.unwrap_or_default(),
        None => Vec::new(),
    };
    let opencode_models = match registry.get("opencode") {
        Some(a) => a.list_models().await.unwrap_or_default(),
        None => Vec::new(),
    };

    let auto_cfg = build_auto_config(&existing, &infos, &agy_models, &opencode_models);
    let path = auto_cfg.save_global()?;
    println!("\nSaved config to {}", path.display());
    println!(
        "Router primary  : {} (effort: {})",
        auto_cfg.router.primary.display_id(),
        auto_cfg.router.primary.effort
    );
    println!(
        "Router fallbacks: {}",
        auto_cfg
            .router
            .fallbacks
            .iter()
            .map(|f| f.display_id())
            .collect::<Vec<_>>()
            .join(" -> ")
    );
    Ok(())
}

async fn cmd_limits(workspace: &Path, tier_override: Option<String>) -> Result<()> {
    let (mut cfg, _) = Config::load(workspace)?;
    apply_tier(&mut cfg, tier_override);
    let db = Storage::open(&Config::default_db_path()?)?;
    let registry = Arc::new(ProviderRegistry::from_config(&cfg));
    let quota = QuotaManager::new(cfg.clone(), db, registry.clone());
    let mut statuses = quota.snapshot().await;
    if cfg.tier.is_some() {
        let discovered = discover_models(&registry).await;
        if let Ok(scoped) = cfg.scoped(&discovered) {
            statuses = scoped.scope_quotas(&statuses);
        }
    }

    if let Some(ref t) = cfg.tier {
        println!("Active model tier: {t}");
    }
    println!("Provider Limits & Usage:");
    for q in statuses {
        let state = if !q.installed {
            "MISSING"
        } else if q.eligible {
            "READY"
        } else {
            "INELIGIBLE"
        };
        println!("  {:<10} [{}]  {}", q.provider, state, q.compact_summary());
        if let Some(ref why) = q.ineligible_reason {
            println!("      reason : {why}");
        }
        for b in &q.buckets {
            let reset = b
                .reset_time
                .map(|t| format!(" (resets {})", t.format("%Y-%m-%d %H:%M UTC")))
                .unwrap_or_default();
            println!(
                "      {:<16} {:>5.1}% remaining{}",
                b.label,
                b.remaining_fraction * 100.0,
                reset
            );
        }
        if q.today_cost_usd > 0.0 || q.today_tokens > 0 {
            println!(
                "      today  : ${:.4} | {} tokens",
                q.today_cost_usd, q.today_tokens
            );
        }
    }
    Ok(())
}

async fn cmd_sessions() -> Result<()> {
    let db = Storage::open(&Config::default_db_path()?)?;
    let sessions = db.list_sessions(25)?;
    if sessions.is_empty() {
        println!("No kern sessions yet. Launch `kern` or run `kern run \"...\"`.");
        return Ok(());
    }
    for s in sessions {
        let cost = db.session_cost(&s.id).unwrap_or(0.0);
        println!(
            "{}  [{}]  ${:.4}  {}  ({})",
            &s.id[..8],
            s.permission_mode,
            cost,
            s.title,
            s.updated_at.format("%Y-%m-%d %H:%M")
        );
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn cmd_run(
    workspace: &Path,
    prompt: String,
    use_target: Option<String>,
    mode: Option<PermissionMode>,
    effort: Option<EffortLevel>,
    routing_override: Option<RoutingMode>,
    single_override: Option<String>,
    tier_override: Option<String>,
    resume: Option<String>,
) -> Result<()> {
    let (mut cfg, _) = Config::load(workspace)?;
    apply_tier(&mut cfg, tier_override);
    if let Some(rm) = routing_override {
        cfg.routing_mode = rm;
    }
    if let Some(ref spec) = single_override {
        cfg.routing_mode = RoutingMode::Single;
        cfg.single_target = cfg.parse_target_spec(spec, effort.unwrap_or(EffortLevel::Medium));
    }
    let db = Storage::open(&Config::default_db_path()?)?;
    let registry = Arc::new(ProviderRegistry::from_config(&cfg));
    let quota = Arc::new(QuotaManager::new(cfg.clone(), db.clone(), registry.clone()));
    if cfg.tier.is_some() {
        cfg = cfg.scoped(&discover_models(&registry).await)?;
    }

    let perm_mode = mode.unwrap_or(cfg.default_mode);
    let session = if let Some(ref q) = resume {
        if let Some(found) = db.find_session(q)? {
            eprintln!(
                "[kern] resuming session {} ({})",
                &found.id[..8],
                found.title
            );
            found
        } else {
            let title: String = prompt.chars().take(36).collect();
            db.create_session(&title, &workspace.to_string_lossy(), perm_mode)?
        }
    } else {
        let title: String = prompt.chars().take(36).collect();
        db.create_session(&title, &workspace.to_string_lossy(), perm_mode)?
    };
    db.append_turn(
        &session.id,
        "user",
        &prompt,
        None,
        None,
        None,
        &UsageStats::default(),
        0,
    )?;

    let manual =
        use_target.map(|spec| cfg.parse_target_spec(&spec, effort.unwrap_or(EffortLevel::Medium)));

    let quotas = quota.snapshot().await;
    let git = capture_git_snapshot(workspace).await;
    let router = Router::new(cfg.clone(), registry.clone(), quota.clone());
    let decision = router
        .route(&prompt, "", &quotas, manual.as_ref(), effort, perm_mode)
        .await;

    let (tx, mut rx) = mpsc::unbounded_channel();
    let exec = Executor::new(cfg, db, registry, quota);

    let handle = tokio::spawn(async move {
        while let Some(ev) = rx.recv().await {
            match ev {
                ExecEvent::Routed(RouteDecision::Single {
                    effort,
                    target,
                    reason,
                    routed_by,
                }) => {
                    eprintln!(
                        "[kern] routed by {routed_by} -> {} (effort: {effort}) — {reason}",
                        target.display_id()
                    );
                }
                ExecEvent::Routed(RouteDecision::Decomposed {
                    reason,
                    subtasks,
                    routed_by,
                }) => {
                    eprintln!(
                        "[kern] decomposed by {routed_by} into {} subtasks — {reason}",
                        subtasks.len()
                    );
                }
                ExecEvent::Routed(RouteDecision::Council {
                    reason, members, ..
                }) => {
                    let list: Vec<String> = members.iter().map(|m| m.display_id()).collect();
                    eprintln!("[kern] council ({}) — {reason}", list.join(" + "));
                }
                ExecEvent::Routed(RouteDecision::Pipeline {
                    reason,
                    builder,
                    reviewer,
                }) => {
                    eprintln!(
                        "[kern] pipeline ({} -> {}) — {reason}",
                        builder.display_id(),
                        reviewer.display_id()
                    );
                }
                ExecEvent::Stream(StreamEvent::TextDelta { delta, .. }) => {
                    print!("{delta}");
                    let _ = std::io::stdout().flush();
                }
                ExecEvent::Stream(StreamEvent::ToolActivity { name, summary, .. }) => {
                    eprintln!("\n[tool:{name}] {summary}");
                }
                ExecEvent::Failover { from, to, reason } => {
                    eprintln!("\n[kern] failover {from} -> {to} ({reason})");
                }
                ExecEvent::Finished {
                    usage, duration_ms, ..
                } => {
                    eprintln!(
                        "\n[kern] done in {duration_ms}ms ({} tokens, ${:.4})",
                        usage.total_tokens(),
                        usage.cost_usd
                    );
                }
                ExecEvent::Error(e) => {
                    eprintln!("\n[kern error] {e}");
                }
                _ => {}
            }
        }
    });

    exec.execute_decision(
        decision,
        &session.id,
        &prompt,
        perm_mode,
        workspace.to_path_buf(),
        &git.changed_files,
        &quotas,
        tx,
    )
    .await?;

    let _ = handle.await;
    Ok(())
}
