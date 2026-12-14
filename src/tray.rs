#[cfg(not(any(windows, target_os = "linux")))]
use anyhow::bail;
use anyhow::{Context, Result};

#[cfg(windows)]
mod windows {
    use super::*;
    use std::{
        sync::mpsc::{self, Receiver},
        thread::{self, JoinHandle},
        time::{Duration, Instant},
    };
    use tokio::sync::oneshot;
    use tray_icon::{
        Icon, TrayIcon, TrayIconBuilder,
        menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem},
    };
    use windows_service::service::ServiceState;
    use winit::{
        application::ApplicationHandler,
        event::WindowEvent,
        event_loop::{ActiveEventLoop, ControlFlow, EventLoop},
        window::WindowId,
    };

    pub fn run(paths: crate::config::Paths, launch: Option<Vec<String>>) -> Result<()> {
        let service_controller = crate::service::is_installed()?;
        let initial_status = if service_controller {
            match crate::service::start_service() {
                Ok(()) => {
                    if let Some(args) = launch.as_ref()
                        && let Err(error) = launch_discord(&paths, args)
                    {
                        tracing::error!("starting Discord: {error:#}");
                        format!("Discord launch failed: {error:#}")
                    } else {
                        "Service running".into()
                    }
                }
                Err(error) => {
                    tracing::error!("starting Ashcord service: {error:#}");
                    format!("Service start failed: {error:#}")
                }
            }
        } else {
            "Starting Ashcord...".into()
        };
        run_tray(paths, launch, service_controller, initial_status)
    }

    fn launch_discord(paths: &crate::config::Paths, args: &[String]) -> Result<()> {
        let config = crate::config::Config::load_or_init(&paths.config)?;
        let mut command = crate::launch::command(args, &config.listen)?;
        command.spawn().context("starting Discord")?;
        Ok(())
    }

    fn run_tray(
        paths: crate::config::Paths,
        launch: Option<Vec<String>>,
        service_controller: bool,
        initial_status: String,
    ) -> Result<()> {
        let event_loop = EventLoop::new().context("creating tray event loop")?;
        let status_item = MenuItem::with_id("status", initial_status, false, None);
        let start_item = service_controller
            .then(|| MenuItem::with_id("start-service", "Start service", true, None));
        let stop_item = service_controller
            .then(|| MenuItem::with_id("stop-service", "Stop service", true, None));
        let exit_item = MenuItem::with_id(
            "exit",
            if service_controller {
                "Exit tray (service keeps running)"
            } else {
                "Stop proxy and exit"
            },
            true,
            None,
        );
        let menu = Menu::new();
        menu.append(&status_item)?;
        if let (Some(start), Some(stop)) = (&start_item, &stop_item) {
            menu.append(&PredefinedMenuItem::separator())?;
            menu.append(start)?;
            menu.append(stop)?;
        }
        menu.append(&PredefinedMenuItem::separator())?;
        menu.append(&exit_item)?;

        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let (status_tx, status_rx) = mpsc::channel();
        let worker = if service_controller {
            None
        } else {
            Some(
                thread::Builder::new()
                    .name("ashcord-proxy".into())
                    .spawn(move || {
                        let result = tokio::runtime::Runtime::new()
                            .context("creating Tokio runtime")
                            .and_then(|runtime| {
                                runtime.block_on(crate::run(
                                    paths,
                                    launch,
                                    Some(shutdown_rx),
                                    Some(status_tx.clone()),
                                ))
                            });
                        match result {
                            Ok(()) => {
                                tracing::info!("Ashcord stopped");
                                let _ = status_tx.send("Ashcord stopped".into());
                            }
                            Err(error) => {
                                tracing::error!("proxy stopped: {error:#}");
                                let _ = status_tx.send(format!("Stopped: {error:#}"));
                            }
                        }
                    })
                    .context("starting proxy thread")?,
            )
        };

        let mut app = TrayApp {
            icon: None,
            menu: Some(menu),
            status_item,
            start_item,
            stop_item,
            exit_item,
            status_rx,
            service_controller,
            next_service_poll: Instant::now(),
            shutdown: (!service_controller).then_some(shutdown_tx),
            worker,
            startup_error: None,
        };
        let event_result = event_loop
            .run_app(&mut app)
            .context("running tray event loop");
        app.stop();
        let worker_result = app.worker.take().map(|worker| {
            worker
                .join()
                .map_err(|_| anyhow::anyhow!("proxy thread panicked"))
        });
        event_result?;
        if let Some(result) = worker_result {
            result?;
        }
        if let Some(error) = app.startup_error {
            return Err(error);
        }
        Ok(())
    }

    struct TrayApp {
        icon: Option<TrayIcon>,
        menu: Option<Menu>,
        status_item: MenuItem,
        start_item: Option<MenuItem>,
        stop_item: Option<MenuItem>,
        exit_item: MenuItem,
        status_rx: Receiver<String>,
        service_controller: bool,
        next_service_poll: Instant,
        shutdown: Option<oneshot::Sender<()>>,
        worker: Option<JoinHandle<()>>,
        startup_error: Option<anyhow::Error>,
    }

    impl TrayApp {
        fn stop(&mut self) {
            if let Some(shutdown) = self.shutdown.take() {
                let _ = shutdown.send(());
            }
        }

        fn show_status(&self, status: &str) {
            let label: String = status.chars().take(64).collect();
            self.status_item.set_text(label);
        }

        fn refresh_service_status(&mut self) {
            match crate::service::status() {
                Ok(Some(state)) => {
                    let label = match state {
                        ServiceState::Running => "Service running",
                        ServiceState::Stopped => "Service stopped",
                        ServiceState::StartPending => "Service starting...",
                        ServiceState::StopPending => "Service stopping...",
                        ServiceState::Paused => "Service paused",
                        ServiceState::ContinuePending => "Service resuming...",
                        ServiceState::PausePending => "Service pausing...",
                    };
                    self.show_status(label);
                    if let Some(start) = &self.start_item {
                        start.set_enabled(state == ServiceState::Stopped);
                    }
                    if let Some(stop) = &self.stop_item {
                        stop.set_enabled(state == ServiceState::Running);
                    }
                }
                Ok(None) => self.show_status("Service is not installed"),
                Err(error) => self.show_status(&format!("Service status failed: {error:#}")),
            }
        }

        fn handle_service_action(&self, event: &MenuEvent) {
            if self
                .start_item
                .as_ref()
                .is_some_and(|item| event.id == item.id().clone())
            {
                self.show_status("Starting service...");
                if let Err(error) = crate::service::request_start() {
                    tracing::error!("starting Ashcord service: {error:#}");
                    self.show_status(&format!("Start failed: {error:#}"));
                }
            } else if self
                .stop_item
                .as_ref()
                .is_some_and(|item| event.id == item.id().clone())
            {
                self.show_status("Stopping service...");
                if let Err(error) = crate::service::request_stop() {
                    tracing::error!("stopping Ashcord service: {error:#}");
                    self.show_status(&format!("Stop failed: {error:#}"));
                }
            }
        }
    }

    impl ApplicationHandler for TrayApp {
        fn window_event(
            &mut self,
            _event_loop: &ActiveEventLoop,
            _window_id: WindowId,
            _event: WindowEvent,
        ) {
        }

        fn resumed(&mut self, event_loop: &ActiveEventLoop) {
            if self.icon.is_some() {
                return;
            }
            match TrayIconBuilder::new()
                .with_tooltip("Ashcord proxy")
                .with_icon(icon())
                .with_menu(Box::new(
                    self.menu.take().expect("tray menu is created once"),
                ))
                .build()
            {
                Ok(icon) => self.icon = Some(icon),
                Err(error) => {
                    self.startup_error = Some(error.into());
                    event_loop.exit();
                }
            }
        }

        fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
            while let Ok(status) = self.status_rx.try_recv() {
                self.show_status(&status);
            }
            while let Ok(event) = MenuEvent::receiver().try_recv() {
                if event.id == self.exit_item.id().clone() {
                    event_loop.exit();
                } else if self.service_controller {
                    self.handle_service_action(&event);
                }
            }
            if self.service_controller && Instant::now() >= self.next_service_poll {
                self.refresh_service_status();
                self.next_service_poll = Instant::now() + Duration::from_secs(1);
            }
            event_loop.set_control_flow(ControlFlow::WaitUntil(
                Instant::now() + Duration::from_millis(250),
            ));
        }
    }

    fn icon() -> Icon {
        const SIZE: usize = 32;
        let mut rgba = vec![0; SIZE * SIZE * 4];
        for y in 0..SIZE {
            for x in 0..SIZE {
                let dx = x as i32 - 15;
                let dy = y as i32 - 15;
                if dx * dx + dy * dy <= 225 {
                    let i = (y * SIZE + x) * 4;
                    rgba[i..i + 4].copy_from_slice(&[99, 82, 220, 255]);
                }
            }
        }
        for y in 9..23 {
            let x = if y < 16 { 12 } else { 16 };
            let i = (y * SIZE + x) * 4;
            rgba[i..i + 8].copy_from_slice(&[255, 255, 255, 255, 255, 255, 255, 255]);
        }
        Icon::from_rgba(rgba, SIZE as u32, SIZE as u32).expect("valid tray icon")
    }
}

#[cfg(windows)]
pub fn run(paths: crate::config::Paths, launch: Option<Vec<String>>) -> Result<()> {
    windows::run(paths, launch)
}

/// Linux: a StatusNotifierItem tray icon (see `tray_linux`). `launch` is only passed on Windows.
#[cfg(target_os = "linux")]
pub fn run(paths: crate::config::Paths, _launch: Option<Vec<String>>) -> Result<()> {
    tokio::runtime::Runtime::new()
        .context("starting the async runtime")?
        .block_on(crate::tray_linux::run(paths))
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn run(_paths: crate::config::Paths, _launch: Option<Vec<String>>) -> Result<()> {
    bail!("the system tray mode is currently available only on Windows and Linux")
}
