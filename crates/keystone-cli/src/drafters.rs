//! SPEC §§1.2, 15.2, 17 / ADR 0042: read-only, offline drafter catalog commands.
//! An explicit selection is ordinary deployment intent, never a recommendation.

use std::path::Path;

use keystone_config::drafters::{Catalog, Scope};
use serde_json::{json, Value};

use crate::grammar::Command;
use crate::output::StructuredError;

pub fn execute(command: &Command) -> Result<Value, StructuredError> {
    match command {
        Command::ShowDrafters { file } => {
            let catalog = load(file)?;
            serde_json::to_value(catalog).map_err(|error| invalid(error.to_string()))
        }
        Command::ValidateDrafters { file } => {
            let catalog = load(file)?;
            Ok(json!({
                "valid": true,
                "kind": "drafters",
                "entries": catalog.entries.len(),
                "measurements": catalog.measurements.len(),
                "qualification": "Catalog validation is not engine or quality qualification.",
            }))
        }
        Command::CompareDrafters { file, scope } => {
            let catalog = load(file)?;
            let scope: Option<Scope> = scope
                .as_deref()
                .map(|path| {
                    let document = keystone_config::parse_document(&crate::validate::read(path)?)
                        .map_err(|error| invalid(error.to_string()))?;
                    serde_json::from_value(document).map_err(|error| invalid(error.to_string()))
                })
                .transpose()?;
            Ok(catalog.comparisons(scope.as_ref()))
        }
        Command::GenerateDeployment {
            catalog,
            entry,
            hosts,
        } => {
            if hosts.is_empty() {
                return Err(invalid(
                    "--host is required for ordinary memory and security validation",
                ));
            }
            let document = load(catalog)?
                .deployment(entry)
                .map_err(|error| invalid(error.to_string()))?;
            let validation = crate::validate::validate_deployment_value(catalog, &document, hosts)?;
            // SPEC §8.2: retain the selected explicit document, not a frozen host
            // resolution, so ordinary deploy repeats host checks and admission.
            Ok(json!({"deployment": document, "validation": validation}))
        }
        _ => Err(invalid("not a drafter catalog command")),
    }
}

fn load(file: &Path) -> Result<Catalog, StructuredError> {
    keystone_config::drafters::parse(&crate::validate::read(file)?)
        .map_err(|error| invalid(error.to_string()))
}

fn invalid(message: impl Into<String>) -> StructuredError {
    StructuredError {
        code: "invalid_config",
        message: message.into(),
        retry_after_ms: None,
    }
}
