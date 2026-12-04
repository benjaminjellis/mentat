use std::{
    path::Path,
    process::{Command, Stdio},
};

#[derive(Clone, Copy)]
pub enum Target {
    Terminal,
    Files,
}

impl Target {
    pub fn name(self) -> &'static str {
        match self {
            Self::Terminal => "Ghostty",
            Self::Files if cfg!(target_os = "macos") => "Finder",
            Self::Files => "file manager",
        }
    }

    pub fn requirements(self) -> &'static str {
        match self {
            Self::Terminal if cfg!(target_os = "macos") => "Check that Ghostty is installed.",
            Self::Terminal => "Requires Ghostty 1.2+ on PATH and desktop/D-Bus integration.",
            Self::Files if cfg!(target_os = "macos") => "Check that Finder is available.",
            Self::Files => {
                "Check that xdg-open is installed and a default file manager is configured."
            }
        }
    }

    pub fn command(self, directory: &Path) -> Command {
        let mut command = if cfg!(target_os = "macos") {
            let mut command = Command::new("open");
            command.args(["-a", self.name()]).arg(directory);
            command
        } else {
            match self {
                Self::Terminal => {
                    let mut command = Command::new("ghostty");
                    // Use IPC so an existing instance receives the requested
                    // directory instead of inheriting its active window's cwd.
                    let mut cwd = std::ffi::OsString::from("--working-directory=");
                    cwd.push(directory);
                    command.arg("+new-window").arg(cwd);
                    command
                }
                Self::Files => {
                    let mut command = Command::new("xdg-open");
                    command.arg(directory);
                    command
                }
            }
        };
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command
    }
}
