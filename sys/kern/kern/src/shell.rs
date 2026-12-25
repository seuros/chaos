use crate::shell_environment::ShellEnvironment;
use serde::Deserialize;
use serde::Serialize;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::LazyLock;
use tokio::sync::watch;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Shell {
    pub(crate) shell_path: PathBuf,
    #[serde(default)]
    pub(crate) version: Option<String>,
    #[serde(skip, default = "empty_shell_environment_receiver")]
    pub(crate) shell_environment: watch::Receiver<Option<Arc<ShellEnvironment>>>,
}

impl Shell {
    pub(crate) fn tool_args(
        &self,
        command: &str,
        login: Option<bool>,
        allow_login_shell: bool,
    ) -> Result<Vec<String>, String> {
        if login == Some(true) && !allow_login_shell {
            return Err(
                "login shell is disabled by config; omit `login` or set it to false.".into(),
            );
        }
        Ok(self.derive_exec_args(command, login.unwrap_or(allow_login_shell)))
    }

    pub fn name(&self) -> &'static str {
        "bash"
    }

    pub fn derive_exec_args(&self, command: &str, use_login_shell: bool) -> Vec<String> {
        let arg = if use_login_shell { "-lc" } else { "-c" };
        vec![
            self.shell_path.to_string_lossy().into_owned(),
            arg.to_string(),
            command.to_string(),
        ]
    }

    pub fn shell_environment(&self) -> Option<Arc<ShellEnvironment>> {
        self.shell_environment.borrow().clone()
    }
}

pub(crate) fn empty_shell_environment_receiver() -> watch::Receiver<Option<Arc<ShellEnvironment>>> {
    watch::channel(None).1
}

impl PartialEq for Shell {
    fn eq(&self, other: &Self) -> bool {
        self.shell_path == other.shell_path
    }
}

impl Eq for Shell {}

pub fn default_user_shell() -> Shell {
    static BASH: LazyLock<(PathBuf, Option<String>)> = LazyLock::new(|| {
        let path = which::which("bash").unwrap_or_else(|_| PathBuf::from("/bin/bash"));
        let version = Command::new(&path)
            .arg("--version")
            .stdin(Stdio::null())
            .output()
            .ok()
            .filter(|output| output.status.success())
            .and_then(|output| parse_shell_version(&String::from_utf8_lossy(&output.stdout)));
        (path, version)
    });
    Shell {
        shell_path: BASH.0.clone(),
        version: BASH.1.clone(),
        shell_environment: empty_shell_environment_receiver(),
    }
}

fn parse_shell_version(output: &str) -> Option<String> {
    let token = output
        .lines()
        .next()?
        .split_whitespace()
        .find(|token| token.starts_with(|c: char| c.is_ascii_digit()))?;
    let version: String = token
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    let version = version.trim_end_matches('.');
    (!version.is_empty()).then(|| version.to_string())
}

#[cfg(test)]
mod tests;
