//! WSL backend: launches `wsl.exe` inside the local PTY backend.
//!
//! WSL itself is a Windows feature, but the launch command is resolved at
//! runtime (`wsl.exe` on Windows, `wsl` elsewhere) so builds on other
//! platforms still compile; on those platforms spawning fails gracefully and
//! the terminal shows the error line, like telnet/serial connect failures.

use anyhow::Result;

use crate::terminal::backend::LocalPty;

/// Parameters for opening a WSL shell.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WslConfig {
    /// Distribution name (`wsl.exe -d <distro>`). Empty/`None` uses the
    /// default distribution.
    pub distro: Option<String>,
    /// Linux username (`wsl.exe -u <user>`). Empty/`None` uses the default
    /// user for the distribution.
    pub user: Option<String>,
    /// Starting directory inside WSL (`wsl.exe --cd <dir>`).
    pub working_dir: Option<String>,
}

fn wsl_program() -> &'static str {
    if cfg!(windows) { "wsl.exe" } else { "wsl" }
}

impl WslConfig {
    pub fn display_name(&self) -> String {
        match self.distro.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(distro) => distro.to_string(),
            None => "WSL".to_string(),
        }
    }

    pub fn history_key(&self) -> String {
        format!("wsl://{}", self.display_name())
    }

    /// Command-line arguments passed to `wsl.exe`.
    pub fn args(&self) -> Vec<String> {
        let mut args = Vec::new();
        if let Some(distro) = self.distro.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            args.push("-d".to_string());
            args.push(distro.to_string());
        }
        if let Some(user) = self.user.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            args.push("-u".to_string());
            args.push(user.to_string());
        }
        if let Some(dir) = self.working_dir.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            args.push("--cd".to_string());
            args.push(dir.to_string());
        }
        args
    }

    /// Spawn WSL in a local pseudo-terminal. Bytes read from the PTY are
    /// pushed into `bytes_tx`.
    pub fn spawn(
        &self,
        cols: u16,
        rows: u16,
        bytes_tx: flume::Sender<Vec<u8>>,
    ) -> Result<LocalPty> {
        LocalPty::spawn_command(cols, rows, bytes_tx, wsl_program(), &self.args())
    }
}

/// Decode `wsl.exe --list --quiet` output. Older WSL versions emit UTF-16LE
/// (with a BOM, or with zero high bytes for ASCII names); newer ones may emit
/// UTF-8. Handle both.
fn decode_wsl_output(bytes: &[u8]) -> String {
    let utf16 = bytes.starts_with(&[0xff, 0xfe])
        || (bytes.len() >= 2 && bytes.chunks_exact(2).any(|c| c[1] == 0));
    if utf16 {
        let start = if bytes.starts_with(&[0xff, 0xfe]) { 2 } else { 0 };
        let units: Vec<u16> = bytes[start..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    }
}

/// Parse the output of `wsl --list --quiet` into distro names.
pub fn parse_distro_list(bytes: &[u8]) -> Vec<String> {
    let text = decode_wsl_output(bytes);
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line
            .trim()
            .trim_start_matches('\u{feff}')
            .trim_matches('\0')
            .trim();
        if line.is_empty() || line.starts_with("Windows Subsystem for Linux") {
            continue;
        }
        if !out.iter().any(|d| d == line) {
            out.push(line.to_string());
        }
    }
    out
}

/// List installed WSL distributions. Returns an empty list when WSL is not
/// available (non-Windows, or WSL not installed/enabled).
pub fn list_distros() -> Vec<String> {
    let mut cmd = std::process::Command::new(wsl_program());
    cmd.args(["--list", "--quiet"]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    match cmd.output() {
        Ok(out) if out.status.success() => parse_distro_list(&out.stdout),
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args_include_only_configured_fields() {
        let cfg = WslConfig::default();
        assert!(cfg.args().is_empty());
        assert_eq!(cfg.display_name(), "WSL");

        let cfg = WslConfig {
            distro: Some("Ubuntu-22.04".into()),
            user: Some("dev".into()),
            working_dir: Some("~/project".into()),
        };
        assert_eq!(
            cfg.args(),
            vec!["-d", "Ubuntu-22.04", "-u", "dev", "--cd", "~/project"]
        );
        assert_eq!(cfg.display_name(), "Ubuntu-22.04");
        assert_eq!(cfg.history_key(), "wsl://Ubuntu-22.04");
    }

    #[test]
    fn parses_utf16le_and_utf8_distro_lists() {
        // "Ubuntu-22.04\r\nDebian\r\n" as UTF-16LE with BOM.
        let mut utf16 = vec![0xff, 0xfe];
        for unit in "Ubuntu-22.04\r\nDebian\r\n".encode_utf16() {
            utf16.extend_from_slice(&unit.to_le_bytes());
        }
        assert_eq!(parse_distro_list(&utf16), vec!["Ubuntu-22.04", "Debian"]);
        assert_eq!(
            parse_distro_list(b"Ubuntu\r\n\r\nDebian\r\n"),
            vec!["Ubuntu", "Debian"]
        );
    }
}
