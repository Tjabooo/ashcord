#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]

//! Ashcord: Vencord-style plugins for Discord, working at the network layer so they don't depend on
//! the client's code. Built for Discord's native Rust client and working with today's client as well.

mod app;
mod ca;
mod codec;
mod config;
#[cfg(target_os = "linux")]
mod desktop;
mod etf;
mod gateway;
mod launch;
mod notify;
mod plugins;
mod proxy;
mod rest;
mod selftest;
mod service;
mod state;
mod tray;
#[cfg(target_os = "linux")]
mod tray_linux;
mod trust;
mod val;
mod vencord;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use config::{Config, Paths};
use std::fs::OpenOptions;
use std::time::{Duration, Instant};
use tokio::sync::oneshot;

#[derive(Parser)]
#[command(
    name = "ashcord",
    version,
    about = "Vencord-style plugins for Discord, through a local proxy"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the proxy in the console. Point Discord at it with `--proxy-server=http://127.0.0.1:18463`.
    Run,
    /// Run the proxy or service controller as a tray icon (Windows notification area, Linux tray).
    Tray {
        #[arg(long, hide = true)]
        config: Option<std::path::PathBuf>,
        #[arg(long, hide = true)]
        data: Option<std::path::PathBuf>,
    },
    /// Run the proxy and start Discord through it (quit Discord first). Optional: the client command.
    Launch {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// Install and manage the proxy service (Windows service, or systemd user service on Linux).
    Service {
        #[command(subcommand)]
        command: ServiceCmd,
    },
    /// First-time setup: write the config, make the local CA and trust it, import Vencord settings.
    Setup,
    /// Trust the local CA in the certificate stores Discord uses.
    Trust,
    /// Remove the local CA from those stores.
    Untrust,
    /// List plugins and whether they're on.
    Plugins,
    /// Switch a plugin on.
    Enable { name: String },
    /// Switch a plugin off.
    Disable { name: String },
    /// Flip a plugin (e.g. `ashcord toggle game_activity_toggle`).
    Toggle { name: String },
    /// Copy plugin choices from Vencord / Vesktop / Equicord.
    ImportVencord { path: Option<std::path::PathBuf> },
    /// Show deleted and edited messages saved by the message logger.
    Log {
        #[arg(short, default_value_t = 20)]
        n: usize,
    },
    /// Check everything works against the real Discord (no login needed).
    Selftest,
    /// Print where config, CA and logs live.
    Paths,
    /// Add Ashcord to the app menu and start the tray at login (or remove that).
    #[cfg(target_os = "linux")]
    Desktop {
        #[command(subcommand)]
        action: DesktopAction,
    },
}

#[cfg(target_os = "linux")]
#[derive(Subcommand)]
enum DesktopAction {
    /// App menu entry and icon, plus tray autostart at login.
    Install {
        /// Only the app menu entry; don't start the tray at login.
        #[arg(long)]
        no_autostart: bool,
    },
    /// Remove the app menu entry, the autostart entry and the icon.
    Uninstall,
}

#[derive(Subcommand)]
enum ServiceCmd {
    /// Install and start the service (Windows: needs administrator rights; Linux: no root needed).
    Install {
        /// Start automatically when Windows boots (Linux: when you log in).
        #[arg(long)]
        auto_start: bool,
        /// Add the tray controller to this user account's sign-in startup.
        #[arg(long)]
        tray_at_logon: bool,
    },
    /// Stop and remove the service (Windows: and its installed executable).
    Uninstall,
    /// Start the service.
    Start,
    /// Stop the service.
    Stop,
    /// Show the service state.
    Status,
    #[command(hide = true)]
    Run {
        #[arg(long)]
        config: std::path::PathBuf,
        #[arg(long)]
        data: std::path::PathBuf,
    },
}

fn main() -> Result<()> {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(error) => {
            #[cfg(windows)]
            attach_console()?;
            error.exit();
        }
    };
    let service_mode = cfg!(windows)
        && matches!(
            cli.cmd.as_ref(),
            Some(Cmd::Service {
                command: ServiceCmd::Run { .. }
            })
        );
    let mut paths = Paths::resolve();
    match cli.cmd.as_ref() {
        Some(Cmd::Tray { config, data }) => {
            if let Some(config) = config {
                paths.config = config.clone();
            }
            if let Some(data) = data {
                paths.data = data.clone();
            }
        }
        Some(Cmd::Service {
            command: ServiceCmd::Run { config, data },
        }) => {
            paths.config = config.clone();
            paths.data = data.clone();
        }
        _ => {}
    }
    let tray_mode = cfg!(windows)
        && (cli.cmd.is_none()
            || matches!(
                cli.cmd.as_ref(),
                Some(Cmd::Tray { .. } | Cmd::Launch { .. })
            ));
    // A Linux tray started without a terminal (app menu, autostart) logs to the file as well.
    #[cfg(target_os = "linux")]
    let tray_mode = tray_mode
        || (matches!(cli.cmd.as_ref(), Some(Cmd::Tray { .. }))
            && !std::io::IsTerminal::is_terminal(&std::io::stderr()));
    #[cfg(windows)]
    if !tray_mode && !service_mode {
        attach_console()?;
    }
    init_logging(&paths, tray_mode || service_mode)?;

    let result = match cli.cmd.unwrap_or(if cfg!(windows) {
        Cmd::Tray {
            config: None,
            data: None,
        }
    } else {
        Cmd::Run
    }) {
        Cmd::Run => tokio::runtime::Runtime::new()?.block_on(run(paths, None, None, None)),
        Cmd::Tray { .. } => tray::run(paths, None),
        Cmd::Launch { command } => {
            #[cfg(windows)]
            {
                tray::run(paths, Some(command))
            }
            #[cfg(not(windows))]
            {
                tokio::runtime::Runtime::new()?.block_on(run(paths, Some(command), None, None))
            }
        }
        Cmd::Service { command } => service::handle(command, &paths),
        Cmd::Setup => setup(&paths),
        Cmd::Trust => {
            let ca = ca::Authority::load_or_create(&paths.data)?;
            trust::install(&ca.ca_pem_path)
        }
        Cmd::Untrust => trust::uninstall(),
        Cmd::Plugins => {
            let cfg = Config::load_or_init(&paths.config)?;
            for p in plugins::all() {
                let i = p.info();
                let on = if p.enabled(&cfg) { "on " } else { "off" };
                println!("{on}  {:<22} {}  (Vencord: {})", i.id, i.about, i.vencord);
            }
            println!("\nConfig: {}", paths.config.display());
            Ok(())
        }
        Cmd::Enable { name } => switch(&paths, &name, Some(true)),
        Cmd::Disable { name } => switch(&paths, &name, Some(false)),
        Cmd::Toggle { name } => switch(&paths, &name, None),
        Cmd::ImportVencord { path } => import(&paths, path),
        Cmd::Log { n } => show_log(&paths, n),
        Cmd::Selftest => tokio::runtime::Runtime::new()?.block_on(selftest::run(paths)),
        Cmd::Paths => {
            println!("config  {}", paths.config.display());
            println!("CA      {}", paths.data.join("ca.pem").display());
            println!("log     {}", paths.message_log().display());
            Ok(())
        }
        #[cfg(target_os = "linux")]
        Cmd::Desktop { action } => match action {
            DesktopAction::Install { no_autostart } => desktop::install(!no_autostart),
            DesktopAction::Uninstall => desktop::uninstall(),
        },
    };
    if (tray_mode || service_mode)
        && let Err(error) = &result
    {
        tracing::error!("Ashcord failed: {error:#}");
    }
    result
}

fn init_logging(paths: &Paths, tray_mode: bool) -> Result<()> {
    let filter = tracing_subscriber::EnvFilter::try_from_env("ASHCORD_LOG")
        .unwrap_or_else(|_| "ashcord=info".into());
    if tray_mode {
        let log_dir = paths.data.join("logs");
        std::fs::create_dir_all(&log_dir)
            .with_context(|| format!("creating log directory {}", log_dir.display()))?;
        let log = OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_dir.join("ashcord.log"))
            .context("opening Ashcord log")?;
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_target(false)
            .with_ansi(false)
            .with_writer(log)
            .try_init()
            .map_err(|error| anyhow::anyhow!("initializing file logger: {error}"))?;
    } else {
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_target(false)
            .try_init()
            .map_err(|error| anyhow::anyhow!("initializing console logger: {error}"))?;
    }
    Ok(())
}

#[cfg(windows)]
fn attach_console() -> Result<()> {
    use windows_sys::Win32::System::Console::{ATTACH_PARENT_PROCESS, AllocConsole, AttachConsole};

    // The GUI-subsystem executable has no console of its own when launched from a terminal.
    if unsafe { AttachConsole(ATTACH_PARENT_PROCESS) } != 0
        || std::io::Error::last_os_error().raw_os_error() == Some(5)
    {
        return Ok(());
    }
    if unsafe { AllocConsole() } != 0 {
        return Ok(());
    }
    Err(std::io::Error::last_os_error()).context("attaching to a console")
}

async fn run(
    paths: Paths,
    launch: Option<Vec<String>>,
    shutdown: Option<oneshot::Receiver<()>>,
    started: Option<std::sync::mpsc::Sender<String>>,
) -> Result<()> {
    let cfg = Config::load_or_init(&paths.config)?;
    let listen = cfg.listen.clone();
    let app = app::App::new(paths, cfg, false)?;
    app.spawn_reloader();
    let listener = proxy::bind(&listen)
        .await
        .with_context(|| format!("listening on {listen}"))?;
    if let Some(started) = started {
        let _ = started.send(format!("Running on {listen}"));
    }
    tracing::info!("Ashcord listening on {listen} (plugins: {})", {
        let cfg = app.cfg();
        app.plugins
            .iter()
            .filter(|p| p.enabled(&cfg))
            .map(|p| p.info().id)
            .collect::<Vec<_>>()
            .join(", ")
    });
    let server = tokio::spawn(proxy::serve(app.clone(), listener));

    let shutdown = wait_for_shutdown(shutdown);
    tokio::pin!(shutdown);
    if let Some(args) = launch {
        let cmd = launch::command(&args, &listen)?;
        tracing::info!("starting {:?}", cmd.get_program());
        let started = Instant::now();
        let mut child = tokio::process::Command::from(cmd)
            .spawn()
            .context("starting Discord")?;
        tokio::select! {
            status = child.wait() => {
                let status = status?;
                // Launchers (Update.exe, flatpak) hand off and exit at once: keep serving then.
                if started.elapsed() < Duration::from_secs(15) {
                    tracing::info!("launcher exited ({status}); still serving");
                    shutdown.await;
                } else {
                    tracing::info!("Discord exited ({status})");
                }
            }
            _ = &mut shutdown => {}
        }
        return Ok(());
    }
    tokio::select! {
        r = server => {
            r??;
            anyhow::bail!("proxy server stopped unexpectedly");
        },
        _ = &mut shutdown => {}
    }
    Ok(())
}

async fn wait_for_shutdown(shutdown: Option<oneshot::Receiver<()>>) {
    if let Some(shutdown) = shutdown {
        let _ = shutdown.await;
    } else {
        let _ = tokio::signal::ctrl_c().await;
    }
}

fn setup(paths: &Paths) -> Result<()> {
    let mut cfg = Config::load_or_init(&paths.config)?;
    println!("config: {}", paths.config.display());
    if let Some(v) = vencord::find() {
        let changes = vencord::import(&v, &mut cfg)?;
        cfg.save(&paths.config)?;
        println!(
            "imported from {}: {}",
            v.display(),
            if changes.is_empty() {
                "nothing new".into()
            } else {
                changes.join(", ")
            }
        );
    }
    let ca = ca::Authority::load_or_create(&paths.data)?;
    println!(
        "local CA: {} (only valid for {})",
        ca.ca_pem_path.display(),
        ca::CONSTRAINED_TO.join(", ")
    );
    trust::install(&ca.ca_pem_path)?;
    println!("\nDone. Quit Discord fully, then start it with `ashcord launch`.");
    Ok(())
}

fn switch(paths: &Paths, name: &str, to: Option<bool>) -> Result<()> {
    let mut cfg = Config::load_or_init(&paths.config)?;
    let now = cfg
        .plugin_enabled(name)
        .with_context(|| format!("no plugin named {name} (see `ashcord plugins`)"))?;
    let on = to.unwrap_or(!now);
    cfg.set_plugin(name, on)?;
    cfg.save(&paths.config)?;
    println!("{name}: {}", if on { "on" } else { "off" });
    let gateway = plugins::all()
        .iter()
        .any(|p| p.info().id == name && p.uses_gateway());
    if gateway && on && !now {
        println!(
            "(gateway plugin: takes effect when Discord reconnects; Ctrl+R in Discord does that)"
        );
    }
    Ok(())
}

fn import(paths: &Paths, path: Option<std::path::PathBuf>) -> Result<()> {
    let path = path
        .or_else(vencord::find)
        .context("no Vencord settings found; pass the path to settings.json")?;
    let mut cfg = Config::load_or_init(&paths.config)?;
    let changes = vencord::import(&path, &mut cfg)?;
    cfg.save(&paths.config)?;
    println!("from {}:", path.display());
    if changes.is_empty() {
        println!("  nothing to change");
    }
    for c in changes {
        println!("  {c}");
    }
    Ok(())
}

fn show_log(paths: &Paths, n: usize) -> Result<()> {
    let p = paths.message_log();
    let text = std::fs::read_to_string(&p).unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();
    if lines.is_empty() {
        println!("nothing logged yet ({})", p.display());
    }
    for l in &lines[lines.len().saturating_sub(n)..] {
        let v: serde_json::Value = serde_json::from_str(l).unwrap_or_default();
        let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
        let place = if s("guild").is_empty() {
            format!("channel {}", s("channel"))
        } else {
            s("guild")
        };
        match s("kind").as_str() {
            "edited" => println!(
                "{}  ✏ {} in {place}: {:?} → {:?}",
                s("time"),
                s("author"),
                s("was"),
                s("content")
            ),
            _ => println!(
                "{}  🗑 {} in {place}: {:?}",
                s("time"),
                s("author"),
                s("content")
            ),
        }
    }
    Ok(())
}
