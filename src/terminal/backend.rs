//! Backend abstraction: every transport (local PTY, SSH, Telnet, serial)
//! implements the same `PtyBackend`. `TerminalView` is agnostic to which one
//! it talks to — see the per-backend modules `ssh.rs`, `telnet.rs`,
//! `serial.rs`. This file implements `LocalPty`.

use std::io::{Read, Write};
use std::sync::Mutex;

use anyhow::Result;
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};

/// Pick the user's default shell and the env var that holds their home
/// directory. Unix: `$SHELL` / `$HOME` (fallback `/bin/sh`). Windows: `%COMSPEC%`
/// (fallback `cmd.exe`) / `%USERPROFILE%`. Done at spawn-time so it picks up
/// env changes (e.g. inside containers / SSH).
fn default_shell_and_home() -> (String, &'static str) {
    #[cfg(windows)]
    {
        let shell = std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".to_string());
        (shell, "USERPROFILE")
    }
    #[cfg(not(windows))]
    {
        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string());
        (shell, "HOME")
    }
}

/// Unified byte-stream interface over a backend transport.
///
/// - `write`: bytes destined for the backend (keystrokes / query responses).
/// - `resize`: notify the backend of a new (cols, rows).
///
/// Reading is *not* on this trait: a backend pushes received bytes into the
/// `bytes_tx` channel it was constructed with, and the bridge feeder owns the
/// single point where bytes enter the `Term`.
pub trait PtyBackend: Send + Sync + 'static {
    fn write(&self, bytes: &[u8]);
    fn resize(&self, cols: u16, rows: u16);
}

/// Local pseudo-terminal running the user's shell, via `portable-pty`.
pub struct LocalPty {
    master: Mutex<Box<dyn MasterPty + Send>>,
    /// Sender to the dedicated writer thread (keeps the single non-Sync writer
    /// confined to one thread).
    write_tx: flume::Sender<Vec<u8>>,
    _child: Mutex<Box<dyn Child + Send + Sync>>,
}

impl LocalPty {
    /// Spawn the user's default shell in a fresh PTY. Bytes read from the PTY are
    /// pushed into `bytes_tx`.
    pub fn spawn(cols: u16, rows: u16, bytes_tx: flume::Sender<Vec<u8>>) -> Result<Self> {
        let (shell, home_var) = default_shell_and_home();
        let home = std::env::var(home_var).ok();
        Self::spawn_with(cols, rows, bytes_tx, &shell, home.as_deref())
    }

    /// Spawn a specific shell with an optional working directory in a fresh PTY.
    /// Bytes read from the PTY are pushed into `bytes_tx`.
    pub fn spawn_with(
        cols: u16,
        rows: u16,
        bytes_tx: flume::Sender<Vec<u8>>,
        shell: &str,
        working_dir: Option<&str>,
    ) -> Result<Self> {
        let fallback_home = if working_dir.is_none() {
            std::env::var("HOME").ok()
        } else {
            None
        };
        let cwd = working_dir.or(fallback_home.as_deref());
        Self::spawn_inner(cols, rows, bytes_tx, shell, &[], cwd)
    }

    /// Spawn an arbitrary program with arguments in a fresh PTY (used by the
    /// WSL backend to launch `wsl.exe`). Bytes read from the PTY are pushed
    /// into `bytes_tx`.
    pub fn spawn_command(
        cols: u16,
        rows: u16,
        bytes_tx: flume::Sender<Vec<u8>>,
        program: &str,
        args: &[String],
    ) -> Result<Self> {
        Self::spawn_inner(cols, rows, bytes_tx, program, args, None)
    }

    fn spawn_inner(
        cols: u16,
        rows: u16,
        bytes_tx: flume::Sender<Vec<u8>>,
        program: &str,
        args: &[String],
        working_dir: Option<&str>,
    ) -> Result<Self> {
        let pty_system = native_pty_system();
        let pair = pty_system.openpty(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })?;

        let mut cmd = CommandBuilder::new(program);
        cmd.args(args);
        cmd.env("TERM", "xterm-256color");
        if let Some(wd) = working_dir {
            cmd.cwd(wd);
        }
        let child = pair.slave.spawn_command(cmd)?;
        // Drop the slave so that when the child exits the master read hits EOF.
        drop(pair.slave);

        // Reader thread: PTY -> bytes_tx.
        let mut reader = pair.master.try_clone_reader()?;
        std::thread::Builder::new()
            .name("caracal-pty-reader".into())
            .spawn(move || {
                let mut buf = [0u8; 8192];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            if bytes_tx.send(buf[..n].to_vec()).is_err() {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
            })?;

        // Writer thread: write_rx -> PTY.
        let writer = pair.master.take_writer()?;
        let (write_tx, write_rx) = flume::unbounded::<Vec<u8>>();
        std::thread::Builder::new()
            .name("caracal-pty-writer".into())
            .spawn(move || {
                let mut writer = writer;
                while let Ok(bytes) = write_rx.recv() {
                    if writer.write_all(&bytes).is_err() {
                        break;
                    }
                    let _ = writer.flush();
                }
            })?;

        Ok(Self {
            master: Mutex::new(pair.master),
            write_tx,
            _child: Mutex::new(child),
        })
    }
}

impl PtyBackend for LocalPty {
    fn write(&self, bytes: &[u8]) {
        let _ = self.write_tx.send(bytes.to_vec());
    }

    fn resize(&self, cols: u16, rows: u16) {
        if let Ok(master) = self.master.lock() {
            let _ = master.resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            });
        }
    }
}

/// A backend that discards every write and ignores every resize. Used when a
/// transport (Telnet, serial) fails to establish: the caller has already
/// pushed an error message into the terminal's byte stream, and returning
/// this instead of propagating the error keeps the tab (and the app) alive
/// — matching how `ssh.rs`'s `command_loop` handles a failed shell-channel
/// open by writing an error line rather than tearing down the connection.
pub struct DeadBackend;

impl PtyBackend for DeadBackend {
    fn write(&self, _bytes: &[u8]) {}
    fn resize(&self, _cols: u16, _rows: u16) {}
}
