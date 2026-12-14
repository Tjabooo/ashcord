//! `ashcord tray` on Linux: a tray icon (StatusNotifierItem, the freedesktop/KDE tray protocol) so
//! the proxy runs without a terminal. If the systemd user service is installed the tray controls it;
//! otherwise the tray runs the proxy itself. The Windows tray is in `tray`.

use crate::config::{Config, Paths};
use crate::{app, desktop, launch, notify, plugins, proxy};
use anyhow::{Context, Result};
use ksni::TrayMethods;
use ksni::menu::{CheckmarkItem, MenuItem, StandardItem, SubMenu};
use std::time::{Duration, SystemTime};

#[derive(Clone, Debug, PartialEq)]
enum Proxy {
    /// This process runs the proxy.
    Hosted,
    /// Something else (another `ashcord run`, say) already listens on the address.
    Elsewhere,
    /// Couldn't start the proxy.
    Failed(String),
    /// The systemd user service runs the proxy; the tray only controls it.
    Service { active: bool },
}

struct AshTray {
    paths: Paths,
    listen: String,
    proxy: Proxy,
    cfg: Config,
    autostart: bool,
}

impl AshTray {
    fn running(&self) -> bool {
        matches!(
            self.proxy,
            Proxy::Hosted | Proxy::Elsewhere | Proxy::Service { active: true }
        )
    }

    fn status_line(&self) -> String {
        match &self.proxy {
            Proxy::Hosted => format!("Proxy running on {}", self.listen),
            Proxy::Elsewhere => format!("Proxy running elsewhere on {}", self.listen),
            Proxy::Failed(e) => format!("Proxy failed: {e}"),
            Proxy::Service { active: true } => format!("Service running on {}", self.listen),
            Proxy::Service { active: false } => "Service stopped".into(),
        }
    }

    fn toggle_plugin(&mut self, id: &str) {
        let r = (|| -> Result<bool> {
            let mut cfg = Config::load_or_init(&self.paths.config)?;
            let on = !cfg.plugin_enabled(id).context("unknown plugin")?;
            cfg.set_plugin(id, on)?;
            cfg.save(&self.paths.config)?;
            self.cfg = cfg;
            Ok(on)
        })();
        match r {
            Ok(true) => {
                let gateway = plugins::all()
                    .iter()
                    .any(|p| p.info().id == id && p.uses_gateway());
                if gateway {
                    notify::desktop(
                        &format!("{id} on"),
                        "Takes effect when Discord reconnects: press Ctrl+R in Discord.",
                    );
                }
            }
            Ok(false) => {}
            Err(e) => notify::desktop("Ashcord", &format!("Couldn't switch {id}: {e:#}")),
        }
    }

    fn launch_discord(&self) {
        let r = launch::command(&[], &self.listen).and_then(|cmd| {
            let mut cmd = cmd;
            cmd.stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            cmd.spawn().context("starting Discord")
        });
        match r {
            Ok(mut child) => {
                tracing::info!("started Discord (pid {})", child.id());
                std::thread::spawn(move || child.wait());
            }
            Err(e) => notify::desktop("Ashcord", &format!("{e:#}")),
        }
    }
}

/// Run a service command off the D-Bus task; the poller picks up the new state.
fn service_action(name: &'static str, f: fn() -> Result<()>) {
    std::thread::spawn(move || {
        if let Err(e) = f() {
            notify::desktop("Ashcord", &format!("Couldn't {name} the service: {e:#}"));
        }
    });
}

impl ksni::Tray for AshTray {
    const MENU_ON_ACTIVATE: bool = true;

    fn id(&self) -> String {
        "ashcord".into()
    }

    fn title(&self) -> String {
        "Ashcord".into()
    }

    fn category(&self) -> ksni::Category {
        ksni::Category::ApplicationStatus
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        let colour = if self.running() {
            desktop::ACTIVE
        } else {
            desktop::INACTIVE
        };
        [16, 22, 24, 32, 48, 64]
            .into_iter()
            .map(|s| ksni::Icon {
                width: s as i32,
                height: s as i32,
                data: desktop::icon_argb(s, colour),
            })
            .collect()
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        let on: Vec<&str> = plugins::all()
            .iter()
            .filter(|p| p.enabled(&self.cfg))
            .map(|p| p.info().id)
            .collect();
        ksni::ToolTip {
            title: "Ashcord".into(),
            description: format!(
                "{}\nPlugins: {}",
                self.status_line(),
                if on.is_empty() {
                    "none".into()
                } else {
                    on.join(", ")
                }
            ),
            ..Default::default()
        }
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let mut items: Vec<MenuItem<Self>> = vec![
            StandardItem {
                label: self.status_line(),
                enabled: false,
                ..Default::default()
            }
            .into(),
        ];

        if let Proxy::Service { active } = self.proxy {
            items.push(if active {
                StandardItem {
                    label: "Stop service".into(),
                    icon_name: "media-playback-stop".into(),
                    activate: Box::new(|_: &mut Self| {
                        service_action("stop", desktop::service_stop)
                    }),
                    ..Default::default()
                }
                .into()
            } else {
                StandardItem {
                    label: "Start service".into(),
                    icon_name: "media-playback-start".into(),
                    activate: Box::new(|_: &mut Self| {
                        service_action("start", desktop::service_start)
                    }),
                    ..Default::default()
                }
                .into()
            });
            items.push(
                StandardItem {
                    label: "Restart service".into(),
                    icon_name: "view-refresh".into(),
                    activate: Box::new(|_: &mut Self| {
                        service_action("restart", desktop::service_restart)
                    }),
                    ..Default::default()
                }
                .into(),
            );
        }

        items.push(
            StandardItem {
                label: "Launch Discord through Ashcord".into(),
                icon_name: "system-run".into(),
                enabled: self.running(),
                activate: Box::new(|t: &mut Self| t.launch_discord()),
                ..Default::default()
            }
            .into(),
        );
        items.push(MenuItem::Separator);

        let plugin_items = plugins::all()
            .into_iter()
            .map(|p| {
                let info = p.info();
                let id = info.id;
                CheckmarkItem {
                    // dbusmenu treats `_` as a mnemonic marker; `__` shows one.
                    label: id.replace('_', "__"),
                    checked: p.enabled(&self.cfg),
                    activate: Box::new(move |t: &mut Self| t.toggle_plugin(id)),
                    ..Default::default()
                }
                .into()
            })
            .collect();
        items.push(
            SubMenu {
                label: "Plugins".into(),
                icon_name: "application-x-addon".into(),
                submenu: plugin_items,
                ..Default::default()
            }
            .into(),
        );

        items.push(
            StandardItem {
                label: "Edit config".into(),
                icon_name: "document-edit".into(),
                activate: Box::new(|t: &mut Self| desktop::open(&t.paths.config)),
                ..Default::default()
            }
            .into(),
        );
        items.push(
            StandardItem {
                label: "Open data folder".into(),
                icon_name: "folder".into(),
                activate: Box::new(|t: &mut Self| {
                    let _ = std::fs::create_dir_all(&t.paths.data);
                    desktop::open(&t.paths.data)
                }),
                ..Default::default()
            }
            .into(),
        );
        items.push(MenuItem::Separator);
        items.push(
            CheckmarkItem {
                label: "Start tray at login".into(),
                checked: self.autostart,
                activate: Box::new(|t: &mut Self| {
                    let want = !t.autostart;
                    match desktop::set_autostart(want) {
                        Ok(()) => t.autostart = want,
                        Err(e) => notify::desktop("Ashcord", &format!("{e:#}")),
                    }
                }),
                ..Default::default()
            }
            .into(),
        );
        items.push(
            StandardItem {
                label: match self.proxy {
                    Proxy::Service { active: true } => "Quit tray (service keeps running)".into(),
                    Proxy::Hosted => "Quit Ashcord (stops the proxy)".into(),
                    _ => "Quit".into(),
                },
                icon_name: "application-exit".into(),
                activate: Box::new(|_: &mut Self| std::process::exit(0)),
                ..Default::default()
            }
            .into(),
        );
        items
    }
}

/// Only one tray per user: hold an abstract unix socket for as long as we run.
fn single_instance() -> Option<std::os::unix::net::UnixListener> {
    use std::os::linux::net::SocketAddrExt;
    let user = std::env::var("USER").unwrap_or_default();
    let addr =
        std::os::unix::net::SocketAddr::from_abstract_name(format!("ashcord-tray-{user}")).ok()?;
    std::os::unix::net::UnixListener::bind_addr(&addr).ok()
}

pub async fn run(paths: Paths) -> Result<()> {
    let Some(_lock) = single_instance() else {
        notify::desktop("Ashcord", "Ashcord is already running in the tray.");
        return Ok(());
    };

    let cfg = Config::load_or_init(&paths.config)?;
    let listen = cfg.listen.clone();

    let proxy = if desktop::service_installed() {
        Proxy::Service {
            active: desktop::service_active(),
        }
    } else {
        match proxy::bind(&listen).await {
            Ok(listener) => {
                let app = app::App::new(paths.clone(), cfg.clone(), false)?;
                app.spawn_reloader();
                tracing::info!("Ashcord listening on {listen}");
                tokio::spawn(async move {
                    if let Err(e) = proxy::serve(app, listener).await {
                        tracing::error!("proxy stopped: {e:#}");
                        notify::desktop("Ashcord", &format!("The proxy stopped: {e:#}"));
                    }
                });
                Proxy::Hosted
            }
            Err(e)
                if e.downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::AddrInUse) =>
            {
                tracing::info!("{listen} is in use: assuming another Ashcord is serving it");
                Proxy::Elsewhere
            }
            Err(e) => {
                tracing::error!("listening on {listen}: {e:#}");
                notify::desktop("Ashcord", &format!("Couldn't listen on {listen}: {e:#}"));
                Proxy::Failed(e.to_string())
            }
        }
    };

    let tray = AshTray {
        paths: paths.clone(),
        listen,
        proxy,
        cfg,
        autostart: desktop::autostart_enabled(),
    };
    // Don't fail if no tray host is up yet (e.g. started at login before the panel): register
    // as soon as one appears.
    let handle = tray
        .assume_sni_available(true)
        .spawn()
        .await
        .context("starting the tray icon (is D-Bus running?)")?;

    // Keep the menu in step with changes made elsewhere: the config file, the service, autostart.
    let mtime = |p: &std::path::Path| -> Option<SystemTime> {
        std::fs::metadata(p).and_then(|m| m.modified()).ok()
    };
    let mut last = mtime(&paths.config);
    let mut last_service = None;
    let mut last_autostart = desktop::autostart_enabled();
    loop {
        tokio::time::sleep(Duration::from_secs(2)).await;
        if handle.is_closed() {
            return Ok(());
        }
        let now = mtime(&paths.config);
        let cfg = if now != last {
            last = now;
            Config::load(&paths.config).ok()
        } else {
            None
        };
        let service = if desktop::service_installed() {
            Some(
                tokio::task::spawn_blocking(desktop::service_active)
                    .await
                    .unwrap_or(false),
            )
        } else {
            None
        };
        let autostart = desktop::autostart_enabled();
        if cfg.is_none() && service == last_service && autostart == last_autostart {
            continue;
        }
        last_service = service;
        last_autostart = autostart;
        handle
            .update(move |t| {
                if let Some(c) = cfg {
                    t.cfg = c;
                }
                if let (Some(active), Proxy::Service { .. }) = (service, &t.proxy) {
                    t.proxy = Proxy::Service { active };
                }
                t.autostart = autostart;
            })
            .await;
    }
}
