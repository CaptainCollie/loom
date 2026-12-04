use std::{ffi::OsString, fs, path::Path, time::Duration};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Config {
    pub editor: Editor,
    pub autosave: Autosave,
}

#[derive(Debug, Default, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub(crate) enum Editor {
    #[default]
    Builtin,
    External {
        program: String,
        args: Vec<String>,
        mode: ExternalMode,
    },
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ExternalMode {
    Terminal,
    Gui,
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Autosave {
    pub enabled: bool,
    pub interval_ms: u64,
}

impl Default for Autosave {
    fn default() -> Self {
        Self {
            enabled: true,
            interval_ms: 1000,
        }
    }
}

impl Autosave {
    pub fn interval(&self) -> Duration {
        Duration::from_millis(self.interval_ms)
    }
}

impl Config {
    pub fn load(directory: &Path) -> Result<Self> {
        let path = directory.join("config.json");
        let data = match fs::read(&path) {
            Ok(data) => data,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(error) => {
                return Err(error).with_context(|| format!("Cannot read {}", path.display()));
            }
        };
        let config: Self = serde_json::from_slice(&data)
            .with_context(|| format!("Invalid editor settings in {}", path.display()))?;
        if config.autosave.interval_ms == 0 {
            bail!("autosave.interval_ms must be positive");
        }
        if std::time::Instant::now()
            .checked_add(config.autosave.interval())
            .is_none()
        {
            bail!("autosave.interval_ms is too large for this platform");
        }
        if let Editor::External { program, args, .. } = &config.editor {
            if program.trim().is_empty() || program.contains('\0') {
                bail!("editor.program must name an executable");
            }
            if !args.iter().any(|arg| arg.contains("{file}")) {
                bail!("editor.args must include {{file}}");
            }
            for arg in args {
                let rest = arg
                    .replace("{file}", "")
                    .replace("{line}", "")
                    .replace("{column}", "");
                if rest.contains(['{', '}', '\0']) {
                    bail!("Unknown placeholder or NUL in editor.args");
                }
            }
        }
        Ok(config)
    }
}

pub(crate) fn arguments(args: &[String], file: &Path, line: u64) -> Vec<OsString> {
    args.iter()
        .map(|arg| {
            let arg = arg
                .replace("{line}", &line.to_string())
                .replace("{column}", "1");
            let mut value = OsString::new();
            for (index, part) in arg.split("{file}").enumerate() {
                if index != 0 {
                    value.push(file.as_os_str());
                }
                value.push(part);
            }
            value
        })
        .collect()
}
