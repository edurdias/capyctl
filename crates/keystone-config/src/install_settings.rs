//! Owner rule 2026-09-25 (every setting three ways), for the installation
//! jobs of ADR 0044: the interpreter a `python_wheel` installation uses and
//! the directories searched for host build tools. Implemented once and used
//! by every role that runs jobs (standalone behaves as a server plus one
//! host).
//!
//! | Setting | YAML (host document; standalone `host:` block) | Flag | Variable |
//! |---|---|---|---|
//! | exact Python version | `engine_install.python.version` | `--install-python-version` | `KEYSTONE_INSTALL_PYTHON_VERSION` |
//! | that interpreter | `engine_install.python.executable` | `--install-python-executable` | `KEYSTONE_INSTALL_PYTHON_EXECUTABLE` |
//! | tool directories | `engine_install.tool_directories` | `--install-tool-directories` | `KEYSTONE_INSTALL_TOOL_DIRECTORIES` |
//!
//! Precedence, for each setting: CLI flag > environment > YAML > default. An
//! empty value states nothing in any form. The values are carried as
//! written: a job request checks them (ADR 0044), so a wrong value refuses
//! that request and never the role's start.

use std::path::PathBuf;

use serde_json::{Map, Value};

use crate::{ConfigError, ConfigErrorCode};

/// The variable naming the exact Python version.
pub const PYTHON_VERSION_ENV: &str = "KEYSTONE_INSTALL_PYTHON_VERSION";
/// The variable naming that interpreter.
pub const PYTHON_EXECUTABLE_ENV: &str = "KEYSTONE_INSTALL_PYTHON_EXECUTABLE";
/// The variable listing the tool directories, `:`-separated.
pub const TOOL_DIRECTORIES_ENV: &str = "KEYSTONE_INSTALL_TOOL_DIRECTORIES";
/// The YAML block of a host document.
pub const BLOCK: &str = "engine_install";
/// ADR 0044: the tool directories when no layer lists any.
pub const DEFAULT_TOOL_DIRECTORIES: [&str; 2] = ["/usr/bin", "/bin"];

/// One layer of installation settings: the CLI flags, or the environment.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InstallOverrides {
    pub python_version: Option<String>,
    pub python_executable: Option<PathBuf>,
    pub tool_directories: Option<Vec<PathBuf>>,
}

/// The resolved installation settings of one host.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InstallSettings {
    pub python_version: Option<String>,
    pub python_executable: Option<PathBuf>,
    /// Empty: the default, [`DEFAULT_TOOL_DIRECTORIES`].
    pub tool_directories: Vec<PathBuf>,
}

/// A `:`-separated directory list, as the flag and the variable spell it.
pub fn tool_directories(text: &str) -> Option<Vec<PathBuf>> {
    (!text.is_empty()).then(|| std::env::split_paths(text).collect())
}

impl InstallOverrides {
    /// The environment's layer, read through `get`.
    pub fn from_env(get: &dyn Fn(&str) -> Option<String>) -> Self {
        let get = |key: &str| get(key).filter(|value| !value.is_empty());
        Self {
            python_version: get(PYTHON_VERSION_ENV),
            python_executable: get(PYTHON_EXECUTABLE_ENV).map(PathBuf::from),
            tool_directories: get(TOOL_DIRECTORIES_ENV).and_then(|text| tool_directories(&text)),
        }
    }

    /// The process environment's layer.
    pub fn from_process_env() -> Self {
        Self::from_env(&|key| std::env::var(key).ok())
    }
}

/// A host document's `engine_install` block.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawEngineInstall {
    #[serde(default)]
    python: Option<RawPython>,
    #[serde(default)]
    tool_directories: Option<Vec<PathBuf>>,
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPython {
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    executable: Option<PathBuf>,
}

/// The first of `layers`, strongest first, that states a value.
fn first<T: Clone>(layers: [&Option<T>; 3], empty: impl Fn(&T) -> bool) -> Option<T> {
    layers
        .into_iter()
        .flatten()
        .find(|value| !empty(value))
        .cloned()
}

/// Resolve the settings of a host whose document block is `stated` (the host
/// document, or a standalone document's `host:` block).
pub fn resolve(
    stated: &Value,
    flag: &InstallOverrides,
    env: &InstallOverrides,
) -> Result<InstallSettings, ConfigError> {
    let block: RawEngineInstall = match stated.get(BLOCK) {
        None | Some(Value::Null) => RawEngineInstall::default(),
        Some(block) => serde_json::from_value(block.clone()).map_err(|error| {
            ConfigError::new(
                ConfigErrorCode::UnsupportedCombination,
                BLOCK,
                format!("not an engine_install block: {error}"),
            )
        })?,
    };
    let python = block.python.unwrap_or_default();
    Ok(InstallSettings {
        python_version: first(
            [&flag.python_version, &env.python_version, &python.version],
            String::is_empty,
        ),
        python_executable: first(
            [
                &flag.python_executable,
                &env.python_executable,
                &python.executable,
            ],
            |path| path.as_os_str().is_empty(),
        ),
        tool_directories: first(
            [
                &flag.tool_directories,
                &env.tool_directories,
                &block.tool_directories,
            ],
            Vec::is_empty,
        )
        .unwrap_or_default(),
    })
}

impl InstallSettings {
    /// The process environment's settings alone, as a role started without a
    /// document or flags resolves them.
    pub fn from_process_env() -> Self {
        let none = InstallOverrides::default();
        resolve(&Value::Null, &none, &InstallOverrides::from_process_env())
            .expect("no block is stated")
    }

    /// Write the resolved settings into a host `document`: the block states
    /// only what a layer stated.
    pub fn write_into(&self, document: &mut Value) {
        let Some(object) = document.as_object_mut() else {
            return;
        };
        let text = |path: &PathBuf| Value::from(path.to_string_lossy().into_owned());
        let mut python = Map::new();
        if let Some(version) = &self.python_version {
            python.insert("version".into(), Value::from(version.clone()));
        }
        if let Some(executable) = &self.python_executable {
            python.insert("executable".into(), text(executable));
        }
        let mut block = Map::new();
        if !python.is_empty() {
            block.insert("python".into(), Value::Object(python));
        }
        if !self.tool_directories.is_empty() {
            block.insert(
                "tool_directories".into(),
                self.tool_directories.iter().map(text).collect(),
            );
        }
        if block.is_empty() {
            object.remove(BLOCK);
        } else {
            object.insert(BLOCK.into(), Value::Object(block));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn env_layer(pairs: &[(&str, &str)]) -> InstallOverrides {
        let pairs: Vec<(String, String)> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        InstallOverrides::from_env(&move |key| {
            pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
        })
    }

    fn paths(items: &[&str]) -> Vec<PathBuf> {
        items.iter().map(PathBuf::from).collect()
    }

    // T03 T56 (owner rule 2026-09-25): flag > environment > YAML > default,
    // each setting on its own.
    #[test]
    fn installation_settings_follow_flag_env_document_default() {
        let yaml = json!({"engine_install": {
            "python": {"version": "3.10.1", "executable": "/yaml/python"},
            "tool_directories": ["/yaml/bin"]}});
        let env = env_layer(&[
            (PYTHON_VERSION_ENV, "3.11.2"),
            (PYTHON_EXECUTABLE_ENV, "/env/python"),
            (TOOL_DIRECTORIES_ENV, "/env/bin:/env/sbin"),
        ]);
        let flag = InstallOverrides {
            python_version: Some("3.12.13".into()),
            python_executable: Some("/flag/python".into()),
            tool_directories: tool_directories("/flag/bin"),
        };
        let none = InstallOverrides::default();
        let all = |version: &str, executable: &str, tools: &[&str]| InstallSettings {
            python_version: Some(version.into()),
            python_executable: Some(executable.into()),
            tool_directories: paths(tools),
        };
        assert_eq!(
            resolve(&yaml, &flag, &env).unwrap(),
            all("3.12.13", "/flag/python", &["/flag/bin"])
        );
        assert_eq!(
            resolve(&yaml, &none, &env).unwrap(),
            all("3.11.2", "/env/python", &["/env/bin", "/env/sbin"])
        );
        assert_eq!(
            resolve(&yaml, &none, &none).unwrap(),
            all("3.10.1", "/yaml/python", &["/yaml/bin"])
        );
        assert_eq!(
            resolve(&json!({}), &none, &none).unwrap(),
            InstallSettings::default()
        );
        // One flag leaves the other settings to the lower layers.
        let version_only = InstallOverrides {
            python_version: Some("3.12.13".into()),
            ..Default::default()
        };
        assert_eq!(
            resolve(&yaml, &version_only, &env).unwrap(),
            all("3.12.13", "/env/python", &["/env/bin", "/env/sbin"])
        );
    }

    // T03 T56: an empty value states nothing in any of the three forms.
    #[test]
    fn an_empty_value_is_unset_in_every_form() {
        let yaml = json!({"engine_install": {
            "python": {"version": "3.10.1", "executable": "/yaml/python"},
            "tool_directories": ["/yaml/bin"]}});
        let empty_env = env_layer(&[
            (PYTHON_VERSION_ENV, ""),
            (PYTHON_EXECUTABLE_ENV, ""),
            (TOOL_DIRECTORIES_ENV, ""),
        ]);
        assert_eq!(empty_env, InstallOverrides::default());
        assert_eq!(tool_directories(""), None);
        let stated = resolve(&yaml, &InstallOverrides::default(), &empty_env).unwrap();
        assert_eq!(stated.tool_directories, paths(&["/yaml/bin"]));
        assert_eq!(stated.python_version.as_deref(), Some("3.10.1"));
        let empty_yaml = json!({"engine_install": {
            "python": {"version": "", "executable": ""}, "tool_directories": []}});
        let none = InstallOverrides::default();
        assert_eq!(
            resolve(&empty_yaml, &none, &none).unwrap(),
            InstallSettings::default()
        );
        for block in [json!(null), json!({}), json!({"python": {}})] {
            let document = json!({"engine_install": block});
            assert_eq!(
                resolve(&document, &none, &none).unwrap(),
                InstallSettings::default()
            );
        }
    }

    // T56 (ADR 0044): a wrong value is carried for the job request to refuse;
    // only a malformed block refuses the document.
    #[test]
    fn a_wrong_value_is_carried_and_a_malformed_block_is_refused() {
        let none = InstallOverrides::default();
        let half = json!({"engine_install": {"python": {"version": "3.12.13"}}});
        let settings = resolve(&half, &none, &none).unwrap();
        assert_eq!(settings.python_version.as_deref(), Some("3.12.13"));
        assert_eq!(settings.python_executable, None);
        let relative = env_layer(&[
            (PYTHON_EXECUTABLE_ENV, "python3"),
            (TOOL_DIRECTORIES_ENV, "bin::/usr/bin"),
        ]);
        let settings = resolve(&json!({}), &none, &relative).unwrap();
        assert_eq!(settings.python_executable, Some("python3".into()));
        assert_eq!(settings.tool_directories, paths(&["bin", "", "/usr/bin"]));
        for block in [
            json!({"python": {"version": ["3.12.13"]}}),
            json!({"python": "3.12.13"}),
            json!({"tool_directories": "/usr/bin"}),
            json!({"python": {"path": "/usr/bin/python3"}}),
            json!({"tools": []}),
        ] {
            let error = resolve(&json!({"engine_install": block}), &none, &none).unwrap_err();
            assert_eq!(error.path, "engine_install", "{block}");
        }
    }

    // T03: the published block states only what a layer stated, and resolves
    // to the same settings.
    #[test]
    fn the_resolved_settings_are_written_only_when_stated() {
        let none = InstallOverrides::default();
        let mut document = json!({"name": "gpu-box", "engine_install": {"tool_directories": []}});
        InstallSettings::default().write_into(&mut document);
        assert_eq!(document, json!({"name": "gpu-box"}));
        let env = env_layer(&[
            (PYTHON_VERSION_ENV, "3.12.13"),
            (PYTHON_EXECUTABLE_ENV, "/usr/bin/python3.12"),
        ]);
        let settings = resolve(&json!({}), &none, &env).unwrap();
        settings.write_into(&mut document);
        assert_eq!(
            document["engine_install"],
            json!({"python": {"version": "3.12.13", "executable": "/usr/bin/python3.12"}})
        );
        assert_eq!(resolve(&document, &none, &none).unwrap(), settings);
        let tools = InstallSettings {
            tool_directories: paths(&["/opt/tools/bin", "/usr/bin"]),
            ..Default::default()
        };
        tools.write_into(&mut document);
        assert_eq!(
            document["engine_install"],
            json!({"tool_directories": ["/opt/tools/bin", "/usr/bin"]})
        );
        assert_eq!(resolve(&document, &none, &none).unwrap(), tools);
    }
}
