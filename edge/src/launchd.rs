use std::fs;
use std::path::Path;
use std::process::Command;

use anyhow::bail;

use crate::config::{LAUNCHD_LABEL, ensure_private_dir, write_atomic_preserving_parent_mode};

pub fn render_launchd_plist(binary_path: &Path, config_path: &Path, log_path: &Path) -> String {
    let bin = xml_escape(&binary_path.to_string_lossy());
    let cfg = xml_escape(&config_path.to_string_lossy());
    let log = xml_escape(&log_path.to_string_lossy());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{LAUNCHD_LABEL}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{bin}</string>
    <string>daemon</string>
    <string>--config</string>
    <string>{cfg}</string>
  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <true/>
  <key>ThrottleInterval</key>
  <integer>5</integer>
  <key>ProcessType</key>
  <string>Interactive</string>
  <key>StandardOutPath</key>
  <string>{log}</string>
  <key>StandardErrorPath</key>
  <string>{log}</string>
</dict>
</plist>
"#
    )
}

fn xml_escape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

pub trait LaunchdController: Send + Sync {
    fn install_and_start(
        &self,
        plist_path: &Path,
        binary_path: &Path,
        config_path: &Path,
        log_path: &Path,
    ) -> anyhow::Result<()>;
    fn restore_plist_and_restart(
        &self,
        plist_path: &Path,
        plist_bytes: &[u8],
    ) -> anyhow::Result<()>;
    fn stop_and_remove(&self, plist_path: &Path) -> anyhow::Result<()>;
    fn is_loaded(&self) -> bool;
}

#[derive(Debug, Default)]
pub struct MacosLaunchdController;

impl MacosLaunchdController {
    fn gui_domain() -> anyhow::Result<String> {
        let out = Command::new("/usr/bin/id").arg("-u").output()?;
        if !out.status.success() {
            bail!("failed to determine current user UID");
        }
        let uid = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if uid.is_empty() || !uid.bytes().all(|b| b.is_ascii_digit()) {
            bail!("invalid UID returned by id -u");
        }
        Ok(format!("gui/{uid}"))
    }

    fn reload_plist_file(&self, plist_path: &Path) -> anyhow::Result<()> {
        #[cfg(target_os = "macos")]
        {
            let domain = Self::gui_domain()?;
            let service = format!("{domain}/{LAUNCHD_LABEL}");
            // Best-effort bootout previous definition and wait briefly for async launchd unload
            // to complete before re-bootstrapping (prevents macOS bootout/bootstrap race).
            let _ = Command::new("/bin/launchctl")
                .args(["bootout", &service])
                .output();
            let _ = Command::new("/bin/launchctl")
                .args(["bootout", &domain, &plist_path.to_string_lossy()])
                .output();
            let unload_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while self.is_loaded() && std::time::Instant::now() < unload_deadline {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            let boot = Command::new("/bin/launchctl")
                .args(["bootstrap", &domain, &plist_path.to_string_lossy()])
                .output()?;
            if !boot.status.success() {
                // Fallback kickstart if service remained registered
                let kick = Command::new("/bin/launchctl")
                    .args(["kickstart", "-k", &service])
                    .output()?;
                if !kick.status.success() {
                    bail!(
                        "launchctl bootstrap failed: {}",
                        String::from_utf8_lossy(&boot.stderr).trim()
                    );
                }
            }
            Ok(())
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (plist_path, Self::gui_domain);
            bail!("launchd service installation is only supported on macOS");
        }
    }
}

impl LaunchdController for MacosLaunchdController {
    fn install_and_start(
        &self,
        plist_path: &Path,
        binary_path: &Path,
        config_path: &Path,
        log_path: &Path,
    ) -> anyhow::Result<()> {
        if let Some(log_dir) = log_path.parent() {
            ensure_private_dir(log_dir)?;
        }
        let plist_xml = render_launchd_plist(binary_path, config_path, log_path);
        // Preserve existing ~/Library/LaunchAgents directory mode (normally 0755); never chmod it to 0700.
        write_atomic_preserving_parent_mode(plist_path, plist_xml.as_bytes(), 0o644)?;
        self.reload_plist_file(plist_path)
    }

    fn restore_plist_and_restart(
        &self,
        plist_path: &Path,
        plist_bytes: &[u8],
    ) -> anyhow::Result<()> {
        write_atomic_preserving_parent_mode(plist_path, plist_bytes, 0o644)?;
        self.reload_plist_file(plist_path)
    }

    fn stop_and_remove(&self, plist_path: &Path) -> anyhow::Result<()> {
        #[cfg(target_os = "macos")]
        {
            if let Ok(domain) = Self::gui_domain() {
                let service = format!("{domain}/{LAUNCHD_LABEL}");
                let _ = Command::new("/bin/launchctl")
                    .args(["bootout", &service])
                    .output();
                if plist_path.exists() {
                    let _ = Command::new("/bin/launchctl")
                        .args(["bootout", &domain, &plist_path.to_string_lossy()])
                        .output();
                }
                let unload_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                while self.is_loaded() && std::time::Instant::now() < unload_deadline {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
            }
        }
        if plist_path.exists() {
            let _ = fs::remove_file(plist_path);
        }
        Ok(())
    }

    fn is_loaded(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            let Ok(domain) = Self::gui_domain() else {
                return false;
            };
            let service = format!("{domain}/{LAUNCHD_LABEL}");
            Command::new("/bin/launchctl")
                .args(["print", &service])
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
        }
        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_render_launchd_plist_uses_generic_label_and_xml_escapes() {
        let xml = render_launchd_plist(
            Path::new("/Users/a&b/.local/bin/apicloud-edge"),
            Path::new("/Users/a&b/.config/apicloud-edge/config.toml"),
            Path::new("/Users/a&b/Library/Logs/apicloud-edge/daemon.log"),
        );
        assert!(xml.contains("<key>Label</key>\n  <string>io.apicloud.edge</string>"));
        assert!(!xml.contains("https://"));
        assert!(xml.contains("/Users/a&amp;b/.local/bin/apicloud-edge"));
        assert!(xml.contains("<key>KeepAlive</key>"));
    }
}
