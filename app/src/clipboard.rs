use anyhow::{Context, Result, bail, ensure};
use std::{
    io::Write,
    process::{Command, Stdio},
    sync::{
        atomic::Ordering,
        mpsc::{self, Receiver, Sender},
    },
    time::Duration,
};

enum Operation {
    Copy(String),
    Paste,
}

/// Keep native clipboard operations ordered without waiting on the UI thread.
pub struct Clipboard {
    sender: Sender<Operation>,
    results: Receiver<Result<String>>,
    worker: crate::background::Task<()>,
}

impl Clipboard {
    pub fn start() -> Self {
        let (sender, receiver) = mpsc::channel();
        let (results_tx, results) = mpsc::channel();
        let worker = crate::background::Task::spawn(move |cancel| {
            while !cancel.load(Ordering::Relaxed) {
                match receiver.recv_timeout(Duration::from_millis(20)) {
                    Ok(Operation::Copy(text)) => {
                        if copy(&text).is_err() {
                            tracing::debug!(
                                "Native clipboard unavailable; use the terminal clipboard"
                            );
                        }
                    }
                    Ok(Operation::Paste) => {
                        let _ = results_tx.send(paste());
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
            Ok(())
        });
        Self {
            sender,
            results,
            worker,
        }
    }

    pub fn copy(&self, text: String) {
        let _ = self.sender.send(Operation::Copy(text));
    }

    pub fn paste(&self) -> Result<()> {
        self.sender
            .send(Operation::Paste)
            .context("Clipboard worker stopped")
    }

    pub fn poll(&self) -> Option<Result<String>> {
        self.results.try_recv().ok()
    }

    pub fn shutdown(self) {
        self.worker.cancel();
        let _ = self.worker.finish();
    }
}

fn command(copy: bool) -> Result<Command> {
    if std::env::var_os("SSH_TTY").is_some() || std::env::var_os("SSH_CONNECTION").is_some() {
        bail!("Use the terminal paste shortcut to paste from the remote clipboard");
    }
    let mut command = if cfg!(target_os = "macos") {
        Command::new(if copy { "pbcopy" } else { "pbpaste" })
    } else if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        let mut command = Command::new(if copy { "wl-copy" } else { "wl-paste" });
        if !copy {
            command.arg("--no-newline");
        }
        command
    } else {
        let mut command = Command::new("xclip");
        command.args(["-selection", "clipboard", if copy { "-i" } else { "-o" }]);
        command
    };
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    Ok(command)
}

pub fn copy(text: &str) -> Result<()> {
    let mut child = command(true)?
        .stdin(Stdio::piped())
        .spawn()
        .context("Cannot access the system clipboard")?;
    let result = child
        .stdin
        .take()
        .context("Cannot write to the system clipboard")?
        .write_all(text.as_bytes());
    let status = child.wait()?;
    result?;
    ensure!(status.success(), "Cannot copy to the system clipboard");
    Ok(())
}

pub fn paste() -> Result<String> {
    let output = command(false)?
        .stdout(Stdio::piped())
        .output()
        .context("Cannot access the system clipboard; use the terminal paste shortcut")?;
    ensure!(
        output.status.success(),
        "Cannot read the system clipboard; use the terminal paste shortcut"
    );
    String::from_utf8(output.stdout).context("The clipboard does not contain UTF-8 text")
}
