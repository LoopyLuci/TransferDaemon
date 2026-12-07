//! Running `adb`. Everything else in the crate goes through [`Runner`], so tests can script adb's answers.

use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Debug, thiserror::Error)]
pub enum AdbError {
    #[error(
        "adb was not found. Install Android platform-tools, or set its path in the ADB settings"
    )]
    NotFound,
    #[error("adb did not answer within {0} seconds")]
    Timeout(u64),
    #[error("{0}")]
    Failed(String),
}

/// What one adb run printed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Output {
    pub ok: bool,
    pub stdout: String,
    pub stderr: String,
}

impl Output {
    /// stdout and stderr together, trimmed (adb prints some results on one and some on the other).
    pub fn text(&self) -> String {
        format!("{}\n{}", self.stdout.trim(), self.stderr.trim())
            .trim()
            .to_string()
    }
}

pub trait Runner: Send + Sync {
    fn run(&self, args: &[&str], timeout: Duration) -> Result<Output, AdbError>;
}

/// Runs the real adb binary.
pub struct SystemRunner {
    pub adb: PathBuf,
}

impl SystemRunner {
    pub fn new(adb: impl Into<PathBuf>) -> Self {
        Self { adb: adb.into() }
    }
}

impl Runner for SystemRunner {
    fn run(&self, args: &[&str], timeout: Duration) -> Result<Output, AdbError> {
        let mut command = Command::new(&self.adb);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // CREATE_NO_WINDOW: a window must not flash up each time the page polls adb.
            command.creation_flags(0x0800_0000);
        }
        let mut child = command.spawn().map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                AdbError::NotFound
            } else {
                AdbError::Failed(format!("could not start adb: {e}"))
            }
        })?;
        let read = |pipe: Option<Box<dyn Read + Send>>| {
            std::thread::spawn(move || {
                let mut text = Vec::new();
                if let Some(mut pipe) = pipe {
                    let _ = pipe.read_to_end(&mut text);
                }
                String::from_utf8_lossy(&text).into_owned()
            })
        };
        let out = read(
            child
                .stdout
                .take()
                .map(|p| Box::new(p) as Box<dyn Read + Send>),
        );
        let err = read(
            child
                .stderr
                .take()
                .map(|p| Box::new(p) as Box<dyn Read + Send>),
        );
        let deadline = Instant::now() + timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if Instant::now() >= deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(AdbError::Timeout(timeout.as_secs()));
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(25)),
                Err(e) => return Err(AdbError::Failed(format!("adb: {e}"))),
            }
        };
        // adb's server daemon can keep the pipes open after the client exits; do not wait on it forever.
        let stdout = join_within(out, Duration::from_secs(2));
        let stderr = join_within(err, Duration::from_secs(2));
        Ok(Output {
            ok: status.success(),
            stdout,
            stderr,
        })
    }
}

fn join_within(handle: std::thread::JoinHandle<String>, wait: Duration) -> String {
    let deadline = Instant::now() + wait;
    while !handle.is_finished() {
        if Instant::now() >= deadline {
            return String::new();
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    handle.join().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn a_missing_adb_is_reported_as_not_found() {
        let r = SystemRunner::new("/definitely/not/here/adb");
        assert!(matches!(
            r.run(&["version"], Duration::from_secs(1)),
            Err(AdbError::NotFound)
        ));
    }

    #[test]
    fn a_real_process_runs_and_its_output_comes_back() {
        // The test program itself stands in for adb: --list prints the tests and exits 0.
        let r = SystemRunner::new(std::env::current_exe().unwrap());
        let out = r.run(&["--list"], Duration::from_secs(20)).unwrap();
        assert!(out.ok);
        assert!(
            out.stdout
                .contains("a_missing_adb_is_reported_as_not_found"),
            "{}",
            out.stdout
        );
    }

    #[test]
    fn a_process_that_exits_nonzero_is_not_ok() {
        let r = SystemRunner::new(std::env::current_exe().unwrap());
        let out = r.run(&["--no-such-flag"], Duration::from_secs(20)).unwrap();
        assert!(!out.ok);
    }
}
