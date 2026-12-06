//! `config get|set|list`. Local only: reads (and for `set` writes) the TOML
//! file, never the database or the network.

use super::Context;
use crate::render::Report;
use anyhow::Result;
use clap::Subcommand;
use contrib_scout_core::config::Config;
use serde_json::json;

#[derive(Subcommand, Debug)]
pub enum ConfigCommand {
    /// Print one configuration value.
    Get {
        /// Configuration key, e.g. claim_lease.
        key: String,
    },
    /// Change one configuration value.
    Set {
        /// Configuration key, e.g. claim_lease.
        key: String,
        /// New value, e.g. 24h.
        value: String,
    },
    /// Print every configuration key with its value and default.
    List,
}

pub fn run(ctx: &mut Context<'_>, command: &ConfigCommand) -> Result<Report> {
    let file = ctx.config_file()?;
    let (key, value) = match command {
        ConfigCommand::Get { key } => (key, file.load()?.get(key)?),
        ConfigCommand::Set { key, value } => (
            key,
            file.update(|config| {
                config.set(key, value)?;
                config.get(key)
            })?,
        ),
        ConfigCommand::List => return list(&file.load()?),
    };
    let human = vec![format!("{key} = {value}")];
    Ok(Report::new(json!({ "key": key, "value": value })).human(human))
}

/// `[{key, value, default, is_default}]` in [`Config::keys`] order.
fn list(config: &Config) -> Result<Report> {
    let defaults = Config::default();
    let mut entries = Vec::new();
    let mut human = Vec::new();
    for key in Config::keys() {
        let value = config.get(&key)?;
        let default = defaults.get(&key)?;
        let is_default = value == default;
        human.push(if is_default {
            format!("{key} = {value}")
        } else {
            format!("{key} = {value}  # default {default}")
        });
        entries.push(json!({
            "key": key,
            "value": value,
            "default": default,
            "is_default": is_default,
        }));
    }
    Ok(Report::new(json!(entries)).human(human))
}
