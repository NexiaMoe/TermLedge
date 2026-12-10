use crate::model::{SerialConfig, SerialFlowControl, SerialParity};
use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize, native_pty_system};
use std::io::{Read, Write};
use std::sync::Mutex;
use std::time::Duration;
use thiserror::Error;
use tokio::sync::mpsc;

#[derive(Debug, Error)]
pub enum TransportError {
    #[error("pty error: {0}")]
    Pty(String),
    #[error("serial port error: {0}")]
    Serial(#[from] serialport::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("session closed")]
    Closed,
}

#[derive(Debug, Clone)]
pub enum SessionEvent {
    Output(Vec<u8>),
    Connected,
    Disconnected(Option<String>),
    OsDetected {
        os_id: String,
        pretty_name: Option<String>,
    },
}

/// Unified transport handle implemented by Local PTY, Serial Port, and SSH sessions.
pub trait SessionTransport: Send + Sync {
    fn write(&self, data: &[u8]) -> Result<(), TransportError>;
    fn resize(&self, cols: u16, rows: u16) -> Result<(), TransportError>;
    fn close(&self);
}

pub struct LocalPtySession {
    writer: Mutex<Option<Box<dyn Write + Send>>>,
    master: Mutex<Option<Box<dyn MasterPty + Send>>>,
    killer: Mutex<Option<Box<dyn ChildKiller + Send + Sync>>>,
}

impl LocalPtySession {
    pub fn spawn(
        cols: u16,
        rows: u16,
        shell_override: Option<&str>,
        tx: mpsc::UnboundedSender<SessionEvent>,
    ) -> Result<Self, TransportError> {
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: rows.max(2),
                cols: cols.max(2),
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| TransportError::Pty(e.to_string()))?;

        let shell = shell_override
            .map(String::from)
            .unwrap_or_else(default_shell);
        let mut cmd = CommandBuilder::new(&shell);
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
            cmd.cwd(home);
        }

        let mut child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| TransportError::Pty(e.to_string()))?;
        let killer = child.clone_killer();
        drop(pair.slave);

        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| TransportError::Pty(e.to_string()))?;
        let writer = pair
            .master
            .take_writer()
            .map_err(|e| TransportError::Pty(e.to_string()))?;

        let _ = tx.send(SessionEvent::Connected);

        std::thread::Builder::new()
            .name("termledge-pty-read".to_string())
            .spawn(move || {
                let mut buf = [0u8; 8192];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            if tx.send(SessionEvent::Output(buf[..n].to_vec())).is_err() {
                                break;
                            }
                        }
                        Err(e) => {
                            let _ = tx.send(SessionEvent::Disconnected(Some(e.to_string())));
                            return;
                        }
                    }
                }
                let _ = child.wait();
                let _ = tx.send(SessionEvent::Disconnected(None));
            })
            .map_err(TransportError::Io)?;

        Ok(Self {
            writer: Mutex::new(Some(writer)),
            master: Mutex::new(Some(pair.master)),
            killer: Mutex::new(Some(killer)),
        })
    }
}

impl Drop for LocalPtySession {
    fn drop(&mut self) {
        self.close();
    }
}

impl SessionTransport for LocalPtySession {
    fn write(&self, data: &[u8]) -> Result<(), TransportError> {
        let mut guard = self
            .writer
            .lock()
            .map_err(|_| TransportError::Closed)?;
        let Some(ref mut w) = *guard else {
            return Err(TransportError::Closed);
        };
        w.write_all(data)?;
        w.flush()?;
        Ok(())
    }

    fn resize(&self, cols: u16, rows: u16) -> Result<(), TransportError> {
        let guard = self
            .master
            .lock()
            .map_err(|_| TransportError::Closed)?;
        let Some(ref m) = *guard else {
            return Err(TransportError::Closed);
        };
        m.resize(PtySize {
            rows: rows.max(2),
            cols: cols.max(2),
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|e| TransportError::Pty(e.to_string()))
    }

    fn close(&self) {
        if let Ok(mut guard) = self.killer.lock()
            && let Some(mut killer) = guard.take()
        {
            let _ = killer.kill();
        }
        if let Ok(mut guard) = self.writer.lock()
            && let Some(mut w) = guard.take()
        {
            let _ = w.flush();
        }
        if let Ok(mut guard) = self.master.lock() {
            guard.take();
        }
    }
}

pub struct SerialSession {
    writer: Mutex<Option<Box<dyn serialport::SerialPort>>>,
}

impl SerialSession {
    pub fn open(
        cfg: &SerialConfig,
        tx: mpsc::UnboundedSender<SessionEvent>,
    ) -> Result<Self, TransportError> {
        let data_bits = match cfg.data_bits {
            5 => serialport::DataBits::Five,
            6 => serialport::DataBits::Six,
            7 => serialport::DataBits::Seven,
            _ => serialport::DataBits::Eight,
        };
        let stop_bits = match cfg.stop_bits {
            2 => serialport::StopBits::Two,
            _ => serialport::StopBits::One,
        };
        let parity = match cfg.parity {
            SerialParity::None => serialport::Parity::None,
            SerialParity::Odd => serialport::Parity::Odd,
            SerialParity::Even => serialport::Parity::Even,
        };
        let flow_control = match cfg.flow_control {
            SerialFlowControl::None => serialport::FlowControl::None,
            SerialFlowControl::Software => serialport::FlowControl::Software,
            SerialFlowControl::Hardware => serialport::FlowControl::Hardware,
        };

        let port = serialport::new(&cfg.port_name, cfg.baud_rate)
            .data_bits(data_bits)
            .stop_bits(stop_bits)
            .parity(parity)
            .flow_control(flow_control)
            .timeout(Duration::from_millis(100))
            .open()?;

        let mut reader = port.try_clone()?;
        let _ = tx.send(SessionEvent::Connected);

        std::thread::Builder::new()
            .name("termledge-serial-read".to_string())
            .spawn(move || {
                let mut buf = [0u8; 4096];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => {}
                        Ok(n) => {
                            if tx.send(SessionEvent::Output(buf[..n].to_vec())).is_err() {
                                break;
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::TimedOut => continue,
                        Err(e) => {
                            let _ = tx.send(SessionEvent::Disconnected(Some(e.to_string())));
                            return;
                        }
                    }
                }
            })
            .map_err(TransportError::Io)?;

        Ok(Self {
            writer: Mutex::new(Some(port)),
        })
    }
}

impl SessionTransport for SerialSession {
    fn write(&self, data: &[u8]) -> Result<(), TransportError> {
        let mut guard = self
            .writer
            .lock()
            .map_err(|_| TransportError::Closed)?;
        let port = guard.as_mut().ok_or(TransportError::Closed)?;
        port.write_all(data)?;
        port.flush()?;
        Ok(())
    }

    fn resize(&self, _cols: u16, _rows: u16) -> Result<(), TransportError> {
        // Serial links have no out-of-band window-size signal.
        Ok(())
    }

    fn close(&self) {
        if let Ok(mut guard) = self.writer.lock() {
            guard.take();
        }
    }
}

pub fn list_serial_ports() -> Vec<String> {
    serialport::available_ports()
        .map(|ports| ports.into_iter().map(|p| p.port_name).collect())
        .unwrap_or_default()
}

pub fn default_shell() -> String {
    #[cfg(windows)]
    {
        // Prefer PowerShell 7 (`pwsh.exe`), then Windows PowerShell (`powershell.exe`),
        // falling back to `COMSPEC` (`cmd.exe`) if neither is installed.
        for candidate in ["pwsh.exe", "powershell.exe"] {
            if find_in_path(candidate).is_some() {
                return candidate.to_string();
            }
        }
        std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".to_string())
    }
    #[cfg(not(windows))]
    {
        std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".to_string())
    }
}

#[cfg(windows)]
fn find_in_path(exe: &str) -> Option<std::path::PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(exe);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}
