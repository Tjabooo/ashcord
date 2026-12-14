//! Linux desktop integration: an app-menu entry and login autostart for the tray, and the systemd
//! user service behind `ashcord service` on Linux (the Windows service lives in `service`).

use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub const UNIT: &str = "ashcord.service";

/// The disc colour while the proxy is up.
pub const ACTIVE: [u8; 3] = [0xF2, 0x6B, 0x3A];
/// The disc colour while it isn't.
pub const INACTIVE: [u8; 3] = [0x80, 0x84, 0x8E];

fn home_config() -> PathBuf {
    dirs::config_dir().unwrap_or_else(|| PathBuf::from("."))
}

fn home_data() -> PathBuf {
    dirs::data_dir().unwrap_or_else(|| PathBuf::from("."))
}

pub fn menu_entry_path() -> PathBuf {
    home_data().join("applications").join("ashcord.desktop")
}

pub fn autostart_path() -> PathBuf {
    home_config().join("autostart").join("ashcord.desktop")
}

pub fn icon_path() -> PathBuf {
    home_data().join("icons/hicolor/scalable/apps/ashcord.svg")
}

pub fn unit_path() -> PathBuf {
    home_config().join("systemd").join("user").join(UNIT)
}

fn exe() -> Result<PathBuf> {
    std::env::current_exe().context("finding the ashcord binary")
}

/// Quote one argument for a desktop entry's `Exec=` line.
fn exec_quote(p: &Path) -> String {
    let s = p.display().to_string();
    if s.chars()
        .all(|c| c.is_ascii_alphanumeric() || "/-_.+".contains(c))
    {
        return s;
    }
    let escaped = s
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('`', "\\`")
        .replace('$', "\\$");
    format!("\"{}\"", escaped.replace('%', "%%"))
}

fn desktop_entry(autostart: bool) -> Result<String> {
    let mut s = format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=Ashcord\n\
         GenericName=Discord plugins\n\
         Comment=Vencord-style plugins for Discord, through a local proxy\n\
         Exec={} tray\n\
         Icon=ashcord\n\
         Terminal=false\n\
         Categories=Network;Chat;\n\
         Keywords=discord;vencord;plugins;proxy;\n\
         StartupNotify=false\n",
        exec_quote(&exe()?)
    );
    if autostart {
        s.push_str("X-GNOME-Autostart-enabled=true\nX-GNOME-Autostart-Delay=3\n");
    }
    Ok(s)
}

fn write(path: &Path, text: &str) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    std::fs::write(path, text).with_context(|| format!("writing {}", path.display()))
}

fn remove(path: &Path) -> Result<bool> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("removing {}", path.display())),
    }
}

/// Add Ashcord to the app menu (and, with `autostart`, start the tray at login).
pub fn install(autostart: bool) -> Result<()> {
    write(&icon_path(), &icon_svg())?;
    write(&menu_entry_path(), &desktop_entry(false)?)?;
    println!("app menu entry: {}", menu_entry_path().display());
    if autostart {
        set_autostart(true)?;
        println!("starts at login: {}", autostart_path().display());
    }
    let _ = Command::new("update-desktop-database")
        .arg(menu_entry_path().parent().unwrap())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    println!("\nOpen \"Ashcord\" from your app menu, or run `ashcord tray`.");
    Ok(())
}

pub fn uninstall() -> Result<()> {
    for p in [menu_entry_path(), autostart_path(), icon_path()] {
        if remove(&p)? {
            println!("removed {}", p.display());
        }
    }
    Ok(())
}

pub fn autostart_enabled() -> bool {
    autostart_path().is_file()
}

pub fn set_autostart(on: bool) -> Result<()> {
    if on {
        write(&icon_path(), &icon_svg())?;
        write(&autostart_path(), &desktop_entry(true)?)
    } else {
        remove(&autostart_path()).map(|_| ())
    }
}

// ---- systemd user service ----------------------------------------------------------------------

fn systemctl(args: &[&str]) -> Result<std::process::Output> {
    Command::new("systemctl")
        .arg("--user")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .context("running systemctl --user (is systemd available?)")
}

fn systemctl_ok(args: &[&str]) -> Result<()> {
    let out = systemctl(args)?;
    if !out.status.success() {
        bail!(
            "systemctl --user {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

pub fn service_installed() -> bool {
    unit_path().is_file()
}

pub fn service_active() -> bool {
    systemctl(&["is-active", "--quiet", UNIT]).is_ok_and(|o| o.status.success())
}

pub fn service_start() -> Result<()> {
    systemctl_ok(&["start", UNIT])
}

pub fn service_stop() -> Result<()> {
    systemctl_ok(&["stop", UNIT])
}

pub fn service_restart() -> Result<()> {
    systemctl_ok(&["restart", UNIT])
}

fn unit_text() -> Result<String> {
    let exe = exe()?;
    let mut env = String::new();
    for k in ["ASHCORD_CONFIG", "ASHCORD_DATA", "ASHCORD_LOG"] {
        if let Some(v) = std::env::var_os(k) {
            env.push_str(&format!(
                "Environment=\"{k}={}\"\n",
                v.to_string_lossy().replace('"', "\\\"")
            ));
        }
    }
    Ok(format!(
        "[Unit]\n\
         Description=Ashcord: Vencord-style plugins for Discord (local proxy)\n\
         After=network-online.target\n\
         \n\
         [Service]\n\
         ExecStart=\"{}\" run\n\
         {env}\
         Restart=on-failure\n\
         RestartSec=3\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n",
        exe.display().to_string().replace('"', "\\\"")
    ))
}

/// Install and start the systemd user service that runs `ashcord run`. Like the Windows service:
/// `auto_start` also starts it at login, `tray_at_logon` starts the tray controller at login.
pub fn service_install(auto_start: bool, tray_at_logon: bool) -> Result<()> {
    write(&unit_path(), &unit_text()?)?;
    systemctl_ok(&["daemon-reload"])?;
    if auto_start {
        systemctl_ok(&["enable", UNIT])?;
    }
    systemctl_ok(&["restart", UNIT])?;
    println!("installed and started {}", unit_path().display());
    if auto_start {
        println!("starts at login");
    }
    if tray_at_logon {
        set_autostart(true)?;
        println!("tray starts at login: {}", autostart_path().display());
    }
    println!("logs: journalctl --user -u ashcord -f");
    println!(
        "The tray (`ashcord tray`) now controls this service instead of running its own proxy."
    );
    Ok(())
}

pub fn service_uninstall() -> Result<()> {
    if !service_installed() {
        println!("not installed");
        return Ok(());
    }
    let _ = systemctl(&["disable", "--now", UNIT]);
    remove(&unit_path())?;
    let _ = systemctl(&["daemon-reload"]);
    println!("stopped and removed {}", unit_path().display());
    Ok(())
}

pub fn service_status() -> Result<()> {
    if !service_installed() {
        println!("not installed (install it with `ashcord service install --auto-start`)");
        return Ok(());
    }
    let out = systemctl(&["status", "--no-pager", UNIT])?;
    print!("{}", String::from_utf8_lossy(&out.stdout));
    Ok(())
}

// ---- misc ------------------------------------------------------------------------------------------

/// Open a file or folder with the desktop's default app.
pub fn open(path: &Path) {
    let r = Command::new("xdg-open")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    match r {
        Ok(mut child) => {
            std::thread::spawn(move || child.wait());
        }
        Err(e) => tracing::warn!("xdg-open {}: {e}", path.display()),
    }
}

// ---- icon ------------------------------------------------------------------------------------------
//
// A coloured disc with a white flame. The flame is a triangle from the apex down to the widest
// point of a circle, closed by that circle's lower half; the SVG and the pixmap draw the same shape.

const FLAME_APEX: f32 = -0.58;
const FLAME_CY: f32 = 0.16;
const FLAME_R: f32 = 0.34;

fn in_flame(x: f32, y: f32) -> bool {
    if y >= FLAME_CY {
        return x * x + (y - FLAME_CY) * (y - FLAME_CY) <= FLAME_R * FLAME_R;
    }
    y >= FLAME_APEX && x.abs() <= FLAME_R * (y - FLAME_APEX) / (FLAME_CY - FLAME_APEX)
}

pub fn icon_svg() -> String {
    let [r, g, b] = ACTIVE;
    // Shape coordinates are in [-1, 1]; the viewBox maps that onto 0..128.
    let s = |v: f32| 64.0 + v * 64.0;
    format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 128 128\">\n\
         <circle cx=\"64\" cy=\"64\" r=\"60\" fill=\"#{r:02x}{g:02x}{b:02x}\"/>\n\
         <path fill=\"#fff\" d=\"M {ax} {ay} L {rx} {cy} A {rr} {rr} 0 0 1 {lx} {cy} Z\"/>\n\
         </svg>\n",
        ax = s(0.0),
        ay = s(FLAME_APEX),
        rx = s(FLAME_R),
        lx = s(-FLAME_R),
        cy = s(FLAME_CY),
        rr = FLAME_R * 64.0,
    )
}

/// ARGB32 (network byte order) square icon of `size` pixels, 4×4 supersampled.
pub fn icon_argb(size: u32, disc: [u8; 3]) -> Vec<u8> {
    const SS: u32 = 4;
    let mut out = Vec::with_capacity((size * size * 4) as usize);
    let disc_r = 60.0 / 64.0;
    for py in 0..size {
        for px in 0..size {
            let (mut in_disc, mut in_fl) = (0u32, 0u32);
            for sy in 0..SS {
                for sx in 0..SS {
                    let x = ((px * SS + sx) as f32 + 0.5) / (size * SS) as f32 * 2.0 - 1.0;
                    let y = ((py * SS + sy) as f32 + 0.5) / (size * SS) as f32 * 2.0 - 1.0;
                    if x * x + y * y <= disc_r * disc_r {
                        in_disc += 1;
                        if in_flame(x, y) {
                            in_fl += 1;
                        }
                    }
                }
            }
            let n = (SS * SS) as f32;
            let a = in_disc as f32 / n;
            // Within the disc, blend the flame's white over the disc colour.
            let f = if in_disc == 0 {
                0.0
            } else {
                in_fl as f32 / in_disc as f32
            };
            // Straight (non-premultiplied) alpha, which is what SNI hosts expect.
            let ch = |c: u8| (c as f32 * (1.0 - f) + 255.0 * f).round() as u8;
            out.extend_from_slice(&[
                (a * 255.0).round() as u8,
                ch(disc[0]),
                ch(disc[1]),
                ch(disc[2]),
            ]);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icon_has_the_right_size_and_a_transparent_corner() {
        let px = icon_argb(22, ACTIVE);
        assert_eq!(px.len(), 22 * 22 * 4);
        assert_eq!(px[0], 0, "corner is transparent");
        let mid = ((11 * 22 + 11) * 4) as usize;
        assert_eq!(
            &px[mid..mid + 4],
            &[255, 255, 255, 255],
            "flame centre is white"
        );
    }

    #[test]
    fn exec_quoting() {
        assert_eq!(
            exec_quote(Path::new("/usr/bin/ashcord")),
            "/usr/bin/ashcord"
        );
        assert_eq!(
            exec_quote(Path::new("/home/a b/ashcord")),
            "\"/home/a b/ashcord\""
        );
    }
}
