//! Resolve one target using the same profile and HTTPS client as the final submit.
use crate::profile::Profile;
use crate::query::{self, Outcome};
use crate::{EXIT_DEVICE, EXIT_OK, EXIT_USAGE};
use reqwest::Client;
use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
use std::path::Path;

type Flags = BTreeMap<String, String>;

pub(super) fn validate(flags: &Flags) -> Result<(), &'static str> {
    if !flags
        .get("environment")
        .is_some_and(|s| query::strict_identifier(s))
        || !flags
            .get("instance")
            .is_some_and(|s| query::valid_instance_id(s))
        || !flags
            .get("directory")
            .is_some_and(|s| query::valid_directory(s))
    {
        return Err("invalid_target");
    }
    if flags.contains_key("provider") != flags.contains_key("model")
        || [("provider", 256), ("model", 256), ("variant", 128)]
            .iter()
            .any(|(name, limit)| {
                flags
                    .get(*name)
                    .is_some_and(|s| !super::valid_label(s, *limit))
            })
    {
        return Err("invalid_model");
    }
    Ok(())
}

fn invalid() -> Outcome {
    Outcome::error(EXIT_DEVICE, "invalid_response", None)
}

async fn read(
    command: &str,
    flags: &Flags,
    http: &Client,
    profile: &Profile,
) -> Result<Value, Outcome> {
    let plan = query::prepare(command, flags).map_err(|_| invalid())?;
    let response = query::send_prepared(plan, http, profile).await;
    if response.exit_code != EXIT_OK {
        return Err(response);
    }
    Ok(response.body)
}

fn instance_generation(flags: &Flags, listing: &Value) -> Result<u64, Outcome> {
    let env = &listing["environment"];
    if env["id"] != flags["environment"] {
        return Err(invalid());
    }
    let account = env["system_account"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(invalid)?;
    let instances = listing["instances"].as_array().ok_or_else(invalid)?;
    let mut seen = HashSet::new();
    for item in instances {
        let id = item["id"].as_str().ok_or_else(invalid)?;
        if !query::valid_instance_id(id) || !seen.insert(id) || item["system_account"] != account {
            return Err(invalid());
        }
    }
    let selected = instances
        .iter()
        .find(|item| item["id"] == flags["instance"])
        .ok_or_else(|| Outcome::error(EXIT_DEVICE, "instance_not_found", None))?;
    if selected["status"] != "available" {
        return Err(Outcome::error(EXIT_DEVICE, "tool_unavailable", None));
    }
    env["connection_generation"]
        .as_u64()
        .filter(|g| *g > 0)
        .ok_or_else(invalid)
}

#[derive(Deserialize)]
struct Model {
    provider_id: String,
    id: String,
    name: String,
    variants: Vec<String>,
    #[serde(rename = "tools")]
    _tools: bool,
}

fn select_model(flags: &mut Flags, models: Vec<Model>) -> Result<(), Outcome> {
    // Validate the full catalog before deciding whether a choice is unique.
    let valid = |s: &str, max| s.trim() == s && super::valid_label(s, max);
    let mut seen = HashSet::new();
    for model in &models {
        let mut variants = HashSet::new();
        if !valid(&model.provider_id, 256)
            || !valid(&model.id, 256)
            || !valid(&model.name, 256)
            || !seen.insert((&model.provider_id, &model.id))
            || model
                .variants
                .iter()
                .any(|v| !valid(v, 128) || !variants.insert(v))
        {
            return Err(invalid());
        }
    }
    let unavailable = || Outcome::error(EXIT_DEVICE, "model_unavailable", None);
    let model = match (flags.get("provider"), flags.get("model"), models.as_slice()) {
        (_, _, []) => return Err(unavailable()),
        (Some(provider), Some(id), _) => models
            .iter()
            .find(|m| m.provider_id == *provider && m.id == *id)
            .ok_or_else(unavailable)?,
        (None, None, [only]) => only,
        _ => return Err(Outcome::error(EXIT_USAGE, "ambiguous_model", None)),
    };
    match (flags.get("variant"), model.variants.as_slice()) {
        (None, []) => (),
        (Some(value), []) if value == "default" => (),
        (Some(value), variants) if variants.contains(value) => (),
        (Some(_), _) => return Err(unavailable()),
        (None, [only]) => {
            flags.insert("variant".into(), only.clone());
        }
        (None, _) => return Err(Outcome::error(EXIT_USAGE, "ambiguous_variant", None)),
    }
    flags.insert("provider".into(), model.provider_id.clone());
    flags.insert("model".into(), model.id.clone());
    Ok(())
}

pub(super) async fn resolve(
    flags: &mut Flags,
    http: &Client,
    profile: &Profile,
) -> Result<(), Outcome> {
    let mut params = Flags::from([("environment".into(), flags["environment"].clone())]);
    let status = read("schedulability", &params, http, profile).await?;
    if status["environment_id"] != flags["environment"]
        || status["status"] != "online"
        || status["schedulable"] != true
    {
        return Err(Outcome::error(EXIT_DEVICE, "environment_unavailable", None));
    }
    let listing = read("instances", &params, http, profile).await?;
    let generation = instance_generation(flags, &listing)?;
    params.insert("instance".into(), flags["instance"].clone());
    params.insert("directory".into(), flags["directory"].clone());
    params.insert("generation".into(), generation.to_string());
    let mut checked = read("target-check", &params, http, profile).await?;
    let target = &checked["target"];
    if target["connection_generation"] != generation {
        return Err(Outcome::error(
            EXIT_DEVICE,
            "target_generation_mismatch",
            None,
        ));
    }
    let canonical = target["canonical_directory"].as_str().ok_or_else(invalid)?;
    if target["environment_id"] != flags["environment"]
        || target["instance_id"] != flags["instance"]
        || target["directory"] != flags["directory"]
        || !query::valid_directory(canonical)
        || !Path::new(canonical).is_absolute()
    {
        return Err(Outcome::error(EXIT_DEVICE, "target_mismatch", None));
    }
    flags.insert("canonical-directory".into(), canonical.into());
    flags.insert("generation".into(), generation.to_string());
    let models = checked["models"].take();
    // Serde also accepts positional arrays for structs, but the API requires named fields.
    if !models
        .as_array()
        .is_some_and(|items| items.iter().all(Value::is_object))
    {
        return Err(invalid());
    }
    let models = serde_json::from_value(models).map_err(|_| invalid())?;
    select_model(flags, models)
}
