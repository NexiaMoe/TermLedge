use crate::model::{SerialConfig, SerialFlowControl, SerialParity};
use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize, native_pty_system};
use std::io::{Read, Write};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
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
    writer: Arc<Mutex<Option<Box<dyn Write + Send>>>>,
    master: Arc<Mutex<Option<Box<dyn MasterPty + Send>>>>,
    killer: Arc<Mutex<Option<Box<dyn ChildKiller + Send + Sync>>>>,
    disconnected: Arc<AtomicBool>,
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

        let writer = Arc::new(Mutex::new(Some(writer)));
        let master = Arc::new(Mutex::new(Some(pair.master)));
        let killer = Arc::new(Mutex::new(Some(killer)));
        let disconnected = Arc::new(AtomicBool::new(false));
        let reader_done = Arc::new(AtomicBool::new(false));
        let child_exited = Arc::new(AtomicBool::new(false));

        let _ = tx.send(SessionEvent::Connected);

        // Reader thread: streams PTY output to the terminal engine.
        {
            let tx_read = tx.clone();
            let disconnected_read = disconnected.clone();
            let reader_done_read = reader_done.clone();
            let child_exited_read = child_exited.clone();
            std::thread::Builder::new()
                .name("termledge-pty-read".to_string())
                .spawn(move || {
                    let mut buf = [0u8; 8192];
                    let mut read_err: Option<String> = None;
                    loop {
                        match reader.read(&mut buf) {
                            Ok(0) => break,
                            Ok(n) => {
                                if tx_read.send(SessionEvent::Output(buf[..n].to_vec())).is_err() {
                                    break;
                                }
                            }
                            Err(e) => {
                                // Linux PTYs report EIO (errno 5) when the slave side closes;
                                // Windows ConPTY reports BrokenPipe / similar once the master
                                // handle is dropped after the child exits. Treat those as EOF.
                                let is_eof_like = e.kind() == std::io::ErrorKind::BrokenPipe
                                    || e.raw_os_error() == Some(5)
                                    || child_exited_read.load(Ordering::Acquire)
                                    || disconnected_read.load(Ordering::Acquire);
                                if !is_eof_like {
                                    read_err = Some(e.to_string());
                                }
                                break;
                            }
                        }
                    }
                    reader_done_read.store(true, Ordering::Release);
                    if !disconnected_read.swap(true, Ordering::AcqRel) {
                        let _ = tx_read.send(SessionEvent::Disconnected(read_err));
                    }
                })
                .map_err(TransportError::Io)?;
        }

        // Child-wait thread: detects shell exit immediately even on Windows ConPTY,
        // where `reader.read()` stays blocked until the master PTY handle is dropped.
        {
            let tx_wait = tx;
            let writer_wait = writer.clone();
            let master_wait = master.clone();
            let killer_wait = killer.clone();
            let disconnected_wait = disconnected.clone();
            std::thread::Builder::new()
                .name("termledge-pty-wait".to_string())
                .spawn(move || {
                    let _ = child.wait();
                    child_exited.store(true, Ordering::Release);

                    // Give the reader thread a brief window to drain any final output bytes
                    // before tearing down the PTY handles (which unblocks ConPTY on Windows).
                    for _ in 0..8 {
                        if reader_done.load(Ordering::Acquire) {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }

                    // Drop handles outside their mutexes so closing ConPTY never stalls callers.
                    let k = killer_wait.lock().ok().and_then(|mut g| g.take());
                    drop(k);
                    let w = writer_wait.lock().ok().and_then(|mut g| g.take());
                    drop(w);
                    let m = master_wait.lock().ok().and_then(|mut g| g.take());
                    drop(m);

                    if !disconnected_wait.swap(true, Ordering::AcqRel) {
                        let _ = tx_wait.send(SessionEvent::Disconnected(None));
                    }
                })
                .map_err(TransportError::Io)?;
        }

        Ok(Self {
            writer,
            master,
            killer,
            disconnected,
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
        self.disconnected.store(true, Ordering::Release);
        let k = self.killer.lock().ok().and_then(|mut g| g.take());
        if let Some(mut killer) = k {
            let _ = killer.kill();
        }
        let w = self.writer.lock().ok().and_then(|mut g| g.take());
        if let Some(mut writer) = w {
            let _ = writer.flush();
        }
        let m = self.master.lock().ok().and_then(|mut g| g.take());
        drop(m);
    }
}

pub struct SerialSession {
    closed: Arc<AtomicBool>,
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

        let reader = port.try_clone()?;
        let closed = Arc::new(AtomicBool::new(false));
        let stop = closed.clone();
        let _ = tx.send(SessionEvent::Connected);
        std::thread::Builder::new()
            .name("termledge-serial-read".to_string())
            .spawn(move || read_serial(reader, tx, &stop))?;

        Ok(Self {
            closed,
            writer: Mutex::new(Some(port)),
        })
    }
}

fn read_serial(
    mut reader: impl Read,
    tx: mpsc::UnboundedSender<SessionEvent>,
    closed: &AtomicBool,
) {
    let mut buf = [0u8; 4096];
    while !closed.load(Ordering::Acquire) && !tx.is_closed() {
        let result = reader.read(&mut buf);
        if closed.load(Ordering::Acquire) {
            break;
        }
        match result {
            Ok(0) => continue,
            Ok(n) => {
                if tx.send(SessionEvent::Output(buf[..n].to_vec())).is_err() {
                    break;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => continue,
            Err(e) => {
                let _ = tx.send(SessionEvent::Disconnected(Some(e.to_string())));
                break;
            }
        }
    }
}

impl Drop for SerialSession {
    fn drop(&mut self) {
        self.close();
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
        self.closed.store(true, Ordering::Release);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closing_serial_stops_a_read_in_progress_without_forwarding_late_data() {
        struct ClosingReader(SerialSession);
        impl Read for ClosingReader {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.0.close();
                buf[0] = 1;
                Ok(1)
            }
        }

        let (tx, mut rx) = mpsc::unbounded_channel();
        let closed = Arc::new(AtomicBool::new(false));
        let session = SerialSession {
            closed: closed.clone(),
            writer: Mutex::new(None),
        };
        read_serial(ClosingReader(session), tx, &closed);
        assert!(rx.blocking_recv().is_none());
    }

    #[test]
    fn local_pty_emits_clean_disconnect_on_shell_exit_while_handle_alive() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        #[cfg(windows)]
        let (shell, exit_cmd) = ("cmd.exe", b"exit\r\n".as_slice());
        #[cfg(not(windows))]
        let (shell, exit_cmd) = ("/bin/sh", b"exit\n".as_slice());

        let session = LocalPtySession::spawn(80, 24, Some(shell), tx).expect("spawn shell");
        session.write(exit_cmd).expect("write exit");

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut disconnected: Option<Option<String>> = None;
        while std::time::Instant::now() < deadline {
            match rx.try_recv() {
                Ok(SessionEvent::Disconnected(err)) => {
                    disconnected = Some(err);
                    break;
                }
                Ok(_) => {}
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => break,
            }
        }
        // Keep `session` alive until after verifying disconnect arrived (reproduces ConPTY
        // deadlock when `pair.master` was still held in `LocalPtySession`).
        drop(session);

        assert_eq!(
            disconnected,
            Some(None),
            "expected clean Disconnected(None) after typing exit"
        );
    }
}
