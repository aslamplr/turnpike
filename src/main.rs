//! turnpike — a minimal local LLM gateway.
//!
//! Architecture mirrors Ollama's Claude integration (see the analysis of
//! ollama/ollama): a loopback reverse proxy that forwards Anthropic/OpenAI
//! spec traffic byte-for-byte while rewriting only the `model` field, plus
//! one-command launchers that configure Claude Code (env vars) and Claude
//! Desktop (configLibrary gateway profile) to use the gateway.

mod config;
mod config_edit;
mod doctor;
mod launch;
mod models;
mod proxy;
mod safeguards;
mod search;
mod secrets;
mod setup;
mod translate;
mod view;

use std::path::PathBuf;

use anyhow::Context;
use std::sync::Arc;

use anyhow::Result;
use clap::{Parser, Subcommand};

use config::Config;
use secrets::StoreCtx;

#[derive(Parser)]
#[command(
    name = "turnpike",
    version,
    about = "Local gateway for Claude/Anthropic and OpenAI-spec clients, with model remapping"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Start the gateway server.
    Serve {
        /// Path to config.toml (default: $TURNPIKE_CONFIG or ~/.config/turnpike/config.toml).
        #[arg(long)]
        config: Option<PathBuf>,
        /// Override the listen address from config.
        #[arg(long)]
        listen: Option<String>,
    },
    /// Launch a supported client configured against this gateway.
    Launch {
        /// Target: claude-code | claude-desktop
        target: String,
        /// Path to config.toml (default: $TURNPIKE_CONFIG or ~/.config/turnpike/config.toml).
        #[arg(long)]
        config: Option<PathBuf>,
        /// Client-facing route id (defaults to the first route in config).
        #[arg(short, long)]
        model: Option<String>,
        /// claude-desktop: restore the backed-up profile instead of configuring.
        #[arg(long)]
        restore: bool,
        /// claude-desktop: configure even if Claude Desktop is running.
        #[arg(long)]
        force: bool,
        /// claude-desktop: disable auto mode in the gateway profile.
        #[arg(long)]
        no_auto_mode: bool,
        /// claude-code: install the claude binary without prompting.
        #[arg(long)]
        install: bool,
        /// Arguments passed through to the launched binary (after --).
        #[arg(last = true)]
        args: Vec<String>,
    },
    /// Print the resolved model routes and their upstream targets.
    Routes {
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Ask a configured provider which model ids it advertises.
    ///
    /// This reaches the provider, spending nothing on a list call for the
    /// providers that implement it; the desktop Settings window's model picker
    /// drives it with `--json`.
    Models {
        /// Path to config.toml (default: $TURNPIKE_CONFIG or ~/.config/turnpike/config.toml).
        #[arg(long)]
        config: Option<PathBuf>,
        /// Provider id from `[providers.*]`.
        #[arg(long)]
        provider: String,
        /// Machine-readable output for the desktop shell.
        #[arg(long)]
        json: bool,
    },
    /// Print the loaded config, with key tiers and never key values.
    ///
    /// Read-only, and the machine-readable form (`--json`) is what the desktop
    /// shell consumes. It is the redaction boundary: see `src/view.rs`.
    Config(ConfigArgs),
    /// Walk through creating or editing the config, including encrypted key storage.
    Setup(SetupArgs),
    /// Check the config, the secret store, and (with --live) the providers.
    Doctor(DoctorArgs),
    /// Apply one edit to a config session on stdin, and print the new session.
    ///
    /// The non-interactive twin of `setup`, for the desktop shell: it holds the
    /// session between clicks and never parses the document itself. See
    /// `src/setup/cli.rs`.
    ConfigEdit(config_edit::ConfigEditArgs),
}

#[derive(clap::Args)]
pub struct ConfigArgs {
    /// Path to config.toml (default: $TURNPIKE_CONFIG or ~/.config/turnpike/config.toml).
    #[arg(long)]
    config: Option<PathBuf>,
    /// Machine-readable output for the desktop shell.
    #[arg(long)]
    json: bool,
}

#[derive(clap::Args)]
pub struct SetupArgs {
    /// Path to config.toml (default: $TURNPIKE_CONFIG or ~/.config/turnpike/config.toml).
    #[arg(long)]
    config: Option<PathBuf>,
}

#[derive(clap::Args)]
pub struct DoctorArgs {
    /// Path to config.toml (default: $TURNPIKE_CONFIG or ~/.config/turnpike/config.toml).
    #[arg(long)]
    config: Option<PathBuf>,
    /// Machine-readable output; never prompts.
    #[arg(long)]
    json: bool,
    /// Run the live network checks without asking.
    #[arg(long)]
    live: bool,
    /// Skip the live network checks without asking.
    #[arg(long)]
    no_live: bool,
}

#[tokio::main]
async fn main() -> Result<()> {
    // Parsed before tracing starts: the command decides the default log filter,
    // and the wizard needs to know it owns stdout.
    let cli = Cli::parse();
    init_tracing(&cli.command);

    match cli.command {
        Commands::Serve { config, listen } => serve(config, listen).await,
        Commands::Launch {
            target,
            config,
            model,
            restore,
            force,
            no_auto_mode,
            install,
            args,
        } => launch(
            config,
            &target,
            model,
            restore,
            force,
            no_auto_mode,
            install,
            &args,
        ),
        Commands::Routes { config } => routes(config),
        Commands::Models {
            config,
            provider,
            json,
        } => models(config, &provider, json).await,
        Commands::Config(args) => show_config(args),
        // Both take their config path straight through rather than going via
        // `resolve_config`: with no config they start from the starter text in
        // memory, which is the opposite of what `ConfigMode` exists to decide.
        Commands::Setup(args) => setup::run(setup::SetupOptions {
            config: args.config,
            no_validate: false,
        }),
        Commands::Doctor(args) => {
            doctor::run(doctor::DoctorOptions {
                config: args.config,
                json: args.json,
                live: args.live,
                no_live: args.no_live,
            })
            .await
        }
        Commands::ConfigEdit(args) => config_edit::run(args),
    }
}

/// Logs go to **stderr**, on purpose: stdout is program output — the route
/// table, and every wizard prompt. Sharing one descriptor means an `INFO` from
/// the search manager lands mid-prompt, and `RUST_LOG=debug` makes the wizard
/// unusable.
fn init_tracing(command: &Commands) {
    let default = default_log_filter(command);
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(default)),
        )
        .with_writer(std::io::stderr)
        .init();
}

/// `warn` for the commands that own stdout: a wizard sharing its descriptor
/// with an `INFO` from the search manager is a wizard that looks broken,
/// `doctor`'s report is the output not the log, and `config-edit`'s stdout is
/// JSON the desktop shell parses — an `INFO` interleaved with it is a session it
/// cannot read. `RUST_LOG` still overrides all three.
fn default_log_filter(command: &Commands) -> &'static str {
    match command {
        Commands::Setup(_) | Commands::Doctor(_) | Commands::ConfigEdit(_) => "warn",
        Commands::Serve { .. }
        | Commands::Launch { .. }
        | Commands::Routes { .. }
        | Commands::Models { .. }
        | Commands::Config(_) => "info",
    }
}

/// A loaded config together with the secret store that belongs to it.
///
/// The store is opened here and nowhere else, so every command sees the same
/// view of where keys come from.
///
/// Only `cfg` is read today — hydration has already folded the store's answers
/// into it by the time this is returned. The other two are kept because they
/// are what makes a store *error* reportable to a caller that wants to say
/// which path it opened and how the open went, and because dropping them would
/// mean re-deriving both at each such site. If that need never arrives, this is
/// the pair to delete.
pub(crate) struct Loaded {
    #[allow(dead_code)]
    pub path: PathBuf,
    pub cfg: Config,
    #[allow(dead_code)]
    pub store: StoreCtx,
}

/// What to do when the config does not exist yet.
///
/// There is one answer now, and it is the same for every command: say what is
/// missing and how to make it, and exit non-zero. Nothing writes a file here.
///
/// What used to be here was three modes over one write: `resolve_config` called
/// `config::write_default_config` *before* it looked at the mode, so every
/// command that needed a config created one, and the mode only decided what it
/// said afterwards. That is where the example `zen` provider came from — a file
/// nobody asked for, in a directory the user had not chosen, that looked
/// configured and was not, and that `--init` then took credit for.
///
/// `setup` and the desktop window are the two ways to make a first config, and
/// both gather real details. `serve` on a machine with no config is not a
/// third: it cannot ask, so it points at the ones that can.
#[derive(Clone, Copy)]
enum ConfigMode {
    /// `serve`: worded as a next step, since starting the gateway is the thing
    /// the user wanted and this is the only thing in the way.
    Serve,
    /// `launch`, `routes` and `config`: these read a config that someone else
    /// was supposed to have made, so the same message is an error about the
    /// input rather than a step in a procedure.
    Required,
}

fn resolve_config(path: Option<PathBuf>, mode: ConfigMode) -> Result<Loaded> {
    let path = match path.or_else(config::default_config_path) {
        Some(p) => p,
        None => anyhow::bail!("no config path available"),
    };

    if !path.exists() {
        let what = match mode {
            ConfigMode::Serve => "starting the gateway",
            ConfigMode::Required => "that",
        };
        anyhow::bail!(
            "no config at {} — {what} needs one, and turnpike will not invent \
             one for you. `turnpike setup` walks through creating it (providers, \
             routes, and where your keys live); the desktop app's Settings \
             window edits the same file. `turnpike doctor` lists what is missing \
             at any point.",
            path.display()
        );
    }

    // The one-time route-shape migration happens where the gateway takes
    // ownership of the file: starting to serve. Read-only commands never
    // rewrite it, and the parser accepts the legacy shape either way.
    if matches!(mode, ConfigMode::Serve) {
        crate::setup::migrate_config_file(&path);
    }

    let mut cfg = config::load(&path)?;
    // Open once, hydrate once. `Config::resolve()` clones the provider config,
    // so the keys ride along to the proxy with nothing downstream changed.
    let store = secrets::open(&path);
    secrets::hydrate(&mut cfg, &store);
    Ok(Loaded { path, cfg, store })
}

async fn serve(config_path: Option<PathBuf>, listen: Option<String>) -> Result<()> {
    let mut cfg = resolve_config(config_path, ConfigMode::Serve)?.cfg;
    if let Some(l) = listen {
        cfg.server.listen = l;
    }
    tracing::info!(listen = %cfg.server.listen, "turnpike gateway starting");

    let state = Arc::new(proxy::Gateway::new(Arc::new(cfg.clone())));
    let search_enabled = state
        .search
        .as_ref()
        .map(|s| s.is_available())
        .unwrap_or(false);
    let app = proxy::router(state);
    let listener = tokio::net::TcpListener::bind(&cfg.server.listen)
        .await
        .map_err(|e| anyhow::anyhow!("binding {}: {e}", cfg.server.listen))?;
    println!("turnpike gateway on http://{} — routes:", cfg.server.listen);
    for (id, r) in &cfg.routes {
        let p = r.primary();
        println!(
            "  {id} -> {}/{} ({})",
            p.provider,
            p.model,
            r.strategy.as_str()
        );
    }
    if search_enabled {
        println!(
            "  search middleware: {} (max {} loops)",
            cfg.search.provider, cfg.search.max_loops
        );
    }
    axum::serve(listener, app).await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn launch(
    config_path: Option<PathBuf>,
    target: &str,
    model: Option<String>,
    restore: bool,
    force: bool,
    no_auto_mode: bool,
    install: bool,
    args: &[String],
) -> Result<()> {
    let cfg = resolve_config(config_path, ConfigMode::Required)?.cfg;
    match target {
        "claude-code" | "claude_code" | "claudecode" => {
            let model = match model {
                Some(m) => cfg.resolve_launch_model(&m)?,
                None => cfg.default_launch_route().cloned().ok_or_else(|| {
                    if cfg.routes.is_empty() {
                        anyhow::anyhow!("config defines no [routes.*] to launch with")
                    } else {
                        anyhow::anyhow!(
                            "every route has all its targets disabled — enable one in \
                             `turnpike setup`, or name a route with --model"
                        )
                    }
                })?,
            };
            launch::claude_code::ClaudeCode.run(&cfg, &model, args, install)
        }
        "claude-desktop" | "claude_desktop" | "claudedesktop" => {
            if restore {
                return launch::claude_desktop::restore();
            }
            let _ = model; // model selection for desktop routes is future work
            launch::claude_desktop::configure(&cfg, "turnpike", force, !no_auto_mode)
        }
        other => anyhow::bail!(
            "unknown launch target {other:?} (expected claude-code or claude-desktop)"
        ),
    }
}

fn routes(config_path: Option<PathBuf>) -> Result<()> {
    let cfg = resolve_config(config_path, ConfigMode::Required)?.cfg;
    let header = "upstream model";
    println!("{:<32} {:<12} {header}", "client id", "provider");
    for (id, r) in &cfg.routes {
        let p = r.primary();
        let spec = cfg
            .providers
            .get(&p.provider)
            .map(|p| p.spec.as_str())
            .unwrap_or("?");
        println!("{:<32} {:<12} {} [{}]", id, p.provider, p.model, spec);
    }
    Ok(())
}

/// `turnpike models --provider <id>` — what the upstream itself lists.
///
/// Reads the same hydrated config as `serve`, so a key held only in the
/// encrypted store is found; the provider is named in every error so a typo in
/// `--provider` says which ids do exist.
async fn models(config_path: Option<PathBuf>, provider: &str, json: bool) -> Result<()> {
    let loaded = resolve_config(config_path, ConfigMode::Required)?;
    let cfg = loaded.cfg.providers.get(provider).with_context(|| {
        let known: Vec<&str> = loaded.cfg.providers.keys().map(String::as_str).collect();
        format!(
            "no provider {provider:?} in {} (configured: {})",
            loaded.path.display(),
            if known.is_empty() {
                "none".to_string()
            } else {
                known.join(", ")
            }
        )
    })?;
    let list = models::fetch(provider, cfg).await?;
    if json {
        println!("{}", serde_json::to_string(&list)?);
    } else if list.models.is_empty() {
        println!("{provider}: the upstream listed no models");
    } else {
        println!("{provider} ({}):", list.spec);
        for m in &list.models {
            match &m.display_name {
                Some(d) if d != &m.id => println!("  {}  {d}", m.id),
                _ => println!("  {}", m.id),
            }
        }
    }
    Ok(())
}

/// Render the config as a view — key *tiers*, never key values.
///
/// `ConfigMode::Required` so the view is hydrated and the store's status is
/// real: a key that only the store could have supplied must not be reported as
/// missing just because nothing opened it.
///
/// The document is re-read rather than carried on [`Loaded`], because the view
/// needs to know whether a `[search]` table was *written* — `Config::search` is
/// a non-optional `SearchCfg` with `#[serde(default)]`, so the parsed config
/// reports the same value for "no table" and "a table that will not run". This
/// is the only caller that needs the text, so reading it here keeps that fact
/// out of every other `Loaded` consumer.
fn show_config(args: ConfigArgs) -> Result<()> {
    let loaded = resolve_config(args.config, ConfigMode::Required)?;
    let raw = std::fs::read_to_string(&loaded.path)
        .with_context(|| format!("reading config {}", loaded.path.display()))?;
    let view = view::build(
        &loaded.path,
        &loaded.cfg,
        view::document_declares_search(&raw),
        view::document_declares_safeguards(&raw),
    );
    if args.json {
        println!("{}", view::to_json(&view)?);
    } else {
        print!("{}", view::to_human(&view));
    }
    Ok(())
}
