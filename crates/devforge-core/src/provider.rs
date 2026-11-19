//! Declarative providers: npm, wrangler, cargo, exec. The hydra cap stands —
//! anything else is `exec` + explicit patterns.

use std::path::{Path, PathBuf};

use crate::config::ServiceSpec;
use crate::error::{EngineError, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderKind {
    Npm,
    Wrangler,
    Cargo,
    Exec,
}

impl ProviderKind {
    pub fn from_spec(spec: &ServiceSpec) -> Self {
        match spec.provider.as_str() {
            "npm" => Self::Npm,
            "wrangler" => Self::Wrangler,
            "cargo" => Self::Cargo,
            _ => Self::Exec,
        }
    }

    /// argv to spawn for this service, given its package.json scripts (npm/wrangler).
    pub fn argv(&self, spec: &ServiceSpec, npm_script: Option<&String>) -> Option<Vec<String>> {
        match self {
            Self::Npm => spec
                .script
                .as_ref()
                .or(npm_script)
                .map(|s| vec!["npm".into(), "run".into(), s.clone()]),
            Self::Wrangler => spec
                .script
                .as_ref()
                .or(npm_script)
                .map(|s| vec!["npm".into(), "run".into(), s.clone()]),
            // cargo takes a subcommand (`build -p foo`), exec takes a full
            // program invocation (`cargo build -p foo` works there too).
            Self::Cargo => spec.command.as_ref().and_then(|cmd| {
                shell_words::split(cmd)
                    .ok()
                    .filter(|v| !v.is_empty())
                    .map(|mut v| {
                        if v[0] != "cargo" {
                            v.insert(0, "cargo".into());
                        }
                        v
                    })
            }),
            Self::Exec => spec
                .command
                .as_ref()
                .and_then(|cmd| shell_words::split(cmd).ok().filter(|v| !v.is_empty())),
        }
    }

    pub fn cwd(&self, spec: &ServiceSpec, root: &Path) -> PathBuf {
        spec.cwd
            .as_ref()
            .map(PathBuf::from)
            .unwrap_or_else(|| root.to_path_buf())
    }

    /// Preflight the service cwd before spawn — refuse fast with action
    /// text instead of surfacing `sh: 1: vite: not found` as a run failure.
    /// npm/wrangler need an installed package (vite/wrangler come from
    /// node_modules); cargo wants a workspace manifest; exec passes.
    pub fn preflight(&self, spec: &ServiceSpec, root: &Path) -> Result<()> {
        let cwd = self.cwd(spec, root);
        let missing = |what: &str, hint: &str| EngineError::Ipc {
            message: format!("{what} is missing in {} — {hint}", cwd.display()),
        };
        match self {
            Self::Npm | Self::Wrangler => {
                if !cwd.join("node_modules").is_dir() {
                    return Err(missing(
                        "node_modules",
                        "run `npm install` in this dir (or your setup job)",
                    ));
                }
                if spec.script.is_some() && !cwd.join("package.json").is_file() {
                    return Err(missing(
                        "package.json",
                        "no manifest the npm script can run from",
                    ));
                }
                Ok(())
            }
            Self::Cargo => {
                if !cwd.join("Cargo.toml").is_file() {
                    return Err(missing("Cargo.toml", "no crate manifest"));
                }
                Ok(())
            }
            Self::Exec => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(provider: &str, command: Option<&str>) -> ServiceSpec {
        ServiceSpec {
            provider: provider.into(),
            cwd: None,
            script: None,
            command: command.map(Into::into),
            ready_when: None,
            port: None,
            lazy: false,
            after: vec![],
            start_timeout: None,
        }
    }

    #[test]
    fn cargo_command_gets_the_cargo_prefix() {
        // `build -p demo` is a cargo subcommand, not a program — without
        // the prefix the supervisor spawns a literal `build` (89f4490e).
        let argv = ProviderKind::Cargo.argv(&spec("cargo", Some("build -p demo")), None);
        assert_eq!(
            argv,
            Some(vec![
                "cargo".into(),
                "build".into(),
                "-p".into(),
                "demo".into()
            ])
        );
    }

    #[test]
    fn cargo_command_with_prefix_is_not_doubled() {
        let argv = ProviderKind::Cargo.argv(&spec("cargo", Some("cargo build")), None);
        assert_eq!(argv, Some(vec!["cargo".into(), "build".into()]));
    }

    #[test]
    fn exec_command_stays_verbatim() {
        let argv = ProviderKind::Exec.argv(&spec("exec", Some("cargo build")), None);
        assert_eq!(argv, Some(vec!["cargo".into(), "build".into()]));
    }
}
