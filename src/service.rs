use anyhow::{Result, bail};

#[cfg(windows)]
mod windows {
    use super::*;
    use crate::{ServiceCmd, ca, config::Paths};
    use anyhow::{Context, anyhow};
    use std::{
        ffi::{OsStr, OsString},
        path::{Path, PathBuf},
        process::Command,
        sync::{Arc, Mutex, OnceLock, mpsc},
        thread,
        time::{Duration, Instant, SystemTime},
    };
    use windows_service::{
        service::{
            Service, ServiceAccess, ServiceControl, ServiceControlAccept, ServiceErrorControl,
            ServiceExitCode, ServiceInfo, ServiceStartType, ServiceState, ServiceStatus,
            ServiceType,
        },
        service_control_handler::{self, ServiceControlHandlerResult},
        service_dispatcher,
        service_manager::{ServiceManager, ServiceManagerAccess},
    };

    const SERVICE_NAME: &str = "AshcordProxy";
    const SERVICE_DISPLAY_NAME: &str = "Ashcord Discord Proxy";
    const INSTALL_DIR_NAME: &str = "Ashcord";
    const SERVICE_EXE_NAME: &str = "ashcord-service.exe";
    const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
    const RUN_VALUE: &str = "AshcordTray";
    const MACHINE_KEY: &str = "Software\\Ashcord\\Service";
    /// Per-service virtual account: only this service runs with its SID.
    const SERVICE_ACCOUNT: &str = "NT SERVICE\\AshcordProxy";
    /// LocalService, used by earlier versions; its access is removed on install and uninstall.
    const LEGACY_LOCAL_SERVICE_SID: &str = "*S-1-5-19";
    static SERVICE_PATHS: OnceLock<Paths> = OnceLock::new();

    pub fn handle(command: ServiceCmd, paths: &Paths) -> Result<()> {
        match command {
            ServiceCmd::Install {
                auto_start,
                tray_at_logon,
            } => install(paths, auto_start, tray_at_logon),
            ServiceCmd::Uninstall => uninstall(paths),
            ServiceCmd::Start => {
                start_service()?;
                println!("Ashcord service is running.");
                Ok(())
            }
            ServiceCmd::Stop => {
                stop_service()?;
                println!("Ashcord service is stopped.");
                Ok(())
            }
            ServiceCmd::Status => {
                match status()? {
                    Some(state) => println!("Ashcord service: {state:?}"),
                    None => println!("Ashcord service is not installed"),
                }
                Ok(())
            }
            ServiceCmd::Run { config, data } => run(Paths { config, data }),
        }
    }

    pub fn is_installed() -> Result<bool> {
        Ok(open_service(ServiceAccess::QUERY_STATUS)?.is_some())
    }

    pub fn request_start() -> Result<()> {
        let service = open_service(ServiceAccess::QUERY_STATUS | ServiceAccess::START)?
            .context("Ashcord service is not installed")?;
        match service.query_status()?.current_state {
            ServiceState::Running | ServiceState::StartPending => Ok(()),
            ServiceState::Stopped => service
                .start(&[] as &[&OsStr])
                .context("starting Ashcord service"),
            state => bail!("cannot start Ashcord service while it is {state:?}"),
        }
    }

    pub fn request_stop() -> Result<()> {
        let service = open_service(ServiceAccess::QUERY_STATUS | ServiceAccess::STOP)?
            .context("Ashcord service is not installed")?;
        match service.query_status()?.current_state {
            ServiceState::Stopped | ServiceState::StopPending => Ok(()),
            ServiceState::Running => {
                service.stop().context("stopping Ashcord service")?;
                Ok(())
            }
            state => bail!("cannot stop Ashcord service while it is {state:?}"),
        }
    }

    pub fn status() -> Result<Option<ServiceState>> {
        let Some(service) = open_service(ServiceAccess::QUERY_STATUS)? else {
            return Ok(None);
        };
        Ok(Some(service.query_status()?.current_state))
    }

    fn install(paths: &Paths, auto_start: bool, tray_at_logon: bool) -> Result<()> {
        if is_installed()? {
            bail!("Ashcord service is already installed");
        }

        crate::config::Config::load_or_init(&paths.config)?;
        ca::Authority::load_or_create(&paths.data)?;
        let paths = Paths {
            config: absolute_path(&paths.config)?,
            data: absolute_path(&paths.data)?,
        };

        let install_dir = program_files_dir()?.join(INSTALL_DIR_NAME);
        std::fs::create_dir_all(&install_dir)
            .with_context(|| format!("creating {}", install_dir.display()))?;
        let service_exe = install_dir.join(SERVICE_EXE_NAME);
        let current_exe = std::env::current_exe().context("locating Ashcord executable")?;
        std::fs::copy(&current_exe, &service_exe).with_context(|| {
            format!("installing service executable at {}", service_exe.display())
        })?;

        let permission_paths = permission_paths(&paths);

        let manager = match service_manager(
            ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE,
        ) {
            Ok(manager) => manager,
            Err(error) => {
                let rollback = rollback_install(&service_exe);
                return match rollback {
                    Ok(()) => Err(error),
                    Err(rollback_error) => Err(anyhow!(
                        "connecting to the service manager failed: {error:#}; installation cleanup also failed: {rollback_error:#}"
                    )),
                };
            }
        };
        let info = ServiceInfo {
            name: SERVICE_NAME.into(),
            display_name: SERVICE_DISPLAY_NAME.into(),
            service_type: ServiceType::OWN_PROCESS,
            start_type: if auto_start {
                ServiceStartType::AutoStart
            } else {
                ServiceStartType::OnDemand
            },
            error_control: ServiceErrorControl::Normal,
            executable_path: service_exe.clone(),
            launch_arguments: vec![
                "service".into(),
                "run".into(),
                "--config".into(),
                paths.config.as_os_str().to_owned(),
                "--data".into(),
                paths.data.as_os_str().to_owned(),
            ],
            dependencies: vec![],
            account_name: Some(SERVICE_ACCOUNT.into()),
            account_password: None,
        };
        let service = match manager.create_service(&info, ServiceAccess::ALL_ACCESS) {
            Ok(service) => service,
            Err(error) => {
                let rollback = rollback_install(&service_exe);
                return match rollback {
                    Ok(()) => Err(error).context("registering Ashcord service"),
                    Err(rollback_error) => Err(anyhow!(
                        "registering Ashcord service failed: {error}; installation cleanup also failed: {rollback_error:#}"
                    )),
                };
            }
        };
        // The virtual account's SID only resolves once the service exists, so folder access
        // is granted after registration and the registration is rolled back if that fails.
        for path in &permission_paths {
            if let Err(error) = grant_service_access(path) {
                let error =
                    error.context(format!("granting the service access to {}", path.display()));
                let rollback =
                    rollback_registered_install(service, &manager, &service_exe, &permission_paths);
                return match rollback {
                    Ok(()) => Err(error),
                    Err(rollback_error) => Err(anyhow!(
                        "{error:#}; installation cleanup also failed: {rollback_error:#}"
                    )),
                };
            }
        }
        service
            .set_description("Local Discord proxy for Ashcord plugins")
            .context("service is registered, but setting its description failed")?;
        drop(service);

        grant_current_user_control()
            .context("service is registered, but granting this user start/stop access failed")?;
        if tray_at_logon {
            add_tray_startup(&service_exe, &paths).context(
                "service is registered, but tray sign-in startup could not be configured",
            )?;
        }
        save_installed_paths(&paths)
            .context("service is registered, but its uninstall paths could not be saved")?;
        start_service().context("service is installed, but could not be started")?;
        let shortcut = create_desktop_shortcut(&service_exe)
            .context("service is running, but its desktop shortcut could not be created")?;
        println!(
            "Ashcord service installed and started{}.",
            if auto_start {
                " (automatic at Windows startup)"
            } else {
                " (manual startup)"
            }
        );
        println!(
            "Discord with Ashcord shortcut created at {}.",
            shortcut.display()
        );
        if tray_at_logon {
            println!("The tray controller will start when this user signs in.");
        }
        Ok(())
    }

    fn create_desktop_shortcut(executable: &Path) -> Result<PathBuf> {
        const SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
try {
    $shell = New-Object -ComObject WScript.Shell
    $shortcut = $shell.CreateShortcut($env:ASHCORD_SHORTCUT_PATH)
    $shortcut.TargetPath = $env:ASHCORD_SHORTCUT_TARGET
    $shortcut.Arguments = 'launch'
    $shortcut.WorkingDirectory = Split-Path -Parent $env:ASHCORD_SHORTCUT_TARGET
    $shortcut.Description = 'Launch Discord through Ashcord'
    $shortcut.IconLocation = "$($env:ASHCORD_SHORTCUT_ICON),0"
    $shortcut.Save()
} catch {
    [Console]::Error.WriteLine($_.ToString())
    exit 1
}
"#;

        let desktop = dirs::desktop_dir().context("locating this user's Desktop")?;
        let shortcut = desktop.join("Discord with Ashcord.lnk");
        let icon = discord_icon_path()?.unwrap_or_else(|| executable.to_path_buf());
        let output = Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", SCRIPT])
            .env("ASHCORD_SHORTCUT_PATH", &shortcut)
            .env("ASHCORD_SHORTCUT_TARGET", executable)
            .env("ASHCORD_SHORTCUT_ICON", icon)
            .output()
            .context("starting PowerShell to create the desktop shortcut")?;
        if !output.status.success() {
            let detail = String::from_utf8_lossy(&output.stderr);
            bail!(
                "PowerShell could not create the desktop shortcut: {}",
                detail.trim()
            );
        }
        Ok(shortcut)
    }

    fn discord_icon_path() -> Result<Option<PathBuf>> {
        let Some(local_data) = dirs::data_local_dir() else {
            return Ok(None);
        };
        for (folder, executable) in [
            ("Discord", "Discord.exe"),
            ("DiscordCanary", "DiscordCanary.exe"),
            ("DiscordPTB", "DiscordPTB.exe"),
        ] {
            let install_dir = local_data.join(folder);
            let entries = match std::fs::read_dir(&install_dir) {
                Ok(entries) => entries,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("reading {}", install_dir.display()));
                }
            };
            let mut latest: Option<(SystemTime, PathBuf)> = None;
            for entry in entries {
                let entry = entry.with_context(|| format!("reading {}", install_dir.display()))?;
                if !entry.file_type()?.is_dir()
                    || !entry.file_name().to_string_lossy().starts_with("app-")
                {
                    continue;
                }
                let path = entry.path().join(executable);
                if !path.is_file() {
                    continue;
                }
                let modified = path
                    .metadata()
                    .with_context(|| format!("reading {}", path.display()))?
                    .modified()
                    .with_context(|| format!("reading modification time for {}", path.display()))?;
                if latest
                    .as_ref()
                    .is_none_or(|(latest_modified, _)| modified > *latest_modified)
                {
                    latest = Some((modified, path));
                }
            }
            if let Some((_, path)) = latest {
                return Ok(Some(path));
            }
        }
        Ok(None)
    }

    fn uninstall(paths: &Paths) -> Result<()> {
        let paths = installed_paths(paths)?;
        let manager = service_manager(ServiceManagerAccess::CONNECT)?;
        if let Some(service) =
            open_service(ServiceAccess::QUERY_STATUS | ServiceAccess::STOP | ServiceAccess::DELETE)?
        {
            let mut state = service.query_status()?.current_state;
            if state == ServiceState::StartPending {
                wait_for_state(&service, ServiceState::Running, Duration::from_secs(30))?;
                state = ServiceState::Running;
            } else if state == ServiceState::StopPending {
                wait_for_state(&service, ServiceState::Stopped, Duration::from_secs(30))?;
                state = ServiceState::Stopped;
            }
            if state != ServiceState::Stopped {
                service.stop().context("stopping Ashcord service")?;
                wait_for_state(&service, ServiceState::Stopped, Duration::from_secs(30))?;
            }
            for path in &permission_paths(&paths) {
                remove_service_access(path)
                    .with_context(|| format!("removing service access from {}", path.display()))?;
            }
            service
                .delete()
                .context("removing Ashcord service registration")?;
            drop(service);
            wait_for_removal(&manager, Duration::from_secs(10))?;
        }

        remove_tray_startup()?;
        for path in &permission_paths(&paths) {
            remove_legacy_access(path)
                .with_context(|| format!("removing LocalService access from {}", path.display()))?;
        }
        remove_installed_paths()?;

        let service_exe = program_files_dir()?
            .join(INSTALL_DIR_NAME)
            .join(SERVICE_EXE_NAME);
        if std::env::current_exe().ok().as_deref() == Some(service_exe.as_path()) {
            println!(
                "Service removed. Close this process, then delete {}.",
                service_exe.display()
            );
        } else if service_exe.exists() {
            std::fs::remove_file(&service_exe)
                .with_context(|| format!("removing {}", service_exe.display()))?;
            println!("Ashcord service removed.");
        } else {
            println!("Ashcord service is not installed.");
        }
        Ok(())
    }

    fn rollback_registered_install(
        service: Service,
        manager: &ServiceManager,
        service_exe: &Path,
        permission_paths: &[PathBuf],
    ) -> Result<()> {
        for path in permission_paths {
            remove_service_access(path)
                .with_context(|| format!("removing service access from {}", path.display()))?;
        }
        service
            .delete()
            .context("removing Ashcord service registration")?;
        drop(service);
        wait_for_removal(manager, Duration::from_secs(10))?;
        rollback_install(service_exe)
    }

    fn rollback_install(service_exe: &Path) -> Result<()> {
        if service_exe.exists() {
            std::fs::remove_file(service_exe)
                .with_context(|| format!("removing {}", service_exe.display()))?;
        }
        Ok(())
    }

    fn permission_paths(paths: &Paths) -> Vec<PathBuf> {
        let mut result = vec![paths.data.clone()];
        if let Some(config_dir) = paths.config.parent()
            && !result.contains(&config_dir.to_path_buf())
        {
            result.push(config_dir.to_path_buf());
        }
        result
    }

    fn absolute_path(path: &Path) -> Result<PathBuf> {
        if path.is_absolute() {
            Ok(path.to_path_buf())
        } else {
            Ok(std::env::current_dir()?.join(path))
        }
    }

    /// Grants the service's own virtual account Modify on `path` and drops any LocalService
    /// access left by earlier versions, so no other service can read the CA key.
    fn grant_service_access(path: &Path) -> Result<()> {
        if !path.exists() {
            bail!("service data path does not exist: {}", path.display());
        }
        remove_legacy_access(path)?;
        let grant = format!("{SERVICE_ACCOUNT}:(OI)(CI)M");
        run_icacls(path, &["/grant", &grant, "/T", "/C"])
    }

    /// Removes the service account's access. Must run while the service is still registered,
    /// because `NT SERVICE\AshcordProxy` only resolves to a SID while it exists.
    fn remove_service_access(path: &Path) -> Result<()> {
        if !path.exists() {
            return Ok(());
        }
        run_icacls(
            path,
            &[
                "/remove:g",
                SERVICE_ACCOUNT,
                LEGACY_LOCAL_SERVICE_SID,
                "/T",
                "/C",
            ],
        )
    }

    fn remove_legacy_access(path: &Path) -> Result<()> {
        if !path.exists() {
            return Ok(());
        }
        run_icacls(path, &["/remove:g", LEGACY_LOCAL_SERVICE_SID, "/T", "/C"])
    }

    fn run_icacls(path: &Path, args: &[&str]) -> Result<()> {
        let output = Command::new("icacls")
            .arg(path)
            .args(args)
            .output()
            .with_context(|| format!("running icacls for {}", path.display()))?;
        if !output.status.success() {
            bail!(
                "icacls failed for {}: {}",
                path.display(),
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(())
    }

    fn grant_current_user_control() -> Result<()> {
        let output = Command::new("whoami.exe")
            .args(["/user", "/fo", "csv", "/nh"])
            .output()
            .context("getting the current Windows user SID")?;
        if !output.status.success() {
            bail!(
                "whoami failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        let text = String::from_utf8_lossy(&output.stdout);
        let sid = text
            .split('"')
            .find(|part| {
                part.starts_with("S-1-")
                    && part.strip_prefix("S-1-").is_some_and(|tail| {
                        tail.split('-').all(|segment| {
                            !segment.is_empty() && segment.chars().all(|ch| ch.is_ascii_digit())
                        })
                    })
            })
            .context("whoami did not return a valid user SID")?;

        let output = Command::new("sc.exe")
            .args(["sdshow", SERVICE_NAME])
            .output()
            .context("reading Ashcord service permissions")?;
        if !output.status.success() {
            bail!(
                "sc sdshow failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        let sddl_output = String::from_utf8_lossy(&output.stdout);
        let sddl = sddl_output
            .lines()
            .find(|line| line.trim_start().starts_with("D:"))
            .context("sc sdshow did not return a service security descriptor")?
            .trim()
            .to_owned();
        let sddl = add_user_start_stop_ace(&sddl, sid)?;
        let output = Command::new("sc.exe")
            .args(["sdset", SERVICE_NAME, &sddl])
            .output()
            .context("granting the current user service status/start/stop permissions")?;
        if !output.status.success() {
            bail!(
                "sc sdset failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(())
    }

    fn add_tray_startup(executable: &Path, paths: &Paths) -> Result<()> {
        use winreg::{RegKey, enums::HKEY_CURRENT_USER};
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let (key, _) = hkcu
            .create_subkey(RUN_KEY)
            .context("opening this user's startup registry key")?;
        let command = format!(
            "\"{}\" tray --config \"{}\" --data \"{}\"",
            executable.display(),
            paths.config.display(),
            paths.data.display()
        );
        key.set_value(RUN_VALUE, &command)
            .context("adding Ashcord tray controller to sign-in startup")
    }

    fn save_installed_paths(paths: &Paths) -> Result<()> {
        use winreg::{RegKey, enums::HKEY_LOCAL_MACHINE};
        let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
        let (key, _) = hklm
            .create_subkey(MACHINE_KEY)
            .context("creating the Ashcord service registry key")?;
        key.set_value("ConfigPath", &paths.config.display().to_string())
            .context("saving the service config path")?;
        key.set_value("DataPath", &paths.data.display().to_string())
            .context("saving the service data path")
    }

    fn installed_paths(fallback: &Paths) -> Result<Paths> {
        use winreg::{RegKey, enums::HKEY_LOCAL_MACHINE};
        let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
        let key = match hklm.open_subkey(MACHINE_KEY) {
            Ok(key) => key,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(fallback.clone());
            }
            Err(error) => return Err(error).context("reading Ashcord service configuration"),
        };
        Ok(Paths {
            config: PathBuf::from(
                key.get_value::<String, _>("ConfigPath")
                    .context("reading the installed service config path")?,
            ),
            data: PathBuf::from(
                key.get_value::<String, _>("DataPath")
                    .context("reading the installed service data path")?,
            ),
        })
    }

    fn remove_installed_paths() -> Result<()> {
        use winreg::{RegKey, enums::HKEY_LOCAL_MACHINE};
        let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
        match hklm.delete_subkey_all(MACHINE_KEY) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error).context("removing Ashcord service registry settings"),
        }
    }

    fn remove_tray_startup() -> Result<()> {
        use winreg::{RegKey, enums::HKEY_CURRENT_USER};
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let key = match hkcu.open_subkey_with_flags(RUN_KEY, winreg::enums::KEY_WRITE) {
            Ok(key) => key,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error).context("opening this user's startup registry key"),
        };
        match key.delete_value(RUN_VALUE) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error).context("removing Ashcord tray controller from startup"),
        }
    }

    fn program_files_dir() -> Result<PathBuf> {
        use winreg::{RegKey, enums::HKEY_LOCAL_MACHINE};
        let value: String = RegKey::predef(HKEY_LOCAL_MACHINE)
            .open_subkey("SOFTWARE\\Microsoft\\Windows\\CurrentVersion")
            .context("reading Windows Program Files location")?
            .get_value("ProgramFilesDir")
            .context("Windows Program Files directory is unavailable")?;
        Ok(PathBuf::from(value))
    }

    fn service_manager(access: ServiceManagerAccess) -> Result<ServiceManager> {
        ServiceManager::local_computer(None::<&OsStr>, access)
            .context("connecting to Windows Service Control Manager")
    }

    fn open_service(access: ServiceAccess) -> Result<Option<Service>> {
        let manager = service_manager(ServiceManagerAccess::CONNECT)?;
        match manager.open_service(SERVICE_NAME, access) {
            Ok(service) => Ok(Some(service)),
            Err(windows_service::Error::Winapi(error)) if error.raw_os_error() == Some(1060) => {
                Ok(None)
            }
            Err(error) => Err(error).context("opening Ashcord service"),
        }
    }

    pub fn start_service() -> Result<()> {
        let service = open_service(ServiceAccess::QUERY_STATUS | ServiceAccess::START)?
            .context("Ashcord service is not installed")?;
        match service.query_status()?.current_state {
            ServiceState::Running => Ok(()),
            ServiceState::StartPending => {
                wait_for_state(&service, ServiceState::Running, Duration::from_secs(30))
            }
            ServiceState::Stopped => {
                service
                    .start(&[] as &[&OsStr])
                    .context("starting Ashcord service")?;
                wait_for_state(&service, ServiceState::Running, Duration::from_secs(30))
            }
            ServiceState::StopPending => {
                wait_for_state(&service, ServiceState::Stopped, Duration::from_secs(30))?;
                service
                    .start(&[] as &[&OsStr])
                    .context("starting Ashcord service")?;
                wait_for_state(&service, ServiceState::Running, Duration::from_secs(30))
            }
            state => bail!("cannot start Ashcord service while it is {state:?}"),
        }
    }

    fn stop_service() -> Result<()> {
        let service = open_service(ServiceAccess::QUERY_STATUS | ServiceAccess::STOP)?
            .context("Ashcord service is not installed")?;
        match service.query_status()?.current_state {
            ServiceState::Stopped => Ok(()),
            ServiceState::StopPending => {
                wait_for_state(&service, ServiceState::Stopped, Duration::from_secs(30))
            }
            _ => {
                service.stop().context("stopping Ashcord service")?;
                wait_for_state(&service, ServiceState::Stopped, Duration::from_secs(30))
            }
        }
    }

    fn wait_for_state(service: &Service, expected: ServiceState, timeout: Duration) -> Result<()> {
        let start = Instant::now();
        loop {
            let current = service.query_status()?.current_state;
            if current == expected {
                return Ok(());
            }
            if start.elapsed() >= timeout {
                bail!("Ashcord service did not reach {expected:?}; current state is {current:?}");
            }
            thread::sleep(Duration::from_millis(200));
        }
    }

    fn wait_for_removal(manager: &ServiceManager, timeout: Duration) -> Result<()> {
        let start = Instant::now();
        loop {
            match manager.open_service(SERVICE_NAME, ServiceAccess::QUERY_STATUS) {
                Err(windows_service::Error::Winapi(error))
                    if error.raw_os_error() == Some(1060) =>
                {
                    return Ok(());
                }
                Err(windows_service::Error::Winapi(error))
                    if error.raw_os_error() == Some(1072) =>
                {
                    if start.elapsed() >= timeout {
                        bail!("Ashcord service is still marked for removal");
                    }
                    thread::sleep(Duration::from_millis(200));
                }
                Ok(_) if start.elapsed() >= timeout => {
                    bail!("Ashcord service is marked for removal but has not disappeared yet")
                }
                Ok(_) => thread::sleep(Duration::from_millis(200)),
                Err(error) => return Err(error).context("waiting for Ashcord service removal"),
            }
        }
    }

    fn run(paths: Paths) -> Result<()> {
        SERVICE_PATHS
            .set(paths)
            .map_err(|_| anyhow!("service paths were initialized more than once"))?;
        service_dispatcher::start(SERVICE_NAME, ffi_service_main)
            .context("starting Windows service dispatcher")
    }

    windows_service::define_windows_service!(ffi_service_main, service_main);

    fn service_main(_arguments: Vec<OsString>) {
        if let Err(error) = run_service() {
            tracing::error!("Ashcord service failed: {error:#}");
        }
    }

    fn run_service() -> Result<()> {
        let paths = SERVICE_PATHS
            .get()
            .context("service configuration paths were not initialized")?
            .clone();
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        let shutdown_tx = Arc::new(Mutex::new(Some(shutdown_tx)));
        let status_handle_ref = Arc::new(Mutex::new(
            None::<windows_service::service_control_handler::ServiceStatusHandle>,
        ));
        let handler_shutdown = shutdown_tx.clone();
        let handler_status = status_handle_ref.clone();
        let status_handle =
            service_control_handler::register(SERVICE_NAME, move |event| match event {
                ServiceControl::Stop | ServiceControl::Shutdown => {
                    match handler_status.lock() {
                        Ok(status) => {
                            if let Some(status) = status.as_ref()
                                && let Err(error) = status.set_service_status(service_status(
                                    ServiceState::StopPending,
                                    ServiceExitCode::Win32(0),
                                ))
                            {
                                tracing::error!("reporting stop pending failed: {error}");
                            }
                        }
                        Err(error) => {
                            tracing::error!("service status handle lock failed: {error}");
                        }
                    }
                    match handler_shutdown.lock() {
                        Ok(mut shutdown) => {
                            if let Some(shutdown) = shutdown.take()
                                && shutdown.send(()).is_err()
                            {
                                tracing::warn!("proxy worker has already stopped");
                            }
                        }
                        Err(error) => {
                            tracing::error!("service shutdown signal lock failed: {error}");
                        }
                    }
                    ServiceControlHandlerResult::NoError
                }
                ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
                _ => ServiceControlHandlerResult::NotImplemented,
            })?;
        *status_handle_ref
            .lock()
            .map_err(|error| anyhow!("service status handle lock failed: {error}"))? =
            Some(status_handle);
        status_handle.set_service_status(service_status(
            ServiceState::StartPending,
            ServiceExitCode::Win32(0),
        ))?;

        let (started_tx, started_rx) = mpsc::channel();
        let worker_shutdown = shutdown_rx;
        let worker = thread::Builder::new()
            .name("ashcord-service-proxy".into())
            .spawn(move || {
                let result = tokio::runtime::Runtime::new()
                    .context("creating Tokio runtime")
                    .and_then(|runtime| {
                        runtime.block_on(crate::run(
                            paths,
                            None,
                            Some(worker_shutdown),
                            Some(started_tx),
                        ))
                    });
                if let Err(error) = &result {
                    tracing::error!("proxy service failed: {error:#}");
                }
                result
            })
            .context("starting proxy service worker")?;

        if let Err(error) = started_rx.recv_timeout(Duration::from_secs(30)) {
            match shutdown_tx.lock() {
                Ok(mut shutdown) => {
                    if let Some(shutdown) = shutdown.take() {
                        let _ = shutdown.send(());
                    }
                }
                Err(lock_error) => {
                    tracing::error!("service shutdown signal lock failed: {lock_error}");
                }
            }
            let worker_result = worker.join();
            let exit_code = if matches!(&worker_result, Ok(Ok(()))) {
                0
            } else {
                1
            };
            status_handle.set_service_status(service_status(
                ServiceState::Stopped,
                ServiceExitCode::Win32(exit_code),
            ))?;
            return match worker_result {
                Ok(Ok(())) => Err(anyhow!("proxy failed to start: {error}")),
                Ok(Err(worker_error)) => Err(anyhow!(
                    "proxy failed to start ({error}); worker error: {worker_error:#}"
                )),
                Err(_) => Err(anyhow!(
                    "proxy failed to start ({error}); worker thread panicked"
                )),
            };
        }

        status_handle.set_service_status(service_status(
            ServiceState::Running,
            ServiceExitCode::Win32(0),
        ))?;
        let worker_result = worker
            .join()
            .map_err(|_| anyhow!("proxy service worker panicked"))?;
        let exit_code = if worker_result.is_ok() { 0 } else { 1 };
        status_handle.set_service_status(service_status(
            ServiceState::Stopped,
            ServiceExitCode::Win32(exit_code),
        ))?;
        worker_result
    }

    fn service_status(state: ServiceState, exit_code: ServiceExitCode) -> ServiceStatus {
        let pending = matches!(
            state,
            ServiceState::StartPending | ServiceState::StopPending
        );
        ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: state,
            controls_accepted: if state == ServiceState::Running {
                ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN
            } else {
                ServiceControlAccept::empty()
            },
            exit_code,
            checkpoint: u32::from(pending),
            wait_hint: if pending {
                Duration::from_secs(30)
            } else {
                Duration::default()
            },
            process_id: None,
        }
    }

    fn add_user_start_stop_ace(sddl: &str, sid: &str) -> Result<String> {
        let valid_sid = sid.strip_prefix("S-1-").is_some_and(|tail| {
            tail.split('-')
                .all(|segment| !segment.is_empty() && segment.chars().all(|c| c.is_ascii_digit()))
        });
        if !valid_sid {
            bail!("invalid Windows user SID: {sid}");
        }
        let dacl_start = sddl.find("D:").context("security descriptor has no DACL")?;
        let dacl_end = sddl[dacl_start + 2..]
            .find("S:")
            .map(|offset| dacl_start + 2 + offset)
            .unwrap_or(sddl.len());
        let dacl = &sddl[dacl_start..dacl_end];
        if dacl.contains(&format!("LCRPWP;;;{sid})")) {
            return Ok(sddl.to_owned());
        }
        let mut updated = sddl.to_owned();
        updated.insert_str(dacl_end, &format!("(A;;LCRPWP;;;{sid})"));
        Ok(updated)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn service_control_ace_is_added_before_audit_acl() {
            let sddl = "D:(A;;CCLCSWLOCRRC;;;AU)S:(AU;FA;0x1;;;WD)";
            let updated = add_user_start_stop_ace(sddl, "S-1-5-21-1-2-3-1000").unwrap();
            assert_eq!(
                updated,
                "D:(A;;CCLCSWLOCRRC;;;AU)(A;;LCRPWP;;;S-1-5-21-1-2-3-1000)S:(AU;FA;0x1;;;WD)"
            );
            assert_eq!(
                add_user_start_stop_ace(&updated, "S-1-5-21-1-2-3-1000").unwrap(),
                updated
            );
            assert!(add_user_start_stop_ace(sddl, "invalid").is_err());
        }
    }
}

#[cfg(windows)]
pub use windows::{handle, is_installed, request_start, request_stop, start_service, status};

/// Linux: a systemd user service running `ashcord run` (see `desktop`).
#[cfg(target_os = "linux")]
pub fn handle(command: crate::ServiceCmd, _paths: &crate::config::Paths) -> Result<()> {
    use crate::ServiceCmd;
    use crate::desktop;
    match command {
        ServiceCmd::Install {
            auto_start,
            tray_at_logon,
        } => desktop::service_install(auto_start, tray_at_logon),
        ServiceCmd::Uninstall => desktop::service_uninstall(),
        ServiceCmd::Start => desktop::service_start(),
        ServiceCmd::Stop => desktop::service_stop(),
        ServiceCmd::Status => desktop::service_status(),
        ServiceCmd::Run { .. } => {
            bail!("`service run` is used by the Windows service; systemd runs `ashcord run`")
        }
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn handle(_command: crate::ServiceCmd, _paths: &crate::config::Paths) -> Result<()> {
    bail!("service management is available only on Windows and Linux")
}
